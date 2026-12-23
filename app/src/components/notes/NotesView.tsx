// Plan A Hybrid Notes & Requirements Workspace (`yi-notes`):
// Obsidian workbench skeleton × Notion WYSIWYG block canvas × Yi Console AI Copilot.
// Features: collapsible 48px outer Focus Rail, streamlined Folder Tree + 2x2 Quick Access strip,
// search snippet highlights, full folder/note CRUD, multi-tabs with pinning & reopen,
// Back/Forward history stack, clickable breadcrumbs, side-by-side Dual Split View,
// direct Live/Source/Read mode pill, and a single Unified Tabbed Right Dock (AI / Links / Outline / Graph).

import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore, type CSSProperties } from 'react';
import { useBack } from '../../back';
import { unmapHost } from '../../bots';
import { writeClipboard } from '../../clipboard';
import { addContextRefToChat, extractNoteImageRefs } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import { isImeComposing, isMacPlatform, isPrimaryMod } from '../../keyboard';
import {
  dismissNoteActivity,
  effectiveNotesSrc,
  invalidateNoteAsset,
  listRemoteDesktopSources,
  notesCall,
  openQuickCapture,
  openQuickSwitcher,
  pickLocalFolder,
  refreshNotesBootstrap,
  setNotesSource,
  useNotesState,
  type BacklinkHit,
  type FolderNode,
  type NoteDetail,
  type NoteHistoryEntry,
  type NoteMeta,
  type NotesListResult,
  type NoteStatus,
  type SearchHit,
} from '../../notes';
import { RPC_ERR, rpcErrorCode, rpcErrorDetail } from '../../rpcError';
import { errorToast, navigate, openNewSession, toast, useStore } from '../../store';
import { isHostSession, sessionAgentId, type SessionInfo } from '../../types';
import { isMobile, lsGet, lsSet, timeAgo } from '../../util';
import { Icon } from '../Icon';
import { MOD } from '../Palette';
import { askChoice, askConfirm, askText, openMenu, type MenuItem } from '../Overlay';
import { NoteDocumentPane, type NoteDocumentPaneHandle } from './NoteDocumentPane';
import type { HtmlArtifactMode } from './HtmlArtifactView';
import type { NotebookViewMode } from '../notebook/NotebookView';
import type { NoteEditorMode, NoteSelectionContext } from './NoteEditor';
import { NoteRightDock } from './NoteRightDock';
import { NotesKanban } from './NotesKanban';
import { statusLabel } from './PropertiesPanel';
import { applySingleDiffHunk, computeNoteDiff, rejectSingleDiffHunk, splitFrontmatter } from './noteDiff';
import { buildPromoteSessionBody } from './noteCopilotContext';
import {
  createDraft,
  deriveDraftDefaultSaveTitle,
  deriveDraftTabTitle,
  getDraft,
  getDraftStoreVersion,
  getRememberedDraftPath,
  isDraftNotePath,
  listDraftsForVault,
  removeDraft,
  setRememberedDraftPath,
  stripFrontmatterKeys,
  subscribeDrafts,
  updateDraft,
  type NoteDraft,
} from './noteDrafts';
import {
  ancestorFolders,
  buildNoteTree,
  collectTreeFolderPaths,
  computeMovedNotePath,
  groupNotesByTime,
  type NotesNavMode,
  type NoteTreeFolder,
  type TimeGroupKey,
  type TimelineDensity,
} from './noteNav';
import { highlightSearchMatches } from './noteSearch';
import { BUILTIN_TEMPLATES, discoverVaultTemplates, expandTemplateVars, type NoteTemplateDef } from './noteTemplates';
import {
  closeNoteTab,
  closeOtherNoteTabs,
  closeRightNoteTabs,
  emptyHistory,
  isTrashNotePath,
  mapPathOnRename,
  openNoteTab,
  pruneClosedTabsOnDelete,
  pruneHistoryOnDelete,
  prunePersistedVaultTrash,
  pruneTabsOnDelete,
  pushHistory,
  replacePlainMentionInLine,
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

const t = getT('notes');
const tNb = getT('notebook');

type ScopeFilter =
  | { kind: 'all' }
  | { kind: 'todos' }
  | { kind: 'pinned' }
  | { kind: 'inbox' }
  | { kind: 'trash' }
  | { kind: 'folder'; folder: string }
  | { kind: 'project'; project: string }
  | { kind: 'tag'; tag: string };

export interface NotesViewProps {
  vaultId?: string;
  path?: string;
  src?: string;
  anchor?: string;
}

function useIsNarrow() {
  const [narrow, setNarrow] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 760px)').matches
      : isMobile(),
  );
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 760px)');
    const sync = () => setNarrow(mq.matches);
    sync();
    mq.addEventListener('change', sync);
    return () => mq.removeEventListener('change', sync);
  }, []);
  return narrow;
}

function flattenFolders(nodes: FolderNode[], prefix = ''): { path: string; label: string; count: number }[] {
  const out: { path: string; label: string; count: number }[] = [];
  for (const n of nodes) {
    out.push({ path: n.path, label: prefix ? `${prefix} / ${n.name}` : n.name, count: n.noteCount });
    if (n.children.length) out.push(...flattenFolders(n.children, prefix ? `${prefix} / ${n.name}` : n.name));
  }
  return out;
}

const STATUS_DOT: Record<string, string> = {
  todo: 'dot-todo',
  in_progress: 'dot-progress',
  in_review: 'dot-review',
  done: 'dot-done',
  archived: 'dot-archived',
};

const WORKSPACE_STATE_KEY = 'notes-workspace-state-v2';

const LIST_WIDTH_DEFAULT = 256;
const LIST_WIDTH_MIN = 200;
const LIST_WIDTH_MAX = 460;
const DOCK_WIDTH_DEFAULT = 356;
const DOCK_WIDTH_MIN = 270;
const DOCK_WIDTH_MAX = 640;
const EDITOR_MIN_WIDTH = 340;

const clampNum = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, Math.round(v)));
const NOTE_DRAG_MIME = 'application/x-yi-note-path';

interface PersistedWorkspaceState {
  vaultId?: string;
  scope?: ScopeFilter;
  sort?: 'updated' | 'created' | 'title';
  navMode?: NotesNavMode;
  timelineDensity?: TimelineDensity;
  expandedFolders?: string[];
  pinnedOpen?: boolean;
  tagsOpen?: boolean;
  listCollapsed?: boolean;
  dockOpen?: boolean;
  dockTab?: NoteDockTab;
  dockWidth?: number;
  wideCanvas?: boolean;
  listWidth?: number;
  splitOpen?: boolean;
  splitRatio?: number;
  lastPathByVault?: Record<string, string>;
  tabsByVault?: Record<string, NoteTab[]>;
  secondaryPathByVault?: Record<string, string>;
}

let lastMobileDetailOpen = false;

function isValidScope(s: unknown): s is ScopeFilter {
  if (!s || typeof s !== 'object') return false;
  const k = (s as { kind?: unknown }).kind;
  if (k === 'all' || k === 'todos' || k === 'pinned' || k === 'inbox' || k === 'trash') return true;
  if (k === 'folder') return typeof (s as { folder?: unknown }).folder === 'string';
  if (k === 'project') return typeof (s as { project?: unknown }).project === 'string';
  if (k === 'tag') return typeof (s as { tag?: unknown }).tag === 'string';
  return false;
}

function readWorkspaceState(): PersistedWorkspaceState {
  const raw = lsGet<PersistedWorkspaceState | null>(WORKSPACE_STATE_KEY, null);
  if (!raw || typeof raw !== 'object') return {};
  const out: PersistedWorkspaceState = {};
  if (typeof raw.vaultId === 'string' && raw.vaultId) out.vaultId = raw.vaultId;
  if (isValidScope(raw.scope)) out.scope = raw.scope;
  if (raw.sort === 'updated' || raw.sort === 'created' || raw.sort === 'title') out.sort = raw.sort;
  if (raw.navMode === 'tree' || raw.navMode === 'timeline') out.navMode = raw.navMode;
  if (raw.timelineDensity === 'card' || raw.timelineDensity === 'compact') out.timelineDensity = raw.timelineDensity;
  if (Array.isArray(raw.expandedFolders)) {
    out.expandedFolders = raw.expandedFolders.filter((x): x is string => typeof x === 'string' && x.length > 0);
  }
  if (typeof raw.pinnedOpen === 'boolean') out.pinnedOpen = raw.pinnedOpen;
  if (typeof raw.tagsOpen === 'boolean') out.tagsOpen = raw.tagsOpen;
  if (typeof raw.listCollapsed === 'boolean') out.listCollapsed = raw.listCollapsed;
  if (typeof raw.dockOpen === 'boolean') out.dockOpen = raw.dockOpen;
  if (raw.dockTab === 'ai' || raw.dockTab === 'links' || raw.dockTab === 'outline' || raw.dockTab === 'graph') {
    out.dockTab = raw.dockTab;
  }
  if (typeof raw.wideCanvas === 'boolean') out.wideCanvas = raw.wideCanvas;
  if (typeof raw.splitOpen === 'boolean') out.splitOpen = raw.splitOpen;
  if (typeof raw.splitRatio === 'number' && Number.isFinite(raw.splitRatio)) {
    out.splitRatio = Math.max(0.28, Math.min(0.72, raw.splitRatio));
  }
  if (typeof raw.listWidth === 'number' && Number.isFinite(raw.listWidth)) {
    out.listWidth = clampNum(raw.listWidth, LIST_WIDTH_MIN, LIST_WIDTH_MAX);
  }
  if (typeof raw.dockWidth === 'number' && Number.isFinite(raw.dockWidth)) {
    out.dockWidth = clampNum(raw.dockWidth, DOCK_WIDTH_MIN, DOCK_WIDTH_MAX);
  }
  if (raw.lastPathByVault && typeof raw.lastPathByVault === 'object') {
    const clean: Record<string, string> = {};
    for (const [k, v] of Object.entries(raw.lastPathByVault)) {
      if (typeof v === 'string' && v && !isDraftNotePath(v)) clean[k] = v;
    }
    out.lastPathByVault = clean;
  }
  if (raw.secondaryPathByVault && typeof raw.secondaryPathByVault === 'object') {
    const clean: Record<string, string> = {};
    for (const [k, v] of Object.entries(raw.secondaryPathByVault)) {
      if (typeof v === 'string' && v && !isDraftNotePath(v)) clean[k] = v;
    }
    out.secondaryPathByVault = clean;
  }
  if (raw.tabsByVault && typeof raw.tabsByVault === 'object') {
    const clean: Record<string, NoteTab[]> = {};
    for (const [k, v] of Object.entries(raw.tabsByVault)) {
      if (Array.isArray(v)) {
        clean[k] = v
          .filter(
            (item): item is NoteTab =>
              Boolean(
                item &&
                  typeof item === 'object' &&
                  typeof (item as NoteTab).path === 'string' &&
                  (item as NoteTab).path &&
                  !isDraftNotePath((item as NoteTab).path),
              ),
          )
          .map((item) => ({ path: item.path, pinned: Boolean(item.pinned) }));
      }
    }
    out.tabsByVault = clean;
  }
  return out;
}

function writeWorkspaceState(updater: (cur: PersistedWorkspaceState) => PersistedWorkspaceState) {
  lsSet(WORKSPACE_STATE_KEY, updater(readWorkspaceState()));
}

