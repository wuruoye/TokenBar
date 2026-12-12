//! Codex JSONL parsing adapted from tokscale-core's MIT-licensed Codex parser.
//!
//! The implementation is owned by TokenBar and intentionally exposes only the
//! Codex behavior needed by the menu-bar app. It preserves the upstream parser's
//! cumulative-token, compaction, fork replay, turn-marker, and preview rules.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde_json::Value;

use super::{human_message_text, message_content_text};
use crate::usage::{
    content_preview_from_str, content_preview_from_value, normalize_reasoning_effort, normalize_workspace_key,
    workspace_label_from_key, BillingBasis, ServiceTier, TokenBreakdown, UnifiedMessage,
};

#[derive(Debug, Deserialize)]
struct CodexEntry {
    #[serde(rename = "type")]
    entry_type: String,
    timestamp: Option<String>,
    payload: Option<CodexPayload>,
}

#[derive(Debug, Deserialize)]
struct CodexPayload {
    id: Option<String>,
    forked_from_id: Option<String>,
    #[serde(rename = "type")]
    payload_type: Option<String>,
    content: Option<Value>,
    model: Option<String>,
    model_name: Option<String>,
    effort: Option<Value>,
    reasoning_effort: Option<Value>,
    model_info: Option<CodexModelInfo>,
    info: Option<CodexInfo>,
    rate_limits: Option<Value>,
    turn_id: Option<String>,
    time_to_first_token_ms: Option<i64>,
    started_at_ms: Option<i64>,
    item: Option<CodexCompletedItem>,
    source: Option<Value>,
    thread_source: Option<String>,
    cwd: Option<String>,
    model_provider: Option<String>,
    agent_nickname: Option<String>,
    message: Option<String>,
    role: Option<String>,
    thread_settings: Option<CodexThreadSettings>,
    /// `task_started` also carries the window, giving a per-turn reading even
    /// when a usage sample omits it.
    model_context_window: Option<i64>,
    /// The session's base instructions, logged once in `session_meta`. Codex is
    /// the only adapter that records system-prompt text locally, so it is the
    /// only platform whose composition can be split.
    base_instructions: Option<CodexBaseInstructions>,
}

#[derive(Debug, Deserialize)]
struct CodexBaseInstructions {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexThreadSettings {
    service_tier: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexCompletedItem {
    #[serde(rename = "type")]
    item_type: String,
}

#[derive(Debug, Deserialize)]
struct CodexModelInfo {
    slug: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexInfo {
    model: Option<String>,
    model_name: Option<String>,
    last_token_usage: Option<CodexTokenUsage>,
    total_token_usage: Option<CodexTokenUsage>,
    /// Codex records the active model's context window alongside each usage
    /// sample. It changes mid-session when the model or tier changes, so it is
    /// read per event rather than cached on the session.
    model_context_window: Option<i64>,
}

#[derive(Debug, Deserialize, Clone)]
struct CodexTokenUsage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
    cache_write_input_tokens: Option<i64>,
    reasoning_output_tokens: Option<i64>,
    total_tokens: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CodexTotals {
    input: i64,
    output: i64,
    cached: i64,
    cache_write: i64,
    reasoning: i64,
}

impl CodexTotals {
    fn from_usage(usage: &CodexTokenUsage) -> Self {
        Self {
            input: usage.input_tokens.unwrap_or(0).max(0),
            output: usage.output_tokens.unwrap_or(0).max(0),
            cached: usage
                .cached_input_tokens
                .unwrap_or(0)
                .max(usage.cache_read_input_tokens.unwrap_or(0))
                .max(0),
            cache_write: usage.cache_write_input_tokens.unwrap_or(0).max(0),
            reasoning: usage.reasoning_output_tokens.unwrap_or(0).max(0),
        }
    }

    fn delta_from(self, previous: Self) -> Option<Self> {
        if self.input < previous.input
            || self.output < previous.output
            || self.cached < previous.cached
            || self.cache_write < previous.cache_write
            || self.reasoning < previous.reasoning
        {
            return None;
        }
        Some(Self {
            input: self.input - previous.input,
            output: self.output - previous.output,
            cached: self.cached - previous.cached,
            cache_write: self.cache_write - previous.cache_write,
            reasoning: self.reasoning - previous.reasoning,
        })
    }

    fn saturating_add(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            output: self.output.saturating_add(other.output),
            cached: self.cached.saturating_add(other.cached),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            reasoning: self.reasoning.saturating_add(other.reasoning),
        }
    }

    fn total(self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cached)
            .saturating_add(self.cache_write)
            .saturating_add(self.reasoning)
    }

    fn is_within(self, baseline: Self) -> bool {
        self.input <= baseline.input
            && self.output <= baseline.output
            && self.cached <= baseline.cached
            && self.cache_write <= baseline.cache_write
            && self.reasoning <= baseline.reasoning
    }

    fn looks_like_stale_regression(self, previous: Self, last: Self) -> bool {
        let previous_total = previous.total();
        let current_total = self.total();
        let last_total = last.total();
        if previous_total <= 0 || current_total <= 0 || last_total <= 0 {
            return false;
        }
        current_total.saturating_mul(100) >= previous_total.saturating_mul(98)
            || current_total.saturating_add(last_total.saturating_mul(2)) >= previous_total
    }

