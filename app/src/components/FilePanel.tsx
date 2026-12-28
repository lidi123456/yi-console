import { Suspense, lazy, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { useBack } from '../back';
import { getComposerSnapshot, subscribeComposer } from '../composerState';
import { deleteDirtyDraft, getDirtyDraft, setDirtyDraft } from '../draftCache';
import { getT, trErr, useLang } from '../i18n';
import { usePageVisible } from '../overview';
import { isConflict, isDisconnectedOrTimeout, isUnknownMethod } from '../rpcError';
import {
  filePanelTabsKey,
  filePanelTreeOpenKey,
  filePanelViewKey,
  readFilePanelTabs,
  writeFilePanelTabs,
} from '../filePanelLayout';
import { errorToast, hostStatus, navigate, onHostEvicted, onHostSessionsSynced, onSessionEvicted, openFileInPanel, openNewSession, skey, toast, useSessionData, useSessionDiffEvents, useStore } from '../store';
import { rpc } from '../transport';
import type { FileDiff } from '../types';
import { fmtSize, lsGet, lsSet } from '../util';
import { writeClipboard } from '../clipboard';
import { addContextRefToChat } from '../contextRefs';
import {
  getActiveReviewId,
  isReviewSessionBusy,
  resolveReviewMeta,
  subscribeFocusFinding,
  useReviewStoreVersion,
} from '../reviewState';
import { Icon } from './Icon';
import { askConfirm, askText, type MenuItem } from './Overlay';
import { CodeEditor, type CodeEditorHandle, type GotoTarget } from './CodeEditor';
import { IS_MAC } from './EditorCodeNav';
import { CodeNavNotice } from './CodeNavOverlays';
import { PaneDiff } from './DiffView';
import { oneSided, type MergeDiffHandle } from './MergeDiff';
import type { DiffRulerStats } from '../diffOverviewModel';
import { CsvView, ImageView, MdPreview, PdfView } from './FilePreview';
import { ChatMediaCard } from './ChatMediaCard';
import type { QuickMode } from './QuickOpen';
import { OPEN_CHANGES, OPEN_FILE, takeOpenChanges, takeOpenFiles, takeOpenTurn } from './SessionActions';
import { setSessionGitChanged } from '../globalStatusBarState';
import { DRAG_REF, isOtherSessionUpload } from '../dropFiles';
import {
  cleanupClosedWebTab,
  getCachedBrowserProfiles,
  parseWebTab,
  refreshBrowserProfiles,
  resolveBareWebTabKey,
  resolveSessionWebProfileId,
  useBrowserProfiles,
} from '../browserProfiles';
import { BrowserPane, isWebTab, WEB_PREFIX, webTabFile } from './Browser';
import { isStreamingImageSrc } from '../previewSupport';
import { aiTabSession, AiBrowserPane, isAiTab } from './AiBrowser';
import { registerWebTabs } from './NativeWeb';
import { canUseBrowser } from '../browserUse';
import { commitRangeTab, commitTab, isCommitTab, parseCommitTab } from './GitHistory';
import { MergeBranchDialog, type MergeDialogPreset, type MergePreviewResult } from './MergeBranchDialog';
import { pickDefaultMergeTarget, resolveWorktreeBaseBranch } from '../mergeDialogModel';
import { CombinedDiffView } from './filepanel/CombinedDiffView';
import { maybeApproveArchiveHook } from './WorktreeSpaceModal';
import {
  getReviewMeta,
  isReviewTab,
  type ReviewLaunchPreset,
  ReviewPane,
  reviewTabSession,
} from './ReviewTab';
import {
  diffTabPath,
  hasTextBuffer,
  isCacheableDiskFile,
  isDiffTab,
  isDirtyOpenFile,
  isDiskBackedTabKey,
  isDraftRestorableFile,
  isEditableTextContent,
  isPanelNavTab,
  isReloadableTextDiskTab,
  isWorkspaceFileTab,
  openFileFromFsRead,
  stripDiffTabPrefix,
  type FsReadResult,
  type OpenDiskFile,
  type OpenFile,
  type OpenImageFile,
} from '../fileTabPredicates';
import {
  convertDiffTabToNormal,
  hasOtherTabForDiskPath,
  renameOpenTabInPlace,
  replaceTabPath,
  resolveFallbackTab,
  upsertOpenTab,
} from '../fileTabState';
import { INSERT_COMPOSER, setCopiedRef } from '../composerBridge';
import { gitMark } from './fileIcons';
import { isSideTab, SideChatPane, sideTabSession } from './SideChatTab';
import {
  forgetDesktopSubagentTabs,
  getDesktopSubagentTabs,
  isSubagentTab,
  parseSubagentTab,
  setDesktopActiveSubagent,
  subagentTabOwnerSession,
  subagentTabTaskId,
  syncDesktopSubagentTabs,
  useSubagentUiVersion,
} from '../subagentTab';
import { SubagentView } from './SubagentTab';
import { effectiveNotesSrc } from '../notes';
import { isNoteTab, noteTabPath, parseNoteTab } from '../noteTabPath';
import type { NotebookViewHandle } from './notebook/NotebookView';
import { FilePanelModals } from './filepanel/FilePanelModals';
import { FilePanelSidebar } from './filepanel/FilePanelSidebar';
import {
  CommitHeaderBar,
  EmptyWorkspacePane,
  MergeToolbarButtons,
  PanelTopBar,
  SecondEditorPane,
  WorkspaceFileHeaderBar,
} from './filepanel/FilePanelSubViews';
import { MergeDiffPane } from './filepanel/MergeDiffPane';
import { TabBar } from './filepanel/TabBar';
import {
  buildEditorContextMenu,
  openActiveFileMenu,
  openBaseBranchPickerMenu,
  openConflictResolveMenu,
  openNewItemMenu,
  openPanelPlusMenu,
  openTabsOverflowMenu,
  openTreeRowMenu,
  openTurnCheckpointMenu,
} from './filepanel/fileMenus';
import {
  downloadDiskFile,
  fallbackStreamingImageFile,
  handleTreeKeyboardEvent,
  isIpynbPath,
  revalidateDiskFile,
  saveUntitledDiskFile,
  type NbMetaEntry,
} from './filepanel/fileRevalidate';
import { readCommitTabFile, readMediaDiskFile } from './filepanel/openFileMedia';
import { useActiveReviewState } from './filepanel/useActiveReviewState';
import { useCodeNav } from './filepanel/useCodeNav';
import { useDiffBlobs } from './filepanel/useDiffBlobs';
import { useFileCache } from './filepanel/useFileCache';
import { useFileTree } from './filepanel/useFileTree';
import { useGitActions, type ConflictStatusState } from './filepanel/useGitActions';
import { useGitState } from './filepanel/useGitState';
import { usePanelShortcuts } from './filepanel/usePanelShortcuts';
import { createTabSessionHelpers, useTabOverflow } from './filepanel/useTabHelpers';
import {
  baseName,
  beginWidthDrag,
  clearUntitledForHost,
  clearUntitledForSession,
  extOf,
  gitCache,
  gitKey,
  hasFileExt,
  isAbsPath,
  isCsv,
  isHtml,
  isMarkdown,
  isUntitled,
  join,
  MAIN_MIN,
  norm,
  parentOf,
  pruneUntitledForHost,
  searchRows,
  sepOf,
  TREE_DEFAULT,
  TREE_MAX,
  TREE_MIN,
  UNTITLED,
  untitledLabel,
  untitledStore,
  unverbatim,
  type GitFile,
  type GitInfo,
  type SaveState,
  type TreeRow,
} from './filepanel/utils';

export { beginWidthDrag } from './filepanel/utils';

const NoteTabPane = lazy(() => import('./notes/NoteTabPane').then((m) => ({ default: m.NoteTabPane })));
const NotebookView = lazy(() => import('./notebook/NotebookView').then((m) => ({ default: m.NotebookView })));

const tx = getT('filePanel');

onSessionEvicted((hostId, sid) => clearUntitledForSession(skey(hostId, sid), hostId, sid));
onHostEvicted((hostId) => clearUntitledForHost(hostId));
onHostSessionsSynced((hostId, sessions) =>
  pruneUntitledForHost(
    hostId,
    sessions.map((s) => s.id),
  ),
);

export function FilePanel({
  hostId,
  cwd,
  baseCwd,
  defaultCwd,
  onSwitchCwd,
  sessionId,
  status,
  visible = true,
  fullscreen,
  onFullscreen,
  onClose,
  onFileOpen,
  onChangesViewChange,
  openFilesViewSeq,
  standalone,
}: {
  hostId: string;
  cwd: string;
  baseCwd?: string;
  defaultCwd?: string;
  onSwitchCwd?: (nextPath: string) => void;
  sessionId: string;
  status: string;
  visible?: boolean;
  fullscreen: boolean;
  onFullscreen: () => void;
  onClose: () => void;
  onFileOpen?: (open: boolean) => void;
  onChangesViewChange?: (active: boolean) => void;
  openFilesViewSeq?: number;
  standalone?: boolean;
}) {
  const isOtherWorktree = !!baseCwd && norm(cwd) !== norm(baseCwd);
  const [, lang] = useLang();
  const [file, setFile] = useState<OpenFile | null>(null);
  const [saveState, setSaveState] = useState<SaveState>(null);
  const [saveError, setSaveError] = useState('');
  const [wrap, setWrap] = useState(() => lsGet('wp-wrap', false));
  const [preview, setPreview] = useState(false);
  const [mdSplit, setMdSplit] = useState(false);
  const [editorAt, setEditorAt] = useState<{ line: number; frac: number; n: number } | null>(null);
  const [previewAt, setPreviewAt] = useState<{ line: number; frac: number; n: number } | null>(null);
  const [mdGoto, setMdGoto] = useState<{ line: number; n: number } | null>(null);
  const syncFrom = useRef<'editor' | 'preview'>('editor');
  const sessionKey = skey(hostId, sessionId);
  const hostConnected = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');
  useBrowserProfiles(hostId, hostConnected);
  const treeOpenKey = filePanelTreeOpenKey(sessionKey);
  const viewKey = filePanelViewKey(sessionKey);
  const tabsKey = filePanelTabsKey(sessionKey, cwd);
  const untitled = untitledStore(tabsKey);
  const [treeOpen, setTreeOpen] = useState(() => lsGet(treeOpenKey, true));
  const treeOpenRef = useRef(treeOpen);
  treeOpenRef.current = treeOpen;
  const combinedDiffOpenRef = useRef(false);
  const prevTreeBeforeCombinedRef = useRef<boolean | null>(null);
  const userToggledTreeInCombinedRef = useRef(false);
  const setTree = useCallback(
    (open: boolean) => {
      if (combinedDiffOpenRef.current) userToggledTreeInCombinedRef.current = true;
      lsSet(treeOpenKey, open);
      setTreeOpen(open);
    },
    [treeOpenKey],
  );
  const [treeW, setTreeW] = useState(() => lsGet('wp-tree-w', TREE_DEFAULT));
  const bodyRef = useRef<HTMLDivElement>(null);
  const mainRef = useRef<HTMLDivElement>(null);
  const sideRef = useRef<HTMLDivElement>(null);
  const treeBox = useRef<HTMLDivElement>(null);
  const lastRow = useRef<{ path: string; isDir: boolean } | null>(null);
  const [focusKey, setFocusKey] = useState<string | null>(null);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => dragCleanupRef.current?.(), []);
  const [tabs, setTabs] = useState<string[]>([]);
  const [noteAnchors, setNoteAnchors] = useState<Record<string, { anchor?: string; seq: number }>>({});
  const [noteTitles, setNoteTitles] = useState<Record<string, string>>({});
  const nbMetaRef = useRef<Map<string, NbMetaEntry>>(new Map());
  const isIpynb = isIpynbPath;
  const openTabsRef = useRef<string[]>([]);
  const commitTabs = (next: string[] | ((prev: string[]) => string[])) => {
    const resolved = typeof next === 'function' ? next(openTabsRef.current) : next;
    openTabsRef.current = resolved;
    setTabs(resolved);
    return resolved;
  };
  const panelId = useRef(`${Math.random()}`).current;
  useLayoutEffect(() => registerWebTabs(panelId, tabs.filter(isWebTab).map((t) => `${hostId}|${t}`)), [tabs, hostId]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => () => void setTimeout(() => registerWebTabs(panelId, null), 0), []); // eslint-disable-line react-hooks/exhaustive-deps

  const rawHostSessions = useStore((st) => st.sessions[hostId]);
  const hostSessions = useMemo(() => rawHostSessions ?? [], [rawHostSessions]);
  const sessInfo = useMemo(() => hostSessions.find((x) => x.id === sessionId), [hostSessions, sessionId]);
  const canSideChat = !standalone && !!sessInfo && sessInfo.mode === 'structured' && sessInfo.tool !== 'shell' && sessInfo.tool !== 'files' && sessInfo.tool !== 'browser' && !sessInfo.sideChat;
  const canAttachToChat =
    !standalone &&
    !!sessInfo &&
    sessInfo.mode === 'structured' &&
    sessInfo.tool !== 'shell' &&
    sessInfo.tool !== 'files' &&
    sessInfo.tool !== 'browser';
  const [bwOpen, setBwOpen] = useState(false);
  const bwBtnRef = useRef<HTMLButtonElement>(null);
  const [commitOpen, setCommitOpen] = useState(false);
  const [commitDefaultPush, setCommitDefaultPush] = useState(false);
  const [preferCommitPush, setPreferCommitPush] = useState(() => lsGet('wp-prefer-commit-push', true));
  const [newWtOpen, setNewWtOpen] = useState(false);
  const [newWtBase, setNewWtBase] = useState<string | null>(null);
  const [mergePreset, setMergePreset] = useState<MergeDialogPreset | null>(null);
  const [dockPreviewTick, setDockPreviewTick] = useState(0);
  const [dockMergeAhead, setDockMergeAhead] = useState<{ key: string; ahead: number | null } | null>(null);
  const [combinedDiffOpen, setCombinedDiffOpenState] = useState(false);
  const setCombinedDiffOpen = useCallback((next: boolean | ((cur: boolean) => boolean)) => {
    const cur = combinedDiffOpenRef.current;
    const resolved = typeof next === 'function' ? next(cur) : next;
    if (resolved === cur) return;
    combinedDiffOpenRef.current = resolved;
    setCombinedDiffOpenState(resolved);
    if (resolved) {
      prevTreeBeforeCombinedRef.current = treeOpenRef.current;
      userToggledTreeInCombinedRef.current = false;
      setTreeOpen(false);
    } else {
      if (!userToggledTreeInCombinedRef.current && prevTreeBeforeCombinedRef.current !== null) {
        setTreeOpen(prevTreeBeforeCombinedRef.current);
      }
      prevTreeBeforeCombinedRef.current = null;
      userToggledTreeInCombinedRef.current = false;
    }
  }, []);
  const [prRefreshTick, setPrRefreshTick] = useState(0);
  const [conflictStatus, setConflictStatus] = useState<ConflictStatusState | null>(null);
  const [reviewPreset, setReviewPreset] = useState<ReviewLaunchPreset | null>(null);
  const composerRefs = useSyncExternalStore(
    useCallback((cb: () => void) => subscribeComposer(sessionKey, cb), [sessionKey]),
    () => getComposerSnapshot(sessionKey).refs,
    () => getComposerSnapshot(sessionKey).refs,
  );
  const humanReviewRefs = useMemo(
    () => composerRefs.filter((r) => r.kind === 'review' && !r.reviewSource),
    [composerRefs],
  );
  const refreshConflictStatus = useCallback(() => {
    if (!visible || !hostId || !cwd) return;
    rpc<{ inConflict?: boolean; operation?: string | null; files?: string[] }>(hostId, 'git.conflictStatus', { cwd })
      .then((res) =>
        setConflictStatus(
          res?.inConflict ? { inConflict: true, operation: res.operation ?? null, files: res.files ?? [] } : null,
        ),
      )
      .catch(() => setConflictStatus(null));
  }, [visible, hostId, cwd]);
  const refreshCurDiff = useRef(() => {});
  const revalidateActiveRef = useRef<(cached: OpenDiskFile, quiet?: boolean, reqPath?: string) => Promise<void>>(async () => {});
  const { nextFileRev, dropCachedFile, clearFileCache, putCachedFile, getCachedFile, hasCachedFile } = useFileCache();
  const {
    git,
    gitReady,
    gitLoading,
    worktrees,
    wtDefaultBranch,
    newWorktree,
    setNewWorktree,
    turnCheckpoints,
    diffScope,
    setDiffScope,
    setSelectedTurn,
    activeTurnCkpt,
    turnDiff,
    turnDiffLoading,
    branchBase,
    setBranchBase,
    branchDiff,
    branchDiffLoading,
    branchesInfo,
    branchesLoading,
    setBranchesLoading,
    fileDiffs,
    setFileDiffs,
    blobs,
    setBlobs,
    staleBlobs,
    gitCacheGenRef,
    gitInFlightRef,
    diffInFlightRef,
    blobInFlightRef,
    lastGitFetchAtRef,
    loadWorktrees,
    loadBranchDiff,
    loadBranches,
    loadGit,
  } = useGitState({
    hostId,
    cwd,
    visible,
    sessInfo,
    bwOpen,
    commitOpen,
    reviewPresetOpen: reviewPreset !== null,
    onSwitchCwd,
    refreshCurDiff,
  });
  useEffect(() => {
    refreshConflictStatus();
  }, [refreshConflictStatus, git?.head, git?.files.size]);

  // Passively feed observed git changed-file counts into the shared cache (zero extra RPC polling).
  useEffect(() => {
    if (!gitReady) return;
    setSessionGitChanged(hostId, cwd, git ? (git.total ?? git.files.size) : null);
  }, [hostId, cwd, gitReady, git]);

  const [view, setView] = useState<'all' | 'changes' | 'search'>(() => lsGet(viewKey, 'all'));
  const viewRef = useRef(view);
  viewRef.current = view;
  const onChangesViewChangeRef = useRef(onChangesViewChange);
  onChangesViewChangeRef.current = onChangesViewChange;
  useEffect(() => {
    onChangesViewChangeRef.current?.(visible && (view === 'changes' || combinedDiffOpen));
  }, [visible, view, combinedDiffOpen]);
  useEffect(
    () => () => {
      onChangesViewChangeRef.current?.(false);
    },
    [],
  );
  const lastOpenFilesViewSeqRef = useRef(openFilesViewSeq ?? 0);
  useEffect(() => {
    const seq = openFilesViewSeq ?? 0;
    if (seq === lastOpenFilesViewSeqRef.current) return;
    lastOpenFilesViewSeqRef.current = seq;
    if (seq > 0) {
      setCombinedDiffOpen(false);
      if (viewRef.current === 'changes') pickViewRef.current('all');
    }
  }, [openFilesViewSeq, setCombinedDiffOpen]);
  const [diffLayout, setDiffLayout] = useState<'split' | 'unified'>(() => lsGet('wp-diff-mode', 'unified'));
  const [diffCollapse, setDiffCollapse] = useState(() => lsGet('wp-diff-fold', false));
  const mergeRef = useRef<MergeDiffHandle>(null);
  const [diffStats, setDiffStats] = useState<DiffRulerStats>({ activeIndex: -1, total: 0 });
  const codeRef = useRef<CodeEditorHandle>(null);
  const notebookRef = useRef<NotebookViewHandle>(null);
  const [openingPath, setOpeningPath] = useState<string | null>(null);
  const [goto, setGoto] = useState<GotoTarget | null>(null);
  const [quick, setQuick] = useState<QuickMode | null>(null);
  const [second, setSecond] = useState<OpenFile | null>(null);
  const [compare, setCompare] = useState<{ path: string; text: string; replace?: boolean } | null>(null);
  const [grepInclude, setGrepInclude] = useState<{ value: string; n: number } | null>(null);
  const [grepQuery, setGrepQuery] = useState<{ query: string; caseSensitive?: boolean; wholeWord?: boolean; regex?: boolean; n: number } | null>(null);
  const openSeqRef = useRef(0);
  const pendingOpenPathRef = useRef<string | null>(null);
  const compareRef = useRef(compare);
  compareRef.current = compare;
  const secondRef = useRef(second);
  secondRef.current = second;
  const mergeEditableRef = useRef(false);
  const hasChangeRef = useRef<(path: string) => boolean>(() => false);
  const isDeletedRef = useRef<(path: string) => boolean>(() => false);
  const openFileInternalRef = useRef<
    (
      path0: string,
      diff?: boolean,
      at?: Omit<GotoTarget, 'n'>,
      opts?: { skipHistory?: boolean; comparePath?: string; quiet?: boolean },
    ) => Promise<'opened' | 'cancelled' | 'failed'>
  >(async () => 'failed');
  const fileRef = useRef(file);
  fileRef.current = file;
  const mruTabsRef = useRef<string[]>([]);
  const commitFile = (next: OpenFile | null) => {
    fileRef.current = next;
    if (next?.path) {
      mruTabsRef.current = [next.path, ...mruTabsRef.current.filter((p) => p !== next.path)].slice(0, 40);
    }
    setFile(next);
  };
  const clearActiveFile = () => {
    commitFile(null);
    setCompare(null);
    secondRef.current = null;
    setSecond(null);
    setSaveState(null);
    setSaveError('');
  };
  const loadFallbackTabRef = useRef<
    (preferredIndex: number, preferredPath?: string | null, quiet?: boolean, initialTried?: ReadonlySet<string>) => Promise<void>
  >(async () => {});
  const imageFallbackTriedRef = useRef<Set<string>>(new Set());
  const isLocal = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.config.kind === 'local');
  const hostName = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.config.name) || hostId;
  const connected = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');

  const hasUnsyncedEdits = useCallback(
    () =>
      !!codeRef.current?.isDirty() ||
      (mergeEditableRef.current && !!mergeRef.current?.isDirty()) ||
      !!notebookRef.current?.isDirty(),
    [],
  );

  const pickViewRef = useRef<(v: 'all' | 'changes' | 'search') => void>(() => {});
  const {
    hidden,
    root,
    setKids,
    setExpanded,
    expandedRef,
    treeLoading,
    loadingDirs,
    treeGenRef,
    filter,
    setFilter,
    q,
    search,
    collapsed,
    setCollapsed,
    dropDir,
    setDropDir,
    uploading,
    rel,
    load,
    refreshTree,
    toggle,
    revealDir,
    toggleCollapsed,
    toggleHidden,
    treeDrop,
    rows,
    sRows,
  } = useFileTree({
    hostId,
    sessionKey,
    cwd,
    lang,
    connected,
    visible,
    fileRef,
    lastRowRef: lastRow,
    treeBoxRef: treeBox,
    lastGitFetchAtRef,
    revalidateActiveRef,
    clearFileCache,
    hasUnsyncedEdits,
    loadGit,
    pickView: (v) => pickViewRef.current(v),
    setTree,
    setFocusKey,
  });

  const pickView = (v: 'all' | 'changes' | 'search') => {
    lsSet(viewKey, v);
    setView(v);
    setCollapsed(new Set());
  };
  pickViewRef.current = pickView;

  const isNavPathAvailableRef = useRef<(path: string) => boolean>(() => true);
  isNavPathAvailableRef.current = (p: string) => {
    if (isSideTab(p)) return !rawHostSessions || hostSessions.some((s) => s.id === sideTabSession(p));
    if (isSubagentTab(p)) {
      const parsed = parseSubagentTab(p);
      if (parsed?.ownerSessionId && rawHostSessions) {
        return hostSessions.some((s) => s.id === parsed.ownerSessionId);
      }
      return true;
    }
    if (isReviewTab(p)) return !rawHostSessions || hostSessions.some((s) => s.id === reviewTabSession(p)) || !!getReviewMeta(reviewTabSession(p));
    return true;
  };
  const {
    navHistRef,
    navState,
    curPosRef,
    navSteppingRef,
    navPicker,
    navPeek,
    navNotice,
    cancelPendingNav,
    recordNavJump,
    pruneNavHistory,
    stepHistory,
    stepHistoryRef,
    jumpToNavTarget,
    handleCodeNav,
  } = useCodeNav({
    hostId,
    cwd,
    root,
    rel,
    fileRef,
    secondRef,
    compareRef,
    hasChangeRef,
    isDeletedRef,
    openFileInternalRef,
    isPathAvailableRef: isNavPathAvailableRef,
  });

  const [commitInfo, setCommitInfo] = useState(false);
  const reviewVer = useReviewStoreVersion();
  const subagentUiVer = useSubagentUiVersion();
  void subagentUiVer;
  const [reviewOnlyFilter, setReviewOnlyFilter] = useState(false);
  const [showInlineReviews, setShowInlineReviews] = useState(true);
  const [highlightedFindingId, setHighlightedFindingId] = useState<string | null>(null);
  const [diffIssueCursor, setDiffIssueCursor] = useState(0);

  const reviewSessions = useMemo(
    () =>
      standalone
        ? []
        : hostSessions
            .filter((x) => x.parentId === sessionId && (!!x.review || !!getReviewMeta(x.id)))
            .sort((a, b) => (b.updatedAt ?? b.createdAt) - (a.updatedAt ?? a.createdAt)),
    [standalone, hostSessions, sessionId],
  );
  const storedActiveReviewId = getActiveReviewId(hostId, sessionId);
  const activeReviewInfo = useMemo(
    () => (storedActiveReviewId ? reviewSessions.find((s) => s.id === storedActiveReviewId) : undefined) ?? reviewSessions[0],
    [reviewSessions, storedActiveReviewId],
  );
  const activeReviewId = activeReviewInfo?.id ?? null;
  const activeReviewData = useSessionData(activeReviewId ? skey(hostId, activeReviewId) : '');
  const activeReviewMeta = resolveReviewMeta(activeReviewInfo, activeReviewId ? getReviewMeta(activeReviewId) : null);
  const activeReviewBusy = isReviewSessionBusy(activeReviewInfo);

  useEffect(() => {
    if (!activeReviewId) setReviewOnlyFilter(false);
  }, [activeReviewId]);

  useEffect(() => {
    let timer: number | undefined;
    const unsub = subscribeFocusFinding((p) => {
      if (p.hostId !== hostId || p.parentSessionId !== sessionId) return;
      setShowInlineReviews(true);
      setHighlightedFindingId(p.findingId);
      window.clearTimeout(timer);
      timer = window.setTimeout(() => setHighlightedFindingId((cur) => (cur === p.findingId ? null : cur)), 3200);
    });
    return () => {
      window.clearTimeout(timer);
      unsub();
    };
  }, [hostId, sessionId]);

  const sessionEvents = useSessionDiffEvents(skey(hostId, sessionId), gitReady && !git);
  const touched = useMemo(() => {
    const m = new Map<string, FileDiff[]>();
    for (const e of sessionEvents) {
      if (e.kind !== 'tool_call' || !e.diffs?.length) continue;
      for (const d of e.diffs) {
        const abs = /^([a-zA-Z]:)?[\\/]/.test(d.path) ? d.path : join(root ?? cwd, d.path);
        const k = norm(abs);
        const list = m.get(k);
        if (list) list.push(d);
        else m.set(k, [d]);
      }
    }
    return m;
  }, [sessionEvents, sessionEvents.length, root, cwd]);

  const dirty = isDirtyOpenFile(file);

  const updateFileDraft = useCallback(
    (targetPath: string, targetRev: number, draft: string) => {
      if (!openTabsRef.current.includes(targetPath)) return;
      const cur = fileRef.current;
      if (cur && cur.path === targetPath && cur.rev === targetRev && hasTextBuffer(cur)) {
        if (cur.kind === 'untitled') untitled.set(targetPath, draft);
        else setDirtyDraft(hostId, norm(stripDiffTabPrefix(targetPath)), { draft, content: cur.content, modified: cur.modified, size: cur.size });
        fileRef.current = { ...cur, draft };
      } else if (isUntitled(targetPath)) {
        untitled.set(targetPath, draft);
      }
      setFile((c) => (c && c.path === targetPath && c.rev === targetRev && hasTextBuffer(c) ? { ...c, draft } : c));
    },
    [hostId, untitled],
  );

  const flushActiveEditor = useCallback((): string | undefined => {
    const cur = fileRef.current;
    if (!cur) return undefined;
    codeRef.current?.flush();
    if (mergeEditableRef.current) mergeRef.current?.flush();
    notebookRef.current?.flush();
    const after = fileRef.current;
    return after && hasTextBuffer(after) ? after.draft : undefined;
  }, []);

  useEffect(
    () => () => {
      flushActiveEditor();
    },
    [flushActiveEditor],
  );

  const getActiveEditorText = useCallback((cur: OpenFile): string => {
    if (codeRef.current) return codeRef.current.getValue();
    if (mergeEditableRef.current && mergeRef.current) return mergeRef.current.getValue();
    return hasTextBuffer(cur) ? cur.draft : '';
  }, []);

  const openQuick = useCallback(
    (m: QuickMode) => {
      flushActiveEditor();
      setQuick(m);
    },
    [flushActiveEditor],
  );

  // ---------- Opening and saving files ----------

  const readFileWithMeta = async (
    path: string,
    quiet = false,
    force = false,
    onError?: (err: unknown) => void,
  ): Promise<{ file: OpenDiskFile; fromCache: true } | { file: OpenFile; fromCache: false } | null> => {
    if (isSideTab(path)) return { file: { kind: 'side', path, rev: nextFileRev() }, fromCache: false };
    if (isSubagentTab(path)) return { file: { kind: 'subagent', path, rev: nextFileRev() }, fromCache: false };
    if (isReviewTab(path)) return { file: { kind: 'review', path, rev: nextFileRev() }, fromCache: false };
    if (isNoteTab(path)) return { file: { kind: 'note', path, rev: nextFileRev() }, fromCache: false };
    if (isWebTab(path)) return { file: { kind: 'web', path, rev: nextFileRev() }, fromCache: false };
    if (isUntitled(path)) {
      return { file: { kind: 'untitled', path, content: '', draft: untitled.get(path) ?? '', rev: nextFileRev() }, fromCache: false };
    }
    const ct = parseCommitTab(path);
    if (ct) {
      const cf = await readCommitTabFile({ hostId, cwd, ct, path, nextFileRev, quiet });
      return cf ? { file: cf, fromCache: false } : null;
    }
    const wantsDiff = isDiffTab(path);
    const diskPath = stripDiffTabPrefix(path);
    const wrapTab = <T extends OpenFile>(f: T): T => (wantsDiff ? ({ ...f, path: diffTabPath(f.path) } as T) : f);
    const applyCachedDraft = (f: OpenFile): OpenFile | null => {
      if (!isDraftRestorableFile(f)) return null;
      const d = getDirtyDraft(hostId, norm(stripDiffTabPrefix(f.path)));
      if (!d || d.draft === d.content) return null;
      return { ...f, content: d.content, draft: d.draft, modified: d.modified, size: d.size };
    };
    if (!force) {
      const hit = getCachedFile(diskPath);
      const skipSkinnyCacheForDiff =
        wantsDiff && isIpynb(diskPath) && Boolean(nbMetaRef.current.get(norm(diskPath))?.hasDetached);
      if (hit && !skipSkinnyCacheForDiff) {
        const restored = applyCachedDraft(hit);
        return restored
          ? { file: wrapTab(restored), fromCache: false }
          : { file: wrapTab(hit), fromCache: true };
      }
      if (!connected) {
        const d = getDirtyDraft(hostId, norm(diskPath));
        if (d && d.draft !== d.content) {
          return {
            file: wrapTab({ kind: 'text', path: diskPath, content: d.content, draft: d.draft, truncated: false, size: d.size, modified: d.modified, rev: nextFileRev() }),
            fromCache: false,
          };
        }
      }
    }
    try {
      let opened: OpenDiskFile | null = await readMediaDiskFile({ hostId, isLocal, diskPath, nextFileRev });
      if (!opened && isIpynb(diskPath)) {
        try {
          const r = await rpc<{ path: string; content: string; size: number; modified: number; etag: string; detachedCount?: number; hasDetached?: boolean }>(
            hostId,
            'fs.readNotebook',
            wantsDiff ? { path: diskPath, maxInlineOutputBytes: 0 } : { path: diskPath },
          );
          const cleanPath = unverbatim(r.path || diskPath);
          nbMetaRef.current.set(norm(cleanPath), {
            etag: r.etag,
            hasDetached: Boolean((r.detachedCount ?? 0) > 0 || r.hasDetached),
          });
          opened = {
            kind: 'text',
            path: cleanPath,
            content: r.content,
            draft: r.content,
            truncated: false,
            size: r.size,
            modified: r.modified,
            rev: nextFileRev(),
          };
        } catch (err) {
          if (!isUnknownMethod(err)) throw err;
          const r = await rpc<FsReadResult>(hostId, 'fs.read', { path: diskPath });
          opened = openFileFromFsRead(r, nextFileRev());
        }
      } else if (!opened) {
        const r = await rpc<FsReadResult>(hostId, 'fs.read', { path: diskPath });
        opened = openFileFromFsRead(r, nextFileRev());
      }
      putCachedFile(opened);
      if (!force) {
        const restored = applyCachedDraft(opened);
        if (restored) return { file: wrapTab(restored), fromCache: false };
      }
      return { file: wrapTab(opened), fromCache: false };
    } catch (e) {
      if (!force) {
        const d = getDirtyDraft(hostId, norm(diskPath));
        if (d && d.draft !== d.content) {
          return {
            file: wrapTab({ kind: 'text', path: diskPath, content: d.content, draft: d.draft, truncated: false, size: d.size, modified: d.modified, rev: nextFileRev() }),
            fromCache: false,
          };
        }
      }
      onError?.(e);
      if (!quiet) errorToast(e);
      return null;
    }
  };

  const readFile = async (path: string, quiet = false, force = false): Promise<OpenFile | null> =>
    (await readFileWithMeta(path, quiet, force))?.file ?? null;

  const revalidateFile = (cached: OpenDiskFile, reqPath?: string): Promise<OpenDiskFile | 'unchanged'> =>
    revalidateDiskFile({
      hostId,
      isLocal,
      cached,
      reqPath,
      nbMetaMap: nbMetaRef.current,
      nextFileRev,
      putCachedFile,
    });

  const revalidateActiveCached = async (cached: OpenDiskFile, quiet = false, reqPath?: string) => {
    try {
      const res = await revalidateFile(cached, reqPath);
      if (res === 'unchanged') return;
      const live = fileRef.current;
      if (
        !live ||
        live.path !== cached.path ||
        live.rev !== cached.rev ||
        !openTabsRef.current.includes(cached.path) ||
        isDirtyOpenFile(live) ||
        hasUnsyncedEdits()
      ) {
        return;
      }
      fileRef.current = res;
      setFile((cur) =>
        cur && cur.path === cached.path && cur.rev === cached.rev && !isDirtyOpenFile(cur) && !hasUnsyncedEdits() ? res : cur,
      );
      setSaveState(null);
      setSaveError('');
      loadGit(true);
    } catch (e) {
      dropCachedFile(stripDiffTabPrefix(reqPath ?? cached.path));
      loadGit(true);
      const live = fileRef.current;
      if (
        !live ||
        live.path !== cached.path ||
        live.rev !== cached.rev ||
        !openTabsRef.current.includes(cached.path) ||
        isDirtyOpenFile(live) ||
        hasUnsyncedEdits()
      ) {
        return;
      }
      if (!quiet) errorToast(e);
      if (!isDisconnectedOrTimeout(e)) {
        fileRef.current = null;
        setFile((cur) =>
          cur && cur.path === cached.path && cur.rev === cached.rev && !isDirtyOpenFile(cur) && !hasUnsyncedEdits() ? null : cur,
        );
      }
    }
  };
  revalidateActiveRef.current = revalidateActiveCached;

  const fallbackStreamingImage = (target: OpenImageFile): Promise<boolean> =>
    fallbackStreamingImageFile({
      hostId,
      target,
      imageFallbackTriedRef,
      treeGenRef,
      fileRef,
      openTabsRef,
      nextFileRev,
      dropCachedFile,
      putCachedFile,
      setFile,
    });

  const readFileValidated = async (path: string, quiet = false): Promise<OpenFile | null> => {
    const res = await readFileWithMeta(path, quiet, false);
    if (!res) return null;
    if (!res.fromCache || !isCacheableDiskFile(res.file)) return res.file;
    try {
      const checked = await revalidateFile(res.file, path);
      return checked === 'unchanged' ? res.file : checked;
    } catch (e) {
      dropCachedFile(path);
      if (!quiet) errorToast(e);
      return null;
    }
  };

  const nameOf = (t: string) =>
    isUntitled(t)
      ? untitledLabel(t, t === file?.path && file && hasTextBuffer(file) ? file.draft : untitled.get(t) ?? '')
      : baseName(stripDiffTabPrefix(t));

  const confirmDiscard = async () => {
    const latestDraft = flushActiveEditor();
    const cur = fileRef.current;
    if (!cur || !hasTextBuffer(cur)) return true;
    const curDraft = latestDraft ?? cur.draft;
    if (curDraft === cur.content) return true;
    const ok = await askConfirm({
      title: tx('discardChangesTo', { v: nameOf(cur.path) }),
      message: tx('unsavedEditsWillBeDiscarded'),
      okText: tx('discard'),
      danger: true,
    });
    if (ok && cur.kind !== 'untitled') deleteDirtyDraft(hostId, norm(stripDiffTabPrefix(cur.path)));
    return ok;
  };

  const diskNorm = (path: string) => norm(stripDiffTabPrefix(path));
  const gitOf = (path: string) => git?.files.get(diskNorm(path));
  const activeDiffFiles =
    diffScope === 'turn' && turnDiff
      ? turnDiff.files
      : diffScope === 'branch' && branchDiff
        ? branchDiff.files
        : git?.files;
  const diffGitOf = (path: string) => activeDiffFiles?.get(diskNorm(path));
  const diffCacheKey = (path: string) =>
    `${
      diffScope === 'turn' && activeTurnCkpt?.endRef
        ? `${activeTurnCkpt.baseRef}..${activeTurnCkpt.endRef}`
        : diffScope === 'branch'
          ? branchDiff?.mergeBase ?? 'branch'
          : 'HEAD'
    }\n${diskNorm(path)}`;
  const diffOf = (path: string): FileDiff | null => {
    const g = diffGitOf(path);
    const d = g?.diff || fileDiffs[diffCacheKey(path)];
    if (g && d) return { path: g.rel, unified: d.slice(Math.max(0, d.indexOf('@@'))) };
    return null;
  };
  const sessionDiffsOf = (path: string): FileDiff[] => (gitReady && !git ? touched.get(diskNorm(path)) ?? [] : []);
  const hasChange = (path: string) => !!diffGitOf(path) || sessionDiffsOf(path).length > 0;
  hasChangeRef.current = hasChange;
  isDeletedRef.current = (path: string) => {
    const g = diffGitOf(path);
    return !!g && gitMark(g.status)[0] === 'D';
  };

  const isDiff = isDiffTab(file?.path);
  const curDiskPath = file && isWorkspaceFileTab(file) && file.kind !== 'untitled' ? stripDiffTabPrefix(file.path) : null;
  const curKey = curDiskPath ? norm(curDiskPath) : '';
  const curDiffCacheKey = curDiskPath ? diffCacheKey(curDiskPath) : '';
  const curGit = curDiskPath ? diffGitOf(curDiskPath) : undefined;

  const wide = () => !window.matchMedia('(max-width: 900px)').matches;
  const previewFor = (path: string, at?: unknown) => {
    const dp = stripDiffTabPrefix(path);
    if (isIpynb(dp)) return setPreview(!at), setMdSplit(false);
    if (isCsv(dp)) return setPreview(!at), setMdSplit(false);
    if (isHtml(dp)) return setPreview(false), setMdSplit(false);
    if (!isMarkdown(dp)) return setPreview(false), setMdSplit(false);
    const m = lsGet<'source' | 'split' | 'preview'>('wp-md-mode', 'preview');
    setMdSplit(m === 'split' || (m === 'preview' && !!at && wide()));
    setPreview(m === 'preview' && !at);
  };
  const pickMdMode = (m: 'source' | 'split' | 'preview') => {
    flushActiveEditor();
    lsSet('wp-md-mode', m);
    setMdSplit(m === 'split');
    setPreview(m === 'preview');
  };

  useEffect(() => {
    cancelPendingNav();
  }, [file?.path, compare?.path, compare?.replace, second?.path, diffLayout, cancelPendingNav]);

  const openFileInternal = async (
    path0: string,
    diff = false,
    at?: Omit<GotoTarget, 'n'>,
    opts?: { skipHistory?: boolean; comparePath?: string; quiet?: boolean },
  ): Promise<'opened' | 'cancelled' | 'failed'> => {
    setCombinedDiffOpen(false);
    const seq = ++openSeqRef.current;
    setOpeningPath(null);
    const rawPath = unverbatim(path0);
    const isSpecial = isSideTab(rawPath) || isSubagentTab(rawPath) || isReviewTab(rawPath) || isNoteTab(rawPath) || isWebTab(rawPath) || isUntitled(rawPath) || isCommitTab(rawPath);
    const diskPath = isSpecial ? rawPath : stripDiffTabPrefix(rawPath);
    const g = isSpecial ? undefined : diffGitOf(diskPath);
    const isDel = !!g && gitMark(g.status)[0] === 'D';
    const diffScopeLoading = (diffScope === 'branch' && branchDiffLoading) || (diffScope === 'turn' && turnDiffLoading);
    const staleUncommittedDiff =
      !isSpecial &&
      isDiffTab(rawPath) &&
      diffScope === 'uncommitted' &&
      gitReady &&
      !gitLoading &&
      !isDel &&
      !hasChange(diskPath) &&
      !getDirtyDraft(hostId, norm(diskPath));
    let wantsDiffTab = false;
    if (!isSpecial) {
      if (isDiffTab(rawPath)) wantsDiffTab = !staleUncommittedDiff;
      else if (!opts?.comparePath) {
        if (isDel) wantsDiffTab = true;
        else if (diff) wantsDiffTab = !gitReady || diffScopeLoading || hasChange(diskPath);
      }
    }
    const desiredPath = isSpecial ? rawPath : wantsDiffTab ? diffTabPath(diskPath) : diskPath;
    const existingTab = openTabsRef.current.find((t) => norm(t) === norm(desiredPath));
    const path = existingTab ?? desiredPath;
    pendingOpenPathRef.current = path;
    const jump = () => at && setGoto({ ...at, n: Date.now() });
    const cur = fileRef.current;
    const curOpen = !!cur && openTabsRef.current.includes(cur.path);
    const prevPoint =
      !curOpen
        ? null
        : cur.kind === 'side' || cur.kind === 'review' || cur.kind === 'subagent' || cur.kind === 'note'
          ? { path: cur.path, line: 1, col: 0, diff: false }
          : cur.kind !== 'web' && cur.kind !== 'untitled'
            ? {
                path: cur.path,
                line: norm(curPosRef.current.path) === norm(cur.path) ? curPosRef.current.line : 1,
                col: norm(curPosRef.current.path) === norm(cur.path) ? curPosRef.current.col : 0,
                diff: isDiffTab(cur.path) || cur.kind === 'commit' || !!compareRef.current,
                side: norm(curPosRef.current.path) === norm(cur.path) ? curPosRef.current.side : undefined,
                comparePath: compareRef.current && !compareRef.current.replace ? compareRef.current.path : undefined,
              }
            : null;
    if (curOpen && norm(cur.path) === norm(path)) {
      try {
        if (staleUncommittedDiff && openTabsRef.current.includes(rawPath)) {
          commitTabs((prev) => convertDiffTabToNormal(prev, rawPath, cur.path).tabs);
        }
        const curIsDiffTab = isDiffTab(cur.path) || cur.kind === 'commit';
        if (opts?.comparePath) {
          flushActiveEditor();
          if (norm(compareRef.current?.path ?? '') !== norm(opts.comparePath)) {
            setOpeningPath(opts.comparePath);
            const cf = await readFileValidated(opts.comparePath, !!opts?.quiet);
            if (openSeqRef.current === seq) setOpeningPath(null);
            if (openSeqRef.current !== seq) return 'cancelled';
            if (!cf) {
              if (fileRef.current && !openTabsRef.current.includes(fileRef.current.path)) {
                void loadFallbackTabRef.current(openTabsRef.current.length - 1, null, !!opts?.quiet);
              }
              return 'failed';
            }
            setCompare({ path: cf.path, text: cf.kind === 'text' ? cf.content : '' });
          }
        } else if (compareRef.current) {
          flushActiveEditor();
          setCompare(null);
        }
        if (at) {
          if (!opts?.skipHistory && !navSteppingRef.current && !restoring.current && prevPoint && prevPoint.line !== at.line) {
            recordNavJump(prevPoint, {
              path: cur.path,
              line: at.line,
              col: at.col ?? 0,
              diff: curIsDiffTab || !!opts?.comparePath,
              side: at.side,
              comparePath: opts?.comparePath,
            });
          }
          curPosRef.current = { path: cur.path, line: at.line, col: at.col ?? 0, side: at.side };
          if (preview && !curIsDiffTab && !opts?.comparePath) previewFor(cur.path, at);
          jump();
        }
        if (window.matchMedia('(max-width: 760px)').matches) setTreeOpen(false);
        return 'opened';
      } finally {
        if (openSeqRef.current === seq) {
          pendingOpenPathRef.current = null;
          setOpeningPath(null);
        }
      }
    }
    try {
      if (curOpen) {
        const curDisk = isWorkspaceFileTab(cur) && cur.kind !== 'untitled' ? stripDiffTabPrefix(cur.path) : null;
        const sameUnderlyingFile = !isSpecial && !!curDisk && norm(curDisk) === norm(diskPath);
        if (cur.kind === 'untitled' || sameUnderlyingFile) flushActiveEditor();
        else if (!(await confirmDiscard())) {
          if (openSeqRef.current === seq && fileRef.current && !openTabsRef.current.includes(fileRef.current.path)) {
            void loadFallbackTabRef.current(openTabsRef.current.length - 1, null, !!opts?.quiet);
          }
          return 'cancelled';
        }
      }
      if (openSeqRef.current !== seq) return 'cancelled';
      const cachedHit = !isDel && !isSpecial ? hasCachedFile(diskPath) : false;
      if (!cachedHit && !isDel && !isSpecial) setOpeningPath(diskPath);
      let f: OpenFile | null = null;
      let openedFromCache = false;
      if (isDel) {
        f = { kind: 'deleted', path: diffTabPath(diskPath), rev: nextFileRev() };
      } else {
        const res = await readFileWithMeta(path, !!opts?.quiet);
        if (res) {
          f = res.file;
          openedFromCache = res.fromCache;
        } else if (diffScope === 'turn' && g) {
          f = { kind: 'deleted', path: diffTabPath(diskPath), rev: nextFileRev() };
        }
      }
      if (openSeqRef.current !== seq) return 'cancelled';
      if (!f) {
        if (staleUncommittedDiff && openTabsRef.current.includes(rawPath)) {
          const idx = openTabsRef.current.indexOf(rawPath);
          const rest = commitTabs(openTabsRef.current.filter((t) => t !== rawPath));
          await reconcileAfterTabClose(rest, new Set([rawPath]), idx >= 0 ? idx : rest.length - 1, null, !!opts?.quiet);
          return 'failed';
        }
        if (fileRef.current && !openTabsRef.current.includes(fileRef.current.path)) {
          void loadFallbackTabRef.current(openTabsRef.current.length - 1, null, !!opts?.quiet, new Set([path]));
        }
        return 'failed';
      }
      let nextCompare: { path: string; text: string; replace?: boolean } | null = null;
      if (opts?.comparePath) {
        const cf = await readFileValidated(opts.comparePath, !!opts?.quiet);
        if (openSeqRef.current !== seq) return 'cancelled';
        if (!cf) {
          if (fileRef.current && !openTabsRef.current.includes(fileRef.current.path)) {
            void loadFallbackTabRef.current(openTabsRef.current.length - 1, null, !!opts?.quiet, new Set([path]));
          }
          return 'failed';
        }
        nextCompare = { path: cf.path, text: cf.kind === 'text' ? cf.content : '' };
      }
      const conv =
        staleUncommittedDiff && openTabsRef.current.includes(rawPath)
          ? convertDiffTabToNormal(openTabsRef.current, rawPath, f.path)
          : null;
      const tabPath = conv ? conv.targetPath : f.path;
      const finalFile = f.path === tabPath ? f : { ...f, path: tabPath };
      const tabIsDiff = isDiffTab(tabPath) || finalFile.kind === 'commit' || !!nextCompare;
      if (
        !opts?.skipHistory &&
        !navSteppingRef.current &&
        !restoring.current &&
        finalFile.kind !== 'web' &&
        finalFile.kind !== 'untitled'
      ) {
        recordNavJump(
          prevPoint,
          finalFile.kind === 'side' || finalFile.kind === 'review' || finalFile.kind === 'subagent' || finalFile.kind === 'note'
            ? { path: tabPath, line: 1, col: 0, diff: false }
            : { path: tabPath, line: at?.line ?? 1, col: at?.col ?? 0, diff: tabIsDiff, side: at?.side, comparePath: nextCompare?.path },
        );
      }
      curPosRef.current =
        finalFile.kind === 'side' || finalFile.kind === 'review' || finalFile.kind === 'subagent' || finalFile.kind === 'note'
          ? { path: tabPath, line: 1, col: 0, side: undefined }
          : { path: tabPath, line: at?.line ?? 1, col: at?.col ?? 0, side: at?.side };
      commitFile(finalFile);
      if (conv) {
        commitTabs(conv.tabs);
      } else {
        commitTabs((t) => upsertOpenTab(t, tabPath, path));
      }
      if (isAiTab(tabPath) || isSideTab(tabPath) || isSubagentTab(tabPath) || isNoteTab(tabPath)) setTree(false);
      setSaveState(null);
      if (isDiffTab(tabPath)) {
        setPreview(false);
        setMdSplit(false);
      } else {
        previewFor(tabPath, at);
      }
      setCompare(nextCompare);
      setGoto(at ? { ...at, n: Date.now() } : null);
      if (openedFromCache && isCacheableDiskFile(finalFile)) void revalidateActiveCached(finalFile, !!opts?.quiet, tabPath);
      if (window.matchMedia('(max-width: 760px)').matches) setTreeOpen(false);
      return 'opened';
    } finally {
      if (openSeqRef.current === seq) {
        pendingOpenPathRef.current = null;
        setOpeningPath(null);
      }
    }
  };
  const openFile = async (path0: string, diff = false, at?: Omit<GotoTarget, 'n'>, quiet = false): Promise<boolean> => {
    const res = await openFileInternal(path0, diff, at, quiet ? { quiet: true } : undefined);
    return res !== 'cancelled';
  };
  const openFileRef = useRef(openFile);
  openFileRef.current = openFile;
  openFileInternalRef.current = openFileInternal;

  const {
    openWeb,
    navigateWeb,
    cleanupReviewTab,
    cleanupSideTab,
    sideTabInfo,
    sideTabLabel,
    subagentTabInfo,
    reviewTabLabel,
    loadFallbackTab,
    reconcileAfterTabClose,
    confirmLoseUnsavedTabs,
    closeRemovedTabs,
    isSameOrInside,
    confirmDeletePath,
  } = createTabSessionHelpers({
    hostId,
    sessionId,
    sessionKey,
    hostConnected,
    hostSessions,
    untitled,
    openTabsRef,
    fileRef,
    secondRef,
    compareRef,
    openSeqRef,
    pendingOpenPathRef,
    curPosRef,
    nextFileRev,
    nameOf,
    diffGitOf,
    readFileWithMeta,
    revalidateActiveCached,
    openFile,
    commitTabs,
    commitFile,
    clearActiveFile,
    setFile,
    setSecond,
    setCompare,
    setSaveState,
    setSaveError,
    setPreview,
    setMdSplit,
    setOpeningPath,
    previewFor,
    pruneNavHistory,
  });
  loadFallbackTabRef.current = loadFallbackTab;

  const revealRef = useRef(revealDir);
  revealRef.current = revealDir;
  const hostConnectedRef = useRef(hostConnected);
  hostConnectedRef.current = hostConnected;
  const openQueueRef = useRef(Promise.resolve());
  useEffect(() => {
    let active = true;
    const drain = () => {
      const reqs = takeOpenFiles(hostId, sessionId);
      if (!reqs.length) return;
      openQueueRef.current = openQueueRef.current
        .catch(() => {})
        .then(async () => {
          for (const r of reqs) {
            if (!active) return;
            let targetPath = r.path;
            if (isWebTab(targetPath) && !isAiTab(targetPath) && !openTabsRef.current.includes(targetPath)) {
              const pw = parseWebTab(targetPath);
              if (!pw.isAi && !pw.file && !pw.profileId && !pw.instance) {
                const cached = getCachedBrowserProfiles(hostId);
                const list =
                  cached.length === 0 && hostConnectedRef.current
                    ? await refreshBrowserProfiles(hostId).catch(() => [])
                    : cached;
                if (!active) return;
                targetPath = resolveBareWebTabKey(
                  targetPath,
                  () => resolveSessionWebProfileId(hostId, skey(hostId, sessionId), list),
                  openTabsRef.current,
                );
              }
            }
            if (isNoteTab(targetPath)) {
              setNoteAnchors((prev) => ({
                ...prev,
                [targetPath]: { anchor: r.noteAnchor, seq: (prev[targetPath]?.seq ?? 0) + 1 },
              }));
            }
            const isVirtual =
              isWebTab(targetPath) || isAiTab(targetPath) || isSideTab(targetPath) || isSubagentTab(targetPath) || isReviewTab(targetPath) || isNoteTab(targetPath) || isUntitled(targetPath) || isCommitTab(targetPath);
            const likelyFile = !/[\\/]$/.test(targetPath) && hasFileExt(targetPath);
            if (!r.line && !r.diff && !isVirtual && !likelyFile && (await revealRef.current(targetPath))) continue;
            const res = await openFileInternalRef.current(
              targetPath,
              !!r.diff,
              r.line ? { line: r.line, endLine: r.endLine } : undefined,
              likelyFile && !r.line && !r.diff && !isVirtual ? { quiet: true } : undefined,
            );
            if (res === 'cancelled') break;
            if (res === 'failed' && likelyFile && !r.line && !r.diff && !isVirtual) {
              if (!(await revealRef.current(targetPath))) {
                await openFileInternalRef.current(targetPath, false);
                break;
              }
            }
          }
        });
    };
    drain();
    const on = (e: Event) => {
      const d = (e as CustomEvent<{ hostId: string; sessionId: string }>).detail;
      if (d.hostId === hostId && d.sessionId === sessionId) drain();
    };
    window.addEventListener(OPEN_FILE, on);
    return () => {
      active = false;
      window.removeEventListener(OPEN_FILE, on);
    };
  }, [hostId, sessionId]);

  const { tabsRef, tabsOverflow, tabsMoreRight, measureTabs } = useTabOverflow(!!file, file?.path, tabs.length);

  // Invariant guard: never leave orphaned editor content visible once all tabs have been closed.
  useEffect(() => {
    if (tabs.length === 0 && file !== null) {
      clearActiveFile();
    }
  }, [tabs.length, file]); // eslint-disable-line react-hooks/exhaustive-deps

  const cleanupClosedNoteAndNbTabs = (closedPaths: readonly string[], remainingTabs: readonly string[]) => {
    const closedNotes = closedPaths.filter(isNoteTab);
    if (closedNotes.length) {
      setNoteAnchors((prev) => {
        let changed = false;
        const next = { ...prev };
        for (const p of closedNotes) {
          if (p in next) {
            delete next[p];
            changed = true;
          }
        }
        return changed ? next : prev;
      });
      setNoteTitles((prev) => {
        let changed = false;
        const next = { ...prev };
        for (const p of closedNotes) {
          if (p in next) {
            delete next[p];
            changed = true;
          }
        }
        return changed ? next : prev;
      });
    }
    for (const p of closedPaths) {
      if (!isDiskBackedTabKey(p)) continue;
      const dp = stripDiffTabPrefix(p);
      if (!isIpynb(dp)) continue;
      const dn = norm(dp);
      if (!remainingTabs.some((t) => isDiskBackedTabKey(t) && norm(stripDiffTabPrefix(t)) === dn)) {
        nbMetaRef.current.delete(dn);
      }
    }
  };

  const closeTab = async (path: string) => {
    const closingSet = new Set([path]);
    const curBefore = fileRef.current;
    if (curBefore?.path === path) {
      const curDisk = isWorkspaceFileTab(curBefore) && curBefore.kind !== 'untitled' ? stripDiffTabPrefix(curBefore.path) : null;
      if (curDisk && hasOtherTabForDiskPath(openTabsRef.current, closingSet, curDisk)) {
        flushActiveEditor();
      } else if (!(await confirmDiscard())) {
        return;
      }
    } else {
      if (!(await confirmLoseUnsavedTabs([path], closingSet))) return;
    }
    const latestTabs = openTabsRef.current;
    const idx = latestTabs.indexOf(path);
    const rest = idx >= 0 ? commitTabs(latestTabs.filter((t) => t !== path)) : latestTabs;
    if (idx >= 0) {
      untitled.delete(path);
      cleanupReviewTab(path);
      cleanupSideTab(path);
      cleanupClosedWebTab(hostId, path);
      cleanupClosedNoteAndNbTabs([path], rest);
      if (!standalone && isSubagentTab(path)) {
        forgetDesktopSubagentTabs(hostId, sessionId, [path]);
      }
    }
    await reconcileAfterTabClose(rest, closingSet, idx >= 0 ? idx : rest.length - 1);
  };

  const keepTabs = async (t: string, keep: string[]) => {
    const keepSet = new Set(keep);
    const closing = openTabsRef.current.filter((x) => !keepSet.has(x));
    if (!closing.length) return;
    const closingSet = new Set(closing);
    flushActiveEditor();
    if (!(await confirmLoseUnsavedTabs(closing, closingSet))) return;
    const latestTabs = openTabsRef.current;
    const actuallyClosed = latestTabs.filter((x) => closingSet.has(x));
    const rest = commitTabs(latestTabs.filter((x) => !closingSet.has(x)));
    actuallyClosed.forEach((x) => {
      untitled.delete(x);
      cleanupReviewTab(x);
      cleanupSideTab(x);
      cleanupClosedWebTab(hostId, x);
    });
    cleanupClosedNoteAndNbTabs(actuallyClosed, rest);
    if (!standalone) {
      const closedSubPaths = actuallyClosed.filter(isSubagentTab);
      if (closedSubPaths.length) forgetDesktopSubagentTabs(hostId, sessionId, closedSubPaths);
    }
    const prefIdx = rest.indexOf(t);
    await reconcileAfterTabClose(rest, closingSet, prefIdx >= 0 ? prefIdx : rest.length - 1, t);
  };
  const closeItems = (t: string) => {
    const i = tabs.indexOf(t);
    return [
      { label: tx('closeOthers'), disabled: tabs.length < 2, run: () => keepTabs(t, [t]) },
      { label: tx('closeToTheLeft'), disabled: i <= 0, run: () => keepTabs(t, tabs.slice(i)) },
      { label: tx('closeToTheRight'), disabled: i < 0 || i >= tabs.length - 1, run: () => keepTabs(t, tabs.slice(0, i + 1)) },
    ];
  };

  const [narrowViewport, setNarrowViewport] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 760px)').matches
      : false,
  );
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 760px)');
    const onChange = () => setNarrowViewport(mq.matches);
    onChange();
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, []);
  const desktop = !narrowViewport;
  const emptyPane = desktop && !file;
  const paneShown = !!file || emptyPane || combinedDiffOpen;
  useEffect(() => onFileOpen?.(paneShown), [paneShown]); // eslint-disable-line react-hooks/exhaustive-deps

  const newUntitled = () => {
    let n = 1;
    while (tabs.includes(`${UNTITLED}Untitled-${n}`)) n++;
    const t = `${UNTITLED}Untitled-${n}`;
    untitled.set(t, '');
    void openFile(t);
  };
  const newUntitledRef = useRef(newUntitled);
  newUntitledRef.current = newUntitled;
  const closeTabRef = useRef(closeTab);
  closeTabRef.current = closeTab;
  const restored = useRef(false);
  const forChanges = useRef(false);
  const restoring = useRef(false);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const syncSubagentTabsNow = (curTabs: readonly string[], curFile: OpenFile | null) => {
    if (standalone || !mountedRef.current) return;
    const openSubPaths = curTabs.filter(isSubagentTab);
    const selectedSubPath = curFile?.kind === 'subagent' && curTabs.includes(curFile.path) ? curFile.path : null;
    syncDesktopSubagentTabs(hostId, sessionId, openSubPaths, selectedSubPath);
  };
  useEffect(() => {
    if (!root || restored.current) return;
    const saved = readFilePanelTabs(sessionKey, cwd, { standalone, baseCwd, hostId, sessionId });
    const memSub = standalone ? { openedPaths: [], selectedPath: null } : getDesktopSubagentTabs(hostId, sessionId);
    const memSubTabs = memSub.openedPaths.filter((p) => {
      const parsed = parseSubagentTab(p);
      if (!parsed) return false;
      return !parsed.ownerSessionId || !rawHostSessions || hostSessions.some((s) => s.id === parsed.ownerSessionId);
    });
    if (!saved?.tabs?.length && !memSubTabs.length) {
      restored.current = true;
      return;
    }
    const r = norm(root);
    const inRoot = (p: string) => norm(p).startsWith(r + '/');
    const savedKeep = (saved?.tabs ?? [])
      .map((t) => (isSideTab(t) || isWebTab(t) || isUntitled(t) || isNoteTab(t) ? t : unverbatim(t)))
      .filter((t) => {
        if (isSideTab(t)) return hostSessions.some((s) => s.id === sideTabSession(t) && s.parentId === sessionId && (s.sideChat || !!s.review));
        if (isUntitled(t)) return untitled.has(t);
        if (isAiTab(t)) return aiTabSession(t) === sessionId;
        if (isNoteTab(t)) return parseNoteTab(t) !== null;
        if (isWebTab(t)) return !webTabFile(t) || inRoot(webTabFile(t)!);
        if (isCommitTab(t) || isReviewTab(t) || isSubagentTab(t)) return false;
        const dp = stripDiffTabPrefix(t);
        return inRoot(dp) || (isAbsPath(dp) && !isOtherSessionUpload(dp, sessionId));
      });
    const keep = [...new Set([...savedKeep, ...memSubTabs])];
    const savedCur = saved?.current
      ? isSideTab(saved.current) || isWebTab(saved.current) || isUntitled(saved.current) || isNoteTab(saved.current)
        ? saved.current
        : unverbatim(saved.current)
      : null;
    const memSubCur = memSub.selectedPath && memSubTabs.includes(memSub.selectedPath) ? memSub.selectedPath : null;
    const cur =
      memSubCur && keep.includes(memSubCur)
        ? memSubCur
        : savedCur && keep.includes(savedCur)
          ? savedCur
          : keep[keep.length - 1];
    if (!cur) {
      restored.current = true;
      return;
    }
    if (
      isDiskBackedTabKey(cur) &&
      !hostConnectedRef.current &&
      !hasCachedFile(stripDiffTabPrefix(cur)) &&
      !getDirtyDraft(hostId, norm(stripDiffTabPrefix(cur)))
    ) {
      // Defer disk-file tab restoration while offline so persisted tabs are preserved and retried on reconnect.
      return;
    }
    restored.current = true;
    const restoreSeq = openSeqRef.current;
    restoring.current = true;
    let readErr: unknown = undefined;
    readFileWithMeta(cur, true, false, (err) => {
      readErr = err;
    }).then((res) => {
      if (!mountedRef.current) return;
      restoring.current = false;
      const f = res?.file ?? null;
      if (fileRef.current) {
        if (f) {
          const resolvedKeep = replaceTabPath(keep, cur, f.path);
          const merged = commitTabs((t) => [...new Set([...resolvedKeep.filter((x) => !t.includes(x)), ...t])].slice(-30));
          syncSubagentTabsNow(merged, fileRef.current);
        } else {
          syncSubagentTabsNow(openTabsRef.current, fileRef.current);
        }
        return;
      }
      if (openSeqRef.current !== restoreSeq) {
        syncSubagentTabsNow(openTabsRef.current, fileRef.current);
        return;
      }
      if (!f) {
        if (!hostConnectedRef.current || (readErr !== undefined && isDisconnectedOrTimeout(readErr))) {
          restored.current = false;
          syncSubagentTabsNow(openTabsRef.current, fileRef.current);
          return;
        }
        const remaining = keep.filter((t) => t !== cur);
        if (!remaining.length) {
          writeFilePanelTabs(sessionKey, cwd, [], null, { standalone, baseCwd, hostId, sessionId });
          syncSubagentTabsNow(openTabsRef.current, fileRef.current);
          return;
        }
        commitTabs(remaining);
        void loadFallbackTab(remaining.length - 1, null, true);
        return;
      }
      const resolvedKeep = replaceTabPath(keep, cur, f.path);
      commitTabs(resolvedKeep);
      commitFile(f);
      if (isDiffTab(f.path)) {
        setPreview(false);
        setMdSplit(false);
      } else {
        previewFor(f.path);
      }
      if (res?.fromCache && isCacheableDiskFile(f)) void revalidateActiveCached(res.file, true, f.path);
      if (!forChanges.current) {
        if (window.matchMedia('(max-width: 760px)').matches) setTreeOpen(false);
        else if ((isAiTab(f.path) || isSideTab(f.path) || isSubagentTab(f.path) || isNoteTab(f.path)) && lsGet<boolean | null>(treeOpenKey, null) === null) setTreeOpen(false);
      }
    });
  }, [root, hostConnected]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (!restored.current || restoring.current || !root) return;
    const persistTabs = tabs.filter((t) => !isReviewTab(t) && !isSubagentTab(t));
    const persistCur =
      file?.path && !isReviewTab(file.path) && !isSubagentTab(file.path) && persistTabs.includes(file.path)
        ? file.path
        : null;
    writeFilePanelTabs(sessionKey, cwd, persistTabs, persistCur, { standalone, baseCwd, hostId, sessionId });
    syncSubagentTabsNow(tabs, file);
  }, [tabs.join('|'), file?.kind, file?.path, root, hostId, sessionId, sessionKey, cwd, baseCwd, standalone]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (!visible || file?.kind !== 'subagent') return;
    const ownerSid = subagentTabOwnerSession(file.path, sessionId);
    const tid = subagentTabTaskId(file.path);
    setDesktopActiveSubagent(hostId, ownerSid, tid);
    return () => setDesktopActiveSubagent(hostId, ownerSid, null);
  }, [hostId, sessionId, visible, file?.kind, file?.path]);

  useEffect(() => {
    if (!rawHostSessions) return;
    if (navHistRef.current.entries.some((e) => !isNavPathAvailableRef.current(e.path))) {
      pruneNavHistory((p) => isNavPathAvailableRef.current(p));
    }
    const curTabs = openTabsRef.current;
    const isDeadSide = (t: string) => isSideTab(t) && !hostSessions.some((s) => s.id === sideTabSession(t));
    const isDeadSideSubagent = (t: string) => {
      const parsed = parseSubagentTab(t);
      return !!parsed?.ownerSessionId && !hostSessions.some((s) => s.id === parsed.ownerSessionId);
    };
    const isDead = (t: string) => isDeadSide(t) || isDeadSideSubagent(t);
    const dead = curTabs.filter(isDead);
    const pending = pendingOpenPathRef.current;
    const pendingIsDead = !!pending && isDead(pending);
    if (!dead.length && !pendingIsDead) return;
    if (pendingIsDead) {
      ++openSeqRef.current;
      pendingOpenPathRef.current = null;
      setOpeningPath(null);
    }
    if (!dead.length) return;
    if (!standalone) {
      const deadSubs = dead.filter(isSubagentTab);
      if (deadSubs.length) forgetDesktopSubagentTabs(hostId, sessionId, deadSubs);
    }
    const deadSet = new Set(dead);
    const alive = commitTabs(curTabs.filter((t) => !deadSet.has(t)));
    const curFile = fileRef.current;
    if (curFile && deadSet.has(curFile.path)) {
      const deadPath = curFile.path;
      const stale = () => fileRef.current?.path !== deadPath;
      void (async () => {
        const outcome = await resolveFallbackTab<{ file: OpenFile; fromCache: boolean }>({
          getTabs: () => openTabsRef.current,
          isStale: stale,
          preferredIndex: alive.length - 1,
          load: async (target) => {
            const res = await readFileWithMeta(target, true);
            return res ? { file: res.file, fromCache: res.fromCache } : null;
          },
        });
        if (outcome.status === 'stale') return;
        if (outcome.status === 'empty') {
          clearActiveFile();
          return;
        }
        const f = outcome.value.file;
        if (f.path !== outcome.requestedPath) {
          commitTabs((prev) => replaceTabPath(prev, outcome.requestedPath, f.path));
        }
        commitFile(f);
        setCompare(null);
        setSaveState(null);
        setSaveError('');
        if (isDiffTab(f.path)) {
          setPreview(false);
          setMdSplit(false);
        } else {
          previewFor(f.path);
        }
        if (outcome.value.fromCache && isCacheableDiskFile(f)) void revalidateActiveCached(f, true, f.path);
      })();
    }
  }, [rawHostSessions, hostSessions]); // eslint-disable-line react-hooks/exhaustive-deps

  const reload = async () => {
    const target = fileRef.current;
    if (!target) return;
    const targetPath = target.path;
    const targetDiskPath = stripDiffTabPrefix(targetPath);
    const targetRev = target.rev;
    dropCachedFile(targetDiskPath);
    deleteDirtyDraft(hostId, norm(targetDiskPath));
    const f = await readFile(targetPath, false, true);
    if (!f) return;
    const live = fileRef.current;
    if (!live || live.path !== targetPath || live.rev !== targetRev || !openTabsRef.current.includes(targetPath)) return;
    const normalized = f.path === targetPath ? f : { ...f, path: targetPath };
    commitFile(normalized);
    setSaveState(null);
    setSaveError('');
    toast(tx('reloadedFromDisk', { v: baseName(targetDiskPath) }));
  };

  const save = async (overwrite = false) => {
    const f0 = fileRef.current;
    if (!f0 || !openTabsRef.current.includes(f0.path)) return;
    const latestDraft = flushActiveEditor();
    const f = fileRef.current;
    if (!f || !openTabsRef.current.includes(f.path)) return;
    const draftText = latestDraft ?? (hasTextBuffer(f) ? f.draft : '');
    if (!connected) {
      if (f && (f.kind === 'untitled' || (f.kind === 'text' && draftText !== f.content))) toast(tx('hostOfflineSaveDisabled'), 'error');
      return;
    }
    if (f?.kind === 'untitled') {
      return saveState === 'saving'
        ? undefined
        : saveUntitledDiskFile({
            hostId,
            root,
            f: { ...f, draft: draftText },
            untitled,
            openTabsRef,
            fileRef,
            rel,
            readFile,
            flushActiveEditor,
            commitTabs,
            nextFileRev,
            setFile,
            setSaveState,
            refreshTree,
          });
    }
    if (!f || f.kind !== 'text' || draftText === f.content || saveState === 'saving') return;
    const targetPath = f.path;
    const targetDiskPath = stripDiffTabPrefix(f.path);
    const targetRev = f.rev;
    setSaveState('saving');
    try {
      let r: { modified: number; size: number; etag?: string };
      if (isIpynb(targetDiskPath)) {
        try {
          const prevNb = nbMetaRef.current.get(norm(targetDiskPath));
          r = await rpc<{ modified: number; size: number; etag?: string }>(hostId, 'fs.writeNotebook', {
            path: targetDiskPath,
            content: draftText,
            expectedEtag: overwrite ? undefined : prevNb?.etag,
          });
          if (r.etag) {
            nbMetaRef.current.set(norm(targetDiskPath), {
              etag: r.etag,
              hasDetached: Boolean(prevNb?.hasDetached && draftText.includes('__yiOutputRef')),
            });
          }
        } catch (err) {
          if (!isUnknownMethod(err)) throw err;
          r = await rpc<{ modified: number; size: number }>(hostId, 'fs.write', {
            path: targetDiskPath,
            content: draftText,
            expectModified: overwrite ? undefined : f.modified,
            expectSize: overwrite ? undefined : f.size,
          });
        }
      } else {
        r = await rpc<{ modified: number; size: number }>(hostId, 'fs.write', {
          path: targetDiskPath,
          content: draftText,
          expectModified: overwrite ? undefined : f.modified,
          expectSize: overwrite ? undefined : f.size,
        });
      }
      deleteDirtyDraft(hostId, norm(targetDiskPath));
      putCachedFile({ ...f, path: targetDiskPath, content: draftText, draft: draftText, modified: r.modified, size: r.size });
      const live = fileRef.current;
      const stillActive =
        !!live &&
        live.kind === 'text' &&
        live.path === targetPath &&
        live.rev === targetRev &&
        openTabsRef.current.includes(targetPath);
      if (stillActive) {
        fileRef.current = { ...live, content: draftText, modified: r.modified, size: r.size };
        setFile((cur) =>
          cur && cur.kind === 'text' && cur.path === targetPath && cur.rev === targetRev
            ? { ...cur, content: draftText, modified: r.modified, size: r.size }
            : cur,
        );
        setSaveState(null);
      }
      loadGit(true);
      toast(tx('saved', { v: baseName(targetDiskPath) }));
    } catch (e) {
      const msg = trErr(e);
      const conflict = isConflict(e);
      if (openTabsRef.current.includes(targetPath) && fileRef.current?.path === targetPath && fileRef.current?.rev === targetRev) {
        setSaveError(msg);
        setSaveState(conflict ? 'conflict' : 'error');
      }
      if (!conflict) errorToast(e);
    }
  };

  const saveRef = useRef(save);
  saveRef.current = save;

  const handleNotebookSave = useCallback(() => {
    void saveRef.current();
  }, []);

  const handleNotebookLoadOutput = useCallback(
    async (ref: { id: string; sha256?: string }) => {
      const cur = fileRef.current;
      if (!cur || !isWorkspaceFileTab(cur) || cur.kind === 'untitled') return null;
      const dp = stripDiffTabPrefix(cur.path);
      const nbMeta = nbMetaRef.current.get(norm(dp));
      return rpc<{ value: unknown; mime: string }>(hostId, 'fs.readNotebookOutput', {
        path: dp,
        refId: ref.id,
        expectedEtag: nbMeta?.etag,
        expectedSha256: ref.sha256,
      });
    },
    [hostId],
  );

  const handleNotebookLoadFullRaw = useCallback(async () => {
    const cur = fileRef.current;
    if (!cur || !isWorkspaceFileTab(cur) || cur.kind === 'untitled') return null;
    const dp = stripDiffTabPrefix(cur.path);
    try {
      const r = await rpc<{ content: string; etag?: string; detachedCount?: number }>(hostId, 'fs.readNotebook', {
        path: dp,
        maxInlineOutputBytes: 0,
      });
      if (r.etag) {
        const prevMeta = nbMetaRef.current.get(norm(dp));
        nbMetaRef.current.set(norm(dp), {
          etag: r.etag,
          hasDetached: prevMeta?.hasDetached ?? Boolean((r.detachedCount ?? 0) > 0),
        });
      }
      return r.content;
    } catch (err) {
      if (!isUnknownMethod(err)) throw err;
      const r = await rpc<FsReadResult>(hostId, 'fs.read', { path: dp });
      return r.content ?? null;
    }
  }, [hostId]);

  const handleNotebookConflictReload = useCallback(() => {
    const cur = fileRef.current;
    if (!cur || cur.kind !== 'text') return;
    if (isDirtyOpenFile(cur) || hasUnsyncedEdits()) {
      setSaveState('conflict');
      return;
    }
    dropCachedFile(stripDiffTabPrefix(cur.path));
    void revalidateActiveRef.current(cur, false, cur.path);
  }, []);

  const handleNotebookOpenNoteLink = useCallback(
    (vaultId: string, notePath: string, anchor?: string, opts?: { newView?: boolean }) => {
      if (opts?.newView || !sessionId) {
        navigate({ kind: 'notes', vaultId, path: notePath, anchor, src: effectiveNotesSrc() || undefined });
        return;
      }
      openFileInPanel(
        hostId,
        sessionId,
        noteTabPath(vaultId, notePath),
        anchor ? { noteAnchor: anchor } : undefined,
      );
    },
    [hostId, sessionId],
  );

  const prevStatus = useRef(status);
  useEffect(() => {
    const was = prevStatus.current;
    prevStatus.current = status;
    if (!(was === 'running' || was === 'waiting-permission') || status === 'running') return;
    refreshTree();
    const f = fileRef.current;
    if (f && openTabsRef.current.includes(f.path) && !isDirtyOpenFile(f) && !hasUnsyncedEdits() && isReloadableTextDiskTab(f)) {
      const fDiskPath = stripDiffTabPrefix(f.path);
      const prevNbEtag = isIpynb(fDiskPath) ? nbMetaRef.current.get(norm(fDiskPath))?.etag : undefined;
      dropCachedFile(fDiskPath);
      readFileWithMeta(f.path, true, true)
        .then((res) => {
          const nextF = res?.file;
          if (!nextF || (nextF.kind !== 'text' && nextF.kind !== 'binary')) return;
          const nextNbEtag = isIpynb(fDiskPath) ? nbMetaRef.current.get(norm(fDiskPath))?.etag : undefined;
          const unchanged =
            nextF.kind === f.kind &&
            nextF.modified === f.modified &&
            nextF.size === f.size &&
            prevNbEtag === nextNbEtag &&
            (f.kind === 'text' && nextF.kind === 'text'
              ? nextF.content === f.content && nextF.truncated === f.truncated && !!nextF.notUtf8 === !!f.notUtf8
              : true);
          if (unchanged) return;
          const live = fileRef.current;
          if (
            !live ||
            live.path !== f.path ||
            live.rev !== f.rev ||
            !openTabsRef.current.includes(f.path) ||
            isDirtyOpenFile(live) ||
            hasUnsyncedEdits()
          ) {
            return;
          }
          fileRef.current = nextF;
          setFile((cur) =>
            cur && cur.path === f.path && cur.rev === f.rev && !isDirtyOpenFile(cur) && !hasUnsyncedEdits() ? nextF : cur,
          );
        })
        .catch(() => {});
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [status]);

  const closePanel = async () => {
    const cur = fileRef.current;
    if (!cur || !openTabsRef.current.includes(cur.path)) {
      onClose();
      return;
    }
    if (cur.kind === 'untitled') {
      flushActiveEditor();
      onClose();
      return;
    }
    const latestDraft = flushActiveEditor();
    const afterFlush = fileRef.current;
    if (!afterFlush || afterFlush.kind !== 'text') {
      onClose();
      return;
    }
    const curDraft = latestDraft ?? afterFlush.draft;
    if (curDraft === afterFlush.content) {
      onClose();
      return;
    }
    const targetPath = afterFlush.path;
    const targetRev = afterFlush.rev;
    const ok = await askConfirm({
      title: tx('discardChangesTo', { v: nameOf(targetPath) }),
      message: tx('unsavedEditsWillBeDiscarded'),
      okText: tx('discard'),
      danger: true,
    });
    if (!ok) return;
    deleteDirtyDraft(hostId, norm(stripDiffTabPrefix(targetPath)));
    const nextRev = nextFileRev();
    const live = fileRef.current;
    if (live && live.kind === 'text' && live.path === targetPath && live.rev === targetRev) {
      fileRef.current = { ...live, draft: live.content, rev: nextRev };
      setSaveState(null);
      setSaveError('');
    }
    setFile((c) =>
      c && c.kind === 'text' && c.path === targetPath && c.rev === targetRev ? { ...c, draft: c.content, rev: nextRev } : c,
    );
    onClose();
  };

  // ---------- New, rename, delete ----------

  const create = async (dir: string, kind: 'file' | 'dir') => {
    const name = await askText({ title: kind === 'file' ? tx('newFile') : tx('newFolder'), label: dir, placeholder: tx('name') });
    if (!name?.trim()) return;
    const path = join(dir, name.trim());
    try {
      if (kind === 'file') await rpc(hostId, 'fs.write', { path, content: '', createOnly: true });
      else await rpc(hostId, 'fs.mkdir', { path });
      if (dir !== root) setExpanded((s) => new Set(s).add(dir));
      await load(dir);
      void loadGit(false);
      if (kind === 'file') void openFile(path);
    } catch (e) {
      errorToast(e);
    }
  };

  const rename = async (path: string) => {
    const old = baseName(path);
    const name = await askText({ title: tx('rename'), value: old });
    if (!name?.trim() || name.trim() === old) return;
    const to = join(parentOf(path), name.trim());
    try {
      await rpc(hostId, 'fs.rename', { from: path, to });
      clearFileCache();
      const sep = sepOf(path);
      const move = (p: string) => (p === path ? to : p.startsWith(path + sep) ? to + p.slice(path.length) : p);
      const moveTab = (t: string) => {
        if (isDiffTab(t)) {
          const inner = stripDiffTabPrefix(t);
          const movedInner = move(inner);
          return movedInner === inner ? t : diffTabPath(movedInner);
        }
        const f = isWebTab(t) ? webTabFile(t) : null;
        return f ? (move(f) === f ? t : t.slice(0, t.length - f.length) + move(f)) : isWebTab(t) ? t : move(t);
      };
      commitTabs((t) => t.map(moveTab));
      const curMoved = fileRef.current;
      if (curMoved && moveTab(curMoved.path) !== curMoved.path) {
        fileRef.current = { ...curMoved, path: moveTab(curMoved.path) };
      }
      setFile((cur) => (cur && moveTab(cur.path) !== cur.path ? { ...cur, path: moveTab(cur.path) } : cur));
      const oldNorm = norm(path);
      const newNorm = norm(to);
      let nbMetaChanged = false;
      const migratedNbMeta = new Map<string, NbMetaEntry>();
      for (const [k, v] of nbMetaRef.current.entries()) {
        if (k === oldNorm) {
          migratedNbMeta.set(newNorm, v);
          nbMetaChanged = true;
        } else if (k.startsWith(oldNorm + '/')) {
          migratedNbMeta.set(newNorm + k.slice(oldNorm.length), v);
          nbMetaChanged = true;
        } else {
          migratedNbMeta.set(k, v);
        }
      }
      if (nbMetaChanged) nbMetaRef.current = migratedNbMeta;
      const moved = [...expandedRef.current].filter((d) => move(d) !== d).map(move);
      setExpanded((x) => new Set([...x].map(move)));
      await load(parentOf(path));
      for (const d of moved) void load(d, true);
      void loadGit(false);
    } catch (err) {
      errorToast(err);
    }
  };

  const remove = async (path: string, isDir: boolean) => {
    if (!(await confirmDeletePath(path, isDir))) return;
    try {
      await rpc(hostId, 'fs.delete', isDir ? { path, recursive: true } : { path });
      if (isDir) clearFileCache();
      else dropCachedFile(path);
      await closeRemovedTabs(isDir ? (p) => isSameOrInside(p, path) : (p) => norm(p) === norm(path));
      if (isDir) {
        setExpanded((x) => new Set([...x].filter((d) => !isSameOrInside(d, path))));
        setKids((k) => {
          const next = { ...k };
          for (const key of Object.keys(next)) {
            if (isSameOrInside(key, path)) delete next[key];
          }
          return next;
        });
      }
      refreshTree();
      if (diffScope === 'branch') loadBranchDiff();
    } catch (err) {
      errorToast(err);
    }
  };

  const copy = async (text: string, ok: string = tx('pathCopied')) => toast((await writeClipboard(text)) ? ok : tx('couldNotCopy'));
  const copyRef = async (path: string, isDir: boolean) => {
    const r = rel(path) + (isDir ? '/' : '');
    if (!(await writeClipboard(r))) return toast(tx('couldNotCopy'));
    setCopiedRef({ plain: r, ref: `@${r} ` });
    toast(standalone ? tx('relativePathCopied') : tx('copiedPasteInTheInput'));
  };
  const addToChat = (path: string, isDir: boolean) => {
    const refPath = isOtherWorktree ? path : rel(path);
    window.dispatchEvent(new CustomEvent(INSERT_COMPOSER, { detail: { sessionId, text: `@${refPath}${isDir ? '/' : ''} ` } }));
    if (window.matchMedia('(max-width: 760px)').matches) {
      onClose();
      toast(tx('addedToInput'));
    }
  };

  // ---------- Computed file lists & Git / Review derived state ----------

  const uncommittedKeys = useMemo(() => {
    if (!root || !git) return [];
    const r = norm(root);
    return [...git.files.keys()].filter((k) => k.startsWith(r + '/'));
  }, [git, root]);
  const branchKeys = useMemo(() => {
    if (!root || !branchDiff) return [];
    const r = norm(root);
    return [...branchDiff.files.keys()].filter((k) => k.startsWith(r + '/'));
  }, [branchDiff, root]);
  const turnKeys = useMemo(() => {
    if (!root || !turnDiff) return [];
    const r = norm(root);
    return [...turnDiff.files.keys()].filter((k) => k.startsWith(r + '/'));
  }, [turnDiff, root]);
  const activeChangesGit: GitInfo | null = useMemo(() => {
    if (diffScope === 'turn' && turnDiff && git) return { ...git, files: turnDiff.files, total: turnDiff.total };
    if (diffScope === 'branch' && branchDiff && git) return { ...git, files: branchDiff.files, total: branchDiff.total };
    return git;
  }, [diffScope, turnDiff, branchDiff, git]);
  const allChanged = useMemo(() => {
    if (!root) return [];
    if (diffScope === 'turn' && git) return turnKeys;
    if (diffScope === 'branch' && git) return branchKeys;
    const keys = git ? uncommittedKeys : gitReady ? [...touched.keys()] : [];
    const r = norm(root);
    return keys.filter((k) => k.startsWith(r + '/'));
  }, [diffScope, git, turnKeys, branchKeys, uncommittedKeys, gitReady, touched, root]);
  const changed = useMemo(() => {
    if (!root) return [];
    const r = norm(root);
    return allChanged.map((k) => (activeChangesGit?.files.get(k)?.path.replace(/\\/g, '/') ?? k).slice(r.length + 1));
  }, [allChanged, root, activeChangesGit]);
  const totals = useMemo(() => {
    let a = 0, d = 0, any = false;
    for (const k of allChanged) {
      const f = activeChangesGit?.files.get(k);
      if (f?.added != null || f?.deleted != null) any = true;
      a += f?.added ?? 0;
      d += f?.deleted ?? 0;
    }
    return any ? { a, d } : null;
  }, [allChanged, activeChangesGit]);

  const refreshGitAll = (withDetails = true) => {
    refreshTree();
    loadWorktrees(withDetails);
    void loadBranches();
    setDockPreviewTick((n) => n + 1);
    if (diffScope === 'branch') loadBranchDiff();
  };

  const {
    pushing,
    fetching,
    gitBusy,
    discarding,
    discardingRef,
    uncommittedInDir,
    discardFile,
    discardFolder,
    discardAllUncommitted,
    discardRow,
    doPush,
    doFetch,
    doPull,
    switchWorktree,
    checkoutBranch,
    createBranch,
    doOpenBranchInWorktree,
    doAbortConflict,
    resolveConflictsWithAi,
    doCompareBranch,
    doRenameBranch,
    doDeleteBranch,
    doDeleteWorktree,
    doCleanupMergedWorktrees,
  } = useGitActions({
    hostId,
    cwd,
    baseCwd,
    sessionKey,
    standalone,
    viewKey,
    git,
    worktrees,
    hostSessions,
    diffScope,
    uncommittedKeys,
    bwOpen,
    conflictStatus,
    fileRef,
    openTabsRef,
    onSwitchCwd,
    setNewWorktree,
    setConflictStatus,
    setPrRefreshTick,
    setDockPreviewTick,
    setView,
    setBranchBase,
    setDiffScope,
    setCompare,
    setSaveState,
    gitOf,
    confirmDiscard,
    clearFileCache,
    closeRemovedTabs,
    commitTabs,
    commitFile,
    readFile,
    previewFor,
    refreshTree,
    refreshGitAll,
    loadWorktrees,
    loadBranches,
    loadBranchDiff,
  });

  const prevGitHeadRef = useRef<string | null | undefined>(git?.head);
  useEffect(() => {
    if (diffScope !== 'uncommitted' || !gitReady || gitLoading || discarding || discardingRef.current) return;
    const headChanged = prevGitHeadRef.current !== undefined && git?.head !== prevGitHeadRef.current;
    prevGitHeadRef.current = git?.head;
    if (headChanged) {
      const curPath = fileRef.current?.path;
      const curTabs = openTabsRef.current;
      const staleBgDiffs = curTabs.filter((t) => {
        if (t === curPath || !isDiffTab(t) || hasChange(t)) return false;
        const dp = stripDiffTabPrefix(t);
        if (getDirtyDraft(hostId, norm(dp))) return false;
        return curTabs.some((o) => !isDiffTab(o) && isDiskBackedTabKey(o) && norm(o) === norm(dp));
      });
      if (staleBgDiffs.length) {
        const drop = new Set(staleBgDiffs);
        commitTabs((prev) => prev.filter((t) => !drop.has(t)));
      }
    }
    const cur = fileRef.current;
    if (!cur || !openTabsRef.current.includes(cur.path) || !isDiffTab(cur.path) || dirty || hasUnsyncedEdits() || hasChange(cur.path)) return;
    const curTab = cur.path;
    const curRev = cur.rev;
    const diskPath = stripDiffTabPrefix(curTab);
    if (cur.kind === 'deleted') {
      let alive = true;
      void readFileWithMeta(diskPath, true, true).then((res) => {
        if (!alive) return;
        const live = fileRef.current;
        if (!live || live.path !== curTab || live.rev !== curRev || !openTabsRef.current.includes(curTab)) return;
        if (res) {
          const { tabs: nextTabs, targetPath } = convertDiffTabToNormal(openTabsRef.current, curTab, res.file.path);
          commitTabs(nextTabs);
          const nextFile = res.file.path === targetPath ? res.file : { ...res.file, path: targetPath };
          commitFile(nextFile);
          setCompare(null);
          setSaveState(null);
          setSaveError('');
          previewFor(targetPath);
        } else {
          const idx = openTabsRef.current.indexOf(curTab);
          const rest = commitTabs(openTabsRef.current.filter((t) => t !== curTab));
          void reconcileAfterTabClose(rest, new Set([curTab]), idx >= 0 ? idx : rest.length - 1, null, true);
        }
      });
      return () => {
        alive = false;
      };
    }
    const { tabs: nextTabs, targetPath } = convertDiffTabToNormal(openTabsRef.current, curTab, diskPath);
    commitTabs(nextTabs);
    commitFile({ ...cur, path: targetPath });
    setCompare(null);
    previewFor(targetPath);
  }, [git, diffScope, gitReady, gitLoading, discarding, file?.path, dirty]); // eslint-disable-line react-hooks/exhaustive-deps

  const openCommit = (pushDefault = preferCommitPush) => {
    if (!branchesInfo) void loadBranches();
    setCommitDefaultPush(pushDefault);
    setCommitOpen(true);
  };
  const toggleBwPopover = () => {
    if (bwOpen) {
      setBwOpen(false);
      return;
    }
    setBwOpen(true);
    setBranchesLoading(true);
    loadWorktrees(true);
    void loadBranches().finally(() => setBranchesLoading(false));
  };
  const openNewWorktree = (base?: string) => {
    setNewWtBase(base ?? null);
    setNewWtOpen(true);
  };
  const effDefaultBranch = branchesInfo?.defaultBranch || wtDefaultBranch || '';
  const openMergeDialog = (preset: MergeDialogPreset) => {
    setMergePreset(preset);
    loadWorktrees(true);
    void loadBranches();
  };

  // ---------- Download, open in system, side-by-side, compare ----------
  const download = (path: string) => downloadDiskFile(hostId, path);
  const openNative = (path: string, reveal: boolean) =>
    rpc(hostId, 'fs.open', { path, reveal }).catch((e) =>
      errorToast(isUnknownMethod(e) ? tx('daemonIsTooOldRestart') : e),
    );
  const nativeItems = (path: string): MenuItem[] =>
    isLocal
      ? [
          { label: tx('openWithDefaultApp'), icon: 'external', run: () => openNative(path, false) },
          { label: tx('showInFileManager'), icon: 'folder', run: () => openNative(path, true) },
        ]
      : [];

  const openSecond = async (path: string) => {
    const dp = stripDiffTabPrefix(path);
    if (!file) return openFile(dp);
    if (norm(dp) === norm(stripDiffTabPrefix(file.path))) return;
    const f = await readFileValidated(dp);
    if (!f) return;
    setSecond(f);
    setTreeOpen(false);
  };
  const compareWith = async (path: string) => {
    const dp = stripDiffTabPrefix(path);
    if (!file || norm(dp) === norm(stripDiffTabPrefix(file.path))) return;
    if (!hasTextBuffer(file)) return toast(tx('currentFileIsNotText'));
    const f = await readFileValidated(dp);
    if (!f) return;
    if (f.kind !== 'text') return toast(tx('isNotATextFile', { v: baseName(dp) }));
    flushActiveEditor();
    setCompare({ path: dp, text: f.content });
  };

  const dragRow = (e: React.DragEvent, r: TreeRow) => {
    e.dataTransfer.setData(DRAG_REF, `@${rel(r.path)}${r.isDir ? '/' : ''} `);
    e.dataTransfer.setData('text/plain', r.path);
    e.dataTransfer.effectAllowed = 'copy';
  };

  const toggleWrap = () => {
    lsSet('wp-wrap', !wrap);
    setWrap(!wrap);
  };
  const displayRefPath = (targetPath: string, commitHash?: string) => {
    if (commitHash) return targetPath;
    if (isUntitled(targetPath)) return nameOf(targetPath);
    return isOtherWorktree ? targetPath : rel(targetPath);
  };
  const pushContextRef = (
    targetPath: string,
    snip: { kind: 'diff' | 'code'; fromLine: number; toLine: number; added?: number; deleted?: number; content: string },
    commitHash?: string,
  ) => {
    if (standalone) return;
    const unt = isUntitled(targetPath);
    const displayPath = displayRefPath(targetPath, commitHash);
    addContextRefToChat(sessionId, {
      kind: snip.kind,
      path: displayPath,
      commit: commitHash,
      untitled: unt || undefined,
      fromLine: snip.fromLine,
      toLine: snip.toLine,
      added: snip.added,
      deleted: snip.deleted,
      content: snip.content,
    });
    toast(tx('addedToInput'));
    if (window.matchMedia('(max-width: 760px)').matches) onClose();
  };
  const pushReviewComment = (
    targetPath: string,
    snip: { kind: 'diff' | 'code'; fromLine: number; toLine: number; side?: 'a' | 'b' | 'del-file'; added?: number; deleted?: number; content: string },
    comment: string,
    commitHash?: string,
  ) => {
    if (standalone) return;
    const unt = isUntitled(targetPath);
    const displayPath = displayRefPath(targetPath, commitHash);
    addContextRefToChat(
      sessionId,
      {
        kind: 'review',
        path: displayPath,
        commit: commitHash,
        untitled: unt || undefined,
        fromLine: snip.fromLine,
        toLine: snip.toLine,
        diffSide: snip.side === 'a' ? 'a' : undefined,
        added: snip.added,
        deleted: snip.deleted,
        comment,
        content: snip.content,
      },
      { focus: false },
    );
    toast(tx('reviewCommentAdded'));
  };

  const editorMenu = (path: string, commitHash?: string) =>
    buildEditorContextMenu(path, commitHash, {
      standalone: !!standalone,
      wrap,
      nameOf,
      rel,
      onOpenQuick: openQuick,
      onPushContextRef: pushContextRef,
      onAddToChat: addToChat,
      onCopy: (text) => void copy(text),
      onToggleWrap: toggleWrap,
    });
  const tabsMenu = (e: React.MouseEvent<HTMLElement>) =>
    openTabsOverflowMenu(e, {
      hostId,
      tabs,
      activeFilePath: file?.path,
      noteTitles,
      sideTabInfo,
      sideTabLabel,
      subagentTabInfo,
      reviewTabLabel,
      nameOf,
      rel,
      onOpenFile: (p) => void openFile(p),
    });
  const openPlusMenu = (e: React.MouseEvent<HTMLElement>) =>
    openPanelPlusMenu(e, {
      hostId,
      canSideChat,
      sessInfo,
      hasFile: !!file,
      onOpenWeb: () => openWeb(),
      onNewUntitled: () => newUntitled(),
    });
  const rowMenu = (ev: React.MouseEvent, r: TreeRow) =>
    openTreeRowMenu(ev, r, {
      file,
      view,
      standalone: !!standalone,
      wide,
      gitOf,
      diffGitOf,
      hasChange,
      uncommittedInDir,
      rel,
      nameOf,
      nativeItems,
      onToggle: toggle,
      onOpenFile: (p, diff) => void openFile(p, diff),
      onFindInFolder: (rp) => {
        pickView('search');
        setGrepInclude({ value: `./${rp}`, n: Date.now() });
      },
      onOpenWebFile: (p) => openWeb(`file:${p}`),
      onOpenSecond: (p) => void openSecond(p),
      onCompareWith: (p) => void compareWith(p),
      onAddToChat: addToChat,
      onCopyRef: (p, isDir) => void copyRef(p, isDir),
      onDownload: (p) => void download(p),
      onCopy: (text) => void copy(text),
      onCreate: (dir, kind) => void create(dir, kind),
      onDiscardFile: discardFile,
      onDiscardFolder: discardFolder,
      onRename: (p) => void rename(p),
      onRemove: (p, isDir) => void remove(p, isDir),
    });
  const fileMenu = (e: React.MouseEvent<HTMLElement>) =>
    openActiveFileMenu(e, {
      file,
      dirty,
      wrap,
      hidden,
      root,
      cwd,
      standalone: !!standalone,
      hasChange,
      rel,
      nativeItems,
      onOpenQuick: openQuick,
      onOpenFile: (p, diff) => void openFile(p, diff),
      onSave: () => void save(),
      onDownload: (p) => void download(p),
      onCopy: (text, ok) => void copy(text, ok),
      onAddToChat: addToChat,
      onCopyRef: (p, isDir) => void copyRef(p, isDir),
      onToggleWrap: toggleWrap,
      onConfirmDiscardAndReload: () =>
        void confirmDiscard().then((ok) => {
          if (ok) void reload();
        }),
      onReload: () => void reload(),
      onRename: (p) => void rename(p),
      onToggleHidden: toggleHidden,
    });
  const conflictMenu = (e: React.MouseEvent<HTMLElement>) =>
    openConflictResolveMenu(e, {
      onReload: () => void reload(),
      onOverwriteSave: () => void save(true),
    });

  usePanelShortcuts({
    visible,
    hostId,
    sessionId,
    fileRef,
    openTabsRef,
    mruTabsRef,
    stepHistoryRef,
    openFileInternalRef,
    newUntitledRef,
    closeTabRef,
    openQuick,
  });

  const dragTree = (e: React.PointerEvent<HTMLDivElement>) => {
    const w0 = Math.round(sideRef.current?.getBoundingClientRect().width ?? treeW);
    const bodyW = bodyRef.current?.clientWidth ?? 0;
    const max = bodyW > 0 ? Math.min(TREE_MAX, Math.max(TREE_MIN, bodyW - MAIN_MIN)) : TREE_MAX;
    const min = Math.min(TREE_MIN, max);
    beginWidthDrag(e, {
      initialWidth: w0,
      min,
      max,
      onMove: setTreeW,
      onEnd: (w) => lsSet('wp-tree-w', w),
      cleanupRef: dragCleanupRef,
    });
  };

  // ---------- Active review state & changes rows ----------
  const {
    reviewRelOf,
    knownReviewFiles,
    activeReviewSnapshot,
    activeReviewThreads,
    activeReviewStream,
    activeReviewPendingPerms,
    answerActiveReviewPerm,
    activeDispositions,
    fileIssueBadges,
    activeReviewTotals,
    reviewCleanCheck,
  } = useActiveReviewState({
    hostId,
    cwd,
    root,
    connected,
    changed,
    activeReviewId,
    activeReviewInfo,
    activeReviewMeta,
    activeReviewBusy,
    activeReviewData,
    reviewVer,
  });

  const displayedChanged = useMemo(() => {
    if (!reviewOnlyFilter || !activeReviewId) return changed;
    return changed.filter((r) => (fileIssueBadges.get(r)?.total ?? 0) > 0);
  }, [changed, reviewOnlyFilter, activeReviewId, fileIssueBadges]);
  const cRows = useMemo(() => (root ? searchRows(root, displayedChanged, collapsed) : []), [root, displayedChanged, collapsed]);

  const treeKey = (e: React.KeyboardEvent) =>
    handleTreeKeyboardEvent(e, {
      lastRowRef: lastRow,
      treeBoxRef: treeBox,
      view,
      q,
      rows,
      sRows,
      cRows,
      focusKey,
      activePath: curDiskPath ?? file?.path,
      setFocusKey,
      onCopyRef: (p, isDir) => void copyRef(p, isDir),
      onToggle: toggle,
      onToggleCollapsed: toggleCollapsed,
      onOpenFile: (p, diff) => void openFile(p, diff),
      onRename: (p) => void rename(p),
      onRemove: (p, isDir) => void remove(p, isDir),
    });

  const autoOpenTurnRef = useRef<number | null>(null);
  useEffect(() => {
    const take = () => {
      if (!takeOpenChanges(hostId, sessionId)) return;
      const reqTurn = takeOpenTurn(hostId, sessionId);
      forChanges.current = true;
      setCombinedDiffOpen(false);
      pickView('changes');
      if (reqTurn != null) {
        autoOpenTurnRef.current = reqTurn;
        setSelectedTurn(reqTurn);
        setDiffScope('turn');
      }
      setTree(true);
      loadGit();
    };
    take();
    const on = (e: Event) => {
      const d = (e as CustomEvent<{ hostId: string; sessionId: string; cwd?: string; turn?: number }>).detail;
      if (d.hostId !== hostId || d.sessionId !== sessionId) return;
      const targetCwd = d.cwd || defaultCwd || baseCwd;
      if (targetCwd && norm(targetCwd) !== norm(cwd)) return;
      take();
    };
    window.addEventListener(OPEN_CHANGES, on);
    return () => window.removeEventListener(OPEN_CHANGES, on);
  }, [hostId, sessionId, cwd, defaultCwd, baseCwd, loadGit]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (autoOpenTurnRef.current == null || diffScope !== 'turn' || !activeTurnCkpt || activeTurnCkpt.turn !== autoOpenTurnRef.current) return;
    if (!turnDiff || turnDiff.endRef !== activeTurnCkpt.endRef || !turnDiff.files.size) return;
    autoOpenTurnRef.current = null;
    const first = [...turnDiff.files.values()][0];
    if (first) void openFileRef.current(first.path, true);
  }, [diffScope, activeTurnCkpt, turnDiff]);

  const showTree = treeOpen || (!file && !combinedDiffOpen);
  const pageVisible = usePageVisible();
  const pendingReviewOpenRef = useRef<{ reviewSid: string; relPath: string; line?: number; targetCwd: string } | null>(null);
  const openReviewFileRef = useRef<(reviewSid: string, relPath: string, line?: number) => void>(() => {});
  useEffect(() => {
    const req = pendingReviewOpenRef.current;
    if (!req || norm(cwd) !== norm(req.targetCwd)) return;
    const cachedGit = gitCache.get(gitKey(hostId, cwd))?.git ?? null;
    const matchesCwd = (g: GitInfo | null) => !!g && (norm(cwd) === norm(g.repo) || norm(cwd).startsWith(norm(g.repo) + '/'));
    if (!matchesCwd(git) && !matchesCwd(cachedGit) && (gitLoading || gitInFlightRef.current !== null)) return;
    pendingReviewOpenRef.current = null;
    openReviewFileRef.current(req.reviewSid, req.relPath, req.line);
  }, [hostId, cwd, git, gitLoading]);

  useBack(visible && !!file && !treeOpen && narrowViewport, () => setTreeOpen(true));
  useBack(visible && combinedDiffOpen, () => setCombinedDiffOpen(false));
  useBack(visible && quick !== null, () => setQuick(null));

  const fileDiff = file ? diffOf(file.path) : null;
  const fileSessionDiffs = file ? sessionDiffsOf(file.path) : [];
  const diffPending = !!curGit && !curGit.diff && !(curDiffCacheKey in fileDiffs);
  const state = saveState ?? (dirty ? 'dirty' : null);
  const md = !!file && hasTextBuffer(file) && isMarkdown(curDiskPath ?? file.path);
  const csv = !!file && hasTextBuffer(file) && isCsv(curDiskPath ?? file.path);
  const html = !!file && hasTextBuffer(file) && isHtml(curDiskPath ?? file.path);
  const ipynb = !!file && hasTextBuffer(file) && isIpynb(curDiskPath ?? file.path);
  const ipynbHasDetached = Boolean(
    ipynb && file && nbMetaRef.current.get(norm(curDiskPath ?? stripDiffTabPrefix(file.path)))?.hasDetached,
  );
  const relOpen = (r: string) =>
    !root || /^([a-zA-Z]:)?[\\/]/.test(r) ? r : join(root, r.split('/').join(sepOf(root)));
  const layout: 'split' | 'unified' = diffLayout === 'split' && wide() ? 'split' : 'unified';
  const flipLayout = () => {
    flushActiveEditor();
    const v = diffLayout === 'split' ? 'unified' : 'split';
    lsSet('wp-diff-mode', v);
    setDiffLayout(v);
  };
  const viewing = compare ? 'compare' : isDiff || file?.kind === 'commit' ? 'diff' : 'file';

  const currentWorktree = worktrees.find((w) => norm(w.path) === norm(cwd));
  const wtLabel = currentWorktree?.branch || git?.branch || baseName(cwd);
  const effBranchBase = branchBase || branchDiff?.base || branchesInfo?.defaultBranch || '';

  const isTurnSnapshot = diffScope === 'turn' && !!activeTurnCkpt?.endRef;
  const [nbDiffUpgradeFailedKey, setNbDiffUpgradeFailedKey] = useState<string | null>(null);
  const activeNbDiffKey =
    file && viewing === 'diff' && ipynb && !isTurnSnapshot && file.kind === 'text' && ipynbHasDetached
      ? `${hostId}\n${norm(curDiskPath ?? stripDiffTabPrefix(file.path))}\n${file.rev}`
      : null;
  useEffect(() => {
    if (!activeNbDiffKey || !file || file.kind !== 'text') return;
    if (file.draft !== file.content) return;
    const dp = curDiskPath ?? stripDiffTabPrefix(file.path);
    let cancelled = false;
    rpc<{ path?: string; content: string; size: number; modified: number; etag?: string; detachedCount?: number; hasDetached?: boolean }>(
      hostId,
      'fs.readNotebook',
      { path: dp, maxInlineOutputBytes: 0 },
    )
      .then((r) => {
        if (cancelled) return;
        const cur = fileRef.current;
        if (!cur || cur.kind !== 'text' || cur.rev !== file.rev || cur.draft !== cur.content) return;
        const cleanPath = unverbatim(r.path || dp);
        nbMetaRef.current.set(norm(cleanPath), {
          etag: r.etag ?? nbMetaRef.current.get(norm(cleanPath))?.etag ?? '',
          hasDetached: Boolean((r.detachedCount ?? 0) > 0 || r.hasDetached),
        });
        const fullDisk: OpenDiskFile = {
          kind: 'text',
          path: cleanPath,
          content: r.content,
          draft: r.content,
          truncated: false,
          size: r.size,
          modified: r.modified,
          rev: nextFileRev(),
        };
        putCachedFile(fullDisk);
        const wrapped: OpenFile = isDiffTab(cur.path) ? { ...fullDisk, path: diffTabPath(fullDisk.path) } : fullDisk;
        commitFile(wrapped);
      })
      .catch(() => {
        if (!cancelled) setNbDiffUpgradeFailedKey(activeNbDiffKey);
      });
    return () => {
      cancelled = true;
    };
  }, [activeNbDiffKey, hostId]); // eslint-disable-line react-hooks/exhaustive-deps

  mergeEditableRef.current =
    !!file && viewing === 'diff' && file.kind !== 'commit' && !isTurnSnapshot && isEditableTextContent(file);

  const {
    diffBaseRev,
    diffEndRev,
    full,
    combinedRefreshRev,
    combinedDiffEntries,
    combinedInitialDiffs,
  } = useDiffBlobs({
    hostId,
    cwd,
    root,
    file,
    viewing,
    isDiff,
    curKey,
    curDiffCacheKey,
    curGit,
    git,
    diffScope,
    branchBase,
    effBranchBase,
    branchDiff,
    activeTurnCkpt,
    isTurnSnapshot,
    ipynb,
    ipynbHasDetached,
    nbDiffUpgradeFailedKey,
    activeNbDiffKey,
    compare,
    fileDiffs,
    setFileDiffs,
    blobs,
    setBlobs,
    staleBlobs,
    gitCacheGenRef,
    diffInFlightRef,
    blobInFlightRef,
    refreshCurDiff,
    allChanged,
    activeChangesGit,
    relOpen,
    displayRefPath,
    diskNorm,
    diffCacheKey,
  });

  const hasFullMerge = !!full;
  useEffect(() => {
    setDiffStats((cur) => (cur.activeIndex === -1 && cur.total === 0 ? cur : { activeIndex: -1, total: 0 }));
  }, [file?.path, viewing, diffBaseRev, diffEndRev, compare?.path, hasFullMerge]);
  const flipCollapse = () => {
    flushActiveEditor();
    lsSet('wp-diff-fold', !diffCollapse);
    setDiffCollapse(!diffCollapse);
  };

  const renderMergeView = (
    f: { a: string; b: string },
    name: string,
    opts?: {
      editable?: boolean;
      refPath?: string;
      pathA?: string;
      pathB?: string;
      revA?: string;
      revB?: string;
      comparePath?: string;
      commitHash?: string;
    },
  ) => {
    const refPath = opts?.refPath ?? (file?.kind === 'commit' ? file.commit.rel : file?.path ?? name);
    const pathA = opts?.pathA ?? refPath;
    const pathB = opts?.pathB ?? refPath;
    const commitHash = opts?.commitHash ?? (file?.kind === 'commit' ? file.commit.hash : undefined);
    return (
      <MergeDiffPane
        hostId={hostId}
        cwd={cwd}
        sessionId={sessionId}
        sessionKey={sessionKey}
        standalone={standalone}
        connected={connected}
        file={file}
        comparePath={compare?.path}
        diffBaseRev={diffBaseRev}
        diffEndRev={diffEndRev}
        f={f}
        name={name}
        editable={opts?.editable}
        refPath={refPath}
        pathA={pathA}
        pathB={pathB}
        revA={opts?.revA}
        revB={opts?.revB}
        navComparePath={opts?.comparePath}
        commitHash={commitHash}
        layout={layout}
        diffCollapse={diffCollapse}
        wrap={wrap}
        goto={goto}
        mergeRef={mergeRef}
        curPosRef={curPosRef}
        activeReviewId={activeReviewId}
        activeReviewInfo={activeReviewInfo}
        activeReviewIssues={activeReviewSnapshot.issues}
        activeReviewThreads={activeReviewThreads}
        activeReviewStream={activeReviewStream}
        activeReviewBusy={activeReviewBusy}
        activeReviewPendingPerms={activeReviewPendingPerms}
        activeDispositions={activeDispositions}
        knownReviewFiles={knownReviewFiles}
        humanReviewRefs={humanReviewRefs}
        showInlineReviews={showInlineReviews}
        highlightedFindingId={highlightedFindingId}
        diffIssueCursor={diffIssueCursor}
        reviewRelOf={reviewRelOf}
        displayRefPath={displayRefPath}
        rel={rel}
        editorMenu={editorMenu}
        onUpdateDraft={updateFileDraft}
        onSave={() => void save()}
        onToggleWrap={toggleWrap}
        onCodeNav={(t, navPath, tabPath, origin, rev, cPath) => void handleCodeNav(t, navPath, tabPath, origin, rev, cPath)}
        onAddContext={standalone ? undefined : pushContextRef}
        onAddReview={standalone ? undefined : pushReviewComment}
        onCopyHunk={(content) => void copy(content, tx('diffCopied'))}
        onChunksChange={setDiffStats}
        onAnswerReviewPerm={answerActiveReviewPerm}
        onOpenSideChat={(p) => void openFile(p)}
        onSetDiffIssueCursor={setDiffIssueCursor}
        onSetShowInlineReviews={setShowInlineReviews}
        onSetHighlightedFindingId={setHighlightedFindingId}
        onSetGoto={setGoto}
      />
    );
  };

  const singleFile = !!full && oneSided(full.a, full.b);
  const mergeBtns =
    full && !singleFile ? (
      <MergeToolbarButtons
        diffStats={diffStats}
        diffCollapse={diffCollapse}
        onPrev={() => mergeRef.current?.prev()}
        onNext={() => mergeRef.current?.next()}
        onFlipCollapse={flipCollapse}
      />
    ) : null;
  const loadingChanges = (
    <div className="wp-empty">
      <div className="muted small">
        <span className="spinner" /> {tx('readingChanges')}
      </div>
    </div>
  );

  const aiBrowserOk = !!sessInfo && canUseBrowser(hostStatus(hostId).hello, sessInfo);
  const newMenu = (e: React.MouseEvent<HTMLElement>) =>
    openNewItemMenu(e, {
      root,
      aiBrowserOk,
      sessionId,
      onCreate: (dir, kind) => void create(dir, kind),
      onOpenWeb: () => openWeb(),
      onOpenAiBrowser: (p) => void openFile(p),
    });
  const panelBtns = standalone ? null : (
    <>
      <button className="icon-btn hide-mobile" title={fullscreen ? tx('exitFullScreen') : tx('fullScreen')} onClick={onFullscreen}>
        <Icon name={fullscreen ? 'minimize' : 'maximize'} size={14} />
      </button>
      <button className="icon-btn" title={tx('close')} onClick={closePanel}>
        <Icon name="x" size={15} />
      </button>
    </>
  );

  const commitFiles = useMemo(
    () =>
      uncommittedKeys
        .map((k) => git?.files.get(k))
        .filter((f): f is GitFile => !!f)
        .map((f) => ({ rel: f.rel, oldPath: f.oldPath, status: f.status, added: f.added, deleted: f.deleted })),
    [uncommittedKeys, git],
  );
  const currentBaseBranch = useMemo(
    () => resolveWorktreeBaseBranch(currentWorktree?.path ?? cwd, hostSessions, sessInfo?.worktree?.baseBranch ?? null),
    [currentWorktree?.path, cwd, hostSessions, sessInfo?.worktree?.baseBranch],
  );
  const smartMergeTarget = useMemo(() => {
    const curBranch = git?.branch;
    if (!curBranch || curBranch === 'HEAD') return '';
    const locals = (branchesInfo?.branches ?? []).map((b) => b.name).filter(Boolean);
    if (locals.length > 0) {
      return pickDefaultMergeTarget(curBranch, locals, currentBaseBranch, effDefaultBranch);
    }
    if (currentBaseBranch && currentBaseBranch !== curBranch) return currentBaseBranch;
    if (effDefaultBranch && effDefaultBranch !== curBranch) return effDefaultBranch;
    return '';
  }, [git?.branch, branchesInfo?.branches, currentBaseBranch, effDefaultBranch]);

  const dockCurWt = currentWorktree ?? worktrees.find((w) => w.isCurrent || norm(w.path) === norm(cwd));
  const dockCurBr = branchesInfo?.branches.find((b) => b.current || (!!git?.branch && b.name === git.branch));
  const dockAheadCount = git ? (git.hasTrack ? (git.ahead ?? 0) : (dockCurBr?.ahead ?? dockCurWt?.ahead ?? 0)) : 0;
  const dockBehindCount = git ? (git.hasTrack ? (git.behind ?? 0) : (dockCurBr?.behind ?? dockCurWt?.behind ?? 0)) : 0;
  const isDefaultBranchSelf = !!effDefaultBranch && !!git?.branch && git.branch === effDefaultBranch;

  const dockMergeKey =
    visible &&
    view === 'changes' &&
    git?.branch &&
    git.branch !== 'HEAD' &&
    !isDefaultBranchSelf &&
    commitFiles.length === 0 &&
    dockAheadCount === 0 &&
    dockBehindCount === 0 &&
    smartMergeTarget
      ? `${hostId}|${cwd}|${git.branch}|${git.head ?? ''}|${smartMergeTarget}|${dockPreviewTick}`
      : '';

  useEffect(() => {
    if (!dockMergeKey || !git?.branch || !smartMergeTarget) return;
    if (dockMergeAhead?.key === dockMergeKey) return;
    let cancelled = false;
    rpc<MergePreviewResult>(hostId, 'git.mergePreview', {
      cwd,
      source: git.branch,
      target: smartMergeTarget,
      mode: 'merge',
    })
      .then((res) => {
        if (cancelled) return;
        setDockMergeAhead({ key: dockMergeKey, ahead: res.alreadyUpToDate ? 0 : res.commitsAhead });
      })
      .catch(() => {
        if (cancelled) return;
        setDockMergeAhead({ key: dockMergeKey, ahead: null });
      });
    return () => {
      cancelled = true;
    };
  }, [dockMergeKey, dockMergeAhead?.key, hostId, cwd, git?.branch, smartMergeTarget]);

  const canOpenMerge = !!git?.branch && git.branch !== 'HEAD';
  const liveAheadForTarget = dockMergeAhead?.key === dockMergeKey ? dockMergeAhead.ahead : undefined;
  const hasAheadForMerge =
    liveAheadForTarget != null ? liveAheadForTarget > 0 : dockCurWt?.aheadBase != null ? dockCurWt.aheadBase > 0 : false;
  const showAdaptiveMerge = canOpenMerge && !!smartMergeTarget && !isDefaultBranchSelf && hasAheadForMerge;

  const editor =
    file &&
    hasTextBuffer(file) &&
    (() => {
      const targetPath = file.path;
      const targetRev = file.rev;
      return (
        <CodeEditor
          ref={codeRef}
          docKey={`${file.path}#${file.rev}`}
          value={file.draft}
          filename={baseName(file.path)}
          readOnly={file.kind === 'text' && (file.truncated || !!file.notUtf8)}
          wrap={wrap || (md && mdSplit && wide())}
          goto={goto}
          onChange={(draft) => updateFileDraft(targetPath, targetRev, draft)}
          onSave={() => save()}
          menu={editorMenu(file.path)}
          onToggleWrap={toggleWrap}
          onNav={file.kind === 'untitled' ? undefined : (t) => void handleCodeNav(t, file.path, file.path, 'main')}
          onCursorPos={(line, col) => {
            curPosRef.current = { path: file.path, line, col, side: undefined };
          }}
          onAddSelection={
            standalone
              ? undefined
              : (sel) => pushContextRef(file.path, { kind: 'code', fromLine: sel.fromLine, toLine: sel.toLine, content: sel.content })
          }
          scrollLine={md && mdSplit ? editorAt : null}
          onTopLine={md && mdSplit ? (line, frac) => syncFrom.current === 'editor' && setPreviewAt({ line, frac, n: Date.now() }) : undefined}
        />
      );
    })();

  const paneDiffActions = (refPath: string, commitHash?: string) => ({
    onAddHunk: standalone ? undefined : (h: { fromLine: number; toLine: number; added?: number; deleted?: number; content: string }) => pushContextRef(refPath, { kind: 'diff', ...h }, commitHash),
    onCopyHunk: (content: string) => void copy(content, tx('diffCopied')),
  });

  const openReviewFile = (reviewSid: string, relPath: string, line?: number) => {
    const cleanRel = relPath.replace(/\\/g, '/').replace(/^\.\//, '');
    const reviewInfo = hostSessions.find((x) => x.id === reviewSid);
    const inMem = getReviewMeta(reviewSid);
    const rmeta = resolveReviewMeta(reviewInfo, inMem);
    const reviewCwd = reviewInfo?.cwd || inMem?.cwd;
    if (reviewCwd && norm(reviewCwd) !== norm(cwd) && onSwitchCwd) {
      void (async () => {
        if (!(await confirmDiscard())) return;
        pendingReviewOpenRef.current = { reviewSid, relPath: cleanRel, line, targetCwd: reviewCwd };
        onSwitchCwd(reviewCwd);
      })();
      return;
    }
    if (rmeta?.scope === 'commits' && rmeta.commits?.length === 1) {
      void openFile(commitTab(rmeta.commits[0], cleanRel), true, line ? { line } : undefined);
      return;
    }
    if (rmeta?.baseRev && rmeta?.endRev) {
      void openFile(commitRangeTab(rmeta.baseRev, rmeta.endRev, cleanRel), true, line ? { line } : undefined);
      return;
    }
    if (rmeta?.scope === 'uncommitted') {
      setDiffScope('uncommitted');
    } else if (rmeta?.scope === 'branch' && rmeta.includeUncommitted && rmeta.base) {
      setBranchBase(rmeta.base);
      setDiffScope('branch');
    }
    const cachedGit = gitCache.get(gitKey(hostId, cwd))?.git ?? null;
    const matchesCwd = (g: GitInfo | null) => !!g && (norm(cwd) === norm(g.repo) || norm(cwd).startsWith(norm(g.repo) + '/'));
    const effGit = matchesCwd(git) ? git : matchesCwd(cachedGit) ? cachedGit : null;
    const baseRoot = reviewCwd && norm(reviewCwd) !== norm(cwd) ? reviewCwd : effGit ? effGit.repo : reviewCwd || root || cwd;
    const abs = baseRoot ? join(baseRoot, cleanRel.split('/').join(sepOf(baseRoot))) : relOpen(cleanRel);
    void openFile(abs, true, line ? { line } : undefined);
  };
  openReviewFileRef.current = openReviewFile;

  const sidePaneVisible = visible && pageVisible && !(narrowViewport && showTree);
  const hasFileNav = isPanelNavTab(file);
  const navBackKey = IS_MAC ? 'Ctrl+-' : 'Alt+Shift+←';
  const navForwardKey = IS_MAC ? 'Ctrl+Shift+-' : 'Alt+Shift+→';
  const navBtns = (
    <>
      <div className="wp-nav-btns">
        <button
          type="button"
          className="icon-btn"
          disabled={!navState.canBack}
          title={tx('navBack', { v: navBackKey })}
          aria-label={tx('navBack', { v: navBackKey })}
          onClick={() => void stepHistory(-1)}
        >
          <Icon name="back" size={13} />
        </button>
        <button
          type="button"
          className="icon-btn"
          disabled={!navState.canForward}
          title={tx('navForward', { v: navForwardKey })}
          aria-label={tx('navForward', { v: navForwardKey })}
          onClick={() => void stepHistory(1)}
        >
          <Icon name="forward" size={13} />
        </button>
      </div>
      <span className="wp-nav-sep" />
    </>
  );

  const mainView = !file ? null : file.kind === 'side' ? (
    <SideChatPane
      key={sideTabSession(file.path)}
      hostId={hostId}
      parentSessionId={sessionId}
      sideSessionId={sideTabSession(file.path)}
      visible={sidePaneVisible}
      navBtns={navBtns}
      onOpenFile={(relPath, line) => openReviewFile(sideTabSession(file.path), relPath, line)}
      onDeleted={() => void closeTab(file.path)}
    />
  ) : file.kind === 'subagent' ? (
    (() => {
      const ownerSid = subagentTabOwnerSession(file.path, sessionId);
      const tid = subagentTabTaskId(file.path);
      return <SubagentView key={`${ownerSid}:${tid}`} hostId={hostId} sessionId={ownerSid} taskId={tid} navBtns={navBtns} />;
    })()
  ) : file.kind === 'note' ? (
    <Suspense fallback={null}>
      <NoteTabPane
        key={file.path}
        hostId={hostId}
        sessionId={sessionId}
        tabPath={file.path}
        fullscreen={fullscreen}
        hidePanelActions
        anchor={noteAnchors[file.path]?.anchor ?? null}
        anchorSeq={noteAnchors[file.path]?.seq ?? 0}
        onClose={() => void closeTab(file.path)}
        onRenamed={(oldPath, nextPath) => {
          commitTabs((prev) => renameOpenTabInPlace(prev, oldPath, nextPath) ?? prev);
          setNoteAnchors((prev) => {
            const curA = prev[oldPath];
            if (!curA) return prev;
            const next = { ...prev, [nextPath]: curA };
            delete next[oldPath];
            return next;
          });
          setNoteTitles((prev) => {
            const curT = prev[oldPath];
            if (!curT) return prev;
            const next = { ...prev, [nextPath]: curT };
            delete next[oldPath];
            return next;
          });
          if (fileRef.current?.path === oldPath) {
            commitFile({ kind: 'note', path: nextPath, rev: nextFileRev() });
          }
        }}
        onTitleChange={(title) => {
          const keyPath = file.path;
          setNoteTitles((prev) => (prev[keyPath] === title ? prev : { ...prev, [keyPath]: title }));
        }}
      />
    </Suspense>
  ) : file.kind === 'review' ? (
    <ReviewPane
      key={reviewTabSession(file.path)}
      hostId={hostId}
      reviewSessionId={reviewTabSession(file.path)}
      parentSessionId={sessionId}
      visible={sidePaneVisible}
      navBtns={navBtns}
      onOpenFile={(relPath, line) => openReviewFile(reviewTabSession(file.path), relPath, line)}
    />
  ) : file.kind === 'commit' ? (
    full ? (
      renderMergeView(full, baseName(file.commit.rel), {
        refPath: file.commit.rel,
        pathA: relOpen(file.commit.rel),
        pathB: relOpen(file.commit.rel),
        revA: file.commit.baseHash ?? `${file.commit.hash}^`,
        revB: file.commit.hash,
        commitHash: file.commit.hash,
      })
    ) : full === undefined ? (
      loadingChanges
    ) : file.commit.diff ? (
      <div className="wp-diff">
        <PaneDiff
          diff={{ path: file.commit.rel, unified: file.commit.diff.slice(Math.max(0, file.commit.diff.indexOf('@@'))) }}
          layout={layout}
          {...paneDiffActions(file.commit.rel, file.commit.hash)}
        />
      </div>
    ) : (
      <div className="wp-empty">
        <div className="wp-empty-title">{tx('noChangesToShow')}</div>
        <div className="muted small">{tx('fileIsTooLargeBinary')}</div>
      </div>
    )
  ) : file.kind === 'web' && isAiTab(file.path) ? (
    <AiBrowserPane hostId={hostId} sessionId={aiTabSession(file.path)} />
  ) : file.kind === 'web' ? (
    <BrowserPane
      hostId={hostId}
      root={root ?? cwd}
      tab={file.path}
      sessionKey={sessionKey}
      openTabs={tabs}
      onNavigate={(t) => navigateWeb(file.path, t)}
      sessionId={canAttachToChat ? sessionId : undefined}
      onOpenTab={(t) => openFile(t)}
    />
  ) : html && preview && viewing === 'file' ? (
    <BrowserPane
      hostId={hostId}
      root={root ?? cwd}
      tab={`${WEB_PREFIX}file:${file.path}`}
      reload={file.kind === 'text' ? file.modified : undefined}
      onNavigate={(t) => openFile(t)}
    />
  ) : viewing === 'compare' && full ? (
    renderMergeView(full, baseName(curDiskPath ?? file.path), {
      editable: false,
      refPath: curDiskPath ?? file.path,
      pathA: curDiskPath ?? file.path,
      pathB: compare!.path,
      revA: 'working',
      revB: compare!.replace ? 'replace-preview' : 'compare',
      comparePath: compare!.replace ? undefined : compare!.path,
    })
  ) : viewing === 'compare' ? (
    <div className="wp-diff">
      <PaneDiff
        diff={{ path: rel(curDiskPath ?? file.path), oldText: hasTextBuffer(file) ? file.draft : '', newText: compare!.text }}
        layout={layout}
        {...paneDiffActions(curDiskPath ?? file.path)}
      />
    </div>
  ) : viewing === 'diff' ? (
    full ? (
      renderMergeView(full, baseName(curDiskPath ?? file.path), {
        editable: !isTurnSnapshot && isEditableTextContent(file),
        refPath: curDiskPath ?? file.path,
        pathA: !isTurnSnapshot && diffBaseRev === 'HEAD' && curGit?.oldPath ? relOpen(curGit.oldPath) : (curDiskPath ?? file.path),
        pathB: curDiskPath ?? file.path,
        revA: diffBaseRev,
        revB: isTurnSnapshot ? diffEndRev : 'working',
      })
    ) : full === undefined ? (
      loadingChanges
    ) : fileDiff ? (
      <div className="wp-diff">
        <PaneDiff diff={{ ...fileDiff, path: rel(curDiskPath ?? file.path) }} layout={layout} {...paneDiffActions(curDiskPath ?? file.path)} />
      </div>
    ) : diffPending ? (
      <div className="wp-empty">
        <div className="muted small">
          <span className="spinner" /> {tx('readingChanges')}
        </div>
      </div>
    ) : fileSessionDiffs.length ? (
      <div className="wp-diff">
        <div className="wp-limit">{tx('notAGitRepoBelow', { length: fileSessionDiffs.length })}</div>
        {fileSessionDiffs.map((d, i) => (
          <PaneDiff key={i} diff={{ ...d, path: rel(curDiskPath ?? file.path) }} layout={layout} {...paneDiffActions(curDiskPath ?? file.path)} />
        ))}
      </div>
    ) : (
      <div className="wp-empty">
        <div className="wp-empty-title">{tx('noChangesToShow')}</div>
        <div className="muted small">{tx('fileIsTooLargeOr')}</div>
      </div>
    )
  ) : file.kind === 'image' ? (
    <ImageView
      key={`${file.path}#${file.rev}`}
      src={file.image}
      name={baseName(file.path)}
      size={fmtSize(file.size)}
      onFallback={isStreamingImageSrc(file.image) ? () => fallbackStreamingImage(file) : undefined}
    />
  ) : file.kind === 'pdf' ? (
    <PdfView key={`${file.path}#${file.rev}`} src={file.pdfSrc} base64={file.pdf} onDownload={() => download(file.path)} />
  ) : file.kind === 'video' || file.kind === 'audio' ? (
    <ChatMediaCard
      key={`${file.path}#${file.rev}`}
      kind={file.kind}
      sourceKind="file"
      src={file.path}
      title={baseName(file.path)}
      ctx={{ hostId, hostName, local: isLocal, cwd: root ?? undefined, sessionId }}
      standalone
      initialUrl={file.mediaSrc}
      initialSize={file.size}
    />
  ) : file.kind === 'binary' ? (
    <div className="wp-empty">
      <div className="wp-empty-title">{tx('cannotPreviewThisFile')}</div>
      <div className="muted small">{tx('formatEncodingOrSizeIs', { v: fmtSize(file.size) })}</div>
      <div className="row wrap wp-empty-acts">
        <button className="btn small" onClick={() => download(stripDiffTabPrefix(file.path))}>
          <Icon name="download" size={13} /> {tx('download')}
        </button>
        {isLocal && (
          <>
            <button className="btn small" onClick={() => openNative(stripDiffTabPrefix(file.path), false)}>
              <Icon name="external" size={13} /> {tx('openWithSystemApp')}
            </button>
            <button className="btn small" onClick={() => openNative(stripDiffTabPrefix(file.path), true)}>
              <Icon name="folder" size={13} /> {tx('showInFileManager')}
            </button>
          </>
        )}
      </div>
    </div>
  ) : md && preview && hasTextBuffer(file) ? (
    <MdPreview hostId={hostId} root={root ?? undefined} path={file.path} text={file.draft} onOpen={(p) => openFile(p)} goto={mdGoto} />
  ) : md && mdSplit && wide() && hasTextBuffer(file) ? (
    <div className="wp-md-split">
      <div className="wp-md-half" onPointerEnter={() => (syncFrom.current = 'editor')} onFocus={() => (syncFrom.current = 'editor')}>
        {editor}
      </div>
      <div
        className="wp-md-half"
        onPointerEnter={() => (syncFrom.current = 'preview')}
        onTouchStart={() => (syncFrom.current = 'preview')}
        onWheel={() => (syncFrom.current = 'preview')}
      >
        <MdPreview
          hostId={hostId}
          root={root ?? undefined}
          path={file.path}
          text={file.draft}
          onOpen={(p) => openFile(p)}
          syncTo={previewAt}
          goto={mdGoto}
          onTopLine={(line, frac) => syncFrom.current === 'preview' && setEditorAt({ line, frac, n: Date.now() })}
        />
      </div>
    </div>
  ) : ipynb && hasTextBuffer(file) ? (
    <Suspense fallback={null}>
      <NotebookView
        ref={notebookRef}
        key={`${file.path}#${file.rev}`}
        raw={file.draft}
        path={curDiskPath ?? file.path}
        readOnly={!isEditableTextContent(file)}
        dirty={dirty}
        compact={treeOpen || !wide()}
        viewMode={preview ? 'notebook' : 'raw'}
        onViewModeChange={(m) => setPreview(m === 'notebook')}
        hideModeToggle
        hasDetached={ipynbHasDetached}
        onChange={(nextRaw) => updateFileDraft(file.path, file.rev, nextRaw)}
        onSave={handleNotebookSave}
        onLoadOutput={handleNotebookLoadOutput}
        onLoadFullRaw={handleNotebookLoadFullRaw}
        onConflictReload={handleNotebookConflictReload}
        onOpenFileLink={(p, line) => void openFile(relOpen(p), false, line ? { line } : undefined)}
        onOpenNoteLink={handleNotebookOpenNoteLink}
      />
    </Suspense>
  ) : csv && preview && hasTextBuffer(file) ? (
    <CsvView text={file.draft} tsv={extOf(file.path) === 'tsv'} />
  ) : (
    editor
  );

  return (
    <aside
      className={`file-panel ${fullscreen ? 'full' : ''} ${paneShown ? '' : 'browse'} ${standalone ? 'standalone' : ''} ${visible ? '' : 'wp-hidden'}`}
      style={{ '--tree-w': `${treeW}px` } as React.CSSProperties}
      onMouseDown={(e) => {
        if (hasFileNav && (e.button === 3 || e.button === 4)) {
          e.preventDefault();
          e.nativeEvent.stopPropagation();
        }
      }}
      onMouseUp={(e) => {
        if (hasFileNav && (e.button === 3 || e.button === 4)) {
          e.preventDefault();
          e.nativeEvent.stopPropagation();
          void stepHistory(e.button === 3 ? -1 : 1);
        }
      }}
    >
      {!file ? (
        <PanelTopBar
          root={root}
          cwd={cwd}
          combinedDiffOpen={combinedDiffOpen}
          treeOpen={treeOpen}
          canSideChat={canSideChat}
          panelBtns={panelBtns}
          onToggleTree={() => setTree(!treeOpen)}
          onOpenPlusMenu={openPlusMenu}
          onOpenWeb={() => openWeb()}
        />
      ) : (
        <TabBar
          hostId={hostId}
          file={file}
          combinedDiffOpen={combinedDiffOpen}
          dirty={dirty}
          tabs={tabs}
          tabsRef={tabsRef}
          tabsMoreRight={tabsMoreRight}
          tabsOverflow={tabsOverflow}
          git={git}
          canSideChat={canSideChat}
          treeOpen={treeOpen}
          panelBtns={panelBtns}
          untitled={untitled}
          measureTabs={measureTabs}
          newUntitled={newUntitled}
          openFile={openFile}
          closeTab={closeTab}
          closeItems={closeItems}
          tabsMenu={tabsMenu}
          openPlusMenu={openPlusMenu}
          openWeb={openWeb}
          setTree={setTree}
          sideTabInfo={sideTabInfo}
          sideTabLabel={sideTabLabel}
          subagentTabInfo={subagentTabInfo}
          reviewTabLabel={reviewTabLabel}
          noteTitles={noteTitles}
          nameOf={nameOf}
          rel={rel}
          gitOf={gitOf}
          diffGitOf={diffGitOf}
          hasChange={hasChange}
          hasDirtyDraft={(p) => !!getDirtyDraft(hostId, norm(stripDiffTabPrefix(p)))}
          diffScopeLabel={
            diffScope === 'turn' && activeTurnCkpt
              ? tx('diffScopeTurnN', { n: activeTurnCkpt.turn })
              : diffScope === 'branch' && effBranchBase
                ? tx('diffScopeBranchVs', { base: effBranchBase })
                : tx('diffScopeUncommitted')
          }
          wide={wide}
          openSecond={openSecond}
          compareWith={compareWith}
          download={download}
          nativeItems={nativeItems}
          copyRef={copyRef}
        />
      )}

      {!combinedDiffOpen && file?.kind === 'commit' && (
        <CommitHeaderBar
          file={file}
          navBtns={navBtns}
          commitInfo={commitInfo}
          mergeBtns={mergeBtns}
          wide={wide()}
          singleFile={singleFile}
          layout={layout}
          git={git}
          onToggleCommitInfo={() => setCommitInfo(!commitInfo)}
          onFlipLayout={flipLayout}
          onOpenFile={(p) => void openFile(p)}
        />
      )}

      {!combinedDiffOpen && isWorkspaceFileTab(file) && (
        <WorkspaceFileHeaderBar
          hostId={hostId}
          root={root}
          cwd={cwd}
          file={file}
          curDiskPath={curDiskPath}
          navBtns={navBtns}
          compare={compare}
          hidden={hidden}
          git={git}
          dirty={dirty}
          visible={visible}
          state={state}
          saveState={saveState}
          saveError={saveError}
          connected={connected}
          viewing={viewing}
          mergeBtns={mergeBtns}
          wide={wide()}
          singleFile={singleFile}
          layout={layout}
          isDiff={isDiff}
          hasFileChange={hasChange(file.path)}
          csv={csv}
          html={html}
          ipynb={ipynb}
          md={md}
          preview={preview}
          mdSplit={mdSplit}
          nameOf={nameOf}
          rel={rel}
          onOpenFile={(p, diff) => void openFile(p, diff)}
          onConflictMenu={conflictMenu}
          onSave={() => void save()}
          onEndCompare={() => setCompare(null)}
          onFlipLayout={flipLayout}
          onSetPreview={(v) => {
            flushActiveEditor();
            setPreview(v);
          }}
          onPickMdMode={pickMdMode}
          onOpenQuick={openQuick}
          onFileMenu={fileMenu}
        />
      )}

      {!connected && (
        <div className="wp-wt-notice wp-offline-banner" role="status">
          <Icon name="alert" size={12} />
          <span className="truncate">{tx('hostOfflineBanner')}</span>
        </div>
      )}

      <div className="wp-body" ref={bodyRef}>
        {!combinedDiffOpen && file && (
          <div className="wp-main" ref={mainRef}>
            {second && viewing === 'file' && wide() ? (
              <div className="wp-panes">
                <div className="wp-pane">{mainView}</div>
                <SecondEditorPane
                  file={file}
                  second={second}
                  wrap={wrap}
                  standalone={standalone}
                  rel={rel}
                  editorMenu={(p) => editorMenu(p)}
                  onFlushActiveEditor={flushActiveEditor}
                  onCompare={(c) => setCompare(c)}
                  onEditOnLeft={(p) => {
                    setSecond(null);
                    void openFile(p);
                  }}
                  onClose={() => setSecond(null)}
                  onToggleWrap={toggleWrap}
                  onCodeNav={(t, p) => void handleCodeNav(t, p, p, 'second')}
                  onPushContextRef={(targetPath, snip) => pushContextRef(targetPath, snip)}
                />
              </div>
            ) : (
              mainView
            )}
            <CodeNavNotice message={navNotice} />
            {openingPath && (
              <div className="wp-loading-overlay" role="status">
                <span className="spinner" />
                <span>{tx('openingFile', { name: baseName(openingPath) })}</span>
              </div>
            )}
          </div>
        )}
        {combinedDiffOpen && git && (
          <div className="wp-main">
            <CombinedDiffView
              hostId={hostId}
              cwd={cwd}
              sessionId={canAttachToChat ? sessionId : undefined}
              storageSessionKey={sessionKey}
              scope={diffScope}
              branchBase={effBranchBase}
              turnBaseRef={activeTurnCkpt?.baseRef}
              turnEndRef={activeTurnCkpt?.endRef ?? undefined}
              refreshRev={combinedRefreshRev}
              entries={combinedDiffEntries}
              initialDiffs={combinedInitialDiffs}
              onOpenSingleFile={(absPath) => {
                setCombinedDiffOpen(false);
                void openFile(absPath, true);
              }}
              onClose={() => setCombinedDiffOpen(false)}
            />
          </div>
        )}
        {!combinedDiffOpen && emptyPane && (
          <EmptyWorkspacePane view={view} openingPath={openingPath} onNewUntitled={newUntitled} />
        )}
        {showTree && (
          <>
            {paneShown && (
              <div
                className="wp-split hide-mobile"
                title={tx('dragToResizeDoubleClick')}
                onPointerDown={dragTree}
                onDoubleClick={() => {
                  setTreeW(TREE_DEFAULT);
                  lsSet('wp-tree-w', TREE_DEFAULT);
                }}
              />
            )}
            <FilePanelSidebar
              hostId={hostId}
              cwd={cwd}
              baseCwd={baseCwd}
              sessionId={sessionId}
              visible={visible}
              standalone={standalone}
              isLocal={isLocal}
              isOtherWorktree={isOtherWorktree}
              paneShown={paneShown}
              treeW={treeW}
              sideRef={sideRef}
              treeBox={treeBox}
              bwBtnRef={bwBtnRef}
              lastRow={lastRow}
              root={root}
              file={file}
              curDiskPath={curDiskPath}
              isDiff={isDiff}
              dirty={dirty}
              tabs={tabs}
              view={view}
              filter={filter}
              q={q}
              hidden={hidden}
              treeLoading={treeLoading}
              loadingDirs={loadingDirs}
              search={search}
              rows={rows}
              sRows={sRows}
              cRows={cRows}
              focusKey={focusKey}
              dropDir={dropDir}
              uploading={uploading}
              git={git}
              gitReady={gitReady}
              gitLoading={gitLoading}
              activeChangesGit={activeChangesGit}
              worktrees={worktrees}
              branchesInfo={branchesInfo}
              wtLabel={wtLabel}
              newWorktree={newWorktree}
              bwOpen={bwOpen}
              prRefreshTick={prRefreshTick}
              fetching={fetching}
              gitBusy={gitBusy}
              discarding={discarding}
              diffScope={diffScope}
              effBranchBase={effBranchBase}
              branchDiff={branchDiff}
              branchDiffLoading={branchDiffLoading}
              turnCheckpoints={turnCheckpoints}
              activeTurnCkpt={activeTurnCkpt}
              turnDiff={turnDiff}
              turnDiffLoading={turnDiffLoading}
              uncommittedKeys={uncommittedKeys}
              changed={changed}
              touchedSize={touched.size}
              totals={totals}
              combinedDiffCount={combinedDiffEntries.length}
              combinedDiffOpen={combinedDiffOpen}
              conflictStatus={conflictStatus}
              activeReviewInfo={activeReviewInfo}
              activeReviewId={activeReviewId}
              activeReviewMeta={activeReviewMeta}
              activeReviewBusy={activeReviewBusy}
              activeReviewHasStructuredBlock={activeReviewSnapshot.hasStructuredBlock}
              activeReviewTotals={activeReviewTotals}
              reviewOnlyFilter={reviewOnlyFilter}
              reviewSessions={reviewSessions}
              fileIssueBadges={fileIssueBadges}
              reviewRelOf={reviewRelOf}
              reviewCleanCheck={reviewCleanCheck}
              dockCurWt={dockCurWt}
              commitFileCount={commitFiles.length}
              dockAheadCount={dockAheadCount}
              dockBehindCount={dockBehindCount}
              canOpenMerge={canOpenMerge}
              smartMergeTarget={smartMergeTarget}
              showAdaptiveMerge={showAdaptiveMerge}
              busyDock={pushing || fetching || gitBusy}
              preferCommitPush={preferCommitPush}
              grepInclude={grepInclude}
              grepQuery={grepQuery}
              rel={rel}
              relOpen={relOpen}
              getLiveDirtyForGrep={() => {
                const cur = fileRef.current;
                if (!cur || cur.kind !== 'text') return null;
                const dp = stripDiffTabPrefix(cur.path);
                const r = rel(dp);
                if (r === dp) return null;
                const liveDraft = getActiveEditorText(cur);
                return liveDraft !== cur.content ? { path: cur.path, rel: r, rev: cur.rev, draft: liveDraft } : null;
              }}
              onGrepPreview={async (r, line, col, len, after) => {
                const abs = relOpen(r);
                await openFile(abs, false, { line, col, len, colUnit: 'char' });
                if (norm(stripDiffTabPrefix(fileRef.current?.path ?? '')) === norm(abs)) {
                  flushActiveEditor();
                  setCompare({ path: abs, text: after, replace: true });
                }
              }}
              onGrepDraft={(next, expect) => {
                const curNow = fileRef.current;
                if (!curNow || !hasTextBuffer(curNow)) return null;
                if (curNow.path !== expect.path || curNow.rev !== expect.rev) return null;
                const liveDraft = getActiveEditorText(curNow);
                if (liveDraft !== expect.draft) return null;
                if (hasUnsyncedEdits()) flushActiveEditor();
                const curInDiff = isDiffTab(curNow.path);
                const inActiveCode = !curInDiff && !compareRef.current && !!codeRef.current;
                const nextRev = inActiveCode || (curInDiff && mergeEditableRef.current) ? curNow.rev : nextFileRev();
                if (inActiveCode) codeRef.current!.setValue(next);
                if (curNow.kind === 'untitled') untitled.set(curNow.path, next);
                else setDirtyDraft(hostId, norm(stripDiffTabPrefix(curNow.path)), { draft: next, content: curNow.content, modified: curNow.modified, size: curNow.size });
                fileRef.current = { ...curNow, draft: next, rev: nextRev };
                setFile((cur) =>
                  cur && hasTextBuffer(cur) && cur.path === expect.path && cur.rev === expect.rev ? { ...cur, draft: next, rev: nextRev } : cur,
                );
                return nextRev;
              }}
              onGrepReplaced={(paths) => {
                for (const p of paths) dropCachedFile(p);
                refreshTree();
                const f = fileRef.current;
                if (!f || isDirtyOpenFile(f) || hasUnsyncedEdits() || !paths.some((p) => norm(p) === norm(stripDiffTabPrefix(f.path)))) return;
                readFile(f.path, true, true).then((n) => {
                  if (!n) return;
                  const live = fileRef.current;
                  if (!live || live.path !== f.path || live.rev !== f.rev || isDirtyOpenFile(live) || hasUnsyncedEdits()) {
                    return;
                  }
                  fileRef.current = n;
                  setFile((cur) =>
                    cur && cur.path === f.path && cur.rev === f.rev && !isDirtyOpenFile(cur) && !hasUnsyncedEdits() ? n : cur,
                  );
                });
              }}
              onPickView={pickView}
              onOpenQuick={openQuick}
              onOpenNewMenu={newMenu}
              onRefreshTree={refreshTree}
              onToggleBwPopover={toggleBwPopover}
              onSwitchWorktree={onSwitchCwd ? (p) => void switchWorktree(p) : undefined}
              onDismissNewWorktree={() => setNewWorktree(null)}
              onPull={() => void doPull()}
              onFetch={() => void doFetch()}
              onSelectUncommittedScope={() => {
                flushActiveEditor();
                setDiffScope('uncommitted');
              }}
              onClickBranchScopeTab={(e) => {
                if (diffScope === 'branch') {
                  void openBaseBranchPickerMenu(e, {
                    loadBranches,
                    branchesInfo,
                    branchBase,
                    branchDiffBase: branchDiff?.base,
                    onSelectBase: (nextBase) => {
                      setBranchBase(nextBase);
                      setDiffScope('branch');
                    },
                  });
                } else {
                  flushActiveEditor();
                  setDiffScope('branch');
                }
              }}
              onClickTurnScopeTab={(e) => {
                if (diffScope === 'turn' && turnCheckpoints.length > 1) {
                  openTurnCheckpointMenu(e, {
                    turnCheckpoints,
                    activeTurn: activeTurnCkpt?.turn,
                    onSelectTurn: (turn) => {
                      setSelectedTurn(turn);
                      setDiffScope('turn');
                    },
                  });
                } else {
                  flushActiveEditor();
                  setDiffScope('turn');
                }
              }}
              onToggleCombinedDiff={() => setCombinedDiffOpen((v) => !v)}
              onDiscardAllUncommitted={discardAllUncommitted}
              onAbortConflict={() => void doAbortConflict()}
              onResolveConflictsWithAi={resolveConflictsWithAi}
              onFilterChange={setFilter}
              onSetFocusKey={setFocusKey}
              onTreeKeyDown={treeKey}
              onTreeDragOver={treeDrop.onDragOver}
              onTreeDragLeave={treeDrop.onDragLeave}
              onTreeDrop={treeDrop.onDrop}
              onCreate={(dir, kind) => void create(dir, kind)}
              onToggleHidden={toggleHidden}
              onCopy={(text) => void copy(text)}
              onOpenNative={openNative}
              onToggleDir={toggle}
              onToggleCollapsed={toggleCollapsed}
              onOpenFile={(p, diff, at) => void openFile(p, diff, at)}
              onRowMenu={rowMenu}
              onDiscardRow={discardRow}
              onDragRow={dragRow}
              onSetDropDir={setDropDir}
              onToggleReviewOnly={() => setReviewOnlyFilter((v) => !v)}
              onSetReviewPreset={setReviewPreset}
              onSetPreferCommitPush={setPreferCommitPush}
              onOpenCommit={openCommit}
              onPush={(force) => void doPush(force)}
              onOpenMergeDialog={openMergeDialog}
            />
          </>
        )}
      </div>

      {mergePreset && git && (
        <MergeBranchDialog
          hostId={hostId}
          panelCwd={cwd}
          preset={mergePreset}
          branchesInfo={branchesInfo}
          worktrees={worktrees}
          defaultBranch={effDefaultBranch}
          sessionBaseBranch={sessInfo?.worktree?.baseBranch ?? null}
          hostSessions={hostSessions}
          currentSessionId={sessionId}
          onApproveArchiveHook={(repoCwd) => maybeApproveArchiveHook(hostId, repoCwd)}
          onSwitchWorktree={onSwitchCwd ? (p) => void switchWorktree(p) : undefined}
          onMerged={() => {
            setPrRefreshTick((n) => n + 1);
            setDockPreviewTick((n) => n + 1);
            refreshGitAll(true);
          }}
          onConflictsKept={() => {
            setDockPreviewTick((n) => n + 1);
            refreshConflictStatus();
            refreshGitAll(true);
          }}
          onClose={() => setMergePreset(null)}
        />
      )}

      <FilePanelModals
        hostId={hostId}
        cwd={cwd}
        root={root}
        sessionId={sessionId}
        standalone={standalone}
        file={file}
        curDiskPath={curDiskPath}
        tabs={tabs}
        git={git}
        sessInfo={sessInfo}
        hostSessions={hostSessions}
        worktrees={worktrees}
        wtDefaultBranch={wtDefaultBranch}
        effDefaultBranch={effDefaultBranch}
        effBranchBase={effBranchBase}
        branchesInfo={branchesInfo}
        branchesLoading={branchesLoading}
        fetching={fetching}
        diffScope={diffScope}
        branchDiff={branchDiff}
        uncommittedCount={uncommittedKeys.length}
        branchCount={branchKeys.length}
        commitFiles={commitFiles}
        quick={quick}
        commitOpen={commitOpen}
        commitDefaultPush={commitDefaultPush}
        newWtOpen={newWtOpen}
        newWtBase={newWtBase}
        reviewPreset={reviewPreset}
        bwOpen={bwOpen}
        bwBtnRef={bwBtnRef}
        mainRef={mainRef}
        navPicker={navPicker}
        navPeek={navPeek}
        rel={rel}
        relOpen={relOpen}
        onOpenFile={(p) => void openFile(p)}
        onQuickGoto={(line) => {
          flushActiveEditor();
          if (compare) setCompare(null);
          if (viewing === 'file' && md && preview) return setMdGoto({ line, n: Date.now() });
          if (viewing === 'file' && md && mdSplit) setMdGoto({ line, n: Date.now() });
          if (viewing === 'file') setPreview(false);
          setGoto({ line, n: Date.now() });
        }}
        onCloseQuick={() => setQuick(null)}
        onCommitted={() => {
          setPrRefreshTick((n) => n + 1);
          refreshGitAll(true);
        }}
        onCloseCommit={() => setCommitOpen(false)}
        onWorktreeCreated={(wtPath, _branch, openSess) => {
          loadWorktrees(true);
          void loadBranches();
          if (openSess && !standalone) openNewSession({ hostId, cwd: wtPath });
          else if (onSwitchCwd) void switchWorktree(wtPath);
        }}
        onCloseNewWt={() => setNewWtOpen(false)}
        onCloseReviewPreset={() => setReviewPreset(null)}
        onSwitchWorktree={onSwitchCwd ? (p) => void switchWorktree(p) : undefined}
        onCheckoutBranch={checkoutBranch}
        onCreateBranch={(base) => void createBranch(base)}
        onCreateWorktree={(base) => openNewWorktree(base)}
        onOpenBranchInWorktree={(br) => void doOpenBranchInWorktree(br)}
        onOpenMergeDialog={openMergeDialog}
        onCompareBranch={doCompareBranch}
        onRenameBranch={(br) => void doRenameBranch(br)}
        onDeleteBranch={(br) => void doDeleteBranch(br)}
        onDeleteWorktree={(wt) => void doDeleteWorktree(wt)}
        onCleanupMergedWorktrees={(candidates) => void doCleanupMergedWorktrees(candidates)}
        onFetch={() => void doFetch()}
        onCopy={(p) => void copy(p)}
        onCloseBw={() => setBwOpen(false)}
        onCancelPendingNav={cancelPendingNav}
        onJumpToNavTarget={jumpToNavTarget}
        onOpenPeekInSearch={(sym) => {
          cancelPendingNav();
          setGrepQuery({ query: sym, caseSensitive: true, wholeWord: true, regex: false, n: Date.now() });
          pickView('search');
          setTree(true);
        }}
      />
    </aside>
  );
}
