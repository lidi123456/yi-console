// Individual Jupyter Notebook cell component (Code / Markdown / Raw).
// Performance rule: inactive Code & Raw cells render via lightweight static Lezer syntax highlighting;
// a single lazy CodeMirror 6 EditorView mounts ONLY for the currently editing cell.

import { defaultKeymap, history, historyKeymap, indentWithTab } from '@codemirror/commands';
import { markdown as cmMarkdown, markdownLanguage } from '@codemirror/lang-markdown';
import { bracketMatching, indentOnInput, indentUnit, LanguageDescription, syntaxHighlighting } from '@codemirror/language';
import { languages } from '@codemirror/language-data';
import { Compartment, EditorState, Transaction } from '@codemirror/state';
import { EditorView, highlightActiveLine, keymap, lineNumbers } from '@codemirror/view';
import { memo, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { writeClipboard } from '../../clipboard';
import { getT, useLang } from '../../i18n';
import { toast } from '../../store';
import { highlight } from '../CodeEditor';
import { Icon } from '../Icon';
import { openMenu, type MenuItem } from '../Overlay';
import { highlightCodeSpans, subscribeCodeHighlight, type CodeHighlightSpan } from '../notes/noteCodeHighlight';
import {
  isCellInputCollapsed,
  isCellOutputCollapsed,
  type NotebookCell,
  type NotebookCellType,
} from './nbModel';
import {
  NotebookMarkdownBody,
  NotebookOutputList,
  type NotebookMarkdownLinkHandlers,
  type OutputLoader,
  type ResolvedOutputEntry,
} from './NotebookOutput';

export interface GlobalCollapseSignal {
  gen: number;
  collapsed: boolean | null;
}

const t = getT('notebook');

const cellCmTheme = EditorView.theme({
  '&': {
    fontSize: 'var(--fs-editor, 12px)',
    backgroundColor: 'transparent',
    color: 'var(--text)',
  },
  '&.cm-focused': { outline: 'none' },
  '.cm-scroller': {
    fontFamily: 'var(--font-editor, var(--mono))',
    lineHeight: 'var(--lh-editor, 20px)',
    overflowX: 'auto',
  },
  '.cm-content': {
    padding: '8px 10px',
    caretColor: 'var(--text)',
    minHeight: '36px',
  },
  '.cm-gutters': {
    backgroundColor: 'transparent',
    color: 'var(--text-3)',
    borderRight: '1px solid var(--hairline)',
    userSelect: 'none',
  },
  '.cm-lineNumbers .cm-gutterElement': {
    padding: '0 8px 0 8px',
    minWidth: '30px',
  },
  '.cm-activeLine': { backgroundColor: 'var(--nb-active-line)' },
  '.cm-activeLineGutter': { backgroundColor: 'transparent', color: 'var(--text)' },
  '&.cm-focused .cm-selectionBackground, .cm-selectionBackground': {
    backgroundColor: 'var(--cm-sel, rgba(37, 99, 235, 0.22)) !important',
  },
});

function rawMimeToLang(rawMime: string): string {
  const m = rawMime.toLowerCase();
  if (m.includes('html')) return 'html';
  if (m.includes('json')) return 'json';
  if (m.includes('xml') || m.includes('svg')) return 'xml';
  if (m.includes('markdown')) return 'markdown';
  if (m.includes('yaml')) return 'yaml';
  if (m.includes('latex') || m.includes('tex')) return 'latex';
  if (m.includes('css')) return 'css';
  if (m.includes('javascript')) return 'javascript';
  return '';
}

function getRawMimeType(cell: NotebookCell): string {
  const m = cell.metadata;
  if (typeof m?.raw_mimetype === 'string' && m.raw_mimetype.trim()) return m.raw_mimetype.trim();
  if (typeof m?.format === 'string' && m.format.trim()) return m.format.trim();
  return 'text/plain';
}

// ---------- Single Lazy CodeMirror 6 Editor (mounted ONLY for the active editing cell) ----------

function ActiveCellEditor({
  value,
  cellType,
  language,
  onChange,
  onExit,
  onSave,
}: {
  value: string;
  cellType: NotebookCellType;
  language: string;
  onChange: (next: string) => void;
  onExit: (advanceNext: boolean) => void;
  onSave?: () => void;
}) {
  const hostRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const langCompRef = useRef(new Compartment());
  const syncingRef = useRef(false);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;
  const onExitRef = useRef(onExit);
  onExitRef.current = onExit;
  const onSaveRef = useRef(onSave);
  onSaveRef.current = onSave;

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;

    const langComp = langCompRef.current;
    const initialLangExt =
      cellType === 'markdown'
        ? cmMarkdown({ base: markdownLanguage, codeLanguages: languages })
        : [];

    const state = EditorState.create({
      doc: value,
      extensions: [
        cellType !== 'markdown' ? lineNumbers() : [],
        highlightActiveLine(),
        history(),
        bracketMatching(),
        indentOnInput(),
        indentUnit.of('  '),
        EditorView.lineWrapping,
        syntaxHighlighting(highlight),
        cellCmTheme,
        langComp.of(initialLangExt),
        keymap.of([
          {
            key: 'Shift-Enter',
            run: () => {
              onExitRef.current(true);
              return true;
            },
          },
          {
            key: 'Mod-Enter',
            run: () => {
              onExitRef.current(false);
              return true;
            },
          },
          {
            key: 'Mod-s',
            run: () => {
              if (!onSaveRef.current) return false;
              onSaveRef.current();
              return true;
            },
          },
          {
            key: 'Escape',
            run: () => {
              onExitRef.current(false);
              return true;
            },
          },
          indentWithTab,
          ...defaultKeymap,
          ...historyKeymap,
        ]),
        EditorView.updateListener.of((update) => {
          if (update.docChanged && !syncingRef.current) {
            onChangeRef.current(update.state.doc.toString());
          }
        }),
      ],
    });

    const view = new EditorView({ state, parent: host });
    viewRef.current = view;
    view.focus();

    let alive = true;
    if (cellType !== 'markdown' && language) {
      const desc = LanguageDescription.matchLanguageName(languages, language, true);
      if (desc) {
        void desc
          .load()
          .then((support) => {
            if (!alive || !viewRef.current) return;
            viewRef.current.dispatch({ effects: langComp.reconfigure(support) });
          })
          .catch(() => {});
      }
    }

    return () => {
      alive = false;
      view.destroy();
      viewRef.current = null;
    };
  }, [cellType, language]);

  // Keep doc synced if an external update arrives without destroying cursor state or firing onChange
  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    const cur = view.state.doc.toString();
    if (cur !== value) {
      syncingRef.current = true;
      try {
        view.dispatch({
          changes: { from: 0, to: cur.length, insert: value },
          annotations: Transaction.addToHistory.of(false),
        });
      } finally {
        syncingRef.current = false;
      }
    }
  }, [value]);

  return (
    <div
      ref={hostRef}
      className={`nb-cm-host is-${cellType}`}
      onClick={(e) => e.stopPropagation()}
      onKeyDown={(e) => {
        const k = e.key.toLowerCase();
        if ((e.ctrlKey || e.metaKey) && (k === 'f' || k === 's')) return;
        e.stopPropagation();
      }}
    />
  );
}

