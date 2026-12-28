// Markdown Note Editor supporting 3 modes: Live WYSIWYG (Tiptap/ProseMirror rich block editor via RichNoteEditor,
// body-only so raw YAML stays hidden), Source (CodeMirror 6 editing full raw file including YAML),
// and Read (clean prose preview).
// Includes selection bubble format+AI bar, `/` slash block insertion, inline AI Diff review hunks,
// clipboard image paste, Undo/Redo imperative handle, and jump-to-line navigation.

import { defaultKeymap, history, historyKeymap, indentWithTab, redo, redoDepth, undo, undoDepth } from '@codemirror/commands';
import { markdown, markdownLanguage } from '@codemirror/lang-markdown';
import { defaultHighlightStyle, syntaxHighlighting } from '@codemirror/language';
import { Compartment, EditorState, StateEffect, StateField } from '@codemirror/state';
import { Decoration, type DecorationSet, EditorView, keymap } from '@codemirror/view';
import { Suspense, forwardRef, lazy, useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../../i18n';
import { loadKatex } from '../../math';
import { renderDiagram } from '../../mermaid';
import {
  getNoteAssetRev,
  isExcalidrawAsset,
  loadNoteAssetUrl,
  notesCall,
  useNotesState,
  type NoteDetail,
  type NoteMeta,
  type PendingWrite,
} from '../../notes';
import { createNoteReadExtensions } from '../../chatMarkdownHtml';
import { errorToast, toast } from '../../store';
import { hydrateWebImage } from '../../chatImages';
import { useTheme } from '../../theme';
import { renderDiagramMarkdown } from '../../util';
import { Icon } from '../Icon';
import { imageMenu } from '../ImageMenu';
import { openImage } from '../Lightbox';
import type { WhiteboardSaveResult } from './ExcalidrawModal';
import type { WhiteboardPreset } from './diagramTemplates';
import { RichNoteEditor, type RichNoteEditorHandle } from './RichNoteEditor';
import { NoteSelectionBar } from './NoteSelectionBar';
import {
  SELECTION_BAR_REVEAL_DELAY_MS,
  computeClickCount,
  formatMarkdownLinkDest,
  getSelectionBounds,
  inferSelectionDirection,
  readDomSelectionLines,
  shouldTriggerPointerSelection,
  type LastPointerDown,
  type RectBox,
  type SelectionLines,
  type SelectionPointerHint,
} from './noteSelection';
import { createLivePreviewExtension, refreshAssetsEffect, wrapSelection } from './livePreview';
import { computeNoteDiff, splitFrontmatter } from './noteDiff';
import { isDraftNotePath } from './noteDrafts';
import { resolveNoteAnchorLine, type NoteJumpRequest } from './noteLinks';
import {
  EMPTY_FIND_STATE,
  NOTE_SEARCH_MAX_MATCHES,
  computeNoteReplacement,
  findMatchesInString,
  pickNearestMatchIndex,
  type NoteFindQuery,
  type NoteFindState,
  type RegexMatchContext,
} from './noteSearch';

const ExcalidrawModal = lazy(() => {
  if (typeof window !== 'undefined') {
    (window as Window & { EXCALIDRAW_ASSET_PATH?: string }).EXCALIDRAW_ASSET_PATH = new URL(
      './excalidraw-assets/',
      window.location.href,
    ).href;
  }
  return import('./ExcalidrawModal');
});

const t = getT('notes');

export type NoteEditorMode = 'live' | 'source' | 'read';

const LARGE_FILE_THRESHOLD = 120 * 1024;

export interface NoteSelectionContext {
  text: string;
  fromLine: number;
  toLine: number;
}

export interface NoteEditorHandle {
  focusStart: () => void;
  focusEditor: () => void;
  undo: () => void;
  redo: () => void;
  getSelectedFindSeed: () => string;
  setFindQuery: (query: NoteFindQuery | null, opts?: { jump?: boolean }) => NoteFindState;
  findStep: (delta: 1 | -1) => NoteFindState;
  replaceCurrent: (query: NoteFindQuery) => NoteFindState;
  replaceAll: (query: NoteFindQuery) => NoteFindState;
}

interface CmFindState {
  query: NoteFindQuery | null;
  matches: Array<{ from: number; to: number; matchContext?: RegexMatchContext }>;
  current: number;
  capped: boolean;
  invalidRegex: boolean;
  decorations: DecorationSet;
}

type CmFindEffectValue =
  | { type: 'setQuery'; query: NoteFindQuery | null; anchor?: number }
  | { type: 'setIndex'; index: number };

const setCmFindEffect = StateEffect.define<CmFindEffectValue>();

const EMPTY_CM_FIND: CmFindState = {
  query: null,
  matches: [],
  current: -1,
  capped: false,
  invalidRegex: false,
  decorations: Decoration.none,
};

function buildCmFindDecorations(matches: readonly { from: number; to: number }[], current: number): DecorationSet {
  if (!matches.length) return Decoration.none;
  return Decoration.set(
    matches.map((m, i) => {
      const active = i === current;
      return Decoration.mark({
        class: active ? 'nw-find-hit active' : 'nw-find-hit',
        attributes: active ? { 'data-find-active': '1' } : undefined,
      }).range(m.from, m.to);
    }),
    true,
  );
}

function summarizeCmFind(st: CmFindState): NoteFindState {
  if (!st.query?.search) return EMPTY_FIND_STATE;
  return {
    total: st.matches.length,
    current: st.current,
    replaceable: st.matches.length,
    capped: st.capped,
    invalidRegex: st.invalidRegex,
  };
}

const cmFindField = StateField.define<CmFindState>({
  create: () => EMPTY_CM_FIND,
  update(prev, tr) {
    let next = prev;
    for (const eff of tr.effects) {
      if (eff.is(setCmFindEffect)) {
        const val = eff.value;
        if (val.type === 'setQuery') {
          if (!val.query?.search) {
            next = EMPTY_CM_FIND;
          } else {
            const res = findMatchesInString(tr.state.doc.toString(), val.query);
            const matches = res.matches.map((m) => ({ from: m.start, to: m.end, matchContext: m.matchContext }));
            const anchor = val.anchor ?? tr.state.selection.main.from;
            const current = matches.length ? pickNearestMatchIndex(matches, anchor) : -1;
            next = {
              query: val.query,
              matches,
              current,
              capped: res.capped,
              invalidRegex: res.invalid,
              decorations: buildCmFindDecorations(matches, current),
            };
          }
        } else if (val.type === 'setIndex' && next.matches.length > 0) {
          const len = next.matches.length;
          const current = ((val.index % len) + len) % len;
          next = {
            ...next,
            current,
            decorations: buildCmFindDecorations(next.matches, current),
          };
        }
      }
    }
    if (tr.docChanged && next === prev && prev.query?.search) {
      const res = findMatchesInString(tr.state.doc.toString(), prev.query);
      const matches = res.matches.map((m) => ({ from: m.start, to: m.end, matchContext: m.matchContext }));
      const prevHit = prev.current >= 0 ? prev.matches[prev.current] : null;
      const anchor = prevHit ? tr.changes.mapPos(prevHit.from) : tr.state.selection.main.from;
      const current = matches.length ? pickNearestMatchIndex(matches, anchor) : -1;
      next = {
        query: prev.query,
        matches,
        current,
        capped: res.capped,
        invalidRegex: res.invalid,
        decorations: buildCmFindDecorations(matches, current),
      };
    }
    return next;
  },
  provide: (f) => EditorView.decorations.from(f, (s) => s.decorations),
});

function scrollActiveFindEl(container: HTMLElement | null) {
  if (!container) return;
  window.requestAnimationFrame(() => {
    const el = container.querySelector<HTMLElement>('[data-find-active="1"]');
    if (!el) return;
    const scroller = container.closest<HTMLElement>('.ne-doc-scroll');
    if (scroller) {
      const sr = scroller.getBoundingClientRect();
      const er = el.getBoundingClientRect();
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

function clearReadFindMarks(root: HTMLElement) {
  const marks = root.querySelectorAll('mark.nw-find-hit');
  marks.forEach((mark) => {
    const parent = mark.parentNode;
    if (!parent) return;
    parent.replaceChild(document.createTextNode(mark.textContent ?? ''), mark);
    parent.normalize();
  });
  root.querySelectorAll<HTMLElement>('.is-find-hit, .is-find-active, [data-find-active], [data-read-find-idx]').forEach((el) => {
    el.classList.remove('is-find-hit', 'is-find-active');
    el.removeAttribute('data-find-active');
    el.removeAttribute('data-read-find-idx');
  });
}

function setActiveReadFindHit(root: HTMLElement, idx: number) {
  root.querySelectorAll<HTMLElement>('[data-find-active="1"]').forEach((el) => {
    el.classList.remove('active', 'is-find-active');
    el.removeAttribute('data-find-active');
  });
  const target = root.querySelector<HTMLElement>(`[data-read-find-idx="${idx}"]`);
  if (target) {
    if (target.tagName === 'MARK') target.classList.add('active');
    else target.classList.add('is-find-active');
    target.setAttribute('data-find-active', '1');
  }
}

export interface NoteEditorProps {
  src?: string;
  detail: NoteDetail;
  mode: NoteEditorMode;
  allNotes: NoteMeta[];
  allTags: string[];
  jumpLine?: NoteJumpRequest | null;
  pendingWrite?: PendingWrite | null;
  pendingProposedRaw?: string | null;
  onChangeRaw: (nextRaw: string) => void;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
  onOpenNoteAtLine?: (path: string, opts?: { newTab?: boolean; jumpLine?: number }) => void;
  onToggleReadCheck: (line: number, checked: boolean) => boolean | void;
  onExtractSelection?: (selectedText: string, replaceWith: (replacement: string) => void) => void;
  onAskAiSelection?: (sel: NoteSelectionContext) => void;
  onAskAi?: () => void;
  onAcceptHunk?: (hunkId: string) => void;
  onRejectHunk?: (hunkId: string) => void;
  onHistoryChange?: (state: { canUndo: boolean; canRedo: boolean }) => void;
  onFindStateChange?: (state: NoteFindState) => void;
  whiteboardTrigger?: number;
}

export const NoteEditor = forwardRef<NoteEditorHandle, NoteEditorProps>(function NoteEditor(
  {
    src,
    detail,
    mode,
    allNotes,
    allTags,
    jumpLine,
    pendingWrite,
    pendingProposedRaw,
    onChangeRaw,
    onOpenWikilink,
    onOpenNoteAtLine,
    onToggleReadCheck,
    onExtractSelection,
    onAskAiSelection,
    onAskAi,
    onAcceptHunk,
    onRejectHunk,
    onHistoryChange,
    onFindStateChange,
    whiteboardTrigger,
  },
  ref,
) {
  useLang();
  const [, appDark] = useTheme();
  const hostRef = useRef<HTMLDivElement>(null);
  const readRef = useRef<HTMLDivElement>(null);
  const readFindRef = useRef<{ query: NoteFindQuery | null; total: number; current: number; capped: boolean; invalidRegex: boolean }>({
    query: null,
    total: 0,
    current: -1,
    capped: false,
    invalidRegex: false,
  });
  const readRenderedRef = useRef<{
    readonly html: string;
    readonly diagrams: readonly { readonly source: string; readonly closed: boolean }[];
    readonly maths: readonly { readonly tex: string; readonly display: boolean }[];
    readonly marker: string;
  }>({ html: '', diagrams: [], maths: [], marker: '' });
  const viewRef = useRef<EditorView | null>(null);
  const richRef = useRef<RichNoteEditorHandle>(null);
  const lpCompRef = useRef(new Compartment());
  const externalSyncRef = useRef(false);
  const lastEmittedRawRef = useRef<string | null>(null);

  const isLarge = detail.raw.length > LARGE_FILE_THRESHOLD;
  const effectiveMode: NoteEditorMode = mode === 'live' && isLarge ? 'source' : mode;
  // Standard-size notes share the same mounted RichNoteEditor across Live and Read (flipping `readOnly` in place
  // for 0px visual parity and zero scroll/media flicker); oversized notes (> 120 KB) keep the lightweight marked Read view.
  const useRichVisual = effectiveMode === 'live' || (effectiveMode === 'read' && !isLarge);
  const useFallbackRead = effectiveMode === 'read' && isLarge;
  // In visual modes (Live & Rich Read), strip only YAML frontmatter so PropertiesPanel owns metadata while body `# H1` stays transparent;
  // Source mode edits the complete raw Markdown + YAML file.
  const bodyOnly = useRichVisual;

  const noteKey = `${src ?? ''}::${detail.meta.vaultId}::${detail.meta.path}`;
  const sessionKey = `${noteKey}::${useRichVisual ? 'visual' : effectiveMode}`;
  // Lock the hidden YAML frontmatter prefix while echoing self-emitted edits so typing `---` dividers
  // on a frontmatter-less note never mutates `prefixRef` mid-edit.
  const lockedSplitRef = useRef<{
    key: string;
    prefix: string;
    prefixLines: number;
    body: string;
  }>({ key: '', prefix: '', prefixLines: 0, body: '' });
  const splitDetailRaw = (d: NoteDetail) => {
    if (d.frontmatterLines === 0 && d.raw === d.body) {
      return { prefix: '', body: d.body, prefixLines: 0 };
    }
    return splitFrontmatter(d.raw);
  };
  if (lockedSplitRef.current.key !== sessionKey) {
    lastEmittedRawRef.current = null;
    const fm = splitDetailRaw(detail);
    lockedSplitRef.current = {
      key: sessionKey,
      prefix: fm.prefix,
      prefixLines: fm.prefixLines,
      body: fm.body,
    };
  } else if (
    useRichVisual &&
    lastEmittedRawRef.current !== null &&
    detail.raw === lastEmittedRawRef.current
  ) {
    const lockedPrefix = lockedSplitRef.current.prefix;
    lockedSplitRef.current = {
      ...lockedSplitRef.current,
      body: detail.raw.startsWith(lockedPrefix) ? detail.raw.slice(lockedPrefix.length) : detail.raw,
    };
  } else {
    const fm = splitDetailRaw(detail);
    lockedSplitRef.current = {
      ...lockedSplitRef.current,
      prefix: fm.prefix,
      prefixLines: fm.prefixLines,
      body: fm.body,
    };
  }
  const split = lockedSplitRef.current;
  const prefixRef = useRef(split.prefix);
  const prefixLinesRef = useRef(split.prefixLines);
  prefixRef.current = split.prefix;
  prefixLinesRef.current = split.prefixLines;

  const [sourceSel, setSourceSel] = useState<{
    ctx: NoteSelectionContext;
    range: { from: number; to: number };
    lines: SelectionLines;
    bounds: RectBox;
    pointer?: SelectionPointerHint;
  } | null>(null);
  const sourceSelRef = useRef(sourceSel);
  sourceSelRef.current = sourceSel;
  const cmPointerSelectingRef = useRef<{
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
  const cmLastPointerDownRef = useRef<LastPointerDown | null>(null);
  const cmLastInputModeRef = useRef<'mouse' | 'touch' | 'keyboard'>('mouse');
  const cmRevealTimerRef = useRef<number | null>(null);
  const cancelCmReveal = useCallback(() => {
    if (cmRevealTimerRef.current !== null) {
      window.clearTimeout(cmRevealTimerRef.current);
      cmRevealTimerRef.current = null;
    }
  }, []);
  const dismissSourceSel = useCallback(() => {
    cancelCmReveal();
    sourceSelRef.current = null;
    setSourceSel(null);
  }, [cancelCmReveal]);
  useEffect(() => () => cancelCmReveal(), [cancelCmReveal]);
  const wbReqSeqRef = useRef(0);
  const [whiteboardReq, setWhiteboardReq] = useState<{
    reqId: number;
    editSrc?: string;
    preset?: WhiteboardPreset;
    initialMermaidCode?: string;
    replaceMermaidPos?: number;
    insertRange?: { from: number; to: number };
  } | null>(null);
  const openWhiteboard = (req: {
    editSrc?: string;
    preset?: WhiteboardPreset;
    initialMermaidCode?: string;
    replaceMermaidPos?: number;
    insertRange?: { from: number; to: number };
  }) => {
    setWhiteboardReq({ ...req, reqId: ++wbReqSeqRef.current });
  };
  const assetRev = useNotesState((s) => s.assetRev);
  const prevTriggerRef = useRef(whiteboardTrigger ?? 0);

  useEffect(() => {
    viewRef.current?.dispatch({ effects: refreshAssetsEffect.of(assetRev) });
  }, [assetRev]);

  useEffect(() => {
    const next = whiteboardTrigger ?? 0;
    if (next > prevTriggerRef.current) {
      prevTriggerRef.current = next;
      const view = viewRef.current;
      const sel = view?.state.selection.main;
      openWhiteboard(sel ? { insertRange: { from: sel.from, to: sel.to } } : {});
    }
  }, [whiteboardTrigger]);

  const expectedDoc = bodyOnly ? split.body : detail.raw;

  const dataRef = useRef({
    src,
    vaultId: detail.meta.vaultId,
    notePath: detail.meta.path,
    allNotes,
    allTags,
    bodyOnly,
    onChangeRaw,
    onOpenWikilink,
    onAskAi,
    onHistoryChange,
    onFindStateChange,
  });
  dataRef.current = {
    src,
    vaultId: detail.meta.vaultId,
    notePath: detail.meta.path,
    allNotes,
    allTags,
    bodyOnly,
    onChangeRaw,
    onOpenWikilink,
    onAskAi,
    onHistoryChange,
    onFindStateChange,
  };

  const applyReadSearch = (query: NoteFindQuery | null, jump = true): NoteFindState => {
    const root = readRef.current;
    if (!root) {
      readFindRef.current = { query, total: 0, current: -1, capped: false, invalidRegex: false };
      return EMPTY_FIND_STATE;
    }
    clearReadFindMarks(root);
    if (!query?.search) {
      readFindRef.current = { query: null, total: 0, current: -1, capped: false, invalidRegex: false };
      dataRef.current.onFindStateChange?.(EMPTY_FIND_STATE);
      return EMPTY_FIND_STATE;
    }

    const probe = findMatchesInString('a', query, 1);
    if (probe.invalid) {
      const invalidState: NoteFindState = { total: 0, current: -1, replaceable: 0, capped: false, invalidRegex: true };
      readFindRef.current = { query, total: 0, current: -1, capped: false, invalidRegex: true };
      dataRef.current.onFindStateChange?.(invalidState);
      return invalidState;
    }

    const rr = readRenderedRef.current;
    let count = 0;
    let capped = false;

    const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT);
    const items: Array<{ kind: 'text'; node: Text } | { kind: 'card'; el: HTMLElement; src: string }> = [];
    let cur = walker.nextNode();
    while (cur) {
      if (cur.nodeType === Node.ELEMENT_NODE) {
        const el = cur as HTMLElement;
        if (el.dataset.diagram === rr.marker) {
          const idx = Number(el.dataset.index);
          const item = rr.diagrams[idx];
          if (item?.source) items.push({ kind: 'card', el, src: item.source });
        } else if (el.dataset.math === rr.marker) {
          const idx = Number(el.dataset.index);
          const item = rr.maths[idx];
          if (item?.tex) items.push({ kind: 'card', el, src: item.tex });
        }
      } else if (cur.nodeType === Node.TEXT_NODE) {
        const parentEl = cur.parentElement;
        if (
          cur.nodeValue &&
          parentEl &&
          !parentEl.closest('[data-diagram], [data-math], .cm-lp-diagram, svg, style, script, button')
        ) {
          items.push({ kind: 'text', node: cur as Text });
        }
      }
      cur = walker.nextNode();
    }

    for (const item of items) {
      if (capped) break;
      if (item.kind === 'card') {
        const res = findMatchesInString(item.src, query, 1);
        if (res.matches.length > 0) {
          if (count >= NOTE_SEARCH_MAX_MATCHES) {
            capped = true;
            break;
          }
          item.el.classList.add('is-find-hit');
          item.el.setAttribute('data-read-find-idx', String(count));
          count += 1;
        }
      } else {
        const text = item.node.nodeValue ?? '';
        const res = findMatchesInString(text, query, NOTE_SEARCH_MAX_MATCHES - count);
        if (res.capped) capped = true;
        if (res.matches.length > 0 && item.node.parentNode) {
          const frag = document.createDocumentFragment();
          let cursor = 0;
          for (const m of res.matches) {
            if (m.start > cursor) frag.appendChild(document.createTextNode(text.slice(cursor, m.start)));
            const mark = document.createElement('mark');
            mark.className = 'nw-find-hit';
            mark.setAttribute('data-read-find-idx', String(count));
            mark.textContent = text.slice(m.start, m.end);
            frag.appendChild(mark);
            count += 1;
            cursor = m.end;
          }
          if (cursor < text.length) frag.appendChild(document.createTextNode(text.slice(cursor)));
          item.node.parentNode.replaceChild(frag, item.node);
        }
      }
    }

    const prevIdx = readFindRef.current.current;
    const current = count > 0 ? (!jump && prevIdx >= 0 ? Math.min(prevIdx, count - 1) : 0) : -1;
    if (current >= 0) {
      setActiveReadFindHit(root, current);
      if (jump) scrollActiveFindEl(root);
    }
    const nextState: NoteFindState = { total: count, current, replaceable: 0, capped, invalidRegex: false };
    readFindRef.current = { query, total: count, current, capped, invalidRegex: false };
    dataRef.current.onFindStateChange?.(nextState);
    return nextState;
  };

  useImperativeHandle(
    ref,
    () => ({
      focusStart() {
        if (effectiveMode === 'live') {
          richRef.current?.focusStart();
        } else if (viewRef.current) {
          viewRef.current.focus();
        }
      },
      focusEditor() {
        if (effectiveMode === 'live') {
          richRef.current?.focusEditor();
        } else if (viewRef.current) {
          viewRef.current.focus();
        }
      },
      undo() {
        if (effectiveMode === 'live') {
          richRef.current?.undo();
        } else if (viewRef.current) {
          undo(viewRef.current);
          viewRef.current.focus();
        }
      },
      redo() {
        if (effectiveMode === 'live') {
          richRef.current?.redo();
        } else if (viewRef.current) {
          redo(viewRef.current);
          viewRef.current.focus();
        }
      },
      getSelectedFindSeed() {
        if (useRichVisual) {
          return richRef.current?.getSelectedFindSeed() ?? '';
        }
        if (effectiveMode === 'source' && viewRef.current) {
          const sel = viewRef.current.state.selection.main;
          if (!sel.empty) {
            const slice = viewRef.current.state.doc.sliceString(sel.from, sel.to);
            if (slice && !slice.includes('\n') && slice.length <= 160) return slice;
          }
          return '';
        }
        const domSel = window.getSelection()?.toString() ?? '';
        return domSel && !domSel.includes('\n') && domSel.length <= 160 ? domSel : '';
      },
      setFindQuery(query: NoteFindQuery | null, opts?: { jump?: boolean }) {
        if (useRichVisual) {
          return richRef.current?.setFindQuery(query, opts) ?? EMPTY_FIND_STATE;
        }
        if (effectiveMode === 'source' && viewRef.current) {
          const view = viewRef.current;
          view.dispatch({
            effects: setCmFindEffect.of({ type: 'setQuery', query, anchor: view.state.selection.main.from }),
          });
          const summary = summarizeCmFind(view.state.field(cmFindField));
          dataRef.current.onFindStateChange?.(summary);
          if (opts?.jump !== false && summary.total > 0) {
            scrollActiveFindEl(hostRef.current);
          }
          return summary;
        }
        if (useFallbackRead) {
          return applyReadSearch(query, opts?.jump !== false);
        }
        return EMPTY_FIND_STATE;
      },
      findStep(delta: 1 | -1) {
        if (useRichVisual) {
          return richRef.current?.findStep(delta) ?? EMPTY_FIND_STATE;
        }
        if (effectiveMode === 'source' && viewRef.current) {
          const view = viewRef.current;
          const cur = view.state.field(cmFindField);
          if (!cur.matches.length) return summarizeCmFind(cur);
          const base = cur.current >= 0 ? cur.current : delta > 0 ? -1 : 0;
          const nextIdx = ((base + delta) % cur.matches.length + cur.matches.length) % cur.matches.length;
          view.dispatch({ effects: setCmFindEffect.of({ type: 'setIndex', index: nextIdx }) });
          const summary = summarizeCmFind(view.state.field(cmFindField));
          dataRef.current.onFindStateChange?.(summary);
          scrollActiveFindEl(hostRef.current);
          return summary;
        }
        if (useFallbackRead && readRef.current) {
          const st = readFindRef.current;
          if (st.total <= 0) return EMPTY_FIND_STATE;
          const base = st.current >= 0 ? st.current : delta > 0 ? -1 : 0;
          const nextIdx = ((base + delta) % st.total + st.total) % st.total;
          st.current = nextIdx;
          setActiveReadFindHit(readRef.current, nextIdx);
          scrollActiveFindEl(readRef.current);
          const summary: NoteFindState = {
            total: st.total,
            current: nextIdx,
            replaceable: 0,
            capped: st.capped,
            invalidRegex: st.invalidRegex,
          };
          dataRef.current.onFindStateChange?.(summary);
          return summary;
        }
        return EMPTY_FIND_STATE;
      },
      replaceCurrent(query: NoteFindQuery) {
        if (effectiveMode === 'live') {
          return richRef.current?.replaceCurrent(query) ?? EMPTY_FIND_STATE;
        }
        if (effectiveMode === 'source' && viewRef.current && query.search) {
          const view = viewRef.current;
          const st = view.state.field(cmFindField);
          if (!st.matches.length) return summarizeCmFind(st);
          const idx = st.current >= 0 ? st.current : 0;
          const hit = st.matches[idx];
          if (!hit) return summarizeCmFind(st);
          const matchedText = view.state.doc.sliceString(hit.from, hit.to);
          const replacement = computeNoteReplacement(matchedText, query, hit.matchContext);
          view.dispatch({
            changes: { from: hit.from, to: hit.to, insert: replacement },
          });
          const refreshed = view.state.field(cmFindField);
          if (refreshed.matches.length > 0) {
            const nextIdx = pickNearestMatchIndex(refreshed.matches, hit.from + replacement.length);
            if (nextIdx !== refreshed.current) {
              view.dispatch({ effects: setCmFindEffect.of({ type: 'setIndex', index: nextIdx }) });
            }
          }
          const summary = summarizeCmFind(view.state.field(cmFindField));
          dataRef.current.onFindStateChange?.(summary);
          if (summary.total > 0) scrollActiveFindEl(hostRef.current);
          return summary;
        }
        return EMPTY_FIND_STATE;
      },
      replaceAll(query: NoteFindQuery) {
        if (effectiveMode === 'live') {
          return richRef.current?.replaceAll(query) ?? EMPTY_FIND_STATE;
        }
        if (effectiveMode === 'source' && viewRef.current && query.search) {
          const view = viewRef.current;
          const st = view.state.field(cmFindField);
          if (!st.matches.length) return summarizeCmFind(st);
          const changes = st.matches.map((hit) => ({
            from: hit.from,
            to: hit.to,
            insert: computeNoteReplacement(view.state.doc.sliceString(hit.from, hit.to), query, hit.matchContext),
          }));
          view.dispatch({ changes });
          const summary = summarizeCmFind(view.state.field(cmFindField));
          dataRef.current.onFindStateChange?.(summary);
          return summary;
        }
        return EMPTY_FIND_STATE;
      },
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [effectiveMode, useRichVisual, useFallbackRead],
  );

  const handlePasteImage = (file: File, view: EditorView) => {
    const originSrc = dataRef.current.src;
    const originVault = dataRef.current.vaultId;
    const originPath = dataRef.current.notePath;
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
        // Guard against note switches or editor unmount while upload was in flight
        if (
          viewRef.current !== view ||
          dataRef.current.src !== originSrc ||
          dataRef.current.vaultId !== originVault ||
          dataRef.current.notePath !== originPath
        ) {
          return;
        }
        const sel = view.state.selection.main;
        view.dispatch({ changes: { from: sel.from, to: sel.to, insert: `${up.markdown}\n` } });
        toast(t('imageUploaded'));
      } catch (e) {
        errorToast(e);
      }
    };
    reader.readAsDataURL(file);
  };

  const buildSourceSelection = useCallback(
    (
      view: EditorView,
      opts?: {
        dragDistance?: number;
        clickCount?: number;
        requireTriggerCheck?: boolean;
        startY?: number;
        endX?: number;
        endY?: number;
      },
    ) => {
      const sel = view.state.selection.main;
      if (sel.empty) return null;
      // Ignore full-document multi-line selection (e.g. Ctrl+A)
      if (view.state.doc.lines > 1 && sel.from === 0 && sel.to === view.state.doc.length) return null;
      const slice = view.state.doc.sliceString(sel.from, sel.to).trim();
      if (opts?.requireTriggerCheck) {
        if (!shouldTriggerPointerSelection(slice, { dragDistance: opts.dragDistance ?? 0, clickCount: opts.clickCount ?? 1 })) {
          return null;
        }
      } else if (!slice) {
        return null;
      }
      const bounds = getSelectionBounds(hostRef.current);
      const cFrom = view.coordsAtPos(sel.from);
      const cTo = view.coordsAtPos(sel.to);
      const fallbackRects: RectBox[] = [];
      if (cFrom) fallbackRects.push({ left: cFrom.left, right: Math.max(cFrom.right, cFrom.left + 2), top: cFrom.top, bottom: cFrom.bottom });
      if (cTo) fallbackRects.push({ left: cTo.left, right: Math.max(cTo.right, cTo.left + 2), top: cTo.top, bottom: cTo.bottom });
      const lines = readDomSelectionLines(hostRef.current, bounds, fallbackRects);
      if (!lines) return null;
      const fromLine = view.state.doc.lineAt(sel.from).number;
      const toLine = view.state.doc.lineAt(Math.max(sel.from, sel.to - 1)).number;
      const pointer: SelectionPointerHint | undefined =
        typeof opts?.endX === 'number' && typeof opts?.endY === 'number'
          ? {
              endX: opts.endX,
              endY: opts.endY,
              direction: inferSelectionDirection(opts.startY ?? opts.endY, opts.endY, lines),
            }
          : sourceSelRef.current?.pointer;
      return {
        ctx: { text: slice, fromLine, toLine },
        range: { from: sel.from, to: sel.to },
        lines,
        bounds,
        pointer,
      };
    },
    [],
  );

  // Dismiss Source-mode floating selection bar on scroll/resize and handle pointer-up / touch long-press reveal
  useEffect(() => {
    if (effectiveMode !== 'source') {
      cmPointerSelectingRef.current.active = false;
      dismissSourceSel();
      return;
    }
    const scroller = hostRef.current?.closest('.ne-doc-scroll');
    const onPointerUp = (e: PointerEvent) => {
      if (!cmPointerSelectingRef.current.active) return;
      const { startX, startY, clickCount, pointerType } = cmPointerSelectingRef.current;
      cmPointerSelectingRef.current.active = false;
      const endX = e.clientX;
      const endY = e.clientY;
      const dragDistance = Math.hypot(endX - startX, endY - startY);
      const isTouch = pointerType === 'touch' || e.pointerType === 'touch';
      cancelCmReveal();
      cmRevealTimerRef.current = window.setTimeout(() => {
        cmRevealTimerRef.current = null;
        const view = viewRef.current;
        if (!view || cmPointerSelectingRef.current.active) return;
        if (!isTouch && !view.hasFocus) return;
        const next = buildSourceSelection(view, {
          dragDistance,
          clickCount,
          requireTriggerCheck: !isTouch,
          startY,
          endX,
          endY,
        });
        sourceSelRef.current = next;
        setSourceSel(next);
      }, SELECTION_BAR_REVEAL_DELAY_MS);
    };
    const onPointerCancel = (e: PointerEvent) => {
      const wasTouch =
        cmPointerSelectingRef.current.active &&
        (cmPointerSelectingRef.current.pointerType === 'touch' || e.pointerType === 'touch');
      cmPointerSelectingRef.current.active = false;
      if (!wasTouch) {
        cancelCmReveal();
        return;
      }
      // Mobile WebView long-press selection hands off to native selection handles via pointercancel
      cancelCmReveal();
      cmRevealTimerRef.current = window.setTimeout(() => {
        cmRevealTimerRef.current = null;
        const view = viewRef.current;
        if (!view || cmPointerSelectingRef.current.active || cmLastInputModeRef.current !== 'touch') return;
        const next = buildSourceSelection(view);
        sourceSelRef.current = next;
        setSourceSel(next);
      }, SELECTION_BAR_REVEAL_DELAY_MS);
    };
    scroller?.addEventListener('scroll', dismissSourceSel, { passive: true });
    window.addEventListener('resize', dismissSourceSel, { passive: true });
    window.addEventListener('pointerup', onPointerUp, true);
    window.addEventListener('pointercancel', onPointerCancel, true);
    return () => {
      scroller?.removeEventListener('scroll', dismissSourceSel);
      window.removeEventListener('resize', dismissSourceSel);
      window.removeEventListener('pointerup', onPointerUp, true);
      window.removeEventListener('pointercancel', onPointerCancel, true);
    };
  }, [effectiveMode, buildSourceSelection, cancelCmReveal, dismissSourceSel]);

  // Mount / destroy CodeMirror 6 ONLY for Source mode (Live mode uses RichNoteEditor WYSIWYG)
  useEffect(() => {
    lastEmittedRawRef.current = null;
    cmPointerSelectingRef.current.active = false;
    dismissSourceSel();
    if (effectiveMode !== 'source' || !hostRef.current) {
      viewRef.current?.destroy();
      viewRef.current = null;
      if (effectiveMode === 'read') {
        dataRef.current.onHistoryChange?.({ canUndo: false, canRedo: false });
      }
      return;
    }

    const cb = {
      src: () => dataRef.current.src,
      vaultId: () => dataRef.current.vaultId,
      notePath: () => dataRef.current.notePath,
      allNotes: () => dataRef.current.allNotes,
      allTags: () => dataRef.current.allTags,
      onOpenWikilink: (target: string) => dataRef.current.onOpenWikilink(target),
      onPasteImage: handlePasteImage,
      onAskAi: () => dataRef.current.onAskAi?.(),
      onOpenWhiteboard: (req: { editSrc?: string; insertRange?: { from: number; to: number } }) => {
        openWhiteboard(req);
      },
    };

    const state = EditorState.create({
      doc: expectedDoc,
      extensions: [
        history(),
        markdown({ base: markdownLanguage }),
        syntaxHighlighting(defaultHighlightStyle, { fallback: true }),
        EditorView.lineWrapping,
        cmFindField,
        keymap.of([indentWithTab, ...defaultKeymap, ...historyKeymap]),
        lpCompRef.current.of(createLivePreviewExtension(cb, false, false)),
        EditorView.updateListener.of((u) => {
          if (u.docChanged && !externalSyncRef.current) {
            const docText = u.state.doc.toString();
            lastEmittedRawRef.current = docText;
            dataRef.current.onChangeRaw(docText);
          }
          if (u.docChanged && u.state.field(cmFindField).query?.search) {
            dataRef.current.onFindStateChange?.(summarizeCmFind(u.state.field(cmFindField)));
          }
          if (u.docChanged || u.selectionSet) {
            dataRef.current.onHistoryChange?.({
              canUndo: undoDepth(u.state) > 0,
              canRedo: redoDepth(u.state) > 0,
            });
          }
          if (u.selectionSet || u.docChanged || u.focusChanged) {
            if (cmPointerSelectingRef.current.active) {
              if (sourceSelRef.current) dismissSourceSel();
              return;
            }
            if (u.focusChanged && !u.view.hasFocus) {
              cancelCmReveal();
              window.setTimeout(() => {
                if (viewRef.current?.hasFocus) return;
                if (!document.activeElement?.closest('.note-selection-bar')) {
                  dismissSourceSel();
                }
              }, 100);
              return;
            }
            if (u.docChanged && !sourceSelRef.current) {
              cancelCmReveal();
            }
            const selEmpty = u.state.selection.main.empty;
            if (selEmpty) {
              if (sourceSelRef.current || cmRevealTimerRef.current !== null) dismissSourceSel();
            } else if (sourceSelRef.current) {
              const next = buildSourceSelection(u.view);
              sourceSelRef.current = next;
              setSourceSel(next);
            } else if (cmLastInputModeRef.current === 'touch' && u.selectionSet) {
              cancelCmReveal();
              cmRevealTimerRef.current = window.setTimeout(() => {
                cmRevealTimerRef.current = null;
                const curView = viewRef.current;
                if (!curView || cmPointerSelectingRef.current.active || cmLastInputModeRef.current !== 'touch') return;
                const next = buildSourceSelection(curView);
                sourceSelRef.current = next;
                setSourceSel(next);
              }, SELECTION_BAR_REVEAL_DELAY_MS);
            }
          }
        }),
      ],
    });

    const view = new EditorView({ state, parent: hostRef.current });
    viewRef.current = view;
    dataRef.current.onHistoryChange?.({ canUndo: false, canRedo: false });
    return () => {
      cmPointerSelectingRef.current.active = false;
      dismissSourceSel();
      view.destroy();
      viewRef.current = null;
    };
    // Intentionally remount when switching note or switching between live / source / read
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [noteKey, effectiveMode]);

  // Sync external disk updates (PropertiesPanel, Obsidian, AI Direct Write, Undo, Diff Accept) into CM6 Source mode
  useEffect(() => {
    const view = viewRef.current;
    if (!view || effectiveMode !== 'source') return;
    // Skip re-sync when `detail.raw` matches the exact text this editor just emitted
    if (lastEmittedRawRef.current !== null && detail.raw === lastEmittedRawRef.current) return;
    lastEmittedRawRef.current = null;
    const cur = view.state.doc.toString();
    if (cur === expectedDoc) return;
    dismissSourceSel();
    externalSyncRef.current = true;
    try {
      const sel = view.state.selection.main;
      const clamp = Math.min(sel.anchor, expectedDoc.length);
      view.dispatch({
        changes: { from: 0, to: cur.length, insert: expectedDoc },
        selection: { anchor: clamp },
      });
    } finally {
      externalSyncRef.current = false;
    }
  }, [detail.raw, expectedDoc, effectiveMode]);

  const lastAppliedJumpKeyRef = useRef('');
  const jumpCtxRef = useRef({
    outline: detail.outline,
    blocks: detail.blocks,
    prefixLines: split.prefixLines,
    useFallbackRead,
    useRichVisual,
  });
  jumpCtxRef.current = {
    outline: detail.outline,
    blocks: detail.blocks,
    prefixLines: split.prefixLines,
    useFallbackRead,
    useRichVisual,
  };

  // Jump to line / heading / block anchor (from Outline / Backlinks / Wikilinks / Search).
  // Keyed by (vaultId, path, jumpLine.seq) so auto-save detail refreshes or mode switches never hijack cursor/scroll.
  useEffect(() => {
    if (!jumpLine) return;
    const jumpKey = `${detail.meta.vaultId}::${detail.meta.path}::${jumpLine.seq}`;
    if (lastAppliedJumpKeyRef.current === jumpKey) return;
    lastAppliedJumpKeyRef.current = jumpKey;

    const { outline, blocks, prefixLines, useFallbackRead: fallbackRead, useRichVisual: richVisual } =
      jumpCtxRef.current;
    const anchorLine =
      jumpLine.blockId || jumpLine.heading
        ? resolveNoteAnchorLine({ blockId: jumpLine.blockId, heading: jumpLine.heading }, outline, blocks)
        : null;
    const resolvedLine = anchorLine ?? jumpLine.line ?? null;

    if (fallbackRead) {
      const root = readRef.current;
      if (!root) return;
      if (jumpLine.blockId) {
        const needle = `^${jumpLine.blockId}`;
        const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
        let cur = walker.nextNode();
        while (cur) {
          if (cur.nodeValue && cur.nodeValue.includes(needle) && cur.parentElement) {
            const blockEl =
              cur.parentElement.closest<HTMLElement>('p, li, blockquote, pre, tr, h1, h2, h3, h4, h5, h6') ??
              cur.parentElement;
            blockEl.scrollIntoView({ block: 'center', behavior: 'smooth' });
            blockEl.classList.remove('nw-jump-flash');
            void blockEl.offsetWidth;
            blockEl.classList.add('nw-jump-flash');
            window.setTimeout(() => blockEl.classList.remove('nw-jump-flash'), 1800);
            return;
          }
          cur = walker.nextNode();
        }
      }
      const bodyOutline = outline.filter((h) => h.line > prefixLines);
      const idx = resolvedLine !== null ? bodyOutline.findIndex((h) => h.line === resolvedLine) : -1;
      const headings = root.querySelectorAll<HTMLElement>('h1, h2, h3, h4, h5, h6');
      const targetEl = idx >= 0 && headings[idx] ? headings[idx] : root;
      targetEl.scrollIntoView({ block: 'start', behavior: 'smooth' });
      return;
    }

    if (richVisual) {
      if (jumpLine.blockId) {
        const matched = richRef.current?.jumpToBlockId(jumpLine.blockId, { flash: true });
        if (matched !== false) return;
      }
      if (resolvedLine !== null) {
        richRef.current?.jumpToLine(resolvedLine, { flash: true });
        return;
      }
      if (jumpLine.heading) {
        const bodyOutline = outline.filter((h) => h.line > prefixLines);
        const hLow = jumpLine.heading.trim().replace(/\s+/g, ' ').toLowerCase();
        const idx = bodyOutline.findIndex((h) => h.text.trim().replace(/\s+/g, ' ').toLowerCase() === hLow);
        if (idx >= 0) {
          richRef.current?.jumpToHeadingIndex(idx);
        }
      }
      return;
    }

    const view = viewRef.current;
    if (!view) return;
    let targetLine = resolvedLine;
    if (targetLine === null && jumpLine.blockId) {
      const needle = `^${jumpLine.blockId}`;
      const docText = view.state.doc.toString();
      const idx = docText.indexOf(needle);
      if (idx >= 0) targetLine = view.state.doc.lineAt(idx).number;
    }
    if (targetLine === null) return;
    const clamped = Math.max(1, Math.min(targetLine, view.state.doc.lines));
    const line = view.state.doc.line(clamped);
    view.dispatch({
      selection: { anchor: line.from },
      effects: EditorView.scrollIntoView(line.from, { y: 'center' }),
    });
    view.focus();
  }, [jumpLine, detail.meta.vaultId, detail.meta.path]);

  // Inline AI diff hunks when a pending AI proposal exists for this note
  const diffSummary = useMemo(() => {
    const proposed = pendingProposedRaw ?? pendingWrite?.proposedRaw;
    if (!pendingWrite || !proposed) return null;
    return computeNoteDiff(detail.raw, proposed);
  }, [detail.raw, pendingWrite, pendingProposedRaw]);

  // Fallback read-only HTML rendering for oversized notes (> 120 KB) that bypass ProseMirror
  const readRendered = useMemo(() => {
    if (!useFallbackRead) return { html: '', diagrams: [] as { source: string; closed: boolean }[], maths: [] as { tex: string; display: boolean }[], marker: '' };
    return renderDiagramMarkdown(split.body, { extraExtensions: [createNoteReadExtensions()] });
  }, [split.body, useFallbackRead]);
  readRenderedRef.current = readRendered;

  useEffect(() => {
    if (!useFallbackRead || !readRef.current) return;
    let alive = true;
    const createdBlobUrls: string[] = [];
    const root = readRef.current;
    // Enable task-list checkboxes so Read Mode clicks trigger onToggleReadCheck instead of being swallowed by `disabled`
    root.querySelectorAll<HTMLInputElement>('li > input[type="checkbox"], li > p > input[type="checkbox"]').forEach((cb) => {
      cb.disabled = false;
      cb.removeAttribute('disabled');
    });
    root.querySelectorAll<HTMLElement>('.md-rimg').forEach((el) => {
      const srcAttr = el.dataset.src ?? '';
      if (!srcAttr) return;
      if (/^https?:\/\//i.test(srcAttr)) {
        // Follow app privacy policy: remote web images require explicit click-to-load and use `no-referrer`
        hydrateWebImage(el, srcAttr, el.dataset.alt ?? '');
        return;
      }
      const isBoard = isExcalidrawAsset(srcAttr);
      if (isBoard) {
        el.classList.add('cm-lp-board-card');
        el.dataset.whiteboardSrc = srcAttr;
        el.title = t('whiteboardEditTitle');
      }
      void loadNoteAssetUrl(
        detail.meta.vaultId,
        srcAttr,
        isDraftNotePath(detail.meta.path) ? undefined : detail.meta.path,
        src,
      ).then((url) => {
        if (!alive || !url) return;
        const img = document.createElement('img');
        img.src = url;
        img.className = isBoard ? 'cm-lp-img cm-lp-board-img' : 'cm-lp-img';
        if (isBoard) {
          const badge = document.createElement('span');
          badge.className = 'cm-lp-board-badge';
          badge.textContent = `✎ ${t('whiteboardEditBadge')}`;
          el.replaceChildren(img, badge);
        } else {
          el.replaceChildren(img);
        }
      });
    });
    if (readRendered.diagrams.length > 0) {
      root.querySelectorAll<HTMLElement>(`[data-diagram="${readRendered.marker}"]`).forEach((el) => {
        const idx = Number(el.dataset.index);
        const item = readRendered.diagrams[idx];
        if (!item) return;
        el.classList.add('cm-lp-diagram');
        el.textContent = 'Mermaid…';
        void renderDiagram(item.source, appDark, 'Inter, sans-serif', 13)
          .then((res) => {
            if (!alive || !res.svg) return;
            const blob = new Blob([res.svg], { type: 'image/svg+xml' });
            const url = URL.createObjectURL(blob);
            createdBlobUrls.push(url);
            const img = document.createElement('img');
            img.src = url;
            img.alt = 'Mermaid diagram';
            img.className = 'cm-lp-diagram-img';
            el.replaceChildren(img);
          })
          .catch(() => {
            if (alive) el.textContent = item.source;
          });
      });
    }
    if (readRendered.maths.length > 0) {
      void loadKatex()
        .then((katex) => {
          if (!alive) return;
          root.querySelectorAll<HTMLElement>(`[data-math="${readRendered.marker}"]`).forEach((el) => {
            const idx = Number(el.dataset.index);
            const item = readRendered.maths[idx];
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
    if (readFindRef.current.query?.search) {
      applyReadSearch(readFindRef.current.query, false);
    }
    return () => {
      alive = false;
      for (const u of createdBlobUrls) URL.revokeObjectURL(u);
    };
  }, [readRendered, useFallbackRead, src, detail.meta.vaultId, detail.meta.path, assetRev, appDark]);

  const checkboxLines = useMemo(() => {
    const lines: number[] = [];
    const bodyLines = split.body.split(/\r?\n/);
    let fenceChar = '';
    let fenceLen = 0;
    for (let i = 0; i < bodyLines.length; i++) {
      const stripped = bodyLines[i].replace(/^\s*(?:>\s*)*/, '');
      const fm = /^(`{3,}|~{3,})(.*)$/.exec(stripped);
      if (fm) {
        const ch = fm[1][0];
        const len = fm[1].length;
        if (!fenceChar) {
          if (!(ch === '`' && fm[2].includes('`'))) {
            fenceChar = ch;
            fenceLen = len;
          }
          continue;
        }
        if (ch === fenceChar && len >= fenceLen && !fm[2].trim()) {
          fenceChar = '';
          fenceLen = 0;
          continue;
        }
      }
      if (!fenceChar && /^(?:[-*+]|\d+[.)])\s+\[[ xX]\](?:\s|$)/.test(stripped)) {
        lines.push(split.prefixLines + i + 1);
      }
    }
    return lines;
  }, [split.body, split.prefixLines]);

  const onReadClick = (e: React.MouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement;
    const wb = target.closest<HTMLElement>('[data-whiteboard-src]');
    if (wb?.dataset.whiteboardSrc) {
      e.preventDefault();
      openWhiteboard({ editSrc: wb.dataset.whiteboardSrc });
      return;
    }
    const wl = target.closest<HTMLElement>('[data-wikilink]');
    if (wl) {
      e.preventDefault();
      const dest = wl.dataset.wikilink;
      if (dest) onOpenWikilink(dest, { newTab: e.metaKey || e.ctrlKey });
      return;
    }
    const relLink = target.closest<HTMLElement>('a.md-file[data-path]');
    if (relLink?.dataset.path) {
      const rawPath = relLink.dataset.path.trim();
      const hashIdx = rawPath.indexOf('#');
      const basePath = hashIdx >= 0 ? rawPath.slice(0, hashIdx) : rawPath;
      const frag = hashIdx >= 0 ? rawPath.slice(hashIdx) : '';
      if (/\.md$/i.test(basePath)) {
        e.preventDefault();
        const curDir = detail.meta.path.includes('/') ? detail.meta.path.slice(0, detail.meta.path.lastIndexOf('/')) : '';
        const parts = (basePath.startsWith('/') ? basePath.slice(1) : curDir ? `${curDir}/${basePath}` : basePath).split('/');
        const resolved: string[] = [];
        for (const p of parts) {
          if (!p || p === '.') continue;
          if (p === '..') resolved.pop();
          else resolved.push(p);
        }
        if (resolved.length > 0) {
          onOpenWikilink(`${resolved.join('/')}${frag}`, { newTab: e.metaKey || e.ctrlKey });
        }
        return;
      }
    }
    if (target instanceof HTMLImageElement && target.src && !target.classList.contains('cm-lp-board-img')) {
      e.preventDefault();
      openImage(target.src);
      return;
    }
    if (target instanceof HTMLInputElement && target.type === 'checkbox') {
      const boxes = Array.from(
        readRef.current?.querySelectorAll<HTMLInputElement>('li > input[type="checkbox"], li > p > input[type="checkbox"]') ?? [],
      );
      const idx = boxes.indexOf(target);
      const lineNo = idx >= 0 ? checkboxLines[idx] : undefined;
      if (!lineNo || onToggleReadCheck(lineNo, target.checked) === false) {
        target.checked = !target.checked;
      }
    }
  };

  const onReadContextMenu = (e: React.MouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement;
    if (target instanceof HTMLImageElement && target.src) {
      e.preventDefault();
      imageMenu(e, target.src);
    }
  };

  const handleWhiteboardSaved = (res: WhiteboardSaveResult) => {
    const req = whiteboardReq;
    setWhiteboardReq(null);
    if (res.overwritten) {
      return;
    }
    if (effectiveMode === 'live' && richRef.current) {
      if (typeof req?.replaceMermaidPos === 'number') {
        richRef.current.replaceNodeWithWhiteboard(
          req.replaceMermaidPos,
          res.relPath,
          t('whiteboardAlt'),
          req.initialMermaidCode,
        );
      } else {
        richRef.current.insertWhiteboard(res.relPath, t('whiteboardAlt'), req?.insertRange);
      }
      return;
    }
    const view = viewRef.current;
    if (view) {
      const docLen = view.state.doc.length;
      const from = Math.min(req?.insertRange?.from ?? view.state.selection.main.from, docLen);
      const to = Math.min(req?.insertRange?.to ?? view.state.selection.main.to, docLen);
      const lineBefore = view.state.doc.lineAt(from);
      const needsLeadNl = from > lineBefore.from && lineBefore.text.slice(0, from - lineBefore.from).trim().length > 0;
      const insert = `${needsLeadNl ? '\n' : ''}${res.markdown}\n\n`;
      const nextAnchor = from + insert.length;
      view.dispatch({
        changes: { from, to, insert },
        selection: { anchor: nextAnchor },
        effects: [refreshAssetsEffect.of(getNoteAssetRev()), EditorView.scrollIntoView(nextAnchor, { y: 'center' })],
      });
    } else {
      const sep = detail.raw.endsWith('\n') ? '\n' : '\n\n';
      dataRef.current.onChangeRaw(`${detail.raw}${sep}${res.markdown}\n`);
    }
  };

  const handleWhiteboardDeleted = () => {
    const editSrc = whiteboardReq?.editSrc;
    setWhiteboardReq(null);
    if (!editSrc) return;
    if (effectiveMode === 'live' && richRef.current) {
      richRef.current.deleteWhiteboardBySrc(editSrc);
      return;
    }
    // Remove matching markdown / wikilink embed from raw note in Source or Read mode
    const escaped = editSrc.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const re = new RegExp(`^\\s*(?:!\\[[^\\]]*\\]\\(${escaped}\\)|!\\[\\[${escaped}(?:\\|[^\\]]*)?\\]\\])\\s*$\\n?`, 'm');
    const nextRaw = detail.raw.replace(re, '');
    if (nextRaw !== detail.raw) {
      dataRef.current.onChangeRaw(nextRaw);
    }
  };

  const applyInlineFormat = (before: string, after = before) => {
    const view = viewRef.current;
    if (!view) return;
    wrapSelection(view, before, after);
    view.focus();
  };

  return (
    <div className="note-editor-shell">
      {isLarge && mode === 'live' && (
        <div className="note-notice-bar">{t('largeFileNotice')}</div>
      )}

      {/* Inline AI Diff Review Hunks (Confirm Mode) */}
      {diffSummary && diffSummary.hunks.length > 0 && (
        <div className="note-diff-stack">
          {diffSummary.hunks.map((h) => (
            <div key={h.id} className="note-diff-hunk">
              <div className="note-diff-hunk-hd">
                <span>
                  {t('diffLineRange', { from: h.startLine, to: h.endLine })}
                  {pendingWrite?.summary ? ` · ${pendingWrite.summary}` : ''}
                </span>
                <div className="note-diff-hunk-acts">
                  {onRejectHunk && (
                    <button type="button" className="btn xs" onClick={() => onRejectHunk(h.id)}>
                      {t('reject')}
                    </button>
                  )}
                  {onAcceptHunk && (
                    <button type="button" className="btn xs note-btn-accept" onClick={() => onAcceptHunk(h.id)}>
                      <Icon name="check" size={11} /> {t('approve')}
                    </button>
                  )}
                </div>
              </div>
              <div className="note-diff-lines">
                {h.removed.map((ln, idx) => (
                  <div key={`r-${idx}`} className="note-diff-line del">
                    <span className="note-diff-sign">{'-'}</span>
                    <span>{ln || ' '}</span>
                  </div>
                ))}
                {h.added.map((ln, idx) => (
                  <div key={`a-${idx}`} className="note-diff-line add">
                    <span className="note-diff-sign">{'+'}</span>
                    <span>{ln || ' '}</span>
                  </div>
                ))}
              </div>
            </div>
          ))}
        </div>
      )}

      {/* Compact, non-wrapping Feishu-style floating selection toolbar (Source mode CM6) */}
      {sourceSel && effectiveMode === 'source' && (
        <NoteSelectionBar
          selectionKey={`${sourceSel.range.from}:${sourceSel.range.to}`}
          text={sourceSel.ctx.text}
          lines={sourceSel.lines}
          bounds={sourceSel.bounds}
          pointer={sourceSel.pointer}
          onAskAi={onAskAiSelection ? () => onAskAiSelection(sourceSel.ctx) : undefined}
          onBold={() => applyInlineFormat('**')}
          onItalic={() => applyInlineFormat('*')}
          onStrike={() => applyInlineFormat('~~')}
          onCode={() => applyInlineFormat('`')}
          onHighlight={() => applyInlineFormat('==')}
          onApplyLink={(href) => {
            const view = viewRef.current;
            if (!view) return;
            const { from, to } = sourceSel.range;
            if (from < 0 || to > view.state.doc.length) return;
            const selected = view.state.doc.sliceString(from, to);
            const insert = `[${selected}](${formatMarkdownLinkDest(href)})`;
            view.dispatch({
              changes: { from, to, insert },
              selection: { anchor: from + 1, head: from + 1 + selected.length },
            });
            view.focus();
          }}
          onCancelLinkEdit={() => {
            const view = viewRef.current;
            if (!view) return;
            const { from, to } = sourceSel.range;
            if (from >= 0 && to <= view.state.doc.length) {
              view.dispatch({ selection: { anchor: from, head: to } });
            }
            view.focus();
          }}
          onWikilink={() => applyInlineFormat('[[', ']]')}
          onExtract={
            onExtractSelection
              ? () => {
                  const range = sourceSel.range;
                  const originView = viewRef.current;
                  const originSrc = dataRef.current.src;
                  const originVault = dataRef.current.vaultId;
                  const originPath = dataRef.current.notePath;
                  const expectedText = sourceSel.ctx.text;
                  onExtractSelection(sourceSel.ctx.text, (rep) => {
                    if (
                      !originView ||
                      viewRef.current !== originView ||
                      dataRef.current.src !== originSrc ||
                      dataRef.current.vaultId !== originVault ||
                      dataRef.current.notePath !== originPath
                    ) {
                      return;
                    }
                    if (
                      range.from < 0 ||
                      range.to > originView.state.doc.length ||
                      originView.state.doc.sliceString(range.from, range.to).trim() !== expectedText
                    ) {
                      return;
                    }
                    originView.dispatch({ changes: { from: range.from, to: range.to, insert: rep } });
                  });
                }
              : undefined
          }
          onDismiss={dismissSourceSel}
        />
      )}

      {useFallbackRead ? (
        <div
          ref={readRef}
          className="note-read-view md"
          onClick={onReadClick}
          onContextMenu={onReadContextMenu}
          dangerouslySetInnerHTML={{ __html: readRendered.html }}
        />
      ) : useRichVisual ? (
        <RichNoteEditor
          key={sessionKey}
          ref={richRef}
          src={src}
          vaultId={detail.meta.vaultId}
          notePath={detail.meta.path}
          body={split.body}
          prefixLines={split.prefixLines}
          readOnly={effectiveMode === 'read'}
          allNotes={allNotes}
          assetRev={assetRev}
          onChangeBody={(nextBody) => {
            const fullRaw = `${prefixRef.current}${nextBody}`;
            lastEmittedRawRef.current = fullRaw;
            dataRef.current.onChangeRaw(fullRaw);
          }}
          onToggleReadCheck={(checkboxIdx, checked) => {
            const lineNo = checkboxLines[checkboxIdx];
            if (!lineNo) return false;
            return onToggleReadCheck(lineNo, checked) !== false;
          }}
          onOpenWikilink={(target, opts) => dataRef.current.onOpenWikilink(target, opts)}
          onOpenNoteAtLine={onOpenNoteAtLine}
          onOpenWhiteboard={(req) => openWhiteboard(req)}
          onAskAi={onAskAi}
          onAskAiSelection={onAskAiSelection}
          onExtractSelection={onExtractSelection}
          onHistoryChange={(st) => dataRef.current.onHistoryChange?.(st)}
          onFindStateChange={(st) => dataRef.current.onFindStateChange?.(st)}
        />
      ) : (
        <div
          ref={hostRef}
          className="note-cm-host mode-source"
          onPointerDown={(e) => {
            const target = e.target as HTMLElement | null;
            if (!target?.closest('.cm-content') || target.closest('button, input, textarea, select')) {
              dismissSourceSel();
              return;
            }
            if (e.pointerType === 'mouse' && e.button !== 0) {
              dismissSourceSel();
              return;
            }
            dismissSourceSel();
            cmLastInputModeRef.current = e.pointerType === 'touch' ? 'touch' : 'mouse';
            const clickInfo = computeClickCount(cmLastPointerDownRef.current, Date.now(), e.clientX, e.clientY, e.detail);
            cmLastPointerDownRef.current = clickInfo;
            cmPointerSelectingRef.current = {
              active: true,
              pointerType: e.pointerType || 'mouse',
              startX: e.clientX,
              startY: e.clientY,
              clickCount: clickInfo.count,
            };
          }}
          onContextMenu={dismissSourceSel}
          onKeyDown={(e) => {
            if (e.key === 'Escape') {
              const hadBar = Boolean(sourceSelRef.current);
              dismissSourceSel();
              if (hadBar) e.preventDefault();
              return;
            }
            if (e.key === 'Shift' || e.key === 'Control' || e.key === 'Meta' || e.key === 'Alt') return;
            cmLastInputModeRef.current = 'keyboard';
            const keyLower = e.key.toLowerCase();
            const mod = e.metaKey || e.ctrlKey;
            if (mod && (keyLower === 'c' || keyLower === 'x' || keyLower === 'a')) {
              dismissSourceSel();
              return;
            }
            if (!mod) {
              dismissSourceSel();
            }
          }}
        />
      )}

      {whiteboardReq && (
        <Suspense
          fallback={
            <div className="excalidraw-modal-bg">
              <div className="excalidraw-loading">{t('whiteboardLoading')}</div>
            </div>
          }
        >
          <ExcalidrawModal
            key={whiteboardReq.reqId}
            src={src}
            vaultId={detail.meta.vaultId}
            notePath={isDraftNotePath(detail.meta.path) ? '' : detail.meta.path}
            editSrc={whiteboardReq.editSrc}
            preset={whiteboardReq.preset}
            initialMermaidCode={whiteboardReq.initialMermaidCode}
            onSaved={handleWhiteboardSaved}
            onDelete={whiteboardReq.editSrc ? handleWhiteboardDeleted : undefined}
            onClose={() => setWhiteboardReq(null)}
          />
        </Suspense>
      )}
    </div>
  );
});
