// High-performance HiDPI Canvas 2D + Barnes-Hut Quadtree O(N log N) force-directed graph engine.
// Zero third-party dependencies, 100% CSP-safe, scales smoothly up to 5,000 nodes:
// - Time-sliced physics simulation (<= 8ms per rAF frame) with exponential cooling to 0% idle CPU
// - Batched Canvas 2D edge strokes & node circles with theme-aware colors and custom color groups
// - Viewport culling, smooth zoom-based LOD label fading, and O(1) spatial-hash hover/click hit-testing
// - Chronological timelapse reveal (`visibleUntilMs`) without layout jitter

import type { GraphColorGroup, GraphNode, VaultGraph } from '../../../notes';
import { wheelZoomMultiplier } from '../../../wheelZoom';

export interface GraphPhysicsConfig {
  centerForce: number; // 0.05..1.0 (default 0.35)
  repelForce: number; // 50..1200 (default 340)
  linkForce: number; // 0.05..1.0 (default 0.35)
  linkDistance: number; // 24..220 (default 72)
  showArrows: boolean;
}

export const DEFAULT_GRAPH_PHYSICS: GraphPhysicsConfig = {
  centerForce: 0.35,
  repelForce: 340,
  linkForce: 0.35,
  linkDistance: 72,
  showArrows: false,
};

interface SimNode {
  index: number;
  data: GraphNode;
  x: number;
  y: number;
  vx: number;
  vy: number;
  radius: number;
  color: string | null;
  pinned: boolean;
}

interface QuadNode {
  cx: number;
  cy: number;
  half: number;
  mass: number;
  comX: number;
  comY: number;
  bodyIdx: number; // >= 0 for single-body leaf, -1 for internal/empty
  children: (QuadNode | null)[] | null;
}

export interface GraphRendererCallbacks {
  onSelectNode: (node: GraphNode, opts: { newTab: boolean }) => void;
  onHoverChange?: (node: GraphNode | null) => void;
  onStatsChange?: (stats: { visibleNodes: number; visibleEdges: number }) => void;
}

const MAX_QT_DEPTH = 24;
const BARNES_HUT_THETA = 0.72;
const FRAME_BUDGET_MS = 8;
const SPATIAL_CELL_PX = 36;

function createQuad(cx: number, cy: number, half: number): QuadNode {
  return { cx, cy, half, mass: 0, comX: 0, comY: 0, bodyIdx: -1, children: null };
}

function quadQuadrant(q: QuadNode, x: number, y: number): number {
  const east = x >= q.cx ? 1 : 0;
  const south = y >= q.cy ? 2 : 0;
  return east | south;
}

function childQuad(q: QuadNode, idx: number): QuadNode {
  const h = q.half * 0.5;
  const ox = idx & 1 ? h : -h;
  const oy = idx & 2 ? h : -h;
  return createQuad(q.cx + ox, q.cy + oy, h);
}

function insertQuad(root: QuadNode, nodes: SimNode[], idx: number, depth: number) {
  const b = nodes[idx];
  const bx = b.x;
  const by = b.y;

  if (root.mass === 0) {
    root.mass = 1;
    root.comX = bx;
    root.comY = by;
    root.bodyIdx = idx;
    return;
  }

  // Update center of mass incrementally
  const total = root.mass + 1;
  root.comX = (root.comX * root.mass + bx) / total;
  root.comY = (root.comY * root.mass + by) / total;
  root.mass = total;

  if (depth >= MAX_QT_DEPTH) {
    // Coinciding points at max depth: mark aggregated leaf so repulsion still acts on every body
    root.bodyIdx = -1;
    return;
  }

  if (root.children === null) {
    const existing = root.bodyIdx;
    root.bodyIdx = -1;
    root.children = [null, null, null, null];
    if (existing >= 0) {
      const eb = nodes[existing];
      const eq = quadQuadrant(root, eb.x, eb.y);
      root.children[eq] = childQuad(root, eq);
      insertQuad(root.children[eq]!, nodes, existing, depth + 1);
    }
  }

  const qIdx = quadQuadrant(root, bx, by);
  if (!root.children[qIdx]) {
    root.children[qIdx] = childQuad(root, qIdx);
  }
  insertQuad(root.children[qIdx]!, nodes, idx, depth + 1);
}