    fn into_tokens(self) -> TokenBreakdown {
        // Codex reports cache reads and writes as subcategories of
        // `input_tokens`. TokenBar moves them into disjoint presentation
        // buckets so adding the rows reconstructs the provider's raw input
        // total exactly once.
        let clamped_cached = self.cached.min(self.input).max(0);
        let remaining_input = self.input.saturating_sub(clamped_cached);
        let clamped_cache_write = self.cache_write.min(remaining_input).max(0);
        TokenBreakdown {
            input: remaining_input.saturating_sub(clamped_cache_write),
            output: self.output.max(0),
            cache_read: clamped_cached,
            cache_write: clamped_cache_write,
            reasoning: self.reasoning.max(0),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CodexParseState {
    current_model: Option<String>,
    current_reasoning_effort: Option<String>,
    current_service_tier: ServiceTier,
    service_tier_consensus: Option<ServiceTier>,
    service_tier_conflicted: bool,
    current_billing: Option<BillingBasis>,
    current_turn_start_ms: Option<i64>,
    current_model_request_start_ms: Option<i64>,
    current_model_generation_start_ms: Option<i64>,
    current_model_first_response_ms: Option<i64>,
    current_model_response_end_ms: Option<i64>,
    pending_next_model_request_start_ms: Option<i64>,
    current_source_turn_id: Option<String>,
    previous_totals: Option<CodexTotals>,
    session_is_headless: bool,
    session_id_from_meta: Option<String>,
    session_forked_from_id: Option<String>,
    forked_child_session_id: Option<String>,
    forked_child_replay_session_id: Option<String>,
    session_provider: Option<String>,
    session_agent: Option<String>,
    session_workspace_key: Option<String>,
    session_workspace_label: Option<String>,
    session_is_subagent: bool,
    forked_child_waiting_for_turn_context: bool,
    forked_child_inherited_baseline: Option<CodexTotals>,
    forked_child_inherited_reported_total: Option<i64>,
    pending_turn_start: bool,
    accepts_response_item_user_messages: bool,
    pending_content_preview: Option<String>,
    pending_output_preview: Option<String>,
    forked_child_task_started_turn_ids: HashSet<String>,
    forked_child_is_user_fork: bool,
    /// Latest window seen on a usage or task-start event. A sample without its
    /// own window reuses this so the reading stays continuous.
    current_context_window: Option<i64>,
    /// Estimated system-prompt tokens from the logged base instructions.
    system_tokens: Option<i64>,
}

pub(super) use crate::cache::{
    CachedCodexIdentity as CodexSessionIdentity, CachedServiceTierSnapshot as ServiceTierSnapshot,
};

#[derive(Debug)]
pub(super) struct ParsedCodexFile {
    pub(super) messages: Vec<UnifiedMessage>,
    pub(super) service_tier_snapshots: Vec<ServiceTierSnapshot>,
    pub(super) identity: Option<CodexSessionIdentity>,
}

pub(super) fn parse_codex_file(path: &Path) -> Result<ParsedCodexFile, String> {
    let file = File::open(path)
        .map_err(|error| format!("could not open Codex session {}: {error}", path.display()))?;
    let session_id = session_id_from_path(path);
    let fallback_timestamp = file_modified_timestamp_ms(path);
    parse_codex_reader(
        BufReader::new(file),
        &session_id,
        fallback_timestamp,
        CodexParseState::default(),
    )
}

fn parse_codex_reader<R: BufRead>(
    mut reader: R,
    session_id: &str,
    fallback_timestamp: i64,
    mut state: CodexParseState,
) -> Result<ParsedCodexFile, String> {
    let mut messages = Vec::with_capacity(64);
    let mut service_tier_snapshots = Vec::new();
    let mut pending_model_messages = Vec::new();
    let mut identity: Option<CodexSessionIdentity> = None;
    let mut line = String::with_capacity(4096);
    let mut line_index: usize = 0;

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            // A rollout can be observed while Codex is partway through writing
            // a UTF-8 code point. Keep the valid prefix instead of dropping the
            // entire session for this refresh.
            Err(_) => break,
        }
        let current_line_index = line_index;
        line_index = line_index.saturating_add(1);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if current_line_index < 64
            && identity.is_none()
            && trimmed.contains("\"session_meta\"")
        {
            identity = parse_codex_session_identity_line(trimmed, session_id);
        }

        let mut handled = false;
        if let Ok(entry) = serde_json::from_str::<CodexEntry>(trimmed) {
            let entry_type = entry.entry_type;
            let entry_timestamp = entry.timestamp;

            if let Some(payload) = entry.payload {
                let parsed_entry_timestamp =
                    parse_codex_entry_timestamp(entry_timestamp.as_deref());
                let payload_model = extract_model(&payload);
                let is_token_count = entry_type == "event_msg"
                    && payload.payload_type.as_deref() == Some("token_count");
                let is_response_item = entry_type == "response_item";
                let response_item_is_tool_output =
                    is_response_item && codex_response_item_is_tool_output(&payload);
                let response_item_is_model_input =
                    is_response_item && codex_response_item_is_model_input(&payload);
                let is_thread_settings_applied = entry_type == "event_msg"
                    && payload.payload_type.as_deref() == Some("thread_settings_applied");
                let service_tier_snapshot = is_thread_settings_applied
                    .then(|| {
                        payload
                            .thread_settings
                            .as_ref()
                            .and_then(|settings| settings.service_tier.as_deref())
                    })
                    .flatten();
                let info_model = is_token_count
                    .then(|| payload.info.as_ref().and_then(extract_model_from_info))
                    .flatten();
                let event_model = payload_model.clone().or(info_model.clone());

                if state.forked_child_waiting_for_turn_context {
                    if entry_type == "turn_context"
                        && forked_child_turn_starts_own_session(&state, payload.turn_id.as_deref())
                    {
                        state.forked_child_waiting_for_turn_context = false;
                        state.forked_child_replay_session_id = None;
                        state.forked_child_task_started_turn_ids.clear();
                        state.forked_child_is_user_fork = false;
                        begin_forked_child_service_tier_tracking(&mut state);
                        if let Some(id) = state.forked_child_session_id.as_ref() {
                            state.session_id_from_meta = Some(id.clone());
                        }
                        state.current_model = payload_model.clone();
                        handled = true;
                    } else {
                        if is_thread_settings_applied {
                            record_service_tier_snapshot(&mut state, service_tier_snapshot, false);
                        }
                        if entry_type == "event_msg"
                            && payload.payload_type.as_deref() == Some("task_started")
                        {
                            if let Some(turn_id) = payload.turn_id.as_ref() {
                                state
                                    .forked_child_task_started_turn_ids
                                    .insert(turn_id.clone());
                            }
                        }
                        if entry_type == "session_meta" {
                            if let Some(id) = payload.id.as_ref() {
                                if state
                                    .forked_child_session_id
                                    .as_deref()
                                    .is_some_and(|child_id| child_id != id)
                                {
                                    state.forked_child_replay_session_id = Some(id.clone());
                                }
                            }
                        }
                        if is_token_count {
                            if let Some(info) = payload.info.as_ref() {
                                remember_forked_child_inherited_baseline(&mut state, info);
                            }
                        }
                        continue;
                    }
                }

                if !pending_model_messages.is_empty()
                    && event_model.is_none()
                    && !is_token_count
                    && entry_type != "session_meta"
                    && !is_response_item
                {
                    flush_pending_model_messages(
                        &mut pending_model_messages,
                        &mut messages,
                        "unknown",
                    );
                }

                if entry_type == "session_meta" {
                    apply_session_meta(&mut state, &payload);
                }

                if is_thread_settings_applied {
                    if let Some(timestamp_ms) =
                        parse_codex_entry_timestamp(entry_timestamp.as_deref())
                    {
                        service_tier_snapshots.push(ServiceTierSnapshot {
                            timestamp_ms,
                            tier: service_tier_from_raw(service_tier_snapshot),
                        });
                    }
                    record_service_tier_snapshot(&mut state, service_tier_snapshot, true);
                    handled = true;
                }

                if entry_type == "event_msg"
                    && payload.payload_type.as_deref() == Some("task_started")
                {
                    if let Some(window) = payload.model_context_window.filter(|window| *window > 0) {
                        state.current_context_window = Some(window);
                    }
                    state.current_source_turn_id.clone_from(&payload.turn_id);
                    state.pending_turn_start = true;
                    state.accepts_response_item_user_messages = false;
                    state.pending_content_preview = None;
                    handled = true;
                }

                if entry_type == "turn_context" {
                    state.current_model = payload_model.clone();
                    state.current_reasoning_effort = payload.effort.as_ref()
                        .or(payload.reasoning_effort.as_ref())
                        .and_then(Value::as_str)
                        .and_then(normalize_reasoning_effort);
                    state.current_turn_start_ms = parsed_entry_timestamp;
                    state.current_model_request_start_ms = parsed_entry_timestamp;
                    state.current_model_generation_start_ms = None;
                    state.current_model_first_response_ms = None;
                    state.current_model_response_end_ms = None;
                    state.pending_next_model_request_start_ms = None;
                    state.accepts_response_item_user_messages = true;
                    if let Some(model) = state.current_model.as_ref() {
                        flush_pending_model_messages(
                            &mut pending_model_messages,
                            &mut messages,
                            model,
                        );
                    }
                    handled = true;
                }

                if entry_type == "event_msg"
                    && payload.payload_type.as_deref() == Some("user_message")
                {
                    if let Some(text) = payload.message.as_deref().and_then(human_message_text) {
                        begin_human_turn(
                            &mut state,
                            parsed_entry_timestamp,
                            content_preview_from_str(text),
                        );
                    }
                    handled = true;
                }

                if entry_type == "event_msg"
                    && payload.payload_type.as_deref() == Some("agent_message")
                {
                    if state.session_is_subagent {
                        state.pending_output_preview = payload
                            .message
                            .as_deref()
                            .and_then(content_preview_from_str);
                    }
                    handled = true;
                }

                if entry_type == "event_msg"
                    && payload.payload_type.as_deref() == Some("task_complete")
                {
                    if let Some(time_to_first_token_ms) = payload
                        .time_to_first_token_ms
                        .filter(|duration| *duration >= 0)
                    {
                        attach_time_to_first_token(
                            &mut messages,
                            &mut pending_model_messages,
                            payload.turn_id.as_deref(),
                            time_to_first_token_ms,
                        );
                    }
                    if state.current_source_turn_id.as_deref() == payload.turn_id.as_deref() {
                        state.current_source_turn_id = None;
                        state.accepts_response_item_user_messages = false;
                    }
                    handled = true;
                }

                if entry_type == "event_msg"
                    && payload.payload_type.as_deref() == Some("item_completed")
                    && payload.item.as_ref().is_some_and(|item| {
                        matches!(item.item_type.as_str(), "Reasoning" | "AgentMessage")
                    })
                {
                    if let Some(start_ms) = payload.started_at_ms.filter(|start| {
                        *start >= 0
                            && parsed_entry_timestamp.is_some_and(|end| *start <= end)
                            && state.current_model_request_start_ms
                                .is_some_and(|request_start| *start >= request_start)
                    }) {
                        state.current_model_generation_start_ms = Some(
                            state.current_model_generation_start_ms
                                .map_or(start_ms, |existing| existing.min(start_ms)),
                        );
                    }
                }

                if is_response_item {
                    if state.accepts_response_item_user_messages {
                        if let Some(preview) = codex_response_item_user_preview(&payload) {
                            begin_human_turn(
                                &mut state,
                                parsed_entry_timestamp,
                                Some(preview),
                            );
                        }
                    }
                    if let Some(timestamp_ms) = parsed_entry_timestamp {
                        if response_item_is_tool_output || response_item_is_model_input {
                            state.pending_next_model_request_start_ms = Some(
                                state
                                    .pending_next_model_request_start_ms
                                    .map_or(timestamp_ms, |existing| existing.max(timestamp_ms)),
                            );
                        } else {
                            if let Some(next_start_ms) =
                                state.pending_next_model_request_start_ms.take()
                            {
                                state.current_model_request_start_ms = Some(next_start_ms);
                            } else if state.current_model_request_start_ms.is_none() {
                                state.current_model_request_start_ms =
                                    state.current_turn_start_ms;
                            }
                            state.current_model_first_response_ms = Some(
                                state
                                    .current_model_first_response_ms
                                    .map_or(timestamp_ms, |existing| existing.min(timestamp_ms)),
                            );
                            state.current_model_response_end_ms = Some(
                                state
                                    .current_model_response_end_ms
                                    .map_or(timestamp_ms, |existing| existing.max(timestamp_ms)),
                            );
                        }
                    }
                    handled = true;
                }

                if is_token_count {
                    handled = true;
                    let model_request_start_ms = state
                        .current_model_request_start_ms
                        .or(state.current_turn_start_ms);
                    let model_duration_ms = duration_between_ms(
                        model_request_start_ms.or(state.current_model_generation_start_ms),
                        state.current_model_response_end_ms,
                    );
                    let time_to_first_token_ms = nonnegative_duration_between_ms(
                        model_request_start_ms,
                        state.current_model_generation_start_ms,
                    );
                    state.current_model_request_start_ms = latest_timestamp_ms(
                        parsed_entry_timestamp,
                        state.pending_next_model_request_start_ms,
                    );
                    state.current_model_first_response_ms = None;
                    state.current_model_generation_start_ms = None;
                    state.current_model_response_end_ms = None;
                    state.pending_next_model_request_start_ms = None;
                    if let Some(billing) = billing_from_rate_limits(payload.rate_limits.as_ref()) {
                        state.current_billing = Some(billing);
                    }

                    let Some(info) = payload.info else {
                        continue;
                    };
                    let model = payload_model
                        .or(info_model)
                        .or_else(|| state.current_model.clone());
                    if let Some(model) = model.as_ref() {
                        state.current_model = Some(model.clone());
                        flush_pending_model_messages(
                            &mut pending_model_messages,
                            &mut messages,
                            model,
                        );
                    }

                    let total_usage = info.total_token_usage.as_ref().map(CodexTotals::from_usage);
                    let last_usage = info.last_token_usage.as_ref().map(CodexTotals::from_usage);
                    // A usage sample normally carries the window; when it does
                    // not, the last one seen still describes this session.
                    if let Some(window) = info.model_context_window.filter(|window| *window > 0) {
                        state.current_context_window = Some(window);
                    }
                    if forked_child_should_skip_inherited_snapshot(
                        &state,
                        info.total_token_usage.as_ref(),
                        total_usage,
                    ) {
                        continue;
                    }
                    state.forked_child_inherited_baseline = None;
                    state.forked_child_inherited_reported_total = None;

                    let (tokens, next_totals) =
                        match (total_usage, last_usage, state.previous_totals) {
                            (Some(total), Some(last), Some(previous)) => {
                                if total == previous {
                                    continue;
                                }
                                if total.delta_from(previous).is_none()
                                    && total.looks_like_stale_regression(previous, last)
                                {
                                    continue;
                                }
                                (last.into_tokens(), Some(total))
                            }
                            (Some(total), Some(last), None) => (last.into_tokens(), Some(total)),
                            (Some(total), None, Some(previous)) => {
                                if total == previous {
                                    continue;
                                }
                                let Some(delta) = total.delta_from(previous) else {
                                    state.previous_totals = Some(total);
                                    continue;
                                };
                                (delta.into_tokens(), Some(total))
                            }
                            (Some(total), None, None) => (total.into_tokens(), Some(total)),
                            (None, Some(last), Some(previous)) => {
                                (last.into_tokens(), Some(previous.saturating_add(last)))
                            }
                            (None, Some(last), None) => (last.into_tokens(), None),
                            (None, None, _) => continue,
                        };

                    if tokens.total() == 0 {
                        continue;
                    }
                    state.previous_totals = next_totals;

                    let parsed_timestamp = parsed_entry_timestamp;
                    let timestamp = parsed_timestamp.unwrap_or(fallback_timestamp);
                    let duration_ms =
                        duration_between_ms(state.current_turn_start_ms, parsed_timestamp);
                    let agent = if state.session_is_headless {
                        Some("headless".to_string())
                    } else {
                        state.session_agent.clone()
                    };
                    let provider = state
                        .session_provider
                        .as_deref()
                        .or_else(|| model.as_deref().and_then(inferred_provider_from_model))
                        .unwrap_or("openai");

                    let mut message = UnifiedMessage::new_with_agent(
                        "codex",
                        model.clone().unwrap_or_else(|| "unknown".to_string()),
                        provider,
                        session_id,
                        timestamp,
                        tokens,
                        0.0,
                        agent,
                    );
                    message.service_tier = state.current_service_tier;
                    message.billing = state.current_billing;
                    message.reasoning_effort.clone_from(&state.current_reasoning_effort);
                    message.duration_ms = duration_ms;
                    message.model_duration_ms = model_duration_ms;
                    message.time_to_first_token_ms = time_to_first_token_ms;
                    message.source_turn_id = state.current_source_turn_id.clone();
                    // Codex reports this request's prompt directly in
                    // `last_token_usage`; prefer it over summing the buckets.
                    message.prompt_tokens = Some(
                        info.last_token_usage
                            .as_ref()
                            .and_then(|usage| usage.input_tokens)
                            .map(|input| input.max(0))
                            .unwrap_or_else(|| {
                                message
                                    .tokens
                                    .input
                                    .max(0)
                                    .saturating_add(message.tokens.cache_read.max(0))
                                    .saturating_add(message.tokens.cache_write.max(0))
                            }),
                    );
                    message.context_window = state.current_context_window;
                    message.system_tokens = state.system_tokens;
                    if state.pending_turn_start {
                        message.is_turn_start = true;
                        state.pending_turn_start = false;
                    }
                    message.set_content_preview(state.pending_content_preview.take());
                    message.set_output_preview(state.pending_output_preview.take());
                    if parsed_timestamp.is_some() || total_usage.is_some() {
                        let dedup_scope_id = state
                            .session_forked_from_id
                            .as_deref()
                            .or(state.session_id_from_meta.as_deref())
                            .unwrap_or(session_id);
                        set_codex_dedup_key(
                            &mut message,
                            model.as_deref().unwrap_or("unknown"),
                            dedup_scope_id,
                            total_usage,
                        );
                    }
                    message.set_workspace(
                        state.session_workspace_key.clone(),
                        state.session_workspace_label.clone(),
                    );
                    if model.is_some() {
                        messages.push(message);
                    } else {
                        pending_model_messages.push(message);
                    }
                }
            }

            if entry_type == "session_meta" {
                handled = true;
            }
        }

        if handled {
            continue;
        }

        if state.forked_child_waiting_for_turn_context
            && serde_json::from_str::<Value>(trimmed).is_ok()
        {
            continue;
        }

        let headless_message = parse_codex_headless_line(
            trimmed,
            session_id,
            &mut state.current_model,
            fallback_timestamp,
            state.session_provider.as_deref(),
            &state.session_agent,
            state.session_is_headless,
        );
        if !pending_model_messages.is_empty() {
            let model = state.current_model.as_deref().unwrap_or("unknown");
            flush_pending_model_messages(&mut pending_model_messages, &mut messages, model);
        }
        if let Some(mut message) = headless_message {
            message.service_tier = state.current_service_tier;
            message.billing = state.current_billing;
            message.reasoning_effort.clone_from(&state.current_reasoning_effort);
            message.set_workspace(
                state.session_workspace_key.clone(),
                state.session_workspace_label.clone(),
            );
            messages.push(message);
        }
    }

    flush_pending_model_messages(&mut pending_model_messages, &mut messages, "unknown");
    backfill_homogeneous_service_tier(&mut messages, &state);
    backfill_leading_billing(&mut messages);
    Ok(ParsedCodexFile {
        messages,
        service_tier_snapshots,
        identity,
    })
}

fn parse_codex_session_identity_line(
    line: &str,
    physical_id: &str,
) -> Option<CodexSessionIdentity> {
    let entry = serde_json::from_str::<Value>(line).ok()?;
    if entry.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let payload = entry.get("payload")?;
    let started_at_ms = entry
        .get("timestamp")
        .or_else(|| payload.get("timestamp"))
        .and_then(|value| {
            value.as_i64().or_else(|| {
                value
                    .as_str()
                    .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                    .map(|ts| ts.timestamp_millis())
            })
        });
    let upstream_id = payload
        .get("id")?
        .as_str()
        .filter(|id| !id.is_empty())?
        .to_string();
    let structured_parent = forked_from_id_from_source(payload.get("source"));
    let legacy_parent = (payload.get("thread_source").and_then(Value::as_str) == Some("subagent"))
        .then(|| payload.get("forked_from_id").and_then(Value::as_str))
        .flatten()
        .filter(|id| !id.is_empty());
    Some(CodexSessionIdentity {
        physical_id: physical_id.to_string(),
        upstream_id,
        subagent_parent_id: structured_parent.or(legacy_parent).map(str::to_string),
        started_at_ms,
    })
}

fn apply_session_meta(state: &mut CodexParseState, payload: &CodexPayload) {
    if codex_source_is_exec(payload.source.as_ref()) {
        state.session_is_headless = true;
    }
    if forked_from_id_from_source(payload.source.as_ref()).is_some()
        || (payload.thread_source.as_deref() == Some("subagent")
            && payload
                .forked_from_id
                .as_deref()
                .is_some_and(|id| !id.is_empty()))
    {
        state.session_is_subagent = true;
    }
    if let Some(id) = payload.id.as_ref() {
        state.session_id_from_meta = Some(id.clone());
    }
    let forked_from_id = payload
        .forked_from_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or_else(|| forked_from_id_from_source(payload.source.as_ref()));
    if let Some(forked_from_id) = forked_from_id {
        let repeated_active_child_meta = !state.forked_child_waiting_for_turn_context
            && payload.id.is_some()
            && state.forked_child_session_id.as_deref() == payload.id.as_deref();
        state.session_forked_from_id = Some(forked_from_id.to_string());
        state.forked_child_session_id = payload.id.clone();
        if !repeated_active_child_meta {
            state.forked_child_waiting_for_turn_context = true;
            state.forked_child_replay_session_id = None;
            state.forked_child_inherited_baseline = None;
            state.forked_child_inherited_reported_total = None;
            state.forked_child_task_started_turn_ids.clear();
            state.forked_child_is_user_fork = payload.thread_source.as_deref() == Some("user");
            state.current_service_tier = ServiceTier::Unknown;
            state.current_reasoning_effort = None;
            state.service_tier_consensus = None;
            state.service_tier_conflicted = false;
            state.current_model_request_start_ms = None;
            state.current_model_generation_start_ms = None;
            state.current_model_first_response_ms = None;
            state.current_model_response_end_ms = None;
            state.pending_next_model_request_start_ms = None;
            state.current_source_turn_id = None;
            state.accepts_response_item_user_messages = false;
        }
    }
    if let Some(provider) = payload.model_provider.as_ref() {
        state.session_provider = Some(provider.clone());
    }
    if let Some(agent) = payload.agent_nickname.as_ref() {
        state.session_agent = Some(agent.clone());
    }
    if let Some(cwd) = payload.cwd.as_ref() {
        let (key, label) = codex_workspace_from_cwd(cwd);
        state.session_workspace_key = key;
        state.session_workspace_label = label;
    }
    if let Some(text) = payload
        .base_instructions
        .as_ref()
        .and_then(|instructions| instructions.text.as_deref())
    {
        state.system_tokens = Some(crate::estimate_tokens(text));
    }
}

fn service_tier_from_raw(raw: Option<&str>) -> ServiceTier {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("ultrafast" | "ultra_fast" | "ultra-fast") => ServiceTier::Ultrafast,
        Some("priority" | "fast") => ServiceTier::Fast,
        Some("default" | "standard") => ServiceTier::Standard,
        _ => ServiceTier::Unknown,
    }
}

fn record_service_tier_snapshot(
    state: &mut CodexParseState,
    raw: Option<&str>,
    contributes_to_consensus: bool,
) {
    let tier = service_tier_from_raw(raw);
    state.current_service_tier = tier;
    if !contributes_to_consensus {
        return;
    }

    if tier == ServiceTier::Unknown {
        state.service_tier_conflicted = true;
        return;
    }
    match state.service_tier_consensus {
        None => state.service_tier_consensus = Some(tier),
        Some(existing) if existing == tier => {}
        Some(_) => state.service_tier_conflicted = true,
    }
}

fn begin_forked_child_service_tier_tracking(state: &mut CodexParseState) {
    state.service_tier_consensus =
        (state.current_service_tier != ServiceTier::Unknown).then_some(state.current_service_tier);
    state.service_tier_conflicted = false;
}

fn backfill_homogeneous_service_tier(messages: &mut [UnifiedMessage], state: &CodexParseState) {
    if state.service_tier_conflicted {
        return;
    }
    let Some(tier) = state.service_tier_consensus else {
        return;
    };
    for message in messages {
        if message.service_tier == ServiceTier::Unknown {
            message.service_tier = tier;
        }
    }
}

/// Reads how a request was paid for from the rate-limit snapshot Codex logs
/// with each token count. Only ChatGPT sign-in reports a plan; once a usage
/// window is spent, further requests draw on purchased credits. Returns `None`
/// when the snapshot is missing, so the session's last known basis applies.
fn billing_from_rate_limits(rate_limits: Option<&Value>) -> Option<BillingBasis> {
    let rate_limits = rate_limits?.as_object()?;
    rate_limits
        .get("plan_type")?
        .as_str()
        .filter(|plan| !plan.trim().is_empty())?;
    let limit_reached = rate_limits
        .get("rate_limit_reached_type")
        .and_then(Value::as_str)
        .is_some_and(|reached| !reached.trim().is_empty());
    let window_spent = ["primary", "secondary"].iter().any(|window| {
        rate_limits
            .get(*window)
            .and_then(|window| window.get("used_percent"))
            .and_then(Value::as_f64)
            .is_some_and(|used| used >= 100.0)
    });
    Some(if limit_reached || window_spent {
        BillingBasis::ChatGptCredits
    } else {
        BillingBasis::ChatGptIncluded
    })
}

/// A session's first token counts can arrive before Codex has a rate-limit
/// snapshot. They were paid for the same way as the first request that has one.
fn backfill_leading_billing(messages: &mut [UnifiedMessage]) {
    let Some(first_known) = messages.iter().find_map(|message| message.billing) else {
        return;
    };
    for message in messages.iter_mut().take_while(|message| message.billing.is_none()) {
        message.billing = Some(first_known);
    }
}

fn session_id_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("unknown")
        .to_string()
}

