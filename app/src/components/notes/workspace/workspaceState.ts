import { useEffect, useRef, useState, type PointerEvent as ReactPointerEvent, type RefObject } from 'react';
import { extractNoteImageRefs } from '../../../contextRefs';
import { getT } from '../../../i18n';
import type { FolderNode, NoteDetail, PendingWrite } from '../../../notes';
import { RPC_ERR, rpcErrorCode, rpcErrorDetail } from '../../../rpcError';
import { isMobile, lsGet, lsSet } from '../../../util';
import { isDraftNotePath } from '../noteDrafts';
import type { NotesNavMode, TimeGroupKey, TimelineDensity } from '../noteNav';
import type { NoteDockTab, NoteTab } from '../noteWorkspace';

const t = getT('notes');

export type ScopeFilter =
  | { kind: 'all' }
  | { kind: 'todos' }
  | { kind: 'pinned' }
  | { kind: 'inbox' }
  | { kind: 'trash' }
  | { kind: 'folder'; folder: string }
  | { kind: 'project'; project: string }
  | { kind: 'tag'; tag: string };

export interface NotesSettingsPatch {
  mcpEnabled?: boolean;
  writePolicy?: 'direct' | 'readonly';
  artifactEnabled?: boolean;
  artifactVaultId?: string | null;
  artifactFolder?: string;
  artifactGroupBy?: string;
  artifactWriteMode?: string;
  allowArtifactsInPlan?: boolean;
}

export const STATUS_DOT: Record<string, string> = {
  todo: 'dot-todo',
  in_progress: 'dot-progress',
  in_review: 'dot-review',
  done: 'dot-done',
  archived: 'dot-archived',
};

export const WORKSPACE_STATE_KEY = 'notes-workspace-state-v2';

export const LIST_WIDTH_DEFAULT = 256;
export const LIST_WIDTH_MIN = 200;
export const LIST_WIDTH_MAX = 460;
export const DOCK_WIDTH_DEFAULT = 356;
export const DOCK_WIDTH_MIN = 270;
export const DOCK_WIDTH_MAX = 640;
export const EDITOR_MIN_WIDTH = 340;

export const clampNum = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, Math.round(v)));
export const NOTE_DRAG_MIME = 'application/x-yi-note-path';

