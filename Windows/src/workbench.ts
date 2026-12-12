import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import "./workbench.css";

type Platform = "dsh" | "grok";
type ThemeMode = "system" | "dark" | "light";
type InspectorTab = "browser" | "events" | "files" | "agents";

interface ListItem {
  platform: Platform;
  id: string;
  title?: string;
  cwd?: string;
  lastPromptAt?: number;
  promptTokens: number;
  contextWindow?: number;
  percent?: number;
}

interface Composition {
  system: number;
  tools: number;
  user: number;
  inject: number;
  assistant: number;
  tool: number;
  promptTokens: number;
  contextWindow?: number;
  percent?: number;
}

interface TrendPoint {
  time: number;
  turn: number;
  step: number;
  system: number;
  tools: number;
  user: number;
  inject: number;
  assistant: number;
  tool: number;
  total: number;
  prompt: number;
  output: number;
  cacheRead: number;
}

interface BrowserRow {
  seq: number;
  time: number;
  cat: string;
  tokens: number;
  text?: string;
  tool?: string;
}

interface ContextEvent {
  seq: number;
  time: number;
  kind: string;
  tokens: number;
  name?: string;
  detail?: string;
}

interface FileActivity {
  path: string;
  reads: number;
  writes: number;
  searches: number;
  added: number;
  removed: number;
  lastTime: number;
}

interface AgentNode {
  id: string;
  name: string;
  role: string;
  promptTokens: number;
  contextWindow?: number;
}

interface Document {
  session: ListItem;
  current: Composition;
  stats: {
    turns: number;
    steps: number;
    humanInputs: number;
    toolCalls: number;
    cacheHit?: number;
    costUsd?: number;
  };
  tokens: {
    input: number;
    output: number;
    cacheRead: number;
    cacheWrite: number;
    reasoning: number;
  };
  timing: {
    wallMs: number;
    ttftMs: number;
    genMs: number;
    toolsMs: number;
    otherMs: number;
    calls: number;
    toolCalls: number;
  };
  trend: TrendPoint[];
  browser: BrowserRow[];
  events: ContextEvent[];
  files: FileActivity[];
  agents: AgentNode[];
  source: string;
}

interface DashboardSnapshot {
  settings?: {
    theme?: string;
  };
  theme?: string;
}

type CategoryKey = "system" | "tools" | "user" | "inject" | "assistant" | "tool";

const CATS: ReadonlyArray<{ key: CategoryKey; label: string; short: string; color: string }> = [
  { key: "system", label: "系统提示词", short: "系统", color: "var(--cat-system)" },
  { key: "tools", label: "工具定义", short: "工具定义", color: "var(--cat-tools)" },
  { key: "user", label: "用户消息", short: "用户", color: "var(--cat-user)" },
  { key: "inject", label: "注入内容", short: "注入", color: "var(--cat-inject)" },
  { key: "assistant", label: "助手消息", short: "助手", color: "var(--cat-assistant)" },
  { key: "tool", label: "工具结果", short: "工具结果", color: "var(--cat-tool)" }
];

const KIND_LABELS: Record<string, string> = {
  inject: "内容注入",
  compaction: "上下文压缩",
  prune: "历史剪枝",
  model: "模型切换",
  mode: "模式切换"
};

