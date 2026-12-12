mod messages;
mod parser;

pub(crate) use messages::{human_message_text, message_content_text};

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use rayon::prelude::*;
use serde_json::Value;

use crate::cache::{
    CachedCodexFile, CachedCodexIdentity as CodexSessionIdentity, CachedCodexTitleIndex,
    CodexCache, FileStamp,
};
use crate::pricing::CodexPricing;
use crate::usage::{CostSource, ServiceTier, UnifiedMessage};
use crate::SessionTitleMap;

#[derive(Debug, Clone, Default)]
pub struct LocalParseOptions {
    pub home_dir: Option<String>,
    pub use_env_roots: bool,
    pub since: Option<String>,
    pub until: Option<String>,
}

/// Parse local Codex usage without consulting Tokscale code, directories, or
/// pricing state.
pub fn parse_local_codex_messages(
    options: LocalParseOptions,
    pricing: &CodexPricing,
) -> Result<Vec<UnifiedMessage>, String> {
    let mut ephemeral_cache = CodexCache::default();
    let (messages, _, _) =
        parse_local_codex_cached(&options, None, pricing, &mut ephemeral_cache)?;
    Ok(messages)
}

/// Parses Codex sessions using the per-file incremental cache and returns both
/// the priced messages and the `physical_id -> upstream_id` map extracted during
/// the first pass (avoiding any second or third file open).
pub(crate) fn parse_local_codex_cached(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
    pricing: &CodexPricing,
    cache: &mut CodexCache,
) -> Result<(Vec<UnifiedMessage>, HashMap<String, String>, bool), String> {
    let discovered = discover_codex_files_with_stamps(options, root_override)?;
    let mut dirty = false;
    let mut misses: Vec<(usize, &Path, FileStamp)> = Vec::new();
    for (idx, (path, stamp)) in discovered.iter().enumerate() {
        let key = path.to_string_lossy();
        let hit = cache
            .files
            .get(key.as_ref())
            .is_some_and(|cached| cached.stamp == *stamp);
        if !hit {
            misses.push((idx, path.as_path(), *stamp));
        }
    }

    if !misses.is_empty() {
        let parsed_misses = misses
            .par_iter()
            .map(|&(idx, path, stamp)| (idx, stamp, parser::parse_codex_file(path).ok()))
            .collect::<Vec<_>>();
        for (idx, stamp, parsed_opt) in parsed_misses {
            if let Some(parsed) = parsed_opt {
                let key = discovered[idx].0.to_string_lossy().into_owned();
                cache.files.insert(
                    key,
                    CachedCodexFile {
                        stamp,
                        messages: parsed.messages,
                        service_tier_snapshots: parsed.service_tier_snapshots,
                        identity: parsed.identity,
                    },
                );
                dirty = true;
            }
        }
    }

    let mut messages = Vec::new();
    let mut seen_dedup_keys = HashSet::new();
    let mut service_tier_snapshots_by_physical = HashMap::new();
    let mut identities = Vec::new();

    for (path, _) in &discovered {
        let path_text = path.to_string_lossy();
        let Some(cached) = cache.files.get(path_text.as_ref()) else {
            continue;
        };
        if let Some(physical_id) = path.file_stem().and_then(|stem| stem.to_str()) {
            service_tier_snapshots_by_physical.insert(
                physical_id.to_string(),
                cached.service_tier_snapshots.clone(),
            );
        }
        if let Some(identity) = cached.identity.as_ref() {
            identities.push(identity.clone());
        }
        let path_owned = path_text.into_owned();
        for raw_msg in &cached.messages {
            let mut message = raw_msg.clone();
            message.session_path = Some(path_owned.clone());
            message.refresh_derived_fields();
            if message
                .dedup_key
                .as_ref()
                .is_some_and(|key| !seen_dedup_keys.insert(key.clone()))
            {
                continue;
            }
            messages.push(message);
        }
    }

    let upstream_by_physical = assign_subagent_messages_to_root_sessions(
        &mut messages,
        identities,
        &service_tier_snapshots_by_physical,
    );
    for message in &mut messages {
        apply_pricing(message, pricing);
    }
    if let Some(since) = options.since.as_deref() {
        messages.retain(|message| message.date.as_str() >= since);
    }
    if let Some(until) = options.until.as_deref() {
        messages.retain(|message| message.date.as_str() <= until);
    }
    Ok((messages, upstream_by_physical, dirty))
}

