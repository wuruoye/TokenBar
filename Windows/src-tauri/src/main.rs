#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod companion;
mod process;
mod diagnostics;
mod lifecycle;
mod quota;
mod settings;
mod sync;
mod sync_state;
mod taskbar;
#[cfg(windows)]
mod taskbar_render;

use serde::Serialize;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager,
};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_opener::OpenerExt;
use tokenbar_helper::{
    desktop_tasks::{DesktopCacheExpiryAlert, DesktopTaskMonitor, DesktopTaskSnapshot},
    workbench::{WorkbenchDocument, WorkbenchIndex},
    ActivitySnapshot, PlatformRoots, RequestDetail, RequestSummary, SnapshotEngine, SnapshotRequest,
    StatisticsTimeZone,
};
use tokio::sync::{Mutex, Notify};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Dashboard {
    settings: settings::Settings,
    snapshot: Option<ActivitySnapshot>,
    quotas: quota::Quotas,
    refreshing: bool,
    error: Option<String>,
    memory_status: String,
    remote_snapshots: Vec<sync::Remote>,
    sync_status: String,
    desktop_tasks: DesktopTaskSnapshot,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DashboardPayload {
    #[serde(flatten)]
    dashboard: Dashboard,
    antigravity_accounts: Vec<quota::AccountQuotaEntry>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowPrefs {
    theme: String,
    companion_mode: String,
}

const TASK_REFRESH_DEBOUNCE_MS: u64 = 2_000;
const TASK_REFRESH_COOLDOWN_MS: i64 = 10_000;
const TASK_REFRESH_IDLE: u8 = 0;
const TASK_REFRESH_SCHEDULED: u8 = 1;
const TASK_REFRESH_PENDING: u8 = 2;

pub(crate) struct AppState {
    dashboard: Mutex<Dashboard>,
    antigravity_accounts: Mutex<Vec<quota::AccountQuotaEntry>>,
    refresh_lock: Mutex<quota::LastAttempts>,
    timer_changed: Notify,
    receiver: Mutex<Option<tokio::process::Child>>,
    pinned: AtomicBool,
    companion_flyout_open: AtomicBool,
    companion_taskbar_mode: AtomicBool,
    show_companion: AtomicBool,
    show_antigravity: AtomicBool,
    companion_toast_seq: AtomicU64,
    task_refresh_state: AtomicU8,
    last_task_refresh_ms: AtomicI64,
    dashboard_version: AtomicU64,
    main_published_version: AtomicU64,
    last_tray_tooltip: std::sync::Mutex<String>,
    last_window_prefs: std::sync::Mutex<(String, String)>,
    exiting: AtomicBool,
    panel_creation: Mutex<()>,
    pub(crate) taskbar: taskbar::Controller,
    panel_platform: std::sync::Mutex<String>,
    task_monitor: std::sync::Mutex<DesktopTaskMonitor>,
    snapshot_engine: Arc<SnapshotEngine>,
    dir: PathBuf,
    helper: PathBuf,
}

fn state(app: &tauri::AppHandle) -> Arc<AppState> {
    app.state::<Arc<AppState>>().inner().clone()
}
fn show(app: &tauri::AppHandle) {
    let handle = app.clone();
    lifecycle::with_panel(app, move |window| show_panel(&handle, &window));
}
fn hide_main_panel(app: &tauri::AppHandle, window: &tauri::WebviewWindow) {
    let _ = app.emit_to("main", "panel-visibility", false);
    let _ = window.hide();
}
fn push_dashboard_to_main_if_stale(app: &tauri::AppHandle) {
    let state = state(app);
    let current_version = state.dashboard_version.load(Ordering::Acquire);
    if state.main_published_version.load(Ordering::Acquire) >= current_version {
        return;
    }
    if let (Ok(dashboard), Ok(accounts)) = (
        state.dashboard.try_lock(),
        state.antigravity_accounts.try_lock(),
    ) {
        let payload = DashboardPayload {
            dashboard: dashboard.clone(),
            antigravity_accounts: accounts.clone(),
        };
        drop(accounts);
        drop(dashboard);
        let _ = app.emit_to("main", "dashboard-updated", payload);
        state
            .main_published_version
            .store(current_version, Ordering::Release);
        return;
    }
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let s = crate::state(&handle);
        let version = s.dashboard_version.load(Ordering::Acquire);
        let dashboard = s.dashboard.lock().await.clone();
        let antigravity_accounts = s.antigravity_accounts.lock().await.clone();
        let _ = handle.emit_to(
            "main",
            "dashboard-updated",
            DashboardPayload {
                dashboard,
                antigravity_accounts,
            },
        );
        s.main_published_version.store(version, Ordering::Release);
    });
}
fn show_panel(app: &tauri::AppHandle, window: &tauri::WebviewWindow) {
    let _ = app.emit_to("main", "panel-visibility", true);
    let shown = window.show().is_ok();
    let _ = window.set_focus();
    push_dashboard_to_main_if_stale(app);
    diagnostics::record("panel-opened", serde_json::json!({"shown":shown}));
    let _ = app.emit_to("main", "panel-opened", ());
    tauri::async_runtime::spawn(refresh(app.clone(), quota::RefreshTrigger::PanelOpened));
}
fn build_tray_tooltip(dashboard: &Dashboard) -> String {
    let mut lines = vec!["TokenBar".to_string()];
    if let Some(snapshot) = &dashboard.snapshot {
        for source in &snapshot.sources {
            if !dashboard.settings.is_platform_enabled(&source.platform) {
                continue;
            }
            let total = sync::displayed_today(dashboard, &source.platform).unwrap_or(0);
            lines.push(format!(
                "{}: 今日 {:.2}M tokens",
                source.platform,
                total as f64 / 1_000_000.0
            ));
        }
    }
    lines.join("\n")
}
async fn publish(app: &tauri::AppHandle, state: &AppState) {
    let version = state.dashboard_version.fetch_add(1, Ordering::AcqRel) + 1;
    let main_visible = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    let (tooltip, theme, companion_mode, main_dashboard) = {
        let dashboard = state.dashboard.lock().await;
        state.taskbar.update(&dashboard);
        let tooltip = build_tray_tooltip(&dashboard);
        let theme = dashboard.settings.theme.clone();
        let companion_mode = dashboard.settings.companion_mode.clone();
        let main_dashboard = main_visible.then(|| dashboard.clone());
        (tooltip, theme, companion_mode, main_dashboard)
    };
    if let Some(tray) = app.tray_by_id("tokenbar") {
        let changed = {
            let mut last = state
                .last_tray_tooltip
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *last == tooltip {
                false
            } else {
                *last = tooltip.clone();
                true
            }
        };
        if changed {
            let _ = tray.set_tooltip(Some(tooltip));
        }
    }
    let prefs_changed = {
        let mut last = state
            .last_window_prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if last.0 == theme && last.1 == companion_mode {
            false
        } else {
            *last = (theme.clone(), companion_mode.clone());
            true
        }
    };
    if prefs_changed {
        let prefs = serde_json::json!({
            "settings": {
                "theme": theme,
                "companionMode": companion_mode,
            }
        });
        let _ = app.emit_to("companion", "dashboard-updated", &prefs);
        let _ = app.emit_to("workbench", "dashboard-updated", &prefs);
    }
    if let Some(dashboard) = main_dashboard {
        let antigravity_accounts = state.antigravity_accounts.lock().await.clone();
        let _ = app.emit_to(
            "main",
            "dashboard-updated",
            DashboardPayload {
                dashboard,
                antigravity_accounts,
            },
        );
        state
            .main_published_version
            .store(version, Ordering::Release);
    }
}

fn close_taskbar_flyout(app: &tauri::AppHandle) {
    let state = state(app);
    state.companion_toast_seq.fetch_add(1, Ordering::AcqRel);
    state.companion_flyout_open.store(false, Ordering::Release);
    let _ = app.emit_to(
        "companion",
        "companion-flyout-state",
        serde_json::json!({"open": false, "mode": "taskbar"}),
    );
    if state.companion_taskbar_mode.load(Ordering::Acquire) {
        if let Some(window) = app.get_webview_window("companion") {
            companion::hide_companion_window(&window);
        }
    }
}

