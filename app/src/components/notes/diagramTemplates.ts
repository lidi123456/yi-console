// Engineering-style draggable Excalidraw diagram presets (Flowchart, Sequence Diagram)
// and 1:1 layout-faithful Mermaid -> Excalidraw converter.
//
// Primary browser path (`mermaidToExcalidrawSkeletonsAsync`):
//   Renders the Mermaid source through the exact same `renderDiagram()` pipeline shown in the note,
//   measures the sanitized SVG's Dagre/sequence geometry (`getBBox`, `getScreenCTM`, `getPointAtLength`),
//   and emits native draggable Excalidraw skeletons (nodes, subgraphs, bound multi-point routed arrows,
//   sequence lifelines, alt/else/loop frames, notes, and autonumber badges).
//
// Fallback synchronous path (`mermaidToExcalidrawSkeletons`):
//   Pure-JS parser with cycle-safe topological layering, quote stripping, CJK-aware sizing, and
//   detour routing for back-edges/skip-edges (used in non-DOM environments or if Mermaid render fails).

export type WhiteboardPreset = 'blank' | 'flowchart' | 'sequence';

export interface DiagramPresetLabels {
  flowStart: string;
  flowCondition: string;
  flowExecute: string;
  flowError: string;
  flowDone: string;
  flowYes: string;
  flowNo: string;
  seqClient: string;
  seqGateway: string;
  seqService: string;
  seqMsg1: string;
  seqMsg2: string;
  seqMsg3: string;
  seqMsg4: string;
}

export interface DiagramThemeOpts {
  labels?: Partial<DiagramPresetLabels>;
  dark?: boolean;
}

const DEFAULT_LABELS: DiagramPresetLabels = {
  flowStart: 'Start',
  flowCondition: 'Condition?',
  flowExecute: 'Execute Task',
  flowError: 'Handle Error',
  flowDone: 'Done',
  flowYes: 'Yes',
  flowNo: 'No',
  seqClient: 'Client',
  seqGateway: 'API Gateway',
  seqService: 'Core Service',
  seqMsg1: '1. Send Request',
  seqMsg2: '2. Validate & Process',
  seqMsg3: '3. Return Result',
  seqMsg4: '4. 200 OK',
};

export type ExcalidrawSkeleton = Record<string, unknown>;

interface Palette {
  stroke: string;
  text: string;
  muted: string;
  blueBg: string;
  blueStroke: string;
  indigoBg: string;
  indigoStroke: string;
  greenBg: string;
  greenStroke: string;
  amberBg: string;
  amberStroke: string;
  roseBg: string;
  roseStroke: string;
  slateBg: string;
  slateStroke: string;
  clusterBg: string;
  clusterStroke: string;
  badgeBg: string;
  badgeText: string;
}

function getPalette(dark: boolean): Palette {
  if (dark) {
    return {
      stroke: '#94a3b8',
      text: '#f1f5f9',
      muted: '#64748b',
      blueBg: '#1e3a5f',
      blueStroke: '#60a5fa',
      indigoBg: '#2e265a',
      indigoStroke: '#a78bfa',
      greenBg: '#14432a',
      greenStroke: '#4ade80',
      amberBg: '#4a3210',
      amberStroke: '#fbbf24',
      roseBg: '#4c1d24',
      roseStroke: '#fb7185',
      slateBg: '#1e293b',
      slateStroke: '#94a3b8',
      clusterBg: '#172033',
      clusterStroke: '#475569',
      badgeBg: '#e2e8f0',
      badgeText: '#0f172a',
    };
  }
  return {
    stroke: '#475569',
    text: '#1e293b',
    muted: '#94a3b8',
    blueBg: '#eff6ff',
    blueStroke: '#3b82f6',
    indigoBg: '#eef2ff',
    indigoStroke: '#6366f1',
    greenBg: '#ecfdf5',
    greenStroke: '#10b981',
    amberBg: '#fffbeb',
    amberStroke: '#d97706',
    roseBg: '#fff1f2',
    roseStroke: '#e11d48',
    slateBg: '#f8fafc',
    slateStroke: '#64748b',
    clusterBg: '#f8fafc',
    clusterStroke: '#94a3b8',
    badgeBg: '#334155',
    badgeText: '#ffffff',
  };
}

/** Estimate visual text width in Latin-character units (CJK/wide chars count as ~1.85). */
function measureVisualUnits(line: string): number {
  let units = 0;
  for (const ch of line) {
    const cp = ch.codePointAt(0) ?? 0;
    units += cp > 0x2e7f ? 1.85 : 1;
  }
  return units;
}

