import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getAgentMru } from '../agentCatalog';
import { getT, trErr, useLang } from '../i18n';
import { useNow } from '../overview';
import {
  canPumpQuotaHost,
  completeQuotaProbe,
  computeRevealedQuotaTools,
  dequeueNextQuotaProbes,
  enqueueQuotaProbe,
  isQuotaBusy,
  isQuotaProbeCurrent,
  partitionQuotaTools,
  QUOTA_MAX_CONCURRENCY,
  type QuotaProbeFlags,
  type ToolQuotaState,
} from '../quotaScheduler';
import {
  buildChartBuckets,
  buildHeatmapGrid,
  buildStatsRpcParams,
  dayKey,
  fmtTokens,
  formatRangeShort,
  HEATMAP_DAYS,
  HEATMAP_RANGE,
  mergeHostStats,
  normalizeHostStats,
  rankUsageToolsByMetric,
  resolveRangeBounds,
  STATS_TTL,
  tokensOf,
  TOOL_VAR,
  type HostStatsData,
  type StatsRange,
  type StatsRangePreset,
} from '../stats';
import { onAccountsUpdated, useStore } from '../store';
import { rpc } from '../transport';
import {
  agentCaps,
  parseUsageToolKey,
  resolveAgentDisplay,
  type AccountQuotaEntry,
  type AgentId,
  type AgentInfo,
  type Quota,
  type QuotaWindow,
  type ToolInfo,
  type ToolQuotasGroup,
  type ToolsQuotasResponse,
} from '../types';
import { lsGet, timeAgo } from '../util';
import { openAccountManager } from './AccountManagerModal';
import { Icon, ToolBadge } from './Icon';
import { QuotaBody, quotaErrText, quotaSeverity, quotaWindowDetail, quotaWindowLabel, type QuotaSeverity } from './QuotaBody';
import { DateRangePopover, UsageBarChart, UsageHeatmap } from './StatsWidgets';

export { QuotaBody, TOOL_VAR };
export type { ToolQuotaState };
export const errText = quotaErrText;

const tx = getT('statsView');
const tw = getT('statsWidgets');
const tap = getT('agentPicker');
const TOP_USAGE_TILES = 6;

function quotaCanonicalToolsFor(
  tools: readonly ToolInfo[] | undefined,
  agents?: readonly AgentInfo[] | undefined,
): AgentId[] {
  if (agents && agents.length > 0) {
    return agents
      .filter((a) => a.capabilities.quota && (a.available || (a.accountCount ?? 0) > 0))
      .map((a) => a.id);
  }
  return (tools ?? [])
    .filter((t) => agentCaps(t.kind).quota && (t.available || (t.accountCount ?? 0) > 0))
    .map((t) => t.kind);
}

function quotaConfiguredIdsFor(
  tools: readonly ToolInfo[] | undefined,
  agents?: readonly AgentInfo[] | undefined,
): AgentId[] {
  if (agents && agents.length > 0) {
    return agents.filter((a) => (a.accountCount ?? 0) > 0).map((a) => a.id);
  }
  return (tools ?? []).filter((t) => (t.accountCount ?? 0) > 0).map((t) => t.kind);
}

export function quotaToolsFor(
  tools: readonly ToolInfo[] | undefined,
  agents?: readonly AgentInfo[] | undefined,
): AgentId[] {
  const present = quotaCanonicalToolsFor(tools, agents);
  // Deterministically put agents with managed accounts ahead of unconfigured ones without shifting during async loads
  const configured = new Set<AgentId>(quotaConfiguredIdsFor(tools, agents));
  return [...present.filter((t) => configured.has(t)), ...present.filter((t) => !configured.has(t))];
}

export interface HostQuotasHandle {
  tools: AgentId[];
  primaryTools: AgentId[];
  secondaryTools: AgentId[];
  revealedTools: AgentId[];
  othersExpanded: boolean;
  setOthersExpanded: (open: boolean) => void;
  byTool: Partial<Record<AgentId, ToolQuotaState>>;
  hasInactiveHost: boolean;
  anyLoading: boolean;
  allLoading: boolean;
  lastUpdatedAt: number | null;
  probeTool: (tool: AgentId, refresh?: boolean, refreshInactive?: boolean) => void;
  refresh: (refreshInactive: boolean) => void;
}