fn file_modified_timestamp_ms(path: &Path) -> i64 {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn codex_workspace_from_cwd(cwd: &str) -> (Option<String>, Option<String>) {
    let key = normalize_codex_workspace_key(cwd);
    let label = key.as_deref().and_then(workspace_label_from_key);
    if label.is_none() {
        return (None, None);
    }
    (key, label)
}

fn normalize_codex_workspace_key(raw: &str) -> Option<String> {
    let normalized = normalize_workspace_key(raw)?;
    if normalized.chars().any(char::is_control) || !looks_like_explicit_workspace_path(&normalized)
    {
        return None;
    }
    Some(normalized)
}

fn looks_like_explicit_workspace_path(path: &str) -> bool {
    if path.starts_with("//") || path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

fn codex_source_is_exec(source: Option<&Value>) -> bool {
    source.and_then(Value::as_str) == Some("exec")
}

pub(super) fn forked_from_id_from_source(source: Option<&Value>) -> Option<&str> {
    source?
        .get("subagent")?
        .get("thread_spawn")?
        .get("parent_thread_id")?
        .as_str()
        .filter(|id| !id.is_empty())
}

fn forked_child_turn_starts_own_session(state: &CodexParseState, turn_id: Option<&str>) -> bool {
    if state.forked_child_replay_session_id.is_none() {
        return true;
    }
    let Some(child_session_id) = state.forked_child_session_id.as_deref() else {
        return true;
    };

    match (turn_id, codex_uuid_v7_order_key(child_session_id)) {
        (Some(turn_id), Some(child_key)) => {
            let Some(turn_key) = codex_uuid_v7_order_key(turn_id) else {
                // Once a different session id has confirmed that this file is
                // replaying its parent, an unorderable legacy turn id is not
                // evidence that the child has started. Nested forks can replay
                // old UUIDv4 turns before reaching the child's own UUIDv7 turn.
                return false;
            };
            match turn_key[..12].cmp(&child_key[..12]) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Less => false,
                std::cmp::Ordering::Equal => {
                    state.forked_child_is_user_fork
                        || state.forked_child_task_started_turn_ids.contains(turn_id)
                }
            }
        }
        _ => true,
    }
}

fn codex_uuid_v7_order_key(id: &str) -> Option<String> {
    let mut parts = id.split('-');
    let first = parts.next()?;
    let second = parts.next()?;
    let third = parts.next()?;
    let fourth = parts.next()?;
    let fifth = parts.next()?;
    if parts.next().is_some()
        || first.len() != 8
        || second.len() != 4
        || third.len() != 4
        || fourth.len() != 4
        || fifth.len() != 12
        || !third.starts_with('7')
    {
        return None;
    }
    let mut key = String::with_capacity(32);
    for part in [first, second, third, fourth, fifth] {
        if !part.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        key.push_str(&part.to_ascii_lowercase());
    }
    Some(key)
}

fn parse_codex_entry_timestamp(timestamp: Option<&str>) -> Option<i64> {
    timestamp
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|date_time| date_time.timestamp_millis())
}