// ---------- Static Lezer Syntax-Highlighted Code View (zero CM6 overhead for inactive cells) ----------

function findSearchMatchRanges(code: string, searchQuery: string | undefined): Array<[number, number]> {
  const q = searchQuery?.trim();
  if (!q) return [];
  const lowerQ = q.toLowerCase();
  const lowerCode = code.toLowerCase();
  // Guard against rare Unicode case-folding length expansion; fall back to exact search if lengths diverge
  const haystack = lowerCode.length === code.length ? lowerCode : code;
  const needle = lowerCode.length === code.length ? lowerQ : q;
  if (!needle) return [];
  const ranges: Array<[number, number]> = [];
  let pos = 0;
  let hit = haystack.indexOf(needle, pos);
  while (hit >= 0) {
    const end = Math.min(code.length, hit + needle.length);
    if (end > hit) ranges.push([hit, end]);
    pos = hit + needle.length;
    hit = haystack.indexOf(needle, pos);
  }
  return ranges;
}

function buildHighlightedNodes(code: string, spans: readonly CodeHighlightSpan[], searchQuery?: string): ReactNode[] {
  if (!code) return [];
  const segments: Array<{ from: number; to: number; className: string | null }> = [];
  let cursor = 0;
  for (let i = 0; i < spans.length; i++) {
    const s = spans[i];
    if (s.from > cursor) {
      segments.push({ from: cursor, to: Math.min(code.length, s.from), className: null });
    }
    const from = Math.max(cursor, s.from);
    const to = Math.min(code.length, s.to);
    if (to > from) {
      segments.push({ from, to, className: s.className });
      cursor = to;
    }
  }
  if (cursor < code.length) {
    segments.push({ from: cursor, to: code.length, className: null });
  }

  const matches = findSearchMatchRanges(code, searchQuery);
  if (matches.length === 0) {
    return segments.map((seg, i) => {
      const text = code.slice(seg.from, seg.to);
      return seg.className ? (
        <span key={`s-${i}`} className={seg.className}>
          {text}
        </span>
      ) : (
        text
      );
    });
  }

  // Merge full-text search match intervals against Lezer lexical spans so cross-token queries
  // (e.g. `plt.plot`, `import numpy`, `x = 42`) highlight cleanly while preserving syntax coloring.
  const out: ReactNode[] = [];
  let mi = 0;
  let keySeq = 0;
  for (let i = 0; i < segments.length; i++) {
    const seg = segments[i];
    while (mi < matches.length && matches[mi][1] <= seg.from) mi += 1;
    let pos = seg.from;
    let scan = mi;
    while (pos < seg.to && scan < matches.length && matches[scan][0] < seg.to) {
      const [mStart, mEnd] = matches[scan];
      if (mStart > pos) {
        const plain = code.slice(pos, mStart);
        out.push(
          seg.className ? (
            <span key={`p-${keySeq++}`} className={seg.className}>
              {plain}
            </span>
          ) : (
            plain
          ),
        );
        pos = mStart;
      }
      const hiEnd = Math.min(seg.to, mEnd);
      if (hiEnd > pos) {
        const matched = code.slice(pos, hiEnd);
        out.push(
          <mark key={`m-${keySeq++}`} className={`nb-find-hit ${seg.className ?? ''}`.trim()}>
            {matched}
          </mark>,
        );
        pos = hiEnd;
      }
      if (mEnd <= seg.to) {
        scan += 1;
      } else {
        break;
      }
    }
    if (pos < seg.to) {
      const tail = code.slice(pos, seg.to);
      out.push(
        seg.className ? (
          <span key={`t-${keySeq++}`} className={seg.className}>
            {tail}
          </span>
        ) : (
          tail
        ),
      );
    }
  }
  return out;
}

