//! Claude Code JSONL parsing adapted from tokscale-core's MIT-licensed parser.
//!
//! Claude Code's transcript schema is not a stable public contract, so this
//! module deliberately keeps all compatibility handling behind one adapter.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::NaiveDate;
use rayon::prelude::*;
use serde_json::Value;

use crate::cache::{CachedClaudeDesktopRecord, CachedClaudeFile, ClaudeCache, FileStamp};
use crate::pricing::AnthropicPricing;
use crate::usage::{
    content_preview_from_str, normalize_reasoning_effort, normalize_workspace_key,
    workspace_label_from_key, CacheWriteBreakdown, CostSource, TokenBreakdown, UnifiedMessage,
};
use crate::{RequestDetail, SessionTitleMap};

const INTERNAL_USER_PREFIXES: [&str; 8] = [
    "<local-command-stdout>",
    "<local-command-stderr>",
    "<command-name>",
    "<command-message>",
    "<system-reminder>",
    "<bash-input>",
    "<bash-stdout>",
    "<bash-stderr>",
];

#[derive(Debug, Clone, Default)]
pub struct LocalParseOptions {
    pub home_dir: Option<String>,
    pub use_env_roots: bool,
    pub since: Option<String>,
    pub until: Option<String>,
}

pub fn parse_local_claude_messages(
    options: LocalParseOptions,
    pricing: &AnthropicPricing,
) -> Result<Vec<UnifiedMessage>, String> {
    let mut ephemeral_cache = ClaudeCache::default();
    let (messages, _, _) =
        parse_local_claude_cached(&options, None, pricing, &mut ephemeral_cache, false)?;
    Ok(messages)
}

pub(crate) fn parse_local_claude_cached(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
    pricing: &AnthropicPricing,
    cache: &mut ClaudeCache,
    include_titles: bool,
) -> Result<(Vec<UnifiedMessage>, SessionTitleMap, bool), String> {
    let discovered = discover_claude_files_with_stamps(options, root_override)?;
    let (desktop, mut dirty) =
        desktop_session_metadata_cached(options.home_dir.as_deref(), cache);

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
            .map(|&(idx, path, stamp)| (idx, stamp, parse_claude_file_with_title(path)))
            .collect::<Vec<_>>();
        for (idx, stamp, (file_messages, custom_title)) in parsed_misses {
            let key = discovered[idx].0.to_string_lossy().into_owned();
            cache.files.insert(
                key,
                CachedClaudeFile {
                    stamp,
                    messages: file_messages,
                    custom_title,
                },
            );
            dirty = true;
        }
    }

    let mut messages = Vec::new();
    let mut seen_dedup_keys = HashSet::new();
    let mut titles = SessionTitleMap::new();
    let mut seen_title_paths = HashSet::new();
    let since = options.since.as_deref();
    let until = options.until.as_deref();

    for (path, _) in &discovered {
        let path_text = path.to_string_lossy();
        let Some(cached) = cache.files.get(path_text.as_ref()) else {
            continue;
        };
        let path_owned = path_text.into_owned();
        for raw_msg in &cached.messages {
            let mut message = raw_msg.clone();
            message.session_path = Some(path_owned.clone());
            message.refresh_derived_fields();
            if let Some(current_id) = desktop.aliases.get(&message.session_id) {
                message.session_id.clone_from(current_id);
            }
            if message.reasoning_effort.is_none() {
                if let Some(effort) = desktop.efforts.get(&message.session_id) {
                    message.reasoning_effort = Some(effort.clone());
                }
            }
            if message
                .dedup_key
                .as_ref()
                .is_some_and(|key| !seen_dedup_keys.insert(key.clone()))
            {
                continue;
            }
            if let Some(since) = since {
                if message.date.as_str() < since {
                    continue;
                }
            }
            if let Some(until) = until {
                if message.date.as_str() > until {
                    continue;
                }
            }
            split_thinking_from_output(&mut message.tokens);
            if let Some(costs) = pricing.calculate_token_costs_with_cache_writes(
                &message.model_id,
                &message.tokens,
                message.cache_write_breakdown.as_ref(),
            ) {
                message.cost = costs.total();
                message.token_costs = Some(costs);
                message.cost_source = CostSource::Estimated;
            }
            if include_titles
                && !message.is_subagent
                && seen_title_paths.insert(path_owned.clone())
            {
                if let Some(title) = cached.custom_title.as_ref() {
                    let key = ("claude".to_string(), message.session_id.clone());
                    let is_current = message
                        .physical_session_id
                        .as_deref()
                        .unwrap_or(&message.session_id)
                        == message.session_id;
                    if is_current {
                        titles.insert(key, title.clone());
                    } else {
                        titles.entry(key).or_insert_with(|| title.clone());
                    }
                }
            }
            messages.push(message);
        }
    }

    if include_titles {
        for (session_id, title) in desktop.titles {
            titles
                .entry(("claude".to_string(), session_id))
                .or_insert(title);
        }
    }
    Ok((messages, titles, dirty))
}

struct DesktopSessionMetadata {
    aliases: HashMap<String, String>,
    efforts: HashMap<String, String>,
    titles: HashMap<String, String>,
}

