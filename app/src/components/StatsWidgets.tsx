import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import {
  buildHoverBreakdown,
  buildTopNChartData,
  fmtTokens,
  isValidDay,
  quickCustomRange,
  tokensOf,
  usageToolColor,
  type ChartBucket,
  type HeatmapCell,
  type HeatmapGrid,
  type QuickCustomKind,
} from '../statsCore';
import { parseUsageToolKey, type AcpAgentInfo, type AgentInfo } from '../types';

const t = getT('statsWidgets');
const tap = getT('agentPicker');

const QUICK_KINDS: { id: QuickCustomKind; key: 'quickThisWeek' | 'quickLastWeek' | 'quickThisMonth' | 'quickLastMonth' | 'quickLast90' }[] = [
  { id: 'thisWeek', key: 'quickThisWeek' },
  { id: 'lastWeek', key: 'quickLastWeek' },
  { id: 'thisMonth', key: 'quickThisMonth' },
  { id: 'lastMonth', key: 'quickLastMonth' },
  { id: 'last90', key: 'quickLast90' },
];

export function DateRangePopover({
  open,
  anchor,
  from,
  to,
  onApply,
  onClose,
}: {
  open: boolean;
  anchor: DOMRect | null;
  from: string;
  to: string;
  onApply: (from: string, to: string) => void;
  onClose: () => void;
}) {
  useLang();
  const ref = useRef<HTMLDivElement>(null);
  const [draftFrom, setDraftFrom] = useState(from);
  const [draftTo, setDraftTo] = useState(to);
  const [pos, setPos] = useState({ left: 8, top: 8 });

  useBack(open, onClose);

  useEffect(() => {
    if (!open) return;
    setDraftFrom(from);
    setDraftTo(to);
  }, [open, from, to]);

  useLayoutEffect(() => {
    if (!open || !anchor || !ref.current) return;
    const r = ref.current.getBoundingClientRect();
    const pad = 8;
    const left = Math.max(pad, Math.min(anchor.right - r.width, window.innerWidth - r.width - pad));
    const belowTop = anchor.bottom + 6;
    const aboveTop = anchor.top - r.height - 6;
    const top =
      belowTop + r.height <= window.innerHeight - pad || aboveTop < pad
        ? Math.max(pad, Math.min(belowTop, window.innerHeight - r.height - pad))
        : aboveTop;
    setPos({ left, top });
  }, [open, anchor]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || isImeComposing(e)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      onClose();
    };
    const onResize = () => onClose();
    window.addEventListener('keydown', onKey, true);
    window.addEventListener('resize', onResize);
    return () => {
      window.removeEventListener('keydown', onKey, true);
      window.removeEventListener('resize', onResize);
    };
  }, [open, onClose]);

  if (!open || !anchor) return null;

  const valid = isValidDay(draftFrom) && isValidDay(draftTo);
  const submit = () => {
    if (!valid) return;
    const [f, end] = draftFrom <= draftTo ? [draftFrom, draftTo] : [draftTo, draftFrom];
    onApply(f, end);
    onClose();
  };

  return createPortal(
    <div className="dr-scrim" onMouseDown={onClose}>
      <div
        ref={ref}
        className="dr-pop"
        style={pos}
        role="dialog"
        aria-label={t('dateRangeTitle')}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="dr-title">{t('dateRangeTitle')}</div>
        <div className="dr-quick">
          {QUICK_KINDS.map((q) => (
            <button
              key={q.id}
              type="button"
              className="dr-qbtn"
              onClick={() => {
                const r = quickCustomRange(q.id);
                onApply(r.from, r.to);
                onClose();
              }}
            >
              {t(q.key)}
            </button>
          ))}
        </div>
        <div className="dr-fields">
          <label className="dr-field">
            <span>{t('dateFrom')}</span>
            <input type="date" value={draftFrom} onChange={(e) => setDraftFrom(e.target.value)} />
          </label>
          <label className="dr-field">
            <span>{t('dateTo')}</span>
            <input type="date" value={draftTo} onChange={(e) => setDraftTo(e.target.value)} />
          </label>
        </div>
        <div className="dr-actions">
          <button type="button" className="btn small" onClick={onClose}>
            {t('cancel')}
          </button>
          <button type="button" className="btn small primary" disabled={!valid} onClick={submit}>
            {t('apply')}
          </button>
        </div>
      </div>
    </div>,
    document.body,
  );
}