pub(crate) fn toggle_taskbar_companion(app: &tauri::AppHandle, anchor: taskbar::Rect) {
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = crate::state(&handle);
        if !state.pinned.load(Ordering::Relaxed) {
            if let Some(main_win) = handle.get_webview_window("main") {
                if main_win.is_visible().unwrap_or(false) {
                    hide_main_panel(&handle, &main_win);
                }
            }
        }
        let direct_target = {
            let dashboard = state.dashboard.lock().await;
            let tasks = &dashboard.desktop_tasks;
            if tasks.unread.len() == 1 {
                let t = &tasks.unread[0];
                Some((
                    "unread",
                    t.platform.clone(),
                    t.id.clone(),
                    Option::<String>::from(t.workspace_path.clone()),
                    Option::<String>::from(t.title.clone()),
                ))
            } else if tasks.unread.is_empty() && tasks.running.len() + tasks.background.len() == 1 {
                if let Some(t) = tasks.running.first() {
                    Some((
                        "running",
                        t.platform.clone(),
                        t.id.clone(),
                        Option::<String>::from(t.workspace_path.clone()),
                        Option::<String>::from(t.title.clone()),
                    ))
                } else {
                    tasks.background.first().map(|t| {
                        (
                            "background",
                            t.platform.clone(),
                            t.id.clone(),
                            Option::<String>::from(t.workspace_path.clone()),
                            Option::<String>::from(t.title.clone()),
                        )
                    })
                }
            } else {
                None
            }
        };
        if let Some((kind, platform, id, workspace_path, title)) = direct_target {
            close_taskbar_flyout(&handle);
            diagnostics::record(
                "companion-taskbar-direct-open",
                serde_json::json!({"kind": kind, "platform": &platform, "taskId": &id}),
            );
            let _ = open_desktop_task(handle, platform, id, workspace_path, title).await;
            return;
        }
        let next_open = !state.companion_flyout_open.load(Ordering::Acquire);
        state.companion_toast_seq.fetch_add(1, Ordering::AcqRel);
        state
            .companion_flyout_open
            .store(next_open, Ordering::Release);
        diagnostics::record(
            "companion-flyout-toggle",
            serde_json::json!({"open": next_open, "source": "taskbar"}),
        );
        if !next_open {
            let _ = handle.emit_to(
                "companion",
                "companion-flyout-state",
                serde_json::json!({"open": false, "mode": "taskbar"}),
            );
            if let Some(window) = handle.get_webview_window("companion") {
                companion::hide_companion_window(&window);
            }
            return;
        }
        let existed = handle.get_webview_window("companion").is_some();
        let Ok(window) = companion::ensure_companion_ready_hidden(&handle).await else {
            return;
        };
        let _ = window.set_ignore_cursor_events(false);
        let live_anchor = state.taskbar.tasks_anchor_rect().unwrap_or(anchor);
        let _ = companion::position_companion_at_taskbar(&handle, &window, Some(live_anchor));
        let _ = handle.emit_to(
            "companion",
            "companion-flyout-state",
            serde_json::json!({"open": true, "mode": "taskbar"}),
        );
        let _ = window.show();
        let _ = window.set_focus();
        if !existed {
            tokio::time::sleep(Duration::from_millis(180)).await;
            if crate::state(&handle)
                .companion_flyout_open
                .load(Ordering::Acquire)
            {
                let _ = handle.emit_to(
                    "companion",
                    "companion-flyout-state",
                    serde_json::json!({"open": true, "mode": "taskbar"}),
                );
            }
        }
    });
}

pub(crate) fn handle_taskbar_platform_click(
    app: &tauri::AppHandle,
    platform: &str,
    anchor: taskbar::Rect,
) {
    let handle = app.clone();
    let platform = platform.to_string();
    tauri::async_runtime::spawn(async move {
        let state = crate::state(&handle);
        let assistant = {
            let dashboard = state.dashboard.lock().await;
            dashboard
                .desktop_tasks
                .assistant
                .clone()
                .filter(|a| a.platform == platform)
        };
        if let Some(a) = assistant {
            close_taskbar_flyout(&handle);
            if !state.pinned.load(Ordering::Relaxed) {
                if let Some(main_win) = handle.get_webview_window("main") {
                    if main_win.is_visible().unwrap_or(false) {
                        hide_main_panel(&handle, &main_win);
                    }
                }
            }
            diagnostics::record(
                "taskbar-assistant-direct-open",
                serde_json::json!({"platform": &a.platform, "taskId": &a.id}),
            );
            let _ = open_desktop_task(handle, a.platform, a.id, a.workspace_path, Some(a.title)).await;
            return;
        }
        let open_handle = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            toggle_panel(&open_handle, &platform, anchor);
        });
    });
}

pub(crate) fn toggle_panel(app: &tauri::AppHandle, platform: &str, anchor: taskbar::Rect) {
    let handle = app.clone();
    let platform = platform.to_string();
    lifecycle::with_panel(app, move |window| toggle_existing_panel(&handle, &window, &platform, anchor));
}
fn toggle_existing_panel(app: &tauri::AppHandle, window: &tauri::WebviewWindow, platform: &str, anchor: taskbar::Rect) {
    let state = state(app);
    if state.companion_flyout_open.load(Ordering::Acquire) {
        close_taskbar_flyout(app);
    }
    let mut active = state
        .panel_platform
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if taskbar::hides_on_click(window.is_visible().unwrap_or(false), &active, platform) {
        hide_main_panel(app, window);
        return;
    }
    *active = platform.to_string();
    drop(active);
    let center_x = (anchor.left + anchor.right) as f64 / 2.0;
    let center_y = (anchor.top + anchor.bottom) as f64 / 2.0;
    if let Ok(Some(monitor)) = window.monitor_from_point(center_x, center_y) {
        let area = monitor.work_area();
        if let Ok(size) = window.outer_size() {
            let (x, y) = taskbar::panel_position(
                anchor,
                taskbar::Rect {
                    left: area.position.x,
                    top: area.position.y,
                    right: area.position.x + area.size.width as i32,
                    bottom: area.position.y + area.size.height as i32,
                },
                size.width as i32,
                size.height as i32,
            );
            let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
        }
    }
    let _ = app.emit_to("main", "open-platform", platform);
    show_panel(app, window);
}

#[tauri::command]
fn get_taskbar_status(app: tauri::AppHandle) -> taskbar::Status {
    app.try_state::<Arc<AppState>>().map(|s| s.taskbar.status()).unwrap_or_default()
}
#[tauri::command]
fn get_active_platform(app: tauri::AppHandle) -> String {
    if app.try_state::<Arc<AppState>>().is_none() { return "codex".into(); }
    state(&app)
        .panel_platform
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}
#[tauri::command]
fn set_active_platform(app: tauri::AppHandle, platform: String) -> Result<(), String> {
    if !["codex", "claude", "grok", "antigravity"].contains(&platform.as_str()) {
        return Err("平台无效。".into());
    }
    let switched_to_agy = platform == "antigravity";
    *state(&app)
        .panel_platform
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = platform;
    if switched_to_agy {
        tauri::async_runtime::spawn(refresh(app, quota::RefreshTrigger::PanelOpened));
    }
    Ok(())
}

async fn update_receiver(state: &AppState, settings: &settings::Settings) -> String {
    let mut receiver = state.receiver.lock().await;
    if !settings.actively_monitors_codex_memory() {
        if let Some(mut child) = receiver.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        return "未启用".into();
    }
    if let Some(child) = receiver.as_mut() {
        if matches!(child.try_wait(), Ok(None)) {
            return "接收中 · 127.0.0.1:4318".into();
        }
        *receiver = None;
    }
    let mut command = process::command(&state.helper, settings);
    command
        .arg("memory-receiver")
        .arg("--database")
        .arg(state.dir.join("memory-telemetry.sqlite"))
        .arg("--status-file")
        .arg(state.dir.join("memory-status.json"))
        .arg("--parent-pid")
        .arg(std::process::id().to_string());
    match command.spawn() {
        Ok(mut child) => {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if matches!(child.try_wait(), Ok(None)) {
                *receiver = Some(child);
                "接收中 · 127.0.0.1:4318".into()
            } else {
                "接收器启动失败，请检查 4318 端口是否被占用。".into()
            }
        }
        Err(_) => "Memory 接收器启动失败。".into(),
    }
}

fn weekly_resets(quotas: &quota::Quotas, now: i64) -> Vec<(&'static str, i64)> {
    let mut resets = Vec::new();
    for (platform, flag) in [
        ("codex", "--weekly-reset-ms"),
        ("claude", "--claude-weekly-reset-ms"),
        ("grok", "--grok-weekly-reset-ms"),
        ("antigravity", "--antigravity-weekly-reset-ms"),
    ] {
        if let Some(window) = quotas.get(platform).and_then(|q| q.weekly.as_ref()) {
            if let Some(reset) = window
                .resets_at_ms
                .zip(window.window_minutes)
                .filter(|(_, minutes)| *minutes == 10080)
                .map(|(end, minutes)| end - minutes * 60000)
                .filter(|start| *start > 0 && *start <= now && now - *start <= 8 * 86400000)
            {
                resets.push((flag, reset));
            }
        }
    }
    resets
}

async fn local_activity(
    state: &AppState,
    settings: &settings::Settings,
    resets: &[(&str, i64)],
) -> Result<ActivitySnapshot, String> {
    let mut request = SnapshotRequest {
        days: 30,
        platform_roots: PlatformRoots {
            codex_home: Some(settings.root("codex")),
            claude_home: Some(settings.root("claude")),
            grok_home: Some(settings.root("grok")),
            antigravity_home: Some(settings.root("antigravity")),
        },
        statistics_time_zone: StatisticsTimeZone::Utc,
        antigravity_profiles: Some(state.dir.join(quota::ANTIGRAVITY_PROFILES_FILE)),
        antigravity_ledger: Some(state.dir.join("antigravity-message-ledger.json")),
        memory_database: {
            let database = state.dir.join("memory-telemetry.sqlite");
            database.is_file().then_some(database)
        },
        ..Default::default()
    };
    for &(flag, reset) in resets {
        match flag {
            "--weekly-reset-ms" => request.weekly_reset_ms = Some(reset),
            "--claude-weekly-reset-ms" => request.claude_weekly_reset_ms = Some(reset),
            "--grok-weekly-reset-ms" => request.grok_weekly_reset_ms = Some(reset),
            "--antigravity-weekly-reset-ms" => request.antigravity_weekly_reset_ms = Some(reset),
            _ => {}
        }
    }
    let engine = state.snapshot_engine.clone();
    let snapshot = tokio::time::timeout(
        Duration::from_secs(120),
        tauri::async_runtime::spawn_blocking(move || engine.generate(&request)),
    )
    .await
    .map_err(|_| "本地数据读取超时，请稍后重试。".to_string())?
    .map_err(|_| "本地统计线程执行失败。".to_string())?
    .map_err(|err| format!("本地统计失败：{err}"))?;
    if snapshot.schema_version != tokenbar_helper::SCHEMA_VERSION || snapshot.timezone != "UTC" {
        return Err("Helper 版本或统计时区不匹配。".into());
    }
    Ok(snapshot)
}

