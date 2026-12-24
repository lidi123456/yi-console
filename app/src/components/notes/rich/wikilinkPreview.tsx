import { useCallback, useEffect, useRef, useState, type Dispatch, type RefObject, type SetStateAction } from 'react';
import { getT } from '../../../i18n';
import { isImeComposing } from '../../../keyboard';
import { notesCall, type NoteDetail, type NoteMeta } from '../../../notes';
import { Icon } from '../../Icon';
import { wikilinkPreviewCache, type RichEditorContextValue, type WikilinkPreviewState } from './types';

const t = getT('notes');

export function useWikilinkPreview({
  allNotes,
  src,
  vaultId,
}: {
  allNotes: NoteMeta[];
  src?: string;
  vaultId: string;
}) {
  const [wikiPreview, setWikiPreview] = useState<WikilinkPreviewState | null>(null);
  const [wikiEditTarget, setWikiEditTarget] = useState('');
  const [wikiEditAlias, setWikiEditAlias] = useState('');
  const wikiCloseTimerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (wikiCloseTimerRef.current) window.clearTimeout(wikiCloseTimerRef.current);
    },
    [],
  );

  const handleHoverWikilink = useCallback(
    (
      req: {
        target: string;
        alias: string;
        rect: DOMRect;
        editMode?: boolean;
        onSaveEdit: (nextTarget: string, nextAlias: string) => void;
      } | null,
    ) => {
      if (!req) {
        if (wikiCloseTimerRef.current) window.clearTimeout(wikiCloseTimerRef.current);
        wikiCloseTimerRef.current = window.setTimeout(() => {
          setWikiPreview((cur) => (cur?.editMode ? cur : null));
        }, 180);
        return;
      }
      if (wikiCloseTimerRef.current) {
        window.clearTimeout(wikiCloseTimerRef.current);
        wikiCloseTimerRef.current = null;
      }
      const popW = 300;
      const x = Math.max(12, Math.min(req.rect.left, window.innerWidth - popW - 12));
      const below = req.rect.bottom + 210 < window.innerHeight || req.rect.top < 200;
      const y = below ? req.rect.bottom + 8 : Math.max(12, req.rect.top - 8);
      if (req.editMode) {
        setWikiEditTarget(req.target);
        setWikiEditAlias(req.alias);
      }

      const clean = req.target.trim().toLowerCase();
      const match = allNotes.find(
        (n) =>
          !n.inTrash &&
          (n.title.toLowerCase() === clean || n.path.toLowerCase().replace(/\.md$/, '') === clean),
      );
      if (!match) {
        setWikiPreview({
          target: req.target,
          alias: req.alias,
          x,
          y,
          below,
          loading: false,
          note: null,
          editMode: Boolean(req.editMode),
          onSaveEdit: req.onSaveEdit,
        });
        return;
      }

      const cacheKey = `${src ?? ''}::${vaultId}::${match.path}`;
      const cached = wikilinkPreviewCache.get(cacheKey);
      if (cached && Date.now() - cached.ts < 30_000) {
        setWikiPreview({
          target: req.target,
          alias: req.alias,
          x,
          y,
          below,
          loading: false,
          note: cached.detail,
          editMode: Boolean(req.editMode),
          onSaveEdit: req.onSaveEdit,
        });
        return;
      }

      setWikiPreview({
        target: req.target,
        alias: req.alias,
        x,
        y,
        below,
        loading: true,
        note: null,
        editMode: Boolean(req.editMode),
        onSaveEdit: req.onSaveEdit,
      });

      void notesCall<NoteDetail>('notes.get', { vaultId, path: match.path }, src)
        .then((det) => {
          if (wikilinkPreviewCache.size > 60) {
            const first = wikilinkPreviewCache.keys().next().value;
            if (first) wikilinkPreviewCache.delete(first);
          }
          wikilinkPreviewCache.set(cacheKey, { detail: det, ts: Date.now() });
          setWikiPreview((cur) => (cur && cur.target === req.target ? { ...cur, loading: false, note: det } : cur));
        })
        .catch(() => {
          setWikiPreview((cur) => (cur && cur.target === req.target ? { ...cur, loading: false } : cur));
        });
    },
    [allNotes, src, vaultId],
  );

  return {
    wikiPreview,
    setWikiPreview,
    wikiEditTarget,
    setWikiEditTarget,
    wikiEditAlias,
    setWikiEditAlias,
    wikiCloseTimerRef,
    handleHoverWikilink,
  };
}

export interface WikilinkPreviewPopoverProps {
  readOnly?: boolean;
  wikiPreview: WikilinkPreviewState;
  setWikiPreview: Dispatch<SetStateAction<WikilinkPreviewState | null>>;
  wikiEditTarget: string;
  setWikiEditTarget: Dispatch<SetStateAction<string>>;
  wikiEditAlias: string;
  setWikiEditAlias: Dispatch<SetStateAction<string>>;
  wikiCloseTimerRef: RefObject<number | null>;
  handleHoverWikilink: RichEditorContextValue['onHoverWikilink'];
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
}

