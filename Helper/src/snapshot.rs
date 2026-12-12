//! Reusable in-process snapshot engine shared by `tokenbar-helper` CLI and
//! long-lived hosts such as `tokenbar-windows`.

use std::collections::{BTreeSet, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{Datelike, Days, NaiveDate, Utc};
use serde::Deserialize;

use crate::antigravity::{
    parse_local_antigravity_incremental, LocalParseOptions as AntigravityParseOptions,
};
use crate::cache::{
    default_cache_path, serialize_compact_ledger_json, CachedLedgerFile, CompactLedger,
    CompiledAgyCache, CompiledAgyRoot, CompiledEnvKey, FileStamp, HotLedgerEntry, SnapshotCache,
};
use crate::claude::{parse_local_claude_cached, LocalParseOptions as ClaudeParseOptions};
use crate::codex::{
    load_codex_session_titles_cached, parse_local_codex_cached,
    LocalParseOptions as CodexParseOptions,
};
use crate::grok::{parse_local_grok_cached, LocalParseOptions as GrokParseOptions};
use crate::memory::load_usage_snapshot;
use crate::opencode::{parse_local_opencode_cached, LocalParseOptions as OpenCodeParseOptions};
use crate::openrouter::{self, Catalog, CatalogLoad, CatalogStatus};
use crate::pi::{
    parse_local_pi_cached, price_message as price_pi_message, LocalParseOptions as PiParseOptions,
};
use crate::pricing::{AnthropicPricing, CodexPricing, GooglePricing};
use crate::usage::{BillingBasis, CostSource, StatisticsTimeZone, UnifiedMessage};
use crate::with::{parse_local_with_cached, LocalParseOptions as WithParseOptions};
use crate::workbuddy::{parse_local_workbuddy_cached, LocalParseOptions as WorkBuddyParseOptions};
use crate::{
    attribute_antigravity_messages_dynamic_on_ledger, attribute_antigravity_messages_hot_fast,
    attribute_antigravity_messages_indexed, build_snapshot_with_compiled_agy,
    compute_antigravity_account_specs, load_antigravity_ledger, load_antigravity_profiles,
    normalize_codex_reasoning_usage, ActivitySnapshot, CompactAntigravityAccounts,
    IncrementalAgyInput, SessionTitleMap, LEDGER_TOUCH_INTERVAL_MS,
};

const DEFAULT_DAYS: usize = 30;
const OPENROUTER_DAY_MS: i64 = 86_400_000;

/// Optional per-platform root directory overrides.
///
/// When a field is `Some`, it takes precedence over environment variables and
/// `home_dir`, allowing in-process multi-threaded callers to avoid mutating
/// process-global environment variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlatformRoots {
    pub codex_home: Option<PathBuf>,
    pub claude_home: Option<PathBuf>,
    pub grok_home: Option<PathBuf>,
    pub antigravity_home: Option<PathBuf>,
}

/// Parameters for generating one local activity snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRequest {
    pub days: usize,
    pub end_date: Option<NaiveDate>,
    pub home_dir: Option<PathBuf>,
    pub platform_roots: PlatformRoots,
    pub statistics_time_zone: StatisticsTimeZone,
    pub weekly_reset_ms: Option<i64>,
    pub claude_weekly_reset_ms: Option<i64>,
    pub grok_weekly_reset_ms: Option<i64>,
    pub antigravity_weekly_reset_ms: Option<i64>,
    pub antigravity_profiles: Option<PathBuf>,
    pub antigravity_ledger: Option<PathBuf>,
    pub openai_pricing_markdown: Option<PathBuf>,
    pub codex_speed_markdown: Option<PathBuf>,
    pub anthropic_pricing_markdown: Option<PathBuf>,
    pub openrouter_pricing_json: Option<PathBuf>,
    pub memory_database: Option<PathBuf>,
    pub offline_pricing: bool,
    /// Optional explicit persistent incremental cache file path.
    ///
    /// When `None`, the engine uses the per-user default cache path if
    /// `home_dir` is `None`, and disables disk persistence when `home_dir` is
    /// `Some(...)` so isolated tests do not share or pollute production caches.
    pub cache_path: Option<PathBuf>,
}

