// Pure JSON Canvas 1.0 data model, lossless parser/serializer, anchor geometry,
// cubic Bezier edge routing, viewport culling, group containment, and cycle protection.
// Kept DOM-free so all geometry, serialization, and edge routing are unit-tested in Node.

export type CanvasSide = 'top' | 'right' | 'bottom' | 'left';
export type CanvasEnd = 'none' | 'arrow';
export type CanvasNodeType = 'text' | 'file' | 'link' | 'group';

export interface CanvasNodeBase {
  id: string;
  type: CanvasNodeType;
  x: number;
  y: number;
  width: number;
  height: number;
  color?: string;
  /** Preserved unknown JSON Canvas / Obsidian plugin fields for lossless roundtrip. */
  _extra?: Record<string, unknown>;
}

export interface CanvasTextNode extends CanvasNodeBase {
  type: 'text';
  text: string;
}

export interface CanvasFileNode extends CanvasNodeBase {
  type: 'file';
  file: string;
  subpath?: string;
}

export interface CanvasLinkNode extends CanvasNodeBase {
  type: 'link';
  url: string;
}

export interface CanvasGroupNode extends CanvasNodeBase {
  type: 'group';
  label?: string;
  background?: string;
  backgroundStyle?: 'cover' | 'ratio' | 'repeat';
}

export type CanvasNode = CanvasTextNode | CanvasFileNode | CanvasLinkNode | CanvasGroupNode;

export interface CanvasEdge {
  id: string;
  fromNode: string;
  fromSide?: CanvasSide;
  fromEnd?: CanvasEnd;
  toNode: string;
  toSide?: CanvasSide;
  toEnd?: CanvasEnd;
  color?: string;
  label?: string;
  /** Preserved unknown fields for lossless roundtrip. */
  _extra?: Record<string, unknown>;
}

export interface JsonCanvasDoc {
  nodes: CanvasNode[];
  edges: CanvasEdge[];
  /** Preserved unknown top-level keys for lossless roundtrip. */
  _extra?: Record<string, unknown>;
}

export interface CanvasViewportRect {
  minX: number;
  minY: number;
  maxX: number;
  maxY: number;
}

/** Obsidian JSON Canvas 1.0 preset color palette (`"1"`..`"6"`). */
export const CANVAS_PRESET_COLORS: Record<string, string> = {
  '1': '#e5484d', // red
  '2': '#f76b15', // orange
  '3': '#e5a000', // yellow
  '4': '#30a46c', // green
  '5': '#00a2c7', // cyan
  '6': '#8e4ec6', // purple
};

const HEX_COLOR_RE = /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/;

export function resolveCanvasColor(color: string | undefined): string | null {
  if (!color) return null;
  const trimmed = color.trim();
  if (CANVAS_PRESET_COLORS[trimmed]) return CANVAS_PRESET_COLORS[trimmed];
  if (HEX_COLOR_RE.test(trimmed)) return trimmed;
  return null;
}

export function isCanvasPath(path: string | null | undefined): boolean {
  return Boolean(path && /\.canvas$/i.test(path.trim()));
}

export function createDefaultCanvasRaw(): string {
  return '{\n  "nodes": [],\n  "edges": []\n}\n';
}

export function generateCanvasId(existing: ReadonlySet<string>): string {
  for (let attempt = 0; attempt < 64; attempt++) {
    let hex = '';
    for (let i = 0; i < 16; i++) {
      hex += Math.floor(Math.random() * 16).toString(16);
    }
    if (!existing.has(hex)) return hex;
  }
  return `c${Date.now().toString(16)}${Math.floor(Math.random() * 65535).toString(16)}`;
}

const KNOWN_NODE_KEYS = new Set([
  'id',
  'type',
  'x',
  'y',
  'width',
  'height',
  'color',
  'text',
  'file',
  'subpath',
  'url',
  'label',
  'background',
  'backgroundStyle',
]);

const KNOWN_EDGE_KEYS = new Set([
  'id',
  'fromNode',
  'fromSide',
  'fromEnd',
  'toNode',
  'toSide',
  'toEnd',
  'color',
  'label',
]);

