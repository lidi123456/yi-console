// The parts of the overview page around the active worklist: projects, activity, usage stats,
// the telemetry usage ribbon cell, and the quota dialog. Everything that asks a host for data
// does so only while the page is visible and the panel is on screen, and caches the answer
// (see docs/internals/frontend-ui.md, "Overview").
import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { projKey, useFeed, usePageVisible, type FeedItem } from '../overview';
import { navigate, openNewSession, useStore, type HostEntry } from '../store';
import { sideChatTitle } from '../sideChat';
import { rpc } from '../transport';
import { sessionProjectDir, type GitStatus, type ToolKind } from '../types';
import {
  buildChartBuckets,
  buildHeatmapGrid,
  dayKey,
  fmtTokens,
  formatRangeShort,
  HEATMAP_DAYS,
  HEATMAP_RANGE,
  resolveRangeBounds,
  tokensOf,
  useMultiHostStats,
  type StatsRange,
  type StatsRangePreset,
} from '../stats';
import { basename, clock, lsGet, lsSet, shortPath, timeAgo } from '../util';
import { isAccountManagerOpen } from './AccountManagerModal';
import type { Item } from './Home';
import { Icon, ToolBadge } from './Icon';
import { showChanges } from './SessionActions';
import { QuotaAccordion, quotaToolsFor, useHostQuotas, useQuotaExpandState } from './StatsView';
import { DateRangePopover, UsageBarChart, UsageHeatmap } from './StatsWidgets';

const t = getT('home');
const ts = getT('statsView');
const tw = getT('statsWidgets');

/** Projects listed in the workspace tab */
const PROJ_MAX = 6;
/** git.status / stats.usage answers are reused this long (git also refreshes when a turn in that directory ends) */
const GIT_TTL = 10 * 60_000;
const FEED_SHOWN = 12;

/** True once the element has come near the viewport (stays true) */
function useInView(ref: React.RefObject<HTMLElement | null>) {
  const [v, setV] = useState(false);
  useEffect(() => {
    if (v || !ref.current) return;
    if (typeof IntersectionObserver === 'undefined') {
      setV(true);
      return;
    }
    const o = new IntersectionObserver(
      (es) => {
        if (es.some((e) => e.isIntersecting)) {
          setV(true);
          o.disconnect();
        }
      },
      { rootMargin: '200px' },
    );
    o.observe(ref.current);
    return () => o.disconnect();
  }, [v, ref]);
  return v;
}

const isConnected = (h: HostEntry) => h.status.status === 'connected';

// ---------- Projects ----------

interface Project {
  key: string;
  hostId: string;
  hostName: string;
  home?: string;
  cwd: string;
  tools: ToolKind[];
  last: number;
  /** Latest turn end in the directory: git status is refetched when it changes */
  lastEnd: number;
  /** Most recently updated session there (opens "Changes") */
  latest: Item;
  /** Most recently updated session directly in `cwd` (non-worktree), if any */
  direct?: Item;
}

const gitCache = new Map<string, { at: number; lastEnd: number; v: GitStatus | null }>();
const gitInflight = new Set<string>();

export function buildOverviewProjects(items: readonly Item[]): Project[] {
  const by = new Map<string, Project>();
  for (const x of items) {
    if (x.s.tool === 'browser') continue;
    const dir = sessionProjectDir(x.s);
    const key = projKey(x.hostId, dir);
    let p = by.get(key);
    if (!p) {
      p = { key, hostId: x.hostId, hostName: x.hostName, home: x.home, cwd: dir, tools: [], last: 0, lastEnd: 0, latest: x };
      by.set(key, p);
    }
    if (!p.tools.includes(x.s.tool)) p.tools.push(x.s.tool);
    if (x.s.updatedAt > p.last) {
      p.last = x.s.updatedAt;
      p.latest = x;
    }
    if (x.s.cwd === dir && (!p.direct || x.s.updatedAt > p.direct.s.updatedAt)) {
      p.direct = x;
    }
    p.lastEnd = Math.max(p.lastEnd, x.s.turn?.endedAt ?? 0);
  }
  return [...by.values()].sort((a, b) => b.last - a.last).slice(0, PROJ_MAX);
}