function renderHighlightedText(text: string, query: string) {
  const parts = highlightSearchMatches(text, query);
  return parts.map((p, idx) =>
    p.hit ? (
      <mark key={idx} className="nl-search-hit">
        {p.text}
      </mark>
    ) : (
      <span key={idx}>{p.text}</span>
    ),
  );
}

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
  const [sort, setSort] = useState<'updated' | 'created' | 'title'>(savedWs.sort ?? 'updated');
  const [navMode, setNavMode] = useState<NotesNavMode>(savedWs.navMode ?? 'tree');
  const [timelineDensity, setTimelineDensity] = useState<TimelineDensity>(savedWs.timelineDensity ?? 'card');
  const [expandedFolders, setExpandedFolders] = useState<string[]>(savedWs.expandedFolders ?? []);
  const didSeedExpandedRef = useRef<boolean>(savedWs.expandedFolders !== undefined);
  const [pinnedOpen, setPinnedOpen] = useState<boolean>(savedWs.pinnedOpen ?? true);
  const [tagsOpen, setTagsOpen] = useState<boolean>(savedWs.tagsOpen ?? true);
  const [draggedNotePath, setDraggedNotePath] = useState<string | null>(null);
  const [dropTargetFolder, setDropTargetFolder] = useState<string | null>(null);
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
  const [draggingPane, setDraggingPane] = useState<'list' | 'dock' | 'split' | null>(null);
  const [mobileDetailOpen, setMobileDetailOpen] = useState<boolean>(
    Boolean(initPath) || (lastMobileDetailOpen && Boolean(initialPrimaryPath)),
  );

  // Modals & AI state
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [historyLoading, setHistoryLoading] = useState(false);
  const [historyEntries, setHistoryEntries] = useState<NoteHistoryEntry[]>([]);
  const [restoringId, setRestoringId] = useState<string | null>(null);
  const [emptyingTrashKeys, setEmptyingTrashKeys] = useState<string[]>([]);
  const emptyingTrashKeysRef = useRef<Set<string>>(new Set());
  const [aiSelection, setAiSelection] = useState<NoteSelectionContext | null>(null);
  const [pendingOverrides, setPendingOverrides] = useState<Record<string, string>>({});
  const partialPendingEtagsRef = useRef<Record<string, string>>({});

  const splitRef = useRef<HTMLDivElement>(null);
  const panesRowRef = useRef<HTMLDivElement>(null);
  const nlScrollRef = useRef<HTMLDivElement>(null);
  const primaryPaneRef = useRef<NoteDocumentPaneHandle>(null);
  const secondaryPaneRef = useRef<NoteDocumentPaneHandle>(null);
  const paneResizeCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => paneResizeCleanupRef.current?.(), []);

  const effectiveSplit = splitOpen && !narrow;
  const activeDetail = effectiveSplit && activePane === 'secondary' ? secondaryDetail ?? primaryDetail : primaryDetail;
  const activePath = effectiveSplit && activePane === 'secondary' ? secondaryPath ?? primaryPath : primaryPath;

  const activePaneRef = () => (effectiveSplit && activePane === 'secondary' ? secondaryPaneRef : primaryPaneRef);

  const isConflictError = (e: unknown) =>
    rpcErrorCode(e) === RPC_ERR.CONFLICT || rpcErrorDetail(e)?.key === 'notes.conflict';

  useBack(settingsOpen, () => setSettingsOpen(false));
  useBack(historyOpen, () => setHistoryOpen(false));
  useBack(dockOpen && narrow, () => setDockOpen(false));
  useBack(mobileDetailOpen && !dockOpen, () => setMobileDetailOpen(false));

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
    }
  }, [initPath]);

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
        const savedTabsForPersist = tabs.filter((tb) => !isDraftNotePath(tb.path));
        if (primaryPath && !isDraftNotePath(primaryPath)) nextLast[vk] = primaryPath;
        else if (!primaryPath || !savedTabsForPersist.some((tb) => tb.path === nextLast[vk])) delete nextLast[vk];
        if (secondaryPath && !isDraftNotePath(secondaryPath)) nextSec[vk] = secondaryPath;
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
    if (!activePath || isDraftNotePath(activePath)) return;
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

  // Debounced full-text search preserving snippets for highlight rendering
  useEffect(() => {
    const q = query.trim();
    if (!q) {
      setSearchHits(null);
      return;
    }
    let alive = true;
    const timer = window.setTimeout(async () => {
      try {
        const res = await notesCall<{ hits: SearchHit[] }>('notes.search', { vaultId, query: q, limit: 50 }, src);
        if (alive) setSearchHits(res.hits ?? []);
      } catch {
        if (alive) setSearchHits([]);
      }
    }, 140);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [query, vaultId, src, ns.version]);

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

  // Prune stale tab paths only when a fresh full-vault index arrives for the active (src, vaultId)
  // after the last local create/rename/vault-switch mutation. Keep only live in-memory drafts.
  useEffect(() => {
    if (!vaultIndex || vaultIndex.src !== src || vaultIndex.vaultId !== vaultId) return;
    if (vaultIndex.gen <= lastLocalMutationGenRef.current) return;
    const valid = new Set(vaultIndex.notes.map((n) => n.path));
    const isAlive = (p: string) => (isDraftNotePath(p) ? Boolean(getDraft(p)) : valid.has(p));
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
      opts?: { newTab?: boolean; pane?: NotePaneId; skipHistory?: boolean; inSplit?: boolean },
    ) => {
      if (displayMode === 'kanban') {
        setDisplayMode('notes');
        lsSet('notes-view-mode', 'notes');
      }
      suppressAutoSelectRef.current = true;
      setAiSelection(null);
      setMobileDetailOpen(true);

      if (opts?.inSplit && !narrow) {
        setSplitOpen(true);
        if (!opts.skipHistory) setSecondaryHistory((h) => pushHistory(h, secondaryPath, path));
        setSecondaryPath(path);
        setActivePane('secondary');
        setTabs((cur) => openNoteTab(cur, path, { inNewTab: true }));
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
      } else {
        if (!opts?.skipHistory) setPrimaryHistory((h) => pushHistory(h, primaryPath, path));
        setPrimaryPath(path);
        setTabs((cur) => openNoteTab(cur, path, { inNewTab: true }));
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
    (fromPath: string, toPath: string, isFolder: boolean) => {
      const gen = ++indexGenRef.current;
      lastLocalMutationGenRef.current = gen;
      setTabs((cur) => rewriteTabsOnRename(cur, fromPath, toPath, isFolder));
      setPrimaryPath((cur) => (cur ? mapPathOnRename(cur, fromPath, toPath, isFolder) : cur));
      setSecondaryPath((cur) => (cur ? mapPathOnRename(cur, fromPath, toPath, isFolder) : cur));
      setPrimaryHistory((cur) => rewriteHistoryOnRename(cur, fromPath, toPath, isFolder));
      setSecondaryHistory((cur) => rewriteHistoryOnRename(cur, fromPath, toPath, isFolder));
      setVaultIndex((cur) => {
        if (!cur || cur.src !== src || cur.vaultId !== vaultId) return cur;
        return {
          ...cur,
          gen,
          notes: cur.notes.map((n) => {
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

  const handleSaveDraft = useCallback(
    async (draftId: string, opts?: { closeAfterSave?: boolean }): Promise<string | null> => {
      if (savingDraftRef.current.has(draftId)) return null;
      const draft = getDraft(draftId);
      if (!draft) return null;

      // Acquire re-entrancy lock BEFORE askText so double-clicks / duplicate Ctrl+S cannot stack modals
      savingDraftRef.current.add(draftId);
      setSavingDraftIds(Array.from(savingDraftRef.current));
      try {
        let title = draft.title.replace(/\r?\n/g, ' ').trim();
        let folderOverride: string | null = null;
        if (!title) {
          const suggested = deriveDraftDefaultSaveTitle(draft, t('draftUntitledPrefix'));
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
            title = segments.pop()!;
            const prefix = segments.join('/');
            folderOverride = draft.folder ? `${draft.folder}/${prefix}` : prefix;
          } else {
            title = segments[0];
          }
        }

        const latest = getDraft(draftId);
        if (!latest) return null;
        const targetFolder = folderOverride ?? latest.folder;

        // Pass `raw` directly so horizontal `---` rules and custom Source-mode YAML comments/nesting are preserved losslessly
        let sentRaw = latest.raw;
        const res = await notesCall<{ note: NoteDetail }>(
          'notes.create',
          {
            vaultId: latest.vaultId,
            folder: targetFolder,
            title,
            raw: sentRaw,
          },
          latest.src,
        );
        let savedNote = res.note;
        const savedPath = savedNote.meta.path;

        // Flush any edits made while `notes.create` was in flight so no keystrokes are silently dropped
        for (let pass = 0; pass < 5; pass++) {
          const curDraft = getDraft(draftId);
          if (!curDraft || curDraft.raw === sentRaw) break;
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
          sentRaw = nextRaw;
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
    [expandFolderPath, registerLocalNote, removeTabImmediately, propagatePathRename],
  );

  const handleCloseTab = useCallback(
    async (targetPath: string) => {
      if (isDraftNotePath(targetPath)) {
        if (savingDraftRef.current.has(targetPath)) return;
        const draft = getDraft(targetPath);
        if (!draft) {
          removeTabImmediately(targetPath);
          return;
        }
        const title = deriveDraftTabTitle(draft, t('draftUntitledPrefix'));
        const choice = await askChoice({
          title: t('draftCloseTitle', { title }),
          message: t('draftCloseMessage'),
          primaryText: t('draftSaveBtn'),
          secondaryText: t('draftDontSave'),
          secondaryDanger: true,
        });
        if (choice === 'cancel') return;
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
    [handleSaveDraft, removeTabImmediately],
  );

  const handleBulkCloseTabs = useCallback(
    async (mode: 'others' | 'right', anchorPath: string) => {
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
            ? t('draftCloseTitle', { title: deriveDraftTabTitle(closingDrafts[0], t('draftUntitledPrefix')) })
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
    [handleSaveDraft],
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
  }, [splitOpen, primaryPath, secondaryPath, primaryHistory, secondaryHistory]);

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
        if (!activeIsHtml && k === 'f' && !e.shiftKey && !e.altKey) {
          e.preventDefault();
          activePaneRef().current?.openFind(false);
          return;
        }
        if (
          !activeIsNotebook &&
          !activeIsHtml &&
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
        setEditorMode((cur) => {
          const next: NoteEditorMode = cur === 'live' ? 'source' : 'live';
          lsSet('notes-ed-mode', next);
          return next;
        });
      } else if (k === 'j' && !e.shiftKey && !hasModal) {
        e.preventDefault();
        toggleRightDock('ai');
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
  }, [activeDetail, activePath, effectiveSplit, activePane, primaryHistory, secondaryHistory, handleStepBack, handleStepForward, handleCloseTab, toggleRightDock, handleReopenClosedTab, handleSaveDraft]);

  const toggleFolderExpanded = useCallback((folderPath: string) => {
    setExpandedFolders((cur) =>
      cur.includes(folderPath) ? cur.filter((p) => p !== folderPath) : [...cur, folderPath],
    );
  }, []);

  const revealActiveNoteInTree = useCallback(() => {
    if (!activePath || isDraftNotePath(activePath)) return;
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

  // Unsaved in-memory draft creation (for +, Explorer +, Folder +, Mobile FAB, and Templates)
  const openNewDraft = useCallback(
    (opts?: {
      folder?: string;
      title?: string;
      body?: string;
      properties?: Record<string, unknown>;
      frontmatterPrefix?: string;
    }) => {
      const folder = opts?.folder !== undefined ? opts.folder : scope.kind === 'folder' ? scope.folder : '';
      let properties: Record<string, unknown> | undefined = opts?.properties;
      if (properties === undefined) {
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
        folder,
        title: opts?.title ?? '',
        body: opts?.body ?? '',
        properties,
        frontmatterPrefix: opts?.frontmatterPrefix,
      });
      setFocusTitleSignal({ path: draft.id, seq: Date.now() });
      setActivePane('primary');
      openNote(draft.id, { newTab: true, pane: 'primary' });
    },
    [scope, src, vaultId, openNote],
  );

  const handleInstantCreate = (folderOverride?: string) => {
    openNewDraft({ folder: folderOverride });
  };

  const handleCreateNotebook = async (folderOverride?: string) => {
    try {
      const folder = folderOverride ?? (scope.kind === 'folder' ? scope.folder : '');
      if (scope.kind === 'trash') setScope({ kind: 'all' });
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        { vaultId, folder, title: t('newNotebookTitle'), docKind: 'notebook' },
        src,
      );
      if (folder) expandFolderPath(folder);
      registerLocalNote(res.note.meta);
      setFocusTitleSignal({ path: res.note.meta.path, seq: Date.now() });
      setActivePane('primary');
      openNote(res.note.meta.path, { newTab: true, pane: 'primary' });
    } catch (e) {
      errorToast(e);
    }
  };

  const handleCreateHtml = async (folderOverride?: string) => {
    try {
      const folder = folderOverride ?? (scope.kind === 'folder' ? scope.folder : '');
      if (scope.kind === 'trash') setScope({ kind: 'all' });
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        { vaultId, folder, title: t('newHtmlTitle'), docKind: 'html' },
        src,
      );
      if (folder) expandFolderPath(folder);
      registerLocalNote(res.note.meta);
      setFocusTitleSignal({ path: res.note.meta.path, seq: Date.now() });
      setActivePane('primary');
      openNote(res.note.meta.path, { newTab: true, pane: 'primary' });
    } catch (e) {
      errorToast(e);
    }
  };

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

  const openTemplatesMenu = (e: React.MouseEvent) => {
    const items: (MenuItem | '-')[] = [];
    if (vaultTemplates.length > 0) {
      for (const vt of vaultTemplates) {
        items.push({
          label: vt.customLabel ?? vt.id,
          icon: 'template',
          run: () => void handleCreateFromTemplate(vt),
        });
      }
      items.push('-');
    }
    const builtinLabel = (id: string) => {
      switch (id) {
        case 'blank':
          return t('tplBlank');
        case 'prd':
          return t('tplPrd');
        case 'daily':
          return t('tplDaily');
        case 'meeting':
          return t('tplMeeting');
        case 'adr':
          return t('tplAdr');
        default:
          return id;
      }
    };
    const builtinDesc = (id: string) => {
      switch (id) {
        case 'blank':
          return t('tplBlankDesc');
        case 'prd':
          return t('tplPrdDesc');
        case 'daily':
          return t('tplDailyDesc');
        case 'meeting':
          return t('tplMeetingDesc');
        case 'adr':
          return t('tplAdrDesc');
        default:
          return undefined;
      }
    };
    for (const bt of BUILTIN_TEMPLATES) {
      items.push({
        label: builtinLabel(bt.id),
        hint: builtinDesc(bt.id),
        icon: bt.icon,
        run: () => void handleCreateFromTemplate(bt),
      });
    }
    openMenu(e, items);
  };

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

  const handleCreateFolder = async (parentFolder = ''): Promise<string | null> => {
    const raw = (
      await askText({
        title: parentFolder ? t('newSubfolderTitle', { folder: parentFolder }) : t('newFolder'),
        placeholder: t('newFolderPrompt'),
      })
    )?.trim();
    if (!raw) return null;
    const cleanChild = raw.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
    if (!cleanChild) return null;
    const targetPath = parentFolder ? `${parentFolder}/${cleanChild}` : cleanChild;
    try {
      const res = await notesCall<{ folder: string; created: boolean }>(
        'notes.folder.create',
        { vaultId, path: targetPath },
        src,
      );
      expandFolderPath(res.folder);
      if (scope.kind === 'trash') setScope({ kind: 'all' });
      setNavMode('tree');
      await loadList(false);
      toast(t('folderCreated', { folder: res.folder }));
      return res.folder;
    } catch (e) {
      errorToast(e);
      return null;
    }
  };

  const handleRenameFolder = async (folder: NoteTreeFolder) => {
    const next = (
      await askText({
        title: t('renameFolder'),
        value: folder.path,
        placeholder: t('renameFolderPrompt'),
      })
    )?.trim();
    if (!next || next === folder.path) return;
    await primaryPaneRef.current?.flushPendingSaveAsync();
    await secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      const res = await notesCall<{ fromFolder: string; toFolder: string; movedNotes: number; updatedLinks: number }>(
        'notes.folder.rename',
        { vaultId, fromPath: folder.path, toPath: next, updateLinks: true },
        src,
      );
      propagatePathRename(res.fromFolder, res.toFolder, true);
      expandFolderPath(res.toFolder);
      if (scope.kind === 'folder' && scope.folder === res.fromFolder) {
        setScope({ kind: 'folder', folder: res.toFolder });
      }
      await loadList(false);
      toast(
        res.updatedLinks > 0
          ? t('folderRenamedWithLinks', { folder: res.toFolder, count: res.updatedLinks })
          : t('folderRenamed', { folder: res.toFolder }),
      );
    } catch (e) {
      errorToast(e);
    }
  };

  const handleDeleteFolder = async (folder: NoteTreeFolder) => {
    if (!(await askConfirm({ title: t('deleteFolderConfirm', { folder: folder.path }), danger: true }))) return;
    await primaryPaneRef.current?.flushPendingSaveAsync();
    await secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      await notesCall('notes.folder.delete', { vaultId, path: folder.path, permanent: false }, src);
      const pruned = pruneTabsOnDelete(tabs, primaryPath, folder.path, true);
      if (!pruned.activePath) {
        suppressAutoSelectRef.current = true;
        setMobileDetailOpen(false);
      }
      setTabs(pruned.tabs);
      setPrimaryPath(pruned.activePath);
      if (secondaryPath && secondaryPath.startsWith(`${folder.path}/`)) {
        setSecondaryPath(null);
        setSplitOpen(false);
        setActivePane('primary');
      }
      if (scope.kind === 'folder' && (scope.folder === folder.path || scope.folder.startsWith(`${folder.path}/`))) {
        setScope({ kind: 'all' });
      }
      // Reset any open drafts targeting the deleted folder back to vault root
      for (const d of listDraftsForVault(src, vaultId)) {
        if (d.folder === folder.path || d.folder.startsWith(`${folder.path}/`)) {
          updateDraft(d.id, (cur) => ({ ...cur, folder: '' }));
        }
      }
      await loadList(false);
      toast(t('folderDeleted', { folder: folder.path }));
    } catch (e) {
      errorToast(e);
    }
  };

  const handleMoveNote = async (fromPath: string, targetFolder: string) => {
    const toPath = computeMovedNotePath(fromPath, targetFolder);
    if (!toPath) return;
    await primaryPaneRef.current?.flushPendingSaveAsync();
    await secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      const res = await notesCall<{ note: NoteDetail; updatedLinks: number }>(
        'notes.rename',
        { vaultId, fromPath, toPath, updateLinks: true },
        src,
      );
      propagatePathRename(fromPath, res.note.meta.path, false);
      if (targetFolder) expandFolderPath(targetFolder);
      const destLabel = targetFolder || t('vaultRoot');
      toast(
        res.updatedLinks > 0
          ? t('movedNoteWithLinks', { folder: destLabel, count: res.updatedLinks })
          : t('movedNote', { folder: destLabel }),
      );
    } catch (e) {
      errorToast(e);
    }
  };

  const handleRenameNotePrompt = async (meta: NoteMeta) => {
    const next = (await askText({ title: t('renameNote'), value: meta.path, placeholder: t('renamePrompt') }))?.trim();
    if (!next || next === meta.path) return;
    await primaryPaneRef.current?.flushPendingSaveAsync();
    await secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      const res = await notesCall<{ note: NoteDetail; updatedLinks: number }>(
        'notes.rename',
        { vaultId: meta.vaultId, fromPath: meta.path, toPath: next, updateLinks: true },
        src,
      );
      propagatePathRename(meta.path, res.note.meta.path, false);
      toast(t('renamedNote', { count: res.updatedLinks }));
    } catch (e) {
      errorToast(e);
    }
  };

  const handleDuplicateNote = async (meta: NoteMeta) => {
    await primaryPaneRef.current?.flushPendingSaveAsync();
    await secondaryPaneRef.current?.flushPendingSaveAsync();
    try {
      const res = await notesCall<{ note: NoteDetail }>('notes.duplicate', { vaultId: meta.vaultId, path: meta.path }, src);
      registerLocalNote(res.note.meta);
      toast(t('duplicatedNote', { title: res.note.meta.title }));
      openNote(res.note.meta.path, { newTab: true, pane: 'primary' });
    } catch (e) {
      errorToast(e);
    }
  };

  const handleDelete = async (meta: NoteMeta, permanent = false) => {
    if (permanent && !(await askConfirm({ title: t('deletePermanentConfirm', { title: meta.title }), danger: true }))) {
      return;
    }
    // Cancel any debounced autosave targeting this note before deleting it so it won't fire notes.save after deletion
    primaryPaneRef.current?.cancelPendingSave(meta.path);
    secondaryPaneRef.current?.cancelPendingSave(meta.path);
    try {
      const res = await notesCall<{ undoId?: string }>(
        'notes.delete',
        { vaultId: meta.vaultId, path: meta.path, permanent },
        src,
      );
      const pruned = pruneTabsOnDelete(tabs, primaryPath, meta.path, false);
      if (!pruned.activePath) suppressAutoSelectRef.current = true;
      setTabs(pruned.tabs);
      setPrimaryPath(pruned.activePath);
      if (secondaryPath === meta.path) {
        setSecondaryPath(null);
        setSplitOpen(false);
        setActivePane('primary');
      }
      if (!pruned.activePath) setMobileDetailOpen(false);
      if (!permanent && res.undoId) {
        const uid = res.undoId;
        toast(t('movedToTrash', { title: meta.title }), 'info', {
          label: t('undo'),
          run: () => {
            void notesCall('notes.undo', { undoId: uid }, src).then(() => toast(t('undone')), errorToast);
          },
        });
      }
    } catch (e) {
      errorToast(e);
    }
  };

  const handleRestore = async (meta: NoteMeta) => {
    try {
      await notesCall('notes.restore', { vaultId, path: meta.path }, src);
      toast(t('restoredNote', { title: meta.title }));
    } catch (e) {
      errorToast(e);
    }
  };

  const trashCount = listData?.counts.trash ?? 0;
  const activeVaultKey = `${src}::${vaultId}`;
  const emptyingTrash = emptyingTrashKeys.includes(activeVaultKey);
  const loadListRef = useRef(loadList);
  loadListRef.current = loadList;

  const handleEmptyTrash = async () => {
    const targetVaultId = vaultId;
    const targetSrc = src;
    const targetVaultKey = `${targetSrc}::${targetVaultId}`;
    if (emptyingTrashKeysRef.current.has(targetVaultKey) || trashCount <= 0) return;
    const vaultName = activeVault?.name ?? t('defaultVault');
    const ok = await askConfirm({
      title: t('emptyTrashConfirmTitle'),
      message: t('emptyTrashConfirmMessage', { vault: vaultName, count: trashCount }),
      okText: t('emptyTrash'),
      danger: true,
    });
    if (!ok || emptyingTrashKeysRef.current.has(targetVaultKey)) return;
    emptyingTrashKeysRef.current.add(targetVaultKey);
    setEmptyingTrashKeys(Array.from(emptyingTrashKeysRef.current));
    try {
      primaryPaneRef.current?.discardPendingSave(isTrashNotePath, { vaultId: targetVaultId, src: targetSrc });
      secondaryPaneRef.current?.discardPendingSave(isTrashNotePath, { vaultId: targetVaultId, src: targetSrc });
      const res = await notesCall<{ emptied: boolean; deletedNotes: number }>(
        'notes.trash.empty',
        { vaultId: targetVaultId },
        targetSrc,
      );
      const stillOnTargetVault = srcRef.current === targetSrc && vaultIdRef.current === targetVaultId;
      if (stillOnTargetVault) {
        const pruned = pruneTabsOnDelete(tabsRef.current, primaryPathRef.current, '.trash', true);
        if (!pruned.activePath) {
          suppressAutoSelectRef.current = true;
          setMobileDetailOpen(false);
        }
        setTabs(pruned.tabs);
        setPrimaryPath(pruned.activePath);
        if (isTrashNotePath(secondaryPathRef.current)) {
          setSecondaryPath(null);
          setSplitOpen(false);
          setActivePane('primary');
        }
        setClosedTabs((prev) => pruneClosedTabsOnDelete(prev, '.trash', true));
        setPrimaryHistory((prev) => pruneHistoryOnDelete(prev, '.trash', true));
        setSecondaryHistory((prev) => pruneHistoryOnDelete(prev, '.trash', true));
        await loadListRef.current(false);
      } else {
        writeWorkspaceState((cur) => prunePersistedVaultTrash(cur, targetVaultKey));
      }
      toast(t('trashEmptied', { count: res.deletedNotes }));
    } catch (e) {
      errorToast(e);
    } finally {
      emptyingTrashKeysRef.current.delete(targetVaultKey);
      setEmptyingTrashKeys(Array.from(emptyingTrashKeysRef.current));
    }
  };

  const handleOpenDaily = async () => {
    try {
      const res = await notesCall<{ note: NoteDetail }>('notes.daily', { vaultId }, src);
      registerLocalNote(res.note.meta);
      setScope({ kind: 'all' });
      openNote(res.note.meta.path, { newTab: true, pane: 'primary' });
    } catch (e) {
      errorToast(e);
    }
  };

  const handleOpenWikilink = async (target: string, opts?: { newTab?: boolean }, pane?: NotePaneId) => {
    const rawTarget = target.trim();
    if (!rawTarget) return;
    // Strip optional Obsidian `#Heading` or `#^block` anchor before resolving or creating the target note
    const hashIdx = rawTarget.indexOf('#');
    const pageTarget = (hashIdx >= 0 ? rawTarget.slice(0, hashIdx) : rawTarget).trim();
    if (!pageTarget) return;
    const clean = pageTarget.toLowerCase();
    const cleanNoMd = clean.replace(/\.md$/, '');
    const paneDetail = pane === 'secondary' ? secondaryDetail : pane === 'primary' ? primaryDetail : activeDetail;

    // 1. Prefer backend-resolved outlink path from the active note detail
    const resolvedOutlink = paneDetail?.outlinks.find((o) => {
      if (!o.resolvedPath) return false;
      const ot = o.target.split('#')[0].trim().toLowerCase();
      return ot === clean || ot.replace(/\.md$/, '') === cleanNoMd;
    });
    if (resolvedOutlink?.resolvedPath) {
      openNote(resolvedOutlink.resolvedPath, { newTab: opts?.newTab, pane });
      return;
    }

    // 2. Match against the full unfiltered vault index (falls back to a fresh vault list if not hydrated yet)
    const matchIn = (notes: readonly NoteMeta[]) =>
      notes.find(
        (n) =>
          !n.inTrash &&
          (n.title.toLowerCase() === clean ||
            n.path.toLowerCase() === clean ||
            n.path.toLowerCase().replace(/\.md$/, '') === cleanNoMd),
      );
    let pool = vaultAllNotes;
    let hit = matchIn(pool);
    if (!hit && (!vaultIndex || vaultIndex.src !== src || vaultIndex.vaultId !== vaultId)) {
      try {
        const fresh = await notesCall<NotesListResult>('notes.list', { vaultId, sort: 'updated' }, src);
        pool = fresh.notes;
        hit = matchIn(pool);
      } catch {
        // Proceed to creation only if lookup failed
      }
    }
    if (hit) {
      openNote(hit.path, { newTab: opts?.newTab, pane });
      return;
    }

    try {
      const normalized = pageTarget.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '').replace(/\.md$/i, '');
      const slashIdx = normalized.lastIndexOf('/');
      const folder = slashIdx > 0 ? normalized.slice(0, slashIdx) : undefined;
      const title = slashIdx >= 0 ? normalized.slice(slashIdx + 1).trim() : normalized;
      if (!title) return;
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        { vaultId, ...(folder ? { folder } : {}), title, openIfExists: true },
        src,
      );
      registerLocalNote(res.note.meta);
      openNote(res.note.meta.path, { newTab: opts?.newTab, pane });
    } catch (e) {
      errorToast(e);
    }
  };

  const handleLinkUnlinkedMention = async (hit: BacklinkHit) => {
    if (!activeDetail) return;
    const title = activeDetail.meta.title;
    try {
      // Flush any unsaved drafts across both split panes before editing the source note on disk
      await Promise.all([
        primaryPaneRef.current?.flushPendingSaveAsync(),
        secondaryPaneRef.current?.flushPendingSaveAsync(),
      ]);
      const srcNote = await notesCall<NoteDetail>('notes.get', { vaultId, path: hit.sourcePath }, src);
      const lines = srcNote.raw.split('\n');
      const idx = Math.max(0, Math.min(lines.length - 1, hit.line - 1));
      const replaced = replacePlainMentionInLine(lines[idx], title);
      if (replaced === null) {
        toast(t('noUnlinkedMentions'));
        return;
      }
      lines[idx] = replaced;
      await notesCall(
        'notes.save',
        { vaultId, path: hit.sourcePath, raw: lines.join('\n'), expectedEtag: srcNote.meta.etag },
        src,
      );
      toast(t('linkedMentionDone', { title: hit.sourceTitle }));
      primaryPaneRef.current?.reload(false);
      secondaryPaneRef.current?.reload(false);
    } catch (e) {
      errorToast(e);
    }
  };

  // Pane & split resizer
  const startPaneResize = (
    e: React.MouseEvent,
    pane: 'list' | 'dock',
    startW: number,
    minW: number,
    maxW: number,
    dir: 1 | -1,
    apply: (w: number) => void,
  ) => {
    if (narrow) return;
    e.preventDefault();
    paneResizeCleanupRef.current?.();
    const startX = e.clientX;
    const splitW = splitRef.current?.getBoundingClientRect().width ?? window.innerWidth;
    const otherW = (pane !== 'list' && !listCollapsed ? listWidth : 0) + (pane !== 'dock' && dockOpen && activeDetail ? dockWidth : 0);
    const dynamicMax = Math.max(minW, Math.min(maxW, splitW - otherW - EDITOR_MIN_WIDTH));

    setDraggingPane(pane);
    document.body.classList.add('resizing');

    const onMove = (ev: MouseEvent) => {
      const delta = (ev.clientX - startX) * dir;
      apply(clampNum(startW + delta, minW, dynamicMax));
    };
    const cleanup = () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', cleanup);
      window.removeEventListener('blur', cleanup);
      document.body.classList.remove('resizing');
      setDraggingPane(null);
      if (paneResizeCleanupRef.current === cleanup) paneResizeCleanupRef.current = null;
    };
    paneResizeCleanupRef.current = cleanup;
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', cleanup);
    window.addEventListener('blur', cleanup);
  };

  const startSplitRatioResize = (e: React.MouseEvent) => {
    if (narrow || !panesRowRef.current) return;
    e.preventDefault();
    paneResizeCleanupRef.current?.();
    const rect = panesRowRef.current.getBoundingClientRect();
    if (rect.width <= 0) return;

    setDraggingPane('split');
    document.body.classList.add('resizing');

    const onMove = (ev: MouseEvent) => {
      const ratio = (ev.clientX - rect.left) / rect.width;
      setSplitRatio(Math.max(0.28, Math.min(0.72, ratio)));
    };
    const cleanup = () => {
      window.removeEventListener('mousemove', onMove);
      window.removeEventListener('mouseup', cleanup);
      window.removeEventListener('blur', cleanup);
      document.body.classList.remove('resizing');
      setDraggingPane(null);
      if (paneResizeCleanupRef.current === cleanup) paneResizeCleanupRef.current = null;
    };
    paneResizeCleanupRef.current = cleanup;
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', cleanup);
    window.addEventListener('blur', cleanup);
  };

  // Vault management
  const handleMountVault = async () => {
    let dir = !src ? await pickLocalFolder() : null;
    if (!dir) dir = await askText({ title: t('mountVault'), placeholder: t('mountVaultPrompt') });
    if (!dir?.trim()) return;
    const name = await askText({ title: t('mountVaultName'), placeholder: dir.split(/[/\\]/).filter(Boolean).pop() ?? 'Vault' });
    if (name === null) return;
    try {
      const v = await notesCall<{ id: string; name: string }>('notes.vaults.add', { rootPath: dir.trim(), name: name.trim() }, src);
      await notesCall('notes.settings.set', { activeVaultId: v.id }, src).catch(() => {});
      await refreshNotesBootstrap(src || undefined);
      toast(t('vaultMounted', { name: v.name }));
      hydrateVaultState(v.id);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleUnmountVault = async (v: { id: string; name: string }) => {
    if (!(await askConfirm({ title: t('unmountConfirm', { name: v.name }), danger: true }))) return;
    try {
      await notesCall('notes.vaults.remove', { vaultId: v.id }, src);
      toast(t('vaultUnmounted', { name: v.name }));
      hydrateVaultState('default');
      void refreshNotesBootstrap(src || undefined);
    } catch (e) {
      errorToast(e);
    }
  };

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

  const handleExtractSelection = async (selectedText: string, replaceWith: (rep: string) => void, baseFolder?: string) => {
    const firstLine = selectedText.split('\n')[0].replace(/^#+\s*/, '').trim().slice(0, 48);
    const title = (await askText({ title: t('extractToNote'), value: firstLine || 'Extracted Note' }))?.trim();
    if (!title) return;
    try {
      const folder = baseFolder ?? activeDetail?.meta.folder ?? '';
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        { vaultId, folder, title, body: `${selectedText}\n` },
        src,
      );
      registerLocalNote(res.note.meta);
      replaceWith(`[[${res.note.meta.title}]]`);
      toast(t('extractedNote', { title: res.note.meta.title }));
    } catch (e) {
      errorToast(e);
    }
  };

  // Pending AI writes per note path (including visual patch_board / create_board proposals referenced in note body)
  const pendingWrites = bootstrap?.pending ?? [];
  const getPendingFor = (det: NoteDetail | null) => {
    if (!det) return null;
    const direct = pendingWrites.find((pw) => pw.vaultId === det.meta.vaultId && pw.relPath === det.meta.path);
    if (direct) return direct;
    const imgRefs = extractNoteImageRefs(det.body).map((r) => r.replace(/\\/g, '/').trim().toLowerCase());
    if (imgRefs.length === 0) return null;
    return (
      pendingWrites.find((pw) => {
        if (pw.vaultId !== det.meta.vaultId) return false;
        if (pw.op !== 'patch_board' && pw.op !== 'create_board') return false;
        const asset = pw.assetRelPath?.replace(/\\/g, '/').trim().toLowerCase();
        if (!asset) return false;
        const base = asset.split('/').pop() ?? asset;
        return imgRefs.some((r) => r === asset || r === base || r.endsWith(`/${base}`));
      }) ?? null
    );
  };

  const clearPendingOverride = (pid: string) => {
    delete partialPendingEtagsRef.current[pid];
    setPendingOverrides((cur) => {
      if (!(pid in cur)) return cur;
      const next = { ...cur };
      delete next[pid];
      return next;
    });
  };

  const handleAcceptAllPendingFor = async (det: NoteDetail | null) => {
    const pw = getPendingFor(det);
    if (!pw) return;
    const proposed = pendingOverrides[pw.pendingId] ?? pw.proposedRaw ?? undefined;
    const expectedEtag = partialPendingEtagsRef.current[pw.pendingId] ?? pw.baseEtag ?? undefined;
    try {
      await notesCall(
        'notes.resolvePending',
        { pendingId: pw.pendingId, approve: true, editedRaw: proposed, expectedEtag },
        src,
      );
      clearPendingOverride(pw.pendingId);
      if (pw.assetRelPath) {
        invalidateNoteAsset(pw.vaultId, pw.assetRelPath, src);
      }
      await refreshNotesBootstrap(src || undefined);
      primaryPaneRef.current?.reload(true);
      secondaryPaneRef.current?.reload(true);
      toast(t('saved'));
    } catch (e) {
      errorToast(e);
    }
  };

  const handleRejectAllPendingFor = async (det: NoteDetail | null) => {
    const pw = getPendingFor(det);
    if (!pw) return;
    try {
      await notesCall('notes.resolvePending', { pendingId: pw.pendingId, approve: false }, src);
      clearPendingOverride(pw.pendingId);
      await refreshNotesBootstrap(src || undefined);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleAcceptHunkFor = async (det: NoteDetail | null, hunkId: string) => {
    const pw = getPendingFor(det);
    const proposed = pw ? pendingOverrides[pw.pendingId] ?? pw.proposedRaw ?? null : null;
    if (!det || !pw || !proposed) return;
    const nextRaw = applySingleDiffHunk(det.raw, proposed, hunkId);
    const remaining = computeNoteDiff(nextRaw, proposed);
    const expectedEtag = partialPendingEtagsRef.current[pw.pendingId] ?? pw.baseEtag ?? det.meta.etag;
    if (remaining.hunks.length === 0) {
      try {
        await notesCall(
          'notes.resolvePending',
          { pendingId: pw.pendingId, approve: true, editedRaw: nextRaw, expectedEtag },
          src,
        );
        clearPendingOverride(pw.pendingId);
        if (pw.assetRelPath) {
          invalidateNoteAsset(pw.vaultId, pw.assetRelPath, src);
        }
        await refreshNotesBootstrap(src || undefined);
        primaryPaneRef.current?.reload(true);
        secondaryPaneRef.current?.reload(true);
        toast(t('saved'));
      } catch (e) {
        errorToast(e);
      }
    } else {
      try {
        const res = await notesCall<{ note: NoteDetail }>(
          'notes.save',
          { vaultId: det.meta.vaultId, path: det.meta.path, raw: nextRaw, expectedEtag },
          src,
        );
        partialPendingEtagsRef.current[pw.pendingId] = res.note.meta.etag;
        primaryPaneRef.current?.reload(true);
        secondaryPaneRef.current?.reload(true);
      } catch (e) {
        if (!isConflictError(e)) errorToast(e);
      }
    }
  };

  const handleRejectHunkFor = async (det: NoteDetail | null, hunkId: string) => {
    const pw = getPendingFor(det);
    const proposed = pw ? pendingOverrides[pw.pendingId] ?? pw.proposedRaw ?? null : null;
    if (!det || !pw || !proposed) return;
    const nextProposed = rejectSingleDiffHunk(det.raw, proposed, hunkId);
    const remaining = computeNoteDiff(det.raw, nextProposed);
    if (remaining.hunks.length === 0) {
      const assetBase = pw.assetRelPath?.split('/').pop() ?? '';
      const boardAlreadyInserted = Boolean(
        pw.op === 'create_board' && pw.assetRelPath && assetBase && det.raw.includes(assetBase),
      );
      if (boardAlreadyInserted) {
        const expectedEtag = partialPendingEtagsRef.current[pw.pendingId] ?? pw.baseEtag ?? det.meta.etag;
        try {
          await notesCall(
            'notes.resolvePending',
            { pendingId: pw.pendingId, approve: true, editedRaw: det.raw, expectedEtag },
            src,
          );
          clearPendingOverride(pw.pendingId);
          invalidateNoteAsset(pw.vaultId, pw.assetRelPath!, src);
          await refreshNotesBootstrap(src || undefined);
          primaryPaneRef.current?.reload(true);
          secondaryPaneRef.current?.reload(true);
          toast(t('saved'));
        } catch (e) {
          errorToast(e);
        }
      } else {
        await handleRejectAllPendingFor(det);
      }
    } else {
      setPendingOverrides((cur) => ({ ...cur, [pw.pendingId]: nextProposed }));
    }
  };

  const handleUndoActivity = async (undoId: string, actId: string) => {
    try {
      await notesCall('notes.undo', { undoId }, src);
      dismissNoteActivity(actId);
      primaryPaneRef.current?.reload(true);
      secondaryPaneRef.current?.reload(true);
      toast(t('undone'));
    } catch (e) {
      errorToast(e);
    }
  };

  const openHistoryModal = async (target: NoteDetail) => {
    await primaryPaneRef.current?.flushPendingSaveAsync();
    await secondaryPaneRef.current?.flushPendingSaveAsync();
    setHistoryOpen(true);
    setHistoryLoading(true);
    try {
      const res = await notesCall<{ entries: NoteHistoryEntry[] }>(
        'notes.history.list',
        { vaultId: target.meta.vaultId, path: target.meta.path, limit: 30 },
        src,
      );
      setHistoryEntries(res.entries ?? []);
    } catch (e) {
      setHistoryEntries([]);
      errorToast(e);
    } finally {
      setHistoryLoading(false);
    }
  };

  const handleRestoreSnapshot = async (undoId: string) => {
    if (!activeDetail || restoringId) return;
    setRestoringId(undoId);
    try {
      await notesCall<{ note: NoteDetail; undoId: string }>('notes.history.restore', { undoId }, src);
      setHistoryOpen(false);
      primaryPaneRef.current?.reload(true);
      secondaryPaneRef.current?.reload(true);
      toast(t('historyRestored'));
    } catch (e) {
      errorToast(e);
    } finally {
      setRestoringId(null);
    }
  };

  const openPaneOverflowMenu = (e: React.MouseEvent, det: NoteDetail, pane: NotePaneId) => {
    if (isDraftNotePath(det.meta.path)) {
      openMenu(e, [
        {
          label: `${t('draftSaveBtn')} (${MOD}+S)`,
          icon: 'check',
          run: () => void handleSaveDraft(det.meta.path),
        },
        {
          label: t('insertWhiteboard'),
          icon: 'edit',
          run: () => (pane === 'secondary' ? secondaryPaneRef : primaryPaneRef).current?.triggerWhiteboard(),
        },
        {
          label: t('wideCanvas'),
          icon: 'maximize',
          active: wideCanvas,
          run: () => setWideCanvas((v) => !v),
        },
        '-',
        { label: t('settingsTitle'), icon: 'settings', run: () => setSettingsOpen(true) },
        '-',
        {
          label: t('draftDiscard'),
          icon: 'trash',
          danger: true,
          run: () => void handleCloseTab(det.meta.path),
        },
      ]);
      return;
    }
    openMenu(e, [
      ...buildDispatchMenuItems(det),
      '-',
      {
        label: t('insertWhiteboard'),
        icon: 'edit',
        run: () => (pane === 'secondary' ? secondaryPaneRef : primaryPaneRef).current?.triggerWhiteboard(),
      },
      {
        label: t('wideCanvas'),
        icon: 'maximize',
        active: wideCanvas,
        run: () => setWideCanvas((v) => !v),
      },
      '-',
      { label: t('historyTitle'), icon: 'clock', run: () => void openHistoryModal(det) },
      { label: t('duplicateNote'), icon: 'copy', run: () => void handleDuplicateNote(det.meta) },
      { label: t('renameNote'), icon: 'edit', run: () => void handleRenameNotePrompt(det.meta) },
      {
        label: t('copyWikilink'),
        icon: 'link',
        run: () => void writeClipboard(`[[${det.meta.title}]]`).then(() => toast(t('copiedText'))),
      },
      {
        label: t('copyPath'),
        icon: 'file',
        run: () => void writeClipboard(det.meta.path).then(() => toast(t('copiedText'))),
      },
      {
        label: det.meta.pinned ? t('unpinNote') : t('pinNote'),
        icon: 'pin',
        run: () =>
          void notesCall('notes.save', { vaultId, path: det.meta.path, properties: { pinned: det.meta.pinned ? null : true } }, src),
      },
      { label: t('settingsTitle'), icon: 'settings', run: () => setSettingsOpen(true) },
      '-',
      { label: t('deleteNote'), icon: 'trash', danger: true, run: () => void handleDelete(det.meta, false) },
    ]);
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
    return (
      <div className="notes-offline">
        <div className="notes-offline-card">
          <div className="notes-offline-ic">
            <Icon name="note" size={28} />
          </div>
          <h3>{t('offlineTitle')}</h3>
          <p>{t('offlineBody')}</p>
          <button type="button" className="btn soft" onClick={() => void refreshNotesBootstrap(initSrc)}>
            <Icon name="refresh" size={14} /> {t('refresh')}
          </button>
        </div>
      </div>
    );
  }

  const activeVault = vaults.find((v) => v.id === vaultId) ?? vaults[0];
  const flatFolders = flattenFolders(listData?.folders ?? []);
  const showListCol = !listCollapsed;

  const timeGroupLabel = (key: TimeGroupKey): string => {
    switch (key) {
      case 'pinned':
        return t('groupPinned');
      case 'today':
        return t('groupToday');
      case 'last7d':
        return t('groupLast7d');
      case 'last30d':
        return t('groupLast30d');
      case 'older':
        return t('groupOlder');
      default:
        return '';
    }
  };

  const openMoveNoteMenu = (pos: { clientX: number; clientY: number }, n: NoteMeta) => {
    const curFolder = n.folder || '';
    const items: (MenuItem | '-')[] = [
      {
        label: t('vaultRoot'),
        icon: 'home',
        active: curFolder === '',
        disabled: curFolder === '',
        run: () => void handleMoveNote(n.path, ''),
      },
      ...(flatFolders.length > 0 ? (['-'] as const) : []),
      ...flatFolders.map((f) => ({
        label: f.label,
        icon: 'folder',
        active: curFolder === f.path,
        disabled: curFolder === f.path,
        run: () => void handleMoveNote(n.path, f.path),
      })),
      '-',
      {
        label: t('moveToNewFolder'),
        icon: 'new-folder',
        run: () => {
          void (async () => {
            const created = await handleCreateFolder('');
            if (created) await handleMoveNote(n.path, created);
          })();
        },
      },
    ];
    openMenu(pos, items);
  };

  const openNoteContextMenu = (e: React.MouseEvent, n: NoteMeta) => {
    const pos = { clientX: e.clientX, clientY: e.clientY };
    if (n.inTrash) {
      openMenu(e, [
        { label: t('restoreNote'), icon: 'undo', run: () => void handleRestore(n) },
        { label: t('deletePermanent'), icon: 'trash', danger: true, run: () => void handleDelete(n, true) },
      ]);
      return;
    }
    openMenu(e, [
      { label: t('openInNewTab'), icon: 'external', run: () => openNote(n.path, { newTab: true, pane: 'primary' }) },
      ...(!narrow ? [{ label: t('openInSplit'), icon: 'columns', run: () => openNote(n.path, { inSplit: true }) }] : []),
      '-',
      {
        label: n.pinned ? t('unpinNote') : t('pinNote'),
        icon: 'pin',
        run: () => void notesCall('notes.save', { vaultId, path: n.path, properties: { pinned: n.pinned ? null : true } }, src),
      },
      { label: t('renameNote'), icon: 'edit', run: () => void handleRenameNotePrompt(n) },
      { label: t('duplicateNote'), icon: 'copy', run: () => void handleDuplicateNote(n) },
      { label: t('moveToFolder'), icon: 'folder', run: () => openMoveNoteMenu(pos, n) },
      {
        label: t('copyWikilink'),
        icon: 'link',
        run: () => void writeClipboard(`[[${n.title}]]`).then(() => toast(t('copiedText'))),
      },
      {
        label: t('copyPath'),
        icon: 'file',
        run: () => void writeClipboard(n.path).then(() => toast(t('copiedText'))),
      },
      { label: t('dispatchNewSession'), icon: 'send', run: () => dispatchNoteToNewSession(n, false) },
      '-',
      { label: t('deleteNote'), icon: 'trash', danger: true, run: () => void handleDelete(n, false) },
    ]);
  };

  const openFolderContextMenu = (e: React.MouseEvent, folder: NoteTreeFolder) => {
    const isExpanded = expandedSet.has(folder.path);
    openMenu(e, [
      { label: t('newNoteInFolder'), icon: 'plus', run: () => void handleInstantCreate(folder.path) },
      { label: t('newNotebook'), icon: 'code', run: () => void handleCreateNotebook(folder.path) },
      { label: t('newHtml'), icon: 'globe', run: () => void handleCreateHtml(folder.path) },
      { label: t('newSubfolder'), icon: 'new-folder', run: () => void handleCreateFolder(folder.path) },
      '-',
      { label: t('renameFolder'), icon: 'edit', run: () => void handleRenameFolder(folder) },
      {
        label: t('copyPath'),
        icon: 'copy',
        run: () => void writeClipboard(folder.path).then(() => toast(t('copiedText'))),
      },
      {
        label: isExpanded ? t('collapseFolder') : t('expandFolder'),
        icon: isExpanded ? 'fold-all' : 'unfold-all',
        run: () => toggleFolderExpanded(folder.path),
      },
      {
        label: t('filterFolderTimeline'),
        icon: 'clock',
        run: () => {
          setScope({ kind: 'folder', folder: folder.path });
          setNavMode('timeline');
        },
      },
      '-',
      { label: t('deleteFolder'), icon: 'trash', danger: true, run: () => void handleDeleteFolder(folder) },
    ]);
  };

  const openTabContextMenu = (e: React.MouseEvent, tab: NoteTab) => {
    openMenu(e, [
      {
        label: tab.pinned ? t('tabUnpin') : t('tabPin'),
        icon: 'pin',
        run: () => setTabs((cur) => togglePinNoteTab(cur, tab.path)),
      },
      ...(!narrow
        ? [{ label: t('openInSplit'), icon: 'columns', run: () => openNote(tab.path, { inSplit: true }) }]
        : []),
      '-',
      { label: t('tabClose'), icon: 'x', run: () => void handleCloseTab(tab.path) },
      {
        label: t('tabCloseOthers'),
        icon: 'x',
        disabled: tabs.length <= 1,
        run: () => void handleBulkCloseTabs('others', tab.path),
      },
      {
        label: t('tabCloseRight'),
        icon: 'x',
        run: () => void handleBulkCloseTabs('right', tab.path),
      },
      ...(closedTabs.length > 0
        ? ['-' as const, { label: t('reopenTab'), icon: 'undo', run: handleReopenClosedTab }]
        : []),
    ]);
  };

  // Drag & drop notes into folders
  const onNoteDragStart = (e: React.DragEvent, n: NoteMeta) => {
    if (n.inTrash) return;
    e.dataTransfer.setData(NOTE_DRAG_MIME, n.path);
    e.dataTransfer.setData('text/plain', n.path);
    e.dataTransfer.effectAllowed = 'move';
    setDraggedNotePath(n.path);
  };

  const onNoteDragEnd = () => {
    setDraggedNotePath(null);
    setDropTargetFolder(null);
  };

  const extractDraggedNotePath = (e: React.DragEvent): string =>
    e.dataTransfer.getData(NOTE_DRAG_MIME) || draggedNotePath || '';

  const onFolderDragOver = (e: React.DragEvent, targetFolder: string) => {
    const hasNote = Boolean(draggedNotePath) || e.dataTransfer.types.includes(NOTE_DRAG_MIME);
    if (!hasNote) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'move';
    if (dropTargetFolder !== targetFolder) setDropTargetFolder(targetFolder);
  };

  const onFolderDragLeave = (e: React.DragEvent, targetFolder: string) => {
    if (!e.currentTarget.contains(e.relatedTarget as Node | null) && dropTargetFolder === targetFolder) {
      setDropTargetFolder(null);
    }
  };

  const onFolderDrop = (e: React.DragEvent, targetFolder: string) => {
    e.preventDefault();
    const from = extractDraggedNotePath(e);
    setDraggedNotePath(null);
    setDropTargetFolder(null);
    if (from) void handleMoveNote(from, targetFolder);
  };

  const renderTreeNoteRow = (n: NoteMeta, depth: number, keyPrefix: string, isPinnedRow = false) => {
    const active = activePath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    return (
      <div
        key={`${keyPrefix}-${n.path}`}
        className={`nl-tree-note ${active ? 'active' : ''}${draggedNotePath === n.path ? ' dragging' : ''}`}
        style={{ paddingLeft: 10 + depth * 14 }}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={(e) => {
          if (n.inTrash) {
            openNoteContextMenu(e, n);
            return;
          }
          openNote(n.path, { newTab: e.metaKey || e.ctrlKey });
        }}
        onAuxClick={(e) => {
          if (e.button === 1 && !n.inTrash) {
            e.preventDefault();
            openNote(n.path, { newTab: true });
          }
        }}
        onContextMenu={(e) => openNoteContextMenu(e, n)}
        title={n.folder ? `${n.folder}/${n.title}` : n.title}
      >
        {isPinnedRow ? (
          <span className="nl-tree-pin-ic">
            <Icon name="pin" size={11} />
          </span>
        ) : dotCls ? (
          <span className="nl-tree-file-ic">
            <span className={`note-dot ${dotCls}`} />
          </span>
        ) : (
          <span className="nl-tree-file-ic">
            <Icon name={n.docKind === 'notebook' || n.path.toLowerCase().endsWith('.ipynb') ? 'code' : n.docKind === 'html' || /\.html?$/i.test(n.path) ? 'globe' : 'note'} size={12} />
          </span>
        )}
        <span className="nl-tree-title truncate">{n.title}</span>
        {n.checksTotal > 0 && <span className="nl-tree-checks">{`${n.checksDone}/${n.checksTotal}`}</span>}
      </div>
    );
  };

  const renderTreeFolderNode = (folder: NoteTreeFolder): React.ReactNode => {
    const isExpanded = expandedSet.has(folder.path);
    const isDropTarget = dropTargetFolder === folder.path;
    return (
      <div key={`dir-${folder.path}`} className="nl-tree-branch">
        <div
          className={`nl-tree-folder ${isExpanded ? 'expanded' : ''}${isDropTarget ? ' drag-over' : ''}`}
          style={{ paddingLeft: 6 + folder.depth * 14 }}
          data-folder-path={folder.path}
          onClick={() => toggleFolderExpanded(folder.path)}
          onContextMenu={(e) => openFolderContextMenu(e, folder)}
          onDragOver={(e) => onFolderDragOver(e, folder.path)}
          onDragLeave={(e) => onFolderDragLeave(e, folder.path)}
          onDrop={(e) => onFolderDrop(e, folder.path)}
        >
          <span className="nl-tree-chev">
            <Icon name={isExpanded ? 'down' : 'chevron'} size={11} />
          </span>
          <span className="nl-tree-dir-ic">
            <Icon name="folder" size={13} />
          </span>
          <span className="nl-tree-dir-name truncate">{folder.name}</span>
          <span className="nl-tree-cnt">{folder.totalCount}</span>
          <button
            type="button"
            className="nl-tree-add"
            title={t('newNoteInFolder')}
            aria-label={t('newNoteInFolder')}
            onClick={(e) => {
              e.stopPropagation();
              void handleInstantCreate(folder.path);
            }}
          >
            <Icon name="plus" size={12} />
          </button>
        </div>
        {isExpanded && (
          <div className="nl-tree-children" style={{ '--tree-guide-x': `${13 + folder.depth * 14}px` } as CSSProperties}>
            {folder.subfolders.map((sub) => renderTreeFolderNode(sub))}
            {folder.notes.map((n) => renderTreeNoteRow(n, folder.depth + 1, 'node'))}
            {folder.subfolders.length === 0 && folder.notes.length === 0 && (
              <div className="nl-tree-empty-dir" style={{ paddingLeft: 26 + folder.depth * 14 }}>
                {t('emptyFolder')}
              </div>
            )}
          </div>
        )}
      </div>
    );
  };

  const renderNoteCard = (n: NoteMeta, showFolderBadge = false, searchSnippet?: string) => {
    const active = activePath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    const metaParts: string[] = [];
    if (showFolderBadge && n.folder) metaParts.push(n.folder);
    if (n.status) metaParts.push(statusLabel(n.status));
    else if (n.tags.length > 0) metaParts.push(`#${n.tags[0]}`);
    if (n.checksTotal > 0) metaParts.push(`${n.checksDone}/${n.checksTotal}`);
    metaParts.push(timeAgo(n.updatedAt));
    const q = query.trim();
    const snippetText = searchSnippet ?? n.excerpt;

    return (
      <div
        key={n.path}
        className={`nl-card ${active ? 'active' : ''}`}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={(e) => {
          if (n.inTrash) {
            openNoteContextMenu(e, n);
            return;
          }
          openNote(n.path, { newTab: e.metaKey || e.ctrlKey });
        }}
        onAuxClick={(e) => {
          if (e.button === 1 && !n.inTrash) {
            e.preventDefault();
            openNote(n.path, { newTab: true });
          }
        }}
        onContextMenu={(e) => openNoteContextMenu(e, n)}
      >
        <div className="nl-card-top">
          <span className="nl-card-title truncate">{q ? renderHighlightedText(n.title, q) : n.title}</span>
          {n.pinned && <Icon name="pin" size={11} />}
        </div>
        {snippetText && (
          <div className={`nl-card-excerpt ${q ? 'is-search-snip' : 'truncate'}`}>
            {q ? renderHighlightedText(snippetText, q) : snippetText}
          </div>
        )}
        <div className="nl-card-meta">
          {dotCls && <span className={`note-dot ${dotCls}`} />}
          <span className="truncate">{metaParts.join(' · ')}</span>
        </div>
      </div>
    );
  };

  const renderCompactRow = (n: NoteMeta) => {
    const active = activePath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    return (
      <div
        key={n.path}
        className={`nl-compact-row ${active ? 'active' : ''}`}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={(e) => {
          if (n.inTrash) {
            openNoteContextMenu(e, n);
            return;
          }
          openNote(n.path, { newTab: e.metaKey || e.ctrlKey });
        }}
        onAuxClick={(e) => {
          if (e.button === 1 && !n.inTrash) {
            e.preventDefault();
            openNote(n.path, { newTab: true });
          }
        }}
        onContextMenu={(e) => openNoteContextMenu(e, n)}
        title={n.folder ? `${n.folder}/${n.title}` : n.title}
      >
        {dotCls ? (
          <span className="nl-tree-file-ic">
            <span className={`note-dot ${dotCls}`} />
          </span>
        ) : (
          <span className="nl-tree-file-ic">
            <Icon name={n.docKind === 'notebook' || n.path.toLowerCase().endsWith('.ipynb') ? 'code' : n.docKind === 'html' || /\.html?$/i.test(n.path) ? 'globe' : 'note'} size={12} />
          </span>
        )}
        <span className="nl-compact-title truncate">{n.title}</span>
        {n.folder && <span className="nl-compact-folder truncate">{n.folder.split('/').pop()}</span>}
        <span className="nl-compact-time">{timeAgo(n.updatedAt)}</span>
      </div>
    );
  };

  const openVaultMenu = (e: React.MouseEvent) => {
    openMenu(e, [
      ...vaults.map((v) => ({
        label: `${v.name}${v.isObsidian ? ` (${t('obsidianVault')})` : ''}`,
        icon: 'book',
        active: v.id === vaultId,
        run: () => {
          hydrateVaultState(v.id);
          setScope({ kind: 'all' });
          void notesCall('notes.settings.set', { activeVaultId: v.id }, src).catch(() => {});
        },
      })),
      '-',
      { label: t('mountVault'), icon: 'plus', run: () => void handleMountVault() },
      ...(activeVault && !activeVault.isDefault
        ? [{ label: t('unmountVault'), icon: 'trash', danger: true, run: () => void handleUnmountVault(activeVault) }]
        : []),
      '-',
      { label: t('settingsTitle'), icon: 'settings', run: () => setSettingsOpen(true) },
      ...(remotes.length > 1 || (!ns.localAvailable && remotes.length > 0)
        ? [
            '-' as const,
            ...remotes.map((r) => ({
              label: `${t('sourceLabel')}: ${r.name}`,
              icon: 'laptop',
              run: () => setNotesSource(r.key),
            })),
          ]
        : []),
    ]);
  };

  const openFilterMenu = (e: React.MouseEvent) => {
    openMenu(e, [
      { label: t('sortUpdated'), icon: 'clock', active: sort === 'updated', run: () => setSort('updated') },
      { label: t('sortCreated'), icon: 'calendar', active: sort === 'created', run: () => setSort('created') },
      { label: t('sortTitle'), icon: 'list', active: sort === 'title', run: () => setSort('title') },
      '-',
      {
        label: `${t('inbox')} (${listData?.counts.inbox ?? 0})`,
        icon: 'inbox',
        active: scope.kind === 'inbox',
        run: () => setScope({ kind: 'inbox' }),
      },
      ...(displayMode !== 'kanban'
        ? [
            {
              label: `${t('trash')} (${listData?.counts.trash ?? 0})`,
              icon: 'trash',
              active: scope.kind === 'trash',
              run: () => setScope({ kind: 'trash' }),
            },
          ]
        : []),
      ...((listData?.projects.length ?? 0) > 0
        ? [
            '-' as const,
            ...(listData?.projects ?? []).map((p) => ({
              label: `${p.project} (${p.count})`,
              icon: 'folder',
              active: scope.kind === 'project' && scope.project === p.project,
              run: () => setScope({ kind: 'project', project: p.project }),
            })),
          ]
        : []),
    ]);
  };

  const activeScopeChip =
    scope.kind === 'folder'
      ? `${t('folders')}: ${scope.folder}`
      : scope.kind === 'tag'
        ? `#${scope.tag}`
        : scope.kind === 'project'
          ? `${t('propProject')}: ${scope.project}`
          : scope.kind === 'inbox'
            ? t('inbox')
            : scope.kind === 'trash'
              ? t('trash')
              : scope.kind === 'todos'
                ? t('tabTodos')
                : scope.kind === 'pinned'
                  ? t('tabPinned')
                  : null;

  const setModePersisted = (next: NoteEditorMode) => {
    setEditorMode(next);
    lsSet('notes-ed-mode', next);
  };

  const setHtmlModePersisted = (next: HtmlArtifactMode) => {
    setHtmlMode(next);
    lsSet('notes-html-mode', next);
  };

  const activeDocKind: 'notebook' | 'html' | 'markdown' = (() => {
    const k = activeDetail?.meta.docKind;
    if (k === 'notebook') return 'notebook';
    if (k === 'html') return 'html';
    const p = (activeDetail?.meta.path ?? activePath ?? '').toLowerCase();
    if (p.endsWith('.ipynb')) return 'notebook';
    if (p.endsWith('.html') || p.endsWith('.htm')) return 'html';
    return 'markdown';
  })();

  const primaryPending = getPendingFor(primaryDetail);
  const primaryPendingProposed = primaryPending
    ? pendingOverrides[primaryPending.pendingId] ?? primaryPending.proposedRaw ?? null
    : null;
  const secondaryPending = getPendingFor(secondaryDetail);
  const secondaryPendingProposed = secondaryPending
    ? pendingOverrides[secondaryPending.pendingId] ?? secondaryPending.proposedRaw ?? null
    : null;
  const activePending = getPendingFor(activeDetail);
  const activePendingProposed = activePending
    ? pendingOverrides[activePending.pendingId] ?? activePending.proposedRaw ?? null
    : null;

  return (
    <div className={`notes-shell ${mobileDetailOpen ? 'mobile-detail' : ''}`} data-lang={lang}>
      <div className="notes-main">
        {displayMode === 'kanban' ? (
          <div className="notes-kanban-shell">
            <div className="nv-kanban-bar">
              <button type="button" className="nv-vault-inline" onClick={openVaultMenu}>
                <span className="nv-vault-title truncate">{activeVault?.name ?? t('defaultVault')}</span>
                {activeVault?.isObsidian && <span className="nv-obs-dot" title={t('obsidianVault')} />}
                <Icon name="down" size={12} />
              </button>

              <div className="nv-seg">
                <button
                  type="button"
                  className="nv-seg-btn"
                  onClick={() => {
                    setDisplayMode('notes');
                    lsSet('notes-view-mode', 'notes');
                  }}
                >
                  <Icon name="list" size={13} /> {t('viewNotes')}
                </button>
                <button type="button" className="nv-seg-btn active">
                  <Icon name="kanban" size={13} /> {t('viewKanban')}
                </button>
              </div>

              <div className="nv-kanban-right">
                <div className="nv-search-compact">
                  <Icon name="search" size={13} />
                  <input value={query} placeholder={t('searchPlaceholder')} onChange={(e) => setQuery(e.target.value)} />
                </div>
                <button type="button" className="icon-btn" title={t('more')} onClick={openFilterMenu}>
                  <Icon name="list" size={14} />
                </button>
                <button type="button" className="btn soft small" onClick={() => openQuickCapture({ asTodo: true })}>
                  <Icon name="plus" size={13} /> {t('newNote')}
                </button>
              </div>
            </div>

            <NotesKanban
              notes={visibleNotes.filter((n) => !n.inTrash)}
              onOpenNote={(p) => openNote(p, { newTab: true, pane: 'primary' })}
              onMoveStatus={async (note, nextStatus) => {
                try {
                  await notesCall('notes.save', { vaultId, path: note.path, properties: { status: nextStatus } }, src);
                } catch (e) {
                  errorToast(e);
                }
              }}
              onCreateInCol={async (st) => {
                const title = (
                  await askText({ title: `${t('newNote')} (${statusLabel(st)})`, placeholder: t('quickCaptureTitlePh') })
                )?.trim();
                if (title) void handleQuickCreate(title, st);
              }}
              onDispatchNote={(n) => dispatchNoteToNewSession(n, false)}
            />
          </div>
        ) : (
          /* Plan A Unified Hybrid Notes Workspace */
          <div ref={splitRef} className="notes-split">
            {/* Left Notes Explorer Column */}
            {(showListCol || narrow) && (
              <div className="notes-list-col" style={narrow ? undefined : { width: listWidth }}>
                <div className="nl-top">
                  <button type="button" className="nv-vault-inline grow min0" onClick={openVaultMenu}>
                    <span className="nv-vault-title truncate">{activeVault?.name ?? t('defaultVault')}</span>
                    <Icon name="down" size={12} />
                  </button>
                  <button
                    type="button"
                    className="icon-btn"
                    title={t('newNote')}
                    aria-label={t('newNote')}
                    onClick={() => void handleInstantCreate()}
                  >
                    <Icon name="plus" size={15} />
                  </button>
                  <button
                    type="button"
                    className="icon-btn"
                    title={t('newNotebook')}
                    aria-label={t('newNotebook')}
                    onClick={() => void handleCreateNotebook()}
                  >
                    <Icon name="code" size={14} />
                  </button>
                  <button
                    type="button"
                    className="icon-btn"
                    title={t('newHtml')}
                    aria-label={t('newHtml')}
                    onClick={() => void handleCreateHtml()}
                  >
                    <Icon name="globe" size={14} />
                  </button>
                  <button
                    type="button"
                    className="icon-btn"
                    title={t('newFolder')}
                    aria-label={t('newFolder')}
                    onClick={() => void handleCreateFolder('')}
                  >
                    <Icon name="new-folder" size={15} />
                  </button>
                  <button
                    type="button"
                    className="icon-btn"
                    disabled={!activePath || isDraftNotePath(activePath)}
                    title={t('locateActiveNote')}
                    aria-label={t('locateActiveNote')}
                    onClick={revealActiveNoteInTree}
                  >
                    <Icon name="locate" size={14} />
                  </button>
                </div>

                {activeVault?.isObsidian && (
                  <div className="nl-vault-meta truncate">{`${t('obsidianVault')} · ${activeVault.rootPath}`}</div>
                )}

                <div className="nl-search-wrap">
                  <div className="nl-search">
                    <Icon name="search" size={13} />
                    <input
                      value={query}
                      placeholder={t('searchPlaceholder')}
                      onChange={(e) => setQuery(e.target.value)}
                    />
                    {query ? (
                      <button
                        type="button"
                        className="icon-btn"
                        style={{ width: 20, height: 20 }}
                        onClick={() => setQuery('')}
                        aria-label={t('close')}
                      >
                        <Icon name="x" size={11} />
                      </button>
                    ) : (
                      <button type="button" className="nl-kbd-btn hide-mobile" onClick={openQuickSwitcher}>
                        {MOD === '⌘' ? '⌘O' : 'Ctrl+O'}
                      </button>
                    )}
                  </div>
                </div>

                {/* 2x2 Quick Access Strip (always available in both Tree and Timeline modes) */}
                {!query.trim() && (
                  <div className="nl-quick-grid">
                    <button type="button" className="nl-quick-btn" onClick={() => void handleOpenDaily()}>
                      <Icon name="calendar" size={13} />
                      <span className="truncate">{t('today')}</span>
                    </button>
                    <button
                      type="button"
                      className={`nl-quick-btn ${scope.kind === 'todos' ? 'active' : ''}`}
                      onClick={() => setScope(scope.kind === 'todos' ? { kind: 'all' } : { kind: 'todos' })}
                    >
                      <Icon name="check-sq" size={13} />
                      <span className="truncate">{t('tabTodos')}</span>
                      {(listData?.counts.todos ?? 0) > 0 && (
                        <span className="nl-quick-cnt">{listData?.counts.todos}</span>
                      )}
                    </button>
                    <button
                      type="button"
                      className="nl-quick-btn"
                      onClick={() => {
                        if (scope.kind === 'trash') setScope({ kind: 'all' });
                        setDisplayMode('kanban');
                        lsSet('notes-view-mode', 'kanban');
                      }}
                    >
                      <Icon name="kanban" size={13} />
                      <span className="truncate">{t('viewKanban')}</span>
                    </button>
                    <button type="button" className="nl-quick-btn" onClick={openTemplatesMenu}>
                      <Icon name="template" size={13} />
                      <span className="truncate">{t('quickTemplates')}</span>
                    </button>
                  </div>
                )}

                {/* Dual-View Switcher + Sort/Filter Button */}
                {!query.trim() && (
                  <div className="nl-mode-bar">
                    <div className="nl-mode-seg" role="tablist" aria-label={t('navViewMode')}>
                      <button
                        type="button"
                        role="tab"
                        aria-selected={navMode === 'tree'}
                        className={`nl-mode-btn ${navMode === 'tree' ? 'active' : ''}`}
                        onClick={() => setNavMode('tree')}
                      >
                        <Icon name="fileTree" size={12} />
                        <span>{t('navTree')}</span>
                      </button>
                      <button
                        type="button"
                        role="tab"
                        aria-selected={navMode === 'timeline'}
                        className={`nl-mode-btn ${navMode === 'timeline' ? 'active' : ''}`}
                        onClick={() => setNavMode('timeline')}
                      >
                        <Icon name="clock" size={12} />
                        <span>{t('navTimeline')}</span>
                      </button>
                    </div>
                    {navMode === 'timeline' && (
                      <button
                        type="button"
                        className={`icon-btn nl-density-btn ${timelineDensity === 'compact' ? 'active' : ''}`}
                        title={timelineDensity === 'compact' ? t('densityCard') : t('densityCompact')}
                        aria-label={timelineDensity === 'compact' ? t('densityCard') : t('densityCompact')}
                        onClick={() => setTimelineDensity((d) => (d === 'card' ? 'compact' : 'card'))}
                      >
                        <Icon name={timelineDensity === 'compact' ? 'rows' : 'list'} size={13} />
                      </button>
                    )}
                    <button
                      type="button"
                      className={`icon-btn nl-filter-btn ${activeScopeChip ? 'active' : ''}`}
                      title={t('sortLabel')}
                      aria-label={t('sortLabel')}
                      onClick={openFilterMenu}
                    >
                      <Icon name="more" size={13} />
                    </button>
                  </div>
                )}

                {activeScopeChip && !query.trim() && (
                  <div className={`nl-active-filter${scope.kind === 'trash' ? ' is-trash' : ''}`}>
                    <span className="truncate">{activeScopeChip}</span>
                    <div className="nl-active-filter-actions">
                      {scope.kind === 'trash' && trashCount > 0 && (
                        <button
                          type="button"
                          className="nl-trash-empty-btn"
                          title={t('emptyTrash')}
                          aria-label={t('emptyTrash')}
                          disabled={emptyingTrash}
                          onClick={() => void handleEmptyTrash()}
                        >
                          <Icon name="trash" size={11} />
                          <span>{emptyingTrash ? t('emptyingTrash') : t('emptyTrashShort')}</span>
                        </button>
                      )}
                      <button
                        type="button"
                        className="icon-btn"
                        style={{ width: 18, height: 18 }}
                        onClick={() => setScope({ kind: 'all' })}
                        aria-label={t('close')}
                      >
                        <Icon name="x" size={11} />
                      </button>
                    </div>
                  </div>
                )}

                <div ref={nlScrollRef} className="nl-scroll">
                  {query.trim() ? (
                    <>
                      <div className="nl-search-summary">
                        {t('searchHitCount', { count: searchHits?.length ?? 0 })}
                      </div>
                      {(searchHits?.length ?? 0) === 0 ? (
                        <div className="nl-empty">
                          <p>{t('emptyList')}</p>
                        </div>
                      ) : (
                        (searchHits ?? []).map((h) => renderNoteCard(h.meta, true, h.snippet))
                      )}
                    </>
                  ) : scope.kind === 'trash' ? (
                    visibleNotes.length === 0 ? (
                      <div className="nl-empty">
                        <p>{t('trashEmpty')}</p>
                      </div>
                    ) : (
                      visibleNotes.map((n) => renderNoteCard(n, true))
                    )
                  ) : navMode === 'tree' ? (
                    <div className="nl-tree-wrap">
                      {noteTree.pinned.length > 0 && (
                        <div className="nl-tree-sec">
                          <button
                            type="button"
                            className="nl-tree-sec-head"
                            onClick={() => setPinnedOpen((v) => !v)}
                          >
                            <Icon name={pinnedOpen ? 'down' : 'chevron'} size={11} />
                            <span>{t('groupPinned')}</span>
                            <span className="nl-tree-sec-cnt">{noteTree.pinned.length}</span>
                          </button>
                          {pinnedOpen && (
                            <div className="nl-tree-sec-body">
                              {noteTree.pinned.map((n) => renderTreeNoteRow(n, 0, 'pin', true))}
                            </div>
                          )}
                        </div>
                      )}

                      <div className="nl-tree-sec">
                        <div className="nl-tree-sec-bar">
                          <span className="nl-tree-sec-label">{t('treeDirectory')}</span>
                          <div className="nl-tree-sec-actions">
                            {allTreeFolderPaths.length > 0 && (
                              <button
                                type="button"
                                className="icon-btn nl-tree-sec-btn"
                                title={anyFolderExpanded ? t('collapseAllFolders') : t('expandAllFolders')}
                                aria-label={anyFolderExpanded ? t('collapseAllFolders') : t('expandAllFolders')}
                                onClick={() => setExpandedFolders(anyFolderExpanded ? [] : allTreeFolderPaths)}
                              >
                                <Icon name={anyFolderExpanded ? 'fold-all' : 'unfold-all'} size={12} />
                              </button>
                            )}
                          </div>
                        </div>

                        {noteTree.folders.length === 0 && noteTree.rootNotes.length === 0 ? (
                          <div className="nl-empty">
                            <p>{scope.kind === 'all' ? t('emptyVault') : t('emptyList')}</p>
                          </div>
                        ) : (
                          <div className="nl-tree-body">
                            {noteTree.folders.map((folder) => renderTreeFolderNode(folder))}
                            {noteTree.rootNotes.map((n) => renderTreeNoteRow(n, 0, 'root'))}
                          </div>
                        )}

                        {draggedNotePath && draggedNotePath.includes('/') && (
                          <div
                            className={`nl-root-dropzone${dropTargetFolder === '' ? ' drag-over' : ''}`}
                            onDragOver={(e) => onFolderDragOver(e, '')}
                            onDragLeave={(e) => onFolderDragLeave(e, '')}
                            onDrop={(e) => onFolderDrop(e, '')}
                          >
                            <Icon name="home" size={12} />
                            <span>{t('dropToRootHint')}</span>
                          </div>
                        )}
                      </div>
                    </div>
                  ) : visibleNotes.length === 0 ? (
                    <div className="nl-empty">
                      <p>{t('emptyVault')}</p>
                    </div>
                  ) : (
                    <div className="nl-time-groups">
                      {timeGroups.map((group) => {
                        const label = timeGroupLabel(group.key);
                        return (
                          <div key={group.key} className="nl-time-group">
                            {label && (
                              <div className="nl-time-head">
                                <span>{label}</span>
                                <span className="nl-time-cnt">{group.notes.length}</span>
                              </div>
                            )}
                            {group.notes.map((n) =>
                              timelineDensity === 'compact' ? renderCompactRow(n) : renderNoteCard(n, true),
                            )}
                          </div>
                        );
                      })}
                    </div>
                  )}
                </div>

                {/* Collapsible #Tags Dock */}
                {(listData?.tags.length ?? 0) > 0 && !query.trim() && scope.kind !== 'trash' && (
                  <div className={`nl-tags-dock ${tagsOpen ? 'open' : ''}`}>
                    <button
                      type="button"
                      className="nl-tree-sec-head nl-tags-dock-head"
                      onClick={() => setTagsOpen((v) => !v)}
                    >
                      <Icon name={tagsOpen ? 'down' : 'chevron'} size={11} />
                      <span>{t('tags')}</span>
                      <span className="nl-tree-sec-cnt">{listData?.tags.length ?? 0}</span>
                    </button>
                    {tagsOpen && (
                      <div className="nl-tag-cloud">
                        {(listData?.tags ?? []).map((tg) => {
                          const isActive = scope.kind === 'tag' && scope.tag === tg.tag;
                          return (
                            <button
                              key={tg.tag}
                              type="button"
                              className={`nl-tag-pill ${isActive ? 'active' : ''}`}
                              onClick={() => setScope(isActive ? { kind: 'all' } : { kind: 'tag', tag: tg.tag })}
                            >
                              <span>{`#${tg.tag}`}</span>
                              <span className="nl-tag-pill-cnt">{tg.count}</span>
                            </button>
                          );
                        })}
                      </div>
                    )}
                  </div>
                )}

                {/* Clean Bottom Footer */}
                <div className="nl-foot">
                  <button
                    type="button"
                    className={`nl-foot-btn ${scope.kind === 'trash' ? 'active' : ''}`}
                    title={t('trash')}
                    onClick={() => setScope(scope.kind === 'trash' ? { kind: 'all' } : { kind: 'trash' })}
                    onContextMenu={(e) => {
                      openMenu(e, [
                        {
                          label: t('emptyTrash'),
                          icon: 'trash',
                          danger: true,
                          disabled: trashCount <= 0 || emptyingTrash,
                          run: () => void handleEmptyTrash(),
                        },
                      ]);
                    }}
                  >
                    <Icon name="trash" size={12} />
                    <span>{t('trash')}</span>
                    {trashCount > 0 && <span className="nl-foot-badge">{trashCount}</span>}
                  </button>
                  <span className="nl-foot-cnt">{t('noteCount', { count: visibleNotes.length })}</span>
                </div>

                <button
                  type="button"
                  className="notes-mobile-fab"
                  onClick={() => void handleInstantCreate()}
                  aria-label={t('newNote')}
                >
                  <Icon name="plus" size={16} />
                  <span>{t('newNote')}</span>
                </button>
              </div>
            )}

            {showListCol && !narrow && (
              <div
                className={`note-col-resizer${draggingPane === 'list' ? ' dragging' : ''}`}
                role="separator"
                aria-orientation="vertical"
                aria-label={t('resizePane')}
                title={t('resizePaneHint')}
                onMouseDown={(e) =>
                  startPaneResize(e, 'list', listWidth, LIST_WIDTH_MIN, LIST_WIDTH_MAX, 1, setListWidth)
                }
                onDoubleClick={() => setListWidth(LIST_WIDTH_DEFAULT)}
              />
            )}

            {/* Center Multi-Tab + Optional Dual Split Workspace */}
            <div className="notes-editor-area">
              {/* Top Multi-Tab Bar + Direct Mode Switcher + Split Toggle + Right Dock Pills */}
              {!narrow && (
                <div className="ne-tabs-bar">
                  <div className="ne-tabs-strip" role="tablist">
                    {tabs.map((tab) => {
                      const draft = draftById.get(tab.path);
                      const isDraftTab = Boolean(draft);
                      const meta = isDraftTab ? undefined : noteByPath.get(tab.path);
                      const title = draft
                        ? deriveDraftTabTitle(draft, t('draftUntitledPrefix'))
                        : meta?.title ??
                          tab.path
                            .split('/')
                            .pop()
                            ?.replace(/\.(?:md|ipynb|html?)$/i, '') ??
                          tab.path;
                      const isTabActive =
                        (effectiveSplit && activePane === 'secondary' && secondaryPath === tab.path) ||
                        ((!effectiveSplit || activePane === 'primary') && primaryPath === tab.path);
                      const tabIsNotebook =
                        meta?.docKind === 'notebook' || tab.path.toLowerCase().endsWith('.ipynb');
                      const tabIsHtml =
                        !tabIsNotebook &&
                        (meta?.docKind === 'html' || /\.html?$/i.test(tab.path));
                      return (
                        <div
                          key={tab.path}
                          role="tab"
                          aria-selected={isTabActive}
                          className={`ne-tab${isTabActive ? ' active' : ''}${tab.pinned ? ' pinned' : ''}${isDraftTab ? ' is-draft' : ''}${tabIsHtml ? ' is-html-tab' : ''}${tabIsNotebook ? ' is-nb-tab' : ''}`}
                          title={isDraftTab ? `${title} (${t('draftUnsaved')})` : tab.path}
                          onClick={() => openNote(tab.path, { pane: effectiveSplit ? activePane : 'primary' })}
                          onAuxClick={(e) => {
                            if (e.button === 1 && !tab.pinned) {
                              e.preventDefault();
                              void handleCloseTab(tab.path);
                            }
                          }}
                          onContextMenu={(e) => openTabContextMenu(e, tab)}
                        >
                          {tab.pinned && (
                            <span className="ne-tab-pin">
                              <Icon name="pin" size={10} />
                            </span>
                          )}
                          {isDraftTab && <span className="ne-tab-dirty-dot" aria-hidden="true" />}
                          {(tabIsHtml || tabIsNotebook) && (
                            <span className="ne-tab-doc-ic" aria-hidden="true">
                              <Icon name={tabIsHtml ? 'globe' : 'code'} size={12} />
                            </span>
                          )}
                          <span className="ne-tab-title truncate">{title}</span>
                          {!tab.pinned && (
                            <button
                              type="button"
                              className="ne-tab-x"
                              aria-label={t('tabClose')}
                              onClick={(e) => {
                                e.stopPropagation();
                                void handleCloseTab(tab.path);
                              }}
                            >
                              <Icon name="x" size={10} />
                            </button>
                          )}
                        </div>
                      );
                    })}
                    <button
                      type="button"
                      className="icon-btn ne-tab-add"
                      title={t('newNote')}
                      aria-label={t('newNote')}
                      onClick={() => handleInstantCreate()}
                    >
                      <Icon name="plus" size={13} />
                    </button>
                  </div>

                  <div className="ne-tabs-right">
                    {/* Doc-kind-aware Mode Switcher (Markdown: Live/Source/Read, HTML: Preview/Split/Source, Notebook: Notebook/Raw JSON) */}
                    {activeDocKind === 'html' ? (
                      <div className="ne-mode-seg" role="group" aria-label={t('htmlViewMode')}>
                        <button
                          type="button"
                          className={`ne-mode-btn ${htmlMode === 'preview' ? 'active' : ''}`}
                          onClick={() => setHtmlModePersisted('preview')}
                        >
                          {t('htmlModePreview')}
                        </button>
                        {!effectiveSplit && (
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
                    ) : activeDocKind === 'notebook' ? (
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
                    ) : (
                      <div className="ne-mode-seg" role="group" aria-label={t('modeLive')}>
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
                    )}

                    <button
                      type="button"
                      className={`icon-btn ne-hist-btn${effectiveSplit ? ' active' : ''}`}
                      title={effectiveSplit ? t('closeSplit') : t('splitView')}
                      aria-label={effectiveSplit ? t('closeSplit') : t('splitView')}
                      aria-pressed={effectiveSplit}
                      onClick={toggleSplitView}
                    >
                      <Icon name="columns" size={14} />
                    </button>

                    <button
                      type="button"
                      className={`ne-outline-btn ne-ai-btn ${dockOpen && dockTab === 'ai' ? 'active' : ''}`}
                      title={`${t('aiSideTitle')} (${MOD}+J)`}
                      onClick={() => toggleRightDock('ai')}
                    >
                      <Icon name="sideChat" size={13} />
                      <span>{t('dockAi')}</span>
                    </button>

                    <button
                      type="button"
                      className={`icon-btn ne-hist-btn${dockOpen && dockTab !== 'ai' ? ' active' : ''}`}
                      title={t('inspector')}
                      aria-label={t('inspector')}
                      onClick={() => toggleRightDock(dockTab === 'ai' ? 'links' : dockTab)}
                    >
                      <Icon name="panelRight" size={14} />
                    </button>
                  </div>
                </div>
              )}

              {/* Mobile Compact Top Actions Bar for Mode Switcher + Right Dock Tabs */}
              {narrow && activeDetail && (
                <div className="ne-mobile-dock-bar">
                  {activeDocKind === 'html' ? (
                    <div className="ne-mode-seg" role="group" aria-label={t('htmlViewMode')}>
                      <button
                        type="button"
                        className={`ne-mode-btn ${htmlMode !== 'source' ? 'active' : ''}`}
                        onClick={() => setHtmlModePersisted('preview')}
                      >
                        {t('htmlModePreview')}
                      </button>
                      <button
                        type="button"
                        className={`ne-mode-btn ${htmlMode === 'source' ? 'active' : ''}`}
                        onClick={() => setHtmlModePersisted('source')}
                      >
                        {t('htmlModeSource')}
                      </button>
                    </div>
                  ) : activeDocKind === 'notebook' ? (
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
                  ) : (
                    <div className="ne-mode-seg">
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
                  )}
                  <div className="ne-mobile-dock-acts">
                    <button
                      type="button"
                      className={`icon-btn ne-hist-btn ${dockOpen && dockTab === 'links' ? 'active' : ''}`}
                      title={t('dockLinks')}
                      aria-label={t('dockLinks')}
                      onClick={() => toggleRightDock('links')}
                    >
                      <Icon name="link" size={14} />
                    </button>
                    <button
                      type="button"
                      className={`icon-btn ne-hist-btn ${dockOpen && dockTab === 'outline' ? 'active' : ''}`}
                      title={t('dockOutline')}
                      aria-label={t('dockOutline')}
                      onClick={() => toggleRightDock('outline')}
                    >
                      <Icon name="outline" size={14} />
                    </button>
                    <button
                      type="button"
                      className={`icon-btn ne-hist-btn ${dockOpen && dockTab === 'graph' ? 'active' : ''}`}
                      title={t('dockGraph')}
                      aria-label={t('dockGraph')}
                      onClick={() => toggleRightDock('graph')}
                    >
                      <Icon name="graph" size={14} />
                    </button>
                    <button
                      type="button"
                      className={`ne-outline-btn ne-ai-btn ${dockOpen && dockTab === 'ai' ? 'active' : ''}`}
                      onClick={() => toggleRightDock('ai')}
                    >
                      <Icon name="sideChat" size={13} />
                      <span>{t('dockAi')}</span>
                    </button>
                  </div>
                </div>
              )}

              {/* Primary + Optional Secondary Split Document Panes */}
              <div ref={panesRowRef} className={`ne-panes-row${effectiveSplit ? ' is-split' : ''}`}>
                <div
                  className="ne-pane-slot"
                  style={effectiveSplit ? { flex: `0 0 ${splitRatio * 100}%` } : undefined}
                >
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
                    onRenamedNote={(oldPath, nextNote) => propagatePathRename(oldPath, nextNote.meta.path, false)}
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
                  />
                </div>

                {effectiveSplit && (
                  <>
                    <div
                      className={`note-col-resizer note-split-resizer${draggingPane === 'split' ? ' dragging' : ''}`}
                      role="separator"
                      aria-orientation="vertical"
                      aria-label={t('resizePane')}
                      title={t('resizePaneHint')}
                      onMouseDown={startSplitRatioResize}
                      onDoubleClick={() => setSplitRatio(0.5)}
                    />
                    <div className="ne-pane-slot grow">
                      <NoteDocumentPane
                        ref={secondaryPaneRef}
                        paneId="secondary"
                        isActivePane={activePane === 'secondary'}
                        isSplit
                        src={src}
                        vaultId={vaultId}
                        vaultName={activeVault?.name ?? t('defaultVault')}
                        notePath={secondaryPath}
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
                        onRenamedNote={(oldPath, nextNote) => propagatePathRename(oldPath, nextNote.meta.path, false)}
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
                onMouseDown={(e) =>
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
        <div className="modal-bg" onClick={() => setHistoryOpen(false)}>
          <div className="modal ui-modal notes-history-modal" onClick={(e) => e.stopPropagation()}>
            <div className="ui-modal-hd">
              <h3>{`${t('historyTitle')} · ${activeDetail.meta.title}`}</h3>
              <button type="button" className="icon-btn" onClick={() => setHistoryOpen(false)} aria-label={t('close')}>
                <Icon name="x" size={14} />
              </button>
            </div>
            <div className="ui-modal-body nh-body">
              {historyLoading ? (
                <div className="nh-empty">{t('historyLoading')}</div>
              ) : historyEntries.length === 0 ? (
                <div className="nh-empty">{t('historyEmpty')}</div>
              ) : (
                <div className="nh-list">
                  {historyEntries.map((entry) => {
                    const actorLabel =
                      entry.actor === 'ai'
                        ? t('historyActorAi')
                        : entry.actor === 'restore'
                          ? t('historyActorRestore')
                          : t('historyActorUser');
                    const actorCls = entry.actor === 'ai' ? 'ai' : entry.actor === 'restore' ? 'restore' : 'user';
                    const dateStr = new Date(entry.createdAt).toLocaleString();
                    return (
                      <div key={entry.undoId} className="nh-row">
                        <div className="nh-row-main">
                          <div className="nh-row-meta">
                            <span className={`nh-actor ${actorCls}`}>{actorLabel}</span>
                            <span className="nh-time" title={dateStr}>{`${timeAgo(entry.createdAt)} · ${dateStr}`}</span>
                            <span className="nh-bytes">{`${entry.bytes} B`}</span>
                          </div>
                          <div className={`nh-preview ${entry.preview ? '' : 'empty'}`}>
                            {entry.preview || t('historyEmptySnapshot')}
                          </div>
                        </div>
                        <button
                          type="button"
                          className="btn soft xs nh-restore-btn"
                          disabled={restoringId !== null}
                          onClick={() => void handleRestoreSnapshot(entry.undoId)}
                        >
                          <Icon name="undo" size={12} />
                          <span>{t('historyRestore')}</span>
                        </button>
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
            <div className="ui-modal-ft">
              <button type="button" className="btn primary" onClick={() => setHistoryOpen(false)}>
                {t('close')}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Notes & AI MCP Settings Modal */}
      {settingsOpen && (
        <div className="modal-bg" onClick={() => setSettingsOpen(false)}>
          <div className="modal ui-modal notes-settings-modal" onClick={(e) => e.stopPropagation()}>
            <div className="ui-modal-hd">
              <h3>{t('settingsTitle')}</h3>
              <button type="button" className="icon-btn" onClick={() => setSettingsOpen(false)} aria-label={t('close')}>
                <Icon name="x" size={14} />
              </button>
            </div>
            <div className="ui-modal-body notes-set-bd">
              <label className="notes-set-toggle">
                <input
                  type="checkbox"
                  checked={bootstrap.settings.mcpEnabled}
                  onChange={async (e) => {
                    await notesCall('notes.settings.set', { mcpEnabled: e.target.checked }, src).catch(errorToast);
                    void refreshNotesBootstrap(src || undefined);
                  }}
                />
                <div className="notes-set-toggle-copy">
                  <div className="notes-set-lbl">{t('mcpEnabledLabel')}</div>
                  <div className="muted small">{t('mcpEnabledHint')}</div>
                </div>
              </label>

              <label className={`notes-set-toggle ${!bootstrap.settings.mcpEnabled ? 'disabled' : ''}`}>
                <input
                  type="checkbox"
                  disabled={!bootstrap.settings.mcpEnabled}
                  checked={bootstrap.settings.writePolicy !== 'readonly'}
                  onChange={async (e) => {
                    const nextPolicy = e.target.checked ? 'direct' : 'readonly';
                    await notesCall('notes.settings.set', { writePolicy: nextPolicy }, src).catch(errorToast);
                    void refreshNotesBootstrap(src || undefined);
                  }}
                />
                <div className="notes-set-toggle-copy">
                  <div className="notes-set-lbl">{t('allowAiWriteLabel')}</div>
                  <div className="muted small">{t('allowAiWriteHint')}</div>
                </div>
              </label>

              <div className="notes-set-section">
                <div className="notes-set-section-hd">{t('artifactsSectionTitle')}</div>

                <label className={`notes-set-toggle ${!bootstrap.settings.mcpEnabled ? 'disabled' : ''}`}>
                  <input
                    type="checkbox"
                    disabled={!bootstrap.settings.mcpEnabled}
                    checked={bootstrap.settings.artifactEnabled ?? true}
                    onChange={async (e) => {
                      await notesCall('notes.settings.set', { artifactEnabled: e.target.checked }, src).catch(errorToast);
                      void refreshNotesBootstrap(src || undefined);
                    }}
                  />
                  <div className="notes-set-toggle-copy">
                    <div className="notes-set-lbl">{t('artifactEnabledLabel')}</div>
                    <div className="muted small">{t('artifactEnabledHint')}</div>
                  </div>
                </label>

                <div className={`notes-set-field ${!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true) ? 'disabled' : ''}`}>
                  <label className="notes-set-field-lbl" htmlFor="notes-set-art-vault">
                    {t('artifactVaultLabel')}
                  </label>
                  <select
                    id="notes-set-art-vault"
                    className="notes-set-select"
                    disabled={!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true)}
                    value={bootstrap.settings.artifactVaultId ?? ''}
                    onChange={async (e) => {
                      await notesCall('notes.settings.set', { artifactVaultId: e.target.value || null }, src).catch(errorToast);
                      void refreshNotesBootstrap(src || undefined);
                    }}
                  >
                    <option value="">{t('artifactVaultDefault')}</option>
                    {vaults.map((v) => (
                      <option key={v.id} value={v.id}>
                        {v.name}
                      </option>
                    ))}
                  </select>
                </div>

                <div className={`notes-set-field ${!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true) ? 'disabled' : ''}`}>
                  <label className="notes-set-field-lbl" htmlFor="notes-set-art-folder">
                    {t('artifactFolderLabel')}
                  </label>
                  <input
                    id="notes-set-art-folder"
                    type="text"
                    className="notes-set-input"
                    disabled={!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true)}
                    defaultValue={bootstrap.settings.artifactFolder ?? 'AI Artifacts'}
                    key={`af-${bootstrap.settings.artifactFolder ?? 'AI Artifacts'}`}
                    placeholder={t('artifactFolderPlaceholder')}
                    onBlur={async (e) => {
                      const next = e.target.value.trim() || 'AI Artifacts';
                      if (next === (bootstrap.settings.artifactFolder ?? 'AI Artifacts')) return;
                      await notesCall('notes.settings.set', { artifactFolder: next }, src).catch(errorToast);
                      void refreshNotesBootstrap(src || undefined);
                    }}
                  />
                </div>

                <div className={`notes-set-field ${!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true) ? 'disabled' : ''}`}>
                  <label className="notes-set-field-lbl" htmlFor="notes-set-art-group">
                    {t('artifactGroupByLabel')}
                  </label>
                  <select
                    id="notes-set-art-group"
                    className="notes-set-select"
                    disabled={!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true)}
                    value={bootstrap.settings.artifactGroupBy ?? 'project'}
                    onChange={async (e) => {
                      await notesCall('notes.settings.set', { artifactGroupBy: e.target.value }, src).catch(errorToast);
                      void refreshNotesBootstrap(src || undefined);
                    }}
                  >
                    <option value="project">{t('artifactGroupByProject')}</option>
                    <option value="date">{t('artifactGroupByDate')}</option>
                    <option value="flat">{t('artifactGroupByFlat')}</option>
                  </select>
                </div>

                <div className={`notes-set-field ${!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true) || bootstrap.settings.writePolicy === 'readonly' ? 'disabled' : ''}`}>
                  <label className="notes-set-field-lbl" htmlFor="notes-set-art-wmode">
                    {t('artifactWriteModeLabel')}
                  </label>
                  <select
                    id="notes-set-art-wmode"
                    className="notes-set-select"
                    disabled={!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true) || bootstrap.settings.writePolicy === 'readonly'}
                    value={bootstrap.settings.artifactWriteMode ?? 'direct'}
                    onChange={async (e) => {
                      await notesCall('notes.settings.set', { artifactWriteMode: e.target.value }, src).catch(errorToast);
                      void refreshNotesBootstrap(src || undefined);
                    }}
                  >
                    <option value="direct">{t('artifactWriteModeDirect')}</option>
                    <option value="followPolicy">{t('artifactWriteModeFollowPolicy')}</option>
                  </select>
                  <div className="muted small">{t('artifactWriteModeHint')}</div>
                </div>

                <label
                  className={`notes-set-toggle ${!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true) || bootstrap.settings.writePolicy === 'readonly' ? 'disabled' : ''}`}
                >
                  <input
                    type="checkbox"
                    disabled={!bootstrap.settings.mcpEnabled || !(bootstrap.settings.artifactEnabled ?? true) || bootstrap.settings.writePolicy === 'readonly'}
                    checked={bootstrap.settings.allowArtifactsInPlan ?? true}
                    onChange={async (e) => {
                      await notesCall('notes.settings.set', { allowArtifactsInPlan: e.target.checked }, src).catch(errorToast);
                      void refreshNotesBootstrap(src || undefined);
                    }}
                  />
                  <div className="notes-set-toggle-copy">
                    <div className="notes-set-lbl">{t('allowArtifactsInPlanLabel')}</div>
                    <div className="muted small">{t('allowArtifactsInPlanHint')}</div>
                  </div>
                </label>
              </div>
            </div>
            <div className="ui-modal-ft">
              <button type="button" className="btn primary" onClick={() => setSettingsOpen(false)}>
                {t('close')}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
