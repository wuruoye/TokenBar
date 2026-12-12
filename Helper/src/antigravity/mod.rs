//! Antigravity conversation parsing.
//!
//! Antigravity keeps one SQLite database per conversation under
//! `~/.gemini/antigravity/conversations`. Steps, generation metadata, and the
//! workspace record are stored as protobuf blobs whose schema Google does not
//! publish, so every field number lives in this adapter and the rest of
//! TokenBar only sees disjoint token buckets.

mod proto;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Days, NaiveDate};
use rayon::prelude::*;
use rusqlite::{types::ValueRef, Connection, OpenFlags};

use crate::cache::{
    append_path_suffix, compute_wal_fingerprint, AntigravityCache, CachedAgyConversation,
    CachedAgyHubTitles, CachedAgySummaries, CachedAgySummaryRecord as SummaryRecord,
    CachedAnnotationTitle, CompiledAgyCache, CompiledAgyRoot, FileStamp, SqliteStamp,
};
use crate::pricing::{AnthropicPricing, GooglePricing};
use crate::usage::{
    content_preview_from_str, normalize_model_for_grouping, normalize_workspace_key,
    reasoning_effort_from_model, workspace_label_from_key, CostSource, TokenBreakdown,
    UnifiedMessage,
};
use crate::{RequestDetail, SessionTitleMap};

/// `step_type` values used by the conversation log.
const STEP_TYPE_USER_MESSAGE: i64 = 14;
const STEP_TYPE_CONVERSATION_START: i64 = 23;
const STEP_TYPE_MODEL_RESPONSE: i64 = 15;

/// `StepMetadata` field numbers.
const META_STARTED_AT: u32 = 1;
const META_FIRST_TOKEN_AT: u32 = 6;
const META_FINISHED_AT: u32 = 8;
const META_USAGE: u32 = 9;
const META_MODEL_KEY: u32 = 11;
const META_TITLE_USAGE: u32 = 28;

/// `Usage` field numbers.
const USAGE_MODEL_KEY: u32 = 1;
const USAGE_INPUT: u32 = 2;
const USAGE_OUTPUT_TOTAL: u32 = 3;
const USAGE_CACHE_READ: u32 = 5;
const USAGE_REASONING: u32 = 9;
const USAGE_OUTPUT_TEXT: u32 = 10;

/// `StepPayload` field numbers.
const PAYLOAD_USER_MESSAGE: u32 = 19;
const PAYLOAD_MODEL_RESPONSE: u32 = 20;
const PAYLOAD_CONVERSATION_START: u32 = 30;

/// `GeneratorMetadata` field numbers.
const GEN_CHAT_MODEL: u32 = 1;
const GEN_STEP_INDICES: u32 = 2;
const CHAT_MODEL_KEY_FALLBACK: u32 = 3;
const CHAT_USAGE: u32 = 4;
const CHAT_START_METADATA: u32 = 9;
const CHAT_MODEL_ID: u32 = 19;
const CHAT_MODEL_DISPLAY_NAME: u32 = 21;
const START_CONTEXT_WINDOW_METADATA: u32 = 10;
const CONTEXT_MAX_TOKENS: u32 = 4;

#[derive(Debug, Clone, Default)]
pub struct LocalParseOptions {
    pub home_dir: Option<String>,
    pub use_env_roots: bool,
    pub since: Option<String>,
    pub until: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct RawConversation {
    db_workspace_key: Option<String>,
    messages: Vec<UnifiedMessage>,
}

#[derive(Debug, Clone, Default)]
struct StepRecord {
    index: i64,
    step_type: i64,
    started_at_ms: Option<i64>,
    first_token_at_ms: Option<i64>,
    finished_at_ms: Option<i64>,
    model_key: Option<u64>,
    usage: Option<TokenBreakdown>,
    is_model_response: bool,
    prompt: Option<String>,
    output: Option<String>,
}

pub fn parse_local_antigravity_messages(
    options: LocalParseOptions,
    anthropic_pricing: &AnthropicPricing,
    google_pricing: &GooglePricing,
) -> Result<Vec<UnifiedMessage>, String> {
    let mut ephemeral_cache = AntigravityCache::default();
    let (messages, _, _) = parse_local_antigravity_cached(
        &options,
        None,
        anthropic_pricing,
        google_pricing,
        &mut ephemeral_cache,
        false,
    )?;
    Ok(messages)
}

/// Per-logical-root-session metadata emitted by incremental Antigravity parsing
/// so `build_snapshot` can promote eligible historical root sessions into
/// `CompiledAgyRoot` entries without re-scanning the filesystem.
#[derive(Debug, Clone)]
pub(crate) struct AgyRootGroupMeta {
    pub root_id: String,
    pub member_stamps: Vec<(String, SqliteStamp)>,
    pub lineage_sig: u64,
}

/// Output of incremental Antigravity parsing.
pub(crate) struct AgyIncrementalResult {
    pub dynamic_messages: Vec<UnifiedMessage>,
    pub titles: SessionTitleMap,
    pub dirty: bool,
    pub cold_dirty: bool,
    /// Pre-aggregated historical root sessions reused verbatim from cache.
    pub reused_compiled: Vec<Arc<CompiledAgyRoot>>,
    /// Metadata for every root session whose messages were emitted in
    /// `dynamic_messages` (eligible ones will be promoted into `CompiledAgyRoot`).
    pub dynamic_root_meta: Vec<AgyRootGroupMeta>,
    /// Conversations that parsed with zero messages (stored so warm refreshes
    /// skip cold loading and SQLite opens for them).
    pub empty_dbs: Vec<(String, SqliteStamp)>,
    /// True when the caller must call `cache.ensure_cold_loaded()` and finish
    /// parsing the remaining uncached historical DBs before proceeding.
    pub needs_cold_load: bool,
}

struct GroupMember<'a> {
    path_str: String,
    path: &'a Path,
    stamp: SqliteStamp,
    conversation_id: &'a str,
    own_summary: Option<&'a SummaryRecord>,
    root_summary: Option<&'a SummaryRecord>,
}