pub(crate) fn load_codex_session_titles_cached(
    messages: &[UnifiedMessage],
    session_index_path: &Path,
    upstream_by_physical: &HashMap<String, String>,
    cache: &mut CodexCache,
) -> (SessionTitleMap, bool) {
    let Some(stamp) = FileStamp::from_path(session_index_path) else {
        return (HashMap::new(), false);
    };
    let mut dirty = false;
    let path_key = session_index_path.to_string_lossy();
    let hit = cache
        .title_index
        .as_ref()
        .is_some_and(|cached| cached.path == path_key && cached.stamp == stamp);
    if !hit {
        let titles = read_codex_title_index(session_index_path);
        cache.title_index = Some(CachedCodexTitleIndex {
            path: path_key.into_owned(),
            stamp,
            titles,
        });
        dirty = true;
    }
    let Some(titles_by_upstream) = cache.title_index.as_ref().map(|c| &c.titles) else {
        return (HashMap::new(), dirty);
    };
    if titles_by_upstream.is_empty() {
        return (HashMap::new(), dirty);
    }

    let mut seen_paths = HashSet::new();
    let mut titles_by_session = HashMap::new();
    for message in messages {
        if message.client != "codex" {
            continue;
        }
        let Some(path) = message.session_path.as_deref() else {
            continue;
        };
        let physical = message
            .physical_session_id
            .as_deref()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| Path::new(path).file_stem().and_then(|s| s.to_str()))
            .unwrap_or(&message.session_id);
        if physical != message.session_id || !seen_paths.insert(path) {
            continue;
        }
        let Some(upstream_id) = upstream_by_physical.get(physical) else {
            continue;
        };
        if let Some(title) = titles_by_upstream.get(upstream_id) {
            titles_by_session.insert(
                ("codex".to_string(), message.session_id.clone()),
                title.clone(),
            );
        }
    }
    (titles_by_session, dirty)
}

fn read_codex_title_index(path: &Path) -> HashMap<String, String> {
    let Some(reader) = fs::File::open(path).ok().map(BufReader::new) else {
        return HashMap::new();
    };
    let mut titles = HashMap::new();
    for line in reader.lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (Some(id), Some(title)) = (
            entry.get("id").and_then(Value::as_str),
            entry.get("thread_name").and_then(Value::as_str),
        ) else {
            continue;
        };
        let title = title.trim();
        if !id.is_empty() && !title.is_empty() {
            titles.insert(id.to_string(), title.to_string());
        }
    }
    titles
}

fn apply_pricing(message: &mut UnifiedMessage, pricing: &CodexPricing) {
    message.cost = 0.0;
    message.token_costs = None;
    message.cost_source = CostSource::Unknown;
    if let Some(token_costs) = pricing.calculate_token_costs_with_service_tier(
        &message.model_id,
        &message.tokens,
        message.service_tier,
        message.billing,
    ) {
        message.cost = token_costs.total();
        message.token_costs = Some(token_costs);
        message.cost_source = CostSource::Estimated;
    }
}

