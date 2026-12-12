import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";

type ThemeMode = "system" | "light" | "dark";
type CompanionMode = "taskbar" | "floating";

interface WindowPrefsPayload {
  theme?: string | null;
  companionMode?: string | null;
}

interface DashboardSettingsPayload {
  settings?: WindowPrefsPayload;
}

interface CompanionFlyoutStatePayload {
  open: boolean;
  mode?: string | null;
}

interface UnreadTask {
  id: string;
  platform: string;
  title: string;
  workspacePath?: string | null;
  workspaceLabel?: string | null;
  completedAtMs: number;
  turnDurationMs?: number | null;
  lastUserPrompt?: string | null;
  lastReplyPreview?: string | null;
  awaitingInput?: boolean | null;
  needsAttention?: boolean | null;
  status?: string | null;
}

interface PinnedAssistant {
  id: string;
  platform: string;
  title: string;
  workspacePath?: string | null;
  workspaceLabel?: string | null;
  isRunning: boolean;
  isBackground: boolean;
  startedAtMs?: number | null;
  currentStep?: string | null;
}

interface AssistantTask {
  id: string;
  platform: string;
  originSessionId?: string | null;
  originSessionTitle?: string | null;
  name: string;
  detail?: string | null;
  workspacePath?: string | null;
  workspaceLabel?: string | null;
  logPath?: string | null;
  startedAtMs: number;
}

interface RunningTask {
  id: string;
  platform: string;
  title: string;
  workspacePath?: string | null;
  workspaceLabel?: string | null;
  startedAtMs: number;
  currentStep?: string | null;
  isBackground: boolean;
  stepsCompleted?: number | null;
  stepsTotal?: number | null;
}

interface RecentTask {
  id: string;
  platform: string;
  title: string;
  workspacePath?: string | null;
  workspaceLabel?: string | null;
  readAtMs: number;
}

interface Snapshot {
  assistant?: PinnedAssistant | null;
  assistantTasks?: AssistantTask[];
  running: RunningTask[];
  background: RunningTask[];
  unread: UnreadTask[];
  recent: RecentTask[];
}

function applyTheme(raw?: string | null) {
  const next: ThemeMode = raw === "dark" || raw === "light" ? raw : "system";
  if (document.documentElement.dataset.theme !== next) {
    document.documentElement.dataset.theme = next;
  }
}

function normalizeMode(raw?: string | null): CompanionMode {
  return raw === "floating" ? "floating" : "taskbar";
}

applyTheme("system");
document.documentElement.dataset.mode = "taskbar";

const ICON_PANEL = `<svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><circle cx="8" cy="8" r="5.75"/><path d="M8 5.25V8l2 1.5"/></svg>`;
const ICON_CLOSE = `<svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><path d="M4.5 4.5l7 7M11.5 4.5l-7 7"/></svg>`;
const ICON_CHEVRON = `<svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M6.25 3.75L10.5 8l-4.25 4.25"/></svg>`;

function platformIcon(platform: string): string {
  switch (platform) {
    case "codex":
      return `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"><rect x="2.25" y="2.75" width="11.5" height="10.5" rx="2.5"/><path d="M5.25 6.25L7.25 8l-2 1.75M8.75 9.75h2"/></svg>`;
    case "claude":
      return `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><path d="M8 2.25v11.5M2.25 8h11.5M3.95 3.95l8.1 8.1M12.05 3.95l-8.1 8.1"/></svg>`;
    case "grok":
      return `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"><circle cx="8" cy="8" r="5.25"/><path d="M4.5 11.5l7-7"/></svg>`;
    case "antigravity":
      return `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.55" stroke-linecap="round" stroke-linejoin="round"><path d="M8 2.25L13.25 12.5 8 10.25 2.75 12.5 8 2.25z"/></svg>`;
    default:
      return `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><rect x="2.75" y="2.75" width="10.5" height="10.5" rx="2.5"/><circle cx="8" cy="8" r="1.75"/></svg>`;
  }
}

const root = document.querySelector<HTMLDivElement>("#companion-root")!;
const appWindow = getCurrentWindow();

root.innerHTML = `
  <div class="stage">
    <div class="toast" hidden></div>
    <div class="panel" hidden>
      <div class="panel-head">
        <div class="panel-brand">
          <span class="panel-glyph" aria-hidden="true">${ICON_PANEL}</span>
          <div class="panel-title"></div>
        </div>
        <div class="panel-actions">
          <button class="link-btn" type="button" data-action="read-all" hidden>全部已读</button>
          <button class="icon-btn" type="button" data-action="hide" title="隐藏悬浮窗（托盘菜单可重新打开）" aria-label="隐藏悬浮窗">${ICON_CLOSE}</button>
        </div>
      </div>
      <div class="panel-body"></div>
    </div>
    <div class="dock">
      <button class="bubble" type="button" data-action="bubble" hidden></button>
      <div class="orb idle" data-action="orb">
        <div class="orb-face"><span class="orb-count">0</span></div>
        <span class="orb-alert" hidden></span>
      </div>
    </div>
  </div>`;

