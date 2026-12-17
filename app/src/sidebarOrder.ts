// Pure, framework-free helpers for stable sidebar session/directory ordering, worktree card visual
// slot mapping, subsequence-preserving drag-and-drop reorders, and optimistic scope updates.
import {
  isHostSession,
  sessionProjectDir,
  type SessionInfo,
  type SidebarOrder,
  type SidebarOrderSetParams,
} from './types.ts';

export const EMPTY_SIDEBAR_ORDER: SidebarOrder = {
  rev: 0,
  pinned: [],
  dirs: [],
  browsers: [],
  flat: [],
  groups: {},
};

/** Normalize a workspace directory path identically to daemon `hub::norm_dir_key`. */
export function normDirKey(p: string): string {
  const replaced = (p ?? '').trim().replace(/\\/g, '/');
  const trimmed = replaced.replace(/\/+$/, '');
  const base = !trimmed && replaced.startsWith('/') ? '/' : trimmed;
  return /^[A-Za-z]:/.test(base) ? base.toLowerCase() : base;
}

/** Normalize a raw or partial SidebarOrder payload into a clean immutable snapshot. */
export function normalizeSidebarOrder(raw: Partial<SidebarOrder> | null | undefined): SidebarOrder {
  if (!raw || typeof raw !== 'object') {
    return { rev: 0, pinned: [], dirs: [], browsers: [], flat: [], groups: {} };
  }
  const dedup = (arr: unknown): string[] => {
    if (!Array.isArray(arr)) return [];
    const seen = new Set<string>();
    const out: string[] = [];
    for (const item of arr) {
      if (typeof item !== 'string') continue;
      const s = item.trim();
      if (!s || seen.has(s)) continue;
      seen.add(s);
      out.push(s);
    }
    return out;
  };
  const dedupDirs = (arr: unknown): string[] => {
    if (!Array.isArray(arr)) return [];
    const seen = new Set<string>();
    const out: string[] = [];
    for (const item of arr) {
      if (typeof item !== 'string') continue;
      const k = normDirKey(item);
      if (!k || seen.has(k)) continue;
      seen.add(k);
      out.push(k);
    }
    return out;
  };
  const groups: Record<string, string[]> = {};
  if (raw.groups && typeof raw.groups === 'object') {
    for (const [dir, ids] of Object.entries(raw.groups)) {
      const k = normDirKey(dir);
      if (!k) continue;
      const cleaned = dedup(ids);
      if (cleaned.length > 0) groups[k] = cleaned;
    }
  }
  return {
    rev: typeof raw.rev === 'number' && Number.isFinite(raw.rev) && raw.rev >= 0 ? Math.floor(raw.rev) : 0,
    pinned: dedup(raw.pinned),
    dirs: dedupDirs(raw.dirs),
    browsers: dedup(raw.browsers),
    flat: dedup(raw.flat),
    groups,
  };
}

export function isSidebarOrderEmpty(order: SidebarOrder | null | undefined): boolean {
  if (!order) return true;
  return (
    order.pinned.length === 0 &&
    order.dirs.length === 0 &&
    order.browsers.length === 0 &&
    order.flat.length === 0 &&
    Object.keys(order.groups).length === 0
  );
}

export function hasCustomDirOrder(order: SidebarOrder | null | undefined, dir: string): boolean {
  if (!order) return false;
  const key = normDirKey(dir);
  return !!key && Array.isArray(order.groups[key]) && order.groups[key].length > 0;
}

/** Stable creation-time descending comparator (new sessions on top, deterministic tie-breaker). */
export function compareCreatedDesc(
  a: Pick<SessionInfo, 'id' | 'createdAt'>,
  b: Pick<SessionInfo, 'id' | 'createdAt'>,
): number {
  return b.createdAt - a.createdAt || a.id.localeCompare(b.id);
}

/** Recent-activity descending comparator (most recently active on top, deterministic tie-breaker). */
export function compareRecentDesc(
  a: Pick<SessionInfo, 'id' | 'updatedAt' | 'createdAt'>,
  b: Pick<SessionInfo, 'id' | 'updatedAt' | 'createdAt'>,
): number {
  return b.updatedAt - a.updatedAt || b.createdAt - a.createdAt || a.id.localeCompare(b.id);
}

/**
 * Merge live sessions with a saved ID order:
 * - Unlisted sessions (newly created, newly pinned, or pre-upgrade) appear first, sorted by `createdAt DESC`.
 * - Listed sessions follow in exact saved index order, never shifting when `updatedAt` changes.
 */
export function sortSessionsByOrder<T extends Pick<SessionInfo, 'id' | 'createdAt'>>(
  items: readonly T[],
  savedIds: readonly string[] | undefined,
): T[] {
  if (items.length <= 1) return [...items];
  const idx = new Map<string, number>();
  if (savedIds) {
    for (let i = 0; i < savedIds.length; i++) {
      if (!idx.has(savedIds[i])) idx.set(savedIds[i], i);
    }
  }
  return [...items].sort((a, b) => {
    const ia = idx.get(a.id);
    const ib = idx.get(b.id);
    if (ia === undefined && ib === undefined) return compareCreatedDesc(a, b);
    if (ia === undefined) return -1;
    if (ib === undefined) return 1;
    return ia - ib;
  });
}

