import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import {
  SELECTION_BAR_REVEAL_DELAY_MS,
  computeClickCount,
  computeSelectionBarPosition,
  formatMarkdownLinkDest,
  inferSelectionDirection,
  mergeSelectionLineRects,
  normalizeLinkUrl,
  shouldTriggerPointerSelection,
} from '../src/components/notes/noteSelection.ts';

describe('mergeSelectionLineRects', () => {
  it('merges inline spans on the same visual line and separates distinct lines', () => {
    const lines = mergeSelectionLineRects(
      [
        { left: 500, right: 560, top: 300, bottom: 320 },
        { left: 562, right: 640, top: 302, bottom: 319 }, // inline code span on same line
        { left: 500, right: 580, top: 328, bottom: 348 }, // second line
      ],
      100,
      800,
    );
    assert.ok(lines);
    assert.deepEqual(lines.firstLine, { left: 500, right: 640, top: 300, bottom: 320 });
    assert.deepEqual(lines.lastLine, { left: 500, right: 580, top: 328, bottom: 348 });
    assert.equal(lines.lineCount, 2);
    assert.equal(lines.spanHeight, 48);
  });

  it('ignores zero-width rects and lines scrolled completely outside the viewport', () => {
    const lines = mergeSelectionLineRects(
      [
        { left: 400, right: 400, top: 200, bottom: 220 }, // zero-width
        { left: 400, right: 600, top: 40, bottom: 60 }, // above viewport
        { left: 420, right: 560, top: 240, bottom: 260 }, // visible
        { left: 400, right: 600, top: 820, bottom: 840 }, // below viewport
      ],
      100,
      800,
    );
    assert.ok(lines);
    assert.deepEqual(lines.firstLine, { left: 420, right: 560, top: 240, bottom: 260 });
    assert.deepEqual(lines.lastLine, { left: 420, right: 560, top: 240, bottom: 260 });
    assert.equal(lines.lineCount, 1);
    assert.equal(lines.spanHeight, 20);
  });

  it('returns null when no selection rect is visible in the scroll viewport', () => {
    assert.equal(
      mergeSelectionLineRects([{ left: 400, right: 520, top: 10, bottom: 30 }], 100, 800),
      null,
    );
  });
});