/// Scans Antigravity directories and reuses `CompiledAgyCache` for unchanged
/// historical root sessions without touching cold conversation caches or
/// cloning/pricing historical messages.
///
/// If a historical root session misses the compiled cache while cold
/// conversation entries have not been loaded from disk yet, sets
/// `needs_cold_load = true` so the caller can load the Cold section and invoke
/// `parse_local_antigravity_incremental` once more.
#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_local_antigravity_incremental(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
    anthropic_pricing: &AnthropicPricing,
    google_pricing: &GooglePricing,
    cache: &mut AntigravityCache,
    compiled: Option<&CompiledAgyCache>,
    generated_at_ms: i64,
    ledger_touch_interval_ms: i64,
    cold_loaded: bool,
    include_titles: bool,
) -> Result<AgyIncrementalResult, String> {
    let root = resolve_antigravity_home(options, root_override)
        .ok_or("could not resolve the home directory")?;
    let mut dirty = refresh_summary_records_cache(&root, cache);
    let mut cold_dirty = false;
    let discovered = discover_conversation_files_with_stamps(&root, options.since.as_deref());

    let empty_summaries = HashMap::new();
    let summaries = cache
        .summaries
        .as_ref()
        .map(|s| &s.records)
        .unwrap_or(&empty_summaries);

    // Check stem uniqueness: `dedup_key` is `antigravity:{stem}:{step.idx}`, so
    // unique stems guarantee cross-conversation dedup keys cannot collide.
    let mut seen_stems: HashSet<&str> = HashSet::with_capacity(discovered.len());
    let mut stems_unique = true;
    for (path, _) in &discovered {
        let stem = path
            .file_stem()
            .and_then(|v| v.to_str())
            .unwrap_or("unknown");
        if !seen_stems.insert(stem) {
            stems_unique = false;
            break;
        }
    }

    // Build fast lookup tables for compiled empty DBs and compiled roots.
    let compiled_active = compiled.filter(|_| stems_unique);
    let empty_db_map: HashMap<&str, SqliteStamp> = compiled_active
        .map(|c| {
            c.empty_dbs
                .iter()
                .map(|(p, s)| (p.as_str(), *s))
                .collect()
        })
        .unwrap_or_default();

    // Group discovered non-empty-cached conversations by their live logical
    // `root_id` (from fresh `summaries`).
    let mut groups: HashMap<&str, Vec<GroupMember<'_>>> = HashMap::new();
    let mut empty_dbs: Vec<(String, SqliteStamp)> = Vec::new();
    for (path, stamp) in &discovered {
        let path_str = path.to_string_lossy().into_owned();
        if empty_db_map.get(path_str.as_str()) == Some(stamp) {
            empty_dbs.push((path_str, *stamp));
            continue;
        }
        let conversation_id = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("unknown");
        let (root_id, own_summary, root_summary) = resolve_lineage(conversation_id, summaries);
        groups.entry(root_id).or_default().push(GroupMember {
            path_str,
            path: path.as_path(),
            stamp: *stamp,
            conversation_id,
            own_summary,
            root_summary,
        });
    }

    let mut reused_compiled: Vec<Arc<CompiledAgyRoot>> = Vec::new();
    let mut dynamic_groups: Vec<(&str, Vec<GroupMember<'_>>, u64)> = Vec::new();
    let mut needs_cold_load = false;

    for (root_id, mut members) in groups {
        members.sort_by(|a, b| a.path_str.cmp(&b.path_str));
        let lineage_sig = compute_group_lineage_sig(root_id, &members);

        let compiled_hit = compiled_active.and_then(|c| {
            let idx = c
                .roots
                .binary_search_by(|r| r.root_id.as_str().cmp(root_id))
                .ok()?;
            let entry = &c.roots[idx];
            if entry.lineage_sig != lineage_sig
                || entry.member_stamps.len() != members.len()
                || entry.max_timestamp_ms > generated_at_ms
            {
                return None;
            }
            // Respect the 24-hour ledger `last_seen_ms` touch boundary.
            if let Some(min_seen) = entry.min_ledger_last_seen_ms {
                if generated_at_ms > min_seen
                    && generated_at_ms - min_seen >= ledger_touch_interval_ms
                {
                    return None;
                }
            }
            for (cached_member, live_member) in entry.member_stamps.iter().zip(members.iter()) {
                if cached_member.0 != live_member.path_str || cached_member.1 != live_member.stamp {
                    return None;
                }
            }
            Some(entry)
        });

        if let Some(hit) = compiled_hit {
            reused_compiled.push(Arc::clone(hit));
        } else {
            if !cold_loaded {
                for m in &members {
                    let cached_hit = cache
                        .conversations
                        .get(&m.path_str)
                        .is_some_and(|c| c.stamp == m.stamp);
                    if !cached_hit && compiled_active.is_some() {
                        let in_cold = compiled_active.is_some_and(|c| {
                            c.roots.iter().any(|r| {
                                r.member_stamps
                                    .iter()
                                    .any(|(p, s)| p == &m.path_str && *s == m.stamp)
                            })
                        });
                        if in_cold {
                            needs_cold_load = true;
                        }
                    }
                }
            }
            dynamic_groups.push((root_id, members, lineage_sig));
        }
    }

    if needs_cold_load {
        return Ok(AgyIncrementalResult {
            dynamic_messages: Vec::new(),
            titles: SessionTitleMap::new(),
            dirty,
            cold_dirty,
            reused_compiled: Vec::new(),
            dynamic_root_meta: Vec::new(),
            empty_dbs: Vec::new(),
            needs_cold_load: true,
        });
    }

    // Parse any missing/modified dynamic DBs in parallel.
    let mut misses: Vec<(&Path, &str, SqliteStamp)> = Vec::new();
    for (_, members, _) in &dynamic_groups {
        for m in members {
            let hit = cache
                .conversations
                .get(&m.path_str)
                .is_some_and(|c| c.stamp == m.stamp);
            if !hit {
                misses.push((m.path, m.path_str.as_str(), m.stamp));
            }
        }
    }

    if !misses.is_empty() {
        let now_secs = chrono::Utc::now().timestamp();
        let parsed_misses: Vec<(String, SqliteStamp, Option<RawConversation>)> = misses
            .par_iter()
            .map(|&(path, path_str, stamp)| {
                let raw = parse_conversation_file_raw(path, Some(stamp), now_secs);
                (path_str.to_string(), stamp, raw)
            })
            .collect();
        for (key, stamp, raw_opt) in parsed_misses {
            if let Some(raw) = raw_opt {
                cache.conversations.insert(
                    key,
                    CachedAgyConversation {
                        stamp,
                        db_workspace_key: raw.db_workspace_key,
                        messages: raw.messages,
                    },
                );
                dirty = true;
                if compiled.is_none() {
                    cold_dirty = true;
                }
            }
        }
    }

    // Sort dynamic groups deterministically by `root_id` and emit their
    // priced messages + group metadata.
    dynamic_groups.sort_by(|a, b| a.0.cmp(b.0));
    reused_compiled.sort_by(|a, b| a.root_id.cmp(&b.root_id));

    let since = options.since.as_deref();
    let until = options.until.as_deref();
    let mut dynamic_messages = Vec::new();
    let mut dedup_keys: HashSet<&str> = HashSet::new();
    let mut dynamic_root_meta: Vec<AgyRootGroupMeta> = Vec::with_capacity(dynamic_groups.len());

    for (root_id, members, lineage_sig) in dynamic_groups {
        let mut group_has_any_cached_msg = false;
        let mut group_member_stamps = Vec::with_capacity(members.len());
        let mut all_members_parsed = true;
        for m in &members {
            let Some(cached) = cache.conversations.get(&m.path_str) else {
                all_members_parsed = false;
                continue;
            };
            if cached.messages.is_empty() {
                empty_dbs.push((m.path_str.clone(), m.stamp));
                continue;
            }
            group_has_any_cached_msg = true;
            group_member_stamps.push((m.path_str.clone(), m.stamp));

            let is_subagent = root_id != m.conversation_id;
            let agent_name = if is_subagent {
                m.own_summary
                    .and_then(|record| record.agent_name.clone())
                    .or_else(|| Some("subagent".to_string()))
            } else {
                None
            };
            let workspace_key = cached
                .db_workspace_key
                .clone()
                .or_else(|| m.own_summary.and_then(|record| record.workspace_key.clone()))
                .or_else(|| {
                    is_subagent
                        .then(|| m.root_summary.and_then(|record| record.workspace_key.clone()))
                        .flatten()
                });
            let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);

            for raw_msg in &cached.messages {
                if let Some(key) = raw_msg.dedup_key.as_deref() {
                    if !dedup_keys.insert(key) {
                        continue;
                    }
                }
                if !crate::usage::local_date_in_range(raw_msg.timestamp, since, until) {
                    continue;
                }
                let mut message = raw_msg.clone();
                message.refresh_derived_fields();
                message.session_id = root_id.to_string();
                message.is_subagent = is_subagent;
                message.agent.clone_from(&agent_name);
                message.set_workspace(workspace_key.clone(), workspace_label.clone());
                message.session_path = Some(m.path_str.clone());
                let costs = if message.provider_id == "anthropic" {
                    anthropic_pricing.calculate_token_costs(&message.model_id, &message.tokens)
                } else {
                    google_pricing.calculate_token_costs(&message.model_id, &message.tokens)
                };
                if let Some(costs) = costs {
                    message.cost = costs.total();
                    message.token_costs = Some(costs);
                    message.cost_source = CostSource::Estimated;
                }
                dynamic_messages.push(message);
            }
        }

        if group_has_any_cached_msg && all_members_parsed && stems_unique {
            let effective_sig = if group_member_stamps.len() == members.len() {
                lineage_sig
            } else {
                let non_empty_members: Vec<&GroupMember<'_>> = members
                    .iter()
                    .filter(|m| {
                        cache
                            .conversations
                            .get(&m.path_str)
                            .is_some_and(|c| !c.messages.is_empty())
                    })
                    .collect();
                compute_group_lineage_sig_refs(root_id, &non_empty_members)
            };
            dynamic_root_meta.push(AgyRootGroupMeta {
                root_id: root_id.to_string(),
                member_stamps: group_member_stamps,
                lineage_sig: effective_sig,
            });
        }
    }

    let titles = if include_titles {
        let (map, titles_dirty) = load_antigravity_titles_cached(&root, cache);
        dirty |= titles_dirty;
        map
    } else {
        SessionTitleMap::new()
    };

    empty_dbs.sort_by(|a, b| a.0.cmp(&b.0));
    empty_dbs.dedup_by(|a, b| a.0 == b.0);

    Ok(AgyIncrementalResult {
        dynamic_messages,
        titles,
        dirty,
        cold_dirty,
        reused_compiled,
        dynamic_root_meta,
        empty_dbs,
        needs_cold_load: false,
    })
}

