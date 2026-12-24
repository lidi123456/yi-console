import { syntaxTree } from '@codemirror/language';
import { getChunks, getOriginalDoc } from '@codemirror/merge';
import { EditorState, StateEffect, StateField, type Extension } from '@codemirror/state';
import { Decoration, type DecorationSet, EditorView, keymap, ViewPlugin, type ViewUpdate } from '@codemirror/view';
import { extractTokenFromLine, type NavToken } from '../codeNavToken';

export type { NavToken };

export interface NavCoords {
  left: number;
  top: number;
  bottom: number;
}

export interface NavTrigger {
  mode: 'click' | 'definition' | 'references';
  token: NavToken;
  coords: NavCoords;
  side?: 'a' | 'b' | 'del-file';
  content: string;
}

export const IS_MAC = typeof navigator !== 'undefined' && /Mac|iPhone|iPad/.test(navigator.platform);

export function isNavMod(e: { ctrlKey: boolean; metaKey: boolean; altKey: boolean; shiftKey: boolean }): boolean {
  return IS_MAC ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey : e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey;
}

export function extractNavToken(state: EditorState, pos: number, filename = ''): NavToken | null {
  const clamped = Math.max(0, Math.min(state.doc.length, pos));
  const line = state.doc.lineAt(clamped);
  const tree = syntaxTree(state);
  const n1 = tree.resolveInner(clamped, -1);
  const n2 = clamped < state.doc.length ? tree.resolveInner(clamped, 1) : n1;
  const names = [n1.name, n2.name];
  return extractTokenFromLine(line.text, line.number, line.from, clamped - line.from, filename, names);
}

const setNavHoverEffect = StateEffect.define<{ from: number; to: number } | null>();

const navHoverField = StateField.define<DecorationSet>({
  create: () => Decoration.none,
  update(value, tr) {
    for (const e of tr.effects) {
      if (e.is(setNavHoverEffect)) {
        if (!e.value || e.value.from >= e.value.to) return Decoration.none;
        return Decoration.set([Decoration.mark({ class: 'cm-nav-link' }).range(e.value.from, e.value.to)]);
      }
    }
    return tr.docChanged ? value.map(tr.changes) : value;
  },
  provide: (f) => EditorView.decorations.from(f),
});

function measureTokenCoords(view: EditorView, from: number, to: number, fallback?: { x: number; y: number }): NavCoords {
  const cFrom = view.coordsAtPos(from);
  const cTo = view.coordsAtPos(to);
  if (cFrom) {
    return { left: cFrom.left, top: cFrom.top, bottom: cTo?.bottom ?? cFrom.bottom };
  }
  if (fallback) {
    return { left: fallback.x, top: fallback.y - 10, bottom: fallback.y + 10 };
  }
  const r = view.dom.getBoundingClientRect();
  return { left: r.left + 60, top: r.top + 40, bottom: r.top + 60 };
}

function caretAtPoint(x: number, y: number): { node: Node; offset: number } | null {
  const doc = document as Document & {
    caretPositionFromPoint?: (x: number, y: number) => { offsetNode: Node; offset: number } | null;
    caretRangeFromPoint?: (x: number, y: number) => Range | null;
  };
  if (typeof doc.caretPositionFromPoint === 'function') {
    const p = doc.caretPositionFromPoint(x, y);
    if (p) return { node: p.offsetNode, offset: p.offset };
  }
  if (typeof doc.caretRangeFromPoint === 'function') {
    const r = doc.caretRangeFromPoint(x, y);
    if (r) return { node: r.startContainer, offset: r.startOffset };
  }
  return null;
}

function tryDeletedChunkNav(
  view: EditorView,
  e: MouseEvent,
  delEl: HTMLElement,
  filename: string,
): NavTrigger | null {
  const caret = caretAtPoint(e.clientX, e.clientY);
  const lineEl = (e.target as Element | null)?.closest?.<HTMLElement>('.cm-deletedLine');
  if (!caret || caret.node.nodeType !== Node.TEXT_NODE || !lineEl || !delEl.contains(lineEl)) return null;
  const lineText = lineEl.textContent ?? '';
  let prefixLen = 0;
  const walker = document.createTreeWalker(lineEl, NodeFilter.SHOW_TEXT);
  let cur: Node | null;
  while ((cur = walker.nextNode())) {
    if (cur === caret.node) break;
    prefixLen += (cur.textContent ?? '').length;
  }
  const offset = prefixLen + caret.offset;
  let lineNum = 1;
  try {
    const anchorB = view.posAtDOM(delEl);
    const chunks = getChunks(view.state)?.chunks ?? [];
    const ch = chunks.find((c) => c.fromB === anchorB);
    const docA = getOriginalDoc(view.state);
    if (ch && docA.length > 0 && ch.fromA < ch.toA) {
      const startLineA = docA.lineAt(Math.min(ch.fromA, docA.length)).number;
      const delLines = Array.from(delEl.querySelectorAll('.cm-deletedLine'));
      const idx = delLines.indexOf(lineEl);
      if (idx >= 0) lineNum = Math.min(docA.lines, startLineA + idx);
    }
  } catch {
    /* ignore DOM mapping errors */
  }
  const tok = extractTokenFromLine(lineText, lineNum, 0, offset, filename, []);
  if (!tok) return null;
  const docA = getOriginalDoc(view.state);
  return {
    mode: 'click',
    token: tok,
    coords: { left: e.clientX, top: e.clientY - 10, bottom: e.clientY + 10 },
    side: 'a',
    content: docA.toString(),
  };
}