fn duration_between_ms(start_ms: Option<i64>, end_ms: Option<i64>) -> Option<i64> {
    let duration = end_ms?.saturating_sub(start_ms?);
    (duration > 0).then_some(duration)
}

fn nonnegative_duration_between_ms(start_ms: Option<i64>, end_ms: Option<i64>) -> Option<i64> {
    let duration = end_ms?.saturating_sub(start_ms?);
    (duration >= 0).then_some(duration)
}

fn latest_timestamp_ms(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(timestamp), None) | (None, Some(timestamp)) => Some(timestamp),
        (None, None) => None,
    }
}

fn attach_time_to_first_token(
    messages: &mut [UnifiedMessage],
    pending_messages: &mut [UnifiedMessage],
    source_turn_id: Option<&str>,
    time_to_first_token_ms: i64,
) {
    let Some(source_turn_id) = source_turn_id else {
        return;
    };
    if let Some(message) = messages
        .iter_mut()
        .chain(pending_messages.iter_mut())
        .find(|message| {
            message.is_turn_start
                && message.source_turn_id.as_deref() == Some(source_turn_id)
        })
    {
        message.time_to_first_token_ms = Some(time_to_first_token_ms);
    }
}

fn codex_response_item_is_tool_output(payload: &CodexPayload) -> bool {
    payload
        .payload_type
        .as_deref()
        .is_some_and(|payload_type| payload_type.ends_with("_output"))
}

