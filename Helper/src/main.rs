use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{Days, NaiveDate, Utc};
use tokenbar_helper::claude::{
    desktop_session_titles as claude_desktop_session_titles,
    extract_request_detail as extract_claude_request_detail, parse_local_claude_messages,
    LocalParseOptions as ClaudeParseOptions,
};
use tokenbar_helper::antigravity::{
    extract_request_detail as extract_antigravity_request_detail,
    load_antigravity_session_titles, parse_local_antigravity_messages,
    LocalParseOptions as AntigravityParseOptions,
};
use tokenbar_helper::codex::{parse_local_codex_messages, LocalParseOptions};
use tokenbar_helper::grok::{
    extract_request_detail as extract_grok_request_detail, load_grok_session_titles,
    parse_local_grok_messages, LocalParseOptions as GrokParseOptions,
};
use tokenbar_helper::with::{
    extract_request_detail as extract_with_request_detail, parse_local_with_messages,
    LocalParseOptions as WithParseOptions,
};
use tokenbar_helper::opencode::{
    extract_request_detail as extract_opencode_request_detail, load_opencode_session_titles,
    parse_local_opencode_messages, LocalParseOptions as OpenCodeParseOptions,
};
use tokenbar_helper::pi::{
    extract_request_detail as extract_pi_request_detail, load_pi_session_titles,
    parse_local_pi_messages, price_message as price_pi_message,
    LocalParseOptions as PiParseOptions,
};
use tokenbar_helper::workbuddy::{
    extract_request_detail as extract_workbuddy_request_detail, load_workbuddy_session_titles,
    parse_local_workbuddy_messages, LocalParseOptions as WorkBuddyParseOptions,
};
use serde::Deserialize;
use tokenbar_helper::memory::{load_usage_snapshot, run_receiver, MemoryReceiverConfig, DEFAULT_PORT};
use tokenbar_helper::pricing::{AnthropicPricing, CodexPricing, GooglePricing};
use tokenbar_helper::usage::{BillingBasis, CostSource, UnifiedMessage};
use tokenbar_helper::{
    attribute_antigravity_messages, build_snapshot_with_antigravity_accounts,
    extract_request_detail as extract_codex_request_detail, load_antigravity_ledger,
    load_antigravity_profiles, load_claude_session_titles, load_codex_session_titles,
    normalize_codex_reasoning_usage, save_antigravity_ledger, StatisticsTimeZone,
};

const DEFAULT_DAYS: usize = 30;
const USAGE: &str = "usage: tokenbar-helper [--days COUNT] [--end-date YYYY-MM-DD] [--home-dir PATH] [--statistics-timezone utc|local] [--weekly-reset-ms MS] [--claude-weekly-reset-ms MS] [--grok-weekly-reset-ms MS] [--antigravity-weekly-reset-ms MS] [--antigravity-profiles PATH] [--antigravity-ledger PATH] [--openai-pricing-markdown PATH] [--codex-speed-markdown PATH] [--anthropic-pricing-markdown PATH] [--openrouter-pricing-json PATH] [--memory-database PATH] [--offline-pricing]\n       tokenbar-helper request-detail [--platform codex|claude|grok|antigravity|workbuddy|with|opencode|pi] --session-path PATH --start-ms MS --end-ms MS\n       tokenbar-helper context-workbench list\n       tokenbar-helper context-workbench show --platform dsh|grok --session-id ID\n       tokenbar-helper memory-receiver --database PATH [--status-file PATH] [--port PORT] [--parent-pid PID]\n       tokenbar-helper decompress-zstd --path PATH --offset BYTES --length BYTES";