fn fnv_mix_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^ 0xff
}

fn fnv_mix_opt_str(h: u64, s: Option<&str>) -> u64 {
    match s {
        Some(v) => fnv_mix_bytes(fnv_mix_bytes(h, b"1"), v.as_bytes()),
        None => fnv_mix_bytes(h, b"0"),
    }
}

fn compute_group_lineage_sig(root_id: &str, members: &[GroupMember<'_>]) -> u64 {
    let refs: Vec<&GroupMember<'_>> = members.iter().collect();
    compute_group_lineage_sig_refs(root_id, &refs)
}

fn compute_group_lineage_sig_refs(root_id: &str, members: &[&GroupMember<'_>]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    h = fnv_mix_bytes(h, root_id.as_bytes());
    for m in members {
        h = fnv_mix_bytes(h, m.path_str.as_bytes());
        h = fnv_mix_bytes(h, m.conversation_id.as_bytes());
        let is_sub = root_id != m.conversation_id;
        h = fnv_mix_bytes(h, &[u8::from(is_sub)]);
        h = fnv_mix_opt_str(h, m.own_summary.and_then(|s| s.agent_name.as_deref()));
        h = fnv_mix_opt_str(h, m.own_summary.and_then(|s| s.workspace_key.as_deref()));
        h = fnv_mix_opt_str(h, m.root_summary.and_then(|s| s.workspace_key.as_deref()));
    }
    h
}

/// Parses Antigravity messages and session titles in a single coordinated pass,
/// reusing incremental per-file cache entries while dynamically applying fresh
/// summary lineage, workspace fallbacks, and pricing catalogs.
pub(crate) fn parse_local_antigravity_cached(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
    anthropic_pricing: &AnthropicPricing,
    google_pricing: &GooglePricing,
    cache: &mut AntigravityCache,
    include_titles: bool,
) -> Result<(Vec<UnifiedMessage>, SessionTitleMap, bool), String> {
    let root = resolve_antigravity_home(options, root_override)
        .ok_or("could not resolve the home directory")?;
    let mut dirty = refresh_summary_records_cache(&root, cache);
    let discovered = discover_conversation_files_with_stamps(&root, options.since.as_deref());

    let mut misses: Vec<(usize, &Path, SqliteStamp)> = Vec::new();
    for (idx, (path, stamp)) in discovered.iter().enumerate() {
        let key = path.to_string_lossy();
        let hit = cache
            .conversations
            .get(key.as_ref())
            .is_some_and(|cached| cached.stamp == *stamp);
        if !hit {
            misses.push((idx, path.as_path(), *stamp));
        }
    }

    if !misses.is_empty() {
        let now_secs = chrono::Utc::now().timestamp();
        let parsed_misses: Vec<(usize, SqliteStamp, Option<RawConversation>)> = misses
            .par_iter()
            .map(|&(idx, path, stamp)| {
                (idx, stamp, parse_conversation_file_raw(path, Some(stamp), now_secs))
            })
            .collect();
        for (idx, stamp, raw_opt) in parsed_misses {
            if let Some(raw) = raw_opt {
                let key = discovered[idx].0.to_string_lossy().into_owned();
                cache.conversations.insert(
                    key,
                    CachedAgyConversation {
                        stamp,
                        db_workspace_key: raw.db_workspace_key,
                        messages: raw.messages,
                    },
                );
                dirty = true;
            }
        }
    }

    let empty_summaries = HashMap::new();
    let summaries = cache
        .summaries
        .as_ref()
        .map(|s| &s.records)
        .unwrap_or(&empty_summaries);

    let mut messages = Vec::new();
    let mut dedup_keys: HashSet<&str> = HashSet::new();
    let since = options.since.as_deref();
    let until = options.until.as_deref();

    for (path, _) in &discovered {
        let path_text = path.to_string_lossy();
        let Some(cached) = cache.conversations.get(path_text.as_ref()) else {
            continue;
        };
        if cached.messages.is_empty() {
            continue;
        }
        let conversation_id = path
            .file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or("unknown");
        let (root_id, own_summary, root_summary) = resolve_lineage(conversation_id, summaries);
        let is_subagent = root_id != conversation_id;
        let agent_name = if is_subagent {
            own_summary
                .and_then(|record| record.agent_name.clone())
                .or_else(|| Some("subagent".to_string()))
        } else {
            None
        };
        let workspace_key = cached
            .db_workspace_key
            .clone()
            .or_else(|| own_summary.and_then(|record| record.workspace_key.clone()))
            .or_else(|| {
                is_subagent
                    .then(|| root_summary.and_then(|record| record.workspace_key.clone()))
                    .flatten()
            });
        let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);
        let path_owned = path_text.into_owned();

        for raw_msg in &cached.messages {
            if let Some(key) = raw_msg.dedup_key.as_deref() {
                if !dedup_keys.insert(key) {
                    continue;
                }
            }
            if !crate::usage::local_date_in_range(raw_msg.timestamp, since, until) {
                continue;
            }
            let mut message = raw_msg.clone();
            message.refresh_derived_fields();
            message.session_id = root_id.to_string();
            message.is_subagent = is_subagent;
            message.agent.clone_from(&agent_name);
            message.set_workspace(workspace_key.clone(), workspace_label.clone());
            message.session_path = Some(path_owned.clone());
            // Antigravity runs both Gemini and Claude models, so each request is
            // priced from the catalog that actually owns its model.
            let costs = if message.provider_id == "anthropic" {
                anthropic_pricing.calculate_token_costs(&message.model_id, &message.tokens)
            } else {
                google_pricing.calculate_token_costs(&message.model_id, &message.tokens)
            };
            if let Some(costs) = costs {
                message.cost = costs.total();
                message.token_costs = Some(costs);
                message.cost_source = CostSource::Estimated;
            }
            messages.push(message);
        }
    }

    let titles = if include_titles {
        let (map, titles_dirty) = load_antigravity_titles_cached(&root, cache);
        dirty |= titles_dirty;
        map
    } else {
        SessionTitleMap::new()
    };
    Ok((messages, titles, dirty))
}

/// Reads the conversation titles Antigravity keeps in its summary index and
/// per-conversation annotation files.
pub fn load_antigravity_session_titles(options: &LocalParseOptions) -> SessionTitleMap {
    let Some(root) = antigravity_home(options) else {
        return SessionTitleMap::new();
    };
    let mut ephemeral_cache = AntigravityCache::default();
    let _ = refresh_summary_records_cache(&root, &mut ephemeral_cache);
    load_antigravity_titles_cached(&root, &mut ephemeral_cache).0
}

fn load_antigravity_titles_cached(
    root: &Path,
    cache: &mut AntigravityCache,
) -> (SessionTitleMap, bool) {
    let mut dirty = false;
    let mut titles = SessionTitleMap::new();
    let hub_path = root.join("agyhub_summaries_proto.pb");
    if let Some(stamp) = FileStamp::from_path(&hub_path) {
        let path_key = hub_path.to_string_lossy();
        let hit = cache
            .hub_titles
            .as_ref()
            .is_some_and(|cached| cached.path == path_key && cached.stamp == stamp);
        if !hit {
            let mut parsed_titles = Vec::new();
            if let Ok(blob) = fs::read(&hub_path) {
                for (number, value) in proto::fields(&blob) {
                    if number != 1 {
                        continue;
                    }
                    let Some(entry) = value.as_bytes() else {
                        continue;
                    };
                    let Some(conversation_id) = proto::string(entry, &[1]) else {
                        continue;
                    };
                    let Some(title) =
                        proto::string(entry, &[2, 1]).and_then(nonempty_trimmed)
                    else {
                        continue;
                    };
                    parsed_titles.push((conversation_id.to_string(), title));
                }
            }
            cache.hub_titles = Some(CachedAgyHubTitles {
                path: path_key.into_owned(),
                stamp,
                titles: parsed_titles,
            });
            dirty = true;
        }
        if let Some(cached) = cache.hub_titles.as_ref() {
            for (conversation_id, title) in &cached.titles {
                titles.insert(
                    ("antigravity".to_string(), conversation_id.clone()),
                    title.clone(),
                );
            }
        }
    }
    if let Some(summaries) = cache.summaries.as_ref() {
        for (conversation_id, record) in &summaries.records {
            if let Some(title) = record.title.as_ref() {
                titles.insert(
                    ("antigravity".to_string(), conversation_id.clone()),
                    title.clone(),
                );
            }
        }
    }
    dirty |= load_annotation_titles_cached(root, cache, &mut titles);
    (titles, dirty)
}

pub fn extract_request_detail(
    session_path: &Path,
    start_ms: i64,
    end_ms: i64,
) -> Result<RequestDetail, String> {
    if start_ms > end_ms {
        return Err("request start must not be after request end".to_string());
    }
    let connection = open_readonly_or_sandbox_immutable(session_path)?;
    let steps = read_steps(&connection)?;

    let mut prompt: Option<String> = None;
    let mut output: Vec<String> = Vec::new();
    for step in &steps {
        let timestamp = step.finished_at_ms.or(step.started_at_ms);
        if let Some(text) = step.prompt.as_deref() {
            // A turn spans several steps, so keep the newest prompt that opened
            // at or before the request window.
            if timestamp.is_none_or(|value| value <= end_ms) && output.is_empty() {
                prompt = Some(text.to_string());
            }
            continue;
        }
        let Some(timestamp) = timestamp else {
            continue;
        };
        if !step.is_model_response || timestamp < start_ms || timestamp > end_ms {
            continue;
        }
        if let Some(text) = step.output.as_deref() {
            output.push(text.to_string());
        }
    }

    Ok(RequestDetail {
        prompt,
        output: (!output.is_empty()).then(|| output.join("\n\n")),
    })
}

fn resolve_antigravity_home(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(override_root) = root_override {
        return Some(override_root.to_path_buf());
    }
    antigravity_home(options)
}

fn antigravity_home(options: &LocalParseOptions) -> Option<PathBuf> {
    if let Some(home_dir) = options.home_dir.as_deref() {
        return Some(PathBuf::from(home_dir).join(".gemini").join("antigravity"));
    }
    if options.use_env_roots {
        if let Some(root) = std::env::var_os("ANTIGRAVITY_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
        {
            return Some(root);
        }
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|home| home.join(".gemini").join("antigravity"))
}

/// Single-directory scan that collects `.db` files along with exact live
/// `(db, wal, shm)` stamps. Cold files older than `since - 1 day` without a
/// `-wal`/`-shm` sidecar are pruned directly from `read_dir` metadata to avoid
/// hundreds of redundant `stat()` syscalls, while every active or in-window
/// database gets a direct `fs::metadata()` stamp so active WAL writes are never
/// masked by NTFS directory entry caching.
fn discover_conversation_files_with_stamps(
    root: &Path,
    since_str: Option<&str>,
) -> Vec<(PathBuf, SqliteStamp)> {
    let conv_dir = root.join("conversations");
    let Ok(entries) = fs::read_dir(&conv_dir) else {
        return Vec::new();
    };
    let since = since_str.and_then(|value| NaiveDate::parse_from_str(value, "%Y-%m-%d").ok());
    let cold_cutoff = since.and_then(|date| date.checked_sub_days(Days::new(1)));

    let now_secs = chrono::Utc::now().timestamp();
    let mut db_candidates: Vec<(OsString, PathBuf, Option<FileStamp>)> = Vec::new();
    let mut wal_bases: HashSet<OsString> = HashSet::new();

    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(base) = name_str.strip_suffix("-wal") {
            // Record every existing `-wal` sidecar unconditionally: on Windows
            // NTFS, `FindNextFileW` directory entries can report a stale
            // `len == 0` while a writer holds an open handle. Direct
            // `FileStamp::from_path(&wal_path).filter(|s| s.len > 0)` below
            // still excludes true zero-byte WAL files without missing live
            // active writes.
            wal_bases.insert(OsString::from(base));
            continue;
        }
        if !name_str.ends_with(".db") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let dir_stamp = FileStamp::from_metadata(&meta);
        db_candidates.push((name, entry.path(), dir_stamp));
    }

    let mut files: Vec<(PathBuf, SqliteStamp)> = db_candidates
        .into_par_iter()
        .filter_map(|(name, path, dir_stamp)| {
            let has_wal_file = wal_bases.contains(&name);
            let dir_date = dir_stamp.and_then(FileStamp::local_date);
            // Stat every existing `-wal` directly so NTFS `FindNextFileW`
            // cannot mask an active writer with a cached `len == 0`. Once
            // confirmed 0 bytes, pre-window and untouched static `.db` files
            // avoid an extra `.db` metadata call.
            let (wal, wal_path_opt) = if has_wal_file {
                let wal_path = append_path_suffix(&path, "-wal");
                let wal_stamp = FileStamp::from_path(&wal_path).filter(|stamp| stamp.len > 0);
                (wal_stamp, Some(wal_path))
            } else {
                (None, None)
            };
            if wal.is_none() {
                if let (Some(cutoff), Some(date)) = (cold_cutoff, dir_date) {
                    if date < cutoff {
                        return None;
                    }
                }
            }
            let needs_direct_stat = wal.is_some()
                || dir_stamp.is_none_or(|s| now_secs.saturating_sub(s.mtime_secs) <= 300);
            let db_stamp = if needs_direct_stat {
                FileStamp::from_path(&path)?
            } else {
                dir_stamp?
            };
            let wal_salt = match (wal, wal_path_opt) {
                (Some(w), Some(ref wal_path)) => compute_wal_fingerprint(&path, wal_path, w.len),
                _ => 0,
            };
            let stamp = SqliteStamp {
                db: db_stamp,
                wal,
                wal_salt,
            };
            if let Some(since_date) = since {
                if stamp.newest_local_date().is_some_and(|date| date < since_date) {
                    return None;
                }
            }
            Some((path, stamp))
        })
        .collect();

    files.sort_by(|left, right| left.0.cmp(&right.0));
    files.dedup_by(|left, right| left.0 == right.0);
    files
}

/// Opens the conversation read-only so a running Antigravity keeps ownership of
/// the database.
fn open_readonly(path: &Path) -> Result<Connection, rusqlite::Error> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = connection.busy_timeout(Duration::from_millis(1000));
    Ok(connection)
}

