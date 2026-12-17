// CodeMirror 6 Obsidian-style Live Preview extension for Yi Console Notes.
//
// Design:
// - Inspects only `view.visibleRanges` for 60fps performance.
// - Lines NOT touched by the active selection/caret hide Markdown syntax markers (#, **, *, ~~, `, >, [[ ]])
//   and render interactive widgets (clickable checkboxes, clickable [[wikilink]] pills, inline images loaded
//   via `notes.asset`, horizontal rules, and Mermaid / display-math block previews).
// - Lines WITH the active selection/caret reveal raw Markdown syntax cleanly so editing never jumps.
// - Freezes decoration churn during IME composition (`view.composing`) to protect CJK input.

import { autocompletion, type Completion, type CompletionContext, type CompletionResult, type CompletionSection } from '@codemirror/autocomplete';
import { syntaxTree } from '@codemirror/language';
import { Prec, RangeSetBuilder, StateEffect, StateField, type EditorState, type Extension } from '@codemirror/state';
import { Decoration, EditorView, keymap, ViewPlugin, WidgetType, type DecorationSet, type ViewUpdate } from '@codemirror/view';
import { getT } from '../../i18n';
import { getNoteAssetRev, isExcalidrawAsset, loadNoteAssetUrl, type NoteMeta } from '../../notes';
import { renderDiagram } from '../../mermaid';
import { loadKatex } from '../../math';
import { isAppDark } from '../../theme';

export const refreshAssetsEffect = StateEffect.define<number>();

export interface LivePreviewCallbacks {
  src?: () => string | undefined;
  vaultId: () => string;
  notePath: () => string;
  allNotes: () => NoteMeta[];
  allTags: () => string[];
  onOpenWikilink: (target: string) => void;
  onPasteImage?: (file: File, view: EditorView) => void;
  onAskAi?: () => void;
  onOpenWhiteboard?: (req: { editSrc?: string; insertRange?: { from: number; to: number } }) => void;
}

class CheckboxWidget extends WidgetType {
  constructor(
    readonly checked: boolean,
    readonly markPos: number,
  ) {
    super();
  }
  eq(other: CheckboxWidget) {
    return this.checked === other.checked && this.markPos === other.markPos;
  }
  toDOM(view: EditorView) {
    const cb = document.createElement('input');
    cb.type = 'checkbox';
    cb.className = 'cm-lp-check';
    cb.checked = this.checked;
    cb.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      const next = this.checked ? ' ' : 'x';
      view.dispatch({ changes: { from: this.markPos, to: this.markPos + 1, insert: next } });
    });
    return cb;
  }
  ignoreEvent() {
    return true;
  }
}

class WikilinkWidget extends WidgetType {
  constructor(
    readonly target: string,
    readonly label: string,
    readonly exists: boolean,
    readonly onOpen: (t: string) => void,
  ) {
    super();
  }
  eq(other: WikilinkWidget) {
    return this.target === other.target && this.label === other.label && this.exists === other.exists;
  }
  toDOM() {
    const span = document.createElement('span');
    span.className = `cm-lp-wikilink ${this.exists ? 'resolved' : 'unresolved'}`;
    span.textContent = this.label;
    span.title = this.target;
    span.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      this.onOpen(this.target);
    });
    return span;
  }
  ignoreEvent() {
    return true;
  }
}

class HrWidget extends WidgetType {
  eq() {
    return true;
  }
  toDOM() {
    const hr = document.createElement('div');
    hr.className = 'cm-lp-hr';
    return hr;
  }
}

class ImagePreviewWidget extends WidgetType {
  constructor(
    readonly notesSrc: string | undefined,
    readonly vaultId: string,
    readonly notePath: string,
    readonly src: string,
    readonly alt: string,
    readonly assetRev: number,
    readonly onEditWhiteboard?: (src: string) => void,
  ) {
    super();
  }
  eq(other: ImagePreviewWidget) {
    return (
      this.notesSrc === other.notesSrc &&
      this.vaultId === other.vaultId &&
      this.notePath === other.notePath &&
      this.src === other.src &&
      this.alt === other.alt &&
      this.assetRev === other.assetRev
    );
  }
  toDOM() {
    const isBoard = isExcalidrawAsset(this.src);
    const wrap = document.createElement('span');
    wrap.className = isBoard ? 'cm-lp-img-wrap cm-lp-board-card' : 'cm-lp-img-wrap';
    if (isBoard) {
      wrap.dataset.whiteboardSrc = this.src;
      wrap.title = getT('notes')('whiteboardEditTitle');
      wrap.addEventListener('mousedown', (e) => {
        e.preventDefault();
        e.stopPropagation();
        this.onEditWhiteboard?.(this.src);
      });
    }
    const placeholder = document.createElement('span');
    placeholder.className = 'cm-lp-img-loading';
    placeholder.textContent = this.alt || this.src;
    wrap.appendChild(placeholder);

    // Only load local vault assets (never fetch remote http(s) automatically)
    if (!/^https?:\/\//i.test(this.src)) {
      void loadNoteAssetUrl(this.vaultId, this.src, this.notePath, this.notesSrc).then((url) => {
        if (!url) {
          placeholder.className = 'cm-lp-img-missing';
          placeholder.textContent = `[img: ${this.src}]`;
          return;
        }
        const img = document.createElement('img');
        img.className = isBoard ? 'cm-lp-img cm-lp-board-img' : 'cm-lp-img';
        img.src = url;
        img.alt = this.alt;
        if (isBoard) {
          const badge = document.createElement('span');
          badge.className = 'cm-lp-board-badge';
          badge.textContent = `✎ ${getT('notes')('whiteboardEditBadge')}`;
          wrap.replaceChildren(img, badge);
        } else {
          wrap.replaceChildren(img);
        }
      });
    }
    return wrap;
  }
  ignoreEvent() {
    return isExcalidrawAsset(this.src);
  }
}

