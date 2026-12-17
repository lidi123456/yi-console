// Compact, non-wrapping Feishu-style floating selection toolbar shared by
// Live Preview (RichNoteEditor) and Source mode (NoteEditor).

import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useBack } from '../../back';
import { writeClipboard } from '../../clipboard';
import { getT, useLang } from '../../i18n';
import { fmtShortcut } from '../../keyboard';
import { toast } from '../../store';
import { Icon } from '../Icon';
import {
  computeSelectionBarPosition,
  normalizeLinkUrl,
  type RectBox,
  type SelectionBarPosition,
  type SelectionLines,
  type SelectionPointerHint,
} from './noteSelection';

const t = getT('notes');
const BADGE_WIKI = '[[';

export interface SelectionBlockOption {
  id: string;
  badge: string;
  label: string;
  active: boolean;
  onSelect: () => void;
}

export interface NoteSelectionBarProps {
  /** Identity key for the current selection range (resets popovers on new selection) */
  selectionKey: string;
  /** Selected plain text */
  text: string;
  /** Visible merged selection line boxes */
  lines: SelectionLines;
  /** Active pane & scroll viewport bounds */
  bounds: RectBox;
  /** Pointer release coordinates & drag direction for Feishu-style proximity placement */
  pointer?: SelectionPointerHint;
  /** Active inline marks for highlighting toggle buttons */
  activeMarks?: {
    bold?: boolean;
    italic?: boolean;
    strike?: boolean;
    code?: boolean;
    highlight?: boolean;
    link?: boolean;
  };
  /** Current link href when selection already carries a link mark */
  currentLinkHref?: string;
  /** Compact active block label (e.g. "Text", "H2"); omit when block transform is unavailable */
  blockLabel?: string;
  /** Block turn-into options (Live mode outside tables) */
  blockOptions?: SelectionBlockOption[];
  onAskAi?: () => void;
  onBold?: () => void;
  onItalic?: () => void;
  onStrike?: () => void;
  onCode?: () => void;
  onHighlight?: () => void;
  onApplyLink?: (href: string) => void;
  onUnlink?: () => void;
  onWikilink?: () => void;
  onExtract?: () => void;
  onClearFormat?: () => void;
  onDismiss: () => void;
  onCancelLinkEdit?: () => void;
}

type SubPanel = 'block' | 'more' | 'link' | null;

