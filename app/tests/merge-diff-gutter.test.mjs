import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {
  computeGutterPlusPosition,
  extendRangeWithShift,
  formatCommentLoc,
  GUTTER_PLUS_SIZE_PX,
  isCommentDraftCompatible,
  matchDeletedChunkIndex,
  normalizeLineRange,
  resolveCommentFilename,
} from '../src/mergeDiffGutter.ts';

const appDir = path.resolve(import.meta.dirname, '..');

describe('mergeDiffGutter', () => {
  test('normalizeLineRange orders and clamps 1-based line ranges', () => {
    assert.deepEqual(normalizeLineRange(12, 8, 50), { fromLine: 8, toLine: 12 });
    assert.deepEqual(normalizeLineRange(0, 999, 25), { fromLine: 1, toLine: 25 });
    assert.deepEqual(normalizeLineRange(5, 5, 1), { fromLine: 1, toLine: 1 });
  });

  test('extendRangeWithShift expands above, below, and trims inside existing range', () => {
    assert.deepEqual(extendRangeWithShift({ fromLine: 10, toLine: 12 }, 7, 40), { fromLine: 7, toLine: 12 });
    assert.deepEqual(extendRangeWithShift({ fromLine: 10, toLine: 12 }, 18, 40), { fromLine: 10, toLine: 18 });
    assert.deepEqual(extendRangeWithShift({ fromLine: 10, toLine: 15 }, 12, 40), { fromLine: 10, toLine: 12 });
    assert.deepEqual(extendRangeWithShift({ fromLine: 10, toLine: 12 }, 999, 20), { fromLine: 10, toLine: 20 });
  });

  test('computeGutterPlusPosition stays strictly inside the gutter track and hides outside scrollport', () => {
    const pos = computeGutterPlusPosition({
      gutterLeft: 100,
      gutterWidth: 22,
      boxLeft: 85,
      boxTop: 50,
      scrollTopEdge: 50,
      scrollBottomEdge: 450,
      lineTopViewport: 140,
      lineHeight: 20,
    });
    assert.ok(pos);
    assert.ok(pos.left >= 15, `expected left >= gutter start (15), got ${pos.left}`);
    assert.ok(
      pos.left + GUTTER_PLUS_SIZE_PX <= 15 + 22,
      `expected button right edge (${pos.left + GUTTER_PLUS_SIZE_PX}) <= gutter right edge (37)`,
    );
    assert.equal(pos.top, 92);

    // Tall wrapped line anchors to first visual line rather than centering mid-paragraph.
    const wrapped = computeGutterPlusPosition({
      gutterLeft: 100,
      gutterWidth: 22,
      boxLeft: 85,
      boxTop: 50,
      scrollTopEdge: 50,
      scrollBottomEdge: 450,
      lineTopViewport: 140,
      lineHeight: 120,
    });
    assert.ok(wrapped);
    assert.ok(wrapped.top <= 95, `wrapped line trigger should stay on first line, got top=${wrapped.top}`);

    // Hidden when scrolled above or below the visible scrollport.
    assert.equal(
      computeGutterPlusPosition({
        gutterLeft: 100,
        gutterWidth: 22,
        boxLeft: 85,
        boxTop: 50,
        scrollTopEdge: 50,
        scrollBottomEdge: 450,
        lineTopViewport: 20,
      }),
      null,
    );
    assert.equal(
      computeGutterPlusPosition({
        gutterLeft: 100,
        gutterWidth: 22,
        boxLeft: 85,
        boxTop: 50,
        scrollTopEdge: 50,
        scrollBottomEdge: 450,
        lineTopViewport: 446,
      }),
      null,
    );
  });

  test('formatCommentLoc formats single-line and multi-line references', () => {
    assert.equal(formatCommentLoc('NotesView.tsx', 1882, 1882), 'NotesView.tsx:1882');
    assert.equal(formatCommentLoc('NotesView.tsx', 1882, 1884), 'NotesView.tsx:1882-1884');
    assert.equal(formatCommentLoc('NotesView.tsx', 1884, 1882), 'NotesView.tsx:1882-1884');
  });

  test('resolveCommentFilename picks side-specific filename for renames and file comparisons', () => {
    assert.equal(resolveCommentFilename('a', 'New.tsx', 'Old.tsx', 'New.tsx'), 'Old.tsx');
    assert.equal(resolveCommentFilename('del-file', 'New.tsx', 'Old.tsx', 'New.tsx'), 'Old.tsx');
    assert.equal(resolveCommentFilename('b', 'Fallback.tsx', 'Old.tsx', 'New.tsx'), 'New.tsx');
    assert.equal(resolveCommentFilename('a', 'Only.tsx'), 'Only.tsx');
  });

  test('matchDeletedChunkIndex matches mid-file and EOF deleted chunks (ch.fromB > docLen)', () => {
    const chunks = [
      { fromA: 10, toA: 10, fromB: 10 }, // pure addition (no deletion)
      { fromA: 20, toA: 35, fromB: 25 }, // mid-file deletion
      { fromA: 100, toA: 120, fromB: 91 }, // EOF deletion where docLen = 90 (fromB = docLen + 1)
    ];
    assert.equal(matchDeletedChunkIndex(chunks, 10, 90), -1, 'pure addition chunk must not match deletedChunk');
    assert.equal(matchDeletedChunkIndex(chunks, 25, 90), 1, 'exact mid-file deleted chunk matches');
    assert.equal(matchDeletedChunkIndex(chunks, 90, 90), 2, 'clamped EOF widget at docLen matches ch.fromB > docLen');
    assert.equal(matchDeletedChunkIndex(chunks, 89, 90), -1, 'non-EOF pos must not falsely match EOF deletion');
  });

  test('isCommentDraftCompatible enforces valid side/mode combinations', () => {
    assert.equal(isCommentDraftCompatible('b', { emptyReadOnly: true, deletedFile: false, split: false }), false);
    assert.equal(isCommentDraftCompatible('a', { emptyReadOnly: false, deletedFile: false, split: true }), true);
    assert.equal(isCommentDraftCompatible('a', { emptyReadOnly: false, deletedFile: false, split: false }), false);
    assert.equal(isCommentDraftCompatible('b', { emptyReadOnly: false, deletedFile: false, split: false }), true);
    assert.equal(isCommentDraftCompatible('del-file', { emptyReadOnly: false, deletedFile: true, split: false }), true);
    assert.equal(isCommentDraftCompatible('b', { emptyReadOnly: false, deletedFile: true, split: false }), false);
    assert.equal(isCommentDraftCompatible('del-file', { emptyReadOnly: false, deletedFile: false, split: false }), false);
  });

  test('regression guard: MergeDiff removes floating wp-hunk-bar overlay and wires left-gutter + inline composer + hunk menu', () => {
    const mergeDiffSrc = fs.readFileSync(path.join(appDir, 'src', 'components', 'MergeDiff.tsx'), 'utf8');
    const wsCss = fs.readFileSync(path.join(appDir, 'src', 'styles', 'file-panel-workspace.css'), 'utf8');
    const revCss = fs.readFileSync(path.join(appDir, 'src', 'styles', 'review-git.css'), 'utf8');
    const menuSrc = fs.readFileSync(path.join(appDir, 'src', 'components', 'filepanel', 'fileMenus.ts'), 'utf8');

    assert.equal(mergeDiffSrc.includes('wp-hunk-bar'), false, 'MergeDiff must not render floating wp-hunk-bar over code');
    assert.equal(wsCss.includes('.wp-hunk-bar'), false, 'file-panel-workspace.css must not keep floating .wp-hunk-bar');
    assert.equal(revCss.includes('.wp-comment-pop'), false, 'review-git.css must replace floating .wp-comment-pop with in-flow composer');

    assert.ok(mergeDiffSrc.includes('cm-comment-gutter'), 'MergeDiff must register dedicated cm-comment-gutter');
    assert.ok(mergeDiffSrc.includes('wp-gutter-plus'), 'MergeDiff must render left-gutter wp-gutter-plus trigger');
    assert.ok(mergeDiffSrc.includes('inlineComposerField'), 'MergeDiff must render inline comment composer as CM6 block widget');
    assert.ok(mergeDiffSrc.includes('commentHunk'), 'MergeDiff must expose hunk comment callback in context menu');
    assert.ok(mergeDiffSrc.includes('addHunkToChat'), 'MergeDiff must expose hunk add-to-chat callback in context menu');
    assert.ok(mergeDiffSrc.includes('copyHunk'), 'MergeDiff must expose hunk copy callback in context menu');

    assert.ok(menuSrc.includes("tx('commentDiffHunk')"), 'fileMenus must include hunk comment menu entry');
    assert.ok(menuSrc.includes("tx('addDiffHunkToChat')"), 'fileMenus must include hunk add-to-chat menu entry');
    assert.ok(menuSrc.includes("tx('copyDiffHunk')"), 'fileMenus must include hunk copy menu entry');
  });
});