describe('computeSelectionBarPosition', () => {
  const paneBounds = { left: 340, right: 1000, top: 104, bottom: 760 };

  it('clamps right-column table selections inside pane without ever overflowing right edge', () => {
    // Reproduces selecting text in the right-hand table column near the right viewport border
    const lines = {
      firstLine: { left: 760, right: 960, top: 420, bottom: 442 },
      lastLine: { left: 760, right: 960, top: 420, bottom: 442 },
      lineCount: 1,
      spanHeight: 22,
    };
    const barWidth = 276;
    const barHeight = 36;
    const pos = computeSelectionBarPosition({
      lines,
      barWidth,
      barHeight,
      bounds: paneBounds,
    });
    assert.equal(pos.placement, 'above');
    assert.equal(pos.top, 420 - barHeight - 10);
    assert.equal(pos.left, paneBounds.right - barWidth - 10);
    assert.ok(pos.left + barWidth <= paneBounds.right - 10);
    assert.ok(pos.left >= paneBounds.left + 10);
  });

  it('clamps left-edge selections cleanly inside a split pane', () => {
    const lines = {
      firstLine: { left: 350, right: 410, top: 300, bottom: 320 },
      lastLine: { left: 350, right: 410, top: 300, bottom: 320 },
      lineCount: 1,
      spanHeight: 20,
    };
    const pos = computeSelectionBarPosition({
      lines,
      barWidth: 320,
      barHeight: 36,
      bounds: paneBounds,
    });
    assert.equal(pos.left, paneBounds.left + 10);
    assert.equal(pos.placement, 'above');
  });

  it('flips cleanly below when selection is right beneath the pane top bar', () => {
    const lines = {
      firstLine: { left: 520, right: 680, top: 118, bottom: 138 },
      lastLine: { left: 520, right: 680, top: 118, bottom: 138 },
      lineCount: 1,
      spanHeight: 20,
    };
    const pos = computeSelectionBarPosition({
      lines,
      barWidth: 300,
      barHeight: 36,
      bounds: paneBounds,
    });
    assert.equal(pos.placement, 'below');
    assert.equal(pos.top, 138 + 10);
  });

  it('anchors tall multi-line selections below the last visible line near pointer release', () => {
    const lines = {
      firstLine: { left: 450, right: 820, top: 200, bottom: 222 },
      lastLine: { left: 450, right: 620, top: 410, bottom: 432 },
      lineCount: 6,
      spanHeight: 232,
    };
    const pos = computeSelectionBarPosition({
      lines,
      barWidth: 300,
      barHeight: 36,
      bounds: paneBounds,
    });
    assert.equal(pos.placement, 'below');
    assert.equal(pos.top, 432 + 10);
  });

  it('follows pointer drag direction on multi-line selections (down -> below, up -> above)', () => {
    const twoLines = {
      firstLine: { left: 420, right: 880, top: 260, bottom: 282 },
      lastLine: { left: 420, right: 760, top: 290, bottom: 312 },
      lineCount: 2,
      spanHeight: 52,
    };
    const downPos = computeSelectionBarPosition({
      lines: twoLines,
      barWidth: 300,
      barHeight: 36,
      bounds: paneBounds,
      pointer: { endX: 740, endY: 302, direction: 'down' },
    });
    assert.equal(downPos.placement, 'below');
    assert.equal(downPos.top, 312 + 10);
    // Wide last line (340px > 300px) tracks right-end release X without sticking past selection
    assert.equal(downPos.left, 760 - 300);

    const fiveLines = {
      firstLine: { left: 420, right: 900, top: 240, bottom: 262 },
      lastLine: { left: 420, right: 800, top: 400, bottom: 422 },
      lineCount: 5,
      spanHeight: 182,
    };
    const upPos = computeSelectionBarPosition({
      lines: fiveLines,
      barWidth: 300,
      barHeight: 36,
      bounds: paneBounds,
      pointer: { endX: 440, endY: 250, direction: 'up' },
    });
    assert.equal(upPos.placement, 'above');
    assert.equal(upPos.top, 240 - 36 - 10);
    // Wide first line (480px > 300px) tracks left-end release X flush with selection start
    assert.equal(upPos.left, 420);
  });

  it('tracks pointer release X smoothly on wide single-line selections while centering short selections', () => {
    const wideLine = {
      firstLine: { left: 380, right: 960, top: 300, bottom: 322 },
      lastLine: { left: 380, right: 960, top: 300, bottom: 322 },
      lineCount: 1,
      spanHeight: 22,
    };
    const rightRelease = computeSelectionBarPosition({
      lines: wideLine,
      barWidth: 300,
      barHeight: 36,
      bounds: paneBounds,
      pointer: { endX: 930, endY: 310, direction: 'down' },
    });
    assert.equal(rightRelease.placement, 'above');
    assert.equal(rightRelease.left, 960 - 300);

    const leftRelease = computeSelectionBarPosition({
      lines: wideLine,
      barWidth: 300,
      barHeight: 36,
      bounds: paneBounds,
      pointer: { endX: 400, endY: 310, direction: 'up' },
    });
    assert.equal(leftRelease.placement, 'above');
    assert.equal(leftRelease.left, 380);

    // Short selection stays centered even if pointer released near its edge
    const shortLine = {
      firstLine: { left: 560, right: 660, top: 300, bottom: 322 },
      lastLine: { left: 560, right: 660, top: 300, bottom: 322 },
      lineCount: 1,
      spanHeight: 22,
    };
    const shortPos = computeSelectionBarPosition({
      lines: shortLine,
      barWidth: 300,
      barHeight: 36,
      bounds: paneBounds,
      pointer: { endX: 658, endY: 310, direction: 'down' },
    });
    assert.equal(shortPos.left, 610 - 150);
  });

  it('falls back to viewport width clamping on narrow split panes without overflowing window right edge', () => {
    const narrowRightPane = { left: 820, right: 1080, top: 104, bottom: 760 };
    const lines = {
      firstLine: { left: 860, right: 1020, top: 320, bottom: 342 },
      lastLine: { left: 860, right: 1020, top: 320, bottom: 342 },
      lineCount: 1,
      spanHeight: 22,
    };
    const barWidth = 300;
    const pos = computeSelectionBarPosition({
      lines,
      barWidth,
      barHeight: 36,
      bounds: narrowRightPane,
      viewportWidth: 1080,
    });
    assert.ok(pos.left + barWidth <= 1080 - 10, `expected bar right <= 1070, got ${pos.left + barWidth}`);
    assert.ok(pos.left >= 10);
  });

  it('falls back safely inside bounds when a tall selection fills the entire viewport', () => {
    const lines = {
      firstLine: { left: 420, right: 820, top: 110, bottom: 132 },
      lastLine: { left: 420, right: 820, top: 730, bottom: 752 },
      lineCount: 18,
      spanHeight: 642,
    };
    const pos = computeSelectionBarPosition({
      lines,
      barWidth: 300,
      barHeight: 36,
      bounds: paneBounds,
    });
    assert.ok(pos.top >= paneBounds.top + 6);
    assert.ok(pos.top + 36 <= paneBounds.bottom - 6);
  });
});