/** Bounded-concurrency (5A) per-tool quota fetcher shared by NewSessionStats, QuotaDialog, and StatsView */
export function useHostQuotas(
  hostId: string | undefined,
  opts?: { currentTool?: AgentId },
): HostQuotasHandle {
  useLang();
  const currentTool = opts?.currentTool;

  const canonicalKey = useStore((s) => {
    if (!hostId) return '';
    const hello = s.hosts.find((h) => h.config.id === hostId)?.status.hello;
    return quotaCanonicalToolsFor(hello?.tools, hello?.agents).join(',');
  });
  const configuredKey = useStore((s) => {
    if (!hostId) return '';
    const hello = s.hosts.find((h) => h.config.id === hostId)?.status.hello;
    return quotaConfiguredIdsFor(hello?.tools, hello?.agents).join(',');
  });

  const allQuotaTools = useMemo<AgentId[]>(
    () => (canonicalKey ? canonicalKey.split(',') : []),
    [canonicalKey],
  );
  const configuredIds = useMemo<ReadonlySet<AgentId>>(
    () => new Set(configuredKey ? configuredKey.split(',') : []),
    [configuredKey],
  );
  const preferredTool = useMemo<AgentId | undefined>(() => {
    if (!allQuotaTools.length) return undefined;
    const allSet = new Set(allQuotaTools);
    const mruHit = getAgentMru().find((id) => allSet.has(id));
    if (mruHit) return mruHit;
    const last = lsGet<string>('last-tool', '');
    return last && allSet.has(last) ? last : undefined;
  }, [allQuotaTools]);

  const { primaryTools, secondaryTools } = useMemo(
    () =>
      partitionQuotaTools({
        allQuotaTools,
        configuredIds,
        currentTool,
        preferredTool,
      }),
    [allQuotaTools, configuredIds, currentTool, preferredTool],
  );
  const primaryKey = primaryTools.join(',');
  const tools = useMemo<AgentId[]>(
    () => [...primaryTools, ...secondaryTools],
    [primaryTools, secondaryTools],
  );

  const [othersExpanded, setOthersExpandedState] = useState(false);
  const [byTool, setByTool] = useState<Partial<Record<AgentId, ToolQuotaState>>>({});
  const [lastUpdatedAt, setLastUpdatedAt] = useState<number | null>(null);

  const hostIdRef = useRef<string | undefined>(hostId);
  hostIdRef.current = hostId;
  const allQuotaRef = useRef<AgentId[]>(allQuotaTools);
  allQuotaRef.current = allQuotaTools;
  const primaryRef = useRef<AgentId[]>(primaryTools);
  primaryRef.current = primaryTools;
  const secondaryRef = useRef<AgentId[]>(secondaryTools);
  secondaryRef.current = secondaryTools;
  const othersExpandedRef = useRef<boolean>(othersExpanded);
  othersExpandedRef.current = othersExpanded;

  const mountedRef = useRef(true);
  const epochRef = useRef(0);
  const queueRef = useRef(new Map<AgentId, QuotaProbeFlags>());
  const inFlightRef = useRef(new Set<AgentId>());
  const reloadWantedRef = useRef(new Map<AgentId, QuotaProbeFlags>());
  const probedRef = useRef(new Set<AgentId>());
  const prevHostRef = useRef<string | undefined>(hostId);

  // Tick every minute while visible so "Updated Xm ago" advances instead of freezing on "just now"
  useNow(60_000, lastUpdatedAt != null);

  const readGuard = () => ({
    mounted: mountedRef.current,
    currentHostId: hostIdRef.current,
    settledHostId: prevHostRef.current,
    currentEpoch: epochRef.current,
  });

  const pump = useCallback(() => {
    const guard = readGuard();
    if (!canPumpQuotaHost(guard)) return;
    const activeHostId = guard.currentHostId!;
    const reqEpoch = guard.currentEpoch;
    const started = dequeueNextQuotaProbes(queueRef.current, inFlightRef.current, QUOTA_MAX_CONCURRENCY);
    if (!started.length) return;

    setByTool((prev) => {
      const next = { ...prev };
      for (const { tool } of started) {
        next[tool] = {
          status: 'loading',
          group: prev[tool]?.group,
          error: undefined,
          loading: true,
        };
      }
      return next;
    });

    for (const { tool, flags } of started) {
      void (async () => {
        let group: ToolQuotasGroup | undefined;
        let error: unknown;
        try {
          const result = await rpc<ToolsQuotasResponse>(activeHostId, 'agents.quotas', {
            agent: tool,
            tool,
            refresh: flags.refresh,
            refreshInactive: flags.refreshInactive,
          });
          group = (result.agents ?? result.tools)?.find((g) => g.tool === tool || g.agent === tool);
        } catch (e) {
          error = e;
        }
        if (!isQuotaProbeCurrent(readGuard(), activeHostId, reqEpoch)) return;
        const requeued = completeQuotaProbe(queueRef.current, inFlightRef.current, reloadWantedRef.current, tool);
        if (requeued) {
          setByTool((prev) => ({
            ...prev,
            [tool]: {
              status: 'queued',
              group: error === undefined ? group : prev[tool]?.group,
              error: undefined,
              loading: true,
            },
          }));
        } else {
          setByTool((prev) => ({
            ...prev,
            [tool]: {
              status: error === undefined ? 'loaded' : 'error',
              group: error === undefined ? group : prev[tool]?.group,
              error,
              loading: false,
            },
          }));
          if (error === undefined) setLastUpdatedAt(Date.now());
        }
        pump();
      })();
    }
  }, []);

  const enqueueAndPump = useCallback(
    (entries: Array<{ tool: AgentId; flags: QuotaProbeFlags }>) => {
      if (!entries.length || !canPumpQuotaHost(readGuard())) return;
      const newlyQueued: AgentId[] = [];
      for (const { tool, flags } of entries) {
        probedRef.current.add(tool);
        const queued = enqueueQuotaProbe(queueRef.current, inFlightRef.current, reloadWantedRef.current, tool, flags);
        if (queued) newlyQueued.push(tool);
      }
      if (newlyQueued.length > 0) {
        setByTool((prev) => {
          const next = { ...prev };
          for (const tool of newlyQueued) {
            if (inFlightRef.current.has(tool)) continue;
            next[tool] = {
              status: 'queued',
              group: prev[tool]?.group,
              error: undefined,
              loading: true,
            };
          }
          return next;
        });
      }
      pump();
    },
    [pump],
  );

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      epochRef.current += 1;
      queueRef.current.clear();
      inFlightRef.current.clear();
      reloadWantedRef.current.clear();
      probedRef.current.clear();
    };
  }, []);

  useEffect(() => {
    if (prevHostRef.current !== hostId) {
      prevHostRef.current = hostId;
      epochRef.current += 1;
      queueRef.current.clear();
      inFlightRef.current.clear();
      reloadWantedRef.current.clear();
      probedRef.current.clear();
      othersExpandedRef.current = false;
      setOthersExpandedState(false);
      setByTool({});
      setLastUpdatedAt(null);
    }
  }, [hostId]);

  useEffect(() => {
    if (!hostId) return;
    const toProbe: Array<{ tool: AgentId; flags: QuotaProbeFlags }> = [];
    for (const tool of primaryRef.current) {
      if (probedRef.current.has(tool)) continue;
      toProbe.push({ tool, flags: { refresh: false, refreshInactive: false } });
    }
    if (toProbe.length > 0) enqueueAndPump(toProbe);
  }, [hostId, primaryKey, enqueueAndPump]);

  useEffect(() => {
    if (!hostId) return;
    return onAccountsUpdated((h, changedTool) => {
      if (h !== hostIdRef.current || prevHostRef.current !== h) return;
      const primarySet = new Set(primaryRef.current);
      const targets: Array<{ tool: AgentId; flags: QuotaProbeFlags }> = [];
      for (const tool of allQuotaRef.current) {
        if (changedTool && tool !== changedTool) continue;
        if (!primarySet.has(tool) && !probedRef.current.has(tool)) continue;
        targets.push({ tool, flags: { refresh: true, refreshInactive: false } });
      }
      if (targets.length > 0) enqueueAndPump(targets);
    });
  }, [hostId, enqueueAndPump]);

  const setOthersExpanded = useCallback(
    (open: boolean) => {
      othersExpandedRef.current = open;
      setOthersExpandedState(open);
      if (!open || !hostIdRef.current) return;
      const toProbe: Array<{ tool: AgentId; flags: QuotaProbeFlags }> = [];
      for (const tool of secondaryRef.current) {
        if (probedRef.current.has(tool)) continue;
        toProbe.push({ tool, flags: { refresh: false, refreshInactive: false } });
      }
      if (toProbe.length > 0) enqueueAndPump(toProbe);
    },
    [enqueueAndPump],
  );

  const probeTool = useCallback(
    (tool: AgentId, refresh = false, refreshInactive = false) => {
      enqueueAndPump([{ tool, flags: { refresh, refreshInactive } }]);
    },
    [enqueueAndPump],
  );

  const refresh = useCallback(
    (refreshInactive: boolean) => {
      const secondaryScope = othersExpandedRef.current
        ? secondaryRef.current
        : secondaryRef.current.filter((t) => probedRef.current.has(t));
      const targets = [...primaryRef.current, ...secondaryScope];
      enqueueAndPump(targets.map((tool) => ({ tool, flags: { refresh: true, refreshInactive } })));
    },
    [enqueueAndPump],
  );

  const revealedTools = useMemo(
    () => computeRevealedQuotaTools(primaryTools, secondaryTools, othersExpanded),
    [primaryTools, secondaryTools, othersExpanded],
  );

  const activeScopeTools = useMemo(() => {
    if (othersExpanded) return [...primaryTools, ...secondaryTools];
    return [
      ...primaryTools,
      ...secondaryTools.filter((t) => {
        const st = byTool[t];
        return Boolean(st && st.status !== 'idle');
      }),
    ];
  }, [primaryTools, secondaryTools, othersExpanded, byTool]);

  const hasInactiveHost = activeScopeTools.some((tool) => {
    const group = byTool[tool]?.group;
    return group?.oauthIsolation === 'hostActive' && group.accounts.length > 1;
  });
  const anyLoading = activeScopeTools.some((t) => isQuotaBusy(byTool[t]));
  const allLoading = activeScopeTools.length > 0 && activeScopeTools.every((t) => isQuotaBusy(byTool[t]));

  return {
    tools,
    primaryTools,
    secondaryTools,
    revealedTools,
    othersExpanded,
    setOthersExpanded,
    byTool,
    hasInactiveHost,
    anyLoading,
    allLoading,
    lastUpdatedAt,
    probeTool,
    refresh,
  };
}