/** Clean Mermaid label text: unquote outer quotes, normalize `<br/>` tags to newlines, decode basic entities. */
export function cleanMermaidLabel(raw: string): string {
  let s = raw.trim();
  if ((s.startsWith('"') && s.endsWith('"')) || (s.startsWith("'") && s.endsWith("'"))) {
    s = s.slice(1, -1).trim();
  }
  s = s
    .replace(/<br\s*\/?>/gi, '\n')
    .replace(/&quot;/gi, '"')
    .replace(/&amp;/gi, '&')
    .replace(/&lt;/gi, '<')
    .replace(/&gt;/gi, '>')
    .replace(/#quot;/gi, '"');
  return s.trim();
}

function makeBox(
  id: string,
  type: 'rectangle' | 'diamond' | 'ellipse',
  x: number,
  y: number,
  width: number,
  height: number,
  text: string,
  strokeColor: string,
  backgroundColor: string,
  textColor: string,
  extra: Record<string, unknown> = {},
): ExcalidrawSkeleton {
  const defaultDiamondFs = measureVisualUnits(text.split('\n')[0] ?? '') > 8 ? 12 : 13;
  const fontSize = typeof extra.fontSize === 'number' ? extra.fontSize : type === 'diamond' ? defaultDiamondFs : 14;
  const verticalAlign = (extra.verticalAlign as string | undefined) ?? 'middle';
  const textAlign = (extra.textAlign as string | undefined) ?? 'center';
  const { fontSize: _fs, verticalAlign: _va, textAlign: _ta, ...rest } = extra;
  const box: ExcalidrawSkeleton = {
    id,
    type,
    x,
    y,
    width,
    height,
    strokeColor,
    backgroundColor,
    fillStyle: 'solid',
    strokeWidth: 1.5,
    roughness: 0,
    roundness: type === 'rectangle' ? { type: 3 } : null,
    ...rest,
  };
  if (text.trim().length > 0) {
    box.label = {
      text,
      fontSize,
      fontFamily: 2,
      strokeColor: textColor,
      textAlign,
      verticalAlign,
    };
  }
  return box;
}

function makeBoundArrow(
  startId: string | undefined,
  endId: string | undefined,
  absPoints: [number, number][],
  strokeColor: string,
  textColor: string,
  opts: {
    label?: string;
    strokeStyle?: 'solid' | 'dashed' | 'dotted';
    strokeWidth?: number;
    startArrowhead?: string | null;
    endArrowhead?: string | null;
    curved?: boolean;
    groupIds?: string[];
  } = {},
): ExcalidrawSkeleton {
  const pts = absPoints.length >= 2 ? absPoints : [
    [0, 0] as [number, number],
    [1, 0] as [number, number],
  ];
  const [x0, y0] = pts[0];
  const relPoints: [number, number][] = pts.map(([px, py]) => [
    Math.round((px - x0) * 10) / 10,
    Math.round((py - y0) * 10) / 10,
  ]);
  const xs = relPoints.map((pt) => pt[0]);
  const ys = relPoints.map((pt) => pt[1]);
  const width = Math.max(1, Math.max(...xs) - Math.min(...xs));
  const height = Math.max(1, Math.max(...ys) - Math.min(...ys));

  const arrow: ExcalidrawSkeleton = {
    type: 'arrow',
    x: Math.round(x0 * 10) / 10,
    y: Math.round(y0 * 10) / 10,
    width,
    height,
    points: relPoints,
    strokeColor,
    strokeWidth: opts.strokeWidth ?? 1.5,
    strokeStyle: opts.strokeStyle ?? 'solid',
    roughness: 0,
    roundness: (opts.curved ?? relPoints.length > 2) ? { type: 2 } : null,
    startArrowhead: opts.startArrowhead ?? null,
    endArrowhead: opts.endArrowhead === undefined ? 'arrow' : opts.endArrowhead,
  };
  if (startId) arrow.start = { id: startId };
  if (endId) arrow.end = { id: endId };
  if (opts.groupIds?.length) arrow.groupIds = opts.groupIds;
  if (opts.label && opts.label.trim()) {
    arrow.label = {
      text: opts.label.trim(),
      fontSize: 13,
      fontFamily: 2,
      strokeColor: textColor,
    };
  }
  return arrow;
}

/** Build clean engineering-style Excalidraw skeletons for `/flow` and `/sequence` presets. */
export function buildDiagramPresetSkeletons(
  preset: WhiteboardPreset,
  opts: DiagramThemeOpts = {},
): ExcalidrawSkeleton[] {
  if (preset === 'blank') return [];
  const lbl: DiagramPresetLabels = { ...DEFAULT_LABELS, ...opts.labels };
  const p = getPalette(Boolean(opts.dark));

  if (preset === 'flowchart') {
    const startId = 'flow-start';
    const checkId = 'flow-check';
    const yesId = 'flow-yes';
    const noId = 'flow-no';
    const doneId = 'flow-done';

    return [
      makeBox(startId, 'rectangle', 260, 40, 160, 56, lbl.flowStart, p.blueStroke, p.blueBg, p.text),
      makeBox(checkId, 'diamond', 240, 160, 200, 112, lbl.flowCondition, p.amberStroke, p.amberBg, p.text),
      makeBox(yesId, 'rectangle', 80, 336, 176, 60, lbl.flowExecute, p.greenStroke, p.greenBg, p.text),
      makeBox(noId, 'rectangle', 424, 336, 176, 60, lbl.flowError, p.roseStroke, p.roseBg, p.text),
      makeBox(doneId, 'rectangle', 260, 468, 160, 56, lbl.flowDone, p.slateStroke, p.slateBg, p.text),
      makeBoundArrow(startId, checkId, [[340, 96], [340, 160]], p.stroke, p.text),
      makeBoundArrow(checkId, yesId, [[280, 236], [168, 336]], p.greenStroke, p.text, { label: lbl.flowYes }),
      makeBoundArrow(checkId, noId, [[400, 236], [512, 336]], p.roseStroke, p.text, { label: lbl.flowNo }),
      makeBoundArrow(yesId, doneId, [[168, 396], [308, 468]], p.stroke, p.text),
      makeBoundArrow(noId, doneId, [[512, 396], [372, 468]], p.stroke, p.text),
    ];
  }

  // Sequence diagram preset: 3 participants, vertical dashed lifelines, and 4 labeled message arrows
  const actors = [
    { id: 'seq-a1', label: lbl.seqClient, bg: p.blueBg, stroke: p.blueStroke },
    { id: 'seq-a2', label: lbl.seqGateway, bg: p.indigoBg, stroke: p.indigoStroke },
    { id: 'seq-a3', label: lbl.seqService, bg: p.greenBg, stroke: p.greenStroke },
  ];
  const messages = [
    { from: 0, to: 1, label: lbl.seqMsg1, dashed: false },
    { from: 1, to: 2, label: lbl.seqMsg2, dashed: false },
    { from: 2, to: 1, label: lbl.seqMsg3, dashed: true },
    { from: 1, to: 0, label: lbl.seqMsg4, dashed: true },
  ];
  return layoutSequenceSkeletons(actors, messages, p);
}

interface SeqActor {
  id: string;
  label: string;
  bg: string;
  stroke: string;
}

interface SeqMessage {
  from: number;
  to: number;
  label: string;
  dashed: boolean;
}

function layoutSequenceSkeletons(actors: SeqActor[], messages: SeqMessage[], p: Palette): ExcalidrawSkeleton[] {
  const boxW = 156;
  const boxH = 48;
  const gapX = 248;
  const topY = 40;
  const msgStartY = topY + boxH + 46;
  const msgStepY = 66;
  const lifelineEndY = msgStartY + Math.max(1, messages.length) * msgStepY + 24;

  const out: ExcalidrawSkeleton[] = [];
  const centers: number[] = [];

  actors.forEach((a, idx) => {
    const x = 60 + idx * gapX;
    const cx = x + boxW / 2;
    centers.push(cx);
    out.push(makeBox(a.id, 'rectangle', x, topY, boxW, boxH, a.label, a.stroke, a.bg, p.text));
    out.push({
      type: 'line',
      x: cx,
      y: topY + boxH,
      width: 1,
      height: lifelineEndY - (topY + boxH),
      points: [
        [0, 0],
        [0, lifelineEndY - (topY + boxH)],
      ],
      strokeColor: p.muted,
      strokeWidth: 1.5,
      strokeStyle: 'dashed',
      roughness: 0,
    });
  });

  messages.forEach((m, idx) => {
    const y = msgStartY + idx * msgStepY;
    const x1 = centers[m.from] ?? centers[0];
    const x2 = centers[m.to] ?? centers[0];
    if (m.from === m.to) {
      out.push(
        makeBoundArrow(
          undefined,
          undefined,
          [
            [x1, y],
            [x1 + 56, y],
            [x1 + 56, y + 30],
            [x1, y + 30],
          ],
          p.stroke,
          p.text,
          { label: m.label, strokeStyle: m.dashed ? 'dashed' : 'solid', curved: true },
        ),
      );
    } else {
      out.push(
        makeBoundArrow(
          undefined,
          undefined,
          [
            [x1, y],
            [x2, y],
          ],
          p.stroke,
          p.text,
          { label: m.label, strokeStyle: m.dashed ? 'dashed' : 'solid', curved: false },
        ),
      );
    }
  });

  return out;
}

// ---------------------------------------------------------------------------
// Geometry utilities (shared by SVG extractor and tests)
// ---------------------------------------------------------------------------

function perpDistSq(pt: [number, number], a: [number, number], b: [number, number]): number {
  const dx = b[0] - a[0];
  const dy = b[1] - a[1];
  const lenSq = dx * dx + dy * dy;
  if (lenSq < 1e-6) {
    const px = pt[0] - a[0];
    const py = pt[1] - a[1];
    return px * px + py * py;
  }
  const t = Math.max(0, Math.min(1, ((pt[0] - a[0]) * dx + (pt[1] - a[1]) * dy) / lenSq));
  const projX = a[0] + t * dx;
  const projY = a[1] + t * dy;
  const px = pt[0] - projX;
  const py = pt[1] - projY;
  return px * px + py * py;
}

/** Ramer-Douglas-Peucker polyline simplification to keep routed arrows crisp & easy to edit. */
export function simplifyPolyline(pts: [number, number][], epsilon = 4): [number, number][] {
  if (pts.length <= 2) return pts.slice();
  const epsSq = epsilon * epsilon;
  let maxDistSq = 0;
  let splitIdx = 0;
  const first = pts[0];
  const last = pts[pts.length - 1];
  for (let i = 1; i < pts.length - 1; i++) {
    const dSq = perpDistSq(pts[i], first, last);
    if (dSq > maxDistSq) {
      maxDistSq = dSq;
      splitIdx = i;
    }
  }
  if (maxDistSq > epsSq) {
    const left = simplifyPolyline(pts.slice(0, splitIdx + 1), epsilon);
    const right = simplifyPolyline(pts.slice(splitIdx), epsilon);
    return left.slice(0, -1).concat(right);
  }
  return [first, last];
}

/** Drop interior waypoints that sit too close to neighbors so Excalidraw's curved spline never forms corner hooks. */
export function pruneCloseWaypoints(pts: [number, number][], minDist = 24): [number, number][] {
  if (pts.length <= 2) return pts.slice();
  const minDistSq = minDist * minDist;
  const out: [number, number][] = [pts[0]];
  for (let i = 1; i < pts.length - 1; i++) {
    const prev = out[out.length - 1];
    const cur = pts[i];
    const dx = cur[0] - prev[0];
    const dy = cur[1] - prev[1];
    if (dx * dx + dy * dy >= minDistSq) {
      out.push(cur);
    }
  }
  const last = pts[pts.length - 1];
  while (out.length > 2) {
    const prev = out[out.length - 1];
    const dx = last[0] - prev[0];
    const dy = last[1] - prev[1];
    if (dx * dx + dy * dy < minDistSq) {
      out.pop();
    } else {
      break;
    }
  }
  out.push(last);
  return out;
}

/**
 * Insert balancing anchor points on very long straight segments adjacent to bends so Excalidraw's
 * uniform Catmull-Rom curve (`roundness: { type: 2 }`) stays smooth without corner overshoot loops.
 */
export function balanceCurveSegments(pts: [number, number][], maxCornerSpan = 96): [number, number][] {
  if (pts.length <= 2) return pts.slice();
  const out: [number, number][] = [pts[0]];
  for (let i = 0; i < pts.length - 1; i++) {
    const a = pts[i];
    const b = pts[i + 1];
    const len = Math.hypot(b[0] - a[0], b[1] - a[1]);
    if (len > maxCornerSpan * 2.2) {
      const t1 = maxCornerSpan / len;
      const t2 = 1 - maxCornerSpan / len;
      out.push([a[0] + (b[0] - a[0]) * t1, a[1] + (b[1] - a[1]) * t1]);
      if (t2 - t1 > 0.08) {
        out.push([a[0] + (b[0] - a[0]) * t2, a[1] + (b[1] - a[1]) * t2]);
      }
    }
    out.push(b);
  }
  return out;
}

interface BBox {
  x: number;
  y: number;
  w: number;
  h: number;
}

function pointToBoxDist(px: number, py: number, box: BBox): number {
  const dx = px < box.x ? box.x - px : px > box.x + box.w ? px - (box.x + box.w) : 0;
  const dy = py < box.y ? box.y - py : py > box.y + box.h ? py - (box.y + box.h) : 0;
  return Math.hypot(dx, dy);
}

function pointToPolylineDist(px: number, py: number, pts: [number, number][]): number {
  if (pts.length === 0) return Infinity;
  if (pts.length === 1) return Math.hypot(px - pts[0][0], py - pts[0][1]);
  let best = Infinity;
  for (let i = 0; i < pts.length - 1; i++) {
    const d = Math.sqrt(perpDistSq([px, py], pts[i], pts[i + 1]));
    if (d < best) best = d;
  }
  return best;
}

/** Match Mermaid edge data-id (`L_A_B_0`, `id_User_Session_1`) against known node keys (longest match first). */
export function matchEdgeEndpointIds(rawId: string, nodeKeys: string[]): [string, string] | null {
  if (!rawId || nodeKeys.length === 0) return null;
  // Strip render prefix like `yiDiagram1-L_A_B_0` -> `L_A_B_0`
  const trimmed = rawId.replace(/^.*?(?=(?:L_|id_))/, '');
  const m = /^(?:L|id)_(.+)_\d+$/.exec(trimmed);
  if (!m) return null;
  const middle = m[1];
  const sorted = nodeKeys.slice().sort((a, b) => b.length - a.length);
  for (const from of sorted) {
    if (!middle.startsWith(`${from}_`)) continue;
    const rest = middle.slice(from.length + 1);
    if (nodeKeys.includes(rest)) {
      return [from, rest];
    }
  }
  return null;
}

/** Extract Mermaid logical node key from SVG node id (e.g. `yiDiagram1-flowchart-A-0` -> `A`). */
export function extractMermaidNodeKey(rawId: string): string {
  const m = /(?:flowchart|state|classId|entity)-(.+)-\d+$/.exec(rawId);
  if (m) return m[1];
  return rawId;
}

// ---------------------------------------------------------------------------
// Tier 1: SVG-driven 1:1 layout-faithful Mermaid -> Excalidraw converter
// ---------------------------------------------------------------------------

interface SvgCoordHelper {
  vbX: number;
  vbY: number;
  scale: number;
  pad: number;
  toCanvasPoint: (pt: [number, number]) => [number, number];
  toCanvasBox: (b: BBox) => BBox;
  transformPoint: (el: SVGGraphicsElement, x: number, y: number) => [number, number];
  elementBBox: (el: SVGGraphicsElement) => BBox | null;
  samplePath: (path: SVGPathElement) => [number, number][];
}

function createSvgCoordHelper(svgEl: SVGSVGElement, scale: number, pad = 40): SvgCoordHelper {
  const vbAttr = svgEl.getAttribute('viewBox')?.split(/[\s,]+/).map(Number);
  const vbX = vbAttr && vbAttr.length === 4 && Number.isFinite(vbAttr[0]) ? vbAttr[0] : 0;
  const vbY = vbAttr && vbAttr.length === 4 && Number.isFinite(vbAttr[1]) ? vbAttr[1] : 0;

  const rootCtm = svgEl.getScreenCTM();
  const invRoot = rootCtm ? rootCtm.inverse() : null;

  const transformMatrix = (el: SVGGraphicsElement): DOMMatrix | null => {
    try {
      const ctm = el.getScreenCTM();
      if (!ctm || !invRoot) return null;
      return invRoot.multiply(ctm);
    } catch {
      return null;
    }
  };

  const transformPoint = (el: SVGGraphicsElement, x: number, y: number): [number, number] => {
    const m = transformMatrix(el);
    if (!m) return [x, y];
    const pt = new DOMPoint(x, y).matrixTransform(m);
    return [pt.x, pt.y];
  };

  const elementBBox = (el: SVGGraphicsElement): BBox | null => {
    try {
      const b = el.getBBox();
      if (!Number.isFinite(b.x) || !Number.isFinite(b.y) || !Number.isFinite(b.width) || !Number.isFinite(b.height)) {
        return null;
      }
      const m = transformMatrix(el);
      if (!m) return { x: b.x, y: b.y, w: b.width, h: b.height };
      const corners = [
        new DOMPoint(b.x, b.y).matrixTransform(m),
        new DOMPoint(b.x + b.width, b.y).matrixTransform(m),
        new DOMPoint(b.x, b.y + b.height).matrixTransform(m),
        new DOMPoint(b.x + b.width, b.y + b.height).matrixTransform(m),
      ];
      const xs = corners.map((c) => c.x);
      const ys = corners.map((c) => c.y);
      const minX = Math.min(...xs);
      const maxX = Math.max(...xs);
      const minY = Math.min(...ys);
      const maxY = Math.max(...ys);
      return { x: minX, y: minY, w: maxX - minX, h: maxY - minY };
    } catch {
      return null;
    }
  };

  const samplePath = (path: SVGPathElement): [number, number][] => {
    const m = transformMatrix(path);
    const xform = (x: number, y: number): [number, number] => {
      if (!m) return [x, y];
      const pt = new DOMPoint(x, y).matrixTransform(m);
      return [pt.x, pt.y];
    };
    try {
      const len = path.getTotalLength();
      if (Number.isFinite(len) && len > 0.5) {
        const steps = Math.max(2, Math.min(72, Math.ceil(len / 18)));
        const pts: [number, number][] = [];
        for (let i = 0; i <= steps; i++) {
          const p = path.getPointAtLength((len * i) / steps);
          pts.push(xform(p.x, p.y));
        }
        return pts;
      }
    } catch {
      // Fall through to attribute parsing
    }
    const d = path.getAttribute('d') ?? '';
    const nums = d.match(/-?\d*\.?\d+/g)?.map(Number) ?? [];
    if (nums.length >= 4) {
      return [xform(nums[0], nums[1]), xform(nums[nums.length - 2], nums[nums.length - 1])];
    }
    return [];
  };

  const toCanvasPoint = ([x, y]: [number, number]): [number, number] => [
    Math.round(((x - vbX) * scale + pad) * 10) / 10,
    Math.round(((y - vbY) * scale + pad) * 10) / 10,
  ];

  const toCanvasBox = (b: BBox): BBox => ({
    x: Math.round(((b.x - vbX) * scale + pad) * 10) / 10,
    y: Math.round(((b.y - vbY) * scale + pad) * 10) / 10,
    w: Math.round(b.w * scale * 10) / 10,
    h: Math.round(b.h * scale * 10) / 10,
  });

  return { vbX, vbY, scale, pad, toCanvasPoint, toCanvasBox, transformPoint, elementBBox, samplePath };
}

/** Extract clean multi-line text from a Mermaid `htmlLabels: false` SVG container without duplicating tspans. */
function extractSvgText(container: Element): string {
  const lines: string[] = [];
  for (const textEl of Array.from(container.querySelectorAll('text'))) {
    const rowTspans = Array.from(textEl.querySelectorAll('tspan.row'));
    if (rowTspans.length > 0) {
      for (const row of rowTspans) {
        const s = (row.textContent ?? '').trim();
        if (s) lines.push(s);
      }
      continue;
    }
    const directTspans = Array.from(textEl.querySelectorAll(':scope > tspan'));
    if (directTspans.length > 0) {
      const parts = directTspans.map((ts) => (ts.textContent ?? '').trim()).filter(Boolean);
      if (parts.length > 0) {
        lines.push(parts.join('\n'));
        continue;
      }
    }
    const s = (textEl.textContent ?? '').trim();
    if (s) lines.push(s);
  }
  return lines.join('\n');
}

/** Choose a readable dark/light text color for a custom background fill based on WCAG relative luminance. */
export function pickContrastTextColor(bgColor: string, fallback: string): string {
  const raw = bgColor.trim().toLowerCase();
  let r: number | null = null;
  let g: number | null = null;
  let b: number | null = null;

  const hex3 = /^#([0-9a-f])([0-9a-f])([0-9a-f])$/.exec(raw);
  const hex6 = !hex3 ? /^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})(?:[0-9a-f]{2})?$/.exec(raw) : null;
  const rgbm = !hex3 && !hex6 ? /^rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)/.exec(raw) : null;
  if (hex3) {
    r = parseInt(hex3[1] + hex3[1], 16);
    g = parseInt(hex3[2] + hex3[2], 16);
    b = parseInt(hex3[3] + hex3[3], 16);
  } else if (hex6) {
    r = parseInt(hex6[1], 16);
    g = parseInt(hex6[2], 16);
    b = parseInt(hex6[3], 16);
  } else if (rgbm) {
    r = Math.max(0, Math.min(255, Number(rgbm[1])));
    g = Math.max(0, Math.min(255, Number(rgbm[2])));
    b = Math.max(0, Math.min(255, Number(rgbm[3])));
  }
  if (r === null || g === null || b === null || !Number.isFinite(r) || !Number.isFinite(g) || !Number.isFinite(b)) {
    return fallback;
  }
  const lin = (c: number) => {
    const s = c / 255;
    return s <= 0.03928 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
  };
  const luminance = 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
  return luminance > 0.35 ? '#0f172a' : '#f8fafc';
}