impl Default for SnapshotRequest {
    fn default() -> Self {
        Self {
            days: DEFAULT_DAYS,
            end_date: None,
            home_dir: None,
            platform_roots: PlatformRoots::default(),
            statistics_time_zone: StatisticsTimeZone::default(),
            weekly_reset_ms: None,
            claude_weekly_reset_ms: None,
            grok_weekly_reset_ms: None,
            antigravity_weekly_reset_ms: None,
            antigravity_profiles: None,
            antigravity_ledger: None,
            openai_pricing_markdown: None,
            codex_speed_markdown: None,
            anthropic_pricing_markdown: None,
            openrouter_pricing_json: None,
            memory_database: None,
            offline_pricing: false,
            cache_path: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CodexAuthConfig {
    auth_mode: Option<String>,
}

struct CachedOpenRouter {
    file_path: PathBuf,
    stamp: FileStamp,
    fetched_at_ms: Option<i64>,
    catalog: Arc<Catalog>,
}

#[derive(Default)]
struct EngineState {
    loaded_disk_path: Option<PathBuf>,
    cache: SnapshotCache,
    openrouter_mem: Option<CachedOpenRouter>,
}

/// Reusable in-process snapshot engine with warm in-memory and optional on-disk
/// incremental caching.
///
/// `SnapshotEngine` is `Send + Sync` and is meant to be held once inside a
/// long-lived host (e.g. `Arc<SnapshotEngine>` in `tokenbar-windows` `AppState`)
/// and invoked inside a blocking worker thread.
#[derive(Default)]
pub struct SnapshotEngine {
    state: Mutex<EngineState>,
}

impl SnapshotEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Generates an `ActivitySnapshot`, reusing warm in-memory and on-disk
    /// per-file caches while dynamically applying current summaries, pricing
    /// catalogs, and account ledgers.
    pub fn generate(&self, request: &SnapshotRequest) -> Result<ActivitySnapshot, String> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        generate_with_state(&mut guard, request)
    }
}

fn resolve_disk_cache_path(request: &SnapshotRequest) -> Option<PathBuf> {
    if let Some(explicit) = request.cache_path.as_ref() {
        return Some(explicit.clone());
    }
    if request.home_dir.is_some() {
        return None;
    }
    default_cache_path()
}

fn generate_with_state(
    state: &mut EngineState,
    request: &SnapshotRequest,
) -> Result<ActivitySnapshot, String> {
    if request.days == 0 {
        return Err("day count must be greater than zero".to_string());
    }

    let disk_cache_path = resolve_disk_cache_path(request);
    if let Some(ref path) = disk_cache_path {
        if state.loaded_disk_path.as_ref() != Some(path) {
            state.cache = SnapshotCache::load_from_path(path).unwrap_or_default();
            state.loaded_disk_path = Some(path.clone());
        }
    }

    let generated_at_ms = Utc::now().timestamp_millis();
    let current_day = request
        .statistics_time_zone
        .date_at_ms(generated_at_ms)
        .ok_or("the current time is outside the supported range")?;
    let today = request.end_date.unwrap_or(current_day);
    if today > current_day {
        return Err("end date must not be in the future".to_string());
    }
    let first_day = today
        .checked_sub_days(Days::new((request.days - 1) as u64))
        .ok_or("day range is too large")?;
    let agy_profiles = request
        .antigravity_profiles
        .as_deref()
        .map(load_antigravity_profiles)
        .unwrap_or_default();
    let scan_first_day = [
        request.weekly_reset_ms,
        request.claude_weekly_reset_ms,
        request.grok_weekly_reset_ms,
        request.antigravity_weekly_reset_ms,
        agy_profiles.earliest_weekly_reset_ms(generated_at_ms),
    ]
    .into_iter()
    .flatten()
    .filter_map(|timestamp| request.statistics_time_zone.date_at_ms(timestamp))
    .fold(first_day, |earliest, reset_day| earliest.min(reset_day));

    // Parsers perform an inexpensive date prefilter before returning timestamped
    // rows. Scan one boundary day on either side, then recompute every row's date
    // below so UTC and local mode stay correct even on Windows where TZ is ignored.
    let parse_first_day = scan_first_day
        .checked_sub_days(Days::new(1))
        .unwrap_or(scan_first_day);
    let parse_last_day = today.checked_add_days(Days::new(1)).unwrap_or(today);
    let since_str = parse_first_day.format("%Y-%m-%d").to_string();
    let until_str = parse_last_day.format("%Y-%m-%d").to_string();

    let home_dir = request
        .home_dir
        .as_ref()
        .map(|path| {
            path.to_str()
                .map(str::to_string)
                .ok_or_else(|| "home directory is not valid UTF-8".to_string())
        })
        .transpose()?;
    let use_env_roots = home_dir.is_none();
    let session_index_path = codex_session_index_path(request);

    let (mut catalog, mut catalog_status, openrouter_sig) =
        load_openrouter_pricing_cached(request, &mut state.openrouter_mem, generated_at_ms);
    let default_billing = codex_default_billing(request);
    let mut pricing = request
        .openai_pricing_markdown
        .as_deref()
        .and_then(|path| CodexPricing::from_official_markdown_file(path, default_billing).ok())
        .unwrap_or_else(|| CodexPricing::with_default_billing(default_billing))
        .with_openrouter_catalog(catalog.clone());
    if let Some(path) = request.codex_speed_markdown.as_deref() {
        pricing = pricing.with_speed_markdown_file(path);
    }
    let mut anthropic_pricing = request
        .anthropic_pricing_markdown
        .as_deref()
        .and_then(|path| AnthropicPricing::from_official_markdown_file(path, today).ok())
        .unwrap_or_else(|| AnthropicPricing::bundled_for_date(today))
        .with_openrouter_catalog(catalog.clone());
    let mut google_pricing = request
        .openrouter_pricing_json
        .as_deref()
        .and_then(|path| GooglePricing::from_openrouter_catalog_file(path, today).ok())
        .unwrap_or_else(|| GooglePricing::bundled_for_date(today))
        .with_openrouter_catalog(catalog.clone());

    let accounts_enabled =
        request.antigravity_profiles.is_some() || request.antigravity_ledger.is_some();
    let (resolved_active_id, base_account_specs) = if accounts_enabled {
        compute_antigravity_account_specs(
            &agy_profiles,
            request.antigravity_weekly_reset_ms,
            generated_at_ms,
        )
    } else {
        (None, Vec::new())
    };
    let has_pre_window_reset = scan_first_day < first_day;
    let current_ledger_path_str = request
        .antigravity_ledger
        .as_deref()
        .map(|p| p.to_string_lossy().into_owned());
    let current_ledger_stamp = request
        .antigravity_ledger
        .as_deref()
        .and_then(FileStamp::from_path);

    let env_key = CompiledEnvKey {
        days: request.days,
        today,
        tz: request.statistics_time_zone,
        codex_weekly_reset_ms: request.weekly_reset_ms,
        claude_weekly_reset_ms: request.claude_weekly_reset_ms,
        grok_weekly_reset_ms: request.grok_weekly_reset_ms,
        antigravity_weekly_reset_ms: request.antigravity_weekly_reset_ms,
        pricing_sig: compute_pricing_sig(request, today, default_billing, openrouter_sig),
        profiles_sig: compute_profiles_sig(
            accounts_enabled,
            resolved_active_id.as_deref(),
            &base_account_specs,
            current_ledger_path_str.as_deref(),
        ),
        openrouter_windows_sig: openrouter_sig,
    };

    let compiled_valid = !has_pre_window_reset
        && state.cache.compiled_agy.as_ref().is_some_and(|c| {
            c.env_key == env_key
                && c.ledger_path == current_ledger_path_str
                && c.ledger_stamp == current_ledger_stamp
                && c.next_ledger_expiry_check_ms
                    .is_none_or(|expiry| generated_at_ms <= expiry)
        });
    if !compiled_valid {
        state.cache.ensure_cold_loaded();
    }
    let cold_loaded_before_parse = state.cache.is_cold_loaded();

    let codex_opts = CodexParseOptions {
        home_dir: home_dir.clone(),
        use_env_roots,
        since: Some(since_str.clone()),
        until: Some(until_str.clone()),
    };
    let claude_opts = ClaudeParseOptions {
        home_dir: home_dir.clone(),
        use_env_roots,
        since: Some(since_str.clone()),
        until: Some(until_str.clone()),
    };
    let grok_opts = GrokParseOptions {
        home_dir: home_dir.clone(),
        use_env_roots,
        since: Some(since_str.clone()),
        until: Some(until_str.clone()),
    };
    let agy_opts = AntigravityParseOptions {
        home_dir: home_dir.clone(),
        use_env_roots,
        since: Some(since_str.clone()),
        until: Some(until_str.clone()),
    };
    let pi_opts = PiParseOptions {
        home_dir: home_dir.clone(),
        use_env_roots,
        since: Some(since_str.clone()),
        until: Some(until_str.clone()),
    };
    let workbuddy_opts = WorkBuddyParseOptions {
        home_dir: home_dir.clone(),
        use_env_roots,
        since: Some(since_str.clone()),
        until: Some(until_str.clone()),
    };
    let with_opts = WithParseOptions {
        home_dir: home_dir.clone(),
        use_env_roots,
        since: Some(since_str.clone()),
        until: Some(until_str.clone()),
    };
    let opencode_opts = OpenCodeParseOptions {
        home_dir,
        use_env_roots,
        since: Some(since_str),
        until: Some(until_str),
    };

    // Split disjoint per-platform cache fields so all 8 platforms run in parallel
    // with zero lock contention and zero duplicate parsing.
    let cache = &mut state.cache;
    let agy_cache = &mut cache.antigravity;
    let agy_compiled_ref = compiled_valid
        .then_some(cache.compiled_agy.as_ref())
        .flatten();
    let codex_cache = &mut cache.codex;
    let claude_cache = &mut cache.claude;
    let grok_cache = &mut cache.grok_files;
    let pi_cache = &mut cache.pi_files;
    let workbuddy_cache = &mut cache.workbuddy_files;
    let with_cache = &mut cache.with_db;
    let opencode_cache = &mut cache.opencode_db;

    let (((codex_res, claude_res), (grok_res, agy_res)), ((pi_res, wb_res), (with_res, oc_res))) =
        rayon::join(
            || {
                rayon::join(
                    || {
                        rayon::join(
                            || {
                                let (mut msgs, upstream_by_physical, mut dirty) =
                                    parse_local_codex_cached(
                                        &codex_opts,
                                        request.platform_roots.codex_home.as_deref(),
                                        &pricing,
                                        codex_cache,
                                    )?;
                                normalize_codex_reasoning_usage(&mut msgs, |message| {
                                    pricing.calculate_token_costs_with_service_tier(
                                        &message.model_id,
                                        &message.tokens,
                                        message.service_tier,
                                        message.billing,
                                    )
                                });
                                let titles = if let Some(path) = session_index_path.as_deref() {
                                    let (map, idx_dirty) = load_codex_session_titles_cached(
                                        &msgs,
                                        path,
                                        &upstream_by_physical,
                                        codex_cache,
                                    );
                                    dirty |= idx_dirty;
                                    map
                                } else {
                                    SessionTitleMap::new()
                                };
                                Ok::<_, String>((msgs, titles, dirty))
                            },
                            || {
                                parse_local_claude_cached(
                                    &claude_opts,
                                    request.platform_roots.claude_home.as_deref(),
                                    &anthropic_pricing,
                                    claude_cache,
                                    true,
                                )
                            },
                        )
                    },
                    || {
                        rayon::join(
                            || {
                                parse_local_grok_cached(
                                    &grok_opts,
                                    request.platform_roots.grok_home.as_deref(),
                                    grok_cache,
                                    true,
                                )
                            },
                            || {
                                parse_local_antigravity_incremental(
                                    &agy_opts,
                                    request.platform_roots.antigravity_home.as_deref(),
                                    &anthropic_pricing,
                                    &google_pricing,
                                    agy_cache,
                                    agy_compiled_ref,
                                    generated_at_ms,
                                    LEDGER_TOUCH_INTERVAL_MS,
                                    cold_loaded_before_parse,
                                    true,
                                )
                            },
                        )
                    },
                )
            },
            || {
                rayon::join(
                    || {
                        rayon::join(
                            || {
                                parse_local_pi_cached(
                                    &pi_opts,
                                    &pricing,
                                    &anthropic_pricing,
                                    &google_pricing,
                                    pi_cache,
                                    true,
                                )
                                .unwrap_or_default()
                            },
                            || parse_local_workbuddy_cached(&workbuddy_opts, workbuddy_cache, true),
                        )
                    },
                    || {
                        rayon::join(
                            || {
                                // With's cache can be locked or mid-migration while the app runs;
                                // a read failure only drops With from this snapshot.
                                parse_local_with_cached(&with_opts, with_cache).unwrap_or_default()
                            },
                            || {
                                parse_local_opencode_cached(&opencode_opts, opencode_cache, true)
                                    .unwrap_or_default()
                            },
                        )
                    },
                )
            },
        );

    let (mut codex_messages, codex_titles, codex_dirty) = codex_res?;
    let (mut claude_messages, claude_titles, claude_dirty) = claude_res?;
    let (grok_messages, grok_titles, grok_dirty) = grok_res?;
    let mut agy_out = agy_res?;
    let (mut pi_messages, pi_titles, pi_dirty) = pi_res;
    let (workbuddy_messages, wb_titles, wb_dirty) = wb_res?;
    let (with_messages, with_dirty) = with_res;
    let (opencode_messages, oc_titles, oc_dirty) = oc_res;

    // If a historical root missed while cold conversations were still unloaded
    // on disk, load the Cold section once and re-run incremental Antigravity.
    if agy_out.needs_cold_load {
        state.cache.ensure_cold_loaded();
        let prev_dirty = agy_out.dirty;
        let prev_cold_dirty = agy_out.cold_dirty;
        let cache = &mut state.cache;
        let compiled_ref = compiled_valid
            .then_some(cache.compiled_agy.as_ref())
            .flatten();
        agy_out = parse_local_antigravity_incremental(
            &agy_opts,
            request.platform_roots.antigravity_home.as_deref(),
            &anthropic_pricing,
            &google_pricing,
            &mut cache.antigravity,
            compiled_ref,
            generated_at_ms,
            LEDGER_TOUCH_INTERVAL_MS,
            true,
            true,
        )?;
        agy_out.dirty |= prev_dirty;
        agy_out.cold_dirty |= prev_cold_dirty;
    }

    let mut antigravity_messages = agy_out.dynamic_messages;
    let mut agy_titles = agy_out.titles;
    let agy_dirty = agy_out.dirty;
    let agy_cold_dirty = agy_out.cold_dirty;
    let mut reused_compiled = agy_out.reused_compiled;
    let mut dynamic_root_meta = agy_out.dynamic_root_meta;
    let mut empty_dbs = agy_out.empty_dbs;

    if codex_dirty
        || claude_dirty
        || grok_dirty
        || agy_dirty
        || pi_dirty
        || wb_dirty
        || with_dirty
        || oc_dirty
    {
        state.cache.dirty = true;
    }
    if agy_cold_dirty {
        state.cache.cold_dirty = true;
    }

    let mut env_key = env_key;
    let mut compiled_valid = compiled_valid;

    if request.openrouter_pricing_json.is_none()
        && !request.offline_pricing
        && catalog_status.status != "updated"
    {
        let mut unpriced_models = collect_unpriced_models(&[
            &codex_messages,
            &claude_messages,
            &antigravity_messages,
            &pi_messages,
        ]);
        if !reused_compiled.is_empty() {
            let mut set: BTreeSet<String> = unpriced_models.into_iter().collect();
            for root in &reused_compiled {
                for m in &root.unpriced_models {
                    set.insert(m.clone());
                }
            }
            unpriced_models = set.into_iter().collect();
        }
        if !unpriced_models.is_empty() {
            if let Some(dir) = openrouter::default_cache_dir() {
                let refreshed = openrouter::refresh_for_unpriced_models(
                    &dir,
                    request.offline_pricing,
                    &unpriced_models,
                );
                if refreshed.status.status == "updated" {
                    let refreshed_arc = refreshed.catalog.map(Arc::new);
                    let mut new_or_sig = 0u64;
                    if let (Some(arc), Some(stamp)) = (
                        refreshed_arc.as_ref(),
                        FileStamp::from_path(&dir.join("openrouter-pricing.json")),
                    ) {
                        let cache_file = dir.join("openrouter-pricing.json");
                        new_or_sig = hash_openrouter_sig(Some(&cache_file), Some(stamp), arc.model_count());
                        state.openrouter_mem = Some(CachedOpenRouter {
                            file_path: cache_file,
                            stamp,
                            fetched_at_ms: refreshed.status.updated_at_ms,
                            catalog: Arc::clone(arc),
                        });
                    }
                    catalog = refreshed_arc;
                    catalog_status = refreshed.status;
                    pricing = pricing.with_openrouter_catalog(catalog.clone());
                    anthropic_pricing = anthropic_pricing.with_openrouter_catalog(catalog.clone());
                    google_pricing = google_pricing.with_openrouter_catalog(catalog.clone());
                    env_key.openrouter_windows_sig = new_or_sig;
                    env_key.pricing_sig =
                        compute_pricing_sig(request, today, default_billing, new_or_sig);
                    reprice_unpriced_messages(
                        &mut codex_messages,
                        &mut claude_messages,
                        &mut antigravity_messages,
                        &mut pi_messages,
                        &pricing,
                        &anthropic_pricing,
                        &google_pricing,
                    );
                    if !reused_compiled.is_empty() {
                        // Online catalog updated: re-parse Antigravity from cached
                        // raw conversations so historical costs pick up new rates.
                        state.cache.ensure_cold_loaded();
                        let fresh_agy = parse_local_antigravity_incremental(
                            &agy_opts,
                            request.platform_roots.antigravity_home.as_deref(),
                            &anthropic_pricing,
                            &google_pricing,
                            &mut state.cache.antigravity,
                            None,
                            generated_at_ms,
                            LEDGER_TOUCH_INTERVAL_MS,
                            true,
                            true,
                        )?;
                        antigravity_messages = fresh_agy.dynamic_messages;
                        agy_titles = fresh_agy.titles;
                        if fresh_agy.dirty {
                            state.cache.dirty = true;
                        }
                        if fresh_agy.cold_dirty {
                            state.cache.cold_dirty = true;
                        }
                        reused_compiled = Vec::new();
                        dynamic_root_meta = fresh_agy.dynamic_root_meta;
                        empty_dbs = fresh_agy.empty_dbs;
                        compiled_valid = false;
                    }
                }
            }
        }
    }

    let mut session_titles = codex_titles;
    session_titles.extend(claude_titles);
    session_titles.extend(grok_titles);
    session_titles.extend(agy_titles);
    session_titles.extend(pi_titles);
    session_titles.extend(wb_titles);
    session_titles.extend(oc_titles);

    let total_len = codex_messages.len()
        + claude_messages.len()
        + grok_messages.len()
        + antigravity_messages.len()
        + workbuddy_messages.len()
        + with_messages.len()
        + opencode_messages.len()
        + pi_messages.len();
    let mut messages = Vec::with_capacity(total_len);
    messages.extend(codex_messages);
    messages.extend(claude_messages);
    messages.extend(grok_messages);
    messages.extend(antigravity_messages);
    messages.extend(workbuddy_messages);
    messages.extend(with_messages);
    messages.extend(opencode_messages);
    messages.extend(pi_messages);
    request
        .statistics_time_zone
        .normalize_message_dates(&mut messages);

    let timezone = request.statistics_time_zone.snapshot_name();
    let mut weekly_resets = HashMap::new();
    if let Some(timestamp) = request.weekly_reset_ms {
        weekly_resets.insert("codex".to_string(), timestamp);
    }
    if let Some(timestamp) = request.claude_weekly_reset_ms {
        weekly_resets.insert("claude".to_string(), timestamp);
    }
    if let Some(timestamp) = request.grok_weekly_reset_ms {
        weekly_resets.insert("grok".to_string(), timestamp);
    }
    if let Some(timestamp) = request.antigravity_weekly_reset_ms {
        weekly_resets.insert("antigravity".to_string(), timestamp);
    }

    let (antigravity_account_ctx, final_ledger_stamp, next_expiry_ms) = if accounts_enabled {
        let (ctx, stamp, next_exp) = attribute_antigravity_with_cache(
            request.antigravity_ledger.as_deref(),
            &messages,
            &agy_profiles,
            request.antigravity_weekly_reset_ms,
            generated_at_ms,
            &mut state.cache,
            compiled_valid,
            &reused_compiled,
        );
        (Some(ctx), stamp, next_exp)
    } else {
        (None, current_ledger_stamp, None)
    };

    let inc_out = build_snapshot_with_compiled_agy(
        messages,
        today,
        generated_at_ms,
        timezone,
        request.days,
        &session_titles,
        &weekly_resets,
        catalog.as_deref(),
        antigravity_account_ctx.as_ref(),
        IncrementalAgyInput {
            reused_compiled: &reused_compiled,
            dynamic_root_meta: &dynamic_root_meta,
            compile_eligible_roots: !has_pre_window_reset,
            accounts_enabled,
        },
    )?;
    let mut snapshot = inc_out.snapshot;

    // Update `compiled_agy` cache only when roots were promoted, environment
    // changed, ledger stamp moved, or hot ledger entries changed. Keep
    // `dirty = false` on pure cache hits so zero disk writes occur.
    if !has_pre_window_reset {
        let newly_promoted = !inc_out.newly_compiled_roots.is_empty();
        let needs_update = !compiled_valid
            || newly_promoted
            || state.cache.compiled_agy.as_ref().is_none_or(|prev| {
                prev.ledger_stamp != final_ledger_stamp
                    || prev.empty_dbs != empty_dbs
                    || prev.roots.len() != reused_compiled.len()
                    || !hot_ledger_eq(&prev.hot_ledger, &inc_out.hot_ledger_entries)
            });
        if needs_update {
            let mut all_roots = reused_compiled;
            all_roots.extend(inc_out.newly_compiled_roots);
            all_roots.sort_by(|a, b| a.root_id.cmp(&b.root_id));
            let mut static_used_account_ids: Vec<String> = Vec::new();
            for root in &all_roots {
                if let Some(ref id) = root.single_account_id {
                    static_used_account_ids.push(id.clone());
                }
                for slice in &root.account_slices {
                    static_used_account_ids.push(slice.account_id.clone());
                }
            }
            static_used_account_ids.sort();
            static_used_account_ids.dedup();

            let next_compiled = CompiledAgyCache {
                env_key,
                ledger_path: current_ledger_path_str,
                ledger_stamp: final_ledger_stamp,
                next_ledger_expiry_check_ms: next_expiry_ms,
                static_used_account_ids,
                empty_dbs,
                roots: all_roots,
                hot_ledger: inc_out.hot_ledger_entries,
            };
            let cold_membership_changed = !compiled_valid
                || state.cache.compiled_agy.as_ref().is_none_or(|prev| {
                    prev.cold_db_paths() != next_compiled.cold_db_paths()
                });
            state.cache.compiled_agy = Some(next_compiled);
            state.cache.dirty = true;
            if cold_membership_changed {
                state.cache.cold_dirty = true;
            }
        }
    } else if state.cache.compiled_agy.is_some() {
        state.cache.compiled_agy = None;
        state.cache.dirty = true;
        state.cache.cold_dirty = true;
    }

    if let Some(database_path) = request.memory_database.as_deref() {
        snapshot.memory_usage =
            load_usage_snapshot(database_path, today, generated_at_ms, request.days)?;
    }

    snapshot.pricing_catalog = Some(catalog_status);

    if let Some(ref path) = disk_cache_path {
        if let Err(err) = state.cache.save_to_path(path) {
            eprintln!("[tokenbar-helper] warning: {err}");
        }
    }

    Ok(snapshot)
}

fn hot_ledger_eq(left: &[HotLedgerEntry], right: &[HotLedgerEntry]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter().zip(right.iter()).all(|(a, b)| {
        a.key == b.key && a.account_id == b.account_id && a.last_seen_ms == b.last_seen_ms
    })
}

fn fnv_u64(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^ 0xff
}

fn fnv_opt_path_stamp(mut h: u64, path: Option<&Path>) -> u64 {
    match path {
        Some(p) => {
            h = fnv_u64(h, b"1");
            h = fnv_u64(h, p.to_string_lossy().as_bytes());
            if let Some(s) = FileStamp::from_path(p) {
                h = fnv_u64(h, &s.len.to_le_bytes());
                h = fnv_u64(h, &s.mtime_secs.to_le_bytes());
                h = fnv_u64(h, &s.mtime_nanos.to_le_bytes());
            } else {
                h = fnv_u64(h, b"missing");
            }
            h
        }
        None => fnv_u64(h, b"0"),
    }
}

fn hash_openrouter_sig(path: Option<&Path>, stamp: Option<FileStamp>, model_count: usize) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    if let Some(p) = path {
        h = fnv_u64(h, p.to_string_lossy().as_bytes());
    }
    if let Some(s) = stamp {
        h = fnv_u64(h, &s.len.to_le_bytes());
        h = fnv_u64(h, &s.mtime_secs.to_le_bytes());
        h = fnv_u64(h, &s.mtime_nanos.to_le_bytes());
    }
    fnv_u64(h, &(model_count as u64).to_le_bytes())
}

