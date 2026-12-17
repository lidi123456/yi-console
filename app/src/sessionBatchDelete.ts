// Pure filtering, protection, worktree-reclaim classification, and worktree-safe batch deletion
// orchestration shared by directory quick-clean rules (Stage 1) and sidebar multi-select (Stage 2).
// Kept free of DOM/React/i18n/store imports so Node unit tests can import it directly.

import { isHostSession, isSideChatSession, normDirPath, sessionProjectDir, type SessionInfo } from './types.ts';
import { isSessionUnread } from './sidebarStatus.ts';
import { fmtTokens, tokensOf } from './statsCore.ts';

export type BatchDeleteRule = 'exited' | 'foldedOld' | 'all';

export type ProtectionReason =
  | 'pinned'
  | 'waiting-permission'
  | 'running'
  | 'restart-interrupted'
  | 'auto-resume'
  | 'queued'
  | 'unread'
  | 'active-side';

export interface WorktreeUsageEntry {
  path: string;
  repoRoot?: string | null;
  branch?: string | null;
  sizeBytes: number;
  modifiedAt?: number | null;
  cleanAndMerged: boolean;
  reclaimable?: boolean;
  sessionCount: number;
  boundSessionIds?: string[];
}

export type WorktreeCleanupStatus =
  | { kind: 'attached'; branch: string }
  | { kind: 'loading'; branch: string }
  | { kind: 'unknown'; branch: string }
  | { kind: 'shared-kept'; branch: string; remainingCount: number }
  | { kind: 'will-reclaim'; branch: string; sizeBytes: number }
  | { kind: 'unmerged-kept'; branch: string; sizeBytes: number };

export interface FoldedOldCheckOpts {
  staleDays: number;
  now: number;
  unseen: boolean;
  hasActiveSide: boolean;
}

export interface BatchDeleteContext {
  staleDays: number;
  now: number;
  isUnseen: (s: SessionInfo) => boolean;
  activeSessionId?: string | null;
}

export interface BatchDeleteSelection {
  candidates: SessionInfo[];
  defaultSelectedIds: string[];
  protectedCount: number;
  dirTotal: number;
}

export interface RecheckResult {
  toDelete: SessionInfo[];
  skippedBusyIds: string[];
  alreadyGoneIds: string[];
}

export interface BatchDeletePlan {
  lanes: SessionInfo[][];
  activeLast: SessionInfo | null;
}

export interface BatchDeleteExecutionResult {
  deletedSessions: SessionInfo[];
  deletedIds: string[];
  failedIds: string[];
  firstError: unknown;
}

export interface SessionBatchDeleteRpcResponse {
  deleted?: string[];
  missing?: string[];
  failed?: { sessionId: string; error?: string }[];
}

export interface ModalReqSnapshot<T> {
  readonly version: number;
  readonly req: T | null;
}

export interface ModalReqStore<T> {
  getSnapshot: () => ModalReqSnapshot<T>;
  subscribe: (cb: () => void) => () => void;
  open: (req: T) => void;
  close: () => void;
}

/** Immutable external store for modal open/close transitions so useSyncExternalStore always re-renders on close. */
export function createModalReqStore<T>(): ModalReqStore<T> {
  let snap: ModalReqSnapshot<T> = { version: 0, req: null };
  const subs = new Set<() => void>();
  const emit = () => {
    subs.forEach((f) => f());
  };
  return {
    getSnapshot: () => snap,
    subscribe: (cb) => {
      subs.add(cb);
      return () => subs.delete(cb);
    },
    open: (req) => {
      snap = { version: snap.version + 1, req };
      emit();
    },
    close: () => {
      if (snap.req === null) return;
      snap = { version: snap.version + 1, req: null };
      emit();
    },
  };
}

export const DEFAULT_BATCH_DELETE_CHUNK_SIZE = 15;

const ERROR_FRESH_MS = 24 * 3600 * 1000;
const DAY_MS = 86_400_000;