// Desktop can replace its CLI session ID while retaining the same conversation.
// Only its explicit prior-ID mapping joins transcripts; shared titles or replayed
// messages also occur in independent forks and cannot establish this relation.
fn desktop_session_metadata_cached(
    home_dir: Option<&str>,
    cache: &mut ClaudeCache,
) -> (DesktopSessionMetadata, bool) {
    let mut dirty = false;
    let mut pending: Vec<PathBuf> = claude_desktop_support_roots(home_dir)
        .into_iter()
        .map(|root| root.join("claude-code-sessions"))
        .collect();
    let mut candidates: HashMap<String, HashSet<String>> = HashMap::new();
    let mut efforts: HashMap<String, String> = HashMap::new();
    let mut titles: HashMap<String, String> = HashMap::new();

    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if !kind.is_file() || path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            let Some(stamp) = FileStamp::from_path(&path) else {
                continue;
            };
            let path_key = path.to_string_lossy();
            let hit = cache
                .desktop_files
                .get(path_key.as_ref())
                .is_some_and(|cached| cached.stamp == stamp);
            if !hit {
                let parsed = parse_claude_desktop_record(&path, stamp);
                cache
                    .desktop_files
                    .insert(path_key.as_ref().to_string(), parsed);
                dirty = true;
            }
            let Some(record) = cache.desktop_files.get(path_key.as_ref()) else {
                continue;
            };
            if !record.is_local_session {
                continue;
            }
            let Some(current) = record.cli_session_id.as_deref() else {
                continue;
            };
            if let Some(effort) = record.effort.as_ref() {
                efforts.insert(current.to_string(), effort.clone());
            }
            if let Some(title) = record.title.as_ref() {
                titles.insert(current.to_string(), title.clone());
            }
            for prior in &record.prior_cli_session_ids {
                if prior != current {
                    candidates
                        .entry(prior.clone())
                        .or_default()
                        .insert(current.to_string());
                }
            }
        }
    }
    let aliases = candidates
        .into_iter()
        .filter_map(|(prior, targets)| {
            (targets.len() == 1).then(|| (prior, targets.into_iter().next().unwrap()))
        })
        .collect();
    (
        DesktopSessionMetadata {
            aliases,
            efforts,
            titles,
        },
        dirty,
    )
}

fn parse_claude_desktop_record(path: &Path, stamp: FileStamp) -> CachedClaudeDesktopRecord {
    let Some(record) = fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
    else {
        return CachedClaudeDesktopRecord {
            stamp,
            is_local_session: false,
            cli_session_id: None,
            effort: None,
            title: None,
            prior_cli_session_ids: Vec::new(),
        };
    };
    let is_local_session = record
        .get("sessionId")
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with("local_"));
    if !is_local_session {
        return CachedClaudeDesktopRecord {
            stamp,
            is_local_session: false,
            cli_session_id: None,
            effort: None,
            title: None,
            prior_cli_session_ids: Vec::new(),
        };
    }
    let cli_session_id = record
        .get("cliSessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let effort = record
        .get("effort")
        .and_then(Value::as_str)
        .and_then(normalize_reasoning_effort);
    let title = record
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let prior_cli_session_ids = record
        .get("priorCliSessionIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    CachedClaudeDesktopRecord {
        stamp,
        is_local_session: true,
        cli_session_id,
        effort,
        title,
        prior_cli_session_ids,
    }
}

/// Maps each Desktop session's current CLI session ID to its sidebar title.
///
/// Desktop usually repeats the title as a transcript `custom-title` record,
/// but some sessions, such as those spawned from a project channel, keep it
/// only in the session index.
pub fn desktop_session_titles(home_dir: Option<&str>) -> HashMap<String, String> {
    desktop_session_records(home_dir).into_iter().filter_map(|record| {
        let id = record.get("cliSessionId").and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        let title = record.get("title").and_then(Value::as_str)
            .map(str::trim).filter(|title| !title.is_empty())?;
        Some((id.to_string(), title.to_string()))
    }).collect()
}

/// Lists existing Claude Desktop support directories (containing
/// `claude-code-sessions`, `Local Storage/leveldb`, `logs/main.log`).
pub fn claude_desktop_support_roots(home_dir: Option<&str>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let home = home_dir
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from));

    if home_dir.is_none() {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            candidates.push(local_app_data.join("Claude-3p"));
            candidates.push(local_app_data.join("Claude"));
            let packages = local_app_data.join("Packages");
            if let Ok(entries) = fs::read_dir(&packages) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if name_str.starts_with("Claude_") {
                        candidates.push(entry.path().join("LocalCache/Roaming/Claude"));
                    }
                }
            }
        }
        if let Some(app_data) = std::env::var_os("APPDATA").map(PathBuf::from) {
            candidates.push(app_data.join("Claude"));
        }
    }

    if let Some(home) = home {
        candidates.push(home.join("AppData/Local/Claude-3p"));
        candidates.push(home.join("AppData/Roaming/Claude"));
        candidates.push(home.join("AppData/Local/Claude"));
        candidates.push(home.join("Library/Application Support/Claude"));
        candidates.push(home.join("Library/Application Support/Claude-3p"));
        candidates.push(home.join(".config/Claude"));
    }

    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|dir| dir.is_dir() && seen.insert(dir.clone()))
        .collect()
}

