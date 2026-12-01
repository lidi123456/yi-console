import { forwardRef, Fragment, useEffect, useImperativeHandle, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../i18n';
import {
  bucketRulerMarks,
  computeViewportSlider,
  findHitChunkIndex,
  findHitReview,
  scrollTopFromTrackClick,
  type DiffRulerChunk,
  type DiffRulerReview,
  type RenderedDiffMark,
  type ViewportSliderMetrics,
} from '../diffOverviewModel';

const t = getT('diffView');

export interface DiffOverviewRulerHandle {
  syncScroll(scrollTop: number, scrollHeight: number, clientHeight: number): void;
}

export interface DiffOverviewRulerProps {
  chunks: readonly DiffRulerChunk[];
  showDiffMarks: boolean;
  reviews: readonly DiffRulerReview[];
  totalChunks: number;
  onJumpChunk: (index: number) => void;
  onJumpReview?: (id: string, line: number) => void;
  onScrubScroll: (scrollTop: number) => void;
}

function formatChunkTitle(m: RenderedDiffMark, totalChunks: number): string {
  const parts: string[] = [];
  if (m.added > 0) parts.push(`+${m.added}`);
  if (m.deleted > 0) parts.push(`-${m.deleted}`);
  const stats = parts.join(' ') || '0';
  const lines = m.fromLine === m.toLine ? `${m.fromLine}` : `${m.fromLine}-${m.toLine}`;
  return t('rulerChunkTitle', {
    index: m.chunkIndex + 1,
    total: Math.max(1, totalChunks),
    lines,
    stats,
  });
}

export const DiffOverviewRuler = forwardRef<DiffOverviewRulerHandle, DiffOverviewRulerProps>(
  function DiffOverviewRuler(
    { chunks, showDiffMarks, reviews, totalChunks, onJumpChunk, onJumpReview, onScrubScroll },
    ref,
  ) {
    useLang();
    const rulerRef = useRef<HTMLDivElement>(null);
    const sliderRef = useRef<HTMLDivElement>(null);
    const [trackHeight, setTrackHeight] = useState(400);

    const scrollStateRef = useRef({ scrollTop: 0, scrollHeight: 0, clientHeight: 0 });
    const sliderMetricsRef = useRef<ViewportSliderMetrics>({ topPx: 0, heightPx: 0, scrollable: false });

    const chunksRef = useRef(chunks);
    chunksRef.current = chunks;
    const showDiffMarksRef = useRef(showDiffMarks);
    showDiffMarksRef.current = showDiffMarks;
    const reviewsRef = useRef(reviews);
    reviewsRef.current = reviews;
    const cbRef = useRef({ onJumpChunk, onJumpReview, onScrubScroll });
    cbRef.current = { onJumpChunk, onJumpReview, onScrubScroll };
    const dragCleanupRef = useRef<(() => void) | null>(null);

    const applySlider = (heightOverride?: number) => {
      const ruler = rulerRef.current;
      const slider = sliderRef.current;
      if (!ruler || !slider) return;
      const trackH = heightOverride ?? (ruler.clientHeight || trackHeight);
      const { scrollTop, scrollHeight, clientHeight } = scrollStateRef.current;
      const metrics = computeViewportSlider(scrollTop, scrollHeight, clientHeight, trackH);
      sliderMetricsRef.current = metrics;
      if (!metrics.scrollable) {
        slider.style.opacity = '0';
        slider.style.height = '0px';
        slider.style.transform = 'translate3d(0, 0, 0)';
      } else {
        slider.style.opacity = '';
        slider.style.height = `${metrics.heightPx}px`;
        slider.style.transform = `translate3d(0, ${metrics.topPx}px, 0)`;
      }
    };

    useImperativeHandle(
      ref,
      () => ({
        syncScroll(scrollTop: number, scrollHeight: number, clientHeight: number) {
          scrollStateRef.current = { scrollTop, scrollHeight, clientHeight };
          applySlider();
        },
      }),
      // eslint-disable-next-line react-hooks/exhaustive-deps
      [trackHeight],
    );

    useEffect(() => {
      const el = rulerRef.current;
      if (!el) return;
      const update = () => {
        const h = el.clientHeight;
        if (h > 0) {
          setTrackHeight((prev) => (Math.abs(prev - h) >= 2 ? h : prev));
          applySlider(h);
        }
      };
      update();
      const ro = new ResizeObserver(update);
      ro.observe(el);
      return () => {
        ro.disconnect();
      };
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, []);

    useEffect(() => {
      return () => {
        dragCleanupRef.current?.();
        dragCleanupRef.current = null;
      };
    }, []);

    const marks = useMemo(
      () => (showDiffMarks ? bucketRulerMarks(chunks, trackHeight) : []),
      [showDiffMarks, chunks, trackHeight],
    );

    const handlePointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
      if (e.button !== 0) return;
      if (dragCleanupRef.current) {
        if (e.pointerType !== 'mouse') return;
        dragCleanupRef.current();
      }
      const ruler = rulerRef.current;
      if (!ruler) return;
      e.preventDefault();
      e.stopPropagation();

      const activePointerId = e.pointerId;
      const rect = ruler.getBoundingClientRect();
      const trackH = Math.max(1, rect.height);
      const startY = e.clientY;
      const localY = Math.max(0, Math.min(trackH, e.clientY - rect.top));
      const { topPx, heightPx, scrollable } = sliderMetricsRef.current;
      const inSlider = scrollable && localY >= topPx && localY <= topPx + heightPx;
      const grabOffset = inSlider ? localY - topPx : heightPx / 2;

      let moved = false;
      let scrubRaf = 0;
      let pendingY = localY;

      const computeScrubTop = (y: number) => {
        const { scrollHeight, clientHeight } = scrollStateRef.current;
        const maxScroll = Math.max(0, scrollHeight - clientHeight);
        if (maxScroll <= 0) return 0;
        if (inSlider) {
          const sliderTravel = Math.max(1, trackH - heightPx);
          const nextTop = Math.max(0, Math.min(sliderTravel, y - grabOffset));
          return (nextTop / sliderTravel) * maxScroll;
        }
        return scrollTopFromTrackClick(y, scrollHeight, clientHeight, trackH);
      };

      try {
        ruler.setPointerCapture(activePointerId);
      } catch {
        /* ignore synthetic pointer events without active pointer id */
      }

      const onMove = (ev: PointerEvent) => {
        if (ev.pointerId !== activePointerId) return;
        const y = Math.max(0, Math.min(trackH, ev.clientY - rect.top));
        if (!moved && Math.abs(ev.clientY - startY) < 3) return;
        if (!moved) {
          moved = true;
          ruler.classList.add('scrubbing');
        }
        pendingY = y;
        if (scrubRaf) return;
        scrubRaf = requestAnimationFrame(() => {
          scrubRaf = 0;
          cbRef.current.onScrubScroll(computeScrubTop(pendingY));
        });
      };

      const finish = (ev: PointerEvent | null, cancelled: boolean) => {
        cleanup();
        if (cancelled) return;
        if (moved && ev) {
          const finalY = Math.max(0, Math.min(trackH, ev.clientY - rect.top));
          cbRef.current.onScrubScroll(computeScrubTop(finalY));
          return;
        }
        if (!ev) return;
        const upY = Math.max(0, Math.min(trackH, ev.clientY - rect.top));
        const hitRev = findHitReview(reviewsRef.current, upY, trackH, 4);
        if (hitRev && cbRef.current.onJumpReview) {
          cbRef.current.onJumpReview(hitRev.id, hitRev.line);
          return;
        }
        if (showDiffMarksRef.current) {
          const hitIdx = findHitChunkIndex(chunksRef.current, upY, trackH, 4);
          if (hitIdx >= 0) {
            cbRef.current.onJumpChunk(hitIdx);
            return;
          }
        }
        if (!inSlider && scrollable) {
          const { scrollHeight, clientHeight } = scrollStateRef.current;
          cbRef.current.onScrubScroll(scrollTopFromTrackClick(upY, scrollHeight, clientHeight, trackH));
        }
      };

      const onUp = (ev: PointerEvent) => {
        if (ev.pointerId !== activePointerId) return;
        finish(ev, false);
      };
      const onCancel = (ev: PointerEvent) => {
        if (ev.pointerId !== activePointerId) return;
        finish(null, true);
      };
      const onBlur = () => finish(null, true);

      const cleanup = () => {
        if (scrubRaf) {
          cancelAnimationFrame(scrubRaf);
          scrubRaf = 0;
        }
        ruler.classList.remove('scrubbing');
        try {
          if (ruler.hasPointerCapture(activePointerId)) ruler.releasePointerCapture(activePointerId);
        } catch {
          /* ignore */
        }
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onCancel);
        window.removeEventListener('blur', onBlur);
        if (dragCleanupRef.current === cleanup) dragCleanupRef.current = null;
      };

      dragCleanupRef.current = cleanup;
      window.addEventListener('pointermove', onMove);
      window.addEventListener('pointerup', onUp);
      window.addEventListener('pointercancel', onCancel);
      window.addEventListener('blur', onBlur);
    };

    return (
      <div
        ref={rulerRef}
        className="wp-diff-ruler"
        role="navigation"
        aria-label={t('overviewRuler')}
        onPointerDown={handlePointerDown}
      >
        {marks.map((m) => {
          const markTop = `min(${m.topPct}%, calc(100% - 3px))`;
          return (
            <Fragment key={m.key}>
              {m.hasDel && (
                <span
                  className="wp-diff-ruler-del"
                  style={{ top: markTop, height: `${m.heightPct}%` }}
                />
              )}
              {m.hasAdd && (
                <span
                  className="wp-diff-ruler-add"
                  style={{ top: markTop, height: `${m.heightPct}%` }}
                />
              )}
              <span
                className="wp-diff-ruler-hit"
                style={{ top: markTop, height: `${m.heightPct}%` }}
                title={formatChunkTitle(m, totalChunks)}
                data-chunk-index={m.chunkIndex}
              />
            </Fragment>
          );
        })}
        {reviews.map((r) => (
          <span
            key={r.id}
            className={`wp-diff-ruler-rev sev-${r.severity}`}
            style={{ top: `clamp(1px, ${Math.max(0, Math.min(1, r.topRatio)) * 100}%, calc(100% - 1px))` }}
            title={
              r.title
                ? t('rulerReviewTitle', { line: r.line, title: r.title })
                : t('rulerReviewTitleSimple', { line: r.line })
            }
            data-review-id={r.id}
          />
        ))}
        <div ref={sliderRef} className="wp-diff-ruler-viewport" />
      </div>
    );
  },
);