export interface OrderedDirGroup {
  dirKey: string;
  cwd: string;
  /** Earliest session creation timestamp in this directory (stable across new sessions & activity). */
  dirCreatedAt: number;
  /** Visible unpinned non-browser sessions in this directory, sorted by saved order + createdAt DESC. */
  list: SessionInfo[];
  /** Full canonical session ID list for this directory (including pinned & folded sessions) for slot-preserving reorders. */
  fullIds: string[];
}

/**
 * Group visible unpinned non-browser sessions by normalized workspace directory and sort both:
 * 1. Sessions within each directory by `order.groups[dirKey]` (unlisted by `createdAt DESC`).
 * 2. Directories themselves by `order.dirs` (unlisted by `min(createdAt) DESC`, so new sessions in an
 *    existing workspace do not cause that workspace to jump above others).
 */
export function buildOrderedDirGroups(
  allSessions: readonly SessionInfo[],
  visibleNonBrowserUnpinned: readonly SessionInfo[],
  order: SidebarOrder | null | undefined,
): OrderedDirGroup[] {
  const allByDir = new Map<string, SessionInfo[]>();
  const earliestByDir = new Map<string, number>();
  const displayCwdByDir = new Map<string, string>();

  for (const s of allSessions) {
    if (!isHostSession(s) || s.tool === 'browser') continue;
    const rawDir = sessionProjectDir(s);
    const key = normDirKey(rawDir);
    if (!key) continue;
    let bucket = allByDir.get(key);
    if (!bucket) allByDir.set(key, (bucket = []));
    bucket.push(s);
    const prevMin = earliestByDir.get(key);
    if (prevMin === undefined || s.createdAt < prevMin) {
      earliestByDir.set(key, s.createdAt);
      displayCwdByDir.set(key, rawDir);
    }
  }

  const visByDir = new Map<string, SessionInfo[]>();
  for (const s of visibleNonBrowserUnpinned) {
    const rawDir = sessionProjectDir(s);
    const key = normDirKey(rawDir);
    if (!key) continue;
    let bucket = visByDir.get(key);
    if (!bucket) visByDir.set(key, (bucket = []));
    bucket.push(s);
    if (!displayCwdByDir.has(key)) displayCwdByDir.set(key, rawDir);
    const prevMin = earliestByDir.get(key);
    if (prevMin === undefined || s.createdAt < prevMin) {
      earliestByDir.set(key, s.createdAt);
    }
  }

  const groups: OrderedDirGroup[] = [];
  for (const [dirKey, visList] of visByDir.entries()) {
    const saved = order?.groups[dirKey];
    const sortedVis = sortSessionsByOrder(visList, saved);
    const allInDir = allByDir.get(dirKey) ?? visList;
    const fullIds = sortSessionsByOrder(allInDir, saved).map((s) => s.id);
    groups.push({
      dirKey,
      cwd: displayCwdByDir.get(dirKey) ?? sessionProjectDir(sortedVis[0]),
      dirCreatedAt: earliestByDir.get(dirKey) ?? sortedVis[0].createdAt,
      list: sortedVis,
      fullIds,
    });
  }

  const dirIdx = new Map<string, number>();
  if (order?.dirs) {
    for (let i = 0; i < order.dirs.length; i++) {
      const k = normDirKey(order.dirs[i]);
      if (k && !dirIdx.has(k)) dirIdx.set(k, i);
    }
  }

  groups.sort((a, b) => {
    const ia = dirIdx.get(a.dirKey);
    const ib = dirIdx.get(b.dirKey);
    if (ia === undefined && ib === undefined) {
      return b.dirCreatedAt - a.dirCreatedAt || a.dirKey.localeCompare(b.dirKey);
    }
    if (ia === undefined) return -1;
    if (ib === undefined) return 1;
    return ia - ib;
  });

  return groups;
}

/**
 * Group visible unpinned non-browser sessions by normalized workspace directory in dynamic recent-activity order:
 * directories are ordered by `max(updatedAt) DESC` and sessions inside each directory by `updatedAt DESC`.
 */