/// Picks the most recently active Claude Desktop support root among `roots`.
pub fn pick_active_claude_support_dir(roots: &[PathBuf]) -> Option<PathBuf> {
    fn dir_activity_score(root: &Path) -> u128 {
        let mut best: u128 = 0;
        let bump = |path: &Path, best: &mut u128| {
            if let Ok(meta) = fs::metadata(path) {
                if let Ok(modified) = meta.modified() {
                    if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                        *best = (*best).max(dur.as_millis());
                    }
                }
            }
        };
        bump(&root.join("logs/main.log"), &mut best);
        bump(&root.join("claude-code-sessions"), &mut best);
        let leveldb = root.join("Local Storage/leveldb");
        bump(&leveldb, &mut best);
        if let Ok(entries) = fs::read_dir(&leveldb) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("log") {
                    bump(&p, &mut best);
                }
            }
        }
        best
    }

    roots
        .iter()
        .max_by_key(|root| dir_activity_score(root))
        .cloned()
}

/// Resolves a CLI session UUID or Desktop `local_...` ID to its Desktop `local_...` session ID.
pub fn resolve_claude_desktop_session_id(session_or_cli_id: &str, home_dir: Option<&str>) -> Option<String> {
    let target = session_or_cli_id.trim();
    if target.is_empty() {
        return None;
    }
    let mut best: Option<(u128, String)> = None;
    for root in claude_desktop_support_roots(home_dir) {
        let mut pending = vec![root.join("claude-code-sessions")];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = fs::read_dir(directory) else { continue };
            for entry in entries.filter_map(Result::ok) {
                let Ok(kind) = entry.file_type() else { continue };
                let path = entry.path();
                if kind.is_dir() {
                    pending.push(path);
                    continue;
                }
                if !kind.is_file() || path.extension().and_then(|v| v.to_str()) != Some("json") {
                    continue;
                }
                let Some(record) = fs::read(&path)
                    .ok()
                    .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
                else {
                    continue;
                };
                let Some(sess_id) = record
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .filter(|id| id.starts_with("local_"))
                else {
                    continue;
                };
                let matches = sess_id == target
                    || record.get("cliSessionId").and_then(Value::as_str) == Some(target)
                    || record
                        .get("priorCliSessionIds")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(target)));
                if !matches {
                    continue;
                }
                let modified = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                if best.as_ref().is_none_or(|(prev, _)| modified >= *prev) {
                    best = Some((modified, sess_id.to_string()));
                }
            }
        }
    }
    best.map(|(_, id)| id)
}

/// Reads Claude Desktop's index records for local Code sessions.
fn desktop_session_records(home_dir: Option<&str>) -> Vec<Value> {
    let mut pending: Vec<PathBuf> = claude_desktop_support_roots(home_dir)
        .into_iter()
        .map(|root| root.join("claude-code-sessions"))
        .collect();
    let mut records = Vec::new();
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(directory) else { continue };
        for entry in entries.filter_map(Result::ok) {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if !kind.is_file() || path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Some(record) = fs::read(&path).ok()
                .and_then(|data| serde_json::from_slice::<Value>(&data).ok()) else { continue };
            if record.get("sessionId").and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("local_")) {
                records.push(record);
            }
        }
    }
    records
}

pub fn extract_request_detail(
    session_path: &Path,
    start_ms: i64,
    end_ms: i64,
) -> Result<RequestDetail, String> {
    if start_ms > end_ms {
        return Err("request start must not be after request end".to_string());
    }
    let file = fs::File::open(session_path).map_err(|error| {
        format!(
            "could not open Claude Code session {}: {error}",
            session_path.display()
        )
    })?;

    let mut prompts = PromptReader::new(session_path);
    let mut prompt = None;
    let mut output = Vec::new();
    let mut seen_messages = HashSet::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(timestamp) = entry_timestamp_ms(&entry) else {
            continue;
        };
        if timestamp < start_ms || timestamp > end_ms {
            continue;
        }

        match entry.get("type").and_then(Value::as_str) {
            Some("user") if prompt.is_none() => {
                prompt = prompts.prompt(&entry);
            }
            Some("assistant") => {
                let message = entry.get("message").unwrap_or(&entry);
                let dedup = message
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| entry.get("uuid").and_then(Value::as_str));
                if dedup.is_some_and(|id| !seen_messages.insert(id.to_string())) {
                    continue;
                }
                if let Some(text) = message_content_text(message.get("content")) {
                    output.push(text);
                }
            }
            _ => {}
        }
    }

    Ok(RequestDetail {
        prompt,
        output: (!output.is_empty()).then(|| output.join("\n\n")),
    })
}

