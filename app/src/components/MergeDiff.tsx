import { forwardRef, type ReactNode, useEffect, useImperativeHandle, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { isImeComposing } from '../keyboard';
import { ChangeSet, Compartment, EditorState, StateEffect, StateField, Text, type Extension } from '@codemirror/state';
import {
  BlockType,
  crosshairCursor,
  Decoration,
  type BlockInfo,
  type DecorationSet,
  drawSelection,
  EditorView,
  gutter,
  GutterMarker,
  highlightActiveLine,
  highlightActiveLineGutter,
  highlightSpecialChars,
  keymap,
  lineNumbers,
  rectangularSelection,
  WidgetType,
} from '@codemirror/view';
import { closeBrackets, closeBracketsKeymap } from '@codemirror/autocomplete';
import { history, historyKeymap, indentWithTab } from '@codemirror/commands';
import { bracketMatching, foldGutter, foldKeymap, indentOnInput, indentUnit, LanguageDescription, syntaxHighlighting } from '@codemirror/language';
import { highlightSelectionMatches, searchPanelOpen } from '@codemirror/search';
import { languages } from '@codemirror/language-data';
import { Chunk, getChunks, getOriginalDoc, MergeView, originalDocChangeEffect, unifiedMergeView } from '@codemirror/merge';
import { getT, useLang } from '../i18n';
import { detectEol, detectIndent } from '../textFormat';
import {
  applyGoto,
  editorDefaultKeymap,
  foldMarker,
   highlight,
  measureSelectionChip,
  openEditorContextMenu,
  searchPhrases,
  theme,
  type EditorMenuCtx,
  type GotoTarget,
} from './CodeEditor';
import { editorSearchExtension, editorSearchKeymap } from './EditorSearchPanel';
import { editorCodeNavExtension, isNavMod, type NavTrigger } from './EditorCodeNav';
import { DiffOverviewRuler, type DiffOverviewRulerHandle } from './DiffOverviewRuler';
import {
  computeActiveChunkIndex,
  shouldShowDiffMarks,
  type DiffRulerChunk,
  type DiffRulerReview,
  type DiffRulerStats,
} from '../diffOverviewModel';
import {
  computeGutterPlusPosition,
  extendRangeWithShift,
  formatCommentLoc,
  isCommentDraftCompatible,
  matchDeletedChunkIndex,
  normalizeLineRange,
  resolveCommentFilename,
} from '../mergeDiffGutter';
import { Icon } from './Icon';
import type { MenuItem } from './Overlay';

const t = getT('diffView');
const tx = getT('filePanel');

// Full-file diff in the file panel:
// - Default layout is single-file inline ("unified"): one CodeMirror editor showing the full file with deleted lines in red
//   above added lines in green, syntax highlighting on both, and direct editing + Ctrl+S saving when viewing working-tree changes.
// - Side-by-side ("split") aligns two CodeMirror editors with synced scrolling and a draggable divider.
// - Hovering any line reveals a "+" trigger strictly inside the left gutter (click or drag across lines to open an in-flow
//   inline comment composer); hunk-level actions live in the right-click menu; selecting lines reveals "+ Add to chat (Ctrl+L)".

const DIFF_CONFIG = { scanLimit: 500, timeout: 300 };
const COLLAPSE = { margin: 3, minSize: 4 };
const CTX_LINES = 3;

export interface InlineReviewPlacement {
  id: string;
  line: number;
  side?: 'a' | 'b';
  severity?: 'high' | 'medium' | 'low';
  title?: string;
}

function textSpanOfBlock(blk: BlockInfo): { top: number; bottom: number } {
  if (Array.isArray(blk.type)) {
    let minTop = Infinity;
    let maxBottom = -Infinity;
    for (const part of blk.type) {
      if (part.type === BlockType.Text) {
        if (part.top < minTop) minTop = part.top;
        if (part.bottom > maxBottom) maxBottom = part.bottom;
      }
    }
    if (Number.isFinite(minTop)) return { top: minTop, bottom: maxBottom };
  }
  return { top: blk.top, bottom: blk.bottom };
}

function beforeWidgetSpanOfBlock(blk: BlockInfo): { top: number; bottom: number } | null {
  if (Array.isArray(blk.type)) {
    let minTop = Infinity;
    let maxBottom = -Infinity;
    for (const part of blk.type) {
      if (part.type === BlockType.WidgetBefore) {
        if (part.top < minTop) minTop = part.top;
        if (part.bottom > maxBottom) maxBottom = part.bottom;
      }
    }
    if (Number.isFinite(minTop)) return { top: minTop, bottom: maxBottom };
  } else if (blk.type === BlockType.WidgetBefore) {
    return { top: blk.top, bottom: blk.bottom };
  }
  return null;
}

function rulerChunksEqual(a: readonly DiffRulerChunk[], b: readonly DiffRulerChunk[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const x = a[i];
    const y = b[i];
    if (
      x.index !== y.index ||
      x.hasDel !== y.hasDel ||
      x.hasAdd !== y.hasAdd ||
      x.fromLine !== y.fromLine ||
      x.toLine !== y.toLine ||
      x.added !== y.added ||
      x.deleted !== y.deleted ||
      Math.abs(x.topRatio - y.topRatio) > 0.0005 ||
      Math.abs(x.heightRatio - y.heightRatio) > 0.0005 ||
      Math.abs(x.docTop - y.docTop) > 0.5 ||
      Math.abs(x.docBottom - y.docBottom) > 0.5
    ) {
      return false;
    }
  }
  return true;
}

function rulerReviewsEqual(a: readonly DiffRulerReview[], b: readonly DiffRulerReview[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const x = a[i];
    const y = b[i];
    if (
      x.id !== y.id ||
      x.line !== y.line ||
      x.severity !== y.severity ||
      x.title !== y.title ||
      Math.abs(x.topRatio - y.topRatio) > 0.0005
    ) {
      return false;
    }
  }
  return true;
}

class ReviewSlotWidget extends WidgetType {
  readonly id: string;
  readonly line: number;
  private readonly mount: (id: string, dom: HTMLElement) => void;
  private readonly unmount: (id: string, dom: HTMLElement) => void;

  constructor(
    id: string,
    line: number,
    mount: (id: string, dom: HTMLElement) => void,
    unmount: (id: string, dom: HTMLElement) => void,
  ) {
    super();
    this.id = id;
    this.line = line;
    this.mount = mount;
    this.unmount = unmount;
  }

  eq(other: ReviewSlotWidget) {
    return other.id === this.id && other.line === this.line;
  }

  toDOM(view: EditorView) {
    const dom = document.createElement('div');
    dom.className = 'cm-review-widget-slot';
    dom.dataset.reviewId = this.id;
    const ro = new ResizeObserver(() => {
      try {
        view.requestMeasure();
      } catch {
        /* ignore after view destroy */
      }
    });
    ro.observe(dom);
    (dom as HTMLElement & { __yiRevRo?: ResizeObserver }).__yiRevRo = ro;
    this.mount(this.id, dom);
    return dom;
  }

  destroy(dom: HTMLElement) {
    const ro = (dom as HTMLElement & { __yiRevRo?: ResizeObserver }).__yiRevRo;
    ro?.disconnect();
    this.unmount(this.id, dom);
  }

  ignoreEvent() {
    return true;
  }
}

interface ReviewWidgetEffectSpec {
  items: InlineReviewPlacement[];
  mount: (id: string, dom: HTMLElement) => void;
  unmount: (id: string, dom: HTMLElement) => void;
}

const setInlineReviewsEffect = StateEffect.define<ReviewWidgetEffectSpec>();

function buildReviewDecos(doc: Text, spec: ReviewWidgetEffectSpec): DecorationSet {
  if (!spec.items.length || doc.lines < 1) return Decoration.none;
  const sorted = [...spec.items].sort((x, y) => x.line - y.line || x.id.localeCompare(y.id));
  const ranges = sorted.map((it) => {
    const ln = Math.max(1, Math.min(doc.lines, Math.floor(it.line)));
    const pos = doc.line(ln).to;
    return Decoration.widget({
      widget: new ReviewSlotWidget(it.id, ln, spec.mount, spec.unmount),
      block: true,
      side: 1,
    }).range(pos);
  });
  return Decoration.set(ranges, true);
}

const inlineReviewsField = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(value, tr) {
    for (const e of tr.effects) {
      if (e.is(setInlineReviewsEffect)) {
        return buildReviewDecos(tr.state.doc, e.value);
      }
    }
    return tr.docChanged ? value.map(tr.changes) : value;
  },
  provide: (f) => EditorView.decorations.from(f),
});

/** Check whether `line` (1-based) is hidden inside a CM6 block/replace widget such as `collapseUnchanged`. */
function isLineCollapsedInView(v: EditorView, line: number): boolean {
  if (v.state.doc.lines < 1) return false;
  const ln = Math.max(1, Math.min(v.state.doc.lines, Math.floor(line)));
  const info = v.state.doc.line(ln);
  for (const src of v.state.facet(EditorView.decorations)) {
    const set = typeof src === 'function' ? src(v) : src;
    let collapsed = false;
    set.between(info.from, info.to, (from, to, val) => {
      if (from < to && val.spec.widget && from <= info.from && to >= info.to) {
        collapsed = true;
        return false;
      }
    });
    if (collapsed) return true;
  }
  return false;
}

/** Resolve a unified `.cm-deletedChunk` DOM node to its chunk index (including EOF deletions where `ch.fromB > docLen`). */
function resolveDeletedChunkIdx(v: EditorView, chunks: readonly Chunk[], delNode: HTMLElement): number {
  try {
    const pos = v.posAtDOM(delNode);
    return matchDeletedChunkIndex(chunks, pos, v.state.doc.length);
  } catch {
    return -1;
  }
}

class CommentComposerSlotWidget extends WidgetType {
  readonly line: number;
  private readonly mount: (dom: HTMLElement) => void;
  private readonly unmount: (dom: HTMLElement) => void;

  constructor(line: number, mount: (dom: HTMLElement) => void, unmount: (dom: HTMLElement) => void) {
    super();
    this.line = line;
    this.mount = mount;
    this.unmount = unmount;
  }

  eq(other: CommentComposerSlotWidget) {
    return other.line === this.line;
  }

  toDOM(view: EditorView) {
    const dom = document.createElement('div');
    dom.className = 'cm-review-widget-slot cm-comment-composer-slot';
    const ro = new ResizeObserver(() => {
      try {
        view.requestMeasure();
      } catch {
        /* ignore after view destroy */
      }
    });
    ro.observe(dom);
    (dom as HTMLElement & { __yiComposerRo?: ResizeObserver }).__yiComposerRo = ro;
    this.mount(dom);
    return dom;
  }

  destroy(dom: HTMLElement) {
    const ro = (dom as HTMLElement & { __yiComposerRo?: ResizeObserver }).__yiComposerRo;
    ro?.disconnect();
    this.unmount(dom);
  }

  ignoreEvent() {
    return true;
  }
}

interface ComposerWidgetEffectSpec {
  line: number;
  mount: (dom: HTMLElement) => void;
  unmount: (dom: HTMLElement) => void;
}

const setInlineComposerEffect = StateEffect.define<ComposerWidgetEffectSpec | null>();

const inlineComposerField = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(value, tr) {
    for (const e of tr.effects) {
      if (e.is(setInlineComposerEffect)) {
        const spec = e.value;
        if (!spec || tr.state.doc.lines < 1) return Decoration.none;
        const ln = Math.max(1, Math.min(tr.state.doc.lines, Math.floor(spec.line)));
        const pos = tr.state.doc.line(ln).to;
        return Decoration.set(
          [
            Decoration.widget({
              widget: new CommentComposerSlotWidget(ln, spec.mount, spec.unmount),
              block: true,
              side: 1,
            }).range(pos),
          ],
          true,
        );
      }
    }
    return tr.docChanged ? value.map(tr.changes) : value;
  },
  provide: (f) => EditorView.decorations.from(f),
});

const gutterRangeLineDeco = Decoration.line({ class: 'cm-gutter-range-line' });
const setGutterRangeEffect = StateEffect.define<{ fromLine: number; toLine: number } | null>();

const gutterRangeField = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(value, tr) {
    for (const e of tr.effects) {
      if (e.is(setGutterRangeEffect)) {
        const range = e.value;
        if (!range || tr.state.doc.lines < 1) return Decoration.none;
        const { fromLine, toLine } = normalizeLineRange(range.fromLine, range.toLine, tr.state.doc.lines);
        const decos = [];
        for (let ln = fromLine; ln <= toLine; ln++) {
          decos.push(gutterRangeLineDeco.range(tr.state.doc.line(ln).from));
        }
        return Decoration.set(decos, true);
      }
    }
    return tr.docChanged ? value.map(tr.changes) : value;
  },
  provide: (f) => EditorView.decorations.from(f),
});