export function UsageHeatmap({
  grid,
  compact = false,
  useCost = false,
  caption,
  acpAgents,
  agents,
}: {
  grid: HeatmapGrid;
  compact?: boolean;
  useCost?: boolean;
  caption?: string;
  acpAgents?: readonly AcpAgentInfo[];
  agents?: readonly AgentInfo[];
}) {
  const [, lang] = useLang();
  const [active, setActive] = useState<HeatmapCell | null>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const locale = lang === 'en' ? 'en-US' : 'zh-CN';

  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (el && el.scrollWidth > el.clientWidth) {
      el.scrollLeft = el.scrollWidth - el.clientWidth;
    }
  }, [grid.weeks]);

  const fmtCell = (c: HeatmapCell) => {
    if (useCost && c.costUsd > 0 && c.tokens === 0) return `$${c.costUsd.toFixed(2)}`;
    if (c.tokens > 0) return `${fmtTokens(c.tokens)} tokens`;
    if (c.credits > 0) return t('creditsVal', { v: c.credits.toFixed(2) });
    if (c.costUsd > 0) return `$${c.costUsd.toFixed(2)}`;
    return '';
  };

  const cellTitle = (c: HeatmapCell) => {
    if (c.hidden || c.future) return '';
    const v = fmtCell(c);
    return v ? t('heatmapTip', { day: c.day, val: v }) : t('heatmapEmpty', { day: c.day });
  };

  const activeText = (() => {
    if (!active || active.hidden || active.future) return '';
    const v = fmtCell(active);
    if (!v) return t('heatmapEmpty', { day: active.day });
    const toolParts = Object.entries(active.byTool)
      .map(([k, u]) => ({
        label: parseUsageToolKey(k, acpAgents, agents).label,
        tok: tokensOf(u),
        credits: u.credits,
        cost: u.costUsd,
      }))
      .map((x) => ({
        ...x,
        score: x.tok > 0 ? x.tok : x.credits > 0 ? x.credits : x.cost,
        text:
          x.tok > 0
            ? `${x.label} ${fmtTokens(x.tok)}`
            : x.credits > 0
              ? `${x.label} ${t('creditsVal', { v: x.credits.toFixed(1) })}`
              : `${x.label} $${x.cost.toFixed(2)}`,
      }))
      .filter((x) => x.score > 0)
      .sort((a, b) => b.score - a.score)
      .slice(0, 3)
      .map((x) => x.text);
    if (toolParts.length > 1 || (toolParts.length === 1 && !compact)) {
      return t('heatmapTipTools', { day: active.day, val: v, tools: toolParts.join(' · ') });
    }
    return t('heatmapTip', { day: active.day, val: v });
  })();

  // Deduplicate month labels that fall too close together
  const minMonthGap = grid.weeks >= 40 ? 3 : 2;
  const visibleMonths: { col: number; text: string }[] = [];
  for (const m of grid.monthLabels) {
    if (grid.weeks >= 40 && grid.weeks - m.col < 3) continue;
    const label = new Date(Date.UTC(m.year, m.month - 1, 15)).toLocaleDateString(locale, { month: 'short' });
    const last = visibleMonths[visibleMonths.length - 1];
    if (last && m.col - last.col < minMonthGap) {
      // If col 0 is only a short stub of the prior month, let the full month starting shortly after own the label
      if (last.col === 0) visibleMonths[visibleMonths.length - 1] = { col: m.col, text: label };
      continue;
    }
    visibleMonths.push({ col: m.col, text: label });
  }

  const captionText = caption ?? t('heatmapPastYear');

  return (
    <div className={`hm-wrap${compact ? ' is-compact' : ''}`} onMouseLeave={() => setActive(null)}>
      <div className="hm-scroll" ref={scrollRef}>
        <div
          className="hm-inner"
          style={{ minWidth: `${Math.round(grid.weeks * (compact ? 10 : 12.5))}px` }}
        >
          <div className="hm-months" style={{ gridTemplateColumns: `repeat(${grid.weeks}, minmax(0, 1fr))` }}>
            {visibleMonths.map((m) => (
              <span key={`${m.col}-${m.text}`} style={{ gridColumnStart: m.col + 1 }}>
                {m.text}
              </span>
            ))}
          </div>
          <div className="hm-grid" style={{ gridTemplateColumns: `repeat(${grid.weeks}, minmax(0, 1fr))` }}>
            {grid.cells.map((c) => {
              const isHidden = c.hidden || c.future;
              return (
                <span
                  key={c.day}
                  className="hm-cell"
                  data-level={c.future ? 'future' : c.hidden ? 'hidden' : String(c.level)}
                  title={cellTitle(c)}
                  tabIndex={isHidden ? undefined : 0}
                  onMouseEnter={() => !isHidden && setActive(c)}
                  onFocus={() => !isHidden && setActive(c)}
                  onClick={() => !isHidden && setActive((prev) => (prev?.day === c.day ? null : c))}
                />
              );
            })}
          </div>
        </div>
      </div>
      <div className="hm-foot">
        <span className={`hm-readout truncate${activeText ? '' : ' is-caption'}`}>{activeText || captionText}</span>
        <span className="hm-scale" aria-hidden="true">
          <span>{t('heatmapLess')}</span>
          <i className="hm-sw" data-level="0" />
          <i className="hm-sw" data-level="1" />
          <i className="hm-sw" data-level="2" />
          <i className="hm-sw" data-level="3" />
          <i className="hm-sw" data-level="4" />
          <span>{t('heatmapMore')}</span>
        </span>
      </div>
    </div>
  );
}