fn discover_codex_files_with_stamps(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
) -> Result<Vec<(PathBuf, FileStamp)>, String> {
    let codex_home = if let Some(override_root) = root_override {
        override_root.to_path_buf()
    } else {
        let home = options
            .home_dir
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .ok_or("could not resolve the home directory")?;
        if options.home_dir.is_none() && options.use_env_roots {
            std::env::var_os("CODEX_HOME")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"))
        } else {
            home.join(".codex")
        }
    };

    let sessions_dir = codex_home.join("sessions");
    let archived_dir = codex_home.join("archived_sessions");
    let (mut raw_files, archived_files) = rayon::join(
        || collect_jsonl_files_parallel(&sessions_dir),
        || collect_jsonl_files_shallow(&archived_dir),
    );
    raw_files.extend(archived_files);

    let since = options
        .since
        .as_deref()
        .and_then(crate::usage::parse_ymd_fast);
    let cold_cutoff = since.and_then(|date| date.checked_sub_days(chrono::Days::new(1)));
    let candidates: Vec<(PathBuf, Option<NaiveDate>)> = raw_files
        .into_iter()
        .filter_map(|(path, dir_stamp)| {
            let start_date = since.and_then(|_| session_start_date_hint(&path, &sessions_dir));
            if let (Some(cutoff), Some(start), Some(dir_date)) = (
                cold_cutoff,
                start_date,
                dir_stamp.and_then(FileStamp::local_date),
            ) {
                if start < cutoff && dir_date < cutoff {
                    return None;
                }
            }
            Some((path, start_date))
        })
        .collect();
    // Direct `fs::metadata()` stat in parallel for every in-window candidate so
    // NTFS `FindNextFileW` directory entry caching cannot mask appended turns on
    // long-lived open `.jsonl` session handles.
    let mut files: Vec<(PathBuf, FileStamp)> = candidates
        .into_par_iter()
        .filter_map(|(path, start_date)| {
            let stamp = FileStamp::from_path(&path)?;
            if let (Some(since_date), Some(start)) = (since, start_date) {
                if let Some(modified_date) = stamp.local_date() {
                    if !date_hints_may_overlap_since(start, modified_date, since_date) {
                        return None;
                    }
                }
            }
            Some((path, stamp))
        })
        .collect();
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files.dedup_by(|left, right| left.0 == right.0);
    Ok(files)
}

fn date_hints_may_overlap_since(
    start_date: NaiveDate,
    modified_date: NaiveDate,
    since: NaiveDate,
) -> bool {
    start_date >= since || modified_date >= since
}

fn session_start_date_hint(path: &Path, sessions_dir: &Path) -> Option<NaiveDate> {
    if let Ok(relative) = path.strip_prefix(sessions_dir) {
        let mut components = relative.components();
        let year = components.next()?.as_os_str().to_str()?;
        let month = components.next()?.as_os_str().to_str()?;
        let day = components.next()?.as_os_str().to_str()?;
        if year.len() == 4 && month.len() == 2 && day.len() == 2 {
            let mut buf = [0u8; 10];
            buf[0..4].copy_from_slice(year.as_bytes());
            buf[4] = b'-';
            buf[5..7].copy_from_slice(month.as_bytes());
            buf[7] = b'-';
            buf[8..10].copy_from_slice(day.as_bytes());
            if let Ok(text) = std::str::from_utf8(&buf) {
                if let Some(date) = crate::usage::parse_ymd_fast(text) {
                    return Some(date);
                }
            }
        }
    }

    date_from_filename(path.file_name()?.to_str()?)
}

fn date_from_filename(filename: &str) -> Option<NaiveDate> {
    let bytes = filename.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    for start in 0..=bytes.len() - 10 {
        let candidate = &bytes[start..start + 10];
        if candidate[4] != b'-' || candidate[7] != b'-' {
            continue;
        }
        if let Ok(candidate) = std::str::from_utf8(candidate) {
            if let Some(date) = crate::usage::parse_ymd_fast(candidate) {
                return Some(date);
            }
        }
    }
    None
}

fn collect_jsonl_files_shallow(directory: &Path) -> Vec<(PathBuf, Option<FileStamp>)> {
    let mut files = Vec::new();
    collect_jsonl_files(directory, &mut files);
    files
}

fn collect_jsonl_files_parallel(directory: &Path) -> Vec<(PathBuf, Option<FileStamp>)> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut subdirs = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !file_type.is_symlink() {
            subdirs.push(entry.path());
        } else if file_type.is_file() {
            let name = entry.file_name();
            if name.to_str().is_some_and(|s| s.ends_with(".jsonl")) {
                let dir_stamp = entry
                    .metadata()
                    .ok()
                    .and_then(|meta| FileStamp::from_metadata(&meta));
                files.push((entry.path(), dir_stamp));
            }
        }
    }
    // Expand one level deeper (year -> month dirs) before fanning out across
    // rayon so `sessions/YYYY/MM/DD` scans complete in ~1-2ms instead of ~9ms.
    let mut work_dirs = Vec::new();
    for sub in subdirs {
        let Ok(sub_entries) = fs::read_dir(&sub) else {
            continue;
        };
        for entry in sub_entries.filter_map(Result::ok) {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() && !file_type.is_symlink() {
                work_dirs.push(entry.path());
            } else if file_type.is_file() {
                let name = entry.file_name();
                if name.to_str().is_some_and(|s| s.ends_with(".jsonl")) {
                    let dir_stamp = entry
                        .metadata()
                        .ok()
                        .and_then(|meta| FileStamp::from_metadata(&meta));
                    files.push((entry.path(), dir_stamp));
                }
            }
        }
    }
    let nested: Vec<Vec<(PathBuf, Option<FileStamp>)>> = work_dirs
        .par_iter()
        .map(|dir| {
            let mut local = Vec::new();
            collect_jsonl_files(dir, &mut local);
            local
        })
        .collect();
    for chunk in nested {
        files.extend(chunk);
    }
    files
}