fn discover_claude_files_with_stamps(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
) -> Result<Vec<(PathBuf, FileStamp)>, String> {
    let claude_home = if let Some(override_root) = root_override {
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
            std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"))
        } else {
            home.join(".claude")
        }
    };

    let mut raw_files = Vec::new();
    collect_jsonl_files(&claude_home.join("projects"), &mut raw_files);
    let since = options
        .since
        .as_deref()
        .and_then(|value| NaiveDate::parse_from_str(value, "%Y-%m-%d").ok());
    let mut files = Vec::with_capacity(raw_files.len());
    for path in raw_files {
        let Some(stamp) = FileStamp::from_path(&path) else {
            continue;
        };
        if let Some(since_date) = since {
            if stamp.local_date().is_some_and(|date| date < since_date) {
                continue;
            }
        }
        files.push((path, stamp));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files.dedup_by(|left, right| left.0 == right.0);
    Ok(files)
}

fn collect_jsonl_files(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !file_type.is_symlink() {
            collect_jsonl_files(&path, files);
        } else if file_type.is_file()
            && path.extension().and_then(|extension| extension.to_str()) == Some("jsonl")
            && path.file_name().and_then(|name| name.to_str()) != Some("journal.jsonl")
        {
            files.push(path);
        }
    }
}

fn parse_claude_file_with_title(path: &Path) -> (Vec<UnifiedMessage>, Option<String>) {
    let Ok(file) = fs::File::open(path) else {
        return (Vec::new(), None);
    };
    let physical_session_id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("unknown")
        .to_string();
    let fallback_timestamp = file_modified_timestamp_ms(path);
    let fallback_workspace = workspace_from_path(path);
    let mut logical_session_id = physical_session_id.clone();
    let mut is_subagent = false;
    let mut agent = None;
    let mut workspace = fallback_workspace;
    let mut prompts = PromptReader::new(path);
    let mut pending_prompt = None;
    let mut pending_turn_start = false;
    let mut request_started_at = None;
    let mut api_request_started_at = HashMap::new();
    let mut api_request_effort = HashMap::new();
    let mut last_model = None;
    let mut last_provider = None;
    let mut last_effort = None;
    let mut messages: Vec<UnifiedMessage> = Vec::new();
    let mut dedup_indices = HashMap::new();
    let mut custom_title: Option<String> = None;

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if entry.get("type").and_then(Value::as_str) == Some("custom-title") {
            if let Some(value) = entry.get("customTitle").and_then(Value::as_str) {
                let value = value.trim();
                custom_title = (!value.is_empty()).then(|| value.to_string());
            }
            continue;
        }

        // Claude Code logs each API call as an `api-request` entry; an
        // assistant entry names its call by `requestRef`. Subagent transcripts
        // tag these entries with the parent session and no `isSidechain`, so
        // record them before the session filter below.
        if entry.get("type").and_then(Value::as_str) == Some("api-request") {
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                if let Some(timestamp) = entry_timestamp_ms(&entry) {
                    api_request_started_at.insert(id.to_string(), timestamp);
                }
                if let Some(effort) = extract_api_request_effort(&entry) {
                    api_request_effort.insert(id.to_string(), effort);
                }
            }
            continue;
        }

        let is_sidechain = entry
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_sidechain {
            is_subagent = true;
            if let Some(parent) = entry
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                logical_session_id = parent.to_string();
            }
            if agent.is_none() {
                agent = resolve_agent_name(path, &entry);
            }
        }
        if !is_sidechain
            && entry
                .get("sessionId")
                .and_then(Value::as_str)
                .is_some_and(|session_id| session_id != physical_session_id)
        {
            continue;
        }
        if let Some(cwd) = entry
            .get("cwd")
            .and_then(Value::as_str)
            .and_then(normalize_workspace_key)
        {
            workspace = (Some(cwd.clone()), workspace_label_from_key(&cwd));
        }

        let entry_type = entry.get("type").and_then(Value::as_str);
        // The summary written after a context compaction carries a timestamp
        // from before the compaction, so it neither starts a request nor a turn.
        if entry.get("isCompactSummary").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if matches!(entry_type, Some("user" | "tool_result")) {
            request_started_at = entry_timestamp_ms(&entry).or(request_started_at);
            if entry_type == Some("user") {
                if let Some(prompt) = prompts.prompt(&entry) {
                    pending_prompt = Some(prompt);
                    pending_turn_start = true;
                }
            }
            continue;
        }
        if entry_type != Some("assistant") {
            continue;
        }

        let message = entry.get("message").unwrap_or(&entry);
        let Some(usage) = message.get("usage").or_else(|| entry.get("usage")) else {
            continue;
        };
        let raw_model = message
            .get("model")
            .and_then(Value::as_str)
            .or_else(|| entry.get("model").and_then(Value::as_str))
            .map(str::to_string)
            .or_else(|| last_model.clone());
        let Some(raw_model) = raw_model else {
            continue;
        };
        last_model = Some(raw_model.clone());

        let explicit_provider = provider_hint(&entry, message).or_else(|| last_provider.clone());
        if explicit_provider.is_some() {
            last_provider.clone_from(&explicit_provider);
        }
        let provider = canonical_provider(explicit_provider.as_deref(), &raw_model);
        let model = canonical_model(&raw_model);
        let reasoning_effort = extract_entry_effort(&entry, message)
            .or_else(|| {
                entry
                    .get("requestRef")
                    .and_then(Value::as_str)
                    .and_then(|id| api_request_effort.get(id).cloned())
            })
            .or_else(|| last_effort.clone());
        if reasoning_effort.is_some() {
            last_effort.clone_from(&reasoning_effort);
        }
        let timestamp = entry_timestamp_ms(&entry).unwrap_or(fallback_timestamp);
        let request_id = entry.get("requestId").and_then(Value::as_str);
        let message_id = message.get("id").and_then(Value::as_str);
        // The API call starts when it is sent; the request window still starts
        // at the user or tool result entry that holds the prompt.
        let model_started_at = entry
            .get("requestRef")
            .and_then(Value::as_str)
            .and_then(|id| api_request_started_at.get(id).copied())
            .or(request_started_at);
        // The message id encodes when the server began its response, giving
        // TTFT relative to the API call start while TPS spans the full call.
        let response_started_at = message_id
            .and_then(|id| prefixed_uuid_v7_timestamp_ms(id, "msg_01"))
            .filter(|started_at| {
                *started_at <= timestamp
                    && model_started_at.is_none_or(|call_started_at| *started_at >= call_started_at)
            });
        let time_to_first_token_ms = model_started_at
            .zip(response_started_at)
            .map(|(model_started_at, response_started_at)| response_started_at - model_started_at);
        let generation_started_at = model_started_at.or(response_started_at);
        let tokens = TokenBreakdown {
            input: integer(usage.get("input_tokens")).max(0),
            output: integer(usage.get("output_tokens")).max(0),
            cache_read: integer(usage.get("cache_read_input_tokens")).max(0),
            cache_write: integer(usage.get("cache_creation_input_tokens")).max(0),
            reasoning: thinking_tokens(usage),
        };
        let cache_write_breakdown = cache_write_breakdown(usage);
        if tokens.total() == 0 {
            continue;
        }

        let dedup_key = message_id.map(|message_id| {
            request_id
                .map(|request_id| format!("claude:{message_id}:{request_id}"))
                .unwrap_or_else(|| format!("claude:message:{message_id}"))
        });
        if let Some(index) = dedup_key
            .as_ref()
            .and_then(|key| dedup_indices.get(key))
            .copied()
        {
            merge_streaming_duplicate(
                &mut messages[index],
                &tokens,
                cache_write_breakdown.as_ref(),
                reasoning_effort.as_deref(),
                timestamp,
                request_started_at,
                generation_started_at,
                message.get("content"),
            );
            continue;
        }

        // Claude bills the prompt across three disjoint buckets and records no
        // context window, so the prompt total is their sum and capacity is
        // resolved later from the pricing catalog.
        let prompt_tokens = tokens
            .input
            .max(0)
            .saturating_add(tokens.cache_read.max(0))
            .saturating_add(tokens.cache_write.max(0));
        let mut unified = UnifiedMessage::new_with_agent(
            "claude",
            model,
            provider,
            logical_session_id.clone(),
            timestamp,
            tokens,
            0.0,
            agent.clone(),
        );
        unified.prompt_tokens = Some(prompt_tokens);
        unified.physical_session_id = Some(physical_session_id.clone());
        unified.cache_write_breakdown = cache_write_breakdown;
        unified.reasoning_effort = reasoning_effort;
        unified.is_subagent = is_subagent;
        unified.dedup_key.clone_from(&dedup_key);
        unified.duration_ms = request_started_at
            .map(|started_at| timestamp.saturating_sub(started_at))
            .filter(|duration| *duration > 0);
        unified.model_duration_ms = generation_started_at
            .map(|started_at| timestamp.saturating_sub(started_at))
            .filter(|duration| *duration > 0);
        unified.time_to_first_token_ms = time_to_first_token_ms;
        unified.is_turn_start = pending_turn_start;
        unified.set_content_preview(pending_prompt.take());
        unified.set_output_preview(
            message_content_text(message.get("content"))
                .and_then(|text| content_preview_from_str(&text)),
        );
        unified.set_workspace(workspace.0.clone(), workspace.1.clone());
        if let Some(key) = dedup_key {
            dedup_indices.insert(key, messages.len());
        }
        messages.push(unified);
        pending_turn_start = false;
        request_started_at = None;
    }
    (messages, custom_title)
}