function isValidSide(v: unknown): v is CanvasSide {
  return v === 'top' || v === 'right' || v === 'bottom' || v === 'left';
}

function isValidEnd(v: unknown): v is CanvasEnd {
  return v === 'none' || v === 'arrow';
}

function toFinite(v: unknown, fallback: number): number {
  const n = typeof v === 'number' ? v : Number(v);
  return Number.isFinite(n) ? n : fallback;
}

/** Losslessly parse raw JSON Canvas 1.0 text, returning `{ doc, error }`. */
export function parseCanvasJson(raw: string): { doc: JsonCanvasDoc; error: string | null } {
  if (!raw.trim()) {
    return { doc: { nodes: [], edges: [] }, error: null };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (e) {
    return {
      doc: { nodes: [], edges: [] },
      error: e instanceof Error ? e.message : 'Invalid JSON',
    };
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return { doc: { nodes: [], edges: [] }, error: 'Canvas root must be a JSON object' };
  }
  const root = parsed as Record<string, unknown>;
  const rootExtra: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(root)) {
    if (k !== 'nodes' && k !== 'edges') rootExtra[k] = v;
  }

  if (root.nodes !== undefined && !Array.isArray(root.nodes)) {
    return { doc: { nodes: [], edges: [] }, error: 'Canvas field "nodes" must be an array' };
  }
  if (root.edges !== undefined && !Array.isArray(root.edges)) {
    return { doc: { nodes: [], edges: [] }, error: 'Canvas field "edges" must be an array' };
  }

  const rawNodes = Array.isArray(root.nodes) ? root.nodes : [];
  const nodes: CanvasNode[] = [];
  const seenNodeIds = new Set<string>();
  for (let i = 0; i < rawNodes.length; i++) {
    const item = rawNodes[i];
    if (!item || typeof item !== 'object' || Array.isArray(item)) {
      return { doc: { nodes: [], edges: [] }, error: `Canvas node #${i + 1} must be an object` };
    }
    const obj = item as Record<string, unknown>;
    const id = typeof obj.id === 'string' ? obj.id.trim() : '';
    if (!id) {
      return { doc: { nodes: [], edges: [] }, error: `Canvas node #${i + 1} is missing a non-empty string "id"` };
    }
    if (seenNodeIds.has(id)) {
      return { doc: { nodes: [], edges: [] }, error: `Duplicate canvas node id "${id}"` };
    }
    seenNodeIds.add(id);

    const kind = obj.type;
    if (kind !== 'text' && kind !== 'file' && kind !== 'link' && kind !== 'group') {
      return {
        doc: { nodes: [], edges: [] },
        error: `Canvas node "${id}" has unsupported type "${String(kind)}"`,
      };
    }
    for (const k of ['x', 'y', 'width', 'height'] as const) {
      if (obj[k] !== undefined && (typeof obj[k] !== 'number' || !Number.isFinite(obj[k] as number))) {
        return {
          doc: { nodes: [], edges: [] },
          error: `Canvas node "${id}" field "${k}" must be a finite number`,
        };
      }
    }
    const x = toFinite(obj.x, 0);
    const y = toFinite(obj.y, 0);
    const width = Math.max(80, toFinite(obj.width, kind === 'group' ? 520 : 280));
    const height = Math.max(48, toFinite(obj.height, kind === 'group' ? 360 : 160));
    const color = typeof obj.color === 'string' && obj.color.trim() ? obj.color.trim() : undefined;

    const extra: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(obj)) {
      if (!KNOWN_NODE_KEYS.has(k)) extra[k] = v;
    }
    const base = {
      id,
      x,
      y,
      width,
      height,
      ...(color ? { color } : {}),
      ...(Object.keys(extra).length > 0 ? { _extra: extra } : {}),
    };
    if (kind === 'text') {
      if (obj.text !== undefined && typeof obj.text !== 'string') {
        return { doc: { nodes: [], edges: [] }, error: `Canvas text node "${id}" field "text" must be a string` };
      }
      nodes.push({ ...base, type: 'text', text: typeof obj.text === 'string' ? obj.text : '' });
    } else if (kind === 'file') {
      const file = typeof obj.file === 'string' ? obj.file.trim() : '';
      if (!file) {
        return {
          doc: { nodes: [], edges: [] },
          error: `Canvas file node "${id}" is missing a non-empty string "file"`,
        };
      }
      const subpath = typeof obj.subpath === 'string' && obj.subpath.trim() ? obj.subpath.trim() : undefined;
      nodes.push({ ...base, type: 'file', file, ...(subpath ? { subpath } : {}) });
    } else if (kind === 'link') {
      if (obj.url !== undefined && typeof obj.url !== 'string') {
        return { doc: { nodes: [], edges: [] }, error: `Canvas link node "${id}" field "url" must be a string` };
      }
      nodes.push({ ...base, type: 'link', url: typeof obj.url === 'string' ? obj.url.trim() : '' });
    } else {
      const label = typeof obj.label === 'string' ? obj.label : undefined;
      const background = typeof obj.background === 'string' && obj.background.trim() ? obj.background.trim() : undefined;
      const bgStyle =
        obj.backgroundStyle === 'cover' || obj.backgroundStyle === 'ratio' || obj.backgroundStyle === 'repeat'
          ? obj.backgroundStyle
          : undefined;
      nodes.push({
        ...base,
        type: 'group',
        ...(label !== undefined ? { label } : {}),
        ...(background ? { background } : {}),
        ...(bgStyle ? { backgroundStyle: bgStyle } : {}),
      });
    }
  }

  const rawEdges = Array.isArray(root.edges) ? root.edges : [];
  const edges: CanvasEdge[] = [];
  const seenEdgeIds = new Set<string>();
  for (let i = 0; i < rawEdges.length; i++) {
    const item = rawEdges[i];
    if (!item || typeof item !== 'object' || Array.isArray(item)) {
      return { doc: { nodes: [], edges: [] }, error: `Canvas edge #${i + 1} must be an object` };
    }
    const obj = item as Record<string, unknown>;
    const id = typeof obj.id === 'string' ? obj.id.trim() : '';
    if (!id) {
      return { doc: { nodes: [], edges: [] }, error: `Canvas edge #${i + 1} is missing a non-empty string "id"` };
    }
    if (seenEdgeIds.has(id)) {
      return { doc: { nodes: [], edges: [] }, error: `Duplicate canvas edge id "${id}"` };
    }
    seenEdgeIds.add(id);
    const fromNode = typeof obj.fromNode === 'string' ? obj.fromNode.trim() : '';
    const toNode = typeof obj.toNode === 'string' ? obj.toNode.trim() : '';
    if (!fromNode || !toNode) {
      return {
        doc: { nodes: [], edges: [] },
        error: `Canvas edge "${id}" requires non-empty "fromNode" and "toNode"`,
      };
    }

    const extra: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(obj)) {
      if (!KNOWN_EDGE_KEYS.has(k)) extra[k] = v;
    }
    edges.push({
      id,
      fromNode,
      ...(isValidSide(obj.fromSide) ? { fromSide: obj.fromSide } : {}),
      ...(isValidEnd(obj.fromEnd) ? { fromEnd: obj.fromEnd } : {}),
      toNode,
      ...(isValidSide(obj.toSide) ? { toSide: obj.toSide } : {}),
      ...(isValidEnd(obj.toEnd) ? { toEnd: obj.toEnd } : {}),
      ...(typeof obj.color === 'string' && obj.color.trim() ? { color: obj.color.trim() } : {}),
      ...(typeof obj.label === 'string' && obj.label.length > 0 ? { label: obj.label } : {}),
      ...(Object.keys(extra).length > 0 ? { _extra: extra } : {}),
    });
  }

  return {
    doc: {
      nodes,
      edges,
      ...(Object.keys(rootExtra).length > 0 ? { _extra: rootExtra } : {}),
    },
    error: null,
  };
}

