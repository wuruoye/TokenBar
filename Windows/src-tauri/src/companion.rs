use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use tauri::Manager;
use tauri_plugin_opener::OpenerExt;

/// Calls the local Antigravity Language Server (`daemon/hub_*.json` or `ls_*.json`) to update
/// `lastUserViewTime` and clear `markedAsUnread` so Antigravity's own UI also marks the
/// conversation as read. Only targets live verified `language_server` processes.
pub fn sync_antigravity_read_annotation(antigravity_root: &Path, conversation_id: &str) {
    let daemon_dir = antigravity_root.join("daemon");
    let endpoints = crate::quota::active_daemon_endpoints(&daemon_dir);
    if endpoints.is_empty() {
        return;
    }
    let now_rfc3339 = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let body = serde_json::json!({
        "cascadeId": conversation_id,
        "annotations": {
            "lastUserViewTime": now_rfc3339,
            "markedAsUnread": false
        },
        "mergeAnnotations": true
    })
    .to_string();

    for endpoint in endpoints {
        let Some(port) = endpoint.http_port else {
            continue;
        };
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) else {
            continue;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        let request = format!(
            "POST /exa.language_server_pb.LanguageServerService/UpdateConversationAnnotations HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\n\
             Connect-Protocol-Version: 1\r\n\
             x-codeium-csrf-token: {}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {body}",
            endpoint.token,
            body.len()
        );
        if stream.write_all(request.as_bytes()).is_ok() {
            let mut resp = [0u8; 128];
            let _ = stream.read(&mut resp);
        }
    }
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub fn codex_thread_id(session_id: &str) -> Option<&str> {
    let suffix = session_id.get(session_id.len().checked_sub(36)?..)?;
    if !is_uuid(suffix) {
        return None;
    }
    let prefix = &session_id[..session_id.len() - 36];
    if session_id.starts_with("rollout-") && prefix.ends_with('_') {
        let before_sep = &prefix[..prefix.len() - 1];
        let thread_id = before_sep.get(before_sep.len().checked_sub(36)?..)?;
        return is_uuid(thread_id).then_some(thread_id);
    }
    Some(suffix)
}

pub fn open_task_session(
    app: &tauri::AppHandle,
    platform: &str,
    task_id: &str,
    workspace_path: Option<&str>,
    title: Option<&str>,
    antigravity_root: &Path,
) -> Result<(), String> {
    match platform {
        "codex" => {
            let id = codex_thread_id(task_id).ok_or("会话标识无效。")?;
            app.opener()
                .open_url(format!("codex://threads/{id}"), None::<&str>)
                .map_err(|_| "无法打开 Codex，请确认已安装并注册应用链接。".into())
        }
        "claude" => {
            let url = if task_id.starts_with("local_") {
                format!("claude://code/continue?session={task_id}")
            } else if let Some(desktop_id) = resolve_claude_desktop_session_id(task_id) {
                format!("claude://code/continue?session={desktop_id}")
            } else {
                "claude://claude.ai/local_sessions".to_string()
            };
            app.opener()
                .open_url(url, None::<&str>)
                .map_err(|_| "无法打开 Claude，请确认已安装并注册应用链接。".into())
        }
        "antigravity" => {
            let nav_id = tokenbar_helper::desktop_tasks::resolve_antigravity_navigation_id(
                antigravity_root,
                task_id,
            );
            let conv_id = nav_id.clone();
            let agy_root = antigravity_root.to_path_buf();
            std::thread::spawn(move || {
                sync_antigravity_read_annotation(&agy_root, &conv_id);
            });

            #[cfg(windows)]
            let has_window = !win::antigravity_windows().is_empty();
            #[cfg(not(windows))]
            let has_window = false;
            if !has_window {
                // Bring Antigravity up first, as macOS does with `antigravity://focus`.
                let focused = app.opener().open_url("antigravity://focus", None::<&str>).is_ok();
                if !focused {
                    let exe = crate::find_antigravity_binary().ok_or("未找到 Antigravity 客户端。")?;
                    let mut cmd = std::process::Command::new(exe);
                    if let Some(workspace) = workspace_path
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && Path::new(s).exists())
                    {
                        cmd.arg(workspace);
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        cmd.creation_flags(0x08000000);
                    }
                    cmd.spawn().map_err(|_| "无法启动 Antigravity。")?;
                }
            }
            #[cfg(windows)]
            {
                let nav_title = (nav_id == task_id).then(|| title.map(str::to_string)).flatten();
                win::navigate_antigravity(
                    nav_id,
                    nav_title,
                    workspace_path
                        .and_then(|p| Path::new(p).file_name())
                        .map(|n| n.to_string_lossy().into_owned()),
                );
            }
            Ok(())
        }
        _ => Err("暂不支持直接打开该平台会话。".into()),
    }
}

fn resolve_claude_desktop_session_id(cli_session_id: &str) -> Option<String> {
    tokenbar_helper::claude::resolve_claude_desktop_session_id(cli_session_id, None)
}

