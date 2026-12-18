// Pure helpers for Bot pending interactions, legacy ready-task fallbacks, attention deduplication,
// and consistent badge/banner counting across Sidebar, BotView, BotBoard, and ChatView.

import type { Attention, BotEntry, InteractionRow, TaskRow } from './bots';
import type { BotInteractionEvent } from './types';

type BotPendingInput = Pick<BotEntry, 'interactions' | 'tasks' | 'attention'>;

/** Pending interactions for a Bot sorted oldest-first. */
export function pendingInteractions(b: Pick<BotEntry, 'interactions'>): InteractionRow[] {
  return [...(b.interactions ?? [])]
    .filter((i) => i.state === 'pending')
    .sort((x, y) => x.createdAt - y.createdAt);
}

/** Whether a blocked task should render a fallback decision card (skipped if already covered by a pending task_decision Interaction). */
export function isQuestionTask(task: TaskRow, coveredTaskIds?: Set<string>): boolean {
  if (coveredTaskIds?.has(task.id)) return false;
  return (
    task.state === 'needsYou' &&
    !task.manual &&
    task.lastReport?.state === 'blocked' &&
    !task.spec.pendingBrief &&
    !task.lastReport?.answered &&
    !!task.lastReport?.question
  );
}

export function questionTasks(b: Pick<BotEntry, 'interactions' | 'tasks'>): TaskRow[] {
  const covered = new Set(
    pendingInteractions(b)
      .filter((i) => i.kind === 'task_decision' && i.taskId)
      .map((i) => i.taskId!),
  );
  return b.tasks.filter((task) => isQuestionTask(task, covered));
}

export function answeredWaitingTasks(b: Pick<BotEntry, 'tasks'>): TaskRow[] {
  return b.tasks.filter((x) => x.state === 'needsYou' && !x.manual && !!x.lastReport?.answered);
}

/** Match legacy pre-`task_ready` daemon attention rows emitted when a task became ready for review. */
export function isLegacyReadyAttention(a: Attention, task: Pick<TaskRow, 'id' | 'title'>): boolean {
  if (a.taskId !== task.id) return false;
  const title = task.title.trim();
  const text = a.text.trim();
  if (!title || !text) return false;
  return (
    text.startsWith(`${title} (ready):`) ||
    text.startsWith(`${title} (ready for review):`) ||
    text === `${title}: ready for your review`
  );
}

/**
 * Legacy ready-for-review tasks from pre-`task_ready` daemons that have an explicit legacy `(ready)`
 * attention row and no pending `task_ready` Interaction. Silent `ready` tasks on new daemons (no
 * pending `task_ready` Interaction and no legacy `(ready)` attention row) are intentionally excluded.
 */
export function fallbackReadyTasks(
  b: Pick<BotEntry, 'interactions' | 'tasks'> & Partial<Pick<BotEntry, 'attention'>>,
): TaskRow[] {
  const attention = b.attention ?? [];
  if (attention.length === 0) return [];
  const covered = new Set(
    pendingInteractions(b)
      .filter((i) => i.kind === 'task_ready' && i.taskId)
      .map((i) => i.taskId!),
  );
  return b.tasks
    .filter(
      (x) =>
        x.state === 'ready' &&
        !covered.has(x.id) &&
        attention.some((a) => isLegacyReadyAttention(a, x)),
    )
    .sort(
      (x, y) =>
        (x.lastReport?.at ?? x.startedAt ?? x.createdAt) -
        (y.lastReport?.at ?? y.startedAt ?? y.createdAt),
    );
}

/** Attention items excluding those already represented by an interactive card or legacy ready fallback. */
export function visibleAttention(b: BotPendingInput): Attention[] {
  const coveredTaskIds = new Set([
    ...questionTasks(b).map((x) => x.id),
    ...answeredWaitingTasks(b).map((x) => x.id),
    ...pendingInteractions(b)
      .filter((i) => i.taskId)
      .map((i) => i.taskId!),
  ]);
  const readyFallbacks = new Map(fallbackReadyTasks(b).map((t) => [t.id, t]));
  return (b.attention ?? []).filter((a) => {
    if (!a.taskId) return true;
    if (coveredTaskIds.has(a.taskId)) return false;
    const fbTask = readyFallbacks.get(a.taskId);
    if (fbTask && isLegacyReadyAttention(a, fbTask)) return false;
    return true;
  });
}