/** Losslessly serialize a `JsonCanvasDoc` back to canonical pretty-printed JSON Canvas 1.0 text. */
export function serializeCanvasJson(doc: JsonCanvasDoc): string {
  const outNodes = doc.nodes.map((n) => {
    const obj: Record<string, unknown> = {
      ...(n._extra ?? {}),
      id: n.id,
      type: n.type,
      x: Math.round(n.x),
      y: Math.round(n.y),
      width: Math.max(80, Math.round(n.width)),
      height: Math.max(48, Math.round(n.height)),
    };
    if (n.color) obj.color = n.color;
    if (n.type === 'text') {
      obj.text = n.text;
    } else if (n.type === 'file') {
      obj.file = n.file;
      if (n.subpath) obj.subpath = n.subpath;
    } else if (n.type === 'link') {
      obj.url = n.url;
    } else if (n.type === 'group') {
      if (n.label !== undefined) obj.label = n.label;
      if (n.background) obj.background = n.background;
      if (n.backgroundStyle) obj.backgroundStyle = n.backgroundStyle;
    }
    return obj;
  });

  const outEdges = doc.edges.map((e) => {
    const obj: Record<string, unknown> = {
      ...(e._extra ?? {}),
      id: e.id,
      fromNode: e.fromNode,
      toNode: e.toNode,
    };
    if (e.fromSide) obj.fromSide = e.fromSide;
    if (e.fromEnd) obj.fromEnd = e.fromEnd;
    if (e.toSide) obj.toSide = e.toSide;
    if (e.toEnd) obj.toEnd = e.toEnd;
    if (e.color) obj.color = e.color;
    if (e.label !== undefined && e.label !== '') obj.label = e.label;
    return obj;
  });

  const root: Record<string, unknown> = {
    ...(doc._extra ?? {}),
    nodes: outNodes,
    edges: outEdges,
  };
  return `${JSON.stringify(root, null, 2)}\n`;
}

