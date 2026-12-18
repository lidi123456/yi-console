// Pure statistics, date-range, unit-formatting, multi-host merge, chart & heatmap helpers.
// Kept free of DOM/React/i18n imports so Node unit tests can import it directly.

import { offlineBuiltinAgentIds, type AcpAgentInfo, type AgentInfo, type Usage } from './types.ts';

export type StatsRangePreset = 'today' | '7d' | '30d' | '90d' | '365d' | 'all' | 'custom';

export const HEATMAP_DAYS = 365;
export const HEATMAP_WEEKS = 53;
export const HEATMAP_RANGE: StatsRange = { preset: '365d' };

export interface StatsRange {
  preset: StatsRangePreset;
  from?: string;
  to?: string;
}

export interface StatsSummary {
  sessions: number;
  messages: number;
  activeDays: number;
  cacheHitRate: number | null;
  topModel: string | null;
  topModelAgent?: string | null;
  topModelTool: string | null;
}

export interface StatsProjectRaw {
  cwd: string;
  weight: number;
}

export interface HostStatsData {
  daily: { day: string; agent?: string; tool: string; usage: Usage }[];
  totals: Record<string, Usage>;
  models?: Record<string, Record<string, number>>;
  modelUnits?: Record<string, Record<string, 'tokens' | 'credits'>>;
  fromLogs?: string[];
  summary?: StatsSummary;
  projects?: StatsProjectRaw[];
  range?: { from: string | null; to: string | null; all: boolean };
}

export interface ProjectOption {
  key: string;
  hostId: string;
  hostName: string;
  cwd: string;
  label: string;
  baseName: string;
  weight: number;
}

export interface ModelRankItem {
  tool: string;
  model: string;
  value: number;
  unit: 'tokens' | 'credits';
  share: number;
}

export interface MergedStats {
  daily: { day: string; tool: string; usage: Usage }[];
  byDayTool: Record<string, Record<string, Usage>>;
  totals: Record<string, Usage>;
  tools: string[];
  totalTokens: number;
  totalCredits: number;
  totalCostUsd: number;
  activeDays: number;
  cacheHitRate: number | null;
  sessions: number | null;
  messages: number | null;
  topModel: string | null;
  topModelTool: string | null;
  modelRanking: ModelRankItem[];
  projects: ProjectOption[];
  fromLogs: boolean;
  hasLegacyDaemon: boolean;
}

export interface ChartBucket {
  key: string;
  label: string;
  rangeText: string;
  byTool: Record<string, number>;
  total: number;
}

export interface HeatmapCell {
  day: string;
  col: number;
  row: number;
  inRange: boolean;
  hidden: boolean;
  future: boolean;
  tokens: number;
  credits: number;
  costUsd: number;
  byTool: Record<string, Usage>;
  level: 0 | 1 | 2 | 3 | 4;
}

export interface HeatmapGrid {
  weeks: number;
  cells: HeatmapCell[];
  monthLabels: { col: number; month: number; year: number }[];
  maxTokens: number;
  maxCredits: number;
}

export const ZERO_USAGE: Usage = {
  inputTokens: 0,
  outputTokens: 0,
  cacheReadTokens: 0,
  cacheWriteTokens: 0,
  costUsd: 0,
  credits: 0,
};

export const TOOL_VAR: Record<string, string> = {
  ...Object.fromEntries(offlineBuiltinAgentIds().map((id) => [id, `var(--c-${id}, var(--text-3))`])),
  acp: 'var(--c-acp)',
  shell: 'var(--c-shell)',
};

export function usageToolColor(key: string, acpAgents?: readonly AcpAgentInfo[], agents?: readonly AgentInfo[]): string {
  const live = agents?.find((a) => a.id === key);
  if (live?.color) return live.color;
  if (key.startsWith('acp:')) {
    const id = key.slice(4);
    const agent = acpAgents?.find((a) => a.id === id);
    return agent?.color || 'var(--c-acp)';
  }
  if (TOOL_VAR[key]) return TOOL_VAR[key];
  return /^[a-z0-9][a-z0-9_-]*$/.test(key) ? `var(--c-${key}, var(--text-3))` : 'var(--text-3)';
}

export function tokensOf(u: Usage): number {
  return u.inputTokens + u.outputTokens + u.cacheReadTokens + u.cacheWriteTokens;
}

