use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::usage::{
    normalize_model_for_grouping, CostSource, ServiceTier, TokenCostBreakdown, UnifiedMessage,
};

pub mod antigravity;
pub(crate) mod cache;
pub mod codex;
pub mod claude;
pub mod grok;
pub mod memory;
pub mod pricing;
pub mod openrouter;
pub mod opencode;
pub mod pi;
pub mod snapshot;
pub mod usage;
pub mod desktop_tasks;
pub mod workbench;
pub mod with;
pub mod workbuddy;

pub use snapshot::{PlatformRoots, SnapshotEngine, SnapshotRequest};
pub use usage::StatisticsTimeZone;
use codex::{human_message_text, message_content_text};

pub const SCHEMA_VERSION: u32 = 12;

/// Approximate characters per token for the local prompt-composition estimate.
/// Codex logs the text of its system prompt, so its share of the prompt can be
/// approximated; no adapter logs tool schemas, so those are never invented.
const CHARS_PER_TOKEN: i64 = 4;

/// How full one model request's prompt was, against the model's context window.
///
/// This mirrors the harness "context meter": `prompt_tokens` is what the last
/// request actually sent, `context_window` is the model's capacity, and the
/// optional split names how much of the prompt was the system prompt. Every
/// figure is a local observation — nothing here triggers a model call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextOccupancy {
    /// Prompt tokens the provider saw on the measured request.
    pub prompt_tokens: i64,
    /// Model capacity, absent when neither the log nor the catalog knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    /// `prompt_tokens / context_window`, already clamped to 0–100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    /// Estimated system-prompt share, present only when the local log recorded
    /// the system prompt text. Codex does; the other adapters do not, and an
    /// absent field means "not observed", never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_tokens: Option<i64>,
    /// The remainder of the prompt: conversation, tool results, and anything
    /// else the adapter did not attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_tokens: Option<i64>,
}

impl ContextOccupancy {
    /// Builds an occupancy reading, deriving `percent` and the message share.
    ///
    /// The system estimate is clamped to the measured prompt so a long system
    /// prompt can never push the composition past the provider-reported total.
    fn new(prompt_tokens: i64, context_window: Option<i64>, system_tokens: Option<i64>) -> Self {
        let prompt_tokens = prompt_tokens.max(0);
        let context_window = context_window.filter(|window| *window > 0);
        let percent = context_window.map(|window| {
            (prompt_tokens as f64 / window as f64 * 100.0).clamp(0.0, 100.0)
        });
        let system_tokens = system_tokens
            .map(|tokens| tokens.max(0).min(prompt_tokens))
            .filter(|_| prompt_tokens > 0);
        Self {
            prompt_tokens,
            context_window,
            percent,
            system_tokens,
            message_tokens: system_tokens.map(|system| prompt_tokens.saturating_sub(system)),
        }
    }
}

/// Estimates a token count from raw prompt text.
pub(crate) fn estimate_tokens(text: &str) -> i64 {
    let characters = text.chars().count() as i64;
    characters.saturating_add(CHARS_PER_TOKEN - 1) / CHARS_PER_TOKEN
}