describe('inferSelectionDirection', () => {
  const multi = {
    firstLine: { left: 400, right: 800, top: 200, bottom: 222 },
    lastLine: { left: 400, right: 700, top: 260, bottom: 282 },
    lineCount: 3,
    spanHeight: 82,
  };

  it('detects drag direction and handles triple-click upper/lower half', () => {
    assert.equal(inferSelectionDirection(210, 270, multi), 'down');
    assert.equal(inferSelectionDirection(270, 210, multi), 'up');
    assert.equal(inferSelectionDirection(212, 212, multi), 'up');
    assert.equal(inferSelectionDirection(272, 272, multi), 'down');
  });
});

describe('computeClickCount', () => {
  it('accumulates multi-click counts when PointerEvent.detail is 0 and resets on timeout or movement', () => {
    const c1 = computeClickCount(null, 1000, 200, 300, 0);
    assert.equal(c1.count, 1);
    const c2 = computeClickCount(c1, 1250, 203, 302, 0);
    assert.equal(c2.count, 2);
    const c3 = computeClickCount(c2, 1450, 204, 301, 0);
    assert.equal(c3.count, 3);
    // Reset after > 500ms
    const slow = computeClickCount(c3, 2100, 204, 301, 0);
    assert.equal(slow.count, 1);
    // Reset after > 8px movement
    const moved = computeClickCount(c1, 1100, 220, 300, 0);
    assert.equal(moved.count, 1);
    // Preserves native detail >= 2 when provided
    const nativeDbl = computeClickCount(null, 3000, 100, 100, 2);
    assert.equal(nativeDbl.count, 2);
  });
});