function isMermaidDefaultColor(raw: string): boolean {
  const c = raw.trim().toLowerCase().replace(/\s+/g, '');
  if (!c || c === 'none' || c === 'transparent') return true;
  return (
    c === '#ececff' ||
    c === 'rgb(236,236,255)' ||
    c === '#9370db' ||
    c === 'rgb(147,112,219)' ||
    c === '#1f2020' ||
    c === 'rgb(31,32,32)' ||
    c === '#ccc' ||
    c === '#cccccc' ||
    c === 'rgb(204,204,204)' ||
    c === '#ffffde' ||
    c === 'rgb(255,255,222)' ||
    c === '#aaaa33' ||
    c === 'rgb(170,170,51)'
  );
}

function isDiamondPolygon(poly: SVGPolygonElement): boolean {
  const ptsAttr = (poly.getAttribute('points') ?? '').trim();
  const nums = ptsAttr.match(/-?\d*\.?\d+/g)?.map(Number) ?? [];
  if (nums.length !== 8) return false;
  const pts: [number, number][] = [
    [nums[0], nums[1]],
    [nums[2], nums[3]],
    [nums[4], nums[5]],
    [nums[6], nums[7]],
  ];
  // A diamond's opposite vertices align horizontally and vertically around the centroid
  const xs = pts.map((p) => p[0]);
  const ys = pts.map((p) => p[1]);
  const cx = (Math.min(...xs) + Math.max(...xs)) / 2;
  const cy = (Math.min(...ys) + Math.max(...ys)) / 2;
  const rx = (Math.max(...xs) - Math.min(...xs)) / 2;
  const ry = (Math.max(...ys) - Math.min(...ys)) / 2;
  if (rx < 1 || ry < 1) return false;
  return pts.every(([x, y]) => {
    const nx = Math.abs(x - cx) / rx;
    const ny = Math.abs(y - cy) / ry;
    return Math.abs(nx + ny - 1) < 0.18;
  });
}

function detectNodeShape(nodeG: Element): {
  shape: 'rectangle' | 'diamond' | 'ellipse';
  shapeEl: SVGGraphicsElement | null;
  isStateMarker: boolean;
} {
  const primary =
    (nodeG.querySelector(
      'polygon.label-container, circle.label-container, ellipse.label-container, rect.label-container, path.label-container, circle.state-start',
    ) as SVGGraphicsElement | null) ??
    (Array.from(nodeG.querySelectorAll('polygon, circle, ellipse, rect, path')).find((el) => {
      if (el.classList.contains('background')) return false;
      const g = el as SVGGraphicsElement;
      try {
        const b = g.getBBox();
        return b.width > 1 || b.height > 1;
      } catch {
        return false;
      }
    }) as SVGGraphicsElement | undefined) ??
    null;

  if (!primary) return { shape: 'rectangle', shapeEl: null, isStateMarker: false };
  const tag = primary.tagName.toLowerCase();
  if (tag === 'polygon' && isDiamondPolygon(primary as SVGPolygonElement)) {
    return { shape: 'diamond', shapeEl: primary, isStateMarker: false };
  }
  if (tag === 'circle' || tag === 'ellipse') {
    const isStateMarker =
      primary.classList.contains('state-start') ||
      /root_(?:start|end)/i.test(nodeG.id);
    return { shape: 'ellipse', shapeEl: primary, isStateMarker };
  }
  if (/root_(?:start|end)/i.test(nodeG.id)) {
    return { shape: 'ellipse', shapeEl: primary, isStateMarker: true };
  }
  return { shape: 'rectangle', shapeEl: primary, isStateMarker: false };
}