/** Build a parentId -> side-chat sessions map from a host's session list. */
export function buildSideByParentMap(sessions: readonly SessionInfo[]): Map<string, SessionInfo[]> {
  const map = new Map<string, SessionInfo[]>();
  for (const s of sessions) {
    if (!isSideChatSession(s) || !s.parentId) continue;
    let list = map.get(s.parentId);
    if (!list) map.set(s.parentId, (list = []));
    list.push(s);
  }
  return map;
}

/** True when a session has a live process, running background tasks, or pending approval that deletion would interrupt. */
export function isSessionBusy(s: SessionInfo): boolean {
  if (s.tool === 'files' || s.tool === 'browser') return false;
  return (
    s.status === 'running' ||
    s.status === 'starting' ||
    s.status === 'waiting-permission' ||
    s.pendingPermissions > 0 ||
    (s.backgroundTasks?.length ?? 0) > 0
  );
}

/** Mirror of overview.ts sideActiveStatus + sideChat.ts isSideChatBusy (React-free) for active side-chat checks. */
function isSideChatActive(s: SessionInfo, now: number): boolean {
  if (s.tool === 'files' || s.tool === 'browser') return false;
  if (
    s.pendingPermissions > 0 ||
    s.status === 'waiting-permission' ||
    s.restartInterrupted ||
    s.autoResumePaused ||
    (s.backgroundTasks?.length ?? 0) > 0
  ) {
    return true;
  }
  if (s.mode !== 'terminal' && (s.status === 'running' || s.status === 'starting')) return true;
  if (s.status === 'error' && now - (s.lastProcessErrorAt ?? s.updatedAt) < ERROR_FRESH_MS) return true;
  if (s.autoResume) return true;
  return false;
}

/** True when any child side chat / AI review has active work, needs attention, or has unread output. */
export function hasActiveSideChats(
  sides: readonly SessionInfo[] | undefined,
  opts: { now: number; isUnseen: (s: SessionInfo) => boolean },
): boolean {
  if (!sides?.length) return false;
  for (const sc of sides) {
    if (isSideChatActive(sc, opts.now)) return true;
    if (isSessionUnread(sc, { unseen: opts.isUnseen(sc), active: false })) return true;
  }
  return false;
}

/**
 * Shared predicate determining whether a session is folded into the sidebar's "Show more (N)" section.
 * Used identically by Sidebar's OldList and the "Clean Folded Old Sessions" cleanup rule so counts match 1:1.
 */
export function isFoldedOldSession(s: SessionInfo, opts: FoldedOldCheckOpts): boolean {
  if (s.pinned || opts.staleDays <= 0) return false;
  if (s.status !== 'exited' && s.status !== 'error') return false;
  if (opts.now - s.updatedAt <= opts.staleDays * DAY_MS) return false;
  if (
    s.restartInterrupted ||
    s.autoResume ||
    s.autoResumePaused ||
    (s.queued?.length ?? 0) > 0 ||
    (s.backgroundTasks?.length ?? 0) > 0
  ) {
    return false;
  }
  if (isSessionUnread(s, { unseen: opts.unseen, active: false })) return false;
  if (opts.hasActiveSide) return false;
  return true;
}

/** Enumerate all reasons why a session is protected from default batch-delete selection. */
export function getProtectionReasons(
  s: SessionInfo,
  opts: {
    now: number;
    isUnseen: (s: SessionInfo) => boolean;
    activeSessionId?: string | null;
    sides?: readonly SessionInfo[];
  },
): ProtectionReason[] {
  const reasons: ProtectionReason[] = [];
  if (s.pinned) reasons.push('pinned');
  if (s.tool !== 'files' && s.tool !== 'browser') {
    if (s.status === 'waiting-permission' || s.pendingPermissions > 0) reasons.push('waiting-permission');
    if (s.status === 'running' || s.status === 'starting' || (s.backgroundTasks?.length ?? 0) > 0) {
      reasons.push('running');
    }
  }
  if (s.restartInterrupted) reasons.push('restart-interrupted');
  if (s.autoResume || s.autoResumePaused) reasons.push('auto-resume');
  if ((s.queued?.length ?? 0) > 0) reasons.push('queued');
  if (isSessionUnread(s, { unseen: opts.isUnseen(s), active: opts.activeSessionId === s.id })) {
    reasons.push('unread');
  }
  if (hasActiveSideChats(opts.sides, { now: opts.now, isUnseen: opts.isUnseen })) {
    reasons.push('active-side');
  }
  return reasons;
}