describe('normalizeLinkUrl & formatMarkdownLinkDest', () => {
  it('preserves safe URLs and prepends https:// to bare domains', () => {
    assert.equal(normalizeLinkUrl('https://example.com/a'), 'https://example.com/a');
    assert.equal(normalizeLinkUrl('https://en.wikipedia.org/wiki/Rust_(lang)'), 'https://en.wikipedia.org/wiki/Rust_(lang)');
    assert.equal(normalizeLinkUrl('http://localhost:3000'), 'http://localhost:3000');
    assert.equal(normalizeLinkUrl('mailto:dev@example.com'), 'mailto:dev@example.com');
    assert.equal(normalizeLinkUrl('tel:+8613800138000'), 'tel:+8613800138000');
    assert.equal(normalizeLinkUrl('/docs/guide'), '/docs/guide');
    assert.equal(normalizeLinkUrl('./sibling'), './sibling');
    assert.equal(normalizeLinkUrl('#section-1'), '#section-1');
    assert.equal(normalizeLinkUrl('docs.feishu.cn/wiki/abc'), 'https://docs.feishu.cn/wiki/abc');
  });

  it('rejects empty targets, embedded whitespace, protocol-relative paths, and unsafe schemes', () => {
    assert.equal(normalizeLinkUrl('   '), null);
    assert.equal(normalizeLinkUrl('https://'), null);
    assert.equal(normalizeLinkUrl('http://'), null);
    assert.equal(normalizeLinkUrl('mailto:'), null);
    assert.equal(normalizeLinkUrl('tel:'), null);
    assert.equal(normalizeLinkUrl('#'), null);
    assert.equal(normalizeLinkUrl('//evil.com/path'), null);
    assert.equal(normalizeLinkUrl('https://example.com/a b'), null);
    assert.equal(normalizeLinkUrl('https://example.com/a\nfoo'), null);
    assert.equal(normalizeLinkUrl('/foo bar'), null);
    assert.equal(normalizeLinkUrl('#a b'), null);
    assert.equal(normalizeLinkUrl('javascript:alert(1)'), null);
    assert.equal(normalizeLinkUrl('JAVASCRIPT:void(0)'), null);
    assert.equal(normalizeLinkUrl('data:text/html,<h1>hi</h1>'), null);
    assert.equal(normalizeLinkUrl('file:///etc/passwd'), null);
    assert.equal(normalizeLinkUrl('not a valid url'), null);
  });

  it('wraps Markdown link destinations containing parentheses or angle brackets safely', () => {
    assert.equal(formatMarkdownLinkDest('https://example.com/ok'), 'https://example.com/ok');
    assert.equal(
      formatMarkdownLinkDest('https://en.wikipedia.org/wiki/Rust_(lang)'),
      '<https://en.wikipedia.org/wiki/Rust_(lang)>',
    );
    assert.equal(
      formatMarkdownLinkDest('https://example.com/<tag>'),
      '<https://example.com/%3Ctag%3E>',
    );
  });
});

describe('shouldTriggerPointerSelection', () => {
  it('suppresses empty text and accidental 1-character click slips', () => {
    assert.equal(shouldTriggerPointerSelection('', { dragDistance: 20, clickCount: 1 }), false);
    assert.equal(shouldTriggerPointerSelection('   \n  ', { dragDistance: 20, clickCount: 1 }), false);
    assert.equal(shouldTriggerPointerSelection('a', { dragDistance: 2, clickCount: 1 }), false);
    assert.equal(shouldTriggerPointerSelection('.', { dragDistance: 12, clickCount: 2 }), false);
  });

  it('triggers on 2+ character selections and deliberate single-word / CJK selections', () => {
    assert.equal(shouldTriggerPointerSelection('ab', { dragDistance: 10, clickCount: 1 }), true);
    assert.equal(shouldTriggerPointerSelection('api-gateway:v443335d-', { dragDistance: 40, clickCount: 1 }), true);
    assert.equal(shouldTriggerPointerSelection('好', { dragDistance: 10, clickCount: 1 }), true);
    assert.equal(shouldTriggerPointerSelection('x', { dragDistance: 0, clickCount: 2 }), true);
  });

  it('uses a calm Feishu-style post-mouseup reveal delay (~300ms)', () => {
    assert.ok(SELECTION_BAR_REVEAL_DELAY_MS >= 250 && SELECTION_BAR_REVEAL_DELAY_MS <= 350);
  });
});