function extractGraphSvgSkeletons(svgEl: SVGSVGElement, p: Palette): ExcalidrawSkeleton[] {
  const coord = createSvgCoordHelper(svgEl, 1.2, 40);
  const out: ExcalidrawSkeleton[] = [];

  // 1. Subgraphs / clusters (bottom z-order)
  const clusterEls = Array.from(svgEl.querySelectorAll('g.cluster'));
  clusterEls.forEach((g, idx) => {
    const rectEl = (g.querySelector(':scope > rect') as SVGGraphicsElement | null) ?? (g as SVGGraphicsElement);
    const svgBox = coord.elementBBox(rectEl);
    if (!svgBox || svgBox.w < 4 || svgBox.h < 4) return;
    const box = coord.toCanvasBox(svgBox);
    const label = extractSvgText(g);
    out.push(
      makeBox(
        `ms-cluster-${idx}`,
        'rectangle',
        box.x,
        box.y,
        box.w,
        box.h,
        label,
        p.clusterStroke,
        p.clusterBg,
        p.muted,
        {
          strokeStyle: 'dashed',
          strokeWidth: 1.5,
          opacity: 88,
          fontSize: 13,
          verticalAlign: 'top',
          textAlign: 'center',
        },
      ),
    );
  });

  // 2. Collect nodes with exact SVG bboxes
  interface ExtractedNode {
    exId: string;
    key: string;
    shape: 'rectangle' | 'diamond' | 'ellipse';
    isStateMarker: boolean;
    svgBox: BBox;
    canvasBox: BBox;
    label: string;
    customFill?: string;
    customStroke?: string;
    customTextColor?: string;
  }

  const nodeEls = Array.from(svgEl.querySelectorAll('g.node'));
  const extractedNodes: ExtractedNode[] = [];
  const usedKeys = new Set<string>();

  nodeEls.forEach((g, idx) => {
    const { shape, shapeEl, isStateMarker } = detectNodeShape(g);
    const svgBox = coord.elementBBox(shapeEl ?? (g as SVGGraphicsElement));
    if (!svgBox || (svgBox.w < 1 && svgBox.h < 1)) return;
    const baseKey = extractMermaidNodeKey(g.id || `n${idx}`);
    let key = baseKey;
    if (usedKeys.has(key)) key = `${baseKey}_${idx}`;
    usedKeys.add(key);

    const label = isStateMarker ? '' : extractSvgText(g);
    let canvasBox = coord.toCanvasBox(svgBox);

    // Keep Mermaid's diamond centered while giving enough horizontal width for single-line CJK labels
    if (shape === 'diamond' && label) {
      const lines = label.split('\n');
      const maxUnits = Math.max(...lines.map(measureVisualUnits), 2);
      const minW = Math.ceil(maxUnits * 11.2 + 44);
      const minH = Math.ceil(lines.length * 24 + 64);
      if (canvasBox.w < minW || canvasBox.h < minH) {
        const newW = Math.max(canvasBox.w, minW);
        const newH = Math.max(canvasBox.h, minH);
        const cx = canvasBox.x + canvasBox.w / 2;
        const cy = canvasBox.y + canvasBox.h / 2;
        canvasBox = {
          x: Math.round((cx - newW / 2) * 10) / 10,
          y: Math.round((cy - newH / 2) * 10) / 10,
          w: Math.round(newW * 10) / 10,
          h: Math.round(newH * 10) / 10,
        };
      }
    } else if (!isStateMarker && label) {
      // Ensure non-empty text boxes have comfortable minimum width/height in Excalidraw
      const lines = label.split('\n');
      const maxUnits = Math.max(...lines.map(measureVisualUnits), 1);
      const minW = Math.ceil(maxUnits * 8.4 + 28);
      const minH = Math.ceil(lines.length * 20 + 20);
      if (canvasBox.w < minW || canvasBox.h < minH) {
        const newW = Math.max(canvasBox.w, minW);
        const newH = Math.max(canvasBox.h, minH);
        const cx = canvasBox.x + canvasBox.w / 2;
        const cy = canvasBox.y + canvasBox.h / 2;
        canvasBox = {
          x: Math.round((cx - newW / 2) * 10) / 10,
          y: Math.round((cy - newH / 2) * 10) / 10,
          w: Math.round(newW * 10) / 10,
          h: Math.round(newH * 10) / 10,
        };
      }
    }

    const inlineFill = shapeEl?.style?.fill ?? '';
    const inlineStroke = shapeEl?.style?.stroke ?? '';
    const textEl = g.querySelector('text') as SVGElement | null;
    const labelGroup = g.querySelector('g.label') as SVGElement | null;
    const inlineTextColor =
      (textEl?.style?.fill || textEl?.style?.color || labelGroup?.style?.color || labelGroup?.style?.fill || '').trim();
    extractedNodes.push({
      exId: `ms-n-${idx}`,
      key,
      shape,
      isStateMarker,
      svgBox,
      canvasBox,
      label,
      customFill: !isMermaidDefaultColor(inlineFill) ? inlineFill : undefined,
      customStroke: !isMermaidDefaultColor(inlineStroke) ? inlineStroke : undefined,
      customTextColor:
        inlineTextColor && inlineTextColor !== 'none' && inlineTextColor !== 'transparent'
          ? inlineTextColor
          : undefined,
    });
  });

  if (extractedNodes.length === 0) return [];

  const nodeByKey = new Map(extractedNodes.map((n) => [n.key, n]));
  const nodeKeys = extractedNodes.map((n) => n.key);

  // 3. Collect edges + resolve endpoints and edge labels BEFORE finalizing node colors (for in/out degree)
  const edgeEls = Array.from(
    svgEl.querySelectorAll('path.flowchart-link, path.transition, path.relation, path.relationshipLine'),
  ) as SVGPathElement[];
  const edgeLabelEls = Array.from(svgEl.querySelectorAll('g.edgeLabel'));

  const parsedLabels = edgeLabelEls.map((g) => ({
    text: extractSvgText(g),
    bbox: coord.elementBBox(g as SVGGraphicsElement),
  }));

  interface ExtractedEdge {
    svgPts: [number, number][];
    fromNode?: ExtractedNode;
    toNode?: ExtractedNode;
    label?: string;
    strokeStyle: 'solid' | 'dashed' | 'dotted';
    strokeWidth: number;
    startArrowhead: string | null;
    endArrowhead: string | null;
  }

  const findNearestNode = (pt: [number, number]): ExtractedNode | undefined => {
    let best: ExtractedNode | undefined;
    let bestDist = 36;
    for (const n of extractedNodes) {
      const d = pointToBoxDist(pt[0], pt[1], n.svgBox);
      if (d < bestDist) {
        bestDist = d;
        best = n;
      }
    }
    return best;
  };

  const inDeg = new Map<string, number>();
  const outDeg = new Map<string, number>();
  const extractedEdges: ExtractedEdge[] = [];

  const directIndexLabels = parsedLabels.length === edgeEls.length;
  const usedLabelIdx = new Set<number>();

  edgeEls.forEach((path, idx) => {
    const rawPts = coord.samplePath(path);
    if (rawPts.length < 2) return;
    const svgPts = balanceCurveSegments(pruneCloseWaypoints(simplifyPolyline(rawPts, 5.5), 24), 80);

    const dataId = path.getAttribute('data-id') || path.id || '';
    const matched = matchEdgeEndpointIds(dataId, nodeKeys);
    const fromNode = (matched ? nodeByKey.get(matched[0]) : undefined) ?? findNearestNode(svgPts[0]);
    const toNode = (matched ? nodeByKey.get(matched[1]) : undefined) ?? findNearestNode(svgPts[svgPts.length - 1]);

    if (fromNode && toNode && fromNode.exId !== toNode.exId) {
      outDeg.set(fromNode.exId, (outDeg.get(fromNode.exId) ?? 0) + 1);
      inDeg.set(toNode.exId, (inDeg.get(toNode.exId) ?? 0) + 1);
    }

    let label: string | undefined;
    if (directIndexLabels) {
      const t = parsedLabels[idx]?.text;
      if (t) {
        label = t;
        usedLabelIdx.add(idx);
      }
    }

    const cls = path.getAttribute('class') ?? '';
    const dashAttr = path.getAttribute('stroke-dasharray') ?? path.style?.strokeDasharray ?? '';
    const strokeStyle: 'solid' | 'dashed' | 'dotted' = /edge-pattern-dotted/.test(cls)
      ? 'dotted'
      : /edge-pattern-dashed/.test(cls) || (dashAttr && dashAttr !== 'none')
        ? 'dashed'
        : 'solid';
    const strokeWidth = /edge-thickness-thick/.test(cls) ? 2.5 : 1.5;

    const mStart = path.getAttribute('marker-start') ?? '';
    const mEnd = path.getAttribute('marker-end') ?? '';
    const startArrowhead = mStart ? (/circle/i.test(mStart) ? 'dot' : /cross/i.test(mStart) ? 'bar' : 'arrow') : null;
    const endArrowhead = mEnd ? (/circle/i.test(mEnd) ? 'dot' : /cross/i.test(mEnd) ? 'bar' : 'arrow') : null;

    extractedEdges.push({
      svgPts,
      fromNode,
      toNode,
      label,
      strokeStyle,
      strokeWidth,
      startArrowhead,
      endArrowhead,
    });
  });

  // Fallback geometric label pairing when edgeLabels count differs from edge count
  if (!directIndexLabels && extractedEdges.length > 0) {
    parsedLabels.forEach((lbl, lIdx) => {
      if (usedLabelIdx.has(lIdx) || !lbl.text || !lbl.bbox) return;
      const cx = lbl.bbox.x + lbl.bbox.w / 2;
      const cy = lbl.bbox.y + lbl.bbox.h / 2;
      let bestIdx = -1;
      let bestDist = 80;
      extractedEdges.forEach((e, eIdx) => {
        if (e.label) return;
        const d = pointToPolylineDist(cx, cy, e.svgPts);
        if (d < bestDist) {
          bestDist = d;
          bestIdx = eIdx;
        }
      });
      if (bestIdx >= 0) {
        extractedEdges[bestIdx].label = lbl.text;
      }
    });
  }

  // 4. Emit node skeletons
  for (const n of extractedNodes) {
    if (n.isStateMarker) {
      out.push(
        makeBox(
          n.exId,
          'ellipse',
          n.canvasBox.x,
          n.canvasBox.y,
          Math.max(18, n.canvasBox.w),
          Math.max(18, n.canvasBox.h),
          '',
          p.stroke,
          p.stroke,
          p.text,
        ),
      );
      continue;
    }

    const degIn = inDeg.get(n.exId) ?? 0;
    const degOut = outDeg.get(n.exId) ?? 0;
    const [defaultBg, defaultStroke] =
      n.shape === 'diamond'
        ? [p.amberBg, p.amberStroke]
        : degIn === 0 && degOut > 0
          ? [p.blueBg, p.blueStroke]
          : degOut === 0 && degIn > 0
            ? [p.greenBg, p.greenStroke]
            : [p.indigoBg, p.indigoStroke];

    const textColor =
      n.customTextColor ?? (n.customFill ? pickContrastTextColor(n.customFill, p.text) : p.text);

    out.push(
      makeBox(
        n.exId,
        n.shape,
        n.canvasBox.x,
        n.canvasBox.y,
        n.canvasBox.w,
        n.canvasBox.h,
        n.label,
        n.customStroke ?? defaultStroke,
        n.customFill ?? defaultBg,
        textColor,
      ),
    );
  }

  // 5. Emit bound routed arrows
  for (const e of extractedEdges) {
    const canvasPts = e.svgPts.map((pt) => coord.toCanvasPoint(pt));
    const isSelfLoop = Boolean(e.fromNode && e.toNode && e.fromNode.exId === e.toNode.exId);
    out.push(
      makeBoundArrow(
        isSelfLoop ? undefined : e.fromNode?.exId,
        isSelfLoop ? undefined : e.toNode?.exId,
        canvasPts,
        p.stroke,
        p.text,
        {
          label: e.label,
          strokeStyle: e.strokeStyle,
          strokeWidth: e.strokeWidth,
          startArrowhead: e.startArrowhead,
          endArrowhead: e.endArrowhead,
          curved: canvasPts.length > 2,
        },
      ),
    );
  }

  return out;
}

