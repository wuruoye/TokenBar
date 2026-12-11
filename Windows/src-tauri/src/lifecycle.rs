use crate::{diagnostics, AppState};
use serde_json::json;
use std::sync::{atomic::Ordering, Arc};
use tauri::{Manager, WebviewWindow, WebviewWindowBuilder};

#[cfg(windows)]
fn system_uses_dark_theme() -> bool {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD,
    };
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
        .encode_utf16()
        .collect();
    let value_name: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
    let mut data: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    status == 0 && data == 0
}

#[cfg(not(windows))]
fn system_uses_dark_theme() -> bool {
    true
}

fn resolve_dark_theme(theme: &str) -> bool {
    match theme {
        "dark" => true,
        "light" => false,
        _ => system_uses_dark_theme(),
    }
}

fn apply_surface_chrome(window: &WebviewWindow, theme: &str, round_corners: bool) {
    let is_dark = resolve_dark_theme(theme);
    let tauri_theme = match theme {
        "dark" => Some(tauri::Theme::Dark),
        "light" => Some(tauri::Theme::Light),
        _ => None,
    };
    let _ = window.set_theme(tauri_theme);
    let bg = if is_dark {
        tauri::window::Color(0x12, 0x14, 0x18, 0xFF)
    } else {
        tauri::window::Color(0xF3, 0xF4, 0xF6, 0xFF)
    };
    let _ = window.set_background_color(Some(bg));

    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        use windows_sys::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
            DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
        };
        unsafe {
            if round_corners {
                let corner_pref: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd.0,
                    DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                    (&corner_pref as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
                    std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                );
            }
            let dark_mode: i32 = i32::from(is_dark);
            let _ = DwmSetWindowAttribute(
                hwnd.0,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                (&dark_mode as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
    #[cfg(not(windows))]
    let _ = round_corners;
}

pub fn configure_panel_window(window: &WebviewWindow, theme: &str) {
    apply_surface_chrome(window, theme, true);
}

pub fn sync_window_themes(app: &tauri::AppHandle, theme: &str) {
    if let Some(main_window) = app.get_webview_window("main") {
        configure_panel_window(&main_window, theme);
    }
    if let Some(workbench_window) = app.get_webview_window("workbench") {
        apply_surface_chrome(&workbench_window, theme, false);
    }
    diagnostics::record(
        "window-chrome-synced",
        json!({ "theme": theme, "resolvedDark": resolve_dark_theme(theme) }),
    );
}

/// Recreate a lost panel on a worker thread; WebView2 creation can deadlock in an event handler.
pub fn with_panel(app: &tauri::AppHandle, ready: impl FnOnce(WebviewWindow) + Send + 'static) {
    if let Some(window) = app.get_webview_window("main") {
        ready(window);
        return;
    }
    let Some(state) = app.try_state::<Arc<AppState>>().map(|s| s.inner().clone()) else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let guard = state.panel_creation.lock().await;
        if state.exiting.load(Ordering::Acquire) {
            return;
        }
        let window = if let Some(window) = app.get_webview_window("main") {
            window
        } else {
            let theme = state.dashboard.lock().await.settings.theme.clone();
            let build_app = app.clone();
            let built = tauri::async_runtime::spawn_blocking(move || {
                let config = build_app
                    .config()
                    .app
                    .windows
                    .iter()
                    .find(|w| w.label == "main")
                    .ok_or_else(|| "main window configuration is missing".to_string())?;
                WebviewWindowBuilder::from_config(&build_app, config)
                    .and_then(|builder| builder.visible(false).build())
                    .map_err(|e| e.to_string())
            })
            .await;
            match built {
                Ok(Ok(window)) => {
                    configure_panel_window(&window, &theme);
                    diagnostics::record("panel-recreated", json!({}));
                    window
                }
                Ok(Err(error)) => {
                    diagnostics::record("panel-recreation-failed", json!({"error":error.chars().take(1024).collect::<String>()}));
                    return;
                }
                Err(error) => {
                    diagnostics::record("panel-recreation-worker-failed", json!({"error":error.to_string().chars().take(1024).collect::<String>()}));
                    return;
                }
            }
        };
        drop(guard);
        let _ = app.run_on_main_thread(move || {
            if !state.exiting.load(Ordering::Acquire) {
                ready(window);
            }
        });
    });
}

pub fn quit(app: &tauri::AppHandle) {
    if let Some(state) = app.try_state::<Arc<AppState>>() {
        state.exiting.store(true, Ordering::Release);
        // Stop the Explorer child surface before cleaning up the Tauri
        // resources. Explicit Quit is allowed to discard an in-flight refresh.
        state.taskbar.stop();
    }
    diagnostics::record("quit-selected", json!({}));
    // Tauri documents this cleanup-before-exit sequence for cases where the
    // event loop cannot finish WebView2 teardown. The OS releases the
    // single-instance mutex when this process exits.
    app.cleanup_before_exit();
    diagnostics::record("exit", json!({}));
    std::process::exit(0);
}

pub fn recover_panel(app: &tauri::AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        // Let the destroyed-window event finish removing the old runtime handle.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        with_panel(&app, |_| {});
    });
}