type ToolSummary =
  | { kind: 'idle' }
  | { kind: 'queued' }
  | { kind: 'loading' }
  | { kind: 'error' }
  | { kind: 'window'; label: string; pct: number | null; valueText: string; sev: QuotaSeverity | null }
  | { kind: 'note'; text: string }
  | { kind: 'empty' };

function pickPrimaryWindow(windows: readonly QuotaWindow[]): QuotaWindow | null {
  if (!windows.length) return null;
  let best: QuotaWindow | null = null;
  let bestPct = -1;
  for (const w of windows) {
    if (w.usedPercent != null && w.usedPercent > bestPct) {
      bestPct = w.usedPercent;
      best = w;
    }
  }
  return best ?? windows[0];
}

function summarizeToolQuota(state: ToolQuotaState | undefined): ToolSummary {
  if (!state || state.status === 'idle') return { kind: 'idle' };
  const { status, group, error } = state;
  if (status === 'queued' && !group) return { kind: 'queued' };
  if (status === 'loading' && !group) return { kind: 'loading' };
  const failure = error !== undefined || !!(group?.error || group?.errorDetail);
  const accounts = group?.accounts ? sortAccountsActiveFirst(group.accounts) : [];
  const primaryAcc = accounts[0];
  const withWinAcc = accounts.find((a) => (a.quota?.windows.length ?? 0) > 0);
  const primaryQuota: Quota | null | undefined =
    (primaryAcc?.quota?.windows.length ? primaryAcc.quota : undefined) ??
    withWinAcc?.quota ??
    primaryAcc?.quota ??
    group?.nativeQuota;

  if (primaryQuota && primaryQuota.windows.length > 0) {
    const win = pickPrimaryWindow(primaryQuota.windows);
    if (win) {
      const pct = win.usedPercent != null ? Math.min(100, Math.max(0, win.usedPercent)) : null;
      const detail = quotaWindowDetail(win);
      return {
        kind: 'window',
        label: quotaWindowLabel(win),
        pct,
        valueText: detail ?? (pct != null ? `${Math.round(pct)}%` : ''),
        sev: quotaSeverity(pct),
      };
    }
  }

  if (failure && !accounts.length && !group?.nativeQuota) return { kind: 'error' };
  if (primaryAcc && (primaryAcc.error || primaryAcc.errorDetail) && !primaryAcc.quota) return { kind: 'error' };

  const noteSource = primaryQuota ?? group?.nativeQuota;
  const noteText = noteSource && (noteSource.note || noteSource.noteDetail)
    ? trErr(noteSource.note ?? '', noteSource.noteDetail)
    : '';
  if (noteText) return { kind: 'note', text: noteText };
  if (accounts.length > 0 && accounts.every((a) => a.authKind === 'apiKey')) {
    return { kind: 'note', text: tx('apiKeyPayAsYouGo') };
  }
  return { kind: 'empty' };
}