export function buildRecentDirGroups(visibleNonBrowserUnpinned: readonly SessionInfo[]): OrderedDirGroup[] {
  const sorted = [...visibleNonBrowserUnpinned].sort(compareRecentDesc);
  const byDir = new Map<string, { cwd: string; minCreated: number; list: SessionInfo[] }>();
  for (const s of sorted) {
    const rawDir = sessionProjectDir(s);
    const key = normDirKey(rawDir);
    if (!key) continue;
    let bucket = byDir.get(key);
    if (!bucket) {
      bucket = { cwd: rawDir, minCreated: s.createdAt, list: [] };
      byDir.set(key, bucket);
    } else if (s.createdAt < bucket.minCreated) {
      bucket.minCreated = s.createdAt;
    }
    bucket.list.push(s);
  }
  const out: OrderedDirGroup[] = [];
  for (const [dirKey, { cwd, minCreated, list }] of byDir.entries()) {
    out.push({
      dirKey,
      cwd,
      dirCreatedAt: minCreated,
      list,
      fullIds: list.map((s) => s.id),
    });
  }
  return out;
}

/**
 * Freeze the current recent-activity visual order across all scopes into an initial `SidebarOrder` snapshot.
 * Used when switching from Recent Activity to Fixed Order for the first time so lists never jump unexpectedly.
 */
export function buildRecentOrderSnapshot(allSessions: readonly SessionInfo[]): SidebarOrder {
  const recentSorted = allSessions.filter(isHostSession).sort(compareRecentDesc);
  const pinned: string[] = [];
  const browsers: string[] = [];
  const flat: string[] = [];
  const groups: Record<string, string[]> = {};
  const unpinnedDirs: string[] = [];
  const unpinnedDirSet = new Set<string>();
  const pinnedOnlyDirs: string[] = [];
  const pinnedOnlyDirSet = new Set<string>();

  for (const s of recentSorted) {
    flat.push(s.id);
    if (s.pinned) pinned.push(s.id);
    if (s.tool === 'browser') {
      browsers.push(s.id);
      continue;
    }
    const dirKey = normDirKey(sessionProjectDir(s));
    if (!dirKey) continue;
    let bucket = groups[dirKey];
    if (!bucket) groups[dirKey] = bucket = [];
    bucket.push(s.id);
    if (!s.pinned) {
      if (!unpinnedDirSet.has(dirKey)) {
        unpinnedDirSet.add(dirKey);
        unpinnedDirs.push(dirKey);
      }
    } else if (!pinnedOnlyDirSet.has(dirKey)) {
      pinnedOnlyDirSet.add(dirKey);
      pinnedOnlyDirs.push(dirKey);
    }
  }

  const dirs = [...unpinnedDirs, ...pinnedOnlyDirs.filter((d) => !unpinnedDirSet.has(d))];
  return { rev: 0, pinned, dirs, browsers, flat, groups };
}

/** Full canonical list of all directory keys on a host (including directories whose sessions are all pinned/filtered). */
export function buildFullDirOrderKeys(
  allSessions: readonly SessionInfo[],
  order: SidebarOrder | null | undefined,
): string[] {
  const earliestByDir = new Map<string, number>();
  for (const s of allSessions) {
    if (!isHostSession(s) || s.tool === 'browser') continue;
    const key = normDirKey(sessionProjectDir(s));
    if (!key) continue;
    const prevMin = earliestByDir.get(key);
    if (prevMin === undefined || s.createdAt < prevMin) {
      earliestByDir.set(key, s.createdAt);
    }
  }
  const dirIdx = new Map<string, number>();
  if (order?.dirs) {
    for (let i = 0; i < order.dirs.length; i++) {
      const k = normDirKey(order.dirs[i]);
      if (k && !dirIdx.has(k)) dirIdx.set(k, i);
    }
  }
  return [...earliestByDir.keys()].sort((a, b) => {
    const ia = dirIdx.get(a);
    const ib = dirIdx.get(b);
    if (ia === undefined && ib === undefined) {
      return (earliestByDir.get(b) ?? 0) - (earliestByDir.get(a) ?? 0) || a.localeCompare(b);
    }
    if (ia === undefined) return -1;
    if (ib === undefined) return 1;
    return ia - ib;
  });
}

export type DirVisualItem =
  | { kind: 'session'; key: string; session: SessionInfo; memberIds: [string] }
  | { kind: 'worktree'; key: string; branch: string; cwd: string; members: SessionInfo[]; memberIds: string[] };

/**
 * Build visual top-level items for a directory's unfolded (`recent`) sessions:
 * when >= 2 recent sessions share `(normDirKey(cwd), worktree.branch)`, they coalesce into a single
 * `.wt-group` card positioned at the topmost member's slot while preserving internal member order.
 */
export function buildDirectoryVisualItems(recent: readonly SessionInfo[]): DirVisualItem[] {
  const wtMembers = new Map<string, SessionInfo[]>();
  for (const s of recent) {
    if (!s.worktree?.branch) continue;
    const wk = `${normDirKey(s.cwd)}::${s.worktree.branch}`;
    let arr = wtMembers.get(wk);
    if (!arr) wtMembers.set(wk, (arr = []));
    arr.push(s);
  }

  const emittedWt = new Set<string>();
  const out: DirVisualItem[] = [];
  for (const s of recent) {
    const wk = s.worktree?.branch ? `${normDirKey(s.cwd)}::${s.worktree.branch}` : '';
    const members = wk ? wtMembers.get(wk) : undefined;
    if (!members || members.length < 2) {
      out.push({ kind: 'session', key: s.id, session: s, memberIds: [s.id] });
      continue;
    }
    if (emittedWt.has(wk)) continue;
    emittedWt.add(wk);
    out.push({
      kind: 'worktree',
      key: wk,
      branch: s.worktree!.branch,
      cwd: s.cwd,
      members,
      memberIds: members.map((m) => m.id),
    });
  }
  return out;
}

