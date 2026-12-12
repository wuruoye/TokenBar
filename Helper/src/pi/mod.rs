//! Pi coding agent (`@earendil-works/pi-coding-agent`) session parsing.
//!
//! Pi stores one JSONL transcript per session under
//! `~/.pi/agent/sessions/--<encoded-path>--/<timestamp>_<session-id>.jsonl`
//! (overridden by `PI_CODING_AGENT_SESSION_DIR` or `PI_CODING_AGENT_DIR/sessions`).
//!
//! Each assistant message carries a `usage` object whose `input`, `cacheRead`,
//! and `cacheWrite` buckets are disjoint, while `output` includes `reasoning`
//! when present. Subscription plans such as Google AI Ultra record zero cost in
//! the transcript, so requests without a positive provider-reported cost are
//! estimated from TokenBar's pricing catalogs.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::NaiveDate;
use rayon::prelude::*;
use serde_json::Value;

use crate::cache::{CachedTitledFile, FileStamp};
use crate::pricing::{AnthropicPricing, CodexPricing, GooglePricing};
use crate::usage::{
    content_preview_from_str, normalize_reasoning_effort, normalize_workspace_key,
    workspace_label_from_key, BillingBasis, CacheWriteBreakdown, CostSource, ServiceTier,
    TokenBreakdown, TokenCostBreakdown, UnifiedMessage,
};
use crate::{RequestDetail, SessionTitleMap};

pub const PLATFORM: &str = "pi";

#[derive(Debug, Clone, Default)]
pub struct LocalParseOptions {
    pub home_dir: Option<String>,
    pub use_env_roots: bool,
    pub since: Option<String>,
    pub until: Option<String>,
}

#[derive(Debug, Default)]
struct TurnState {
    has_user_turn: bool,
    prompt: Option<String>,
    output: Option<String>,
    first_index: Option<usize>,
}

pub fn parse_local_pi_messages(
    options: LocalParseOptions,
    codex_pricing: &CodexPricing,
    anthropic_pricing: &AnthropicPricing,
    google_pricing: &GooglePricing,
) -> Result<Vec<UnifiedMessage>, String> {
    let mut ephemeral = HashMap::new();
    let (messages, _, _) = parse_local_pi_cached(
        &options,
        codex_pricing,
        anthropic_pricing,
        google_pricing,
        &mut ephemeral,
        false,
    )?;
    Ok(messages)
}

pub(crate) fn parse_local_pi_cached(
    options: &LocalParseOptions,
    codex_pricing: &CodexPricing,
    anthropic_pricing: &AnthropicPricing,
    google_pricing: &GooglePricing,
    cache: &mut HashMap<String, CachedTitledFile>,
    include_titles: bool,
) -> Result<(Vec<UnifiedMessage>, SessionTitleMap, bool), String> {
    let discovered = discover_files_with_stamps(options)?;
    let mut dirty = false;
    let mut misses: Vec<(usize, &Path, FileStamp)> = Vec::new();
    for (idx, (path, stamp)) in discovered.iter().enumerate() {
        let key = path.to_string_lossy();
        let hit = cache.get(key.as_ref()).is_some_and(|c| c.stamp == *stamp);
        if !hit {
            misses.push((idx, path.as_path(), *stamp));
        }
    }

    if !misses.is_empty() {
        let parsed_misses = misses
            .par_iter()
            .map(|&(idx, path, stamp)| {
                let (file_messages, title) = parse_file_with_title(path);
                (idx, stamp, file_messages, title)
            })
            .collect::<Vec<_>>();
        for (idx, stamp, file_messages, title) in parsed_misses {
            let key = discovered[idx].0.to_string_lossy().into_owned();
            cache.insert(
                key,
                CachedTitledFile {
                    stamp,
                    messages: file_messages,
                    title,
                },
            );
            dirty = true;
        }
    }

    let mut dedup_keys = HashSet::new();
    let mut messages = Vec::new();
    let mut titles = SessionTitleMap::new();
    let mut seen_title_paths = HashSet::new();
    let since = options.since.as_deref();
    let until = options.until.as_deref();

    for (path, _) in &discovered {
        let path_text = path.to_string_lossy();
        let Some(cached) = cache.get(path_text.as_ref()) else {
            continue;
        };
        let path_owned = path_text.into_owned();
        for raw_msg in &cached.messages {
            let mut message = raw_msg.clone();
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
            if message.cost_source == CostSource::Unknown {
                price_message(&mut message, codex_pricing, anthropic_pricing, google_pricing);
            }
            if include_titles
                && !message.is_subagent
                && seen_title_paths.insert(path_owned.clone())
            {
                if let Some(title) = cached.title.as_ref() {
                    titles.insert((PLATFORM.to_string(), message.session_id.clone()), title.clone());
                }
            }
            messages.push(message);
        }
    }
    Ok((messages, titles, dirty))
}