#[cfg(windows)]
mod win {
    use std::{
        mem::{size_of, zeroed},
        path::Path,
        ptr::null_mut,
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex,
        },
        time::Duration,
    };
    use windows::Win32::{
        System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED},
        UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
            IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern, IUIAutomationValuePattern,
            TreeScope_Descendants, UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_HyperlinkControlTypeId,
            UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId, UIA_ListItemControlTypeId, UIA_NamePropertyId,
            UIA_SelectionItemPatternId, UIA_ValuePatternId,
        },
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, HWND, LPARAM, RECT},
        Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
            },
            Threading::{
                GetCurrentProcessId, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::{
            Accessibility::{SetWinEventHook, HWINEVENTHOOK},
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
            WindowsAndMessaging::{
                DispatchMessageW, EnumWindows, GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetMessageW,
                GetShellWindow, GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
                IsWindowVisible, IsZoomed, SetForegroundWindow, SetWindowPos, ShowWindow, TranslateMessage,
                EVENT_SYSTEM_FOREGROUND, GWL_EXSTYLE, GWL_STYLE, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE, WINEVENT_OUTOFCONTEXT,
                WS_CAPTION, WS_EX_TRANSPARENT,
            },
        },
    };

    static FOREGROUND_EVENTS: Mutex<Vec<(Option<&'static str>, i64)>> = Mutex::new(Vec::new());
    static LAST_FULLSCREEN: AtomicBool = AtomicBool::new(false);
    static WINDOW_PLATFORM_CACHE: Mutex<Option<(usize, u32, Option<&'static str>)>> =
        Mutex::new(None);

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    unsafe fn process_path_lower(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        if ok == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase())
    }

    fn is_claude_desktop_path(path_lower: &str) -> bool {
        let stem = Path::new(path_lower)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        (stem == "claude" || path_lower.contains("anthropic.claude"))
            && !path_lower.contains("\\claude-code\\")
            && !path_lower.contains("\\.claude\\")
            && !path_lower.contains("\\.local\\")
            && !path_lower.contains("\\node_modules\\")
    }

    unsafe fn platform_of_window(hwnd: HWND) -> Option<&'static str> {
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return None;
        }
        let hwnd_key = hwnd as usize;
        if let Ok(guard) = WINDOW_PLATFORM_CACHE.lock() {
            if let Some((cached_hwnd, cached_pid, cached_platform)) = *guard {
                if cached_hwnd == hwnd_key && cached_pid == pid {
                    return cached_platform;
                }
            }
        }
        let resolved = process_path_lower(pid).and_then(|path| {
            let stem = Path::new(&path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if stem == "antigravity" {
                Some("antigravity")
            } else if stem == "codex" || stem == "chatgpt" || path.contains("openai.codex") {
                Some("codex")
            } else if is_claude_desktop_path(&path) {
                Some("claude")
            } else {
                None
            }
        });
        if let Ok(mut guard) = WINDOW_PLATFORM_CACHE.lock() {
            *guard = Some((hwnd_key, pid, resolved));
        }
        resolved
    }

    pub fn foreground_platform() -> Option<&'static str> {
        unsafe { platform_of_window(GetForegroundWindow()) }
    }

    /// Detects whether the current foreground window covers its entire monitor
    /// in fullscreen mode (excluding the desktop shell, taskbar, and TokenBar itself).
    pub fn is_foreground_fullscreen() -> bool {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == GetCurrentProcessId() {
                return LAST_FULLSCREEN.load(Ordering::Relaxed);
            }
            if hwnd == GetDesktopWindow() || hwnd == GetShellWindow() {
                LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                return false;
            }
            if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
                LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                return false;
            }
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TRANSPARENT) != 0 {
                LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                return false;
            }
            let mut class_buf = [0u16; 128];
            let class_len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
            if class_len > 0 {
                let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
                if matches!(
                    class_name.as_str(),
                    "Progman"
                        | "WorkerW"
                        | "Shell_TrayWnd"
                        | "Shell_SecondaryTrayWnd"
                        | "XamlExplorerHostIslandWindow"
                        | "MultitaskingViewFrame"
                ) {
                    LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                    return false;
                }
            }
            let mut rc: RECT = zeroed();
            if GetWindowRect(hwnd, &mut rc) == 0 {
                LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                return false;
            }
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if monitor.is_null() {
                LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                return false;
            }
            let mut mi: MONITORINFO = zeroed();
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut mi) == 0 {
                LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                return false;
            }
            let m = mi.rcMonitor;
            let w = mi.rcWork;
            let covers_monitor =
                rc.left <= m.left && rc.top <= m.top && rc.right >= m.right && rc.bottom >= m.bottom;
            if !covers_monitor {
                LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                return false;
            }
            let work_equals_monitor = (w.left - m.left).abs() <= 2
                && (w.top - m.top).abs() <= 2
                && (w.right - m.right).abs() <= 2
                && (w.bottom - m.bottom).abs() <= 2;
            if work_equals_monitor {
                let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                if IsZoomed(hwnd) != 0 && (style & WS_CAPTION) == WS_CAPTION && rc.top < m.top {
                    LAST_FULLSCREEN.store(false, Ordering::Relaxed);
                    return false;
                }
            }
            LAST_FULLSCREEN.store(true, Ordering::Relaxed);
            true
        }
    }

    pub fn raise_window_no_activate(hwnd_raw: isize) {
        unsafe {
            let _ = SetWindowPos(
                hwnd_raw as HWND,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub fn show_window_no_activate(hwnd_raw: isize) {
        unsafe {
            ShowWindow(hwnd_raw as HWND, SW_SHOWNOACTIVATE);
            raise_window_no_activate(hwnd_raw);
        }
    }

    pub fn hide_window_native(hwnd_raw: isize) {
        unsafe {
            ShowWindow(hwnd_raw as HWND, SW_HIDE);
        }
    }

    pub fn set_window_rect_no_activate(hwnd_raw: isize, x: i32, y: i32, width: i32, height: i32) {
        unsafe {
            let _ = SetWindowPos(
                hwnd_raw as HWND,
                null_mut(),
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub fn is_left_button_down() -> bool {
        unsafe { (GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000) != 0 }
    }

    unsafe extern "system" fn on_foreground(
        _hook: HWINEVENTHOOK,
        _event: u32,
        hwnd: HWND,
        _object: i32,
        _child: i32,
        _thread: u32,
        _time: u32,
    ) {
        let platform = platform_of_window(hwnd);
        if let Ok(mut events) = FOREGROUND_EVENTS.lock() {
            events.push((platform, now_ms()));
            if events.len() > 256 {
                events.drain(..128);
            }
        }
    }

    /// Records every foreground switch as it happens, so visits to an app have
    /// accurate start and end times (macOS uses `didActivateApplicationNotification`).
    pub fn start_foreground_hook() {
        let _ = std::thread::Builder::new()
            .name("tokenbar-foreground".into())
            .spawn(|| unsafe {
                let hook = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    null_mut(),
                    Some(on_foreground),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                );
                if hook.is_null() {
                    return;
                }
                let mut message = zeroed();
                while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            });
    }

    pub fn drain_foreground_events() -> Vec<(Option<&'static str>, i64)> {
        FOREGROUND_EVENTS
            .lock()
            .map(|mut events| std::mem::take(&mut *events))
            .unwrap_or_default()
    }

    fn filetime_ms(time: FILETIME) -> i64 {
        let ticks = ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64;
        (ticks / 10_000) as i64 - 11_644_473_600_000
    }

    static APP_STATE_CACHE: Mutex<Option<std::collections::HashMap<String, (i64, bool, Option<i64>)>>> =
        Mutex::new(None);

    fn utf16_eq_ascii_ignore_case(wide: &[u16], ascii_lower: &[u8]) -> bool {
        if wide.len() != ascii_lower.len() {
            return false;
        }
        wide.iter()
            .zip(ascii_lower.iter())
            .all(|(&w, &b)| w <= 0x7f && (w as u8).to_ascii_lowercase() == b)
    }

    /// Queries multiple executable process states using at most one kernel process snapshot.
    pub fn app_process_states(exe_names: &[&str]) -> Vec<(bool, Option<i64>)> {
        if exe_names.is_empty() {
            return Vec::new();
        }
        let now = now_ms();
        let keys: Vec<String> = exe_names.iter().map(|s| s.to_ascii_lowercase()).collect();
        let mut results: Vec<Option<(bool, Option<i64>)>> = vec![None; exe_names.len()];
        let mut missing_indices = Vec::new();
        if let Ok(guard) = APP_STATE_CACHE.lock() {
            if let Some(map) = &*guard {
                for (idx, key) in keys.iter().enumerate() {
                    if let Some(&(cached_at, running, earliest)) = map.get(key) {
                        if now - cached_at < 15_000 {
                            results[idx] = Some((running, earliest));
                            continue;
                        }
                    }
                    missing_indices.push(idx);
                }
            } else {
                missing_indices.extend(0..exe_names.len());
            }
        } else {
            missing_indices.extend(0..exe_names.len());
        }
        if missing_indices.is_empty() {
            return results.into_iter().map(|r| r.unwrap_or((false, None))).collect();
        }
        let mut scanned: Vec<(bool, Option<i64>)> = vec![(false, None); missing_indices.len()];
        let scan_ok = unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot.is_null() || snapshot as isize == -1 {
                false
            } else {
                let mut entry: PROCESSENTRY32W = zeroed();
                entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
                let mut ok = Process32FirstW(snapshot, &mut entry) != 0;
                while ok {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let wide_name = &entry.szExeFile[..len];
                    for (slot_idx, &orig_idx) in missing_indices.iter().enumerate() {
                        let key = &keys[orig_idx];
                        if !utf16_eq_ascii_ignore_case(wide_name, key.as_bytes()) {
                            continue;
                        }
                        let filter_claude_desktop = key == "claude.exe";
                        let process =
                            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID);
                        let mut matches = !filter_claude_desktop;
                        if filter_claude_desktop && !process.is_null() {
                            let mut buf = [0u16; 1024];
                            let mut plen = buf.len() as u32;
                            if QueryFullProcessImageNameW(
                                process,
                                PROCESS_NAME_WIN32,
                                buf.as_mut_ptr(),
                                &mut plen,
                            ) != 0
                            {
                                let path_lower =
                                    String::from_utf16_lossy(&buf[..plen as usize]).to_ascii_lowercase();
                                matches = is_claude_desktop_path(&path_lower);
                            }
                        }
                        if matches {
                            scanned[slot_idx].0 = true;
                            if !process.is_null() {
                                let (mut created, mut exited, mut kernel, mut user) =
                                    (zeroed(), zeroed(), zeroed(), zeroed());
                                if GetProcessTimes(
                                    process,
                                    &mut created,
                                    &mut exited,
                                    &mut kernel,
                                    &mut user,
                                ) != 0
                                {
                                    let at = filetime_ms(created);
                                    scanned[slot_idx].1 = Some(
                                        scanned[slot_idx]
                                            .1
                                            .map_or(at, |e: i64| e.min(at)),
                                    );
                                }
                            }
                        }
                        if !process.is_null() {
                            CloseHandle(process);
                        }
                    }
                    ok = Process32NextW(snapshot, &mut entry) != 0;
                }
                CloseHandle(snapshot);
                true
            }
        };
        if !scan_ok {
            for idx in missing_indices {
                results[idx] = Some((true, None));
            }
            return results.into_iter().map(|r| r.unwrap_or((true, None))).collect();
        }
        if let Ok(mut guard) = APP_STATE_CACHE.lock() {
            let map = guard.get_or_insert_with(std::collections::HashMap::new);
            for (slot_idx, &orig_idx) in missing_indices.iter().enumerate() {
                let state = scanned[slot_idx];
                map.insert(keys[orig_idx].clone(), (now, state.0, state.1));
                results[orig_idx] = Some(state);
            }
        } else {
            for (slot_idx, &orig_idx) in missing_indices.iter().enumerate() {
                results[orig_idx] = Some(scanned[slot_idx]);
            }
        }
        results.into_iter().map(|r| r.unwrap_or((false, None))).collect()
    }

    /// Visible top-level windows owned by Antigravity, with their titles.
    pub fn antigravity_windows() -> Vec<(usize, String)> {
        unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut title = [0u16; 512];
            let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
            if len <= 0 || platform_of_window(hwnd) != Some("antigravity") {
                return 1;
            }
            let list = &mut *(lparam as *mut Vec<(usize, String)>);
            list.push((hwnd as usize, String::from_utf16_lossy(&title[..len as usize])));
            1
        }
        let mut windows: Vec<(usize, String)> = Vec::new();
        unsafe {
            EnumWindows(Some(visit), (&mut windows as *mut Vec<(usize, String)>) as LPARAM);
        }
        // The Agent Manager (hub) window first, then workspace windows.
        windows.sort_by_key(|(_, title)| {
            let lower = title.to_ascii_lowercase();
            !(lower == "antigravity" || lower.starts_with("antigravity - "))
        });
        windows
    }

    unsafe fn activate_window(hwnd: usize) {
        let hwnd = hwnd as HWND;
        ShowWindow(hwnd, if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
        SetForegroundWindow(hwnd);
    }

    unsafe fn invoke(element: &IUIAutomationElement) -> bool {
        if let Ok(pattern) = element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
            if pattern.Invoke().is_ok() {
                return true;
            }
        }
        if let Ok(pattern) = element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
            if pattern.Select().is_ok() {
                return true;
            }
        }
        if let Ok(pattern) =
            element.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
        {
            return pattern.DoDefaultAction().is_ok();
        }
        false
    }

    /// Finds the sidebar link to `/c/<id>`, or else an item named like the conversation.
    unsafe fn find_conversation(
        uia: &IUIAutomation,
        hwnd: usize,
        conversation_id: &str,
        title: Option<&str>,
    ) -> Option<IUIAutomationElement> {
        let root = uia.ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as _)).ok()?;
        let condition = uia.CreateTrueCondition().ok()?;
        let cache = uia.CreateCacheRequest().ok()?;
        cache.AddProperty(UIA_ControlTypePropertyId).ok()?;
        cache.AddProperty(UIA_NamePropertyId).ok()?;
        let elements = root.FindAllBuildCache(TreeScope_Descendants, &condition, &cache).ok()?;
        let target = format!("/c/{conversation_id}");
        let mut by_name = None;
        for index in 0..elements.Length().ok()?.min(4000) {
            let Ok(element) = elements.GetElement(index) else { continue };
            let Ok(kind) = element.CachedControlType() else { continue };
            if kind == UIA_HyperlinkControlTypeId {
                let url = element
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|p| p.CurrentValue())
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                if url.contains(&target) {
                    return Some(element);
                }
            }
            if by_name.is_none() && (kind == UIA_HyperlinkControlTypeId || kind == UIA_ListItemControlTypeId) {
                if let Some(title) = title {
                    let name = element.CachedName().map(|n| n.to_string()).unwrap_or_default();
                    let name = name.trim();
                    if !name.is_empty() && (name == title || name.starts_with(title)) {
                        by_name = Some(element);
                    }
                }
            }
        }
        by_name
    }

    unsafe fn find_button(uia: &IUIAutomation, hwnd: usize, label: &str) -> Option<IUIAutomationElement> {
        let root = uia.ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as _)).ok()?;
        let condition = uia.CreateTrueCondition().ok()?;
        let cache = uia.CreateCacheRequest().ok()?;
        cache.AddProperty(UIA_ControlTypePropertyId).ok()?;
        cache.AddProperty(UIA_NamePropertyId).ok()?;
        let elements = root.FindAllBuildCache(TreeScope_Descendants, &condition, &cache).ok()?;
        let label = label.to_ascii_lowercase();
        for index in 0..elements.Length().ok()?.min(4000) {
            let Ok(element) = elements.GetElement(index) else { continue };
            if element.CachedControlType().ok() != Some(UIA_ButtonControlTypeId) {
                continue;
            }
            let name = element.CachedName().map(|n| n.to_string()).unwrap_or_default();
            if name.to_ascii_lowercase().contains(&label) {
                return Some(element);
            }
        }
        None
    }

    /// Port of `AntigravityConversationNavigator`: Chromium fills its UIA tree
    /// lazily, so the search retries; a collapsed sidebar is opened once.
    pub fn navigate_antigravity(conversation_id: String, title: Option<String>, workspace_label: Option<String>) {
        let _ = std::thread::Builder::new()
            .name("tokenbar-antigravity-open".into())
            .spawn(move || unsafe {
                let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                let automation: Option<IUIAutomation> =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
                let mut opened = false;
                if let Some(uia) = &automation {
                    let mut toggled = false;
                    for attempt in 0..16 {
                        let windows = antigravity_windows();
                        for &(hwnd, _) in &windows {
                            if let Some(element) = find_conversation(uia, hwnd, &conversation_id, title.as_deref()) {
                                activate_window(hwnd);
                                if invoke(&element) {
                                    opened = true;
                                    break;
                                }
                            }
                        }
                        if opened {
                            break;
                        }
                        if attempt >= 3 && !toggled && !windows.is_empty() {
                            toggled = windows.iter().any(|&(hwnd, _)| {
                                find_button(uia, hwnd, "toggle sidebar").is_some_and(|button| invoke(&button))
                            });
                        }
                        std::thread::sleep(Duration::from_millis(if windows.is_empty() { 400 } else { 150 }));
                    }
                }
                if !opened {
                    let windows = antigravity_windows();
                    let chosen = workspace_label
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                        .and_then(|label| windows.iter().find(|(_, t)| t.to_ascii_lowercase().contains(&label)))
                        .or_else(|| windows.first());
                    if let Some(&(hwnd, _)) = chosen {
                        activate_window(hwnd);
                    }
                }
                drop(automation);
                if com_ok {
                    CoUninitialize();
                }
            });
    }
}