async fn handle_antigravity_file_account_switch(app: tauri::AppHandle) {
    let state = state(&app);
    let _guard = state.refresh_lock.lock().await;
    let Some((acct_id, acct_label)) = quota::read_antigravity_account_from_files() else {
        return;
    };
    let profiles_existed_before = state.dir.join(quota::ANTIGRAVITY_PROFILES_FILE).is_file();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut agy_accounts = state.antigravity_accounts.lock().await.clone();
    let (mut settings, mut quotas) = {
        let dashboard = state.dashboard.lock().await;
        (dashboard.settings.clone(), dashboard.quotas.clone())
    };
    if !quota::reconcile_antigravity_account_from_files(
        &state.dir,
        &mut agy_accounts,
        &mut quotas,
        acct_id.clone(),
        acct_label.clone(),
        now_ms,
    ) {
        return;
    }
    *state.antigravity_accounts.lock().await = agy_accounts.clone();
    if !profiles_existed_before && !agy_accounts.is_empty() {
        let mut dashboard = state.dashboard.lock().await;
        if dashboard
            .settings
            .platform_sync_scopes
            .get("antigravity")
            .map(String::as_str)
            == Some("local")
        {
            dashboard
                .settings
                .platform_sync_scopes
                .insert("antigravity".into(), "account".into());
            let _ = settings::save(&state.dir, &dashboard.settings);
            settings = dashboard.settings.clone();
        }
    }
    diagnostics::record(
        "antigravity-static-account-switched",
        serde_json::json!({
            "activeAccountId": acct_id,
            "accountLabel": acct_label,
        }),
    );
    let resets = weekly_resets(&quotas, now_ms);
    let activity = local_activity(&state, &settings, &resets).await;
    {
        let mut dashboard = state.dashboard.lock().await;
        dashboard.quotas = quotas.clone();
        if let Ok(snapshot) = activity {
            dashboard.snapshot = Some(snapshot);
        }
    }
    if let Ok(bytes) = serde_json::to_vec(&quotas) {
        let _ = tokio::fs::write(state.dir.join("quota-cache.json"), bytes).await;
    }
    publish(&app, &state).await;
}

async fn refresh(app: tauri::AppHandle, trigger: quota::RefreshTrigger) {
    let state = state(&app);
    let mut attempts = if trigger == quota::RefreshTrigger::Timer {
        let Ok(guard) = state.refresh_lock.try_lock() else {
            return;
        };
        guard
    } else {
        state.refresh_lock.lock().await
    };
    let scan_start = chrono::Utc::now().timestamp_millis();
    if trigger == quota::RefreshTrigger::PanelOpened {
        let dashboard = state.dashboard.lock().await;
        let snapshot_fresh = dashboard
            .snapshot
            .as_ref()
            .is_some_and(|s| scan_start - s.generated_at_ms <= 60_000);
        let due_now = quota::due_platforms(
            &dashboard.settings,
            &dashboard.desktop_tasks,
            dashboard.snapshot.as_ref(),
            &attempts,
            scan_start,
            trigger,
        );
        if snapshot_fresh && due_now.is_empty() {
            return;
        }
    }
    let started = std::time::Instant::now();
    diagnostics::record("refresh-started", serde_json::json!({"trigger":trigger}));
    let profiles_existed_before = state.dir.join(quota::ANTIGRAVITY_PROFILES_FILE).is_file();
    let (mut settings, mut quotas, initial_quotas, cached_fresh_snapshot) = {
        let mut dashboard = state.dashboard.lock().await;
        dashboard.refreshing = true;
        dashboard.error = None;
        let fresh_snap = (trigger == quota::RefreshTrigger::PanelOpened)
            .then(|| {
                dashboard
                    .snapshot
                    .as_ref()
                    .filter(|s| scan_start - s.generated_at_ms <= 60_000)
                    .cloned()
            })
            .flatten();
        let initial_quotas = dashboard.quotas.clone();
        (
            dashboard.settings.clone(),
            initial_quotas.clone(),
            initial_quotas,
            fresh_snap,
        )
    };
    let mut agy_accounts = state.antigravity_accounts.lock().await.clone();
    if settings.show_antigravity {
        if let Some((acct_id, acct_label)) = quota::read_antigravity_account_from_files() {
            if quota::reconcile_antigravity_account_from_files(
                &state.dir,
                &mut agy_accounts,
                &mut quotas,
                acct_id,
                acct_label,
                scan_start,
            ) {
                *state.antigravity_accounts.lock().await = agy_accounts.clone();
                if !profiles_existed_before && !agy_accounts.is_empty() {
                    let mut dashboard = state.dashboard.lock().await;
                    if dashboard
                        .settings
                        .platform_sync_scopes
                        .get("antigravity")
                        .map(String::as_str)
                        == Some("local")
                    {
                        dashboard
                            .settings
                            .platform_sync_scopes
                            .insert("antigravity".into(), "account".into());
                        let _ = settings::save(&state.dir, &dashboard.settings);
                        settings = dashboard.settings.clone();
                    }
                }
            }
        }
    }
    let prev_active_agy_id = agy_accounts
        .iter()
        .find(|entry| entry.is_active)
        .map(|entry| entry.account_id.clone());
    publish(&app, &state).await;
    let memory_status = update_receiver(&state, &settings).await;
    let resets = weekly_resets(&quotas, scan_start);
    let reused_existing_snapshot = cached_fresh_snapshot.is_some();
    let initial = if trigger == quota::RefreshTrigger::Manual {
        None
    } else if let Some(existing) = cached_fresh_snapshot {
        Some(Ok(existing))
    } else {
        Some(local_activity(&state, &settings, &resets).await)
    };
    let now = chrono::Utc::now().timestamp_millis();
    let platforms = {
        let dashboard = state.dashboard.lock().await;
        quota::due_platforms(
            &settings,
            &dashboard.desktop_tasks,
            initial.as_ref().and_then(|r| r.as_ref().ok()),
            &attempts,
            now,
            trigger,
        )
    };
    diagnostics::record("quota-refresh-decision", serde_json::json!({"trigger":trigger,"platforms":platforms}));
    if !platforms.is_empty() {
        for &platform in &platforms {
            attempts.insert(platform, now);
        }
        quota::refresh(
            &settings,
            &mut quotas,
            &mut agy_accounts,
            &state.dir,
            &platforms,
        )
        .await;
        *state.antigravity_accounts.lock().await = agy_accounts.clone();
    }
    let updated_resets = weekly_resets(&quotas, scan_start);
    let new_active_agy_id = agy_accounts
        .iter()
        .find(|entry| entry.is_active)
        .map(|entry| entry.account_id.clone());
    let initial_agy_active = initial
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .and_then(|snap| snap.sources.iter().find(|s| s.platform == "antigravity"))
        .and_then(|s| s.active_account_id.clone());
    let (result, should_sync) = match initial {
        Some(result)
            if updated_resets == resets
                && new_active_agy_id == prev_active_agy_id
                && initial_agy_active == new_active_agy_id =>
        {
            (result, !reused_existing_snapshot)
        }
        _ => (local_activity(&state, &settings, &updated_resets).await, true),
    };
    let fresh_snapshot = result.as_ref().ok().cloned();
    diagnostics::record("refresh-finished", serde_json::json!({"trigger":trigger,"success":result.is_ok(),"elapsedMs":started.elapsed().as_millis()}));
    {
        let mut dashboard = state.dashboard.lock().await;
        dashboard.quotas = quotas.clone();
        dashboard.memory_status = memory_status;
        match result {
            Ok(snapshot) => dashboard.snapshot = Some(snapshot),
            Err(error) => dashboard.error = Some(error),
        }
    }
    publish(&app, &state).await;
    diagnostics::record("sync-decision", serde_json::json!({
        "enabled": settings.sync_enabled,
        "shouldSync": should_sync,
        "hasSnapshot": fresh_snapshot.is_some(),
    }));
    if settings.sync_enabled && should_sync {
            state.dashboard.lock().await.sync_status = "正在同步上传、下载记录…".into();
            publish(&app, &state).await;
            let directory = state.dir.clone();
            let sync_settings = settings.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                sync_state::round(&directory, &sync_settings, fresh_snapshot.as_ref())
            })
            .await;
            let mut dashboard = state.dashboard.lock().await;
            match result {
                Ok(Ok(outcome)) => {
                    dashboard.sync_status = outcome.status;
                    dashboard.remote_snapshots = outcome.remotes;
                }
                Ok(Err(error)) => dashboard.sync_status = error,
                Err(_) => dashboard.sync_status = "同步任务未完成。".into(),
            }
    }
    state.dashboard.lock().await.refreshing = false;
    // Quota contains percentages and timestamps only. Session content stays in memory.
    if quotas != initial_quotas {
        if let Ok(bytes) = serde_json::to_vec(&quotas) {
            let _ = tokio::fs::write(state.dir.join("quota-cache.json"), bytes).await;
        }
    }
    publish(&app, &state).await;
}

#[tauri::command]
async fn get_window_prefs(app: tauri::AppHandle) -> WindowPrefs {
    while app.try_state::<Arc<AppState>>().is_none() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let state = state(&app);
    let dashboard = state.dashboard.lock().await;
    WindowPrefs {
        theme: dashboard.settings.theme.clone(),
        companion_mode: dashboard.settings.companion_mode.clone(),
    }
}