class MermaidPreviewWidget extends WidgetType {
  constructor(
    readonly source: string,
    readonly editPos: number,
  ) {
    super();
  }
  eq(other: MermaidPreviewWidget) {
    return this.source === other.source && this.editPos === other.editPos;
  }
  toDOM(view: EditorView) {
    const box = document.createElement('div');
    box.className = 'cm-lp-diagram';
    box.title = 'Click to edit Mermaid source';
    box.textContent = 'Mermaid…';
    box.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      const pos = Math.min(this.editPos, view.state.doc.length);
      view.dispatch({ selection: { anchor: pos } });
      view.focus();
    });
    void renderDiagram(this.source, isAppDark(), 'Inter, sans-serif', 13)
      .then((res) => {
        if (!res.svg) return;
        const blob = new Blob([res.svg], { type: 'image/svg+xml' });
        const url = URL.createObjectURL(blob);
        const img = document.createElement('img');
        img.src = url;
        img.alt = 'Mermaid diagram';
        img.className = 'cm-lp-diagram-img';
        img.onload = () => URL.revokeObjectURL(url);
        box.replaceChildren(img);
      })
      .catch(() => {
        box.textContent = this.source;
        box.classList.add('cm-lp-diagram-err');
      });
    return box;
  }
  ignoreEvent() {
    return true;
  }
}

class MathBlockWidget extends WidgetType {
  constructor(
    readonly tex: string,
    readonly editPos: number,
  ) {
    super();
  }
  eq(other: MathBlockWidget) {
    return this.tex === other.tex && this.editPos === other.editPos;
  }
  toDOM(view: EditorView) {
    const box = document.createElement('div');
    box.className = 'cm-lp-math';
    box.textContent = this.tex;
    box.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      const pos = Math.min(this.editPos, view.state.doc.length);
      view.dispatch({ selection: { anchor: pos } });
      view.focus();
    });
    void loadKatex()
      .then((katex) => {
        box.innerHTML = katex.renderToString(this.tex, {
          displayMode: true,
          throwOnError: false,
          trust: false,
          maxSize: 10,
          maxExpand: 1000,
        });
      })
      .catch(() => {});
    return box;
  }
  ignoreEvent() {
    return true;
  }
}

const setFocusEffect = StateEffect.define<boolean>();

const editorFocusedField = StateField.define<boolean>({
  create: () => false,
  update(val, tr) {
    for (const e of tr.effects) {
      if (e.is(setFocusEffect)) val = e.value;
    }
    return val;
  },
});

