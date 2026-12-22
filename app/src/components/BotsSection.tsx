// Unified sidebar "Bots" section (merging all connected hosts running yi-agentd), unified
// Interaction confirmation cards, and SessionBotBar for Bot & Task sessions.

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getAgentMru, queryAgentCatalog, recordAgentUse, resolveHostAgentCatalog } from '../agentCatalog';
import { getLang, getT, useLang } from '../i18n';
import {
  errorToast,
  goBack,
  handleSessionsRemoved,
  hostAgents,
  markSessionsDeleting,
  navigate,
  replaceView,
  sessionInfo,
  setState,
  toast,
  useStore,
  getState,
} from '../store';
import { permModes } from '../perm';
import { fuzzyScore, lsGet, lsSet } from '../util';
import {
  ACTIVE_TASK,
  BOTS_RECONNECT_EVENT,
  BotSource,
  CONNECTORS_CHANGED_EVENT,
  OPEN_BOT_MEMORY_EVENT,
  OPEN_BOT_SUGGESTIONS_EVENT,
  OPEN_CONNECT_APP_EVENT,
  autoResolveBotAttention,
  botCall,
  botsState,
  findBot,
  normSrc,
  notifyConnectorsChanged,
  refreshBots,
  requestBotMemoryDrawer,
  requestBotSuggestionsDrawer,
  requestConnectApp,
  requestCreateBot,
  requestEditBotAvatar,
  resolveBotAttentionManual,
  useBotList,
  useBots,
  type BotEntry,
  type CleanupEndedResult,
  type ConnectorsOverview,
  type DeleteTaskResult,
  type EventRow,
  type InteractionRow,
  type TaskRow,
} from '../bots';
import { pickNextDefaultBotAvatar, type BotAvatarId } from '../botAvatars';
import { autoResolvableAttentionIds, isDocumentForeground, shouldAutoResolveBotAttention } from '../botAttention';
import {
  blockingPendingInteractionTaskIds,
  collectDeletableBotSessionIds,
  collectProtectedActiveSessionIds,
  hasBotCreatedWorktree,
  hasUncleanedPriorSessions,
  isTerminalTaskState,
  selectCleanupEndedToast,
  selectDeleteEndedConfirmCopy,
  selectDeleteTaskConfirmCopy,
  selectDeleteTaskToast,
  shouldEagerlyEvictBatchDeletedSessions,
  shouldEagerlyEvictSingleDeletedSessions,
  summarizeEndedTasks,
  type CleanupToastSpec,
  type DeleteEndedConfirmSpec,
  type DeleteTaskConfirmSpec,
  type DeleteTaskToastSpec,
} from '../botCleanup';
import { isUnknownMethod } from '../rpcError';
import {
  answeredWaitingTasks,
  chatPendingSummary,
  fallbackReadyTasks,
  isQuestionTask,
  needsYouCount,
  pendingInteractions,
  prioritizeBoardPending,
  questionTasks,
  visibleAttention,
  type BoardPendingItem,
} from '../botPending';
import { AdoptSessionModalHost } from './AdoptSessionModal';
import { BotAvatar } from './BotAvatar';
import { BotAvatarModalHost } from './BotAvatarModal';
import { expiresLabel, interactionIcon, interactionKindLabel } from './BotChatCards';
import { BotMemoryDrawer, type BotMemoryTab } from './BotMemoryDrawer';
import { BotSuggestionsDrawer } from './BotSuggestionsDrawer';
import { openUrl } from './PortsView';
import { fmtTime } from './BotActivity';
import { askConfirm, openMenu, type MenuItem } from './Overlay';
import { showChanges } from './SessionActions';
import { Icon, StatusSpinner, ToolBadge } from './Icon';
import { ConnectorAppIcon, normalizeIconKey } from './ConnectorIcons';
import { ConnectAppModal, TokenRevealModal, type ConnectRevealInfo } from './ConnectAppModal';
import { TodayFunnelDrawer } from './TodayFunnelDrawer';
import { resolveAgentDisplay, resolveSessionBadge, type AgentId, type SessionInfo } from '../types';

const t = getT('bots');

function renderDeleteEndedConfirm(spec: DeleteEndedConfirmSpec): string {
  switch (spec.key) {
    case 'deleteEndedConfirmRecordsOnly':
      return t('deleteEndedConfirmRecordsOnly', spec.params);
    case 'deleteEndedConfirmSessionsAndWorktrees':
      return t('deleteEndedConfirmSessionsAndWorktrees', spec.params);
    case 'deleteEndedConfirmSessionsOnly':
      return t('deleteEndedConfirmSessionsOnly', spec.params);
    case 'deleteEndedConfirmWorktreesOnly':
      return t('deleteEndedConfirmWorktreesOnly', spec.params);
    case 'deleteEndedConfirmAdoptedOnly':
      return t('deleteEndedConfirmAdoptedOnly', spec.params);
    case 'deleteEndedConfirmAdoptedAndRecords':
      return t('deleteEndedConfirmAdoptedAndRecords', spec.params);
    case 'deleteEndedConfirmGeneric':
      return t('deleteEndedConfirmGeneric', spec.params);
    default: {
      const _never: never = spec;
      return String(_never);
    }
  }
}

function renderDeleteTaskConfirm(spec: DeleteTaskConfirmSpec): string {
  switch (spec.key) {
    case 'deleteTaskConfirmRecordOnly':
      return t('deleteTaskConfirmRecordOnly');
    case 'deleteTaskConfirmAdopted':
      return t('deleteTaskConfirmAdopted');
    case 'deleteTaskConfirmWithWorktree':
      return t('deleteTaskConfirmWithWorktree');
    case 'deleteTaskConfirmWithSession':
      return t('deleteTaskConfirmWithSession');
    default: {
      const _never: never = spec;
      return String(_never);
    }
  }
}

function renderDeleteTaskToast(spec: DeleteTaskToastSpec): string {
  switch (spec.key) {
    case 'deleteTaskDone':
      return t('deleteTaskDone');
    case 'deleteTaskKeptDirty':
      return t('deleteTaskKeptDirty', spec.params);
    case 'deleteTaskKeptUnmerged':
      return t('deleteTaskKeptUnmerged', spec.params);
    case 'deleteTaskKeptWorktreeError':
      return t('deleteTaskKeptWorktreeError', spec.params);
    default: {
      const _never: never = spec;
      return String(_never);
    }
  }
}

function renderCleanupToast(spec: CleanupToastSpec): string {
  switch (spec.key) {
    case 'cleanEndedNothing':
      return t('cleanEndedNothing');
    case 'cleanEndedOnlyKeptWorktrees':
      return t('cleanEndedOnlyKeptWorktrees', spec.params);
    case 'cleanEndedDone':
      return t('cleanEndedDone', spec.params);
    case 'cleanEndedDoneWithWorktrees':
      return t('cleanEndedDoneWithWorktrees', spec.params);
    case 'cleanEndedDoneWithKept':
      return t('cleanEndedDoneWithKept', spec.params);
    case 'cleanEndedDoneFull':
      return t('cleanEndedDoneFull', spec.params);
    case 'cleanEndedDoneMore':
      return t('cleanEndedDoneMore', spec.params);
    case 'cleanEndedDoneMoreWithKept':
      return t('cleanEndedDoneMoreWithKept', spec.params);
    case 'cleanEndedDoneUnbound':
      return t('cleanEndedDoneUnbound', spec.params);
    case 'cleanEndedDoneWorktreesOnly':
      return t('cleanEndedDoneWorktreesOnly', spec.params);
    case 'cleanEndedDoneWithFailed':
      return t('cleanEndedDoneWithFailed', spec.params);
    case 'cleanEndedDoneWithFailedAndKept':
      return t('cleanEndedDoneWithFailedAndKept', spec.params);
    case 'deleteEndedRequiresDaemonUpgrade':
      return t('deleteEndedRequiresDaemonUpgrade');
    case 'deleteEndedPartialRequiresUpgrade':
      return t('deleteEndedPartialRequiresUpgrade', spec.params);
    case 'deleteEndedNothing':
      return t('deleteEndedNothing');
    case 'deleteEndedOnlyKeptWorktrees':
      return t('deleteEndedOnlyKeptWorktrees', spec.params);
    case 'deleteEndedCleanedOnlyKept':
      return t('deleteEndedCleanedOnlyKept', spec.params);
    case 'deleteEndedCleanedOnlyKeptNoSessions':
      return t('deleteEndedCleanedOnlyKeptNoSessions', spec.params);
    case 'deleteEndedCleanedOnly':
      return t('deleteEndedCleanedOnly', spec.params);
    case 'deleteEndedCleanedOnlyGeneric':
      return t('deleteEndedCleanedOnlyGeneric', spec.params);
    case 'deleteEndedDoneRecordsOnly':
      return t('deleteEndedDoneRecordsOnly', spec.params);
    case 'deleteEndedDoneWithSessions':
      return t('deleteEndedDoneWithSessions', spec.params);
    case 'deleteEndedDoneWithWorktrees':
      return t('deleteEndedDoneWithWorktrees', spec.params);
    case 'deleteEndedDoneWorktreesOnly':
      return t('deleteEndedDoneWorktreesOnly', spec.params);
    case 'deleteEndedDoneWorktreesAndKept':
      return t('deleteEndedDoneWorktreesAndKept', spec.params);
    case 'deleteEndedDoneWithKept':
      return t('deleteEndedDoneWithKept', spec.params);
    case 'deleteEndedDoneWithSessionsAndKept':
      return t('deleteEndedDoneWithSessionsAndKept', spec.params);
    case 'deleteEndedDoneFull':
      return t('deleteEndedDoneFull', spec.params);
    case 'deleteEndedDoneUnbound':
      return t('deleteEndedDoneUnbound', spec.params);
    case 'deleteEndedDoneMore':
      return t('deleteEndedDoneMore', spec.params);
    case 'deleteEndedDoneMoreWithKept':
      return t('deleteEndedDoneMoreWithKept', spec.params);
    case 'deleteEndedCleanedMore':
      return t('deleteEndedCleanedMore', spec.params);
    case 'deleteEndedCleanedMoreWithKept':
      return t('deleteEndedCleanedMoreWithKept', spec.params);
    case 'deleteEndedDoneWithFailed':
      return t('deleteEndedDoneWithFailed', spec.params);
    case 'deleteEndedDoneWithFailedAndKept':
      return t('deleteEndedDoneWithFailedAndKept', spec.params);
    case 'deleteEndedFailedOnly':
      return t('deleteEndedFailedOnly', spec.params);
    case 'deleteEndedFailedOnlyWithKept':
      return t('deleteEndedFailedOnlyWithKept', spec.params);
    default: {
      const _never: never = spec;
      return String(_never);
    }
  }
}

export {
  answeredWaitingTasks,
  chatPendingSummary,
  fallbackReadyTasks,
  isQuestionTask,
  needsYouCount,
  pendingInteractions,
  prioritizeBoardPending,
  questionTasks,
  visibleAttention,
  type BoardPendingItem,
};

