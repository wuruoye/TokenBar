import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  accountScopedSnapshot,
  agentNetwork,
  cachePercentage,
  compact,
  contextStats,
  cost,
  currentRemotes,
  dedupedRemotes,
  discoverPlatformAccounts,
  displayedBuckets,
  durationLabel,
  effectivePlatformScope,
  firstTokenTime,
  formatFirstTokenTime,
  formatTPS,
  locator,
  mergedSnapshot,
  occupancyLabel,
  occupancyPercent,
  occupancyTrend,
  occupancyWindowParts,
  remainingPercent,
  remoteDeviceSnapshot,
  requestCost,
  requestModelDetails,
  sessionCost,
  sessionKey,
  sessionModelDetails,
  sessionsFor,
  sourceFor,
  throughput,
  timingStats,
  todayCost,
  tokenTotal,
  weeklyPacing,
  type AccountQuotaEntry,
  type ContextOccupancy,
  type Dashboard,
  type Day,
  type DiscoveredAccount,
  type Platform,
  type PlatformAccountDiscovery,
  type PlatformScope,
  type Quota,
  type QuotaWindow,
  type Remote,
  type Request,
  type Session,
  type Settings,
  type Tokens,
  type Totals,
} from "./model";
import { brandLogo, icon, platformIcon, type IconName } from "./icons";
import "./style.css";

const app = document.querySelector<HTMLDivElement>("#app")!;
let data: Dashboard | undefined;
let platform: Platform = "codex";
let view: "dashboard" | "settings" | "session" = "dashboard";
let selectedSession: string | undefined;
let chartDays = 30;
let inspectedDate: string | undefined;
let pinned = false;
let settingsDirty = false;
let scopeMenuOpen = false;
let panelHidden = document.hidden;
let pendingRender = false;
const viewingRemoteDevice: Partial<Record<Platform, string>> = {};

function setPanelHidden(hidden: boolean) {
  if (panelHidden === hidden) return;
  panelHidden = hidden;
  document.documentElement.dataset.paused = hidden ? "true" : "false";
  if (!hidden && pendingRender) {
    pendingRender = false;
    if (data) {
      update(data);
    } else {
      render();
    }
  }
}
const viewingAccountId: Partial<Record<Platform, string>> = {};
const userChoseLocalAll: Partial<Record<Platform, boolean>> = {};

type ActiveScope =
  | { kind: "account"; account: DiscoveredAccount; isTemporary: boolean }
  | { kind: "local" }
  | { kind: "all" }
  | { kind: "remote"; remote: Remote };

function augmentedAntigravityQuotas(): AccountQuotaEntry[] {
  const list = [...(data?.antigravityAccounts ?? [])];
  const liveQuota = data?.quotas.antigravity;
  if (liveQuota?.accountId && !list.some(item => item.accountId === liveQuota.accountId)) {
    list.unshift({
      accountId: liveQuota.accountId,
      accountLabel: liveQuota.accountLabel || liveQuota.accountId,
      isActive: !list.some(item => item.isActive),
      lastSeenAtMs: liveQuota.updatedAtMs || Date.now(),
      quota: liveQuota,
    });
  }
  return list;
}

function getAntigravityDiscovery(): PlatformAccountDiscovery {
  const remotes = data?.settings.syncEnabled ? data.remoteSnapshots : [];
  return discoverPlatformAccounts(data?.snapshot, remotes, "antigravity", augmentedAntigravityQuotas());
}

function configuredPlatformScope(s: Settings | undefined, targetPlatform: Platform): PlatformScope {
  const explicit = s?.platformSyncScopes?.[targetPlatform];
  if (targetPlatform === "antigravity") {
    if (explicit === "account" || explicit === "all") return explicit;
    if (explicit === "local") {
      if (userChoseLocalAll.antigravity) return "local";
      const discovery = getAntigravityDiscovery();
      const localCount = discovery.accounts.filter(
        a => a.hasLocalData || a.isActiveLocal || Boolean(a.cachedQuota),
      ).length;
      return localCount <= 1 ? "account" : "local";
    }
    return "account";
  }
  if (explicit === "local" || explicit === "all") return explicit;
  return (s?.syncAllDevices ?? true) ? "all" : "local";
}

function activeScopeFor(targetPlatform: Platform = platform): ActiveScope {
  if (targetPlatform === "antigravity") {
    const discovery = getAntigravityDiscovery();
    if (data?.settings.syncEnabled && viewingRemoteDevice.antigravity) {
      const matched = dedupedRemotes(data.remoteSnapshots).find(
        r => r.deviceId.toLowerCase() === viewingRemoteDevice.antigravity,
      );
      if (matched) return { kind: "remote", remote: matched };
      delete viewingRemoteDevice.antigravity;
    }
    if (viewingAccountId.antigravity) {
      const acct = discovery.accounts.find(a => a.accountId === viewingAccountId.antigravity);
      if (acct) return { kind: "account", account: acct, isTemporary: !acct.isActiveLocal };
      delete viewingAccountId.antigravity;
    }
    const raw = data?.settings.platformSyncScopes?.antigravity;
    if (raw === "all" && data?.settings.syncEnabled) return { kind: "all" };
    if (raw === "local" && userChoseLocalAll.antigravity) return { kind: "local" };
    const preferred =
      discovery.activeAccount ??
      discovery.accounts.find(a => a.hasLocalData || Boolean(a.cachedQuota)) ??
      discovery.accounts[0];
    if (preferred) return { kind: "account", account: preferred, isTemporary: false };
    return { kind: "local" };
  }

  if (!data?.settings.syncEnabled) return { kind: "local" };
  const remoteId = viewingRemoteDevice[targetPlatform];
  if (remoteId) {
    const matched = dedupedRemotes(data.remoteSnapshots).find(
      r => r.deviceId.toLowerCase() === remoteId,
    );
    if (matched) return { kind: "remote", remote: matched };
    delete viewingRemoteDevice[targetPlatform];
  }
  const effective = effectivePlatformScope(data.settings, targetPlatform);
  return { kind: effective === "all" ? "all" : "local" };
}

const names: Record<Platform, string> = {
  codex: "Codex",
  claude: "Claude",
  grok: "Grok",
  antigravity: "Antigravity",
};

const BUCKET_ORDER = ["input", "cache", "output", "reasoning"] as const;

function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className = "",
  text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function button(
  label: string,
  action: () => unknown,
  className = "",
  leadIcon?: SVGSVGElement,
): HTMLButtonElement {
  const node = el("button", className);
  node.type = "button";
  if (leadIcon) node.append(leadIcon);
  if (label) node.append(document.createTextNode(label));
  node.addEventListener("click", () => Promise.resolve().then(action).catch(notify));
  return node;
}

function iconButton(
  iconName: IconName,
  title: string,
  action: () => unknown,
  className = "icon-btn",
): HTMLButtonElement {
  const node = button("", action, className, icon(iconName, 16));
  node.title = title;
  node.setAttribute("aria-label", title);
  return node;
}

function notify(message: unknown) {
  document.querySelector(".toast")?.remove();
  const text = message instanceof Error ? message.message : String(message);
  const toast = el("div", "toast", text);
  toast.setAttribute("role", "status");
  document.body.append(toast);
  setTimeout(() => toast.remove(), 3800);
}

async function copy(text: string) {
  await invoke("copy_text", { text });
  notify("已复制到剪贴板");
}

function dateTime(ms?: number): string {
  return ms
    ? new Date(ms).toLocaleString("zh-CN", {
        month: "numeric",
        day: "numeric",
        hour: "2-digit",
        minute: "2-digit",
      })
    : "时间未知";
}