function toolHasWindows(state: ToolQuotaState | undefined): boolean {
  const group = state?.group;
  if (!group) return false;
  if (group.nativeQuota && group.nativeQuota.windows.length > 0) return true;
  return group.accounts.some((a) => (a.quota?.windows.length ?? 0) > 0);
}

function toolHasError(state: ToolQuotaState | undefined): boolean {
  if (!state) return false;
  if (state.error !== undefined) return true;
  const g = state.group;
  if (!g) return false;
  if (g.error || g.errorDetail) return true;
  return g.accounts.some((a) => !!(a.error || a.errorDetail));
}

function sortAccountsActiveFirst(accounts: readonly AccountQuotaEntry[]): AccountQuotaEntry[] {
  if (accounts.length <= 1) return [...accounts];
  const rank = (a: AccountQuotaEntry) => {
    if (a.active) return 0;
    if ((a.quota?.windows.length ?? 0) > 0) return 1;
    if (a.authKind !== 'apiKey') return 2;
    return 3;
  };
  return [...accounts].sort((a, b) => rank(a) - rank(b));
}

export interface QuotaExpandHandle {
  orderedTools: AgentId[];
  isToolOpen: (tool: AgentId) => boolean;
  allExpanded: boolean;
  toggleTool: (tool: AgentId) => void;
  toggleAll: () => void;
}

/** Shared accordion expansion state so "Expand all / Collapse all" always reflects real tool open states */
export function useQuotaExpandState({
  hostId,
  tools,
  byTool,
  currentTool,
  defaultExpand = 'current',
}: {
  hostId: string | undefined;
  tools: AgentId[];
  byTool: Partial<Record<AgentId, ToolQuotaState>>;
  currentTool?: AgentId;
  defaultExpand?: 'current' | 'withQuota' | 'all';
}): QuotaExpandHandle {
  const [userExpanded, setUserExpanded] = useState<Record<string, boolean>>({});

  useEffect(() => {
    setUserExpanded({});
  }, [hostId]);

  const orderedTools = useMemo(() => {
    if (!currentTool || !tools.includes(currentTool)) return tools;
    return [currentTool, ...tools.filter((t) => t !== currentTool)];
  }, [tools, currentTool]);

  const isToolOpen = (tool: AgentId): boolean => {
    if (tool in userExpanded) return userExpanded[tool];
    if (defaultExpand === 'all') return true;
    if (defaultExpand === 'current') {
      if (currentTool && orderedTools.includes(currentTool)) return tool === currentTool;
      return tool === orderedTools[0];
    }
    const st = byTool[tool];
    if (!st || st.status === 'idle' || (isQuotaBusy(st) && !st.group)) return false;
    return toolHasWindows(st) || toolHasError(st);
  };

  const allExpanded = orderedTools.length > 0 && orderedTools.every(isToolOpen);

  const toggleTool = (tool: AgentId) => {
    const nextOpen = !isToolOpen(tool);
    setUserExpanded((prev) => ({ ...prev, [tool]: nextOpen }));
  };

  const toggleAll = () => {
    const target = !allExpanded;
    const next: Record<string, boolean> = {};
    for (const tool of orderedTools) next[tool] = target;
    setUserExpanded(next);
  };

  return { orderedTools, isToolOpen, allExpanded, toggleTool, toggleAll };
}