export function getNodeAnchorPoint(node: Pick<CanvasNode, 'x' | 'y' | 'width' | 'height'>, side: CanvasSide): { x: number; y: number } {
  switch (side) {
    case 'top':
      return { x: node.x + node.width / 2, y: node.y };
    case 'right':
      return { x: node.x + node.width, y: node.y + node.height / 2 };
    case 'bottom':
      return { x: node.x + node.width / 2, y: node.y + node.height };
    case 'left':
      return { x: node.x, y: node.y + node.height / 2 };
  }
}

export function chooseBestSides(
  from: Pick<CanvasNode, 'x' | 'y' | 'width' | 'height'>,
  to: Pick<CanvasNode, 'x' | 'y' | 'width' | 'height'>,
): { fromSide: CanvasSide; toSide: CanvasSide } {
  const fcx = from.x + from.width / 2;
  const fcy = from.y + from.height / 2;
  const tcx = to.x + to.width / 2;
  const tcy = to.y + to.height / 2;
  const dx = tcx - fcx;
  const dy = tcy - fcy;
  if (Math.abs(dx) >= Math.abs(dy)) {
    return dx >= 0 ? { fromSide: 'right', toSide: 'left' } : { fromSide: 'left', toSide: 'right' };
  }
  return dy >= 0 ? { fromSide: 'bottom', toSide: 'top' } : { fromSide: 'top', toSide: 'bottom' };
}

function sideUnitVector(side: CanvasSide): { dx: number; dy: number } {
  switch (side) {
    case 'top':
      return { dx: 0, dy: -1 };
    case 'right':
      return { dx: 1, dy: 0 };
    case 'bottom':
      return { dx: 0, dy: 1 };
    case 'left':
      return { dx: -1, dy: 0 };
  }
}

