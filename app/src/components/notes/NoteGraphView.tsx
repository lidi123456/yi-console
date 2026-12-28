// Canvas 2D + Barnes-Hut Relation Graph supporting both Right Dock Local/Vault mode (`variant="dock"`)
// and full-pane Global Graph Virtual Tab (`variant="global"`, `__graph__`) with live Search Pro query filter,
// persistent custom color groups (`notes.graph.{getPrefs,savePrefs}`), 4 physics sliders, 4 node-type toggles,
// directional arrows, and chronological Timelapse growth playback.

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { mapHost } from '../../bots';
import { getT, useLang } from '../../i18n';
import {
  notesCall,
  type GraphColorGroup,
  type GraphNode,
  type GraphPrefs,
  type VaultGraph,
} from '../../notes';
import { navigate, useStore } from '../../store';
import { useTheme } from '../../theme';
import { Icon } from '../Icon';
import { makePdfTabPath } from './noteWorkspace';
import {
  DEFAULT_GRAPH_PHYSICS,
  GraphCanvasRenderer,
  type GraphPhysicsConfig,
} from './graph/GraphCanvasRenderer';

const t = getT('notes');

const COLOR_SWATCHES = ['#3b82f6', '#10b981', '#f59e0b', '#ef4444', '#8b5cf6', '#ec4899', '#06b6d4', '#84cc16'] as const;

const clampFinite = (val: unknown, fallback: number, min: number, max: number) =>
  typeof val === 'number' && Number.isFinite(val) ? Math.max(min, Math.min(max, val)) : fallback;

function normalizeColorGroups(raw: unknown): GraphColorGroup[] {
  if (!Array.isArray(raw)) return [];
  const seen = new Set<string>();
  const out: GraphColorGroup[] = [];
  raw.forEach((item, idx) => {
    if (!item || typeof item !== 'object') return;
    const rec = item as Record<string, unknown>;
    let id = typeof rec.id === 'string' && rec.id.trim() ? rec.id.trim() : `cg-init-${idx}`;
    while (seen.has(id)) id = `${id}-${idx}`;
    seen.add(id);
    const query = typeof rec.query === 'string' ? rec.query : '';
    const rawColor = typeof rec.color === 'string' ? rec.color.trim() : '';
    const color = /^#[0-9a-fA-F]{6}$/.test(rawColor)
      ? rawColor
      : COLOR_SWATCHES[out.length % COLOR_SWATCHES.length];
    out.push({ id, query, color });
  });
  return out;
}

export interface NoteGraphViewProps {
  vaultId: string;
  focusPath: string | null;
  src: string;
  version: number;
  variant?: 'dock' | 'global';
  onOpenNote: (path: string, opts?: { newTab?: boolean }) => void;
  onOpenWikilink?: (target: string, opts?: { newTab?: boolean }) => void;
  onOpenGlobalGraph?: () => void;
}