/** Accordion quota list (Proposal D + 5A bounded secondary disclosure) */
export function QuotaAccordion({
  hostId,
  tools,
  primaryTools,
  secondaryTools,
  othersExpanded = false,
  onToggleOthers,
  onProbeTool,
  byTool,
  currentTool,
  defaultExpand = 'current',
  expand,
}: {
  hostId: string;
  tools: AgentId[];
  primaryTools?: AgentId[];
  secondaryTools?: AgentId[];
  othersExpanded?: boolean;
  onToggleOthers?: (open: boolean) => void;
  onProbeTool?: (tool: AgentId, refresh?: boolean, refreshInactive?: boolean) => void;
  byTool: Partial<Record<AgentId, ToolQuotaState>>;
  currentTool?: AgentId;
  defaultExpand?: 'current' | 'withQuota' | 'all';
  expand?: QuotaExpandHandle;
}) {
  useLang();
  const hostAgents = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const internalExpand = useQuotaExpandState({ hostId, tools, byTool, currentTool, defaultExpand });
  const { orderedTools, isToolOpen, toggleTool } = expand ?? internalExpand;

  const secondarySet = useMemo(() => new Set<AgentId>(secondaryTools ?? []), [secondaryTools]);
  const primaryDisplay = useMemo(() => {
    if (!secondaryTools || secondaryTools.length === 0) return orderedTools;
    const base = primaryTools ? orderedTools.filter((t) => !secondarySet.has(t)) : orderedTools;
    return base;
  }, [orderedTools, primaryTools, secondaryTools, secondarySet]);
  const secondaryDisplay = useMemo(() => {
    if (!secondaryTools || secondaryTools.length === 0 || !othersExpanded) return [];
    const orderedSec = orderedTools.filter((t) => secondarySet.has(t));
    return orderedSec.length > 0 ? orderedSec : secondaryTools;
  }, [orderedTools, secondaryTools, secondarySet, othersExpanded]);

  const renderToolRow = (tool: AgentId) => {
    const state = byTool[tool];
    const open = isToolOpen(tool);
    const status = state?.status ?? 'idle';
    const loading = isQuotaBusy(state);
    const group = state?.group;
    const error = state?.error;
    const native = group?.nativeQuota;
    const failure =
      error !== undefined
        ? quotaErrText(error)
        : group?.error || group?.errorDetail
          ? trErr(group.error ?? '', group.errorDetail)
          : null;
    const accounts = group?.accounts ? sortAccountsActiveFirst(group.accounts) : [];
    const summary = !open ? summarizeToolQuota(state) : null;
    const isSelected = currentTool === tool;
    const showNativeFallback = accounts.length === 0 && (!!native || (status === 'loaded' && failure == null));
    const disp = resolveAgentDisplay(tool, hostAgents);

    return (
      <div key={tool} className={`qd-tool${open ? ' open' : ''}`} aria-busy={loading}>
        <div className="qd-head-row">
          <button
            type="button"
            className="qd-head-btn"
            aria-expanded={open}
            onClick={() => {
              if (status === 'idle' && onProbeTool) onProbeTool(tool, false);
              toggleTool(tool);
            }}
          >
            <span className="qd-chev">
              <Icon name="chevron" size={12} />
            </span>
            <ToolBadge tool={tool} size={16} label={disp.label} color={disp.color} />
            <span className="qd-tname">{disp.label}</span>
            {isSelected && <span className="qd-pill qd-pill-info">{tx('currentTool')}</span>}
            {accounts.length > 1 && (
              <span className="qd-tcnt">{tx('accountCount', { count: accounts.length })}</span>
            )}
            {summary && (
              <span className="qd-sum">
                {summary.kind === 'idle' && <span className="muted small">{tap('clickToLoadQuota')}</span>}
                {summary.kind === 'queued' && <span className="muted small">{tap('queuedQuota')}</span>}
                {summary.kind === 'loading' && <span className="muted small">{tx('loading')}</span>}
                {summary.kind === 'error' && <span className="qd-pill qd-pill-err">{tx('failedShort')}</span>}
                {summary.kind === 'window' && (
                  <span className="qd-mini-chip" title={`${summary.label}: ${summary.valueText}`}>
                    <span className="qd-mini-lbl truncate">{summary.label}</span>
                    {summary.pct != null && (
                      <span className="qd-mini-bar">
                        <i
                          style={{ width: summary.pct > 0 ? `${Math.max(4, summary.pct)}%` : '0%' }}
                          className={summary.sev ?? ''}
                        />
                      </span>
                    )}
                    <b className={`num${summary.sev ? ` q-${summary.sev}` : ''}`}>{summary.valueText}</b>
                  </span>
                )}
                {summary.kind === 'note' && (
                  <span className="qd-sum-note truncate" title={summary.text}>
                    {summary.text}
                  </span>
                )}
              </span>
            )}
          </button>
          {status === 'error' && onProbeTool && (
            <button
              type="button"
              className="qd-retry-btn"
              onClick={() => onProbeTool(tool, true)}
            >
              {tap('retryQuota')}
            </button>
          )}
          <button
            type="button"
            className="qd-mng"
            onClick={() => openAccountManager({ hostId, tool })}
          >
            <span>{tx('manageAccounts')}</span>
            <Icon name="chevron" size={11} />
          </button>
        </div>

        {open && (
          <div className="qd-body">
            {(status === 'loading' || status === 'queued') && !group && <QuotaBody q={undefined} layout="grid" />}
            {failure != null && <QuotaBody q={failure} layout="grid" />}
            {accounts.length > 0 ? (
              accounts.map((acc) => {
                const accErr = acc.error || acc.errorDetail ? trErr(acc.error ?? '', acc.errorDetail) : null;
                const q = accErr ?? acc.quota ?? null;
                const qObj = typeof q === 'object' && q !== null ? q : null;
                const hasWins = !!qObj && qObj.windows.length > 0;
                const noteText = qObj && (qObj.note || qObj.noteDetail) ? trErr(qObj.note ?? '', qObj.noteDetail) : '';
                const inlineNoteOnly = !accErr && !hasWins && (acc.authKind === 'apiKey' || !!noteText);
                const nearLimit = hasWins && qObj!.windows.some((w) => (w.usedPercent ?? 0) >= 90);
                const plan = qObj?.account?.plan;
                const email = qObj?.account?.email;
                const showEmail = !!email && email.toLowerCase() !== acc.label.toLowerCase();

                return (
                  <div key={acc.accountId} className={`qd-acc${acc.active ? ' is-active' : ''}`}>
                    <div className="qd-acc-h">
                      <span className="qd-acc-nm truncate" title={acc.label}>{acc.label}</span>
                      {showEmail && <span className="qd-acc-email muted truncate" title={email}>{email}</span>}
                      {plan && <span className="qd-pill">{plan}</span>}
                      {acc.authKind === 'apiKey' && <span className="qd-pill">{tx('authApi')}</span>}
                      {acc.active && <span className="qd-pill qd-pill-dark">{tx('activeAccount')}</span>}
                      {nearLimit && <span className="qd-pill qd-pill-err">{tx('nearLimit')}</span>}
                      {inlineNoteOnly && (
                        <span className="qd-acc-note">{noteText || tx('apiKeyPayAsYouGo')}</span>
                      )}
                    </div>
                    {!inlineNoteOnly && <QuotaBody q={q} layout="grid" />}
                  </div>
                );
              })
            ) : (
              showNativeFallback && (
                <div className="qd-acc">
                  {native && (native.account?.plan || native.account?.email) && (
                    <div className="qd-acc-h">
                      {native.account.email && <span className="qd-acc-nm truncate">{native.account.email}</span>}
                      {native.account.plan && <span className="qd-pill">{native.account.plan}</span>}
                    </div>
                  )}
                  <QuotaBody q={native ?? null} layout="grid" />
                </div>
              )
            )}
          </div>
        )}
      </div>
    );
  };

  return (
    <div className="qd-list">
      {primaryDisplay.map(renderToolRow)}
      {secondaryTools && secondaryTools.length > 0 && onToggleOthers && (
        <div className="qd-other-wrap">
          <button
            type="button"
            className={`qd-other-toggle${othersExpanded ? ' open' : ''}`}
            aria-expanded={othersExpanded}
            onClick={() => onToggleOthers(!othersExpanded)}
          >
            <span className="qd-other-toggle-l">
              <span className="qd-other-chev">
                <Icon name="chevron" size={12} />
              </span>
              <span>{tap('otherInstalledTools', { count: secondaryTools.length })}</span>
            </span>
            {!othersExpanded && <span className="qd-other-hint">{tap('clickToLoadQuota')}</span>}
          </button>
          {othersExpanded && secondaryDisplay.map(renderToolRow)}
        </div>
      )}
    </div>
  );
}

