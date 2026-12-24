/** Pure geometry & line-range helpers for the MergeDiff left-gutter "+" review trigger. */

export const GUTTER_PLUS_SIZE_PX = 17;

export interface GutterLineRange {
  fromLine: number;
  toLine: number;
}

export interface GutterPlusPositionInput {
  gutterLeft: number;
  gutterWidth: number;
  boxLeft: number;
  boxTop: number;
  scrollTopEdge: number;
  scrollBottomEdge: number;
  lineTopViewport: number;
  lineHeight?: number;
  btnSize?: number;
}

export interface GutterPlusPosition {
  top: number;
  left: number;
}

/** Clamp and order a 1-based line range within `[1, maxLine]`. */
export function normalizeLineRange(startLine: number, endLine: number, maxLine: number): GutterLineRange {
  const safeMax = Math.max(1, Math.floor(maxLine || 1));
  const a = Math.max(1, Math.min(safeMax, Math.floor(startLine || 1)));
  const b = Math.max(1, Math.min(safeMax, Math.floor(endLine || 1)));
  return a <= b ? { fromLine: a, toLine: b } : { fromLine: b, toLine: a };
}

/** Extend an existing line range with a Shift+Click line target (GitHub PR / Orca semantics). */
export function extendRangeWithShift(existing: GutterLineRange, clickedLine: number, maxLine: number): GutterLineRange {
  const safeMax = Math.max(1, Math.floor(maxLine || 1));
  const target = Math.max(1, Math.min(safeMax, Math.floor(clickedLine || 1)));
  const norm = normalizeLineRange(existing.fromLine, existing.toLine, safeMax);
  if (target < norm.fromLine) return { fromLine: target, toLine: norm.toLine };
  if (target > norm.toLine) return { fromLine: norm.fromLine, toLine: target };
  return { fromLine: norm.fromLine, toLine: target };
}

/**
 * Position the left-gutter "+" trigger strictly inside the dedicated `.cm-comment-gutter` track,
 * never spilling into the code text area and hiding when scrolled outside the visible viewport.
 */
export function computeGutterPlusPosition(input: GutterPlusPositionInput): GutterPlusPosition | null {
  const btnSize = input.btnSize ?? GUTTER_PLUS_SIZE_PX;
  if (input.gutterWidth <= 0 || btnSize <= 0) return null;
  const lineH = Math.max(btnSize, input.lineHeight ?? 20);
  // Align with the first visual line (handles wrapped multi-line blocks cleanly without centering mid-paragraph).
  const firstLineH = Math.min(lineH, 24);
  const topViewport = input.lineTopViewport + Math.max(0, Math.round((firstLineH - btnSize) / 2));
  if (topViewport < input.scrollTopEdge - 2 || topViewport + btnSize > input.scrollBottomEdge + 2) {
    return null;
  }
  const offsetX = Math.max(0, Math.floor((input.gutterWidth - btnSize) / 2));
  const maxOffsetX = Math.max(0, Math.floor(input.gutterWidth - btnSize));
  const left = Math.round(input.gutterLeft - input.boxLeft + Math.min(offsetX, maxOffsetX));
  const top = Math.round(topViewport - input.boxTop);
  return { top, left };
}

/** Format a compact `filename:line` or `filename:from-to` anchor label for the inline comment header. */
export function formatCommentLoc(filename: string, fromLine: number, toLine: number): string {
  const lo = Math.min(fromLine, toLine);
  const hi = Math.max(fromLine, toLine);
  return lo === hi ? `${filename}:${lo}` : `${filename}:${lo}-${hi}`;
}

/** Pick the filename matching the commented diff side (supports file comparison and renames). */
export function resolveCommentFilename(
  side: 'a' | 'b' | 'del-file',
  filename: string,
  sideAFilename?: string,
  sideBFilename?: string,
): string {
  return side === 'a' || side === 'del-file' ? (sideAFilename ?? filename) : (sideBFilename ?? filename);
}

export interface DeletedChunkSpan {
  fromA: number;
  toA: number;
  fromB: number;
}

/**
 * Match a unified `.cm-deletedChunk` widget's DOM position to its diff chunk index.
 * Priority: exact deletion chunk (`ch.fromA < ch.toA && ch.fromB === pos`), falling back to
 * an EOF deletion chunk (`ch.fromB > docLen`) when the widget is mounted at clamped `docLen`.
 */
export function matchDeletedChunkIndex(chunks: readonly DeletedChunkSpan[], pos: number, docLen: number): number {
  const exact = chunks.findIndex((ch) => ch.fromA < ch.toA && ch.fromB === pos);
  if (exact >= 0) return exact;
  if (pos === docLen) {
    return chunks.findIndex((ch) => ch.fromA < ch.toA && ch.fromB > docLen);
  }
  return -1;
}

/** Check whether a draft comment's side can remain anchored in the current MergeDiff mode. */
export function isCommentDraftCompatible(
  side: 'a' | 'b' | 'del-file',
  mode: { emptyReadOnly: boolean; deletedFile: boolean; split: boolean },
): boolean {
  if (mode.emptyReadOnly) return false;
  if (mode.deletedFile) return side === 'del-file';
  if (side === 'del-file') return false;
  if (!mode.split && side === 'a') return false;
  return true;
}