const ICONS = {
  workbench: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="2.2" width="12" height="11.6" rx="2.2"/><path d="M5.6 2.2v11.6M5.6 6.4H14"/></svg>`,
  refresh: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"><path d="M13.2 8a5.2 5.2 0 1 1-1.35-3.5"/><path d="M13.3 2.6v2.5h-2.5"/></svg>`,
  search: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"><circle cx="7.1" cy="7.1" r="4.4"/><path d="m10.4 10.4 3 3"/></svg>`,
  close: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><path d="m4.5 4.5 7 7M11.5 4.5l-7 7"/></svg>`,
  folder: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M2.2 4.3a1.3 1.3 0 0 1 1.3-1.3h2.6l1.3 1.5h5.1a1.3 1.3 0 0 1 1.3 1.3v5.7a1.3 1.3 0 0 1-1.3 1.3H3.5a1.3 1.3 0 0 1-1.3-1.3Z"/></svg>`,
  copy: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><rect x="5.4" y="5.4" width="7.8" height="7.8" rx="1.5"/><path d="M10.6 5.4V3.9a1.3 1.3 0 0 0-1.3-1.3H3.9a1.3 1.3 0 0 0-1.3 1.3v5.4a1.3 1.3 0 0 0 1.3 1.3h1.5"/></svg>`,
  check: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round"><path d="m3.3 8.4 3 3 6.4-6.6"/></svg>`,
  layers: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"><path d="M8 2.2 13.8 5.3 8 8.4 2.2 5.3Z"/><path d="m2.2 8.2 5.8 3.1 5.8-3.1"/><path d="m2.2 11 5.8 3.1 5.8-3.1"/></svg>`,
  pulse: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"><path d="M1.8 8.2h2.6l1.6-4 2.4 7.6 1.8-3.6h4"/></svg>`,
  trend: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"><path d="M2.5 13.2h11"/><path d="M4.2 11V7.6M8 11V4.4M11.8 11V6.2"/></svg>`,
  browser: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"><rect x="2.2" y="2.5" width="11.6" height="11" rx="1.8"/><path d="M5.2 6h5.6M5.2 8.8h5.6M5.2 11.4h3.4"/></svg>`,
  timeline: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"><circle cx="4.2" cy="4.2" r="1.4"/><circle cx="4.2" cy="11.8" r="1.4"/><path d="M4.2 5.6v4.8M7.4 4.2h6M7.4 11.8h6"/></svg>`,
  file: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M4 2.2h5.2l3 3v8.6a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V3.2a1 1 0 0 1 1-1Z"/><path d="M9.2 2.2v3h3"/></svg>`,
  network: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><circle cx="8" cy="4" r="1.8"/><circle cx="3.8" cy="11.8" r="1.8"/><circle cx="12.2" cy="11.8" r="1.8"/><path d="M6.9 5.5 4.8 10.2M9.1 5.5l2.1 4.7"/></svg>`,
  chevron: `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="m6 3.8 4.2 4.2L6 12.2"/></svg>`
} as const;

const app = document.querySelector<HTMLDivElement>("#app")!;

let items: ListItem[] = [];
let selected: { platform: Platform; id: string } | undefined;
let doc: Document | undefined;
let listLoading = false;
let docLoading = false;
let errorMsg: string | undefined;

let query = "";
let platformFilter: "all" | Platform = "all";
let trendMode: "total" | "delta" = "total";
let activeTrendIndex = -1;
let activeTab: InspectorTab = "browser";
let catFilter = "all";
let browserLimit = 100;
let hasLoadedOnce = false;

function setWorkbenchPaused(paused: boolean) {
  const next = paused ? "true" : "false";
  if (document.documentElement.dataset.paused !== next) {
    document.documentElement.dataset.paused = next;
  }
}

function ensureInitialLoad() {
  if (hasLoadedOnce) return;
  hasLoadedOnce = true;
  void loadList(false);
}

/* ==================== 基础格式化与 DOM 工具 ==================== */

function normalizeTheme(raw?: string): ThemeMode {
  if (raw === "dark" || raw === "light" || raw === "system") return raw;
  return "system";
}

function applyTheme(raw?: string) {
  const next = normalizeTheme(raw);
  const prev = document.documentElement.dataset.theme;
  document.documentElement.dataset.theme = next;
  if (prev !== next) {
    console.info("[workbench] theme updated", { prev, next });
  }
}

async function syncThemeFromBackend() {
  try {
    const prefs = await invoke<{ theme?: string }>("get_window_prefs");
    applyTheme(prefs?.theme);
  } catch {
    try {
      const snap = await invoke<DashboardSnapshot>("get_dashboard");
      applyTheme(snap?.settings?.theme ?? snap?.theme);
    } catch (caught) {
      console.warn("[workbench] theme sync failed, fallback to system theme", caught);
      applyTheme(document.documentElement.dataset.theme);
    }
  }
}

function compact(value: number): string {
  if (!Number.isFinite(value)) return "—";
  const abs = Math.abs(value);
  const sign = value < 0 ? "-" : "";
  if (abs >= 1e6) return sign + (abs / 1e6).toFixed(1).replace(/\.0$/, "") + "M";
  if (abs >= 1e3) return sign + (abs / 1e3).toFixed(1).replace(/\.0$/, "") + "K";
  return sign + Math.round(abs).toLocaleString();
}

function signedCompact(value: number): string {
  if (!Number.isFinite(value) || value === 0) return "0";
  return (value > 0 ? "+" : "") + compact(value);
}

function duration(ms: number): string {
  if (!ms || ms <= 0) return "—";
  if (ms < 1000) return Math.round(ms) + " ms";
  if (ms < 60_000) return (ms / 1000).toFixed(ms < 10_000 ? 1 : 0) + "s";
  const mins = Math.floor(ms / 60_000);
  const secs = Math.round((ms % 60_000) / 1000);
  return secs > 0 ? `${mins}m ${secs}s` : `${mins}m`;
}

function toEpochMs(raw?: number): number | undefined {
  if (!raw || !Number.isFinite(raw) || raw <= 0) return undefined;
  return raw < 1e11 ? raw * 1000 : raw;
}

function formatSessionTime(raw?: number): string {
  const ms = toEpochMs(raw);
  if (!ms) return "";
  const date = new Date(ms);
  const now = new Date();
  const diffMs = now.getTime() - ms;
  if (diffMs >= 0 && diffMs < 60_000) return "刚刚";
  if (diffMs >= 0 && diffMs < 3_600_000) return `${Math.floor(diffMs / 60_000)} 分钟前`;

  const hh = String(date.getHours()).padStart(2, "0");
  const mm = String(date.getMinutes()).padStart(2, "0");
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  if (sameDay) return `${hh}:${mm}`;

  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  if (date.getFullYear() === now.getFullYear()) return `${month}/${day} ${hh}:${mm}`;
  return `${date.getFullYear()}/${month}/${day}`;
}

function formatClockTime(raw?: number): string {
  const ms = toEpochMs(raw);
  if (!ms) return "—";
  const d = new Date(ms);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  return `${hh}:${mm}:${ss}`;
}

function platformLabel(platform: string): string {
  if (platform === "dsh") return "DSH";
  if (platform === "grok") return "Grok";
  return platform.toUpperCase();
}

function basename(path?: string): string {
  if (!path) return "";
  const trimmed = path.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return idx >= 0 ? trimmed.slice(idx + 1) : trimmed;
}

function resolvePercent(percent?: number, promptTokens?: number, contextWindow?: number): number | undefined {
  if (percent != null && Number.isFinite(percent)) return Math.max(0, percent);
  if (contextWindow && contextWindow > 0 && promptTokens != null) {
    return Math.max(0, (promptTokens / contextWindow) * 100);
  }
  return undefined;
}

function severityClass(percent?: number): string {
  if (percent == null) return "";
  if (percent >= 92) return " is-danger";
  if (percent >= 78) return " is-warn";
  return "";
}

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className = "",
  text?: string
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function icon(name: keyof typeof ICONS, size = 16, extraClass = ""): HTMLElement {
  const span = el("span", `svg-icon${extraClass ? " " + extraClass : ""}`);
  span.style.width = `${size}px`;
  span.style.height = `${size}px`;
  span.innerHTML = ICONS[name];
  return span;
}

function onClick(node: HTMLElement, action: () => unknown) {
  node.addEventListener("click", () => {
    Promise.resolve()
      .then(action)
      .catch(showToast);
  });
}

function showToast(message: unknown) {
  console.error("[workbench] action failed", message);
  const toast = el("div", "wb-toast", String(message));
  document.body.append(toast);
  setTimeout(() => toast.remove(), 3600);
}

async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const area = document.createElement("textarea");
    area.value = text;
    area.style.position = "fixed";
    area.style.opacity = "0";
    document.body.append(area);
    area.select();
    const ok = document.execCommand("copy");
    area.remove();
    return ok;
  }
}

/* ==================== 持久化骨架节点 ==================== */

const shellEl = el("div", "wb-shell");
const sidebarEl = el("aside", "wb-sidebar");
const sidebarTopEl = el("div", "wb-sidebar-top");
const brandBarEl = el("div", "wb-brand-bar");
const brandSubEl = el("span", "", "选择会话检视上下文");
const refreshBtn = el("button", "wb-icon-btn");
refreshBtn.type = "button";
refreshBtn.title = "刷新会话列表";
refreshBtn.setAttribute("aria-label", "刷新会话列表");
refreshBtn.append(icon("refresh", 15));

const searchWrapEl = el("div", "wb-search-wrap");
const searchInputEl = el("input", "wb-search-input");
searchInputEl.type = "text";
searchInputEl.placeholder = "搜索标题、目录或 ID…";
const searchClearBtn = el("button", "wb-search-clear is-hidden");
searchClearBtn.type = "button";
searchClearBtn.title = "清空搜索";
searchClearBtn.append(icon("close", 13));

const segBarEl = el("div", "wb-seg-bar");
const sessionListEl = el("div", "wb-session-list");

const mainEl = el("main", "wb-main");
const trendHostEl = el("div");
const inspectorHostEl = el("div");

function mountShell() {
  const brandTitle = el("div", "wb-brand-title");
  const mark = el("span", "wb-brand-mark");
  mark.append(icon("workbench", 15));
  const textWrap = el("div", "wb-brand-text");
  textWrap.append(el("strong", "", "上下文工作台"), brandSubEl);
  brandTitle.append(mark, textWrap);
  brandBarEl.append(brandTitle, refreshBtn);

  onClick(refreshBtn, () => loadList(true));

  searchWrapEl.append(icon("search", 14, "wb-search-icon"), searchInputEl, searchClearBtn);
  searchInputEl.addEventListener("input", () => {
    query = searchInputEl.value;
    searchClearBtn.classList.toggle("is-hidden", !query);
    renderSidebarFiltersAndList();
  });
  onClick(searchClearBtn, () => {
    query = "";
    searchInputEl.value = "";
    searchClearBtn.classList.add("is-hidden");
    renderSidebarFiltersAndList();
    searchInputEl.focus();
  });

  sidebarTopEl.append(brandBarEl, searchWrapEl, segBarEl);
  sidebarEl.append(sidebarTopEl, sessionListEl);
  shellEl.append(sidebarEl, mainEl);
  app.replaceChildren(shellEl);
}

/* ==================== 数据加载 ==================== */

async function loadList(preserveSelection = false) {
  if (listLoading) return;
  listLoading = true;
  errorMsg = undefined;
  updateRefreshState();
  renderSidebarFiltersAndList();
  if (!doc) renderMainCanvas();

  console.info("[workbench] loading session list");
  try {
    const result = await invoke<{ sessions: ListItem[] }>("workbench_list");
    items = result.sessions ?? [];
    console.info("[workbench] loaded session list", { count: items.length });

    const stillExists =
      preserveSelection &&
      selected &&
      items.some(it => it.platform === selected!.platform && it.id === selected!.id);

    if (stillExists && selected) {
      await openSession(selected.platform, selected.id, false);
    } else if (!selected && items[0]) {
      await openSession(items[0].platform, items[0].id, true);
    }
  } catch (caught) {
    errorMsg = String(caught);
    console.error("[workbench] workbench_list failed", caught);
  } finally {
    listLoading = false;
    updateRefreshState();
    renderSidebarFiltersAndList();
    renderMainCanvas();
  }
}

async function openSession(platform: Platform, id: string, resetView = true) {
  const isSame = selected?.platform === platform && selected?.id === id;
  selected = { platform, id };
  docLoading = true;
  errorMsg = undefined;
  if (resetView && !isSame) {
    catFilter = "all";
    browserLimit = 100;
    activeTrendIndex = -1;
  }
  renderSidebarFiltersAndList();
  if (!doc) renderMainCanvas();

  console.info("[workbench] opening session", { platform, id });
  try {
    doc = await invoke<Document>("workbench_show", { platform, sessionId: id });
    activeTrendIndex = doc.trend.length ? doc.trend.length - 1 : -1;
    console.info("[workbench] session loaded", {
      platform,
      id,
      source: doc.source,
      steps: doc.trend.length
    });
  } catch (caught) {
    errorMsg = String(caught);
    doc = undefined;
    console.error("[workbench] workbench_show failed", { platform, id, caught });
  } finally {
    docLoading = false;
    renderSidebarFiltersAndList();
    renderMainCanvas(resetView && !isSame);
  }
}

function updateRefreshState() {
  refreshBtn.disabled = listLoading;
  const ico = refreshBtn.firstElementChild;
  if (ico) ico.classList.toggle("is-spinning", listLoading);
}

/* ==================== 左侧会话栏渲染 ==================== */

function matchesQuery(item: ListItem, q: string): boolean {
  if (!q) return true;
  const needle = q.toLowerCase();
  return (
    (item.title || item.id).toLowerCase().includes(needle) ||
    item.id.toLowerCase().includes(needle) ||
    (item.cwd || "").toLowerCase().includes(needle)
  );
}

function renderSidebarFiltersAndList() {
  const queryMatched = items.filter(it => matchesQuery(it, query));
  const counts: Record<"all" | Platform, number> = {
    all: queryMatched.length,
    dsh: queryMatched.filter(it => it.platform === "dsh").length,
    grok: queryMatched.filter(it => it.platform === "grok").length
  };

  brandSubEl.textContent = items.length ? `共 ${items.length} 条本地会话` : "实时检视上下文窗口";

  segBarEl.replaceChildren();
  const segments: ReadonlyArray<{ id: "all" | Platform; label: string }> = [
    { id: "all", label: "全部" },
    { id: "dsh", label: "DSH" },
    { id: "grok", label: "Grok" }
  ];
  for (const seg of segments) {
    const btn = el("button", `wb-seg-btn${platformFilter === seg.id ? " is-active" : ""}`);
    btn.type = "button";
    btn.append(
      el("span", "", seg.label),
      el("span", "wb-seg-count", String(counts[seg.id]))
    );
    onClick(btn, () => {
      platformFilter = seg.id;
      renderSidebarFiltersAndList();
    });
    segBarEl.append(btn);
  }

  const visible = queryMatched.filter(
    it => platformFilter === "all" || it.platform === platformFilter
  );

  const prevScroll = sessionListEl.scrollTop;
  sessionListEl.replaceChildren();

  if (!visible.length) {
    const empty = el("div", "wb-empty-state");
    empty.append(
      el("strong", "", listLoading ? "正在读取会话列表…" : "没有匹配的会话"),
      el("p", "", listLoading ? "正在汇总 DSH 与 Grok 会话快照" : query ? "尝试缩短搜索关键词或切换平台筛选" : "启动 Agent 对话后，会话记录将自动出现在这里")
    );
    sessionListEl.append(empty);
    return;
  }

  for (const item of visible) {
    const isSel = selected?.id === item.id && selected?.platform === item.platform;
    const card = el("button", `wb-session-card${isSel ? " is-selected" : ""}`);
    card.type = "button";

    const row1 = el("div", "wb-session-row1");
    const title = el("span", "wb-session-title", item.title || item.id);
    title.title = item.title || item.id;
    const plat = el(
      "span",
      `wb-plat-pill ${item.platform === "grok" ? "is-grok" : "is-dsh"}`,
      platformLabel(item.platform)
    );
    row1.append(title, plat);

    const row2 = el("div", "wb-session-row2");
    const cwdBadge = el("span", "wb-cwd-badge");
    const folderName = basename(item.cwd) || item.id.slice(0, 12);
    cwdBadge.title = item.cwd || item.id;
    cwdBadge.append(icon("folder", 12), el("span", "", folderName));
    row2.append(cwdBadge, el("span", "wb-session-time", formatSessionTime(item.lastPromptAt)));

    const pct = resolvePercent(item.percent, item.promptTokens, item.contextWindow);
    const sev = severityClass(pct);
    const row3 = el("div", "wb-session-row3");
    const miniTrack = el("span", "wb-mini-track");
    const miniFill = el("span", `wb-mini-fill${sev}`);
    miniFill.style.width = `${Math.max(pct != null && pct > 0 ? 3 : 0, Math.min(100, pct ?? 0))}%`;
    miniTrack.append(miniFill);

    const metrics = el("span", "wb-session-metrics");
    if (pct != null) {
      metrics.append(el("span", `wb-pct-pill${sev}`, `${Math.round(pct)}%`));
    }
    metrics.append(el("span", "wb-tok-label", compact(item.promptTokens)));
    row3.append(miniTrack, metrics);

    card.append(row1, row2, row3);
    onClick(card, () => openSession(item.platform, item.id, true));
    sessionListEl.append(card);
  }

  sessionListEl.scrollTop = prevScroll;
}

/* ==================== 右侧画布子组件构建 ==================== */

function buildRing(percent: number, size: number, strokeWidth: number, subLabel?: string): HTMLElement {
  const clamped = Math.max(0, Math.min(100, Number.isFinite(percent) ? percent : 0));
  const box = el("div", `wb-ring-box${size < 64 ? " is-compact" : ""}`);
  box.style.width = `${size}px`;
  box.style.height = `${size}px`;

  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 36 36");
  const radius = 15.6;

  const track = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  track.setAttribute("cx", "18");
  track.setAttribute("cy", "18");
  track.setAttribute("r", String(radius));
  track.setAttribute("fill", "none");
  track.setAttribute("stroke-width", String(strokeWidth));
  track.setAttribute("class", "wb-ring-track");

  const fill = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  fill.setAttribute("cx", "18");
  fill.setAttribute("cy", "18");
  fill.setAttribute("r", String(radius));
  fill.setAttribute("fill", "none");
  fill.setAttribute("pathLength", "100");
  fill.setAttribute("stroke-width", String(strokeWidth));
  fill.setAttribute("stroke-dasharray", `${clamped} ${100 - clamped}`);
  fill.setAttribute("class", `wb-ring-fill${severityClass(percent)}`);

  svg.append(track, fill);
  box.append(svg);

  if (subLabel !== undefined) {
    const center = el("div", "wb-ring-center");
    center.append(el("strong", "", `${Math.round(Math.max(0, percent))}%`));
    if (subLabel) center.append(el("span", "", subLabel));
    box.append(center);
  }
  return box;
}

function buildSegmentedStackBar(
  segments: Array<{ label: string; value: number; color: string; hatched?: boolean }>,
  total: number
): HTMLElement {
  const bar = el("div", "wb-stack-bar");
  const denom = Math.max(1, total);
  for (const seg of segments) {
    if (seg.value <= 0) continue;
    const span = el("span", `wb-stack-seg${seg.hatched ? " is-hatched" : ""}`);
    span.style.width = `${(seg.value / denom) * 100}%`;
    if (!seg.hatched) span.style.background = seg.color;
    span.title = `${seg.label}：${compact(seg.value)}`;
    bar.append(span);
  }
  return bar;
}

function buildStickyHeader(currentDoc: Document): HTMLElement {
  const header = el("header", "wb-header");

  const top = el("div", "wb-header-top");
  const titleWrap = el("div", "wb-header-title-wrap");
  const platBadge = el(
    "span",
    `wb-plat-pill ${currentDoc.session.platform === "grok" ? "is-grok" : "is-dsh"}`,
    platformLabel(currentDoc.session.platform)
  );
  const h1 = el("h1", "wb-header-title", currentDoc.session.title || currentDoc.session.id);
  h1.title = currentDoc.session.title || currentDoc.session.id;
  titleWrap.append(platBadge, h1);

  const pills = el("div", "wb-header-pills");
  const sourceLabel = currentDoc.source === "dsh-projection" ? "DSH 官方投影" : "本地日志重建";
  const sourcePill = el("span", "wb-meta-pill", sourceLabel);
  sourcePill.title = `数据源：${currentDoc.source}`;
  pills.append(sourcePill);

  if (currentDoc.session.lastPromptAt) {
    const activePill = el("span", "wb-meta-pill");
    activePill.append(
      el("span", "", "最近活跃"),
      el("strong", "", formatSessionTime(currentDoc.session.lastPromptAt))
    );
    pills.append(activePill);
  }

  const billed = currentDoc.tokens;
  const billedSum = billed.input + billed.output + billed.cacheRead + billed.cacheWrite + billed.reasoning;
  const totalPill = el("span", "wb-meta-pill");
  totalPill.append(el("span", "", "累计计费"), el("strong", "", compact(billedSum)));
  pills.append(totalPill);

  top.append(titleWrap, pills);

  const sub = el("div", "wb-header-sub");
  const cwdValue = currentDoc.session.cwd || currentDoc.session.id;
  const cwdBtn = el("button", "wb-cwd-copy-btn");
  cwdBtn.type = "button";
  cwdBtn.title = currentDoc.session.cwd
    ? `${currentDoc.session.cwd}\n点击复制完整工作目录`
    : `会话 ID：${currentDoc.session.id}\n点击复制`;

  const statusSpan = el("span", "wb-copy-status");
  statusSpan.append(icon("copy", 12), el("span", "", "复制"));
  cwdBtn.append(
    icon("folder", 13),
    el("span", "wb-cwd-path", cwdValue),
    statusSpan
  );

  onClick(cwdBtn, async () => {
    const ok = await copyText(cwdValue);
    if (!ok) return;
    cwdBtn.classList.add("is-copied");
    statusSpan.replaceChildren(icon("check", 12), el("span", "", "已复制"));
    setTimeout(() => {
      cwdBtn.classList.remove("is-copied");
      statusSpan.replaceChildren(icon("copy", 12), el("span", "", "复制"));
    }, 1500);
  });

  sub.append(cwdBtn);
  if (currentDoc.session.cwd) {
    const idSpan = el("span", "wb-id-label", `ID: ${currentDoc.session.id}`);
    idSpan.title = currentDoc.session.id;
    sub.append(idSpan);
  }

  header.append(top, sub);
  return header;
}

function buildContextCompositionCard(currentDoc: Document): HTMLElement {
  const card = el("section", "wb-card");
  const cur = currentDoc.current;
  const catSum = CATS.reduce((sum, c) => sum + (Number(cur[c.key]) || 0), 0);
  const usedTokens = cur.promptTokens || catSum;
  const winTokens = cur.contextWindow && cur.contextWindow > 0 ? cur.contextWindow : 0;
  const pct = resolvePercent(cur.percent, usedTokens, winTokens) ?? 0;

  const head = el("div", "wb-card-head");
  const title = el("h2", "wb-card-title");
  title.append(icon("layers", 15), el("span", "", "当前上下文构成"));
  head.append(
    title,
    el("span", "wb-card-sub", winTokens ? `窗口容量 ${compact(winTokens)}` : "实时构成快照")
  );

  const hero = el("div", "wb-context-hero");
  hero.append(buildRing(pct, 92, 3.4, "窗口占用"));

  const numbers = el("div", "wb-context-numbers");
  const primary = el("div", "wb-context-primary");
  primary.append(
    el("strong", "", compact(usedTokens)),
    el("span", "", winTokens ? `/ ${compact(winTokens)} Tokens` : "Prompt Tokens")
  );

  const secondary = el("div", "wb-context-secondary");
  if (winTokens > usedTokens) {
    secondary.append(el("span", "wb-soft-tag", `剩余可用 ${compact(winTokens - usedTokens)}`));
  } else if (winTokens > 0) {
    secondary.append(el("span", "wb-soft-tag", "已达窗口上限"));
  }
  secondary.append(el("span", "wb-soft-tag", `分项合计 ${compact(catSum)}`));
  numbers.append(primary, secondary);
  hero.append(numbers);

  const barTotal = Math.max(winTokens, catSum, usedTokens, 1);
  const segments: Array<{ label: string; value: number; color: string; hatched?: boolean }> = CATS.map(
    cat => ({
      label: cat.label,
      value: Number(cur[cat.key]) || 0,
      color: cat.color
    })
  );
  if (winTokens > usedTokens) {
    segments.push({
      label: "剩余可用窗口",
      value: winTokens - usedTokens,
      color: "",
      hatched: true
    });
  }

  const legend = el("div", "wb-legend-grid");
  const pctBase = Math.max(winTokens || catSum || usedTokens, 1);
  for (const cat of CATS) {
    const val = Number(cur[cat.key]) || 0;
    const share = val > 0 ? `${Math.round((val / pctBase) * 100)}%` : "0%";
    const row = el("div", `wb-legend-row${val === 0 ? " is-zero" : ""}`);

    const left = el("span", "wb-legend-left");
    const swatch = el("i", "wb-swatch");
    swatch.style.background = cat.color;
    left.append(swatch, el("span", "wb-legend-name", cat.label));

    const right = el("span", "wb-legend-right");
    right.append(
      el("span", "wb-legend-val", compact(val)),
      el("span", "wb-legend-pct", share)
    );
    row.append(left, right);
    legend.append(row);
  }

  card.append(head, hero, buildSegmentedStackBar(segments, barTotal), legend);
  return card;
}

function buildStatsAndTimingCard(currentDoc: Document): HTMLElement {
  const card = el("section", "wb-card");

  const head = el("div", "wb-card-head");
  const title = el("h2", "wb-card-title");
  title.append(icon("pulse", 15), el("span", "", "会话统计与耗时分布"));
  head.append(
    title,
    el("span", "wb-card-sub", `${currentDoc.timing.calls} 次模型请求`)
  );

  const kpiEntries: ReadonlyArray<[string, string]> = [
    ["对话轮次", String(currentDoc.stats.turns)],
    ["执行步骤", String(currentDoc.stats.steps)],
    ["工具调用", String(currentDoc.stats.toolCalls)],
    ["人工输入", String(currentDoc.stats.humanInputs)],
    ["缓存命中", currentDoc.stats.cacheHit != null ? `${currentDoc.stats.cacheHit.toFixed(1)}%` : "—"],
    ["预估费用", currentDoc.stats.costUsd != null ? `$${currentDoc.stats.costUsd.toFixed(2)}` : "—"]
  ];

  const kpiGrid = el("div", "wb-kpi-grid");
  for (const [label, val] of kpiEntries) {
    const cell = el("div", "wb-kpi-cell");
    cell.append(el("span", "wb-kpi-label", label), el("strong", "wb-kpi-val", val));
    kpiGrid.append(cell);
  }

  const tok = currentDoc.tokens;
  const billedStrip = el("div", "wb-billed-strip");
  const billedItems = el("div", "wb-billed-items");
  const tokenDefs: ReadonlyArray<[string, number, string]> = [
    ["输入", tok.input, "var(--tok-input)"],
    ["缓存读", tok.cacheRead, "var(--tok-cache-read)"],
    ["缓存写", tok.cacheWrite, "var(--tok-cache-write)"],
    ["输出", tok.output, "var(--tok-output)"],
    ["思考", tok.reasoning, "var(--tok-reasoning)"]
  ];
  for (const [name, value, color] of tokenDefs) {
    const item = el("span", "wb-billed-item");
    const dot = el("i", "wb-swatch");
    dot.style.background = color;
    item.append(dot, el("span", "", name), el("strong", "", compact(value)));
    billedItems.append(item);
  }
  billedStrip.append(billedItems);

  const t = currentDoc.timing;
  const partSum = (t.ttftMs || 0) + (t.genMs || 0) + (t.toolsMs || 0) + (t.otherMs || 0);
  const totalMs = Math.max(t.wallMs || 0, partSum);

  const timingParts = [
    { label: "首字等待", value: t.ttftMs || 0, color: "var(--time-ttft)" },
    { label: "模型生成", value: t.genMs || 0, color: "var(--time-gen)" },
    { label: "工具执行", value: t.toolsMs || 0, color: "var(--time-tools)" },
    { label: "其他间隙", value: t.otherMs || 0, color: "var(--time-other)" }
  ];

  const timingBlock = el("div", "wb-timing-block");
  const timingHead = el("div", "wb-timing-head");
  timingHead.append(
    el("strong", "", "耗时占比分布"),
    el("span", "", `活跃总耗时 ${duration(totalMs)}`)
  );

  const timingGrid = el("div", "wb-timing-grid");
  for (const part of timingParts) {
    const row = el("div", "wb-timing-item");
    const left = el("span", "wb-timing-item-left");
    const dot = el("i", "wb-swatch");
    dot.style.background = part.color;
    left.append(dot, el("span", "", part.label));

    const pctText = totalMs > 0 && part.value > 0 ? `${Math.round((part.value / totalMs) * 100)}%` : "0%";
    const right = el("span", "wb-timing-item-right");
    right.append(
      el("strong", "", part.value > 0 ? duration(part.value) : "0 ms"),
      el("span", "", pctText)
    );
    row.append(left, right);
    timingGrid.append(row);
  }

  timingBlock.append(
    timingHead,
    buildSegmentedStackBar(timingParts, Math.max(partSum, 1)),
    timingGrid
  );

  card.append(head, kpiGrid, billedStrip, timingBlock);
  return card;
}

/* ==================== 上下文演进趋势卡（局部刷新零跳动） ==================== */

interface PreparedBar {
  point: TrendPoint;
  total: number;
  netDelta: number;
  slices: Record<CategoryKey, number>;
  sliceSum: number;
}

function prepareTrendBars(points: TrendPoint[], mode: "total" | "delta"): PreparedBar[] {
  return points.map((pt, idx) => {
    const curTotal =
      CATS.reduce((sum, c) => sum + (Number(pt[c.key]) || 0), 0) || pt.total || pt.prompt || 0;
    if (mode === "total" || idx === 0) {
      const slices = {
        system: Math.max(0, Number(pt.system) || 0),
        tools: Math.max(0, Number(pt.tools) || 0),
        user: Math.max(0, Number(pt.user) || 0),
        inject: Math.max(0, Number(pt.inject) || 0),
        assistant: Math.max(0, Number(pt.assistant) || 0),
        tool: Math.max(0, Number(pt.tool) || 0)
      };
      const sliceSum = CATS.reduce((s, c) => s + slices[c.key], 0) || curTotal;
      return { point: pt, total: curTotal, netDelta: curTotal, slices, sliceSum };
    }

    const prev = points[idx - 1];
    const prevTotal =
      CATS.reduce((sum, c) => sum + (Number(prev[c.key]) || 0), 0) || prev.total || prev.prompt || 0;
    const slices = {
      system: Math.max(0, (Number(pt.system) || 0) - (Number(prev.system) || 0)),
      tools: Math.max(0, (Number(pt.tools) || 0) - (Number(prev.tools) || 0)),
      user: Math.max(0, (Number(pt.user) || 0) - (Number(prev.user) || 0)),
      inject: Math.max(0, (Number(pt.inject) || 0) - (Number(prev.inject) || 0)),
      assistant: Math.max(0, (Number(pt.assistant) || 0) - (Number(prev.assistant) || 0)),
      tool: Math.max(0, (Number(pt.tool) || 0) - (Number(prev.tool) || 0))
    };
    const sliceSum = CATS.reduce((s, c) => s + slices[c.key], 0);
    return {
      point: pt,
      total: curTotal,
      netDelta: curTotal - prevTotal,
      slices,
      sliceSum
    };
  });
}

function updateTrendDetailBar(detailEl: HTMLElement, bar: PreparedBar) {
  const top = el("div", "wb-trend-detail-top");
  const titleWrap = el("span", "wb-trend-detail-title");
  titleWrap.append(
    el("strong", "", `第 ${bar.point.turn} 轮 · 步骤 ${bar.point.step}`),
    el("span", "wb-trend-detail-time", formatClockTime(bar.point.time))
  );

  const summary = el("span", "wb-trend-detail-summary");
  if (trendMode === "total") {
    summary.append(
      el("span", "", "上下文总量"),
      el("strong", "", compact(bar.total))
    );
    if (bar.point.output > 0) {
      summary.append(el("span", "wb-trend-detail-time", `输出 ${compact(bar.point.output)}`));
    }
  } else {
    const cls = bar.netDelta > 0 ? "wb-delta-pos" : bar.netDelta < 0 ? "wb-delta-neg" : "";
    summary.append(
      el("span", "", "单步净变化"),
      el("strong", cls, signedCompact(bar.netDelta)),
      el("span", "wb-trend-detail-time", `当前总量 ${compact(bar.total)}`)
    );
  }
  top.append(titleWrap, summary);

  const catsRow = el("div", "wb-trend-detail-cats");
  for (const cat of CATS) {
    const val = bar.slices[cat.key];
    const cell = el("span", `wb-trend-cat-cell${val === 0 ? " is-zero" : ""}`);
    const dot = el("i", "wb-swatch");
    dot.style.background = cat.color;
    cell.append(
      dot,
      el("span", "", cat.short),
      el("strong", "", trendMode === "delta" && val > 0 ? `+${compact(val)}` : compact(val))
    );
    catsRow.append(cell);
  }

  detailEl.replaceChildren(top, catsRow);
}

function renderTrendSection() {
  trendHostEl.replaceChildren();
  if (!doc) return;

  const card = el("section", "wb-card");
  const head = el("div", "wb-card-head");
  const title = el("h2", "wb-card-title");
  title.append(
    icon("trend", 15),
    el("span", "", "上下文演进趋势"),
    el("span", "wb-card-sub", doc.trend.length ? `· 共 ${doc.trend.length} 步` : "")
  );

  const toggle = el("div", "wb-pill-toggle");
  for (const [mode, label] of [
    ["total", "总量"],
    ["delta", "单步增量"]
  ] as const) {
    const btn = el("button", trendMode === mode ? "is-active" : "", label);
    btn.type = "button";
    onClick(btn, () => {
      if (trendMode === mode) return;
      trendMode = mode;
      renderTrendSection();
    });
    toggle.append(btn);
  }
  head.append(title, toggle);
  card.append(head);

  if (!doc.trend.length) {
    const empty = el("div", "wb-empty-state");
    empty.append(
      el("strong", "", "暂无上下文演进数据"),
      el("p", "", "会话产生步骤后，每一步的上下文窗口构成与增量变化将在此展示。")
    );
    card.append(empty);
    trendHostEl.append(card);
    return;
  }

  const bars = prepareTrendBars(doc.trend, trendMode);
  const maxMagnitude = Math.max(
    1,
    ...bars.map(b => (trendMode === "total" ? b.sliceSum : Math.max(b.sliceSum, Math.abs(b.netDelta))))
  );

  if (activeTrendIndex < 0 || activeTrendIndex >= bars.length) {
    activeTrendIndex = bars.length - 1;
  }

  const stage = el("div", "wb-trend-stage");
  const scroll = el("div", "wb-trend-scroll");
  const detailEl = el("div", "wb-trend-detail");

  const labelStep = bars.length > 42 ? Math.ceil(bars.length / 18) : bars.length > 22 ? 2 : 1;
  const colNodes: HTMLButtonElement[] = [];

  const selectIndex = (idx: number) => {
    activeTrendIndex = idx;
    colNodes.forEach((node, i) => node.classList.toggle("is-active", i === idx));
    updateTrendDetailBar(detailEl, bars[idx]);
  };

  bars.forEach((bar, idx) => {
    const col = el("button", `wb-trend-col${idx === activeTrendIndex ? " is-active" : ""}`);
    col.type = "button";

    const barWrap = el("div", "wb-trend-bar-wrap");
    const magnitude = trendMode === "total" ? bar.sliceSum : Math.max(bar.sliceSum, Math.abs(bar.netDelta));
    const pxHeight = magnitude > 0 ? Math.max(5, Math.round((magnitude / maxMagnitude) * 136)) : 4;

    const stack = el(
      "div",
      `wb-trend-stack${trendMode === "delta" && bar.sliceSum === 0 && bar.netDelta < 0 ? " is-negative" : ""}`
    );
    stack.style.height = `${pxHeight}px`;

    if (bar.sliceSum > 0) {
      for (const cat of CATS) {
        const v = bar.slices[cat.key];
        if (v <= 0) continue;
        const seg = el("span");
        seg.style.background = cat.color;
        seg.style.height = `${(v / bar.sliceSum) * 100}%`;
        stack.append(seg);
      }
    }

    barWrap.append(stack);
    const showTick = idx === 0 || idx === bars.length - 1 || idx % labelStep === 0;
    const tick = el("span", "wb-trend-tick", showTick ? `${bar.point.turn}.${bar.point.step}` : "");
    col.append(barWrap, tick);

    col.addEventListener("mouseenter", () => selectIndex(idx));
    col.addEventListener("focus", () => selectIndex(idx));
    col.addEventListener("click", () => selectIndex(idx));
    colNodes.push(col);
    scroll.append(col);
  });

  updateTrendDetailBar(detailEl, bars[activeTrendIndex]);
  stage.append(scroll);
  card.append(stage, detailEl);
  trendHostEl.append(card);

  requestAnimationFrame(() => {
    if (scroll.scrollWidth > scroll.clientWidth) {
      scroll.scrollLeft = scroll.scrollWidth;
    }
  });
}

/* ==================== 底部多维检视区（局部刷新零跳动） ==================== */

function buildBrowserTabBody(currentDoc: Document): HTMLElement {
  const wrap = el("div");

  const catCounts: Record<string, number> = { all: currentDoc.browser.length };
  for (const row of currentDoc.browser) {
    catCounts[row.cat] = (catCounts[row.cat] ?? 0) + 1;
  }

  const chips = el("div", "wb-filter-chips");
  const filterDefs: Array<{ id: string; label: string; color?: string }> = [
    { id: "all", label: "全部" },
    ...CATS.map(c => ({ id: c.key, label: c.label, color: c.color }))
  ];

  for (const def of filterDefs) {
    const count = catCounts[def.id] ?? 0;
    const chip = el("button", `wb-chip${catFilter === def.id ? " is-active" : ""}`);
    chip.type = "button";
    if (def.color) {
      const dot = el("i", "wb-swatch");
      dot.style.background = def.color;
      chip.append(dot);
    }
    chip.append(
      el("span", "", def.label),
      el("span", "wb-chip-count", String(count))
    );
    onClick(chip, () => {
      catFilter = def.id;
      browserLimit = 100;
      renderInspectorSection();
    });
    chips.append(chip);
  }
  wrap.append(chips);

  const filtered = currentDoc.browser.filter(
    row => catFilter === "all" || row.cat === catFilter
  );

  if (!filtered.length) {
    const empty = el("div", "wb-empty-state");
    empty.append(
      el("strong", "", "当前分类下暂无明细条目"),
      el("p", "", "切换上方分类胶囊可查看系统提示词、工具定义、对话消息或工具执行结果。")
    );
    wrap.append(empty);
    return wrap;
  }

  const list = el("div", "wb-browser-list");
  const slice = filtered.slice(-browserLimit);

  for (const row of slice) {
    const details = el("details", "wb-browser-item");
    const summary = el("summary", "wb-browser-summary");
    const cat = CATS.find(c => c.key === row.cat);

    const catBadge = el("span", "wb-cat-badge");
    const dot = el("i", "wb-swatch");
    dot.style.background = cat?.color || "var(--muted)";
    catBadge.append(dot, el("span", "", cat?.label || row.cat));

    summary.append(
      icon("chevron", 13, "wb-chevron"),
      el("span", "wb-seq-tag", `#${row.seq}`),
      catBadge
    );

    if (row.tool) {
      const toolBadge = el("span", "wb-tool-badge", row.tool);
      toolBadge.title = row.tool;
      summary.append(toolBadge);
    }

    const preview = (row.text || "").replace(/\s+/g, " ").trim();
    summary.append(
      el("span", "wb-snippet", preview ? preview.slice(0, 120) : "（无文本载荷）")
    );

    const meta = el("span", "wb-row-meta");
    if (row.time) meta.append(el("span", "wb-session-time", formatClockTime(row.time)));
    meta.append(el("span", "wb-tok-pill", compact(row.tokens)));
    summary.append(meta);

    const codePanel = el("div", "wb-code-panel");
    const toolbar = el("div", "wb-code-toolbar");
    const copyBtn = el("button", "wb-mini-copy");
    copyBtn.type = "button";
    copyBtn.append(icon("copy", 11), el("span", "", "复制内容"));
    onClick(copyBtn, async () => {
      const ok = await copyText(row.text || "");
      if (!ok) return;
      copyBtn.replaceChildren(icon("check", 11), el("span", "", "已复制"));
      setTimeout(() => {
        copyBtn.replaceChildren(icon("copy", 11), el("span", "", "复制内容"));
      }, 1400);
    });
    toolbar.append(
      el("span", "", `序号 #${row.seq}${row.tool ? ` · 工具 ${row.tool}` : ""} · ${compact(row.tokens)} Tokens`),
      copyBtn
    );

    const pre = el("pre", "wb-code-pre", row.text || "（无文本内容）");
    codePanel.append(toolbar, pre);
    details.append(summary, codePanel);
    list.append(details);
  }

  wrap.append(list);

  if (filtered.length > slice.length) {
    const moreBtn = el(
      "button",
      "wb-more-btn",
      `显示更早条目（当前展示最近 ${slice.length} / ${filtered.length} 条）`
    );
    moreBtn.type = "button";
    onClick(moreBtn, () => {
      browserLimit += 150;
      renderInspectorSection();
    });
    wrap.append(moreBtn);
  }
  return wrap;
}