/** Account quotas across all configured accounts per tool */
export function QuotaCard({
  hostId,
  currentTool,
  defaultExpand = 'withQuota',
}: {
  hostId: string;
  currentTool?: AgentId;
  defaultExpand?: 'current' | 'withQuota' | 'all';
}) {
  useLang();
  const quotas = useHostQuotas(hostId, { currentTool });
  const expand = useQuotaExpandState({
    hostId,
    tools: quotas.revealedTools,
    byTool: quotas.byTool,
    currentTool,
    defaultExpand,
  });

  if (!quotas.tools.length) return null;

  return (
    <div className="card qd-card">
      <div className="card-title row qd-card-h">
        <span>{tx('accountQuota')}</span>
        <span className="grow" />
        {quotas.lastUpdatedAt && (
          <span className="qd-upd">{tx('updatedAgo', { v: timeAgo(quotas.lastUpdatedAt) })}</span>
        )}
        {quotas.revealedTools.length > 1 && (
          <button type="button" className="btn small" onClick={expand.toggleAll}>
            {expand.allExpanded ? tx('collapseAll') : tx('expandAll')}
          </button>
        )}
        {quotas.hasInactiveHost && (
          <button type="button" className="btn small" disabled={quotas.anyLoading} onClick={() => quotas.refresh(true)}>
            {tx('probeAllShort')}
          </button>
        )}
        <button
          type="button"
          className="icon-btn"
          disabled={quotas.allLoading}
          title={tx('refresh')}
          aria-label={tx('refresh')}
          onClick={() => quotas.refresh(false)}
        >
          <Icon name="refresh" size={14} />
        </button>
      </div>
      <QuotaAccordion
        hostId={hostId}
        tools={quotas.revealedTools}
        primaryTools={quotas.primaryTools}
        secondaryTools={quotas.secondaryTools}
        othersExpanded={quotas.othersExpanded}
        onToggleOthers={quotas.setOthersExpanded}
        onProbeTool={quotas.probeTool}
        byTool={quotas.byTool}
        currentTool={currentTool}
        defaultExpand={defaultExpand}
        expand={expand}
      />
    </div>
  );
}

