// Pure geometry, URL validation, and pointer-trigger helpers for the
// Feishu-style floating Notes selection toolbar (`NoteSelectionBar`).

export interface RectBox {
  left: number;
  right: number;
  top: number;
  bottom: number;
}

export interface SelectionLines {
  firstLine: RectBox;
  lastLine: RectBox;
  lineCount: number;
  spanHeight: number;
}

export interface SelectionPointerHint {
  /** Viewport X where pointer released */
  endX: number;
  /** Viewport Y where pointer released */
  endY: number;
  /** Drag or release side: 'down' (bottom end) or 'up' (top end) */
  direction: 'down' | 'up';
}

export interface SelectionBarPosition {
  left: number;
  top: number;
  placement: 'above' | 'below';
}

export interface LastPointerDown {
  ts: number;
  x: number;
  y: number;
  count: number;
}

const LINE_Y_TOLERANCE = 5;
const SHORT_SELECTION_MAX_HEIGHT = 104;
const MULTI_CLICK_WINDOW_MS = 500;
const MULTI_CLICK_MAX_DIST = 8;

/** Calm post-mouseup delay (ms) before revealing the floating bar so quick copy/replace never flashes (Feishu-style). */
export const SELECTION_BAR_REVEAL_DELAY_MS = 300;

/**
 * Track consecutive clicks from `pointerdown` events because `PointerEvent.detail` is always 0
 * per the W3C Pointer Events specification. Falls back to native `detail` when >= 2.
 */
export function computeClickCount(
  prev: LastPointerDown | null,
  now: number,
  x: number,
  y: number,
  nativeDetail = 0,
): LastPointerDown {
  if (nativeDetail >= 2) {
    return { ts: now, x, y, count: nativeDetail };
  }
  const consecutive =
    prev !== null &&
    now - prev.ts <= MULTI_CLICK_WINDOW_MS &&
    Math.hypot(x - prev.x, y - prev.y) <= MULTI_CLICK_MAX_DIST;
  return {
    ts: now,
    x,
    y,
    count: consecutive ? prev.count + 1 : 1,
  };
}

/**
 * Merge raw DOM/editor selection client rects into visual lines that intersect
 * the visible scroll viewport, returning the first and last visible lines.
 */
export function mergeSelectionLineRects(
  rects: readonly RectBox[],
  viewportTop: number,
  viewportBottom: number,
): SelectionLines | null {
  const visible = rects.filter(
    (r) =>
      Number.isFinite(r.left) &&
      Number.isFinite(r.right) &&
      Number.isFinite(r.top) &&
      Number.isFinite(r.bottom) &&
      r.right - r.left > 0.5 &&
      r.bottom - r.top > 0.5 &&
      r.bottom > viewportTop + 1 &&
      r.top < viewportBottom - 1,
  );
  if (visible.length === 0) return null;

  const sorted = [...visible].sort((a, b) => (Math.abs(a.top - b.top) <= LINE_Y_TOLERANCE ? a.left - b.left : a.top - b.top));

  const lines: RectBox[] = [];
  for (const r of sorted) {
    const cur = lines[lines.length - 1];
    if (!cur) {
      lines.push({ left: r.left, right: r.right, top: r.top, bottom: r.bottom });
      continue;
    }
    const curMid = (cur.top + cur.bottom) / 2;
    const rMid = (r.top + r.bottom) / 2;
    const minH = Math.min(cur.bottom - cur.top, r.bottom - r.top);
    const sameLine = Math.abs(rMid - curMid) <= Math.max(LINE_Y_TOLERANCE, minH * 0.55);
    if (sameLine) {
      cur.left = Math.min(cur.left, r.left);
      cur.right = Math.max(cur.right, r.right);
      cur.top = Math.min(cur.top, r.top);
      cur.bottom = Math.max(cur.bottom, r.bottom);
    } else {
      lines.push({ left: r.left, right: r.right, top: r.top, bottom: r.bottom });
    }
  }

  const firstLine = lines[0];
  const lastLine = lines[lines.length - 1];
  const spanHeight = Math.max(0, lastLine.bottom - firstLine.top);
  return { firstLine, lastLine, lineCount: lines.length, spanHeight };
}

/**
 * Infer whether the user's pointer ended at the upper or lower edge of a selection.
 * Uses vertical drag delta when dragging across lines, falling back to midpoint comparison
 * for zero-delta multi-line gestures (such as triple-clicking a wrapped paragraph).
 */