#[cfg(windows)]
pub use win::{
    app_process_states, drain_foreground_events, foreground_platform, hide_window_native,
    is_foreground_fullscreen, is_left_button_down, raise_window_no_activate,
    set_window_rect_no_activate, show_window_no_activate, start_foreground_hook,
};

#[cfg(not(windows))]
pub fn foreground_platform() -> Option<&'static str> {
    None
}
#[cfg(not(windows))]
pub fn is_foreground_fullscreen() -> bool {
    false
}
#[cfg(not(windows))]
pub fn raise_window_no_activate(_hwnd_raw: isize) {}
#[cfg(not(windows))]
pub fn show_window_no_activate(_hwnd_raw: isize) {}
#[cfg(not(windows))]
pub fn hide_window_native(_hwnd_raw: isize) {}
#[cfg(not(windows))]
pub fn set_window_rect_no_activate(_hwnd_raw: isize, _x: i32, _y: i32, _width: i32, _height: i32) {}
#[cfg(not(windows))]
pub fn is_left_button_down() -> bool {
    false
}
#[cfg(not(windows))]
pub fn app_process_states(exe_names: &[&str]) -> Vec<(bool, Option<i64>)> {
    vec![(true, None); exe_names.len()]
}
#[cfg(not(windows))]
pub fn drain_foreground_events() -> Vec<(Option<&'static str>, i64)> {
    Vec::new()
}
#[cfg(not(windows))]
pub fn start_foreground_hook() {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CompanionAnchor {
    pub right: i32,
    pub bottom: i32,
}

static COMPANION_ANCHOR: std::sync::Mutex<Option<CompanionAnchor>> = std::sync::Mutex::new(None);
static DRAG_WATCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn taskbar_companion_origin(
    anchor: crate::taskbar::Rect,
    work: crate::taskbar::Rect,
    width: i32,
    height: i32,
) -> (i32, i32) {
    let x = (anchor.left + (anchor.width() - width) / 2)
        .clamp(work.left + 8, (work.right - width - 8).max(work.left + 8));
    let y = (anchor.top - height - 8)
        .clamp(work.top + 8, (work.bottom - height - 8).max(work.top + 8));
    (x, y)
}

fn pick_taskbar_anchor(
    explicit: Option<crate::taskbar::Rect>,
    tasks_rect: Option<crate::taskbar::Rect>,
    taskbar_host_rect: Option<crate::taskbar::Rect>,
) -> Option<crate::taskbar::Rect> {
    explicit
        .filter(|r| r.width() > 0 && r.height() > 0)
        .or_else(|| tasks_rect.filter(|r| r.width() > 0 && r.height() > 0))
        .or_else(|| taskbar_host_rect.filter(|r| r.width() > 0 && r.height() > 0))
}

fn resolve_taskbar_anchor_and_work(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
    anchor: Option<crate::taskbar::Rect>,
) -> (crate::taskbar::Rect, crate::taskbar::Rect) {
    let (tasks_rect, host_rect) = app
        .try_state::<std::sync::Arc<crate::AppState>>()
        .map(|s| (s.taskbar.tasks_anchor_rect(), s.taskbar.status().rect))
        .unwrap_or((None, None));
    let chosen_anchor = pick_taskbar_anchor(anchor, tasks_rect, host_rect);
    let monitor = chosen_anchor
        .and_then(|a| {
            let cx = ((a.left + a.right) / 2) as f64;
            let cy = ((a.top + a.bottom) / 2) as f64;
            window.monitor_from_point(cx, cy).ok().flatten()
        })
        .or_else(|| window.primary_monitor().ok().flatten())
        .or_else(|| window.current_monitor().ok().flatten());
    let work = if let Some(m) = monitor {
        let a = m.work_area();
        crate::taskbar::Rect {
            left: a.position.x,
            top: a.position.y,
            right: a.position.x + a.size.width as i32,
            bottom: a.position.y + a.size.height as i32,
        }
    } else {
        crate::taskbar::Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        }
    };
    let effective_anchor = chosen_anchor.unwrap_or(crate::taskbar::Rect {
        left: work.left + 12,
        top: work.bottom,
        right: work.left + 96,
        bottom: work.bottom + 48,
    });
    (effective_anchor, work)
}

