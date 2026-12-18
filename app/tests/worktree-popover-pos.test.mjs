import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  WORKTREE_POPOVER_EDGE_MARGIN,
  WORKTREE_POPOVER_GAP,
  WORKTREE_POPOVER_MIN_ANCHORED_HEIGHT,
  WORKTREE_POPOVER_TARGET_HEIGHT,
  WORKTREE_POPOVER_WIDTH,
  computeWorktreePopoverLayout,
  measureWorktreePopoverLayout,
} from '../src/worktreePopoverPos.ts';

function rectBounds(style, vh) {
  const height = style.height ?? 0;
  const top = style.top !== undefined ? style.top : vh - (style.bottom ?? 0) - height;
  const bottom = top + height;
  return { top, bottom, left: style.left ?? 0, right: (style.left ?? 0) + (style.width ?? 0) };
}

describe('worktreePopoverPos', () => {
  test('desktop-above-default places 400px popover above anchor with 6px gap', () => {
    const anchor = { left: 520, top: 540, bottom: 568 };
    const res = computeWorktreePopoverLayout({
      anchor,
      viewport: { width: 1440, height: 900 },
    });
    assert.equal(res.mobile, false);
    assert.equal(res.side, 'above');
    assert.deepEqual(res.style, {
      left: 520,
      bottom: 366,
      width: WORKTREE_POPOVER_WIDTH,
      height: WORKTREE_POPOVER_TARGET_HEIGHT,
      maxHeight: WORKTREE_POPOVER_TARGET_HEIGHT,
    });
    const b = rectBounds(res.style, 900);
    assert.equal(b.top, 134);
    assert.ok(b.top >= WORKTREE_POPOVER_EDGE_MARGIN);
    assert.equal(b.bottom, anchor.top - WORKTREE_POPOVER_GAP);
  });

  test('desktop-below-when-top-tight opens below anchor when above space is insufficient', () => {
    const res = computeWorktreePopoverLayout({
      anchor: { left: 520, top: 120, bottom: 148 },
      viewport: { width: 1440, height: 800 },
    });
    assert.equal(res.mobile, false);
    assert.equal(res.side, 'below');
    assert.deepEqual(res.style, {
      left: 520,
      top: 154,
      width: 348,
      height: 400,
      maxHeight: 400,
    });
    const b = rectBounds(res.style, 800);
    assert.equal(b.bottom, 554);
    assert.ok(b.bottom <= 800 - WORKTREE_POPOVER_EDGE_MARGIN);
  });

  test('desktop-above-preferred-at-320 keeps above placement at the 320px preference boundary', () => {
    const res = computeWorktreePopoverLayout({
      anchor: { left: 400, top: 334, bottom: 362 },
      viewport: { width: 1440, height: 900 },
    });
    assert.equal(res.mobile, false);
    assert.equal(res.side, 'above');
    assert.deepEqual(res.style, {
      left: 400,
      bottom: 572,
      width: 348,
      height: 320,
      maxHeight: 320,
    });
    const b = rectBounds(res.style, 900);
    assert.equal(b.top, 8);
  });

  test('locked-side-prevents-flip-above-220 keeps locked above side when height stays >= 220px', () => {
    const res = computeWorktreePopoverLayout({
      anchor: { left: 400, top: 304, bottom: 332 },
      viewport: { width: 1440, height: 760 },
      lockedSide: 'above',
    });
    assert.equal(res.mobile, false);
    assert.equal(res.side, 'above');
    assert.deepEqual(res.style, {
      left: 400,
      bottom: 462,
      width: 348,
      height: 290,
      maxHeight: 290,
    });
  });

  test('locked-side-hysteresis-and-flip-at-220-boundary honors 220px threshold and 24px hysteresis', () => {
    // At exactly availBelow === availAbove + 24 (234 === 210 + 24), stays locked on above (fallback clamped)
    const hold = computeWorktreePopoverLayout({
      anchor: { left: 400, top: 224, bottom: 252 },
      viewport: { width: 1440, height: 500 },
      lockedSide: 'above',
    });
    assert.equal(hold.side, 'above');
    assert.deepEqual(hold.style, {
      left: 400,
      top: 8,
      width: 348,
      height: 400,
      maxHeight: 400,
    });

    // When availBelow exceeds availAbove + 24 (319 > 185 + 24), flips cleanly to below
    const flipBelow = computeWorktreePopoverLayout({
      anchor: { left: 400, top: 199, bottom: 227 },
      viewport: { width: 1440, height: 560 },
      lockedSide: 'above',
    });
    assert.equal(flipBelow.side, 'below');
    assert.deepEqual(flipBelow.style, {
      left: 400,
      top: 233,
      width: 348,
      height: 319,
      maxHeight: 319,
    });
    assert.equal(rectBounds(flipBelow.style, 560).bottom, 552);

    // Symmetric check for lockedSide: 'below' flipping back to 'above'
    const flipAbove = computeWorktreePopoverLayout({
      anchor: { left: 400, top: 360, bottom: 388 },
      viewport: { width: 1440, height: 560 },
      lockedSide: 'below',
    });
    assert.equal(flipAbove.side, 'above');
    assert.equal(flipAbove.style.height, 346);
    assert.ok(rectBounds(flipAbove.style, 560).top >= 8);
  });

  test('short-viewport-never-overflows fits 228px height cleanly inside 1280x480', () => {
    const res = computeWorktreePopoverLayout({
      anchor: { left: 400, top: 210, bottom: 238 },
      viewport: { width: 1280, height: 480 },
    });
    assert.equal(res.mobile, false);
    assert.equal(res.side, 'below');
    assert.deepEqual(res.style, {
      left: 400,
      top: 244,
      width: 348,
      height: 228,
      maxHeight: 228,
    });
    const b = rectBounds(res.style, 480);
    assert.ok(b.top >= 8 && b.bottom <= 472);
    assert.ok(res.style.height >= WORKTREE_POPOVER_MIN_ANCHORED_HEIGHT);
  });

  test('extreme-short-viewport-fallback clamps inside viewport when both sides are under 220px', () => {
    const res = computeWorktreePopoverLayout({
      anchor: { left: 300, top: 150, bottom: 178 },
      viewport: { width: 1000, height: 320 },
    });
    assert.equal(res.mobile, false);
    assert.equal(res.side, 'above');
    assert.deepEqual(res.style, {
      left: 300,
      top: 8,
      width: 348,
      height: 304,
      maxHeight: 304,
    });
    const b = rectBounds(res.style, 320);
    assert.equal(b.top, 8);
    assert.equal(b.bottom, 312);
  });

  test('scrolled-offscreen-bottom-clamps-bottom-and-height prevents off-screen clipping', () => {
    const normal = computeWorktreePopoverLayout({
      anchor: { left: 400, top: 510, bottom: 538 },
      viewport: { width: 1280, height: 500 },
    });
    assert.equal(normal.side, 'above');
    assert.equal(normal.style.bottom, 8);
    assert.equal(normal.style.height, 400);
    assert.equal(rectBounds(normal.style, 500).top, 92);

    const short = computeWorktreePopoverLayout({
      anchor: { left: 400, top: 420, bottom: 448 },
      viewport: { width: 1280, height: 350 },
    });
    assert.equal(short.side, 'above');
    assert.equal(short.style.bottom, 8);
    assert.equal(short.style.height, 334);
    assert.equal(rectBounds(short.style, 350).top, 8);
  });

  test('scrolled-offscreen-top-clamps-top-and-height flips and clamps top to 8px', () => {
    const res = computeWorktreePopoverLayout({
      anchor: { left: 400, top: -48, bottom: -20 },
      viewport: { width: 1280, height: 500 },
      lockedSide: 'above',
    });
    assert.equal(res.side, 'below');
    assert.equal(res.style.top, 8);
    assert.equal(res.style.height, 400);
    const b = rectBounds(res.style, 500);
    assert.equal(b.top, 8);
    assert.equal(b.bottom, 408);
    assert.ok(b.bottom <= 492);
  });

  test('narrow-desktop-920x760 clamps right edge cleanly without switching to mobile', () => {
    const res = computeWorktreePopoverLayout({
      anchor: { left: 600, top: 460, bottom: 488 },
      viewport: { width: 920, height: 760 },
    });
    assert.equal(res.mobile, false);
    assert.equal(res.side, 'above');
    assert.deepEqual(res.style, {
      left: 564,
      bottom: 306,
      width: 348,
      height: 400,
      maxHeight: 400,
    });
    const b = rectBounds(res.style, 760);
    assert.equal(b.right, 912);
    assert.equal(b.top, 54);
  });

  test('horizontal-clamp-and-integer-rounding outputs integers within safe bounds', () => {
    const rightClamped = computeWorktreePopoverLayout({
      anchor: { left: 1200, top: 500, bottom: 528 },
      viewport: { width: 1280, height: 800 },
    });
    assert.equal(rightClamped.style.left, 924);

    const fractional = computeWorktreePopoverLayout({
      anchor: { left: 543.67, top: 512.34, bottom: 540.34 },
      viewport: { width: 1280.6, height: 800.4 },
    });
    for (const [k, v] of Object.entries(fractional.style)) {
      if (v !== undefined) {
        assert.equal(Number.isInteger(v), true, `style.${k} must be an integer (got ${v})`);
      }
    }
    const b = rectBounds(fractional.style, 800.4);
    assert.ok(b.left >= 8 && b.right <= 1280.6 - 8);
    assert.ok(b.top >= 8 && b.bottom <= 800.4 - 8);
  });

  test('mobile-breakpoint-and-landscape-667x375 delegates layout to mobile sheet CSS', () => {
    for (const viewport of [
      { width: 760, height: 844 },
      { width: 390, height: 844 },
      { width: 667, height: 375 },
    ]) {
      const res = computeWorktreePopoverLayout({
        anchor: { left: 120, top: 200, bottom: 234 },
        viewport,
        lockedSide: 'above',
      });
      assert.deepEqual(res, { mobile: true, side: null, style: {} });
    }
  });

  test('measureWorktreePopoverLayout-guards handles SSR, disconnected, 0x0, and connected anchors', () => {
    const validAnchor = {
      isConnected: true,
      getBoundingClientRect: () => ({ left: 520, top: 540, bottom: 568, width: 160, height: 28 }),
    };

    assert.deepEqual(measureWorktreePopoverLayout(validAnchor, null), { side: null, style: null });
    assert.deepEqual(measureWorktreePopoverLayout(null, { width: 1440, height: 900 }), { side: null, style: null });
    assert.deepEqual(
      measureWorktreePopoverLayout(
        {
          isConnected: false,
          getBoundingClientRect: () => ({ left: 520, top: 540, bottom: 568, width: 160, height: 28 }),
        },
        { width: 1440, height: 900 },
      ),
      { side: null, style: null },
    );
    assert.deepEqual(
      measureWorktreePopoverLayout(
        {
          isConnected: true,
          getBoundingClientRect: () => ({ left: 0, top: 0, bottom: 0, width: 0, height: 0 }),
        },
        { width: 1440, height: 900 },
      ),
      { side: null, style: null },
    );
    assert.deepEqual(measureWorktreePopoverLayout(validAnchor, { width: 1440, height: 900 }), {
      side: 'above',
      style: {
        left: 520,
        bottom: 366,
        width: 348,
        height: 400,
        maxHeight: 400,
      },
    });
  });
});