fn codex_response_item_is_model_input(payload: &CodexPayload) -> bool {
    payload.payload_type.as_deref() == Some("message")
        && payload
            .role
            .as_deref()
            .is_some_and(|role| role != "assistant")
}

fn codex_response_item_user_preview(payload: &CodexPayload) -> Option<String> {
    (payload.payload_type.as_deref() == Some("message")
        && payload.role.as_deref() == Some("user"))
    .then(|| {
        payload
            .content
            .as_ref()
            .and_then(|content| message_content_text(content, "user"))
            .as_deref()
            .and_then(content_preview_from_str)
    })
    .flatten()
}

fn begin_human_turn(
    state: &mut CodexParseState,
    timestamp_ms: Option<i64>,
    preview: Option<String>,
) {
    state.pending_turn_start = true;
    state.current_turn_start_ms = timestamp_ms.or(state.current_turn_start_ms);
    state.current_model_request_start_ms = state.current_turn_start_ms;
    state.current_model_generation_start_ms = None;
    state.current_model_first_response_ms = None;
    state.current_model_response_end_ms = None;
    state.pending_next_model_request_start_ms = None;
    state.pending_content_preview = preview;
}

fn extract_model(payload: &CodexPayload) -> Option<String> {
    payload
        .model_info
        .as_ref()
        .and_then(|info| info.slug.clone())
        .filter(|model| !model.is_empty())
        .or(payload.model.clone().filter(|model| !model.is_empty()))
        .or(payload.model_name.clone().filter(|model| !model.is_empty()))
        .or(payload.info.as_ref().and_then(extract_model_from_info))
}