pub fn position_companion_at_taskbar(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
    anchor: Option<crate::taskbar::Rect>,
) -> Result<(), String> {
    let size = window.outer_size().map_err(|e| e.to_string())?;
    let (anchor_rect, work) = resolve_taskbar_anchor_and_work(app, window, anchor);
    let (target_x, target_y) =
        taskbar_companion_origin(anchor_rect, work, size.width as i32, size.height as i32);
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        set_window_rect_no_activate(
            hwnd.0 as isize,
            target_x,
            target_y,
            size.width as i32,
            size.height as i32,
        );
    } else {
        let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
    }
    #[cfg(not(windows))]
    let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
    Ok(())
}

pub fn resize_companion_taskbar(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
    width: f64,
    height: f64,
    anchor: Option<crate::taskbar::Rect>,
) -> Result<(), String> {
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let position = window.outer_position().map_err(|e| e.to_string())?;
    let size = window.outer_size().map_err(|e| e.to_string())?;
    let new_width = (width.clamp(40.0, 640.0) * scale).round() as u32;
    let new_height = (height.clamp(40.0, 900.0) * scale).round() as u32;
    let (anchor_rect, work) = resolve_taskbar_anchor_and_work(app, window, anchor);
    let (target_x, target_y) =
        taskbar_companion_origin(anchor_rect, work, new_width as i32, new_height as i32);
    if new_width == size.width
        && new_height == size.height
        && position.x == target_x
        && position.y == target_y
    {
        return Ok(());
    }
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        set_window_rect_no_activate(
            hwnd.0 as isize,
            target_x,
            target_y,
            new_width as i32,
            new_height as i32,
        );
    } else {
        let _ = window.set_size(tauri::PhysicalSize::new(new_width, new_height));
        let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
    }
    #[cfg(not(windows))]
    {
        let _ = window.set_size(tauri::PhysicalSize::new(new_width, new_height));
        let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
    }
    Ok(())
}