export function NoteGraphView({
  vaultId,
  focusPath,
  src,
  version,
  variant = 'dock',
  onOpenNote,
  onOpenWikilink,
  onOpenGlobalGraph,
}: NoteGraphViewProps) {
  useLang();
  const [, appDark] = useTheme();
  const hosts = useStore((s) => s.hosts);
  const isGlobal = variant === 'global';

  // Dock-mode local graph controls
  const [scope, setScope] = useState<'local' | 'vault'>(isGlobal ? 'vault' : 'local');
  const [depth, setDepth] = useState<1 | 2 | 3>(1);
  const [direction, setDirection] = useState<'both' | 'in' | 'out'>('both');

  // Global-mode filters, color groups, physics & timelapse
  const [controlsOpen, setControlsOpen] = useState(() =>
    typeof window !== 'undefined' ? window.innerWidth > 760 : true,
  );
  const [filterQuery, setFilterQuery] = useState('');
  const [debouncedQuery, setDebouncedQuery] = useState('');
  const [includeOrphans, setIncludeOrphans] = useState(true);
  const [includeUnresolved, setIncludeUnresolved] = useState(false);
  const [includeAttachments, setIncludeAttachments] = useState(false);
  const [includeSessions, setIncludeSessions] = useState(false);
  const [physics, setPhysics] = useState<GraphPhysicsConfig>({ ...DEFAULT_GRAPH_PHYSICS });
  const [colorGroups, setColorGroups] = useState<GraphColorGroup[]>([]);
  const [prefsLoadedVault, setPrefsLoadedVault] = useState<string | null>(null);

  // Timelapse state
  const [timelapseActive, setTimelapseActive] = useState(false);
  const [timelapsePlaying, setTimelapsePlaying] = useState(false);
  const [timelapsePct, setTimelapsePct] = useState(100);

  // Loaded graph & runtime stats
  const [graph, setGraph] = useState<VaultGraph>({ nodes: [], edges: [] });
  const [loading, setLoading] = useState(false);
  const [hoveredNode, setHoveredNode] = useState<GraphNode | null>(null);
  const [stats, setStats] = useState({ visibleNodes: 0, visibleEdges: 0 });

  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const rendererRef = useRef<GraphCanvasRenderer | null>(null);
  const graphReqSeqRef = useRef(0);
  const savePrefsTimerRef = useRef<number | null>(null);
  const prefsDirtyRef = useRef(false);
  const pendingSaveRef = useRef<{ vaultId: string; src: string; prefs: GraphPrefs } | null>(null);
  const lastFitSigRef = useRef('');

  const callbacksRef = useRef({ src, hosts, onOpenNote, onOpenWikilink });
  callbacksRef.current = { src, hosts, onOpenNote, onOpenWikilink };

  const flushPendingPrefs = useCallback(() => {
    if (savePrefsTimerRef.current !== null) {
      window.clearTimeout(savePrefsTimerRef.current);
      savePrefsTimerRef.current = null;
    }
    const pending = pendingSaveRef.current;
    if (!pending) return;
    pendingSaveRef.current = null;
    void notesCall('notes.graph.savePrefs', { vaultId: pending.vaultId, prefs: pending.prefs }, pending.src).catch(
      () => {},
    );
  }, []);

  // Debounce search filter query in Global Graph
  useEffect(() => {
    const timer = window.setTimeout(() => setDebouncedQuery(filterQuery.trim()), 180);
    return () => window.clearTimeout(timer);
  }, [filterQuery]);

  // Load persisted per-vault graph preferences (`colorGroups`, physics, toggles);
  // never mark loaded on error so stale/default state can never overwrite another vault's saved prefs.
  useEffect(() => {
    if (!isGlobal) return;
    flushPendingPrefs();
    prefsDirtyRef.current = false;
    setPrefsLoadedVault(null);
    let alive = true;
    const key = `${src}::${vaultId}`;
    void notesCall<{ prefs?: GraphPrefs }>('notes.graph.getPrefs', { vaultId }, src)
      .then((res) => {
        if (!alive) return;
        const p = res?.prefs ?? {};
        setColorGroups(normalizeColorGroups(p.colorGroups));
        setPhysics({
          centerForce: clampFinite(p.centerForce, DEFAULT_GRAPH_PHYSICS.centerForce, 0.05, 1),
          repelForce: clampFinite(p.repelForce, DEFAULT_GRAPH_PHYSICS.repelForce, 60, 1000),
          linkForce: clampFinite(p.linkForce, DEFAULT_GRAPH_PHYSICS.linkForce, 0.05, 1),
          linkDistance: clampFinite(p.linkDistance, DEFAULT_GRAPH_PHYSICS.linkDistance, 24, 200),
          showArrows: typeof p.showArrows === 'boolean' ? p.showArrows : DEFAULT_GRAPH_PHYSICS.showArrows,
        });
        setIncludeOrphans(typeof p.includeOrphans === 'boolean' ? p.includeOrphans : true);
        setIncludeUnresolved(Boolean(p.includeUnresolved));
        setIncludeAttachments(Boolean(p.includeAttachments));
        setIncludeSessions(Boolean(p.includeSessions));
        setPrefsLoadedVault(key);
      })
      .catch(() => {
        // Keep prefsLoadedVault null on load failure so auto-save stays disabled until a clean load succeeds
      });
    return () => {
      alive = false;
      flushPendingPrefs();
    };
  }, [isGlobal, vaultId, src, flushPendingPrefs]);

  // Persist user-edited graph preferences with 350ms debounce (flushed automatically on unmount / vault switch)
  const scheduleSavePrefs = useCallback(
    (next: GraphPrefs) => {
      if (!isGlobal) return;
      pendingSaveRef.current = { vaultId, src, prefs: next };
      if (savePrefsTimerRef.current !== null) window.clearTimeout(savePrefsTimerRef.current);
      savePrefsTimerRef.current = window.setTimeout(() => {
        flushPendingPrefs();
      }, 350);
    },
    [isGlobal, vaultId, src, flushPendingPrefs],
  );

  useEffect(
    () => () => {
      flushPendingPrefs();
    },
    [flushPendingPrefs],
  );

  useEffect(() => {
    if (!isGlobal || !prefsDirtyRef.current || prefsLoadedVault !== `${src}::${vaultId}`) return;
    scheduleSavePrefs({
      colorGroups,
      ...physics,
      includeOrphans,
      includeUnresolved,
      includeAttachments,
      includeSessions,
    });
  }, [
    isGlobal,
    prefsLoadedVault,
    src,
    vaultId,
    colorGroups,
    physics,
    includeOrphans,
    includeUnresolved,
    includeAttachments,
    includeSessions,
    scheduleSavePrefs,
  ]);

  // Fetch compact graph payload from backend (`compact: true` -> `edgePairs: [srcIdx, dstIdx][]`)
  useEffect(() => {
    let alive = true;
    const reqSeq = ++graphReqSeqRef.current;
    setLoading(true);
    const effectiveScope = isGlobal ? 'vault' : scope;
    const args: Record<string, unknown> = {
      vaultId,
      compact: true,
      limit: isGlobal ? 5000 : 160,
    };
    if (effectiveScope === 'local' && focusPath) {
      args.path = focusPath;
      args.depth = depth;
      args.direction = direction;
    } else if (isGlobal) {
      if (debouncedQuery) args.query = debouncedQuery;
      args.includeOrphans = includeOrphans;
      args.includeUnresolved = includeUnresolved;
      args.includeAttachments = includeAttachments;
      args.includeSessions = includeSessions;
    }

    void notesCall<VaultGraph>('notes.graph', args, src)
      .then((res) => {
        if (!alive || reqSeq !== graphReqSeqRef.current) return;
        setGraph(res ?? { nodes: [], edges: [], edgePairs: [] });
      })
      .catch(() => {
        if (alive && reqSeq === graphReqSeqRef.current) setGraph({ nodes: [], edges: [], edgePairs: [] });
      })
      .finally(() => {
        if (alive && reqSeq === graphReqSeqRef.current) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [
    isGlobal,
    vaultId,
    focusPath,
    src,
    scope,
    depth,
    direction,
    debouncedQuery,
    includeOrphans,
    includeUnresolved,
    includeAttachments,
    includeSessions,
    version,
  ]);

  // Compute chronological time span for Timelapse playback
  const timeBounds = useMemo(() => {
    let min = Infinity;
    let max = -Infinity;
    for (const nd of graph.nodes) {
      const ts = nd.createdAt ?? 0;
      if (ts > 0) {
        if (ts < min) min = ts;
        if (ts > max) max = ts;
      }
    }
    if (!Number.isFinite(min) || min >= max) return null;
    return { min, max };
  }, [graph.nodes]);

  const timelapseTs = useMemo(() => {
    if (!timelapseActive || !timeBounds) return null;
    return Math.round(timeBounds.min + ((timeBounds.max - timeBounds.min) * timelapsePct) / 100);
  }, [timelapseActive, timeBounds, timelapsePct]);

  // Timelapse animation timer
  useEffect(() => {
    if (!timelapsePlaying || !timelapseActive || !timeBounds) return;
    const id = window.setInterval(() => {
      setTimelapsePct((cur) => {
        if (cur >= 100) {
          setTimelapsePlaying(false);
          return 100;
        }
        return Math.min(100, cur + 1.5);
      });
    }, 60);
    return () => window.clearInterval(id);
  }, [timelapsePlaying, timelapseActive, timeBounds]);

  // Mount & manage the Canvas 2D Barnes-Hut renderer
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const renderer = new GraphCanvasRenderer(canvas, {
      onSelectNode: (node, opts) => {
        const kind = node.kind ?? 'note';
        if (kind === 'note') {
          callbacksRef.current.onOpenNote(node.path, { newTab: opts.newTab });
        } else if (kind === 'attachment' && /\.pdf$/i.test(node.path)) {
          callbacksRef.current.onOpenNote(makePdfTabPath(node.path), { newTab: true });
        } else if (kind === 'unresolved') {
          callbacksRef.current.onOpenWikilink?.(node.title, { newTab: opts.newTab });
        } else if (kind === 'session') {
          const parts = node.path.split(':');
          const rawHostId = node.folder || parts[1] || '';
          const prefix = `session:${rawHostId}:`;
          const sessionId = node.path.startsWith(prefix) ? node.path.slice(prefix.length) : parts.slice(2).join(':');
          if (rawHostId && sessionId) {
            const curSrc = callbacksRef.current.src;
            const knownHosts = callbacksRef.current.hosts;
            const localHostId = curSrc
              ? mapHost(curSrc, rawHostId, (id) => knownHosts.some((h) => h.config.id === id))
              : rawHostId;
            if (localHostId) {
              navigate({ kind: 'session', hostId: localHostId, sessionId });
            }
          }
        }
      },
      onHoverChange: (nd) => setHoveredNode(nd),
      onStatsChange: (s) => setStats(s),
    });
    rendererRef.current = renderer;
    renderer.setDark(appDark);
    renderer.setPhysics(physics, false);
    renderer.setColorGroups(colorGroups);
    return () => {
      renderer.destroy();
      rendererRef.current = null;
    };
    // Renderer instance lives for component lifetime; dynamic updates flow through effects below
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    rendererRef.current?.setDark(appDark);
  }, [appDark]);

  const fitSig = `${src}\0${vaultId}\0${isGlobal ? 'global' : scope}\0${focusPath ?? ''}\0${depth}\0${direction}\0${debouncedQuery}\0${includeOrphans ? 1 : 0}${includeUnresolved ? 1 : 0}${includeAttachments ? 1 : 0}${includeSessions ? 1 : 0}`;
  useEffect(() => {
    const shouldFit = lastFitSigRef.current !== fitSig;
    lastFitSigRef.current = fitSig;
    rendererRef.current?.setGraph(graph, shouldFit);
  }, [graph, fitSig]);

  useEffect(() => {
    rendererRef.current?.setPhysics(physics, true);
  }, [physics]);

  useEffect(() => {
    rendererRef.current?.setColorGroups(colorGroups);
  }, [colorGroups]);

  useEffect(() => {
    rendererRef.current?.setVisibleUntilMs(timelapseTs);
  }, [timelapseTs]);

  const edgeCount = graph.edgePairs?.length ?? graph.edges.length;
  const isEmpty = graph.nodes.length === 0 && !loading;

  const cycleDepth = () => setDepth((d) => (d === 1 ? 2 : d === 2 ? 3 : 1));
  const cycleDirection = () => setDirection((d) => (d === 'both' ? 'out' : d === 'out' ? 'in' : 'both'));
  const dirLabel =
    direction === 'out' ? t('graphDirOut') : direction === 'in' ? t('graphDirIn') : t('graphDirBoth');

  const addColorGroup = () => {
    prefsDirtyRef.current = true;
    const color = COLOR_SWATCHES[colorGroups.length % COLOR_SWATCHES.length];
    setColorGroups((cur) => [...cur, { id: `cg-${Date.now()}-${cur.length}`, query: 'tag:#', color }]);
  };

  const formattedTimelapseDate = timelapseTs ? new Date(timelapseTs).toISOString().slice(0, 10) : '';

  return (
    <div className={`ng-wrap${isGlobal ? ' is-global' : ''}`}>
      {!isGlobal && (
        <div className="ng-bar">
          <div className="ng-seg">
            <button
              type="button"
              className={`ng-seg-btn ${scope === 'local' ? 'active' : ''}`}
              onClick={() => setScope('local')}
            >
              {t('graphLocal')}
            </button>
            <button
              type="button"
              className={`ng-seg-btn ${scope === 'vault' ? 'active' : ''}`}
              onClick={() => setScope('vault')}
            >
              {t('graphVault')}
            </button>
          </div>
          {scope === 'local' && (
            <>
              <button type="button" className="ng-pill-btn" onClick={cycleDepth}>
                {t('graphDepth', { n: depth })}
              </button>
              <button
                type="button"
                className="ng-pill-btn"
                title={t('graphDirection')}
                onClick={cycleDirection}
              >
                {dirLabel}
              </button>
            </>
          )}
          <button
            type="button"
            className="icon-btn ng-reset-btn"
            title={t('graphReset')}
            aria-label={t('graphReset')}
            onClick={() => rendererRef.current?.fitToView()}
          >
            <Icon name="refresh" size={12} />
          </button>
          {onOpenGlobalGraph && (
            <button
              type="button"
              className="icon-btn ng-reset-btn"
              title={t('graphOpenGlobal')}
              aria-label={t('graphOpenGlobal')}
              onClick={onOpenGlobalGraph}
            >
              <Icon name="external" size={12} />
            </button>
          )}
        </div>
      )}

      <div className="ng-stage">
        <canvas ref={canvasRef} className="ng-canvas" />

        {isEmpty && (
          <div className="ng-empty ng-empty-overlay">
            <Icon name="graph" size={24} />
            <p>{t('graphEmpty')}</p>
          </div>
        )}

        {/* Hover node badge */}
        {hoveredNode && (
          <div className="ng-hover-pill">
            <span className="truncate">{hoveredNode.title}</span>
            {hoveredNode.folder && <span className="ng-hover-folder truncate">{hoveredNode.folder}</span>}
          </div>
        )}

        {/* Global Graph floating controls & HUD */}
        {isGlobal && (
          <>
            <div className="ng-hud-bl">
              <span className="ng-stat-pill">
                {t('graphStats', {
                  nodes: timelapseActive ? stats.visibleNodes : graph.nodes.length,
                  edges: timelapseActive ? stats.visibleEdges : edgeCount,
                })}
              </span>
              {graph.truncated && <span className="ng-stat-pill is-warn">{t('graphTruncated')}</span>}
              <div className="ng-zoom-btns">
                <button
                  type="button"
                  className="icon-btn"
                  title={t('graphZoomIn')}
                  aria-label={t('graphZoomIn')}
                  onClick={() => rendererRef.current?.zoomBy(1.25)}
                >
                  <Icon name="plus" size={12} />
                </button>
                <button
                  type="button"
                  className="icon-btn"
                  title={t('graphZoomOut')}
                  aria-label={t('graphZoomOut')}
                  onClick={() => rendererRef.current?.zoomBy(0.8)}
                >
                  <Icon name="minus" size={12} />
                </button>
                <button
                  type="button"
                  className="icon-btn"
                  title={t('graphReset')}
                  aria-label={t('graphReset')}
                  onClick={() => rendererRef.current?.fitToView()}
                >
                  <Icon name="locate" size={12} />
                </button>
              </div>
            </div>

            <div className={`ng-ctrl-wrap${controlsOpen ? ' open' : ''}`}>
              <button
                type="button"
                className="ng-ctrl-toggle"
                title={t('graphControls')}
                aria-expanded={controlsOpen}
                onClick={() => setControlsOpen((v) => !v)}
              >
                <Icon name="settings" size={13} />
                <span>{t('graphControls')}</span>
              </button>

              {controlsOpen && (
                <div className="ng-ctrl-panel">
                  <section className="ng-ctrl-sec">
                    <div className="ng-ctrl-hd">{t('graphFilterSection')}</div>
                    <div className="ng-ctrl-search">
                      <Icon name="search" size={12} />
                      <input
                        value={filterQuery}
                        placeholder={t('graphFilterPlaceholder')}
                        onChange={(e) => setFilterQuery(e.target.value)}
                      />
                      {filterQuery && (
                        <button
                          type="button"
                          className="icon-btn xs"
                          aria-label={t('close')}
                          onClick={() => setFilterQuery('')}
                        >
                          <Icon name="x" size={10} />
                        </button>
                      )}
                    </div>
                    <label className="ng-toggle-row">
                      <span>{t('graphShowOrphans')}</span>
                      <input
                        type="checkbox"
                        checked={includeOrphans}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setIncludeOrphans(e.target.checked);
                        }}
                      />
                    </label>
                    <label className="ng-toggle-row">
                      <span>{t('graphShowUnresolved')}</span>
                      <input
                        type="checkbox"
                        checked={includeUnresolved}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setIncludeUnresolved(e.target.checked);
                        }}
                      />
                    </label>
                    <label className="ng-toggle-row">
                      <span>{t('graphShowAttachments')}</span>
                      <input
                        type="checkbox"
                        checked={includeAttachments}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setIncludeAttachments(e.target.checked);
                        }}
                      />
                    </label>
                    <label className="ng-toggle-row">
                      <span>{t('graphShowSessions')}</span>
                      <input
                        type="checkbox"
                        checked={includeSessions}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setIncludeSessions(e.target.checked);
                        }}
                      />
                    </label>
                    <label className="ng-toggle-row">
                      <span>{t('graphShowArrows')}</span>
                      <input
                        type="checkbox"
                        checked={physics.showArrows}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setPhysics((p) => ({ ...p, showArrows: e.target.checked }));
                        }}
                      />
                    </label>
                  </section>

                  <section className="ng-ctrl-sec">
                    <div className="ng-ctrl-hd-row">
                      <span className="ng-ctrl-hd">{t('graphGroupsSection')}</span>
                      <button type="button" className="btn ghost xs" onClick={addColorGroup}>
                        <Icon name="plus" size={10} /> {t('graphAddGroup')}
                      </button>
                    </div>
                    {colorGroups.length === 0 ? (
                      <p className="ng-ctrl-hint">{t('graphGroupsEmpty')}</p>
                    ) : (
                      <div className="ng-groups-list">
                        {colorGroups.map((g) => (
                          <div key={g.id} className="ng-group-row">
                            <input
                              type="color"
                              className="ng-color-pick"
                              value={g.color}
                              aria-label={t('graphGroupColor')}
                              onChange={(e) => {
                                prefsDirtyRef.current = true;
                                setColorGroups((cur) =>
                                  cur.map((x) => (x.id === g.id ? { ...x, color: e.target.value } : x)),
                                );
                              }}
                            />
                            <input
                              className="ng-group-input mono"
                              value={g.query}
                              placeholder={t('graphGroupPlaceholder')}
                              onChange={(e) => {
                                prefsDirtyRef.current = true;
                                setColorGroups((cur) =>
                                  cur.map((x) => (x.id === g.id ? { ...x, query: e.target.value } : x)),
                                );
                              }}
                            />
                            <button
                              type="button"
                              className="icon-btn xs"
                              aria-label={t('deleteBlock')}
                              onClick={() => {
                                prefsDirtyRef.current = true;
                                setColorGroups((cur) => cur.filter((x) => x.id !== g.id));
                              }}
                            >
                              <Icon name="x" size={10} />
                            </button>
                          </div>
                        ))}
                      </div>
                    )}
                  </section>

                  <section className="ng-ctrl-sec">
                    <div className="ng-ctrl-hd">{t('graphForcesSection')}</div>
                    <label className="ng-slider-row">
                      <span>{t('graphForceCenter')}</span>
                      <input
                        type="range"
                        min={0.05}
                        max={1}
                        step={0.05}
                        value={physics.centerForce}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setPhysics((p) => ({ ...p, centerForce: Number(e.target.value) }));
                        }}
                      />
                    </label>
                    <label className="ng-slider-row">
                      <span>{t('graphForceRepel')}</span>
                      <input
                        type="range"
                        min={60}
                        max={1000}
                        step={20}
                        value={physics.repelForce}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setPhysics((p) => ({ ...p, repelForce: Number(e.target.value) }));
                        }}
                      />
                    </label>
                    <label className="ng-slider-row">
                      <span>{t('graphForceLink')}</span>
                      <input
                        type="range"
                        min={0.05}
                        max={1}
                        step={0.05}
                        value={physics.linkForce}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setPhysics((p) => ({ ...p, linkForce: Number(e.target.value) }));
                        }}
                      />
                    </label>
                    <label className="ng-slider-row">
                      <span>{t('graphForceDistance')}</span>
                      <input
                        type="range"
                        min={24}
                        max={200}
                        step={4}
                        value={physics.linkDistance}
                        onChange={(e) => {
                          prefsDirtyRef.current = true;
                          setPhysics((p) => ({ ...p, linkDistance: Number(e.target.value) }));
                        }}
                      />
                    </label>
                  </section>

                  {timeBounds && (
                    <section className="ng-ctrl-sec">
                      <div className="ng-ctrl-hd-row">
                        <span className="ng-ctrl-hd">{t('graphTimelapse')}</span>
                        <button
                          type="button"
                          className={`btn ghost xs${timelapseActive ? ' active' : ''}`}
                          onClick={() => {
                            if (!timelapseActive) {
                              setTimelapseActive(true);
                              setTimelapsePct(5);
                              setTimelapsePlaying(true);
                            } else if (timelapsePlaying) {
                              setTimelapsePlaying(false);
                            } else {
                              if (timelapsePct >= 100) setTimelapsePct(5);
                              setTimelapsePlaying(true);
                            }
                          }}
                        >
                          <Icon name={timelapsePlaying ? 'pause' : 'play'} size={10} />
                          <span>{timelapsePlaying ? t('graphTimelapsePause') : t('graphTimelapsePlay')}</span>
                        </button>
                      </div>
                      {timelapseActive && (
                        <div className="ng-tl-bar">
                          <input
                            type="range"
                            min={0}
                            max={100}
                            step={0.5}
                            value={timelapsePct}
                            onChange={(e) => {
                              setTimelapsePlaying(false);
                              setTimelapsePct(Number(e.target.value));
                            }}
                          />
                          <div className="ng-tl-meta">
                            <span className="mono">{formattedTimelapseDate}</span>
                            <button
                              type="button"
                              className="btn ghost xs"
                              onClick={() => {
                                setTimelapsePlaying(false);
                                setTimelapseActive(false);
                                setTimelapsePct(100);
                              }}
                            >
                              {t('graphTimelapseReset')}
                            </button>
                          </div>
                        </div>
                      )}
                    </section>
                  )}
                </div>
              )}
            </div>
          </>
        )}
      </div>
    </div>
  );
}
