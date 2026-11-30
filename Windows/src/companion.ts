import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";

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

const root = document.querySelector<HTMLDivElement>("#companion-root")!;
const appWindow = getCurrentWindow();

root.innerHTML = `
  <div class="stage">
    <div class="toast" hidden></div>
    <div class="panel" hidden>
      <div class="panel-head">
        <div class="panel-title"></div>
        <div class="panel-actions">
          <button class="link-btn" data-action="read-all" hidden>全部已读</button>
          <button class="icon-btn" data-action="hide" title="隐藏悬浮窗（托盘菜单可重新打开）">×</button>
        </div>
      </div>
      <div class="panel-body"></div>
    </div>
    <div class="dock">
      <button class="bubble" data-action="bubble" hidden></button>
      <div class="orb idle" data-action="orb">
        <div class="orb-face"><span class="orb-count">0</span></div>
      </div>
    </div>
  </div>`;

const stageEl = root.querySelector<HTMLElement>(".stage")!;
const toastEl = root.querySelector<HTMLElement>(".toast")!;
const panelEl = root.querySelector<HTMLElement>(".panel")!;
const panelTitleEl = root.querySelector<HTMLElement>(".panel-title")!;
const readAllBtn = root.querySelector<HTMLButtonElement>('[data-action="read-all"]')!;
const panelBodyEl = root.querySelector<HTMLElement>(".panel-body")!;
const dockEl = root.querySelector<HTMLElement>(".dock")!;
const bubbleBtn = root.querySelector<HTMLButtonElement>('[data-action="bubble"]')!;
const orbEl = root.querySelector<HTMLElement>(".orb")!;
const orbCountEl = root.querySelector<HTMLElement>(".orb-count")!;

let snapshot: Snapshot = { running: [], background: [], unread: [], recent: [] };
let expanded = false;
let fullscreen = false;
let previousUnread = 0;
let lastBodyKey = "";
let seenUnread: Set<string> | null = null;
let toastTasks: UnreadTask[] = [];
let toastFadeTimer: number | null = null;
let toastHideTimer: number | null = null;
let lastPassthrough: boolean | null = null;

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

function showFullscreenToast(newlyDone: UnreadTask[]) {
  clearToastTimers();
  const merged = [...newlyDone];
  for (const prev of toastTasks) {
    if (!merged.some((t) => t.platform === prev.platform && t.id === prev.id)) {
      merged.push(prev);
    }
  }
  toastTasks = merged.slice(0, 3);
  toastEl.classList.remove("leaving");
  setPassthrough(false, true);
  toastFadeTimer = window.setTimeout(() => {
    toastEl.classList.add("leaving");
  }, 4200);
  toastHideTimer = window.setTimeout(() => {
    toastTasks = [];
    toastEl.classList.remove("leaving");
    render();
  }, 4500);
}

function esc(value: string): string {
  return value.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c] ?? c);
}

function badgeLetter(platform: string): string {
  return platform === "antigravity" ? "A" : platform === "codex" ? "C" : platform === "claude" ? "Cl" : "?";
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
  return t.isBackground ? `后台 · ${t.currentStep ?? "运行中"}` : (t.currentStep ?? t.workspaceLabel ?? "执行中");
}

function recentMetaText(t: RecentTask): string {
  return [t.workspaceLabel, `${ago(t.readAtMs)}看过`].filter(Boolean).join(" · ");
}

function assistantStepText(a: PinnedAssistant, managedCount: number): string {
  if (a.isRunning) {
    const base = a.isBackground ? `后台 · ${a.currentStep ?? "运行中"}` : (a.currentStep ?? "执行中");
    return managedCount > 0 ? `${base} · ${managedCount} 个托管` : base;
  }
  return [a.workspaceLabel, managedCount > 0 ? `正托管 ${managedCount} 个任务` : "置顶助手"].filter(Boolean).join(" · ");
}

function assistantItem(a: PinnedAssistant, managedCount: number): string {
  const step = assistantStepText(a, managedCount);
  const sincePart =
    a.isRunning && a.startedAtMs
      ? `<span class="live-time" data-since="${a.startedAtMs}">${elapsed(a.startedAtMs)}</span> · `
      : "";
  return `
    <div class="item pinned" ${taskAttrs("assistant", a)} title="打开置顶 AGY 助手">
      <div class="badge ${esc(a.platform)}${a.isRunning ? " live" : ""}">${badgeLetter(a.platform)}</div>
      <div class="item-text">
        <div class="item-title"><span data-role="title">${esc(a.title)}</span><span class="pin-tag">置顶</span></div>
        <div class="item-sub">${sincePart}<span data-role="step">${esc(step)}</span></div>
      </div>
      <div class="item-go">›</div>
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
      <div class="badge ${esc(t.platform)} live">${badgeLetter(t.platform)}</div>
      <div class="item-text">
        <div class="item-title" data-role="title">${esc(t.name)}</div>
        <div class="item-sub"><span class="live-time" data-since="${t.startedAtMs}">${elapsed(t.startedAtMs)}</span> · <span data-role="step">${esc(step)}</span></div>
      </div>
      <div class="item-go">›</div>
    </div>`;
}

