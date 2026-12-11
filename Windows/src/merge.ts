// Rebuild the display from local data plus the newest compatible device snapshots, as on macOS.
import type {
  AccountQuotaEntry,
  AccountSource,
  Day,
  Platform,
  Quota,
  Remote,
  Request,
  Session,
  Snapshot,
  Source,
  Tokens,
  Totals,
} from "./model";
import { generationSample } from "./performance";

export interface DiscoveredAccount {
  accountId: string;
  accountLabel: string;
  isActiveLocal: boolean;
  hasLocalData: boolean;
  remoteDeviceNames: string[];
  lastSeenAtMs?: number;
  cachedQuota?: Quota;
}

export interface PlatformAccountDiscovery {
  accounts: DiscoveredAccount[];
  activeAccount?: DiscoveredAccount;
  legacyRemotes: Remote[];
}

const latestDate = (snapshot: Snapshot) => snapshot.days.map(d => d.date).sort().at(-1);

export function dedupedRemotes(remotes: Remote[]): Remote[] {
  const latest = new Map<string, Remote>();
  for (const remote of remotes) {
    const id = remote.deviceId.toLowerCase();
    const previous = latest.get(id);
    if (!previous || remote.snapshot.generatedAtMs > previous.snapshot.generatedAtMs) latest.set(id, remote);
  }
  return [...latest.values()]
    .filter(r => r.snapshot.schemaVersion > 0)
    .sort((a, b) => a.deviceName.localeCompare(b.deviceName, "zh-CN") || a.deviceId.localeCompare(b.deviceId));
}

export function remoteDeviceSnapshot(local: Snapshot | undefined, remote: Remote): Snapshot {
  const snap = structuredClone(remote.snapshot);
  const deviceId = remote.deviceId.toLowerCase();
  snap.sessions = (snap.sessions ?? []).map(session => ({
    ...session,
    deviceId,
    deviceName: remote.deviceName,
  }));
  if (!snap.pricingCatalog && local?.pricingCatalog) {
    snap.pricingCatalog = structuredClone(local.pricingCatalog);
  }
  return snap;
}

export function currentRemotes(local: Snapshot, remotes: Remote[]): Remote[] {
  const latest = new Map<string, Remote>();
  for (const remote of remotes) {
    const id = remote.deviceId.toLowerCase();
    const previous = latest.get(id);
    if (!previous || remote.snapshot.generatedAtMs > previous.snapshot.generatedAtMs) latest.set(id, remote);
  }
  const day = latestDate(local);
  return [...latest.values()].filter(
    r => day && r.snapshot.schemaVersion > 0 && r.snapshot.timezone === local.timezone && latestDate(r.snapshot) === day,
  );
}

function sum(values: number[]): number {
  return values.reduce(
    (total, value) => (Number.isFinite(value) && value > 0 ? Math.min(Number.MAX_VALUE, total + value) : total),
    0,
  );
}

function sumTokens(values: Tokens[]): Tokens {
  const total: Tokens = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 };
  for (const key of Object.keys(total) as Array<keyof Tokens>) total[key] = sum(values.map(v => v[key]));
  return total;
}

function sumTotals(values: Totals[]): Totals {
  let generated = 0,
    seconds = 0,
    firstTokenTotal = 0,
    samples = 0;
  for (const value of values) {
    const sample = generationSample(value);
    if (sample) {
      generated += sample.generatedTokens;
      seconds += sample.durationMs / 1000;
    }
    if (value.firstTokenSampleCount && value.firstTokenSampleCount > 0 && value.averageTimeToFirstTokenMs != null) {
      samples += value.firstTokenSampleCount;
      firstTokenTotal += value.firstTokenSampleCount * value.averageTimeToFirstTokenMs;
    }
  }
  return {
    tokens: sumTokens(values.map(v => v.tokens)),
    costUsd: sum(values.map(v => v.costUsd)),
    sessionCount: sum(values.map(v => v.sessionCount)),
    requestCount: sum(values.map(v => v.requestCount)),
    tokenCosts:
      values.length && values.every(v => v.tokenCosts != null) ? sumTokens(values.map(v => v.tokenCosts!)) : undefined,
    averageGenerationTokensPerSecond: seconds > 0 ? generated / seconds : undefined,
    generationMetrics: seconds > 0 ? { generatedTokens: generated, durationMs: seconds * 1000 } : undefined,
    averageTimeToFirstTokenMs: samples > 0 ? firstTokenTotal / samples : undefined,
    firstTokenSampleCount: samples || undefined,
  };
}