export interface ChatPendingSummary {
  total: number;
  approvals: number;
  reviews: number;
  interactions: InteractionRow[];
  readyFallback: TaskRow[];
}

/** Breakdown of pending items handled inline in Bot chat (approvals + ready-for-review tasks). */
export function chatPendingSummary(
  b: Pick<BotEntry, 'interactions' | 'tasks'> & Partial<Pick<BotEntry, 'attention'>>,
): ChatPendingSummary {
  const interactions = pendingInteractions(b);
  const readyFallback = fallbackReadyTasks(b);
  const readyInteractions = interactions.filter((i) => i.kind === 'task_ready').length;
  const reviews = readyInteractions + readyFallback.length;
  const approvals = interactions.length - readyInteractions;
  return {
    total: interactions.length + readyFallback.length,
    approvals,
    reviews,
    interactions,
    readyFallback,
  };
}

/** Total items requiring the owner's attention (matches BotView chat banner + remaining needs-you card). */
export function needsYouCount(b: BotPendingInput): number {
  return (
    visibleAttention(b).length +
    questionTasks(b).length +
    fallbackReadyTasks(b).length +
    pendingInteractions(b).length
  );
}

export type BoardPendingItem =
  | { kind: 'interaction'; item: InteractionRow }
  | { kind: 'fallback_ready'; task: TaskRow };

export interface BoardPendingSlice {
  shown: BoardPendingItem[];
  overflow: number;
  total: number;
}

/**
 * Prioritize pending action cards for BotBoard overview slots:
 * 1) Time-sensitive approvals (`kind !== 'task_ready'`, oldest-first) so never-expiring ready reviews cannot starve them.
 * 2) Never-expiring `task_ready` interactions (oldest-first).
 * 3) Legacy `fallbackReadyTasks` (older daemons / pre-upgrade ready tasks without a `task_ready` Interaction).
 */
export function prioritizeBoardPending(
  b: Pick<BotEntry, 'interactions' | 'tasks'> & Partial<Pick<BotEntry, 'attention'>>,
  limit = 2,
): BoardPendingSlice {
  const allInter = pendingInteractions(b);
  const timeSensitive = allInter
    .filter((item) => item.kind !== 'task_ready')
    .map((item): BoardPendingItem => ({ kind: 'interaction', item }));
  const readyInter = allInter
    .filter((item) => item.kind === 'task_ready')
    .map((item): BoardPendingItem => ({ kind: 'interaction', item }));
  const legacyReady = fallbackReadyTasks(b).map(
    (task): BoardPendingItem => ({ kind: 'fallback_ready', task }),
  );
  const all = [...timeSensitive, ...readyInter, ...legacyReady];
  const cap = Math.max(0, limit);
  const shown = all.slice(0, cap);
  return { shown, overflow: Math.max(0, all.length - shown.length), total: all.length };
}

/** Convert a legacy `ready` task (without a backend `task_ready` Interaction) into an inline chat card event. */
export function taskReadyRowToEvent(
  botId: string,
  task: TaskRow,
  labels: { defaultSummary: string; markDone: string },
): BotInteractionEvent {
  const meta: Record<string, unknown> = {
    taskTitle: task.title,
    fallbackTaskReady: true,
  };
  if (task.worktree?.branch) meta.branch = task.worktree.branch;
  if (task.worktree) meta.hasWorktree = true;
  const summary =
    task.lastReport?.reviewNote?.trim() ||
    task.lastReport?.summary?.trim() ||
    labels.defaultSummary;
  return {
    kind: 'bot_interaction',
    interactionId: `ready:${task.id}`,
    botId,
    taskId: task.id,
    interactionKind: 'task_ready',
    state: 'pending',
    title: task.title,
    summary,
    details: task.lastReport?.details ?? null,
    draftText: null,
    meta,
    options: [{ id: 'allow_once', label: labels.markDone, style: 'primary' }],
    allowEdit: false,
    allowAlways: false,
    createdAt: task.lastReport?.at ?? task.startedAt ?? task.createdAt,
    expiresAt: null,
    decision: null,
    optionId: null,
    editedText: null,
    comment: null,
    resolvedBy: null,
    result: null,
    resolvedAt: null,
  };
}