function formatMonthDayTime(ms?: number): string {
  if (!ms) return "未知时间";
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getMonth() + 1)}/${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function accountUserIcon(size = 14): SVGSVGElement {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", String(size));
  svg.setAttribute("height", String(size));
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.35");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.classList.add("svg-icon", "icon-user");
  svg.innerHTML =
    '<circle cx="8" cy="5.4" r="2.45"/><path d="M3.25 13.25c.68-2.25 2.48-3.45 4.75-3.45s4.07 1.2 4.75 3.45"/>';
  return svg;
}

function turnAccountLabel(request: Request): string | undefined {
  if (request.accountLabel) return request.accountLabel;
  if (!request.contributions?.length) return undefined;
  const labels = [...new Set(request.contributions.map(c => c.accountLabel).filter((v): v is string => Boolean(v)))];
  if (labels.length === 1) return labels[0];
  if (labels.length > 1) return "多账号";
  return undefined;
}

function shouldShowAccountPill(scope: ActiveScope, session: Session): boolean {
  return scope.kind === "local" || scope.kind === "all" || session.accountId === "mixed";
}

function age(ms?: number): string {
  if (!ms) return "等待本地数据";
  const minutes = Math.max(0, Math.floor((Date.now() - ms) / 60000));
  if (minutes < 1) return "刚刚更新";
  if (minutes < 60) return `${minutes} 分钟前更新`;
  return `${dateTime(ms)} 更新`;
}

function resetText(timestamp?: number): string {
  if (!timestamp) return "重置时间未知";
  const minutes = Math.max(0, Math.ceil((timestamp - Date.now()) / 60000));
  if (!minutes) return "等待重置更新";
  const hours = Math.floor(minutes / 60);
  const days = Math.floor(hours / 24);
  if (days > 0) return `${days}天 ${hours % 24}小时后重置`;
  if (hours > 0) return `${hours}小时 ${minutes % 60}分钟后重置`;
  return `${minutes}分钟后重置`;
}

function paceStatus(delta: number): { label: string; badgeClass: string; detail: string } {
  const diff = Math.round(Math.abs(delta));
  if (Math.abs(delta) < 1) {
    return { label: "进度正常", badgeClass: "pace-badge ok", detail: "与预期进度一致" };
  }
  if (delta > 0) {
    return { label: `偏快 +${diff}%`, badgeClass: "pace-badge over", detail: `高于预期进度 ${diff} 个百分点` };
  }
  return { label: `结余 ${diff}%`, badgeClass: "pace-badge under", detail: `低于预期进度 ${diff} 个百分点` };
}

function orderedBuckets(tokens: Tokens) {
  const raw = displayedBuckets(tokens);
  return BUCKET_ORDER.map(id => raw.find(item => item.id === id)!);
}

function enabledPlatforms(): Platform[] {
  const s = data?.settings;
  if (!s) return ["codex"];
  return [
    ...(s.showCodex ? ["codex" as const] : []),
    ...(s.showClaude ? ["claude" as const] : []),
    ...(s.showGrok ? ["grok" as const] : []),
    ...(s.showAntigravity ? ["antigravity" as const] : []),
  ];
}

function visibleSnapshot() {
  if (!data?.snapshot) return undefined;
  const scope = activeScopeFor(platform);
  if (scope.kind === "remote") return remoteDeviceSnapshot(data.snapshot, scope.remote);
  if (scope.kind === "account") {
    return accountScopedSnapshot(
      data.snapshot,
      data.remoteSnapshots,
      platform,
      scope.account.accountId,
      Boolean(data.settings.syncEnabled),
      scope.account.isActiveLocal,
    );
  }
  if (scope.kind === "all") return mergedSnapshot(data.snapshot, data.remoteSnapshots);
  return data.snapshot;
}

/* Top Titlebar (42px Draggable) */
function titlebar(): HTMLElement {
  const bar = el("header", "titlebar");
  bar.addEventListener("mousedown", event => {
    if (event.button === 0 && !(event.target as HTMLElement).closest("button")) {
      void getCurrentWindow().startDragging();
    }
  });

  const brand = el("div", "titlebar-brand");
  const badge = el("span", "brand-badge");
  badge.append(brandLogo(15));
  brand.append(badge, el("span", "brand-name", "TokenBar"));

  const actions = el("div", "titlebar-actions");
  const companionActive = Boolean(data?.settings.showCompanion);
  const companionTitle =
    (data?.settings.companionMode ?? "taskbar") === "floating" ? "桌面悬浮窗" : "桌面任务面板";
  const companionBtn = iconButton(
    "companion",
    companionTitle,
    () => {
      console.info("[panel-ui] toggle companion");
      return invoke("toggle_companion");
    },
    companionActive ? "icon-btn active" : "icon-btn",
  );

  const workbenchBtn = iconButton("workbench", "上下文工作台", () => {
    console.info("[panel-ui] open workbench");
    return invoke("open_workbench");
  });

  const pinBtn = iconButton(
    "pin",
    pinned ? "取消置顶窗口" : "置顶窗口",
    async () => {
      const next = !pinned;
      console.info("[panel-ui] set pinned", { pinned: next });
      await invoke("set_pinned", { pinned: next });
      pinned = next;
      document.querySelector(".titlebar")?.replaceWith(titlebar());
    },
    pinned ? "icon-btn active" : "icon-btn",
  );

  const settingsBtn = iconButton(
    "settings",
    view === "settings" ? "返回主面板" : "设置",
    () => {
      view = view === "settings" ? "dashboard" : "settings";
      settingsDirty = false;
      render();
    },
    view === "settings" ? "icon-btn active" : "icon-btn",
  );

  const hideBtn = iconButton(
    "close",
    "收起到托盘",
    () => {
      setPanelHidden(true);
      return getCurrentWindow().hide();
    },
    "icon-btn close-btn",
  );

  actions.append(companionBtn, workbenchBtn, pinBtn, settingsBtn, hideBtn);
  bar.append(brand, actions);
  return bar;
}

/* Subview Sticky Top Bar */
function subviewBar(titleText: string, rightActions?: HTMLElement): HTMLElement {
  const bar = el("div", "subview-bar");
  const back = button(
    "返回面板",
    () => {
      view = "dashboard";
      settingsDirty = false;
      render();
    },
    "back-btn",
    icon("arrowLeft", 14),
  );
  const title = el("div", "subview-title", titleText);
  bar.append(back, title);
  if (rightActions) bar.append(rightActions);
  return bar;
}

/* Account & Device Scope Custom Capsule Dropdown */
function appendDividerGroup(menu: HTMLElement, label: string) {
  if (menu.childElementCount > 0) {
    const divider = el("div", "scope-divider");
    divider.setAttribute("role", "separator");
    menu.append(divider);
  }
  menu.append(el("div", "scope-group-label", label));
}

function buildAntigravityScopeMenu(
  menu: HTMLElement,
  discovery: PlatformAccountDiscovery,
  scope: ActiveScope,
  syncEnabled: boolean,
  totalDeviceCount: number,
) {
  const activeAcct = discovery.activeAccount;
  if (activeAcct) {
    appendDividerGroup(menu, "当前登录账号");
    const selected = scope.kind === "account" && scope.account.accountId === activeAcct.accountId;
    const item = button(
      "",
      async () => {
        if (!data) return;
        scopeMenuOpen = false;
        delete viewingRemoteDevice.antigravity;
        delete viewingAccountId.antigravity;
        userChoseLocalAll.antigravity = false;
        data.settings.platformSyncScopes = {
          ...(data.settings.platformSyncScopes ?? {}),
          antigravity: "account",
        };
        console.info("[panel-ui] select active antigravity account", {
          accountId: activeAcct.accountId,
          accountLabel: activeAcct.accountLabel,
        });
        render();
        await invoke("set_platform_sync_scope", { platform: "antigravity", scope: "account" });
      },
      selected ? "scope-option selected" : "scope-option",
    );
    item.setAttribute("role", "option");
    item.setAttribute("aria-selected", String(selected));
    const left = el("span", "scope-option-left");
    left.append(accountUserIcon(14), el("span", "scope-account-name", activeAcct.accountLabel));

    const right = el("span", "scope-option-right");
    const sameAcctDevices = 1 + (syncEnabled ? activeAcct.remoteDeviceNames.length : 0);
    if (sameAcctDevices > 1) {
      right.append(el("span", "scope-option-hint", `含 ${sameAcctDevices} 台设备`));
    }
    right.append(
      el("span", "scope-option-tag online", "当前在线"),
      el("span", "tabular scope-check", selected ? "✓" : ""),
    );
    item.append(left, right);
    menu.append(item);
  }

  const otherAccounts = discovery.accounts.filter(a => !a.isActiveLocal);
  if (otherAccounts.length > 0) {
    appendDividerGroup(menu, "其他账号");
    for (const acct of otherAccounts) {
      const selected = scope.kind === "account" && scope.account.accountId === acct.accountId;
      const item = button(
        "",
        () => {
          scopeMenuOpen = false;
          delete viewingRemoteDevice.antigravity;
          viewingAccountId.antigravity = acct.accountId;
          console.info("[panel-ui] view other antigravity account", {
            accountId: acct.accountId,
            accountLabel: acct.accountLabel,
          });
          render();
        },
        selected ? "scope-option selected" : "scope-option",
      );
      item.setAttribute("role", "option");
      item.setAttribute("aria-selected", String(selected));
      const left = el("span", "scope-option-left");
      left.append(accountUserIcon(14), el("span", "scope-account-name", acct.accountLabel));

      const hasLocal = acct.hasLocalData || Boolean(acct.cachedQuota);
      const sourceHint =
        hasLocal && acct.remoteDeviceNames.length > 0
          ? `本机 + ${acct.remoteDeviceNames.join("/")}`
          : hasLocal
            ? "本机历史"
            : acct.remoteDeviceNames.join(" / ") || "已记录";
      const right = el("span", "scope-option-right");
      right.append(
        el("span", "scope-option-hint", sourceHint),
        el("span", "tabular scope-check", selected ? "✓" : ""),
      );
      item.append(left, right);
      menu.append(item);
    }
  }

  if (syncEnabled && discovery.legacyRemotes.length > 0) {
    appendDividerGroup(menu, "远端设备（未上报账号）");
    for (const remote of discovery.legacyRemotes) {
      const remoteId = remote.deviceId.toLowerCase();
      const selected = scope.kind === "remote" && scope.remote.deviceId.toLowerCase() === remoteId;
      const item = button(
        "",
        () => {
          scopeMenuOpen = false;
          delete viewingAccountId.antigravity;
          viewingRemoteDevice.antigravity = remoteId;
          console.info("[panel-ui] view legacy remote device", {
            platform: "antigravity",
            deviceId: remoteId,
            deviceName: remote.deviceName,
          });
          render();
        },
        selected ? "scope-option selected" : "scope-option",
      );
      item.setAttribute("role", "option");
      item.setAttribute("aria-selected", String(selected));
      const left = el("span", "scope-option-left");
      left.append(icon("device", 14), el("span", "scope-device-name", remote.deviceName));
      const right = el("span", "scope-option-right");
      right.append(
        el("span", "scope-option-hint", "仅看该设备"),
        el("span", "tabular scope-check", selected ? "✓" : ""),
      );
      item.append(left, right);
      menu.append(item);
    }
  }

  appendDividerGroup(menu, "汇总视图");
  const summaryOptions: Array<{ val: "local" | "all"; label: string; iconName: IconName; hint?: string }> = [
    { val: "local", label: "本机全部账号", iconName: "device" },
    ...(syncEnabled
      ? [{ val: "all" as const, label: "全部设备与账号合计", iconName: "devices" as IconName, hint: `${totalDeviceCount} 台` }]
      : []),
  ];
  for (const opt of summaryOptions) {
    const selected = scope.kind === opt.val;
    const item = button(
      "",
      async () => {
        if (!data) return;
        scopeMenuOpen = false;
        delete viewingRemoteDevice.antigravity;
        delete viewingAccountId.antigravity;
        userChoseLocalAll.antigravity = opt.val === "local";
        data.settings.platformSyncScopes = {
          ...(data.settings.platformSyncScopes ?? {}),
          antigravity: opt.val,
        };
        console.info("[panel-ui] set platform sync scope", { platform: "antigravity", scope: opt.val });
        render();
        await invoke("set_platform_sync_scope", { platform: "antigravity", scope: opt.val });
      },
      selected ? "scope-option selected" : "scope-option",
    );
    item.setAttribute("role", "option");
    item.setAttribute("aria-selected", String(selected));
    const left = el("span", "scope-option-left");
    left.append(icon(opt.iconName, 14), el("span", "", opt.label));
    const right = el("span", "scope-option-right");
    if (opt.hint) right.append(el("span", "scope-option-hint", opt.hint));
    right.append(el("span", "tabular scope-check", selected ? "✓" : ""));
    item.append(left, right);
    menu.append(item);
  }
}

function deviceScopeControl(): HTMLElement | undefined {
  if (!data) return undefined;
  const syncEnabled = Boolean(data.settings.syncEnabled);
  const agDiscovery = platform === "antigravity" ? getAntigravityDiscovery() : undefined;
  const useAccountSelector = Boolean(agDiscovery && agDiscovery.accounts.length > 0);
  if (!syncEnabled && !useAccountSelector) return undefined;

  const bar = el("div", "device-bar");
  const remotes = syncEnabled ? dedupedRemotes(data.remoteSnapshots) : [];
  const compatCount =
    syncEnabled && data.snapshot
      ? currentRemotes(data.snapshot, data.remoteSnapshots).length
      : remotes.length;
  const totalCount = 1 + compatCount;
  const scope = activeScopeFor(platform);

  const dropdown = el("div", scopeMenuOpen ? "scope-dropdown open" : "scope-dropdown");
  let currentLabel: string;
  let leadIcon: SVGSVGElement;
  let isAltScope = false;

  if (useAccountSelector && agDiscovery) {
    if (scope.kind === "account") {
      const suffix = scope.account.isActiveLocal
        ? "当前账号"
        : scope.account.hasLocalData || Boolean(scope.account.cachedQuota)
          ? "历史账号"
          : "远端账号";
      currentLabel = `${scope.account.accountLabel} · ${suffix}`;
      leadIcon = accountUserIcon(14);
      isAltScope = !scope.account.isActiveLocal;
    } else if (scope.kind === "remote") {
      currentLabel = `${scope.remote.deviceName} · 远端`;
      leadIcon = icon("device", 14);
      isAltScope = true;
    } else if (scope.kind === "all") {
      currentLabel = "全部设备与账号合计";
      leadIcon = icon("devices", 14);
    } else {
      currentLabel = "本机全部账号";
      leadIcon = icon("device", 14);
    }
  } else {
    const configuredLocal = effectivePlatformScope(data.settings, platform) === "local";
    currentLabel =
      scope.kind === "remote"
        ? `${scope.remote.deviceName} · 远端`
        : scope.kind === "all"
          ? `全部设备 (${totalCount})`
          : configuredLocal
            ? "本机 · 独立账号"
            : "本机";
    leadIcon = icon(scope.kind === "all" ? "devices" : "device", 14);
    isAltScope = scope.kind === "remote";
  }

  const trigger = button(
    "",
    () => {
      scopeMenuOpen = !scopeMenuOpen;
      dropdown.classList.toggle("open", scopeMenuOpen);
      trigger.setAttribute("aria-expanded", String(scopeMenuOpen));
      menu.hidden = !scopeMenuOpen;
    },
    isAltScope ? "scope-trigger is-remote" : "scope-trigger",
    leadIcon,
  );
  trigger.append(el("span", "scope-trigger-label", currentLabel), icon("chevronDown", 13));
  trigger.title = currentLabel;
  trigger.setAttribute("aria-haspopup", "listbox");
  trigger.setAttribute("aria-expanded", String(scopeMenuOpen));

  const menu = el("div", "scope-menu");
  menu.setAttribute("role", "listbox");
  menu.hidden = !scopeMenuOpen;

  if (useAccountSelector && agDiscovery) {
    buildAntigravityScopeMenu(menu, agDiscovery, scope, syncEnabled, totalCount);
  } else {
    const configuredLocal = effectivePlatformScope(data.settings, platform) === "local";
    const baseOptions: Array<{ val: "local" | "all"; label: string; iconName: IconName; badge?: string }> = [
      { val: "local", label: "本机", iconName: "device", badge: configuredLocal ? "独立账号" : undefined },
      { val: "all", label: `全部设备 (${totalCount})`, iconName: "devices" },
    ];

    for (const opt of baseOptions) {
      const selected = scope.kind === opt.val;
      const item = button(
        "",
        async () => {
          if (!data) return;
          scopeMenuOpen = false;
          delete viewingRemoteDevice[platform];
          data.settings.platformSyncScopes = {
            ...(data.settings.platformSyncScopes ?? {}),
            [platform]: opt.val,
          };
          console.info("[panel-ui] set platform sync scope", { platform, scope: opt.val });
          render();
          await invoke("set_platform_sync_scope", { platform, scope: opt.val });
        },
        selected ? "scope-option selected" : "scope-option",
      );
      item.setAttribute("role", "option");
      item.setAttribute("aria-selected", String(selected));
      const left = el("span", "scope-option-left");
      left.append(icon(opt.iconName, 14), el("span", "", opt.label));
      if (opt.badge) {
        left.append(el("span", "scope-option-tag", opt.badge));
      }
      item.append(left, el("span", "tabular scope-check", selected ? "✓" : ""));
      menu.append(item);
    }

    if (remotes.length > 0) {
      appendDividerGroup(menu, "单独查看远端设备");
      for (const remote of remotes) {
        const remoteId = remote.deviceId.toLowerCase();
        const selected = scope.kind === "remote" && scope.remote.deviceId.toLowerCase() === remoteId;
        const item = button(
          "",
          () => {
            scopeMenuOpen = false;
            viewingRemoteDevice[platform] = remoteId;
            console.info("[panel-ui] view single remote device", {
              platform,
              deviceId: remoteId,
              deviceName: remote.deviceName,
            });
            render();
          },
          selected ? "scope-option selected" : "scope-option",
        );
        item.setAttribute("role", "option");
        item.setAttribute("aria-selected", String(selected));
        const left = el("span", "scope-option-left");
        left.append(icon("device", 14), el("span", "scope-device-name", remote.deviceName));
        const right = el("span", "scope-option-right");
        right.append(
          el("span", "scope-option-hint", "仅看该设备"),
          el("span", "tabular scope-check", selected ? "✓" : ""),
        );
        item.append(left, right);
        menu.append(item);
      }
    }
  }

  dropdown.append(trigger, menu);
  bar.append(dropdown);

  if (syncEnabled) {
    const statusText = data.syncStatus || "同步已启用";
    const hasWarn = /失败|错误|error|不可用/i.test(statusText);
    const syncPill = el("div", "sync-pill");
    syncPill.title = statusText;
    syncPill.append(
      el("span", hasWarn ? "sync-dot warn" : "sync-dot"),
      el("span", "sync-text", statusText),
    );
    bar.append(syncPill);
  }

  return bar;
}

/* Platform Switcher & Scope Controls */
function platformControls(platforms: Platform[]): HTMLElement {
  const wrap = el("div", "top-controls");
  const scope = deviceScopeControl();

  if (platforms.length === 1) {
    const only = platforms[0];
    const row = el("div", "single-provider-bar");
    const capsule = el("div", "provider-capsule");
    capsule.append(platformIcon(only, 14), el("span", "", names[only]), el("span", "provider-capsule-dot"));
    row.append(capsule);
    if (scope) {
      row.append(scope);
    } else {
      row.append(el("span", "card-subtitle", "本机实时统计"));
    }
    wrap.append(row);
    return wrap;
  }

  const tabs = el("nav", "provider-tabs");
  tabs.setAttribute("aria-label", "平台切换");
  for (const item of platforms) {
    const selected = item === platform;
    const tab = button(
      names[item],
      () => {
        if (platform === item) return;
        platform = item;
        inspectedDate = undefined;
        console.info("[panel-ui] switch platform", { platform: item });
        render();
        return invoke("set_active_platform", { platform: item });
      },
      selected ? "provider-tab selected" : "provider-tab",
      platformIcon(item, 14),
    );
    tab.setAttribute("aria-pressed", String(selected));
    tabs.append(tab);
  }
  wrap.append(tabs);
  if (scope) wrap.append(scope);
  return wrap;
}

/* 1. Quota Card */
function quotaWindowBlock(
  label: string,
  window: QuotaWindow,
  isWeekly: boolean,
  measuredAt = Date.now(),
): HTMLElement {
  const block = el("div", isWeekly ? "quota-block" : "quota-block secondary-window");
  const remain = remainingPercent(window);
  const severity = remain < 10 ? "critical" : remain < 20 ? "warn" : "";
  const pacing =
    isWeekly && (window.resetsAtMs ?? 0) > Date.now()
      ? weeklyPacing(window, measuredAt, data?.settings.usesWeekdayWeeklyPacing ?? false)
      : undefined;

  const top = el("div", "quota-top");
  const nameWrap = el("div", "quota-name-wrap");
  nameWrap.append(
    el("span", "quota-name", label),
    el("span", "quota-reset-inline", `· ${resetText(window.resetsAtMs)}`),
  );

  const remainWrap = el("div", "quota-remaining");
  remainWrap.append(
    el("span", "quota-remaining-label", "剩余"),
    el("strong", severity ? `quota-remaining-value ${severity}` : "quota-remaining-value", `${remain.toFixed(0)}%`),
  );
  top.append(nameWrap, remainWrap);
  block.append(top);

  if (pacing) {
    const segTrack = el("div", "segmented-quota");
    segTrack.setAttribute("role", "progressbar");
    segTrack.setAttribute("aria-label", `${label}已用进度`);
    segTrack.setAttribute("aria-valuenow", String(Math.round(pacing.actual)));
    segTrack.setAttribute("aria-valuemin", "0");
    segTrack.setAttribute("aria-valuemax", "100");

    for (let i = 0; i < pacing.segments; i++) {
      const seg = el("span", "quota-segment");
      const fill = el("span", severity ? `quota-fill ${severity}` : "quota-fill");
      fill.style.width = `${Math.max(0, Math.min(100, pacing.actual * pacing.segments - i * 100))}%`;
      seg.append(fill);
      segTrack.append(seg);
    }

    const marker = el("span", "pace-marker");
    marker.style.left = `clamp(2px, ${pacing.expected}%, calc(100% - 2px))`;
    marker.title = `预期进度 ${pacing.expected.toFixed(0)}%`;
    segTrack.append(marker);
    block.append(segTrack);

    const pace = el("div", "pace-row");
    const dayText = pacing.weekdaysOnly
      ? `第 ${pacing.day}/${pacing.segments} 工作日 · 已用 ${pacing.actual.toFixed(0)}%`
      : `第 ${pacing.day}/${pacing.segments} 天 · 已用 ${pacing.actual.toFixed(0)}%`;
    const status = paceStatus(pacing.delta);
    const right = el("span", "pace-right");
    const badge = el("span", status.badgeClass, status.label);
    badge.title = status.detail;
    right.append(el("span", "", `预期 ${pacing.expected.toFixed(0)}%`), badge);
    pace.append(el("span", "", dayText), right);
    block.append(pace);
  } else {
    const track = el("div", "quota-track");
    track.setAttribute("role", "progressbar");
    track.setAttribute("aria-label", `${label}剩余额度`);
    track.setAttribute("aria-valuenow", String(Math.round(remain)));
    track.setAttribute("aria-valuemin", "0");
    track.setAttribute("aria-valuemax", "100");
    const fill = el("div", severity ? `quota-fill ${severity}` : "quota-fill");
    fill.style.width = `${remain}%`;
    track.append(fill);
    block.append(track);
  }

  return block;
}

function isQuotaWindowUnexpired(window?: QuotaWindow): window is QuotaWindow {
  if (!window) return false;
  return !window.resetsAtMs || window.resetsAtMs > Date.now();
}

function appendQuotaBody(card: HTMLElement, quota: Quota | undefined, filterExpired = false) {
  const weekly = filterExpired
    ? isQuotaWindowUnexpired(quota?.weekly)
      ? quota?.weekly
      : undefined
    : quota?.weekly;
  const session = filterExpired
    ? isQuotaWindowUnexpired(quota?.session)
      ? quota?.session
      : undefined
    : quota?.session;

  if (weekly) card.append(quotaWindowBlock("周额度", weekly, true, quota?.updatedAtMs));
  if (session) card.append(quotaWindowBlock("5 小时窗口", session, false, quota?.updatedAtMs));

  const rawGroup = quota?.secondaryGroup;
  const gWeekly = filterExpired
    ? isQuotaWindowUnexpired(rawGroup?.weekly)
      ? rawGroup?.weekly
      : undefined
    : rawGroup?.weekly;
  const gSession = filterExpired
    ? isQuotaWindowUnexpired(rawGroup?.session)
      ? rawGroup?.session
      : undefined
    : rawGroup?.session;

  if (rawGroup && (gWeekly || gSession)) {
    const subbar = el("div", "quota-subbar");
    subbar.append(el("span", "secondary", rawGroup.label));
    const metrics = el("span", "quota-subbar-metrics");
    const tips: string[] = [];
    if (gWeekly) {
      const item = el("span", "");
      item.append(
        el("span", "muted", "周额度 "),
        el("strong", "tabular", `剩余 ${remainingPercent(gWeekly).toFixed(0)}%`),
      );
      metrics.append(item);
      tips.push(`周额度：已用 ${Math.round(gWeekly.usedPercent)}%（${resetText(gWeekly.resetsAtMs)}）`);
    }
    if (gSession) {
      const item = el("span", "");
      item.append(
        el("span", "muted", "5小时 "),
        el("strong", "tabular", `剩余 ${remainingPercent(gSession).toFixed(0)}%`),
      );
      metrics.append(item);
      tips.push(`5 小时窗口：已用 ${Math.round(gSession.usedPercent)}%（${resetText(gSession.resetsAtMs)}）`);
    }
    subbar.title = `${rawGroup.label} — ${tips.join(" · ")}`;
    subbar.append(metrics);
    card.append(subbar);
  }

  if (quota?.availableResetCredits != null) {
    const credits = el("div", "quota-subbar");
    const left = el("span", "setting-title");
    left.append(icon("sparkles", 14), el("span", "secondary", "额外重置额度"));
    credits.append(left, el("strong", "tabular", `可用 ${quota.availableResetCredits} 次`));
    card.append(credits);
  }
}

async function switchBackToPrimaryScope() {
  delete viewingRemoteDevice[platform];
  delete viewingAccountId[platform];
  if (platform === "antigravity") {
    userChoseLocalAll.antigravity = false;
    console.info("[panel-ui] switch back to active antigravity account");
    if (data && data.settings.platformSyncScopes?.antigravity !== "account") {
      data.settings.platformSyncScopes = {
        ...(data.settings.platformSyncScopes ?? {}),
        antigravity: "account",
      };
      render();
      await invoke("set_platform_sync_scope", { platform: "antigravity", scope: "account" });
      return;
    }
    render();
    return;
  }
  console.info("[panel-ui] exit remote device view", { platform });
  if (data && effectivePlatformScope(data.settings, platform) !== "local") {
    data.settings.platformSyncScopes = {
      ...(data.settings.platformSyncScopes ?? {}),
      [platform]: "local",
    };
    render();
    await invoke("set_platform_sync_scope", { platform, scope: "local" });
    return;
  }
  render();
}

function quotaCard(): HTMLElement {
  const scope = activeScopeFor(platform);
  const agDiscovery = platform === "antigravity" ? getAntigravityDiscovery() : undefined;
  const hasAgAccounts = Boolean(agDiscovery && agDiscovery.accounts.length > 0);
  const card = el("section", "card");
  const headRight = el("div", "detail-meta-tags");

  if (scope.kind === "remote") {
    const selectedRemote = scope.remote;
    headRight.append(
      el("span", "tag-pill brand", `${selectedRemote.deviceName} · 远端视图`),
      button(
        hasAgAccounts ? "切回当前账号" : "切回本机",
        switchBackToPrimaryScope,
        "quota-switch-local-btn",
      ),
    );
    const head = el("div", "card-header");
    head.append(el("h2", "card-title", "额度状态"), headRight);
    const note = el("div", "notice-banner info quota-remote-note");
    note.append(
      icon("info", 14),
      el(
        "span",
        "",
        `实时额度百分比仅在该设备本机读取；下方展示 ${selectedRemote.deviceName} 同步的 Token 用量、趋势与会话记录。`,
      ),
    );
    card.append(head, note);
    return card;
  }

  if (scope.kind === "account" && !scope.account.isActiveLocal) {
    const acct = scope.account;
    const hasLocalPresence = acct.hasLocalData || Boolean(acct.cachedQuota);
    if (!hasLocalPresence) {
      headRight.append(
        el("span", "tag-pill brand", `${acct.accountLabel} · 远端视图`),
        button("切回当前账号", switchBackToPrimaryScope, "quota-switch-local-btn"),
      );
      const head = el("div", "card-header");
      head.append(el("h2", "card-title", "额度状态"), headRight);
      const fromText = acct.remoteDeviceNames.length ? `（来自 ${acct.remoteDeviceNames.join("、")}）` : "";
      const note = el("div", "notice-banner info quota-remote-note");
      note.append(
        icon("info", 14),
        el(
          "span",
          "",
          `实时额度百分比仅在登录该账号的设备本机读取；下方展示 ${acct.accountLabel}${fromText} 同步的用量、趋势与会话记录。`,
        ),
      );
      card.append(head, note);
      return card;
    }

    const cached =
      data?.antigravityAccounts?.find(item => item.accountId === acct.accountId)?.quota ?? acct.cachedQuota;
    const hasUnexpired = Boolean(isQuotaWindowUnexpired(cached?.weekly) || isQuotaWindowUnexpired(cached?.session));

    const badge = el("span", "tag-pill account-badge");
    badge.append(accountUserIcon(11), document.createTextNode(acct.accountLabel));
    headRight.append(badge);
    if (hasUnexpired && cached?.updatedAtMs) {
      headRight.append(
        el("span", "card-subtitle", `缓存于 ${formatMonthDayTime(cached.updatedAtMs)} · 当前未在线`),
      );
    }
    headRight.append(button("切回当前账号", switchBackToPrimaryScope, "quota-switch-local-btn"));

    const head = el("div", "card-header");
    head.append(el("h2", "card-title", "额度状态"), headRight);
    card.append(head);

    if (hasUnexpired && cached) {
      appendQuotaBody(card, cached, true);
    } else {
      const note = el("div", "notice-banner info quota-remote-note");
      note.append(
        icon("info", 14),
        el(
          "span",
          "",
          `该账号（${acct.accountLabel}）当前未在本机在线，暂无未过期的缓存额度读数；下方展示该账号的历史用量与会话记录。`,
        ),
      );
      card.append(note);
    }
    return card;
  }

  const quota = data?.quotas[platform];
  if (platform === "antigravity" && scope.kind === "account") {
    const acctBadge = el("span", "tag-pill brand account-badge");
    acctBadge.append(accountUserIcon(11), document.createTextNode(scope.account.accountLabel));
    headRight.append(acctBadge);
  } else if (platform === "antigravity" && (quota?.accountLabel || agDiscovery?.activeAccount?.accountLabel)) {
    const activeLabel = quota?.accountLabel || agDiscovery?.activeAccount?.accountLabel || "";
    const acctBadge = el("span", "tag-pill account-badge");
    acctBadge.append(accountUserIcon(11), document.createTextNode(`在线 ${activeLabel}`));
    headRight.append(acctBadge);
  } else if (data?.settings.syncEnabled) {
    headRight.append(el("span", "tag-pill", scope.kind === "local" ? "本机独立账户" : "本机账户"));
  }

  if (quota && (quota.session || quota.weekly) && quota.updatedAtMs > 0) {
    headRight.append(el("span", "card-subtitle", `采样于 ${dateTime(quota.updatedAtMs)}`));
  }
  const head = el("div", "card-header");
  head.append(el("h2", "card-title", "额度状态"), headRight);
  card.append(head);

  appendQuotaBody(card, quota, false);

  if (quota?.error) {
    const banner = el("div", "notice-banner");
    banner.append(
      icon("warning", 14),
      el("span", "", `${quota.session || quota.weekly ? "显示上次结果 · " : ""}${quota.error}`),
    );
    card.append(banner);
  } else if (!quota?.session && !quota?.weekly) {
    card.append(el("p", "muted small", "当前平台暂无可用额度读数。"));
  }

  return card;
}

/* Stacked Semantic Token Bar */
function stackedBar(tokens: Tokens): HTMLElement {
  const bar = el("div", "token-stack");
  const total = tokenTotal(tokens);
  for (const bucket of orderedBuckets(tokens)) {
    if (!bucket.value) continue;
    const part = el("span", `bucket-${bucket.id}`);
    part.style.width = `${(bucket.value / Math.max(1, total)) * 100}%`;
    part.title = `${bucket.label}: ${compact(bucket.value)} Tokens`;
    bar.append(part);
  }
  return bar;
}

/* 2. Today Hero Card */
function todayHeroCard(totals: Totals, costText: string): HTMLElement {
  const card = el("section", "card");
  const head = el("div", "card-header");
  head.append(el("h2", "card-title", "今日用量"), el("span", "cost-pill", `费用 ${costText}`));

  const heroRow = el("div", "hero-total-row");
  const totalWrap = el("div", "hero-tokens");
  totalWrap.append(
    el("strong", "hero-tokens-number", compact(tokenTotal(totals.tokens))),
    el("span", "hero-tokens-unit", "Tokens"),
  );
  heroRow.append(totalWrap);

  const grid = el("div", "bucket-grid");
  const prices = totals.tokenCosts ? displayedBuckets(totals.tokenCosts) : [];
  for (const bucket of orderedBuckets(totals.tokens)) {
    const cell = el("div", "bucket-cell");
    const top = el("div", "bucket-cell-top");
    const name = el("span", "bucket-name");
    name.append(el("i", `bucket-dot bucket-${bucket.id}`), document.createTextNode(bucket.label));
    top.append(name);
    const price = prices.find(p => p.id === bucket.id);
    if (price && price.value > 0) {
      top.append(el("span", "cost-muted tiny", cost(price.value)));
    }
    cell.append(top, el("strong", "bucket-value", compact(bucket.value)));
    grid.append(cell);
  }

  const strip = el("div", "hero-metrics-strip");
  const tps = formatTPS(totals.averageGenerationTokensPerSecond ?? undefined) ?? "—";
  const ttft = formatFirstTokenTime(totals.averageTimeToFirstTokenMs);
  const stripItems: Array<[string, string, string?]> = [
    ["缓存命中", cachePercentage(totals.tokens)],
    ["会话 / 轮次", `${totals.sessionCount} / ${totals.requestCount}`],
    ["平均吞吐", tps],
    ["平均首字", ttft, "首字时间仅统计有记录的请求；缺少记录时显示 —。"],
  ];
  for (const [label, val, tip] of stripItems) {
    const cell = el("div", "strip-metric");
    if (tip) cell.title = tip;
    cell.append(el("span", "", label), el("strong", "", val));
    strip.append(cell);
  }

  card.append(head, heroRow, stackedBar(totals.tokens), grid, strip);
  return card;
}

/* 3. Since Weekly Reset Compact Card */
function weeklySummaryCard(totals: Totals, costText: string): HTMLElement {
  const card = el("section", "card card-compact");
  const head = el("div", "card-header");
  const right = el("div", "compact-total");
  right.append(
    el("strong", "", compact(tokenTotal(totals.tokens))),
    el("span", "muted small", "Tokens"),
    el("span", "cost-pill", costText),
  );
  head.append(el("h2", "card-title", "本周重置以来"), right);

  const legend = el("div", "inline-buckets");
  for (const bucket of orderedBuckets(totals.tokens)) {
    const item = el("span", "inline-bucket-item");
    item.append(
      el("i", `bucket-dot bucket-${bucket.id}`),
      el("span", "", bucket.label),
      el("strong", "", compact(bucket.value)),
    );
    legend.append(item);
  }

  const meta = el("div", "card-meta-row");
  meta.append(
    el("span", "", `缓存命中 ${cachePercentage(totals.tokens)}`),
    el("span", "", `${totals.sessionCount} 会话 · ${totals.requestCount} 轮次`),
  );

  card.append(head, stackedBar(totals.tokens), legend, meta);
  return card;
}

/* 4. Activity Trend Chart Card (Fixed-Height Detail Bar, Zero Jitter) */
function activityChart(days: Day[]): HTMLElement {
  const card = el("section", "card");
  const visible = days.slice(-chartDays);
  const total = visible.reduce((sum, day) => sum + tokenTotal(day.tokens), 0);

  const head = el("div", "card-header");
  const titleWrap = el("div", "detail-meta-tags");
  titleWrap.append(
    el("h2", "card-title", "用量趋势"),
    el("span", "card-subtitle tabular", `${compact(total)} Tokens`),
  );

  const toggle = el("div", "segmented-mini");
  for (const range of [7, 30]) {
    toggle.append(
      button(
        `${range} 天`,
        () => {
          chartDays = range;
          render();
        },
        range === chartDays ? "selected" : "",
      ),
    );
  }
  head.append(titleWrap, toggle);

  const max = Math.max(1, ...visible.map(d => tokenTotal(d.tokens)));
  const chart = el("div", chartDays === 7 ? "chart-bars days-7" : "chart-bars");
  const detail = el("div", "chart-detail-fixed");
  const columns = new Map<string, HTMLButtonElement>();

  const defaultDay =
    (inspectedDate ? visible.find(d => d.date === inspectedDate) : undefined) ??
    [...visible].reverse().find(d => tokenTotal(d.tokens) > 0) ??
    visible.at(-1);

  function renderDayDetail(day?: Day) {
    if (!day) {
      detail.replaceChildren(
        el("div", "chart-detail-top muted", "暂无趋势数据"),
        el("div", "chart-detail-models muted tiny", "等待本地会话活动"),
      );
      return;
    }
    for (const [date, col] of columns) {
      col.classList.toggle("active", date === day.date);
    }
    const dayTokens = tokenTotal(day.tokens);
    const top = el("div", "chart-detail-top");
    top.append(
      el("strong", "", day.date),
      el("span", "secondary", `${compact(dayTokens)} Tokens · ${day.requestCount} 轮`),
    );

    const modelsRow = el("div", "chart-detail-models");
    const sortedModels = [...(day.models ?? [])]
      .filter(m => tokenTotal(m.tokens) > 0)
      .sort((a, b) => tokenTotal(b.tokens) - tokenTotal(a.tokens));

    if (!sortedModels.length) {
      modelsRow.append(el("span", "muted tiny", "当日无模型调用记录"));
    } else {
      const shown = sortedModels.slice(0, 2);
      for (const m of shown) {
        const chip = el("span", "model-chip");
        chip.title = `${m.model}: ${compact(tokenTotal(m.tokens))} Tokens`;
        chip.append(
          el("span", "model-chip-name", m.model),
          el("span", "model-chip-val", compact(tokenTotal(m.tokens))),
        );
        modelsRow.append(chip);
      }
      if (sortedModels.length > shown.length) {
        const extra = sortedModels.slice(shown.length);
        const more = el("span", "model-chip", `+${extra.length}`);
        more.title = extra.map(m => `${m.model}: ${compact(tokenTotal(m.tokens))}`).join("\n");
        modelsRow.append(more);
      }
    }
    detail.replaceChildren(top, modelsRow);
  }

  visible.forEach((day, index) => {
    const count = tokenTotal(day.tokens);
    const col = button(
      "",
      () => {
        inspectedDate = day.date;
        renderDayDetail(day);
      },
      count > 0 ? "chart-col" : "chart-col empty-day",
    );
    col.setAttribute("aria-label", `${day.date}，${compact(count)} Tokens`);
    const barTrack = el("span", "chart-bar-track");
    const fill = el("span", "chart-bar-fill");
    fill.style.height = `${Math.max(count > 0 ? 4 : 2, (count / max) * 70)}px`;
    barTrack.append(fill);

    const showLabel =
      chartDays === 7 || index === 0 || index === Math.floor(visible.length / 2) || index === visible.length - 1;
    col.append(barTrack, el("span", "chart-date", showLabel ? day.date.slice(5) : ""));
    col.addEventListener("mouseenter", () => renderDayDetail(day));
    col.addEventListener("focus", () => renderDayDetail(day));
    columns.set(day.date, col);
    chart.append(col);
  });

  renderDayDetail(defaultDay);

  const totalTurns = visible.reduce((sum, d) => sum + d.requestCount, 0);
  const dailyAvg = compact(total / Math.max(1, visible.length));
  const meta = el("div", "card-meta-row");
  meta.append(
    el("span", "", `近 ${chartDays} 天 · UTC`),
    el("span", "", `${totalTurns} 轮请求 · 日均 ${dailyAvg}`),
  );

  card.append(head, chart, detail, meta);
  return card;
}

/* Context Occupancy Ring */
function occupancyRing(context: ContextOccupancy, size: number): HTMLElement {
  const wrap = el("span", "occupancy-ring");
  wrap.style.width = `${size}px`;
  wrap.style.height = `${size}px`;
  const percent = occupancyPercent(context) ?? 0;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 36 36");
  svg.setAttribute("aria-hidden", "true");

  const track = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  track.setAttribute("cx", "18");
  track.setAttribute("cy", "18");
  track.setAttribute("r", "15.5");
  track.setAttribute("fill", "none");
  track.setAttribute("pathLength", "100");
  track.classList.add("occupancy-track");

  const fill = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  fill.setAttribute("cx", "18");
  fill.setAttribute("cy", "18");
  fill.setAttribute("r", "15.5");
  fill.setAttribute("fill", "none");
  fill.setAttribute("pathLength", "100");
  fill.classList.add("occupancy-fill");
  fill.setAttribute("stroke-dasharray", `${percent} ${100 - percent}`);

  svg.append(track, fill);
  wrap.append(svg);
  return wrap;
}

function compactOccupancyBadge(context?: ContextOccupancy): HTMLElement | undefined {
  const label = occupancyLabel(context);
  if (!context || !label) return undefined;
  const percent = occupancyPercent(context);
  const badge = el("span", "occupancy-mini");
  badge.title = `上下文占用：${label}`;
  badge.append(
    occupancyRing(context, 14),
    el("span", "", percent != null ? `${Math.round(percent)}%` : compact(context.promptTokens)),
  );
  return badge;
}

function shortModelLabel(session: Session): string {
  const first =
    session.models[0]?.trim() ||
    session.requests.find(r => r.model?.trim())?.model.trim() ||
    "模型未记录";
  return session.models.length > 1 ? `${first} +${session.models.length - 1}` : first;
}

/* 5. Recent Sessions Card */
function recentSessionsCard(sessions: Session[], recentLimit: number): HTMLElement {
  const card = el("section", "card");
  const head = el("div", "card-header");
  const scope = activeScopeFor(platform);
  const scopeText =
    scope.kind === "remote"
      ? scope.remote.deviceName
      : scope.kind === "account"
        ? scope.account.accountLabel
        : scope.kind === "all"
          ? platform === "antigravity"
            ? "全部合计"
            : "全部设备"
          : platform === "antigravity"
            ? "本机全部账号"
            : "本机";
  head.append(
    el("h2", "card-title", "最近会话"),
    el("span", "card-subtitle tabular", `${scopeText} · ${sessions.length}`),
  );
  card.append(head);

  if (!sessions.length) {
    const emptyHint =
      scope.kind === "remote"
        ? `暂未同步到 ${scope.remote.deviceName} 的会话记录。`
        : scope.kind === "account"
          ? `暂无 ${scope.account.accountLabel} 的会话记录。`
          : "还没有本地会话记录。";
    card.append(el("p", "muted small", emptyHint));
    return card;
  }

  const list = el("div", "sessions-list");
  for (const session of sessions.slice(0, recentLimit)) {
    const row = button(
      "",
      () => {
        selectedSession = sessionKey(session);
        view = "session";
        render();
      },
      "session-row",
    );

    const top = el("div", "session-row-top");
    const title = el(
      "span",
      "session-title",
      session.title || session.requests[0]?.promptPreview || session.id,
    );

    const right = el("span", "session-right");
    const priceText = sessionCost(session);
    const priceNode = el("span", "cost-muted", priceText);
    priceNode.title = priceText === "—" ? "费用未知" : `预估会话费用：${priceText}`;
    const chevron = icon("chevronRight", 14);
    chevron.classList.add("session-chevron");
    right.append(el("span", "session-tokens", compact(tokenTotal(session.tokens))), priceNode, chevron);
    top.append(title, right);

    const bottom = el("div", "session-row-bottom");
    const subLeft = el("span", "session-sub-left");
    const modelTag = el("span", "session-model-tag", shortModelLabel(session));
    modelTag.title = sessionModelDetails(session).join("\n");
    subLeft.append(modelTag);
    if (session.accountLabel && shouldShowAccountPill(scope, session)) {
      const acctPill = el(
        "span",
        session.accountId === "mixed" ? "session-account-tag mixed" : "session-account-tag",
        session.accountLabel,
      );
      acctPill.title = `所属账号：${session.accountLabel}`;
      subLeft.append(acctPill);
    }
    const loc = session.deviceName || session.workspaceLabel || names[platform];
    subLeft.append(el("span", "session-loc-time", `${loc} · ${dateTime(session.endedAtMs)}`));

    bottom.append(subLeft);
    const meter = compactOccupancyBadge(session.context);
    if (meter) bottom.append(meter);

    row.append(top, bottom);
    list.append(row);
  }
  card.append(list);
  return card;
}

/* Dashboard View */
function dashboardView(): HTMLElement {
  const main = el("main", "content dashboard");
  const platforms = enabledPlatforms();

  if (!platforms.length) {
    const empty = el("section", "card empty-state");
    empty.append(
      el("h2", "", "未启用任何平台"),
      el("p", "", "请在设置中启用至少一个 AI 平台以查看额度与 Token 统计。"),
      button(
        "打开设置",
        () => {
          view = "settings";
          settingsDirty = false;
          render();
        },
        "primary-btn",
      ),
    );
    main.append(empty);
    return main;
  }

  main.append(platformControls(platforms));
  main.append(quotaCard());

  if (data?.error) {
    const err = el("div", "notice-banner error");
    err.append(
      icon("warning", 14),
      el("span", "", `${data.error}${data.snapshot ? "（当前显示上次统计结果）" : ""}`),
    );
    main.append(err);
  }

  const snapshot = visibleSnapshot();
  if (!data?.snapshot) {
    const loading = el("section", "card empty-state");
    if (data?.refreshing) loading.append(el("div", "spinner"));
    loading.append(
      el("h2", "", data?.refreshing ? "正在读取本地活动" : "暂无统计数据"),
      el("p", "", "首次扫描本地会话日志可能需要几秒钟，完成后将自动展示。"),
    );
    main.append(loading);
    return main;
  }

  const scope = activeScopeFor(platform);
  const source = sourceFor(snapshot, platform);
  const sessions = sessionsFor(snapshot, platform);

  if (source) {
    const todayPrice = todayCost(source.today, sessions, source.days.at(-1)?.date ?? "");
    main.append(todayHeroCard(source.today, todayPrice));
    if (source.weeklySinceReset) {
      const weeklyTotals = source.weeklySinceReset.totals;
      const weeklyPrice =
        weeklyTotals.costUsd === 0 && tokenTotal(weeklyTotals.tokens) > 0
          ? "—"
          : cost(weeklyTotals.costUsd);
      main.append(weeklySummaryCard(weeklyTotals, weeklyPrice));
    }
    main.append(activityChart(source.days));
  } else {
    const empty = el("section", "card empty-state");
    const emptyTitle =
      scope.kind === "remote"
        ? `暂无 ${scope.remote.deviceName} 的 ${names[platform]} 用量记录`
        : scope.kind === "account"
          ? `暂无 ${scope.account.accountLabel} 的 ${names[platform]} 用量记录`
          : `暂无 ${names[platform]} 用量记录`;
    const emptyDesc =
      scope.kind === "remote"
        ? `该远端设备快照中未包含最近 30 天的 ${names[platform]} 请求统计。`
        : scope.kind === "account"
          ? `最近 30 天未检测到账号 ${scope.account.accountLabel} 的请求记录。`
          : `最近 30 天未检测到 ${names[platform]} 的本地请求日志。`;
    empty.append(el("h2", "", emptyTitle), el("p", "", emptyDesc));
    main.append(empty);
  }

  main.append(recentSessionsCard(sessions, data.settings.recentLimit));

  if (platform === "codex" && scope.kind !== "remote") {
    const memory = data.snapshot.memoryUsage;
    if (memory || data.settings.memoryEnabled) {
      const memCard = el("section", "card card-compact");
      const head = el("div", "card-header");
      head.append(el("h2", "card-title", "Codex Memory"), el("span", "card-subtitle", "本机 · 最近 30 天"));
      memCard.append(head);
      if (memory) {
        const grid = el("div", "memory-grid");
        const p1 = el("div", "stat-box");
        p1.append(el("span", "", "Phase 1"), el("strong", "", compact(memory.rangeTotals.phase1.total)));
        const p2 = el("div", "stat-box");
        p2.append(el("span", "", "Phase 2"), el("strong", "", compact(memory.rangeTotals.phase2.total)));
        grid.append(p1, p2);
        memCard.append(
          grid,
          el(
            "p",
            "muted small",
            `${memory.observationCount} 条观测 · ${
              memory.lastMemoryReceivedAtMs ? dateTime(memory.lastMemoryReceivedAtMs) : "等待指标上报"
            }`,
          ),
        );
      }
      if (data.memoryStatus) memCard.append(el("p", "muted small", data.memoryStatus));
      main.append(memCard);
    }
  }

  const notes = el("div", "footnotes");
  const pricing = snapshot?.pricingCatalog ?? data.snapshot.pricingCatalog;
  if (platform !== "grok" && pricing) {
    const src = pricing.source === "openrouter" ? "本机价格表：OpenRouter" : "本机价格表：内置费率";
    const st = pricing.status === "update-failed" || pricing.status === "retry-wait" ? " · 更新暂不可用" : "";
    const up = pricing.updatedAtMs ? ` · ${dateTime(pricing.updatedAtMs)} 更新` : "";
    notes.append(el("p", "footnote", `${src}${up}${st}`));
  }
  notes.append(
    el(
      "p",
      "footnote",
      platform === "grok"
        ? "费用来自 Grok 本地记录 · 请求内容仅在本机读取"
        : "费用按当前模型单价估算 · 请求内容仅在本机读取",
    ),
  );
  main.append(notes);
  return main;
}

/* Session Detail Subcomponents */
function shareBar(
  parts: Array<{ id: string; label: string; value: number }>,
  formatValue: (value: number) => string = compact,
): HTMLElement {
  const wrap = el("div", "share-bar-wrap");
  const total = Math.max(1, parts.reduce((sum, part) => sum + part.value, 0));
  const bar = el("div", "occupancy-stack");
  const legend = el("div", "share-legend");
  for (const part of parts) {
    if (!part.value) continue;
    const slice = el("span", `occupancy-${part.id}`);
    slice.style.width = `${(part.value / total) * 100}%`;
    slice.title = `${part.label}: ${formatValue(part.value)}`;
    bar.append(slice);
    legend.append(el("span", "", `${part.label} ${formatValue(part.value)}`));
  }
  wrap.append(bar, legend);
  return wrap;
}

function statGrid4(items: Array<[string, string, string?]>): HTMLElement {
  const grid = el("div", "stat-grid-4");
  for (const [label, value, tip] of items) {
    const box = el("div", "stat-box");
    if (tip) box.title = tip;
    box.append(el("span", "", label), el("strong", "", value));
    grid.append(box);
  }
  return grid;
}

function requestDetailCard(session: Session, request: Request, showAccount: boolean): HTMLElement {
  const item = el("div", "request-item");
  const top = el("div", "card-header");
  const roleBadge = el(
    "span",
    request.isSubagent ? "tag-pill" : "tag-pill brand",
    request.isSubagent ? request.agent || "子 Agent" : "主请求",
  );
  const left = el("div", "detail-meta-tags");
  left.append(roleBadge);
  if (showAccount && request.accountLabel) {
    left.append(el("span", "session-account-tag", request.accountLabel));
  }
  left.append(el("span", "secondary small", requestModelDetails(request).join("；")));
  top.append(left, el("span", "cost-text small", requestCost(request)));

  const sub = el(
    "div",
    "muted small tabular",
    `总计 ${compact(tokenTotal(request.tokens))} Tokens · 首字 ${formatFirstTokenTime(firstTokenTime(request))}`,
  );

  const fiveGrid = el("div", "token-five-grid");
  const pairs: Array<[keyof Tokens, string]> = [
    ["input", "Input"],
    ["output", "Output"],
    ["cacheRead", "缓存读"],
    ["cacheWrite", "缓存写"],
    ["reasoning", "Reasoning"],
  ];
  for (const [key, label] of pairs) {
    const cell = el("div", "token-five-cell");
    cell.append(el("span", "", label), el("strong", "", compact(request.tokens[key])));
    fiveGrid.append(cell);
  }

  const actions = el("div", "subview-actions");
  actions.append(
    button("复制定位信息", () => copy(locator(session, request)), "pill-action-btn", icon("copy", 13)),
  );

  const codeContainer = el("div", "");
  if (!session.deviceId) {
    const loadBtn = button(
      "查看完整请求",
      async () => {
        loadBtn.disabled = true;
        loadBtn.textContent = "正在读取…";
        try {
          console.info("[panel-ui] load request detail", { sessionId: session.id, requestId: request.id });
          const result = await invoke<{ prompt?: string; output?: string }>("request_detail", {
            platform: session.platform,
            sessionId: session.id,
            requestId: request.id,
          });
          codeContainer.replaceChildren();
          for (const [heading, content] of [
            ["Prompt", result.prompt],
            ["Output", result.output],
          ] as const) {
            const panel = el("div", "code-panel");
            const head = el("div", "code-panel-head");
            head.append(el("span", "", heading));
            if (content) {
              head.append(button("复制", () => copy(content), "pill-action-btn", icon("copy", 12)));
            }
            panel.append(head, el("pre", "", content || "本地记录中未包含该字段内容。"));
            codeContainer.append(panel);
          }
          loadBtn.remove();
        } catch (error) {
          console.error("[panel-ui] load request detail failed", error);
          loadBtn.textContent = "重试读取";
          loadBtn.disabled = false;
          throw error;
        }
      },
      "pill-action-btn",
    );
    actions.append(loadBtn);
  }

  item.append(top, sub, fiveGrid, actions, codeContainer);
  return item;
}

/* Session Detail View */
function sessionDetailShell(): DocumentFragment {
  const frag = document.createDocumentFragment();
  const session = sessionsFor(visibleSnapshot(), platform).find(s => sessionKey(s) === selectedSession);

  const barActions = el("div", "subview-actions");
  if (session) {
    barActions.append(
      button("复制会话", () => copy(locator(session)), "pill-action-btn", icon("copy", 13)),
    );
    if (platform !== "grok" && !session.deviceId) {
      const openLabel =
        platform === "claude"
          ? "Claude 会话"
          : platform === "antigravity"
            ? "打开 Antigravity"
            : "在 Codex 打开";
      barActions.append(
        button(
          openLabel,
          () => {
            console.info("[panel-ui] open session externally", { platform, sessionId: session.id });
            return invoke("open_session", { platform, sessionId: session.id });
          },
          "pill-action-btn",
          icon("external", 13),
        ),
      );
    }
  }

  frag.append(subviewBar(session?.title || "会话详情", barActions));

  const main = el("main", "content");
  if (!session) {
    const missing = el("div", "notice-banner");
    missing.append(icon("info", 14), el("span", "", "该会话已不在当前统计范围内。"));
    main.append(missing);
    frag.append(main);
    return frag;
  }

  /* Overview Hero Card */
  const hero = el("section", "card");
  hero.append(el("h1", "detail-hero-title", session.title || session.id));

  const metaTags = el("div", "detail-meta-tags");
  const provTag = el("span", "tag-pill brand");
  provTag.append(platformIcon(platform, 12), document.createTextNode(names[platform]));
  metaTags.append(provTag, el("span", "tag-pill", dateTime(session.startedAtMs)));
  if (session.accountLabel) {
    const acctTag = el("span", "tag-pill account-badge");
    acctTag.append(accountUserIcon(11), document.createTextNode(session.accountLabel));
    metaTags.append(acctTag);
  }
  if (session.deviceName || session.workspaceLabel) {
    metaTags.append(el("span", "tag-pill", session.deviceName || session.workspaceLabel!));
  }
  hero.append(metaTags);

  const modelLines = el("div", "model-lines");
  for (const line of sessionModelDetails(session)) {
    modelLines.append(el("div", "", line));
  }
  hero.append(modelLines);

  if (session.context) {
    const ctxRow = el("div", "context-hero-row");
    ctxRow.append(occupancyRing(session.context, 54));
    const copyBox = el("div", "context-hero-copy");
    const pct = occupancyPercent(session.context);
    copyBox.append(
      el("strong", "", pct != null ? `${Math.round(pct)}%` : compact(session.context.promptTokens)),
      el(
        "span",
        "secondary small",
        occupancyLabel(session.context)?.replace(/ · \d+%$/, "") || "已用 Prompt Tokens",
      ),
      el("span", "muted tiny", pct != null ? "当前上下文窗口占用" : "上下文窗口上限未记录"),
    );
    ctxRow.append(copyBox);
    hero.append(ctxRow);
    const windowParts = occupancyWindowParts(session.context);
    if (windowParts.length) hero.append(shareBar(windowParts));
  }

  const stats = contextStats(session);
  hero.append(
    statGrid4([
      ["对话轮次", String(stats.turns)],
      ["缓存命中", stats.cacheHit],
      ["预估费用", sessionCost(session)],
      ["活跃时长", durationLabel(stats.durationMs)],
    ]),
  );
  main.append(hero);

  if (session.deviceId) {
    const remoteBanner = el("div", "notice-banner info");
    remoteBanner.append(
      icon("info", 14),
      el("span", "", `来自 ${session.deviceName} · 远端同步数据只读，不包含提示词、输出与本地路径。`),
    );
    main.append(remoteBanner);
  }
  if (platform === "grok") {
    const grokNote = el("div", "notice-banner info");
    grokNote.append(icon("info", 14), el("span", "", "可在 Grok Build 中使用 --resume 与会话 ID 恢复此对话。"));
    main.append(grokNote);
  }

  /* Token & Timing Breakdown Card */
  const tokenCard = el("section", "card card-compact");
  const tokHead = el("div", "card-header");
  tokHead.append(
    el("h2", "card-title", "Token 分布"),
    el("span", "card-subtitle tabular", `${compact(tokenTotal(session.tokens))} Tokens`),
  );
  const tokLegend = el("div", "inline-buckets");
  for (const bucket of orderedBuckets(session.tokens)) {
    if (!bucket.value) continue;
    const item = el("span", "inline-bucket-item");
    item.append(
      el("i", `bucket-dot bucket-${bucket.id}`),
      el("span", "", bucket.label),
      el("strong", "", compact(bucket.value)),
    );
    tokLegend.append(item);
  }
  tokenCard.append(tokHead, stackedBar(session.tokens), tokLegend);
  main.append(tokenCard);

  const timing = timingStats(session);
  if (timing.total > 0) {
    const timeCard = el("section", "card card-compact");
    const tHead = el("div", "card-header");
    tHead.append(el("h2", "card-title", "耗时分布"), el("span", "card-subtitle tabular", durationLabel(timing.total)));
    timeCard.append(
      tHead,
      shareBar(
        [
          { id: "wait", label: "模型等待", value: timing.wait },
          { id: "gen", label: "模型生成", value: timing.gen },
          { id: "other", label: "工具与空隙", value: timing.other },
        ],
        durationLabel,
      ),
      statGrid4([
        ["模型等待", durationLabel(timing.wait), "TTFT 首字等待合计"],
        ["模型生成", durationLabel(timing.gen)],
        ["其他开销", durationLabel(timing.other), "工具执行与轮次间隔"],
        ["总耗时", durationLabel(timing.total)],
      ]),
    );
    main.append(timeCard);
  }

  /* Context Occupancy Trend */
  const trend = occupancyTrend(session);
  if (trend.length > 1) {
    const trendCard = el("section", "card card-compact");
    trendCard.append(el("h2", "card-title", "上下文趋势"));
    const maxPct = Math.max(
      1,
      ...trend.map(p => occupancyPercent(p.context) ?? (p.context?.promptTokens ? 10 : 0)),
    );
    const chart = el("div", "chart-bars");
    const detail = el("div", "chart-detail-fixed");
    const cols: HTMLButtonElement[] = [];

    function inspectTurn(idx: number) {
      const point = trend[idx];
      cols.forEach((c, i) => c.classList.toggle("active", i === idx));
      const top = el("div", "chart-detail-top");
      top.append(
        el("strong", "", `第 ${point.turn} 轮`),
        el("span", "secondary", occupancyLabel(point.context) || `${compact(point.tokens)} Tokens`),
      );
      const preview = el("div", "chart-detail-models muted tiny", point.prompt);
      detail.replaceChildren(top, preview);
    }

    trend.forEach((point, idx) => {
      const pct = occupancyPercent(point.context);
      const val = pct != null ? pct : point.context?.promptTokens ? 12 : 0;
      const col = button("", () => inspectTurn(idx), "chart-col");
      col.setAttribute("aria-label", `第 ${point.turn} 轮`);
      const track = el("span", "chart-bar-track");
      const fill = el("span", "chart-bar-fill");
      fill.style.height = `${Math.max(val > 0 ? 4 : 2, (val / Math.max(100, maxPct)) * 68)}px`;
      track.append(fill);
      const showLabel = trend.length <= 12 || idx === 0 || idx === trend.length - 1;
      col.append(track, el("span", "chart-date", showLabel ? String(point.turn) : ""));
      col.addEventListener("mouseenter", () => inspectTurn(idx));
      col.addEventListener("focus", () => inspectTurn(idx));
      cols.push(col);
      chart.append(col);
    });
    inspectTurn(trend.length - 1);
    trendCard.append(chart, detail);
    main.append(trendCard);
  }

  /* Agent Network */
  const agents = agentNetwork(session);
  if (agents.some(a => a.role === "subagent")) {
    const netCard = el("section", "card card-compact");
    netCard.append(el("h2", "card-title", "Agent 协作网络"));
    const list = el("div", "agent-list");
    for (const ag of agents) {
      const row = el("div", "agent-row");
      row.append(
        el("span", ag.role === "main" ? "tag-pill brand" : "tag-pill", ag.role === "main" ? "主线程" : "子 Agent"),
        el("strong", "", ag.name),
        el("span", "muted small tabular", `${compact(ag.tokens)} Tokens · ${ag.requests} 次请求`),
      );
      list.append(row);
    }
    netCard.append(list);
    main.append(netCard);
  }

  /* Collapsible Turn Cards */
  if (session.requests.length) {
    const scope = activeScopeFor(platform);
    const showTurnAccount = shouldShowAccountPill(scope, session);
    const turnsHead = el("div", "turns-header");
    turnsHead.append(el("span", "", `请求轮次 (${session.requests.length})`), el("span", "muted tiny", "点击展开详情"));
    main.append(turnsHead);

    session.requests.forEach((request, index) => {
      const turn = el("details", "turn-card");
      const summary = el("summary", "turn-summary");
      const top = el("div", "turn-top");

      const titleGroup = el("span", "turn-title-group");
      const chev = icon("chevronRight", 14);
      chev.classList.add("turn-chevron");
      titleGroup.append(chev, el("strong", "", `第 ${index + 1} 轮`));

      const turnAcct = showTurnAccount ? turnAccountLabel(request) : undefined;
      if (turnAcct) {
        const acctPill = el(
          "span",
          turnAcct === "多账号" ? "session-account-tag mixed" : "session-account-tag",
          turnAcct,
        );
        acctPill.title = `所属账号：${turnAcct}`;
        titleGroup.append(acctPill);
      }

      const tier = ({ fast: "FAST", ultrafast: "ULTRA", mixed: "MIXED" } as Record<string, string>)[
        request.serviceTier
      ];
      if (tier) {
        titleGroup.append(
          el("span", tier === "ULTRA" ? "tier-badge ultra" : "tier-badge", tier),
        );
      }

      const right = el("span", "session-right");
      right.append(
        el("span", "secondary small tabular", `${compact(tokenTotal(request.tokens))} Tokens`),
        el("span", "cost-pill", requestCost(request)),
      );
      top.append(titleGroup, right);

      const tps = throughput(request);
      const occ = occupancyLabel(request.context);
      const subParts = [
        ...requestModelDetails(request),
        ...(occ ? [`上下文 ${occ}`] : []),
        ...(tps ? [formatTPS(tps) ?? `${tps.toFixed(1)} tok/s`] : []),
      ];

      summary.append(
        top,
        el("div", "turn-submeta", subParts.join(" · ")),
        el("p", "turn-preview", request.promptPreview || request.model),
      );
      turn.append(summary);

      let loaded = false;
      turn.addEventListener("toggle", () => {
        if (turn.open && !loaded) {
          loaded = true;
          const rows = request.contributions?.length ? request.contributions : [request];
          for (const physical of rows) turn.append(requestDetailCard(session, physical, showTurnAccount));
        }
      });
      main.append(turn);
    });
  }

  frag.append(main);
  return frag;
}

/* Windows 11 Settings View */
function settingsShell(): DocumentFragment {
  const frag = document.createDocumentFragment();
  const dirtyBadge = el("div", "subview-actions");
  const dirtyTag = el("span", "tag-pill warn", "有未保存更改");
  dirtyTag.hidden = !settingsDirty;
  dirtyBadge.append(dirtyTag);
  frag.append(subviewBar("设置", dirtyBadge));

  if (!data) {
    const empty = el("main", "content");
    empty.append(el("p", "muted", "正在加载配置…"));
    frag.append(empty);
    return frag;
  }
  const settings: Settings = {
    ...data.settings,
    notifyCacheExpiry: data.settings.notifyCacheExpiry ?? true,
    taskbarPosition: data.settings.taskbarPosition || "left-inner",
    companionMode: data.settings.companionMode || "taskbar",
    platformSyncScopes: { ...(data.settings.platformSyncScopes ?? {}) },
  };
  const controls = new Map<keyof Settings, HTMLInputElement | HTMLSelectElement>();
  const platformScopeSelects = new Map<Platform, HTMLSelectElement>();

  const form = el("form", "settings-shell");
  const scroll = el("div", "settings-scroll");

  function markDirty() {
    settingsDirty = true;
    dirtyTag.hidden = false;
  }

  function groupCard(title: string, iconName: IconName): HTMLElement {
    const section = el("section", "settings-group");
    const head = el("div", "settings-group-head");
    head.append(icon(iconName, 15), el("h2", "", title));
    section.append(head);
    scroll.append(section);
    return section;
  }

  function addSwitch(
    parent: HTMLElement,
    key: keyof Settings,
    label: string,
    desc?: string,
    leadSvg?: SVGSVGElement,
  ) {
    const row = el("label", "setting-row");
    const textWrap = el("span", "setting-label-wrap");
    const title = el("span", "setting-title");
    if (leadSvg) title.append(leadSvg);
    title.append(document.createTextNode(label));
    textWrap.append(title);
    if (desc) textWrap.append(el("span", "setting-desc", desc));

    const input = el("input", "fluent-switch");
    input.type = "checkbox";
    input.name = key;
    input.checked = Boolean(settings[key]);
    input.addEventListener("input", markDirty);
    controls.set(key, input);

    row.append(textWrap, input);
    parent.append(row);
  }

  function addSelect(
    parent: HTMLElement,
    key: keyof Settings,
    label: string,
    options: Array<[string, string]>,
    desc?: string,
  ) {
    const row = el("label", "setting-row");
    const textWrap = el("span", "setting-label-wrap");
    textWrap.append(el("span", "setting-title", label));
    if (desc) textWrap.append(el("span", "setting-desc", desc));

    const select = el("select", "fluent-select inline-select");
    select.name = key;
    for (const [val, name] of options) {
      const opt = el("option", "", name);
      opt.value = val;
      select.append(opt);
    }
    select.value = String(settings[key]);
    select.addEventListener("input", markDirty);
    controls.set(key, select);

    row.append(textWrap, select);
    parent.append(row);
  }

  function addNumber(
    parent: HTMLElement,
    key: keyof Settings,
    label: string,
    min: string,
    max: string,
    desc?: string,
  ) {
    const row = el("label", "setting-row");
    const textWrap = el("span", "setting-label-wrap");
    textWrap.append(el("span", "setting-title", label));
    if (desc) textWrap.append(el("span", "setting-desc", desc));

    const input = el("input", "fluent-input num-input");
    input.type = "number";
    input.name = key;
    input.min = min;
    input.max = max;
    input.value = String(settings[key]);
    input.addEventListener("input", markDirty);
    controls.set(key, input);

    row.append(textWrap, input);
    parent.append(row);
  }

  function addText(
    parent: HTMLElement,
    key: keyof Settings,
    label: string,
    placeholder = "自动检测",
  ) {
    const row = el("label", "setting-row stacked");
    row.append(el("span", "setting-title", label));
    const input = el("input", "fluent-input full-input");
    input.type = "text";
    input.name = key;
    input.value = String(settings[key] ?? "");
    input.placeholder = placeholder;
    input.spellcheck = false;
    input.addEventListener("input", markDirty);
    controls.set(key, input);
    row.append(input);
    parent.append(row);
  }

  /* Group 1: 外观与刷新 */
  const gAppearance = groupCard("外观与刷新", "palette");
  addSelect(gAppearance, "theme", "应用主题", [
    ["system", "跟随系统"],
    ["dark", "深色"],
    ["light", "浅色"],
  ]);
  addNumber(gAppearance, "refreshSeconds", "后台刷新间隔（秒）", "60", "3600", "范围 60–3600 秒");
  addNumber(gAppearance, "recentLimit", "最近会话显示数量", "5", "100", "面板列表展示的最大条数");
  addSwitch(
    gAppearance,
    "usesWeekdayWeeklyPacing",
    "周额度按工作日计算",
    "周末不推进预期消耗游标（5 工作日制）",
  );
  addSwitch(gAppearance, "autostart", "开机自动启动", "登录 Windows 后自动驻留系统托盘");

  /* Group 2: 启用平台 */
  const gProviders = groupCard("启用平台", "layers");
  const providerRows: Array<[keyof Settings, Platform, string]> = [
    ["showCodex", "codex", "OpenAI Codex 本地日志与周/5h 额度"],
    ["showClaude", "claude", "Claude Code 会话、缓存与额度窗口"],
    ["showGrok", "grok", "Grok Build 本地会话与费用记录"],
    ["showAntigravity", "antigravity", "Antigravity 会话、子 Agent 与额度状态"],
  ];
  for (const [key, prov, desc] of providerRows) {
    const pIcon = platformIcon(prov, 15);
    pIcon.classList.add(`provider-icon-${prov}`);
    addSwitch(gProviders, key, names[prov], desc, pIcon);
  }

  /* Group 3: 任务栏与桌面任务 */
  const gTaskbar = groupCard("任务栏与桌面任务", "layout");
  addSwitch(gTaskbar, "taskbarEnabled", "任务栏常驻用量", "在系统任务栏嵌入今日 Tokens 与周额度剩余");
  addSwitch(gTaskbar, "showCompanion", "桌面任务提醒", "开启运行中与已完成任务快捷入口");
  addSwitch(
    gTaskbar,
    "notifyCacheExpiry",
    "Antigravity 大上下文缓存临期提醒",
    "上下文缓存即将过期前发送桌面通知提醒",
  );
  addSelect(
    gTaskbar,
    "companionMode",
    "任务提醒展示方式",
    [
      ["taskbar", "并入任务栏左侧胶囊（无桌面悬浮球）"],
      ["floating", "传统桌面悬浮球（右下角可拖拽）"],
    ],
    "并入任务栏左侧胶囊可彻底消除桌面遮挡，点击向上弹出任务面板",
  );
  addSelect(gTaskbar, "taskbarPlatform", "任务栏显示平台", [
    ["codex", "Codex"],
    ["claude", "Claude"],
    ["grok", "Grok"],
    ["antigravity", "Antigravity"],
    ["all", "全部已启用平台"],
  ]);
  addSelect(gTaskbar, "taskbarPosition", "任务栏优先位置", [
    ["left-inner", "左半区靠右（紧贴开始按钮左侧，推荐）"],
    ["left", "左半区靠左（紧贴左侧天气/边缘）"],
    ["right", "右半区靠右（紧贴右侧通知区域）"],
  ]);
  const taskbarNote = el("div", "settings-note-row");
  const taskbarStatus = el("span", "", "正在检查任务栏嵌入状态…");
  taskbarNote.append(
    el("span", "", "点击任务栏组件可展开主面板或任务列表，再次点击收起。"),
    taskbarStatus,
  );
  gTaskbar.append(taskbarNote);
  void invoke<{ message: string }>("get_taskbar_status")
    .then(st => {
      if (taskbarStatus.isConnected) taskbarStatus.textContent = st.message;
    })
    .catch(() => {
      if (taskbarStatus.isConnected) taskbarStatus.textContent = "任务栏状态暂不可用";
    });

  /* Group 4: 多设备同步 */
  const gSync = groupCard("多设备同步", "cloud");
  addSwitch(
    gSync,
    "syncEnabled",
    "开启脱敏统计同步",
    "上传脱敏 Token 统计并合并其他设备快照",
  );

  const scopesSubgroup = el("div", "platform-scopes-group");
  scopesSubgroup.append(el("div", "platform-scopes-head", "各平台统计范围（不同账号请设为仅本机）"));
  const scopePlatforms: Platform[] = ["codex", "claude", "grok", "antigravity"];
  for (const prov of scopePlatforms) {
    const row = el("label", "setting-row platform-scope-row");
    const title = el("span", "setting-title");
    const pIcon = platformIcon(prov, 14);
    pIcon.classList.add(`provider-icon-${prov}`);
    title.append(pIcon, document.createTextNode(names[prov]));

    const select = el("select", "fluent-select inline-select scope-select");
    const scopeOptions: ReadonlyArray<readonly [string, string]> =
      prov === "antigravity"
        ? [
            ["account", "按实际账号自动区分（同号合并·异号隔离，推荐）"],
            ["local", "仅统计本机（不区分本机切号）"],
            ["all", "合并全部设备与账号"],
          ]
        : [
            ["all", "合并全部设备"],
            ["local", "仅统计本机（独立账号）"],
          ];
    for (const [val, label] of scopeOptions) {
      const opt = el("option", "", label);
      opt.value = val;
      select.append(opt);
    }
    select.value = configuredPlatformScope(settings, prov);
    select.addEventListener("input", () => {
      settings.platformSyncScopes[prov] = select.value;
      markDirty();
    });
    platformScopeSelects.set(prov, select);

    row.append(title, select);
    scopesSubgroup.append(row);
  }
  gSync.append(scopesSubgroup);

  addText(gSync, "syncEndpoint", "HTTPS 同步服务地址", "https://example.com/tokenbar-sync");
  addText(gSync, "syncDeviceName", "本机设备名称", "例如：Workstation-Win11");

  const tokenRow = el("label", "setting-row stacked");
  tokenRow.append(el("span", "setting-title", "设备访问令牌"));
  const tokenInput = el("input", "fluent-input full-input");
  tokenInput.type = "password";
  tokenInput.autocomplete = "new-password";
  tokenInput.placeholder = "留空则保留已加密保存的令牌";
  tokenInput.addEventListener("input", markDirty);
  tokenRow.append(tokenInput);
  gSync.append(tokenRow);

  const syncNote = el("div", "settings-note-row");
  syncNote.append(
    el("span", "", "会话标题、Prompt、模型输出与本地路径不会上传；访问令牌通过 Windows DPAPI 本机加密存储。"),
    el("span", "secondary", data.syncStatus || "同步未启用"),
  );
  gSync.append(syncNote);

  /* Group 5: 本地目录与高级 */
  const gLocal = groupCard("本地目录与高级", "folder");
  addText(gLocal, "codexHome", "Codex 数据目录");
  addText(gLocal, "claudeHome", "Claude Code 数据目录");
  addText(gLocal, "grokHome", "Grok Build 数据目录");
  addText(gLocal, "antigravityHome", "Antigravity 数据目录");
  addText(gLocal, "codexBinary", "Codex 可执行文件路径（.exe）");
  addSwitch(
    gLocal,
    "memoryEnabled",
    "接收本机 Codex Memory 指标",
    "监听 http://127.0.0.1:4318/v1/metrics OTLP/HTTP JSON 导出",
  );
  const localNote = el("div", "settings-note-row");
  localNote.append(
    el("span", "", "路径留空时自动读取客户端环境变量与用户主目录；用量按 UTC 日期聚合。"),
    el("span", "secondary", data.memoryStatus),
  );
  gLocal.append(localNote);

  /* Sticky Bottom Save Action Bar */
  const actionBar = el("div", "settings-action-bar");
  const hint = el("span", "muted small", "保存后立即应用主题与刷新策略");
  const saveBtn = el("button", "primary-btn", "保存设置");
  saveBtn.type = "submit";
  actionBar.append(hint, saveBtn);

  form.append(scroll, actionBar);
  form.addEventListener("submit", async event => {
    event.preventDefault();
    saveBtn.disabled = true;
    saveBtn.textContent = "保存中…";
    try {
      for (const [key, control] of controls) {
        const value =
          control instanceof HTMLInputElement && control.type === "checkbox"
            ? control.checked
            : typeof settings[key] === "number"
              ? Number(control.value)
              : control.value.trim();
        Object.assign(settings, { [key]: value });
      }
      const nextScopes: Record<string, string> = { ...(settings.platformSyncScopes ?? {}) };
      for (const [prov, sel] of platformScopeSelects) {
        nextScopes[prov] = sel.value;
      }
      settings.platformSyncScopes = nextScopes;
      userChoseLocalAll.antigravity = nextScopes.antigravity === "local";
      delete viewingAccountId.antigravity;
      delete viewingRemoteDevice.antigravity;
      console.info("[panel-ui] save settings", {
        theme: settings.theme,
        refreshSeconds: settings.refreshSeconds,
        companionMode: settings.companionMode,
        platformSyncScopes: settings.platformSyncScopes,
      });
      await invoke("save_settings", { settings, syncToken: tokenInput.value || null });
      tokenInput.value = "";
      settingsDirty = false;
      view = "dashboard";
      render();
      notify("设置已保存");
    } catch (error) {
      console.error("[panel-ui] save settings failed", error);
      notify(error);
      saveBtn.disabled = false;
      saveBtn.textContent = "保存设置";
    }
  });

  frag.append(form);
  return frag;
}

/* Bottom Statusbar */
function footerBar(): HTMLElement {
  const footer = el("footer", "statusbar");
  const left = el("div", "status-left");
  left.setAttribute("role", "status");
  left.append(
    el("span", data?.refreshing ? "status-dot refreshing" : "status-dot"),
    el("span", "", data?.refreshing ? "正在刷新统计…" : age(data?.snapshot?.generatedAtMs)),
  );

  const refreshBtn = button(
    "刷新",
    () => {
      console.info("[panel-ui] manual refresh");
      return invoke("refresh_dashboard");
    },
    data?.refreshing ? "refresh-btn spinning" : "refresh-btn",
    icon("refresh", 13),
  );
  refreshBtn.disabled = data?.refreshing ?? true;

  footer.append(left, refreshBtn);
  return footer;
}

function render() {
  if (panelHidden) {
    pendingRender = true;
    return;
  }
  pendingRender = false;
  const enabled = enabledPlatforms();
  if (enabled.length > 0 && !enabled.includes(platform)) platform = enabled[0];
  document.documentElement.dataset.theme = data?.settings.theme ?? "system";
  document.documentElement.dataset.provider = platform;

  const prevMain = document.querySelector(".content");
  const savedScroll = prevMain?.scrollTop ?? 0;

  if (view === "settings") {
    app.replaceChildren(titlebar(), settingsShell(), footerBar());
    return;
  }
  if (view === "session") {
    app.replaceChildren(titlebar(), sessionDetailShell(), footerBar());
    return;
  }
  app.replaceChildren(titlebar(), dashboardView(), footerBar());
  document.querySelector(".content")?.scrollTo(0, savedScroll);
}

function update(next: Dashboard) {
  data = next;
  if (panelHidden) {
    pendingRender = true;
    return;
  }
  if ((view === "settings" && settingsDirty) || view === "session") {
    document.querySelector(".statusbar")?.replaceWith(footerBar());
    return;
  }
  render();
}

/* Global Click-Outside & Keyboard Shortcuts */
document.addEventListener("mousedown", event => {
  if (!scopeMenuOpen) return;
  const target = event.target as HTMLElement;
  if (!target.closest(".scope-dropdown")) {
    scopeMenuOpen = false;
    const dropdown = document.querySelector(".scope-dropdown");
    dropdown?.classList.remove("open");
    dropdown?.querySelector(".scope-trigger")?.setAttribute("aria-expanded", "false");
    const menu = dropdown?.querySelector<HTMLElement>(".scope-menu");
    if (menu) menu.hidden = true;
  }
});

window.addEventListener("keydown", event => {
  if (event.ctrlKey && event.key.toLowerCase() === "r") {
    event.preventDefault();
    void invoke("refresh_dashboard");
    return;
  }
  if (event.ctrlKey && event.key === ",") {
    event.preventDefault();
    view = "settings";
    settingsDirty = false;
    render();
    return;
  }
  if (event.key === "Escape") {
    if (scopeMenuOpen) {
      scopeMenuOpen = false;
      render();
      return;
    }
    if (view !== "dashboard") {
      view = "dashboard";
      settingsDirty = false;
      render();
    } else {
      setPanelHidden(true);
      void getCurrentWindow().hide();
    }
  }
});

document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    setPanelHidden(true);
  } else {
    setPanelHidden(false);
  }
});

