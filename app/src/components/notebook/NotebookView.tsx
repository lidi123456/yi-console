// Reusable Jupyter Notebook (.ipynb) viewer & editor shared across Notes (`NoteDocumentPane`),
// Session Right Panel (`NoteTabPane`), and FilePanel repository preview.
// Features: single lazy CM6 editor on active cell, static Lezer highlight on inactive cells,
// cell-level structural AI Diff review, Raw JSON skinny guard for detached `__yiOutputRef`,
// scoped search (All / Source / Output), outline extraction, and Export to Markdown.

import { defaultKeymap, history, historyKeymap, indentWithTab } from '@codemirror/commands';
import { bracketMatching, indentOnInput, LanguageDescription, syntaxHighlighting } from '@codemirror/language';
import { languages } from '@codemirror/language-data';
import { Compartment, EditorState, Transaction } from '@codemirror/state';
import { EditorView, highlightActiveLine, keymap, lineNumbers } from '@codemirror/view';
import { diffLines } from 'diff';
import { forwardRef, useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState } from 'react';
import { writeClipboard } from '../../clipboard';
import { getT, trErr, useLang } from '../../i18n';
import { toast } from '../../store';
import { basename, downloadText } from '../../util';
import { highlight } from '../CodeEditor';
import { Icon } from '../Icon';
import { askConfirm } from '../Overlay';
import {
  buildNotebookStructuralSignature,
  clearAllOutputs,
  clearCellOutputs,
  convertCellType,
  deleteCell,
  diffNotebooks,
  duplicateCell,
  extractNotebookOutline,
  getNotebookKernelDisplayName,
  getNotebookLanguage,
  hasDetachedOutputs,
  insertCell,
  moveCell,
  normalizeMultiline,
  notebookToMarkdown,
  parseNotebook,
  searchNotebook,
  serializeNotebook,
  updateCellMetaCollapsed,
  updateCellSource,
  type NotebookCell,
  type NotebookCellDiff,
  type NotebookCellType,
  type NotebookDocument,
  type NotebookOutlineItem,
  type NotebookOutputRef,
  type NotebookSearchScope,
} from './nbModel';
import { NotebookCellView, type GlobalCollapseSignal } from './NotebookCell';
import type { NotebookMarkdownLinkHandlers, ResolvedOutputEntry } from './NotebookOutput';

const t = getT('notebook');
const tNotes = getT('notes');
const SOURCE_SERIALIZE_DEBOUNCE_MS = 250;

export type NotebookViewMode = 'notebook' | 'raw';

export interface NotebookViewHandle {
  openFind: () => void;
  closeFind: () => void;
  flush: () => string | undefined;
  isDirty: () => boolean;
}

export interface NotebookViewProps extends NotebookMarkdownLinkHandlers {
  raw: string;
  path: string;
  /** Optional human-readable path used for client-side export filenames when `path` is a virtual draft ID */
  displayPath?: string;
  readOnly?: boolean;
  dirty?: boolean;
  compact?: boolean;
  hasDetached?: boolean;
  viewMode?: NotebookViewMode;
  onViewModeChange?: (mode: NotebookViewMode) => void;
  hideModeToggle?: boolean;
  hideStatusBar?: boolean;
  backlinkCount?: number;
  onClickBacklinks?: () => void;
  jumpCellIndex?: number | null;
  jumpSeq?: number;
  pendingRaw?: string | null;
  pendingSummary?: string;
  onAcceptPending?: () => void;
  onRejectPending?: () => void;
  onChange?: (nextRaw: string) => void;
  onLoadOutput?: (ref: NotebookOutputRef) => Promise<{ value: unknown; mime: string } | null>;
  onLoadFullRaw?: () => Promise<string | null>;
  onConflictReload?: () => void;
  onResolveImage?: (relPath: string) => Promise<string | null>;
  onExportMarkdown?: () => void;
  onQuoteCell?: (cellIndex: number, text: string, cellType: string) => void;
  onOutlineChange?: (items: NotebookOutlineItem[]) => void;
  onSave?: () => void;
}

interface OutlineNavEntry {
  cellId: string;
  cellIndex: number;
  kind: 'heading' | 'code' | 'markdown' | 'raw';
  headingLevel?: number;
  execBadge?: string;
  icon: 'code' | 'chart' | 'list' | 'file';
  label: string;
  hasError: boolean;
  indent: number;
}