fn is_shm_access_error(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::CannotOpen | rusqlite::ErrorCode::ReadOnly)
    )
}

fn open_readonly_or_sandbox_immutable(path: &Path) -> Result<Connection, String> {
    match open_readonly(path) {
        Ok(connection) => Ok(connection),
        Err(error) if is_shm_access_error(&error) => open_immutable(path),
        Err(error) => Err(format!(
            "could not open Antigravity conversation {}: {error}",
            path.display()
        )),
    }
}

fn open_immutable(path: &Path) -> Result<Connection, String> {
    let encoded = path
        .to_string_lossy()
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let uri = format!("file:{encoded}?immutable=1");
    Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| {
        format!(
            "could not open Antigravity database immutable {}: {error}",
            path.display()
        )
    })
}

fn table_columns(connection: &Connection, table: &str) -> HashSet<String> {
    connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .ok()
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(1))
                .ok()
                .map(|rows| rows.filter_map(Result::ok).collect::<HashSet<_>>())
        })
        .unwrap_or_default()
}

fn refresh_summary_records_cache(root: &Path, cache: &mut AntigravityCache) -> bool {
    let db_path = root.join("conversation_summaries.db");
    let Some(stamp) = SqliteStamp::from_path(&db_path) else {
        if cache.summaries.is_some() {
            cache.summaries = None;
            return true;
        }
        return false;
    };
    let path_key = db_path.to_string_lossy();
    if let Some(cached) = cache.summaries.as_ref() {
        if cached.path == path_key && cached.stamp == stamp {
            return false;
        }
    }
    let records = load_summary_records(root);
    cache.summaries = Some(CachedAgySummaries {
        path: path_key.into_owned(),
        stamp,
        records,
    });
    true
}

