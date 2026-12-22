// Pure, zero-runtime-dependency helpers for classifying ended Bot tasks,
// summarizing actionable cleanup/deletion targets, tracking ref-counted pending
// session deletes, and selecting strongly-typed i18n confirmation & toast specs.
// Mirrors `crates/bots/src/engine/helpers.rs` and `crates/bots/src/store.rs`.

import type { CleanupEndedResult, DeleteTaskResult, InteractionRow, TaskRow } from './bots.ts';

export type TaskCleanupClass = 'actionable' | 'keptWorktreeOnly' | 'clean';

export const TASK_DELETABLE_STALE_INTERACTION_KINDS = new Set([
  'task_ready',
  'task_decision',
  'upgrade_worktree',
]);

export interface CleanableEndedSummary {
  /** Actionable ended tasks (Class A only — drives zero-ghost-button visibility). */
  cleanableCount: number;
  /** Ended tasks whose sessions are already cleaned and only have a known dirty/unmerged worktree (Class B). */
  keptWorktreeOnlyCount: number;
  /** Actionable tasks with Bot-created session(s) to delete. */
  sessionCount: number;
  /** Pure-adopted actionable tasks (unbound only, never deleted). */
  adoptedSessionCount: number;
  /** Actionable Bot-created worktrees to inspect/remove (excludes adopted user worktrees and Class B). */
  worktreeCount: number;
}

export interface EndedTasksSummary {
  totalEnded: number;
  /** Class A (actionable) + Class C (clean records without blocking pending interaction). Drives zero-ghost-button visibility. */
  deletableCount: number;
  actionableCount: number;
  cleanRecordCount: number;
  keptWorktreeOnlyCount: number;
  pendingBlockedCount: number;
  sessionCount: number;
  adoptedSessionCount: number;
  worktreeCount: number;
}

export type CleanupConfirmSpec =
  | { key: 'cleanEndedConfirmSessionsAndWorktrees'; params: { tasks: number; sessions: number; worktrees: number } }
  | { key: 'cleanEndedConfirmSessionsOnly'; params: { tasks: number; sessions: number } }
  | { key: 'cleanEndedConfirmAdoptedOnly'; params: { tasks: number } }
  | { key: 'cleanEndedConfirmWorktreesOnly'; params: { worktrees: number } };

export type DeleteEndedConfirmSpec =
  | { key: 'deleteEndedConfirmRecordsOnly'; params: { records: number } }
  | { key: 'deleteEndedConfirmSessionsAndWorktrees'; params: { tasks: number; sessions: number; worktrees: number } }
  | { key: 'deleteEndedConfirmSessionsOnly'; params: { tasks: number; sessions: number } }
  | { key: 'deleteEndedConfirmWorktreesOnly'; params: { tasks: number; worktrees: number } }
  | { key: 'deleteEndedConfirmAdoptedOnly'; params: { tasks: number } }
  | { key: 'deleteEndedConfirmAdoptedAndRecords'; params: { tasks: number; adopted: number } }
  | { key: 'deleteEndedConfirmGeneric'; params: { tasks: number } };

export type DeleteTaskConfirmSpec =
  | { key: 'deleteTaskConfirmRecordOnly' }
  | { key: 'deleteTaskConfirmAdopted' }
  | { key: 'deleteTaskConfirmWithWorktree' }
  | { key: 'deleteTaskConfirmWithSession' };

export type DeleteTaskToastSpec =
  | { kind: 'info'; key: 'deleteTaskDone' }
  | { kind: 'info'; key: 'deleteTaskKeptDirty'; params: { path: string } }
  | { kind: 'info'; key: 'deleteTaskKeptUnmerged'; params: { path: string } }
  | { kind: 'error'; key: 'deleteTaskKeptWorktreeError'; params: { path: string } };