#[derive(Debug, PartialEq, Eq)]
struct SnapshotConfig {
    days: usize,
    end_date: Option<NaiveDate>,
    home_dir: Option<PathBuf>,
    statistics_time_zone: StatisticsTimeZone,
    weekly_reset_ms: Option<i64>,
    claude_weekly_reset_ms: Option<i64>,
    grok_weekly_reset_ms: Option<i64>,
    antigravity_weekly_reset_ms: Option<i64>,
    antigravity_profiles: Option<PathBuf>,
    antigravity_ledger: Option<PathBuf>,
    openai_pricing_markdown: Option<PathBuf>,
    codex_speed_markdown: Option<PathBuf>,
    anthropic_pricing_markdown: Option<PathBuf>,
    openrouter_pricing_json: Option<PathBuf>,
    memory_database: Option<PathBuf>,
    offline_pricing: bool,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            days: DEFAULT_DAYS,
            end_date: None,
            home_dir: None,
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
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RequestDetailConfig {
    platform: String,
    session_path: PathBuf,
    start_ms: i64,
    end_ms: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct DecompressZstdConfig {
    path: PathBuf,
    offset: u64,
    length: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Snapshot(SnapshotConfig),
    RequestDetail(RequestDetailConfig),
    WorkbenchList,
    WorkbenchShow { platform: String, session_id: String },
    MemoryReceiver(MemoryReceiverConfig),
    DecompressZstd(DecompressZstdConfig),
}

#[derive(Debug, Deserialize)]
struct CodexAuthConfig {
    auth_mode: Option<String>,
}

fn main() -> Result<(), Box<dyn Error>> {
    match parse_args(env::args_os().skip(1))? {
        Command::Snapshot(config) => run_snapshot(config),
        Command::RequestDetail(config) => {
            let detail = match config.platform.as_str() {
                "codex" => {
                    extract_codex_request_detail(
                        &config.session_path,
                        config.start_ms,
                        config.end_ms,
                    )
                }
                "claude" => {
                    extract_claude_request_detail(
                        &config.session_path,
                        config.start_ms,
                        config.end_ms,
                    )
                }
                "grok" => extract_grok_request_detail(
                    &config.session_path,
                    config.start_ms,
                    config.end_ms,
                ),
                "antigravity" => extract_antigravity_request_detail(
                    &config.session_path,
                    config.start_ms,
                    config.end_ms,
                ),
                "workbuddy" => extract_workbuddy_request_detail(
                    &config.session_path,
                    config.start_ms,
                    config.end_ms,
                ),
                "with" => extract_with_request_detail(
                    &config.session_path,
                    config.start_ms,
                    config.end_ms,
                ),
                "opencode" => extract_opencode_request_detail(
                    &config.session_path,
                    config.start_ms,
                    config.end_ms,
                ),
                "pi" => extract_pi_request_detail(
                    &config.session_path,
                    config.start_ms,
                    config.end_ms,
                ),
                platform => Err(format!("unsupported request-detail platform: {platform}")),
            }
            .map_err(io::Error::other)?;
            write_json(&detail)
        }
        Command::WorkbenchList => write_json(&tokenbar_helper::workbench::list_sessions().map_err(io::Error::other)?),
        Command::WorkbenchShow { platform, session_id } => {
            write_json(&tokenbar_helper::workbench::show_session(&platform, &session_id).map_err(io::Error::other)?)
        }
        Command::MemoryReceiver(config) => run_receiver(config).map_err(io::Error::other).map_err(Into::into),
        Command::DecompressZstd(config) => run_decompress_zstd(config),
    }
}

fn run_snapshot(config: SnapshotConfig) -> Result<(), Box<dyn Error>> {
    let generated_at_ms = Utc::now().timestamp_millis();
    let current_day = config
        .statistics_time_zone
        .date_at_ms(generated_at_ms)
        .ok_or("the current time is outside the supported range")?;
    let today = config.end_date.unwrap_or(current_day);
    if today > current_day {
        return Err("end date must not be in the future".into());
    }
    let first_day = today
        .checked_sub_days(Days::new((config.days - 1) as u64))
        .ok_or("day range is too large")?;
    let agy_profiles = config
        .antigravity_profiles
        .as_deref()
        .map(load_antigravity_profiles)
        .unwrap_or_default();
    let scan_first_day = [
        config.weekly_reset_ms,
        config.claude_weekly_reset_ms,
        config.grok_weekly_reset_ms,
        config.antigravity_weekly_reset_ms,
        agy_profiles.earliest_weekly_reset_ms(generated_at_ms),
    ]
        .into_iter()
        .flatten()
        .filter_map(|timestamp| config.statistics_time_zone.date_at_ms(timestamp))
        .fold(first_day, |earliest, reset_day| earliest.min(reset_day));
    // Parsers perform an inexpensive date prefilter before returning timestamped
    // rows. Scan one boundary day on either side, then recompute every row's date
    // below so UTC and local mode stay correct even on Windows where TZ is ignored.
    let parse_first_day = scan_first_day
        .checked_sub_days(Days::new(1))
        .unwrap_or(scan_first_day);
    let parse_last_day = today.checked_add_days(Days::new(1)).unwrap_or(today);
    let session_index_path = codex_session_index_path(&config);
    let home_dir = config
        .home_dir
        .as_ref()
        .map(|path| {
            path.to_str()
                .map(str::to_string)
                .ok_or("home directory is not valid UTF-8")
        })
        .transpose()?;
    let use_env_roots = home_dir.is_none();

    let mut catalog_load = load_openrouter_pricing(&config);
    let mut catalog = catalog_load.catalog.map(Arc::new);
    let default_billing = codex_default_billing(&config);
    let mut pricing = config
        .openai_pricing_markdown
        .as_deref()
        .and_then(|path| CodexPricing::from_official_markdown_file(path, default_billing).ok())
        .unwrap_or_else(|| CodexPricing::with_default_billing(default_billing))
        .with_openrouter_catalog(catalog.clone());
    if let Some(path) = config.codex_speed_markdown.as_deref() {
        pricing = pricing.with_speed_markdown_file(path);
    }
    let mut codex_messages = parse_local_codex_messages(
        LocalParseOptions {
            home_dir: home_dir.clone(),
            use_env_roots,
            since: Some(parse_first_day.format("%Y-%m-%d").to_string()),
            until: Some(parse_last_day.format("%Y-%m-%d").to_string()),
        },
        &pricing,
    )
    .map_err(io::Error::other)?;
    normalize_codex_reasoning_usage(&mut codex_messages, |message| {
        pricing.calculate_token_costs_with_service_tier(
            &message.model_id,
            &message.tokens,
            message.service_tier,
            message.billing,
        )
    });
    let mut session_titles = session_index_path
        .as_deref()
        .map(|path| load_codex_session_titles(&codex_messages, path))
        .unwrap_or_default();
    let mut anthropic_pricing = config
        .anthropic_pricing_markdown
        .as_deref()
        .and_then(|path| AnthropicPricing::from_official_markdown_file(path, today).ok())
        .unwrap_or_else(|| AnthropicPricing::bundled_for_date(today))
        .with_openrouter_catalog(catalog.clone());
    let mut claude_messages = parse_local_claude_messages(
        ClaudeParseOptions {
            home_dir: home_dir.clone(),
            use_env_roots,
            since: Some(parse_first_day.format("%Y-%m-%d").to_string()),
            until: Some(parse_last_day.format("%Y-%m-%d").to_string()),
        },
        &anthropic_pricing,
    )
    .map_err(io::Error::other)?;
    session_titles.extend(load_claude_session_titles(&claude_messages));
    for (session_id, title) in claude_desktop_session_titles(home_dir.as_deref()) {
        session_titles
            .entry(("claude".to_string(), session_id))
            .or_insert(title);
    }
    let antigravity_home_dir = home_dir.clone();
    let grok_messages = parse_local_grok_messages(GrokParseOptions {
        home_dir,
        use_env_roots,
        since: Some(parse_first_day.format("%Y-%m-%d").to_string()),
        until: Some(parse_last_day.format("%Y-%m-%d").to_string()),
    })
    .map_err(io::Error::other)?;
    session_titles.extend(load_grok_session_titles(&grok_messages));
    let antigravity_options = AntigravityParseOptions {
        home_dir: antigravity_home_dir,
        use_env_roots,
        since: Some(parse_first_day.format("%Y-%m-%d").to_string()),
        until: Some(parse_last_day.format("%Y-%m-%d").to_string()),
    };
    let mut google_pricing = config
        .openrouter_pricing_json
        .as_deref()
        .and_then(|path| GooglePricing::from_openrouter_catalog_file(path, today).ok())
        .unwrap_or_else(|| GooglePricing::bundled_for_date(today))
        .with_openrouter_catalog(catalog.clone());
    let mut antigravity_messages = parse_local_antigravity_messages(
        antigravity_options.clone(),
        &anthropic_pricing,
        &google_pricing,
    )
    .map_err(io::Error::other)?;
    session_titles.extend(load_antigravity_session_titles(&antigravity_options));
    let mut pi_messages = parse_local_pi_messages(
        PiParseOptions {
            home_dir: antigravity_options.home_dir.clone(),
            use_env_roots,
            since: antigravity_options.since.clone(),
            until: antigravity_options.until.clone(),
        },
        &pricing,
        &anthropic_pricing,
        &google_pricing,
    )
    .unwrap_or_default();
    session_titles.extend(load_pi_session_titles(&pi_messages));

    if config.openrouter_pricing_json.is_none()
        && !config.offline_pricing
        && catalog_load.status.status != "updated"
    {
        let unpriced_models = collect_unpriced_models(&[
            &codex_messages,
            &claude_messages,
            &antigravity_messages,
            &pi_messages,
        ]);
        if !unpriced_models.is_empty() {
            if let Some(dir) = tokenbar_helper::openrouter::default_cache_dir() {
                let refreshed = tokenbar_helper::openrouter::refresh_for_unpriced_models(
                    &dir,
                    config.offline_pricing,
                    &unpriced_models,
                );
                if refreshed.status.status == "updated" {
                    catalog = refreshed.catalog.map(Arc::new);
                    catalog_load.status = refreshed.status;
                    pricing = pricing.with_openrouter_catalog(catalog.clone());
                    anthropic_pricing = anthropic_pricing.with_openrouter_catalog(catalog.clone());
                    google_pricing = google_pricing.with_openrouter_catalog(catalog.clone());
                    reprice_unpriced_messages(
                        &mut codex_messages,
                        &mut claude_messages,
                        &mut antigravity_messages,
                        &mut pi_messages,
                        &pricing,
                        &anthropic_pricing,
                        &google_pricing,
                    );
                }
            }
        }
    }
    let workbuddy_messages = parse_local_workbuddy_messages(WorkBuddyParseOptions {
        home_dir: antigravity_options.home_dir.clone(),
        use_env_roots,
        since: antigravity_options.since.clone(),
        until: antigravity_options.until.clone(),
    })
    .map_err(io::Error::other)?;
    session_titles.extend(load_workbuddy_session_titles(&workbuddy_messages));
    // With's cache can be locked or mid-migration while the app runs; a read
    // failure only drops With from this snapshot.
    let with_messages = parse_local_with_messages(WithParseOptions {
        home_dir: antigravity_options.home_dir.clone(),
        use_env_roots,
        since: antigravity_options.since.clone(),
        until: antigravity_options.until.clone(),
    })
    .unwrap_or_default();
    let opencode_options = OpenCodeParseOptions {
        home_dir: antigravity_options.home_dir.clone(),
        use_env_roots,
        since: antigravity_options.since.clone(),
        until: antigravity_options.until.clone(),
    };
    let opencode_messages = parse_local_opencode_messages(opencode_options.clone()).unwrap_or_default();
    session_titles.extend(load_opencode_session_titles(&opencode_options));
    let mut messages = codex_messages;
    messages.extend(claude_messages);
    messages.extend(grok_messages);
    messages.extend(antigravity_messages);
    messages.extend(workbuddy_messages);
    messages.extend(with_messages);
    messages.extend(opencode_messages);
    messages.extend(pi_messages);
    config
        .statistics_time_zone
        .normalize_message_dates(&mut messages);

    let timezone = config.statistics_time_zone.snapshot_name();
    let mut weekly_resets = std::collections::HashMap::new();
    if let Some(timestamp) = config.weekly_reset_ms {
        weekly_resets.insert("codex".to_string(), timestamp);
    }
    if let Some(timestamp) = config.claude_weekly_reset_ms {
        weekly_resets.insert("claude".to_string(), timestamp);
    }
    if let Some(timestamp) = config.grok_weekly_reset_ms {
        weekly_resets.insert("grok".to_string(), timestamp);
    }
    if let Some(timestamp) = config.antigravity_weekly_reset_ms {
        weekly_resets.insert("antigravity".to_string(), timestamp);
    }
    let antigravity_account_ctx =
        if config.antigravity_profiles.is_some() || config.antigravity_ledger.is_some() {
            let mut ledger = config
                .antigravity_ledger
                .as_deref()
                .map(load_antigravity_ledger)
                .unwrap_or_default();
            let (ctx, dirty) = attribute_antigravity_messages(
                &messages,
                &agy_profiles,
                &mut ledger,
                config.antigravity_weekly_reset_ms,
                generated_at_ms,
            );
            if dirty {
                if let Some(ledger_path) = config.antigravity_ledger.as_deref() {
                    if let Err(err) = save_antigravity_ledger(ledger_path, &ledger) {
                        eprintln!("[tokenbar-helper] warning: {err}");
                    }
                }
            }
            Some(ctx)
        } else {
            None
        };
    let mut snapshot = build_snapshot_with_antigravity_accounts(
        messages,
        today,
        generated_at_ms,
        timezone,
        config.days,
        &session_titles,
        &weekly_resets,
        catalog.as_deref(),
        antigravity_account_ctx.as_ref(),
    )
    .map_err(io::Error::other)?;
    if let Some(database_path) = config.memory_database.as_deref() {
        snapshot.memory_usage = load_usage_snapshot(
            database_path,
            today,
            generated_at_ms,
            config.days,
        )
        .map_err(io::Error::other)?;
    }

    snapshot.pricing_catalog = Some(catalog_load.status);
    write_json(&snapshot)
}

fn load_openrouter_pricing(config: &SnapshotConfig) -> tokenbar_helper::openrouter::CatalogLoad {
    use tokenbar_helper::openrouter::{self, Catalog, CatalogLoad, CatalogStatus};
    if let Some(path) = &config.openrouter_pricing_json {
        // A supplied catalog may contain only Gemini models or be stale.
        // Keep its fallback behavior without triggering a second download.
        let catalog = std::fs::metadata(path).ok()
            .filter(|meta| meta.len() <= 16 * 1024 * 1024)
            .and_then(|_| std::fs::read(path).ok())
            .and_then(|bytes| Catalog::from_json(&bytes).ok());
        let status = CatalogStatus {
            source: if catalog.is_some() { "openrouter" } else { "bundled" }.into(),
            updated_at_ms: None,
            model_count: catalog.as_ref().map_or(0, Catalog::model_count),
            status: "file".into(),
        };
        return CatalogLoad { catalog, status };
    }
    if let Some(dir) = openrouter::default_cache_dir() {
        return openrouter::refresh(&dir, config.offline_pricing);
    }
    CatalogLoad { catalog: None, status: CatalogStatus {
        source: "bundled".into(), updated_at_ms: None, model_count: 0,
        status: "cache-unavailable".into(),
    }}
}

fn collect_unpriced_models(groups: &[&[UnifiedMessage]]) -> Vec<String> {
    let mut models = std::collections::BTreeSet::new();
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

fn codex_session_index_path(config: &SnapshotConfig) -> Option<PathBuf> {
    codex_home_path(config).map(|path| path.join("session_index.jsonl"))
}

fn codex_home_path(config: &SnapshotConfig) -> Option<PathBuf> {
    if let Some(home_dir) = config.home_dir.as_ref() {
        return Some(home_dir.join(".codex"));
    }
    if let Some(codex_home) = env::var_os("CODEX_HOME") {
        return Some(PathBuf::from(codex_home));
    }
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .map(|home| home.join(".codex"))
}

/// The current Codex sign-in method, used for requests whose session log does
/// not record how they were paid for.
fn codex_default_billing(config: &SnapshotConfig) -> BillingBasis {
    codex_home_path(config)
        .and_then(|path| File::open(path.join("auth.json")).ok())
        .and_then(|file| serde_json::from_reader::<_, CodexAuthConfig>(file).ok())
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

fn write_json(value: &impl serde::Serialize) -> Result<(), Box<dyn Error>> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    serde_json::to_writer(&mut output, value)?;
    writeln!(output)?;
    Ok(())
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        return Ok(Command::Snapshot(SnapshotConfig::default()));
    };

    if first.to_str() == Some("request-detail") {
        return parse_request_detail_args(args).map(Command::RequestDetail);
    }
    if first.to_str() == Some("memory-receiver") {
        return parse_memory_receiver_args(args).map(Command::MemoryReceiver);
    }
    if first.to_str() == Some("context-workbench") {
        return parse_workbench_args(args);
    }
    if first.to_str() == Some("decompress-zstd") {
        return parse_decompress_zstd_args(args).map(Command::DecompressZstd);
    }

    parse_snapshot_args(std::iter::once(first).chain(args)).map(Command::Snapshot)
}

fn parse_snapshot_args(args: impl IntoIterator<Item = OsString>) -> Result<SnapshotConfig, String> {
    let mut config = SnapshotConfig::default();
    let mut args = args.into_iter();

    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--offline-pricing") => config.offline_pricing = true,
            Some("--days") => {
                let value = args.next().ok_or("--days requires a value")?;
                let value = value.to_str().ok_or("--days must be valid UTF-8")?;
                config.days = value
                    .parse::<usize>()
                    .map_err(|_| "--days must be a positive integer")?;
                if config.days == 0 {
                    return Err("--days must be a positive integer".to_string());
                }
            }
            Some("--end-date") => {
                let value = args.next().ok_or("--end-date requires a value")?;
                let value = value.to_str().ok_or("--end-date must be valid UTF-8")?;
                config.end_date = Some(
                    NaiveDate::parse_from_str(value, "%Y-%m-%d")
                        .map_err(|_| "--end-date must use YYYY-MM-DD")?,
                );
            }
            Some("--home-dir") => {
                let value = args.next().ok_or("--home-dir requires a path")?;
                config.home_dir = Some(PathBuf::from(value));
            }
            Some("--statistics-timezone") => {
                let value = args
                    .next()
                    .ok_or("--statistics-timezone requires a value")?;
                let value = value
                    .to_str()
                    .ok_or("--statistics-timezone must be valid UTF-8")?;
                config.statistics_time_zone = value
                    .parse()
                    .map_err(|_| "--statistics-timezone must be utc or local".to_string())?;
            }
            Some("--weekly-reset-ms") => {
                let value = args.next().ok_or("--weekly-reset-ms requires a value")?;
                let value = value
                    .to_str()
                    .ok_or("--weekly-reset-ms must be valid UTF-8")?;
                config.weekly_reset_ms = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| "--weekly-reset-ms must be an integer")?,
                );
            }
            Some("--claude-weekly-reset-ms") => {
                let value = args
                    .next()
                    .ok_or("--claude-weekly-reset-ms requires a value")?;
                let value = value
                    .to_str()
                    .ok_or("--claude-weekly-reset-ms must be valid UTF-8")?;
                config.claude_weekly_reset_ms = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| "--claude-weekly-reset-ms must be an integer")?,
                );
            }
            Some("--grok-weekly-reset-ms") => {
                let value = args
                    .next()
                    .ok_or("--grok-weekly-reset-ms requires a value")?;
                let value = value
                    .to_str()
                    .ok_or("--grok-weekly-reset-ms must be valid UTF-8")?;
                config.grok_weekly_reset_ms = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| "--grok-weekly-reset-ms must be an integer")?,
                );
            }
            Some("--openrouter-pricing-json") => {
                let value = args
                    .next()
                    .ok_or("--openrouter-pricing-json requires a path")?;
                config.openrouter_pricing_json = Some(PathBuf::from(value));
            }
            Some("--antigravity-weekly-reset-ms") => {
                let value = args
                    .next()
                    .ok_or("--antigravity-weekly-reset-ms requires a value")?;
                let value = value
                    .to_str()
                    .ok_or("--antigravity-weekly-reset-ms must be valid UTF-8")?;
                config.antigravity_weekly_reset_ms = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| "--antigravity-weekly-reset-ms must be an integer")?,
                );
            }
            Some("--antigravity-profiles") => {
                let value = args
                    .next()
                    .ok_or("--antigravity-profiles requires a path")?;
                config.antigravity_profiles = Some(PathBuf::from(value));
            }
            Some("--antigravity-ledger") => {
                let value = args
                    .next()
                    .ok_or("--antigravity-ledger requires a path")?;
                config.antigravity_ledger = Some(PathBuf::from(value));
            }
            Some("--memory-database") => {
                let value = args.next().ok_or("--memory-database requires a path")?;
                config.memory_database = Some(PathBuf::from(value));
            }
            Some("--openai-pricing-markdown") => {
                let value = args
                    .next()
                    .ok_or("--openai-pricing-markdown requires a path")?;
                config.openai_pricing_markdown = Some(PathBuf::from(value));
            }
            Some("--codex-speed-markdown") => {
                let value = args
                    .next()
                    .ok_or("--codex-speed-markdown requires a path")?;
                config.codex_speed_markdown = Some(PathBuf::from(value));
            }
            Some("--anthropic-pricing-markdown") => {
                let value = args
                    .next()
                    .ok_or("--anthropic-pricing-markdown requires a path")?;
                config.anthropic_pricing_markdown = Some(PathBuf::from(value));
            }
            Some("--help" | "-h") => {
                return Err(USAGE.to_string());
            }
            Some(value) => return Err(format!("unknown argument: {value}")),
            None => return Err("arguments must be valid UTF-8".to_string()),
        }
    }

    Ok(config)
}

