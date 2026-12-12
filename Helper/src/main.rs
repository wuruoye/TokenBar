use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use chrono::NaiveDate;
use tokenbar_helper::antigravity::extract_request_detail as extract_antigravity_request_detail;
use tokenbar_helper::claude::extract_request_detail as extract_claude_request_detail;
use tokenbar_helper::grok::extract_request_detail as extract_grok_request_detail;
use tokenbar_helper::memory::{run_receiver, MemoryReceiverConfig, DEFAULT_PORT};
use tokenbar_helper::opencode::extract_request_detail as extract_opencode_request_detail;
use tokenbar_helper::pi::extract_request_detail as extract_pi_request_detail;
use tokenbar_helper::with::extract_request_detail as extract_with_request_detail;
use tokenbar_helper::workbuddy::extract_request_detail as extract_workbuddy_request_detail;
use tokenbar_helper::{
    extract_request_detail as extract_codex_request_detail, SnapshotEngine, SnapshotRequest,
};

const USAGE: &str = "usage: tokenbar-helper [--days COUNT] [--end-date YYYY-MM-DD] [--home-dir PATH] [--statistics-timezone utc|local] [--weekly-reset-ms MS] [--claude-weekly-reset-ms MS] [--grok-weekly-reset-ms MS] [--antigravity-weekly-reset-ms MS] [--antigravity-profiles PATH] [--antigravity-ledger PATH] [--openai-pricing-markdown PATH] [--codex-speed-markdown PATH] [--anthropic-pricing-markdown PATH] [--openrouter-pricing-json PATH] [--memory-database PATH] [--cache-path PATH] [--offline-pricing]\n       tokenbar-helper request-detail [--platform codex|claude|grok|antigravity|workbuddy|with|opencode|pi] --session-path PATH --start-ms MS --end-ms MS\n       tokenbar-helper context-workbench list\n       tokenbar-helper context-workbench show --platform dsh|grok --session-id ID\n       tokenbar-helper memory-receiver --database PATH [--status-file PATH] [--port PORT] [--parent-pid PID]\n       tokenbar-helper decompress-zstd --path PATH --offset BYTES --length BYTES";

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
    Snapshot(SnapshotRequest),
    RequestDetail(RequestDetailConfig),
    WorkbenchList,
    WorkbenchShow { platform: String, session_id: String },
    MemoryReceiver(MemoryReceiverConfig),
    DecompressZstd(DecompressZstdConfig),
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

fn run_snapshot(request: SnapshotRequest) -> Result<(), Box<dyn Error>> {
    let engine = SnapshotEngine::new();
    let snapshot = engine.generate(&request).map_err(io::Error::other)?;
    write_json(&snapshot)
}

fn write_json(value: &impl serde::Serialize) -> Result<(), Box<dyn Error>> {
    let mut payload = serde_json::to_vec(value)?;
    payload.push(b'\n');
    let stdout = io::stdout();
    let mut output = stdout.lock();
    output.write_all(&payload)?;
    output.flush()?;
    Ok(())
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        return Ok(Command::Snapshot(SnapshotRequest::default()));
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

fn parse_snapshot_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<SnapshotRequest, String> {
    let mut config = SnapshotRequest::default();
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
            Some("--cache-path") => {
                let value = args.next().ok_or("--cache-path requires a path")?;
                config.cache_path = Some(PathBuf::from(value));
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