const stageEl = root.querySelector<HTMLElement>(".stage")!;
const toastEl = root.querySelector<HTMLElement>(".toast")!;
const panelEl = root.querySelector<HTMLElement>(".panel")!;
const panelTitleEl = root.querySelector<HTMLElement>(".panel-title")!;
const readAllBtn = root.querySelector<HTMLButtonElement>('[data-action="read-all"]')!;
const hideBtn = root.querySelector<HTMLButtonElement>('[data-action="hide"]')!;
const panelBodyEl = root.querySelector<HTMLElement>(".panel-body")!;
const dockEl = root.querySelector<HTMLElement>(".dock")!;
const bubbleBtn = root.querySelector<HTMLButtonElement>('[data-action="bubble"]')!;
const orbEl = root.querySelector<HTMLElement>(".orb")!;
const orbCountEl = root.querySelector<HTMLElement>(".orb-count")!;
const orbAlertEl = root.querySelector<HTMLElement>(".orb-alert")!;

let mode: CompanionMode = "taskbar";
let snapshot: Snapshot = { running: [], background: [], unread: [], recent: [] };
let expanded = false;
let fullscreen = false;
let lastBodyKey = "";
let seenUnread: Set<string> | null = null;
let toastTasks: UnreadTask[] = [];
let toastFadeTimer: number | null = null;
let toastHideTimer: number | null = null;
let lastPassthrough: boolean | null = null;
let lastSize = "";
let pendingTaskbarToast = false;
let taskbarWindowOpen: boolean | null = null;
let elapsedTimer: number | null = null;

function shouldBePaused(): boolean {
  if (document.hidden) return true;
  if (mode === "taskbar") return !expanded && toastTasks.length === 0;
  return fullscreen && toastTasks.length === 0;
}

function setCompanionPaused(paused: boolean) {
  const next = paused ? "true" : "false";
  if (document.documentElement.dataset.paused !== next) {
    document.documentElement.dataset.paused = next;
  }
}

function stopElapsedTimer() {
  if (elapsedTimer !== null) {
    window.clearInterval(elapsedTimer);
    elapsedTimer = null;
  }
}

function updateLiveElapsed() {
  if (!expanded || document.hidden) {
    stopElapsedTimer();
    return;
  }
  const nodes = root.querySelectorAll<HTMLElement>("[data-since]");
  if (nodes.length === 0) {
    stopElapsedTimer();
    return;
  }
  nodes.forEach((el) => {
    const next = elapsed(Number(el.dataset.since));
    if (el.textContent !== next) el.textContent = next;
  });
}

function syncElapsedTimer() {
  const shouldRun = expanded && !document.hidden && root.querySelector("[data-since]") !== null;
  if (!shouldRun) {
    stopElapsedTimer();
    return;
  }
  if (elapsedTimer === null) {
    elapsedTimer = window.setInterval(updateLiveElapsed, 1000);
  }
}

function applyMode(raw?: string | null): boolean {
  const next = normalizeMode(raw);
  const changed = mode !== next;
  mode = next;
  if (document.documentElement.dataset.mode !== mode) {
    document.documentElement.dataset.mode = mode;
  }
  if (changed) {
    lastSize = "";
    lastPassthrough = null;
    if (mode === "taskbar") {
      expanded = false;
      taskbarWindowOpen = null;
    }
  }
  return changed;
}

function closeTaskbarFlyout() {
  taskbarWindowOpen = false;
  lastSize = "";
  lastPassthrough = null;
  void invoke("companion_close_flyout").catch(() => undefined);
}

function collapseExpandedPanel() {
  if (!expanded && mode !== "taskbar") return;
  expanded = false;
  render();
  if (mode === "taskbar") {
    closeTaskbarFlyout();
  }
}

function setPassthrough(passthrough: boolean, raise = false) {
  if (lastPassthrough === passthrough && !raise) return;
  lastPassthrough = passthrough;
  void invoke("companion_set_passthrough", { passthrough, raise }).catch(() => undefined);
}

function clearToastTimers() {
  if (toastFadeTimer !== null) {
    window.clearTimeout(toastFadeTimer);
    toastFadeTimer = null;
  }
  if (toastHideTimer !== null) {
    window.clearTimeout(toastHideTimer);
    toastHideTimer = null;
  }
}

function showCompletionToast(newlyDone: UnreadTask[]) {
  clearToastTimers();
  const merged = [...newlyDone];
  for (const prev of toastTasks) {
    if (!merged.some((t) => t.platform === prev.platform && t.id === prev.id)) {
      merged.push(prev);
    }
  }
  toastTasks = merged.slice(0, 3);
  toastEl.classList.remove("leaving");
  if (mode === "taskbar") {
    pendingTaskbarToast = true;
    lastSize = "";
    render();
  } else {
    setPassthrough(false, true);
  }
  toastFadeTimer = window.setTimeout(() => {
    toastEl.classList.add("leaving");
  }, 4200);
  toastHideTimer = window.setTimeout(() => {
    toastTasks = [];
    toastEl.classList.remove("leaving");
    render();
    if (mode === "taskbar" && !expanded) {
      closeTaskbarFlyout();
    }
  }, 4500);
}

