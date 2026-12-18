import { useEffect, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../i18n';
import {
  buildHeatmapGrid,
  filterStatsHosts,
  fmtTokens,
  formatRangeShort,
  HEATMAP_DAYS,
  HEATMAP_RANGE,
  nextProjectKeyOnHostChange,
  reconcileProjectKeyForHost,
  resolveRangeBounds,
  resolveSelectedProject,
  usageToolColor,
  useMultiHostStats,
  type StatsRange,
  type StatsRangePreset,
} from '../stats';
import type { HostEntry } from '../store';
import { parseUsageToolKey, type AcpAgentInfo, type AgentId, type AgentInfo } from '../types';
import { lsGet, lsSet, timeAgo } from '../util';
import { Icon, ToolBadge } from './Icon';
import { openMenu } from './Overlay';
import { QuotaAccordion, quotaToolsFor, useHostQuotas } from './StatsView';
import { DateRangePopover, UsageHeatmap } from './StatsWidgets';

const t = getT('statsWidgets');
const ts = getT('statsView');
const RANGE_LS_KEY = 'ns-stats-range';

type Tab = 'overview' | 'models' | 'quota';

function loadSavedRange(): StatsRange {
  const saved = lsGet<StatsRange | null>(RANGE_LS_KEY, null);
  if (saved && ['all', '30d', '7d', 'today', 'custom'].includes(saved.preset)) return saved;
  return { preset: '30d' };
}

export function NewSessionStats({
  hosts,
  currentHostId,
  currentTool,
  collapsed,
}: {
  hosts: HostEntry[];
  currentHostId: string;
  currentTool?: AgentId;
  collapsed: boolean;
}) {
  const [, lang] = useLang();
  const [tab, setTab] = useState<Tab>('overview');
  const [range, setRange] = useState<StatsRange>(loadSavedRange);
  const [hostFilterId, setHostFilterId] = useState<string | null>(null);
  const [projectKey, setProjectKey] = useState<string | null>(null);
  const [force, setForce] = useState(0);
  const [heatForce, setHeatForce] = useState(0);
  const [pickerAnchor, setPickerAnchor] = useState<DOMRect | null>(null);
  const [quotaHostId, setQuotaHostId] = useState(currentHostId);
  const prevCurrentHostRef = useRef(currentHostId);
  const customBtnRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    const hostChanged = prevCurrentHostRef.current !== currentHostId;
    prevCurrentHostRef.current = currentHostId;
    if (hostChanged) {
      if (hosts.some((h) => h.config.id === currentHostId)) {
        setQuotaHostId(currentHostId);
      }
      return;
    }
    // Keep the user's chosen quota host across parent re-renders unless it disconnected
    setQuotaHostId((prev) => {
      if (hosts.some((h) => h.config.id === prev)) return prev;
      return hosts.some((h) => h.config.id === currentHostId) ? currentHostId : hosts[0]?.config.id ?? prev;
    });
  }, [currentHostId, hosts]);

  const selectedHost = useMemo(
    () => (hostFilterId ? hosts.find((h) => h.config.id === hostFilterId) ?? null : null),
    [hosts, hostFilterId],
  );
  const effectiveHostFilterId = selectedHost ? selectedHost.config.id : null;
  const statsHosts = useMemo(() => filterStatsHosts(hosts, effectiveHostFilterId), [hosts, effectiveHostFilterId]);
  const allAcpAgents = useMemo(() => {
    const map = new Map<string, AcpAgentInfo>();
    for (const h of statsHosts) {
      for (const a of h.status.hello?.acpAgents ?? []) {
        if (!map.has(a.id)) map.set(a.id, a);
      }
    }
    return [...map.values()];
  }, [statsHosts]);
  const allAgents = useMemo(() => {
    const map = new Map<string, AgentInfo>();
    for (const h of statsHosts) {
      for (const a of h.status.hello?.agents ?? []) {
        if (!map.has(a.id)) map.set(a.id, a);
      }
    }
    return [...map.values()];
  }, [statsHosts]);
  const effectiveProjectKey = useMemo(
    () =>
      reconcileProjectKeyForHost(
        projectKey,
        effectiveHostFilterId,
        hosts.map((h) => h.config.id),
      ),
    [projectKey, effectiveHostFilterId, hosts],
  );

  const { merged, projects, loading, errorCount } = useMultiHostStats({
    hosts: statsHosts,
    range,
    projectKey: effectiveProjectKey,
    enabled: !collapsed,
    force,
  });

  const heatStats = useMultiHostStats({
    hosts: statsHosts,
    range: HEATMAP_RANGE,
    projectKey: effectiveProjectKey,
    enabled: !collapsed && tab === 'overview' && range.preset !== 'all',
    force: Math.max(force, heatForce),
  });

  // Clear host filter if that host disconnected
  useEffect(() => {
    if (hostFilterId && !hosts.some((h) => h.config.id === hostFilterId)) {
      setHostFilterId(null);
    }
  }, [hosts, hostFilterId]);

  // Clear project filter if its host disconnected or no longer matches the host filter
  useEffect(() => {
    if (projectKey !== effectiveProjectKey) setProjectKey(effectiveProjectKey);
  }, [projectKey, effectiveProjectKey]);

  const heatSource = range.preset === 'all' ? (merged ?? heatStats.merged) : heatStats.merged;
  const heatLoading = range.preset === 'all' ? loading : heatStats.loading;
  const heatFailed =
    !heatSource && !heatLoading && (range.preset === 'all' ? errorCount > 0 : heatStats.errorCount > 0);
  const heatGrid = useMemo(
    () => (heatSource || heatLoading ? buildHeatmapGrid(heatSource, HEATMAP_DAYS) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [heatSource, heatLoading, lang],
  );

  const activeQuotaHost = hosts.find((h) => h.config.id === quotaHostId) ?? hosts[0];
  // Lazy-load quotas only when the Quota tab is actually open and expanded
  const quotas = useHostQuotas(
    !collapsed && tab === 'quota' ? activeQuotaHost?.config.id : undefined,
    { currentTool },
  );

  if (collapsed || !hosts.length) return null;

  const setPreset = (preset: StatsRangePreset) => {
    if (preset === 'custom') {
      setPickerAnchor(customBtnRef.current?.getBoundingClientRect() ?? null);
      return;
    }
    const next: StatsRange = { preset };
    setRange(next);
    lsSet(RANGE_LS_KEY, next);
  };

  const applyCustom = (from: string, to: string) => {
    const next: StatsRange = { preset: 'custom', from, to };
    setRange(next);
    lsSet(RANGE_LS_KEY, next);
  };

  const selectHostFilter = (nextHostId: string | null) => {
    setHostFilterId(nextHostId);
    setProjectKey((prev) => nextProjectKeyOnHostChange(prev, nextHostId));
  };

  const bounds = resolveRangeBounds(range);
  const customShort = formatRangeShort(range);
  const selectedProj = resolveSelectedProject(effectiveProjectKey, projects, hosts);
  const menuProjects =
    selectedProj && !projects.some((p) => p.key === selectedProj.key)
      ? [selectedProj, ...projects]
      : projects;
  const multiHost = hosts.length > 1;
  const hasQuotaTools = quotaToolsFor(activeQuotaHost?.status.hello?.tools, activeQuotaHost?.status.hello?.agents).length > 0;

  const primaryTokenStr = merged
    ? merged.totalTokens > 0 || merged.totalCredits <= 0
      ? fmtTokens(merged.totalTokens)
      : t('creditsVal', { v: merged.totalCredits.toFixed(2) })
    : '—';

  const hasCost = !!merged && merged.totalCostUsd > 0;
  const hasExtraCredits = !!merged && merged.totalTokens > 0 && merged.totalCredits > 0;

  return (
    <section className="ns-stats-card" aria-label={t('tabOverview')}>
      <div className="ns-stats-bar">
        <div className="seg">
          <button type="button" className={tab === 'overview' ? 'active' : ''} onClick={() => setTab('overview')}>
            {t('tabOverview')}
          </button>
          <button type="button" className={tab === 'models' ? 'active' : ''} onClick={() => setTab('models')}>
            {t('tabModels')}
          </button>
          <button type="button" className={tab === 'quota' ? 'active' : ''} onClick={() => setTab('quota')}>
            {t('tabQuota')}
          </button>
        </div>

        {tab !== 'quota' && (
          <>
            {multiHost && (
              <button
                type="button"
                className="ns-stats-proj ns-stats-host"
                title={selectedHost ? selectedHost.config.name : t('allHosts')}
                onClick={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
                    {
                      label: t('allHosts'),
                      active: effectiveHostFilterId === null,
                      run: () => selectHostFilter(null),
                    },
                    '-',
                    ...hosts.map((h) => ({
                      label: h.config.name,
                      icon: h.config.kind === 'local' ? 'laptop' : 'server',
                      active: effectiveHostFilterId === h.config.id,
                      run: () => selectHostFilter(h.config.id),
                    })),
                  ]);
                }}
              >
                {selectedHost && <Icon name={selectedHost.config.kind === 'local' ? 'laptop' : 'server'} size={11} />}
                <span className="truncate">{selectedHost ? selectedHost.config.name : t('allHosts')}</span>
                <Icon name="down" size={11} />
              </button>
            )}
            <button
              type="button"
              className="ns-stats-proj"
              title={selectedProj ? selectedProj.label : t('allProjects')}
              onClick={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
                  {
                    label: t('allProjects'),
                    active: effectiveProjectKey === null,
                    run: () => setProjectKey(null),
                  },
                  ...(menuProjects.length ? (['-'] as const) : []),
                  ...menuProjects.map((p) => ({
                    label: p.baseName,
                    hint: !effectiveHostFilterId && multiHost ? `${p.hostName} · ${p.label}` : p.label,
                    active: effectiveProjectKey === p.key,
                    run: () => setProjectKey(p.key),
                  })),
                ]);
              }}
            >
              <span className="truncate">{selectedProj ? selectedProj.baseName : t('allProjects')}</span>
              <Icon name="down" size={11} />
            </button>

            <div className="ns-stats-r">
              <div className="seg">
                <button type="button" className={range.preset === 'all' ? 'active' : ''} onClick={() => setPreset('all')}>
                  {t('presetAll')}
                </button>
                <button type="button" className={range.preset === '30d' ? 'active' : ''} onClick={() => setPreset('30d')}>
                  {t('preset30d')}
                </button>
                <button type="button" className={range.preset === '7d' ? 'active' : ''} onClick={() => setPreset('7d')}>
                  {t('preset7d')}
                </button>
                <button type="button" className={range.preset === 'today' ? 'active' : ''} onClick={() => setPreset('today')}>
                  {t('presetToday')}
                </button>
                <button
                  ref={customBtnRef}
                  type="button"
                  className={range.preset === 'custom' ? 'active' : ''}
                  onClick={() => setPreset('custom')}
                >
                  {range.preset === 'custom' && customShort ? customShort : t('presetCustom')}
                </button>
              </div>
              <button
                type="button"
                className="ns-stats-ref"
                title={t('refresh')}
                aria-label={t('refresh')}
                onClick={() => setForce(Date.now())}
              >
                <Icon name="refresh" size={13} />
              </button>
            </div>
          </>
        )}
        {tab === 'quota' && (
          <>
            {multiHost && activeQuotaHost && (
              <button
                type="button"
                className="ns-stats-proj"
                title={activeQuotaHost.config.name}
                onClick={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  openMenu(
                    { clientX: r.left, clientY: r.bottom + 4 },
                    hosts.map((h) => ({
                      label: h.config.name,
                      icon: h.config.kind === 'local' ? 'laptop' : 'server',
                      active: h.config.id === activeQuotaHost.config.id,
                      run: () => setQuotaHostId(h.config.id),
                    })),
                  );
                }}
              >
                <span className="truncate">{activeQuotaHost.config.name}</span>
                <Icon name="down" size={11} />
              </button>
            )}
            <div className="ns-stats-r">
              {quotas.hasInactiveHost && (
                <button
                  type="button"
                  className="ns-quota-probe"
                  disabled={quotas.anyLoading}
                  title={ts('probeAll')}
                  onClick={() => quotas.refresh(true)}
                >
                  {ts('probeAllShort')}
                </button>
              )}
              {quotas.lastUpdatedAt && (
                <span className="qd-upd">{ts('updatedAgo', { v: timeAgo(quotas.lastUpdatedAt) })}</span>
              )}
              <button
                type="button"
                className="ns-stats-ref"
                disabled={quotas.allLoading || !hasQuotaTools}
                title={t('refresh')}
                aria-label={t('refresh')}
                onClick={() => quotas.refresh(false)}
              >
                <Icon name="refresh" size={13} />
              </button>
            </div>
          </>
        )}
      </div>

      {tab === 'overview' && (
        <div className="ns-stats-body">
          {loading && !merged && !heatSource ? (
            <div className="ns-stats-empty muted small">{t('loading')}</div>
          ) : !merged && errorCount > 0 && !heatSource ? (
            <div className="ns-stats-empty muted small">{t('loadFailed')}</div>
          ) : (
            <>
              <div className="ns-kpi-grid">
                <div className="ns-kpi">
                  <div className="ns-kpi-lbl">{t('sessions')}</div>
                  <div className="ns-kpi-val">{merged?.sessions != null ? merged.sessions : '—'}</div>
                </div>
                <div className="ns-kpi">
                  <div className="ns-kpi-lbl">{t('messages')}</div>
                  <div className="ns-kpi-val">{merged?.messages != null ? merged.messages : '—'}</div>
                </div>
                <div className="ns-kpi">
                  <div className="ns-kpi-lbl">
                    {merged && merged.totalTokens === 0 && merged.totalCredits > 0 ? t('totalCredits') : t('totalTokens')}
                  </div>
                  <div className="ns-kpi-val">{primaryTokenStr}</div>
                  {(hasCost || hasExtraCredits) && (
                    <div className="ns-kpi-sub truncate">
                      {hasCost && <span>{t('costVal', { v: merged!.totalCostUsd.toFixed(2) })}</span>}
                      {hasExtraCredits && <span>{t('creditsVal', { v: merged!.totalCredits.toFixed(1) })}</span>}
                    </div>
                  )}
                </div>
                <div className="ns-kpi">
                  <div className="ns-kpi-lbl">{t('activeDays')}</div>
                  <div className="ns-kpi-val">{merged ? merged.activeDays : '—'}</div>
                </div>
                <div className="ns-kpi">
                  <div className="ns-kpi-lbl">{t('cacheHitRate')}</div>
                  <div className="ns-kpi-val">
                    {merged?.cacheHitRate != null ? `${(merged.cacheHitRate * 100).toFixed(1)}%` : '—'}
                  </div>
                </div>
                <div className="ns-kpi">
                  <div className="ns-kpi-lbl">{t('topModel')}</div>
                  <div className="ns-kpi-val ns-kpi-model" title={merged?.topModel ?? undefined}>
                    {merged?.topModel ? (
                      <>
                        {merged.topModelTool && (() => {
                          const parsed = parseUsageToolKey(merged.topModelTool, allAcpAgents, allAgents);
                          return (
                            <ToolBadge
                              tool={parsed.tool}
                              size={13}
                              label={parsed.acpAgent?.name || parsed.label}
                              color={parsed.color}
                            />
                          );
                        })()}
                        <span className="truncate">{merged.topModel}</span>
                      </>
                    ) : (
                      '—'
                    )}
                  </div>
                </div>
              </div>
              {heatFailed ? (
                <div className="hm-err muted small">
                  <span>{t('heatmapLoadFailed')}</span>
                  <button type="button" className="link-btn small" onClick={() => setHeatForce(Date.now())}>
                    {t('retry')}
                  </button>
                </div>
              ) : (
                heatGrid && <UsageHeatmap grid={heatGrid} compact acpAgents={allAcpAgents} agents={allAgents} />
              )}
            </>
          )}
        </div>
      )}

      {tab === 'models' && (
        <div className="ns-stats-body">
          {loading && !merged ? (
            <div className="ns-stats-empty muted small">{t('loading')}</div>
          ) : !merged || merged.modelRanking.length === 0 ? (
            <div className="ns-stats-empty muted small">{t('noModels')}</div>
          ) : (
            <div className="ns-model-list">
              {merged.modelRanking.map((m) => {
                const parsed = parseUsageToolKey(m.tool, allAcpAgents, allAgents);
                const barColor = usageToolColor(m.tool, allAcpAgents, allAgents);
                return (
                <div key={`${m.tool}:${m.model}`} className="ns-model-row">
                  <div className="ns-model-head">
                    <ToolBadge tool={parsed.tool} size={14} label={parsed.acpAgent?.name || parsed.label} color={parsed.color} />
                    <span className="ns-model-name truncate" title={m.model}>
                      {m.model}
                    </span>
                    <span className="ns-model-tool muted">{parsed.label}</span>
                    <span className="grow" />
                    <span className="ns-model-val">
                      {m.unit === 'credits' ? t('creditsVal', { v: m.value.toFixed(2) }) : fmtTokens(m.value)}
                    </span>
                    <span className="ns-model-pct muted">{(m.share * 100).toFixed(1)}%</span>
                  </div>
                  <div className="ns-model-track">
                    <i
                      style={{
                        width: `${Math.max(2, Math.min(100, m.share * 100))}%`,
                        background: barColor === 'var(--text-3)' ? 'var(--unread)' : barColor,
                      }}
                    />
                  </div>
                </div>
                );
              })}
            </div>
          )}
        </div>
      )}

      {tab === 'quota' && (
        <div className="ns-stats-body ns-quota-wrap">
          {activeQuotaHost && hasQuotaTools ? (
            <QuotaAccordion
              hostId={activeQuotaHost.config.id}
              tools={quotas.revealedTools}
              primaryTools={quotas.primaryTools}
              secondaryTools={quotas.secondaryTools}
              othersExpanded={quotas.othersExpanded}
              onToggleOthers={quotas.setOthersExpanded}
              onProbeTool={quotas.probeTool}
              byTool={quotas.byTool}
              currentTool={currentTool}
              defaultExpand="current"
            />
          ) : (
            <div className="ns-stats-empty muted small">{t('noQuotaTools')}</div>
          )}
        </div>
      )}

      <DateRangePopover
        open={!!pickerAnchor}
        anchor={pickerAnchor}
        from={bounds.from ?? range.from ?? bounds.to}
        to={bounds.to}
        onApply={applyCustom}
        onClose={() => setPickerAnchor(null)}
      />
    </section>
  );
}
