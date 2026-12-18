export type WorktreePopoverSide = 'above' | 'below';

export const WORKTREE_POPOVER_MOBILE_BP = 760;
export const WORKTREE_POPOVER_WIDTH = 348;
export const WORKTREE_POPOVER_TARGET_HEIGHT = 400;
export const WORKTREE_POPOVER_ABOVE_PREF = 320;
export const WORKTREE_POPOVER_MIN_ANCHORED_HEIGHT = 220;
export const WORKTREE_POPOVER_FLIP_HYSTERESIS = 24;
export const WORKTREE_POPOVER_GAP = 6;
export const WORKTREE_POPOVER_EDGE_MARGIN = 8;

export interface WorktreePopoverLayoutInput {
  anchor: { left: number; top: number; bottom: number; width?: number; height?: number };
  viewport: { width: number; height: number };
  lockedSide?: WorktreePopoverSide | null;
}

export interface WorktreePopoverStyle {
  left?: number;
  top?: number;
  bottom?: number;
  width?: number;
  height?: number;
  maxHeight?: number;
}

export interface WorktreePopoverLayout {
  mobile: boolean;
  side: WorktreePopoverSide | null;
  style: WorktreePopoverStyle;
}

export interface AnchorRectLike {
  left: number;
  top: number;
  bottom: number;
  width: number;
  height: number;
}

export interface AnchorLike {
  isConnected?: boolean;
  getBoundingClientRect: () => AnchorRectLike;
}

export interface MeasuredWorktreePopoverLayout {
  side: WorktreePopoverSide | null;
  style: WorktreePopoverStyle | null;
}

/**
 * Compute deterministic fixed-height coordinates for the NewSession WorktreePopover.
 * - Uses an explicit fixed `height` on desktop so async branch loading, tab switches, search filtering,
 *   and collapsible groups never shift the top interactive controls when anchored above the trigger chip.
 * - Locks placement side while open with hysteresis so minor viewport jitter never flips the popover.
 * - Clamps anchored edges and caps available heights to viewport safe bounds so scrolling the anchor
 *   near or past viewport edges never clips the popover off-screen.
 */
export function computeWorktreePopoverLayout({
  anchor,
  viewport,
  lockedSide = null,
}: WorktreePopoverLayoutInput): WorktreePopoverLayout {
  const vw = Math.max(0, viewport.width);
  const vh = Math.max(0, viewport.height);
  if (vw <= WORKTREE_POPOVER_MOBILE_BP) {
    return { mobile: true, side: null, style: {} };
  }

  const margin = WORKTREE_POPOVER_EDGE_MARGIN;
  const gap = WORKTREE_POPOVER_GAP;

  const width = Math.round(Math.min(WORKTREE_POPOVER_WIDTH, Math.max(0, vw - margin * 2)));
  const maxLeft = Math.max(margin, Math.floor(vw - width - margin));
  const left = Math.max(margin, Math.min(Math.round(anchor.left), maxLeft));

  const maxFit = Math.max(0, Math.floor(vh - margin * 2));
  const bottomAbove = Math.max(margin, Math.round(vh - anchor.top + gap));
  const topBelow = Math.max(margin, Math.round(anchor.bottom + gap));
  const availAbove = Math.max(0, Math.min(maxFit, Math.floor(vh - bottomAbove - margin)));
  const availBelow = Math.max(0, Math.min(maxFit, Math.floor(vh - topBelow - margin)));

  let side: WorktreePopoverSide;
  if (lockedSide === 'above') {
    side =
      availAbove < WORKTREE_POPOVER_MIN_ANCHORED_HEIGHT &&
      availBelow > availAbove + WORKTREE_POPOVER_FLIP_HYSTERESIS
        ? 'below'
        : 'above';
  } else if (lockedSide === 'below') {
    side =
      availBelow < WORKTREE_POPOVER_MIN_ANCHORED_HEIGHT &&
      availAbove > availBelow + WORKTREE_POPOVER_FLIP_HYSTERESIS
        ? 'above'
        : 'below';
  } else {
    side = availAbove >= WORKTREE_POPOVER_ABOVE_PREF || availAbove >= availBelow ? 'above' : 'below';
  }

  const sideAvail = side === 'above' ? availAbove : availBelow;
  if (sideAvail >= WORKTREE_POPOVER_MIN_ANCHORED_HEIGHT) {
    const height = Math.min(WORKTREE_POPOVER_TARGET_HEIGHT, sideAvail);
    return side === 'above'
      ? {
          mobile: false,
          side,
          style: { left, bottom: bottomAbove, width, height, maxHeight: height },
        }
      : {
          mobile: false,
          side,
          style: { left, top: topBelow, width, height, maxHeight: height },
        };
  }

  // Extreme short desktop viewport: neither side can fit MIN_ANCHORED_HEIGHT without clipping,
  // so clamp inside [margin, vh - margin] (allowing overlap with the trigger chip to keep rows usable).
  const height = Math.min(WORKTREE_POPOVER_TARGET_HEIGHT, maxFit);
  const rawTop = side === 'above' ? anchor.top - gap - height : anchor.bottom + gap;
  const maxTop = Math.max(margin, Math.floor(vh - margin - height));
  const top = Math.max(margin, Math.min(Math.round(rawTop), maxTop));
  return {
    mobile: false,
    side,
    style: { left, top, width, height, maxHeight: height },
  };
}

/**
 * Pure measurement wrapper shared by initial render state and layout effect updates.
 * Returns `{ side: null, style: null }` when running without a viewport, when the anchor
 * is disconnected, or before the anchor has non-zero layout dimensions.
 */
export function measureWorktreePopoverLayout(
  anchor: AnchorLike | null | undefined,
  viewport: { width: number; height: number } | null | undefined,
  lockedSide: WorktreePopoverSide | null = null,
): MeasuredWorktreePopoverLayout {
  if (!viewport || !anchor || anchor.isConnected === false) {
    return { side: null, style: null };
  }
  const ar = anchor.getBoundingClientRect();
  if (ar.width <= 0 && ar.height <= 0) {
    return { side: null, style: null };
  }
  const layout = computeWorktreePopoverLayout({
    anchor: { left: ar.left, top: ar.top, bottom: ar.bottom, width: ar.width, height: ar.height },
    viewport,
    lockedSide,
  });
  return { side: layout.side, style: layout.style };
}
