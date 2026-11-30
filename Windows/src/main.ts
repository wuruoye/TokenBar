import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { compact, cost, locator, sessionsFor, sourceFor, throughput, tokenTotal, mergedSnapshot, sessionKey, sessionCost, requestCost, todayCost,
  remainingPercent, weeklyPacing, quotaPaceComparison, cachePercentage, displayedBuckets, sessionModelDetails, requestModelDetails, currentRemotes, formatTPS, firstTokenTime, formatFirstTokenTime,
  occupancyLabel, occupancyParts, occupancyPercent, occupancyWindowParts, durationLabel, contextStats, timingStats, occupancyTrend, agentNetwork,
  type ContextOccupancy, type Dashboard, type Day, type Platform, type QuotaWindow, type Request, type Session, type Settings, type Tokens, type Totals } from "./model";
import "./style.css";

const app = document.querySelector<HTMLDivElement>("#app")!;
let data: Dashboard | undefined;
let platform: Platform = "codex";
let view: "dashboard" | "settings" | "session" = "dashboard";
let selectedSession: string | undefined;
let chartDays = 30;
let pinned = false;
let settingsDirty = false;
let allDevices = true;
const names: Record<Platform, string> = { codex: "Codex", claude: "Claude", grok: "Grok", antigravity: "Antigravity" };

