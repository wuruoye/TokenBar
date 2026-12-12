//! Grok Build session parsing.
//!
//! `updates.jsonl` is Grok Build's durable session-update stream. Token usage
//! is attached to `turn_completed` records, while prompts and responses arrive
//! as adjacent ACP chunks. Keep all compatibility handling inside this adapter
//! so the rest of TokenBar only sees disjoint token buckets.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::NaiveDate;
use rayon::prelude::*;
use serde_json::Value;

use crate::cache::{CachedGrokFile, FileStamp};
use crate::usage::{
    content_preview_from_str, normalize_workspace_key, workspace_label_from_key, CostSource,
    TokenBreakdown, UnifiedMessage,
};
use crate::{RequestDetail, SessionTitleMap};

const USD_TICKS_PER_USD: f64 = 10_000_000_000.0;

#[derive(Debug, Clone, Default)]
pub struct LocalParseOptions {
    pub home_dir: Option<String>,
    pub use_env_roots: bool,
    pub since: Option<String>,
    pub until: Option<String>,
}

#[derive(Debug, Clone)]
struct SessionMetadata {
    physical_session_id: String,
    logical_session_id: String,
    is_subagent: bool,
    agent: Option<String>,
    workspace_key: Option<String>,
    workspace_label: Option<String>,
    fallback_model: String,
    /// Grok Build publishes its own live context meter in `signals.json`.
    session_context: Option<crate::ContextOccupancy>,
}

#[derive(Debug, Default)]
struct PendingTurn {
    prompt_parts: Vec<String>,
    output_parts: Vec<String>,
    model_hint: Option<String>,
    started_at_ms: Option<i64>,
    first_output_at_ms: Option<i64>,
}

pub fn parse_local_grok_messages(
    options: LocalParseOptions,
) -> Result<Vec<UnifiedMessage>, String> {
    let mut ephemeral_cache = HashMap::new();
    let (messages, _, _) =
        parse_local_grok_cached(&options, None, &mut ephemeral_cache, false)?;
    Ok(messages)
}

pub(crate) fn parse_local_grok_cached(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
    cache: &mut HashMap<String, CachedGrokFile>,
    include_titles: bool,
) -> Result<(Vec<UnifiedMessage>, SessionTitleMap, bool), String> {
    let discovered = discover_grok_files_with_stamps(options, root_override)?;
    let mut dirty = false;
    let mut misses: Vec<(usize, &Path, FileStamp, Option<FileStamp>, Option<FileStamp>)> =
        Vec::new();
    for (idx, (path, updates_stamp, summary_stamp, signals_stamp)) in discovered.iter().enumerate()
    {
        let key = path.to_string_lossy();
        let hit = cache.get(key.as_ref()).is_some_and(|cached| {
            cached.updates_stamp == *updates_stamp
                && cached.summary_stamp == *summary_stamp
                && cached.signals_stamp == *signals_stamp
        });
        if !hit {
            misses.push((
                idx,
                path.as_path(),
                *updates_stamp,
                *summary_stamp,
                *signals_stamp,
            ));
        }
    }

    if !misses.is_empty() {
        let parsed_misses = misses
            .par_iter()
            .map(|&(idx, path, updates_stamp, summary_stamp, signals_stamp)| {
                let (file_messages, title) = parse_grok_file_with_title(path);
                (
                    idx,
                    updates_stamp,
                    summary_stamp,
                    signals_stamp,
                    file_messages,
                    title,
                )
            })
            .collect::<Vec<_>>();
        for (idx, updates_stamp, summary_stamp, signals_stamp, file_messages, title) in
            parsed_misses
        {
            let key = discovered[idx].0.to_string_lossy().into_owned();
            cache.insert(
                key,
                CachedGrokFile {
                    updates_stamp,
                    summary_stamp,
                    signals_stamp,
                    messages: file_messages,
                    title,
                },
            );
            dirty = true;
        }
    }

    let mut messages = Vec::new();
    let mut dedup_keys = HashSet::new();
    let mut titles = SessionTitleMap::new();
    let mut seen_title_paths = HashSet::new();
    let since = options.since.as_deref();
    let until = options.until.as_deref();

    for (path, _, _, _) in &discovered {
        let path_text = path.to_string_lossy();
        let Some(cached) = cache.get(path_text.as_ref()) else {
            continue;
        };
        let path_owned = path_text.into_owned();
        for raw_msg in &cached.messages {
            let mut message = raw_msg.clone();
            message.session_path = Some(path_owned.clone());
            message.refresh_derived_fields();
            if message
                .dedup_key
                .as_ref()
                .is_some_and(|key| !dedup_keys.insert(key.clone()))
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
            if include_titles
                && !message.is_subagent
                && message.physical_session_id.as_deref() == Some(message.session_id.as_str())
                && seen_title_paths.insert(path_owned.clone())
            {
                if let Some(title) = cached.title.as_ref() {
                    titles.insert(("grok".to_string(), message.session_id.clone()), title.clone());
                }
            }
            messages.push(message);
        }
    }
    Ok((messages, titles, dirty))
}