export function botDot(b: BotEntry) {
  if (needsYouCount(b) > 0) return 'attn';
  switch (b.state) {
    case 'running':
    case 'starting':
    case 'compacting':
      return 'busy';
    case 'error':
      return 'err';
    default:
      return null;
  }
}

export function taskDot(state: string) {
  switch (state) {
    case 'needsYou':
      return 'attn';
    case 'working':
    case 'reviewing':
      return 'busy';
    case 'failed':
      return 'err';
    case 'ready':
      return 'ok';
    default:
      return null;
  }
}

export function taskStateLabel(state: string) {
  switch (state) {
    case 'queued':
      return t('stateQueued');
    case 'working':
      return t('stateWorking');
    case 'needsYou':
      return t('stateNeedsYou');
    case 'reviewing':
      return t('stateReviewing');
    case 'ready':
      return t('stateReady');
    case 'failed':
      return t('stateFailed');
    case 'done':
      return t('stateDone');
    default:
      return t('stateStopped');
  }
}

export function botStateLabel(state: string) {
  switch (state) {
    case 'disabled':
      return t('botDisabled');
    case 'starting':
      return t('botStarting');
    case 'running':
      return t('botRunning');
    case 'compacting':
      return t('botCompacting');
    case 'error':
      return t('botError');
    default:
      return t('botIdle');
  }
}

const run = (p: Promise<unknown>) => p.catch(errorToast);

export function localHost(src: string, _host?: string) {
  return normSrc(src);
}

export function openOn(src: string, _host: string, sessionId: string) {
  navigate({ kind: 'session', hostId: normSrc(src), sessionId });
}

export function leaveBotPages(b: Pick<BotEntry, 'config'> & Partial<Pick<BotEntry, 'session' | 'tasks'>>) {
  const s = getState();
  const v = s.view;
  const sessions = new Set([b.session?.sessionId, ...(b.tasks ?? []).map((x) => x.sessionId)].filter(Boolean));
  const curBotId =
    'sessionId' in v && 'hostId' in v ? s.sessions[v.hostId]?.find((x) => x.id === v.sessionId)?.bot?.botId : undefined;
  if (('botId' in v && v.botId === b.config.id) || ('sessionId' in v && (sessions.has(v.sessionId) || curBotId === b.config.id))) {
    navigate({ kind: 'home' });
  }
}

export async function deleteBotWithConfirm(
  b: Pick<BotEntry, 'config'> & Partial<Pick<BotEntry, 'session' | 'tasks'>>,
  src = 'local',
) {
  if (!(await askConfirm({ title: t('deleteBotTitle', { name: b.config.name }), message: t('deleteBotMessage'), danger: true })))
    return;
  try {
    const r = await botCall<{ keptWorktrees?: string[] } | null>('bots.delete', { id: b.config.id, sessions: true }, src);
    if (r?.keptWorktrees?.length) {
      toast(t('deleteBotKeptWorktrees', { n: r.keptWorktrees.length, paths: r.keptWorktrees.join(', ') }));
    }
    leaveBotPages(b);
  } catch (e) {
    errorToast(e);
  }
}

export function botMenu(b: BotEntry, src = 'local'): (MenuItem | '-')[] {
  const id = b.config.id;
  const hostId = normSrc(src);
  return [
    {
      label: t('openBotSession'),
      icon: 'chat',
      disabled: !b.session,
      run: () => b.session && openOn(hostId, b.session.host, b.session.sessionId),
    },
    { label: t('changeAvatar'), icon: 'image', run: () => requestEditBotAvatar(hostId, id) },
    { label: t('connectAppBtn'), icon: 'plug', run: () => requestConnectApp(hostId, id) },
    { label: t('botMemMenuBtn'), icon: 'book', run: () => requestBotMemoryDrawer(hostId, id) },
    { label: t('lookAroundMenuBtn'), icon: 'eye', run: () => requestBotSuggestionsDrawer(hostId, id) },
    { label: t('botDetails'), icon: 'settings', run: () => navigate({ kind: 'bot', botId: id, src: hostId }) },
    { label: t('plugins'), icon: 'layers', run: () => navigate({ kind: 'connectors', src: hostId }) },
    { label: t('eventLog'), icon: 'history', run: () => navigate({ kind: 'botEvents', botId: id, src: hostId }) },
    '-',
    b.config.enabled
      ? { label: t('disable'), icon: 'pause', run: () => run(botCall('bots.setEnabled', { id, enabled: false }, hostId)) }
      : { label: t('enable'), icon: 'play', run: () => run(botCall('bots.setEnabled', { id, enabled: true }, hostId)) },
    { label: t('restartSession'), icon: 'refresh', disabled: !b.config.enabled, run: () => run(botCall('bots.restart', { id }, hostId)) },
    ...(b.attention.length > 0
      ? [{ label: t('clearAttention'), icon: 'check', run: () => run(resolveBotAttentionManual(hostId, id, { botId: id })) }]
      : []),
    '-',
    {
      label: t('deleteBot'),
      icon: 'trash',
      danger: true,
      run: () => deleteBotWithConfirm(b, hostId),
    },
  ];
}

export function taskMenu(task: TaskRow, src = 'local'): (MenuItem | '-')[] {
  const id = task.id;
  const hostId = normSrc(src);
  const active = ACTIVE_TASK.includes(task.state);
  const isTerminal = isTerminalTaskState(task.state);
  const canRemoveWt = hasBotCreatedWorktree(task) && !active;
  return [
    ...(active
      ? [
          ...(task.state === 'needsYou' && !task.manual && task.lastReport?.state === 'blocked'
            ? [{ label: t('continueTask'), icon: 'play', run: () => run(botCall('tasks.continue', { id }, hostId)) }]
            : []),
          task.manual
            ? { label: t('handBack'), icon: 'bot', run: () => run(botCall('tasks.handBack', { id }, hostId)) }
            : { label: t('takeOver'), icon: 'edit', run: () => run(botCall('tasks.manual', { id }, hostId)) },
          { label: t('markDone'), icon: 'check', run: () => run(botCall('tasks.markDone', { id }, hostId)) },
          { label: t('stopTask'), icon: 'stop', run: () => run(botCall('tasks.stop', { id }, hostId)) },
        ]
      : [
          { label: t('markDone'), icon: 'check', disabled: task.state === 'done', run: () => run(botCall('tasks.markDone', { id }, hostId)) },
          { label: t('retryTask'), icon: 'refresh', run: () => run(botCall('tasks.retry', { id }, hostId)) },
          ...(isTerminal && (task.sessionId || task.worktree || hasUncleanedPriorSessions(task))
            ? [
                {
                  label: t('cleanTask'),
                  icon: 'trash',
                  run: async () => {
                    if (!(await askConfirm({ title: t('cleanTaskTitle', { title: task.title }), message: t('cleanTaskMessage') }))) return;
                    try {
                      const r = await botCall<{
                        worktreeRemoved?: boolean;
                        worktreeKeptReason?: 'dirty' | 'unmerged' | 'error' | null;
                      }>('tasks.cleanup', { id }, hostId);
                      const wtPath = task.worktree?.path;
                      if (r.worktreeKeptReason === 'unmerged' && wtPath) {
                        toast(t('cleanTaskKeptUnmerged', { path: wtPath }));
                      } else if (r.worktreeKeptReason === 'dirty' && wtPath) {
                        toast(t('cleanTaskKept', { path: wtPath }));
                      } else if (r.worktreeKeptReason === 'error' && wtPath) {
                        toast(t('cleanTaskWorktreeError', { path: wtPath }), 'error');
                      } else if (r.worktreeKeptReason === undefined && !r.worktreeRemoved && wtPath) {
                        toast(t('cleanTaskKept', { path: wtPath }));
                      }
                    } catch (e) {
                      errorToast(e);
                    }
                  },
                },
              ]
            : []),
        ]),
    ...(isTerminal || canRemoveWt
      ? [
          '-' as const,
          ...(isTerminal
            ? [
                {
                  label: t('deleteTask'),
                  icon: 'trash',
                  danger: true,
                  run: async () => {
                    const confirmSpec = selectDeleteTaskConfirmCopy(task);
                    if (
                      !(await askConfirm({
                        title: t('deleteTaskTitle', { title: task.title }),
                        message: renderDeleteTaskConfirm(confirmSpec),
                        okText: t('deleteTaskConfirmBtn'),
                        danger: true,
                      }))
                    )
                      return;
                    const parentBot = findBot(task.botId, hostId);
                    const latestTask = parentBot?.tasks.find((x) => x.id === id) ?? task;
                    const deletableSids = collectDeletableBotSessionIds([latestTask], {
                      botMainSessionId: parentBot?.session?.sessionId,
                      blockedTaskIds: blockingPendingInteractionTaskIds(parentBot?.interactions),
                      protectedSessionIds: parentBot
                        ? collectProtectedActiveSessionIds(parentBot.tasks)
                        : undefined,
                    });
                    const liveDeletableCount = deletableSids.filter((sid) =>
                      Boolean(sessionInfo(hostId, sid)),
                    ).length;
                    const unmark = markSessionsDeleting(hostId, deletableSids);
                    try {
                      const res = await botCall<DeleteTaskResult>('tasks.delete', { id }, hostId);
                      if (
                        shouldEagerlyEvictSingleDeletedSessions(
                          res,
                          deletableSids.length,
                          liveDeletableCount,
                        )
                      ) {
                        handleSessionsRemoved(hostId, deletableSids);
                      }
                      const toastSpec = selectDeleteTaskToast(
                        res,
                        latestTask.worktree?.path ?? latestTask.cwd,
                      );
                      toast(renderDeleteTaskToast(toastSpec), toastSpec.kind);
                    } catch (e) {
                      if (isUnknownMethod(e)) {
                        toast(t('deleteTaskRequiresDaemonUpgrade'), 'error');
                      } else {
                        errorToast(e);
                      }
                    } finally {
                      unmark();
                    }
                  },
                },
              ]
            : []),
          ...(canRemoveWt
            ? [
                {
                  label: t('removeWorktree'),
                  icon: 'trash',
                  danger: true,
                  run: async () => {
                    const w = task.worktree!;
                    if (
                      !(await askConfirm({
                        title: t('removeWorktreeTitle'),
                        message: t('removeWorktreeMessage', { path: w.path ?? task.cwd, branch: w.branch }),
                        danger: true,
                      }))
                    )
                      return;
                    run(botCall('tasks.removeWorktree', { id }, hostId));
                  },
                },
              ]
            : []),
        ]
      : []),
  ];
}

const taskMode = (task: TaskRow): 'worktree' | 'repo' | 'scratch' => {
  const m = task.spec.mode;
  if (m === 'worktree' || m === 'repo' || m === 'scratch') return m;
  if (task.worktree) return 'worktree';
  if (task.workspace) return 'repo';
  return 'scratch';
};