function buildOutlineNavEntries(doc: NotebookDocument): {
  entries: OutlineNavEntry[];
  codeCount: number;
  markdownCount: number;
  errorCount: number;
  firstErrorCellIndex: number | null;
} {
  const entries: OutlineNavEntry[] = [];
  let codeCount = 0;
  let markdownCount = 0;
  let errorCount = 0;
  let firstErrorCellIndex: number | null = null;
  let currentIndent = 0;

  for (let i = 0; i < doc.cells.length; i++) {
    const cell: NotebookCell = doc.cells[i];
    if (cell.cell_type === 'markdown') {
      markdownCount += 1;
      const lines = cell.source.split(/\r?\n/);
      let headingMatch: RegExpExecArray | null = null;
      for (const ln of lines) {
        const m = /^(#{1,6})\s+(.+?)\s*#*$/.exec(ln.trim());
        if (m) {
          headingMatch = m;
          break;
        }
      }
      if (headingMatch) {
        const level = headingMatch[1].length;
        const cleanText = headingMatch[2]
          .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
          .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
          .replace(/[`*_~]/g, '')
          .trim();
        currentIndent = Math.min(2, Math.max(1, level));
        entries.push({
          cellId: cell.id,
          cellIndex: i,
          kind: 'heading',
          headingLevel: level,
          icon: 'file',
          label: cleanText || `Markdown #${i + 1}`,
          hasError: false,
          indent: Math.max(0, level - 1),
        });
      } else {
        const firstLine = lines.find((l) => l.trim().length > 0)?.trim() ?? '';
        entries.push({
          cellId: cell.id,
          cellIndex: i,
          kind: 'markdown',
          icon: 'file',
          label: firstLine.replace(/[`*_#>]/g, '').trim().slice(0, 40) || `Markdown #${i + 1}`,
          hasError: false,
          indent: currentIndent,
        });
      }
    } else if (cell.cell_type === 'code') {
      codeCount += 1;
      const outputs = cell.outputs ?? [];
      const hasError = outputs.some((o) => o.output_type === 'error');
      if (hasError) {
        errorCount += 1;
        if (firstErrorCellIndex === null) firstErrorCellIndex = i;
      }
      let icon: 'code' | 'chart' | 'list' = 'code';
      for (const out of outputs) {
        if (out.output_type === 'display_data' || out.output_type === 'execute_result') {
          const dataObj =
            'data' in out && out.data && typeof out.data === 'object'
              ? (out.data as Record<string, unknown>)
              : null;
          if (!dataObj) continue;
          const keys = Object.keys(dataObj);
          if (
            keys.some(
              (k) =>
                k.startsWith('image/') ||
                k.includes('plotly') ||
                k.includes('vega') ||
                k.includes('geo+json'),
            )
          ) {
            icon = 'chart';
            break;
          }
          if (keys.includes('text/html')) {
            const rawHtml = normalizeMultiline(dataObj['text/html']);
            if (/<table\b/i.test(rawHtml)) {
              icon = 'list';
            }
          }
        }
      }
      const lines = cell.source.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
      const meaningful =
        lines.find((l) => !l.startsWith('#') && !l.startsWith('import ') && !l.startsWith('from ')) ??
        lines.find((l) => !l.startsWith('#')) ??
        lines[0] ??
        '';
      let label = meaningful.replace(/^def\s+/, '').replace(/:$/, '').trim();
      if (!label) label = `Cell #${i + 1}`;
      if (label.length > 36) label = `${label.slice(0, 35)}…`;
      entries.push({
        cellId: cell.id,
        cellIndex: i,
        kind: 'code',
        execBadge: cell.execution_count != null ? `[${cell.execution_count}]` : `[${i + 1}]`,
        icon,
        label,
        hasError,
        indent: currentIndent,
      });
    } else {
      const first = cell.source.split(/\r?\n/).find((l) => l.trim().length > 0)?.trim() ?? '';
      entries.push({
        cellId: cell.id,
        cellIndex: i,
        kind: 'raw',
        icon: 'file',
        label: first.slice(0, 36) || `Raw #${i + 1}`,
        hasError: false,
        indent: currentIndent,
      });
    }
  }

  return { entries, codeCount, markdownCount, errorCount, firstErrorCellIndex };
}

// ---------- Single Lazy CM6 Raw JSON Editor ----------

const rawCmTheme = EditorView.theme({
  '&': {
    height: '100%',
    fontSize: 'var(--fs-editor, 12px)',
    backgroundColor: 'var(--bg)',
    color: 'var(--text)',
  },
  '&.cm-focused': { outline: 'none' },
  '.cm-scroller': {
    fontFamily: 'var(--font-editor, var(--mono))',
    lineHeight: 'var(--lh-editor, 20px)',
  },
  '.cm-content': { padding: '8px 12px', caretColor: 'var(--text)' },
  '.cm-gutters': {
    backgroundColor: 'var(--bg)',
    color: 'var(--text-3)',
    borderRight: '1px solid var(--hairline)',
  },
  '.cm-activeLine': { backgroundColor: 'var(--nb-active-line)' },
});

function RawJsonEditor({
  value,
  readOnly,
  onChange,
  onSave,
}: {
  value: string;
  readOnly: boolean;
  onChange?: (next: string) => void;
  onSave?: () => void;
}) {
  const hostRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const roCompRef = useRef(new Compartment());
  const langCompRef = useRef(new Compartment());
  const syncingRef = useRef(false);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;
  const onSaveRef = useRef(onSave);
  onSaveRef.current = onSave;

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    const roComp = roCompRef.current;
    const langComp = langCompRef.current;

    const state = EditorState.create({
      doc: value,
      extensions: [
        lineNumbers(),
        highlightActiveLine(),
        history(),
        bracketMatching(),
        indentOnInput(),
        EditorView.lineWrapping,
        syntaxHighlighting(highlight),
        rawCmTheme,
        roComp.of([EditorState.readOnly.of(readOnly), EditorView.editable.of(!readOnly)]),
        langComp.of([]),
        keymap.of([
          {
            key: 'Mod-s',
            run: () => {
              if (!onSaveRef.current) return false;
              onSaveRef.current();
              return true;
            },
          },
          indentWithTab,
          ...defaultKeymap,
          ...historyKeymap,
        ]),
        EditorView.updateListener.of((update) => {
          if (update.docChanged && !syncingRef.current) {
            onChangeRef.current?.(update.state.doc.toString());
          }
        }),
      ],
    });
    const view = new EditorView({ state, parent: host });
    viewRef.current = view;

    let alive = true;
    const desc = LanguageDescription.matchLanguageName(languages, 'json', true);
    if (desc) {
      void desc
        .load()
        .then((support) => {
          if (!alive || !viewRef.current) return;
          viewRef.current.dispatch({ effects: langComp.reconfigure(support) });
        })
        .catch(() => {});
    }

    return () => {
      alive = false;
      view.destroy();
      viewRef.current = null;
    };
  }, []);

  useEffect(() => {
    viewRef.current?.dispatch({
      effects: roCompRef.current.reconfigure([
        EditorState.readOnly.of(readOnly),
        EditorView.editable.of(!readOnly),
      ]),
    });
  }, [readOnly]);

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

  return <div ref={hostRef} className="nb-raw-cm" />;
}

// ---------- Cell-Level Structural AI Diff Review View ----------

function CellDiffCard({ diff }: { diff: NotebookCellDiff }) {
  useLang();

  const lineParts = useMemo(() => {
    if (diff.kind !== 'modified') return null;
    return diffLines(diff.beforeSource ?? '', diff.afterSource ?? '');
  }, [diff.kind, diff.beforeSource, diff.afterSource]);

  const kindLabel =
    diff.kind === 'added'
      ? t('diffAdded')
      : diff.kind === 'removed'
        ? t('diffRemoved')
        : diff.kind === 'modified'
          ? t('diffModified')
          : t('diffUnchanged');

  const cellTypeLabel =
    diff.cellType === 'code'
      ? t('cellTypeCode')
      : diff.cellType === 'markdown'
        ? t('cellTypeMarkdown')
        : t('cellTypeRaw');

  return (
    <div className={`nb-diff-card is-${diff.kind}`}>
      <div className="nb-diff-card-head">
        <span className={`nb-diff-kind is-${diff.kind}`}>{kindLabel}</span>
        <span className="nb-diff-pos mono">#{diff.cellIndex + 1}</span>
        <span className={`nb-type-pill is-${diff.cellType}`}>{cellTypeLabel}</span>
        {diff.beforeCellType && diff.beforeCellType !== diff.cellType && (
          <span className="nb-diff-meta">
            {t('diffTypeChanged', { from: diff.beforeCellType, to: diff.cellType })}
          </span>
        )}
        {diff.outputChanged && <span className="nb-diff-out-badge">{t('diffOutputsChanged')}</span>}
      </div>

      {diff.kind === 'added' && (
        <pre className="nb-diff-pre mono is-added">{diff.afterSource || t('emptyCell')}</pre>
      )}
      {diff.kind === 'removed' && (
        <pre className="nb-diff-pre mono is-removed">{diff.beforeSource || t('emptyCell')}</pre>
      )}
      {diff.kind === 'modified' && lineParts && (
        <div className="nb-diff-lines mono">
          {lineParts.map((part, pi) => {
            const lines = part.value.split('\n');
            if (lines.length > 1 && lines[lines.length - 1] === '') lines.pop();
            const cls = part.added ? 'is-add' : part.removed ? 'is-del' : 'is-ctx';
            const prefix = part.added ? '+' : part.removed ? '-' : ' ';
            return lines.map((line, li) => (
              <div key={`${pi}-${li}`} className={`nb-diff-line ${cls}`}>
                <span className="nb-diff-sign">{prefix}</span>
                <span className="nb-diff-text">{line}</span>
              </div>
            ));
          })}
        </div>
      )}
      {diff.kind === 'unchanged' && (
        <div className="nb-diff-unchanged-preview mono">
          {(diff.afterSource ?? '').split('\n')[0] || t('emptyCell')}
        </div>
      )}
    </div>
  );
}

// ---------- Main Notebook View ----------

export const NotebookView = forwardRef<NotebookViewHandle, NotebookViewProps>(function NotebookView(
  {
    raw,
    path,
    displayPath,
    readOnly = false,
    dirty = false,
    compact = false,
    hasDetached = false,
    viewMode: controlledViewMode,
    onViewModeChange,
    hideModeToggle = false,
    hideStatusBar = false,
    backlinkCount,
    onClickBacklinks,
    jumpCellIndex = null,
    jumpSeq = 0,
    pendingRaw = null,
    pendingSummary,
    onAcceptPending,
    onRejectPending,
    onChange,
    onLoadOutput,
    onLoadFullRaw,
    onConflictReload,
    onResolveImage,
    onOpenNoteLink,
    onOpenWikilink,
    onOpenFileLink,
    onExportMarkdown,
    onQuoteCell,
    onOutlineChange,
    onSave,
  },
  ref,
) {
  useLang();
  const rootRef = useRef<HTMLDivElement>(null);
  const scrollerRef = useRef<HTMLDivElement>(null);

  // Cache last self-serialized `(path, raw, doc, sig)` so exact & backend skinny-save echoes
  // neither re-parse JSON needlessly nor wipe newer buffered cell keystrokes.
  const lastSavedRef = useRef<{
    path: string;
    raw: string;
    doc: NotebookDocument;
    sig: string | null;
  } | null>(null);
  const lastRawEditRef = useRef<string | null>(null);
  const lastRawEditSigRef = useRef<string | null>(null);
  const fullRawReqRef = useRef(0);
  const prevRawRef = useRef<string>(raw);
  const appliedJumpKeyRef = useRef<string | null>(null);
  const jumpFlashTimerRef = useRef<number | null>(null);
  // Buffered cell-source draft for 250ms debounced serialization on keystrokes
  const pendingDocRef = useRef<NotebookDocument | null>(null);
  const pendingPathRef = useRef<string>(path);
  const serializeTimerRef = useRef<number | null>(null);
  const onSaveRef = useRef(onSave);
  onSaveRef.current = onSave;
  const onOpenNoteLinkRef = useRef(onOpenNoteLink);
  onOpenNoteLinkRef.current = onOpenNoteLink;
  const onOpenWikilinkRef = useRef(onOpenWikilink);
  onOpenWikilinkRef.current = onOpenWikilink;
  const onOpenFileLinkRef = useRef(onOpenFileLink);
  onOpenFileLinkRef.current = onOpenFileLink;
  const onQuoteCellRef = useRef(onQuoteCell);
  onQuoteCellRef.current = onQuoteCell;
  const flushPendingDocRef = useRef<(updateUi?: boolean) => string | undefined>(() => undefined);

  const parsed = useMemo(() => {
    if (
      lastSavedRef.current &&
      lastSavedRef.current.path === path &&
      lastSavedRef.current.raw === raw
    ) {
      return { doc: lastSavedRef.current.doc, error: null, isOwnEcho: true, isExactEcho: true };
    }
    const res = parseNotebook(raw);
    const isSigEcho = Boolean(
      res.doc &&
        lastSavedRef.current &&
        lastSavedRef.current.path === path &&
        lastSavedRef.current.sig !== null &&
        buildNotebookStructuralSignature(res.doc) === lastSavedRef.current.sig,
    );
    return { doc: res.doc, error: res.error, isOwnEcho: isSigEcho, isExactEcho: false };
  }, [raw, path]);
  const isExternalRaw = raw !== prevRawRef.current && !parsed.isOwnEcho;
  const doc =
    !isExternalRaw && pendingDocRef.current && pendingPathRef.current === path
      ? pendingDocRef.current
      : parsed.doc;

  // Per-path resolved detached output cache (`refId:sha256` -> `{ value, mime }`)
  const resolvedCacheRef = useRef<Map<string, ResolvedOutputEntry>>(new Map());
  const prevPathRef = useRef(path);
  if (prevPathRef.current !== path) {
    prevPathRef.current = path;
    resolvedCacheRef.current = new Map();
  }

  const effectiveReadOnly = readOnly || Boolean(doc?._convertedFromV3) || !onChange;
  const isSkinny = Boolean(hasDetached || (doc && hasDetachedOutputs(doc)));

  // Mirror `CodeEditor.tsx` committedRef: keep the active path's `onChange`/`readOnly` frozen
  // across a `path` prop change until `useEffect([path])` cleanup flushes the previous document.
  const latestPropsRef = useRef({ onChange, readOnly: effectiveReadOnly });
  latestPropsRef.current = { onChange, readOnly: effectiveReadOnly };
  const committedRef = useRef({ path, onChange, readOnly: effectiveReadOnly });
  if (committedRef.current.path === path) {
    committedRef.current.onChange = onChange;
    committedRef.current.readOnly = effectiveReadOnly;
  }

  const [internalViewMode, setInternalViewMode] = useState<NotebookViewMode>('notebook');
  const viewMode = controlledViewMode ?? internalViewMode;
  const setViewMode = useCallback(
    (next: NotebookViewMode) => {
      if (next === 'raw') flushPendingDocRef.current();
      if (controlledViewMode === undefined) setInternalViewMode(next);
      onViewModeChange?.(next);
    },
    [controlledViewMode, onViewModeChange],
  );
  const [outlineOpen, setOutlineOpen] = useState<boolean>(() => !compact);
  const [selectedCellId, setSelectedCellId] = useState<string | null>(null);
  const [editingCellId, setEditingCellId] = useState<string | null>(null);
  const [globalCode, setGlobalCode] = useState<GlobalCollapseSignal>({ gen: 0, collapsed: null });
  const [globalOutput, setGlobalOutput] = useState<GlobalCollapseSignal>({ gen: 0, collapsed: null });
  const [jumpFlashIndex, setJumpFlashIndex] = useState<number | null>(null);
  const [externalReloadGen, setExternalReloadGen] = useState(0);

  // Scoped Search state
  const [findOpen, setFindOpen] = useState(false);
  const [findQuery, setFindQuery] = useState('');
  const [findScope, setFindScope] = useState<NotebookSearchScope>('all');
  const [findIdx, setFindIdx] = useState(0);
  const findInputRef = useRef<HTMLInputElement>(null);

  // Raw JSON Skinny Guard & draft validation state
  const [fullRaw, setFullRaw] = useState<string | null>(null);
  const [loadingFullRaw, setLoadingFullRaw] = useState(false);
  const [rawDraft, setRawDraft] = useState<string | null>(null);
  const [rawJsonError, setRawJsonError] = useState<string | null>(null);
  const [rawCopied, setRawCopied] = useState(false);

  // Pending AI Diff Review state
  const [diffTab, setDiffTab] = useState<'diff' | 'current'>('diff');
  const [showUnchangedDiff, setShowUnchangedDiff] = useState(false);

  // Live refs so cell callbacks stay stable across keystrokes and preserve `React.memo` on untouched cells
  const docRef = useRef<NotebookDocument | null>(doc);
  docRef.current = doc;
  const editingCellIdRef = useRef<string | null>(editingCellId);
  editingCellIdRef.current = editingCellId;
  const selectedCellIdRef = useRef<string | null>(selectedCellId);
  selectedCellIdRef.current = selectedCellId;
  const effectiveReadOnlyRef = useRef<boolean>(effectiveReadOnly);
  effectiveReadOnlyRef.current = effectiveReadOnly;

  const flushPendingDoc = useCallback((updateUi = true): string | undefined => {
    if (serializeTimerRef.current !== null) {
      window.clearTimeout(serializeTimerRef.current);
      serializeTimerRef.current = null;
    }
    const pending = pendingDocRef.current;
    if (!pending) return undefined;
    pendingDocRef.current = null;
    const {
      path: committedPath,
      onChange: committedOnChange,
      readOnly: committedReadOnly,
    } = committedRef.current;
    if (!committedOnChange || committedReadOnly) return undefined;
    const nextRaw = serializeNotebook(pending);
    lastSavedRef.current = {
      path: committedPath,
      raw: nextRaw,
      doc: pending,
      sig: buildNotebookStructuralSignature(pending),
    };
    lastRawEditRef.current = null;
    if (updateUi) {
      setFullRaw(null);
      setRawDraft(null);
      setRawJsonError(null);
    }
    committedOnChange(nextRaw);
    return nextRaw;
  }, []);
  flushPendingDocRef.current = flushPendingDoc;

  const handleSave = useCallback(() => {
    flushPendingDoc();
    onSaveRef.current?.();
  }, [flushPendingDoc]);

  const handleOpenNoteLink = useCallback(
    (vaultId: string, relPath: string, anchor?: string, opts?: { newView?: boolean }) => {
      flushPendingDoc();
      onOpenNoteLinkRef.current?.(vaultId, relPath, anchor, opts);
    },
    [flushPendingDoc],
  );

  const handleOpenWikilink = useCallback(
    (target: string) => {
      flushPendingDoc();
      onOpenWikilinkRef.current?.(target);
    },
    [flushPendingDoc],
  );

  const handleOpenFileLink = useCallback(
    (filePath: string, line?: number) => {
      flushPendingDoc();
      onOpenFileLinkRef.current?.(filePath, line);
    },
    [flushPendingDoc],
  );

  const handleQuoteCell = useCallback(
    (cellIndex: number, text: string, cellType: string) => {
      const liveText = docRef.current?.cells[cellIndex]?.source ?? text;
      flushPendingDoc();
      onQuoteCellRef.current?.(cellIndex, liveText, cellType);
    },
    [flushPendingDoc],
  );

  // Flush buffered source edits if a controlled parent switches to Raw JSON mode
  useEffect(() => {
    if (viewMode === 'raw' && pendingDocRef.current) {
      flushPendingDoc();
    }
  }, [viewMode, flushPendingDoc]);

  // Flush previous document via committedRef on path switch or unmount, then reset transient UI state
  useEffect(() => {
    committedRef.current = {
      path,
      onChange: latestPropsRef.current.onChange,
      readOnly: latestPropsRef.current.readOnly,
    };
    fullRawReqRef.current += 1;
    appliedJumpKeyRef.current = null;
    lastSavedRef.current = null;
    lastRawEditRef.current = null;
    lastRawEditSigRef.current = null;
    prevRawRef.current = raw;
    if (serializeTimerRef.current !== null) {
      window.clearTimeout(serializeTimerRef.current);
      serializeTimerRef.current = null;
    }
    pendingDocRef.current = null;
    pendingPathRef.current = path;
    if (jumpFlashTimerRef.current) {
      window.clearTimeout(jumpFlashTimerRef.current);
      jumpFlashTimerRef.current = null;
    }
    setSelectedCellId(null);
    setEditingCellId(null);
    setGlobalCode({ gen: 0, collapsed: null });
    setGlobalOutput({ gen: 0, collapsed: null });
    setJumpFlashIndex(null);
    setFullRaw(null);
    setLoadingFullRaw(false);
    setRawDraft(null);
    setRawJsonError(null);
    // Reset only uncontrolled internal mode so mount/remount never overrides a parent's controlled viewMode
    setInternalViewMode('notebook');

    return () => {
      fullRawReqRef.current += 1;
      if (jumpFlashTimerRef.current) {
        window.clearTimeout(jumpFlashTimerRef.current);
        jumpFlashTimerRef.current = null;
      }
      flushPendingDoc(false);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [path, flushPendingDoc]);

  // Invalidate stale `fullRaw` / `rawDraft` whenever `raw` changes outside our own Raw JSON edits
  // (e.g. Notebook-mode edits or external AI/disk reloads), while preserving `fullRaw` when the
  // backend echoes back a skinny re-detached snapshot of our own Raw JSON save and preserving
  // in-progress buffered cell typing across backend skinny-save echoes.
  useEffect(() => {
    if (raw === prevRawRef.current) return;
    prevRawRef.current = raw;
    if (lastRawEditRef.current !== null && raw === lastRawEditRef.current) {
      return;
    }
    if (lastRawEditSigRef.current !== null) {
      const echoed = parseNotebook(raw);
      if (
        echoed.doc &&
        buildNotebookStructuralSignature(echoed.doc) === lastRawEditSigRef.current
      ) {
        // Consume the single save echo so subsequent external output-only updates still invalidate fullRaw
        lastRawEditRef.current = raw;
        lastRawEditSigRef.current = null;
        return;
      }
    }
    fullRawReqRef.current += 1;
    lastRawEditRef.current = null;
    lastRawEditSigRef.current = null;
    setFullRaw(null);
    setLoadingFullRaw(false);
    setRawDraft(null);
    setRawJsonError(null);
    if (parsed.isOwnEcho) {
      if (parsed.doc && lastSavedRef.current && lastSavedRef.current.path === path) {
        lastSavedRef.current = {
          path,
          raw,
          doc: parsed.doc,
          // Keep `sig` across the immediate parent exact echo (while awaiting backend save),
          // and consume it once the non-exact backend skinny-save echo arrives so later
          // external detached-output updates or conflict reloads still bump `externalReloadGen`.
          sig: parsed.isExactEcho ? lastSavedRef.current.sig : null,
        };
      }
      return;
    }
    if (serializeTimerRef.current !== null) {
      window.clearTimeout(serializeTimerRef.current);
      serializeTimerRef.current = null;
    }
    pendingDocRef.current = null;
    setExternalReloadGen((g) => g + 1);
  }, [raw, path, parsed]);

  // Default to Cell Diff view whenever a new pending AI proposal arrives
  useEffect(() => {
    if (pendingRaw !== null) setDiffTab('diff');
  }, [pendingRaw]);

  // Extract & publish Markdown outline to parent (`NoteFloatingToc` / Inspector Outline)
  const outline = useMemo(() => (doc ? extractNotebookOutline(doc) : []), [doc]);
  const lastOutlineSigRef = useRef<string>('');
  useEffect(() => {
    if (!onOutlineChange) return;
    const sig = outline.map((o) => `${o.level}:${o.cellIndex}:${o.cellId}:${o.text}`).join('\n');
    if (sig !== lastOutlineSigRef.current) {
      lastOutlineSigRef.current = sig;
      onOutlineChange(outline);
    }
  }, [outline, onOutlineChange]);

  // Jump to cell from Outline or anchor navigation — execute each unique `(path, jumpSeq, jumpCellIndex)` at most once
  const cellCount = doc?.cells.length ?? 0;
  useEffect(() => {
    if (jumpCellIndex == null || !docRef.current) return;
    if (jumpCellIndex < 0 || jumpCellIndex >= cellCount) return;
    const jumpKey = `${path}:${jumpSeq}:${jumpCellIndex}`;
    if (appliedJumpKeyRef.current === jumpKey) return;
    appliedJumpKeyRef.current = jumpKey;

    setViewMode('notebook');
    const cell = docRef.current.cells[jumpCellIndex];
    if (cell) setSelectedCellId(cell.id);
    setJumpFlashIndex(jumpCellIndex);
    const raf = window.requestAnimationFrame(() => {
      const el = scrollerRef.current?.querySelector<HTMLElement>(
        `[data-nb-cell-index="${jumpCellIndex}"]`,
      );
      el?.scrollIntoView({ block: 'start', behavior: 'smooth' });
    });
    if (jumpFlashTimerRef.current) window.clearTimeout(jumpFlashTimerRef.current);
    jumpFlashTimerRef.current = window.setTimeout(() => {
      jumpFlashTimerRef.current = null;
      setJumpFlashIndex(null);
    }, 1400);
    return () => {
      window.cancelAnimationFrame(raf);
    };
  }, [path, jumpCellIndex, jumpSeq, cellCount, setViewMode]);

  useImperativeHandle(
    ref,
    () => ({
      openFind() {
        setViewMode('notebook');
        setFindOpen(true);
        window.requestAnimationFrame(() => findInputRef.current?.focus());
      },
      closeFind() {
        setFindOpen(false);
      },
      flush() {
        return flushPendingDoc(true);
      },
      isDirty() {
        return Boolean(pendingDocRef.current) && !committedRef.current.readOnly;
      },
    }),
    [setViewMode, flushPendingDoc],
  );

  // Scoped Search matches
  const searchMatches = useMemo(() => {
    if (!doc || !findOpen || !findQuery.trim()) return [];
    return searchNotebook(doc, findQuery.trim(), findScope);
  }, [doc, findOpen, findQuery, findScope]);

  const activeSearchMatch =
    searchMatches.length > 0 ? searchMatches[((findIdx % searchMatches.length) + searchMatches.length) % searchMatches.length] : null;

  useEffect(() => {
    setFindIdx(0);
  }, [findQuery, findScope]);

  useEffect(() => {
    if (!activeSearchMatch) return;
    const el = scrollerRef.current?.querySelector<HTMLElement>(
      `[data-nb-cell-index="${activeSearchMatch.cellIndex}"]`,
    );
    el?.scrollIntoView({ block: 'center', behavior: 'smooth' });
  }, [activeSearchMatch?.cellIndex, activeSearchMatch?.region, activeSearchMatch?.start]);

  // Cell-level structural AI diff
  const pendingDiff = useMemo(() => {
    if (!pendingRaw || !doc) return null;
    const parsedPending = parseNotebook(pendingRaw);
    if (!parsedPending.doc) {
      return { error: parsedPending.error ?? 'Invalid notebook JSON', summary: null };
    }
    return { error: null, summary: diffNotebooks(doc, parsedPending.doc) };
  }, [pendingRaw, doc]);

  const commitDoc = useCallback((nextDoc: NotebookDocument) => {
    if (serializeTimerRef.current !== null) {
      window.clearTimeout(serializeTimerRef.current);
      serializeTimerRef.current = null;
    }
    pendingDocRef.current = null;
    docRef.current = nextDoc;
    const {
      path: committedPath,
      onChange: committedOnChange,
      readOnly: committedReadOnly,
    } = committedRef.current;
    if (!committedOnChange || committedReadOnly) return;
    const nextRaw = serializeNotebook(nextDoc);
    lastSavedRef.current = {
      path: committedPath,
      raw: nextRaw,
      doc: nextDoc,
      sig: buildNotebookStructuralSignature(nextDoc),
    };
    lastRawEditRef.current = null;
    setFullRaw(null);
    setRawDraft(null);
    setRawJsonError(null);
    committedOnChange(nextRaw);
  }, []);

  // Stable cell selection & mutation callbacks (read live state via refs to keep React.memo intact)
  const handleSelectCell = useCallback(
    (id: string) => {
      if (editingCellIdRef.current && editingCellIdRef.current !== id) {
        flushPendingDoc();
      }
      setSelectedCellId(id);
      setEditingCellId((cur) => (cur && cur !== id ? null : cur));
    },
    [flushPendingDoc],
  );

  const handleStartEditCell = useCallback(
    (id: string) => {
      if (effectiveReadOnlyRef.current) return;
      if (editingCellIdRef.current && editingCellIdRef.current !== id) {
        flushPendingDoc();
      }
      setSelectedCellId(id);
      setEditingCellId(id);
    },
    [flushPendingDoc],
  );

  const handleInsertCell = useCallback(
    (index: number, cellType: NotebookCellType) => {
      const cur = docRef.current;
      if (!cur || effectiveReadOnlyRef.current) return;
      const res = insertCell(cur, index, cellType, '');
      commitDoc(res.doc);
      setSelectedCellId(res.cellId);
      setEditingCellId(res.cellId);
    },
    [commitDoc],
  );

  const handleInsertRelative = useCallback(
    (index: number, position: 'above' | 'below', cellType: NotebookCellType) => {
      handleInsertCell(position === 'above' ? index : index + 1, cellType);
    },
    [handleInsertCell],
  );

  const handleChangeSource = useCallback(
    (index: number, nextSource: string) => {
      const cur = pendingDocRef.current ?? docRef.current;
      if (!cur || committedRef.current.readOnly) return;
      const next = updateCellSource(cur, index, nextSource);
      if (next === cur) return;
      pendingDocRef.current = next;
      pendingPathRef.current = committedRef.current.path;
      docRef.current = next;
      if (serializeTimerRef.current !== null) {
        window.clearTimeout(serializeTimerRef.current);
      }
      serializeTimerRef.current = window.setTimeout(() => {
        serializeTimerRef.current = null;
        flushPendingDoc();
      }, SOURCE_SERIALIZE_DEBOUNCE_MS);
    },
    [flushPendingDoc],
  );

  const handleMoveCell = useCallback(
    (fromIndex: number, toIndex: number) => {
      const cur = docRef.current;
      if (!cur || effectiveReadOnlyRef.current) return;
      const next = moveCell(cur, fromIndex, toIndex);
      if (next !== cur) commitDoc(next);
    },
    [commitDoc],
  );

  const handleConvertType = useCallback(
    (index: number, nextType: NotebookCellType) => {
      const cur = docRef.current;
      if (!cur || effectiveReadOnlyRef.current) return;
      const next = convertCellType(cur, index, nextType);
      if (next !== cur) commitDoc(next);
    },
    [commitDoc],
  );

  const handleToggleCollapse = useCallback(
    (index: number, target: 'input' | 'output', collapsed: boolean) => {
      const cur = docRef.current;
      if (!cur || effectiveReadOnlyRef.current) return;
      const next = updateCellMetaCollapsed(cur, index, target, collapsed);
      commitDoc(next);
    },
    [commitDoc],
  );

  const handleClearCellOutput = useCallback(
    (index: number) => {
      const cur = docRef.current;
      if (!cur || effectiveReadOnlyRef.current) return;
      const next = clearCellOutputs(cur, index);
      if (next !== cur) commitDoc(next);
    },
    [commitDoc],
  );

  const handleDuplicateCell = useCallback(
    (index: number) => {
      const cur = docRef.current;
      if (!cur || effectiveReadOnlyRef.current) return;
      const res = duplicateCell(cur, index);
      if (!res) return;
      commitDoc(res.doc);
      setSelectedCellId(res.cellId);
    },
    [commitDoc],
  );

  const handleDeleteCell = useCallback(
    (index: number) => {
      const cur = docRef.current;
      if (!cur || effectiveReadOnlyRef.current) return;
      const deletedId = cur.cells[index]?.id;
      const next = deleteCell(cur, index);
      commitDoc(next);
      if (editingCellIdRef.current === deletedId) setEditingCellId(null);
      if (selectedCellIdRef.current === deletedId) {
        const fallback = next.cells[Math.min(index, next.cells.length - 1)]?.id ?? null;
        setSelectedCellId(fallback);
      }
    },
    [commitDoc],
  );

  const handleFinishEdit = useCallback(
    (advanceNext: boolean) => {
      flushPendingDoc();
      const cur = docRef.current;
      const activeId = editingCellIdRef.current;
      if (!cur) {
        setEditingCellId(null);
        window.requestAnimationFrame(() => {
          rootRef.current?.focus({ preventScroll: true });
        });
        return;
      }
      const curIdx = activeId ? cur.cells.findIndex((c) => c.id === activeId) : -1;
      let targetIdx = curIdx;
      setEditingCellId(null);
      if (advanceNext && curIdx >= 0 && curIdx + 1 < cur.cells.length) {
        targetIdx = curIdx + 1;
        const nextCell = cur.cells[targetIdx];
        setSelectedCellId(nextCell.id);
      }
      window.requestAnimationFrame(() => {
        if (targetIdx >= 0) {
          const el = scrollerRef.current?.querySelector<HTMLElement>(
            `[data-nb-cell-index="${targetIdx}"]`,
          );
          if (el) {
            if (advanceNext) el.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
            el.focus({ preventScroll: true });
            return;
          }
        }
        rootRef.current?.focus({ preventScroll: true });
      });
    },
    [flushPendingDoc],
  );

  const handleClearAllOutputs = async () => {
    const cur = docRef.current;
    if (!cur || effectiveReadOnly) return;
    const confirmed = await askConfirm({
      title: t('clearAllOutputsTitle'),
      message: t('clearAllOutputsMessage'),
      okText: t('clearOutputsConfirm'),
      danger: true,
    });
    if (!confirmed) return;
    const latest = docRef.current;
    if (!latest) return;
    const next = clearAllOutputs(latest);
    if (next !== latest) commitDoc(next);
  };

  const handleExportMd = () => {
    flushPendingDoc();
    if (onExportMarkdown) {
      onExportMarkdown();
      return;
    }
    const cur = docRef.current;
    if (!cur) return;
    const stem = basename(displayPath || path).replace(/\.ipynb$/i, '') || 'notebook';
    const md = notebookToMarkdown(cur, stem);
    void downloadText(`${stem}.md`, md, 'text/markdown').catch((e) => {
      toast(e instanceof Error ? e.message : String(e), 'error');
    });
  };

  const handleLoadFullRaw = async () => {
    if (!onLoadFullRaw || loadingFullRaw) return;
    const hadPending = Boolean(pendingDocRef.current);
    flushPendingDoc();
    if (dirty || hadPending) {
      const ok = await askConfirm({
        title: t('unsavedLoadFullTitle'),
        message: t('unsavedLoadFullMessage'),
        okText: t('unsavedLoadFullOk'),
        danger: true,
      });
      if (!ok) return;
    }
    const reqId = ++fullRawReqRef.current;
    const reqPath = path;
    setLoadingFullRaw(true);
    try {
      const loaded = await onLoadFullRaw();
      if (fullRawReqRef.current !== reqId || prevPathRef.current !== reqPath) return;
      if (loaded !== null) {
        setFullRaw(loaded);
        setRawDraft(loaded);
        setRawJsonError(null);
      } else {
        toast(t('loadFullRawFailed'), 'error');
      }
    } catch (e) {
      if (fullRawReqRef.current !== reqId || prevPathRef.current !== reqPath) return;
      toast(trErr(e) || t('loadFullRawFailed'), 'error');
    } finally {
      if (fullRawReqRef.current === reqId && prevPathRef.current === reqPath) {
        setLoadingFullRaw(false);
      }
    }
  };

  const rawSkinnyLocked = isSkinny && fullRaw === null;
  const displayedRawText = rawSkinnyLocked ? raw : rawDraft ?? fullRaw ?? raw;

  const handleRawJsonChange = (nextText: string) => {
    if (rawSkinnyLocked || effectiveReadOnly) return;
    setRawDraft(nextText);
    const check = parseNotebook(nextText);
    if (check.error || !check.doc) {
      setRawJsonError(check.error ?? t('invalidNotebookJson'));
      return;
    }
    setRawJsonError(null);
    const sig = buildNotebookStructuralSignature(check.doc);
    lastSavedRef.current = { path: committedRef.current.path, raw: nextText, doc: check.doc, sig };
    lastRawEditRef.current = nextText;
    lastRawEditSigRef.current = sig;
    if (fullRaw !== null) setFullRaw(nextText);
    onChange?.(nextText);
  };

  const handleCopyRawJson = async () => {
    if (rawSkinnyLocked) return;
    const ok = await writeClipboard(displayedRawText);
    if (ok) {
      setRawCopied(true);
      setTimeout(() => setRawCopied(false), 1500);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  // Keyboard shortcuts scoped to `.nb-root`
  const onRootKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (e.defaultPrevented) return;
    if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === 's') {
      if (onSave) {
        e.preventDefault();
        e.stopPropagation();
        handleSave();
      }
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'f') {
      if (viewMode === 'notebook') {
        e.preventDefault();
        setFindOpen(true);
        window.requestAnimationFrame(() => findInputRef.current?.focus());
      }
      return;
    }
    const target = e.target as HTMLElement | null;
    if (
      target &&
      (target.tagName === 'INPUT' ||
        target.tagName === 'TEXTAREA' ||
        target.isContentEditable ||
        target.closest('.cm-editor'))
    ) {
      return;
    }
    if (viewMode !== 'notebook' || !doc || editingCellId) return;

    const curIdx = selectedCellId ? doc.cells.findIndex((c) => c.id === selectedCellId) : -1;
    if (e.key === 'ArrowDown' && doc.cells.length > 0) {
      e.preventDefault();
      const nextIdx = Math.min(doc.cells.length - 1, curIdx + 1);
      setSelectedCellId(doc.cells[nextIdx].id);
      scrollerRef.current
        ?.querySelector<HTMLElement>(`[data-nb-cell-index="${nextIdx}"]`)
        ?.scrollIntoView({ block: 'nearest' });
    } else if (e.key === 'ArrowUp' && doc.cells.length > 0) {
      e.preventDefault();
      const nextIdx = Math.max(0, curIdx <= 0 ? 0 : curIdx - 1);
      setSelectedCellId(doc.cells[nextIdx].id);
      scrollerRef.current
        ?.querySelector<HTMLElement>(`[data-nb-cell-index="${nextIdx}"]`)
        ?.scrollIntoView({ block: 'nearest' });
    } else if (e.key === 'Enter' && curIdx >= 0 && !effectiveReadOnly) {
      e.preventDefault();
      setEditingCellId(doc.cells[curIdx].id);
    } else if (e.key === 'Escape') {
      if (findOpen) setFindOpen(false);
      else setSelectedCellId(null);
    }
  };

  const language = doc ? getNotebookLanguage(doc) : 'python';
  const kernelName = doc ? getNotebookKernelDisplayName(doc) : '';
  const nbformatVer = doc ? `${doc.nbformat}.${doc.nbformat_minor}` : '4.5';
  const totalOutputs = useMemo(() => {
    if (!doc) return 0;
    let count = 0;
    for (const c of doc.cells) {
      if (c.outputs) count += c.outputs.length;
    }
    return count;
  }, [doc]);

  const outlineNav = useMemo(
    () =>
      doc
        ? buildOutlineNavEntries(doc)
        : { entries: [], codeCount: 0, markdownCount: 0, errorCount: 0, firstErrorCellIndex: null },
    [doc],
  );

  const selectedCellIndex = useMemo(() => {
    if (!doc || !selectedCellId) return -1;
    return doc.cells.findIndex((c) => c.id === selectedCellId);
  }, [doc, selectedCellId]);

  const scrollToCell = useCallback(
    (idx: number) => {
      const cur = docRef.current;
      if (!cur || idx < 0 || idx >= cur.cells.length) return;
      setViewMode('notebook');
      setSelectedCellId(cur.cells[idx].id);
      setJumpFlashIndex(idx);
      window.requestAnimationFrame(() => {
        const el = scrollerRef.current?.querySelector<HTMLElement>(`[data-nb-cell-index="${idx}"]`);
        el?.scrollIntoView({ block: 'start', behavior: 'smooth' });
      });
      if (jumpFlashTimerRef.current) window.clearTimeout(jumpFlashTimerRef.current);
      jumpFlashTimerRef.current = window.setTimeout(() => {
        jumpFlashTimerRef.current = null;
        setJumpFlashIndex(null);
      }, 1100);
    },
    [setViewMode],
  );

  const showPendingDiffView = Boolean(pendingRaw && diffTab === 'diff');
  const showOutlineRail = Boolean(doc && outlineOpen && !compact && viewMode === 'notebook' && !showPendingDiffView);

  return (
    <div
      ref={rootRef}
      tabIndex={-1}
      className={`nb-root ${compact ? 'is-compact' : ''} ${effectiveReadOnly ? 'is-readonly' : ''}`}
      onBlur={(e) => {
        if (!pendingDocRef.current) return;
        const nextTarget = e.relatedTarget as HTMLElement | null;
        if (nextTarget && e.currentTarget.contains(nextTarget) && nextTarget.closest('.cm-editor')) return;
        flushPendingDoc();
      }}
      onKeyDown={onRootKeyDown}
    >
      {/* Compact Pro IDE Sub-Toolbar (34px) */}
      <div className="nb-toolbar">
        <div className="nb-toolbar-left">
          {doc && viewMode === 'notebook' && !showPendingDiffView && !compact && (
            <>
              <button
                type="button"
                className={`nb-tb-outline-btn${outlineOpen ? ' is-active' : ''}`}
                aria-pressed={outlineOpen}
                title={t('outlineToggle')}
                onClick={() => setOutlineOpen((v) => !v)}
              >
                <Icon name="sidebar" size={13} />
                <span>{t('outlineToggle')}</span>
              </button>
              <span className="nb-tb-sep" aria-hidden="true" />
            </>
          )}
          {!effectiveReadOnly && viewMode === 'notebook' && !showPendingDiffView && doc && (
            <>
              <button
                type="button"
                className="nb-tb-btn"
                title={t('addCodeCell')}
                onClick={() => {
                  const idx = selectedCellId
                    ? doc.cells.findIndex((c) => c.id === selectedCellId)
                    : doc.cells.length - 1;
                  handleInsertCell(idx >= 0 ? idx + 1 : doc.cells.length, 'code');
                }}
              >
                <Icon name="plus" size={12} />
                <span>{t('codeShort')}</span>
              </button>
              <button
                type="button"
                className="nb-tb-btn"
                title={t('addMarkdownCell')}
                onClick={() => {
                  const idx = selectedCellId
                    ? doc.cells.findIndex((c) => c.id === selectedCellId)
                    : doc.cells.length - 1;
                  handleInsertCell(idx >= 0 ? idx + 1 : doc.cells.length, 'markdown');
                }}
              >
                <Icon name="plus" size={12} />
                <span>{t('markdownShort')}</span>
              </button>
            </>
          )}
          {doc?._convertedFromV3 && (
            <span className="nb-warn-pill" title={t('v3ReadOnlyHint')}>
              {t('v3Badge')}
            </span>
          )}
        </div>

        <div className="nb-toolbar-right">
          {doc && (
            <span className="nb-kernel-inline hide-mobile" title={t('kernelLabel')}>
              <span className="nb-kernel-dot" aria-hidden="true" />
              <span>{kernelName}</span>
            </span>
          )}
          {doc && viewMode === 'notebook' && !showPendingDiffView && (
            <>
              <button
                type="button"
                className={`nb-tb-icon ${findOpen ? 'is-active' : ''}`}
                title={t('findInNotebook')}
                aria-label={t('findInNotebook')}
                onClick={() => {
                  setFindOpen((v) => {
                    const next = !v;
                    if (next) window.requestAnimationFrame(() => findInputRef.current?.focus());
                    return next;
                  });
                }}
              >
                <Icon name="search" size={13} />
              </button>
              <button
                type="button"
                className={`nb-tb-icon ${globalCode.collapsed === true ? 'is-active' : ''}`}
                title={globalCode.collapsed === true ? t('expandAllCode') : t('collapseAllCode')}
                aria-label={globalCode.collapsed === true ? t('expandAllCode') : t('collapseAllCode')}
                onClick={() =>
                  setGlobalCode((s) => ({ gen: s.gen + 1, collapsed: s.collapsed === true ? false : true }))
                }
              >
                <Icon name={globalCode.collapsed === true ? 'unfold-all' : 'fold-all'} size={13} />
              </button>
              {totalOutputs > 0 && (
                <button
                  type="button"
                  className={`nb-tb-icon ${globalOutput.collapsed === true ? 'is-active' : ''}`}
                  title={globalOutput.collapsed === true ? t('expandAllOutputs') : t('collapseAllOutputs')}
                  aria-label={globalOutput.collapsed === true ? t('expandAllOutputs') : t('collapseAllOutputs')}
                  onClick={() =>
                    setGlobalOutput((s) => ({ gen: s.gen + 1, collapsed: s.collapsed === true ? false : true }))
                  }
                >
                  <Icon name="eye" size={13} />
                </button>
              )}
              {!effectiveReadOnly && totalOutputs > 0 && (
                <button
                  type="button"
                  className="nb-tb-icon"
                  title={t('clearAllOutputs')}
                  aria-label={t('clearAllOutputs')}
                  onClick={() => void handleClearAllOutputs()}
                >
                  <Icon name="trash" size={13} />
                </button>
              )}
            </>
          )}

          {doc && (
            <button
              type="button"
              className="nb-tb-icon"
              title={t('exportMarkdown')}
              aria-label={t('exportMarkdown')}
              onClick={handleExportMd}
            >
              <Icon name="download" size={13} />
            </button>
          )}

          {!hideModeToggle && (
            <div className="nb-mode-seg" role="group" aria-label={t('viewModeToggle')}>
              <button
                type="button"
                aria-pressed={viewMode === 'notebook'}
                onClick={() => setViewMode('notebook')}
              >
                {t('previewMode')}
              </button>
              <button
                type="button"
                aria-pressed={viewMode === 'raw'}
                onClick={() => setViewMode('raw')}
              >
                {t('rawJsonMode')}
              </button>
            </div>
          )}
        </div>
      </div>

      {/* Pending AI Proposal Banner (Cell-Level Structural Diff) */}
      {pendingRaw !== null && (
        <div className="nb-pending-bar">
          <div className="nb-pending-info">
            <Icon name="noteProposal" size={14} />
            <span className="nb-pending-summary">{pendingSummary || t('pendingAiProposal')}</span>
            {pendingDiff?.summary && (
              <span className="nb-pending-stats mono">
                {pendingDiff.summary.added > 0 && (
                  <span className="is-add">+{pendingDiff.summary.added}</span>
                )}
                {pendingDiff.summary.modified > 0 && (
                  <span className="is-mod">~{pendingDiff.summary.modified}</span>
                )}
                {pendingDiff.summary.removed > 0 && (
                  <span className="is-del">-{pendingDiff.summary.removed}</span>
                )}
                {pendingDiff.summary.metadataChanged && (
                  <span className="is-meta">{t('diffMetadataChanged')}</span>
                )}
              </span>
            )}
          </div>
          <div className="nb-pending-actions">
            <div className="nb-mode-seg">
              <button type="button" aria-pressed={diffTab === 'diff'} onClick={() => setDiffTab('diff')}>
                {t('diffReviewTab')}
              </button>
              <button type="button" aria-pressed={diffTab === 'current'} onClick={() => setDiffTab('current')}>
                {t('currentTab')}
              </button>
            </div>
            {onRejectPending && (
              <button type="button" className="btn xs" onClick={onRejectPending}>
                {t('rejectChanges')}
              </button>
            )}
            {onAcceptPending && (
              <button type="button" className="btn xs primary" onClick={onAcceptPending}>
                {t('acceptChanges')}
              </button>
            )}
          </div>
        </div>
      )}

      {/* Scoped Search Bar */}
      {findOpen && viewMode === 'notebook' && !showPendingDiffView && (
        <div className="nb-find-bar">
          <div className="nb-find-input-wrap">
            <Icon name="search" size={13} />
            <input
              ref={findInputRef}
              type="text"
              className="nb-find-input"
              value={findQuery}
              placeholder={t('findPlaceholder')}
              onChange={(e) => setFindQuery(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && searchMatches.length > 0) {
                  e.preventDefault();
                  setFindIdx((i) => i + (e.shiftKey ? -1 : 1));
                } else if (e.key === 'Escape') {
                  e.preventDefault();
                  setFindOpen(false);
                }
              }}
            />
          </div>
          <div className="nb-find-scopes" role="group" aria-label={t('searchScope')}>
            {(['all', 'source', 'output'] as const).map((sc) => (
              <button
                key={sc}
                type="button"
                aria-pressed={findScope === sc}
                onClick={() => setFindScope(sc)}
              >
                {sc === 'all' ? t('scopeAll') : sc === 'source' ? t('scopeSource') : t('scopeOutput')}
              </button>
            ))}
          </div>
          <span className="nb-find-count mono">
            {findQuery.trim()
              ? searchMatches.length > 0
                ? `${((findIdx % searchMatches.length) + searchMatches.length) % searchMatches.length + 1} / ${searchMatches.length}`
                : t('noMatches')
              : ''}
          </span>
          <button
            type="button"
            className="nb-tb-icon"
            disabled={searchMatches.length === 0}
            title={t('prevMatch')}
            aria-label={t('prevMatch')}
            onClick={() => setFindIdx((i) => i - 1)}
          >
            <Icon name="up" size={13} />
          </button>
          <button
            type="button"
            className="nb-tb-icon"
            disabled={searchMatches.length === 0}
            title={t('nextMatch')}
            aria-label={t('nextMatch')}
            onClick={() => setFindIdx((i) => i + 1)}
          >
            <Icon name="down" size={13} />
          </button>
          <button
            type="button"
            className="nb-tb-icon"
            title={t('closeSearch')}
            aria-label={t('closeSearch')}
            onClick={() => setFindOpen(false)}
          >
            <Icon name="x" size={13} />
          </button>
        </div>
      )}

      {/* Main Content Stage */}
      {showPendingDiffView ? (
        <div className="nb-scroll nb-diff-stage">
          {pendingDiff?.error ? (
            <div className="nb-error-banner">
              <Icon name="alert" size={15} />
              <span>{t('pendingDiffParseError', { error: pendingDiff.error })}</span>
            </div>
          ) : pendingDiff?.summary ? (
            <div className="nb-diff-list">
              {pendingDiff.summary.cells.filter((c) => c.kind !== 'unchanged').length === 0 &&
              !pendingDiff.summary.metadataChanged ? (
                <div className="nb-empty-state">{t('diffNoCellChanges')}</div>
              ) : (
                pendingDiff.summary.cells.map((cellDiff, i) => {
                  if (cellDiff.kind === 'unchanged' && !showUnchangedDiff) return null;
                  return <CellDiffCard key={`${cellDiff.cellId}-${cellDiff.kind}-${i}`} diff={cellDiff} />;
                })
              )}
              {pendingDiff.summary.unchanged > 0 && (
                <div className="nb-diff-unchanged-toggle">
                  <button
                    type="button"
                    className="nb-inline-link"
                    onClick={() => setShowUnchangedDiff((v) => !v)}
                  >
                    {showUnchangedDiff
                      ? t('hideUnchangedCells')
                      : t('showUnchangedCells', { count: pendingDiff.summary.unchanged })}
                  </button>
                </div>
              )}
            </div>
          ) : null}
        </div>
      ) : viewMode === 'raw' || !doc ? (
        <div className="nb-raw-stage">
          {!doc && parsed.error && (
            <div className="nb-error-banner">
              <Icon name="alert" size={15} />
              <span>{t('parseErrorBanner', { error: parsed.error })}</span>
            </div>
          )}

          {rawSkinnyLocked && (
            <div className="nb-skinny-banner">
              <div className="nb-skinny-text">
                <Icon name="shield" size={14} />
                <span>{t('skinnyRawNotice')}</span>
              </div>
              {onLoadFullRaw && (
                <button
                  type="button"
                  className="btn xs primary"
                  disabled={loadingFullRaw}
                  onClick={() => void handleLoadFullRaw()}
                >
                  {loadingFullRaw ? t('loadingFullRaw') : t('loadFullRawJson')}
                </button>
              )}
            </div>
          )}

          {rawJsonError && (
            <div className="nb-error-banner">
              <Icon name="alert" size={14} />
              <span>{t('rawJsonInvalid', { error: rawJsonError })}</span>
            </div>
          )}

          <div className="nb-raw-subbar">
            <span className="nb-raw-status">
              {rawSkinnyLocked
                ? t('skinnyReadOnlyBadge')
                : effectiveReadOnly
                  ? t('readOnlyBadge')
                  : t('editableJsonBadge')}
            </span>
            <button
              type="button"
              className="nb-mini-btn"
              disabled={rawSkinnyLocked}
              title={rawSkinnyLocked ? t('loadFullBeforeCopy') : t('copyRawJson')}
              onClick={() => void handleCopyRawJson()}
            >
              <Icon name={rawCopied ? 'check' : 'copy'} size={12} />
              <span>{rawCopied ? t('copied') : t('copyRawJson')}</span>
            </button>
          </div>

          <div className="nb-raw-editor-wrap">
            <RawJsonEditor
              key={`${path}:${rawSkinnyLocked ? 'skinny' : 'full'}`}
              value={displayedRawText}
              readOnly={rawSkinnyLocked || effectiveReadOnly}
              onChange={handleRawJsonChange}
              onSave={onSave}
            />
          </div>
        </div>
      ) : (
        <div className="nb-workspace">
          {/* Persistent Collapsible Left Outline / Cell Navigator Rail (Option C Pro IDE) */}
          {showOutlineRail && (
            <aside className="nb-outline" aria-label={t('outlineTitle')}>
              <div className="nb-outline-hd">
                <span>{`${t('outlineTitle')} · ${t('cellCount', { count: doc.cells.length })}`}</span>
                <span className="nb-outline-toc-tag">{t('outlineToc')}</span>
              </div>
              <div className="nb-outline-list">
                {outlineNav.entries.length === 0 ? (
                  <div className="nb-outline-empty">{t('outlineEmpty')}</div>
                ) : (
                  outlineNav.entries.map((entry) => {
                    const isSel = selectedCellId === entry.cellId;
                    return (
                      <button
                        key={`${entry.cellId}-${entry.cellIndex}`}
                        type="button"
                        className={`nb-outline-item is-${entry.kind}${isSel ? ' is-active' : ''}`}
                        style={{ paddingLeft: `${8 + Math.min(2, entry.indent) * 10}px` }}
                        title={entry.label}
                        onClick={() => scrollToCell(entry.cellIndex)}
                      >
                        {entry.kind === 'heading' ? (
                          <span className="nb-outline-h">{`H${entry.headingLevel ?? 1}`}</span>
                        ) : entry.kind === 'code' ? (
                          entry.icon === 'chart' ? (
                            <span className="nb-outline-ic is-chart">
                              <Icon name="chart" size={12} />
                            </span>
                          ) : entry.icon === 'list' ? (
                            <span className="nb-outline-ic is-table">
                              <Icon name="list" size={12} />
                            </span>
                          ) : (
                            <span className="nb-outline-idx mono">{entry.execBadge}</span>
                          )
                        ) : (
                          <span className="nb-outline-ic">
                            <Icon name="file" size={11} />
                          </span>
                        )}
                        <span
                          className={`nb-outline-lbl truncate${entry.kind === 'code' ? ' mono' : ''}`}
                        >
                          {entry.label}
                        </span>
                        {entry.hasError && <span className="nb-outline-err-dot" aria-hidden="true" />}
                      </button>
                    );
                  })
                )}
              </div>
              <div className="nb-outline-stats">
                <div className="nb-outline-stats-title">{t('outlineStatsTitle')}</div>
                <div className="nb-outline-stats-row">
                  {t('outlineStatsSummary', {
                    code: outlineNav.codeCount,
                    markdown: outlineNav.markdownCount,
                  })}
                </div>
                {outlineNav.errorCount > 0 && outlineNav.firstErrorCellIndex !== null && (
                  <button
                    type="button"
                    className="nb-outline-stats-err"
                    onClick={() => scrollToCell(outlineNav.firstErrorCellIndex!)}
                  >
                    {t('outlineStatsErrors', { count: outlineNav.errorCount })}
                  </button>
                )}
              </div>
            </aside>
          )}

          <div ref={scrollerRef} className="nb-scroll">
            {doc._convertedFromV3 && (
              <div className="nb-info-banner">
                <Icon name="alert" size={14} />
                <span>{t('v3ReadOnlyHint')}</span>
              </div>
            )}

            <div className="nb-cells">
              {doc.cells.length === 0 ? (
                <div className="nb-empty-state">
                  <p>{t('emptyNotebook')}</p>
                  {!effectiveReadOnly && (
                    <div className="nb-empty-actions">
                      <button
                        type="button"
                        className="btn small"
                        onClick={() => handleInsertCell(0, 'code')}
                      >
                        <Icon name="plus" size={13} />
                        <span>{t('addCodeCell')}</span>
                      </button>
                      <button
                        type="button"
                        className="btn small"
                        onClick={() => handleInsertCell(0, 'markdown')}
                      >
                        <Icon name="plus" size={13} />
                        <span>{t('addMarkdownCell')}</span>
                      </button>
                    </div>
                  )}
                </div>
              ) : (
                doc.cells.map((cell, index) => {
                  const trimmedFind = findOpen ? findQuery.trim() : '';
                  const sourceSearchQuery = trimmedFind && findScope !== 'output' ? trimmedFind : undefined;
                  const outputSearchQuery = trimmedFind && findScope !== 'source' ? trimmedFind : undefined;
                  return (
                    <NotebookCellView
                      key={cell.id}
                      cell={cell}
                      index={index}
                      totalCells={doc.cells.length}
                      language={language}
                      readOnly={effectiveReadOnly}
                      compact={compact}
                      isSelected={selectedCellId === cell.id}
                      isEditing={!effectiveReadOnly && editingCellId === cell.id}
                      isSearchActive={activeSearchMatch?.cellIndex === index}
                      isJumpHighlighted={jumpFlashIndex === index}
                      globalCode={globalCode}
                      globalOutput={globalOutput}
                      sourceSearchQuery={sourceSearchQuery}
                      outputSearchQuery={outputSearchQuery}
                      reloadGen={externalReloadGen}
                      resolvedCache={resolvedCacheRef.current}
                      onSelect={handleSelectCell}
                      onStartEdit={handleStartEditCell}
                      onFinishEdit={handleFinishEdit}
                      onChangeSource={handleChangeSource}
                      onInsertRelative={handleInsertRelative}
                      onMove={handleMoveCell}
                      onConvertType={handleConvertType}
                      onToggleCollapse={handleToggleCollapse}
                      onClearOutput={handleClearCellOutput}
                      onDuplicate={handleDuplicateCell}
                      onDelete={handleDeleteCell}
                      onLoadOutput={onLoadOutput}
                      onConflictReload={onConflictReload}
                      onResolveImage={onResolveImage}
                      onOpenNoteLink={onOpenNoteLink ? handleOpenNoteLink : undefined}
                      onOpenWikilink={onOpenWikilink ? handleOpenWikilink : undefined}
                      onOpenFileLink={onOpenFileLink ? handleOpenFileLink : undefined}
                      onQuoteCell={onQuoteCell ? handleQuoteCell : undefined}
                      onSave={onSave ? handleSave : undefined}
                    />
                  );
                })
              )}
            </div>

            {!effectiveReadOnly && doc.cells.length > 0 && (
              <div className="nb-add-footer">
                <button
                  type="button"
                  className="nb-add-footer-btn"
                  onClick={() => handleInsertCell(doc.cells.length, 'code')}
                >
                  <Icon name="plus" size={13} />
                  <span>{t('addCodeCell')}</span>
                </button>
                <button
                  type="button"
                  className="nb-add-footer-btn"
                  onClick={() => handleInsertCell(doc.cells.length, 'markdown')}
                >
                  <Icon name="plus" size={13} />
                  <span>{t('addMarkdownCell')}</span>
                </button>
              </div>
            )}
          </div>
        </div>
      )}

      {/* Pro IDE Bottom Status Bar (24px) */}
      {!hideStatusBar && doc && (
        <footer className="nb-ide-status mono hide-mobile">
          <div className="nb-ide-status-l">
            <span>{kernelName}</span>
            <span>{t('cellCount', { count: doc.cells.length })}</span>
            {selectedCellIndex >= 0 && (
              <span>
                {t('statusCellPos', { current: selectedCellIndex + 1, total: doc.cells.length })}
              </span>
            )}
            {outlineNav.errorCount > 0 && outlineNav.firstErrorCellIndex !== null && (
              <button
                type="button"
                className="nb-ide-status-err"
                onClick={() => scrollToCell(outlineNav.firstErrorCellIndex!)}
              >
                {t('outlineStatsErrors', { count: outlineNav.errorCount })}
              </button>
            )}
          </div>
          <div className="nb-ide-status-r">
            <span>{t('encodingUtf8')}</span>
            <span>{t('statusNbformat', { ver: nbformatVer })}</span>
            {backlinkCount !== undefined && onClickBacklinks && (
              <button
                type="button"
                className="nb-ide-status-btn"
                onClick={onClickBacklinks}
              >
                {tNotes('statusBacklinks', { count: backlinkCount })}
              </button>
            )}
          </div>
        </footer>
      )}
    </div>
  );
});