fn compute_pricing_sig(
    request: &SnapshotRequest,
    today: NaiveDate,
    default_billing: BillingBasis,
    openrouter_sig: u64,
) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    h = fnv_u64(h, &today.year().to_le_bytes());
    h = fnv_u64(h, &[today.month() as u8, today.day() as u8]);
    let billing_tag = match default_billing {
        BillingBasis::ChatGptIncluded => 1u8,
        BillingBasis::ChatGptCredits => 2u8,
        BillingBasis::Api => 3u8,
    };
    h = fnv_u64(h, &[billing_tag]);
    h = fnv_opt_path_stamp(h, request.openai_pricing_markdown.as_deref());
    h = fnv_opt_path_stamp(h, request.codex_speed_markdown.as_deref());
    h = fnv_opt_path_stamp(h, request.anthropic_pricing_markdown.as_deref());
    h = fnv_opt_path_stamp(h, request.openrouter_pricing_json.as_deref());
    fnv_u64(h, &openrouter_sig.to_le_bytes())
}

fn compute_profiles_sig(
    accounts_enabled: bool,
    active_id: Option<&str>,
    specs: &[crate::AntigravityAccountSpec],
    ledger_path: Option<&str>,
) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    h = fnv_u64(h, &[u8::from(accounts_enabled)]);
    if let Some(id) = active_id {
        h = fnv_u64(h, id.as_bytes());
    }
    if let Some(p) = ledger_path {
        h = fnv_u64(h, p.as_bytes());
    }
    h = fnv_u64(h, &(specs.len() as u64).to_le_bytes());
    for spec in specs {
        h = fnv_u64(h, spec.account_id.as_bytes());
        h = fnv_u64(h, spec.account_label.as_bytes());
        if let Some(ms) = spec.weekly_reset_at_ms {
            h = fnv_u64(h, b"1");
            h = fnv_u64(h, &ms.to_le_bytes());
        } else {
            h = fnv_u64(h, b"0");
        }
    }
    h
}