window.addEventListener("focus", () => {
  setPanelHidden(false);
});

document.documentElement.dataset.paused = panelHidden ? "true" : "false";
if (!panelHidden) {
  render();
}

async function start() {
  const visible = await getCurrentWindow()
    .isVisible()
    .catch(() => !document.hidden);
  setPanelHidden(!visible);
  await listen<boolean>("panel-visibility", event => {
    setPanelHidden(!event.payload);
  });
  await listen("panel-opened", () => {
    setPanelHidden(false);
  });
  await listen<Dashboard>("dashboard-updated", event => update(event.payload));
  await listen("open-settings", () => {
    view = "settings";
    settingsDirty = false;
    setPanelHidden(false);
    render();
  });
  await listen<Platform>("open-platform", event => {
    platform = event.payload;
    delete viewingRemoteDevice[event.payload];
    delete viewingAccountId[event.payload];
    view = "dashboard";
    settingsDirty = false;
    setPanelHidden(false);
    render();
  });
  platform = await invoke<Platform>("get_active_platform");
  update(await invoke<Dashboard>("get_dashboard"));
}

void start().catch(error => {
  console.error("[panel-ui] initialization failed", error);
  const err = el("div", "notice-banner error", `应用初始化失败：${String(error)}`);
  app.append(err);
});