/** All top-level non-browser host sessions belonging to a workspace directory (including pinned ones). */
export function dirWorkspaceSessions(allHostSessions: readonly SessionInfo[], cwd: string): SessionInfo[] {
  const targetDir = normDirPath(cwd);
  return allHostSessions.filter(
    (s) => isHostSession(s) && s.tool !== 'browser' && normDirPath(sessionProjectDir(s)) === targetDir,
  );
}

/**
 * Shared selection engine for directory quick-clean rules and sidebar multi-select presets.
 * - `exited`: exited/error sessions with zero protection reasons (default all checked).
 * - `foldedOld`: exact match with `isFoldedOldSession` / sidebar "Show more (N)" (default all checked).
 * - `all`: every session in the directory; protected sessions appear in the checklist unchecked by default.
 */
export function selectDeletable(
  allHostSessions: readonly SessionInfo[],
  cwd: string,
  rule: BatchDeleteRule,
  ctx: BatchDeleteContext,
): BatchDeleteSelection {
  const sideByParent = buildSideByParentMap(allHostSessions);
  const dirList = dirWorkspaceSessions(allHostSessions, cwd);
  const dirTotal = dirList.length;

  const reasonsById = new Map<string, ProtectionReason[]>();
  let protectedTotal = 0;
  for (const s of dirList) {
    const reasons = getProtectionReasons(s, {
      now: ctx.now,
      isUnseen: ctx.isUnseen,
      activeSessionId: ctx.activeSessionId,
      sides: sideByParent.get(s.id),
    });
    reasonsById.set(s.id, reasons);
    if (reasons.length > 0) protectedTotal++;
  }

  if (rule === 'all') {
    const ordered = [...dirList].sort((a, b) => {
      if (!!a.pinned !== !!b.pinned) return a.pinned ? -1 : 1;
      return b.updatedAt - a.updatedAt;
    });
    const defaultSelectedIds = ordered
      .filter((s) => (reasonsById.get(s.id)?.length ?? 0) === 0)
      .map((s) => s.id);
    return {
      candidates: ordered,
      defaultSelectedIds,
      protectedCount: protectedTotal,
      dirTotal,
    };
  }

  if (rule === 'foldedOld') {
    const candidates = dirList.filter((s) =>
      isFoldedOldSession(s, {
        staleDays: ctx.staleDays,
        now: ctx.now,
        unseen: ctx.isUnseen(s),
        hasActiveSide: hasActiveSideChats(sideByParent.get(s.id), {
          now: ctx.now,
          isUnseen: ctx.isUnseen,
        }),
      }),
    );
    return {
      candidates,
      defaultSelectedIds: candidates.map((s) => s.id),
      protectedCount: protectedTotal,
      dirTotal,
    };
  }

  // `exited`: exited or errored sessions with no protection reason
  const candidates = dirList.filter(
    (s) => (s.status === 'exited' || s.status === 'error') && (reasonsById.get(s.id)?.length ?? 0) === 0,
  );
  return {
    candidates,
    defaultSelectedIds: candidates.map((s) => s.id),
    protectedCount: protectedTotal,
    dirTotal,
  };
}

/** True when at least one candidate session owns a daemon-managed (non-attached, non-collab) worktree. */
export function hasManagedWorktreeCandidates(sessions: readonly SessionInfo[]): boolean {
  return sessions.some((s) => !!s.worktree && !s.worktree.attached && !s.collab);
}