export function StatsView({ hostId }: { hostId: string }) {
  const [, lang] = useLang();
  const acpAgents = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const agents = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const [range, setRange] = useState<StatsRange>({ preset: '30d' });
  const [metric, setMetric] = useState<'tokens' | 'credits' | 'cost'>('tokens');
  const [chartView, setChartView] = useState<'bars' | 'heatmap'>('bars');
  const [data, setData] = useState<HostStatsData | null>(null);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(true);
  const [reloadSeq, setReloadSeq] = useState(0);
  const [heatData, setHeatData] = useState<HostStatsData | null>(null);
  const [heatError, setHeatError] = useState('');
  const [heatLoading, setHeatLoading] = useState(false);
  const [heatRetry, setHeatRetry] = useState(0);
  const heatCacheRef = useRef<{ hostId: string; day: string; at: number; retry: number; data: HostStatsData | null }>({
    hostId: '',
    day: '',
    at: 0,
    retry: 0,
    data: null,
  });
  const prevChartViewRef = useRef<'bars' | 'heatmap'>(chartView);
  const [pickerAnchor, setPickerAnchor] = useState<DOMRect | null>(null);
  const [showAllTiles, setShowAllTiles] = useState(false);
  const customBtnRef = useRef<HTMLButtonElement>(null);

  const today = dayKey(new Date());
  const bounds = resolveRangeBounds(range, today);
  const rangeKey = bounds.key;

  useEffect(() => {
    heatCacheRef.current = { hostId, day: '', at: 0, retry: 0, data: null };
    setHeatData(null);
    setHeatError('');
    setHeatLoading(false);
    setShowAllTiles(false);
  }, [hostId]);

  useEffect(() => {
    let live = true;
    setLoading(true);
    setError('');
    rpc<HostStatsData>(hostId, 'stats.usage', buildStatsRpcParams(range, undefined, today))
      .then((d) => live && setData(normalizeHostStats(d, range, today)))
      .catch((e) => live && setError(errText(e)))
      .finally(() => live && setLoading(false));
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, rangeKey, today, reloadSeq]);

  useEffect(() => {
    const reopened = prevChartViewRef.current !== 'heatmap' && chartView === 'heatmap';
    prevChartViewRef.current = chartView;
    if (chartView !== 'heatmap') return;
    if (range.preset === 'all') {
      if (reopened) setReloadSeq((n) => n + 1);
      return;
    }
    const c = heatCacheRef.current;
    const fresh = c.hostId === hostId && c.data !== null && c.day === today && Date.now() - c.at < STATS_TTL;
    if (fresh && !reopened && c.retry === heatRetry) return;
    let live = true;
    setHeatLoading(true);
    setHeatError('');
    rpc<HostStatsData>(hostId, 'stats.usage', buildStatsRpcParams(HEATMAP_RANGE, undefined, today))
      .then((d) => {
        if (!live) return;
        const norm = normalizeHostStats(d, HEATMAP_RANGE, today);
        heatCacheRef.current = { hostId, day: today, at: Date.now(), retry: heatRetry, data: norm };
        setHeatData(norm);
      })
      .catch((e) => live && setHeatError(errText(e)))
      .finally(() => live && setHeatLoading(false));
    return () => {
      live = false;
    };
  }, [hostId, chartView, range.preset, today, heatRetry]);

  const merged = useMemo(
    () => (data ? mergeHostStats([{ hostId, hostName: '', data }], range, today) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [data, hostId, rangeKey, today],
  );

  const chart = useMemo(
    () => (merged ? buildChartBuckets(merged, range, metric, today) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [merged, rangeKey, metric, today],
  );

  const heatMerged = useMemo(
    () => (heatData ? mergeHostStats([{ hostId, hostName: '', data: heatData }], HEATMAP_RANGE, today) : null),
    [heatData, hostId, today],
  );
  const heatSource = range.preset === 'all' ? (merged ?? heatMerged) : heatMerged;
  const heatBusy = range.preset === 'all' ? loading : heatLoading;
  const heatFailed = !heatSource && !heatBusy && (range.preset === 'all' ? !!error : !!heatError);
  const heatGrid = useMemo(
    () => (chartView === 'heatmap' && (heatSource || heatBusy) ? buildHeatmapGrid(heatSource, HEATMAP_DAYS, today) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [chartView, heatSource, heatBusy, today, lang],
  );

  const setPreset = (preset: StatsRangePreset) => {
    if (preset === 'custom') {
      setPickerAnchor(customBtnRef.current?.getBoundingClientRect() ?? null);
      return;
    }
    setRange({ preset });
  };

  const tools = useMemo(() => rankUsageToolsByMetric(data?.totals, metric), [data, metric]);
  const visibleTools = showAllTiles || tools.length <= TOP_USAGE_TILES ? tools : tools.slice(0, TOP_USAGE_TILES);
  const remainingTiles = Math.max(0, tools.length - TOP_USAGE_TILES);
  const customShort = formatRangeShort(range);
  const cacheStr = merged?.cacheHitRate != null ? `${(merged.cacheHitRate * 100).toFixed(1)}%` : '—';

  return (
    <div className="page">
      <div className="page-head">
        <h2>{tx('usage')}</h2>
        <div className="row">
          <div className="seg wrap">
            {([
              ['7d', 7],
              ['30d', 30],
              ['90d', 90],
            ] as const).map(([preset, d]) => (
              <button key={preset} className={range.preset === preset ? 'active' : ''} onClick={() => setPreset(preset)}>
                {tx('d', { d })}
              </button>
            ))}
            <button className={range.preset === 'all' ? 'active' : ''} onClick={() => setPreset('all')}>
              {tx('all')}
            </button>
            <button
              ref={customBtnRef}
              className={range.preset === 'custom' ? 'active' : ''}
              onClick={() => setPreset('custom')}
            >
              {range.preset === 'custom' && customShort ? customShort : tx('custom')}
            </button>
          </div>
          <div className="seg">
            <button className={metric === 'tokens' ? 'active' : ''} onClick={() => setMetric('tokens')}>
              Tokens
            </button>
            <button className={metric === 'credits' ? 'active' : ''} onClick={() => setMetric('credits')}>
              {tx('credits')}
            </button>
            <button className={metric === 'cost' ? 'active' : ''} onClick={() => setMetric('cost')}>
              {tx('cost')}
            </button>
          </div>
        </div>
      </div>
      <QuotaCard hostId={hostId} />
      <p className="muted small">
        {data?.fromLogs
          ? tx('claudeCodeCodexQoderAnd')
          : tx('onlyStructuredYiConsoleSessions')}
      </p>
      {data && !data.fromLogs && (
        <div className="muted small">{tx('thisHostSDaemonIs2')}</div>
      )}
      {merged && tools.length > 0 && (
        <div className="stats-summary-line muted small">
          {merged.sessions != null && merged.messages != null
            ? tx('summaryLine', {
                sessions: merged.sessions,
                messages: merged.messages,
                days: merged.activeDays,
                cache: cacheStr,
              })
            : tx('summaryLineBasic', {
                days: merged.activeDays,
                cache: cacheStr,
              })}
        </div>
      )}
      <div className="stat-tiles">
        {loading && !data && <div className="muted">{tx('calculatingTheFirstReadOf')}</div>}
        {error && <div className="muted">{tx('failed')}{error}</div>}
        {!loading && !error && tools.length === 0 && <div className="muted">{tx('noUsageInThisRange')}</div>}
        {visibleTools.map((t) => {
          const u = data!.totals[t];
          const tok = tokensOf(u);
          const parsed = parseUsageToolKey(t, acpAgents, agents);
          return (
            <div key={t} className="tile">
              <div className="row">
                <ToolBadge tool={parsed.tool} size={18} label={parsed.acpAgent?.name || parsed.label} color={parsed.color} /> {parsed.label}
              </div>
              {tok > 0 || u.credits <= 0 ? (
                <>
                  <div className="tile-num">{fmtTokens(tok)}</div>
                  <div className="muted small">
                    {tx('in')} {fmtTokens(u.inputTokens)} · {tx('out')} {fmtTokens(u.outputTokens)} · {tx('cache')} {fmtTokens(u.cacheReadTokens)}
                    {u.cacheWriteTokens > 0 ? ` · ${tx('cacheWrite')} ${fmtTokens(u.cacheWriteTokens)}` : ''}
                  </div>
                  {u.costUsd > 0 && <div className="small">{tx('cost')} ${u.costUsd.toFixed(2)}</div>}
                  {u.credits > 0 && <div className="small">{u.credits.toFixed(2)} credits</div>}
                </>
              ) : (
                <>
                  <div className="tile-num">{u.credits.toFixed(2)} credits</div>
                  <div className="muted small">{tx('billedInCreditsNoTokens')}</div>
                </>
              )}
              {Object.entries(data!.models?.[t] ?? {})
                .map(([m, n]) => ({
                  m,
                  n,
                  unit: data!.modelUnits?.[t]?.[m] ?? (tok > 0 ? 'tokens' : 'credits'),
                }))
                .sort((a, b) => (a.unit === b.unit ? b.n - a.n : a.unit === 'tokens' ? -1 : 1))
                .slice(0, 3)
                .map(({ m, n, unit }) => (
                  <div key={m} className="muted small truncate" title={m}>
                    {m} · {unit === 'credits' ? `${n.toFixed(2)} credits` : fmtTokens(n)}
                  </div>
                ))}
            </div>
          );
        })}
      </div>
      {remainingTiles > 0 && (
        <button
          type="button"
          className="stat-tiles-toggle"
          onClick={() => setShowAllTiles((v) => !v)}
        >
          {showAllTiles
            ? tap('collapseRemainingAgents')
            : tap('expandRemainingAgents', { count: remainingTiles })}
        </button>
      )}
      {((!loading && !error) || data !== null || chartView === 'heatmap') && (
        <div className="card chart-card">
          <div className="chart-card-head">
            <span className="chart-card-title">{tx('dailyUsage')}</span>
            <div className="seg">
              <button type="button" className={chartView === 'bars' ? 'active' : ''} onClick={() => setChartView('bars')}>
                <Icon name="chart" size={13} />
                {tx('barChart')}
              </button>
              <button type="button" className={chartView === 'heatmap' ? 'active' : ''} onClick={() => setChartView('heatmap')}>
                <Icon name="heatmap" size={13} />
                {tx('heatmap')}
              </button>
            </div>
          </div>
          {chartView === 'bars' ? (
            loading && !data ? (
              <div className="muted small">{tx('calculatingTheFirstReadOf')}</div>
            ) : tools.length > 0 && chart ? (
              <UsageBarChart buckets={chart.buckets} max={chart.max} tools={tools} metric={metric} acpAgents={acpAgents} agents={agents} />
            ) : (
              <div className="muted small">{tx('noUsageInThisRange')}</div>
            )
          ) : heatFailed ? (
            <div className="hm-err muted small">
              <span>{tw('heatmapLoadFailed')}</span>
              <button
                type="button"
                className="link-btn small"
                onClick={() => (range.preset === 'all' ? setReloadSeq((n) => n + 1) : setHeatRetry((n) => n + 1))}
              >
                {tw('retry')}
              </button>
            </div>
          ) : heatGrid && (heatBusy || (heatSource && heatSource.tools.length > 0)) ? (
            <UsageHeatmap grid={heatGrid} useCost={metric === 'cost'} acpAgents={acpAgents} agents={agents} />
          ) : heatBusy ? (
            <div className="muted small">{tx('calculatingTheFirstReadOf')}</div>
          ) : (
            <div className="muted small">{tx('noUsageInThisRange')}</div>
          )}
        </div>
      )}
      <DateRangePopover
        open={!!pickerAnchor}
        anchor={pickerAnchor}
        from={bounds.from ?? range.from ?? bounds.to}
        to={bounds.to}
        onApply={(from, to) => setRange({ preset: 'custom', from, to })}
        onClose={() => setPickerAnchor(null)}
      />
    </div>
  );
}