function esc(value: string): string {
  return value.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c] ?? c);
}

function ago(ms: number): string {
  const seconds = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (seconds < 60) return "刚刚";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} 分钟前`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} 小时前`;
  return `${Math.floor(hours / 24)} 天前`;
}

function elapsed(ms: number): string {
  const total = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  const m = Math.floor(total / 60);
  const s = total % 60;
  if (m < 60) return `${m}:${String(s).padStart(2, "0")}`;
  return `${Math.floor(m / 60)}h${String(m % 60).padStart(2, "0")}m`;
}

function duration(ms?: number | null): string | null {
  if (!ms || ms < 1000) return null;
  const minutes = Math.round(ms / 60000);
  if (minutes < 1) return `${Math.round(ms / 1000)} 秒`;
  if (minutes < 60) return `${minutes} 分钟`;
  return `${Math.floor(minutes / 60)} 小时 ${minutes % 60} 分`;
}

function taskAttrs(kind: string, t: { platform: string; id: string; title: string; workspacePath?: string | null }): string {
  return `data-key="${esc(`${kind}:${t.platform}:${t.id}`)}" data-kind="${esc(kind)}" data-platform="${esc(t.platform)}" data-id="${esc(t.id)}" data-title="${esc(t.title)}" data-workspace="${esc(t.workspacePath ?? "")}"`;
}

function isAwaitingAnswer(t: UnreadTask): boolean {
  if (t.awaitingInput || t.needsAttention || t.status === "waiting") return true;
  const preview = t.lastReplyPreview?.trim();
  return Boolean(preview && /[?？]\s*$/.test(preview));
}

function unreadBodyText(t: UnreadTask): string | null {
  const prompt = t.lastUserPrompt && t.lastUserPrompt !== t.title ? t.lastUserPrompt : null;
  return t.lastReplyPreview ?? prompt ?? null;
}

function unreadMetaText(t: UnreadTask): string {
  return [t.workspaceLabel, duration(t.turnDurationMs) && `用时 ${duration(t.turnDurationMs)}`, ago(t.completedAtMs)]
    .filter(Boolean)
    .join(" · ");
}

function runningStepText(t: RunningTask): string {
  return t.currentStep || t.workspaceLabel || (t.isBackground ? "后台执行中" : "正在执行");
}

function stepProgressPercent(t: RunningTask): number {
  if (t.stepsTotal && t.stepsTotal > 0 && t.stepsCompleted != null) {
    const ratio = Math.min(1, Math.max(0.08, t.stepsCompleted / t.stepsTotal));
    return Math.round(ratio * 100);
  }
  const match = t.currentStep?.match(/(\d+)\s*\/\s*(\d+)/);
  if (match) {
    const done = Number(match[1]);
    const total = Number(match[2]);
    if (total > 0 && done >= 0 && done <= total) {
      const ratio = Math.min(1, Math.max(0.08, done / total));
      return Math.round(ratio * 100);
    }
  }
  return t.isBackground ? 28 : 42;
}

function recentMetaText(t: RecentTask): string {
  return [t.workspaceLabel, `${ago(t.readAtMs)}看过`].filter(Boolean).join(" · ");
}

function assistantStepText(a: PinnedAssistant, managedCount: number): string {
  if (a.isRunning) {
    const base = a.isBackground ? `后台 · ${a.currentStep ?? "运行中"}` : (a.currentStep ?? "执行中");
    return managedCount > 0 ? `${base} · ${managedCount} 个托管` : base;
  }
  return [a.workspaceLabel, managedCount > 0 ? `正托管 ${managedCount} 个任务` : "置顶助手"]
    .filter(Boolean)
    .join(" · ");
}

function assistantItem(a: PinnedAssistant, managedCount: number): string {
  const step = assistantStepText(a, managedCount);
  const pillClass = a.isRunning
    ? (a.isBackground ? "status-pill is-bg" : "status-pill is-running")
    : "status-pill is-pinned";
  const pillLabel = a.isRunning ? (a.isBackground ? "后台" : "运行中") : "置顶";
  const sinceHtml =
    a.isRunning && a.startedAtMs
      ? `<span class="live-time" data-since="${a.startedAtMs}">${elapsed(a.startedAtMs)}</span>`
      : "";
  return `
    <div class="item pinned" ${taskAttrs("assistant", a)} title="打开置顶 AGY 助手">
      <div class="badge ${esc(a.platform)}${a.isRunning ? " live" : ""}">${platformIcon(a.platform)}</div>
      <div class="item-text">
        <div class="item-head">
          <div class="item-title" data-role="title">${esc(a.title)}</div>
          <span class="${pillClass}" data-role="pill">${pillLabel}</span>
        </div>
        <div class="item-focus-row">
          <div class="item-focus" data-role="step">${esc(step)}</div>
          ${sinceHtml}
        </div>
      </div>
      <div class="item-go" aria-hidden="true">${ICON_CHEVRON}</div>
    </div>`;
}

function managedStepText(t: AssistantTask): string {
  return t.detail ?? t.workspaceLabel ?? "助手后台托管";
}