/** Resolve live worktree cleanup impact for a single candidate based on current checked session IDs. */
export function resolveWorktreeCleanupStatus(
  s: SessionInfo,
  selectedIds: ReadonlySet<string>,
  usageEntries: readonly WorktreeUsageEntry[] | null,
  loading: boolean,
  allHostSessions: readonly SessionInfo[],
): WorktreeCleanupStatus | null {
  if (!s.worktree) return null;
  const branch = s.worktree.branch.replace(/^yi\//, '');
  if (s.worktree.attached || s.collab) {
    return { kind: 'attached', branch };
  }
  if (loading && !usageEntries) {
    return { kind: 'loading', branch };
  }
  const cwdNorm = normDirPath(s.cwd);
  const entry = usageEntries?.find(
    (e) => normDirPath(e.path) === cwdNorm || (e.boundSessionIds?.includes(s.id) ?? false),
  );
  if (!entry) {
    return { kind: 'unknown', branch };
  }
  let boundIds: string[];
  if (entry.boundSessionIds && entry.boundSessionIds.length > 0) {
    if (allHostSessions.length > 0) {
      const liveIds = new Set(allHostSessions.map((x) => x.id));
      const seen = new Set<string>();
      boundIds = [];
      for (const id of entry.boundSessionIds) {
        if ((liveIds.has(id) || id === s.id) && !seen.has(id)) {
          seen.add(id);
          boundIds.push(id);
        }
      }
      for (const x of allHostSessions) {
        if (!x.parentId && !x.workspaceDir && normDirPath(x.cwd) === cwdNorm && !seen.has(x.id)) {
          seen.add(x.id);
          boundIds.push(x.id);
        }
      }
    } else {
      boundIds = entry.boundSessionIds;
    }
  } else {
    boundIds = allHostSessions
      .filter((x) => !x.parentId && !x.workspaceDir && normDirPath(x.cwd) === cwdNorm)
      .map((x) => x.id);
  }
  const remainingCount = boundIds.filter((id) => !selectedIds.has(id)).length;
  if (remainingCount > 0) {
    return { kind: 'shared-kept', branch, remainingCount };
  }
  if (entry.cleanAndMerged) {
    return { kind: 'will-reclaim', branch, sizeBytes: entry.sizeBytes };
  }
  return { kind: 'unmerged-kept', branch, sizeBytes: entry.sizeBytes };
}

/** Count distinct managed worktrees that will be auto-reclaimed if the current selection is deleted. */
export function summarizeReclaimableWorktrees(
  selectedSessions: readonly SessionInfo[],
  selectedIds: ReadonlySet<string>,
  usageEntries: readonly WorktreeUsageEntry[] | null,
  allHostSessions: readonly SessionInfo[],
): { count: number; bytes: number } {
  if (!usageEntries?.length) return { count: 0, bytes: 0 };
  const seenPaths = new Set<string>();
  let count = 0;
  let bytes = 0;
  for (const s of selectedSessions) {
    if (!s.worktree || s.worktree.attached || s.collab) continue;
    const key = normDirPath(s.cwd);
    if (seenPaths.has(key)) continue;
    const st = resolveWorktreeCleanupStatus(s, selectedIds, usageEntries, false, allHostSessions);
    if (st?.kind === 'will-reclaim') {
      seenPaths.add(key);
      count++;
      bytes += st.sizeBytes;
    }
  }
  return { count, bytes };
}

/** Format compact token or credit usage for a session row; returns null when usage is zero. */
export function formatSessionUsageBadge(s: SessionInfo): { kind: 'tokens' | 'credits'; value: string } | null {
  const tokens = tokensOf(s.usage);
  if (tokens > 0) return { kind: 'tokens', value: fmtTokens(tokens) };
  if (s.usage.credits > 0) {
    const c = s.usage.credits;
    return { kind: 'credits', value: c >= 100 ? String(Math.round(c)) : c.toFixed(1).replace(/\.0$/, '') };
  }
  return null;
}

/**
 * Re-validate checked IDs against the latest host session snapshot right before executing deletion:
 * sessions that were idle/exited when the modal opened but started running mid-flight are auto-skipped.
 */
export function recheckBeforeDelete(
  selectedIds: readonly string[],
  wasBusyAtOpen: ReadonlySet<string>,
  latestHostSessions: readonly SessionInfo[],
): RecheckResult {
  const byId = new Map<string, SessionInfo>();
  for (const s of latestHostSessions) byId.set(s.id, s);

  const toDelete: SessionInfo[] = [];
  const skippedBusyIds: string[] = [];
  const alreadyGoneIds: string[] = [];

  for (const id of selectedIds) {
    const fresh = byId.get(id);
    if (!fresh) {
      alreadyGoneIds.push(id);
      continue;
    }
    if (!wasBusyAtOpen.has(id) && isSessionBusy(fresh)) {
      skippedBusyIds.push(id);
      continue;
    }
    toDelete.push(fresh);
  }
  return { toDelete, skippedBusyIds, alreadyGoneIds };
}

/**
 * Partition target sessions into worktree-safe deletion lanes:
 * - Sessions sharing the same worktree directory stay strictly sequential within one lane so daemon
 *   archive hooks and `worktree_remove` never race across concurrent `session.delete` workers.
 * - Independent sessions / distinct worktrees run in separate lanes.
 * - The currently viewed session is always held out and deleted last after all other lanes settle.
 */
export function planBatchDeleteLanes(
  targets: readonly SessionInfo[],
  activeSessionId?: string | null,
): BatchDeletePlan {
  let activeLast: SessionInfo | null = null;
  const nonActive: SessionInfo[] = [];
  for (const s of targets) {
    if (activeSessionId && s.id === activeSessionId) {
      activeLast = s;
    } else {
      nonActive.push(s);
    }
  }

  const laneMap = new Map<string, SessionInfo[]>();
  for (const s of nonActive) {
    const key = s.worktree ? `wt:${normDirPath(s.cwd)}` : `s:${s.id}`;
    let lane = laneMap.get(key);
    if (!lane) laneMap.set(key, (lane = []));
    lane.push(s);
  }

  return {
    lanes: [...laneMap.values()],
    activeLast,
  };
}

/**
 * Find hidden workspace-scoped shared bottom terminals whose directory is no longer owned by any
 * surviving top-level session after `deletedSessions` are removed.
 */
export function findOrphanedWorkspaceTerminals(
  allHostSessions: readonly SessionInfo[],
  deletedSessions: readonly SessionInfo[],
  cwd: string,
): SessionInfo[] {
  if (deletedSessions.length === 0) return [];
  const deletedIds = new Set(deletedSessions.map((s) => s.id));
  const survivingCwds = new Set(
    allHostSessions
      .filter((s) => isHostSession(s) && s.tool !== 'browser' && !deletedIds.has(s.id))
      .map((s) => normDirPath(s.cwd)),
  );
  const removedCwds = new Set(deletedSessions.map((s) => normDirPath(s.cwd)));
  const targetDir = normDirPath(cwd);
  const projectStillHasSessions = allHostSessions.some(
    (s) =>
      isHostSession(s) &&
      s.tool !== 'browser' &&
      !deletedIds.has(s.id) &&
      normDirPath(sessionProjectDir(s)) === targetDir,
  );
  if (!projectStillHasSessions) {
    removedCwds.add(targetDir);
  }
  return allHostSessions.filter(
    (s) =>
      !!s.workspaceDir &&
      !deletedIds.has(s.id) &&
      removedCwds.has(normDirPath(s.workspaceDir)) &&
      !survivingCwds.has(normDirPath(s.workspaceDir)),
  );
}

/** Execute a planned batch delete with bounded cross-lane concurrency and strict in-lane serialization. */
export async function executeBatchDelete(opts: {
  targets: readonly SessionInfo[];
  activeSessionId?: string | null;
  deleteOne: (s: SessionInfo) => Promise<void>;
  concurrency?: number;
}): Promise<BatchDeleteExecutionResult> {
  const { lanes, activeLast } = planBatchDeleteLanes(opts.targets, opts.activeSessionId);
  const limit = Math.max(1, Math.min(opts.concurrency ?? 4, lanes.length || 1));

  const deletedSessions: SessionInfo[] = [];
  const deletedIds: string[] = [];
  const failedIds: string[] = [];
  let firstError: unknown = null;

  let nextIdx = 0;
  const runWorker = async () => {
    while (nextIdx < lanes.length) {
      const lane = lanes[nextIdx++];
      for (const s of lane) {
        try {
          await opts.deleteOne(s);
          deletedSessions.push(s);
          deletedIds.push(s.id);
        } catch (err) {
          if (firstError === null) firstError = err;
          failedIds.push(s.id);
        }
      }
    }
  };

  if (lanes.length > 0) {
    await Promise.all(Array.from({ length: limit }, () => runWorker()));
  }

  if (activeLast) {
    try {
      await opts.deleteOne(activeLast);
      deletedSessions.push(activeLast);
      deletedIds.push(activeLast.id);
    } catch (err) {
      if (firstError === null) firstError = err;
      failedIds.push(activeLast.id);
    }
  }

  return { deletedSessions, deletedIds, failedIds, firstError };
}

/**
 * Prefer chunked `session.batchDelete` RPCs ordered with non-active sessions first (worktree lanes
 * flattened sequentially) and the active session strictly last. Chunking prevents very large
 * deletions with slow worktree archive hooks from hitting the client RPC timeout. Automatically
 * falls back to worktree-safe `executeBatchDelete` (`session.delete`) on older daemons returning
 * method-not-found.
 */
export async function executeBatchDeleteWithFallback(opts: {
  targets: readonly SessionInfo[];
  activeSessionId?: string | null;
  batchDelete: (orderedIds: string[]) => Promise<SessionBatchDeleteRpcResponse>;
  deleteOne: (s: SessionInfo) => Promise<void>;
  isUnsupported: (err: unknown) => boolean;
  concurrency?: number;
  chunkSize?: number;
}): Promise<BatchDeleteExecutionResult> {
  if (opts.targets.length === 0) {
    return { deletedSessions: [], deletedIds: [], failedIds: [], firstError: null };
  }
  if (opts.targets.length === 1) {
    return executeBatchDelete({
      targets: opts.targets,
      activeSessionId: opts.activeSessionId,
      deleteOne: opts.deleteOne,
      concurrency: 1,
    });
  }

  const plan = planBatchDeleteLanes(opts.targets, opts.activeSessionId);
  const ordered: SessionInfo[] = [
    ...plan.lanes.flat(),
    ...(plan.activeLast ? [plan.activeLast] : []),
  ];
  const size = Math.max(1, Math.floor(opts.chunkSize ?? DEFAULT_BATCH_DELETE_CHUNK_SIZE));
  const chunks: SessionInfo[][] = [];
  for (let i = 0; i < ordered.length; i += size) {
    chunks.push(ordered.slice(i, i + size));
  }

  const deletedSessions: SessionInfo[] = [];
  const deletedIds: string[] = [];
  const failedIds: string[] = [];
  let firstError: unknown = null;

  for (let ci = 0; ci < chunks.length; ci++) {
    const chunk = chunks[ci];
    try {
      const res = await opts.batchDelete(chunk.map((s) => s.id));
      const removedSet = new Set<string>([...(res.deleted ?? []), ...(res.missing ?? [])]);
      const failedSet = new Set<string>((res.failed ?? []).map((f) => f.sessionId));

      for (const s of chunk) {
        if (removedSet.has(s.id)) {
          deletedSessions.push(s);
          deletedIds.push(s.id);
        } else if (failedSet.has(s.id)) {
          failedIds.push(s.id);
        } else {
          // Defensive: any target unaccounted for in the response is treated as failed so it stays selected
          failedIds.push(s.id);
        }
      }
      if (firstError === null && res.failed?.[0]?.error) {
        firstError = res.failed[0].error;
      }
    } catch (err) {
      if (ci === 0 && opts.isUnsupported(err)) {
        return executeBatchDelete({
          targets: opts.targets,
          activeSessionId: opts.activeSessionId,
          deleteOne: opts.deleteOne,
          concurrency: opts.concurrency,
        });
      }
      // If earlier chunks already removed sessions, return a partial result so the UI reconciles
      // deleted rows and retains remaining targets for retry instead of discarding progress.
      if (deletedIds.length > 0 || failedIds.length > 0) {
        if (firstError === null) firstError = err;
        for (let ri = ci; ri < chunks.length; ri++) {
          for (const s of chunks[ri]) failedIds.push(s.id);
        }
        return { deletedSessions, deletedIds, failedIds, firstError };
      }
      throw err;
    }
  }

  return { deletedSessions, deletedIds, failedIds, firstError };
}