export function ProjectPanel({
  items,
  filter,
  setFilter,
  multi,
  embedded = false,
  refreshSeq = 0,
}: {
  items: Item[];
  filter: string | null;
  setFilter: (k: string | null) => void;
  multi: boolean;
  embedded?: boolean;
  refreshSeq?: number;
}) {
  const hosts = useStore((s) => s.hosts);
  const projects = useMemo(() => buildOverviewProjects(items), [items]);
  const ref = useRef<HTMLDivElement>(null);
  const inView = useInView(ref);
  const visible = usePageVisible();
  const [, setTick] = useState(0);
  const [localForce, setLocalForce] = useState(0);
  const force = Math.max(localForce, refreshSeq);
  const up = (hostId: string) => hosts.some((h) => h.config.id === hostId && isConnected(h));

  useEffect(() => {
    if (!inView || !visible) return;
    for (const p of projects) {
      const c = gitCache.get(p.key);
      const stale = !c || c.lastEnd !== p.lastEnd || Date.now() - c.at > GIT_TTL || (force && c.at < force);
      if (!stale || gitInflight.has(p.key) || !up(p.hostId)) continue;
      gitInflight.add(p.key);
      const done = (v: GitStatus | null) => {
        gitCache.set(p.key, { at: Date.now(), lastEnd: p.lastEnd, v });
        gitInflight.delete(p.key);
        setTick((n) => n + 1);
      };
      // Older daemons don't know git.status: show nothing for a while instead of asking again
      rpc<GitStatus | null>(p.hostId, 'git.status', { cwd: p.cwd }).then(done, () => done(null));
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [projects, inView, visible, force, hosts]);

  const rows = (
    <div className="ov-proj-list" ref={ref}>
      {projects.length === 0 ? (
        <div className="ov-feed-empty muted small">{t('emptyRest')}</div>
      ) : (
        projects.map((p) => {
          const g = gitCache.get(p.key);
          const sel = filter === p.key;
          return (
            <div
              key={p.key}
              className={`ov-proj${sel ? ' sel' : ''}`}
              role="button"
              tabIndex={0}
              onClick={() => setFilter(sel ? null : p.key)}
              onKeyDown={(e) => e.key === 'Enter' && e.target === e.currentTarget && setFilter(sel ? null : p.key)}
              title={p.cwd}
            >
              <div className="ov-proj-name">
                <span className="truncate">{basename(p.cwd) || p.cwd}</span>
                {multi && <span className="muted small">{p.hostName}</span>}
              </div>
              <div className="ov-proj-sub">
                {!g ? (
                  <span className="ov-clean">{up(p.hostId) ? '…' : shortPath(p.cwd, p.home)}</span>
                ) : g.v ? (
                  <>
                    <span className="ov-br">
                      {g.v.branch}
                      {g.v.ahead > 0 && ` ↑${g.v.ahead}`}
                      {g.v.behind > 0 && ` ↓${g.v.behind}`}
                    </span>
                    {g.v.changed > 0 ? (
                      <span className="ov-dirty">
                        <span className="sdot sdot-attn" />
                        {t('uncommitted', { count: g.v.changed })}
                      </span>
                    ) : (
                      <span className="ov-clean">{t('noUncommitted')}</span>
                    )}
                  </>
                ) : (
                  <span className="ov-clean">{t('notAGitRepo')}</span>
                )}
              </div>
              <div className="ov-proj-tools">
                {p.tools.slice(0, 4).map((k) => (
                  <ToolBadge key={k} tool={k} size={16} />
                ))}
              </div>
              <div className="ov-proj-acts" onClick={(e) => e.stopPropagation()}>
                {!!g?.v?.changed && (
                  <button className="btn small" onClick={() => showChanges(p.hostId, (p.direct ?? p.latest).s.id, p.cwd)}>
                    {t('changes')}
                  </button>
                )}
                {up(p.hostId) && (
                  <button className="btn small" onClick={() => openNewSession({ hostId: p.hostId, cwd: p.cwd })}>
                    {t('newSession2')}
                  </button>
                )}
              </div>
            </div>
          );
        })
      )}
    </div>
  );

  if (embedded) return rows;

  return (
    <section className="ov-panel">
      <div className="ov-panel-h">
        {t('projects')}
        <span className="muted">{t('clickToFilter')}</span>
        <button className="ov-panel-lnk" onClick={() => setLocalForce(Date.now())} title={t('refresh')}>
          <Icon name="refresh" size={13} />
        </button>
      </div>
      {rows}
    </section>
  );
}

// ---------- Activity ----------

function feedText(f: FeedItem) {
  switch (f.kind) {
    case 'permission':
      return t('feedPermission', { v: f.text ?? '' });
    case 'question':
      return t('feedQuestion');
    case 'rejected':
      return t('rejected', { v: f.text ?? '' });
    case 'error':
      return t('feedError');
    case 'limit':
      return f.resumeAt ? t('feedLimitAt', { v: clock(f.resumeAt) }) : t('feedLimit');
    default:
      return f.files ? t('feedDoneFiles', { count: f.files }) : t('feedDone');
  }
}

const FEED_ICON: Record<FeedItem['kind'], [string, string]> = {
  permission: ['warn', 'shield'],
  question: ['warn', 'chat'],
  done: ['ok', 'check'],
  rejected: ['err', 'x'],
  error: ['err', 'x'],
  limit: ['info', 'clock'],
};

export function useVisibleFeedCount(items: readonly Item[]): number {
  const feed = useFeed();
  const keys = useMemo(() => new Set(items.map((x) => `${x.hostId}::${x.s.id}`)), [items]);
  return useMemo(() => feed.filter((f) => keys.has(`${f.hostId}::${f.sessionId}`)).length, [feed, keys]);
}

// `now` only re-renders the "x ago" texts
export function FeedPanel({ items, embedded = false }: { items: Item[]; now: number; embedded?: boolean }) {
  const feed = useFeed();
  const byKey = useMemo(() => new Map(items.map((x) => [`${x.hostId}::${x.s.id}`, x])), [items]);
  const list = feed.filter((f) => byKey.has(`${f.hostId}::${f.sessionId}`)).slice(0, FEED_SHOWN);

  const body =
    list.length === 0 ? (
      <div className="ov-feed-empty muted small">{t('feedEmpty')}</div>
    ) : (
      <ul className="ov-feed">
        {list.map((f) => {
          const x = byKey.get(`${f.hostId}::${f.sessionId}`)!;
          const [cls, icon] = FEED_ICON[f.kind];
          const title = x.parent ? sideChatTitle(x.s) : x.s.title || t('newSession');
          const parentTitle = x.parent ? x.parent.title || t('newSession') : undefined;
          return (
            <li
              key={f.id}
              role="button"
              tabIndex={0}
              title={parentTitle ? `← ${parentTitle}` : undefined}
              onClick={() => navigate({ kind: 'session', hostId: f.hostId, sessionId: f.sessionId })}
              onKeyDown={(e) => e.key === 'Enter' && navigate({ kind: 'session', hostId: f.hostId, sessionId: f.sessionId })}
            >
              <span className={`ov-ic ${cls}`}>
                <Icon name={icon} size={11} />
              </span>
              <span className="min0">
                {x.parent && (
                  <span className={`ov-feed-tag${x.s.review ? ' is-review' : ''}`}>
                    {x.s.review ? t('reviewTagShort') : t('sideChatBadge')}
                  </span>
                )}
                <b className="ov-feed-title">{title}</b> <span className="ov-feed-s">{feedText(f)}</span>
              </span>
              <span className="ov-feed-w">{timeAgo(f.at)}</span>
            </li>
          );
        })}
      </ul>
    );

  if (embedded) return body;

  return (
    <section className="ov-panel">
      <div className="ov-panel-h">
        {t('activity')}
        <span className="muted">{t('sinceAppOpened')}</span>
      </div>
      {body}
    </section>
  );
}

// ---------- Telemetry ribbon usage cell (reuses the 7d multi-host stats cache) ----------

const RIBBON_RANGE: StatsRange = { preset: '7d' };

export function UsageRibbonCell({ hosts, onClick }: { hosts: HostEntry[]; onClick: () => void }) {
  const [, lang] = useLang();
  const visible = usePageVisible();
  const { merged, loading } = useMultiHostStats({
    hosts,
    range: RIBBON_RANGE,
    projectKey: null,
    enabled: visible && hosts.length > 0,
    force: 0,
  });

  const useCost =
    !!merged &&
    merged.daily.some((r) => r.usage.costUsd > 0) &&
    merged.daily.every((r) => r.usage.costUsd > 0 || !tokensOf(r.usage));
  const useCreditsOnly = !!merged && !useCost && merged.totalTokens === 0 && merged.totalCredits > 0;
  const metric: 'tokens' | 'credits' | 'cost' = useCost ? 'cost' : useCreditsOnly ? 'credits' : 'tokens';

  const chart = useMemo(
    () => (merged ? buildChartBuckets(merged, RIBBON_RANGE, metric) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [merged, metric, lang],
  );

  const todayStr = dayKey(new Date());
  const todaySum = Object.values(merged?.byDayTool[todayStr] ?? {}).reduce(
    (a, u) => a + (useCost ? u.costUsd : useCreditsOnly ? u.credits : tokensOf(u)),
    0,
  );
  const totalVal = merged ? (useCost ? merged.totalCostUsd : useCreditsOnly ? merged.totalCredits : merged.totalTokens) : 0;
  const fmt = (v: number) =>
    useCost ? `$${v.toFixed(2)}` : useCreditsOnly ? tw('creditsVal', { v: v.toFixed(2) }) : fmtTokens(v);

  const subText = merged
    ? merged.cacheHitRate != null
      ? t('usageRibbonSub', { total: fmt(totalVal), cache: `${(merged.cacheHitRate * 100).toFixed(1)}%` })
      : t('usageRibbonSubNoCache', { total: fmt(totalVal) })
    : loading
      ? t('loading')
      : t('noUsage');

  const sparkBuckets = chart?.buckets.slice(-7) ?? [];
  const sparkMax = chart?.max || 1;

  return (
    <button type="button" className="ov-ribbon-cell ov-ribbon-usage" onClick={onClick}>
      <div className="ov-ribbon-copy">
        <div className="ov-ribbon-lbl">{t('todayUsage')}</div>
        <div className="ov-ribbon-val">{merged ? fmt(todaySum) : '—'}</div>
        <div className="ov-ribbon-sub truncate">{subText}</div>
      </div>
      {sparkBuckets.length > 0 && (
        <div className="ov-ribbon-spark" aria-hidden="true">
          {sparkBuckets.map((b, i) => {
            const pct = b.total > 0 ? Math.max(10, Math.round((b.total / sparkMax) * 100)) : 6;
            const isLast = i === sparkBuckets.length - 1;
            return <i key={b.key} style={{ height: `${pct}%` }} className={isLast ? 'is-today' : ''} />;
          })}
        </div>
      )}
    </button>
  );
}

// ---------- Usage stats (custom range, bar chart / heatmap) ----------

const OV_RANGE_KEY = 'ov-stats-range';
const OV_VIEW_KEY = 'ov-stats-view';

function loadOvRange(): StatsRange {
  const saved = lsGet<StatsRange | null>(OV_RANGE_KEY, null);
  if (saved && ['7d', '30d', 'all', 'custom'].includes(saved.preset)) return saved;
  return { preset: '7d' };
}

export function WeekPanel({ hosts, embedded = false }: { hosts: HostEntry[]; embedded?: boolean }) {
  const [, lang] = useLang();
  const ref = useRef<HTMLDivElement>(null);
  const inView = useInView(ref);
  const [range, setRange] = useState<StatsRange>(loadOvRange);
  const [view, setView] = useState<'bars' | 'heatmap'>(() => (lsGet<string>(OV_VIEW_KEY, 'bars') === 'heatmap' ? 'heatmap' : 'bars'));
  const [force, setForce] = useState(0);
  const [heatForce, setHeatForce] = useState(0);
  const [pickerAnchor, setPickerAnchor] = useState<DOMRect | null>(null);
  const customBtnRef = useRef<HTMLButtonElement>(null);

  const { merged, loading, errorCount } = useMultiHostStats({
    hosts,
    range,
    projectKey: null,
    enabled: inView,
    force,
  });

  const heatStats = useMultiHostStats({
    hosts,
    range: HEATMAP_RANGE,
    projectKey: null,
    enabled: inView && view === 'heatmap' && range.preset !== 'all',
    force: Math.max(force, heatForce),
  });

  const setPreset = (preset: StatsRangePreset) => {
    if (preset === 'custom') {
      setPickerAnchor(customBtnRef.current?.getBoundingClientRect() ?? null);
      return;
    }
    const next: StatsRange = { preset };
    setRange(next);
    lsSet(OV_RANGE_KEY, next);
  };

  const applyCustom = (from: string, to: string) => {
    const next: StatsRange = { preset: 'custom', from, to };
    setRange(next);
    lsSet(OV_RANGE_KEY, next);
  };

  const pickView = (v: 'bars' | 'heatmap') => {
    setView(v);
    lsSet(OV_VIEW_KEY, v);
  };

  // Cost only when every record has one: a mix (API-priced and subscription tools) would leave most bars empty
  const useCost =
    !!merged &&
    merged.daily.some((r) => r.usage.costUsd > 0) &&
    merged.daily.every((r) => r.usage.costUsd > 0 || !tokensOf(r.usage));
  const useCreditsOnly = !!merged && !useCost && merged.totalTokens === 0 && merged.totalCredits > 0;
  const metric: 'tokens' | 'credits' | 'cost' = useCost ? 'cost' : useCreditsOnly ? 'credits' : 'tokens';

  const chart = useMemo(
    () => (merged ? buildChartBuckets(merged, range, metric) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [merged, range, metric, lang],
  );
  const heatSource = range.preset === 'all' ? (merged ?? heatStats.merged) : heatStats.merged;
  const heatLoading = range.preset === 'all' ? loading : heatStats.loading;
  const heatFailed =
    !heatSource && !heatLoading && (range.preset === 'all' ? errorCount > 0 : heatStats.errorCount > 0);
  const heatUseCost =
    !!heatSource &&
    heatSource.daily.some((r) => r.usage.costUsd > 0) &&
    heatSource.daily.every((r) => r.usage.costUsd > 0 || !tokensOf(r.usage));
  const heatGrid = useMemo(
    () => (view === 'heatmap' && (heatSource || heatLoading) ? buildHeatmapGrid(heatSource, HEATMAP_DAYS) : null),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [view, heatSource, heatLoading, lang],
  );

  const bounds = resolveRangeBounds(range);
  const customShort = formatRangeShort(range);
  const todayStr = dayKey(new Date());
  const todayInRange = bounds.all || (bounds.from !== null && todayStr >= bounds.from && todayStr <= bounds.to);
  const todaySum = Object.values(merged?.byDayTool[todayStr] ?? {}).reduce(
    (a, u) => a + (useCost ? u.costUsd : useCreditsOnly ? u.credits : tokensOf(u)),
    0,
  );
  const totalVal = merged ? (useCost ? merged.totalCostUsd : useCreditsOnly ? merged.totalCredits : merged.totalTokens) : 0;
  const fmt = (v: number) =>
    useCost ? `$${v.toFixed(2)}` : useCreditsOnly ? tw('creditsVal', { v: v.toFixed(2) }) : fmtTokens(v);
  const fmtTotal = (v: number) =>
    useCost ? `$${v.toFixed(2)}` : useCreditsOnly ? tw('creditsVal', { v: v.toFixed(2) }) : `${fmtTokens(v)} tokens`;

  const controls = (
    <div className="ov-week-ctrl">
      <div className="ov-week-seg">
        <button type="button" className={range.preset === '7d' ? 'on' : ''} onClick={() => setPreset('7d')}>
          {tw('preset7d')}
        </button>
        <button type="button" className={range.preset === '30d' ? 'on' : ''} onClick={() => setPreset('30d')}>
          {tw('preset30d')}
        </button>
        <button type="button" className={range.preset === 'all' ? 'on' : ''} onClick={() => setPreset('all')}>
          {tw('presetAll')}
        </button>
        <button
          ref={customBtnRef}
          type="button"
          className={range.preset === 'custom' ? 'on' : ''}
          onClick={() => setPreset('custom')}
        >
          {tw('presetCustom')}
        </button>
      </div>
      <div className="ov-week-seg ov-week-views">
        <button
          type="button"
          className={view === 'bars' ? 'on' : ''}
          title={t('viewBars')}
          aria-label={t('viewBars')}
          onClick={() => pickView('bars')}
        >
          <Icon name="chart" size={12} />
        </button>
        <button
          type="button"
          className={view === 'heatmap' ? 'on' : ''}
          title={t('viewHeatmap')}
          aria-label={t('viewHeatmap')}
          onClick={() => pickView('heatmap')}
        >
          <Icon name="heatmap" size={12} />
        </button>
      </div>
      <button className="ov-panel-lnk" onClick={() => setForce(Date.now())} title={t('refresh')}>
        <Icon name="refresh" size={13} />
      </button>
      {hosts[0] && (
        <button className="ov-panel-lnk" onClick={() => navigate({ kind: 'stats', hostId: hosts[0].config.id })}>
          {t('stats')}
        </button>
      )}
    </div>
  );

  const content = (
    <div className="ov-week" ref={ref}>
      {embedded && (
        <div className="ov-week-toolbar">
          <div className="ov-week-top">
            <span className="ov-big">{merged ? fmtTotal(totalVal) : '—'}</span>
            {merged && (
              <div className="ov-week-meta muted small">
                {useCost && merged.totalTokens > 0 && <span>{`${fmtTokens(merged.totalTokens)} tokens`}</span>}
                <span>{t('activeDaysShort', { n: merged.activeDays })}</span>
                {merged.cacheHitRate != null && (
                  <span>{t('cacheHitShort', { v: (merged.cacheHitRate * 100).toFixed(1) })}</span>
                )}
                {todayInRange && <span>{t('today', { v: fmt(todaySum) })}</span>}
              </div>
            )}
          </div>
          {controls}
        </div>
      )}
      {range.preset === 'custom' && customShort && (
        <button
          type="button"
          className="ov-range-chip"
          onClick={(e) => setPickerAnchor(e.currentTarget.getBoundingClientRect())}
        >
          <Icon name="calendar" size={12} />
          <span>{customShort}</span>
        </button>
      )}
      {!merged && !(view === 'heatmap' && (heatSource || heatLoading || heatFailed)) ? (
        <div className="muted small">{loading ? t('loading') : t('noUsage')}</div>
      ) : (
        <>
          {!embedded && (
            <div className="ov-week-top">
              <span className="ov-big">{merged ? fmtTotal(totalVal) : '—'}</span>
              {merged && (
                <div className="ov-week-meta muted small">
                  {useCost && merged.totalTokens > 0 && <span>{`${fmtTokens(merged.totalTokens)} tokens`}</span>}
                  <span>{t('activeDaysShort', { n: merged.activeDays })}</span>
                  {merged.cacheHitRate != null && (
                    <span>{t('cacheHitShort', { v: (merged.cacheHitRate * 100).toFixed(1) })}</span>
                  )}
                  {todayInRange && <span>{t('today', { v: fmt(todaySum) })}</span>}
                </div>
              )}
            </div>
          )}
          {view === 'bars' ? (
            !merged || merged.tools.length === 0 ? (
              <div className="muted small">{loading && !merged ? t('loading') : t('noUsage')}</div>
            ) : chart ? (
              <UsageBarChart buckets={chart.buckets} max={chart.max} tools={merged.tools} metric={metric} compact={!embedded} />
            ) : null
          ) : heatFailed ? (
            <div className="hm-err muted small">
              <span>{tw('heatmapLoadFailed')}</span>
              <button type="button" className="link-btn small" onClick={() => setHeatForce(Date.now())}>
                {tw('retry')}
              </button>
            </div>
          ) : heatLoading && !heatSource ? (
            heatGrid && <UsageHeatmap grid={heatGrid} compact={!embedded} useCost={heatUseCost} />
          ) : heatSource && heatSource.tools.length > 0 && heatGrid ? (
            <UsageHeatmap grid={heatGrid} compact={!embedded} useCost={heatUseCost} />
          ) : (
            <div className="muted small">{t('noUsage')}</div>
          )}
        </>
      )}
      <DateRangePopover
        open={!!pickerAnchor}
        anchor={pickerAnchor}
        from={bounds.from ?? range.from ?? bounds.to}
        to={bounds.to}
        onApply={applyCustom}
        onClose={() => setPickerAnchor(null)}
      />
    </div>
  );

  if (embedded) return content;

  return (
    <section className="ov-panel">
      <div className="ov-panel-h ov-stats-h">
        <span>{t('usageStats')}</span>
        {controls}
      </div>
      {content}
    </section>
  );
}

// ---------- Quota dialog (Proposal D) ----------

export function QuotaDialog({ hosts, onClose }: { hosts: HostEntry[]; onClose: () => void }) {
  useLang();
  const [pick, setPick] = useState(hosts[0]?.config.id ?? '');
  const host = hosts.find((h) => h.config.id === pick) ?? hosts[0];
  const quotas = useHostQuotas(host?.config.id);
  const expand = useQuotaExpandState({
    hostId: host?.config.id,
    tools: quotas.tools,
    byTool: quotas.byTool,
    defaultExpand: 'withQuota',
  });

  useBack(true, onClose);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      // Yield Escape to AccountManagerModal when opened on top of QuotaDialog
      if (e.key === 'Escape' && !e.defaultPrevented && !isAccountManagerOpen()) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const hasTools = quotaToolsFor(host?.status.hello?.tools).length > 0;

  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal ov-quota" onClick={(e) => e.stopPropagation()}>
        <div className="modal-head ov-quota-head">
          <h3>{t('toolQuota')}</h3>
          <div className="ov-quota-acts">
            {quotas.lastUpdatedAt && (
              <span className="qd-upd">{ts('updatedAgo', { v: timeAgo(quotas.lastUpdatedAt) })}</span>
            )}
            {hasTools && quotas.tools.length > 1 && (
              <button type="button" className="btn small" onClick={expand.toggleAll}>
                {expand.allExpanded ? ts('collapseAll') : ts('expandAll')}
              </button>
            )}
            {quotas.hasInactiveHost && (
              <button
                type="button"
                className="btn small"
                disabled={quotas.anyLoading}
                title={ts('probeAll')}
                onClick={() => quotas.refresh(true)}
              >
                {ts('probeAllShort')}
              </button>
            )}
            {hasTools && (
              <button
                type="button"
                className="icon-btn"
                disabled={quotas.allLoading}
                title={ts('refresh')}
                aria-label={ts('refresh')}
                onClick={() => quotas.refresh(false)}
              >
                <Icon name="refresh" size={14} />
              </button>
            )}
            <button type="button" className="icon-btn" onClick={onClose} aria-label={t('close')}>
              <Icon name="x" />
            </button>
          </div>
        </div>
        {hosts.length > 1 && (
          <div className="ov-seg" role="tablist" aria-label={t('quotaHostSelect')}>
            {hosts.map((h) => (
              <button
                key={h.config.id}
                type="button"
                role="tab"
                aria-selected={h.config.id === host?.config.id}
                className={h.config.id === host?.config.id ? 'on' : ''}
                onClick={() => setPick(h.config.id)}
              >
                {h.config.name}
              </button>
            ))}
          </div>
        )}
        <div className="ov-quota-body">
          {host && hasTools ? (
            <QuotaAccordion
              key={host.config.id}
              hostId={host.config.id}
              tools={quotas.tools}
              byTool={quotas.byTool}
              defaultExpand="withQuota"
              expand={expand}
            />
          ) : (
            <div className="ov-quota-empty muted small">{t('noQuotaTools')}</div>
          )}
        </div>
      </div>
    </div>
  );
}