function makeTextSkeleton(
  text: string,
  x: number,
  y: number,
  color: string,
  opts: { fontSize?: number; textAlign?: 'left' | 'center' | 'right'; groupIds?: string[]; width?: number; height?: number } = {},
): ExcalidrawSkeleton {
  const sk: ExcalidrawSkeleton = {
    type: 'text',
    x: Math.round(x * 10) / 10,
    y: Math.round(y * 10) / 10,
    text,
    fontSize: opts.fontSize ?? 14,
    fontFamily: 2,
    strokeColor: color,
    textAlign: opts.textAlign ?? 'center',
    verticalAlign: 'middle',
  };
  if (opts.width !== undefined) sk.width = opts.width;
  if (opts.height !== undefined) sk.height = opts.height;
  if (opts.groupIds?.length) sk.groupIds = opts.groupIds;
  return sk;
}

function extractSequenceSvgSkeletons(svgEl: SVGSVGElement, p: Palette): ExcalidrawSkeleton[] {
  const coord = createSvgCoordHelper(svgEl, 1.15, 40);
  const out: ExcalidrawSkeleton[] = [];

  const swatches: [string, string][] = [
    [p.blueBg, p.blueStroke],
    [p.indigoBg, p.indigoStroke],
    [p.greenBg, p.greenStroke],
    [p.amberBg, p.amberStroke],
    [p.roseBg, p.roseStroke],
  ];
  const actorColor = new Map<string, [string, string]>();
  const getActorSwatch = (name: string): [string, string] => {
    const existing = actorColor.get(name);
    if (existing) return existing;
    const sw = swatches[actorColor.size % swatches.length];
    actorColor.set(name, sw);
    return sw;
  };

  // Layer 1 (back): background `rect.rect` highlight regions & control-structure (`alt`/`else`/`opt`/`loop`) frames
  for (const bgRect of Array.from(svgEl.querySelectorAll('rect.rect')) as SVGRectElement[]) {
    const b = coord.elementBBox(bgRect);
    if (!b || b.w < 4 || b.h < 4) continue;
    const c = coord.toCanvasBox(b);
    const fill = bgRect.getAttribute('fill') ?? bgRect.style?.fill ?? '';
    out.push({
      type: 'rectangle',
      x: c.x,
      y: c.y,
      width: c.w,
      height: c.h,
      strokeColor: 'transparent',
      backgroundColor: !isMermaidDefaultColor(fill) ? fill : p.clusterBg,
      fillStyle: 'solid',
      strokeWidth: 1,
      roughness: 0,
      opacity: 45,
    });
  }

  const loopGroups = Array.from(svgEl.querySelectorAll('g')).filter(
    (g) => g.querySelector(':scope > line.loopLine') !== null,
  );
  loopGroups.forEach((g, idx) => {
    const lines = Array.from(g.querySelectorAll(':scope > line.loopLine')) as SVGLineElement[];
    let minX = Infinity;
    let minY = Infinity;
    let maxX = -Infinity;
    let maxY = -Infinity;
    const horizDividers: { x1: number; y: number; x2: number }[] = [];

    for (const ln of lines) {
      const b = coord.elementBBox(ln);
      if (!b) continue;
      minX = Math.min(minX, b.x);
      minY = Math.min(minY, b.y);
      maxX = Math.max(maxX, b.x + b.w);
      maxY = Math.max(maxY, b.y + b.h);
    }
    if (!Number.isFinite(minX) || maxX - minX < 4 || maxY - minY < 4) return;

    for (const ln of lines) {
      const b = coord.elementBBox(ln);
      if (!b) continue;
      const isHorizontal = b.h <= 2 && b.w > 10;
      const isInterior = b.y > minY + 6 && b.y < maxY - 6;
      if (isHorizontal && isInterior) {
        horizDividers.push({ x1: b.x, y: b.y, x2: b.x + b.w });
      }
    }

    const frameBox = coord.toCanvasBox({ x: minX, y: minY, w: maxX - minX, h: maxY - minY });
    out.push({
      id: `ms-loop-${idx}`,
      type: 'rectangle',
      x: frameBox.x,
      y: frameBox.y,
      width: frameBox.w,
      height: frameBox.h,
      strokeColor: p.indigoStroke,
      backgroundColor: p.clusterBg,
      fillStyle: 'solid',
      strokeWidth: 1.5,
      strokeStyle: 'dashed',
      roughness: 0,
      opacity: 65,
      roundness: { type: 3 },
    });

    for (const d of horizDividers) {
      const [x1, y1] = coord.toCanvasPoint([d.x1, d.y]);
      const [x2, y2] = coord.toCanvasPoint([d.x2, d.y]);
      out.push({
        type: 'line',
        x: x1,
        y: y1,
        width: Math.max(1, Math.abs(x2 - x1)),
        height: 1,
        points: [
          [0, 0],
          [Math.round((x2 - x1) * 10) / 10, Math.round((y2 - y1) * 10) / 10],
        ],
        strokeColor: p.indigoStroke,
        strokeWidth: 1.5,
        strokeStyle: 'dashed',
        roughness: 0,
      });
    }

    const labelBox = g.querySelector(':scope > polygon.labelBox') as SVGGraphicsElement | null;
    const labelText = g.querySelector(':scope > text.labelText');
    if (labelBox) {
      const lb = coord.elementBBox(labelBox);
      if (lb && lb.w > 4 && lb.h > 4) {
        const c = coord.toCanvasBox(lb);
        out.push(
          makeBox(
            `ms-loop-badge-${idx}`,
            'rectangle',
            c.x,
            c.y,
            Math.max(c.w, 46),
            Math.max(c.h, 24),
            (labelText?.textContent ?? '').trim(),
            p.indigoStroke,
            p.indigoBg,
            p.text,
            { fontSize: 12 },
          ),
        );
      }
    }

    for (const txt of Array.from(g.querySelectorAll(':scope > text.loopText, :scope > text.sectionTitle'))) {
      const s = (txt.textContent ?? '').trim();
      const tb = coord.elementBBox(txt as SVGGraphicsElement);
      if (!s || !tb) continue;
      const c = coord.toCanvasBox(tb);
      out.push(makeTextSkeleton(s, c.x + c.w / 2, c.y + c.h / 2, p.text, { fontSize: 13, textAlign: 'center' }));
    }
  });

  // Layer 2: Vertical dashed lifelines & activation bars
  for (const ln of Array.from(svgEl.querySelectorAll('line.actor-line')) as SVGLineElement[]) {
    const b = coord.elementBBox(ln);
    if (!b) continue;
    const [x1, y1] = coord.toCanvasPoint([b.x, b.y]);
    const [x2, y2] = coord.toCanvasPoint([b.x + b.w, b.y + b.h]);
    out.push({
      type: 'line',
      x: x1,
      y: y1,
      width: Math.max(1, Math.abs(x2 - x1)),
      height: Math.max(1, Math.abs(y2 - y1)),
      points: [
        [0, 0],
        [Math.round((x2 - x1) * 10) / 10, Math.round((y2 - y1) * 10) / 10],
      ],
      strokeColor: p.muted,
      strokeWidth: 1.5,
      strokeStyle: 'dashed',
      roughness: 0,
    });
  }

  for (const act of Array.from(svgEl.querySelectorAll('rect[class*="activation"]')) as SVGRectElement[]) {
    const b = coord.elementBBox(act);
    if (!b || b.w < 2 || b.h < 2) continue;
    const c = coord.toCanvasBox(b);
    out.push({
      type: 'rectangle',
      x: c.x,
      y: c.y,
      width: c.w,
      height: c.h,
      strokeColor: p.indigoStroke,
      backgroundColor: p.indigoBg,
      fillStyle: 'solid',
      strokeWidth: 1.5,
      roughness: 0,
    });
  }

  // Layer 3: Participant boxes (`rect.actor-top`, `rect.actor-bottom`) & stick-figure `g.actor-man`
  const actorRects = Array.from(svgEl.querySelectorAll('rect.actor')) as SVGRectElement[];
  actorRects.forEach((rect, idx) => {
    const b = coord.elementBBox(rect);
    if (!b || b.w < 4 || b.h < 4) return;
    const c = coord.toCanvasBox(b);
    const parent = rect.parentElement;
    const textEl = parent?.querySelector('text.actor');
    const label = (textEl ? extractSvgText(parent!) : '') || rect.getAttribute('name') || '';
    const key = rect.getAttribute('name') || label || `actor-${idx}`;
    const [bg, stroke] = getActorSwatch(key);
    out.push(makeBox(`ms-actor-${idx}`, 'rectangle', c.x, c.y, c.w, c.h, label, stroke, bg, p.text, { fontSize: 14 }));
  });

  const actorManGroups = Array.from(svgEl.querySelectorAll('g.actor-man'));
  actorManGroups.forEach((g, idx) => {
    const key = g.getAttribute('name') || `man-${idx}`;
    const [bg, stroke] = getActorSwatch(key);
    const groupId = `ms-actorman-${idx}`;

    const circle = g.querySelector('circle') as SVGGraphicsElement | null;
    if (circle) {
      const cb = coord.elementBBox(circle);
      if (cb && cb.w > 2) {
        const c = coord.toCanvasBox(cb);
        out.push(
          makeBox(`ms-man-head-${idx}`, 'ellipse', c.x, c.y, c.w, c.h, '', stroke, bg, p.text, {
            groupIds: [groupId],
          }),
        );
      }
    }
    for (const ln of Array.from(g.querySelectorAll('line')) as SVGLineElement[]) {
      const x1Attr = Number(ln.getAttribute('x1'));
      const y1Attr = Number(ln.getAttribute('y1'));
      const x2Attr = Number(ln.getAttribute('x2'));
      const y2Attr = Number(ln.getAttribute('y2'));
      if (![x1Attr, y1Attr, x2Attr, y2Attr].every(Number.isFinite)) continue;
      const [x1, y1] = coord.toCanvasPoint(coord.transformPoint(ln, x1Attr, y1Attr));
      const [x2, y2] = coord.toCanvasPoint(coord.transformPoint(ln, x2Attr, y2Attr));
      out.push({
        type: 'line',
        x: x1,
        y: y1,
        width: Math.max(1, Math.abs(x2 - x1)),
        height: Math.max(1, Math.abs(y2 - y1)),
        points: [
          [0, 0],
          [Math.round((x2 - x1) * 10) / 10, Math.round((y2 - y1) * 10) / 10],
        ],
        strokeColor: stroke,
        strokeWidth: 1.5,
        roughness: 0,
        groupIds: [groupId],
      });
    }
    const labelEl = g.querySelector('text.actor') as SVGGraphicsElement | null;
    if (labelEl) {
      const label = (labelEl.textContent ?? '').trim();
      const tb = coord.elementBBox(labelEl);
      if (label && tb) {
        const c = coord.toCanvasBox(tb);
        out.push(makeTextSkeleton(label, c.x + c.w / 2, c.y + c.h / 2, p.text, { fontSize: 14, groupIds: [groupId] }));
      }
    }
  });

  // Layer 4: Note boxes (`rect.note` + sibling `text.noteText`)
  const noteRects = Array.from(svgEl.querySelectorAll('rect.note')) as SVGRectElement[];
  noteRects.forEach((rect, idx) => {
    const b = coord.elementBBox(rect);
    if (!b || b.w < 4 || b.h < 4) return;
    const c = coord.toCanvasBox(b);
    const parent = rect.parentElement;
    const label = parent ? extractSvgText(parent) : '';
    out.push(makeBox(`ms-note-${idx}`, 'rectangle', c.x, c.y, c.w, c.h, label, p.amberStroke, p.amberBg, p.text, { fontSize: 13 }));
  });

  // Layer 5 (front): Messages (`messageText` + `messageLine0/1` + optional `sequenceNumber`), grouped per message
  const msgNodes = Array.from(
    svgEl.querySelectorAll('text.messageText, line.messageLine0, line.messageLine1, path.messageLine0, path.messageLine1, text.sequenceNumber'),
  );
  let pendingTexts: { text: string; box: BBox }[] = [];
  let lastMsgGroupId: string | null = null;
  let msgCount = 0;

  for (const el of msgNodes) {
    const cls = el.getAttribute('class') ?? '';
    if (cls.includes('messageText')) {
      const s = (el.textContent ?? '').trim();
      const b = coord.elementBBox(el as SVGGraphicsElement);
      if (s && b) {
        pendingTexts.push({ text: s, box: coord.toCanvasBox(b) });
      }
      continue;
    }

    if (cls.includes('sequenceNumber')) {
      const num = (el.textContent ?? '').trim();
      const b = coord.elementBBox(el as SVGGraphicsElement);
      if (num && b) {
        const c = coord.toCanvasBox(b);
        const size = num.length >= 2 ? 26 : 22;
        const cx = c.x + c.w / 2;
        const cy = c.y + c.h / 2;
        const badgeGroups = lastMsgGroupId ? [lastMsgGroupId] : undefined;
        // Emit unbound circle + centered text so Excalidraw never stretches small badges vertically
        out.push(
          makeBox(
            `ms-seqnum-${msgCount}-${num}`,
            'ellipse',
            cx - size / 2,
            cy - size / 2,
            size,
            size,
            '',
            p.badgeBg,
            p.badgeBg,
            p.badgeText,
            { groupIds: badgeGroups },
          ),
        );
        out.push(
          makeTextSkeleton(num, cx, cy, p.badgeText, {
            fontSize: 12,
            textAlign: 'center',
            groupIds: badgeGroups,
          }),
        );
      }
      continue;
    }

    // Message arrow (`line.messageLine0/1` or `path.messageLine0/1`)
    const groupId = `ms-msg-${++msgCount}`;
    lastMsgGroupId = groupId;
    const dashed = cls.includes('messageLine1');
    const mEnd = el.getAttribute('marker-end') ?? '';
    const endArrowhead = /cross/i.test(mEnd) ? 'bar' : mEnd ? 'arrow' : null;

    if (el.tagName.toLowerCase() === 'line') {
      const x1 = Number(el.getAttribute('x1'));
      const y1 = Number(el.getAttribute('y1'));
      const x2 = Number(el.getAttribute('x2'));
      const y2 = Number(el.getAttribute('y2'));
      if ([x1, y1, x2, y2].every(Number.isFinite)) {
        const lineEl = el as SVGLineElement;
        const p1 = coord.toCanvasPoint(coord.transformPoint(lineEl, x1, y1));
        const p2 = coord.toCanvasPoint(coord.transformPoint(lineEl, x2, y2));
        out.push(
          makeBoundArrow(undefined, undefined, [p1, p2], p.stroke, p.text, {
            strokeStyle: dashed ? 'dashed' : 'solid',
            endArrowhead,
            curved: false,
            groupIds: [groupId],
          }),
        );
      }
    } else if (el.tagName.toLowerCase() === 'path') {
      const sampled = coord.samplePath(el as SVGPathElement);
      const simplified = simplifyPolyline(sampled, 3).map((pt) => coord.toCanvasPoint(pt));
      if (simplified.length >= 2) {
        out.push(
          makeBoundArrow(undefined, undefined, simplified, p.stroke, p.text, {
            strokeStyle: dashed ? 'dashed' : 'solid',
            endArrowhead,
            curved: true,
            groupIds: [groupId],
          }),
        );
      }
    }

    if (pendingTexts.length > 0) {
      const mergedText = pendingTexts.map((item) => item.text).join('\n');
      const minX = Math.min(...pendingTexts.map((item) => item.box.x));
      const minY = Math.min(...pendingTexts.map((item) => item.box.y));
      const maxX = Math.max(...pendingTexts.map((item) => item.box.x + item.box.w));
      const maxY = Math.max(...pendingTexts.map((item) => item.box.y + item.box.h));
      out.push(
        makeTextSkeleton(mergedText, (minX + maxX) / 2, (minY + maxY) / 2, p.text, {
          fontSize: 14,
          textAlign: 'center',
          groupIds: [groupId],
        }),
      );
      pendingTexts = [];
    }
  }

  return out;
}