function managedTaskTarget(t: AssistantTask, assistant: PinnedAssistant | null): {
  platform: string;
  id: string;
  title: string;
  workspacePath?: string | null;
} {
  if (t.originSessionId) {
    return {
      platform: t.platform,
      id: t.originSessionId,
      title: t.originSessionTitle ?? t.name,
      workspacePath: t.workspacePath,
    };
  }
  return {
    platform: assistant?.platform ?? t.platform,
    id: assistant?.id ?? "",
    title: assistant?.title ?? t.name,
    workspacePath: t.workspacePath ?? assistant?.workspacePath,
  };
}

function managedTaskItem(t: AssistantTask, assistant: PinnedAssistant | null): string {
  const step = managedStepText(t);
  const target = managedTaskTarget(t, assistant);
  const hint = t.originSessionId ? "打开来源会话" : "打开置顶 AGY 助手";
  return `
    <div class="item managed" data-key="${esc(`managed:${t.id}`)}" data-kind="managed" data-platform="${esc(target.platform)}" data-id="${esc(target.id)}" data-title="${esc(target.title)}" data-workspace="${esc(target.workspacePath ?? "")}" title="${hint}">
      <div class="badge ${esc(t.platform)} live">${platformIcon(t.platform)}</div>
      <div class="item-text">
        <div class="item-head">
          <div class="item-title" data-role="title">${esc(t.name)}</div>
          <span class="status-pill is-bg">托管</span>
        </div>
        <div class="item-focus-row">
          <div class="item-focus" data-role="step">${esc(step)}</div>
          <span class="live-time" data-since="${t.startedAtMs}">${elapsed(t.startedAtMs)}</span>
        </div>
      </div>
      <div class="item-go" aria-hidden="true">${ICON_CHEVRON}</div>
    </div>`;
}

function unreadItem(t: UnreadTask): string {
  const body = unreadBodyText(t);
  const meta = unreadMetaText(t);
  const waiting = isAwaitingAnswer(t);
  const pillClass = waiting ? "status-pill is-waiting" : "status-pill is-done";
  const pillLabel = waiting ? "待回答" : "已完成";
  const dotClass = waiting ? "dot is-waiting" : "dot";
  return `
    <div class="item" ${taskAttrs("unread", t)} title="打开并标记已读">
      <div class="badge ${esc(t.platform)}">${platformIcon(t.platform)}<span class="${dotClass}"></span></div>
      <div class="item-text">
        <div class="item-head">
          <div class="item-title" data-role="title">${esc(t.title)}</div>
          <span class="${pillClass}" data-role="pill">${pillLabel}</span>
        </div>
        ${body ? `<div class="item-body" data-role="body">${esc(body)}</div>` : ""}
        <div class="item-sub" data-role="meta">${esc(meta)}</div>
      </div>
      <div class="item-go" aria-hidden="true">${ICON_CHEVRON}</div>
    </div>`;
}

function runningItem(t: RunningTask): string {
  const step = runningStepText(t);
  const pct = stepProgressPercent(t);
  const pillClass = t.isBackground ? "status-pill is-bg" : "status-pill is-running";
  const pillLabel = t.isBackground ? "后台" : "运行中";
  const fillClass = t.isBackground ? "step-progress-fill is-bg" : "step-progress-fill";
  return `
    <div class="item" ${taskAttrs("running", t)} title="打开会话">
      <div class="badge ${esc(t.platform)} live">${platformIcon(t.platform)}</div>
      <div class="item-text">
        <div class="item-head">
          <div class="item-title" data-role="title">${esc(t.title)}</div>
          <span class="${pillClass}">${pillLabel}</span>
        </div>
        <div class="item-focus-row">
          <div class="item-focus" data-role="step">${esc(step)}</div>
          <span class="live-time" data-since="${t.startedAtMs}">${elapsed(t.startedAtMs)}</span>
        </div>
        <div class="step-progress">
          <div class="${fillClass}" data-role="progress" style="width:${pct}%"></div>
        </div>
      </div>
      <div class="item-go" aria-hidden="true">${ICON_CHEVRON}</div>
    </div>`;
}

function recentItem(t: RecentTask): string {
  const meta = recentMetaText(t);
  return `
    <div class="item recent" ${taskAttrs("recent", t)} title="打开会话">
      <div class="badge ${esc(t.platform)}">${platformIcon(t.platform)}</div>
      <div class="item-text">
        <div class="item-head">
          <div class="item-title" data-role="title">${esc(t.title)}</div>
        </div>
        <div class="item-sub" data-role="meta">${esc(meta)}</div>
      </div>
      <div class="item-go" aria-hidden="true">${ICON_CHEVRON}</div>
    </div>`;
}

