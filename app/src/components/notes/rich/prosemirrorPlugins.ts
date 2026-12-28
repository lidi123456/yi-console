import { Extension } from '@tiptap/react';
import { Plugin, PluginKey } from '@tiptap/pm/state';
import { Decoration, DecorationSet } from '@tiptap/pm/view';
import { highlightCodeSpans } from '../noteCodeHighlight';
import {
  EMPTY_FIND_STATE,
  findMatchesInDoc,
  pickNearestMatchIndex,
  type NoteFindMatch,
  type NoteFindQuery,
  type NoteFindState,
  type SearchableDocNode,
} from '../noteSearch';

export const codeHighlightPluginKey = new PluginKey<DecorationSet>('noteCodeHighlight');

export function buildCodeHighlightDecos(doc: Parameters<typeof DecorationSet.create>[0]): DecorationSet {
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

export const NoteCodeHighlight = Extension.create({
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

export interface FindPluginState {
  query: NoteFindQuery | null;
  matches: NoteFindMatch[];
  current: number;
  capped: boolean;
  invalidRegex: boolean;
  decorations: DecorationSet;
}

export type FindPluginAction =
  | { type: 'setQuery'; query: NoteFindQuery | null; anchor?: number }
  | { type: 'setIndex'; index: number };

export const findPluginKey = new PluginKey<FindPluginState>('noteFindHighlight');

const EMPTY_FIND_PLUGIN: FindPluginState = {
  query: null,
  matches: [],
  current: -1,
  capped: false,
  invalidRegex: false,
  decorations: DecorationSet.empty,
};

export function buildFindDecorations(doc: Parameters<typeof DecorationSet.create>[0], matches: readonly NoteFindMatch[], current: number): DecorationSet {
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

export function summarizeFindPlugin(st: FindPluginState | undefined, readOnly = false): NoteFindState {
  if (!st || !st.query?.search) return EMPTY_FIND_STATE;
  let replaceable = 0;
  if (!readOnly) {
    for (const m of st.matches) {
      if (m.kind === 'text') replaceable += 1;
    }
  }
  return {
    total: st.matches.length,
    current: st.current,
    replaceable,
    capped: st.capped,
    invalidRegex: st.invalidRegex,
  };
}

export const NoteFindHighlight = Extension.create({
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

export function scrollActiveFindIntoView(root: HTMLElement | null) {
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

export const NoteTagHighlight = Extension.create({
  name: 'noteTagHighlight',
  addProseMirrorPlugins() {
    return [
      new Plugin({
        key: tagPluginKey,
        props: {
          decorations(state) {
            const decos: Decoration[] = [];
            const tagRe = /(^|[\s(\uff08])(#[A-Za-z0-9_\-/\u4e00-\u9fff]+)/g;
            const blockIdRe = /(^|[\s\t])(\^[A-Za-z0-9][A-Za-z0-9_-]{0,63})\s*$/;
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
              const bm = blockIdRe.exec(node.text);
              if (bm) {
                const $end = state.doc.resolve(pos + node.nodeSize);
                if ($end.parent.isTextblock && $end.parentOffset === $end.parent.content.size) {
                  const bStart = pos + bm.index + bm[1].length;
                  const bEnd = bStart + bm[2].length;
                  decos.push(
                    Decoration.inline(bStart, bEnd, {
                      class: 'nw-block-id',
                      'data-block-id': bm[2].slice(1),
                    }),
                  );
                }
              }
            });
            return DecorationSet.create(state.doc, decos);
          },
        },
      }),
    ];
  },
});

const SOURCE_LINE_NODE_TYPES = [
  'paragraph',
  'heading',
  'blockquote',
  'codeBlock',
  'bulletList',
  'orderedList',
  'taskList',
  'listItem',
  'taskItem',
  'table',
  'horizontalRule',
  'noteCallout',
  'noteImage',
  'noteWhiteboard',
  'noteMermaid',
  'noteMath',
  'noteQuery',
  'noteEmbed',
  'noteMediaEmbed',
];

/** Attach transient 1-based Markdown source line spans to ProseMirror blocks (never serialized back to Markdown). */
export const NoteSourceLineAttrs = Extension.create({
  name: 'noteSourceLineAttrs',
  addGlobalAttributes() {
    return [
      {
        types: SOURCE_LINE_NODE_TYPES,
        attributes: {
          srcLineStart: {
            default: null,
            parseHTML: (el) => {
              const v = el.getAttribute('data-src-line-start');
              return v ? Number(v) || null : null;
            },
            renderHTML: (attrs) =>
              typeof attrs.srcLineStart === 'number' && attrs.srcLineStart > 0
                ? { 'data-src-line-start': String(attrs.srcLineStart) }
                : {},
          },
          srcLineEnd: {
            default: null,
            parseHTML: (el) => {
              const v = el.getAttribute('data-src-line-end');
              return v ? Number(v) || null : null;
            },
            renderHTML: (attrs) =>
              typeof attrs.srcLineEnd === 'number' && attrs.srcLineEnd > 0
                ? { 'data-src-line-end': String(attrs.srcLineEnd) }
                : {},
          },
        },
      },
    ];
  },
});

export const jumpFlashPluginKey = new PluginKey<DecorationSet>('noteJumpFlash');

export type JumpFlashAction = { from: number; to: number } | null;

/** Transient pulse highlight decoration applied when jumping to a heading, line, or `^block-id`. */
export const NoteJumpFlash = Extension.create({
  name: 'noteJumpFlash',
  addProseMirrorPlugins() {
    return [
      new Plugin<DecorationSet>({
        key: jumpFlashPluginKey,
        state: {
          init: () => DecorationSet.empty,
          apply(tr, prev, _oldState, newState) {
            const meta = tr.getMeta(jumpFlashPluginKey) as JumpFlashAction | undefined;
            if (meta === null) return DecorationSet.empty;
            if (meta && meta.from >= 0 && meta.to <= newState.doc.content.size && meta.to > meta.from) {
              return DecorationSet.create(newState.doc, [
                Decoration.node(meta.from, meta.to, { class: 'nw-jump-flash', 'data-jump-flash': '1' }),
              ]);
            }
            if (tr.docChanged) return prev.map(tr.mapping, tr.doc);
            return prev;
          },
        },
        props: {
          decorations(state) {
            return jumpFlashPluginKey.getState(state) ?? DecorationSet.empty;
          },
        },
      }),
    ];
  },
});
