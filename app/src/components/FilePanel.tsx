import { Suspense, lazy, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { resolveHostAgentCatalog } from '../agentCatalog';
import { useBack } from '../back';
import { focusComposerAtEnd, getComposerSnapshot, insertOrAppendComposerText, setComposerRefs, subscribeComposer } from '../composerState';
import { deleteChatScrollState, deleteReviewPaneState } from '../chatScrollState';
import { deleteDirtyDraft, getDirtyDraft, setDirtyDraft } from '../draftCache';
import { getT, trErr, useLang } from '../i18n';
import { fmtShortcut, isImeComposing, isPrimaryMod } from '../keyboard';
import { usePageVisible } from '../overview';
import { isAlreadyExists, isBranchNotMerged, isConflict, isDisconnectedOrTimeout, isUnknownMethod } from '../rpcError';
import { errorToast, getState, hostStatus, loadSession, navigate, openFileInPanel, openNewSession, skey, toast, useSessionData, useSessionDiffEvents, useStore } from '../store';
import { isTauri, rpc } from '../transport';
import {
  isHostSession,
  normDirPath,
  resolveAgentDisplay,
  resolveSessionBadge,
  sessionAgentId,
  sessionToolLabel,
  type DirEntry,
  type FileDiff,
  type HubEvent,
  type QuestionAnswer,
} from '../types';
import { fmtSize, lsGet, lsSet } from '../util';
import { writeClipboard } from '../clipboard';
import { addContextRefToChat } from '../contextRefs';
import {
  computeFileIssueBadges,
  extractFindingThreads,
  extractReviewSnapshot,
  getActiveFindingStream,
  getActiveReviewId,
  getAllDispositions,
  getFindingDisposition,
  isReviewSessionBusy,
  mergeReviewSnapshot,
  normalizeReviewPath,
  resolveReviewMeta,
  setActiveReviewId,
  subscribeFocusFinding,
  syncReviewFromBackend,
  useReviewStoreVersion,
  type FileIssueBadge,
  type ReviewIssue,
} from '../reviewState';
import { openAgentPicker } from './AgentPicker';
import { Icon, ToolBadge } from './Icon';
import { askConfirm, askText, openMenu, type MenuItem } from './Overlay';
import { CodeEditor, type CodeEditorHandle, type EditorMenuCtx, type GotoTarget } from './CodeEditor';
import { IS_MAC } from './EditorCodeNav';
import { CodeNavNotice, DefinitionPicker, PeekReferences } from './CodeNavOverlays';
import { PaneDiff } from './DiffView';
import { MergeDiff, oneSided, type MergeDiffHandle } from './MergeDiff';
import type { DiffRulerStats } from '../diffOverviewModel';
import { CsvView, ImageView, MdPreview, PdfView } from './FilePreview';
import { ChatMediaCard } from './ChatMediaCard';
import { AUDIO_EXTS, VIDEO_EXTS } from '../embedMarkdown';
import { GrepPanel } from './GrepPanel';
import { QuickOpen, type QuickMode } from './QuickOpen';
import { OPEN_CHANGES, OPEN_FILE, takeOpenChanges, takeOpenFiles, takeOpenTurn } from './SessionActions';
import { DRAG_REF, isOtherSessionUpload } from '../dropFiles';
import {
  buildUniqueWebTabKey,
  cleanupClosedWebTab,
  getCachedBrowserProfile,
  getCachedBrowserProfiles,
  parseWebTab,
  refreshBrowserProfiles,
  resolveBareWebTabKey,
  resolveSessionWebProfileId,
  useBrowserProfiles,
} from '../browserProfiles';
import { BrowserPane, isWebTab, previewFileUrl, supportsImagePdfStreamPreview, WEB_PREFIX, webTabFile, webTabTitle } from './Browser';
import { isStreamingImageSrc } from '../previewSupport';
import { AI_PREFIX, aiTabSession, AiBrowserPane, isAiTab } from './AiBrowser';
import { registerWebTabs } from './NativeWeb';
import { canUseBrowser } from '../browserUse';
import { CommitDetails, commitRangeTab, commitTab, GitHistory, isCommitTab, parseCommitTab } from './GitHistory';
import {
  BranchWorktreePopover,
  CommitDialog,
  NewWorktreeDialog,
  worktreeSlug,
  type WorktreeEntry,
} from './GitOpsDialogs';
import { MergeBranchDialog, type MergeDialogPreset, type MergePreviewResult } from './MergeBranchDialog';
import { pickDefaultMergeTarget, resolveWorktreeBaseBranch } from '../mergeDialogModel';
import { CombinedDiffView } from './filepanel/CombinedDiffView';
import { PrStatusBadge } from './PrDialogs';
import { maybeApproveArchiveHook, openWorktreeSpaceModal, WorktreeHookBanner } from './WorktreeSpaceModal';
import {
  adoptReviewFindings,
  deleteReviewMeta,
  getReviewMeta,
  isReviewTab,
  ReviewLaunchDialog,
  type ReviewLaunchPreset,
  ReviewPane,
  reviewTabSession,
} from './ReviewTab';
import { ReviewInlineWidget } from './ReviewInlineWidget';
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
  type OpenPdfFile,
  type OpenUntitledFile,
} from '../fileTabPredicates';
import {
  convertDiffTabToNormal,
  decidePostCloseAction,
  hasOtherTabForDiskPath,
  renameOpenTabInPlace,
  replaceTabPath,
  resolveFallbackTab,
  upsertOpenTab,
} from '../fileTabState';
import { INSERT_COMPOSER, setCopiedRef, toB64 } from '../composerBridge';
import { FileIcon, gitMark, LineStat } from './fileIcons';
import {
  isSideTab,
  sideChatHasMessages,
  SideChatPane,
  sideChatTitle,
  sideTabPath,
  sideTabSession,
  startSideChat,
} from './SideChatTab';
import {
  forgetDesktopSubagentTabs,
  getDesktopSubagentTabs,
  getSubagentMeta,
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
import { isNoteTab, noteTabLabel, noteTabPath, parseNoteTab } from '../noteTabPath';
import type { NotebookViewHandle } from './notebook/NotebookView';
import { Breadcrumbs } from './filepanel/Breadcrumbs';
import { TabBar } from './filepanel/TabBar';
import { Rows } from './filepanel/TreeRows';
import { useCodeNav } from './filepanel/useCodeNav';
import { useFileCache } from './filepanel/useFileCache';
import { useGitState } from './filepanel/useGitState';
import {
  baseName,
  beginWidthDrag,
  blobKey,
  commitTabLabel,
  extOf,
  flatten,
  gitCache,
  gitKey,
  hasFileExt,
  IMAGE_MIME,
  isAbsPath,
  isCsv,
  isHtml,
  isMarkdown,
  isUntitled,
  join,
  MAIN_MIN,
  norm,
  parentOf,
  rootCache,
  rootKey,
  saveStateText,
  SEARCH_LIMIT,
  searchRows,
  sepOf,
  STALE_REOPEN_MS,
  TREE_DEFAULT,
  TREE_MAX,
  TREE_MIN,
  UNTITLED,
  untitledLabel,
  untitledStore,
  unverbatim,
  UPLOAD_MAX,
  visibleExpandedDirs,
  type GitBlob,
  type GitFile,
  type GitInfo,
  type SaveState,
  type TreeRow,
} from './filepanel/utils';

export { beginWidthDrag } from './filepanel/utils';

const NoteTabPane = lazy(() => import('./notes/NoteTabPane').then((m) => ({ default: m.NoteTabPane })));
const NotebookView = lazy(() => import('./notebook/NotebookView').then((m) => ({ default: m.NotebookView })));

const tx = getT('filePanel');
const aiT = getT('browserUse');
const tBg = getT('bgTasks');
const tap = getT('agentPicker');

// The "workspace files" panel on the right of the session page, modeled on the VS Code / Cursor explorer:
// - on desktop the panel always shows the preview area on the left and the tree on the right (collapsible), with a placeholder until a file is opened;
//   on mobile, with no file open it's just the file tree
// - the tree marks git changes (M / U / D); the "Changes" view lists only files changed in this workspace, and opening a changed file shows its diff
// - above the editor are tabs for opened files, then a clickable path; clicking a directory pops up that directory's tree
// - three sidebar views: all files / changes / search (file contents); Ctrl+P quick open, @ for symbols, : to go to a line
// - under Changes, a collapsible commit history box; a file in a commit opens as a read-only diff tab (git:<hash>:<path>)
// - files can be dragged into the input box (inserts @path), and system files dropped on the tree are uploaded to that directory
// - another file can be opened side by side on the right, or two files compared; diffs can be side by side or unified

export function FilePanel({
  hostId,
  cwd,
  baseCwd,
  onSwitchCwd,
  sessionId,
  status,
  visible = true,
  fullscreen,
  onFullscreen,
  onClose,
  onFileOpen,
  standalone,
}: {
  hostId: string;
  cwd: string;
  /** The session's original working directory (differs from cwd when browsing another git worktree) */
  baseCwd?: string;
  /** Switch the file panel to another git worktree directory of the same repository */
  onSwitchCwd?: (nextPath: string) => void;
  sessionId: string;
  /** Session status: refresh the tree and open files when a turn ends */
  status: string;
  /** False when kept mounted in the background via CSS display:none (Option 1A) */
  visible?: boolean;
  fullscreen: boolean;
  onFullscreen: () => void;
  onClose: () => void;
  /** Notify the parent when files are opened / closed: the panel width differs (narrow with only the tree) */
  onFileOpen?: (open: boolean) => void;
  /** Files session: the panel is the whole page (no chat), can't be closed or made full screen, and tabs are kept per session */
  standalone?: boolean;
}) {
  const isOtherWorktree = !!baseCwd && norm(cwd) !== norm(baseCwd);
  const [, lang] = useLang();
  const [hidden, setHidden] = useState(() => lsGet('wp-hidden', true));
  const [root, setRoot] = useState<string | null>(() => rootCache.get(rootKey(hostId, cwd, hidden))?.path ?? null);
  const [kids, setKids] = useState<Record<string, DirEntry[]>>(() => {
    const c = rootCache.get(rootKey(hostId, cwd, hidden));
    return c ? { [c.path]: c.entries } : {};
  });
  // Expanded folders are remembered per host + directory (VS Code keeps them in workspace storage)
  const expKey = `wp-exp-${hostId}/${cwd}`;
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set(lsGet<string[]>(expKey, [])));
  const expandedRef = useRef(expanded);
  expandedRef.current = expanded;
  const expLoaded = useRef(expKey);
  const [file, setFile] = useState<OpenFile | null>(null);
  const [saveState, setSaveState] = useState<SaveState>(null);
  const [saveError, setSaveError] = useState('');
  const [wrap, setWrap] = useState(() => lsGet('wp-wrap', false));
  const [preview, setPreview] = useState(false);
  // Markdown split view: edit on the left, preview on the right, scrolling kept in sync; editorAt / previewAt is the line the other side should scroll to
  const [mdSplit, setMdSplit] = useState(false);
  const [editorAt, setEditorAt] = useState<{ line: number; frac: number; n: number } | null>(null);
  const [previewAt, setPreviewAt] = useState<{ line: number; frac: number; n: number } | null>(null);
  const [mdGoto, setMdGoto] = useState<{ line: number; n: number } | null>(null);
  // Which side drives the scrolling in split view: follow the side the mouse / finger is on, so the two don't trigger each other
  const syncFrom = useRef<'editor' | 'preview'>('editor');
  const sessionKey = skey(hostId, sessionId);
  const hostConnected = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');
  useBrowserProfiles(hostId, hostConnected);
  const treeOpenKey = `wp-tree-${sessionKey}`;
  const viewKey = `wp-view-${sessionKey}`;
  const tabsKey = standalone ? `wp-open-s-${hostId}/${sessionId}` : `wp-open-${hostId}/${cwd}`;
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
  const dragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => dragCleanupRef.current?.(), []);
  const [filter, setFilter] = useState('');
  const [search, setSearch] = useState<{ q: string; paths: string[]; truncated: boolean; error?: boolean } | null>(null);
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  // Opened files (tabs); the current file is file
  const [tabs, setTabs] = useState<string[]>([]);
  const [noteAnchors, setNoteAnchors] = useState<Record<string, { anchor?: string; seq: number }>>({});
  const [noteTitles, setNoteTitles] = useState<Record<string, string>>({});
  const nbMetaRef = useRef<Map<string, { etag: string; hasDetached: boolean }>>(new Map());
  const isIpynb = (p: string) => extOf(p) === 'ipynb';
  const openTabsRef = useRef<string[]>([]);
  const commitTabs = (next: string[] | ((prev: string[]) => string[])) => {
    const resolved = typeof next === 'function' ? next(openTabsRef.current) : next;
    openTabsRef.current = resolved;
    setTabs(resolved);
    return resolved;
  };
  // Native webviews (NativeWeb.tsx) stay parked while their tab is open, so switching tabs doesn't reload them
  const panelId = useRef(`${Math.random()}`).current;
  useLayoutEffect(() => registerWebTabs(panelId, tabs.filter(isWebTab).map((t) => `${hostId}|${t}`)), [tabs, hostId]); // eslint-disable-line react-hooks/exhaustive-deps
  // Later than the webviews' own unmount, which parks them (closing the panel, switching sessions keeps them)
  useEffect(() => () => void setTimeout(() => registerWebTabs(panelId, null), 0), []); // eslint-disable-line react-hooks/exhaustive-deps
  const rel = useCallback(
    (p: string) => {
      if (!root) return p;
      const nr = norm(root);
      const np = norm(p);
      if (np === nr) return '.';
      if (np.startsWith(nr + '/')) return p.slice(root.replace(/[\\/]+$/, '').length).replace(/^[\\/]/, '').replace(/\\/g, '/') || '.';
      return p;
    },
    [root],
  );
  const rawHostSessions = useStore((st) => st.sessions[hostId]);
  const hostSessions = useMemo(() => rawHostSessions ?? [], [rawHostSessions]);
  const sessInfo = useMemo(() => hostSessions.find((x) => x.id === sessionId), [hostSessions, sessionId]);
  const canSideChat = !standalone && !!sessInfo && sessInfo.mode === 'structured' && sessInfo.tool !== 'shell' && sessInfo.tool !== 'files' && sessInfo.tool !== 'browser' && !sessInfo.sideChat;
  // Structured chat sessions with a mounted Composer (excludes Files/Shell/Browser/terminal mode)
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
  const [conflictStatus, setConflictStatus] = useState<{ inConflict: boolean; operation?: string | null; files: string[] } | null>(null);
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
  const [pushing, setPushing] = useState(false);
  const [fetching, setFetching] = useState(false);
  const [gitBusy, setGitBusy] = useState(false);
  const [discarding, setDiscarding] = useState(false);
  const discardingRef = useRef(false);
  const [view, setView] = useState<'all' | 'changes' | 'search'>(() => lsGet(viewKey, 'all'));
  // Default to Cursor-style single-file inline diff with the full file expanded
  const [diffLayout, setDiffLayout] = useState<'split' | 'unified'>(() => lsGet('wp-diff-mode', 'unified'));
  const [diffCollapse, setDiffCollapse] = useState(() => lsGet('wp-diff-fold', false));
  const mergeRef = useRef<MergeDiffHandle>(null);
  const [diffStats, setDiffStats] = useState<DiffRulerStats>({ activeIndex: -1, total: 0 });
  const codeRef = useRef<CodeEditorHandle>(null);
  const notebookRef = useRef<NotebookViewHandle>(null);
  const [treeLoading, setTreeLoading] = useState(false);
  const [loadingDirs, setLoadingDirs] = useState<Set<string>>(() => new Set());
  const [openingPath, setOpeningPath] = useState<string | null>(null);
  const treeGenRef = useRef(0);
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  // Make the editor jump to a line (search results, outline, : line number, context pills)
  const [goto, setGoto] = useState<GotoTarget | null>(null);
  const [quick, setQuick] = useState<QuickMode | null>(null);
  // Another file opened side by side on the right (read-only); compare diffs the current file against another
  const [second, setSecond] = useState<OpenFile | null>(null);
  const [compare, setCompare] = useState<{ path: string; text: string; replace?: boolean } | null>(null);
  // "Find in folder" from the tree: the search view fills "files to include" with it
  const [grepInclude, setGrepInclude] = useState<{ value: string; n: number } | null>(null);
  // "Open in Search" from Peek References: populate query in GrepPanel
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
  // Commit file tab: the title toggles the full commit details (there's no hover tooltip on phones)
  const [commitInfo, setCommitInfo] = useState(false);
  const [dropDir, setDropDir] = useState<string | null>(null);
  const [uploading, setUploading] = useState(0);
  const isLocal = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.config.kind === 'local');
  const hostName = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.config.name) || hostId;
  const connected = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');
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
    if (
      connected &&
      activeReviewId &&
      (!activeReviewData.loaded || !activeReviewData.subscribed || activeReviewData.maxSeq > activeReviewData.contiguousSeq)
    ) {
      loadSession(hostId, activeReviewId).catch(() => {});
    }
  }, [connected, hostId, activeReviewId, activeReviewData.loaded, activeReviewData.subscribed]);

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
  // Files changed by tools in this session: norm(absolute path) -> each edit made to that file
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
      // Ignore late debounced/unmount flushes for tabs that have already been closed during fallback.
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

  const hasUnsyncedEdits = useCallback(
    () =>
      !!codeRef.current?.isDirty() ||
      (mergeEditableRef.current && !!mergeRef.current?.isDirty()) ||
      !!notebookRef.current?.isDirty(),
    [],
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

  /** quiet: restoring remembered folders; one that no longer exists is just forgotten */
  const load = useCallback(
    async (dir: string, quiet = false) => {
      if (!quiet) {
        setLoadingDirs((s) => {
          const n = new Set(s);
          n.add(dir);
          return n;
        });
      }
      try {
        const r = await rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path: dir, showHidden: hidden });
        setKids((k) => ({ ...k, [dir]: r.entries }));
        return r.path;
      } catch (e) {
        if (quiet) {
          setExpanded((x) => {
            if (!x.has(dir)) return x;
            const n = new Set(x);
            n.delete(dir);
            return n;
          });
        } else errorToast(e);
        return null;
      } finally {
        if (!quiet) {
          setLoadingDirs((s) => {
            if (!s.has(dir)) return s;
            const n = new Set(s);
            n.delete(dir);
            return n;
          });
        }
      }
    },
    [hostId, hidden],
  );

  const loadDirsBatched = useCallback(
    async (dirs: string[], gen: number) => {
      if (!dirs.length) return;
      const CONCURRENCY = 4;
      const batchKids: Record<string, DirEntry[]> = {};
      const missing: string[] = [];
      let idx = 0;
      const worker = async () => {
        while (idx < dirs.length && treeGenRef.current === gen) {
          const d = dirs[idx++];
          try {
            const r = await rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path: d, showHidden: hidden });
            batchKids[d] = r.entries;
          } catch {
            missing.push(d);
          }
        }
      };
      await Promise.all(Array.from({ length: Math.min(CONCURRENCY, dirs.length) }, worker));
      if (treeGenRef.current !== gen) return;
      if (Object.keys(batchKids).length) {
        setKids((k) => ({ ...k, ...batchKids }));
      }
      if (missing.length) {
        const drop = new Set(missing);
        setExpanded((x) => {
          let changed = false;
          const next = new Set<string>();
          for (const d of x) {
            if (drop.has(d)) changed = true;
            else next.add(d);
          }
          return changed ? next : x;
        });
      }
    },
    [hostId, hidden],
  );

  // Root directory: fs.list normalizes ~ and relative forms into absolute paths
  useEffect(() => {
    const gen = ++treeGenRef.current;
    clearFileCache();
    const key = rootKey(hostId, cwd, hidden);
    const c = rootCache.get(key);
    setKids(c ? { [c.path]: c.entries } : {});
    if (c) setRoot(c.path);
    // Switched to another directory without remounting: take that directory's remembered folders
    let want = expandedRef.current;
    if (expLoaded.current !== expKey) {
      expLoaded.current = expKey;
      want = new Set(lsGet<string[]>(expKey, []));
      setExpanded(want);
    }
    setTreeLoading(true);
    rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path: cwd, showHidden: hidden })
      .then((r) => {
        if (treeGenRef.current !== gen) return;
        rootCache.set(key, { path: r.path, entries: r.entries });
        setRoot(r.path);
        setKids((k) => ({ ...k, [r.path]: r.entries }));
        const pre = norm(r.path) + '/';
        const stale = [...want].filter((d) => !norm(d).startsWith(pre));
        if (stale.length) setExpanded((x) => new Set([...x].filter((d) => !stale.includes(d))));
        const toLoad = visibleExpandedDirs(r.path, want);
        return loadDirsBatched(toLoad, gen);
      })
      .catch(errorToast)
      .finally(() => {
        if (treeGenRef.current === gen) setTreeLoading(false);
      });
  }, [hostId, cwd, hidden]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (expLoaded.current === expKey) lsSet(expKey, [...expanded].slice(-300));
  }, [expanded, expKey]);

  const prevConnectedRef = useRef(connected);
  useEffect(() => {
    const was = prevConnectedRef.current;
    prevConnectedRef.current = connected;
    if (was || !connected) return;
    if (!root) {
      const gen = ++treeGenRef.current;
      const key = rootKey(hostId, cwd, hidden);
      const want = expandedRef.current;
      setTreeLoading(true);
      rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path: cwd, showHidden: hidden })
        .then((r) => {
          if (treeGenRef.current !== gen) return;
          rootCache.set(key, { path: r.path, entries: r.entries });
          setRoot(r.path);
          setKids((k) => ({ ...k, [r.path]: r.entries }));
          const pre = norm(r.path) + '/';
          const stale = [...want].filter((d) => !norm(d).startsWith(pre));
          if (stale.length) setExpanded((x) => new Set([...x].filter((d) => !stale.includes(d))));
          return loadDirsBatched(visibleExpandedDirs(r.path, want), gen);
        })
        .catch(errorToast)
        .finally(() => {
          if (treeGenRef.current === gen) setTreeLoading(false);
        });
      loadGit(true);
    } else {
      refreshTree();
    }
    const cur = fileRef.current;
    if (cur && !isDirtyOpenFile(cur) && !hasUnsyncedEdits() && isReloadableTextDiskTab(cur)) {
      void revalidateActiveRef.current(cur, true, cur.path);
    }
  }, [connected]); // eslint-disable-line react-hooks/exhaustive-deps

  const prevVisibleRef = useRef(visible);
  useEffect(() => {
    const was = prevVisibleRef.current;
    prevVisibleRef.current = visible;
    if (!was && visible) {
      if (Date.now() - lastGitFetchAtRef.current > STALE_REOPEN_MS) {
        loadGit(true);
      }
      const cur = fileRef.current;
      if (cur && !isDirtyOpenFile(cur) && !hasUnsyncedEdits() && isReloadableTextDiskTab(cur)) {
        void revalidateActiveRef.current(cur, true, cur.path);
      }
    }
  }, [visible, loadGit, hasUnsyncedEdits]);

  const refreshTree = () => {
    if (!root) return;
    clearFileCache();
    const gen = ++treeGenRef.current;
    setTreeLoading(true);
    load(root)
      .then(() => loadDirsBatched(visibleExpandedDirs(root, expandedRef.current), gen))
      .finally(() => {
        if (treeGenRef.current === gen) setTreeLoading(false);
      });
    loadGit();
  };

  // ---------- Filter: search the whole project 160 ms after typing stops ----------
  const q = filter.trim();
  useEffect(() => {
    if (!q || !root) {
      setSearch(null);
      return;
    }
    let alive = true;
    const t = setTimeout(() => {
      rpc<{ path: string; isDir: boolean }[]>(hostId, 'fs.search', { root, query: q, limit: SEARCH_LIMIT })
        .then((r) => {
          if (!alive) return;
          const files = r.filter((x) => !x.isDir).map((x) => x.path);
          // Prefer substring filtering; if nothing contains the text, fall back to fuzzy matching
          const ql = q.toLowerCase();
          const exact = files.filter((p) => p.toLowerCase().includes(ql));
          setSearch({ q, paths: exact.length ? exact : files, truncated: r.length >= SEARCH_LIMIT });
          setCollapsed(new Set());
        })
        .catch(() => alive && setSearch({ q, paths: [], truncated: false, error: true }));
    }, 160);
    return () => {
      alive = false;
      clearTimeout(t);
    };
  }, [q, root, hostId]);

  const toggle = (dir: string) => {
    const next = new Set(expanded);
    if (next.has(dir)) next.delete(dir);
    else {
      next.add(dir);
      if (!kids[dir]) void load(dir);
      const unloadedSubs = visibleExpandedDirs(dir, next).filter((d) => !kids[d]);
      if (unloadedSubs.length) void loadDirsBatched(unloadedSubs, treeGenRef.current);
    }
    setExpanded(next);
  };

  // ---------- Opening and saving files ----------

  const readFileWithMeta = async (
    path: string,
    quiet = false,
    force = false,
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
      try {
        if (ct.baseHash) {
          const r = await rpc<{ files: { path: string; status: string; diff: string }[] }>(hostId, 'git.reviewScope', {
            cwd,
            mode: 'range',
            range: `${ct.baseHash}..${ct.hash}`,
            diff: true,
            paths: [ct.rel],
          });
          const f = r.files.find((x) => x.path === ct.rel);
          const rangeLabel = `${ct.baseHash.slice(0, 7)}..${ct.hash.slice(0, 7)}`;
          const commit = { hash: ct.hash, baseHash: ct.baseHash, rel: ct.rel, subject: rangeLabel, message: '', author: '', time: 0, status: f?.status ?? '', diff: f?.diff ?? '' };
          return { file: { kind: 'commit', path, rev: nextFileRev(), commit }, fromCache: false };
        }
        const r = await rpc<{ hash: string; author: string; time: number; message: string; files: { path: string; status: string; diff: string }[] }>(hostId, 'git.show', {
          cwd,
          hash: ct.hash,
          paths: [ct.rel],
        });
        const f = r.files.find((x) => x.path === ct.rel);
        const commit = { hash: r.hash, rel: ct.rel, subject: r.message.split('\n')[0], message: r.message, author: r.author, time: r.time, status: f?.status ?? '', diff: f?.diff ?? '' };
        return { file: { kind: 'commit', path, rev: nextFileRev(), commit }, fromCache: false };
      } catch (e) {
        if (!quiet) errorToast(e);
        return null;
      }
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
    const mime = IMAGE_MIME[extOf(diskPath)];
    try {
      let opened: OpenDiskFile;
      if (mime) {
        if (isLocal && (await supportsImagePdfStreamPreview())) {
          const r = await previewFileUrl(hostId, diskPath, 'image');
          opened = {
            kind: 'image',
            path: unverbatim(r.path || diskPath),
            size: r.size ?? 0,
            modified: r.modified ?? 0,
            image: r.url,
            rev: nextFileRev(),
          };
        } else {
          const r = await rpc<{ path: string; size: number; modified: number; base64: string }>(hostId, 'fs.read', { path: diskPath, image: true });
          opened = { kind: 'image', path: unverbatim(r.path || diskPath), size: r.size, modified: r.modified, image: `data:${mime};base64,${r.base64}`, rev: nextFileRev() };
        }
      } else if (extOf(diskPath) === 'pdf') {
        if (isLocal && (await supportsImagePdfStreamPreview())) {
          const r = await previewFileUrl(hostId, diskPath, 'pdf');
          opened = {
            kind: 'pdf',
            path: unverbatim(r.path || diskPath),
            size: r.size ?? 0,
            modified: r.modified ?? 0,
            pdfSrc: r.url,
            rev: nextFileRev(),
          };
        } else {
          const r = await rpc<{ path: string; size: number; modified: number; base64: string }>(hostId, 'fs.read', { path: diskPath, raw: true });
          opened = { kind: 'pdf', path: unverbatim(r.path || diskPath), size: r.size, modified: r.modified, pdf: r.base64, rev: nextFileRev() };
        }
      } else if (VIDEO_EXTS.has(extOf(diskPath)) || AUDIO_EXTS.has(extOf(diskPath))) {
        const mediaKind = VIDEO_EXTS.has(extOf(diskPath)) ? 'video' : 'audio';
        try {
          const r = await previewFileUrl(hostId, diskPath, mediaKind);
          opened = {
            kind: mediaKind,
            path: unverbatim(r.path || diskPath),
            size: r.size ?? 0,
            modified: r.modified ?? 0,
            mediaSrc: r.url,
            rev: nextFileRev(),
          };
        } catch (err) {
          const errKey = (err as { detail?: { key?: string } } | null)?.detail?.key;
          if (
            errKey === 'fs.notVideo' ||
            errKey === 'fs.notAudio' ||
            errKey === 'fs.fileTooLarge' ||
            errKey === 'fs.fileTooLargeWithSize' ||
            errKey === 'fs.tooLarge'
          ) {
            try {
              const r = await rpc<FsReadResult>(hostId, 'fs.read', { path: diskPath });
              opened = {
                kind: 'binary',
                path: unverbatim(r.path || diskPath),
                size: r.size,
                modified: r.modified,
                rev: nextFileRev(),
              };
            } catch {
              opened = {
                kind: 'binary',
                path: unverbatim(diskPath),
                size: 0,
                modified: 0,
                rev: nextFileRev(),
              };
            }
          } else {
            throw err;
          }
        }
      } else if (isIpynb(diskPath)) {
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
      } else {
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
      if (!quiet) errorToast(e);
      return null;
    }
  };

  const readFile = async (path: string, quiet = false, force = false): Promise<OpenFile | null> =>
    (await readFileWithMeta(path, quiet, force))?.file ?? null;

  const revalidateFile = async (cached: OpenDiskFile, reqPath?: string): Promise<OpenDiskFile | 'unchanged'> => {
    const wantsDiff = isDiffTab(cached.path);
    const targetPath = stripDiffTabPrefix(reqPath ?? cached.path);
    const wrapTab = (f: OpenDiskFile): OpenDiskFile => (wantsDiff ? { ...f, path: diffTabPath(f.path) } : f);
    if (cached.kind === 'video' || cached.kind === 'audio') {
      const r = await previewFileUrl(hostId, targetPath, cached.kind);
      if (r.modified === cached.modified && r.size === cached.size && r.url === cached.mediaSrc) return 'unchanged';
      const fresh: OpenDiskFile = {
        kind: cached.kind,
        path: unverbatim(r.path || targetPath),
        size: r.size ?? 0,
        modified: r.modified ?? 0,
        mediaSrc: r.url,
        rev: nextFileRev(),
      };
      putCachedFile(fresh);
      return wrapTab(fresh);
    }
    const canStreamCached =
      isLocal &&
      ((cached.kind === 'image' && isStreamingImageSrc(cached.image)) || (cached.kind === 'pdf' && !!cached.pdfSrc)) &&
      (await supportsImagePdfStreamPreview());
    if (canStreamCached) {
      const mode = cached.kind === 'image' ? 'image' : 'pdf';
      const prevUrl = cached.kind === 'image' ? cached.image : cached.pdfSrc;
      const r = await previewFileUrl(hostId, targetPath, mode);
      if (r.modified === cached.modified && r.size === cached.size && r.url === prevUrl) return 'unchanged';
      const fresh: OpenDiskFile =
        mode === 'image'
          ? {
              kind: 'image',
              path: unverbatim(r.path || targetPath),
              size: r.size ?? 0,
              modified: r.modified ?? 0,
              image: r.url,
              rev: nextFileRev(),
            }
          : {
              kind: 'pdf',
              path: unverbatim(r.path || targetPath),
              size: r.size ?? 0,
              modified: r.modified ?? 0,
              pdfSrc: r.url,
              rev: nextFileRev(),
            };
      putCachedFile(fresh);
      return wrapTab(fresh);
    }
    const mime = cached.kind === 'image' ? IMAGE_MIME[extOf(targetPath)] : undefined;
    if (cached.kind === 'image' && mime) {
      const r = await rpc<{ unchanged?: boolean; path: string; size: number; modified: number; base64?: string }>(hostId, 'fs.read', {
        path: targetPath,
        image: true,
        ifModified: cached.modified,
        ifSize: cached.size,
      });
      if (r.unchanged) return 'unchanged';
      const dataUrl = `data:${mime};base64,${r.base64 ?? ''}`;
      if (r.modified === cached.modified && r.size === cached.size && dataUrl === cached.image) return 'unchanged';
      const fresh: OpenImageFile = {
        kind: 'image',
        path: unverbatim(r.path || targetPath),
        size: r.size,
        modified: r.modified,
        image: dataUrl,
        rev: nextFileRev(),
      };
      putCachedFile(fresh);
      return wrapTab(fresh);
    }
    if (cached.kind === 'pdf' && cached.pdf) {
      const r = await rpc<{ unchanged?: boolean; path: string; size: number; modified: number; base64?: string }>(hostId, 'fs.read', {
        path: targetPath,
        raw: true,
        ifModified: cached.modified,
        ifSize: cached.size,
      });
      if (r.unchanged) return 'unchanged';
      const b64 = r.base64 ?? '';
      if (r.modified === cached.modified && r.size === cached.size && b64 === cached.pdf) return 'unchanged';
      const fresh: OpenPdfFile = {
        kind: 'pdf',
        path: unverbatim(r.path || targetPath),
        size: r.size,
        modified: r.modified,
        pdf: b64,
        rev: nextFileRev(),
      };
      putCachedFile(fresh);
      return wrapTab(fresh);
    }
    if (isIpynb(targetPath)) {
      try {
        const r = await rpc<{ path: string; content: string; size: number; modified: number; etag: string; detachedCount?: number; hasDetached?: boolean }>(
          hostId,
          'fs.readNotebook',
          { path: targetPath },
        );
        const cleanPath = unverbatim(r.path || targetPath);
        const prevMeta = nbMetaRef.current.get(norm(cleanPath));
        nbMetaRef.current.set(norm(cleanPath), {
          etag: r.etag,
          hasDetached: Boolean((r.detachedCount ?? 0) > 0 || r.hasDetached),
        });
        if (
          cached.kind === 'text' &&
          r.modified === cached.modified &&
          r.size === cached.size &&
          r.content === cached.content &&
          prevMeta?.etag === r.etag
        ) {
          return 'unchanged';
        }
        const fresh: OpenDiskFile = {
          kind: 'text',
          path: cleanPath,
          content: r.content,
          draft: r.content,
          truncated: false,
          size: r.size,
          modified: r.modified,
          rev: nextFileRev(),
        };
        putCachedFile(fresh);
        return wrapTab(fresh);
      } catch (err) {
        if (!isUnknownMethod(err)) throw err;
      }
    }
    const r = await rpc<{ unchanged?: boolean } & FsReadResult>(hostId, 'fs.read', {
      path: targetPath,
      ifModified: cached.modified,
      ifSize: cached.size,
    });
    if (r.unchanged) return 'unchanged';
    if (
      r.modified === cached.modified &&
      r.size === cached.size &&
      (cached.kind === 'text'
        ? !r.binary && r.content === cached.content && r.truncated === cached.truncated && !!r.notUtf8 === !!cached.notUtf8
        : cached.kind === 'binary' && r.binary)
    ) {
      return 'unchanged';
    }
    const fresh = openFileFromFsRead(r, nextFileRev());
    putCachedFile(fresh);
    return wrapTab(fresh);
  };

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

  const fallbackStreamingImage = async (target: OpenImageFile): Promise<boolean> => {
    if (!isStreamingImageSrc(target.image)) return false;
    const diskPath = stripDiffTabPrefix(target.path);
    const mime = IMAGE_MIME[extOf(diskPath)];
    if (!mime) return false;
    const attemptKey = `${hostId}\n${target.path}#${target.rev}`;
    if (imageFallbackTriedRef.current.has(attemptKey)) return false;
    imageFallbackTriedRef.current.add(attemptKey);
    const gen = treeGenRef.current;
    try {
      const r = await rpc<{ path: string; size: number; modified: number; base64: string }>(hostId, 'fs.read', {
        path: diskPath,
        image: true,
      });
      if (
        treeGenRef.current !== gen ||
        fileRef.current?.kind !== 'image' ||
        fileRef.current.path !== target.path ||
        fileRef.current.rev !== target.rev ||
        !openTabsRef.current.includes(target.path)
      ) {
        return false;
      }
      const freshDisk: OpenImageFile = {
        kind: 'image',
        path: diskPath,
        size: r.size,
        modified: r.modified,
        image: `data:${mime};base64,${r.base64}`,
        rev: nextFileRev(),
      };
      // Evict the stale streaming entry first so >2MB images still clear it even when putCachedFile skips caching.
      dropCachedFile(diskPath);
      putCachedFile(freshDisk);
      const fresh: OpenImageFile = { ...freshDisk, path: target.path };
      fileRef.current = fresh;
      setFile(fresh);
      return true;
    } catch {
      if (treeGenRef.current === gen) {
        dropCachedFile(diskPath);
      }
      return false;
    }
  };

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
  /** Active diff map for the current Changes scope: uncommitted vs HEAD, branch vs merge-base, or per-turn checkpoint */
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
  /** Changes to this file: in a git repo, working tree vs HEAD, branch vs merge-base, or turn checkpoint; otherwise session tool edits */
  const diffOf = (path: string): FileDiff | null => {
    const g = diffGitOf(path);
    const d = g?.diff || fileDiffs[diffCacheKey(path)];
    if (g && d) return { path: g.rel, unified: d.slice(Math.max(0, d.indexOf('@@'))) };
    return null;
  };
  /** Outside a git repo, each edit tools made to this file in the session (each is a snippet, shown separately) */
  const sessionDiffsOf = (path: string): FileDiff[] => (gitReady && !git ? touched.get(diskNorm(path)) ?? [] : []);
  /** Whether this file has changes to view (the diff may not have arrived yet) */
  const hasChange = (path: string) => !!diffGitOf(path) || sessionDiffsOf(path).length > 0;
  hasChangeRef.current = hasChange;
  isDeletedRef.current = (path: string) => {
    const g = diffGitOf(path);
    return !!g && gitMark(g.status)[0] === 'D';
  };

  const isDiff = isDiffTab(file?.path);
  const curDiskPath = file && isWorkspaceFileTab(file) && file.kind !== 'untitled' ? stripDiffTabPrefix(file.path) : null;

  // Fetch the diff when a changed file is opened in a diff tab
  const curKey = curDiskPath ? norm(curDiskPath) : '';
  const curDiffCacheKey = curDiskPath ? diffCacheKey(curDiskPath) : '';
  const curGit = curDiskPath ? diffGitOf(curDiskPath) : undefined;
  useEffect(() => {
    if (!isDiff || !curKey || !curGit || curGit.diff || curDiffCacheKey in fileDiffs) return;
    const k = curDiffCacheKey;
    const gen = gitCacheGenRef.current;
    const inflightKey = `${gen}\n${hostId}\n${cwd}\n${k}`;
    if (diffInFlightRef.current.has(inflightKey)) return;
    diffInFlightRef.current.add(inflightKey);
    const req =
      diffScope === 'turn' && activeTurnCkpt?.endRef
        ? rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.refDiff', {
            cwd,
            baseRef: activeTurnCkpt.baseRef,
            endRef: activeTurnCkpt.endRef,
            paths: [curGit.rel],
          })
        : diffScope === 'branch'
          ? rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.branchDiff', {
              cwd,
              base: branchBase || undefined,
              paths: [curGit.rel],
            })
          : rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.changes', {
              cwd,
              paths: curGit.oldPath ? [curGit.rel, curGit.oldPath] : [curGit.rel],
            });
    req
      .then((r) => {
        if (gitCacheGenRef.current !== gen) return;
        setFileDiffs((m) => ({ ...m, [k]: r.files.find((f) => f.path === curGit.rel)?.diff ?? '' }));
      })
      .catch(() => {
        if (gitCacheGenRef.current !== gen) return;
        setFileDiffs((m) => ({ ...m, [k]: '' }));
      })
      .finally(() => diffInFlightRef.current.delete(inflightKey));
  }, [isDiff, curKey, curDiffCacheKey, curGit, fileDiffs, diffScope, branchBase, activeTurnCkpt?.baseRef, activeTurnCkpt?.endRef]); // eslint-disable-line react-hooks/exhaustive-deps
  // Status unchanged but the content may have changed again: refetch the current file's diff in the background and swap it in when it arrives, without showing "loading"
  refreshCurDiff.current = () => {
    if (!isDiff || !curKey || !curGit || !(curDiffCacheKey in fileDiffs) || diffScope === 'turn') return;
    const k = curDiffCacheKey;
    const gen = gitCacheGenRef.current;
    const inflightKey = `${gen}\n${hostId}\n${cwd}\n${k}`;
    if (diffInFlightRef.current.has(inflightKey)) return;
    diffInFlightRef.current.add(inflightKey);
    const req =
      diffScope === 'branch'
        ? rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.branchDiff', {
            cwd,
            base: branchBase || undefined,
            paths: [curGit.rel],
          })
        : rpc<{ files: { path: string; diff: string }[] }>(hostId, 'git.changes', {
            cwd,
            paths: curGit.oldPath ? [curGit.rel, curGit.oldPath] : [curGit.rel],
          });
    req
      .then((r) => {
        if (gitCacheGenRef.current !== gen) return;
        const d = r.files.find((f) => f.path === curGit.rel)?.diff ?? '';
        setFileDiffs((m) => (m[k] === d ? m : { ...m, [k]: d }));
      })
      .catch(() => {})
      .finally(() => diffInFlightRef.current.delete(inflightKey));
  };
  // When a diff tab no longer has uncommitted changes (e.g. just committed or reverted), convert/focus its normal file tab
  // (or close it cleanly if a deleted file's deletion was committed).
  const prevGitHeadRef = useRef<string | null | undefined>(git?.head);
  useEffect(() => {
    if (diffScope !== 'uncommitted' || !gitReady || gitLoading || discarding || discardingRef.current) return;
    const headChanged = prevGitHeadRef.current !== undefined && git?.head !== prevGitHeadRef.current;
    prevGitHeadRef.current = git?.head;
    // After a commit (HEAD changed), drop background diff tabs that already have a normal sibling tab and no longer differ.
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

  /** Whether to open the preview when opening a file: CSV defaults to the table; Markdown reuses the last choice of source / split / preview, and isn't preview-only when jumping to a line */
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

  /** diff: open the independent `diff:<path>` tab (e.g. from Changes, Review, or diff code-nav); at: jump to line/col/side after opening.
   *  Returns explicit outcome so history jumps only commit after the target opens cleanly. */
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
      // Only flush/prompt for the active file if its tab is still open (not already closed mid-fallback).
      // Switching between a file's normal tab and its `diff:` tab shares the same dirty draft seamlessly (VS Code model).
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
      // The live picture / side chat / note tab needs the room: hide the tree for this session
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
  // A file link or context pill in chat (SessionActions.openFileInPanel): taken on mount too, since a closed panel mounts after the event.
  // Through a ref, so the listener always calls the openFile of the latest render
  const openFileRef = useRef(openFile);
  openFileRef.current = openFile;
  openFileInternalRef.current = openFileInternal;
  /** Like VS Code's "Reveal in Explorer" for a folder: expand it and its parents in the tree, focus and scroll to its row.
   *  False when path isn't a folder (fs.list fails), so the caller opens it as a file */
  const revealDir = async (path: string): Promise<boolean> => {
    let r: { path: string; entries: DirEntry[] };
    try {
      r = await rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path, showHidden: hidden });
    } catch {
      return false;
    }
    const dir = unverbatim(r.path);
    // A panel that just mounted may not have its root yet
    let top = root ?? rootCache.get(rootKey(hostId, cwd, hidden))?.path;
    if (!top) {
      try {
        top = (await rpc<{ path: string }>(hostId, 'fs.list', { path: cwd, showHidden: hidden })).path;
      } catch {
        return true;
      }
    }
    top = unverbatim(top);
    const nr = norm(top);
    const nd = norm(dir);
    if (nd !== nr && !nd.startsWith(nr + '/')) {
      toast(tx('folderIsOutsideTheWorkspace', { v: dir }));
      return true;
    }
    // The folder and its parents below the root, spelled the way fs.list spells tree paths (the root's separator)
    const chain: string[] = [];
    let cur = top;
    for (const part of dir.slice(top.length).split(/[\\/]/).filter(Boolean)) chain.push((cur = join(cur, part)));
    setKids((k) => ({ ...k, [chain[chain.length - 1] ?? top]: r.entries }));
    const nextExpanded = new Set([...expandedRef.current, ...chain]);
    for (const d of chain.slice(0, -1)) if (!kids[d]) load(d, true);
    const unloadedSubs = visibleExpandedDirs(top, nextExpanded).filter((d) => d !== chain[chain.length - 1] && !kids[d]);
    if (unloadedSubs.length) void loadDirsBatched(unloadedSubs, treeGenRef.current);
    setExpanded(nextExpanded);
    setFilter('');
    pickView('all');
    setTree(true);
    const target = chain[chain.length - 1];
    if (target) {
      setFocusKey(target);
      lastRow.current = { path: target, isDir: true };
      // Rows render after the parents load; the virtualized list scrolls by focus itself, short lists by element
      setTimeout(() => treeBox.current?.querySelector(`[data-key="${CSS.escape(target)}"]`)?.scrollIntoView({ block: 'center' }), 300);
    }
    return true;
  };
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
                // Re-run loudly once to surface actual permission / missing-file toast if neither worked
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

  // ---------- When the tab bar overflows: scroll the current tab into view and add a dropdown on the right listing all tabs (like VS Code) ----------
  const tabsRef = useRef<HTMLDivElement>(null);
  const [tabsOverflow, setTabsOverflow] = useState(false);
  const [tabsMoreRight, setTabsMoreRight] = useState(false);
  const measureTabs = () => {
    const el = tabsRef.current;
    const ov = !!el && el.scrollWidth > el.clientWidth + 1;
    setTabsOverflow(ov);
    setTabsMoreRight(ov && el!.scrollLeft + el!.clientWidth < el!.scrollWidth - 1);
  };
  // Scroll the current tab into view: only change the tab bar's own scrollLeft (scrollIntoView would scroll outer containers too)
  const revealActiveTab = () => {
    const bar = tabsRef.current;
    const tab = bar?.querySelector<HTMLElement>('.wp-ftab.active');
    if (!bar || !tab) return;
    const b = bar.getBoundingClientRect();
    const r = tab.getBoundingClientRect();
    const left = r.left - b.left + bar.scrollLeft;
    const right = left + r.width;
    const pad = r.width + 16 <= bar.clientWidth ? 16 : 0;
    if (left < bar.scrollLeft) bar.scrollLeft = left;
    else if (right > bar.scrollLeft + bar.clientWidth - pad) {
      bar.scrollLeft = Math.min(bar.scrollWidth - bar.clientWidth, right - bar.clientWidth + pad);
    }
  };
  useEffect(() => {
    const el = tabsRef.current;
    if (!el) return;
    // When the panel narrows / is resized, keep the current file's tab visible
    const ro = new ResizeObserver(() => {
      revealActiveTab();
      measureTabs();
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [!!file]); // eslint-disable-line react-hooks/exhaustive-deps
  useLayoutEffect(() => {
    revealActiveTab();
    measureTabs();
  }, [file?.path, tabs.length]);
  const tabsMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu(
      { clientX: r.right - 260, clientY: r.bottom + 4 },
      [...tabs].reverse().map((t) => {
        const isRevSide = isSideTab(t) && !!(sideTabInfo(t)?.review || getReviewMeta(sideTabSession(t)));
        const isDiffT = isDiffTab(t);
        const dp = isDiffT ? stripDiffTabPrefix(t) : t;
        const dirHint = rel(parentOf(dp)) === '.' ? '' : rel(parentOf(dp));
        const parsedNote = isNoteTab(t) ? parseNoteTab(t) : null;
        return {
          label: isSideTab(t)
            ? sideTabLabel(t)
            : isSubagentTab(t)
              ? subagentTabInfo(t).label
              : isReviewTab(t)
                ? reviewTabLabel(t)
                : isNoteTab(t)
                  ? (noteTitles[t] || noteTabLabel(t))
                  : isWebTab(t)
                    ? webTabTitle(t)
                    : commitTabLabel(t) ?? nameOf(t),
          icon: isSideTab(t)
            ? isRevSide
              ? 'review'
              : 'sideChat'
            : isSubagentTab(t)
              ? 'chat'
              : isReviewTab(t)
                ? 'review'
                : isNoteTab(t)
                  ? (parsedNote?.path.toLowerCase().endsWith('.ipynb')
                      ? 'code'
                      : /\.html?$/i.test(parsedNote?.path ?? '')
                        ? 'globe'
                        : 'note')
                  : isWebTab(t)
                    ? 'globe'
                    : isCommitTab(t) || isDiffT
                      ? 'diff'
                      : 'file',
          hint: isSideTab(t) || isSubagentTab(t) || isReviewTab(t) || isCommitTab(t) || isUntitled(t)
            ? undefined
            : isNoteTab(t)
              ? parsedNote?.path
              : isWebTab(t)
              ? (!isAiTab(t) && parseWebTab(t).profileId
                  ? (getCachedBrowserProfile(hostId, parseWebTab(t).profileId)?.name ?? parseWebTab(t).profileId)
                  : undefined)
              : isDiffT
                ? (dirHint ? `${tx('diffTabBadge')} · ${dirHint}` : tx('diffTabBadge'))
                : dirHint || undefined,
          active: t === file?.path,
          run: () => openFile(t),
        };
      }),
    );
  };

  /** Open a new browser tab; an empty url means a new tab page (lists ports on the host) */
  const openWeb = (url = '') => {
    if (url.startsWith('file:')) {
      openFile(WEB_PREFIX + url);
      return;
    }
    const cached = getCachedBrowserProfiles(hostId);
    if (cached.length === 0 && hostConnected) {
      void refreshBrowserProfiles(hostId)
        .catch(() => [])
        .then((list) => {
          const pid = resolveSessionWebProfileId(hostId, sessionKey, list);
          openFile(buildUniqueWebTabKey({ url, profileId: pid }, openTabsRef.current));
        });
      return;
    }
    const pid = resolveSessionWebProfileId(hostId, sessionKey, cached);
    openFile(buildUniqueWebTabKey({ url, profileId: pid }, openTabsRef.current));
  };
  /** The browser tab changed its URL: replace the tab key in place */
  const navigateWeb = (from: string, to: string) => {
    if (from === to || !openTabsRef.current.includes(from)) return;
    commitTabs((t) => renameOpenTabInPlace(t, from, to) ?? t);
    const cur = fileRef.current;
    if (cur && cur.kind === 'web' && cur.path === from) {
      const next: OpenFile = { ...cur, path: to, rev: nextFileRev() };
      fileRef.current = next;
      setFile((c) => (c && c.kind === 'web' && c.path === from ? next : c));
    }
  };

  const cleanupReviewTab = (t: string) => {
    if (!isReviewTab(t)) return;
    const rsid = reviewTabSession(t);
    deleteReviewMeta(rsid);
    deleteChatScrollState(skey(hostId, rsid));
    deleteReviewPaneState(skey(hostId, rsid));
    pruneNavHistory((p) => p !== t);
    rpc(hostId, 'session.delete', { sessionId: rsid }).catch(() => {});
  };
  /** Closing an unused normal side chat deletes it automatically; review side chats and used side chats remain reopenable */
  const cleanupSideTab = (t: string) => {
    if (!isSideTab(t)) return;
    const ssid = sideTabSession(t);
    const s = hostSessions.find((x) => x.id === ssid);
    if (!s || s.review || getReviewMeta(ssid)) return;
    if (sideChatHasMessages(hostId, ssid, s)) return;
    // The client snapshot can lag a just-sent message (draft cleared, event not yet arrived):
    // let the server's full message index veto the auto-delete; on any doubt keep the session
    rpc<{ items?: unknown[] }>(hostId, 'session.userMessages', { sessionId: ssid })
      .then((r) => {
        if ((r.items ?? []).length === 0) {
          deleteChatScrollState(skey(hostId, ssid));
          deleteReviewPaneState(skey(hostId, ssid));
          pruneNavHistory((p) => p !== t);
          return rpc(hostId, 'session.delete', { sessionId: ssid });
        }
      })
      .catch(() => {});
  };
  const sideTabInfo = (t: string) => hostSessions.find((x) => x.id === sideTabSession(t));
  const sideTabLabel = (t: string) => sideChatTitle(sideTabInfo(t));
  const subagentTabInfo = (t: string) => {
    const ownerSid = subagentTabOwnerSession(t, sessionId);
    const tid = subagentTabTaskId(t);
    const ownerSess = hostSessions.find((x) => x.id === ownerSid);
    const liveTask = ownerSess?.backgroundTasks?.find((b) => b.id === tid);
    const meta = getSubagentMeta(hostId, ownerSid, tid);
    const running = !!liveTask;
    const status = running ? 'running' : meta?.status ?? 'completed';
    const raw = liveTask?.description || meta?.title || tid.slice(0, 8);
    const label = running ? tBg('tabLabelLive', { title: raw }) : tBg('tabLabelHistory', { title: raw });
    return { label, running, status };
  };
  const reviewTabLabel = (t: string) => {
    const rsid = reviewTabSession(t);
    const meta = getReviewMeta(rsid);
    const reviewSess = hostSessions.find((x) => x.id === rsid);
    const hello = hostStatus(hostId).hello;
    const label = reviewSess
      ? sessionToolLabel(reviewSess, hello?.acpAgents, hello?.agents)
      : meta
        ? meta.acpAgentName || resolveAgentDisplay(meta.tool, hello?.agents, hello?.acpAgents).label
        : tx('reviewTabShort');
    return `${tx('reviewTabPrefix')} (${label})`;
  };

  const openPlusMenu = (e: React.MouseEvent<HTMLElement>) => {
    const triggerBtn = e.currentTarget;
    const r = triggerBtn.getBoundingClientRect();
    const hello = hostStatus(hostId).hello;
    const acpAgents = hello?.acpAgents;
    const currentAgent = sessInfo ? sessionAgentId(sessInfo) : null;
    const otherAgents =
      canSideChat && sessInfo
        ? resolveHostAgentCatalog(hello).filter(
            (a) => a.category === 'ai' && a.enabled && a.available && a.capabilities.structured && a.id !== currentAgent,
          )
        : [];
    const otherAgentMenuItems: MenuItem[] =
      otherAgents.length === 1
        ? [
            {
              label: tx('sideChatNewWithTool', { tool: otherAgents[0].displayName }),
              tool: otherAgents[0].custom ? 'acp' : otherAgents[0].id,
              toolLabel: otherAgents[0].displayName,
              toolColor: otherAgents[0].color,
              run: () => void startSideChat({ hostId, parent: sessInfo!, agent: otherAgents[0].id }).catch(errorToast),
            },
          ]
        : otherAgents.length >= 2
          ? [
              {
                label: tap('otherAgentsSideChat'),
                icon: 'sideChatPlus',
                hint: String(otherAgents.length),
                run: () => {
                  const validTrigger = triggerBtn.isConnected && triggerBtn !== document.body ? triggerBtn : null;
                  openAgentPicker({
                    items: otherAgents,
                    align: 'right',
                    ...(validTrigger
                      ? { anchorEl: validTrigger }
                      : { point: { clientX: r.right, clientY: r.bottom + 4 } }),
                    returnFocusEl: validTrigger,
                    onSelect: (id) => void startSideChat({ hostId, parent: sessInfo!, agent: id }).catch(errorToast),
                  });
                },
              },
            ]
          : [];
    const items: (MenuItem | '-')[] = [
      ...(canSideChat && sessInfo
        ? [
            {
              label: tx('sideChatNew'),
              icon: 'sideChat',
              hint: sessionToolLabel(sessInfo, acpAgents, hello?.agents),
              run: () => void startSideChat({ hostId, parent: sessInfo }).catch(errorToast),
            },
            ...otherAgentMenuItems,
            '-' as const,
          ]
        : []),
      { label: tx('openWebPageNewBrowser'), icon: 'globe', run: () => openWeb() },
      ...(!file ? [{ label: tx('newUntitledFile'), icon: 'file', run: () => newUntitled() }] : []),
    ];
    openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, items);
  };

  /** Activate the nearest surviving tab after closing/removing one; re-checks staleness and live tabs across async reads. */
  const loadFallbackTab = async (
    preferredIndex: number,
    preferredPath?: string | null,
    quiet = false,
    initialTried?: ReadonlySet<string>,
  ) => {
    const seq = ++openSeqRef.current;
    setOpeningPath(null);
    pendingOpenPathRef.current = null;
    try {
      const outcome = await resolveFallbackTab<{ file: OpenFile; fromCache: boolean; isDeleted?: boolean }>({
        getTabs: () => openTabsRef.current,
        isStale: () => openSeqRef.current !== seq,
        preferredIndex,
        preferredPath,
        initialTried,
        onAttempt: (p) => {
          pendingOpenPathRef.current = p;
        },
        load: async (target) => {
          const isSpecial =
            isSideTab(target) || isSubagentTab(target) || isReviewTab(target) || isNoteTab(target) || isWebTab(target) || isUntitled(target) || !!parseCommitTab(target);
          const diskTarget = isSpecial ? target : stripDiffTabPrefix(target);
          const g = !isSpecial ? diffGitOf(diskTarget) : undefined;
          const isDel = !!g && gitMark(g.status)[0] === 'D';
          if (isDel) {
            return {
              file: { kind: 'deleted', path: isDiffTab(target) ? target : diffTabPath(diskTarget), rev: nextFileRev() },
              fromCache: false,
              isDeleted: true,
            };
          }
          const res = await readFileWithMeta(target, quiet);
          if (!res) return null;
          return { file: res.file, fromCache: res.fromCache };
        },
      });
      if (outcome.status === 'stale') return;
      if (outcome.status === 'empty') {
        clearActiveFile();
        return;
      }
      const { requestedPath, value } = outcome;
      const f = value.file;
      if (f.path !== requestedPath) {
        commitTabs((prev) => replaceTabPath(prev, requestedPath, f.path));
      }
      curPosRef.current = { path: f.path, line: 1, col: 0, side: undefined };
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
      if (value.fromCache && isCacheableDiskFile(f)) void revalidateActiveCached(f, quiet, f.path);
    } finally {
      if (openSeqRef.current === seq) {
        pendingOpenPathRef.current = null;
        setOpeningPath(null);
      }
    }
  };
  loadFallbackTabRef.current = loadFallbackTab;

  const reconcileAfterTabClose = async (
    remainingTabs: readonly string[],
    closedPaths: ReadonlySet<string>,
    preferredIndex: number,
    preferredPath?: string | null,
    quiet = false,
  ) => {
    const action = decidePostCloseAction({
      remainingTabs,
      activePath: fileRef.current?.path ?? null,
      pendingPath: pendingOpenPathRef.current,
      closedPaths,
      preferredIndex,
      preferredPath,
    });
    if (action.kind === 'keep') return;
    if (action.kind === 'cancel-pending') {
      ++openSeqRef.current;
      pendingOpenPathRef.current = null;
      setOpeningPath(null);
      return;
    }
    if (action.kind === 'clear') {
      ++openSeqRef.current;
      pendingOpenPathRef.current = null;
      setOpeningPath(null);
      clearActiveFile();
      return;
    }
    await loadFallbackTab(preferredIndex, preferredPath ?? action.target, quiet);
  };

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

  /** Close a tab: if it's the current file, switch to its neighbor; once all are closed, go back to tree only.
   *  When a sibling normal/`diff:` tab for the same disk file survives, keep the shared dirty draft without prompting. */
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

  /** Keep only the tabs in keep; if the current file gets closed, switch to the right-clicked tab t (like VS Code) */
  const keepTabs = async (t: string, keep: string[]) => {
    const keepSet = new Set(keep);
    const closing = openTabsRef.current.filter((x) => !keepSet.has(x));
    if (!closing.length) return;
    const closingSet = new Set(closing);
    // Flush active editor edits first so one confirmation covers both the active tab and any background tabs,
    // and drafts are only deleted if the user confirms.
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

  // On desktop, keep the preview area next to the tree even with no file open (mobile shows only the tree)
  const [desktop, setDesktop] = useState(() => !window.matchMedia('(max-width: 760px)').matches);
  useEffect(() => {
    const mq = window.matchMedia('(max-width: 760px)');
    const on = () => setDesktop(!mq.matches);
    mq.addEventListener('change', on);
    return () => mq.removeEventListener('change', on);
  }, []);
  const emptyPane = desktop && !file;
  // The panel is wide whenever the preview area shows (a file is open, or the empty placeholder on desktop)
  const paneShown = !!file || emptyPane || combinedDiffOpen;
  useEffect(() => onFileOpen?.(paneShown), [paneShown]); // eslint-disable-line react-hooks/exhaustive-deps

  // Remember opened files (per host + working directory; Files sessions per session) and restore the tabs and current file next time the panel opens
  /** Tab title: untitled tabs are named after their first line, like VS Code; `diff:` tabs display their underlying file name */
  const nameOf = (t: string) =>
    isUntitled(t)
      ? untitledLabel(t, t === file?.path && file && hasTextBuffer(file) ? file.draft : untitled.get(t) ?? '')
      : baseName(stripDiffTabPrefix(t));
  /** Closing untitled tabs with text or disk tabs with orphaned unsaved drafts: ask once and drop drafts only after confirmation */
  const confirmLoseUnsavedTabs = async (list: string[], closingSet: ReadonlySet<string>) => {
    const cur = fileRef.current;
    const curDiskNorm = cur && isWorkspaceFileTab(cur) && cur.kind !== 'untitled' ? norm(stripDiffTabPrefix(cur.path)) : null;
    const lostNames: string[] = [];
    const seenDiskNorms = new Set<string>();
    const orphanedDiskNorms: string[] = [];
    for (const x of list) {
      if (isUntitled(x)) {
        const isActive = cur?.path === x && hasTextBuffer(cur);
        const hasDraft = isActive ? cur.draft !== cur.content : !!untitled.get(x);
        if (hasDraft) lostNames.push(nameOf(x));
      } else if (isDiskBackedTabKey(x)) {
        const dp = stripDiffTabPrefix(x);
        const dn = norm(dp);
        if (seenDiskNorms.has(dn)) continue;
        seenDiskNorms.add(dn);
        const hasDraft = !!getDirtyDraft(hostId, dn) || (curDiskNorm === dn && isDirtyOpenFile(cur));
        if (hasDraft && !hasOtherTabForDiskPath(openTabsRef.current, closingSet, dp)) {
          lostNames.push(nameOf(x));
          orphanedDiskNorms.push(dn);
        }
      }
    }
    if (!lostNames.length) return true;
    const ok = await askConfirm({
      title: tx('discardChangesTo', { v: lostNames.join(', ') }),
      message: tx('unsavedEditsWillBeDiscarded'),
      okText: tx('discard'),
      danger: true,
    });
    if (ok) {
      for (const dn of orphanedDiskNorms) deleteDirtyDraft(hostId, dn);
    }
    return ok;
  };
  /** Like VS Code's double-click on the empty tab bar: a new Untitled-N tab (the lowest number not open) */
  const newUntitled = () => {
    let n = 1;
    while (tabs.includes(`${UNTITLED}Untitled-${n}`)) n++;
    const t = `${UNTITLED}Untitled-${n}`;
    untitled.set(t, '');
    openFile(t);
  };
  const newUntitledRef = useRef(newUntitled);
  newUntitledRef.current = newUntitled;
  const closeTabRef = useRef(closeTab);
  closeTabRef.current = closeTab;
  const restored = useRef(false);
  /** The panel was opened by "View changes": keep the side column visible when tabs are restored */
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
    restored.current = true;
    const saved = lsGet<{ tabs: string[]; current: string | null } | null>(tabsKey, null);
    const memSub = standalone ? { openedPaths: [], selectedPath: null } : getDesktopSubagentTabs(hostId, sessionId);
    const memSubTabs = memSub.openedPaths.filter((p) => {
      const parsed = parseSubagentTab(p);
      if (!parsed) return false;
      return !parsed.ownerSessionId || !rawHostSessions || hostSessions.some((s) => s.id === parsed.ownerSessionId);
    });
    if (!saved?.tabs?.length && !memSubTabs.length) return;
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
    if (!cur) return;
    const restoreSeq = openSeqRef.current;
    restoring.current = true;
    readFileWithMeta(cur, true).then((res) => {
      if (!mountedRef.current) return;
      restoring.current = false;
      const f = res?.file ?? null;
      // If the user (or a file link) already opened a file while restoring, keep it but still bring back the saved tabs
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
      // If the user already closed/interacted with tabs while restoring, do not resurrect saved tabs
      if (openSeqRef.current !== restoreSeq) {
        syncSubagentTabsNow(openTabsRef.current, fileRef.current);
        return;
      }
      if (!f) {
        const remaining = keep.filter((t) => t !== cur);
        if (!remaining.length) {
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
      // On phones a restored file normally takes the screen; not when the panel was opened for "Changes".
      // On desktop, auto-hide the tree when restoring an AI browser / side chat / subagent tab unless explicitly toggled for this session.
      if (!forChanges.current) {
        if (window.matchMedia('(max-width: 760px)').matches) setTreeOpen(false);
        else if ((isAiTab(f.path) || isSideTab(f.path) || isSubagentTab(f.path) || isNoteTab(f.path)) && lsGet<boolean | null>(treeOpenKey, null) === null) setTreeOpen(false);
      }
    });
  }, [root]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (!restored.current || restoring.current || !root) return;
    const persistTabs = tabs.filter((t) => !isReviewTab(t) && !isSubagentTab(t));
    const persistCur =
      file?.path && !isReviewTab(file.path) && !isSubagentTab(file.path) && persistTabs.includes(file.path)
        ? file.path
        : null;
    lsSet(tabsKey, { tabs: persistTabs, current: persistCur });
    syncSubagentTabsNow(tabs, file);
  }, [tabs.join('|'), file?.kind, file?.path, root, hostId, sessionId, standalone]); // eslint-disable-line react-hooks/exhaustive-deps

  // Track which subagent tab is active on desktop so BgTasks highlights "Viewing"
  useEffect(() => {
    if (!visible || file?.kind !== 'subagent') return;
    const ownerSid = subagentTabOwnerSession(file.path, sessionId);
    const tid = subagentTabTaskId(file.path);
    setDesktopActiveSubagent(hostId, ownerSid, tid);
    return () => setDesktopActiveSubagent(hostId, ownerSid, null);
  }, [hostId, sessionId, visible, file?.kind, file?.path]);

  // Drop side chat tabs (and child-owned subagent tabs) whose underlying session was deleted elsewhere (e.g. from the topbar side chat menu)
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
      // Fallback must not cancel or clobber a user open in flight, and must survive the user
      // closing the fallback target meanwhile. A failed user open leaves the view on the dead
      // tab, so only an actual view change (fileRef) ends the fallback — not the open seq.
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

  /** Saving an untitled tab: ask for a path (relative to the workspace or absolute), write it, then the tab becomes that file */
  const saveUntitled = async (f: OpenUntitledFile) => {
    if (!root) return;
    const label = untitledLabel(f.path, f.draft).replace(/[\\/:*?"<>|]+/g, ' ').trim() || f.path.slice(UNTITLED.length);
    const name = (
      await askText({ title: tx('saveAs'), label: tx('pathRelativeToOrAbsolute', { v: root }), value: /\.[^.\s]+$/.test(label) ? label : `${label}.txt`, okText: tx('save') })
    )?.trim();
    if (!name) return;
    const path = isAbsPath(name) ? name : join(root, name.split(/[\\/]/).join(sepOf(root)));
    const write = (overwrite: boolean) =>
      rpc<{ path?: string; size?: number; modified?: number }>(hostId, 'fs.write', {
        path,
        content: f.draft,
        createOnly: !overwrite,
      });
    setSaveState('saving');
    try {
      const dir = parentOf(path);
      // Saving into a folder that doesn't exist yet: create it (fs.mkdir refuses an existing one, which is fine)
      if (norm(dir) !== norm(root)) await rpc(hostId, 'fs.mkdir', { path: dir }).catch(() => {});
      let wr: { path?: string; size?: number; modified?: number } | undefined;
      try {
        wr = await write(false);
      } catch (e) {
        if (!isAlreadyExists(e)) throw e;
        const ok = await askConfirm({
          title: tx('overwrite', { name: baseName(path) }),
          message: tx('alreadyHasAFileWith', { dir: rel(dir) }),
          okText: tx('overwrite2'),
          danger: true,
        });
        if (!ok) {
          if (openTabsRef.current.includes(f.path) && fileRef.current?.path === f.path && fileRef.current.rev === f.rev) {
            setSaveState(null);
          }
          return;
        }
        wr = await write(true);
      }
      const writtenPath = unverbatim(wr?.path || path);
      const nf = await readFile(writtenPath, false, true);
      const stillOpen = openTabsRef.current.includes(f.path);
      const sameOpen = stillOpen && fileRef.current?.path === f.path && fileRef.current.rev === f.rev;
      const flushedDraft = sameOpen ? flushActiveEditor() : undefined;
      const latestDraft = sameOpen
        ? (flushedDraft ?? (fileRef.current && hasTextBuffer(fileRef.current) ? fileRef.current.draft : f.draft))
        : undefined;
      const finalPath = nf ? unverbatim(nf.path) : writtenPath;
      untitled.delete(f.path);
      if (stillOpen) {
        commitTabs((t) => replaceTabPath(t, f.path, finalPath));
      }
      // Stay in the editor even for Markdown / HTML (no switch to the preview)
      const savedFile: OpenFile = nf
        ? nf.path === finalPath
          ? nf
          : ({ ...nf, path: finalPath } as OpenFile)
        : {
            kind: 'text',
            path: finalPath,
            content: f.draft,
            draft: f.draft,
            truncated: false,
            size: typeof wr?.size === 'number' ? wr.size : new TextEncoder().encode(f.draft).length,
            modified: typeof wr?.modified === 'number' ? wr.modified : 0,
            rev: nextFileRev(),
          };
      const curNow = fileRef.current;
      const isActiveAndOpen =
        stillOpen && openTabsRef.current.includes(finalPath) && curNow?.path === f.path && curNow.rev === f.rev;
      if (isActiveAndOpen) {
        const preservedDraft = hasTextBuffer(curNow)
          ? (latestDraft !== undefined && latestDraft !== f.draft ? latestDraft : curNow.draft)
          : undefined;
        const nextF =
          preservedDraft !== undefined && preservedDraft !== f.draft && hasTextBuffer(savedFile)
            ? { ...savedFile, draft: preservedDraft }
            : savedFile;
        fileRef.current = nextF;
        setFile((cur) => {
          if (!cur || cur.path !== f.path || cur.rev !== f.rev) return cur;
          const curDraft = hasTextBuffer(cur) ? cur.draft : f.draft;
          const d = curDraft !== f.draft ? curDraft : preservedDraft;
          return d !== undefined && d !== f.draft && hasTextBuffer(savedFile) ? { ...savedFile, draft: d } : savedFile;
        });
        setSaveState(null);
      }
      refreshTree();
      toast(tx('saved', { v: baseName(finalPath) }));
    } catch (e) {
      if (openTabsRef.current.includes(f.path) && fileRef.current?.path === f.path && fileRef.current.rev === f.rev) {
        setSaveState(null);
      }
      errorToast(e);
    }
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
    // As in VS Code, Ctrl+S on an untitled tab asks where to save it even when it's empty
    if (f?.kind === 'untitled') return saveState === 'saving' ? undefined : saveUntitled({ ...f, draft: draftText });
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

  // Turn ended: refresh the tree; reread open files that have no local edits so the agent's changes show up immediately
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

  // An untitled tab's text stays in memory when the panel closes; flush debounced edits first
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
      if (kind === 'file') openFile(path);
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
      // A renamed folder moves everything inside it: open tabs (including HTML previews), the current file and expanded folders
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
      // Migrate cached notebook etag/detached metadata across renamed files or parent folders
      const oldNorm = norm(path);
      const newNorm = norm(to);
      let nbMetaChanged = false;
      const migratedNbMeta = new Map<string, { etag: string; hasDetached: boolean }>();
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
      for (const d of moved) load(d, true);
      // Force an immediate non-quiet refresh so the 2s background-poll cooldown never skips git status updates after rename
      void loadGit(false);
    } catch (err) {
      errorToast(err);
    }
  };

  const isSameOrInside = (candidate: string, target: string) => {
    const nc = norm(candidate);
    const nt = norm(target);
    return nc === nt || nc.startsWith(nt + '/');
  };
  const isUntrackedGit = (f: GitFile) => f.status === 'new' || f.status === '??';
  const tabDiskPath = (t: string): string | null => {
    if (isSideTab(t) || isSubagentTab(t) || isReviewTab(t) || isNoteTab(t) || isCommitTab(t) || isUntitled(t)) return null;
    if (isWebTab(t)) return webTabFile(t);
    return stripDiffTabPrefix(t);
  };
  const closeRemovedTabs = async (matchPath: (absPath: string) => boolean) => {
    const curTabs = openTabsRef.current;
    const isMatchedTab = (t: string) => {
      const dp = tabDiskPath(t);
      return dp !== null && matchPath(dp);
    };
    const closedList = curTabs.filter(isMatchedTab);
    const closedSet = new Set(closedList);
    const cur = fileRef.current;
    const curPath = cur?.path;
    const closingCur = !!curPath && isMatchedTab(curPath);
    const rest = curTabs.filter((t) => !isMatchedTab(t));
    if (rest.length !== curTabs.length) {
      commitTabs(rest);
    }
    if (secondRef.current && matchPath(secondRef.current.path)) {
      secondRef.current = null;
      setSecond(null);
    }
    if (compareRef.current && matchPath(compareRef.current.path)) setCompare(null);
    if (closingCur || closedSet.size > 0) {
      const i = curPath ? curTabs.indexOf(curPath) : rest.length - 1;
      await reconcileAfterTabClose(rest, closedSet, i >= 0 ? i : rest.length - 1, null, true);
    }
  };

  const remove = async (path: string, isDir: boolean) => {
    const name = baseName(path);
    const ok = await askConfirm({
      title: isDir ? tx('deleteFolder', { name }) : tx('delete', { name }),
      message: isDir
        ? tx('thisCannotBeUndoneFolder', { path })
        : tx('thisCannotBeUndone', { path }),
      okText: tx('delete2'),
      danger: true,
    });
    if (!ok) return;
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
  // The row last clicked / right-clicked in the tree; Ctrl+C copies it
  const lastRow = useRef<{ path: string; isDir: boolean } | null>(null);
  const addToChat = (path: string, isDir: boolean) => {
    const refPath = isOtherWorktree ? path : rel(path);
    window.dispatchEvent(new CustomEvent(INSERT_COMPOSER, { detail: { sessionId, text: `@${refPath}${isDir ? '/' : ''} ` } }));
    if (window.matchMedia('(max-width: 760px)').matches) {
      onClose();
      toast(tx('addedToInput'));
    }
  };

  // ---------- Git operations: discard, push, switch/create branch, switch worktree ----------
  const uncommittedInDir = (dirPath: string): GitFile[] => {
    if (!git) return [];
    const prefix = norm(dirPath) + '/';
    const out: GitFile[] = [];
    for (const [k, f] of git.files) {
      if (k.startsWith(prefix)) out.push(f);
    }
    return out;
  };
  const discardPathsOf = (files: GitFile[]): string[] => {
    const seen = new Set<string>();
    const out: string[] = [];
    for (const f of files) {
      for (const p of f.oldPath ? [f.rel, f.oldPath] : [f.rel]) {
        if (!seen.has(p)) {
          seen.add(p);
          out.push(p);
        }
      }
    }
    return out;
  };
  const doDiscardFiles = async (files: GitFile[], title: string) => {
    if (!files.length || discarding) return;
    const untrackedCount = files.filter(isUntrackedGit).length;
    const trackedCount = files.length - untrackedCount;
    const message =
      untrackedCount === files.length
        ? untrackedCount === 1
          ? tx('discardUntrackedFileWarn')
          : tx('discardUntrackedManyWarn', { n: untrackedCount })
        : untrackedCount === 0
          ? tx('discardTrackedWarn')
          : tx('discardMixedWarn', { tracked: trackedCount, untracked: untrackedCount });
    const ok = await askConfirm({
      title,
      message,
      okText: tx('discard'),
      danger: true,
    });
    if (!ok) return;
    discardingRef.current = true;
    setDiscarding(true);
    try {
      await rpc(hostId, 'git.discard', { cwd, paths: discardPathsOf(files) });
      for (const f of files) deleteDirtyDraft(hostId, norm(f.path));
      toast(tx('discardedChanges'));
      clearFileCache();
      const removedNorms = new Set(
        files.filter((f) => isUntrackedGit(f) || f.status.startsWith('A') || !!f.oldPath).map((f) => norm(f.path)),
      );
      if (removedNorms.size) {
        await closeRemovedTabs((p) => removedNorms.has(norm(p)));
      }
      const discardedTrackedNorms = new Set(
        files.filter((f) => !removedNorms.has(norm(f.path))).map((f) => norm(f.path)),
      );
      // Convert background `diff:` tabs for discarded tracked files immediately, but keep the active `diff:` tab
      // in `tabs` until fresh disk content is loaded so concurrent refreshes/closes never see an orphaned active path.
      if (discardedTrackedNorms.size) {
        const activeBefore = fileRef.current;
        const activeBeforePath = activeBefore?.path;
        commitTabs((prev) => {
          let nextTabs = prev.slice();
          for (const t of prev) {
            if (!isDiffTab(t) || t === activeBeforePath) continue;
            const dp = stripDiffTabPrefix(t);
            if (!discardedTrackedNorms.has(norm(dp))) continue;
            nextTabs = convertDiffTabToNormal(nextTabs, t, dp).tabs;
          }
          return nextTabs;
        });
        if (activeBefore && isWorkspaceFileTab(activeBefore) && activeBefore.kind !== 'untitled') {
          const curPath = activeBefore.path;
          const curDisk = stripDiffTabPrefix(curPath);
          const curRev = activeBefore.rev;
          const curNorm = norm(curDisk);
          if (discardedTrackedNorms.has(curNorm)) {
            const next = await readFile(curDisk, true, true);
            const live = fileRef.current;
            if (!live || live.path !== curPath || live.rev !== curRev || !openTabsRef.current.includes(curPath)) {
              // Active tab was closed or switched while discarding; convert it only if it remains open in the background.
              if (isDiffTab(curPath) && openTabsRef.current.includes(curPath)) {
                commitTabs((prev) => convertDiffTabToNormal(prev, curPath, curDisk).tabs);
              }
            } else if (next) {
              if (isDiffTab(curPath)) {
                const conv = convertDiffTabToNormal(openTabsRef.current, curPath, next.path);
                commitTabs(conv.tabs);
                const normalized = next.path === conv.targetPath ? next : { ...next, path: conv.targetPath };
                commitFile(normalized);
                setCompare(null);
                setSaveState(null);
                previewFor(conv.targetPath);
              } else {
                const normalized = next.path === curPath ? next : { ...next, path: curPath };
                commitFile(normalized);
                setCompare(null);
                setSaveState(null);
              }
            } else {
              await closeRemovedTabs((p) => norm(p) === curNorm);
            }
          }
        }
      }
      refreshTree();
      if (diffScope === 'branch') loadBranchDiff();
    } catch (e) {
      errorToast(e);
    } finally {
      discardingRef.current = false;
      setDiscarding(false);
    }
  };
  const discardFile = (f: GitFile) => void doDiscardFiles([f], tx('discardGitChangesTitle', { v: baseName(f.path) }));
  const discardFolder = (dirPath: string, displayName?: string) => {
    const files = uncommittedInDir(dirPath);
    if (!files.length) return;
    const label = displayName || baseName(dirPath);
    const title =
      files.length === 1
        ? tx('discardFolderChangesSingleTitle', { v: label })
        : tx('discardFolderChangesTitle', { v: label, n: files.length });
    void doDiscardFiles(files, title);
  };
  const discardAllUncommitted = () => {
    if (!git || !uncommittedKeys.length) return;
    const files = uncommittedKeys.map((k) => git.files.get(k)).filter((f): f is GitFile => !!f);
    if (!files.length) return;
    if (files.length === 1) return discardFile(files[0]);
    void doDiscardFiles(files, tx('discardAllChangesTitle', { n: files.length }));
  };
  const discardRow = (r: TreeRow) => {
    if (r.isDir) return discardFolder(r.path, r.name);
    const g = gitOf(r.path);
    if (g) discardFile(g);
  };

  const refreshGitAll = (withDetails = true) => {
    refreshTree();
    loadWorktrees(withDetails);
    void loadBranches();
    setDockPreviewTick((n) => n + 1);
    if (diffScope === 'branch') loadBranchDiff();
  };

  const openCommit = (pushDefault = preferCommitPush) => {
    if (!branchesInfo) void loadBranches();
    setCommitDefaultPush(pushDefault);
    setCommitOpen(true);
  };

  const doPush = async (forceWithLease = false) => {
    if (pushing || gitBusy || !git) return;
    if (forceWithLease) {
      const ok = await askConfirm({
        title: tx('forcePushLeaseConfirmTitle'),
        message: tx('forcePushLeaseConfirmMsg', { branch: git.branch || 'HEAD' }),
        okText: tx('forcePushLeaseAction'),
        danger: true,
      });
      if (!ok) return;
    }
    setPushing(true);
    try {
      const r = await rpc<{ branch: string; remote: string }>(hostId, 'git.push', {
        cwd,
        setUpstream: true,
        forceWithLease,
      });
      toast(tx('pushedBranch', { branch: r.branch, remote: r.remote }));
      setPrRefreshTick((n) => n + 1);
      refreshGitAll(bwOpen);
    } catch (e) {
      errorToast(e);
    } finally {
      setPushing(false);
    }
  };

  const doFetch = async () => {
    if (fetching || !git) return;
    setFetching(true);
    try {
      await rpc(hostId, 'git.fetch', { cwd, prune: true });
      toast(tx('fetchedRemotesToast'));
      loadWorktrees(true);
      void loadBranches();
      setDockPreviewTick((n) => n + 1);
    } catch (e) {
      errorToast(e);
    } finally {
      setFetching(false);
    }
  };

  const doPull = async (rebase = false) => {
    if (gitBusy || !git) return;
    setGitBusy(true);
    try {
      const r = await rpc<{ branch: string }>(hostId, 'git.pull', { cwd, rebase });
      toast(tx('pulledBranchToast', { branch: r?.branch || git.branch }));
      refreshGitAll(true);
    } catch (e) {
      errorToast(e);
    } finally {
      setGitBusy(false);
    }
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

  const switchWorktree = async (targetPath: string) => {
    if (!onSwitchCwd || norm(targetPath) === norm(cwd)) {
      setNewWorktree(null);
      return;
    }
    if (!(await confirmDiscard())) return;
    setNewWorktree(null);
    onSwitchCwd(targetPath);
  };

  const checkoutBranch = async (name: string) => {
    try {
      const r = await rpc<{ branch?: string }>(hostId, 'git.checkout', { cwd, branch: name });
      toast(tx('switchedToBranch', { branch: r?.branch || name }));
      refreshGitAll(true);
    } catch (err) {
      errorToast(err);
    }
  };

  const createBranch = async (base?: string) => {
    const name = (
      await askText({
        title: base ? tx('newBranchFromTitle', { base }) : tx('newBranch'),
        placeholder: tx('newBranchPlaceholder'),
      })
    )?.trim();
    if (!name) return;
    try {
      await rpc(hostId, 'git.checkout', { cwd, branch: name, create: true, ...(base ? { base } : {}) });
      toast(tx('switchedToBranch', { branch: name }));
      refreshGitAll(true);
    } catch (err) {
      errorToast(err);
    }
  };

  const openNewWorktree = (base?: string) => {
    setNewWtBase(base ?? null);
    setNewWtOpen(true);
  };

  const doOpenBranchInWorktree = async (branch: string) => {
    const slug = worktreeSlug(branch, worktrees.map((w) => w.path));
    setGitBusy(true);
    try {
      const res = await rpc<{ path: string; branch: string }>(hostId, 'git.worktreeAdd', {
        cwd,
        name: slug,
        branch,
        existingBranch: true,
        prepareEnv: true,
      });
      toast(tx('createdWorktreeToast', { branch: res.branch || branch }));
      loadWorktrees(true);
      void loadBranches();
      if (onSwitchCwd) switchWorktree(res.path);
    } catch (err) {
      errorToast(err);
    } finally {
      setGitBusy(false);
    }
  };

  const effDefaultBranch = branchesInfo?.defaultBranch || wtDefaultBranch || '';

  const openMergeDialog = (preset: MergeDialogPreset) => {
    setMergePreset(preset);
    loadWorktrees(true);
    void loadBranches();
  };

  const doAbortConflict = async () => {
    if (gitBusy) return;
    const ok = await askConfirm({
      title: tx('abortConflictConfirmTitle'),
      message: tx('abortConflictConfirmMsg'),
      okText: tx('abortConflictBtn'),
      danger: true,
    });
    if (!ok) return;
    setGitBusy(true);
    try {
      await rpc(hostId, 'git.conflictAbort', { cwd });
      toast(tx('conflictAbortedToast'));
      setConflictStatus(null);
      refreshGitAll(true);
    } catch (err) {
      errorToast(err);
    } finally {
      setGitBusy(false);
    }
  };

  const resolveConflictsWithAi = () => {
    if (standalone || !conflictStatus?.inConflict) return;
    const filesText = conflictStatus.files.join('\n- ');
    const prompt = tx('resolveConflictsAiPrompt', {
      op: conflictStatus.operation || 'merge',
      files: filesText ? `- ${filesText}` : '',
    });
    insertOrAppendComposerText(sessionKey, prompt);
    focusComposerAtEnd(sessionKey);
    toast(tx('sentToComposerToast'));
  };

  const doCompareBranch = (branch: string) => {
    setView('changes');
    lsSet(viewKey, 'changes');
    setBranchBase(branch);
    setDiffScope('branch');
  };

  const doRenameBranch = async (oldName: string) => {
    const newName = (
      await askText({
        title: tx('renameBranchTitle', { branch: oldName }),
        value: oldName,
        placeholder: tx('newBranchPlaceholder'),
        okText: tx('save'),
      })
    )?.trim();
    if (!newName || newName === oldName) return;
    try {
      const r = await rpc<{ oldBranch: string; branch: string; changed: boolean }>(hostId, 'git.renameBranch', {
        cwd,
        oldBranch: oldName,
        newBranch: newName,
      });
      toast(tx('renamedBranchToast', { branch: r.branch || newName }));
      refreshGitAll(true);
    } catch (err) {
      errorToast(err);
    }
  };

  const doDeleteBranch = async (branch: string) => {
    const ok = await askConfirm({
      title: tx('deleteBranchConfirmTitle', { branch }),
      message: tx('deleteBranchConfirmMsg'),
      okText: tx('delete2'),
      danger: true,
    });
    if (!ok) return;
    try {
      await rpc(hostId, 'git.branchDelete', { cwd, branch, force: false });
      toast(tx('deletedBranchToast', { branch }));
      loadWorktrees(true);
      void loadBranches();
    } catch (err) {
      if (isBranchNotMerged(err)) {
        const forceOk = await askConfirm({
          title: tx('forceDeleteBranchTitle', { branch }),
          message: tx('forceDeleteBranchMsg'),
          okText: tx('delete2'),
          danger: true,
        });
        if (!forceOk) return;
        try {
          await rpc(hostId, 'git.branchDelete', { cwd, branch, force: true });
          toast(tx('deletedBranchToast', { branch }));
          loadWorktrees(true);
          void loadBranches();
        } catch (err2) {
          errorToast(err2);
        }
      } else {
        errorToast(err);
      }
    }
  };

  const doDeleteWorktree = async (wt: WorktreeEntry) => {
    const label = wt.branch || baseName(wt.path);
    const hasRunning = hostSessions.some(
      (s) =>
        isHostSession(s) &&
        !s.sideChat &&
        !s.review &&
        !s.parentId &&
        norm(normDirPath(s.cwd)) === norm(wt.path) &&
        (s.status === 'running' || s.status === 'starting' || s.status === 'waiting-permission'),
    );
    const dirtyCount = wt.dirtyCount ?? 0;
    const warns: string[] = [];
    if (hasRunning) warns.push(tx('deleteWorktreeRunningWarn'));
    if (dirtyCount > 0) warns.push(tx('deleteWorktreeDirtyWarn', { n: dirtyCount }));
    warns.push(wt.merged ? tx('deleteWorktreeMergedMsg') : tx('deleteWorktreeSafeMsg'));
    const ok = await askConfirm({
      title: tx('deleteWorktreeConfirmTitle', { name: label }),
      message: warns.join('\n'),
      okText: tx('delete2'),
      danger: true,
    });
    if (!ok) return;
    const isViewingTarget = norm(wt.path) === norm(cwd);
    const mainWt = worktrees.find((w) => w.isMain);
    const fallbackCwd = baseCwd && norm(baseCwd) !== norm(wt.path) ? baseCwd : mainWt && norm(mainWt.path) !== norm(wt.path) ? mainWt.path : cwd;
    const force = dirtyCount > 0 || hasRunning;
    try {
      const approveArchiveSha256 = await maybeApproveArchiveHook(hostId, fallbackCwd);
      await rpc(hostId, 'git.worktreeRemove', {
        cwd: fallbackCwd,
        path: wt.path,
        force,
        deleteBranch: !!wt.merged,
        approveArchiveSha256,
      });
      toast(tx('deletedWorktreeToast', { name: label }));
      if (isViewingTarget && onSwitchCwd && norm(fallbackCwd) !== norm(cwd)) {
        switchWorktree(fallbackCwd);
      } else {
        loadWorktrees(true);
        void loadBranches();
      }
    } catch (err) {
      errorToast(err);
    }
  };

  const doCleanupMergedWorktrees = async (candidates: WorktreeEntry[]) => {
    const runningDirs = new Set(
      hostSessions
        .filter(
          (s) =>
            isHostSession(s) &&
            !s.sideChat &&
            !s.review &&
            !s.parentId &&
            (s.status === 'running' || s.status === 'starting' || s.status === 'waiting-permission'),
        )
        .map((s) => norm(normDirPath(s.cwd))),
    );
    const safe = candidates.filter(
      (w) =>
        !w.isMain &&
        norm(w.path) !== norm(cwd) &&
        !runningDirs.has(norm(w.path)) &&
        (w.prunable || (!!w.merged && (w.dirtyCount ?? 0) === 0)),
    );
    const skippedCount = candidates.length - safe.length;
    if (!safe.length) {
      toast(tx('noSafeCleanupToast'), 'info');
      return;
    }
    const ok = await askConfirm({
      title: tx('cleanupMergedConfirmTitle', { n: safe.length }),
      message: tx('cleanupMergedConfirmMsg', { n: safe.length, skipped: skippedCount }),
      okText: tx('oneClickCleanup'),
      danger: true,
    });
    if (!ok) return;
    try {
      const r = await rpc<{ removed: string[]; skipped: { path: string; reason: string }[] }>(hostId, 'git.worktreePrune', {
        cwd,
        paths: safe.map((w) => w.path),
        deleteBranches: true,
      });
      const remN = r?.removed?.length ?? 0;
      const skipN = (r?.skipped?.length ?? 0) + skippedCount;
      toast(
        skipN > 0
          ? tx('cleanupMergedResultWithSkippedToast', { removed: remN, skipped: skipN })
          : tx('cleanupMergedResultToast', { removed: remN }),
      );
      loadWorktrees(true);
      void loadBranches();
    } catch (err) {
      errorToast(err);
    }
  };

  const openBaseBranchMenu = async (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    const info = (await loadBranches()) ?? branchesInfo;
    const activeBase = branchBase || branchDiff?.base || info?.defaultBranch || '';
    const names = [...new Set([...(info?.defaultBranch ? [info.defaultBranch] : []), ...(info?.branches ?? []).map((b) => b.name)])];
    openMenu(
      { clientX: r.left, clientY: r.bottom + 4 },
      names.map((name) => ({
        label: name,
        icon: 'git-branch',
        active: name === activeBase,
        hint: name === info?.defaultBranch ? tx('defaultBranchTag') : undefined,
        run: () => {
          setBranchBase(name === info?.defaultBranch ? '' : name);
          setDiffScope('branch');
        },
      })),
    );
  };

  const openTurnMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu(
      { clientX: r.left, clientY: r.bottom + 4 },
      [...turnCheckpoints].reverse().map((c) => ({
        label: tx('diffScopeTurnN', { n: c.turn }),
        icon: 'history',
        active: activeTurnCkpt?.turn === c.turn,
        hint: `+${c.added} −${c.deleted}`,
        run: () => {
          setSelectedTurn(c.turn);
          setDiffScope('turn');
        },
      })),
    );
  };

  // ---------- Download, open in the system ----------
  const download = async (path: string) => {
    try {
      const r = await rpc<{ base64: string }>(hostId, 'fs.read', { path, raw: true });
      const name = baseName(path);
      if (isTauri) {
        const { invoke } = await import('@tauri-apps/api/core');
        try {
          if (await invoke<boolean>('save_file', { name, data: r.base64 })) toast(tx('saved2', { name }));
          return;
        } catch {
          // No save dialog on mobile, fall back to a browser download
        }
      }
      const a = document.createElement('a');
      a.href = `data:application/octet-stream;base64,${r.base64}`;
      a.download = name;
      document.body.appendChild(a);
      a.click();
      a.remove();
    } catch (e) {
      errorToast(e);
    }
  };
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

  // ---------- Side by side, compare ----------
  const wide = () => !window.matchMedia('(max-width: 900px)').matches;
  const openSecond = async (path: string) => {
    const dp = stripDiffTabPrefix(path);
    if (!file) return openFile(dp);
    if (norm(dp) === norm(stripDiffTabPrefix(file.path))) return;
    const f = await readFileValidated(dp);
    if (!f) return;
    setSecond(f);
    // Three columns is too cramped: collapse the tree first (not saved in settings); the top-right button reopens it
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

  // ---------- Drag and drop ----------
  const dragRow = (e: React.DragEvent, r: TreeRow) => {
    e.dataTransfer.setData(DRAG_REF, `@${rel(r.path)}${r.isDir ? '/' : ''} `);
    e.dataTransfer.setData('text/plain', r.path);
    e.dataTransfer.effectAllowed = 'copy';
  };
  const upload = async (dir: string, list: FileList) => {
    const files = [...list];
    if (!files.length) return;
    setUploading((n) => n + files.length);
    let ok = 0;
    for (const f of files) {
      try {
        if (f.size > UPLOAD_MAX) throw new Error(tx('exceeds50mb', { name: f.name }));
        const data = toB64(await f.arrayBuffer());
        const path = join(dir, f.name);
        try {
          await rpc(hostId, 'fs.upload', { path, data });
        } catch (e) {
          if (!isAlreadyExists(e)) throw e;
          const yes = await askConfirm({
            title: tx('overwrite', { name: f.name }),
            message: tx('alreadyHasAFileWith', { dir }),
            okText: tx('overwrite2'),
            danger: true,
          });
          if (!yes) continue;
          await rpc(hostId, 'fs.upload', { path, data, overwrite: true });
        }
        ok++;
      } catch (e) {
        errorToast(e);
      } finally {
        setUploading((n) => n - 1);
      }
    }
    if (dir !== root) setExpanded((x) => new Set(x).add(dir));
    await load(dir);
    loadGit();
    if (ok) toast(tx('uploadedFilesTo', { ok, v: rel(dir) }));
  };
  const treeDrop = {
    onDragOver: (e: React.DragEvent) => {
      if (!e.dataTransfer.types.includes('Files') || !root) return;
      e.preventDefault();
      if (dropDir === null) setDropDir(root);
    },
    onDragLeave: (e: React.DragEvent) => {
      if (!e.currentTarget.contains(e.relatedTarget as Node)) setDropDir(null);
    },
    onDrop: (e: React.DragEvent) => {
      if (!e.dataTransfer.files.length || !root) return;
      e.preventDefault();
      const dir = dropDir ?? root;
      setDropDir(null);
      upload(dir, e.dataTransfer.files);
    },
  };

  // ---------- Keyboard in the tree (VS Code's list bindings) ----------
  const [focusKey, setFocusKey] = useState<string | null>(null);
  const treeBox = useRef<HTMLDivElement>(null);
  const moveFocus = (r: TreeRow | undefined) => {
    if (!r) return;
    setFocusKey(r.key);
    lastRow.current = { path: r.path, isDir: r.isDir };
    requestAnimationFrame(() =>
      treeBox.current?.querySelector(`[data-key="${CSS.escape(r.key)}"]`)?.scrollIntoView({ block: 'nearest' }),
    );
  };
  const treeKey = (e: React.KeyboardEvent) => {
    if (isPrimaryMod(e, IS_MAC) && e.key.toLowerCase() === 'c' && lastRow.current && !window.getSelection()?.toString()) {
      e.preventDefault();
      return copyRef(lastRow.current.path, lastRow.current.isDir);
    }
    const list = view === 'all' && q ? sRows : view === 'changes' ? cRows : view === 'all' ? rows : [];
    if (
      IS_MAC &&
      e.target === e.currentTarget &&
      isPrimaryMod(e, true) &&
      !e.altKey &&
      !e.shiftKey &&
      e.key === 'Backspace' &&
      list.length > 0
    ) {
      let idx = list.findIndex((r) => r.key === focusKey);
      if (idx < 0) idx = Math.max(0, list.findIndex((r) => r.path === (curDiskPath ?? file?.path)));
      const row = list[idx];
      if (row && !q && view === 'all') {
        e.preventDefault();
        setFocusKey(row.key);
        void remove(row.path, row.isDir);
      }
      return;
    }
    if (e.target !== e.currentTarget || e.ctrlKey || e.metaKey || e.altKey) return;
    if (!list.length) return;
    let i = list.findIndex((r) => r.key === focusKey);
    if (i < 0) i = Math.max(0, list.findIndex((r) => r.path === (curDiskPath ?? file?.path)));
    const r = list[i];
    const flip = (x: TreeRow) => (view === 'all' && !q ? toggle(x.path) : toggleCollapsed(x));
    const page = Math.max(1, Math.floor((treeBox.current?.clientHeight ?? 300) / 28) - 1);
    const go: Record<string, () => void> = {
      ArrowDown: () => moveFocus(list[focusKey == null ? i : Math.min(list.length - 1, i + 1)]),
      ArrowUp: () => moveFocus(list[Math.max(0, i - 1)]),
      PageDown: () => moveFocus(list[Math.min(list.length - 1, i + page)]),
      PageUp: () => moveFocus(list[Math.max(0, i - page)]),
      Home: () => moveFocus(list[0]),
      End: () => moveFocus(list[list.length - 1]),
      // Right: expand a folder, or step into it when already open; Left: collapse, or go to the parent folder
      ArrowRight: () => (r.isDir ? (r.expanded ? list[i + 1]?.depth > r.depth && moveFocus(list[i + 1]) : flip(r)) : undefined),
      ArrowLeft: () => {
        if (r.isDir && r.expanded) return flip(r);
        for (let j = i - 1; j >= 0; j--) if (list[j].depth < r.depth) return moveFocus(list[j]);
      },
      Enter: () => (r.isDir ? flip(r) : openFile(r.path, view === 'changes')),
      ' ': () => (r.isDir ? flip(r) : openFile(r.path, view === 'changes')),
      F2: () => !q && view === 'all' && rename(r.path),
      Delete: () => !q && view === 'all' && remove(r.path, r.isDir),
    };
    const f = go[e.key];
    if (!f) return;
    e.preventDefault();
    setFocusKey(r.key);
    f();
  };

  const rowMenu = (ev: React.MouseEvent, r: TreeRow) => {
    if (r.loading) return;
    const dir = r.isDir ? r.path : parentOf(r.path);
    const activeDisk = file && isWorkspaceFileTab(file) && file.kind !== 'untitled' ? stripDiffTabPrefix(file.path) : null;
    const canSide = !r.isDir && isWorkspaceFileTab(file) && (!activeDisk || norm(activeDisk) !== norm(r.path)) && wide();
    const rowGit = !r.isDir ? gitOf(r.path) : undefined;
    const rowDiffGit = !r.isDir ? diffGitOf(r.path) : undefined;
    const rowIsDel = !!rowDiffGit && gitMark(rowDiffGit.status)[0] === 'D';
    const dirGitFiles = r.isDir ? uncommittedInDir(r.path) : [];
    openMenu(ev, [
      ...(r.isDir
        ? [{ label: r.expanded ? tx('collapse') : tx('expand'), icon: 'folder', run: () => toggle(r.path) }]
        : view === 'changes'
          ? [
              { label: tx('openChangesAction'), icon: 'diff', run: () => openFile(r.path, true) },
              ...(!rowIsDel ? [{ label: tx('openFileAction'), icon: 'file', run: () => openFile(r.path, false) }] : []),
            ]
          : [
              { label: tx('open'), icon: 'file', run: () => openFile(r.path) },
              ...(hasChange(r.path) ? [{ label: tx('openChangesAction'), icon: 'diff', run: () => openFile(r.path, true) }] : []),
            ]),
      ...(r.isDir && !r.loading
        ? [{ label: tx('findInFolder'), icon: 'search', run: () => (pickView('search'), setGrepInclude({ value: `./${rel(r.path)}`, n: Date.now() })) }]
        : []),
      ...(!r.isDir && isHtml(r.path) ? [{ label: tx('openInBrowserTab'), icon: 'globe', run: () => openWeb(`file:${r.path}`) }] : []),
      ...(canSide
        ? [
            { label: tx('openToTheSide'), icon: 'columns', run: () => openSecond(r.path) },
            { label: tx('compareWith', { v: nameOf(file!.path) }), icon: 'compare', run: () => compareWith(r.path) },
          ]
        : []),
      ...(standalone ? [] : [{ label: tx('addToChat'), icon: 'chat', run: () => addToChat(r.path, r.isDir) }]),
      { label: tx('copy'), icon: 'copy', hint: `${navigator.platform.includes('Mac') ? '⌘' : 'Ctrl+'}C`, run: () => copyRef(r.path, r.isDir) },
      '-',
      ...(r.isDir ? [] : [{ label: tx('download'), icon: 'download', run: () => download(r.path) }]),
      ...nativeItems(r.path),
      { label: tx('copyPath'), icon: 'copy', run: () => copy(r.path) },
      { label: tx('copyRelativePath'), run: () => copy(rel(r.path)) },
      '-',
      { label: tx('newFile'), icon: 'plus', run: () => create(dir, 'file') },
      { label: tx('newFolder'), icon: 'folder', run: () => create(dir, 'dir') },
      ...(rowGit
        ? ['-' as const, { label: tx('discardFileChanges'), icon: 'rotate-l', danger: true, run: () => discardFile(rowGit) }]
        : dirGitFiles.length > 0
          ? ['-' as const, { label: tx('discardFolderChangesCount', { n: dirGitFiles.length }), icon: 'rotate-l', danger: true, run: () => discardFolder(r.path, r.name) }]
          : []),
      '-',
      { label: tx('rename'), icon: 'edit', run: () => rename(r.path) },
      { label: tx('delete2'), icon: 'trash', danger: true, run: () => remove(r.path, r.isDir) },
    ]);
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

  /** Right-click menu inside the editor (VS Code's editor context menu, plus Cursor's "add selection to chat") */
  const editorMenu = (path: string, commitHash?: string) => (c: EditorMenuCtx): (MenuItem | '-')[] => {
    const mod = IS_MAC ? '⌘' : 'Ctrl+';
    const onDisk = !isUntitled(path) && !commitHash;
    const displayPath = commitHash ? path : isUntitled(path) ? nameOf(path) : rel(path);
    const lines = c.fromLine === c.toLine ? `${c.fromLine}` : `${c.fromLine}-${c.toLine}`;
    const navItems: (MenuItem | '-')[] =
      !isUntitled(path)
        ? [
            { label: tx('goToDefinition'), icon: 'locate', hint: 'F12', disabled: !c.canNav, run: () => c.gotoDefinition?.() },
            { label: tx('findAllReferences'), icon: 'search', hint: 'Shift+F12', disabled: !c.canFindRefs, run: () => c.findReferences?.() },
            '-',
          ]
        : [];
    return [
      ...navItems,
      { label: tx('cut'), icon: 'cut', hint: `${mod}X`, disabled: !c.selection || c.readOnly, run: c.cut },
      { label: tx('copy'), icon: 'copy', hint: `${mod}C`, disabled: !c.selection, run: c.copy },
      { label: tx('paste'), icon: 'paste', hint: `${mod}V`, disabled: c.readOnly, run: c.paste },
      { label: tx('selectAll'), hint: `${mod}A`, run: c.selectAll },
      '-',
      { label: tx('find'), icon: 'search', hint: `${mod}F`, run: c.find },
      { label: tx('goToLine'), hint: `${mod}G`, run: () => openQuick(':') },
      '-',
      ...(!standalone && (c.selection || onDisk)
        ? [
            c.selection
              ? {
                  label: tx('addSelectionToChat'),
                  icon: 'chat',
                  hint: `${mod}L`,
                  run: () =>
                    c.addSelection
                      ? c.addSelection()
                      : pushContextRef(
                          path,
                          { kind: 'code', fromLine: c.fromLine, toLine: c.toLine, content: c.selectedLines || c.selection },
                          commitHash,
                        ),
                }
              : { label: tx('addToChat'), icon: 'chat', run: () => addToChat(path, false) },
          ]
        : []),
      // Old side of a diff: its line numbers don't point into the file on disk
      ...(!isUntitled(path) && !c.oldSide ? [{ label: tx('copyPathWithLine'), icon: 'copy', run: () => copy(`${displayPath}:${lines}`) }] : []),
      '-',
      { label: wrap ? tx('disableWordWrap') : tx('enableWordWrap'), icon: 'wrap', hint: fmtShortcut('Z', { alt: true, mac: IS_MAC }), run: toggleWrap },
      { label: tx('foldAll'), icon: 'fold-all', hint: fmtShortcut('[', { mod: true, alt: true, mac: IS_MAC }), run: c.foldAll },
      { label: tx('unfoldAll'), icon: 'unfold-all', hint: fmtShortcut(']', { mod: true, alt: true, mac: IS_MAC }), run: c.unfoldAll },
    ];
  };

  const fileMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    const diskP = file ? stripDiffTabPrefix(file.path) : '';
    const items: (MenuItem | '-')[] = file?.kind === 'untitled'
      ? [
          { label: tx('goToSymbol'), icon: 'search', hint: fmtShortcut('O', { mod: true, shift: true, mac: IS_MAC }), run: () => openQuick('@') },
          { label: tx('goToLine'), hint: fmtShortcut('G', { mod: true, mac: IS_MAC }), run: () => openQuick(':') },
          '-',
          { label: tx('saveAs'), icon: 'save', run: () => save() },
          { label: tx('copyFileContents'), icon: 'copy', run: () => copy(file.draft, tx('fileContentsCopied')) },
          '-',
          { label: wrap ? tx('disableWordWrap') : tx('enableWordWrap'), icon: 'wrap', hint: fmtShortcut('Z', { alt: true, mac: IS_MAC }), run: toggleWrap },
        ]
      : file
      ? [
          ...(isDiffTab(file.path) && file.kind !== 'deleted'
            ? [{ label: tx('openFileAction'), icon: 'file', run: () => void openFile(diskP, false) }, '-' as const]
            : !isDiffTab(file.path) && hasChange(diskP) && file.kind !== 'deleted'
              ? [{ label: tx('openChangesAction'), icon: 'diff', run: () => void openFile(diskP, true) }, '-' as const]
              : []),
          { label: tx('goToSymbol'), icon: 'search', hint: fmtShortcut('O', { mod: true, shift: true, mac: IS_MAC }), run: () => openQuick('@') },
          { label: tx('goToLine'), hint: fmtShortcut('G', { mod: true, mac: IS_MAC }), run: () => openQuick(':') },
          '-',
          { label: tx('download'), icon: 'download', disabled: file.kind === 'deleted', run: () => download(diskP) },
          ...nativeItems(diskP),
          { label: tx('copyPath'), icon: 'copy', run: () => copy(diskP) },
          { label: tx('copyRelativePath'), run: () => copy(rel(diskP)) },
          { label: tx('copyFileContents'), icon: 'copy', disabled: !hasTextBuffer(file), run: () => copy(hasTextBuffer(file) ? file.draft : '', tx('fileContentsCopied')) },
          ...(standalone
            ? []
            : [
                { label: tx('addToChat'), icon: 'chat', run: () => addToChat(diskP, false) },
                { label: tx('copyPasteInInputTo'), run: () => copyRef(diskP, false) },
              ]),
          '-',
          { label: wrap ? tx('disableWordWrap') : tx('enableWordWrap'), icon: 'wrap', hint: fmtShortcut('Z', { alt: true, mac: IS_MAC }), run: toggleWrap },
          dirty
            ? { label: tx('discardAndReload'), icon: 'refresh', danger: true, run: async () => (await confirmDiscard()) && reload() }
            : { label: tx('reload'), icon: 'refresh', run: reload },
          '-',
          { label: tx('rename'), icon: 'edit', disabled: file.kind === 'deleted', run: () => rename(diskP) },
        ]
      : [
          { label: tx('copyDirectoryPath'), icon: 'copy', run: () => copy(root ?? cwd) },
          { label: hidden ? tx('hideHiddenFiles') : tx('showHiddenFiles'), icon: 'eye', run: () => (lsSet('wp-hidden', !hidden), setHidden(!hidden)) },
        ];
    openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, items);
  };

  // ---------- Shortcuts: Ctrl+P quick open, Ctrl+Shift+O symbols, Ctrl+G go to line, Ctrl+Alt+N new untitled file, nav history ----------
  useEffect(() => {
    if (!visible) return;
    const isNavigableFile = isPanelNavTab;
    // Capture phase so code/file history runs before CodeMirror (selectSyntaxLeft/Right) and never leaks to outer page nav
    const onNavKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.isComposing || e.keyCode === 229 || getState().palette) return;
      // Never hijack keys meant for focused terminals (e.g. bottom TermPanel) or modal/menu overlays
      const target = e.target instanceof Element ? e.target : document.activeElement;
      if (target?.closest('.xterm, .term, .modal-bg, .ctx-menu')) return;
      if (!IS_MAC && e.altKey && e.shiftKey && !e.ctrlKey && !e.metaKey && (e.key === 'ArrowLeft' || e.key === 'ArrowRight')) {
        if (!isNavigableFile(fileRef.current)) return;
        e.preventDefault();
        e.stopPropagation();
        void stepHistoryRef.current(e.key === 'ArrowLeft' ? -1 : 1);
        return;
      }
      const useCode = e.key === 'Unidentified' || e.key === 'Process' || (e.key.length === 1 && e.key.charCodeAt(0) > 127);
      if (IS_MAC && e.ctrlKey && !e.metaKey && !e.altKey && (e.key === '-' || e.key === '_' || (useCode && e.code === 'Minus'))) {
        if (!isNavigableFile(fileRef.current)) return;
        e.preventDefault();
        e.stopPropagation();
        void stepHistoryRef.current(e.shiftKey ? 1 : -1);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (isImeComposing(e) || getState().palette) return;
      const target = e.target instanceof Element ? e.target : document.activeElement;
      if (target?.closest('.xterm, .term')) return;
      // Ctrl+Tab / Ctrl+Shift+Tab: MRU tab switcher across open FilePanel tabs
      if (e.ctrlKey && !e.metaKey && !e.altKey && e.key === 'Tab') {
        const list = openTabsRef.current;
        if (list.length >= 2) {
          e.preventDefault();
          const curPath = fileRef.current?.path;
          const mru = mruTabsRef.current.filter((p) => list.includes(p));
          const ordered = [...mru, ...list.filter((p) => !mru.includes(p))];
          const nextPath = e.shiftKey
            ? ordered[ordered.length - 1]
            : ordered.find((p) => p !== curPath) ?? ordered[0];
          if (nextPath) void openFileInternalRef.current(nextPath, isDiffTab(nextPath));
        }
        return;
      }
      if (!isPrimaryMod(e, IS_MAC)) return;
      if (getState().palette || document.querySelector('.modal-bg, .dlg-bg, .palette-scrim')) return;
      const k = e.key.toLowerCase();
      if (e.altKey) {
        if (!e.shiftKey && (k === 'n' || e.code === 'KeyN')) {
          e.preventDefault();
          newUntitledRef.current();
        }
        return;
      }
      const m: QuickMode | null = k === 'p' && !e.shiftKey ? '' : k === 'o' && e.shiftKey ? '@' : k === 'g' && !e.shiftKey ? ':' : null;
      if (m === null || (m !== '' && !fileRef.current)) return;
      e.preventDefault();
      openQuick(m);
    };
    const onGlobalQuick = (e: Event) => {
      const d = (e as CustomEvent<{ hostId?: string; sessionId?: string; mode?: QuickMode }>).detail;
      if (d?.hostId && d.hostId !== hostId) return;
      if (d?.sessionId && d.sessionId !== sessionId) return;
      openQuick(d?.mode ?? '');
    };
    const onCloseActiveTab = (ev: Event) => {
      if (ev.defaultPrevented) return;
      const curPath = fileRef.current?.path;
      if (!curPath || openTabsRef.current.length === 0) return;
      ev.preventDefault();
      void closeTabRef.current(curPath);
    };
    window.addEventListener('keydown', onNavKey, true);
    window.addEventListener('keydown', onKey);
    window.addEventListener('yi-console:open-quick', onGlobalQuick);
    window.addEventListener('yi-console:close-active-tab', onCloseActiveTab);
    return () => {
      window.removeEventListener('keydown', onNavKey, true);
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('yi-console:open-quick', onGlobalQuick);
      window.removeEventListener('yi-console:close-active-tab', onCloseActiveTab);
    };
  }, [visible, openQuick, hostId, sessionId]);

  const conflictMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
      { label: tx('loadFromDiskDiscardEdits'), icon: 'refresh', run: reload },
      { label: tx('overwriteDiskWithCurrentContents'), icon: 'save', danger: true, run: () => save(true) },
    ]);
  };

  // ---------- Drag to resize the file tree ----------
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

  const rows = useMemo(() => (root ? flatten(root, 0, kids, expanded) : []), [root, kids, expanded, lang]);
  const sRows = useMemo(() => (root && search ? searchRows(root, search.paths, collapsed) : []), [root, search, collapsed]);
  // "Changes": files changed under this working directory (uncommitted vs HEAD, or branch vs merge-base)
  // Outside a git repo, the files tools changed in this session stand in for git status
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
    if (diffScope === 'turn' && turnDiff && git) {
      return { ...git, files: turnDiff.files, total: turnDiff.total };
    }
    if (diffScope === 'branch' && branchDiff && git) {
      return { ...git, files: branchDiff.files, total: branchDiff.total };
    }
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
    // Keys are normalized (lowercased on Windows drives): take the original spelling from git status when there is one
    return allChanged.map((k) => (activeChangesGit?.files.get(k)?.path.replace(/\\/g, '/') ?? k).slice(r.length + 1));
  }, [allChanged, root, activeChangesGit]);
  // Totals at the top of the Changes view: lines added/removed across the listed files (files that can't be computed are skipped)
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

  const normRootSlash = root ? root.replace(/\\/g, '/').replace(/\/+$/, '') : '';
  const reviewRelOf = useCallback(
    (p: string) => {
      const ps = p.replace(/\\/g, '/');
      if (normRootSlash && ps.toLowerCase().startsWith((normRootSlash + '/').toLowerCase())) {
        return ps.slice(normRootSlash.length + 1);
      }
      if (root && ps.startsWith(root.replace(/\\/g, '/'))) {
        return ps.slice(root.length).replace(/^[\\/]/, '') || '.';
      }
      return ps;
    },
    [normRootSlash, root],
  );
  const knownReviewFiles = useMemo(() => {
    const s = new Set<string>(changed);
    for (const p of activeReviewMeta?.includedFiles ?? []) s.add(p);
    return s;
  }, [changed, activeReviewMeta?.includedFiles]);
  const activeReviewLive = useMemo(
    () => (activeReviewId ? [...activeReviewData.live.values()].join('\n').trim() : ''),
    [activeReviewData.live, activeReviewData.version, activeReviewId],
  );
  useEffect(() => {
    if (activeReviewId && activeReviewInfo) {
      syncReviewFromBackend(hostId, activeReviewId).catch(() => {});
    }
  }, [hostId, activeReviewId, activeReviewInfo?.id, activeReviewBusy]);
  const activeReviewSnapshot = useMemo(
    () =>
      activeReviewId
        ? mergeReviewSnapshot(
            extractReviewSnapshot(activeReviewData.events, activeReviewLive, activeReviewBusy, {
              knownFiles: knownReviewFiles,
              cwd: activeReviewInfo?.cwd ?? cwd,
            }),
            hostId,
            activeReviewId,
          )
        : { issues: [], prose: '', latestText: '', hasStructuredBlock: false, round: 0, messageSeq: 0 },
    [activeReviewId, activeReviewData.events, activeReviewData.events.length, activeReviewLive, activeReviewBusy, knownReviewFiles, activeReviewInfo?.cwd, cwd, hostId, reviewVer],
  );
  const activeReviewThreads = useMemo(
    () => (activeReviewId ? extractFindingThreads(activeReviewData.events) : new Map()),
    [activeReviewId, activeReviewData.events, activeReviewData.events.length],
  );
  const activeReviewStream = useMemo(
    () => (activeReviewId ? getActiveFindingStream(activeReviewData.events, activeReviewLive, activeReviewBusy) : null),
    [activeReviewId, activeReviewData.events, activeReviewData.events.length, activeReviewLive, activeReviewBusy],
  );
  const activeReviewPendingPerms = useMemo(() => {
    if (!activeReviewId) return [];
    const open = new Map<string, Extract<HubEvent, { kind: 'permission_request' }>>();
    for (const e of activeReviewData.events) {
      if (e.kind === 'permission_request') open.set(e.requestId, e);
      if (e.kind === 'permission_resolved') open.delete(e.requestId);
    }
    return [...open.values()];
  }, [activeReviewId, activeReviewData.events, activeReviewData.events.length]);
  const answerActiveReviewPerm = (requestId: string, optionId: string, answers?: QuestionAnswer[]) => {
    if (!activeReviewId) return;
    rpc(hostId, 'session.permission', {
      sessionId: activeReviewId,
      requestId,
      optionId,
      answers,
    }).catch(errorToast);
  };
  const activeDispositions = useMemo(
    () => (activeReviewId ? getAllDispositions(hostId, activeReviewId) : {}),
    [hostId, activeReviewId, reviewVer], // eslint-disable-line react-hooks/exhaustive-deps
  );
  const fileIssueBadges = useMemo(
    () =>
      activeReviewId
        ? computeFileIssueBadges(activeReviewSnapshot.issues, activeDispositions, knownReviewFiles, activeReviewInfo?.cwd ?? cwd)
        : new Map<string, FileIssueBadge>(),
    [activeReviewId, activeReviewSnapshot.issues, activeDispositions, knownReviewFiles, activeReviewInfo?.cwd, cwd],
  );
  const activeReviewTotals = useMemo(() => {
    let high = 0, medium = 0, low = 0, open = 0;
    for (const it of activeReviewSnapshot.issues) {
      const d = activeDispositions[it.id] ?? 'open';
      if (d === 'dismissed') continue;
      if (it.severity === 'high') high += 1;
      else if (it.severity === 'medium') medium += 1;
      else low += 1;
      if (d === 'open') open += 1;
    }
    return { high, medium, low, total: high + medium + low, open };
  }, [activeReviewSnapshot.issues, activeDispositions]);
  const reviewIncludedSet = useMemo(
    () => (activeReviewMeta?.includedFiles?.length ? new Set(activeReviewMeta.includedFiles) : null),
    [activeReviewMeta?.includedFiles],
  );
  const reviewCleanCheck = useCallback(
    (relPath: string) => {
      if (!activeReviewId || activeReviewBusy || !activeReviewSnapshot.hasStructuredBlock) return false;
      if (reviewIncludedSet && !reviewIncludedSet.has(relPath)) return false;
      return true;
    },
    [activeReviewId, activeReviewBusy, activeReviewSnapshot.hasStructuredBlock, reviewIncludedSet],
  );
  const displayedChanged = useMemo(() => {
    if (!reviewOnlyFilter || !activeReviewId) return changed;
    return changed.filter((r) => (fileIssueBadges.get(r)?.total ?? 0) > 0);
  }, [changed, reviewOnlyFilter, activeReviewId, fileIssueBadges]);
  const cRows = useMemo(() => (root ? searchRows(root, displayedChanged, collapsed) : []), [root, displayedChanged, collapsed]);
  const toggleCollapsed = (r: TreeRow) =>
    setCollapsed((s) => {
      const n = new Set(s);
      const k = r.key.slice(2);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });
  const pickView = (v: 'all' | 'changes' | 'search') => {
    lsSet(viewKey, v);
    setView(v);
    setCollapsed(new Set());
  };
  // "View changes": switch the side column to "Changes" and make sure it's visible; the editor keeps whatever it shows
  // (like VS Code's Source Control view). Taken on mount too, since a closed panel mounts after the event has fired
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
      const d = (e as CustomEvent<{ hostId: string; sessionId: string; turn?: number }>).detail;
      if (d.hostId === hostId && d.sessionId === sessionId) take();
    };
    window.addEventListener(OPEN_CHANGES, on);
    return () => window.removeEventListener(OPEN_CHANGES, on);
  }, [hostId, sessionId, loadGit]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (autoOpenTurnRef.current == null || diffScope !== 'turn' || !activeTurnCkpt || activeTurnCkpt.turn !== autoOpenTurnRef.current) return;
    if (!turnDiff || turnDiff.endRef !== activeTurnCkpt.endRef || !turnDiff.files.size) return;
    autoOpenTurnRef.current = null;
    const first = [...turnDiff.files.values()][0];
    if (first) void openFileRef.current(first.path, true);
  }, [diffScope, activeTurnCkpt, turnDiff]);
  const showTree = treeOpen || (!file && !combinedDiffOpen);
  const pageVisible = usePageVisible();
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
  // On mobile, after opening a file from the tree, back returns to the tree first; pressing again closes the whole file panel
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

  // ---------- Full-file diff (VS Code style): both whole files, falling back to the hunk-only diff ----------
  /** Revisions to fetch for the current view: working tree vs HEAD/merge-base, turn checkpoint pair, or commit vs parent */
  const isTurnSnapshot = diffScope === 'turn' && !!activeTurnCkpt?.endRef;
  // When opening diff:<path>.ipynb while a skinny detached buffer is loaded (and clean), upgrade
  // to the full working-tree text so MergeDiff never compares git.blob against `__yiOutputRef` placeholders.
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
  const diffBaseRev = isTurnSnapshot
    ? activeTurnCkpt!.baseRef
    : diffScope === 'branch' && branchDiff?.mergeBase
      ? branchDiff.mergeBase
      : 'HEAD';
  const diffEndRev = isTurnSnapshot ? activeTurnCkpt!.endRef! : '';
  const blobSpecs: [string, string][] = !file
    ? []
    : file.kind === 'commit'
      ? [[file.commit.baseHash ?? `${file.commit.hash}^`, file.commit.rel], [file.commit.hash, file.commit.rel]]
      : viewing === 'diff' && curGit && isTurnSnapshot
        ? [[diffBaseRev, curGit.rel], [diffEndRev, curGit.rel]]
        : viewing === 'diff' && curGit && ((file.kind === 'text' && !file.truncated) || file.kind === 'deleted')
          ? [[diffBaseRev, !isTurnSnapshot && diffBaseRev === 'HEAD' ? (curGit.oldPath ?? curGit.rel) : curGit.rel]]
          : [];
  const blobWant = blobSpecs.map(([r, p]) => blobKey(r, p)).join('|');
  useEffect(() => {
    const gen = gitCacheGenRef.current;
    for (const [r, p] of blobSpecs) {
      const k = blobKey(r, p);
      const inflightKey = `${gen}\n${hostId}\n${cwd}\n${k}`;
      if (k in blobs || blobInFlightRef.current.has(inflightKey)) continue;
      blobInFlightRef.current.add(inflightKey);
      const revArg = r === 'HEAD' && git?.head ? git.head : r;
      rpc<GitBlob>(hostId, 'git.blob', { cwd, path: p, rev: revArg })
        .then((b) => {
          if (gitCacheGenRef.current !== gen) return;
          setBlobs((m) => ({ ...m, [k]: b }));
        })
        // Older yi-agentd without git.blob, or a read error: use the hunk-only diff
        .catch(() => {
          if (gitCacheGenRef.current !== gen) return;
          setBlobs((m) => ({ ...m, [k]: null }));
        })
        .finally(() => blobInFlightRef.current.delete(inflightKey));
    }
  }, [hostId, cwd, blobWant, blobs, git?.head]); // eslint-disable-line react-hooks/exhaustive-deps
  const blobText = (b: GitBlob | null | undefined): string | null | undefined =>
    b === undefined ? undefined : !b || b.binary || b.tooLarge ? null : b.exists ? (b.text ?? '') : '';
  /** {a, b} for MergeDiff; undefined while loading; null to fall back to PaneDiff */
  const full: { a: string; b: string } | null | undefined = (() => {
    if (!file) return null;
    if (viewing === 'compare') {
      if (ipynbHasDetached) return null;
      return compare && hasTextBuffer(file) && (file.kind === 'untitled' || !file.truncated)
        ? { a: file.draft, b: compare.text }
        : null;
    }
    if (!blobSpecs.length) return null;
    if (viewing === 'diff' && ipynb && !isTurnSnapshot && file.kind === 'text' && ipynbHasDetached) {
      // Never feed skinny `__yiOutputRef` placeholders into editable MergeDiff: wait for full upgrade
      // when clean, or fall back to read-only hunk diff if dirty or upgrade failed.
      if (file.draft !== file.content || nbDiffUpgradeFailedKey === activeNbDiffKey) return null;
      return undefined;
    }
    const stale = staleBlobs.current.key === gitKey(hostId, cwd) ? staleBlobs.current.blobs : {};
    const texts = blobSpecs.map(([r, p]) => {
      const k = blobKey(r, p);
      return blobText(k in blobs ? blobs[k] : stale[k]);
    });
    if (texts.some((x) => x === null)) return null;
    if (texts.some((x) => x === undefined)) return undefined;
    // Historical snapshot (commit or turn checkpoint): both sides from git.blob; working tree: editor draft
    return file.kind === 'commit' || isTurnSnapshot
      ? { a: texts[0]!, b: texts[1]! }
      : { a: texts[0]!, b: file.kind === 'deleted' ? '' : hasTextBuffer(file) ? file.draft : '' };
  })();
  const hasFullMerge = !!full;
  useEffect(() => {
    setDiffStats((cur) => (cur.activeIndex === -1 && cur.total === 0 ? cur : { activeIndex: -1, total: 0 }));
  }, [file?.path, viewing, diffBaseRev, diffEndRev, compare?.path, hasFullMerge]);
  const flipCollapse = () => {
    flushActiveEditor();
    lsSet('wp-diff-fold', !diffCollapse);
    setDiffCollapse(!diffCollapse);
  };
  const mergeView = (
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
    const editable = !!opts?.editable;
    const diffRelPath = activeReviewId
      ? normalizeReviewPath(reviewRelOf(refPath), knownReviewFiles, activeReviewInfo?.cwd ?? cwd) ?? reviewRelOf(refPath)
      : '';
    const fileIssues =
      activeReviewId && diffRelPath
        ? activeReviewSnapshot.issues.filter((it) => it.file && it.file === diffRelPath)
        : [];
    const fileIssuesById = new Map<string, ReviewIssue>();
    for (const it of fileIssues) fileIssuesById.set(it.id, it);
    const openInFileIssues = fileIssues.filter((it) => (activeDispositions[it.id] ?? 'open') === 'open');
    const stepFileIssue = (delta: number) => {
      if (!fileIssues.length) return;
      const idx = (diffIssueCursor + delta + fileIssues.length) % fileIssues.length;
      const target = fileIssues[idx];
      setDiffIssueCursor(idx);
      setShowInlineReviews(true);
      setHighlightedFindingId(target.id);
      setGoto({ line: target.line ?? 1, n: Date.now() });
    };
    return (
      <div className="wp-diff wp-diff-full">
        {activeReviewId && activeReviewInfo && fileIssues.length > 0 && (
          <div className="wp-diff-review-bar">
            <div className="wp-diff-review-left">
              {(() => {
                const hello = hostStatus(hostId).hello;
                const badge = resolveSessionBadge(activeReviewInfo, hello?.agents, hello?.acpAgents);
                return (
                  <>
                    <ToolBadge tool={badge.tool} size={13} label={badge.label} color={badge.color} />
                    <span className="wp-diff-review-title">
                      {tx('reviewFileRibbonTitle', { tool: sessionToolLabel(activeReviewInfo, hello?.acpAgents, hello?.agents), n: fileIssues.length })}
                    </span>
                  </>
                );
              })()}
              {openInFileIssues.length > 0 && (
                <span className="wp-diff-review-open">{openInFileIssues.length}</span>
              )}
            </div>
            <div className="wp-diff-review-acts">
              {fileIssues.length > 1 && (
                <>
                  <button
                    type="button"
                    className="icon-btn"
                    title={tx('reviewPrevIssue')}
                    onClick={() => stepFileIssue(-1)}
                  >
                    <Icon name="up" size={12} />
                  </button>
                  <button
                    type="button"
                    className="icon-btn"
                    title={tx('reviewNextIssue')}
                    onClick={() => stepFileIssue(1)}
                  >
                    <Icon name="down" size={12} />
                  </button>
                </>
              )}
              <button
                type="button"
                className="wp-review-link"
                onClick={() => setShowInlineReviews((v) => !v)}
              >
                {showInlineReviews ? tx('reviewHideInline') : tx('reviewShowInline')}
              </button>
              {openInFileIssues.length > 0 && (
                <button
                  type="button"
                  className="btn small primary"
                  onClick={() => {
                    const hello = hostStatus(hostId).hello;
                    const badge = resolveSessionBadge(activeReviewInfo, hello?.agents, hello?.acpAgents);
                    const count = adoptReviewFindings({
                      hostId,
                      reviewSessionId: activeReviewId,
                      parentSessionId: sessionId,
                      tool: badge.tool,
                      toolLabel: badge.label,
                      issues: openInFileIssues,
                      commitHash,
                    });
                    if (count > 0) toast(tx('reviewAdoptedToast', { n: count }));
                  }}
                >
                  <Icon name="check" size={11} />
                  {tx('reviewAdoptAllOpen', { n: openInFileIssues.length })}
                </button>
              )}
              <button
                type="button"
                className="btn small"
                onClick={() => void openFile(sideTabPath(activeReviewId))}
              >
                <Icon name="sideChat" size={11} />
                {tx('reviewOpenSideBtn')}
              </button>
            </div>
          </div>
        )}
        <MergeDiff
          ref={mergeRef}
          docKey={file ? `${file.path}#${file.rev}#${compare?.path ?? ''}#${diffBaseRev}#${diffEndRev}` : name}
          a={f.a}
          b={f.b}
          filename={name}
          layout={layout}
          collapse={diffCollapse}
          wrap={wrap}
          readOnly={!editable}
          goto={goto}
          onChange={
            editable && file && hasTextBuffer(file)
              ? (() => {
                  const targetPath = file.path;
                  const targetRev = file.rev;
                  return (draft) => updateFileDraft(targetPath, targetRev, draft);
                })()
              : undefined
          }
          onSave={editable ? () => save() : undefined}
          onToggleWrap={toggleWrap}
          sideAFilename={baseName(pathA)}
          sideBFilename={baseName(pathB)}
          menu={(c) => editorMenu(c.oldSide ? pathA : pathB, commitHash)(c)}
          onNav={(t) => {
            const sideIsA = t.side === 'a' || t.side === 'del-file';
            const navPath = sideIsA ? pathA : pathB;
            const navRev = sideIsA ? opts?.revA : opts?.revB;
            void handleCodeNav(t, navPath, file?.path ?? pathB, 'diff', navRev, opts?.comparePath);
          }}
          onCursorPos={(line, col, side) => {
            curPosRef.current = { path: file?.path ?? pathB, line, col, side };
          }}
          onAddContext={standalone ? undefined : (snip) => pushContextRef(refPath, snip, commitHash)}
          onAddReview={standalone ? undefined : (snip, comment) => pushReviewComment(refPath, snip, comment, commitHash)}
          onCopyHunk={(content) => void copy(content, tx('diffCopied'))}
          onChunksChange={setDiffStats}
          onFocusReview={(id, line) => {
            const idx = fileIssues.findIndex((it) => it.id === id);
            if (idx >= 0) setDiffIssueCursor(idx);
            setShowInlineReviews(true);
            setHighlightedFindingId(id);
            setGoto({ line, n: Date.now() });
          }}
          inlineReviews={(() => {
            const targetPaths = new Set([
              normalizeReviewPath(displayRefPath(refPath, commitHash)),
              normalizeReviewPath(rel(refPath)),
              normalizeReviewPath(refPath),
            ]);
            const humanHere = standalone
              ? []
              : humanReviewRefs
                  .filter((r) => targetPaths.has(normalizeReviewPath(r.path)) && (r.commit ?? '') === (commitHash ?? ''))
                  .map((r) => ({
                    id: `human:${r.id}`,
                    line: r.fromLine || 1,
                    side: r.diffSide,
                    severity: 'low' as const,
                    title: r.comment || '',
                  }));
            const aiHere =
              showInlineReviews && activeReviewId
                ? fileIssues.map((it) => ({ id: it.id, line: it.line ?? 1, severity: it.severity, title: it.title }))
                : [];
            const merged = [...aiHere, ...humanHere];
            return merged.length > 0 ? merged : undefined;
          })()}
          reviewMarkers={
            activeReviewId && fileIssues.length > 0
              ? fileIssues.map((it) => ({ id: it.id, line: it.line ?? 1, severity: it.severity, title: it.title }))
              : undefined
          }
          renderInlineReview={(fid) => {
            if (fid.startsWith('human:')) {
              const refId = fid.slice(6);
              const hr = humanReviewRefs.find((r) => r.id === refId);
              if (!hr) return null;
              return (
                <div className="human-inline-review">
                  <div className="human-inline-review-head">
                    <Icon name="comment" size={12} />
                    <strong>{tx('myInlineReviewLabel')}</strong>
                    <span className="muted small mono">L{hr.fromLine}{hr.toLine > hr.fromLine ? `-${hr.toLine}` : ''}</span>
                    <div className="grow" />
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={async () => {
                        const next = (
                          await askText({
                            title: tx('editInlineReviewTitle'),
                            label: `${hr.path}:${hr.fromLine}`,
                            value: hr.comment ?? '',
                          })
                        )?.trim();
                        if (next) {
                          setComposerRefs(sessionKey, (cur) => cur.map((x) => (x.id === hr.id ? { ...x, comment: next } : x)));
                        }
                      }}
                    >
                      <Icon name="edit" size={11} />
                    </button>
                    <button
                      type="button"
                      className="btn small ghost"
                      onClick={() => setComposerRefs(sessionKey, (cur) => cur.filter((x) => x.id !== hr.id))}
                    >
                      <Icon name="x" size={11} />
                    </button>
                  </div>
                  <div className="human-inline-review-body">{hr.comment}</div>
                </div>
              );
            }
            if (!showInlineReviews || !activeReviewId) return null;
            const it = fileIssuesById.get(fid);
            if (!it || !activeReviewInfo) return null;
            const revHello = hostStatus(hostId).hello;
            const revBadge = resolveSessionBadge(activeReviewInfo, revHello?.agents, revHello?.acpAgents);
            const revLabel = sessionToolLabel(activeReviewInfo, revHello?.acpAgents, revHello?.agents);
            return (
              <ReviewInlineWidget
                hostId={hostId}
                parentSessionId={sessionId}
                reviewSessionId={activeReviewId}
                tool={revBadge.tool}
                toolLabel={revBadge.label ?? revLabel}
                toolColor={revBadge.color}
                issue={it}
                disposition={getFindingDisposition(hostId, activeReviewId, it.id)}
                thread={activeReviewThreads.get(it.id) ?? []}
                streamingText={activeReviewStream?.findingId === it.id ? activeReviewStream.liveText : undefined}
                busy={activeReviewBusy}
                connected={connected}
                pendingPerms={activeReviewPendingPerms}
                onAnswerPerm={answerActiveReviewPerm}
                highlighted={highlightedFindingId === it.id}
                commitHash={commitHash}
                onOpenSideChat={() => void openFile(sideTabPath(activeReviewId))}
              />
            );
          }}
        />
      </div>
    );
  };
  /** Toolbar buttons for the full-file diff: previous / next change and collapsing unchanged regions (none for an added /
   *  deleted file, which MergeDiff shows as the single file) */
  const singleFile = !!full && oneSided(full.a, full.b);
  const mergeBtns = full && !singleFile ? (
    <>
      {diffStats.total > 0 && (
        <span
          className="wp-diff-cnt"
          title={tx('diffChangeProgress', { cur: Math.max(1, diffStats.activeIndex + 1), total: diffStats.total })}
        >
          {`${Math.max(1, diffStats.activeIndex + 1)} / ${diffStats.total}`}
        </span>
      )}
      <button className="icon-btn" title={tx('previousChange', { key: fmtShortcut('F5', { shift: true, alt: true, mac: IS_MAC }) })} onClick={() => mergeRef.current?.prev()}>
        <Icon name="up" size={14} />
      </button>
      <button className="icon-btn" title={tx('nextChange', { key: fmtShortcut('F5', { alt: true, mac: IS_MAC }) })} onClick={() => mergeRef.current?.next()}>
        <Icon name="down" size={14} />
      </button>
      <button className="icon-btn" title={diffCollapse ? tx('showUnchangedRegions') : tx('collapseUnchangedRegions')} onClick={flipCollapse}>
        <Icon name={diffCollapse ? 'unfold-all' : 'fold-all'} size={14} />
      </button>
    </>
  ) : null;
  const loadingChanges = (
    <div className="wp-empty">
      <div className="muted small">
        <span className="spinner" /> {tx('readingChanges')}
      </div>
    </div>
  );

  const aiBrowserOk = !!sessInfo && canUseBrowser(hostStatus(hostId).hello, sessInfo);
  const toggleHidden = () => (lsSet('wp-hidden', !hidden), setHidden(!hidden));
  const newMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu({ clientX: r.right - 160, clientY: r.bottom + 4 }, [
      { label: tx('newFile'), icon: 'file', run: () => root && create(root, 'file') },
      { label: tx('newFolder'), icon: 'folder', run: () => root && create(root, 'dir') },
      '-',
      { label: tx('openWebPage'), icon: 'globe', run: () => openWeb() },
      ...(aiBrowserOk ? [{ label: aiT('openAiBrowser'), icon: 'bot', run: () => openFile(AI_PREFIX + sessionId) }] : []),
    ]);
  };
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

  const viewTab = (v: 'all' | 'changes' | 'search', label: React.ReactNode, extra: Partial<React.ButtonHTMLAttributes<HTMLButtonElement>> = {}) => (
    <button role="tab" aria-selected={view === v} className={view === v ? 'active' : ''} onClick={() => pickView(v)} {...extra}>
      {label}
    </button>
  );

  const currentWorktree = worktrees.find((w) => norm(w.path) === norm(cwd));
  const wtLabel = currentWorktree?.branch || git?.branch || baseName(cwd);
  const effBranchBase = branchBase || branchDiff?.base || branchesInfo?.defaultBranch || '';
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

  const combinedRefreshSeqRef = useRef(0);
  const combinedRefreshRev = useMemo(
    () => String(++combinedRefreshSeqRef.current),
    [activeChangesGit, diffScope, effBranchBase, activeTurnCkpt?.baseRef, activeTurnCkpt?.endRef],
  );
  const combinedDiffEntries = useMemo(
    () =>
      allChanged
        .map((k) => activeChangesGit?.files.get(k))
        .filter((f): f is GitFile => !!f)
        .map((f) => {
          const abs = relOpen(f.rel);
          return {
            rel: f.rel,
            abs,
            refPath: displayRefPath(abs),
            status: f.status,
            added: f.added,
            deleted: f.deleted,
            oldPath: f.oldPath,
          };
        }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [allChanged, activeChangesGit, root],
  );
  const combinedInitialDiffs = useMemo(() => {
    const out: Record<string, string | null> = {};
    for (const f of combinedDiffEntries) {
      const g = activeChangesGit?.files.get(diskNorm(f.abs));
      const d = g?.diff || fileDiffs[diffCacheKey(f.abs)];
      if (d != null) out[f.rel] = d;
    }
    return out;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [combinedDiffEntries, activeChangesGit, fileDiffs, diffScope, branchDiff?.mergeBase, activeTurnCkpt?.baseRef, activeTurnCkpt?.endRef]);

  // Changes view with nothing uncommitted: the commit history box below takes the remaining height
  const histGrow = view === 'changes' && !!git && gitReady && cRows.length === 0;
  const tree = (
    <div className="wp-side" ref={sideRef} style={paneShown ? { width: treeW } : undefined}>
      <div className="wp-side-head">
        <div className="wp-views" role="tablist" aria-label={tx('fileViews')}>
          {viewTab('all', tx('files'))}
          {viewTab(
            'changes',
            <>
              {tx('changes')}
              {changed.length > 0 && <span className="wp-count">{changed.length}</span>}
            </>,
            {
              // Usable while git status is still loading (the commit history below doesn't wait for it)
              disabled: gitReady && !git && touched.size === 0,
              title: git || !gitReady
                ? tx('uncommittedChangesInTheWorkspace')
                : touched.size
                  ? tx('filesChangedByToolsIn')
                  : tx('notAGitRepoAnd'),
            },
          )}
          {viewTab('search', tx('search'), { title: tx('searchInFileContents') })}
        </div>
        <div className="grow" />
        {view !== 'changes' && (
          <>
            <button className="icon-btn" title={tx('quickOpenP', { v: navigator.platform.includes('Mac') ? '⌘' : 'Ctrl+' })} onClick={() => openQuick('')}>
              <Icon name="zoom" size={14} />
            </button>
            <button className="icon-btn" title={tx('new')} disabled={!root} onClick={newMenu}>
              <Icon name="plus" size={15} />
            </button>
          </>
        )}
        <button className="icon-btn" title={tx('refresh')} onClick={refreshTree}>
          {treeLoading || (view === 'changes' && gitLoading) ? <span className="spinner mini" /> : <Icon name="refresh" size={14} />}
        </button>
      </div>
      {git && (() => {
        const curWt = worktrees.find((w) => w.isCurrent || norm(w.path) === norm(cwd));
        const curBr = branchesInfo?.branches.find((b) => b.current || (!!git.branch && b.name === git.branch));
        const aheadCount = git.hasTrack ? (git.ahead ?? 0) : (curBr?.ahead ?? curWt?.ahead ?? 0);
        const behindCount = git.hasTrack ? (git.behind ?? 0) : (curBr?.behind ?? curWt?.behind ?? 0);
        const inLinkedWt = isOtherWorktree || (!!curWt && !curWt.isMain);
        const pullOnly = behindCount > 0 && aheadCount === 0;
        return (
          <div className={`wp-ctx-bar ${isOtherWorktree ? 'other' : ''}`}>
            <button
              ref={bwBtnRef}
              type="button"
              className={`wp-ctx-branch truncate ${isOtherWorktree ? 'other' : ''} ${bwOpen ? 'open' : ''}`}
              aria-expanded={bwOpen}
              aria-haspopup="dialog"
              title={onSwitchCwd && worktrees.length > 1 ? tx('switchBranchOrWorktree') : tx('switchOrCreateBranch')}
              onClick={toggleBwPopover}
            >
              <Icon name={inLinkedWt ? 'git-worktree' : 'git-branch'} size={12} />
              <span className="truncate">{git.branch || wtLabel || 'HEAD'}</span>
              <Icon name="down" size={10} />
            </button>
            <div className="grow" />
            <WorktreeHookBanner hostId={hostId} cwd={cwd} />
            <PrStatusBadge
              hostId={hostId}
              cwd={cwd}
              sessionId={standalone ? undefined : sessionId}
              branch={git.branch}
              onRefreshTrigger={prRefreshTick}
            />
            {onSwitchCwd && isOtherWorktree && baseCwd && (
              <button
                type="button"
                className="wp-wt-back"
                title={tx('backToSessionDir')}
                onClick={() => switchWorktree(baseCwd)}
              >
                <Icon name="back" size={11} />
                <span>{tx('mainDirShort')}</span>
              </button>
            )}
            <button
              type="button"
              className={`wp-ctx-sync ${fetching || gitBusy ? 'spinning' : ''}`}
              disabled={fetching || gitBusy}
              title={pullOnly ? tx('pullSyncAction') : tx('fetchRemotesAction')}
              aria-label={pullOnly ? tx('pullSyncAction') : tx('fetchRemotesAction')}
              onClick={() => void (pullOnly ? doPull() : doFetch())}
            >
              <Icon name="refresh" size={11} />
              {aheadCount > 0 && <span className="mono">↑{aheadCount}</span>}
              {behindCount > 0 && <span className="mono">↓{behindCount}</span>}
            </button>
          </div>
        );
      })()}
      {onSwitchCwd && newWorktree && (
        <div className="wp-wt-notice">
          <span className="truncate" title={newWorktree.path}>
            {tx('newWorktreeDetected', { name: newWorktree.branch || baseName(newWorktree.path) })}
          </span>
          <button
            type="button"
            className="wp-wt-notice-act"
            onClick={() => void switchWorktree(newWorktree.path)}
          >
            {tx('switchToWorktree')}
          </button>
          <button type="button" className="icon-btn" title={tx('close')} onClick={() => setNewWorktree(null)}>
            <Icon name="x" size={11} />
          </button>
        </div>
      )}
      {view === 'search' && root ? (
        <GrepPanel
          hostId={hostId}
          root={root}
          visible={visible && view === 'search'}
          onOpen={(r, line, col, len) => openFile(relOpen(r), false, { line, col, len, colUnit: 'char' })}
          openFiles={[
            ...new Set(
              tabs
                .filter((t) => isDiskBackedTabKey(t))
                .map((t) => stripDiffTabPrefix(t))
                .filter((p) => rel(p) !== p)
                .map(rel),
            ),
          ]}
          dirty={dirty && file && file.kind === 'text' && curDiskPath && rel(curDiskPath) !== curDiskPath ? { rel: rel(curDiskPath), draft: file.draft } : null}
          getLiveDirty={() => {
            const cur = fileRef.current;
            if (!cur || cur.kind !== 'text') return null;
            const dp = stripDiffTabPrefix(cur.path);
            const r = rel(dp);
            if (r === dp) return null;
            const liveDraft = getActiveEditorText(cur);
            return liveDraft !== cur.content ? { path: cur.path, rel: r, rev: cur.rev, draft: liveDraft } : null;
          }}
          includeRequest={grepInclude}
          queryRequest={grepQuery}
          onPreview={async (r, line, col, len, after) => {
            const abs = relOpen(r);
            await openFile(abs, false, { line, col, len, colUnit: 'char' });
            if (norm(stripDiffTabPrefix(fileRef.current?.path ?? '')) === norm(abs)) {
              flushActiveEditor();
              setCompare({ path: abs, text: after, replace: true });
            }
          }}
          onDraft={(next, expect) => {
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
          onReplaced={(paths) => {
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
        />
      ) : (
        <>
          {view === 'changes' && git && (
            <div className="wp-scope-strip">
              <div className="wp-scope-tabs" role="tablist">
                <button
                  type="button"
                  role="tab"
                  aria-selected={diffScope === 'uncommitted'}
                  className={`wp-scope-tab ${diffScope === 'uncommitted' ? 'active' : ''}`}
                  onClick={() => {
                    flushActiveEditor();
                    setDiffScope('uncommitted');
                  }}
                >
                  <span>{tx('diffScopeUncommitted')}</span>
                  {uncommittedKeys.length > 0 && <span className="wp-scope-cnt">{uncommittedKeys.length}</span>}
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={diffScope === 'branch'}
                  className={`wp-scope-tab ${diffScope === 'branch' ? 'active' : ''}`}
                  title={diffScope === 'branch' ? tx('changeBaseBranch') : effBranchBase ? tx('diffScopeBranchVs', { base: effBranchBase }) : tx('diffScopeBranch')}
                  onClick={(e) => {
                    if (diffScope === 'branch') void openBaseBranchMenu(e);
                    else {
                      flushActiveEditor();
                      setDiffScope('branch');
                    }
                  }}
                >
                  <span className="truncate">
                    {effBranchBase ? tx('diffScopeBranchVs', { base: effBranchBase }) : tx('diffScopeBranch')}
                  </span>
                  {diffScope === 'branch' && <Icon name="down" size={10} />}
                </button>
                {turnCheckpoints.length > 0 && activeTurnCkpt && (
                  <button
                    type="button"
                    role="tab"
                    aria-selected={diffScope === 'turn'}
                    className={`wp-scope-tab ${diffScope === 'turn' ? 'active' : ''}`}
                    title={diffScope === 'turn' ? tx('changeTurnCheckpoint') : tx('diffScopeTurnN', { n: activeTurnCkpt.turn })}
                    onClick={(e) => {
                      if (diffScope === 'turn' && turnCheckpoints.length > 1) openTurnMenu(e);
                      else {
                        flushActiveEditor();
                        setDiffScope('turn');
                      }
                    }}
                  >
                    <span>{tx('diffScopeTurnN', { n: activeTurnCkpt.turn })}</span>
                    {diffScope === 'turn' && turnCheckpoints.length > 1 && <Icon name="down" size={10} />}
                  </button>
                )}
              </div>
              <div className="wp-scope-right">
                {totals && changed.length > 0 && <LineStat a={totals.a} d={totals.d} />}
                {combinedDiffEntries.length > 0 && (
                  <button
                    type="button"
                    className={`icon-btn wp-scope-act ${combinedDiffOpen ? 'active' : ''}`}
                    title={tx('combinedDiffTitle')}
                    aria-label={tx('combinedDiffTitle')}
                    onClick={() => setCombinedDiffOpen((v) => !v)}
                  >
                    <Icon name="layers" size={13} />
                  </button>
                )}
                {diffScope === 'uncommitted' && uncommittedKeys.length > 0 && (
                  <button
                    type="button"
                    className="icon-btn wp-scope-act"
                    title={tx('discardAllChanges')}
                    aria-label={tx('discardAllChanges')}
                    disabled={discarding}
                    onClick={discardAllUncommitted}
                  >
                    <Icon name="rotate-l" size={13} />
                  </button>
                )}
              </div>
            </div>
          )}
          {view === 'changes' && conflictStatus?.inConflict && (
            <div className="wp-conflict-banner" role="alert">
              <div className="wp-conflict-head">
                <Icon name="alert" size={13} />
                <strong>{tx('gitConflictBannerTitle', { op: conflictStatus.operation || 'merge', count: conflictStatus.files.length })}</strong>
              </div>
              {conflictStatus.files.length > 0 && (
                <div className="wp-conflict-files mono small">
                  {conflictStatus.files.slice(0, 6).join(', ')}
                  {conflictStatus.files.length > 6 ? ` +${conflictStatus.files.length - 6}` : ''}
                </div>
              )}
              <div className="wp-conflict-acts">
                <button type="button" className="btn small" disabled={gitBusy} onClick={() => void doAbortConflict()}>
                  {tx('abortConflictBtn')}
                </button>
                {!standalone && (
                  <button type="button" className="btn small primary" onClick={resolveConflictsWithAi}>
                    <Icon name="bolt" size={12} />
                    <span>{tx('resolveWithAiBtn')}</span>
                  </button>
                )}
              </div>
            </div>
          )}
          {view === 'all' && (
            <div className="wp-filter">
              <Icon name="search" size={13} />
              <input
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
                placeholder={tx('filterByFileName')}
                aria-label={tx('filterByFileName2')}
                onKeyDown={(e) => !isImeComposing(e) && e.key === 'Escape' && setFilter('')}
              />
              {filter && (
                <button className="icon-btn" title={tx('clear')} onClick={() => setFilter('')}>
                  <Icon name="x" size={12} />
                </button>
              )}
            </div>
          )}
          <div
            className={`wp-tree ${dropDir === root ? 'drop' : ''} ${histGrow ? 'shrink' : ''}`}
            role="tree"
            aria-label={tx('fileTree')}
            tabIndex={0}
            ref={treeBox}
            {...treeDrop}
            onPointerDownCapture={(e) => {
              const row = (e.target as Element).closest<HTMLElement>('[data-path]');
              if (row) {
                lastRow.current = { path: row.dataset.path!, isDir: row.dataset.dir === '1' };
                setFocusKey(row.dataset.key ?? null);
              }
            }}
            onKeyDown={treeKey}
            onContextMenu={(e) =>
              root &&
              !q &&
              openMenu(e, [
                { label: tx('newFile'), icon: 'plus', run: () => create(root, 'file') },
                { label: tx('newFolder'), icon: 'folder', run: () => create(root, 'dir') },
                '-',
                { label: hidden ? tx('hideHiddenFiles') : tx('showHiddenFiles'), icon: 'eye', run: toggleHidden },
                { label: tx('copyDirectoryPath'), icon: 'copy', run: () => copy(root) },
                ...(isLocal ? [{ label: tx('showInFileManager'), icon: 'folder', run: () => openNative(root, false) }] : []),
              ])
            }
          >
            {view === 'all' && q ? (
              !search || search.q !== q ? (
                <div className="wp-tip">{tx('searching')}</div>
              ) : search.error ? (
                <div className="wp-tip">
                  <b>{tx('cannotSearchFilesRightNow')}</b>
                  {tx('tryAgainLaterOrClear')}
                </div>
              ) : sRows.length === 0 ? (
                <div className="wp-tip">
                  <b>{tx('noMatchingFiles')}</b>
                  {tx('tryAnotherTermOrSwitch')}
                </div>
              ) : (
                <>
                  <Rows
                    rows={sRows}
                    scroller={treeBox}
                    git={git}
                    selected={isDiff ? undefined : file?.path}
                    focused={focusKey}
                    onToggle={toggleCollapsed}
                    onOpen={(r) => openFile(r.path)}
                    onMenu={rowMenu}
                    onDragRow={dragRow}
                  />
                  {search.truncated && <div className="wp-limit">{tx('showingTheFirstResultsNarrow', { length: search.paths.length })}</div>}
                </>
              )
            ) : view === 'changes' &&
              (!gitReady ||
                (diffScope === 'branch' && branchDiffLoading && !branchDiff) ||
                (diffScope === 'turn' && turnDiffLoading && !turnDiff)) ? (
              <div className="wp-tip wp-tip-loading">
                <span className="spinner mini" />
                <span>{tx('readingChanges')}</span>
              </div>
            ) : view === 'changes' && (git || touched.size > 0) ? (
              <>
                {!git && <div className="wp-limit">{tx('notAGitRepoFiles')}</div>}
                {activeChangesGit?.total && (
                  <div className="wp-limit">
                    {tx('tooManyChangesShowingThe', { total: activeChangesGit.total, size: activeChangesGit.files.size })}
                  </div>
                )}
                {!git && totals && changed.length > 0 && (
                  <div className="wp-totals">
                    {tx('files2', { length: changed.length })}
                    <LineStat a={totals.a} d={totals.d} />
                  </div>
                )}
                {!standalone && activeReviewInfo && (
                  <div className="wp-review-ov-bar">
                    <button
                      type="button"
                      className="wp-review-ov-main"
                      onClick={() => void openFile(sideTabPath(activeReviewInfo.id))}
                      title={activeReviewMeta?.scopeLabel ?? tx('reviewTabPrefix')}
                    >
                      {(() => {
                        const hello = hostStatus(hostId).hello;
                        const badge = resolveSessionBadge(activeReviewInfo, hello?.agents, hello?.acpAgents);
                        return <ToolBadge tool={badge.tool} size={13} label={badge.label} color={badge.color} />;
                      })()}
                      {activeReviewBusy ? (
                        <span className="wp-review-ov-stat">
                          <span className="spinner mini" />
                          <span>{tx('reviewOverviewRunning')}</span>
                        </span>
                      ) : activeReviewSnapshot.hasStructuredBlock ? (
                        activeReviewTotals.total > 0 ? (
                          <span className="wp-review-ov-counts">
                            {activeReviewTotals.high > 0 && <span className="wp-review-sev sev-high">{activeReviewTotals.high}</span>}
                            {activeReviewTotals.medium > 0 && <span className="wp-review-sev sev-medium">{activeReviewTotals.medium}</span>}
                            {activeReviewTotals.low > 0 && <span className="wp-review-sev sev-low">{activeReviewTotals.low}</span>}
                          </span>
                        ) : (
                          <span className="wp-review-ov-clean">{tx('reviewNoIssuesFound')}</span>
                        )
                      ) : (
                        <span className="truncate muted small">{activeReviewMeta?.scopeLabel ?? tx('reviewTabPrefix')}</span>
                      )}
                    </button>
                    <div className="wp-review-ov-acts">
                      {activeReviewTotals.total > 0 && (
                        <button
                          type="button"
                          className={`wp-review-chip ${reviewOnlyFilter ? 'active' : ''}`}
                          onClick={() => setReviewOnlyFilter((v) => !v)}
                        >
                          {tx('reviewOnlyWithIssues')}
                        </button>
                      )}
                      {reviewSessions.length > 1 && (
                        <button
                          type="button"
                          className="icon-btn"
                          title={tx('reviewSwitchRun')}
                          onClick={(e) => {
                            const r = e.currentTarget.getBoundingClientRect();
                            openMenu(
                              { clientX: r.right - 220, clientY: r.bottom + 4 },
                              reviewSessions.map((rs) => ({
                                label: sideChatTitle(rs),
                                icon: 'review',
                                active: rs.id === activeReviewId,
                                hint: rs.review?.scopeLabel ?? sessionToolLabel(rs, hostStatus(hostId).hello?.acpAgents, hostStatus(hostId).hello?.agents),
                                run: () => setActiveReviewId(hostId, sessionId, rs.id),
                              })),
                            );
                          }}
                        >
                          <Icon name="down" size={11} />
                        </button>
                      )}
                    </div>
                  </div>
                )}
                {cRows.length ? (
                  <Rows
                    rows={cRows}
                    scroller={treeBox}
                    stats
                    git={activeChangesGit}
                    selected={isDiff ? (curDiskPath ?? undefined) : undefined}
                    focused={focusKey}
                    onToggle={toggleCollapsed}
                    onOpen={(r) => openFile(r.path, true)}
                    onMenu={rowMenu}
                    onDiscard={diffScope === 'uncommitted' && git ? discardRow : undefined}
                    onDragRow={dragRow}
                    reviewBadges={activeReviewId ? fileIssueBadges : undefined}
                    reviewRelOf={activeReviewId ? reviewRelOf : undefined}
                    reviewCleanCheck={activeReviewId ? reviewCleanCheck : undefined}
                  />
                ) : reviewOnlyFilter && changed.length > 0 ? (
                  <div className="wp-tip">
                    <b>{tx('reviewNoIssuesUnderFilter')}</b>
                    <button type="button" className="wp-review-link" onClick={() => setReviewOnlyFilter(false)}>
                      {tx('reviewShowAllChanged')}
                    </button>
                  </div>
                ) : (
                  <div className="wp-tip">
                    <b>{tx('noChanges')}</b>
                    {diffScope === 'branch' && effBranchBase
                      ? tx('branchMatchesBase', { base: effBranchBase })
                      : tx('workingTreeMatchesTheLast')}
                  </div>
                )}
              </>
            ) : root ? (
              rows.length ? (
                <Rows
                  rows={rows}
                  scroller={treeBox}
                  git={git}
                  loadingDirs={loadingDirs}
                  selected={isDiff ? undefined : file?.path}
                  focused={focusKey}
                  onToggle={(r) => toggle(r.path)}
                  onOpen={(r) => openFile(r.path)}
                  onMenu={rowMenu}
                  onDragRow={dragRow}
                  dropDir={dropDir}
                  onDropOver={(d) => dropDir !== d && setDropDir(d)}
                />
              ) : (
                <div className="wp-tip">{tx('thisFolderIsEmpty')}</div>
              )
            ) : (
              <div className="wp-tip wp-tip-loading">
                <span className="spinner mini" />
                <span>{tx('loading2')}</span>
              </div>
            )}
          </div>
          {/* Independent of git status: shows right away and loads on its own; hidden only once status says this isn't a repo */}
          {view === 'changes' && (!gitReady || git) && (
            <GitHistory
              hostId={hostId}
              cwd={cwd}
              head={git?.head}
              selected={file?.path}
              grow={histGrow}
              onOpen={(t) => openFile(t)}
              onReviewCommit={standalone ? undefined : (preset) => setReviewPreset(preset)}
            />
          )}
          {view === 'changes' && git && (() => {
            const curWt = dockCurWt;
            const aheadCount = dockAheadCount;
            const behindCount = dockBehindCount;
            const canOpenMerge = !!git.branch && git.branch !== 'HEAD';
            const mergeTargetForDock = smartMergeTarget;
            const liveAheadForTarget = dockMergeAhead?.key === dockMergeKey ? dockMergeAhead.ahead : undefined;
            const hasAheadForMerge =
              liveAheadForTarget != null
                ? liveAheadForTarget > 0
                : curWt?.aheadBase != null
                  ? curWt.aheadBase > 0
                  : false;
            const showAdaptiveMerge =
              canOpenMerge && !!mergeTargetForDock && !isDefaultBranchSelf && hasAheadForMerge;
            const busyDock = pushing || fetching || gitBusy;

            let splitPrimary = false;
            let splitIcon = 'refresh';
            let splitLabel: string = tx('syncBtnShort');
            let splitTitle: string = tx('fetchRemotesAction');
            let splitRun: () => void = () => {
              void doFetch();
            };

            if (commitFiles.length > 0) {
              splitPrimary = true;
              splitIcon = 'git-commit';
              splitLabel = preferCommitPush
                ? tx('commitAndPushCount', { n: commitFiles.length })
                : tx('commitOnlyCount', { n: commitFiles.length });
              splitTitle = tx('commitChanges');
              splitRun = () => openCommit(preferCommitPush);
            } else if (behindCount > 0 && aheadCount === 0) {
              splitPrimary = true;
              splitIcon = 'download';
              splitLabel = tx('pullBehindBtn', { n: behindCount });
              splitTitle = tx('pullSyncAction');
              splitRun = () => void doPull();
            } else if (aheadCount > 0) {
              splitPrimary = true;
              splitIcon = 'upload';
              splitLabel = tx('pushAheadBtn', { n: aheadCount });
              splitTitle = tx('pushBranch');
              splitRun = () => void doPush();
            } else if (showAdaptiveMerge) {
              splitPrimary = false;
              splitIcon = 'git-merge';
              splitLabel = tx('mergeSubmitMergeBtn', { target: mergeTargetForDock });
              splitTitle = tx('mergeBranchMenuItem');
              splitRun = () =>
                openMergeDialog({
                  anchorBranch: git.branch,
                  anchorCwd: cwd,
                  anchorWorktree: curWt ?? null,
                  direction: 'into-target',
                });
            }

            const openDockMenu = (e: React.MouseEvent<HTMLElement>) => {
              const r = e.currentTarget.closest('.wp-dock-split')?.getBoundingClientRect() ?? e.currentTarget.getBoundingClientRect();
              const items: (MenuItem | '-')[] = [
                {
                  label: tx('commitAndPushItem'),
                  icon: 'upload',
                  active: preferCommitPush,
                  disabled: commitFiles.length === 0 || busyDock,
                  run: () => {
                    setPreferCommitPush(true);
                    lsSet('wp-prefer-commit-push', true);
                    openCommit(true);
                  },
                },
                {
                  label: tx('commitOnlyItem', { n: commitFiles.length }),
                  icon: 'git-commit',
                  active: !preferCommitPush,
                  disabled: commitFiles.length === 0 || busyDock,
                  run: () => {
                    setPreferCommitPush(false);
                    lsSet('wp-prefer-commit-push', false);
                    openCommit(false);
                  },
                },
                '-',
                {
                  label: tx('pushBranch'),
                  icon: 'upload',
                  hint: aheadCount > 0 ? `↑${aheadCount}` : undefined,
                  disabled: busyDock,
                  run: () => void doPush(false),
                },
                ...(aheadCount > 0 && behindCount > 0
                  ? [
                      {
                        label: tx('forcePushLeaseAction'),
                        icon: 'upload',
                        danger: true,
                        disabled: busyDock,
                        run: () => void doPush(true),
                      },
                    ]
                  : []),
                {
                  label: tx('pullSyncAction'),
                  icon: 'download',
                  hint: behindCount > 0 ? `↓${behindCount}` : undefined,
                  disabled: busyDock,
                  run: () => void doPull(),
                },
                {
                  label: tx('fetchRemotesAction'),
                  icon: 'refresh',
                  disabled: busyDock,
                  run: () => void doFetch(),
                },
                ...(canOpenMerge
                  ? [
                      '-' as const,
                      {
                        label: tx('mergeBranchMenuItem'),
                        icon: 'git-merge',
                        hint: mergeTargetForDock ? `→ ${mergeTargetForDock}` : undefined,
                        disabled: busyDock,
                        run: () =>
                          openMergeDialog({
                            anchorBranch: git.branch,
                            anchorCwd: cwd,
                            anchorWorktree: curWt ?? null,
                            direction: 'into-target',
                          }),
                      },
                    ]
                  : []),
                '-',
                {
                  label: tx('worktreeSpaceMenuBtn'),
                  icon: 'git-worktree',
                  run: () => openWorktreeSpaceModal(hostId),
                },
              ];
              openMenu({ clientX: r.left, clientY: Math.max(8, r.top - 268) }, items);
            };

            return (
              <div className="wp-git-dock">
                <div className="wp-git-dock-cta">
                  <div className={`wp-dock-split ${splitPrimary ? 'primary' : ''}`}>
                    <button
                      type="button"
                      className="wp-dock-split-main"
                      disabled={busyDock}
                      title={splitTitle}
                      onClick={splitRun}
                    >
                      {busyDock ? <span className="spinner mini" /> : <Icon name={splitIcon} size={13} />}
                      <span className="truncate">{splitLabel}</span>
                    </button>
                    <button
                      type="button"
                      className="wp-dock-split-chev"
                      disabled={busyDock}
                      title={tx('gitActionsMenuTip')}
                      aria-label={tx('gitActionsMenuTip')}
                      onClick={openDockMenu}
                    >
                      <Icon name="down" size={11} />
                    </button>
                  </div>
                  {!standalone && (
                    <button type="button" className="wp-dock-btn ai" title={tx('crossToolReviewTitle')} onClick={() => setReviewPreset({})}>
                      <Icon name="review" size={13} />
                      <span>{tx('reviewBtn')}</span>
                    </button>
                  )}
                </div>
              </div>
            );
          })()}
          {(dropDir || uploading > 0) && (
            <div className="wp-dropbar">
              {uploading > 0 ? (
                <>
                  <span className="spinner" /> {tx('uploadingFiles', { uploading })}
                </>
              ) : (
                <>
                  <Icon name="upload" size={13} /> {tx('dropToUploadTo', { v: rel(dropDir!) })}
                </>
              )}
            </div>
          )}
        </>
      )}
    </div>
  );

  const editor = file && hasTextBuffer(file) && (() => {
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

  // Side chat / review content is actually visible only when the panel is open, the page is foregrounded,
  // and the mobile file tree overlay isn't covering the editor column.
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

  // Content of the editor column: file / changes / compare / review / side chat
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
      return (
        <SubagentView
          key={`${ownerSid}:${tid}`}
          hostId={hostId}
          sessionId={ownerSid}
          taskId={tid}
          navBtns={navBtns}
        />
      );
    })()
  ) : file.kind === 'note' ? (
    <Suspense fallback={null}>
    <NoteTabPane
      key={file.path}
      hostId={hostId}
      sessionId={sessionId}
      tabPath={file.path}
      fullscreen={fullscreen}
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
      mergeView(full, baseName(file.commit.rel), {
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
    <BrowserPane hostId={hostId} root={root ?? cwd} tab={`${WEB_PREFIX}file:${file.path}`} reload={file.kind === 'text' ? file.modified : undefined} onNavigate={(t) => openFile(t)} />
  ) : viewing === 'compare' && full ? (
    mergeView(full, baseName(curDiskPath ?? file.path), {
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
      <PaneDiff diff={{ path: rel(curDiskPath ?? file.path), oldText: hasTextBuffer(file) ? file.draft : '', newText: compare!.text }} layout={layout} {...paneDiffActions(curDiskPath ?? file.path)} />
    </div>
  ) : viewing === 'diff' ? (
    full ? (
      mergeView(full, baseName(curDiskPath ?? file.path), {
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

  const secondPane = second && file && viewing === 'file' && wide() && (
    <div className="wp-second">
      <div className="wp-second-head">
        <FileIcon name={baseName(second.path)} size={13} />
        <span className="truncate" title={second.path}>
          {rel(second.path)}
        </span>
        <span className="muted small">{tx('readOnly')}</span>
        <div className="grow" />
        <button
          className="icon-btn"
          title={tx('compareWith', { v: baseName(file.path) })}
          onClick={() => {
            if (!hasTextBuffer(file)) return toast(tx('currentFileIsNotText'));
            if (!hasTextBuffer(second)) return;
            flushActiveEditor();
            setCompare({ path: second.path, text: second.kind === 'text' ? second.content : second.draft });
          }}
        >
          <Icon name="compare" size={13} />
        </button>
        <button className="icon-btn" title={tx('editOnTheLeft')} onClick={() => (setSecond(null), openFile(second.path))}>
          <Icon name="back" size={13} />
        </button>
        <button className="icon-btn" title={tx('close')} onClick={() => setSecond(null)}>
          <Icon name="x" size={13} />
        </button>
      </div>
      {!hasTextBuffer(second) ? (
        <div className="wp-empty">
          <div className="wp-empty-title">{tx('notATextFile')}</div>
        </div>
      ) : (
        <CodeEditor
          docKey={`2:${second.path}#${second.rev}`}
          value={second.kind === 'text' ? second.content : second.draft}
          filename={baseName(second.path)}
          readOnly
          wrap={wrap}
          onChange={() => {}}
          onSave={() => {}}
          menu={editorMenu(second.path)}
          onToggleWrap={toggleWrap}
          onNav={second.kind === 'untitled' ? undefined : (t) => void handleCodeNav(t, second.path, second.path, 'second')}
          onAddSelection={
            standalone
              ? undefined
              : (sel) => pushContextRef(second.path, { kind: 'code', fromLine: sel.fromLine, toLine: sel.toLine, content: sel.content })
          }
        />
      )}
    </div>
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
        <div className="wp-top">
          <Icon name="folder" size={14} />
          <span className="wp-title truncate" title={root ?? cwd}>
            {baseName(root ?? cwd) || root || cwd}
          </span>
          <div className="grow" />
          {combinedDiffOpen && (
            <button
              type="button"
              className={`icon-btn ${treeOpen ? 'active' : ''}`}
              title={treeOpen ? tx('hideFileTree') : tx('showFileTree')}
              onClick={() => setTree(!treeOpen)}
            >
              <Icon name="fileTree" size={14} />
            </button>
          )}
          <button
            className="icon-btn"
            title={canSideChat ? tx('sideChatPlusTip') : tx('openWebPageNewBrowser')}
            onClick={canSideChat ? openPlusMenu : () => openWeb()}
          >
            <Icon name={canSideChat ? 'plus' : 'globe'} size={14} />
          </button>
          {panelBtns}
        </div>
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
        <div className="wp-head">
          {navBtns}
          {file.commit.baseHash ? (
            <div className="wp-commit-title truncate" title={tx('reviewRangeReadOnly')}>
              <span className="pd-tag">
                {`${file.commit.baseHash.slice(0, 7)}..${file.commit.hash.slice(0, 7)}`}
              </span>
              <span className="muted truncate">{file.commit.rel}</span>
            </div>
          ) : (
            <button
              className="wp-commit-title truncate"
              aria-expanded={commitInfo}
              title={tx('showCommitDetails')}
              onClick={() => setCommitInfo(!commitInfo)}
            >
              <span className="pd-tag">{file.commit.hash.slice(0, 7)}</span>
              <span className="truncate">{file.commit.subject}</span>
              <span className="muted truncate">{file.commit.rel}</span>
              <span className={`chev ${commitInfo ? 'open' : ''}`}>
                <Icon name="chevron" size={12} />
              </span>
            </button>
          )}
          <div className="wp-actions">
            <span className="hide-mobile">{tx('readOnly')}</span>
            {mergeBtns}
            {wide() && !singleFile && (
              <button className="icon-btn" title={layout === 'split' ? tx('switchToStacked') : tx('switchToSideBySide')} onClick={flipLayout}>
                <Icon name={layout === 'split' ? 'rows' : 'columns'} size={14} />
              </button>
            )}
            {git && !gitMark(file.commit.status)[0].includes('D') && (
              <button
                className="icon-btn"
                title={tx('openThisFileInThe')}
                onClick={() => openFile(join(git.repo, file.commit!.rel.split('/').join(sepOf(git.repo))))}
              >
                <Icon name="file" size={14} />
              </button>
            )}
          </div>
        </div>
      )}
      {!combinedDiffOpen && file?.kind === 'commit' && !file.commit.baseHash && commitInfo && (
        <div className="wp-commit-detail">
          <CommitDetails hash={file.commit.hash} author={file.commit.author} time={file.commit.time} message={file.commit.message} />
        </div>
      )}
      {!combinedDiffOpen && isWorkspaceFileTab(file) && (
        <div className="wp-head">
          {navBtns}
          {compare ? (
            <div className="wp-compare-title truncate" title={`${curDiskPath ?? file.path}\n${compare.path}`}>
              <span className="pd-tag del">{baseName(curDiskPath ?? file.path)}</span>
              <Icon name="forward" size={12} />
              <span className="pd-tag add">{compare.replace ? tx('afterReplace') : rel(compare.path)}</span>
            </div>
          ) : (
            file.kind === 'untitled' ? (
              <span className="wp-untitled-title truncate">{nameOf(file.path)}</span>
            ) : (
              <Breadcrumbs hostId={hostId} root={root ?? cwd} path={curDiskPath ?? file.path} hidden={hidden} git={git} onOpen={openFile} dirty={dirty} visible={visible} />
            )
          )}
          <div className="wp-actions">
            {state && (
              <span className={state === 'error' || state === 'conflict' ? 'wp-err' : ''} title={saveError ? trErr(saveError) : undefined}>
                {saveStateText(state)}
              </span>
            )}
            {file.kind === 'text' && file.truncated && <span>{tx('readOnlyFirst1mb')}</span>}
            {file.kind === 'text' && !file.truncated && file.notUtf8 && (
              <span title={tx('shownAsUtf8With')}>
                {tx('readOnlyNotUtf8')}
              </span>
            )}
            {dirty &&
              (saveState === 'conflict' ? (
                <button className="btn small primary" disabled={!connected} onClick={conflictMenu}>
                  {tx('resolveConflict')}
                </button>
              ) : (
                <button className="btn small primary" disabled={!connected || saveState === 'saving'} onClick={() => save()} title={tx('saveCtrlS', { key: fmtShortcut('S', { mod: true, mac: IS_MAC }) })}>
                  <Icon name="save" size={13} /> {tx('save')}
                </button>
              ))}
            {compare && (
              <button className="btn small" onClick={() => setCompare(null)}>
                {tx('endCompare')}
              </button>
            )}
            {viewing !== 'file' && mergeBtns}
            {viewing !== 'file' && wide() && !singleFile && (
              <button className="icon-btn" title={layout === 'split' ? tx('switchToStacked') : tx('switchToSideBySide')} onClick={flipLayout}>
                <Icon name={layout === 'split' ? 'rows' : 'columns'} size={14} />
              </button>
            )}
            {isDiff && file.kind !== 'deleted' && !compare && curDiskPath && (
              <button
                className="icon-btn"
                title={tx('openFileAction')}
                aria-label={tx('openFileAction')}
                onClick={() => void openFile(curDiskPath, false)}
              >
                <Icon name="file" size={14} />
              </button>
            )}
            {!isDiff && hasChange(file.path) && file.kind !== 'deleted' && !compare && curDiskPath && (
              <button
                className="icon-btn"
                title={tx('openChangesAction')}
                aria-label={tx('openChangesAction')}
                onClick={() => void openFile(curDiskPath, true)}
              >
                <Icon name="diff" size={14} />
              </button>
            )}
            {(csv || html || ipynb) && viewing === 'file' && (
              <div className="seg wp-seg">
                <button className={!preview ? 'active' : ''} onClick={() => { flushActiveEditor(); setPreview(false); }}>
                  {tx('source')}
                </button>
                <button
                  className={preview ? 'active' : ''}
                  onClick={() => { flushActiveEditor(); setPreview(true); }}
                  title={html ? tx('showsTheSavedFileRefreshes') : undefined}
                >
                  {csv ? tx('table') : ipynb ? tx('notebookModeLabel') : tx('preview')}
                </button>
              </div>
            )}
            {md && viewing === 'file' && (
              <div className="seg wp-seg">
                <button className={!preview && !(mdSplit && wide()) ? 'active' : ''} onClick={() => pickMdMode('source')}>
                  {tx('source')}
                </button>
                {wide() && (
                  <button className={!preview && mdSplit ? 'active' : ''} onClick={() => pickMdMode('split')} title={tx('editOnTheLeftLive')}>
                    {tx('split')}
                  </button>
                )}
                <button className={preview ? 'active' : ''} onClick={() => pickMdMode('preview')}>
                  {tx('preview')}
                </button>
              </div>
            )}
            {(viewing === 'file' || viewing === 'diff') && hasTextBuffer(file) && (!preview || md || viewing === 'diff') && (
              <button className="icon-btn" title={tx('outlineGoToAFunction', { v: navigator.platform.includes('Mac') ? '⌘' : 'Ctrl+' })} onClick={() => openQuick('@')}>
                <Icon name="outline" size={14} />
              </button>
            )}
            <button className="icon-btn" title={tx('moreFileActions')} onClick={fileMenu}>
              <Icon name="more" size={16} />
            </button>
          </div>
        </div>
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
            {secondPane ? (
              <div className="wp-panes">
                <div className="wp-pane">{mainView}</div>
                {secondPane}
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
          <div className="wp-main wp-empty" onDoubleClick={newUntitled}>
            <Icon name="file" size={28} />
            <div>
              {view === 'changes'
                ? tx('pickAChangedFileOr')
                : tx('pickAFileInThe')}
            </div>
            <div className="muted small">
              {tx('pToOpenAFile', { v: navigator.platform.includes('Mac') ? '⌘' : 'Ctrl+' })}
            </div>
            {openingPath && (
              <div className="wp-loading-overlay" role="status">
                <span className="spinner" />
                <span>{tx('openingFile', { name: baseName(openingPath) })}</span>
              </div>
            )}
          </div>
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
            {tree}
          </>
        )}
      </div>
      {quick !== null && root && (
        <QuickOpen
          hostId={hostId}
          root={root}
          initial={quick}
          recent={[
            ...new Set(
              [...tabs]
                .reverse()
                .filter((t) => isDiskBackedTabKey(t))
                .map((t) => rel(stripDiffTabPrefix(t))),
            ),
          ]}
          current={file && hasTextBuffer(file) ? { name: baseName(curDiskPath ?? file.path), text: file.draft, lines: file.draft.split('\n').length } : null}
          onOpen={(r) => openFile(relOpen(r))}
          onGoto={(line) => {
            flushActiveEditor();
            if (compare) setCompare(null);
            // Jumping via the outline in the Markdown preview: only scroll the preview, don't switch back to source
            if (viewing === 'file' && md && preview) return setMdGoto({ line, n: Date.now() });
            if (viewing === 'file' && md && mdSplit) setMdGoto({ line, n: Date.now() });
            if (viewing === 'file') setPreview(false);
            setGoto({ line, n: Date.now() });
          }}
          onClose={() => setQuick(null)}
        />
      )}
      {commitOpen && git && (
        <CommitDialog
          hostId={hostId}
          cwd={cwd}
          sessionId={standalone ? undefined : sessionId}
          branch={git.branch}
          defaultBranch={branchesInfo?.defaultBranch ?? wtDefaultBranch}
          defaultPush={commitDefaultPush}
          files={commitFiles}
          onCommitted={() => {
            setPrRefreshTick((n) => n + 1);
            refreshGitAll(true);
          }}
          onClose={() => setCommitOpen(false)}
        />
      )}
      {newWtOpen && git && (
        <NewWorktreeDialog
          hostId={hostId}
          cwd={cwd}
          defaultBase={newWtBase || git.branch || effDefaultBranch}
          branchesInfo={branchesInfo}
          worktrees={worktrees}
          canOpenSession={!standalone}
          onCreated={(wtPath, _branch, openSess) => {
            loadWorktrees(true);
            void loadBranches();
            if (openSess && !standalone) openNewSession({ hostId, cwd: wtPath });
            else if (onSwitchCwd) switchWorktree(wtPath);
          }}
          onClose={() => setNewWtOpen(false)}
        />
      )}
      {reviewPreset && !standalone && git && (
        <ReviewLaunchDialog
          hostId={hostId}
          cwd={cwd}
          parentSessionId={sessionId}
          currentAgent={sessionAgentId(sessInfo)}
          currentTool={sessInfo?.tool}
          parentPermissionMode={sessInfo?.permissionMode}
          currentBranch={git.branch}
          branchesInfo={branchesInfo}
          defaultScope={diffScope === 'branch' ? 'branch' : 'uncommitted'}
          branchBase={effBranchBase || undefined}
          branchMergeBase={branchDiff?.mergeBase || undefined}
          uncommittedCount={uncommittedKeys.length}
          branchCount={branchKeys.length}
          preset={reviewPreset}
          onStarted={(rsid) => {
            void openFile(sideTabPath(rsid));
          }}
          onClose={() => setReviewPreset(null)}
        />
      )}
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
      {bwOpen && bwBtnRef.current && git && (
        <BranchWorktreePopover
          anchor={bwBtnRef.current}
          cwd={cwd}
          standalone={standalone}
          worktrees={worktrees}
          currentBranch={git.branch}
          defaultBranch={wtDefaultBranch}
          sessionBaseBranch={sessInfo?.worktree?.baseBranch ?? null}
          branchesInfo={branchesInfo}
          loadingBranches={branchesLoading}
          fetching={fetching}
          hostSessions={hostSessions}
          currentSessionId={sessionId}
          onSwitchWorktree={onSwitchCwd ? switchWorktree : undefined}
          onJumpToSession={(sid) => navigate({ kind: 'session', hostId, sessionId: sid })}
          onNewSessionAt={standalone ? undefined : (p) => openNewSession({ hostId, cwd: p })}
          onCheckoutBranch={checkoutBranch}
          onCreateBranch={(base) => void createBranch(base)}
          onCreateWorktree={(base) => openNewWorktree(base)}
          onOpenBranchInWorktree={(br) => void doOpenBranchInWorktree(br)}
          onOpenMergeDialog={(preset) => openMergeDialog(preset)}
          onCompareBranch={doCompareBranch}
          onRenameBranch={(br) => void doRenameBranch(br)}
          onDeleteBranch={(br) => void doDeleteBranch(br)}
          onDeleteWorktree={(wt) => void doDeleteWorktree(wt)}
          onCleanupMergedWorktrees={(candidates) => void doCleanupMergedWorktrees(candidates)}
          onManageWorktreeSpace={() => openWorktreeSpaceModal(hostId)}
          onFetch={() => void doFetch()}
          onCopyPath={(p) => void copy(p)}
          onClose={() => setBwOpen(false)}
        />
      )}
      {navPicker && (
        <DefinitionPicker
          symbol={navPicker.symbol}
          locations={navPicker.locations}
          coords={navPicker.coords}
          onPick={(loc) => {
            const orig = navPicker.origin;
            const origNavPath = navPicker.originNavPath;
            cancelPendingNav();
            jumpToNavTarget(orig, origNavPath, loc.absPath, loc.line, loc.col, loc.len);
          }}
          onClose={cancelPendingNav}
        />
      )}
      {navPeek && (
        <PeekReferences
          symbol={navPeek.symbol}
          loading={navPeek.loading}
          result={navPeek.result}
          coords={navPeek.coords}
          containerWidth={mainRef.current?.clientWidth ?? 640}
          onJump={(hit) => {
            const orig = navPeek.origin;
            const origNavPath = navPeek.originNavPath;
            cancelPendingNav();
            jumpToNavTarget(orig, origNavPath, hit.absPath, hit.line, hit.col, hit.len);
          }}
          onOpenInSearch={(sym) => {
            cancelPendingNav();
            setGrepQuery({ query: sym, caseSensitive: true, wholeWord: true, regex: false, n: Date.now() });
            pickView('search');
            setTree(true);
          }}
          onClose={cancelPendingNav}
        />
      )}
    </aside>
  );
}