function toastItem(t: UnreadTask): string {
  const body = unreadBodyText(t);
  const waiting = isAwaitingAnswer(t);
  const pillClass = waiting ? "status-pill is-waiting" : "status-pill is-done";
  const pillLabel = waiting ? "待回答" : "已完成";
  const dotClass = waiting ? "dot is-waiting" : "dot";
  return `
    <div class="item toast-item" ${taskAttrs("unread", t)} title="打开并标记已读">
      <div class="badge ${esc(t.platform)}">${platformIcon(t.platform)}<span class="${dotClass}"></span></div>
      <div class="item-text">
        <div class="toast-headline">
          <span class="toast-name">${esc(t.title)}</span>
          <span class="${pillClass}">${pillLabel}</span>
        </div>
        ${body ? `<div class="item-body">${esc(body)}</div>` : ""}
      </div>
      <div class="item-go" aria-hidden="true">${ICON_CHEVRON}</div>
    </div>`;
}

function updateItemInPlace(el: HTMLElement, title: string, workspacePath?: string | null) {
  el.dataset.title = title;
  el.dataset.workspace = workspacePath ?? "";
  const titleEl = el.querySelector<HTMLElement>('[data-role="title"]');
  if (titleEl && titleEl.textContent !== title) titleEl.textContent = title;
}

function applySnapshot(next: Snapshot) {
  const nextKeys = new Set(next.unread.map((t) => `${t.platform}:${t.id}:${t.completedAtMs}`));
  const newlyDone =
    seenUnread !== null
      ? next.unread.filter((t) => !seenUnread!.has(`${t.platform}:${t.id}:${t.completedAtMs}`))
      : [];
  seenUnread = nextKeys;
  snapshot = next;

  if (newlyDone.length > 0) {
    if (mode === "taskbar" && !expanded) {
      showCompletionToast(newlyDone);
      return;
    }
    if (mode === "floating" && fullscreen) {
      showCompletionToast(newlyDone);
    }
  }
  render();
}

function renderPanelTitle(runningCount: number, unreadCount: number, managedCount: number): string {
  if (runningCount === 0 && unreadCount === 0 && managedCount === 0) {
    return `<span class="head-name">桌面任务</span><span class="head-stat">最近记录</span>`;
  }
  const parts: string[] = [];
  if (runningCount > 0) parts.push(`<em class="stat-run">${runningCount} 运行中</em>`);
  if (unreadCount > 0) parts.push(`<em class="stat-done">${unreadCount} 待查看</em>`);
  if (managedCount > 0) parts.push(`<em class="stat-run">${managedCount} 托管</em>`);
  return `<span class="head-name">桌面任务</span><span class="head-stat">${parts.join('<i class="stat-sep">·</i>')}</span>`;
}