export interface PersistedWorkspaceState {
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

export function useIsNarrow() {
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

export function flattenFolders(nodes: FolderNode[], prefix = ''): { path: string; label: string; count: number }[] {
  const out: { path: string; label: string; count: number }[] = [];
  for (const n of nodes) {
    out.push({ path: n.path, label: prefix ? `${prefix} / ${n.name}` : n.name, count: n.noteCount });
    if (n.children.length) out.push(...flattenFolders(n.children, prefix ? `${prefix} / ${n.name}` : n.name));
  }
  return out;
}

export function isValidScope(s: unknown): s is ScopeFilter {
  if (!s || typeof s !== 'object') return false;
  const k = (s as { kind?: unknown }).kind;
  if (k === 'all' || k === 'todos' || k === 'pinned' || k === 'inbox' || k === 'trash') return true;
  if (k === 'folder') return typeof (s as { folder?: unknown }).folder === 'string';
  if (k === 'project') return typeof (s as { project?: unknown }).project === 'string';
  if (k === 'tag') return typeof (s as { tag?: unknown }).tag === 'string';
  return false;
}

export function readWorkspaceState(): PersistedWorkspaceState {
  const raw = lsGet<PersistedWorkspaceState | null>(WORKSPACE_STATE_KEY, null);
  if (!raw || typeof raw !== 'object') return {};
  const out: PersistedWorkspaceState = {};
  if (typeof raw.vaultId === 'string' && raw.vaultId) out.vaultId = raw.vaultId;
  if (isValidScope(raw.scope)) out.scope = raw.scope;
  if (raw.sort === 'updated' || raw.sort === 'created' || raw.sort === 'title') out.sort = raw.sort;
  if (raw.navMode === 'tree' || raw.navMode === 'timeline' || raw.navMode === 'bookmarks') out.navMode = raw.navMode;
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

export function writeWorkspaceState(updater: (cur: PersistedWorkspaceState) => PersistedWorkspaceState) {
  lsSet(WORKSPACE_STATE_KEY, updater(readWorkspaceState()));
}

export function isConflictRpcError(e: unknown): boolean {
  return rpcErrorCode(e) === RPC_ERR.CONFLICT || rpcErrorDetail(e)?.key === 'notes.conflict';
}

export function getPendingWriteForDetail(
  pendingWrites: readonly PendingWrite[],
  det: NoteDetail | null,
): PendingWrite | null {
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
}

export function timeGroupLabel(key: TimeGroupKey): string {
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
}

export function formatActiveScopeChip(scope: ScopeFilter): string | null {
  switch (scope.kind) {
    case 'folder':
      return `${t('folders')}: ${scope.folder}`;
    case 'tag':
      return `#${scope.tag}`;
    case 'project':
      return `${t('propProject')}: ${scope.project}`;
    case 'inbox':
      return t('inbox');
    case 'trash':
      return t('trash');
    case 'todos':
      return t('tabTodos');
    case 'pinned':
      return t('tabPinned');
    default:
      return null;
  }
}

export function useNotesLayoutResize(opts: {
  narrow: boolean;
  suspended?: boolean;
  splitRef: RefObject<HTMLDivElement | null>;
  panesRowRef: RefObject<HTMLDivElement | null>;
  listCollapsed: boolean;
  listWidth: number;
  splitOpen: boolean;
  dockOpen: boolean;
  hasActiveDetail: boolean;
  dockWidth: number;
  setSplitRatio: (ratio: number) => void;
}) {
  const [draggingPane, setDraggingPane] = useState<'list' | 'dock' | 'split' | null>(null);
  const cleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => cleanupRef.current?.(), []);

  // Tear down an active drag immediately if its resizer unmounts due to viewport narrowing,
  // panel toggle shortcuts, Kanban switch, or closing/deleting the active note.
  useEffect(() => {
    if (!draggingPane) return;
    const inactive =
      opts.narrow ||
      opts.suspended ||
      (draggingPane === 'list' && opts.listCollapsed) ||
      (draggingPane === 'split' && !opts.splitOpen) ||
      (draggingPane === 'dock' && (!opts.dockOpen || !opts.hasActiveDetail));
    if (inactive) cleanupRef.current?.();
  }, [
    draggingPane,
    opts.narrow,
    opts.suspended,
    opts.listCollapsed,
    opts.splitOpen,
    opts.dockOpen,
    opts.hasActiveDetail,
  ]);

  const beginDrag = (
    e: ReactPointerEvent<HTMLDivElement>,
    pane: 'list' | 'dock' | 'split',
    onDragMove: (ev: PointerEvent) => void,
  ) => {
    if (opts.narrow || opts.suspended || e.button !== 0) return;
    e.preventDefault();
    cleanupRef.current?.();

    const handle = e.currentTarget;
    const pointerId = e.pointerId;
    let captured = false;
    if (typeof pointerId === 'number' && typeof handle.setPointerCapture === 'function') {
      try {
        handle.setPointerCapture(pointerId);
        captured = typeof handle.hasPointerCapture === 'function' ? handle.hasPointerCapture(pointerId) : true;
      } catch {
        captured = false;
      }
    }

    const target: EventTarget = captured ? handle : window;
    let done = false;

    setDraggingPane(pane);
    document.body.classList.add('resizing');

    const onMove = (ev: Event) => {
      const pe = ev as PointerEvent;
      if (typeof pointerId === 'number' && typeof pe.pointerId === 'number' && pe.pointerId !== pointerId) return;
      onDragMove(pe);
    };
    const onEnd = (ev: Event) => {
      const pe = ev as PointerEvent;
      if (typeof pointerId === 'number' && typeof pe.pointerId === 'number' && pe.pointerId !== pointerId) return;
      cleanup();
    };
    const cleanup = () => {
      if (done) return;
      done = true;
      target.removeEventListener('pointermove', onMove);
      target.removeEventListener('pointerup', onEnd);
      target.removeEventListener('pointercancel', onEnd);
      if (captured) {
        window.removeEventListener('pointerup', onEnd);
        window.removeEventListener('pointercancel', onEnd);
        handle.removeEventListener('lostpointercapture', onEnd);
        window.removeEventListener('lostpointercapture', onEnd);
        try {
          if (typeof pointerId === 'number' && handle.hasPointerCapture?.(pointerId)) {
            handle.releasePointerCapture(pointerId);
          }
        } catch {
          /* ignore */
        }
      }
      window.removeEventListener('blur', cleanup);
      document.body.classList.remove('resizing');
      setDraggingPane(null);
      if (cleanupRef.current === cleanup) cleanupRef.current = null;
    };

    cleanupRef.current = cleanup;
    target.addEventListener('pointermove', onMove);
    target.addEventListener('pointerup', onEnd);
    target.addEventListener('pointercancel', onEnd);
    if (captured) {
      // Keep window-level fallback listeners so detaching the handle mid-drag (which routes
      // implicit lostpointercapture to document -> window) never strands body.resizing.
      window.addEventListener('pointerup', onEnd);
      window.addEventListener('pointercancel', onEnd);
      handle.addEventListener('lostpointercapture', onEnd);
      window.addEventListener('lostpointercapture', onEnd);
    }
    window.addEventListener('blur', cleanup);
  };

  const startPaneResize = (
    e: ReactPointerEvent<HTMLDivElement>,
    pane: 'list' | 'dock',
    startW: number,
    minW: number,
    maxW: number,
    dir: 1 | -1,
    apply: (w: number) => void,
  ) => {
    const startX = e.clientX;
    const splitW = opts.splitRef.current?.getBoundingClientRect().width ?? window.innerWidth;
    const otherW =
      (pane !== 'list' && !opts.listCollapsed ? opts.listWidth : 0) +
      (pane !== 'dock' && opts.dockOpen && opts.hasActiveDetail ? opts.dockWidth : 0);
    const dynamicMax = Math.max(minW, Math.min(maxW, splitW - otherW - EDITOR_MIN_WIDTH));

    beginDrag(e, pane, (ev) => {
      const delta = (ev.clientX - startX) * dir;
      apply(clampNum(startW + delta, minW, dynamicMax));
    });
  };

  const startSplitRatioResize = (e: ReactPointerEvent<HTMLDivElement>) => {
    if (!opts.panesRowRef.current) return;
    const rect = opts.panesRowRef.current.getBoundingClientRect();
    if (rect.width <= 0) return;

    beginDrag(e, 'split', (ev) => {
      const ratio = (ev.clientX - rect.left) / rect.width;
      opts.setSplitRatio(Math.max(0.28, Math.min(0.72, ratio)));
    });
  };

  return { draggingPane, startPaneResize, startSplitRatioResize };
}
