// Pure semantic Excalidraw board patcher and structured diagram builder.
// Keeps every untouched manual element (position, curves, styles, bindings) intact while applying
// AI-driven operations (`update_label`, `add_node`, `add_arrow`, `update_style`, `move`, `delete`).
// Zero DOM / Excalidraw runtime dependencies so it runs identically in Node unit tests and browser.

import {
  assignFlowchartRanks,
  cleanMermaidLabel,
  pickContrastTextColor,
  type ExcalidrawSkeleton,
} from './diagramTemplates.ts';

export interface BoardPatchOp {
  op: 'update_label' | 'add_node' | 'add_arrow' | 'update_style' | 'move' | 'delete';
  id?: string;
  text?: string;
  label?: string;
  type?: 'rectangle' | 'diamond' | 'ellipse';
  near?: {
    id: string;
    side?: 'right' | 'left' | 'bottom' | 'top';
    gap?: number;
  };
  x?: number;
  y?: number;
  w?: number;
  h?: number;
  dx?: number;
  dy?: number;
  from?: string;
  to?: string;
  dashed?: boolean;
  strokeColor?: string;
  backgroundColor?: string;
  strokeStyle?: 'solid' | 'dashed' | 'dotted';
  strokeWidth?: number;
  opacity?: number;
  startArrowhead?: string | null;
  endArrowhead?: string | null;
}

export interface BoardElementLike {
  id: string;
  type: string;
  x: number;
  y: number;
  width: number;
  height: number;
  isDeleted?: boolean;
  name?: string | null;
  text?: string;
  originalText?: string;
  fontSize?: number;
  fontFamily?: number;
  strokeColor?: string;
  backgroundColor?: string;
  strokeStyle?: string;
  strokeWidth?: number;
  opacity?: number;
  containerId?: string | null;
  boundElements?: { id: string; type: string }[] | null;
  startBinding?: { elementId: string; focus?: number; gap?: number } | null;
  endBinding?: { elementId: string; focus?: number; gap?: number } | null;
  points?: [number, number][];
  autoResize?: boolean;
  [key: string]: unknown;
}

export interface PendingContainerLabel {
  containerId: string;
  text: string;
  fontSize: number;
  strokeColor: string;
}

export interface ApplyBoardPatchResult {
  /** Mutated existing elements to keep in the scene (deleted elements omitted). */
  keptElements: BoardElementLike[];
  /** Newly created declarative skeletons (`add_node`, `add_arrow`) to convert via `convertToExcalidrawElements`. */
  newSkeletons: ExcalidrawSkeleton[];
  /** Labels to attach to existing containers that previously had no bound text element. */
  newContainerLabels: PendingContainerLabel[];
  /** Existing container IDs whose bound text changed and should be re-measured / centered. */
  reflowContainerIds: string[];
  /** Standalone text element IDs whose text changed and should be re-measured. */
  reflowTextIds: string[];
  /** All surviving kept element IDs whose properties changed and need version/nonce bumps. */
  mutatedIds: string[];
  /** Non-fatal warnings (e.g. unknown target IDs skipped or auto-generated). */
  warnings: string[];
}

interface BoxRect {
  x: number;
  y: number;
  w: number;
  h: number;
}

function visualUnits(line: string): number {
  let u = 0;
  for (const ch of line) {
    u += (ch.codePointAt(0) ?? 0) > 0x2e7f ? 1.85 : 1;
  }
  return u;
}

function estimateBoxForText(
  text: string,
  shape: 'rectangle' | 'diamond' | 'ellipse',
  fontSize = 14,
): { w: number; h: number } {
  const lines = text.split('\n');
  const maxUnits = Math.max(...lines.map(visualUnits), 3);
  const scale = fontSize / 14;
  if (shape === 'diamond') {
    return {
      w: Math.max(156, Math.min(340, Math.ceil(maxUnits * 11.4 * scale + 48))),
      h: Math.max(96, Math.ceil(lines.length * 24 * scale + 64)),
    };
  }
  if (shape === 'ellipse') {
    return {
      w: Math.max(120, Math.min(320, Math.ceil(maxUnits * 10.2 * scale + 44))),
      h: Math.max(60, Math.ceil(lines.length * 22 * scale + 34)),
    };
  }
  return {
    w: Math.max(144, Math.min(340, Math.ceil(maxUnits * 9.2 * scale + 44))),
    h: Math.max(52, Math.ceil(lines.length * 22 * scale + 28)),
  };
}