fn anchor_path(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path().app_local_data_dir().ok().map(|d| d.join("companion-position.json"))
}

fn load_or_cached_anchor(app: &tauri::AppHandle) -> Option<CompanionAnchor> {
    if let Ok(guard) = COMPANION_ANCHOR.lock() {
        if let Some(anchor) = *guard {
            return Some(anchor);
        }
    }
    let path = anchor_path(app)?;
    let bytes = fs::read(path).ok()?;
    let anchor: CompanionAnchor = serde_json::from_slice(&bytes).ok()?;
    if let Ok(mut guard) = COMPANION_ANCHOR.lock() {
        *guard = Some(anchor);
    }
    Some(anchor)
}

fn persist_anchor(app: &tauri::AppHandle, anchor: CompanionAnchor) {
    if let Ok(mut guard) = COMPANION_ANCHOR.lock() {
        if *guard == Some(anchor) {
            return;
        }
        *guard = Some(anchor);
    }
    if let Some(path) = anchor_path(app) {
        if let Ok(bytes) = serde_json::to_vec(&anchor) {
            let _ = fs::write(path, bytes);
        }
    }
}

fn clamp_anchor_to_monitors(window: &tauri::WebviewWindow, anchor: CompanionAnchor) -> CompanionAnchor {
    let scale = window.scale_factor().unwrap_or(1.0).max(1.0);
    let mut monitors = window.available_monitors().unwrap_or_default();
    if monitors.is_empty() {
        if let Ok(Some(primary)) = window.primary_monitor() {
            monitors.push(primary);
        }
    }
    if monitors.is_empty() {
        return anchor;
    }
    let orb_w = (80.0 * scale).round() as i32;
    let orb_h = (82.0 * scale).round() as i32;
    let margin = (8.0 * scale).round() as i32;
    let probe_x = anchor.right - orb_w / 2;
    let probe_y = anchor.bottom - orb_h / 2;
    let chosen = monitors
        .iter()
        .find(|m| {
            let a = m.work_area();
            let left = a.position.x;
            let top = a.position.y;
            let right = left + a.size.width as i32;
            let bottom = top + a.size.height as i32;
            probe_x >= left && probe_x <= right && probe_y >= top && probe_y <= bottom
        })
        .or_else(|| {
            monitors.iter().min_by_key(|m| {
                let a = m.work_area();
                let cx = a.position.x + a.size.width as i32 / 2;
                let cy = a.position.y + a.size.height as i32 / 2;
                (cx - probe_x).saturating_pow(2) + (cy - probe_y).saturating_pow(2)
            })
        });
    let Some(monitor) = chosen else {
        return anchor;
    };
    let area = monitor.work_area();
    let min_right = area.position.x + orb_w;
    let max_right = area.position.x + area.size.width as i32 - margin;
    let min_bottom = area.position.y + orb_h;
    let max_bottom = area.position.y + area.size.height as i32 - margin;
    CompanionAnchor {
        right: anchor.right.clamp(min_right, max_right.max(min_right)),
        bottom: anchor.bottom.clamp(min_bottom, max_bottom.max(min_bottom)),
    }
}