pub type SessionTitleMap = HashMap<(String, String), String>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestDetail {
    pub prompt: Option<String>,
    pub output: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenBreakdown {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
}

impl TokenBreakdown {
    fn from_unified(tokens: &crate::usage::TokenBreakdown) -> Self {
        Self {
            input: tokens.input.max(0),
            output: tokens.output.max(0),
            cache_read: tokens.cache_read.max(0),
            cache_write: tokens.cache_write.max(0),
            reasoning: tokens.reasoning.max(0),
        }
    }

    fn total(&self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.reasoning)
    }

    fn add_assign(&mut self, other: &Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ActivityCostSource {
    #[default]
    Unknown,
    ProviderReported,
    Estimated,
}

impl From<CostSource> for ActivityCostSource {
    fn from(source: CostSource) -> Self {
        match source {
            CostSource::Unknown => Self::Unknown,
            CostSource::ProviderReported => Self::ProviderReported,
            CostSource::Estimated => Self::Estimated,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ActivityServiceTier {
    #[default]
    Unknown,
    Standard,
    Fast,
    Ultrafast,
    Mixed,
}

impl From<ServiceTier> for ActivityServiceTier {
    fn from(tier: ServiceTier) -> Self {
        match tier {
            ServiceTier::Unknown => Self::Unknown,
            ServiceTier::Standard => Self::Standard,
            ServiceTier::Fast => Self::Fast,
            ServiceTier::Ultrafast => Self::Ultrafast,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationMetrics {
    pub generated_tokens: i64,
    pub duration_ms: i64,
}

impl GenerationMetrics {
    fn measured(self) -> Option<Self> {
        (self.generated_tokens > 0 && self.duration_ms > 0).then_some(self)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestSummary {
    pub id: String,
    pub platform: String,
    pub session_id: String,
    pub physical_session_id: String,
    pub is_subagent: bool,
    pub agent: Option<String>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub provider: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_metrics: Option<GenerationMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_to_first_token_ms: Option<i64>,
    pub tokens: TokenBreakdown,
    pub cost_usd: f64,
    pub cost_source: ActivityCostSource,
    #[serde(default)]
    pub service_tier: ActivityServiceTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_path: Option<String>,
    pub prompt_preview: Option<String>,
    pub output_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// Prompt size against the model's context window for this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextOccupancy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contributions: Vec<RequestSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub id: String,
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    pub workspace_label: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub tokens: TokenBreakdown,
    pub cost_usd: f64,
    pub models: Vec<String>,
    pub requests: Vec<RequestSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// Occupancy of this session's most recent main-thread request: how full the
    /// context was when the session last ran. Subagent requests are excluded, so
    /// the reading always describes the session's own conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextOccupancy>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityTotals {
    pub tokens: TokenBreakdown,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_costs: Option<TokenCostBreakdown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub average_generation_tokens_per_second: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_metrics: Option<GenerationMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub average_time_to_first_token_ms: Option<f64>,
    #[serde(default)]
    pub first_token_sample_count: usize,
    pub request_count: usize,
    pub session_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityRangeSummary {
    pub started_at_ms: i64,
    pub totals: ActivityTotals,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyModelSummary {
    pub platform: String,
    pub model: String,
    pub provider: String,
    pub tokens: TokenBreakdown,
    pub cost_usd: f64,
    pub request_count: usize,
    pub session_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailySummary {
    pub date: String,
    pub tokens: TokenBreakdown,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub average_generation_tokens_per_second: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_metrics: Option<GenerationMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub average_time_to_first_token_ms: Option<f64>,
    #[serde(default)]
    pub first_token_sample_count: usize,
    pub request_count: usize,
    pub session_count: usize,
    #[serde(default)]
    pub models: Vec<DailyModelSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivitySnapshot {
    pub schema_version: u32,
    pub generated_at_ms: i64,
    pub timezone: String,
    pub today: ActivityTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_totals: Option<ActivityTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_since_reset: Option<ActivityRangeSummary>,
    pub sessions: Vec<SessionSummary>,
    pub days: Vec<DailySummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<ActivitySourceSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_usage: Option<memory::MemoryUsageSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_catalog: Option<openrouter::CatalogStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountActivitySnapshot {
    pub account_id: String,
    pub account_label: String,
    pub today: ActivityTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_totals: Option<ActivityTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_since_reset: Option<ActivityRangeSummary>,
    pub days: Vec<DailySummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivitySourceSnapshot {
    pub platform: String,
    pub today: ActivityTotals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_totals: Option<ActivityTotals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_since_reset: Option<ActivityRangeSummary>,
    pub days: Vec<DailySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<AccountActivitySnapshot>,
}

const LEDGER_VERSION: u32 = 1;
pub(crate) const LEDGER_RETENTION_MS: i64 = 45 * 24 * 60 * 60 * 1_000;
pub(crate) const LEDGER_TOUCH_INTERVAL_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const MAX_ACCOUNT_STATE_BYTES: u64 = 16 * 1024 * 1024;

fn default_ledger_version() -> u32 {
    LEDGER_VERSION
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityProfileWindow {
    #[serde(default)]
    pub window_minutes: Option<i64>,
    #[serde(default)]
    pub resets_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityProfileQuota {
    #[serde(default)]
    pub weekly: Option<AntigravityProfileWindow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityProfileEntry {
    pub account_id: String,
    pub account_label: String,
    #[serde(default)]
    pub is_active: bool,
    #[serde(default)]
    pub last_seen_at_ms: i64,
    #[serde(default)]
    pub quota: Option<AntigravityProfileQuota>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityProfiles {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub active_account_id: Option<String>,
    #[serde(default)]
    pub accounts: Vec<AntigravityProfileEntry>,
}

impl AntigravityProfiles {
    pub fn resolved_active_account_id(&self) -> Option<String> {
        self.active_account_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| {
                self.accounts
                    .iter()
                    .find(|entry| entry.is_active)
                    .map(|entry| entry.account_id.trim())
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
            })
    }

    pub fn weekly_reset_start_ms(entry: &AntigravityProfileEntry, now_ms: i64) -> Option<i64> {
        let weekly = entry.quota.as_ref()?.weekly.as_ref()?;
        let (end_ms, minutes) = weekly.resets_at_ms.zip(weekly.window_minutes)?;
        if minutes != 10_080 {
            return None;
        }
        let start_ms = end_ms.saturating_sub(minutes * 60_000);
        (start_ms > 0 && start_ms <= now_ms && now_ms - start_ms <= 8 * 86_400_000)
            .then_some(start_ms)
    }

    pub fn earliest_weekly_reset_ms(&self, now_ms: i64) -> Option<i64> {
        self.accounts
            .iter()
            .filter_map(|entry| Self::weekly_reset_start_ms(entry, now_ms))
            .min()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntigravityMessageLedger {
    #[serde(default = "default_ledger_version")]
    pub version: u32,
    #[serde(default)]
    pub messages: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub last_seen_ms: BTreeMap<String, i64>,
}

impl Default for AntigravityMessageLedger {
    fn default() -> Self {
        Self {
            version: LEDGER_VERSION,
            messages: BTreeMap::new(),
            last_seen_ms: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityAccountSpec {
    pub account_id: String,
    pub account_label: String,
    pub weekly_reset_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct AntigravityAccountContext {
    pub active_account_id: Option<String>,
    pub accounts: Vec<AntigravityAccountSpec>,
    pub labels_by_id: HashMap<String, String>,
    pub message_accounts: HashMap<String, String>,
}

impl AntigravityAccountContext {
    pub fn account_for_message(&self, message: &UnifiedMessage) -> Option<(String, String)> {
        if message.client != "antigravity" {
            return None;
        }
        let key = antigravity_message_key(message);
        let account_id = self.message_accounts.get(&key)?.clone();
        let label = self
            .labels_by_id
            .get(&account_id)
            .cloned()
            .unwrap_or_else(|| account_id.clone());
        Some((account_id, label))
    }
}

pub fn antigravity_message_key(message: &UnifiedMessage) -> String {
    message
        .dedup_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("antigravity:{}:{}", message.session_id, message.timestamp))
}

pub fn load_antigravity_profiles(path: &Path) -> AntigravityProfiles {
    std::fs::metadata(path)
        .ok()
        .filter(|meta| meta.is_file() && meta.len() <= MAX_ACCOUNT_STATE_BYTES)
        .and_then(|_| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<AntigravityProfiles>(&bytes).ok())
        .unwrap_or_default()
}

pub fn load_antigravity_ledger(path: &Path) -> AntigravityMessageLedger {
    std::fs::metadata(path)
        .ok()
        .filter(|meta| meta.is_file() && meta.len() <= MAX_ACCOUNT_STATE_BYTES)
        .and_then(|_| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<AntigravityMessageLedger>(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_antigravity_ledger(
    path: &Path,
    ledger: &AntigravityMessageLedger,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create ledger directory: {err}"))?;
    }
    let payload = serde_json::to_vec(ledger)
        .map_err(|err| format!("could not encode antigravity ledger: {err}"))?;
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&temp, payload)
        .map_err(|err| format!("could not write temporary antigravity ledger: {err}"))?;
    if let Err(err) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not persist antigravity ledger: {err}"));
    }
    Ok(())
}

pub fn attribute_antigravity_messages(
    messages: &[UnifiedMessage],
    profiles: &AntigravityProfiles,
    ledger: &mut AntigravityMessageLedger,
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
) -> (AntigravityAccountContext, bool) {
    let active_id = profiles.resolved_active_account_id();
    let mut dirty = false;
    if ledger.version != LEDGER_VERSION {
        ledger.version = LEDGER_VERSION;
        dirty = true;
    }

    let mut seen_keys = HashSet::new();
    let mut message_accounts = HashMap::new();
    for message in messages {
        if message.client != "antigravity" {
            continue;
        }
        let key = antigravity_message_key(message);
        seen_keys.insert(key.clone());
        if let Some(existing_id) = ledger
            .messages
            .get(&key)
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .map(str::to_string)
        {
            let needs_touch = ledger
                .last_seen_ms
                .get(&key)
                .is_none_or(|&prev| now_ms > prev && now_ms - prev >= LEDGER_TOUCH_INTERVAL_MS);
            if needs_touch && now_ms > 0 {
                ledger.last_seen_ms.insert(key.clone(), now_ms);
                dirty = true;
            }
            message_accounts.insert(key, existing_id);
        } else if let Some(ref acct_id) = active_id {
            ledger.messages.insert(key.clone(), acct_id.clone());
            if now_ms > 0 {
                ledger.last_seen_ms.insert(key.clone(), now_ms);
            }
            dirty = true;
            message_accounts.insert(key, acct_id.clone());
        }
    }

    if now_ms > 0 {
        let mut expired_keys = Vec::new();
        let mut missing_seen_keys = Vec::new();
        for key in ledger.messages.keys() {
            if seen_keys.contains(key) {
                continue;
            }
            match ledger.last_seen_ms.get(key).copied() {
                Some(seen_ms) if now_ms > seen_ms && now_ms - seen_ms > LEDGER_RETENTION_MS => {
                    expired_keys.push(key.clone());
                }
                None => {
                    missing_seen_keys.push(key.clone());
                }
                _ => {}
            }
        }
        for key in expired_keys {
            ledger.messages.remove(&key);
            ledger.last_seen_ms.remove(&key);
            dirty = true;
        }
        for key in missing_seen_keys {
            ledger.last_seen_ms.insert(key, now_ms);
            dirty = true;
        }
        let before_seen_len = ledger.last_seen_ms.len();
        ledger
            .last_seen_ms
            .retain(|key, _| ledger.messages.contains_key(key));
        if ledger.last_seen_ms.len() != before_seen_len {
            dirty = true;
        }
    }

    (
        build_antigravity_account_context(
            active_id,
            profiles,
            fallback_active_weekly_reset_ms,
            now_ms,
            message_accounts,
        ),
        dirty,
    )
}

/// Zero-HashMap indexed account mapping aligned 1:1 with the `messages` slice.
pub(crate) struct CompactAntigravityAccounts {
    pub active_account_id: Option<String>,
    pub accounts: Vec<AntigravityAccountSpec>,
    pub account_ids: Vec<String>,
    pub account_labels: Vec<String>,
    pub msg_account_idx: Vec<Option<u32>>,
    pub msg_last_seen_ms: Vec<Option<i64>>,
    pub next_ledger_expiry_check_ms: Option<i64>,
}

impl CompactAntigravityAccounts {
    fn account_for_index(&self, idx: usize) -> Option<(String, String)> {
        let acct_idx = (*self.msg_account_idx.get(idx)?)? as usize;
        let id = self.account_ids.get(acct_idx)?.clone();
        let label = self
            .account_labels
            .get(acct_idx)
            .cloned()
            .unwrap_or_else(|| id.clone());
        Some((id, label))
    }

    fn account_id_for_index(&self, idx: usize) -> Option<&str> {
        let acct_idx = (*self.msg_account_idx.get(idx)?)? as usize;
        self.account_ids.get(acct_idx).map(String::as_str)
    }

    fn last_seen_for_index(&self, idx: usize) -> Option<i64> {
        self.msg_last_seen_ms.get(idx).copied().flatten()
    }
}

pub(crate) fn compute_antigravity_account_specs(
    profiles: &AntigravityProfiles,
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
) -> (Option<String>, Vec<AntigravityAccountSpec>) {
    let active_id = profiles.resolved_active_account_id();
    let (accounts, _) = build_account_specs_and_labels(
        active_id.as_deref(),
        profiles,
        fallback_active_weekly_reset_ms,
        now_ms,
        &[],
    );
    (active_id, accounts)
}

fn antigravity_message_key_cow(message: &UnifiedMessage) -> Cow<'_, str> {
    if let Some(key) = message
        .dedup_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        Cow::Borrowed(key)
    } else {
        Cow::Owned(format!(
            "antigravity:{}:{}",
            message.session_id, message.timestamp
        ))
    }
}

/// Linear O(N + M) sorted two-pointer merge over the compact ledger cache
/// producing a 1:1 `Vec<Option<u32>>` index map (zero per-message `HashMap`
/// allocations or `String` clones).
pub(crate) fn attribute_antigravity_messages_indexed(
    messages: &[UnifiedMessage],
    profiles: &AntigravityProfiles,
    ledger: &mut cache::CompactLedger,
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
) -> (CompactAntigravityAccounts, bool) {
    let active_id = profiles.resolved_active_account_id();
    let mut dirty = false;
    if ledger.version != LEDGER_VERSION {
        ledger.version = LEDGER_VERSION;
        dirty = true;
    }

    let mut keyed: Vec<(Cow<'_, str>, usize)> = Vec::new();
    for (idx, message) in messages.iter().enumerate() {
        if message.client == "antigravity" {
            keyed.push((antigravity_message_key_cow(message), idx));
        }
    }
    keyed.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));

    let mut msg_account_idx: Vec<Option<u32>> = vec![None; messages.len()];
    let mut msg_last_seen_ms: Vec<Option<i64>> = vec![None; messages.len()];
    let mut used_account_ids: Vec<bool> = vec![false; ledger.account_ids.len()];
    let mut expired_indices: Vec<usize> = Vec::new();
    let mut added_entries: Vec<cache::CompactLedgerEntry> = Vec::new();
    let mut min_unseen_seen_ms: Option<i64> = None;

    let mut i = 0usize;
    let mut j = 0usize;
    while i < ledger.entries.len() || j < keyed.len() {
        let ord = if i >= ledger.entries.len() {
            std::cmp::Ordering::Greater
        } else if j >= keyed.len() {
            std::cmp::Ordering::Less
        } else {
            ledger.entries[i].key.as_str().cmp(keyed[j].0.as_ref())
        };

        match ord {
            std::cmp::Ordering::Less => {
                if now_ms > 0 {
                    match ledger.entries[i].last_seen_ms {
                        Some(seen_ms)
                            if now_ms > seen_ms && now_ms - seen_ms > LEDGER_RETENTION_MS =>
                        {
                            expired_indices.push(i);
                            dirty = true;
                        }
                        Some(seen_ms) => {
                            min_unseen_seen_ms = Some(
                                min_unseen_seen_ms.map_or(seen_ms, |prev| prev.min(seen_ms)),
                            );
                        }
                        None => {
                            ledger.entries[i].last_seen_ms = Some(now_ms);
                            dirty = true;
                            min_unseen_seen_ms =
                                Some(min_unseen_seen_ms.map_or(now_ms, |prev| prev.min(now_ms)));
                        }
                    }
                }
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                // Consume all messages sharing this new key.
                let group_start = j;
                while j + 1 < keyed.len() && keyed[j + 1].0.as_ref() == keyed[group_start].0.as_ref()
                {
                    j += 1;
                }
                let group_end = j + 1;
                if let Some(ref acct_id) = active_id {
                    let acct_idx = ledger.intern_account(acct_id);
                    if (acct_idx as usize) >= used_account_ids.len() {
                        used_account_ids.resize(acct_idx as usize + 1, false);
                    }
                    used_account_ids[acct_idx as usize] = true;
                    let seen_val = (now_ms > 0).then_some(now_ms);
                    added_entries.push(cache::CompactLedgerEntry {
                        key: keyed[group_start].0.as_ref().to_string(),
                        account_idx: acct_idx,
                        last_seen_ms: seen_val,
                    });
                    dirty = true;
                    for &(_, orig_idx) in &keyed[group_start..group_end] {
                        msg_account_idx[orig_idx] = Some(acct_idx);
                        msg_last_seen_ms[orig_idx] = seen_val;
                    }
                }
                j = group_end;
            }
            std::cmp::Ordering::Equal => {
                let group_start = j;
                while j + 1 < keyed.len() && keyed[j + 1].0.as_ref() == keyed[group_start].0.as_ref()
                {
                    j += 1;
                }
                let group_end = j + 1;
                let existing_valid = ledger
                    .account_ids
                    .get(ledger.entries[i].account_idx as usize)
                    .is_some_and(|id| !id.trim().is_empty());
                if existing_valid {
                    let needs_touch = ledger.entries[i].last_seen_ms.is_none_or(|prev| {
                        now_ms > prev && now_ms - prev >= LEDGER_TOUCH_INTERVAL_MS
                    });
                    if needs_touch && now_ms > 0 {
                        ledger.entries[i].last_seen_ms = Some(now_ms);
                        dirty = true;
                    }
                    let acct_idx = ledger.entries[i].account_idx;
                    let seen_val = ledger.entries[i].last_seen_ms;
                    if (acct_idx as usize) >= used_account_ids.len() {
                        used_account_ids.resize(acct_idx as usize + 1, false);
                    }
                    used_account_ids[acct_idx as usize] = true;
                    for &(_, orig_idx) in &keyed[group_start..group_end] {
                        msg_account_idx[orig_idx] = Some(acct_idx);
                        msg_last_seen_ms[orig_idx] = seen_val;
                    }
                } else if let Some(ref acct_id) = active_id {
                    let acct_idx = ledger.intern_account(acct_id);
                    if (acct_idx as usize) >= used_account_ids.len() {
                        used_account_ids.resize(acct_idx as usize + 1, false);
                    }
                    used_account_ids[acct_idx as usize] = true;
                    ledger.entries[i].account_idx = acct_idx;
                    if now_ms > 0 {
                        ledger.entries[i].last_seen_ms = Some(now_ms);
                    }
                    let seen_val = ledger.entries[i].last_seen_ms;
                    dirty = true;
                    for &(_, orig_idx) in &keyed[group_start..group_end] {
                        msg_account_idx[orig_idx] = Some(acct_idx);
                        msg_last_seen_ms[orig_idx] = seen_val;
                    }
                }
                i += 1;
                j = group_end;
            }
        }
    }

    if now_ms > 0 && ledger.orphan_last_seen_count > 0 {
        ledger.orphan_last_seen_count = 0;
        dirty = true;
    }

    if !expired_indices.is_empty() || !added_entries.is_empty() {
        let old_entries = std::mem::take(&mut ledger.entries);
        let mut merged = Vec::with_capacity(
            old_entries
                .len()
                .saturating_sub(expired_indices.len())
                .saturating_add(added_entries.len()),
        );
        let mut exp_pos = 0usize;
        let mut add_iter = added_entries.into_iter().peekable();
        for (idx, entry) in old_entries.into_iter().enumerate() {
            if exp_pos < expired_indices.len() && expired_indices[exp_pos] == idx {
                exp_pos += 1;
                continue;
            }
            while let Some(next_add) = add_iter.peek() {
                if next_add.key < entry.key {
                    merged.push(add_iter.next().unwrap());
                } else {
                    break;
                }
            }
            merged.push(entry);
        }
        merged.extend(add_iter);
        ledger.entries = merged;
    }

    let extra_used: Vec<String> = ledger
        .account_ids
        .iter()
        .enumerate()
        .filter(|&(idx, _)| used_account_ids.get(idx).copied().unwrap_or(false))
        .map(|(_, id)| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    let (accounts, labels_by_id) = build_account_specs_and_labels(
        active_id.as_deref(),
        profiles,
        fallback_active_weekly_reset_ms,
        now_ms,
        &extra_used,
    );
    let account_ids: Vec<String> = ledger
        .account_ids
        .iter()
        .map(|id| id.trim().to_string())
        .collect();
    let account_labels: Vec<String> = account_ids
        .iter()
        .map(|id| labels_by_id.get(id).cloned().unwrap_or_else(|| id.clone()))
        .collect();

    let next_ledger_expiry_check_ms =
        min_unseen_seen_ms.map(|m| m.saturating_add(LEDGER_RETENTION_MS));

    (
        CompactAntigravityAccounts {
            active_account_id: active_id,
            accounts,
            account_ids,
            account_labels,
            msg_account_idx,
            msg_last_seen_ms,
            next_ledger_expiry_check_ms,
        },
        dirty,
    )
}

/// Zero-ledger-load fast path for dynamic Antigravity messages when every key
/// is already present in `hot_ledger` and within `LEDGER_TOUCH_INTERVAL_MS`.
pub(crate) fn attribute_antigravity_messages_hot_fast(
    messages: &[UnifiedMessage],
    profiles: &AntigravityProfiles,
    hot_ledger: &[cache::HotLedgerEntry],
    static_used_account_ids: &[String],
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
    next_ledger_expiry_check_ms: Option<i64>,
) -> Option<CompactAntigravityAccounts> {
    if now_ms > 0 {
        if let Some(expiry_ms) = next_ledger_expiry_check_ms {
            if now_ms > expiry_ms {
                return None;
            }
        }
    }
    let active_id = profiles.resolved_active_account_id();
    let mut account_ids: Vec<String> = Vec::new();
    let mut acct_to_idx: HashMap<String, u32> = HashMap::new();
    let mut msg_account_idx: Vec<Option<u32>> = vec![None; messages.len()];
    let mut msg_last_seen_ms: Vec<Option<i64>> = vec![None; messages.len()];

    for (idx, message) in messages.iter().enumerate() {
        if message.client != "antigravity" {
            continue;
        }
        let key = antigravity_message_key_cow(message);
        let pos = hot_ledger
            .binary_search_by(|entry| entry.key.as_str().cmp(key.as_ref()))
            .ok()?;
        let entry = &hot_ledger[pos];
        let trimmed = entry.account_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        if now_ms > 0 {
            let needs_touch = entry
                .last_seen_ms
                .is_none_or(|prev| now_ms > prev && now_ms - prev >= LEDGER_TOUCH_INTERVAL_MS);
            if needs_touch {
                return None;
            }
        }
        let acct_idx = if let Some(&existing) = acct_to_idx.get(trimmed) {
            existing
        } else {
            let new_idx = account_ids.len() as u32;
            account_ids.push(trimmed.to_string());
            acct_to_idx.insert(trimmed.to_string(), new_idx);
            new_idx
        };
        msg_account_idx[idx] = Some(acct_idx);
        msg_last_seen_ms[idx] = entry.last_seen_ms;
    }

    let mut extra_used: Vec<String> = account_ids.clone();
    for id in static_used_account_ids {
        if !acct_to_idx.contains_key(id.as_str()) {
            extra_used.push(id.clone());
        }
    }
    let (accounts, labels_by_id) = build_account_specs_and_labels(
        active_id.as_deref(),
        profiles,
        fallback_active_weekly_reset_ms,
        now_ms,
        &extra_used,
    );
    let account_labels: Vec<String> = account_ids
        .iter()
        .map(|id| labels_by_id.get(id).cloned().unwrap_or_else(|| id.clone()))
        .collect();

    Some(CompactAntigravityAccounts {
        active_account_id: active_id,
        accounts,
        account_ids,
        account_labels,
        msg_account_idx,
        msg_last_seen_ms,
        next_ledger_expiry_check_ms,
    })
}

/// Incremental attribution over `CompactLedger` for only the dynamic Antigravity
/// messages when historical roots are served from `CompiledAgyCache` and no
/// unseen ledger entry is due for expiry (`now_ms <= next_ledger_expiry_check_ms`).
pub(crate) fn attribute_antigravity_messages_dynamic_on_ledger(
    messages: &[UnifiedMessage],
    profiles: &AntigravityProfiles,
    ledger: &mut cache::CompactLedger,
    static_used_account_ids: &[String],
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
    next_ledger_expiry_check_ms: Option<i64>,
) -> (CompactAntigravityAccounts, bool) {
    let active_id = profiles.resolved_active_account_id();
    let mut dirty = false;
    if ledger.version != LEDGER_VERSION {
        ledger.version = LEDGER_VERSION;
        dirty = true;
    }

    let mut keyed: Vec<(Cow<'_, str>, usize)> = Vec::new();
    for (idx, message) in messages.iter().enumerate() {
        if message.client == "antigravity" {
            keyed.push((antigravity_message_key_cow(message), idx));
        }
    }
    keyed.sort_unstable_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));

    let mut msg_account_idx: Vec<Option<u32>> = vec![None; messages.len()];
    let mut msg_last_seen_ms: Vec<Option<i64>> = vec![None; messages.len()];
    let mut used_account_ids: Vec<bool> = vec![false; ledger.account_ids.len()];
    let mut added_entries: Vec<cache::CompactLedgerEntry> = Vec::new();

    let mut j = 0usize;
    while j < keyed.len() {
        let group_start = j;
        while j + 1 < keyed.len() && keyed[j + 1].0.as_ref() == keyed[group_start].0.as_ref() {
            j += 1;
        }
        let group_end = j + 1;
        let key_str = keyed[group_start].0.as_ref();

        match ledger
            .entries
            .binary_search_by(|entry| entry.key.as_str().cmp(key_str))
        {
            Ok(pos) => {
                let existing_valid = ledger
                    .account_ids
                    .get(ledger.entries[pos].account_idx as usize)
                    .is_some_and(|id| !id.trim().is_empty());
                if existing_valid {
                    let needs_touch = ledger.entries[pos].last_seen_ms.is_none_or(|prev| {
                        now_ms > prev && now_ms - prev >= LEDGER_TOUCH_INTERVAL_MS
                    });
                    if needs_touch && now_ms > 0 {
                        ledger.entries[pos].last_seen_ms = Some(now_ms);
                        dirty = true;
                    }
                    let acct_idx = ledger.entries[pos].account_idx;
                    let seen_val = ledger.entries[pos].last_seen_ms;
                    if (acct_idx as usize) >= used_account_ids.len() {
                        used_account_ids.resize(acct_idx as usize + 1, false);
                    }
                    used_account_ids[acct_idx as usize] = true;
                    for &(_, orig_idx) in &keyed[group_start..group_end] {
                        msg_account_idx[orig_idx] = Some(acct_idx);
                        msg_last_seen_ms[orig_idx] = seen_val;
                    }
                } else if let Some(ref acct_id) = active_id {
                    let acct_idx = ledger.intern_account(acct_id);
                    if (acct_idx as usize) >= used_account_ids.len() {
                        used_account_ids.resize(acct_idx as usize + 1, false);
                    }
                    used_account_ids[acct_idx as usize] = true;
                    ledger.entries[pos].account_idx = acct_idx;
                    if now_ms > 0 {
                        ledger.entries[pos].last_seen_ms = Some(now_ms);
                    }
                    let seen_val = ledger.entries[pos].last_seen_ms;
                    dirty = true;
                    for &(_, orig_idx) in &keyed[group_start..group_end] {
                        msg_account_idx[orig_idx] = Some(acct_idx);
                        msg_last_seen_ms[orig_idx] = seen_val;
                    }
                }
            }
            Err(_) => {
                if let Some(ref acct_id) = active_id {
                    let acct_idx = ledger.intern_account(acct_id);
                    if (acct_idx as usize) >= used_account_ids.len() {
                        used_account_ids.resize(acct_idx as usize + 1, false);
                    }
                    used_account_ids[acct_idx as usize] = true;
                    let seen_val = (now_ms > 0).then_some(now_ms);
                    added_entries.push(cache::CompactLedgerEntry {
                        key: key_str.to_string(),
                        account_idx: acct_idx,
                        last_seen_ms: seen_val,
                    });
                    dirty = true;
                    for &(_, orig_idx) in &keyed[group_start..group_end] {
                        msg_account_idx[orig_idx] = Some(acct_idx);
                        msg_last_seen_ms[orig_idx] = seen_val;
                    }
                }
            }
        }
        j = group_end;
    }

    if !added_entries.is_empty() {
        let old_entries = std::mem::take(&mut ledger.entries);
        let mut merged = Vec::with_capacity(old_entries.len().saturating_add(added_entries.len()));
        let mut add_iter = added_entries.into_iter().peekable();
        for entry in old_entries {
            while let Some(next_add) = add_iter.peek() {
                if next_add.key < entry.key {
                    merged.push(add_iter.next().unwrap());
                } else {
                    break;
                }
            }
            merged.push(entry);
        }
        merged.extend(add_iter);
        ledger.entries = merged;
    }

    let mut extra_used: Vec<String> = ledger
        .account_ids
        .iter()
        .enumerate()
        .filter(|&(idx, _)| used_account_ids.get(idx).copied().unwrap_or(false))
        .map(|(_, id)| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    for id in static_used_account_ids {
        if !extra_used.iter().any(|existing| existing == id) {
            extra_used.push(id.clone());
        }
    }
    let (accounts, labels_by_id) = build_account_specs_and_labels(
        active_id.as_deref(),
        profiles,
        fallback_active_weekly_reset_ms,
        now_ms,
        &extra_used,
    );
    let account_ids: Vec<String> = ledger
        .account_ids
        .iter()
        .map(|id| id.trim().to_string())
        .collect();
    let account_labels: Vec<String> = account_ids
        .iter()
        .map(|id| labels_by_id.get(id).cloned().unwrap_or_else(|| id.clone()))
        .collect();

    (
        CompactAntigravityAccounts {
            active_account_id: active_id,
            accounts,
            account_ids,
            account_labels,
            msg_account_idx,
            msg_last_seen_ms,
            next_ledger_expiry_check_ms,
        },
        dirty,
    )
}

#[cfg(test)]
pub(crate) fn attribute_antigravity_messages_compact(
    messages: &[UnifiedMessage],
    profiles: &AntigravityProfiles,
    ledger: &mut cache::CompactLedger,
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
) -> (AntigravityAccountContext, bool) {
    let (compact_ctx, dirty) = attribute_antigravity_messages_indexed(
        messages,
        profiles,
        ledger,
        fallback_active_weekly_reset_ms,
        now_ms,
    );
    let mut message_accounts = HashMap::new();
    for (idx, message) in messages.iter().enumerate() {
        if message.client == "antigravity" {
            if let Some((acct_id, _)) = compact_ctx.account_for_index(idx) {
                message_accounts.insert(antigravity_message_key(message), acct_id);
            }
        }
    }
    let labels_by_id = compact_ctx
        .accounts
        .iter()
        .map(|s| (s.account_id.clone(), s.account_label.clone()))
        .collect();
    (
        AntigravityAccountContext {
            active_account_id: compact_ctx.active_account_id,
            accounts: compact_ctx.accounts,
            labels_by_id,
            message_accounts,
        },
        dirty,
    )
}

fn build_account_specs_and_labels(
    active_id: Option<&str>,
    profiles: &AntigravityProfiles,
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
    used_account_ids: &[String],
) -> (Vec<AntigravityAccountSpec>, HashMap<String, String>) {
    let mut ordered_profiles = profiles.accounts.clone();
    ordered_profiles.sort_by(|left, right| {
        let left_active = active_id == Some(left.account_id.as_str()) || left.is_active;
        let right_active = active_id == Some(right.account_id.as_str()) || right.is_active;
        right_active
            .cmp(&left_active)
            .then_with(|| right.last_seen_at_ms.cmp(&left.last_seen_at_ms))
            .then_with(|| left.account_id.cmp(&right.account_id))
    });

    let mut labels_by_id = HashMap::new();
    let mut seen_accounts = HashSet::new();
    let mut accounts = Vec::new();
    for entry in &ordered_profiles {
        let acct_id = entry.account_id.trim();
        if acct_id.is_empty() || !seen_accounts.insert(acct_id.to_string()) {
            continue;
        }
        let label = nonempty(Some(entry.account_label.clone()))
            .unwrap_or_else(|| acct_id.to_string());
        let weekly_reset_at_ms = AntigravityProfiles::weekly_reset_start_ms(entry, now_ms)
            .or_else(|| {
                (active_id == Some(acct_id))
                    .then_some(fallback_active_weekly_reset_ms)
                    .flatten()
            });
        labels_by_id.insert(acct_id.to_string(), label.clone());
        accounts.push(AntigravityAccountSpec {
            account_id: acct_id.to_string(),
            account_label: label,
            weekly_reset_at_ms,
        });
    }

    let extra_ids: BTreeSet<String> = used_account_ids
        .iter()
        .filter(|id| !seen_accounts.contains(id.as_str()))
        .cloned()
        .collect();
    for acct_id in extra_ids {
        labels_by_id.insert(acct_id.clone(), acct_id.clone());
        accounts.push(AntigravityAccountSpec {
            account_id: acct_id.clone(),
            account_label: acct_id,
            weekly_reset_at_ms: None,
        });
    }
    (accounts, labels_by_id)
}

fn build_antigravity_account_context(
    active_id: Option<String>,
    profiles: &AntigravityProfiles,
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
    message_accounts: HashMap<String, String>,
) -> AntigravityAccountContext {
    let used: Vec<String> = message_accounts.values().cloned().collect();
    let (accounts, labels_by_id) = build_account_specs_and_labels(
        active_id.as_deref(),
        profiles,
        fallback_active_weekly_reset_ms,
        now_ms,
        &used,
    );
    AntigravityAccountContext {
        active_account_id: active_id,
        accounts,
        labels_by_id,
        message_accounts,
    }
}

#[derive(Debug, Clone)]
struct RequestRow {
    date: NaiveDate,
    timestamp: i64,
    source: String,
    provider: String,
    model: String,
    reasoning_effort: Option<String>,
    session_id: String,
    physical_session_id: String,
    is_subagent: bool,
    workspace_path: Option<String>,
    workspace_label: Option<String>,
    agent: Option<String>,
    account_id: Option<String>,
    account_label: Option<String>,
    session_path: Option<String>,
    prompt_preview: Option<String>,
    output_preview: Option<String>,
    tokens: TokenBreakdown,
    cost: f64,
    token_costs: Option<TokenCostBreakdown>,
    cost_source: ActivityCostSource,
    service_tier: ActivityServiceTier,
    duration_ms: Option<i64>,
    model_duration_ms: Option<i64>,
    generation_metrics: GenerationMetrics,
    time_to_first_token_ms: Option<i64>,
    request_start_timestamp: Option<i64>,
    request_end_timestamp: i64,
    is_turn_start: bool,
    /// Prompt tokens this request sent, resolved by the adapter.
    prompt_tokens: i64,
    /// Context window recorded by the log for this request, when present.
    context_window: Option<i64>,
    /// Estimated system-prompt tokens, when the adapter could measure the text.
    system_tokens: Option<i64>,
    /// A session-scoped occupancy reading the agent published itself, used when
    /// per-request usage cannot describe the live context (Grok Build).
    session_context: Option<ContextOccupancy>,
}

#[derive(Debug, Clone)]
struct TurnRow {
    id: String,
    anchor: RequestRow,
    contributions: Vec<RequestRow>,
}

impl RequestRow {
    fn same_request_key(&self, other: &Self) -> bool {
        self.date == other.date
            && self.model == other.model
            && self.physical_session_id == other.physical_session_id
            && self.provider == other.provider
            && self.reasoning_effort == other.reasoning_effort
            && self.agent == other.agent
            && self.account_id == other.account_id
            && self.source == other.source
            && self.session_id == other.session_id
    }

    fn started_at_ms(&self) -> i64 {
        self.request_start_timestamp.unwrap_or(self.timestamp)
    }
}

#[derive(Default)]
struct DailyAccumulator<'a> {
    tokens: TokenBreakdown,
    cost: f64,
    token_costs: OptionalTokenCostAccumulator,
    generated_tokens: f64,
    model_duration_ms: f64,
    first_token_total_ms: f64,
    first_token_sample_count: usize,
    turn_indices: HashSet<usize>,
    extra_turn_count: usize,
    session_ids: HashSet<(&'a str, &'a str)>,
    extra_session_count: usize,
    models: BTreeMap<(&'a str, &'a str, &'a str), DailyModelAccumulator<'a>>,
}

#[derive(Default)]
struct OptionalTokenCostAccumulator {
    costs: TokenCostBreakdown,
    saw_request: bool,
    is_complete: bool,
}

impl OptionalTokenCostAccumulator {
    fn add(&mut self, costs: Option<&TokenCostBreakdown>) {
        if !self.saw_request {
            self.saw_request = true;
            self.is_complete = true;
        }
        if let Some(costs) = costs {
            self.costs.add_assign(costs);
        } else {
            self.is_complete = false;
        }
    }

    fn add_agg(&mut self, saw_request: bool, costs: Option<&TokenCostBreakdown>) {
        if saw_request {
            self.add(costs);
        }
    }

    fn complete_costs(&self) -> Option<TokenCostBreakdown> {
        (self.saw_request && self.is_complete).then_some(self.costs)
    }
}

#[derive(Default)]
struct DailyModelAccumulator<'a> {
    tokens: TokenBreakdown,
    cost: f64,
    turn_indices: HashSet<usize>,
    extra_turn_count: usize,
    session_ids: HashSet<(&'a str, &'a str)>,
    extra_session_count: usize,
}

/// Reads the unabridged prompt and assistant messages for one Codex request.
///
/// Entries outside the inclusive millisecond range are ignored. Assistant
/// messages are kept in transcript order and separated by one blank line. The
/// original message text is otherwise unchanged, including embedded newlines.
pub fn extract_request_detail(
    session_path: &Path,
    start_ms: i64,
    end_ms: i64,
) -> Result<RequestDetail, String> {
    if start_ms > end_ms {
        return Err("request start must not be after request end".to_string());
    }

    let file = File::open(session_path).map_err(|error| {
        format!(
            "could not open Codex session {}: {error}",
            session_path.display()
        )
    })?;
    extract_request_detail_from_reader(BufReader::new(file), start_ms, end_ms)
}

fn extract_request_detail_from_reader<R: BufRead>(
    reader: R,
    start_ms: i64,
    end_ms: i64,
) -> Result<RequestDetail, String> {
    let mut prompts = Vec::new();
    let mut outputs = Vec::new();

    for line in reader.lines() {
        let line = line.map_err(|error| format!("could not read Codex session: {error}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Ok(entry) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let Some(timestamp_ms) = codex_entry_timestamp_ms(&entry) else {
            continue;
        };
        if timestamp_ms > end_ms {
            break;
        }
        if timestamp_ms < start_ms {
            continue;
        }

        if let Some(message) = codex_event_message(&entry, "user_message") {
            if let Some(text) = human_message_text(message) {
                append_codex_transcript_message(
                    &mut prompts,
                    text.to_string(),
                    CodexTranscriptSource::Event,
                );
            }
        } else if let Some(message) = codex_event_message(&entry, "agent_message") {
            if !message.trim().is_empty() {
                append_codex_transcript_message(
                    &mut outputs,
                    message.to_string(),
                    CodexTranscriptSource::Event,
                );
            }
        } else if let Some(message) = codex_response_message(&entry, "user") {
            append_codex_transcript_message(&mut prompts, message, CodexTranscriptSource::Response);
        } else if let Some(message) = codex_response_message(&entry, "assistant") {
            append_codex_transcript_message(&mut outputs, message, CodexTranscriptSource::Response);
        }
    }

    Ok(RequestDetail {
        prompt: join_codex_transcript_messages(prompts),
        output: join_codex_transcript_messages(outputs),
    })
}

fn codex_entry_timestamp_ms(entry: &serde_json::Value) -> Option<i64> {
    let timestamp = entry.get("timestamp")?;
    if let Some(value) = timestamp.as_i64() {
        return Some(value);
    }
    chrono::DateTime::parse_from_rfc3339(timestamp.as_str()?)
        .ok()
        .map(|value| value.timestamp_millis())
}

fn codex_event_message<'a>(entry: &'a serde_json::Value, expected_type: &str) -> Option<&'a str> {
    if entry.get("type")?.as_str()? != "event_msg" {
        return None;
    }
    let payload = entry.get("payload")?;
    if payload.get("type")?.as_str()? != expected_type {
        return None;
    }
    payload.get("message")?.as_str()
}

fn codex_response_message(entry: &serde_json::Value, role: &str) -> Option<String> {
    if entry.get("type")?.as_str()? != "response_item" {
        return None;
    }
    let payload = entry.get("payload")?;
    if payload.get("type")?.as_str()? != "message" || payload.get("role")?.as_str()? != role {
        return None;
    }
    message_content_text(payload.get("content")?, role)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexTranscriptSource {
    Event,
    Response,
}

fn append_codex_transcript_message(
    messages: &mut Vec<(String, Option<CodexTranscriptSource>)>,
    text: String,
    source: CodexTranscriptSource,
) {
    // Older rollouts mirror a message in both formats. Consume each pair once
    // while retaining repeated user messages and mixed-format continuations.
    if let Some((previous_text, previous_source)) = messages.last_mut() {
        if previous_text == &text && previous_source.is_some_and(|previous| previous != source) {
            *previous_source = None;
            return;
        }
    }
    messages.push((text, Some(source)));
}

fn join_codex_transcript_messages(
    messages: Vec<(String, Option<CodexTranscriptSource>)>,
) -> Option<String> {
    (!messages.is_empty()).then(|| {
        messages
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n\n")
    })
}

/// Normalizes Codex's reasoning breakdown before TokenBar aggregates it.
///
/// Codex reports `reasoning_output_tokens` as a subset of `output_tokens`, while
/// Tokscale's generic pricing contract treats `output` and `reasoning` as
/// disjoint buckets. Repricing the corrected message keeps the shared parser
/// untouched while preventing TokenBar from counting reasoning twice.
pub fn normalize_codex_reasoning_usage(
    messages: &mut [UnifiedMessage],
    mut recalculate_estimated_cost: impl FnMut(&UnifiedMessage) -> Option<TokenCostBreakdown>,
) {
    for message in messages {
        if message.client != "codex" {
            continue;
        }

        let reasoning = message.tokens.reasoning.max(0);
        if reasoning == 0 {
            continue;
        }

        let original_output = message.tokens.output;
        if reasoning > original_output {
            // An inconsistent breakdown cannot be converted into disjoint
            // buckets without inventing token counts. Preserve it verbatim.
            continue;
        }
        message.tokens.output = original_output - reasoning;

        if message.cost_source != CostSource::Estimated {
            continue;
        }

        let Some(token_costs) = recalculate_estimated_cost(message).filter(|costs| {
            let total = costs.total();
            total.is_finite() && total >= 0.0 && (total > 0.0 || message.cost == 0.0)
        }) else {
            // Keep the previous cost and token contract together if the same
            // cached pricing dataset cannot reproduce an estimated cost.
            message.tokens.output = original_output;
            continue;
        };
        message.cost = token_costs.total();
        message.token_costs = Some(token_costs);
    }
}

/// Resolves Codex App/CLI thread names to TokenBar's logical session ids.
///
/// `session_index.jsonl` is keyed by the upstream UUID stored in each rollout's
/// `session_meta`, while Tokscale exposes the rollout file stem as the logical
/// root id. Only a root rollout can name the grouped session; subagent rollouts
/// keep their own upstream ids and must not replace the parent title.
pub fn load_codex_session_titles(
    messages: &[UnifiedMessage],
    session_index_path: &Path,
) -> SessionTitleMap {
    let titles_by_upstream = read_codex_title_index(session_index_path);
    if titles_by_upstream.is_empty() {
        return HashMap::new();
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
        if physical_session_id(message) != message.session_id || !seen_paths.insert(path) {
            continue;
        }

        let Some(upstream_id) = read_codex_upstream_session_id(Path::new(path)) else {
            continue;
        };
        if let Some(title) = titles_by_upstream.get(&upstream_id) {
            titles_by_session.insert(
                ("codex".to_string(), message.session_id.clone()),
                title.clone(),
            );
        }
    }

    titles_by_session
}

/// Reads the latest custom title written into each root Claude Code transcript.
///
/// Claude appends `custom-title` records directly to the CLI JSONL. Subagent
/// transcripts cannot name the grouped session. Prefer the current user
/// transcript's title, with prior user transcripts as a fallback.
pub fn load_claude_session_titles(messages: &[UnifiedMessage]) -> SessionTitleMap {
    let mut seen_paths = HashSet::new();
    let mut titles_by_session = HashMap::new();
    for message in messages {
        if message.client != "claude" {
            continue;
        }

        let Some(path) = message.session_path.as_deref() else {
            continue;
        };
        if message.is_subagent || !seen_paths.insert(path) {
            continue;
        }

        if let Some(title) = read_claude_custom_title(Path::new(path)) {
            let key = ("claude".to_string(), message.session_id.clone());
            if physical_session_id(message) == message.session_id {
                titles_by_session.insert(key, title);
            } else {
                titles_by_session.entry(key).or_insert(title);
            }
        }
    }

    titles_by_session
}

fn read_claude_custom_title(path: &Path) -> Option<String> {
    let reader = BufReader::new(File::open(path).ok()?);
    let mut title = None;
    for line in reader.lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("custom-title") {
            continue;
        }
        let Some(value) = entry
            .get("customTitle")
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        let value = value.trim();
        title = (!value.is_empty()).then(|| value.to_string());
    }
    title
}

fn read_codex_title_index(path: &Path) -> HashMap<String, String> {
    let Some(reader) = File::open(path).ok().map(BufReader::new) else {
        return HashMap::new();
    };
    let mut titles = HashMap::new();
    for line in reader.lines().map_while(Result::ok) {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let (Some(id), Some(title)) = (
            entry.get("id").and_then(serde_json::Value::as_str),
            entry.get("thread_name").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        let title = title.trim();
        if !id.is_empty() && !title.is_empty() {
            // The index is append-oriented; a later row represents a rename.
            titles.insert(id.to_string(), title.to_string());
        }
    }
    titles
}

fn read_codex_upstream_session_id(path: &Path) -> Option<String> {
    let reader = BufReader::new(File::open(path).ok()?);
    for line in reader.lines().map_while(Result::ok).take(64) {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("session_meta") {
            continue;
        }
        return entry
            .get("payload")?
            .get("id")?
            .as_str()
            .map(str::to_string)
            .filter(|id| !id.is_empty());
    }
    None
}

/// Builds the JSON contract consumed by TokenBar's Swift core.
///
/// `messages` may contain a wider range than requested; this function applies the
/// range again so callers and tests get the same deterministic boundary behavior.
pub fn build_snapshot(
    messages: Vec<UnifiedMessage>,
    today: NaiveDate,
    generated_at_ms: i64,
    timezone: String,
    day_count: usize,
) -> Result<ActivitySnapshot, String> {
    build_snapshot_with_session_titles(
        messages,
        today,
        generated_at_ms,
        timezone,
        day_count,
        &HashMap::new(),
        None,
    )
}

pub fn build_snapshot_with_session_titles(
    messages: Vec<UnifiedMessage>,
    today: NaiveDate,
    generated_at_ms: i64,
    timezone: String,
    day_count: usize,
    session_titles: &SessionTitleMap,
    weekly_reset_at_ms: Option<i64>,
) -> Result<ActivitySnapshot, String> {
    let weekly_resets = weekly_reset_at_ms
        .map(|timestamp| HashMap::from([("codex".to_string(), timestamp)]))
        .unwrap_or_default();
    build_snapshot_with_platform_resets(
        messages,
        today,
        generated_at_ms,
        timezone,
        day_count,
        session_titles,
        &weekly_resets,
    )
}

pub fn build_snapshot_with_platform_resets(
    messages: Vec<UnifiedMessage>,
    today: NaiveDate,
    generated_at_ms: i64,
    timezone: String,
    day_count: usize,
    session_titles: &SessionTitleMap,
    weekly_reset_at_ms: &HashMap<String, i64>,
) -> Result<ActivitySnapshot, String> {
    build_snapshot_with_context_windows(
        messages,
        today,
        generated_at_ms,
        timezone,
        day_count,
        session_titles,
        weekly_reset_at_ms,
        None,
    )
}

/// Builds the snapshot, resolving missing context windows from a catalog.
///
/// Codex and Grok record the window in their own logs. Claude Code and
/// Antigravity never do, so their occupancy stays unknown unless the caller
/// supplies a model-to-window lookup such as the OpenRouter catalog.
#[allow(clippy::too_many_arguments)]
pub fn build_snapshot_with_context_windows(
    messages: Vec<UnifiedMessage>,
    today: NaiveDate,
    generated_at_ms: i64,
    timezone: String,
    day_count: usize,
    session_titles: &SessionTitleMap,
    weekly_reset_at_ms: &HashMap<String, i64>,
    windows: Option<&openrouter::Catalog>,
) -> Result<ActivitySnapshot, String> {
    build_snapshot_with_antigravity_accounts(
        messages,
        today,
        generated_at_ms,
        timezone,
        day_count,
        session_titles,
        weekly_reset_at_ms,
        windows,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_snapshot_with_antigravity_accounts(
    messages: Vec<UnifiedMessage>,
    today: NaiveDate,
    generated_at_ms: i64,
    timezone: String,
    day_count: usize,
    session_titles: &SessionTitleMap,
    weekly_reset_at_ms: &HashMap<String, i64>,
    windows: Option<&openrouter::Catalog>,
    antigravity_accounts: Option<&AntigravityAccountContext>,
) -> Result<ActivitySnapshot, String> {
    enum AccountLookup<'a> {
        Context(&'a AntigravityAccountContext),
        None,
    }
    let lookup = match antigravity_accounts {
        Some(ctx) => AccountLookup::Context(ctx),
        None => AccountLookup::None,
    };
    let active_account_id = antigravity_accounts.and_then(|ctx| ctx.active_account_id.clone());
    let has_accounts = antigravity_accounts
        .is_some_and(|ctx| !ctx.accounts.is_empty() || !ctx.message_accounts.is_empty());
    let account_specs: &[AntigravityAccountSpec] = if has_accounts {
        antigravity_accounts
            .map(|ctx| ctx.accounts.as_slice())
            .unwrap_or(&[])
    } else {
        &[]
    };
    build_snapshot_internal(
        messages,
        today,
        generated_at_ms,
        timezone,
        day_count,
        session_titles,
        weekly_reset_at_ms,
        windows,
        active_account_id,
        account_specs,
        |_idx, msg| match lookup {
            AccountLookup::Context(ctx) => ctx.account_for_message(msg),
            AccountLookup::None => None,
        },
        None,
    )
    .map(|out| out.snapshot)
}

pub(crate) struct IncrementalAgyInput<'a> {
    pub reused_compiled: &'a [Arc<cache::CompiledAgyRoot>],
    pub dynamic_root_meta: &'a [antigravity::AgyRootGroupMeta],
    pub compile_eligible_roots: bool,
    pub accounts_enabled: bool,
}

pub(crate) struct IncrementalAgyOutput {
    pub snapshot: ActivitySnapshot,
    pub newly_compiled_roots: Vec<Arc<cache::CompiledAgyRoot>>,
    pub hot_ledger_entries: Vec<cache::HotLedgerEntry>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_snapshot_with_compiled_agy(
    messages: Vec<UnifiedMessage>,
    today: NaiveDate,
    generated_at_ms: i64,
    timezone: String,
    day_count: usize,
    session_titles: &SessionTitleMap,
    weekly_reset_at_ms: &HashMap<String, i64>,
    windows: Option<&openrouter::Catalog>,
    antigravity_accounts: Option<&CompactAntigravityAccounts>,
    incremental: IncrementalAgyInput<'_>,
) -> Result<IncrementalAgyOutput, String> {
    let active_account_id = antigravity_accounts.and_then(|ctx| ctx.active_account_id.clone());
    let has_accounts = antigravity_accounts.is_some_and(|ctx| {
        !ctx.accounts.is_empty()
            || ctx.msg_account_idx.iter().any(Option::is_some)
            || incremental.reused_compiled.iter().any(|r| {
                r.single_account_id.is_some() || !r.account_slices.is_empty()
            })
    });
    let account_specs: &[AntigravityAccountSpec] = if has_accounts {
        antigravity_accounts
            .map(|ctx| ctx.accounts.as_slice())
            .unwrap_or(&[])
    } else {
        &[]
    };
    build_snapshot_internal(
        messages,
        today,
        generated_at_ms,
        timezone,
        day_count,
        session_titles,
        weekly_reset_at_ms,
        windows,
        active_account_id,
        account_specs,
        |idx, _msg| antigravity_accounts.and_then(|ctx| ctx.account_for_index(idx)),
        Some((antigravity_accounts, incremental)),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot_internal(
    mut messages: Vec<UnifiedMessage>,
    today: NaiveDate,
    generated_at_ms: i64,
    timezone: String,
    day_count: usize,
    session_titles: &SessionTitleMap,
    weekly_reset_at_ms: &HashMap<String, i64>,
    windows: Option<&openrouter::Catalog>,
    active_account_id: Option<String>,
    account_specs: &[AntigravityAccountSpec],
    resolve_account: impl Fn(usize, &UnifiedMessage) -> Option<(String, String)>,
    incremental: Option<(Option<&CompactAntigravityAccounts>, IncrementalAgyInput<'_>)>,
) -> Result<IncrementalAgyOutput, String> {
    if day_count == 0 {
        return Err("day count must be greater than zero".to_string());
    }
    let first_day = today
        .checked_sub_days(Days::new((day_count - 1) as u64))
        .ok_or_else(|| "day range is too large".to_string())?;

    if let Some(windows) = windows {
        let mut window_cache: HashMap<String, Option<i64>> = HashMap::new();
        for message in &mut messages {
            if message.context_window.is_none() {
                if let Some(&cached) = window_cache.get(&message.model_id) {
                    message.context_window = cached;
                } else {
                    let resolved = windows.context_window(&message.model_id);
                    window_cache.insert(message.model_id.clone(), resolved);
                    message.context_window = resolved;
                }
            }
        }
    }

    let known_platforms = [
        "codex",
        "claude",
        "grok",
        "antigravity",
        "workbuddy",
        "with",
        "opencode",
        "pi",
    ];
    let mut discovered_extra = BTreeSet::new();
    for message in &messages {
        if !known_platforms.contains(&message.client.as_str()) {
            discovered_extra.insert(message.client.clone());
        }
    }
    let mut platforms: Vec<String> = known_platforms.iter().map(|p| (*p).to_string()).collect();
    platforms.extend(discovered_extra);

    // Pre-scan per-root eligibility for compiling Antigravity roots (both
    // historical and today, single-account and multi-account) and collect raw
    // dynamic ledger tuples before `messages` is consumed.
    enum RootAccountState {
        None,
        Single(String),
        Mixed,
    }
    struct RootCompileEligibility {
        max_timestamp_ms: i64,
        has_future_timestamp: bool,
        account_state: RootAccountState,
        min_last_seen_ms: Option<i64>,
        missing_account_or_seen: bool,
        unpriced_models: BTreeSet<String>,
    }

    let mut root_eligibility: HashMap<String, RootCompileEligibility> = HashMap::new();
    let mut raw_dynamic_ledger: Vec<(String, String, String, Option<i64>)> = Vec::new();
    if let Some((agy_accounts_opt, ref inc)) = incremental {
        let track_compile = inc.compile_eligible_roots && !inc.dynamic_root_meta.is_empty();
        for (idx, msg) in messages.iter().enumerate() {
            if msg.client != "antigravity" {
                continue;
            }
            let acct_id = agy_accounts_opt.and_then(|ctx| ctx.account_id_for_index(idx));
            let last_seen = agy_accounts_opt.and_then(|ctx| ctx.last_seen_for_index(idx));
            if let Some(acct) = acct_id {
                if !acct.is_empty() {
                    raw_dynamic_ledger.push((
                        msg.session_id.clone(),
                        antigravity_message_key_cow(msg).into_owned(),
                        acct.to_string(),
                        last_seen,
                    ));
                }
            }
            if track_compile {
                let entry = root_eligibility
                    .entry(msg.session_id.clone())
                    .or_insert_with(|| RootCompileEligibility {
                        max_timestamp_ms: i64::MIN,
                        has_future_timestamp: false,
                        account_state: RootAccountState::None,
                        min_last_seen_ms: None,
                        missing_account_or_seen: false,
                        unpriced_models: BTreeSet::new(),
                    });
                if msg.timestamp > entry.max_timestamp_ms {
                    entry.max_timestamp_ms = msg.timestamp;
                }
                if msg.timestamp > generated_at_ms {
                    entry.has_future_timestamp = true;
                }
                if msg.cost_source == CostSource::Unknown && msg.tokens.total() > 0 {
                    let m = msg.model_id.trim().to_ascii_lowercase();
                    if !m.is_empty() {
                        entry.unpriced_models.insert(m);
                    }
                }
                if inc.accounts_enabled {
                    match (acct_id, last_seen) {
                        (Some(acct), Some(seen)) if !acct.is_empty() => {
                            entry.min_last_seen_ms = Some(
                                entry
                                    .min_last_seen_ms
                                    .map_or(seen, |prev| prev.min(seen)),
                            );
                            match &entry.account_state {
                                RootAccountState::None => {
                                    entry.account_state =
                                        RootAccountState::Single(acct.to_string());
                                }
                                RootAccountState::Single(existing) if existing == acct => {}
                                _ => {
                                    entry.account_state = RootAccountState::Mixed;
                                }
                            }
                        }
                        _ => {
                            entry.missing_account_or_seen = true;
                        }
                    }
                }
            }
        }
    }

    let earliest_weekly_reset_ms = weekly_reset_at_ms
        .values()
        .copied()
        .chain(account_specs.iter().filter_map(|spec| spec.weekly_reset_at_ms))
        .filter(|&started_at_ms| started_at_ms <= generated_at_ms)
        .min();

    // Memoize repeated model grouping / effort parsing across messages.
    let mut model_group_cache: HashMap<String, String> = HashMap::new();
    let mut model_effort_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut all_rows: Vec<RequestRow> = Vec::with_capacity(messages.len());
    let mut has_pre_window_rows = false;
    for (idx, msg) in messages.into_iter().enumerate() {
        let account = resolve_account(idx, &msg);
        if let Some(row) = request_row_fast(
            msg,
            account,
            &mut model_group_cache,
            &mut model_effort_cache,
        ) {
            if row.timestamp <= generated_at_ms && row.date <= today {
                if row.date < first_day {
                    if earliest_weekly_reset_ms.is_some_and(|s| row.timestamp >= s) {
                        has_pre_window_rows = true;
                        all_rows.push(row);
                    }
                    // Otherwise this row came from the +/-1 day boundary scan
                    // and falls outside both the requested window and every
                    // weekly reset; dropping it preserves exact output.
                } else {
                    all_rows.push(row);
                }
            }
        }
    }

    let empty_days = build_empty_days(first_day, day_count)?;
    let reused_compiled: &[Arc<cache::CompiledAgyRoot>] = incremental
        .as_ref()
        .map(|(_, inc)| inc.reused_compiled)
        .unwrap_or(&[]);
    let reused_refs: Vec<&cache::CompiledAgyRoot> =
        reused_compiled.iter().map(Arc::as_ref).collect();

    // Fast path: when no row precedes `first_day`, every platform's rows are
    // strictly disjoint slices of the top-level window. Since
    // `aggregate_requests` groups strictly by `(source, session_id)`, each
    // platform only needs to be aggregated once and the top-level snapshot
    // reuses those aggregated turns directly with zero duplicate sorting or
    // RequestRow cloning.
    if !has_pre_window_rows {
        let mut rows_by_platform: HashMap<String, Vec<RequestRow>> = HashMap::new();
        for row in all_rows {
            rows_by_platform
                .entry(row.source.clone())
                .or_default()
                .push(row);
        }

        let top_weekly_reset = weekly_reset_at_ms.get("codex").copied();
        let mut top_weekly_rows: Vec<RequestRow> = Vec::new();
        let mut all_turns: Vec<TurnRow> = Vec::new();
        let mut newly_compiled_roots: Vec<Arc<cache::CompiledAgyRoot>> = Vec::new();
        // Process platforms in lexicographical order so `all_turns` matches the
        // exact ordering (and floating-point summation order) of full-slice
        // sorting, then emit `sources` in the canonical platform order.
        let mut sorted_platforms = platforms.clone();
        sorted_platforms.sort();
        let mut sources_by_platform: HashMap<String, ActivitySourceSnapshot> =
            HashMap::with_capacity(platforms.len());

        for platform in sorted_platforms {
            let is_antigravity = platform == "antigravity";
            let platform_rows = rows_by_platform.remove(&platform).unwrap_or_default();
            let platform_compiled: &[&cache::CompiledAgyRoot] = if is_antigravity {
                &reused_refs
            } else {
                &[]
            };

            if platform_rows.is_empty() && platform_compiled.is_empty() {
                let platform_reset = weekly_reset_at_ms.get(&platform).copied();
                let accounts = if is_antigravity && !account_specs.is_empty() {
                    account_specs
                        .iter()
                        .map(|spec| AccountActivitySnapshot {
                            account_id: spec.account_id.clone(),
                            account_label: spec.account_label.clone(),
                            today: ActivityTotals::default(),
                            range_totals: Some(ActivityTotals::default()),
                            weekly_since_reset: spec
                                .weekly_reset_at_ms
                                .filter(|s| *s <= generated_at_ms)
                                .map(|started_at_ms| ActivityRangeSummary {
                                    started_at_ms,
                                    totals: ActivityTotals::default(),
                                }),
                            days: empty_days.clone(),
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                sources_by_platform.insert(
                    platform.clone(),
                    ActivitySourceSnapshot {
                        platform: platform.clone(),
                        today: ActivityTotals::default(),
                        range_totals: Some(ActivityTotals::default()),
                        weekly_since_reset: platform_reset
                            .filter(|s| *s <= generated_at_ms)
                            .map(|started_at_ms| ActivityRangeSummary {
                                started_at_ms,
                                totals: ActivityTotals::default(),
                            }),
                        days: empty_days.clone(),
                        active_account_id: is_antigravity
                            .then(|| active_account_id.clone())
                            .flatten(),
                        accounts,
                    },
                );
                continue;
            }

            if let Some(reset_ms) = top_weekly_reset.filter(|s| *s <= generated_at_ms) {
                top_weekly_rows.extend(
                    platform_rows
                        .iter()
                        .filter(|r| r.timestamp >= reset_ms && r.timestamp <= generated_at_ms)
                        .cloned(),
                );
            }

            let platform_reset = weekly_reset_at_ms.get(&platform).copied();
            let platform_weekly = compute_weekly_since_reset_with_compiled(
                &platform_rows,
                platform_compiled,
                |r| r.platform_weekly.as_ref(),
                platform_reset,
                generated_at_ms,
            );

            // Capture recent weekly-eligible Antigravity rows and mixed-account
            // rows per root before `platform_rows` is moved into
            // `aggregate_requests`, only when compiling roots.
            let mut agy_weekly_rows_by_root: HashMap<String, Vec<RequestRow>> = HashMap::new();
            let mut agy_mixed_rows_by_root: HashMap<String, Vec<RequestRow>> = HashMap::new();
            if is_antigravity
                && incremental.as_ref().is_some_and(|(_, inc)| {
                    inc.compile_eligible_roots && !inc.dynamic_root_meta.is_empty()
                })
            {
                for row in &platform_rows {
                    if let Some(earliest) = earliest_weekly_reset_ms {
                        if row.timestamp >= earliest && row.timestamp <= generated_at_ms {
                            agy_weekly_rows_by_root
                                .entry(row.session_id.clone())
                                .or_default()
                                .push(row.clone());
                        }
                    }
                    if root_eligibility
                        .get(&row.session_id)
                        .is_some_and(|e| matches!(e.account_state, RootAccountState::Mixed))
                    {
                        agy_mixed_rows_by_root
                            .entry(row.session_id.clone())
                            .or_default()
                            .push(row.clone());
                    }
                }
            }

            // Detect single-account fast path before consuming `platform_rows`.
            let is_single_full_account = is_antigravity
                && account_specs.len() == 1
                && platform_rows
                    .iter()
                    .all(|r| r.account_id.as_deref() == Some(account_specs[0].account_id.as_str()))
                && platform_compiled.iter().all(|r| {
                    r.account_slices.is_empty()
                        && r.single_account_id.as_deref()
                            == Some(account_specs[0].account_id.as_str())
                });

            let single_acct_weekly = if is_single_full_account {
                Some(compute_weekly_since_reset_with_compiled(
                    &platform_rows,
                    platform_compiled,
                    |r| r.account_weekly.as_ref(),
                    account_specs[0].weekly_reset_at_ms,
                    generated_at_ms,
                ))
            } else {
                None
            };

            let multi_accounts = if is_antigravity
                && !account_specs.is_empty()
                && !is_single_full_account
            {
                let mut rows_by_acct: HashMap<&str, Vec<RequestRow>> = HashMap::new();
                for row in &platform_rows {
                    if let Some(acct_id) = row.account_id.as_deref() {
                        rows_by_acct.entry(acct_id).or_default().push(row.clone());
                    }
                }
                let mut accts = Vec::with_capacity(account_specs.len());
                for spec in account_specs {
                    let acct_rows = rows_by_acct
                        .remove(spec.account_id.as_str())
                        .unwrap_or_default();
                    let acct_views: Vec<CompiledView<'_>> = platform_compiled
                        .iter()
                        .filter_map(|r| compiled_view_for_account(r, spec.account_id.as_str()))
                        .collect();
                    let acct_weekly = compute_weekly_since_reset_with_views(
                        &acct_rows,
                        &acct_views,
                        |v| v.weekly,
                        spec.weekly_reset_at_ms,
                        generated_at_ms,
                    );
                    let acct_turns = aggregate_requests(acct_rows, false);
                    let (acct_today, acct_range, acct_days) = if acct_turns.is_empty()
                        && acct_views.is_empty()
                    {
                        (
                            ActivityTotals::default(),
                            ActivityTotals::default(),
                            empty_days.clone(),
                        )
                    } else {
                        summarize_turns_with_views(
                            &acct_turns,
                            &acct_views,
                            today,
                            first_day,
                            day_count,
                        )?
                    };
                    accts.push(AccountActivitySnapshot {
                        account_id: spec.account_id.clone(),
                        account_label: spec.account_label.clone(),
                        today: acct_today,
                        range_totals: Some(acct_range),
                        weekly_since_reset: acct_weekly,
                        days: acct_days,
                    });
                }
                Some(accts)
            } else {
                None
            };

            let platform_turns = aggregate_requests(platform_rows, true);
            let (source_today, source_range, source_days) = summarize_turns_with_compiled(
                &platform_turns,
                platform_compiled,
                today,
                first_day,
                day_count,
            )?;

            // Compile eligible Antigravity roots (historical and today,
            // single-account and multi-account) directly from the already-sorted
            // `platform_turns` slices.
            if is_antigravity {
                if let Some((_, ref inc)) = incremental {
                    if inc.compile_eligible_roots && !inc.dynamic_root_meta.is_empty() {
                        let acct_weekly_by_id: HashMap<&str, Option<i64>> = account_specs
                            .iter()
                            .map(|spec| (spec.account_id.as_str(), spec.weekly_reset_at_ms))
                            .collect();
                        let mut turn_slices: HashMap<&str, &[TurnRow]> = HashMap::new();
                        let mut start = 0usize;
                        while start < platform_turns.len() {
                            let sid = platform_turns[start].anchor.session_id.as_str();
                            let mut end = start + 1;
                            while end < platform_turns.len()
                                && platform_turns[end].anchor.session_id.as_str() == sid
                            {
                                end += 1;
                            }
                            turn_slices.insert(sid, &platform_turns[start..end]);
                            start = end;
                        }
                        for meta in inc.dynamic_root_meta {
                            let Some(elig) = root_eligibility.get(&meta.root_id) else {
                                // All messages in this root fell outside the
                                // local_date_in_range prefilter; compile as an
                                // empty root so warm refreshes stay zero-work.
                                newly_compiled_roots.push(Arc::new(cache::CompiledAgyRoot {
                                    root_id: meta.root_id.clone(),
                                    member_stamps: meta.member_stamps.clone(),
                                    lineage_sig: meta.lineage_sig,
                                    max_timestamp_ms: i64::MIN,
                                    min_ledger_last_seen_ms: None,
                                    single_account_id: None,
                                    unpriced_models: Vec::new(),
                                    days: Vec::new(),
                                    range_totals: cache::CompiledTotalsAgg::default(),
                                    today_totals: None,
                                    today_session: None,
                                    codex_top_weekly: None,
                                    platform_weekly: None,
                                    account_weekly: None,
                                    account_slices: Vec::new(),
                                }));
                                continue;
                            };
                            if elig.has_future_timestamp || elig.missing_account_or_seen {
                                continue;
                            }
                            let (single_account_id, is_mixed) = match &elig.account_state {
                                RootAccountState::None if !inc.accounts_enabled => (None, false),
                                RootAccountState::Single(id) => (Some(id.clone()), false),
                                RootAccountState::Mixed => (None, true),
                                _ => continue,
                            };
                            let turns_slice = turn_slices
                                .get(meta.root_id.as_str())
                                .copied()
                                .unwrap_or(&[]);
                            let weekly_rows = agy_weekly_rows_by_root
                                .get(&meta.root_id)
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            let mixed_rows = if is_mixed {
                                agy_mixed_rows_by_root
                                    .get(&meta.root_id)
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[])
                            } else {
                                &[]
                            };
                            let acct_reset = single_account_id
                                .as_deref()
                                .and_then(|id| acct_weekly_by_id.get(id).copied().flatten());
                            newly_compiled_roots.push(Arc::new(compile_agy_root_from_turns(
                                meta,
                                turns_slice,
                                weekly_rows,
                                mixed_rows,
                                &acct_weekly_by_id,
                                session_titles,
                                elig.max_timestamp_ms,
                                elig.min_last_seen_ms,
                                single_account_id,
                                elig.unpriced_models.iter().cloned().collect(),
                                first_day,
                                today,
                                top_weekly_reset,
                                platform_reset,
                                acct_reset,
                                generated_at_ms,
                            )));
                        }
                    }
                }
            }

            let accounts = if is_single_full_account {
                let spec = &account_specs[0];
                vec![AccountActivitySnapshot {
                    account_id: spec.account_id.clone(),
                    account_label: spec.account_label.clone(),
                    today: source_today.clone(),
                    range_totals: Some(source_range.clone()),
                    weekly_since_reset: single_acct_weekly.flatten(),
                    days: source_days.clone(),
                }]
            } else {
                multi_accounts.unwrap_or_default()
            };

            sources_by_platform.insert(
                platform.clone(),
                ActivitySourceSnapshot {
                    platform,
                    today: source_today,
                    range_totals: Some(source_range),
                    weekly_since_reset: platform_weekly,
                    days: source_days,
                    active_account_id: is_antigravity
                        .then(|| active_account_id.clone())
                        .flatten(),
                    accounts,
                },
            );
            all_turns.extend(platform_turns);
        }

        let sources = platforms
            .into_iter()
            .filter_map(|p| sources_by_platform.remove(&p))
            .collect();

        let top_weekly_since_reset = compute_weekly_since_reset_with_compiled(
            &top_weekly_rows,
            &reused_refs,
            |r| r.codex_top_weekly.as_ref(),
            top_weekly_reset,
            generated_at_ms,
        );
        let (today_totals, range_totals, days) = if all_turns.is_empty() && reused_refs.is_empty() {
            (
                ActivityTotals::default(),
                ActivityTotals::default(),
                empty_days,
            )
        } else {
            summarize_turns_with_compiled(&all_turns, &reused_refs, today, first_day, day_count)?
        };
        let mut sessions = build_today_sessions(all_turns, today, session_titles);
        for root in &reused_refs {
            if let Some(ref cached_session) = root.today_session {
                let mut session = cached_session.clone();
                session.title = session_titles
                    .get(&("antigravity".to_string(), session.id.clone()))
                    .cloned();
                sessions.push(session);
            }
        }
        sessions.sort_by(|left, right| {
            right
                .ended_at_ms
                .cmp(&left.ended_at_ms)
                .then_with(|| left.platform.cmp(&right.platform))
                .then_with(|| left.id.cmp(&right.id))
        });

        // Keep hot ledger entries only for Antigravity roots that stayed
        // dynamic (not promoted into `newly_compiled_roots`).
        let compiled_ids: HashSet<&str> = newly_compiled_roots
            .iter()
            .map(|r| r.root_id.as_str())
            .collect();
        let mut hot_ledger_entries: Vec<cache::HotLedgerEntry> = raw_dynamic_ledger
            .into_iter()
            .filter(|(root_id, _, _, _)| !compiled_ids.contains(root_id.as_str()))
            .map(|(_, key, account_id, last_seen_ms)| cache::HotLedgerEntry {
                key,
                account_id,
                last_seen_ms,
            })
            .collect();
        hot_ledger_entries.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        hot_ledger_entries.dedup_by(|a, b| a.key == b.key);

        return Ok(IncrementalAgyOutput {
            snapshot: ActivitySnapshot {
                schema_version: SCHEMA_VERSION,
                generated_at_ms,
                timezone,
                today: today_totals,
                range_totals: Some(range_totals),
                weekly_since_reset: top_weekly_since_reset,
                sessions,
                days,
                sources,
                memory_usage: None,
                pricing_catalog: None,
            },
            newly_compiled_roots,
            hot_ledger_entries,
        });
    }

    // General path when some rows precede `first_day` (e.g. a weekly reset
    // older than the requested `day_count` window).
    let mut snapshot = build_snapshot_from_rows(
        filter_rows_for_window(
            &all_rows,
            first_day,
            weekly_reset_at_ms.get("codex").copied(),
        ),
        today,
        first_day,
        generated_at_ms,
        timezone.clone(),
        day_count,
        session_titles,
        weekly_reset_at_ms.get("codex").copied(),
        true,
        &empty_days,
    )?;

    let mut rows_by_platform: HashMap<String, Vec<RequestRow>> = HashMap::new();
    for row in all_rows {
        rows_by_platform
            .entry(row.source.clone())
            .or_default()
            .push(row);
    }

    snapshot.sources = platforms
        .into_iter()
        .map(|platform| {
            let platform_rows = rows_by_platform.remove(&platform).unwrap_or_default();
            let accounts = if platform == "antigravity" && !account_specs.is_empty() {
                account_specs
                    .iter()
                    .map(|spec| {
                        let acct_rows: Vec<RequestRow> = platform_rows
                            .iter()
                            .filter(|row| {
                                row.account_id.as_deref() == Some(spec.account_id.as_str())
                                    && (row.date >= first_day
                                        || spec
                                            .weekly_reset_at_ms
                                            .is_some_and(|s| row.timestamp >= s))
                            })
                            .cloned()
                            .collect();
                        build_snapshot_from_rows(
                            acct_rows,
                            today,
                            first_day,
                            generated_at_ms,
                            timezone.clone(),
                            day_count,
                            session_titles,
                            spec.weekly_reset_at_ms,
                            false,
                            &empty_days,
                        )
                        .map(|acct_snap| AccountActivitySnapshot {
                            account_id: spec.account_id.clone(),
                            account_label: spec.account_label.clone(),
                            today: acct_snap.today,
                            range_totals: acct_snap.range_totals,
                            weekly_since_reset: acct_snap.weekly_since_reset,
                            days: acct_snap.days,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                Vec::new()
            };
            let active_account_id = (platform == "antigravity")
                .then(|| active_account_id.clone())
                .flatten();
            let platform_reset = weekly_reset_at_ms.get(&platform).copied();
            let filtered_rows: Vec<RequestRow> = platform_rows
                .into_iter()
                .filter(|row| {
                    row.date >= first_day || platform_reset.is_some_and(|s| row.timestamp >= s)
                })
                .collect();
            build_snapshot_from_rows(
                filtered_rows,
                today,
                first_day,
                generated_at_ms,
                timezone.clone(),
                day_count,
                session_titles,
                platform_reset,
                false,
                &empty_days,
            )
            .map(|source| ActivitySourceSnapshot {
                platform,
                today: source.today,
                range_totals: source.range_totals,
                weekly_since_reset: source.weekly_since_reset,
                days: source.days,
                active_account_id,
                accounts,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(IncrementalAgyOutput {
        snapshot,
        newly_compiled_roots: Vec::new(),
        hot_ledger_entries: Vec::new(),
    })
}

#[derive(Default)]
struct TotalsAccumulator<'a> {
    tokens: TokenBreakdown,
    cost_usd: f64,
    token_costs: OptionalTokenCostAccumulator,
    session_ids: HashSet<(&'a str, &'a str)>,
    extra_session_count: usize,
    turn_count: usize,
    generated_tokens: f64,
    model_duration_ms: f64,
    first_token_total_ms: f64,
    first_token_sample_count: usize,
}

impl<'a> TotalsAccumulator<'a> {
    fn add_compiled(&mut self, agg: &cache::CompiledTotalsAgg) {
        self.tokens.add_assign(&agg.tokens);
        self.cost_usd = add_cost(self.cost_usd, agg.cost_usd);
        self.token_costs
            .add_agg(agg.saw_request, agg.token_costs_complete.as_ref());
        self.generated_tokens += agg.generated_tokens as f64;
        self.model_duration_ms += agg.model_duration_ms as f64;
        self.first_token_total_ms += agg.first_token_total_ms;
        self.first_token_sample_count = self
            .first_token_sample_count
            .saturating_add(agg.first_token_sample_count);
        self.turn_count = self.turn_count.saturating_add(agg.turn_count);
        if agg.has_session {
            self.extra_session_count = self.extra_session_count.saturating_add(1);
        }
    }

    fn add_turns(&mut self, turns: &'a [TurnRow], include: impl Fn(&RequestRow) -> bool) {
        for turn in turns {
            let mut included_turn = false;
            for request in turn.contributions.iter().filter(|request| include(request)) {
                self.tokens.add_assign(&request.tokens);
                self.cost_usd = add_cost(self.cost_usd, request.cost);
                self.token_costs.add(request.token_costs.as_ref());
                self.session_ids
                    .insert((request.source.as_str(), request.session_id.as_str()));
                if let Some(metrics) = request.generation_metrics.measured() {
                    self.generated_tokens += metrics.generated_tokens as f64;
                    self.model_duration_ms += metrics.duration_ms as f64;
                }
                included_turn = true;
            }
            if included_turn {
                self.turn_count = self.turn_count.saturating_add(1);
                if include(&turn.anchor) {
                    if let Some(time_to_first_token_ms) = turn
                        .anchor
                        .time_to_first_token_ms
                        .filter(|duration| *duration >= 0)
                    {
                        self.first_token_total_ms += time_to_first_token_ms as f64;
                        self.first_token_sample_count =
                            self.first_token_sample_count.saturating_add(1);
                    }
                }
            }
        }
    }

    fn finish(self) -> ActivityTotals {
        ActivityTotals {
            tokens: self.tokens,
            cost_usd: self.cost_usd,
            token_costs: self.token_costs.complete_costs(),
            generation_metrics: GenerationMetrics {
                generated_tokens: self.generated_tokens as i64,
                duration_ms: self.model_duration_ms as i64,
            }
            .measured(),
            average_generation_tokens_per_second: (self.generated_tokens.is_finite()
                && self.model_duration_ms.is_finite()
                && self.generated_tokens > 0.0
                && self.model_duration_ms > 0.0)
                .then_some(self.generated_tokens * 1_000.0 / self.model_duration_ms),
            average_time_to_first_token_ms: (self.first_token_sample_count > 0)
                .then_some(self.first_token_total_ms / self.first_token_sample_count as f64),
            first_token_sample_count: self.first_token_sample_count,
            request_count: self.turn_count,
            session_count: self
                .session_ids
                .len()
                .saturating_add(self.extra_session_count),
        }
    }
}

struct CompiledView<'a> {
    days: &'a [cache::CompiledDayAgg],
    range_totals: &'a cache::CompiledTotalsAgg,
    today_totals: Option<&'a cache::CompiledTotalsAgg>,
    weekly: Option<&'a cache::CompiledTotalsAgg>,
}

fn compiled_view_for_account<'a>(
    root: &'a cache::CompiledAgyRoot,
    account_id: &str,
) -> Option<CompiledView<'a>> {
    if root.account_slices.is_empty() {
        if root.single_account_id.as_deref() == Some(account_id) {
            return Some(CompiledView {
                days: &root.days,
                range_totals: &root.range_totals,
                today_totals: root.today_totals.as_ref(),
                weekly: root.account_weekly.as_ref(),
            });
        }
        return None;
    }
    let slice = root
        .account_slices
        .iter()
        .find(|s| s.account_id == account_id)?;
    Some(CompiledView {
        days: &slice.days,
        range_totals: &slice.range_totals,
        today_totals: slice.today_totals.as_ref(),
        weekly: slice.account_weekly.as_ref(),
    })
}

fn compute_weekly_since_reset_with_views<'a>(
    rows: &[RequestRow],
    views: &[CompiledView<'a>],
    select_agg: impl Fn(&CompiledView<'a>) -> Option<&'a cache::CompiledTotalsAgg>,
    weekly_reset_at_ms: Option<i64>,
    generated_at_ms: i64,
) -> Option<ActivityRangeSummary> {
    let started_at_ms = weekly_reset_at_ms.filter(|s| *s <= generated_at_ms)?;
    let weekly_rows: Vec<RequestRow> = rows
        .iter()
        .filter(|row| row.timestamp >= started_at_ms && row.timestamp <= generated_at_ms)
        .cloned()
        .collect();
    let weekly_turns = aggregate_requests(weekly_rows, false);
    let mut acc = TotalsAccumulator::default();
    for view in views {
        if let Some(agg) = select_agg(view) {
            acc.add_compiled(agg);
        }
    }
    acc.add_turns(&weekly_turns, |_| true);
    Some(ActivityRangeSummary {
        started_at_ms,
        totals: acc.finish(),
    })
}

fn compute_weekly_since_reset_with_compiled(
    rows: &[RequestRow],
    compiled: &[&cache::CompiledAgyRoot],
    select_agg: impl Fn(&cache::CompiledAgyRoot) -> Option<&cache::CompiledTotalsAgg>,
    weekly_reset_at_ms: Option<i64>,
    generated_at_ms: i64,
) -> Option<ActivityRangeSummary> {
    let started_at_ms = weekly_reset_at_ms.filter(|s| *s <= generated_at_ms)?;
    let weekly_rows: Vec<RequestRow> = rows
        .iter()
        .filter(|row| row.timestamp >= started_at_ms && row.timestamp <= generated_at_ms)
        .cloned()
        .collect();
    let weekly_turns = aggregate_requests(weekly_rows, false);
    let mut acc = TotalsAccumulator::default();
    for root in compiled {
        if let Some(agg) = select_agg(root) {
            acc.add_compiled(agg);
        }
    }
    acc.add_turns(&weekly_turns, |_| true);
    Some(ActivityRangeSummary {
        started_at_ms,
        totals: acc.finish(),
    })
}

fn compile_totals_from_turns(
    turns: &[TurnRow],
    include: impl Fn(&RequestRow) -> bool,
) -> cache::CompiledTotalsAgg {
    let mut tokens = TokenBreakdown::default();
    let mut cost_usd = 0.0;
    let mut token_costs = OptionalTokenCostAccumulator::default();
    let mut turn_count = 0usize;
    let mut generated_tokens = 0.0;
    let mut model_duration_ms = 0.0;
    let mut first_token_total_ms = 0.0;
    let mut first_token_sample_count = 0usize;
    let mut has_session = false;
    for turn in turns {
        let mut included_turn = false;
        for request in turn.contributions.iter().filter(|request| include(request)) {
            tokens.add_assign(&request.tokens);
            cost_usd = add_cost(cost_usd, request.cost);
            token_costs.add(request.token_costs.as_ref());
            has_session = true;
            if let Some(metrics) = request.generation_metrics.measured() {
                generated_tokens += metrics.generated_tokens as f64;
                model_duration_ms += metrics.duration_ms as f64;
            }
            included_turn = true;
        }
        if included_turn {
            turn_count = turn_count.saturating_add(1);
            if include(&turn.anchor) {
                if let Some(time_to_first_token_ms) = turn
                    .anchor
                    .time_to_first_token_ms
                    .filter(|duration| *duration >= 0)
                {
                    first_token_total_ms += time_to_first_token_ms as f64;
                    first_token_sample_count = first_token_sample_count.saturating_add(1);
                }
            }
        }
    }
    cache::CompiledTotalsAgg {
        tokens,
        cost_usd,
        token_costs_complete: token_costs.complete_costs(),
        saw_request: token_costs.saw_request,
        generated_tokens: generated_tokens as i64,
        model_duration_ms: model_duration_ms as i64,
        first_token_total_ms,
        first_token_sample_count,
        turn_count,
        has_session,
    }
}

fn compile_weekly_for_root(
    rows: &[RequestRow],
    weekly_reset_at_ms: Option<i64>,
    generated_at_ms: i64,
) -> Option<cache::CompiledTotalsAgg> {
    let started_at_ms = weekly_reset_at_ms.filter(|s| *s <= generated_at_ms)?;
    let filtered: Vec<RequestRow> = rows
        .iter()
        .filter(|r| r.timestamp >= started_at_ms && r.timestamp <= generated_at_ms)
        .cloned()
        .collect();
    if filtered.is_empty() {
        return None;
    }
    let turns = aggregate_requests(filtered, false);
    let agg = compile_totals_from_turns(&turns, |_| true);
    agg.has_session.then_some(agg)
}

fn compile_days_from_turns(
    turns: &[TurnRow],
    first_day: NaiveDate,
    today: NaiveDate,
) -> Vec<cache::CompiledDayAgg> {
    let mut daily: BTreeMap<NaiveDate, DailyAccumulator<'_>> = BTreeMap::new();
    for (turn_idx, turn) in turns.iter().enumerate() {
        for request in &turn.contributions {
            let entry = daily.entry(request.date).or_default();
            entry.tokens.add_assign(&request.tokens);
            entry.cost = add_cost(entry.cost, request.cost);
            entry.token_costs.add(request.token_costs.as_ref());
            if let Some(metrics) = request.generation_metrics.measured() {
                entry.generated_tokens += metrics.generated_tokens as f64;
                entry.model_duration_ms += metrics.duration_ms as f64;
            }
            entry.turn_indices.insert(turn_idx);

            let model = entry
                .models
                .entry((
                    request.source.as_str(),
                    request.provider.as_str(),
                    request.model.as_str(),
                ))
                .or_default();
            model.tokens.add_assign(&request.tokens);
            model.cost = add_cost(model.cost, request.cost);
            model.turn_indices.insert(turn_idx);
        }
        if let Some(time_to_first_token_ms) = turn
            .anchor
            .time_to_first_token_ms
            .filter(|duration| *duration >= 0)
        {
            let entry = daily.entry(turn.anchor.date).or_default();
            entry.first_token_total_ms += time_to_first_token_ms as f64;
            entry.first_token_sample_count = entry.first_token_sample_count.saturating_add(1);
        }
    }

    daily
        .into_iter()
        .filter(|&(date, _)| date >= first_day && date <= today)
        .map(|(date, value)| {
            let models = value
                .models
                .into_iter()
                .map(|((_, provider, model), usage)| cache::CompiledModelAgg {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    tokens: usage.tokens,
                    cost_usd: usage.cost,
                    turn_count: usage.turn_indices.len(),
                })
                .collect();
            cache::CompiledDayAgg {
                date,
                tokens: value.tokens,
                cost_usd: value.cost,
                token_costs_complete: value.token_costs.complete_costs(),
                saw_request: value.token_costs.saw_request,
                generated_tokens: value.generated_tokens as i64,
                model_duration_ms: value.model_duration_ms as i64,
                first_token_total_ms: value.first_token_total_ms,
                first_token_sample_count: value.first_token_sample_count,
                turn_count: value.turn_indices.len(),
                models,
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn compile_agy_root_from_turns(
    meta: &antigravity::AgyRootGroupMeta,
    turns: &[TurnRow],
    weekly_rows: &[RequestRow],
    mixed_rows: &[RequestRow],
    acct_weekly_by_id: &HashMap<&str, Option<i64>>,
    session_titles: &SessionTitleMap,
    max_timestamp_ms: i64,
    min_ledger_last_seen_ms: Option<i64>,
    single_account_id: Option<String>,
    unpriced_models: Vec<String>,
    first_day: NaiveDate,
    today: NaiveDate,
    top_weekly_reset: Option<i64>,
    platform_weekly_reset: Option<i64>,
    account_weekly_reset: Option<i64>,
    generated_at_ms: i64,
) -> cache::CompiledAgyRoot {
    let days = compile_days_from_turns(turns, first_day, today);
    let range_totals =
        compile_totals_from_turns(turns, |r| r.date >= first_day && r.date <= today);
    let today_totals_raw = compile_totals_from_turns(turns, |r| r.date == today);
    let today_totals = today_totals_raw.has_session.then_some(today_totals_raw);
    let today_session = if today_totals.is_some() {
        let mut today_turns: Vec<TurnRow> = Vec::new();
        for turn in turns {
            let today_contribs: Vec<RequestRow> = turn
                .contributions
                .iter()
                .filter(|r| r.date == today)
                .cloned()
                .collect();
            if !today_contribs.is_empty() {
                today_turns.push(TurnRow {
                    id: turn.id.clone(),
                    anchor: turn.anchor.clone(),
                    contributions: today_contribs,
                });
            }
        }
        if today_turns.is_empty() {
            None
        } else {
            Some(build_single_today_session(
                "antigravity".to_string(),
                meta.root_id.clone(),
                today_turns,
                session_titles,
            ))
        }
    } else {
        None
    };

    let codex_top_weekly = compile_weekly_for_root(weekly_rows, top_weekly_reset, generated_at_ms);
    let platform_weekly =
        compile_weekly_for_root(weekly_rows, platform_weekly_reset, generated_at_ms);
    let account_weekly = if single_account_id.is_some() {
        if account_weekly_reset == platform_weekly_reset {
            platform_weekly.clone()
        } else {
            compile_weekly_for_root(weekly_rows, account_weekly_reset, generated_at_ms)
        }
    } else {
        None
    };

    let mut account_slices = Vec::new();
    if !mixed_rows.is_empty() {
        let mut by_acct: BTreeMap<&str, Vec<RequestRow>> = BTreeMap::new();
        for row in mixed_rows {
            if let Some(acct_id) = row.account_id.as_deref() {
                by_acct.entry(acct_id).or_default().push(row.clone());
            }
        }
        for (acct_id, acct_rows) in by_acct {
            let acct_reset = acct_weekly_by_id.get(acct_id).copied().flatten();
            let acct_weekly = compile_weekly_for_root(&acct_rows, acct_reset, generated_at_ms);
            let acct_turns = aggregate_requests(acct_rows, false);
            let acct_days = compile_days_from_turns(&acct_turns, first_day, today);
            let acct_range =
                compile_totals_from_turns(&acct_turns, |r| r.date >= first_day && r.date <= today);
            let acct_today_raw = compile_totals_from_turns(&acct_turns, |r| r.date == today);
            account_slices.push(cache::CompiledAccountSlice {
                account_id: acct_id.to_string(),
                days: acct_days,
                range_totals: acct_range,
                today_totals: acct_today_raw.has_session.then_some(acct_today_raw),
                account_weekly: acct_weekly,
            });
        }
    }

    cache::CompiledAgyRoot {
        root_id: meta.root_id.clone(),
        member_stamps: meta.member_stamps.clone(),
        lineage_sig: meta.lineage_sig,
        max_timestamp_ms,
        min_ledger_last_seen_ms,
        single_account_id,
        unpriced_models,
        days,
        range_totals,
        today_totals,
        today_session,
        codex_top_weekly,
        platform_weekly,
        account_weekly,
        account_slices,
    }
}

fn compute_weekly_since_reset(
    rows: &[RequestRow],
    weekly_reset_at_ms: Option<i64>,
    generated_at_ms: i64,
) -> Option<ActivityRangeSummary> {
    compute_weekly_since_reset_with_compiled(rows, &[], |_| None, weekly_reset_at_ms, generated_at_ms)
}

fn summarize_turns(
    turns: &[TurnRow],
    today: NaiveDate,
    first_day: NaiveDate,
    day_count: usize,
) -> Result<(ActivityTotals, ActivityTotals, Vec<DailySummary>), String> {
    summarize_turns_with_views(turns, &[], today, first_day, day_count)
}

fn summarize_turns_with_compiled<'a>(
    turns: &'a [TurnRow],
    compiled: &[&'a cache::CompiledAgyRoot],
    today: NaiveDate,
    first_day: NaiveDate,
    day_count: usize,
) -> Result<(ActivityTotals, ActivityTotals, Vec<DailySummary>), String> {
    let views: Vec<CompiledView<'a>> = compiled
        .iter()
        .map(|root| CompiledView {
            days: &root.days,
            range_totals: &root.range_totals,
            today_totals: root.today_totals.as_ref(),
            weekly: None,
        })
        .collect();
    summarize_turns_with_views(turns, &views, today, first_day, day_count)
}

fn summarize_turns_with_views<'a>(
    turns: &'a [TurnRow],
    views: &[CompiledView<'a>],
    today: NaiveDate,
    first_day: NaiveDate,
    day_count: usize,
) -> Result<(ActivityTotals, ActivityTotals, Vec<DailySummary>), String> {
    let mut daily: BTreeMap<NaiveDate, DailyAccumulator<'a>> = BTreeMap::new();
    for view in views {
        for day in view.days {
            let entry = daily.entry(day.date).or_default();
            entry.tokens.add_assign(&day.tokens);
            entry.cost = add_cost(entry.cost, day.cost_usd);
            entry
                .token_costs
                .add_agg(day.saw_request, day.token_costs_complete.as_ref());
            entry.generated_tokens += day.generated_tokens as f64;
            entry.model_duration_ms += day.model_duration_ms as f64;
            entry.first_token_total_ms += day.first_token_total_ms;
            entry.first_token_sample_count = entry
                .first_token_sample_count
                .saturating_add(day.first_token_sample_count);
            entry.extra_turn_count = entry.extra_turn_count.saturating_add(day.turn_count);
            if day.turn_count > 0 {
                entry.extra_session_count = entry.extra_session_count.saturating_add(1);
            }
            for m in &day.models {
                let model = entry
                    .models
                    .entry(("antigravity", m.provider.as_str(), m.model.as_str()))
                    .or_default();
                model.tokens.add_assign(&m.tokens);
                model.cost = add_cost(model.cost, m.cost_usd);
                model.extra_turn_count = model.extra_turn_count.saturating_add(m.turn_count);
                if m.turn_count > 0 {
                    model.extra_session_count = model.extra_session_count.saturating_add(1);
                }
            }
        }
    }

    for (turn_idx, turn) in turns.iter().enumerate() {
        for request in &turn.contributions {
            let entry = daily.entry(request.date).or_default();
            entry.tokens.add_assign(&request.tokens);
            entry.cost = add_cost(entry.cost, request.cost);
            entry.token_costs.add(request.token_costs.as_ref());
            if let Some(metrics) = request.generation_metrics.measured() {
                entry.generated_tokens += metrics.generated_tokens as f64;
                entry.model_duration_ms += metrics.duration_ms as f64;
            }
            entry.turn_indices.insert(turn_idx);
            entry
                .session_ids
                .insert((request.source.as_str(), request.session_id.as_str()));

            let model = entry
                .models
                .entry((
                    request.source.as_str(),
                    request.provider.as_str(),
                    request.model.as_str(),
                ))
                .or_default();
            model.tokens.add_assign(&request.tokens);
            model.cost = add_cost(model.cost, request.cost);
            model.turn_indices.insert(turn_idx);
            model
                .session_ids
                .insert((request.source.as_str(), request.session_id.as_str()));
        }
        if let Some(time_to_first_token_ms) = turn
            .anchor
            .time_to_first_token_ms
            .filter(|duration| *duration >= 0)
        {
            let entry = daily.entry(turn.anchor.date).or_default();
            entry.first_token_total_ms += time_to_first_token_ms as f64;
            entry.first_token_sample_count = entry.first_token_sample_count.saturating_add(1);
        }
    }

    let mut today_acc = TotalsAccumulator::default();
    let mut range_acc = TotalsAccumulator::default();
    for view in views {
        if let Some(today_agg) = view.today_totals {
            today_acc.add_compiled(today_agg);
        }
        range_acc.add_compiled(view.range_totals);
    }
    today_acc.add_turns(turns, |request| request.date == today);
    range_acc.add_turns(turns, |request| {
        request.date >= first_day && request.date <= today
    });
    let today_totals = today_acc.finish();
    let range_totals = range_acc.finish();

    let mut days = Vec::with_capacity(day_count);
    for offset in 0..day_count {
        let date = first_day
            .checked_add_days(Days::new(offset as u64))
            .ok_or_else(|| "day range is too large".to_string())?;
        let entry = daily.get(&date);
        let mut models = entry
            .map(|value| {
                value
                    .models
                    .iter()
                    .map(|(&(platform, provider, model), usage)| DailyModelSummary {
                        platform: platform.to_string(),
                        model: model.to_string(),
                        provider: provider.to_string(),
                        tokens: usage.tokens.clone(),
                        cost_usd: usage.cost,
                        request_count: usage
                            .turn_indices
                            .len()
                            .saturating_add(usage.extra_turn_count),
                        session_count: usage
                            .session_ids
                            .len()
                            .saturating_add(usage.extra_session_count),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        models.sort_by(|left, right| {
            right
                .tokens
                .total()
                .cmp(&left.tokens.total())
                .then_with(|| right.cost_usd.total_cmp(&left.cost_usd))
                .then_with(|| left.provider.cmp(&right.provider))
                .then_with(|| left.model.cmp(&right.model))
        });
        days.push(DailySummary {
            date: usage::format_naive_date(date),
            tokens: entry.map(|value| value.tokens.clone()).unwrap_or_default(),
            cost_usd: entry.map(|value| value.cost).unwrap_or(0.0),
            generation_metrics: entry.and_then(|value| {
                GenerationMetrics {
                    generated_tokens: value.generated_tokens as i64,
                    duration_ms: value.model_duration_ms as i64,
                }
                .measured()
            }),
            average_generation_tokens_per_second: entry.and_then(|value| {
                (value.generated_tokens > 0.0 && value.model_duration_ms > 0.0)
                    .then_some(value.generated_tokens * 1_000.0 / value.model_duration_ms)
            }),
            average_time_to_first_token_ms: entry.and_then(|value| {
                (value.first_token_sample_count > 0)
                    .then_some(value.first_token_total_ms / value.first_token_sample_count as f64)
            }),
            first_token_sample_count: entry
                .map(|value| value.first_token_sample_count)
                .unwrap_or(0),
            request_count: entry
                .map(|value| {
                    value
                        .turn_indices
                        .len()
                        .saturating_add(value.extra_turn_count)
                })
                .unwrap_or(0),
            session_count: entry
                .map(|value| {
                    value
                        .session_ids
                        .len()
                        .saturating_add(value.extra_session_count)
                })
                .unwrap_or(0),
            models,
        });
    }

    Ok((today_totals, range_totals, days))
}

fn filter_rows_for_window(
    rows: &[RequestRow],
    first_day: NaiveDate,
    weekly_reset_at_ms: Option<i64>,
) -> Vec<RequestRow> {
    rows.iter()
        .filter(|row| {
            row.date >= first_day || weekly_reset_at_ms.is_some_and(|s| row.timestamp >= s)
        })
        .cloned()
        .collect()
}

fn build_empty_days(first_day: NaiveDate, day_count: usize) -> Result<Vec<DailySummary>, String> {
    let mut days = Vec::with_capacity(day_count);
    for offset in 0..day_count {
        let date = first_day
            .checked_add_days(Days::new(offset as u64))
            .ok_or_else(|| "day range is too large".to_string())?;
        days.push(DailySummary {
            date: usage::format_naive_date(date),
            tokens: TokenBreakdown::default(),
            cost_usd: 0.0,
            generation_metrics: None,
            average_generation_tokens_per_second: None,
            average_time_to_first_token_ms: None,
            first_token_sample_count: 0,
            request_count: 0,
            session_count: 0,
            models: Vec::new(),
        });
    }
    Ok(days)
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot_from_rows(
    rows: Vec<RequestRow>,
    today: NaiveDate,
    first_day: NaiveDate,
    generated_at_ms: i64,
    timezone: String,
    day_count: usize,
    session_titles: &SessionTitleMap,
    weekly_reset_at_ms: Option<i64>,
    include_sessions: bool,
    empty_days: &[DailySummary],
) -> Result<ActivitySnapshot, String> {
    if rows.is_empty() {
        let weekly_since_reset = weekly_reset_at_ms
            .filter(|started_at_ms| *started_at_ms <= generated_at_ms)
            .map(|started_at_ms| ActivityRangeSummary {
                started_at_ms,
                totals: ActivityTotals::default(),
            });
        return Ok(ActivitySnapshot {
            schema_version: SCHEMA_VERSION,
            generated_at_ms,
            timezone,
            today: ActivityTotals::default(),
            range_totals: Some(ActivityTotals::default()),
            weekly_since_reset,
            sessions: Vec::new(),
            days: empty_days.to_vec(),
            sources: Vec::new(),
            memory_usage: None,
            pricing_catalog: None,
        });
    }

    let weekly_since_reset =
        compute_weekly_since_reset(&rows, weekly_reset_at_ms, generated_at_ms);
    let turns = aggregate_requests(rows, include_sessions);
    let (today_totals, range_totals, days) =
        summarize_turns(&turns, today, first_day, day_count)?;
    let sessions = if include_sessions {
        build_today_sessions(turns, today, session_titles)
    } else {
        Vec::new()
    };

    Ok(ActivitySnapshot {
        schema_version: SCHEMA_VERSION,
        generated_at_ms,
        timezone,
        today: today_totals,
        range_totals: Some(range_totals),
        weekly_since_reset,
        sessions,
        days,
        sources: Vec::new(),
        memory_usage: None,
        pricing_catalog: None,
    })
}

fn request_row_fast(
    message: UnifiedMessage,
    account: Option<(String, String)>,
    model_group_cache: &mut HashMap<String, String>,
    model_effort_cache: &mut HashMap<String, Option<String>>,
) -> Option<RequestRow> {
    let date = usage::parse_ymd_fast(&message.date)?;
    let tokens = TokenBreakdown::from_unified(&message.tokens);
    let cost = valid_cost(message.cost);
    if tokens.total() == 0 && cost == 0.0 {
        return None;
    }

    let (account_id, account_label) = account
        .map(|(id, label)| (Some(id), Some(label)))
        .unwrap_or((None, None));
    let model = if let Some(cached) = model_group_cache.get(&message.model_id) {
        cached.clone()
    } else {
        let grouped = normalize_model_for_grouping(&message.model_id);
        model_group_cache.insert(message.model_id.clone(), grouped.clone());
        grouped
    };
    let reasoning_effort = message
        .reasoning_effort
        .as_deref()
        .and_then(usage::normalize_reasoning_effort)
        .or_else(|| {
            if let Some(cached) = model_effort_cache.get(&message.model_id) {
                cached.clone()
            } else {
                let parsed = usage::reasoning_effort_from_model(&message.model_id);
                model_effort_cache.insert(message.model_id.clone(), parsed.clone());
                parsed
            }
        });
    let physical_session_id = physical_session_id(&message);
    // Codex and Claude can continue a user session in another transcript.
    // Their parsers determine subagent status from explicit lineage.
    let is_subagent = message.is_subagent
        || (!matches!(message.client.as_str(), "codex" | "claude")
            && physical_session_id != message.session_id);
    let request_start_timestamp = message
        .duration_ms
        .filter(|duration| *duration > 0)
        .map(|duration| message.timestamp.saturating_sub(duration));
    let model_duration_ms = if tokens.output.saturating_add(tokens.reasoning) > 0 {
        message.model_duration_ms.filter(|duration| *duration > 0)
    } else {
        Some(0)
    };
    let prompt_tokens = message.resolved_prompt_tokens();
    let context_window = message.context_window.filter(|window| *window > 0);
    let system_tokens = message.system_tokens.filter(|tokens| *tokens >= 0);
    let session_context = message.session_context;

    let generation_metrics = model_duration_ms
        .filter(|duration| *duration > 0)
        .map(|duration_ms| GenerationMetrics {
            generated_tokens: tokens.output.max(0).saturating_add(tokens.reasoning.max(0)),
            duration_ms,
        })
        .unwrap_or_default();
    Some(RequestRow {
        date,
        timestamp: message.timestamp,
        source: message.client,
        provider: message.provider_id,
        model,
        reasoning_effort,
        session_id: message.session_id,
        physical_session_id,
        is_subagent,
        workspace_path: nonempty(message.workspace_key),
        workspace_label: nonempty(message.workspace_label),
        agent: nonempty(message.agent),
        account_id,
        account_label,
        session_path: nonempty(message.session_path),
        prompt_preview: message.content_preview,
        output_preview: message.output_preview,
        tokens,
        cost,
        token_costs: message.token_costs,
        cost_source: message.cost_source.into(),
        service_tier: message.service_tier.into(),
        duration_ms: message.duration_ms,
        model_duration_ms,
        generation_metrics,
        time_to_first_token_ms: message
            .time_to_first_token_ms
            .filter(|duration| *duration >= 0),
        request_start_timestamp,
        request_end_timestamp: message.timestamp,
        is_turn_start: message.is_turn_start,
        prompt_tokens,
        context_window,
        system_tokens,
        session_context,
    })
}

fn physical_session_id(message: &UnifiedMessage) -> String {
    if let Some(physical_session_id) = message
        .physical_session_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        return physical_session_id.to_string();
    }

    message
        .session_path
        .as_deref()
        .and_then(|path| Path::new(path).file_stem())
        .and_then(|stem| stem.to_str())
        .unwrap_or(&message.session_id)
        .to_string()
}

fn aggregate_requests(mut rows: Vec<RequestRow>, build_turn_ids: bool) -> Vec<TurnRow> {
    rows.sort_by(|left, right| {
        left.source
            .cmp(&right.source)
            .then_with(|| left.session_id.cmp(&right.session_id))
            .then_with(|| left.timestamp.cmp(&right.timestamp))
            .then_with(|| left.is_subagent.cmp(&right.is_subagent))
            .then_with(|| {
                let left_starts = left.prompt_preview.is_some() || left.is_turn_start;
                let right_starts = right.prompt_preview.is_some() || right.is_turn_start;
                right_starts.cmp(&left_starts)
            })
            .then_with(|| left.physical_session_id.cmp(&right.physical_session_id))
            .then_with(|| left.provider.cmp(&right.provider))
            .then_with(|| left.model.cmp(&right.model))
            .then_with(|| left.agent.cmp(&right.agent))
            .then_with(|| left.date.cmp(&right.date))
    });

    let mut turns: Vec<TurnRow> = Vec::with_capacity(rows.len() / 4 + 16);
    // Active (turn_index, contribution_index) entries within the current
    // `(source, session_id)` group. Typically 1-3 items; matching by borrowed
    // field comparisons avoids cloning 9 strings per row.
    let mut active_entries: Vec<(usize, usize)> = Vec::with_capacity(8);
    let mut current_group: Option<(String, String)> = None;
    let mut current_root_turn = None;
    let mut turn_occurrences: HashMap<String, usize> = HashMap::new();

    for row in rows {
        let same_group = current_group
            .as_ref()
            .is_some_and(|(s, id)| s == &row.source && id == &row.session_id);
        if !same_group {
            current_group = Some((row.source.clone(), row.session_id.clone()));
            current_root_turn = None;
            active_entries.clear();
        }

        let starts_request = row.prompt_preview.is_some() || row.is_turn_start;
        let starts_root_turn = !row.is_subagent && starts_request;

        if starts_root_turn {
            // A new root prompt cuts every active main-thread stream, including
            // streams using a different model. Existing child requests stay
            // attached to the turn in which they started even if their final
            // token event lands after this boundary.
            active_entries.retain(|&(turn_index, contribution_index)| {
                turns[turn_index].contributions[contribution_index].is_subagent
            });

            let turn_index = push_turn(
                &mut turns,
                &mut turn_occurrences,
                row.clone(),
                build_turn_ids,
            );
            turns[turn_index].contributions.push(row);
            upsert_active_entry(&mut active_entries, &turns, turn_index, 0);
            current_root_turn = Some(turn_index);
            continue;
        }

        if !starts_request {
            if let Some((turn_index, contribution_index)) = active_entries
                .iter()
                .copied()
                .find(|&(t, c)| turns[t].contributions[c].same_request_key(&row))
            {
                merge_request(
                    &mut turns[turn_index].contributions[contribution_index],
                    row,
                );
                continue;
            }
        }

        let turn_index = current_root_turn.unwrap_or_else(|| {
            let index = push_turn(
                &mut turns,
                &mut turn_occurrences,
                row.clone(),
                build_turn_ids,
            );
            if !row.is_subagent {
                current_root_turn = Some(index);
            }
            index
        });
        let contribution_index = turns[turn_index].contributions.len();
        turns[turn_index].contributions.push(row);
        upsert_active_entry(&mut active_entries, &turns, turn_index, contribution_index);
    }

    turns
}

fn upsert_active_entry(
    active_entries: &mut Vec<(usize, usize)>,
    turns: &[TurnRow],
    turn_index: usize,
    contribution_index: usize,
) {
    let target = &turns[turn_index].contributions[contribution_index];
    if let Some(slot) = active_entries
        .iter_mut()
        .find(|&&mut (t, c)| turns[t].contributions[c].same_request_key(target))
    {
        *slot = (turn_index, contribution_index);
    } else {
        active_entries.push((turn_index, contribution_index));
    }
}

fn push_turn(
    turns: &mut Vec<TurnRow>,
    occurrences: &mut HashMap<String, usize>,
    anchor: RequestRow,
    build_turn_id: bool,
) -> usize {
    let id = if build_turn_id {
        let base_id = turn_base_id(&anchor);
        let occurrence = occurrences.entry(base_id.clone()).or_default();
        let id = format!("{base_id}|{occurrence}");
        *occurrence = occurrence.saturating_add(1);
        id
    } else {
        String::new()
    };
    let index = turns.len();
    turns.push(TurnRow {
        id,
        anchor,
        contributions: Vec::new(),
    });
    index
}

fn merge_request(target: &mut RequestRow, row: RequestRow) {
    target.generation_metrics.generated_tokens = target.generation_metrics.generated_tokens
        .saturating_add(row.generation_metrics.generated_tokens);
    target.generation_metrics.duration_ms = target.generation_metrics.duration_ms
        .saturating_add(row.generation_metrics.duration_ms);
    // Occupancy describes one request, not a sum: a turn keeps whichever
    // contributing request ran last, so its reading matches the context the
    // model actually saw at the end of the turn. Decide ownership before the
    // end-timestamp merge below overwrites the target's value.
    let row_is_latest = row.request_end_timestamp >= target.request_end_timestamp;
    if row_is_latest {
        target.prompt_tokens = row.prompt_tokens;
        target.context_window = row.context_window.or(target.context_window);
        target.system_tokens = row.system_tokens;
    } else if target.context_window.is_none() {
        target.context_window = row.context_window;
    }
    if target.reasoning_effort != row.reasoning_effort {
        target.reasoning_effort = None;
    }
    target.tokens.add_assign(&row.tokens);
    target.cost = add_cost(target.cost, row.cost);
    target.token_costs = merge_token_costs(target.token_costs, row.token_costs);
    target.cost_source = merge_cost_source(target.cost_source, row.cost_source);
    target.service_tier = merge_service_tier(target.service_tier, row.service_tier);
    target.duration_ms = match (target.duration_ms, row.duration_ms) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    };
    target.model_duration_ms = match (target.model_duration_ms, row.model_duration_ms) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        _ => None,
    };
    if target.time_to_first_token_ms.is_none() {
        target.time_to_first_token_ms = row.time_to_first_token_ms;
    }
    target.request_start_timestamp =
        match (target.request_start_timestamp, row.request_start_timestamp) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        };
    target.request_end_timestamp = target
        .request_end_timestamp
        .max(row.request_end_timestamp)
        .max(row.timestamp);
    target.duration_ms =
        request_wall_duration(target.request_start_timestamp, target.request_end_timestamp)
            .or(target.duration_ms);
    target.is_turn_start |= row.is_turn_start;
    if target.prompt_preview.is_none() {
        target.prompt_preview = row.prompt_preview;
    }
    if row.output_preview.is_some() {
        target.output_preview = row.output_preview;
    }
    if target.workspace_label.is_none() {
        target.workspace_label = row.workspace_label;
    }
    if target.workspace_path.is_none() {
        target.workspace_path = row.workspace_path;
    }
    if target.session_path.is_none() {
        target.session_path = row.session_path;
    }
    match (&target.account_id, row.account_id) {
        (None, Some(acct_id)) => {
            target.account_id = Some(acct_id);
            target.account_label = row.account_label;
        }
        (Some(existing), Some(acct_id)) if existing != &acct_id => {
            target.account_id = Some("mixed".to_string());
            target.account_label = Some("多账号".to_string());
        }
        _ => {}
    }
}

fn merge_token_costs(
    left: Option<TokenCostBreakdown>,
    right: Option<TokenCostBreakdown>,
) -> Option<TokenCostBreakdown> {
    match (left, right) {
        (Some(mut left), Some(right)) => {
            left.add_assign(&right);
            Some(left)
        }
        _ => None,
    }
}

fn build_today_sessions(
    turns: Vec<TurnRow>,
    today: NaiveDate,
    session_titles: &SessionTitleMap,
) -> Vec<SessionSummary> {
    let mut grouped: HashMap<(String, String), Vec<TurnRow>> = HashMap::new();
    for mut turn in turns {
        turn.contributions.retain(|row| row.date == today);
        if turn.contributions.is_empty() {
            continue;
        }
        grouped
            .entry((
                turn.anchor.source.clone(),
                turn.anchor.session_id.clone(),
            ))
            .or_default()
            .push(turn);
    }

    let mut sessions = Vec::with_capacity(grouped.len());
    for ((platform, session_id), session_turns) in grouped {
        sessions.push(build_single_today_session(
            platform,
            session_id,
            session_turns,
            session_titles,
        ));
    }

    sessions.sort_by(|left, right| {
        right
            .ended_at_ms
            .cmp(&left.ended_at_ms)
            .then_with(|| left.platform.cmp(&right.platform))
            .then_with(|| left.id.cmp(&right.id))
    });
    sessions
}

fn build_single_today_session(
    platform: String,
    session_id: String,
    session_turns: Vec<TurnRow>,
    session_titles: &SessionTitleMap,
) -> SessionSummary {
    let rows = session_turns
        .iter()
        .flat_map(|turn| turn.contributions.iter())
        .collect::<Vec<_>>();

    let workspace_label = rows
        .iter()
        .filter(|row| !row.is_subagent)
        .find_map(|row| row.workspace_label.clone())
        .or_else(|| rows.iter().find_map(|row| row.workspace_label.clone()));
    let workspace_path = rows
        .iter()
        .filter(|row| !row.is_subagent)
        .find_map(|row| row.workspace_path.clone())
        .or_else(|| rows.iter().find_map(|row| row.workspace_path.clone()));
    let started_at_ms = rows
        .iter()
        .map(|row| row.started_at_ms())
        .min()
        .unwrap_or(0);
    let ended_at_ms = rows
        .iter()
        .map(|row| row.request_end_timestamp)
        .max()
        .unwrap_or(0);
    let mut tokens = TokenBreakdown::default();
    let mut cost_usd = 0.0;
    let mut models = BTreeSet::new();
    let mut session_account: Option<(String, Option<String>)> = None;
    for row in &rows {
        tokens.add_assign(&row.tokens);
        cost_usd = add_cost(cost_usd, row.cost);
        models.insert(row.model.clone());
        if let Some(acct_id) = row.account_id.as_deref() {
            match &session_account {
                None => {
                    session_account = Some((acct_id.to_string(), row.account_label.clone()));
                }
                Some((existing_id, _)) if existing_id != acct_id => {
                    session_account = Some(("mixed".to_string(), Some("多账号".to_string())));
                }
                _ => {}
            }
        }
    }
    let (session_account_id, session_account_label) = match session_account {
        Some((acct_id, acct_label)) if acct_id == "mixed" => (
            Some(acct_id),
            Some(acct_label.unwrap_or_else(|| "多账号".to_string())),
        ),
        Some((acct_id, acct_label)) => (Some(acct_id), acct_label),
        None => (None, None),
    };

    let mut occurrences: HashMap<String, usize> = HashMap::new();
    let context = rows
        .iter()
        .filter(|row| !row.is_subagent)
        .max_by_key(|row| row.request_end_timestamp)
        .and_then(|row| row.session_context.clone().or_else(|| occupancy_for(row)));
    let mut request_summaries = session_turns
        .into_iter()
        .map(|turn| turn_summary(turn, &mut occurrences))
        .collect::<Vec<_>>();
    request_summaries.sort_by(|left, right| {
        right
            .ended_at_ms
            .cmp(&left.ended_at_ms)
            .then_with(|| right.started_at_ms.cmp(&left.started_at_ms))
    });

    SessionSummary {
        title: session_titles
            .get(&(platform.clone(), session_id.clone()))
            .cloned(),
        id: session_id,
        platform,
        workspace_path,
        workspace_label,
        started_at_ms,
        ended_at_ms,
        tokens,
        cost_usd,
        models: models.into_iter().collect(),
        requests: request_summaries,
        account_id: session_account_id,
        account_label: session_account_label,
        context,
    }
}

fn turn_summary(turn: TurnRow, occurrences: &mut HashMap<String, usize>) -> RequestSummary {
    let mut rows = turn.contributions;
    rows.sort_by(|left, right| {
        left.is_subagent
            .cmp(&right.is_subagent)
            .then_with(|| left.started_at_ms().cmp(&right.started_at_ms()))
            .then_with(|| left.request_end_timestamp.cmp(&right.request_end_timestamp))
            .then_with(|| left.physical_session_id.cmp(&right.physical_session_id))
    });

    let root_output = rows
        .iter()
        .filter(|row| !row.is_subagent)
        .filter_map(|row| {
            row.output_preview
                .as_ref()
                .map(|output| (row.request_end_timestamp, output.clone()))
        })
        .max_by_key(|(timestamp, _)| *timestamp)
        .map(|(_, output)| output);
    let fallback_output = rows
        .iter()
        .filter_map(|row| {
            row.output_preview
                .as_ref()
                .map(|output| (row.request_end_timestamp, output.clone()))
        })
        .max_by_key(|(timestamp, _)| *timestamp)
        .map(|(_, output)| output);
    let root_workspace = rows
        .iter()
        .filter(|row| !row.is_subagent)
        .find_map(|row| row.workspace_label.clone());
    let root_workspace_path = rows
        .iter()
        .filter(|row| !row.is_subagent)
        .find_map(|row| row.workspace_path.clone());
    let root_session_path = rows
        .iter()
        .filter(|row| !row.is_subagent)
        .find_map(|row| row.session_path.clone());

    let mut aggregate = rows[0].clone();
    for row in rows.iter().skip(1).cloned() {
        merge_request(&mut aggregate, row);
    }
    aggregate.session_id.clone_from(&turn.anchor.session_id);
    aggregate
        .physical_session_id
        .clone_from(&turn.anchor.physical_session_id);
    aggregate.is_subagent = false;
    aggregate.agent = None;
    aggregate.model.clone_from(&turn.anchor.model);
    aggregate.provider.clone_from(&turn.anchor.provider);
    aggregate.workspace_path = turn
        .anchor
        .workspace_path
        .clone()
        .or(root_workspace_path);
    aggregate.workspace_label = turn.anchor.workspace_label.clone().or(root_workspace);
    aggregate.session_path = turn.anchor.session_path.clone().or(root_session_path);
    aggregate
        .prompt_preview
        .clone_from(&turn.anchor.prompt_preview);
    aggregate.output_preview = if turn.anchor.is_subagent {
        root_output.or(fallback_output)
    } else {
        root_output
    };
    aggregate.time_to_first_token_ms = turn.anchor.time_to_first_token_ms;

    let contributions = rows
        .into_iter()
        .map(|row| request_summary(row, occurrences, Vec::new()))
        .collect();
    request_summary_with_id(aggregate, turn.id, contributions)
}

fn request_summary(
    row: RequestRow,
    occurrences: &mut HashMap<String, usize>,
    contributions: Vec<RequestSummary>,
) -> RequestSummary {
    let base_id = request_base_id(&row);
    let occurrence = occurrences.entry(base_id.clone()).or_default();
    let id = format!("{base_id}|{occurrence}");
    *occurrence = occurrence.saturating_add(1);
    request_summary_with_id(row, id, contributions)
}

fn request_summary_with_id(
    row: RequestRow,
    id: String,
    contributions: Vec<RequestSummary>,
) -> RequestSummary {
    let started_at_ms = row.started_at_ms();
    // Computed before the struct literal, which moves `row`'s owned fields.
    let context = occupancy_for(&row);
    RequestSummary {
        id,
        platform: row.source,
        session_id: row.session_id,
        physical_session_id: row.physical_session_id,
        is_subagent: row.is_subagent,
        agent: row.agent,
        model: row.model,
        reasoning_effort: row.reasoning_effort,
        provider: row.provider,
        started_at_ms,
        ended_at_ms: row.request_end_timestamp,
        duration_ms: row.duration_ms,
        model_duration_ms: row.model_duration_ms,
        generation_metrics: row.generation_metrics.measured(),
        time_to_first_token_ms: row.time_to_first_token_ms,
        tokens: row.tokens,
        cost_usd: row.cost,
        cost_source: row.cost_source,
        service_tier: row.service_tier,
        session_path: row.session_path,
        prompt_preview: row.prompt_preview,
        output_preview: row.output_preview,
        account_id: row.account_id,
        account_label: row.account_label,
        context,
        contributions,
    }
}

/// Builds the occupancy reading for one aggregated request row.
///
/// `context_window` is resolved by the caller when the log recorded none, so a
/// row with no window simply has no capacity to divide by.
fn occupancy_for(row: &RequestRow) -> Option<ContextOccupancy> {
    (row.prompt_tokens > 0).then(|| {
        ContextOccupancy::new(row.prompt_tokens, row.context_window, row.system_tokens)
    })
}

fn request_base_id(row: &RequestRow) -> String {
    let mut id = String::from("request");
    for component in [
        row.date.format("%Y-%m-%d").to_string(),
        row.source.clone(),
        row.session_id.clone(),
        row.physical_session_id.clone(),
        row.provider.clone(),
        row.model.clone(),
        row.agent.clone().unwrap_or_default(),
        row.timestamp.to_string(),
    ] {
        id.push('|');
        id.push_str(&component.len().to_string());
        id.push(':');
        id.push_str(&component);
    }
    id
}

fn turn_base_id(row: &RequestRow) -> String {
    let mut id = String::from("turn");
    for component in [
        row.date.format("%Y-%m-%d").to_string(),
        row.source.clone(),
        row.session_id.clone(),
        row.physical_session_id.clone(),
        row.timestamp.to_string(),
    ] {
        id.push('|');
        id.push_str(&component.len().to_string());
        id.push(':');
        id.push_str(&component);
    }
    id
}

fn request_wall_duration(start_timestamp: Option<i64>, end_timestamp: i64) -> Option<i64> {
    let duration = end_timestamp.saturating_sub(start_timestamp?);
    (duration > 0).then_some(duration)
}

fn merge_cost_source(left: ActivityCostSource, right: ActivityCostSource) -> ActivityCostSource {
    if left == right {
        return left;
    }
    match (left, right) {
        (ActivityCostSource::Unknown, value) | (value, ActivityCostSource::Unknown) => value,
        _ => ActivityCostSource::Unknown,
    }
}

fn merge_service_tier(
    left: ActivityServiceTier,
    right: ActivityServiceTier,
) -> ActivityServiceTier {
    match (left, right) {
        (ActivityServiceTier::Mixed, _) | (_, ActivityServiceTier::Mixed) => {
            ActivityServiceTier::Mixed
        }
        (ActivityServiceTier::Unknown, tier) | (tier, ActivityServiceTier::Unknown) => tier,
        (left, right) if left == right => left,
        _ => ActivityServiceTier::Mixed,
    }
}

fn valid_cost(cost: f64) -> f64 {
    if cost.is_finite() && cost >= 0.0 {
        cost
    } else {
        0.0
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

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod account_ledger_tests {
    use super::*;

    fn agy_message(
        session_id: &str,
        step_idx: usize,
        timestamp: i64,
        date: &str,
        input: i64,
        output: i64,
    ) -> UnifiedMessage {
        let mut msg = UnifiedMessage::new_with_agent(
            "antigravity",
            "gemini-2.5-pro",
            "google",
            session_id,
            timestamp,
            crate::usage::TokenBreakdown {
                input,
                output,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            0.05,
            None,
        );
        msg.date = date.to_string();
        msg.dedup_key = Some(format!("antigravity:{session_id}:{step_idx}"));
        msg.is_turn_start = true;
        msg
    }

    #[test]
    fn preserves_request_level_account_ownership_across_switches_and_aggregates_per_account() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 28).unwrap();
        let now_ms = 1_795_860_000_000_i64;
        let reset_end_a = now_ms + 3 * 86_400_000;
        let reset_end_b = now_ms + 5 * 86_400_000;

        let profiles_a = AntigravityProfiles {
            version: 1,
            active_account_id: Some("agy_acct_a".into()),
            accounts: vec![AntigravityProfileEntry {
                account_id: "agy_acct_a".into(),
                account_label: "al***@gmail.com".into(),
                is_active: true,
                last_seen_at_ms: now_ms - 10_000,
                quota: Some(AntigravityProfileQuota {
                    weekly: Some(AntigravityProfileWindow {
                        window_minutes: Some(10_080),
                        resets_at_ms: Some(reset_end_a),
                    }),
                }),
            }],
        };

        let m1 = agy_message("conv-1", 1, now_ms - 60_000, "2026-11-27", 400, 100);
        let m2 = agy_message("conv-shared", 1, now_ms - 30_000, "2026-11-28", 700, 300);

        let mut ledger = AntigravityMessageLedger::default();
        let (ctx_a, dirty_initial) = attribute_antigravity_messages(
            &[m1.clone(), m2.clone()],
            &profiles_a,
            &mut ledger,
            None,
            now_ms - 20_000,
        );
        assert!(dirty_initial);
        assert_eq!(ctx_a.active_account_id.as_deref(), Some("agy_acct_a"));

        // Re-running without new messages must not mark ledger dirty.
        let (_, dirty_repeat) = attribute_antigravity_messages(
            &[m1.clone(), m2.clone()],
            &profiles_a,
            &mut ledger,
            None,
            now_ms - 15_000,
        );
        assert!(!dirty_repeat);

        // Switch active account to B and run new requests (one in shared session, one in new session).
        let profiles_b = AntigravityProfiles {
            version: 1,
            active_account_id: Some("agy_acct_b".into()),
            accounts: vec![
                AntigravityProfileEntry {
                    account_id: "agy_acct_b".into(),
                    account_label: "bo***@gmail.com".into(),
                    is_active: true,
                    last_seen_at_ms: now_ms,
                    quota: Some(AntigravityProfileQuota {
                        weekly: Some(AntigravityProfileWindow {
                            window_minutes: Some(10_080),
                            resets_at_ms: Some(reset_end_b),
                        }),
                    }),
                },
                profiles_a.accounts[0].clone(),
            ],
        };
        let m3 = agy_message("conv-shared", 2, now_ms - 5_000, "2026-11-28", 1_200, 300);
        let m4 = agy_message("conv-b-only", 1, now_ms - 1_000, "2026-11-28", 2_000, 500);
        let all_msgs = vec![m1, m2, m3, m4];

        let (ctx_b, dirty_after_switch) =
            attribute_antigravity_messages(&all_msgs, &profiles_b, &mut ledger, None, now_ms);
        assert!(dirty_after_switch);
        assert_eq!(ledger.messages["antigravity:conv-1:1"], "agy_acct_a");
        assert_eq!(ledger.messages["antigravity:conv-shared:1"], "agy_acct_a");
        assert_eq!(ledger.messages["antigravity:conv-shared:2"], "agy_acct_b");
        assert_eq!(ledger.messages["antigravity:conv-b-only:1"], "agy_acct_b");

        let snap = build_snapshot_with_antigravity_accounts(
            all_msgs,
            today,
            now_ms,
            "UTC".into(),
            7,
            &HashMap::new(),
            &HashMap::new(),
            None,
            Some(&ctx_b),
        )
        .unwrap();

        let agy_source = snap
            .sources
            .iter()
            .find(|s| s.platform == "antigravity")
            .unwrap();
        assert_eq!(agy_source.active_account_id.as_deref(), Some("agy_acct_b"));
        assert_eq!(agy_source.today.tokens.total(), 5_000);
        assert_eq!(agy_source.accounts.len(), 2);

        let acct_b = &agy_source.accounts[0];
        assert_eq!(acct_b.account_id, "agy_acct_b");
        assert_eq!(acct_b.account_label, "bo***@gmail.com");
        assert_eq!(acct_b.today.tokens.total(), 4_000);
        assert_eq!(
            acct_b
                .days
                .iter()
                .find(|d| d.date == "2026-11-28")
                .unwrap()
                .tokens
                .total(),
            4_000
        );
        assert_eq!(
            acct_b.weekly_since_reset.as_ref().unwrap().started_at_ms,
            reset_end_b - 10_080 * 60_000
        );

        let acct_a = &agy_source.accounts[1];
        assert_eq!(acct_a.account_id, "agy_acct_a");
        assert_eq!(acct_a.account_label, "al***@gmail.com");
        assert_eq!(acct_a.today.tokens.total(), 1_000);
        assert_eq!(
            acct_a
                .days
                .iter()
                .find(|d| d.date == "2026-11-27")
                .unwrap()
                .tokens
                .total(),
            500
        );
        assert_eq!(
            acct_a.weekly_since_reset.as_ref().unwrap().started_at_ms,
            reset_end_a - 10_080 * 60_000
        );

        let shared_session = snap
            .sessions
            .iter()
            .find(|s| s.id == "conv-shared")
            .unwrap();
        assert_eq!(shared_session.account_id.as_deref(), Some("mixed"));
        assert_eq!(shared_session.account_label.as_deref(), Some("多账号"));
        assert_eq!(shared_session.requests.len(), 2);

        let b_session = snap
            .sessions
            .iter()
            .find(|s| s.id == "conv-b-only")
            .unwrap();
        assert_eq!(b_session.account_id.as_deref(), Some("agy_acct_b"));
        assert_eq!(b_session.account_label.as_deref(), Some("bo***@gmail.com"));
    }
}