fn load_summary_records(root: &Path) -> HashMap<String, SummaryRecord> {
    let mut records = HashMap::new();
    let db_path = root.join("conversation_summaries.db");
    if !db_path.is_file() {
        return records;
    }
    let mut connection = match open_readonly_or_sandbox_immutable(&db_path) {
        Ok(connection) => connection,
        Err(_) => return records,
    };
    let mut columns = table_columns(&connection, "conversation_summaries");
    if columns.is_empty() {
        let probe_err = connection
            .prepare("SELECT 1 FROM sqlite_master LIMIT 1")
            .err();
        if probe_err.as_ref().is_some_and(is_shm_access_error) {
            if let Ok(fallback) = open_immutable(&db_path) {
                columns = table_columns(&fallback, "conversation_summaries");
                connection = fallback;
            }
        }
    }
    if columns.contains("conversation_id") {
        let select_col = |name: &str| {
            if columns.contains(name) {
                name.to_string()
            } else {
                format!("NULL AS {name}")
            }
        };
        let query = format!(
            "SELECT conversation_id, {}, {}, {}, {} FROM conversation_summaries",
            select_col("title"),
            select_col("parent_conversation_id"),
            select_col("agent_name"),
            select_col("workspace_uris"),
        );
        if let Ok(mut statement) = connection.prepare(&query) {
            if let Ok(rows) = statement.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            }) {
                for row in rows.filter_map(Result::ok) {
                    let (id, title, parent_id, agent_name, workspace_uris) = row;
                    let Some(id) = id.as_deref().and_then(nonempty_trimmed) else {
                        continue;
                    };
                    let workspace_key = workspace_uris
                        .as_deref()
                        .and_then(first_workspace_key_from_uris);
                    records.insert(
                        id,
                        SummaryRecord {
                            title: title.as_deref().and_then(nonempty_trimmed),
                            parent_conversation_id: parent_id.as_deref().and_then(nonempty_trimmed),
                            agent_name: agent_name.as_deref().and_then(nonempty_trimmed),
                            workspace_key,
                        },
                    );
                }
            }
        }
    }

    let parent_columns = table_columns(&connection, "conversation_parents");
    if parent_columns.contains("conversation_id") && parent_columns.contains("parent_id") {
        if let Ok(mut statement) =
            connection.prepare("SELECT conversation_id, parent_id FROM conversation_parents")
        {
            if let Ok(rows) = statement.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            }) {
                for (child_id, parent_id) in rows.filter_map(Result::ok) {
                    let Some(child_id) = child_id.as_deref().and_then(nonempty_trimmed) else {
                        continue;
                    };
                    let Some(parent_id) = parent_id.as_deref().and_then(nonempty_trimmed) else {
                        continue;
                    };
                    let entry = records.entry(child_id).or_default();
                    if entry.parent_conversation_id.is_none() {
                        entry.parent_conversation_id = Some(parent_id);
                    }
                }
            }
        }
    }
    records
}

pub(crate) fn step_started_at_ms(metadata: &[u8]) -> Option<i64> {
    proto::timestamp_ms(metadata, &[META_STARTED_AT])
}

fn first_workspace_key_from_uris(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(uris) = serde_json::from_str::<Vec<String>>(trimmed) {
        for uri in uris {
            if let Some(key) = strip_file_scheme(&uri).and_then(|value| normalize_workspace_key(&value))
            {
                return Some(key);
            }
        }
        return None;
    }
    strip_file_scheme(trimmed).and_then(|value| normalize_workspace_key(&value))
}

fn load_annotation_titles_cached(
    root: &Path,
    cache: &mut AntigravityCache,
    titles: &mut SessionTitleMap,
) -> bool {
    let Ok(entries) = fs::read_dir(root.join("annotations")) else {
        return false;
    };
    let mut dirty = false;
    let mut misses: Vec<(PathBuf, String, String, FileStamp)> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("pbtxt") {
            continue;
        }
        let Some(conversation_id) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(nonempty_trimmed)
        else {
            continue;
        };
        let Some(stamp) = entry
            .metadata()
            .ok()
            .and_then(|meta| FileStamp::from_metadata(&meta))
        else {
            continue;
        };
        let path_key = path.to_string_lossy().into_owned();
        if let Some(cached) = cache.annotations.get(&path_key) {
            if cached.stamp == stamp {
                if let Some(title) = cached.title.as_ref() {
                    titles.insert(("antigravity".to_string(), conversation_id), title.clone());
                }
                continue;
            }
        }
        misses.push((path, path_key, conversation_id, stamp));
    }
    if !misses.is_empty() {
        let parsed: Vec<(String, String, FileStamp, Option<Option<String>>)> = misses
            .par_iter()
            .map(|(path, path_key, conv_id, stamp)| {
                let res = fs::read_to_string(path)
                    .ok()
                    .map(|contents| parse_pbtxt_top_level_title(&contents));
                (path_key.clone(), conv_id.clone(), *stamp, res)
            })
            .collect();
        for (path_key, conversation_id, stamp, parsed_opt) in parsed {
            let Some(parsed_title) = parsed_opt else {
                continue;
            };
            if let Some(title) = parsed_title.as_ref() {
                titles.insert(("antigravity".to_string(), conversation_id), title.clone());
            }
            cache.annotations.insert(
                path_key,
                CachedAnnotationTitle {
                    stamp,
                    title: parsed_title,
                },
            );
            dirty = true;
        }
    }
    dirty
}

fn parse_pbtxt_top_level_title(contents: &str) -> Option<String> {
    for line in contents.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some(rest) = line.strip_prefix("title:") else {
            continue;
        };
        let quoted = rest.trim();
        if quoted.len() < 2 || !quoted.starts_with('"') || !quoted.ends_with('"') {
            continue;
        }
        let decoded = decode_pbtxt_string(&quoted[1..quoted.len() - 1]);
        if let Some(title) = nonempty_trimmed(&decoded) {
            return Some(title);
        }
    }
    None
}