pub fn load_grok_session_titles(messages: &[UnifiedMessage]) -> SessionTitleMap {
    let mut seen_paths = HashSet::new();
    let mut titles = SessionTitleMap::new();
    for message in messages {
        if message.client != "grok"
            || message.is_subagent
            || message.physical_session_id.as_deref() != Some(message.session_id.as_str())
        {
            continue;
        }
        let Some(path) = message.session_path.as_deref() else {
            continue;
        };
        if !seen_paths.insert(path) {
            continue;
        }
        let summary_path = Path::new(path).with_file_name("summary.json");
        let Some(title) = read_summary(&summary_path).and_then(|summary| {
            nonempty_string(summary.get("generated_title"))
                .or_else(|| nonempty_string(summary.get("session_summary")))
        }) else {
            continue;
        };
        titles.insert(("grok".to_string(), message.session_id.clone()), title);
    }
    titles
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
            "could not open Grok session {}: {error}",
            session_path.display()
        )
    })?;
    let fallback_timestamp = file_modified_timestamp_ms(session_path);
    let mut pending = PendingTurn::default();

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let timestamp = entry_timestamp_ms(&entry).unwrap_or(fallback_timestamp);
        let Some(update) = session_update(&entry) else {
            continue;
        };
        match update_kind(update) {
            Some("user_message_chunk") => capture_user_chunk(&mut pending, update, timestamp),
            Some("agent_message_chunk") => {
                capture_agent_chunk(&mut pending, update, timestamp)
            }
            Some("turn_completed") => {
                if timestamp >= start_ms && timestamp <= end_ms {
                    let prompt = joined_prompt(&pending.prompt_parts);
                    let output = joined_output(&pending.output_parts).or_else(|| {
                        nonempty_string(
                            update
                                .get("agent_result")
                                .or_else(|| update.get("agentResult")),
                        )
                    });
                    return Ok(RequestDetail { prompt, output });
                }
                pending = PendingTurn::default();
            }
            _ => {}
        }
    }

    Ok(RequestDetail::default())
}

fn discover_grok_files_with_stamps(
    options: &LocalParseOptions,
    root_override: Option<&Path>,
) -> Result<Vec<(PathBuf, FileStamp, Option<FileStamp>, Option<FileStamp>)>, String> {
    let grok_home = if let Some(override_root) = root_override {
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
            std::env::var_os("GROK_HOME")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".grok"))
        } else {
            home.join(".grok")
        }
    };

    let mut raw_files = Vec::new();
    collect_update_files(&grok_home.join("sessions"), &mut raw_files);
    let since = options
        .since
        .as_deref()
        .and_then(|value| NaiveDate::parse_from_str(value, "%Y-%m-%d").ok());
    let mut files = Vec::with_capacity(raw_files.len());
    for path in raw_files {
        let Some(updates_stamp) = FileStamp::from_path(&path) else {
            continue;
        };
        if let Some(since_date) = since {
            if updates_stamp
                .local_date()
                .is_some_and(|date| date < since_date)
            {
                continue;
            }
        }
        let summary_stamp = FileStamp::from_path(&path.with_file_name("summary.json"));
        let signals_stamp = FileStamp::from_path(&path.with_file_name("signals.json"));
        files.push((path, updates_stamp, summary_stamp, signals_stamp));
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files.dedup_by(|left, right| left.0 == right.0);
    Ok(files)
}

