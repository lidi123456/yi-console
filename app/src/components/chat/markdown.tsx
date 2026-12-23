import { useContext, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useBack } from '../../back';
import { writeClipboard } from '../../clipboard';
import { addContextRefToChat } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import { isImeComposing } from '../../keyboard';
import { toast } from '../../store';
import { ChatMarkdown } from '../ChatMarkdown';
import { Icon } from '../Icon';
import { ImgContext } from './contexts';

const t = getT('chatView');

/** Copy button with brief checkmark feedback (1.5s), shared by tool detail blocks and approval command blocks */
export function InlineCopyBtn({
  text,
  label,
  className = '',
  size = 13,
}: {
  text: string;
  label: string;
  className?: string;
  size?: number;
}) {
  useLang();
  const [copied, setCopied] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(
    () => () => {
      if (timer.current) clearTimeout(timer.current);
    },
    [],
  );
  const title = copied ? t('copied') : label;
  return (
    <button
      type="button"
      className={`inline-copy-btn ${copied ? 'copied' : ''} ${className}`.trim()}
      title={title}
      aria-label={title}
      onClick={async (e) => {
        e.stopPropagation();
        if (!(await writeClipboard(text))) {
          toast(t('copyFailed'), 'error');
          return;
        }
        setCopied(true);
        if (timer.current) clearTimeout(timer.current);
        timer.current = setTimeout(() => setCopied(false), 1500);
      }}
    >
      <Icon name={copied ? 'check' : 'copy'} size={size} />
    </button>
  );
}

/** `<pre>` with a floating copy button positioned outside `<pre>` so manual drag-selection doesn't include it */
export function CopyPre({
  text,
  label,
  className,
  children,
}: {
  text: string;
  label: string;
  className?: string;
  children: React.ReactNode;
}) {
  return (
    <div className="copy-pre-wrap">
      {text ? <InlineCopyBtn text={text} label={label} className="copy-float-btn" size={13} /> : null}
      <pre className={className}>{children}</pre>
    </div>
  );
}

/** Mobile-only plain-text selection sheet: clean text with no interactive links or cards, making partial drag-selection easy on phones */
export function SelectTextModal({ text, sessionId, onClose }: { text: string; sessionId?: string; onClose: () => void }) {
  useLang();
  useBack(true, onClose);
  const bodyRef = useRef<HTMLDivElement>(null);
  const closeBtn = useRef<HTMLButtonElement>(null);
  const [selected, setSelected] = useState('');
  useLayoutEffect(() => {
    const prev = document.activeElement as HTMLElement | null;
    closeBtn.current?.focus();
    return () => prev?.focus();
  }, []);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || isImeComposing(e)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      onClose();
    };
    const onSel = () => {
      const box = bodyRef.current;
      const s = window.getSelection();
      if (!box || !s || s.isCollapsed) {
        setSelected('');
        return;
      }
      const inBox = (!!s.anchorNode && box.contains(s.anchorNode)) || (!!s.focusNode && box.contains(s.focusNode));
      setSelected(inBox ? s.toString() : '');
    };
    window.addEventListener('keydown', onKey, true);
    document.addEventListener('selectionchange', onSel);
    return () => {
      window.removeEventListener('keydown', onKey, true);
      document.removeEventListener('selectionchange', onSel);
    };
  }, [onClose]);
  return (
    <div className="select-text-modal" role="dialog" aria-modal="true" aria-label={t('selectText')}>
      <div className="select-text-head">
        <button ref={closeBtn} type="button" className="icon-btn" title={t('close')} aria-label={t('close')} onClick={onClose}>
          <Icon name="back" size={18} />
        </button>
        <div className="select-text-titles">
          <strong>{t('selectText')}</strong>
          <span className="muted small">{t('selectTextHint')}</span>
        </div>
        {sessionId && (
          <button
            type="button"
            className="btn small"
            onPointerDown={(e) => e.preventDefault()}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              const payload = selected.trim() || text.trim();
              if (!payload) return;
              addContextRefToChat(
                sessionId,
                {
                  kind: 'quote',
                  path: 'chat',
                  label: getT('composer')('quoteRefBadge'),
                  quoteSource: 'chat',
                  fromLine: 1,
                  toLine: Math.max(1, payload.split(/\r?\n/).length),
                  content: payload,
                },
                { focus: true },
              );
              onClose();
            }}
          >
            <Icon name="quote" size={13} />
            <span>{getT('composer')('quoteToComposer')}</span>
          </button>
        )}
        <button
          type="button"
          className={`btn small ${selected.trim() ? 'primary' : ''}`}
          // Keep the user's text selection intact when tapping the copy button
          onPointerDown={(e) => e.preventDefault()}
          onMouseDown={(e) => e.preventDefault()}
          onClick={async () => {
            const payload = selected.trim() ? selected : text;
            toast((await writeClipboard(payload)) ? t('copied') : t('copyFailed'));
          }}
        >
          <Icon name="copy" size={13} />
          <span>{selected.trim() ? t('copySelection') : t('copyAll')}</span>
        </button>
      </div>
      <div ref={bodyRef} className="select-text-body">
        {text}
      </div>
    </div>
  );
}

export function Markdown({ text, streaming = false }: { text: string; streaming?: boolean }) {
  const ctx = useContext(ImgContext);
  return <ChatMarkdown text={text} streaming={streaming} ctx={ctx} />;
}

/** The user is selecting text in this element (or is pressing / dragging with mouse or touch) */
export function selectingIn(el: HTMLElement | null, pointerDown: boolean) {
  if (!el) return false;
  if (pointerDown) return true;
  const s = window.getSelection();
  if (!s || s.isCollapsed) return false;
  return (!!s.anchorNode && el.contains(s.anchorNode)) || (!!s.focusNode && el.contains(s.focusNode));
}