fn decode_pbtxt_string(escaped: &str) -> String {
    let bytes = escaped.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'\\' || index + 1 >= bytes.len() {
            out.push(bytes[index]);
            index += 1;
            continue;
        }
        index += 1;
        match bytes[index] {
            b'0'..=b'7' => {
                let mut value = (bytes[index] - b'0') as u16;
                index += 1;
                for _ in 0..2 {
                    if index < bytes.len() && (b'0'..=b'7').contains(&bytes[index]) {
                        value = value * 8 + (bytes[index] - b'0') as u16;
                        index += 1;
                    } else {
                        break;
                    }
                }
                out.push((value & 0xff) as u8);
            }
            b'n' => {
                out.push(b'\n');
                index += 1;
            }
            b'r' => {
                out.push(b'\r');
                index += 1;
            }
            b't' => {
                out.push(b'\t');
                index += 1;
            }
            b'"' => {
                out.push(b'"');
                index += 1;
            }
            b'\'' => {
                out.push(b'\'');
                index += 1;
            }
            b'\\' => {
                out.push(b'\\');
                index += 1;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn nonempty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn resolve_lineage<'a>(
    conversation_id: &'a str,
    summaries: &'a HashMap<String, SummaryRecord>,
) -> (&'a str, Option<&'a SummaryRecord>, Option<&'a SummaryRecord>) {
    let own = summaries.get(conversation_id);
    let mut current = conversation_id;
    let mut visited = HashSet::new();
    visited.insert(current);
    for _ in 0..16 {
        let Some(parent) = summaries
            .get(current)
            .and_then(|record| record.parent_conversation_id.as_deref())
            .filter(|parent| !parent.is_empty() && *parent != current)
        else {
            break;
        };
        if !visited.insert(parent) {
            break;
        }
        current = parent;
    }
    let root = summaries.get(current);
    (current, own, root)
}

fn parse_conversation_file_raw(
    path: &Path,
    expected_stamp: Option<SqliteStamp>,
    now_secs: i64,
) -> Option<RawConversation> {
    // Closed historical databases with no non-empty `-wal` sidecar and untouched
    // for >60s can be opened with `?immutable=1`. This avoids SQLite WAL
    // recovery, `-shm` memory-mapping, and 0-byte `-wal` creation on Windows
    // (which otherwise triggers heavy NTFS locking & antivirus scans per file).
    // A post-read stamp check guarantees we fall back to `open_readonly` if a
    // writer happened to wake the database during the read.
    let can_try_immutable = expected_stamp.is_some_and(|stamp| {
        stamp.wal.is_none() && now_secs.saturating_sub(stamp.db.mtime_secs) > 60
    });
    if can_try_immutable {
        if let Ok(connection) = open_immutable(path) {
            if let Ok(steps) = read_steps(&connection) {
                let db_workspace_key = read_db_workspace_key(&connection);
                let generations = read_generations(&connection);
                drop(connection);
                if SqliteStamp::from_path(path) == expected_stamp {
                    let conversation_id = path
                        .file_stem()
                        .and_then(|value| value.to_str())
                        .unwrap_or("unknown");
                    let messages = build_raw_messages(conversation_id, &steps, &generations);
                    return Some(RawConversation {
                        db_workspace_key,
                        messages,
                    });
                }
            }
        }
    }

    let mut connection = open_readonly_or_sandbox_immutable(path).ok()?;
    let steps = match read_steps(&connection) {
        Ok(steps) => steps,
        Err(_) => {
            let probe_err = connection
                .prepare("SELECT 1 FROM sqlite_master LIMIT 1")
                .err();
            if !probe_err.as_ref().is_some_and(is_shm_access_error) {
                return None;
            }
            let fallback = open_immutable(path).ok()?;
            let steps = read_steps(&fallback).ok()?;
            connection = fallback;
            steps
        }
    };
    let conversation_id = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("unknown");
    let db_workspace_key = read_db_workspace_key(&connection);
    let generations = read_generations(&connection);
    let messages = build_raw_messages(conversation_id, &steps, &generations);
    Some(RawConversation {
        db_workspace_key,
        messages,
    })
}

fn read_db_workspace_key(connection: &Connection) -> Option<String> {
    let mut statement = connection
        .prepare("SELECT data FROM trajectory_metadata_blob LIMIT 1")
        .ok()?;
    let mut rows = statement.query([]).ok()?;
    let row = rows.next().ok()??;
    let blob = match row.get_ref(0).ok()? {
        ValueRef::Blob(bytes) => bytes,
        _ => return None,
    };
    let mut field_7: Option<proto::Value<'_>> = None;
    let mut field_1: Option<proto::Value<'_>> = None;
    for (number, value) in proto::fields(blob) {
        match number {
            7 => field_7 = Some(value),
            1 => field_1 = Some(value),
            _ => {}
        }
    }
    let raw = field_7
        .and_then(proto::Value::as_bytes)
        .and_then(proto::nonempty_utf8)
        .or_else(|| {
            field_1
                .and_then(proto::Value::as_bytes)
                .and_then(|nested| proto::string(nested, &[1]))
        })?;
    strip_file_scheme(raw).and_then(|value| normalize_workspace_key(&value))
}

fn strip_file_scheme(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let path = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    (!path.is_empty()).then(|| path.to_string())
}

fn read_steps(connection: &Connection) -> Result<Vec<StepRecord>, String> {
    // Only user-message (14), model-response (15), and conversation-start (23)
    // steps contribute prompt or output text; skipping `step_payload` for all
    // other step types avoids reading gigabytes of tool/file/screenshot BLOBs
    // and their SQLite overflow pages.
    let mut statement = connection
        .prepare(
            "SELECT idx, step_type, metadata, \
             CASE WHEN step_type IN (14, 15, 23) THEN step_payload ELSE NULL END \
             FROM steps ORDER BY idx",
        )
        .map_err(|error| format!("could not read Antigravity steps: {error}"))?;
    let mut rows = statement
        .query([])
        .map_err(|error| format!("could not read Antigravity steps: {error}"))?;

    let mut steps = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let Ok(index) = row.get::<_, i64>(0) else {
            continue;
        };
        let Ok(step_type) = row.get::<_, i64>(1) else {
            continue;
        };
        let metadata = match row.get_ref(2) {
            Ok(ValueRef::Blob(bytes)) => bytes,
            _ => &[],
        };
        let payload = match row.get_ref(3) {
            Ok(ValueRef::Blob(bytes)) => bytes,
            _ => &[],
        };
        let parsed_meta = parse_step_metadata(metadata);
        steps.push(StepRecord {
            index,
            step_type,
            started_at_ms: parsed_meta.started_at_ms,
            first_token_at_ms: parsed_meta.first_token_at_ms,
            finished_at_ms: parsed_meta.finished_at_ms,
            model_key: parsed_meta.model_key,
            usage: parsed_meta.usage,
            is_model_response: step_type == STEP_TYPE_MODEL_RESPONSE,
            prompt: read_prompt(step_type, payload),
            output: read_output(step_type, payload),
        });
    }
    Ok(steps)
}

#[derive(Default)]
struct ParsedStepMetadata {
    started_at_ms: Option<i64>,
    first_token_at_ms: Option<i64>,
    finished_at_ms: Option<i64>,
    model_key: Option<u64>,
    usage: Option<TokenBreakdown>,
}

/// Single-pass extraction of all needed fields from a `StepMetadata` protobuf
/// blob, honoring protobuf last-occurrence merge semantics.
fn parse_step_metadata(metadata: &[u8]) -> ParsedStepMetadata {
    if metadata.is_empty() {
        return ParsedStepMetadata::default();
    }
    let mut started_val: Option<proto::Value<'_>> = None;
    let mut first_token_val: Option<proto::Value<'_>> = None;
    let mut finished_val: Option<proto::Value<'_>> = None;
    let mut usage_val: Option<proto::Value<'_>> = None;
    let mut model_key_val: Option<proto::Value<'_>> = None;
    let mut title_usage_val: Option<proto::Value<'_>> = None;

    for (number, value) in proto::fields(metadata) {
        match number {
            META_STARTED_AT => started_val = Some(value),
            META_FIRST_TOKEN_AT => first_token_val = Some(value),
            META_FINISHED_AT => finished_val = Some(value),
            META_USAGE => usage_val = Some(value),
            META_MODEL_KEY => model_key_val = Some(value),
            META_TITLE_USAGE => title_usage_val = Some(value),
            _ => {}
        }
    }

    let started_at_ms = started_val
        .and_then(proto::Value::as_bytes)
        .and_then(proto::timestamp_ms_from_message);
    let first_token_at_ms = first_token_val
        .and_then(proto::Value::as_bytes)
        .and_then(proto::timestamp_ms_from_message);
    let finished_at_ms = finished_val
        .and_then(proto::Value::as_bytes)
        .and_then(proto::timestamp_ms_from_message);

    let direct_usage_bytes = usage_val.and_then(proto::Value::as_bytes);
    let (usage_model_key, direct_tokens) = match direct_usage_bytes {
        Some(bytes) => parse_usage_blob(bytes),
        None => (None, None),
    };
    let model_key = model_key_val
        .and_then(proto::Value::as_varint)
        .or(usage_model_key);
    let usage = if direct_usage_bytes.is_some() {
        direct_tokens
    } else {
        title_usage_val
            .and_then(proto::Value::as_bytes)
            .and_then(|bytes| proto::message(bytes, &[2]))
            .and_then(|bytes| parse_usage_blob(bytes).1)
    };

    ParsedStepMetadata {
        started_at_ms,
        first_token_at_ms,
        finished_at_ms,
        model_key,
        usage,
    }
}

fn parse_usage_blob(usage: &[u8]) -> (Option<u64>, Option<TokenBreakdown>) {
    let mut model_key_val: Option<proto::Value<'_>> = None;
    let mut input_val: Option<proto::Value<'_>> = None;
    let mut output_total_val: Option<proto::Value<'_>> = None;
    let mut cache_read_val: Option<proto::Value<'_>> = None;
    let mut reasoning_val: Option<proto::Value<'_>> = None;
    let mut output_text_val: Option<proto::Value<'_>> = None;

    for (number, value) in proto::fields(usage) {
        match number {
            USAGE_MODEL_KEY => model_key_val = Some(value),
            USAGE_INPUT => input_val = Some(value),
            USAGE_OUTPUT_TOTAL => output_total_val = Some(value),
            USAGE_CACHE_READ => cache_read_val = Some(value),
            USAGE_REASONING => reasoning_val = Some(value),
            USAGE_OUTPUT_TEXT => output_text_val = Some(value),
            _ => {}
        }
    }

    let as_i64 = |v: Option<proto::Value<'_>>| {
        v.and_then(proto::Value::as_varint)
            .and_then(|raw| i64::try_from(raw).ok())
    };
    let input = as_i64(input_val).unwrap_or_default().max(0);
    let cache_read = as_i64(cache_read_val).unwrap_or_default().max(0);
    let reasoning = as_i64(reasoning_val).unwrap_or_default().max(0);
    let output_total = as_i64(output_total_val).unwrap_or_default().max(0);
    // `USAGE_OUTPUT_TEXT` counts only the visible answer, so fall back to the
    // reported total minus reasoning when Antigravity omits it.
    let output = as_i64(output_text_val)
        .filter(|value| *value >= 0)
        .unwrap_or_else(|| output_total.saturating_sub(reasoning))
        .max(0);
    let tokens = TokenBreakdown {
        input,
        output,
        cache_read,
        cache_write: 0,
        reasoning,
    };
    (
        model_key_val.and_then(proto::Value::as_varint),
        (tokens.total() > 0).then_some(tokens),
    )
}

