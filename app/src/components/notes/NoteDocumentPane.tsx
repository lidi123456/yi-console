// Self-contained Note Document Pane used for both Primary and Dual Split-View editing.
// Owns per-pane loading, optimistic-etag debounced autosave, multi-line inline title,
// clickable breadcrumbs, Back/Forward navigation buttons, Find & Replace, inline AI diff hunks,
// floating TOC, upgraded PropertiesPanel, NoteEditor, inline bottom backlinks, and status bar.

import { Suspense, forwardRef, lazy, useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../../i18n';
import { isMacPlatform } from '../../keyboard';
import {
  loadNoteAssetUrl,
  notesCall,
  useNotesState,
  type NoteDetail,
  type NoteMeta,
  type PendingWrite,
  type TagCount,
} from '../../notes';
import { RPC_ERR, rpcErrorCode, rpcErrorDetail } from '../../rpcError';
import { errorToast, toast } from '../../store';
import { Icon } from '../Icon';
import { openImage } from '../Lightbox';
import { MOD } from '../Palette';
import type { NoteEditorHandle, NoteEditorMode, NoteSelectionContext } from './NoteEditor';
import type { NotebookViewHandle, NotebookViewMode } from '../notebook/NotebookView';
import { parseNotebook } from '../notebook/nbModel';
import type { CanvasViewMode } from '../canvas/CanvasView';
import type { HtmlArtifactMode } from './HtmlArtifactView';
import { NoteFindBar, type NoteFindBarHandle } from './NoteFindBar';
import { NoteFloatingToc } from './NoteFloatingToc';
import { PropertiesPanel } from './PropertiesPanel';
import { computeNoteDiff, mergeFrontmatterWithBody, splitFrontmatter } from './noteDiff';
import {
  buildVirtualDraftDetail,
  deriveDraftTabTitle,
  draftUntitledLabel,
  isDraftNotePath,
  patchDraftFromRaw,
  patchDraftProperties,
  stripDraftSaveExtension,
  toggleDraftCheckboxLine,
  type NoteDraft,
} from './noteDrafts';
import { EMPTY_FIND_STATE, type NoteFindQuery, type NoteFindState } from './noteSearch';
import { resolveNoteAnchorLine, type NoteJumpRequest } from './noteLinks';
import { computeNoteStats, planInlineNoteRename } from './noteWorkspace';

const NoteEditor = lazy(() => import('./NoteEditor').then((m) => ({ default: m.NoteEditor })));
const NotebookView = lazy(() => import('../notebook/NotebookView').then((m) => ({ default: m.NotebookView })));
const HtmlArtifactView = lazy(() => import('./HtmlArtifactView').then((m) => ({ default: m.HtmlArtifactView })));
const CanvasView = lazy(() => import('../canvas/CanvasView').then((m) => ({ default: m.CanvasView })));

const t = getT('notes');

const scrollTopByNote = new Map<string, number>();

export interface NoteDocumentPaneHandle {
  flushPendingSaveAsync: () => Promise<NoteDetail | null>;
  discardPendingSave: (match: (path: string) => boolean, target?: { vaultId?: string; src?: string }) => void;
  cancelPendingSave: (path?: string) => void;
  openFind: (expandReplace?: boolean) => void;
  closeFind: () => void;
  jumpToLine: (line: number) => void;
  jumpTo: (req: Omit<NoteJumpRequest, 'seq'>) => void;
  triggerWhiteboard: () => void;
  focusTitle: () => void;
  reload: (force?: boolean) => void;
  getDetail: () => NoteDetail | null;
}

export interface NoteDocumentPaneProps {
  paneId: 'primary' | 'secondary';
  isActivePane: boolean;
  isSplit: boolean;
  src: string;
  vaultId: string;
  vaultName: string;
  notePath: string | null;
  anchor?: string | null;
  anchorSeq?: number;
  pendingJump?: { path: string; req: NoteJumpRequest } | null;
  draft?: NoteDraft | null;
  savingDraft?: boolean;
  onUpdateDraft?: (draftId: string, updater: (cur: NoteDraft) => NoteDraft) => void;
  onSaveDraft?: (draftId: string) => void;
  version: number;
  editorMode: NoteEditorMode;
  htmlMode?: HtmlArtifactMode;
  onHtmlModeChange?: (mode: HtmlArtifactMode) => void;
  notebookMode?: NotebookViewMode;
  onNotebookModeChange?: (mode: NotebookViewMode) => void;
  canvasMode?: CanvasViewMode;
  onCanvasModeChange?: (mode: CanvasViewMode) => void;
  wideCanvas: boolean;
  narrow: boolean;
  showListToggle?: boolean;
  listOpen?: boolean;
  onToggleList?: () => void;
  onMobileBack?: () => void;
  canBack: boolean;
  canForward: boolean;
  onBack: () => void;
  onForward: () => void;
  hideFloatingToc?: boolean;
  allNotes: NoteMeta[];
  allTags: TagCount[];
  pendingWrite: PendingWrite | null;
  pendingProposedRaw: string | null;
  focusTitleSignal?: { path: string; seq: number } | null;
  onFocusPane: () => void;
  onDetailChange?: (detail: NoteDetail | null) => void;
  onOpenNote: (
    path: string,
    opts?: { newTab?: boolean; jumpLine?: number; jumpHeading?: string; jumpBlockId?: string },
  ) => void;
  onOpenWikilink: (target: string, opts?: { newTab?: boolean }) => void;
  onClickBreadcrumbVault: () => void;
  onClickBreadcrumbFolder: (folder: string) => void;
  onRenamedNote: (oldPath: string, nextNote: NoteDetail) => void;
  onExtractSelection: (selectedText: string, replaceWith: (rep: string) => void) => void;
  onAskAiSelection: (sel: NoteSelectionContext) => void;
  onAskAi: () => void;
  onAcceptAllPending: () => void;
  onRejectAllPending: () => void;
  onAcceptHunk: (hunkId: string) => void;
  onRejectHunk: (hunkId: string) => void;
  onOpenOverflowMenu: (e: React.MouseEvent, detail: NoteDetail) => void;
  onCloseSplit?: () => void;
  onSwapSplit?: () => void;
  onClickStatusBacklinks?: () => void;
  onClickStatusMode?: () => void;
  onNewNote?: () => void;
  onNewNotebook?: () => void;
  onNewHtml?: () => void;
  onNewCanvas?: () => void;
}

export const NoteDocumentPane = forwardRef<NoteDocumentPaneHandle, NoteDocumentPaneProps>(function NoteDocumentPane(
  {
    paneId,
    isActivePane,
    isSplit,
    src,
    vaultId,
    vaultName,
    notePath,
    anchor = null,
    anchorSeq = 0,
    pendingJump = null,
    draft = null,
    savingDraft = false,
    onUpdateDraft,
    onSaveDraft,
    version,
    editorMode,
    htmlMode,
    onHtmlModeChange,
    notebookMode,
    onNotebookModeChange,
    canvasMode,
    onCanvasModeChange,
    wideCanvas,
    narrow,
    showListToggle = false,
    listOpen = true,
    onToggleList,
    onMobileBack,
    canBack,
    canForward,
    onBack,
    onForward,
    hideFloatingToc = false,
    allNotes,
    allTags,
    pendingWrite,
    pendingProposedRaw,
    focusTitleSignal,
    onFocusPane,
    onDetailChange,
    onOpenNote,
    onOpenWikilink,
    onClickBreadcrumbVault,
    onClickBreadcrumbFolder,
    onRenamedNote,
    onExtractSelection,
    onAskAiSelection,
    onAskAi,
    onAcceptAllPending,
    onRejectAllPending,
    onAcceptHunk,
    onRejectHunk,
    onOpenOverflowMenu,
    onCloseSplit,
    onSwapSplit,
    onClickStatusBacklinks,
    onClickStatusMode,
    onNewNote,
    onNewNotebook,
    onNewHtml,
    onNewCanvas,
  },
  ref,
) {
  useLang();
  const [detail, setDetail] = useState<NoteDetail | null>(null);
  const [saveState, setSaveState] = useState<'idle' | 'saving' | 'saved' | 'conflict'>('idle');
  const [titleDraft, setTitleDraft] = useState('');
  const [editingCrumbTitle, setEditingCrumbTitle] = useState(false);
  const crumbInputRef = useRef<HTMLInputElement>(null);
  const crumbClosingRef = useRef<'commit' | 'cancel' | null>(null);
  const [historyState, setHistoryState] = useState<{ canUndo: boolean; canRedo: boolean }>({
    canUndo: false,
    canRedo: false,
  });
  const [whiteboardTrigger, setWhiteboardTrigger] = useState(0);
  const [jumpLine, setJumpLine] = useState<NoteJumpRequest | null>(null);
  const jumpSeqRef = useRef(0);
  const [nbJump, setNbJump] = useState<{ cellIndex: number; seq: number } | null>(null);
  const lastAppliedAnchorRef = useRef<string>('');
  const lastAppliedPendingJumpRef = useRef<string>('');
  const [footBacklinksOpen, setFootBacklinksOpen] = useState(true);
  const [footExpandedCtx, setFootExpandedCtx] = useState<Record<string, boolean>>({});
  const [findOpen, setFindOpen] = useState(false);
  const [findReplaceOpen, setFindReplaceOpen] = useState(false);
  const [findQuery, setFindQuery] = useState<NoteFindQuery>({
    search: '',
    replace: '',
    caseSensitive: false,
    wholeWord: false,
    regexp: false,
  });
  const [findState, setFindState] = useState<NoteFindState>(EMPTY_FIND_STATE);

  const docScrollRef = useRef<HTMLDivElement>(null);
  const titleRef = useRef<HTMLTextAreaElement>(null);
  const titleCancellingRef = useRef(false);
  const editorRef = useRef<NoteEditorHandle>(null);
  const notebookRef = useRef<NotebookViewHandle>(null);
  const findBarRef = useRef<NoteFindBarHandle>(null);

  const isDraft = Boolean(draft && notePath && draft.id === notePath);
  const virtualDraftDetail = useMemo(
    () => (isDraft && draft ? buildVirtualDraftDetail(draft) : null),
    [isDraft, draft],
  );
  const activeDetail = isDraft ? virtualDraftDetail : detail;
  const draftRef = useRef<NoteDraft | null>(draft);
  draftRef.current = isDraft ? draft : null;

  const detailRef = useRef<NoteDetail | null>(null);
  detailRef.current = activeDetail;
  const titleCommitRef = useRef(false);
  const saveTimerRef = useRef<number | null>(null);
  const draftRawRef = useRef<{ src: string; vaultId: string; path: string; raw: string; etag: string } | null>(null);
  const inFlightSaveRef = useRef<{ key: string; raw: string; promise: Promise<NoteDetail | null> } | null>(null);
  const loadSeqRef = useRef(0);
  const activeKeyRef = useRef<string>(`${src}::${vaultId}::${notePath ?? ''}`);
  activeKeyRef.current = `${src}::${vaultId}::${notePath ?? ''}`;
  const findOpenRef = useRef(findOpen);
  findOpenRef.current = findOpen;
  const findQueryRef = useRef(findQuery);
  findQueryRef.current = findQuery;
  const editorModeRef = useRef(editorMode);
  editorModeRef.current = editorMode;

  const isConflictError = (e: unknown) =>
    rpcErrorCode(e) === RPC_ERR.CONFLICT || rpcErrorDetail(e)?.key === 'notes.conflict';

  // Keep parent informed of the loaded detail (or virtual draft detail) for Right Dock sync
  useEffect(() => {
    onDetailChange?.(activeDetail);
  }, [activeDetail, onDetailChange]);

  // Auto-size multi-line title textarea height cleanly whenever draft changes
  const resizeTitleTextarea = useCallback(() => {
    const el = titleRef.current;
    if (!el) return;
    el.style.height = 'auto';
    el.style.height = `${Math.max(36, el.scrollHeight)}px`;
  }, []);

  useEffect(() => {
    resizeTitleTextarea();
  }, [titleDraft, wideCanvas, isSplit, resizeTitleTextarea]);

  const commitSave = useCallback(
    (
      path: string,
      raw: string,
      expectedEtag?: string,
      targetVaultId = vaultId,
      targetSrc = src,
    ): Promise<NoteDetail | null> => {
      const reqKey = `${targetSrc}::${targetVaultId}::${path}`;
      if (activeKeyRef.current === reqKey) setSaveState('saving');
      const promise = (async (): Promise<NoteDetail | null> => {
        try {
          const res = await notesCall<{ note: NoteDetail; undoId: string }>(
            'notes.save',
            { vaultId: targetVaultId, path, raw, expectedEtag },
            targetSrc,
          );
          const curDraft = draftRawRef.current;
          const sameDraft =
            curDraft && curDraft.src === targetSrc && curDraft.vaultId === targetVaultId && curDraft.path === path;
          if (sameDraft && curDraft.raw !== raw) {
            draftRawRef.current = { ...curDraft, etag: res.note.meta.etag };
            if (activeKeyRef.current === reqKey) {
              setDetail((prev) => (prev && prev.meta.path === path ? { ...res.note, raw: curDraft.raw } : prev));
            }
            if (!saveTimerRef.current) {
              saveTimerRef.current = window.setTimeout(() => {
                saveTimerRef.current = null;
                const next = draftRawRef.current;
                if (next) void commitSave(next.path, next.raw, next.etag, next.vaultId, next.src);
              }, 300);
            }
            return res.note;
          }
          if (sameDraft) draftRawRef.current = null;
          if (activeKeyRef.current === reqKey) {
            setDetail(res.note);
            setSaveState('saved');
          }
          return res.note;
        } catch (e: unknown) {
          if (isConflictError(e)) {
            if (activeKeyRef.current === reqKey) {
              setSaveState('conflict');
            } else {
              // Drop stale background draft to avoid retrying a conflicted save and surface the error
              const curDraft = draftRawRef.current;
              if (curDraft && `${curDraft.src}::${curDraft.vaultId}::${curDraft.path}` === reqKey) {
                draftRawRef.current = null;
              }
              errorToast(e);
            }
          } else {
            if (activeKeyRef.current === reqKey) setSaveState('idle');
            errorToast(e);
          }
          return null;
        }
      })();

      inFlightSaveRef.current = { key: reqKey, raw, promise };
      void promise.finally(() => {
        if (inFlightSaveRef.current?.promise === promise) {
          inFlightSaveRef.current = null;
        }
      });
      return promise;
    },
    [vaultId, src],
  );

  const clearDraftForNote = useCallback(
    (path: string, targetVaultId = vaultId, targetSrc = src) => {
      const cur = draftRawRef.current;
      if (cur && cur.src === targetSrc && cur.vaultId === targetVaultId && cur.path === path) {
        if (saveTimerRef.current) {
          window.clearTimeout(saveTimerRef.current);
          saveTimerRef.current = null;
        }
        draftRawRef.current = null;
      }
    },
    [vaultId, src],
  );

  const discardPendingSave = useCallback(
    (match: (path: string) => boolean, target?: { vaultId?: string; src?: string }) => {
      const cur = draftRawRef.current;
      if (!cur) return;
      if (target?.src !== undefined && cur.src !== target.src) return;
      if (target?.vaultId !== undefined && cur.vaultId !== target.vaultId) return;
      if (match(cur.path)) {
        if (saveTimerRef.current) {
          window.clearTimeout(saveTimerRef.current);
          saveTimerRef.current = null;
        }
        draftRawRef.current = null;
      }
    },
    [],
  );

  const flushPendingSaveAsync = useCallback(async (): Promise<NoteDetail | null> => {
    notebookRef.current?.flush();
    if (saveTimerRef.current) {
      window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = null;
    }
    const d = draftRawRef.current;
    if (!d) {
      return inFlightSaveRef.current ? inFlightSaveRef.current.promise : null;
    }
    const dKey = `${d.src}::${d.vaultId}::${d.path}`;
    while (inFlightSaveRef.current && inFlightSaveRef.current.key === dKey) {
      const curInFlight = inFlightSaveRef.current;
      const curDraft = draftRawRef.current;
      if (!curDraft || `${curDraft.src}::${curDraft.vaultId}::${curDraft.path}` !== dKey) {
        return curInFlight.promise;
      }
      if (curInFlight.raw === curDraft.raw) {
        return curInFlight.promise;
      }
      await curInFlight.promise;
      if (saveTimerRef.current) {
        window.clearTimeout(saveTimerRef.current);
        saveTimerRef.current = null;
      }
    }
    const latest = draftRawRef.current;
    if (!latest || `${latest.src}::${latest.vaultId}::${latest.path}` !== dKey) {
      return null;
    }
    return commitSave(latest.path, latest.raw, latest.etag, latest.vaultId, latest.src);
  }, [commitSave]);

  const cancelPendingSave = useCallback((targetPath?: string) => {
    const d = draftRawRef.current;
    if (targetPath && d && d.path !== targetPath) return;
    if (saveTimerRef.current) {
      window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = null;
    }
    draftRawRef.current = null;
  }, []);

  // Flush any pending draft once on unmount (target changes flush inside the target effect below)
  const flushPendingSaveRef = useRef(flushPendingSaveAsync);
  flushPendingSaveRef.current = flushPendingSaveAsync;
  useEffect(() => () => void flushPendingSaveRef.current(), []);

  const loadDetail = useCallback(
    async (targetPath: string | null, force = false) => {
      const seq = ++loadSeqRef.current;
      if (!targetPath || isDraftNotePath(targetPath)) {
        setDetail(null);
        setSaveState('idle');
        return;
      }
      const reqKey = `${src}::${vaultId}::${targetPath}`;
      try {
        const d = await notesCall<NoteDetail>(
          'notes.get',
          { vaultId, path: targetPath, includeUnlinkedMentions: false },
          src,
        );
        if (seq !== loadSeqRef.current || activeKeyRef.current !== reqKey) return;
        if (!force) {
          if (
            detailRef.current &&
            detailRef.current.meta.vaultId === vaultId &&
            detailRef.current.meta.path === targetPath &&
            notebookRef.current?.isDirty()
          ) {
            notebookRef.current.flush();
          }
          const curDraft = draftRawRef.current;
          if (curDraft && curDraft.src === src && curDraft.vaultId === vaultId && curDraft.path === targetPath) {
            if (d.meta.etag !== curDraft.etag) setSaveState('conflict');
            return;
          }
        }
        setDetail(d);
        setSaveState('saved');
      } catch {
        if (seq !== loadSeqRef.current || activeKeyRef.current !== reqKey) return;
        setDetail(null);
      }
    },
    [vaultId, src],
  );

  // Flush previous note's draft cleanly whenever (src, vaultId, notePath) changes
  const prevTargetKeyRef = useRef<string>(`${src}::${vaultId}::${notePath ?? ''}`);
  useEffect(() => {
    const nextKey = `${src}::${vaultId}::${notePath ?? ''}`;
    if (prevTargetKeyRef.current !== nextKey) {
      prevTargetKeyRef.current = nextKey;
      setEditingCrumbTitle(false);
      setJumpLine(null);
      setNbJump(null);
      void flushPendingSaveAsync();
    }
    void loadDetail(notePath);
  }, [src, vaultId, notePath, loadDetail, flushPendingSaveAsync]);

  // Reload active note on external vault change
  useEffect(() => {
    if (!notePath || isDraftNotePath(notePath)) return;
    const reqKey = `${src}::${vaultId}::${notePath}`;
    if (
      detailRef.current &&
      detailRef.current.meta.vaultId === vaultId &&
      detailRef.current.meta.path === notePath &&
      notebookRef.current?.isDirty()
    ) {
      notebookRef.current.flush();
    }
    if (
      draftRawRef.current &&
      draftRawRef.current.src === src &&
      draftRawRef.current.vaultId === vaultId &&
      draftRawRef.current.path === notePath
    ) {
      void notesCall<NoteDetail>(
        'notes.get',
        { vaultId, path: notePath, includeUnlinkedMentions: false },
        src,
      )
        .then((disk) => {
          if (activeKeyRef.current !== reqKey) return;
          const curDraft = draftRawRef.current;
          if (curDraft && curDraft.path === notePath && disk.meta.etag !== curDraft.etag) {
            setSaveState('conflict');
          }
        })
        .catch(() => {});
      return;
    }
    void loadDetail(notePath);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [version]);

  useEffect(() => {
    const next = activeDetail?.meta.title ?? '';
    setTitleDraft((cur) => (cur === next ? cur : next));
  }, [activeDetail?.meta.vaultId, activeDetail?.meta.path, activeDetail?.meta.title]);

  // Focus & select breadcrumb rename input reliably once mounted
  useEffect(() => {
    if (!editingCrumbTitle) return;
    crumbClosingRef.current = null;
    const el = crumbInputRef.current;
    if (el) {
      el.focus();
      el.select();
    }
  }, [editingCrumbTitle]);

  // Focus & select inline title right after instant create / draft creation
  const lastFocusSeqRef = useRef(0);
  useEffect(() => {
    if (!focusTitleSignal || !activeDetail) return;
    if (focusTitleSignal.seq === lastFocusSeqRef.current) return;
    if (focusTitleSignal.path !== activeDetail.meta.path) return;
    lastFocusSeqRef.current = focusTitleSignal.seq;
    const isIdeDoc =
      activeDetail.meta.docKind === 'notebook' ||
      activeDetail.meta.docKind === 'html' ||
      activeDetail.meta.docKind === 'canvas' ||
      /\.(?:ipynb|html?|canvas)$/i.test(activeDetail.meta.path);
    if (isIdeDoc) {
      setEditingCrumbTitle(true);
      return;
    }
    window.requestAnimationFrame(() => {
      const el = titleRef.current;
      if (el) {
        el.focus();
        el.select();
      }
    });
  }, [focusTitleSignal, activeDetail]);

  // Restore scroll position per pane+note
  useEffect(() => {
    if (!activeDetail) return;
    const key = `${paneId}::${src}::${activeDetail.meta.vaultId}::${activeDetail.meta.path}`;
    const savedTop = scrollTopByNote.get(key);
    if (typeof savedTop === 'number' && savedTop > 0) {
      window.requestAnimationFrame(() => {
        if (docScrollRef.current) docScrollRef.current.scrollTop = savedTop;
      });
    } else if (docScrollRef.current) {
      docScrollRef.current.scrollTop = 0;
    }
  }, [paneId, src, activeDetail?.meta.vaultId, activeDetail?.meta.path]);

  const openNoteFind = useCallback((expandReplace = false) => {
    const det = detailRef.current;
    if (!det) return;
    if (det.meta.docKind === 'notebook' || det.meta.path.toLowerCase().endsWith('.ipynb')) {
      if (!expandReplace) notebookRef.current?.openFind();
      return;
    }
    if (det.meta.docKind === 'canvas' || det.meta.path.toLowerCase().endsWith('.canvas')) {
      return;
    }
    const seed = editorRef.current?.getSelectedFindSeed() ?? '';
    const canReplace = editorModeRef.current !== 'read';
    const wantReplace = expandReplace && canReplace;
    if (seed) {
      setFindQuery((prev) => (prev.search === seed ? prev : { ...prev, search: seed }));
    }
    setFindOpen(true);
    if (wantReplace) setFindReplaceOpen(true);
    else if (!findOpenRef.current) setFindReplaceOpen(false);
    window.requestAnimationFrame(() => {
      if (wantReplace && (seed || findQueryRef.current.search)) {
        findBarRef.current?.focusReplace();
      } else {
        findBarRef.current?.focusSearch(true);
      }
    });
  }, []);

  const closeNoteFind = useCallback(() => {
    const det = detailRef.current;
    if (det && (det.meta.docKind === 'notebook' || det.meta.path.toLowerCase().endsWith('.ipynb'))) {
      notebookRef.current?.closeFind();
      return;
    }
    if (det && (det.meta.docKind === 'canvas' || det.meta.path.toLowerCase().endsWith('.canvas'))) {
      return;
    }
    setFindOpen(false);
    setFindReplaceOpen(false);
    editorRef.current?.setFindQuery(null, { jump: false });
    setFindState(EMPTY_FIND_STATE);
    editorRef.current?.focusEditor();
  }, []);

  const handleNotebookLoadOutput = useCallback(
    async (ref: { id: string; sha256?: string }) => {
      const cur = detailRef.current;
      if (!cur) return null;
      return notesCall<{ value: unknown; mime: string }>(
        'notes.notebookOutput',
        {
          vaultId: cur.meta.vaultId,
          path: cur.meta.path,
          refId: ref.id,
          expectedEtag: cur.meta.etag,
          expectedSha256: ref.sha256,
        },
        src,
      );
    },
    [src],
  );

  const handleNotebookSave = useCallback(() => {
    const curDraftObj = draftRef.current;
    if (curDraftObj && onSaveDraft) {
      notebookRef.current?.flush();
      onSaveDraft(curDraftObj.id);
      return;
    }
    void flushPendingSaveAsync();
  }, [flushPendingSaveAsync, onSaveDraft]);

  useEffect(() => {
    if (!findOpen || !activeDetail) return;
    const id = window.requestAnimationFrame(() => {
      const next = editorRef.current?.setFindQuery(findQueryRef.current, { jump: true });
      if (next) setFindState(next);
    });
    return () => window.cancelAnimationFrame(id);
  }, [
    findOpen,
    findQuery.search,
    findQuery.caseSensitive,
    findQuery.wholeWord,
    findQuery.regexp,
    editorMode,
    activeDetail?.meta.vaultId,
    activeDetail?.meta.path,
  ]);

  useImperativeHandle(
    ref,
    () => ({
      flushPendingSaveAsync,
      discardPendingSave,
      cancelPendingSave,
      openFind: openNoteFind,
      closeFind: closeNoteFind,
      jumpToLine(line: number) {
        const det = detailRef.current;
        const isNb = Boolean(det && (det.meta.docKind === 'notebook' || det.meta.path.toLowerCase().endsWith('.ipynb')));
        if (isNb) {
          setNbJump({ cellIndex: Math.max(0, line - 1), seq: ++jumpSeqRef.current });
        } else {
          setJumpLine({ line, seq: ++jumpSeqRef.current });
        }
      },
      jumpTo(req: Omit<NoteJumpRequest, 'seq'>) {
        const det = detailRef.current;
        const isNb = Boolean(det && (det.meta.docKind === 'notebook' || det.meta.path.toLowerCase().endsWith('.ipynb')));
        if (isNb && typeof req.line === 'number') {
          setNbJump({ cellIndex: Math.max(0, req.line - 1), seq: ++jumpSeqRef.current });
        } else {
          setJumpLine({ ...req, seq: ++jumpSeqRef.current });
        }
      },
      triggerWhiteboard() {
        setWhiteboardTrigger((n) => n + 1);
      },
      focusTitle() {
        const det = detailRef.current;
        const isIdeDoc = Boolean(
          det &&
            (det.meta.docKind === 'notebook' ||
              det.meta.docKind === 'html' ||
              det.meta.docKind === 'canvas' ||
              /\.(?:ipynb|html?|canvas)$/i.test(det.meta.path)),
        );
        if (isIdeDoc) {
          setEditingCrumbTitle(true);
          window.requestAnimationFrame(() => {
            crumbInputRef.current?.focus();
            crumbInputRef.current?.select();
          });
          return;
        }
        const el = titleRef.current;
        if (el) {
          el.focus();
          el.select();
        }
      },
      reload(force = false) {
        void loadDetail(notePath, force);
      },
      getDetail() {
        return detailRef.current;
      },
    }),
    [flushPendingSaveAsync, discardPendingSave, cancelPendingSave, openNoteFind, closeNoteFind, loadDetail, notePath],
  );

  const handleChangeRaw = useCallback(
    (nextRaw: string) => {
      const curDraftObj = draftRef.current;
      if (curDraftObj && onUpdateDraft) {
        const preserveFrontmatterBoundary = editorModeRef.current !== 'source';
        onUpdateDraft(curDraftObj.id, (cur) => patchDraftFromRaw(cur, nextRaw, { preserveFrontmatterBoundary }));
        return;
      }
      const curDetail = detailRef.current;
      if (!curDetail) return;
      const path = curDetail.meta.path;
      const vid = curDetail.meta.vaultId;
      const curDraft = draftRawRef.current;
      const etag =
        curDraft && curDraft.src === src && curDraft.vaultId === vid && curDraft.path === path
          ? curDraft.etag
          : curDetail.meta.etag;
      draftRawRef.current = { src, vaultId: vid, path, raw: nextRaw, etag };
      const isStructuredNonMd =
        curDetail.meta.docKind === 'notebook' ||
        curDetail.meta.docKind === 'canvas' ||
        path.toLowerCase().endsWith('.ipynb') ||
        path.toLowerCase().endsWith('.canvas');
      setDetail((prev) =>
        prev && prev.meta.path === path
          ? { ...prev, raw: nextRaw, body: isStructuredNonMd ? '' : splitFrontmatter(nextRaw).body }
          : prev,
      );
      setSaveState('saving');
      if (saveTimerRef.current) window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = window.setTimeout(() => {
        saveTimerRef.current = null;
        const cur = draftRawRef.current;
        if (cur) void commitSave(cur.path, cur.raw, cur.etag, cur.vaultId, cur.src);
      }, 480);
    },
    [src, commitSave, onUpdateDraft],
  );

  // Target-bound save router for debounced editors (`NotebookView`) so a late flush on switch or
  // unmount always writes to the original `(src, vaultId, path)` and never corrupts the next note.
  const handleChangeRawForTarget = useCallback(
    (target: { src: string; vaultId: string; path: string; etag: string }, nextRaw: string) => {
      if (isDraftNotePath(target.path)) {
        if (onUpdateDraft) {
          onUpdateDraft(target.path, (cur) => patchDraftFromRaw(cur, nextRaw, { preserveFrontmatterBoundary: false }));
        }
        return;
      }
      const targetKey = `${target.src}::${target.vaultId}::${target.path}`;
      const curDetail = detailRef.current;
      const matchesCurrent =
        Boolean(curDetail) &&
        activeKeyRef.current === targetKey &&
        curDetail!.meta.vaultId === target.vaultId &&
        curDetail!.meta.path === target.path;
      if (!matchesCurrent) {
        const prevDraft = draftRawRef.current;
        const matchesPrevDraft = Boolean(
          prevDraft &&
            prevDraft.src === target.src &&
            prevDraft.vaultId === target.vaultId &&
            prevDraft.path === target.path,
        );
        const etag = matchesPrevDraft ? prevDraft!.etag : target.etag;
        if (matchesPrevDraft) {
          if (saveTimerRef.current) {
            window.clearTimeout(saveTimerRef.current);
            saveTimerRef.current = null;
          }
          draftRawRef.current = null;
        }
        const inFlight = inFlightSaveRef.current;
        if (inFlight && inFlight.key === targetKey) {
          if (inFlight.raw !== nextRaw) {
            void inFlight.promise.then((saved) => {
              const nextEtag = saved?.meta.etag ?? etag;
              void commitSave(target.path, nextRaw, nextEtag, target.vaultId, target.src);
            });
          }
        } else {
          void commitSave(target.path, nextRaw, etag, target.vaultId, target.src);
        }
        return;
      }
      handleChangeRaw(nextRaw);
    },
    [commitSave, handleChangeRaw, onUpdateDraft],
  );

  const nbTargetVaultId = activeDetail?.meta.vaultId ?? '';
  const nbTargetPath = activeDetail?.meta.path ?? '';
  const nbTargetEtag = activeDetail?.meta.etag ?? '';
  const handleNotebookChange = useCallback(
    (nextRaw: string) => {
      if (!nbTargetVaultId || !nbTargetPath) return;
      handleChangeRawForTarget(
        {
          src,
          vaultId: nbTargetVaultId,
          path: nbTargetPath,
          etag: nbTargetEtag,
        },
        nextRaw,
      );
    },
    [handleChangeRawForTarget, src, nbTargetVaultId, nbTargetPath, nbTargetEtag],
  );

  const handlePatchProperties = async (patch: Record<string, unknown>) => {
    const curDraftObj = draftRef.current;
    if (curDraftObj && onUpdateDraft) {
      onUpdateDraft(curDraftObj.id, (cur) => patchDraftProperties(cur, patch));
      return;
    }
    if (!detail) return;
    if (saveTimerRef.current) {
      window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = null;
    }
    const targetPath = detail.meta.path;
    const targetVault = detail.meta.vaultId;
    const targetSrc = src;
    const reqKey = `${targetSrc}::${targetVault}::${targetPath}`;
    const curDraft = draftRawRef.current;
    const matchingDraft =
      curDraft && curDraft.src === targetSrc && curDraft.vaultId === targetVault && curDraft.path === targetPath
        ? curDraft
        : null;
    const sentRaw = matchingDraft?.raw;
    const oldFmPrefix = splitFrontmatter(sentRaw ?? detail.raw).prefix;
    const expectedEtag = matchingDraft?.etag ?? detail.meta.etag;
    setSaveState('saving');
    try {
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.save',
        {
          vaultId: targetVault,
          path: targetPath,
          raw: sentRaw,
          properties: patch,
          expectedEtag,
        },
        targetSrc,
      );
      const latestDraft = draftRawRef.current;
      const sameDraft =
        latestDraft &&
        latestDraft.src === targetSrc &&
        latestDraft.vaultId === targetVault &&
        latestDraft.path === targetPath;
      if (sameDraft && latestDraft.raw !== sentRaw) {
        const mergedRaw = mergeFrontmatterWithBody(res.note.raw, latestDraft.raw, oldFmPrefix);
        draftRawRef.current = { ...latestDraft, raw: mergedRaw, etag: res.note.meta.etag };
        if (activeKeyRef.current === reqKey) {
          setDetail((prev) => (prev && prev.meta.path === targetPath ? { ...res.note, raw: mergedRaw } : prev));
        }
        if (!saveTimerRef.current) {
          saveTimerRef.current = window.setTimeout(() => {
            saveTimerRef.current = null;
            const next = draftRawRef.current;
            if (next) void commitSave(next.path, next.raw, next.etag, next.vaultId, next.src);
          }, 300);
        }
        return;
      }
      if (sameDraft) draftRawRef.current = null;
      if (activeKeyRef.current === reqKey) {
        detailRef.current = res.note;
        setDetail(res.note);
        setSaveState('saved');
      }
    } catch (e: unknown) {
      if (isConflictError(e)) {
        if (activeKeyRef.current === reqKey) setSaveState('conflict');
      } else {
        if (activeKeyRef.current === reqKey) setSaveState('idle');
        errorToast(e);
      }
    }
  };

  const commitInlineTitle = async (overrideValue?: string) => {
    const rawTitleInput = overrideValue ?? titleDraft;
    const curDraftObj = draftRef.current;
    if (curDraftObj && onUpdateDraft) {
      const clean = rawTitleInput.replace(/\r?\n/g, ' ').trim();
      if (clean !== titleDraft) setTitleDraft(clean);
      if (clean !== curDraftObj.title) {
        onUpdateDraft(curDraftObj.id, (cur) =>
          cur.title === clean ? cur : { ...cur, title: clean, dirty: true, updatedAt: Date.now() },
        );
      }
      return;
    }
    const curDetail = detailRef.current;
    if (!curDetail || titleCommitRef.current) return;
    const curPath = curDetail.meta.path;
    const curVault = curDetail.meta.vaultId;
    const oldTitle = curDetail.meta.title;
    const curIsNotebook =
      curDetail.meta.docKind === 'notebook' || curPath.toLowerCase().endsWith('.ipynb');
    const curIsHtml =
      !curIsNotebook && (curDetail.meta.docKind === 'html' || /\.html?$/i.test(curPath));
    const curIsCanvas =
      !curIsNotebook && !curIsHtml && (curDetail.meta.docKind === 'canvas' || /\.canvas$/i.test(curPath));
    const curDocKind = curIsNotebook ? 'notebook' : curIsHtml ? 'html' : curIsCanvas ? 'canvas' : 'markdown';
    const plan = planInlineNoteRename({
      rawInput: rawTitleInput,
      curPath,
      curFolder: curDetail.meta.folder,
      curTitle: oldTitle,
      docKind: curDocKind,
      hasMarkdownFrontmatterTitle:
        !curIsHtml && !curIsNotebook && !curIsCanvas && typeof curDetail.properties.title === 'string',
    });
    if (plan.kind === 'noop') {
      setTitleDraft(oldTitle);
      return;
    }
    titleCommitRef.current = true;
    const startKey = `${src}::${curVault}::${curPath}`;
    try {
      if (plan.kind === 'patchPropertyTitle') {
        await handlePatchProperties({ title: plan.title });
        return;
      }
      if (curIsNotebook && notebookRef.current?.isDirty()) {
        notebookRef.current.flush();
      }
      const pendingDraft = draftRawRef.current;
      const hasPending =
        (pendingDraft &&
          pendingDraft.src === src &&
          pendingDraft.vaultId === curVault &&
          pendingDraft.path === curPath) ||
        inFlightSaveRef.current?.key === startKey;
      if (hasPending) {
        const flushed = await flushPendingSaveAsync();
        if (!flushed) {
          if (activeKeyRef.current === startKey) setTitleDraft(oldTitle);
          return;
        }
      }
      const res = await notesCall<{ note: NoteDetail; updatedLinks: number }>(
        'notes.rename',
        {
          vaultId: curVault,
          fromPath: curPath,
          toPath: plan.toPath,
          updateLinks: true,
          ...(plan.syncTitle ? { title: plan.syncTitle } : {}),
        },
        src,
      );
      clearDraftForNote(curPath, curVault, src);
      onRenamedNote(curPath, res.note);
      if (activeKeyRef.current === startKey) {
        detailRef.current = res.note;
        activeKeyRef.current = `${src}::${res.note.meta.vaultId}::${res.note.meta.path}`;
        setDetail(res.note);
        setTitleDraft(res.note.meta.title);
      }
      if (res.updatedLinks > 0) {
        toast(t('renamedNote', { count: res.updatedLinks }));
      }
    } catch (e) {
      if (activeKeyRef.current === startKey) setTitleDraft(oldTitle);
      errorToast(e);
    } finally {
      titleCommitRef.current = false;
    }
  };

  const scrollToHeadingIndex = (headingIndex: number) => {
    const scroller = docScrollRef.current;
    if (!scroller) return;
    const nodes = scroller.querySelectorAll<HTMLElement>(
      '.nw-prosemirror h1, .nw-prosemirror h2, .nw-prosemirror h3, .nw-prosemirror h4, .nw-prosemirror h5, .nw-prosemirror h6, .note-read-view h1, .note-read-view h2, .note-read-view h3, .note-read-view h4, .note-read-view h5, .note-read-view h6',
    );
    const el = nodes[headingIndex];
    if (!el) return;
    const sr = scroller.getBoundingClientRect();
    const er = el.getBoundingClientRect();
    const targetTop = Math.max(0, scroller.scrollTop + (er.top - sr.top) - 24);
    scroller.scrollTo({ top: targetTop, behavior: 'smooth' });
  };

  const isNotebook = Boolean(
    activeDetail && (activeDetail.meta.docKind === 'notebook' || activeDetail.meta.path.toLowerCase().endsWith('.ipynb')),
  );
  const isHtml = Boolean(
    !isNotebook && activeDetail && (activeDetail.meta.docKind === 'html' || /\.html?$/i.test(activeDetail.meta.path)),
  );
  const isCanvas = Boolean(
    !isNotebook &&
      !isHtml &&
      activeDetail &&
      (activeDetail.meta.docKind === 'canvas' || /\.canvas$/i.test(activeDetail.meta.path)),
  );

  // Apply deep-link anchors (heading text, L<N>, cell-N, or cell ID) once per target/seq
  useEffect(() => {
    const cleanAnchor = anchor?.trim().replace(/^#/, '').trim();
    if (!cleanAnchor || !activeDetail || isDraft) return;
    if (activeDetail.meta.vaultId !== vaultId || activeDetail.meta.path !== notePath) return;
    const key = `${activeDetail.meta.vaultId}::${activeDetail.meta.path}::${anchorSeq}::${cleanAnchor}`;
    if (lastAppliedAnchorRef.current === key) return;
    lastAppliedAnchorRef.current = key;
    if (isNotebook) {
      const parsed = parseNotebook(activeDetail.raw);
      if (!parsed.doc) return;
      const cells = parsed.doc.cells;
      let cellIndex = cells.findIndex((c) => c.id === cleanAnchor);
      if (cellIndex < 0) {
        const cm = /^cell-(\d+)$/i.exec(cleanAnchor);
        if (cm) cellIndex = Number(cm[1]);
      }
      if (cellIndex < 0) {
        const lm = /^(?:L|line-)(\d+)$/i.exec(cleanAnchor);
        if (lm) cellIndex = Math.max(0, Number(lm[1]) - 1);
      }
      if (cellIndex < 0) {
        const needle = cleanAnchor.toLowerCase().replace(/\s+/g, ' ');
        cellIndex = cells.findIndex(
          (c) =>
            c.cell_type === 'markdown' &&
            c.source
              .split('\n')
              .some((ln) => ln.replace(/^#{1,6}\s+/, '').trim().toLowerCase().replace(/\s+/g, ' ') === needle),
        );
      }
      if (cellIndex >= 0 && cellIndex < cells.length) {
        setNbJump({ cellIndex, seq: Date.now() });
      }
      return;
    }
    if (cleanAnchor.startsWith('^')) {
      const bid = cleanAnchor.slice(1).trim();
      if (bid) {
        const resolved = resolveNoteAnchorLine({ blockId: bid }, activeDetail.outline, activeDetail.blocks);
        setJumpLine({ blockId: bid, line: resolved ?? undefined, seq: ++jumpSeqRef.current });
      }
      return;
    }
    const lm = /^(?:L|line-)(\d+)$/i.exec(cleanAnchor);
    if (lm) {
      setJumpLine({ line: Math.max(1, Number(lm[1])), seq: ++jumpSeqRef.current });
      return;
    }
    const resolved = resolveNoteAnchorLine({ heading: cleanAnchor }, activeDetail.outline, activeDetail.blocks);
    if (resolved !== null) {
      setJumpLine({ heading: cleanAnchor, line: resolved, seq: ++jumpSeqRef.current });
    }
  }, [anchor, anchorSeq, activeDetail, isDraft, isNotebook]);

  // Apply queued cross-note line/heading/block jump once the target note finishes loading
  useEffect(() => {
    if (!pendingJump || !activeDetail || isDraft) return;
    if (activeDetail.meta.vaultId !== vaultId || activeDetail.meta.path !== pendingJump.path) return;
    const key = `${vaultId}::${pendingJump.path}::${pendingJump.req.seq}`;
    if (lastAppliedPendingJumpRef.current === key) return;
    const req = pendingJump.req;
    if (isNotebook && typeof req.line === 'number') {
      lastAppliedPendingJumpRef.current = key;
      setNbJump({ cellIndex: Math.max(0, req.line - 1), seq: ++jumpSeqRef.current });
      return;
    }
    const raf = window.requestAnimationFrame(() => {
      lastAppliedPendingJumpRef.current = key;
      setJumpLine({ ...req, seq: ++jumpSeqRef.current });
    });
    return () => window.cancelAnimationFrame(raf);
  }, [pendingJump, activeDetail, isDraft, vaultId, isNotebook]);

  const groupedFootBacklinks = useMemo(() => {
    const groups: Array<{ sourcePath: string; sourceTitle: string; hits: NoteDetail['backlinks'] }> = [];
    const byPath = new Map<string, { sourcePath: string; sourceTitle: string; hits: NoteDetail['backlinks'] }>();
    for (const bl of activeDetail?.backlinks ?? []) {
      let g = byPath.get(bl.sourcePath);
      if (!g) {
        g = { sourcePath: bl.sourcePath, sourceTitle: bl.sourceTitle, hits: [] };
        byPath.set(bl.sourcePath, g);
        groups.push(g);
      }
      g.hits.push(bl);
    }
    return groups;
  }, [activeDetail?.backlinks]);

  const activeDiffSummary = useMemo(() => {
    if (!activeDetail || !pendingWrite || !pendingProposedRaw || isNotebook || isHtml || isCanvas) return null;
    return computeNoteDiff(activeDetail.raw, pendingProposedRaw);
  }, [activeDetail, pendingWrite, pendingProposedRaw, isNotebook, isHtml, isCanvas]);

  const assetRev = useNotesState((s) => s.assetRev);
  const isBoardPending = Boolean(
    pendingWrite &&
      (pendingWrite.op === 'patch_board' || pendingWrite.op === 'create_board') &&
      pendingWrite.proposedAssetBase64,
  );
  const [pendingBeforeBoardUrl, setPendingBeforeBoardUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!isBoardPending || pendingWrite?.op !== 'patch_board' || !pendingWrite.assetRelPath) {
      setPendingBeforeBoardUrl(null);
      return;
    }
    let alive = true;
    void loadNoteAssetUrl(
      pendingWrite.vaultId,
      pendingWrite.assetRelPath,
      activeDetail && !isDraftNotePath(activeDetail.meta.path) ? activeDetail.meta.path : undefined,
      src,
    ).then((u) => {
      if (alive) setPendingBeforeBoardUrl(u);
    });
    return () => {
      alive = false;
    };
  }, [isBoardPending, pendingWrite?.pendingId, pendingWrite?.op, pendingWrite?.vaultId, pendingWrite?.assetRelPath, activeDetail?.meta.path, src, assetRev]);

  const docStats = useMemo(() => computeNoteStats(activeDetail?.body ?? ''), [activeDetail?.body]);
  const allTagNames = useMemo(() => allTags.map((x) => x.tag), [allTags]);
  const folderParts = useMemo(
    () => (activeDetail?.meta.folder ? activeDetail.meta.folder.split('/').filter(Boolean) : []),
    [activeDetail?.meta.folder],
  );
  const draftUntitledPrefix = draftUntitledLabel(draft?.docKind, {
    markdown: t('draftUntitledPrefix'),
    notebook: t('newNotebookTitle'),
    html: t('newHtmlTitle'),
    canvas: t('newCanvasTitle'),
  });
  const displayCrumbTitle = isDraft && draft ? deriveDraftTabTitle(draft, draftUntitledPrefix) : activeDetail?.meta.title ?? '';
  const draftDisplayPath =
    isDraft && draft
      ? (() => {
          const stem = stripDraftSaveExtension(displayCrumbTitle, draft.docKind) || displayCrumbTitle;
          const ext =
            draft.docKind === 'notebook'
              ? 'ipynb'
              : draft.docKind === 'html'
                ? 'html'
                : draft.docKind === 'canvas'
                  ? 'canvas'
                  : 'md';
          return `${draft.folder ? `${draft.folder}/` : ''}${stem}.${ext}`;
        })()
      : undefined;

  const isReadOnlyMode = editorMode === 'read';
  const modeLabel =
    editorMode === 'source' ? t('modeSource') : isReadOnlyMode ? t('modeRead') : t('modeLive');

  return (
    <div
      className={`note-doc-pane${isSplit ? ' is-split' : ''}${isSplit && isActivePane ? ' is-pane-active' : ''}${isNotebook || isHtml || isCanvas ? ' is-ide-doc' : ''}`}
      data-pane={paneId}
      onMouseDown={onFocusPane}
    >
      {!activeDetail ? (
        <>
          {(onMobileBack || (showListToggle && !narrow && !listOpen && onToggleList)) && (
            <div className="ne-empty-bar">
              {onMobileBack && (
                <button
                  type="button"
                  className="icon-btn notes-mobile-back"
                  onClick={onMobileBack}
                  title={t('back')}
                  aria-label={t('back')}
                >
                  <Icon name="back" size={15} />
                </button>
              )}
              {showListToggle && !narrow && !listOpen && onToggleList && (
                <button
                  type="button"
                  className="icon-btn ne-hist-btn ne-list-toggle"
                  onClick={onToggleList}
                  title={t('showList', { mod: MOD })}
                  aria-label={t('showList', { mod: MOD })}
                >
                  <Icon name="sidebar" size={14} />
                </button>
              )}
            </div>
          )}
          <div className="ne-empty">
            <Icon name="note" size={28} />
            <p>{t('selectNoteHint', { mod: MOD })}</p>
            {(onNewNote || onNewNotebook || onNewHtml || onNewCanvas) && (
              <div className="ne-empty-actions">
                {onNewNote && (
                  <button type="button" className="btn soft small" onClick={onNewNote}>
                    <Icon name="plus" size={13} /> {t('newNote')}
                  </button>
                )}
                {onNewNotebook && (
                  <button type="button" className="btn soft small" onClick={onNewNotebook}>
                    <Icon name="code" size={13} /> {t('docKindNotebook')}
                  </button>
                )}
                {onNewHtml && (
                  <button type="button" className="btn soft small" onClick={onNewHtml}>
                    <Icon name="globe" size={13} /> {t('docKindHtml')}
                  </button>
                )}
                {onNewCanvas && (
                  <button type="button" className="btn soft small" onClick={onNewCanvas}>
                    <Icon name="layers" size={13} /> {t('docKindCanvas')}
                  </button>
                )}
              </div>
            )}
          </div>
        </>
      ) : (
        <>
          {/* Pane Sub-Toolbar: Back/Forward + Clickable Breadcrumb + Save + Undo/Redo + Find + More */}
          <div className="ne-subbar">
            {onMobileBack && (
              <button
                type="button"
                className="icon-btn notes-mobile-back"
                onClick={onMobileBack}
                title={t('back')}
                aria-label={t('back')}
              >
                <Icon name="back" size={15} />
              </button>
            )}

            {showListToggle && !narrow && onToggleList && (
              <button
                type="button"
                className={`icon-btn ne-hist-btn ne-list-toggle${listOpen ? ' active' : ''}`}
                onClick={onToggleList}
                title={listOpen ? t('hideList', { mod: MOD }) : t('showList', { mod: MOD })}
                aria-label={listOpen ? t('hideList', { mod: MOD }) : t('showList', { mod: MOD })}
                aria-pressed={listOpen}
              >
                <Icon name="sidebar" size={14} />
              </button>
            )}

            <div className="ne-nav-arrows hide-mobile">
              <button
                type="button"
                className="icon-btn ne-hist-btn"
                disabled={!canBack}
                title={t('navBack', { key: isMacPlatform() ? '⌘[' : 'Alt+←' })}
                aria-label={t('navBack', { key: isMacPlatform() ? '⌘[' : 'Alt+←' })}
                onClick={onBack}
              >
                <Icon name="chevron-left" size={14} />
              </button>
              <button
                type="button"
                className="icon-btn ne-hist-btn"
                disabled={!canForward}
                title={t('navForward', { key: isMacPlatform() ? '⌘]' : 'Alt+→' })}
                aria-label={t('navForward', { key: isMacPlatform() ? '⌘]' : 'Alt+→' })}
                onClick={onForward}
              >
                <Icon name="chevron" size={14} />
              </button>
            </div>

            <nav className="ne-crumb truncate" aria-label={t('notes')}>
              {!isSplit && (
                <button type="button" className="ne-crumb-btn" onClick={onClickBreadcrumbVault}>
                  {vaultName}
                </button>
              )}
              {folderParts.map((seg, idx) => {
                const folderPath = folderParts.slice(0, idx + 1).join('/');
                return (
                  <span key={folderPath} className="ne-crumb-seg hide-mobile">
                    {(!isSplit || idx > 0) && <span className="ne-crumb-sep">/</span>}
                    <button
                      type="button"
                      className="ne-crumb-btn"
                      onClick={() => onClickBreadcrumbFolder(folderPath)}
                    >
                      {seg}
                    </button>
                  </span>
                );
              })}
              {(!isSplit || folderParts.length > 0) && <span className="ne-crumb-sep hide-mobile">/</span>}
              {(isNotebook || isHtml || isCanvas) && editingCrumbTitle ? (
                <input
                  ref={crumbInputRef}
                  type="text"
                  className="ne-crumb-input"
                  value={titleDraft}
                  placeholder={isDraft ? draftUntitledPrefix : t('titlePlaceholder')}
                  aria-label={t('titlePlaceholder')}
                  onChange={(e) => {
                    const nextVal = e.target.value;
                    setTitleDraft(nextVal);
                    if (isDraft && draft && onUpdateDraft) {
                      const clean = nextVal.replace(/\r?\n/g, ' ');
                      onUpdateDraft(draft.id, (cur) =>
                        cur.title === clean ? cur : { ...cur, title: clean, dirty: true, updatedAt: Date.now() },
                      );
                    }
                  }}
                  onBlur={(e) => {
                    if (crumbClosingRef.current) {
                      crumbClosingRef.current = null;
                      return;
                    }
                    setEditingCrumbTitle(false);
                    void commitInlineTitle(e.currentTarget.value);
                  }}
                  onKeyDown={(e) => {
                    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                    if (e.key === 'Enter') {
                      e.preventDefault();
                      crumbClosingRef.current = 'commit';
                      setEditingCrumbTitle(false);
                      void commitInlineTitle(e.currentTarget.value);
                    } else if (e.key === 'Escape') {
                      e.preventDefault();
                      crumbClosingRef.current = 'cancel';
                      if (!isDraft) setTitleDraft(activeDetail.meta.title);
                      setEditingCrumbTitle(false);
                    }
                  }}
                />
              ) : (
                <button
                  type="button"
                  className="ne-crumb-btn ne-crumb-cur truncate hide-mobile"
                  title={isDraft ? displayCrumbTitle : activeDetail.meta.path}
                  onClick={() => {
                    if (isNotebook || isHtml || isCanvas) {
                      crumbClosingRef.current = null;
                      if (!isDraft) setTitleDraft(activeDetail.meta.title);
                      setEditingCrumbTitle(true);
                      window.requestAnimationFrame(() => {
                        crumbInputRef.current?.focus();
                        crumbInputRef.current?.select();
                      });
                    } else if (!isReadOnlyMode) {
                      titleRef.current?.focus();
                      titleRef.current?.select();
                    }
                  }}
                >
                  {displayCrumbTitle}
                </button>
              )}
            </nav>

            <span className={`ne-save-dot hide-mobile ${isDraft ? 'draft' : saveState}`}>
              {isDraft ? t('draftUnsaved') : saveState === 'saving' ? t('saving') : saveState === 'saved' ? t('saved') : ''}
            </span>

            {isDraft && draft && (
              <button
                type="button"
                className="btn primary xs ne-subbar-save"
                disabled={savingDraft}
                title={`${t('draftSaveBtn')} (${MOD}+S)`}
                onClick={() => onSaveDraft?.(draft.id)}
              >
                <Icon name="check" size={11} />
                <span>{t('draftSaveBtn')}</span>
              </button>
            )}

            <div className="ne-hist-group">
              {!isNotebook && !isHtml && !isCanvas && !isReadOnlyMode && (
                <>
                  <button
                    type="button"
                    className="icon-btn ne-hist-btn"
                    disabled={!historyState.canUndo}
                    title={t('undoEdit', { mod: MOD })}
                    aria-label={t('undoEdit', { mod: MOD })}
                    onClick={() => editorRef.current?.undo()}
                  >
                    <Icon name="undo" size={14} />
                  </button>
                  <button
                    type="button"
                    className="icon-btn ne-hist-btn"
                    disabled={!historyState.canRedo}
                    title={t('redoEdit', { mod: MOD })}
                    aria-label={t('redoEdit', { mod: MOD })}
                    onClick={() => editorRef.current?.redo()}
                  >
                    <Icon name="redo" size={14} />
                  </button>
                </>
              )}
              {!isNotebook && !isHtml && !isCanvas && (
                <button
                  type="button"
                  className={`icon-btn ne-hist-btn ne-find-btn${findOpen ? ' active' : ''}`}
                  title={t('findInNote', { mod: MOD })}
                  aria-label={t('findInNote', { mod: MOD })}
                  aria-pressed={findOpen}
                  onClick={() => {
                    if (findOpen) closeNoteFind();
                    else openNoteFind(false);
                  }}
                >
                  <Icon name="search" size={14} />
                </button>
              )}
              {isSplit && paneId === 'secondary' && onSwapSplit && (
                <button
                  type="button"
                  className="icon-btn ne-hist-btn"
                  title={t('swapSplit')}
                  aria-label={t('swapSplit')}
                  onClick={onSwapSplit}
                >
                  <Icon name="swap" size={13} />
                </button>
              )}
              {isSplit && paneId === 'secondary' && onCloseSplit && (
                <button
                  type="button"
                  className="icon-btn ne-hist-btn"
                  title={t('closeSplit')}
                  aria-label={t('closeSplit')}
                  onClick={onCloseSplit}
                >
                  <Icon name="x" size={13} />
                </button>
              )}
              <button
                type="button"
                className="icon-btn ne-hist-btn"
                title={t('more')}
                aria-label={t('more')}
                onClick={(e) => onOpenOverflowMenu(e, activeDetail)}
              >
                <Icon name="more" size={15} />
              </button>
            </div>
          </div>

          {/* External Disk Conflict Banner */}
          {!isDraft && saveState === 'conflict' && (
            <div className="ne-conflict-bar">
              <span>{t('conflictBanner')}</span>
              <div className="ne-conflict-acts">
                <button
                  type="button"
                  className="btn soft xs"
                  onClick={() => {
                    if (saveTimerRef.current) {
                      window.clearTimeout(saveTimerRef.current);
                      saveTimerRef.current = null;
                    }
                    draftRawRef.current = null;
                    setSaveState('idle');
                    void loadDetail(activeDetail.meta.path, true);
                  }}
                >
                  {t('conflictReload')}
                </button>
                <button
                  type="button"
                  className="btn primary xs"
                  onClick={() => {
                    if (draftRawRef.current) {
                      const d = draftRawRef.current;
                      void commitSave(d.path, d.raw, undefined, d.vaultId, d.src);
                    }
                  }}
                >
                  {t('conflictKeepMine')}
                </button>
              </div>
            </div>
          )}

          {/* Top AI Visual Whiteboard Review Card (Confirm mode for patch_board / create_board) */}
          {isBoardPending && pendingWrite && pendingWrite.proposedAssetBase64 ? (
            <div className="ne-board-diff-bar">
              <div className="ne-board-diff-head">
                <span className="ne-diff-bar-title">
                  <Icon name="noteProposal" size={13} />
                  <span>{pendingWrite.summary || t('aiBoardProposalTitle')}</span>
                </span>
                {activeDiffSummary && (
                  <>
                    <span className="diff-add">{`+${activeDiffSummary.totalAdded}`}</span>
                    <span className="diff-del">{`-${activeDiffSummary.totalRemoved}`}</span>
                  </>
                )}
                <div className="ne-diff-bar-acts">
                  <button type="button" className="btn xs" onClick={onRejectAllPending}>
                    {t('aiDiffRejectAll')}
                  </button>
                  <button type="button" className="btn xs note-btn-accept" onClick={onAcceptAllPending}>
                    <Icon name="check" size={11} /> {t('aiDiffAcceptAll')}
                  </button>
                </div>
              </div>
              <div className={`ne-board-diff-grid${pendingWrite.op === 'create_board' ? ' is-single' : ''}`}>
                {pendingWrite.op === 'patch_board' && (
                  <div className="ne-board-diff-card">
                    <div className="ne-board-diff-label">{t('aiBoardBefore')}</div>
                    {pendingBeforeBoardUrl ? (
                      <img
                        className="ne-board-diff-img"
                        src={pendingBeforeBoardUrl}
                        alt={t('aiBoardBefore')}
                        onClick={() => openImage(pendingBeforeBoardUrl)}
                      />
                    ) : (
                      <div className="ne-board-diff-empty">…</div>
                    )}
                  </div>
                )}
                <div className="ne-board-diff-card is-after">
                  <div className="ne-board-diff-label">
                    {pendingWrite.op === 'create_board' ? t('aiBoardNewPreview') : t('aiBoardAfter')}
                  </div>
                  <img
                    className="ne-board-diff-img"
                    src={`data:image/png;base64,${pendingWrite.proposedAssetBase64}`}
                    alt={pendingWrite.op === 'create_board' ? t('aiBoardNewPreview') : t('aiBoardAfter')}
                    onClick={() => openImage(`data:image/png;base64,${pendingWrite.proposedAssetBase64}`)}
                  />
                </div>
              </div>
            </div>
          ) : pendingWrite && activeDiffSummary ? (
            <div className="ne-diff-bar">
              <span className="ne-diff-bar-title">
                <Icon name="noteProposal" size={13} />
                <span>{t('aiDiffProposalCount', { count: Math.max(1, activeDiffSummary.hunks.length) })}</span>
              </span>
              <span className="diff-add">{`+${activeDiffSummary.totalAdded}`}</span>
              <span className="diff-del">{`-${activeDiffSummary.totalRemoved}`}</span>
              <div className="ne-diff-bar-acts">
                <button type="button" className="btn xs" onClick={onRejectAllPending}>
                  {t('aiDiffRejectAll')}
                </button>
                <button type="button" className="btn xs note-btn-accept" onClick={onAcceptAllPending}>
                  <Icon name="check" size={11} /> {t('aiDiffAcceptAll')}
                </button>
              </div>
            </div>
          ) : (
            pendingWrite &&
            !pendingProposedRaw &&
            !isBoardPending && (
              <div className="ne-diff-bar">
                <span className="ne-diff-bar-title truncate">
                  <Icon name="trash" size={13} />
                  <span className="truncate">
                    {pendingWrite.summary || t('aiActivityDeleted', { title: activeDetail.meta.title })}
                  </span>
                </span>
                <div className="ne-diff-bar-acts">
                  <button type="button" className="btn xs" onClick={onRejectAllPending}>
                    {t('reject')}
                  </button>
                  <button type="button" className="btn xs note-btn-accept" onClick={onAcceptAllPending}>
                    <Icon name="check" size={11} /> {t('approve')}
                  </button>
                </div>
              </div>
            )
          )}

          {/* Unified Scrollable Document Canvas + Floating Find + Floating TOC */}
          {isNotebook ? (
            <div className="ne-body-wrap ne-notebook-wrap">
              <div className="ne-notebook-body">
                <Suspense fallback={null}>
                <NotebookView
                  ref={notebookRef}
                  key={`${activeDetail.meta.vaultId}::${activeDetail.meta.path}`}
                  raw={activeDetail.raw}
                  path={activeDetail.meta.path}
                  displayPath={draftDisplayPath}
                  compact={isSplit || narrow}
                  viewMode={notebookMode}
                  onViewModeChange={onNotebookModeChange}
                  hideModeToggle={notebookMode !== undefined}
                  backlinkCount={isDraft ? undefined : activeDetail.backlinks.length}
                  onClickBacklinks={isDraft ? undefined : onClickStatusBacklinks}
                  onChange={handleNotebookChange}
                  onSave={handleNotebookSave}
                  dirty={!isDraft && saveState === 'conflict'}
                  onLoadOutput={isDraft ? undefined : handleNotebookLoadOutput}
                  onLoadFullRaw={
                    isDraft
                      ? undefined
                      : async () => {
                          notebookRef.current?.flush();
                          const curDraft = draftRawRef.current;
                          if (
                            curDraft &&
                            curDraft.src === src &&
                            curDraft.vaultId === activeDetail.meta.vaultId &&
                            curDraft.path === activeDetail.meta.path
                          ) {
                            const flushed = await flushPendingSaveAsync();
                            const stillDirty = draftRawRef.current;
                            if (
                              !flushed &&
                              stillDirty &&
                              stillDirty.src === src &&
                              stillDirty.vaultId === activeDetail.meta.vaultId &&
                              stillDirty.path === activeDetail.meta.path
                            ) {
                              return null;
                            }
                          }
                          const full = await notesCall<NoteDetail>(
                            'notes.get',
                            { vaultId: activeDetail.meta.vaultId, path: activeDetail.meta.path, includeFullRaw: true },
                            src,
                          );
                          return full.raw;
                        }
                  }
                  onConflictReload={
                    isDraft
                      ? undefined
                      : () => {
                          const hasPendingNb = Boolean(notebookRef.current?.isDirty());
                          notebookRef.current?.flush();
                          const curDraft = draftRawRef.current;
                          if (
                            hasPendingNb ||
                            (curDraft &&
                              curDraft.src === src &&
                              curDraft.vaultId === activeDetail.meta.vaultId &&
                              curDraft.path === activeDetail.meta.path)
                          ) {
                            setSaveState('conflict');
                            return;
                          }
                          void loadDetail(activeDetail.meta.path, true);
                        }
                  }
                  onResolveImage={
                    isDraft
                      ? undefined
                      : (rel) => loadNoteAssetUrl(activeDetail.meta.vaultId, rel, activeDetail.meta.path, src)
                  }
                  onExportMarkdown={
                    isDraft
                      ? undefined
                      : async () => {
                          try {
                            await flushPendingSaveAsync();
                      const res = await notesCall<{ note: NoteDetail }>(
                              'notes.notebook.exportMarkdown',
                              { vaultId: activeDetail.meta.vaultId, path: activeDetail.meta.path },
                              src,
                            );
                            onOpenNote(res.note.meta.path, { newTab: true });
                          } catch (e) {
                            errorToast(e);
                          }
                        }
                  }
                  onOpenWikilink={(target) => onOpenWikilink(target)}
                  onQuoteCell={(cellIndex, text, cellType) =>
                    onAskAiSelection({
                      fromLine: cellIndex + 1,
                      toLine: cellIndex + 1,
                      text: `[Cell #${cellIndex + 1} (${cellType})]\n${text}`,
                    })
                  }
                  jumpCellIndex={nbJump?.cellIndex ?? null}
                  jumpSeq={nbJump?.seq ?? 0}
                  pendingRaw={isDraft ? null : pendingProposedRaw}
                  pendingSummary={isDraft ? undefined : pendingWrite?.summary}
                  onAcceptPending={onAcceptAllPending}
                  onRejectPending={onRejectAllPending}
                />
                </Suspense>
              </div>
            </div>
          ) : isHtml ? (
            <div className="ne-body-wrap ne-notebook-wrap ne-html-wrap">
              <div className="ne-notebook-body">
                <Suspense fallback={null}>
                <HtmlArtifactView
                  key={`${activeDetail.meta.vaultId}::${activeDetail.meta.path}`}
                  raw={activeDetail.raw}
                  path={activeDetail.meta.path}
                  displayPath={draftDisplayPath}
                  compact={isSplit || narrow}
                  mode={htmlMode}
                  onModeChange={onHtmlModeChange}
                  hideModeBar={htmlMode !== undefined}
                  backlinkCount={isDraft ? undefined : activeDetail.backlinks.length}
                  onClickBacklinks={isDraft ? undefined : onClickStatusBacklinks}
                  onChange={handleChangeRaw}
                  onSave={handleNotebookSave}
                  onQuoteHtml={(snippet, range) =>
                    onAskAiSelection({
                      fromLine: range?.fromLine ?? 1,
                      toLine: range?.toLine ?? Math.max(1, snippet.split('\n').length),
                      text: snippet,
                    })
                  }
                  pendingRaw={isDraft ? null : pendingProposedRaw}
                  pendingSummary={isDraft ? undefined : pendingWrite?.summary}
                  onAcceptPending={onAcceptAllPending}
                  onRejectPending={onRejectAllPending}
                />
                </Suspense>
              </div>
            </div>
          ) : isCanvas ? (
            <div className="ne-body-wrap ne-notebook-wrap ne-canvas-wrap">
              <div className="ne-notebook-body">
                <Suspense fallback={null}>
                  <CanvasView
                    key={`${activeDetail.meta.vaultId}::${activeDetail.meta.path}`}
                    vaultId={activeDetail.meta.vaultId}
                    canvasPath={activeDetail.meta.path}
                    raw={activeDetail.raw}
                    notesSrc={src}
                    mode={canvasMode}
                    onModeChange={onCanvasModeChange}
                    hideModeToggle={canvasMode !== undefined}
                    allNotes={allNotes}
                    pendingWrite={isDraft ? null : pendingWrite}
                    pendingProposedRaw={isDraft ? null : pendingProposedRaw}
                    onChangeRaw={handleChangeRaw}
                    onOpenNote={onOpenNote}
                    onOpenWikilink={onOpenWikilink}
                    onAcceptAllPending={onAcceptAllPending}
                    onRejectAllPending={onRejectAllPending}
                  />
                </Suspense>
              </div>
            </div>
          ) : (
          <div className="ne-body-wrap">
            {findOpen && (
              <NoteFindBar
                ref={findBarRef}
                query={findQuery}
                state={findState}
                replaceOpen={findReplaceOpen}
                readOnly={isReadOnlyMode}
                onChangeQuery={setFindQuery}
                onToggleReplace={setFindReplaceOpen}
                onPrev={() => {
                  const next = editorRef.current?.findStep(-1);
                  if (next) setFindState(next);
                }}
                onNext={() => {
                  const next = editorRef.current?.findStep(1);
                  if (next) setFindState(next);
                }}
                onReplace={() => {
                  const next = editorRef.current?.replaceCurrent(findQueryRef.current);
                  if (next) setFindState(next);
                }}
                onReplaceAll={() => {
                  const next = editorRef.current?.replaceAll(findQueryRef.current);
                  if (next) setFindState(next);
                }}
                onClose={closeNoteFind}
              />
            )}
            {!narrow && !hideFloatingToc && !isSplit && editorMode !== 'source' && (
              <NoteFloatingToc
                body={activeDetail.body}
                scrollRef={docScrollRef}
                belowFind={findOpen}
                onJumpHeading={(idx) => scrollToHeadingIndex(idx)}
              />
            )}
            <div
              ref={docScrollRef}
              className="ne-doc-scroll"
              onScroll={(e) => {
                scrollTopByNote.set(
                  `${paneId}::${src}::${activeDetail.meta.vaultId}::${activeDetail.meta.path}`,
                  e.currentTarget.scrollTop,
                );
              }}
            >
              <div className={`ne-doc-canvas${wideCanvas && !isSplit ? ' is-wide' : ''}`}>
                <textarea
                  ref={titleRef}
                  rows={1}
                  readOnly={isReadOnlyMode}
                  className="ne-title ne-title-input"
                  value={titleDraft}
                  placeholder={isReadOnlyMode ? '' : t('titlePlaceholder')}
                  aria-label={t('titlePlaceholder')}
                  title={isDraft ? displayCrumbTitle : activeDetail.meta.path}
                  onChange={(e) => {
                    if (isReadOnlyMode) return;
                    const nextVal = e.target.value;
                    setTitleDraft(nextVal);
                    if (isDraft && draft && onUpdateDraft) {
                      onUpdateDraft(draft.id, (cur) =>
                        cur.title === nextVal ? cur : { ...cur, title: nextVal, dirty: true, updatedAt: Date.now() },
                      );
                    }
                  }}
                  onFocus={() => {
                    titleCancellingRef.current = false;
                  }}
                  onBlur={(e) => {
                    if (titleCancellingRef.current) {
                      titleCancellingRef.current = false;
                      return;
                    }
                    if (!isReadOnlyMode) void commitInlineTitle(e.currentTarget.value);
                  }}
                  onKeyDown={(e) => {
                    if (isReadOnlyMode) return;
                    if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                    if (e.key === 'Enter') {
                      e.preventDefault();
                      void commitInlineTitle(e.currentTarget.value).then(() => {
                        window.requestAnimationFrame(() => editorRef.current?.focusStart());
                      });
                    } else if (e.key === 'Escape') {
                      e.preventDefault();
                      titleCancellingRef.current = true;
                      if (!isDraft) setTitleDraft(activeDetail.meta.title);
                      e.currentTarget.blur();
                    }
                  }}
                />

                <PropertiesPanel
                  meta={activeDetail.meta}
                  properties={activeDetail.properties}
                  allTags={allTags}
                  readOnly={isReadOnlyMode}
                  onOpenWikilink={onOpenWikilink}
                  onPatch={(p) => void handlePatchProperties(p)}
                />

                <Suspense fallback={null}>
                <NoteEditor
                  ref={editorRef}
                  src={src}
                  detail={activeDetail}
                  mode={editorMode}
                  allNotes={allNotes}
                  allTags={allTagNames}
                  jumpLine={jumpLine}
                  pendingWrite={!isDraft && pendingProposedRaw ? pendingWrite : null}
                  pendingProposedRaw={!isDraft ? pendingProposedRaw : null}
                  onChangeRaw={handleChangeRaw}
                  onOpenWikilink={onOpenWikilink}
                  onOpenNoteAtLine={onOpenNote}
                  onToggleReadCheck={(line, checked) => {
                    if (isDraft && draft && onUpdateDraft) {
                      onUpdateDraft(draft.id, (cur) => toggleDraftCheckboxLine(cur, line, checked));
                      return true;
                    }
                    const targetPath = activeDetail.meta.path;
                    const targetVault = activeDetail.meta.vaultId;
                    const targetSrc = src;
                    const reqKey = `${targetSrc}::${targetVault}::${targetPath}`;
                    const hadPendingDraft = Boolean(
                      draftRawRef.current &&
                        draftRawRef.current.src === targetSrc &&
                        draftRawRef.current.vaultId === targetVault &&
                        draftRawRef.current.path === targetPath,
                    );
                    void (hadPendingDraft ? flushPendingSaveAsync() : Promise.resolve(detailRef.current))
                      .then((flushed) => {
                        if (hadPendingDraft && !flushed) return null;
                        return notesCall<{ note: NoteDetail }>(
                          'notes.toggleCheck',
                          { vaultId: targetVault, path: targetPath, line, checked },
                          targetSrc,
                        );
                      })
                      .then((res) => {
                        if (res?.note && activeKeyRef.current === reqKey && !draftRawRef.current) {
                          detailRef.current = res.note;
                          setDetail(res.note);
                        }
                      })
                      .catch((err) => {
                        errorToast(err);
                        if (activeKeyRef.current === reqKey) void loadDetail(targetPath);
                      });
                    return true;
                  }}
                  onExtractSelection={onExtractSelection}
                  onAskAiSelection={onAskAiSelection}
                  onAskAi={onAskAi}
                  onAcceptHunk={onAcceptHunk}
                  onRejectHunk={onRejectHunk}
                  onHistoryChange={setHistoryState}
                  onFindStateChange={setFindState}
                  whiteboardTrigger={whiteboardTrigger}
                />
                </Suspense>

                {!isDraft && activeDetail.backlinks.length > 0 && (
                  <section className="ne-backlinks-foot">
                    <button
                      type="button"
                      className="ne-bl-hd ne-bl-hd-btn"
                      onClick={() => setFootBacklinksOpen((v) => !v)}
                      aria-expanded={footBacklinksOpen}
                    >
                      <Icon name={footBacklinksOpen ? 'down' : 'chevron'} size={12} />
                      <span>{`${t('backlinks')} · ${activeDetail.backlinks.length}`}</span>
                    </button>
                    {footBacklinksOpen && (
                      <div className="ne-bl-groups">
                        {groupedFootBacklinks.map((grp) => (
                          <div key={grp.sourcePath} className="ne-bl-group">
                            <div className="ne-bl-group-hd">
                              <button
                                type="button"
                                className="ne-bl-group-title truncate"
                                onClick={(e) =>
                                  onOpenNote(grp.sourcePath, {
                                    newTab: e.metaKey || e.ctrlKey,
                                    jumpLine: grp.hits[0]?.line,
                                  })
                                }
                              >
                                <Icon name="note" size={12} />
                                <span className="truncate">{grp.sourceTitle}</span>
                              </button>
                              <span className="ne-bl-group-cnt">{grp.hits.length}</span>
                            </div>
                            <div className="ne-bl-list">
                              {grp.hits.map((bl, idx) => {
                                const ctxKey = `${bl.sourcePath}:${bl.line}:${idx}`;
                                const hasCtx = Boolean(bl.context && bl.context.trim() && bl.context.trim() !== bl.snippet.trim());
                                const expanded = Boolean(footExpandedCtx[ctxKey]);
                                return (
                                  <div key={ctxKey} className="ne-bl-item">
                                    <button
                                      type="button"
                                      className="ne-bl-row"
                                      onClick={(e) =>
                                        onOpenNote(bl.sourcePath, {
                                          newTab: e.metaKey || e.ctrlKey,
                                          jumpLine: bl.line,
                                        })
                                      }
                                      onAuxClick={(e) => {
                                        if (e.button === 1) {
                                          e.preventDefault();
                                          onOpenNote(bl.sourcePath, { newTab: true, jumpLine: bl.line });
                                        }
                                      }}
                                    >
                                      <span className="ne-bl-ln mono">{`L${bl.line}`}</span>
                                      {bl.isEmbed && <span className="ne-bl-badge">{t('linkBadgeEmbed')}</span>}
                                      {bl.inFrontmatter && <span className="ne-bl-badge">{t('linkBadgeYaml')}</span>}
                                      <span className="ne-bl-snip truncate">{bl.snippet}</span>
                                    </button>
                                    {hasCtx && (
                                      <>
                                        <button
                                          type="button"
                                          className="ne-bl-ctx-btn"
                                          onClick={() =>
                                            setFootExpandedCtx((cur) => ({ ...cur, [ctxKey]: !cur[ctxKey] }))
                                          }
                                        >
                                          {expanded ? t('showLessContext') : t('showMoreContext')}
                                        </button>
                                        {expanded && <pre className="ne-bl-ctx">{bl.context}</pre>}
                                      </>
                                    )}
                                  </div>
                                );
                              })}
                            </div>
                          </div>
                        ))}
                      </div>
                    )}
                  </section>
                )}
              </div>
            </div>
          </div>
          )}

          {/* Minimal Bottom Status Bar (Markdown only; HTML, Notebook & Canvas render their own controls) */}
          {!isNotebook && !isHtml && !isCanvas && (
          <footer className="ne-status-bar hide-mobile">
            <div className="ne-status-left">
              <span>{t('statusWords', { count: docStats.words })}</span>
              {docStats.readMins > 0 && (
                <>
                  <span className="ne-status-dot">·</span>
                  <span>{t('statusReadTime', { mins: docStats.readMins })}</span>
                </>
              )}
            </div>
            <div className="ne-status-right">
              {isDraft ? (
                <span className="ne-status-draft">
                  <span className="ne-draft-dot" aria-hidden="true" />
                  <span>{t('draftBadge')}</span>
                </span>
              ) : (
                <button
                  type="button"
                  className="ne-status-btn"
                  onClick={onClickStatusBacklinks}
                >
                  {t('statusBacklinks', { count: activeDetail.backlinks.length })}
                </button>
              )}
              <span className="ne-status-dot">·</span>
              <button
                type="button"
                className="ne-status-btn"
                onClick={onClickStatusMode}
              >
                {modeLabel}
              </button>
            </div>
          </footer>
          )}
        </>
      )}
    </div>
  );
});