fn merge_streaming_duplicate(
    existing: &mut UnifiedMessage,
    tokens: &TokenBreakdown,
    cache_write_breakdown: Option<&CacheWriteBreakdown>,
    reasoning_effort: Option<&str>,
    timestamp: i64,
    request_started_at: Option<i64>,
    generation_started_at: Option<i64>,
    content: Option<&Value>,
) {
    existing.tokens.input = existing.tokens.input.max(tokens.input);
    existing.tokens.output = existing.tokens.output.max(tokens.output);
    existing.tokens.cache_read = existing.tokens.cache_read.max(tokens.cache_read);
    existing.tokens.cache_write = existing.tokens.cache_write.max(tokens.cache_write);
    existing.tokens.reasoning = existing.tokens.reasoning.max(tokens.reasoning);
    if existing.reasoning_effort.is_none() {
        existing.reasoning_effort = reasoning_effort.map(str::to_string);
    }
    if let Some(incoming) = cache_write_breakdown {
        let existing = existing
            .cache_write_breakdown
            .get_or_insert_with(CacheWriteBreakdown::default);
        existing.five_minute = existing.five_minute.max(incoming.five_minute);
        existing.one_hour = existing.one_hour.max(incoming.one_hour);
    }
    if timestamp >= existing.timestamp {
        let start = existing
            .duration_ms
            .map(|duration| existing.timestamp.saturating_sub(duration))
            .or(request_started_at);
        let generation_start = existing
            .model_duration_ms
            .map(|duration| existing.timestamp.saturating_sub(duration))
            .or(generation_started_at)
            .or(start);
        existing.timestamp = timestamp;
        existing.refresh_derived_fields();
        existing.duration_ms = start
            .map(|started_at| timestamp.saturating_sub(started_at))
            .filter(|duration| *duration > 0);
        existing.model_duration_ms = generation_start
            .map(|started_at| timestamp.saturating_sub(started_at))
            .filter(|duration| *duration > 0);
        if let Some(preview) =
            message_content_text(content).and_then(|text| content_preview_from_str(&text))
        {
            existing.set_output_preview(Some(preview));
        }
    }
}