function mergeDays(days: Day[], allowed: Set<string>): Day[] {
  const groups = new Map<string, Day[]>();
  for (const day of days) {
    if (allowed.has(day.date)) groups.set(day.date, [...(groups.get(day.date) ?? []), day]);
  }
  return [...groups]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([date, values]) => {
      const modelGroups = new Map<string, Day["models"]>();
      for (const model of values.flatMap(v => v.models ?? [])) {
        const key = JSON.stringify([model.platform || "codex", model.model, model.provider || ""]);
        modelGroups.set(key, [...(modelGroups.get(key) ?? []), model]);
      }
      const models = [...modelGroups.values()].map(group => ({
        ...group[0],
        platform: group[0].platform || "codex",
        tokens: sumTokens(group.map(m => m.tokens)),
        costUsd: sum(group.map(m => m.costUsd)),
        sessionCount: sum(group.map(m => m.sessionCount ?? 0)),
        requestCount: sum(group.map(m => m.requestCount ?? 0)),
      }));
      return { ...sumTotals(values), date, models };
    });
}

function rangeTotals(value: { days: Day[]; rangeTotals?: Totals }, allowed: Set<string>): Totals {
  return value.rangeTotals && value.days.every(d => allowed.has(d.date))
    ? value.rangeTotals
    : sumTotals(mergeDays(value.days, allowed));
}

function mergeWeekly(ranges: Array<Source["weeklySinceReset"]>, target?: number): Source["weeklySinceReset"] {
  if (!target) return undefined;
  const matching = ranges.filter(r => r?.startedAtMs === target);
  return matching.length ? { startedAtMs: target, totals: sumTotals(matching.map(r => r!.totals)) } : undefined;
}

export function mergedSnapshot(local: Snapshot, remotes: Remote[]): Snapshot {
  const compatible = currentRemotes(local, remotes);
  if (!compatible.length) return structuredClone(local);
  const snapshots = [local, ...compatible.map(r => r.snapshot)];
  const allowed = new Set(local.days.map(d => d.date));
  const sources = [...new Set(snapshots.flatMap(s => s.sources.map(s => s.platform)))].sort().map(platform => {
    const candidates = snapshots.flatMap(s => s.sources.filter(s => s.platform === platform));
    const localPlatformSource = local.sources.find(s => s.platform === platform);
    const target = localPlatformSource?.weeklySinceReset?.startedAtMs;
    return {
      platform,
      today: sumTotals(candidates.map(s => s.today)),
      days: mergeDays(candidates.flatMap(s => s.days), allowed),
      rangeTotals: sumTotals(candidates.map(s => rangeTotals(s, allowed))),
      weeklySinceReset: mergeWeekly(candidates.map(s => s.weeklySinceReset), target),
      activeAccountId: localPlatformSource?.activeAccountId,
      accounts: localPlatformSource?.accounts ? structuredClone(localPlatformSource.accounts) : undefined,
    };
  });
  const sessions = [
    ...structuredClone(local.sessions),
    ...compatible.flatMap(remote =>
      remote.snapshot.sessions.map(session => ({
        ...structuredClone(session),
        deviceId: remote.deviceId.toLowerCase(),
        deviceName: remote.deviceName,
      })),
    ),
  ];
  sessions.sort((a, b) => b.endedAtMs - a.endedAtMs || a.platform.localeCompare(b.platform) || a.id.localeCompare(b.id));
  return {
    ...structuredClone(local),
    today: sumTotals(snapshots.map(s => s.today)),
    days: mergeDays(snapshots.flatMap(s => s.days), allowed),
    rangeTotals: sumTotals(snapshots.map(s => rangeTotals(s, allowed))),
    sources,
    sessions,
    weeklySinceReset: mergeWeekly(
      snapshots.map(s => s.weeklySinceReset),
      local.weeklySinceReset?.startedAtMs,
    ),
  };
}