#[tauri::command]
async fn get_dashboard(app: tauri::AppHandle, window: tauri::WebviewWindow) -> DashboardPayload {
    while app.try_state::<Arc<AppState>>().is_none() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let state = state(&app);
    let version = state.dashboard_version.load(Ordering::Acquire);
    let dashboard = state.dashboard.lock().await.clone();
    let antigravity_accounts = state.antigravity_accounts.lock().await.clone();
    if window.label() == "main" {
        state
            .main_published_version
            .store(version, Ordering::Release);
    }
    DashboardPayload {
        dashboard,
        antigravity_accounts,
    }
}
#[tauri::command]
fn refresh_dashboard(app: tauri::AppHandle, automatic: Option<bool>) {
    let trigger = if automatic.unwrap_or(false) {
        quota::RefreshTrigger::PanelOpened
    } else {
        quota::RefreshTrigger::Manual
    };
    tauri::async_runtime::spawn(refresh(app, trigger));
}
#[tauri::command]
async fn save_settings(
    app: tauri::AppHandle,
    settings: settings::Settings,
    sync_token: Option<String>,
) -> Result<(), String> {
    settings.validate()?;
    let state = state(&app);
    let mut attempts = state.refresh_lock.lock().await;
    let old = state.dashboard.lock().await.settings.clone();
    let token_changed = sync_token.as_ref().is_some_and(|v| !v.is_empty());
    if settings.sync_enabled
        && !sync::has_token(&state.dir)
        && sync_token.as_ref().is_none_or(|v| v.is_empty())
    {
        return Err("启用同步前请填写访问令牌。".into());
    }
    let manager = app.autolaunch();
    if settings.autostart != old.autostart {
        if settings.autostart {
            manager.enable()
        } else {
            manager.disable()
        }
        .map_err(|_| "无法更新开机启动设置。")?;
    }
    if let Err(error) = settings::save(&state.dir, &settings) {
        if old.autostart {
            let _ = manager.enable();
        } else {
            let _ = manager.disable();
        }
        return Err(error);
    }
    if let Some(token) = sync_token.filter(|v| !v.is_empty()) {
        if let Err(error) = sync::save_token(&state.dir, token) {
            let _ = settings::save(&state.dir, &old);
            if old.autostart {
                let _ = manager.enable();
            } else {
                let _ = manager.disable();
            }
            return Err(error);
        }
    }
    {
        let mut dashboard = state.dashboard.lock().await;
        if old.codex_home != settings.codex_home
            || old.claude_home != settings.claude_home
            || old.grok_home != settings.grok_home
            || old.antigravity_home != settings.antigravity_home
        {
            dashboard.snapshot = None;
            dashboard.quotas.clear();
            attempts.clear();
        }
        if !settings.sync_enabled || old.sync_endpoint != settings.sync_endpoint || token_changed {
            dashboard.remote_snapshots.clear();
            dashboard.sync_status = if settings.sync_enabled {
                "等待同步".into()
            } else {
                "未启用".into()
            };
        }
        if old.antigravity_home != settings.antigravity_home {
            state.antigravity_accounts.lock().await.clear();
        }
        dashboard.settings = settings.clone();
    }
    {
        let mut active = state.panel_platform.lock().unwrap_or_else(|e| e.into_inner());
        if !settings.is_platform_enabled(&active) {
            if let Some(fallback) = settings.first_enabled_platform() {
                *active = fallback.to_string();
            }
        }
    }
    drop(attempts);
    let platforms_changed = old.show_codex != settings.show_codex
        || old.show_claude != settings.show_claude
        || old.show_grok != settings.show_grok
        || old.show_antigravity != settings.show_antigravity;
    if platforms_changed {
        let _ = poll_desktop_tasks_now(&app).await;
    }
    state
        .companion_taskbar_mode
        .store(settings.companion_mode == "taskbar", Ordering::Release);
    state
        .show_companion
        .store(settings.show_companion, Ordering::Release);
    state
        .show_antigravity
        .store(settings.show_antigravity, Ordering::Release);
    if old.companion_mode != settings.companion_mode || old.show_companion != settings.show_companion {
        state.companion_toast_seq.fetch_add(1, Ordering::AcqRel);
        state.companion_flyout_open.store(false, Ordering::Release);
        if settings.companion_mode == "taskbar" {
            let _ = app.emit_to(
                "companion",
                "companion-flyout-state",
                serde_json::json!({"open": false, "mode": "taskbar"}),
            );
            if settings.show_companion {
                if let Ok(window) = companion::ensure_companion_ready_hidden(&app).await {
                    companion::hide_companion_window(&window);
                }
            } else if let Some(window) = app.get_webview_window("companion") {
                companion::hide_companion_window(&window);
            }
        } else {
            let _ = app.emit_to(
                "companion",
                "companion-flyout-state",
                serde_json::json!({"open": false, "mode": "floating"}),
            );
            let _ = companion::ensure_companion_window(&app, settings.show_companion, false).await;
        }
    }
    if old.theme != settings.theme {
        lifecycle::sync_window_themes(&app, &settings.theme);
    }
    state.timer_changed.notify_one();
    publish(&app, &state).await;
    tauri::async_runtime::spawn(refresh(app, quota::RefreshTrigger::Timer));
    Ok(())
}

#[tauri::command]
async fn set_sync_scope(app: tauri::AppHandle, all_devices: bool) -> Result<(), String> {
    let state = state(&app);
    {
        let mut dashboard = state.dashboard.lock().await;
        let mut settings = dashboard.settings.clone();
        settings.sync_all_devices = all_devices;
        settings::save(&state.dir, &settings)?;
        dashboard.settings = settings;
    }
    publish(&app, &state).await;
    Ok(())
}

#[tauri::command]
async fn set_platform_sync_scope(
    app: tauri::AppHandle,
    platform: String,
    scope: String,
) -> Result<(), String> {
    if !["codex", "claude", "grok", "antigravity"].contains(&platform.as_str()) {
        return Err("平台无效。".into());
    }
    if !["account", "local", "all"].contains(&scope.as_str()) {
        return Err("统计范围无效。".into());
    }
    let state = state(&app);
    {
        let mut dashboard = state.dashboard.lock().await;
        let mut settings = dashboard.settings.clone();
        settings
            .platform_sync_scopes
            .insert(platform.clone(), scope.clone());
        settings::save(&state.dir, &settings)?;
        dashboard.settings = settings;
    }
    diagnostics::record(
        "platform-sync-scope-updated",
        serde_json::json!({"platform": platform, "scope": scope}),
    );
    publish(&app, &state).await;
    Ok(())
}
#[tauri::command]
fn set_pinned(app: tauri::AppHandle, pinned: bool) -> Result<(), String> {
    state(&app).pinned.store(pinned, Ordering::Relaxed);
    app.get_webview_window("main")
        .ok_or("窗口不可用。")?
        .set_always_on_top(pinned)
        .map_err(|e| e.to_string())
}

fn find_request<'a>(requests: &'a [RequestSummary], id: &str) -> Option<&'a RequestSummary> {
    for request in requests {
        if request.id == id {
            return Some(request);
        }
        if let Some(found) = find_request(&request.contributions, id) {
            return Some(found);
        }
    }
    None
}
#[tauri::command]
async fn request_detail(
    app: tauri::AppHandle,
    platform: String,
    session_id: String,
    request_id: String,
) -> Result<RequestDetail, String> {
    let state = state(&app);
    let (settings, request) = {
        let dashboard = state.dashboard.lock().await;
        let session = dashboard
            .snapshot
            .as_ref()
            .and_then(|s| {
                s.sessions
                    .iter()
                    .find(|s| s.platform == platform && s.id == session_id)
            })
            .ok_or("会话已更新，请重新打开。")?;
        let request =
            find_request(&session.requests, &request_id).ok_or("请求已更新，请重新打开。")?;
        (dashboard.settings.clone(), request.clone())
    };
    let path = request
        .session_path
        .as_ref()
        .ok_or("此请求没有本地详情。")?;
    let mut command = process::command(&state.helper, &settings);
    command
        .args([
            "request-detail",
            "--platform",
            &platform,
            "--session-path",
            path,
            "--start-ms",
        ])
        .arg(request.started_at_ms.to_string())
        .arg("--end-ms")
        .arg(request.ended_at_ms.to_string());
    let bytes = process::capture(command, 30).await?;
    serde_json::from_slice(&bytes).map_err(|_| "请求详情格式无效。".into())
}
#[tauri::command]
fn copy_text(app: tauri::AppHandle, text: String) -> Result<(), String> {
    if text.len() > 4 * 1024 * 1024 {
        return Err("复制内容过长。".into());
    }
    app.clipboard()
        .write_text(text)
        .map_err(|_| "无法写入剪贴板。".into())
}
#[tauri::command]
async fn open_session(
    app: tauri::AppHandle,
    platform: String,
    session_id: String,
) -> Result<(), String> {
    let state = state(&app);
    let dashboard = state.dashboard.lock().await;
    let session = dashboard
        .snapshot
        .as_ref()
        .and_then(|s| {
            s.sessions
                .iter()
                .find(|s| s.platform == platform && s.id == session_id)
        })
        .ok_or("会话不可用。")?;
    match platform.as_str() {
        "codex" => {
            let id = companion::codex_thread_id(&session.id).ok_or("会话标识无效。")?;
            app.opener()
                .open_url(format!("codex://threads/{id}"), None::<&str>)
                .map_err(|_| "无法打开客户端，请确认已安装并注册应用链接。".into())
        }
        "claude" => {
            let url = if session.id.starts_with("local_") {
                format!("claude://code/continue?session={}", session.id)
            } else if let Some(desktop_id) =
                tokenbar_helper::claude::resolve_claude_desktop_session_id(&session.id, None)
            {
                format!("claude://code/continue?session={desktop_id}")
            } else {
                "claude://claude.ai/local_sessions".to_string()
            };
            app.opener()
                .open_url(url, None::<&str>)
                .map_err(|_| "无法打开客户端，请确认已安装并注册应用链接。".into())
        }
        "antigravity" => {
            let workspace = session
                .workspace_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("此会话未记录可打开的工作区目录。")?;
            if !std::path::Path::new(workspace).exists() {
                return Err("会话记录的工作区目录不存在。".into());
            }
            if let Some(exe) = find_antigravity_binary() {
                let mut cmd = std::process::Command::new(exe);
                cmd.arg(workspace);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
                }
                cmd.spawn().map_err(|_| "无法启动 Antigravity。")?;
                return Ok(());
            }
            app.opener()
                .open_path(workspace, None::<&str>)
                .map_err(|_| "无法打开工作区目录。".into())
        }
        _ => Err("请复制会话标识，在 Grok Build 中使用 --resume 恢复会话。".into()),
    }
}