/// Reads Claude's thinking-token count from an assistant `usage` object.
fn thinking_tokens(usage: &Value) -> i64 {
    integer(
        usage
            .get("output_tokens_details")
            .and_then(|details| details.get("thinking_tokens")),
    )
    .max(0)
}

fn extract_entry_effort(entry: &Value, message: &Value) -> Option<String> {
    for candidate in [
        entry.get("perTurnEffort"),
        entry.get("effort"),
        entry.get("reasoningEffort"),
        message.get("perTurnEffort"),
        message.get("effort"),
        message.get("reasoningEffort"),
    ] {
        if let Some(normalized) = candidate
            .and_then(Value::as_str)
            .and_then(normalize_reasoning_effort)
        {
            return Some(normalized);
        }
    }
    None
}

fn extract_api_request_effort(entry: &Value) -> Option<String> {
    let params = entry.get("params")?;
    for candidate in [
        params
            .get("output_config")
            .and_then(|config| config.get("effort")),
        params.get("effort"),
        params
            .get("reasoning")
            .and_then(|reasoning| reasoning.get("effort")),
    ] {
        if let Some(normalized) = candidate
            .and_then(Value::as_str)
            .and_then(normalize_reasoning_effort)
        {
            return Some(normalized);
        }
    }
    None
}

/// Moves Claude's thinking tokens out of the raw output total.
///
/// Anthropic reports `output_tokens_details.thinking_tokens` as a subset of the
/// billed `output_tokens`, while TokenBar presents output and reasoning as
/// disjoint buckets. Both are billed at the output rate, so splitting them
/// leaves the estimate unchanged and keeps the token rows summing to the raw
/// output total exactly once. Streaming snapshots are merged before this runs,
/// so it sees each request's final counts.
fn split_thinking_from_output(tokens: &mut TokenBreakdown) {
    let reasoning = tokens.reasoning.max(0);
    if reasoning > 0 && reasoning <= tokens.output {
        tokens.output -= reasoning;
        tokens.reasoning = reasoning;
        return;
    }
    // An inconsistent breakdown cannot be split into disjoint buckets without
    // inflating the request. Keep the raw output total and drop the unusable
    // reasoning detail.
    tokens.reasoning = 0;
}

fn cache_write_breakdown(usage: &Value) -> Option<CacheWriteBreakdown> {
    let cache_creation = usage.get("cache_creation")?;
    let breakdown = CacheWriteBreakdown {
        five_minute: integer(cache_creation.get("ephemeral_5m_input_tokens")).max(0),
        one_hour: integer(cache_creation.get("ephemeral_1h_input_tokens")).max(0),
    };
    (breakdown.five_minute > 0 || breakdown.one_hour > 0).then_some(breakdown)
}

/// Reads the prompt that opened each turn of one transcript.
///
/// Claude Desktop project channels wrap turns in XML envelopes. `<wake>`
/// carries the channel message that woke the session. `<relay>` carries a
/// coordinator session's note, sometimes with the user messages it cites.
/// When it cites none, the human message behind it arrives as a `<wake>` with
/// the same `current-time`, possibly queued after the relay turn starts, so
/// those wakes are read from the whole file on first use.
struct PromptReader<'a> {
    path: &'a Path,
    wake_prompts: Option<HashMap<String, String>>,
}

impl<'a> PromptReader<'a> {
    fn new(path: &'a Path) -> Self {
        Self {
            path,
            wake_prompts: None,
        }
    }