export type CleanupToastSpec =
  | { kind: 'info'; key: 'cleanEndedNothing' }
  | { kind: 'info'; key: 'cleanEndedOnlyKeptWorktrees'; params: { kept: number } }
  | { kind: 'info'; key: 'cleanEndedDone'; params: { cleaned: number; sessions: number } }
  | { kind: 'info'; key: 'cleanEndedDoneWithWorktrees'; params: { cleaned: number; sessions: number; worktrees: number } }
  | { kind: 'info'; key: 'cleanEndedDoneWithKept'; params: { cleaned: number; sessions: number; kept: number } }
  | { kind: 'info'; key: 'cleanEndedDoneFull'; params: { cleaned: number; sessions: number; worktrees: number; kept: number } }
  | { kind: 'info'; key: 'cleanEndedDoneMore'; params: { cleaned: number; sessions: number; remaining: number } }
  | { kind: 'info'; key: 'cleanEndedDoneMoreWithKept'; params: { cleaned: number; sessions: number; kept: number; remaining: number } }
  | { kind: 'info'; key: 'cleanEndedDoneUnbound'; params: { cleaned: number; unbound: number } }
  | { kind: 'info'; key: 'cleanEndedDoneWorktreesOnly'; params: { worktrees: number } }
  | { kind: 'error'; key: 'cleanEndedDoneWithFailed'; params: { cleaned: number; failed: number } }
  | { kind: 'error'; key: 'cleanEndedDoneWithFailedAndKept'; params: { cleaned: number; failed: number; kept: number } }
  | { kind: 'error'; key: 'deleteEndedRequiresDaemonUpgrade' }
  | { kind: 'info'; key: 'deleteEndedPartialRequiresUpgrade'; params: { cleaned: number } }
  | { kind: 'info'; key: 'deleteEndedNothing' }
  | { kind: 'info'; key: 'deleteEndedOnlyKeptWorktrees'; params: { kept: number } }
  | { kind: 'info'; key: 'deleteEndedCleanedOnlyKept'; params: { cleaned: number; sessions: number; kept: number } }
  | { kind: 'info'; key: 'deleteEndedCleanedOnlyKeptNoSessions'; params: { cleaned: number; kept: number } }
  | { kind: 'info'; key: 'deleteEndedCleanedOnly'; params: { cleaned: number; sessions: number } }
  | { kind: 'info'; key: 'deleteEndedCleanedOnlyGeneric'; params: { cleaned: number } }
  | { kind: 'info'; key: 'deleteEndedDoneRecordsOnly'; params: { deleted: number } }
  | { kind: 'info'; key: 'deleteEndedDoneWithSessions'; params: { deleted: number; sessions: number } }
  | { kind: 'info'; key: 'deleteEndedDoneWithWorktrees'; params: { deleted: number; sessions: number; worktrees: number } }
  | { kind: 'info'; key: 'deleteEndedDoneWorktreesOnly'; params: { deleted: number; worktrees: number } }
  | { kind: 'info'; key: 'deleteEndedDoneWorktreesAndKept'; params: { deleted: number; worktrees: number; kept: number } }
  | { kind: 'info'; key: 'deleteEndedDoneWithKept'; params: { deleted: number; kept: number } }
  | { kind: 'info'; key: 'deleteEndedDoneWithSessionsAndKept'; params: { deleted: number; sessions: number; kept: number } }
  | { kind: 'info'; key: 'deleteEndedDoneFull'; params: { deleted: number; sessions: number; worktrees: number; kept: number } }
  | { kind: 'info'; key: 'deleteEndedDoneUnbound'; params: { deleted: number; unbound: number } }
  | { kind: 'info'; key: 'deleteEndedDoneMore'; params: { deleted: number; remaining: number } }
  | { kind: 'info'; key: 'deleteEndedDoneMoreWithKept'; params: { deleted: number; kept: number; remaining: number } }
  | { kind: 'info'; key: 'deleteEndedCleanedMore'; params: { cleaned: number; remaining: number } }
  | { kind: 'info'; key: 'deleteEndedCleanedMoreWithKept'; params: { cleaned: number; kept: number; remaining: number } }
  | { kind: 'error'; key: 'deleteEndedDoneWithFailed'; params: { deleted: number; failed: number } }
  | { kind: 'error'; key: 'deleteEndedDoneWithFailedAndKept'; params: { deleted: number; failed: number; kept: number } }
  | { kind: 'error'; key: 'deleteEndedFailedOnly'; params: { failed: number } }
  | { kind: 'error'; key: 'deleteEndedFailedOnlyWithKept'; params: { failed: number; kept: number } };

export interface PendingDeleteTracker {
  has(key: string): boolean;
  mark(keys: readonly string[]): () => void;
  size(): number;
}

