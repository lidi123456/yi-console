// Markdown Note Editor supporting 3 modes: Live WYSIWYG (Tiptap/ProseMirror rich block editor via RichNoteEditor,
// body-only so raw YAML stays hidden), Source (CodeMirror 6 editing full raw file including YAML),
// and Read (clean prose preview).
// Includes selection bubble format+AI bar, `/` slash block insertion, inline AI Diff review hunks,
// clipboard image paste, Undo/Redo imperative handle, and jump-to-line navigation.

import { defaultKeymap, history, historyKeymap, indentWithTab, redo, redoDepth, undo, undoDepth } from '@codemirror/commands';
import { markdown, markdownLanguage } from '@codemirror/lang-markdown';
import { defaultHighlightStyle, syntaxHighlighting } from '@codemirror/language';
import { searchKeymap } from '@codemirror/search';
import { Compartment, EditorState } from '@codemirror/state';
import { EditorView, keymap } from '@codemirror/view';
import { Suspense, forwardRef, lazy, useEffect, useImperativeHandle, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../../i18n';
import { loadKatex } from '../../math';
import { renderDiagram } from '../../mermaid';
import {
  getNoteAssetRev,
  isExcalidrawAsset,
  loadNoteAssetUrl,
  notesCall,
  type NoteDetail,
  type NoteMeta,
  type PendingWrite,
} from '../../notes';
import { errorToast, toast } from '../../store';
import { isAppDark } from '../../theme';
import { renderDiagramMarkdown } from '../../util';
import { Icon } from '../Icon';
import type { WhiteboardSaveResult } from './ExcalidrawModal';
import { RichNoteEditor, type RichNoteEditorHandle } from './RichNoteEditor';
import { createLivePreviewExtension, refreshAssetsEffect, wrapSelection } from './livePreview';
import { computeNoteDiff, splitFrontmatter } from './noteDiff';

const ExcalidrawModal = lazy(() => {
  if (typeof window !== 'undefined') {
    (window as Window & { EXCALIDRAW_ASSET_PATH?: string }).EXCALIDRAW_ASSET_PATH = new URL(
      './excalidraw-assets/',
      window.location.href,
    ).href;
  }
  return import('./ExcalidrawModal');
});

const t = getT('notes');

export type NoteEditorMode = 'live' | 'source' | 'read';

const LARGE_FILE_THRESHOLD = 120 * 1024;

export interface NoteSelectionContext {
  text: string;
  fromLine: number;
  toLine: number;
}

export interface NoteEditorHandle {
  focusStart: () => void;
  undo: () => void;
  redo: () => void;
}

export interface NoteEditorProps {
  src?: string;
  detail: NoteDetail;
  mode: NoteEditorMode;
  allNotes: NoteMeta[];
  allTags: string[];
  jumpLine?: { line: number; seq: number } | null;
  pendingWrite?: PendingWrite | null;
  pendingProposedRaw?: string | null;
  onChangeRaw: (nextRaw: string) => void;
  onOpenWikilink: (target: string) => void;
  onToggleReadCheck: (line: number, checked: boolean) => void;
  onExtractSelection?: (selectedText: string, replaceWith: (replacement: string) => void) => void;
  onAskAiSelection?: (sel: NoteSelectionContext) => void;
  onAskAi?: () => void;
  onAcceptHunk?: (hunkId: string) => void;
  onRejectHunk?: (hunkId: string) => void;
  onHistoryChange?: (state: { canUndo: boolean; canRedo: boolean }) => void;
  whiteboardTrigger?: number;
}

function escapeHtml(s: string): string {
  return s
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

/** Replace `[[wikilink]]` outside fenced code blocks and inline code spans, with HTML escaping. */
function replaceWikilinksOutsideCode(md: string): string {
  const lines = md.split('\n');
  let inFence = false;
  let fenceChar = '`';
  let fenceLen = 0;

  const replaceInLine = (line: string): string => {
    let out = '';
    let i = 0;
    while (i < line.length) {
      if (line[i] === '`') {
        let n = 0;
        while (i + n < line.length && line[i + n] === '`') n++;
        let j = i + n;
        let end = -1;
        while (j < line.length) {
          if (line[j] === '`') {
            let m = 0;
            while (j + m < line.length && line[j + m] === '`') m++;
            if (m === n) {
              end = j + m;
              break;
            }
            j += m;
            continue;
          }
          j++;
        }
        if (end >= 0) {
          out += line.slice(i, end);
          i = end;
          continue;
        }
        out += line.slice(i, i + n);
        i += n;
        continue;
      }
      if (line[i] === '[' && line[i + 1] === '[' && (i === 0 || line[i - 1] !== '!')) {
        const close = line.indexOf(']]', i + 2);
        if (close > i + 2) {
          const inner = line.slice(i + 2, close);
          if (!inner.includes('[')) {
            const [left, alias] = inner.split('|');
            const target = (left ?? '').split('#')[0].trim();
            const label = (alias ?? left ?? target).trim();
            if (target) {
              out += `<a class="note-read-wikilink" data-wikilink="${escapeHtml(target)}">${escapeHtml(label)}</a>`;
              i = close + 2;
              continue;
            }
          }
        }
      }
      out += line[i];
      i++;
    }
    return out;
  };

  return lines
    .map((line) => {
      const trimmed = line.trimStart();
      const fm = /^(`{3,}|~{3,})/.exec(trimmed);
      if (fm) {
        const ch = fm[1][0];
        const len = fm[1].length;
        if (!inFence) {
          inFence = true;
          fenceChar = ch;
          fenceLen = len;
          return line;
        }
        if (ch === fenceChar && len >= fenceLen && trimmed.slice(len).trim() === '') {
          inFence = false;
          return line;
        }
      }
      return inFence ? line : replaceInLine(line);
    })
    .join('\n');
}

export const NoteEditor = forwardRef<NoteEditorHandle, NoteEditorProps>(function NoteEditor(
  {
    src,
    detail,
    mode,
    allNotes,
    allTags,
    jumpLine,
    pendingWrite,
    pendingProposedRaw,
    onChangeRaw,
    onOpenWikilink,
    onToggleReadCheck,
    onExtractSelection,
    onAskAiSelection,
    onAskAi,
    onAcceptHunk,
    onRejectHunk,
    onHistoryChange,
    whiteboardTrigger,
  },
  ref,
) {
  useLang();
  const hostRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const richRef = useRef<RichNoteEditorHandle>(null);
  const lpCompRef = useRef(new Compartment());
  const externalSyncRef = useRef(false);
  const lastEmittedRawRef = useRef<string | null>(null);

  const isLarge = detail.raw.length > LARGE_FILE_THRESHOLD;
  const effectiveMode: NoteEditorMode = mode === 'live' && isLarge ? 'source' : mode;
  // In WYSIWYG mode, strip only YAML frontmatter so PropertiesPanel owns metadata while body `# H1` stays transparent and editable;
  // Source mode edits the complete raw Markdown + YAML file.
  const bodyOnly = effectiveMode === 'live';

  const noteKey = `${src ?? ''}::${detail.meta.vaultId}::${detail.meta.path}`;
  const sessionKey = `${noteKey}::${effectiveMode}`;
  // Lock the hidden YAML frontmatter prefix while echoing self-emitted edits so typing `---` dividers
  // on a frontmatter-less note never mutates `prefixRef` mid-edit.
  const lockedSplitRef = useRef<{
    key: string;
    prefix: string;
    prefixLines: number;
    body: string;
  }>({ key: '', prefix: '', prefixLines: 0, body: '' });
  if (lockedSplitRef.current.key !== sessionKey) {
    lastEmittedRawRef.current = null;
    const fm = splitFrontmatter(detail.raw);
    lockedSplitRef.current = {
      key: sessionKey,
      prefix: fm.prefix,
      prefixLines: fm.prefixLines,
      body: fm.body,
    };
  } else if (
    effectiveMode === 'live' &&
    lastEmittedRawRef.current !== null &&
    detail.raw === lastEmittedRawRef.current
  ) {
    const lockedPrefix = lockedSplitRef.current.prefix;
    lockedSplitRef.current = {
      ...lockedSplitRef.current,
      body: detail.raw.startsWith(lockedPrefix) ? detail.raw.slice(lockedPrefix.length) : detail.raw,
    };
  } else {
    const fm = splitFrontmatter(detail.raw);
    lockedSplitRef.current = {
      ...lockedSplitRef.current,
      prefix: fm.prefix,
      prefixLines: fm.prefixLines,
      body: fm.body,
    };
  }
  const split = lockedSplitRef.current;
  const prefixRef = useRef(split.prefix);
  const prefixLinesRef = useRef(split.prefixLines);
  prefixRef.current = split.prefix;
  prefixLinesRef.current = split.prefixLines;

  const [selectionCtx, setSelectionCtx] = useState<NoteSelectionContext | null>(null);
  const [selectionRange, setSelectionRange] = useState<{ from: number; to: number } | null>(null);
  const [whiteboardReq, setWhiteboardReq] = useState<{
    editSrc?: string;
    insertRange?: { from: number; to: number };
  } | null>(null);
  const [assetRev, setAssetRev] = useState(() => getNoteAssetRev());
  const prevTriggerRef = useRef(whiteboardTrigger ?? 0);

  useEffect(() => {
    const next = whiteboardTrigger ?? 0;
    if (next > prevTriggerRef.current) {
      prevTriggerRef.current = next;
      const view = viewRef.current;
      const sel = view?.state.selection.main;
      setWhiteboardReq(sel ? { insertRange: { from: sel.from, to: sel.to } } : {});
    }
  }, [whiteboardTrigger]);

  const expectedDoc = bodyOnly ? split.body : detail.raw;

  const dataRef = useRef({
    src,
    vaultId: detail.meta.vaultId,
    notePath: detail.meta.path,
    allNotes,
    allTags,
    bodyOnly,
    onChangeRaw,
    onOpenWikilink,
    onAskAi,
    onHistoryChange,
  });
  dataRef.current = {
    src,
    vaultId: detail.meta.vaultId,
    notePath: detail.meta.path,
    allNotes,
    allTags,
    bodyOnly,
    onChangeRaw,
    onOpenWikilink,
    onAskAi,
    onHistoryChange,
  };

  useImperativeHandle(
    ref,
    () => ({
      focusStart() {
        if (effectiveMode === 'live') {
          richRef.current?.focusStart();
        } else if (viewRef.current) {
          viewRef.current.focus();
        }
      },
      undo() {
        if (effectiveMode === 'live') {
          richRef.current?.undo();
        } else if (viewRef.current) {
          undo(viewRef.current);
          viewRef.current.focus();
        }
      },
      redo() {
        if (effectiveMode === 'live') {
          richRef.current?.redo();
        } else if (viewRef.current) {
          redo(viewRef.current);
          viewRef.current.focus();
        }
      },
    }),
    [effectiveMode],
  );

  const handlePasteImage = (file: File, view: EditorView) => {
    const originSrc = dataRef.current.src;
    const originVault = dataRef.current.vaultId;
    const originPath = dataRef.current.notePath;
    const reader = new FileReader();
    reader.onload = async () => {
      const res = typeof reader.result === 'string' ? reader.result : '';
      const comma = res.indexOf(',');
      if (comma < 0) return;
      const b64 = res.slice(comma + 1);
      try {
        const up = await notesCall<{ relPath: string; markdown: string }>(
          'notes.uploadAsset',
          {
            vaultId: originVault,
            notePath: originPath,
            filename: file.name || 'pasted.png',
            dataBase64: b64,
            mimeType: file.type || 'image/png',
          },
          originSrc,
        );
        // Guard against note switches or editor unmount while upload was in flight
        if (
          viewRef.current !== view ||
          dataRef.current.src !== originSrc ||
          dataRef.current.vaultId !== originVault ||
          dataRef.current.notePath !== originPath
        ) {
          return;
        }
        const sel = view.state.selection.main;
        view.dispatch({ changes: { from: sel.from, to: sel.to, insert: `${up.markdown}\n` } });
        toast(t('imageUploaded'));
      } catch (e) {
        errorToast(e);
      }
    };
    reader.readAsDataURL(file);
  };

  // Mount / destroy CodeMirror 6 ONLY for Source mode (Live mode uses RichNoteEditor WYSIWYG)
  useEffect(() => {
    lastEmittedRawRef.current = null;
    if (effectiveMode !== 'source' || !hostRef.current) {
      viewRef.current?.destroy();
      viewRef.current = null;
      if (effectiveMode === 'read') {
        dataRef.current.onHistoryChange?.({ canUndo: false, canRedo: false });
      }
      return;
    }

    const cb = {
      src: () => dataRef.current.src,
      vaultId: () => dataRef.current.vaultId,
      notePath: () => dataRef.current.notePath,
      allNotes: () => dataRef.current.allNotes,
      allTags: () => dataRef.current.allTags,
      onOpenWikilink: (target: string) => dataRef.current.onOpenWikilink(target),
      onPasteImage: handlePasteImage,
      onAskAi: () => dataRef.current.onAskAi?.(),
      onOpenWhiteboard: (req: { editSrc?: string; insertRange?: { from: number; to: number } }) => {
        setWhiteboardReq(req);
      },
    };

    const state = EditorState.create({
      doc: expectedDoc,
      extensions: [
        history(),
        markdown({ base: markdownLanguage }),
        syntaxHighlighting(defaultHighlightStyle, { fallback: true }),
        EditorView.lineWrapping,
        keymap.of([indentWithTab, ...defaultKeymap, ...historyKeymap, ...searchKeymap]),
        lpCompRef.current.of(createLivePreviewExtension(cb, false, false)),
        EditorView.updateListener.of((u) => {
          if (u.docChanged && !externalSyncRef.current) {
            const docText = u.state.doc.toString();
            lastEmittedRawRef.current = docText;
            dataRef.current.onChangeRaw(docText);
          }
          if (u.docChanged || u.selectionSet) {
            dataRef.current.onHistoryChange?.({
              canUndo: undoDepth(u.state) > 0,
              canRedo: redoDepth(u.state) > 0,
            });
          }
          if (u.selectionSet || u.docChanged || u.focusChanged) {
            const sel = u.state.selection.main;
            if (u.view.hasFocus && !sel.empty && sel.to - sel.from >= 2) {
              const slice = u.state.doc.sliceString(sel.from, sel.to).trim();
              if (slice) {
                const fromLine = u.state.doc.lineAt(sel.from).number;
                const toLine = u.state.doc.lineAt(Math.max(sel.from, sel.to - 1)).number;
                setSelectionCtx({ text: slice, fromLine, toLine });
                setSelectionRange({ from: sel.from, to: sel.to });
                return;
              }
            }
            setSelectionCtx(null);
            setSelectionRange(null);
          }
        }),
      ],
    });

    const view = new EditorView({ state, parent: hostRef.current });
    viewRef.current = view;
    dataRef.current.onHistoryChange?.({ canUndo: false, canRedo: false });
    return () => {
      view.destroy();
      viewRef.current = null;
    };
    // Intentionally remount when switching note or switching between live / source / read
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [noteKey, effectiveMode]);

  // Sync external disk updates (PropertiesPanel, Obsidian, AI Direct Write, Undo, Diff Accept) into CM6 Source mode
  useEffect(() => {
    const view = viewRef.current;
    if (!view || effectiveMode !== 'source') return;
    // Skip re-sync when `detail.raw` matches the exact text this editor just emitted
    if (lastEmittedRawRef.current !== null && detail.raw === lastEmittedRawRef.current) return;
    lastEmittedRawRef.current = null;
    const cur = view.state.doc.toString();
    if (cur === expectedDoc) return;
    externalSyncRef.current = true;
    try {
      const sel = view.state.selection.main;
      const clamp = Math.min(sel.anchor, expectedDoc.length);
      view.dispatch({
        changes: { from: 0, to: cur.length, insert: expectedDoc },
        selection: { anchor: clamp },
      });
    } finally {
      externalSyncRef.current = false;
    }
  }, [detail.raw, expectedDoc, effectiveMode]);

  // Jump to line (from Outline / Backlinks)
  useEffect(() => {
    if (!jumpLine || effectiveMode === 'read') return;
    if (effectiveMode === 'live') {
      const bodyOutline = detail.outline.filter((h) => h.line > split.prefixLines);
      const idx = bodyOutline.findIndex((h) => h.line === jumpLine.line);
      if (idx >= 0) {
        richRef.current?.jumpToHeadingIndex(idx);
      } else {
        richRef.current?.focusStart();
      }
      return;
    }
    const view = viewRef.current;
    if (!view) return;
    const clamped = Math.max(1, Math.min(jumpLine.line, view.state.doc.lines));
    const line = view.state.doc.line(clamped);
    view.dispatch({
      selection: { anchor: line.from },
      effects: EditorView.scrollIntoView(line.from, { y: 'center' }),
    });
    view.focus();
  }, [jumpLine, effectiveMode, detail.outline, split.prefixLines]);

  // Inline AI diff hunks when a pending AI proposal exists for this note
  const diffSummary = useMemo(() => {
    const proposed = pendingProposedRaw ?? pendingWrite?.proposedRaw;
    if (!pendingWrite || !proposed) return null;
    return computeNoteDiff(detail.raw, proposed);
  }, [detail.raw, pendingWrite, pendingProposedRaw]);

  // Read-only HTML rendering (uses split.body so promoted leading # H1 is not duplicated; supports Mermaid + KaTeX math)
  const readRef = useRef<HTMLDivElement>(null);
  const readRendered = useMemo(() => {
    if (effectiveMode !== 'read') return { html: '', diagrams: [] as { source: string; closed: boolean }[], maths: [] as { tex: string; display: boolean }[], marker: '' };
    const withLinks = replaceWikilinksOutsideCode(split.body);
    return renderDiagramMarkdown(withLinks);
  }, [split.body, effectiveMode]);

  useEffect(() => {
    if (effectiveMode !== 'read' || !readRef.current) return;
    let alive = true;
    const root = readRef.current;
    root.querySelectorAll<HTMLElement>('.md-rimg').forEach((el) => {
      const srcAttr = el.dataset.src ?? '';
      if (!srcAttr || /^https?:\/\//i.test(srcAttr)) return;
      const isBoard = isExcalidrawAsset(srcAttr);
      if (isBoard) {
        el.classList.add('cm-lp-board-card');
        el.dataset.whiteboardSrc = srcAttr;
        el.title = t('whiteboardEditTitle');
      }
      void loadNoteAssetUrl(detail.meta.vaultId, srcAttr, detail.meta.path, src).then((url) => {
        if (!alive || !url) return;
        const img = document.createElement('img');
        img.src = url;
        img.className = isBoard ? 'cm-lp-img cm-lp-board-img' : 'cm-lp-img';
        if (isBoard) {
          const badge = document.createElement('span');
          badge.className = 'cm-lp-board-badge';
          badge.textContent = `✎ ${t('whiteboardEditBadge')}`;
          el.replaceChildren(img, badge);
        } else {
          el.replaceChildren(img);
        }
      });
    });
    if (readRendered.diagrams.length > 0) {
      root.querySelectorAll<HTMLElement>(`[data-diagram="${readRendered.marker}"]`).forEach((el) => {
        const idx = Number(el.dataset.index);
        const item = readRendered.diagrams[idx];
        if (!item) return;
        el.className = 'cm-lp-diagram';
        el.textContent = 'Mermaid…';
        void renderDiagram(item.source, isAppDark(), 'Inter, sans-serif', 13)
          .then((res) => {
            if (!alive || !res.svg) return;
            const blob = new Blob([res.svg], { type: 'image/svg+xml' });
            const url = URL.createObjectURL(blob);
            const img = document.createElement('img');
            img.src = url;
            img.alt = 'Mermaid diagram';
            img.className = 'cm-lp-diagram-img';
            img.onload = () => URL.revokeObjectURL(url);
            el.replaceChildren(img);
          })
          .catch(() => {
            if (alive) el.textContent = item.source;
          });
      });
    }
    if (readRendered.maths.length > 0) {
      void loadKatex()
        .then((katex) => {
          if (!alive) return;
          root.querySelectorAll<HTMLElement>(`[data-math="${readRendered.marker}"]`).forEach((el) => {
            const idx = Number(el.dataset.index);
            const item = readRendered.maths[idx];
            if (!item) return;
            el.innerHTML = katex.renderToString(item.tex, {
              displayMode: item.display,
              throwOnError: false,
              trust: false,
              maxSize: 10,
              maxExpand: 1000,
            });
          });
        })
        .catch(() => {});
    }
    return () => {
      alive = false;
    };
  }, [readRendered, effectiveMode, src, detail.meta.vaultId, detail.meta.path, assetRev]);

  const checkboxLines = useMemo(() => {
    const lines: number[] = [];
    const bodyLines = split.body.split(/\r?\n/);
    let inFence = false;
    for (let i = 0; i < bodyLines.length; i++) {
      if (/^\s*(`{3,}|~{3,})/.test(bodyLines[i])) {
        inFence = !inFence;
        continue;
      }
      if (!inFence && /^\s*(?:[-*+]|\d+[.)])\s+\[[ xX]\]/.test(bodyLines[i])) {
        lines.push(split.prefixLines + i + 1);
      }
    }
    return lines;
  }, [split.body, split.prefixLines]);

  const onReadClick = (e: React.MouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement;
    const wb = target.closest<HTMLElement>('[data-whiteboard-src]');
    if (wb?.dataset.whiteboardSrc) {
      e.preventDefault();
      setWhiteboardReq({ editSrc: wb.dataset.whiteboardSrc });
      return;
    }
    const wl = target.closest<HTMLElement>('[data-wikilink]');
    if (wl) {
      e.preventDefault();
      const dest = wl.dataset.wikilink;
      if (dest) onOpenWikilink(dest);
      return;
    }
    if (target instanceof HTMLInputElement && target.type === 'checkbox') {
      const boxes = Array.from(readRef.current?.querySelectorAll<HTMLInputElement>('input[type="checkbox"]') ?? []);
      const idx = boxes.indexOf(target);
      const lineNo = checkboxLines[idx];
      if (lineNo) onToggleReadCheck(lineNo, target.checked);
    }
  };

  const handleWhiteboardSaved = (res: WhiteboardSaveResult) => {
    const req = whiteboardReq;
    setWhiteboardReq(null);
    const nextRev = getNoteAssetRev();
    setAssetRev(nextRev);
    if (res.overwritten) {
      viewRef.current?.dispatch({ effects: refreshAssetsEffect.of(nextRev) });
      return;
    }
    if (effectiveMode === 'live' && richRef.current) {
      richRef.current.insertWhiteboard(res.relPath, t('whiteboardAlt'), req?.insertRange);
      return;
    }
    const view = viewRef.current;
    if (view) {
      const docLen = view.state.doc.length;
      const from = Math.min(req?.insertRange?.from ?? view.state.selection.main.from, docLen);
      const to = Math.min(req?.insertRange?.to ?? view.state.selection.main.to, docLen);
      const lineBefore = view.state.doc.lineAt(from);
      const needsLeadNl = from > lineBefore.from && lineBefore.text.slice(0, from - lineBefore.from).trim().length > 0;
      const insert = `${needsLeadNl ? '\n' : ''}${res.markdown}\n\n`;
      const nextAnchor = from + insert.length;
      view.dispatch({
        changes: { from, to, insert },
        selection: { anchor: nextAnchor },
        effects: [refreshAssetsEffect.of(nextRev), EditorView.scrollIntoView(nextAnchor, { y: 'center' })],
      });
    } else {
      const sep = detail.raw.endsWith('\n') ? '\n' : '\n\n';
      dataRef.current.onChangeRaw(`${detail.raw}${sep}${res.markdown}\n`);
    }
  };

  const applyInlineFormat = (before: string, after = before) => {
    const view = viewRef.current;
    if (!view) return;
    wrapSelection(view, before, after);
    view.focus();
  };

  return (
    <div className="note-editor-shell">
      {isLarge && mode === 'live' && (
        <div className="note-notice-bar">{t('largeFileNotice')}</div>
      )}

      {/* Inline AI Diff Review Hunks (Confirm Mode) */}
      {diffSummary && diffSummary.hunks.length > 0 && (
        <div className="note-diff-stack">
          {diffSummary.hunks.map((h) => (
            <div key={h.id} className="note-diff-hunk">
              <div className="note-diff-hunk-hd">
                <span>
                  {t('diffLineRange', { from: h.startLine, to: h.endLine })}
                  {pendingWrite?.summary ? ` · ${pendingWrite.summary}` : ''}
                </span>
                <div className="note-diff-hunk-acts">
                  {onRejectHunk && (
                    <button type="button" className="btn xs" onClick={() => onRejectHunk(h.id)}>
                      {t('reject')}
                    </button>
                  )}
                  {onAcceptHunk && (
                    <button type="button" className="btn xs note-btn-accept" onClick={() => onAcceptHunk(h.id)}>
                      <Icon name="check" size={11} /> {t('approve')}
                    </button>
                  )}
                </div>
              </div>
              <div className="note-diff-lines">
                {h.removed.map((ln, idx) => (
                  <div key={`r-${idx}`} className="note-diff-line del">
                    <span className="note-diff-sign">{'-'}</span>
                    <span>{ln || ' '}</span>
                  </div>
                ))}
                {h.added.map((ln, idx) => (
                  <div key={`a-${idx}`} className="note-diff-line add">
                    <span className="note-diff-sign">{'+'}</span>
                    <span>{ln || ' '}</span>
                  </div>
                ))}
              </div>
            </div>
          ))}
        </div>
      )}

      {/* Selection Bubble Format + AI Rewrite Bar (Source mode CM6; Live mode renders its own inside RichNoteEditor) */}
      {selectionCtx && selectionRange && effectiveMode === 'source' && (
        <div className="note-selection-bar">
          {onAskAiSelection && (
            <button
              type="button"
              className="nsb-btn nsb-ai"
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => {
                onAskAiSelection(selectionCtx);
                setSelectionCtx(null);
                setSelectionRange(null);
              }}
            >
              <Icon name="spark" size={12} />
              <span>{t('aiRewriteSelection')}</span>
            </button>
          )}
          <span className="nsb-sep" />
          <button
            type="button"
            className="nsb-btn"
            title={t('fmtBold')}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => applyInlineFormat('**')}
          >
            <strong>{'B'}</strong>
          </button>
          <button
            type="button"
            className="nsb-btn"
            title={t('fmtItalic')}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => applyInlineFormat('*')}
          >
            <em>{'I'}</em>
          </button>
          <button
            type="button"
            className="nsb-btn"
            title={t('fmtCode')}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => applyInlineFormat('`')}
          >
            <Icon name="code" size={13} />
          </button>
          <button
            type="button"
            className="nsb-btn"
            title={t('fmtWikilink')}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => applyInlineFormat('[[', ']]')}
          >
            <Icon name="link" size={12} />
          </button>
          {onExtractSelection && (
            <>
              <span className="nsb-sep" />
              <button
                type="button"
                className="nsb-btn"
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => {
                  const range = selectionRange;
                  const originView = viewRef.current;
                  const originSrc = dataRef.current.src;
                  const originVault = dataRef.current.vaultId;
                  const originPath = dataRef.current.notePath;
                  const expectedText = selectionCtx.text;
                  onExtractSelection(selectionCtx.text, (rep) => {
                    if (
                      !originView ||
                      viewRef.current !== originView ||
                      dataRef.current.src !== originSrc ||
                      dataRef.current.vaultId !== originVault ||
                      dataRef.current.notePath !== originPath
                    ) {
                      return;
                    }
                    if (
                      range.from < 0 ||
                      range.to > originView.state.doc.length ||
                      originView.state.doc.sliceString(range.from, range.to).trim() !== expectedText
                    ) {
                      return;
                    }
                    originView.dispatch({ changes: { from: range.from, to: range.to, insert: rep } });
                  });
                  setSelectionCtx(null);
                  setSelectionRange(null);
                }}
              >
                <span>{t('extractToNote')}</span>
              </button>
            </>
          )}
        </div>
      )}

      {effectiveMode === 'read' ? (
        <div
          ref={readRef}
          className="note-read-view md"
          onClick={onReadClick}
          dangerouslySetInnerHTML={{ __html: readRendered.html }}
        />
      ) : effectiveMode === 'live' ? (
        <RichNoteEditor
          key={sessionKey}
          ref={richRef}
          src={src}
          vaultId={detail.meta.vaultId}
          notePath={detail.meta.path}
          body={split.body}
          prefixLines={split.prefixLines}
          allNotes={allNotes}
          assetRev={assetRev}
          onChangeBody={(nextBody) => {
            const fullRaw = `${prefixRef.current}${nextBody}`;
            lastEmittedRawRef.current = fullRaw;
            dataRef.current.onChangeRaw(fullRaw);
          }}
          onOpenWikilink={(target) => dataRef.current.onOpenWikilink(target)}
          onOpenWhiteboard={(req) => setWhiteboardReq(req)}
          onAskAi={onAskAi}
          onAskAiSelection={onAskAiSelection}
          onExtractSelection={onExtractSelection}
          onHistoryChange={(st) => dataRef.current.onHistoryChange?.(st)}
        />
      ) : (
        <div
          ref={hostRef}
          className="note-cm-host mode-source"
        />
      )}

      {whiteboardReq && (
        <Suspense
          fallback={
            <div className="excalidraw-modal-bg">
              <div className="excalidraw-loading">{t('whiteboardLoading')}</div>
            </div>
          }
        >
          <ExcalidrawModal
            src={src}
            vaultId={detail.meta.vaultId}
            notePath={detail.meta.path}
            editSrc={whiteboardReq.editSrc}
            onSaved={handleWhiteboardSaved}
            onClose={() => setWhiteboardReq(null)}
          />
        </Suspense>
      )}
    </div>
  );
});
