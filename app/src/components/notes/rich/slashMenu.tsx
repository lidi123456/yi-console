import type { Editor as TiptapEditor } from '@tiptap/core';
import type { Dispatch, SetStateAction } from 'react';
import { getT } from '../../../i18n';
import type { WhiteboardPreset } from '../diagramTemplates';
import {
  type FloatingMenuState,
  type RichNoteEditorProps,
  type SlashCmdItem,
  type WikiCompletionOption,
} from './types';

const t = getT('notes');

export function buildSlashItems(onAskAi?: () => void): SlashCmdItem[] {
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
    {
      id: 'query',
      section: 'media',
      badge: '⌕',
      badgeTone: 'diag',
      label: t('slashQuery'),
      cmd: '/query',
      kw: 'query search live dynamic block filter task tag',
    },
    { id: 'hr', section: 'media', badge: '―', label: t('slashHr'), cmd: '/hr', kw: 'hr divider line' },
  ];
}

export function executeSlashCommand(
  editor: TiptapEditor,
  from: number,
  to: number,
  item: SlashCmdItem,
  callbacks: {
    onAskAi?: () => void;
    onOpenWhiteboard: RichNoteEditorProps['onOpenWhiteboard'];
  },
) {
  if (item.id === 'ai') {
    editor.chain().focus().deleteRange({ from, to }).run();
    callbacks.onAskAi?.();
    return;
  }
  if (item.id === 'draw' || item.id === 'flow' || item.id === 'sequence') {
    editor.chain().focus().deleteRange({ from, to }).run();
    const preset: WhiteboardPreset =
      item.id === 'flow' ? 'flowchart' : item.id === 'sequence' ? 'sequence' : 'blank';
    callbacks.onOpenWhiteboard({ preset, insertRange: { from, to: from } });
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
    case 'query':
      chain
        .insertContent([
          { type: 'noteQuery', attrs: { query: 'task-todo:' } },
          { type: 'paragraph' },
        ])
        .run();
      break;
  }
}

export interface FloatingCommandPopoversProps {
  menu: FloatingMenuState | null;
  menuIdx: number;
  setMenuIdx: Dispatch<SetStateAction<number>>;
  filteredSlash: SlashCmdItem[];
  filteredWiki: WikiCompletionOption[];
  runSlashItem: (item: SlashCmdItem) => void;
  runWikiItem: (item: WikiCompletionOption) => void;
}

export function FloatingCommandPopovers({
  menu,
  menuIdx,
  setMenuIdx,
  filteredSlash,
  filteredWiki,
  runSlashItem,
  runWikiItem,
}: FloatingCommandPopoversProps) {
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
    <>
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

      {/* Compact `[[` Wikilink & Cascade `#` / `^` / `^^` Quick-Picker Popover */}
      {menu && menu.kind === 'wikilink' && filteredWiki.length > 0 && (
        <div
          className={`nw-slash-pop nw-wiki-pop ${menu.above ? 'is-above' : ''}`}
          style={{ left: menu.x, top: menu.y }}
          role="listbox"
          onMouseDown={(e) => e.preventDefault()}
        >
          {filteredWiki.map((opt, idx) => (
            <button
              key={opt.key}
              type="button"
              role="option"
              aria-selected={idx === menuIdx}
              className={`nw-slash-item ${idx === menuIdx ? 'sel' : ''}`}
              onMouseEnter={() => setMenuIdx(idx)}
              onClick={() => runWikiItem(opt)}
            >
              <span
                className={`cm-ac-badge ${
                  opt.badgeTone === 'block'
                    ? 'tone-diag'
                    : opt.badgeTone === 'alias'
                      ? 'tone-ai'
                      : 'tone-link'
                }`}
              >
                {opt.badge}
              </span>
              <span className="nw-slash-lbl">{opt.label}</span>
              {opt.hint && <span className="nw-slash-cmd">{opt.hint}</span>}
            </button>
          ))}
        </div>
      )}
    </>
  );
}