#[allow(clippy::too_many_arguments)]
fn attribute_antigravity_with_cache(
    ledger_path: Option<&Path>,
    messages: &[UnifiedMessage],
    profiles: &crate::AntigravityProfiles,
    fallback_active_weekly_reset_ms: Option<i64>,
    now_ms: i64,
    cache: &mut SnapshotCache,
    compiled_valid: bool,
    reused_compiled: &[Arc<CompiledAgyRoot>],
) -> (CompactAntigravityAccounts, Option<FileStamp>, Option<i64>) {
    let Some(path) = ledger_path else {
        let mut ephemeral = CompactLedger::default();
        let (ctx, _) = attribute_antigravity_messages_indexed(
            messages,
            profiles,
            &mut ephemeral,
            fallback_active_weekly_reset_ms,
            now_ms,
        );
        return (ctx, None, None);
    };

    let path_key = path.to_string_lossy();
    let current_stamp = FileStamp::from_path(path);

    // Zero-ledger-load hot path: when compiled roots cover historical sessions
    // and every dynamic Antigravity message hits `hot_ledger` within the 7-day
    // touch interval, avoid loading the Ledger section altogether.
    if compiled_valid {
        if let Some(compiled) = cache.compiled_agy.as_ref() {
            if compiled.ledger_stamp == current_stamp {
                if let Some(ctx) = attribute_antigravity_messages_hot_fast(
                    messages,
                    profiles,
                    &compiled.hot_ledger,
                    &compiled.static_used_account_ids,
                    fallback_active_weekly_reset_ms,
                    now_ms,
                    compiled.next_ledger_expiry_check_ms,
                ) {
                    return (ctx, current_stamp, compiled.next_ledger_expiry_check_ms);
                }
            }
        }
    }

    cache.ensure_ledger_loaded();
    let cache_hit = current_stamp.is_some_and(|stamp| {
        cache
            .agy_ledger
            .as_ref()
            .is_some_and(|cached| cached.path == path_key && cached.stamp == stamp)
    });

    if !cache_hit {
        let raw_ledger = load_antigravity_ledger(path);
        let compact = CompactLedger::from_ledger(&raw_ledger);
        if let Some(stamp) = current_stamp {
            cache.agy_ledger = Some(CachedLedgerFile {
                path: path_key.as_ref().to_string(),
                stamp,
                ledger: compact,
            });
            cache.ledger_dirty = true;
        } else {
            cache.agy_ledger = Some(CachedLedgerFile {
                path: path_key.as_ref().to_string(),
                stamp: FileStamp::default(),
                ledger: compact,
            });
        }
    }

    // Incremental dynamic-only attribution when historical roots were reused
    // and no unseen ledger key can expire at `now_ms`.
    let can_use_dynamic_on_ledger = compiled_valid
        && !reused_compiled.is_empty()
        && cache.compiled_agy.as_ref().is_some_and(|c| {
            c.ledger_stamp == current_stamp
                && c.next_ledger_expiry_check_ms
                    .is_none_or(|expiry| now_ms <= expiry)
        });

    let (ctx, ledger_dirty, next_expiry) = if can_use_dynamic_on_ledger {
        let compiled_meta = cache.compiled_agy.as_ref().unwrap();
        let static_used = compiled_meta.static_used_account_ids.clone();
        let prev_expiry = compiled_meta.next_ledger_expiry_check_ms;
        let entry = cache
            .agy_ledger
            .as_mut()
            .expect("ledger cache initialized above");
        let (ctx, dirty) = attribute_antigravity_messages_dynamic_on_ledger(
            messages,
            profiles,
            &mut entry.ledger,
            &static_used,
            fallback_active_weekly_reset_ms,
            now_ms,
            prev_expiry,
        );
        (ctx, dirty, prev_expiry)
    } else {
        let entry = cache
            .agy_ledger
            .as_mut()
            .expect("ledger cache initialized above");
        let (ctx, dirty) = attribute_antigravity_messages_indexed(
            messages,
            profiles,
            &mut entry.ledger,
            fallback_active_weekly_reset_ms,
            now_ms,
        );
        let next_exp = ctx.next_ledger_expiry_check_ms;
        (ctx, dirty, next_exp)
    };

    let mut final_stamp = current_stamp;
    if ledger_dirty {
        let entry = cache
            .agy_ledger
            .as_mut()
            .expect("ledger cache initialized above");
        match save_compact_ledger(path, &entry.ledger) {
            Ok(()) => {
                if let Some(new_stamp) = FileStamp::from_path(path) {
                    entry.stamp = new_stamp;
                    final_stamp = Some(new_stamp);
                    cache.ledger_dirty = true;
                }
            }
            Err(err) => {
                eprintln!("[tokenbar-helper] warning: {err}");
            }
        }
    } else if current_stamp.is_none() {
        cache.agy_ledger = None;
    }
    (ctx, final_stamp, next_expiry)
}

