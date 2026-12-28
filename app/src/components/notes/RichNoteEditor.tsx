// True WYSIWYG rich block editor for Notes powered by Tiptap v3 / ProseMirror.
// Users edit headings, bold/italic/code, lists, checkboxes, tables, wikilinks, Mermaid diagrams,
// KaTeX math, and Excalidraw whiteboards directly without raw Markdown syntax popping up on click,
// while keeping clean Obsidian-compatible Markdown (.md) as the underlying disk format.

import type { Editor as TiptapEditor, JSONContent } from '@tiptap/core';
import { isImeComposing } from '../../keyboard';
import { EditorContent, useEditor } from '@tiptap/react';
import { TaskItem, TaskList } from '@tiptap/extension-list';
import { TableKit } from '@tiptap/extension-table';
import { Placeholder } from '@tiptap/extensions';
import StarterKit from '@tiptap/starter-kit';
import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from 'react';
import { writeClipboard } from '../../clipboard';
import { getT, useLang } from '../../i18n';
import {
  notesCall,
  type BlockSearchHit,
  type NoteAnchorsResult,
} from '../../notes';
import { errorToast, toast } from '../../store';
import { Icon } from '../Icon';
import { openMenu, type MenuItem } from '../Overlay';
import {
  SELECTION_BAR_REVEAL_DELAY_MS,
  computeClickCount,
  getSelectionBounds,
  inferSelectionDirection,
  readDomSelectionLines,
  shouldTriggerPointerSelection,
  type LastPointerDown,
  type RectBox,
  type SelectionPointerHint,
} from './noteSelection';
import { subscribeCodeHighlight } from './noteCodeHighlight';
import { isDraftNotePath } from './noteDrafts';
import { resolveNoteMetaByTarget } from './noteLinks';
import {
  classifyEmbedSyntaxTarget,
  markdownToTiptapDoc,
  tiptapDocToMarkdown,
  type MdNode,
} from './noteMarkdown';
import { NOTE_DRAG_MIME } from './workspace/workspaceState';
import {
  EMPTY_FIND_STATE,
  computeNoteReplacement,
  pickNearestMatchIndex,
  type NoteFindQuery,
  type NoteFindState,
} from './noteSearch';
import {
  NoteCalloutNode,
  NoteCodeBlock,
  NoteEmbedNode,
  NoteHighlight,
  NoteImageNode,
  NoteMathNode,
  NoteMediaEmbedNode,
  NoteMermaidNode,
  NoteQueryNode,
  NoteWhiteboardNode,
  NoteWikilinkNode,
} from './rich/extensions';
import {
  NoteCodeHighlight,
  NoteFindHighlight,
  NoteJumpFlash,
  NoteSourceLineAttrs,
  NoteTagHighlight,
  codeHighlightPluginKey,
  findPluginKey,
  jumpFlashPluginKey,
  scrollActiveFindIntoView,
  summarizeFindPlugin,
  type FindPluginAction,
  type FindPluginState,
  type JumpFlashAction,
} from './rich/prosemirrorPlugins';
import { RichSelectionBar } from './rich/selectionBar';
import { FloatingCommandPopovers, buildSlashItems, executeSlashCommand } from './rich/slashMenu';
import {
  TableHoverOverlays,
  measureTableHoverBox,
  openTableCellContextMenu,
  openTableColMenuForCell,
  openTableRowMenuForCell,
} from './rich/tableHover';
import {
  BADGE_WIKI,
  EMPTY_POS_SET,
  RichEditorCtx,
  type FloatingMenuState,
  type RichEditorContextValue,
  type RichNoteEditorHandle,
  type RichNoteEditorProps,
  type RichSelectionContext,
  type SlashCmdItem,
  type TableHoverState,
  type WikiCompletionOption,
} from './rich/types';
import { WikilinkPreviewPopover, useWikilinkPreview } from './rich/wikilinkPreview';

export type {
  CalloutKind,
  RichNoteEditorHandle,
  RichNoteEditorProps,
  RichSelectionContext,
} from './rich/types';

const t = getT('notes');

const isLiveEditor = (ed: TiptapEditor | null): ed is TiptapEditor => Boolean(ed && !ed.isDestroyed);

function insertBlockAtomSafely(
  view: TiptapEditor['view'],
  pos: number,
  node: Parameters<TiptapEditor['state']['tr']['insert']>[1],
  useSelection = false,
) {
  if (view.isDestroyed) return;
  const { state } = view;
  const clamped = Math.max(0, Math.min(pos, state.doc.content.size));
  const $pos = state.doc.resolve(clamped);
  let escapeAfter: number | null = null;
  for (let d = $pos.depth; d > 0; d--) {
    const name = $pos.node(d).type.name;
    if (name === 'codeBlock' || name === 'heading' || name === 'table') {
      escapeAfter = $pos.after(d);
      break;
    }
  }
  if (escapeAfter !== null) {
    view.dispatch(state.tr.insert(Math.min(escapeAfter, state.doc.content.size), node));
  } else if (useSelection) {
    view.dispatch(state.tr.replaceSelectionWith(node as never));
  } else {
    const target = $pos.depth >= 1 ? $pos.after(1) : clamped;
    view.dispatch(state.tr.insert(Math.min(target, state.doc.content.size), node));
  }
}

