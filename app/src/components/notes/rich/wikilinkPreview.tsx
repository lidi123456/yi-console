import { useCallback, useEffect, useMemo, useRef, useState, type Dispatch, type RefObject, type SetStateAction } from 'react';
import { hydrateWebImage } from '../../../chatImages';
import { createNoteReadExtensions } from '../../../chatMarkdownHtml';
import { getT } from '../../../i18n';
import { isImeComposing } from '../../../keyboard';
import { loadNoteAssetUrl, notesCall, type NoteDetail, type NoteMeta } from '../../../notes';
import { renderDiagramMarkdown } from '../../../util';
import { Icon } from '../../Icon';
import { isDraftNotePath } from '../noteDrafts';
import { formatWikilinkDisplay, parseWikilinkTarget, resolveNoteAnchorLine, resolveNoteMetaByTarget } from '../noteLinks';
import { wikilinkPreviewCache, type RichEditorContextValue, type WikilinkPreviewState } from './types';

const t = getT('notes');

export function useWikilinkPreview({
  allNotes,
  src,
  vaultId,
  currentNotePath,
}: {
  allNotes: NoteMeta[];
  src?: string;
  vaultId: string;
  currentNotePath?: string;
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
      const below = req.rect.bottom + 360 < window.innerHeight || req.rect.top < 260;
      const y = below ? req.rect.bottom + 8 : Math.max(12, req.rect.top - 8);
      if (req.editMode) {
        setWikiEditTarget(req.target);
        setWikiEditAlias(req.alias);
      }

      const parsed = parseWikilinkTarget(req.target);
      const matchPath = parsed.pageTarget
        ? resolveNoteMetaByTarget(parsed.pageTarget, allNotes)?.path ?? null
        : currentNotePath && !isDraftNotePath(currentNotePath) && (parsed.heading || parsed.blockId)
          ? currentNotePath
          : null;
      if (!matchPath) {
        setWikiPreview({
          target: req.target,
          alias: req.alias,
          heading: parsed.heading,
          blockId: parsed.blockId,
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

      const cacheKey = `${src ?? ''}::${vaultId}::${matchPath}`;
      const cached = wikilinkPreviewCache.get(cacheKey);
      if (cached && Date.now() - cached.ts < 30_000) {
        setWikiPreview({
          target: req.target,
          alias: req.alias,
          heading: parsed.heading,
          blockId: parsed.blockId,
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
        heading: parsed.heading,
        blockId: parsed.blockId,
        x,
        y,
        below,
        loading: true,
        note: null,
        editMode: Boolean(req.editMode),
        onSaveEdit: req.onSaveEdit,
      });

      void notesCall<NoteDetail>('notes.get', { vaultId, path: matchPath, includeUnlinkedMentions: false }, src)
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
    [allNotes, src, vaultId, currentNotePath],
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
  notesSrc?: string;
  vaultId?: string;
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
  notesSrc,
  vaultId,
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
  const previewBodyRef = useRef<HTMLDivElement>(null);

  const previewMarkdown = useMemo(() => {
    const det = wikiPreview.note;
    if (!det) return '';
    const anchorLine =
      wikiPreview.heading || wikiPreview.blockId
        ? resolveNoteAnchorLine(
            { heading: wikiPreview.heading, blockId: wikiPreview.blockId },
            det.outline,
            det.blocks,
          )
        : null;
    if (anchorLine && det.raw) {
      const lines = det.raw.split('\n');
      const startIdx = Math.max(0, anchorLine - 1);
      const slice = lines.slice(startIdx, startIdx + 28).join('\n').trim();
      if (slice) return slice.slice(0, 2400);
    }
    return (det.body || det.meta.excerpt).trim().slice(0, 2400);
  }, [wikiPreview.note, wikiPreview.heading, wikiPreview.blockId]);

  const previewRendered = useMemo(() => {
    if (!previewMarkdown) return null;
    return renderDiagramMarkdown(previewMarkdown, { extraExtensions: [createNoteReadExtensions()] });
  }, [previewMarkdown]);

  useEffect(() => {
    const root = previewBodyRef.current;
    const det = wikiPreview.note;
    if (!root || !det || !previewRendered) return;
    let alive = true;
    root.querySelectorAll<HTMLElement>('.md-rimg').forEach((el) => {
      const srcAttr = el.dataset.src ?? '';
      if (!srcAttr) return;
      if (/^https?:\/\//i.test(srcAttr)) {
        hydrateWebImage(el, srcAttr, el.dataset.alt ?? '');
        return;
      }
      void loadNoteAssetUrl(vaultId || det.meta.vaultId, srcAttr, det.meta.path, notesSrc).then((url) => {
        if (!alive || !url) return;
        const img = document.createElement('img');
        img.src = url;
        img.className = 'cm-lp-img';
        el.replaceChildren(img);
      });
    });
    return () => {
      alive = false;
    };
  }, [previewRendered, wikiPreview.note, vaultId, notesSrc]);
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
            <span className="nw-wp-title truncate">
              {wikiPreview.note
                ? `${wikiPreview.note.meta.title}${
                    wikiPreview.heading ? ` › #${wikiPreview.heading}` : wikiPreview.blockId ? ` › ^${wikiPreview.blockId}` : ''
                  }`
                : formatWikilinkDisplay(wikiPreview.target)}
            </span>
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
          <div
            ref={previewBodyRef}
            className={`nw-wp-body${previewRendered ? ' is-rich md' : ''}`}
            onClick={(e) => {
              const wl = (e.target as HTMLElement).closest<HTMLElement>('[data-wikilink]');
              if (wl?.dataset.wikilink) {
                e.preventDefault();
                e.stopPropagation();
                setWikiPreview(null);
                onOpenWikilink(wl.dataset.wikilink, { newTab: e.metaKey || e.ctrlKey });
              }
            }}
          >
            {wikiPreview.loading ? (
              '...'
            ) : wikiPreview.note ? (
              previewRendered ? (
                <div dangerouslySetInnerHTML={{ __html: previewRendered.html }} />
              ) : (
                t('historyEmptySnapshot')
              )
            ) : (
              t('wikilinkPreviewMissing')
            )}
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