/// Estimates cost for an unpriced Pi message by routing its provider/model to
/// the matching TokenBar pricing catalog.
pub fn price_message(
    message: &mut UnifiedMessage,
    codex_pricing: &CodexPricing,
    anthropic_pricing: &AnthropicPricing,
    google_pricing: &GooglePricing,
) {
    if message.cost_source != CostSource::Unknown || message.tokens.total() == 0 {
        return;
    }
    let costs = estimate_token_costs(
        &message.provider_id,
        &message.model_id,
        &message.tokens,
        message.cache_write_breakdown.as_ref(),
        codex_pricing,
        anthropic_pricing,
        google_pricing,
    );
    if let Some(costs) = costs {
        message.cost = costs.total();
        message.token_costs = Some(costs);
        message.cost_source = CostSource::Estimated;
    }
}

/// Reads the latest `session_info` display name from every parsed Pi transcript.
pub fn load_pi_session_titles(messages: &[UnifiedMessage]) -> SessionTitleMap {
    let mut seen = HashSet::new();
    let mut titles = SessionTitleMap::new();
    for message in messages {
        if message.client != PLATFORM || message.is_subagent {
            continue;
        }
        let Some(path) = message.session_path.as_deref() else {
            continue;
        };
        if !seen.insert(path) {
            continue;
        }
        if let Some(title) = read_title(Path::new(path)) {
            titles.insert((PLATFORM.to_string(), message.session_id.clone()), title);
        }
    }
    titles
}