class EmptyCommentGutterSpacer extends GutterMarker {
  toDOM() {
    const span = document.createElement('span');
    span.className = 'cm-comment-gutter-spacer';
    return span;
  }
}

const commentGutterSpacer = new EmptyCommentGutterSpacer();
const commentPlusGutter = gutter({
  class: 'cm-comment-gutter',
  initialSpacer: () => commentGutterSpacer,
});

class SignMarker extends GutterMarker {
  sign: string;
  cls: string;
  constructor(sign: string, cls: string) {
    super();
    this.sign = sign;
    this.cls = cls;
  }
  toDOM() {
    const span = document.createElement('span');
    span.className = this.cls;
    span.textContent = this.sign;
    return span;
  }
}
// Only the bar in the gutter, no sign, as in Cursor
const delSignMarker = new SignMarker('', 'cm-all-del-sign');

const allDeletedGutter = gutter({
  class: 'cm-changeGutter cm-all-del-gutter',
  lineMarker: () => delSignMarker,
});

const mergeTheme = EditorView.theme({
  // Line-level diff look matching chat DiffView: faint line tints, a 2px bar in the gutter, no +/- signs and no
  // word-level boxes; removed lines are dimmed
  '&.cm-merge-a .cm-changedLine, .cm-deletedChunk': { backgroundColor: 'var(--df-del-line)' },
  '&.cm-merge-b .cm-changedLine, .cm-inlineChangedLine': { backgroundColor: 'var(--df-add-line)' },
  '& .cm-deletedLine, & .cm-deletedLine span': { color: 'var(--text-3)' },
  '.cm-deletedChunk': { paddingLeft: '6px' },
  // Lines with no counterpart on the other side: VS Code's diagonal fill
  '.cm-mergeSpacer': {
    backgroundImage: 'linear-gradient(-45deg, var(--df-diag) 12.5%, transparent 12.5%, transparent 50%, var(--df-diag) 50%, var(--df-diag) 62.5%, transparent 62.5%, transparent 100%)',
    backgroundSize: '8px 8px',
  },
  '.cm-collapsedLines': {
    background: 'var(--bg-2)',
    color: 'var(--text-2)',
    fontFamily: 'var(--font)',
    fontSize: '12px',
    padding: '3px 10px',
    borderTop: '1px solid var(--border)',
    borderBottom: '1px solid var(--border)',
  },
  '.cm-collapsedLines:hover': { color: 'var(--text)', background: 'var(--bg-3)' },
  '.cm-changeGutter': { width: '6px', paddingLeft: '0' },
  '&.cm-merge-a .cm-changedLineGutter, .cm-deletedLineGutter': {
    background: 'transparent',
    borderLeft: '2px solid var(--df-del-mark)',
  },
  '&.cm-merge-b .cm-changedLineGutter': {
    background: 'transparent',
    borderLeft: '2px solid var(--df-add-mark)',
  },
});

function phrases() {
  const p = { '$ unchanged lines': t('unchangedLinesPhrase') };
  return [searchPhrases(), EditorState.phrases.of(p)];
}

/** Side by side, each editor scrolls itself and the two follow each other both ways */
function syncScroll(a: EditorView, b: EditorView): () => void {
  let applying: HTMLElement | null = null;
  const follow = (from: HTMLElement, to: HTMLElement) => () => {
    if (applying === from) {
      applying = null;
      return;
    }
    const top = to.scrollTop;
    const left = to.scrollLeft;
    to.scrollTop = from.scrollTop;
    to.scrollLeft = from.scrollLeft;
    applying = to.scrollTop !== top || to.scrollLeft !== left ? to : null;
  };
  const fa = follow(a.scrollDOM, b.scrollDOM);
  const fb = follow(b.scrollDOM, a.scrollDOM);
  a.scrollDOM.addEventListener('scroll', fa, { passive: true });
  b.scrollDOM.addEventListener('scroll', fb, { passive: true });
  return () => {
    a.scrollDOM.removeEventListener('scroll', fa);
    b.scrollDOM.removeEventListener('scroll', fb);
  };
}

/** Keeps block review widgets framed inside the visible scrollport next to the gutter during horizontal code scrolling. */
function observeReviewViewport(v: EditorView): () => void {
  const sync = () => {
    const gutter = v.dom.querySelector('.cm-gutters');
    const gw = gutter ? Math.ceil(gutter.getBoundingClientRect().width) : 0;
    const vw = Math.max(200, Math.floor(v.scrollDOM.clientWidth - gw - 2));
    v.scrollDOM.style.setProperty('--cm-gutter-w', `${gw}px`);
    v.scrollDOM.style.setProperty('--cm-rev-w', `${vw}px`);
  };
  sync();
  const ro = new ResizeObserver(sync);
  ro.observe(v.scrollDOM);
  const gutter = v.dom.querySelector('.cm-gutters');
  if (gutter) ro.observe(gutter);
  const raf = requestAnimationFrame(sync);
  return () => {
    cancelAnimationFrame(raf);
    ro.disconnect();
  };
}

const norm = (s: string) => s.replace(/\r\n/g, '\n');

function spanChange(old: string, text: string): { from: number; to: number; insert: string } | null {
  if (old === text) return null;
  const max = Math.min(old.length, text.length);
  let start = 0;
  while (start < max && old.charCodeAt(start) === text.charCodeAt(start)) start++;
  let end = 0;
  while (end < max - start && old.charCodeAt(old.length - 1 - end) === text.charCodeAt(text.length - 1 - end)) end++;
  return { from: start, to: old.length - end, insert: text.slice(start, text.length - end) };
}

function patchDoc(view: EditorView, text: string) {
  const c = spanChange(view.state.doc.toString(), norm(text));
  if (c) view.dispatch({ changes: c });
}

function patchOriginal(view: EditorView, text: string) {
  const old = getOriginalDoc(view.state);
  const c = spanChange(old.toString(), norm(text));
  if (c) view.dispatch({ effects: originalDocChangeEffect(view.state, ChangeSet.of(c, old.length)) });
}

export interface DiffSnippet {
  kind: 'diff' | 'code';
  fromLine: number;
  toLine: number;
  side?: 'a' | 'b' | 'del-file';
  added?: number;
  deleted?: number;
  content: string;
}

/** Build a unified diff snippet (with up to CTX_LINES unchanged lines around it) for chunk `idx` */
function extractChunkSnippet(docA: Text, docB: Text, chunks: readonly Chunk[], idx: number): DiffSnippet | null {
  const ch = chunks[idx];
  if (!ch) return null;
  const delLines: string[] = [];
  let delStart = 1;
  let insAfterA = 0;
  if (ch.fromA < ch.toA && docA.length > 0) {
    delStart = docA.lineAt(Math.min(ch.fromA, docA.length)).number;
    const delEnd = docA.lineAt(Math.min(ch.endA, docA.length)).number;
    for (let l = delStart; l <= delEnd; l++) delLines.push(docA.line(l).text);
  } else if (docA.length > 0) {
    insAfterA = ch.fromA > docA.length ? docA.lines : docA.lineAt(ch.fromA).number - 1;
  }

  const addLines: string[] = [];
  let addStart = 1;
  let addEnd = 1;
  let anchorB = 1;
  let insAfterB = 0;
  if (ch.fromB < ch.toB && docB.length > 0) {
    addStart = docB.lineAt(Math.min(ch.fromB, docB.length)).number;
    addEnd = docB.lineAt(Math.min(ch.endB, docB.length)).number;
    for (let l = addStart; l <= addEnd; l++) addLines.push(docB.line(l).text);
  } else if (docB.length > 0) {
    if (ch.fromB > docB.length) {
      anchorB = docB.lines;
      insAfterB = docB.lines;
    } else {
      anchorB = docB.lineAt(ch.fromB).number;
      insAfterB = anchorB - 1;
    }
  }

  if (!delLines.length && !addLines.length) return null;

  const prev = idx > 0 ? chunks[idx - 1] : null;
  const minCtxB =
    docB.length === 0
      ? 1
      : prev
        ? prev.fromB < prev.toB
          ? docB.lineAt(Math.min(prev.endB, docB.length)).number + 1
          : prev.fromB > docB.length
            ? docB.lines + 1
            : docB.lineAt(prev.fromB).number
        : 1;
  const next = idx + 1 < chunks.length ? chunks[idx + 1] : null;
  const maxCtxB =
    docB.length === 0
      ? 0
      : next
        ? next.fromB > docB.length
          ? docB.lines
          : docB.lineAt(next.fromB).number - 1
        : docB.lines;

  const firstChangedB = addLines.length ? addStart : insAfterB + 1;
  const lastChangedB = addLines.length ? addEnd : insAfterB;
  const beforeCtx: string[] = [];
  if (docB.length > 0) {
    for (let l = Math.max(minCtxB, firstChangedB - CTX_LINES); l <= firstChangedB - 1; l++) beforeCtx.push(docB.line(l).text);
  }
  const afterCtx: string[] = [];
  if (docB.length > 0) {
    for (let l = lastChangedB + 1; l <= Math.min(maxCtxB, lastChangedB + CTX_LINES); l++) afterCtx.push(docB.line(l).text);
  }

  const oldStart = Math.max(0, (delLines.length ? delStart : insAfterA + 1) - beforeCtx.length);
  const oldCount = beforeCtx.length + delLines.length + afterCtx.length;
  const newStart = Math.max(0, firstChangedB - beforeCtx.length);
  const newCount = beforeCtx.length + addLines.length + afterCtx.length;
  const header = `@@ -${oldStart},${oldCount} +${newStart},${newCount} @@`;
  const out = [
    header,
    ...beforeCtx.map((l) => ` ${l}`),
    ...delLines.map((l) => `-${l}`),
    ...addLines.map((l) => `+${l}`),
    ...afterCtx.map((l) => ` ${l}`),
  ].join('\n');

  return {
    kind: 'diff',
    fromLine: addLines.length ? addStart : anchorB,
    toLine: addLines.length ? addEnd : anchorB,
    added: addLines.length || undefined,
    deleted: delLines.length || undefined,
    content: out,
  };
}

/** Build a diff/code snippet for a 1-based line range `[fromLine..toLine]` on `side` */
function extractLineRangeSnippet(
  docA: Text,
  docB: Text,
  chunks: readonly Chunk[],
  side: 'a' | 'b' | 'del-file',
  rawFrom: number,
  rawTo: number,
): DiffSnippet | null {
  const targetDoc = side === 'b' ? docB : docA;
  if (targetDoc.lines < 1) return null;
  const { fromLine, toLine } = normalizeLineRange(rawFrom, rawTo, targetDoc.lines);

  if (side === 'del-file') {
    const lines: string[] = [];
    for (let l = fromLine; l <= toLine; l++) lines.push(`-${docA.line(l).text}`);
    const count = toLine - fromLine + 1;
    return {
      kind: 'diff',
      fromLine,
      toLine,
      side: 'del-file',
      deleted: count,
      content: [`@@ -${fromLine},${count} +0,0 @@`, ...lines].join('\n'),
    };
  }

  if (side === 'a') {
    let deleted = 0;
    const lines: string[] = [];
    for (let l = fromLine; l <= toLine; l++) {
      const pos = docA.line(l).from;
      const inDel = chunks.some((ch) => ch.fromA < ch.toA && pos >= ch.fromA && pos <= ch.endA);
      if (inDel) {
        deleted++;
        lines.push(`-${docA.line(l).text}`);
      } else lines.push(` ${docA.line(l).text}`);
    }
    if (!deleted) {
      return { kind: 'code', fromLine, toLine, side: 'a', content: docA.sliceString(docA.line(fromLine).from, docA.line(toLine).to) };
    }
    return {
      kind: 'diff',
      fromLine,
      toLine,
      side: 'a',
      deleted,
      content: [`@@ -${fromLine},${toLine - fromLine + 1} @@`, ...lines].join('\n'),
    };
  }

  // Range in B (unified view or right pane of split view)
  let added = 0;
  let deleted = 0;
  const lines: string[] = [];
  const emittedChunks = new Set<Chunk>();
  const emitChunkDeletions = (ch: Chunk) => {
    if (emittedChunks.has(ch) || ch.fromA >= ch.toA || docA.length === 0) return;
    emittedChunks.add(ch);
    const ds = docA.lineAt(Math.min(ch.fromA, docA.length)).number;
    const de = docA.lineAt(Math.min(ch.endA, docA.length)).number;
    for (let d = ds; d <= de; d++) {
      deleted++;
      lines.push(`-${docA.line(d).text}`);
    }
  };

  for (let l = fromLine; l <= toLine; l++) {
    const ln = docB.line(l);
    for (const ch of chunks) {
      if (ch.fromB <= docB.length && docB.lineAt(ch.fromB).number === l) emitChunkDeletions(ch);
      else if (l === fromLine && ch.fromB < ch.toB && ln.from >= ch.fromB && ln.from <= ch.endB) emitChunkDeletions(ch);
    }
    const isAdd = chunks.some((ch) => ch.fromB < ch.toB && ln.from >= ch.fromB && ln.from <= ch.endB);
    if (isAdd) {
      added++;
      lines.push(`+${ln.text}`);
    } else {
      lines.push(` ${ln.text}`);
    }
  }
  if (toLine === docB.lines) {
    for (const ch of chunks) if (ch.fromB > docB.length) emitChunkDeletions(ch);
  }

  if (!added && !deleted) {
    return { kind: 'code', fromLine, toLine, content: docB.sliceString(docB.line(fromLine).from, docB.line(toLine).to) };
  }
  return {
    kind: 'diff',
    fromLine,
    toLine,
    added: added || undefined,
    deleted: deleted || undefined,
    content: [`@@ +${fromLine},${toLine - fromLine + 1} @@`, ...lines].join('\n'),
  };
}