function boxesOverlap(a: BoxRect, b: BoxRect, pad = 16): boolean {
  return !(
    a.x + a.w + pad <= b.x ||
    b.x + b.w + pad <= a.x ||
    a.y + a.h + pad <= b.y ||
    b.y + b.h + pad <= a.y
  );
}

function findNonOverlappingPos(
  candidate: BoxRect,
  existing: BoxRect[],
  side: 'right' | 'left' | 'bottom' | 'top',
): { x: number; y: number } {
  let { x, y } = candidate;
  const stepX = candidate.w + 36;
  const stepY = candidate.h + 36;
  for (let attempt = 0; attempt < 16; attempt++) {
    const cur: BoxRect = { x, y, w: candidate.w, h: candidate.h };
    if (!existing.some((b) => boxesOverlap(cur, b, 14))) {
      return { x: Math.round(x * 10) / 10, y: Math.round(y * 10) / 10 };
    }
    if (side === 'right' || side === 'left') {
      y += stepY;
    } else {
      x += stepX;
    }
  }
  return { x: Math.round(x * 10) / 10, y: Math.round(y * 10) / 10 };
}

function facingEdgePoints(a: BoxRect, b: BoxRect): [[number, number], [number, number]] {
  const acx = a.x + a.w / 2;
  const acy = a.y + a.h / 2;
  const bcx = b.x + b.w / 2;
  const bcy = b.y + b.h / 2;
  const dx = bcx - acx;
  const dy = bcy - acy;
  if (Math.abs(dx) >= Math.abs(dy)) {
    if (dx >= 0) {
      return [
        [a.x + a.w, acy],
        [b.x, bcy],
      ];
    }
    return [
      [a.x, acy],
      [b.x + b.w, bcy],
    ];
  }
  if (dy >= 0) {
    return [
      [acx, a.y + a.h],
      [bcx, b.y],
    ];
  }
  return [
    [acx, a.y],
    [bcx, b.y + b.h],
  ];
}

function defaultColors(dark: boolean, shape: 'rectangle' | 'diamond' | 'ellipse') {
  if (dark) {
    if (shape === 'diamond') return { stroke: '#fbbf24', bg: '#4a3210', text: '#f1f5f9', arrow: '#94a3b8' };
    if (shape === 'ellipse') return { stroke: '#4ade80', bg: '#14432a', text: '#f1f5f9', arrow: '#94a3b8' };
    return { stroke: '#60a5fa', bg: '#1e3a5f', text: '#f1f5f9', arrow: '#94a3b8' };
  }
  if (shape === 'diamond') return { stroke: '#d97706', bg: '#fffbeb', text: '#1e293b', arrow: '#475569' };
  if (shape === 'ellipse') return { stroke: '#10b981', bg: '#ecfdf5', text: '#1e293b', arrow: '#475569' };
  return { stroke: '#3b82f6', bg: '#eff6ff', text: '#1e293b', arrow: '#475569' };
}

/**
 * Apply declarative AI `patch_board` operations to an existing Excalidraw element array
 * without mutating untouched manual layout or curves.
 */