#[tauri::command]
fn open_workbench(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("workbench") {
        let _ = app.emit_to("workbench", "workbench-opened", ());
        let _ = window.show();
        let _ = window.set_focus();
        return Ok(());
    }
    Err("上下文工作台窗口不可用。".into())
}

#[tauri::command]
async fn workbench_list(app: tauri::AppHandle) -> Result<WorkbenchIndex, String> {
    let state = state(&app);
    let settings = state.dashboard.lock().await.settings.clone();
    let mut command = process::command(&state.helper, &settings);
    command.args(["context-workbench", "list"]);
    let bytes = process::capture(command, 60).await?;
    serde_json::from_slice(&bytes).map_err(|_| "工作台会话列表格式无效。".into())
}

#[tauri::command]
async fn workbench_show(
    app: tauri::AppHandle,
    platform: String,
    session_id: String,
) -> Result<WorkbenchDocument, String> {
    let state = state(&app);
    let settings = state.dashboard.lock().await.settings.clone();
    let mut command = process::command(&state.helper, &settings);
    command.args([
        "context-workbench",
        "show",
        "--platform",
        &platform,
        "--session-id",
        &session_id,
    ]);
    let bytes = process::capture(command, 60).await?;
    serde_json::from_slice(&bytes).map_err(|_| "工作台会话详情格式无效。".into())
}

fn has_completed_desktop_task(
    previous: &DesktopTaskSnapshot,
    next: &DesktopTaskSnapshot,
    platform: &str,
    app_running: bool,
) -> bool {
    if previous.generated_at_ms <= 0 || !app_running {
        return false;
    }
    let finished_running = previous.running.iter().any(|task| {
        task.platform == platform
            && !next
                .running
                .iter()
                .any(|curr| curr.platform == platform && curr.id == task.id)
    });
    if finished_running {
        return true;
    }
    next.unread.iter().any(|task| {
        task.platform == platform
            && task.completed_at_ms >= previous.generated_at_ms - 10_000
            && !previous.unread.iter().any(|prev| {
                prev.platform == platform
                    && prev.id == task.id
                    && prev.completed_at_ms == task.completed_at_ms
            })
    })
}

fn schedule_task_completed_refresh(app: &tauri::AppHandle, platforms: &[&'static str]) {
    let state = state(app);
    let prev = state.task_refresh_state.fetch_update(
        Ordering::AcqRel,
        Ordering::Acquire,
        |curr| {
            Some(match curr {
                TASK_REFRESH_IDLE => TASK_REFRESH_SCHEDULED,
                _ => TASK_REFRESH_PENDING,
            })
        },
    );
    if prev != Ok(TASK_REFRESH_IDLE) {
        return;
    }
    diagnostics::record(
        "task-completed-refresh-scheduled",
        serde_json::json!({ "platforms": platforms }),
    );
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let wait_ms = {
                let s = crate::state(&handle);
                let now_ms = chrono::Utc::now().timestamp_millis();
                let last_ms = s.last_task_refresh_ms.load(Ordering::Acquire);
                let remaining_cooldown = if last_ms > 0 {
                    (TASK_REFRESH_COOLDOWN_MS - (now_ms - last_ms)).max(0) as u64
                } else {
                    0
                };
                TASK_REFRESH_DEBOUNCE_MS.max(remaining_cooldown)
            };
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            let s = crate::state(&handle);
            if s.exiting.load(Ordering::Acquire) {
                s.task_refresh_state
                    .store(TASK_REFRESH_IDLE, Ordering::Release);
                return;
            }
            // Coalesce any completions received during debounce into this refresh run.
            s.task_refresh_state
                .store(TASK_REFRESH_SCHEDULED, Ordering::Release);
            refresh(handle.clone(), quota::RefreshTrigger::TaskCompleted).await;
            let s = crate::state(&handle);
            s.last_task_refresh_ms
                .store(chrono::Utc::now().timestamp_millis(), Ordering::Release);
            if s.exiting.load(Ordering::Acquire) {
                s.task_refresh_state
                    .store(TASK_REFRESH_IDLE, Ordering::Release);
                return;
            }
            if s.task_refresh_state
                .compare_exchange(
                    TASK_REFRESH_SCHEDULED,
                    TASK_REFRESH_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    });
}

async fn poll_desktop_tasks_now(app: &tauri::AppHandle) -> DesktopTaskSnapshot {
    while app.try_state::<Arc<AppState>>().is_none() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let state = state(app);
    let (codex_root, antigravity_root, claude_root, show_codex, show_antigravity, show_claude, notify_cache_expiry) = {
        let dashboard = state.dashboard.lock().await;
        let s = &dashboard.settings;
        (
            s.root("codex"),
            s.root("antigravity"),
            s.root("claude"),
            s.show_codex,
            s.show_antigravity,
            s.show_claude,
            s.show_antigravity && s.notify_cache_expiry,
        )
    };
    let worker = state.clone();
    let polled = tauri::async_runtime::spawn_blocking(move || {
        let events = companion::drain_foreground_events();
        let fg = companion::foreground_platform();
        let (agy_running, agy_launched, claude_running, claude_launched) =
            match (show_antigravity, show_claude) {
                (true, true) => {
                    let states = companion::app_process_states(&["Antigravity.exe", "claude.exe"]);
                    (states[0].0, states[0].1, states[1].0, states[1].1)
                }
                (true, false) => {
                    let states = companion::app_process_states(&["Antigravity.exe"]);
                    (states[0].0, states[0].1, false, None)
                }
                (false, true) => {
                    let states = companion::app_process_states(&["claude.exe"]);
                    (false, None, states[0].0, states[0].1)
                }
                (false, false) => (false, None, false, None),
            };
        let now_ms = chrono::Utc::now().timestamp_millis();
        let (snap, cache_alerts) = {
            let mut monitor = worker
                .task_monitor
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut enabled = Vec::with_capacity(3);
            if show_antigravity {
                enabled.push("antigravity");
            }
            if show_codex {
                enabled.push("codex");
            }
            if show_claude {
                enabled.push("claude");
            }
            monitor.set_enabled_platforms(enabled);
            for (platform, at) in events {
                monitor.record_foreground(platform, at);
            }
            // Sampling keeps the visit state right even if the hook missed a switch.
            monitor.record_foreground(fg, now_ms);
            monitor.set_app_state("antigravity", agy_running, agy_launched);
            monitor.set_app_state("claude", claude_running, claude_launched);
            let snap = monitor.poll(&codex_root, &antigravity_root, &claude_root, now_ms);
            let alerts = if notify_cache_expiry {
                monitor.poll_agy_cache_expiry(&antigravity_root, now_ms)
            } else {
                Vec::new()
            };
            (snap, alerts)
        };
        if !cache_alerts.is_empty() {
            deliver_windows_cache_expiry_alerts(&worker, &cache_alerts, now_ms);
        }
        (snap, agy_running, claude_running)
    })
    .await;
    let Ok((snapshot, agy_running, claude_running)) = polled else {
        return state.dashboard.lock().await.desktop_tasks.clone();
    };
    let (changed, completed_platforms) = {
        let mut dashboard = state.dashboard.lock().await;
        let mut completed = Vec::new();
        if show_antigravity
            && has_completed_desktop_task(
                &dashboard.desktop_tasks,
                &snapshot,
                "antigravity",
                agy_running,
            )
        {
            completed.push("antigravity");
        }
        if show_codex
            && has_completed_desktop_task(&dashboard.desktop_tasks, &snapshot, "codex", true)
        {
            completed.push("codex");
        }
        if show_claude
            && has_completed_desktop_task(
                &dashboard.desktop_tasks,
                &snapshot,
                "claude",
                claude_running,
            )
        {
            completed.push("claude");
        }
        let changed = dashboard.desktop_tasks.assistant != snapshot.assistant
            || dashboard.desktop_tasks.assistant_tasks != snapshot.assistant_tasks
            || dashboard.desktop_tasks.running != snapshot.running
            || dashboard.desktop_tasks.background != snapshot.background
            || dashboard.desktop_tasks.unread != snapshot.unread
            || dashboard.desktop_tasks.recent != snapshot.recent
            || dashboard.desktop_tasks.by_platform != snapshot.by_platform;
        if changed {
            dashboard.desktop_tasks = snapshot.clone();
            state.taskbar.update(&dashboard);
        } else {
            dashboard.desktop_tasks.generated_at_ms = snapshot.generated_at_ms;
        }
        (changed, completed)
    };
    if changed {
        let _ = app.emit_to("companion", "desktop-tasks-updated", &snapshot);
    }
    if !completed_platforms.is_empty() {
        schedule_task_completed_refresh(app, &completed_platforms);
    }
    snapshot
}

