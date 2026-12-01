export interface DiffRulerChunk {
  index: number;
  topRatio: number;
  heightRatio: number;
  hasDel: boolean;
  hasAdd: boolean;
  fromLine: number;
  toLine: number;
  added: number;
  deleted: number;
  docTop: number;
  docBottom: number;
}

export interface DiffRulerReview {
  id: string;
  line: number;
  severity: 'high' | 'medium' | 'low';
  title?: string;
  topRatio: number;
}

export interface RenderedDiffMark {
  key: string;
  chunkIndex: number;
  chunkIndices: number[];
  topPct: number;
  heightPct: number;
  hasDel: boolean;
  hasAdd: boolean;
  fromLine: number;
  toLine: number;
  added: number;
  deleted: number;
}

export interface DiffRulerStats {
  activeIndex: number;
  total: number;
}

export interface ViewportSliderMetrics {
  topPx: number;
  heightPx: number;
  scrollable: boolean;
}

function clamp01(v: number): number {
  if (!Number.isFinite(v)) return 0;
  return Math.max(0, Math.min(1, v));
}

/** Hide diff bars when both sides are identical or when the entire file is purely added/deleted. */
export function shouldShowDiffMarks(chunkCount: number, docALength: number, docBLength: number): boolean {
  return chunkCount > 0 && docALength > 0 && docBLength > 0;
}

/** Map diff chunks into rendered percentage marks, bucketing into vertical bins when dense. */
export function bucketRulerMarks(
  chunks: readonly DiffRulerChunk[],
  trackHeightPx: number,
  maxMarks = 200,
): RenderedDiffMark[] {
  if (!chunks.length) return [];
  const cap = Math.max(1, Math.floor(maxMarks));
  if (chunks.length <= cap) {
    return chunks.map((c) => ({
      key: `c-${c.index}`,
      chunkIndex: c.index,
      chunkIndices: [c.index],
      topPct: clamp01(c.topRatio) * 100,
      heightPct: clamp01(c.heightRatio) * 100,
      hasDel: c.hasDel,
      hasAdd: c.hasAdd,
      fromLine: c.fromLine,
      toLine: c.toLine,
      added: c.added,
      deleted: c.deleted,
    }));
  }

  const safeTrack = Math.max(1, trackHeightPx);
  const binSizePx = Math.max(2, safeTrack / cap);

  interface BinAcc {
    bin: number;
    chunkIndex: number;
    chunkIndices: number[];
    minTopPx: number;
    maxBottomPx: number;
    hasDel: boolean;
    hasAdd: boolean;
    fromLine: number;
    toLine: number;
    added: number;
    deleted: number;
  }

  const bins = new Map<number, BinAcc>();
  for (const c of chunks) {
    const topRatio = clamp01(c.topRatio);
    const heightRatio = Math.max(0, clamp01(c.heightRatio));
    const topPx = topRatio * safeTrack;
    const bottomPx = Math.min(safeTrack, Math.max(topPx, (topRatio + heightRatio) * safeTrack));
    const clampedTop = topPx >= safeTrack ? Math.max(0, safeTrack - 0.001) : topPx;
    const bin = Math.min(cap - 1, Math.max(0, Math.floor(clampedTop / binSizePx)));
    const existing = bins.get(bin);
    if (!existing) {
      bins.set(bin, {
        bin,
        chunkIndex: c.index,
        chunkIndices: [c.index],
        minTopPx: topPx,
        maxBottomPx: bottomPx,
        hasDel: c.hasDel,
        hasAdd: c.hasAdd,
        fromLine: c.fromLine,
        toLine: c.toLine,
        added: c.added,
        deleted: c.deleted,
      });
    } else {
      existing.chunkIndices.push(c.index);
      existing.minTopPx = Math.min(existing.minTopPx, topPx);
      existing.maxBottomPx = Math.max(existing.maxBottomPx, bottomPx);
      existing.hasDel = existing.hasDel || c.hasDel;
      existing.hasAdd = existing.hasAdd || c.hasAdd;
      existing.fromLine = Math.min(existing.fromLine, c.fromLine);
      existing.toLine = Math.max(existing.toLine, c.toLine);
      existing.added += c.added;
      existing.deleted += c.deleted;
    }
  }

  return Array.from(bins.values())
    .sort((a, b) => a.bin - b.bin)
    .map((b) => ({
      key: `b-${b.bin}`,
      chunkIndex: b.chunkIndex,
      chunkIndices: b.chunkIndices,
      topPct: clamp01(b.minTopPx / safeTrack) * 100,
      heightPct: clamp01((b.maxBottomPx - b.minTopPx) / safeTrack) * 100,
      hasDel: b.hasDel,
      hasAdd: b.hasAdd,
      fromLine: b.fromLine,
      toLine: b.toLine,
      added: b.added,
      deleted: b.deleted,
    }));
}

/** Find the closest review marker within `tolerancePx` of a track Y coordinate. */
export function findHitReview(
  reviews: readonly DiffRulerReview[],
  clickY: number,
  trackHeightPx: number,
  tolerancePx = 4,
): DiffRulerReview | null {
  if (!reviews.length || trackHeightPx <= 0) return null;
  let best: DiffRulerReview | null = null;
  let bestDist = Infinity;
  for (const r of reviews) {
    const rawY = clamp01(r.topRatio) * trackHeightPx;
    const centerY = trackHeightPx >= 2 ? Math.max(1, Math.min(trackHeightPx - 1, rawY)) : rawY;
    const dist = Math.abs(centerY - clickY);
    if (dist <= tolerancePx && dist < bestDist) {
      bestDist = dist;
      best = r;
    }
  }
  return best;
}