function TaskLine({ task, active, src }: { task: TaskRow; active: boolean; src: string }) {
  const dot = taskDot(task.state);
  const mode = taskMode(task);
  const hostHello = useStore((s) => s.hosts.find((h) => h.config.id === src)?.status.hello);
  const liveSession = useStore((s) =>
    task.sessionId ? s.sessions[src]?.find((x) => x.id === task.sessionId) : undefined,
  );
  const badge = liveSession
    ? resolveSessionBadge(liveSession, hostHello?.agents, hostHello?.acpAgents)
    : (() => {
        const id = String(task.spec.tool ?? 'claude');
        const d = resolveAgentDisplay(id, hostHello?.agents, hostHello?.acpAgents);
        return { tool: id, label: d.label, color: d.color };
      })();
  const open = () => task.sessionId && openOn(src, task.host, task.sessionId);
  const wtHint = task.worktree?.dirty
    ? `\n${t('worktreeKeptDirtyHint')}`
    : task.worktree?.unmerged
      ? `\n${t('worktreeKeptUnmergedHint')}`
      : '';
  return (
    <div className={`session-row-wrap ${active ? 'active' : ''}`}>
      <button
        className={`session-row bot-task-row ${active ? 'active' : ''} ${ACTIVE_TASK.includes(task.state) ? '' : 's-off'}`}
        onClick={open}
        onContextMenu={(e) => openMenu(e, taskMenu(task, src))}
        title={`${task.title}\n${task.cwd}${mode !== 'worktree' ? ` (${t(mode === 'repo' ? 'modeRepo' : 'modeScratch')})` : ''}\n${taskStateLabel(task.state)}${wtHint}${task.lastReport?.summary ? `\n${task.lastReport.summary}` : ''}`}
      >
        <span className="row-badge">
          <ToolBadge tool={badge.tool} size={16} label={badge.label} color={badge.color} />
        </span>
        <span className="session-title">{task.title}</span>
        <span className="row-end">
          {dot === 'busy' ? <StatusSpinner size={13} /> : dot ? <span className={`sdot sdot-${dot}`} /> : <span className="row-time">{taskStateLabel(task.state)}</span>}
        </span>
      </button>
      <div className="row-actions">
        <button
          className="row-act"
          title={t('more')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.left, clientY: r.bottom + 2 }, taskMenu(task, src));
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
    </div>
  );
}

function BotBlock({ b, src, hostLabel, filter }: { b: BotEntry; src: string; hostLabel?: string; filter: string }) {
  useLang();
  const view = useStore((s) => s.view);
  const hostId = normSrc(src);
  const id = b.config.id;
  const collapseKey = hostId === 'local' ? `collapse-bot-${id}` : `collapse-bot-${hostId}-${id}`;
  const [showEnded, setShowEnded] = useState(false);
  const [collapsed, setCollapsed] = useState<boolean>(() => lsGet(collapseKey, false));
  const [cleaning, setCleaning] = useState(false);
  const cleaningRef = useRef(false);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const toggle = () => {
    lsSet(collapseKey, !collapsed);
    setCollapsed(!collapsed);
  };
  const q = filter.trim();
  const botMatched =
    !q || fuzzyScore(b.config.name, q) >= 0 || (hostLabel ? fuzzyScore(hostLabel, q) >= 0 : false);
  const matchedTasks = q ? b.tasks.filter((x) => fuzzyScore(`${x.title} ${x.cwd}`, q) >= 0) : b.tasks;
  const dot = botDot(b);
  const isActive = (sid?: string | null) => view.kind === 'session' && view.hostId === hostId && view.sessionId === sid;
  const botActive =
    (b.session && isActive(b.session.sessionId)) || (view.kind === 'bot' && view.botId === id && normSrc(view.src) === hostId);
  const live = useMemo(
    () => b.tasks.filter((x) => ACTIVE_TASK.includes(x.state) || x.state === 'ready' || x.state === 'failed'),
    [b.tasks],
  );
  const ended = useMemo(() => {
    const liveSet = new Set(live);
    return b.tasks.filter((x) => !liveSet.has(x));
  }, [b.tasks, live]);
  const endedSummary = useMemo(
    () => summarizeEndedTasks(ended, b.interactions),
    [ended, b.interactions],
  );
  const shownTasks = q ? (botMatched && matchedTasks.length === 0 ? live : matchedTasks) : live;
  const open = () => (b.session ? openOn(hostId, b.session.host, b.session.sessionId) : navigate({ kind: 'bot', botId: id, src: hostId }));

  const handleCleanupEnded = async () => {
    if (cleaningRef.current || endedSummary.deletableCount === 0) return;
    cleaningRef.current = true;
    try {
      const recordsOnly = endedSummary.actionableCount === 0 && endedSummary.cleanRecordCount > 0;
      const confirmSpec = selectDeleteEndedConfirmCopy(endedSummary);
      const ok = await askConfirm({
        title: recordsOnly
          ? t('deleteEndedRecordsOnlyTitle', { name: b.config.name })
          : t('deleteEndedTitle', { name: b.config.name }),
        message: renderDeleteEndedConfirm(confirmSpec),
        okText: recordsOnly ? t('deleteTaskConfirmBtn') : t('deleteEndedConfirmBtn'),
        danger: true,
      });
      if (!ok) return;
      if (mountedRef.current) setCleaning(true);
      const latestBot = findBot(id, hostId);
      const latestEnded = latestBot
        ? latestBot.tasks.filter((x) => x.state === 'done' || x.state === 'stopped')
        : ended;
      const latestSource = latestBot ?? b;
      const deletableSids = collectDeletableBotSessionIds(latestEnded, {
        botMainSessionId: latestSource.session?.sessionId,
        blockedTaskIds: blockingPendingInteractionTaskIds(latestSource.interactions),
        protectedSessionIds: collectProtectedActiveSessionIds(latestSource.tasks),
      });
      const liveDeletableCount = deletableSids.filter((sid) =>
        Boolean(sessionInfo(hostId, sid)),
      ).length;
      const unmark = markSessionsDeleting(hostId, deletableSids);
      try {
        const res = await botCall<CleanupEndedResult>(
          'tasks.cleanupEnded',
          { botId: id, includeFailed: false, deleteRecords: true },
          hostId,
        );
        if (
          shouldEagerlyEvictBatchDeletedSessions(res, deletableSids.length, liveDeletableCount)
        ) {
          handleSessionsRemoved(hostId, deletableSids);
        }
        const toastSpec = selectCleanupEndedToast(res, { deleteRecordsRequested: true });
        toast(renderCleanupToast(toastSpec), toastSpec.kind);
        if ((res.recordsDeleted ?? 0) === 0 && res.cleaned === 0) {
          void refreshBots(hostId);
        }
      } finally {
        unmark();
      }
    } catch (e) {
      if (isUnknownMethod(e)) {
        toast(t('deleteEndedRequiresDaemonUpgrade'), 'error');
      } else {
        errorToast(e);
      }
    } finally {
      cleaningRef.current = false;
      if (mountedRef.current) setCleaning(false);
    }
  };

  return (
    <div className="bot-block">
      <div className={`session-row-wrap ${botActive ? 'active' : ''}`}>
        <button
          className={`session-row bot-row ${botActive ? 'active' : ''} ${b.config.enabled ? '' : 's-off'}`}
          onClick={open}
          onContextMenu={(e) => openMenu(e, botMenu(b, hostId))}
          title={`${b.config.name}${hostLabel ? ` · ${hostLabel}` : ''}\n${botStateLabel(b.state)}${b.error ? `\n${b.error}` : ''}`}
        >
          <span
            className={`chev bot-chev ${collapsed && !q ? '' : 'open'}`}
            onClick={(e) => {
              e.stopPropagation();
              toggle();
            }}
          >
            <Icon name="chevron" size={11} />
          </span>
          <span className="row-badge">
            <BotAvatar avatar={b.config.avatar} botId={b.config.id} name={b.config.name} size={18} />
          </span>
          <span className="session-title">
            {b.config.name}
            {hostLabel && <span className="row-dir"> · {hostLabel}</span>}
          </span>
          {b.config.dryRun && <span className="pill">{t('dryRunBadge')}</span>}
          {needsYouCount(b) > 0 && <span className="pill pill-attn">{needsYouCount(b)}</span>}
          {collapsed && !q && live.length > 0 && <span className="project-count">{live.length}</span>}
          <span className="row-end">{dot === 'busy' ? <StatusSpinner size={13} /> : dot && <span className={`sdot sdot-${dot}`} />}</span>
        </button>
        <div className="row-actions">
          <button className="row-act" title={t('editBot')} onClick={() => navigate({ kind: 'bot', botId: id, src: hostId })}>
            <Icon name="settings" size={13} />
          </button>
          <button
            className="row-act"
            title={t('more')}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              openMenu({ clientX: r.left, clientY: r.bottom + 2 }, botMenu(b, hostId));
            }}
          >
            <Icon name="more" size={14} />
          </button>
        </div>
      </div>
      {(!collapsed || !!q) && (
        <div className="bot-tasks">
          {shownTasks.map((x) => (
            <TaskLine key={x.id} task={x} active={isActive(x.sessionId)} src={hostId} />
          ))}
          {!q && ended.length > 0 && (
            <div className="bot-ended-row">
              <button
                type="button"
                className="old-toggle bot-ended-toggle"
                aria-expanded={showEnded}
                onClick={() => setShowEnded(!showEnded)}
              >
                <span className={`chev ${showEnded ? 'open' : ''}`}>
                  <Icon name="chevron" size={12} />
                </span>
                <span className="truncate">
                  {showEnded ? t('hideEnded') : t('showEnded', { n: ended.length })}
                </span>
              </button>
              {endedSummary.deletableCount > 0 && (
                <button
                  type="button"
                  className={`bot-ended-clean-btn${cleaning ? ' is-busy' : ''}`}
                  disabled={cleaning}
                  title={cleaning ? t('deleteEndedRunning') : t('deleteEndedTooltip', { n: endedSummary.deletableCount })}
                  aria-label={t('deleteEndedTooltip', { n: endedSummary.deletableCount })}
                  onClick={(e) => {
                    e.stopPropagation();
                    void handleCleanupEnded();
                  }}
                >
                  {cleaning ? <StatusSpinner size={12} /> : <Icon name="trash" size={13} />}
                </button>
              )}
            </div>
          )}
          {!q && showEnded && ended.map((x) => <TaskLine key={x.id} task={x} active={isActive(x.sessionId)} src={hostId} />)}
        </div>
      )}
    </div>
  );
}

async function sourceMenu(el: HTMLElement, task: TaskRow, src: string) {
  const r = el.getBoundingClientRect();
  try {
    const res = await botCall<{ events: EventRow[] }>('tasks.events', { id: task.id }, src);
    const list = res.events ?? [];
    const cut = (x: string) => (x.length > 80 ? x.slice(0, 80) + '…' : x);
    openMenu(
      { clientX: r.left, clientY: r.bottom + 2 },
      list.map((e) => ({
        label: cut(`${e.senderName || e.sender}: ${e.text.replace(/\s+/g, ' ')}`),
        icon: e.url ? 'external' : 'chat',
        disabled: !e.url,
        run: () => e.url && openUrl(e.url),
      })),
    );
  } catch (e) {
    errorToast(e);
  }
}

