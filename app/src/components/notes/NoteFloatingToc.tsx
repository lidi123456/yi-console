// Right-edge whisper-quiet floating document outline (TOC) for Notes.
// Renders minimal horizontal progress ticks in the right margin when a note has >= 2 headings;
// hovering reveals a frosted outline card that tracks scroll position and jumps smoothly to any section.

import { useEffect, useMemo, useState, type RefObject } from 'react';
import { getT, useLang } from '../../i18n';
import { extractNoteHeadings, type NoteHeadingItem } from './noteSearch';

export { extractNoteHeadings, type NoteHeadingItem };

const t = getT('notes');

export interface NoteFloatingTocProps {
  body: string;
  scrollRef: RefObject<HTMLDivElement | null>;
  /** Hide when the Find bar is expanded to keep the right margin uncluttered on medium viewports */
  belowFind?: boolean;
  onJumpHeading: (index: number, line: number) => void;
}

export function NoteFloatingToc({ body, scrollRef, belowFind = false, onJumpHeading }: NoteFloatingTocProps) {
  useLang();
  const headings = useMemo(() => extractNoteHeadings(body), [body]);
  const [activeIdx, setActiveIdx] = useState(0);

  const minLevel = useMemo(() => {
    if (!headings.length) return 1;
    let m = 6;
    for (const h of headings) if (h.level < m) m = h.level;
    return m;
  }, [headings]);

  useEffect(() => {
    setActiveIdx(0);
  }, [headings.length]);

  useEffect(() => {
    const scroller = scrollRef.current;
    if (!scroller || headings.length < 2) return;

    let raf = 0;
    const measure = () => {
      raf = 0;
      const nodes = scroller.querySelectorAll<HTMLElement>(
        '.nw-prosemirror h1, .nw-prosemirror h2, .nw-prosemirror h3, .nw-prosemirror h4, .nw-prosemirror h5, .nw-prosemirror h6, .note-read-view h1, .note-read-view h2, .note-read-view h3, .note-read-view h4, .note-read-view h5, .note-read-view h6',
      );
      if (!nodes.length) return;
      const sr = scroller.getBoundingClientRect();
      const threshold = sr.top + 96;
      let current = 0;
      for (let i = 0; i < nodes.length; i++) {
        const r = nodes[i].getBoundingClientRect();
        if (r.top <= threshold) current = i;
        else break;
      }
      setActiveIdx(Math.min(current, headings.length - 1));
    };

    const onScroll = () => {
      if (!raf) raf = window.requestAnimationFrame(measure);
    };

    measure();
    scroller.addEventListener('scroll', onScroll, { passive: true });
    return () => {
      scroller.removeEventListener('scroll', onScroll);
      if (raf) window.cancelAnimationFrame(raf);
    };
  }, [scrollRef, headings]);

  if (headings.length < 2) return null;

  return (
    <nav
      className={`ne-toc-wrap${belowFind ? ' below-find' : ''}`}
      aria-label={t('outline')}
    >
      <div className="ne-toc-rail" aria-hidden="true">
        {headings.slice(0, 28).map((h) => {
          const depth = Math.min(2, Math.max(0, h.level - minLevel));
          return (
            <span
              key={`${h.index}:${h.line}`}
              className={`ne-toc-tick depth-${depth}${h.index === activeIdx ? ' active' : ''}`}
            />
          );
        })}
      </div>

      <div className="ne-toc-pop" role="region" aria-label={t('outline')}>
        <div className="ne-toc-hd">{t('outline')}</div>
        <div className="ne-toc-list">
          {headings.map((h) => {
            const depth = Math.min(3, Math.max(0, h.level - minLevel));
            return (
              <button
                key={`${h.index}:${h.line}`}
                type="button"
                className={`ne-toc-item depth-${depth}${h.index === activeIdx ? ' active' : ''}`}
                title={h.text}
                onClick={() => {
                  setActiveIdx(h.index);
                  onJumpHeading(h.index, h.line);
                }}
              >
                <span className="truncate">{h.text}</span>
              </button>
            );
          })}
        </div>
      </div>
    </nav>
  );
}