fn parse_workbench_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<Command, String> {
    let mut args = args.into_iter();
    let action = args
        .next()
        .and_then(|value| value.into_string().ok())
        .ok_or("context-workbench requires list or show")?;
    match action.as_str() {
        "list" => Ok(Command::WorkbenchList),
        "show" => {
            let mut platform = None;
            let mut session_id = None;
            while let Some(argument) = args.next() {
                match argument.to_str() {
                    Some("--platform") => {
                        platform = Some(
                            args.next()
                                .and_then(|value| value.into_string().ok())
                                .ok_or("--platform requires a value")?,
                        );
                    }
                    Some("--session-id") => {
                        session_id = Some(
                            args.next()
                                .and_then(|value| value.into_string().ok())
                                .ok_or("--session-id requires a value")?,
                        );
                    }
                    Some(other) => return Err(format!("unknown context-workbench show flag {other}")),
                    None => return Err("arguments must be valid UTF-8".to_string()),
                }
            }
            Ok(Command::WorkbenchShow {
                platform: platform.ok_or("context-workbench show requires --platform")?,
                session_id: session_id.ok_or("context-workbench show requires --session-id")?,
            })
        }
        other => Err(format!("unknown context-workbench action {other}")),
    }
}

fn parse_memory_receiver_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<MemoryReceiverConfig, String> {
    let mut database_path = None;
    let mut status_path = None;
    let mut port = DEFAULT_PORT;
    let mut parent_pid = None;
    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--database") => {
                database_path = Some(PathBuf::from(
                    args.next().ok_or("--database requires a path")?,
                ));
            }
            Some("--status-file") => {
                status_path = Some(PathBuf::from(
                    args.next().ok_or("--status-file requires a path")?,
                ));
            }
            Some("--port") => {
                let value = args.next().ok_or("--port requires a value")?;
                let value = value.to_str().ok_or("--port must be valid UTF-8")?;
                port = value
                    .parse::<u16>()
                    .map_err(|_| "--port must be between 1 and 65535")?;
                if port == 0 {
                    return Err("--port must be between 1 and 65535".to_string());
                }
            }
            Some("--parent-pid") => {
                let value = args.next().ok_or("--parent-pid requires a value")?;
                let value = value
                    .to_str()
                    .ok_or("--parent-pid must be valid UTF-8")?;
                parent_pid = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| "--parent-pid must be a positive integer")?,
                );
                if parent_pid == Some(0) {
                    return Err("--parent-pid must be a positive integer".to_string());
                }
            }
            Some("--help" | "-h") => return Err(USAGE.to_string()),
            Some(value) => return Err(format!("unknown memory-receiver argument: {value}")),
            None => return Err("arguments must be valid UTF-8".to_string()),
        }
    }
    Ok(MemoryReceiverConfig {
        database_path: database_path.ok_or("memory-receiver requires --database")?,
        status_path,
        port,
        parent_pid,
    })
}