/** Generic SVG vector fallback for diagram types beyond graph/sequence (e.g. gantt, mindmap, timeline). */
function extractGenericSvgSkeletons(svgEl: SVGSVGElement, p: Palette): ExcalidrawSkeleton[] {
  const coord = createSvgCoordHelper(svgEl, 1.15, 40);
  const out: ExcalidrawSkeleton[] = [];
  let idx = 0;

  for (const el of Array.from(svgEl.querySelectorAll('rect, circle, ellipse, line, text'))) {
    if (el.closest('defs, marker')) continue;
    const tag = el.tagName.toLowerCase();
    const b = coord.elementBBox(el as SVGGraphicsElement);
    if (!b) continue;
    const c = coord.toCanvasBox(b);

    if (tag === 'rect') {
      if (c.w < 4 || c.h < 4) continue;
      if (el.classList.contains('background')) continue;
      const fill = el.getAttribute('fill') ?? (el as SVGElement).style?.fill ?? '';
      out.push(
        makeBox(
          `ms-gen-${++idx}`,
          'rectangle',
          c.x,
          c.y,
          c.w,
          c.h,
          '',
          p.indigoStroke,
          !isMermaidDefaultColor(fill) ? fill : p.indigoBg,
          p.text,
        ),
      );
    } else if (tag === 'circle' || tag === 'ellipse') {
      if (c.w < 4 || c.h < 4) continue;
      out.push(makeBox(`ms-gen-${++idx}`, 'ellipse', c.x, c.y, c.w, c.h, '', p.blueStroke, p.blueBg, p.text));
    } else if (tag === 'line') {
      if (c.w < 2 && c.h < 2) continue;
      const x1 = Number(el.getAttribute('x1'));
      const y1 = Number(el.getAttribute('y1'));
      const x2 = Number(el.getAttribute('x2'));
      const y2 = Number(el.getAttribute('y2'));
      if ([x1, y1, x2, y2].every(Number.isFinite)) {
        const lineEl = el as SVGLineElement;
        const p1 = coord.toCanvasPoint(coord.transformPoint(lineEl, x1, y1));
        const p2 = coord.toCanvasPoint(coord.transformPoint(lineEl, x2, y2));
        out.push({
          type: 'line',
          x: p1[0],
          y: p1[1],
          width: Math.max(1, Math.abs(p2[0] - p1[0])),
          height: Math.max(1, Math.abs(p2[1] - p1[1])),
          points: [
            [0, 0],
            [Math.round((p2[0] - p1[0]) * 10) / 10, Math.round((p2[1] - p1[1]) * 10) / 10],
          ],
          strokeColor: p.stroke,
          strokeWidth: 1.5,
          roughness: 0,
        });
      }
    } else if (tag === 'text') {
      const s = (el.textContent ?? '').trim();
      if (!s) continue;
      out.push(makeTextSkeleton(s, c.x + c.w / 2, c.y + c.h / 2, p.text, { fontSize: 13 }));
    }
  }

  return out;
}