/** Reference-counted pending-delete tracker with idempotent release callbacks. */
export function createPendingDeleteTracker(): PendingDeleteTracker {
  const counts = new Map<string, number>();
  return {
    has(key: string): boolean {
      return (counts.get(key) ?? 0) > 0;
    },
    mark(keys: readonly string[]): () => void {
      const unique = Array.from(new Set(keys));
      for (const k of unique) {
        counts.set(k, (counts.get(k) ?? 0) + 1);
      }
      let released = false;
      return () => {
        if (released) return;
        released = true;
        for (const k of unique) {
          const next = (counts.get(k) ?? 0) - 1;
          if (next <= 0) {
            counts.delete(k);
          } else {
            counts.set(k, next);
          }
        }
      };
    },
    size(): number {
      return counts.size;
    },
  };
}

export function isKnownKeptWorktree(wt?: TaskRow['worktree']): boolean {
  return wt?.dirty === true || wt?.unmerged === true;
}

export function adoptedUserSessionId(task: TaskRow): string | null {
  if (task.spec?.adopted !== true) return null;
  if (typeof task.spec.adoptedSessionId === 'string' && task.spec.adoptedSessionId.trim().length > 0) {
    return task.spec.adoptedSessionId;
  }
  const firstPrior = task.spec.priorSessions?.[0]?.sessionId;
  if (typeof firstPrior === 'string' && firstPrior.trim().length > 0) {
    return firstPrior;
  }
  return typeof task.sessionId === 'string' && task.sessionId.trim().length > 0 ? task.sessionId : null;
}

export function hasBotCreatedWorktree(task: TaskRow): boolean {
  const wt = task.worktree;
  if (!wt || typeof wt.path !== 'string' || wt.path.trim().length === 0) return false;
  if (task.spec?.adopted !== true) return true;
  if (wt.botCreated === true) return true;
  return Array.isArray(task.spec?.priorSessions) && task.spec.priorSessions.length > 0;
}

export function hasUncleanedPriorSessions(task: TaskRow): boolean {
  if (task.cleanedAt != null && !task.sessionId) return false;
  const priors = task.spec?.priorSessions;
  if (!Array.isArray(priors) || priors.length === 0) return false;
  return priors.some(
    (p) => typeof p?.sessionId === 'string' && p.sessionId.trim().length > 0 && p.cleaned !== true,
  );
}

export function hasUncleanedAdoptedUserSession(task: TaskRow): boolean {
  if (task.spec?.adopted !== true) return false;
  const adoptedSid = adoptedUserSessionId(task);
  if (!adoptedSid) return false;
  if (task.cleanedAt != null && !task.sessionId) return false;
  if (task.sessionId === adoptedSid) return true;
  const priors = task.spec?.priorSessions;
  if (!Array.isArray(priors)) return false;
  return priors.some((p) => p?.sessionId === adoptedSid && p.cleaned !== true);
}

function hasBotCreatedSession(task: TaskRow): boolean {
  if (task.cleanedAt != null && !task.sessionId) return false;
  const hasSessions = Boolean(task.sessionId) || hasUncleanedPriorSessions(task);
  if (task.spec?.adopted !== true) return hasSessions;
  const adoptedSid = adoptedUserSessionId(task);
  if (task.sessionId && task.sessionId !== adoptedSid) return true;
  return (
    Array.isArray(task.spec?.priorSessions) &&
    task.spec.priorSessions.some(
      (p) =>
        p?.cleaned !== true &&
        typeof p?.sessionId === 'string' &&
        p.sessionId.trim().length > 0 &&
        p.sessionId !== adoptedSid,
    )
  );
}

export function blockingPendingInteractionTaskIds(
  interactions?: readonly InteractionRow[] | null,
): Set<string> {
  const out = new Set<string>();
  if (!interactions) return out;
  for (const inter of interactions) {
    if (
      inter.state === 'pending' &&
      typeof inter.taskId === 'string' &&
      inter.taskId.trim().length > 0 &&
      !TASK_DELETABLE_STALE_INTERACTION_KINDS.has(inter.kind)
    ) {
      out.add(inter.taskId);
    }
  }
  return out;
}

export function isTerminalTaskState(state: TaskRow['state'] | string): boolean {
  return state === 'done' || state === 'failed' || state === 'stopped';
}

