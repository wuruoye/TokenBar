use std::cell::Cell;
use std::str::FromStr;

use chrono::{Datelike, Local, NaiveDate, Offset, TimeZone, Utc};
use serde::{Deserialize, Serialize};

const CONTENT_PREVIEW_MAX_CHARS: usize = 160;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatisticsTimeZone {
    Utc,
    #[default]
    Local,
}

impl StatisticsTimeZone {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Utc => "utc",
            Self::Local => "local",
        }
    }

    pub fn date_at_ms(self, timestamp_ms: i64) -> Option<NaiveDate> {
        match self {
            Self::Utc => chrono::DateTime::<Utc>::from_timestamp_millis(timestamp_ms)
                .map(|timestamp| timestamp.date_naive()),
            Self::Local => fast_local_date_at_ms(timestamp_ms),
        }
    }

    pub fn snapshot_name(self) -> String {
        match self {
            Self::Utc => "UTC".to_string(),
            Self::Local => iana_time_zone::get_timezone().unwrap_or_else(|_| {
                Local
                    .timestamp_millis_opt(Utc::now().timestamp_millis())
                    .single()
                    .map(|timestamp| timestamp.offset().to_string())
                    .unwrap_or_else(|| "local".to_string())
            }),
        }
    }

    pub fn normalize_message_dates(self, messages: &mut [UnifiedMessage]) {
        for message in messages {
            message.date = self
                .date_at_ms(message.timestamp)
                .map(format_naive_date)
                .unwrap_or_default();
        }
    }
}