export function NoteSelectionBar({
  selectionKey,
  text,
  lines,
  bounds,
  pointer,
  activeMarks,
  currentLinkHref,
  blockLabel,
  blockOptions,
  onAskAi,
  onBold,
  onItalic,
  onStrike,
  onCode,
  onHighlight,
  onApplyLink,
  onUnlink,
  onWikilink,
  onExtract,
  onClearFormat,
  onDismiss,
  onCancelLinkEdit,
}: NoteSelectionBarProps) {
  useLang();
  const barRef = useRef<HTMLDivElement | null>(null);
  const linkInputRef = useRef<HTMLInputElement | null>(null);
  const [subPanel, setSubPanel] = useState<SubPanel>(null);
  const [linkDraft, setLinkDraft] = useState('');
  const [popUpward, setPopUpward] = useState(false);

  const hasBlockMenu = Boolean(blockLabel && blockOptions && blockOptions.length > 0);
  const isSingleLine = !text.includes('\n');
  const canWikilink = Boolean(onWikilink && isSingleLine && text.trim().length > 0);
  const hasMoreMenu = Boolean(canWikilink || onExtract || onClearFormat || text.trim().length > 0);

  // Reset open sub-panels when user makes a different selection
  useEffect(() => {
    setSubPanel(null);
  }, [selectionKey]);

  // Focus inline URL input when entering link edit mode
  useEffect(() => {
    if (subPanel !== 'link') return;
    const raf = window.requestAnimationFrame(() => {
      linkInputRef.current?.focus();
      linkInputRef.current?.select();
    });
    return () => window.cancelAnimationFrame(raf);
  }, [subPanel]);

  // Close open dropdown or dismiss link edit when clicking outside the selection bar
  useEffect(() => {
    if (!subPanel) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (target && barRef.current?.contains(target)) return;
      if (subPanel === 'link') {
        onDismiss();
        return;
      }
      setSubPanel(null);
    };
    window.addEventListener('pointerdown', onPointerDown, true);
    return () => window.removeEventListener('pointerdown', onPointerDown, true);
  }, [subPanel, onDismiss]);

  // Two-layer Android back registration: sub-panel pops first while toolbar stays registered beneath it
  useBack(true, onDismiss);
  useBack(subPanel !== null, () => {
    const wasLink = subPanel === 'link';
    setSubPanel(null);
    if (wasLink) onCancelLinkEdit?.();
  });

  // Compute initial estimated position and refine synchronously with measured DOM dimensions
  const estWidth = subPanel === 'link' ? 308 : hasBlockMenu ? 336 : 276;
  const [pos, setPos] = useState<SelectionBarPosition>(() =>
    computeSelectionBarPosition({
      lines,
      barWidth: estWidth,
      barHeight: 36,
      bounds,
      viewportWidth: typeof window !== 'undefined' ? window.innerWidth : undefined,
      pointer,
    }),
  );

  useLayoutEffect(() => {
    const el = barRef.current;
    const rect = el?.getBoundingClientRect();
    const barWidth = rect && rect.width > 40 ? rect.width : estWidth;
    const barHeight = rect && rect.height > 20 ? rect.height : 36;
    const next = computeSelectionBarPosition({
      lines,
      barWidth,
      barHeight,
      bounds,
      viewportWidth: window.innerWidth,
      pointer,
    });
    setPos((prev) =>
      prev.left === next.left && prev.top === next.top && prev.placement === next.placement ? prev : next,
    );
    const spaceBelow = window.innerHeight - (next.top + barHeight) - 12;
    const spaceAbove = next.top - 12;
    setPopUpward(spaceBelow < 220 && spaceAbove > spaceBelow);
  }, [lines, bounds, pointer, subPanel, estWidth, hasBlockMenu, Boolean(onAskAi)]);

  const openLinkEditor = () => {
    setLinkDraft(currentLinkHref ?? '');
    setSubPanel('link');
  };

  const submitLink = () => {
    const raw = linkDraft.trim();
    if (!raw) {
      if (activeMarks?.link && onUnlink) {
        onUnlink();
      }
      setSubPanel(null);
      onCancelLinkEdit?.();
      return;
    }
    const normalized = normalizeLinkUrl(raw);
    if (!normalized) {
      toast(t('invalidLinkUrl'));
      linkInputRef.current?.focus();
      return;
    }
    onApplyLink?.(normalized);
    setSubPanel(null);
  };

  const handleCopy = () => {
    setSubPanel(null);
    void writeClipboard(text).then(() => toast(t('copiedText')));
    onDismiss();
  };

  const hasInlineButtons = Boolean(onBold || onItalic || onStrike || onCode || onHighlight || onApplyLink);

  return (
    <div
      ref={barRef}
      className={`note-selection-bar is-floating ${pos.placement === 'below' ? 'is-below' : 'is-above'}`}
      style={{ left: pos.left, top: pos.top }}
      role="toolbar"
      aria-label={t('selectionBarLabel')}
      onMouseDown={(e) => {
        if (subPanel !== 'link') e.preventDefault();
      }}
    >
      {subPanel === 'link' ? (
        <form
          className="nsb-link-form"
          onSubmit={(e) => {
            e.preventDefault();
            submitLink();
          }}
          onBlur={() => {
            window.requestAnimationFrame(() => {
              const bar = barRef.current;
              if (!bar) return;
              const active = document.activeElement;
              if (active && bar.contains(active)) return;
              const editorScope = bar.closest('.nw-editor-root, .note-editor-shell');
              if (active && editorScope?.contains(active)) return;
              onDismiss();
            });
          }}
        >
          <span className="nsb-link-ico" aria-hidden="true">
            <Icon name="link" size={13} />
          </span>
          <input
            ref={linkInputRef}
            type="text"
            className="nsb-link-input"
            value={linkDraft}
            placeholder={t('linkUrlPrompt')}
            onChange={(e) => setLinkDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.preventDefault();
                e.stopPropagation();
                setSubPanel(null);
                onCancelLinkEdit?.();
              }
            }}
          />
          <button
            type="submit"
            className="nsb-btn nsb-ico nsb-link-apply"
            title={t('fmtApplyLink')}
            aria-label={t('fmtApplyLink')}
            onMouseDown={(e) => e.preventDefault()}
          >
            <Icon name="check" size={13} />
          </button>
          {activeMarks?.link && onUnlink && (
            <button
              type="button"
              className="nsb-btn nsb-ico nsb-danger"
              title={t('fmtUnlink')}
              aria-label={t('fmtUnlink')}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => {
                onUnlink();
                setSubPanel(null);
              }}
            >
              <Icon name="trash" size={12} />
            </button>
          )}
          <button
            type="button"
            className="nsb-btn nsb-ico"
            title={t('cancel')}
            aria-label={t('cancel')}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              setSubPanel(null);
              onCancelLinkEdit?.();
            }}
          >
            <Icon name="x" size={12} />
          </button>
        </form>
      ) : (
        <>
          {onAskAi && (
            <>
              <button
                type="button"
                className="nsb-btn nsb-ai"
                title={t('aiRewriteSelection')}
                aria-label={t('aiRewriteSelection')}
                onClick={() => {
                  setSubPanel(null);
                  onAskAi();
                  onDismiss();
                }}
              >
                <Icon name="sideChat" size={12} />
                <span>{t('selectionAiShort')}</span>
              </button>
              {(hasBlockMenu || hasInlineButtons) && <span className="nsb-sep" />}
            </>
          )}

          {hasBlockMenu && blockOptions && (
            <>
              <div className="nsb-pop-anchor">
                <button
                  type="button"
                  className={`nsb-btn nsb-block-trigger ${subPanel === 'block' ? 'active' : ''}`}
                  title={t('selectionBlockType')}
                  aria-label={t('selectionBlockType')}
                  aria-expanded={subPanel === 'block'}
                  aria-haspopup="menu"
                  onClick={() => setSubPanel((cur) => (cur === 'block' ? null : 'block'))}
                >
                  <span>{blockLabel}</span>
                  <Icon name="down" size={10} />
                </button>
                {subPanel === 'block' && (
                  <div
                    className={`nsb-popover nsb-pop-left ${popUpward ? 'is-up' : 'is-down'}`}
                    role="menu"
                    onMouseDown={(e) => e.preventDefault()}
                  >
                    {blockOptions.map((opt) => (
                      <button
                        key={opt.id}
                        type="button"
                        role="menuitemradio"
                        aria-checked={opt.active}
                        className={`nsb-pop-item ${opt.active ? 'active' : ''}`}
                        onClick={() => {
                          setSubPanel(null);
                          opt.onSelect();
                        }}
                      >
                        <span className="nsb-pop-badge">{opt.badge}</span>
                        <span className="nsb-pop-lbl">{opt.label}</span>
                        {opt.active && (
                          <span className="nsb-pop-chk" aria-hidden="true">
                            <Icon name="check" size={12} />
                          </span>
                        )}
                      </button>
                    ))}
                  </div>
                )}
              </div>
              {hasInlineButtons && <span className="nsb-sep" />}
            </>
          )}

          {onBold && (
            <button
              type="button"
              className={`nsb-btn nsb-ico ${activeMarks?.bold ? 'active' : ''}`}
              title={t('fmtBold', { key: fmtShortcut('B', { mod: true }) })}
              aria-label={t('fmtBold', { key: fmtShortcut('B', { mod: true }) })}
              aria-pressed={Boolean(activeMarks?.bold)}
              onClick={() => {
                setSubPanel(null);
                onBold();
              }}
            >
              <strong>{'B'}</strong>
            </button>
          )}
          {onItalic && (
            <button
              type="button"
              className={`nsb-btn nsb-ico ${activeMarks?.italic ? 'active' : ''}`}
              title={t('fmtItalic', { key: fmtShortcut('I', { mod: true }) })}
              aria-label={t('fmtItalic', { key: fmtShortcut('I', { mod: true }) })}
              aria-pressed={Boolean(activeMarks?.italic)}
              onClick={() => {
                setSubPanel(null);
                onItalic();
              }}
            >
              <em>{'I'}</em>
            </button>
          )}
          {onStrike && (
            <button
              type="button"
              className={`nsb-btn nsb-ico ${activeMarks?.strike ? 'active' : ''}`}
              title={t('fmtStrike')}
              aria-label={t('fmtStrike')}
              aria-pressed={Boolean(activeMarks?.strike)}
              onClick={() => {
                setSubPanel(null);
                onStrike();
              }}
            >
              <s>{'S'}</s>
            </button>
          )}
          {onCode && (
            <button
              type="button"
              className={`nsb-btn nsb-ico ${activeMarks?.code ? 'active' : ''}`}
              title={t('fmtCode', { key: fmtShortcut('`', { mod: true }) })}
              aria-label={t('fmtCode', { key: fmtShortcut('`', { mod: true }) })}
              aria-pressed={Boolean(activeMarks?.code)}
              onClick={() => {
                setSubPanel(null);
                onCode();
              }}
            >
              <Icon name="code" size={13} />
            </button>
          )}
          {onHighlight && (
            <button
              type="button"
              className={`nsb-btn nsb-ico ${activeMarks?.highlight ? 'active' : ''}`}
              title={t('fmtHighlight')}
              aria-label={t('fmtHighlight')}
              aria-pressed={Boolean(activeMarks?.highlight)}
              onClick={() => {
                setSubPanel(null);
                onHighlight();
              }}
            >
              <Icon name="highlight" size={13} />
            </button>
          )}
          {onApplyLink && (
            <button
              type="button"
              className={`nsb-btn nsb-ico ${activeMarks?.link ? 'active' : ''}`}
              title={t('fmtLink')}
              aria-label={t('fmtLink')}
              aria-pressed={Boolean(activeMarks?.link)}
              onClick={openLinkEditor}
            >
              <Icon name="link" size={13} />
            </button>
          )}

          {hasMoreMenu && (
            <>
              <span className="nsb-sep" />
              <div className="nsb-pop-anchor">
                <button
                  type="button"
                  className={`nsb-btn nsb-ico ${subPanel === 'more' ? 'active' : ''}`}
                  title={t('fmtMore')}
                  aria-label={t('fmtMore')}
                  aria-expanded={subPanel === 'more'}
                  aria-haspopup="menu"
                  onClick={() => setSubPanel((cur) => (cur === 'more' ? null : 'more'))}
                >
                  <Icon name="more" size={14} />
                </button>
                {subPanel === 'more' && (
                  <div
                    className={`nsb-popover nsb-pop-right ${popUpward ? 'is-up' : 'is-down'}`}
                    role="menu"
                    onMouseDown={(e) => e.preventDefault()}
                  >
                    {canWikilink && onWikilink && (
                      <button
                        type="button"
                        role="menuitem"
                        className="nsb-pop-item"
                        onClick={() => {
                          setSubPanel(null);
                          onWikilink();
                          onDismiss();
                        }}
                      >
                        <span className="nsb-pop-badge">{BADGE_WIKI}</span>
                        <span className="nsb-pop-lbl">{t('fmtWikilink')}</span>
                      </button>
                    )}
                    {onExtract && (
                      <button
                        type="button"
                        role="menuitem"
                        className="nsb-pop-item"
                        onClick={() => {
                          setSubPanel(null);
                          onExtract();
                          onDismiss();
                        }}
                      >
                        <span className="nsb-pop-ico">
                          <Icon name="note" size={13} />
                        </span>
                        <span className="nsb-pop-lbl">{t('extractToNote')}</span>
                      </button>
                    )}
                    {(canWikilink || onExtract) && <div className="nsb-pop-sep" />}
                    <button type="button" role="menuitem" className="nsb-pop-item" onClick={handleCopy}>
                      <span className="nsb-pop-ico">
                        <Icon name="copy" size={13} />
                      </span>
                      <span className="nsb-pop-lbl">{t('copyCode')}</span>
                    </button>
                    {onClearFormat && (
                      <button
                        type="button"
                        role="menuitem"
                        className="nsb-pop-item"
                        onClick={() => {
                          setSubPanel(null);
                          onClearFormat();
                        }}
                      >
                        <span className="nsb-pop-ico">
                          <Icon name="x" size={13} />
                        </span>
                        <span className="nsb-pop-lbl">{t('fmtClear')}</span>
                      </button>
                    )}
                  </div>
                )}
              </div>
            </>
          )}
        </>
      )}
    </div>
  );
}
