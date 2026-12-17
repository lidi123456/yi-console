import { useEffect, useMemo, useRef, useState, type RefObject } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import { Icon } from './Icon';

const t = getT('composer');

/**
 * Floating top-right in-chat text search bar (Cmd/Ctrl+F), highlighting and jumping between matching messages
 * without layout shift.
 */
export function ChatSearchBar({
  open,
  onClose,
  containerRef,
  contentRev,
}: {
  open: boolean;
  onClose: () => void;
  containerRef: RefObject<HTMLElement | null>;
  /** Changes when messages arrive, stream, or loadOlder prepends events so matches stay live. */
  contentRev?: string;
}) {
  useLang();
  const [query, setQuery] = useState('');
  const [index, setIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const activeElRef = useRef<HTMLElement | null>(null);
  const lastScrollSigRef = useRef('');

  useBack(open, onClose);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onClose]);

  useEffect(() => {
    if (open) {
      requestAnimationFrame(() => {
        inputRef.current?.focus();
        inputRef.current?.select();
      });
    } else if (activeElRef.current) {
      activeElRef.current.classList.remove('chat-search-hit');
      activeElRef.current = null;
    }
  }, [open]);

  const matches = useMemo(() => {
    void contentRev;
    if (!open) return [] as HTMLElement[];
    const q = query.trim().toLowerCase();
    const root = containerRef.current;
    if (!q || !root) return [] as HTMLElement[];
    const nodes = Array.from(root.querySelectorAll<HTMLElement>('[data-seq]'));
    return nodes.filter((el) => (el.textContent ?? '').toLowerCase().includes(q));
  }, [open, query, containerRef, contentRev]);

  useEffect(() => {
    setIndex(0);
  }, [query]);

  useEffect(() => {
    if (activeElRef.current) {
      activeElRef.current.classList.remove('chat-search-hit');
      activeElRef.current = null;
    }
    if (!open || matches.length === 0) {
      lastScrollSigRef.current = '';
      return;
    }
    const safeIdx = ((index % matches.length) + matches.length) % matches.length;
    const el = matches[safeIdx];
    if (!el) return;
    el.classList.add('chat-search-hit');
    activeElRef.current = el;
    // Scroll when user changes query/index or first match appears; avoid yanking scroll on every streaming delta.
    const sig = `${query}\0${safeIdx}\0${el.dataset.seq ?? ''}`;
    if (lastScrollSigRef.current !== sig) {
      lastScrollSigRef.current = sig;
      el.scrollIntoView({ behavior: 'smooth', block: 'center' });
    }
  }, [open, matches, index, query]);

  useEffect(
    () => () => {
      if (activeElRef.current) {
        activeElRef.current.classList.remove('chat-search-hit');
        activeElRef.current = null;
      }
    },
    [],
  );

  if (!open) return null;

  const step = (delta: 1 | -1) => {
    if (!matches.length) return;
    setIndex((cur) => (cur + delta + matches.length) % matches.length);
  };

  return (
    <div className="chat-search-bar" role="search">
      <Icon name="search" size={14} />
      <input
        ref={inputRef}
        type="text"
        className="chat-search-input"
        value={query}
        placeholder={t('searchInChatPlaceholder')}
        onChange={(e) => setQuery(e.target.value)}
        onKeyDown={(e) => {
          if (isImeComposing(e)) return;
          if (e.key === 'Escape') {
            e.preventDefault();
            onClose();
          } else if (e.key === 'Enter') {
            e.preventDefault();
            step(e.shiftKey ? -1 : 1);
          }
        }}
      />
      <span className="chat-search-count muted small mono">
        {query.trim() ? (matches.length ? `${(index % matches.length) + 1} / ${matches.length}` : '0 / 0') : ''}
      </span>
      <button type="button" className="icon-btn" onClick={() => step(-1)} disabled={!matches.length} title={t('prevMatch')}>
        <Icon name="up" size={13} />
      </button>
      <button type="button" className="icon-btn" onClick={() => step(1)} disabled={!matches.length} title={t('nextMatch')}>
        <Icon name="down" size={13} />
      </button>
      <button type="button" className="icon-btn" onClick={onClose} title={t('closeSearch')}>
        <Icon name="x" size={13} />
      </button>
    </div>
  );
}