export function addUsage(acc: Usage, u: Usage): Usage {
  return {
    inputTokens: acc.inputTokens + u.inputTokens,
    outputTokens: acc.outputTokens + u.outputTokens,
    cacheReadTokens: acc.cacheReadTokens + u.cacheReadTokens,
    cacheWriteTokens: acc.cacheWriteTokens + u.cacheWriteTokens,
    costUsd: acc.costUsd + u.costUsd,
    credits: acc.credits + u.credits,
  };
}

/** Format token counts cleanly across k / M / B / T scales without showing huge M numbers */
export function fmtTokens(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return '0';
  if (n >= 999_950_000_000) return `${(n / 1e12).toFixed(n >= 1e13 ? 1 : 2)}T`;
  if (n >= 999_950_000) return `${(n / 1e9).toFixed(n >= 1e10 ? 1 : 2)}B`;
  if (n >= 999_950) return `${(n / 1e6).toFixed(1)}M`;
  if (n >= 1e3) return `${(n / 1e3).toFixed(1)}k`;
  return String(Math.round(n));
}

export function dayKey(d: Date): string {
  return `${String(d.getFullYear()).padStart(4, '0')}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
}

function parseDayUtc(day: string): Date {
  const m = /^(\d{4,})-(\d{2})-(\d{2})$/.exec(day);
  if (!m) return new Date(NaN);
  const dt = new Date(0);
  // Use setUTCFullYear so years 0000-0099 are not shifted to 1900-1999 by Date.UTC
  dt.setUTCFullYear(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
  dt.setUTCHours(12, 0, 0, 0);
  return dt;
}

export function isValidDay(day: string | undefined): day is string {
  if (!day || !/^\d{4}-\d{2}-\d{2}$/.test(day)) return false;
  const dt = parseDayUtc(day);
  if (Number.isNaN(dt.getTime())) return false;
  const round = `${String(dt.getUTCFullYear()).padStart(4, '0')}-${String(dt.getUTCMonth() + 1).padStart(2, '0')}-${String(dt.getUTCDate()).padStart(2, '0')}`;
  return round === day;
}

export function shiftDay(day: string, deltaDays: number): string {
  const dt = parseDayUtc(day);
  dt.setUTCDate(dt.getUTCDate() + deltaDays);
  const y = dt.getUTCFullYear();
  if (!Number.isFinite(y) || y < 0) return '0000-01-01';
  return `${String(y).padStart(4, '0')}-${String(dt.getUTCMonth() + 1).padStart(2, '0')}-${String(dt.getUTCDate()).padStart(2, '0')}`;
}

export function dayDiff(from: string, to: string): number {
  return Math.round((parseDayUtc(to).getTime() - parseDayUtc(from).getTime()) / 86_400_000);
}

/** 0 = Monday .. 6 = Sunday */
export function weekdayMon0(day: string): number {
  return (parseDayUtc(day).getUTCDay() + 6) % 7;
}

export function enumerateDays(from: string, to: string, maxDays = 2000): string[] {
  if (!isValidDay(from) || !isValidDay(to)) return [];
  const count = dayDiff(from, to) + 1;
  if (count <= 0) return [];
  const capped = Math.min(count, maxDays);
  const start = count > maxDays ? shiftDay(to, -(maxDays - 1)) : from;
  const out: string[] = [];
  for (let i = 0; i < capped; i++) out.push(shiftDay(start, i));
  return out;
}

export function resolveRangeBounds(
  range: StatsRange,
  today = dayKey(new Date()),
): { from: string | null; to: string; all: boolean; spanDays: number | null; key: string } {
  if (range.preset === 'all') {
    return { from: null, to: today, all: true, spanDays: null, key: 'all' };
  }
  if (range.preset === 'today') {
    return { from: today, to: today, all: false, spanDays: 1, key: 'today' };
  }
  if (range.preset === '7d') {
    const from = shiftDay(today, -6);
    return { from, to: today, all: false, spanDays: 7, key: '7d' };
  }
  if (range.preset === '30d') {
    const from = shiftDay(today, -29);
    return { from, to: today, all: false, spanDays: 30, key: '30d' };
  }
  if (range.preset === '90d') {
    const from = shiftDay(today, -89);
    return { from, to: today, all: false, spanDays: 90, key: '90d' };
  }
  if (range.preset === '365d') {
    const from = shiftDay(today, -364);
    return { from, to: today, all: false, spanDays: 365, key: '365d' };
  }
  // Custom
  let from = isValidDay(range.from) ? range.from : shiftDay(today, -29);
  let to = isValidDay(range.to) ? range.to : today;
  if (from > to) [from, to] = [to, from];
  return {
    from,
    to,
    all: false,
    spanDays: dayDiff(from, to) + 1,
    key: `custom:${from}:${to}`,
  };
}

export type QuickCustomKind = 'thisWeek' | 'lastWeek' | 'thisMonth' | 'lastMonth' | 'last90';

export function quickCustomRange(kind: QuickCustomKind, today = dayKey(new Date())): { from: string; to: string } {
  if (kind === 'thisWeek') {
    return { from: shiftDay(today, -weekdayMon0(today)), to: today };
  }
  if (kind === 'lastWeek') {
    const thisMon = shiftDay(today, -weekdayMon0(today));
    return { from: shiftDay(thisMon, -7), to: shiftDay(thisMon, -1) };
  }
  if (kind === 'thisMonth') {
    return { from: `${today.slice(0, 7)}-01`, to: today };
  }
  if (kind === 'lastMonth') {
    const firstThisMonth = `${today.slice(0, 7)}-01`;
    const lastPrev = shiftDay(firstThisMonth, -1);
    return { from: `${lastPrev.slice(0, 7)}-01`, to: lastPrev };
  }
  return { from: shiftDay(today, -89), to: today };
}

export function formatRangeShort(range: StatsRange, today = dayKey(new Date())): string {
  if (range.preset !== 'custom') return '';
  const b = resolveRangeBounds(range, today);
  if (!b.from) return '';
  const sameYear = b.from.slice(0, 4) === b.to.slice(0, 4) && b.to.slice(0, 4) === today.slice(0, 4);
  return sameYear ? `${b.from.slice(5)} ~ ${b.to.slice(5)}` : `${b.from} ~ ${b.to}`;
}

export function buildStatsRpcParams(
  range: StatsRange,
  cwd?: string,
  today = dayKey(new Date()),
  tzOffset = -new Date().getTimezoneOffset(),
): Record<string, unknown> {
  const base: Record<string, unknown> = { tzOffset };
  if (cwd) base.cwd = cwd;
  if (range.preset === 'today') return { ...base, days: 1 };
  if (range.preset === '7d') return { ...base, days: 7 };
  if (range.preset === '30d') return { ...base, days: 30 };
  if (range.preset === '90d') return { ...base, days: 90 };
  if (range.preset === '365d') return { ...base, days: 365 };
  if (range.preset === 'all') return { ...base, all: true, days: 3650 };
  const b = resolveRangeBounds(range, today);
  const days = Math.max(1, dayDiff(b.from!, today) + 1);
  return { ...base, from: b.from, to: b.to, days };
}

/** Older daemons ignore `from` / `to` / `all` and omit `raw.range`; slice `daily` & recompute `totals` locally */
export function normalizeHostStats(
  raw: HostStatsData,
  range: StatsRange,
  today = dayKey(new Date()),
): HostStatsData {
  if (raw.range) return raw;
  const b = resolveRangeBounds(range, today);
  if (b.all) return raw;
  const daily = raw.daily.filter((r) => r.day >= b.from! && r.day <= b.to);
  const totals: Record<string, Usage> = {};
  for (const r of daily) {
    const key = r.agent || r.tool;
    totals[key] = addUsage(totals[key] ?? ZERO_USAGE, r.usage);
  }
  return { ...raw, daily, totals };
}

function shortPathSimple(p: string, home?: string): string {
  if (home && p.startsWith(home)) return '~' + p.slice(home.length);
  return p;
}

function baseNameSimple(p: string): string {
  const parts = p.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? p;
}

export function filterStatsHosts<T extends { config: { id: string } }>(
  hosts: readonly T[],
  hostFilterId: string | null,
): T[] {
  if (!hostFilterId) return [...hosts];
  const match = hosts.filter((h) => h.config.id === hostFilterId);
  return match.length > 0 ? match : [...hosts];
}

export function projectHostId(projectKey: string | null): string | null {
  if (!projectKey) return null;
  const sep = projectKey.indexOf('::');
  return sep > 0 ? projectKey.slice(0, sep) : null;
}

export function nextProjectKeyOnHostChange(
  projectKey: string | null,
  nextHostId: string | null,
): string | null {
  if (!projectKey || nextHostId === null) return null;
  return projectHostId(projectKey) === nextHostId ? projectKey : null;
}

export function reconcileProjectKeyForHost(
  projectKey: string | null,
  hostFilterId: string | null,
  connectedHostIds: readonly string[],
): string | null {
  const hid = projectHostId(projectKey);
  if (!hid) return null;
  if (!connectedHostIds.includes(hid)) return null;
  if (hostFilterId && hid !== hostFilterId) return null;
  return projectKey;
}

export function resolveSelectedProject(
  projectKey: string | null,
  projects: readonly ProjectOption[],
  hosts: ReadonlyArray<{ config: { id: string; name: string }; status: { hello?: { home?: string } } }>,
): ProjectOption | null {
  if (!projectKey) return null;
  const existing = projects.find((p) => p.key === projectKey);
  if (existing) return existing;
  const sep = projectKey.indexOf('::');
  if (sep <= 0) return null;
  const hostId = projectKey.slice(0, sep);
  const cwd = projectKey.slice(sep + 2);
  if (!cwd) return null;
  const host = hosts.find((h) => h.config.id === hostId);
  const home = host?.status.hello?.home;
  return {
    key: projectKey,
    hostId,
    hostName: host?.config.name ?? hostId,
    cwd,
    label: shortPathSimple(cwd, home),
    baseName: baseNameSimple(cwd) || cwd,
    weight: 0,
  };
}

export function mergeHostStats(
  entries: Array<{ hostId: string; hostName: string; home?: string; data: HostStatsData }>,
  range: StatsRange,
  today = dayKey(new Date()),
): MergedStats {
  const byDayTool: Record<string, Record<string, Usage>> = {};
  const totals: Record<string, Usage> = {};
  const tokenModelsMap: Record<string, Record<string, number>> = {};
  const creditModelsMap: Record<string, Record<string, number>> = {};
  const projects: ProjectOption[] = [];
  let fromLogs = false;
  let hasLegacyDaemon = false;

  let sessionsSum = 0;
  let messagesSum = 0;
  let hasSummary = false;

  for (const entry of entries) {
    const data = normalizeHostStats(entry.data, range, today);
    if (data.fromLogs) fromLogs = true;
    else hasLegacyDaemon = true;

    for (const r of data.daily) {
      const key = r.agent || r.tool;
      const dayMap = (byDayTool[r.day] ??= {});
      dayMap[key] = addUsage(dayMap[key] ?? ZERO_USAGE, r.usage);
    }
    for (const [tool, u] of Object.entries(data.totals ?? {})) {
      totals[tool] = addUsage(totals[tool] ?? ZERO_USAGE, u);
    }
    for (const [tool, mMap] of Object.entries(data.models ?? {})) {
      const tu = data.totals?.[tool];
      const fallbackCredits = tu ? tokensOf(tu) === 0 && tu.credits > 0 : false;
      for (const [model, val] of Object.entries(mMap)) {
        if (val <= 0) continue;
        const unit = data.modelUnits?.[tool]?.[model] ?? (fallbackCredits ? 'credits' : 'tokens');
        const dstMap = unit === 'credits' ? creditModelsMap : tokenModelsMap;
        const dst = (dstMap[tool] ??= {});
        dst[model] = (dst[model] ?? 0) + val;
      }
    }
    for (const p of data.projects ?? []) {
      projects.push({
        key: `${entry.hostId}::${p.cwd}`,
        hostId: entry.hostId,
        hostName: entry.hostName,
        cwd: p.cwd,
        label: shortPathSimple(p.cwd, entry.home),
        baseName: baseNameSimple(p.cwd) || p.cwd,
        weight: p.weight,
      });
    }
    if (data.summary) {
      hasSummary = true;
      sessionsSum += data.summary.sessions;
      messagesSum += data.summary.messages;
    }
  }

  projects.sort((a, b) => b.weight - a.weight || a.cwd.localeCompare(b.cwd));

  const daily: { day: string; tool: string; usage: Usage }[] = [];
  let activeDays = 0;
  for (const day of Object.keys(byDayTool).sort()) {
    let dayActive = false;
    for (const [tool, usage] of Object.entries(byDayTool[day])) {
      daily.push({ day, tool, usage });
      if (tokensOf(usage) > 0 || usage.credits > 0 || usage.costUsd > 0) dayActive = true;
    }
    if (dayActive) activeDays++;
  }

  const tools = Object.keys(totals);
  let totalTokens = 0;
  let totalCredits = 0;
  let totalCostUsd = 0;
  let totalIn = 0;
  let totalCacheRead = 0;
  let totalCacheWrite = 0;

  for (const u of Object.values(totals)) {
    totalTokens += tokensOf(u);
    totalCredits += u.credits;
    totalCostUsd += u.costUsd;
    totalIn += u.inputTokens;
    totalCacheRead += u.cacheReadTokens;
    totalCacheWrite += u.cacheWriteTokens;
  }

  const cacheDenom = totalIn + totalCacheRead + totalCacheWrite;
  const cacheHitRate = cacheDenom > 0 ? totalCacheRead / cacheDenom : null;

  const tokenModels: Omit<ModelRankItem, 'share'>[] = [];
  const creditModels: Omit<ModelRankItem, 'share'>[] = [];
  for (const [tool, mMap] of Object.entries(tokenModelsMap)) {
    for (const [model, value] of Object.entries(mMap)) {
      if (value > 0) tokenModels.push({ tool, model, value, unit: 'tokens' });
    }
  }
  for (const [tool, mMap] of Object.entries(creditModelsMap)) {
    for (const [model, value] of Object.entries(mMap)) {
      if (value > 0) creditModels.push({ tool, model, value, unit: 'credits' });
    }
  }
  tokenModels.sort((a, b) => b.value - a.value);
  creditModels.sort((a, b) => b.value - a.value);
  const tokenModelSum = tokenModels.reduce((a, b) => a + b.value, 0) || 1;
  const creditModelSum = creditModels.reduce((a, b) => a + b.value, 0) || 1;

  const modelRanking: ModelRankItem[] = [
    ...tokenModels.map((m) => ({ ...m, share: m.value / tokenModelSum })),
    ...creditModels.map((m) => ({ ...m, share: m.value / creditModelSum })),
  ];

  const primary: ModelRankItem | undefined = modelRanking[0];
  let topModel: string | null = primary?.model ?? null;
  let topModelTool: string | null = primary?.tool ?? null;
  if (!topModel) {
    for (const entry of entries) {
      if (entry.data.summary?.topModel) {
        topModel = entry.data.summary.topModel;
        topModelTool = entry.data.summary.topModelAgent ?? entry.data.summary.topModelTool ?? null;
        break;
      }
    }
  }

  return {
    daily,
    byDayTool,
    totals,
    tools,
    totalTokens,
    totalCredits,
    totalCostUsd,
    activeDays,
    cacheHitRate,
    sessions: hasSummary ? sessionsSum : null,
    messages: hasSummary ? messagesSum : null,
    topModel,
    topModelTool,
    modelRanking,
    projects,
    fromLogs,
    hasLegacyDaemon,
  };
}

export function metricValue(u: Usage, metric: 'tokens' | 'credits' | 'cost'): number {
  return metric === 'tokens' ? tokensOf(u) : metric === 'credits' ? u.credits : u.costUsd;
}

export function buildChartBuckets(
  merged: MergedStats,
  range: StatsRange,
  metric: 'tokens' | 'credits' | 'cost',
  today = dayKey(new Date()),
): { buckets: ChartBucket[]; max: number; granularity: 'day' | 'week' | 'month' } {
  const b = resolveRangeBounds(range, today);
  const daysPresent = Object.keys(merged.byDayTool).sort();
  let start = b.from ?? daysPresent[0] ?? shiftDay(today, -29);
  let end = b.to;
  if (b.all && daysPresent.length) {
    if (daysPresent[0] < start) start = daysPresent[0];
    if (daysPresent[daysPresent.length - 1] > end) end = daysPresent[daysPresent.length - 1];
  }
  if (start > end) start = end;
  const span = dayDiff(start, end) + 1;

  if (span <= 62) {
    const days = enumerateDays(start, end, 62);
    const buckets: ChartBucket[] = days.map((d) => {
      const byTool: Record<string, number> = {};
      let total = 0;
      for (const [tool, u] of Object.entries(merged.byDayTool[d] ?? {})) {
        const v = metricValue(u, metric);
        if (v > 0) {
          byTool[tool] = v;
          total += v;
        }
      }
      return { key: d, label: d.slice(5), rangeText: d, byTool, total };
    });
    const max = Math.max(1e-9, ...buckets.map((x) => x.total));
    return { buckets, max, granularity: 'day' };
  }

  if (span <= 420) {
    // Monday-aligned weekly buckets using numeric date differences (avoids 5-digit year lexicographical loops like "10000-01-03" <= "9999-12-31")
    const bucketsMap = new Map<string, { start: string; end: string; byTool: Record<string, number>; total: number }>();
    const startMs = parseDayUtc(start).getTime();
    const endMs = parseDayUtc(end).getTime();
    const firstMonMs = startMs - weekdayMon0(start) * 86_400_000;
    const fmtMs = (ms: number) => {
      const dt = new Date(ms);
      return `${String(dt.getUTCFullYear()).padStart(4, '0')}-${String(dt.getUTCMonth() + 1).padStart(2, '0')}-${String(dt.getUTCDate()).padStart(2, '0')}`;
    };
    const MAX_WEEK_BUCKETS = 80;
    for (let curMs = firstMonMs; curMs <= endMs && bucketsMap.size < MAX_WEEK_BUCKETS; curMs += 7 * 86_400_000) {
      const wEndMs = curMs + 6 * 86_400_000;
      const curMon = fmtMs(curMs);
      const visStart = curMs < startMs ? start : curMon;
      const visEnd = wEndMs > endMs ? end : fmtMs(wEndMs);
      bucketsMap.set(curMon, { start: visStart, end: visEnd, byTool: {}, total: 0 });
    }
    for (const [d, toolMap] of Object.entries(merged.byDayTool)) {
      if (d < start || d > end) continue;
      const mon = shiftDay(d, -weekdayMon0(d));
      const bk = bucketsMap.get(mon);
      if (!bk) continue;
      for (const [tool, u] of Object.entries(toolMap)) {
        const v = metricValue(u, metric);
        if (v > 0) {
          bk.byTool[tool] = (bk.byTool[tool] ?? 0) + v;
          bk.total += v;
        }
      }
    }
    const buckets: ChartBucket[] = [...bucketsMap.entries()].map(([k, bk]) => ({
      key: k,
      label: bk.start.slice(5),
      rangeText: bk.start === bk.end ? bk.start : `${bk.start} ~ ${bk.end}`,
      byTool: bk.byTool,
      total: bk.total,
    }));
    const max = Math.max(1e-9, ...buckets.map((x) => x.total));
    return { buckets, max, granularity: 'week' };
  }

  // Monthly buckets for > 420-day ranges (using numeric year/month comparisons to avoid 4-digit vs 5-digit
  // lexicographical bugs such as "10000-01" <= "9999-12", and capping huge empty spans to keep the UI responsive).
  const parseYm = (ymd: string): [number, number] => {
    const [y, m] = ymd.slice(0, 7).split('-').map(Number);
    return [Number.isFinite(y) ? y : 2020, Number.isFinite(m) && m >= 1 && m <= 12 ? m : 1];
  };
  const ymIndex = (y: number, m: number) => y * 12 + (m - 1);
  const fmtYm = (idx: number) => {
    const y = Math.floor(idx / 12);
    const m = (idx % 12) + 1;
    return `${String(y).padStart(4, '0')}-${String(m).padStart(2, '0')}`;
  };
  const [startY, startM] = parseYm(start);
  const [endY, endM] = parseYm(end);
  let startIdx = ymIndex(startY, startM);
  let endIdx = ymIndex(endY, endM);
  const MAX_MONTH_BUCKETS = 120;
  if (endIdx - startIdx + 1 > MAX_MONTH_BUCKETS) {
    const [todayY, todayM] = parseYm(isValidDay(today) ? today : dayKey(new Date()));
    let boundIdx = ymIndex(todayY, todayM);
    for (const d of Object.keys(merged.byDayTool)) {
      if (d < start || d > end) continue;
      const [dy, dm] = parseYm(d);
      boundIdx = Math.max(boundIdx, ymIndex(dy, dm));
    }
    if (startIdx > boundIdx) {
      // Pure future range with no data: cap forward to MAX_MONTH_BUCKETS rather than collapsing to 1 bucket
      endIdx = Math.min(endIdx, startIdx + MAX_MONTH_BUCKETS - 1);
    } else {
      endIdx = Math.min(endIdx, Math.max(startIdx, boundIdx));
      if (endIdx - startIdx + 1 > MAX_MONTH_BUCKETS) {
        // Keep the most recent MAX_MONTH_BUCKETS window up to endIdx
        startIdx = endIdx - MAX_MONTH_BUCKETS + 1;
      }
    }
  }
  const monthsMap = new Map<string, { byTool: Record<string, number>; total: number }>();
  for (let idx = startIdx; idx <= endIdx; idx++) {
    monthsMap.set(fmtYm(idx), { byTool: {}, total: 0 });
  }
  for (const [d, toolMap] of Object.entries(merged.byDayTool)) {
    if (d < start || d > end) continue;
    const mk = d.slice(0, 7);
    let bk = monthsMap.get(mk);
    if (!bk) {
      bk = { byTool: {}, total: 0 };
      monthsMap.set(mk, bk);
    }
    for (const [tool, u] of Object.entries(toolMap)) {
      const v = metricValue(u, metric);
      if (v > 0) {
        bk.byTool[tool] = (bk.byTool[tool] ?? 0) + v;
        bk.total += v;
      }
    }
  }
  const buckets: ChartBucket[] = [...monthsMap.entries()]
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([mk, bk]) => ({
      key: mk,
      label: mk,
      rangeText: mk,
      byTool: bk.byTool,
      total: bk.total,
    }));
  const max = Math.max(1e-9, ...buckets.map((x) => x.total));
  return { buckets, max, granularity: 'month' };
}

export function buildHeatmapGrid(
  merged: MergedStats | null,
  days = HEATMAP_DAYS,
  today = dayKey(new Date()),
): HeatmapGrid {
  const spanDays = Math.max(1, Math.floor(days));
  const endDay = today;
  const startDay = shiftDay(endDay, -(spanDays - 1));
  const firstMon = shiftDay(startDay, -weekdayMon0(startDay));
  const lastMon = shiftDay(endDay, -weekdayMon0(endDay));
  const weeksCount = Math.round(dayDiff(firstMon, lastMon) / 7) + 1;

  let maxTokens = 0;
  let maxCredits = 0;
  let maxCostUsd = 0;
  const rawCells: Omit<HeatmapCell, 'level'>[] = [];
  const monthLabels: { col: number; month: number; year: number }[] = [];
  let prevMonth = -1;

  const startDayMs = parseDayUtc(startDay).getTime();
  const endDayMs = parseDayUtc(endDay).getTime();
  for (let col = 0; col < weeksCount; col++) {
    const colStart = shiftDay(firstMon, col * 7);
    const labelDay = col === 0 && parseDayUtc(colStart).getTime() < startDayMs ? startDay : colStart;
    const colMonth = Number(labelDay.slice(5, 7));
    const colYear = Number(labelDay.slice(0, 4));
    if (colMonth !== prevMonth) {
      monthLabels.push({ col, month: colMonth, year: colYear });
      prevMonth = colMonth;
    }
    for (let row = 0; row < 7; row++) {
      const day = shiftDay(colStart, row);
      const dayMs = parseDayUtc(day).getTime();
      const future = dayMs > endDayMs;
      const hidden = dayMs < startDayMs || future;
      const inRange = !hidden;
      const byTool = inRange ? (merged?.byDayTool[day] ?? {}) : {};
      let tokens = 0;
      let credits = 0;
      let costUsd = 0;
      for (const u of Object.values(byTool)) {
        tokens += tokensOf(u);
        credits += u.credits;
        costUsd += u.costUsd;
      }
      if (inRange) {
        if (tokens > maxTokens) maxTokens = tokens;
        if (credits > maxCredits) maxCredits = credits;
        if (costUsd > maxCostUsd) maxCostUsd = costUsd;
      }
      rawCells.push({ day, col, row, inRange, hidden, future, tokens, credits, costUsd, byTool });
    }
  }

  // Normalize tokens and credits independently so a single token day never hides credits-only days;
  // fall back to costUsd only on days with zero tokens and zero credits.
  const cells: HeatmapCell[] = rawCells.map((c) => {
    let norm = 0;
    if (c.inRange) {
      if (c.tokens > 0 && maxTokens > 0) norm = Math.max(norm, c.tokens / maxTokens);
      if (c.credits > 0 && maxCredits > 0) norm = Math.max(norm, c.credits / maxCredits);
      if (norm === 0 && c.costUsd > 0 && maxCostUsd > 0) norm = c.costUsd / maxCostUsd;
    }
    let level: 0 | 1 | 2 | 3 | 4 = 0;
    if (norm > 0) {
      const ratio = Math.sqrt(norm);
      level = ratio <= 0.25 ? 1 : ratio <= 0.5 ? 2 : ratio <= 0.75 ? 3 : 4;
    }
    return { ...c, level };
  });

  return { weeks: weeksCount, cells, monthLabels, maxTokens, maxCredits };
}

export const OTHER_TOOL_KEY = '__other__';

export type UsageMetricKind = 'tokens' | 'credits' | 'cost';

function metricValueOf(u: Usage, metric: UsageMetricKind): number {
  if (metric === 'cost') return u.costUsd;
  if (metric === 'credits') return u.credits;
  return tokensOf(u);
}

/** Rank tools descending by the active metric (`tokens`/`credits`/`cost`), tie-breaking by tokens, cost, then id. */
export function rankUsageToolsByMetric(
  totals: Record<string, Usage> | undefined,
  metric: UsageMetricKind,
): string[] {
  if (!totals) return [];
  return Object.keys(totals).sort((a, b) => {
    const ua = totals[a];
    const ub = totals[b];
    const diff = metricValueOf(ub, metric) - metricValueOf(ua, metric);
    if (diff !== 0) return diff;
    const tokDiff = tokensOf(ub) - tokensOf(ua);
    if (tokDiff !== 0) return tokDiff;
    const costDiff = ub.costUsd - ua.costUsd;
    if (costDiff !== 0) return costDiff;
    return a.localeCompare(b);
  });
}

export interface TopNChartData {
  topTools: string[];
  tailTools: string[];
  totalsByTool: Record<string, number>;
  tailTotal: number;
  buckets: Array<{
    key: string;
    label: string;
    rangeText: string;
    total: number;
    byTool: Record<string, number>;
    otherValue: number;
  }>;
}

/** Rank chart tools across buckets, keep top N distinct series, and aggregate tail tools under `OTHER_TOOL_KEY`. */
export function buildTopNChartData(
  buckets: readonly ChartBucket[],
  tools: readonly string[],
  topN = 6,
): TopNChartData {
  const uniqueTools: string[] = [];
  const seen = new Set<string>();
  const add = (t: string) => {
    if (!seen.has(t)) {
      seen.add(t);
      uniqueTools.push(t);
    }
  };
  for (const t of tools) add(t);
  for (const bk of buckets) {
    for (const t of Object.keys(bk.byTool)) add(t);
  }

  const totalsByTool: Record<string, number> = {};
  for (const t of uniqueTools) totalsByTool[t] = 0;
  for (const bk of buckets) {
    for (const [t, v] of Object.entries(bk.byTool)) {
      totalsByTool[t] = (totalsByTool[t] ?? 0) + (v || 0);
    }
  }

  const orderIndex = new Map(uniqueTools.map((t, idx) => [t, idx]));
  const ranked = [...uniqueTools].sort((a, b) => {
    const diff = (totalsByTool[b] ?? 0) - (totalsByTool[a] ?? 0);
    if (diff !== 0) return diff;
    return (orderIndex.get(a) ?? 0) - (orderIndex.get(b) ?? 0);
  });

  const cap = Math.max(0, topN);
  const topTools = ranked.slice(0, cap);
  const tailTools = ranked.slice(cap);
  const tailSet = new Set(tailTools);
  let tailTotal = 0;
  for (const t of tailTools) tailTotal += totalsByTool[t] ?? 0;

  const aggregated = buckets.map((bk) => {
    let otherValue = 0;
    const byTool: Record<string, number> = {};
    for (const t of topTools) {
      const v = bk.byTool[t] ?? 0;
      if (v > 0) byTool[t] = v;
    }
    for (const [t, v] of Object.entries(bk.byTool)) {
      if (tailSet.has(t) && v > 0) otherValue += v;
    }
    if (otherValue > 0) byTool[OTHER_TOOL_KEY] = otherValue;
    return {
      key: bk.key,
      label: bk.label,
      rangeText: bk.rangeText,
      total: bk.total,
      byTool,
      otherValue,
    };
  });

  return {
    topTools,
    tailTools,
    totalsByTool,
    tailTotal,
    buckets: aggregated,
  };
}

export interface HoverBreakdown {
  items: Array<{ tool: string; value: number }>;
  other: { count: number; value: number; tools: Array<{ tool: string; value: number }> } | null;
}

/** Build a bounded hover breakdown for a single bucket: top N non-zero real tools descending + collapsed Other (+K). */
export function buildHoverBreakdown(
  bucket: Pick<ChartBucket, 'byTool'>,
  tools: readonly string[],
  maxItems = 6,
): HoverBreakdown {
  const keys = new Set<string>(tools);
  for (const k of Object.keys(bucket.byTool)) keys.add(k);
  const entries: Array<{ tool: string; value: number }> = [];
  for (const tool of keys) {
    const value = bucket.byTool[tool] ?? 0;
    if (value > 0) entries.push({ tool, value });
  }
  entries.sort((a, b) => (b.value !== a.value ? b.value - a.value : a.tool.localeCompare(b.tool)));
  const cap = Math.max(0, maxItems);
  const items = entries.slice(0, cap);
  const rest = entries.slice(cap);
  if (rest.length === 0) return { items, other: null };
  const value = rest.reduce((acc, item) => acc + item.value, 0);
  return {
    items,
    other: { count: rest.length, value, tools: rest },
  };
}