/**
 * Convert an already-rendered Mermaid 11 SVG DOM element into 1:1 layout-faithful
 * draggable Excalidraw skeletons.
 */
export function mermaidSvgToExcalidrawSkeletons(
  svgEl: SVGSVGElement,
  opts: DiagramThemeOpts = {},
): ExcalidrawSkeleton[] {
  const p = getPalette(Boolean(opts.dark));
  const role = (svgEl.getAttribute('aria-roledescription') ?? '').toLowerCase();

  if (role === 'sequence' || svgEl.querySelectorAll('line.actor-line, rect.actor').length > 0) {
    const seq = extractSequenceSvgSkeletons(svgEl, p);
    if (seq.length > 0) return seq;
  }

  if (svgEl.querySelectorAll('g.node').length > 0) {
    const graph = extractGraphSvgSkeletons(svgEl, p);
    if (graph.length > 0) return graph;
  }

  return extractGenericSvgSkeletons(svgEl, p);
}

/**
 * Primary browser Mermaid -> Excalidraw converter.
 * Renders the Mermaid code with `renderDiagram()` (reusing the exact cached SVG displayed
 * in the note) and extracts 1:1 layout-accurate draggable Excalidraw skeletons.
 * Falls back cleanly to `mermaidToExcalidrawSkeletons()` if DOM or Mermaid render is unavailable.
 */
export async function mermaidToExcalidrawSkeletonsAsync(
  code: string,
  opts: DiagramThemeOpts = {},
): Promise<ExcalidrawSkeleton[]> {
  const trimmed = code.trim();
  if (!trimmed) {
    return buildDiagramPresetSkeletons('flowchart', opts);
  }
  if (typeof document === 'undefined' || typeof DOMParser === 'undefined') {
    return mermaidToExcalidrawSkeletons(trimmed, opts);
  }
  try {
    const { renderDiagram } = await import('../../mermaid');
    const diagram = await renderDiagram(trimmed, Boolean(opts.dark), 'Inter, sans-serif', 13);
    const parsed = new DOMParser().parseFromString(diagram.svg, 'image/svg+xml');
    const svgRoot = parsed.documentElement;
    if (svgRoot.localName !== 'svg') {
      return mermaidToExcalidrawSkeletons(trimmed, opts);
    }

    const host = document.createElement('div');
    host.style.cssText = 'position:fixed;left:-100000px;top:0;visibility:hidden;pointer-events:none';
    const imported = document.importNode(svgRoot, true) as unknown as SVGSVGElement;
    host.appendChild(imported);
    document.body.appendChild(host);
    try {
      const skeletons = mermaidSvgToExcalidrawSkeletons(imported, opts);
      if (skeletons.length > 0) {
        return skeletons;
      }
    } finally {
      host.remove();
    }
  } catch {
    // Fall through to pure-JS fallback converter
  }
  return mermaidToExcalidrawSkeletons(trimmed, opts);
}

// ---------------------------------------------------------------------------
// Tier 2: Pure-JS synchronous fallback converter (cycle-safe layering)
// ---------------------------------------------------------------------------

interface ParsedFlowNode {
  id: string;
  label: string;
  shape: 'rectangle' | 'diamond' | 'ellipse';
}

interface ParsedFlowEdge {
  from: string;
  to: string;
  label?: string;
  dashed: boolean;
}

function parseNodeToken(raw: string): ParsedFlowNode {
  const s = raw.trim();
  const patterns: [RegExp, 'rectangle' | 'diamond' | 'ellipse'][] = [
    [/^([A-Za-z0-9_-]+)\s*\(\(([\s\S]+?)\)\)$/, 'ellipse'],
    [/^([A-Za-z0-9_-]+)\s*\{\{?([\s\S]+?)\}?\}/, 'diamond'],
    [/^([A-Za-z0-9_-]+)\s*\(\[([\s\S]+?)\]\)$/, 'rectangle'],
    [/^([A-Za-z0-9_-]+)\s*\[\(([\s\S]+?)\)\]$/, 'rectangle'],
    [/^([A-Za-z0-9_-]+)\s*\[([\s\S]+?)\]$/, 'rectangle'],
    [/^([A-Za-z0-9_-]+)\s*\(([\s\S]+?)\)$/, 'rectangle'],
  ];
  for (const [re, shape] of patterns) {
    const m = re.exec(s);
    if (m) {
      const lbl = cleanMermaidLabel(m[2]);
      return { id: m[1], label: lbl || m[1], shape };
    }
  }
  const idMatch = /^([A-Za-z0-9_-]+)/.exec(s);
  const id = idMatch ? idMatch[1] : s.replace(/\s+/g, '_') || 'N';
  return { id, label: id, shape: 'rectangle' };
}

function convertSequenceMermaid(lines: string[], p: Palette): ExcalidrawSkeleton[] {
  const actorMap = new Map<string, string>();
  const actorOrder: string[] = [];
  const ensureActor = (id: string, alias?: string) => {
    const clean = id.trim();
    if (!clean) return;
    if (!actorMap.has(clean)) {
      actorMap.set(clean, cleanMermaidLabel(alias ?? clean) || clean);
      actorOrder.push(clean);
    } else if (alias && actorMap.get(clean) === clean) {
      actorMap.set(clean, cleanMermaidLabel(alias) || clean);
    }
  };

  const rawMsgs: { from: string; to: string; label: string; dashed: boolean }[] = [];

  for (const line of lines) {
    const decl = /^(?:participant|actor)\s+([^\s]+)(?:\s+as\s+(.+))?$/i.exec(line);
    if (decl) {
      ensureActor(decl[1], decl[2]);
      continue;
    }
    const msg = /^([^-:]+?)\s*(-->>|->>|-->|->|--x|-x|--\)|-\))\s*[+-]?([^:]+?)\s*:\s*(.*)$/.exec(line);
    if (msg) {
      const from = msg[1].trim();
      const arrow = msg[2];
      const to = msg[3].trim();
      const label = cleanMermaidLabel(msg[4]);
      ensureActor(from);
      ensureActor(to);
      rawMsgs.push({ from, to, label, dashed: arrow.startsWith('--') });
    }
  }

  if (actorOrder.length === 0) {
    return buildDiagramPresetSkeletons('sequence', { dark: p.text === '#f1f5f9' });
  }

  const swatches: [string, string][] = [
    [p.blueBg, p.blueStroke],
    [p.indigoBg, p.indigoStroke],
    [p.greenBg, p.greenStroke],
    [p.amberBg, p.amberStroke],
    [p.roseBg, p.roseStroke],
  ];
  const actors: SeqActor[] = actorOrder.map((id, idx) => {
    const [bg, stroke] = swatches[idx % swatches.length];
    return { id: `mseq-${idx}`, label: actorMap.get(id) ?? id, bg, stroke };
  });
  const indexById = new Map(actorOrder.map((id, idx) => [id, idx]));
  const messages: SeqMessage[] = rawMsgs.map((m) => ({
    from: indexById.get(m.from) ?? 0,
    to: indexById.get(m.to) ?? 0,
    label: m.label,
    dashed: m.dashed,
  }));

  return layoutSequenceSkeletons(actors, messages, p);
}

/** Cycle-safe longest-path layering: breaks DFS back-edges first so cycles never inflate ranks or leave empty rows. */
export function assignFlowchartRanks(
  nodeOrder: string[],
  edges: { from: string; to: string }[],
): Map<string, number> {
  const adj = new Map<string, string[]>(nodeOrder.map((id) => [id, []]));
  for (const e of edges) {
    if (e.from !== e.to && adj.has(e.from) && adj.has(e.to)) {
      adj.get(e.from)!.push(e.to);
    }
  }

  // 1. Identify DFS back-edges to turn cyclic graphs into a clean DAG
  const state = new Map<string, 0 | 1 | 2>(); // 0=unvisited, 1=visiting, 2=done
  const dagAdj = new Map<string, string[]>(nodeOrder.map((id) => [id, []]));
  const inDeg = new Map<string, number>(nodeOrder.map((id) => [id, 0]));

  const dfs = (u: string) => {
    state.set(u, 1);
    for (const v of adj.get(u) ?? []) {
      const st = state.get(v) ?? 0;
      if (st === 1) continue; // Back-edge closes a cycle — skip for layering
      dagAdj.get(u)!.push(v);
      inDeg.set(v, (inDeg.get(v) ?? 0) + 1);
      if (st === 0) dfs(v);
    }
    state.set(u, 2);
  };

  // Start DFS from natural roots (in-degree 0 in original graph) first
  const origIn = new Map<string, number>(nodeOrder.map((id) => [id, 0]));
  for (const e of edges) {
    if (e.from !== e.to && origIn.has(e.to)) {
      origIn.set(e.to, (origIn.get(e.to) ?? 0) + 1);
    }
  }
  const roots = nodeOrder.filter((id) => (origIn.get(id) ?? 0) === 0);
  for (const id of [...roots, ...nodeOrder]) {
    if ((state.get(id) ?? 0) === 0) dfs(id);
  }

  // 2. Kahn's topological longest-path rank assignment on the DAG
  const rank = new Map<string, number>(nodeOrder.map((id) => [id, 0]));
  const queue = nodeOrder.filter((id) => (inDeg.get(id) ?? 0) === 0);
  const remIn = new Map(inDeg);
  let qi = 0;
  while (qi < queue.length) {
    const u = queue[qi++];
    const ru = rank.get(u) ?? 0;
    for (const v of dagAdj.get(u) ?? []) {
      if (ru + 1 > (rank.get(v) ?? 0)) {
        rank.set(v, ru + 1);
      }
      const nextIn = (remIn.get(v) ?? 1) - 1;
      remIn.set(v, nextIn);
      if (nextIn === 0) queue.push(v);
    }
  }

  // 3. Compact ranks so no empty gaps can ever occur
  const distinct = Array.from(new Set(rank.values())).sort((a, b) => a - b);
  const compact = new Map(distinct.map((r, i) => [r, i]));
  for (const id of nodeOrder) {
    rank.set(id, compact.get(rank.get(id) ?? 0) ?? 0);
  }
  return rank;
}