export function shouldEagerlyEvictBatchDeletedSessions(
  res: CleanupEndedResult,
  deletableCount: number,
  liveDeletableCount: number,
): boolean {
  return (
    res.deleteRecords === true &&
    res.failed.length === 0 &&
    !res.hasMore &&
    res.worktreesKept === 0 &&
    res.skipped.length === 0 &&
    (res.recordsDeleted ?? 0) > 0 &&
    res.sessionsDeleted > 0 &&
    res.sessionsDeleted >= liveDeletableCount &&
    deletableCount > 0
  );
}

export function shouldEagerlyEvictSingleDeletedSessions(
  res: DeleteTaskResult,
  deletableCount: number,
  liveDeletableCount: number,
): boolean {
  const deletedSessions = res.sessionsDeleted ?? 0;
  return (
    deletedSessions > 0 &&
    deletedSessions >= liveDeletableCount &&
    deletableCount > 0
  );
}

export function collectProtectedActiveSessionIds(allBotTasks: readonly TaskRow[]): Set<string> {
  const out = new Set<string>();
  for (const task of allBotTasks) {
    if (isTerminalTaskState(task.state)) continue;
    if (typeof task.sessionId === 'string' && task.sessionId.trim().length > 0) {
      out.add(task.sessionId);
    }
  }
  return out;
}

export function collectDeletableBotSessionIds(
  tasks: readonly TaskRow[],
  opts?: {
    botMainSessionId?: string | null;
    blockedTaskIds?: ReadonlySet<string> | null;
    protectedSessionIds?: ReadonlySet<string> | null;
  },
): string[] {
  const botMainSid = opts?.botMainSessionId ?? null;
  const blocked = opts?.blockedTaskIds;
  const protectedSids = opts?.protectedSessionIds;
  const out: string[] = [];
  const seen = new Set<string>();

  const pushIfDeletable = (sid: string | null | undefined, adoptedSid: string | null) => {
    if (typeof sid !== 'string' || sid.trim().length === 0) return;
    if (sid === adoptedSid || sid === botMainSid) return;
    if (protectedSids?.has(sid)) return;
    if (seen.has(sid)) return;
    seen.add(sid);
    out.push(sid);
  };

  for (const task of tasks) {
    if (!isTerminalTaskState(task.state)) continue;
    if (blocked?.has(task.id)) continue;
    if (task.cleanedAt != null && !task.sessionId) continue;
    const adoptedSid = adoptedUserSessionId(task);
    pushIfDeletable(task.sessionId, adoptedSid);
    const priors = task.spec?.priorSessions;
    if (Array.isArray(priors)) {
      for (const p of priors) {
        if (p?.cleaned === true) continue;
        pushIfDeletable(p?.sessionId, adoptedSid);
      }
    }
  }
  return out;
}

export function classifyEndedTaskCleanup(task: TaskRow): TaskCleanupClass {
  if (!isTerminalTaskState(task.state)) {
    return 'clean';
  }
  const isAdopted = task.spec?.adopted === true;
  const botWt = hasBotCreatedWorktree(task);
  const botSess = hasBotCreatedSession(task);
  const hasSessions = Boolean(task.sessionId) || hasUncleanedPriorSessions(task);

  if (isAdopted && !botWt && !botSess) {
    return hasSessions || Boolean(task.worktree) ? 'actionable' : 'clean';
  }
  if (hasSessions) return 'actionable';
  if (botWt) {
    return isKnownKeptWorktree(task.worktree) ? 'keptWorktreeOnly' : 'actionable';
  }
  return 'clean';
}

export function summarizeCleanableEnded(ended: readonly TaskRow[]): CleanableEndedSummary {
  let cleanableCount = 0;
  let keptWorktreeOnlyCount = 0;
  let sessionCount = 0;
  let adoptedSessionCount = 0;
  let worktreeCount = 0;

  for (const task of ended) {
    const cls = classifyEndedTaskCleanup(task);
    if (cls === 'clean') continue;
    if (cls === 'keptWorktreeOnly') {
      keptWorktreeOnlyCount += 1;
      continue;
    }
    cleanableCount += 1;
    const isAdopted = task.spec?.adopted === true;
    const botWt = hasBotCreatedWorktree(task);
    const botSess = hasBotCreatedSession(task);
    if (isAdopted && !botWt && !botSess) {
      adoptedSessionCount += 1;
      continue;
    }
    if (botSess) {
      sessionCount += 1;
    }
    if (botWt && !isKnownKeptWorktree(task.worktree)) {
      worktreeCount += 1;
    }
  }

  return {
    cleanableCount,
    keptWorktreeOnlyCount,
    sessionCount,
    adoptedSessionCount,
    worktreeCount,
  };
}

