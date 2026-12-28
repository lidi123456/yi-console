import { NodeViewContent, NodeViewWrapper, type NodeViewProps } from '@tiptap/react';
import { useContext, useEffect, useRef, useState } from 'react';
import { allowWebImage, isWebImageAllowed } from '../../../chatImages';
import { getT, useLang } from '../../../i18n';
import { isImeComposing } from '../../../keyboard';
import { loadKatex } from '../../../math';
import { renderDiagram } from '../../../mermaid';
import { loadNoteAssetUrl } from '../../../notes';
import { useTheme } from '../../../theme';
import { Icon, type IconName } from '../../Icon';
import { imageMenu } from '../../ImageMenu';
import { openImage } from '../../Lightbox';
import { openMenu } from '../../Overlay';
import { isDraftNotePath } from '../noteDrafts';
import { formatWikilinkDisplay, isWikilinkResolved } from '../noteLinks';
import { CALLOUT_KINDS, RichEditorCtx, type CalloutKind } from './types';

const t = getT('notes');

// ---------------------------------------------------------------------------
// Custom Atom NodeViews: Excalidraw Whiteboard, Vault Image, Mermaid, Math, Wikilink
// ---------------------------------------------------------------------------

function webImgHost(src: string): string {
  try {
    return new URL(src).host || src;
  } catch {
    return src;
  }
}

const tImg = getT('chatImages');