/** Reorder a flat list of unique IDs by placing `draggedId` before or after `targetId`. Returns null if no-op. */
export function reorderFlatIds(
  ids: readonly string[],
  draggedId: string,
  targetId: string,
  position: 'before' | 'after',
): string[] | null {
  if (!draggedId || !targetId || draggedId === targetId) return null;
  const fromIdx = ids.indexOf(draggedId);
  if (fromIdx < 0 || !ids.includes(targetId)) return null;
  const next = ids.filter((id) => id !== draggedId);
  const targetIdx = next.indexOf(targetId);
  if (targetIdx < 0) return null;
  const insertIdx = position === 'before' ? targetIdx : targetIdx + 1;
  next.splice(insertIdx, 0, draggedId);
  if (next.length === ids.length && next.every((v, i) => v === ids[i])) return null;
  return next;
}

/** Move one ID up, down, or to the top within a flat ID list (for touch/mobile menu actions). Returns null if no-op. */
export function moveIdByStep(
  ids: readonly string[],
  id: string,
  dir: 'up' | 'down' | 'top',
): string[] | null {
  const idx = ids.indexOf(id);
  if (idx < 0) return null;
  if (dir === 'top') {
    if (idx === 0) return null;
    return [id, ...ids.slice(0, idx), ...ids.slice(idx + 1)];
  }
  if (dir === 'up') {
    if (idx === 0) return null;
    const next = [...ids];
    [next[idx - 1], next[idx]] = [next[idx], next[idx - 1]];
    return next;
  }
  if (idx >= ids.length - 1) return null;
  const next = [...ids];
  [next[idx], next[idx + 1]] = [next[idx + 1], next[idx]];
  return next;
}

/**
 * Replace the exact slot positions occupied by `subsetIds` in `fullIds` with `newSubsetIds`,
 * leaving all non-subset elements (e.g. pinned or folded sessions, or sibling sessions outside a worktree)
 * pinned to their exact original indices.
 */
export function reorderSubsequenceSlots(
  fullIds: readonly string[],
  subsetIds: readonly string[],
  newSubsetIds: readonly string[],
): string[] {
  if (subsetIds.length !== newSubsetIds.length) return [...fullIds];
  const subsetSet = new Set(subsetIds);
  const slots: number[] = [];
  for (let i = 0; i < fullIds.length; i++) {
    if (subsetSet.has(fullIds[i])) slots.push(i);
  }
  if (slots.length !== newSubsetIds.length) return [...fullIds];
  const out = [...fullIds];
  for (let i = 0; i < slots.length; i++) {
    out[slots[i]] = newSubsetIds[i];
  }
  return out;
}

/** Reorder visual top-level items (single sessions and whole `.wt-group` cards) within a directory's single session list. */
export function reorderDirectoryVisualItems(
  fullDirIds: readonly string[],
  visualItems: readonly DirVisualItem[],
  draggedKey: string,
  targetKey: string,
  position: 'before' | 'after',
): string[] | null {
  const keys = visualItems.map((it) => it.key);
  const nextKeys = reorderFlatIds(keys, draggedKey, targetKey, position);
  if (!nextKeys) return null;
  const byKey = new Map(visualItems.map((it) => [it.key, it]));
  const oldFlat = visualItems.flatMap((it) => it.memberIds);
  const newFlat = nextKeys.flatMap((k) => byKey.get(k)!.memberIds);
  const merged = reorderSubsequenceSlots(fullDirIds, oldFlat, newFlat);
  if (merged.length === fullDirIds.length && merged.every((v, i) => v === fullDirIds[i])) return null;
  return merged;
}

/** Step-move a visual top-level item (single session or whole `.wt-group` card) inside a directory's single session list. */
export function moveDirectoryVisualItemByStep(
  fullDirIds: readonly string[],
  visualItems: readonly DirVisualItem[],
  itemKey: string,
  dir: 'up' | 'down' | 'top',
): string[] | null {
  const keys = visualItems.map((it) => it.key);
  const nextKeys = moveIdByStep(keys, itemKey, dir);
  if (!nextKeys) return null;
  const byKey = new Map(visualItems.map((it) => [it.key, it]));
  const oldFlat = visualItems.flatMap((it) => it.memberIds);
  const newFlat = nextKeys.flatMap((k) => byKey.get(k)!.memberIds);
  const merged = reorderSubsequenceSlots(fullDirIds, oldFlat, newFlat);
  if (merged.length === fullDirIds.length && merged.every((v, i) => v === fullDirIds[i])) return null;
  return merged;
}