function el<K extends keyof HTMLElementTagNameMap>(tag: K, className = "", text?: string): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}
function button(label: string, action: () => unknown, className = ""): HTMLButtonElement {
  const node = el("button", className, label);
  node.type = "button";
  node.addEventListener("click", () => Promise.resolve().then(action).catch(notify));
  return node;
}
function modelDetails(lines: string[], className = "model-details muted small"): HTMLElement {
  const node = el("div", className);
  for (const line of lines) node.append(el("div", "", line));
  return node;
}
function notify(error: unknown) {
  document.querySelector(".toast")?.remove();
  const toast = el("div", "toast", String(error));
  toast.setAttribute("role", "status");
  document.body.append(toast);
  setTimeout(() => toast.remove(), 4500);
}
async function copy(text: string) {
  await invoke("copy_text", { text });
  notify("已复制");
}
function dateTime(ms?: number): string {
  return ms ? new Date(ms).toLocaleString("zh-CN", { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit" }) : "时间未知";
}
function age(ms?: number): string {
  if (!ms) return "等待数据";
  const minutes = Math.max(0, Math.floor((Date.now() - ms) / 60000));
  return minutes < 1 ? "刚刚更新" : minutes < 60 ? minutes + " 分钟前更新" : dateTime(ms) + " 更新";
}
function tokenRows(tokens: Tokens): HTMLElement {
  const row = el("div", "token-rows");
  for (const [key, label] of [["input", "输入"], ["output", "输出"], ["cacheRead", "缓存读取"], ["cacheWrite", "缓存写入"], ["reasoning", "推理"]] as const) {
    const item = el("div");
    item.append(el("span", "muted", label), el("strong", "", compact(tokens[key])));
    row.append(item);
  }
  return row;
}
function sectionTitle(title: string, aside?: HTMLElement): HTMLElement {
  const node = el("div", "section-title");
  node.append(el("h2", "", title));
  if (aside) node.append(aside);
  return node;
}
function header(): HTMLElement {
  const node = el("header", "titlebar");
  const brand = el("div", "brand");
  brand.append(el("span", "brand-mark", "T"), el("strong", "", "TokenBar"), el("span", "platform-label", "WINDOWS"));
  brand.addEventListener("mousedown", event => { if (event.button === 0) void getCurrentWindow().startDragging(); });
  const actions = el("div", "actions");
  const pin = button(pinned ? "●" : "○", async () => {
    await invoke("set_pinned", { pinned: !pinned });
    pinned = !pinned; document.querySelector("header")?.replaceWith(header());
  }, pinned ? "icon active" : "icon");
  pin.title = pinned ? "取消固定窗口" : "固定窗口";
  pin.setAttribute("aria-label", pin.title);
  const companionBtn = button("◈", () => invoke("toggle_companion"), "icon");
  companionBtn.title = "桌面任务悬浮窗"; companionBtn.setAttribute("aria-label", "桌面任务悬浮窗");
  const workbench = button("▣", () => invoke("open_workbench"), "icon");
  workbench.title = "上下文工作台"; workbench.setAttribute("aria-label", "上下文工作台");
  const settings = button("⚙", () => { view = "settings"; settingsDirty = false; render(); }, "icon");
  settings.title = "设置"; settings.setAttribute("aria-label", "设置");
  const close = button("×", () => getCurrentWindow().hide(), "icon");
  close.title = "收起到托盘"; close.setAttribute("aria-label", close.title);
  actions.append(companionBtn, workbench, pin, settings, close);
  node.append(brand, actions);
  return node;
}

function resetText(timestamp?: number): string {
  if (!timestamp) return "Reset time unavailable";
  const minutes = Math.max(0, Math.ceil((timestamp - Date.now()) / 60000));
  if (!minutes) return "Waiting for reset update";
  const hours = Math.floor(minutes / 60), days = Math.floor(hours / 24);
  return "resets in " + (days ? days + "d " + hours % 24 + "h" : hours ? hours + "h " + minutes % 60 + "m" : minutes + "m");
}
function quotaRow(label: string, window: QuotaWindow, measuredAt = Date.now()): HTMLElement {
  const row = el("div", "quota-row");
  const line = el("div", "quota-label");
  const caption = el("span"); caption.append(el("strong", "", label));
  const pacing = label === "Weekly" && (window.resetsAtMs ?? 0) > Date.now() ? weeklyPacing(window, measuredAt, data?.settings.usesWeekdayWeeklyPacing ?? false) : undefined;
  if (pacing) caption.append(el("span", "muted", " · " + resetText(window.resetsAtMs)));
  line.append(caption, el("strong", "", remainingPercent(window).toFixed(0) + "% left"));
  const tint = remainingPercent(window) < 10 ? " critical-fill" : remainingPercent(window) < 20 ? " warning-fill" : "";
  const track = el("div", pacing ? "track segmented-quota" : "track");
  if (pacing) {
    for (let i = 0; i < pacing.segments; i++) {
      const segment = el("span", "quota-segment");
      const fill = el("span", "fill" + tint);
      fill.style.width = Math.max(0, Math.min(100, pacing.actual * pacing.segments - i * 100)) + "%";
      segment.append(fill); track.append(segment);
    }
    const marker = el("span", "pace-marker");
    marker.style.left = "clamp(1px, " + pacing.expected + "%, calc(100% - 1px))"; track.append(marker);
  } else {
    const fill = el("div", "fill" + tint);
    fill.style.width = remainingPercent(window) + "%"; track.append(fill);
  }
  track.setAttribute("role", "progressbar");
  track.setAttribute("aria-label", label + (pacing ? "已用额度" : "剩余额度"));
  track.setAttribute("aria-valuenow", String(pacing ? pacing.actual : remainingPercent(window)));
  track.setAttribute("aria-valuemin", "0"); track.setAttribute("aria-valuemax", "100");
  row.append(line, track);
  if (pacing) {
    const pace = el("div", "pace-caption muted");
    const comparison = quotaPaceComparison(pacing.delta);
    pace.append(el("span", "", (pacing.weekdaysOnly ? "Workday " : "Day ") + pacing.day + "/" + pacing.segments + " · " + pacing.actual.toFixed(0) + "% used"),
      el("span", "", pacing.expected.toFixed(0) + "% expected · "),
      el("span", comparison.className, comparison.text));
    row.append(pace);
  } else row.append(el("div", "quota-reset muted", resetText(window.resetsAtMs)));
  return row;
}
function totalLabel(tokens: Tokens): HTMLElement {
  const label = el("div", "total-label");
  label.append(el("strong", "", compact(tokenTotal(tokens))), el("span", "muted", " tokens"));
  return label;
}
function occupancyRing(context: ContextOccupancy, size: number): HTMLElement {
  const wrap = el("span", "occupancy-ring");
  wrap.style.width = size + "px";
  wrap.style.height = size + "px";
  const percent = occupancyPercent(context) ?? 0;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 36 36");
  svg.setAttribute("aria-hidden", "true");
  const track = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  track.setAttribute("cx", "18"); track.setAttribute("cy", "18"); track.setAttribute("r", "15.5");
  track.setAttribute("fill", "none"); track.setAttribute("pathLength", "100"); track.classList.add("occupancy-track");
  const fill = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  fill.setAttribute("cx", "18"); fill.setAttribute("cy", "18"); fill.setAttribute("r", "15.5");
  fill.setAttribute("fill", "none"); fill.setAttribute("pathLength", "100"); fill.classList.add("occupancy-fill");
  fill.setAttribute("stroke-dasharray", percent + " " + (100 - percent));
  svg.append(track, fill); wrap.append(svg); return wrap;
}
function occupancyMeter(context: ContextOccupancy | undefined, compactRow = false): HTMLElement | undefined {
  const label = occupancyLabel(context);
  if (!context || !label) return undefined;
  const node = el("div", compactRow ? "occupancy occupancy-compact" : "occupancy occupancy-detail");
  node.append(occupancyRing(context, compactRow ? 16 : 56));
  const percent = occupancyPercent(context);
  if (compactRow) {
    node.append(el("span", "", percent != null ? Math.round(percent) + "%" : compact(context.promptTokens)));
    node.title = label;
    return node;
  }
  const copy = el("div", "occupancy-copy");
  copy.append(el("strong", "", percent != null ? Math.round(percent) + "%" : compact(context.promptTokens)));
  copy.append(el("span", "muted small", percent != null ? label.replace(/ · \d+%$/, "") : "已用 prompt"));
  node.append(copy);
  const parts = occupancyParts(context);
  if (!compactRow && parts.length) {
    const bar = el("div", "occupancy-stack");
    const total = Math.max(1, parts.reduce((sum, part) => sum + part.value, 0));
    for (const part of parts) {
      const slice = el("span", "occupancy-" + part.id);
      slice.style.width = part.value / total * 100 + "%";
      slice.title = part.label + " " + compact(part.value);
      bar.append(slice);
    }
    const legend = el("div", "occupancy-legend muted small");
    for (const part of parts) legend.append(el("span", "", part.label + " " + compact(part.value)));
    node.append(bar, legend);
  }
  return node;
}
function contextCard(title: string, body: HTMLElement): HTMLElement {
  const card = el("section", "card context-card");
  card.append(sectionTitle(title), body);
  return card;
}
function statGrid(items: Array<[string, string, string?]>): HTMLElement {
  const grid = el("div", "context-stats");
  for (const [label, value, title] of items) {
    const cell = el("div", "context-stat");
    if (title) cell.title = title;
    cell.append(el("span", "muted", label), el("strong", "", value));
    grid.append(cell);
  }
  return grid;
}
function shareBar(parts: Array<{ id: string; label: string; value: number }>, className: string): HTMLElement {
  const wrap = el("div", className);
  const total = Math.max(1, parts.reduce((sum, part) => sum + part.value, 0));
  const bar = el("div", "occupancy-stack");
  const legend = el("div", "occupancy-legend muted small");
  for (const part of parts) {
    if (!part.value) continue;
    const slice = el("span", "occupancy-" + part.id);
    slice.style.width = part.value / total * 100 + "%";
    slice.title = part.label + " " + compact(part.value);
    bar.append(slice);
    legend.append(el("span", "", part.label + "  " + compact(part.value)));
  }
  wrap.append(bar, legend);
  return wrap;
}
function contextBoard(session: Session): HTMLElement {
  const board = el("div", "context-board");
  const current = el("div", "occupancy occupancy-detail");
  if (session.context) {
    current.append(occupancyRing(session.context, 64));
    const copy = el("div", "occupancy-copy");
    const percent = occupancyPercent(session.context);
    copy.append(el("strong", "", percent != null ? Math.round(percent) + "%" : compact(session.context.promptTokens)));
    copy.append(el("span", "muted small", occupancyLabel(session.context)?.replace(/ · \d+%$/, "") || "已用 prompt"));
    copy.append(el("span", "muted small", percent != null ? "上下文已用" : "窗口未知，只显示已用 prompt"));
    current.append(copy);
    const windowParts = occupancyWindowParts(session.context);
    if (windowParts.length) current.append(shareBar(windowParts, "occupancy-window"));
  } else {
    current.append(el("p", "muted small", "这条会话的日志没有留下上下文窗口读数。"));
  }
  board.append(contextCard("当前上下文", current));

  const stats = contextStats(session);
  board.append(contextCard("上下文统计", statGrid([
    ["轮次", String(stats.turns)],
    ["缓存命中", stats.cacheHit],
    ["预估费用", sessionCost(session)],
    ["活跃时长", durationLabel(stats.durationMs)]
  ])));

  const billed = el("div");
  billed.append(stackedBar(session.tokens));
  const legend = el("div", "occupancy-legend muted small");
  for (const bucket of displayedBuckets(session.tokens)) {
    if (!bucket.value) continue;
    legend.append(el("span", "", bucket.label + "  " + compact(bucket.value)));
  }
  billed.append(legend, el("p", "muted small", "总用量 " + compact(tokenTotal(session.tokens)) + " · 输出含思考"));
  board.append(contextCard("Token 统计", billed));

  const timing = timingStats(session);
  const timingBody = el("div");
  if (timing.total > 0) {
    timingBody.append(shareBar([
      { id: "wait", label: "模型等待", value: timing.wait },
      { id: "gen", label: "模型生成", value: timing.gen },
      { id: "other", label: "其他开销", value: timing.other }
    ], "timing-share"));
    timingBody.append(statGrid([
      ["模型等待", durationLabel(timing.wait), "TTFT 合计"],
      ["模型生成", durationLabel(timing.gen)],
      ["其他开销", durationLabel(timing.other), "工具执行与空隙"],
      ["活跃时长", durationLabel(timing.total)]
    ]));
  } else timingBody.append(el("p", "muted small", "暂无耗时数据"));
  board.append(contextCard("耗时统计", timingBody));

  const trend = occupancyTrend(session);
  const trendBody = el("div");
  if (trend.length) {
    const max = Math.max(1, ...trend.map(point => occupancyPercent(point.context) ?? (point.context?.promptTokens ? 1 : 0)));
    const chart = el("div", "context-trend");
    const detail = el("div", "chart-detail muted small", "指向每一轮，查看当时窗口占用");
    for (const point of trend) {
      const percent = occupancyPercent(point.context);
      const height = percent != null ? percent : (point.context?.promptTokens ? 12 : 0);
      const bar = button("", () => inspect(point), "chart-column");
      bar.setAttribute("aria-label", "第 " + point.turn + " 轮，" + (occupancyLabel(point.context) || compact(point.tokens) + " tokens"));
      const fill = el("span", "bar");
      fill.style.height = Math.max(height ? 4 : 1, height / Math.max(100, max) * 72) + "px";
      bar.append(fill, el("span", "chart-date muted", String(point.turn)));
      bar.addEventListener("mouseenter", () => inspect(point));
      bar.addEventListener("focus", () => inspect(point));
      chart.append(bar);
    }
    function inspect(point: (typeof trend)[number]) {
      detail.replaceChildren(
        el("strong", "", "第 " + point.turn + " 轮 · " + (occupancyLabel(point.context) || compact(point.tokens) + " tokens")),
        el("span", "", point.prompt)
      );
    }
    trendBody.append(chart, detail);
  } else trendBody.append(el("p", "muted small", "还没有请求，趋势会在对话开始后出现"));
  board.append(contextCard("上下文趋势", trendBody));

  const agents = agentNetwork(session);
  const agentBody = el("div", "agent-network");
  if (agents.some(agent => agent.role === "subagent")) {
    for (const agent of agents) {
      const row = el("div", "agent-row");
      row.append(
        el("span", "badge", agent.role === "main" ? "当前" : "子 Agent"),
        el("strong", "", agent.name),
        el("span", "muted small", compact(agent.tokens) + " · " + agent.requests + " 次请求")
      );
      agentBody.append(row);
    }
  } else agentBody.append(el("p", "muted small", "还没有子 Agent。委派任务后，协作网络会列在这里。"));
  board.append(contextCard("Agent 网络", agentBody));
  board.append(el("p", "muted small context-note", "本地日志能还原占用、计费、耗时和子 Agent。系统提示词 / 工具定义 / 注入内容 / 压缩剪枝 / 文件活动，只有会话自己记下这些字段时才会出现。"));
  return board;
}
function stackedBar(tokens: Tokens): HTMLElement {
  const bar = el("div", "token-stack");
  const total = tokenTotal(tokens);
  for (const bucket of displayedBuckets(tokens)) {
    if (!bucket.value) continue;
    const part = el("span", "bucket-" + bucket.id);
    part.style.width = bucket.value / Math.max(1, total) * 100 + "%";
    part.title = bucket.label + " " + compact(bucket.value); bar.append(part);
  }
  return bar;
}
function totalsSection(title: string, totals: Totals, costText: string, detailed: boolean): HTMLElement {
  const section = el("section", "card totals-section");
  section.append(sectionTitle(title, totalLabel(totals.tokens)), stackedBar(totals.tokens));
  if (detailed) {
    const legend = el("div", "token-legend");
    const prices = totals.tokenCosts ? displayedBuckets(totals.tokenCosts) : [];
    for (const bucket of displayedBuckets(totals.tokens)) {
      const row = el("div", "legend-item");
      const caption = el("span", "muted");
      caption.append(el("i", "bucket-" + bucket.id), document.createTextNode(bucket.label));
      row.append(caption, el("strong", "", compact(bucket.value)));
      const price = prices.find(p => p.id === bucket.id);
      if (price) row.append(el("span", "cost tiny", cost(price.value)));
      legend.append(row);
    }
    section.append(legend);
  }
  const meta = el("div", "totals-meta");
  meta.append(el("span", "muted", "Cache " + cachePercentage(totals.tokens) + " · " + totals.sessionCount + " sessions · " + totals.requestCount + " turns"),
    el("strong", "cost", costText));
  section.append(meta);
  if (detailed) {
    const tps = formatTPS(totals.averageGenerationTokensPerSecond ?? undefined);
    const metrics = el("p", "muted small", (tps ? "Avg " + tps + " · " : "")
      + "平均首字 " + formatFirstTokenTime(totals.averageTimeToFirstTokenMs));
    metrics.title = "首字时间仅统计有记录的请求；缺少记录时显示 —。";
    section.append(metrics);
  }
  return section;
}
function dashboard(): HTMLElement {
  const main = el("main", "content dashboard");
  const tabs = el("nav", "provider-tabs"); tabs.setAttribute("aria-label", "平台");
  const platforms: Platform[] = ["codex", ...(data?.settings.showClaude ? ["claude" as const] : []), ...(data?.settings.showGrok ? ["grok" as const] : []), ...(data?.settings.showAntigravity ? ["antigravity" as const] : [])];
  for (const item of platforms) {
    const tab = button(names[item], () => { platform = item; render(); return invoke("set_active_platform", { platform: item }); }, item === platform ? "selected" : "");
    tab.setAttribute("aria-pressed", String(platform === item)); tabs.append(tab);
  }
  main.append(tabs);
  if (data?.settings.syncEnabled) {
    const devices = el("div", "device-scope");
    const selector = el("select");
    selector.setAttribute("aria-label", "统计设备");
    const count = data.snapshot ? currentRemotes(data.snapshot, data.remoteSnapshots).length : data.remoteSnapshots.length;
    for (const [value, label] of [["local", "本机"], ["all", "全部设备（" + (1 + count) + "）"]]) {
      const option = el("option", "", label); option.value = value; selector.append(option);
    }
    selector.value = allDevices ? "all" : "local";
    selector.addEventListener("change", () => { void invoke("set_sync_scope", {allDevices:selector.value === "all"}).catch(notify); });
    devices.append(selector, el("span", "muted small", data.syncStatus)); main.append(devices);
  }
  const quota = data?.quotas[platform];
  const quotaCard = el("section", "card");
  quotaCard.append(sectionTitle("Quota", el("span", "muted small", allDevices ? "本机账户" : "")));
  if (quota?.weekly) quotaCard.append(quotaRow("Weekly", quota.weekly, quota.updatedAtMs));
  if (quota?.session) quotaCard.append(quotaRow("5-hour", quota.session, quota.updatedAtMs));
  if (quota?.secondaryGroup && (quota.secondaryGroup.weekly || quota.secondaryGroup.session)) {
    const group = quota.secondaryGroup;
    const row = el("div", "secondary-quota-group");
    row.append(el("span", "muted", group.label));
    const metrics = el("span", "secondary-quota-metrics");
    const tips: string[] = [];
    if (group.weekly) {
      const item = el("span", "secondary-quota-item");
      item.append(el("span", "muted", "Weekly "), el("strong", "", remainingPercent(group.weekly).toFixed(0) + "% left"));
      metrics.append(item);
      tips.push("Weekly: " + Math.round(group.weekly.usedPercent) + "% used (" + resetText(group.weekly.resetsAtMs) + ")");
    }
    if (group.weekly && group.session) metrics.append(el("span", "muted", " · "));
    if (group.session) {
      const item = el("span", "secondary-quota-item");
      item.append(el("span", "muted", "5h "), el("strong", "", remainingPercent(group.session).toFixed(0) + "% left"));
      metrics.append(item);
      tips.push("5-hour: " + Math.round(group.session.usedPercent) + "% used (" + resetText(group.session.resetsAtMs) + ")");
    }
    row.title = group.label + " — " + tips.join(" · ");
    row.append(metrics);
    quotaCard.append(row);
  }
  if (quota?.availableResetCredits != null) {
    const credits = el("div", "reset-credits");
    credits.append(el("strong", "", "↻  Extra resets"), el("strong", "", quota.availableResetCredits + " available"));
    quotaCard.append(credits);
  }
  if (quota && (quota.session || quota.weekly) && quota.updatedAtMs > 0) {
    quotaCard.append(el("p", "muted small", "额度采样于 " + dateTime(quota.updatedAtMs)));
  }
  if (quota?.error) quotaCard.append(el("p", "notice", (quota.session || quota.weekly ? "显示上次结果 · " : "") + quota.error));
  else if (!quota?.session && !quota?.weekly) quotaCard.append(el("p", "muted", "正在读取额度…"));
  main.append(quotaCard);
  if (data?.error) main.append(el("p", "notice error", data.error + (data.snapshot ? " 当前显示上次统计。" : "")));
  const snapshot = visibleSnapshot();
  const source = sourceFor(snapshot, platform);
  if (!data?.snapshot) {
    const loading = el("section", "empty");
    loading.append(el("div", data?.refreshing ? "spinner" : ""), el("h2", "", data?.refreshing ? "正在读取本地活动" : "还没有统计数据"),
      el("p", "muted", "首次扫描可能需要一些时间。完成后会自动显示。"));
    main.append(loading); return main;
  }
  if (source) {
    main.append(totalsSection("Today", source.today, todayCost(source.today, sessionsFor(snapshot, platform), source.days.at(-1)?.date ?? ""), true));
    if (source.weeklySinceReset) {
      main.append(totalsSection("Since weekly reset", source.weeklySinceReset.totals, source.weeklySinceReset.totals.costUsd === 0 && tokenTotal(source.weeklySinceReset.totals.tokens) > 0 ? "—" : cost(source.weeklySinceReset.totals.costUsd), false));
    }
    main.append(activityChart(source.days));
  } else {
    main.append(el("section", "empty", "最近 30 天没有 " + names[platform] + " 的本地活动。"));
  }
  const sessions = sessionsFor(snapshot, platform);
  const recent = el("section", "card sessions");
  recent.append(sectionTitle("Recent Sessions", el("span", "muted small", (allDevices ? "设备最近快照 · " : "本机今日 · ") + sessions.length)));
  for (const session of sessions.slice(0, data.settings.recentLimit)) {
    const row = button("", () => { selectedSession = sessionKey(session); view = "session"; render(); }, "session-row");
    const title = el("div", "session-title", session.title || session.requests[0]?.promptPreview || session.id);
    const sub = el("div", "session-meta muted");
    const usage = el("span", "session-usage");
    const meter = occupancyMeter(session.context, true);
    if (meter) usage.append(meter);
    const price = el("span", "cost", sessionCost(session));
    price.title = price.textContent === "—" ? "费用未知" : "会话费用：" + price.textContent;
    usage.append(el("span", "", compact(tokenTotal(session.tokens))), price, el("span", "", "›"));
    sub.append(el("span", "", (session.deviceName || session.workspaceLabel || names[platform]) + " · " + dateTime(session.endedAtMs)),
      usage);
    row.append(title, modelDetails(sessionModelDetails(session), "session-models muted"), sub); recent.append(row);
  }
  if (!sessions.length) recent.append(el("p", "muted", "还没有会话记录。"));
  main.append(recent);
  if (platform === "codex") {
    const memory = data.snapshot.memoryUsage;
    if (memory || data.settings.memoryEnabled) {
      const card = el("section", "card");
      card.append(sectionTitle("Codex Memory", el("span", "muted small", "本机 · 最近 30 天")));
      if (memory) {
        const line = el("div", "weekly");
        line.append(el("span", "", "Phase 1  " + compact(memory.rangeTotals.phase1.total)),
          el("span", "", "Phase 2  " + compact(memory.rangeTotals.phase2.total)));
        card.append(line, el("p", "muted small", memory.observationCount + " 条观测 · " + (memory.lastMemoryReceivedAtMs ? dateTime(memory.lastMemoryReceivedAtMs) : "等待 Memory 指标")));
      }
      card.append(el("p", "muted small", data.memoryStatus)); main.append(card);
    }
  }
  const pricing = data.snapshot.pricingCatalog;
  if (platform !== "grok" && pricing) {
    const source = pricing.source === "openrouter" ? "本机价格表：OpenRouter" : "本机价格表：内置";
    const status = pricing.status === "update-failed" || pricing.status === "retry-wait" ? " · 更新暂不可用" : "";
    const updated = pricing.updatedAtMs ? " · " + dateTime(pricing.updatedAtMs) + " 更新" : "";
    main.append(el("p", "footnote", source + updated + status));
  }
  main.append(el("p", "footnote", platform === "grok" ? "费用来自 Grok 本地记录 · 请求内容仅在本机读取" : "按当前报价估算 · 无匹配报价时使用内置费率 · 请求内容仅在本机读取"));
  return main;
}

function activityChart(days: Day[]): HTMLElement {
  const card = el("section", "card");
  const toggle = el("div", "segmented");
  for (const range of [7, 30]) toggle.append(button(range + " 天", () => { chartDays = range; render(); }, range === chartDays ? "selected" : ""));
  const visible = days.slice(-chartDays);
  const total = visible.reduce((sum, day) => sum + tokenTotal(day.tokens), 0);
  const header = sectionTitle("Activity", el("strong", "range-total", compact(total) + " tokens"));
  header.insertBefore(toggle, header.lastChild); card.append(header);
  const max = Math.max(1, ...visible.map(d => tokenTotal(d.tokens)));
  const chart = el("div", "chart");
  const detail = el("div", "chart-detail muted small", "指向日期，查看模型用量");
  for (const [index, day] of visible.entries()) {
    const count = tokenTotal(day.tokens);
    const bar = button("", () => inspect(day), "chart-column");
    bar.setAttribute("aria-label", day.date + "，" + compact(count) + " tokens");
    const height = el("span", "bar"); height.style.height = Math.max(count ? 3 : 1, count / max * 67) + "px";
    bar.append(height, el("span", "chart-date muted", chartDays === 7 || index === 0 || index === visible.length - 1 ? day.date.slice(5) : ""));
    bar.addEventListener("mouseenter", () => inspect(day));
    bar.addEventListener("focus", () => inspect(day));
    chart.append(bar);
  }
  function inspect(day: Day) {
    detail.replaceChildren(el("strong", "", day.date + " · " + compact(tokenTotal(day.tokens)) + " tokens"));
    for (const model of day.models ?? []) detail.append(el("span", "", model.model + "  " + compact(tokenTotal(model.tokens))));
  }
  const meta = el("div", "totals-meta muted");
  meta.append(el("span", "", chartDays + " days · UTC"), el("span", "", visible.reduce((sum, d) => sum + d.requestCount, 0) + " turns · " + compact(total / Math.max(1, visible.length)) + "/day"));
  card.append(chart, detail, meta); return card;
}

function visibleSnapshot() {
  return data?.snapshot && allDevices && data.settings.syncEnabled
    ? mergedSnapshot(data.snapshot, data.remoteSnapshots) : data?.snapshot;
}
function sessionView(): HTMLElement {
  const main = el("main", "content");
  main.append(button("‹ 返回面板", () => { view = "dashboard"; render(); }, "back"));
  const session = sessionsFor(visibleSnapshot(), platform).find(s => sessionKey(s) === selectedSession);
  if (!session) { main.append(el("p", "notice", "该会话已不在当前统计中。")); return main; }
  main.append(el("h1", "detail-title", session.title || session.id),
    el("p", "muted small", names[platform] + " · " + dateTime(session.startedAtMs)), modelDetails(sessionModelDetails(session)));
  const actions = el("div", "detail-actions");
  actions.append(button("复制会话", () => copy(locator(session))));
  if (platform !== "grok" && !session.deviceId) actions.append(button(platform === "claude" ? "打开 Claude 会话列表" : platform === "antigravity" ? "在 Antigravity 中打开" : "在 Codex 中打开", () =>
    invoke("open_session", { platform, sessionId: session.id })));
  const costSummary = el("div", "session-cost-summary");
  costSummary.append(el("span", "muted small", "会话费用"), el("strong", "cost", sessionCost(session)));
  main.append(actions, costSummary, contextBoard(session));
  if (session.deviceId) main.append(el("p", "notice", "来自 " + session.deviceName + " · 远端会话只读，同步数据不包含提示词、输出和本地路径。"));
  if (platform === "grok") main.append(el("p", "muted small", "可在 Grok Build 中使用 --resume 和会话 ID 恢复。"));
  session.requests.forEach((request, index) => {
    const turn = el("details", "turn");
    const summary = el("summary", "turn-summary");
    const heading = el("div", "turn-heading");
    const name = el("span");
    name.append(el("strong", "", "Turn " + (index + 1)));
    const tierBadge = ({fast: "FAST", ultrafast: "ULTRA", mixed: "MIXED"} as Record<string, string>)[request.serviceTier];
    if (tierBadge) name.append(el("span", "badge", tierBadge));
    heading.append(name, el("strong", "cost", requestCost(request)));
    const tps = throughput(request);
    const occupancy = occupancyLabel(request.context);
    const metrics = el("div", "turn-metrics muted small", compact(tokenTotal(request.tokens)) + " tokens"
      + (occupancy ? " · 上下文 " + occupancy : "")
      + (tps ? " · " + (formatTPS(tps) ?? tps.toFixed(1) + " tok/s") : ""));
    summary.append(heading, metrics, modelDetails(requestModelDetails(request)), el("p", "preview", request.promptPreview || request.model));
    turn.append(summary);
    let loaded = false;
    turn.addEventListener("toggle", () => {
      if (turn.open && !loaded) {
        loaded = true;
        for (const physical of request.contributions?.length ? request.contributions : [request]) turn.append(requestRow(session, physical));
      }
    });
    main.append(turn);
  });
  return main;
}
function requestRow(session: Session, request: Request): HTMLElement {
  const row = el("div", "request");
  const meta = el("div", "request-meta");
  meta.append(el("span", "muted small", compact(tokenTotal(request.tokens)) + " tokens · 首字 " + formatFirstTokenTime(firstTokenTime(request))), el("strong", "cost small", requestCost(request)));
  row.append(el("strong", "small", (request.isSubagent ? request.agent || "Subagent" : "Main") + " · " + requestModelDetails(request).join("；")),
    meta, tokenRows(request.tokens));
  const actions = el("div", "detail-actions");
  actions.append(button("复制定位信息", () => copy(locator(session, request))));
  const details = el("div", "request-text");
  const load = button("查看完整请求", async () => {
    load.disabled = true; load.textContent = "正在读取…";
    try {
      const result = await invoke<{ prompt?: string; output?: string }>("request_detail", { platform: session.platform, sessionId: session.id, requestId: request.id });
      details.replaceChildren();
      for (const [title, text] of [["Prompt", result.prompt], ["Output", result.output]]) {
        const heading = sectionTitle(title!);
        if (text) heading.append(button("复制", () => copy(text), "small"));
        details.append(heading, el("pre", "", text || "本地记录中未提供此内容。"));
      }
      load.remove();
    } catch (error) { load.textContent = "重试"; load.disabled = false; throw error; }
  });
  if (!session.deviceId) actions.append(load);
  row.append(actions, details); return row;
}

function settingsView(): HTMLElement {
  const main = el("main", "content settings");
  main.append(button("‹ 返回面板", () => { view = "dashboard"; settingsDirty = false; render(); }, "back"),
    el("h1", "", "设置"));
  if (!data) return main;
  const settings = { ...data.settings };
  const form = el("form", "card");
  const controls = new Map<keyof Settings, HTMLInputElement | HTMLSelectElement>();
  function field(key: keyof Settings, label: string, kind: string, options?: Array<[string, string]>) {
    const row = el("label", "field");
    const title = el("span", "", label);
    let input: HTMLInputElement | HTMLSelectElement;
    if (kind === "select") {
      input = el("select");
      for (const [value, name] of options ?? []) {
        const option = el("option", "", name); option.value = value; input.append(option);
      }
      input.value = String(settings[key]);
    } else {
      input = el("input"); input.type = kind;
      if (kind === "checkbox") { input.checked = Boolean(settings[key]); row.classList.add("check-field"); }
      else input.value = String(settings[key]);
      if (kind === "text") { input.placeholder = "自动检测"; input.spellcheck = false; }
      if (key === "refreshSeconds") { input.min = "60"; input.max = "3600"; }
      if (key === "recentLimit") { input.min = "5"; input.max = "100"; }
    }
    input.name = key;
    input.addEventListener("input", () => { settingsDirty = true; });
    controls.set(key, input); row.append(title, input); form.append(row);
  }
  form.append(el("h2", "", "显示与刷新"));
  field("theme", "主题", "select", [["system", "跟随系统"], ["dark", "深色"], ["light", "浅色"]]);
  field("refreshSeconds", "后台刷新间隔（秒）", "number");
  field("usesWeekdayWeeklyPacing", "周额度按工作日计算（周末不推进预期用量）", "checkbox");
  field("recentLimit", "最近会话数量", "number");
  field("showClaude", "显示 Claude", "checkbox");
  field("showGrok", "显示 Grok", "checkbox");
  field("showAntigravity", "显示 Antigravity", "checkbox");
  field("autostart", "登录 Windows 后在托盘启动", "checkbox");
  form.append(el("h2", "", "任务栏常驻用量"));
  field("taskbarEnabled", "在任务栏显示用量", "checkbox");
  field("showCompanion", "显示桌面任务悬浮窗", "checkbox");
  field("notifyCacheExpiry", "Antigravity 大上下文缓存临期提醒", "checkbox");
  field("taskbarPlatform", "显示平台", "select", [["codex","Codex"],["claude","Claude"],["grok","Grok"],["antigravity","Antigravity"],["all","全部已显示的平台"]]);
  field("taskbarPosition", "优先位置", "select", [["right","靠近通知区域"],["left","任务栏左侧空位"]]);
  form.append(el("p", "muted small", "以透明背景和两行文字显示：上行是各平台的今日 Tokens，下行是周额度剩余。点击平台展开，再次点击收起。"));
  const taskbarStatus = el("p", "muted small", "正在检查任务栏…");
  form.append(taskbarStatus);
  void invoke<{ message: string }>("get_taskbar_status").then(status => {
    if (taskbarStatus.isConnected) taskbarStatus.textContent = status.message;
  }).catch(() => { if (taskbarStatus.isConnected) taskbarStatus.textContent = "任务栏状态暂时不可用"; });
  form.append(el("h2", "", "本地数据目录"));
  field("codexHome", "Codex 数据目录", "text");
  field("claudeHome", "Claude Code 数据目录", "text");
  field("grokHome", "Grok Build 数据目录", "text");
  field("antigravityHome", "Antigravity 数据目录", "text");
  field("codexBinary", "Codex 可执行文件（.exe）", "text");
  form.append(el("p", "muted small", "留空时读取客户端环境变量和当前用户目录。统计按 UTC 日期汇总。"));
  form.append(el("h2", "", "多设备同步"));
  field("syncEnabled", "同步脱敏后的活动统计", "checkbox");
  field("syncEndpoint", "HTTPS 服务地址", "text");
  field("syncDeviceName", "本机设备名称", "text");
  const tokenLabel = el("label", "field");
  const tokenInput = el("input"); tokenInput.type = "password";
  tokenInput.autocomplete = "new-password"; tokenInput.placeholder = "留空保留已保存的令牌";
  tokenInput.addEventListener("input", () => { settingsDirty = true; });
  tokenLabel.append(el("span", "", "设备访问令牌"), tokenInput); form.append(tokenLabel);
  form.append(el("p", "muted small", "开启后向指定服务上传脱敏统计并下载其他设备数据。会话标题、提示词、输出和本地路径不会上传。访问令牌由 Windows DPAPI 加密保存。"),
    el("p", "muted small", data.syncStatus));
  form.append(el("h2", "", "Codex Memory"));
  field("memoryEnabled", "接收本机 Memory 指标", "checkbox");
  form.append(el("p", "muted small", "接收地址：http://127.0.0.1:4318/v1/metrics。需要在 Codex 中配置 OTLP/HTTP JSON 指标导出；只记录启用后的 Memory 指标。"),
    el("p", "muted small", data.memoryStatus));
  const save = el("button", "primary", "保存设置"); save.type = "submit";
  form.append(save);
  form.addEventListener("submit", async event => {
    event.preventDefault(); save.disabled = true; save.textContent = "保存中…";
    try {
      for (const [key, control] of controls) {
        const value = control instanceof HTMLInputElement && control.type === "checkbox" ? control.checked
          : typeof settings[key] === "number" ? Number(control.value) : control.value.trim();
        Object.assign(settings, { [key]: value });
      }
      await invoke("save_settings", { settings, syncToken: tokenInput.value || null });
      tokenInput.value = "";
      settingsDirty = false; view = "dashboard"; render(); notify("设置已保存");
    } catch (error) { notify(error); save.disabled = false; save.textContent = "保存设置"; }
  });
  main.append(form);
  return main;
}
function footer(): HTMLElement {
  const footer = el("footer", "statusbar");
  const status = el("span", "muted small", data?.refreshing ? "正在刷新…" : age(data?.snapshot?.generatedAtMs));
  status.setAttribute("role", "status");
  const refresh = button("↻  刷新", () => invoke("refresh_dashboard"), "refresh");
  refresh.disabled = data?.refreshing ?? true;
  footer.append(status, refresh); return footer;
}
function render() {
  if ((platform === "claude" && !data?.settings.showClaude) || (platform === "grok" && !data?.settings.showGrok) || (platform === "antigravity" && !data?.settings.showAntigravity)) platform = "codex";
  document.documentElement.dataset.theme = data?.settings.theme ?? "system";
  document.documentElement.dataset.provider = platform;
  const content = document.querySelector("main");
  const scroll = content?.scrollTop ?? 0;
  app.replaceChildren(header(), view === "settings" ? settingsView() : view === "session" ? sessionView() : dashboard(), footer());
  if (view === "dashboard") document.querySelector("main")?.scrollTo(0, scroll);
}
function update(next: Dashboard) {
  data = next;
  allDevices = next.settings.syncEnabled && (next.settings.syncAllDevices ?? true);
  if (view === "settings" && settingsDirty || view === "session") {
    document.querySelector("footer")?.replaceWith(footer()); return;
  }
  render();
}
window.addEventListener("keydown", event => {
  if (event.ctrlKey && event.key.toLowerCase() === "r") { event.preventDefault(); void invoke("refresh_dashboard"); }
  if (event.ctrlKey && event.key === ",") { event.preventDefault(); view = "settings"; render(); }
  if (event.key === "Escape") {
    if (view !== "dashboard") { view = "dashboard"; settingsDirty = false; render(); }
    else void getCurrentWindow().hide();
  }
});
render();
async function start() {
  await listen<Dashboard>("dashboard-updated", event => update(event.payload));
  await listen("open-settings", () => { view = "settings"; settingsDirty = false; render(); });
  await listen<Platform>("open-platform", event => {
    platform = event.payload; view = "dashboard"; settingsDirty = false; allDevices = !!data?.settings.syncEnabled && (data.settings.syncAllDevices ?? true); render();
  });
  await listen("panel-opened", () => {
    if (!data?.refreshing && (!data?.snapshot || Date.now() - data.snapshot.generatedAtMs > 60000)) void invoke("refresh_dashboard");
  });
  platform = await invoke<Platform>("get_active_platform");
  update(await invoke<Dashboard>("get_dashboard"));
}
void start().catch(error => { app.append(el("p", "notice error", "应用初始化失败：" + String(error))); });