fn read_prompt(step_type: i64, payload: &[u8]) -> Option<String> {
    if payload.is_empty() {
        return None;
    }
    let text = match step_type {
        STEP_TYPE_USER_MESSAGE => {
            let user_msg = proto::message(payload, &[PAYLOAD_USER_MESSAGE])?;
            let mut field_2: Option<proto::Value<'_>> = None;
            let mut field_3: Option<proto::Value<'_>> = None;
            for (number, value) in proto::fields(user_msg) {
                match number {
                    2 => field_2 = Some(value),
                    3 => field_3 = Some(value),
                    _ => {}
                }
            }
            field_2
                .and_then(proto::Value::as_bytes)
                .and_then(proto::nonempty_utf8)
                .or_else(|| {
                    field_3
                        .and_then(proto::Value::as_bytes)
                        .and_then(|nested| proto::string(nested, &[1]))
                })
        }
        STEP_TYPE_CONVERSATION_START => proto::string(payload, &[PAYLOAD_CONVERSATION_START, 19]),
        _ => None,
    }?;
    Some(text.to_string())
}

fn read_output(step_type: i64, payload: &[u8]) -> Option<String> {
    if step_type != STEP_TYPE_MODEL_RESPONSE || payload.is_empty() {
        return None;
    }
    let response = proto::message(payload, &[PAYLOAD_MODEL_RESPONSE])?;
    let mut field_8: Option<proto::Value<'_>> = None;
    let mut field_3: Option<proto::Value<'_>> = None;
    for (number, value) in proto::fields(response) {
        match number {
            8 => field_8 = Some(value),
            3 => field_3 = Some(value),
            _ => {}
        }
    }
    let text = field_8
        .and_then(proto::Value::as_bytes)
        .and_then(proto::nonempty_utf8)
        .or_else(|| {
            field_3
                .and_then(proto::Value::as_bytes)
                .and_then(proto::nonempty_utf8)
        })?;
    Some(text.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ModelDescriptor {
    model_id: String,
    reasoning_effort: Option<String>,
    context_window: Option<i64>,
}

#[derive(Debug, Default)]
struct GenerationIndex {
    models: HashMap<u64, ModelDescriptor>,
    step_windows: HashMap<i64, i64>,
}

/// Maps Antigravity's numeric model key and step indices to the model identity
/// and live `maxContextTokens` budget recorded alongside each generation.
fn read_generations(connection: &Connection) -> GenerationIndex {
    let mut index = GenerationIndex::default();
    let Ok(mut statement) = connection
        .prepare("SELECT data FROM gen_metadata ORDER BY idx")
        .or_else(|_| connection.prepare("SELECT data FROM gen_metadata"))
    else {
        return index;
    };
    let Ok(mut rows) = statement.query([]) else {
        return index;
    };
    let mut step_indices = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let blob = match row.get_ref(0) {
            Ok(ValueRef::Blob(bytes)) => bytes,
            _ => continue,
        };
        let mut gen_val: Option<proto::Value<'_>> = None;
        step_indices.clear();
        for (number, value) in proto::fields(blob) {
            match number {
                GEN_CHAT_MODEL => gen_val = Some(value),
                GEN_STEP_INDICES => proto::push_repeated_integers(value, &mut step_indices),
                _ => {}
            }
        }
        let Some(generation) = gen_val.and_then(proto::Value::as_bytes) else {
            continue;
        };
        let mut fallback_key_val: Option<proto::Value<'_>> = None;
        let mut usage_val: Option<proto::Value<'_>> = None;
        let mut start_meta_val: Option<proto::Value<'_>> = None;
        let mut model_id_val: Option<proto::Value<'_>> = None;
        let mut display_name_val: Option<proto::Value<'_>> = None;
        for (number, value) in proto::fields(generation) {
            match number {
                CHAT_MODEL_KEY_FALLBACK => fallback_key_val = Some(value),
                CHAT_USAGE => usage_val = Some(value),
                CHAT_START_METADATA => start_meta_val = Some(value),
                CHAT_MODEL_ID => model_id_val = Some(value),
                CHAT_MODEL_DISPLAY_NAME => display_name_val = Some(value),
                _ => {}
            }
        }
        let context_window = start_meta_val
            .and_then(proto::Value::as_bytes)
            .and_then(|start| {
                proto::integer(start, &[START_CONTEXT_WINDOW_METADATA, CONTEXT_MAX_TOKENS])
            })
            .filter(|value| *value > 0);
        if let Some(window) = context_window {
            for &step_index in &step_indices {
                index.step_windows.insert(step_index, window);
            }
        }
        let Some(model) = model_id_val
            .and_then(proto::Value::as_bytes)
            .and_then(proto::nonempty_utf8)
        else {
            continue;
        };
        let display_name = display_name_val
            .and_then(proto::Value::as_bytes)
            .and_then(proto::nonempty_utf8);
        let key = usage_val
            .and_then(proto::Value::as_bytes)
            .and_then(|usage| proto::varint(usage, &[USAGE_MODEL_KEY]))
            .or_else(|| fallback_key_val.and_then(proto::Value::as_varint));
        if let Some(key) = key {
            index
                .models
                .entry(key)
                .and_modify(|entry| {
                    if context_window.is_some() {
                        entry.context_window = context_window;
                    }
                })
                .or_insert_with(|| parse_generation_model(model, display_name, context_window));
        }
    }
    index
}

fn parse_generation_model(
    raw_model: &str,
    display_name: Option<&str>,
    context_window: Option<i64>,
) -> ModelDescriptor {
    let reasoning_effort = display_name
        .and_then(reasoning_effort_from_model)
        .or_else(|| reasoning_effort_from_model(raw_model))
        .or_else(|| match raw_model.trim().to_ascii_lowercase().as_str() {
            "gemini-4-argon-d" | "gemini-3.8-flash-n" => Some("high".to_string()),
            _ => None,
        });
    let model_id = normalize_antigravity_model_id(raw_model, display_name);
    ModelDescriptor {
        model_id,
        reasoning_effort,
        context_window,
    }
}

fn normalize_antigravity_model_id(raw_model: &str, display_name: Option<&str>) -> String {
    let trimmed = raw_model.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "gemini-4-argon-d" => return "gemini-4-argon".to_string(),
        "gemini-3.8-flash-n" => return "gemini-3.8-flash".to_string(),
        _ => {}
    }
    if let Some(display) = display_name {
        if reasoning_effort_from_model(display).is_some() {
            if let Some((base_label, _)) = display
                .trim()
                .strip_suffix(')')
                .and_then(|value| value.rsplit_once('('))
            {
                let slug = base_label
                    .split_whitespace()
                    .map(|word| word.to_ascii_lowercase())
                    .collect::<Vec<_>>()
                    .join("-");
                if !slug.is_empty() && lower.starts_with(&format!("{slug}-")) {
                    return slug;
                }
            }
        }
    }
    normalize_model_for_grouping(trimmed)
}

