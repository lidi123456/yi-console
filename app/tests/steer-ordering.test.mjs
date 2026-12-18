import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  itemSeq,
  mergeAnchoredLiveItems,
  partitionLiveSegments,
  resolveAnchoredServerTs,
} from '../src/chatLivePlacement.ts';
import { liveIdMatches } from '../src/sessionStream.ts';
import { recordOrphanGateway } from '../src/gatewayFold.ts';
import { createCompactTracker } from '../src/compactTimeline.ts';

const meta = (overrides = {}) => ({
  seq: 1,
  afterSeq: 10,
  startedAt: 1_000_005_000,
  startedAtServer: true,
  truncated: false,
  contiguous: true,
  ...overrides,
});

describe('chatLivePlacement & steer ordering guards', () => {
  test('normal streaming with bgdone/plan/memory/bot_interaction keeps anchored empty and returns exact shown reference', () => {
    const shown = [
      { k: 'user', key: 'e10', seq: 10 },
      { k: 'bgdone', key: 'e11', seq: 11 },
      { k: 'plan', key: 'p12', seq: 12 },
      { k: 'memory', key: 'e13', ev: { seq: 13 } },
      { k: 'bot_interaction', key: 'e14', seq: 14, ev: { seq: 14 } },
    ];
    const live = new Map([['s1', '| col1 | col2 |\n| --- | --- |\n| a | b |']]);
    const liveMeta = new Map([['s1', meta({ afterSeq: 10 })]]);

    const part = partitionLiveSegments({
      maxUserSeq: 10,
      live,
      liveMeta,
      clockOffsetMs: 0,
    });
    assert.equal(part.anchored.length, 0);
    assert.equal(part.tailText, '| col1 | col2 |\n| --- | --- |\n| a | b |');

    const effective = mergeAnchoredLiveItems(shown, part.anchored, {
      clippedOlder: false,
      toItem: (seg) => ({ k: seg.kind, key: seg.key, seq: seg.afterSeq }),
    });
    assert.equal(effective, shown, 'fast path must return exact shown array reference');
  });

  test('in-place mutable Map updates are reflected immediately on subsequent partition calls', () => {
    const live = new Map();
    const liveMeta = new Map();
    live.set('s1', 'Part 1');
    liveMeta.set('s1', meta({ afterSeq: 10, seq: 1 }));

    const p1 = partitionLiveSegments({ maxUserSeq: 12, live, liveMeta });
    assert.equal(p1.anchored.length, 1);
    assert.equal(p1.anchored[0].text, 'Part 1');

    // Mutate the exact same Map instances in place (same object identity).
    live.set('s1', 'Part 1 + more');
    liveMeta.set('s1', meta({ afterSeq: 10, seq: 2 }));
    const p2 = partitionLiveSegments({ maxUserSeq: 12, live, liveMeta });
    assert.equal(p2.anchored[0].text, 'Part 1 + more');

    live.delete('s1');
    liveMeta.delete('s1');
    const p3 = partitionLiveSegments({ maxUserSeq: 12, live, liveMeta });
    assert.equal(p3.anchored.length, 0);
    assert.equal(p3.tailText, '');
  });

  test('resolveAnchoredServerTs stays strictly in daemon server clock domain under non-zero clockOffsetMs', () => {
    // Server clock ahead by +5 minutes
    const serverStamped = meta({ startedAt: 1_000_005_000, startedAtServer: true });
    assert.equal(resolveAnchoredServerTs(serverStamped, 300_000), 1_000_005_000);
    assert.equal(resolveAnchoredServerTs(serverStamped, -300_000), 1_000_005_000);

    // Local-stamped fallback converts back to server clock via +clockOffsetMs
    const localStamped = meta({ startedAt: 1_000_000_000, startedAtServer: false });
    assert.equal(resolveAnchoredServerTs(localStamped, 300_000), 1_000_300_000);
    assert.equal(resolveAnchoredServerTs(localStamped, -300_000), 999_700_000);

    // Local-stamped without known clockOffsetMs returns undefined (never mixes local clock into server timeline)
    assert.equal(resolveAnchoredServerTs(localStamped, undefined), undefined);
  });

  test('liveIdMatches attaches async_question base id to :sealN suffix in exact parameter order', () => {
    assert.equal(liveIdMatches('item_42', 'item_42:seal1'), true);
    assert.equal(liveIdMatches('item_42', 'item_42:seal2'), true);
    assert.equal(liveIdMatches('item_42:seal1', 'item_42'), false);
  });

  test('recordOrphanGateway and CompactTracker preserve initial seq on in-place updates', () => {
    const items = [];
    const pending = [];
    recordOrphanGateway(items, pending, {
      kind: 'computer_use',
      seq: 40,
      ts: 4000,
      actionId: 'act-1',
      tool: 'screenshot',
      status: 'completed',
      durationMs: 120,
      images: [{ id: 'img1', mimeType: 'image/png' }],
    });
    assert.equal(items.length, 1);
    assert.equal(items[0].seq, 40);

    // Later update with higher seq must keep initial seq=40 so timeline position never shifts.
    recordOrphanGateway(items, pending, {
      kind: 'computer_use',
      seq: 55,
      ts: 5500,
      actionId: 'act-1',
      tool: 'screenshot',
      status: 'completed',
      durationMs: 250,
      images: [{ id: 'img1', mimeType: 'image/png' }],
    });
    assert.equal(items.length, 1);
    assert.equal(items[0].seq, 40);
    assert.equal(itemSeq(items[0]), 40);

    const tracker = createCompactTracker(false);
    const startItem = tracker.onCompact('e60', {
      kind: 'compact',
      seq: 60,
      ts: 6000,
      phase: 'start',
      trigger: 'manual',
    });
    assert.equal(startItem?.seq, 60);
    tracker.onCompact('e65', {
      kind: 'compact',
      seq: 65,
      ts: 6500,
      phase: 'done',
      trigger: 'manual',
    });
    assert.equal(startItem?.seq, 60);
    assert.equal(itemSeq(startItem), 60);
  });

  test('whitespace-only live segments neither create anchored items nor suppress waiting/thinking via trim', () => {
    const live = new Map([
      ['pre', '\n\n  '],
      ['post', '  \n'],
    ]);
    const liveMeta = new Map([
      ['pre', meta({ afterSeq: 10 })],
      ['post', meta({ afterSeq: 20 })],
    ]);
    const liveThinking = new Map([
      ['th-pre', '   '],
      ['th-post', '\t\n'],
    ]);
    const liveThinkingMeta = new Map([
      ['th-pre', meta({ afterSeq: 10 })],
      ['th-post', meta({ afterSeq: 20 })],
    ]);

    const part = partitionLiveSegments({
      maxUserSeq: 20,
      live,
      liveMeta,
      liveThinking,
      liveThinkingMeta,
    });
    assert.equal(part.anchored.length, 0);
    assert.equal(part.tailText.trim(), '');
    assert.equal(part.tailThought.trim(), '');
  });

  test('itemSeq extracts positive seq across all 19 timeline item kinds', () => {
    const samples = [
      { k: 'desktop', seq: 1, ev: { seq: 1 } },
      { k: 'user', seq: 2 },
      { k: 'text', seq: 3 },
      { k: 'thinking', seq: 4 },
      { k: 'tool', seq: 5 },
      { k: 'perm', seq: 6 },
      { k: 'plan', seq: 7 },
      { k: 'note', seq: 8 },
      { k: 'bgdone', seq: 9 },
      { k: 'compact', seq: 10, ev: { seq: 10 } },
      { k: 'limit', seq: 11, hit: { seq: 11 }, last: { seq: 12 } },
      { k: 'handoff', ev: { seq: 13 } },
      { k: 'account_switched', ev: { seq: 14 } },
      { k: 'memory', ev: { seq: 15 } },
      { k: 'console_action', seq: 16, ev: { seq: 16 } },
      { k: 'connector_offer', ev: { seq: 17 } },
      { k: 'bot_memory_receipt', ev: { seq: 18 } },
      { k: 'bot_interaction', seq: 19, ev: { seq: 19 } },
      { k: 'turn', seq: 20 },
    ];
    assert.equal(samples.length, 19);
    for (let i = 0; i < samples.length; i++) {
      assert.equal(itemSeq(samples[i]), samples[i].seq ?? samples[i].ev?.seq);
    }
    // Fallback paths when top-level seq is omitted
    assert.equal(itemSeq({ k: 'limit', hit: { seq: 31 }, last: { seq: 35 } }), 31);
    assert.equal(itemSeq({ k: 'limit', last: { seq: 35 } }), 35);
    assert.equal(itemSeq({ k: 'desktop', ev: { seq: 42 } }), 42);
  });

  test('older-daemon fallback anchors pre-steer live text and thinking strictly before steer user bubble and respects pagination clipping', () => {
    const shown = [
      { k: 'user', key: 'e100', seq: 100 },
      { k: 'tool', key: 'e180', seq: 180 },
      { k: 'user', key: 'e181', seq: 181 },
    ];
    const live = new Map([
      ['s1', 'Completed environment checks. Please confirm before proceeding.'],
    ]);
    const liveMeta = new Map([
      ['s1', meta({ afterSeq: 180, startedAt: 1_700_000_050_000 })],
    ]);
    const liveThinking = new Map([['t1', 'Inspecting cluster state']]);
    const liveThinkingMeta = new Map([
      ['t1', meta({ afterSeq: 180, startedAt: 1_700_000_040_000 })],
    ]);

    const part = partitionLiveSegments({
      maxUserSeq: 181,
      live,
      liveMeta,
      liveThinking,
      liveThinkingMeta,
    });
    assert.deepEqual(
      part.anchored.map((s) => `${s.kind}:${s.id}`),
      ['thinking:t1', 'text:s1'],
    );
    assert.equal(part.tailText, '');
    assert.equal(part.tailThought, '');

    const merged = mergeAnchoredLiveItems(shown, part.anchored, {
      clippedOlder: false,
      toItem: (seg) => ({ k: seg.kind, key: seg.key, seq: seg.afterSeq }),
    });
    assert.deepEqual(
      merged.map((x) => `${x.k}:${x.key}`),
      ['user:e100', 'tool:e180', 'thinking:live-think-t1', 'text:live-text-s1', 'user:e181'],
    );

    // Pagination clipping: when clippedOlder === true and segment afterSeq < firstShownSeq, drop it cleanly.
    const clippedShown = [
      { k: 'tool', key: 'e200', seq: 200 },
      { k: 'user', key: 'e205', seq: 205 },
    ];
    const clipped = mergeAnchoredLiveItems(clippedShown, part.anchored, {
      clippedOlder: true,
      toItem: (seg) => ({ k: seg.kind, key: seg.key, seq: seg.afterSeq }),
    });
    assert.equal(clipped, clippedShown);

    // When clippedOlder === false and afterSeq < firstShownSeq, anchor before the first shown item.
    const unclipped = mergeAnchoredLiveItems(clippedShown, part.anchored, {
      clippedOlder: false,
      toItem: (seg) => ({ k: seg.kind, key: seg.key, seq: seg.afterSeq }),
    });
    assert.deepEqual(
      unclipped.map((x) => x.key),
      ['live-think-t1', 'live-text-s1', 'e200', 'e205'],
    );
  });

  test('consecutive two steers order anchored segments and tail text strictly monotonically', () => {
    const shown = [
      { k: 'user', key: 'e1', seq: 1 },
      { k: 'user', key: 'e5', seq: 5 },
      { k: 'user', key: 'e10', seq: 10 },
    ];
    const live = new Map([
      ['s1', 'Text 1'],
      ['s2', 'Text 2'],
      ['s3', 'Text 3'],
    ]);
    const liveMeta = new Map([
      ['s1', meta({ afterSeq: 1, startedAt: 1000 })],
      ['s2', meta({ afterSeq: 5, startedAt: 2000 })],
      ['s3', meta({ afterSeq: 10, startedAt: 3000 })],
    ]);
    const part = partitionLiveSegments({ maxUserSeq: 10, live, liveMeta });
    assert.deepEqual(
      part.anchored.map((x) => x.text),
      ['Text 1', 'Text 2'],
    );
    assert.equal(part.tailText, 'Text 3');
    const merged = mergeAnchoredLiveItems(shown, part.anchored, {
      clippedOlder: false,
      toItem: (seg) => ({ k: 'text', key: seg.key, seq: seg.afterSeq }),
    });
    assert.deepEqual(
      merged.map((x) => x.key),
      ['e1', 'live-text-s1', 'e5', 'live-text-s2', 'e10'],
    );
  });
});