function buildEventsTabBody(currentDoc: Document): HTMLElement {
  if (!currentDoc.events.length) {
    const empty = el("div", "wb-empty-state");
    empty.append(
      el("strong", "", "暂无上下文生命周期事件"),
      el("p", "", "当会话触发上下文压缩、历史剪枝、动态内容注入或模型切换时，将按时间轴记录在此。")
    );
    return empty;
  }

  const list = el("div", "wb-timeline");
  for (const ev of currentDoc.events.slice(-80)) {
    const row = el("div", "wb-event-item");
    const dot = el("span", "wb-event-dot");
    if (ev.kind === "compaction") dot.style.background = "var(--status-warn)";
    else if (ev.kind === "prune") dot.style.background = "var(--brand-dsh)";

    const main = el("div", "wb-event-main");
    const kindCls =
      ev.kind === "compaction" ? " is-compaction" : ev.kind === "prune" ? " is-prune" : "";
    main.append(
      el("span", `wb-event-kind${kindCls}`, KIND_LABELS[ev.kind] || ev.kind),
      el("span", "wb-event-name", ev.name || KIND_LABELS[ev.kind] || ev.kind)
    );
    if (ev.detail) {
      main.append(el("span", "wb-event-detail", ev.detail));
    }

    const right = el("div", "wb-event-right");
    right.append(
      el("span", "wb-seq-tag", `#${ev.seq}`),
      el("span", "", formatClockTime(ev.time)),
      el("span", "wb-tok-pill", compact(ev.tokens))
    );

    row.append(dot, main, right);
    list.append(row);
  }
  return list;
}