function upsertDiscoveredAccount(
  map: Map<string, DiscoveredAccount>,
  accountId: string,
  accountLabel: string,
): DiscoveredAccount {
  const existing = map.get(accountId);
  if (existing) {
    if (accountLabel && (!existing.accountLabel || existing.accountLabel === existing.accountId)) {
      existing.accountLabel = accountLabel;
    }
    return existing;
  }
  const created: DiscoveredAccount = {
    accountId,
    accountLabel: accountLabel || accountId,
    isActiveLocal: false,
    hasLocalData: false,
    remoteDeviceNames: [],
  };
  map.set(accountId, created);
  return created;
}

export function discoverPlatformAccounts(
  local: Snapshot | undefined,
  remotes: Remote[],
  platform: Platform,
  quotaAccounts?: AccountQuotaEntry[],
): PlatformAccountDiscovery {
  const byId = new Map<string, DiscoveredAccount>();
  const localSource = local?.sources.find(s => s.platform === platform);
  const quotaHasActive = Boolean(quotaAccounts?.some(q => q.isActive));

  for (const acct of localSource?.accounts ?? []) {
    if (!acct.accountId) continue;
    const entry = upsertDiscoveredAccount(byId, acct.accountId, acct.accountLabel);
    entry.hasLocalData = true;
    if (!quotaHasActive && localSource?.activeAccountId === acct.accountId) {
      entry.isActiveLocal = true;
    }
  }

  if (platform === "antigravity" && quotaAccounts) {
    for (const qa of quotaAccounts) {
      if (!qa.accountId) continue;
      const entry = upsertDiscoveredAccount(byId, qa.accountId, qa.accountLabel);
      if (qa.accountLabel) entry.accountLabel = qa.accountLabel;
      if (qa.isActive) entry.isActiveLocal = true;
      entry.lastSeenAtMs = Math.max(entry.lastSeenAtMs ?? 0, qa.lastSeenAtMs || 0);
      if (qa.quota) entry.cachedQuota = qa.quota;
    }
  }

  const legacyRemotes: Remote[] = [];
  for (const remote of dedupedRemotes(remotes)) {
    const remoteSource = remote.snapshot.sources.find(s => s.platform === platform);
    const remoteAccounts = remoteSource?.accounts ?? [];
    if (remoteAccounts.length > 0) {
      for (const rAcct of remoteAccounts) {
        if (!rAcct.accountId) continue;
        const entry = upsertDiscoveredAccount(byId, rAcct.accountId, rAcct.accountLabel);
        if (!entry.remoteDeviceNames.includes(remote.deviceName)) {
          entry.remoteDeviceNames.push(remote.deviceName);
        }
      }
      continue;
    }
    if (remoteSource?.activeAccountId) continue;
    const hasPlatformData =
      Boolean(remoteSource) ||
      (remote.snapshot.sessions ?? []).some(s => s.platform === platform) ||
      !remote.snapshot.sources.some(s => (s.accounts?.length ?? 0) > 0 || Boolean(s.activeAccountId));
    if (hasPlatformData) {
      legacyRemotes.push(remote);
    }
  }

  const accounts = [...byId.values()].sort((a, b) => {
    if (a.isActiveLocal !== b.isActiveLocal) return a.isActiveLocal ? -1 : 1;
    const aLocal = a.hasLocalData || Boolean(a.cachedQuota);
    const bLocal = b.hasLocalData || Boolean(b.cachedQuota);
    if (aLocal !== bLocal) return aLocal ? -1 : 1;
    if ((b.lastSeenAtMs ?? 0) !== (a.lastSeenAtMs ?? 0)) {
      return (b.lastSeenAtMs ?? 0) - (a.lastSeenAtMs ?? 0);
    }
    return a.accountLabel.localeCompare(b.accountLabel, "zh-CN");
  });

  return {
    accounts,
    activeAccount: accounts.find(a => a.isActiveLocal),
    legacyRemotes,
  };
}

function requestHasAccount(request: Request, accountId: string): boolean {
  if (request.accountId === accountId) return true;
  return Boolean(request.contributions?.some(c => requestHasAccount(c, accountId)));
}

function requestHasAnyAccount(request: Request): boolean {
  if (request.accountId) return true;
  return Boolean(request.contributions?.some(requestHasAnyAccount));
}