function renderPanelBody(
  assistant: PinnedAssistant | null,
  live: RunningTask[],
  assistantTasks: AssistantTask[],
  runningCount: number,
  unreadCount: number,
  recent: RecentTask[],
  hasAny: boolean,
) {
  const managedCount = assistantTasks.length;
  panelTitleEl.innerHTML = renderPanelTitle(runningCount, unreadCount, managedCount);
  readAllBtn.hidden = unreadCount === 0;

  const bodyKey = [
    assistant ? `a:${assistant.platform}:${assistant.id}:${assistant.isRunning ? 1 : 0}:${assistant.isBackground ? 1 : 0}:${assistant.startedAtMs ? 1 : 0}:${managedCount}` : "",
    ...snapshot.unread.map((t) => `u:${t.platform}:${t.id}:${unreadBodyText(t) ? 1 : 0}:${isAwaitingAnswer(t) ? 1 : 0}`),
    ...live.map((t) => `r:${t.platform}:${t.id}:${t.isBackground ? 1 : 0}`),
    ...assistantTasks.map((t) => `m:${t.id}`),
    ...recent.map((t) => `c:${t.platform}:${t.id}`),
  ].join("|");

  if (bodyKey !== lastBodyKey) {
    lastBodyKey = bodyKey;
    panelBodyEl.innerHTML = `
      ${assistant ? assistantItem(assistant, managedCount) : ""}
      ${unreadCount > 0 ? `<div class="section-label"><span>待查看</span><span class="section-count">${unreadCount}</span></div>${snapshot.unread.map(unreadItem).join("")}` : ""}
      ${runningCount > 0 ? `<div class="section-label"><span>运行中</span><span class="section-count">${runningCount}</span></div>${live.map(runningItem).join("")}` : ""}
      ${managedCount > 0 ? `<div class="section-label"><span>助手托管</span><span class="section-count">${managedCount}</span></div>${assistantTasks.map((t) => managedTaskItem(t, assistant)).join("")}` : ""}
      ${!hasAny ? `<div class="empty">暂无运行中或待查看的任务</div>` : ""}
      ${recent.length > 0 ? `<div class="section-label"><span>最近浏览</span><span class="section-count">${recent.length}</span></div>${recent.map(recentItem).join("")}` : ""}`;
    return;
  }

  if (assistant) {
    const el = panelBodyEl.querySelector<HTMLElement>(`[data-key="${CSS.escape(`assistant:${assistant.platform}:${assistant.id}`)}"]`);
    if (el) {
      updateItemInPlace(el, assistant.title, assistant.workspacePath);
      const sinceEl = el.querySelector<HTMLElement>("[data-since]");
      if (sinceEl && assistant.startedAtMs) {
        sinceEl.dataset.since = String(assistant.startedAtMs);
        const nextElapsed = elapsed(assistant.startedAtMs);
        if (sinceEl.textContent !== nextElapsed) sinceEl.textContent = nextElapsed;
      }
      const stepEl = el.querySelector<HTMLElement>('[data-role="step"]');
      const step = assistantStepText(assistant, managedCount);
      if (stepEl && stepEl.textContent !== step) stepEl.textContent = step;
    }
  }
  for (const t of assistantTasks) {
    const el = panelBodyEl.querySelector<HTMLElement>(`[data-key="${CSS.escape(`managed:${t.id}`)}"]`);
    if (!el) continue;
    const target = managedTaskTarget(t, assistant);
    el.dataset.platform = target.platform;
    el.dataset.id = target.id;
    el.dataset.title = target.title;
    el.dataset.workspace = target.workspacePath ?? "";
    const titleEl = el.querySelector<HTMLElement>('[data-role="title"]');
    if (titleEl && titleEl.textContent !== t.name) titleEl.textContent = t.name;
    const sinceEl = el.querySelector<HTMLElement>("[data-since]");
    if (sinceEl) {
      sinceEl.dataset.since = String(t.startedAtMs);
      const nextElapsed = elapsed(t.startedAtMs);
      if (sinceEl.textContent !== nextElapsed) sinceEl.textContent = nextElapsed;
    }
    const stepEl = el.querySelector<HTMLElement>('[data-role="step"]');
    const step = managedStepText(t);
    if (stepEl && stepEl.textContent !== step) stepEl.textContent = step;
  }
  for (const t of snapshot.unread) {
    const el = panelBodyEl.querySelector<HTMLElement>(`[data-key="${CSS.escape(`unread:${t.platform}:${t.id}`)}"]`);
    if (!el) continue;
    updateItemInPlace(el, t.title, t.workspacePath);
    const bodyEl = el.querySelector<HTMLElement>('[data-role="body"]');
    const body = unreadBodyText(t) ?? "";
    if (bodyEl && bodyEl.textContent !== body) bodyEl.textContent = body;
    const metaEl = el.querySelector<HTMLElement>('[data-role="meta"]');
    const meta = unreadMetaText(t);
    if (metaEl && metaEl.textContent !== meta) metaEl.textContent = meta;
  }
  for (const t of live) {
    const el = panelBodyEl.querySelector<HTMLElement>(`[data-key="${CSS.escape(`running:${t.platform}:${t.id}`)}"]`);
    if (!el) continue;
    updateItemInPlace(el, t.title, t.workspacePath);
    const sinceEl = el.querySelector<HTMLElement>("[data-since]");
    if (sinceEl) {
      sinceEl.dataset.since = String(t.startedAtMs);
      const nextElapsed = elapsed(t.startedAtMs);
      if (sinceEl.textContent !== nextElapsed) sinceEl.textContent = nextElapsed;
    }
    const stepEl = el.querySelector<HTMLElement>('[data-role="step"]');
    const step = runningStepText(t);
    if (stepEl && stepEl.textContent !== step) stepEl.textContent = step;
    const progEl = el.querySelector<HTMLElement>('[data-role="progress"]');
    if (progEl) {
      const nextWidth = `${stepProgressPercent(t)}%`;
      if (progEl.style.width !== nextWidth) progEl.style.width = nextWidth;
    }
  }
  for (const t of recent) {
    const el = panelBodyEl.querySelector<HTMLElement>(`[data-key="${CSS.escape(`recent:${t.platform}:${t.id}`)}"]`);
    if (!el) continue;
    updateItemInPlace(el, t.title, t.workspacePath);
    const metaEl = el.querySelector<HTMLElement>('[data-role="meta"]');
    const meta = recentMetaText(t);
    if (metaEl && metaEl.textContent !== meta) metaEl.textContent = meta;
  }
}