function buildBlockWidgets(state: EditorState, focused: boolean): DecorationSet {
  const active = new Set<number>();
  if (focused) {
    for (const r of state.selection.ranges) {
      const l1 = state.doc.lineAt(r.from).number;
      const l2 = state.doc.lineAt(r.to).number;
      for (let ln = l1; ln <= l2; ln++) active.add(ln);
    }
  }
  const touches = (l1: number, l2: number) => {
    for (let ln = l1; ln <= l2; ln++) if (active.has(ln)) return true;
    return false;
  };

  const builder = new RangeSetBuilder<Decoration>();
  const doc = state.doc;
  let ln = 1;
  while (ln <= doc.lines) {
    const line = doc.line(ln);
    const trimmed = line.text.trim();
    // Fenced mermaid diagram block (` ```mermaid ... ``` `)
    const mFence = /^(`{3,}|~{3,})\s*mermaid\s*$/i.exec(trimmed);
    if (mFence) {
      const ch = mFence[1][0];
      const minLen = mFence[1].length;
      const closeRe = new RegExp(`^\\s*${ch}{${minLen},}\\s*$`);
      let endLn = -1;
      for (let k = ln + 1; k <= doc.lines; k++) {
        if (closeRe.test(doc.line(k).text)) {
          endLn = k;
          break;
        }
      }
      if (endLn > ln) {
        if (!touches(ln, endLn)) {
          const inner: string[] = [];
          for (let k = ln + 1; k < endLn; k++) inner.push(doc.line(k).text);
          const src = inner.join('\n').trim();
          if (src) {
            const endLine = doc.line(endLn);
            const editPos = doc.line(Math.min(ln + 1, endLn)).from;
            builder.add(
              line.from,
              endLine.to,
              Decoration.replace({ widget: new MermaidPreviewWidget(src, editPos), block: true }),
            );
          }
        }
        ln = endLn + 1;
        continue;
      }
    }
    // Skip non-mermaid fenced code blocks so `$$ ... $$` inside code fences is never turned into a MathBlockWidget
    const anyFence = /^(`{3,}|~{3,})/.exec(trimmed);
    if (anyFence) {
      const ch = anyFence[1][0];
      const minLen = anyFence[1].length;
      const closeRe = new RegExp(`^\\s*${ch}{${minLen},}\\s*$`);
      let endLn = doc.lines;
      for (let k = ln + 1; k <= doc.lines; k++) {
        if (closeRe.test(doc.line(k).text)) {
          endLn = k;
          break;
        }
      }
      ln = endLn + 1;
      continue;
    }
    // Display math block (`$$ ... $$`)
    if (trimmed === '$$') {
      let endLn = -1;
      for (let k = ln + 1; k <= doc.lines; k++) {
        if (doc.line(k).text.trim() === '$$') {
          endLn = k;
          break;
        }
      }
      if (endLn > ln) {
        if (!touches(ln, endLn)) {
          const inner: string[] = [];
          for (let k = ln + 1; k < endLn; k++) inner.push(doc.line(k).text);
          const tex = inner.join('\n').trim();
          if (tex) {
            const endLine = doc.line(endLn);
            const editPos = doc.line(Math.min(ln + 1, endLn)).from;
            builder.add(
              line.from,
              endLine.to,
              Decoration.replace({ widget: new MathBlockWidget(tex, editPos), block: true }),
            );
          }
        }
        ln = endLn + 1;
        continue;
      }
    }
    ln++;
  }
  return builder.finish();
}

const blockWidgetsField = StateField.define<DecorationSet>({
  create(state) {
    return buildBlockWidgets(state, false);
  },
  update(decos, tr) {
    let focusChanged = false;
    for (const e of tr.effects) {
      if (e.is(setFocusEffect)) focusChanged = true;
    }
    if (tr.docChanged || tr.selection || focusChanged) {
      return buildBlockWidgets(tr.state, tr.state.field(editorFocusedField));
    }
    return decos;
  },
  provide: (f) => EditorView.decorations.from(f),
});

function makeBlockWidgetsExtension(): Extension {
  return [
    editorFocusedField,
    blockWidgetsField,
    EditorView.domEventHandlers({
      focus(_ev, view) {
        view.dispatch({ effects: setFocusEffect.of(true) });
        return false;
      },
      blur(_ev, view) {
        view.dispatch({ effects: setFocusEffect.of(false) });
        return false;
      },
    }),
  ];
}

function activeLinesOf(view: EditorView): Set<number> {
  const set = new Set<number>();
  // When editor is unfocused, render every line cleanly as prose (no stray raw `#` on line 1)
  if (!view.hasFocus) return set;
  const state = view.state;
  for (const r of state.selection.ranges) {
    const startLine = state.doc.lineAt(r.from).number;
    const endLine = state.doc.lineAt(r.to).number;
    for (let ln = startLine; ln <= endLine; ln++) set.add(ln);
  }
  return set;
}

function rangeTouchesActiveLine(state: EditorState, from: number, to: number, active: Set<number>): boolean {
  const l1 = state.doc.lineAt(from).number;
  const l2 = state.doc.lineAt(Math.max(from, to - 1)).number;
  for (let ln = l1; ln <= l2; ln++) {
    if (active.has(ln)) return true;
  }
  return false;
}

/** Find leading YAML frontmatter line count so Live Preview leaves frontmatter raw or subtle. */
function frontmatterEndPos(state: EditorState): number {
  const doc = state.doc;
  if (doc.lines < 2) return 0;
  if (doc.line(1).text.trim() !== '---') return 0;
  for (let ln = 2; ln <= Math.min(doc.lines, 120); ln++) {
    const t = doc.line(ln).text.trim();
    if (t === '---' || t === '...') return doc.line(ln).to;
  }
  return 0;
}

const hiddenMark = Decoration.replace({});

interface DecoItem {
  from: number;
  to: number;
  deco: Decoration;
  isReplace?: boolean;
}