export function applySemanticBoardOps(
  sourceElements: readonly BoardElementLike[],
  ops: readonly BoardPatchOp[],
  opts: { dark?: boolean } = {},
): ApplyBoardPatchResult {
  const dark = Boolean(opts.dark);
  const defaultTextColor = dark ? '#f1f5f9' : '#1e293b';
  const defaultArrowColor = dark ? '#94a3b8' : '#475569';

  // Deep clone live elements only
  const kept: BoardElementLike[] = sourceElements
    .filter((el) => !el.isDeleted)
    .map((el) => JSON.parse(JSON.stringify(el)) as BoardElementLike);

  const byId = new Map<string, BoardElementLike>();
  const usedIds = new Set<string>();
  for (const el of kept) {
    byId.set(el.id, el);
    usedIds.add(el.id);
  }

  const removedIds = new Set<string>();
  const newSkeletons: ExcalidrawSkeleton[] = [];
  const newNodeBoxes = new Map<string, BoxRect>();
  const newContainerLabels: PendingContainerLabel[] = [];
  const reflowContainerIds = new Set<string>();
  const reflowTextIds = new Set<string>();
  const mutatedIds = new Set<string>();
  const warnings: string[] = [];

  const allocateUniqueId = (requested: string | undefined, prefix: string): string => {
    const base = (requested ?? '').trim();
    if (base && !usedIds.has(base)) {
      usedIds.add(base);
      return base;
    }
    if (base) {
      let n = 2;
      while (usedIds.has(`${base}-${n}`)) n++;
      const disambiguated = `${base}-${n}`;
      usedIds.add(disambiguated);
      warnings.push(`duplicate id '${base}' disambiguated to '${disambiguated}'`);
      return disambiguated;
    }
    let n = 1;
    while (usedIds.has(`${prefix}-${n}`)) n++;
    const candidate = `${prefix}-${n}`;
    usedIds.add(candidate);
    return candidate;
  };

  const getBoxById = (id: string): BoxRect | null => {
    if (removedIds.has(id)) return null;
    const ex = byId.get(id);
    if (ex) return { x: ex.x, y: ex.y, w: ex.width, h: ex.height };
    return newNodeBoxes.get(id) ?? null;
  };

  const allNodeBoxes = (): BoxRect[] => {
    const list: BoxRect[] = [];
    for (const el of kept) {
      if (removedIds.has(el.id)) continue;
      if (el.type === 'rectangle' || el.type === 'diamond' || el.type === 'ellipse' || el.type === 'frame') {
        list.push({ x: el.x, y: el.y, w: el.width, h: el.height });
      }
    }
    for (const b of newNodeBoxes.values()) {
      list.push(b);
    }
    return list;
  };

  const findBoundText = (containerId: string): BoardElementLike | undefined =>
    kept.find((el) => !removedIds.has(el.id) && el.type === 'text' && el.containerId === containerId);

  for (const op of ops) {
    switch (op.op) {
      case 'update_label': {
        const id = (op.id ?? '').trim();
        const nextText = cleanMermaidLabel(op.text ?? op.label ?? '');
        const target = id && !removedIds.has(id) ? byId.get(id) : undefined;
        if (!target) {
          warnings.push(`update_label: element '${id}' not found`);
          break;
        }
        if (target.type === 'text') {
          target.text = nextText;
          target.originalText = nextText;
          target.autoResize = true;
          reflowTextIds.add(target.id);
          mutatedIds.add(target.id);
          break;
        }
        if (target.type === 'frame') {
          target.name = nextText;
          mutatedIds.add(target.id);
          break;
        }
        const bound = findBoundText(target.id);
        const shapeKind =
          target.type === 'diamond' ? 'diamond' : target.type === 'ellipse' ? 'ellipse' : 'rectangle';
        if (target.type === 'rectangle' || target.type === 'diamond' || target.type === 'ellipse') {
          const fs = typeof bound?.fontSize === 'number' ? bound.fontSize : shapeKind === 'diamond' ? 13 : 14;
          const needed = estimateBoxForText(nextText, shapeKind, fs);
          // Gently grow container around its exact center if new text exceeds current bounds
          if (needed.w > target.width || needed.h > target.height) {
            const cx = target.x + target.width / 2;
            const cy = target.y + target.height / 2;
            const newW = Math.max(target.width, needed.w);
            const newH = Math.max(target.height, needed.h);
            target.x = Math.round((cx - newW / 2) * 10) / 10;
            target.y = Math.round((cy - newH / 2) * 10) / 10;
            target.width = newW;
            target.height = newH;
            mutatedIds.add(target.id);
          }
        }
        if (bound) {
          bound.text = nextText;
          bound.originalText = nextText;
          reflowContainerIds.add(target.id);
          mutatedIds.add(bound.id);
        } else {
          const textColor =
            target.backgroundColor && target.backgroundColor !== 'transparent'
              ? pickContrastTextColor(target.backgroundColor, defaultTextColor)
              : defaultTextColor;
          newContainerLabels.push({
            containerId: target.id,
            text: nextText,
            fontSize: target.type === 'arrow' ? 13 : target.type === 'diamond' ? 13 : 14,
            strokeColor: textColor,
          });
        }
        break;
      }

      case 'add_node': {
        const shape: 'rectangle' | 'diamond' | 'ellipse' =
          op.type === 'diamond' || op.type === 'ellipse' ? op.type : 'rectangle';
        const label = cleanMermaidLabel(op.label ?? op.text ?? 'Node');
        const id = allocateUniqueId(op.id, 'ai-n');
        const est = estimateBoxForText(label, shape, shape === 'diamond' ? 13 : 14);
        const w = typeof op.w === 'number' && op.w >= 40 ? op.w : est.w;
        const h = typeof op.h === 'number' && op.h >= 32 ? op.h : est.h;

        const existingBoxes = allNodeBoxes();
        let x: number;
        let y: number;
        if (op.near?.id) {
          const anchor = getBoxById(op.near.id);
          const side = op.near.side ?? 'right';
          const gap = typeof op.near.gap === 'number' ? Math.max(24, op.near.gap) : 80;
          if (anchor) {
            let cx = anchor.x + anchor.w + gap;
            let cy = anchor.y + (anchor.h - h) / 2;
            if (side === 'left') {
              cx = anchor.x - gap - w;
              cy = anchor.y + (anchor.h - h) / 2;
            } else if (side === 'bottom') {
              cx = anchor.x + (anchor.w - w) / 2;
              cy = anchor.y + anchor.h + gap;
            } else if (side === 'top') {
              cx = anchor.x + (anchor.w - w) / 2;
              cy = anchor.y - gap - h;
            }
            const placed = findNonOverlappingPos({ x: cx, y: cy, w, h }, existingBoxes, side);
            x = placed.x;
            y = placed.y;
          } else {
            warnings.push(`add_node: near anchor '${op.near.id}' not found; placed below scene`);
            const maxY = existingBoxes.reduce((m, b) => Math.max(m, b.y + b.h), 40);
            const minX = existingBoxes.length > 0 ? Math.min(...existingBoxes.map((b) => b.x)) : 80;
            x = minX;
            y = maxY + 80;
          }
        } else if (typeof op.x === 'number' && typeof op.y === 'number') {
          x = op.x;
          y = op.y;
        } else {
          const maxY = existingBoxes.reduce((m, b) => Math.max(m, b.y + b.h), 40);
          const minX = existingBoxes.length > 0 ? Math.min(...existingBoxes.map((b) => b.x)) : 80;
          const placed = findNonOverlappingPos({ x: minX, y: maxY + 80, w, h }, existingBoxes, 'bottom');
          x = placed.x;
          y = placed.y;
        }

        const colors = defaultColors(dark, shape);
        const bg = op.backgroundColor ?? colors.bg;
        const stroke = op.strokeColor ?? colors.stroke;
        const txtColor = op.backgroundColor ? pickContrastTextColor(op.backgroundColor, colors.text) : colors.text;

        newNodeBoxes.set(id, { x, y, w, h });
        newSkeletons.push({
          id,
          type: shape,
          x,
          y,
          width: w,
          height: h,
          strokeColor: stroke,
          backgroundColor: bg,
          fillStyle: 'solid',
          strokeWidth: op.strokeWidth ?? 1.5,
          strokeStyle: op.strokeStyle ?? 'solid',
          roughness: 0,
          roundness: shape === 'rectangle' ? { type: 3 } : null,
          label: label
            ? {
                text: label,
                fontSize: shape === 'diamond' ? 13 : 14,
                fontFamily: 2,
                strokeColor: txtColor,
                textAlign: 'center',
                verticalAlign: 'middle',
              }
            : undefined,
        });
        break;
      }

      case 'add_arrow': {
        const fromId = (op.from ?? '').trim();
        const toId = (op.to ?? '').trim();
        const boxA = getBoxById(fromId);
        const boxB = getBoxById(toId);
        if (!boxA || !boxB) {
          warnings.push(`add_arrow: endpoint not found (from='${fromId}', to='${toId}')`);
          break;
        }
        const [p1, p2] = facingEdgePoints(boxA, boxB);
        const dx = Math.round((p2[0] - p1[0]) * 10) / 10;
        const dy = Math.round((p2[1] - p1[1]) * 10) / 10;
        const label = op.label ? cleanMermaidLabel(op.label) : '';
        const arrowId = allocateUniqueId(op.id, 'ai-a');
        const sk: ExcalidrawSkeleton = {
          id: arrowId,
          type: 'arrow',
          x: Math.round(p1[0] * 10) / 10,
          y: Math.round(p1[1] * 10) / 10,
          width: Math.max(1, Math.abs(dx)),
          height: Math.max(1, Math.abs(dy)),
          points: [
            [0, 0],
            [dx, dy],
          ],
          strokeColor: op.strokeColor ?? defaultArrowColor,
          strokeWidth: op.strokeWidth ?? 1.5,
          strokeStyle: op.dashed ? 'dashed' : op.strokeStyle ?? 'solid',
          roughness: 0,
          roundness: null,
          startArrowhead: op.startArrowhead ?? null,
          endArrowhead: op.endArrowhead === undefined ? 'arrow' : op.endArrowhead,
          ...(fromId !== toId ? { start: { id: fromId }, end: { id: toId } } : {}),
        };
        if (label) {
          sk.label = {
            text: label,
            fontSize: 13,
            fontFamily: 2,
            strokeColor: defaultTextColor,
          };
        }
        newSkeletons.push(sk);
        break;
      }

      case 'update_style': {
        const id = (op.id ?? '').trim();
        const target = id && !removedIds.has(id) ? byId.get(id) : undefined;
        if (!target) {
          warnings.push(`update_style: element '${id}' not found`);
          break;
        }
        if (op.strokeColor) {
          target.strokeColor = op.strokeColor;
          mutatedIds.add(target.id);
        }
        if (op.backgroundColor) {
          target.backgroundColor = op.backgroundColor;
          mutatedIds.add(target.id);
          const bound = findBoundText(target.id);
          if (bound) {
            bound.strokeColor = pickContrastTextColor(op.backgroundColor, defaultTextColor);
            mutatedIds.add(bound.id);
          }
        }
        if (op.strokeStyle) {
          target.strokeStyle = op.strokeStyle;
          mutatedIds.add(target.id);
        }
        if (typeof op.strokeWidth === 'number') {
          target.strokeWidth = op.strokeWidth;
          mutatedIds.add(target.id);
        }
        if (typeof op.opacity === 'number') {
          target.opacity = Math.max(0, Math.min(100, op.opacity));
          mutatedIds.add(target.id);
        }
        break;
      }

      case 'move': {
        const id = (op.id ?? '').trim();
        const target = id && !removedIds.has(id) ? byId.get(id) : undefined;
        if (!target) {
          warnings.push(`move: element '${id}' not found`);
          break;
        }
        const dx = typeof op.dx === 'number' ? op.dx : typeof op.x === 'number' ? op.x - target.x : 0;
        const dy = typeof op.dy === 'number' ? op.dy : typeof op.y === 'number' ? op.y - target.y : 0;
        if (dx === 0 && dy === 0) break;
        target.x = Math.round((target.x + dx) * 10) / 10;
        target.y = Math.round((target.y + dy) * 10) / 10;
        mutatedIds.add(target.id);
        const bound = findBoundText(target.id);
        if (bound) {
          bound.x = Math.round((bound.x + dx) * 10) / 10;
          bound.y = Math.round((bound.y + dy) * 10) / 10;
          mutatedIds.add(bound.id);
        }
        // Adjust endpoints of bound arrows so lines stay connected cleanly
        for (const el of kept) {
          if (removedIds.has(el.id) || (el.type !== 'arrow' && el.type !== 'line') || !Array.isArray(el.points) || el.points.length < 2) {
            continue;
          }
          const startsHere = el.startBinding?.elementId === target.id;
          const endsHere = el.endBinding?.elementId === target.id;
          if (!startsHere && !endsHere) continue;
          const pts = el.points.map(([px, py]) => [px, py] as [number, number]);
          if (startsHere && endsHere) {
            el.x = Math.round((el.x + dx) * 10) / 10;
            el.y = Math.round((el.y + dy) * 10) / 10;
          } else if (startsHere) {
            el.x = Math.round((el.x + dx) * 10) / 10;
            el.y = Math.round((el.y + dy) * 10) / 10;
            for (let i = 1; i < pts.length; i++) {
              pts[i] = [Math.round((pts[i][0] - dx) * 10) / 10, Math.round((pts[i][1] - dy) * 10) / 10];
            }
            el.points = pts;
          } else if (endsHere) {
            const last = pts.length - 1;
            pts[last] = [Math.round((pts[last][0] + dx) * 10) / 10, Math.round((pts[last][1] + dy) * 10) / 10];
            el.points = pts;
          }
          const xs = (el.points ?? pts).map((p) => p[0]);
          const ys = (el.points ?? pts).map((p) => p[1]);
          el.width = Math.max(1, Math.max(...xs) - Math.min(...xs));
          el.height = Math.max(1, Math.max(...ys) - Math.min(...ys));
          reflowContainerIds.add(el.id);
          mutatedIds.add(el.id);
        }
        break;
      }

      case 'delete': {
        const id = (op.id ?? '').trim();
        if (!id || removedIds.has(id) || !byId.has(id)) {
          warnings.push(`delete: element '${id}' not found`);
          break;
        }
        removedIds.add(id);
        // Cascade remove bound text and arrows bound to this deleted element
        for (const el of kept) {
          if (el.containerId === id) {
            removedIds.add(el.id);
          }
          if (
            (el.type === 'arrow' || el.type === 'line') &&
            (el.startBinding?.elementId === id || el.endBinding?.elementId === id)
          ) {
            removedIds.add(el.id);
            for (const sub of kept) {
              if (sub.containerId === el.id) removedIds.add(sub.id);
            }
          }
        }
        break;
      }
    }
  }

  // Filter out deleted elements and prune stale boundElements pointers
  const finalKept = kept
    .filter((el) => !removedIds.has(el.id))
    .map((el) => {
      if (Array.isArray(el.boundElements) && el.boundElements.length > 0) {
        const cleaned = el.boundElements.filter((b) => !removedIds.has(b.id));
        if (cleaned.length !== el.boundElements.length) {
          mutatedIds.add(el.id);
          return { ...el, boundElements: cleaned.length > 0 ? cleaned : null };
        }
      }
      return el;
    });

  return {
    keptElements: finalKept,
    newSkeletons,
    newContainerLabels,
    reflowContainerIds: Array.from(reflowContainerIds).filter((id) => !removedIds.has(id)),
    reflowTextIds: Array.from(reflowTextIds).filter((id) => !removedIds.has(id)),
    mutatedIds: Array.from(mutatedIds).filter((id) => !removedIds.has(id)),
    warnings,
  };
}