function accumulateBarnesHut(
  q: QuadNode,
  nodes: SimNode[],
  idx: number,
  strength: number,
  fxOut: { fx: number; fy: number },
) {
  if (q.mass === 0) return;
  if (q.mass === 1 && q.bodyIdx === idx && q.children === null) return;

  const b = nodes[idx];
  let dx = b.x - q.comX;
  let dy = b.y - q.comY;
  let dist2 = dx * dx + dy * dy;

  if (dist2 < 0.01) {
    // Deterministic tiny nudge for overlapping coordinates
    const angle = ((idx * 2654435761) & 0xff) * 0.02454;
    dx = Math.cos(angle) * 0.5;
    dy = Math.sin(angle) * 0.5;
    dist2 = 0.25;
  }

  const size = q.half * 2;
  if (q.children === null || (size * size) / dist2 < BARNES_HUT_THETA * BARNES_HUT_THETA) {
    const dist = Math.sqrt(dist2 + 36);
    const f = (strength * q.mass) / (dist2 + 36);
    fxOut.fx += (dx / dist) * f;
    fxOut.fy += (dy / dist) * f;
    return;
  }

  for (let i = 0; i < 4; i++) {
    const c = q.children[i];
    if (c) accumulateBarnesHut(c, nodes, idx, strength, fxOut);
  }
}