function buildDecorations(view: EditorView, cb: LivePreviewCallbacks, bodyOnly: boolean): DecorationSet {
  const state = view.state;
  const active = activeLinesOf(view);
  // In bodyOnly Live Preview mode, YAML frontmatter is already stripped out before CM6, so a line-1 `---` is a horizontal rule
  const fmEnd = bodyOnly ? 0 : frontmatterEndPos(state);
  const items: DecoItem[] = [];
  const existingTitles = new Set(cb.allNotes().map((n) => n.title.toLowerCase()));
  const existingPaths = new Set(cb.allNotes().map((n) => n.path.toLowerCase().replace(/\.md$/, '')));
  const replacedRanges: [number, number][] = [];

  const overlapsReplaced = (from: number, to: number) =>
    replacedRanges.some(([a, b]) => from < b && to > a);
  const pushReplace = (from: number, to: number, deco: Decoration) => {
    items.push({ from, to, deco, isReplace: true });
    replacedRanges.push([from, to]);
  };

  // 1. Hide raw YAML frontmatter in Live Preview (PropertiesPanel renders and edits it cleanly above; Source mode exposes raw YAML)
  if (fmEnd > 0) {
    const fmEndLine = state.doc.lineAt(fmEnd).number;
    for (let ln = 1; ln <= fmEndLine; ln++) {
      const line = state.doc.line(ln);
      items.push({ from: line.from, to: line.from, deco: Decoration.line({ class: 'cm-lp-fm-line cm-lp-fm-hidden' }) });
    }
  }

  // 2. Walk Lezer Markdown syntax tree over visible ranges
  const tree = syntaxTree(state);
  for (const { from: vFrom, to: vTo } of view.visibleRanges) {
    tree.iterate({
      from: Math.max(vFrom, fmEnd),
      to: vTo,
      enter(node) {
        const { from, to, name } = node;
        if (from < fmEnd) return;
        const touching = rangeTouchesActiveLine(state, from, to, active);

        // Headings ATXHeading1..6
        if (name.startsWith('ATXHeading')) {
          const level = Number(name.slice('ATXHeading'.length)) || 1;
          const line = state.doc.lineAt(from);
          items.push({ from: line.from, to: line.from, deco: Decoration.line({ class: `cm-lp-h cm-lp-h${level}` }) });
          if (!touching) {
            const text = line.text;
            const m = /^(#{1,6}\s+)/.exec(text);
            if (m) {
              pushReplace(line.from, line.from + m[1].length, hiddenMark);
            }
          }
          return;
        }

        // Fenced code blocks (Mermaid block replacement is handled legally by `blockWidgetsField` StateField)
        if (name === 'FencedCode') {
          const startLine = state.doc.lineAt(from);
          const endLine = state.doc.lineAt(to);
          for (let ln = startLine.number; ln <= endLine.number; ln++) {
            const l = state.doc.line(ln);
            const isFirst = ln === startLine.number;
            const isLast = ln === endLine.number && endLine.number > startLine.number;
            let cls = 'cm-lp-code-line';
            if (isFirst) cls += ' cm-lp-code-first';
            if (isLast) cls += ' cm-lp-code-last';
            if (!touching && (isFirst || isLast)) cls += ' cm-lp-code-fence';
            items.push({ from: l.from, to: l.from, deco: Decoration.line({ class: cls }) });
            if (!touching) {
              if (isFirst) {
                const ticks = /^(\s*`{3,}|\s*~{3,})\s*/.exec(l.text);
                if (ticks) {
                  pushReplace(l.from, l.from + ticks[0].length, hiddenMark);
                }
              } else if (isLast && /^\s*(?:`{3,}|~{3,})\s*$/.test(l.text)) {
                pushReplace(l.from, l.to, hiddenMark);
              }
            }
          }
          return false;
        }

        // Horizontal rule
        if (name === 'HorizontalRule' && !touching) {
          pushReplace(from, to, Decoration.replace({ widget: new HrWidget() }));
          return false;
        }

        // Blockquote line styling
        if (name === 'Blockquote') {
          const l1 = state.doc.lineAt(from).number;
          const l2 = state.doc.lineAt(to).number;
          for (let ln = l1; ln <= l2; ln++) {
            const l = state.doc.line(ln);
            items.push({ from: l.from, to: l.from, deco: Decoration.line({ class: 'cm-lp-quote-line' }) });
            if (!active.has(ln)) {
              const m = /^(\s*>\s?)/.exec(l.text);
              if (m && !overlapsReplaced(l.from, l.from + m[1].length)) {
                pushReplace(l.from, l.from + m[1].length, hiddenMark);
              }
            }
          }
        }

        // Inline formatting (hide delimiters on non-active lines)
        if (!touching && !overlapsReplaced(from, to)) {
          if (name === 'StrongEmphasis' && to - from > 4) {
            pushReplace(from, from + 2, hiddenMark);
            items.push({ from: from + 2, to: to - 2, deco: Decoration.mark({ class: 'cm-lp-strong' }) });
            pushReplace(to - 2, to, hiddenMark);
          } else if (name === 'Emphasis' && to - from > 2) {
            pushReplace(from, from + 1, hiddenMark);
            items.push({ from: from + 1, to: to - 1, deco: Decoration.mark({ class: 'cm-lp-em' }) });
            pushReplace(to - 1, to, hiddenMark);
          } else if (name === 'Strikethrough' && to - from > 4) {
            pushReplace(from, from + 2, hiddenMark);
            items.push({ from: from + 2, to: to - 2, deco: Decoration.mark({ class: 'cm-lp-strike' }) });
            pushReplace(to - 2, to, hiddenMark);
          } else if (name === 'InlineCode' && to - from > 2) {
            const raw = state.doc.sliceString(from, to);
            const ticks = /^`+/.exec(raw)?.[0].length ?? 1;
            if (to - from > ticks * 2) {
              pushReplace(from, from + ticks, hiddenMark);
              items.push({ from: from + ticks, to: to - ticks, deco: Decoration.mark({ class: 'cm-lp-code' }) });
              pushReplace(to - ticks, to, hiddenMark);
            }
          }
        }
      },
    });

    // 3. Per-line regex passes over visible ranges for checkboxes, [[wikilinks]], inline images, and #tags
    const firstLine = state.doc.lineAt(Math.max(vFrom, fmEnd)).number;
    const lastLine = state.doc.lineAt(vTo).number;
    let inFence = false;
    for (let ln = 1; ln < firstLine; ln++) {
      if (/^\s*(`{3,}|~{3,})/.test(state.doc.line(ln).text)) inFence = !inFence;
    }

    for (let ln = firstLine; ln <= lastLine; ln++) {
      const line = state.doc.line(ln);
      if (line.from < fmEnd) continue;
      const text = line.text;
      if (/^\s*(`{3,}|~{3,})/.test(text)) {
        inFence = !inFence;
        continue;
      }
      if (inFence) continue;
      if (text.trim() === '$$') continue;

      const isLineActive = active.has(ln);

      // Interactive checkboxes (`- [ ] `, `* [x] `) — replace bullet + box cleanly like Obsidian
      const cbMatch = /^(\s*)((?:[-*+]|\d+[.)])\s+)(\[([ xX])\])/.exec(text);
      if (cbMatch && !isLineActive) {
        const replaceFrom = line.from + cbMatch[1].length;
        const boxFrom = replaceFrom + cbMatch[2].length;
        const boxTo = boxFrom + cbMatch[3].length;
        const markPos = boxFrom + 1;
        const checked = cbMatch[4] === 'x' || cbMatch[4] === 'X';
        if (!overlapsReplaced(replaceFrom, boxTo)) {
          pushReplace(replaceFrom, boxTo, Decoration.replace({ widget: new CheckboxWidget(checked, markPos) }));
          if (checked) {
            items.push({ from: line.from, to: line.from, deco: Decoration.line({ class: 'cm-lp-task-done' }) });
          }
        }
      }

      if (isLineActive) continue;

      // Inline images `![alt](path)` and Obsidian embeds `![[image.png]]`
      const imgRe = /!\[([^\]]*)\]\(([^)\s]+)\)|!\[\[([^\]|]+?\.(?:png|jpe?g|gif|webp))(?:\|[^\]]*)?\]\]/gi;
      let im: RegExpExecArray | null;
      while ((im = imgRe.exec(text)) !== null) {
        const a = line.from + im.index;
        const b = a + im[0].length;
        if (overlapsReplaced(a, b)) continue;
        const alt = im[1] ?? '';
        const src = (im[2] ?? im[3] ?? '').trim();
        if (src) {
          pushReplace(
            a,
            b,
            Decoration.replace({
              widget: new ImagePreviewWidget(
                cb.src?.(),
                cb.vaultId(),
                cb.notePath(),
                src,
                alt,
                getNoteAssetRev(),
                (editSrc) => cb.onOpenWhiteboard?.({ editSrc }),
              ),
            }),
          );
        }
      }

      // Wikilinks `[[target]]` / `[[target|alias]]` (avoid regex lookbehind for macOS 13.0-13.3 WKWebView compat)
      const wlRe = /\[\[([^\]\n]+)\]\]/g;
      let wm: RegExpExecArray | null;
      while ((wm = wlRe.exec(text)) !== null) {
        if (wm.index > 0 && text[wm.index - 1] === '!') continue;
        const a = line.from + wm.index;
        const b = a + wm[0].length;
        if (overlapsReplaced(a, b)) continue;
        const inner = wm[1];
        const [left, alias] = inner.split('|');
        const target = (left ?? '').split('#')[0].trim();
        if (!target) continue;
        const label = (alias ?? left ?? target).trim();
        const key = target.toLowerCase().replace(/\.md$/, '');
        const exists = existingTitles.has(key) || existingPaths.has(key);
        pushReplace(a, b, Decoration.replace({ widget: new WikilinkWidget(target, label, exists, cb.onOpenWikilink) }));
      }

      // Inline `#tag` styling
      const tagRe = /(^|[\s,;(\uff08[])(#[\p{L}\p{N}_/-]{1,48})/gu;
      let tm: RegExpExecArray | null;
      while ((tm = tagRe.exec(text)) !== null) {
        const rawTag = tm[2];
        const bare = rawTag.slice(1);
        if (/^\d+$/.test(bare) || (/^[0-9a-fA-F]{3,8}$/.test(bare) && (bare.length === 3 || bare.length === 6 || bare.length === 8))) {
          continue;
        }
        const a = line.from + tm.index + tm[1].length;
        const b = a + rawTag.length;
        if (overlapsReplaced(a, b)) continue;
        items.push({ from: a, to: b, deco: Decoration.mark({ class: 'cm-lp-tag' }) });
      }
    }
  }

  // Sort deterministically as required by RangeSetBuilder (`from` asc, `startSide` asc, `to` asc).
  // Only track `Decoration.replace` spans when skipping overlaps so nested `Decoration.mark` & inner widgets
  // (e.g. `**bold with `code` or [[link]]**`) render together cleanly.
  items.sort((a, b) => a.from - b.from || a.deco.startSide - b.deco.startSide || a.to - b.to);
  const builder = new RangeSetBuilder<Decoration>();
  let lastReplaceTo = -1;
  for (const it of items) {
    if (it.from !== it.to && it.from < lastReplaceTo) continue;
    builder.add(it.from, it.to, it.deco);
    if (it.isReplace && it.to > lastReplaceTo) {
      lastReplaceTo = it.to;
    }
  }
  return builder.finish();
}

interface RichCompletion extends Completion {
  badge?: string;
  badgeTone?: 'ai' | 'diag' | 'link' | 'tag';
  kw?: string;
}

function makeAutocomplete(cb: LivePreviewCallbacks): Extension {
  return autocompletion({
    icons: false,
    maxRenderedOptions: 24,
    addToOptions: [
      {
        render(completion) {
          const rc = completion as RichCompletion;
          if (!rc.badge) return null;
          const el = document.createElement('span');
          el.className = `cm-ac-badge${rc.badgeTone ? ` tone-${rc.badgeTone}` : ''}`;
          el.textContent = rc.badge;
          return el;
        },
        position: 10,
      },
    ],
    override: [
      (ctx: CompletionContext): CompletionResult | null => {
        // `[[` Wikilink completion
        const wl = ctx.matchBefore(/\[\[[^\]\n]*$/);
        if (wl) {
          const query = wl.text.slice(2).toLowerCase();
          const notes = cb.allNotes();
          const options: RichCompletion[] = notes
            .filter((n) => !query || n.title.toLowerCase().includes(query) || n.path.toLowerCase().includes(query))
            .slice(0, 20)
            .map((n) => ({
              label: n.title,
              detail: n.folder || undefined,
              apply: `[[${n.title}]]`,
              badge: '↗',
              badgeTone: 'link',
            }));
          return { from: wl.from, options, validFor: /^\[\[[^\]\n]*$/, filter: false };
        }
        // `#` Tag completion
        const tg = ctx.matchBefore(/(?:^|\s)#[\p{L}\p{N}_/-]*$/u);
        if (tg) {
          const hashIdx = tg.text.indexOf('#');
          const query = tg.text.slice(hashIdx + 1).toLowerCase();
          const options: RichCompletion[] = cb
            .allTags()
            .filter((t) => !query || t.toLowerCase().includes(query))
            .slice(0, 20)
            .map((t) => ({
              label: `#${t}`,
              displayLabel: t,
              apply: `#${t}`,
              badge: '#',
              badgeTone: 'tag',
            }));
          if (!options.length) return null;
          return { from: tg.from + hashIdx, options, validFor: /^#[\p{L}\p{N}_/-]*$/u, filter: false };
        }
        // `/` Notion-style grouped Slash block-insert commands (at line start or after whitespace)
        const sl = ctx.matchBefore(/(?:^|\s)\/[a-zA-Z0-9_-]*$/);
        if (sl) {
          const slashIdx = sl.text.indexOf('/');
          const query = sl.text.slice(slashIdx + 1).toLowerCase();
          const from = sl.from + slashIdx;
          const tn = getT('notes');
          const secAi: CompletionSection = { name: tn('slashSecAi'), rank: 1 };
          const secBasic: CompletionSection = { name: tn('slashSecBasic'), rank: 2 };
          const secMedia: CompletionSection = { name: tn('slashSecMedia'), rank: 3 };
          const blocks: RichCompletion[] = [
            ...(cb.onAskAi
              ? [
                  {
                    label: '/ai',
                    displayLabel: tn('slashAi'),
                    detail: '/ai',
                    badge: 'AI',
                    badgeTone: 'ai' as const,
                    section: secAi,
                    kw: 'ai assistant copilot write generate diagram',
                    apply: (view: EditorView, _c: Completion, a: number, b: number) => {
                      view.dispatch({ changes: { from: a, to: b, insert: '' } });
                      cb.onAskAi?.();
                    },
                  },
                ]
              : []),
            { label: '/h1', displayLabel: tn('slashH1'), detail: '/h1', badge: 'H1', section: secBasic, kw: 'h1 heading title 1', apply: '# ' },
            { label: '/h2', displayLabel: tn('slashH2'), detail: '/h2', badge: 'H2', section: secBasic, kw: 'h2 heading section 2', apply: '## ' },
            { label: '/h3', displayLabel: tn('slashH3'), detail: '/h3', badge: 'H3', section: secBasic, kw: 'h3 heading sub 3', apply: '### ' },
            { label: '/todo', displayLabel: tn('slashTodo'), detail: '/todo', badge: '[ ]', section: secBasic, kw: 'todo task check checkbox', apply: '- [ ] ' },
            { label: '/list', displayLabel: tn('slashList'), detail: '/list', badge: '•', section: secBasic, kw: 'list bullet ul', apply: '- ' },
            { label: '/ol', displayLabel: tn('slashOl'), detail: '/ol', badge: '1.', section: secBasic, kw: 'ol ordered numbered list 1.', apply: '1. ' },
            { label: '/quote', displayLabel: tn('slashQuote'), detail: '/quote', badge: '❝', section: secBasic, kw: 'quote blockquote callout', apply: '> ' },
            ...(cb.onOpenWhiteboard
              ? [
                  {
                    label: '/draw',
                    displayLabel: tn('slashDraw'),
                    detail: '/draw',
                    badge: '✎',
                    badgeTone: 'diag' as const,
                    section: secMedia,
                    kw: 'draw whiteboard excalidraw sketch canvas board paint diagram',
                    apply: (view: EditorView, _c: Completion, a: number, b: number) => {
                      view.dispatch({
                        changes: { from: a, to: b, insert: '' },
                        selection: { anchor: a },
                      });
                      cb.onOpenWhiteboard?.({ insertRange: { from: a, to: a } });
                    },
                  },
                ]
              : []),
            {
              label: '/mermaid',
              displayLabel: tn('slashMermaid'),
              detail: '/mermaid',
              badge: '◇',
              badgeTone: 'diag',
              section: secMedia,
              kw: 'mermaid flowchart diagram graph draw chart',
              apply: (view, _c, a, b) => {
                const tpl = '```mermaid\nflowchart LR\n  A[Start] --> B{Decision}\n  B -->|Yes| C[Execute]\n  B -->|No| D[Done]\n```\n';
                view.dispatch({
                  changes: { from: a, to: b, insert: tpl },
                  selection: { anchor: a + '```mermaid\n'.length },
                });
              },
            },
            {
              label: '/sequence',
              displayLabel: tn('slashSequence'),
              detail: '/sequence',
              badge: '⇄',
              badgeTone: 'diag',
              section: secMedia,
              kw: 'sequence mermaid diagram interaction api',
              apply: (view, _c, a, b) => {
                const tpl = '```mermaid\nsequenceDiagram\n  participant U as User\n  participant S as Service\n  U->>S: Request\n  S-->>U: Response\n```\n';
                view.dispatch({
                  changes: { from: a, to: b, insert: tpl },
                  selection: { anchor: a + '```mermaid\n'.length },
                });
              },
            },
            {
              label: '/code',
              displayLabel: tn('slashCode'),
              detail: '/code',
              badge: '</>',
              section: secMedia,
              kw: 'code fence snippet',
              apply: (view, _c, a, b) => {
                view.dispatch({
                  changes: { from: a, to: b, insert: '```\n\n```' },
                  selection: { anchor: a + 4 },
                });
              },
            },
            {
              label: '/table',
              displayLabel: tn('slashTable'),
              detail: '/table',
              badge: '⊞',
              section: secMedia,
              kw: 'table grid markdown',
              apply: '| Column 1 | Column 2 | Column 3 |\n| --- | --- | --- |\n|  |  |  |\n',
            },
            {
              label: '/math',
              displayLabel: tn('slashMath'),
              detail: '/math',
              badge: '∑',
              badgeTone: 'diag',
              section: secMedia,
              kw: 'math latex katex formula equation',
              apply: (view, _c, a, b) => {
                view.dispatch({
                  changes: { from: a, to: b, insert: '$$\nE = mc^2\n$$\n' },
                  selection: { anchor: a + 3, head: a + 11 },
                });
              },
            },
            { label: '/hr', displayLabel: tn('slashHr'), detail: '/hr', badge: '―', section: secMedia, kw: 'hr divider line', apply: '---\n' },
          ];
          const options = blocks.filter(
            (b) =>
              !query ||
              b.label.includes(query) ||
              (b.kw ?? '').includes(query) ||
              (b.displayLabel ?? '').toLowerCase().includes(query),
          );
          if (!options.length) return null;
          return { from, options, validFor: /^\/[a-zA-Z0-9_-]*$/, filter: false };
        }
        return null;
      },
    ],
  });
}

function makePasteImageHandler(cb: LivePreviewCallbacks): Extension {
  return EditorView.domEventHandlers({
    paste(ev, view) {
      if (!cb.onPasteImage) return false;
      const items = ev.clipboardData?.items;
      if (!items) return false;
      for (const it of items) {
        if (it.kind === 'file' && it.type.startsWith('image/')) {
          const file = it.getAsFile();
          if (file) {
            ev.preventDefault();
            cb.onPasteImage(file, view);
            return true;
          }
        }
      }
      return false;
    },
    drop(ev, view) {
      if (!cb.onPasteImage) return false;
      const files = ev.dataTransfer?.files;
      if (!files) return false;
      for (const f of files) {
        if (f.type.startsWith('image/')) {
          ev.preventDefault();
          cb.onPasteImage(f, view);
          return true;
        }
      }
      return false;
    },
  });
}

/** Toggle inline Markdown wrapper (e.g. `**`, `*`, `` ` ``) around selection or cursor. */
export function wrapSelection(view: EditorView, before: string, after = before): boolean {
  const { from, to } = view.state.selection.main;
  const selected = view.state.doc.sliceString(from, to);
  if (selected.startsWith(before) && selected.endsWith(after) && selected.length >= before.length + after.length) {
    const inner = selected.slice(before.length, selected.length - after.length);
    view.dispatch({
      changes: { from, to, insert: inner },
      selection: { anchor: from, head: from + inner.length },
    });
    return true;
  }
  const insert = `${before}${selected}${after}`;
  view.dispatch({
    changes: { from, to, insert },
    selection: { anchor: from + before.length, head: from + before.length + selected.length },
  });
  return true;
}

/** Obsidian-like Markdown shortcuts (`Mod-b/i/k/\``) and automatic Enter list/checklist continuation. */
export function makeMarkdownKeymap(): Extension {
  return keymap.of([
    { key: 'Mod-b', run: (v) => wrapSelection(v, '**') },
    { key: 'Mod-i', run: (v) => wrapSelection(v, '*') },
    { key: 'Mod-`', run: (v) => wrapSelection(v, '`') },
    {
      key: 'Mod-k',
      run: (v) => {
        const { from, to } = v.state.selection.main;
        const selected = v.state.doc.sliceString(from, to);
        const insert = `[${selected}]()`;
        const cursor = from + selected.length + 3;
        v.dispatch({ changes: { from, to, insert }, selection: { anchor: cursor } });
        return true;
      },
    },
    {
      key: 'Enter',
      run: (v) => {
        const sel = v.state.selection.main;
        if (!sel.empty) return false;
        const line = v.state.doc.lineAt(sel.from);
        if (sel.from !== line.to) return false;
        // Checklist continuation: `- [ ] text` or `- [x] text`
        const chk = /^(\s*)([-*+])\s+\[[ xX]\]\s*(.*)$/.exec(line.text);
        if (chk) {
          if (!chk[3].trim()) {
            v.dispatch({ changes: { from: line.from, to: line.to, insert: '' } });
          } else {
            const next = `\n${chk[1]}${chk[2]} [ ] `;
            v.dispatch({ changes: { from: sel.from, insert: next }, selection: { anchor: sel.from + next.length } });
          }
          return true;
        }
        // Unordered bullet continuation
        const ul = /^(\s*)([-*+])\s+(.*)$/.exec(line.text);
        if (ul) {
          if (!ul[3].trim()) {
            v.dispatch({ changes: { from: line.from, to: line.to, insert: '' } });
          } else {
            const next = `\n${ul[1]}${ul[2]} `;
            v.dispatch({ changes: { from: sel.from, insert: next }, selection: { anchor: sel.from + next.length } });
          }
          return true;
        }
        // Ordered list continuation
        const ol = /^(\s*)(\d+)([.)])\s+(.*)$/.exec(line.text);
        if (ol) {
          if (!ol[4].trim()) {
            v.dispatch({ changes: { from: line.from, to: line.to, insert: '' } });
          } else {
            const next = `\n${ol[1]}${Number(ol[2]) + 1}${ol[3]} `;
            v.dispatch({ changes: { from: sel.from, insert: next }, selection: { anchor: sel.from + next.length } });
          }
          return true;
        }
        return false;
      },
    },
  ]);
}

export function createLivePreviewExtension(cb: LivePreviewCallbacks, enabled: boolean, bodyOnly = true): Extension {
  const exts: Extension[] = [makeAutocomplete(cb), makePasteImageHandler(cb), Prec.high(makeMarkdownKeymap())];
  if (!enabled) return exts;

  exts.push(makeBlockWidgetsExtension());

  const plugin = ViewPlugin.fromClass(
    class {
      decorations: DecorationSet;
      constructor(view: EditorView) {
        this.decorations = buildDecorations(view, cb, bodyOnly);
      }
      update(u: ViewUpdate) {
        // Freeze live-preview replacement churn while IME composition is active
        if (u.view.composing) {
          this.decorations = this.decorations.map(u.changes);
          return;
        }
        const assetsRefreshed = u.transactions.some((tr) =>
          tr.effects.some((e) => e.is(refreshAssetsEffect)),
        );
        if (u.docChanged || u.selectionSet || u.viewportChanged || u.focusChanged || assetsRefreshed) {
          this.decorations = buildDecorations(u.view, cb, bodyOnly);
        }
      }
    },
    { decorations: (v) => v.decorations },
  );
  exts.push(plugin);
  return exts;
}