function buildFilesTabBody(currentDoc: Document): HTMLElement {
  if (!currentDoc.files.length) {
    const empty = el("div", "wb-empty-state");
    empty.append(
      el("strong", "", "暂无文件读写与搜索活动"),
      el("p", "", "会话期间涉及的代码文件读取、修改与检索记录将汇总在此。")
    );
    return empty;
  }

  const list = el("div", "wb-files-list");
  for (const file of currentDoc.files.slice(0, 60)) {
    const row = el("div", "wb-file-row");

    const left = el("div", "wb-file-left");
    const fileIcon = el("span", "wb-file-icon");
    fileIcon.append(icon("file", 14));
    const textWrap = el("div", "wb-file-text");
    const name = el("span", "wb-file-name", basename(file.path) || file.path);
    const fullPath = el("span", "wb-file-path", file.path);
    fullPath.title = file.path;
    textWrap.append(name, fullPath);
    left.append(fileIcon, textWrap);

    const right = el("div", "wb-file-right");
    const ops: ReadonlyArray<[string, number]> = [
      ["读", file.reads],
      ["写", file.writes],
      ["搜索", file.searches]
    ];
    for (const [label, count] of ops) {
      if (count <= 0) continue;
      const pill = el("span", "wb-op-pill");
      pill.append(el("span", "", `${label} `), el("strong", "", String(count)));
      right.append(pill);
    }

    if (file.added > 0) {
      right.append(el("span", "wb-diff-add", `+${file.added}`));
    }
    if (file.removed > 0) {
      right.append(el("span", "wb-diff-del", `-${file.removed}`));
    }
    if (file.lastTime) {
      right.append(el("span", "wb-session-time", formatClockTime(file.lastTime)));
    }

    row.append(left, right);
    list.append(row);
  }
  return list;
}