function sessionMatchesAccount(session: Session, accountId: string, untaggedFallback: boolean): boolean {
  if (session.accountId === accountId) return true;
  if (session.requests.some(r => requestHasAccount(r, accountId))) return true;
  if (session.accountId === "mixed") {
    return !session.requests.some(requestHasAnyAccount);
  }
  return !session.accountId && untaggedFallback;
}

export function accountScopedSnapshot(
  local: Snapshot | undefined,
  remotes: Remote[],
  platform: Platform,
  accountId: string,
  syncEnabled: boolean,
  allowUntaggedLocal = false,
): Snapshot | undefined {
  if (!local) return undefined;
  const localSource = local.sources.find(s => s.platform === platform);
  const localHasAccounts = (localSource?.accounts?.length ?? 0) > 0;
  const localAcctSource = localSource?.accounts?.find(a => a.accountId === accountId);
  const untaggedLocalActiveFallback =
    !localHasAccounts && (localSource?.activeAccountId === accountId || allowUntaggedLocal);

  const compatibleRemotes = syncEnabled ? currentRemotes(local, remotes) : [];
  const matchingRemotes: Array<{ remote: Remote; acct: AccountSource }> = [];
  for (const remote of compatibleRemotes) {
    const rSource = remote.snapshot.sources.find(s => s.platform === platform);
    const rAcct = rSource?.accounts?.find(a => a.accountId === accountId);
    if (rAcct) matchingRemotes.push({ remote, acct: rAcct });
  }

  let fallbackRemoteOnly = false;
  if (!localAcctSource && !untaggedLocalActiveFallback && matchingRemotes.length === 0 && syncEnabled) {
    for (const remote of dedupedRemotes(remotes)) {
      const rSource = remote.snapshot.sources.find(s => s.platform === platform);
      const rAcct = rSource?.accounts?.find(a => a.accountId === accountId);
      if (rAcct) {
        matchingRemotes.push({ remote, acct: rAcct });
        fallbackRemoteOnly = true;
      }
    }
  }

  const candidates: AccountSource[] = [];
  if (localAcctSource) {
    candidates.push(localAcctSource);
  } else if (untaggedLocalActiveFallback && localSource) {
    candidates.push({
      accountId,
      accountLabel: accountId,
      today: localSource.today,
      rangeTotals: localSource.rangeTotals,
      weeklySinceReset: localSource.weeklySinceReset,
      days: localSource.days,
    });
  }
  for (const item of matchingRemotes) {
    candidates.push(item.acct);
  }

  const allowed =
    fallbackRemoteOnly || local.days.length === 0
      ? new Set(candidates.flatMap(c => c.days.map(d => d.date)))
      : new Set(local.days.map(d => d.date));

  const nextSources = local.sources.filter(s => s.platform !== platform).map(s => structuredClone(s));
  if (candidates.length > 0) {
    const target =
      localAcctSource?.weeklySinceReset?.startedAtMs ??
      candidates.find(c => c.weeklySinceReset)?.weeklySinceReset?.startedAtMs;
    nextSources.push({
      platform,
      activeAccountId: accountId,
      accounts: localSource?.accounts ? structuredClone(localSource.accounts) : undefined,
      today: sumTotals(candidates.map(c => c.today)),
      days: mergeDays(candidates.flatMap(c => c.days), allowed),
      rangeTotals: sumTotals(candidates.map(c => rangeTotals(c, allowed))),
      weeklySinceReset: mergeWeekly(candidates.map(c => c.weeklySinceReset), target),
    });
  }

  const localSessions = local.sessions
    .filter(s => s.platform !== platform || sessionMatchesAccount(s, accountId, untaggedLocalActiveFallback))
    .map(s => structuredClone(s));

  const remoteSessions = matchingRemotes.flatMap(({ remote }) =>
    (remote.snapshot.sessions ?? [])
      .filter(s => s.platform === platform && sessionMatchesAccount(s, accountId, false))
      .map(s => ({
        ...structuredClone(s),
        deviceId: remote.deviceId.toLowerCase(),
        deviceName: remote.deviceName,
      })),
  );

  const sessions = [...localSessions, ...remoteSessions].sort(
    (a, b) => b.endedAtMs - a.endedAtMs || a.platform.localeCompare(b.platform) || a.id.localeCompare(b.id),
  );

  return {
    ...structuredClone(local),
    sources: nextSources,
    sessions,
  };
}