function render() {
  document.documentElement.dataset.mode = mode;
  const assistant = snapshot.assistant ?? null;
  const assistantTasks = snapshot.assistantTasks ?? [];
  const managedCount = assistantTasks.length;
  const live = [...snapshot.running, ...snapshot.background];
  const runningCount = live.length;
  const unreadCount = snapshot.unread.length;
  const recent = snapshot.recent ?? [];
  const hasAny = unreadCount > 0 || runningCount > 0 || managedCount > 0;
  const hasList = hasAny || recent.length > 0 || Boolean(assistant);

  if (mode === "taskbar") {
    dockEl.hidden = true;
    orbEl.hidden = true;
    bubbleBtn.hidden = true;
    hideBtn.title = "收起面板";
    hideBtn.setAttribute("aria-label", "收起面板");

    if (expanded) {
      setCompanionPaused(false);
      toastEl.hidden = true;
      if (toastEl.childElementCount > 0) toastEl.innerHTML = "";
      panelEl.hidden = false;
      taskbarWindowOpen = true;
      renderPanelBody(assistant, live, assistantTasks, runningCount, unreadCount, recent, hasAny);
      syncElapsedTimer();
      requestAnimationFrame(fitWindow);
      return;
    }

    panelEl.hidden = true;
    lastBodyKey = "";
    stopElapsedTimer();

    if (toastTasks.length > 0) {
      setCompanionPaused(false);
      toastEl.hidden = false;
      toastEl.innerHTML = toastTasks.map(toastItem).join("");
      taskbarWindowOpen = true;
      requestAnimationFrame(fitWindow);
      return;
    }

    setCompanionPaused(true);
    toastEl.hidden = true;
    if (toastEl.childElementCount > 0) toastEl.innerHTML = "";
    if (taskbarWindowOpen !== false) {
      closeTaskbarFlyout();
    }
    return;
  }

  hideBtn.title = "隐藏悬浮窗（托盘菜单可重新打开）";
  hideBtn.setAttribute("aria-label", "隐藏悬浮窗");
  orbEl.hidden = false;
  if (!hasList) expanded = false;

  if (fullscreen) {
    expanded = false;
    panelEl.hidden = true;
    dockEl.hidden = true;
    lastBodyKey = "";
    stopElapsedTimer();
    if (toastTasks.length > 0) {
      setCompanionPaused(false);
      toastEl.hidden = false;
      toastEl.innerHTML = toastTasks.map(toastItem).join("");
      setPassthrough(false);
    } else {
      setCompanionPaused(true);
      toastEl.hidden = true;
      if (toastEl.childElementCount > 0) toastEl.innerHTML = "";
      setPassthrough(true);
    }
    requestAnimationFrame(fitWindow);
    return;
  }

  setCompanionPaused(document.hidden);
  toastEl.hidden = true;
  dockEl.hidden = false;
  setPassthrough(false);

  const total = runningCount + unreadCount;
  const hasWaiting = snapshot.unread.some(isAwaitingAnswer);
  const orbState = runningCount > 0 || managedCount > 0 ? "orb running" : total > 0 ? "orb" : "orb idle";
  if (orbEl.className !== orbState) orbEl.className = orbState;
  orbEl.title = `${runningCount} 项运行中，${unreadCount} 项待查看${managedCount > 0 ? `，${managedCount} 项助手托管` : ""} · 拖动可移动位置`;
  const totalText = String(total);
  if (orbCountEl.textContent !== totalText) orbCountEl.textContent = totalText;

  orbAlertEl.hidden = unreadCount === 0;
  const alertClass = hasWaiting ? "orb-alert is-waiting" : "orb-alert";
  if (orbAlertEl.className !== alertClass) orbAlertEl.className = alertClass;

  const showBubble = unreadCount > 0 && !expanded;
  bubbleBtn.hidden = !showBubble;
  if (showBubble) {
    const bubbleClass = hasWaiting ? "bubble is-waiting" : "bubble";
    if (bubbleBtn.className !== bubbleClass) bubbleBtn.className = bubbleClass;
    bubbleBtn.title = unreadCount === 1 ? "打开已完成的任务" : "查看待处理任务";
    const label = hasWaiting ? `${unreadCount} 待回答` : `${unreadCount} 已完成`;
    bubbleBtn.innerHTML = `<span class="bubble-dot"></span>${label}`;
  }

  panelEl.hidden = !expanded;
  if (expanded) {
    renderPanelBody(assistant, live, assistantTasks, runningCount, unreadCount, recent, hasAny);
  } else {
    lastBodyKey = "";
  }
  syncElapsedTimer();

  requestAnimationFrame(fitWindow);
}

function fitWindow() {
  if (mode === "taskbar" && !expanded && toastTasks.length === 0) {
    return;
  }
  const rect = stageEl.getBoundingClientRect();
  const width = Math.ceil(rect.width);
  const height = Math.ceil(rect.height);
  if (width <= 0 || height <= 0) return;
  const key = `${mode}:${width}x${height}`;
  if (mode === "taskbar" && !expanded && toastTasks.length > 0) {
    if (!pendingTaskbarToast && key === lastSize) return;
    pendingTaskbarToast = false;
    lastSize = key;
    console.info("[companion] show taskbar completion toast", { width, height });
    void invoke("companion_show_toast", { width, height }).catch(() => undefined);
    return;
  }
  if (key === lastSize) return;
  lastSize = key;
  void invoke("companion_resize", { width, height }).catch(() => undefined);
}

async function openTask(el: HTMLElement) {
  const { platform = "", id = "", title = "", workspace = "", kind } = el.dataset;
  if (!platform || !id) return;
  if (kind === "unread") {
    el.classList.add("leaving");
    snapshot = { ...snapshot, unread: snapshot.unread.filter((t) => !(t.platform === platform && t.id === id)) };
    toastTasks = toastTasks.filter((t) => !(t.platform === platform && t.id === id));
    if (toastTasks.length === 0) clearToastTimers();
  }
  try {
    await invoke("open_desktop_task", { platform, taskId: id, workspacePath: workspace || null, title: title || null });
  } catch (error) {
    console.error(error);
  }
  if (mode === "taskbar") {
    expanded = false;
    clearToastTimers();
    toastTasks = [];
    toastEl.classList.remove("leaving");
    render();
    closeTaskbarFlyout();
    return;
  }
  if (kind === "assistant" || kind === "managed" || snapshot.unread.length === 0) expanded = false;
  setTimeout(render, kind === "unread" ? 180 : 0);
}