function StaticCodeBlock({
  source,
  language,
  readOnly,
  searchQuery,
  onStartEdit,
}: {
  source: string;
  language: string;
  readOnly: boolean;
  searchQuery?: string;
  onStartEdit: () => void;
}) {
  useLang();
  const [hlRev, setHlRev] = useState(0);

  useEffect(() => subscribeCodeHighlight(() => setHlRev((n) => n + 1)), []);

  const lineCount = useMemo(() => (source ? source.split('\n').length : 1), [source]);

  const nodes = useMemo(() => {
    void hlRev;
    if (!source) return null;
    const spans = highlightCodeSpans(source, language);
    return buildHighlightedNodes(source, spans, searchQuery);
  }, [source, language, hlRev, searchQuery]);

  return (
    <div
      className={`nb-static-code ${readOnly ? '' : 'is-editable'}`}
      onClick={() => {
        if (!readOnly) onStartEdit();
      }}
    >
      <div className="nb-code-gutter mono" aria-hidden="true">
        {Array.from({ length: lineCount }, (_, i) => (
          <div key={i} className="nb-code-ln">
            {i + 1}
          </div>
        ))}
      </div>
      <pre className="nb-code-pre mono">
        {source ? (
          <code>{nodes}</code>
        ) : (
          <span className="nb-code-placeholder">
            {readOnly ? t('emptyCell') : t('clickToEditCode')}
          </span>
        )}
      </pre>
    </div>
  );
}