export function UsageBarChart({
  buckets,
  max,
  tools,
  metric,
  compact = false,
  acpAgents,
  agents,
}: {
  buckets: ChartBucket[];
  max: number;
  tools: string[];
  metric: 'tokens' | 'credits' | 'cost';
  compact?: boolean;
  acpAgents?: readonly AcpAgentInfo[];
  agents?: readonly AgentInfo[];
}) {
  const [, lang] = useLang();
  const [hover, setHover] = useState<string | null>(null);
  const W = compact ? 420 : 640;
  const H = compact ? 100 : 180;
  const count = Math.max(1, buckets.length);
  const bw = W / count;
  const barGap = count > 35 ? 0.1 : 0.16;
  const labelEvery = Math.max(1, Math.ceil(count / (compact ? 5 : 8)));

  const fmt = (v: number) =>
    metric === 'tokens' ? fmtTokens(v) : metric === 'credits' ? t('creditsVal', { v: v.toFixed(2) }) : `$${v.toFixed(2)}`;

  const topData = useMemo(() => buildTopNChartData(buckets, tools, 6), [buckets, tools]);
  const hovered = hover ? buckets.find((b) => b.key === hover) : null;
  const hoverBreakdown = useMemo(
    () => (hovered ? buildHoverBreakdown(hovered, tools, 6) : null),
    [hovered, tools],
  );
  const tailTooltip = useMemo(
    () =>
      topData.tailTools
        .map((tool) => `${parseUsageToolKey(tool, acpAgents, agents).label}: ${fmt(topData.totalsByTool[tool] ?? 0)}`)
        .join('\n'),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [topData.tailTools, topData.totalsByTool, acpAgents, agents, metric, lang],
  );

  return (
    <div>
      <svg viewBox={`0 0 ${W} ${H + 22}`} className="chart" role="img" aria-label={t('dailyUsage')}>
        {[0.25, 0.5, 0.75, 1].map((f) => (
          <line key={f} x1={0} x2={W} y1={H - H * f} y2={H - H * f} className="grid" />
        ))}
        {topData.buckets.map((bk, i) => {
          let y = H;
          const segs = topData.topTools.map((tool) => {
            const v = bk.byTool[tool] ?? 0;
            const h = (v / max) * (H - 6);
            y -= h;
            return v > 0 ? (
              <rect
                key={tool}
                x={i * bw + bw * barGap}
                y={y}
                width={Math.max(bw * (1 - barGap * 2), 1)}
                height={Math.max(h - 1, 0.8)}
                fill={usageToolColor(tool, acpAgents, agents)}
                rx={bw > 8 ? 1.5 : 0.75}
              />
            ) : null;
          });
          let otherRect = null;
          if (bk.otherValue > 0) {
            const h = (bk.otherValue / max) * (H - 6);
            y -= h;
            otherRect = (
              <rect
                key="__other__"
                x={i * bw + bw * barGap}
                y={y}
                width={Math.max(bw * (1 - barGap * 2), 1)}
                height={Math.max(h - 1, 0.8)}
                fill="var(--c-other)"
                rx={bw > 8 ? 1.5 : 0.75}
              />
            );
          }
          const showLabel = i === 0 || i === count - 1 || ((count - 1 - i) % labelEvery === 0 && i > 0);
          return (
            <g key={bk.key} onMouseEnter={() => setHover(bk.key)} onMouseLeave={() => setHover(null)}>
              <rect x={i * bw} y={0} width={bw} height={H} fill="transparent" />
              {segs}
              {otherRect}
              {showLabel && (
                <text
                  x={i === 0 ? 0 : i === count - 1 ? (i + 1) * bw : i * bw + bw / 2}
                  y={H + 15}
                  className="axis"
                  textAnchor={i === 0 ? 'start' : i === count - 1 ? 'end' : 'middle'}
                >
                  {bk.label}
                </text>
              )}
            </g>
          );
        })}
      </svg>
      <div className="chart-foot small">
        {hovered && hoverBreakdown ? (
          <>
            <b>{t('chartHover', { range: hovered.rangeText, total: fmt(hovered.total) })}</b>
            {hoverBreakdown.items.map(({ tool, value }) => (
              <span key={tool} className="legend">
                <i style={{ background: usageToolColor(tool, acpAgents, agents) }} />
                {parseUsageToolKey(tool, acpAgents, agents).label} {fmt(value)}
              </span>
            ))}
            {hoverBreakdown.other && (
              <span
                className="legend chart-legend-other"
                title={hoverBreakdown.other.tools
                  .map(({ tool, value }) => `${parseUsageToolKey(tool, acpAgents, agents).label}: ${fmt(value)}`)
                  .join('\n')}
              >
                <i style={{ background: 'var(--c-other)' }} />
                {tap('otherToolsCount', { count: hoverBreakdown.other.count })} {fmt(hoverBreakdown.other.value)}
              </span>
            )}
          </>
        ) : (
          <>
            {topData.topTools.map((tool) => (
              <span key={tool} className="legend">
                <i style={{ background: usageToolColor(tool, acpAgents, agents) }} />
                {parseUsageToolKey(tool, acpAgents, agents).label}
              </span>
            ))}
            {topData.tailTools.length > 0 && (
              <span className="legend chart-legend-other" title={tailTooltip}>
                <i style={{ background: 'var(--c-other)' }} />
                {tap('otherToolsCount', { count: topData.tailTools.length })}
              </span>
            )}
          </>
        )}
      </div>
    </div>
  );
}