    fn prompt(&mut self, entry: &Value) -> Option<String> {
        // Claude Code adds meta user entries, such as a loaded skill's body or
        // a pasted image's path, inside the turn they belong to. Only meta
        // entries submitted as a prompt, like a coordinator relay or a
        // scheduled task, open a turn of their own.
        if entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            && entry.get("promptSource").is_none()
        {
            return None;
        }
        let content = entry
            .get("message")
            .and_then(|message| message.get("content"))
            .or_else(|| entry.get("content"))?;
        match content {
            Value::String(text) => self.text(text),
            Value::Array(blocks) => {
                let text = blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .filter_map(|text| self.text(text))
                    .collect::<Vec<_>>()
                    .join("\n");
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        }
    }

    fn text(&mut self, text: &str) -> Option<String> {
        let text = text.trim();
        if text.is_empty()
            || INTERNAL_USER_PREFIXES
                .iter()
                .any(|prefix| text.starts_with(prefix))
        {
            return None;
        }
        if let Some((_, body)) = leading_element(text, "wake") {
            return wake_message(body);
        }
        if let Some((_, body)) = leading_element(text, "project_claude_message") {
            return self.text(body);
        }
        if let Some((attributes, body)) = leading_element(text, "relay") {
            return envelope_elements(body, "cited")
                .filter(|(attributes, _)| attribute(attributes, "author") == Some("user"))
                .last()
                .and_then(|(_, body)| channel_message(body))
                .or_else(|| {
                    attribute(attributes, "current-time")
                        .and_then(|current_time| self.wake_prompt(current_time))
                })
                .or_else(|| element_text(body, "note").map(|note| xml_unescape(&note)));
        }
        // A finished background task reports back with a `<task-notification>`;
        // its summary, plus a Monitor event's output, is what the turn answers.
        if let Some((_, body)) = leading_element(text, "task-notification") {
            let text = ["summary", "event"]
                .into_iter()
                .filter_map(|name| element_text(body, name))
                .collect::<Vec<_>>()
                .join("\n");
            return (!text.is_empty()).then_some(text);
        }
        Some(text.to_string())
    }

    fn wake_prompt(&mut self, current_time: &str) -> Option<String> {
        let path = self.path;
        self.wake_prompts
            .get_or_insert_with(|| read_wake_prompts(path))
            .get(current_time)
            .cloned()
    }
}

/// Maps the `current-time` of each queued or delivered `<wake>` to its message.
fn read_wake_prompts(path: &Path) -> HashMap<String, String> {
    let mut prompts = HashMap::new();
    let Ok(file) = fs::File::open(path) else {
        return prompts;
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if !line.contains("<wake") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let content = entry
            .get("message")
            .and_then(|message| message.get("content"))
            .or_else(|| entry.get("content"));
        let Some(text) = message_content_text(content) else {
            continue;
        };
        let Some((attributes, body)) = leading_element(text.trim(), "wake") else {
            continue;
        };
        if let (Some(current_time), Some(message)) =
            (attribute(attributes, "current-time"), wake_message(body))
        {
            prompts.entry(current_time.to_string()).or_insert(message);
        }
    }
    prompts
}

/// Returns the channel message that triggered a `<wake>` envelope.
fn wake_message(body: &str) -> Option<String> {
    let messages = envelope_elements(body, "message").collect::<Vec<_>>();
    messages
        .iter()
        .find(|(attributes, _)| attribute(attributes, "trigger") == Some("true"))
        .or_else(|| {
            messages
                .iter()
                .rev()
                .find(|(attributes, _)| attribute(attributes, "from") == Some("human"))
        })
        .and_then(|(_, body)| channel_message(body))
}

/// Reads one channel message. A reply starts with a `<!-- reply N -->` marker
/// and the quoted lines it answers; the text after them is the prompt.
fn channel_message(body: &str) -> Option<String> {
    let text = xml_unescape(&dedent(body)?);
    let mut lines = text.lines().peekable();
    if lines
        .next_if(|line| line.starts_with("<!-- reply ") && line.ends_with("-->"))
        .is_some()
    {
        while lines
            .next_if(|line| line.starts_with('>') || line.trim().is_empty())
            .is_some()
        {}
        let reply = lines.collect::<Vec<_>>().join("\n");
        if !reply.trim().is_empty() {
            return Some(reply.trim().to_string());
        }
    }
    Some(text)
}

/// Returns the element `text` starts with when it opens with `<name ...>`.
fn leading_element<'a>(text: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let rest = text.strip_prefix('<')?.strip_prefix(name)?;
    if !rest.starts_with(|ch: char| ch == '>' || ch.is_whitespace()) {
        return None;
    }
    envelope_elements(text, name).next()
}

/// Yields `(attributes, body)` for each `<name ...>body</name>` element.
/// Envelopes never nest same-named elements, so the first closing tag ends
/// the element.
fn envelope_elements<'a>(
    text: &'a str,
    name: &str,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut rest = text;
    std::iter::from_fn(move || loop {
        let start = rest.find(&open)?;
        let after = &rest[start + open.len()..];
        if !after.starts_with(|ch: char| ch == '>' || ch.is_whitespace()) {
            rest = after;
            continue;
        }
        let open_end = after.find('>')?;
        let body = &after[open_end + 1..];
        let body_end = body.find(&close)?;
        rest = &body[body_end + close.len()..];
        return Some((&after[..open_end], &body[..body_end]));
    })
}

fn element_text(text: &str, name: &str) -> Option<String> {
    envelope_elements(text, name)
        .next()
        .and_then(|(_, body)| dedent(body))
}

fn attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    let start = attributes.find(&format!(" {name}=\""))? + name.len() + 3;
    let value = &attributes[start..];
    value.find('"').map(|end| &value[..end])
}