/// Returns the turn prompt and assistant output for the request ending inside
/// `[start_ms, end_ms]`.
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
            "could not open Pi session {}: {error}",
            session_path.display()
        )
    })?;
    let mut prompt = None;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                prompt = extract_text(message.get("content"));
            }
            Some("assistant") => {
                if message.get("stopReason").and_then(Value::as_str) == Some("pending") {
                    continue;
                }
                let timestamp = entry
                    .get("timestamp")
                    .and_then(timestamp_ms)
                    .or_else(|| message.get("timestamp").and_then(timestamp_ms));
                let Some(timestamp) = timestamp else {
                    continue;
                };
                if timestamp >= start_ms && timestamp <= end_ms {
                    let output = assistant_detail_text(message.get("content"));
                    return Ok(RequestDetail {
                        prompt: prompt.clone(),
                        output,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(RequestDetail::default())
}

fn sessions_dir(options: &LocalParseOptions) -> Result<PathBuf, String> {
    if options.home_dir.is_none() && options.use_env_roots {
        if let Some(dir) =
            std::env::var_os("PI_CODING_AGENT_SESSION_DIR").filter(|value| !value.is_empty())
        {
            return Ok(PathBuf::from(dir));
        }
        if let Some(agent_dir) =
            std::env::var_os("PI_CODING_AGENT_DIR").filter(|value| !value.is_empty())
        {
            return Ok(PathBuf::from(agent_dir).join("sessions"));
        }
    }
    let home = options
        .home_dir
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .ok_or("could not resolve the home directory for Pi")?;
    Ok(home.join(".pi").join("agent").join("sessions"))
}

fn discover_files_with_stamps(
    options: &LocalParseOptions,
) -> Result<Vec<(PathBuf, FileStamp)>, String> {
    let mut raw_files = Vec::new();
    collect_transcripts(&sessions_dir(options)?, 0, &mut raw_files);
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

fn collect_transcripts(directory: &Path, depth: usize, files: &mut Vec<PathBuf>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !file_type.is_symlink() {
            collect_transcripts(&path, depth + 1, files);
        } else if file_type.is_file()
            && path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
        {
            files.push(path);
        }
    }
}

fn parse_file_with_title(path: &Path) -> (Vec<UnifiedMessage>, Option<String>) {
    let mut messages = Vec::new();
    let Ok(file) = fs::File::open(path) else {
        return (messages, None);
    };
    let mut session_id = fallback_session_id(path);
    let fallback_timestamp = file_modified_timestamp_ms(path);
    let path_text = path.to_string_lossy().into_owned();
    let mut workspace: Option<String> = None;
    let mut current_provider: Option<String> = None;
    let mut current_model: Option<String> = None;
    let mut current_thinking: Option<String> = None;
    let mut turn = TurnState::default();
    let mut title: Option<String> = None;

    for (line_index, line) in BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .enumerate()
    {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(entry_type) = entry.get("type").and_then(Value::as_str) else {
            continue;
        };
        let entry_id =
            nonempty(entry.get("id")).unwrap_or_else(|| format!("line-{line_index}"));
        let entry_ts = entry.get("timestamp").and_then(timestamp_ms);

        match entry_type {
            "session" => {
                if let Some(id) = nonempty(entry.get("id")) {
                    session_id = id;
                }
                if workspace.is_none() {
                    workspace = entry
                        .get("cwd")
                        .and_then(Value::as_str)
                        .and_then(normalize_workspace_key);
                }
            }
            "model_change" => {
                if let Some(provider) = nonempty(entry.get("provider")) {
                    current_provider = Some(provider);
                }
                if let Some(model) = nonempty(entry.get("modelId")) {
                    current_model = Some(model);
                }
            }
            "thinking_level_change" => {
                if let Some(level) = nonempty(entry.get("thinkingLevel")) {
                    current_thinking = Some(level);
                }
            }
            "message" => {
                let Some(message) = entry.get("message") else {
                    continue;
                };
                match message.get("role").and_then(Value::as_str) {
                    Some("user") => {
                        finish_turn(&mut messages, &turn);
                        turn = TurnState {
                            has_user_turn: true,
                            prompt: extract_text(message.get("content")),
                            output: None,
                            first_index: None,
                        };
                    }
                    Some("assistant") => {
                        if message.get("stopReason").and_then(Value::as_str) == Some("pending") {
                            continue;
                        }
                        if let Some(provider) = nonempty(message.get("provider")) {
                            current_provider = Some(provider);
                        }
                        let model = nonempty(message.get("responseModel"))
                            .or_else(|| nonempty(message.get("model")))
                            .or_else(|| current_model.clone())
                            .unwrap_or_else(|| PLATFORM.to_string());
                        if model != PLATFORM {
                            current_model = Some(model.clone());
                        }
                        let provider = nonempty(message.get("provider"))
                            .or_else(|| current_provider.clone())
                            .unwrap_or_else(|| PLATFORM.to_string());
                        let reasoning_effort = nonempty(message.get("thinkingLevel"))
                            .or_else(|| nonempty(message.get("providerThinkingLevel")))
                            .or_else(|| current_thinking.clone())
                            .and_then(|value| normalize_pi_thinking(&value));
                        if let Some(text) = assistant_text(message.get("content")) {
                            turn.output = Some(text);
                        }

                        let Some(usage) = message.get("usage") else {
                            continue;
                        };
                        let (tokens, cache_write_breakdown) = parse_tokens(usage);
                        if tokens.total() == 0 {
                            continue;
                        }
                        let msg_ts = message.get("timestamp").and_then(timestamp_ms);
                        let timestamp = entry_ts.or(msg_ts).unwrap_or(fallback_timestamp);
                        let duration = match (msg_ts, entry_ts) {
                            (Some(start), Some(end)) if end > start => Some(end - start),
                            _ => None,
                        };

                        let mut unified = build_message(
                            &session_id,
                            None,
                            false,
                            None,
                            model,
                            provider,
                            timestamp,
                            duration,
                            tokens,
                            cache_write_breakdown,
                            usage.get("cost"),
                            &path_text,
                            &workspace,
                            format!("{PLATFORM}:{session_id}:{entry_id}"),
                        );
                        unified.reasoning_effort = reasoning_effort;
                        if turn.first_index.is_none() && turn.has_user_turn {
                            unified.is_turn_start = true;
                            unified.set_content_preview(
                                turn.prompt.as_deref().and_then(content_preview_from_str),
                            );
                            turn.first_index = Some(messages.len());
                        }
                        messages.push(unified);
                    }
                    Some("toolResult") => {
                        let Some(usage) = message.get("usage") else {
                            continue;
                        };
                        let (tokens, cache_write_breakdown) = parse_tokens(usage);
                        if tokens.total() == 0 {
                            continue;
                        }
                        let msg_ts = message.get("timestamp").and_then(timestamp_ms);
                        let timestamp = entry_ts.or(msg_ts).unwrap_or(fallback_timestamp);
                        let tool_name = nonempty(message.get("toolName"))
                            .unwrap_or_else(|| "tool".to_string());
                        let model = current_model
                            .clone()
                            .unwrap_or_else(|| PLATFORM.to_string());
                        let provider = current_provider
                            .clone()
                            .unwrap_or_else(|| PLATFORM.to_string());
                        let unified = build_message(
                            &session_id,
                            Some(format!("{session_id}:tool:{entry_id}")),
                            true,
                            Some(tool_name),
                            model,
                            provider,
                            timestamp,
                            None,
                            tokens,
                            cache_write_breakdown,
                            usage.get("cost"),
                            &path_text,
                            &workspace,
                            format!("{PLATFORM}:{session_id}:tool:{entry_id}"),
                        );
                        messages.push(unified);
                    }
                    _ => {}
                }
            }
            "usage" => {
                let Some(usage) = entry.get("usage") else {
                    continue;
                };
                let (tokens, cache_write_breakdown) = parse_tokens(usage);
                if tokens.total() == 0 {
                    continue;
                }
                let timestamp = entry_ts.unwrap_or(fallback_timestamp);
                let model = nonempty(entry.get("model"))
                    .or_else(|| current_model.clone())
                    .unwrap_or_else(|| PLATFORM.to_string());
                let provider = nonempty(entry.get("provider"))
                    .or_else(|| current_provider.clone())
                    .unwrap_or_else(|| PLATFORM.to_string());
                let kind = nonempty(entry.get("kind"));
                let unified = build_message(
                    &session_id,
                    None,
                    false,
                    kind,
                    model,
                    provider,
                    timestamp,
                    None,
                    tokens,
                    cache_write_breakdown,
                    usage.get("cost"),
                    &path_text,
                    &workspace,
                    format!("{PLATFORM}:{session_id}:usage:{entry_id}"),
                );
                messages.push(unified);
            }
            "compaction" | "branch_summary" => {
                let Some(usage) = entry.get("usage") else {
                    continue;
                };
                let (tokens, cache_write_breakdown) = parse_tokens(usage);
                if tokens.total() == 0 {
                    continue;
                }
                let timestamp = entry_ts.unwrap_or(fallback_timestamp);
                let model = current_model
                    .clone()
                    .unwrap_or_else(|| PLATFORM.to_string());
                let provider = current_provider
                    .clone()
                    .unwrap_or_else(|| PLATFORM.to_string());
                let unified = build_message(
                    &session_id,
                    None,
                    false,
                    Some(entry_type.to_string()),
                    model,
                    provider,
                    timestamp,
                    None,
                    tokens,
                    cache_write_breakdown,
                    usage.get("cost"),
                    &path_text,
                    &workspace,
                    format!("{PLATFORM}:{session_id}:{entry_type}:{entry_id}"),
                );
                messages.push(unified);
            }
            "session_info" => {
                if let Some(name) = nonempty(entry.get("name")) {
                    title = Some(name);
                }
            }
            _ => {}
        }
    }
    finish_turn(&mut messages, &turn);
    (messages, title)
}

#[allow(clippy::too_many_arguments)]
fn build_message(
    session_id: &str,
    physical_session_id: Option<String>,
    is_subagent: bool,
    agent: Option<String>,
    model: String,
    provider: String,
    timestamp: i64,
    duration_ms: Option<i64>,
    tokens: TokenBreakdown,
    cache_write_breakdown: Option<CacheWriteBreakdown>,
    raw_cost: Option<&Value>,
    path_text: &str,
    workspace: &Option<String>,
    dedup_key: String,
) -> UnifiedMessage {
    let provider_cost = parse_provider_cost(raw_cost, &tokens);
    let (cost, token_costs, cost_source) = match provider_cost {
        Some((total, breakdown)) => (total, breakdown, CostSource::ProviderReported),
        None => (0.0, None, CostSource::Unknown),
    };
    let mut message = UnifiedMessage::new_with_agent(
        PLATFORM,
        model,
        provider,
        session_id.to_string(),
        timestamp,
        tokens,
        cost,
        agent,
    );
    message.physical_session_id = physical_session_id;
    message.is_subagent = is_subagent;
    message.session_path = Some(path_text.to_string());
    message.cache_write_breakdown = cache_write_breakdown;
    message.token_costs = token_costs;
    message.cost_source = cost_source;
    message.duration_ms = duration_ms;
    message.model_duration_ms = duration_ms;
    message.dedup_key = Some(dedup_key);
    message.set_workspace(
        workspace.clone(),
        workspace.as_deref().and_then(workspace_label_from_key),
    );
    message
}

fn finish_turn(messages: &mut [UnifiedMessage], turn: &TurnState) {
    let Some(index) = turn.first_index else {
        return;
    };
    if let Some(message) = messages.get_mut(index) {
        message.set_output_preview(turn.output.as_deref().and_then(content_preview_from_str));
    }
}

fn parse_tokens(usage: &Value) -> (TokenBreakdown, Option<CacheWriteBreakdown>) {
    let input = integer(usage.get("input")).max(0);
    let raw_output = integer(usage.get("output")).max(0);
    let cache_read = integer(usage.get("cacheRead")).max(0);
    let cache_write = integer(usage.get("cacheWrite")).max(0);
    let raw_reasoning = integer(usage.get("reasoning")).max(0);
    // Pi documents that `reasoning` is already included inside `output`.
    let (output, reasoning) = if raw_reasoning > 0 && raw_reasoning <= raw_output {
        (raw_output - raw_reasoning, raw_reasoning)
    } else {
        (raw_output, 0)
    };
    let cache_write_1h = integer(usage.get("cacheWrite1h")).clamp(0, cache_write);
    let cache_write_breakdown = (cache_write_1h > 0).then_some(CacheWriteBreakdown {
        five_minute: cache_write - cache_write_1h,
        one_hour: cache_write_1h,
    });
    (
        TokenBreakdown {
            input,
            output,
            cache_read,
            cache_write,
            reasoning,
        },
        cache_write_breakdown,
    )
}

fn parse_provider_cost(
    cost: Option<&Value>,
    tokens: &TokenBreakdown,
) -> Option<(f64, Option<TokenCostBreakdown>)> {
    let cost = cost?;
    let total = cost
        .get("total")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)?;
    let input = non_negative_f64(cost.get("input"));
    let raw_output = non_negative_f64(cost.get("output"));
    let cache_read = non_negative_f64(cost.get("cacheRead"));
    let cache_write = non_negative_f64(cost.get("cacheWrite"));
    let breakdown = match (input, raw_output, cache_read, cache_write) {
        (Some(input), Some(raw_output), Some(cache_read), Some(cache_write)) => {
            let total_generated = tokens.output.saturating_add(tokens.reasoning);
            let (output, reasoning) = if tokens.reasoning > 0 && total_generated > 0 {
                let reasoning_cost =
                    raw_output * (tokens.reasoning as f64 / total_generated as f64);
                (raw_output - reasoning_cost, reasoning_cost)
            } else {
                (raw_output, 0.0)
            };
            let breakdown = TokenCostBreakdown {
                input,
                output,
                cache_read,
                cache_write,
                reasoning,
            };
            breakdown.total().is_finite().then_some(breakdown)
        }
        _ => None,
    };
    Some((total, breakdown))
}

fn estimate_token_costs(
    provider_id: &str,
    model_id: &str,
    tokens: &TokenBreakdown,
    cache_write_breakdown: Option<&CacheWriteBreakdown>,
    codex_pricing: &CodexPricing,
    anthropic_pricing: &AnthropicPricing,
    google_pricing: &GooglePricing,
) -> Option<TokenCostBreakdown> {
    let provider = provider_id.trim().to_ascii_lowercase();
    let model = model_id.trim().to_ascii_lowercase();

    if provider.contains("anthropic") || model.contains("claude") {
        return anthropic_pricing.calculate_token_costs_with_cache_writes(
            model_id,
            tokens,
            cache_write_breakdown,
        );
    }
    if provider.starts_with("google") || model.contains("gemini") {
        return google_pricing.calculate_token_costs(model_id, tokens);
    }
    if provider.starts_with("openai")
        || provider == "azure"
        || model.starts_with("gpt-")
        || model.starts_with("codex-")
        || model.starts_with("openai/")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
    {
        return codex_pricing.calculate_token_costs_with_service_tier(
            model_id,
            tokens,
            ServiceTier::Standard,
            Some(BillingBasis::Api),
        );
    }
    None
}

fn normalize_pi_thinking(value: &str) -> Option<String> {
    let trimmed = value.trim().to_ascii_lowercase();
    let mapped = if trimmed == "off" { "none" } else { &trimmed };
    normalize_reasoning_effort(mapped)
}

fn read_title(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut title = None;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if !line.contains("\"session_info\"") {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<Value>(&line) {
            if entry.get("type").and_then(Value::as_str) == Some("session_info") {
                if let Some(name) = nonempty(entry.get("name")) {
                    title = Some(name);
                }
            }
        }
    }
    title
}

fn extract_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    let parts = content
        .as_array()?
        .iter()
        .filter(|part| {
            part.get("type")
                .and_then(Value::as_str)
                .is_none_or(|kind| kind == "text" || kind == "input_text")
        })
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn assistant_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return (!text.trim().is_empty()).then(|| text.to_string());
    }
    let parts = content
        .as_array()?
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn assistant_detail_text(content: Option<&Value>) -> Option<String> {
    if let Some(text) = assistant_text(content) {
        return Some(text);
    }
    let parts = content?
        .as_array()?
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("toolCall"))
        .map(|part| {
            let name = part.get("name").and_then(Value::as_str).unwrap_or("tool");
            let arguments = part
                .get("arguments")
                .map(|value| value.to_string())
                .unwrap_or_default();
            format!("{name}({arguments})")
        })
        .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn fallback_session_id(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("unknown");
    if let Some((_, suffix)) = stem.split_once('_') {
        if !suffix.trim().is_empty() {
            return suffix.to_string();
        }
    }
    stem.to_string()
}

fn timestamp_ms(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(if number < 10_000_000_000 {
            number.saturating_mul(1000)
        } else {
            number
        });
    }
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

fn integer(value: Option<&Value>) -> i64 {
    value
        .and_then(|number| {
            number
                .as_i64()
                .or_else(|| number.as_u64().map(|value| value.min(i64::MAX as u64) as i64))
        })
        .unwrap_or_default()
}

fn non_negative_f64(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite() && *number >= 0.0)
}