fn collect_update_files(directory: &Path, files: &mut Vec<PathBuf>) {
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
            collect_update_files(&path, files);
        } else if file_type.is_file()
            && path.file_name().and_then(|name| name.to_str()) == Some("updates.jsonl")
            && path.with_file_name("summary.json").is_file()
        {
            files.push(path);
        }
    }
}

fn parse_grok_file_with_title(path: &Path) -> (Vec<UnifiedMessage>, Option<String>) {
    let Some(summary) = read_summary(&path.with_file_name("summary.json")) else {
        return (Vec::new(), None);
    };
    let title = nonempty_string(summary.get("generated_title"))
        .or_else(|| nonempty_string(summary.get("session_summary")));
    let metadata = session_metadata(path, &summary);
    let Ok(file) = fs::File::open(path) else {
        return (Vec::new(), title);
    };
    let fallback_timestamp = file_modified_timestamp_ms(path);
    let mut pending = PendingTurn::default();
    let mut messages = Vec::new();

    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let timestamp = entry_timestamp_ms(&entry).unwrap_or(fallback_timestamp);
        let Some(update) = session_update(&entry) else {
            continue;
        };
        match update_kind(update) {
            Some("user_message_chunk") => capture_user_chunk(&mut pending, update, timestamp),
            Some("agent_message_chunk") => {
                capture_agent_chunk(&mut pending, update, timestamp)
            }
            Some("turn_completed") => {
                append_completed_turn(&mut messages, &metadata, &pending, update, timestamp);
                pending = PendingTurn::default();
            }
            _ => {}
        }
    }
    (messages, title)
}

