import { createContext } from 'react';
import type { NoteDetail, NoteMeta } from '../../../notes';
import type { WhiteboardPreset } from '../diagramTemplates';
import type { NoteFindQuery, NoteFindState } from '../noteSearch';
import type { RectBox, SelectionLines, SelectionPointerHint } from '../noteSelection';

export const BADGE_WIKI = '[[';
export const CODE_LANGS = [
  'typescript',
  'javascript',
  'python',
  'rust',
  'go',
  'bash',
  'sql',
  'json',
  'yaml',
  'html',
  'css',
  'markdown',
  'cpp',
  'java',
  'kotlin',
  'swift',
  'dockerfile',
  'diff',
] as const;

export interface RichSelectionContext {
  text: string;
  fromLine: number;
  toLine: number;
  fromPos: number;
  toPos: number;
  lines: SelectionLines;
  bounds: RectBox;
  pointer?: SelectionPointerHint;
  inTable: boolean;
  linkHref: string;
}

export type CalloutKind = 'note' | 'tip' | 'important' | 'warning' | 'caution';
export const CALLOUT_KINDS: readonly CalloutKind[] = ['note', 'tip', 'important', 'warning', 'caution'];

export interface WikilinkPreviewState {
  target: string;
  alias: string;
  heading?: string;
  blockId?: string;
  x: number;
  y: number;
  below: boolean;
  loading: boolean;
  note: NoteDetail | null;
  editMode: boolean;
  onSaveEdit: (nextTarget: string, nextAlias: string) => void;
}

export const wikilinkPreviewCache = new Map<string, { detail: NoteDetail; ts: number }>();

export interface RichNoteEditorHandle {
  focusStart: () => void;
  focusEditor: () => void;
  undo: () => void;
  redo: () => void;
  insertWhiteboard: (src: string, alt: string, range?: { from: number; to: number }) => void;
  deleteWhiteboardBySrc: (src: string) => void;
  replaceNodeWithWhiteboard: (pos: number, src: string, alt: string, expectedMermaidCode?: string) => void;
  jumpToHeadingIndex: (headingIndex: number) => void;
  jumpToLine: (line: number, opts?: { flash?: boolean }) => void;
  jumpToBlockId: (blockId: string, opts?: { flash?: boolean }) => boolean;
  replaceRangeWithWikilink: (from: number, to: number, target: string) => void;
  getSelectedFindSeed: () => string;
  setFindQuery: (query: NoteFindQuery | null, opts?: { jump?: boolean }) => NoteFindState;
  findStep: (delta: 1 | -1) => NoteFindState;
  replaceCurrent: (query: NoteFindQuery) => NoteFindState;
  replaceAll: (query: NoteFindQuery) => NoteFindState;
}

export interface RichEditorContextValue {
  readOnly: boolean;
  notesSrc?: string;
  vaultId: string;
  notePath: string;
  allNotes: NoteMeta[];
  assetRev: number;
  cardFindHits: ReadonlySet<number>;
  activeCardFindPos: number | null;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
  onOpenNoteAtLine?: (path: string, opts?: { newTab?: boolean; jumpLine?: number }) => void;
  onEditWhiteboard: (src: string) => void;
  onConvertMermaid: (code: string, nodePos: number) => void;
  onHoverWikilink: (
    req: {
      target: string;
      alias: string;
      rect: DOMRect;
      editMode?: boolean;
      onSaveEdit: (nextTarget: string, nextAlias: string) => void;
    } | null,
  ) => void;
}

export const EMPTY_POS_SET: ReadonlySet<number> = new Set();

export const RichEditorCtx = createContext<RichEditorContextValue>({
  readOnly: false,
  vaultId: 'default',
  notePath: '',
  allNotes: [],
  assetRev: 0,
  cardFindHits: EMPTY_POS_SET,
  activeCardFindPos: null,
  onOpenWikilink: () => {},
  onEditWhiteboard: () => {},
  onConvertMermaid: () => {},
  onHoverWikilink: () => {},
});

export interface SlashCmdItem {
  id: string;
  section: 'ai' | 'basic' | 'media';
  badge: string;
  badgeTone?: 'ai' | 'diag';
  label: string;
  cmd: string;
  kw: string;
}

export interface FloatingMenuState {
  kind: 'slash' | 'wikilink';
  from: number;
  to: number;
  query: string;
  x: number;
  y: number;
  above: boolean;
  isEmbed?: boolean;
}

export interface WikiCompletionOption {
  key: string;
  badge: string;
  badgeTone?: 'link' | 'block' | 'alias';
  label: string;
  hint?: string;
  /** Resulting wikilink target string (e.g. `Note`, `Note#Heading`, `Note#^id`) */
  target: string;
  alias?: string | null;
  /** When set, picking this item auto-stamps a `^block-id` via `notes.ensureBlockId` before inserting */
  ensureBlock?: { path: string; line: number; pageTarget: string };
}

export interface RichNoteEditorProps {
  src?: string;
  vaultId: string;
  notePath: string;
  /** Markdown body text (without YAML frontmatter). */
  body: string;
  /** Line offset of the hidden YAML frontmatter prefix (for AI selection line references). */
  prefixLines: number;
  /** Render the identical ProseMirror document in calm read-only mode without edit chrome. */
  readOnly?: boolean;
  allNotes: NoteMeta[];
  assetRev: number;
  onChangeBody: (nextBody: string) => void;
  onToggleReadCheck?: (checkboxIndex: number, checked: boolean) => boolean;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
  onOpenNoteAtLine?: (path: string, opts?: { newTab?: boolean; jumpLine?: number }) => void;
  onOpenWhiteboard: (req: {
    editSrc?: string;
    preset?: WhiteboardPreset;
    initialMermaidCode?: string;
    replaceMermaidPos?: number;
    insertRange?: { from: number; to: number };
  }) => void;
  onAskAi?: () => void;
  onAskAiSelection?: (sel: { text: string; fromLine: number; toLine: number }) => void;
  onExtractSelection?: (selectedText: string, replaceWith: (replacement: string) => void) => void;
  onHistoryChange?: (state: { canUndo: boolean; canRedo: boolean }) => void;
  onFindStateChange?: (state: NoteFindState) => void;
}

export interface TableHoverState {
  tableEl: HTMLTableElement;
  tableTop: number;
  tableLeft: number;
  tableWidth: number;
  tableHeight: number;
  rowEl: HTMLTableRowElement | null;
  rowIndex: number;
  rowCount: number;
  rowTop: number;
  rowHeight: number;
  cellEl: HTMLTableCellElement | null;
  colIndex: number;
  colCount: number;
  colLeft: number;
  colWidth: number;
}