#[tauri::command]
async fn get_desktop_tasks(app: tauri::AppHandle) -> DesktopTaskSnapshot {
    poll_desktop_tasks_now(&app).await
}

fn deliver_windows_cache_expiry_alerts(
    state: &AppState,
    alerts: &[DesktopCacheExpiryAlert],
    now_ms: i64,
) {
    for alert in alerts {
        let delivered = send_windows_cache_expiry_toast(alert);
        diagnostics::record(
            "cache-expiry-reminder",
            serde_json::json!({
                "sessionId": alert.id,
                "tokens": alert.prompt_tokens,
                "idleMinutes": alert.idle_minutes,
                "reasons": alert.reasons,
                "delivered": delivered,
            }),
        );
        let mut monitor = state
            .task_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        monitor.mark_agy_cache_expiry_notified(&alert.id, alert.last_turn_ms, delivered, now_ms);
    }
}

#[cfg(windows)]
fn send_windows_cache_expiry_toast(alert: &DesktopCacheExpiryAlert) -> bool {
    use std::os::windows::process::CommandExt;
    let k_tokens = ((alert.prompt_tokens as f64) / 1_000.0).round() as i64;
    let short_title: String = alert.title.chars().take(36).collect();
    let title = "AGY 会话缓存即将过期";
    let body = format!(
        "{short_title}（{k_tokens}k tokens）\n已闲置 {} 分钟（约 {} 分钟后缓存失效），如需继续推进可趁热回复。",
        alert.idle_minutes, alert.approx_remaining_minutes
    );
    let ps_script = concat!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; ",
        "[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null; ",
        "$xml = New-Object Windows.Data.Xml.Dom.XmlDocument; ",
        "$t1 = [System.Security.SecurityElement]::Escape($env:TOKENBAR_TOAST_TITLE); ",
        "$t2 = [System.Security.SecurityElement]::Escape($env:TOKENBAR_TOAST_BODY); ",
        "$xml.LoadXml(\"<toast><visual><binding template='ToastGeneric'><text>$t1</text><text>$t2</text></binding></visual></toast>\"); ",
        "$toast = [Windows.UI.Notifications.ToastNotification]::new($xml); ",
        "[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Antigravity').Show($toast)"
    );
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", ps_script])
        .env("TOKENBAR_TOAST_TITLE", title)
        .env("TOKENBAR_TOAST_BODY", body)
        .creation_flags(0x08000000)
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(windows))]
fn send_windows_cache_expiry_toast(_alert: &DesktopCacheExpiryAlert) -> bool {
    false
}

#[tauri::command]
async fn open_desktop_task(
    app: tauri::AppHandle,
    platform: String,
    task_id: String,
    workspace_path: Option<String>,
    title: Option<String>,
) -> Result<(), String> {
    let state = state(&app);
    let now_ms = chrono::Utc::now().timestamp_millis();
    {
        let mut monitor = state
            .task_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        monitor.mark_opened(&platform, &task_id, now_ms);
    }
    let antigravity_root = state.dashboard.lock().await.settings.root("antigravity");
    let opened = companion::open_task_session(
        &app,
        &platform,
        &task_id,
        workspace_path.as_deref(),
        title.as_deref(),
        &antigravity_root,
    );
    let _ = poll_desktop_tasks_now(&app).await;
    opened
}

#[tauri::command]
async fn mark_task_read(
    app: tauri::AppHandle,
    platform: String,
    task_id: String,
) -> DesktopTaskSnapshot {
    let state = state(&app);
    let now_ms = chrono::Utc::now().timestamp_millis();
    {
        let mut monitor = state
            .task_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        monitor.dismiss(&platform, &task_id, now_ms);
    }
    if platform == "antigravity" {
        let agy_root = state.dashboard.lock().await.settings.root("antigravity");
        let cid = task_id.clone();
        std::thread::spawn(move || {
            companion::sync_antigravity_read_annotation(&agy_root, &cid);
        });
    }
    poll_desktop_tasks_now(&app).await
}

#[tauri::command]
async fn mark_all_tasks_read(app: tauri::AppHandle) -> DesktopTaskSnapshot {
    let state = state(&app);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let unread_agy_ids: Vec<String> = {
        let dashboard = state.dashboard.lock().await;
        dashboard
            .desktop_tasks
            .unread
            .iter()
            .filter(|t| t.platform == "antigravity")
            .map(|t| t.id.clone())
            .collect()
    };
    {
        let mut monitor = state
            .task_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        monitor.dismiss_all(now_ms);
    }
    if !unread_agy_ids.is_empty() {
        let agy_root = state.dashboard.lock().await.settings.root("antigravity");
        std::thread::spawn(move || {
            for cid in unread_agy_ids {
                companion::sync_antigravity_read_annotation(&agy_root, &cid);
            }
        });
    }
    poll_desktop_tasks_now(&app).await
}

#[tauri::command]
async fn toggle_companion(app: tauri::AppHandle) -> Result<bool, String> {
    let state = state(&app);
    let mode = state.dashboard.lock().await.settings.companion_mode.clone();
    if mode == "taskbar" {
        if !state.pinned.load(Ordering::Relaxed) {
            if let Some(main_win) = app.get_webview_window("main") {
                if main_win.is_visible().unwrap_or(false) {
                    hide_main_panel(&app, &main_win);
                }
            }
        }
        let next_open = !state.companion_flyout_open.load(Ordering::Acquire);
        state.companion_toast_seq.fetch_add(1, Ordering::AcqRel);
        state
            .companion_flyout_open
            .store(next_open, Ordering::Release);
        diagnostics::record(
            "companion-flyout-toggle",
            serde_json::json!({"open": next_open, "source": "command"}),
        );
        if !next_open {
            let _ = app.emit_to(
                "companion",
                "companion-flyout-state",
                serde_json::json!({"open": false, "mode": "taskbar"}),
            );
            if let Some(window) = app.get_webview_window("companion") {
                companion::hide_companion_window(&window);
            }
            return Ok(false);
        }
        let need_enable = {
            let mut dashboard = state.dashboard.lock().await;
            if !dashboard.settings.show_companion {
                dashboard.settings.show_companion = true;
                state.show_companion.store(true, Ordering::Release);
                let _ = settings::save(&state.dir, &dashboard.settings);
                true
            } else {
                false
            }
        };
        if need_enable {
            publish(&app, &state).await;
        }
        let existed = app.get_webview_window("companion").is_some();
        let window = companion::ensure_companion_ready_hidden(&app).await?;
        let _ = window.set_ignore_cursor_events(false);
        let _ = companion::position_companion_at_taskbar(&app, &window, None);
        let _ = app.emit_to(
            "companion",
            "companion-flyout-state",
            serde_json::json!({"open": true, "mode": "taskbar"}),
        );
        let _ = window.show();
        let _ = window.set_focus();
        if !existed {
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(180)).await;
                if crate::state(&handle)
                    .companion_flyout_open
                    .load(Ordering::Acquire)
                {
                    let _ = handle.emit_to(
                        "companion",
                        "companion-flyout-state",
                        serde_json::json!({"open": true, "mode": "taskbar"}),
                    );
                }
            });
        }
        return Ok(true);
    }
    let visible = app
        .get_webview_window("companion")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false);
    let next = !visible;
    companion::ensure_companion_window(&app, next, true).await?;
    {
        let mut dashboard = state.dashboard.lock().await;
        dashboard.settings.show_companion = next;
        state.show_companion.store(next, Ordering::Release);
        let _ = settings::save(&state.dir, &dashboard.settings);
    }
    publish(&app, &state).await;
    Ok(next)
}

/// Resizes the companion window anchored to taskbar capsule (taskbar mode) or bottom-right (floating mode).
#[tauri::command]
fn companion_resize(app: tauri::AppHandle, width: f64, height: f64) -> Result<(), String> {
    let window = app.get_webview_window("companion").ok_or("悬浮窗不可用。")?;
    if state(&app).companion_taskbar_mode.load(Ordering::Acquire) {
        companion::resize_companion_taskbar(&app, &window, width, height, None)
    } else {
        companion::resize_companion_anchored(&app, &window, width, height)
    }
}

#[tauri::command]
fn companion_show_toast(app: tauri::AppHandle, width: f64, height: f64) -> Result<(), String> {
    let app_state = state(&app);
    if !app_state.companion_taskbar_mode.load(Ordering::Acquire)
        || app_state.companion_flyout_open.load(Ordering::Acquire)
    {
        return Ok(());
    }
    let window = app.get_webview_window("companion").ok_or("悬浮窗不可用。")?;
    let seq = app_state.companion_toast_seq.fetch_add(1, Ordering::AcqRel) + 1;
    companion::resize_companion_taskbar(&app, &window, width, height, None)?;
    let _ = window.set_ignore_cursor_events(false);
    // Queue native ShowWindow after tao processes SetIgnoreCursorEvents(false),
    // otherwise tao's apply_diff re-hides the window when its cached VISIBLE flag is false.
    let show_app = app.clone();
    let show_win = window.clone();
    let _ = app.run_on_main_thread(move || {
        let s = state(&show_app);
        if s.exiting.load(Ordering::Acquire)
            || !s.companion_taskbar_mode.load(Ordering::Acquire)
            || s.companion_flyout_open.load(Ordering::Acquire)
            || s.companion_toast_seq.load(Ordering::Acquire) != seq
        {
            return;
        }
        #[cfg(windows)]
        if let Ok(hwnd) = show_win.hwnd() {
            companion::show_window_no_activate(hwnd.0 as isize);
        } else {
            let _ = show_win.show();
        }
        #[cfg(not(windows))]
        let _ = show_win.show();
    });
    // Guard against WebView2 throttling the JS hide timer in hidden/fullscreen states.
    let watchdog_app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5500)).await;
        let s = state(&watchdog_app);
        if s.exiting.load(Ordering::Acquire)
            || !s.companion_taskbar_mode.load(Ordering::Acquire)
            || s.companion_flyout_open.load(Ordering::Acquire)
            || s.companion_toast_seq.load(Ordering::Acquire) != seq
        {
            return;
        }
        if let Some(win) = watchdog_app.get_webview_window("companion") {
            companion::hide_companion_window(&win);
            diagnostics::record(
                "companion-toast-auto-hidden",
                serde_json::json!({"seq": seq, "reason": "watchdog"}),
            );
        }
    });
    diagnostics::record(
        "companion-toast-shown",
        serde_json::json!({"width": width, "height": height, "seq": seq}),
    );
    Ok(())
}

