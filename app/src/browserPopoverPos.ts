export interface AnchoredPopoverInput {
  anchor: { left: number; right: number; top: number; bottom: number };
  pop: { width: number; height: number };
  viewport: { width: number; height: number };
  align?: 'left' | 'right';
  gap?: number;
  margin?: number;
}

export interface AnchoredPopoverPos {
  left: number;
  top: number;
}

/**
 * Compute viewport-clamped `position: fixed` coordinates for a popover anchored below a toolbar control.
 * Escapes `overflow-x: auto` clipping on `.wb-bar` and stays directly under `document.body` so
 * Windows Native WebView2 `SetWindowRgn` hole-cutting always carves the exact popover rect.
 */
export function computeAnchoredPopoverPos({
  anchor,
  pop,
  viewport,
  align = 'right',
  gap = 6,
  margin = 8,
}: AnchoredPopoverInput): AnchoredPopoverPos {
  const vw = Math.max(0, viewport.width);
  const vh = Math.max(0, viewport.height);
  const pw = Math.max(0, pop.width);
  const ph = Math.max(0, pop.height);

  const rawLeft = align === 'left' ? anchor.left : anchor.right - pw;
  const maxLeft = Math.max(margin, vw - pw - margin);
  const left = Math.max(margin, Math.min(rawLeft, maxLeft));

  const belowTop = anchor.bottom + gap;
  let top = belowTop;
  if (ph > 0 && belowTop + ph > vh - margin) {
    const aboveTop = anchor.top - gap - ph;
    const spaceBelow = vh - anchor.bottom - gap - margin;
    const spaceAbove = anchor.top - gap - margin;
    if (aboveTop >= margin && spaceAbove > spaceBelow) {
      top = aboveTop;
    } else {
      top = Math.max(margin, vh - ph - margin);
    }
  }

  return {
    left: Math.round(left),
    top: Math.round(top),
  };
}