/** Evaluate lightweight client-side color group rule (`tag:#foo`, `path:dir`, `file:name`, or plain text). */
function matchesColorGroup(node: GraphNode, query: string): boolean {
  const q = query.trim();
  if (!q) return false;
  const low = q.toLowerCase();
  if (low.startsWith('tag:')) {
    const want = low.slice(4).trim().replace(/^#/, '');
    if (!want) return false;
    return node.tags.some((t) => {
      const tl = t.toLowerCase().replace(/^#/, '');
      return tl === want || tl.startsWith(`${want}/`);
    });
  }
  if (low.startsWith('path:')) {
    const want = low.slice(5).trim().replace(/^"|"$/g, '');
    return Boolean(want && node.path.toLowerCase().includes(want));
  }
  if (low.startsWith('file:')) {
    const want = low.slice(5).trim().replace(/^"|"$/g, '');
    return Boolean(want && node.title.toLowerCase().includes(want));
  }
  if (low.startsWith('#')) {
    const want = low.slice(1);
    return node.tags.some((t) => {
      const tl = t.toLowerCase().replace(/^#/, '');
      return tl === want || tl.startsWith(`${want}/`);
    });
  }
  return (
    node.title.toLowerCase().includes(low) ||
    node.path.toLowerCase().includes(low) ||
    node.tags.some((t) => t.toLowerCase().includes(low))
  );
}

interface Palette {
  bg: string;
  edge: string;
  edgeDim: string;
  edgeHi: string;
  nodeNote: string;
  nodeFocus: string;
  nodeUnresolved: string;
  nodeAttachment: string;
  nodeSession: string;
  nodeStroke: string;
  labelText: string;
  labelBg: string;
}

function getPalette(dark: boolean): Palette {
  if (dark) {
    return {
      bg: '#11141c',
      edge: 'rgba(148, 163, 184, 0.24)',
      edgeDim: 'rgba(148, 163, 184, 0.06)',
      edgeHi: '#60a5fa',
      nodeNote: '#94a3b8',
      nodeFocus: '#60a5fa',
      nodeUnresolved: '#64748b',
      nodeAttachment: '#f59e0b',
      nodeSession: '#34d399',
      nodeStroke: '#1e293b',
      labelText: '#e2e8f0',
      labelBg: 'rgba(17, 20, 28, 0.84)',
    };
  }
  return {
    bg: '#fafbfc',
    edge: 'rgba(100, 116, 139, 0.24)',
    edgeDim: 'rgba(100, 116, 139, 0.07)',
    edgeHi: '#2563eb',
    nodeNote: '#64748b',
    nodeFocus: '#2563eb',
    nodeUnresolved: '#94a3b8',
    nodeAttachment: '#d97706',
    nodeSession: '#059669',
    nodeStroke: '#ffffff',
    labelText: '#0f172a',
    labelBg: 'rgba(250, 251, 252, 0.88)',
  };
}

export class GraphCanvasRenderer {
  private canvas: HTMLCanvasElement;
  private ctx: CanvasRenderingContext2D;
  private callbacks: GraphRendererCallbacks;

  private width = 0;
  private height = 0;
  private dpr = 0;
  private dark = false;

  private nodes: SimNode[] = [];
  private edges: [number, number][] = [];
  private adj: number[][] = [];
  private colorGroups: GraphColorGroup[] = [];
  private physics: GraphPhysicsConfig = { ...DEFAULT_GRAPH_PHYSICS };
  private visibleUntilMs: number | null = null;

  // Camera transform: world (wx, wy) -> screen (sx = (wx - camX) * zoom + width/2)
  private camX = 0;
  private camY = 0;
  private zoom = 1;

  // Simulation state
  private alpha = 0;
  private rafId: number | null = null;
  private dirtyDraw = false;

  // Interaction state
  private hoveredIdx = -1;
  private dragMode:
    | { kind: 'pan'; startX: number; startY: number; origCamX: number; origCamY: number }
    | { kind: 'node'; idx: number; startX: number; startY: number; moved: boolean }
    | null = null;
  private spatialGrid = new Map<string, number[]>();
  private ro: ResizeObserver | null = null;
  private destroyed = false;

  constructor(canvas: HTMLCanvasElement, callbacks: GraphRendererCallbacks) {
    this.canvas = canvas;
    const ctx = canvas.getContext('2d');
    if (!ctx) {
      throw new Error('Failed to acquire 2D canvas context');
    }
    this.ctx = ctx;
    this.callbacks = callbacks;

    this.resize();
    if (typeof ResizeObserver !== 'undefined') {
      this.ro = new ResizeObserver(() => {
        this.resize();
        this.requestDraw();
      });
      this.ro.observe(canvas);
    }

    canvas.addEventListener('pointerdown', this.onPointerDown);
    canvas.addEventListener('pointermove', this.onPointerMove);
    canvas.addEventListener('pointerup', this.onPointerUp);
    canvas.addEventListener('pointercancel', this.onPointerCancel);
    canvas.addEventListener('pointerleave', this.onPointerLeave);
    canvas.addEventListener('wheel', this.onWheel, { passive: false });
  }

  public destroy() {
    this.destroyed = true;
    if (this.rafId !== null) {
      cancelAnimationFrame(this.rafId);
      this.rafId = null;
    }
    this.ro?.disconnect();
    this.ro = null;
    this.canvas.removeEventListener('pointerdown', this.onPointerDown);
    this.canvas.removeEventListener('pointermove', this.onPointerMove);
    this.canvas.removeEventListener('pointerup', this.onPointerUp);
    this.canvas.removeEventListener('pointercancel', this.onPointerCancel);
    this.canvas.removeEventListener('pointerleave', this.onPointerLeave);
    this.canvas.removeEventListener('wheel', this.onWheel);
  }

  public setDark(dark: boolean) {
    if (this.dark === dark) return;
    this.dark = dark;
    this.requestDraw();
  }

  public setPhysics(next: GraphPhysicsConfig, reheat = true) {
    this.physics = { ...next };
    if (reheat && this.nodes.length > 1) {
      this.alpha = Math.max(this.alpha, 0.45);
      this.scheduleLoop();
    } else {
      this.requestDraw();
    }
  }

  public setColorGroups(groups: GraphColorGroup[]) {
    this.colorGroups = groups;
    this.recomputeNodeColors();
    this.requestDraw();
  }

  public setVisibleUntilMs(ts: number | null) {
    this.visibleUntilMs = ts;
    this.emitVisibleStats();
    this.requestDraw();
  }

  public setGraph(graph: VaultGraph, autoFit = true) {
    const wasEmpty = this.nodes.length === 0;
    // Reset active drag so rebuilt node indices never teleport or mis-open a different note
    this.dragMode = null;

    // Preserve previous positions for nodes that stayed in the graph so filter toggles feel smooth
    const prevPos = new Map<string, { x: number; y: number }>();
    for (const nd of this.nodes) {
      prevPos.set(nd.data.path, { x: nd.x, y: nd.y });
    }

    const n = graph.nodes.length;
    const spread = Math.max(120, Math.sqrt(Math.max(1, n)) * 36);
    const goldenAngle = Math.PI * (3 - Math.sqrt(5));

    this.nodes = graph.nodes.map((g, i) => {
      const old = prevPos.get(g.path);
      let x = 0;
      let y = 0;
      if (g.isFocus) {
        x = 0;
        y = 0;
      } else if (old) {
        x = old.x;
        y = old.y;
      } else {
        const r = spread * Math.sqrt((i + 1) / Math.max(1, n));
        const theta = i * goldenAngle;
        x = Math.cos(theta) * r;
        y = Math.sin(theta) * r;
      }
      const deg = Math.max(0, g.linkCount || 0);
      const radius = g.isFocus
        ? 8.5
        : g.kind === 'unresolved'
          ? 3.8
          : g.kind === 'attachment'
            ? 4.6
            : Math.min(11, 3.6 + Math.log2(deg + 1) * 1.85);
      return {
        index: i,
        data: g,
        x,
        y,
        vx: 0,
        vy: 0,
        radius,
        color: null,
        pinned: Boolean(g.isFocus),
      };
    });

    // Accept either compact `edgePairs` or legacy `{ source, target }` `edges`
    const pairs: [number, number][] = [];
    if (graph.edgePairs && graph.edgePairs.length > 0) {
      for (const [a, b] of graph.edgePairs) {
        if (a >= 0 && b >= 0 && a < n && b < n && a !== b) {
          pairs.push([a, b]);
        }
      }
    } else if (graph.edges && graph.edges.length > 0) {
      const byPath = new Map<string, number>();
      for (let i = 0; i < n; i++) byPath.set(graph.nodes[i].path, i);
      for (const e of graph.edges) {
        const a = byPath.get(e.source);
        const b = byPath.get(e.target);
        if (a !== undefined && b !== undefined && a !== b) {
          pairs.push([a, b]);
        }
      }
    }
    this.edges = pairs;
    this.adj = Array.from({ length: n }, () => []);
    for (const [a, b] of pairs) {
      this.adj[a].push(b);
      this.adj[b].push(a);
    }

    this.recomputeNodeColors();
    this.hoveredIdx = -1;
    this.callbacks.onHoverChange?.(null);

    // Run a few fast warm-start ticks synchronously for small/medium graphs so first paint is already balanced
    this.alpha = n > 1 ? 1.0 : 0;
    const warmTicks = n <= 80 ? 36 : n <= 400 ? 12 : 3;
    const t0 = performance.now();
    for (let k = 0; k < warmTicks; k++) {
      this.stepPhysics();
      if (performance.now() - t0 > 18) break;
    }

    if (autoFit || wasEmpty) {
      this.fitToView();
    } else {
      this.requestDraw();
    }
    this.emitVisibleStats();
    this.scheduleLoop();
  }

  public fitToView() {
    if (this.nodes.length === 0) {
      this.camX = 0;
      this.camY = 0;
      this.zoom = 1;
      this.requestDraw();
      return;
    }
    let minX = Infinity;
    let maxX = -Infinity;
    let minY = Infinity;
    let maxY = -Infinity;
    for (const nd of this.nodes) {
      if (!this.isNodeVisible(nd)) continue;
      if (nd.x < minX) minX = nd.x;
      if (nd.x > maxX) maxX = nd.x;
      if (nd.y < minY) minY = nd.y;
      if (nd.y > maxY) maxY = nd.y;
    }
    if (!Number.isFinite(minX)) {
      this.camX = 0;
      this.camY = 0;
      this.zoom = 1;
      this.requestDraw();
      return;
    }
    this.camX = (minX + maxX) * 0.5;
    this.camY = (minY + maxY) * 0.5;
    const spanX = Math.max(80, maxX - minX + 80);
    const spanY = Math.max(80, maxY - minY + 80);
    const scaleX = this.width / spanX;
    const scaleY = this.height / spanY;
    this.zoom = Math.max(0.15, Math.min(2.2, Math.min(scaleX, scaleY) * 0.88));
    this.requestDraw();
  }

  public zoomBy(factor: number) {
    this.zoom = Math.max(0.08, Math.min(4.5, this.zoom * factor));
    this.requestDraw();
  }

  private recomputeNodeColors() {
    for (const nd of this.nodes) {
      let matched: string | null = null;
      for (const grp of this.colorGroups) {
        if (matchesColorGroup(nd.data, grp.query)) {
          matched = grp.color;
          break;
        }
      }
      nd.color = matched;
    }
  }

  private isNodeVisible(nd: SimNode): boolean {
    if (this.visibleUntilMs === null) return true;
    const ts = nd.data.createdAt ?? 0;
    return ts <= this.visibleUntilMs;
  }

  private emitVisibleStats() {
    if (!this.callbacks.onStatsChange) return;
    if (this.visibleUntilMs === null) {
      this.callbacks.onStatsChange({ visibleNodes: this.nodes.length, visibleEdges: this.edges.length });
      return;
    }
    let vn = 0;
    for (const nd of this.nodes) {
      if (this.isNodeVisible(nd)) vn++;
    }
    let ve = 0;
    for (const [a, b] of this.edges) {
      if (this.isNodeVisible(this.nodes[a]) && this.isNodeVisible(this.nodes[b])) ve++;
    }
    this.callbacks.onStatsChange({ visibleNodes: vn, visibleEdges: ve });
  }

  private resize() {
    const rect = this.canvas.getBoundingClientRect();
    const w = Math.max(120, Math.round(rect.width));
    const h = Math.max(120, Math.round(rect.height));
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    if (w === this.width && h === this.height && dpr === this.dpr) return;
    this.width = w;
    this.height = h;
    this.dpr = dpr;
    this.canvas.width = Math.round(w * dpr);
    this.canvas.height = Math.round(h * dpr);
  }

  private worldToScreen(wx: number, wy: number): [number, number] {
    return [(wx - this.camX) * this.zoom + this.width * 0.5, (wy - this.camY) * this.zoom + this.height * 0.5];
  }

  private screenToWorld(sx: number, sy: number): [number, number] {
    return [(sx - this.width * 0.5) / this.zoom + this.camX, (sy - this.height * 0.5) / this.zoom + this.camY];
  }

  private requestDraw() {
    this.dirtyDraw = true;
    this.scheduleLoop();
  }

  private scheduleLoop() {
    if (this.destroyed || this.rafId !== null) return;
    this.rafId = requestAnimationFrame(this.tick);
  }

  private tick = () => {
    this.rafId = null;
    if (this.destroyed) return;

    const activeSim = this.alpha >= 0.002 && this.nodes.length > 1;
    if (activeSim) {
      const t0 = performance.now();
      let steps = 0;
      const maxSteps = this.nodes.length > 800 ? 1 : 2;
      while (steps < maxSteps && this.alpha >= 0.002) {
        this.stepPhysics();
        steps++;
        if (performance.now() - t0 >= FRAME_BUDGET_MS) break;
      }
      this.dirtyDraw = true;
    }

    if (this.dirtyDraw) {
      this.dirtyDraw = false;
      this.draw();
    }

    // Auto-sleep at 0% CPU once cooled and nothing is dragging
    if ((this.alpha >= 0.002 && this.nodes.length > 1) || this.dragMode !== null) {
      this.scheduleLoop();
    }
  };

  private stepPhysics() {
    const n = this.nodes.length;
    if (n <= 1) {
      this.alpha = 0;
      return;
    }

    const alpha = this.alpha;
    const repel = this.physics.repelForce * 16;
    const linkDist = this.physics.linkDistance;
    const linkK = this.physics.linkForce * 0.14;
    const centerK = this.physics.centerForce * 0.04;

    if (n <= 64) {
      // Exact pairwise repulsion for tiny local graphs
      for (let i = 0; i < n; i++) {
        const a = this.nodes[i];
        for (let j = i + 1; j < n; j++) {
          const b = this.nodes[j];
          const dx = a.x - b.x;
          const dy = a.y - b.y;
          const dist2 = dx * dx + dy * dy + 36;
          const dist = Math.sqrt(dist2);
          const f = (repel / dist2) * alpha;
          const fx = (dx / dist) * f;
          const fy = (dy / dist) * f;
          a.vx += fx;
          a.vy += fy;
          b.vx -= fx;
          b.vy -= fy;
        }
      }
    } else {
      // O(N log N) Barnes-Hut Quadtree repulsion
      let minX = Infinity;
      let maxX = -Infinity;
      let minY = Infinity;
      let maxY = -Infinity;
      for (let i = 0; i < n; i++) {
        const nd = this.nodes[i];
        if (nd.x < minX) minX = nd.x;
        if (nd.x > maxX) maxX = nd.x;
        if (nd.y < minY) minY = nd.y;
        if (nd.y > maxY) maxY = nd.y;
      }
      const half = Math.max(100, (maxX - minX) * 0.55, (maxY - minY) * 0.55);
      const qt = createQuad((minX + maxX) * 0.5, (minY + maxY) * 0.5, half);
      for (let i = 0; i < n; i++) {
        insertQuad(qt, this.nodes, i, 0);
      }
      const acc = { fx: 0, fy: 0 };
      const scaledRepel = repel * alpha;
      for (let i = 0; i < n; i++) {
        acc.fx = 0;
        acc.fy = 0;
        accumulateBarnesHut(qt, this.nodes, i, scaledRepel, acc);
        this.nodes[i].vx += acc.fx;
        this.nodes[i].vy += acc.fy;
      }
    }

    // Spring forces along edges
    for (let e = 0; e < this.edges.length; e++) {
      const [ai, bi] = this.edges[e];
      const a = this.nodes[ai];
      const b = this.nodes[bi];
      const dx = b.x - a.x;
      const dy = b.y - a.y;
      const dist = Math.sqrt(dx * dx + dy * dy) || 0.001;
      const f = (dist - linkDist) * linkK * alpha;
      const fx = (dx / dist) * f;
      const fy = (dy / dist) * f;
      a.vx += fx;
      a.vy += fy;
      b.vx -= fx;
      b.vy -= fy;
    }

    // Center gravity + velocity integration with damping
    const maxStep = 28;
    for (let i = 0; i < n; i++) {
      const nd = this.nodes[i];
      if (nd.pinned || (this.dragMode?.kind === 'node' && this.dragMode.idx === i)) {
        nd.vx = 0;
        nd.vy = 0;
        continue;
      }
      nd.vx += -nd.x * centerK * alpha;
      nd.vy += -nd.y * centerK * alpha;
      nd.vx *= 0.68;
      nd.vy *= 0.68;
      nd.x += Math.max(-maxStep, Math.min(maxStep, nd.vx));
      nd.y += Math.max(-maxStep, Math.min(maxStep, nd.vy));
    }

    this.alpha *= this.nodes.length > 600 ? 0.975 : 0.984;
    if (this.alpha < 0.002) this.alpha = 0;
  }

  private draw() {
    const ctx = this.ctx;
    const pal = getPalette(this.dark);
    const w = this.width;
    const h = this.height;
    const z = this.zoom;

    ctx.save();
    ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    ctx.fillStyle = pal.bg;
    ctx.fillRect(0, 0, w, h);

    // Precompute screen coords + rebuild spatial hash grid for visible nodes
    this.spatialGrid.clear();
    const n = this.nodes.length;
    const sxArr = new Float32Array(n);
    const syArr = new Float32Array(n);
    const visArr = new Uint8Array(n);
    const pad = 40;

    for (let i = 0; i < n; i++) {
      const nd = this.nodes[i];
      if (!this.isNodeVisible(nd)) continue;
      const [sx, sy] = this.worldToScreen(nd.x, nd.y);
      sxArr[i] = sx;
      syArr[i] = sy;
      if (sx >= -pad && sx <= w + pad && sy >= -pad && sy <= h + pad) {
        visArr[i] = 1;
        const gx = Math.floor(sx / SPATIAL_CELL_PX);
        const gy = Math.floor(sy / SPATIAL_CELL_PX);
        const key = `${gx},${gy}`;
        let bucket = this.spatialGrid.get(key);
        if (!bucket) {
          bucket = [];
          this.spatialGrid.set(key, bucket);
        }
        bucket.push(i);
      } else {
        visArr[i] = 2; // Alive in timelapse, just outside viewport (still keep edges crossing viewport!)
      }
    }

    // Hover neighbor lookup set
    let neighborSet: Set<number> | null = null;
    if (this.hoveredIdx >= 0 && this.hoveredIdx < n && visArr[this.hoveredIdx] > 0) {
      neighborSet = new Set<number>([this.hoveredIdx]);
      for (const nb of this.adj[this.hoveredIdx]) neighborSet.add(nb);
    }

    // 1. Batched edges (1 stroke for dimmed/normal edges, 1 stroke for highlighted edges)
    const showArrows = this.physics.showArrows && z >= 0.42;
    ctx.lineWidth = Math.max(0.65, Math.min(1.4, 0.9 * Math.sqrt(z)));
    ctx.strokeStyle = neighborSet ? pal.edgeDim : pal.edge;
    ctx.beginPath();
    const hiEdges: [number, number][] = [];

    const edgeIntersectsViewport = (a: number, b: number) =>
      !(
        Math.max(sxArr[a], sxArr[b]) < -pad ||
        Math.min(sxArr[a], sxArr[b]) > w + pad ||
        Math.max(syArr[a], syArr[b]) < -pad ||
        Math.min(syArr[a], syArr[b]) > h + pad
      );

    for (let e = 0; e < this.edges.length; e++) {
      const [a, b] = this.edges[e];
      if (visArr[a] === 0 || visArr[b] === 0) continue;
      if (visArr[a] === 2 && visArr[b] === 2 && !edgeIntersectsViewport(a, b)) continue;
      if (neighborSet && (a === this.hoveredIdx || b === this.hoveredIdx)) {
        hiEdges.push([a, b]);
        continue;
      }
      ctx.moveTo(sxArr[a], syArr[a]);
      ctx.lineTo(sxArr[b], syArr[b]);
    }
    ctx.stroke();

    if (showArrows && !neighborSet && this.edges.length <= 2500) {
      ctx.fillStyle = pal.edge;
      ctx.beginPath();
      for (let e = 0; e < this.edges.length; e++) {
        const [a, b] = this.edges[e];
        if (visArr[a] === 0 || visArr[b] === 0) continue;
        if (visArr[a] === 2 && visArr[b] === 2 && !edgeIntersectsViewport(a, b)) continue;
        this.traceArrowHead(ctx, sxArr[a], syArr[a], sxArr[b], syArr[b], this.nodes[b].radius * Math.min(1.3, Math.max(0.7, z)));
      }
      ctx.fill();
    }

    if (hiEdges.length > 0) {
      ctx.lineWidth = Math.max(1.25, Math.min(2.2, 1.5 * Math.sqrt(z)));
      ctx.strokeStyle = pal.edgeHi;
      ctx.beginPath();
      for (const [a, b] of hiEdges) {
        ctx.moveTo(sxArr[a], syArr[a]);
        ctx.lineTo(sxArr[b], syArr[b]);
      }
      ctx.stroke();

      if (showArrows) {
        ctx.fillStyle = pal.edgeHi;
        ctx.beginPath();
        for (const [a, b] of hiEdges) {
          this.traceArrowHead(ctx, sxArr[a], syArr[a], sxArr[b], syArr[b], this.nodes[b].radius * Math.min(1.35, Math.max(0.75, z)));
        }
        ctx.fill();
      }
    }

    // 2. Nodes (batched by dimmed / colored / semantic kind)
    const rScale = Math.max(0.55, Math.min(1.55, Math.pow(z, 0.55)));
    for (let i = 0; i < n; i++) {
      if (visArr[i] !== 1) continue;
      const nd = this.nodes[i];
      const sx = sxArr[i];
      const sy = syArr[i];
      const r = Math.max(2.2, nd.radius * rScale);
      const isHovered = i === this.hoveredIdx;
      const isDimmed = Boolean(neighborSet && !neighborSet.has(i));

      ctx.globalAlpha = isDimmed ? 0.2 : 1;
      const kind = nd.data.kind ?? 'note';
      const fill = nd.data.isFocus
        ? pal.nodeFocus
        : nd.color
          ? nd.color
          : kind === 'attachment'
            ? pal.nodeAttachment
            : kind === 'session'
              ? pal.nodeSession
              : kind === 'unresolved'
                ? pal.nodeUnresolved
                : pal.nodeNote;

      if (kind === 'attachment') {
        // Diamond glyph for media attachments
        ctx.beginPath();
        ctx.moveTo(sx, sy - r * 1.15);
        ctx.lineTo(sx + r * 1.15, sy);
        ctx.lineTo(sx, sy + r * 1.15);
        ctx.lineTo(sx - r * 1.15, sy);
        ctx.closePath();
        ctx.fillStyle = fill;
        ctx.fill();
      } else if (kind === 'unresolved') {
        // Hollow dashed circle for unresolved ghost wikilinks
        ctx.beginPath();
        ctx.arc(sx, sy, r, 0, Math.PI * 2);
        ctx.fillStyle = pal.bg;
        ctx.fill();
        ctx.setLineDash([2.2, 2.2]);
        ctx.lineWidth = 1.25;
        ctx.strokeStyle = fill;
        ctx.stroke();
        ctx.setLineDash([]);
      } else {
        ctx.beginPath();
        ctx.arc(sx, sy, isHovered ? r + 1.5 : r, 0, Math.PI * 2);
        ctx.fillStyle = isHovered ? pal.edgeHi : fill;
        ctx.fill();
        if (nd.data.isFocus || kind === 'session' || isHovered) {
          ctx.lineWidth = nd.data.isFocus ? 2 : 1.3;
          ctx.strokeStyle = pal.nodeStroke;
          ctx.stroke();
        }
      }
    }
    ctx.globalAlpha = 1;

    // 3. LOD Labels (viewport-culled, degree/zoom-gated, hovered/focus always crisp)
    const fontSize = Math.max(10, Math.min(13, 10.5 * Math.pow(z, 0.25)));
    ctx.font = `500 ${fontSize.toFixed(1)}px Inter, system-ui, -apple-system, sans-serif`;
    ctx.textAlign = 'center';
    ctx.textBaseline = 'top';

    const labelCandidates: number[] = [];
    for (let i = 0; i < n; i++) {
      if (visArr[i] !== 1) continue;
      const nd = this.nodes[i];
      const important = nd.data.isFocus || i === this.hoveredIdx || Boolean(neighborSet?.has(i));
      if (!important) {
        if (neighborSet) continue; // While hovering, keep non-neighbors quiet
        const minDeg = z >= 1.15 ? 0 : z >= 0.72 ? 2 : z >= 0.42 ? 5 : 10;
        if ((nd.data.linkCount || 0) < minDeg && n > 28) continue;
      }
      labelCandidates.push(i);
    }

    // Cap labels per frame to keep 60 FPS even when zoomed out over thousands of nodes
    const maxLabels = neighborSet ? 80 : 120;
    const drawCount = Math.min(labelCandidates.length, maxLabels);
    for (let k = 0; k < drawCount; k++) {
      const i = labelCandidates[k];
      const nd = this.nodes[i];
      const sx = sxArr[i];
      const sy = syArr[i];
      const r = Math.max(2.2, nd.radius * rScale);
      const isHighlight = i === this.hoveredIdx || nd.data.isFocus;
      const label = nd.data.title.length > 26 ? `${nd.data.title.slice(0, 25)}…` : nd.data.title;
      const ty = sy + r + 4;

      if (isHighlight) {
        const tw = ctx.measureText(label).width;
        ctx.fillStyle = pal.labelBg;
        ctx.fillRect(sx - tw * 0.5 - 4, ty - 1, tw + 8, fontSize + 4);
        ctx.fillStyle = pal.labelText;
        ctx.globalAlpha = 1;
      } else {
        const alphaLbl = neighborSet ? 0.92 : Math.max(0.35, Math.min(0.9, (z - 0.22) * 1.1));
        ctx.fillStyle = pal.labelText;
        ctx.globalAlpha = alphaLbl;
      }
      ctx.fillText(label, sx, ty);
    }
    ctx.globalAlpha = 1;
    ctx.restore();
  }

  private traceArrowHead(
    ctx: CanvasRenderingContext2D,
    x1: number,
    y1: number,
    x2: number,
    y2: number,
    targetRadius: number,
  ) {
    const dx = x2 - x1;
    const dy = y2 - y1;
    const len = Math.hypot(dx, dy);
    if (len < targetRadius + 8) return;
    const ux = dx / len;
    const uy = dy / len;
    const tipX = x2 - ux * (targetRadius + 2.5);
    const tipY = y2 - uy * (targetRadius + 2.5);
    const headLen = 5.5;
    const headW = 2.6;
    ctx.moveTo(tipX, tipY);
    ctx.lineTo(tipX - ux * headLen - uy * headW, tipY - uy * headLen + ux * headW);
    ctx.lineTo(tipX - ux * headLen + uy * headW, tipY - uy * headLen - ux * headW);
    ctx.closePath();
  }

  private hitTest(sx: number, sy: number): number {
    const gx = Math.floor(sx / SPATIAL_CELL_PX);
    const gy = Math.floor(sy / SPATIAL_CELL_PX);
    const rScale = Math.max(0.55, Math.min(1.55, Math.pow(this.zoom, 0.55)));
    let bestIdx = -1;
    let bestDist2 = Infinity;
    for (let dx = -1; dx <= 1; dx++) {
      for (let dy = -1; dy <= 1; dy++) {
        const bucket = this.spatialGrid.get(`${gx + dx},${gy + dy}`);
        if (!bucket) continue;
        for (const i of bucket) {
          const nd = this.nodes[i];
          const [nx, ny] = this.worldToScreen(nd.x, nd.y);
          const hitR = Math.max(9, nd.radius * rScale + 5);
          const d2 = (sx - nx) * (sx - nx) + (sy - ny) * (sy - ny);
          if (d2 <= hitR * hitR && d2 < bestDist2) {
            bestDist2 = d2;
            bestIdx = i;
          }
        }
      }
    }
    return bestIdx;
  }

  private getCanvasPoint(e: PointerEvent | WheelEvent): [number, number] {
    const rect = this.canvas.getBoundingClientRect();
    return [e.clientX - rect.left, e.clientY - rect.top];
  }

  private onPointerDown = (e: PointerEvent) => {
    if (e.button !== 0 && e.button !== 1) return;
    const [sx, sy] = this.getCanvasPoint(e);
    const hit = this.hitTest(sx, sy);
    if (e.button === 1) {
      if (hit >= 0) {
        e.preventDefault();
        this.callbacks.onSelectNode(this.nodes[hit].data, { newTab: true });
      }
      return;
    }
    this.canvas.setPointerCapture(e.pointerId);
    if (hit >= 0) {
      this.dragMode = { kind: 'node', idx: hit, startX: sx, startY: sy, moved: false };
      this.alpha = Math.max(this.alpha, 0.28);
      this.scheduleLoop();
    } else {
      this.dragMode = { kind: 'pan', startX: sx, startY: sy, origCamX: this.camX, origCamY: this.camY };
    }
  };

  private onPointerMove = (e: PointerEvent) => {
    const [sx, sy] = this.getCanvasPoint(e);
    if (this.dragMode) {
      if (this.dragMode.kind === 'pan') {
        const dx = (sx - this.dragMode.startX) / this.zoom;
        const dy = (sy - this.dragMode.startY) / this.zoom;
        this.camX = this.dragMode.origCamX - dx;
        this.camY = this.dragMode.origCamY - dy;
        this.requestDraw();
      } else {
        if (Math.hypot(sx - this.dragMode.startX, sy - this.dragMode.startY) > 3.5) {
          this.dragMode.moved = true;
        }
        const [wx, wy] = this.screenToWorld(sx, sy);
        const nd = this.nodes[this.dragMode.idx];
        if (nd) {
          nd.x = wx;
          nd.y = wy;
          nd.vx = 0;
          nd.vy = 0;
        }
        this.alpha = Math.max(this.alpha, 0.2);
        this.requestDraw();
      }
      return;
    }

    const hit = this.hitTest(sx, sy);
    if (hit !== this.hoveredIdx) {
      this.hoveredIdx = hit;
      this.canvas.style.cursor = hit >= 0 ? 'pointer' : 'grab';
      this.callbacks.onHoverChange?.(hit >= 0 ? this.nodes[hit].data : null);
      this.requestDraw();
    }
  };

  private onPointerUp = (e: PointerEvent) => {
    const dm = this.dragMode;
    this.dragMode = null;
    if (dm?.kind === 'node' && !dm.moved) {
      const nd = this.nodes[dm.idx];
      if (nd) {
        this.callbacks.onSelectNode(nd.data, { newTab: e.metaKey || e.ctrlKey });
      }
    }
    this.requestDraw();
  };

  private onPointerCancel = () => {
    this.dragMode = null;
    this.requestDraw();
  };

  private onPointerLeave = () => {
    if (this.dragMode) return;
    if (this.hoveredIdx !== -1) {
      this.hoveredIdx = -1;
      this.canvas.style.cursor = 'grab';
      this.callbacks.onHoverChange?.(null);
      this.requestDraw();
    }
  };

  private onWheel = (e: WheelEvent) => {
    e.preventDefault();
    const [sx, sy] = this.getCanvasPoint(e);
    const [wxBefore, wyBefore] = this.screenToWorld(sx, sy);
    const factor = wheelZoomMultiplier(e);
    this.zoom = Math.max(0.08, Math.min(4.5, this.zoom * factor));
    const [wxAfter, wyAfter] = this.screenToWorld(sx, sy);
    this.camX += wxBefore - wxAfter;
    this.camY += wyBefore - wyAfter;
    this.requestDraw();
  };
}
