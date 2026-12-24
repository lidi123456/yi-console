import type { Editor as TiptapEditor } from '@tiptap/core';
import { getT } from '../../../i18n';
import { NoteSelectionBar, type SelectionBlockOption } from '../NoteSelectionBar';
import type { RichNoteEditorProps, RichSelectionContext } from './types';

const t = getT('notes');

export interface RichSelectionBarProps {
  editor: TiptapEditor;
  selectionCtx: RichSelectionContext;
  refreshBar: () => void;
  onAskAiSelection?: RichNoteEditorProps['onAskAiSelection'];
  onExtractSelection?: RichNoteEditorProps['onExtractSelection'];
  dismissSelectionBar: () => void;
}

export function RichSelectionBar({
  editor,
  selectionCtx,
  refreshBar,
  onAskAiSelection,
  onExtractSelection,
  dismissSelectionBar,
}: RichSelectionBarProps) {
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
}
