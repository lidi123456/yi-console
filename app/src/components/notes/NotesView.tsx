// Plan A Hybrid Notes & Requirements Workspace (`yi-notes`):
// Obsidian workbench skeleton × Notion WYSIWYG block canvas × Yi Console AI Copilot.
// Features: collapsible 48px outer Focus Rail, streamlined Folder Tree + 2x2 Quick Access strip,
// search snippet highlights, full folder/note CRUD, multi-tabs with pinning & reopen,
// Back/Forward history stack, clickable breadcrumbs, side-by-side Dual Split View,
// direct Live/Source/Read mode pill, and a single Unified Tabbed Right Dock (AI / Links / Outline / Graph).

import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { useBack } from '../../back';
import { unmapHost } from '../../bots';
import { addContextRefToChat } from '../../contextRefs';
import { clearNotesStatusBar, setNotesStatusBar } from '../../globalStatusBarState';
import { formatErrorDetail, getT, useLang } from '../../i18n';
import { isImeComposing, isMacPlatform, isPrimaryMod } from '../../keyboard';
import {
  effectiveNotesSrc,
  listRemoteDesktopSources,
  notesCall,
  openQuickSwitcher,
  refreshNotesBootstrap,
  useNotesState,
  type NoteBookmark,
  type NoteDetail,
  type NoteDocKind,
  type NoteMeta,
  type NotesListResult,
  type NoteStatus,
  type SearchHit,
  type SearchResponse,
} from '../../notes';
import { errorToast, navigate, openNewSession, toast, useStore } from '../../store';
import { isHostSession, sessionAgentId, type SessionInfo } from '../../types';
import { lsGet, lsSet } from '../../util';
import { Icon } from '../Icon';
import { askChoice, askText, type MenuItem } from '../Overlay';
import { NoteDocumentPane, type NoteDocumentPaneHandle } from './NoteDocumentPane';
import { NoteGraphView } from './NoteGraphView';
import type { HtmlArtifactMode } from './HtmlArtifactView';
import type { NotebookViewMode } from '../notebook/NotebookView';
import type { CanvasViewMode } from '../canvas/CanvasView';
import type { NoteEditorMode, NoteSelectionContext } from './NoteEditor';
import { NoteRightDock } from './NoteRightDock';
import type { NoteJumpRequest } from './noteLinks';
import { splitFrontmatter } from './noteDiff';
import { buildPromoteSessionBody } from './noteCopilotContext';
import {
  buildDefaultHtmlDraftRaw,
  createDraft,
  deriveDraftDefaultSaveTitle,
  deriveDraftTabTitle,
  draftUntitledLabel,
  getDraft,
  getDraftStoreVersion,
  getRememberedDraftPath,
  isDraftNotePath,
  listDraftsForVault,
  removeDraft,
  setRememberedDraftPath,
  stripDraftSaveExtension,
  stripFrontmatterKeys,
  subscribeDrafts,
  updateDraft,
  type NoteDraft,
} from './noteDrafts';
import {
  ancestorFolders,
  buildNoteTree,
  collectTreeFolderPaths,
  groupNotesByTime,
  type NotesNavMode,
  type TimelineDensity,
} from './noteNav';
import { discoverVaultTemplates, expandTemplateVars, type NoteTemplateDef } from './noteTemplates';
import {
  GRAPH_TAB_PATH,
  closeNoteTab,
  closeOtherNoteTabs,
  closeRightNoteTabs,
  emptyHistory,
  isPdfVirtualTab,
  isVirtualNoteTab,
  makePdfTabPath,
  mapPathOnRename,
  openNoteTab,
  parsePdfTabPath,
  pushHistory,
  rewriteHistoryOnRename,
  rewriteTabsOnRename,
  stepHistoryBack,
  stepHistoryForward,
  togglePinNoteTab,
  type NoteDockTab,
  type NoteHistoryStack,
  type NotePaneId,
  type NoteTab,
} from './noteWorkspace';
import { parsePdfFragment } from './pdf/pdfFragment';
import { PdfSandboxView, type PdfNavSignal } from './pdf/PdfSandboxView';
import { NoteHistoryModal, NotesOfflineState, NotesSettingsModal } from './workspace/NoteModals';
import { NoteSidebarPane } from './workspace/NoteSidebarPane';
import { NoteMobileDockBar, NotesKanbanShell, NoteTabsBar } from './workspace/NoteWorkspaceBars';
import { useNoteActions } from './workspace/useNoteActions';
import { usePendingNoteWrites } from './workspace/usePendingNoteWrites';
import {
  openDocumentOverflowMenu,
  openFolderItemContextMenu,
  openNewItemMenu,
  openNoteItemContextMenu,
  openSortFilterMenu,
  openTabItemContextMenu,
  openTemplatesContextMenu,
  openVaultPickerMenu,
} from './workspace/workspaceMenus';
import {
  DOCK_WIDTH_DEFAULT,
  DOCK_WIDTH_MAX,
  DOCK_WIDTH_MIN,
  flattenFolders,
  formatActiveScopeChip,
  LIST_WIDTH_DEFAULT,
  LIST_WIDTH_MAX,
  LIST_WIDTH_MIN,
  readWorkspaceState,
  useIsNarrow,
  useNotesLayoutResize,
  writeWorkspaceState,
  type ScopeFilter,
} from './workspace/workspaceState';

const t = getT('notes');
const tNb = getT('notebook');

export interface NotesViewProps {
  vaultId?: string;
  path?: string;
  src?: string;
  anchor?: string;
}

let lastMobileDetailOpen = false;