// Click versus drag on the orb: dragging starts only after the pointer moves.
let press: { x: number; y: number; dragging: boolean } | null = null;

root.addEventListener("pointerdown", (e) => {
  if (mode !== "floating" || e.button !== 0) return;
  const orb = (e.target as HTMLElement).closest(".orb");
  if (orb) press = { x: e.screenX, y: e.screenY, dragging: false };
});

root.addEventListener("pointermove", (e) => {
  if (!press || press.dragging || (e.buttons & 1) === 0) return;
  if (Math.hypot(e.screenX - press.x, e.screenY - press.y) > 4) {
    press.dragging = true;
    void invoke("companion_begin_drag").catch(() => undefined);
    void appWindow
      .startDragging()
      .then(() => invoke("companion_save_anchor"))
      .catch(() => undefined)
      .finally(() => {
        press = null;
      });
  }
});

root.addEventListener("pointerup", () => {
  const wasClick = press && !press.dragging;
  press = null;
  if (!wasClick) return;
  const total =
    snapshot.unread.length +
    snapshot.running.length +
    snapshot.background.length +
    (snapshot.assistantTasks?.length ?? 0) +
    (snapshot.recent?.length ?? 0) +
    (snapshot.assistant ? 1 : 0);
  expanded = total > 0 ? !expanded : false;
  render();
});

root.addEventListener("click", async (e) => {
  const target = e.target as HTMLElement;
  const action = target.closest<HTMLElement>("[data-action]")?.dataset.action;
  if (action === "bubble") {
    if (snapshot.unread.length === 1) {
      const only = snapshot.unread[0];
      const holder = document.createElement("div");
      holder.dataset.platform = only.platform;
      holder.dataset.id = only.id;
      holder.dataset.title = only.title;
      holder.dataset.workspace = only.workspacePath ?? "";
      holder.dataset.kind = "unread";
      await openTask(holder);
    } else {
      expanded = true;
      render();
    }
    return;
  }
  if (action === "read-all") {
    snapshot = await invoke<Snapshot>("mark_all_tasks_read");
    collapseExpandedPanel();
    return;
  }
  if (action === "hide") {
    if (mode === "taskbar") {
      collapseExpandedPanel();
      return;
    }
    expanded = false;
    await invoke("set_companion_visible", { visible: false });
    return;
  }
  const item = target.closest<HTMLElement>(".item");
  if (item) await openTask(item);
});

window.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && expanded) {
    e.preventDefault();
    collapseExpandedPanel();
  }
});

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    setCompanionPaused(true);
    stopElapsedTimer();
  } else {
    setCompanionPaused(shouldBePaused());
    if (expanded) {
      updateLiveElapsed();
      syncElapsedTimer();
    }
  }
});

window.addEventListener("focus", () => {
  if (expanded) {
    setCompanionPaused(false);
    updateLiveElapsed();
    syncElapsedTimer();
  }
});

async function init() {
  await appWindow.onFocusChanged(({ payload: focused }) => {
    if (!focused && expanded && mode === "floating") {
      collapseExpandedPanel();
    }
  });
  await listen<DashboardSettingsPayload>("dashboard-updated", (event) => {
    applyTheme(event.payload?.settings?.theme);
    if (applyMode(event.payload?.settings?.companionMode)) {
      render();
    }
  });
  await listen<CompanionFlyoutStatePayload>("companion-flyout-state", (event) => {
    if (event.payload?.mode != null) {
      applyMode(event.payload.mode);
    }
    expanded = Boolean(event.payload?.open);
    if (expanded) {
      clearToastTimers();
      toastTasks = [];
      toastEl.classList.remove("leaving");
      taskbarWindowOpen = true;
    }
    console.info("[companion] flyout state", { mode, expanded });
    render();
  });
  await listen<boolean>("companion-fullscreen-changed", (event) => {
    fullscreen = event.payload;
    if (mode !== "floating") return;
    if (!fullscreen) {
      clearToastTimers();
      toastTasks = [];
      toastEl.classList.remove("leaving");
    } else {
      expanded = false;
    }
    render();
  });
  await listen<Snapshot>("desktop-tasks-updated", (event) => {
    applySnapshot(event.payload);
  });
  try {
    const prefs = await invoke<WindowPrefsPayload>("get_window_prefs");
    applyTheme(prefs?.theme);
    applyMode(prefs?.companionMode);
  } catch {
    try {
      const dashboard = await invoke<DashboardSettingsPayload>("get_dashboard");
      applyTheme(dashboard?.settings?.theme);
      applyMode(dashboard?.settings?.companionMode);
    } catch {
      applyMode("taskbar");
    }
  }
  try {
    fullscreen = await invoke<boolean>("get_companion_fullscreen");
  } catch (error) {
    console.error(error);
  }
  try {
    const initial = await invoke<Snapshot>("get_desktop_tasks");
    applySnapshot(initial);
  } catch (error) {
    console.error(error);
    render();
  }
}

void init();