function convertFlowchartMermaid(lines: string[], header: string, p: Palette): ExcalidrawSkeleton[] {
  const horizontal = /\b(?:LR|RL)\b/i.test(header);
  const reverse = /\b(?:RL|BT)\b/i.test(header);

  const nodes = new Map<string, ParsedFlowNode>();
  const nodeOrder: string[] = [];
  const edges: ParsedFlowEdge[] = [];

  const registerNode = (parsed: ParsedFlowNode) => {
    const prev = nodes.get(parsed.id);
    if (!prev) {
      nodes.set(parsed.id, parsed);
      nodeOrder.push(parsed.id);
    } else if (prev.label === prev.id && parsed.label !== parsed.id) {
      nodes.set(parsed.id, parsed);
    }
  };

  for (const line of lines) {
    if (/^(?:subgraph|end|classDef|class|style|linkStyle|click)\b/i.test(line)) continue;
    const edgePipe = /^(.+?)\s*(-->|-\.->|==>|---)\s*\|([^|]*)\|\s*(.+)$/.exec(line);
    const edgeMid = !edgePipe ? /^(.+?)\s*(?:--|-\.)\s+([^->]+?)\s*(-->|-\.->|==>)\s*(.+)$/.exec(line) : null;
    const edgePlain = !edgePipe && !edgeMid ? /^(.+?)\s*(-->|-\.->|==>|---)\s*(.+)$/.exec(line) : null;

    if (edgePipe) {
      const a = parseNodeToken(edgePipe[1]);
      const b = parseNodeToken(edgePipe[4]);
      registerNode(a);
      registerNode(b);
      edges.push({
        from: a.id,
        to: b.id,
        label: cleanMermaidLabel(edgePipe[3]) || undefined,
        dashed: edgePipe[2] === '-.->',
      });
      continue;
    }
    if (edgeMid) {
      const a = parseNodeToken(edgeMid[1]);
      const b = parseNodeToken(edgeMid[4]);
      registerNode(a);
      registerNode(b);
      edges.push({
        from: a.id,
        to: b.id,
        label: cleanMermaidLabel(edgeMid[2]) || undefined,
        dashed: edgeMid[3] === '-.->',
      });
      continue;
    }
    if (edgePlain) {
      const a = parseNodeToken(edgePlain[1]);
      const b = parseNodeToken(edgePlain[3]);
      registerNode(a);
      registerNode(b);
      edges.push({ from: a.id, to: b.id, dashed: edgePlain[2] === '-.->' });
      continue;
    }
    if (/^[A-Za-z0-9_-]+\s*[\[{(\(]/.test(line)) {
      registerNode(parseNodeToken(line));
    }
  }

  if (nodeOrder.length === 0) {
    return buildDiagramPresetSkeletons('flowchart', { dark: p.text === '#f1f5f9' });
  }

  const rank = assignFlowchartRanks(nodeOrder, edges);
  const maxRank = Math.max(...Array.from(rank.values()), 0);
  const layers = new Map<number, string[]>();
  for (const id of nodeOrder) {
    const r = reverse ? maxRank - (rank.get(id) ?? 0) : (rank.get(id) ?? 0);
    const list = layers.get(r) ?? [];
    list.push(id);
    layers.set(r, list);
  }

  const posMap = new Map<string, { x: number; y: number; w: number; h: number; r: number; logicalRank: number }>();
  const out: ExcalidrawSkeleton[] = [];

  let cursorAxis = 60;
  for (const [r, ids] of Array.from(layers.entries()).sort((a, b) => a[0] - b[0])) {
    const count = ids.length;
    let maxLayerDepth = 56;
    const sized = ids.map((id) => {
      const n = nodes.get(id)!;
      const linesArr = n.label.split('\n');
      const maxUnits = Math.max(...linesArr.map(measureVisualUnits), 4);
      const w =
        n.shape === 'diamond'
          ? Math.max(176, Math.min(280, Math.ceil(maxUnits * 12 + 56)))
          : Math.max(156, Math.min(290, Math.ceil(maxUnits * 9.5 + 48)));
      const h =
        n.shape === 'diamond'
          ? Math.max(108, Math.ceil(linesArr.length * 26 + 76))
          : Math.max(54, Math.ceil(linesArr.length * 22 + 28));
      maxLayerDepth = Math.max(maxLayerDepth, horizontal ? w : h);
      return { id, n, w, h };
    });

    const totalCross = sized.reduce((acc, s) => acc + (horizontal ? s.h : s.w), 0) + Math.max(0, count - 1) * 56;
    let cursorCross = 360 - totalCross / 2;

    for (const { id, n, w, h } of sized) {
      const x = horizontal ? cursorAxis : Math.round(cursorCross);
      const y = horizontal ? Math.round(cursorCross) : cursorAxis + Math.round((maxLayerDepth - h) / 2);
      cursorCross += (horizontal ? h : w) + 56;
      const logicalRank = rank.get(id) ?? 0;
      posMap.set(id, { x, y, w, h, r, logicalRank });

      const [bg, stroke] =
        n.shape === 'diamond'
          ? [p.amberBg, p.amberStroke]
          : logicalRank === 0
            ? [p.blueBg, p.blueStroke]
            : logicalRank === maxRank
              ? [p.greenBg, p.greenStroke]
              : [p.indigoBg, p.indigoStroke];

      out.push(makeBox(`mf-${id}`, n.shape, x, y, w, h, n.label, stroke, bg, p.text));
    }

    cursorAxis += maxLayerDepth + 68;
  }

  let minLeft = Infinity;
  let maxRight = -Infinity;
  let minTop = Infinity;
  let maxBottom = -Infinity;
  for (const pos of posMap.values()) {
    minLeft = Math.min(minLeft, pos.x);
    maxRight = Math.max(maxRight, pos.x + pos.w);
    minTop = Math.min(minTop, pos.y);
    maxBottom = Math.max(maxBottom, pos.y + pos.h);
  }

  for (const e of edges) {
    const a = posMap.get(e.from);
    const b = posMap.get(e.to);
    if (!a || !b) continue;

    let pts: [number, number][];
    const delta = b.logicalRank - a.logicalRank;

    if (e.from === e.to) {
      // Dedicated self-loop with vertical offset so endpoints never overlap
      const loopX = a.x + a.w + 48;
      pts = [
        [a.x + a.w, a.y + Math.round(a.h * 0.3)],
        [loopX, a.y + Math.round(a.h * 0.3)],
        [loopX, a.y + Math.round(a.h * 0.7)],
        [a.x + a.w, a.y + Math.round(a.h * 0.7)],
      ];
    } else if (!horizontal && delta <= 0) {
      // Loop cleanly around the right side so cycle back-edges never cross intermediate boxes
      const laneX = Math.max(a.x + a.w, b.x + b.w, maxRight) + 52;
      pts = [
        [a.x + a.w, a.y + a.h / 2],
        [laneX, a.y + a.h / 2],
        [laneX, b.y + b.h / 2],
        [b.x + b.w, b.y + b.h / 2],
      ];
    } else if (!horizontal && delta > 1) {
      // Route skip-layer edges cleanly down the left side
      const laneX = Math.min(a.x, b.x, minLeft) - 52;
      pts = [
        [a.x, a.y + a.h / 2],
        [laneX, a.y + a.h / 2],
        [laneX, b.y + b.h / 2],
        [b.x, b.y + b.h / 2],
      ];
    } else if (horizontal && delta <= 0) {
      const laneY = Math.max(a.y + a.h, b.y + b.h, maxBottom) + 48;
      pts = [
        [a.x + a.w / 2, a.y + a.h],
        [a.x + a.w / 2, laneY],
        [b.x + b.w / 2, laneY],
        [b.x + b.w / 2, b.y + b.h],
      ];
    } else if (horizontal && delta > 1) {
      const laneY = Math.min(a.y, b.y, minTop) - 48;
      pts = [
        [a.x + a.w / 2, a.y],
        [a.x + a.w / 2, laneY],
        [b.x + b.w / 2, laneY],
        [b.x + b.w / 2, b.y],
      ];
    } else {
      const ax = horizontal ? (reverse ? a.x : a.x + a.w) : a.x + a.w / 2;
      const ay = horizontal ? a.y + a.h / 2 : reverse ? a.y : a.y + a.h;
      const bx = horizontal ? (reverse ? b.x + b.w : b.x) : b.x + b.w / 2;
      const by = horizontal ? b.y + b.h / 2 : reverse ? b.y + b.h : b.y;
      pts = [
        [ax, ay],
        [bx, by],
      ];
    }

    out.push(
      makeBoundArrow(
        e.from === e.to ? undefined : `mf-${e.from}`,
        e.from === e.to ? undefined : `mf-${e.to}`,
        pts,
        p.stroke,
        p.text,
        { label: e.label, strokeStyle: e.dashed ? 'dashed' : 'solid', curved: pts.length > 2 },
      ),
    );
  }

  return out;
}

/**
 * Synchronous pure-JS Mermaid -> Excalidraw fallback converter (`flowchart`, `graph`,
 * `sequenceDiagram`, or generic fallback). Prefer `mermaidToExcalidrawSkeletonsAsync()`
 * in the browser for 1:1 layout parity with the rendered Mermaid diagram.
 */
export function mermaidToExcalidrawSkeletons(code: string, opts: DiagramThemeOpts = {}): ExcalidrawSkeleton[] {
  const p = getPalette(Boolean(opts.dark));
  const rawLines = code
    .replace(/\r\n/g, '\n')
    .split('\n')
    .map((l) => l.trim())
    .filter((l) => l.length > 0 && !l.startsWith('%%'));

  if (rawLines.length === 0) {
    return buildDiagramPresetSkeletons('flowchart', opts);
  }

  const header = rawLines[0];
  const body = rawLines.slice(1);

  if (/^sequenceDiagram\b/i.test(header)) {
    return convertSequenceMermaid(body, p);
  }
  if (/^(?:flowchart|graph)\b/i.test(header)) {
    return convertFlowchartMermaid(body, header, p);
  }

  return [
    makeBox(
      'mermaid-fallback',
      'rectangle',
      80,
      60,
      460,
      Math.max(120, Math.min(360, rawLines.length * 24 + 44)),
      rawLines.join('\n'),
      p.indigoStroke,
      p.indigoBg,
      p.text,
    ),
  ];
}