/** Build a snippet for the user's line selection inside a diff editor */
function extractSelectionSnippet(
  view: EditorView,
  docA: Text,
  docB: Text,
  chunks: readonly Chunk[],
  side: 'a' | 'b' | 'del-file',
): DiffSnippet | null {
  const st = view.state;
  const main = st.selection.main;
  if (main.empty) return null;
  const fromLine = st.doc.lineAt(main.from).number;
  const end = st.doc.lineAt(main.to);
  const toLine = Math.max(fromLine, main.to > main.from && main.to === end.from ? end.number - 1 : end.number);
  return extractLineRangeSnippet(docA, docB, chunks, side, fromLine, toLine);
}

type Live =
  | { kind: 'split'; a: EditorView; b: EditorView }
  | { kind: 'unified'; view: EditorView }
  | { kind: 'del-file'; view: EditorView };

/** Purely deleted file (old side non-empty, new side empty) has no layout toggle in read-only mode */
export const oneSided = (a: string, b: string) => a.length > 0 && b.length === 0;
const MIN_PANE = 120;

export interface MergeDiffHandle {
  next(): void;
  prev(): void;
  flush(): string | undefined;
  getValue(): string;
  isDirty(): boolean;
}

export const MergeDiff = forwardRef<
  MergeDiffHandle,
  {
    /** Identifies the opened file/comparison; changing it rebuilds the editor state */
    docKey?: string;
    /** Old text (left / deleted side) */
    a: string;
    /** New text (right / current side) */
    b: string;
    /** Picks the syntax highlighting */
    filename: string;
    layout: 'split' | 'unified';
    collapse: boolean;
    wrap: boolean;
    /** Editable working-tree diff when false (default true) */
    readOnly?: boolean;
    onChange?: (v: string) => void;
    onSave?: () => void;
    onToggleWrap?: () => void;
    goto?: GotoTarget | null;
    menu?: (ctx: EditorMenuCtx) => (MenuItem | '-')[];
    onAddContext?: (ref: DiffSnippet) => void;
    onAddReview?: (ref: DiffSnippet, comment: string) => void;
    onCopyHunk?: (content: string) => void;
    inlineReviews?: InlineReviewPlacement[];
    reviewMarkers?: InlineReviewPlacement[];
    renderInlineReview?: (id: string) => ReactNode;
    sideAFilename?: string;
    sideBFilename?: string;
    onNav?: (t: NavTrigger) => void;
    onCursorPos?: (line: number, col: number, side: 'a' | 'b' | 'del-file') => void;
    onChunksChange?: (stats: DiffRulerStats) => void;
    onFocusReview?: (id: string, line: number) => void;
  }