/// Removes the indentation an envelope adds around element text.
fn dedent(body: &str) -> Option<String> {
    let indent = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start_matches([' ', '\t']).len())
        .min()?;
    let text = body
        .lines()
        .map(|line| line.get(indent..).unwrap_or("").trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Desktop channel envelopes are XML, so their text arrives escaped.
fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn message_content_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => (!text.trim().is_empty()).then(|| text.to_string()),
        Value::Array(blocks) => {
            let text = blocks
                .iter()
                .filter(|block| {
                    block
                        .get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|kind| matches!(kind, "text" | "output_text"))
                })
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn entry_timestamp_ms(entry: &Value) -> Option<i64> {
    let value = entry
        .get("timestamp")
        .or_else(|| entry.get("created_at"))
        .or_else(|| entry.get("message").and_then(|message| message.get("created_at")))?;
    if let Some(milliseconds) = value.as_i64() {
        return Some(if milliseconds < 10_000_000_000 {
            milliseconds.saturating_mul(1000)
        } else {
            milliseconds
        });
    }
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

fn prefixed_uuid_v7_timestamp_ms(id: &str, prefix: &str) -> Option<i64> {
    const BASE58: &[u8; 58] =
        b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

    let encoded = id.strip_prefix(prefix)?;
    if encoded.len() != 22 {
        return None;
    }
    let value = encoded.bytes().try_fold(0_u128, |value, byte| {
        let digit = BASE58.iter().position(|candidate| *candidate == byte)? as u128;
        value.checked_mul(58)?.checked_add(digit)
    })?;
    let version = (value >> 76) & 0x0f;
    let variant = (value >> 62) & 0x03;
    if version != 7 || variant != 2 {
        return None;
    }
    i64::try_from(value >> 80).ok()
}

fn integer(value: Option<&Value>) -> i64 {
    value
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))
        })
        .unwrap_or(0)
}

fn provider_hint(entry: &Value, message: &Value) -> Option<String> {
    ["providerId", "provider_id", "provider"]
        .into_iter()
        .find_map(|key| {
            message
                .get(key)
                .and_then(Value::as_str)
                .or_else(|| entry.get(key).and_then(Value::as_str))
        })
        .map(str::to_string)
}

fn canonical_provider(hint: Option<&str>, model: &str) -> String {
    let candidate = hint.unwrap_or_else(|| {
        if model.contains("bedrock") || model.starts_with("us.anthropic.") {
            "bedrock"
        } else if model.contains("vertex") {
            "vertex"
        } else {
            "anthropic"
        }
    });
    match candidate.trim().to_ascii_lowercase().as_str() {
        "aws" | "amazon" | "amazon-bedrock" | "bedrock" => "bedrock".to_string(),
        "google" | "vertex" | "vertex_ai" | "vertex-ai" => "vertex".to_string(),
        "anthropic" | "claude" | "first_party" => "anthropic".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "anthropic".to_string(),
    }
}

fn canonical_model(model: &str) -> String {
    let mut model = model.trim().to_ascii_lowercase().replace('.', "-");
    for prefix in ["anthropic/", "bedrock/", "vertex/", "vertex_ai/"] {
        if let Some(stripped) = model.strip_prefix(prefix) {
            model = stripped.to_string();
            break;
        }
    }
    for prefix in ["us-anthropic-", "eu-anthropic-", "global-anthropic-", "anthropic-"] {
        if let Some(stripped) = model.strip_prefix(prefix) {
            model = stripped.to_string();
            break;
        }
    }
    if let Some(index) = model.find("-20") {
        model.truncate(index);
    }
    if let Some(index) = model.find("-v1") {
        model.truncate(index);
    }
    for (alias, canonical) in [
        ("claude-4-8-opus", "claude-opus-4-8"),
        ("claude-4-7-opus", "claude-opus-4-7"),
        ("claude-4-6-opus", "claude-opus-4-6"),
        ("claude-4-5-opus", "claude-opus-4-5"),
        ("claude-4-6-sonnet", "claude-sonnet-4-6"),
        ("claude-4-5-sonnet", "claude-sonnet-4-5"),
        ("claude-4-6-haiku", "claude-haiku-4-6"),
        ("claude-4-5-haiku", "claude-haiku-4-5"),
    ] {
        if model == alias {
            return canonical.to_string();
        }
    }
    model
}

fn resolve_agent_name(path: &Path, entry: &Value) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let meta_path = path.with_file_name(format!("{stem}.meta.json"));
    if let Ok(data) = fs::read(&meta_path) {
        if let Ok(meta) = serde_json::from_slice::<Value>(&data) {
            if let Some(name) = meta
                .get("agentType")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
            {
                return Some(name.to_string());
            }
        }
    }
    entry
        .get("agentType")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            stem.strip_prefix("agent-")
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .or_else(|| Some("claude-code-subagent".to_string()))
}

fn workspace_from_path(path: &Path) -> (Option<String>, Option<String>) {
    let components = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>();
    for window in components.windows(3) {
        if window[0] == ".claude" && window[1] == "projects" {
            let key = normalize_workspace_key(&window[2]);
            let label = key.as_deref().and_then(workspace_label_from_key);
            return (key, label);
        }
    }
    (None, None)
}

fn file_modified_timestamp_ms(path: &Path) -> i64 {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}