/** Instant Bot chat shell rendered on frame 0 while `bots.create` initializes the session, then seamlessly replaced by `SessionView`. */
export function BotCreatingView({
  hostId,
  name,
  tool,
  avatar,
}: {
  hostId?: string;
  name: string;
  tool: AgentId;
  avatar?: string;
}) {
  useLang();
  const toolLabel = resolveAgentDisplay(tool, hostId ? hostAgents(hostId) : undefined).label;
  return (
    <div className="session-split">
      <div className="session-view">
        <header className="session-head">
          <button
            className="icon-btn show-mobile session-nav-btn"
            onClick={() => setState({ sidebarOpen: true })}
            aria-label={t('bots')}
          >
            <Icon name="menu" />
          </button>
          <BotAvatar avatar={avatar} name={name} size={28} />
          <div className="session-meta">
            <div className="session-title-row">
              <div className="session-name truncate">{name}</div>
              <span className="status-chip st-starting">{t('botStarting')}</span>
            </div>
            <div className="muted small truncate">{toolLabel}</div>
          </div>
        </header>
        <div className="bot-chat-strip">
          <div className="bot-strip-left">
            <span className="bot-strip-link bot-strip-add">
              <Icon name="plus" size={11} />
              <span>{t('connectAppBtn')}</span>
            </span>
          </div>
          <div className="bot-strip-right">
            <span className="bot-strip-link">
              <span>{t('funnelChipEmpty')}</span>
            </span>
          </div>
        </div>
        <div className="session-body-split">
          <div className="session-chat-col">
            <div className="chat modern">
              <div className="chat-inner">
                <div className="empty bot-greeting-wait">
                  <span className="spinner mini" />
                  <span>{t('botOnboardingWaiting')}</span>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

let creatingBot = false;

/** Create a new Bot immediately: jump straight into the Bot chat shell on frame 0 and let AI speak first. */
export async function newBot(
  src = 'local',
  pickedTool?: AgentId,
  opts?: {
    name?: string;
    avatar?: BotAvatarId;
    model?: string;
    effort?: string;
    strictHost?: boolean;
    onStarted?: () => void;
  },
): Promise<boolean> {
  if (creatingBot) return false;
  const hostId = normSrc(src);
  const hosts = getState().hosts.filter((h) => h.status.status === 'connected');
  const pick = opts?.strictHost
    ? hosts.find((h) => h.config.id === hostId)
    : (hosts.find((h) => h.config.id === hostId) ?? hosts[0]);
  if (!pick) {
    toast(opts?.strictHost ? t('selectedHostDisconnected') : t('noHostForBot'), 'error');
    return false;
  }
  const targetHostId = pick.config.id;
  const hello = pick.status.hello;
  const catalog = resolveHostAgentCatalog(hello);
  const visible = queryAgentCatalog(catalog, { isBot: true }).flat;
  const hasAnyProbed = (hello?.agents?.length ?? 0) > 0 || (hello?.tools?.length ?? 0) > 0;
  if (hasAnyProbed && visible.length === 0) {
    toast(t('noAiToolForBot'), 'error');
    return false;
  }
  const visibleIds = new Set(visible.map((item) => item.id));
  const lastBot = lsGet<AgentId>('last-bot-tool', '');
  const mruHit = getAgentMru().find((id) => visibleIds.has(id));
  const lastTool = lsGet<AgentId>('last-tool', '');
  const tool: AgentId =
    pickedTool && (visible.length === 0 || visibleIds.has(pickedTool))
      ? pickedTool
      : lastBot && visibleIds.has(lastBot)
        ? lastBot
        : mruHit
          ? mruHit
          : lastTool && visibleIds.has(lastTool)
            ? lastTool
            : visible[0]?.id ?? (lastBot || lastTool || 'claude');
  lsSet('last-bot-tool', tool);
  const prefs =
    lsGet<Record<string, { perm?: string; model?: string; effort?: string }>>('new-session-prefs', {})[tool] ?? {};
  const model =
    opts && 'model' in opts
      ? (opts.model ?? '').split('[')[0] || undefined
      : (prefs.model ?? '').split('[')[0] || undefined;
  const effort = opts && 'effort' in opts ? opts.effort || undefined : prefs.effort || undefined;
  const perm = prefs.perm && permModes(tool, 'structured', hello?.agents).some((x) => x[0] === prefs.perm) ? prefs.perm : 'default';

  const existing = botsState().byHost[targetHostId]?.list ?? [];
  const customName = opts?.name?.trim();
  let name: string;
  if (customName) {
    name = customName;
  } else {
    const baseName: string = t('defaultBotName');
    const used = new Set(existing.map((b) => b.config.name.trim()));
    name = baseName;
    for (let n = 2; used.has(name); n++) {
      name = `${baseName} ${n}`;
    }
  }
  const avatar: BotAvatarId =
    opts?.avatar ?? pickNextDefaultBotAvatar(existing.map((b) => ({ id: b.config.id, avatar: b.config.avatar })));

  creatingBot = true;
  opts?.onStarted?.();
  // Open the Bot chat dialog immediately (0ms) — never linger on the previous screen
  navigate({ kind: 'botCreating', hostId: targetHostId, name, tool, avatar });
  try {
    const r = await botCall<{ botId: string; sessionId?: string | null }>(
      'bots.create',
      {
        cwd: '',
        tool,
        name,
        avatar,
        role: '',
        lang: getLang(),
        onboard: true,
        model,
        effort,
        permissionMode: perm,
      },
      targetHostId,
    );
    await refreshBots(targetHostId).catch(() => {});
    recordAgentUse(tool);
    if (getState().view.kind === 'botCreating') {
      replaceView(
        r.sessionId
          ? { kind: 'session', hostId: targetHostId, sessionId: r.sessionId }
          : { kind: 'bot', botId: r.botId, src: targetHostId },
      );
    }
    return true;
  } catch (e) {
    errorToast(e);
    if (getState().view.kind === 'botCreating') goBack();
    return false;
  } finally {
    creatingBot = false;
  }
}

/** Unified human-in-the-loop Interaction card (supports approve, always allow, reject, custom options, inline edit, comment). */
export function InteractionCard({ item, src, compact }: { item: InteractionRow; src: string; compact?: boolean }) {
  const [busy, setBusy] = useState(false);
  const [editing, setEditing] = useState(false);
  const initialDraft =
    typeof item.payload?.text === 'string'
      ? item.payload.text
      : item.details ?? item.summary;
  const [editedText, setEditedText] = useState(initialDraft);
  const [comment, setComment] = useState('');
  const [showDetails, setShowDetails] = useState(false);
  const mountedRef = useRef(true);
  const linkedTask = useBots((s) => {
    if (!item.taskId) return null;
    const bot = s.byHost[normSrc(src)]?.list?.find((b) => b.config.id === item.botId);
    return bot?.tasks.find((tk) => tk.id === item.taskId) ?? null;
  });

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    setBusy(false);
    setEditing(false);
    setEditedText(initialDraft);
    setComment('');
    setShowDetails(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [item.id]);

  const resolve = async (decision: string, optionId?: string) => {
    setBusy(true);
    try {
      await botCall(
        'interactions.resolve',
        {
          id: item.id,
          decision,
          optionId: optionId || undefined,
          editedText: editing && editedText.trim() ? editedText : undefined,
          comment: comment.trim() || undefined,
        },
        src,
      );
    } catch (e) {
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const customOpts = (item.options ?? []).filter((o) => !['allow_once', 'allow_always', 'reject'].includes(o.id));
  const hasCustomOpts = customOpts.length > 0;
  const stackCustomOpts = customOpts.length >= 3 || customOpts.some((o) => o.label.length > 14);
  const hasDangerOpt = customOpts.some((o) => o.style === 'danger');

  if (item.kind === 'task_ready') {
    const branch =
      (typeof item.payload?.branch === 'string' && item.payload.branch.trim()) ||
      linkedTask?.worktree?.branch ||
      '';
    const taskSessionId = linkedTask?.sessionId ?? null;
    const openDiff = () => {
      if (!taskSessionId) return;
      openOn(src, linkedTask?.host ?? 'local', taskSessionId);
      window.setTimeout(() => showChanges(src, taskSessionId), 120);
    };
    return (
      <div className={`bot-approval bot-interaction bot-ready-card ${compact ? 'compact' : ''}`}>
        <div className="bot-approval-head">
          <div className="bot-approval-meta">
            <span className="pill bot-task-ready">{t('stateReady')}</span>
            {branch && <span className="muted small mono bot-ready-branch truncate">{branch}</span>}
          </div>
          {taskSessionId ? (
            <button
              type="button"
              className="link-btn bot-approval-heading"
              title={item.title}
              onClick={() => openOn(src, linkedTask?.host ?? 'local', taskSessionId)}
            >
              {item.title}
            </button>
          ) : (
            <div className="bot-approval-heading" title={item.title}>
              {item.title}
            </div>
          )}
        </div>
        {item.summary && <div className="bot-approval-text">{item.summary}</div>}
        <div className="bot-approval-actions">
          {taskSessionId && (
            <button type="button" className="btn small" disabled={busy} onClick={openDiff}>
              <Icon name="diff" size={12} /> {t('viewDiff')}
            </button>
          )}
          <button type="button" className="btn small primary" disabled={busy} onClick={() => resolve('allow_once')}>
            <Icon name="check" size={12} /> {t('markDone')}
          </button>
        </div>
      </div>
    );
  }

  if (item.kind === 'claim_owner') {
    const connId = typeof item.payload?.connectorId === 'string' ? item.payload.connectorId : '';
    const senderName = typeof item.payload?.senderName === 'string' ? item.payload.senderName : '';
    const senderId = typeof item.payload?.senderId === 'string' ? item.payload.senderId : '';
    const sampleText = typeof item.payload?.sampleText === 'string' ? item.payload.sampleText.trim() : '';
    const who = senderName || senderId || connId;
    const sampleLine = sampleText ? t('claimOwnerSample', { sender: who, text: sampleText }) : t('claimOwnerNoSample', { sender: who });
    return (
      <div className={`bot-approval bot-interaction bot-claim-card ${compact ? 'compact' : ''}`}>
        <div className="bot-approval-head">
          <div className="bot-approval-meta">
            <ConnectorAppIcon iconKey={normalizeIconKey(connId || 'feishu')} size="xs" />
            <span className="pill bot-claim-pill">{t('interKindClaimOwner')}</span>
            {item.expiresAt && (
              <span className="bot-approval-time" title={fmtTime(item.createdAt)}>
                {expiresLabel(item.expiresAt)}
              </span>
            )}
          </div>
          <div className="bot-approval-heading">{t('claimOwnerTitle', { sender: who })}</div>
        </div>
        <div className="bot-approval-text">{sampleLine}</div>
        <div className="muted small">
          {t('claimOwnerHint', { sender: who })}
        </div>
        <div className="bot-approval-actions">
          <button type="button" className="btn small" disabled={busy} onClick={() => resolve('reject')}>
            {t('claimOwnerNotMe')}
          </button>
          <button type="button" className="btn small primary" disabled={busy} onClick={() => resolve('allow_once')}>
            <Icon name="check" size={12} /> {t('claimOwnerConfirm')}
          </button>
        </div>
      </div>
    );
  }

  return (
    <div className={`bot-approval bot-interaction ${compact ? 'compact' : ''}`}>
      <div className="bot-approval-head">
        <div className="bot-approval-meta">
          <span className="bot-approval-icon">
            <Icon name={interactionIcon(item.kind)} size={13} />
          </span>
          <span className="pill">{interactionKindLabel(item.kind)}</span>
          {item.expiresAt && (
            <span className="bot-approval-time" title={fmtTime(item.createdAt)}>
              {expiresLabel(item.expiresAt)}
            </span>
          )}
        </div>
        <div className="bot-approval-heading" title={item.title}>
          {item.title}
        </div>
      </div>

      {editing ? (
        <textarea
          className="bot-approval-edit"
          autoFocus
          value={editedText}
          rows={Math.min(10, Math.max(3, editedText.split('\n').length + 1))}
          onChange={(e) => setEditedText(e.target.value)}
        />
      ) : (
        <div className="bot-approval-text">{item.summary}</div>
      )}

      {!editing && item.details && item.details.trim() !== item.summary.trim() && (
        <div>
          <button className="link-btn small" type="button" onClick={() => setShowDetails(!showDetails)}>
            {showDetails ? t('hideInput') : t('showInput')}
          </button>
          {showDetails && <pre className="bot-approval-input">{item.details}</pre>}
        </div>
      )}

      {!compact && (
        <input
          type="text"
          className="bot-question-input"
          value={comment}
          placeholder={t('interactionCommentPlaceholder')}
          onChange={(e) => setComment(e.target.value)}
          disabled={busy}
        />
      )}

      {hasCustomOpts && !editing ? (
        <>
          <div className={`bot-approval-options${stackCustomOpts ? ' is-stacked' : ''}`}>
            {customOpts.map((opt) => (
              <button
                key={opt.id}
                type="button"
                className={`btn small ${opt.style === 'primary' ? 'primary' : opt.style === 'danger' ? 'danger-soft' : ''}`}
                disabled={busy}
                onClick={() => resolve('option', opt.id)}
              >
                {opt.label}
              </button>
            ))}
          </div>
          <div className="bot-approval-actions is-secondary">
            {item.allowEdit && (
              <button className="btn small ghost bot-approval-edit-btn" type="button" disabled={busy} onClick={() => setEditing(true)}>
                <Icon name="edit" size={13} /> {t('edit')}
              </button>
            )}
            <button type="button" className={`btn small${hasDangerOpt ? ' ghost' : ''}`} disabled={busy} onClick={() => resolve('reject')}>
              {t('reject')}
            </button>
          </div>
        </>
      ) : (
        <div className="bot-approval-actions">
          {item.allowEdit && !editing && (
            <button className="btn small ghost bot-approval-edit-btn" type="button" disabled={busy} onClick={() => setEditing(true)}>
              <Icon name="edit" size={13} /> {t('edit')}
            </button>
          )}
          {editing && (
            <button className="btn small ghost bot-approval-edit-btn" type="button" disabled={busy} onClick={() => setEditing(false)}>
              {t('cancelEdit')}
            </button>
          )}
          <button type="button" className="btn small" disabled={busy} onClick={() => resolve('reject')}>
            {t('reject')}
          </button>
          {item.allowAlways && !hasCustomOpts && (
            <button
              type="button"
              className="btn small"
              disabled={busy || (editing && !editedText.trim())}
              onClick={() => resolve('allow_always')}
            >
              {t('allowAlways')}
            </button>
          )}
          <button
            type="button"
            className="btn small primary"
            disabled={busy || (editing && !editedText.trim())}
            onClick={() => resolve(hasCustomOpts ? 'reply' : 'allow_once')}
          >
            {editing ? (hasCustomOpts ? t('answerSubmit') : t('approveEdited')) : t('approveOnce')}
          </button>
        </div>
      )}
    </div>
  );
}

/** Compact ready-for-review fallback card for BotBoard when an older daemon / pre-upgrade task has no `task_ready` Interaction. */
export function FallbackReadyCard({ task, src, compact }: { task: TaskRow; src: string; compact?: boolean }) {
  const [busy, setBusy] = useState(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const branch = task.worktree?.branch ?? '';
  const taskSessionId = task.sessionId ?? null;
  const summary = task.lastReport?.reviewNote?.trim() || task.lastReport?.summary?.trim() || t('taskReadyDefaultSummary');
  const openDiff = () => {
    if (!taskSessionId) return;
    openOn(src, task.host, taskSessionId);
    window.setTimeout(() => showChanges(src, taskSessionId), 120);
  };
  const markDone = async () => {
    setBusy(true);
    try {
      await botCall('tasks.markDone', { id: task.id }, src);
      void refreshBots(src);
    } catch (e) {
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  return (
    <div className={`bot-approval bot-interaction bot-ready-card ${compact ? 'compact' : ''}`}>
      <div className="bot-approval-head">
        <div className="bot-approval-meta">
          <span className="pill bot-task-ready">{t('stateReady')}</span>
          {branch && <span className="muted small mono bot-ready-branch truncate">{branch}</span>}
        </div>
        {taskSessionId ? (
          <button
            type="button"
            className="link-btn bot-approval-heading"
            title={task.title}
            onClick={() => openOn(src, task.host, taskSessionId)}
          >
            {task.title}
          </button>
        ) : (
          <div className="bot-approval-heading" title={task.title}>
            {task.title}
          </div>
        )}
      </div>
      {summary && <div className="bot-approval-text">{summary}</div>}
      <div className="bot-approval-actions">
        {taskSessionId && (
          <button type="button" className="btn small" disabled={busy} onClick={openDiff}>
            <Icon name="diff" size={12} /> {t('viewDiff')}
          </button>
        )}
        <button type="button" className="btn small primary" disabled={busy} onClick={() => void markDone()}>
          <Icon name="check" size={12} /> {t('markDone')}
        </button>
      </div>
    </div>
  );
}

/** Fallback decision card for blocked tasks without a corresponding task_decision Interaction */
export function TaskQuestionCard({
  task,
  src,
  showTaskLink,
  compact,
}: {
  task: TaskRow;
  src: string;
  showTaskLink?: boolean;
  compact?: boolean;
}) {
  const report = task.lastReport;
  const options = report?.options ?? [];
  const [selected, setSelected] = useState<string>(options[0] ?? '');
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    setSelected(options[0] ?? '');
    setNote('');
    setBusy(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [task.id, report?.at]);

  if (!report?.question) return null;
  const combined = options.length > 0 ? [selected, note.trim()].filter(Boolean).join('\n') : note.trim();
  const canSubmit = !busy && combined.length > 0;
  const submit = async () => {
    if (!canSubmit) return;
    setBusy(true);
    try {
      await botCall('tasks.answer', { id: task.id, answer: combined }, src);
    } catch (e) {
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };
  const showSummary = !!report.summary && report.summary.trim() !== report.question.trim();

  return (
    <div className={`bot-approval bot-question ${compact ? 'compact' : ''}`}>
      <div className="bot-approval-head">
        <span className="bot-approval-icon">
          <Icon name="bot" size={13} />
        </span>
        <span className="bot-approval-title">{t('questionTitle')}</span>
        {showTaskLink && task.sessionId ? (
          <button className="link-btn small bot-approval-src truncate" onClick={() => openOn(src, task.host, task.sessionId!)}>
            {task.title}
          </button>
        ) : (
          <span className="bot-approval-src truncate">{task.title}</span>
        )}
      </div>
      {showSummary && <div className="bot-question-summary muted small">{report.summary}</div>}
      <div className="bot-approval-text">{report.question}</div>
      {options.length > 0 && (
        <div className="bot-question-options" role="radiogroup">
          {options.map((opt, idx) => (
            <label key={idx} className={`bot-question-opt ${selected === opt ? 'selected' : ''}`}>
              <input type="radio" name={`q-${task.id}`} checked={selected === opt} onChange={() => setSelected(opt)} />
              <span>{opt}</span>
            </label>
          ))}
        </div>
      )}
      <form
        className="bot-question-foot"
        onSubmit={(e) => {
          e.preventDefault();
          void submit();
        }}
      >
        <input
          type="text"
          className="bot-question-input"
          value={note}
          placeholder={options.length > 0 ? t('answerExtraPlaceholder') : t('answerPlaceholder')}
          onChange={(e) => setNote(e.target.value)}
          disabled={busy}
        />
        <button type="submit" className="btn small primary" disabled={!canSubmit}>
          <Icon name="play" size={12} /> {t('answerSubmit')}
        </button>
      </form>
    </div>
  );
}

export function TaskAnsweredBanner({ task }: { task: TaskRow }) {
  const ans = task.lastReport?.answered;
  if (!ans) return null;
  return (
    <div className="bot-answered-banner">
      <Icon name="check" size={13} />
      <span className="truncate">{t('answerSubmittedWaiting', { title: task.title, answer: ans })}</span>
    </div>
  );
}

/** Bar under the session header for a Bot's own session or one of its tasks */
export function SessionBotBar({ hostId, info, chatReady = true }: { hostId: string; info: SessionInfo; chatReady?: boolean }) {
  useLang();
  const link = info.bot;
  const list = useBotList(hostId);
  const bot = link ? list?.find((b) => b.config.id === link.botId) : undefined;
  if (!link) return null;
  if (!bot) {
    // Still loading this host's bot list; avoid flashing "running on another device" transiently
    if (list === null) return null;
    return (
      <div className="bot-bar">
        <BotAvatar botId={link.botId} name={link.botName} size={18} />
        <span className="truncate">{link.role === 'task' ? t('taskOfOther', { name: link.botName }) : t('botOfOther', { name: link.botName })}</span>
      </div>
    );
  }
  if (link.role === 'task') {
    const task = bot.tasks.find((x) => x.id === link.taskId);
    const isPrior = !!task && !!task.sessionId && task.sessionId !== info.id;
    const active = task ? ACTIVE_TASK.includes(task.state) : false;
    const taskInter = task ? pendingInteractions(bot).find((i) => i.kind === 'task_decision' && i.taskId === task.id) : undefined;
    const hasQuestion = !!task && !isPrior && !info.pending && !taskInter && isQuestionTask(task);
    const hasAnswered = !!task && !isPrior && task.state === 'needsYou' && !task.manual && !!task.lastReport?.answered;
    const waitingExternal = !!task && !isPrior && task.state === 'needsYou' && !task.manual && !info.pending;
    const sopName = typeof task?.spec.sopName === 'string' ? task.spec.sopName : undefined;
    const priors = Array.isArray(task?.spec.priorSessions)
      ? task!.spec.priorSessions.filter((p) => !p.cleaned)
      : [];
    const canDiff = !!task && !isPrior && (!!task.worktree || task.state === 'ready' || task.state === 'reviewing');

    return (
      <>
        <div className="bot-bar">
          <BotAvatar avatar={bot.config.avatar} botId={bot.config.id} name={bot.config.name} size={18} />
          <button className="link-btn" onClick={() => navigate({ kind: 'bot', botId: bot.config.id, src: hostId })}>
            {bot.config.name}
          </button>
          {task && <span className={`pill bot-task-${task.state}`}>{taskStateLabel(task.state)}</span>}
          {sopName && (
            <span className="pill bot-sop-pill" title={t('sopLabel')}>
              <Icon name="outline" size={11} /> {sopName}
            </span>
          )}
          {task?.spec.computerUse === true && (
            <span className="muted small" title={t('computerUseOnDemand')}>
              <Icon name="laptop" size={13} />
            </span>
          )}
          {task?.manual && !isPrior && <span className="muted small">{t('manualHint')}</span>}
          {!isPrior && priors.length > 0 && task && (
            <button
              className="btn small"
              onClick={() => openOn(hostId, task.host, priors[priors.length - 1].sessionId)}
              title={t('openPriorPhaseHint')}
            >
              <Icon name="history" size={12} /> {t('priorPhase', { n: priors.length })}
            </button>
          )}
          {task && task.eventIds.length > 0 && (
            <button className="btn small" onClick={(e) => sourceMenu(e.currentTarget, task, hostId)}>
              {t('sources', { n: task.eventIds.length })}
            </button>
          )}
          {task?.worktree && !isPrior ? (
            <span className="muted small mono truncate" title={task.worktree.path ?? task.cwd}>
              {task.worktree.branch}
            </span>
          ) : task && taskMode(task) !== 'worktree' ? (
            <span className="pill" title={task.cwd}>
              {t(taskMode(task) === 'repo' ? 'modeRepo' : 'modeScratch')}
            </span>
          ) : null}
          <span className="bot-bar-fill" />
          {canDiff && (
            <button className="btn small" onClick={() => showChanges(hostId, info.id)}>
              <Icon name="diff" size={12} /> {t('viewDiff')}
            </button>
          )}
          {waitingExternal && !taskInter && !hasQuestion && !hasAnswered && (
            <button className="btn small primary" onClick={() => run(botCall('tasks.continue', { id: task.id }, hostId))}>
              <Icon name="play" size={12} /> {t('continueTask')}
            </button>
          )}
          {task && !isPrior && active && task.manual && (
            <button className="btn small" onClick={() => run(botCall('tasks.handBack', { id: task.id }, hostId))}>
              {t('handBack')}
            </button>
          )}
          {task && !isPrior && task.state !== 'done' && (
            <button className="btn small" onClick={() => run(botCall('tasks.markDone', { id: task.id }, hostId))}>
              <Icon name="check" size={12} /> {t('markDone')}
            </button>
          )}
          {task && !isPrior && Boolean((task.spec as Record<string, unknown> | undefined)?.adopted) && (
            <button
              className="btn small ghost"
              onClick={() => run(botCall('bots.releaseSession', { taskId: task.id }, hostId))}
              title={t('releaseSessionHint')}
            >
              {t('releaseSessionBtn')}
            </button>
          )}
          {task && (
            <button
              className="icon-btn"
              title={t('more')}
              onClick={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                openMenu({ clientX: r.left, clientY: r.bottom + 2 }, taskMenu(task, hostId));
              }}
            >
              <Icon name="more" size={15} />
            </button>
          )}
        </div>
        {isPrior && task?.sessionId && (
          <div className="bot-prior-banner">
            <Icon name="history" size={13} />
            <span className="truncate">{t('priorPhaseBanner')}</span>
            <span className="bot-bar-fill" />
            <button className="btn small primary" onClick={() => openOn(hostId, task.host, task.sessionId!)}>
              <Icon name="forward" size={12} /> {t('goToCurrentPhase')}
            </button>
          </div>
        )}
        {hasQuestion && task && (
          <div className="bot-approvals">
            <TaskQuestionCard key={`${task.id}:${task.lastReport?.at ?? 0}`} task={task} src={hostId} />
          </div>
        )}
        {hasAnswered && task && (
          <div className="bot-approvals">
            <TaskAnsweredBanner task={task} />
          </div>
        )}
      </>
    );
  }
  if (link.role !== 'bot') return null;
  return <BotChatTopBar bot={bot} hostId={hostId} sessionId={info.id} chatReady={chatReady} />;
}

const MAX_AUTO_RESOLVE_RETRIES = 6;

/** Ultra-minimal 1-line utility strip for Bot chat: quiet app links + today funnel link + ⋯ menu (approvals live inline in the chat timeline). */
function BotChatTopBar({ bot, hostId, sessionId, chatReady }: { bot: BotEntry; hostId: string; sessionId: string; chatReady: boolean }) {
  const [overview, setOverview] = useState<ConnectorsOverview | null>(null);
  const [funnelOpen, setFunnelOpen] = useState(false);
  const sidebarOpen = useStore((s) => s.sidebarOpen);
  const palette = useStore((s) => s.palette);
  const reqIdRef = useRef(0);

  const autoIds = useMemo(() => autoResolvableAttentionIds(bot.attention), [bot.attention]);
  const autoKey = autoIds.join('\0');
  const autoIdsRef = useRef<string[]>(autoIds);
  autoIdsRef.current = autoIds;
  const obstructed = sidebarOpen || palette || funnelOpen;
  const resolveCtxKey = `${hostId}\0${bot.config.id}\0${bot.session?.sessionId ?? ''}\0${sessionId}\0${chatReady ? 1 : 0}\0${obstructed ? 1 : 0}`;
  const prevResolveCtxRef = useRef('');

  // Viewing the Bot's active, loaded, unobstructed chat session in the foreground counts as
  // reading chat-backed `notify_human` reminders, while leaving background engine system alerts
  // (`source === 'system'`), task-bound attention items, and approval interactions untouched.
  useEffect(() => {
    const ctxChanged = prevResolveCtxRef.current !== resolveCtxKey;
    prevResolveCtxRef.current = resolveCtxKey;
    if (!autoKey) return;
    let active = true;
    let retryTimer: number | null = null;
    let retryCount = 0;

    const clearRetry = () => {
      if (retryTimer !== null) {
        window.clearTimeout(retryTimer);
        retryTimer = null;
      }
    };

    const run = (force: boolean) => {
      if (!active) return;
      const ids = autoIdsRef.current;
      if (ids.length === 0) return;
      if (
        !shouldAutoResolveBotAttention({
          sessionId,
          botSessionId: bot.session?.sessionId,
          foreground: isDocumentForeground(),
          chatReady,
          obstructed,
        })
      ) {
        return;
      }
      clearRetry();
      void autoResolveBotAttention(hostId, bot.config.id, ids, { force }).then((res) => {
        if (!active || res.retryAfterMs === null) return;
        if (retryCount >= MAX_AUTO_RESOLVE_RETRIES) return;
        if (
          !shouldAutoResolveBotAttention({
            sessionId,
            botSessionId: bot.session?.sessionId,
            foreground: isDocumentForeground(),
            chatReady,
            obstructed,
          })
        ) {
          return;
        }
        retryCount += 1;
        clearRetry();
        retryTimer = window.setTimeout(() => {
          retryTimer = null;
          run(false);
        }, res.retryAfterMs);
      });
    };

    const onExplicitTrigger = () => {
      retryCount = 0;
      run(true);
    };
    const onVisibilityOrBlur = () => {
      if (!isDocumentForeground()) {
        clearRetry();
      } else {
        onExplicitTrigger();
      }
    };

    // Only bypass cooldown when the view/readiness context changed (mount, session switch,
    // became ready/unobstructed); incremental `autoKey` shrinks after partial failure respect cooldown.
    run(ctxChanged);
    document.addEventListener('visibilitychange', onVisibilityOrBlur);
    window.addEventListener('focus', onExplicitTrigger);
    window.addEventListener('blur', onVisibilityOrBlur);
    window.addEventListener(BOTS_RECONNECT_EVENT, onExplicitTrigger);
    return () => {
      active = false;
      clearRetry();
      document.removeEventListener('visibilitychange', onVisibilityOrBlur);
      window.removeEventListener('focus', onExplicitTrigger);
      window.removeEventListener('blur', onVisibilityOrBlur);
      window.removeEventListener(BOTS_RECONNECT_EVENT, onExplicitTrigger);
    };
  }, [hostId, bot.config.id, bot.session?.sessionId, sessionId, chatReady, obstructed, resolveCtxKey, autoKey]);

  const loadOverview = useCallback(() => {
    const reqId = ++reqIdRef.current;
    return botCall<ConnectorsOverview>('connectors.list', {}, hostId)
      .then((res) => {
        if (reqId !== reqIdRef.current) return;
        setOverview(res);
      })
      .catch(() => {});
  }, [hostId]);

  useEffect(() => {
    setOverview(null);
  }, [hostId]);

  const bindingSig = (bot.bindings ?? []).map((b) => `${b.connectorId}:${b.enabled ? 1 : 0}`).join(',');
  useEffect(() => {
    void loadOverview();
    return () => {
      reqIdRef.current += 1;
    };
  }, [loadOverview, bot.config.id, bindingSig]);

  // Reload bound apps immediately after ConnectAppModalHost connects a connector on this host
  useEffect(() => {
    const onChanged = (e: Event) => {
      const hid = (e as CustomEvent<{ hostId?: string }>).detail?.hostId;
      if (!hid || normSrc(hid) === normSrc(hostId)) void loadOverview();
    };
    window.addEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    return () => window.removeEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
  }, [hostId, loadOverview]);

  const boundExternals = useMemo(() => {
    if (!overview) return [];
    return overview.external
      .filter((e) => e.bindings.some((b) => b.botId === bot.config.id && b.enabled))
      .map((entry) => ({ entry }));
  }, [overview, bot.config.id]);

  const unbindConnector = async (connectorId: string, name: string) => {
    const entry = overview?.external.find((e) => e.connector.id === connectorId);
    if (!entry) return;
    if (!(await askConfirm({ title: t('unbindAppTitle', { name }), message: t('unbindAppMessage', { bot: bot.config.name }) }))) {
      return;
    }
    try {
      const remaining = entry.bindings
        .filter((b) => b.botId !== bot.config.id)
        .map((b) => ({ botId: b.botId, enabled: b.enabled, scopes: b.scopes, meta: b.meta ?? {} }));
      await botCall('connectors.saveBindings', { connectorId, bindings: remaining }, hostId);
      await loadOverview();
      notifyConnectorsChanged(hostId);
      void refreshBots(hostId);
    } catch (e) {
      errorToast(e);
    }
  };

  const f = bot.funnelToday;
  const filteredTotal = (f?.filtered ?? 0) + (f?.recorded ?? 0);
  const autoDone = f?.autoDone ?? 0;

  return (
    <>
      <div className="bot-chat-strip">
        <div className="bot-strip-left">
          {boundExternals.map(({ entry }) => {
            const c = entry.connector;
            const online = !!entry.live?.online;
            const dotCls = online ? 'ok' : !c.enabled || entry.live?.health?.state === 'error' ? 'err' : 'idle';
            return (
              <button
                key={c.id}
                type="button"
                className="bot-strip-link"
                title={`${c.name} · ${online ? t('statusOnline') : c.enabled ? t('statusOffline') : t('tileDisabled')}`}
                onClick={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
                    {
                      label: `${c.name} · ${online ? t('statusOnline') : c.enabled ? t('statusOffline') : t('tileDisabled')}`,
                      icon: 'plug',
                      disabled: true,
                      run: () => {},
                    },
                    '-',
                    {
                      label: t('manageAppPermissions'),
                      icon: 'settings',
                      run: () => navigate({ kind: 'connectors', src: hostId }),
                    },
                    {
                      label: t('unbindFromBot'),
                      icon: 'x',
                      danger: true,
                      run: () => void unbindConnector(c.id, c.name),
                    },
                  ]);
                }}
              >
                <span className={`conn-dot ${dotCls}`} />
                <span className="truncate">{c.name}</span>
              </button>
            );
          })}
          <button
            type="button"
            className="bot-strip-link bot-strip-add"
            onClick={() => requestConnectApp(hostId, bot.config.id)}
          >
            <Icon name="plus" size={11} />
            <span>{t('connectAppBtn')}</span>
          </button>
          {bot.config.dryRun && <span className="muted small">· {t('dryRunBadge')}</span>}
        </div>

        <div className="bot-strip-right">
          <button
            type="button"
            className="bot-strip-link"
            onClick={() => setFunnelOpen(true)}
            title={t('funnelChipHint')}
          >
            <span>
              {(f?.received ?? 0) > 0
                ? t('funnelChipSummary', { filtered: filteredTotal, auto: autoDone })
                : t('funnelChipEmpty')}
            </span>
            <Icon name="chevron" size={11} />
          </button>

          {((bot.openSuggestions ?? 0) > 0 || bot.config.lookAround?.enabled) && (
            <button
              type="button"
              className={`bot-strip-link${(bot.openSuggestions ?? 0) > 0 ? ' bot-strip-sug-pill' : ''}`}
              onClick={() => requestBotSuggestionsDrawer(hostId, bot.config.id)}
              title={t('lookAroundPillHint')}
            >
              <span>
                {(bot.openSuggestions ?? 0) > 0
                  ? t('lookAroundPillCount', { n: bot.openSuggestions ?? 0 })
                  : t('lookAroundPillEmpty')}
              </span>
              <Icon name="chevron" size={11} />
            </button>
          )}

          <button
            type="button"
            className="bot-strip-link"
            onClick={() => requestBotMemoryDrawer(hostId, bot.config.id, 'memory')}
            title={t('botMemMenuBtn')}
          >
            <Icon name="book" size={12} />
            <span>{t('botMemStripBtn')}</span>
          </button>

          <button
            className="icon-btn"
            title={t('more')}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              openMenu({ clientX: r.left, clientY: r.bottom + 2 }, botMenu(bot, hostId));
            }}
          >
            <Icon name="more" size={14} />
          </button>
        </div>
      </div>

      {funnelOpen && (
        <TodayFunnelDrawer
          botId={bot.config.id}
          botName={bot.config.name}
          botAvatar={bot.config.avatar}
          src={hostId}
          sessionId={bot.session?.sessionId}
          onClose={() => setFunnelOpen(false)}
        />
      )}
    </>
  );
}

/** Global host for Soul & Memory drawer so sidebar/BotBoard/BotView/chat cards work from any view. */
function BotMemoryDrawerHost() {
  useLang();
  const [req, setReq] = useState<{ hostId: string; botId: string; tab: BotMemoryTab; seq: number } | null>(null);
  const seqRef = useRef(0);

  useEffect(() => {
    const onReq = (e: Event) => {
      const d = (e as CustomEvent<{ hostId?: string; botId?: string; tab?: BotMemoryTab }>).detail;
      if (!d?.botId) return;
      const hostId = normSrc(d.hostId);
      if (!botsState().byHost[hostId]?.list) {
        void refreshBots(hostId);
      }
      setReq({ hostId, botId: d.botId, tab: d.tab || 'memory', seq: ++seqRef.current });
    };
    window.addEventListener(OPEN_BOT_MEMORY_EVENT, onReq);
    return () => window.removeEventListener(OPEN_BOT_MEMORY_EVENT, onReq);
  }, []);

  const hostBots = useBots((s) => (req ? s.byHost[req.hostId]?.list ?? null : null));
  const bot = req && hostBots ? hostBots.find((b) => b.config.id === req.botId) : undefined;

  useEffect(() => {
    if (req && hostBots !== null && !bot) {
      setReq(null);
    }
  }, [req, hostBots, bot]);

  if (!req || !bot) return null;
  return (
    <BotMemoryDrawer
      key={`${req.hostId}:${req.botId}:${req.seq}`}
      botId={bot.config.id}
      botName={bot.config.name || t('untitledBot')}
      config={bot.config}
      src={req.hostId}
      initialTab={req.tab}
      onClose={() => setReq(null)}
    />
  );
}

/** Global host for Look Around / Up Next suggestions drawer so sidebar/BotBoard/chat triggers work from any view. */
function BotSuggestionsDrawerHost() {
  useLang();
  const [req, setReq] = useState<{ hostId: string; botId: string; seq: number } | null>(null);
  const seqRef = useRef(0);

  useEffect(() => {
    const onReq = (e: Event) => {
      const d = (e as CustomEvent<{ hostId?: string; botId?: string }>).detail;
      if (!d?.botId) return;
      const hostId = normSrc(d.hostId);
      if (!botsState().byHost[hostId]?.list) {
        void refreshBots(hostId);
      }
      setReq({ hostId, botId: d.botId, seq: ++seqRef.current });
    };
    window.addEventListener(OPEN_BOT_SUGGESTIONS_EVENT, onReq);
    return () => window.removeEventListener(OPEN_BOT_SUGGESTIONS_EVENT, onReq);
  }, []);

  const hostBots = useBots((s) => (req ? s.byHost[req.hostId]?.list ?? null : null));
  const bot = req && hostBots ? hostBots.find((b) => b.config.id === req.botId) : undefined;

  useEffect(() => {
    if (req && hostBots !== null && !bot) {
      const staleSeq = req.seq;
      setReq((cur) => (cur?.seq === staleSeq ? null : cur));
    }
  }, [req, hostBots, bot]);

  if (!req || !bot) return null;
  const openReq = req;
  return (
    <BotSuggestionsDrawer
      key={`${openReq.hostId}:${openReq.botId}:${openReq.seq}`}
      botId={bot.config.id}
      botName={bot.config.name || t('untitledBot')}
      config={bot.config}
      src={openReq.hostId}
      sessionId={bot.session?.sessionId}
      onClose={() => setReq((cur) => (cur?.seq === openReq.seq ? null : cur))}
    />
  );
}

/** Top-level host for ConnectAppModal so sidebar/Home/BotBoard/BotView/Composer "Connect App" actions work from any view. */
export function ConnectAppModalHost() {
  useLang();
  const [active, setActive] = useState<{
    hostId: string;
    botId?: string;
    groupId?: string;
    overview: ConnectorsOverview;
  } | null>(null);
  const [revealToken, setRevealToken] = useState<ConnectRevealInfo | null>(null);
  const reqIdRef = useRef(0);

  useEffect(() => {
    const onReq = (e: Event) => {
      const detail = (e as CustomEvent<{ hostId?: string; botId?: string; groupId?: string }>).detail;
      const hostId = normSrc(detail?.hostId);
      const reqId = ++reqIdRef.current;
      if (!botsState().byHost[hostId]?.list) {
        void refreshBots(hostId);
      }
      botCall<ConnectorsOverview>('connectors.list', {}, hostId)
        .then((overview) => {
          if (reqId !== reqIdRef.current) return;
          setActive({
            hostId,
            botId: detail?.botId,
            groupId: detail?.groupId,
            overview,
          });
        })
        .catch((err) => {
          if (reqId !== reqIdRef.current) return;
          errorToast(err);
        });
    };
    window.addEventListener(OPEN_CONNECT_APP_EVENT, onReq);
    return () => window.removeEventListener(OPEN_CONNECT_APP_EVENT, onReq);
  }, []);

  const hostBots = useBots((s) => (active ? s.byHost[active.hostId]?.list ?? null : null));
  const botChoices = useMemo(
    () => (hostBots ?? []).map((b) => ({ id: b.config.id, name: b.config.name })),
    [hostBots],
  );
  const targetBot = active?.botId && hostBots ? hostBots.find((b) => b.config.id === active.botId) : undefined;
  const targetBotName = targetBot ? targetBot.config.name || t('untitledBot') : undefined;

  return (
    <>
      {active && (
        <BotSource.Provider value={active.hostId}>
          <ConnectAppModal
            key={`${active.hostId}:${active.botId ?? ''}:${active.groupId ?? ''}`}
            botId={active.botId}
            botName={targetBotName}
            botAvatar={targetBot?.config.avatar}
            bots={botChoices}
            overview={active.overview}
            initialGroupId={active.groupId}
            onConnected={(reveal) => {
              const hid = active.hostId;
              setActive(null);
              if (reveal) setRevealToken(reveal);
              notifyConnectorsChanged(hid);
              void refreshBots(hid);
            }}
            onOpenGlobal={() => {
              const hid = active.hostId;
              setActive(null);
              navigate({ kind: 'connectors', src: hid });
            }}
            onClose={() => {
              reqIdRef.current += 1;
              setActive(null);
            }}
          />
        </BotSource.Provider>
      )}
      {revealToken && <TokenRevealModal info={revealToken} onClose={() => setRevealToken(null)} />}
      <AdoptSessionModalHost />
      <BotMemoryDrawerHost />
      <BotSuggestionsDrawerHost />
      <BotAvatarModalHost
        onCreateBot={({ hostId, name, avatar, tool, model, effort, onStarted }) =>
          newBot(hostId, tool, { name, avatar, model, effort, strictHost: true, onStarted })
        }
      />
    </>
  );
}

function botHostIcon(kind?: string): 'laptop' | 'cloud' | 'server' {
  return kind === 'local' ? 'laptop' : kind === 'relay' || kind === 'proxy' ? 'cloud' : 'server';
}

/** Single unified Bots sidebar section aggregating all connected hosts with Bots enabled (local first). */
export function BotsSections({ filter = '' }: { filter?: string }) {
  useLang();
  const byHost = useBots((s) => s.byHost);
  const hosts = useStore((s) => s.hosts);
  const view = useStore((s) => s.view);
  const [collapsed, setCollapsed] = useState<boolean>(() => lsGet('collapse-bots', false));

  const hostNameOf = (hid: string) => hosts.find((h) => h.config.id === hid)?.config.name ?? hid;
  const hostIconOf = (hid: string) => {
    const kind = hosts.find((h) => h.config.id === hid)?.config.kind ?? (hid === 'local' ? 'local' : 'ssh');
    return botHostIcon(kind);
  };

  const orderedHosts = Object.keys(byHost).sort((a, b) => {
    if (a === 'local') return -1;
    if (b === 'local') return 1;
    return hostNameOf(a).localeCompare(hostNameOf(b)) || a.localeCompare(b);
  });
  if (orderedHosts.length === 0) return null;

  const loadedHosts = orderedHosts.filter((hid) => byHost[hid]?.list !== null);
  const failedHosts = orderedHosts.filter((hid) => !byHost[hid]?.list && byHost[hid]?.error);
  const actionHosts = loadedHosts.length > 0 ? loadedHosts : orderedHosts;

  const allItems: { hostId: string; hostName: string; bot: BotEntry }[] = [];
  for (const hid of orderedHosts) {
    const hName = hostNameOf(hid);
    for (const bot of byHost[hid]?.list ?? []) {
      allItems.push({ hostId: hid, hostName: hName, bot });
    }
  }

  const q = filter.trim();
  const shown = q
    ? allItems.filter(
        ({ hostId, hostName, bot }) =>
          fuzzyScore(bot.config.name, q) >= 0 ||
          (hostId !== 'local' && fuzzyScore(hostName, q) >= 0) ||
          bot.tasks.some((x) => fuzzyScore(`${x.title} ${x.cwd}`, q) >= 0),
      )
    : allItems;
  if (q && shown.length === 0) return null;

  const toggle = () => {
    lsSet('collapse-bots', !collapsed);
    setCollapsed(!collapsed);
  };
  const attn = allItems.reduce((n, item) => n + needsYouCount(item.bot), 0);
  const inConnectors = view.kind === 'connectors';

  return (
    <div className="host-block bots-block">
      <div className="host-head">
        <button className="host-name" onClick={toggle} title={t('botsSectionHint')}>
          <span className="host-icon">
            <Icon name="bot" size={13} />
          </span>
          <span className="truncate">{t('bots')}</span>
          {collapsed && !q && attn > 0 && <span className="pill pill-attn">{attn}</span>}
          <span className={`chev ${collapsed && !q ? '' : 'open'}`}>
            <Icon name="chevron" size={12} />
          </span>
        </button>
        {loadedHosts.length > 0 && (
          <>
            <button
              className={`host-act ${inConnectors ? 'active' : ''}`}
              title={t('plugins')}
              onClick={(e) => {
                if (actionHosts.length <= 1) {
                  navigate({ kind: 'connectors', src: actionHosts[0] ?? 'local' });
                  return;
                }
                const r = e.currentTarget.getBoundingClientRect();
                openMenu(
                  { clientX: r.left, clientY: r.bottom + 4 },
                  actionHosts.map((hid) => ({
                    label: hostNameOf(hid),
                    icon: hostIconOf(hid),
                    active: inConnectors && normSrc(view.src) === hid,
                    hint: hid === 'local' ? t('defaultTag') : undefined,
                    run: () => navigate({ kind: 'connectors', src: hid }),
                  })),
                );
              }}
            >
              <Icon name="plug" size={14} />
            </button>
            <button
              className="host-act"
              title={t('newBot')}
              onClick={() => requestCreateBot(actionHosts[0] ?? 'local')}
            >
              <Icon name="plus" size={15} />
            </button>
          </>
        )}
      </div>
      {(!collapsed || !!q) && (
        <div className="host-body">
          {shown.map(({ hostId, hostName, bot }) => (
            <BotBlock
              key={`${hostId}/${bot.config.id}`}
              b={bot}
              src={hostId}
              hostLabel={hostId !== 'local' ? hostName : undefined}
              filter={filter}
            />
          ))}
          {!q && allItems.length === 0 && loadedHosts.length > 0 && failedHosts.length === 0 && (
            <div className="muted small pad-x">{t('noBotsYet')}</div>
          )}
          {!q &&
            failedHosts.length > 0 &&
            failedHosts.map((hid) => (
              <div key={hid} className="muted small pad-x">
                {orderedHosts.length > 1 ? `${hostNameOf(hid)}: ` : ''}
                {t('desktopUnreachable', { error: byHost[hid]?.error ?? '' })}{' '}
                <button className="link-btn small" onClick={() => refreshBots(hid)}>
                  {t('refresh')}
                </button>
              </div>
            ))}
        </div>
      )}
    </div>
  );
}

/** Dedicated secondary-drawer pane when the Bots scope is selected on the left App Rail. */
export function BotsDrawerPane({
  filter,
  onFilterChange,
  onSearchMessages,
  onOpenPalette,
  modKey,
}: {
  filter: string;
  onFilterChange: (v: string) => void;
  onSearchMessages: () => void;
  onOpenPalette: () => void;
  modKey: string;
}) {
  useLang();
  const ts = getT('sidebar');
  const byHost = useBots((s) => s.byHost);
  const hosts = useStore((s) => s.hosts);
  const view = useStore((s) => s.view);
  const [statusTab, setStatusTab] = useState<'all' | 'running' | 'pending'>('all');

  const hostNameOf = (hid: string) => hosts.find((h) => h.config.id === hid)?.config.name ?? hid;
  const hostIconOf = (hid: string) => {
    const kind = hosts.find((h) => h.config.id === hid)?.config.kind ?? (hid === 'local' ? 'local' : 'ssh');
    return botHostIcon(kind);
  };

  const orderedHosts = Object.keys(byHost).sort((a, b) => {
    if (a === 'local') return -1;
    if (b === 'local') return 1;
    return hostNameOf(a).localeCompare(hostNameOf(b)) || a.localeCompare(b);
  });

  const loadedHosts = orderedHosts.filter((hid) => byHost[hid]?.list !== null);
  const failedHosts = orderedHosts.filter((hid) => !byHost[hid]?.list && byHost[hid]?.error);
  const actionHosts = loadedHosts.length > 0 ? loadedHosts : orderedHosts;

  const allItems: { hostId: string; hostName: string; bot: BotEntry }[] = [];
  for (const hid of orderedHosts) {
    const hName = hostNameOf(hid);
    for (const bot of byHost[hid]?.list ?? []) {
      allItems.push({ hostId: hid, hostName: hName, bot });
    }
  }

  const isRunningBot = (b: BotEntry) =>
    botDot(b) === 'busy' || b.tasks.some((x) => x.state === 'working' || x.state === 'reviewing');
  const isPendingBot = (b: BotEntry) =>
    needsYouCount(b) > 0 || botDot(b) === 'err' || b.tasks.some((x) => x.state === 'needsYou' || x.state === 'failed');

  const runningCount = allItems.filter((x) => isRunningBot(x.bot)).length;
  const pendingCount = allItems.filter((x) => isPendingBot(x.bot)).length;

  const q = filter.trim();
  const shown = allItems.filter(({ hostId, hostName, bot }) => {
    if (statusTab === 'running' && !isRunningBot(bot)) return false;
    if (statusTab === 'pending' && !isPendingBot(bot)) return false;
    if (!q) return true;
    return (
      fuzzyScore(bot.config.name, q) >= 0 ||
      (hostId !== 'local' && fuzzyScore(hostName, q) >= 0) ||
      bot.tasks.some((x) => fuzzyScore(`${x.title} ${x.cwd}`, q) >= 0)
    );
  });

  const inConnectors = view.kind === 'connectors';

  return (
    <>
      <div className="scope-head">
        <div className="scope-head-main">
          <div className="scope-title">
            <span className="truncate">{t('bots')}</span>
          </div>
          <div className="scope-sub truncate">
            {ts('botsScopeSubtitle', { bots: allItems.length, hosts: loadedHosts.length })}
          </div>
        </div>
        {loadedHosts.length > 0 && (
          <div className="scope-acts">
            <button
              type="button"
              className={`host-act ${inConnectors ? 'active' : ''}`}
              title={t('plugins')}
              onClick={(e) => {
                if (actionHosts.length <= 1) {
                  navigate({ kind: 'connectors', src: actionHosts[0] ?? 'local' });
                  return;
                }
                const r = e.currentTarget.getBoundingClientRect();
                openMenu(
                  { clientX: r.left, clientY: r.bottom + 4 },
                  actionHosts.map((hid) => ({
                    label: hostNameOf(hid),
                    icon: hostIconOf(hid),
                    active: inConnectors && normSrc(view.src) === hid,
                    hint: hid === 'local' ? t('defaultTag') : undefined,
                    run: () => navigate({ kind: 'connectors', src: hid }),
                  })),
                );
              }}
            >
              <Icon name="plug" size={14} />
            </button>
            <button
              type="button"
              className="host-act"
              title={t('newBot')}
              onClick={() => requestCreateBot(actionHosts[0] ?? 'local')}
            >
              <Icon name="plus" size={15} />
            </button>
          </div>
        )}
      </div>

      <div className="side-search">
        <Icon name="search" size={14} />
        <input
          value={filter}
          placeholder={ts('filterBotsPlaceholder')}
          onChange={(e) => onFilterChange(e.target.value)}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (e.key === 'Escape') onFilterChange('');
            if (e.key === 'Enter' && filter.trim()) onSearchMessages();
          }}
        />
        {filter ? (
          <button type="button" className="icon-btn" title={ts('clear')} onClick={() => onFilterChange('')}>
            <Icon name="x" size={13} />
          </button>
        ) : (
          <button
            type="button"
            className="kbd-btn hide-mobile"
            title={ts('commandPaletteJumpToSession')}
            onClick={onOpenPalette}
          >
            {modKey === '⌘' ? '⌘K' : `${modKey}+K`}
          </button>
        )}
      </div>

      <div className="side-status-seg" role="tablist" aria-label={ts('filterStatusAria')}>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'all'}
          className={statusTab === 'all' ? 'active' : ''}
          onClick={() => setStatusTab('all')}
        >
          <span>{ts('statusAll')}</span>
          <span className="seg-cnt">{allItems.length}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'running'}
          className={statusTab === 'running' ? 'active' : ''}
          onClick={() => setStatusTab('running')}
        >
          <span>{ts('statusRunning')}</span>
          <span className="seg-cnt">{runningCount}</span>
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={statusTab === 'pending'}
          className={statusTab === 'pending' ? 'active' : ''}
          onClick={() => setStatusTab('pending')}
        >
          <span>{ts('statusPending')}</span>
          <span className="seg-cnt">{pendingCount}</span>
        </button>
      </div>

      <div className="hosts-scroll">
        {shown.map(({ hostId, hostName, bot }) => (
          <BotBlock
            key={`${hostId}/${bot.config.id}`}
            b={bot}
            src={hostId}
            hostLabel={hostId !== 'local' ? hostName : undefined}
            filter={filter}
          />
        ))}
        {!q && statusTab === 'all' && allItems.length === 0 && loadedHosts.length > 0 && failedHosts.length === 0 && (
          <div className="muted small pad-x">{t('noBotsYet')}</div>
        )}
        {(q || statusTab !== 'all') && shown.length === 0 && (
          <div className="muted small pad-x">{ts('noMatchingSessions')}</div>
        )}
        {!q &&
          failedHosts.length > 0 &&
          failedHosts.map((hid) => (
            <div key={hid} className="muted small pad-x">
              {orderedHosts.length > 1 ? `${hostNameOf(hid)}: ` : ''}
              {t('desktopUnreachable', { error: byHost[hid]?.error ?? '' })}{' '}
              <button type="button" className="link-btn small" onClick={() => refreshBots(hid)}>
                {t('refresh')}
              </button>
            </div>
          ))}
      </div>
    </>
  );
}