#[tauri::command]
fn companion_close_flyout(app: tauri::AppHandle) -> Result<(), String> {
    let s = state(&app);
    let seq = s.companion_toast_seq.fetch_add(1, Ordering::AcqRel) + 1;
    let was_open = s.companion_flyout_open.swap(false, Ordering::AcqRel);
    if s.companion_taskbar_mode.load(Ordering::Acquire) {
        if was_open {
            let _ = app.emit_to(
                "companion",
                "companion-flyout-state",
                serde_json::json!({"open": false, "mode": "taskbar"}),
            );
        }
        if let Some(window) = app.get_webview_window("companion") {
            companion::hide_companion_window(&window);
            diagnostics::record(
                "companion-hidden",
                serde_json::json!({"reason": "close-flyout", "wasOpen": was_open, "seq": seq}),
            );
        }
    }
    Ok(())
}

#[tauri::command]
fn companion_begin_drag(app: tauri::AppHandle) {
    if state(&app).companion_taskbar_mode.load(Ordering::Acquire) {
        return;
    }
    companion::watch_companion_drag(app);
}

#[tauri::command]
fn companion_save_anchor(app: tauri::AppHandle) -> Result<(), String> {
    if state(&app).companion_taskbar_mode.load(Ordering::Acquire) {
        return Ok(());
    }
    let window = app.get_webview_window("companion").ok_or("悬浮窗不可用。")?;
    companion::save_current_anchor(&app, &window)
}

#[tauri::command]
async fn set_companion_visible(app: tauri::AppHandle, visible: bool) -> Result<(), String> {
    let state = state(&app);
    let mode = {
        let mut dashboard = state.dashboard.lock().await;
        dashboard.settings.show_companion = visible;
        state.show_companion.store(visible, Ordering::Release);
        let _ = settings::save(&state.dir, &dashboard.settings);
        dashboard.settings.companion_mode.clone()
    };
    if mode == "taskbar" {
        state.companion_toast_seq.fetch_add(1, Ordering::AcqRel);
        state.companion_flyout_open.store(false, Ordering::Release);
        let _ = app.emit_to(
            "companion",
            "companion-flyout-state",
            serde_json::json!({"open": false, "mode": "taskbar"}),
        );
        if visible {
            let window = companion::ensure_companion_ready_hidden(&app).await?;
            companion::hide_companion_window(&window);
        } else if let Some(window) = app.get_webview_window("companion") {
            companion::hide_companion_window(&window);
        }
    } else {
        companion::ensure_companion_window(&app, visible, false).await?;
    }
    publish(&app, &state).await;
    Ok(())
}

#[tauri::command]
fn get_companion_fullscreen() -> bool {
    companion::is_foreground_fullscreen()
}

#[tauri::command]
fn companion_set_passthrough(app: tauri::AppHandle, passthrough: bool, raise: bool) -> Result<(), String> {
    if state(&app).companion_taskbar_mode.load(Ordering::Acquire) {
        return Ok(());
    }
    let window = app.get_webview_window("companion").ok_or("悬浮窗不可用。")?;
    let _ = window.set_ignore_cursor_events(passthrough);
    #[cfg(windows)]
    if raise {
        if let Ok(hwnd) = window.hwnd() {
            companion::raise_window_no_activate(hwnd.0 as isize);
        }
    }
    #[cfg(not(windows))]
    let _ = raise;
    Ok(())
}

