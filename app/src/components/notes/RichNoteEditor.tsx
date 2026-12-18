// True WYSIWYG rich block editor for Notes powered by Tiptap v3 / ProseMirror.
// Users edit headings, bold/italic/code, lists, checkboxes, tables, wikilinks, Mermaid diagrams,
// KaTeX math, and Excalidraw whiteboards directly without raw Markdown syntax popping up on click,
// while keeping clean Obsidian-compatible Markdown (.md) as the underlying disk format.

import { Mark, markInputRule, textblockTypeInputRule, type Editor as TiptapEditor, type JSONContent } from '@tiptap/core';
import { isImeComposing } from '../../keyboard';
import {
  EditorContent,
  Extension,
  InputRule,
  Node,
  NodeViewContent,
  NodeViewWrapper,
  ReactNodeViewRenderer,
  useEditor,
  type NodeViewProps,
} from '@tiptap/react';
import { TaskItem, TaskList } from '@tiptap/extension-list';
import { TableKit } from '@tiptap/extension-table';
import { Placeholder } from '@tiptap/extensions';
import { Plugin, PluginKey } from '@tiptap/pm/state';
import { Decoration, DecorationSet } from '@tiptap/pm/view';
import StarterKit from '@tiptap/starter-kit';
import {
  createContext,
  forwardRef,
  useCallback,
  useContext,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from 'react';
import { allowWebImage, isWebImageAllowed } from '../../chatImages';
import { writeClipboard } from '../../clipboard';
import { getT, useLang } from '../../i18n';
import { loadKatex } from '../../math';
import { renderDiagram } from '../../mermaid';
import { loadNoteAssetUrl, notesCall, type NoteDetail, type NoteMeta } from '../../notes';
import { errorToast, toast } from '../../store';
import { useTheme } from '../../theme';
import { Icon } from '../Icon';
import { imageMenu } from '../ImageMenu';
import { openImage } from '../Lightbox';
import { openMenu, type MenuItem } from '../Overlay';
import { NoteSelectionBar, type SelectionBlockOption } from './NoteSelectionBar';
import {
  SELECTION_BAR_REVEAL_DELAY_MS,
  computeClickCount,
  getSelectionBounds,
  inferSelectionDirection,
  readDomSelectionLines,
  shouldTriggerPointerSelection,
  type LastPointerDown,
  type RectBox,
  type SelectionLines,
  type SelectionPointerHint,
} from './noteSelection';
import type { WhiteboardPreset } from './diagramTemplates';
import { highlightCodeSpans, subscribeCodeHighlight } from './noteCodeHighlight';
import { isDraftNotePath } from './noteDrafts';
import { markdownToTiptapDoc, tiptapDocToMarkdown, type MdNode } from './noteMarkdown';
import {
  EMPTY_FIND_STATE,
  computeNoteReplacement,
  findMatchesInDoc,
  pickNearestMatchIndex,
  type NoteFindMatch,
  type NoteFindQuery,
  type NoteFindState,
  type SearchableDocNode,
} from './noteSearch';

const t = getT('notes');
const BADGE_WIKI = '[[';
const CODE_LANGS = [
  'typescript',
  'javascript',
  'python',
  'rust',
  'go',
  'bash',
  'sql',
  'json',
  'yaml',
  'html',
  'css',
  'markdown',
  'cpp',
  'java',
  'kotlin',
  'swift',
  'dockerfile',
  'diff',
] as const;

export interface RichSelectionContext {
  text: string;
  fromLine: number;
  toLine: number;
  fromPos: number;
  toPos: number;
  lines: SelectionLines;
  bounds: RectBox;
  pointer?: SelectionPointerHint;
  inTable: boolean;
  linkHref: string;
}

export type CalloutKind = 'note' | 'tip' | 'important' | 'warning' | 'caution';
const CALLOUT_KINDS: readonly CalloutKind[] = ['note', 'tip', 'important', 'warning', 'caution'];

interface WikilinkPreviewState {
  target: string;
  alias: string;
  x: number;
  y: number;
  below: boolean;
  loading: boolean;
  note: NoteDetail | null;
  editMode: boolean;
  onSaveEdit: (nextTarget: string, nextAlias: string) => void;
}

const wikilinkPreviewCache = new Map<string, { detail: NoteDetail; ts: number }>();

export interface RichNoteEditorHandle {
  focusStart: () => void;
  focusEditor: () => void;
  undo: () => void;
  redo: () => void;
  insertWhiteboard: (src: string, alt: string, range?: { from: number; to: number }) => void;
  deleteWhiteboardBySrc: (src: string) => void;
  replaceNodeWithWhiteboard: (pos: number, src: string, alt: string, expectedMermaidCode?: string) => void;
  jumpToHeadingIndex: (headingIndex: number) => void;
  replaceRangeWithWikilink: (from: number, to: number, target: string) => void;
  getSelectedFindSeed: () => string;
  setFindQuery: (query: NoteFindQuery | null, opts?: { jump?: boolean }) => NoteFindState;
  findStep: (delta: 1 | -1) => NoteFindState;
  replaceCurrent: (query: NoteFindQuery) => NoteFindState;
  replaceAll: (query: NoteFindQuery) => NoteFindState;
}

interface RichEditorContextValue {
  notesSrc?: string;
  vaultId: string;
  notePath: string;
  allNotes: NoteMeta[];
  assetRev: number;
  cardFindHits: ReadonlySet<number>;
  activeCardFindPos: number | null;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
  onEditWhiteboard: (src: string) => void;
  onConvertMermaid: (code: string, nodePos: number) => void;
  onHoverWikilink: (
    req: {
      target: string;
      alias: string;
      rect: DOMRect;
      editMode?: boolean;
      onSaveEdit: (nextTarget: string, nextAlias: string) => void;
    } | null,
  ) => void;
}

const EMPTY_POS_SET: ReadonlySet<number> = new Set();

const RichEditorCtx = createContext<RichEditorContextValue>({
  vaultId: 'default',
  notePath: '',
  allNotes: [],
  assetRev: 0,
  cardFindHits: EMPTY_POS_SET,
  activeCardFindPos: null,
  onOpenWikilink: () => {},
  onEditWhiteboard: () => {},
  onConvertMermaid: () => {},
  onHoverWikilink: () => {},
});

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

function WhiteboardNodeView({ node, deleteNode, selected }: NodeViewProps) {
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
    <NodeViewWrapper className={`nw-block-wrap ${selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div
        className="nw-board-card cm-lp-board-card"
        data-whiteboard-src={src}
        title={t('whiteboardEditTitle')}
        onClick={(e) => {
          e.preventDefault();
          e.stopPropagation();
          ctx.onEditWhiteboard(src);
        }}
      >
        {url ? (
          <img
            className="cm-lp-img cm-lp-board-img"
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
      </div>
    </NodeViewWrapper>
  );
}

function ImageNodeView({ node, deleteNode, selected }: NodeViewProps) {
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
    <NodeViewWrapper className={`nw-block-wrap ${selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div className="nw-img-card">
        {url ? (
          <img
            className="cm-lp-img nw-zoomable-img"
            src={url}
            alt={alt}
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
      </div>
    </NodeViewWrapper>
  );
}

function MermaidNodeView({ node, updateAttributes, deleteNode, selected, getPos }: NodeViewProps) {
  useLang();
  const [, appDark] = useTheme();
  const ctx = useContext(RichEditorCtx);
  const code = String(node.attrs.code ?? '');
  const [editing, setEditing] = useState(!code.trim());
  const [svgUrl, setSvgUrl] = useState<string | null>(null);
  const [renderErr, setRenderErr] = useState(false);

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
    <NodeViewWrapper className={`nw-block-wrap ${selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div
        className={`nw-mermaid-card cm-lp-diagram${isFindHit ? ' is-find-hit' : ''}${isFindActive ? ' is-find-active' : ''}`}
        data-find-active={isFindActive ? '1' : undefined}
      >
        <div
          className="nw-mermaid-stage"
          onClick={() => setEditing(true)}
          title={t('editSource')}
        >
          {svgUrl ? (
            <img className="cm-lp-diagram-img" src={svgUrl} alt={t('slashMermaid')} draggable={false} />
          ) : renderErr ? (
            <pre className="nw-code-fallback">{code}</pre>
          ) : (
            <span className="cm-lp-img-loading">{t('slashMermaid')}</span>
          )}
        </div>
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
        {editing && (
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

function MathNodeView({ node, updateAttributes, deleteNode, selected, getPos }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const tex = String(node.attrs.tex ?? '');
  const [editing, setEditing] = useState(!tex.trim());
  const [html, setHtml] = useState('');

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
    <NodeViewWrapper className={`nw-block-wrap ${selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div
        className={`nw-math-card cm-lp-math${isFindHit ? ' is-find-hit' : ''}${isFindActive ? ' is-find-active' : ''}`}
        data-find-active={isFindActive ? '1' : undefined}
      >
        <div
          className="nw-math-stage"
          onClick={() => setEditing(true)}
          title={t('editSource')}
          dangerouslySetInnerHTML={{ __html: html || `<span class="muted small">${t('mathPlaceholder')}</span>` }}
        />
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
        {editing && (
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

function WikilinkNodeView({ node, updateAttributes }: NodeViewProps) {
  const ctx = useContext(RichEditorCtx);
  const target = String(node.attrs.target ?? '');
  const alias = String(node.attrs.alias ?? '');
  const label = alias || target;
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
      className="cm-lp-wikilink nw-wikilink"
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

function calloutKindIcon(kind: CalloutKind): string {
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

function CalloutNodeView({ node, updateAttributes, deleteNode }: NodeViewProps) {
  useLang();
  const rawKind = String(node.attrs.kind ?? 'note').toLowerCase();
  const kind: CalloutKind = (CALLOUT_KINDS as readonly string[]).includes(rawKind) ? (rawKind as CalloutKind) : 'note';
  const title = String(node.attrs.title ?? '');

  return (
    <NodeViewWrapper className={`nw-callout kind-${kind}`}>
      <div className="nw-callout-hd" contentEditable={false}>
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
        <input
          type="text"
          className="nw-callout-title-in"
          value={title}
          placeholder={t('calloutTitlePh')}
          onChange={(e) => updateAttributes({ title: e.target.value })}
        />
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
      </div>
      <NodeViewContent className="nw-callout-body" />
    </NodeViewWrapper>
  );
}

// ---------------------------------------------------------------------------
// Custom Tiptap Nodes & Plugins
// ---------------------------------------------------------------------------

function CodeBlockNodeView({ node, updateAttributes }: NodeViewProps) {
  useLang();
  const lang = typeof node.attrs.language === 'string' ? node.attrs.language.trim() : '';
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (timerRef.current) window.clearTimeout(timerRef.current);
    },
    [],
  );

  const hasCustomLang = Boolean(lang && !(CODE_LANGS as readonly string[]).includes(lang));

  const copyCode = async () => {
    const ok = await writeClipboard(node.textContent);
    if (ok) {
      setCopied(true);
      if (timerRef.current) window.clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => setCopied(false), 1600);
    }
  };

  return (
    <NodeViewWrapper className="nw-code-wrap">
      <div className="nw-code-bar" contentEditable={false}>
        <select
          className="nw-code-lang"
          aria-label={t('codeLanguage')}
          value={lang}
          onChange={(e) => updateAttributes({ language: e.target.value || null })}
        >
          <option value="">{t('codePlainText')}</option>
          {hasCustomLang && <option value={lang}>{lang}</option>}
          {CODE_LANGS.map((l) => (
            <option key={l} value={l}>
              {l}
            </option>
          ))}
        </select>
        <button
          type="button"
          className={`nw-code-copy${copied ? ' copied' : ''}`}
          title={t('copyCode')}
          aria-label={t('copyCode')}
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => void copyCode()}
        >
          <Icon name={copied ? 'check' : 'copy'} size={12} />
          <span>{copied ? t('codeCopied') : t('copyCode')}</span>
        </button>
      </div>
      <pre className="nw-code-pre">
        <NodeViewContent className="nw-code-content" style={{ whiteSpace: 'pre' }} />
      </pre>
    </NodeViewWrapper>
  );
}

const NoteCodeBlock = Node.create({
  name: 'codeBlock',
  content: 'text*',
  marks: '',
  group: 'block',
  code: true,
  defining: true,
  addAttributes() {
    return {
      language: {
        default: null,
        parseHTML: (el) => {
          const explicit = el.getAttribute('data-language');
          if (explicit) return explicit;
          const codeEl = el.querySelector('code');
          const cls = codeEl?.getAttribute('class') ?? el.getAttribute('class') ?? '';
          const m = /language-([a-zA-Z0-9_+#.-]+)/.exec(cls);
          return m ? m[1] : null;
        },
        renderHTML: (attrs) => (attrs.language ? { 'data-language': attrs.language } : {}),
      },
    };
  },
  parseHTML() {
    return [{ tag: 'pre', preserveWhitespace: 'full' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['pre', HTMLAttributes, ['code', 0]];
  },
  addNodeView() {
    return ReactNodeViewRenderer(CodeBlockNodeView);
  },
  addCommands() {
    return {
      setCodeBlock:
        (attributes) =>
        ({ commands }) =>
          commands.setNode(this.name, attributes),
      toggleCodeBlock:
        (attributes) =>
        ({ commands }) =>
          commands.toggleNode(this.name, 'paragraph', attributes),
    };
  },
  addKeyboardShortcuts() {
    return {
      'Mod-Alt-c': () => this.editor.commands.toggleCodeBlock(),
      'Mod-Enter': ({ editor }) => {
        if (!editor.isActive(this.name)) return false;
        return editor.commands.exitCode();
      },
      Enter: ({ editor }) => {
        const { state } = editor;
        const { $from, empty } = state.selection;
        if (!empty || $from.parent.type.name !== this.name) return false;
        const isAtEnd = $from.parentOffset === $from.parent.nodeSize - 2;
        const endsWithDoubleNewline = $from.parent.textContent.endsWith('\n\n');
        if (!isAtEnd || !endsWithDoubleNewline) return false;
        return editor
          .chain()
          .command(({ tr }) => {
            tr.delete($from.pos - 2, $from.pos);
            return true;
          })
          .exitCode()
          .run();
      },
      ArrowDown: ({ editor }) => {
        const { state } = editor;
        const { selection, doc } = state;
        const { $from, empty } = selection;
        if (!empty || $from.parent.type.name !== this.name) return false;
        const isAtEnd = $from.parentOffset === $from.parent.nodeSize - 2;
        if (!isAtEnd) return false;
        const after = $from.after();
        if (after === undefined || doc.nodeAt(after)) return false;
        return editor.commands.exitCode();
      },
      Tab: () => {
        if (!this.editor.isActive(this.name)) return false;
        return this.editor.commands.insertContent('  ');
      },
      Backspace: () => {
        const { empty, $anchor } = this.editor.state.selection;
        if (!empty || $anchor.parent.type.name !== this.name) return false;
        if ($anchor.parentOffset === 0 && $anchor.parent.textContent.length === 0) {
          return this.editor.commands.clearNodes();
        }
        return false;
      },
    };
  },
  addInputRules() {
    return [
      textblockTypeInputRule({
        find: /^```([a-zA-Z0-9_+#.-]*)\s$/,
        type: this.type,
        getAttributes: (m) => ({ language: m[1] || null }),
      }),
    ];
  },
});

const NoteWhiteboardNode = Node.create({
  name: 'noteWhiteboard',
  group: 'block',
  atom: true,
  draggable: true,
  selectable: true,
  addAttributes() {
    return {
      src: { default: '' },
      alt: { default: '' },
      wiki: { default: false },
    };
  },
  parseHTML() {
    return [{ tag: 'div[data-note-whiteboard]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['div', { 'data-note-whiteboard': '', ...HTMLAttributes }];
  },
  addNodeView() {
    return ReactNodeViewRenderer(WhiteboardNodeView);
  },
});

const NoteImageNode = Node.create({
  name: 'noteImage',
  group: 'block',
  atom: true,
  draggable: true,
  selectable: true,
  addAttributes() {
    return {
      src: { default: '' },
      alt: { default: '' },
      wiki: { default: false },
    };
  },
  parseHTML() {
    return [{ tag: 'div[data-note-image]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['div', { 'data-note-image': '', ...HTMLAttributes }];
  },
  addNodeView() {
    return ReactNodeViewRenderer(ImageNodeView);
  },
});

const NoteMermaidNode = Node.create({
  name: 'noteMermaid',
  group: 'block',
  atom: true,
  selectable: true,
  addAttributes() {
    return {
      code: { default: '' },
    };
  },
  parseHTML() {
    return [{ tag: 'div[data-note-mermaid]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['div', { 'data-note-mermaid': '', ...HTMLAttributes }];
  },
  addNodeView() {
    return ReactNodeViewRenderer(MermaidNodeView);
  },
});

const NoteMathNode = Node.create({
  name: 'noteMath',
  group: 'block',
  atom: true,
  selectable: true,
  addAttributes() {
    return {
      tex: { default: '' },
    };
  },
  parseHTML() {
    return [{ tag: 'div[data-note-math]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['div', { 'data-note-math': '', ...HTMLAttributes }];
  },
  addNodeView() {
    return ReactNodeViewRenderer(MathNodeView);
  },
});

const NoteWikilinkNode = Node.create({
  name: 'noteWikilink',
  group: 'inline',
  inline: true,
  atom: true,
  selectable: true,
  addAttributes() {
    return {
      target: { default: '' },
      alias: { default: null },
    };
  },
  parseHTML() {
    return [{ tag: 'span[data-note-wikilink]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['span', { 'data-note-wikilink': '', ...HTMLAttributes }];
  },
  addNodeView() {
    return ReactNodeViewRenderer(WikilinkNodeView);
  },
  addInputRules() {
    return [
      new InputRule({
        find: /\[\[([^\]|]+?)(?:\|([^\]]*))?\]\]$/,
        handler: ({ state, range, match }) => {
          const target = (match[1] ?? '').trim();
          const alias = (match[2] ?? '').trim() || null;
          if (!target) return null;
          state.tr.replaceWith(range.from, range.to, this.type.create({ target, alias }));
        },
      }),
    ];
  },
});

const NoteHighlight = Mark.create({
  name: 'highlight',
  parseHTML() {
    return [{ tag: 'mark' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['mark', { ...HTMLAttributes, class: 'nw-hl' }, 0];
  },
  addInputRules() {
    return [
      markInputRule({
        find: /(?:^|\s)(==([^=\n]+?)==)$/,
        type: this.type,
      }),
    ];
  },
  addKeyboardShortcuts() {
    return {
      'Mod-Shift-h': () => this.editor.commands.toggleMark(this.name),
    };
  },
});

const NoteCalloutNode = Node.create({
  name: 'noteCallout',
  group: 'block',
  content: 'block+',
  defining: true,
  addAttributes() {
    return {
      kind: { default: 'note' },
      title: { default: '' },
    };
  },
  parseHTML() {
    return [{ tag: 'div[data-note-callout]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['div', { 'data-note-callout': '', ...HTMLAttributes }, 0];
  },
  addNodeView() {
    return ReactNodeViewRenderer(CalloutNodeView);
  },
});

const codeHighlightPluginKey = new PluginKey<DecorationSet>('noteCodeHighlight');

function buildCodeHighlightDecos(doc: Parameters<typeof DecorationSet.create>[0]): DecorationSet {
  const decos: Decoration[] = [];
  doc.descendants((node, pos) => {
    if (node.type.name !== 'codeBlock') return;
    const lang = typeof node.attrs.language === 'string' ? node.attrs.language.trim() : '';
    if (!lang || !node.textContent) return false;
    const spans = highlightCodeSpans(node.textContent, lang);
    const base = pos + 1;
    for (const s of spans) {
      decos.push(Decoration.inline(base + s.from, base + s.to, { class: s.className }));
    }
    return false;
  });
  return decos.length ? DecorationSet.create(doc, decos) : DecorationSet.empty;
}

const NoteCodeHighlight = Extension.create({
  name: 'noteCodeHighlight',
  addProseMirrorPlugins() {
    return [
      new Plugin<DecorationSet>({
        key: codeHighlightPluginKey,
        state: {
          init: (_config, state) => buildCodeHighlightDecos(state.doc),
          apply: (tr, old, _oldState, newState) => {
            if (tr.docChanged || tr.getMeta(codeHighlightPluginKey)) {
              return buildCodeHighlightDecos(newState.doc);
            }
            return old;
          },
        },
        props: {
          decorations(state) {
            return codeHighlightPluginKey.getState(state) ?? DecorationSet.empty;
          },
        },
      }),
    ];
  },
});

const tagPluginKey = new PluginKey('noteTagHighlight');

interface FindPluginState {
  query: NoteFindQuery | null;
  matches: NoteFindMatch[];
  current: number;
  capped: boolean;
  invalidRegex: boolean;
  decorations: DecorationSet;
}

type FindPluginAction =
  | { type: 'setQuery'; query: NoteFindQuery | null; anchor?: number }
  | { type: 'setIndex'; index: number };

const findPluginKey = new PluginKey<FindPluginState>('noteFindHighlight');

const EMPTY_FIND_PLUGIN: FindPluginState = {
  query: null,
  matches: [],
  current: -1,
  capped: false,
  invalidRegex: false,
  decorations: DecorationSet.empty,
};

function buildFindDecorations(doc: Parameters<typeof DecorationSet.create>[0], matches: readonly NoteFindMatch[], current: number): DecorationSet {
  if (!matches.length) return DecorationSet.empty;
  const decos: Decoration[] = [];
  for (let i = 0; i < matches.length; i++) {
    const m = matches[i];
    if (m.kind !== 'text') continue;
    const active = i === current;
    decos.push(
      Decoration.inline(m.from, m.to, {
        class: active ? 'nw-find-hit active' : 'nw-find-hit',
        ...(active ? { 'data-find-active': '1' } : {}),
      }),
    );
  }
  return decos.length ? DecorationSet.create(doc, decos) : DecorationSet.empty;
}

function summarizeFindPlugin(st: FindPluginState | undefined): NoteFindState {
  if (!st || !st.query?.search) return EMPTY_FIND_STATE;
  let replaceable = 0;
  for (const m of st.matches) {
    if (m.kind === 'text') replaceable += 1;
  }
  return {
    total: st.matches.length,
    current: st.current,
    replaceable,
    capped: st.capped,
    invalidRegex: st.invalidRegex,
  };
}

const NoteFindHighlight = Extension.create({
  name: 'noteFindHighlight',
  addProseMirrorPlugins() {
    return [
      new Plugin<FindPluginState>({
        key: findPluginKey,
        state: {
          init: () => EMPTY_FIND_PLUGIN,
          apply(tr, prev, _oldState, newState) {
            const meta = tr.getMeta(findPluginKey) as FindPluginAction | undefined;
            if (meta?.type === 'setQuery') {
              const q = meta.query;
              if (!q || !q.search) return EMPTY_FIND_PLUGIN;
              const res = findMatchesInDoc(newState.doc as unknown as SearchableDocNode, q);
              const anchor = meta.anchor ?? newState.selection.from;
              const current = res.matches.length > 0 ? pickNearestMatchIndex(res.matches, anchor) : -1;
              return {
                query: q,
                matches: res.matches,
                current,
                capped: res.capped,
                invalidRegex: res.invalid,
                decorations: buildFindDecorations(newState.doc, res.matches, current),
              };
            }
            if (meta?.type === 'setIndex') {
              if (!prev.matches.length) return prev;
              const len = prev.matches.length;
              const current = ((meta.index % len) + len) % len;
              return {
                ...prev,
                current,
                decorations: buildFindDecorations(newState.doc, prev.matches, current),
              };
            }
            if (tr.docChanged && prev.query?.search) {
              const res = findMatchesInDoc(newState.doc as unknown as SearchableDocNode, prev.query);
              const prevMatch = prev.current >= 0 ? prev.matches[prev.current] : null;
              const anchor = prevMatch ? tr.mapping.map(prevMatch.from) : newState.selection.from;
              const current = res.matches.length > 0 ? pickNearestMatchIndex(res.matches, anchor) : -1;
              return {
                query: prev.query,
                matches: res.matches,
                current,
                capped: res.capped,
                invalidRegex: res.invalid,
                decorations: buildFindDecorations(newState.doc, res.matches, current),
              };
            }
            return prev;
          },
        },
        props: {
          decorations(state) {
            return findPluginKey.getState(state)?.decorations ?? DecorationSet.empty;
          },
        },
      }),
    ];
  },
});

function scrollActiveFindIntoView(root: HTMLElement | null) {
  if (!root) return;
  window.requestAnimationFrame(() => {
    const el = root.querySelector<HTMLElement>('[data-find-active="1"]');
    if (!el) return;
    const scroller = root.closest<HTMLElement>('.ne-doc-scroll');
    if (scroller) {
      const sr = scroller.getBoundingClientRect();
      const er = el.getBoundingClientRect();
      // Keep active match clear of the floating Find bar at top-right (top margin >= 96px)
      const topClear = 104;
      const botClear = 48;
      if (er.top < sr.top + topClear || er.bottom > sr.bottom - botClear) {
        const targetTop = scroller.scrollTop + (er.top - sr.top) - Math.max(topClear, (sr.height - er.height) * 0.35);
        scroller.scrollTo({ top: Math.max(0, targetTop), behavior: 'smooth' });
      }
    } else {
      el.scrollIntoView({ block: 'center', behavior: 'smooth' });
    }
    const codePre = el.closest<HTMLElement>('pre');
    if (codePre && codePre.scrollWidth > codePre.clientWidth) {
      const pr = codePre.getBoundingClientRect();
      const er = el.getBoundingClientRect();
      const pad = 28;
      if (er.left < pr.left + pad || er.right > pr.right - pad) {
        const targetLeft = codePre.scrollLeft + (er.left - pr.left) - Math.max(pad, (pr.width - er.width) * 0.35);
        codePre.scrollTo({ left: Math.max(0, targetLeft), behavior: 'smooth' });
      }
    }
  });
}

const NoteTagHighlight = Extension.create({
  name: 'noteTagHighlight',
  addProseMirrorPlugins() {
    return [
      new Plugin({
        key: tagPluginKey,
        props: {
          decorations(state) {
            const decos: Decoration[] = [];
            const tagRe = /(^|[\s(\uff08])(#[A-Za-z0-9_\-/\u4e00-\u9fff]+)/g;
            state.doc.descendants((node, pos) => {
              if (node.type.name === 'codeBlock') return false;
              if (!node.isText || !node.text) return;
              if (node.marks.some((m) => m.type.name === 'code')) return;
              let m: RegExpExecArray | null;
              tagRe.lastIndex = 0;
              while ((m = tagRe.exec(node.text)) !== null) {
                const start = pos + m.index + m[1].length;
                const end = start + m[2].length;
                decos.push(Decoration.inline(start, end, { class: 'cm-lp-tag' }));
              }
            });
            return DecorationSet.create(state.doc, decos);
          },
        },
      }),
    ];
  },
});

// ---------------------------------------------------------------------------
// Slash Command & Wikilink Menu Definitions
// ---------------------------------------------------------------------------

interface SlashCmdItem {
  id: string;
  section: 'ai' | 'basic' | 'media';
  badge: string;
  badgeTone?: 'ai' | 'diag';
  label: string;
  cmd: string;
  kw: string;
}

interface FloatingMenuState {
  kind: 'slash' | 'wikilink';
  from: number;
  to: number;
  query: string;
  x: number;
  y: number;
  above: boolean;
}

export interface RichNoteEditorProps {
  src?: string;
  vaultId: string;
  notePath: string;
  /** Markdown body text (without YAML frontmatter). */
  body: string;
  /** Line offset of the hidden YAML frontmatter prefix (for AI selection line references). */
  prefixLines: number;
  allNotes: NoteMeta[];
  assetRev: number;
  onChangeBody: (nextBody: string) => void;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
  onOpenWhiteboard: (req: {
    editSrc?: string;
    preset?: WhiteboardPreset;
    initialMermaidCode?: string;
    replaceMermaidPos?: number;
    insertRange?: { from: number; to: number };
  }) => void;
  onAskAi?: () => void;
  onAskAiSelection?: (sel: { text: string; fromLine: number; toLine: number }) => void;
  onExtractSelection?: (selectedText: string, replaceWith: (replacement: string) => void) => void;
  onHistoryChange?: (state: { canUndo: boolean; canRedo: boolean }) => void;
  onFindStateChange?: (state: NoteFindState) => void;
}

interface TableHoverState {
  tableEl: HTMLTableElement;
  tableTop: number;
  tableLeft: number;
  tableWidth: number;
  tableHeight: number;
  rowEl: HTMLTableRowElement | null;
  rowIndex: number;
  rowCount: number;
  rowTop: number;
  rowHeight: number;
  cellEl: HTMLTableCellElement | null;
  colIndex: number;
  colCount: number;
  colLeft: number;
  colWidth: number;
}

export const RichNoteEditor = forwardRef<RichNoteEditorHandle, RichNoteEditorProps>(function RichNoteEditor(
  {
    src,
    vaultId,
    notePath,
    body,
    prefixLines,
    allNotes,
    assetRev,
    onChangeBody,
    onOpenWikilink,
    onOpenWhiteboard,
    onAskAi,
    onAskAiSelection,
    onExtractSelection,
    onHistoryChange,
    onFindStateChange,
  },
  ref,
) {
  const lang = useLang();
  const rootRef = useRef<HTMLDivElement | null>(null);
  const externalSyncRef = useRef(false);
  const lastEmittedBodyRef = useRef<string | null>(null);

  const [menu, setMenu] = useState<FloatingMenuState | null>(null);
  const [menuIdx, setMenuIdx] = useState(0);
  const [selectionCtx, setSelectionCtx] = useState<RichSelectionContext | null>(null);
  const selectionCtxRef = useRef<RichSelectionContext | null>(null);
  selectionCtxRef.current = selectionCtx;
  const pointerSelectingRef = useRef<{
    active: boolean;
    pointerType: string;
    startX: number;
    startY: number;
    clickCount: number;
  }>({
    active: false,
    pointerType: 'mouse',
    startX: 0,
    startY: 0,
    clickCount: 1,
  });
  const lastPointerDownRef = useRef<LastPointerDown | null>(null);
  const lastInputModeRef = useRef<'mouse' | 'touch' | 'keyboard'>('mouse');
  const selectionRevealTimerRef = useRef<number | null>(null);
  const cancelSelectionReveal = useCallback(() => {
    if (selectionRevealTimerRef.current !== null) {
      window.clearTimeout(selectionRevealTimerRef.current);
      selectionRevealTimerRef.current = null;
    }
  }, []);
  const dismissSelectionBar = useCallback(() => {
    cancelSelectionReveal();
    selectionCtxRef.current = null;
    setSelectionCtx(null);
  }, [cancelSelectionReveal]);
  useEffect(() => () => cancelSelectionReveal(), [cancelSelectionReveal]);
  const [tableHover, setTableHover] = useState<TableHoverState | null>(null);
  const [tableHighlight, setTableHighlight] = useState<'row' | 'col' | null>(null);
  const tableHoverRef = useRef<TableHoverState | null>(null);
  tableHoverRef.current = tableHover;
  const tableLeaveTimerRef = useRef<number | null>(null);
  const cancelTableLeave = useCallback(() => {
    if (tableLeaveTimerRef.current) {
      window.clearTimeout(tableLeaveTimerRef.current);
      tableLeaveTimerRef.current = null;
    }
  }, []);
  useEffect(() => () => cancelTableLeave(), [cancelTableLeave]);
  const measureTableHoverRef = useRef<
    ((tableEl: HTMLTableElement, cellEl: HTMLTableCellElement | null) => TableHoverState | null) | null
  >(null);
  const [hoveredBlock, setHoveredBlock] = useState<{ index: number; pos: number; size: number; top: number; type: string } | null>(
    null,
  );
  const [dragBlockIdx, setDragBlockIdx] = useState<number | null>(null);
  const [dropBlockLine, setDropBlockLine] = useState<{ top: number; insertIndex: number } | null>(null);
  const [wikiPreview, setWikiPreview] = useState<WikilinkPreviewState | null>(null);
  const [wikiEditTarget, setWikiEditTarget] = useState('');
  const [wikiEditAlias, setWikiEditAlias] = useState('');
  const wikiCloseTimerRef = useRef<number | null>(null);
  const [cardFind, setCardFind] = useState<{ hits: ReadonlySet<number>; active: number | null }>({
    hits: EMPTY_POS_SET,
    active: null,
  });

  const callbacksRef = useRef({
    src,
    vaultId,
    notePath,
    prefixLines,
    onChangeBody,
    onOpenWikilink,
    onOpenWhiteboard,
    onAskAi,
    onHistoryChange,
    onFindStateChange,
  });
  callbacksRef.current = {
    src,
    vaultId,
    notePath,
    prefixLines,
    onChangeBody,
    onOpenWikilink,
    onOpenWhiteboard,
    onAskAi,
    onHistoryChange,
    onFindStateChange,
  };

  const slashItems = useMemo<SlashCmdItem[]>(() => {
    void lang;
    return [
      ...(onAskAi
        ? [
            {
              id: 'ai',
              section: 'ai' as const,
              badge: 'AI',
              badgeTone: 'ai' as const,
              label: t('slashAi'),
              cmd: '/ai',
              kw: 'ai assistant copilot write generate diagram',
            },
          ]
        : []),
      { id: 'h1', section: 'basic', badge: 'H1', label: t('slashH1'), cmd: '/h1', kw: 'h1 heading title 1' },
      { id: 'h2', section: 'basic', badge: 'H2', label: t('slashH2'), cmd: '/h2', kw: 'h2 heading section 2' },
      { id: 'h3', section: 'basic', badge: 'H3', label: t('slashH3'), cmd: '/h3', kw: 'h3 heading sub 3' },
      { id: 'todo', section: 'basic', badge: '[ ]', label: t('slashTodo'), cmd: '/todo', kw: 'todo task check checkbox' },
      { id: 'list', section: 'basic', badge: '•', label: t('slashList'), cmd: '/list', kw: 'list bullet ul' },
      { id: 'ol', section: 'basic', badge: '1.', label: t('slashOl'), cmd: '/ol', kw: 'ol ordered numbered list 1.' },
      { id: 'callout', section: 'basic', badge: '!', badgeTone: 'diag', label: t('slashCallout'), cmd: '/callout', kw: 'callout note tip warning admonition alert box' },
      { id: 'quote', section: 'basic', badge: '❝', label: t('slashQuote'), cmd: '/quote', kw: 'quote blockquote' },
      {
        id: 'draw',
        section: 'media',
        badge: '✎',
        badgeTone: 'diag',
        label: t('slashDraw'),
        cmd: '/draw',
        kw: 'draw whiteboard excalidraw sketch canvas board paint diagram',
      },
      {
        id: 'flow',
        section: 'media',
        badge: '◇',
        badgeTone: 'diag',
        label: t('slashFlow'),
        cmd: '/flow',
        kw: 'flow flowchart diagram graph draw drag visual chart',
      },
      {
        id: 'sequence',
        section: 'media',
        badge: '⇄',
        badgeTone: 'diag',
        label: t('slashSequence'),
        cmd: '/sequence',
        kw: 'sequence diagram interaction api drag visual',
      },
      {
        id: 'mermaid',
        section: 'media',
        badge: 'M',
        badgeTone: 'diag',
        label: t('slashMermaid'),
        cmd: '/mermaid',
        kw: 'mermaid code flowchart sequence diagram graph chart',
      },
      { id: 'code', section: 'media', badge: '</>', label: t('slashCode'), cmd: '/code', kw: 'code fence snippet' },
      { id: 'table', section: 'media', badge: '⊞', label: t('slashTable'), cmd: '/table', kw: 'table grid markdown' },
      {
        id: 'math',
        section: 'media',
        badge: '∑',
        badgeTone: 'diag',
        label: t('slashMath'),
        cmd: '/math',
        kw: 'math latex katex formula equation',
      },
      { id: 'hr', section: 'media', badge: '―', label: t('slashHr'), cmd: '/hr', kw: 'hr divider line' },
    ];
  }, [lang, onAskAi]);

  const filteredSlash = useMemo(() => {
    if (!menu || menu.kind !== 'slash') return [];
    const q = menu.query.trim().toLowerCase();
    if (!q) return slashItems;
    return slashItems.filter(
      (it) => it.cmd.includes(q) || it.kw.includes(q) || it.label.toLowerCase().includes(q),
    );
  }, [menu, slashItems]);

  const filteredWiki = useMemo(() => {
    if (!menu || menu.kind !== 'wikilink') return [];
    const q = menu.query.trim().toLowerCase();
    return allNotes
      .filter((n) => !n.inTrash && (!q || n.title.toLowerCase().includes(q) || n.path.toLowerCase().includes(q)))
      .slice(0, 8);
  }, [menu, allNotes]);

  const lastFindPluginRef = useRef<FindPluginState | undefined>(undefined);
  const syncFindStateFromEditor = useCallback((ed: { state: Parameters<typeof findPluginKey.getState>[0] }) => {
    const st = findPluginKey.getState(ed.state);
    if (st === lastFindPluginRef.current) return summarizeFindPlugin(st);
    lastFindPluginRef.current = st;
    if (!st || !st.matches.length) {
      setCardFind((prev) => (prev.hits.size === 0 && prev.active === null ? prev : { hits: EMPTY_POS_SET, active: null }));
    } else {
      const hits = new Set<number>();
      let active: number | null = null;
      for (let i = 0; i < st.matches.length; i++) {
        const m = st.matches[i];
        if (m.kind === 'card') {
          hits.add(m.from);
          if (i === st.current) active = m.from;
        }
      }
      setCardFind({ hits, active });
    }
    const summary = summarizeFindPlugin(st);
    callbacksRef.current.onFindStateChange?.(summary);
    return summary;
  }, []);

  const menuStateRef = useRef({ menu, menuIdx, filteredSlash, filteredWiki });
  menuStateRef.current = { menu, menuIdx, filteredSlash, filteredWiki };

  const initialContent = useMemo(() => markdownToTiptapDoc(body), []); // eslint-disable-line react-hooks/exhaustive-deps
  const lastSyncedMdRef = useRef<string>(tiptapDocToMarkdown(initialContent));

  const runSlashItemRef = useRef<(item: SlashCmdItem) => void>(() => {});
  const runWikiItemRef = useRef<(note: NoteMeta) => void>(() => {});
  const gutterLeaveTimerRef = useRef<number | null>(null);

  const cancelGutterLeave = useCallback(() => {
    if (gutterLeaveTimerRef.current !== null) {
      window.clearTimeout(gutterLeaveTimerRef.current);
      gutterLeaveTimerRef.current = null;
    }
  }, []);

  useEffect(() => () => cancelGutterLeave(), [cancelGutterLeave]);

  const buildRichSelection = useCallback(
    (
      ed: TiptapEditor,
      opts?: {
        dragDistance?: number;
        clickCount?: number;
        requireTriggerCheck?: boolean;
        startY?: number;
        endX?: number;
        endY?: number;
      },
    ): RichSelectionContext | null => {
      const sel = ed.state.selection;
      const { from, to, empty } = sel;
      if (empty || ed.isActive('codeBlock')) return null;
      // Ignore multi-cell ProseMirror CellSelection (dragging across table cells)
      if ('$anchorCell' in sel) return null;
      // Ignore full multi-block document selection (e.g. Ctrl+A)
      if (ed.state.doc.childCount > 1 && from <= 1 && to >= ed.state.doc.content.size - 1) return null;

      const text = ed.state.doc.textBetween(from, to, '\n').trim();
      if (opts?.requireTriggerCheck) {
        if (!shouldTriggerPointerSelection(text, { dragDistance: opts.dragDistance ?? 0, clickCount: opts.clickCount ?? 1 })) {
          return null;
        }
      } else if (!text) {
        return null;
      }

      try {
        const bounds = getSelectionBounds(rootRef.current);
        const startCoords = ed.view.coordsAtPos(from);
        const endCoords = ed.view.coordsAtPos(to);
        const fallbackRects: RectBox[] = [
          { left: startCoords.left, right: Math.max(startCoords.right, startCoords.left + 2), top: startCoords.top, bottom: startCoords.bottom },
          { left: endCoords.left, right: Math.max(endCoords.right, endCoords.left + 2), top: endCoords.top, bottom: endCoords.bottom },
        ];
        const pmEl = rootRef.current?.querySelector<HTMLElement>('.nw-prosemirror') ?? null;
        const lines = readDomSelectionLines(pmEl, bounds, fallbackRects);
        if (!lines) return null;

        const beforeText = ed.state.doc.textBetween(0, from, '\n');
        const fromLine = beforeText.split('\n').length + callbacksRef.current.prefixLines;
        const toLine = fromLine + text.split('\n').length - 1;
        const linkHref = String(ed.getAttributes('link')?.href ?? '');
        const pointer: SelectionPointerHint | undefined =
          typeof opts?.endX === 'number' && typeof opts?.endY === 'number'
            ? {
                endX: opts.endX,
                endY: opts.endY,
                direction: inferSelectionDirection(opts.startY ?? opts.endY, opts.endY, lines),
              }
            : selectionCtxRef.current?.pointer;
        return {
          text,
          fromLine,
          toLine,
          fromPos: from,
          toPos: to,
          lines,
          bounds,
          pointer,
          inTable: ed.isActive('table'),
          linkHref,
        };
      } catch {
        return null;
      }
    },
    [],
  );

  const editor = useEditor({
    extensions: [
      StarterKit.configure({
        codeBlock: false,
        heading: { levels: [1, 2, 3, 4, 5, 6] },
        link: {
          openOnClick: false,
          HTMLAttributes: { rel: 'noopener noreferrer', target: '_blank' },
        },
      }),
      NoteCodeBlock,
      NoteCodeHighlight,
      NoteHighlight,
      NoteCalloutNode,
      TaskList,
      TaskItem.configure({ nested: true }),
      TableKit.configure({
        table: { resizable: false },
      }),
      Placeholder.configure({
        placeholder: () => t('editorPlaceholder'),
      }),
      NoteWhiteboardNode,
      NoteImageNode,
      NoteMermaidNode,
      NoteMathNode,
      NoteWikilinkNode,
      NoteTagHighlight,
      NoteFindHighlight,
    ],
    content: initialContent,
    editorProps: {
      attributes: {
        class: 'nw-prosemirror',
      },
      handlePaste(view, event) {
        const items = event.clipboardData?.items;
        if (!items) return false;
        for (const it of items) {
          if (it.kind === 'file' && it.type.startsWith('image/')) {
            const file = it.getAsFile();
            if (file) {
              event.preventDefault();
              const originSrc = callbacksRef.current.src;
              const originVault = callbacksRef.current.vaultId;
              const originPath = callbacksRef.current.notePath;
              const reader = new FileReader();
              reader.onload = async () => {
                const res = typeof reader.result === 'string' ? reader.result : '';
                const comma = res.indexOf(',');
                if (comma < 0) return;
                const b64 = res.slice(comma + 1);
                try {
                  const up = await notesCall<{ relPath: string; markdown: string }>(
                    'notes.uploadAsset',
                    {
                      vaultId: originVault,
                      notePath: isDraftNotePath(originPath) ? undefined : originPath,
                      filename: file.name || 'pasted.png',
                      dataBase64: b64,
                      mimeType: file.type || 'image/png',
                    },
                    originSrc,
                  );
                  if (
                    callbacksRef.current.src !== originSrc ||
                    callbacksRef.current.vaultId !== originVault ||
                    callbacksRef.current.notePath !== originPath
                  ) {
                    return;
                  }
                  const imgNode = view.state.schema.nodes.noteImage?.create({
                    src: up.relPath,
                    alt: file.name || 'image',
                    wiki: false,
                  });
                  if (imgNode) {
                    const tr = view.state.tr.replaceSelectionWith(imgNode);
                    view.dispatch(tr);
                    toast(t('imageUploaded'));
                  }
                } catch (e) {
                  errorToast(e);
                }
              };
              reader.readAsDataURL(file);
              return true;
            }
          }
        }
        return false;
      },
      handleKeyDown(_view, event) {
        if (isImeComposing(event)) return false;
        const st = menuStateRef.current;
        if (st.menu) {
          const count = st.menu.kind === 'slash' ? st.filteredSlash.length : st.filteredWiki.length;
          if (event.key === 'Escape') {
            event.preventDefault();
            setMenu(null);
            return true;
          }
          if (count === 0) return false;
          if (event.key === 'ArrowDown') {
            event.preventDefault();
            setMenuIdx((i) => (i + 1) % count);
            return true;
          }
          if (event.key === 'ArrowUp') {
            event.preventDefault();
            setMenuIdx((i) => (i - 1 + count) % count);
            return true;
          }
          if (event.key === 'Enter' || event.key === 'Tab') {
            event.preventDefault();
            if (st.menu.kind === 'slash') {
              const pick = st.filteredSlash[st.menuIdx] ?? st.filteredSlash[0];
              if (pick) runSlashItemRef.current(pick);
            } else {
              const pick = st.filteredWiki[st.menuIdx] ?? st.filteredWiki[0];
              if (pick) runWikiItemRef.current(pick);
            }
            return true;
          }
          return false;
        }

        // Feishu-style unobtrusive keyboard dismissal (synchronously clears ref so same-tick transactions cannot resurrect)
        if (event.key === 'Escape') {
          const hadBar = Boolean(selectionCtxRef.current);
          dismissSelectionBar();
          if (hadBar) {
            event.preventDefault();
            return true;
          }
          return false;
        }
        if (event.key === 'Shift' || event.key === 'Control' || event.key === 'Meta' || event.key === 'Alt') {
          return false;
        }
        lastInputModeRef.current = 'keyboard';
        const keyLower = event.key.toLowerCase();
        const mod = event.metaKey || event.ctrlKey;
        if (mod && (keyLower === 'c' || keyLower === 'x' || keyLower === 'a')) {
          dismissSelectionBar();
          return false;
        }
        if (!mod) {
          // Typing or arrow/Shift+arrow/Tab navigation cancels pending reveal and dismisses the floating bar
          dismissSelectionBar();
        }
        return false;
      },
    },
    onUpdate({ editor: ed }) {
      callbacksRef.current.onHistoryChange?.({
        canUndo: ed.can().undo(),
        canRedo: ed.can().redo(),
      });
      if (externalSyncRef.current) {
        dismissSelectionBar();
      } else if (selectionCtxRef.current && !pointerSelectingRef.current.active) {
        window.requestAnimationFrame(() => {
          if (ed.isDestroyed || pointerSelectingRef.current.active || !selectionCtxRef.current) return;
          const next = buildRichSelection(ed);
          selectionCtxRef.current = next;
          setSelectionCtx(next);
        });
      } else {
        // Any edit (typing, IME, paste, delete) during the post-mouseup delay cancels pending reveal
        cancelSelectionReveal();
      }
      if (tableHoverRef.current) {
        window.requestAnimationFrame(() => {
          const cur = tableHoverRef.current;
          if (!cur || !cur.tableEl.isConnected) {
            setTableHover(null);
            setTableHighlight(null);
          } else {
            const next = measureTableHoverRef.current?.(cur.tableEl, cur.cellEl) ?? null;
            setTableHover(next);
          }
        });
      }
      if (externalSyncRef.current) return;
      const md = tiptapDocToMarkdown(ed.getJSON() as MdNode);
      if (md === lastSyncedMdRef.current) return;
      lastSyncedMdRef.current = md;
      lastEmittedBodyRef.current = md;
      callbacksRef.current.onChangeBody(md);
    },
    onSelectionUpdate({ editor: ed }) {
      callbacksRef.current.onHistoryChange?.({
        canUndo: ed.can().undo(),
        canRedo: ed.can().redo(),
      });

      const { from, empty } = ed.state.selection;
      if (pointerSelectingRef.current.active) {
        // Never pop up or chase the cursor while dragging a selection
        if (selectionCtxRef.current) dismissSelectionBar();
      } else if (empty) {
        if (selectionCtxRef.current || selectionRevealTimerRef.current !== null) {
          dismissSelectionBar();
        }
      } else if (selectionCtxRef.current) {
        // Keep bar alive & updated while applying formatting on an active pointer/touch selection
        const next = buildRichSelection(ed);
        selectionCtxRef.current = next;
        setSelectionCtx(next);
      } else if (lastInputModeRef.current === 'touch') {
        // Mobile touch long-press / native selection handle adjustments arrive via selectionchange without pointerup
        cancelSelectionReveal();
        selectionRevealTimerRef.current = window.setTimeout(() => {
          selectionRevealTimerRef.current = null;
          if (ed.isDestroyed || pointerSelectingRef.current.active || lastInputModeRef.current !== 'touch') return;
          const next = buildRichSelection(ed);
          if (next) {
            selectionCtxRef.current = next;
            setSelectionCtx(next);
            setMenu(null);
            cancelTableLeave();
            setTableHover(null);
            setTableHighlight(null);
            setHoveredBlock(null);
          } else {
            dismissSelectionBar();
          }
        }, SELECTION_BAR_REVEAL_DELAY_MS);
      }

      if (!empty) {
        setMenu(null);
        return;
      }

      // Detect `/` slash menu or `[[` wikilink menu at collapsed caret inside non-code textblock
      if (empty && !ed.isActive('codeBlock')) {
        const $pos = ed.state.selection.$from;
        const parentText = $pos.parent.textBetween(0, $pos.parentOffset, '\uFFFC', '\uFFFC');
        const slashMatch = /(?:^|\s)\/([a-zA-Z0-9_-]*)$/.exec(parentText);
        if (slashMatch) {
          const triggerOffset = slashMatch.index + (slashMatch[0].startsWith('/') ? 0 : 1);
          const absFrom = $pos.start() + triggerOffset;
          const coords = ed.view.coordsAtPos(from);
          const popHeight = 524;
          const above = coords.bottom + popHeight > window.innerHeight - 16 && coords.top > popHeight;
          const x = Math.max(12, Math.min(coords.left, window.innerWidth - 304));
          const y = above
            ? Math.max(12, coords.top - 6)
            : Math.min(coords.bottom + 6, Math.max(12, window.innerHeight - popHeight - 12));
          setMenu({
            kind: 'slash',
            from: absFrom,
            to: from,
            query: slashMatch[1] ?? '',
            x,
            y,
            above,
          });
          setMenuIdx(0);
          return;
        }
        const wikiMatch = /\[\[([^\]]*)$/.exec(parentText);
        if (wikiMatch) {
          const absFrom = $pos.start() + wikiMatch.index;
          const coords = ed.view.coordsAtPos(from);
          const popHeight = 260;
          const above = coords.bottom + popHeight > window.innerHeight - 16 && coords.top > popHeight;
          const x = Math.max(12, Math.min(coords.left, window.innerWidth - 310));
          setMenu({
            kind: 'wikilink',
            from: absFrom,
            to: from,
            query: wikiMatch[1] ?? '',
            x,
            y: above ? coords.top - 6 : coords.bottom + 6,
            above,
          });
          setMenuIdx(0);
          return;
        }
      }
      setMenu(null);
    },
    onTransaction({ editor: ed }) {
      syncFindStateFromEditor(ed);
    },
    onBlur({ editor: ed }) {
      cancelSelectionReveal();
      window.setTimeout(() => {
        if (ed.isFocused) return;
        if (!document.activeElement?.closest('.nw-slash-pop, .note-selection-bar, .nw-tbl-ctrl, .nw-prosemirror')) {
          setMenu(null);
          dismissSelectionBar();
        }
      }, 120);
    },
  });

  // Execute a Slash menu item
  const runSlashItem = useCallback(
    (item: SlashCmdItem) => {
      if (!editor || !menu) return;
      const { from, to } = menu;
      setMenu(null);

      if (item.id === 'ai') {
        editor.chain().focus().deleteRange({ from, to }).run();
        callbacksRef.current.onAskAi?.();
        return;
      }
      if (item.id === 'draw' || item.id === 'flow' || item.id === 'sequence') {
        editor.chain().focus().deleteRange({ from, to }).run();
        const preset: WhiteboardPreset =
          item.id === 'flow' ? 'flowchart' : item.id === 'sequence' ? 'sequence' : 'blank';
        callbacksRef.current.onOpenWhiteboard({ preset, insertRange: { from, to: from } });
        return;
      }

      const chain = editor.chain().focus().deleteRange({ from, to });
      switch (item.id) {
        case 'h1':
          chain.setHeading({ level: 1 }).run();
          break;
        case 'h2':
          chain.setHeading({ level: 2 }).run();
          break;
        case 'h3':
          chain.setHeading({ level: 3 }).run();
          break;
        case 'todo':
          chain.toggleTaskList().run();
          break;
        case 'list':
          chain.toggleBulletList().run();
          break;
        case 'ol':
          chain.toggleOrderedList().run();
          break;
        case 'callout':
          chain
            .insertContent({
              type: 'noteCallout',
              attrs: { kind: 'note', title: '' },
              content: [{ type: 'paragraph' }],
            })
            .run();
          break;
        case 'quote':
          chain.toggleBlockquote().run();
          break;
        case 'code':
          chain.setCodeBlock().run();
          break;
        case 'hr':
          chain.setHorizontalRule().run();
          break;
        case 'table':
          chain.insertTable({ rows: 3, cols: 3, withHeaderRow: true }).run();
          break;
        case 'mermaid':
          chain
            .insertContent([
              {
                type: 'noteMermaid',
                attrs: {
                  code: 'flowchart LR\n  A[Start] --> B{Decision}\n  B -->|Yes| C[Execute]\n  B -->|No| D[Done]',
                },
              },
              { type: 'paragraph' },
            ])
            .run();
          break;
        case 'math':
          chain
            .insertContent([
              { type: 'noteMath', attrs: { tex: 'E = mc^2' } },
              { type: 'paragraph' },
            ])
            .run();
          break;
      }
    },
    [editor, menu],
  );
  runSlashItemRef.current = runSlashItem;

  const runWikiItem = useCallback(
    (note: NoteMeta) => {
      if (!editor || !menu) return;
      const { from, to } = menu;
      setMenu(null);
      editor
        .chain()
        .focus()
        .deleteRange({ from, to })
        .insertContent([
          { type: 'noteWikilink', attrs: { target: note.title, alias: null } },
          { type: 'text', text: ' ' },
        ])
        .run();
    },
    [editor, menu],
  );
  runWikiItemRef.current = runWikiItem;

  // Sync external updates (PropertiesPanel, Obsidian disk reload, Undo/Restore, AI Diff Accept) into Tiptap
  useEffect(() => {
    if (!editor) return;
    if (lastEmittedBodyRef.current !== null && body === lastEmittedBodyRef.current) return;
    lastEmittedBodyRef.current = null;
    const currentMd = tiptapDocToMarkdown(editor.getJSON() as MdNode);
    if (currentMd.trimEnd() === body.trimEnd()) return;
    externalSyncRef.current = true;
    try {
      const parsed = markdownToTiptapDoc(body);
      lastSyncedMdRef.current = tiptapDocToMarkdown(parsed);
      editor.commands.setContent(parsed, { emitUpdate: false });
      cancelTableLeave();
      setTableHover(null);
      setTableHighlight(null);
    } finally {
      externalSyncRef.current = false;
    }
    callbacksRef.current.onHistoryChange?.({
      canUndo: editor.can().undo(),
      canRedo: editor.can().redo(),
    });
  }, [editor, body, cancelTableLeave]);

  // Report initial history state on mount
  useEffect(() => {
    if (!editor) return;
    callbacksRef.current.onHistoryChange?.({
      canUndo: editor.can().undo(),
      canRedo: editor.can().redo(),
    });
  }, [editor]);

  // Imperative controls for parent NoteEditor / NotesView (Undo/Redo toolbar, Whiteboard insert, Title Enter)
  useImperativeHandle(
    ref,
    () => ({
      focusStart() {
        editor?.commands.focus('start');
      },
      focusEditor() {
        editor?.commands.focus();
      },
      undo() {
        editor?.chain().focus().undo().run();
      },
      redo() {
        editor?.chain().focus().redo().run();
      },
      insertWhiteboard(wbSrc: string, alt: string, range?: { from: number; to: number }) {
        if (!editor) return;
        const pos = range ? Math.min(range.from, editor.state.doc.content.size) : editor.state.selection.to;
        editor
          .chain()
          .focus()
          .insertContentAt(pos, [
            { type: 'noteWhiteboard', attrs: { src: wbSrc, alt, wiki: false } },
            { type: 'paragraph' },
          ])
          .run();
      },
      deleteWhiteboardBySrc(wbSrc: string) {
        if (!editor) return;
        let found: { from: number; to: number } | null = null;
        editor.state.doc.descendants((node, pos) => {
          if (found) return false;
          if (node.type.name === 'noteWhiteboard' && String(node.attrs.src ?? '') === wbSrc) {
            found = { from: pos, to: pos + node.nodeSize };
            return false;
          }
        });
        if (found) {
          editor.chain().focus().deleteRange(found).run();
        }
      },
      replaceNodeWithWhiteboard(pos: number, wbSrc: string, alt: string, expectedMermaidCode?: string) {
        if (!editor) return;
        const { state, view } = editor;
        const boardType = state.schema.nodes.noteWhiteboard;
        const paraType = state.schema.nodes.paragraph;
        if (!boardType) return;
        const boardNode = boardType.create({ src: wbSrc, alt, wiki: false });

        let targetPos: number | null = null;
        let targetSize = 0;
        const direct = pos >= 0 && pos <= state.doc.content.size ? state.doc.nodeAt(pos) : null;
        if (
          direct &&
          direct.type.name === 'noteMermaid' &&
          (expectedMermaidCode === undefined || String(direct.attrs.code ?? '') === expectedMermaidCode)
        ) {
          targetPos = pos;
          targetSize = direct.nodeSize;
        } else if (expectedMermaidCode !== undefined) {
          state.doc.descendants((node, p) => {
            if (targetPos !== null) return false;
            if (node.type.name === 'noteMermaid' && String(node.attrs.code ?? '') === expectedMermaidCode) {
              targetPos = p;
              targetSize = node.nodeSize;
              return false;
            }
          });
        }

        if (targetPos !== null) {
          const tr = state.tr.replaceWith(targetPos, targetPos + targetSize, boardNode);
          view.dispatch(tr.scrollIntoView());
          view.focus();
        } else {
          const content = paraType ? [boardNode, paraType.create()] : [boardNode];
          const tr = state.tr.insert(state.selection.to, content);
          view.dispatch(tr.scrollIntoView());
          view.focus();
        }
      },
      jumpToHeadingIndex(headingIndex: number) {
        if (!editor) return;
        let seen = 0;
        let targetPos: number | null = null;
        editor.state.doc.descendants((node, pos) => {
          if (targetPos !== null) return false;
          if (node.type.name === 'heading') {
            if (seen === headingIndex) {
              targetPos = pos + 1;
              return false;
            }
            seen += 1;
          }
        });
        if (targetPos !== null) {
          editor.chain().focus().setTextSelection(targetPos).scrollIntoView().run();
        }
      },
      replaceRangeWithWikilink(from: number, to: number, target: string) {
        if (!editor) return;
        const size = editor.state.doc.content.size;
        const a = Math.max(0, Math.min(from, size));
        const b = Math.max(a, Math.min(to, size));
        editor
          .chain()
          .focus()
          .deleteRange({ from: a, to: b })
          .insertContent({ type: 'noteWikilink', attrs: { target, alias: null } })
          .run();
      },
      getSelectedFindSeed() {
        if (!editor) return '';
        const { from, to, empty } = editor.state.selection;
        if (empty || to <= from) return '';
        const text = editor.state.doc.textBetween(from, to, '\n');
        if (!text || text.includes('\n') || text.length > 160) return '';
        return text;
      },
      setFindQuery(query: NoteFindQuery | null, opts?: { jump?: boolean }) {
        if (!editor) return EMPTY_FIND_STATE;
        const tr = editor.state.tr.setMeta(findPluginKey, {
          type: 'setQuery',
          query,
          anchor: editor.state.selection.from,
        } satisfies FindPluginAction);
        editor.view.dispatch(tr);
        const summary = syncFindStateFromEditor(editor);
        if (opts?.jump !== false && summary.total > 0) {
          scrollActiveFindIntoView(rootRef.current);
        }
        return summary;
      },
      findStep(delta: 1 | -1) {
        if (!editor) return EMPTY_FIND_STATE;
        const cur = findPluginKey.getState(editor.state);
        if (!cur || !cur.matches.length) return summarizeFindPlugin(cur);
        const base = cur.current >= 0 ? cur.current : delta > 0 ? -1 : 0;
        const nextIdx = ((base + delta) % cur.matches.length + cur.matches.length) % cur.matches.length;
        const tr = editor.state.tr.setMeta(findPluginKey, { type: 'setIndex', index: nextIdx } satisfies FindPluginAction);
        editor.view.dispatch(tr);
        const summary = syncFindStateFromEditor(editor);
        scrollActiveFindIntoView(rootRef.current);
        return summary;
      },
      replaceCurrent(query: NoteFindQuery) {
        if (!editor || !query.search) return EMPTY_FIND_STATE;
        const st = findPluginKey.getState(editor.state);
        if (!st || !st.matches.length) return summarizeFindPlugin(st);
        const curIdx = st.current >= 0 ? st.current : 0;
        const curMatch = st.matches[curIdx];
        if (!curMatch) return summarizeFindPlugin(st);
        if (curMatch.kind !== 'text') {
          // Active hit is a Mermaid/Math card: advance to the next editable text match instead of altering diagram source
          const n = st.matches.length;
          for (let step = 1; step < n; step++) {
            const idx = (curIdx + step) % n;
            if (st.matches[idx].kind === 'text') {
              editor.view.dispatch(editor.state.tr.setMeta(findPluginKey, { type: 'setIndex', index: idx } satisfies FindPluginAction));
              const summary = syncFindStateFromEditor(editor);
              scrollActiveFindIntoView(rootRef.current);
              return summary;
            }
          }
          return summarizeFindPlugin(st);
        }
        const matchedText = editor.state.doc.textBetween(curMatch.from, curMatch.to, '\n');
        const replacement = computeNoteReplacement(matchedText, query, curMatch.matchContext);
        const tr = editor.state.tr.insertText(replacement, curMatch.from, curMatch.to);
        editor.view.dispatch(tr);
        // Position active match on the next hit at or after the replacement end
        const afterPos = curMatch.from + replacement.length;
        const refreshed = findPluginKey.getState(editor.state);
        if (refreshed && refreshed.matches.length > 0) {
          const nextIdx = pickNearestMatchIndex(refreshed.matches, afterPos);
          if (nextIdx !== refreshed.current) {
            editor.view.dispatch(editor.state.tr.setMeta(findPluginKey, { type: 'setIndex', index: nextIdx } satisfies FindPluginAction));
          }
        }
        const summary = syncFindStateFromEditor(editor);
        if (summary.total > 0) scrollActiveFindIntoView(rootRef.current);
        return summary;
      },
      replaceAll(query: NoteFindQuery) {
        if (!editor || !query.search) return EMPTY_FIND_STATE;
        const st = findPluginKey.getState(editor.state);
        if (!st || !st.matches.length) return summarizeFindPlugin(st);
        const textMatches = st.matches.filter((m) => m.kind === 'text');
        if (!textMatches.length) return summarizeFindPlugin(st);
        let tr = editor.state.tr;
        for (let i = textMatches.length - 1; i >= 0; i--) {
          const m = textMatches[i];
          const matchedText = editor.state.doc.textBetween(m.from, m.to, '\n');
          const replacement = computeNoteReplacement(matchedText, query, m.matchContext);
          tr = tr.insertText(replacement, m.from, m.to);
        }
        editor.view.dispatch(tr);
        const summary = syncFindStateFromEditor(editor);
        if (summary.total > 0) scrollActiveFindIntoView(rootRef.current);
        return summary;
      },
    }),
    [editor, syncFindStateFromEditor],
  );

  // Refresh syntax-highlight decorations whenever a lazy Lezer grammar finishes loading
  useEffect(() => {
    if (!editor) return;
    return subscribeCodeHighlight(() => {
      if (!editor.isDestroyed) {
        editor.view.dispatch(editor.state.tr.setMeta(codeHighlightPluginKey, true));
      }
    });
  }, [editor]);

  // Dismiss floating selection/table bars on document scroll or window resize so fixed overlays stay grounded
  useEffect(() => {
    const scroller = rootRef.current?.closest('.ne-doc-scroll');
    const onScrollOrResize = () => {
      dismissSelectionBar();
      cancelTableLeave();
      setTableHover(null);
      setTableHighlight(null);
      setHoveredBlock(null);
    };
    scroller?.addEventListener('scroll', onScrollOrResize, { passive: true });
    window.addEventListener('resize', onScrollOrResize, { passive: true });
    return () => {
      scroller?.removeEventListener('scroll', onScrollOrResize);
      window.removeEventListener('resize', onScrollOrResize);
    };
  }, [cancelTableLeave, dismissSelectionBar]);

  // Feishu-style pointer-up reveal (plus touch pointercancel handoff for mobile OS long-press selection)
  useEffect(() => {
    if (!editor) return;
    const revealSelection = (next: RichSelectionContext | null) => {
      if (next) {
        selectionCtxRef.current = next;
        setSelectionCtx(next);
        setMenu(null);
        cancelTableLeave();
        setTableHover(null);
        setTableHighlight(null);
        setHoveredBlock(null);
      } else {
        dismissSelectionBar();
      }
    };
    const onPointerUp = (e: PointerEvent) => {
      if (!pointerSelectingRef.current.active) return;
      const { startX, startY, clickCount, pointerType } = pointerSelectingRef.current;
      pointerSelectingRef.current.active = false;
      const endX = e.clientX;
      const endY = e.clientY;
      const dragDistance = Math.hypot(endX - startX, endY - startY);
      const isTouch = pointerType === 'touch' || e.pointerType === 'touch';
      cancelSelectionReveal();
      selectionRevealTimerRef.current = window.setTimeout(() => {
        selectionRevealTimerRef.current = null;
        if (editor.isDestroyed || pointerSelectingRef.current.active) return;
        if (!isTouch && !editor.isFocused) return;
        const next = buildRichSelection(editor, {
          dragDistance,
          clickCount,
          requireTriggerCheck: !isTouch,
          startY,
          endX,
          endY,
        });
        revealSelection(next);
      }, SELECTION_BAR_REVEAL_DELAY_MS);
    };
    const onPointerCancel = (e: PointerEvent) => {
      const wasTouch =
        pointerSelectingRef.current.active &&
        (pointerSelectingRef.current.pointerType === 'touch' || e.pointerType === 'touch');
      pointerSelectingRef.current.active = false;
      if (!wasTouch) {
        cancelSelectionReveal();
        return;
      }
      // On mobile WebView, long-press selection hands off to native selection handles via pointercancel
      cancelSelectionReveal();
      selectionRevealTimerRef.current = window.setTimeout(() => {
        selectionRevealTimerRef.current = null;
        if (editor.isDestroyed || pointerSelectingRef.current.active || lastInputModeRef.current !== 'touch') return;
        revealSelection(buildRichSelection(editor));
      }, SELECTION_BAR_REVEAL_DELAY_MS);
    };
    window.addEventListener('pointerup', onPointerUp, true);
    window.addEventListener('pointercancel', onPointerCancel, true);
    return () => {
      window.removeEventListener('pointerup', onPointerUp, true);
      window.removeEventListener('pointercancel', onPointerCancel, true);
    };
  }, [editor, buildRichSelection, cancelSelectionReveal, dismissSelectionBar, cancelTableLeave]);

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

  // Resolve top-level ProseMirror block metadata from an index
  const getTopBlockRange = useCallback(
    (index: number): { pos: number; size: number; type: string } | null => {
      if (!editor) return null;
      const doc = editor.state.doc;
      if (index < 0 || index >= doc.childCount) return null;
      let pos = 0;
      for (let i = 0; i < index; i++) pos += doc.child(i).nodeSize;
      const child = doc.child(index);
      return { pos, size: child.nodeSize, type: child.type.name };
    },
    [editor],
  );

  const moveTopBlock = useCallback(
    (fromIndex: number, toIndex: number) => {
      if (!editor) return;
      const doc = editor.state.doc;
      if (fromIndex < 0 || fromIndex >= doc.childCount) return;
      const clampedTo = Math.max(0, Math.min(toIndex, doc.childCount));
      if (clampedTo === fromIndex || clampedTo === fromIndex + 1) return;

      const srcRange = getTopBlockRange(fromIndex);
      if (!srcRange) return;
      const node = doc.child(fromIndex);
      let tr = editor.state.tr.delete(srcRange.pos, srcRange.pos + srcRange.size);
      const targetIdxAfterDelete = clampedTo > fromIndex ? clampedTo - 1 : clampedTo;
      let insertPos = 0;
      for (let i = 0; i < Math.min(targetIdxAfterDelete, tr.doc.childCount); i++) {
        insertPos += tr.doc.child(i).nodeSize;
      }
      tr = tr.insert(insertPos, node);
      editor.view.dispatch(tr.scrollIntoView());
      editor.view.focus();
    },
    [editor, getTopBlockRange],
  );

  const scheduleTableLeave = useCallback(() => {
    cancelTableLeave();
    tableLeaveTimerRef.current = window.setTimeout(() => {
      tableLeaveTimerRef.current = null;
      setTableHover(null);
      setTableHighlight(null);
    }, 180);
  }, [cancelTableLeave]);

  const handleTableCtrlMouseLeave = useCallback(
    (e: React.MouseEvent) => {
      const cur = tableHoverRef.current;
      if (cur && cur.tableEl.isConnected) {
        const rel = e.relatedTarget as HTMLElement | null;
        if (rel?.closest('.nw-tbl-ctrl') || (rel && cur.tableEl.contains(rel))) return;
        const tr = cur.tableEl.getBoundingClientRect();
        if (
          e.clientX >= tr.left - 24 &&
          e.clientX <= tr.right + 28 &&
          e.clientY >= tr.top - 22 &&
          e.clientY <= tr.bottom + 28
        ) {
          return;
        }
      }
      scheduleTableLeave();
    },
    [scheduleTableLeave],
  );

  const measureTableHover = useCallback(
    (tableEl: HTMLTableElement, cellEl: HTMLTableCellElement | null): TableHoverState | null => {
      const root = rootRef.current;
      if (!root || !tableEl.isConnected) return null;
      const rr = root.getBoundingClientRect();
      const tr = tableEl.getBoundingClientRect();
      const rows = Array.from(tableEl.rows);
      const rowCount = rows.length;
      const colCount = rows[0]?.cells.length ?? 0;
      const resolvedCell = cellEl && cellEl.isConnected ? cellEl : (rows[0]?.cells[0] ?? null);
      const rowEl = (resolvedCell?.parentElement as HTMLTableRowElement | null) ?? rows[0] ?? null;
      const rowIndex = rowEl ? rows.indexOf(rowEl) : 0;
      const colIndex = resolvedCell ? resolvedCell.cellIndex : 0;
      const rowRect = rowEl?.getBoundingClientRect();
      const cellRect = resolvedCell?.getBoundingClientRect();
      return {
        tableEl,
        tableTop: tr.top - rr.top,
        tableLeft: tr.left - rr.left,
        tableWidth: tr.width,
        tableHeight: tr.height,
        rowEl,
        rowIndex: Math.max(0, rowIndex),
        rowCount,
        rowTop: rowRect ? rowRect.top - rr.top : tr.top - rr.top,
        rowHeight: rowRect ? rowRect.height : 0,
        cellEl: resolvedCell,
        colIndex: Math.max(0, colIndex),
        colCount,
        colLeft: cellRect ? cellRect.left - rr.left : tr.left - rr.left,
        colWidth: cellRect ? cellRect.width : 0,
      };
    },
    [],
  );
  measureTableHoverRef.current = measureTableHover;

  const activeHoverTableEl = tableHover?.tableEl ?? null;
  useEffect(() => {
    if (!activeHoverTableEl || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      const cur = tableHoverRef.current;
      if (!cur || !cur.tableEl.isConnected) {
        setTableHover(null);
        setTableHighlight(null);
      } else {
        setTableHover(measureTableHover(cur.tableEl, cur.cellEl));
      }
    });
    ro.observe(activeHoverTableEl);
    return () => ro.disconnect();
  }, [activeHoverTableEl, measureTableHover]);

  const runOnTableCell = useCallback(
    (cellEl: HTMLTableCellElement | null, action: (ed: NonNullable<typeof editor>) => void) => {
      if (!editor || !cellEl || !cellEl.isConnected) return;
      cancelTableLeave();
      try {
        const targetDom = cellEl.firstElementChild ?? cellEl;
        const pos = editor.view.posAtDOM(targetDom, 0);
        const safePos = Math.max(1, Math.min(pos, editor.state.doc.content.size));
        editor.chain().focus().setTextSelection(safePos).run();
        action(editor);
        window.requestAnimationFrame(() => {
          cancelTableLeave();
          const cur = tableHoverRef.current;
          if (!cur || !cur.tableEl.isConnected) {
            setTableHover(null);
            setTableHighlight(null);
          } else {
            setTableHover(measureTableHover(cur.tableEl, cur.cellEl));
          }
        });
      } catch {
        // Ignore stale DOM cell references
      }
    },
    [editor, measureTableHover, cancelTableLeave],
  );

  const openTableColMenu = useCallback(
    (e: React.MouseEvent, cell: HTMLTableCellElement, colCount: number) => {
      openMenu(e, [
        {
          label: t('tableAddColLeft'),
          icon: 'plus',
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addColumnBefore().run()),
        },
        {
          label: t('tableAddColRight'),
          icon: 'plus',
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addColumnAfter().run()),
        },
        '-',
        {
          label: t('tableDelCol'),
          icon: 'trash',
          danger: true,
          disabled: colCount <= 1,
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().deleteColumn().run()),
        },
        {
          label: t('tableDel'),
          icon: 'trash',
          danger: true,
          run: () => {
            runOnTableCell(cell, (ed) => ed.chain().focus().deleteTable().run());
            setTableHover(null);
            setTableHighlight(null);
          },
        },
      ]);
    },
    [runOnTableCell],
  );

  const openTableRowMenu = useCallback(
    (e: React.MouseEvent, cell: HTMLTableCellElement, rowCount: number) => {
      openMenu(e, [
        {
          label: t('tableAddRowAbove'),
          icon: 'plus',
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addRowBefore().run()),
        },
        {
          label: t('tableAddRowBelow'),
          icon: 'plus',
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addRowAfter().run()),
        },
        '-',
        {
          label: t('tableDelRow'),
          icon: 'trash',
          danger: true,
          disabled: rowCount <= 1,
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().deleteRow().run()),
        },
        {
          label: t('tableDel'),
          icon: 'trash',
          danger: true,
          run: () => {
            runOnTableCell(cell, (ed) => ed.chain().focus().deleteTable().run());
            setTableHover(null);
            setTableHighlight(null);
          },
        },
      ]);
    },
    [runOnTableCell],
  );

  const handleRootContextMenu = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      dismissSelectionBar();
      const target = e.target as HTMLElement | null;
      if (!target || target.closest('img, .nw-wikilink, .nw-img-card, .nw-wb-card')) return;
      const cell = target.closest<HTMLTableCellElement>('.nw-prosemirror td, .nw-prosemirror th');
      const tableEl = cell?.closest<HTMLTableElement>('table');
      if (!cell || !tableEl) return;
      const rowCount = tableEl.rows.length;
      const colCount = tableEl.rows[0]?.cells.length ?? 0;
      const selText = window.getSelection()?.toString() ?? '';
      openMenu(e, [
        ...(selText
          ? [
              {
                label: t('copyCode'),
                icon: 'copy',
                run: () => void writeClipboard(selText).then(() => toast(t('copiedText'))),
              },
              '-' as const,
            ]
          : []),
        {
          label: t('tableAddRowAbove'),
          icon: 'plus',
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addRowBefore().run()),
        },
        {
          label: t('tableAddRowBelow'),
          icon: 'plus',
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addRowAfter().run()),
        },
        {
          label: t('tableAddColLeft'),
          icon: 'plus',
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addColumnBefore().run()),
        },
        {
          label: t('tableAddColRight'),
          icon: 'plus',
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().addColumnAfter().run()),
        },
        '-',
        {
          label: t('tableDelRow'),
          icon: 'trash',
          danger: true,
          disabled: rowCount <= 1,
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().deleteRow().run()),
        },
        {
          label: t('tableDelCol'),
          icon: 'trash',
          danger: true,
          disabled: colCount <= 1,
          run: () => runOnTableCell(cell, (ed) => ed.chain().focus().deleteColumn().run()),
        },
        '-',
        {
          label: t('tableDel'),
          icon: 'trash',
          danger: true,
          run: () => {
            runOnTableCell(cell, (ed) => ed.chain().focus().deleteTable().run());
            setTableHover(null);
            setTableHighlight(null);
          },
        },
      ]);
    },
    [runOnTableCell, dismissSelectionBar],
  );

  const handleRootMouseMove = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      if (!editor || dragBlockIdx !== null) return;
      const root = rootRef.current;
      const pm = root?.querySelector<HTMLElement>('.nw-prosemirror');
      if (!root || !pm) return;
      const target = e.target as HTMLElement | null;
      if (pointerSelectingRef.current.active || selectionCtxRef.current) {
        if (tableHoverRef.current) {
          cancelTableLeave();
          setTableHover(null);
          setTableHighlight(null);
        }
        setHoveredBlock(null);
        return;
      }
      if (target?.closest('.nw-tbl-ctrl')) {
        cancelTableLeave();
        return;
      }

      // Feishu-style hover detection for tables, rows, and columns
      const cell = target?.closest<HTMLTableCellElement>('.nw-prosemirror td, .nw-prosemirror th') ?? null;
      const tbl =
        cell?.closest<HTMLTableElement>('table') ??
        target?.closest<HTMLTableElement>('.nw-prosemirror table') ??
        null;
      if (tbl) {
        cancelTableLeave();
        const prev = tableHoverRef.current;
        const targetCell = cell ?? (prev?.tableEl === tbl ? prev.cellEl : null);
        const next = measureTableHover(tbl, targetCell);
        if (next) {
          setTableHover((cur) => {
            if (
              cur &&
              cur.tableEl === next.tableEl &&
              cur.cellEl === next.cellEl &&
              cur.rowCount === next.rowCount &&
              cur.colCount === next.colCount &&
              Math.abs(cur.tableTop - next.tableTop) < 1 &&
              Math.abs(cur.tableHeight - next.tableHeight) < 1 &&
              Math.abs(cur.tableWidth - next.tableWidth) < 1
            ) {
              return cur;
            }
            return next;
          });
        }
      } else if (tableHoverRef.current) {
        const tr = tableHoverRef.current.tableEl.getBoundingClientRect();
        const inHalo =
          e.clientX >= tr.left - 24 &&
          e.clientX <= tr.right + 28 &&
          e.clientY >= tr.top - 22 &&
          e.clientY <= tr.bottom + 28;
        if (inHalo) cancelTableLeave();
        else if (!tableLeaveTimerRef.current) scheduleTableLeave();
      }

      if (target?.closest('.nw-block-gutter')) return;
      const rootRect = root.getBoundingClientRect();
      const children = Array.from(pm.children) as HTMLElement[];
      if (children.length === 0) return;

      let hitIdx = -1;
      for (let i = 0; i < children.length; i++) {
        const r = children[i].getBoundingClientRect();
        if (e.clientY >= r.top - 4 && e.clientY <= r.bottom + 4) {
          hitIdx = i;
          break;
        }
      }
      if (hitIdx < 0) return;
      const range = getTopBlockRange(hitIdx);
      if (!range) return;
      const top = Math.max(0, children[hitIdx].getBoundingClientRect().top - rootRect.top + 2);
      setHoveredBlock((prev) =>
        prev && prev.index === hitIdx && prev.type === range.type && Math.abs(prev.top - top) < 2
          ? prev
          : { index: hitIdx, pos: range.pos, size: range.size, top, type: range.type },
      );
    },
    [editor, dragBlockIdx, getTopBlockRange, cancelTableLeave, scheduleTableLeave, measureTableHover],
  );

  const handleAddBlockBelow = useCallback(() => {
    if (!editor || !hoveredBlock) return;
    const range = getTopBlockRange(hoveredBlock.index);
    if (!range) return;
    const insertPos = range.pos + range.size;
    editor
      .chain()
      .focus()
      .insertContentAt(insertPos, { type: 'paragraph', content: [{ type: 'text', text: '/' }] })
      .setTextSelection(insertPos + 2)
      .run();
  }, [editor, hoveredBlock, getTopBlockRange]);

  const handleOpenBlockMenu = useCallback(
    (e: React.MouseEvent) => {
      if (!editor || !hoveredBlock) return;
      const idx = hoveredBlock.index;
      const range = getTopBlockRange(idx);
      if (!range) return;
      const targetNode = editor.state.doc.child(idx);
      const canTextTransform = targetNode.isTextblock && targetNode.type.name !== 'codeBlock';
      const selectBlock = () =>
        editor.chain().focus().setTextSelection(Math.min(range.pos + 1, editor.state.doc.content.size));
      const total = editor.state.doc.childCount;

      const items: (MenuItem | '-')[] = [];
      if (canTextTransform) {
        items.push(
          { label: `${t('blockTurnInto')}: ${t('blockParagraph')}`, icon: 'text', run: () => selectBlock().setParagraph().run() },
          { label: `${t('blockTurnInto')}: ${t('slashH1')}`, icon: 'text', run: () => selectBlock().setHeading({ level: 1 }).run() },
          { label: `${t('blockTurnInto')}: ${t('slashH2')}`, icon: 'text', run: () => selectBlock().setHeading({ level: 2 }).run() },
          { label: `${t('blockTurnInto')}: ${t('slashH3')}`, icon: 'text', run: () => selectBlock().setHeading({ level: 3 }).run() },
          { label: `${t('blockTurnInto')}: ${t('slashTodo')}`, icon: 'check-sq', run: () => selectBlock().toggleTaskList().run() },
          { label: `${t('blockTurnInto')}: ${t('slashList')}`, icon: 'list', run: () => selectBlock().toggleBulletList().run() },
          { label: `${t('blockTurnInto')}: ${t('slashQuote')}`, icon: 'comment', run: () => selectBlock().toggleBlockquote().run() },
        );
      }
      if (targetNode.type.name !== 'noteCallout' && targetNode.type.name !== 'horizontalRule') {
        items.push({
          label: `${t('blockTurnInto')}: ${t('slashCallout')}`,
          icon: 'alert',
          run: () => {
            const node = editor.state.doc.child(idx);
            if (node.type.name === 'noteCallout') return;
            const nodeJson = node.toJSON() as JSONContent;
            let calloutContent: JSONContent[];
            if (node.isTextblock && node.type.name !== 'codeBlock') {
              calloutContent =
                nodeJson.content && nodeJson.content.length > 0
                  ? [{ type: 'paragraph', content: nodeJson.content }]
                  : [{ type: 'paragraph' }];
            } else if (node.type.name === 'blockquote' && Array.isArray(nodeJson.content) && nodeJson.content.length > 0) {
              calloutContent = nodeJson.content;
            } else {
              // Wrap lists, tables, code blocks, images, diagrams, and math blocks losslessly
              calloutContent = [nodeJson];
            }
            const calloutJson: JSONContent = { type: 'noteCallout', attrs: { kind: 'note', title: '' }, content: calloutContent };
            editor.chain().focus().deleteRange({ from: range.pos, to: range.pos + range.size }).insertContentAt(range.pos, calloutJson).run();
          },
        });
      }
      if (items.length > 0) items.push('-');
      items.push(
        { label: t('blockMoveUp'), icon: 'up', disabled: idx === 0, run: () => moveTopBlock(idx, idx - 1) },
        { label: t('blockMoveDown'), icon: 'down', disabled: idx >= total - 1, run: () => moveTopBlock(idx, idx + 2) },
        {
          label: t('blockDuplicate'),
          icon: 'copy',
          run: () => {
            const node = editor.state.doc.child(idx);
            editor.view.dispatch(editor.state.tr.insert(range.pos + range.size, node.copy(node.content)));
          },
        },
        '-',
        {
          label: t('deleteBlock'),
          icon: 'trash',
          danger: true,
          run: () => {
            if (total <= 1) {
              editor.chain().focus().clearContent().run();
            } else {
              editor.chain().focus().deleteRange({ from: range.pos, to: range.pos + range.size }).run();
            }
            setHoveredBlock(null);
          },
        },
      );
      openMenu(e, items);
    },
    [editor, hoveredBlock, getTopBlockRange, moveTopBlock],
  );

  const ctxVal = useMemo<RichEditorContextValue>(
    () => ({
      notesSrc: src,
      vaultId,
      notePath,
      allNotes,
      assetRev,
      cardFindHits: cardFind.hits,
      activeCardFindPos: cardFind.active,
      onOpenWikilink,
      onEditWhiteboard: (wbSrc: string) => onOpenWhiteboard({ editSrc: wbSrc }),
      onConvertMermaid: (code: string, nodePos: number) =>
        onOpenWhiteboard({ initialMermaidCode: code, replaceMermaidPos: nodePos }),
      onHoverWikilink: handleHoverWikilink,
    }),
    [src, vaultId, notePath, allNotes, assetRev, cardFind, onOpenWikilink, onOpenWhiteboard, handleHoverWikilink],
  );

  const aiSlash = filteredSlash.filter((it) => it.section === 'ai');
  const basicSlash = filteredSlash.filter((it) => it.section === 'basic');
  const mediaSlash = filteredSlash.filter((it) => it.section === 'media');
  const indexOfSlash = (id: string) => filteredSlash.findIndex((x) => x.id === id);

  const renderSlashRow = (it: SlashCmdItem) => {
    const idx = indexOfSlash(it.id);
    return (
      <button
        key={it.id}
        type="button"
        role="option"
        aria-selected={idx === menuIdx}
        className={`nw-slash-item ${idx === menuIdx ? 'sel' : ''}`}
        onMouseEnter={() => setMenuIdx(idx)}
        onClick={() => runSlashItem(it)}
      >
        <span className={`cm-ac-badge ${it.badgeTone ? `tone-${it.badgeTone}` : ''}`}>{it.badge}</span>
        <span className="nw-slash-lbl">{it.label}</span>
        <span className="nw-slash-cmd">{it.cmd}</span>
      </button>
    );
  };

  return (
    <RichEditorCtx.Provider value={ctxVal}>
      <div
        ref={rootRef}
        className="nw-editor-root"
        onContextMenu={handleRootContextMenu}
        onPointerDown={(e) => {
          const target = e.target as HTMLElement | null;
          if (target?.closest('.note-selection-bar')) return;
          // Ignore clicks on editor overlay controls or embedded NodeView buttons/inputs so they never re-arm selection reveal
          if (
            !target?.closest('.nw-prosemirror') ||
            target.closest('.nw-block-gutter, .nw-tbl-ctrl, .nw-slash-pop, .nw-wiki-preview, button, input, textarea, select')
          ) {
            dismissSelectionBar();
            return;
          }
          if (e.pointerType === 'mouse' && e.button !== 0) {
            dismissSelectionBar();
            return;
          }
          dismissSelectionBar();
          lastInputModeRef.current = e.pointerType === 'touch' ? 'touch' : 'mouse';
          const clickInfo = computeClickCount(lastPointerDownRef.current, Date.now(), e.clientX, e.clientY, e.detail);
          lastPointerDownRef.current = clickInfo;
          pointerSelectingRef.current = {
            active: true,
            pointerType: e.pointerType || 'mouse',
            startX: e.clientX,
            startY: e.clientY,
            clickCount: clickInfo.count,
          };
        }}
        onMouseEnter={cancelGutterLeave}
        onMouseMove={(e) => {
          cancelGutterLeave();
          handleRootMouseMove(e);
        }}
        onMouseLeave={() => {
          if (dragBlockIdx !== null) return;
          cancelGutterLeave();
          scheduleTableLeave();
          gutterLeaveTimerRef.current = window.setTimeout(() => {
            gutterLeaveTimerRef.current = null;
            setHoveredBlock(null);
          }, 220);
        }}
        onDragOver={(e) => {
          if (dragBlockIdx === null) return;
          e.preventDefault();
          e.dataTransfer.dropEffect = 'move';
          const root = rootRef.current;
          const pm = root?.querySelector<HTMLElement>('.nw-prosemirror');
          if (!root || !pm) return;
          const rootRect = root.getBoundingClientRect();
          const children = Array.from(pm.children) as HTMLElement[];
          let insertIndex = children.length;
          let lineTop = pm.getBoundingClientRect().bottom - rootRect.top;
          for (let i = 0; i < children.length; i++) {
            const r = children[i].getBoundingClientRect();
            const mid = (r.top + r.bottom) / 2;
            if (e.clientY < mid) {
              insertIndex = i;
              lineTop = r.top - rootRect.top;
              break;
            }
          }
          setDropBlockLine({ top: Math.max(0, lineTop), insertIndex });
        }}
        onDrop={(e) => {
          if (dragBlockIdx === null) return;
          e.preventDefault();
          const targetIdx = dropBlockLine?.insertIndex;
          const srcIdx = dragBlockIdx;
          setDragBlockIdx(null);
          setDropBlockLine(null);
          if (typeof targetIdx === 'number') moveTopBlock(srcIdx, targetIdx);
        }}
      >
        {/* Notion-style Hover Block Gutter Handle (`+` insert & `⋮⋮` drag/actions; hidden on tables where Feishu handles appear) */}
        {editor && hoveredBlock && !(hoveredBlock.type === 'table' && tableHover) && (
          <div
            className="nw-block-gutter hide-mobile"
            style={{ top: hoveredBlock.top }}
            contentEditable={false}
            onMouseEnter={cancelGutterLeave}
          >
            <button
              type="button"
              className="nw-gutter-btn"
              title={t('blockAddBelow')}
              aria-label={t('blockAddBelow')}
              onMouseDown={(e) => e.preventDefault()}
              onClick={handleAddBlockBelow}
            >
              <Icon name="plus" size={12} />
            </button>
            <button
              type="button"
              className="nw-gutter-btn nw-gutter-drag"
              title={t('blockActions')}
              aria-label={t('blockActions')}
              draggable
              onDragStart={(e) => {
                setDragBlockIdx(hoveredBlock.index);
                e.dataTransfer.setData('text/plain', String(hoveredBlock.index));
                e.dataTransfer.effectAllowed = 'move';
              }}
              onDragEnd={() => {
                setDragBlockIdx(null);
                setDropBlockLine(null);
              }}
              onMouseDown={(e) => e.stopPropagation()}
              onClick={handleOpenBlockMenu}
            >
              <Icon name="grip" size={12} />
            </button>
          </div>
        )}

        {dropBlockLine && (
          <div className="nw-block-drop-line" style={{ top: dropBlockLine.top }} aria-hidden="true" />
        )}

        {/* Feishu-style Hover Table Controls: edge `+` add row/col strips + subtle row/col pill handles */}
        {editor && tableHover && (
          <>
            {tableHighlight === 'col' && tableHover.cellEl && (
              <div
                className="nw-tbl-hl"
                style={{
                  top: tableHover.tableTop,
                  left: tableHover.colLeft,
                  width: tableHover.colWidth,
                  height: tableHover.tableHeight,
                }}
                aria-hidden="true"
              />
            )}
            {tableHighlight === 'row' && tableHover.rowEl && (
              <div
                className="nw-tbl-hl"
                style={{
                  top: tableHover.rowTop,
                  left: tableHover.tableLeft,
                  width: tableHover.tableWidth,
                  height: tableHover.rowHeight,
                }}
                aria-hidden="true"
              />
            )}

            {/* Top Column Pill Handle (`⋯`) */}
            {tableHover.cellEl && (
              <button
                type="button"
                className="nw-tbl-ctrl nw-tbl-col-handle"
                style={{
                  top: tableHover.tableTop - 6,
                  left: tableHover.colLeft + tableHover.colWidth / 2,
                }}
                contentEditable={false}
                title={t('tableColActions')}
                aria-label={t('tableColActions')}
                onMouseEnter={() => {
                  cancelTableLeave();
                  setTableHighlight('col');
                }}
                onMouseLeave={(e) => {
                  setTableHighlight(null);
                  handleTableCtrlMouseLeave(e);
                }}
                onMouseDown={(e) => e.preventDefault()}
                onClick={(e) => {
                  if (tableHover.cellEl) openTableColMenu(e, tableHover.cellEl, tableHover.colCount);
                }}
              >
                <span className="nw-tbl-dots-h" aria-hidden="true" />
              </button>
            )}

            {/* Left Row Pill Handle (`⋮`) */}
            {tableHover.cellEl && tableHover.rowEl && (
              <button
                type="button"
                className="nw-tbl-ctrl nw-tbl-row-handle"
                style={{
                  top: tableHover.rowTop + tableHover.rowHeight / 2,
                  left: tableHover.tableLeft - 6,
                }}
                contentEditable={false}
                title={t('tableRowActions')}
                aria-label={t('tableRowActions')}
                onMouseEnter={() => {
                  cancelTableLeave();
                  setTableHighlight('row');
                }}
                onMouseLeave={(e) => {
                  setTableHighlight(null);
                  handleTableCtrlMouseLeave(e);
                }}
                onMouseDown={(e) => e.preventDefault()}
                onClick={(e) => {
                  if (tableHover.cellEl) openTableRowMenu(e, tableHover.cellEl, tableHover.rowCount);
                }}
              >
                <span className="nw-tbl-dots-v" aria-hidden="true" />
              </button>
            )}

            {/* Right Edge `+` Add Column Strip */}
            <button
              type="button"
              className="nw-tbl-ctrl nw-tbl-add-col"
              style={{
                top: tableHover.tableTop,
                left: tableHover.tableLeft + tableHover.tableWidth + 4,
                height: tableHover.tableHeight,
              }}
              contentEditable={false}
              title={t('tableAddCol')}
              aria-label={t('tableAddCol')}
              onMouseEnter={cancelTableLeave}
              onMouseLeave={handleTableCtrlMouseLeave}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => {
                const targetRow =
                  (tableHover.rowEl?.isConnected ? tableHover.rowEl : null) ?? tableHover.tableEl.rows[0];
                const lastCell = targetRow?.cells[targetRow.cells.length - 1] ?? null;
                runOnTableCell(lastCell, (ed) => ed.chain().focus().addColumnAfter().run());
              }}
            >
              <Icon name="plus" size={11} />
            </button>

            {/* Bottom Edge `+` Add Row Strip */}
            <button
              type="button"
              className="nw-tbl-ctrl nw-tbl-add-row"
              style={{
                top: tableHover.tableTop + tableHover.tableHeight + 4,
                left: tableHover.tableLeft,
                width: tableHover.tableWidth,
              }}
              contentEditable={false}
              title={t('tableAddRow')}
              aria-label={t('tableAddRow')}
              onMouseEnter={cancelTableLeave}
              onMouseLeave={handleTableCtrlMouseLeave}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => {
                const rows = tableHover.tableEl.rows;
                const lastCell = rows[rows.length - 1]?.cells[0] ?? null;
                runOnTableCell(lastCell, (ed) => ed.chain().focus().addRowAfter().run());
              }}
            >
              <Icon name="plus" size={11} />
            </button>
          </>
        )}

        {/* Compact, non-wrapping Feishu-style floating selection toolbar */}
        {editor &&
          selectionCtx &&
          (() => {
            const refreshBar = () => {
              window.requestAnimationFrame(() => {
                if (editor.isDestroyed || pointerSelectingRef.current.active || !selectionCtxRef.current) return;
                const next = buildRichSelection(editor);
                selectionCtxRef.current = next;
                setSelectionCtx(next);
              });
            };
            const applyHeading = (level: 1 | 2 | 3) => {
              if (editor.isActive('heading', { level })) {
                editor.chain().focus().clearNodes().setParagraph().run();
              } else if (
                editor.isActive('bulletList') ||
                editor.isActive('orderedList') ||
                editor.isActive('taskList') ||
                editor.isActive('blockquote')
              ) {
                // ListItem / TaskItem schema requires paragraph children; lift out via clearNodes first
                editor.chain().focus().clearNodes().setHeading({ level }).run();
              } else {
                editor.chain().focus().setHeading({ level }).run();
              }
              refreshBar();
            };
            const showBlockPicker = !selectionCtx.inTable;
            const blockLabel = showBlockPicker
              ? editor.isActive('heading', { level: 1 })
                ? 'H1'
                : editor.isActive('heading', { level: 2 })
                  ? 'H2'
                  : editor.isActive('heading', { level: 3 })
                    ? 'H3'
                    : editor.isActive('taskList')
                      ? t('blockTodoShort')
                      : editor.isActive('bulletList')
                        ? t('blockListShort')
                        : editor.isActive('orderedList')
                          ? t('blockOlShort')
                          : editor.isActive('blockquote')
                            ? t('blockQuoteShort')
                            : t('blockTextShort')
              : undefined;
            const blockOptions: SelectionBlockOption[] | undefined = showBlockPicker
              ? [
                  {
                    id: 'paragraph',
                    badge: 'T',
                    label: t('blockParagraph'),
                    active:
                      editor.isActive('paragraph') &&
                      !editor.isActive('bulletList') &&
                      !editor.isActive('orderedList') &&
                      !editor.isActive('taskList') &&
                      !editor.isActive('blockquote'),
                    onSelect: () => {
                      editor.chain().focus().clearNodes().setParagraph().run();
                      refreshBar();
                    },
                  },
                  {
                    id: 'h1',
                    badge: 'H1',
                    label: t('slashH1'),
                    active: editor.isActive('heading', { level: 1 }),
                    onSelect: () => applyHeading(1),
                  },
                  {
                    id: 'h2',
                    badge: 'H2',
                    label: t('slashH2'),
                    active: editor.isActive('heading', { level: 2 }),
                    onSelect: () => applyHeading(2),
                  },
                  {
                    id: 'h3',
                    badge: 'H3',
                    label: t('slashH3'),
                    active: editor.isActive('heading', { level: 3 }),
                    onSelect: () => applyHeading(3),
                  },
                  {
                    id: 'bulletList',
                    badge: '•',
                    label: t('slashList'),
                    active: editor.isActive('bulletList'),
                    onSelect: () => {
                      editor.chain().focus().toggleBulletList().run();
                      refreshBar();
                    },
                  },
                  {
                    id: 'orderedList',
                    badge: '1.',
                    label: t('slashOl'),
                    active: editor.isActive('orderedList'),
                    onSelect: () => {
                      editor.chain().focus().toggleOrderedList().run();
                      refreshBar();
                    },
                  },
                  {
                    id: 'taskList',
                    badge: '☑',
                    label: t('slashTodo'),
                    active: editor.isActive('taskList'),
                    onSelect: () => {
                      editor.chain().focus().toggleTaskList().run();
                      refreshBar();
                    },
                  },
                  {
                    id: 'blockquote',
                    badge: '❝',
                    label: t('slashQuote'),
                    active: editor.isActive('blockquote'),
                    onSelect: () => {
                      editor.chain().focus().toggleBlockquote().run();
                      refreshBar();
                    },
                  },
                ]
              : undefined;
            return (
              <NoteSelectionBar
                selectionKey={`${selectionCtx.fromPos}:${selectionCtx.toPos}`}
                text={selectionCtx.text}
                lines={selectionCtx.lines}
                bounds={selectionCtx.bounds}
                pointer={selectionCtx.pointer}
                activeMarks={{
                  bold: editor.isActive('bold'),
                  italic: editor.isActive('italic'),
                  strike: editor.isActive('strike'),
                  code: editor.isActive('code'),
                  highlight: editor.isActive('highlight'),
                  link: editor.isActive('link'),
                }}
                currentLinkHref={selectionCtx.linkHref}
                blockLabel={blockLabel}
                blockOptions={blockOptions}
                onAskAi={
                  onAskAiSelection
                    ? () =>
                        onAskAiSelection({
                          text: selectionCtx.text,
                          fromLine: selectionCtx.fromLine,
                          toLine: selectionCtx.toLine,
                        })
                    : undefined
                }
                onBold={() => {
                  editor.chain().focus().toggleBold().run();
                  refreshBar();
                }}
                onItalic={() => {
                  editor.chain().focus().toggleItalic().run();
                  refreshBar();
                }}
                onStrike={() => {
                  editor.chain().focus().toggleStrike().run();
                  refreshBar();
                }}
                onCode={() => {
                  editor.chain().focus().toggleCode().run();
                  refreshBar();
                }}
                onHighlight={() => {
                  editor.chain().focus().toggleMark('highlight').run();
                  refreshBar();
                }}
                onApplyLink={(href) => {
                  const { fromPos, toPos } = selectionCtx;
                  editor.chain().focus().setTextSelection({ from: fromPos, to: toPos }).setLink({ href }).run();
                  refreshBar();
                }}
                onUnlink={() => {
                  const { fromPos, toPos } = selectionCtx;
                  editor.chain().focus().setTextSelection({ from: fromPos, to: toPos }).unsetLink().run();
                  refreshBar();
                }}
                onCancelLinkEdit={() => {
                  const { fromPos, toPos } = selectionCtx;
                  editor.chain().focus().setTextSelection({ from: fromPos, to: toPos }).run();
                }}
                onWikilink={() => {
                  const { fromPos, toPos, text } = selectionCtx;
                  editor
                    .chain()
                    .focus()
                    .deleteRange({ from: fromPos, to: toPos })
                    .insertContent({ type: 'noteWikilink', attrs: { target: text, alias: null } })
                    .run();
                }}
                onExtract={
                  onExtractSelection
                    ? () => {
                        const { fromPos, toPos, text } = selectionCtx;
                        onExtractSelection(text, (rep) => {
                          const target = rep.replace(/^\[\[|\]\]$/g, '').trim() || text;
                          editor
                            .chain()
                            .focus()
                            .deleteRange({ from: fromPos, to: toPos })
                            .insertContent({ type: 'noteWikilink', attrs: { target, alias: null } })
                            .run();
                        });
                      }
                    : undefined
                }
                onClearFormat={() => {
                  editor.chain().focus().unsetAllMarks().run();
                  refreshBar();
                }}
                onDismiss={dismissSelectionBar}
              />
            );
          })()}

        <EditorContent editor={editor} className="nw-editor-host" />

        {/* Obsidian-style Wikilink Hover Preview & In-Place Edit Popover */}
        {wikiPreview && (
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
              if (!wikiPreview.editMode) handleHoverWikilink(null);
            }}
          >
            {wikiPreview.editMode ? (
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
                </div>
              </>
            )}
          </div>
        )}

        {/* Compact Single-Column Slash `/` Command Popover — ZERO scrollbar, ZERO clipping */}
        {menu && menu.kind === 'slash' && filteredSlash.length > 0 && (
          <div
            className={`nw-slash-pop ${menu.above ? 'is-above' : ''}`}
            style={{ left: menu.x, top: menu.y }}
            role="listbox"
            onMouseDown={(e) => e.preventDefault()}
          >
            {aiSlash.length > 0 && (
              <div className="nw-slash-sec">
                <div className="nw-slash-sec-hd">{t('slashSecAi')}</div>
                {aiSlash.map(renderSlashRow)}
              </div>
            )}
            {basicSlash.length > 0 && (
              <div className="nw-slash-sec">
                <div className="nw-slash-sec-hd">{t('slashSecBasic')}</div>
                {basicSlash.map(renderSlashRow)}
              </div>
            )}
            {mediaSlash.length > 0 && (
              <div className="nw-slash-sec">
                <div className="nw-slash-sec-hd">{t('slashSecMedia')}</div>
                {mediaSlash.map(renderSlashRow)}
              </div>
            )}
          </div>
        )}

        {/* Compact `[[` Wikilink Quick-Picker Popover */}
        {menu && menu.kind === 'wikilink' && filteredWiki.length > 0 && (
          <div
            className={`nw-slash-pop nw-wiki-pop ${menu.above ? 'is-above' : ''}`}
            style={{ left: menu.x, top: menu.y }}
            role="listbox"
            onMouseDown={(e) => e.preventDefault()}
          >
            {filteredWiki.map((n, idx) => (
              <button
                key={n.path}
                type="button"
                role="option"
                aria-selected={idx === menuIdx}
                className={`nw-slash-item ${idx === menuIdx ? 'sel' : ''}`}
                onMouseEnter={() => setMenuIdx(idx)}
                onClick={() => runWikiItem(n)}
              >
                <span className="cm-ac-badge tone-link">{BADGE_WIKI}</span>
                <span className="nw-slash-lbl">{n.title}</span>
                <span className="nw-slash-cmd">{n.folder || n.path}</span>
              </button>
            ))}
          </div>
        )}
      </div>
    </RichEditorCtx.Provider>
  );
});