fn extract_model_from_info(info: &CodexInfo) -> Option<String> {
    info.model
        .clone()
        .filter(|model| !model.is_empty())
        .or(info.model_name.clone().filter(|model| !model.is_empty()))
}

fn reported_total_tokens(usage: &CodexTokenUsage) -> Option<i64> {
    usage.total_tokens.filter(|total| *total >= 0)
}

fn remember_forked_child_inherited_baseline(state: &mut CodexParseState, info: &CodexInfo) {
    let Some(total_usage) = info.total_token_usage.as_ref() else {
        return;
    };
    let totals = CodexTotals::from_usage(total_usage);
    state.previous_totals = Some(totals);
    state.forked_child_inherited_baseline = Some(totals);
    state.forked_child_inherited_reported_total = reported_total_tokens(total_usage);
}

fn forked_child_should_skip_inherited_snapshot(
    state: &CodexParseState,
    total_usage: Option<&CodexTokenUsage>,
    totals: Option<CodexTotals>,
) -> bool {
    if let (Some(usage), Some(baseline)) =
        (total_usage, state.forked_child_inherited_reported_total)
    {
        if reported_total_tokens(usage).is_some_and(|total| total <= baseline) {
            return true;
        }
    }
    if let (Some(totals), Some(baseline)) = (totals, state.forked_child_inherited_baseline) {
        return totals.is_within(baseline);
    }
    false
}