/** Build a smooth cubic Bezier SVG path, label midpoint, and tangent angles at endpoints. */
export function buildBezierEdgePath(
  fromPt: { x: number; y: number },
  fromSide: CanvasSide,
  toPt: { x: number; y: number },
  toSide: CanvasSide,
): { path: string; midX: number; midY: number; toAngleDeg: number; fromAngleDeg: number } {
  const dist = Math.hypot(toPt.x - fromPt.x, toPt.y - fromPt.y);
  const handle = Math.max(40, Math.min(220, dist * 0.42));
  const fv = sideUnitVector(fromSide);
  const tv = sideUnitVector(toSide);
  const c1x = fromPt.x + fv.dx * handle;
  const c1y = fromPt.y + fv.dy * handle;
  const c2x = toPt.x + tv.dx * handle;
  const c2y = toPt.y + tv.dy * handle;
  const path = `M ${fromPt.x.toFixed(1)} ${fromPt.y.toFixed(1)} C ${c1x.toFixed(1)} ${c1y.toFixed(1)}, ${c2x.toFixed(1)} ${c2y.toFixed(1)}, ${toPt.x.toFixed(1)} ${toPt.y.toFixed(1)}`;
  // Exact cubic Bezier midpoint at t = 0.5
  const midX = 0.125 * fromPt.x + 0.375 * c1x + 0.375 * c2x + 0.125 * toPt.x;
  const midY = 0.125 * fromPt.y + 0.375 * c1y + 0.375 * c2y + 0.125 * toPt.y;
  const toAngleDeg = (Math.atan2(toPt.y - c2y, toPt.x - c2x) * 180) / Math.PI;
  const fromAngleDeg = (Math.atan2(fromPt.y - c1y, fromPt.x - c1x) * 180) / Math.PI;
  return { path, midX, midY, toAngleDeg, fromAngleDeg };
}

/** AABB viewport culling with generous margin so cards scroll in without pop-in. */
export function isNodeVisibleInViewport(
  node: Pick<CanvasNode, 'x' | 'y' | 'width' | 'height'>,
  vp: CanvasViewportRect,
  margin = 240,
): boolean {
  return (
    node.x + node.width >= vp.minX - margin &&
    node.x <= vp.maxX + margin &&
    node.y + node.height >= vp.minY - margin &&
    node.y <= vp.maxY + margin
  );
}

/** Return IDs of all non-group (or smaller nested group) nodes whose center lies inside `group`. */
export function findNodesInsideGroup(group: CanvasGroupNode, nodes: readonly CanvasNode[]): string[] {
  const gx2 = group.x + group.width;
  const gy2 = group.y + group.height;
  const groupArea = group.width * group.height;
  const out: string[] = [];
  for (const n of nodes) {
    if (n.id === group.id) continue;
    if (n.type === 'group' && n.width * n.height >= groupArea) continue;
    const cx = n.x + n.width / 2;
    const cy = n.y + n.height / 2;
    if (cx >= group.x && cx <= gx2 && cy >= group.y && cy <= gy2) {
      out.push(n.id);
    }
  }
  return out;
}

/** Compute pan & zoom transform that fits all nodes cleanly inside `(containerW, containerH)`. */
export function computeFitViewTransform(
  nodes: readonly CanvasNode[],
  containerW: number,
  containerH: number,
  padding = 64,
): { panX: number; panY: number; zoom: number } {
  if (nodes.length === 0 || containerW <= 0 || containerH <= 0) {
    return { panX: Math.round(containerW / 2), panY: Math.round(containerH / 2), zoom: 1 };
  }
  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;
  for (const n of nodes) {
    if (n.x < minX) minX = n.x;
    if (n.y < minY) minY = n.y;
    if (n.x + n.width > maxX) maxX = n.x + n.width;
    if (n.y + n.height > maxY) maxY = n.y + n.height;
  }
  const worldW = Math.max(120, maxX - minX);
  const worldH = Math.max(120, maxY - minY);
  const availW = Math.max(120, containerW - padding * 2);
  const availH = Math.max(120, containerH - padding * 2);
  const zoom = Math.max(0.2, Math.min(1.2, Math.min(availW / worldW, availH / worldH)));
  const cx = (minX + maxX) / 2;
  const cy = (minY + maxY) / 2;
  return {
    zoom,
    panX: containerW / 2 - cx * zoom,
    panY: containerH / 2 - cy * zoom,
  };
}

/** Check whether embedding `targetFile` inside `currentCanvasPath` creates a direct canvas cycle. */
export function isDirectCanvasCycle(currentCanvasPath: string, targetFile: string): boolean {
  const a = currentCanvasPath.trim().replace(/\\/g, '/').replace(/^\/+/, '').toLowerCase();
  const b = targetFile.trim().replace(/\\/g, '/').replace(/^\/+/, '').toLowerCase();
  return Boolean(a && b && a === b);
}