export function inferSelectionDirection(
  startY: number,
  endY: number,
  lines: SelectionLines,
): 'up' | 'down' {
  if (endY < startY - 4) return 'up';
  if (endY > startY + 4) return 'down';
  const midY = (lines.firstLine.top + lines.lastLine.bottom) / 2;
  return endY <= midY ? 'up' : 'down';
}

/**
 * Compute exact top-left viewport coordinates for a fixed floating selection bar
 * without relying on `transform: translateX(-50%)` (which triggers CSS shrink-to-fit
 * collapse near the right edge of the viewport).
 *
 * Positioning rules (Feishu Docs style):
 * - Single-line selection: prefer above the selected line; flip below if near the top bar.
 * - Multi-line selection (>= 2 lines): follow the pointer release end — below the last line
 *   when dragging top-to-bottom, above the first line when dragging bottom-to-top.
 * - Horizontal alignment: centered on normal/short selections; on wide selections wider than
 *   the bar, tracks the pointer release X while staying aligned within the selected span,
 *   then clamps strictly inside the active pane bounds.
 */
export function computeSelectionBarPosition(input: {
  lines: SelectionLines;
  barWidth: number;
  barHeight: number;
  bounds: RectBox;
  viewportWidth?: number;
  pointer?: SelectionPointerHint;
  gap?: number;
  margin?: number;
}): SelectionBarPosition {
  const { lines, barWidth, barHeight, bounds, pointer } = input;
  const gap = input.gap ?? 10;
  const margin = input.margin ?? 10;
  const vPad = 6;
  const vw = input.viewportWidth ?? (typeof window !== 'undefined' ? window.innerWidth : bounds.right);

  const aboveTop = lines.firstLine.top - barHeight - gap;
  const belowTop = lines.lastLine.bottom + gap;
  const fitsAbove = aboveTop >= bounds.top + vPad;
  const fitsBelow = belowTop + barHeight <= bounds.bottom - vPad;

  const isMultiLine = lines.lineCount >= 2;
  const preferBelow = isMultiLine
    ? pointer
      ? pointer.direction === 'down'
      : lines.spanHeight > SHORT_SELECTION_MAX_HEIGHT
    : false;

  let placement: 'above' | 'below';
  let top: number;
  let anchorLine: RectBox;

  if (!preferBelow) {
    if (fitsAbove) {
      placement = 'above';
      top = aboveTop;
      anchorLine = lines.firstLine;
    } else if (fitsBelow) {
      placement = 'below';
      top = belowTop;
      anchorLine = lines.lastLine;
    } else {
      placement = 'below';
      top = Math.max(bounds.top + vPad, Math.min(bounds.top + 8, bounds.bottom - barHeight - vPad));
      anchorLine = lines.firstLine;
    }
  } else {
    if (fitsBelow) {
      placement = 'below';
      top = belowTop;
      anchorLine = lines.lastLine;
    } else if (fitsAbove) {
      placement = 'above';
      top = aboveTop;
      anchorLine = lines.firstLine;
    } else {
      placement = 'above';
      top = Math.max(bounds.top + vPad, Math.min(bounds.top + 8, bounds.bottom - barHeight - vPad));
      anchorLine = lines.firstLine;
    }
  }

  const lineWidth = Math.max(0, anchorLine.right - anchorLine.left);
  const lineCenterX = (anchorLine.left + anchorLine.right) / 2;
  let targetCenterX = lineCenterX;
  if (pointer && Number.isFinite(pointer.endX) && lineWidth > barWidth) {
    const minAnchorCenter = anchorLine.left + barWidth / 2;
    const maxAnchorCenter = anchorLine.right - barWidth / 2;
    targetCenterX = Math.max(minAnchorCenter, Math.min(pointer.endX, maxAnchorCenter));
  }

  // Clamp inside active pane when wide enough; fall back to full viewport width on narrow split panes
  const paneFits = bounds.right - bounds.left >= barWidth + margin * 2;
  const clampLeft = paneFits ? bounds.left : 0;
  const clampRight = paneFits ? bounds.right : Math.max(vw, bounds.right);
  const minLeft = clampLeft + margin;
  const maxLeft = Math.max(minLeft, clampRight - barWidth - margin);
  const left = Math.max(minLeft, Math.min(targetCenterX - barWidth / 2, maxLeft));

  return {
    left: Math.round(left),
    top: Math.round(top),
    placement,
  };
}