fn find_antigravity_binary() -> Option<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(local).join("Programs/antigravity/Antigravity.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        let candidate = PathBuf::from(program_files).join("Antigravity/Antigravity.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let paths: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for parent in paths {
        let candidate = parent.join("antigravity.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn main() {
    diagnostics::init();
    macro_rules! command_handler {
        ($($extra:path),*) => {
            tauri::generate_handler![
                get_dashboard, get_window_prefs, refresh_dashboard, save_settings, set_pinned,
                request_detail, copy_text, open_session, open_workbench, workbench_list, workbench_show,
                get_taskbar_status, get_active_platform, set_active_platform, set_sync_scope, set_platform_sync_scope,
                get_desktop_tasks, open_desktop_task, mark_task_read, mark_all_tasks_read,
                toggle_companion, set_companion_visible, companion_resize,
                companion_show_toast, companion_close_flyout,
                companion_begin_drag, companion_save_anchor,
                get_companion_fullscreen, companion_set_passthrough
                $(,$extra)*
            ]
        };
    }
    let handler: Box<dyn Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync> =
        Box::new(command_handler![]);
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            diagnostics::record("second-instance-activation", serde_json::json!({}));
            show(app);
        }))
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .arg("--background")
                .build(),
        )
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(handler)
        .setup(|app| {
            let dir = app.path().app_local_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            settings::migrate_from_packaged_peer(&dir);
            let (mut settings, error) = match settings::load(&dir) {
                Ok(settings) => (settings, None),
                Err(error) => (settings::Settings::default(), Some(error)),
            };
            settings.autostart = app.autolaunch().is_enabled().unwrap_or(settings.autostart);
            diagnostics::record("settings-loaded", serde_json::json!({
                "syncEnabled": settings.sync_enabled,
                "syncEndpointConfigured": !settings.sync_endpoint.is_empty(),
                "syncTokenConfigured": sync::has_token(&dir),
                "loadError": error.is_some(),
            }));
            let sibling = std::env::current_exe()?
                .parent()
                .unwrap()
                .join("tokenbar-helper.exe");
            let helper = if sibling.is_file() {
                sibling
            } else {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("binaries/tokenbar-helper-x86_64-pc-windows-msvc.exe")
            };
            let profiles_existed_at_boot = dir.join(quota::ANTIGRAVITY_PROFILES_FILE).is_file();
            let mut quotas: quota::Quotas = std::fs::read(dir.join("quota-cache.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            let mut initial_agy_accounts = quota::load_antigravity_accounts(&dir);
            if settings.show_antigravity {
                if let Some((acct_id, acct_label)) = quota::read_antigravity_account_from_files() {
                    let boot_now = chrono::Utc::now().timestamp_millis();
                    let _ = quota::reconcile_antigravity_account_from_files(
                        &dir,
                        &mut initial_agy_accounts,
                        &mut quotas,
                        acct_id,
                        acct_label,
                        boot_now,
                    );
                    if !profiles_existed_at_boot
                        && !initial_agy_accounts.is_empty()
                        && settings
                            .platform_sync_scopes
                            .get("antigravity")
                            .map(String::as_str)
                            == Some("local")
                    {
                        settings
                            .platform_sync_scopes
                            .insert("antigravity".into(), "account".into());
                        let _ = settings::save(&dir, &settings);
                    }
                }
            }
            if let Some(active_entry) = initial_agy_accounts.iter().find(|entry| entry.is_active) {
                let current_matches = quotas
                    .get("antigravity")
                    .and_then(|q| q.account_id.as_deref())
                    == Some(active_entry.account_id.as_str());
                if !current_matches {
                    if let Some(mut cached_quota) = active_entry.quota.clone() {
                        cached_quota.account_id = Some(active_entry.account_id.clone());
                        cached_quota.account_label = Some(active_entry.account_label.clone());
                        quotas.insert("antigravity".to_owned(), cached_quota);
                    }
                }
            }
            let last_samples = ["codex", "claude", "grok", "antigravity"]
                .into_iter()
                .filter_map(|name| Some((name, quotas.get(name)?.updated_at_ms)))
                .collect();
            let cached_remotes = sync_state::cached_remotes(&dir, &settings);
            let sync_status = if !settings.sync_enabled { "未启用" } else if cached_remotes.is_empty() { "等待同步" } else { "已载入上次同步记录" }.to_string();
            let show_companion_initial = settings.show_companion;
            let show_antigravity_initial = settings.show_antigravity;
            let companion_taskbar_initial = settings.companion_mode == "taskbar";
            let initial_theme = settings.theme.clone();
            let initial_companion_mode = settings.companion_mode.clone();
            let initial_platform = settings.first_enabled_platform().unwrap_or("codex").to_string();
            let initial_monitor = DesktopTaskMonitor::new(Some(dir.join("desktop-task-tracker.json")));
            let initial_tasks = DesktopTaskSnapshot::default();
            app.manage(Arc::new(AppState {
                dashboard: Mutex::new(Dashboard {
                    settings,
                    snapshot: None,
                    quotas,
                    refreshing: false,
                    error,
                    memory_status: "未启用".into(),
                    remote_snapshots: cached_remotes,
                    desktop_tasks: initial_tasks,
                    sync_status,
                }),
                antigravity_accounts: Mutex::new(initial_agy_accounts),
                refresh_lock: Mutex::new(last_samples),
                timer_changed: Notify::new(),
                receiver: Mutex::new(None),
                pinned: AtomicBool::new(false),
                companion_flyout_open: AtomicBool::new(false),
                companion_taskbar_mode: AtomicBool::new(companion_taskbar_initial),
                show_companion: AtomicBool::new(show_companion_initial),
                show_antigravity: AtomicBool::new(show_antigravity_initial),
                companion_toast_seq: AtomicU64::new(0),
                task_refresh_state: AtomicU8::new(TASK_REFRESH_IDLE),
                last_task_refresh_ms: AtomicI64::new(0),
                dashboard_version: AtomicU64::new(1),
                main_published_version: AtomicU64::new(0),
                last_tray_tooltip: std::sync::Mutex::new(String::new()),
                last_window_prefs: std::sync::Mutex::new((
                    initial_theme.clone(),
                    initial_companion_mode,
                )),
                exiting: AtomicBool::new(false),
                panel_creation: Mutex::new(()),
                taskbar: taskbar::Controller::new(),
                panel_platform: std::sync::Mutex::new(initial_platform),
                task_monitor: std::sync::Mutex::new(initial_monitor),
                snapshot_engine: Arc::new(SnapshotEngine::new()),
                dir,
                helper,
            }));
            state(app.handle()).taskbar.start(app.handle().clone());
            let open = MenuItem::with_id(app, "open", "打开 TokenBar", true, None::<&str>)?;
            let companion_item = MenuItem::with_id(app, "companion", "切换任务面板", true, None::<&str>)?;
            let refresh_item = MenuItem::with_id(app, "refresh", "刷新", true, None::<&str>)?;
            let settings_item = MenuItem::with_id(app, "settings", "设置", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出 TokenBar", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &companion_item, &refresh_item, &settings_item, &quit])?;
            TrayIconBuilder::with_id("tokenbar")
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("TokenBar")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show(app),
                    "companion" => {
                        let handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let _ = toggle_companion(handle).await;
                        });
                    }
                    "refresh" => {
                        tauri::async_runtime::spawn(refresh(
                            app.clone(),
                            quota::RefreshTrigger::Manual,
                        ));
                    }
                    "settings" => {
                        show(app);
                        let _ = app.emit_to("main", "open-settings", ());
                    }
                    "quit" => lifecycle::quit(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        position,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        let platform = get_active_platform(app.clone());
                        toggle_panel(
                            app,
                            &platform,
                            taskbar::Rect {
                                left: position.x as i32 - 12,
                                right: position.x as i32 + 12,
                                top: position.y as i32 - 12,
                                bottom: position.y as i32 + 12,
                            },
                        );
                    }
                })
                .build(app)?;
            if show_companion_initial {
                let comp_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    if companion_taskbar_initial {
                        let _ = companion::ensure_companion_ready_hidden(&comp_app).await;
                    } else {
                        let _ = companion::ensure_companion_window(&comp_app, true, false).await;
                    }
                });
            }
            lifecycle::sync_window_themes(app.handle(), &initial_theme);
            if let Some(window) = app.get_webview_window("workbench") {
                let hide = window.clone();
                let hide_app = app.handle().clone();
                window.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = hide_app.emit_to("workbench", "workbench-hidden", ());
                        let _ = hide.hide();
                    }
                });
            }
            let started_in_background = std::env::args().any(|a| a == "--background");
            if started_in_background {
                if let Some(window) = app.get_webview_window("main") {
                    hide_main_panel(app.handle(), &window);
                }
            }
            let handle = app.handle().clone();
            let tasks_app = handle.clone();
            companion::start_foreground_hook();
            tauri::async_runtime::spawn(async move {
                let _ = poll_desktop_tasks_now(&tasks_app).await;
                let mut last_fullscreen = companion::is_foreground_fullscreen();
                let mut last_task_poll = Instant::now();
                let mut last_account_check = Instant::now();
                loop {
                    let state = state(&tasks_app);
                    if state.exiting.load(Ordering::Acquire) {
                        break;
                    }
                    let floating_active = state.show_companion.load(Ordering::Acquire)
                        && !state.companion_taskbar_mode.load(Ordering::Acquire);
                    let sleep_ms = if floating_active { 500 } else { 1500 };
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    if state.exiting.load(Ordering::Acquire) {
                        break;
                    }
                    if floating_active {
                        let fullscreen = companion::is_foreground_fullscreen();
                        if fullscreen != last_fullscreen {
                            last_fullscreen = fullscreen;
                            let _ = tasks_app.emit_to(
                                "companion",
                                "companion-fullscreen-changed",
                                fullscreen,
                            );
                        }
                    }
                    if last_task_poll.elapsed() >= Duration::from_millis(1450) {
                        last_task_poll = Instant::now();
                        let _ = poll_desktop_tasks_now(&tasks_app).await;
                    }
                    if last_account_check.elapsed() >= Duration::from_secs(15) {
                        last_account_check = Instant::now();
                        if state.show_antigravity.load(Ordering::Acquire) {
                            if let Some((file_acct_id, _)) =
                                quota::read_antigravity_account_from_files()
                            {
                                let active_matches = state
                                    .antigravity_accounts
                                    .lock()
                                    .await
                                    .iter()
                                    .find(|e| e.is_active)
                                    .is_some_and(|e| e.account_id == file_acct_id);
                                if !active_matches {
                                    let switch_app = tasks_app.clone();
                                    tauri::async_runtime::spawn(async move {
                                        handle_antigravity_file_account_switch(switch_app).await;
                                    });
                                }
                            }
                        }
                    }
                }
            });
            diagnostics::record("primary-ready", serde_json::json!({}));
            let health_app = handle.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    let state = state(&health_app);
                    if state.exiting.load(Ordering::Acquire) { break; }
                    let bar = state.taskbar.status();
                    diagnostics::record("heartbeat", serde_json::json!({
                        "panelExists":health_app.get_webview_window("main").is_some(),
                        "trayExists":health_app.tray_by_id("tokenbar").is_some(),
                        "taskbarAttached":bar.attached, "taskbarPainted":bar.painted,
                    }));
                }
            });
            tauri::async_runtime::spawn(async move {
                let initial_trigger = if started_in_background {
                    quota::RefreshTrigger::Timer
                } else {
                    quota::RefreshTrigger::PanelOpened
                };
                refresh(handle.clone(), initial_trigger).await;
                loop {
                    let app_state = state(&handle);
                    let seconds = app_state
                        .dashboard
                        .lock()
                        .await
                        .settings
                        .refresh_seconds
                        .clamp(60, 3600);
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(seconds)) => {},
                        _ = app_state.timer_changed.notified() => continue,
                    }
                    refresh(handle.clone(), quota::RefreshTrigger::Timer).await;
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                if window.label() == "companion" {
                    if let Some(s) = window.app_handle().try_state::<Arc<AppState>>() {
                        s.companion_toast_seq.fetch_add(1, Ordering::AcqRel);
                        s.companion_flyout_open.store(false, Ordering::Release);
                    }
                    if let Some(comp) = window.app_handle().get_webview_window("companion") {
                        companion::hide_companion_window(&comp);
                    } else {
                        let _ = window.hide();
                    }
                } else {
                    if window.label() == "main" {
                        let _ = window.app_handle().emit_to("main", "panel-visibility", false);
                    }
                    let _ = window.hide();
                }
                diagnostics::record("panel-close-hidden", serde_json::json!({"label": window.label()}));
            }
            tauri::WindowEvent::Destroyed if window.label() == "main" => {
                diagnostics::record("panel-destroyed", serde_json::json!({"label":window.label()}));
                if let Some(s) = window.app_handle().try_state::<Arc<AppState>>() {
                    s.pinned.store(false, Ordering::Relaxed);
                }
            }
            tauri::WindowEvent::Focused(false) if window.label() == "main" => {
                if let Some(s) = window.app_handle().try_state::<Arc<AppState>>() {
                    if !s.pinned.load(Ordering::Relaxed) && !s.taskbar.pointer_pressed() {
                        let _ = window.app_handle().emit_to("main", "panel-visibility", false);
                        let _ = window.hide();
                    }
                }
            }
            tauri::WindowEvent::Focused(false) if window.label() == "companion" => {
                if let Some(s) = window.app_handle().try_state::<Arc<AppState>>() {
                    if s.companion_taskbar_mode.load(Ordering::Acquire)
                        && s.companion_flyout_open.load(Ordering::Acquire)
                        && !s.taskbar.pointer_pressed()
                    {
                        s.companion_toast_seq.fetch_add(1, Ordering::AcqRel);
                        s.companion_flyout_open.store(false, Ordering::Release);
                        let _ = window.app_handle().emit_to(
                            "companion",
                            "companion-flyout-state",
                            serde_json::json!({"open": false, "mode": "taskbar"}),
                        );
                        if let Some(comp) = window.app_handle().get_webview_window("companion") {
                            companion::hide_companion_window(&comp);
                        } else {
                            let _ = window.hide();
                        }
                    }
                }
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("TokenBar could not start")
        .run(|app, event| match event {
            tauri::RunEvent::ExitRequested { api, code, .. } => {
                diagnostics::record("exit-requested", serde_json::json!({"code":code,"prevented":code.is_none()}));
                // Losing the last panel must not terminate a resident tray application.
                if code.is_none() {
                    api.prevent_exit();
                    lifecycle::recover_panel(app);
                }
                else { state(app).exiting.store(true, Ordering::Release); }
            }
            tauri::RunEvent::Exit => {
                diagnostics::record("exit", serde_json::json!({}));
                if let Some(state) = app.try_state::<Arc<AppState>>() { state.taskbar.stop(); }
            }
            _ => {}
        });
}