export function summarizeEndedTasks(
  ended: readonly TaskRow[],
  interactions?: readonly InteractionRow[] | null,
): EndedTasksSummary {
  const blockedIds = blockingPendingInteractionTaskIds(interactions);
  let totalEnded = 0;
  let deletableCount = 0;
  let actionableCount = 0;
  let cleanRecordCount = 0;
  let keptWorktreeOnlyCount = 0;
  let pendingBlockedCount = 0;
  let sessionCount = 0;
  let adoptedSessionCount = 0;
  let worktreeCount = 0;

  for (const task of ended) {
    if (!isTerminalTaskState(task.state)) {
      continue;
    }
    totalEnded += 1;
    if (blockedIds.has(task.id)) {
      pendingBlockedCount += 1;
      continue;
    }
    const cls = classifyEndedTaskCleanup(task);
    if (cls === 'keptWorktreeOnly') {
      keptWorktreeOnlyCount += 1;
      continue;
    }
    if (cls === 'clean') {
      cleanRecordCount += 1;
      deletableCount += 1;
      continue;
    }
    actionableCount += 1;
    deletableCount += 1;
    const isAdopted = task.spec?.adopted === true;
    const botWt = hasBotCreatedWorktree(task);
    const botSess = hasBotCreatedSession(task);
    if (hasUncleanedAdoptedUserSession(task) || (isAdopted && !botWt && !botSess)) {
      adoptedSessionCount += 1;
    }
    if (botSess) {
      sessionCount += 1;
    }
    if (botWt && !isKnownKeptWorktree(task.worktree)) {
      worktreeCount += 1;
    }
  }

  return {
    totalEnded,
    deletableCount,
    actionableCount,
    cleanRecordCount,
    keptWorktreeOnlyCount,
    pendingBlockedCount,
    sessionCount,
    adoptedSessionCount,
    worktreeCount,
  };
}

export function selectCleanupConfirmCopy(summary: CleanableEndedSummary): CleanupConfirmSpec {
  if (summary.sessionCount > 0 && summary.worktreeCount > 0) {
    return {
      key: 'cleanEndedConfirmSessionsAndWorktrees',
      params: {
        tasks: summary.cleanableCount,
        sessions: summary.sessionCount,
        worktrees: summary.worktreeCount,
      },
    };
  }
  if (summary.sessionCount > 0) {
    return {
      key: 'cleanEndedConfirmSessionsOnly',
      params: {
        tasks: summary.cleanableCount,
        sessions: summary.sessionCount,
      },
    };
  }
  if (summary.worktreeCount > 0) {
    return {
      key: 'cleanEndedConfirmWorktreesOnly',
      params: {
        worktrees: summary.worktreeCount,
      },
    };
  }
  return {
    key: 'cleanEndedConfirmAdoptedOnly',
    params: {
      tasks: summary.cleanableCount,
    },
  };
}

export function selectDeleteEndedConfirmCopy(summary: EndedTasksSummary): DeleteEndedConfirmSpec {
  if (summary.actionableCount === 0 && summary.cleanRecordCount > 0) {
    return {
      key: 'deleteEndedConfirmRecordsOnly',
      params: { records: summary.cleanRecordCount },
    };
  }
  if (summary.sessionCount > 0 && summary.worktreeCount > 0) {
    return {
      key: 'deleteEndedConfirmSessionsAndWorktrees',
      params: {
        tasks: summary.deletableCount,
        sessions: summary.sessionCount,
        worktrees: summary.worktreeCount,
      },
    };
  }
  if (summary.sessionCount > 0) {
    return {
      key: 'deleteEndedConfirmSessionsOnly',
      params: {
        tasks: summary.deletableCount,
        sessions: summary.sessionCount,
      },
    };
  }
  if (summary.worktreeCount > 0) {
    return {
      key: 'deleteEndedConfirmWorktreesOnly',
      params: {
        tasks: summary.deletableCount,
        worktrees: summary.worktreeCount,
      },
    };
  }
  if (summary.adoptedSessionCount > 0 && summary.adoptedSessionCount === summary.deletableCount) {
    return {
      key: 'deleteEndedConfirmAdoptedOnly',
      params: { tasks: summary.adoptedSessionCount },
    };
  }
  if (summary.adoptedSessionCount > 0) {
    return {
      key: 'deleteEndedConfirmAdoptedAndRecords',
      params: {
        tasks: summary.deletableCount,
        adopted: summary.adoptedSessionCount,
      },
    };
  }
  return {
    key: 'deleteEndedConfirmGeneric',
    params: { tasks: summary.deletableCount },
  };
}