fn parse_request_detail_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<RequestDetailConfig, String> {
    let mut platform = "codex".to_string();
    let mut session_path = None;
    let mut start_ms = None;
    let mut end_ms = None;
    let mut args = args.into_iter();

    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--platform") => {
                let value = args.next().ok_or("--platform requires a value")?;
                let value = value.to_str().ok_or("--platform must be valid UTF-8")?;
                if !matches!(value, "codex" | "claude" | "grok" | "antigravity" | "workbuddy" | "with" | "opencode" | "pi") {
                    return Err(
                        "--platform must be codex, claude, grok, antigravity, workbuddy, with, opencode, or pi".to_string()
                    );
                }
                platform = value.to_string();
            }
            Some("--session-path") => {
                let value = args.next().ok_or("--session-path requires a path")?;
                session_path = Some(PathBuf::from(value));
            }
            Some("--start-ms") => {
                let value = args.next().ok_or("--start-ms requires a value")?;
                let value = value.to_str().ok_or("--start-ms must be valid UTF-8")?;
                start_ms = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| "--start-ms must be an integer")?,
                );
            }
            Some("--end-ms") => {
                let value = args.next().ok_or("--end-ms requires a value")?;
                let value = value.to_str().ok_or("--end-ms must be valid UTF-8")?;
                end_ms = Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| "--end-ms must be an integer")?,
                );
            }
            Some("--help" | "-h") => return Err(USAGE.to_string()),
            Some(value) => return Err(format!("unknown request-detail argument: {value}")),
            None => return Err("arguments must be valid UTF-8".to_string()),
        }
    }

    let config = RequestDetailConfig {
        platform,
        session_path: session_path.ok_or("request-detail requires --session-path")?,
        start_ms: start_ms.ok_or("request-detail requires --start-ms")?,
        end_ms: end_ms.ok_or("request-detail requires --end-ms")?,
    };
    if config.start_ms > config.end_ms {
        return Err("request start must not be after request end".to_string());
    }
    Ok(config)
}