impl FromStr for StatisticsTimeZone {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "utc" => Ok(Self::Utc),
            "local" => Ok(Self::Local),
            _ => Err("statistics timezone must be utc or local".to_string()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenBreakdown {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheWriteBreakdown {
    pub five_minute: i64,
    pub one_hour: i64,
}

impl TokenBreakdown {
    pub fn total(&self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.reasoning)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenCostBreakdown {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub reasoning: f64,
}

impl TokenCostBreakdown {
    pub fn total(&self) -> f64 {
        self.input + self.output + self.cache_read + self.cache_write + self.reasoning
    }

    pub fn scaled(self, multiplier: f64) -> Option<Self> {
        let scaled = Self {
            input: self.input * multiplier,
            output: self.output * multiplier,
            cache_read: self.cache_read * multiplier,
            cache_write: self.cache_write * multiplier,
            reasoning: self.reasoning * multiplier,
        };
        scaled.is_valid().then_some(scaled)
    }

    pub fn add_assign(&mut self, other: &Self) {
        self.input = add_cost(self.input, other.input);
        self.output = add_cost(self.output, other.output);
        self.cache_read = add_cost(self.cache_read, other.cache_read);
        self.cache_write = add_cost(self.cache_write, other.cache_write);
        self.reasoning = add_cost(self.reasoning, other.reasoning);
    }

    fn is_valid(&self) -> bool {
        [
            self.input,
            self.output,
            self.cache_read,
            self.cache_write,
            self.reasoning,
        ]
        .into_iter()
        .all(|cost| cost.is_finite() && cost >= 0.0)
    }
}

fn add_cost(left: f64, right: f64) -> f64 {
    let sum = left + right;
    if sum.is_finite() {
        sum
    } else {
        f64::MAX
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CostSource {
    #[default]
    Unknown,
    ProviderReported,
    Estimated,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceTier {
    #[default]
    Unknown,
    Standard,
    Fast,
    Ultrafast,
}

/// How a request was charged. Fast and Ultrafast cost a different multiple of
/// the Standard rate for ChatGPT included usage, purchased ChatGPT credits, and
/// API keys, so pricing needs to know which one paid for each request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BillingBasis {
    /// Signed in with ChatGPT, drawing on the plan's included usage.
    ChatGptIncluded,
    /// Signed in with ChatGPT after included usage ran out, drawing on
    /// purchased credits or Enterprise pay-as-you-go usage.
    ChatGptCredits,
    /// Signed in with an API key, charged at API token prices.
    #[default]
    Api,
}

impl BillingBasis {
    pub const fn is_chatgpt(self) -> bool {
        matches!(self, Self::ChatGptIncluded | Self::ChatGptCredits)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedMessage {
    pub client: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub provider_id: String,
    pub session_id: String,
    #[serde(default)]
    pub physical_session_id: Option<String>,
    #[serde(default)]
    pub is_subagent: bool,
    pub workspace_key: Option<String>,
    pub workspace_label: Option<String>,
    #[serde(default)]
    pub session_path: Option<String>,
    pub timestamp: i64,
    pub date: String,
    pub tokens: TokenBreakdown,
    #[serde(default, skip_serializing)]
    pub cache_write_breakdown: Option<CacheWriteBreakdown>,
    pub cost: f64,
    #[serde(default)]
    pub token_costs: Option<TokenCostBreakdown>,
    #[serde(default)]
    pub cost_source: CostSource,
    #[serde(default)]
    pub service_tier: ServiceTier,
    /// Read from the session log when it says; otherwise pricing falls back
    /// to the current sign-in method.
    #[serde(skip)]
    pub billing: Option<BillingBasis>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub model_duration_ms: Option<i64>,
    #[serde(default)]
    pub time_to_first_token_ms: Option<i64>,
    #[serde(default, skip_serializing)]
    pub source_turn_id: Option<String>,
    #[serde(default = "default_message_count")]
    pub message_count: i32,
    pub agent: Option<String>,
    pub dedup_key: Option<String>,
    #[serde(default)]
    pub content_preview: Option<String>,
    #[serde(default)]
    pub output_preview: Option<String>,
    #[serde(default)]
    pub is_turn_start: bool,
    /// Prompt tokens the provider saw on this request, before the reply. Codex
    /// reports it directly; the other adapters sum their disjoint input
    /// buckets. This is the numerator of context occupancy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<i64>,
    /// The model's context window at the time of this request, when the local
    /// log records one. Only Codex and Grok do; elsewhere it is resolved from
    /// the pricing catalog. Read per event, never cached per session, because
    /// Codex switches windows mid-session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    /// Estimated system-prompt tokens, recorded only where the adapter can read
    /// the system prompt text locally (Codex). Absent elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_tokens: Option<i64>,
    /// A session-scoped occupancy reading the agent published itself, when its
    /// per-request usage cannot be read as a prompt size. Grok Build is the
    /// case: its `inputTokens` totals every model call in a turn, so only the
    /// context meter it writes to `signals.json` describes the live context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_context: Option<crate::ContextOccupancy>,
}

impl UnifiedMessage {
    /// The request's prompt size: the explicit provider figure when the adapter
    /// recorded one, otherwise every disjoint input bucket summed.
    pub fn resolved_prompt_tokens(&self) -> i64 {
        self.prompt_tokens.unwrap_or_else(|| {
            self.tokens
                .input
                .max(0)
                .saturating_add(self.tokens.cache_read.max(0))
                .saturating_add(self.tokens.cache_write.max(0))
        })
    }
}

const fn default_message_count() -> i32 {
    1
}

impl UnifiedMessage {
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_agent(
        client: impl Into<String>,
        model_id: impl Into<String>,
        provider_id: impl Into<String>,
        session_id: impl Into<String>,
        timestamp: i64,
        tokens: TokenBreakdown,
        cost: f64,
        agent: Option<String>,
    ) -> Self {
        Self {
            client: client.into(),
            model_id: model_id.into(),
            reasoning_effort: None,
            provider_id: provider_id.into(),
            session_id: session_id.into(),
            physical_session_id: None,
            is_subagent: false,
            workspace_key: None,
            workspace_label: None,
            session_path: None,
            timestamp,
            date: timestamp_to_date(timestamp),
            tokens,
            cache_write_breakdown: None,
            cost,
            token_costs: None,
            cost_source: CostSource::Unknown,
            service_tier: ServiceTier::Unknown,
            billing: None,
            duration_ms: None,
            model_duration_ms: None,
            time_to_first_token_ms: None,
            source_turn_id: None,
            message_count: 1,
            agent,
            dedup_key: None,
            content_preview: None,
            output_preview: None,
            is_turn_start: false,
            prompt_tokens: None,
            context_window: None,
            system_tokens: None,
            session_context: None,
        }
    }

    pub fn set_workspace(
        &mut self,
        workspace_key: Option<String>,
        workspace_label: Option<String>,
    ) {
        self.workspace_key = workspace_key;
        self.workspace_label = workspace_label;
    }

    pub fn refresh_derived_fields(&mut self) {
        self.date = timestamp_to_date(self.timestamp);
    }

    pub fn set_content_preview(&mut self, preview: Option<String>) {
        self.content_preview = preview;
    }

    pub fn set_output_preview(&mut self, preview: Option<String>) {
        self.output_preview = preview;
    }
}

pub fn content_preview_from_str(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut previous_was_space = false;
    let mut truncated = false;

    for ch in text.chars() {
        if ch.is_control() && ch != '\n' && ch != '\t' && ch != '\r' {
            continue;
        }

        if ch.is_whitespace() {
            if !previous_was_space && !out.is_empty() {
                out.push(' ');
                previous_was_space = true;
            }
            continue;
        }

        if out.chars().count() >= CONTENT_PREVIEW_MAX_CHARS {
            truncated = true;
            break;
        }

        out.push(ch);
        previous_was_space = false;
    }

    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }

    if truncated {
        Some(format!("{trimmed}..."))
    } else {
        Some(trimmed.to_string())
    }
}

pub fn content_preview_from_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => content_preview_from_str(text),
        serde_json::Value::Array(items) => items.iter().find_map(content_preview_from_value),
        serde_json::Value::Object(map) => {
            for key in ["text", "content", "message", "input"] {
                if let Some(preview) = map.get(key).and_then(content_preview_from_value) {
                    return Some(preview);
                }
            }
            None
        }
        _ => None,
    }
}

pub fn normalize_workspace_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let preserve_unc_prefix = trimmed.starts_with("\\\\") || trimmed.starts_with("//");
    let mut normalized = trimmed.replace('\\', "/");

    if preserve_unc_prefix {
        let body = normalized.trim_start_matches('/');
        let mut collapsed = body.to_string();
        while collapsed.contains("//") {
            collapsed = collapsed.replace("//", "/");
        }
        normalized = format!("//{collapsed}");
    } else {
        while normalized.contains("//") {
            normalized = normalized.replace("//", "/");
        }
    }

    let minimum_len = if preserve_unc_prefix { 2 } else { 1 };
    if normalized.len() > minimum_len {
        normalized = normalized.trim_end_matches('/').to_string();
    }

    (!normalized.is_empty()).then_some(normalized)
}

pub fn workspace_label_from_key(key: &str) -> Option<String> {
    key.rsplit('/')
        .find(|segment| !segment.is_empty())
        .map(str::to_string)
}

pub fn normalize_reasoning_effort(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    matches!(value.as_str(), "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra" | "auto")
        .then_some(value)
}

pub fn reasoning_effort_from_model(model_id: &str) -> Option<String> {
    let trimmed = model_id.trim();
    if let Some((model, effort)) = trimmed.strip_suffix(')').and_then(|value| value.rsplit_once('('))
    {
        if !model.is_empty() {
            if let Some(normalized) = normalize_reasoning_effort(effort) {
                return Some(normalized);
            }
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    for suffix in [
        "-minimal", "-medium", "-xhigh", "-high", "-ultra", "-max", "-auto", "-none", "-low",
    ] {
        if let Some(base) = lower.strip_suffix(suffix) {
            if !base.is_empty() {
                return normalize_reasoning_effort(suffix.trim_start_matches('-'));
            }
        }
    }
    None
}

pub fn normalize_model_for_grouping(model_id: &str) -> String {
    let mut name = model_id.trim().to_ascii_lowercase();
    for prefix in ["openai/", "openai_codex/"] {
        if let Some(model) = name.strip_prefix(prefix) {
            name = model.to_string();
            break;
        }
    }
    if let Some(base) = strip_reasoning_tier(&name) {
        name = base.to_string();
    }

    for suffix in [
        "-minimal", "-medium", "-xhigh", "-high", "-ultra", "-max", "-auto", "-none", "-low",
        "-fast",
    ] {
        if name.ends_with(suffix) {
            name.truncate(name.len() - suffix.len());
            break;
        }
    }

    match name.as_str() {
        "gemini-4-argon-d" => name = "gemini-4-argon".to_string(),
        "gemini-3.8-flash-n" => name = "gemini-3.8-flash".to_string(),
        _ => {}
    }

    if let Some(base) = strip_date_snapshot(&name) {
        name = base.to_string();
    }
    name
}

fn strip_reasoning_tier(model_id: &str) -> Option<&str> {
    let without_closing_paren = model_id.strip_suffix(')')?;
    let (base_model, tier) = without_closing_paren.rsplit_once('(')?;
    if base_model.is_empty() || base_model.trim() != base_model {
        return None;
    }
    matches!(
        tier,
        "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra" | "auto" | "none" | "fast"
    )
    .then_some(base_model)
}

pub(crate) fn strip_date_snapshot(model_id: &str) -> Option<&str> {
    if let Some((base, compact_date)) = model_id.rsplit_once('-') {
        if compact_date.len() == 8 && compact_date.bytes().all(|byte| byte.is_ascii_digit()) {
            return Some(base);
        }
    }

    if let Some(date_start) = model_id.len().checked_sub(10) {
        let date = model_id.get(date_start..)?;
        let base = model_id.get(..date_start)?.strip_suffix('-')?;
        let bytes = date.as_bytes();
        if date.is_ascii()
            && bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes
                .iter()
                .enumerate()
                .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
        {
            return Some(base);
        }
    }
    None
}

pub(crate) fn format_naive_date_buf(date: NaiveDate) -> [u8; 10] {
    let year = date.year().clamp(0, 9999) as u32;
    let month = date.month();
    let day = date.day();
    [
        b'0' + ((year / 1000) % 10) as u8,
        b'0' + ((year / 100) % 10) as u8,
        b'0' + ((year / 10) % 10) as u8,
        b'0' + (year % 10) as u8,
        b'-',
        b'0' + (month / 10) as u8,
        b'0' + (month % 10) as u8,
        b'-',
        b'0' + (day / 10) as u8,
        b'0' + (day % 10) as u8,
    ]
}

pub(crate) fn format_naive_date(date: NaiveDate) -> String {
    let buf = format_naive_date_buf(date);
    String::from_utf8(buf.to_vec()).expect("ASCII YYYY-MM-DD")
}

pub(crate) fn local_date_in_range(
    timestamp_ms: i64,
    since: Option<&str>,
    until: Option<&str>,
) -> bool {
    if since.is_none() && until.is_none() {
        return true;
    }
    let Some(date) = StatisticsTimeZone::Local.date_at_ms(timestamp_ms) else {
        return since.is_none_or(|s| "" >= s) && until.is_none_or(|u| "" <= u);
    };
    let buf = format_naive_date_buf(date);
    let date_str = std::str::from_utf8(&buf).expect("ASCII YYYY-MM-DD");
    since.is_none_or(|s| date_str >= s) && until.is_none_or(|u| date_str <= u)
}

/// Fast `YYYY-MM-DD` parser avoiding `chrono::NaiveDate::parse_from_str` format
/// string interpretation on hot aggregation loops.
pub(crate) fn parse_ymd_fast(s: &str) -> Option<NaiveDate> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
    }
    let digit = |c: u8| -> Option<u32> {
        c.is_ascii_digit().then(|| u32::from(c - b'0'))
    };
    let year = (digit(b[0])? * 1000 + digit(b[1])? * 100 + digit(b[2])? * 10 + digit(b[3])?) as i32;
    let month = digit(b[5])? * 10 + digit(b[6])?;
    let day = digit(b[8])? * 10 + digit(b[9])?;
    NaiveDate::from_ymd_opt(year, month, day)
}

/// Thread-local 64-slot direct-mapped cache of local UTC offsets keyed by
/// 30-minute UTC buckets. On Windows, calling `chrono::Local` per message
/// invokes Win32 timezone APIs tens of thousands of times; verifying both ends
/// of a 30-minute bucket guarantees exact DST handling while cutting calls by
/// ~1000x.
fn fast_local_date_at_ms(timestamp_ms: i64) -> Option<NaiveDate> {
    const BUCKET_SECS: i64 = 1_800;
    const EMPTY_KEY: i64 = i64::MIN;
    const DST_TRANSITION: i32 = i32::MIN;

    thread_local! {
        static OFFSET_CACHE: Cell<[(i64, i32); 64]> = const { Cell::new([(EMPTY_KEY, 0); 64]) };
    }

    let secs = timestamp_ms.div_euclid(1_000);
    let bucket = secs.div_euclid(BUCKET_SECS);
    let slot = (bucket as usize) & 63;

    let cached_offset = OFFSET_CACHE.with(|cell| {
        let mut table = cell.get();
        if table[slot].0 == bucket {
            return table[slot].1;
        }
        let start_secs = bucket.saturating_mul(BUCKET_SECS);
        let end_secs = start_secs.saturating_add(BUCKET_SECS - 1);
        let offset = match (
            chrono::DateTime::<Utc>::from_timestamp(start_secs, 0),
            chrono::DateTime::<Utc>::from_timestamp(end_secs, 0),
        ) {
            (Some(s), Some(e)) => {
                let os = s.with_timezone(&Local).offset().fix().local_minus_utc();
                let oe = e.with_timezone(&Local).offset().fix().local_minus_utc();
                if os == oe {
                    os
                } else {
                    DST_TRANSITION
                }
            }
            _ => DST_TRANSITION,
        };
        table[slot] = (bucket, offset);
        cell.set(table);
        offset
    });

    if cached_offset == DST_TRANSITION {
        return chrono::DateTime::<Utc>::from_timestamp_millis(timestamp_ms)
            .map(|dt| dt.with_timezone(&Local).date_naive());
    }
    let local_secs = secs.checked_add(i64::from(cached_offset))?;
    chrono::DateTime::<Utc>::from_timestamp(local_secs, 0).map(|dt| dt.date_naive())
}

fn timestamp_to_date(timestamp_ms: i64) -> String {
    StatisticsTimeZone::Local
        .date_at_ms(timestamp_ms)
        .map(format_naive_date)
        .unwrap_or_default()
}