fn append_completed_turn(
    messages: &mut Vec<UnifiedMessage>,
    metadata: &SessionMetadata,
    pending: &PendingTurn,
    update: &Value,
    timestamp: i64,
) {
    let Some(usage) = update.get("usage") else {
        return;
    };
    let usage_incomplete = boolean(usage, "usageIsIncomplete", "usage_is_incomplete");
    let prompt_id = string_field(update, "prompt_id", "promptId").unwrap_or("unknown");
    let prompt_preview = joined_prompt(&pending.prompt_parts)
        .and_then(|value| content_preview_from_str(&value));
    let output_preview = joined_output(&pending.output_parts)
        .or_else(|| nonempty_string(update.get("agent_result").or_else(|| update.get("agentResult"))))
        .and_then(|value| content_preview_from_str(&value));
    let duration_ms = pending
        .started_at_ms
        .map(|started_at| timestamp.saturating_sub(started_at))
        .filter(|duration| *duration > 0);
    let time_to_first_token_ms = pending
        .started_at_ms
        .map(|started_at| {
            pending
                .first_output_at_ms
                .unwrap_or(timestamp)
                .saturating_sub(started_at)
        })
        .filter(|duration| *duration >= 0);

    let model_rows = usage
        .get("modelUsage")
        .or_else(|| usage.get("model_usage"))
        .and_then(Value::as_object)
        .filter(|rows| !rows.is_empty())
        .map(|rows| {
            rows.iter()
                .map(|(model, value)| (model.as_str(), value))
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| {
            vec![(
                pending
                    .model_hint
                    .as_deref()
                    .unwrap_or(metadata.fallback_model.as_str()),
                usage,
            )]
        });

    let mut emitted = 0usize;
    for (model, row) in model_rows {
        let tokens = disjoint_tokens(row);
        if tokens.total() == 0 {
            continue;
        }
        let cost_is_partial = boolean(row, "costIsPartial", "cost_is_partial")
            || boolean(usage, "costIsPartial", "cost_is_partial");
        let cost_ticks = integer_field(row, "costUsdTicks", "cost_usd_ticks");
        let trusted_cost = !usage_incomplete
            && !cost_is_partial
            && cost_ticks.is_some_and(|ticks| ticks >= 0);
        let cost = if trusted_cost {
            cost_ticks.unwrap_or_default().max(0) as f64 / USD_TICKS_PER_USD
        } else {
            0.0
        };
        let mut message = UnifiedMessage::new_with_agent(
            "grok",
            canonical_model(model),
            "xai",
            metadata.logical_session_id.clone(),
            timestamp,
            tokens,
            cost,
            metadata.agent.clone(),
        );
        message.physical_session_id = Some(metadata.physical_session_id.clone());
        message.is_subagent = metadata.is_subagent;
        message.cost_source = if trusted_cost {
            CostSource::ProviderReported
        } else {
            CostSource::Unknown
        };
        message.model_duration_ms = integer_field(row, "apiDurationMs", "api_duration_ms")
            .filter(|duration| *duration > 0);
        message.duration_ms = (emitted == 0).then_some(duration_ms).flatten();
        message.time_to_first_token_ms = time_to_first_token_ms;
        message.is_turn_start = emitted == 0;
        // Deliberately no `prompt_tokens`: Grok's `inputTokens` sums every model
        // call in the turn, so it is not a prompt size. The live context
        // reading travels on `session_context` instead.
        message.session_context = metadata.session_context.clone();
        if emitted == 0 {
            message.set_content_preview(prompt_preview.clone());
            message.set_output_preview(output_preview.clone());
        }
        message.set_workspace(
            metadata.workspace_key.clone(),
            metadata.workspace_label.clone(),
        );
        message.dedup_key = Some(format!(
            "grok:{}:{prompt_id}:{}",
            metadata.physical_session_id, message.model_id
        ));
        messages.push(message);
        emitted = emitted.saturating_add(1);
    }
}

fn session_metadata(path: &Path, summary: &Value) -> SessionMetadata {
    let fallback_id = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or("unknown")
        .to_string();
    let physical_session_id = summary
        .pointer("/info/id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&fallback_id)
        .to_string();
    let session_kind = summary.get("session_kind").and_then(Value::as_str);
    let is_subagent = session_kind.is_some_and(|kind| kind.starts_with("subagent"));
    let logical_session_id = if is_subagent {
        summary
            .get("parent_session_id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&physical_session_id)
            .to_string()
    } else {
        physical_session_id.clone()
    };
    let workspace_key = summary
        .pointer("/info/cwd")
        .and_then(Value::as_str)
        .and_then(normalize_workspace_key);
    let workspace_label = workspace_key
        .as_deref()
        .and_then(workspace_label_from_key);
    let fallback_model = nonempty_string(summary.get("current_model_id"))
        .unwrap_or_else(|| "grok".to_string());
    let agent = is_subagent
        .then(|| nonempty_string(summary.get("agent_name")))
        .flatten()
        .or_else(|| is_subagent.then(|| "grok-subagent".to_string()));
    SessionMetadata {
        physical_session_id,
        logical_session_id,
        is_subagent,
        agent,
        workspace_key,
        workspace_label,
        fallback_model,
        session_context: read_session_context(path),
    }
}

/// Reads Grok Build's own context meter from the session's `signals.json`,
/// which sits beside the `updates.jsonl` being parsed.
///
/// Grok's per-turn `inputTokens` totals every model call in the turn, so it
/// cannot be read as a prompt size — a long turn would always look full. The
/// CLI already computes the live reading, so TokenBar reuses it rather than
/// inventing one. `signals.json` is absent in some sessions, which leaves the
/// occupancy unknown instead of wrong.
fn read_session_context(updates_path: &Path) -> Option<crate::ContextOccupancy> {
    let signals = read_summary(&updates_path.with_file_name("signals.json"))?;
    let used = integer_field(&signals, "contextTokensUsed", "context_tokens_used")
        .filter(|used| *used > 0)?;
    let window = integer_field(&signals, "contextWindowTokens", "context_window_tokens")
        .filter(|window| *window > 0);
    Some(crate::ContextOccupancy::new(used, window, None))
}

fn capture_user_chunk(pending: &mut PendingTurn, update: &Value, timestamp: i64) {
    pending.started_at_ms.get_or_insert(timestamp);
    if pending.model_hint.is_none() {
        pending.model_hint = update
            .get("_meta")
            .and_then(|meta| meta.get("modelId").or_else(|| meta.get("model_id")))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string);
    }
    let hidden = update
        .get("_meta")
        .and_then(|meta| meta.get("hideFromScrollback"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if hidden {
        return;
    }
    if let Some(text) = content_text(update.get("content")) {
        pending.prompt_parts.push(text);
    }
}

fn capture_agent_chunk(pending: &mut PendingTurn, update: &Value, timestamp: i64) {
    if let Some(text) = content_text(update.get("content")) {
        pending.first_output_at_ms.get_or_insert(timestamp);
        pending.output_parts.push(text);
    }
}

fn disjoint_tokens(value: &Value) -> TokenBreakdown {
    let full_input = integer_field(value, "inputTokens", "input_tokens")
        .unwrap_or_default()
        .max(0);
    let cache_read = integer_field(value, "cachedReadTokens", "cached_read_tokens")
        .unwrap_or_default()
        .max(0);
    let cache_write = integer_field(value, "cacheCreationTokens", "cache_creation_tokens")
        .unwrap_or_default()
        .max(0);
    let full_output = integer_field(value, "outputTokens", "output_tokens")
        .unwrap_or_default()
        .max(0);
    let reasoning = integer_field(value, "reasoningTokens", "reasoning_tokens")
        .unwrap_or_default()
        .max(0);
    TokenBreakdown {
        input: full_input
            .saturating_sub(cache_read)
            .saturating_sub(cache_write),
        output: full_output.saturating_sub(reasoning),
        cache_read,
        cache_write,
        reasoning,
    }
}

fn session_update(entry: &Value) -> Option<&Value> {
    entry
        .pointer("/params/update")
        .or_else(|| entry.get("update"))
        .or_else(|| entry.get("sessionUpdate").is_some().then_some(entry))
}

fn update_kind(update: &Value) -> Option<&str> {
    update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .and_then(Value::as_str)
}

fn entry_timestamp_ms(entry: &Value) -> Option<i64> {
    let value = entry.get("timestamp")?;
    if let Some(number) = value.as_i64() {
        return Some(if number < 10_000_000_000 {
            number.saturating_mul(1000)
        } else {
            number
        });
    }
    if let Some(number) = value.as_f64() {
        let milliseconds = if number < 10_000_000_000.0 {
            number * 1000.0
        } else {
            number
        };
        if milliseconds.is_finite()
            && milliseconds >= i64::MIN as f64
            && milliseconds <= i64::MAX as f64
        {
            return Some(milliseconds.round() as i64);
        }
    }
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

fn content_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return (!text.trim().is_empty()).then(|| text.to_string());
    }
    let content_type = content.get("type").and_then(Value::as_str);
    if content_type.is_some_and(|kind| kind != "text" && kind != "output_text") {
        return None;
    }
    content
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string)
}

fn joined_prompt(parts: &[String]) -> Option<String> {
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn joined_output(parts: &[String]) -> Option<String> {
    (!parts.is_empty()).then(|| parts.concat())
}

fn read_summary(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn string_field<'a>(value: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    value
        .get(camel)
        .or_else(|| value.get(snake))
        .and_then(Value::as_str)
}

fn boolean(value: &Value, camel: &str, snake: &str) -> bool {
    value
        .get(camel)
        .or_else(|| value.get(snake))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn integer_field(value: &Value, camel: &str, snake: &str) -> Option<i64> {
    value
        .get(camel)
        .or_else(|| value.get(snake))
        .and_then(|number| {
            number
                .as_i64()
                .or_else(|| number.as_u64().map(|value| value.min(i64::MAX as u64) as i64))
        })
}

fn canonical_model(model: &str) -> String {
    let model = model.trim().to_ascii_lowercase();
    if model.is_empty() {
        "grok".to_string()
    } else {
        model
    }
}

fn file_modified_timestamp_ms(path: &Path) -> i64 {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}