pub fn save_current_anchor(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
) -> Result<(), String> {
    let position = window.outer_position().map_err(|e| e.to_string())?;
    let size = window.outer_size().map_err(|e| e.to_string())?;
    if size.width == 0 || size.height == 0 {
        return Ok(());
    }
    let raw_anchor = CompanionAnchor {
        right: position.x + size.width as i32,
        bottom: position.y + size.height as i32,
    };
    let anchor = clamp_anchor_to_monitors(window, raw_anchor);
    persist_anchor(app, anchor);
    if anchor != raw_anchor {
        let target_x = anchor.right - size.width as i32;
        let target_y = anchor.bottom - size.height as i32;
        #[cfg(windows)]
        if let Ok(hwnd) = window.hwnd() {
            set_window_rect_no_activate(
                hwnd.0 as isize,
                target_x,
                target_y,
                size.width as i32,
                size.height as i32,
            );
            raise_window_no_activate(hwnd.0 as isize);
        } else {
            let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
        }
        #[cfg(not(windows))]
        let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
    }
    Ok(())
}

pub fn watch_companion_drag(app: tauri::AppHandle) {
    if DRAG_WATCHING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        // Wait briefly for the drag loop to begin, then poll until left mouse button is released.
        tokio::time::sleep(Duration::from_millis(60)).await;
        for _ in 0..750 {
            if !is_left_button_down() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        if let Some(window) = app.get_webview_window("companion") {
            let _ = save_current_anchor(&app, &window);
        }
        DRAG_WATCHING.store(false, std::sync::atomic::Ordering::Release);
    });
}

pub fn resize_companion_anchored(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
    width: f64,
    height: f64,
) -> Result<(), String> {
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let position = window.outer_position().map_err(|e| e.to_string())?;
    let size = window.outer_size().map_err(|e| e.to_string())?;
    let new_width = (width.clamp(40.0, 640.0) * scale).round() as u32;
    let new_height = (height.clamp(40.0, 900.0) * scale).round() as u32;
    let raw_anchor = load_or_cached_anchor(app).unwrap_or(CompanionAnchor {
        right: position.x + size.width as i32,
        bottom: position.y + size.height as i32,
    });
    let anchor = clamp_anchor_to_monitors(window, raw_anchor);
    if anchor != raw_anchor {
        persist_anchor(app, anchor);
    }
    let target_x = anchor.right - new_width as i32;
    let target_y = anchor.bottom - new_height as i32;
    if new_width == size.width && new_height == size.height && position.x == target_x && position.y == target_y {
        return Ok(());
    }
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        set_window_rect_no_activate(hwnd.0 as isize, target_x, target_y, new_width as i32, new_height as i32);
    } else {
        let _ = window.set_size(tauri::PhysicalSize::new(new_width, new_height));
        let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
    }
    #[cfg(not(windows))]
    {
        let _ = window.set_size(tauri::PhysicalSize::new(new_width, new_height));
        let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
    }
    Ok(())
}

/// Collapsed companion size in logical pixels; the page resizes it as content changes.
const COMPANION_WIDTH: f64 = 150.0;
const COMPANION_HEIGHT: f64 = 104.0;