function unreadItem(t: UnreadTask): string {
  const body = unreadBodyText(t);
  const meta = unreadMetaText(t);
  return `
    <div class="item" ${taskAttrs("unread", t)} title="打开并标记已读">
      <div class="badge ${esc(t.platform)}">${badgeLetter(t.platform)}<span class="dot"></span></div>
      <div class="item-text">
        <div class="item-title" data-role="title">${esc(t.title)}</div>
        ${body ? `<div class="item-body" data-role="body">${esc(body)}</div>` : ""}
        <div class="item-sub" data-role="meta">${esc(meta)}</div>
      </div>
      <div class="item-go">›</div>
    </div>`;
}

function runningItem(t: RunningTask): string {
  const step = runningStepText(t);
  return `
    <div class="item" ${taskAttrs("running", t)} title="打开会话">
      <div class="badge ${esc(t.platform)} live">${badgeLetter(t.platform)}</div>
      <div class="item-text">
        <div class="item-title" data-role="title">${esc(t.title)}</div>
        <div class="item-sub"><span class="live-time" data-since="${t.startedAtMs}">${elapsed(t.startedAtMs)}</span> · <span data-role="step">${esc(step)}</span></div>
      </div>
      <div class="item-go">›</div>
    </div>`;
}

function recentItem(t: RecentTask): string {
  const meta = recentMetaText(t);
  return `
    <div class="item recent" ${taskAttrs("recent", t)} title="打开会话">
      <div class="badge ${esc(t.platform)}">${badgeLetter(t.platform)}</div>
      <div class="item-text">
        <div class="item-title" data-role="title">${esc(t.title)}</div>
        <div class="item-sub" data-role="meta">${esc(meta)}</div>
      </div>
      <div class="item-go">›</div>
    </div>`;
}

