// True WYSIWYG rich block editor for Notes powered by Tiptap v3 / ProseMirror.
// Users edit headings, bold/italic/code, lists, checkboxes, tables, wikilinks, Mermaid diagrams,
// KaTeX math, and Excalidraw whiteboards directly without raw Markdown syntax popping up on click,
// while keeping clean Obsidian-compatible Markdown (.md) as the underlying disk format.

import {
  EditorContent,
  Extension,
  InputRule,
  Node,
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
import { getT, useLang } from '../../i18n';
import { loadKatex } from '../../math';
import { renderDiagram } from '../../mermaid';
import { loadNoteAssetUrl, notesCall, type NoteMeta } from '../../notes';
import { errorToast, toast } from '../../store';
import { isAppDark } from '../../theme';
import { Icon } from '../Icon';
import { markdownToTiptapDoc, tiptapDocToMarkdown, type MdNode } from './noteMarkdown';

const t = getT('notes');
const BADGE_H2 = 'H2';
const BADGE_WIKI = '[[';

export interface RichSelectionContext {
  text: string;
  fromLine: number;
  toLine: number;
  fromPos: number;
  toPos: number;
}

export interface RichNoteEditorHandle {
  focusStart: () => void;
  undo: () => void;
  redo: () => void;
  insertWhiteboard: (src: string, alt: string, range?: { from: number; to: number }) => void;
  jumpToHeadingIndex: (headingIndex: number) => void;
  replaceRangeWithWikilink: (from: number, to: number, target: string) => void;
}

interface RichEditorContextValue {
  notesSrc?: string;
  vaultId: string;
  notePath: string;
  assetRev: number;
  onOpenWikilink: (target: string) => void;
  onEditWhiteboard: (src: string) => void;
}

const RichEditorCtx = createContext<RichEditorContextValue>({
  vaultId: 'default',
  notePath: '',
  assetRev: 0,
  onOpenWikilink: () => {},
  onEditWhiteboard: () => {},
});

// ---------------------------------------------------------------------------
// Custom Atom NodeViews: Excalidraw Whiteboard, Vault Image, Mermaid, Math, Wikilink
// ---------------------------------------------------------------------------

function WhiteboardNodeView({ node, deleteNode, selected }: NodeViewProps) {
  useLang();
  const ctx = useContext(RichEditorCtx);
  const src = String(node.attrs.src ?? '');
  const alt = String(node.attrs.alt ?? '');
  const [url, setUrl] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    let alive = true;
    setFailed(false);
    if (!src || /^https?:\/\//i.test(src)) {
      setUrl(src || null);
      return;
    }
    void loadNoteAssetUrl(ctx.vaultId, src, ctx.notePath, ctx.notesSrc).then((u) => {
      if (!alive) return;
      if (u) setUrl(u);
      else setFailed(true);
    });
    return () => {
      alive = false;
    };
  }, [ctx.notesSrc, ctx.vaultId, ctx.notePath, src, ctx.assetRev]);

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
          <img className="cm-lp-img cm-lp-board-img" src={url} alt={alt || t('whiteboardAlt')} draggable={false} />
        ) : failed ? (
          <span className="cm-lp-img-missing">{`[whiteboard: ${src}]`}</span>
        ) : (
          <span className="cm-lp-img-loading">{t('whiteboardLoading')}</span>
        )}
        <div className="nw-card-acts" onClick={(e) => e.stopPropagation()}>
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
  const [url, setUrl] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    let alive = true;
    setFailed(false);
    if (!src) return;
    if (/^https?:\/\//i.test(src)) {
      setUrl(src);
      return;
    }
    void loadNoteAssetUrl(ctx.vaultId, src, ctx.notePath, ctx.notesSrc).then((u) => {
      if (!alive) return;
      if (u) setUrl(u);
      else setFailed(true);
    });
    return () => {
      alive = false;
    };
  }, [ctx.notesSrc, ctx.vaultId, ctx.notePath, src, ctx.assetRev]);

  return (
    <NodeViewWrapper className={`nw-block-wrap ${selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div className="nw-img-card">
        {url ? (
          <img className="cm-lp-img" src={url} alt={alt} draggable={false} />
        ) : failed ? (
          <span className="cm-lp-img-missing">{`[img: ${src}]`}</span>
        ) : (
          <span className="cm-lp-img-loading">{alt || src}</span>
        )}
        <div className="nw-card-acts">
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

function MermaidNodeView({ node, updateAttributes, deleteNode, selected }: NodeViewProps) {
  useLang();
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
    void renderDiagram(trimmed, isAppDark(), 'Inter, sans-serif', 13)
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
  }, [code]);

  return (
    <NodeViewWrapper className={`nw-block-wrap ${selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div className="nw-mermaid-card cm-lp-diagram">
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
        <div className="nw-card-acts">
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

function MathNodeView({ node, updateAttributes, deleteNode, selected }: NodeViewProps) {
  useLang();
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

  return (
    <NodeViewWrapper className={`nw-block-wrap ${selected ? 'is-selected' : ''}`} contentEditable={false}>
      <div className="nw-math-card cm-lp-math">
        <div
          className="nw-math-stage"
          onClick={() => setEditing(true)}
          title={t('editSource')}
          dangerouslySetInnerHTML={{ __html: html || `<span class="muted small">${t('mathPlaceholder')}</span>` }}
        />
        <div className="nw-card-acts">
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
            <input
              type="text"
              className="nw-inline-input mono"
              value={tex}
              placeholder={t('mathPlaceholder')}
              autoFocus
              onChange={(e) => updateAttributes({ tex: e.target.value })}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === 'Escape') {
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

function WikilinkNodeView({ node }: NodeViewProps) {
  const ctx = useContext(RichEditorCtx);
  const target = String(node.attrs.target ?? '');
  const alias = String(node.attrs.alias ?? '');
  const label = alias || target;

  return (
    <NodeViewWrapper
      as="span"
      className="cm-lp-wikilink nw-wikilink"
      data-wikilink={target}
      contentEditable={false}
      onClick={(e: React.MouseEvent) => {
        e.preventDefault();
        e.stopPropagation();
        if (target) ctx.onOpenWikilink(target);
      }}
    >
      {label}
    </NodeViewWrapper>
  );
}

// ---------------------------------------------------------------------------
// Custom Tiptap Nodes & Plugins
// ---------------------------------------------------------------------------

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

const tagPluginKey = new PluginKey('noteTagHighlight');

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
  onOpenWikilink: (target: string) => void;
  onOpenWhiteboard: (req: { editSrc?: string; insertRange?: { from: number; to: number } }) => void;
  onAskAi?: () => void;
  onAskAiSelection?: (sel: { text: string; fromLine: number; toLine: number }) => void;
  onExtractSelection?: (selectedText: string, replaceWith: (replacement: string) => void) => void;
  onHistoryChange?: (state: { canUndo: boolean; canRedo: boolean }) => void;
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
  },
  ref,
) {
  const lang = useLang();
  const externalSyncRef = useRef(false);
  const lastEmittedBodyRef = useRef<string | null>(null);

  const [menu, setMenu] = useState<FloatingMenuState | null>(null);
  const [menuIdx, setMenuIdx] = useState(0);
  const [selectionCtx, setSelectionCtx] = useState<RichSelectionContext | null>(null);
  const [inTable, setInTable] = useState(false);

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
  };

  const slashItems = useMemo<SlashCmdItem[]>(() => {
    void lang;
    return [
      ...(onAskAi
        ? [
            {
              id: 'ai',
              section: 'ai' as const,
              badge: '✦',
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
      { id: 'todo', section: 'basic', badge: '☑', label: t('slashTodo'), cmd: '/todo', kw: 'todo task check checkbox' },
      { id: 'list', section: 'basic', badge: '•', label: t('slashList'), cmd: '/list', kw: 'list bullet ul' },
      { id: 'quote', section: 'basic', badge: '❝', label: t('slashQuote'), cmd: '/quote', kw: 'quote blockquote callout' },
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
        id: 'mermaid',
        section: 'media',
        badge: '◇',
        badgeTone: 'diag',
        label: t('slashMermaid'),
        cmd: '/mermaid',
        kw: 'mermaid flowchart diagram graph draw chart',
      },
      {
        id: 'sequence',
        section: 'media',
        badge: '⇄',
        badgeTone: 'diag',
        label: t('slashSequence'),
        cmd: '/sequence',
        kw: 'sequence mermaid diagram interaction api',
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

  const menuStateRef = useRef({ menu, menuIdx, filteredSlash, filteredWiki });
  menuStateRef.current = { menu, menuIdx, filteredSlash, filteredWiki };

  const initialContent = useMemo(() => markdownToTiptapDoc(body), []); // eslint-disable-line react-hooks/exhaustive-deps
  const lastSyncedMdRef = useRef<string>(tiptapDocToMarkdown(initialContent));

  const runSlashItemRef = useRef<(item: SlashCmdItem) => void>(() => {});
  const runWikiItemRef = useRef<(note: NoteMeta) => void>(() => {});

  const editor = useEditor({
    extensions: [
      StarterKit.configure({
        heading: { levels: [1, 2, 3, 4, 5, 6] },
        link: {
          openOnClick: false,
          HTMLAttributes: { rel: 'noopener noreferrer', target: '_blank' },
        },
      }),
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
                      notePath: originPath,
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
        const st = menuStateRef.current;
        if (!st.menu) return false;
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
      },
    },
    onUpdate({ editor: ed }) {
      callbacksRef.current.onHistoryChange?.({
        canUndo: ed.can().undo(),
        canRedo: ed.can().redo(),
      });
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
      setInTable(ed.isActive('table'));

      const { from, to, empty } = ed.state.selection;
      if (!empty && !ed.isActive('codeBlock')) {
        const text = ed.state.doc.textBetween(from, to, '\n').trim();
        if (text.length >= 2) {
          const beforeText = ed.state.doc.textBetween(0, from, '\n');
          const fromLine = beforeText.split('\n').length + callbacksRef.current.prefixLines;
          const toLine = fromLine + text.split('\n').length - 1;
          setSelectionCtx({ text, fromLine, toLine, fromPos: from, toPos: to });
          setMenu(null);
          return;
        }
      }
      setSelectionCtx(null);

      // Detect `/` slash menu or `[[` wikilink menu at collapsed caret inside non-code textblock
      if (empty && !ed.isActive('codeBlock')) {
        const $pos = ed.state.selection.$from;
        const parentText = $pos.parent.textBetween(0, $pos.parentOffset, '\uFFFC', '\uFFFC');
        const slashMatch = /(?:^|\s)\/([a-zA-Z0-9_-]*)$/.exec(parentText);
        if (slashMatch) {
          const triggerOffset = slashMatch.index + (slashMatch[0].startsWith('/') ? 0 : 1);
          const absFrom = $pos.start() + triggerOffset;
          const coords = ed.view.coordsAtPos(from);
          const popHeight = 468;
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
    onBlur() {
      window.setTimeout(() => {
        if (!document.activeElement?.closest('.nw-slash-pop, .note-selection-bar')) {
          setMenu(null);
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
      if (item.id === 'draw') {
        editor.chain().focus().deleteRange({ from, to }).run();
        callbacksRef.current.onOpenWhiteboard({ insertRange: { from, to: from } });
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
        case 'sequence':
          chain
            .insertContent([
              {
                type: 'noteMermaid',
                attrs: {
                  code: 'sequenceDiagram\n  participant U as User\n  participant S as Service\n  U->>S: Request\n  S-->>U: Response',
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
    } finally {
      externalSyncRef.current = false;
    }
    callbacksRef.current.onHistoryChange?.({
      canUndo: editor.can().undo(),
      canRedo: editor.can().redo(),
    });
  }, [editor, body]);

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
    }),
    [editor],
  );

  const ctxVal = useMemo<RichEditorContextValue>(
    () => ({
      notesSrc: src,
      vaultId,
      notePath,
      assetRev,
      onOpenWikilink,
      onEditWhiteboard: (wbSrc: string) => onOpenWhiteboard({ editSrc: wbSrc }),
    }),
    [src, vaultId, notePath, assetRev, onOpenWikilink, onOpenWhiteboard],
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
      <div className="nw-editor-root">
        {/* Contextual Table Mini-Toolbar */}
        {editor && inTable && (
          <div className="nw-table-bar" onMouseDown={(e) => e.preventDefault()}>
            <button type="button" className="nw-tbl-btn" onClick={() => editor.chain().focus().addRowAfter().run()}>
              {t('tableAddRow')}
            </button>
            <button type="button" className="nw-tbl-btn" onClick={() => editor.chain().focus().addColumnAfter().run()}>
              {t('tableAddCol')}
            </button>
            <button type="button" className="nw-tbl-btn" onClick={() => editor.chain().focus().deleteRow().run()}>
              {t('tableDelRow')}
            </button>
            <button type="button" className="nw-tbl-btn" onClick={() => editor.chain().focus().deleteColumn().run()}>
              {t('tableDelCol')}
            </button>
            <span className="nsb-sep" />
            <button
              type="button"
              className="nw-tbl-btn danger"
              onClick={() => editor.chain().focus().deleteTable().run()}
            >
              {t('tableDel')}
            </button>
          </div>
        )}

        {/* Floating Selection Bubble Formatting + AI Bar */}
        {editor && selectionCtx && (
          <div className="note-selection-bar" onMouseDown={(e) => e.preventDefault()}>
            {onAskAiSelection && (
              <button
                type="button"
                className="nsb-btn nsb-ai"
                onClick={() => {
                  onAskAiSelection({
                    text: selectionCtx.text,
                    fromLine: selectionCtx.fromLine,
                    toLine: selectionCtx.toLine,
                  });
                  setSelectionCtx(null);
                }}
              >
                <Icon name="spark" size={12} />
                <span>{t('aiRewriteSelection')}</span>
              </button>
            )}
            <span className="nsb-sep" />
            <button
              type="button"
              className={`nsb-btn ${editor.isActive('bold') ? 'active' : ''}`}
              title={t('fmtBold')}
              onClick={() => editor.chain().focus().toggleBold().run()}
            >
              <strong>B</strong>
            </button>
            <button
              type="button"
              className={`nsb-btn ${editor.isActive('italic') ? 'active' : ''}`}
              title={t('fmtItalic')}
              onClick={() => editor.chain().focus().toggleItalic().run()}
            >
              <em>I</em>
            </button>
            <button
              type="button"
              className={`nsb-btn ${editor.isActive('strike') ? 'active' : ''}`}
              title={t('fmtStrike')}
              onClick={() => editor.chain().focus().toggleStrike().run()}
            >
              <s>S</s>
            </button>
            <button
              type="button"
              className={`nsb-btn ${editor.isActive('code') ? 'active' : ''}`}
              title={t('fmtCode')}
              onClick={() => editor.chain().focus().toggleCode().run()}
            >
              <Icon name="code" size={13} />
            </button>
            <button
              type="button"
              className={`nsb-btn ${editor.isActive('heading', { level: 2 }) ? 'active' : ''}`}
              title={t('slashH2')}
              onClick={() => editor.chain().focus().toggleHeading({ level: 2 }).run()}
            >
              <span style={{ fontSize: 11, fontWeight: 700 }}>{BADGE_H2}</span>
            </button>
            <button
              type="button"
              className="nsb-btn"
              title={t('fmtWikilink')}
              onClick={() => {
                const { fromPos, toPos, text } = selectionCtx;
                editor
                  .chain()
                  .focus()
                  .deleteRange({ from: fromPos, to: toPos })
                  .insertContent({ type: 'noteWikilink', attrs: { target: text, alias: null } })
                  .run();
                setSelectionCtx(null);
              }}
            >
              <Icon name="link" size={12} />
            </button>
            {onExtractSelection && (
              <>
                <span className="nsb-sep" />
                <button
                  type="button"
                  className="nsb-btn"
                  onClick={() => {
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
                    setSelectionCtx(null);
                  }}
                >
                  <span>{t('extractToNote')}</span>
                </button>
              </>
            )}
          </div>
        )}

        <EditorContent editor={editor} className="nw-editor-host" />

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
