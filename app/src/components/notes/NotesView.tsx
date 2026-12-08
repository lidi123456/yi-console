// Minimalist 3-Column Unified Notes & Requirements Workspace (`yi-notes`).
// Layout discipline:
// - Normal desktop: App Sidebar + Unified Note List (280px, vault switcher / search / scope tabs / bottom folders & tags) + Centered 700px Editor.
// - With AI Side-Chat open: Note List auto-folds (toggleable via topbar button) so Editor + 380px AI Side-Chat stay at 3 calm columns.
// - Right Inspector (Linked Sessions / Backlinks / Outline) is closed by default; Backlinks also render cleanly at bottom of the prose.
// - Mobile: Clean single-column list -> detail with compact 1-line properties pill strip and bottom-sheet AI Side-Chat.

import { useCallback, useEffect, useMemo, useRef, useState, type CSSProperties } from 'react';
import { useBack } from '../../back';
import { unmapHost } from '../../bots';
import { addContextRefToChat, extractNoteImageRefs } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import {
  dismissNoteActivity,
  effectiveNotesSrc,
  invalidateNoteAsset,
  listRemoteDesktopSources,
  loadNoteAssetUrl,
  notesCall,
  openQuickCapture,
  openQuickSwitcher,
  pickLocalFolder,
  refreshNotesBootstrap,
  setNotesSource,
  useNotesState,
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
import { isHostSession, type SessionInfo } from '../../types';
import { isMobile, lsGet, lsSet, timeAgo } from '../../util';
import { Icon } from '../Icon';
import { openImage } from '../Lightbox';
import { MOD } from '../Palette';
import { askConfirm, askText, openMenu, type MenuItem } from '../Overlay';
import { NoteAiSidePane } from './NoteAiSidePane';
import { NoteFindBar, type NoteFindBarHandle } from './NoteFindBar';
import { NoteFloatingToc } from './NoteFloatingToc';
import { EMPTY_FIND_STATE, type NoteFindQuery, type NoteFindState } from './noteSearch';
import {
  applySingleDiffHunk,
  computeNoteDiff,
  mergeFrontmatterWithBody,
  rejectSingleDiffHunk,
  splitFrontmatter,
} from './noteDiff';
import { NoteEditor, type NoteEditorHandle, type NoteEditorMode, type NoteSelectionContext } from './NoteEditor';
import { NoteInspector } from './NoteInspector';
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
import { NotesKanban } from './NotesKanban';
import { PropertiesPanel, statusLabel } from './PropertiesPanel';

const t = getT('notes');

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

const WORKSPACE_STATE_KEY = 'notes-workspace-state';

const LIST_WIDTH_DEFAULT = 276;
const LIST_WIDTH_MIN = 200;
const LIST_WIDTH_MAX = 480;
const AI_WIDTH_DEFAULT = 380;
const AI_WIDTH_MIN = 300;
const AI_WIDTH_MAX = 680;
const INSPECTOR_WIDTH_DEFAULT = 280;
const INSPECTOR_WIDTH_MIN = 220;
const INSPECTOR_WIDTH_MAX = 420;
const EDITOR_MIN_WIDTH = 320;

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
  aiSideOpen?: boolean;
  listCollapsed?: boolean;
  listPinnedWhileAi?: boolean;
  inspectorOpen?: boolean;
  wideCanvas?: boolean;
  listWidth?: number;
  aiSideWidth?: number;
  inspectorWidth?: number;
  lastPathByVault?: Record<string, string>;
}

const scrollTopByNote = new Map<string, number>();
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
  if (typeof raw.aiSideOpen === 'boolean') out.aiSideOpen = raw.aiSideOpen;
  if (typeof raw.listCollapsed === 'boolean') out.listCollapsed = raw.listCollapsed;
  if (typeof raw.listPinnedWhileAi === 'boolean') out.listPinnedWhileAi = raw.listPinnedWhileAi;
  if (typeof raw.inspectorOpen === 'boolean') out.inspectorOpen = raw.inspectorOpen;
  if (typeof raw.wideCanvas === 'boolean') out.wideCanvas = raw.wideCanvas;
  if (typeof raw.listWidth === 'number' && Number.isFinite(raw.listWidth)) {
    out.listWidth = clampNum(raw.listWidth, LIST_WIDTH_MIN, LIST_WIDTH_MAX);
  }
  if (typeof raw.aiSideWidth === 'number' && Number.isFinite(raw.aiSideWidth)) {
    out.aiSideWidth = clampNum(raw.aiSideWidth, AI_WIDTH_MIN, AI_WIDTH_MAX);
  }
  if (typeof raw.inspectorWidth === 'number' && Number.isFinite(raw.inspectorWidth)) {
    out.inspectorWidth = clampNum(raw.inspectorWidth, INSPECTOR_WIDTH_MIN, INSPECTOR_WIDTH_MAX);
  }
  if (raw.lastPathByVault && typeof raw.lastPathByVault === 'object') {
    const clean: Record<string, string> = {};
    for (const [k, v] of Object.entries(raw.lastPathByVault)) {
      if (typeof v === 'string' && v) clean[k] = v;
    }
    out.lastPathByVault = clean;
  }
  return out;
}

function writeWorkspaceState(updater: (cur: PersistedWorkspaceState) => PersistedWorkspaceState) {
  lsSet(WORKSPACE_STATE_KEY, updater(readWorkspaceState()));
}