fn save_compact_ledger(path: &Path, ledger: &CompactLedger) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("could not create ledger directory: {err}"))?;
    }
    let payload = serialize_compact_ledger_json(ledger)?;
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&temp, payload)
        .map_err(|err| format!("could not write temporary antigravity ledger: {err}"))?;
    if let Err(err) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not persist antigravity ledger: {err}"));
    }
    Ok(())
}

fn load_openrouter_pricing_cached(
    request: &SnapshotRequest,
    mem: &mut Option<CachedOpenRouter>,
    now_ms: i64,
) -> (Option<Arc<Catalog>>, CatalogStatus, u64) {
    if let Some(path) = &request.openrouter_pricing_json {
        if let Some(stamp) = FileStamp::from_path(path) {
            if let Some(cached) = mem.as_ref() {
                if cached.file_path == *path && cached.stamp == stamp {
                    let count = cached.catalog.model_count();
                    let status = CatalogStatus {
                        source: "openrouter".into(),
                        updated_at_ms: None,
                        model_count: count,
                        status: "file".into(),
                    };
                    return (
                        Some(Arc::clone(&cached.catalog)),
                        status,
                        hash_openrouter_sig(Some(path), Some(stamp), count),
                    );
                }
            }
            let catalog = (stamp.len <= 16 * 1024 * 1024)
                .then(|| std::fs::read(path).ok())
                .flatten()
                .and_then(|bytes| Catalog::from_json(&bytes).ok())
                .map(Arc::new);
            if let Some(ref arc) = catalog {
                *mem = Some(CachedOpenRouter {
                    file_path: path.clone(),
                    stamp,
                    fetched_at_ms: None,
                    catalog: Arc::clone(arc),
                });
            }
            let count = catalog.as_ref().map_or(0, |c| c.model_count());
            let status = CatalogStatus {
                source: if catalog.is_some() {
                    "openrouter"
                } else {
                    "bundled"
                }
                .into(),
                updated_at_ms: None,
                model_count: count,
                status: "file".into(),
            };
            return (
                catalog,
                status,
                hash_openrouter_sig(Some(path), Some(stamp), count),
            );
        }
        return (
            None,
            CatalogStatus {
                source: "bundled".into(),
                updated_at_ms: None,
                model_count: 0,
                status: "file".into(),
            },
            hash_openrouter_sig(Some(path), None, 0),
        );
    }

    let Some(dir) = openrouter::default_cache_dir() else {
        return (
            None,
            CatalogStatus {
                source: "bundled".into(),
                updated_at_ms: None,
                model_count: 0,
                status: "cache-unavailable".into(),
            },
            hash_openrouter_sig(None, None, 0),
        );
    };

    let cache_file = dir.join("openrouter-pricing.json");
    if let (Some(cached), Some(stamp)) = (mem.as_ref(), FileStamp::from_path(&cache_file)) {
        if cached.file_path == cache_file && cached.stamp == stamp {
            if let Some(fetched_at_ms) = cached.fetched_at_ms {
                let count = cached.catalog.model_count();
                let sig = hash_openrouter_sig(Some(&cache_file), Some(stamp), count);
                if request.offline_pricing {
                    return (
                        Some(Arc::clone(&cached.catalog)),
                        CatalogStatus {
                            source: "openrouter".into(),
                            updated_at_ms: Some(fetched_at_ms),
                            model_count: count,
                            status: "offline".into(),
                        },
                        sig,
                    );
                }
                if now_ms - fetched_at_ms < OPENROUTER_DAY_MS {
                    return (
                        Some(Arc::clone(&cached.catalog)),
                        CatalogStatus {
                            source: "openrouter".into(),
                            updated_at_ms: Some(fetched_at_ms),
                            model_count: count,
                            status: "cached".into(),
                        },
                        sig,
                    );
                }
            }
        }
    }

    let CatalogLoad { catalog, status } = openrouter::refresh(&dir, request.offline_pricing);
    let catalog_arc = catalog.map(Arc::new);
    let stamp = FileStamp::from_path(&cache_file);
    let count = catalog_arc.as_ref().map_or(0, |c| c.model_count());
    let sig = hash_openrouter_sig(Some(&cache_file), stamp, count);
    if let (Some(arc), Some(st)) = (catalog_arc.as_ref(), stamp) {
        *mem = Some(CachedOpenRouter {
            file_path: cache_file,
            stamp: st,
            fetched_at_ms: status.updated_at_ms,
            catalog: Arc::clone(arc),
        });
    }
    (catalog_arc, status, sig)
}