function buildAgentsTabBody(currentDoc: Document): HTMLElement {
  if (!currentDoc.agents.length) {
    const empty = el("div", "wb-empty-state");
    empty.append(
      el("strong", "", "暂无 Agent 节点信息"),
      el("p", "", "主会话及派发的子 Agent 上下文窗口占用会展示在此。")
    );
    return empty;
  }

  const wrap = el("div");
  const grid = el("div", "wb-agents-grid");

  for (const ag of currentDoc.agents) {
    const isPrimary = ag.role === "current";
    const pct = resolvePercent(undefined, ag.promptTokens, ag.contextWindow) ?? 0;
    const card = el("div", `wb-agent-card${isPrimary ? " is-primary" : ""}`);

    card.append(buildRing(pct, 46, 3.8, ag.contextWindow ? "" : undefined));

    const info = el("div", "wb-agent-info");
    const top = el("div", "wb-agent-top");
    const name = el("span", "wb-agent-name", ag.name || ag.id);
    name.title = `${ag.name} (${ag.id})`;
    const roleText = isPrimary ? "主会话" : ag.role || "子 Agent";
    top.append(name, el("span", "wb-role-pill", roleText));

    const meta = el(
      "span",
      "wb-agent-meta",
      ag.contextWindow
        ? `${compact(ag.promptTokens)} / ${compact(ag.contextWindow)} Tokens`
        : `${compact(ag.promptTokens)} Prompt Tokens`
    );
    info.append(top, meta);
    card.append(info);
    grid.append(card);
  }

  wrap.append(grid);
  if (currentDoc.agents.length === 1) {
    wrap.append(
      el(
        "div",
        "wb-hint-note",
        "当前仅主会话独立运行；当会话委派子 Agent 协同执行任务时，所有子节点的上下文占用将自动并列展示。"
      )
    );
  }
  return wrap;
}