fn collect_jsonl_files(directory: &Path, files: &mut Vec<(PathBuf, Option<FileStamp>)>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !file_type.is_symlink() {
            collect_jsonl_files(&entry.path(), files);
        } else if file_type.is_file() {
            let name = entry.file_name();
            if name.to_str().is_some_and(|s| s.ends_with(".jsonl")) {
                let dir_stamp = entry
                    .metadata()
                    .ok()
                    .and_then(|meta| FileStamp::from_metadata(&meta));
                files.push((entry.path(), dir_stamp));
            }
        }
    }
}

/// Resolve explicit Codex subagent lineage after replay filtering and global
/// deduplication. Adapted from tokscale-core's MIT-licensed implementation.
fn assign_subagent_messages_to_root_sessions(
    messages: &mut [UnifiedMessage],
    mut identities: Vec<CodexSessionIdentity>,
    service_tier_snapshots_by_physical: &HashMap<
        String,
        Vec<parser::ServiceTierSnapshot>,
    >,
) -> HashMap<String, String> {
    identities.sort_by(|left, right| left.physical_id.cmp(&right.physical_id));

    let upstream_by_physical = identities
        .iter()
        .map(|identity| (identity.physical_id.clone(), identity.upstream_id.clone()))
        .collect::<HashMap<_, _>>();
    let mut physical_by_upstream = HashMap::new();
    let mut parent_by_upstream = HashMap::new();

    for message in messages.iter() {
        if let Some(upstream_id) = upstream_by_physical.get(&message.session_id) {
            physical_by_upstream
                .entry(upstream_id.clone())
                .or_insert_with(|| message.session_id.clone());
        }
    }
    for identity in &identities {
        physical_by_upstream
            .entry(identity.upstream_id.clone())
            .or_insert_with(|| identity.physical_id.clone());
        if let Some(parent_id) = identity.subagent_parent_id.as_ref() {
            parent_by_upstream
                .entry(identity.upstream_id.clone())
                .or_insert_with(|| parent_id.clone());
        }
    }

    inherit_standalone_subagent_service_tiers(
        messages,
        &identities,
        &physical_by_upstream,
        &parent_by_upstream,
        service_tier_snapshots_by_physical,
    );

    let mut root_by_physical = HashMap::new();
    for identity in &identities {
        let mut current = identity.upstream_id.as_str();
        let mut visited = HashSet::new();
        let mut logical_root = None;
        loop {
            if !visited.insert(current.to_string()) {
                break;
            }
            let Some(parent) = parent_by_upstream.get(current) else {
                logical_root = physical_by_upstream.get(current).cloned();
                break;
            };
            if !physical_by_upstream.contains_key(parent) {
                logical_root = Some(parent.clone());
                break;
            }
            current = parent;
        }
        if let Some(logical_root) = logical_root {
            root_by_physical.insert(identity.physical_id.clone(), logical_root);
        }
    }

    for message in messages {
        if let Some(upstream_id) = upstream_by_physical.get(&message.session_id) {
            message.is_subagent = parent_by_upstream.contains_key(upstream_id);
        }
        if let Some(root_session_id) = root_by_physical.get(&message.session_id) {
            message.session_id.clone_from(root_session_id);
        }
    }

    upstream_by_physical
}