/**
 * Normalize a user-entered link URL for inline formatting.
 * Rejects whitespace, protocol-relative URLs (`//...`), empty scheme targets, and unsafe schemes;
 * prepends `https://` to valid bare domains.
 */
export function normalizeLinkUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed || /\s/.test(trimmed)) return null;
  if (trimmed.startsWith('//')) return null;
  if (/^(?:javascript|data|vbscript|file):/i.test(trimmed)) return null;

  if (/^https?:\/\//i.test(trimmed)) {
    try {
      const parsed = new URL(trimmed);
      return parsed.hostname ? trimmed : null;
    } catch {
      return null;
    }
  }
  if (/^(?:mailto|tel):/i.test(trimmed)) {
    const rest = trimmed.slice(trimmed.indexOf(':') + 1);
    return rest.length > 0 ? trimmed : null;
  }
  if (trimmed.startsWith('#')) {
    return trimmed.length > 1 ? trimmed : null;
  }
  if (/^(?:\/(?!\/)|\.\.?\/)/.test(trimmed)) {
    return trimmed;
  }
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(trimmed)) return null;

  try {
    const candidate = `https://${trimmed}`;
    const parsed = new URL(candidate);
    return parsed.hostname ? candidate : null;
  } catch {
    return null;
  }
}

/** Format a normalized URL safely as a Markdown link destination (angle-wrapping parentheses per CommonMark). */
export function formatMarkdownLinkDest(href: string): string {
  if (!/[()<>]/.test(href)) return href;
  return `<${href.replace(/</g, '%3C').replace(/>/g, '%3E')}>`;
}

/**
 * Decide whether a completed pointer selection should reveal the floating toolbar.
 * Avoids accidental flicker from 1-character micro-drags while allowing deliberate single-char
 * drags/double-clicks and any 2+ character selection.
 */
export function shouldTriggerPointerSelection(
  text: string,
  opts: { dragDistance: number; clickCount: number },
): boolean {
  const trimmed = text.trim();
  if (!trimmed) return false;
  if (trimmed.length >= 2) return true;
  const deliberate = opts.clickCount >= 2 || opts.dragDistance >= 6;
  return deliberate && /[\p{L}\p{N}]/u.test(trimmed);
}

/**
 * Intersect the active editor pane / scroll viewport with the browser window to obtain
 * safe clamping bounds for fixed floating toolbars.
 */
export function getSelectionBounds(rootEl: HTMLElement | null): RectBox {
  const vw = typeof window !== 'undefined' ? window.innerWidth : 1280;
  const vh = typeof window !== 'undefined' ? window.innerHeight : 800;
  const paneRect = rootEl?.closest('.note-doc-pane')?.getBoundingClientRect();
  const scrollRect = rootEl?.closest('.ne-doc-scroll')?.getBoundingClientRect();

  const left = Math.max(0, paneRect ? paneRect.left : 0);
  const right = Math.min(vw, paneRect ? paneRect.right : vw);
  const top = Math.max(0, scrollRect ? scrollRect.top : paneRect ? paneRect.top : 0);
  const bottom = Math.min(vh, scrollRect ? scrollRect.bottom : paneRect ? paneRect.bottom : vh);

  return {
    left,
    right: Math.max(left + 120, right),
    top,
    bottom: Math.max(top + 80, bottom),
  };
}

/**
 * Read accurate visible selection line boxes from the native DOM Selection when it falls
 * inside `container`, falling back to editor coordinate boxes when needed.
 */
export function readDomSelectionLines(
  container: HTMLElement | null,
  bounds: RectBox,
  fallbackRects?: readonly RectBox[],
): SelectionLines | null {
  if (typeof window !== 'undefined' && container) {
    const sel = window.getSelection();
    if (sel && sel.rangeCount > 0 && !sel.isCollapsed) {
      const range = sel.getRangeAt(0);
      const ancestor = range.commonAncestorContainer;
      const inContainer =
        container.contains(ancestor) ||
        (ancestor.nodeType === 1 && (ancestor as HTMLElement).contains(container));
      if (inContainer) {
        const rawRects = Array.from(range.getClientRects()).map((r) => ({
          left: r.left,
          right: r.right,
          top: r.top,
          bottom: r.bottom,
        }));
        const merged = mergeSelectionLineRects(rawRects, bounds.top, bounds.bottom);
        if (merged) return merged;
      }
    }
  }
  if (fallbackRects && fallbackRects.length > 0) {
    return mergeSelectionLineRects(fallbackRects, bounds.top, bounds.bottom);
  }
  return null;
}