export function selectDeleteTaskConfirmCopy(task: TaskRow): DeleteTaskConfirmSpec {
  const isAdopted = task.spec?.adopted === true;
  const botWt = hasBotCreatedWorktree(task);
  const botSess = hasBotCreatedSession(task);
  const hasSessions = Boolean(task.sessionId) || hasUncleanedPriorSessions(task);
  if (botWt) {
    return { key: 'deleteTaskConfirmWithWorktree' };
  }
  if (isAdopted && !botSess && (hasSessions || Boolean(task.worktree))) {
    return { key: 'deleteTaskConfirmAdopted' };
  }
  if (botSess) {
    return { key: 'deleteTaskConfirmWithSession' };
  }
  if (hasUncleanedAdoptedUserSession(task)) {
    return { key: 'deleteTaskConfirmAdopted' };
  }
  return { key: 'deleteTaskConfirmRecordOnly' };
}

export function selectDeleteTaskToast(
  res: DeleteTaskResult,
  fallbackPath?: string | null,
): DeleteTaskToastSpec {
  const path = res.worktreePath || fallbackPath || '';
  if (res.deleted) {
    return { kind: 'info', key: 'deleteTaskDone' };
  }
  if (res.keptReason === 'dirty') {
    return { kind: 'info', key: 'deleteTaskKeptDirty', params: { path } };
  }
  if (res.keptReason === 'unmerged') {
    return { kind: 'info', key: 'deleteTaskKeptUnmerged', params: { path } };
  }
  return { kind: 'error', key: 'deleteTaskKeptWorktreeError', params: { path } };
}