// ---------- Notebook Cell ----------

export interface NotebookCellProps extends NotebookMarkdownLinkHandlers {
  cell: NotebookCell;
  index: number;
  totalCells: number;
  language: string;
  readOnly: boolean;
  compact: boolean;
  isSelected: boolean;
  isEditing: boolean;
  isSearchActive: boolean;
  isJumpHighlighted: boolean;
  globalCode: GlobalCollapseSignal;
  globalOutput: GlobalCollapseSignal;
  sourceSearchQuery?: string;
  outputSearchQuery?: string;
  reloadGen: number;
  resolvedCache: Map<string, ResolvedOutputEntry>;
  onSelect: (cellId: string) => void;
  onStartEdit: (cellId: string) => void;
  onFinishEdit: (advanceNext: boolean) => void;
  onChangeSource: (index: number, nextSource: string) => void;
  onInsertRelative: (index: number, position: 'above' | 'below', cellType: NotebookCellType) => void;
  onMove: (fromIndex: number, toIndex: number) => void;
  onConvertType: (index: number, nextType: NotebookCellType) => void;
  onToggleCollapse: (index: number, target: 'input' | 'output', collapsed: boolean) => void;
  onClearOutput: (index: number) => void;
  onDuplicate: (index: number) => void;
  onDelete: (index: number) => void;
  onLoadOutput?: OutputLoader;
  onConflictReload?: () => void;
  onResolveImage?: (relPath: string) => Promise<string | null>;
  onQuoteCell?: (cellIndex: number, text: string, cellType: string) => void;
  onSave?: () => void;
}

