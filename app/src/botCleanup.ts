// Pure, zero-runtime-dependency helpers for classifying ended Bot tasks,
// summarizing actionable cleanup targets, and selecting strongly-typed i18n
// confirmation & toast specs. Mirrors `crates/bots/src/engine/helpers.rs`.

import type { CleanupEndedResult, TaskRow } from './bots.ts';

export type TaskCleanupClass = 'actionable' | 'keptWorktreeOnly' | 'clean';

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

export type CleanupConfirmSpec =
  | { key: 'cleanEndedConfirmSessionsAndWorktrees'; params: { tasks: number; sessions: number; worktrees: number } }
  | { key: 'cleanEndedConfirmSessionsOnly'; params: { tasks: number; sessions: number } }
  | { key: 'cleanEndedConfirmAdoptedOnly'; params: { tasks: number } }
  | { key: 'cleanEndedConfirmWorktreesOnly'; params: { worktrees: number } };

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
  | { kind: 'error'; key: 'cleanEndedDoneWithFailedAndKept'; params: { cleaned: number; failed: number; kept: number } };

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

export function classifyEndedTaskCleanup(task: TaskRow): TaskCleanupClass {
  if (task.state !== 'done' && task.state !== 'failed' && task.state !== 'stopped') {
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

export function selectCleanupEndedToast(res: CleanupEndedResult): CleanupToastSpec {
  const failed = res.failed?.length ?? 0;
  const kept = res.worktreesKept ?? 0;
  const cleaned = res.cleaned ?? 0;
  const sessions = res.sessionsDeleted ?? 0;
  const unbound = res.sessionsUnbound ?? 0;
  const worktrees = res.worktreesRemoved ?? 0;
  const remaining = res.remaining ?? 0;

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