export function selectCleanupEndedToast(
  res: CleanupEndedResult,
  opts?: { deleteRecordsRequested?: boolean },
): CleanupToastSpec {
  const failed = res.failed?.length ?? 0;
  const kept = res.worktreesKept ?? 0;
  const cleaned = res.cleaned ?? 0;
  const sessions = res.sessionsDeleted ?? 0;
  const unbound = res.sessionsUnbound ?? 0;
  const worktrees = res.worktreesRemoved ?? 0;
  const remaining = res.remaining ?? 0;

  // Detect J-generation daemon that ignores `deleteRecords` (returns `recordsDeleted === undefined`).
  if (opts?.deleteRecordsRequested && typeof res.recordsDeleted !== 'number') {
    return cleaned > 0
      ? { kind: 'info', key: 'deleteEndedPartialRequiresUpgrade', params: { cleaned } }
      : { kind: 'error', key: 'deleteEndedRequiresDaemonUpgrade' };
  }

  if (res.deleteRecords === true) {
    const deleted = res.recordsDeleted ?? 0;

    if (failed > 0) {
      if (deleted > 0) {
        return kept > 0
          ? { kind: 'error', key: 'deleteEndedDoneWithFailedAndKept', params: { deleted, failed, kept } }
          : { kind: 'error', key: 'deleteEndedDoneWithFailed', params: { deleted, failed } };
      }
      return kept > 0
        ? { kind: 'error', key: 'deleteEndedFailedOnlyWithKept', params: { failed, kept } }
        : { kind: 'error', key: 'deleteEndedFailedOnly', params: { failed } };
    }

    if (deleted === 0 && cleaned === 0) {
      return kept > 0
        ? { kind: 'info', key: 'deleteEndedOnlyKeptWorktrees', params: { kept } }
        : { kind: 'info', key: 'deleteEndedNothing' };
    }

    if (res.hasMore && remaining > 0) {
      if (deleted > 0) {
        return kept > 0
          ? { kind: 'info', key: 'deleteEndedDoneMoreWithKept', params: { deleted, kept, remaining } }
          : { kind: 'info', key: 'deleteEndedDoneMore', params: { deleted, remaining } };
      }
      return kept > 0
        ? { kind: 'info', key: 'deleteEndedCleanedMoreWithKept', params: { cleaned, kept, remaining } }
        : { kind: 'info', key: 'deleteEndedCleanedMore', params: { cleaned, remaining } };
    }

    if (deleted === 0) {
      if (kept > 0) {
        return sessions > 0
          ? { kind: 'info', key: 'deleteEndedCleanedOnlyKept', params: { cleaned, sessions, kept } }
          : { kind: 'info', key: 'deleteEndedCleanedOnlyKeptNoSessions', params: { cleaned, kept } };
      }
      return sessions > 0
        ? { kind: 'info', key: 'deleteEndedCleanedOnly', params: { cleaned, sessions } }
        : { kind: 'info', key: 'deleteEndedCleanedOnlyGeneric', params: { cleaned } };
    }

    if (worktrees > 0 && kept > 0) {
      return sessions > 0
        ? { kind: 'info', key: 'deleteEndedDoneFull', params: { deleted, sessions, worktrees, kept } }
        : { kind: 'info', key: 'deleteEndedDoneWorktreesAndKept', params: { deleted, worktrees, kept } };
    }
    if (worktrees > 0) {
      return sessions > 0
        ? { kind: 'info', key: 'deleteEndedDoneWithWorktrees', params: { deleted, sessions, worktrees } }
        : { kind: 'info', key: 'deleteEndedDoneWorktreesOnly', params: { deleted, worktrees } };
    }
    if (kept > 0) {
      return sessions > 0
        ? { kind: 'info', key: 'deleteEndedDoneWithSessionsAndKept', params: { deleted, sessions, kept } }
        : { kind: 'info', key: 'deleteEndedDoneWithKept', params: { deleted, kept } };
    }
    if (sessions > 0) {
      return { kind: 'info', key: 'deleteEndedDoneWithSessions', params: { deleted, sessions } };
    }
    if (unbound > 0) {
      return { kind: 'info', key: 'deleteEndedDoneUnbound', params: { deleted, unbound } };
    }
    return { kind: 'info', key: 'deleteEndedDoneRecordsOnly', params: { deleted } };
  }

  // Legacy Requirement J cleanup-only mode (12 branches preserved)
  if (failed > 0) {
    return kept > 0
      ? { kind: 'error', key: 'cleanEndedDoneWithFailedAndKept', params: { cleaned, failed, kept } }
      : { kind: 'error', key: 'cleanEndedDoneWithFailed', params: { cleaned, failed } };
  }
  if (cleaned === 0 && kept > 0) {
    return { kind: 'info', key: 'cleanEndedOnlyKeptWorktrees', params: { kept } };
  }
  if (cleaned === 0) {
    return { kind: 'info', key: 'cleanEndedNothing' };
  }
  if (res.hasMore && remaining > 0) {
    return kept > 0
      ? { kind: 'info', key: 'cleanEndedDoneMoreWithKept', params: { cleaned, sessions, kept, remaining } }
      : { kind: 'info', key: 'cleanEndedDoneMore', params: { cleaned, sessions, remaining } };
  }
  if (sessions === 0 && unbound > 0) {
    return { kind: 'info', key: 'cleanEndedDoneUnbound', params: { cleaned, unbound } };
  }
  if (sessions === 0 && worktrees > 0) {
    return { kind: 'info', key: 'cleanEndedDoneWorktreesOnly', params: { worktrees } };
  }
  if (worktrees > 0 && kept > 0) {
    return { kind: 'info', key: 'cleanEndedDoneFull', params: { cleaned, sessions, worktrees, kept } };
  }
  if (worktrees > 0) {
    return { kind: 'info', key: 'cleanEndedDoneWithWorktrees', params: { cleaned, sessions, worktrees } };
  }
  if (kept > 0) {
    return { kind: 'info', key: 'cleanEndedDoneWithKept', params: { cleaned, sessions, kept } };
  }
  return { kind: 'info', key: 'cleanEndedDone', params: { cleaned, sessions } };
}
