import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  formatPromptFullTime,
  formatPromptTime,
  orderPromptsNewestFirst,
  shouldShowPromptFullDetail,
} from '../src/promptNavHelpers.ts';

describe('promptNavHelpers', () => {
  test('orderPromptsNewestFirst returns reverse monotonic seq order without mutating input', () => {
    assert.deepEqual(orderPromptsNewestFirst([]), []);

    const one = [{ seq: 10, ts: 1000 }];
    assert.deepEqual(orderPromptsNewestFirst(one), [{ seq: 10, ts: 1000 }]);

    // Even when timestamps tie or suffer host clock skew, ordering stays strictly newest-first by seq.
    const input = [
      { seq: 2, ts: 5000, label: 'first' },
      { seq: 7, ts: 4000, label: 'second' },
      { seq: 12, ts: 4000, label: 'third' },
    ];
    const snapshot = [...input];
    const ordered = orderPromptsNewestFirst(input);

    assert.deepEqual(input, snapshot, 'input array must not be mutated');
    assert.deepEqual(
      ordered.map((x) => x.seq),
      [12, 7, 2],
    );
  });

  test('formatPromptTime formats today as HH:mm, same-year earlier days as MM-DD, and prior years as YYYY-MM-DD', () => {
    assert.equal(formatPromptTime(0), '');
    assert.equal(formatPromptTime(Number.NaN), '');

    const nowMs = new Date(2026, 11, 1, 15, 20).getTime();
    const todayMorning = new Date(2026, 11, 1, 9, 5).getTime();
    const yesterday = new Date(2026, 10, 30, 23, 45).getTime();
    const earlySameYear = new Date(2026, 0, 8, 8, 2).getTime();
    const prevYear = new Date(2025, 11, 31, 22, 10).getTime();

    assert.equal(formatPromptTime(todayMorning, nowMs), '09:05');
    assert.equal(formatPromptTime(yesterday, nowMs), '11-30');
    assert.equal(formatPromptTime(earlySameYear, nowMs), '01-08');
    assert.equal(formatPromptTime(prevYear, nowMs), '2025-12-31');
  });

  test('formatPromptFullTime formats YYYY-MM-DD HH:mm and handles empty timestamps', () => {
    assert.equal(formatPromptFullTime(0), '');
    assert.equal(formatPromptFullTime(Number.NaN), '');

    const ts = new Date(2026, 2, 7, 6, 4).getTime();
    assert.equal(formatPromptFullTime(ts), '2026-03-07 06:04');
  });

  test('shouldShowPromptFullDetail shows detail only for single-prompt, truncated, multi-line, ref, or image prompts', () => {
    const plain = { displayText: '拉下远程 main 的代码看下有没有冲突', refs: [], images: 0 };

    // Single-prompt session always reveals detail/actions block
    assert.equal(shouldShowPromptFullDetail(plain, false, 1), true);
    assert.equal(shouldShowPromptFullDetail(plain, false, 0), true);

    // Multi-prompt short single-line plain text skips redundant detail block
    assert.equal(shouldShowPromptFullDetail(plain, false, 5), false);

    // Multi-prompt triggers detail when truncated, multi-line, carrying refs, or carrying images
    assert.equal(shouldShowPromptFullDetail(plain, true, 5), true);
    assert.equal(
      shouldShowPromptFullDetail({ displayText: '第一行\n第二行', refs: [], images: 0 }, false, 5),
      true,
    );
    assert.equal(
      shouldShowPromptFullDetail({ displayText: 'check ref', refs: [{ id: 'r1' }], images: 0 }, false, 5),
      true,
    );
    assert.equal(
      shouldShowPromptFullDetail({ displayText: 'check image', refs: [], images: 1 }, false, 5),
      true,
    );
  });
});
