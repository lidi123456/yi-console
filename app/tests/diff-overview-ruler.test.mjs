import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  bucketRulerMarks,
  computeActiveChunkIndex,
  computeViewportSlider,
  findHitChunkIndex,
  findHitReview,
  scrollTopFromTrackClick,
  shouldShowDiffMarks,
} from '../src/diffOverviewModel.ts';

function makeChunk(index, opts = {}) {
  return {
    index,
    topRatio: opts.topRatio ?? index * 0.15,
    heightRatio: opts.heightRatio ?? 0.04,
    hasDel: opts.hasDel ?? true,
    hasAdd: opts.hasAdd ?? true,
    fromLine: opts.fromLine ?? index * 20 + 1,
    toLine: opts.toLine ?? index * 20 + 4,
    added: opts.added ?? 3,
    deleted: opts.deleted ?? 2,
    docTop: opts.docTop ?? index * 400,
    docBottom: opts.docBottom ?? index * 400 + 80,
  };
}

describe('diffOverviewModel', () => {
  test('shouldShowDiffMarks hides empty, identical, and whole-file one-sided diffs', () => {
    assert.equal(shouldShowDiffMarks(0, 100, 100), false);
    assert.equal(shouldShowDiffMarks(1, 0, 100), false);
    assert.equal(shouldShowDiffMarks(1, 100, 0), false);
    assert.equal(shouldShowDiffMarks(1, 100, 120), true);
  });

  test('bucketRulerMarks keeps 1-to-1 marks under cap and buckets dense diffs', () => {
    const small = [makeChunk(0), makeChunk(1), makeChunk(2)];
    const mapped = bucketRulerMarks(small, 500, 200);
    assert.equal(mapped.length, 3);
    assert.equal(mapped[1].chunkIndex, 1);
    assert.deepEqual(mapped[1].chunkIndices, [1]);

    const dense = Array.from({ length: 500 }, (_, i) =>
      makeChunk(i, {
        topRatio: i / 500,
        heightRatio: 0.001,
        hasDel: i % 2 === 0,
        hasAdd: i % 3 === 0,
        fromLine: i + 1,
        toLine: i + 1,
        added: i % 3 === 0 ? 1 : 0,
        deleted: i % 2 === 0 ? 1 : 0,
      }),
    );
    const bucketed = bucketRulerMarks(dense, 400, 200);
    assert.ok(bucketed.length > 0 && bucketed.length <= 200);
    const coveredCount = bucketed.reduce((sum, m) => sum + m.chunkIndices.length, 0);
    assert.equal(coveredCount, 500);
    assert.ok(bucketed.some((m) => m.hasDel && m.hasAdd && m.chunkIndices.length > 1));
  });

  test('findHitReview locates closest review tick within tolerance including clamped boundaries', () => {
    const reviews = [
      { id: 'r0', line: 1, severity: 'high', topRatio: 0 },
      { id: 'r1', line: 20, severity: 'high', topRatio: 0.2 },
      { id: 'r2', line: 80, severity: 'medium', topRatio: 0.8 },
      { id: 'r3', line: 200, severity: 'low', topRatio: 1 },
    ];
    assert.equal(findHitReview(reviews, 0, 500, 4)?.id, 'r0');
    assert.equal(findHitReview(reviews, 103, 500, 4)?.id, 'r1');
    assert.equal(findHitReview(reviews, 402, 500, 4)?.id, 'r2');
    assert.equal(findHitReview(reviews, 500, 500, 4)?.id, 'r3');
    assert.equal(findHitReview(reviews, 250, 500, 4), null);
  });

  test('findHitChunkIndex respects 3px minimum height, edge distance priority, and bottom clamping', () => {
    const chunks = [
      makeChunk(0, { topRatio: 0.1, heightRatio: 0 }), // 0-height pure deletion at y=50..53
      makeChunk(1, { topRatio: 0.2, heightRatio: 0.32 }), // tall hunk y=100..260
      makeChunk(2, { topRatio: 0.524, heightRatio: 0 }), // adjacent 3px hunk y=262..265
      makeChunk(3, { topRatio: 0.999, heightRatio: 0 }), // EOF clamped to y=497..500
    ];
    assert.equal(findHitChunkIndex(chunks, 55, 500, 4), 0);
    // Inside tall hunk near its bottom edge (259px) must hit chunk 1 (edgeDist=0), not chunk 2 (edgeDist=3)
    assert.equal(findHitChunkIndex(chunks, 259, 500, 4), 1);
    assert.equal(findHitChunkIndex(chunks, 263, 500, 4), 2);
    assert.equal(findHitChunkIndex(chunks, 498, 500, 4), 3);
    assert.equal(findHitChunkIndex(chunks, 495, 500, 4), 3);
    assert.equal(findHitChunkIndex(chunks, 350, 500, 4), -1);
  });

  test('computeActiveChunkIndex prefers visible cursor chunk then viewport anchor', () => {
    const chunks = [
      makeChunk(0, { docTop: 100, docBottom: 160 }),
      makeChunk(1, { docTop: 500, docBottom: 580 }),
      makeChunk(2, { docTop: 1200, docBottom: 1280 }),
    ];
    assert.equal(computeActiveChunkIndex([], 0, 400, null), -1);
    assert.equal(computeActiveChunkIndex(chunks, 450, 400, 520), 1);
    assert.equal(computeActiveChunkIndex(chunks, 450, 400, null), 1);
    // Scrolled between chunk 1 and chunk 2 with neither visible: falls back to last chunk above anchor
    assert.equal(computeActiveChunkIndex(chunks, 700, 300, null), 1);
    // Above first chunk
    assert.equal(computeActiveChunkIndex(chunks, 0, 50, null), 0);
  });

  test('computeViewportSlider and scrollTopFromTrackClick map scroll metrics accurately', () => {
    assert.deepEqual(computeViewportSlider(0, 400, 400, 300), {
      topPx: 0,
      heightPx: 300,
      scrollable: false,
    });
    const mid = computeViewportSlider(1000, 2500, 500, 500, 20);
    assert.equal(mid.scrollable, true);
    assert.equal(mid.heightPx, 100);
    assert.equal(mid.topPx, 200);

    const tiny = computeViewportSlider(0, 50000, 200, 400, 20);
    assert.equal(tiny.heightPx, 20);

    assert.equal(scrollTopFromTrackClick(0, 2500, 500, 500), 0);
    assert.equal(scrollTopFromTrackClick(250, 2500, 500, 500), 1000);
    assert.equal(scrollTopFromTrackClick(500, 2500, 500, 500), 2000);
  });
});
