// Obsidian-style minimal 2px left-bar transclusion (`![[Note]]`, `![[Note#Heading]]`, `![[Note#^block-id]]`)
// and streaming media embeds (`![[doc.pdf#page=2]]`, `![[audio.mp3]]`, `![[video.mp4]]`).
// Uses `EmbedChainCtx` to prevent cycles & cap nesting at MAX_EMBED_DEPTH = 3, and resolves nested
// relative assets strictly against the embedded source note's `resolvedPath`.

import { NodeViewWrapper, type NodeViewProps } from '@tiptap/react';
import { createContext, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { hydrateWebImage } from '../../../chatImages';
import { createNoteReadExtensions } from '../../../chatMarkdownHtml';
import { getT, useLang } from '../../../i18n';
import { isImeComposing } from '../../../keyboard';
import { loadKatex } from '../../../math';
import { renderDiagram } from '../../../mermaid';
import {
  loadNoteAssetUrl,
  loadNoteMediaUrl,
  notesCall,
  useNotesState,
  type AssetStreamInfo,
  type EmbedResolveResult,
} from '../../../notes';
import { useTheme } from '../../../theme';
import { renderDiagramMarkdown } from '../../../util';
import { Icon } from '../../Icon';
import { openImage } from '../../Lightbox';
import { isDraftNotePath } from '../noteDrafts';
import { formatWikilinkDisplay, parseWikilinkTarget } from '../noteLinks';
import { buildPdfFragment } from '../pdf/pdfFragment';
import { PdfSandboxView } from '../pdf/PdfSandboxView';
import { RichEditorCtx } from './types';

const t = getT('notes');
const EMBED_SYNTAX_OPEN = '![[';
const EMBED_SYNTAX_CLOSE = ']]';

export const MAX_EMBED_DEPTH = 3;

export const EmbedChainCtx = createContext<{ ancestors: readonly string[]; depth: number }>({
  ancestors: [],
  depth: 0,
});

function appendEmbedAncestors(
  base: readonly string[],
  resolvedPath: string,
  anchor?: string,
): string[] {
  const next = [...base];
  if (resolvedPath && !next.includes(resolvedPath)) next.push(resolvedPath);
  if (resolvedPath && anchor) {
    const anchorKey = `${resolvedPath}#${anchor}`;
    if (!next.includes(anchorKey)) next.push(anchorKey);
  }
  return next;
}

function NestedEmbedCard({
  target,
  sourcePath,
  vaultId,
  notesSrc,
  onOpenWikilink,
}: {
  target: string;
  sourcePath: string;
  vaultId: string;
  notesSrc?: string;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
}) {
  const chain = useContext(EmbedChainCtx);
  const version = useNotesState((s) => s.version);
  const [res, setRes] = useState<EmbedResolveResult | null>(null);
  const [loading, setLoading] = useState(true);
  const loadedKeyRef = useRef('');
  const ancestorsKey = chain.ancestors.join('\0');

  useEffect(() => {
    if (chain.depth >= MAX_EMBED_DEPTH) {
      setLoading(false);
      return;
    }
    let alive = true;
    const reqKey = `${vaultId}\0${sourcePath}\0${target}\0${notesSrc ?? ''}`;
    if (loadedKeyRef.current !== reqKey) {
      setLoading(true);
    }
    const ancestorsPayload = ancestorsKey ? ancestorsKey.split('\0') : [];
    void notesCall<EmbedResolveResult>(
      'notes.resolveEmbed',
      {
        vaultId,
        sourcePath,
        target,
        ancestors: ancestorsPayload,
      },
      notesSrc,
    )
      .then((r) => {
        if (alive) {
          loadedKeyRef.current = reqKey;
          setRes(r);
          setLoading(false);
        }
      })
      .catch(() => {
        if (alive) {
          loadedKeyRef.current = '';
          setRes(null);
          setLoading(false);
        }
      });
    return () => {
      alive = false;
    };
  }, [vaultId, sourcePath, target, notesSrc, version, ancestorsKey, chain.depth]);

  const childChain = useMemo(
    () => ({
      ancestors: res?.resolvedPath
        ? appendEmbedAncestors(chain.ancestors, res.resolvedPath, res.anchor)
        : chain.ancestors,
      depth: chain.depth + 1,
    }),
    [chain.ancestors, chain.depth, res?.resolvedPath, res?.anchor],
  );

  if (chain.depth >= MAX_EMBED_DEPTH) {
    return (
      <div className="nw-embed-card is-notice">
        <button type="button" className="nw-embed-open-inline" onClick={() => onOpenWikilink(target)}>
          {`${t('embedDepthLimit')} · ${formatWikilinkDisplay(target)}`}
        </button>
      </div>
    );
  }
  if (loading) return <div className="nw-embed-card is-loading">{t('embedLoading')}</div>;
  if (!res || res.kind === 'missing') {
    return (
      <div className="nw-embed-card is-missing">
        <button type="button" className="nw-embed-open-inline" onClick={() => onOpenWikilink(target)}>
          {t('embedMissing', { target })}
        </button>
      </div>
    );
  }
  if (res.kind === 'cycle') {
    return (
      <div className="nw-embed-card is-notice">
        <button type="button" className="nw-embed-open-inline" onClick={() => onOpenWikilink(target)}>
          {t('embedCycle', { target: res.title || target })}
        </button>
      </div>
    );
  }
  if (res.kind !== 'note' || !res.markdown || !res.resolvedPath) {
    return (
      <div className="nw-embed-card is-notice">
        <button type="button" className="nw-embed-open-inline" onClick={() => onOpenWikilink(target)}>
          {formatWikilinkDisplay(target)}
        </button>
      </div>
    );
  }

  return (
    <EmbedChainCtx.Provider value={childChain}>
      <div className="nw-embed-card is-nested">
        <EmbedMarkdownBody
          markdown={res.markdown}
          resolvedPath={res.resolvedPath}
          vaultId={vaultId}
          notesSrc={notesSrc}
          onOpenWikilink={onOpenWikilink}
        />
      </div>
    </EmbedChainCtx.Provider>
  );
}

/** Render embedded Markdown segments (including nested `![[...]]` transclusions) with relative assets
 *  resolved strictly against `resolvedPath` (the embedded source note, never the host note). */
function EmbedMarkdownBody({
  markdown,
  resolvedPath,
  vaultId,
  notesSrc,
  onOpenWikilink,
}: {
  markdown: string;
  resolvedPath: string;
  vaultId: string;
  notesSrc?: string;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
}) {
  const [, appDark] = useTheme();
  const assetRev = useNotesState((s) => s.assetRev);
  const hostRef = useRef<HTMLDivElement>(null);

  // Split out standalone `![[Note...]]` transclusion lines so they render recursively with EmbedChainCtx
  const segments = useMemo(() => {
    const out: Array<{ kind: 'md'; text: string } | { kind: 'embed'; target: string }> = [];
    const mdBuf: string[] = [];
    let inFence = false;
    for (const line of markdown.split(/\r?\n/)) {
      const trimmed = line.trim();
      if (/^(`{3,}|~{3,})/.test(trimmed)) inFence = !inFence;
      if (!inFence && /^!\[\[([^\]|]+?)(?:\|[^\]]*)?\]\]$/.test(trimmed)) {
        const inner = trimmed.slice(3, -2).split('|')[0].trim();
        const page = inner.split('#')[0].trim();
        const isImg = /\.(?:png|jpe?g|gif|webp|svg)$/i.test(page);
        if (!isImg && inner) {
          if (mdBuf.length > 0) {
            out.push({ kind: 'md', text: mdBuf.join('\n') });
            mdBuf.length = 0;
          }
          out.push({ kind: 'embed', target: inner });
          continue;
        }
      }
      mdBuf.push(line);
    }
    if (mdBuf.length > 0) out.push({ kind: 'md', text: mdBuf.join('\n') });
    return out;
  }, [markdown]);

  const renderedSegments = useMemo(
    () =>
      segments.map((seg) =>
        seg.kind === 'md'
          ? {
              kind: 'md' as const,
              rendered: renderDiagramMarkdown(seg.text, { extraExtensions: [createNoteReadExtensions()] }),
            }
          : seg,
      ),
    [segments],
  );

  // Hydrate relative images, Mermaid diagrams, and KaTeX inside embedded HTML using `resolvedPath`
  useEffect(() => {
    const root = hostRef.current;
    if (!root) return;
    let alive = true;
    const blobUrls: string[] = [];

    root.querySelectorAll<HTMLElement>('.md-rimg').forEach((el) => {
      const srcAttr = el.dataset.src ?? '';
      if (!srcAttr) return;
      if (/^https?:\/\//i.test(srcAttr)) {
        hydrateWebImage(el, srcAttr, el.dataset.alt ?? '');
        return;
      }
      void loadNoteAssetUrl(vaultId, srcAttr, resolvedPath, notesSrc).then((url) => {
        if (!alive || !url) return;
        const img = document.createElement('img');
        img.src = url;
        img.className = 'cm-lp-img nw-zoomable-img';
        el.replaceChildren(img);
      });
    });

    for (const seg of renderedSegments) {
      if (seg.kind !== 'md') continue;
      if (seg.rendered.diagrams.length > 0) {
        root.querySelectorAll<HTMLElement>(`[data-diagram="${seg.rendered.marker}"]`).forEach((el) => {
          const item = seg.rendered.diagrams[Number(el.dataset.index)];
          if (!item) return;
          void renderDiagram(item.source, appDark, 'Inter, sans-serif', 12)
            .then((r) => {
              if (!alive || !r.svg) return;
              const u = URL.createObjectURL(new Blob([r.svg], { type: 'image/svg+xml' }));
              blobUrls.push(u);
              const img = document.createElement('img');
              img.src = u;
              img.className = 'cm-lp-diagram-img';
              el.replaceChildren(img);
            })
            .catch(() => {});
        });
      }
      if (seg.rendered.maths.length > 0) {
        void loadKatex()
          .then((katex) => {
            if (!alive) return;
            root.querySelectorAll<HTMLElement>(`[data-math="${seg.rendered.marker}"]`).forEach((el) => {
              const item = seg.rendered.maths[Number(el.dataset.index)];
              if (!item) return;
              el.innerHTML = katex.renderToString(item.tex, {
                displayMode: item.display,
                throwOnError: false,
                trust: false,
                maxSize: 10,
                maxExpand: 1000,
              });
            });
          })
          .catch(() => {});
      }
    }

    return () => {
      alive = false;
      for (const u of blobUrls) URL.revokeObjectURL(u);
    };
  }, [renderedSegments, vaultId, resolvedPath, notesSrc, assetRev, appDark]);

  return (
    <div
      ref={hostRef}
      className="nw-embed-body md"
      onClick={(e) => {
        const el = e.target as HTMLElement;
        const wl = el.closest<HTMLElement>('[data-wikilink]');
        if (wl?.dataset.wikilink) {
          e.preventDefault();
          e.stopPropagation();
          onOpenWikilink(wl.dataset.wikilink, { newTab: e.metaKey || e.ctrlKey });
          return;
        }
        if (el instanceof HTMLImageElement && el.src) {
          e.preventDefault();
          e.stopPropagation();
          openImage(el.src);
        }
      }}
    >
      {renderedSegments.map((seg, i) =>
        seg.kind === 'embed' ? (
          <NestedEmbedCard
            key={`emb-${i}-${seg.target}`}
            target={seg.target}
            sourcePath={resolvedPath}
            vaultId={vaultId}
            notesSrc={notesSrc}
            onOpenWikilink={onOpenWikilink}
          />
        ) : (
          <div key={`md-${i}`} dangerouslySetInnerHTML={{ __html: seg.rendered.html }} />
        ),
      )}
    </div>
  );
}

export function EmbedNodeView({ node, updateAttributes, deleteNode, selected }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const chain = useContext(EmbedChainCtx);
  const version = useNotesState((s) => s.version);
  const target = String(node.attrs.target ?? '').trim();
  const alias = String(node.attrs.alias ?? '').trim();
  const parsed = useMemo(() => parseWikilinkTarget(target), [target]);
  const isBlockEmbed = Boolean(parsed.blockId);

  const [res, setRes] = useState<EmbedResolveResult | null>(null);
  const [loading, setLoading] = useState(true);
  const [editing, setEditing] = useState(false);
  const [editDraft, setEditDraft] = useState(target);
  const loadedKeyRef = useRef('');

  const hostAncestors = useMemo(() => {
    const base = [...chain.ancestors];
    if (ctx.notePath && !isDraftNotePath(ctx.notePath) && !base.includes(ctx.notePath)) {
      base.push(ctx.notePath);
    }
    return base;
  }, [chain.ancestors, ctx.notePath]);
  const hostAncestorsKey = hostAncestors.join('\0');

  useEffect(() => {
    if (!target) {
      loadedKeyRef.current = '';
      setRes(null);
      setLoading(false);
      return;
    }
    let alive = true;
    const reqKey = `${ctx.vaultId}\0${ctx.notePath}\0${target}\0${ctx.notesSrc ?? ''}`;
    if (loadedKeyRef.current !== reqKey) {
      setLoading(true);
    }
    const ancestorsPayload = hostAncestorsKey ? hostAncestorsKey.split('\0') : [];
    void notesCall<EmbedResolveResult>(
      'notes.resolveEmbed',
      {
        vaultId: ctx.vaultId,
        sourcePath: isDraftNotePath(ctx.notePath) ? undefined : ctx.notePath,
        target,
        ancestors: ancestorsPayload,
      },
      ctx.notesSrc,
    )
      .then((r) => {
        if (alive) {
          loadedKeyRef.current = reqKey;
          setRes(r);
          setLoading(false);
        }
      })
      .catch(() => {
        if (alive) {
          loadedKeyRef.current = '';
          setRes(null);
          setLoading(false);
        }
      });
    return () => {
      alive = false;
    };
  }, [ctx.vaultId, ctx.notePath, ctx.notesSrc, target, hostAncestorsKey, version]);

  const childChain = useMemo(
    () => ({
      ancestors: res?.resolvedPath
        ? appendEmbedAncestors(hostAncestors, res.resolvedPath, res.anchor)
        : hostAncestors,
      depth: chain.depth + 1,
    }),
    [hostAncestors, chain.depth, res?.resolvedPath, res?.anchor],
  );

  const commitEdit = () => {
    const next = editDraft.trim();
    setEditing(false);
    if (next && next !== target) {
      updateAttributes({ target: next });
    }
  };

  const displayTitle = alias || (res?.title ? formatWikilinkDisplay(parsed.blockId ? `${res.title}#^${parsed.blockId}` : parsed.heading ? `${res.title}#${parsed.heading}` : res.title) : formatWikilinkDisplay(target));

  return (
    <NodeViewWrapper
      className={`nw-block-wrap nw-embed-wrap ${!ctx.readOnly && selected ? 'is-selected' : ''}`}
      contentEditable={false}
    >
      <div className={`nw-embed-card${isBlockEmbed ? ' is-block-embed' : ''}${res?.kind === 'missing' ? ' is-missing' : ''}`}>
        {/* Hover top-right minimal actions: open source [↗], edit [✎], delete */}
        <div
          className="nw-embed-acts"
          onMouseDown={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
        >
          <button
            type="button"
            className="nw-embed-act-btn"
            title={t('embedOpenSource')}
            aria-label={t('embedOpenSource')}
            onClick={(e) => {
              e.stopPropagation();
              ctx.onOpenWikilink(target, { newTab: e.metaKey || e.ctrlKey });
            }}
          >
            <Icon name="external" size={12} />
          </button>
          {!ctx.readOnly && (
            <>
              <button
                type="button"
                className="nw-embed-act-btn"
                title={t('editSource')}
                aria-label={t('editSource')}
                onClick={(e) => {
                  e.stopPropagation();
                  setEditDraft(target);
                  setEditing((v) => !v);
                }}
              >
                <Icon name="edit" size={11} />
              </button>
              <button
                type="button"
                className="nw-embed-act-btn danger"
                title={t('deleteBlock')}
                aria-label={t('deleteBlock')}
                onClick={(e) => {
                  e.stopPropagation();
                  deleteNode();
                }}
              >
                <Icon name="trash" size={11} />
              </button>
            </>
          )}
        </div>

        {editing && !ctx.readOnly ? (
          <div className="nw-embed-edit-row">
            <span className="mono nw-embed-syntax">{EMBED_SYNTAX_OPEN}</span>
            <input
              autoFocus
              className="nw-inline-input"
              value={editDraft}
              onChange={(e) => setEditDraft(e.target.value)}
              onBlur={commitEdit}
              onKeyDown={(e) => {
                if (isImeComposing(e)) return;
                if (e.key === 'Enter') {
                  e.preventDefault();
                  commitEdit();
                } else if (e.key === 'Escape') {
                  e.preventDefault();
                  setEditing(false);
                }
              }}
            />
            <span className="mono nw-embed-syntax">{EMBED_SYNTAX_CLOSE}</span>
          </div>
        ) : (
          <>
            {!isBlockEmbed && (
              <div className="nw-embed-hd">
                <button
                  type="button"
                  className="nw-embed-title truncate"
                  onClick={(e) => ctx.onOpenWikilink(target, { newTab: e.metaKey || e.ctrlKey })}
                >
                  {displayTitle}
                </button>
              </div>
            )}
            {loading ? (
              <div className="nw-embed-state">{t('embedLoading')}</div>
            ) : !res || res.kind === 'missing' ? (
              <div className="nw-embed-state">
                <button
                  type="button"
                  className="nw-embed-open-inline"
                  onClick={(e) => ctx.onOpenWikilink(target, { newTab: e.metaKey || e.ctrlKey })}
                >
                  {t('embedMissing', { target })}
                </button>
              </div>
            ) : res.kind === 'cycle' ? (
              <div className="nw-embed-state">
                <button
                  type="button"
                  className="nw-embed-open-inline"
                  onClick={(e) => ctx.onOpenWikilink(target, { newTab: e.metaKey || e.ctrlKey })}
                >
                  {t('embedCycle', { target: res.title || target })}
                </button>
              </div>
            ) : res.markdown && res.resolvedPath ? (
              <EmbedChainCtx.Provider value={childChain}>
                <EmbedMarkdownBody
                  markdown={res.markdown}
                  resolvedPath={res.resolvedPath}
                  vaultId={ctx.vaultId}
                  notesSrc={ctx.notesSrc}
                  onOpenWikilink={ctx.onOpenWikilink}
                />
                {res.truncated && (
                  <button
                    type="button"
                    className="nw-embed-trunc"
                    onClick={(e) => ctx.onOpenWikilink(target, { newTab: e.metaKey || e.ctrlKey })}
                  >
                    {t('embedTruncated')}
                  </button>
                )}
              </EmbedChainCtx.Provider>
            ) : (
              <div className="nw-embed-state">{t('embedEmpty')}</div>
            )}
          </>
        )}
      </div>
    </NodeViewWrapper>
  );
}

/** Streaming media embed card for PDF (`![[doc.pdf#page=2]]`, `#page=2&selection=...`, `#page=2&rect=...`),
 *  audio (`![[clip.mp3]]`), and video (`![[demo.mp4]]`). */
export function MediaEmbedNodeView({ node, deleteNode, selected }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const target = String(node.attrs.target ?? '').trim();
  const alias = String(node.attrs.alias ?? '').trim();
  const hashIdx = target.indexOf('#');
  const relPath = (hashIdx >= 0 ? target.slice(0, hashIdx) : target).trim();
  const frag = hashIdx >= 0 ? target.slice(hashIdx + 1).trim() : '';
  const fileName = relPath.split('/').pop() || relPath;
  const isPdfTarget = /\.pdf$/i.test(relPath);

  const [media, setMedia] = useState<{ url: string; info: AssetStreamInfo } | null>(null);
  const [loading, setLoading] = useState(!isPdfTarget);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    if (isPdfTarget) {
      setLoading(false);
      setFailed(false);
      return;
    }
    if (!relPath) {
      setLoading(false);
      setFailed(true);
      return;
    }
    let alive = true;
    setLoading(true);
    setFailed(false);
    void loadNoteMediaUrl(
      ctx.vaultId,
      relPath,
      isDraftNotePath(ctx.notePath) ? undefined : ctx.notePath,
      ctx.notesSrc,
    ).then((res) => {
      if (!alive) return;
      if (res) setMedia(res);
      else setFailed(true);
      setLoading(false);
    });
    return () => {
      alive = false;
    };
  }, [ctx.vaultId, ctx.notePath, ctx.notesSrc, ctx.assetRev, relPath, isPdfTarget]);

  const label = alias || fileName;
  const deleteBtn = !ctx.readOnly ? (
    <button
      type="button"
      className="nw-embed-act-btn danger nw-media-del"
      title={t('deleteBlock')}
      aria-label={t('deleteBlock')}
      onClick={(e) => {
        e.stopPropagation();
        deleteNode();
      }}
    >
      <Icon name="trash" size={11} />
    </button>
  ) : null;

  if (isPdfTarget) {
    return (
      <NodeViewWrapper
        className={`nw-block-wrap nw-embed-wrap ${!ctx.readOnly && selected ? 'is-selected' : ''}`}
        contentEditable={false}
      >
        <PdfSandboxView
          vaultId={ctx.vaultId}
          relPath={relPath}
          notePath={isDraftNotePath(ctx.notePath) ? undefined : ctx.notePath}
          notesSrc={ctx.notesSrc}
          fragment={frag}
          label={label}
          variant="embed"
          assetRev={ctx.assetRev}
          embedHeaderActions={deleteBtn}
          onOpenFullTab={(canonicalRel, nav) => {
            const nextFrag = nav
              ? buildPdfFragment({
                  page: nav.page ?? 1,
                  selection: nav.selection,
                  rect: nav.rect,
                })
              : frag;
            ctx.onOpenWikilink(nextFrag ? `${canonicalRel}#${nextFrag}` : canonicalRel, { newTab: true });
          }}
        />
      </NodeViewWrapper>
    );
  }

  const kind = media?.info.kind ?? (/\.(mp3|wav|m4a|ogg|flac)$/i.test(relPath) ? 'audio' : 'video');

  return (
    <NodeViewWrapper
      className={`nw-block-wrap nw-embed-wrap ${!ctx.readOnly && selected ? 'is-selected' : ''}`}
      contentEditable={false}
    >
      <div className={`nw-embed-card nw-media-embed kind-${kind}`}>
        <div className="nw-media-hd">
          <Icon name={kind === 'video' ? 'play' : 'file'} size={13} />
          <span className="nw-media-title truncate">{label}</span>
          {frag && <span className="nw-media-frag mono">{`#${frag}`}</span>}
          {deleteBtn}
        </div>
        {loading ? (
          <div className="nw-embed-state">{t('embedLoading')}</div>
        ) : failed || !media ? (
          <div className="nw-embed-state">{t('embedMissing', { target })}</div>
        ) : kind === 'audio' ? (
          <audio className="nw-media-audio" controls preload="metadata" src={media.url} />
        ) : kind === 'video' ? (
          <video className="nw-media-video" controls preload="metadata" src={media.url} />
        ) : (
          <img
            className="cm-lp-img nw-zoomable-img"
            src={media.url}
            alt={label}
            onClick={() => openImage(media.url)}
          />
        )}
      </div>
    </NodeViewWrapper>
  );
}