function toastItem(t: UnreadTask): string {
  const body = unreadBodyText(t);
  return `
    <div class="item toast-item" ${taskAttrs("unread", t)} title="打开并标记已读">
      <div class="badge ${esc(t.platform)}">${badgeLetter(t.platform)}<span class="dot"></span></div>
      <div class="item-text">
        <div class="toast-headline"><span class="toast-name">${esc(t.title)}</span><span class="toast-suffix">任务完成了</span></div>
        ${body ? `<div class="item-body">${esc(body)}</div>` : ""}
      </div>
      <div class="item-go">›</div>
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
  if (seenUnread !== null) {
    const newlyDone = next.unread.filter((t) => !seenUnread!.has(`${t.platform}:${t.id}:${t.completedAtMs}`));
    if (fullscreen && newlyDone.length > 0) {
      showFullscreenToast(newlyDone);
    }
  }
  seenUnread = nextKeys;
  snapshot = next;
  render();
}

function render() {
  const assistant = snapshot.assistant ?? null;
  const assistantTasks = snapshot.assistantTasks ?? [];
  const managedCount = assistantTasks.length;
  const live = [...snapshot.running, ...snapshot.background];
  const runningCount = live.length;
  const unreadCount = snapshot.unread.length;
  const recent = snapshot.recent ?? [];
  const hasAny = unreadCount > 0 || runningCount > 0 || managedCount > 0;
  const hasList = hasAny || recent.length > 0 || Boolean(assistant);
  if (!hasList) expanded = false;

  if (fullscreen) {
    expanded = false;
    panelEl.hidden = true;
    dockEl.hidden = true;
    lastBodyKey = "";
    if (toastTasks.length > 0) {
      toastEl.hidden = false;
      toastEl.innerHTML = toastTasks.map(toastItem).join("");
      setPassthrough(false);
    } else {
      toastEl.hidden = true;
      toastEl.innerHTML = "";
      setPassthrough(true);
    }
    previousUnread = unreadCount;
    requestAnimationFrame(fitWindow);
    return;
  }

  toastEl.hidden = true;
  dockEl.hidden = false;
  setPassthrough(false);

  const total = runningCount + unreadCount;
  const orbState = runningCount > 0 || managedCount > 0 ? "orb running" : total > 0 ? "orb" : "orb idle";
  if (orbEl.className !== orbState) orbEl.className = orbState;
  orbEl.title = `${runningCount} 个在做，${unreadCount} 个做完未看${managedCount > 0 ? `，${managedCount} 个助手托管` : ""} · 拖动可移动`;
  const totalText = String(total);
  if (orbCountEl.textContent !== totalText) orbCountEl.textContent = totalText;

  const showBubble = unreadCount > 0 && !expanded;
  bubbleBtn.hidden = !showBubble;
  if (showBubble) {
    bubbleBtn.title = unreadCount === 1 ? "打开做完的任务" : "查看做完的任务";
    bubbleBtn.innerHTML = `<span class="bubble-dot"></span>${unreadCount} 做完`;
    if (unreadCount > previousUnread) {
      bubbleBtn.classList.remove("pop");
      void bubbleBtn.offsetWidth;
      bubbleBtn.classList.add("pop");
    }
  }

  panelEl.hidden = !expanded;
  if (expanded) {
    panelTitleEl.innerHTML = `<b>${runningCount}</b> 在做 · <b>${unreadCount}</b> 做完${managedCount > 0 ? ` · <b>${managedCount}</b> 托管` : ""}`;
    readAllBtn.hidden = unreadCount === 0;

    const bodyKey = [
      assistant ? `a:${assistant.platform}:${assistant.id}:${assistant.isRunning ? 1 : 0}:${assistant.startedAtMs ? 1 : 0}` : "",
      ...assistantTasks.map((t) => `m:${t.id}`),
      ...snapshot.unread.map((t) => `u:${t.platform}:${t.id}:${unreadBodyText(t) ? 1 : 0}`),
      ...live.map((t) => `r:${t.platform}:${t.id}`),
      ...recent.map((t) => `c:${t.platform}:${t.id}`),
    ].join("|");

    if (bodyKey !== lastBodyKey) {
      lastBodyKey = bodyKey;
      panelBodyEl.innerHTML = `
        ${assistant ? assistantItem(assistant, managedCount) : ""}
        ${managedCount > 0 ? `<div class="section-label">助手托管</div>${assistantTasks.map((t) => managedTaskItem(t, assistant)).join("")}` : ""}
        ${unreadCount > 0 ? `<div class="section-label">做完</div>${snapshot.unread.map(unreadItem).join("")}` : ""}
        ${runningCount > 0 ? `<div class="section-label">在做</div>${live.map(runningItem).join("")}` : ""}
        ${!hasAny ? `<div class="empty">没有在做或做完未看的任务</div>` : ""}
        ${recent.length > 0 ? `<div class="section-label">最近看过</div>${recent.map(recentItem).join("")}` : ""}`;
    } else {
      if (assistant) {
        const el = panelBodyEl.querySelector<HTMLElement>(`[data-key="${CSS.escape(`assistant:${assistant.platform}:${assistant.id}`)}"]`);
        if (el) {
          updateItemInPlace(el, assistant.title, assistant.workspacePath);
          const sinceEl = el.querySelector<HTMLElement>("[data-since]");
          if (sinceEl && assistant.startedAtMs) {
            sinceEl.dataset.since = String(assistant.startedAtMs);
            sinceEl.textContent = elapsed(assistant.startedAtMs);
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
          sinceEl.textContent = elapsed(t.startedAtMs);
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
          sinceEl.textContent = elapsed(t.startedAtMs);
        }
        const stepEl = el.querySelector<HTMLElement>('[data-role="step"]');
        const step = runningStepText(t);
        if (stepEl && stepEl.textContent !== step) stepEl.textContent = step;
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
  } else {
    lastBodyKey = "";
  }

  previousUnread = unreadCount;
  requestAnimationFrame(fitWindow);
}

let lastSize = "";
function fitWindow() {
  const rect = stageEl.getBoundingClientRect();
  const width = Math.ceil(rect.width);
  const height = Math.ceil(rect.height);
  const key = `${width}x${height}`;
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
  if (kind === "assistant" || kind === "managed" || snapshot.unread.length === 0) expanded = false;
  setTimeout(render, kind === "unread" ? 180 : 0);
}

// Click versus drag on the orb: dragging starts only after the pointer moves.
let press: { x: number; y: number; dragging: boolean } | null = null;

root.addEventListener("pointerdown", (e) => {
  if (e.button !== 0) return;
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
    expanded = false;
    render();
    return;
  }
  if (action === "hide") {
    expanded = false;
    await invoke("set_companion_visible", { visible: false });
    return;
  }
  const item = target.closest<HTMLElement>(".item");
  if (item) await openTask(item);
});

setInterval(() => {
  root.querySelectorAll<HTMLElement>("[data-since]").forEach((el) => {
    el.textContent = elapsed(Number(el.dataset.since));
  });
}, 1000);

async function init() {
  await appWindow.onFocusChanged(({ payload: focused }) => {
    if (!focused && expanded) {
      expanded = false;
      render();
    }
  });
  await listen<boolean>("companion-fullscreen-changed", (event) => {
    fullscreen = event.payload;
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