function renderInspectorSection() {
  inspectorHostEl.replaceChildren();
  if (!doc) return;

  const card = el("section", "wb-card");
  const tabsHead = el("div", "wb-tabs-head");
  const tabList = el("div", "wb-tab-list");

  const tabs: ReadonlyArray<{
    id: InspectorTab;
    label: string;
    iconName: keyof typeof ICONS;
    count: number;
  }> = [
    { id: "browser", label: "上下文明细", iconName: "browser", count: doc.browser.length },
    { id: "events", label: "上下文事件", iconName: "timeline", count: doc.events.length },
    { id: "files", label: "文件活动", iconName: "file", count: doc.files.length },
    { id: "agents", label: "Agent 协作网络", iconName: "network", count: doc.agents.length }
  ];

  for (const t of tabs) {
    const btn = el("button", `wb-tab-btn${activeTab === t.id ? " is-active" : ""}`);
    btn.type = "button";
    btn.append(
      icon(t.iconName, 14),
      el("span", "", t.label),
      el("span", "wb-tab-count", String(t.count))
    );
    onClick(btn, () => {
      if (activeTab === t.id) return;
      activeTab = t.id;
      renderInspectorSection();
    });
    tabList.append(btn);
  }

  const subHint = el(
    "span",
    "wb-card-sub",
    activeTab === "browser"
      ? "点击任意条目展开完整载荷"
      : activeTab === "events"
        ? "压缩 · 剪枝 · 注入 · 切换记录"
        : activeTab === "files"
          ? "工作区文件读写与行增删汇总"
          : "多 Agent 上下文窗口拓扑"
  );
  tabsHead.append(tabList, subHint);

  let body: HTMLElement;
  if (activeTab === "browser") body = buildBrowserTabBody(doc);
  else if (activeTab === "events") body = buildEventsTabBody(doc);
  else if (activeTab === "files") body = buildFilesTabBody(doc);
  else body = buildAgentsTabBody(doc);

  card.append(tabsHead, body);
  inspectorHostEl.append(card);
}

