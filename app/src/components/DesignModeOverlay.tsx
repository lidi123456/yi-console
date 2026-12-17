import { useEffect, useState } from 'react';
import { useBack } from '../back';
import { addContextRefToChat } from '../contextRefs';
import { focusComposerAtEnd, insertOrAppendComposerText, setComposerImages } from '../composerState';
import { filePath } from '../chatImages';
import { getT, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import { sessionInfo, skey as sessionKey, toast } from '../store';
import { Icon } from './Icon';
import { openFileInPanel } from './SessionActions';

const t = getT('browserUse');

export interface DesignPickedElement {
  tag: string;
  id?: string | null;
  classes?: string[];
  selector: string;
  component?: string | null;
  sourceFile?: string | null;
  sourceLine?: number | null;
  sourceColumn?: number | null;
  outerHtml?: string;
  text?: string;
  url?: string;
  computedStyles?: Record<string, string>;
  rect?: {
    x: number;
    y: number;
    width: number;
    height: number;
    viewportWidth?: number;
    viewportHeight?: number;
    devicePixelRatio?: number;
  };
  screenshot?: string;
}

export interface DesignTrayItem {
  id: string;
  element: DesignPickedElement;
  comment: string;
}

const CIRCLED = ['①', '②', '③', '④', '⑤', '⑥', '⑦', '⑧', '⑨', '⑩'];
const badgeOf = (i: number) => CIRCLED[i] ?? `#${i + 1}`;

/**
 * Browser Design Mode floating inspector card + multi-point Annotation Tray.
 * Shared by both CDP AI Browser (`AiBrowserPane`) and Windows WebView2 (`BrowserPane`).
 */
export function DesignModeOverlay({
  hostId,
  sessionId,
  picked,
  onDismissPicked,
  tray,
  onAddToTray,
  onRemoveFromTray,
  onClearTray,
  onSent,
  onNoTarget,
}: {
  hostId: string;
  sessionId?: string;
  picked: DesignPickedElement | null;
  onDismissPicked: () => void;
  tray: DesignTrayItem[];
  onAddToTray: (item: DesignTrayItem) => void;
  onRemoveFromTray: (id: string) => void;
  onClearTray: () => void;
  onSent?: () => void;
  onNoTarget?: () => void;
}) {
  useLang();
  useBack(!!picked, onDismissPicked);
  const [comment, setComment] = useState('');
  useEffect(() => {
    if (!picked) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        onDismissPicked();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [picked, onDismissPicked]);

  const curSession = sessionId ? sessionInfo(hostId, sessionId) : undefined;

  const openSource = (el: DesignPickedElement) => {
    if (!sessionId || !el.sourceFile) return;
    let p = filePath(el.sourceFile, curSession?.cwd);
    if (/^[a-zA-Z]:[\\/]/.test(p)) p = p.replace(/\//g, '\\');
    openFileInPanel(hostId, sessionId, p, { line: el.sourceLine || 1 });
  };

  const addCurrent = () => {
    if (!picked) return;
    onAddToTray({
      id: `dm-${Date.now()}-${Math.random()}`,
      element: picked,
      comment: comment.trim(),
    });
    setComment('');
    onDismissPicked();
  };

  const sendAllToChat = () => {
    if (!tray.length) return;
    if (!sessionId) {
      onNoTarget?.();
      return;
    }
    const key = sessionKey(hostId, sessionId);
    const summaryLines: string[] = [];
    tray.forEach((item, idx) => {
      const el = item.element;
      const styles = Object.entries(el.computedStyles ?? {})
        .map(([k, v]) => `  ${k}: ${v};`)
        .join('\n');
      const bodyParts = [
        `URL: ${el.url || ''}`,
        `Selector: ${el.selector}`,
        el.component ? `Component: <${el.component}>` : '',
        el.sourceFile ? `Source: ${el.sourceFile}${el.sourceLine ? `:${el.sourceLine}` : ''}${el.sourceColumn ? `:${el.sourceColumn}` : ''}` : '',
        el.rect ? `Box: ${Math.round(el.rect.width)}×${Math.round(el.rect.height)}` : '',
        styles ? `Computed Styles:\n${styles}` : '',
        el.outerHtml ? `HTML:\n${el.outerHtml}` : '',
      ]
        .filter(Boolean)
        .join('\n');

      addContextRefToChat(
        sessionId,
        {
          kind: 'dom',
          path: el.sourceFile || el.selector,
          label: el.component ? `<${el.component}>` : el.selector,
          selector: el.selector,
          component: el.component ?? undefined,
          sourceFile: el.sourceFile ?? undefined,
          sourceLine: el.sourceLine ?? undefined,
          comment: item.comment || undefined,
          fromLine: el.sourceLine || 1,
          toLine: el.sourceLine || 1,
          content: bodyParts,
        },
        { focus: false },
      );

      if (el.screenshot && el.screenshot.startsWith('data:image/')) {
        const comma = el.screenshot.indexOf(',');
        const mimeMatch = /^data:([^;]+);base64/.exec(el.screenshot);
        if (comma > 0) {
          const mimeType = mimeMatch?.[1] || 'image/png';
          const data = el.screenshot.slice(comma + 1);
          setComposerImages(key, (cur) => [
            ...cur,
            { mimeType, data, url: el.screenshot!, name: `design-${idx + 1}.png` },
          ]);
        }
      }
      const label = el.component ? `<${el.component}>` : el.selector;
      summaryLines.push(`${badgeOf(idx)} ${label}${item.comment ? `: ${item.comment}` : ''}`);
    });
    if (summaryLines.length) {
      insertOrAppendComposerText(key, summaryLines.join('\n'));
    }
    focusComposerAtEnd(key);
    onClearTray();
    onSent?.();
    toast(t('designTraySentToast', { count: tray.length }));
  };

  if (!picked && tray.length === 0) return null;

  const styleEntries = Object.entries(picked?.computedStyles ?? {}).slice(0, 8);

  return (
    <div className="dm-root" onMouseDown={(e) => e.stopPropagation()}>
      {picked && (
        <div className="dm-card" role="dialog" aria-label={t('designModeTitle')}>
          <div className="dm-card-head">
            <Icon name="target" size={14} />
            <strong className="mono truncate">
              {picked.component ? `<${picked.component}>` : `<${picked.tag || 'node'}>`}
            </strong>
            {picked.rect && (
              <span className="dm-dims mono">
                {Math.round(picked.rect.width)}×{Math.round(picked.rect.height)}
              </span>
            )}
            <div className="grow" />
            <button type="button" className="icon-btn" onClick={onDismissPicked} title={t('close')}>
              <Icon name="x" size={13} />
            </button>
          </div>
          {picked.sourceFile && (
            <button
              type="button"
              className="dm-source-link mono truncate"
              onClick={() => openSource(picked)}
              title={t('openSourceInEditor')}
            >
              <Icon name="code" size={12} />
              <span>
                {picked.sourceFile}
                {picked.sourceLine ? `:${picked.sourceLine}` : ''}
                {picked.sourceColumn ? `:${picked.sourceColumn}` : ''}
              </span>
            </button>
          )}
          <div className="dm-selector mono truncate" title={picked.selector}>
            {picked.selector}
          </div>
          {styleEntries.length > 0 && (
            <div className="dm-styles">
              {styleEntries.map(([k, v]) => (
                <span key={k} className="dm-style-chip mono">
                  {k}: {v}
                </span>
              ))}
            </div>
          )}
          {picked.screenshot && (
            <div className="dm-thumb-wrap">
              <img src={picked.screenshot} alt="" className="dm-thumb" />
            </div>
          )}
          <div className="dm-note-row">
            <input
              type="text"
              value={comment}
              placeholder={t('designNotePlaceholder')}
              onChange={(e) => setComment(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !isImeComposing(e)) {
                  e.preventDefault();
                  addCurrent();
                } else if (e.key === 'Escape') {
                  onDismissPicked();
                }
              }}
              autoFocus
            />
            <button type="button" className="btn small primary" onClick={addCurrent}>
              <Icon name="plus" size={12} />
              <span>{t('addToDesignTray')}</span>
            </button>
          </div>
        </div>
      )}

      {tray.length > 0 && (
        <div className="dm-tray" role="region" aria-label={t('designTrayTitle')}>
          <div className="dm-tray-items">
            {tray.map((item, idx) => (
              <span key={item.id} className="dm-tray-pill" title={item.comment || item.element.selector}>
                <span className="dm-tray-num">{badgeOf(idx)}</span>
                <span className="mono truncate">
                  {item.element.component ? `<${item.element.component}>` : item.element.selector}
                </span>
                <button
                  type="button"
                  className="dm-tray-x"
                  onClick={() => onRemoveFromTray(item.id)}
                  title={t('remove')}
                >
                  <Icon name="x" size={10} />
                </button>
              </span>
            ))}
          </div>
          <div className="dm-tray-acts">
            <button type="button" className="btn small ghost" onClick={onClearTray}>
              {t('clearDesignTray')}
            </button>
            <button type="button" className="btn small primary" disabled={!sessionId && !onNoTarget} onClick={sendAllToChat}>
              <Icon name="send" size={12} />
              <span>{t('sendDesignTrayToChat', { count: tray.length })}</span>
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