/** Reorder a subset of sessions (e.g. inside a `.wt-group` branch card or inside expanded `OldList`) while preserving all other slots. */
export function reorderDirectorySubset(
  fullDirIds: readonly string[],
  subsetIds: readonly string[],
  draggedId: string,
  targetId: string,
  position: 'before' | 'after',
): string[] | null {
  const nextSubset = reorderFlatIds(subsetIds, draggedId, targetId, position);
  if (!nextSubset) return null;
  const merged = reorderSubsequenceSlots(fullDirIds, subsetIds, nextSubset);
  if (merged.length === fullDirIds.length && merged.every((v, i) => v === fullDirIds[i])) return null;
  return merged;
}

/** Step-move one session inside a subset (e.g. inside a `.wt-group` card or expanded `OldList`). */
export function moveDirectorySubsetByStep(
  fullDirIds: readonly string[],
  subsetIds: readonly string[],
  sessionId: string,
  dir: 'up' | 'down' | 'top',
): string[] | null {
  const nextSubset = moveIdByStep(subsetIds, sessionId, dir);
  if (!nextSubset) return null;
  const merged = reorderSubsequenceSlots(fullDirIds, subsetIds, nextSubset);
  if (merged.length === fullDirIds.length && merged.every((v, i) => v === fullDirIds[i])) return null;
  return merged;
}

/** Apply a scoped SidebarOrderSetParams optimistically to the current client snapshot. */
export function applyOptimisticScopeOrder(
  current: SidebarOrder | null | undefined,
  params: SidebarOrderSetParams,
): SidebarOrder {
  const base = normalizeSidebarOrder(current);
  const next: SidebarOrder = {
    rev: base.rev,
    pinned: [...base.pinned],
    dirs: [...base.dirs],
    browsers: [...base.browsers],
    flat: [...base.flat],
    groups: { ...base.groups },
  };
  switch (params.scope) {
    case 'pinned':
      next.pinned = params.reset ? [] : [...(params.ids ?? [])];
      break;
    case 'dirs':
      next.dirs = params.reset ? [] : (params.ids ?? []).map(normDirKey).filter(Boolean);
      break;
    case 'browsers':
      next.browsers = params.reset ? [] : [...(params.ids ?? [])];
      break;
    case 'flat':
      next.flat = params.reset ? [] : [...(params.ids ?? [])];
      break;
    case 'dir': {
      const k = normDirKey(params.dir ?? '');
      if (k) {
        if (params.reset || !params.ids?.length) {
          delete next.groups[k];
        } else {
          next.groups[k] = [...params.ids];
        }
      }
      break;
    }
    case 'all':
      if (params.reset) {
        next.pinned = [];
        next.dirs = [];
        next.browsers = [];
        next.flat = [];
        next.groups = {};
      } else if (params.order) {
        const merged = normalizeSidebarOrder(params.order);
        next.pinned = merged.pinned;
        next.dirs = merged.dirs;
        next.browsers = merged.browsers;
        next.flat = merged.flat;
        next.groups = merged.groups;
      }
      break;
  }
  return next;
}

export interface LocalFlatOrderRecord {
  ids: string[];
  /** Server `rev` observed when this local flat order was written (used to distinguish reloads from remote resets). */
  baseRev?: number;
}

export interface SidebarOrderSyncDeps {
  rpcGet: (hostId: string) => Promise<SidebarOrder>;
  rpcSet: (hostId: string, params: SidebarOrderSetParams) => Promise<SidebarOrder>;
  getUiOrder: (hostId: string) => SidebarOrder;
  setUiOrder: (hostId: string, order: SidebarOrder) => void;
  readLocal: (hostId: string) => SidebarOrder | null;
  writeLocal: (hostId: string, order: SidebarOrder) => void;
  clearLocal: (hostId: string) => void;
  /** Optional device-local fallback for `flat` order when connected to an older daemon that supports `sidebar.order.*` without `flat`. */
  readLocalFlat?: (hostId: string) => LocalFlatOrderRecord | string[] | null;
  writeLocalFlat?: (hostId: string, record: LocalFlatOrderRecord) => void;
  clearLocalFlat?: (hostId: string) => void;
  isUnknownMethod: (err: unknown) => boolean;
  isUnsupportedFlatScope?: (err: unknown) => boolean;
  isConflict: (err: unknown) => boolean;
  onConflict: (err: unknown) => void;
  onError: (err: unknown) => void;
}

