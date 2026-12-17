// Interactive SVG force-directed Local & Vault Relation Graph for Yi Console Notes.
// Zero third-party graph dependencies and 100% CSP-safe; supports wheel zoom, drag pan,
// node dragging, hover neighbor highlighting, Local (1/2-hop) vs Vault toggle, and click-to-open.

import { useEffect, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../../i18n';
import { wheelZoomMultiplier } from '../../wheelZoom';
import { notesCall, type GraphNode, type VaultGraph } from '../../notes';
import { Icon } from '../Icon';

const t = getT('notes');

export interface NoteGraphViewProps {
  vaultId: string;
  focusPath: string | null;
  src: string;
  version: number;
  onOpenNote: (path: string, opts?: { newTab?: boolean }) => void;
}

interface SimNode extends GraphNode {
  x: number;
  y: number;
  vx: number;
  vy: number;
}

const VIEW_W = 320;
const VIEW_H = 340;

function layoutGraph(graph: VaultGraph): SimNode[] {
  const n = graph.nodes.length;
  if (n === 0) return [];
  const cx = VIEW_W / 2;
  const cy = VIEW_H / 2;
  const radius = Math.min(VIEW_W, VIEW_H) * 0.34;

  const nodes: SimNode[] = graph.nodes.map((g, i) => {
    if (g.isFocus) {
      return { ...g, x: cx, y: cy, vx: 0, vy: 0 };
    }
    const angle = (2 * Math.PI * i) / Math.max(1, n) - Math.PI / 2;
    const r = radius * (0.72 + ((i * 37) % 10) * 0.04);
    return {
      ...g,
      x: cx + Math.cos(angle) * r,
      y: cy + Math.sin(angle) * r,
      vx: 0,
      vy: 0,
    };
  });

  if (n <= 1) return nodes;

  const idxByPath = new Map<string, number>();
  nodes.forEach((nd, i) => idxByPath.set(nd.path, i));
  const edgePairs: Array<[number, number]> = [];
  for (const e of graph.edges) {
    const a = idxByPath.get(e.source);
    const b = idxByPath.get(e.target);
    if (a !== undefined && b !== undefined && a !== b) {
      edgePairs.push([a, b]);
    }
  }

  const idealLen = n <= 8 ? 116 : n <= 24 ? 86 : 58;
  const repulsion = n <= 12 ? 6800 : 3200;
  const iterations = Math.min(100, Math.max(48, 120 - n));

  for (let step = 0; step < iterations; step++) {
    const decay = 1 - step / (iterations + 10);
    // Pairwise repulsion
    for (let i = 0; i < n; i++) {
      for (let j = i + 1; j < n; j++) {
        const dx = nodes[i].x - nodes[j].x;
        const dy = nodes[i].y - nodes[j].y;
        const dist2 = dx * dx + dy * dy + 24;
        const dist = Math.sqrt(dist2);
        const f = (repulsion / dist2) * decay;
        const fx = (dx / dist) * f;
        const fy = (dy / dist) * f;
        nodes[i].vx += fx;
        nodes[i].vy += fy;
        nodes[j].vx -= fx;
        nodes[j].vy -= fy;
      }
    }
    // Spring attraction along edges
    for (const [a, b] of edgePairs) {
      const dx = nodes[b].x - nodes[a].x;
      const dy = nodes[b].y - nodes[a].y;
      const dist = Math.sqrt(dx * dx + dy * dy) || 1;
      const delta = dist - idealLen;
      const k = 0.048 * decay;
      const fx = (dx / dist) * delta * k;
      const fy = (dy / dist) * delta * k;
      nodes[a].vx += fx;
      nodes[a].vy += fy;
      nodes[b].vx -= fx;
      nodes[b].vy -= fy;
    }
    // Gentle center gravity + damping
    for (let i = 0; i < n; i++) {
      const nd = nodes[i];
      if (nd.isFocus) {
        nd.x = cx;
        nd.y = cy;
        nd.vx = 0;
        nd.vy = 0;
        continue;
      }
      nd.vx += (cx - nd.x) * 0.014 * decay;
      nd.vy += (cy - nd.y) * 0.014 * decay;
      nd.vx *= 0.72;
      nd.vy *= 0.72;
      nd.x = Math.max(24, Math.min(VIEW_W - 24, nd.x + Math.max(-14, Math.min(14, nd.vx))));
      nd.y = Math.max(24, Math.min(VIEW_H - 24, nd.y + Math.max(-14, Math.min(14, nd.vy))));
    }
  }
  return nodes;
}

export function NoteGraphView({ vaultId, focusPath, src, version, onOpenNote }: NoteGraphViewProps) {
  useLang();
  const [scope, setScope] = useState<'local' | 'vault'>('local');
  const [depth, setDepth] = useState<1 | 2>(1);
  const [graph, setGraph] = useState<VaultGraph>({ nodes: [], edges: [] });
  const [loading, setLoading] = useState(false);
  const [hoveredPath, setHoveredPath] = useState<string | null>(null);
  const [viewBox, setViewBox] = useState({ x: 0, y: 0, zoom: 1 });
  const [nodeOverrides, setNodeOverrides] = useState<Record<string, { x: number; y: number }>>({});

  const svgRef = useRef<SVGSVGElement | null>(null);
  const suppressClickRef = useRef(false);
  const dragRef = useRef<
    | { kind: 'pan'; startX: number; startY: number; origX: number; origY: number }
    | { kind: 'node'; path: string; startX: number; startY: number; origX: number; origY: number; moved: boolean }
    | null
  >(null);

  useEffect(() => {
    let alive = true;
    setLoading(true);
    const args: Record<string, unknown> = { vaultId, depth };
    if (scope === 'local' && focusPath) args.path = focusPath;
    void notesCall<VaultGraph>('notes.graph', args, src)
      .then((res) => {
        if (!alive) return;
        setGraph(res ?? { nodes: [], edges: [] });
        setNodeOverrides({});
      })
      .catch(() => {
        if (alive) setGraph({ nodes: [], edges: [] });
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [vaultId, focusPath, src, scope, depth, version]);

  const baseNodes = useMemo(() => layoutGraph(graph), [graph]);
  const nodes = useMemo(
    () =>
      baseNodes.map((nd) => {
        const ov = nodeOverrides[nd.path];
        return ov ? { ...nd, x: ov.x, y: ov.y } : nd;
      }),
    [baseNodes, nodeOverrides],
  );
  const nodeMap = useMemo(() => {
    const m = new Map<string, SimNode>();
    for (const n of nodes) m.set(n.path, n);
    return m;
  }, [nodes]);

  const connectedSet = useMemo(() => {
    if (!hoveredPath) return null;
    const s = new Set<string>([hoveredPath]);
    for (const e of graph.edges) {
      if (e.source === hoveredPath) s.add(e.target);
      else if (e.target === hoveredPath) s.add(e.source);
    }
    return s;
  }, [hoveredPath, graph.edges]);

  const resetView = () => {
    setViewBox({ x: 0, y: 0, zoom: 1 });
    setNodeOverrides({});
  };

  const toGraphDelta = (dxPx: number, dyPx: number) => {
    const rect = svgRef.current?.getBoundingClientRect();
    if (!rect || rect.width === 0 || rect.height === 0) return { dx: dxPx, dy: dyPx };
    const vw = VIEW_W / viewBox.zoom;
    const vh = VIEW_H / viewBox.zoom;
    return { dx: (dxPx / rect.width) * vw, dy: (dyPx / rect.height) * vh };
  };

  const handlePointerMove = (e: React.PointerEvent<SVGSVGElement>) => {
    const d = dragRef.current;
    if (!d) return;
    const { dx, dy } = toGraphDelta(e.clientX - d.startX, e.clientY - d.startY);
    if (d.kind === 'pan') {
      setViewBox((cur) => ({ ...cur, x: d.origX - dx, y: d.origY - dy }));
    } else {
      if (Math.abs(e.clientX - d.startX) > 3 || Math.abs(e.clientY - d.startY) > 3) {
        d.moved = true;
      }
      setNodeOverrides((cur) => ({ ...cur, [d.path]: { x: d.origX + dx, y: d.origY + dy } }));
    }
  };

  const handlePointerUp = () => {
    if (dragRef.current?.kind === 'node' && dragRef.current.moved) {
      suppressClickRef.current = true;
      // Clear on the next macrotask so a drag ending outside the node never poisons a later legitimate click
      window.setTimeout(() => {
        suppressClickRef.current = false;
      }, 0);
    }
    dragRef.current = null;
  };

  const vbW = VIEW_W / viewBox.zoom;
  const vbH = VIEW_H / viewBox.zoom;
  const vbX = viewBox.x + (VIEW_W - vbW) / 2;
  const vbY = viewBox.y + (VIEW_H - vbH) / 2;

  useEffect(() => {
    const el = svgRef.current;
    if (!el) return;
    const onNativeWheel = (e: WheelEvent) => {
      e.preventDefault();
      const factor = wheelZoomMultiplier(e);
      setViewBox((cur) => ({ ...cur, zoom: Math.max(0.5, Math.min(2.8, cur.zoom * factor)) }));
    };
    el.addEventListener('wheel', onNativeWheel, { passive: false });
    return () => el.removeEventListener('wheel', onNativeWheel);
  }, [nodes.length, graph.edges.length, loading]);

  return (
    <div className="ng-wrap">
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
          <button
            type="button"
            className="ng-pill-btn"
            onClick={() => setDepth((d) => (d === 1 ? 2 : 1))}
          >
            {t('graphDepth', { n: depth })}
          </button>
        )}
        <button
          type="button"
          className="icon-btn ng-reset-btn"
          title={t('graphReset')}
          aria-label={t('graphReset')}
          onClick={resetView}
        >
          <Icon name="refresh" size={12} />
        </button>
      </div>

      {nodes.length <= 1 && graph.edges.length === 0 && !loading ? (
        <div className="ng-empty">
          <Icon name="graph" size={24} />
          <p>{t('graphEmpty')}</p>
        </div>
      ) : (
        <div className="ng-stage">
          <svg
            ref={svgRef}
            className="ng-svg"
            viewBox={`${vbX} ${vbY} ${vbW} ${vbH}`}
            onPointerDown={(e) => {
              if ((e.target as Element).closest('.ng-node')) return;
              e.currentTarget.setPointerCapture(e.pointerId);
              dragRef.current = {
                kind: 'pan',
                startX: e.clientX,
                startY: e.clientY,
                origX: viewBox.x,
                origY: viewBox.y,
              };
            }}
            onPointerMove={handlePointerMove}
            onPointerUp={handlePointerUp}
            onPointerCancel={handlePointerUp}
          >
            <g className="ng-edges">
              {graph.edges.map((edge) => {
                const a = nodeMap.get(edge.source);
                const b = nodeMap.get(edge.target);
                if (!a || !b) return null;
                const active = hoveredPath === edge.source || hoveredPath === edge.target;
                const dimmed = Boolean(connectedSet && !active);
                return (
                  <line
                    key={`${edge.source}->${edge.target}`}
                    x1={a.x}
                    y1={a.y}
                    x2={b.x}
                    y2={b.y}
                    className={`ng-edge${active ? ' active' : ''}${dimmed ? ' dim' : ''}`}
                  />
                );
              })}
            </g>
            <g className="ng-nodes">
              {nodes.map((nd) => {
                const r = nd.isFocus ? 7.5 : Math.min(7, 4 + nd.linkCount * 0.65);
                const isActive = hoveredPath === nd.path;
                const dimmed = Boolean(connectedSet && !connectedSet.has(nd.path));
                const showLabel = nd.isFocus || isActive || nodes.length <= 18 || nd.linkCount >= 2;
                const label = nd.title.length > 16 ? `${nd.title.slice(0, 15)}…` : nd.title;
                return (
                  <g
                    key={nd.path}
                    className={`ng-node${nd.isFocus ? ' focus' : ''}${isActive ? ' active' : ''}${dimmed ? ' dim' : ''}`}
                    transform={`translate(${nd.x}, ${nd.y})`}
                    onMouseEnter={() => setHoveredPath(nd.path)}
                    onMouseLeave={() => setHoveredPath((cur) => (cur === nd.path ? null : cur))}
                    onPointerDown={(e) => {
                      e.stopPropagation();
                      suppressClickRef.current = false;
                      e.currentTarget.setPointerCapture(e.pointerId);
                      dragRef.current = {
                        kind: 'node',
                        path: nd.path,
                        startX: e.clientX,
                        startY: e.clientY,
                        origX: nd.x,
                        origY: nd.y,
                        moved: false,
                      };
                    }}
                    onClick={(e) => {
                      e.stopPropagation();
                      if (suppressClickRef.current) {
                        suppressClickRef.current = false;
                        return;
                      }
                      onOpenNote(nd.path, { newTab: e.metaKey || e.ctrlKey });
                    }}
                    onAuxClick={(e) => {
                      if (e.button === 1) {
                        e.preventDefault();
                        e.stopPropagation();
                        onOpenNote(nd.path, { newTab: true });
                      }
                    }}
                  >
                    {nd.isFocus && <circle r={r + 4.5} className="ng-focus-ring" />}
                    <circle r={r} className="ng-dot" />
                    {showLabel && (
                      <text y={r + 12} textAnchor="middle" className="ng-label">
                        {label}
                      </text>
                    )}
                    <title>{nd.folder ? `${nd.folder}/${nd.title}` : nd.title}</title>
                  </g>
                );
              })}
            </g>
          </svg>
        </div>
      )}
    </div>
  );
}
