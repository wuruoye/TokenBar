//! Native taskbar buttons. Only our own windows are created, moved and destroyed.
//! Explorer's task buttons and notification area are never resized.
use crate::Dashboard;
use serde::Serialize;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Condvar, Mutex, RwLock,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
impl Rect {
    pub fn width(self) -> i32 {
        self.right - self.left
    }
    pub fn height(self) -> i32 {
        self.bottom - self.top
    }
    fn intersects(self, other: Self) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    Tasks,
    Platform(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub kind: SegmentKind,
    pub line1: String,
    pub line2: String,
    pub accessible: String,
    pub dot_rgb: (u8, u8, u8),
    pub highlight: Option<(u8, u8, u8)>,
    pub stale: bool,
}

pub fn segment_gap(dpi: u32) -> i32 {
    ((6 * dpi as i64) / 96).max(4) as i32
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Position {
    #[default]
    LeftInner,
    Left,
    Right,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Model {
    enabled: bool,
    companion_taskbar: bool,
    position: Position,
    segments: Vec<Segment>,
}
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub attached: bool,
    pub message: String,
    pub rect: Option<Rect>,
    pub taskbar_rect: Option<Rect>,
    pub segment_count: usize,
    pub painted: bool,
}
struct Shared {
    model: RwLock<Model>,
    model_gen: AtomicU64,
    status: RwLock<Status>,
    manager: AtomicUsize,
    layout: RwLock<Option<Layout>>,
    layout_gen: AtomicU64,
    layout_wake: (Mutex<u64>, Condvar),
    paint_mask: AtomicUsize,
    tasks_rect: RwLock<Option<Rect>>,
}
#[derive(Clone, PartialEq, Eq)]
struct Layout {
    parent: usize,
    bounds: Rect,
    occupied: Vec<Rect>,
}
#[derive(Clone)]
pub struct Controller(Arc<Shared>);
impl Controller {
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            model: RwLock::new(Model::default()),
            model_gen: AtomicU64::new(0),
            status: RwLock::new(Status::default()),
            manager: AtomicUsize::new(0),
            layout: RwLock::new(None),
            layout_gen: AtomicU64::new(0),
            layout_wake: (Mutex::new(0), Condvar::new()),
            paint_mask: AtomicUsize::new(0),
            tasks_rect: RwLock::new(None),
        }))
    }
    fn notify_layout_worker(&self) {
        let (lock, cvar) = &self.0.layout_wake;
        if let Ok(mut seq) = lock.lock() {
            *seq = seq.wrapping_add(1);
            cvar.notify_all();
        }
    }
    pub fn tasks_anchor_rect(&self) -> Option<Rect> {
        *self.0.tasks_rect.read().unwrap_or_else(|e| e.into_inner())
    }
    pub fn start(&self, app: tauri::AppHandle) {
        #[cfg(windows)]
        native::start(self.clone(), app);
        #[cfg(not(windows))]
        let _ = app;
    }
    pub fn update(&self, dashboard: &Dashboard) {
        let next = model(dashboard);
        let (changed, reenabled) = {
            let mut current = self.0.model.write().unwrap_or_else(|e| e.into_inner());
            if *current == next {
                (false, false)
            } else {
                let reenabled = !current.enabled && next.enabled;
                *current = next;
                self.0.model_gen.fetch_add(1, Ordering::AcqRel);
                (true, reenabled)
            }
        };
        if reenabled {
            self.notify_layout_worker();
        }
        if changed {
            #[cfg(windows)]
            native::wake(self.0.manager.load(Ordering::Acquire));
        }
    }
    pub fn status(&self) -> Status {
        self.0
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn set_status(&self, value: Status) {
        let mut previous = self.0.status.write().unwrap_or_else(|e| e.into_inner());
        if previous.attached != value.attached || previous.message != value.message {
            crate::diagnostics::record("taskbar-state", serde_json::json!({
                "attached":value.attached, "painted":value.painted, "message":value.message,
            }));
        }
        *previous = value;
    }
    pub fn pointer_pressed(&self) -> bool {
        #[cfg(windows)]
        {
            native::pointer_pressed(self.status().rect)
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
    pub fn stop(&self) {
        self.notify_layout_worker();
        #[cfg(windows)]
        native::stop(self.0.manager.load(Ordering::Acquire));
    }
}
fn compact(value: i64) -> String {
    match value {
        v if v >= 1_000_000_000 => format!("{:.0}B", v as f64 / 1_000_000_000.0),
        v if v >= 1_000_000 => format!("{:.0}M", v as f64 / 1_000_000.0),
        v if v >= 1_000 => format!("{:.0}K", v as f64 / 1_000.0),
        v => v.max(0).to_string(),
    }
}
fn is_awaiting_reply(task: &tokenbar_helper::desktop_tasks::DesktopUnreadTask) -> bool {
    task.last_reply_preview
        .as_deref()
        .map(str::trim)
        .is_some_and(|text| text.ends_with('?') || text.ends_with('？'))
}

fn tasks_segment(dashboard: &Dashboard) -> Option<Segment> {
    let tasks = &dashboard.desktop_tasks;
    let running_count = tasks.running.len() + tasks.background.len();
    let unread_count = tasks.unread.len();
    if running_count == 0 && unread_count == 0 {
        return None;
    }
    let waiting_count = tasks.unread.iter().filter(|t| is_awaiting_reply(t)).count();
    let (line1, line2, dot_rgb, highlight) = if unread_count > 0 {
        let color = if waiting_count > 0 {
            (245, 158, 11)
        } else {
            (242, 120, 92)
        };
        let l1 = if waiting_count > 0 {
            format!("待回答 {waiting_count}")
        } else {
            format!("已完成 {unread_count}")
        };
        let l2 = if running_count > 0 {
            format!("{running_count} 运行中")
        } else if unread_count == 1 {
            "点击直达会话".into()
        } else {
            "点击查看".into()
        };
        (l1, l2, color, Some(color))
    } else {
        (
            format!("任务 {running_count} 运行"),
            if running_count == 1 {
                "点击直达会话".into()
            } else {
                "点击查看进度".into()
            },
            (52, 211, 153),
            None,
        )
    };
    let accessible = format!("桌面任务：{line1}，{line2}；点击打开任务面板");
    Some(Segment {
        kind: SegmentKind::Tasks,
        line1,
        line2,
        accessible,
        dot_rgb,
        highlight,
        stale: false,
    })
}

fn model(dashboard: &Dashboard) -> Model {
    let settings = &dashboard.settings;
    let companion_taskbar = settings.show_companion && settings.companion_mode == "taskbar";
    let mut segments = Vec::new();
    if companion_taskbar {
        if let Some(seg) = tasks_segment(dashboard) {
            segments.push(seg);
        }
    }
    let platforms = [
        ("codex", "Codex", "Codex", (52, 211, 153)),
        ("claude", "Claude", "Claude", (240, 148, 117)),
        ("grok", "Grok", "Grok", (96, 165, 250)),
        ("antigravity", "AGY", "Antigravity", (163, 150, 255)),
    ];
    segments.extend(
        platforms
            .into_iter()
            .filter(|(platform, _, _, _)| {
                if settings.taskbar_platform != "all" {
                    return *platform == settings.taskbar_platform
                        && settings.is_platform_enabled(platform);
                }
                settings.is_platform_enabled(platform)
            })
            .map(|(platform, short, full, dot_rgb)| {
                let assistant_for_platform = dashboard
                    .desktop_tasks
                    .assistant
                    .as_ref()
                    .filter(|a| a.platform == platform);
                let dot_rgb = match assistant_for_platform {
                    Some(a) if a.is_running => (52, 211, 153),
                    _ => dot_rgb,
                };
                let today = crate::sync::displayed_today(dashboard, platform)
                    .map(compact)
                    .unwrap_or_else(|| "—".into());
                let quota = dashboard.quotas.get(platform);
                let weekly = quota
                    .and_then(|q| q.weekly.as_ref())
                    .map(|w| format!("{:.0}%", (100.0 - w.used_percent).clamp(0.0, 100.0).round()))
                    .unwrap_or_else(|| "—".into());
                let stale = (dashboard.error.is_some() && dashboard.snapshot.is_some())
                    || quota.is_some_and(|q| q.error.is_some() && q.weekly.is_some());
                let action_hint = match assistant_for_platform {
                    Some(a) => format!("左键打开{}，右键展开用量面板", a.title),
                    None => "点击展开".into(),
                };
                let accessible = format!(
                    "{full} 今日 {today} tokens，周额度剩余 {weekly}{}；{action_hint}",
                    if stale { "（上次结果）" } else { "" }
                );
                Segment {
                    kind: SegmentKind::Platform(platform.into()),
                    line1: format!("{short} {today}"),
                    line2: format!("周余 {weekly}"),
                    accessible,
                    dot_rgb,
                    highlight: None,
                    stale,
                }
            }),
    );
    let position = match settings.taskbar_position.as_str() {
        "left" => Position::Left,
        "right" => Position::Right,
        _ => Position::LeftInner,
    };
    Model {
        enabled: settings.taskbar_enabled,
        companion_taskbar,
        position,
        segments,
    }
}

/// Find a free interval without covering task buttons, widgets or the tray.
fn free_slot(
    start: i32,
    end: i32,
    occupied: &[(i32, i32)],
    desired: i32,
    minimum: i32,
    position: Position,
    inner_margin: i32,
    left_aligned_threshold: i32,
) -> Option<(i32, i32)> {
    if desired <= 0 || minimum <= 0 || end <= start {
        return None;
    }
    let mut intervals: Vec<_> = occupied
        .iter()
        .map(|&(a, b)| (a.max(start), b.min(end)))
        .filter(|(a, b)| b > a)
        .collect();
    intervals.sort_unstable();
    let mut gaps = Vec::new();
    let mut cursor = start;
    for (a, b) in intervals {
        if a > cursor {
            gaps.push((cursor, a));
        }
        cursor = cursor.max(b);
    }
    if cursor < end {
        gaps.push((cursor, end));
    }
    let total_gaps = gaps.len();
    if matches!(position, Position::Right) {
        gaps.reverse();
    }
    let gap = gaps.iter().find(|(a, b)| b - a >= desired).or_else(|| {
        gaps.iter()
            .filter(|(a, b)| b - a >= minimum)
            .max_by_key(|(a, b)| b - a)
    })?;
    let width = desired.min(gap.1 - gap.0);
    let offset = match position {
        Position::Left => gap.0,
        Position::Right => gap.1 - width,
        Position::LeftInner => {
            if total_gaps == 1 && gap.0 > start + left_aligned_threshold {
                gap.0
            } else {
                (gap.1 - inner_margin - width).max(gap.0)
            }
        }
    };
    Some((offset, width))
}

pub fn panel_position(anchor: Rect, work: Rect, width: i32, height: i32) -> (i32, i32) {
    let gap = 8;
    let (x, y) = if anchor.bottom <= work.top {
        (anchor.left + (anchor.width() - width) / 2, work.top + gap)
    } else if anchor.right <= work.left {
        (work.left + gap, anchor.top)
    } else if anchor.left >= work.right {
        (work.right - width - gap, anchor.top)
    } else {
        (
            anchor.left + (anchor.width() - width) / 2,
            anchor.top - height - gap,
        )
    };
    (
        x.clamp(work.left, (work.right - width).max(work.left)),
        y.clamp(work.top, (work.bottom - height).max(work.top)),
    )
}
pub fn hides_on_click(visible: bool, active: &str, clicked: &str) -> bool {
    visible && active == clicked
}

fn foreign_window_obstacle(
    bounds: Rect,
    item: Rect,
    visible: bool,
    pid: u32,
    shell_pid: u32,
    own_pid: u32,
    padding: i32,
) -> Option<Rect> {
    (visible
        && pid != 0
        && pid != shell_pid
        && pid != own_pid
        && item.width() > 0
        && item.height() > 0
        && bounds.intersects(item))
    .then_some(Rect {
        left: item.left - padding,
        top: item.top - padding,
        right: item.right + padding,
        bottom: item.bottom + padding,
    })
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::{
        mem::{size_of, zeroed},
        ptr::{null, null_mut},
        time::{Duration, Instant},
    };
    use windows::Win32::{
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
        UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationCondition,
            TreeScope_Descendants, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
            UIA_ControlTypePropertyId, UIA_EditControlTypeId, UIA_IsOffscreenPropertyId,
            UIA_ListItemControlTypeId, UIA_ProcessIdPropertyId,
        },
    };
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::{LibraryLoader::GetModuleHandleW, Registry::*},
        UI::{
            HiDpi::{
                GetDpiForMonitor, GetDpiForWindow, SetThreadDpiAwarenessContext,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
            },
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
            WindowsAndMessaging::*,
        },
    };
    const UPDATE: u32 = WM_APP + 20;
    const TIMER: usize = 41;
    const TICK_FALLBACK_MS: u32 = 15_000;
    const LAYOUT_PROBE_INTERVAL: Duration = Duration::from_millis(2_000);
    const LAYOUT_UIA_FALLBACK_INTERVAL: Duration = Duration::from_secs(15);
    const LAYOUT_CHANGE_SETTLE: Duration = Duration::from_millis(220);
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }
    fn rect(rect: RECT) -> Rect {
        Rect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
    unsafe fn window_rect(hwnd: HWND) -> Option<Rect> {
        let mut value = zeroed();
        (GetWindowRect(hwnd, &mut value) != 0).then(|| rect(value))
    }
    unsafe fn taskbar_dpi(taskbar: HWND) -> u32 {
        let win_dpi = if taskbar.is_null() {
            0
        } else {
            GetDpiForWindow(taskbar)
        };
        let monitor = MonitorFromWindow(taskbar, MONITOR_DEFAULTTONEAREST);
        let mut mx = 0u32;
        let mut my = 0u32;
        let mon_dpi = if !monitor.is_null()
            && GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut mx, &mut my) == 0
        {
            mx
        } else {
            0
        };
        win_dpi.max(mon_dpi).max(96)
    }

    pub fn start(controller: Controller, app: tauri::AppHandle) {
        let error_controller = controller.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("tokenbar-taskbar".into())
            .spawn(move || unsafe {
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let module = GetModuleHandleW(null());
                let classes: [(&str, WNDPROC); 2] = [
                    ("TokenBarTaskbarManager", Some(manager_proc)),
                    ("TokenBarTaskbarWindow", Some(host_proc)),
                ];
                for (name, proc) in classes {
                    let name = wide(name);
                    let class = WNDCLASSW {
                        lpfnWndProc: proc,
                        hInstance: module,
                        lpszClassName: name.as_ptr(),
                        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                        ..zeroed()
                    };
                    RegisterClassW(&class);
                }
                let mut context = Box::new(Native {
                    controller: controller.clone(),
                    app,
                    host: null_mut(),
                    parent: null_mut(),
                    buttons: vec![],
                    host_context: None,
                    last_model: Model::default(),
                    last_model_gen: u64::MAX,
                    last_layout_gen: u64::MAX,
                    last_rect: None,
                    last_bounds: None,
                    last_host_origin: None,
                    last_button_rects: vec![],
                    last_foreign: vec![],
                    last_dpi: 0,
                    light: true,
                });
                let pointer: *mut Native = &mut *context;
                let manager = CreateWindowExW(
                    0,
                    wide("TokenBarTaskbarManager").as_ptr(),
                    wide("TokenBar taskbar manager").as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    module,
                    pointer.cast(),
                );
                if manager.is_null() {
                    controller.set_status(Status {
                        message: "无法创建任务栏显示，请使用托盘图标。".into(),
                        ..Default::default()
                    });
                } else {
                    controller
                        .0
                        .manager
                        .store(manager as usize, Ordering::Release);
                    start_layout_worker(controller.clone());
                    SetTimer(manager, TIMER, TICK_FALLBACK_MS, None);
                    PostMessageW(manager, UPDATE, 0, 0);
                    let mut message = zeroed();
                    while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                    crate::diagnostics::record("taskbar-loop-ended", serde_json::json!({}));
                    controller.0.manager.store(0, Ordering::Release);
                    controller.notify_layout_worker();
                }
                context.destroy_host();
                drop(context);
            })
        {
            error_controller.set_status(Status {
                message: format!("任务栏显示未启动：{error}"),
                ..Default::default()
            });
        }
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct TaskbarProbe {
        parent: usize,
        bounds: Rect,
        dpi: u32,
        shell_hash: u64,
        windows_hash: u64,
    }

    fn mix_u64(mut x: u64) -> u64 {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }

    fn fnv_step(hash: &mut u64, value: u64) {
        *hash ^= value;
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }

    /// Commutative hash of visible taskbar-eligible top-level windows so Alt-Tab Z-order
    /// changes produce the same hash while opening/closing app windows triggers a UIA scan.
    unsafe fn taskbar_windows_signature() -> u64 {
        struct Acc {
            xor: u64,
            sum: u64,
            count: u64,
        }
        unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> i32 {
            if IsWindowVisible(hwnd) == 0 || !GetWindow(hwnd, GW_OWNER).is_null() {
                return 1;
            }
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TOOLWINDOW) != 0 {
                return 1;
            }
            let acc = &mut *(lparam as *mut Acc);
            let h = mix_u64(hwnd as usize as u64);
            acc.xor ^= h;
            acc.sum = acc.sum.wrapping_add(h);
            acc.count += 1;
            1
        }
        let mut acc = Acc {
            xor: 0,
            sum: 0,
            count: 0,
        };
        EnumWindows(Some(visit), (&mut acc as *mut Acc) as LPARAM);
        let mut out = 0xcbf2_9ce4_8422_2325u64;
        fnv_step(&mut out, acc.xor);
        fnv_step(&mut out, acc.sum);
        fnv_step(&mut out, acc.count);
        out
    }

    unsafe fn probe_taskbar(parent: HWND, bounds: Rect, dpi: u32) -> TaskbarProbe {
        let mut shell_hash = 0xcbf2_9ce4_8422_2325u64;
        for class in ["TrayNotifyWnd", "Start", "ReBarWindow32"] {
            let child = FindWindowExW(parent, null_mut(), wide(class).as_ptr(), null());
            if let Some(r) = window_rect(child) {
                fnv_step(&mut shell_hash, (r.left as u32 as u64) | ((r.top as u32 as u64) << 32));
                fnv_step(&mut shell_hash, (r.right as u32 as u64) | ((r.bottom as u32 as u64) << 32));
            } else {
                fnv_step(&mut shell_hash, 0);
            }
        }
        let mut foreign = foreign_windows(parent, bounds, (5 * dpi / 96) as i32);
        foreign.sort_unstable_by_key(|r| (r.left, r.top, r.right, r.bottom));
        for r in foreign {
            fnv_step(&mut shell_hash, (r.left as u32 as u64) | ((r.top as u32 as u64) << 32));
            fnv_step(&mut shell_hash, (r.right as u32 as u64) | ((r.bottom as u32 as u64) << 32));
        }
        TaskbarProbe {
            parent: parent as usize,
            bounds,
            dpi,
            shell_hash,
            windows_hash: taskbar_windows_signature(),
        }
    }

    struct UiaQuery {
        condition: IUIAutomationCondition,
        cache: IUIAutomationCacheRequest,
    }

    unsafe fn build_uia_query(automation: &IUIAutomation) -> Option<UiaQuery> {
        let condition = automation
            .ControlViewCondition()
            .or_else(|_| automation.CreateTrueCondition())
            .ok()?;
        let cache = automation.CreateCacheRequest().ok()?;
        for property in [
            UIA_ProcessIdPropertyId,
            UIA_ControlTypePropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_BoundingRectanglePropertyId,
        ] {
            cache.AddProperty(property).ok()?;
        }
        Some(UiaQuery { condition, cache })
    }

    fn wait_layout_wake(controller: &Controller, seen_seq: &mut u64, timeout: Duration) -> bool {
        let (lock, cvar) = &controller.0.layout_wake;
        let Ok(guard) = lock.lock() else {
            std::thread::sleep(timeout);
            return false;
        };
        if *guard != *seen_seq {
            *seen_seq = *guard;
            return true;
        }
        let Ok((guard, _)) = cvar.wait_timeout(guard, timeout) else {
            return false;
        };
        if *guard != *seen_seq {
            *seen_seq = *guard;
            true
        } else {
            false
        }
    }

    fn start_layout_worker(controller: Controller) {
        // UIA must run on an MTA thread that owns no windows. Querying our
        // taskbar buttons on their message-loop thread can deadlock Win32 focus.
        let _ = std::thread::Builder::new()
            .name("tokenbar-taskbar-layout".into())
            .spawn(move || unsafe {
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                    return;
                }
                let automation: Option<IUIAutomation> =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
                let uia_query = automation.as_ref().and_then(|a| build_uia_query(a));
                let mut last_probe: Option<TaskbarProbe> = None;
                let mut last_uia_at: Option<Instant> = None;
                let mut has_layout = false;
                let mut wake_seq = 0u64;
                while controller.0.manager.load(Ordering::Acquire) != 0 {
                    let enabled = controller
                        .0
                        .model
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .enabled;
                    if !enabled {
                        if wait_layout_wake(
                            &controller,
                            &mut wake_seq,
                            LAYOUT_UIA_FALLBACK_INTERVAL,
                        ) {
                            last_uia_at = None;
                        }
                        continue;
                    }
                    let parent = FindWindowW(wide("Shell_TrayWnd").as_ptr(), null());
                    let bounds = window_rect(parent).filter(|r| r.width() > 0 && r.height() > 0);
                    let Some(bounds) = bounds else {
                        let changed = {
                            let mut slot = controller
                                .0
                                .layout
                                .write()
                                .unwrap_or_else(|e| e.into_inner());
                            if slot.is_some() {
                                *slot = None;
                                controller.0.layout_gen.fetch_add(1, Ordering::AcqRel);
                                true
                            } else {
                                false
                            }
                        };
                        has_layout = false;
                        last_probe = None;
                        if changed {
                            wake(controller.0.manager.load(Ordering::Acquire));
                        }
                        wait_layout_wake(&controller, &mut wake_seq, LAYOUT_PROBE_INTERVAL);
                        continue;
                    };
                    let dpi = taskbar_dpi(parent);
                    let probe = probe_taskbar(parent, bounds, dpi);
                    let geometry_changed = last_probe.is_none_or(|prev| {
                        prev.parent != probe.parent
                            || prev.bounds != probe.bounds
                            || prev.dpi != probe.dpi
                            || prev.shell_hash != probe.shell_hash
                    });
                    let windows_changed =
                        last_probe.is_some_and(|prev| prev.windows_hash != probe.windows_hash);
                    let fallback_due = last_uia_at
                        .is_none_or(|at| at.elapsed() >= LAYOUT_UIA_FALLBACK_INTERVAL);
                    let should_scan = !has_layout || geometry_changed || windows_changed || fallback_due;
                    if should_scan {
                        // Let Explorer finish animating a newly opened/closed taskbar button.
                        if has_layout && windows_changed && !geometry_changed {
                            wait_layout_wake(&controller, &mut wake_seq, LAYOUT_CHANGE_SETTLE);
                            if controller.0.manager.load(Ordering::Acquire) == 0 {
                                break;
                            }
                        }
                        let layout = automation
                            .as_ref()
                            .zip(uia_query.as_ref())
                            .and_then(|(automation, query)| {
                                let occupied = Native::occupied(
                                    automation,
                                    query,
                                    parent,
                                    bounds,
                                    (5 * dpi / 96) as i32,
                                )?;
                                Some(Layout {
                                    parent: parent as usize,
                                    bounds,
                                    occupied,
                                })
                            });
                        has_layout = layout.is_some();
                        last_probe = Some(probe_taskbar(parent, bounds, dpi));
                        last_uia_at = Some(Instant::now());
                        let changed = {
                            let mut slot = controller
                                .0
                                .layout
                                .write()
                                .unwrap_or_else(|e| e.into_inner());
                            if *slot == layout {
                                false
                            } else {
                                *slot = layout;
                                controller.0.layout_gen.fetch_add(1, Ordering::AcqRel);
                                true
                            }
                        };
                        if changed {
                            wake(controller.0.manager.load(Ordering::Acquire));
                        }
                    }
                    let woke = wait_layout_wake(&controller, &mut wake_seq, LAYOUT_PROBE_INTERVAL);
                    if woke {
                        // Force an immediate re-scan when explicitly woken (e.g. taskbar bounds mismatch).
                        last_uia_at = None;
                    }
                }
                drop(uia_query);
                drop(automation);
                CoUninitialize();
            });
    }
    pub fn wake(hwnd: usize) {
        if hwnd != 0 {
            unsafe {
                PostMessageW(hwnd as HWND, UPDATE, 0, 0);
            }
        }
    }
    pub fn stop(hwnd: usize) {
        if hwnd != 0 {
            unsafe {
                PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
    }
    pub fn pointer_pressed(area: Option<Rect>) -> bool {
        let Some(area) = area else {
            return false;
        };
        unsafe {
            let mut point = POINT { x: 0, y: 0 };
            GetAsyncKeyState(VK_LBUTTON as i32) < 0
                && GetCursorPos(&mut point) != 0
                && point.x >= area.left
                && point.x < area.right
                && point.y >= area.top
                && point.y < area.bottom
        }
    }
    struct Native {
        controller: Controller,
        app: tauri::AppHandle,
        host: HWND,
        parent: HWND,
        buttons: Vec<HWND>,
        host_context: Option<Box<Host>>,
        last_model: Model,
        last_model_gen: u64,
        last_layout_gen: u64,
        last_rect: Option<Rect>,
        last_bounds: Option<Rect>,
        last_host_origin: Option<(i32, i32)>,
        last_button_rects: Vec<(i32, i32, i32, i32)>,
        last_foreign: Vec<Rect>,
        last_dpi: u32,
        light: bool,
    }
    struct Host {
        controller: Controller,
        app: tauri::AppHandle,
    }
    unsafe fn foreign_windows(taskbar: HWND, bounds: Rect, padding: i32) -> Vec<Rect> {
        struct Probe {
            bounds: Rect,
            padding: i32,
            shell_pid: u32,
            rectangles: Vec<Rect>,
        }
        unsafe extern "system" fn visit(hwnd: HWND, pointer: LPARAM) -> i32 {
            let probe = &mut *(pointer as *mut Probe);
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if let Some(item) = window_rect(hwnd) {
                if let Some(item) = foreign_window_obstacle(
                    probe.bounds,
                    item,
                    IsWindowVisible(hwnd) != 0,
                    pid,
                    probe.shell_pid,
                    std::process::id(),
                    probe.padding,
                ) {
                    probe.rectangles.push(item);
                }
            }
            1
        }
        let mut shell_pid = 0;
        GetWindowThreadProcessId(taskbar, &mut shell_pid);
        let mut probe = Probe {
            bounds,
            padding,
            shell_pid,
            rectangles: vec![],
        };
        EnumChildWindows(taskbar, Some(visit), (&mut probe as *mut Probe) as LPARAM);
        probe.rectangles
    }
    impl Native {
        unsafe fn own_host(&self) -> bool {
            if self.host.is_null() || IsWindow(self.host) == 0 {
                return false;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(self.host, &mut pid);
            let mut name = [0u16; 80];
            let length = GetClassNameW(self.host, name.as_mut_ptr(), name.len() as i32);
            pid == std::process::id()
                && String::from_utf16_lossy(&name[..length.max(0) as usize])
                    == "TokenBarTaskbarWindow"
        }
        unsafe fn destroy_host(&mut self) {
            if self.own_host() {
                DestroyWindow(self.host);
            }
            self.host_context = None;
            self.host = null_mut();
            self.buttons.clear();
            self.last_model = Model::default();
            self.last_model_gen = u64::MAX;
            self.last_layout_gen = u64::MAX;
            self.last_rect = None;
            self.last_bounds = None;
            self.last_host_origin = None;
            self.last_button_rects.clear();
            self.last_foreign.clear();
            self.controller.0.paint_mask.store(0, Ordering::Release);
            *self
                .controller
                .0
                .tasks_rect
                .write()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        unsafe fn occupied(
            automation: &IUIAutomation,
            query: &UiaQuery,
            taskbar: HWND,
            bounds: Rect,
            padding: i32,
        ) -> Option<Vec<Rect>> {
            let root = automation
                .ElementFromHandle(windows::Win32::Foundation::HWND(taskbar))
                .ok()?;
            let elements = root
                .FindAllBuildCache(TreeScope_Descendants, &query.condition, &query.cache)
                .ok()?;
            let own_pid = std::process::id() as i32;
            let mut occupied = Vec::new();
            for index in 0..elements.Length().ok()?.min(512) {
                let Ok(element) = elements.GetElement(index) else {
                    continue;
                };
                if element.CachedProcessId().ok() == Some(own_pid)
                    || element
                        .CachedIsOffscreen()
                        .map(|v| v.as_bool())
                        .unwrap_or(true)
                {
                    continue;
                }
                let Ok(kind) = element.CachedControlType() else {
                    continue;
                };
                if kind != UIA_ButtonControlTypeId
                    && kind != UIA_ListItemControlTypeId
                    && kind != UIA_EditControlTypeId
                {
                    continue;
                }
                if let Ok(r) = element.CachedBoundingRectangle() {
                    let item = Rect {
                        left: r.left,
                        top: r.top,
                        right: r.right,
                        bottom: r.bottom,
                    };
                    if item.width() > 0 && item.height() > 0 && bounds.intersects(item) {
                        occupied.push(Rect {
                            left: item.left - padding,
                            right: item.right + padding,
                            top: item.top - padding,
                            bottom: item.bottom + padding,
                        });
                    }
                }
            }
            // Reserve the complete notification area even if its accessibility children are hidden.
            for class in ["TrayNotifyWnd", "Start", "ReBarWindow32"] {
                let child = FindWindowExW(taskbar, null_mut(), wide(class).as_ptr(), null());
                if let Some(r) =
                    window_rect(child).filter(|r| r.width() > 0 && bounds.intersects(*r))
                {
                    occupied.push(Rect {
                        left: r.left - padding,
                        right: r.right + padding,
                        ..r
                    });
                }
            }
            // Custom taskbar tools may expose no UIA buttons (and can retain
            // WS_POPUP after SetParent). Native enumeration still finds them.
            occupied.extend(foreign_windows(taskbar, bounds, padding));
            // An empty UIA result cannot prove that a region is free.
            if occupied.is_empty() {
                None
            } else {
                occupied.sort_unstable_by_key(|r| (r.left, r.top, r.right, r.bottom));
                occupied.dedup();
                Some(occupied)
            }
        }
        unsafe fn tick(&mut self) {
            let model_gen = self.controller.0.model_gen.load(Ordering::Acquire);
            let layout_gen = self.controller.0.layout_gen.load(Ordering::Acquire);
            if self.last_model_gen == model_gen
                && (!self.last_model.enabled || self.last_model.segments.is_empty())
                && self.host.is_null()
            {
                return;
            }
            if self.last_model_gen == model_gen
                && self.last_layout_gen == layout_gen
                && self.last_model.enabled
                && !self.last_model.segments.is_empty()
            {
                let parent = FindWindowW(wide("Shell_TrayWnd").as_ptr(), null());
                if !parent.is_null() && parent == self.parent {
                    if let Some(bounds) =
                        window_rect(parent).filter(|r| r.width() > 0 && r.height() > 0)
                    {
                        let dpi = taskbar_dpi(parent);
                        let light = light_theme();
                        let count = self.last_model.segments.len().max(1);
                        let mask = (1usize << count) - 1;
                        let painted =
                            self.controller.0.paint_mask.load(Ordering::Acquire) & mask == mask;
                        if self.last_bounds == Some(bounds)
                            && self.last_dpi == dpi
                            && self.light == light
                            && painted
                            && self.own_host()
                            && IsWindowVisible(self.host) != 0
                            && window_rect(self.host) == self.last_rect
                        {
                            let px8 = ((8 * dpi as i64 + 48) / 96) as i32;
                            let mut foreign = foreign_windows(parent, bounds, px8);
                            foreign.sort_unstable_by_key(|r| (r.left, r.top, r.right, r.bottom));
                            if foreign == self.last_foreign {
                                return;
                            }
                        }
                    }
                }
            }
            let model = self
                .controller
                .0
                .model
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if !model.enabled {
                self.destroy_host();
                self.last_model_gen = model_gen;
                self.controller.set_status(Status {
                    message: "任务栏用量已关闭".into(),
                    ..Default::default()
                });
                return;
            }
            if model.segments.is_empty() {
                self.destroy_host();
                self.last_model_gen = model_gen;
                self.controller.set_status(Status {
                    message: if model.companion_taskbar {
                        "当前无活跃桌面任务，且未启用平台显示。".into()
                    } else {
                        "未启用任何平台，可在设置中开启。".into()
                    },
                    ..Default::default()
                });
                return;
            }
            let parent = FindWindowW(wide("Shell_TrayWnd").as_ptr(), null());
            let Some(bounds) = window_rect(parent).filter(|r| r.width() > 0 && r.height() > 0)
            else {
                self.destroy_host();
                self.controller.set_status(Status {
                    message: "等待 Windows 任务栏".into(),
                    ..Default::default()
                });
                return;
            };
            let dpi = taskbar_dpi(parent);
            let px = |value: i32| ((value as i64 * dpi as i64 + 48) / 96) as i32;
            let vertical = bounds.height() > bounds.width();
            let layout = self
                .controller
                .0
                .layout
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let Some(layout) = layout.filter(|l| l.parent == parent as usize && l.bounds == bounds)
            else {
                self.destroy_host();
                self.controller.notify_layout_worker();
                self.controller.set_status(Status {
                    message: "暂时无法读取任务栏布局，稍后自动重试。".into(),
                    taskbar_rect: Some(bounds),
                    ..Default::default()
                });
                return;
            };
            let mut occupied = layout.occupied;
            // Recheck custom windows immediately before placement instead of
            // waiting for the accessibility snapshot to catch up.
            let mut foreign = foreign_windows(parent, bounds, px(8));
            foreign.sort_unstable_by_key(|r| (r.left, r.top, r.right, r.bottom));
            occupied.extend(foreign.iter().copied());
            let count = model.segments.len().max(1) as i32;
            let gap = super::segment_gap(dpi);
            let widths: Vec<i32> = model
                .segments
                .iter()
                .map(|s| crate::taskbar_render::label_width(s, dpi))
                .collect();
            let total_width = widths.iter().sum::<i32>() + gap * (count - 1);
            let intervals: Vec<_> = occupied
                .iter()
                .map(|r| {
                    if vertical {
                        (r.top, r.bottom)
                    } else {
                        (r.left, r.right)
                    }
                })
                .collect();
            let (start, end, desired, minimum) = if vertical {
                (
                    bounds.top + px(4),
                    bounds.bottom - px(4),
                    px(36) * count,
                    px(36) * count,
                )
            } else {
                (
                    bounds.left + px(8),
                    bounds.right - px(8),
                    total_width,
                    total_width,
                )
            };
            let Some((position, extent)) = free_slot(
                start,
                end,
                &intervals,
                desired,
                minimum,
                model.position,
                px(4),
                px(48),
            )
            else {
                self.destroy_host();
                self.controller.set_status(Status {
                    message: "任务栏空位不足，可减少显示平台；托盘图标仍可打开面板。".into(),
                    taskbar_rect: Some(bounds),
                    ..Default::default()
                });
                return;
            };
            let area = if vertical {
                Rect {
                    left: bounds.left + px(2),
                    right: bounds.right - px(2),
                    top: position,
                    bottom: position + extent,
                }
            } else {
                let max_h = (bounds.height() - px(6)).max(px(30)).min(bounds.height());
                let height = px(38).min(max_h);
                let top = bounds.top + (bounds.height() - height) / 2;
                Rect {
                    left: position,
                    right: position + extent,
                    top,
                    bottom: top + height,
                }
            };
            if !self.own_host() || parent != self.parent {
                self.destroy_host();
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let mut context = Box::new(Host {
                    controller: self.controller.clone(),
                    app: self.app.clone(),
                });
                let pointer: *mut Host = &mut *context;
                self.host_context = Some(context);
                self.host = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                    wide("TokenBarTaskbarWindow").as_ptr(),
                    wide("TokenBar 任务栏用量").as_ptr(),
                    WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                    0,
                    0,
                    1,
                    1,
                    null_mut(),
                    null_mut(),
                    GetModuleHandleW(null()),
                    pointer.cast(),
                );
                if self.host.is_null() {
                    self.host_context = None;
                    self.controller.set_status(Status {
                        message: "Windows 未能创建任务栏用量区域。".into(),
                        ..Default::default()
                    });
                    return;
                }
                // Explorer's DirectComposition bridge clips regular WS_CHILD
                // GDI surfaces. Keep a layered popup surface while parenting
                // it into the taskbar, as required by the Windows 11 host.
                SetParent(self.host, parent);
                if GetAncestor(self.host, GA_PARENT) != parent {
                    self.destroy_host();
                    self.controller.set_status(Status {
                        message: "无法连接任务栏绘制表面，请使用托盘图标。".into(),
                        ..Default::default()
                    });
                    return;
                }
                self.parent = parent;
            }
            let rebuild = self.buttons.len() != model.segments.len()
                || self
                    .last_model
                    .segments
                    .iter()
                    .map(|s| &s.kind)
                    .ne(model.segments.iter().map(|s| &s.kind));
            if rebuild {
                self.controller.0.paint_mask.store(0, Ordering::Release);
                for button in self.buttons.drain(..) {
                    DestroyWindow(button);
                }
                for (index, _) in model.segments.iter().enumerate() {
                    let button = CreateWindowExW(
                        0,
                        wide("BUTTON").as_ptr(),
                        wide("TokenBar").as_ptr(),
                        WS_CHILD | WS_VISIBLE | BS_OWNERDRAW as u32,
                        0,
                        0,
                        1,
                        1,
                        self.host,
                        (index + 100) as HMENU,
                        GetModuleHandleW(null()),
                        null(),
                    );
                    if button.is_null() {
                        self.destroy_host();
                        self.controller.set_status(Status {
                            message: "无法创建任务栏按钮。".into(),
                            ..Default::default()
                        });
                        return;
                    }
                    self.buttons.push(button);
                }
            }
            let mut origin = POINT {
                x: area.left,
                y: area.top,
            };
            ScreenToClient(parent, &mut origin);
            let host_origin = (origin.x, origin.y);
            let host_moved = self.last_rect != Some(area)
                || self.last_host_origin != Some(host_origin)
                || IsWindowVisible(self.host) == 0;
            if host_moved {
                SetWindowPos(
                    self.host,
                    if self.last_rect.is_none() {
                        HWND_TOP
                    } else {
                        null_mut()
                    },
                    origin.x,
                    origin.y,
                    area.width(),
                    area.height(),
                    SWP_NOACTIVATE
                        | SWP_SHOWWINDOW
                        | if self.last_rect.is_some() {
                            SWP_NOZORDER
                        } else {
                            0
                        },
                );
            }
            let light = light_theme();
            let model_changed = model != self.last_model;
            let mut found_tasks_rect = None;
            let mut next_button_rects = Vec::with_capacity(self.buttons.len());
            for (index, (button, segment)) in self.buttons.iter().zip(&model.segments).enumerate() {
                let rect_tuple = if vertical {
                    (
                        0,
                        index as i32 * area.height() / count,
                        area.width(),
                        area.height() / count,
                    )
                } else {
                    (
                        widths[..index].iter().sum::<i32>() + gap * index as i32,
                        0,
                        widths[index] + if index + 1 < widths.len() { gap } else { 0 },
                        area.height(),
                    )
                };
                next_button_rects.push(rect_tuple);
                if rebuild || self.last_button_rects.get(index) != Some(&rect_tuple) {
                    let (x, y, w, h) = rect_tuple;
                    SetWindowPos(
                        *button,
                        null_mut(),
                        x,
                        y,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_NOZORDER,
                    );
                }
                if matches!(segment.kind, SegmentKind::Tasks) {
                    found_tasks_rect = window_rect(*button).map(|mut r| {
                        if !vertical {
                            r.right = (r.left + widths[index]).min(r.right);
                        }
                        r
                    });
                }
                if rebuild || model_changed {
                    SetWindowTextW(*button, wide(&segment.accessible).as_ptr());
                }
                if rebuild || model_changed || self.last_rect != Some(area) || self.light != light {
                    InvalidateRect(*button, null(), 0);
                }
            }
            *self
                .controller
                .0
                .tasks_rect
                .write()
                .unwrap_or_else(|e| e.into_inner()) = found_tasks_rect;
            if rebuild
                || model_changed
                || self.last_rect != Some(area)
                || self.last_dpi != dpi
                || self.light != light
                || self.controller.0.paint_mask.load(Ordering::Acquire) != (1 << count) - 1
            {
                let painted = crate::taskbar_render::render(
                    self.host,
                    &model.segments,
                    &widths,
                    area,
                    vertical,
                    dpi,
                    light,
                );
                self.controller.0.paint_mask.store(
                    if painted { (1 << count) - 1 } else { 0 },
                    Ordering::Release,
                );
            }
            self.light = light;
            self.last_dpi = dpi;
            self.last_model = model;
            self.last_model_gen = model_gen;
            self.last_layout_gen = layout_gen;
            self.last_rect = Some(area);
            self.last_bounds = Some(bounds);
            self.last_host_origin = Some(host_origin);
            self.last_button_rects = next_button_rects;
            self.last_foreign = foreign;
            let painted = self.controller.0.paint_mask.load(Ordering::Acquire) & ((1 << count) - 1)
                == (1 << count) - 1;
            self.controller.set_status(Status {
                attached: painted && IsWindowVisible(self.host) != 0,
                message: if painted {
                    "任务栏用量已显示"
                } else {
                    "任务栏区域正在绘制"
                }
                .into(),
                rect: window_rect(self.host),
                taskbar_rect: Some(bounds),
                segment_count: count as usize,
                painted,
            });
        }
    }
    unsafe extern "system" fn manager_proc(
        hwnd: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> LRESULT {
        if message == WM_NCCREATE {
            let create = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Native;
        if !pointer.is_null() {
            match message {
                UPDATE | WM_TIMER => {
                    (*pointer).tick();
                    return 0;
                }
                WM_CLOSE => {
                    (*pointer).destroy_host();
                    DestroyWindow(hwnd);
                    return 0;
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    return 0;
                }
                WM_NCDESTROY => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, message, w, l)
    }
    unsafe extern "system" fn host_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if message == WM_NCCREATE {
            let create = &*(l as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Host;
        if !pointer.is_null() {
            let host = &*pointer;
            match message {
                WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
                WM_ERASEBKGND => return 1,
                // Button children provide input and accessibility. The parent
                // draws all text into one premultiplied-alpha bitmap.
                WM_DRAWITEM => return 1,
                WM_COMMAND if (w >> 16) == BN_CLICKED as usize => {
                    let index = (w & 0xffff).saturating_sub(100);
                    let model = host
                        .controller
                        .0
                        .model
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(segment) = model.segments.get(index) {
                        if let Some(area) = window_rect(l as HWND) {
                            let kind = segment.kind.clone();
                            let app = host.app.clone();
                            let _ = host.app.run_on_main_thread(move || match kind {
                                SegmentKind::Tasks => crate::toggle_taskbar_companion(&app, area),
                                SegmentKind::Platform(platform) => {
                                    crate::handle_taskbar_platform_click(&app, &platform, area)
                                }
                            });
                        }
                    }
                    return 0;
                }
                WM_CONTEXTMENU => {
                    let target = w as HWND;
                    let ctrl_id = if target.is_null() {
                        0
                    } else {
                        GetDlgCtrlID(target)
                    };
                    if ctrl_id >= 100 {
                        let index = (ctrl_id - 100) as usize;
                        let model = host
                            .controller
                            .0
                            .model
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        if let Some(segment) = model.segments.get(index) {
                            if let Some(area) = window_rect(target) {
                                let kind = segment.kind.clone();
                                let app = host.app.clone();
                                let _ = host.app.run_on_main_thread(move || match kind {
                                    SegmentKind::Tasks => crate::toggle_taskbar_companion(&app, area),
                                    SegmentKind::Platform(platform) => {
                                        crate::toggle_panel(&app, &platform, area)
                                    }
                                });
                                return 0;
                            }
                        }
                    }
                }
                WM_NCDESTROY => {
                    crate::diagnostics::record("taskbar-host-destroyed", serde_json::json!({}));
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, message, w, l)
    }
    unsafe fn light_theme() -> bool {
        let mut light = 1u32;
        let mut bytes = size_of::<u32>() as u32;
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize").as_ptr(),
            wide("SystemUsesLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut light as *mut u32).cast(),
            &mut bytes,
        );
        light != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{quota::Quotas, settings::Settings};
    use tokenbar_helper::desktop_tasks::{
        DesktopRecentTask, DesktopRunningTask, DesktopTaskSnapshot, DesktopUnreadTask,
    };

    fn sample_dashboard() -> Dashboard {
        let mut settings = Settings::default();
        settings.show_codex = false;
        settings.show_claude = false;
        settings.show_grok = false;
        settings.show_antigravity = true;
        settings.show_companion = true;
        settings.companion_mode = "taskbar".into();
        Dashboard {
            settings,
            snapshot: None,
            quotas: Quotas::default(),
            refreshing: false,
            error: None,
            memory_status: String::new(),
            remote_snapshots: Vec::new(),
            sync_status: String::new(),
            desktop_tasks: DesktopTaskSnapshot::default(),
        }
    }

    #[test]
    fn model_hides_tasks_capsule_when_idle_and_shows_when_active() {
        let mut dashboard = sample_dashboard();
        dashboard.desktop_tasks.recent.push(DesktopRecentTask {
            id: "conv-recent".into(),
            platform: "antigravity".into(),
            title: "Recent session".into(),
            workspace_path: None,
            workspace_label: None,
            read_at_ms: 1_000,
        });

        let idle = model(&dashboard);
        assert_eq!(
            idle.segments
                .iter()
                .map(|s| s.kind.clone())
                .collect::<Vec<_>>(),
            vec![SegmentKind::Platform("antigravity".into())]
        );

        dashboard.desktop_tasks.running.push(DesktopRunningTask {
            id: "conv-run".into(),
            platform: "antigravity".into(),
            title: "Running session".into(),
            workspace_path: None,
            workspace_label: None,
            started_at_ms: 2_000,
            current_step: None,
            is_background: false,
            blocks_completion: true,
        });
        let running = model(&dashboard);
        assert_eq!(running.segments.len(), 2);
        assert_eq!(running.segments[0].kind, SegmentKind::Tasks);
        assert_eq!(running.segments[0].line1, "任务 1 运行");
        assert_eq!(running.segments[0].line2, "点击直达会话");

        dashboard.desktop_tasks.running.clear();
        dashboard.desktop_tasks.unread.push(DesktopUnreadTask {
            id: "conv-done".into(),
            platform: "antigravity".into(),
            title: "Finished session".into(),
            workspace_path: None,
            workspace_label: None,
            completed_at_ms: 3_000,
            turn_duration_ms: None,
            last_user_prompt: None,
            last_reply_preview: Some("是否继续？".into()),
            parent_id: None,
        });
        let unread = model(&dashboard);
        assert_eq!(unread.segments.len(), 2);
        assert_eq!(unread.segments[0].kind, SegmentKind::Tasks);
        assert_eq!(unread.segments[0].line1, "待回答 1");

        dashboard.desktop_tasks.unread.clear();
        dashboard.desktop_tasks.assistant = Some(
            tokenbar_helper::desktop_tasks::DesktopPinnedAssistant {
                id: "agy-assistant".into(),
                platform: "antigravity".into(),
                title: "AGY助手".into(),
                workspace_path: None,
                workspace_label: None,
                is_running: true,
                is_background: false,
                started_at_ms: Some(4_000),
                current_step: Some("调度中".into()),
            },
        );
        let with_assistant = model(&dashboard);
        assert_eq!(
            with_assistant
                .segments
                .iter()
                .map(|s| s.kind.clone())
                .collect::<Vec<_>>(),
            vec![SegmentKind::Platform("antigravity".into())]
        );
        assert_eq!(with_assistant.segments[0].dot_rgb, (52, 211, 153));
        assert!(with_assistant.segments[0].accessible.contains("左键打开AGY助手"));

        dashboard.desktop_tasks.assistant = None;
        dashboard.settings.show_antigravity = false;
        let all_empty = model(&dashboard);
        assert!(all_empty.segments.is_empty());
        assert!(all_empty.companion_taskbar);
    }
}