export function triggerNavAtCursor(
  view: EditorView,
  mode: 'definition' | 'references',
  filename: string,
  onNav: (t: NavTrigger) => void,
  side?: 'a' | 'b' | 'del-file',
): boolean {
  const pos = view.state.selection.main.head;
  const tok = extractNavToken(view.state, pos, filename);
  if (!tok) return false;
  if (mode === 'references' && tok.kind !== 'symbol') return false;
  onNav({
    mode,
    token: tok,
    coords: measureTokenCoords(view, tok.from, tok.to),
    side,
    content: view.state.doc.toString(),
  });
  return true;
}

export function editorCodeNavExtension(opts: {
  filename: () => string;
  deletedChunkFilename?: () => string;
  side?: 'a' | 'b' | 'del-file';
  onNav: (t: NavTrigger) => void;
  onCursor?: (line: number, col: number) => void;
}): Extension {
  const plugin = ViewPlugin.fromClass(
    class {
      view: EditorView;
      lastPtr: { x: number; y: number } | null = null;
      hoverSpan: { from: number; to: number } | null = null;

      constructor(view: EditorView) {
        this.view = view;
        view.dom.addEventListener('mousemove', this.onMove);
        view.dom.addEventListener('mouseleave', this.onLeave);
        view.dom.addEventListener('mousedown', this.onMouseDown, true);
        window.addEventListener('keydown', this.onKeyChange);
        window.addEventListener('keyup', this.onKeyChange);
        window.addEventListener('blur', this.clearHover);
      }

      destroy() {
        this.view.dom.removeEventListener('mousemove', this.onMove);
        this.view.dom.removeEventListener('mouseleave', this.onLeave);
        this.view.dom.removeEventListener('mousedown', this.onMouseDown, true);
        window.removeEventListener('keydown', this.onKeyChange);
        window.removeEventListener('keyup', this.onKeyChange);
        window.removeEventListener('blur', this.clearHover);
        this.view.dom.classList.remove('cm-nav-active');
      }

      setHover(span: { from: number; to: number } | null) {
        const same =
          (!span && !this.hoverSpan) || (span && this.hoverSpan && span.from === this.hoverSpan.from && span.to === this.hoverSpan.to);
        if (same) return;
        this.hoverSpan = span;
        this.view.dom.classList.toggle('cm-nav-active', !!span);
        this.view.dispatch({ effects: setNavHoverEffect.of(span) });
      }

      clearHover = () => {
        this.setHover(null);
      };

      onLeave = () => {
        this.lastPtr = null;
        this.clearHover();
      };

      evaluateAt(x: number, y: number, modActive: boolean) {
        if (!modActive) {
          this.clearHover();
          return;
        }
        const pos = this.view.posAtCoords({ x, y });
        if (pos == null) {
          this.clearHover();
          return;
        }
        const tok = extractNavToken(this.view.state, pos, opts.filename());
        this.setHover(tok ? { from: tok.from, to: tok.to } : null);
      }

      onMove = (e: MouseEvent) => {
        this.lastPtr = { x: e.clientX, y: e.clientY };
        if ((e.target as Element | null)?.closest?.('.cm-panels, .cm-review-widget-slot, .cm-sel-act, .cm-sel-group, .ed-find, .wp-gutter-plus')) {
          this.clearHover();
          return;
        }
        this.evaluateAt(e.clientX, e.clientY, isNavMod(e));
      };

      onKeyChange = (e: KeyboardEvent) => {
        if (!this.lastPtr) return;
        this.evaluateAt(this.lastPtr.x, this.lastPtr.y, isNavMod(e));
      };

      onMouseDown = (e: MouseEvent) => {
        if (e.button !== 0 || !isNavMod(e)) return;
        const targetEl = e.target as Element | null;
        if (targetEl?.closest?.('.cm-panels, .cm-review-widget-slot, .cm-sel-act, .cm-sel-group, .ed-find, .wp-gutter-plus')) return;

        const delEl = targetEl?.closest?.<HTMLElement>('.cm-deletedChunk');
        if (delEl && this.view.contentDOM.contains(delEl)) {
          const trig = tryDeletedChunkNav(this.view, e, delEl, (opts.deletedChunkFilename ?? opts.filename)());
          if (trig) {
            e.preventDefault();
            e.stopPropagation();
            this.clearHover();
            opts.onNav(trig);
          }
          return;
        }

        const pos = this.view.posAtCoords({ x: e.clientX, y: e.clientY });
        if (pos == null) return;
        const tok = extractNavToken(this.view.state, pos, opts.filename());
        if (!tok) return;
        e.preventDefault();
        e.stopPropagation();
        this.clearHover();
        // Move cursor onto the clicked token cleanly (matching VS Code behavior)
        this.view.dispatch({ selection: { anchor: pos } });
        this.view.focus();
        opts.onNav({
          mode: 'click',
          token: tok,
          coords: measureTokenCoords(this.view, tok.from, tok.to, { x: e.clientX, y: e.clientY }),
          side: opts.side,
          content: this.view.state.doc.toString(),
        });
      };

      update(_u: ViewUpdate) {}
    },
  );

  const navKeymap = keymap.of([
    {
      key: 'F12',
      preventDefault: true,
      run: (view) => triggerNavAtCursor(view, 'definition', opts.filename(), opts.onNav, opts.side),
    },
    {
      key: 'Shift-F12',
      preventDefault: true,
      run: (view) => triggerNavAtCursor(view, 'references', opts.filename(), opts.onNav, opts.side),
    },
  ]);

  const cursorListener = EditorView.updateListener.of((u) => {
    if (!opts.onCursor || !u.selectionSet) return;
    const head = u.state.selection.main.head;
    const ln = u.state.doc.lineAt(head);
    opts.onCursor(ln.number, head - ln.from);
  });

  return [navHoverField, plugin, navKeymap, cursorListener];
}