export function NotesView({ vaultId: initVaultId, path: initPath, src: initSrc, anchor: initAnchor }: NotesViewProps) {
  const [, lang] = useLang();
  const [anchorSignal, setAnchorSignal] = useState<{ path?: string; anchor?: string; seq: number }>(() => ({
    path: initPath,
    anchor: initAnchor,
    seq: initAnchor ? 1 : 0,
  }));
  const anchorInitMountedRef = useRef(false);
  useEffect(() => {
    if (!anchorInitMountedRef.current) {
      anchorInitMountedRef.current = true;
      return;
    }
    if (!initAnchor) {
      setAnchorSignal({ path: initPath, anchor: undefined, seq: 0 });
      return;
    }
    setAnchorSignal((prev) => ({ path: initPath, anchor: initAnchor, seq: prev.seq + 1 }));
  }, [initPath, initAnchor]);
  const narrow = useIsNarrow();
  const ns = useNotesState((s) => s);
  const hosts = useStore((s) => s.hosts);
  const sessionsByHost = useStore((s) => s.sessions);

  const resolvedSrc = initSrc !== undefined ? initSrc : effectiveNotesSrc();
  const src = resolvedSrc ?? '';
  const bootstrap = ns.bootstrap;
  const sourceReady = Boolean(bootstrap && resolvedSrc !== null);
  const vaults = bootstrap?.vaults ?? [];
  const savedWs = useMemo(() => readWorkspaceState(), []);
  const initialVaultId = initVaultId || savedWs.vaultId || bootstrap?.activeVaultId || 'default';
  const initialVaultKey = `${resolvedSrc ?? ''}::${initialVaultId}`;
  const initialLiveDrafts = useMemo(
    () => (resolvedSrc !== null ? listDraftsForVault(resolvedSrc, initialVaultId) : []),
    [resolvedSrc, initialVaultId],
  );
  const initialRememberedDraft =
    resolvedSrc !== null ? getRememberedDraftPath(resolvedSrc, initialVaultId) : null;
  const initialPrimaryPath =
    initPath ??
    initialRememberedDraft ??
    (resolvedSrc !== null ? savedWs.lastPathByVault?.[initialVaultKey] ?? null : null);
  const initialTabs = useMemo<NoteTab[]>(() => {
    const saved = resolvedSrc !== null ? savedWs.tabsByVault?.[initialVaultKey] ?? [] : [];
    const merged = [...saved];
    if (initialPrimaryPath && !merged.some((tb) => tb.path === initialPrimaryPath)) {
      merged.push({ path: initialPrimaryPath });
    }
    for (const d of initialLiveDrafts) {
      if (!merged.some((tb) => tb.path === d.id)) {
        merged.push({ path: d.id });
      }
    }
    return merged;
  }, [initialPrimaryPath, initialVaultKey, resolvedSrc, savedWs.tabsByVault, initialLiveDrafts]);

  const [hydratedVaultKey, setHydratedVaultKey] = useState<string | null>(
    sourceReady && (Boolean(initVaultId) || !bootstrap?.activeVaultId || vaults.some((v) => v.id === initialVaultId))
      ? `${src}::${initialVaultId}`
      : null,
  );
  // Only auto-open the first note on cold start for a vault with no persisted tab history yet;
  // once the user closes the last tab (or hydrated an empty tab list), keep the workspace cleanly empty.
  const suppressAutoSelectRef = useRef<boolean>(
    Boolean(initPath) || (resolvedSrc !== null && savedWs.tabsByVault?.[initialVaultKey] !== undefined),
  );

  const [vaultId, setVaultId] = useState<string>(initialVaultId);
  const [scope, setScope] = useState<ScopeFilter>(savedWs.scope ?? { kind: 'all' });
  const [displayMode, setDisplayMode] = useState<'notes' | 'kanban'>(
    () => lsGet('notes-view-mode', 'notes') as 'notes' | 'kanban',
  );
  const [editorMode, setEditorMode] = useState<NoteEditorMode>(
    () => lsGet('notes-ed-mode', 'live') as NoteEditorMode,
  );
  const [htmlMode, setHtmlMode] = useState<HtmlArtifactMode>(
    () => lsGet('notes-html-mode', 'preview') as HtmlArtifactMode,
  );
  const [notebookMode, setNotebookMode] = useState<NotebookViewMode>('notebook');
  const [canvasMode, setCanvasMode] = useState<CanvasViewMode>('canvas');
  const [sort, setSort] = useState<'updated' | 'created' | 'title'>(savedWs.sort ?? 'updated');
  const [navMode, setNavMode] = useState<NotesNavMode>(savedWs.navMode ?? 'tree');
  const [timelineDensity, setTimelineDensity] = useState<TimelineDensity>(savedWs.timelineDensity ?? 'card');
  const [expandedFolders, setExpandedFolders] = useState<string[]>(savedWs.expandedFolders ?? []);
  const didSeedExpandedRef = useRef<boolean>(savedWs.expandedFolders !== undefined);
  const [pinnedOpen, setPinnedOpen] = useState<boolean>(savedWs.pinnedOpen ?? true);
  const [tagsOpen, setTagsOpen] = useState<boolean>(savedWs.tagsOpen ?? true);
  const [query, setQuery] = useState('');

  const [listSnapshot, setListSnapshot] = useState<{
    data: NotesListResult;
    src: string;
    vaultId: string;
    scopeKind: ScopeFilter['kind'];
  } | null>(null);
  const [vaultIndex, setVaultIndex] = useState<{
    notes: NoteMeta[];
    src: string;
    vaultId: string;
    gen: number;
  } | null>(null);
  const listReqSeqRef = useRef(0);
  const vaultIndexReqSeqRef = useRef(0);
  const indexGenRef = useRef(0);
  const lastLocalMutationGenRef = useRef(0);
  const [searchHits, setSearchHits] = useState<SearchHit[] | null>(null);
  const [searchTotalNotes, setSearchTotalNotes] = useState(0);
  const [searchTotalMatches, setSearchTotalMatches] = useState(0);
  const [searchErrorRaw, setSearchErrorRaw] = useState<{
    message?: string;
    detail?: SearchResponse['errorDetail'];
  } | null>(null);
  const [searchCaseSensitive, setSearchCaseSensitive] = useState(false);
  const [searchRegexMode, setSearchRegexMode] = useState(false);
  const searchReqSeqRef = useRef(0);
  const searchError = searchErrorRaw
    ? formatErrorDetail(searchErrorRaw.detail, searchErrorRaw.message ?? '') || null
    : null;

  const listData =
    listSnapshot && listSnapshot.src === src && listSnapshot.vaultId === vaultId ? listSnapshot.data : null;
  const vaultAllNotes = useMemo(
    () => (vaultIndex && vaultIndex.src === src && vaultIndex.vaultId === vaultId ? vaultIndex.notes : listData?.notes ?? []),
    [vaultIndex, src, vaultId, listData?.notes],
  );

  // Multi-tab, split-pane, and per-pane Back/Forward history state
  const [tabs, setTabs] = useState<NoteTab[]>(initialTabs);
  const [closedTabs, setClosedTabs] = useState<string[]>([]);
  const [primaryPath, setPrimaryPath] = useState<string | null>(initialPrimaryPath);
  const [secondaryPath, setSecondaryPath] = useState<string | null>(
    resolvedSrc !== null ? savedWs.secondaryPathByVault?.[initialVaultKey] ?? null : null,
  );
  const [splitOpen, setSplitOpen] = useState<boolean>(savedWs.splitOpen ?? false);
  const [splitRatio, setSplitRatio] = useState<number>(savedWs.splitRatio ?? 0.5);
  const [activePane, setActivePane] = useState<NotePaneId>('primary');
  const [primaryHistory, setPrimaryHistory] = useState<NoteHistoryStack>(emptyHistory);
  const [secondaryHistory, setSecondaryHistory] = useState<NoteHistoryStack>(emptyHistory);

  // Loaded details reported by each pane so Right Dock & modals always reflect the focused note
  const [primaryDetail, setPrimaryDetail] = useState<NoteDetail | null>(null);
  const [secondaryDetail, setSecondaryDetail] = useState<NoteDetail | null>(null);
  const [focusTitleSignal, setFocusTitleSignal] = useState<{ path: string; seq: number } | null>(null);
  const [primaryPendingJump, setPrimaryPendingJump] = useState<{ path: string; req: NoteJumpRequest } | null>(null);
  const [secondaryPendingJump, setSecondaryPendingJump] = useState<{ path: string; req: NoteJumpRequest } | null>(null);
  const [primaryPdfNav, setPrimaryPdfNav] = useState<{ path: string; nav: PdfNavSignal; fragment?: string } | null>(
    null,
  );
  const [secondaryPdfNav, setSecondaryPdfNav] = useState<{ path: string; nav: PdfNavSignal; fragment?: string } | null>(
    null,
  );
  const jumpSeqRef = useRef(0);

  // Reactive in-memory unsaved drafts for the active (src, vaultId)
  const draftStoreRev = useSyncExternalStore(subscribeDrafts, getDraftStoreVersion, getDraftStoreVersion);
  const vaultDrafts = useMemo(() => listDraftsForVault(src, vaultId), [src, vaultId, draftStoreRev]);
  const draftById = useMemo(() => new Map(vaultDrafts.map((d) => [d.id, d])), [vaultDrafts]);
  const [savingDraftIds, setSavingDraftIds] = useState<string[]>([]);
  const savingDraftRef = useRef<Set<string>>(new Set());

  // Layout state: independent left Explorer + unified Right Dock
  const [listCollapsed, setListCollapsed] = useState<boolean>(savedWs.listCollapsed ?? false);
  const [dockOpen, setDockOpen] = useState<boolean>(savedWs.dockOpen ?? false);
  const [dockTab, setDockTab] = useState<NoteDockTab>(savedWs.dockTab ?? 'ai');
  const [wideCanvas, setWideCanvas] = useState<boolean>(savedWs.wideCanvas ?? false);
  const [listWidth, setListWidth] = useState<number>(savedWs.listWidth ?? LIST_WIDTH_DEFAULT);
  const [dockWidth, setDockWidth] = useState<number>(savedWs.dockWidth ?? DOCK_WIDTH_DEFAULT);
  const [mobileDetailOpen, setMobileDetailOpen] = useState<boolean>(
    Boolean(initPath) || (lastMobileDetailOpen && Boolean(initialPrimaryPath)),
  );

  // Modals & AI state
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [aiSelection, setAiSelection] = useState<NoteSelectionContext | null>(null);
  const [bookmarks, setBookmarks] = useState<NoteBookmark[]>([]);
  const bookmarksReqSeqRef = useRef(0);

  const splitRef = useRef<HTMLDivElement>(null);
  const panesRowRef = useRef<HTMLDivElement>(null);
  const nlScrollRef = useRef<HTMLDivElement>(null);
  const primaryPaneRef = useRef<NoteDocumentPaneHandle>(null);
  const secondaryPaneRef = useRef<NoteDocumentPaneHandle>(null);

  const effectiveSplit = splitOpen && !narrow;
  const activeDetail =
    effectiveSplit && activePane === 'secondary'
      ? isVirtualNoteTab(secondaryPath)
        ? null
        : secondaryDetail ?? primaryDetail
      : isVirtualNoteTab(primaryPath)
        ? null
        : primaryDetail;
  const activePath = effectiveSplit && activePane === 'secondary' ? secondaryPath ?? primaryPath : primaryPath;

  const activePaneRef = () => (effectiveSplit && activePane === 'secondary' ? secondaryPaneRef : primaryPaneRef);

  const { draggingPane, startPaneResize, startSplitRatioResize } = useNotesLayoutResize({
    narrow,
    suspended: displayMode === 'kanban',
    splitRef,
    panesRowRef,
    listCollapsed,
    listWidth,
    splitOpen: effectiveSplit,
    dockOpen,
    hasActiveDetail: Boolean(activeDetail),
    dockWidth,
    setSplitRatio,
  });

  // Initial bootstrap
  useEffect(() => {
    void refreshNotesBootstrap(initSrc);
  }, [initSrc]);

  // Restore remembered tabs, paths, and any surviving in-memory drafts when switching vaults or after bootstrap resolves
  const hydrateVaultState = useCallback(
    (nextVid: string, explicitPath?: string) => {
      const vk = `${src}::${nextVid}`;
      lastLocalMutationGenRef.current = ++indexGenRef.current;
      const ws = readWorkspaceState();
      suppressAutoSelectRef.current = Boolean(explicitPath) || ws.tabsByVault?.[vk] !== undefined;
      const liveDrafts = listDraftsForVault(src, nextVid);
      const rememberedDraft = explicitPath ? null : getRememberedDraftPath(src, nextVid);
      const remembered = explicitPath ?? rememberedDraft ?? ws.lastPathByVault?.[vk] ?? null;
      const savedTabs = ws.tabsByVault?.[vk] ?? [];
      const nextTabs = [...savedTabs];
      if (remembered && !nextTabs.some((tb) => tb.path === remembered)) {
        nextTabs.push({ path: remembered });
      }
      for (const d of liveDrafts) {
        if (!nextTabs.some((tb) => tb.path === d.id)) {
          nextTabs.push({ path: d.id });
        }
      }
      setHydratedVaultKey(vk);
      setVaultId(nextVid);
      setPrimaryPath(remembered);
      setSecondaryPath(ws.secondaryPathByVault?.[vk] ?? null);
      setTabs(nextTabs);
      setPrimaryHistory(emptyHistory());
      setSecondaryHistory(emptyHistory());
      setPrimaryPdfNav(null);
      setSecondaryPdfNav(null);
      if (!remembered) setMobileDetailOpen(false);
    },
    [src],
  );

  useEffect(() => {
    if (!sourceReady) return;
    if (initVaultId) {
      const vk = `${src}::${initVaultId}`;
      if (vaultId !== initVaultId || hydratedVaultKey !== vk) {
        hydrateVaultState(initVaultId, initPath);
      }
      return;
    }
    if (bootstrap?.activeVaultId && !vaults.some((v) => v.id === vaultId)) {
      hydrateVaultState(bootstrap.activeVaultId, initPath);
      return;
    }
    const vk = `${src}::${vaultId}`;
    if (hydratedVaultKey !== vk) {
      hydrateVaultState(vaultId, initPath);
    }
  }, [sourceReady, src, initVaultId, initPath, bootstrap?.activeVaultId, vaults, vaultId, hydratedVaultKey, hydrateVaultState]);

  useEffect(() => {
    if (initPath) {
      setPrimaryPath(initPath);
      setTabs((cur) => openNoteTab(cur, initPath, { inNewTab: true }));
      setMobileDetailOpen(true);
      if (isPdfVirtualTab(initPath) && anchorSignal.anchor) {
        const parsed = parsePdfFragment(anchorSignal.anchor);
        setPrimaryPdfNav({
          path: initPath,
          fragment: anchorSignal.anchor,
          nav: {
            page: parsed.page,
            selection: parsed.selection,
            rect: parsed.rect,
            search: parsed.search,
            seq: ++jumpSeqRef.current,
          },
        });
      }
    }
  }, [initPath, anchorSignal.anchor, anchorSignal.seq]);

  useEffect(() => {
    lastMobileDetailOpen = mobileDetailOpen;
  }, [mobileDetailOpen]);

  // Remember active unsaved draft in module memory so Notes <-> Chat switches return directly to it
  useEffect(() => {
    if (!sourceReady) return;
    const vk = `${src}::${vaultId}`;
    if (hydratedVaultKey !== vk) return;
    setRememberedDraftPath(src, vaultId, isDraftNotePath(primaryPath) ? primaryPath : null);
  }, [sourceReady, src, vaultId, hydratedVaultKey, primaryPath]);

  // Persist workspace state across view switches and restarts (never persist ephemeral __draft__: paths)
  useEffect(() => {
    if (!sourceReady) return;
    const vk = `${src}::${vaultId}`;
    const canPersist = hydratedVaultKey === vk;
    writeWorkspaceState((cur) => {
      const nextLast = { ...(cur.lastPathByVault ?? {}) };
      const nextSec = { ...(cur.secondaryPathByVault ?? {}) };
      const nextTabs = { ...(cur.tabsByVault ?? {}) };
      if (canPersist) {
        const isPersistable = (p: string | null | undefined) =>
          Boolean(p && !isDraftNotePath(p) && !isVirtualNoteTab(p));
        const savedTabsForPersist = tabs.filter((tb) => isPersistable(tb.path));
        if (isPersistable(primaryPath)) nextLast[vk] = primaryPath!;
        else if (!primaryPath || !savedTabsForPersist.some((tb) => tb.path === nextLast[vk])) delete nextLast[vk];
        if (isPersistable(secondaryPath)) nextSec[vk] = secondaryPath!;
        else if (!secondaryPath || !savedTabsForPersist.some((tb) => tb.path === nextSec[vk])) delete nextSec[vk];
        if (savedTabsForPersist.length > 0 || suppressAutoSelectRef.current) {
          nextTabs[vk] = savedTabsForPersist;
        }
      }
      return {
        ...cur,
        vaultId: canPersist ? vaultId : cur.vaultId,
        scope,
        sort,
        navMode,
        timelineDensity,
        expandedFolders,
        pinnedOpen,
        tagsOpen,
        listCollapsed,
        dockOpen,
        dockTab,
        dockWidth,
        wideCanvas,
        listWidth,
        splitOpen,
        splitRatio,
        lastPathByVault: nextLast,
        secondaryPathByVault: nextSec,
        tabsByVault: nextTabs,
      };
    });
  }, [
    sourceReady,
    src,
    vaultId,
    hydratedVaultKey,
    primaryPath,
    secondaryPath,
    tabs,
    scope,
    sort,
    navMode,
    timelineDensity,
    expandedFolders,
    pinnedOpen,
    tagsOpen,
    listCollapsed,
    dockOpen,
    dockTab,
    dockWidth,
    wideCanvas,
    listWidth,
    splitOpen,
    splitRatio,
  ]);

  // Auto-expand ancestor folders whenever active note changes
  useEffect(() => {
    if (!activePath || isDraftNotePath(activePath) || isVirtualNoteTab(activePath)) return;
    const ancs = ancestorFolders(activePath);
    if (ancs.length === 0) return;
    setExpandedFolders((cur) => {
      const missing = ancs.filter((a) => !cur.includes(a));
      return missing.length > 0 ? [...cur, ...missing] : cur;
    });
  }, [activePath]);

  useEffect(() => {
    if (didSeedExpandedRef.current || !listData || listData.folders.length === 0) return;
    didSeedExpandedRef.current = true;
    const seed = listData.folders.slice(0, 3).map((f) => f.path);
    setExpandedFolders((cur) => Array.from(new Set([...cur, ...seed])));
  }, [listData]);

  const srcRef = useRef<string>(src);
  srcRef.current = src;
  const vaultIdRef = useRef<string>(vaultId);
  vaultIdRef.current = vaultId;
  const primaryPathRef = useRef<string | null>(primaryPath);
  primaryPathRef.current = primaryPath;
  const secondaryPathRef = useRef<string | null>(secondaryPath);
  secondaryPathRef.current = secondaryPath;
  const tabsRef = useRef<NoteTab[]>(tabs);
  tabsRef.current = tabs;
  const closedTabsRef = useRef<string[]>(closedTabs);
  closedTabsRef.current = closedTabs;

  const registerLocalNote = useCallback(
    (meta: NoteMeta) => {
      const gen = ++indexGenRef.current;
      lastLocalMutationGenRef.current = gen;
      setVaultIndex((cur) => {
        if (!cur || cur.src !== src || cur.vaultId !== vaultId) return cur;
        const filtered = cur.notes.filter((n) => n.path !== meta.path);
        return { ...cur, notes: [meta, ...filtered], gen };
      });
    },
    [src, vaultId],
  );

  // Fetch filtered note list for active vault (sequence-guarded against stale out-of-order responses)
  const loadList = useCallback(
    async (refresh = false) => {
      if (!bootstrap) return;
      const reqSeq = ++listReqSeqRef.current;
      const gen = ++indexGenRef.current;
      const reqSrc = src;
      const reqVaultId = vaultId;
      const reqScopeKind = scope.kind;
      const args: Record<string, unknown> = { vaultId: reqVaultId, sort, refresh };
      if (scope.kind === 'folder') args.folder = scope.folder;
      if (scope.kind === 'project') args.project = scope.project;
      if (scope.kind === 'tag') args.tag = scope.tag;
      if (scope.kind === 'pinned') args.pinnedOnly = true;
      if (scope.kind === 'todos') args.todosOnly = true;
      if (scope.kind === 'inbox') args.inboxOnly = true;
      if (scope.kind === 'trash') args.trash = true;
      try {
        const res = await notesCall<NotesListResult>('notes.list', args, reqSrc);
        if (reqSeq !== listReqSeqRef.current) return;
        setListSnapshot({ data: res, src: reqSrc, vaultId: reqVaultId, scopeKind: reqScopeKind });
        if (reqScopeKind === 'all') {
          setVaultIndex({ notes: res.notes, src: reqSrc, vaultId: reqVaultId, gen });
        }
      } catch (e) {
        if (reqSeq === listReqSeqRef.current) errorToast(e);
      }
    },
    [bootstrap, vaultId, scope, sort, src],
  );

  useEffect(() => {
    void loadList(false);
  }, [loadList, ns.version]);

  // Load vault bookmarks (one-time read-only .obsidian/bookmarks.json import handled on backend)
  const loadBookmarks = useCallback(async () => {
    if (!bootstrap) return;
    const reqSeq = ++bookmarksReqSeqRef.current;
    try {
      const res = await notesCall<{ bookmarks: NoteBookmark[] }>(
        'notes.bookmarks.list',
        { vaultId },
        src,
      );
      if (reqSeq !== bookmarksReqSeqRef.current) return;
      setBookmarks(res.bookmarks ?? []);
    } catch {
      if (reqSeq === bookmarksReqSeqRef.current) setBookmarks([]);
    }
  }, [bootstrap, vaultId, src]);

  useEffect(() => {
    void loadBookmarks();
  }, [loadBookmarks, ns.version]);

  const isPathBookmarked = useCallback(
    (relPath: string | null | undefined) =>
      Boolean(relPath && bookmarks.some((b) => b.kind === 'file' && b.path === relPath)),
    [bookmarks],
  );

  const handleToggleBookmarkNote = useCallback(
    async (meta: { path: string; title: string }) => {
      if (isDraftNotePath(meta.path)) return;
      const existing = bookmarks.find((b) => b.kind === 'file' && b.path === meta.path);
      try {
        if (existing) {
          await notesCall('notes.bookmarks.remove', { vaultId, id: existing.id }, src);
          toast(t('bookmarkRemoved'));
        } else {
          await notesCall(
            'notes.bookmarks.add',
            { vaultId, kind: 'file', path: meta.path, title: meta.title },
            src,
          );
          toast(t('bookmarkAdded'));
        }
        await loadBookmarks();
      } catch (e) {
        errorToast(e);
      }
    },
    [bookmarks, vaultId, src, loadBookmarks],
  );

  const handleBookmarkHeading = useCallback(
    async (headingText: string) => {
      if (!activeDetail || isDraftNotePath(activeDetail.meta.path)) return;
      const subpath = `#${headingText}`;
      const existing = bookmarks.find(
        (b) => b.kind === 'heading' && b.path === activeDetail.meta.path && b.subpath === subpath,
      );
      try {
        if (existing) {
          await notesCall('notes.bookmarks.remove', { vaultId, id: existing.id }, src);
          toast(t('bookmarkRemoved'));
        } else {
          await notesCall(
            'notes.bookmarks.add',
            {
              vaultId,
              kind: 'heading',
              path: activeDetail.meta.path,
              subpath,
              title: `${activeDetail.meta.title} › ${headingText}`,
            },
            src,
          );
          toast(t('bookmarkAdded'));
        }
        await loadBookmarks();
      } catch (e) {
        errorToast(e);
      }
    },
    [activeDetail, bookmarks, vaultId, src, loadBookmarks],
  );

  const handleAddBookmarkGroup = useCallback(async () => {
    const title = (await askText({ title: t('bookmarkNewGroup'), placeholder: t('bookmarkGroupPlaceholder') }))?.trim();
    if (!title) return;
    try {
      await notesCall('notes.bookmarks.add', { vaultId, kind: 'group', title }, src);
      await loadBookmarks();
    } catch (e) {
      errorToast(e);
    }
  }, [vaultId, src, loadBookmarks]);

  const handleRenameBookmark = useCallback(
    async (bm: NoteBookmark) => {
      const next = (await askText({ title: t('bookmarkRename'), value: bm.title }))?.trim();
      if (!next || next === bm.title) return;
      try {
        await notesCall('notes.bookmarks.update', { vaultId, id: bm.id, title: next }, src);
        await loadBookmarks();
      } catch (e) {
        errorToast(e);
      }
    },
    [vaultId, src, loadBookmarks],
  );

  const handleRemoveBookmark = useCallback(
    async (bm: NoteBookmark) => {
      try {
        await notesCall('notes.bookmarks.remove', { vaultId, id: bm.id }, src);
        await loadBookmarks();
      } catch (e) {
        errorToast(e);
      }
    },
    [vaultId, src, loadBookmarks],
  );

  const handleMoveBookmark = useCallback(
    async (bm: NoteBookmark, delta: -1 | 1) => {
      const siblings = bookmarks.filter((x) => (x.parentId ?? '') === (bm.parentId ?? ''));
      const idx = siblings.findIndex((x) => x.id === bm.id);
      const nextIdx = idx + delta;
      if (idx < 0 || nextIdx < 0 || nextIdx >= siblings.length) return;
      const reordered = [...siblings];
      const [moved] = reordered.splice(idx, 1);
      reordered.splice(nextIdx, 0, moved);
      try {
        await notesCall(
          'notes.bookmarks.reorder',
          { vaultId, parentId: bm.parentId ?? null, orderedIds: reordered.map((x) => x.id) },
          src,
        );
        await loadBookmarks();
      } catch (e) {
        errorToast(e);
      }
    },
    [bookmarks, vaultId, src, loadBookmarks],
  );

  const handleReimportObsidianBookmarks = useCallback(async () => {
    try {
      const res = await notesCall<{ imported: number }>('notes.bookmarks.reimportObsidian', { vaultId }, src);
      toast(t('bookmarkReimported', { count: res.imported ?? 0 }));
      await loadBookmarks();
    } catch (e) {
      errorToast(e);
    }
  }, [vaultId, src, loadBookmarks]);

  // Keep an unfiltered vault-wide index hydrated when viewing a filtered scope (for templates, wikilinks, and tab titles)
  useEffect(() => {
    if (!bootstrap || scope.kind === 'all') return;
    const reqSeq = ++vaultIndexReqSeqRef.current;
    const gen = ++indexGenRef.current;
    const reqSrc = src;
    const reqVaultId = vaultId;
    void notesCall<NotesListResult>('notes.list', { vaultId: reqVaultId, sort: 'updated' }, reqSrc)
      .then((res) => {
        if (reqSeq !== vaultIndexReqSeqRef.current) return;
        setVaultIndex({ notes: res.notes, src: reqSrc, vaultId: reqVaultId, gen });
      })
      .catch(() => {});
  }, [bootstrap, vaultId, src, scope.kind, ns.version]);

  // Debounced full-text FTS5 + structural search preserving line-level matches & error hints
  useEffect(() => {
    const q = query.trim();
    if (!q) {
      searchReqSeqRef.current += 1;
      setSearchHits(null);
      setSearchTotalNotes(0);
      setSearchTotalMatches(0);
      setSearchErrorRaw(null);
      return;
    }
    let alive = true;
    const reqSeq = ++searchReqSeqRef.current;
    const timer = window.setTimeout(async () => {
      try {
        const res = await notesCall<SearchResponse>(
          'notes.search',
          {
            vaultId,
            query: q,
            caseSensitive: searchCaseSensitive,
            regex: searchRegexMode,
            limit: 60,
          },
          src,
        );
        if (!alive || reqSeq !== searchReqSeqRef.current) return;
        const hits = res.hits ?? [];
        setSearchHits(hits);
        setSearchTotalNotes(res.totalNotes ?? hits.length);
        setSearchTotalMatches(res.totalMatches ?? 0);
        setSearchErrorRaw(
          res.errorDetail || res.error ? { detail: res.errorDetail, message: res.error } : null,
        );
      } catch {
        if (!alive || reqSeq !== searchReqSeqRef.current) return;
        setSearchHits([]);
        setSearchTotalNotes(0);
        setSearchTotalMatches(0);
        setSearchErrorRaw(null);
      }
    }, 140);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [query, searchCaseSensitive, searchRegexMode, vaultId, src, ns.version]);

  const handleBookmarkSearch = useCallback(
    async (q: string) => {
      const clean = q.trim();
      if (!clean) return;
      const existing = bookmarks.find((b) => b.kind === 'search' && b.query?.trim() === clean);
      try {
        if (existing) {
          await notesCall('notes.bookmarks.remove', { vaultId, id: existing.id }, src);
          toast(t('bookmarkRemoved'));
        } else {
          await notesCall(
            'notes.bookmarks.add',
            { vaultId, kind: 'search', query: clean, title: clean },
            src,
          );
          toast(t('bookmarkAdded'));
        }
        await loadBookmarks();
      } catch (e) {
        errorToast(e);
      }
    },
    [bookmarks, vaultId, src, loadBookmarks],
  );

  const visibleNotes = useMemo(
    () => (searchHits ? searchHits.map((h) => h.meta) : listData?.notes ?? []),
    [searchHits, listData?.notes],
  );

  // Auto-select first note ONLY once on initial cold start for a brand-new vault without saved tab history
  useEffect(() => {
    if (!sourceReady || hydratedVaultKey !== `${src}::${vaultId}`) return;
    if (suppressAutoSelectRef.current) return;
    if (!primaryPath && visibleNotes.length > 0 && !narrow) {
      suppressAutoSelectRef.current = true;
      const first = visibleNotes[0].path;
      setPrimaryPath(first);
      setTabs((cur) => openNoteTab(cur, first, { inNewTab: true }));
    }
  }, [sourceReady, hydratedVaultKey, src, vaultId, visibleNotes, primaryPath, narrow]);

  // Clear stale pane details whenever a pane switches to a virtual tab (e.g. `__graph__`)
  useEffect(() => {
    if (isVirtualNoteTab(primaryPath)) setPrimaryDetail(null);
  }, [primaryPath]);
  useEffect(() => {
    if (isVirtualNoteTab(secondaryPath)) setSecondaryDetail(null);
  }, [secondaryPath]);

  // Prune stale tab paths only when a fresh full-vault index arrives for the active (src, vaultId)
  // after the last local create/rename/vault-switch mutation. Keep live in-memory drafts and virtual tabs (`__graph__`).
  useEffect(() => {
    if (!vaultIndex || vaultIndex.src !== src || vaultIndex.vaultId !== vaultId) return;
    if (vaultIndex.gen <= lastLocalMutationGenRef.current) return;
    const valid = new Set(vaultIndex.notes.map((n) => n.path));
    const isAlive = (p: string) =>
      isVirtualNoteTab(p) ? true : isDraftNotePath(p) ? Boolean(getDraft(p)) : valid.has(p);
    const survivingTabs = tabsRef.current.filter((tb) => isAlive(tb.path));
    if (survivingTabs.length !== tabsRef.current.length) {
      setTabs(survivingTabs);
    }
    const curPrimary = primaryPathRef.current;
    if (curPrimary && !isAlive(curPrimary)) {
      const nextPrimary = survivingTabs[0]?.path ?? null;
      if (!nextPrimary) {
        suppressAutoSelectRef.current = true;
        setMobileDetailOpen(false);
      }
      setPrimaryPath(nextPrimary);
    }
    const curSecondary = secondaryPathRef.current;
    if (curSecondary && !isAlive(curSecondary)) {
      setSecondaryPath(null);
      setSplitOpen(false);
    }
  }, [vaultIndex, src, vaultId]);

  // Open a note into the target pane (primary by default, or active split pane), opening a new tab unless already open
  const openNote = useCallback(
    (
      path: string,
      opts?: {
        newTab?: boolean;
        pane?: NotePaneId;
        skipHistory?: boolean;
        inSplit?: boolean;
        jumpLine?: number;
        jumpHeading?: string;
        jumpBlockId?: string;
        pdfFragment?: string;
      },
    ) => {
      if (displayMode === 'kanban') {
        setDisplayMode('notes');
        lsSet('notes-view-mode', 'notes');
      }
      suppressAutoSelectRef.current = true;
      setAiSelection(null);
      setMobileDetailOpen(true);

      const isPdfTarget = isPdfVirtualTab(path);
      const hasExplicitPdfNav = opts?.pdfFragment !== undefined || typeof opts?.jumpLine === 'number';
      const pdfNavPayload: { path: string; nav: PdfNavSignal; fragment?: string } | null =
        isPdfTarget && hasExplicitPdfNav
          ? (() => {
              const parsed = parsePdfFragment(opts?.pdfFragment);
              const page = parsed.hasExplicitPage ? parsed.page : Math.max(1, opts?.jumpLine ?? 1);
              const frag = opts?.pdfFragment?.trim() || (page > 1 ? `page=${page}` : undefined);
              return {
                path,
                fragment: frag,
                nav: {
                  page,
                  selection: parsed.selection,
                  rect: parsed.rect,
                  search: parsed.search,
                  seq: ++jumpSeqRef.current,
                },
              };
            })()
          : null;

      const hasJump =
        !isPdfTarget &&
        (typeof opts?.jumpLine === 'number' || Boolean(opts?.jumpHeading) || Boolean(opts?.jumpBlockId));
      const jumpReq: NoteJumpRequest | null = hasJump
        ? {
            line: opts?.jumpLine,
            heading: opts?.jumpHeading,
            blockId: opts?.jumpBlockId,
            seq: ++jumpSeqRef.current,
          }
        : null;

      if (opts?.inSplit && !narrow) {
        setSplitOpen(true);
        if (!opts.skipHistory) setSecondaryHistory((h) => pushHistory(h, secondaryPath, path));
        setSecondaryPath(path);
        setActivePane('secondary');
        setTabs((cur) => openNoteTab(cur, path, { inNewTab: true }));
        if (pdfNavPayload) setSecondaryPdfNav(pdfNavPayload);
        if (jumpReq) setSecondaryPendingJump({ path, req: jumpReq });
        return;
      }

      const targetPane: NotePaneId = opts?.pane ?? (effectiveSplit ? activePane : 'primary');
      if (opts?.pane && effectiveSplit) {
        setActivePane(targetPane);
      }
      if (targetPane === 'secondary' && effectiveSplit) {
        if (!opts?.skipHistory) setSecondaryHistory((h) => pushHistory(h, secondaryPath, path));
        setSecondaryPath(path);
        setTabs((cur) => openNoteTab(cur, path, { inNewTab: true }));
        if (pdfNavPayload) setSecondaryPdfNav(pdfNavPayload);
        if (jumpReq) {
          if (secondaryPath === path) secondaryPaneRef.current?.jumpTo(jumpReq);
          else setSecondaryPendingJump({ path, req: jumpReq });
        }
      } else {
        if (!opts?.skipHistory) setPrimaryHistory((h) => pushHistory(h, primaryPath, path));
        setPrimaryPath(path);
        setTabs((cur) => openNoteTab(cur, path, { inNewTab: true }));
        if (pdfNavPayload) setPrimaryPdfNav(pdfNavPayload);
        if (jumpReq) {
          if (primaryPath === path) primaryPaneRef.current?.jumpTo(jumpReq);
          else setPrimaryPendingJump({ path, req: jumpReq });
        }
      }
    },
    [displayMode, narrow, effectiveSplit, activePane, primaryPath, secondaryPath],
  );

  // Folder expand & path propagation helpers (declared before draft save/close handlers)
  const expandFolderPath = useCallback((folderPath: string) => {
    const clean = folderPath.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
    if (!clean) return;
    const toOpen = [...ancestorFolders(`${clean}/_`), clean];
    setExpandedFolders((cur) => {
      const missing = toOpen.filter((p) => !cur.includes(p));
      return missing.length > 0 ? [...cur, ...missing] : cur;
    });
  }, []);

  const propagatePathRename = useCallback(
    (fromPath: string, toPath: string, isFolder: boolean, nextMeta?: NoteMeta) => {
      const gen = ++indexGenRef.current;
      lastLocalMutationGenRef.current = gen;
      if (fromPath !== toPath) {
        setTabs((cur) => rewriteTabsOnRename(cur, fromPath, toPath, isFolder));
        setPrimaryPath((cur) => (cur ? mapPathOnRename(cur, fromPath, toPath, isFolder) : cur));
        setSecondaryPath((cur) => (cur ? mapPathOnRename(cur, fromPath, toPath, isFolder) : cur));
        setPrimaryHistory((cur) => rewriteHistoryOnRename(cur, fromPath, toPath, isFolder));
        setSecondaryHistory((cur) => rewriteHistoryOnRename(cur, fromPath, toPath, isFolder));
      }
      setVaultIndex((cur) => {
        if (!cur || cur.src !== src || cur.vaultId !== vaultId) return cur;
        return {
          ...cur,
          gen,
          notes: cur.notes.map((n) => {
            if (!isFolder && nextMeta && n.path === fromPath) {
              return nextMeta;
            }
            const nextPath = mapPathOnRename(n.path, fromPath, toPath, isFolder);
            if (nextPath === n.path) return n;
            const slash = nextPath.lastIndexOf('/');
            return {
              ...n,
              path: nextPath,
              folder: slash >= 0 ? nextPath.slice(0, slash) : '',
            };
          }),
        };
      });
      if (isFolder) {
        setExpandedFolders((cur) =>
          cur.map((f) => {
            if (f === fromPath) return toPath;
            const prefix = `${fromPath}/`;
            return f.startsWith(prefix) ? `${toPath}/${f.slice(prefix.length)}` : f;
          }),
        );
        // Keep open drafts pointing at the renamed folder in sync
        for (const d of listDraftsForVault(src, vaultId)) {
          if (d.folder === fromPath) {
            updateDraft(d.id, (cur) => ({ ...cur, folder: toPath }));
          } else if (d.folder.startsWith(`${fromPath}/`)) {
            const nextFolder = `${toPath}/${d.folder.slice(fromPath.length + 1)}`;
            updateDraft(d.id, (cur) => ({ ...cur, folder: nextFolder }));
          }
        }
      }
    },
    [src, vaultId],
  );

  const removeTabImmediately = useCallback((targetPath: string) => {
    const res = closeNoteTab(tabsRef.current, primaryPathRef.current, targetPath, closedTabsRef.current);
    if (!res.activePath) {
      suppressAutoSelectRef.current = true;
      setMobileDetailOpen(false);
    }
    setTabs(res.tabs);
    setClosedTabs(res.closedStack);
    setPrimaryPath(res.activePath);
    if (isDraftNotePath(targetPath)) {
      setPrimaryHistory((h) => ({
        back: h.back.filter((p) => p !== targetPath),
        forward: h.forward.filter((p) => p !== targetPath),
      }));
      setSecondaryHistory((h) => ({
        back: h.back.filter((p) => p !== targetPath),
        forward: h.forward.filter((p) => p !== targetPath),
      }));
    }
    if (secondaryPathRef.current === targetPath) {
      const alt = res.tabs.find((tb) => tb.path !== res.activePath)?.path ?? null;
      if (alt) setSecondaryPath(alt);
      else {
        setSecondaryPath(null);
        setSplitOpen(false);
        setActivePane('primary');
      }
    }
  }, []);

  const draftPrefixFor = useCallback(
    (docKind: NoteDocKind | undefined) =>
      draftUntitledLabel(docKind, {
        markdown: t('draftUntitledPrefix'),
        notebook: t('newNotebookTitle'),
        html: t('newHtmlTitle'),
        canvas: t('newCanvasTitle'),
      }),
    [],
  );

  const handleSaveDraft = useCallback(
    async (draftId: string, opts?: { closeAfterSave?: boolean }): Promise<string | null> => {
      if (savingDraftRef.current.has(draftId) || !getDraft(draftId)) return null;

      // Acquire re-entrancy lock synchronously BEFORE any await (flush/askText) so rapid double-clicks
      // or repeated Ctrl+S cannot create duplicate files or clobber the global dialog.
      savingDraftRef.current.add(draftId);
      setSavingDraftIds(Array.from(savingDraftRef.current));
      try {
        await Promise.all([
          primaryPaneRef.current?.flushPendingSaveAsync(),
          secondaryPaneRef.current?.flushPendingSaveAsync(),
        ]);
        const draft = getDraft(draftId);
        if (!draft) return null;

        let title = stripDraftSaveExtension(draft.title.replace(/\r?\n/g, ' '), draft.docKind) || draft.title.replace(/\r?\n/g, ' ').trim();
        let folderOverride: string | null = null;
        if (!title) {
          const suggested = deriveDraftDefaultSaveTitle(draft, draftPrefixFor(draft.docKind));
          const folderLabel = draft.folder || t('vaultRoot');
          const entered = (
            await askText({
              title: t('draftSaveTitlePrompt'),
              label: t('draftSaveTitleLabel', { folder: folderLabel }),
              value: suggested,
              okText: t('draftSaveBtn'),
            })
          )?.trim();
          if (!entered) return null;
          const segments = entered
            .replace(/\\/g, '/')
            .split('/')
            .map((s) => s.trim())
            .filter(Boolean);
          if (segments.length === 0) return null;
          if (segments.length >= 2) {
            const rawLeaf = segments.pop()!;
            title = stripDraftSaveExtension(rawLeaf, draft.docKind) || rawLeaf;
            const prefix = segments.join('/');
            folderOverride = draft.folder ? `${draft.folder}/${prefix}` : prefix;
          } else {
            title = stripDraftSaveExtension(segments[0], draft.docKind) || segments[0];
          }
        }

        await Promise.all([
          primaryPaneRef.current?.flushPendingSaveAsync(),
          secondaryPaneRef.current?.flushPendingSaveAsync(),
        ]);
        const latest = getDraft(draftId);
        if (!latest) return null;
        const targetFolder = folderOverride ?? latest.folder;

        // Pass `raw` directly so horizontal `---` rules, custom YAML, Notebook JSON, and HTML edits are preserved losslessly.
        // For an untouched HTML draft, omit `raw` so the backend fills the user's chosen title into `<title>` and `<h1>`.
        const initialDraftRaw = latest.raw;
        const useBackendHtmlTemplate =
          latest.docKind === 'html' && initialDraftRaw === buildDefaultHtmlDraftRaw();
        const res = await notesCall<{ note: NoteDetail }>(
          'notes.create',
          {
            vaultId: latest.vaultId,
            folder: targetFolder,
            title,
            docKind: latest.docKind,
            ...(useBackendHtmlTemplate ? {} : { raw: initialDraftRaw }),
          },
          latest.src,
        );
        let savedNote = res.note;
        const savedPath = savedNote.meta.path;

        // Flush any edits made while `notes.create` was in flight so no keystrokes are silently dropped
        let lastFlushedDraftRaw = initialDraftRaw;
        for (let pass = 0; pass < 5; pass++) {
          await Promise.all([
            primaryPaneRef.current?.flushPendingSaveAsync(),
            secondaryPaneRef.current?.flushPendingSaveAsync(),
          ]);
          const curDraft = getDraft(draftId);
          if (!curDraft || curDraft.raw === lastFlushedDraftRaw) break;
          const nextRaw = curDraft.raw;
          const patched = await notesCall<{ note: NoteDetail }>(
            'notes.save',
            {
              vaultId: savedNote.meta.vaultId,
              path: savedPath,
              raw: nextRaw,
              expectedEtag: savedNote.meta.etag,
            },
            latest.src,
          );
          savedNote = patched.note;
          lastFlushedDraftRaw = nextRaw;
        }

        if (targetFolder) expandFolderPath(targetFolder);
        registerLocalNote(savedNote.meta);
        removeDraft(draftId);
        if (opts?.closeAfterSave) {
          removeTabImmediately(draftId);
        } else {
          propagatePathRename(draftId, savedPath, false);
        }
        toast(t('saved'));
        return savedPath;
      } catch (e) {
        errorToast(e);
        return null;
      } finally {
        savingDraftRef.current.delete(draftId);
        setSavingDraftIds(Array.from(savingDraftRef.current));
      }
    },
    [draftPrefixFor, expandFolderPath, registerLocalNote, removeTabImmediately, propagatePathRename],
  );

  const handleCloseTab = useCallback(
    async (targetPath: string) => {
      if (isDraftNotePath(targetPath)) {
        if (savingDraftRef.current.has(targetPath)) return;
        await Promise.all([
          primaryPaneRef.current?.flushPendingSaveAsync(),
          secondaryPaneRef.current?.flushPendingSaveAsync(),
        ]);
        if (savingDraftRef.current.has(targetPath)) return;
        const draft = getDraft(targetPath);
        if (!draft) {
          removeTabImmediately(targetPath);
          return;
        }
        const title = deriveDraftTabTitle(draft, draftPrefixFor(draft.docKind));
        const choice = await askChoice({
          title: t('draftCloseTitle', { title }),
          message: t('draftCloseMessage'),
          primaryText: t('draftSaveBtn'),
          secondaryText: t('draftDontSave'),
          secondaryDanger: true,
        });
        if (choice === 'cancel' || savingDraftRef.current.has(targetPath)) return;
        if (choice === 'secondary') {
          removeDraft(targetPath);
          removeTabImmediately(targetPath);
          return;
        }
        await handleSaveDraft(targetPath, { closeAfterSave: true });
        return;
      }
      removeTabImmediately(targetPath);
    },
    [draftPrefixFor, handleSaveDraft, removeTabImmediately],
  );

  const handleBulkCloseTabs = useCallback(
    async (mode: 'others' | 'right', anchorPath: string) => {
      await Promise.all([
        primaryPaneRef.current?.flushPendingSaveAsync(),
        secondaryPaneRef.current?.flushPendingSaveAsync(),
      ]);
      const curTabs = tabsRef.current;
      const preview =
        mode === 'others'
          ? closeOtherNoteTabs(curTabs, anchorPath)
          : closeRightNoteTabs(curTabs, anchorPath, primaryPathRef.current);
      const keptSet = new Set(preview.tabs.map((tb) => tb.path));
      const closing = curTabs.filter((tb) => !keptSet.has(tb.path));
      const closingDrafts = closing
        .map((tb) => getDraft(tb.path))
        .filter((d): d is NoteDraft => Boolean(d));

      if (closingDrafts.some((d) => savingDraftRef.current.has(d.id))) return;

      if (closingDrafts.length > 0) {
        const title =
          closingDrafts.length === 1
            ? t('draftCloseTitle', {
                title: deriveDraftTabTitle(closingDrafts[0], draftPrefixFor(closingDrafts[0].docKind)),
              })
            : t('draftCloseMultiTitle', { count: closingDrafts.length });
        const choice = await askChoice({
          title,
          message: t('draftCloseMessage'),
          primaryText: t('draftSaveBtn'),
          secondaryText: t('draftDontSave'),
          secondaryDanger: true,
        });
        if (choice === 'cancel') return;
        if (choice === 'primary') {
          for (const d of closingDrafts) {
            const saved = await handleSaveDraft(d.id, { closeAfterSave: false });
            if (!saved) return;
          }
        }
      }

      if (closingDrafts.some((d) => savingDraftRef.current.has(d.id))) return;

      const discardedDraftIds = new Set<string>();
      for (const d of closingDrafts) {
        if (!savingDraftRef.current.has(d.id) && getDraft(d.id)) {
          discardedDraftIds.add(d.id);
          removeDraft(d.id);
        }
      }
      if (discardedDraftIds.size > 0) {
        setPrimaryHistory((h) => ({
          back: h.back.filter((p) => !discardedDraftIds.has(p)),
          forward: h.forward.filter((p) => !discardedDraftIds.has(p)),
        }));
        setSecondaryHistory((h) => ({
          back: h.back.filter((p) => !discardedDraftIds.has(p)),
          forward: h.forward.filter((p) => !discardedDraftIds.has(p)),
        }));
      }

      const latestTabs = tabsRef.current;
      const finalRes =
        mode === 'others'
          ? closeOtherNoteTabs(latestTabs, anchorPath)
          : closeRightNoteTabs(latestTabs, anchorPath, primaryPathRef.current);
      if (!finalRes.activePath) {
        suppressAutoSelectRef.current = true;
        setMobileDetailOpen(false);
      }
      setTabs(finalRes.tabs);
      setPrimaryPath(finalRes.activePath);
      const finalKept = new Set(finalRes.tabs.map((tb) => tb.path));
      if (secondaryPathRef.current && !finalKept.has(secondaryPathRef.current)) {
        const alt = finalRes.tabs.find((tb) => tb.path !== finalRes.activePath)?.path ?? null;
        if (alt) setSecondaryPath(alt);
        else {
          setSecondaryPath(null);
          setSplitOpen(false);
          setActivePane('primary');
        }
      }
    },
    [draftPrefixFor, handleSaveDraft],
  );

  const handleReopenClosedTab = useCallback(() => {
    if (closedTabs.length === 0) return;
    const [reopenPath, ...rest] = closedTabs;
    setClosedTabs(rest);
    openNote(reopenPath, { newTab: true, pane: 'primary' });
  }, [closedTabs, openNote]);

  const popLiveHistory = useCallback(
    (
      stack: NoteHistoryStack,
      currentPath: string | null,
      dir: 'back' | 'forward',
    ): { target: string | null; stack: NoteHistoryStack } => {
      let cur = stack;
      while (true) {
        const res = dir === 'back' ? stepHistoryBack(cur, currentPath) : stepHistoryForward(cur, currentPath);
        if (!res.target) return { target: null, stack: cur };
        if (!isDraftNotePath(res.target) || getDraft(res.target)) {
          return res;
        }
        // Skip and drop discarded draft entries without pushing them into the opposite history stack
        cur =
          dir === 'back'
            ? { back: res.stack.back, forward: cur.forward }
            : { back: cur.back, forward: res.stack.forward };
      }
    },
    [],
  );

  const handleStepBack = useCallback(
    (pane: NotePaneId) => {
      if (pane === 'secondary') {
        const res = popLiveHistory(secondaryHistory, secondaryPath, 'back');
        setSecondaryHistory(res.stack);
        if (res.target) setSecondaryPath(res.target);
      } else {
        const res = popLiveHistory(primaryHistory, primaryPath, 'back');
        setPrimaryHistory(res.stack);
        if (res.target) {
          setPrimaryPath(res.target);
          setTabs((cur) => openNoteTab(cur, res.target!, { inNewTab: true }));
        }
      }
    },
    [popLiveHistory, primaryHistory, primaryPath, secondaryHistory, secondaryPath],
  );

  const handleStepForward = useCallback(
    (pane: NotePaneId) => {
      if (pane === 'secondary') {
        const res = popLiveHistory(secondaryHistory, secondaryPath, 'forward');
        setSecondaryHistory(res.stack);
        if (res.target) setSecondaryPath(res.target);
      } else {
        const res = popLiveHistory(primaryHistory, primaryPath, 'forward');
        setPrimaryHistory(res.stack);
        if (res.target) {
          setPrimaryPath(res.target);
          setTabs((cur) => openNoteTab(cur, res.target!, { inNewTab: true }));
        }
      }
    },
    [popLiveHistory, primaryHistory, primaryPath, secondaryHistory, secondaryPath],
  );

  const toggleSplitView = useCallback(() => {
    if (narrow) return;
    if (splitOpen) {
      setSplitOpen(false);
      setActivePane('primary');
      return;
    }
    const candidate =
      (secondaryPath && secondaryPath !== primaryPath ? secondaryPath : null) ??
      tabs.find((tb) => tb.path !== primaryPath)?.path ??
      visibleNotes.find((n) => n.path !== primaryPath)?.path ??
      primaryPath;
    setSecondaryPath(candidate ?? null);
    setSplitOpen(true);
    setActivePane('secondary');
  }, [narrow, splitOpen, secondaryPath, primaryPath, tabs, visibleNotes]);

  const swapSplitPanes = useCallback(() => {
    if (!splitOpen) return;
    const p = primaryPath;
    const s = secondaryPath;
    setPrimaryPath(s);
    setSecondaryPath(p);
    setPrimaryHistory(secondaryHistory);
    setSecondaryHistory(primaryHistory);
    setPrimaryPdfNav(secondaryPdfNav);
    setSecondaryPdfNav(primaryPdfNav);
  }, [splitOpen, primaryPath, secondaryPath, primaryHistory, secondaryHistory, primaryPdfNav, secondaryPdfNav]);

  const toggleRightDock = useCallback(
    (tab: NoteDockTab) => {
      if (dockOpen && dockTab === tab) {
        setDockOpen(false);
      } else {
        setDockTab(tab);
        setDockOpen(true);
      }
    },
    [dockOpen, dockTab],
  );

  // Global keyboard shortcuts inside NotesView
  useEffect(() => {
    const hasOpenModal = () =>
      Boolean(
        document.querySelector(
          '.modal, .modal-bg, .ui-modal, .excalidraw-modal-bg, .palette-scrim, .lightbox, .ctx-scrim, [role="dialog"]',
        ),
      );
    // Capture phase so note-pane Back/Forward runs before Palette's bubbling window listener
    const onNavKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || isImeComposing(e)) return;
      const mac = isMacPlatform();
      if (hasOpenModal()) return;

      // Back / Forward in active pane history: Alt+Left/Right on Windows/Linux, Cmd+[/] on macOS
      // (keep macOS Option+Left/Right free for native word-by-word cursor navigation)
      if (!mac && e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
        if (e.key === 'ArrowLeft') {
          e.preventDefault();
          handleStepBack(effectiveSplit ? activePane : 'primary');
          return;
        }
        if (e.key === 'ArrowRight') {
          e.preventDefault();
          handleStepForward(effectiveSplit ? activePane : 'primary');
          return;
        }
      }
      if (
        mac &&
        isPrimaryMod(e, mac) &&
        !e.altKey &&
        !e.shiftKey &&
        (e.key === '[' ||
          e.key === ']' ||
          ((e.key === 'Unidentified' || e.key === 'Process' || (e.key.length === 1 && e.key.charCodeAt(0) > 127)) &&
            (e.code === 'BracketLeft' || e.code === 'BracketRight')))
      ) {
        const targetPane = effectiveSplit ? activePane : 'primary';
        const isBack = e.key === '[' || e.code === 'BracketLeft';
        const hist = targetPane === 'secondary' ? secondaryHistory : primaryHistory;
        const canStep = isBack ? hist.back.length > 0 : hist.forward.length > 0;
        if (canStep) {
          e.preventDefault();
          e.stopPropagation();
          if (isBack) handleStepBack(targetPane);
          else handleStepForward(targetPane);
        }
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || isImeComposing(e)) return;
      const mac = isMacPlatform();
      const hasModal = hasOpenModal();

      if (!isPrimaryMod(e, mac)) return;
      const k = e.key.toLowerCase();
      const inAiSide = Boolean(
        document.activeElement instanceof HTMLElement && document.activeElement.closest('.nai-pane, .nai-sheet'),
      );

      if (!hasModal && !inAiSide && activeDetail) {
        const activeIsNotebook =
          activeDetail.meta.docKind === 'notebook' || activeDetail.meta.path.toLowerCase().endsWith('.ipynb');
        const activeIsHtml =
          !activeIsNotebook && (activeDetail.meta.docKind === 'html' || /\.html?$/i.test(activeDetail.meta.path));
        const activeIsCanvas =
          !activeIsNotebook &&
          !activeIsHtml &&
          (activeDetail.meta.docKind === 'canvas' || activeDetail.meta.path.toLowerCase().endsWith('.canvas'));
        if (!activeIsHtml && !activeIsCanvas && k === 'f' && !e.shiftKey && !e.altKey) {
          e.preventDefault();
          activePaneRef().current?.openFind(false);
          return;
        }
        if (
          !activeIsNotebook &&
          !activeIsHtml &&
          !activeIsCanvas &&
          ((!mac && !e.altKey && !e.shiftKey && k === 'h') ||
            (mac && e.altKey && !e.shiftKey && (k === 'f' || e.code === 'KeyF')))
        ) {
          e.preventDefault();
          activePaneRef().current?.openFind(true);
          return;
        }
      }

      if (e.altKey) return;
      if (k === 's' && !e.shiftKey && !hasModal && !inAiSide) {
        if (activePath && isDraftNotePath(activePath)) {
          e.preventDefault();
          void handleSaveDraft(activePath);
          return;
        }
        if (activeDetail) {
          e.preventDefault();
          void activePaneRef().current?.flushPendingSaveAsync();
          return;
        }
      }
      if ((e.key === '\\' || e.code === 'Backslash') && !e.shiftKey && !hasModal) {
        e.preventDefault();
        setListCollapsed((v) => !v);
      } else if (k === 'o' && !e.shiftKey && !hasModal) {
        e.preventDefault();
        openQuickSwitcher();
      } else if (k === 'e' && !e.shiftKey && !hasModal) {
        e.preventDefault();
        const isActiveCanvas = Boolean(
          activeDetail &&
            (activeDetail.meta.docKind === 'canvas' || activeDetail.meta.path.toLowerCase().endsWith('.canvas')),
        );
        if (isActiveCanvas) {
          setCanvasMode((cur) => (cur === 'canvas' ? 'raw' : 'canvas'));
        } else {
          setEditorMode((cur) => {
            const next: NoteEditorMode = cur === 'live' ? 'source' : 'live';
            lsSet('notes-ed-mode', next);
            return next;
          });
        }
      } else if (k === 'j' && !e.shiftKey && !hasModal) {
        e.preventDefault();
        toggleRightDock('ai');
      } else if (k === 'b' && e.shiftKey && !hasModal && activeDetail && !isDraftNotePath(activeDetail.meta.path)) {
        // Use Ctrl/Cmd+Shift+B so Ctrl/Cmd+B stays free for Bold formatting inside the editor
        e.preventDefault();
        void handleToggleBookmarkNote(activeDetail.meta);
      } else if (k === 'g' && e.shiftKey && !hasModal) {
        e.preventDefault();
        openNote(GRAPH_TAB_PATH, { newTab: true });
      } else if (k === 't' && e.shiftKey && !hasModal) {
        e.preventDefault();
        handleReopenClosedTab();
      }
    };
    window.addEventListener('keydown', onNavKey, true);
    window.addEventListener('keydown', onKey);
    const onCloseActiveTab = (ev: Event) => {
      if (ev.defaultPrevented || !activePath) return;
      ev.preventDefault();
      void handleCloseTab(activePath);
    };
    window.addEventListener('yi-console:close-active-tab', onCloseActiveTab);
    return () => {
      window.removeEventListener('keydown', onNavKey, true);
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('yi-console:close-active-tab', onCloseActiveTab);
    };
  }, [activeDetail, activePath, effectiveSplit, activePane, primaryHistory, secondaryHistory, handleStepBack, handleStepForward, handleCloseTab, toggleRightDock, handleReopenClosedTab, handleSaveDraft, handleToggleBookmarkNote, openNote]);

  const toggleFolderExpanded = useCallback((folderPath: string) => {
    setExpandedFolders((cur) =>
      cur.includes(folderPath) ? cur.filter((p) => p !== folderPath) : [...cur, folderPath],
    );
  }, []);

  const revealActiveNoteInTree = useCallback(() => {
    if (!activePath || isDraftNotePath(activePath) || isVirtualNoteTab(activePath)) return;
    setNavMode('tree');
    setListCollapsed(false);
    setScope({ kind: 'all' });
    setQuery('');
    const ancs = ancestorFolders(activePath);
    if (ancs.length > 0) {
      setExpandedFolders((cur) => Array.from(new Set([...cur, ...ancs])));
    }
    window.requestAnimationFrame(() => {
      const row = nlScrollRef.current?.querySelector<HTMLElement>('.nl-tree-note.active');
      row?.scrollIntoView({ block: 'center', behavior: 'smooth' });
    });
  }, [activePath]);

  // Unsaved in-memory draft creation (for Markdown, Notebook, HTML, Folder +, Mobile FAB, and Templates)
  const openNewDraft = useCallback(
    (opts?: {
      docKind?: NoteDocKind;
      folder?: string;
      title?: string;
      body?: string;
      properties?: Record<string, unknown>;
      frontmatterPrefix?: string;
    }) => {
      const docKind: NoteDocKind = opts?.docKind ?? 'markdown';
      const folder = opts?.folder !== undefined ? opts.folder : scope.kind === 'folder' ? scope.folder : '';
      let properties: Record<string, unknown> | undefined = docKind === 'markdown' ? opts?.properties : undefined;
      if (docKind === 'markdown' && properties === undefined) {
        const inherited: Record<string, unknown> = {};
        if (scope.kind === 'todos') inherited.status = 'todo';
        if (scope.kind === 'project') inherited.project = scope.project;
        if (scope.kind === 'tag') inherited.tags = [scope.tag];
        if (Object.keys(inherited).length > 0) properties = inherited;
      }
      if (scope.kind === 'trash') setScope({ kind: 'all' });
      const draft = createDraft({
        src,
        vaultId,
        docKind,
        folder,
        title: opts?.title ?? '',
        body: opts?.body ?? '',
        properties,
        frontmatterPrefix: opts?.frontmatterPrefix,
      });
      if (docKind === 'notebook') {
        setNotebookMode('notebook');
      } else if (docKind === 'canvas') {
        setCanvasMode('canvas');
      } else if (docKind === 'html') {
        // Opening a brand-new HTML draft should expose source editing immediately:
        // force Source under compact (narrow / split-pane) layouts where Split degrades to Preview,
        // and promote Preview -> Split on standard desktop layouts.
        setHtmlMode((cur) =>
          narrow || effectiveSplit ? (cur === 'source' ? cur : 'source') : cur === 'preview' ? 'split' : cur,
        );
      } else {
        // Creating a new Markdown draft while in Read mode must exit Read mode so title and body are immediately editable
        setEditorMode((cur) => {
          if (cur !== 'read') return cur;
          lsSet('notes-ed-mode', 'live');
          return 'live';
        });
      }
      setFocusTitleSignal({ path: draft.id, seq: Date.now() });
      setActivePane('primary');
      openNote(draft.id, { newTab: true, pane: 'primary' });
    },
    [scope, src, vaultId, narrow, effectiveSplit, openNote],
  );

  const handleInstantCreate = (folderOverride?: string) => {
    openNewDraft({ folder: folderOverride, docKind: 'markdown' });
  };

  const handleCreateNotebook = (folderOverride?: string) => {
    openNewDraft({ folder: folderOverride, docKind: 'notebook' });
  };

  const handleCreateHtml = (folderOverride?: string) => {
    openNewDraft({ folder: folderOverride, docKind: 'html' });
  };

  const handleCreateCanvas = (folderOverride?: string) => {
    openNewDraft({ folder: folderOverride, docKind: 'canvas' });
  };

  const activeVault = vaults.find((v) => v.id === vaultId) ?? vaults[0];
  const trashCount = listData?.counts.trash ?? 0;

  const notesBarOwnerKey = `${src || 'local'}:${vaultId}`;
  const notesBootstrapped = Boolean(bootstrap);
  const activeVaultName = activeVault?.name ?? '';
  const matchedActiveDetailPath =
    displayMode === 'notes' && activeDetail && activeDetail.meta.path === activePath ? activeDetail.meta.path : '';
  const matchedActiveDetailKind =
    displayMode === 'notes' && activeDetail && activeDetail.meta.path === activePath ? activeDetail.meta.docKind : undefined;
  const activeDraftDocKind = activePath ? draftById.get(activePath)?.docKind : undefined;

  useEffect(() => {
    if (!notesBootstrapped) {
      clearNotesStatusBar(notesBarOwnerKey);
      return;
    }
    const rawPath = displayMode === 'notes' ? (matchedActiveDetailPath || activePath || '') : '';
    const pdfRelPath = parsePdfTabPath(rawPath);
    const isVirtual = isVirtualNoteTab(rawPath);
    const relPath = pdfRelPath ?? (rawPath && !isDraftNotePath(rawPath) && !isVirtual ? rawPath : '');
    const lowerRel = relPath.toLowerCase();
    const kind =
      displayMode === 'notes' && !isVirtual
        ? (matchedActiveDetailKind ??
          activeDraftDocKind ??
          (lowerRel.endsWith('.ipynb')
            ? 'notebook'
            : lowerRel.endsWith('.html') || lowerRel.endsWith('.htm')
              ? 'html'
              : lowerRel.endsWith('.canvas')
                ? 'canvas'
                : relPath
                  ? 'markdown'
                  : undefined))
        : undefined;
    const metaText = pdfRelPath
      ? t('docKindPdf')
      : isVirtual
        ? t('graphGlobalTitle')
        : kind === 'canvas'
          ? t('docKindCanvas')
          : kind === 'html'
            ? 'HTML'
            : kind === 'notebook'
              ? 'Notebook'
              : kind === 'markdown'
                ? 'Markdown'
                : undefined;
    if (activeVaultName || relPath) {
      setNotesStatusBar({ ownerKey: notesBarOwnerKey, vaultName: activeVaultName, relPath, metaText });
    } else {
      clearNotesStatusBar(notesBarOwnerKey);
    }
  }, [
    notesBootstrapped,
    notesBarOwnerKey,
    activeVaultName,
    displayMode,
    activePath,
    matchedActiveDetailPath,
    matchedActiveDetailKind,
    activeDraftDocKind,
    lang,
  ]);

  useEffect(() => () => clearNotesStatusBar(notesBarOwnerKey), [notesBarOwnerKey]);

  const {
    historyOpen,
    setHistoryOpen,
    historyLoading,
    historyEntries,
    restoringId,
    emptyingTrash,
    handleCreateFolder,
    handleRenameFolder,
    handleDeleteFolder,
    handleMoveNote,
    handleRenameNotePrompt,
    handleDuplicateNote,
    handleDelete,
    handleRestore,
    handleEmptyTrash,
    handleOpenDaily,
    handleOpenWikilink,
    handleLinkUnlinkedMention,
    handleLinkOutgoingMention,
    handleMountVault,
    handleUnmountVault,
    handleExtractSelection,
    openHistoryModal,
    handleRestoreSnapshot,
  } = useNoteActions({
    src,
    vaultId,
    activeVault,
    scope,
    tabs,
    primaryPath,
    secondaryPath,
    primaryDetail,
    secondaryDetail,
    activeDetail,
    vaultAllNotes,
    vaultIndex,
    trashCount,
    srcRef,
    vaultIdRef,
    tabsRef,
    primaryPathRef,
    secondaryPathRef,
    suppressAutoSelectRef,
    primaryPaneRef,
    secondaryPaneRef,
    loadList,
    registerLocalNote,
    openNote,
    expandFolderPath,
    propagatePathRename,
    hydrateVaultState,
    setScope,
    setNavMode,
    setTabs,
    setClosedTabs,
    setPrimaryPath,
    setSecondaryPath,
    setSplitOpen,
    setActivePane,
    setMobileDetailOpen,
    setPrimaryHistory,
    setSecondaryHistory,
  });

  const handleCreateFromTemplate = async (tpl: NoteTemplateDef) => {
    try {
      if (tpl.id === 'daily') {
        await handleOpenDaily();
        return;
      }
      const folder = scope.kind === 'folder' ? scope.folder : '';
      if (tpl.id === 'blank') {
        openNewDraft({ folder });
        return;
      }
      if (scope.kind === 'trash') setScope({ kind: 'all' });

      let body = tpl.body;
      let properties: Record<string, unknown> | undefined = tpl.properties ? { ...tpl.properties } : undefined;
      let frontmatterPrefix: string | undefined;
      const now = new Date();
      const title = expandTemplateVars(tpl.defaultTitle, tpl.customLabel || t('untitledNote'), now);

      if (tpl.kind === 'vault' && tpl.vaultPath) {
        const det = await notesCall<NoteDetail>('notes.get', { vaultId, path: tpl.vaultPath }, src);
        body = expandTemplateVars(det.body, title, now);
        const copiedProps: Record<string, unknown> = {};
        for (const [k, v] of Object.entries(det.properties)) {
          if (k !== 'title' && k !== 'created' && k !== 'updated') copiedProps[k] = v;
        }
        if (Object.keys(copiedProps).length > 0) properties = copiedProps;
        // Preserve original vault template YAML comments & nested structures (dropping only title/created/updated)
        const rawPrefix = splitFrontmatter(det.raw).prefix;
        if (rawPrefix) {
          const stripped = stripFrontmatterKeys(rawPrefix, ['title', 'created', 'updated']);
          if (stripped) frontmatterPrefix = stripped;
        }
      } else {
        body = expandTemplateVars(tpl.body, title, now);
      }

      openNewDraft({ folder, title, body, properties, frontmatterPrefix });
    } catch (e) {
      errorToast(e);
    }
  };

  const vaultTemplates = useMemo(() => discoverVaultTemplates(vaultAllNotes), [vaultAllNotes]);

  const handleQuickCreate = async (titleInput: string, status?: NoteStatus) => {
    const title = titleInput.trim();
    if (!title) return;
    try {
      const folder = scope.kind === 'folder' ? scope.folder : '';
      const properties: Record<string, unknown> = {};
      if (status) properties.status = status;
      else if (scope.kind === 'todos') properties.status = 'todo';
      if (scope.kind === 'project') properties.project = scope.project;
      if (scope.kind === 'tag') properties.tags = [scope.tag];
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        { vaultId, folder, title, properties: Object.keys(properties).length ? properties : undefined },
        src,
      );
      registerLocalNote(res.note.meta);
      openNote(res.note.meta.path, { newTab: true, pane: 'primary' });
    } catch (e) {
      errorToast(e);
    }
  };

  useBack(settingsOpen, () => setSettingsOpen(false));
  useBack(historyOpen, () => setHistoryOpen(false));
  useBack(dockOpen && narrow, () => setDockOpen(false));
  useBack(mobileDetailOpen && !dockOpen, () => setMobileDetailOpen(false));

  const handleUpdateNoteSettings = useCallback(
    async (patch: {
      mcpEnabled?: boolean;
      writePolicy?: 'direct' | 'readonly';
      artifactEnabled?: boolean;
      artifactVaultId?: string | null;
      artifactFolder?: string;
      artifactGroupBy?: string;
      artifactWriteMode?: string;
      allowArtifactsInPlan?: boolean;
    }) => {
      await notesCall('notes.settings.set', patch, src).catch(errorToast);
      void refreshNotesBootstrap(src || undefined);
    },
    [src],
  );

  // Dispatch to AI sessions
  const guessProjectTarget = (project?: string): { hostId?: string; cwd?: string } => {
    if (!project) return {};
    const pLow = project.toLowerCase();
    for (const h of hosts) {
      const list = sessionsByHost[h.config.id] ?? [];
      const match = list.find(
        (s) =>
          isHostSession(s) &&
          (s.cwd.toLowerCase() === pLow || s.cwd.replace(/\\/g, '/').split('/').pop()?.toLowerCase() === pLow),
      );
      if (match) return { hostId: h.config.id, cwd: match.cwd };
    }
    return {};
  };

  const dispatchNoteToNewSession = (note: NoteDetail | NoteMeta, planMode = false, bodyOverride?: string) => {
    const meta = 'meta' in note ? note.meta : note;
    const body = bodyOverride ?? ('raw' in note ? buildPromoteSessionBody(note) : meta.excerpt);
    const guessed = guessProjectTarget(meta.project);
    openNewSession({
      hostId: guessed.hostId,
      cwd: guessed.cwd,
      noteRef: {
        vaultId: meta.vaultId,
        path: meta.path,
        title: meta.title,
        body,
        planMode,
        src: src || undefined,
        role: planMode ? 'research' : 'implement',
      },
    });
  };

  const buildDispatchMenuItems = (target: NoteDetail): (MenuItem | '-')[] => {
    const activeSessions: { hostId: string; s: SessionInfo }[] = [];
    for (const h of hosts) {
      for (const s of sessionsByHost[h.config.id] ?? []) {
        if (isHostSession(s) && s.mode === 'structured' && s.tool !== 'files' && s.tool !== 'browser') {
          activeSessions.push({ hostId: h.config.id, s });
        }
      }
    }
    activeSessions.sort((a, b) => (b.s.updatedAt ?? 0) - (a.s.updatedAt ?? 0));

    return [
      { label: t('dispatchNewSession'), icon: 'send', run: () => dispatchNoteToNewSession(target, false) },
      { label: t('dispatchPlanMode'), icon: 'book', run: () => dispatchNoteToNewSession(target, true) },
      ...(activeSessions.length > 0
        ? [
            '-' as const,
            ...activeSessions.slice(0, 5).map(({ hostId, s }) => ({
              label: `${t('dispatchExisting').replace('…', '')}: ${s.title || s.id.slice(0, 8)}`,
              icon: 'chat',
              run: async () => {
                const content = buildPromoteSessionBody(target).trim() || target.meta.excerpt || target.meta.title;
                addContextRefToChat(s.id, {
                  kind: 'note',
                  path: target.meta.path,
                  label: target.meta.title,
                  fromLine: 1,
                  toLine: Math.max(1, content.split('\n').length),
                  content,
                  vaultId: target.meta.vaultId,
                });
                const desktopHost = src ? unmapHost(src, hostId) ?? hostId : hostId;
                await notesCall(
                  'notes.links.add',
                  {
                    vaultId: target.meta.vaultId,
                    path: target.meta.path,
                    hostId: desktopHost,
                    sessionId: s.id,
                    role: 'ref',
                    title: s.title,
                    agent: sessionAgentId(s) ?? s.tool,
                    tool: s.tool,
                  },
                  src,
                ).catch(() => {});
                toast(t('sentToSession', { title: s.title || s.id.slice(0, 8) }));
                navigate({ kind: 'session', hostId, sessionId: s.id });
              },
            })),
          ]
        : []),
    ];
  };

  // Pending AI writes per note path (including visual patch_board / create_board proposals referenced in note body)
  const pendingWrites = bootstrap?.pending ?? [];
  const {
    getPendingFor,
    getPendingProposedFor,
    handleAcceptAllPendingFor,
    handleRejectAllPendingFor,
    handleAcceptHunkFor,
    handleRejectHunkFor,
    handleUndoActivity,
  } = usePendingNoteWrites({
    src,
    pendingWrites,
    reloadPanes: (force) => {
      primaryPaneRef.current?.reload(force);
      secondaryPaneRef.current?.reload(force);
    },
  });

  const openPaneOverflowMenu = (e: React.MouseEvent, det: NoteDetail, pane: NotePaneId) => {
    openDocumentOverflowMenu(e, det, {
      vaultId,
      src,
      wideCanvas,
      dispatchItems: buildDispatchMenuItems(det),
      onSaveDraft: (id) => void handleSaveDraft(id),
      onTriggerWhiteboard: () => (pane === 'secondary' ? secondaryPaneRef : primaryPaneRef).current?.triggerWhiteboard(),
      onToggleWideCanvas: () => setWideCanvas((v) => !v),
      onOpenSettings: () => setSettingsOpen(true),
      onCloseTab: (p) => void handleCloseTab(p),
      onOpenHistory: (d) => void openHistoryModal(d),
      onDuplicateNote: (m) => void handleDuplicateNote(m),
      onRenameNote: (m) => void handleRenameNotePrompt(m),
      onDeleteNote: (m) => void handleDelete(m, false),
      isBookmarked: isPathBookmarked(det.meta.path),
      onToggleBookmark: (m) => void handleToggleBookmarkNote(m),
    });
  };

  const expandedSet = useMemo(() => new Set(expandedFolders), [expandedFolders]);
  const noteTree = useMemo(
    () => buildNoteTree(listData?.folders ?? [], visibleNotes, sort, scope.kind === 'all'),
    [listData?.folders, visibleNotes, sort, scope.kind],
  );
  const allTreeFolderPaths = useMemo(() => collectTreeFolderPaths(noteTree.folders), [noteTree.folders]);
  const anyFolderExpanded = allTreeFolderPaths.some((p) => expandedSet.has(p));
  const timeGroups = useMemo(() => groupNotesByTime(visibleNotes, sort), [visibleNotes, sort]);
  const noteByPath = useMemo(() => {
    const map = new Map<string, NoteMeta>();
    for (const n of vaultAllNotes) map.set(n.path, n);
    for (const n of listData?.notes ?? []) map.set(n.path, n);
    return map;
  }, [vaultAllNotes, listData?.notes]);

  const remotes = listRemoteDesktopSources();
  if (!bootstrap) {
    return <NotesOfflineState onRefresh={() => void refreshNotesBootstrap(initSrc)} />;
  }

  const flatFolders = flattenFolders(listData?.folders ?? []);
  const showListCol = !listCollapsed;

  const openVaultMenu = (e: React.MouseEvent) => {
    openVaultPickerMenu(e, {
      vaults,
      vaultId,
      activeVault,
      src,
      remotes,
      localAvailable: ns.localAvailable,
      onSelectVault: (id) => {
        hydrateVaultState(id);
        setScope({ kind: 'all' });
      },
      onMountVault: () => void handleMountVault(),
      onUnmountVault: (v) => void handleUnmountVault(v),
      onOpenSettings: () => setSettingsOpen(true),
    });
  };

  const openFilterMenu = (e: React.MouseEvent) => {
    openSortFilterMenu(e, {
      sort,
      scope,
      displayMode,
      listData,
      onSetSort: setSort,
      onSetScope: setScope,
    });
  };

  const activeScopeChip = formatActiveScopeChip(scope);

  const setModePersisted = (next: NoteEditorMode) => {
    setEditorMode(next);
    lsSet('notes-ed-mode', next);
  };

  const setHtmlModePersisted = (next: HtmlArtifactMode) => {
    setHtmlMode(next);
    lsSet('notes-html-mode', next);
  };

  const activeDocKind: 'notebook' | 'html' | 'canvas' | 'markdown' = (() => {
    const k = activeDetail?.meta.docKind ?? (activePath ? draftById.get(activePath)?.docKind : undefined);
    if (k === 'notebook') return 'notebook';
    if (k === 'html') return 'html';
    if (k === 'canvas') return 'canvas';
    const p = (activeDetail?.meta.path ?? activePath ?? '').toLowerCase();
    if (p.endsWith('.ipynb')) return 'notebook';
    if (p.endsWith('.html') || p.endsWith('.htm')) return 'html';
    if (p.endsWith('.canvas')) return 'canvas';
    return 'markdown';
  })();

  const renderModeSwitcher = (compact: boolean) => {
    if (isVirtualNoteTab(activePath)) return null;
    if (activeDocKind === 'html') {
      return (
        <div className="ne-mode-seg" role="group" aria-label={t('htmlViewMode')}>
          <button
            type="button"
            className={`ne-mode-btn ${(compact ? htmlMode !== 'source' : htmlMode === 'preview') ? 'active' : ''}`}
            onClick={() => setHtmlModePersisted('preview')}
          >
            {t('htmlModePreview')}
          </button>
          {!compact && !effectiveSplit && (
            <button
              type="button"
              className={`ne-mode-btn ${htmlMode === 'split' ? 'active' : ''}`}
              onClick={() => setHtmlModePersisted('split')}
            >
              {t('htmlModeSplit')}
            </button>
          )}
          <button
            type="button"
            className={`ne-mode-btn ${htmlMode === 'source' ? 'active' : ''}`}
            onClick={() => setHtmlModePersisted('source')}
          >
            {t('htmlModeSource')}
          </button>
        </div>
      );
    }
    if (activeDocKind === 'canvas') {
      return (
        <div className="ne-mode-seg" role="group" aria-label={t('canvasViewMode')}>
          <button
            type="button"
            className={`ne-mode-btn ${canvasMode === 'canvas' ? 'active' : ''}`}
            onClick={() => setCanvasMode('canvas')}
          >
            {t('canvasModeBoard')}
          </button>
          <button
            type="button"
            className={`ne-mode-btn ${canvasMode === 'raw' ? 'active' : ''}`}
            onClick={() => setCanvasMode('raw')}
          >
            {t('canvasModeRaw')}
          </button>
        </div>
      );
    }
    if (activeDocKind === 'notebook') {
      return (
        <div className="ne-mode-seg" role="group" aria-label={tNb('viewModeToggle')}>
          <button
            type="button"
            className={`ne-mode-btn ${notebookMode === 'notebook' ? 'active' : ''}`}
            onClick={() => setNotebookMode('notebook')}
          >
            {tNb('previewMode')}
          </button>
          <button
            type="button"
            className={`ne-mode-btn ${notebookMode === 'raw' ? 'active' : ''}`}
            onClick={() => setNotebookMode('raw')}
          >
            {tNb('rawJsonMode')}
          </button>
        </div>
      );
    }
    return (
      <div className="ne-mode-seg" role={compact ? undefined : 'group'} aria-label={compact ? undefined : t('modeLive')}>
        <button
          type="button"
          className={`ne-mode-btn ${editorMode === 'live' ? 'active' : ''}`}
          onClick={() => setModePersisted('live')}
        >
          {t('modeLive')}
        </button>
        <button
          type="button"
          className={`ne-mode-btn ${editorMode === 'source' ? 'active' : ''}`}
          onClick={() => setModePersisted('source')}
        >
          {t('modeSource')}
        </button>
        <button
          type="button"
          className={`ne-mode-btn ${editorMode === 'read' ? 'active' : ''}`}
          onClick={() => setModePersisted('read')}
        >
          {t('modeRead')}
        </button>
      </div>
    );
  };

  const primaryPending = getPendingFor(primaryDetail);
  const primaryPendingProposed = getPendingProposedFor(primaryPending);
  const secondaryPending = getPendingFor(secondaryDetail);
  const secondaryPendingProposed = getPendingProposedFor(secondaryPending);
  const activePending = getPendingFor(activeDetail);
  const activePendingProposed = getPendingProposedFor(activePending);

  return (
    <div className={`notes-shell ${mobileDetailOpen ? 'mobile-detail' : ''}`} data-lang={lang}>
      <div className="notes-main">
        {displayMode === 'kanban' ? (
          <NotesKanbanShell
            activeVault={activeVault}
            query={query}
            visibleNotes={visibleNotes}
            onOpenVaultMenu={openVaultMenu}
            onSwitchToNotes={() => {
              setDisplayMode('notes');
              lsSet('notes-view-mode', 'notes');
            }}
            onQueryChange={setQuery}
            onOpenFilterMenu={openFilterMenu}
            onOpenNote={(p) => openNote(p, { newTab: true, pane: 'primary' })}
            onMoveStatus={async (note, nextStatus) => {
              try {
                await notesCall('notes.save', { vaultId, path: note.path, properties: { status: nextStatus } }, src);
              } catch (e) {
                errorToast(e);
              }
            }}
            onQuickCreate={(title, st) => void handleQuickCreate(title, st)}
            onDispatchNote={(n) => dispatchNoteToNewSession(n, false)}
          />
        ) : (
          /* Plan A Unified Hybrid Notes Workspace */
          <div ref={splitRef} className="notes-split">
            {/* Left Notes Explorer Column */}
            {(showListCol || narrow) && (
              <NoteSidebarPane
                narrow={narrow}
                listWidth={listWidth}
                scrollRef={nlScrollRef}
                activeVault={activeVault}
                activePath={activePath}
                query={query}
                scope={scope}
                activeScopeChip={activeScopeChip}
                navMode={navMode}
                timelineDensity={timelineDensity}
                pinnedOpen={pinnedOpen}
                tagsOpen={tagsOpen}
                expandedSet={expandedSet}
                allTreeFolderPaths={allTreeFolderPaths}
                anyFolderExpanded={anyFolderExpanded}
                noteTree={noteTree}
                timeGroups={timeGroups}
                visibleNotes={visibleNotes}
                searchHits={searchHits}
                searchTotalNotes={searchTotalNotes}
                searchTotalMatches={searchTotalMatches}
                searchError={searchError}
                searchCaseSensitive={searchCaseSensitive}
                searchRegexMode={searchRegexMode}
                listData={listData}
                trashCount={trashCount}
                emptyingTrash={emptyingTrash}
                onOpenVaultMenu={openVaultMenu}
                onInstantCreate={handleInstantCreate}
                onCreateNotebook={(f) => handleCreateNotebook(f)}
                onCreateHtml={(f) => handleCreateHtml(f)}
                onCreateCanvas={(f) => handleCreateCanvas(f)}
                onCreateFolder={(parent) => void handleCreateFolder(parent)}
                onRevealActiveNote={revealActiveNoteInTree}
                onOpenGlobalGraph={() => openNote(GRAPH_TAB_PATH, { newTab: true })}
                onQueryChange={setQuery}
                onToggleSearchCase={() => setSearchCaseSensitive((v) => !v)}
                onToggleSearchRegex={() => setSearchRegexMode((v) => !v)}
                onBookmarkSearch={(q) => void handleBookmarkSearch(q)}
                onOpenDaily={() => void handleOpenDaily()}
                onSetScope={setScope}
                onOpenKanban={() => {
                  if (scope.kind === 'trash') setScope({ kind: 'all' });
                  setDisplayMode('kanban');
                  lsSet('notes-view-mode', 'kanban');
                }}
                onOpenTemplatesMenu={(e) =>
                  openTemplatesContextMenu(e, {
                    vaultTemplates,
                    onCreateFromTemplate: (tpl) => void handleCreateFromTemplate(tpl),
                  })
                }
                onSetNavMode={setNavMode}
                onToggleTimelineDensity={() => setTimelineDensity((d) => (d === 'card' ? 'compact' : 'card'))}
                onOpenFilterMenu={openFilterMenu}
                onEmptyTrash={() => void handleEmptyTrash()}
                onTogglePinnedOpen={() => setPinnedOpen((v) => !v)}
                onToggleTagsOpen={() => setTagsOpen((v) => !v)}
                onSetExpandedFolders={setExpandedFolders}
                onToggleFolderExpanded={toggleFolderExpanded}
                onOpenNote={(p, opts) => openNote(p, opts)}
                onOpenNoteContextMenu={(e, n) =>
                  openNoteItemContextMenu(e, n, {
                    narrow,
                    vaultId,
                    src,
                    flatFolders,
                    onOpenNote: (p, opts) => openNote(p, opts),
                    onRestore: (meta) => void handleRestore(meta),
                    onDelete: (meta, permanent) => void handleDelete(meta, permanent),
                    onRenameNote: (meta) => void handleRenameNotePrompt(meta),
                    onDuplicateNote: (meta) => void handleDuplicateNote(meta),
                    onMoveNote: handleMoveNote,
                    onCreateFolder: handleCreateFolder,
                    onDispatchNote: (meta) => dispatchNoteToNewSession(meta, false),
                    isBookmarked: isPathBookmarked(n.path),
                    onToggleBookmark: (meta) => void handleToggleBookmarkNote(meta),
                  })
                }
                onOpenFolderContextMenu={(e, folder) =>
                  openFolderItemContextMenu(e, folder, {
                    isExpanded: expandedSet.has(folder.path),
                    onInstantCreate: (fp) => handleInstantCreate(fp),
                    onCreateNotebook: (fp) => handleCreateNotebook(fp),
                    onCreateHtml: (fp) => handleCreateHtml(fp),
                    onCreateCanvas: (fp) => handleCreateCanvas(fp),
                    onCreateFolder: (fp) => void handleCreateFolder(fp),
                    onRenameFolder: (f) => void handleRenameFolder(f),
                    onToggleExpanded: toggleFolderExpanded,
                    onFilterFolderTimeline: (fp) => {
                      setScope({ kind: 'folder', folder: fp });
                      setNavMode('timeline');
                    },
                    onDeleteFolder: (f) => void handleDeleteFolder(f),
                  })
                }
                onMoveNote={(from, targetFolder) => void handleMoveNote(from, targetFolder)}
                bookmarks={bookmarks}
                onOpenBookmark={(bm, openOpts) => {
                  if (bm.kind === 'search' && bm.query) {
                    setQuery(bm.query);
                    return;
                  }
                  if (bm.kind === 'folder' && bm.path) {
                    expandFolderPath(bm.path);
                    setScope({ kind: 'folder', folder: bm.path });
                    setNavMode('tree');
                    return;
                  }
                  if (bm.path) {
                    const cleanSub = bm.subpath?.trim().replace(/^#/, '').trim();
                    if (/\.pdf$/i.test(bm.path)) {
                      openNote(makePdfTabPath(bm.path), {
                        newTab: true,
                        pdfFragment: cleanSub || undefined,
                      });
                      return;
                    }
                    const jumpBlockId = cleanSub?.startsWith('^') ? cleanSub.slice(1).trim() : undefined;
                    const jumpHeading = cleanSub && !cleanSub.startsWith('^') ? cleanSub : undefined;
                    openNote(bm.path, { newTab: openOpts?.newTab, jumpHeading, jumpBlockId });
                  }
                }}
                onAddBookmarkGroup={() => void handleAddBookmarkGroup()}
                onBookmarkActiveNote={() => {
                  if (activeDetail && !isDraftNotePath(activeDetail.meta.path)) {
                    void handleToggleBookmarkNote(activeDetail.meta);
                  }
                }}
                onRenameBookmark={(bm) => void handleRenameBookmark(bm)}
                onRemoveBookmark={(bm) => void handleRemoveBookmark(bm)}
                onMoveBookmark={(bm, d) => void handleMoveBookmark(bm, d)}
                onReimportObsidianBookmarks={() => void handleReimportObsidianBookmarks()}
              />
            )}

            {showListCol && !narrow && (
              <div
                className={`note-col-resizer${draggingPane === 'list' ? ' dragging' : ''}`}
                role="separator"
                aria-orientation="vertical"
                aria-label={t('resizePane')}
                title={t('resizePaneHint')}
                onPointerDown={(e) =>
                  startPaneResize(e, 'list', listWidth, LIST_WIDTH_MIN, LIST_WIDTH_MAX, 1, setListWidth)
                }
                onDoubleClick={() => setListWidth(LIST_WIDTH_DEFAULT)}
              />
            )}

            {/* Center Multi-Tab + Optional Dual Split Workspace */}
            <div className="notes-editor-area">
              {/* Top Multi-Tab Bar + Direct Mode Switcher + Split Toggle + Right Dock Pills */}
              {!narrow && (
                <NoteTabsBar
                  tabs={tabs}
                  draftById={draftById}
                  noteByPath={noteByPath}
                  effectiveSplit={effectiveSplit}
                  activePane={activePane}
                  primaryPath={primaryPath}
                  secondaryPath={secondaryPath}
                  dockOpen={dockOpen}
                  dockTab={dockTab}
                  modeSwitcher={renderModeSwitcher(false)}
                  onOpenNote={(p, opts) => openNote(p, opts)}
                  onCloseTab={(p) => void handleCloseTab(p)}
                  onOpenTabContextMenu={(e, tab) =>
                    openTabItemContextMenu(e, tab, {
                      narrow,
                      tabsCount: tabs.length,
                      closedTabsCount: closedTabs.length,
                      onTogglePin: (p) => setTabs((cur) => togglePinNoteTab(cur, p)),
                      onOpenInSplit: (p) => openNote(p, { inSplit: true }),
                      onCloseTab: (p) => void handleCloseTab(p),
                      onBulkCloseTabs: (m, a) => void handleBulkCloseTabs(m, a),
                      onReopenClosedTab: handleReopenClosedTab,
                    })
                  }
                  onInstantCreate={() => handleInstantCreate()}
                  onOpenNewTabMenu={(e) =>
                    openNewItemMenu(e, {
                      onInstantCreate: () => handleInstantCreate(),
                      onCreateNotebook: () => handleCreateNotebook(),
                      onCreateHtml: () => handleCreateHtml(),
                      onCreateCanvas: () => handleCreateCanvas(),
                    })
                  }
                  onToggleSplit={toggleSplitView}
                  onToggleRightDock={toggleRightDock}
                />
              )}

              {/* Mobile Compact Top Actions Bar for Mode Switcher + Right Dock Tabs */}
              {narrow && activeDetail && (
                <NoteMobileDockBar
                  dockOpen={dockOpen}
                  dockTab={dockTab}
                  modeSwitcher={renderModeSwitcher(true)}
                  onToggleRightDock={toggleRightDock}
                />
              )}

              {/* Primary + Optional Secondary Split Document Panes */}
              <div ref={panesRowRef} className={`ne-panes-row${effectiveSplit ? ' is-split' : ''}`}>
                <div
                  className="ne-pane-slot"
                  style={effectiveSplit ? { flex: `0 0 ${splitRatio * 100}%` } : undefined}
                >
                  {primaryPath === GRAPH_TAB_PATH ? (
                    <div className="ng-tab-pane" onPointerDown={() => setActivePane('primary')}>
                      {narrow && (
                        <div className="ng-mobile-hd">
                          <button
                            type="button"
                            className="icon-btn"
                            aria-label={t('back')}
                            onClick={() => setMobileDetailOpen(false)}
                          >
                            <Icon name="back" size={15} />
                          </button>
                          <span className="truncate">{t('graphGlobalTitle')}</span>
                        </div>
                      )}
                      <NoteGraphView
                        vaultId={vaultId}
                        focusPath={null}
                        src={src}
                        version={ns.version}
                        variant="global"
                        onOpenNote={(p, opts) => openNote(p, { ...opts, pane: 'primary' })}
                        onOpenWikilink={(target, opts) => void handleOpenWikilink(target, opts, 'primary')}
                      />
                    </div>
                  ) : parsePdfTabPath(primaryPath) ? (
                    <div className="npdf-tab-pane" onPointerDown={() => setActivePane('primary')}>
                      <PdfSandboxView
                        key={`p:${src}:${vaultId}:${parsePdfTabPath(primaryPath)}`}
                        vaultId={vaultId}
                        relPath={parsePdfTabPath(primaryPath)!}
                        notesSrc={src}
                        fragment={primaryPdfNav?.path === primaryPath ? primaryPdfNav.fragment : undefined}
                        navSignal={primaryPdfNav?.path === primaryPath ? primaryPdfNav.nav : null}
                        variant="full"
                        assetRev={ns.assetRev}
                        onMobileBack={narrow ? () => setMobileDetailOpen(false) : undefined}
                      />
                    </div>
                  ) : (
                  <NoteDocumentPane
                    ref={primaryPaneRef}
                    paneId="primary"
                    isActivePane={!effectiveSplit || activePane === 'primary'}
                    isSplit={effectiveSplit}
                    src={src}
                    vaultId={vaultId}
                    vaultName={activeVault?.name ?? t('defaultVault')}
                    notePath={primaryPath}
                    anchor={anchorSignal.path && anchorSignal.path === primaryPath ? anchorSignal.anchor ?? null : null}
                    anchorSeq={anchorSignal.path && anchorSignal.path === primaryPath ? anchorSignal.seq : 0}
                    pendingJump={primaryPendingJump}
                    draft={primaryPath ? draftById.get(primaryPath) ?? null : null}
                    savingDraft={Boolean(primaryPath && savingDraftIds.includes(primaryPath))}
                    onUpdateDraft={(id, updater) => {
                      updateDraft(id, updater);
                    }}
                    onSaveDraft={(id) => void handleSaveDraft(id)}
                    version={ns.version}
                    editorMode={editorMode}
                    htmlMode={htmlMode}
                    onHtmlModeChange={setHtmlModePersisted}
                    notebookMode={notebookMode}
                    onNotebookModeChange={setNotebookMode}
                    canvasMode={canvasMode}
                    onCanvasModeChange={setCanvasMode}
                    wideCanvas={wideCanvas}
                    narrow={narrow}
                    showListToggle
                    listOpen={showListCol}
                    onToggleList={() => setListCollapsed((v) => !v)}
                    onMobileBack={narrow ? () => setMobileDetailOpen(false) : undefined}
                    canBack={primaryHistory.back.length > 0}
                    canForward={primaryHistory.forward.length > 0}
                    onBack={() => handleStepBack('primary')}
                    onForward={() => handleStepForward('primary')}
                    hideFloatingToc={dockOpen && dockTab === 'outline'}
                    allNotes={vaultAllNotes}
                    allTags={listData?.tags ?? []}
                    pendingWrite={primaryPending}
                    pendingProposedRaw={primaryPendingProposed}
                    focusTitleSignal={focusTitleSignal}
                    onFocusPane={() => setActivePane('primary')}
                    onDetailChange={setPrimaryDetail}
                    onOpenNote={(p, opts) => openNote(p, { ...opts, pane: 'primary' })}
                    onOpenWikilink={(target, opts) => void handleOpenWikilink(target, opts, 'primary')}
                    onClickBreadcrumbVault={() => {
                      setListCollapsed(false);
                      setScope({ kind: 'all' });
                      setNavMode('tree');
                    }}
                    onClickBreadcrumbFolder={(folder) => {
                      setListCollapsed(false);
                      expandFolderPath(folder);
                      setScope({ kind: 'folder', folder });
                    }}
                    onRenamedNote={(oldPath, nextNote) => propagatePathRename(oldPath, nextNote.meta.path, false, nextNote.meta)}
                    onExtractSelection={(sel, rep) => void handleExtractSelection(sel, rep, primaryDetail?.meta.folder)}
                    onAskAiSelection={(sel) => {
                      setActivePane('primary');
                      setAiSelection(sel);
                      setDockTab('ai');
                      setDockOpen(true);
                    }}
                    onAskAi={() => {
                      setActivePane('primary');
                      setDockTab('ai');
                      setDockOpen(true);
                    }}
                    onAcceptAllPending={() => void handleAcceptAllPendingFor(primaryDetail)}
                    onRejectAllPending={() => void handleRejectAllPendingFor(primaryDetail)}
                    onAcceptHunk={(hid) => void handleAcceptHunkFor(primaryDetail, hid)}
                    onRejectHunk={(hid) => void handleRejectHunkFor(primaryDetail, hid)}
                    onOpenOverflowMenu={(e, det) => openPaneOverflowMenu(e, det, 'primary')}
                    onClickStatusBacklinks={() => {
                      setActivePane('primary');
                      setDockTab('links');
                      setDockOpen(true);
                    }}
                    onClickStatusMode={() =>
                      setModePersisted(editorMode === 'live' ? 'source' : editorMode === 'source' ? 'read' : 'live')
                    }
                    onNewNote={() => handleInstantCreate()}
                    onNewNotebook={() => handleCreateNotebook()}
                    onNewHtml={() => handleCreateHtml()}
                    onNewCanvas={() => handleCreateCanvas()}
                  />
                  )}
                </div>

                {effectiveSplit && (
                  <>
                    <div
                      className={`note-col-resizer note-split-resizer${draggingPane === 'split' ? ' dragging' : ''}`}
                      role="separator"
                      aria-orientation="vertical"
                      aria-label={t('resizePane')}
                      title={t('resizePaneHint')}
                      onPointerDown={startSplitRatioResize}
                      onDoubleClick={() => setSplitRatio(0.5)}
                    />
                    <div className="ne-pane-slot grow">
                      {secondaryPath === GRAPH_TAB_PATH ? (
                        <div className="ng-tab-pane" onPointerDown={() => setActivePane('secondary')}>
                          <NoteGraphView
                            vaultId={vaultId}
                            focusPath={null}
                            src={src}
                            version={ns.version}
                            variant="global"
                            onOpenNote={(p, opts) => openNote(p, { ...opts, pane: 'secondary' })}
                            onOpenWikilink={(target, opts) => void handleOpenWikilink(target, opts, 'secondary')}
                          />
                        </div>
                      ) : parsePdfTabPath(secondaryPath) ? (
                        <div className="npdf-tab-pane" onPointerDown={() => setActivePane('secondary')}>
                          <PdfSandboxView
                            key={`s:${src}:${vaultId}:${parsePdfTabPath(secondaryPath)}`}
                            vaultId={vaultId}
                            relPath={parsePdfTabPath(secondaryPath)!}
                            notesSrc={src}
                            fragment={secondaryPdfNav?.path === secondaryPath ? secondaryPdfNav.fragment : undefined}
                            navSignal={secondaryPdfNav?.path === secondaryPath ? secondaryPdfNav.nav : null}
                            variant="full"
                            assetRev={ns.assetRev}
                          />
                        </div>
                      ) : (
                      <NoteDocumentPane
                        ref={secondaryPaneRef}
                        paneId="secondary"
                        isActivePane={activePane === 'secondary'}
                        isSplit
                        src={src}
                        vaultId={vaultId}
                        vaultName={activeVault?.name ?? t('defaultVault')}
                        notePath={secondaryPath}
                        pendingJump={secondaryPendingJump}
                        draft={secondaryPath ? draftById.get(secondaryPath) ?? null : null}
                        savingDraft={Boolean(secondaryPath && savingDraftIds.includes(secondaryPath))}
                        onUpdateDraft={(id, updater) => {
                          updateDraft(id, updater);
                        }}
                        onSaveDraft={(id) => void handleSaveDraft(id)}
                        version={ns.version}
                        editorMode={editorMode}
                        htmlMode={htmlMode}
                        onHtmlModeChange={setHtmlModePersisted}
                        notebookMode={notebookMode}
                        onNotebookModeChange={setNotebookMode}
                        canvasMode={canvasMode}
                        onCanvasModeChange={setCanvasMode}
                        wideCanvas={false}
                        narrow={false}
                        canBack={secondaryHistory.back.length > 0}
                        canForward={secondaryHistory.forward.length > 0}
                        onBack={() => handleStepBack('secondary')}
                        onForward={() => handleStepForward('secondary')}
                        hideFloatingToc
                        allNotes={vaultAllNotes}
                        allTags={listData?.tags ?? []}
                        pendingWrite={secondaryPending}
                        pendingProposedRaw={secondaryPendingProposed}
                        onFocusPane={() => setActivePane('secondary')}
                        onDetailChange={setSecondaryDetail}
                        onOpenNote={(p, opts) => openNote(p, { ...opts, pane: 'secondary' })}
                        onOpenWikilink={(target, opts) => void handleOpenWikilink(target, opts, 'secondary')}
                        onClickBreadcrumbVault={() => {
                          setListCollapsed(false);
                          setScope({ kind: 'all' });
                          setNavMode('tree');
                        }}
                        onClickBreadcrumbFolder={(folder) => {
                          setListCollapsed(false);
                          expandFolderPath(folder);
                          setScope({ kind: 'folder', folder });
                        }}
                        onRenamedNote={(oldPath, nextNote) => propagatePathRename(oldPath, nextNote.meta.path, false, nextNote.meta)}
                        onExtractSelection={(sel, rep) =>
                          void handleExtractSelection(sel, rep, secondaryDetail?.meta.folder)
                        }
                        onAskAiSelection={(sel) => {
                          setActivePane('secondary');
                          setAiSelection(sel);
                          setDockTab('ai');
                          setDockOpen(true);
                        }}
                        onAskAi={() => {
                          setActivePane('secondary');
                          setDockTab('ai');
                          setDockOpen(true);
                        }}
                        onAcceptAllPending={() => void handleAcceptAllPendingFor(secondaryDetail)}
                        onRejectAllPending={() => void handleRejectAllPendingFor(secondaryDetail)}
                        onAcceptHunk={(hid) => void handleAcceptHunkFor(secondaryDetail, hid)}
                        onRejectHunk={(hid) => void handleRejectHunkFor(secondaryDetail, hid)}
                        onOpenOverflowMenu={(e, det) => openPaneOverflowMenu(e, det, 'secondary')}
                        onCloseSplit={() => {
                          setSplitOpen(false);
                          setActivePane('primary');
                        }}
                        onSwapSplit={swapSplitPanes}
                        onClickStatusBacklinks={() => {
                          setActivePane('secondary');
                          setDockTab('links');
                          setDockOpen(true);
                        }}
                        onClickStatusMode={() =>
                          setModePersisted(editorMode === 'live' ? 'source' : editorMode === 'source' ? 'read' : 'live')
                        }
                      />
                      )}
                    </div>
                  </>
                )}
              </div>
            </div>

            {/* Unified Tabbed Right Dock (AI / Links / Outline / Local Graph) */}
            {dockOpen && activeDetail && !narrow && (
              <div
                className={`note-col-resizer${draggingPane === 'dock' ? ' dragging' : ''}`}
                role="separator"
                aria-orientation="vertical"
                aria-label={t('resizePane')}
                title={t('resizePaneHint')}
                onPointerDown={(e) =>
                  startPaneResize(e, 'dock', dockWidth, DOCK_WIDTH_MIN, DOCK_WIDTH_MAX, -1, setDockWidth)
                }
                onDoubleClick={() => setDockWidth(DOCK_WIDTH_DEFAULT)}
              />
            )}
            {dockOpen && activeDetail && (
              <NoteRightDock
                detail={activeDetail}
                src={src}
                version={ns.version}
                activeTab={dockTab}
                width={narrow ? undefined : dockWidth}
                mobile={narrow}
                selection={aiSelection}
                pendingWrite={activePending}
                pendingProposedRaw={activePendingProposed}
                onChangeTab={setDockTab}
                onClose={() => setDockOpen(false)}
                onClearSelection={() => setAiSelection(null)}
                onAcceptPending={() => void handleAcceptAllPendingFor(activeDetail)}
                onRejectPending={() => void handleRejectAllPendingFor(activeDetail)}
                onUndoActivity={(uid, aid) => void handleUndoActivity(uid, aid)}
                onOpenNote={(p, opts) => openNote(p, opts)}
                onOpenWikilink={(target, opts) => void handleOpenWikilink(target, opts)}
                onOpenGlobalGraph={() => openNote(GRAPH_TAB_PATH, { newTab: true })}
                onJumpLine={(line) => activePaneRef().current?.jumpToLine(line)}
                onNewLinkedSession={() => dispatchNoteToNewSession(activeDetail, false)}
                onUnlinkSession={async (link) => {
                  try {
                    await notesCall(
                      'notes.links.remove',
                      {
                        id: link.id,
                        vaultId: link.vaultId,
                        path: link.relPath,
                        hostId: link.hostId,
                        sessionId: link.sessionId,
                      },
                      src,
                    );
                  } catch (e) {
                    errorToast(e);
                  }
                }}
                onLinkMention={(hit) => void handleLinkUnlinkedMention(hit)}
                onLinkOutgoingMention={(hit) => void handleLinkOutgoingMention(hit)}
                onBookmarkHeading={(h) => void handleBookmarkHeading(h)}
                onSaveDraft={
                  activePath && isDraftNotePath(activePath) ? () => void handleSaveDraft(activePath) : undefined
                }
              />
            )}
          </div>
        )}
      </div>

      {/* Persistent Note Version History Modal */}
      {historyOpen && activeDetail && (
        <NoteHistoryModal
          title={activeDetail.meta.title}
          loading={historyLoading}
          entries={historyEntries}
          restoringId={restoringId}
          onRestore={(undoId) => void handleRestoreSnapshot(undoId)}
          onClose={() => setHistoryOpen(false)}
        />
      )}

      {/* Notes & AI MCP Settings Modal */}
      {settingsOpen && (
        <NotesSettingsModal
          settings={bootstrap.settings}
          vaults={vaults}
          onUpdateSettings={(patch) => void handleUpdateNoteSettings(patch)}
          onClose={() => setSettingsOpen(false)}
        />
      )}
    </div>
  );
}