fn codex_token_count_dedup_key(
    message: &UnifiedMessage,
    model: &str,
    upstream_session_id: &str,
    total_usage: Option<CodexTotals>,
) -> String {
    if let Some(total) = total_usage {
        return format!(
            "codex:token_count-total:{}:{}:{}:{}:{}:{}:{}:{}",
            upstream_session_id,
            message.provider_id,
            model,
            total.input,
            total.output,
            total.cached,
            total.cache_write,
            total.reasoning
        );
    }
    format!(
        "codex:token_count:{}:{}:{}:{}:{}:{}:{}:{}",
        message.timestamp,
        message.provider_id,
        model,
        message.tokens.input,
        message.tokens.output,
        message.tokens.cache_read,
        message.tokens.cache_write,
        message.tokens.reasoning
    )
}

fn set_codex_dedup_key(
    message: &mut UnifiedMessage,
    model: &str,
    upstream_session_id: &str,
    total_usage: Option<CodexTotals>,
) {
    if message.dedup_key.is_none() {
        message.dedup_key = Some(codex_token_count_dedup_key(
            message,
            model,
            upstream_session_id,
            total_usage,
        ));
    }
}

fn flush_pending_model_messages(
    pending: &mut Vec<UnifiedMessage>,
    messages: &mut Vec<UnifiedMessage>,
    model: &str,
) {
    for mut message in pending.drain(..) {
        let upstream_session_id = message.session_id.clone();
        set_codex_dedup_key(&mut message, model, &upstream_session_id, None);
        message.model_id = model.to_string();
        messages.push(message);
    }
}