/** Find the chunk index hit by a ruler click (accounting for the 3px minimum mark height, edge clamping, and hit tolerance). */
export function findHitChunkIndex(
  chunks: readonly DiffRulerChunk[],
  clickY: number,
  trackHeightPx: number,
  tolerancePx = 4,
): number {
  if (!chunks.length || trackHeightPx <= 0) return -1;
  let bestIdx = -1;
  let bestEdgeDist = Infinity;
  let bestCenterDist = Infinity;
  for (const c of chunks) {
    const rawTopPx = clamp01(c.topRatio) * trackHeightPx;
    const topPx = Math.min(rawTopPx, Math.max(0, trackHeightPx - 3));
    const bottomPx = Math.min(trackHeightPx, rawTopPx + Math.max(0, clamp01(c.heightRatio)) * trackHeightPx);
    const visualBottomPx = Math.min(trackHeightPx, Math.max(topPx + 3, bottomPx));
    if (clickY >= topPx - tolerancePx && clickY <= visualBottomPx + tolerancePx) {
      const edgeDist = clickY < topPx ? topPx - clickY : clickY > visualBottomPx ? clickY - visualBottomPx : 0;
      const centerDist = Math.abs(clickY - (topPx + visualBottomPx) / 2);
      if (edgeDist < bestEdgeDist || (edgeDist === bestEdgeDist && centerDist < bestCenterDist)) {
        bestEdgeDist = edgeDist;
        bestCenterDist = centerDist;
        bestIdx = c.index;
      }
    }
  }
  return bestIdx;
}

/** Resolve the active diff hunk index from cursor position and visible viewport scroll bounds. */
export function computeActiveChunkIndex(
  chunks: readonly DiffRulerChunk[],
  scrollTop: number,
  clientHeight: number,
  cursorDocY: number | null,
): number {
  if (!chunks.length) return -1;
  const viewTop = scrollTop;
  const viewBottom = scrollTop + Math.max(0, clientHeight);
  const overlapsViewport = (c: DiffRulerChunk) => c.docBottom >= viewTop && c.docTop <= viewBottom;

  if (cursorDocY != null && Number.isFinite(cursorDocY)) {
    let bestCursorIdx = -1;
    let bestCursorDist = Infinity;
    for (const c of chunks) {
      if (cursorDocY >= c.docTop - 2 && cursorDocY <= c.docBottom + 2 && overlapsViewport(c)) {
        const dist = Math.abs(cursorDocY - (c.docTop + c.docBottom) / 2);
        if (dist < bestCursorDist) {
          bestCursorDist = dist;
          bestCursorIdx = c.index;
        }
      }
    }
    if (bestCursorIdx >= 0) return bestCursorIdx;
  }

  const anchorY = scrollTop + Math.min(Math.max(0, clientHeight) * 0.3, 160);
  const visible = chunks.filter(overlapsViewport);
  if (visible.length > 0) {
    let best = visible[0];
    let bestEdgeDist = Infinity;
    let bestCenterDist = Infinity;
    for (const c of visible) {
      const edgeDist = anchorY < c.docTop ? c.docTop - anchorY : anchorY > c.docBottom ? anchorY - c.docBottom : 0;
      const centerDist = Math.abs((c.docTop + c.docBottom) / 2 - anchorY);
      if (edgeDist < bestEdgeDist || (edgeDist === bestEdgeDist && centerDist < bestCenterDist)) {
        best = c;
        bestEdgeDist = edgeDist;
        bestCenterDist = centerDist;
      }
    }
    return best.index;
  }

  let lastBefore = -1;
  for (const c of chunks) {
    if (c.docTop <= anchorY) lastBefore = c.index;
  }
  return lastBefore >= 0 ? lastBefore : chunks[0].index;
}

/** Compute pixel position and height of the overview ruler's translucent viewport slider. */
export function computeViewportSlider(
  scrollTop: number,
  scrollHeight: number,
  clientHeight: number,
  trackHeightPx: number,
  minSliderPx = 20,
): ViewportSliderMetrics {
  if (trackHeightPx <= 0 || clientHeight <= 0 || scrollHeight <= clientHeight + 1) {
    return { topPx: 0, heightPx: Math.max(0, trackHeightPx), scrollable: false };
  }
  const effMin = Math.min(minSliderPx, trackHeightPx);
  const heightPx = Math.max(effMin, Math.min(trackHeightPx, (clientHeight / scrollHeight) * trackHeightPx));
  const maxScroll = Math.max(1, scrollHeight - clientHeight);
  const ratio = clamp01(scrollTop / maxScroll);
  const topPx = ratio * (trackHeightPx - heightPx);
  return { topPx, heightPx, scrollable: true };
}

/** Convert a ruler track click Y coordinate into a centered document scrollTop value. */
export function scrollTopFromTrackClick(
  clickY: number,
  scrollHeight: number,
  clientHeight: number,
  trackHeightPx: number,
): number {
  const maxScroll = Math.max(0, scrollHeight - clientHeight);
  if (trackHeightPx <= 0 || maxScroll <= 0) return 0;
  const ratio = clamp01(clickY / trackHeightPx);
  const target = ratio * scrollHeight - clientHeight / 2;
  return Math.max(0, Math.min(maxScroll, target));
}