fn collect_unpriced_models(groups: &[&[UnifiedMessage]]) -> Vec<String> {
    let mut models = BTreeSet::new();
    for group in groups {
        for message in *group {
            if message.cost_source == CostSource::Unknown && message.tokens.total() > 0 {
                let model = message.model_id.trim().to_ascii_lowercase();
                if !model.is_empty() {
                    models.insert(model);
                }
            }
        }
    }
    models.into_iter().collect()
}

fn reprice_unpriced_messages(
    codex_messages: &mut [UnifiedMessage],
    claude_messages: &mut [UnifiedMessage],
    antigravity_messages: &mut [UnifiedMessage],
    pi_messages: &mut [UnifiedMessage],
    codex_pricing: &CodexPricing,
    anthropic_pricing: &AnthropicPricing,
    google_pricing: &GooglePricing,
) {
    for message in codex_messages {
        if message.cost_source != CostSource::Unknown {
            continue;
        }
        if let Some(costs) = codex_pricing.calculate_token_costs_with_service_tier(
            &message.model_id,
            &message.tokens,
            message.service_tier,
            message.billing,
        ) {
            message.cost = costs.total();
            message.token_costs = Some(costs);
            message.cost_source = CostSource::Estimated;
        }
    }
    for message in claude_messages {
        if message.cost_source != CostSource::Unknown {
            continue;
        }
        if let Some(costs) = anthropic_pricing.calculate_token_costs_with_cache_writes(
            &message.model_id,
            &message.tokens,
            message.cache_write_breakdown.as_ref(),
        ) {
            message.cost = costs.total();
            message.token_costs = Some(costs);
            message.cost_source = CostSource::Estimated;
        }
    }
    for message in antigravity_messages {
        if message.cost_source != CostSource::Unknown {
            continue;
        }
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
    }
    for message in pi_messages {
        price_pi_message(message, codex_pricing, anthropic_pricing, google_pricing);
    }
}

fn codex_session_index_path(request: &SnapshotRequest) -> Option<PathBuf> {
    codex_home_path(request).map(|path| path.join("session_index.jsonl"))
}