fn build_raw_messages(
    conversation_id: &str,
    steps: &[StepRecord],
    generations: &GenerationIndex,
) -> Vec<UnifiedMessage> {
    let mut messages = Vec::new();
    let mut pending_prompt: Option<String> = None;
    let mut turn_started_at_ms: Option<i64> = None;
    let mut awaiting_turn_start = false;

    for step in steps {
        if let Some(prompt) = step.prompt.as_deref() {
            // A conversation opens with the same text on both the user step and
            // the title step; keep the first one so the turn is not restarted.
            if step.step_type == STEP_TYPE_USER_MESSAGE || pending_prompt.is_none() {
                pending_prompt = Some(prompt.to_string());
                turn_started_at_ms = step.started_at_ms;
                awaiting_turn_start = true;
            }
        }
        let Some(tokens) = step.usage.clone() else {
            continue;
        };
        let Some(timestamp) = step.finished_at_ms.or(step.started_at_ms) else {
            continue;
        };
        let descriptor = resolve_model(step, &generations.models);
        let prompt_tokens = tokens
            .input
            .max(0)
            .saturating_add(tokens.cache_read.max(0))
            .saturating_add(tokens.cache_write.max(0));
        let mut message = UnifiedMessage::new_with_agent(
            "antigravity",
            descriptor.model_id.clone(),
            provider_for_model(&descriptor.model_id),
            conversation_id,
            timestamp,
            tokens,
            0.0,
            None,
        );
        message.reasoning_effort = descriptor.reasoning_effort;
        message.prompt_tokens = Some(prompt_tokens);
        message.context_window = generations
            .step_windows
            .get(&step.index)
            .copied()
            .or(descriptor.context_window);
        message.physical_session_id = Some(conversation_id.to_string());
        message.model_duration_ms = step
            .started_at_ms
            .zip(step.finished_at_ms)
            .map(|(started, ended)| ended - started)
            .filter(|duration| *duration > 0);
        let first_token_at_ms = step.first_token_at_ms.filter(|first| {
            step.started_at_ms.is_none_or(|started| *first >= started)
                && step.finished_at_ms.is_none_or(|ended| *first <= ended)
        });
        message.time_to_first_token_ms = step
            .started_at_ms
            .zip(first_token_at_ms)
            .map(|(started, first)| first - started);
        message.dedup_key = Some(format!("antigravity:{conversation_id}:{}", step.index));
        message.set_output_preview(
            step.output
                .as_deref()
                .and_then(content_preview_from_str),
        );
        if awaiting_turn_start && step.is_model_response {
            message.is_turn_start = true;
            message.duration_ms = turn_started_at_ms
                .map(|started| timestamp - started)
                .filter(|duration| *duration > 0);
            message.set_content_preview(
                pending_prompt
                    .as_deref()
                    .and_then(content_preview_from_str),
            );
            awaiting_turn_start = false;
        }
        messages.push(message);
    }
    messages
}

/// Antigravity records no model key on its own title and summary requests. A
/// conversation is pinned to one model in practice, so fall back to that model
/// and only report `unknown` when the conversation used several.
fn resolve_model(step: &StepRecord, models: &HashMap<u64, ModelDescriptor>) -> ModelDescriptor {
    if let Some(model) = step.model_key.and_then(|key| models.get(&key)) {
        return model.clone();
    }
    let mut distinct_ids = models
        .values()
        .map(|entry| entry.model_id.as_str())
        .collect::<Vec<_>>();
    distinct_ids.sort();
    distinct_ids.dedup();
    match distinct_ids.as_slice() {
        [model_id] => {
            let mut distinct_efforts = models
                .values()
                .map(|entry| entry.reasoning_effort.as_deref())
                .collect::<Vec<_>>();
            distinct_efforts.sort();
            distinct_efforts.dedup();
            let reasoning_effort = match distinct_efforts.as_slice() {
                [Some(effort)] => Some((*effort).to_string()),
                _ => None,
            };
            let mut distinct_windows = models
                .values()
                .filter_map(|entry| entry.context_window)
                .collect::<Vec<_>>();
            distinct_windows.sort_unstable();
            distinct_windows.dedup();
            let context_window = match distinct_windows.as_slice() {
                [window] => Some(*window),
                _ => None,
            };
            ModelDescriptor {
                model_id: (*model_id).to_string(),
                reasoning_effort,
                context_window,
            }
        }
        _ => ModelDescriptor {
            model_id: "unknown".to_string(),
            reasoning_effort: None,
            context_window: None,
        },
    }
}

fn provider_for_model(model_id: &str) -> &'static str {
    if model_id.to_ascii_lowercase().starts_with("claude") {
        "anthropic"
    } else {
        "google"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn encode_varint_field(number: u32, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        encode_varint(u64::from(number << 3), &mut out);
        encode_varint(value, &mut out);
        out
    }

    fn encode_bytes_field(number: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_varint(u64::from((number << 3) | 2), &mut out);
        encode_varint(payload.len() as u64, &mut out);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn reads_live_context_window_from_gen_metadata() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute("CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)", [])
            .unwrap();

        let mut packed_steps = Vec::new();
        encode_varint(10, &mut packed_steps);
        encode_varint(11, &mut packed_steps);

        let context_meta = encode_varint_field(CONTEXT_MAX_TOKENS, 512_000);
        let start_meta = encode_bytes_field(START_CONTEXT_WINDOW_METADATA, &context_meta);
        let usage = encode_varint_field(USAGE_MODEL_KEY, 1437);
        let mut chat_model = Vec::new();
        chat_model.extend(encode_bytes_field(CHAT_USAGE, &usage));
        chat_model.extend(encode_bytes_field(CHAT_START_METADATA, &start_meta));
        chat_model.extend(encode_bytes_field(CHAT_MODEL_ID, b"gemini-4-hydrogen-medium"));
        chat_model.extend(encode_bytes_field(
            CHAT_MODEL_DISPLAY_NAME,
            b"Gemini 4 Hydrogen (Medium)",
        ));

        let mut gen_blob = Vec::new();
        gen_blob.extend(encode_bytes_field(GEN_STEP_INDICES, &packed_steps));
        gen_blob.extend(encode_bytes_field(GEN_CHAT_MODEL, &chat_model));
        connection
            .execute("INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)", [&gen_blob])
            .unwrap();

        let generations = read_generations(&connection);
        assert_eq!(generations.step_windows.get(&10), Some(&512_000));
        assert_eq!(generations.step_windows.get(&11), Some(&512_000));
        assert_eq!(
            generations.models.get(&1437).and_then(|m| m.context_window),
            Some(512_000)
        );
    }

    #[test]
    fn resolves_side_question_and_nested_subagent_lineage_via_conversation_parents() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-agy-lineage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since( std::time::UNIX_EPOCH )
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("conversation_summaries.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                parent_conversation_id TEXT,
                agent_name TEXT,
                workspace_uris TEXT
            );
            CREATE TABLE conversation_parents (
                conversation_id TEXT PRIMARY KEY,
                parent_id TEXT NOT NULL
            ) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('root-1', 'Main Task', '', '', '[\"file:///tmp/repo\"]')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_parents VALUES ('side-1', 'root-1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('sub-1', '', 'side-1', 'research', '[]')",
            [],
        )
        .unwrap();
        drop(conn);

        let summaries = load_summary_records(&dir);
        let (side_root, _, side_root_rec) = resolve_lineage("side-1", &summaries);
        assert_eq!(side_root, "root-1");
        assert_eq!(side_root_rec.and_then(|r| r.title.as_deref()), Some("Main Task"));

        let (sub_root, sub_own, _) = resolve_lineage("sub-1", &summaries);
        assert_eq!(sub_root, "root-1");
        assert_eq!(sub_own.and_then(|r| r.agent_name.as_deref()), Some("research"));

        let _ = fs::remove_dir_all(&dir);
    }
}