/// Newer standalone subagent logs carry parent lineage but may omit their own
/// thread-settings event. Fill only all-unknown children from the parent's
/// exact tier at spawn time; an explicit child tier always remains authoritative.
fn inherit_standalone_subagent_service_tiers(
    messages: &mut [UnifiedMessage],
    identities: &[CodexSessionIdentity],
    physical_by_upstream: &HashMap<String, String>,
    parent_by_upstream: &HashMap<String, String>,
    service_tier_snapshots_by_physical: &HashMap<
        String,
        Vec<parser::ServiceTierSnapshot>,
    >,
) {
    let mut ordered_subagents = identities
        .iter()
        .filter(|identity| identity.subagent_parent_id.is_some())
        .map(|identity| {
            (
                lineage_depth(&identity.upstream_id, parent_by_upstream),
                identity,
            )
        })
        .collect::<Vec<_>>();
    ordered_subagents.sort_by(|(left_depth, left), (right_depth, right)| {
        left_depth
            .cmp(right_depth)
            .then_with(|| {
                left.started_at_ms
                    .unwrap_or(i64::MAX)
                    .cmp(&right.started_at_ms.unwrap_or(i64::MAX))
            })
            .then_with(|| left.physical_id.cmp(&right.physical_id))
    });

    for (_, identity) in ordered_subagents {
        let child_has_messages = messages
            .iter()
            .any(|message| message.session_id == identity.physical_id);
        let child_has_explicit_tier = messages.iter().any(|message| {
            message.session_id == identity.physical_id
                && message.service_tier != ServiceTier::Unknown
        });
        if !child_has_messages || child_has_explicit_tier {
            continue;
        }

        let Some(parent_upstream_id) = identity.subagent_parent_id.as_ref() else {
            continue;
        };
        let Some(parent_physical_id) = physical_by_upstream.get(parent_upstream_id) else {
            continue;
        };
        let child_started_at_ms = identity.started_at_ms.or_else(|| {
            earliest_session_message_start(messages, &identity.physical_id)
        });
        let Some(child_started_at_ms) = child_started_at_ms else {
            continue;
        };
        let Some(inherited_tier) = service_tier_at(
            messages,
            parent_physical_id,
            child_started_at_ms,
            service_tier_snapshots_by_physical
                .get(parent_physical_id)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        ) else {
            continue;
        };

        for message in messages.iter_mut().filter(|message| {
            message.session_id == identity.physical_id
                && message.service_tier == ServiceTier::Unknown
        }) {
            message.service_tier = inherited_tier;
        }
    }
}

fn lineage_depth(
    upstream_id: &str,
    parent_by_upstream: &HashMap<String, String>,
) -> usize {
    let mut current = upstream_id;
    let mut visited = HashSet::new();
    let mut depth = 0_usize;
    while visited.insert(current.to_string()) {
        let Some(parent) = parent_by_upstream.get(current) else {
            break;
        };
        depth = depth.saturating_add(1);
        current = parent;
    }
    depth
}

fn earliest_session_message_start(
    messages: &[UnifiedMessage],
    physical_id: &str,
) -> Option<i64> {
    messages
        .iter()
        .filter(|message| message.session_id == physical_id)
        .map(|message| {
            message
                .duration_ms
                .filter(|duration| *duration > 0)
                .map_or(message.timestamp, |duration| {
                    message.timestamp.saturating_sub(duration)
                })
        })
        .min()
}

fn service_tier_at(
    messages: &[UnifiedMessage],
    physical_id: &str,
    timestamp_ms: i64,
    snapshots: &[parser::ServiceTierSnapshot],
) -> Option<ServiceTier> {
    if !snapshots.is_empty() {
        if let Some(snapshot) = snapshots
            .iter()
            .filter(|snapshot| snapshot.timestamp_ms <= timestamp_ms)
            .max_by_key(|snapshot| snapshot.timestamp_ms)
        {
            return (snapshot.tier != ServiceTier::Unknown).then_some(snapshot.tier);
        }
        let first_tier = snapshots[0].tier;
        return (first_tier != ServiceTier::Unknown
            && snapshots
                .iter()
                .all(|snapshot| snapshot.tier == first_tier))
        .then_some(first_tier);
    }

    if let Some(message) = messages
        .iter()
        .filter(|message| {
            message.session_id == physical_id && message.timestamp <= timestamp_ms
        })
        .max_by_key(|message| message.timestamp)
    {
        return (message.service_tier != ServiceTier::Unknown)
            .then_some(message.service_tier);
    }

    let mut tiers = messages
        .iter()
        .filter(|message| message.session_id == physical_id)
        .map(|message| message.service_tier);
    let first_tier = tiers.next()?;
    (first_tier != ServiceTier::Unknown && tiers.all(|tier| tier == first_tier))
        .then_some(first_tier)
}