fn inferred_provider_from_model(model: &str) -> Option<&'static str> {
    let model = model.to_ascii_lowercase();
    if model.contains("gpt")
        || model.contains("openai")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
    {
        Some("openai")
    } else {
        None
    }
}

fn parse_codex_headless_line(
    line: &str,
    session_id: &str,
    current_model: &mut Option<String>,
    fallback_timestamp: i64,
    session_provider: Option<&str>,
    session_agent: &Option<String>,
    session_is_headless: bool,
) -> Option<UnifiedMessage> {
    let value: Value = serde_json::from_str(line).ok()?;
    if let Some(model) = extract_model_from_value(&value) {
        *current_model = Some(model);
    }
    let usage = value
        .get("usage")
        .or_else(|| value.get("data").and_then(|data| data.get("usage")))
        .or_else(|| value.get("result").and_then(|data| data.get("usage")))
        .or_else(|| value.get("response").and_then(|data| data.get("usage")))?;
    let cached = extract_i64(usage.get("cached_input_tokens"))
        .or_else(|| extract_i64(usage.get("cache_read_input_tokens")))
        .or_else(|| extract_i64(usage.get("cached_tokens")))
        .unwrap_or(0)
        .max(0);
    let input = extract_i64(usage.get("input_tokens"))
        .or_else(|| extract_i64(usage.get("prompt_tokens")))
        .or_else(|| extract_i64(usage.get("input")))
        .unwrap_or(0)
        .max(0);
    let cache_write = extract_i64(usage.get("cache_write_input_tokens"))
        .or_else(|| extract_i64(usage.get("cache_write_tokens")))
        .unwrap_or(0)
        .max(0);
    let output = extract_i64(usage.get("output_tokens"))
        .or_else(|| extract_i64(usage.get("completion_tokens")))
        .or_else(|| extract_i64(usage.get("output")))
        .unwrap_or(0)
        .max(0);
    if input == 0 && output == 0 && cached == 0 && cache_write == 0 {
        return None;
    }
    let clamped_cached = cached.min(input);
    let remaining_input = input.saturating_sub(clamped_cached);
    let clamped_cache_write = cache_write.min(remaining_input);
    let model = extract_model_from_value(&value)
        .or_else(|| current_model.clone())
        .unwrap_or_else(|| "unknown".to_string());
    let timestamp = value
        .get("timestamp")
        .or_else(|| value.get("time"))
        .or_else(|| value.get("created_at"))
        .or_else(|| value.get("data").and_then(|data| data.get("timestamp")))
        .and_then(parse_timestamp_value)
        .unwrap_or(fallback_timestamp);
    let provider = session_provider
        .or_else(|| inferred_provider_from_model(&model))
        .unwrap_or("openai");
    let agent = if session_is_headless {
        Some("headless".to_string())
    } else {
        session_agent.clone()
    };
    let mut message = UnifiedMessage::new_with_agent(
        "codex",
        &model,
        provider,
        session_id,
        timestamp,
        TokenBreakdown {
            input: remaining_input.saturating_sub(clamped_cache_write),
            output,
            cache_read: clamped_cached,
            cache_write: clamped_cache_write,
            reasoning: 0,
        },
        0.0,
        agent,
    );
    message.set_content_preview(
        value
            .get("input")
            .or_else(|| value.get("prompt"))
            .or_else(|| value.get("message"))
            .or_else(|| value.get("data").and_then(|data| data.get("input")))
            .and_then(content_preview_from_value),
    );
    Some(message)
}

fn extract_model_from_value(value: &Value) -> Option<String> {
    extract_string(value.get("model"))
        .or_else(|| extract_string(value.get("model_name")))
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| extract_string(data.get("model")))
        })
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| extract_string(data.get("model_name")))
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| extract_string(response.get("model")))
        })
}

fn extract_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

fn extract_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn parse_timestamp_value(value: &Value) -> Option<i64> {
    extract_i64(Some(value)).or_else(|| {
        value
            .as_str()
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|date_time| date_time.timestamp_millis())
    })
}