export function WikilinkPreviewPopover({
  readOnly = false,
  wikiPreview,
  setWikiPreview,
  wikiEditTarget,
  setWikiEditTarget,
  wikiEditAlias,
  setWikiEditAlias,
  wikiCloseTimerRef,
  handleHoverWikilink,
  onOpenWikilink,
}: WikilinkPreviewPopoverProps) {
  return (
    <div
      className={`nw-wiki-preview ${wikiPreview.below ? 'is-below' : 'is-above'}`}
      style={{ left: wikiPreview.x, top: wikiPreview.y }}
      onMouseEnter={() => {
        if (wikiCloseTimerRef.current) {
          window.clearTimeout(wikiCloseTimerRef.current);
          wikiCloseTimerRef.current = null;
        }
      }}
      onMouseLeave={() => {
        if (readOnly || !wikiPreview.editMode) handleHoverWikilink(null);
      }}
    >
      {!readOnly && wikiPreview.editMode ? (
        <div className="nw-wp-edit">
          <div className="nw-wp-edit-hd">
            <span>{t('wikilinkEdit')}</span>
            <button
              type="button"
              className="icon-btn"
              style={{ width: 20, height: 20 }}
              onClick={() => setWikiPreview(null)}
              aria-label={t('close')}
            >
              <Icon name="x" size={11} />
            </button>
          </div>
          <input
            autoFocus
            className="nw-wp-in"
            value={wikiEditTarget}
            placeholder={t('wikilinkTargetPh')}
            onChange={(e) => setWikiEditTarget(e.target.value)}
            onKeyDown={(e) => {
              if (isImeComposing(e)) return;
              if (e.key === 'Enter') {
                e.preventDefault();
                wikiPreview.onSaveEdit(wikiEditTarget, wikiEditAlias);
                setWikiPreview(null);
              } else if (e.key === 'Escape') {
                setWikiPreview(null);
              }
            }}
          />
          <input
            className="nw-wp-in"
            value={wikiEditAlias}
            placeholder={t('wikilinkAliasPh')}
            onChange={(e) => setWikiEditAlias(e.target.value)}
            onKeyDown={(e) => {
              if (isImeComposing(e)) return;
              if (e.key === 'Enter') {
                e.preventDefault();
                wikiPreview.onSaveEdit(wikiEditTarget, wikiEditAlias);
                setWikiPreview(null);
              } else if (e.key === 'Escape') {
                setWikiPreview(null);
              }
            }}
          />
          <div className="nw-wp-edit-ft">
            <button type="button" className="btn xs" onClick={() => setWikiPreview(null)}>
              {t('cancel')}
            </button>
            <button
              type="button"
              className="btn primary xs"
              disabled={!wikiEditTarget.trim()}
              onClick={() => {
                wikiPreview.onSaveEdit(wikiEditTarget, wikiEditAlias);
                setWikiPreview(null);
              }}
            >
              {t('save')}
            </button>
          </div>
        </div>
      ) : (
        <>
          <div className="nw-wp-hd">
            <span className="nw-wp-title truncate">{wikiPreview.note?.meta.title ?? wikiPreview.target}</span>
            {wikiPreview.note?.meta.folder && (
              <span className="nw-wp-folder truncate">{wikiPreview.note.meta.folder}</span>
            )}
          </div>
          {wikiPreview.note && wikiPreview.note.meta.tags.length > 0 && (
            <div className="nw-wp-tags">
              {wikiPreview.note.meta.tags.slice(0, 4).map((tg) => (
                <span key={tg} className="nw-wp-tag">{`#${tg}`}</span>
              ))}
            </div>
          )}
          <div className="nw-wp-body">
            {wikiPreview.loading
              ? '...'
              : wikiPreview.note
                ? (wikiPreview.note.body || wikiPreview.note.meta.excerpt).trim().slice(0, 260) || t('historyEmptySnapshot')
                : t('wikilinkPreviewMissing')}
          </div>
          <div className="nw-wp-ft">
            <button
              type="button"
              className="nw-wp-act"
              onClick={() => {
                const target = wikiPreview.target;
                setWikiPreview(null);
                onOpenWikilink(target, { newTab: true });
              }}
            >
              <Icon name="external" size={11} />
              <span>{t('openInNewTab')}</span>
            </button>
            {!readOnly && (
              <button
                type="button"
                className="nw-wp-act"
                onClick={() => {
                  setWikiEditTarget(wikiPreview.target);
                  setWikiEditAlias(wikiPreview.alias);
                  setWikiPreview((cur) => (cur ? { ...cur, editMode: true } : null));
                }}
              >
                <Icon name="edit" size={11} />
                <span>{t('wikilinkEdit')}</span>
              </button>
            )}
          </div>
        </>
      )}
    </div>
  );
}