export const NotebookCellView = memo(function NotebookCellView({
  cell,
  index,
  totalCells,
  language,
  readOnly,
  compact,
  isSelected,
  isEditing,
  isSearchActive,
  isJumpHighlighted,
  globalCode,
  globalOutput,
  sourceSearchQuery,
  outputSearchQuery,
  reloadGen,
  resolvedCache,
  onSelect,
  onStartEdit,
  onFinishEdit,
  onChangeSource,
  onInsertRelative,
  onMove,
  onConvertType,
  onToggleCollapse,
  onClearOutput,
  onDuplicate,
  onDelete,
  onLoadOutput,
  onConflictReload,
  onResolveImage,
  onOpenNoteLink,
  onOpenWikilink,
  onOpenFileLink,
  onQuoteCell,
  onSave,
}: NotebookCellProps) {
  useLang();
  const [copied, setCopied] = useState(false);
  const [dragPos, setDragPos] = useState<'top' | 'bottom' | null>(null);
  const [inputOverride, setInputOverride] = useState<{ gen: number; val: boolean } | null>(null);
  const [outputOverride, setOutputOverride] = useState<{ gen: number; val: boolean } | null>(null);

  const activeInputOverride = inputOverride && inputOverride.gen === globalCode.gen ? inputOverride.val : null;
  const activeOutputOverride = outputOverride && outputOverride.gen === globalOutput.gen ? outputOverride.val : null;

  const inputCollapsed = isEditing
    ? false
    : activeInputOverride ?? (globalCode.gen > 0 ? globalCode.collapsed : null) ?? isCellInputCollapsed(cell);
  const outputCollapsed =
    activeOutputOverride ?? (globalOutput.gen > 0 ? globalOutput.collapsed : null) ?? isCellOutputCollapsed(cell);

  const hasOutputs = cell.cell_type === 'code' && Array.isArray(cell.outputs) && cell.outputs.length > 0;
  const rawMime = cell.cell_type === 'raw' ? getRawMimeType(cell) : '';
  const effectiveLang = cell.cell_type === 'code' ? language : cell.cell_type === 'raw' ? rawMimeToLang(rawMime) : 'markdown';

  const firstLineSummary = useMemo(() => {
    const first = cell.source.split(/\r?\n/).find((l) => l.trim().length > 0) ?? '';
    return first.length > 88 ? `${first.slice(0, 88)}…` : first;
  }, [cell.source]);

  const totalLines = useMemo(() => (cell.source ? cell.source.split('\n').length : 0), [cell.source]);

  const toggleInputCollapse = () => {
    const next = !inputCollapsed;
    setInputOverride({ gen: globalCode.gen, val: next });
    if (!readOnly) {
      onToggleCollapse(index, 'input', next);
    }
  };

  const toggleOutputCollapse = () => {
    const next = !outputCollapsed;
    setOutputOverride({ gen: globalOutput.gen, val: next });
    if (!readOnly) {
      onToggleCollapse(index, 'output', next);
    }
  };

  const copySource = async () => {
    const ok = await writeClipboard(cell.source);
    if (ok) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  const openInsertMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    openMenu(e, [
      { label: t('insertCodeAbove'), icon: 'code', run: () => onInsertRelative(index, 'above', 'code') },
      { label: t('insertMarkdownAbove'), icon: 'note', run: () => onInsertRelative(index, 'above', 'markdown') },
      '-',
      { label: t('insertCodeBelow'), icon: 'code', run: () => onInsertRelative(index, 'below', 'code') },
      { label: t('insertMarkdownBelow'), icon: 'note', run: () => onInsertRelative(index, 'below', 'markdown') },
    ]);
  };

  const openTypeMenu = (e: React.MouseEvent) => {
    if (readOnly) return;
    e.preventDefault();
    e.stopPropagation();
    openMenu(e, [
      { label: t('cellTypeCode'), icon: 'code', active: cell.cell_type === 'code', run: () => onConvertType(index, 'code') },
      { label: t('cellTypeMarkdown'), icon: 'note', active: cell.cell_type === 'markdown', run: () => onConvertType(index, 'markdown') },
      { label: t('cellTypeRaw'), icon: 'file', active: cell.cell_type === 'raw', run: () => onConvertType(index, 'raw') },
    ]);
  };

  const openOverflowMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    const items: (MenuItem | '-')[] = [];
    if (!readOnly) {
      items.push(
        { label: t('insertCodeAbove'), icon: 'code', run: () => onInsertRelative(index, 'above', 'code') },
        { label: t('insertMarkdownAbove'), icon: 'note', run: () => onInsertRelative(index, 'above', 'markdown') },
        { label: t('insertCodeBelow'), icon: 'code', run: () => onInsertRelative(index, 'below', 'code') },
        { label: t('insertMarkdownBelow'), icon: 'note', run: () => onInsertRelative(index, 'below', 'markdown') },
        '-',
        { label: t('moveCellUp'), icon: 'up', disabled: index === 0, run: () => onMove(index, index - 1) },
        { label: t('moveCellDown'), icon: 'down', disabled: index >= totalCells - 1, run: () => onMove(index, index + 1) },
        { label: t('duplicateCell'), icon: 'copy', run: () => onDuplicate(index) },
        {
          label: cell.cell_type === 'code' ? t('convertToMarkdown') : t('convertToCode'),
          icon: 'swap',
          run: () => onConvertType(index, cell.cell_type === 'code' ? 'markdown' : 'code'),
        },
        '-',
      );
    }
    items.push({
      label: inputCollapsed ? t('expandInput') : t('collapseInput'),
      icon: inputCollapsed ? 'unfold-all' : 'fold-all',
      run: toggleInputCollapse,
    });
    if (hasOutputs) {
      items.push({
        label: outputCollapsed ? t('expandOutput') : t('collapseOutput'),
        icon: 'eye',
        run: toggleOutputCollapse,
      });
    }
    if (!readOnly && hasOutputs) {
      items.push({ label: t('clearCellOutput'), icon: 'x', run: () => onClearOutput(index) });
    }
    items.push({ label: t('copySource'), icon: 'copy', run: () => void copySource() });
    if (onQuoteCell) {
      items.push({
        label: t('quoteToChat'),
        icon: 'quote',
        run: () => onQuoteCell(index, cell.source, cell.cell_type),
      });
    }
    if (!readOnly) {
      items.push('-', { label: t('deleteCell'), icon: 'trash', danger: true, run: () => onDelete(index) });
    }
    openMenu(e, items);
  };

  const onDragStart = (e: React.DragEvent) => {
    if (readOnly || isEditing) {
      e.preventDefault();
      return;
    }
    e.dataTransfer.effectAllowed = 'move';
    e.dataTransfer.setData('text/x-yi-nb-cell', String(index));
    e.dataTransfer.setData('text/plain', String(index));
  };

  const onDragOver = (e: React.DragEvent) => {
    if (readOnly) return;
    if (!e.dataTransfer.types.includes('text/x-yi-nb-cell')) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'move';
    const rect = e.currentTarget.getBoundingClientRect();
    setDragPos(e.clientY < rect.top + rect.height / 2 ? 'top' : 'bottom');
  };

  const onDragLeave = (e: React.DragEvent) => {
    if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
      setDragPos(null);
    }
  };

  const onDrop = (e: React.DragEvent) => {
    if (readOnly) return;
    const rawFrom = e.dataTransfer.getData('text/x-yi-nb-cell');
    const pos = dragPos;
    setDragPos(null);
    if (!rawFrom) return;
    const fromIdx = Number(rawFrom);
    if (!Number.isInteger(fromIdx) || fromIdx === index) return;
    e.preventDefault();
    const target = pos === 'bottom' ? (fromIdx < index ? index : index + 1) : fromIdx < index ? index - 1 : index;
    onMove(fromIdx, Math.max(0, Math.min(totalCells - 1, target)));
  };

  const inlineLangLabel =
    cell.cell_type === 'code'
      ? language.toLowerCase()
      : cell.cell_type === 'raw'
        ? rawMime || 'raw'
        : 'md';

  const gutterLabel =
    cell.cell_type === 'code'
      ? cell.execution_count != null
        ? `[${cell.execution_count}]`
        : '[ ]'
      : cell.cell_type === 'markdown'
        ? 'md'
        : 'raw';

  return (
    <section
      className={[
        'nb-cell',
        `is-${cell.cell_type}`,
        isSelected ? 'is-selected' : '',
        isEditing ? 'is-editing' : '',
        isSearchActive ? 'is-search-active' : '',
        isJumpHighlighted ? 'is-jump-flash' : '',
        dragPos ? `is-drag-over-${dragPos}` : '',
      ]
        .filter(Boolean)
        .join(' ')}
      data-nb-cell-index={index}
      data-nb-cell-id={cell.id}
      tabIndex={-1}
      onClick={() => onSelect(cell.id)}
      onDragOver={onDragOver}
      onDragLeave={onDragLeave}
      onDrop={onDrop}
    >
      {/* Left Compact IDE Execution / Type Gutter */}
      {!compact && (
        <div className="nb-cell-gutter">
          <span
            className={`nb-exec-count mono${cell.cell_type !== 'code' ? ' is-kind' : ''}`}
            title={cell.cell_type === 'code' ? t('executionCount') : inlineLangLabel}
          >
            {gutterLabel}
          </span>
        </div>
      )}

      <div className="nb-cell-main">
        {/* Compact Floating Hover / Selected Cell Action Bar (Zero permanent vertical overhead) */}
        <div className="nb-cell-actions" onClick={(e) => e.stopPropagation()}>
          {!readOnly && (
            <span
              className="nb-drag-handle"
              draggable={!isEditing}
              onDragStart={onDragStart}
              title={t('dragToReorder')}
              aria-label={t('dragToReorder')}
            >
              <Icon name="grip" size={12} />
            </span>
          )}
          {compact && (
            <span className="nb-exec-count is-inline mono">{gutterLabel}</span>
          )}
          {isEditing && cell.cell_type === 'markdown' && (
            <button
              type="button"
              className="nb-mini-btn is-accent"
              title={t('doneEditingHint')}
              onClick={(e) => {
                e.stopPropagation();
                onFinishEdit(false);
              }}
            >
              <Icon name="check" size={11} />
              <span>{t('doneEditing')}</span>
            </button>
          )}
          {!compact && !readOnly && (
            <>
              <button
                type="button"
                className="nb-cell-act"
                title={t('insertCellMenu')}
                aria-label={t('insertCellMenu')}
                onClick={openInsertMenu}
              >
                <Icon name="plus" size={12} />
              </button>
              <button
                type="button"
                className="nb-cell-act"
                disabled={index === 0}
                title={t('moveCellUp')}
                aria-label={t('moveCellUp')}
                onClick={() => onMove(index, index - 1)}
              >
                <Icon name="up" size={12} />
              </button>
              <button
                type="button"
                className="nb-cell-act"
                disabled={index >= totalCells - 1}
                title={t('moveCellDown')}
                aria-label={t('moveCellDown')}
                onClick={() => onMove(index, index + 1)}
              >
                <Icon name="down" size={12} />
              </button>
              <button
                type="button"
                className="nb-cell-act"
                title={cell.cell_type === 'code' ? t('convertToMarkdown') : t('convertToCode')}
                aria-label={cell.cell_type === 'code' ? t('convertToMarkdown') : t('convertToCode')}
                onClick={() => onConvertType(index, cell.cell_type === 'code' ? 'markdown' : 'code')}
              >
                <Icon name="swap" size={12} />
              </button>
            </>
          )}

          <button
            type="button"
            className="nb-cell-act"
            title={inputCollapsed ? t('expandInput') : t('collapseInput')}
            aria-label={inputCollapsed ? t('expandInput') : t('collapseInput')}
            onClick={toggleInputCollapse}
          >
            <Icon name={inputCollapsed ? 'chevron' : 'down'} size={12} />
          </button>

          {!compact && hasOutputs && (
            <button
              type="button"
              className="nb-cell-act"
              title={outputCollapsed ? t('expandOutput') : t('collapseOutput')}
              aria-label={outputCollapsed ? t('expandOutput') : t('collapseOutput')}
              onClick={toggleOutputCollapse}
            >
              <Icon name="eye" size={12} />
            </button>
          )}

          {!compact && !readOnly && hasOutputs && (
            <button
              type="button"
              className="nb-cell-act"
              title={t('clearCellOutput')}
              aria-label={t('clearCellOutput')}
              onClick={() => onClearOutput(index)}
            >
              <Icon name="x" size={12} />
            </button>
          )}

          <button
            type="button"
            className={`nb-cell-act ${copied ? 'copied' : ''}`}
            title={copied ? t('copied') : t('copySource')}
            aria-label={copied ? t('copied') : t('copySource')}
            onClick={() => void copySource()}
          >
            <Icon name={copied ? 'check' : 'copy'} size={12} />
          </button>

          {onQuoteCell && (
            <button
              type="button"
              className="nb-cell-act"
              title={t('quoteToChat')}
              aria-label={t('quoteToChat')}
              onClick={() => onQuoteCell(index, cell.source, cell.cell_type)}
            >
              <Icon name="quote" size={12} />
            </button>
          )}

          {!compact && !readOnly && (
            <button
              type="button"
              className="nb-cell-act is-danger"
              title={t('deleteCell')}
              aria-label={t('deleteCell')}
              onClick={() => onDelete(index)}
            >
              <Icon name="trash" size={12} />
            </button>
          )}

          <button
            type="button"
            className="nb-cell-act"
            title={t('moreCellActions')}
            aria-label={t('moreCellActions')}
            onClick={openOverflowMenu}
          >
            <Icon name="more" size={12} />
          </button>
        </div>

        {/* Cell Input Region */}
        {inputCollapsed ? (
          <button
            type="button"
            className="nb-collapsed-bar"
            onClick={(e) => {
              e.stopPropagation();
              toggleInputCollapse();
            }}
          >
            <Icon name="chevron" size={12} />
            <span className="nb-collapsed-preview mono">
              {firstLineSummary || t('emptyCell')}
            </span>
            <span className="nb-collapsed-count">{t('linesCount', { count: totalLines })}</span>
          </button>
        ) : (
          <div className={`nb-cell-input is-${cell.cell_type}`}>
            {cell.cell_type !== 'markdown' && (
              <button
                type="button"
                className="nb-inline-lang mono"
                disabled={readOnly}
                title={readOnly ? inlineLangLabel : t('changeCellType')}
                onClick={openTypeMenu}
              >
                {outputCollapsed && hasOutputs
                  ? `${inlineLangLabel} · ${t('outputCollapsedTag')}`
                  : inlineLangLabel}
              </button>
            )}
            {isEditing && !readOnly ? (
              <ActiveCellEditor
                value={cell.source}
                cellType={cell.cell_type}
                language={effectiveLang}
                onChange={(next) => onChangeSource(index, next)}
                onExit={onFinishEdit}
                onSave={onSave}
              />
            ) : cell.cell_type === 'markdown' ? (
              <div
                className={`nb-md-stage ${readOnly ? '' : 'is-editable'}`}
                onDoubleClick={() => {
                  if (!readOnly) onStartEdit(cell.id);
                }}
              >
                {cell.source.trim() ? (
                  <NotebookMarkdownBody
                    markdown={cell.source}
                    attachments={cell.attachments}
                    onResolveImage={onResolveImage}
                    onOpenNoteLink={onOpenNoteLink}
                    onOpenWikilink={onOpenWikilink}
                    onOpenFileLink={onOpenFileLink}
                    searchQuery={sourceSearchQuery}
                  />
                ) : (
                  <div
                    className="nb-md-placeholder"
                    onClick={() => {
                      if (!readOnly) onStartEdit(cell.id);
                    }}
                  >
                    {readOnly ? t('emptyMarkdownCell') : t('doubleClickEditMarkdown')}
                  </div>
                )}
              </div>
            ) : (
              <StaticCodeBlock
                source={cell.source}
                language={effectiveLang}
                readOnly={readOnly}
                searchQuery={sourceSearchQuery}
                onStartEdit={() => onStartEdit(cell.id)}
              />
            )}
          </div>
        )}

        {/* Cell Output Region */}
        {hasOutputs && (
          <div className="nb-cell-outputs-wrap">
            {outputCollapsed ? (
              <button
                type="button"
                className="nb-collapsed-bar is-output"
                onClick={(e) => {
                  e.stopPropagation();
                  toggleOutputCollapse();
                }}
              >
                <Icon name="chevron" size={12} />
                <span>{t('outputsCollapsed', { count: cell.outputs!.length })}</span>
              </button>
            ) : (
              <NotebookOutputList
                outputs={cell.outputs!}
                attachments={cell.attachments}
                resolvedCache={resolvedCache}
                reloadGen={reloadGen}
                onLoadOutput={onLoadOutput}
                onConflictReload={onConflictReload}
                onResolveImage={onResolveImage}
                onOpenNoteLink={onOpenNoteLink}
                onOpenWikilink={onOpenWikilink}
                onOpenFileLink={onOpenFileLink}
                searchQuery={outputSearchQuery}
              />
            )}
          </div>
        )}
      </div>
    </section>
  );
});