/* ==================== 右侧画布总渲染 ==================== */

function renderMainCanvas(scrollToTop = false) {
  mainEl.replaceChildren();

  if (errorMsg) {
    const alert = el("div", "wb-alert");
    alert.append(el("span", "", `加载异常：${errorMsg}`));
    mainEl.append(alert);
  }

  if (!doc) {
    const empty = el("div", "wb-empty-state is-canvas");
    const icoWrap = el("span", "wb-empty-icon");
    icoWrap.append(icon("workbench", 18));
    empty.append(
      icoWrap,
      el("strong", "", docLoading || listLoading ? "正在载入会话上下文…" : "选择一条会话开始分析"),
      el(
        "p",
        "",
        docLoading || listLoading
          ? "正在解析上下文构成、演进趋势与工具活动明细"
          : "从左侧导航栏选择 DSH 或 Grok 会话，检视实时上下文窗口构成、演进趋势、事件时间轴与文件读写活动。"
      )
    );
    mainEl.append(empty);
    return;
  }

  const bento = el("div", "wb-bento");
  bento.append(buildContextCompositionCard(doc), buildStatsAndTimingCard(doc));

  renderTrendSection();
  renderInspectorSection();

  const body = el("div", "wb-body");
  body.append(bento, trendHostEl, inspectorHostEl);

  mainEl.append(buildStickyHeader(doc), body);
  if (scrollToTop) {
    mainEl.scrollTop = 0;
  }
}