async fn build_companion_window(app: &tauri::AppHandle) -> Result<tauri::WebviewWindow, String> {
    let build_app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        tauri::WebviewWindowBuilder::new(
            &build_app,
            "companion",
            tauri::WebviewUrl::App("companion.html".into()),
        )
        .title("TokenBar 任务宠物")
        .inner_size(COMPANION_WIDTH, COMPANION_HEIGHT)
        .transparent(true)
        .shadow(false)
        .decorations(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .visible(false)
        .build()
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Hides the companion window reliably even when it was shown via raw Win32
/// `ShowWindow(SW_SHOWNOACTIVATE)` (which leaves tao's cached `WindowFlags::VISIBLE`
/// as `false`, causing `window.hide()` alone to no-op). Also enables cursor
/// passthrough so a hidden companion window can never intercept mouse events.
pub fn hide_companion_window(window: &tauri::WebviewWindow) {
    let _ = window.hide();
    let _ = window.set_ignore_cursor_events(true);
    #[cfg(windows)]
    {
        let native_win = window.clone();
        let _ = window.app_handle().run_on_main_thread(move || {
            if let Ok(hwnd) = native_win.hwnd() {
                hide_window_native(hwnd.0 as isize);
            }
        });
    }
}

/// Pre-creates or returns the companion window while keeping it hidden for taskbar flyout mode.
pub async fn ensure_companion_ready_hidden(
    app: &tauri::AppHandle,
) -> Result<tauri::WebviewWindow, String> {
    if let Some(window) = app.get_webview_window("companion") {
        return Ok(window);
    }
    let window = build_companion_window(app).await?;
    let _ = position_companion_at_taskbar(app, &window, None);
    hide_companion_window(&window);
    Ok(window)
}

pub async fn ensure_companion_window(
    app: &tauri::AppHandle,
    visible: bool,
    focus: bool,
) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("companion") {
        if visible {
            if let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) {
                let raw_anchor = load_or_cached_anchor(app).unwrap_or(CompanionAnchor {
                    right: pos.x + size.width as i32,
                    bottom: pos.y + size.height as i32,
                });
                let anchor = clamp_anchor_to_monitors(&window, raw_anchor);
                persist_anchor(app, anchor);
                let _ = window.set_position(tauri::PhysicalPosition::new(
                    anchor.right - size.width as i32,
                    anchor.bottom - size.height as i32,
                ));
            }
            let _ = window.set_ignore_cursor_events(false);
            let _ = window.show();
            #[cfg(windows)]
            if let Ok(hwnd) = window.hwnd() {
                raise_window_no_activate(hwnd.0 as isize);
            }
            if focus {
                let _ = window.set_focus();
            }
        } else {
            hide_companion_window(&window);
        }
        return Ok(());
    }
    if !visible {
        return Ok(());
    }
    let window = build_companion_window(app).await?;

    if let Ok(size) = window.outer_size() {
        let anchor = if let Some(saved) = load_or_cached_anchor(app) {
            clamp_anchor_to_monitors(&window, saved)
        } else if let Ok(Some(monitor)) = window.primary_monitor() {
            let area = monitor.work_area();
            clamp_anchor_to_monitors(
                &window,
                CompanionAnchor {
                    right: area.position.x + area.size.width as i32 - 24,
                    bottom: area.position.y + area.size.height as i32 - 24,
                },
            )
        } else {
            CompanionAnchor {
                right: 1200,
                bottom: 800,
            }
        };
        persist_anchor(app, anchor);
        let _ = window.set_position(tauri::PhysicalPosition::new(
            anchor.right - size.width as i32,
            anchor.bottom - size.height as i32,
        ));
    }
    let _ = window.show();
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        raise_window_no_activate(hwnd.0 as isize);
    }
    if focus {
        let _ = window.set_focus();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskbar::Rect;

    #[test]
    fn taskbar_anchor_falls_back_to_platform_capsule_when_idle() {
        let tasks = Rect { left: 700, top: 1032, right: 790, bottom: 1070 };
        let host = Rect { left: 796, top: 1032, right: 896, bottom: 1070 };
        assert_eq!(pick_taskbar_anchor(None, Some(tasks), Some(host)), Some(tasks));
        assert_eq!(pick_taskbar_anchor(None, None, Some(host)), Some(host));
        assert_eq!(pick_taskbar_anchor(None, None, None), None);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "creates real Win32/WebView2 windows to verify tao/Win32 hit-testing"]
    fn toast_hide_clears_topmost_hit_test() {
        use std::sync::mpsc;
        use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GA_ROOT, GWL_EXSTYLE, GetAncestor, GetWindowLongW, GetWindowRect, IsWindowVisible,
            WS_EX_TOPMOST, WS_EX_TRANSPARENT, WindowFromPoint,
        };

        fn inspect_on_ui(
            handle: &tauri::AppHandle,
            comp_raw: isize,
            back_raw: isize,
        ) -> (bool, bool, bool, isize) {
            // Wait briefly for Win32/DWM to apply pending messages, then flush behind
            // any queued main-thread work so we observe the settled Win32 state.
            std::thread::sleep(Duration::from_millis(120));
            let (tx, rx) = mpsc::channel();
            handle
                .run_on_main_thread(move || {
                    let state = unsafe {
                        let comp = comp_raw as HWND;
                        let visible = IsWindowVisible(comp) != 0;
                        let ex = GetWindowLongW(comp, GWL_EXSTYLE) as u32;
                        let topmost = (ex & WS_EX_TOPMOST) != 0;
                        let transparent = (ex & WS_EX_TRANSPARENT) != 0;
                        let mut rc = std::mem::zeroed::<RECT>();
                        GetWindowRect(comp, &mut rc);
                        let pt = POINT {
                            x: (rc.left + rc.right) / 2,
                            y: (rc.top + rc.bottom) / 2,
                        };
                        let hit = WindowFromPoint(pt);
                        let hit_root = if hit.is_null() {
                            std::ptr::null_mut()
                        } else {
                            GetAncestor(hit, GA_ROOT)
                        };
                        let _ = back_raw;
                        (visible, topmost, transparent, hit_root as isize)
                    };
                    let _ = tx.send(state);
                })
                .expect("queue inspect on main thread");
            rx.recv_timeout(Duration::from_secs(5))
                .expect("inspect timed out")
        }

        let temp_dir = std::env::temp_dir().join(format!(
            "tokenbar-companion-hit-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).expect("create temp webview2 dir");

        let mut ctx = tauri::generate_context!();
        ctx.config_mut().app.windows.clear();
        ctx.config_mut().identifier = "com.wuruoye.tokenbar.windows.test".into();

        let app = tauri::Builder::default()
            .any_thread()
            .build(ctx)
            .expect("build tauri test app");

        let backdrop = tauri::WebviewWindowBuilder::new(
            &app,
            "backdrop",
            tauri::WebviewUrl::External("about:blank".parse().unwrap()),
        )
        .data_directory(temp_dir.clone())
        .title("TokenBar HitTest Backdrop")
        .position(120.0, 120.0)
        .inner_size(640.0, 420.0)
        .decorations(false)
        .visible(true)
        .build()
        .expect("build backdrop window");

        let companion = tauri::WebviewWindowBuilder::new(
            &app,
            "companion",
            tauri::WebviewUrl::External("about:blank".parse().unwrap()),
        )
        .data_directory(temp_dir.clone())
        .title("TokenBar Test Companion")
        .position(180.0, 180.0)
        .inner_size(328.0, 101.0)
        .transparent(true)
        .shadow(false)
        .decorations(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .visible(false)
        .build()
        .expect("build companion window");

        let comp_id = companion.hwnd().expect("companion hwnd").0 as isize;
        let back_id = backdrop.hwnd().expect("backdrop hwnd").0 as isize;
        let handle = app.handle().clone();
        let (done_tx, done_rx) = mpsc::channel::<Result<(), String>>();

        let driver = std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                std::thread::sleep(Duration::from_millis(400));

                // Stage 0: initial hidden state after hide_companion_window
                hide_companion_window(&companion);
                let (vis, _top, trans, hit_root) = inspect_on_ui(&handle, comp_id, back_id);
                println!(
                    "[Stage 0 initial-hidden] visible={vis} transparent={trans} hit_is_backdrop={}",
                    hit_root == back_id
                );
                assert!(!vis, "initial companion must be hidden");
                assert!(trans, "initial companion must enable WS_EX_TRANSPARENT");
                assert_eq!(hit_root, back_id, "initial hidden companion must not block backdrop");

                // Stage 1: show toast via production sequence (set_ignore_cursor_events(false) -> run_on_main_thread(show_window_no_activate))
                let _ = companion.set_ignore_cursor_events(false);
                let show_win = companion.clone();
                let _ = handle.run_on_main_thread(move || {
                    if let Ok(hwnd) = show_win.hwnd() {
                        show_window_no_activate(hwnd.0 as isize);
                    }
                });
                let (vis, top, trans, hit_root) = inspect_on_ui(&handle, comp_id, back_id);
                println!(
                    "[Stage 1 toast-shown] visible={vis} topmost={top} transparent={trans} hit_is_companion={}",
                    hit_root == comp_id
                );
                assert!(vis, "toast must be visible after show_window_no_activate");
                assert!(top, "toast must stay topmost while shown");
                assert!(!trans, "toast must be clickable while shown");
                assert_eq!(hit_root, comp_id, "visible toast must receive pointer hits");

                // Stage 2: reproduce the pre-fix tao bug using bare window.hide()
                let _ = companion.hide();
                let (vis_bug, top_bug, trans_bug, hit_bug) =
                    inspect_on_ui(&handle, comp_id, back_id);
                println!(
                    "[Stage 2 bare-window-hide-repro] visible={vis_bug} topmost={top_bug} transparent={trans_bug} still_blocking={}",
                    hit_bug == comp_id
                );
                assert!(
                    vis_bug && !trans_bug && hit_bug == comp_id,
                    "bare window.hide() reproduces the stale tao WindowFlags::VISIBLE bug"
                );

                // Stage 3: verify our fix hide_companion_window clears visibility & click-blocking
                hide_companion_window(&companion);
                let (vis, _top, trans, hit_root) = inspect_on_ui(&handle, comp_id, back_id);
                println!(
                    "[Stage 3 hide_companion_window] visible={vis} transparent={trans} hit_is_backdrop={}",
                    hit_root == back_id
                );
                assert!(!vis, "hide_companion_window must clear WS_VISIBLE");
                assert!(trans, "hide_companion_window must set WS_EX_TRANSPARENT");
                assert_eq!(hit_root, back_id, "hidden companion must pass clicks through to backdrop");

                // Stage 4: second toast cycle (show -> hide_companion_window)
                let _ = companion.set_ignore_cursor_events(false);
                let show_win2 = companion.clone();
                let _ = handle.run_on_main_thread(move || {
                    if let Ok(hwnd) = show_win2.hwnd() {
                        show_window_no_activate(hwnd.0 as isize);
                    }
                });
                let (vis, _top, trans, hit_root) = inspect_on_ui(&handle, comp_id, back_id);
                println!(
                    "[Stage 4a second-toast-shown] visible={vis} transparent={trans} hit_is_companion={}",
                    hit_root == comp_id
                );
                assert!(vis && !trans && hit_root == comp_id);

                hide_companion_window(&companion);
                let (vis, _top, trans, hit_root) = inspect_on_ui(&handle, comp_id, back_id);
                println!(
                    "[Stage 4b second-toast-hidden] visible={vis} transparent={trans} hit_is_backdrop={}",
                    hit_root == back_id
                );
                assert!(!vis && trans && hit_root == back_id);

                // Stage 5: normal flyout / floating window.show() restores interactivity, then hide_companion_window hides cleanly
                let _ = companion.set_ignore_cursor_events(false);
                let _ = companion.show();
                let (vis, _top, trans, hit_root) = inspect_on_ui(&handle, comp_id, back_id);
                println!(
                    "[Stage 5a flyout-show] visible={vis} transparent={trans} hit_is_companion={}",
                    hit_root == comp_id
                );
                assert!(vis && !trans && hit_root == comp_id);

                hide_companion_window(&companion);
                let (vis, _top, trans, hit_root) = inspect_on_ui(&handle, comp_id, back_id);
                println!(
                    "[Stage 5b flyout-hidden] visible={vis} transparent={trans} hit_is_backdrop={}",
                    hit_root == back_id
                );
                assert!(!vis && trans && hit_root == back_id);

                let _ = companion.destroy();
                let _ = backdrop.destroy();
            }));
            let res = outcome.map_err(|payload| {
                if let Some(msg) = payload.downcast_ref::<&str>() {
                    (*msg).to_string()
                } else if let Some(msg) = payload.downcast_ref::<String>() {
                    msg.clone()
                } else {
                    "panic in hit-test driver".to_string()
                }
            });
            let _ = done_tx.send(res);
            handle.exit(0);
        });

        let exit_code = app.run_return(|_, _| {});
        let _ = driver.join();
        let _ = fs::remove_dir_all(&temp_dir);
        assert_eq!(exit_code, 0);
        if let Err(err) = done_rx.recv().expect("driver result") {
            panic!("{err}");
        }
    }
}
