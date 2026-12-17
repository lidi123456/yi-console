import { useLayoutEffect, useRef, useState, type CSSProperties, type RefObject } from 'react';
import { computeAnchoredPopoverPos, type AnchoredPopoverPos } from '../browserPopoverPos';
import { notifyNativeWebOverlaysChanged } from './NativeWeb';

export type AnchorTarget = RefObject<HTMLElement | null> | (() => HTMLElement | null);

function resolveAnchor(anchor: AnchorTarget): HTMLElement | null {
  return typeof anchor === 'function' ? anchor() : anchor.current;
}

/**
 * Computes viewport-clamped `position: fixed` coordinates for a popover portaled to `document.body`.
 * - Escapes `overflow-x: auto` clipping on `.wb-bar` while keeping Windows Native WebView2 cutout holes exact.
 * - Tracks layout shifts when sidebars/drawers/resizers or toolbar siblings move the anchor without resizing it.
 * - Filters capture-phase scroll events to ancestors of the anchor and notifies NativeWeb only when the
 *   popover rect actually changes, preserving NativeWeb's 6-frame throttle during unrelated scrolling.
 */
export function useAnchoredPopover(
  open: boolean,
  anchor: AnchorTarget,
  popRef: RefObject<HTMLElement | null>,
  opts: { align?: 'left' | 'right'; gap?: number; margin?: number; anchorKey?: string | null } = {},
): CSSProperties {
  const align = opts.align ?? 'right';
  const gap = opts.gap ?? 6;
  const margin = opts.margin ?? 8;
  const anchorKey = opts.anchorKey ?? null;
  const anchorRef = useRef(anchor);
  anchorRef.current = anchor;
  const stableRef = typeof anchor === 'function' ? null : anchor;
  const [pos, setPos] = useState<AnchoredPopoverPos | null>(null);

  useLayoutEffect(() => {
    if (!open) {
      setPos(null);
      return;
    }

    let lastSig = '';
    const place = () => {
      const a = resolveAnchor(anchorRef.current);
      const p = popRef.current;
      if (!a || !p) return;
      const ar = a.getBoundingClientRect();
      if (ar.width <= 0 && ar.height <= 0) return;
      const pr = p.getBoundingClientRect();
      const pw = Math.round(pr.width || p.offsetWidth);
      const ph = Math.round(pr.height || p.offsetHeight);
      const next = computeAnchoredPopoverPos({
        anchor: { left: ar.left, right: ar.right, top: ar.top, bottom: ar.bottom },
        pop: { width: pw, height: ph },
        viewport: { width: window.innerWidth, height: window.innerHeight },
        align,
        gap,
        margin,
      });
      const sig = `${next.left},${next.top},${pw},${ph}`;
      if (sig === lastSig) return;
      lastSig = sig;
      setPos((old) => (old && old.left === next.left && old.top === next.top ? old : next));
      notifyNativeWebOverlaysChanged();
    };

    place();

    const a = resolveAnchor(anchorRef.current);
    const p = popRef.current;
    const bar = a?.closest('.wb-bar, .bs-bm-bar') ?? null;
    const mainPane = a?.closest('.bs-main, .wb, .main') ?? null;
    const pageShell = a?.closest('.bs-page, .file-panel, .app-body') ?? null;

    const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(place) : null;
    if (ro) {
      const observed = new Set<Element>();
      for (const node of [a, p, bar, mainPane, pageShell]) {
        if (node && !observed.has(node)) {
          observed.add(node);
          ro.observe(node);
        }
      }
    }

    // Track toolbar sibling insertions/removals or class/style toggles that shift the anchor horizontally
    let mo: MutationObserver | null = null;
    if (typeof MutationObserver !== 'undefined' && bar) {
      mo = new MutationObserver(place);
      mo.observe(bar, { childList: true, subtree: true, attributes: true, attributeFilter: ['class', 'style'] });
    }

    const onScroll = (e: Event) => {
      const curAnchor = resolveAnchor(anchorRef.current);
      if (!curAnchor) return;
      const target = e.target;
      if (target === document || target === window || (target instanceof Node && target.contains(curAnchor))) {
        place();
      }
    };

    window.addEventListener('resize', place);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      ro?.disconnect();
      mo?.disconnect();
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', onScroll, true);
      if (lastSig) notifyNativeWebOverlaysChanged();
    };
  }, [open, stableRef, popRef, align, gap, margin, anchorKey]);

  return pos ? { top: `${pos.top}px`, left: `${pos.left}px` } : { visibility: 'hidden', top: 0, left: 0 };
}