/* ==================== 启动入口与事件监听 ==================== */

async function bootstrap() {
  mountShell();
  renderSidebarFiltersAndList();
  renderMainCanvas();

  void syncThemeFromBackend();

  listen<DashboardSnapshot | null>("dashboard-updated", event => {
    const payload = event.payload;
    if (payload && typeof payload === "object" && (payload.settings?.theme || payload.theme)) {
      applyTheme(payload.settings?.theme ?? payload.theme);
    }
  }).catch(caught => {
    console.warn("[workbench] listen dashboard-updated failed", caught);
  });

  listen("workbench-opened", () => {
    setWorkbenchPaused(false);
    ensureInitialLoad();
  }).catch(caught => {
    console.warn("[workbench] listen workbench-opened failed", caught);
  });

  listen("workbench-hidden", () => {
    setWorkbenchPaused(true);
  }).catch(caught => {
    console.warn("[workbench] listen workbench-hidden failed", caught);
  });

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      setWorkbenchPaused(true);
    } else {
      setWorkbenchPaused(false);
      ensureInitialLoad();
    }
  });

  const visible = await getCurrentWindow()
    .isVisible()
    .catch(() => !document.hidden);
  setWorkbenchPaused(!visible);
  if (visible) {
    ensureInitialLoad();
  }
}

void bootstrap();