export interface StructuredNodeSpec {
  id: string;
  type?: 'rectangle' | 'diamond' | 'ellipse';
  label: string;
  x?: number;
  y?: number;
  w?: number;
  h?: number;
  strokeColor?: string;
  backgroundColor?: string;
}

export interface StructuredArrowSpec {
  from: string;
  to: string;
  label?: string;
  dashed?: boolean;
  strokeColor?: string;
}

/**
 * Build declarative Excalidraw skeletons from structured `nodes` + `arrows` specs for `create_board`.
 * Auto-layouts nodes without explicit `(x, y)` via cycle-safe topological layering.
 */
export function buildStructuredBoardSkeletons(
  nodes: readonly StructuredNodeSpec[],
  arrows: readonly StructuredArrowSpec[] = [],
  opts: { dark?: boolean } = {},
): ExcalidrawSkeleton[] {
  const dark = Boolean(opts.dark);
  const nodeIds = nodes.map((n, idx) => (n.id || `n-${idx}`).trim());
  const ranks = assignFlowchartRanks(
    nodeIds,
    arrows.map((a) => ({ from: a.from, to: a.to })),
  );
  const layers = new Map<number, number[]>();
  nodes.forEach((_, idx) => {
    const r = ranks.get(nodeIds[idx]) ?? 0;
    const list = layers.get(r) ?? [];
    list.push(idx);
    layers.set(r, list);
  });

  const boxes = new Map<string, BoxRect>();
  const out: ExcalidrawSkeleton[] = [];
  let cursorY = 60;

  for (const [, indices] of Array.from(layers.entries()).sort((a, b) => a[0] - b[0])) {
    let maxH = 56;
    const sized = indices.map((idx) => {
      const n = nodes[idx];
      const id = nodeIds[idx];
      const shape: 'rectangle' | 'diamond' | 'ellipse' =
        n.type === 'diamond' || n.type === 'ellipse' ? n.type : 'rectangle';
      const label = cleanMermaidLabel(n.label || id);
      const est = estimateBoxForText(label, shape, shape === 'diamond' ? 13 : 14);
      const w = typeof n.w === 'number' && n.w >= 40 ? n.w : est.w;
      const h = typeof n.h === 'number' && n.h >= 32 ? n.h : est.h;
      maxH = Math.max(maxH, h);
      return { n, id, shape, label, w, h };
    });
    const totalW = sized.reduce((acc, s) => acc + s.w, 0) + Math.max(0, sized.length - 1) * 60;
    let cursorX = 400 - totalW / 2;

    for (const s of sized) {
      const x = typeof s.n.x === 'number' ? s.n.x : Math.round(cursorX);
      const y = typeof s.n.y === 'number' ? s.n.y : cursorY + Math.round((maxH - s.h) / 2);
      cursorX += s.w + 60;
      boxes.set(s.id, { x, y, w: s.w, h: s.h });
      const colors = defaultColors(dark, s.shape);
      const bg = s.n.backgroundColor ?? colors.bg;
      const stroke = s.n.strokeColor ?? colors.stroke;
      const txtColor = s.n.backgroundColor ? pickContrastTextColor(s.n.backgroundColor, colors.text) : colors.text;
      out.push({
        id: s.id,
        type: s.shape,
        x,
        y,
        width: s.w,
        height: s.h,
        strokeColor: stroke,
        backgroundColor: bg,
        fillStyle: 'solid',
        strokeWidth: 1.5,
        roughness: 0,
        roundness: s.shape === 'rectangle' ? { type: 3 } : null,
        label: {
          text: s.label,
          fontSize: s.shape === 'diamond' ? 13 : 14,
          fontFamily: 2,
          strokeColor: txtColor,
          textAlign: 'center',
          verticalAlign: 'middle',
        },
      });
    }
    cursorY += maxH + 72;
  }

  const arrowColor = dark ? '#94a3b8' : '#475569';
  const textColor = dark ? '#f1f5f9' : '#1e293b';

  for (const a of arrows) {
    const boxA = boxes.get(a.from);
    const boxB = boxes.get(a.to);
    if (!boxA || !boxB) continue;
    const [p1, p2] = facingEdgePoints(boxA, boxB);
    const dx = Math.round((p2[0] - p1[0]) * 10) / 10;
    const dy = Math.round((p2[1] - p1[1]) * 10) / 10;
    const lbl = a.label ? cleanMermaidLabel(a.label) : '';
    const sk: ExcalidrawSkeleton = {
      type: 'arrow',
      x: Math.round(p1[0] * 10) / 10,
      y: Math.round(p1[1] * 10) / 10,
      width: Math.max(1, Math.abs(dx)),
      height: Math.max(1, Math.abs(dy)),
      points: [
        [0, 0],
        [dx, dy],
      ],
      strokeColor: a.strokeColor ?? arrowColor,
      strokeWidth: 1.5,
      strokeStyle: a.dashed ? 'dashed' : 'solid',
      roughness: 0,
      roundness: null,
      startArrowhead: null,
      endArrowhead: 'arrow',
      ...(a.from !== a.to ? { start: { id: a.from }, end: { id: a.to } } : {}),
    };
    if (lbl) {
      sk.label = { text: lbl, fontSize: 13, fontFamily: 2, strokeColor: textColor };
    }
    out.push(sk);
  }

  return out;
}