const MAX_ZSTD_BYTES: u64 = 4 * 1024 * 1024;

fn parse_decompress_zstd_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<DecompressZstdConfig, String> {
    let mut path = None;
    let mut offset = None;
    let mut length = None;
    let mut args = args.into_iter();

    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--path") => {
                let value = args.next().ok_or("--path requires a path")?;
                path = Some(PathBuf::from(value));
            }
            Some("--offset") => {
                let value = args.next().ok_or("--offset requires a value")?;
                let value = value.to_str().ok_or("--offset must be valid UTF-8")?;
                offset = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| "--offset must be a non-negative integer")?,
                );
            }
            Some("--length") => {
                let value = args.next().ok_or("--length requires a value")?;
                let value = value.to_str().ok_or("--length must be valid UTF-8")?;
                let parsed = value
                    .parse::<u64>()
                    .map_err(|_| "--length must be a positive integer")?;
                if parsed == 0 || parsed > MAX_ZSTD_BYTES {
                    return Err(format!(
                        "--length must be between 1 and {MAX_ZSTD_BYTES}"
                    ));
                }
                length = Some(parsed);
            }
            Some("--help" | "-h") => return Err(USAGE.to_string()),
            Some(value) => return Err(format!("unknown decompress-zstd argument: {value}")),
            None => return Err("arguments must be valid UTF-8".to_string()),
        }
    }

    Ok(DecompressZstdConfig {
        path: path.ok_or("decompress-zstd requires --path")?,
        offset: offset.ok_or("decompress-zstd requires --offset")?,
        length: length.ok_or("decompress-zstd requires --length")?,
    })
}

fn run_decompress_zstd(config: DecompressZstdConfig) -> Result<(), Box<dyn Error>> {
    let mut file = File::open(&config.path)?;
    file.seek(SeekFrom::Start(config.offset))?;
    let mut compressed = Vec::with_capacity(config.length as usize);
    file.take(config.length).read_to_end(&mut compressed)?;
    if compressed.len() as u64 != config.length {
        return Err("unexpected EOF while reading compressed slice".into());
    }

    let decoder = ruzstd::decoding::StreamingDecoder::new(compressed.as_slice())?;
    let mut decoded = Vec::new();
    decoder
        .take(MAX_ZSTD_BYTES + 1)
        .read_to_end(&mut decoded)?;
    if decoded.len() as u64 > MAX_ZSTD_BYTES {
        return Err("decompressed output exceeded size limit".into());
    }

    let mut stdout = io::stdout().lock();
    stdout.write_all(&decoded)?;
    stdout.flush()?;
    Ok(())
}