>(function MergeDiff(
  {
    docKey = '',
    a,
    b,
    filename,
    layout,
    collapse,
    wrap,
    readOnly = true,
    onChange,
    onSave,
    onToggleWrap,
    goto,
    menu,
    onAddContext,
    onAddReview,
    onCopyHunk,
    inlineReviews,
    reviewMarkers,
    renderInlineReview,
    sideAFilename,
    sideBFilename,
    onNav,
    onCursorPos,
    onChunksChange,
    onFocusReview,
  },
  ref,
) {
  const host = useRef<HTMLDivElement>(null);
  const box = useRef<HTMLDivElement>(null);
  const rulerRef = useRef<DiffOverviewRulerHandle>(null);
  const [, lang] = useLang();
  const mountedSlots = useRef(new Map<string, HTMLElement>());
  const slotSyncRaf = useRef<number | null>(null);
  const [slotNodes, setSlotNodes] = useState<[string, HTMLElement][]>([]);
  const scheduleSlotSync = () => {
    if (slotSyncRaf.current != null) return;
    slotSyncRaf.current = requestAnimationFrame(() => {
      slotSyncRaf.current = null;
      setSlotNodes(Array.from(mountedSlots.current.entries()));
    });
  };
  const mountSlot = (id: string, dom: HTMLElement) => {
    mountedSlots.current.set(id, dom);
    scheduleSlotSync();
  };
  const unmountSlot = (id: string, dom: HTMLElement) => {
    if (mountedSlots.current.get(id) === dom) {
      mountedSlots.current.delete(id);
      scheduleSlotSync();
    }
  };
  const inlineItems = useMemo(() => inlineReviews ?? [], [inlineReviews]);
  const inlineKey = useMemo(() => inlineItems.map((x) => `${x.id}@${x.line}:${x.side ?? 'b'}`).join('|'), [inlineItems]);
  const inlineItemsRef = useRef<InlineReviewPlacement[]>(inlineItems);
  inlineItemsRef.current = inlineItems;

  const reviewMarkerItems = useMemo(() => reviewMarkers ?? inlineItems, [reviewMarkers, inlineItems]);
  const reviewMarkerKey = useMemo(
    () => reviewMarkerItems.map((x) => `${x.id}@${x.line}:${x.severity ?? 'medium'}:${x.title ?? ''}`).join('|'),
    [reviewMarkerItems],
  );
  const reviewMarkerItemsRef = useRef<InlineReviewPlacement[]>(reviewMarkerItems);
  reviewMarkerItemsRef.current = reviewMarkerItems;

  const [rulerChunks, setRulerChunks] = useState<DiffRulerChunk[]>([]);
  const [rulerReviews, setRulerReviews] = useState<DiffRulerReview[]>([]);
  const [showDiffMarks, setShowDiffMarks] = useState(false);
  const rulerChunksRef = useRef<DiffRulerChunk[]>([]);
  const rulerReviewsRef = useRef<DiffRulerReview[]>([]);
  const showDiffMarksRef = useRef(false);
  const activeChunkRef = useRef(-1);
  const lastEmittedStatsRef = useRef<DiffRulerStats | null>(null);
  const rulerRaf = useRef(0);
  const rulerScrollRaf = useRef(0);

  const allViews = (l: Live | null): EditorView[] => (!l ? [] : l.kind === 'split' ? [l.a, l.b] : [l.view]);

  const flush = (): string | undefined => {
    if (changeTimer.current !== null) {
      window.clearTimeout(changeTimer.current);
      changeTimer.current = null;
    }
    const l = live.current;
    const owner = committedRef.current;
    if (!l || l.kind === 'del-file' || !dirtyRef.current || owner.readOnly || !owner.onChange) return undefined;
    dirtyRef.current = false;
    const v = l.kind === 'unified' ? l.view : l.b;
    const nextVal = v.state.doc.sliceString(0, v.state.doc.length, eolRef.current);
    lastEmittedBRef.current = nextVal;
    pendingLocalBRef.current = { docKey: owner.docKey, value: nextVal };
    owner.onChange(nextVal);
    return nextVal;
  };

  const emitStats = (activeIndex: number, total: number) => {
    const prev = lastEmittedStatsRef.current;
    if (prev && prev.activeIndex === activeIndex && prev.total === total) return;
    lastEmittedStatsRef.current = { activeIndex, total };
    cb.current.onChunksChange?.({ activeIndex, total });
  };

  const syncRulerScrollNow = () => {
    const l = live.current;
    if (!l) return;
    const v = l.kind === 'split' ? l.b : l.view;
    rulerRef.current?.syncScroll(v.scrollDOM.scrollTop, v.scrollDOM.scrollHeight, v.scrollDOM.clientHeight);
    if (l.kind === 'del-file' || !showDiffMarksRef.current || !rulerChunksRef.current.length) {
      activeChunkRef.current = -1;
      emitStats(-1, 0);
      return;
    }
    let cursorDocY: number | null = null;
    try {
      const head = Math.max(0, Math.min(v.state.doc.length, v.state.selection.main.head));
      cursorDocY = v.lineBlockAt(head).top;
    } catch {
      cursorDocY = null;
    }
    const active = computeActiveChunkIndex(rulerChunksRef.current, v.scrollDOM.scrollTop, v.scrollDOM.clientHeight, cursorDocY);
    activeChunkRef.current = active;
    emitStats(active, rulerChunksRef.current.length);
  };

  const scheduleSyncRulerScroll = () => {
    if (rulerScrollRaf.current) return;
    rulerScrollRaf.current = requestAnimationFrame(() => {
      rulerScrollRaf.current = 0;
      syncRulerScrollNow();
    });
  };

  const measureRuler = () => {
    const l = live.current;
    if (!l) {
      if (rulerChunksRef.current.length) {
        rulerChunksRef.current = [];
        setRulerChunks([]);
      }
      if (rulerReviewsRef.current.length) {
        rulerReviewsRef.current = [];
        setRulerReviews([]);
      }
      if (showDiffMarksRef.current) {
        showDiffMarksRef.current = false;
        setShowDiffMarks(false);
      }
      activeChunkRef.current = -1;
      emitStats(-1, 0);
      return;
    }

    const reviewView = l.kind === 'split' ? l.b : l.view;
    const reviewDoc = reviewView.state.doc;
    const reviewTotalH = Math.max(1, reviewView.contentHeight);
    const nextReviews: DiffRulerReview[] = reviewMarkerItemsRef.current.map((item) => {
      let topRatio = 0;
      if (reviewDoc.lines >= 1) {
        const ln = Math.max(1, Math.min(reviewDoc.lines, Math.floor(item.line || 1)));
        const pos = reviewDoc.line(ln).from;
        const blk = textSpanOfBlock(reviewView.lineBlockAt(pos));
        topRatio = Math.max(0, Math.min(1, blk.top / reviewTotalH));
      }
      return {
        id: item.id,
        line: item.line,
        severity: item.severity ?? 'medium',
        title: item.title,
        topRatio,
      };
    });

    let nextChunks: DiffRulerChunk[] = [];
    let nextShowDiff = false;
    if (l.kind !== 'del-file') {
      const v = l.kind === 'split' ? l.b : l.view;
      const docB = v.state.doc;
      const docA = l.kind === 'split' ? l.a.state.doc : getOriginalDoc(v.state);
      const chunks = getChunks(v.state)?.chunks ?? [];
      const totalH = Math.max(1, v.contentHeight);
      nextShowDiff = shouldShowDiffMarks(chunks.length, docA.length, docB.length);

      nextChunks = chunks.map((ch, index) => {
        const hasDel = ch.fromA < ch.toA;
        const hasAdd = ch.fromB < ch.toB;
        let deleted = 0;
        if (hasDel) {
          if (docA.length === 0) deleted = 1;
          else {
            const ds = docA.lineAt(Math.min(ch.fromA, docA.length)).number;
            const de = docA.lineAt(Math.min(ch.endA, docA.length)).number;
            deleted = Math.max(1, de - ds + 1);
          }
        }
        let added = 0;
        let fromLine = 1;
        let toLine = 1;
        if (hasAdd) {
          if (docB.length === 0) {
            added = 1;
          } else {
            const as = docB.lineAt(Math.min(ch.fromB, docB.length)).number;
            const ae = docB.lineAt(Math.min(ch.endB, docB.length)).number;
            added = Math.max(1, ae - as + 1);
            fromLine = as;
            toLine = ae;
          }
        } else {
          const anchorLine = docB.length === 0 ? 1 : ch.fromB > docB.length ? docB.lines : docB.lineAt(ch.fromB).number;
          fromLine = anchorLine;
          toLine = anchorLine;
        }

        let docTop = 0;
        let docBottom = 0;
        if (l.kind === 'split') {
          let minT = Infinity;
          let maxB = -Infinity;
          if (hasDel) {
            const a0 = textSpanOfBlock(l.a.lineBlockAt(Math.min(ch.fromA, docA.length)));
            const a1 = textSpanOfBlock(l.a.lineBlockAt(Math.min(ch.endA, docA.length)));
            minT = Math.min(minT, a0.top);
            maxB = Math.max(maxB, a1.bottom);
          }
          if (hasAdd) {
            const b0 = textSpanOfBlock(l.b.lineBlockAt(Math.min(ch.fromB, docB.length)));
            const b1 = textSpanOfBlock(l.b.lineBlockAt(Math.min(ch.endB, docB.length)));
            minT = Math.min(minT, b0.top);
            maxB = Math.max(maxB, b1.bottom);
          }
          if (!hasAdd && hasDel) {
            const bAnchor = l.b.lineBlockAt(Math.min(ch.fromB, docB.length));
            maxB = Math.max(maxB, bAnchor.top);
          }
          if (!Number.isFinite(minT)) {
            const fb = textSpanOfBlock(l.b.lineBlockAt(Math.min(ch.fromB, docB.length)));
            minT = fb.top;
            maxB = fb.bottom;
          }
          docTop = minT;
          docBottom = Math.max(minT, maxB);
        } else {
          const posStart = Math.min(ch.fromB, docB.length);
          const blkStart = v.lineBlockAt(posStart);
          const delSpan = hasDel ? beforeWidgetSpanOfBlock(blkStart) : null;
          if (!hasAdd) {
            if (ch.fromB > docB.length) {
              const tStart = textSpanOfBlock(blkStart);
              docTop = tStart.bottom;
              docBottom = Math.max(tStart.bottom, totalH);
            } else if (delSpan) {
              docTop = delSpan.top;
              docBottom = delSpan.bottom;
            } else {
              const tStart = textSpanOfBlock(blkStart);
              docTop = tStart.top;
              docBottom = tStart.top;
            }
          } else {
            const posEnd = Math.min(ch.endB, docB.length);
            const blkEnd = v.lineBlockAt(posEnd);
            docTop = delSpan ? delSpan.top : textSpanOfBlock(blkStart).top;
            docBottom = Math.max(docTop, textSpanOfBlock(blkEnd).bottom);
          }
        }

        const topRatio = Math.max(0, Math.min(1, docTop / totalH));
        const heightRatio = Math.max(0, Math.min(1 - topRatio, (docBottom - docTop) / totalH));
        return {
          index,
          topRatio,
          heightRatio,
          hasDel,
          hasAdd,
          fromLine,
          toLine,
          added,
          deleted,
          docTop,
          docBottom,
        };
      });
    }

    if (showDiffMarksRef.current !== nextShowDiff) {
      showDiffMarksRef.current = nextShowDiff;
      setShowDiffMarks(nextShowDiff);
    }
    if (!rulerChunksEqual(rulerChunksRef.current, nextChunks)) {
      rulerChunksRef.current = nextChunks;
      setRulerChunks(nextChunks);
    }
    if (!rulerReviewsEqual(rulerReviewsRef.current, nextReviews)) {
      rulerReviewsRef.current = nextReviews;
      setRulerReviews(nextReviews);
    }
    syncRulerScrollNow();
  };

  const scheduleMeasureRuler = () => {
    if (rulerRaf.current) return;
    rulerRaf.current = requestAnimationFrame(() => {
      rulerRaf.current = 0;
      measureRuler();
    });
  };

  const jumpToChunk = (idx: number) => {
    const l = live.current;
    if (!l || l.kind === 'del-file') return;
    const v = l.kind === 'split' ? l.b : l.view;
    const chunks = getChunks(v.state)?.chunks ?? [];
    if (!chunks.length) return;
    const safeIdx = Math.max(0, Math.min(chunks.length - 1, idx));
    const ch = chunks[safeIdx];
    const anchor = Math.min(ch.fromB, v.state.doc.length);
    const docA = l.kind === 'split' ? l.a.state.doc : getOriginalDoc(v.state);
    const canEmit = shouldShowDiffMarks(chunks.length, docA.length, v.state.doc.length);
    activeChunkRef.current = canEmit ? safeIdx : -1;
    if (canEmit) emitStats(safeIdx, chunks.length);
    v.dispatch({
      selection: { anchor },
      userEvent: 'select.byChunk',
      effects: EditorView.scrollIntoView(anchor, { y: 'center' }),
    });
    v.focus();
    scheduleSyncRulerScroll();
  };

  const stepChunk = (delta: -1 | 1): boolean => {
    const l = live.current;
    if (!l || l.kind === 'del-file') return false;
    const v = l.kind === 'split' ? l.b : l.view;
    const chunks = getChunks(v.state)?.chunks ?? [];
    if (!chunks.length) return false;
    let cur = activeChunkRef.current;
    if (cur < 0 || cur >= chunks.length) {
      let cursorDocY: number | null = null;
      try {
        cursorDocY = v.lineBlockAt(Math.max(0, Math.min(v.state.doc.length, v.state.selection.main.head))).top;
      } catch {
        cursorDocY = null;
      }
      cur = computeActiveChunkIndex(rulerChunksRef.current, v.scrollDOM.scrollTop, v.scrollDOM.clientHeight, cursorDocY);
    }
    const nextIdx =
      chunks.length === 1
        ? 0
        : cur < 0
          ? delta > 0
            ? 0
            : chunks.length - 1
          : (cur + delta + chunks.length) % chunks.length;
    jumpToChunk(nextIdx);
    return true;
  };

  const scrubToScrollTop = (scrollTop: number) => {
    const l = live.current;
    if (!l) return;
    if (l.kind === 'split') {
      l.b.scrollDOM.scrollTop = scrollTop;
      if (Math.abs(l.a.scrollDOM.scrollTop - l.b.scrollDOM.scrollTop) > 0.5) {
        l.a.scrollDOM.scrollTop = l.b.scrollDOM.scrollTop;
      }
    } else {
      l.view.scrollDOM.scrollTop = scrollTop;
    }
    syncRulerScrollNow();
  };

  useImperativeHandle(
    ref,
    () => ({
      next: () => {
        stepChunk(1);
      },
      prev: () => {
        stepChunk(-1);
      },
      flush,
      getValue: () => {
        const l = live.current;
        if (!l || l.kind === 'del-file') return text.current.b;
        const v = l.kind === 'unified' ? l.view : l.b;
        return v.state.doc.sliceString(0, v.state.doc.length, eolRef.current);
      },
      isDirty: () => dirtyRef.current && !committedRef.current.readOnly && !!committedRef.current.onChange,
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [],
  );

  const same = useMemo(() => a === b || norm(a) === norm(b), [a, b]);
  const emptyReadOnly = readOnly && same;
  const deletedFile = readOnly && a.length > 0 && b.length === 0;
  const split = layout === 'split' && !deletedFile;
  const hasGutterActions = !!(onAddReview || onAddContext);
  const [ratio, setRatio] = useState(0.5);
  const [hoveredGutter, setHoveredGutter] = useState<{
    side: 'a' | 'b' | 'del-file';
    line: number;
    top: number;
    left: number;
    delChunkIdx?: number;
  } | null>(null);
  const [selChip, setSelChip] = useState<{ top: number; left: number; side: 'a' | 'b' | 'del-file' } | null>(null);
  const [commentDraft, setCommentDraft] = useState<{
    side: 'a' | 'b' | 'del-file';
    fromLine: number;
    toLine: number;
    anchorLine: number;
    snippet: DiffSnippet;
    text: string;
    openSeq: number;
  } | null>(null);
  const [composerSlot, setComposerSlot] = useState<HTMLElement | null>(null);
  const composerSlotRef = useRef<HTMLElement | null>(null);
  const composerOpenSeqRef = useRef(0);
  const focusedOpenSeqRef = useRef(0);
  const mountComposerSlot = (dom: HTMLElement) => {
    composerSlotRef.current = dom;
    setComposerSlot(dom);
  };
  const unmountComposerSlot = (dom: HTMLElement) => {
    if (composerSlotRef.current === dom) {
      composerSlotRef.current = null;
      setComposerSlot(null);
    }
  };
  const commentRef = useRef<HTMLTextAreaElement>(null);
  const dragging = useRef(false);
  const gutterDragRef = useRef<{ side: 'a' | 'b' | 'del-file'; startLine: number; curLine: number } | null>(null);
  const gutterDragCleanupRef = useRef<(() => void) | null>(null);
  const activeSelSide = useRef<'a' | 'b' | 'del-file'>('b');
  const composerVisible = !!(commentDraft && composerSlot && onAddReview);
  useBack(composerVisible, () => setCommentDraft(null));
  useEffect(() => {
    setCommentDraft(null);
  }, [docKey]);
  useEffect(() => {
    if (commentDraft && !isCommentDraftCompatible(commentDraft.side, { emptyReadOnly, deletedFile, split })) {
      setCommentDraft(null);
    }
  }, [commentDraft, emptyReadOnly, deletedFile, split]);
  const commentDraftKey = commentDraft
    ? `${commentDraft.side}:${commentDraft.fromLine}-${commentDraft.toLine}:${commentDraft.anchorLine}`
    : '';
  useEffect(() => {
    if (!composerSlot || !commentDraft) return;
    if (focusedOpenSeqRef.current === commentDraft.openSeq) return;
    const seq = commentDraft.openSeq;
    const raf = requestAnimationFrame(() => {
      focusedOpenSeqRef.current = seq;
      composerSlot.scrollIntoView({ block: 'nearest' });
      commentRef.current?.focus({ preventScroll: true });
    });
    return () => cancelAnimationFrame(raf);
  }, [composerSlot, commentDraft?.openSeq]); // eslint-disable-line react-hooks/exhaustive-deps

  const text = useRef({ a, b });
  text.current = { a, b };
  const live = useRef<Live | null>(null);
  const roComp = useRef(new Compartment());
  const langComp = useRef(new Compartment());
  const wrapComp = useRef(new Compartment());
  const phrasesComp = useRef(new Compartment());
  const commentGutterComp = useRef(new Compartment());
  const hasGutterActionsRef = useRef(hasGutterActions);
  hasGutterActionsRef.current = hasGutterActions;
  const eolRef = useRef<'\r\n' | '\n'>('\n');
  const dirtyRef = useRef(false);
  const changeTimer = useRef<number | null>(null);
  const lastEmittedBRef = useRef<string | null>(null);
  const pendingLocalBRef = useRef<{ docKey: string; value: string } | null>(null);
  const builtTextRef = useRef<{ a: string; b: string } | null>(null);
  const patchingRef = useRef(false);
  const docKeyRef = useRef(docKey);
  docKeyRef.current = docKey;
  const committedRef = useRef({ docKey, onChange, readOnly });
  if (committedRef.current.docKey === docKey) {
    committedRef.current.onChange = onChange;
    committedRef.current.readOnly = readOnly;
  }
  const selRaf = useRef(0);
  const moveRaf = useRef(0);
  const pendingMove = useRef<{ clientX: number; clientY: number; target: EventTarget | null } | null>(null);
  const builtFilenameRef = useRef(filename);
  const wrapRef = useRef(wrap);
  wrapRef.current = wrap;
  const readOnlyRef = useRef(readOnly);
  readOnlyRef.current = readOnly;
  const filenameRef = useRef(filename);
  filenameRef.current = filename;
  const sideAFilenameRef = useRef(sideAFilename ?? filename);
  sideAFilenameRef.current = sideAFilename ?? filename;
  const sideBFilenameRef = useRef(sideBFilename ?? filename);
  sideBFilenameRef.current = sideBFilename ?? filename;
  const cb = useRef({ onChange, onSave, onToggleWrap, onAddContext, onAddReview, onCopyHunk, menu, onNav, onCursorPos, onChunksChange, onFocusReview });
  cb.current = { onChange, onSave, onToggleWrap, onAddContext, onAddReview, onCopyHunk, menu, onNav, onCursorPos, onChunksChange, onFocusReview };

  const applyMergeGoto = (l: Live, g: GotoTarget) => {
    if (l.kind === 'del-file') {
      applyGoto(l.view, g);
      return;
    }
    if (l.kind === 'split') {
      applyGoto(g.side === 'a' ? l.a : l.b, g);
      return;
    }
    if (g.side === 'a') {
      const v = l.view;
      const docA = getOriginalDoc(v.state);
      const docB = v.state.doc;
      const chunks = getChunks(v.state)?.chunks ?? [];
      let deltaLines = 0;
      for (const ch of chunks) {
        const hasA = ch.fromA < ch.toA && docA.length > 0;
        const startA = hasA ? docA.lineAt(Math.min(ch.fromA, docA.length)).number : docA.length === 0 ? 1 : ch.fromA > docA.length ? docA.lines + 1 : docA.lineAt(ch.fromA).number;
        const endA = hasA ? docA.lineAt(Math.min(ch.endA, docA.length)).number : startA - 1;
        const lenA = hasA ? endA - startA + 1 : 0;
        const hasB = ch.fromB < ch.toB && docB.length > 0;
        const startB = hasB ? docB.lineAt(Math.min(ch.fromB, docB.length)).number : 0;
        const endB = hasB ? docB.lineAt(Math.min(ch.endB, docB.length)).number : -1;
        const lenB = hasB ? endB - startB + 1 : 0;
        if (hasA && g.line >= startA && g.line <= endA) {
          const anchorPos = Math.min(ch.fromB, docB.length);
          v.dispatch({
            selection: { anchor: anchorPos },
            effects: EditorView.scrollIntoView(anchorPos, { y: 'center' }),
          });
          v.focus();
          return;
        }
        if (g.line < startA) {
          applyGoto(v, { ...g, line: Math.max(1, g.line + deltaLines) });
          return;
        }
        deltaLines += lenB - lenA;
      }
      applyGoto(v, { ...g, line: Math.max(1, g.line + deltaLines) });
      return;
    }
    applyGoto(l.view, g);
  };

  const getActiveSelectionView = (): { view: EditorView; side: 'a' | 'b' | 'del-file' } | null => {
    const l = live.current;
    if (!l) return null;
    if (l.kind === 'del-file') return !l.view.state.selection.main.empty ? { view: l.view, side: 'del-file' } : null;
    if (l.kind === 'unified') return !l.view.state.selection.main.empty ? { view: l.view, side: 'b' } : null;
    const pref = activeSelSide.current === 'a' ? [l.a, l.b] : [l.b, l.a];
    for (const v of pref) {
      if (!v.state.selection.main.empty) return { view: v, side: v === l.a ? 'a' : 'b' };
    }
    return null;
  };

  const syncSelChip = () => {
    const el = box.current;
    if (!el || dragging.current || (!cb.current.onAddContext && !cb.current.onAddReview)) {
      setSelChip(null);
      return;
    }
    const cur = getActiveSelectionView();
    if (!cur) {
      setSelChip(null);
      return;
    }
    if (searchPanelOpen(cur.view.state) && document.activeElement?.closest('.ed-find')) {
      setSelChip(null);
      return;
    }
    const pos = measureSelectionChip(cur.view, el);
    setSelChip(pos ? { ...pos, side: cur.side } : null);
  };

  const viewForSide = (l: Live, side: 'a' | 'b' | 'del-file'): EditorView => {
    if (l.kind === 'split') return side === 'a' ? l.a : l.b;
    return l.view;
  };

  const snippetForLineRange = (side: 'a' | 'b' | 'del-file', fromLine: number, toLine: number): DiffSnippet | null => {
    const l = live.current;
    if (!l) return null;
    if (l.kind === 'del-file') {
      return extractLineRangeSnippet(l.view.state.doc, Text.empty, [], 'del-file', fromLine, toLine);
    }
    if (l.kind === 'unified') {
      const chunks = getChunks(l.view.state)?.chunks ?? [];
      return extractLineRangeSnippet(getOriginalDoc(l.view.state), l.view.state.doc, chunks, 'b', fromLine, toLine);
    }
    const chunks = getChunks(l.b.state)?.chunks ?? [];
    return extractLineRangeSnippet(l.a.state.doc, l.b.state.doc, chunks, side, fromLine, toLine);
  };

  const setGutterHighlight = (side: 'a' | 'b' | 'del-file' | null, range: { fromLine: number; toLine: number } | null) => {
    const l = live.current;
    if (!l) return;
    if (l.kind === 'split') {
      l.a.dispatch({ effects: setGutterRangeEffect.of(side === 'a' ? range : null) });
      l.b.dispatch({ effects: setGutterRangeEffect.of(side === 'b' ? range : null) });
    } else {
      l.view.dispatch({ effects: setGutterRangeEffect.of(side ? range : null) });
    }
  };

  const getSelectionSnippet = (at?: { view: EditorView; side: 'a' | 'b' | 'del-file' }): { cur: { view: EditorView; side: 'a' | 'b' | 'del-file' }; snip: DiffSnippet } | null => {
    const l = live.current;
    const cur = at ?? getActiveSelectionView();
    if (!l || !cur) return null;
    let snip: DiffSnippet | null = null;
    if (l.kind === 'del-file') {
      snip = extractSelectionSnippet(l.view, l.view.state.doc, Text.empty, [], 'del-file');
    } else if (l.kind === 'unified') {
      const chunks = getChunks(l.view.state)?.chunks ?? [];
      snip = extractSelectionSnippet(l.view, getOriginalDoc(l.view.state), l.view.state.doc, chunks, 'b');
    } else {
      const chunks = getChunks(l.b.state)?.chunks ?? [];
      snip = extractSelectionSnippet(cur.view, l.a.state.doc, l.b.state.doc, chunks, cur.side);
    }
    return snip ? { cur, snip } : null;
  };

  /** at: the view and side to take the selection from (right-click); default the one with a selection */
  const triggerSelectionAdd = (at?: { view: EditorView; side: 'a' | 'b' | 'del-file' }): boolean => {
    if (!cb.current.onAddContext) return false;
    const got = getSelectionSnippet(at);
    if (!got) return false;
    cb.current.onAddContext(got.snip);
    got.cur.view.dispatch({ selection: { anchor: got.cur.view.state.selection.main.to } });
    setSelChip(null);
    return true;
  };

  const openInlineComposer = (
    side: 'a' | 'b' | 'del-file',
    fromLine: number,
    toLine: number,
    snippet: DiffSnippet,
    anchorLine = toLine,
    preserveText = false,
  ) => {
    const l = live.current;
    const effSide: 'a' | 'b' | 'del-file' =
      l?.kind === 'del-file' ? 'del-file' : l?.kind === 'unified' ? 'b' : side === 'a' ? 'a' : 'b';
    setSelChip(null);
    setHoveredGutter(null);
    const nextOpenSeq = ++composerOpenSeqRef.current;
    setCommentDraft((cur) => ({
      side: effSide,
      fromLine: Math.min(fromLine, toLine),
      toLine: Math.max(fromLine, toLine),
      anchorLine,
      snippet,
      text: preserveText ? (cur?.text ?? '') : '',
      openSeq: nextOpenSeq,
    }));
  };

  const submitComment = () => {
    if (!commentDraft || !cb.current.onAddReview) return;
    const body = commentDraft.text.trim();
    if (!body) return;
    cb.current.onAddReview(commentDraft.snippet, body);
    setCommentDraft(null);
  };

  const addDraftToChatOnly = () => {
    if (!commentDraft || !cb.current.onAddContext) return;
    cb.current.onAddContext(commentDraft.snippet);
    setCommentDraft(null);
  };

  const currentHunkSnippet = (idx: number): DiffSnippet | null => {
    const l = live.current;
    if (!l) return null;
    if (l.kind === 'del-file') {
      const doc = l.view.state.doc;
      if (!doc.length) return null;
      const lines: string[] = [];
      for (let i = 1; i <= doc.lines; i++) lines.push(`-${doc.line(i).text}`);
      return {
        kind: 'diff',
        fromLine: 1,
        toLine: doc.lines,
        deleted: doc.lines,
        content: [`@@ -1,${doc.lines} +0,0 @@`, ...lines].join('\n'),
      };
    }
    if (l.kind === 'unified') {
      const chunks = getChunks(l.view.state)?.chunks ?? [];
      return extractChunkSnippet(getOriginalDoc(l.view.state), l.view.state.doc, chunks, idx);
    }
    const chunks = getChunks(l.b.state)?.chunks ?? [];
    return extractChunkSnippet(l.a.state.doc, l.b.state.doc, chunks, idx);
  };

  const scheduleSyncSelChip = () => {
    if (selRaf.current) return;
    selRaf.current = requestAnimationFrame(() => {
      selRaf.current = 0;
      syncSelChip();
    });
  };

  useEffect(() => {
    const el = host.current;
    if (emptyReadOnly || !el) return;
    let alive = true;
    activeChunkRef.current = -1;
    lastEmittedStatsRef.current = null;
    setHoveredGutter(null);
    setSelChip(null);
    gutterDragRef.current = null;
    committedRef.current = { docKey, onChange, readOnly };
    builtFilenameRef.current = filenameRef.current;
    const destroy = build(el);
    const fname = filenameRef.current;
    const desc = LanguageDescription.matchFilename(languages, fname);
    if (desc) {
      desc
        .load()
        .then((ext) => {
          if (!alive) return;
          const eff = langComp.current.reconfigure(ext);
          for (const v of allViews(live.current)) v.dispatch({ effects: eff });
        })
        .catch((e) => console.warn('Failed to load syntax highlighting', fname, e));
    }
    return () => {
      alive = false;
      flush();
      if (moveRaf.current) {
        cancelAnimationFrame(moveRaf.current);
        moveRaf.current = 0;
      }
      if (selRaf.current) {
        cancelAnimationFrame(selRaf.current);
        selRaf.current = 0;
      }
      if (rulerRaf.current) {
        cancelAnimationFrame(rulerRaf.current);
        rulerRaf.current = 0;
      }
      if (rulerScrollRaf.current) {
        cancelAnimationFrame(rulerScrollRaf.current);
        rulerScrollRaf.current = 0;
      }
      activeChunkRef.current = -1;
      lastEmittedStatsRef.current = null;
      pendingMove.current = null;
      gutterDragCleanupRef.current?.();
      gutterDragCleanupRef.current = null;
      gutterDragRef.current = null;
      live.current = null;
      destroy();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [docKey, layout, collapse, emptyReadOnly, deletedFile]);

  const showRuler = showDiffMarks || rulerReviews.length > 0;

  useEffect(() => {
    if (!showRuler) return;
    syncRulerScrollNow();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [showRuler]);

  useEffect(() => {
    if (!emptyReadOnly) return;
    rulerChunksRef.current = [];
    rulerReviewsRef.current = [];
    showDiffMarksRef.current = false;
    activeChunkRef.current = -1;
    setRulerChunks([]);
    setRulerReviews([]);
    setShowDiffMarks(false);
    emitStats(-1, 0);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [emptyReadOnly]);

  useEffect(() => {
    scheduleMeasureRuler();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [reviewMarkerKey]);

  useEffect(() => {
    if (filename === builtFilenameRef.current) return;
    builtFilenameRef.current = filename;
    let alive = true;
    const desc = LanguageDescription.matchFilename(languages, filename);
    (desc ? desc.load().catch((e) => (console.warn('Failed to load syntax highlighting', filename, e), [] as Extension)) : Promise.resolve([] as Extension)).then((ext) => {
      if (!alive) return;
      const eff = langComp.current.reconfigure(ext);
      for (const v of allViews(live.current)) v.dispatch({ effects: eff });
    });
    return () => {
      alive = false;
    };
  }, [filename]);

  useEffect(() => {
    const eff = wrapComp.current.reconfigure(wrap ? EditorView.lineWrapping : []);
    for (const v of allViews(live.current)) v.dispatch({ effects: eff });
  }, [wrap]);

  useEffect(() => {
    const eff = phrasesComp.current.reconfigure(phrases());
    for (const v of allViews(live.current)) v.dispatch({ effects: eff });
  }, [lang]);

  useEffect(() => {
    const eff = commentGutterComp.current.reconfigure(hasGutterActions ? commentPlusGutter : []);
    for (const v of allViews(live.current)) v.dispatch({ effects: eff });
    if (!hasGutterActions) setHoveredGutter(null);
  }, [hasGutterActions]);

  useEffect(() => {
    const l = live.current;
    if (!l) return;
    const clearAll = () => {
      for (const v of allViews(l)) {
        v.dispatch({ effects: [setInlineComposerEffect.of(null), setGutterRangeEffect.of(null)] });
      }
    };
    if (!commentDraft) {
      clearAll();
      return;
    }
    if (
      (l.kind === 'unified' && commentDraft.side === 'a') ||
      (l.kind === 'del-file' && commentDraft.side !== 'del-file') ||
      (l.kind !== 'del-file' && commentDraft.side === 'del-file')
    ) {
      clearAll();
      setCommentDraft(null);
      return;
    }
    const targetView = l.kind === 'split' ? (commentDraft.side === 'a' ? l.a : l.b) : l.view;
    if (collapse && isLineCollapsedInView(targetView, commentDraft.anchorLine)) {
      clearAll();
      setCommentDraft(null);
      return;
    }
    const spec: ComposerWidgetEffectSpec = {
      line: commentDraft.anchorLine,
      mount: mountComposerSlot,
      unmount: unmountComposerSlot,
    };
    const range = { fromLine: commentDraft.fromLine, toLine: commentDraft.toLine };
    if (l.kind === 'split') {
      const targetSide = commentDraft.side === 'a' ? 'a' : 'b';
      l.a.dispatch({
        effects: [
          setInlineComposerEffect.of(targetSide === 'a' ? spec : null),
          setGutterRangeEffect.of(targetSide === 'a' ? range : null),
        ],
      });
      l.b.dispatch({
        effects: [
          setInlineComposerEffect.of(targetSide === 'b' ? spec : null),
          setGutterRangeEffect.of(targetSide === 'b' ? range : null),
        ],
      });
    } else {
      l.view.dispatch({
        effects: [setInlineComposerEffect.of(spec), setGutterRangeEffect.of(range)],
      });
    }
  }, [commentDraftKey, docKey, layout, collapse, emptyReadOnly, deletedFile]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    const l = live.current;
    if (!l || l.kind === 'del-file') return;
    const target = l.kind === 'unified' ? l.view : l.b;
    target.dispatch({
      effects: roComp.current.reconfigure([EditorState.readOnly.of(readOnly), EditorView.editable.of(!readOnly)]),
    });
  }, [readOnly]);

  // Text changed with the same layout: patch the open editors in place (no-op when the edit came from the editor itself)
  useEffect(() => {
    const l = live.current;
    if (!l) return;
    const prev = builtTextRef.current;
    builtTextRef.current = { a, b };
    if (prev && prev.a === a && prev.b === b) return;
    const ownEdit = b === lastEmittedBRef.current;
    if (ownEdit) lastEmittedBRef.current = null;
    const aChanged = !prev || prev.a !== a;
    const bChanged = !prev || prev.b !== b;
    patchingRef.current = true;
    try {
      if (l.kind === 'split') {
        if (aChanged) patchDoc(l.a, a);
        if (bChanged && !ownEdit) patchDoc(l.b, b);
      } else if (l.kind === 'unified') {
        if (aChanged) patchOriginal(l.view, a);
        if (bChanged && !ownEdit) patchDoc(l.view, b);
      } else {
        if (aChanged) patchDoc(l.view, a);
      }
    } finally {
      patchingRef.current = false;
    }
    if (aChanged || (bChanged && !ownEdit)) scheduleMeasureRuler();
  }, [a, b]);

  useEffect(() => {
    const l = live.current;
    if (!l) return;
    if (l.kind === 'split') {
      const sideA = inlineItemsRef.current.filter((it) => it.side === 'a');
      const sideB = inlineItemsRef.current.filter((it) => it.side !== 'a');
      l.a.dispatch({
        effects: setInlineReviewsEffect.of({ items: sideA, mount: mountSlot, unmount: unmountSlot }),
      });
      l.b.dispatch({
        effects: setInlineReviewsEffect.of({ items: sideB, mount: mountSlot, unmount: unmountSlot }),
      });
    } else {
      // In unified mode `l.view` renders docB, so never mis-anchor old-side (`side === 'a'`) line numbers onto docB.
      const items =
        l.kind === 'unified'
          ? inlineItemsRef.current.filter((it) => it.side !== 'a')
          : inlineItemsRef.current;
      l.view.dispatch({
        effects: setInlineReviewsEffect.of({
          items,
          mount: mountSlot,
          unmount: unmountSlot,
        }),
      });
    }
  }, [inlineKey, docKey, layout, emptyReadOnly, deletedFile]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    const l = live.current;
    if (!l || !goto) return;
    applyMergeGoto(l, goto);
  }, [goto?.n, docKey, layout]); // eslint-disable-line react-hooks/exhaustive-deps

  const build = (el: HTMLElement): (() => void) => {
    const { a, b } = text.current;
    builtTextRef.current = { a, b };
    const curDocKey = docKeyRef.current;
    const pending = pendingLocalBRef.current;
    pendingLocalBRef.current = null;
    const initB = pending && pending.docKey === curDocKey ? pending.value : b;
    const eol = detectEol(initB || a);
    eolRef.current = eol;
    dirtyRef.current = false;
    lastEmittedBRef.current = pending && pending.docKey === curDocKey ? initB : null;
    if (changeTimer.current !== null) {
      window.clearTimeout(changeTimer.current);
      changeTimer.current = null;
    }
    const ind = detectIndent(initB || a);

    const commonKeys = [
      { key: 'Alt-F5', run: () => stepChunk(1) },
      { key: 'Shift-Alt-F5', run: () => stepChunk(-1) },
      { key: 'Mod-s', preventDefault: true, run: () => (flush(), cb.current.onSave?.(), !!cb.current.onSave) },
      { key: 'Alt-z', preventDefault: true, run: () => (cb.current.onToggleWrap?.(), !!cb.current.onToggleWrap) },
      { key: 'Mod-l', preventDefault: true, run: () => triggerSelectionAdd() },
    ];

    const makeExt = (editableSide: boolean, selSide: 'a' | 'b' | 'del-file'): Extension[] => [
      commentGutterComp.current.of(hasGutterActionsRef.current ? commentPlusGutter : []),
      lineNumbers(),
      ...(editableSide ? [foldGutter({ markerDOM: foldMarker }), highlightActiveLineGutter(), highlightActiveLine()] : []),
      highlightSpecialChars(),
      ...(editableSide
        ? [
            history(),
            EditorState.allowMultipleSelections.of(true),
            EditorView.clickAddsSelectionRange.of((e) => e.altKey),
            rectangularSelection({ eventFilter: (e) => e.altKey && e.shiftKey }),
            crosshairCursor({ key: 'Shift' }),
            indentOnInput(),
            bracketMatching(),
            closeBrackets(),
          ]
        : []),
      drawSelection(),
      highlightSelectionMatches(),
      syntaxHighlighting(highlight),
      keymap.of([
        ...commonKeys,
        ...(editableSide ? [...closeBracketsKeymap, ...editorDefaultKeymap, ...historyKeymap, ...foldKeymap, indentWithTab] : editorDefaultKeymap),
        ...editorSearchKeymap,
      ]),
      editorSearchExtension(),
      editorCodeNavExtension({
        filename: () => (selSide === 'a' || selSide === 'del-file' ? sideAFilenameRef.current : sideBFilenameRef.current),
        deletedChunkFilename: () => sideAFilenameRef.current,
        side: selSide,
        onNav: (t) => cb.current.onNav?.(t),
        onCursor: (l, c) => cb.current.onCursorPos?.(l, c, selSide),
      }),
      EditorState.tabSize.of(ind.tabSize),
      indentUnit.of(ind.unit),
      editableSide
        ? roComp.current.of([EditorState.readOnly.of(readOnlyRef.current), EditorView.editable.of(!readOnlyRef.current)])
        : EditorState.readOnly.of(true),
      theme,
      mergeTheme,
      phrasesComp.current.of(phrases()),
      wrapComp.current.of(wrapRef.current ? EditorView.lineWrapping : []),
      langComp.current.of([]),
      inlineReviewsField,
      inlineComposerField,
      gutterRangeField,
      EditorView.updateListener.of((u) => {
        if (editableSide && !patchingRef.current && u.docChanged && !committedRef.current.readOnly && committedRef.current.onChange) {
          dirtyRef.current = true;
          if (changeTimer.current !== null) window.clearTimeout(changeTimer.current);
          changeTimer.current = window.setTimeout(() => {
            changeTimer.current = null;
            flush();
          }, 200);
        }
        const isSearchSelect = u.transactions.some((tr) => tr.isUserEvent('select.search'));
        if (isSearchSelect) {
          setSelChip(null);
        } else {
          if (u.selectionSet && !u.state.selection.main.empty) activeSelSide.current = selSide;
          if (u.selectionSet || u.docChanged || u.geometryChanged) scheduleSyncSelChip();
        }
        const chunksChanged = getChunks(u.startState)?.chunks !== getChunks(u.state)?.chunks;
        if (u.docChanged || chunksChanged || u.geometryChanged || u.heightChanged || u.viewportChanged) {
          scheduleMeasureRuler();
        } else if (u.selectionSet) {
          scheduleSyncRulerScroll();
        }
      }),
    ];

    const onUp = () => {
      if (!dragging.current) return;
      dragging.current = false;
      scheduleSyncSelChip();
    };
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onUp);

    const collapseUnchanged = collapse ? COLLAPSE : undefined;
    if (deletedFile) {
      const v = new EditorView({
        parent: el,
        state: EditorState.create({ doc: norm(a), extensions: [...makeExt(false, 'del-file'), allDeletedGutter] }),
      });
      live.current = { kind: 'del-file', view: v };
      if (inlineItemsRef.current.length) {
        v.dispatch({
          effects: setInlineReviewsEffect.of({ items: inlineItemsRef.current, mount: mountSlot, unmount: unmountSlot }),
        });
      }
      const onSc = () => {
        scheduleSyncSelChip();
        setHoveredGutter(null);
        scheduleSyncRulerScroll();
      };
      const stopObserve = observeReviewViewport(v);
      const rulerRo = new ResizeObserver(() => scheduleMeasureRuler());
      rulerRo.observe(v.scrollDOM);
      rulerRo.observe(v.contentDOM);
      v.scrollDOM.addEventListener('scroll', onSc, { passive: true });
      const delRaf = requestAnimationFrame(() => {
        if (goto) applyMergeGoto({ kind: 'del-file', view: v }, goto);
        measureRuler();
      });
      return () => {
        if (changeTimer.current !== null) {
          window.clearTimeout(changeTimer.current);
          changeTimer.current = null;
        }
        cancelAnimationFrame(delRaf);
        if (slotSyncRaf.current != null) {
          cancelAnimationFrame(slotSyncRaf.current);
          slotSyncRaf.current = null;
        }
        mountedSlots.current.clear();
        setSlotNodes([]);
        composerSlotRef.current = null;
        setComposerSlot(null);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onUp);
        v.scrollDOM.removeEventListener('scroll', onSc);
        rulerRo.disconnect();
        stopObserve();
        v.destroy();
      };
    }

    let views: EditorView[];
    let destroy: () => void;
    if (layout === 'split') {
      const mv = new MergeView({
        a: { doc: norm(a), extensions: makeExt(false, 'a') },
        b: { doc: norm(initB), extensions: makeExt(true, 'b') },
        parent: el,
        gutter: true,
        highlightChanges: false,
        collapseUnchanged,
        diffConfig: DIFF_CONFIG,
      });
      views = [mv.a, mv.b];
      live.current = { kind: 'split', a: mv.a, b: mv.b };
      if (inlineItemsRef.current.length) {
        const sideA = inlineItemsRef.current.filter((it) => it.side === 'a');
        const sideB = inlineItemsRef.current.filter((it) => it.side !== 'a');
        if (sideA.length) {
          mv.a.dispatch({
            effects: setInlineReviewsEffect.of({ items: sideA, mount: mountSlot, unmount: unmountSlot }),
          });
        }
        if (sideB.length) {
          mv.b.dispatch({
            effects: setInlineReviewsEffect.of({ items: sideB, mount: mountSlot, unmount: unmountSlot }),
          });
        }
      }
      const unsync = syncScroll(mv.a, mv.b);
      const stopObserveA = observeReviewViewport(mv.a);
      const stopObserveB = observeReviewViewport(mv.b);
      const rulerRo = new ResizeObserver(() => scheduleMeasureRuler());
      rulerRo.observe(mv.b.scrollDOM);
      rulerRo.observe(mv.b.contentDOM);
      rulerRo.observe(mv.a.contentDOM);
      const onSc = () => {
        scheduleSyncSelChip();
        setHoveredGutter(null);
        scheduleSyncRulerScroll();
      };
      mv.a.scrollDOM.addEventListener('scroll', onSc, { passive: true });
      mv.b.scrollDOM.addEventListener('scroll', onSc, { passive: true });
      destroy = () => {
        if (slotSyncRaf.current != null) {
          cancelAnimationFrame(slotSyncRaf.current);
          slotSyncRaf.current = null;
        }
        mountedSlots.current.clear();
        setSlotNodes([]);
        composerSlotRef.current = null;
        setComposerSlot(null);
        mv.a.scrollDOM.removeEventListener('scroll', onSc);
        mv.b.scrollDOM.removeEventListener('scroll', onSc);
        rulerRo.disconnect();
        stopObserveA();
        stopObserveB();
        unsync();
        mv.destroy();
      };
    } else {
      const v = new EditorView({
        parent: el,
        state: EditorState.create({
          doc: norm(initB),
          extensions: [
            ...makeExt(true, 'b'),
            unifiedMergeView({
              original: norm(a),
              mergeControls: false,
              gutter: true,
              highlightChanges: false,
              syntaxHighlightDeletions: true,
              syntaxHighlightDeletionsMaxLength: 20000,
              collapseUnchanged,
              diffConfig: DIFF_CONFIG,
            }),
          ],
        }),
      });
      views = [v];
      live.current = { kind: 'unified', view: v };
      const unifiedItems = inlineItemsRef.current.filter((it) => it.side !== 'a');
      if (unifiedItems.length) {
        v.dispatch({
          effects: setInlineReviewsEffect.of({ items: unifiedItems, mount: mountSlot, unmount: unmountSlot }),
        });
      }
      const stopObserve = observeReviewViewport(v);
      const rulerRo = new ResizeObserver(() => scheduleMeasureRuler());
      rulerRo.observe(v.scrollDOM);
      rulerRo.observe(v.contentDOM);
      const onSc = () => {
        scheduleSyncSelChip();
        setHoveredGutter(null);
        scheduleSyncRulerScroll();
      };
      v.scrollDOM.addEventListener('scroll', onSc, { passive: true });
      destroy = () => {
        if (slotSyncRaf.current != null) {
          cancelAnimationFrame(slotSyncRaf.current);
          slotSyncRaf.current = null;
        }
        mountedSlots.current.clear();
        setSlotNodes([]);
        composerSlotRef.current = null;
        setComposerSlot(null);
        v.scrollDOM.removeEventListener('scroll', onSc);
        rulerRo.disconnect();
        stopObserve();
        v.destroy();
      };
    }

    const target = views[views.length - 1];
    const raf = requestAnimationFrame(() => {
      if (goto && live.current) {
        applyMergeGoto(live.current, goto);
        measureRuler();
        return;
      }
      const first = getChunks(target.state)?.chunks[0];
      if (first) target.dispatch({ effects: EditorView.scrollIntoView(Math.min(first.fromB, target.state.doc.length), { y: 'start', yMargin: 48 }) });
      measureRuler();
    });
    return () => {
      if (changeTimer.current !== null) {
        window.clearTimeout(changeTimer.current);
        changeTimer.current = null;
      }
      cancelAnimationFrame(raf);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onUp);
      destroy();
    };
  };

  /** Locate the diff chunk at viewport coordinates (used for hunk right-click menu actions). */
  const findChunkAtPoint = (l: Live, clientX: number, clientY: number, target: EventTarget | null): number => {
    if (l.kind === 'del-file') return l.view.state.doc.length > 0 ? 0 : -1;
    const resolveLineSpan = (v: EditorView, el: EventTarget | null): { from: number; to: number } | null => {
      let lineEl = (el as Element | null)?.closest?.<HTMLElement>('.cm-line') ?? null;
      if (lineEl && !v.contentDOM.contains(lineEl)) lineEl = null;
      if (!lineEl) {
        for (const cand of v.contentDOM.querySelectorAll<HTMLElement>('.cm-line')) {
          const lr = cand.getBoundingClientRect();
          if (lr.height > 0 && clientY >= lr.top - 0.5 && clientY <= lr.bottom + 0.5) {
            lineEl = cand;
            break;
          }
        }
      }
      if (lineEl) {
        try {
          const ln = v.state.doc.lineAt(v.posAtDOM(lineEl));
          return { from: ln.from, to: ln.to };
        } catch {
          /* fall through */
        }
      }
      const docY = Math.max(0, Math.min(v.contentHeight, clientY - v.documentTop));
      const blk = v.lineBlockAtHeight(docY);
      return { from: blk.from, to: blk.to };
    };
    if (l.kind === 'unified') {
      const v = l.view;
      const chunks = getChunks(v.state)?.chunks ?? [];
      if (!chunks.length) return -1;
      let delEl = (target as Element | null)?.closest?.<HTMLElement>('.cm-deletedChunk') ?? null;
      if (delEl && !v.contentDOM.contains(delEl)) delEl = null;
      if (!delEl) {
        for (const cand of v.contentDOM.querySelectorAll<HTMLElement>('.cm-deletedChunk')) {
          const cr = cand.getBoundingClientRect();
          if (cr.height > 0 && clientY >= cr.top && clientY <= cr.bottom) {
            delEl = cand;
            break;
          }
        }
      }
      if (delEl) {
        const idx = resolveDeletedChunkIdx(v, chunks, delEl);
        if (idx >= 0) return idx;
      }
      const span = resolveLineSpan(v, target);
      if (!span) return -1;
      return chunks.findIndex((ch) =>
        ch.fromB < ch.toB
          ? span.from <= ch.endB && span.to >= ch.fromB
          : Math.abs(span.from - ch.fromB) <= 1,
      );
    }
    const chunks = getChunks(l.b.state)?.chunks ?? [];
    if (!chunks.length) return -1;
    const leftRect = l.a.scrollDOM.getBoundingClientRect();
    const isLeft = clientX < leftRect.right;
    const sv = isLeft ? l.a : l.b;
    const span = resolveLineSpan(sv, target);
    if (!span) return -1;
    return chunks.findIndex((ch) =>
      isLeft
        ? ch.fromA < ch.toA && span.from <= ch.endA && span.to >= ch.fromA
        : ch.fromB < ch.toB && span.from <= ch.endB && span.to >= ch.fromB,
    );
  };

  /** Place the left-gutter "+" button strictly inside `.cm-comment-gutter` on the hovered line (zero code overlap). */
  const processPointerMove = (clientX: number, clientY: number, target: EventTarget | null) => {
    if (!cb.current.onAddReview && !cb.current.onAddContext) return;
    if (dragging.current || gutterDragRef.current) return;
    const targetEl = target as Element | null;
    if (targetEl?.closest('.wp-gutter-plus')) return;
    if (targetEl?.closest('.cm-sel-act, .cm-sel-group, .wp-merge-sash, .ed-find, .cm-review-widget-slot, .cm-collapsedLines')) {
      setHoveredGutter(null);
      return;
    }
    const el = box.current;
    const l = live.current;
    if (!el || !l) return;
    const boxRect = el.getBoundingClientRect();

    let v: EditorView;
    let side: 'a' | 'b' | 'del-file';
    if (l.kind === 'del-file') {
      v = l.view;
      side = 'del-file';
    } else if (l.kind === 'unified') {
      v = l.view;
      side = 'b';
    } else {
      const leftRect = l.a.scrollDOM.getBoundingClientRect();
      if (clientX < leftRect.right) {
        v = l.a;
        side = 'a';
      } else {
        v = l.b;
        side = 'b';
      }
    }

    const gutterEl = v.dom.querySelector<HTMLElement>('.cm-comment-gutter');
    if (!gutterEl) {
      setHoveredGutter(null);
      return;
    }
    const gr = gutterEl.getBoundingClientRect();
    const sr = v.scrollDOM.getBoundingClientRect();
    if (clientY < sr.top || clientY > sr.bottom || v.state.doc.lines < 1) {
      setHoveredGutter(null);
      return;
    }

    // Unified deleted chunks (`.cm-deletedChunk`): keep "+" anchored in the left gutter at the hovered deleted line.
    if (l.kind === 'unified') {
      const chunks = getChunks(v.state)?.chunks ?? [];
      let delNode: HTMLElement | null = targetEl?.closest?.<HTMLElement>('.cm-deletedChunk') ?? null;
      if (delNode && !v.contentDOM.contains(delNode)) delNode = null;
      if (!delNode && chunks.length) {
        for (const cand of v.contentDOM.querySelectorAll<HTMLElement>('.cm-deletedChunk')) {
          const cr = cand.getBoundingClientRect();
          if (cr.height > 0 && clientY >= cr.top && clientY <= cr.bottom) {
            delNode = cand;
            break;
          }
        }
      }
      if (delNode && chunks.length) {
        const delChunkIdx = resolveDeletedChunkIdx(v, chunks, delNode);
        if (delChunkIdx >= 0) {
          const directDelLine = targetEl?.closest?.<HTMLElement>('.cm-deletedLine');
          let delLineRect: DOMRect | null = directDelLine && delNode.contains(directDelLine) ? directDelLine.getBoundingClientRect() : null;
          if (!delLineRect) {
            for (const lnEl of delNode.querySelectorAll<HTMLElement>('.cm-deletedLine')) {
              const lr = lnEl.getBoundingClientRect();
              if (lr.height > 0 && clientY >= lr.top && clientY <= lr.bottom) {
                delLineRect = lr;
                break;
              }
            }
          }
          delLineRect = delLineRect ?? delNode.getBoundingClientRect();
          const plusPos = computeGutterPlusPosition({
            gutterLeft: gr.left,
            gutterWidth: gr.width,
            boxLeft: boxRect.left,
            boxTop: boxRect.top,
            scrollTopEdge: sr.top,
            scrollBottomEdge: sr.bottom,
            lineTopViewport: delLineRect.top,
            lineHeight: delLineRect.height,
          });
          if (!plusPos) {
            setHoveredGutter(null);
            return;
          }
          const ch = chunks[delChunkIdx];
          const anchorLine = v.state.doc.lineAt(Math.min(ch.fromB, v.state.doc.length)).number;
          setHoveredGutter((cur) =>
            cur &&
            cur.side === 'b' &&
            cur.line === anchorLine &&
            cur.delChunkIdx === delChunkIdx &&
            Math.abs(cur.top - plusPos.top) < 2 &&
            Math.abs(cur.left - plusPos.left) < 2
              ? cur
              : { side: 'b', line: anchorLine, top: plusPos.top, left: plusPos.left, delChunkIdx },
          );
          return;
        }
      }
    }

    // Resolve hovered code line directly from rendered `.cm-line` DOM rects (immune to block-widget height lag and padding).
    let hitLineEl: HTMLElement | null = targetEl?.closest?.<HTMLElement>('.cm-line') ?? null;
    if (hitLineEl && !v.contentDOM.contains(hitLineEl)) hitLineEl = null;
    let hitRect: DOMRect | null = hitLineEl ? hitLineEl.getBoundingClientRect() : null;
    if (!hitLineEl) {
      for (const lnEl of v.contentDOM.querySelectorAll<HTMLElement>('.cm-line')) {
        const lr = lnEl.getBoundingClientRect();
        if (lr.height > 0 && clientY >= lr.top - 0.5 && clientY <= lr.bottom + 0.5) {
          hitLineEl = lnEl;
          hitRect = lr;
          break;
        }
      }
    }
    if (!hitLineEl || !hitRect) {
      setHoveredGutter(null);
      return;
    }
    let line: number;
    try {
      line = v.state.doc.lineAt(v.posAtDOM(hitLineEl)).number;
    } catch {
      setHoveredGutter(null);
      return;
    }
    const pos = computeGutterPlusPosition({
      gutterLeft: gr.left,
      gutterWidth: gr.width,
      boxLeft: boxRect.left,
      boxTop: boxRect.top,
      scrollTopEdge: sr.top,
      scrollBottomEdge: sr.bottom,
      lineTopViewport: hitRect.top,
      lineHeight: hitRect.height,
    });
    if (!pos) {
      setHoveredGutter(null);
      return;
    }
    setHoveredGutter((cur) =>
      cur &&
      cur.side === side &&
      cur.line === line &&
      cur.delChunkIdx === undefined &&
      Math.abs(cur.top - pos.top) < 2 &&
      Math.abs(cur.left - pos.left) < 2
        ? cur
        : { side, line, top: pos.top, left: pos.left },
    );
  };

  const onPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    if (!cb.current.onAddReview && !cb.current.onAddContext) return;
    pendingMove.current = { clientX: e.clientX, clientY: e.clientY, target: e.target };
    if (moveRaf.current) return;
    moveRaf.current = requestAnimationFrame(() => {
      moveRaf.current = 0;
      const m = pendingMove.current;
      pendingMove.current = null;
      if (m) processPointerMove(m.clientX, m.clientY, m.target);
    });
  };

  const triggerGutterRangeAction = (
    side: 'a' | 'b' | 'del-file',
    fromLine: number,
    toLine: number,
    preserveText = false,
  ) => {
    const snip = snippetForLineRange(side, fromLine, toLine);
    if (!snip) {
      setGutterHighlight(null, null);
      return;
    }
    if (cb.current.onAddReview) {
      openInlineComposer(side, snip.fromLine, snip.toLine, snip, snip.toLine, preserveText);
    } else if (cb.current.onAddContext) {
      cb.current.onAddContext(snip);
      setGutterHighlight(null, null);
    }
  };

  const triggerDeletedChunkGutterAction = (delChunkIdx: number, anchorLine: number) => {
    const snip = currentHunkSnippet(delChunkIdx);
    if (!snip) return;
    if (cb.current.onAddReview) {
      openInlineComposer('b', snip.fromLine, snip.toLine, snip, snip.toLine || anchorLine);
    } else if (cb.current.onAddContext) {
      cb.current.onAddContext(snip);
    }
  };

  const onGutterPlusPointerDown = (e: React.PointerEvent<HTMLButtonElement>) => {
    if (e.button !== 0 || !hoveredGutter) return;
    const l = live.current;
    if (!l) return;
    e.preventDefault();
    e.stopPropagation();

    const target = hoveredGutter;
    if (target.delChunkIdx != null) {
      triggerDeletedChunkGutterAction(target.delChunkIdx, target.line);
      return;
    }

    const v = viewForSide(l, target.side);
    if (e.shiftKey && commentDraft && commentDraft.side === target.side && cb.current.onAddReview) {
      const next = extendRangeWithShift(
        { fromLine: commentDraft.fromLine, toLine: commentDraft.toLine },
        target.line,
        v.state.doc.lines,
      );
      triggerGutterRangeAction(target.side, next.fromLine, next.toLine, true);
      return;
    }

    gutterDragCleanupRef.current?.();
    const btn = e.currentTarget;
    try {
      btn.setPointerCapture(e.pointerId);
    } catch {
      /* synthetic pointer events may not carry a capturable pointerId */
    }
    gutterDragRef.current = { side: target.side, startLine: target.line, curLine: target.line };
    setSelChip(null);
    setGutterHighlight(target.side, { fromLine: target.line, toLine: target.line });

    const resolveLineAtY = (clientY: number) => {
      let bestEl: HTMLElement | null = null;
      let bestDist = Infinity;
      for (const lnEl of v.contentDOM.querySelectorAll<HTMLElement>('.cm-line')) {
        const lr = lnEl.getBoundingClientRect();
        if (lr.height <= 0) continue;
        if (clientY >= lr.top && clientY <= lr.bottom) {
          bestEl = lnEl;
          bestDist = 0;
          break;
        }
        const dist = clientY < lr.top ? lr.top - clientY : clientY - lr.bottom;
        if (dist < bestDist) {
          bestDist = dist;
          bestEl = lnEl;
        }
      }
      if (bestEl) {
        try {
          return v.state.doc.lineAt(v.posAtDOM(bestEl)).number;
        } catch {
          /* fall through to height-map lookup */
        }
      }
      const clampedY = Math.max(0, Math.min(v.contentHeight, clientY - v.documentTop));
      const blk = v.lineBlockAtHeight(clampedY);
      return v.state.doc.lineAt(blk.from).number;
    };

    const onMove = (ev: PointerEvent) => {
      const g = gutterDragRef.current;
      if (!g) return;
      const ln = resolveLineAtY(ev.clientY);
      if (ln !== g.curLine) {
        g.curLine = ln;
        setGutterHighlight(g.side, { fromLine: Math.min(g.startLine, ln), toLine: Math.max(g.startLine, ln) });
      }
    };
    const cleanup = () => {
      if (gutterDragCleanupRef.current === cleanup) gutterDragCleanupRef.current = null;
      btn.removeEventListener('pointermove', onMove);
      btn.removeEventListener('pointerup', onUp);
      btn.removeEventListener('pointercancel', onCancel);
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onCancel);
      window.removeEventListener('blur', onCancel);
      try {
        if (btn.hasPointerCapture(e.pointerId)) btn.releasePointerCapture(e.pointerId);
      } catch {
        /* ignore */
      }
    };
    const onUp = (ev: PointerEvent) => {
      const g = gutterDragRef.current;
      gutterDragRef.current = null;
      cleanup();
      if (!g) return;
      const endLine = resolveLineAtY(ev.clientY);
      const lo = Math.min(g.startLine, endLine);
      const hi = Math.max(g.startLine, endLine);
      triggerGutterRangeAction(g.side, lo, hi);
    };
    const onCancel = () => {
      gutterDragRef.current = null;
      cleanup();
      if (commentDraft) {
        setGutterHighlight(commentDraft.side, { fromLine: commentDraft.fromLine, toLine: commentDraft.toLine });
      } else {
        setGutterHighlight(null, null);
      }
    };
    gutterDragCleanupRef.current = cleanup;
    btn.addEventListener('pointermove', onMove);
    btn.addEventListener('pointerup', onUp);
    btn.addEventListener('pointercancel', onCancel);
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onCancel);
    window.addEventListener('blur', onCancel);
  };

  const drag = (e: React.PointerEvent<HTMLDivElement>) => {
    const r = box.current?.getBoundingClientRect();
    if (!r || e.button !== 0) return;
    e.preventDefault();
    const sash = e.currentTarget;
    sash.setPointerCapture(e.pointerId);
    document.body.classList.add('resizing');
    const lo = Math.min(0.5, MIN_PANE / r.width);
    const move = (ev: PointerEvent) => setRatio(Math.min(1 - lo, Math.max(lo, (ev.clientX - r.left) / r.width)));
    const up = () => {
      sash.removeEventListener('pointermove', move);
      sash.removeEventListener('pointerup', up);
      sash.removeEventListener('pointercancel', up);
      document.body.classList.remove('resizing');
    };
    sash.addEventListener('pointermove', move);
    sash.addEventListener('pointerup', up);
    sash.addEventListener('pointercancel', up);
  };

  const onContextMenu = (e: React.MouseEvent) => {
    const l = live.current;
    if (!l || !menu) return;
    if ((e.target as Element | null)?.closest('.cm-panels, .cm-review-widget-slot, .wp-gutter-plus')) return;
    const v =
      l.kind === 'split'
        ? e.clientX < l.a.scrollDOM.getBoundingClientRect().right
          ? l.a
          : l.b
        : l.view;
    const side: 'a' | 'b' | 'del-file' = l.kind === 'del-file' ? 'del-file' : l.kind === 'split' && v === l.a ? 'a' : 'b';
    const sideFilename = side === 'a' || side === 'del-file' ? sideAFilenameRef.current : sideBFilenameRef.current;
    const hunkIdx = findChunkAtPoint(l, e.clientX, e.clientY, e.target);
    const hunkSnip = hunkIdx >= 0 ? currentHunkSnippet(hunkIdx) : null;
    // "Add selection to chat" sends the same diff snippet as the floating button, deleted lines included;
    // hunk actions live here so the diff code area never shows a hover overlay over text.
    openEditorContextMenu(
      e,
      v,
      (ctx) =>
        menu({
          ...ctx,
          oldSide: side === 'a' || side === 'del-file',
          addSelection: cb.current.onAddContext && ctx.selection ? () => void triggerSelectionAdd({ view: v, side }) : undefined,
          commentSelection:
            cb.current.onAddReview && ctx.selection
              ? () => {
                  const got = getSelectionSnippet({ view: v, side });
                  if (got) openInlineComposer(got.cur.side, got.snip.fromLine, got.snip.toLine, got.snip, got.snip.toLine);
                }
              : undefined,
          commentHunk:
            cb.current.onAddReview && hunkSnip
              ? () => {
                  const targetSide: 'a' | 'b' | 'del-file' = l.kind === 'del-file' ? 'del-file' : 'b';
                  openInlineComposer(targetSide, hunkSnip.fromLine, hunkSnip.toLine, hunkSnip, hunkSnip.toLine);
                }
              : undefined,
          addHunkToChat: cb.current.onAddContext && hunkSnip ? () => cb.current.onAddContext?.(hunkSnip) : undefined,
          copyHunk: cb.current.onCopyHunk && hunkSnip ? () => cb.current.onCopyHunk?.(hunkSnip.content) : undefined,
        }),
      cb.current.onNav ? { filename: sideFilename, side, onNav: (t) => cb.current.onNav?.(t) } : undefined,
    );
  };

  if (emptyReadOnly) return <div className="pd-empty muted small">{t('bothSidesAreTheSame')}</div>;
  const mod = typeof navigator !== 'undefined' && navigator.platform.includes('Mac') ? '⌘L' : 'Ctrl+L';

  return (
    <div className={`wp-merge wp-merge-${split ? 'split' : 'unified'} ${deletedFile ? 'wp-merge-all-del' : ''} ${showRuler ? 'has-ruler' : ''} ${hasGutterActions ? 'has-comment-gutter' : ''}`}>
      {showRuler && (
        <DiffOverviewRuler
          ref={rulerRef}
          chunks={rulerChunks}
          showDiffMarks={showDiffMarks}
          reviews={rulerReviews}
          totalChunks={rulerChunks.length}
          onJumpChunk={jumpToChunk}
          onJumpReview={(id, line) => {
            if (cb.current.onFocusReview) cb.current.onFocusReview(id, line);
            else if (live.current) applyMergeGoto(live.current, { line, n: Date.now() });
          }}
          onScrubScroll={scrubToScrollTop}
        />
      )}
      <div
        ref={box}
        className="wp-merge-stage"
        style={split ? ({ '--split': ratio } as React.CSSProperties) : undefined}
        onPointerMove={onPointerMove}
        onPointerLeave={() => {
          if (moveRaf.current) {
            cancelAnimationFrame(moveRaf.current);
            moveRaf.current = 0;
          }
          pendingMove.current = null;
          if (!gutterDragRef.current) setHoveredGutter(null);
        }}
        onPointerDown={(e) => {
          if (e.button === 0 && !isNavMod(e.nativeEvent) && !(e.target as Element | null)?.closest('.cm-sel-act, .cm-sel-group, .wp-gutter-plus, .wp-merge-sash, .ed-find, .cm-review-widget-slot')) {
            dragging.current = true;
            setSelChip(null);
            setHoveredGutter(null);
          }
        }}
        onContextMenu={onContextMenu}
      >
        <div className="wp-merge-host" ref={host} />
        {renderInlineReview &&
          slotNodes.map(([id, slotEl]) => createPortal(renderInlineReview(id), slotEl, `rev-slot-${id}`))}
        {commentDraft &&
          composerSlot &&
          onAddReview &&
          createPortal(
            <div className="wp-inline-composer" onKeyDown={(e) => e.stopPropagation()} onMouseDown={(e) => e.stopPropagation()}>
              <div className="wp-comment-head">
                <span className="wp-comment-loc mono">
                  <Icon name="comment" size={12} />
                  {formatCommentLoc(
                    resolveCommentFilename(commentDraft.side, filename, sideAFilename, sideBFilename),
                    commentDraft.fromLine,
                    commentDraft.toLine,
                  )}
                </span>
                <button type="button" className="icon-btn" title={tx('close')} onClick={() => setCommentDraft(null)}>
                  <Icon name="x" size={12} />
                </button>
              </div>
              <textarea
                ref={commentRef}
                className="wp-comment-input"
                rows={3}
                value={commentDraft.text}
                placeholder={tx('reviewCommentPlaceholder')}
                onChange={(e) => setCommentDraft((c) => c && { ...c, text: e.target.value })}
                onKeyDown={(e) => {
                  if (e.key === 'Escape' && !isImeComposing(e)) {
                    e.preventDefault();
                    setCommentDraft(null);
                  } else if ((e.metaKey || e.ctrlKey) && e.key === 'Enter' && !isImeComposing(e)) {
                    e.preventDefault();
                    submitComment();
                  }
                }}
              />
              <div className="wp-comment-foot">
                <div className="row wp-comment-foot-left">
                  {onAddContext && (
                    <button type="button" className="btn small ghost" onClick={addDraftToChatOnly}>
                      <Icon name="chat" size={12} />
                      <span>{tx('addToChatOnly')}</span>
                    </button>
                  )}
                  <span className="muted small wp-comment-hint">{tx('reviewCommentHint')}</span>
                </div>
                <div className="row wp-comment-foot-right">
                  <button type="button" className="btn small" onClick={() => setCommentDraft(null)}>
                    {tx('cancel')}
                  </button>
                  <button type="button" className="btn small primary" disabled={!commentDraft.text.trim()} onClick={submitComment}>
                    {tx('addReviewCommentBtn')}
                  </button>
                </div>
              </div>
            </div>,
            composerSlot,
            'inline-comment-composer',
          )}
        {split && <div className="wp-merge-sash" title={t('dragToResizeDoubleClick')} onPointerDown={drag} onDoubleClick={() => setRatio(0.5)} />}
        {hoveredGutter && hasGutterActions && (
          <button
            type="button"
            className="wp-gutter-plus"
            data-side={hoveredGutter.side}
            data-line={hoveredGutter.line}
            style={{ top: hoveredGutter.top, left: hoveredGutter.left }}
            title={onAddReview ? tx('gutterAddCommentHint') : tx('gutterAddToChatHint')}
            aria-label={onAddReview ? tx('addReviewComment') : tx('addToChat')}
            onPointerDown={onGutterPlusPointerDown}
            onClick={(e) => {
              if (e.detail !== 0 || !hoveredGutter) return;
              if (hoveredGutter.delChunkIdx != null) {
                triggerDeletedChunkGutterAction(hoveredGutter.delChunkIdx, hoveredGutter.line);
              } else {
                triggerGutterRangeAction(hoveredGutter.side, hoveredGutter.line, hoveredGutter.line);
              }
            }}
          >
            <Icon name="plus" size={11} />
          </button>
        )}
        {selChip && !composerVisible && (onAddContext || onAddReview) && (
          <div className="cm-sel-group" style={{ top: selChip.top, left: selChip.left }} onMouseDown={(e) => e.preventDefault()}>
            {onAddReview && (
              <button
                type="button"
                className="cm-sel-act review"
                onClick={() => {
                  const got = getSelectionSnippet();
                  if (got) openInlineComposer(got.cur.side, got.snip.fromLine, got.snip.toLine, got.snip, got.snip.toLine);
                }}
              >
                <Icon name="comment" size={12} />
                <span>{tx('comment')}</span>
              </button>
            )}
            {onAddContext && (
              <button type="button" className="cm-sel-act" onClick={() => triggerSelectionAdd()}>
                <Icon name="plus" size={12} />
                <span>{tx('addToChat')}</span>
                <kbd>{mod}</kbd>
              </button>
            )}
          </div>
        )}
      </div>
    </div>
  );
});
