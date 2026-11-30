import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../i18n';
import {
  buildChartBuckets,
  buildHeatmapGrid,
  buildStatsRpcParams,
  fmtTokens,
  formatRangeShort,
  mergeHostStats,
  normalizeHostStats,
  resolveRangeBounds,
  tokensOf,
  TOOL_VAR,
  type HostStatsData,
  type StatsRange,
  type StatsRangePreset,
} from '../stats';
import { onAccountsUpdated, useStore } from '../store';
import { rpc } from '../transport';
import { TOOL_LABEL, type ToolInfo, type ToolKind, type ToolQuotasGroup, type ToolsQuotasResponse } from '../types';
import { openAccountManager } from './AccountManagerModal';
import { Icon, ToolBadge } from './Icon';
import { QuotaBody, quotaErrText } from './QuotaBody';
import { DateRangePopover, UsageBarChart, UsageHeatmap } from './StatsWidgets';

export { QuotaBody, TOOL_VAR };
export const errText = quotaErrText;

const tx = getT('statsView');

const QUOTA_TOOLS: ToolKind[] = ['claude', 'codex', 'cursor', 'kiro', 'qoder', 'codebuddy', 'antigravity'];

export function quotaToolsFor(tools: readonly ToolInfo[] | undefined): ToolKind[] {
  return QUOTA_TOOLS.filter((tool) => tools?.some((t) => t.kind === tool && (t.available || (t.accountCount ?? 0) > 0)));
}

interface ToolQuotaState {
  group?: ToolQuotasGroup;
  error?: string;
  loading: boolean;
}

/** Account quotas across all configured accounts per tool */
export function QuotaCard({ hostId }: { hostId: string }) {
  useLang();
  const toolNames = useStore((s) => quotaToolsFor(s.hosts.find((h) => h.config.id === hostId)?.status.hello?.tools).join(','));
  const tools = useMemo(() => (toolNames ? toolNames.split(',') as ToolKind[] : []), [toolNames]);
  const [byTool, setByTool] = useState<Partial<Record<ToolKind, ToolQuotaState>>>({});
  const pending = useRef(new Map<ToolKind, { reload: boolean }>());

  const loadTool = useCallback(async function loadTool(tool: ToolKind, refresh: boolean, refreshInactive = false) {
    const requests = pending.current;
    if (requests.has(tool)) return;
    const request = { reload: false };
    requests.set(tool, request);
    setByTool((prev) => ({ ...prev, [tool]: { group: prev[tool]?.group, loading: true } }));
    let group: ToolQuotasGroup | undefined;
    let error: string | undefined;
    try {
      const result = await rpc<ToolsQuotasResponse>(hostId, 'tools.quotas', { tool, refresh, refreshInactive });
      group = result.tools?.find((g) => g.tool === tool);
    } catch (e) {
      error = String((e as Error)?.message ?? e);
    }
    if (requests.get(tool) !== request) return;
    requests.delete(tool);
    // An account change can invalidate the result and cache of an in-flight probe.
    if (request.reload) {
      void loadTool(tool, true);
      return;
    }
    setByTool((prev) => ({ ...prev, [tool]: { group: error === undefined ? group : prev[tool]?.group, error, loading: false } }));
  }, [hostId]);

  useEffect(() => {
    const requests = pending.current;
    return () => requests.clear();
  }, [hostId]);

  useEffect(() => {
    for (const tool of tools) void loadTool(tool, false);
    return onAccountsUpdated((h, changedTool) => {
      if (h !== hostId) return;
      for (const tool of tools) {
        if (changedTool && tool !== changedTool) continue;
        const request = pending.current.get(tool);
        if (request) request.reload = true;
        else void loadTool(tool, false);
      }
    });
  }, [hostId, loadTool, tools]);

  if (!tools.length) return null;
  const hasInactiveHost = tools.some((tool) => {
    const group = byTool[tool]?.group;
    return group?.oauthIsolation === 'hostActive' && group.accounts.length > 1;
  });
  const isLoading = (tool: ToolKind) => byTool[tool]?.loading ?? true;
  const allLoading = tools.every(isLoading);
  const refresh = (refreshInactive: boolean) => {
    for (const tool of tools) void loadTool(tool, true, refreshInactive);
  };
  return (
    <div className="card">
      <div className="card-title row" style={{ gap: 6 }}>
        <span>{tx('accountQuota')}</span>
        <span className="grow" />
        {hasInactiveHost && (
          <button className="btn small" disabled={tools.some(isLoading)} onClick={() => refresh(true)}>
            {tx('probeAll')}
          </button>
        )}
        <button className="btn small" disabled={allLoading} onClick={() => refresh(false)}>
          {allLoading ? tx('loading') : tx('refresh')}
        </button>
      </div>
      <div className="quota-list">
        {tools.map((tool) => <ToolQuotaCard key={tool} hostId={hostId} tool={tool} state={byTool[tool]} />)}
      </div>
    </div>
  );
}