export function WhiteboardNodeView({ node, deleteNode, selected }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const src = String(node.attrs.src ?? '');
  const alt = String(node.attrs.alt ?? '');
  const isRemote = /^https?:\/\//i.test(src);
  const isInlineData = /^(?:data:image\/|blob:)/i.test(src);
  const [webAllowedNow, setWebAllowedNow] = useState(() => (isRemote ? isWebImageAllowed(src) : false));
  const [url, setUrl] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    setWebAllowedNow(isRemote ? isWebImageAllowed(src) : false);
  }, [isRemote, src]);

  useEffect(() => {
    let alive = true;
    setFailed(false);
    if (!src) {
      setUrl(null);
      return;
    }
    if (isInlineData) {
      setUrl(src);
      return;
    }
    if (isRemote) {
      setUrl(webAllowedNow ? src : null);
      return;
    }
    void loadNoteAssetUrl(ctx.vaultId, src, isDraftNotePath(ctx.notePath) ? undefined : ctx.notePath, ctx.notesSrc).then((u) => {
      if (!alive) return;
      if (u) setUrl(u);
      else setFailed(true);
    });
    return () => {
      alive = false;
    };
  }, [ctx.notesSrc, ctx.vaultId, ctx.notePath, src, ctx.assetRev, isInlineData, isRemote, webAllowedNow]);

  return (
    <NodeViewWrapper className={`nw-block-wrap ${!ctx.readOnly && selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div
        className={`nw-board-card cm-lp-board-card${ctx.readOnly ? ' is-readonly' : ''}`}
        data-whiteboard-src={src}
        title={ctx.readOnly ? (url ? t('zoomImage') : undefined) : t('whiteboardEditTitle')}
        onClick={(e) => {
          e.preventDefault();
          e.stopPropagation();
          if (ctx.readOnly) {
            if (url) openImage(url);
            return;
          }
          ctx.onEditWhiteboard(src);
        }}
        onContextMenu={(e) => {
          if (ctx.readOnly && url) {
            e.preventDefault();
            e.stopPropagation();
            imageMenu(e, url);
          }
        }}
      >
        {url ? (
          <img
            className={`cm-lp-img cm-lp-board-img${ctx.readOnly ? ' nw-zoomable-img' : ''}`}
            src={url}
            alt={alt || t('whiteboardAlt')}
            referrerPolicy="no-referrer"
            draggable={false}
          />
        ) : isRemote && !webAllowedNow ? (
          <button
            type="button"
            className="md-rimg-ph"
            onClick={(e) => {
              e.preventDefault();
              e.stopPropagation();
              allowWebImage(src);
              setWebAllowedNow(true);
            }}
          >
            <span className="md-rimg-icon" aria-hidden="true">
              <Icon name="image" size={14} />
            </span>
            <span className="md-rimg-name">{alt || t('whiteboardAlt')}</span>
            <span className="md-rimg-hint">{`${webImgHost(src)} · ${tImg('clickToLoad')}`}</span>
          </button>
        ) : failed ? (
          <span className="cm-lp-img-missing">{`[whiteboard: ${src}]`}</span>
        ) : (
          <span className="cm-lp-img-loading">{t('whiteboardLoading')}</span>
        )}
        {!ctx.readOnly && (
          <div
            className="nw-card-acts"
            onMouseDown={(e) => {
              e.preventDefault();
              e.stopPropagation();
            }}
            onClick={(e) => e.stopPropagation()}
          >
            <button
              type="button"
              className="nw-card-act-btn"
              onClick={() => ctx.onEditWhiteboard(src)}
            >
              <Icon name="edit" size={11} />
              <span>{t('whiteboardEditBadge')}</span>
            </button>
            <button
              type="button"
              className="nw-card-act-btn danger"
              title={t('deleteBlock')}
              aria-label={t('deleteBlock')}
              onClick={() => deleteNode()}
            >
              <Icon name="trash" size={11} />
            </button>
          </div>
        )}
      </div>
    </NodeViewWrapper>
  );
}

export function ImageNodeView({ node, deleteNode, selected }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const src = String(node.attrs.src ?? '');
  const alt = String(node.attrs.alt ?? '');
  const width = typeof node.attrs.width === 'number' && node.attrs.width > 0 ? node.attrs.width : null;
  const height = typeof node.attrs.height === 'number' && node.attrs.height > 0 ? node.attrs.height : null;
  const isRemote = /^https?:\/\//i.test(src);
  const isInlineData = /^(?:data:image\/|blob:)/i.test(src);
  const [webAllowedNow, setWebAllowedNow] = useState(() => (isRemote ? isWebImageAllowed(src) : false));
  const [url, setUrl] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    setWebAllowedNow(isRemote ? isWebImageAllowed(src) : false);
  }, [isRemote, src]);

  useEffect(() => {
    let alive = true;
    setFailed(false);
    if (!src) {
      setUrl(null);
      return;
    }
    if (isInlineData) {
      setUrl(src);
      return;
    }
    if (isRemote) {
      // Follow app privacy policy: never auto-fetch external http(s) images in Live Mode before explicit click
      setUrl(webAllowedNow ? src : null);
      return;
    }
    void loadNoteAssetUrl(ctx.vaultId, src, isDraftNotePath(ctx.notePath) ? undefined : ctx.notePath, ctx.notesSrc).then((u) => {
      if (!alive) return;
      if (u) setUrl(u);
      else setFailed(true);
    });
    return () => {
      alive = false;
    };
  }, [ctx.notesSrc, ctx.vaultId, ctx.notePath, src, ctx.assetRev, isInlineData, isRemote, webAllowedNow]);

  return (
    <NodeViewWrapper className={`nw-block-wrap ${!ctx.readOnly && selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div className="nw-img-card">
        {url ? (
          <img
            className="cm-lp-img nw-zoomable-img"
            src={url}
            alt={alt}
            style={{
              ...(width ? { width: `${width}px`, maxWidth: '100%' } : {}),
              ...(height ? { height: `${height}px`, maxHeight: 'none', objectFit: 'contain' } : {}),
            }}
            title={t('zoomImage')}
            referrerPolicy="no-referrer"
            draggable={false}
            onClick={(e) => {
              e.stopPropagation();
              openImage(url);
            }}
            onContextMenu={(e) => {
              e.preventDefault();
              e.stopPropagation();
              imageMenu(e, url);
            }}
          />
        ) : isRemote && !webAllowedNow ? (
          <button
            type="button"
            className="md-rimg-ph"
            onClick={(e) => {
              e.preventDefault();
              e.stopPropagation();
              allowWebImage(src);
              setWebAllowedNow(true);
            }}
          >
            <span className="md-rimg-icon" aria-hidden="true">
              <Icon name="image" size={14} />
            </span>
            <span className="md-rimg-name">{alt || tImg('image')}</span>
            <span className="md-rimg-hint">{`${webImgHost(src)} · ${tImg('clickToLoad')}`}</span>
          </button>
        ) : failed ? (
          <span className="cm-lp-img-missing">{`[img: ${src}]`}</span>
        ) : (
          <span className="cm-lp-img-loading">{alt || src}</span>
        )}
        {!ctx.readOnly && (
          <div
            className="nw-card-acts"
            onMouseDown={(e) => {
              e.preventDefault();
              e.stopPropagation();
            }}
            onClick={(e) => e.stopPropagation()}
          >
            {url && (
              <button
                type="button"
                className="nw-card-act-btn"
                title={t('zoomImage')}
                aria-label={t('zoomImage')}
                onClick={(e) => {
                  e.stopPropagation();
                  openImage(url);
                }}
              >
                <Icon name="zoom" size={11} />
              </button>
            )}
            <button
              type="button"
              className="nw-card-act-btn danger"
              title={t('deleteBlock')}
              aria-label={t('deleteBlock')}
              onClick={() => deleteNode()}
            >
              <Icon name="trash" size={11} />
            </button>
          </div>
        )}
      </div>
    </NodeViewWrapper>
  );
}

export function MermaidNodeView({ node, updateAttributes, deleteNode, selected, getPos }: NodeViewProps) {
  useLang();
  const [, appDark] = useTheme();
  const ctx = useContext(RichEditorCtx);
  const code = String(node.attrs.code ?? '');
  const [editing, setEditing] = useState(!ctx.readOnly && !code.trim());
  const [svgUrl, setSvgUrl] = useState<string | null>(null);
  const [renderErr, setRenderErr] = useState(false);

  useEffect(() => {
    if (ctx.readOnly) setEditing(false);
  }, [ctx.readOnly]);

  useEffect(() => {
    let alive = true;
    let objUrl: string | null = null;
    setRenderErr(false);
    const trimmed = code.trim();
    if (!trimmed) {
      setSvgUrl(null);
      return;
    }
    void renderDiagram(trimmed, appDark, 'Inter, sans-serif', 13)
      .then((res) => {
        if (!alive) return;
        if (res.svg) {
          const blob = new Blob([res.svg], { type: 'image/svg+xml' });
          objUrl = URL.createObjectURL(blob);
          setSvgUrl(objUrl);
        } else {
          setRenderErr(true);
        }
      })
      .catch(() => {
        if (alive) setRenderErr(true);
      });
    return () => {
      alive = false;
      if (objUrl) URL.revokeObjectURL(objUrl);
    };
  }, [code, appDark]);

  const nodePos = typeof getPos === 'function' ? getPos() : undefined;
  const isFindHit = typeof nodePos === 'number' && ctx.cardFindHits.has(nodePos);
  const isFindActive = typeof nodePos === 'number' && ctx.activeCardFindPos === nodePos;

  return (
    <NodeViewWrapper className={`nw-block-wrap ${!ctx.readOnly && selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div
        className={`nw-mermaid-card cm-lp-diagram${isFindHit ? ' is-find-hit' : ''}${isFindActive ? ' is-find-active' : ''}`}
        data-find-active={isFindActive ? '1' : undefined}
      >
        <div
          className={`nw-mermaid-stage${ctx.readOnly && svgUrl ? ' nw-zoomable-img' : ctx.readOnly ? ' is-readonly' : ''}`}
          onClick={() => {
            if (ctx.readOnly) {
              if (svgUrl) openImage(svgUrl);
              return;
            }
            setEditing(true);
          }}
          title={ctx.readOnly ? (svgUrl ? t('zoomImage') : undefined) : t('editSource')}
        >
          {svgUrl ? (
            <img className="cm-lp-diagram-img" src={svgUrl} alt={t('slashMermaid')} draggable={false} />
          ) : renderErr ? (
            <pre className="nw-code-fallback">{code}</pre>
          ) : (
            <span className="cm-lp-img-loading">{t('slashMermaid')}</span>
          )}
        </div>
        {!ctx.readOnly && (
          <div
            className="nw-card-acts"
            onMouseDown={(e) => {
              e.preventDefault();
              e.stopPropagation();
            }}
            onClick={(e) => e.stopPropagation()}
          >
            <button
              type="button"
              className="nw-card-act-btn"
              title={t('mermaidToBoard')}
              onClick={() => {
                const pos = typeof getPos === 'function' ? getPos() : undefined;
                if (typeof pos === 'number') ctx.onConvertMermaid(code, pos);
              }}
            >
              <Icon name="edit" size={11} />
              <span>{t('mermaidToBoard')}</span>
            </button>
            <button
              type="button"
              className="nw-card-act-btn"
              onClick={() => setEditing((v) => !v)}
            >
              <Icon name="code" size={11} />
              <span>{editing ? t('doneEditing') : t('editSource')}</span>
            </button>
            <button
              type="button"
              className="nw-card-act-btn danger"
              title={t('deleteBlock')}
              aria-label={t('deleteBlock')}
              onClick={() => deleteNode()}
            >
              <Icon name="trash" size={11} />
            </button>
          </div>
        )}
        {!ctx.readOnly && editing && (
          <div className="nw-inline-src" onClick={(e) => e.stopPropagation()}>
            <textarea
              className="nw-inline-textarea mono"
              rows={Math.max(4, Math.min(12, code.split('\n').length + 1))}
              value={code}
              placeholder={t('mermaidPlaceholder')}
              onChange={(e) => updateAttributes({ code: e.target.value })}
              onKeyDown={(e) => {
                if (isImeComposing(e)) return;
                if (e.key === 'Escape') {
                  e.preventDefault();
                  setEditing(false);
                }
              }}
            />
          </div>
        )}
      </div>
    </NodeViewWrapper>
  );
}

export function MathNodeView({ node, updateAttributes, deleteNode, selected, getPos }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const tex = String(node.attrs.tex ?? '');
  const [editing, setEditing] = useState(!ctx.readOnly && !tex.trim());
  const [html, setHtml] = useState('');

  useEffect(() => {
    if (ctx.readOnly) setEditing(false);
  }, [ctx.readOnly]);

  useEffect(() => {
    let alive = true;
    const trimmed = tex.trim();
    if (!trimmed) {
      setHtml('');
      return;
    }
    void loadKatex()
      .then((katex) => {
        if (!alive) return;
        setHtml(
          katex.renderToString(trimmed, {
            displayMode: true,
            throwOnError: false,
            trust: false,
            maxSize: 10,
            maxExpand: 1000,
          }),
        );
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [tex]);

  const nodePos = typeof getPos === 'function' ? getPos() : undefined;
  const isFindHit = typeof nodePos === 'number' && ctx.cardFindHits.has(nodePos);
  const isFindActive = typeof nodePos === 'number' && ctx.activeCardFindPos === nodePos;

  return (
    <NodeViewWrapper className={`nw-block-wrap ${!ctx.readOnly && selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div
        className={`nw-math-card cm-lp-math${isFindHit ? ' is-find-hit' : ''}${isFindActive ? ' is-find-active' : ''}`}
        data-find-active={isFindActive ? '1' : undefined}
      >
        <div
          className={`nw-math-stage${ctx.readOnly ? ' is-readonly' : ''}`}
          onClick={() => {
            if (!ctx.readOnly) setEditing(true);
          }}
          title={ctx.readOnly ? undefined : t('editSource')}
          dangerouslySetInnerHTML={{ __html: html || `<span class="muted small">${t('mathPlaceholder')}</span>` }}
        />
        {!ctx.readOnly && (
          <div
            className="nw-card-acts"
            onMouseDown={(e) => {
              e.preventDefault();
              e.stopPropagation();
            }}
            onClick={(e) => e.stopPropagation()}
          >
            <button type="button" className="nw-card-act-btn" onClick={() => setEditing((v) => !v)}>
              <Icon name="edit" size={11} />
              <span>{editing ? t('doneEditing') : t('editSource')}</span>
            </button>
            <button
              type="button"
              className="nw-card-act-btn danger"
              title={t('deleteBlock')}
              aria-label={t('deleteBlock')}
              onClick={() => deleteNode()}
            >
              <Icon name="trash" size={11} />
            </button>
          </div>
        )}
        {!ctx.readOnly && editing && (
          <div className="nw-inline-src" onClick={(e) => e.stopPropagation()}>
            <textarea
              className="nw-inline-input mono"
              rows={Math.max(2, Math.min(8, tex.split('\n').length))}
              value={tex}
              placeholder={t('mathPlaceholder')}
              autoFocus
              onChange={(e) => updateAttributes({ tex: e.target.value })}
              onKeyDown={(e) => {
                if (isImeComposing(e)) return;
                if (e.key === 'Escape' || ((e.metaKey || e.ctrlKey) && e.key === 'Enter')) {
                  e.preventDefault();
                  setEditing(false);
                }
              }}
            />
          </div>
        )}
      </div>
    </NodeViewWrapper>
  );
}

export function WikilinkNodeView({ node, updateAttributes }: NodeViewProps) {
  const ctx = useContext(RichEditorCtx);
  const target = String(node.attrs.target ?? '');
  const alias = String(node.attrs.alias ?? '');
  const label = formatWikilinkDisplay(target, alias);
  const resolved = target ? isWikilinkResolved(target, ctx.allNotes) : false;
  const hoverTimerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (hoverTimerRef.current) window.clearTimeout(hoverTimerRef.current);
    },
    [],
  );

  const saveEdit = (nextTarget: string, nextAlias: string) => {
    const cleanTarget = nextTarget.trim();
    if (!cleanTarget) return;
    const cleanAlias = nextAlias.trim();
    updateAttributes({ target: cleanTarget, alias: cleanAlias && cleanAlias !== cleanTarget ? cleanAlias : null });
  };

  return (
    <NodeViewWrapper
      as="span"
      className={`cm-lp-wikilink nw-wikilink${resolved ? '' : ' is-unresolved'}`}
      data-wikilink={target}
      contentEditable={false}
      onMouseEnter={(e: React.MouseEvent<HTMLSpanElement>) => {
        if (!target) return;
        const rect = e.currentTarget.getBoundingClientRect();
        if (hoverTimerRef.current) window.clearTimeout(hoverTimerRef.current);
        hoverTimerRef.current = window.setTimeout(() => {
          ctx.onHoverWikilink({ target, alias, rect, onSaveEdit: saveEdit });
        }, 280);
      }}
      onMouseLeave={() => {
        if (hoverTimerRef.current) {
          window.clearTimeout(hoverTimerRef.current);
          hoverTimerRef.current = null;
        }
        ctx.onHoverWikilink(null);
      }}
      onClick={(e: React.MouseEvent) => {
        e.preventDefault();
        e.stopPropagation();
        if (hoverTimerRef.current) window.clearTimeout(hoverTimerRef.current);
        ctx.onHoverWikilink(null);
        if (target) ctx.onOpenWikilink(target, { newTab: e.metaKey || e.ctrlKey });
      }}
      onAuxClick={(e: React.MouseEvent) => {
        if (e.button === 1 && target) {
          e.preventDefault();
          e.stopPropagation();
          ctx.onOpenWikilink(target, { newTab: true });
        }
      }}
      onContextMenu={(e: React.MouseEvent<HTMLSpanElement>) => {
        if (ctx.readOnly) return;
        e.preventDefault();
        e.stopPropagation();
        if (hoverTimerRef.current) window.clearTimeout(hoverTimerRef.current);
        const rect = e.currentTarget.getBoundingClientRect();
        ctx.onHoverWikilink({ target, alias, rect, editMode: true, onSaveEdit: saveEdit });
      }}
    >
      {label}
    </NodeViewWrapper>
  );
}

function calloutKindLabel(kind: CalloutKind): string {
  switch (kind) {
    case 'tip':
      return t('calloutTip');
    case 'important':
      return t('calloutImportant');
    case 'warning':
      return t('calloutWarning');
    case 'caution':
      return t('calloutCaution');
    default:
      return t('calloutNote');
  }
}

function calloutKindIcon(kind: CalloutKind): IconName {
  switch (kind) {
    case 'tip':
      return 'bolt';
    case 'important':
      return 'star';
    case 'warning':
    case 'caution':
      return 'alert';
    default:
      return 'note';
  }
}

export function CalloutNodeView({ node, updateAttributes, deleteNode }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const rawKind = String(node.attrs.kind ?? 'note').toLowerCase();
  const kind: CalloutKind = (CALLOUT_KINDS as readonly string[]).includes(rawKind) ? (rawKind as CalloutKind) : 'note';
  const title = String(node.attrs.title ?? '');

  return (
    <NodeViewWrapper className={`nw-callout kind-${kind}`}>
      <div className="nw-callout-hd" contentEditable={false}>
        {ctx.readOnly ? (
          <span className="nw-callout-kind-btn is-readonly">
            <Icon name={calloutKindIcon(kind)} size={13} />
            <span>{calloutKindLabel(kind)}</span>
          </span>
        ) : (
          <button
            type="button"
            className="nw-callout-kind-btn"
            title={calloutKindLabel(kind)}
            onMouseDown={(e) => e.preventDefault()}
            onClick={(e) => {
              openMenu(
                e,
                CALLOUT_KINDS.map((k) => ({
                  label: calloutKindLabel(k),
                  icon: calloutKindIcon(k),
                  active: k === kind,
                  run: () => updateAttributes({ kind: k }),
                })),
              );
            }}
          >
            <Icon name={calloutKindIcon(kind)} size={13} />
            <span>{calloutKindLabel(kind)}</span>
          </button>
        )}
        {ctx.readOnly ? (
          <span className="nw-callout-title-ro">{title}</span>
        ) : (
          <input
            type="text"
            className="nw-callout-title-in"
            value={title}
            placeholder={t('calloutTitlePh')}
            onChange={(e) => updateAttributes({ title: e.target.value })}
          />
        )}
        {!ctx.readOnly && (
          <button
            type="button"
            className="nw-callout-del"
            title={t('deleteBlock')}
            aria-label={t('deleteBlock')}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => deleteNode()}
          >
            <Icon name="trash" size={11} />
          </button>
        )}
      </div>
      <NodeViewContent className="nw-callout-body" />
    </NodeViewWrapper>
  );
}
