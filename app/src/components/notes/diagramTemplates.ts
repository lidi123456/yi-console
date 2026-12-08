// Engineering-style draggable Excalidraw diagram presets (Flowchart, Sequence Diagram)
// and lightweight Mermaid -> Excalidraw bound-element converter.
// Produces pure declarative ExcalidrawElementSkeleton objects consumed by `convertToExcalidrawElements`
// with zero extra runtime dependencies and full node-to-arrow binding on drag.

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
  };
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
): ExcalidrawSkeleton {
  return {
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
    roundness: type === 'rectangle' ? { type: 3 } : undefined,
    label: {
      text,
      fontSize: 15,
      fontFamily: 2,
      strokeColor: textColor,
      textAlign: 'center',
      verticalAlign: 'middle',
    },
  };
}

function makeBoundArrow(
  startId: string,
  endId: string,
  x: number,
  y: number,
  dx: number,
  dy: number,
  strokeColor: string,
  textColor: string,
  label?: string,
  dashed = false,
): ExcalidrawSkeleton {
  const arrow: ExcalidrawSkeleton = {
    type: 'arrow',
    x,
    y,
    width: Math.abs(dx) || 1,
    height: Math.abs(dy) || 1,
    points: [
      [0, 0],
      [dx, dy],
    ],
    strokeColor,
    strokeWidth: 1.5,
    strokeStyle: dashed ? 'dashed' : 'solid',
    roughness: 0,
    startArrowhead: null,
    endArrowhead: 'arrow',
    start: { id: startId },
    end: { id: endId },
  };
  if (label && label.trim()) {
    arrow.label = {
      text: label.trim(),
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
      makeBox(checkId, 'diamond', 250, 160, 180, 96, lbl.flowCondition, p.amberStroke, p.amberBg, p.text),
      makeBox(yesId, 'rectangle', 80, 324, 176, 60, lbl.flowExecute, p.greenStroke, p.greenBg, p.text),
      makeBox(noId, 'rectangle', 424, 324, 176, 60, lbl.flowError, p.roseStroke, p.roseBg, p.text),
      makeBox(doneId, 'rectangle', 260, 456, 160, 56, lbl.flowDone, p.slateStroke, p.slateBg, p.text),
      makeBoundArrow(startId, checkId, 340, 96, 0, 64, p.stroke, p.text),
      makeBoundArrow(checkId, yesId, 280, 224, -112, 100, p.greenStroke, p.text, lbl.flowYes),
      makeBoundArrow(checkId, noId, 400, 224, 112, 100, p.roseStroke, p.text, lbl.flowNo),
      makeBoundArrow(yesId, doneId, 168, 384, 140, 72, p.stroke, p.text),
      makeBoundArrow(noId, doneId, 512, 384, -140, 72, p.stroke, p.text),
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
  const boxW = 148;
  const boxH = 48;
  const gapX = 240;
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
    // Top participant box
    out.push(makeBox(a.id, 'rectangle', x, topY, boxW, boxH, a.label, a.stroke, a.bg, p.text));
    // Vertical dashed lifeline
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
      // Self-call loop
      out.push({
        type: 'arrow',
        x: x1,
        y,
        width: 56,
        height: 30,
        points: [
          [0, 0],
          [56, 0],
          [56, 30],
          [0, 30],
        ],
        strokeColor: p.stroke,
        strokeWidth: 1.5,
        strokeStyle: m.dashed ? 'dashed' : 'solid',
        roughness: 0,
        startArrowhead: null,
        endArrowhead: 'arrow',
        label: m.label
          ? { text: m.label, fontSize: 13, fontFamily: 2, strokeColor: p.text }
          : undefined,
      });
    } else {
      const dx = x2 - x1;
      out.push({
        type: 'arrow',
        x: x1,
        y,
        width: Math.abs(dx) || 1,
        height: 1,
        points: [
          [0, 0],
          [dx, 0],
        ],
        strokeColor: p.stroke,
        strokeWidth: 1.5,
        strokeStyle: m.dashed ? 'dashed' : 'solid',
        roughness: 0,
        startArrowhead: null,
        endArrowhead: 'arrow',
        label: m.label
          ? { text: m.label, fontSize: 13, fontFamily: 2, strokeColor: p.text }
          : undefined,
      });
    }
  });

  return out;
}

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
      const lbl = m[2].trim().replace(/^["']|["']$/g, '');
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
      actorMap.set(clean, (alias ?? clean).trim());
      actorOrder.push(clean);
    } else if (alias && actorMap.get(clean) === clean) {
      actorMap.set(clean, alias.trim());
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
      const label = msg[4].trim();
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
    // Match edge forms: A -->|Label| B, A -- Label --> B, A -.-> B, A ==> B, A --> B
    const edgePipe = /^(.+?)\s*(-->|-\.->|==>|---)\s*\|([^|]*)\|\s*(.+)$/.exec(line);
    const edgeMid = !edgePipe ? /^(.+?)\s*(?:--|-\.)\s+([^->]+?)\s*(-->|-\.->|==>)\s*(.+)$/.exec(line) : null;
    const edgePlain = !edgePipe && !edgeMid ? /^(.+?)\s*(-->|-\.->|==>|---)\s*(.+)$/.exec(line) : null;

    if (edgePipe) {
      const a = parseNodeToken(edgePipe[1]);
      const b = parseNodeToken(edgePipe[4]);
      registerNode(a);
      registerNode(b);
      edges.push({ from: a.id, to: b.id, label: edgePipe[3].trim() || undefined, dashed: edgePipe[2] === '-.->' });
      continue;
    }
    if (edgeMid) {
      const a = parseNodeToken(edgeMid[1]);
      const b = parseNodeToken(edgeMid[4]);
      registerNode(a);
      registerNode(b);
      edges.push({ from: a.id, to: b.id, label: edgeMid[2].trim() || undefined, dashed: edgeMid[3] === '-.->' });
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
    // Standalone node declaration
    if (/^[A-Za-z0-9_-]+\s*[\[{(\(]/.test(line)) {
      registerNode(parseNodeToken(line));
    }
  }

  if (nodeOrder.length === 0) {
    return buildDiagramPresetSkeletons('flowchart', { dark: p.text === '#f1f5f9' });
  }

  // Topological BFS layering so nodes flow cleanly without overlapping
  const inDegree = new Map<string, number>(nodeOrder.map((id) => [id, 0]));
  const adj = new Map<string, string[]>(nodeOrder.map((id) => [id, []]));
  for (const e of edges) {
    if (e.from !== e.to) {
      adj.get(e.from)?.push(e.to);
      inDegree.set(e.to, (inDegree.get(e.to) ?? 0) + 1);
    }
  }

  const rank = new Map<string, number>();
  const queue: string[] = nodeOrder.filter((id) => (inDegree.get(id) ?? 0) === 0);
  if (queue.length === 0) queue.push(nodeOrder[0]);
  for (const id of queue) rank.set(id, 0);

  let qi = 0;
  while (qi < queue.length) {
    const u = queue[qi++];
    const ru = rank.get(u) ?? 0;
    for (const v of adj.get(u) ?? []) {
      const nextR = ru + 1;
      if (!rank.has(v) || (nextR > (rank.get(v) ?? 0) && nextR < nodeOrder.length)) {
        rank.set(v, nextR);
        queue.push(v);
      }
    }
  }
  for (const id of nodeOrder) {
    if (!rank.has(id)) rank.set(id, 0);
  }

  const maxRank = Math.max(...Array.from(rank.values()));
  const layers = new Map<number, string[]>();
  for (const id of nodeOrder) {
    const r = reverse ? maxRank - (rank.get(id) ?? 0) : (rank.get(id) ?? 0);
    const list = layers.get(r) ?? [];
    list.push(id);
    layers.set(r, list);
  }

  const posMap = new Map<string, { x: number; y: number; w: number; h: number }>();
  const out: ExcalidrawSkeleton[] = [];

  for (const [r, ids] of Array.from(layers.entries()).sort((a, b) => a[0] - b[0])) {
    const count = ids.length;
    ids.forEach((id, i) => {
      const n = nodes.get(id)!;
      const w = n.shape === 'diamond' ? 170 : Math.max(148, Math.min(240, n.label.length * 14 + 44));
      const h = n.shape === 'diamond' ? 92 : 56;
      const centeredIdx = i - (count - 1) / 2;
      const x = horizontal ? 60 + r * 260 : 320 + centeredIdx * 230 - w / 2;
      const y = horizontal ? 240 + centeredIdx * 140 - h / 2 : 50 + r * 150;
      posMap.set(id, { x, y, w, h });

      const [bg, stroke] =
        n.shape === 'diamond'
          ? [p.amberBg, p.amberStroke]
          : r === 0
            ? [p.blueBg, p.blueStroke]
            : r === maxRank
              ? [p.greenBg, p.greenStroke]
              : [p.indigoBg, p.indigoStroke];

      out.push(makeBox(`mf-${id}`, n.shape, x, y, w, h, n.label, stroke, bg, p.text));
    });
  }

  for (const e of edges) {
    const a = posMap.get(e.from);
    const b = posMap.get(e.to);
    if (!a || !b) continue;
    const ax = horizontal ? a.x + a.w : a.x + a.w / 2;
    const ay = horizontal ? a.y + a.h / 2 : a.y + a.h;
    const bx = horizontal ? b.x : b.x + b.w / 2;
    const by = horizontal ? b.y + b.h / 2 : b.y;
    out.push(makeBoundArrow(`mf-${e.from}`, `mf-${e.to}`, ax, ay, bx - ax, by - ay, p.stroke, p.text, e.label, e.dashed));
  }

  return out;
}

/**
 * Convert Mermaid source (`flowchart`, `graph`, `sequenceDiagram`, or generic fallback)
 * into clean draggable Excalidraw skeletons with bound connectors.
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

  // Graceful fallback for other Mermaid diagram types (gantt, mindmap, erDiagram, etc.)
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