function ToolQuotaCard({ hostId, tool, state }: { hostId: string; tool: ToolKind; state?: ToolQuotaState }) {
  const { group, error, loading = true } = state ?? {};
  const native = group?.nativeQuota;
  const failure = error ?? group?.error;
  return (
    <div className="quota" aria-busy={loading}>
      <div className="row" style={{ gap: 6 }}>
        <ToolBadge tool={tool} size={18} />
        <b>{TOOL_LABEL[tool]}</b>
        <span className="grow" />
        <button className="link-btn small" onClick={() => openAccountManager({ hostId, tool })}>
          {tx('manageAccounts')}
        </button>
      </div>
      {loading && <QuotaBody q={undefined} />}
      {failure != null && <QuotaBody q={quotaErrText(failure)} />}
      {group?.accounts.length ? (
        <div className="quota-accounts">
          {group.accounts.map((acc) => (
            <div key={acc.accountId} className={`quota-acc ${acc.active ? 'active' : ''}`}>
              <div className="row small" style={{ gap: 6, flexWrap: 'wrap' }}>
                <strong>{acc.label}</strong>
                <span className="acc-badge">{acc.authKind === 'apiKey' ? 'API' : 'OAuth'}</span>
                {acc.active && <span className="acc-badge acc-badge-accent">{tx('activeAccount')}</span>}
                {acc.quota?.account?.email && <span className="muted">{acc.quota.account.email}</span>}
              </div>
              <QuotaBody q={acc.error ? quotaErrText(acc.error) : acc.quota ?? null} />
            </div>
          ))}
        </div>
      ) : (
        <>
          {native && (native.account?.plan || native.account?.email) && (
            <div className="muted small">{[native.account.plan, native.account.email].filter(Boolean).join(' · ')}</div>
          )}
          {native && <QuotaBody q={native} />}
          {!loading && failure == null && !native && <QuotaBody q={null} />}
        </>
      )}
    </div>
  );
}

export function StatsView({ hostId }: { hostId: string }) {
  const [, lang] = useLang();
  const [range, setRange] = useState<StatsRange>({ preset: '30d' });
  const [metric, setMetric] = useState<'tokens' | 'credits' | 'cost'>('tokens');
  const [chartView, setChartView] = useState<'bars' | 'heatmap'>('bars');
  const [data, setData] = useState<HostStatsData | null>(null);
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(true);
  const [pickerAnchor, setPickerAnchor] = useState<DOMRect | null>(null);
  const customBtnRef = useRef<HTMLButtonElement>(null);

  const bounds = resolveRangeBounds(range);
  const rangeKey = bounds.key;

  useEffect(() => {
    let live = true;
    setLoading(true);
    setError('');
    rpc<HostStatsData>(hostId, 'stats.usage', buildStatsRpcParams(range))
      .then((d) => live && setData(normalizeHostStats(d, range)))
      .catch((e) => live && setError(errText(e)))
      .finally(() => live && setLoading(false));
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, rangeKey]);

  const merged = useMemo(
    () => (data ? mergeHostStats([{ hostId, hostName: '', data }], range) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [data, hostId, rangeKey],
  );

  const chart = useMemo(
    () => (merged ? buildChartBuckets(merged, range, metric) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [merged, rangeKey, metric],
  );

  const heatGrid = useMemo(
    () => (merged ? buildHeatmapGrid(merged, range, 26) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [merged, rangeKey, lang],
  );

  const setPreset = (preset: StatsRangePreset) => {
    if (preset === 'custom') {
      setPickerAnchor(customBtnRef.current?.getBoundingClientRect() ?? null);
      return;
    }
    setRange({ preset });
  };

  const tools = Object.keys(data?.totals ?? {}) as ToolKind[];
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
        {tools.map((t) => {
          const u = data!.totals[t];
          const tok = tokensOf(u);
          return (
            <div key={t} className="tile">
              <div className="row">
                <ToolBadge tool={t} size={18} /> {TOOL_LABEL[t] ?? t}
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
      {tools.length > 0 && (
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
          {chartView === 'bars' && chart ? (
            <UsageBarChart buckets={chart.buckets} max={chart.max} tools={tools} metric={metric} />
          ) : heatGrid ? (
            <UsageHeatmap grid={heatGrid} useCost={metric === 'cost'} />
          ) : null}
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
