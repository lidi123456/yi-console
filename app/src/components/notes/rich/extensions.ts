import { Mark, markInputRule, textblockTypeInputRule } from '@tiptap/core';
import { InputRule, Node, ReactNodeViewRenderer } from '@tiptap/react';
import { CodeBlockNodeView } from './codeBlockView';
import { EmbedNodeView, MediaEmbedNodeView } from './embedView';
import { QueryBlockNodeView } from './queryBlockView';
import { classifyEmbedSyntaxTarget, parseImageSizeMeta } from '../noteMarkdown';
import {
  CalloutNodeView,
  ImageNodeView,
  MathNodeView,
  MermaidNodeView,
  WhiteboardNodeView,
  WikilinkNodeView,
} from './nodeViews';

// ---------------------------------------------------------------------------
// Custom Tiptap Nodes & Marks
// ---------------------------------------------------------------------------

export const NoteCodeBlock = Node.create({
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

export const NoteWhiteboardNode = Node.create({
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
      width: { default: null },
      height: { default: null },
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

export const NoteImageNode = Node.create({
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
      width: { default: null },
      height: { default: null },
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

export const NoteMermaidNode = Node.create({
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

export const NoteMathNode = Node.create({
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

export const NoteQueryNode = Node.create({
  name: 'noteQuery',
  group: 'block',
  atom: true,
  draggable: true,
  selectable: true,
  addAttributes() {
    return {
      query: { default: '' },
    };
  },
  parseHTML() {
    return [{ tag: 'div[data-note-query]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['div', { 'data-note-query': '', ...HTMLAttributes }];
  },
  addNodeView() {
    return ReactNodeViewRenderer(QueryBlockNodeView);
  },
});

export const NoteEmbedNode = Node.create({
  name: 'noteEmbed',
  group: 'block',
  atom: true,
  draggable: true,
  selectable: true,
  addAttributes() {
    return {
      target: { default: '' },
      alias: { default: null },
    };
  },
  parseHTML() {
    return [{ tag: 'div[data-note-embed]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['div', { 'data-note-embed': '', ...HTMLAttributes }];
  },
  addNodeView() {
    return ReactNodeViewRenderer(EmbedNodeView);
  },
  addInputRules() {
    return [
      new InputRule({
        find: /!\[\[([^\]|]+?)(?:\|([^\]]*))?\]\]$/,
        handler: ({ state, range, match }) => {
          const target = (match[1] ?? '').trim();
          const pipeMeta = (match[2] ?? '').trim();
          if (!target) return null;
          // Do not promote block embed atoms inside headings or table cells where block nodes break Markdown serialization
          const $from = state.doc.resolve(range.from);
          for (let d = $from.depth; d > 0; d--) {
            const name = $from.node(d).type.name;
            if (name === 'heading' || name === 'tableCell' || name === 'tableHeader') {
              return null;
            }
          }
          const kind = classifyEmbedSyntaxTarget(target);
          if (kind === 'image' || kind === 'whiteboard') {
            const { alt, width, height } = parseImageSizeMeta(pipeMeta);
            const nodeType = state.schema.nodes[kind === 'whiteboard' ? 'noteWhiteboard' : 'noteImage'];
            if (nodeType) {
              state.tr.replaceWith(
                range.from,
                range.to,
                nodeType.create({ src: target.split('#')[0].trim(), alt, wiki: true, width, height }),
              );
            }
            return;
          }
          if (kind === 'media') {
            const mediaType = state.schema.nodes.noteMediaEmbed;
            if (mediaType) {
              state.tr.replaceWith(range.from, range.to, mediaType.create({ target, alias: pipeMeta || null }));
            }
            return;
          }
          state.tr.replaceWith(range.from, range.to, this.type.create({ target, alias: pipeMeta || null }));
        },
      }),
    ];
  },
});

export const NoteMediaEmbedNode = Node.create({
  name: 'noteMediaEmbed',
  group: 'block',
  atom: true,
  draggable: true,
  selectable: true,
  addAttributes() {
    return {
      target: { default: '' },
      alias: { default: null },
    };
  },
  parseHTML() {
    return [{ tag: 'div[data-note-media-embed]' }];
  },
  renderHTML({ HTMLAttributes }) {
    return ['div', { 'data-note-media-embed': '', ...HTMLAttributes }];
  },
  addNodeView() {
    return ReactNodeViewRenderer(MediaEmbedNodeView);
  },
});

export const NoteWikilinkNode = Node.create({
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
        find: /(?:^|[^!])\[\[([^\]|]+?)(?:\|([^\]]*))?\]\]$/,
        handler: ({ state, range, match }) => {
          const target = (match[1] ?? '').trim();
          const alias = (match[2] ?? '').trim() || null;
          if (!target) return null;
          const full = match[0] ?? '';
          const leadOffset = full.startsWith('[[') ? 0 : 1;
          state.tr.replaceWith(range.from + leadOffset, range.to, this.type.create({ target, alias }));
        },
      }),
    ];
  },
  addKeyboardShortcuts() {
    return {
      Backspace: ({ editor }) => {
        const { state } = editor;
        const { empty, $from } = state.selection;
        if (!empty) return false;
        const before = $from.nodeBefore;
        if (before && before.type.name === this.name) {
          const target = String(before.attrs.target ?? '').trim();
          const alias = String(before.attrs.alias ?? '').trim();
          const raw = alias && alias !== target ? `[[${target}|${alias}` : `[[${target}`;
          const from = $from.pos - before.nodeSize;
          return editor
            .chain()
            .command(({ tr }) => {
              tr.replaceWith(from, $from.pos, state.schema.text(raw));
              return true;
            })
            .run();
        }
        return false;
      },
    };
  },
});

export const NoteHighlight = Mark.create({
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

export const NoteCalloutNode = Node.create({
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