export const RichNoteEditor = forwardRef<RichNoteEditorHandle, RichNoteEditorProps>(function RichNoteEditor(
  {
    src,
    vaultId,
    notePath,
    body,
    prefixLines,
    readOnly = false,
    allNotes,
    assetRev,
    onChangeBody,
    onToggleReadCheck,
    onOpenWikilink,
    onOpenNoteAtLine,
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
  const readOnlyRef = useRef(readOnly);
  readOnlyRef.current = readOnly;
  const lastReadCheckboxIdxRef = useRef<number | null>(null);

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
  const {
    wikiPreview,
    setWikiPreview,
    wikiEditTarget,
    setWikiEditTarget,
    wikiEditAlias,
    setWikiEditAlias,
    wikiCloseTimerRef,
    handleHoverWikilink,
  } = useWikilinkPreview({ allNotes, src, vaultId, currentNotePath: notePath });
  const [cardFind, setCardFind] = useState<{ hits: ReadonlySet<number>; active: number | null }>({
    hits: EMPTY_POS_SET,
    active: null,
  });

  const callbacksRef = useRef({
    src,
    vaultId,
    notePath,
    allNotes,
    prefixLines,
    onChangeBody,
    onToggleReadCheck,
    onOpenWikilink,
    onOpenNoteAtLine,
    onOpenWhiteboard,
    onAskAi,
    onHistoryChange,
    onFindStateChange,
  });
  callbacksRef.current = {
    src,
    vaultId,
    notePath,
    allNotes,
    prefixLines,
    onChangeBody,
    onToggleReadCheck,
    onOpenWikilink,
    onOpenNoteAtLine,
    onOpenWhiteboard,
    onAskAi,
    onHistoryChange,
    onFindStateChange,
  };

  const slashItems = useMemo<SlashCmdItem[]>(() => {
    void lang;
    return buildSlashItems(onAskAi);
  }, [lang, onAskAi]);

  const filteredSlash = useMemo(() => {
    if (!menu || menu.kind !== 'slash') return [];
    const q = menu.query.trim().toLowerCase();
    if (!q) return slashItems;
    return slashItems.filter(
      (it) => it.cmd.includes(q) || it.kw.includes(q) || it.label.toLowerCase().includes(q),
    );
  }, [menu, slashItems]);

  const [cascadeAnchors, setCascadeAnchors] = useState<{
    key: string;
    pageTarget: string;
    data: NoteAnchorsResult;
  } | null>(null);
  const [globalBlockHits, setGlobalBlockHits] = useState<BlockSearchHit[]>([]);
  const jumpFlashTimerRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (jumpFlashTimerRef.current !== null) window.clearTimeout(jumpFlashTimerRef.current);
    },
    [],
  );

  // Fetch cascade `#heading` / `^block` anchors or `^^` vault-wide blocks dynamically when `[[` menu is active
  useEffect(() => {
    if (!menu || menu.kind !== 'wikilink') {
      setCascadeAnchors(null);
      setGlobalBlockHits([]);
      return;
    }
    const rawQ = menu.query;
    let alive = true;
    if (rawQ.startsWith('^^')) {
      setCascadeAnchors(null);
      const q = rawQ.slice(2).trim();
      const timer = window.setTimeout(() => {
        void notesCall<{ hits: BlockSearchHit[] }>('notes.searchBlocks', { vaultId, query: q, limit: 12 }, src)
          .then((res) => {
            if (alive) setGlobalBlockHits(res.hits ?? []);
          })
          .catch(() => {
            if (alive) setGlobalBlockHits([]);
          });
      }, 90);
      return () => {
        alive = false;
        window.clearTimeout(timer);
      };
    }

    const hashIdx = rawQ.indexOf('#');
    if (hashIdx < 0) {
      setCascadeAnchors(null);
      setGlobalBlockHits([]);
      return;
    }
    const pagePart = rawQ.slice(0, hashIdx).trim();
    const resolvedMeta = pagePart ? resolveNoteMetaByTarget(pagePart, allNotes) : null;
    const targetPath = pagePart ? resolvedMeta?.path ?? null : isDraftNotePath(notePath) ? null : notePath;
    if (!targetPath) {
      setCascadeAnchors(null);
      return;
    }
    const cacheKey = `${src ?? ''}::${vaultId}::${targetPath}`;
    if (cascadeAnchors?.key === cacheKey && cascadeAnchors.pageTarget === pagePart) return;
    setCascadeAnchors(null);
    void notesCall<NoteAnchorsResult>('notes.anchors', { vaultId, path: targetPath }, src)
      .then((res) => {
        if (alive) setCascadeAnchors({ key: cacheKey, pageTarget: pagePart, data: res });
      })
      .catch(() => {
        if (alive) setCascadeAnchors(null);
      });
    return () => {
      alive = false;
    };
  }, [menu, vaultId, src, notePath, allNotes, cascadeAnchors?.key, cascadeAnchors?.pageTarget]);

  const filteredWiki = useMemo<WikiCompletionOption[]>(() => {
    if (!menu || menu.kind !== 'wikilink') return [];
    const rawQ = menu.query;

    // 1. Vault-wide block search `[[^^query`
    if (rawQ.startsWith('^^')) {
      return globalBlockHits.slice(0, 10).map((h) => ({
        key: `gb:${h.path}:${h.blockId}`,
        badge: `^${h.blockId}`,
        badgeTone: 'block',
        label: h.preview || h.title,
        hint: h.title,
        target: `${h.title}#^${h.blockId}`,
        alias: null,
      }));
    }

    // 2. Cascade `#heading` or `#^block` completion
    const hashIdx = rawQ.indexOf('#');
    if (hashIdx >= 0) {
      const pagePart = rawQ.slice(0, hashIdx).trim();
      if (!cascadeAnchors || cascadeAnchors.pageTarget !== pagePart) return [];
      const frag = rawQ.slice(hashIdx + 1);
      const prefix = pagePart ? `${pagePart}#` : '#';
      if (frag.startsWith('^')) {
        const bq = frag.slice(1).trim().toLowerCase();
        return cascadeAnchors.data.candidates
          .filter(
            (c) =>
              !bq ||
              (c.blockId && c.blockId.toLowerCase().includes(bq)) ||
              c.preview.toLowerCase().includes(bq),
          )
          .slice(0, 10)
          .map((c) =>
            c.blockId
              ? {
                  key: `blk:${c.line}:${c.blockId}`,
                  badge: `^${c.blockId}`,
                  badgeTone: 'block',
                  label: c.preview,
                  hint: `L${c.line}`,
                  target: `${prefix}^${c.blockId}`,
                  alias: null,
                }
              : {
                  key: `cand:${c.line}`,
                  badge: '+^',
                  badgeTone: 'block',
                  label: c.preview,
                  hint: `L${c.line}`,
                  target: prefix,
                  alias: null,
                  ensureBlock: {
                    path: cascadeAnchors.data.path,
                    line: c.line,
                    pageTarget: pagePart,
                  },
                },
          );
      }
      const hq = frag.trim().toLowerCase();
      return cascadeAnchors.data.headings
        .filter((h) => !hq || h.text.toLowerCase().includes(hq))
        .slice(0, 10)
        .map((h) => ({
          key: `hd:${h.line}:${h.text}`,
          badge: `H${h.level}`,
          badgeTone: 'link',
          label: h.text,
          hint: `L${h.line}`,
          target: `${prefix}${h.text}`,
          alias: null,
        }));
    }

    // 3. Standard note + alias completion
    const q = rawQ.trim().toLowerCase();
    const out: WikiCompletionOption[] = [];
    for (const n of allNotes) {
      if (n.inTrash) continue;
      const titleHit = !q || n.title.toLowerCase().includes(q) || n.path.toLowerCase().includes(q);
      const aliasHit = q
        ? (n.aliases ?? []).find((a) => a.toLowerCase().includes(q))
        : undefined;
      if (!titleHit && !aliasHit) continue;
      if (!titleHit && aliasHit) {
        out.push({
          key: `alias:${n.path}:${aliasHit}`,
          badge: 'alias',
          badgeTone: 'alias',
          label: `${aliasHit} → ${n.title}`,
          hint: n.folder || n.path,
          target: n.title,
          alias: aliasHit,
        });
      } else {
        out.push({
          key: `note:${n.path}`,
          badge: BADGE_WIKI,
          badgeTone: 'link',
          label: n.title,
          hint: n.folder || n.path,
          target: n.title,
          alias: null,
        });
      }
      if (out.length >= 10) break;
    }
    return out;
  }, [menu, allNotes, cascadeAnchors, globalBlockHits]);

  const lastFindPluginRef = useRef<FindPluginState | undefined>(undefined);
  const syncFindStateFromEditor = useCallback((ed: { state: Parameters<typeof findPluginKey.getState>[0] }) => {
    const st = findPluginKey.getState(ed.state);
    if (st === lastFindPluginRef.current) return summarizeFindPlugin(st, readOnlyRef.current);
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
    const summary = summarizeFindPlugin(st, readOnlyRef.current);
    callbacksRef.current.onFindStateChange?.(summary);
    return summary;
  }, []);

  const menuStateRef = useRef({ menu, menuIdx, filteredSlash, filteredWiki });
  menuStateRef.current = { menu, menuIdx, filteredSlash, filteredWiki };

  const initialContent = useMemo(() => markdownToTiptapDoc(body, prefixLines), []); // eslint-disable-line react-hooks/exhaustive-deps
  const lastSyncedMdRef = useRef<string>(tiptapDocToMarkdown(initialContent));
  // Track the exact raw `body` string already represented by the Tiptap document so initial mount
  // does not trigger a redundant `setContent` when raw Markdown has non-canonical blank lines.
  const lastSyncedBodyInputRef = useRef<string>(body);
  // Queue initial focus / heading-jump calls and find queries that fire while `immediatelyRender: false` initializes the editor.
  const pendingInitActionRef = useRef<((ed: TiptapEditor) => void) | null>(null);
  const pendingFindRef = useRef<{ query: NoteFindQuery | null; opts?: { jump?: boolean } } | null>(null);

  const runSlashItemRef = useRef<(item: SlashCmdItem) => void>(() => {});
  const runWikiItemRef = useRef<(item: WikiCompletionOption) => void>(() => {});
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
    // Prevent Tiptap v3's 1ms constructor `scheduleDestroy()` from destroying the editor before
    // React 19 `<Suspense>` / `React.lazy` passive effects flush (which leaves `commandManager === null`).
    immediatelyRender: false,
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
      TaskItem.configure({
        nested: true,
        onReadOnlyChecked(_node, checked) {
          const idx = lastReadCheckboxIdxRef.current;
          lastReadCheckboxIdxRef.current = null;
          if (idx === null || !callbacksRef.current.onToggleReadCheck) return false;
          return callbacksRef.current.onToggleReadCheck(idx, checked);
        },
      }),
      TableKit.configure({
        table: { resizable: false },
      }),
      Placeholder.configure({
        placeholder: () => t('editorPlaceholder'),
      }),
      NoteWhiteboardNode,
      NoteImageNode,
      NoteEmbedNode,
      NoteMediaEmbedNode,
      NoteMermaidNode,
      NoteMathNode,
      NoteQueryNode,
      NoteWikilinkNode,
      NoteSourceLineAttrs,
      NoteJumpFlash,
      NoteTagHighlight,
      NoteFindHighlight,
    ],
    editable: !readOnly,
    content: initialContent,
    editorProps: {
      attributes: {
        class: 'nw-prosemirror',
      },
      handlePaste(view, event) {
        if (readOnlyRef.current) return false;
        const cbData = event.clipboardData;
        if (!cbData) return false;

        // 1. Pasting an http(s):// URL onto non-empty selected text converts it cleanly into `[selected text](url)`
        const { from, to, empty } = view.state.selection;
        const pastedText = cbData.getData('text/plain')?.trim() ?? '';
        if (!empty && /^https?:\/\/[^\s<>]+$/i.test(pastedText)) {
          const linkMark = view.state.schema.marks.link;
          if (linkMark) {
            event.preventDefault();
            const tr = view.state.tr.addMark(
              from,
              to,
              linkMark.create({ href: pastedText, target: '_blank', rel: 'noopener noreferrer' }),
            );
            view.dispatch(tr);
            return true;
          }
        }

        // 2. Pasting image / SVG / PDF / audio / video files uploads into vault attachment folder
        const items = cbData.items;
        if (!items) return false;
        const supportedPaste = (f: File) =>
          f.type.startsWith('image/') ||
          f.type === 'application/pdf' ||
          f.type.startsWith('audio/') ||
          f.type.startsWith('video/') ||
          /\.(?:png|jpe?g|gif|webp|svg|pdf|mp3|wav|m4a|ogg|flac|mp4|webm|mov)$/i.test(f.name);
        for (const it of items) {
          if (it.kind === 'file') {
            const file = it.getAsFile();
            if (file && supportedPaste(file)) {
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
                  const up = await notesCall<{ relPath: string; markdown: string; kind?: string }>(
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
                    view.isDestroyed ||
                    readOnlyRef.current ||
                    callbacksRef.current.src !== originSrc ||
                    callbacksRef.current.vaultId !== originVault ||
                    callbacksRef.current.notePath !== originPath
                  ) {
                    return;
                  }
                  const isMedia = up.kind && up.kind !== 'image';
                  const node = isMedia
                    ? view.state.schema.nodes.noteMediaEmbed?.create({ target: up.relPath, alias: null })
                    : view.state.schema.nodes.noteImage?.create({
                        src: up.relPath,
                        alt: file.name || 'image',
                        wiki: false,
                      });
                  if (node) {
                    insertBlockAtomSafely(view, view.state.selection.to, node, true);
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
      handleDrop(view, event, _slice, moved) {
        if (readOnlyRef.current || moved) return false;
        const dt = event.dataTransfer;
        if (!dt) return false;

        // 1. Drag note from Explorer tree into editor -> `[[Title]]` (or `![[Title]]` when Alt held)
        const noteRelPath = dt.getData(NOTE_DRAG_MIME);
        if (noteRelPath) {
          event.preventDefault();
          const coords = view.posAtCoords({ left: event.clientX, top: event.clientY });
          const insertPos = coords?.pos ?? view.state.selection.to;
          const match = callbacksRef.current.allNotes.find((n) => n.path === noteRelPath);
          const target = match?.title || noteRelPath.replace(/\.(md|ipynb|html?)$/i, '');
          if (event.altKey) {
            const embType = view.state.schema.nodes.noteEmbed;
            if (embType) {
              insertBlockAtomSafely(view, insertPos, embType.create({ target, alias: null }), false);
              view.focus();
            }
          } else {
            const wikiType = view.state.schema.nodes.noteWikilink;
            if (wikiType) {
              const tr = view.state.tr.insert(insertPos, [
                wikiType.create({ target, alias: null }),
                view.state.schema.text(' '),
              ]);
              view.dispatch(tr);
              view.focus();
            }
          }
          return true;
        }

        // 2. Drag OS media file (image / SVG / PDF / audio / video) into editor -> upload & insert embed
        if (dt.files && dt.files.length > 0) {
          const supported = Array.from(dt.files).filter((f) =>
            /\.(?:png|jpe?g|gif|webp|svg|pdf|mp3|wav|m4a|ogg|flac|mp4|webm|mov)$/i.test(f.name) ||
            f.type.startsWith('image/') ||
            f.type === 'application/pdf' ||
            f.type.startsWith('audio/') ||
            f.type.startsWith('video/'),
          );
          if (supported.length > 0) {
            event.preventDefault();
            const coords = view.posAtCoords({ left: event.clientX, top: event.clientY });
            const dropPos = coords?.pos ?? view.state.selection.to;
            const originSrc = callbacksRef.current.src;
            const originVault = callbacksRef.current.vaultId;
            const originPath = callbacksRef.current.notePath;
            for (const file of supported.slice(0, 5)) {
              const reader = new FileReader();
              reader.onload = async () => {
                const res = typeof reader.result === 'string' ? reader.result : '';
                const comma = res.indexOf(',');
                if (comma < 0) return;
                const b64 = res.slice(comma + 1);
                try {
                  const up = await notesCall<{ relPath: string; kind?: string }>(
                    'notes.uploadAsset',
                    {
                      vaultId: originVault,
                      notePath: isDraftNotePath(originPath) ? undefined : originPath,
                      filename: file.name,
                      dataBase64: b64,
                      mimeType: file.type || 'application/octet-stream',
                    },
                    originSrc,
                  );
                  if (
                    view.isDestroyed ||
                    readOnlyRef.current ||
                    callbacksRef.current.src !== originSrc ||
                    callbacksRef.current.vaultId !== originVault ||
                    callbacksRef.current.notePath !== originPath
                  ) {
                    return;
                  }
                  const isMedia = up.kind && up.kind !== 'image';
                  const node = isMedia
                    ? view.state.schema.nodes.noteMediaEmbed?.create({ target: up.relPath, alias: null })
                    : view.state.schema.nodes.noteImage?.create({
                        src: up.relPath,
                        alt: file.name,
                        wiki: true,
                      });
                  if (node) {
                    insertBlockAtomSafely(view, dropPos, node, false);
                    toast(t('imageUploaded'));
                  }
                } catch (e) {
                  errorToast(e);
                }
              };
              reader.readAsDataURL(file);
            }
            return true;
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
      lastSyncedBodyInputRef.current = md;
      callbacksRef.current.onChangeBody(md);
    },
    onSelectionUpdate({ editor: ed }) {
      if (readOnlyRef.current) return;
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
        const wikiMatch = /(!?)\[\[([^\]]*)$/.exec(parentText);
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
            query: wikiMatch[2] ?? '',
            x,
            y: above ? coords.top - 6 : coords.bottom + 6,
            above,
            isEmbed: Boolean(wikiMatch[1]),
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
        if (ed.isDestroyed || ed.isFocused) return;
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
      if (!isLiveEditor(editor) || !menu) return;
      const { from, to } = menu;
      setMenu(null);
      executeSlashCommand(editor, from, to, item, callbacksRef.current);
    },
    [editor, menu],
  );
  runSlashItemRef.current = runSlashItem;

  const runWikiItem = useCallback(
    (item: WikiCompletionOption) => {
      if (!isLiveEditor(editor) || !menu) return;
      const { from, to, isEmbed } = menu;
      const capturedTrigger = editor.state.doc.textBetween(from, to, '\uFFFC', '\uFFFC');
      setMenu(null);

      const buildInsertedNodes = (target: string, alias: string | null) => {
        if (!isEmbed) {
          return [
            { type: 'noteWikilink', attrs: { target, alias } },
            { type: 'text', text: ' ' },
          ];
        }
        const kind = classifyEmbedSyntaxTarget(target);
        if (kind === 'image' || kind === 'whiteboard') {
          return [{ type: kind === 'whiteboard' ? 'noteWhiteboard' : 'noteImage', attrs: { src: target, alt: alias ?? '', wiki: true } }];
        }
        if (kind === 'media') {
          return [{ type: 'noteMediaEmbed', attrs: { target, alias } }];
        }
        return [{ type: 'noteEmbed', attrs: { target, alias } }];
      };

      if (item.ensureBlock) {
        const eb = item.ensureBlock;
        const originVault = callbacksRef.current.vaultId;
        const originSrc = callbacksRef.current.src;
        const originPath = callbacksRef.current.notePath;

        // Same-note stamping: append ` ^<id>` and insert `[[#^<id>]]` / `![[#^<id>]]` atomically in one transaction
        if (eb.path === originPath) {
          const existingIds = new Set<string>();
          let targetNode: { endPos: number; span: number; dist: number } | null = null;
          editor.state.doc.descendants((node, pos) => {
            if (node.type.name === 'codeBlock') return false;
            if (!node.isTextblock) return;
            const bm = /(?:^|[\s\t])\^([A-Za-z0-9][A-Za-z0-9_-]{0,63})\s*$/.exec(node.textContent);
            if (bm) existingIds.add(bm[1].toLowerCase());
            const start = typeof node.attrs?.srcLineStart === 'number' ? node.attrs.srcLineStart : null;
            const end = typeof node.attrs?.srcLineEnd === 'number' ? node.attrs.srcLineEnd : start;
            if (start === null || end === null) return;
            const contains = eb.line >= start && eb.line <= end;
            const dist = contains ? 0 : Math.min(Math.abs(eb.line - start), Math.abs(eb.line - end));
            const span = Math.max(0, end - start);
            if (!targetNode || dist < targetNode.dist || (dist === targetNode.dist && span <= targetNode.span)) {
              targetNode = { endPos: pos + node.nodeSize - 1, span, dist };
            }
          });
          let newId = '';
          for (let attempt = 0; attempt < 16; attempt++) {
            const bytes = new Uint8Array(3);
            if (typeof crypto !== 'undefined' && crypto.getRandomValues) crypto.getRandomValues(bytes);
            else bytes.forEach((_, i) => (bytes[i] = Math.floor(Math.random() * 256)));
            const cand = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
            if (!existingIds.has(cand)) {
              newId = cand;
              break;
            }
          }
          if (!newId) newId = Date.now().toString(16).slice(-6);
          const target = eb.pageTarget ? `${eb.pageTarget}#^${newId}` : `#^${newId}`;
          const insertNodeType = isEmbed ? editor.state.schema.nodes.noteEmbed : editor.state.schema.nodes.noteWikilink;
          if (insertNodeType) {
            const tr = editor.state.tr;
            if (targetNode) {
              const tEnd = (targetNode as { endPos: number }).endPos;
              tr.insertText(` ^${newId}`, tEnd, tEnd);
            }
            const mappedFrom = tr.mapping.map(from, -1);
            const mappedTo = tr.mapping.map(to, -1);
            if (isEmbed) {
              tr.replaceWith(mappedFrom, mappedTo, insertNodeType.create({ target, alias: null }));
            } else {
              tr.replaceWith(mappedFrom, mappedTo, [
                insertNodeType.create({ target, alias: null }),
                editor.state.schema.text(' '),
              ]);
            }
            editor.view.dispatch(tr);
            editor.commands.focus();
            return;
          }
        }

        // Cross-note stamping: stamp target note on disk, then insert link/embed only if editor/note/trigger are unchanged
        void notesCall<{ blockId: string }>(
          'notes.ensureBlockId',
          { vaultId: originVault, path: eb.path, line: eb.line },
          originSrc,
        )
          .then((res) => {
            if (!isLiveEditor(editor) || !res?.blockId) return;
            if (
              callbacksRef.current.src !== originSrc ||
              callbacksRef.current.vaultId !== originVault ||
              callbacksRef.current.notePath !== originPath
            ) {
              return;
            }
            const docSize = editor.state.doc.content.size;
            if (from < 0 || to > docSize) return;
            if (editor.state.doc.textBetween(from, to, '\uFFFC', '\uFFFC') !== capturedTrigger) return;
            const target = eb.pageTarget ? `${eb.pageTarget}#^${res.blockId}` : `#^${res.blockId}`;
            editor
              .chain()
              .focus()
              .deleteRange({ from, to })
              .insertContent(buildInsertedNodes(target, null))
              .run();
          })
          .catch((err) => errorToast(err));
        return;
      }
      editor
        .chain()
        .focus()
        .deleteRange({ from, to })
        .insertContent(buildInsertedNodes(item.target, item.alias ?? null))
        .run();
    },
    [editor, menu],
  );
  runWikiItemRef.current = runWikiItem;

  // Sync external updates (PropertiesPanel, Obsidian disk reload, Undo/Restore, AI Diff Accept) into Tiptap
  useEffect(() => {
    if (!isLiveEditor(editor)) return;
    if (lastEmittedBodyRef.current !== null && body === lastEmittedBodyRef.current) {
      lastSyncedBodyInputRef.current = body;
      return;
    }
    lastEmittedBodyRef.current = null;
    if (body === lastSyncedBodyInputRef.current) return;
    const currentMd = tiptapDocToMarkdown(editor.getJSON() as MdNode);
    if (currentMd.trimEnd() === body.trimEnd()) {
      lastSyncedBodyInputRef.current = body;
      return;
    }
    externalSyncRef.current = true;
    try {
      const parsed = markdownToTiptapDoc(body, prefixLines);
      lastSyncedMdRef.current = tiptapDocToMarkdown(parsed);
      lastSyncedBodyInputRef.current = body;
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
  }, [editor, body, prefixLines, cancelTableLeave]);

  // Sync readOnly <-> editable in place without unmounting ProseMirror (zero layout/scroll jump)
  useEffect(() => {
    if (!isLiveEditor(editor)) return;
    if (editor.isEditable !== !readOnly) {
      editor.setEditable(!readOnly, false);
    }
    if (readOnly) {
      pointerSelectingRef.current.active = false;
      dismissSelectionBar();
      setMenu(null);
      cancelTableLeave();
      setTableHover(null);
      setTableHighlight(null);
      setHoveredBlock(null);
      setDragBlockIdx(null);
      setDropBlockLine(null);
      setWikiPreview((cur) => (cur?.editMode ? null : cur));
      callbacksRef.current.onHistoryChange?.({ canUndo: false, canRedo: false });
    } else {
      callbacksRef.current.onHistoryChange?.({
        canUndo: editor.can().undo(),
        canRedo: editor.can().redo(),
      });
    }
    const st = findPluginKey.getState(editor.state);
    if (st?.query?.search) {
      callbacksRef.current.onFindStateChange?.(summarizeFindPlugin(st, readOnly));
    }
  }, [editor, readOnly, dismissSelectionBar, cancelTableLeave, setWikiPreview]);

  const applyFindQuery = useCallback(
    (ed: TiptapEditor, query: NoteFindQuery | null, opts?: { jump?: boolean }): NoteFindState => {
      const tr = ed.state.tr.setMeta(findPluginKey, {
        type: 'setQuery',
        query,
        anchor: ed.state.selection.from,
      } satisfies FindPluginAction);
      ed.view.dispatch(tr);
      const summary = syncFindStateFromEditor(ed);
      if (opts?.jump !== false && summary.total > 0) {
        scrollActiveFindIntoView(rootRef.current);
      }
      return summary;
    },
    [syncFindStateFromEditor],
  );

  // Report initial history state and flush any queued initial focus/heading jump or find query once the editor mounts
  useEffect(() => {
    if (!isLiveEditor(editor)) return;
    if (pendingInitActionRef.current) {
      const action = pendingInitActionRef.current;
      pendingInitActionRef.current = null;
      action(editor);
    }
    if (pendingFindRef.current) {
      const pending = pendingFindRef.current;
      pendingFindRef.current = null;
      applyFindQuery(editor, pending.query, pending.opts);
    }
    if (readOnlyRef.current) {
      callbacksRef.current.onHistoryChange?.({ canUndo: false, canRedo: false });
      return;
    }
    callbacksRef.current.onHistoryChange?.({
      canUndo: editor.can().undo(),
      canRedo: editor.can().redo(),
    });
  }, [editor, applyFindQuery]);

  // Imperative controls for parent NoteEditor / NotesView (Undo/Redo toolbar, Whiteboard insert, Title Enter)
  useImperativeHandle(
    ref,
    () => {
      const flashAndScrollNode = (ed: TiptapEditor, nodePos: number, nodeSize: number, flash = true) => {
        if (flash) {
          ed.view.dispatch(
            ed.state.tr.setMeta(jumpFlashPluginKey, {
              from: nodePos,
              to: nodePos + nodeSize,
            } satisfies JumpFlashAction),
          );
          if (jumpFlashTimerRef.current !== null) window.clearTimeout(jumpFlashTimerRef.current);
          jumpFlashTimerRef.current = window.setTimeout(() => {
            jumpFlashTimerRef.current = null;
            if (!ed.isDestroyed) {
              ed.view.dispatch(ed.state.tr.setMeta(jumpFlashPluginKey, null satisfies JumpFlashAction));
            }
          }, 1800);
        }
        if (!readOnlyRef.current) {
          const textPos = Math.min(nodePos + 1, ed.state.doc.content.size);
          try {
            ed.chain().setTextSelection(textPos).run();
          } catch {
            /* atom block node */
          }
        }
        window.requestAnimationFrame(() => {
          if (ed.isDestroyed) return;
          const dom = ed.view.nodeDOM(nodePos);
          const el =
            dom instanceof HTMLElement
              ? dom
              : rootRef.current?.querySelector<HTMLElement>('[data-jump-flash="1"]') ?? null;
          if (!el) return;
          const scroller = el.closest<HTMLElement>('.ne-doc-scroll');
          if (scroller) {
            const sr = scroller.getBoundingClientRect();
            const er = el.getBoundingClientRect();
            const targetTop = scroller.scrollTop + (er.top - sr.top) - Math.max(72, (sr.height - er.height) * 0.3);
            scroller.scrollTo({ top: Math.max(0, targetTop), behavior: 'smooth' });
          } else {
            el.scrollIntoView({ block: 'center', behavior: 'smooth' });
          }
        });
      };

      const scrollHeading = (ed: TiptapEditor, headingIndex: number) => {
        let seen = 0;
        let hit: { pos: number; size: number } | null = null;
        ed.state.doc.descendants((node, pos) => {
          if (hit) return false;
          if (node.type.name === 'heading') {
            if (seen === headingIndex) {
              hit = { pos, size: node.nodeSize };
              return false;
            }
            seen += 1;
          }
        });
        if (hit) {
          const h: { pos: number; size: number } = hit;
          flashAndScrollNode(ed, h.pos, h.size, true);
        }
      };

      const scrollLine = (ed: TiptapEditor, targetLine: number, flash = true) => {
        let best: { pos: number; size: number; span: number; dist: number } | null = null;
        ed.state.doc.descendants((node, pos) => {
          const start = typeof node.attrs?.srcLineStart === 'number' ? node.attrs.srcLineStart : null;
          const end = typeof node.attrs?.srcLineEnd === 'number' ? node.attrs.srcLineEnd : start;
          if (start === null || end === null) return;
          const contains = targetLine >= start && targetLine <= end;
          const dist = contains ? 0 : Math.min(Math.abs(targetLine - start), Math.abs(targetLine - end));
          const span = Math.max(0, end - start);
          // Prefer exact deepest block (smallest span) containing `targetLine`, else nearest block
          if (
            !best ||
            dist < best.dist ||
            (dist === best.dist && span <= best.span)
          ) {
            best = { pos, size: node.nodeSize, span, dist };
          }
        });
        if (best) {
          const b: { pos: number; size: number; span: number; dist: number } = best;
          flashAndScrollNode(ed, b.pos, b.size, flash);
        }
      };

      const scrollBlockId = (ed: TiptapEditor, blockId: string, flash = true): boolean => {
        const needle = `^${blockId.trim().toLowerCase()}`;
        let found: { pos: number; size: number } | null = null;
        ed.state.doc.descendants((node, pos) => {
          if (found) return false;
          if (node.isTextblock) {
            const text = node.textContent.trimEnd().toLowerCase();
            if (text === needle || text.endsWith(` ${needle}`) || text.endsWith(`\t${needle}`)) {
              found = { pos, size: node.nodeSize };
              return false;
            }
          }
        });
        if (found) {
          const f: { pos: number; size: number } = found;
          flashAndScrollNode(ed, f.pos, f.size, flash);
          return true;
        }
        return false;
      };

      return {
        focusStart() {
          if (!isLiveEditor(editor)) {
            pendingInitActionRef.current = (ed) => ed.commands.focus('start');
            return;
          }
          editor.commands.focus('start');
        },
        focusEditor() {
          if (!isLiveEditor(editor)) {
            pendingInitActionRef.current = (ed) => ed.commands.focus();
            return;
          }
          editor.commands.focus();
        },
        undo() {
          if (!isLiveEditor(editor)) return;
          editor.chain().focus().undo().run();
        },
        redo() {
          if (!isLiveEditor(editor)) return;
          editor.chain().focus().redo().run();
        },
        insertWhiteboard(wbSrc: string, alt: string, range?: { from: number; to: number }) {
          if (!isLiveEditor(editor)) return;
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
          if (!isLiveEditor(editor)) return;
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
          if (!isLiveEditor(editor)) return;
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
          if (!isLiveEditor(editor)) {
            pendingInitActionRef.current = (ed) => scrollHeading(ed, headingIndex);
            return;
          }
          scrollHeading(editor, headingIndex);
        },
        jumpToLine(line: number, opts?: { flash?: boolean }) {
          const flash = opts?.flash !== false;
          if (!isLiveEditor(editor)) {
            pendingInitActionRef.current = (ed) => scrollLine(ed, line, flash);
            return;
          }
          scrollLine(editor, line, flash);
        },
        jumpToBlockId(blockId: string, opts?: { flash?: boolean }): boolean {
          const flash = opts?.flash !== false;
          if (!isLiveEditor(editor)) {
            pendingInitActionRef.current = (ed) => {
              scrollBlockId(ed, blockId, flash);
            };
            return true;
          }
          return scrollBlockId(editor, blockId, flash);
        },
        replaceRangeWithWikilink(from: number, to: number, target: string) {
          if (!isLiveEditor(editor)) return;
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
          if (isLiveEditor(editor)) {
            const { from, to, empty } = editor.state.selection;
            if (!empty && to > from) {
              const text = editor.state.doc.textBetween(from, to, '\n');
              if (text && !text.includes('\n') && text.length <= 160) return text;
            }
          }
          const domSel = window.getSelection();
          if (
            domSel &&
            !domSel.isCollapsed &&
            rootRef.current &&
            domSel.anchorNode &&
            rootRef.current.contains(domSel.anchorNode)
          ) {
            const text = domSel.toString();
            if (text && !text.includes('\n') && text.length <= 160) return text;
          }
          return '';
        },
        setFindQuery(query: NoteFindQuery | null, opts?: { jump?: boolean }) {
          if (!isLiveEditor(editor)) {
            pendingFindRef.current = { query, opts };
            return EMPTY_FIND_STATE;
          }
          pendingFindRef.current = null;
          return applyFindQuery(editor, query, opts);
        },
        findStep(delta: 1 | -1) {
          if (!isLiveEditor(editor)) return EMPTY_FIND_STATE;
          const cur = findPluginKey.getState(editor.state);
          if (!cur || !cur.matches.length) return summarizeFindPlugin(cur, readOnlyRef.current);
          const base = cur.current >= 0 ? cur.current : delta > 0 ? -1 : 0;
          const nextIdx = ((base + delta) % cur.matches.length + cur.matches.length) % cur.matches.length;
          const tr = editor.state.tr.setMeta(findPluginKey, { type: 'setIndex', index: nextIdx } satisfies FindPluginAction);
          editor.view.dispatch(tr);
          const summary = syncFindStateFromEditor(editor);
          scrollActiveFindIntoView(rootRef.current);
          return summary;
        },
        replaceCurrent(query: NoteFindQuery) {
          if (!isLiveEditor(editor) || readOnlyRef.current || !query.search) {
            return summarizeFindPlugin(isLiveEditor(editor) ? findPluginKey.getState(editor.state) : undefined, readOnlyRef.current);
          }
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
          if (!isLiveEditor(editor) || readOnlyRef.current || !query.search) {
            return summarizeFindPlugin(isLiveEditor(editor) ? findPluginKey.getState(editor.state) : undefined, readOnlyRef.current);
          }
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
      };
    },
    [editor, syncFindStateFromEditor, applyFindQuery],
  );

  // Refresh syntax-highlight decorations whenever a lazy Lezer grammar finishes loading
  useEffect(() => {
    if (!isLiveEditor(editor)) return;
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
    if (!isLiveEditor(editor) || readOnly) return;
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
  }, [editor, readOnly, buildRichSelection, cancelSelectionReveal, dismissSelectionBar, cancelTableLeave]);

  // Resolve top-level ProseMirror block metadata from an index
  const getTopBlockRange = useCallback(
    (index: number): { pos: number; size: number; type: string } | null => {
      if (!isLiveEditor(editor)) return null;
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
      if (!isLiveEditor(editor)) return;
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
    (tableEl: HTMLTableElement, cellEl: HTMLTableCellElement | null): TableHoverState | null =>
      measureTableHoverBox(rootRef.current, tableEl, cellEl),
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
      if (!isLiveEditor(editor) || !cellEl || !cellEl.isConnected) return;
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
      openTableColMenuForCell(e, cell, colCount, runOnTableCell, setTableHover, setTableHighlight);
    },
    [runOnTableCell],
  );

  const openTableRowMenu = useCallback(
    (e: React.MouseEvent, cell: HTMLTableCellElement, rowCount: number) => {
      openTableRowMenuForCell(e, cell, rowCount, runOnTableCell, setTableHover, setTableHighlight);
    },
    [runOnTableCell],
  );

  const handleRootContextMenu = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      dismissSelectionBar();
      if (readOnlyRef.current) return;
      const target = e.target as HTMLElement | null;
      if (!target || target.closest('img, .nw-wikilink, .nw-img-card, .nw-wb-card')) return;
      const cell = target.closest<HTMLTableCellElement>('.nw-prosemirror td, .nw-prosemirror th');
      const tableEl = cell?.closest<HTMLTableElement>('table');
      if (!cell || !tableEl) return;
      openTableCellContextMenu(e, cell, tableEl, runOnTableCell, setTableHover, setTableHighlight);
    },
    [runOnTableCell, dismissSelectionBar],
  );

  const handleRootMouseMove = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      if (!isLiveEditor(editor) || readOnlyRef.current || dragBlockIdx !== null) return;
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
    if (!isLiveEditor(editor) || !hoveredBlock) return;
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
      if (!isLiveEditor(editor) || !hoveredBlock) return;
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
      readOnly,
      notesSrc: src,
      vaultId,
      notePath,
      allNotes,
      assetRev,
      cardFindHits: cardFind.hits,
      activeCardFindPos: cardFind.active,
      onOpenWikilink,
      onOpenNoteAtLine,
      onEditWhiteboard: (wbSrc: string) => onOpenWhiteboard({ editSrc: wbSrc }),
      onConvertMermaid: (code: string, nodePos: number) =>
        onOpenWhiteboard({ initialMermaidCode: code, replaceMermaidPos: nodePos }),
      onHoverWikilink: handleHoverWikilink,
    }),
    [readOnly, src, vaultId, notePath, allNotes, assetRev, cardFind, onOpenWikilink, onOpenNoteAtLine, onOpenWhiteboard, handleHoverWikilink],
  );

  const handleReadLinkClick = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      if (e.defaultPrevented) return;
      const target = e.target as HTMLElement | null;
      const blockBadge = target?.closest<HTMLElement>('.nw-block-id[data-block-id]');
      if (blockBadge) {
        const bid = blockBadge.getAttribute('data-block-id');
        if (bid) {
          e.preventDefault();
          e.stopPropagation();
          const curPath = callbacksRef.current.notePath;
          const stem = curPath.split('/').pop()?.replace(/\.(md|ipynb|html?)$/i, '') || curPath;
          const refText = `[[${stem}#^${bid}]]`;
          void writeClipboard(refText).then(() => toast(t('blockIdCopied', { ref: refText })), errorToast);
        }
        return;
      }
      if (!readOnlyRef.current) return;
      const a = target?.closest<HTMLAnchorElement>('.nw-prosemirror a[href]');
      if (!a) return;
      const rawHref = (a.getAttribute('href') ?? '').trim();
      if (!rawHref || /^(?:https?|mailto):/i.test(rawHref) || rawHref.startsWith('#')) return;
      // Resolve vault-relative `.md` links cleanly in Read mode (external URLs bubble to global guardLink)
      const hashIdx = rawHref.indexOf('#');
      const hrefPath = hashIdx >= 0 ? rawHref.slice(0, hashIdx) : rawHref;
      const hrefFrag = hashIdx >= 0 ? rawHref.slice(hashIdx + 1) : '';
      if (!/\.md$/i.test(hrefPath)) return;
      e.preventDefault();
      let decoded = hrefPath;
      try {
        decoded = decodeURIComponent(hrefPath);
      } catch {
        /* keep raw */
      }
      const curPath = callbacksRef.current.notePath;
      const curDir = curPath.includes('/') ? curPath.slice(0, curPath.lastIndexOf('/')) : '';
      const parts = (decoded.startsWith('/') ? decoded.slice(1) : curDir ? `${curDir}/${decoded}` : decoded).split('/');
      const resolved: string[] = [];
      for (const p of parts) {
        if (!p || p === '.') continue;
        if (p === '..') resolved.pop();
        else resolved.push(p);
      }
      if (resolved.length > 0) {
        const fullTarget = hrefFrag ? `${resolved.join('/')}#${hrefFrag}` : resolved.join('/');
        callbacksRef.current.onOpenWikilink(fullTarget, { newTab: e.metaKey || e.ctrlKey });
      }
    },
    [],
  );

  // Capture native `change` on task-list checkboxes before Tiptap's target-phase listener invokes `onReadOnlyChecked`
  useEffect(() => {
    const el = rootRef.current;
    if (!el) return;
    const onNativeChangeCapture = (e: Event) => {
      if (!readOnlyRef.current) return;
      const target = e.target;
      if (!(target instanceof HTMLInputElement) || target.type !== 'checkbox') return;
      const pm = el.querySelector('.nw-prosemirror');
      if (!pm || !pm.contains(target)) return;
      const boxes = Array.from(
        pm.querySelectorAll<HTMLInputElement>("ul[data-type='taskList'] li > label input[type='checkbox']"),
      );
      const idx = boxes.indexOf(target);
      lastReadCheckboxIdxRef.current = idx >= 0 ? idx : null;
    };
    el.addEventListener('change', onNativeChangeCapture, true);
    return () => el.removeEventListener('change', onNativeChangeCapture, true);
  }, []);

  return (
    <RichEditorCtx.Provider value={ctxVal}>
      <div
        ref={rootRef}
        className={`nw-editor-root${readOnly ? ' is-readonly' : ''}`}
        onClick={handleReadLinkClick}
        onContextMenu={handleRootContextMenu}
        onPointerDown={(e) => {
          if (readOnlyRef.current) return;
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
        {!readOnly && isLiveEditor(editor) && hoveredBlock && !(hoveredBlock.type === 'table' && tableHover) && (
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

        {!readOnly && dropBlockLine && (
          <div className="nw-block-drop-line" style={{ top: dropBlockLine.top }} aria-hidden="true" />
        )}

        {/* Feishu-style Hover Table Controls: edge `+` add row/col strips + subtle row/col pill handles */}
        {!readOnly && isLiveEditor(editor) && tableHover && (
          <TableHoverOverlays
            tableHover={tableHover}
            tableHighlight={tableHighlight}
            setTableHighlight={setTableHighlight}
            cancelTableLeave={cancelTableLeave}
            handleTableCtrlMouseLeave={handleTableCtrlMouseLeave}
            openTableColMenu={openTableColMenu}
            openTableRowMenu={openTableRowMenu}
            runOnTableCell={runOnTableCell}
          />
        )}

        {/* Compact, non-wrapping Feishu-style floating selection toolbar */}
        {!readOnly && isLiveEditor(editor) && selectionCtx && (
          <RichSelectionBar
            editor={editor}
            selectionCtx={selectionCtx}
            refreshBar={() => {
              window.requestAnimationFrame(() => {
                if (editor.isDestroyed || pointerSelectingRef.current.active || !selectionCtxRef.current) return;
                const next = buildRichSelection(editor);
                selectionCtxRef.current = next;
                setSelectionCtx(next);
              });
            }}
            onAskAiSelection={onAskAiSelection}
            onExtractSelection={onExtractSelection}
            dismissSelectionBar={dismissSelectionBar}
          />
        )}

        <EditorContent editor={editor} className="nw-editor-host" />

        {/* Obsidian-style Wikilink Hover Preview & In-Place Edit Popover */}
        {wikiPreview && (
          <WikilinkPreviewPopover
            readOnly={readOnly}
            notesSrc={src}
            vaultId={vaultId}
            wikiPreview={wikiPreview}
            setWikiPreview={setWikiPreview}
            wikiEditTarget={wikiEditTarget}
            setWikiEditTarget={setWikiEditTarget}
            wikiEditAlias={wikiEditAlias}
            setWikiEditAlias={setWikiEditAlias}
            wikiCloseTimerRef={wikiCloseTimerRef}
            handleHoverWikilink={handleHoverWikilink}
            onOpenWikilink={onOpenWikilink}
          />
        )}

        {!readOnly && (
          <FloatingCommandPopovers
            menu={menu}
            menuIdx={menuIdx}
            setMenuIdx={setMenuIdx}
            filteredSlash={filteredSlash}
            filteredWiki={filteredWiki}
            runSlashItem={runSlashItem}
            runWikiItem={runWikiItem}
          />
        )}
      </div>
    </RichEditorCtx.Provider>
  );
});
