import { useEffect, useState, type RefObject } from 'react';
import { useBack } from '../back';
import { writeClipboard } from '../clipboard';
import { addContextRefToChat } from '../contextRefs';
import { getT, useLang } from '../i18n';
import { toast } from '../store';
import { Icon } from './Icon';

const t = getT('composer');

interface FloatingBar {
  x: number;
  y: number;
  text: string;
  quoteSeq?: number;
}

/**
 * Floating dark pill shown 8px above >=4-char text selections inside a chat timeline or Markdown preview.
 * Lets the user quote an excerpt straight into the Composer ContextRefBar or copy it.
 */
export function SelectionQuoteBar({
  containerRef,
  sessionId,
  source,
  filePath,
  label,
}: {
  containerRef: RefObject<HTMLElement | null>;
  sessionId?: string;
  source: 'chat' | 'file';
  filePath?: string;
  label?: string;
}) {
  useLang();
  const [bar, setBar] = useState<FloatingBar | null>(null);
  useBack(!!bar, () => setBar(null));

  useEffect(() => {
    const readSelection = () => {
      const root = containerRef.current;
      if (!root) {
        setBar(null);
        return;
      }
      const sel = window.getSelection();
      if (!sel || sel.isCollapsed || sel.rangeCount === 0) {
        setBar(null);
        return;
      }
      const text = sel.toString().trim();
      if (text.length < 4) {
        setBar(null);
        return;
      }
      const range = sel.getRangeAt(0);
      const ancestor = range.commonAncestorContainer;
      const el = ancestor.nodeType === Node.ELEMENT_NODE ? (ancestor as HTMLElement) : ancestor.parentElement;
      if (!el || !root.contains(el)) {
        setBar(null);
        return;
      }
      // Never trigger inside editable inputs or textareas
      if (el.closest('input, textarea, [contenteditable="true"], .sel-quote-bar')) {
        setBar(null);
        return;
      }
      const rect = range.getBoundingClientRect();
      if (!rect || (rect.width === 0 && rect.height === 0)) {
        setBar(null);
        return;
      }
      const seqNode = el.closest<HTMLElement>('[data-seq]');
      const seqRaw = seqNode?.dataset.seq ? Number(seqNode.dataset.seq) : undefined;
      const cx = Math.min(Math.max(rect.left + rect.width / 2, 110), window.innerWidth - 110);
      const cy = Math.max(44, rect.top - 8);
      setBar({
        x: cx,
        y: cy,
        text,
        quoteSeq: seqRaw && Number.isFinite(seqRaw) ? seqRaw : undefined,
      });
    };

    const onMouseUp = () => requestAnimationFrame(readSelection);
    const onKeyUp = (e: KeyboardEvent) => {
      if (e.shiftKey) requestAnimationFrame(readSelection);
    };
    const onScroll = () => setBar(null);
    const onMouseDown = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null;
      if (target?.closest('.sel-quote-bar')) return;
      setBar(null);
    };
    document.addEventListener('mouseup', onMouseUp);
    document.addEventListener('keyup', onKeyUp);
    document.addEventListener('mousedown', onMouseDown);
    const root = containerRef.current;
    root?.addEventListener('scroll', onScroll, { passive: true });
    return () => {
      document.removeEventListener('mouseup', onMouseUp);
      document.removeEventListener('keyup', onKeyUp);
      document.removeEventListener('mousedown', onMouseDown);
      root?.removeEventListener('scroll', onScroll);
    };
  }, [containerRef]);

  if (!bar) return null;

  const doQuote = () => {
    if (!sessionId) return;
    const lines = bar.text.split(/\r?\n/);
    addContextRefToChat(
      sessionId,
      {
        kind: 'quote',
        path: filePath || (bar.quoteSeq ? `#${bar.quoteSeq}` : 'chat'),
        label: label || (bar.quoteSeq ? t('quoteFromTurn', { seq: bar.quoteSeq }) : t('quoteRefBadge')),
        quoteSeq: bar.quoteSeq,
        quoteSource: source,
        fromLine: 1,
        toLine: Math.max(1, lines.length),
        content: bar.text,
      },
      { focus: true },
    );
    window.getSelection()?.removeAllRanges();
    setBar(null);
  };

  const doCopy = async () => {
    const ok = await writeClipboard(bar.text);
    toast(ok ? t('snippetCopied') : t('copyFailed'));
    window.getSelection()?.removeAllRanges();
    setBar(null);
  };

  return (
    <div
      className="sel-quote-bar"
      style={{ left: bar.x, top: bar.y }}
      role="toolbar"
      onMouseDown={(e) => e.preventDefault()}
    >
      {sessionId && (
        <button type="button" className="sel-quote-btn primary" onClick={doQuote}>
          <Icon name="quote" size={13} />
          <span>{t('quoteToComposer')}</span>
        </button>
      )}
      <button type="button" className="sel-quote-btn" onClick={doCopy}>
        <Icon name="copy" size={13} />
        <span>{t('copySelection')}</span>
      </button>
    </div>
  );
}