export function NotesView({ vaultId: initVaultId, path: initPath, src: initSrc }: NotesViewProps) {
  const [, lang] = useLang();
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
  const initialSelectedPath =
    initPath ?? (resolvedSrc !== null ? savedWs.lastPathByVault?.[`${resolvedSrc}::${initialVaultId}`] ?? null : null);
  const hydratedVaultKeyRef = useRef<string | null>(
    sourceReady && (Boolean(initVaultId) || !bootstrap?.activeVaultId || vaults.some((v) => v.id === initialVaultId))
      ? `${src}::${initialVaultId}`
      : null,
  );

  const [vaultId, setVaultId] = useState<string>(initialVaultId);
  const [scope, setScope] = useState<ScopeFilter>(savedWs.scope ?? { kind: 'all' });
  const [displayMode, setDisplayMode] = useState<'notes' | 'kanban'>(() => lsGet('notes-view-mode', 'notes') as 'notes' | 'kanban');
  const [editorMode, setEditorMode] = useState<NoteEditorMode>(() => lsGet('notes-ed-mode', 'live') as NoteEditorMode);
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

  const [listData, setListData] = useState<NotesListResult | null>(null);
  const [searchNotes, setSearchNotes] = useState<NoteMeta[] | null>(null);
  const [selectedPath, setSelectedPath] = useState<string | null>(initialSelectedPath);
  const [detail, setDetail] = useState<NoteDetail | null>(null);
  const [saveState, setSaveState] = useState<'idle' | 'saving' | 'saved' | 'conflict'>('idle');

  // Restore last open panes, collapse state, canvas width, and resizable pane widths across tab switches and restarts
  const [inspectorOpen, setInspectorOpen] = useState<boolean>(savedWs.inspectorOpen ?? false);
  const [aiSideOpen, setAiSideOpen] = useState<boolean>(savedWs.aiSideOpen ?? false);
  const [listCollapsed, setListCollapsed] = useState<boolean>(savedWs.listCollapsed ?? false);
  const [listPinnedWhileAi, setListPinnedWhileAi] = useState<boolean>(savedWs.listPinnedWhileAi ?? false);
  const [wideCanvas, setWideCanvas] = useState<boolean>(savedWs.wideCanvas ?? false);
  const [listWidth, setListWidth] = useState<number>(savedWs.listWidth ?? LIST_WIDTH_DEFAULT);
  const [aiSideWidth, setAiSideWidth] = useState<number>(savedWs.aiSideWidth ?? AI_WIDTH_DEFAULT);
  const [inspectorWidth, setInspectorWidth] = useState<number>(savedWs.inspectorWidth ?? INSPECTOR_WIDTH_DEFAULT);
  const [draggingPane, setDraggingPane] = useState<'list' | 'ai' | 'inspector' | null>(null);
  const splitRef = useRef<HTMLDivElement>(null);
  const paneResizeCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => paneResizeCleanupRef.current?.(), []);
  const [mobileDetailOpen, setMobileDetailOpen] = useState<boolean>(
    Boolean(initPath) || (lastMobileDetailOpen && Boolean(initialSelectedPath)),
  );
  const docScrollRef = useRef<HTMLDivElement>(null);
  const titleInputRef = useRef<HTMLInputElement>(null);
  const focusTitlePathRef = useRef<string | null>(null);
  const aiSideOpenRef = useRef(aiSideOpen);
  aiSideOpenRef.current = aiSideOpen;
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [historyLoading, setHistoryLoading] = useState(false);
  const [historyEntries, setHistoryEntries] = useState<NoteHistoryEntry[]>([]);
  const [restoringId, setRestoringId] = useState<string | null>(null);
  const [whiteboardTrigger, setWhiteboardTrigger] = useState(0);
  const [jumpLine, setJumpLine] = useState<{ line: number; seq: number } | null>(null);
  const [aiSelection, setAiSelection] = useState<NoteSelectionContext | null>(null);
  // Local override for partial hunk rejection before final apply
  const [pendingOverrides, setPendingOverrides] = useState<Record<string, string>>({});
  const [historyState, setHistoryState] = useState<{ canUndo: boolean; canRedo: boolean }>({
    canUndo: false,
    canRedo: false,
  });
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
  const findBarRef = useRef<NoteFindBarHandle>(null);
  const findOpenRef = useRef(findOpen);
  findOpenRef.current = findOpen;
  const findQueryRef = useRef(findQuery);
  findQueryRef.current = findQuery;
  const editorModeRef = useRef(editorMode);
  editorModeRef.current = editorMode;

  const [titleDraft, setTitleDraft] = useState('');
  const editorRef = useRef<NoteEditorHandle>(null);
  const titleCommitRef = useRef(false);
  const detailRef = useRef<NoteDetail | null>(null);
  useEffect(() => {
    detailRef.current = detail;
  }, [detail]);

  const saveTimerRef = useRef<number | null>(null);
  const draftRawRef = useRef<{ src: string; vaultId: string; path: string; raw: string; etag: string } | null>(null);
  const partialPendingEtagsRef = useRef<Record<string, string>>({});
  const loadSeqRef = useRef(0);
  const activeNoteKeyRef = useRef<string>(`${src}::${vaultId}::${selectedPath ?? ''}`);
  activeNoteKeyRef.current = `${src}::${vaultId}::${selectedPath ?? ''}`;
  const isConflictError = (e: unknown) =>
    rpcErrorCode(e) === RPC_ERR.CONFLICT || rpcErrorDetail(e)?.key === 'notes.conflict';

  useBack(settingsOpen, () => setSettingsOpen(false));
  useBack(historyOpen, () => setHistoryOpen(false));
  useBack(inspectorOpen, () => setInspectorOpen(false));
  useBack(mobileDetailOpen && !aiSideOpen, () => setMobileDetailOpen(false));

  // Initial bootstrap
  useEffect(() => {
    void refreshNotesBootstrap(initSrc);
  }, [initSrc]);

  // Sync active vaultId when bootstrap loads or remote source resolves, restoring remembered note per vault
  useEffect(() => {
    if (!sourceReady) return;
    if (initVaultId) {
      const vk = `${src}::${initVaultId}`;
      if (vaultId !== initVaultId || hydratedVaultKeyRef.current !== vk) {
        hydratedVaultKeyRef.current = vk;
        setVaultId(initVaultId);
        if (!initPath) {
          setSelectedPath(readWorkspaceState().lastPathByVault?.[vk] ?? null);
        }
      }
      return;
    }
    if (bootstrap?.activeVaultId && !vaults.some((v) => v.id === vaultId)) {
      const nextVid = bootstrap.activeVaultId;
      const vk = `${src}::${nextVid}`;
      hydratedVaultKeyRef.current = vk;
      setVaultId(nextVid);
      if (!initPath) {
        setSelectedPath(readWorkspaceState().lastPathByVault?.[vk] ?? null);
      }
      return;
    }
    const vk = `${src}::${vaultId}`;
    if (hydratedVaultKeyRef.current !== vk) {
      hydratedVaultKeyRef.current = vk;
      if (!initPath) {
        setSelectedPath(readWorkspaceState().lastPathByVault?.[vk] ?? null);
      }
    }
  }, [sourceReady, src, initVaultId, initPath, bootstrap?.activeVaultId, vaults, vaultId]);

  useEffect(() => {
    if (initPath) {
      setSelectedPath(initPath);
      setMobileDetailOpen(true);
    }
  }, [initPath]);

  // Persist workspace view state so switching away and returning restores the exact note, vault, filters, and panes
  useEffect(() => {
    lastMobileDetailOpen = mobileDetailOpen;
  }, [mobileDetailOpen]);

  useEffect(() => {
    if (!sourceReady) return;
    const vk = `${src}::${vaultId}`;
    const canPersistPath = hydratedVaultKeyRef.current === vk;
    writeWorkspaceState((cur) => {
      const nextMap = { ...(cur.lastPathByVault ?? {}) };
      if (canPersistPath) {
        if (selectedPath) nextMap[vk] = selectedPath;
        else delete nextMap[vk];
      }
      return {
        ...cur,
        vaultId: canPersistPath ? vaultId : cur.vaultId,
        scope,
        sort,
        navMode,
        timelineDensity,
        expandedFolders,
        pinnedOpen,
        tagsOpen,
        aiSideOpen,
        listCollapsed,
        listPinnedWhileAi,
        inspectorOpen,
        wideCanvas,
        listWidth,
        aiSideWidth,
        inspectorWidth,
        lastPathByVault: nextMap,
      };
    });
  }, [
    sourceReady,
    src,
    vaultId,
    selectedPath,
    scope,
    sort,
    navMode,
    timelineDensity,
    expandedFolders,
    pinnedOpen,
    tagsOpen,
    aiSideOpen,
    listCollapsed,
    listPinnedWhileAi,
    inspectorOpen,
    wideCanvas,
    listWidth,
    aiSideWidth,
    inspectorWidth,
  ]);

  // Auto-expand ancestor folders whenever the active note changes (Quick Switcher, wikilinks, subfolder creation)
  useEffect(() => {
    if (!selectedPath) return;
    const ancs = ancestorFolders(selectedPath);
    if (ancs.length === 0) return;
    setExpandedFolders((cur) => {
      const missing = ancs.filter((a) => !cur.includes(a));
      return missing.length > 0 ? [...cur, ...missing] : cur;
    });
  }, [selectedPath]);

  // On first visit with no persisted folder state, open up to the first 3 top-level folders so structure is discoverable
  useEffect(() => {
    if (didSeedExpandedRef.current || !listData || listData.folders.length === 0) return;
    didSeedExpandedRef.current = true;
    const seed = listData.folders.slice(0, 3).map((f) => f.path);
    setExpandedFolders((cur) => Array.from(new Set([...cur, ...seed])));
  }, [listData]);

  // Auto-focus and select inline title immediately after instant note creation (`+`)
  useEffect(() => {
    if (!detail || focusTitlePathRef.current !== detail.meta.path) return;
    focusTitlePathRef.current = null;
    window.requestAnimationFrame(() => {
      const el = titleInputRef.current;
      if (el) {
        el.focus();
        el.select();
      }
    });
  }, [detail]);

  // Restore saved document scroll offset when returning to a previously viewed note
  useEffect(() => {
    if (!detail) return;
    const key = `${src}::${detail.meta.vaultId}::${detail.meta.path}`;
    const savedTop = scrollTopByNote.get(key);
    if (typeof savedTop === 'number' && savedTop > 0) {
      window.requestAnimationFrame(() => {
        if (docScrollRef.current) docScrollRef.current.scrollTop = savedTop;
      });
    }
  }, [src, detail?.meta.vaultId, detail?.meta.path]);

  // Fetch filtered note list for active vault
  const loadList = useCallback(
    async (refresh = false) => {
      if (!bootstrap) return;
      const args: Record<string, unknown> = { vaultId, sort, refresh };
      if (scope.kind === 'folder') args.folder = scope.folder;
      if (scope.kind === 'project') args.project = scope.project;
      if (scope.kind === 'tag') args.tag = scope.tag;
      if (scope.kind === 'pinned') args.pinnedOnly = true;
      if (scope.kind === 'todos') args.todosOnly = true;
      if (scope.kind === 'inbox') args.inboxOnly = true;
      if (scope.kind === 'trash') args.trash = true;
      try {
        const res = await notesCall<NotesListResult>('notes.list', args, src);
        setListData(res);
      } catch (e) {
        errorToast(e);
      }
    },
    [bootstrap, vaultId, scope, sort, src],
  );

  useEffect(() => {
    void loadList(false);
  }, [loadList, ns.version]);

  // Search debounce with stale-response cancellation
  useEffect(() => {
    const q = query.trim();
    if (!q) {
      setSearchNotes(null);
      return;
    }
    let alive = true;
    const timer = window.setTimeout(async () => {
      try {
        const res = await notesCall<{ hits: SearchHit[] }>('notes.search', { vaultId, query: q, limit: 50 }, src);
        if (alive) setSearchNotes(res.hits.map((h) => h.meta));
      } catch {
        if (alive) setSearchNotes([]);
      }
    }, 140);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [query, vaultId, src, ns.version]);

  // Load selected note detail with monotonic sequence + active-key & in-flight draft guards
  const loadDetail = useCallback(
    async (targetPath: string | null, force = false) => {
      const seq = ++loadSeqRef.current;
      if (!targetPath || !bootstrap) {
        setDetail(null);
        return;
      }
      const reqKey = `${src}::${vaultId}::${targetPath}`;
      try {
        const d = await notesCall<NoteDetail>('notes.get', { vaultId, path: targetPath }, src);
        if (seq !== loadSeqRef.current || activeNoteKeyRef.current !== reqKey) return;
        // If the user started typing while this load was in flight, never clobber their local draft
        if (!force) {
          const curDraft = draftRawRef.current;
          if (
            curDraft &&
            curDraft.src === src &&
            curDraft.vaultId === vaultId &&
            curDraft.path === targetPath
          ) {
            if (d.meta.etag !== curDraft.etag) {
              setSaveState('conflict');
            }
            return;
          }
        }
        setDetail(d);
        setSaveState('saved');
      } catch (e) {
        if (seq !== loadSeqRef.current || activeNoteKeyRef.current !== reqKey) return;
        setDetail(null);
        // If a remembered note no longer exists on disk, clear selection so desktop falls back cleanly to the first note
        if (rpcErrorCode(e) === RPC_ERR.NOT_FOUND || rpcErrorDetail(e)?.key === 'notes.notFound') {
          setSelectedPath((cur) => (cur === targetPath ? null : cur));
          setMobileDetailOpen(false);
        }
      }
    },
    [bootstrap, vaultId, src],
  );

  useEffect(() => {
    void loadDetail(selectedPath);
  }, [selectedPath, loadDetail]);

  // Keep inline title input synchronized with the active note's saved title
  useEffect(() => {
    setTitleDraft(detail?.meta.title ?? '');
  }, [detail?.meta.vaultId, detail?.meta.path, detail?.meta.title]);

  // Reload active note on external vault change (Obsidian, AI MCP direct write, etc.)
  useEffect(() => {
    if (!selectedPath || !bootstrap) return;
    const reqKey = `${src}::${vaultId}::${selectedPath}`;
    if (
      draftRawRef.current &&
      draftRawRef.current.src === src &&
      draftRawRef.current.vaultId === vaultId &&
      draftRawRef.current.path === selectedPath
    ) {
      void notesCall<NoteDetail>('notes.get', { vaultId, path: selectedPath }, src)
        .then((disk) => {
          if (activeNoteKeyRef.current !== reqKey) return;
          const curDraft = draftRawRef.current;
          if (curDraft && curDraft.path === selectedPath && disk.meta.etag !== curDraft.etag) {
            setSaveState('conflict');
          }
        })
        .catch(() => {});
      return;
    }
    void loadDetail(selectedPath);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ns.version]);

  // Auto-select first note on desktop when none selected
  const visibleNotes = searchNotes ?? listData?.notes ?? [];
  useEffect(() => {
    if (!selectedPath && visibleNotes.length > 0 && !narrow) {
      setSelectedPath(visibleNotes[0].path);
    }
  }, [visibleNotes, selectedPath, narrow]);

  const openNoteFind = useCallback((expandReplace = false) => {
    if (!detailRef.current) return;
    const seed = editorRef.current?.getSelectedFindSeed() ?? '';
    const canReplace = editorModeRef.current !== 'read';
    const wantReplace = expandReplace && canReplace;
    if (seed) {
      setFindQuery((prev) => (prev.search === seed ? prev : { ...prev, search: seed }));
    }
    setFindOpen(true);
    if (wantReplace) {
      setFindReplaceOpen(true);
    } else if (!findOpenRef.current) {
      setFindReplaceOpen(false);
    }
    window.requestAnimationFrame(() => {
      if (wantReplace && (seed || findQueryRef.current.search)) {
        findBarRef.current?.focusReplace();
      } else {
        findBarRef.current?.focusSearch(true);
      }
    });
  }, []);

  const closeNoteFind = useCallback(() => {
    setFindOpen(false);
    setFindReplaceOpen(false);
    editorRef.current?.setFindQuery(null, { jump: false });
    setFindState(EMPTY_FIND_STATE);
    editorRef.current?.focusEditor();
  }, []);

  // Re-apply active in-note search whenever search terms, editor mode, or active note change
  useEffect(() => {
    if (!findOpen || !detail) return;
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
    detail?.meta.vaultId,
    detail?.meta.path,
  ]);

  // Global keyboard shortcuts inside NotesView: Ctrl+F (Find), Ctrl+H/Cmd+Alt+F (Replace), Ctrl+O (Quick Switcher), Ctrl+E (Live/Source), Ctrl+J (AI Side-Chat)
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (!(e.metaKey || e.ctrlKey)) return;
      const k = e.key.toLowerCase();

      const hasModal = Boolean(
        document.querySelector(
          '.excalidraw-modal-bg, .notes-qc-modal, .notes-history-modal, .notes-settings-modal, .modal.dlg, .nqs-modal',
        ),
      );
      const inAiSide = Boolean(
        document.activeElement instanceof HTMLElement && document.activeElement.closest('.nai-pane, .nai-sheet'),
      );

      // In-note Find (Ctrl/Cmd+F) and Replace (Ctrl+H on Win/Linux, Cmd+Alt+F on Mac)
      if (!hasModal && !inAiSide && detailRef.current) {
        if (k === 'f' && !e.shiftKey && !e.altKey) {
          e.preventDefault();
          openNoteFind(false);
          return;
        }
        if (
          (e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && k === 'h') ||
          (e.metaKey && e.altKey && !e.shiftKey && (k === 'f' || e.code === 'KeyF'))
        ) {
          e.preventDefault();
          openNoteFind(true);
          return;
        }
      }

      if (e.altKey) return;
      if ((e.key === '\\' || e.code === 'Backslash') && !e.shiftKey && !hasModal) {
        e.preventDefault();
        if (aiSideOpenRef.current) setListPinnedWhileAi((v) => !v);
        else setListCollapsed((v) => !v);
      } else if (k === 'o' && !e.shiftKey) {
        e.preventDefault();
        openQuickSwitcher();
      } else if (k === 'e' && !e.shiftKey) {
        e.preventDefault();
        setEditorMode((cur) => {
          const next: NoteEditorMode = cur === 'live' ? 'source' : 'live';
          lsSet('notes-ed-mode', next);
          return next;
        });
      } else if (k === 'j' && !e.shiftKey) {
        e.preventDefault();
        setAiSideOpen((v) => !v);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [openNoteFind]);

  // Debounced autosave with optimistic concurrency etag, in-flight keystroke preservation, and note-switch guards
  const commitSave = useCallback(
    async (
      path: string,
      raw: string,
      expectedEtag?: string,
      targetVaultId = vaultId,
      targetSrc = src,
    ): Promise<NoteDetail | null> => {
      const reqKey = `${targetSrc}::${targetVaultId}::${path}`;
      if (activeNoteKeyRef.current === reqKey) {
        setSaveState('saving');
      }
      try {
        const res = await notesCall<{ note: NoteDetail; undoId: string }>(
          'notes.save',
          { vaultId: targetVaultId, path, raw, expectedEtag },
          targetSrc,
        );
        const curDraft = draftRawRef.current;
        const sameDraftNote =
          curDraft &&
          curDraft.src === targetSrc &&
          curDraft.vaultId === targetVaultId &&
          curDraft.path === path;
        if (sameDraftNote && curDraft.raw !== raw) {
          // User kept typing while this save was in flight: advance base etag and keep the latest draft intact
          draftRawRef.current = { ...curDraft, etag: res.note.meta.etag };
          if (activeNoteKeyRef.current === reqKey) {
            setDetail((prev) =>
              prev && prev.meta.path === path ? { ...res.note, raw: curDraft.raw } : prev,
            );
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
        if (sameDraftNote) {
          draftRawRef.current = null;
        }
        if (activeNoteKeyRef.current === reqKey) {
          setDetail(res.note);
          setSaveState('saved');
        }
        return res.note;
      } catch (e: unknown) {
        if (isConflictError(e)) {
          if (activeNoteKeyRef.current === reqKey) {
            setSaveState('conflict');
          }
        } else {
          if (activeNoteKeyRef.current === reqKey) {
            setSaveState('idle');
          }
          errorToast(e);
        }
        return null;
      }
    },
    [vaultId, src],
  );

  const clearDraftForNote = useCallback((path: string, targetVaultId = vaultId, targetSrc = src) => {
    const cur = draftRawRef.current;
    if (cur && cur.src === targetSrc && cur.vaultId === targetVaultId && cur.path === path) {
      if (saveTimerRef.current) {
        window.clearTimeout(saveTimerRef.current);
        saveTimerRef.current = null;
      }
      draftRawRef.current = null;
    }
  }, [vaultId, src]);

  const flushPendingSaveAsync = useCallback(async (): Promise<NoteDetail | null> => {
    if (saveTimerRef.current) {
      window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = null;
    }
    const d = draftRawRef.current;
    if (!d) return null;
    return commitSave(d.path, d.raw, d.etag, d.vaultId, d.src);
  }, [commitSave]);

  const flushPendingSave = useCallback(() => {
    void flushPendingSaveAsync();
  }, [flushPendingSaveAsync]);

  useEffect(() => () => flushPendingSave(), [flushPendingSave]);

  const handleChangeRaw = useCallback(
    (nextRaw: string) => {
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
      setDetail((prev) => (prev && prev.meta.path === path ? { ...prev, raw: nextRaw } : prev));
      setSaveState('saving');
      if (saveTimerRef.current) window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = window.setTimeout(() => {
        saveTimerRef.current = null;
        const cur = draftRawRef.current;
        if (cur) void commitSave(cur.path, cur.raw, cur.etag, cur.vaultId, cur.src);
      }, 480);
    },
    [src, commitSave],
  );

  const handlePatchProperties = async (patch: Record<string, unknown>) => {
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
      const sameDraftNote =
        latestDraft &&
        latestDraft.src === targetSrc &&
        latestDraft.vaultId === targetVault &&
        latestDraft.path === targetPath;
      if (sameDraftNote && latestDraft.raw !== sentRaw) {
        // User typed while property patch was in flight: merge newly persisted frontmatter with latest body draft
        const mergedRaw = mergeFrontmatterWithBody(res.note.raw, latestDraft.raw, oldFmPrefix);
        draftRawRef.current = { ...latestDraft, raw: mergedRaw, etag: res.note.meta.etag };
        if (activeNoteKeyRef.current === reqKey) {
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
      if (sameDraftNote) {
        draftRawRef.current = null;
      }
      if (activeNoteKeyRef.current === reqKey) {
        detailRef.current = res.note;
        setDetail(res.note);
        setSaveState('saved');
      }
    } catch (e: unknown) {
      if (isConflictError(e)) {
        if (activeNoteKeyRef.current === reqKey) {
          setSaveState('conflict');
        }
      } else {
        if (activeNoteKeyRef.current === reqKey) {
          setSaveState('idle');
        }
        errorToast(e);
      }
    }
  };

  const selectNote = (path: string) => {
    // Update active key BEFORE flushing so the previous note's save finishes on disk without clobbering the new view
    activeNoteKeyRef.current = `${src}::${vaultId}::${path}`;
    flushPendingSave();
    setSelectedPath(path);
    setAiSelection(null);
    setMobileDetailOpen(true);
    if (displayMode === 'kanban') {
      setDisplayMode('notes');
      lsSet('notes-view-mode', 'notes');
    }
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
      selectNote(res.note.meta.path);
    } catch (e) {
      errorToast(e);
    }
  };

  const expandFolderPath = useCallback((folderPath: string) => {
    const clean = folderPath.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
    if (!clean) return;
    const toOpen = [...ancestorFolders(`${clean}/_`), clean];
    setExpandedFolders((cur) => {
      const missing = toOpen.filter((p) => !cur.includes(p));
      return missing.length > 0 ? [...cur, ...missing] : cur;
    });
  }, []);

  const toggleFolderExpanded = useCallback((folderPath: string) => {
    setExpandedFolders((cur) =>
      cur.includes(folderPath) ? cur.filter((p) => p !== folderPath) : [...cur, folderPath],
    );
  }, []);

  // Zero-friction instant create on clicking `+`: creates a blank note immediately and focuses its inline title
  const handleInstantCreate = async (folderOverride?: string) => {
    try {
      const folder = folderOverride !== undefined ? folderOverride : scope.kind === 'folder' ? scope.folder : '';
      const properties: Record<string, unknown> = {};
      if (scope.kind === 'todos') properties.status = 'todo';
      if (scope.kind === 'project') properties.project = scope.project;
      if (scope.kind === 'tag') properties.tags = [scope.tag];
      if (scope.kind === 'trash') setScope({ kind: 'all' });
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        {
          vaultId,
          folder,
          title: t('untitledNote'),
          body: '',
          properties: Object.keys(properties).length ? properties : undefined,
        },
        src,
      );
      if (folder) expandFolderPath(folder);
      focusTitlePathRef.current = res.note.meta.path;
      setDetail(res.note);
      setTitleDraft(res.note.meta.title);
      selectNote(res.note.meta.path);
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

  const handleMoveNote = async (fromPath: string, targetFolder: string) => {
    const toPath = computeMovedNotePath(fromPath, targetFolder);
    if (!toPath) return;
    const pendingDraft = draftRawRef.current;
    if (pendingDraft && pendingDraft.src === src && pendingDraft.vaultId === vaultId && pendingDraft.path === fromPath) {
      const flushed = await flushPendingSaveAsync();
      if (!flushed) return;
    }
    try {
      const res = await notesCall<{ note: NoteDetail; updatedLinks: number }>(
        'notes.rename',
        { vaultId, fromPath, toPath, updateLinks: true },
        src,
      );
      clearDraftForNote(fromPath, vaultId, src);
      if (activeNoteKeyRef.current === `${src}::${vaultId}::${fromPath}`) {
        detailRef.current = res.note;
        activeNoteKeyRef.current = `${src}::${res.note.meta.vaultId}::${res.note.meta.path}`;
        setSelectedPath(res.note.meta.path);
        setDetail(res.note);
        setTitleDraft(res.note.meta.title);
      }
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

  const startPaneResize = (
    e: React.MouseEvent,
    pane: 'list' | 'ai' | 'inspector',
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
    const otherW =
      (pane !== 'list' && showListCol ? listWidth : 0) +
      (pane !== 'ai' && aiSideOpen && detail ? aiSideWidth : 0) +
      (pane !== 'inspector' && inspectorOpen && detail ? inspectorWidth : 0);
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
      if (paneResizeCleanupRef.current === cleanup) {
        paneResizeCleanupRef.current = null;
      }
    };
    paneResizeCleanupRef.current = cleanup;
    window.addEventListener('mousemove', onMove);
    window.addEventListener('mouseup', cleanup);
    window.addEventListener('blur', cleanup);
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

  const handleOpenDaily = async () => {
    try {
      const res = await notesCall<{ note: NoteDetail }>('notes.daily', { vaultId }, src);
      setScope({ kind: 'all' });
      selectNote(res.note.meta.path);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleMountVault = async () => {
    let dir = !src ? await pickLocalFolder() : null;
    if (!dir) {
      dir = await askText({ title: t('mountVault'), placeholder: t('mountVaultPrompt') });
    }
    if (!dir?.trim()) return;
    const name = await askText({ title: t('mountVaultName'), placeholder: dir.split(/[/\\]/).filter(Boolean).pop() ?? 'Vault' });
    if (name === null) return;
    try {
      const v = await notesCall<{ id: string; name: string }>('notes.vaults.add', { rootPath: dir.trim(), name: name.trim() }, src);
      await notesCall('notes.settings.set', { activeVaultId: v.id }, src).catch(() => {});
      await refreshNotesBootstrap(src || undefined);
      toast(t('vaultMounted', { name: v.name }));
      setVaultId(v.id);
      setSelectedPath(null);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleUnmountVault = async (v: { id: string; name: string }) => {
    if (!(await askConfirm({ title: t('unmountConfirm', { name: v.name }), danger: true }))) return;
    try {
      await notesCall('notes.vaults.remove', { vaultId: v.id }, src);
      toast(t('vaultUnmounted', { name: v.name }));
      setVaultId('default');
      setSelectedPath(null);
      void refreshNotesBootstrap(src || undefined);
    } catch (e) {
      errorToast(e);
    }
  };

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
    const body = bodyOverride ?? ('body' in note ? note.body : meta.excerpt);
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
      {
        label: t('dispatchNewSession'),
        icon: 'spark',
        run: () => dispatchNoteToNewSession(target, false),
      },
      {
        label: t('dispatchPlanMode'),
        icon: 'book',
        run: () => dispatchNoteToNewSession(target, true),
      },
      ...(activeSessions.length > 0
        ? [
            '-' as const,
            ...activeSessions.slice(0, 5).map(({ hostId, s }) => ({
              label: `${t('dispatchExisting').replace('…', '')}: ${s.title || s.id.slice(0, 8)}`,
              icon: 'chat',
              run: async () => {
                addContextRefToChat(s.id, {
                  kind: 'note',
                  path: target.meta.path,
                  label: target.meta.title,
                  fromLine: 1,
                  toLine: Math.max(1, target.body.split('\n').length),
                  content: target.body,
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

  const handleExtractSelection = async (selectedText: string, replaceWith: (rep: string) => void) => {
    const firstLine = selectedText.split('\n')[0].replace(/^#+\s*/, '').trim().slice(0, 48);
    const title = (await askText({ title: t('extractToNote'), value: firstLine || 'Extracted Note' }))?.trim();
    if (!title) return;
    try {
      const folder = detail?.meta.folder ?? '';
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.create',
        { vaultId, folder, title, body: `${selectedText}\n` },
        src,
      );
      replaceWith(`[[${res.note.meta.title}]]`);
      toast(t('extractedNote', { title: res.note.meta.title }));
    } catch (e) {
      errorToast(e);
    }
  };

  const commitInlineTitle = async () => {
    const curDetail = detailRef.current;
    if (!curDetail || titleCommitRef.current) return;
    const clean = titleDraft.trim();
    if (!clean || clean === curDetail.meta.title) {
      setTitleDraft(curDetail.meta.title);
      return;
    }
    titleCommitRef.current = true;
    const curPath = curDetail.meta.path;
    const curVault = curDetail.meta.vaultId;
    const oldTitle = curDetail.meta.title;
    try {
      // If frontmatter explicitly defines a `title` property, patch it in place without renaming the file
      if (typeof curDetail.properties.title === 'string') {
        await handlePatchProperties({ title: clean });
        return;
      }
      const safeStem = clean.replace(/[\\/:*?"<>|]+/g, '-').replace(/^\.+/, '').trim();
      if (!safeStem) {
        setTitleDraft(oldTitle);
        return;
      }
      const toPath = curDetail.meta.folder ? `${curDetail.meta.folder}/${safeStem}.md` : `${safeStem}.md`;
      if (toPath === curPath) {
        setTitleDraft(oldTitle);
        return;
      }
      const pendingDraft = draftRawRef.current;
      if (pendingDraft && pendingDraft.src === src && pendingDraft.vaultId === curVault && pendingDraft.path === curPath) {
        const flushed = await flushPendingSaveAsync();
        if (!flushed) {
          setTitleDraft(oldTitle);
          return;
        }
      }
      const res = await notesCall<{ note: NoteDetail; updatedLinks: number }>(
        'notes.rename',
        { vaultId: curVault, fromPath: curPath, toPath, updateLinks: true },
        src,
      );
      clearDraftForNote(curPath, curVault, src);
      const nextNote = res.note;
      // Update ref synchronously so any follow-up onBlur before React commits sees the renamed title
      detailRef.current = nextNote;
      activeNoteKeyRef.current = `${src}::${nextNote.meta.vaultId}::${nextNote.meta.path}`;
      setSelectedPath(nextNote.meta.path);
      setDetail(nextNote);
      setTitleDraft(nextNote.meta.title);
      if (res.updatedLinks > 0) {
        toast(t('renamedNote', { count: res.updatedLinks }));
      }
    } catch (e) {
      setTitleDraft(oldTitle);
      errorToast(e);
    } finally {
      titleCommitRef.current = false;
    }
  };

  const handleRename = async () => {
    if (!detail) return;
    const curPath = detail.meta.path;
    const curVault = detail.meta.vaultId;
    const next = (await askText({ title: t('renameNote'), value: curPath, placeholder: t('renamePrompt') }))?.trim();
    if (!next || next === curPath) return;
    // Flush any debounced draft before renaming so recent keystrokes persist and won't save to the stale path
    const pendingDraft = draftRawRef.current;
    if (pendingDraft && pendingDraft.src === src && pendingDraft.vaultId === curVault && pendingDraft.path === curPath) {
      const flushed = await flushPendingSaveAsync();
      if (!flushed) return;
    }
    try {
      const res = await notesCall<{ note: NoteDetail; updatedLinks: number }>(
        'notes.rename',
        { vaultId: curVault, fromPath: curPath, toPath: next, updateLinks: true },
        src,
      );
      clearDraftForNote(curPath, curVault, src);
      detailRef.current = res.note;
      activeNoteKeyRef.current = `${src}::${res.note.meta.vaultId}::${res.note.meta.path}`;
      toast(t('renamedNote', { count: res.updatedLinks }));
      setSelectedPath(res.note.meta.path);
      setDetail(res.note);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleDelete = async (meta: NoteMeta, permanent = false) => {
    if (permanent && !(await askConfirm({ title: t('deletePermanentConfirm', { title: meta.title }), danger: true }))) return;
    clearDraftForNote(meta.path, meta.vaultId, src);
    try {
      const res = await notesCall<{ undoId?: string }>('notes.delete', { vaultId: meta.vaultId, path: meta.path, permanent }, src);
      if (selectedPath === meta.path) {
        activeNoteKeyRef.current = `${src}::${vaultId}::`;
        setSelectedPath(null);
        setDetail(null);
        setMobileDetailOpen(false);
      }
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

  const handleOpenWikilink = async (target: string) => {
    const clean = target.trim().toLowerCase();
    const hit = (listData?.notes ?? []).find(
      (n) => n.title.toLowerCase() === clean || n.path.toLowerCase().replace(/\.md$/, '') === clean,
    );
    if (hit) {
      selectNote(hit.path);
      return;
    }
    try {
      const res = await notesCall<{ note: NoteDetail }>('notes.create', { vaultId, title: target.trim() }, src);
      selectNote(res.note.meta.path);
    } catch (e) {
      errorToast(e);
    }
  };

  // Active pending AI write for the currently open note (supports per-hunk & full Accept/Reject, plus visual board review)
  const pendingWrites = bootstrap?.pending ?? [];
  const activePending = useMemo(() => {
    if (!detail) return null;
    const direct = pendingWrites.find((pw) => pw.vaultId === detail.meta.vaultId && pw.relPath === detail.meta.path);
    if (direct) return direct;
    const imgRefs = extractNoteImageRefs(detail.body).map((r) => r.replace(/\\/g, '/').trim().toLowerCase());
    if (imgRefs.length === 0) return null;
    return (
      pendingWrites.find((pw) => {
        if (pw.vaultId !== detail.meta.vaultId) return false;
        if (pw.op !== 'patch_board' && pw.op !== 'create_board') return false;
        const asset = pw.assetRelPath?.replace(/\\/g, '/').trim().toLowerCase();
        if (!asset) return false;
        const base = asset.split('/').pop() ?? asset;
        return imgRefs.some((r) => r === asset || r === base || r.endsWith(`/${base}`));
      }) ?? null
    );
  }, [pendingWrites, detail]);
  const isBoardPending = Boolean(
    activePending &&
      (activePending.op === 'patch_board' || activePending.op === 'create_board') &&
      activePending.proposedAssetBase64,
  );
  const [pendingBeforeBoardUrl, setPendingBeforeBoardUrl] = useState<string | null>(null);
  useEffect(() => {
    if (!isBoardPending || activePending?.op !== 'patch_board' || !activePending.assetRelPath) {
      setPendingBeforeBoardUrl(null);
      return;
    }
    let alive = true;
    void loadNoteAssetUrl(activePending.vaultId, activePending.assetRelPath, detail?.meta.path, src).then((u) => {
      if (alive) setPendingBeforeBoardUrl(u);
    });
    return () => {
      alive = false;
    };
  }, [isBoardPending, activePending?.pendingId, activePending?.op, activePending?.vaultId, activePending?.assetRelPath, detail?.meta.path, src, ns.assetRev]);
  const activePendingProposed = activePending ? (pendingOverrides[activePending.pendingId] ?? activePending.proposedRaw ?? null) : null;
  const activeDiffSummary = useMemo(() => {
    if (!detail || !activePending || !activePendingProposed) return null;
    return computeNoteDiff(detail.raw, activePendingProposed);
  }, [detail, activePending, activePendingProposed]);

  const clearPendingOverride = (pid: string) => {
    delete partialPendingEtagsRef.current[pid];
    setPendingOverrides((cur) => {
      if (!(pid in cur)) return cur;
      const next = { ...cur };
      delete next[pid];
      return next;
    });
  };

  const handleAcceptAllPending = async () => {
    if (!activePending) return;
    clearDraftForNote(activePending.relPath, activePending.vaultId, src);
    const partialEtag = partialPendingEtagsRef.current[activePending.pendingId];
    // Preserve backend base_etag protection unless we already applied partial hunks to this pendingId
    const expectedEtag = partialEtag ?? activePending.baseEtag ?? undefined;
    try {
      await notesCall(
        'notes.resolvePending',
        {
          pendingId: activePending.pendingId,
          approve: true,
          editedRaw: activePendingProposed ?? undefined,
          expectedEtag,
        },
        src,
      );
      clearPendingOverride(activePending.pendingId);
      if (activePending.assetRelPath) {
        invalidateNoteAsset(activePending.vaultId, activePending.assetRelPath, src);
      }
      await refreshNotesBootstrap(src || undefined);
      if (detail) void loadDetail(detail.meta.path);
      toast(t('saved'));
    } catch (e) {
      const errKey = rpcErrorDetail(e)?.key;
      if (errKey === 'notes.conflict' || (!errKey && isConflictError(e))) {
        setSaveState('conflict');
      }
      errorToast(e);
    }
  };

  const handleRejectAllPending = async () => {
    if (!activePending) return;
    try {
      await notesCall('notes.resolvePending', { pendingId: activePending.pendingId, approve: false }, src);
      clearPendingOverride(activePending.pendingId);
      await refreshNotesBootstrap(src || undefined);
    } catch (e) {
      errorToast(e);
    }
  };

  const handleAcceptHunk = async (hunkId: string) => {
    if (!detail || !activePending || !activePendingProposed) return;
    clearDraftForNote(detail.meta.path, detail.meta.vaultId, src);
    const nextRaw = applySingleDiffHunk(detail.raw, activePendingProposed, hunkId);
    const remaining = computeNoteDiff(nextRaw, activePendingProposed);
    const partialEtag = partialPendingEtagsRef.current[activePending.pendingId];
    const expectedEtag = partialEtag ?? activePending.baseEtag ?? detail.meta.etag;
    if (remaining.hunks.length === 0) {
      try {
        await notesCall(
          'notes.resolvePending',
          {
            pendingId: activePending.pendingId,
            approve: true,
            editedRaw: nextRaw,
            expectedEtag,
          },
          src,
        );
        clearPendingOverride(activePending.pendingId);
        if (activePending.assetRelPath) {
          invalidateNoteAsset(activePending.vaultId, activePending.assetRelPath, src);
        }
        await refreshNotesBootstrap(src || undefined);
        void loadDetail(detail.meta.path);
        toast(t('saved'));
      } catch (e) {
        const errKey = rpcErrorDetail(e)?.key;
        if (errKey === 'notes.conflict' || (!errKey && isConflictError(e))) {
          setSaveState('conflict');
        }
        errorToast(e);
      }
    } else {
      const saved = await commitSave(detail.meta.path, nextRaw, expectedEtag, detail.meta.vaultId, src);
      if (saved) {
        partialPendingEtagsRef.current[activePending.pendingId] = saved.meta.etag;
      }
    }
  };

  const handleRejectHunk = async (hunkId: string) => {
    if (!detail || !activePending || !activePendingProposed) return;
    const nextProposed = rejectSingleDiffHunk(detail.raw, activePendingProposed, hunkId);
    const remaining = computeNoteDiff(detail.raw, nextProposed);
    if (remaining.hunks.length === 0) {
      const assetBase = activePending.assetRelPath?.split('/').pop() ?? '';
      const boardAlreadyInserted = Boolean(
        activePending.op === 'create_board' &&
          activePending.assetRelPath &&
          assetBase &&
          detail.raw.includes(assetBase),
      );
      if (boardAlreadyInserted) {
        const expectedEtag =
          partialPendingEtagsRef.current[activePending.pendingId] ?? activePending.baseEtag ?? detail.meta.etag;
        try {
          await notesCall(
            'notes.resolvePending',
            {
              pendingId: activePending.pendingId,
              approve: true,
              editedRaw: detail.raw,
              expectedEtag,
            },
            src,
          );
          clearPendingOverride(activePending.pendingId);
          invalidateNoteAsset(activePending.vaultId, activePending.assetRelPath!, src);
          await refreshNotesBootstrap(src || undefined);
          void loadDetail(detail.meta.path);
          toast(t('saved'));
        } catch (e) {
          const errKey = rpcErrorDetail(e)?.key;
          if (errKey === 'notes.conflict' || (!errKey && isConflictError(e))) {
            setSaveState('conflict');
          }
          errorToast(e);
        }
      } else {
        await handleRejectAllPending();
      }
    } else {
      setPendingOverrides((cur) => ({ ...cur, [activePending.pendingId]: nextProposed }));
    }
  };

  const handleUndoActivity = async (undoId: string, actId: string) => {
    try {
      await notesCall('notes.undo', { undoId }, src);
      dismissNoteActivity(actId);
      if (detail) void loadDetail(detail.meta.path);
      toast(t('undone'));
    } catch (e) {
      errorToast(e);
    }
  };

  const openHistoryModal = async () => {
    if (!detail) return;
    const curPath = detail.meta.path;
    const curVault = detail.meta.vaultId;
    const pendingDraft = draftRawRef.current;
    if (pendingDraft && pendingDraft.src === src && pendingDraft.vaultId === curVault && pendingDraft.path === curPath) {
      await flushPendingSaveAsync();
    }
    setHistoryOpen(true);
    setHistoryLoading(true);
    try {
      const res = await notesCall<{ entries: NoteHistoryEntry[] }>(
        'notes.history.list',
        { vaultId: curVault, path: curPath, limit: 30 },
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
    if (!detail || restoringId) return;
    const curPath = detail.meta.path;
    const curVault = detail.meta.vaultId;
    setRestoringId(undoId);
    try {
      clearDraftForNote(curPath, curVault, src);
      const res = await notesCall<{ note: NoteDetail; undoId: string }>(
        'notes.history.restore',
        { undoId },
        src,
      );
      detailRef.current = res.note;
      setDetail(res.note);
      setSaveState('saved');
      setHistoryOpen(false);
      toast(t('historyRestored'));
    } catch (e) {
      errorToast(e);
    } finally {
      setRestoringId(null);
    }
  };

  const expandedSet = useMemo(() => new Set(expandedFolders), [expandedFolders]);
  const noteTree = useMemo(
    () => buildNoteTree(listData?.folders ?? [], visibleNotes, sort, scope.kind === 'all'),
    [listData?.folders, visibleNotes, sort, scope.kind],
  );
  const allTreeFolderPaths = useMemo(() => collectTreeFolderPaths(noteTree.folders), [noteTree.folders]);
  const anyFolderExpanded = allTreeFolderPaths.some((p) => expandedSet.has(p));
  const timeGroups = useMemo(() => groupNotesByTime(visibleNotes, sort), [visibleNotes, sort]);

  // Offline state (mobile when desktop app is disconnected)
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
          <button className="btn soft" onClick={() => void refreshNotesBootstrap(initSrc)}>
            <Icon name="refresh" size={14} /> {t('refresh')}
          </button>
        </div>
      </div>
    );
  }

  const activeVault = vaults.find((v) => v.id === vaultId) ?? vaults[0];
  const allTagNames = (listData?.tags ?? []).map((x) => x.tag);
  const flatFolders = flattenFolders(listData?.folders ?? []);
  const showListCol = aiSideOpen ? listPinnedWhileAi : !listCollapsed;
  const toggleListCol = () => {
    if (aiSideOpen) setListPinnedWhileAi((v) => !v);
    else setListCollapsed((v) => !v);
  };
  const linkBadgeCount = detail ? detail.meta.sessions.filter((s) => s.role !== 'copilot').length + detail.backlinks.length : 0;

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
    openMenu(e, [
      {
        label: n.pinned ? t('unpinNote') : t('pinNote'),
        icon: 'pin',
        run: () => void notesCall('notes.save', { vaultId, path: n.path, properties: { pinned: n.pinned ? null : true } }, src),
      },
      ...(!n.inTrash
        ? [
            {
              label: t('moveToFolder'),
              icon: 'folder',
              run: () => openMoveNoteMenu(pos, n),
            },
          ]
        : []),
      { label: t('dispatchNewSession'), icon: 'spark', run: () => dispatchNoteToNewSession(n, false) },
      '-',
      n.inTrash
        ? { label: t('restoreNote'), icon: 'undo', run: () => void handleRestore(n) }
        : { label: t('deleteNote'), icon: 'trash', danger: true, run: () => void handleDelete(n, false) },
      ...(n.inTrash
        ? [{ label: t('deletePermanent'), icon: 'trash', danger: true, run: () => void handleDelete(n, true) }]
        : []),
    ]);
  };

  const openFolderContextMenu = (e: React.MouseEvent, folder: NoteTreeFolder) => {
    const isExpanded = expandedSet.has(folder.path);
    openMenu(e, [
      { label: t('newNoteInFolder'), icon: 'plus', run: () => void handleInstantCreate(folder.path) },
      { label: t('newSubfolder'), icon: 'new-folder', run: () => void handleCreateFolder(folder.path) },
      '-',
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
    ]);
  };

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
    const active = selectedPath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    return (
      <div
        key={`${keyPrefix}-${n.path}`}
        className={`nl-tree-note ${active ? 'active' : ''}${draggedNotePath === n.path ? ' dragging' : ''}`}
        style={{ paddingLeft: 10 + depth * 14 }}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={() => selectNote(n.path)}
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
            <Icon name="note" size={12} />
          </span>
        )}
        <span className="nl-tree-title truncate">{n.title}</span>
        {n.checksTotal > 0 && (
          <span className="nl-tree-checks">{`${n.checksDone}/${n.checksTotal}`}</span>
        )}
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
          <div
            className="nl-tree-children"
            style={{ '--tree-guide-x': `${13 + folder.depth * 14}px` } as CSSProperties}
          >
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

  const renderNoteCard = (n: NoteMeta, showFolderBadge = false) => {
    const active = selectedPath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    const metaParts: string[] = [];
    if (showFolderBadge && n.folder) metaParts.push(n.folder);
    if (n.status) metaParts.push(statusLabel(n.status));
    else if (n.tags.length > 0) metaParts.push(`#${n.tags[0]}`);
    if (n.checksTotal > 0) metaParts.push(`${n.checksDone}/${n.checksTotal}`);
    metaParts.push(timeAgo(n.updatedAt));

    return (
      <div
        key={n.path}
        className={`nl-card ${active ? 'active' : ''}`}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={() => selectNote(n.path)}
        onContextMenu={(e) => openNoteContextMenu(e, n)}
      >
        <div className="nl-card-top">
          <span className="nl-card-title truncate">{n.title}</span>
          {n.pinned && <Icon name="pin" size={11} />}
        </div>
        {n.excerpt && <div className="nl-card-excerpt truncate">{n.excerpt}</div>}
        <div className="nl-card-meta">
          {dotCls && <span className={`note-dot ${dotCls}`} />}
          <span className="truncate">{metaParts.join(' · ')}</span>
        </div>
      </div>
    );
  };

  const renderCompactRow = (n: NoteMeta) => {
    const active = selectedPath === n.path;
    const dotCls = n.status ? STATUS_DOT[n.status] ?? 'dot-todo' : '';
    return (
      <div
        key={n.path}
        className={`nl-compact-row ${active ? 'active' : ''}`}
        draggable={!n.inTrash}
        onDragStart={(e) => onNoteDragStart(e, n)}
        onDragEnd={onNoteDragEnd}
        onClick={() => selectNote(n.path)}
        onContextMenu={(e) => openNoteContextMenu(e, n)}
        title={n.folder ? `${n.folder}/${n.title}` : n.title}
      >
        {dotCls ? (
          <span className="nl-tree-file-ic">
            <span className={`note-dot ${dotCls}`} />
          </span>
        ) : (
          <span className="nl-tree-file-ic">
            <Icon name="note" size={12} />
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
          const vk = `${src}::${v.id}`;
          const remembered = readWorkspaceState().lastPathByVault?.[vk] ?? null;
          hydratedVaultKeyRef.current = vk;
          setVaultId(v.id);
          setSelectedPath(remembered);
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
      { label: `${t('inbox')} (${listData?.counts.inbox ?? 0})`, icon: 'inbox', active: scope.kind === 'inbox', run: () => setScope({ kind: 'inbox' }) },
      { label: `${t('trash')} (${listData?.counts.trash ?? 0})`, icon: 'trash', active: scope.kind === 'trash', run: () => setScope({ kind: 'trash' }) },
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
              : navMode === 'tree' && scope.kind === 'todos'
                ? t('tabTodos')
                : navMode === 'tree' && scope.kind === 'pinned'
                  ? t('tabPinned')
                  : null;

  return (
    <div className={`notes-shell ${mobileDetailOpen ? 'mobile-detail' : ''}`} data-lang={lang}>
      <div className="notes-main">
        {displayMode === 'kanban' ? (
          /* Minimalist Opt-in Kanban Mode */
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
              notes={visibleNotes}
              onOpenNote={(p) => selectNote(p)}
              onMoveStatus={async (note, nextStatus) => {
                try {
                  await notesCall('notes.save', { vaultId, path: note.path, properties: { status: nextStatus } }, src);
                } catch (e) {
                  errorToast(e);
                }
              }}
              onCreateInCol={async (st) => {
                const title = (await askText({ title: `${t('newNote')} (${statusLabel(st)})`, placeholder: t('quickCaptureTitlePh') }))?.trim();
                if (title) void handleQuickCreate(title, st);
              }}
              onDispatchNote={(n) => dispatchNoteToNewSession(n, false)}
            />
          </div>
        ) : (
          /* Minimalist 3-Column Notes Workspace */
          <div ref={splitRef} className="notes-split">
            {/* Unified Note List Column (collapsible in all desktop modes via Ctrl+\ or topbar toggle, resizable 200-480px) */}
            {(showListCol || narrow) && (
              <div
                className="notes-list-col"
                style={narrow ? undefined : { width: listWidth }}
              >
                <div className="nl-top">
                  <button type="button" className="nv-vault-inline grow min0" onClick={openVaultMenu}>
                    <span className="nv-vault-title truncate">{activeVault?.name ?? t('defaultVault')}</span>
                    <Icon name="down" size={12} />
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
                    title={t('newNote')}
                    aria-label={t('newNote')}
                    onClick={() => void handleInstantCreate()}
                  >
                    <Icon name="plus" size={15} />
                  </button>
                </div>

                {activeVault?.isObsidian && (
                  <div className="nl-vault-meta truncate">
                    {`${t('obsidianVault')} · ${activeVault.rootPath}`}
                  </div>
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
                      <button type="button" className="icon-btn" style={{ width: 20, height: 20 }} onClick={() => setQuery('')} aria-label={t('close')}>
                        <Icon name="x" size={11} />
                      </button>
                    ) : (
                      <button type="button" className="nl-kbd-btn hide-mobile" onClick={openQuickSwitcher}>
                        {`${MOD} O`}
                      </button>
                    )}
                  </div>
                </div>

                {/* Dual-View Switcher: Folder Tree (default) / Chronological Timeline */}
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
                </div>

                {/* Scope Tabs + Density Toggle + Filter Menu (Timeline view) */}
                {navMode === 'timeline' && !query.trim() && (
                  <div className="nl-tabs">
                    <button
                      type="button"
                      className={`nl-tab ${scope.kind === 'all' ? 'active' : ''}`}
                      onClick={() => setScope({ kind: 'all' })}
                    >
                      {t('tabAll')}
                    </button>
                    <button
                      type="button"
                      className="nl-tab"
                      onClick={() => void handleOpenDaily()}
                    >
                      {t('tabToday')}
                    </button>
                    <button
                      type="button"
                      className={`nl-tab ${scope.kind === 'todos' ? 'active' : ''}`}
                      onClick={() => setScope({ kind: 'todos' })}
                    >
                      <span>{t('tabTodos')}</span>
                      {(listData?.counts.todos ?? 0) > 0 && (
                        <span className="nl-tab-cnt">{listData?.counts.todos}</span>
                      )}
                    </button>
                    <button
                      type="button"
                      className={`nl-tab ${scope.kind === 'pinned' ? 'active' : ''}`}
                      onClick={() => setScope({ kind: 'pinned' })}
                    >
                      {t('tabPinned')}
                    </button>
                    <button
                      type="button"
                      className={`icon-btn nl-density-btn ${timelineDensity === 'compact' ? 'active' : ''}`}
                      title={timelineDensity === 'compact' ? t('densityCard') : t('densityCompact')}
                      aria-label={timelineDensity === 'compact' ? t('densityCard') : t('densityCompact')}
                      onClick={() => setTimelineDensity((d) => (d === 'card' ? 'compact' : 'card'))}
                    >
                      <Icon name={timelineDensity === 'compact' ? 'rows' : 'list'} size={13} />
                    </button>
                    <button
                      type="button"
                      className={`icon-btn nl-filter-btn ${activeScopeChip ? 'active' : ''}`}
                      title={t('more')}
                      onClick={openFilterMenu}
                    >
                      <Icon name="more" size={13} />
                    </button>
                  </div>
                )}

                {activeScopeChip && !query.trim() && (
                  <div className="nl-active-filter">
                    <span className="truncate">{activeScopeChip}</span>
                    <button type="button" className="icon-btn" style={{ width: 18, height: 18 }} onClick={() => setScope({ kind: 'all' })} aria-label={t('close')}>
                      <Icon name="x" size={11} />
                    </button>
                  </div>
                )}

                <div className="nl-scroll">
                  {query.trim() ? (
                    /* Search Results: always flat across folders so matches are never hidden */
                    visibleNotes.length === 0 ? (
                      <div className="nl-empty">
                        <p>{t('emptyList')}</p>
                      </div>
                    ) : (
                      visibleNotes.map((n) => renderNoteCard(n, true))
                    )
                  ) : scope.kind === 'trash' ? (
                    /* Trash list */
                    visibleNotes.length === 0 ? (
                      <div className="nl-empty">
                        <p>{t('emptyList')}</p>
                      </div>
                    ) : (
                      visibleNotes.map((n) => renderNoteCard(n, true))
                    )
                  ) : navMode === 'tree' ? (
                    /* Folder & Notes Tree View */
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
                            <button
                              type="button"
                              className="icon-btn nl-tree-sec-btn"
                              title={t('newFolder')}
                              aria-label={t('newFolder')}
                              onClick={() => void handleCreateFolder('')}
                            >
                              <Icon name="new-folder" size={12} />
                            </button>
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
                    /* Chronological Grouped Timeline View */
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

                {/* Bottom-anchored collapsible #Tags dock (stays accessible even with 500+ notes, zero dead space below) */}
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

                {/* Clean Bottom Footer: Kanban · Trash · Note Count */}
                <div className="nl-foot">
                  <button
                    type="button"
                    className="nl-foot-btn"
                    title={t('viewKanban')}
                    aria-label={t('viewKanban')}
                    onClick={() => {
                      setDisplayMode('kanban');
                      lsSet('notes-view-mode', 'kanban');
                    }}
                  >
                    <Icon name="kanban" size={12} />
                    <span>{t('viewKanban')}</span>
                  </button>
                  <button
                    type="button"
                    className={`nl-foot-btn ${scope.kind === 'trash' ? 'active' : ''}`}
                    title={t('trash')}
                    onClick={() => setScope(scope.kind === 'trash' ? { kind: 'all' } : { kind: 'trash' })}
                  >
                    <Icon name="trash" size={12} />
                    <span>{t('trash')}</span>
                    {(listData?.counts.trash ?? 0) > 0 && (
                      <span className="nl-foot-badge">{listData?.counts.trash}</span>
                    )}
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

            {/* Centered Editor Column */}
            <div className="notes-editor-area">
              {!detail ? (
                <>
                  {!narrow && !showListCol && (
                    <div className="ne-toolbar">
                      <button
                        type="button"
                        className="icon-btn ne-hist-btn ne-list-toggle"
                        onClick={toggleListCol}
                        title={t('showList', { mod: MOD })}
                        aria-label={t('showList', { mod: MOD })}
                        aria-pressed={false}
                      >
                        <Icon name="sidebar" size={14} />
                      </button>
                    </div>
                  )}
                  <div className="ne-empty">
                    <Icon name="note" size={28} />
                    <p>{t('selectNoteHint', { mod: MOD })}</p>
                  </div>
                </>
              ) : (
                <>
                  {/* Minimalist Topbar */}
                  <div className="ne-toolbar">
                    <button
                      type="button"
                      className="icon-btn notes-mobile-back"
                      onClick={() => setMobileDetailOpen(false)}
                      title={t('back')}
                      aria-label={t('back')}
                    >
                      <Icon name="back" size={15} />
                    </button>

                    {!narrow && (
                      <button
                        type="button"
                        className={`icon-btn ne-hist-btn ne-list-toggle${showListCol ? ' active' : ''}`}
                        onClick={toggleListCol}
                        title={showListCol ? t('hideList', { mod: MOD }) : t('showList', { mod: MOD })}
                        aria-label={showListCol ? t('hideList', { mod: MOD }) : t('showList', { mod: MOD })}
                        aria-pressed={showListCol}
                      >
                        <Icon name="sidebar" size={14} />
                      </button>
                    )}

                    <div className="ne-crumb truncate">
                      <span>{activeVault?.name}</span>
                      {detail.meta.folder && (
                        <>
                          <span className="hide-mobile">{'/'}</span>
                          <span className="hide-mobile">{detail.meta.folder}</span>
                        </>
                      )}
                      <span className="hide-mobile">{'/'}</span>
                      <strong className="hide-mobile">{detail.meta.title}</strong>
                    </div>

                    <span className={`ne-save-dot hide-mobile ${saveState}`}>
                      {saveState === 'saving' ? t('saving') : saveState === 'saved' ? t('saved') : ''}
                    </span>

                    {/* Direct Undo / Redo edit history + In-note Find buttons */}
                    <div className="ne-hist-group">
                      {editorMode !== 'read' && (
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
                    </div>

                    {/* Calm outline AI Side-Chat button (Ctrl+J) */}
                    <button
                      type="button"
                      className={`ne-outline-btn ne-ai-btn ${aiSideOpen ? 'active' : ''}`}
                      title={`${t('aiSideTitle')} (${MOD}+J)`}
                      onClick={() => setAiSideOpen((v) => !v)}
                    >
                      <Icon name="spark" size={13} />
                      <span className="hide-mobile">{t('aiSideTitle')}</span>
                    </button>

                    {/* Links / Inspector toggle (closed by default) */}
                    <button
                      type="button"
                      className={`ne-icon-pill ${inspectorOpen ? 'active' : ''}`}
                      title={t('inspector')}
                      onClick={() => setInspectorOpen((v) => !v)}
                    >
                      <Icon name="link" size={13} />
                      {linkBadgeCount > 0 && <span>{linkBadgeCount}</span>}
                    </button>

                    {/* Compact Overflow Menu: Mode switch (Ctrl+E), Dispatch to New Session, Rename, Pin, Trash */}
                    <button
                      type="button"
                      className="icon-btn"
                      title={t('more')}
                      aria-label={t('more')}
                      onClick={(e) => {
                        openMenu(e, [
                          ...buildDispatchMenuItems(detail),
                          '-',
                          {
                            label: t('insertWhiteboard'),
                            icon: 'edit',
                            run: () => setWhiteboardTrigger((n) => n + 1),
                          },
                          '-',
                          {
                            label: t('modeLive'),
                            icon: 'note',
                            hint: `${MOD}+E`,
                            active: editorMode === 'live',
                            run: () => {
                              setEditorMode('live');
                              lsSet('notes-ed-mode', 'live');
                            },
                          },
                          {
                            label: t('modeSource'),
                            icon: 'code',
                            hint: `${MOD}+E`,
                            active: editorMode === 'source',
                            run: () => {
                              setEditorMode('source');
                              lsSet('notes-ed-mode', 'source');
                            },
                          },
                          {
                            label: t('modeRead'),
                            icon: 'book',
                            active: editorMode === 'read',
                            run: () => {
                              setEditorMode('read');
                              lsSet('notes-ed-mode', 'read');
                            },
                          },
                          {
                            label: t('wideCanvas'),
                            icon: 'maximize',
                            active: wideCanvas,
                            run: () => setWideCanvas((v) => !v),
                          },
                          '-',
                          { label: t('historyTitle'), icon: 'clock', run: () => void openHistoryModal() },
                          { label: t('renameNote'), icon: 'edit', run: () => void handleRename() },
                          {
                            label: detail.meta.pinned ? t('unpinNote') : t('pinNote'),
                            icon: 'pin',
                            run: () => void handlePatchProperties({ pinned: detail.meta.pinned ? null : true }),
                          },
                          { label: t('settingsTitle'), icon: 'settings', run: () => setSettingsOpen(true) },
                          '-',
                          { label: t('deleteNote'), icon: 'trash', danger: true, run: () => void handleDelete(detail.meta, false) },
                        ]);
                      }}
                    >
                      <Icon name="more" size={15} />
                    </button>
                  </div>

                  {/* External Disk Conflict Banner */}
                  {saveState === 'conflict' && (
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
                            void loadDetail(detail.meta.path, true);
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
                  {isBoardPending && activePending && activePending.proposedAssetBase64 ? (
                    <div className="ne-board-diff-bar">
                      <div className="ne-board-diff-head">
                        <span className="ne-diff-bar-title">
                          <Icon name="spark" size={13} />
                          <span>{activePending.summary || t('aiBoardProposalTitle')}</span>
                        </span>
                        {activeDiffSummary && (
                          <>
                            <span className="diff-add">{`+${activeDiffSummary.totalAdded}`}</span>
                            <span className="diff-del">{`-${activeDiffSummary.totalRemoved}`}</span>
                          </>
                        )}
                        <div className="ne-diff-bar-acts">
                          <button type="button" className="btn xs" onClick={() => void handleRejectAllPending()}>
                            {t('aiDiffRejectAll')}
                          </button>
                          <button type="button" className="btn xs note-btn-accept" onClick={() => void handleAcceptAllPending()}>
                            <Icon name="check" size={11} /> {t('aiDiffAcceptAll')}
                          </button>
                        </div>
                      </div>
                      <div className={`ne-board-diff-grid${activePending.op === 'create_board' ? ' is-single' : ''}`}>
                        {activePending.op === 'patch_board' && (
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
                            {activePending.op === 'create_board' ? t('aiBoardNewPreview') : t('aiBoardAfter')}
                          </div>
                          <img
                            className="ne-board-diff-img"
                            src={`data:image/png;base64,${activePending.proposedAssetBase64}`}
                            alt={activePending.op === 'create_board' ? t('aiBoardNewPreview') : t('aiBoardAfter')}
                            onClick={() => openImage(`data:image/png;base64,${activePending.proposedAssetBase64}`)}
                          />
                        </div>
                      </div>
                    </div>
                  ) : (
                    activePending &&
                    activeDiffSummary && (
                      <div className="ne-diff-bar">
                        <span className="ne-diff-bar-title">
                          <Icon name="spark" size={13} />
                          <span>{t('aiDiffProposalCount', { count: Math.max(1, activeDiffSummary.hunks.length) })}</span>
                        </span>
                        <span className="diff-add">{`+${activeDiffSummary.totalAdded}`}</span>
                        <span className="diff-del">{`-${activeDiffSummary.totalRemoved}`}</span>
                        <div className="ne-diff-bar-acts">
                          <button type="button" className="btn xs" onClick={() => void handleRejectAllPending()}>
                            {t('aiDiffRejectAll')}
                          </button>
                          <button type="button" className="btn xs note-btn-accept" onClick={() => void handleAcceptAllPending()}>
                            <Icon name="check" size={11} /> {t('aiDiffAcceptAll')}
                          </button>
                        </div>
                      </div>
                    )
                  )}

                  {/* Unified Scrollable Document Canvas + Floating Top-Right Find & Replace Overlay */}
                  <div className="ne-body-wrap">
                    {findOpen && (
                      <NoteFindBar
                        ref={findBarRef}
                        query={findQuery}
                        state={findState}
                        replaceOpen={findReplaceOpen}
                        readOnly={editorMode === 'read'}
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
                    {!narrow && editorMode !== 'source' && (
                      <NoteFloatingToc
                        body={detail.body}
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
                          `${src}::${detail.meta.vaultId}::${detail.meta.path}`,
                          e.currentTarget.scrollTop,
                        );
                      }}
                    >
                    <div className={`ne-doc-canvas${wideCanvas ? ' is-wide' : ''}`}>
                      <input
                        ref={titleInputRef}
                        type="text"
                        className="ne-title ne-title-input"
                        value={titleDraft}
                        placeholder={t('titlePlaceholder')}
                        aria-label={t('titlePlaceholder')}
                        title={detail.meta.path}
                        onChange={(e) => setTitleDraft(e.target.value)}
                        onBlur={() => void commitInlineTitle()}
                        onKeyDown={(e) => {
                          if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                          if (e.key === 'Enter') {
                            e.preventDefault();
                            void commitInlineTitle().then(() => {
                              window.requestAnimationFrame(() => editorRef.current?.focusStart());
                            });
                          } else if (e.key === 'Escape') {
                            e.preventDefault();
                            setTitleDraft(detail.meta.title);
                            e.currentTarget.blur();
                          }
                        }}
                      />

                      <PropertiesPanel
                        meta={detail.meta}
                        properties={detail.properties}
                        onPatch={(p) => void handlePatchProperties(p)}
                      />

                      <NoteEditor
                        ref={editorRef}
                        src={src}
                        detail={detail}
                        mode={editorMode}
                        allNotes={listData?.notes ?? []}
                        allTags={allTagNames}
                        jumpLine={jumpLine}
                        pendingWrite={activePendingProposed ? activePending : null}
                        pendingProposedRaw={activePendingProposed}
                        onChangeRaw={handleChangeRaw}
                        onOpenWikilink={(target) => void handleOpenWikilink(target)}
                        onToggleReadCheck={(line, checked) => {
                          void notesCall('notes.toggleCheck', { vaultId, path: detail.meta.path, line, checked }, src).catch(errorToast);
                        }}
                        onExtractSelection={(sel, rep) => void handleExtractSelection(sel, rep)}
                        onAskAiSelection={(sel) => {
                          setAiSelection(sel);
                          setAiSideOpen(true);
                        }}
                        onAskAi={() => setAiSideOpen(true)}
                        onAcceptHunk={(hid) => void handleAcceptHunk(hid)}
                        onRejectHunk={(hid) => void handleRejectHunk(hid)}
                        onHistoryChange={setHistoryState}
                        onFindStateChange={setFindState}
                        whiteboardTrigger={whiteboardTrigger}
                      />

                      {/* Obsidian-style Inline Bottom Backlinks Footer */}
                      {detail.backlinks.length > 0 && (
                        <section className="ne-backlinks-foot">
                          <div className="ne-bl-hd">
                            {`${t('backlinks')} · ${detail.backlinks.length}`}
                          </div>
                          <div className="ne-bl-list">
                            {detail.backlinks.map((bl, idx) => (
                              <button
                                key={`${bl.sourcePath}:${bl.line}:${idx}`}
                                type="button"
                                className="ne-bl-row"
                                onClick={() => selectNote(bl.sourcePath)}
                              >
                                <Icon name="note" size={13} />
                                <span className="ne-bl-src">{bl.sourceTitle}</span>
                                <span className="ne-bl-snip truncate">{bl.snippet}</span>
                              </button>
                            ))}
                          </div>
                        </section>
                      )}
                    </div>
                  </div>
                  </div>
                </>
              )}
            </div>

            {/* Right AI Side-Chat Pane (Desktop resizable 300-680px) or Bottom Sheet (Mobile) */}
            {aiSideOpen && detail && !narrow && (
              <div
                className={`note-col-resizer${draggingPane === 'ai' ? ' dragging' : ''}`}
                role="separator"
                aria-orientation="vertical"
                aria-label={t('resizePane')}
                title={t('resizePaneHint')}
                onMouseDown={(e) =>
                  startPaneResize(e, 'ai', aiSideWidth, AI_WIDTH_MIN, AI_WIDTH_MAX, -1, setAiSideWidth)
                }
                onDoubleClick={() => setAiSideWidth(AI_WIDTH_DEFAULT)}
              />
            )}
            {aiSideOpen && detail && (
              <NoteAiSidePane
                detail={detail}
                src={src}
                mobile={narrow}
                width={narrow ? undefined : aiSideWidth}
                selection={aiSelection}
                onClearSelection={() => setAiSelection(null)}
                pendingWrite={activePending}
                pendingProposedRaw={activePendingProposed}
                onAcceptPending={() => void handleAcceptAllPending()}
                onRejectPending={() => void handleRejectAllPending()}
                onUndoActivity={(uid, aid) => void handleUndoActivity(uid, aid)}
                onClose={() => setAiSideOpen(false)}
              />
            )}

            {/* Right Inspector Drawer (Default CLOSED; resizable 220-420px on desktop) */}
            {inspectorOpen && detail && !narrow && (
              <div
                className={`note-col-resizer${draggingPane === 'inspector' ? ' dragging' : ''}`}
                role="separator"
                aria-orientation="vertical"
                aria-label={t('resizePane')}
                title={t('resizePaneHint')}
                onMouseDown={(e) =>
                  startPaneResize(
                    e,
                    'inspector',
                    inspectorWidth,
                    INSPECTOR_WIDTH_MIN,
                    INSPECTOR_WIDTH_MAX,
                    -1,
                    setInspectorWidth,
                  )
                }
                onDoubleClick={() => setInspectorWidth(INSPECTOR_WIDTH_DEFAULT)}
              />
            )}
            {inspectorOpen && detail && (
              <NoteInspector
                detail={detail}
                src={src}
                width={narrow ? undefined : inspectorWidth}
                onOpenNote={(p) => selectNote(p)}
                onOpenWikilink={(target) => void handleOpenWikilink(target)}
                onJumpLine={(line) => setJumpLine({ line, seq: Date.now() })}
                onNewLinkedSession={() => dispatchNoteToNewSession(detail, false)}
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
              />
            )}
          </div>
        )}
      </div>

      {/* Persistent Note Version History Modal */}
      {historyOpen && detail && (
        <div className="modal-bg" onClick={() => setHistoryOpen(false)}>
          <div className="modal ui-modal notes-history-modal" onClick={(e) => e.stopPropagation()}>
            <div className="ui-modal-hd">
              <h3>{`${t('historyTitle')} · ${detail.meta.title}`}</h3>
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
                            <span className="nh-time" title={dateStr}>
                              {`${timeAgo(entry.createdAt)} · ${dateStr}`}
                            </span>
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