fn codex_home_path(request: &SnapshotRequest) -> Option<PathBuf> {
    if let Some(root) = request.platform_roots.codex_home.as_ref() {
        return Some(root.clone());
    }
    if let Some(home_dir) = request.home_dir.as_ref() {
        return Some(home_dir.join(".codex"));
    }
    if let Some(codex_home) = env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(codex_home));
    }
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|home| home.join(".codex"))
}

/// The current Codex sign-in method, used for requests whose session log does
/// not record how they were paid for.
fn codex_default_billing(request: &SnapshotRequest) -> BillingBasis {
    codex_home_path(request)
        .and_then(|path| fs::read(path.join("auth.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<CodexAuthConfig>(&bytes).ok())
        .and_then(|auth| auth.auth_mode)
        .and_then(|mode| billing_for_auth_mode(&mode))
        .unwrap_or_default()
}

fn billing_for_auth_mode(auth_mode: &str) -> Option<BillingBasis> {
    match auth_mode.trim().to_ascii_lowercase().as_str() {
        "chatgpt" => Some(BillingBasis::ChatGptIncluded),
        "api" | "api-key" | "api_key" | "apikey" => Some(BillingBasis::Api),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        attribute_antigravity_messages, attribute_antigravity_messages_compact,
        AntigravityMessageLedger, AntigravityProfileEntry, AntigravityProfiles,
    };

    #[test]
    fn compact_ledger_attribution_matches_btreemap_path() {
        let now_ms = 1_795_860_000_000_i64;
        let profiles = AntigravityProfiles {
            version: 1,
            active_account_id: Some("agy_b".into()),
            accounts: vec![
                AntigravityProfileEntry {
                    account_id: "agy_a".into(),
                    account_label: "a@example.com".into(),
                    is_active: false,
                    last_seen_at_ms: now_ms - 5_000,
                    quota: None,
                },
                AntigravityProfileEntry {
                    account_id: "agy_b".into(),
                    account_label: "b@example.com".into(),
                    is_active: true,
                    last_seen_at_ms: now_ms,
                    quota: None,
                },
            ],
        };
        let mut msg1 = UnifiedMessage::new_with_agent(
            "antigravity",
            "gemini-2.5-pro",
            "google",
            "s1",
            now_ms - 10_000,
            crate::usage::TokenBreakdown {
                input: 100,
                output: 50,
                ..Default::default()
            },
            0.01,
            None,
        );
        msg1.dedup_key = Some("antigravity:s1:1".into());
        let mut msg2 = msg1.clone();
        msg2.dedup_key = Some("antigravity:s2:1".into());
        let messages = vec![msg1, msg2];

        let mut btree_ledger = AntigravityMessageLedger::default();
        btree_ledger
            .messages
            .insert("antigravity:s1:1".into(), "agy_a".into());
        btree_ledger
            .last_seen_ms
            .insert("antigravity:s1:1".into(), now_ms - 10 * 86_400_000);
        btree_ledger
            .messages
            .insert("antigravity:old:1".into(), "agy_a".into());
        btree_ledger
            .last_seen_ms
            .insert("antigravity:old:1".into(), now_ms - 60 * 86_400_000);

        let mut compact = CompactLedger::from_ledger(&btree_ledger);

        let (ctx_ref, dirty_ref) =
            attribute_antigravity_messages(&messages, &profiles, &mut btree_ledger, None, now_ms);
        let (ctx_fast, dirty_fast) =
            attribute_antigravity_messages_compact(&messages, &profiles, &mut compact, None, now_ms);

        assert_eq!(dirty_fast, dirty_ref);
        assert_eq!(ctx_fast.active_account_id, ctx_ref.active_account_id);
        assert_eq!(ctx_fast.accounts, ctx_ref.accounts);
        assert_eq!(ctx_fast.labels_by_id, ctx_ref.labels_by_id);
        assert_eq!(ctx_fast.message_accounts, ctx_ref.message_accounts);

        let ref_json = serde_json::to_vec(&btree_ledger).unwrap();
        let fast_json = serialize_compact_ledger_json(&compact).unwrap();
        assert_eq!(fast_json, ref_json);
    }

    #[test]
    fn snapshot_engine_roundtrips_disk_cache_and_stays_isolated() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-snap-engine-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache_file = dir.join("cache.bin");

        let req = SnapshotRequest {
            days: 7,
            home_dir: Some(dir.clone()),
            statistics_time_zone: StatisticsTimeZone::Utc,
            offline_pricing: true,
            cache_path: Some(cache_file.clone()),
            ..SnapshotRequest::default()
        };

        let engine = SnapshotEngine::new();
        let first = engine.generate(&req).unwrap();
        let second = engine.generate(&req).unwrap();
        assert_eq!(first.days, second.days);
        assert_eq!(first.today, second.today);
        assert_eq!(first.sources, second.sources);
        assert_eq!(first.sessions, second.sessions);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pb_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    fn pb_varint_field(num: u32, v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        pb_varint(u64::from(num << 3), &mut out);
        pb_varint(v, &mut out);
        out
    }

    fn pb_bytes_field(num: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        pb_varint(u64::from((num << 3) | 2), &mut out);
        pb_varint(payload.len() as u64, &mut out);
        out.extend_from_slice(payload);
        out
    }

    fn pb_timestamp(ms: i64) -> Vec<u8> {
        let secs = ms.div_euclid(1_000) as u64;
        let nanos = (ms.rem_euclid(1_000) * 1_000_000) as u64;
        let mut out = pb_varint_field(1, secs);
        if nanos > 0 {
            out.extend(pb_varint_field(2, nanos));
        }
        out
    }

    fn write_test_agy_db(path: &Path, steps: &[(i64, i64, i64, i64, &str)]) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB, step_payload BLOB);
             CREATE TABLE IF NOT EXISTS gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let mut usage = pb_varint_field(1, 100);
        usage.extend(pb_varint_field(2, 1));
        let mut chat = pb_bytes_field(4, &usage);
        chat.extend(pb_bytes_field(19, b"gemini-2.5-pro"));
        let gen_blob = pb_bytes_field(1, &chat);
        conn.execute(
            "INSERT OR REPLACE INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [&gen_blob],
        )
        .unwrap();

        for &(idx, ts_ms, input, output, prompt) in steps {
            let mut u = pb_varint_field(1, 100);
            u.extend(pb_varint_field(2, input as u64));
            u.extend(pb_varint_field(3, output as u64));
            u.extend(pb_varint_field(10, output as u64));
            let user_meta = pb_bytes_field(1, &pb_timestamp(ts_ms - 500));
            let mut meta = user_meta.clone();
            meta.extend(pb_bytes_field(8, &pb_timestamp(ts_ms)));
            meta.extend(pb_bytes_field(9, &u));
            meta.extend(pb_varint_field(11, 100));
            let user_payload = if !prompt.is_empty() {
                let um = pb_bytes_field(2, prompt.as_bytes());
                pb_bytes_field(19, &um)
            } else {
                Vec::new()
            };
            if !user_payload.is_empty() {
                conn.execute(
                    "INSERT OR REPLACE INTO steps (idx, step_type, metadata, step_payload) VALUES (?1, 14, ?2, ?3)",
                    rusqlite::params![idx * 2, &user_meta, &user_payload],
                )
                .unwrap();
            }
            let out_blob = pb_bytes_field(20, &pb_bytes_field(8, b"ok"));
            conn.execute(
                "INSERT OR REPLACE INTO steps (idx, step_type, metadata, step_payload) VALUES (?1, 15, ?2, ?3)",
                rusqlite::params![idx * 2 + 1, &meta, &out_blob],
            )
            .unwrap();
        }
    }

    #[test]
    fn compiled_agy_cache_tracks_mutations_titles_accounts_and_disk_reload() {
        let dir = std::env::temp_dir().join(format!(
            "tokenbar-compiled-agy-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let agy_root = dir.join(".gemini").join("antigravity");
        let conv_dir = agy_root.join("conversations");
        let ann_dir = agy_root.join("annotations");
        std::fs::create_dir_all(&conv_dir).unwrap();
        std::fs::create_dir_all(&ann_dir).unwrap();

        let now_ms = Utc::now().timestamp_millis();
        let today = StatisticsTimeZone::Utc.date_at_ms(now_ms).unwrap();
        let today_start_ms = today.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis();
        let today_ts = (today_start_ms + 30_000).min(now_ms - 5_000);
        let yest_ts = today_start_ms - 3_600_000;

        // 1. Historical single-account conversation + mixed-account conversation + today conversation
        write_test_agy_db(
            &conv_dir.join("hist-single.db"),
            &[(1, yest_ts, 1_000, 200, "hist single")],
        );
        write_test_agy_db(
            &conv_dir.join("hist-mixed.db"),
            &[
                (1, yest_ts - 60_000, 2_000, 300, "mixed a"),
                (2, yest_ts - 30_000, 3_000, 400, "mixed b"),
            ],
        );
        let today_db = conv_dir.join("today-live.db");
        write_test_agy_db(&today_db, &[(1, today_ts, 500, 100, "hello today")]);

        let ann_path = ann_dir.join("today-live.pbtxt");
        std::fs::write(&ann_path, "title: \"Initial Title\"\n").unwrap();

        let profiles_path = dir.join("profiles.json");
        let profiles = AntigravityProfiles {
            version: 1,
            active_account_id: Some("acct_b".into()),
            accounts: vec![
                AntigravityProfileEntry {
                    account_id: "acct_a".into(),
                    account_label: "a@test.local".into(),
                    is_active: false,
                    last_seen_at_ms: now_ms - 60_000,
                    quota: None,
                },
                AntigravityProfileEntry {
                    account_id: "acct_b".into(),
                    account_label: "b@test.local".into(),
                    is_active: true,
                    last_seen_at_ms: now_ms,
                    quota: None,
                },
            ],
        };
        std::fs::write(&profiles_path, serde_json::to_vec(&profiles).unwrap()).unwrap();

        let ledger_path = dir.join("ledger.json");
        let mut init_ledger = AntigravityMessageLedger::default();
        init_ledger
            .messages
            .insert("antigravity:hist-single:3".into(), "acct_a".into());
        init_ledger
            .last_seen_ms
            .insert("antigravity:hist-single:3".into(), now_ms - 10_000);
        init_ledger
            .messages
            .insert("antigravity:hist-mixed:3".into(), "acct_a".into());
        init_ledger
            .last_seen_ms
            .insert("antigravity:hist-mixed:3".into(), now_ms - 10_000);
        init_ledger
            .messages
            .insert("antigravity:hist-mixed:5".into(), "acct_b".into());
        init_ledger
            .last_seen_ms
            .insert("antigravity:hist-mixed:5".into(), now_ms - 10_000);
        std::fs::write(&ledger_path, serde_json::to_vec(&init_ledger).unwrap()).unwrap();

        let cache_file = dir.join("snap-cache.bin");
        let req = SnapshotRequest {
            days: 7,
            home_dir: Some(dir.clone()),
            statistics_time_zone: StatisticsTimeZone::Utc,
            offline_pricing: true,
            antigravity_profiles: Some(profiles_path),
            antigravity_ledger: Some(ledger_path.clone()),
            cache_path: Some(cache_file.clone()),
            ..SnapshotRequest::default()
        };

        // Cold run -> warm in-memory -> warm fresh engine from 3-section disk cache
        let engine = SnapshotEngine::new();
        let cold = engine.generate(&req).unwrap();
        let warm_mem = engine.generate(&req).unwrap();
        let fresh_engine = SnapshotEngine::new();
        let warm_disk = fresh_engine.generate(&req).unwrap();

        assert_eq!(cold.days, warm_mem.days);
        assert_eq!(cold.today, warm_mem.today);
        assert_eq!(cold.range_totals, warm_mem.range_totals);
        assert_eq!(cold.sources, warm_mem.sources);
        assert_eq!(cold.sessions, warm_mem.sessions);

        assert_eq!(cold.days, warm_disk.days);
        assert_eq!(cold.today, warm_disk.today);
        assert_eq!(cold.range_totals, warm_disk.range_totals);
        assert_eq!(cold.sources, warm_disk.sources);
        assert_eq!(cold.sessions, warm_disk.sessions);
        assert_eq!(
            warm_disk.sessions[0].title.as_deref(),
            Some("Initial Title")
        );

        // 2. Live title rename must immediately reflect even on compiled today session
        std::fs::write(&ann_path, "title: \"Renamed Live Title\"\n").unwrap();
        let renamed = fresh_engine.generate(&req).unwrap();
        assert_eq!(
            renamed.sessions[0].title.as_deref(),
            Some("Renamed Live Title")
        );

        // 3. Mutating the active today DB must incrementally pick up new tokens
        write_test_agy_db(
            &today_db,
            &[
                (1, today_ts, 500, 100, "hello today"),
                (2, (today_ts + 1_000).min(now_ms - 1_000), 700, 150, "second turn"),
            ],
        );
        let after_append = fresh_engine.generate(&req).unwrap();
        assert_eq!(after_append.today.tokens.input, 1_200);
        assert_eq!(after_append.today.tokens.output, 250);
        // Verify parity against a completely fresh uncached run
        let uncached_req = SnapshotRequest {
            cache_path: Some(dir.join("uncached.bin")),
            ..req.clone()
        };
        let uncached_after_append = SnapshotEngine::new().generate(&uncached_req).unwrap();
        assert_eq!(after_append.days, uncached_after_append.days);
        assert_eq!(after_append.today, uncached_after_append.today);
        assert_eq!(after_append.sources, uncached_after_append.sources);
        assert_eq!(after_append.sessions, uncached_after_append.sessions);

        // 4. External mutation to ledger.json must invalidate compiled account attribution
        let mut edited_ledger = load_antigravity_ledger(&ledger_path);
        edited_ledger
            .messages
            .insert("antigravity:hist-single:3".into(), "acct_b".into());
        std::fs::write(&ledger_path, serde_json::to_vec(&edited_ledger).unwrap()).unwrap();
        let after_ledger_edit = fresh_engine.generate(&req).unwrap();
        let agy_src = after_ledger_edit
            .sources
            .iter()
            .find(|s| s.platform == "antigravity")
            .unwrap();
        let acct_a = agy_src
            .accounts
            .iter()
            .find(|a| a.account_id == "acct_a")
            .unwrap();
        // Only hist-mixed:3 (input=2000) should remain on acct_a now.
        assert_eq!(acct_a.range_totals.as_ref().unwrap().tokens.input, 2_000);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