fn nonempty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn file_modified_timestamp_ms(path: &Path) -> i64 {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    const ULTRA_SESSION: &str = concat!(
        r#"{"type":"session","version":3,"id":"sess-ultra-1","timestamp":"2026-12-10T02:00:00.000Z","cwd":"/Users/demo/project-pi"}"#,
        "\n",
        r#"{"type":"thinking_level_change","id":"e1","parentId":null,"timestamp":"2026-12-10T02:00:00.100Z","thinkingLevel":"high"}"#,
        "\n",
        r#"{"type":"message","id":"e2","parentId":"e1","timestamp":"2026-12-10T02:00:01.000Z","message":{"role":"user","content":"Explain this parser","timestamp":1796868001000}}"#,
        "\n",
        r#"{"type":"message","id":"e3","parentId":"e2","timestamp":"2026-12-10T02:00:04.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read","arguments":{"path":"src/lib.rs"}}],"api":"google-interactions","provider":"google-ai-ultra","model":"gemini-3.5-flash-lite","thinkingLevel":"high","usage":{"input":1000,"output":300,"cacheRead":2000,"cacheWrite":0,"reasoning":120,"totalTokens":3300,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"toolUse","timestamp":1796868002000}}"#,
        "\n",
        r#"{"type":"message","id":"e4","parentId":"e3","timestamp":"2026-12-10T02:00:04.500Z","message":{"role":"toolResult","toolCallId":"c1","toolName":"read","content":[{"type":"text","text":"fn main() {}"}],"isError":false,"timestamp":1796868004500}}"#,
        "\n",
        r#"{"type":"message","id":"e5","parentId":"e4","timestamp":"2026-12-10T02:00:06.500Z","message":{"role":"assistant","content":[{"type":"text","text":"It parses JSONL transcripts cleanly."}],"api":"google-interactions","provider":"google-ai-ultra","model":"gemini-3.5-flash-lite","thinkingLevel":"high","usage":{"input":500,"output":150,"cacheRead":3000,"cacheWrite":0,"reasoning":50,"totalTokens":3650,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"stop","timestamp":1796868005000}}"#,
        "\n",
        r#"{"type":"session_info","id":"e6","parentId":"e5","timestamp":"2026-12-10T02:00:07.000Z","name":"Parser walkthrough"}"#,
        "\n",
        r#"{"type":"usage","id":"e7","parentId":"e6","timestamp":"2026-12-10T02:00:08.000Z","kind":"cache_warm","provider":"anthropic","model":"claude-sonnet-4-5","usage":{"input":0,"output":0,"cacheRead":50000,"cacheWrite":0,"totalTokens":50000,"cost":{"input":0,"output":0,"cacheRead":0.015,"cacheWrite":0,"total":0.015}}}"#,
        "\n",
    );

    #[test]
    fn parses_pi_sessions_usage_cost_estimation_and_titles() {
        let dir = std::env::temp_dir().join(format!("tokenbar-pi-{}", std::process::id()));
        let project = dir.join(".pi/agent/sessions/--Users-demo-project-pi--");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&project).unwrap();
        let transcript = project.join("2026-12-10T02-00-00-000Z_sess-ultra-1.jsonl");
        fs::write(&transcript, ULTRA_SESSION).unwrap();

        let date = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        let codex_pricing = CodexPricing::bundled();
        let anthropic_pricing = AnthropicPricing::bundled_for_date(date);
        let google_pricing = GooglePricing::bundled_for_date(date);

        let messages = parse_local_pi_messages(
            LocalParseOptions {
                home_dir: Some(dir.to_string_lossy().into_owned()),
                use_env_roots: false,
                since: None,
                until: None,
            },
            &codex_pricing,
            &anthropic_pricing,
            &google_pricing,
        )
        .unwrap();

        assert_eq!(messages.len(), 3);

        let first = &messages[0];
        assert_eq!(first.client, "pi");
        assert_eq!(first.session_id, "sess-ultra-1");
        assert_eq!(first.provider_id, "google-ai-ultra");
        assert_eq!(first.model_id, "gemini-3.5-flash-lite");
        assert_eq!(first.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            first.tokens,
            TokenBreakdown {
                input: 1000,
                output: 180,
                cache_read: 2000,
                cache_write: 0,
                reasoning: 120,
            }
        );
        assert_eq!(first.duration_ms, Some(2000));
        assert_eq!(first.model_duration_ms, Some(2000));
        assert_eq!(first.cost_source, CostSource::Estimated);
        assert!(first.cost > 0.0);
        assert!(first.token_costs.is_some());
        assert!(first.is_turn_start);
        assert_eq!(first.content_preview.as_deref(), Some("Explain this parser"));
        assert_eq!(
            first.output_preview.as_deref(),
            Some("It parses JSONL transcripts cleanly.")
        );
        assert_eq!(first.workspace_label.as_deref(), Some("project-pi"));

        let second = &messages[1];
        assert!(!second.is_turn_start);
        assert_eq!(second.duration_ms, Some(1500));
        assert_eq!(second.tokens.output, 100);
        assert_eq!(second.tokens.reasoning, 50);

        let third = &messages[2];
        assert_eq!(third.agent.as_deref(), Some("cache_warm"));
        assert_eq!(third.cost_source, CostSource::ProviderReported);
        assert!((third.cost - 0.015).abs() < 1e-9);

        let titles = load_pi_session_titles(&messages);
        assert_eq!(
            titles
                .get(&(PLATFORM.to_string(), "sess-ultra-1".to_string()))
                .map(String::as_str),
            Some("Parser walkthrough")
        );

        let detail = extract_request_detail(&transcript, 1_796_868_005_000, 1_796_868_007_000)
            .unwrap();
        assert_eq!(detail.prompt.as_deref(), Some("Explain this parser"));
        assert_eq!(
            detail.output.as_deref(),
            Some("It parses JSONL transcripts cleanly.")
        );

        let tool_detail =
            extract_request_detail(&transcript, 1_796_868_003_500, 1_796_868_004_500).unwrap();
        assert_eq!(
            tool_detail.output.as_deref(),
            Some(r#"read({"path":"src/lib.rs"})"#)
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