export function isUnsupportedFlatScopeError(err: unknown): boolean {
  const raw =
    err instanceof Error
      ? err.message
      : typeof err === 'string'
        ? err
        : typeof err === 'object' && err !== null && 'message' in err
          ? String((err as { message?: unknown }).message ?? '')
          : '';
  return /unknown variant\s+[`'"]?flat[`'"]?/i.test(raw);
}

export interface SidebarOrderSyncController {
  refresh: (hostId: string, forceApply?: boolean) => Promise<boolean>;
  update: (hostId: string, params: Omit<SidebarOrderSetParams, 'expectedRev'>) => Promise<boolean>;
  onNotification: (hostId: string, raw: Partial<SidebarOrder> | null | undefined) => void;
  onDisconnect: (hostId: string) => void;
  hasLoaded: (hostId: string) => boolean;
}

/**
 * Per-host sidebar order sync coordinator:
 * - Separates server-observed revision (`observedRev`) from the local write queue's base revision (`writeBaseRev`)
 *   so external `sidebar.orderUpdated` or concurrent refreshes never overwrite `expectedRev` while local writes are queued.
 * - Guards non-forced refreshes against out-of-order stale responses via `refreshGen` + monotonic `observedRev`.
 * - Caches the latest confirmed server snapshot (`confirmedOrder`) to roll back optimistic UI cleanly even if offline.
 * - Gracefully degrades `flat` scope to local storage when connected to older daemons that have `sidebar.order.*` without `flat`.
 * - Returns `Promise<boolean>` from `update()` so callers only toast success when a write genuinely persisted.
 */
export function createSidebarOrderSync(deps: SidebarOrderSyncDeps): SidebarOrderSyncController {
  const legacy = new Set<string>();
  const legacyFlat = new Set<string>();
  const loaded = new Set<string>();
  const confirmedOrder = new Map<string, SidebarOrder>();
  const observedRev = new Map<string, number>();
  const writeBaseRev = new Map<string, number>();
  const pending = new Map<string, number>();
  const epoch = new Map<string, number>();
  const refreshGen = new Map<string, number>();
  const queue = new Map<string, Promise<void>>();

  const checkUnsupportedFlatScope = deps.isUnsupportedFlatScope ?? isUnsupportedFlatScopeError;

  const normalizeFlatIds = (ids: readonly string[] | null | undefined): string[] =>
    normalizeSidebarOrder({ flat: ids ? [...ids] : [] }).flat;

  const hasNonFlatEntries = (o: SidebarOrder): boolean =>
    o.pinned.length > 0 || o.dirs.length > 0 || o.browsers.length > 0 || Object.keys(o.groups).length > 0;

  const parseLocalFlat = (raw: LocalFlatOrderRecord | string[] | null | undefined): LocalFlatOrderRecord | null => {
    if (!raw) return null;
    if (Array.isArray(raw)) {
      const ids = normalizeFlatIds(raw);
      return ids.length > 0 ? { ids } : null;
    }
    if (typeof raw === 'object' && Array.isArray(raw.ids)) {
      const ids = normalizeFlatIds(raw.ids);
      if (ids.length === 0) return null;
      const baseRev =
        typeof raw.baseRev === 'number' && Number.isFinite(raw.baseRev) && raw.baseRev >= 0
          ? Math.floor(raw.baseRev)
          : undefined;
      return baseRev !== undefined ? { ids, baseRev } : { ids };
    }
    return null;
  };

  const saveLocalFlat = (hostId: string, ids: string[], baseRev: number) => {
    if (ids.length === 0) deps.clearLocalFlat?.(hostId);
    else deps.writeLocalFlat?.(hostId, { ids, baseRev: Math.max(0, Math.floor(baseRev)) });
  };

  const mergeFlatFallback = (
    hostId: string,
    order: SidebarOrder,
    opts?: { prevObs?: number; checkServerReset?: boolean },
  ): SidebarOrder => {
    if (order.flat.length > 0) {
      legacyFlat.delete(hostId);
      deps.clearLocalFlat?.(hostId);
      return order;
    }
    const localFlat = parseLocalFlat(deps.readLocalFlat?.(hostId));
    if (!localFlat) return order;
    const prevObs = opts?.prevObs ?? -1;
    const serverResetAfterSave =
      (opts?.checkServerReset ?? true) &&
      order.rev > 0 &&
      isSidebarOrderEmpty(order) &&
      ((prevObs >= 0 && order.rev > prevObs) ||
        (localFlat.baseRev !== undefined && order.rev > localFlat.baseRev));
    if (serverResetAfterSave) {
      deps.clearLocalFlat?.(hostId);
      return order;
    }
    return { ...order, flat: localFlat.ids };
  };

  const bumpRefreshGen = (hostId: string): number => {
    const next = (refreshGen.get(hostId) ?? 0) + 1;
    refreshGen.set(hostId, next);
    return next;
  };

  const refresh = async (hostId: string, forceApply = false): Promise<boolean> => {
    const myGen = bumpRefreshGen(hostId);
    try {
      const raw = await deps.rpcGet(hostId);
      legacy.delete(hostId);
      let server = normalizeSidebarOrder(raw);

      // One-time migration from legacy client-local order after the daemon upgrades to support `sidebar.order.*`.
      if (server.rev === 0 && isSidebarOrderEmpty(server)) {
        const local = deps.readLocal(hostId);
        if (local && !isSidebarOrderEmpty(local)) {
          try {
            const migrated = await deps.rpcSet(hostId, {
              scope: 'all',
              order: local,
              expectedRev: 0,
            });
            server = normalizeSidebarOrder(migrated);
            if (local.flat.length > 0 && server.flat.length === 0 && hasNonFlatEntries(server)) {
              legacyFlat.add(hostId);
              saveLocalFlat(hostId, local.flat, server.rev);
              server = { ...server, flat: local.flat };
            }
            deps.clearLocal(hostId);
          } catch (err) {
            if (deps.isConflict(err)) {
              deps.clearLocal(hostId);
              const latest = await deps.rpcGet(hostId).catch(() => null);
              if (latest) server = normalizeSidebarOrder(latest);
            }
          }
        }
      }

      const prevObs = observedRev.get(hostId) ?? -1;
      if (!forceApply) {
        if (refreshGen.get(hostId) !== myGen) return true;
        if (server.rev < prevObs) return true;
      }

      server = mergeFlatFallback(hostId, server, { prevObs });
      observedRev.set(hostId, server.rev);
      confirmedOrder.set(hostId, server);
      loaded.add(hostId);
      if (forceApply || (pending.get(hostId) ?? 0) === 0) {
        deps.setUiOrder(hostId, server);
      }
      return true;
    } catch (err) {
      if (deps.isUnknownMethod(err)) {
        legacy.add(hostId);
        loaded.add(hostId);
        const local = deps.readLocal(hostId) ?? EMPTY_SIDEBAR_ORDER;
        confirmedOrder.set(hostId, local);
        if (forceApply || (pending.get(hostId) ?? 0) === 0) {
          deps.setUiOrder(hostId, local);
        }
        return true;
      }
      return false;
    }
  };

  const update = (hostId: string, params: Omit<SidebarOrderSetParams, 'expectedRev'>): Promise<boolean> => {
    const prevUi = deps.getUiOrder(hostId) ?? EMPTY_SIDEBAR_ORDER;
    const optimistic = applyOptimisticScopeOrder(prevUi, params);
    deps.setUiOrder(hostId, optimistic);

    if (legacy.has(hostId)) {
      const nextLocal: SidebarOrder = {
        ...optimistic,
        rev: Math.max(prevUi.rev, confirmedOrder.get(hostId)?.rev ?? 0) + 1,
      };
      if (isSidebarOrderEmpty(nextLocal)) {
        deps.clearLocal(hostId);
        deps.clearLocalFlat?.(hostId);
      } else {
        deps.writeLocal(hostId, nextLocal);
      }
      confirmedOrder.set(hostId, nextLocal);
      deps.setUiOrder(hostId, nextLocal);
      return Promise.resolve(true);
    }

    if (params.scope === 'flat' && legacyFlat.has(hostId)) {
      const nextFlat = params.reset ? [] : normalizeFlatIds(params.ids);
      const baseConfirmed = confirmedOrder.get(hostId) ?? prevUi;
      saveLocalFlat(hostId, nextFlat, observedRev.get(hostId) ?? baseConfirmed.rev);
      confirmedOrder.set(hostId, { ...baseConfirmed, flat: nextFlat });
      return Promise.resolve(true);
    }

    const myEpoch = epoch.get(hostId) ?? 0;
    const prevPending = pending.get(hostId) ?? 0;
    const capturedBaseRev = confirmedOrder.get(hostId)?.rev ?? prevUi.rev;
    if (prevPending === 0) {
      writeBaseRev.set(hostId, capturedBaseRev);
    }
    pending.set(hostId, prevPending + 1);

    let persisted = false;
    const prevChain = queue.get(hostId) ?? Promise.resolve();
    const task = prevChain
      .catch(() => {})
      .then(async () => {
        try {
          if ((epoch.get(hostId) ?? 0) !== myEpoch) {
            if ((pending.get(hostId) ?? 1) <= 1) {
              deps.setUiOrder(hostId, confirmedOrder.get(hostId) ?? EMPTY_SIDEBAR_ORDER);
            }
            return;
          }
          const expectedRev = writeBaseRev.get(hostId) ?? capturedBaseRev;
          const saved = await deps.rpcSet(hostId, {
            ...params,
            expectedRev,
          });
          let norm = normalizeSidebarOrder(saved);
          if (
            params.scope === 'all' &&
            !params.reset &&
            (params.order?.flat?.length ?? 0) > 0 &&
            norm.flat.length === 0 &&
            hasNonFlatEntries(norm)
          ) {
            // Older daemon accepted `scope: 'all'` but stripped the unknown `flat` field — degrade `flat` locally.
            const keptFlat = normalizeFlatIds(params.order?.flat);
            legacyFlat.add(hostId);
            saveLocalFlat(hostId, keptFlat, norm.rev);
            norm = { ...norm, flat: keptFlat };
          } else if (params.scope === 'all' && params.reset) {
            deps.clearLocalFlat?.(hostId);
          } else {
            // Non-`all` mutations (e.g. resetting one directory) never reset `flat`; keep local fallback aligned with the new rev.
            const wasEmptyServer = norm.flat.length === 0 && isSidebarOrderEmpty(norm);
            norm = mergeFlatFallback(hostId, norm, { checkServerReset: false });
            if (wasEmptyServer && norm.flat.length > 0) {
              saveLocalFlat(hostId, norm.flat, norm.rev);
            }
          }
          if ((epoch.get(hostId) ?? 0) === myEpoch) {
            writeBaseRev.set(hostId, norm.rev);
          }
          const prevObs = observedRev.get(hostId) ?? -1;
          if (norm.rev >= prevObs) {
            observedRev.set(hostId, norm.rev);
            confirmedOrder.set(hostId, norm);
          }
          bumpRefreshGen(hostId);
          if ((pending.get(hostId) ?? 1) <= 1) {
            deps.setUiOrder(hostId, norm.rev >= prevObs ? norm : (confirmedOrder.get(hostId) ?? norm));
          }
          persisted = true;
        } catch (err) {
          if (deps.isUnknownMethod(err)) {
            legacy.add(hostId);
            const cur = deps.getUiOrder(hostId) ?? optimistic;
            const nextLocal: SidebarOrder = {
              ...cur,
              rev: Math.max(cur.rev, confirmedOrder.get(hostId)?.rev ?? 0) + 1,
            };
            if (isSidebarOrderEmpty(nextLocal)) {
              deps.clearLocal(hostId);
              deps.clearLocalFlat?.(hostId);
            } else {
              deps.writeLocal(hostId, nextLocal);
            }
            confirmedOrder.set(hostId, nextLocal);
            deps.setUiOrder(hostId, nextLocal);
            persisted = true;
            return;
          }
          if (params.scope === 'flat' && checkUnsupportedFlatScope(err)) {
            // Older daemon supports `sidebar.order.set` without `SidebarOrderScope::Flat` — degrade `flat` locally.
            legacyFlat.add(hostId);
            const nextFlat = params.reset ? [] : normalizeFlatIds(params.ids);
            const baseConfirmed = confirmedOrder.get(hostId) ?? prevUi;
            saveLocalFlat(hostId, nextFlat, observedRev.get(hostId) ?? baseConfirmed.rev);
            const mergedConfirmed: SidebarOrder = { ...baseConfirmed, flat: nextFlat };
            confirmedOrder.set(hostId, mergedConfirmed);
            if ((pending.get(hostId) ?? 1) <= 1) {
              deps.setUiOrder(hostId, mergedConfirmed);
            }
            persisted = true;
            return;
          }
          if (deps.isConflict(err)) {
            deps.onConflict(err);
          } else {
            deps.onError(err);
          }
          // Invalidate any stale writes queued behind this failure and restore daemon truth (or last confirmed snapshot).
          epoch.set(hostId, Math.max(epoch.get(hostId) ?? 0, myEpoch) + 1);
          writeBaseRev.delete(hostId);
          const refreshed = await refresh(hostId, true);
          if (!refreshed) {
            deps.setUiOrder(hostId, confirmedOrder.get(hostId) ?? EMPTY_SIDEBAR_ORDER);
          }
        } finally {
          const left = Math.max(0, (pending.get(hostId) ?? 1) - 1);
          if (left === 0) {
            pending.delete(hostId);
            writeBaseRev.delete(hostId);
          } else {
            pending.set(hostId, left);
          }
        }
      });

    queue.set(hostId, task);
    return task.then(() => persisted);
  };

  const onNotification = (hostId: string, raw: Partial<SidebarOrder> | null | undefined) => {
    legacy.delete(hostId);
    loaded.add(hostId);
    const prevObs = observedRev.get(hostId) ?? -1;
    let next = normalizeSidebarOrder(raw);
    if (next.rev < prevObs) return;
    next = mergeFlatFallback(hostId, next, { prevObs });
    observedRev.set(hostId, next.rev);
    confirmedOrder.set(hostId, next);
    bumpRefreshGen(hostId);
    if ((pending.get(hostId) ?? 0) === 0) {
      deps.setUiOrder(hostId, next);
    }
  };

  const onDisconnect = (hostId: string) => {
    legacy.delete(hostId);
    legacyFlat.delete(hostId);
    loaded.delete(hostId);
    observedRev.delete(hostId);
    writeBaseRev.delete(hostId);
    bumpRefreshGen(hostId);
    epoch.set(hostId, (epoch.get(hostId) ?? 0) + 1);
    if ((pending.get(hostId) ?? 0) > 0) {
      deps.setUiOrder(hostId, confirmedOrder.get(hostId) ?? EMPTY_SIDEBAR_ORDER);
    }
  };

  const hasLoaded = (hostId: string) => loaded.has(hostId);

  return { refresh, update, onNotification, onDisconnect, hasLoaded };
}
