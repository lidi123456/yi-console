import { ChatMarkdown } from './ChatMarkdown';
import { ChatMediaCard } from './ChatMediaCard';
import { extractUserMediaPaths } from '../embedMarkdown';
import { Fragment, createContext, memo, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { isImeComposing, isPrimaryMod } from '../keyboard';
import { ENGINE_ORIGIN, EngineNote, OWNER_SYNC_ORIGIN, splitLeadingEngineBlocks, summarizeEngineText } from './EngineNote';
import { parseScheduleMessage, SCHEDULE_ORIGIN } from '../scheduleMessage';
import { ContextRefBar } from './ContextRefBar';
import { addContextRefToChat, parseContextMessage } from '../contextRefs';
import { ChatSearchBar } from './ChatSearchBar';
import { getActiveFocusElement, getActivePaneOwner, initPaneFocusTracking, isSecondaryPaneEl } from '../paneFocus';
import { RewindPopover, type RewindTarget } from './RewindPopover';
import { SelectionQuoteBar } from './SelectionQuoteBar';
import { parseFindingFollowUp } from '../reviewState';
import { type ImgCtx } from '../chatImages';
import { sessionImageCache } from '../imageCache';
import { getT, trErr, trKey, useLang } from '../i18n';
import { rpcErrorDetail, rpcErrorKey, rpcErrorMessage, type ErrorDetail } from '../rpcError';
import { rpc } from '../transport';
import { agentCaps, sessionToolLabel as formatSessionToolLabel, TOOL_LABEL, type BotInteractionEvent, type ConsoleActionEvent, type FileDiff, type HostStatus, type HubEvent, type ImageRef, type MemoryEntry, type MemoryEvent, type MemoryListResponse, type PermissionOption, type PlanEntry, type Question, type QuestionAnswer, type SessionInfo, type TurnCheckpoint, type Usage } from '../types';
import { isMobile } from '../util';
import { flushPendingTableFits } from '../tableEnhance';
import { isToolFailed, parseOutput } from '../toolOutput';
import { writeClipboard } from '../clipboard';
import {
  MAX_STICK_CHAT_LIMIT,
  captureChatScrollSnapshot,
  deleteChatScrollState,
  getChatScrollState,
  onChatScrollToBottom,
  resolveRestoredScrollTop,
  setChatScrollState,
  type ChatScrollSnapshot,
} from '../chatScrollState';
import {
  earliestLiveStartLocal,
  liveIdMatches,
  resolveChatSyncState,
  resolveWaitingSince,
  serverTsToLocal,
  type ChatSyncPhase,
  type ChatSyncState,
  type LiveSegmentMeta,
} from '../sessionStream';
import { mergeAnchoredLiveItems, partitionLiveSegments } from '../chatLivePlacement';
import { errorToast, getHostClockOffset, navigate, openFileInPanel, skey, toast, useStore } from '../store';
import { extractNoteArtifactMeta, type NoteArtifactCardMeta } from '../chatNoteParse';
import { noteTabPath } from '../noteTabPath';
import { BotInteractionCard, BotMemoryReceiptRow, ConnectorOfferCard, interactionRowToEvent } from './BotChatCards';
import { TaskQuestionCard, fallbackReadyTasks, pendingInteractions, questionTasks } from './BotsSection';
import { taskReadyRowToEvent } from '../botPending';
import { normSrc, useBots } from '../bots';
import { unmapHost } from '../bots';
import { effectiveNotesSrc, openQuickCapture } from '../notes';
import { handoffSession } from './SessionActions';
import { MemoryEditorModal, type MemoryEditorInit } from './MemoryView';
import { countDiffLines } from '../diffLines';
import { DiffView } from './DiffView';
import { openImage } from './Lightbox';
import { imageMenu } from './ImageMenu';
import { openMenu } from './Overlay';
import { Icon, StatusSpinner } from './Icon';
import { openSubagentInspector } from '../subagentTab';
import { isSendMessageTool, resolveToolSubagentId } from '../subagentTaskId';

const SubagentCtx = createContext<{ hostId?: string; sessionId?: string; tool?: SessionInfo['tool']; inSubagentView?: boolean }>({});
import { asyncAnswer, asyncAnswers, QuestionCard } from './QuestionCard';
import { isPlanTool, PlanTracker, viewEntries, type PlanState } from '../plan';
import { limitHead, limitOutcome, limitResumeAt, type LimitEvent } from '../limit';
import { createCompactTracker, isCompactLive, isCompactingAtTail } from '../compactTimeline';
import {
  applyGatewayEvent,
  browserToolName,
  claimEarlyGatewayForTool,
  desktopToolName,
  type GatewayEvent,
  type PendingGateway,
} from '../gatewayFold';

const t = getT('chatView');
const tBots = getT('bots');

type Item =
  | { k: 'desktop'; key: string; seq?: number; ev: GatewayEvent }
  | { k: 'user'; key: string; seq: number; text: string; ts: number; images: ImageRef[]; origin?: string }
  | { k: 'text'; key: string; seq?: number; ts?: number; text: string; id?: string; ask?: AsyncAsk; streaming?: boolean; truncated?: boolean }
  | { k: 'thinking'; key: string; seq?: number; ts?: number; text: string; streaming?: boolean; truncated?: boolean }
  | {
      k: 'tool';
      key: string;
      seq?: number;
      /** The tool call id */
      id: string;
      ts: number;
      name: string;
      title: string;
      input: unknown;
      diffs: FileDiff[];
      result?: { output: string; isError: boolean };
      /** The gateway's record of this desktop tool call: status and screenshots */
      desktop?: GatewayEvent;
    }
  | {
      k: 'perm';
      key: string;
      seq?: number;
      requestId: string;
      title: string;
      titleDetail?: ErrorDetail | null;
      toolName: string;
      input: unknown;
      options: PermissionOption[];
      resolved?: string;
      questions?: Question[];
      answers?: QuestionAnswer[];
    }
  | { k: 'plan'; key: string; seq?: number; plan: PlanState }
  | { k: 'note'; key: string; seq?: number; text: string; tone: 'err' | 'muted'; retry?: boolean }
  | { k: 'bgdone'; key: string; seq?: number; status: 'done' | 'failed' | 'stopped' | 'other'; label: string; what: string; subagent?: boolean; taskId?: string }
  | { k: 'compact'; key: string; seq?: number; ev: HubEvent & { kind: 'compact' } }
  /** One usage-limit episode: the hit plus the latest decision about the automatic continue */
  | { k: 'limit'; key: string; seq?: number; hit?: LimitEvent; last: LimitEvent }
  | { k: 'handoff'; key: string; ev: HubEvent & { kind: 'handoff' } }
  | { k: 'account_switched'; key: string; ev: HubEvent & { kind: 'account_switched' } }
  | { k: 'memory'; key: string; ev: HubEvent & { kind: 'memory' } }
  | { k: 'console_action'; key: string; seq?: number; ev: ConsoleActionEvent }
  | { k: 'connector_offer'; key: string; ev: HubEvent & { kind: 'connector_offer' } }
  | { k: 'bot_memory_receipt'; key: string; ev: HubEvent & { kind: 'bot_memory_receipt' } }
  | { k: 'bot_interaction'; key: string; seq?: number; ev: BotInteractionEvent }
  | {
      k: 'turn';
      key: string;
      seq: number;
      ms: number | null;
      ts: number;
      usage: Usage | null;
      tools: number;
      model?: string | null;
      reason?: string;
      text: string;
    };

/** Texts of a gateway event, from the namespace of its gateway (literal calls, so i18n:check sees every key) */
function gatewayText(ev: GatewayEvent) {
  const seconds = (ev.durationMs / 1000).toFixed(1);
  if (ev.kind === 'browser_use') {
    const tx = getT('browserUse');
    return {
      notes: { enable: tx('noteEnabled'), pause: tx('notePaused'), resume: tx('noteResumed'), stop: tx('noteStopped'), disable: tx('noteStopped'), headed: tx('noteHeaded'), headless: tx('noteHeadless') } as Record<string, string>,
      status: { running: tx('running'), completed: tx('completed'), failed: tx('failed'), control: tx('control'), unverified: tx('unverified'), interrupted: tx('interrupted') } as Record<string, string>,
      action: tx('action', { tool: ev.tool }),
      elapsed: tx('elapsed', { seconds }),
    };
  }
  const tx = getT('computerUse');
  return {
    notes: { enable: tx('noteEnabled'), pause: tx('notePaused'), resume: tx('noteResumed'), stop: tx('noteStopped'), disable: tx('noteStopped') } as Record<string, string>,
    status: { running: tx('running'), completed: tx('completed'), failed: tx('failed'), control: tx('control'), unverified: tx('unverified'), interrupted: tx('interrupted'), stopped: tx('stopped') } as Record<string, string>,
    action: tx('action', { tool: ev.tool }),
    elapsed: tx('elapsed', { seconds }),
  };
}

function desktopControlText(ev: GatewayEvent) {
  const x = gatewayText(ev);
  return x.notes[ev.tool] ?? x.status.control;
}

/** Host and session for screenshots inside tool rows */
const DesktopCtx = createContext<{ hostId: string; sessionId: string } | null>(null);

function DesktopShots({ ev }: { ev: GatewayEvent }) {
  const ctx = useContext(DesktopCtx);
  if (!ev.images?.length || !ctx) return null;
  return <div className="computer-use-images">{ev.images.map((img) => <MsgImage key={img.id} hostId={ctx.hostId} sessionId={ctx.sessionId} img={img} />)}</div>;
}

/** Status worth flagging on a desktop tool row; a plain return is not proof, so "unverified" is shown too */
function desktopStatus(ev?: GatewayEvent) {
  if (!ev) return null;
  const tx = getT('computerUse');
  if (ev.status === 'unverified') return tx('unverified');
  if (ev.status === 'interrupted') return tx('interrupted');
  if (ev.status === 'stopped') return tx('stopped');
  return null;
}

/** hideCompactCmd: when the tool reports compaction progress (Claude, Codex, Cursor's emulated one, Antigravity), don't show the user's "/compact" bubble */
function buildItems(events: HubEvent[], hideCompactCmd = false, allowPostTurnCompact = false): { items: Item[]; activeCompactKey: string | null } {
  const items: Item[] = [];
  const compact = createCompactTracker(allowPostTurnCompact);
  const tools = new Map<string, Item & { k: 'tool' }>();
  const desktopTools = new Map<string, Item & { k: 'tool' }>();
  // Gateway actions that started or settled before their tool row arrived (preserving first-seen order within a turn)
  const earlyGateways: PendingGateway[] = [];
  const perms = new Map<string, Item & { k: 'perm' }>();
  const consoleActions = new Map<string, Item & { k: 'console_action' }>();
  const botInteractions = new Map<string, Item & { k: 'bot_interaction' }>();
  let planIdx = -1;
  const adjustPlanIdx = (removedIdx: number) => {
    if (planIdx > removedIdx) planIdx--;
    else if (planIdx === removedIdx) planIdx = -1;
  };
  const planner = new PlanTracker();
  // The current turn: starts at the first user message after the previous turn ended
  let turnStart: number | null = null;
  let turnUsage: Usage | null = null;
  let turnTools = 0;
  let turnTexts: string[] = [];
  let exitNote: Extract<Item, { k: 'note' }> | null = null;
  let openAsk: AsyncAsk | null = null;
  for (const e of events) {
    const key = `e${e.seq}`;
    // Keep only the latest task list, positioned at its last update; if the list is cleared, keep the previous one
    if (planner.feed(e) && planner.plan) {
      if (planIdx >= 0) items.splice(planIdx, 1);
      items.push({ k: 'plan', key: `p${e.seq}`, seq: e.seq, plan: planner.plan });
      planIdx = items.length - 1;
    }
    switch (e.kind) {
      case 'computer_use':
      case 'browser_use': {
        if (e.status === 'control') {
          items.push({ k: 'note', key: `desktop-${e.actionId}`, seq: e.seq, tone: 'muted', text: desktopControlText(e) });
          break;
        }
        // A desktop action is the AI tool's own MCP call seen from the gateway: fold it into that tool row
        // as an ordinary tool step. Match by server and tool name first; otherwise take the
        // latest call of this turn still waiting for its result, since the gateway action runs inside it
        // (CodeBuddy calls MCP tools through a DeferExecuteTool wrapper whose name and input don't say which).
        // Unmatched ones wait in earlyGateways (and render standalone once settled/with screenshots) until a matching tool_call arrives.
        applyGatewayEvent<Item & { k: 'tool' }>(items, earlyGateways, desktopTools, e, adjustPlanIdx);
        break;
      }
      case 'user_message':
        // The first human message after an async question is its answer (never engine or unattended schedule triggers)
        if (openAsk && e.origin !== ENGINE_ORIGIN && e.origin !== SCHEDULE_ORIGIN) {
          openAsk.answer = e.text;
          openAsk = null;
        }
        if (!(hideCompactCmd && e.text.trim() === '/compact')) {
          items.push({ k: 'user', key, seq: e.seq, text: e.text, ts: e.ts, images: e.images ?? [], origin: e.origin });
        }
        turnStart ??= e.ts;
        break;
      case 'assistant_text':
        items.push({ k: 'text', key, seq: e.seq, ts: e.ts, text: e.text, id: e.id });
        turnTexts.push(e.text);
        break;
      case 'async_question': {
        // Attach to the reply it came with: the answered card replaces that reply in the timeline.
        // Parameter order matters: `e.id` is the base itemId, while `x.id` may carry a `:sealN` suffix.
        let it: (Item & { k: 'text' }) | undefined;
        for (let i = items.length - 1; i >= 0 && !it; i--) {
          const x = items[i];
          if (x.k === 'text' && !!e.id && !!x.id && liveIdMatches(e.id, x.id)) it = x;
        }
        const ask: AsyncAsk = { id: e.id, questions: e.questions };
        if (it) it.ask = ask;
        else items.push({ k: 'text', key, seq: e.seq, ts: e.ts, text: e.questions.map((q) => q.question).join('\n\n'), id: e.id, ask });
        openAsk = ask;
        break;
      }
      case 'thinking':
        items.push({ k: 'thinking', key, seq: e.seq, ts: e.ts, text: e.text });
        break;
      case 'tool_call': {
        const old = tools.get(e.id);
        if (old) {
          old.title = e.title || old.title;
          old.input = e.input ?? old.input;
          if (e.diffs?.length) old.diffs = e.diffs;
          if (!old.desktop) claimEarlyGatewayForTool(items, earlyGateways, desktopTools, old, adjustPlanIdx);
        } else {
          const it: Item & { k: 'tool' } = {
            k: 'tool',
            key,
            seq: e.seq,
            id: e.id,
            ts: e.ts,
            name: e.name,
            title: e.title,
            input: e.input,
            diffs: e.diffs ?? [],
          };
          tools.set(e.id, it);
          items.push(it);
          turnTools++;
          claimEarlyGatewayForTool(items, earlyGateways, desktopTools, it, adjustPlanIdx);
        }
        break;
      }
      case 'tool_result': {
        const t = tools.get(e.id);
        if (t) t.result = { output: e.output, isError: e.isError };
        break;
      }
      case 'permission_request': {
        const it: Item & { k: 'perm' } = {
          k: 'perm',
          key,
          seq: e.seq,
          requestId: e.requestId,
          title: e.title,
          titleDetail: e.titleDetail,
          toolName: e.toolName,
          input: e.input,
          options: e.options,
          questions: e.questions,
        };
        perms.set(e.requestId, it);
        items.push(it);
        break;
      }
      case 'permission_resolved': {
        const p = perms.get(e.requestId);
        if (p) {
          p.resolved = e.optionId;
          p.answers = e.answers;
        }
        break;
      }
      case 'error':
        items.push({ k: 'note', key, seq: e.seq, text: trErr(e.message, e.detail), tone: 'err' });
        break;
      case 'system': {
        const d = e.detail;
        if (
          d &&
          (d.key === 'bgTask.completed' ||
            d.key === 'bgTask.failed' ||
            d.key === 'bgTask.stopped' ||
            d.key === 'bgTask.other')
        ) {
          const s =
            d.key === 'bgTask.completed'
              ? 'done'
              : d.key === 'bgTask.failed'
                ? 'failed'
                : d.key === 'bgTask.stopped'
                  ? 'stopped'
                  : 'other';
          const sub = Boolean(d.params?.subagent);
          const rawStatus = typeof d.params?.status === 'string' ? d.params.status.trim() : '';
          const label =
            s === 'done'
              ? t(sub ? 'subagentTaskDone' : 'backgroundTaskDone')
              : s === 'failed'
                ? t(sub ? 'subagentTaskFailed' : 'backgroundTaskFailed')
                : s === 'stopped'
                  ? t(sub ? 'subagentTaskStopped' : 'backgroundTaskStopped')
                  : t('backgroundTask', { v: rawStatus });
          const rawWhat = typeof d.params?.what === 'string' ? d.params.what : e.text;
          const what = rawWhat.replace(/\s+/g, ' ').trim();
          const taskId = typeof d.params?.taskId === 'string' && d.params.taskId.trim() ? d.params.taskId.trim() : undefined;
          items.push({ k: 'bgdone', key, seq: e.seq, status: s, label, what, subagent: sub, taskId });
        } else {
          // Fallback for events without structured detail (English format)
          const bg = /^Background task\s+(completed|failed|stopped|\S+?):\s*([\s\S]*)$/.exec(e.text.trim());
          if (bg) {
            const s =
              bg[1] === 'completed'
                ? 'done'
                : bg[1] === 'failed'
                  ? 'failed'
                  : bg[1] === 'stopped'
                    ? 'stopped'
                    : 'other';
            const sub = /^subagent /.test(bg[2]);
            const label =
              s === 'done'
                ? t(sub ? 'subagentTaskDone' : 'backgroundTaskDone')
                : s === 'failed'
                  ? t(sub ? 'subagentTaskFailed' : 'backgroundTaskFailed')
                  : s === 'stopped'
                    ? t(sub ? 'subagentTaskStopped' : 'backgroundTaskStopped')
                    : t('backgroundTask', { v: bg[1].trim() });
            const what = (sub ? bg[2].replace(/^subagent /, '') : bg[2]).replace(/\s+/g, ' ').trim();
            items.push({ k: 'bgdone', key, seq: e.seq, status: s, label, what });
          } else if (d?.key === 'session.retrying' || d?.key === 'session.retryingGeneric') {
            const text = trErr(e.text, d);
            const prev = items[items.length - 1];
            if (prev && prev.k === 'note' && prev.retry) {
              prev.text = text;
            } else {
              items.push({ k: 'note', key, seq: e.seq, text, tone: 'muted', retry: true });
            }
          } else if (e.text.trim() || d) {
            items.push({ k: 'note', key, seq: e.seq, text: trErr(e.text, d), tone: 'muted' });
          }
        }
        break;
      }
      case 'rate_limit': {
        // Later phases update the line of the last hit in place
        let last: (Item & { k: 'limit' }) | undefined;
        for (let i = items.length - 1; i >= 0 && !last; i--) {
          const x = items[i];
          if (x.k === 'limit') last = x;
          else if (x.k === 'user') break;
        }
        if (e.phase === 'hit' || !last) items.push({ k: 'limit', key, seq: e.seq, hit: e.phase === 'hit' ? e : undefined, last: e });
        else last.last = e;
        break;
      }
      case 'handoff':
        compact.close();
        items.push({ k: 'handoff', key, ev: e });
        break;
      case 'account_switched':
        compact.close();
        items.push({ k: 'account_switched', key, ev: e });
        break;
      case 'memory':
        items.push({ k: 'memory', key, ev: e });
        break;
      case 'connector_offer':
        items.push({ k: 'connector_offer', key, ev: e });
        break;
      case 'bot_memory_receipt':
        items.push({ k: 'bot_memory_receipt', key, ev: e });
        break;
      case 'bot_interaction': {
        const existing = botInteractions.get(e.interactionId);
        if (existing) {
          existing.ev = {
            ...e,
            createdAt: existing.ev.createdAt ?? e.createdAt,
          };
        } else {
          const item: Item & { k: 'bot_interaction' } = { k: 'bot_interaction', key, seq: e.seq, ev: e };
          botInteractions.set(e.interactionId, item);
          items.push(item);
        }
        break;
      }
      case 'console_action': {
        const existing = consoleActions.get(e.confirmId);
        if (existing) {
          existing.ev = e;
        } else {
          const item: Item & { k: 'console_action' } = { k: 'console_action', key, seq: e.seq, ev: e };
          consoleActions.set(e.confirmId, item);
          items.push(item);
        }
        break;
      }
      case 'interrupted':
        compact.close();
        items.push({ k: 'note', key, seq: e.seq, text: t('turnCutOffByRestart'), tone: 'muted' });
        break;
      case 'rewound':
        compact.close();
        items.push({
          k: 'note',
          key,
          seq: e.seq,
          text: e.filesRestored ? t('rewoundTurnWithFiles', { turn: e.turn }) : t('rewoundTurnChatOnly', { turn: e.turn }),
          tone: 'muted',
        });
        break;
      case 'compact': {
        const item = compact.onCompact(key, e);
        if (item) items.push(item);
        break;
      }
      case 'status':
        if (e.status === 'starting' || e.status === 'error' || e.status === 'exited') {
          compact.close();
        }
        // The error for an abnormal process exit: if the process was started again afterwards (session resumed, or auto-restarted on send), turn it into a grey "recovered" line instead of red
        if (e.status === 'error') {
          const last = items[items.length - 1];
          exitNote = last?.k === 'note' && last.tone === 'err' ? last : null;
        } else if (exitNote && e.status !== 'exited') {
          exitNote.tone = 'muted';
          exitNote.text = `${exitNote.text.split('\n')[0]}${t('resumed')}`;
          exitNote = null;
        }
        if (e.status === 'exited') {
          items.push({ k: 'note', key, seq: e.seq, text: t('sessionProcessEndedSendingA'), tone: 'muted' });
        }
        break;
      case 'usage': {
        const u = e.usage;
        const t = (turnUsage ??= { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 });
        t.inputTokens += u.inputTokens;
        t.outputTokens += u.outputTokens;
        t.cacheReadTokens += u.cacheReadTokens;
        t.cacheWriteTokens += u.cacheWriteTokens;
        t.costUsd += u.costUsd;
        t.credits += u.credits;
        break;
      }
      case 'turn_end':
        compact.onTurnEnd(e.stopReason);
        items.push({
          k: 'turn',
          key,
          seq: e.seq,
          ms: turnStart != null ? e.ts - turnStart : null,
          ts: e.ts,
          usage: turnUsage,
          tools: turnTools,
          model: e.model,
          reason: e.stopReason && !NORMAL_END.includes(e.stopReason) ? reasonText(e.stopReason) : undefined,
          text: turnTexts.join('\n\n'),
        });
        turnStart = null;
        turnUsage = null;
        turnTools = 0;
        turnTexts = [];
        break;
    }
  }
  return { items, activeCompactKey: compact.active?.key ?? null };
}

const NORMAL_END = ['end_turn', 'completed', 'stop_sequence'];

/** Copy button with brief checkmark feedback (1.5s), shared by tool detail blocks and approval command blocks */
function InlineCopyBtn({
  text,
  label,
  className = '',
  size = 13,
}: {
  text: string;
  label: string;
  className?: string;
  size?: number;
}) {
  useLang();
  const [copied, setCopied] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(
    () => () => {
      if (timer.current) clearTimeout(timer.current);
    },
    [],
  );
  const title = copied ? t('copied') : label;
  return (
    <button
      type="button"
      className={`inline-copy-btn ${copied ? 'copied' : ''} ${className}`.trim()}
      title={title}
      aria-label={title}
      onClick={async (e) => {
        e.stopPropagation();
        if (!(await writeClipboard(text))) {
          toast(t('copyFailed'), 'error');
          return;
        }
        setCopied(true);
        if (timer.current) clearTimeout(timer.current);
        timer.current = setTimeout(() => setCopied(false), 1500);
      }}
    >
      <Icon name={copied ? 'check' : 'copy'} size={size} />
    </button>
  );
}

/** `<pre>` with a floating copy button positioned outside `<pre>` so manual drag-selection doesn't include it */
function CopyPre({
  text,
  label,
  className,
  children,
}: {
  text: string;
  label: string;
  className?: string;
  children: React.ReactNode;
}) {
  return (
    <div className="copy-pre-wrap">
      {text ? <InlineCopyBtn text={text} label={label} className="copy-float-btn" size={13} /> : null}
      <pre className={className}>{children}</pre>
    </div>
  );
}

/** Mobile-only plain-text selection sheet: clean text with no interactive links or cards, making partial drag-selection easy on phones */
function SelectTextModal({ text, sessionId, onClose }: { text: string; sessionId?: string; onClose: () => void }) {
  useLang();
  useBack(true, onClose);
  const bodyRef = useRef<HTMLDivElement>(null);
  const closeBtn = useRef<HTMLButtonElement>(null);
  const [selected, setSelected] = useState('');
  useLayoutEffect(() => {
    const prev = document.activeElement as HTMLElement | null;
    closeBtn.current?.focus();
    return () => prev?.focus();
  }, []);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || isImeComposing(e)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      onClose();
    };
    const onSel = () => {
      const box = bodyRef.current;
      const s = window.getSelection();
      if (!box || !s || s.isCollapsed) {
        setSelected('');
        return;
      }
      const inBox = (!!s.anchorNode && box.contains(s.anchorNode)) || (!!s.focusNode && box.contains(s.focusNode));
      setSelected(inBox ? s.toString() : '');
    };
    window.addEventListener('keydown', onKey, true);
    document.addEventListener('selectionchange', onSel);
    return () => {
      window.removeEventListener('keydown', onKey, true);
      document.removeEventListener('selectionchange', onSel);
    };
  }, [onClose]);
  return (
    <div className="select-text-modal" role="dialog" aria-modal="true" aria-label={t('selectText')}>
      <div className="select-text-head">
        <button ref={closeBtn} type="button" className="icon-btn" title={t('close')} aria-label={t('close')} onClick={onClose}>
          <Icon name="back" size={18} />
        </button>
        <div className="select-text-titles">
          <strong>{t('selectText')}</strong>
          <span className="muted small">{t('selectTextHint')}</span>
        </div>
        {sessionId && (
          <button
            type="button"
            className="btn small"
            onPointerDown={(e) => e.preventDefault()}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              const payload = selected.trim() || text.trim();
              if (!payload) return;
              addContextRefToChat(
                sessionId,
                {
                  kind: 'quote',
                  path: 'chat',
                  label: getT('composer')('quoteRefBadge'),
                  quoteSource: 'chat',
                  fromLine: 1,
                  toLine: Math.max(1, payload.split(/\r?\n/).length),
                  content: payload,
                },
                { focus: true },
              );
              onClose();
            }}
          >
            <Icon name="quote" size={13} />
            <span>{getT('composer')('quoteToComposer')}</span>
          </button>
        )}
        <button
          type="button"
          className={`btn small ${selected.trim() ? 'primary' : ''}`}
          // Keep the user's text selection intact when tapping the copy button
          onPointerDown={(e) => e.preventDefault()}
          onMouseDown={(e) => e.preventDefault()}
          onClick={async () => {
            const payload = selected.trim() ? selected : text;
            toast((await writeClipboard(payload)) ? t('copied') : t('copyFailed'));
          }}
        >
          <Icon name="copy" size={13} />
          <span>{selected.trim() ? t('copySelection') : t('copyAll')}</span>
        </button>
      </div>
      <div ref={bodyRef} className="select-text-body">
        {text}
      </div>
    </div>
  );
}

function reasonText(r: string) {
  switch (r) {
    case 'interrupted':
      return t('stopInterrupted');
    case 'cancelled':
      return t('stopCancelled');
    case 'max_tokens':
      return t('stopMaxTokens');
    case 'error':
      return t('stopError');
    case 'failed':
      return t('stopFailed');
    case 'refusal':
      return t('stopRefusal');
    default:
      return r;
  }
}

/** Which host and directory images in replies are loaded from (chatImages.ts) */
const ImgContext = createContext<ImgCtx | null>(null);

function Markdown({ text, streaming = false }: { text: string; streaming?: boolean }) {
  const ctx = useContext(ImgContext);
  return <ChatMarkdown text={text} streaming={streaming} ctx={ctx} />;
}

/** The user is selecting text in this element (or is pressing / dragging with mouse or touch) */
function selectingIn(el: HTMLElement | null, pointerDown: boolean) {
  if (!el) return false;
  if (pointerDown) return true;
  const s = window.getSelection();
  if (!s || s.isCollapsed) return false;
  return (!!s.anchorNode && el.contains(s.anchorNode)) || (!!s.focusNode && el.contains(s.focusNode));
}

/** Streaming body: don't refresh while the user is selecting text (or holding touch), otherwise each new chunk redraws the block and breaks selection */
function LiveMarkdown({ text, truncated }: { text: string; truncated?: boolean }) {
  useLang();
  const ref = useRef<HTMLDivElement>(null);
  const latestRef = useRef(text);
  const down = useRef(false);
  const shownRef = useRef(text);
  const frozenRef = useRef<string | null>(null);
  const [wakeTick, setWakeTick] = useState(0);
  const prevWakeRef = useRef(0);
  latestRef.current = text;

  const isSelecting = selectingIn(ref.current, down.current);
  if (isSelecting && frozenRef.current === null) {
    frozenRef.current = shownRef.current;
  } else if (!isSelecting && frozenRef.current !== null) {
    frozenRef.current = null;
  }
  const shown = frozenRef.current ?? text;
  useLayoutEffect(() => {
    shownRef.current = shown;
    if (wakeTick !== prevWakeRef.current) {
      prevWakeRef.current = wakeTick;
      if (ref.current) {
        flushPendingTableFits(ref.current);
        ref.current.dispatchEvent(new Event('yi-content-resize', { bubbles: true }));
      }
    }
  });

  useEffect(() => {
    const sync = () => {
      const sel = selectingIn(ref.current, down.current);
      if (sel) {
        if (frozenRef.current === null) frozenRef.current = shownRef.current;
      } else if (frozenRef.current !== null) {
        const wasFrozen = frozenRef.current;
        frozenRef.current = null;
        if (wasFrozen !== latestRef.current) setWakeTick((n) => n + 1);
      }
    };
    const up = () => {
      down.current = false;
      sync();
    };
    document.addEventListener('selectionchange', sync);
    window.addEventListener('pointerup', up);
    window.addEventListener('pointercancel', up);
    return () => {
      document.removeEventListener('selectionchange', sync);
      window.removeEventListener('pointerup', up);
      window.removeEventListener('pointercancel', up);
    };
  }, []);
  return (
    <div
      ref={ref}
      className={`tl tl-text msg-assistant streaming ${shown !== text ? 'paused' : ''}`}
      onPointerDown={() => {
        down.current = true;
        if (frozenRef.current === null) frozenRef.current = shownRef.current;
      }}
    >
      <span className="tl-dot" />
      {truncated && <div className="muted small">… {t('streamTruncatedNotice')}</div>}
      <Markdown text={shown} streaming />
    </div>
  );
}

/** Tool display names: use Claude Code's names where possible so every tool shares one set */
function toolName(name: string, input?: unknown) {
  const n = name.toLowerCase();
  if (n === 'powershell') return 'PowerShell';
  // MCP calls keep their own name: Claude's mcp__server__tool and Codex's server.tool (the substring guesses below
  // would misread them, e.g. yi_review contains "view", memory_read contains "read")
  if (n === 'toolsearch' || n.startsWith('mcp__') || /^[\w-]+\.[\w-]+$/.test(n)) return name;
  if (['bash', 'shell', 'execute', 'terminal', 'command'].some((x) => n.includes(x))) return 'Bash';
  if (n === 'write' || n === 'fs_write' || n === 'create' || n === 'write_file' || n === 'write_to_file') return 'Write';
  if (['edit', 'patch', 'notebook', 'str_replace', 'replace_file_content', 'sed_file'].some((x) => n.includes(x))) return 'Update';
  // Antigravity: read_url_content / search_web / grep_search / find_by_name / list_dir / subagent tools
  if (n === 'read_url_content') return 'Fetch';
  if (n === 'search_web') return 'Web Search';
  if (n === 'grep_search') return 'Grep';
  if (n === 'find_by_name') return 'Glob';
  if (n === 'list_dir' || n === 'ls' || n === 'list') return 'LS';
  if (['read', 'view'].some((x) => n.includes(x))) return 'Read';
  if (n === 'grep') return 'Grep';
  if (n === 'glob') return 'Glob';
  if (n.includes('websearch') || n.includes('web_search')) return 'Web Search';
  if (['fetch', 'web'].some((x) => n.includes(x))) return 'Fetch';
  if (['search', 'find', 'grep', 'glob'].some((x) => n.includes(x))) return 'Search';
  if (n === 'task' || n === 'agent' || n === 'invoke_subagent' || n === 'dispatch_agent' || n === 'subagent' || n === 'delegate' || n === 'spawn_agent') return 'Task';
  if (n === 'swarm') return 'Task';
  if (n === 'send_message' && input && typeof input === 'object' && ('Recipient' in input || 'recipient' in input)) return 'Task';
  if (n === 'ask_question' || n === 'run ask_question' || n === 'askuserquestion' || n === 'request_user_input' || n === 'question') return 'AskUserQuestion';
  if (n.includes('todo')) return t('todo');
  if (n === 'delete') return 'Delete';
  if (n === 'move') return 'Move';
  if (n === 'think') return 'Think';
  const obj = input && typeof input === 'object' ? (input as Record<string, unknown>) : null;
  if (obj && typeof obj.CommandLine === 'string') return 'Bash';
  return name;
}

type ToolKind = 'bash' | 'read' | 'edit' | 'search' | 'other';
function toolKind(shown: string, it: Item & { k: 'tool' }): ToolKind {
  if (shown === 'Bash' || shown === 'PowerShell') return 'bash';
  if (shown === 'Read' || shown === 'ReviewDiff') return 'read';
  if (shown === 'Update' || shown === 'Write' || shown === 'Delete' || shown === 'Move' || it.diffs.length > 0) return 'edit';
  if (shown === 'Grep' || shown === 'Glob' || shown === 'Search' || shown === 'LS') return 'search';
  return 'other';
}

/** Extract concise summary & readable detail for subagent/task calls (Claude/Codex/Antigravity) */
function formatTaskPrompt(input: unknown): { summary: string; detail: string } {
  if (!input || typeof input !== 'object') return { summary: '', detail: '' };
  const o = input as Record<string, unknown>;
  // Antigravity batch invoke_subagent: { Subagents: [{ TypeName, Role, Prompt }], TaskMode }
  if (Array.isArray(o.Subagents) && o.Subagents.length > 0) {
    const items = o.Subagents.filter((x): x is Record<string, unknown> => !!x && typeof x === 'object');
    const summary = items
      .map((s) => {
        const role = String(s.Role ?? s.TypeName ?? '').trim();
        const prompt = String(s.Prompt ?? '').trim();
        return role ? (prompt ? `[${role}] ${prompt}` : role) : prompt;
      })
      .filter(Boolean)
      .join(' | ');
    const detail = items
      .map((s, i) => {
        const role = String(s.Role ?? '').trim();
        const type = String(s.TypeName ?? '').trim();
        const head = role && type && role !== type ? `${role} (${type})` : role || type || `#${i + 1}`;
        const prompt = String(s.Prompt ?? '').trim();
        return `[${head}]\n${prompt}`.trim();
      })
      .join('\n\n');
    return { summary, detail };
  }
  // Antigravity single invoke_subagent: { TypeName, Role, Prompt }
  if (typeof o.Role === 'string' || typeof o.TypeName === 'string' || typeof o.Prompt === 'string') {
    const role = String(o.Role ?? '').trim();
    const type = String(o.TypeName ?? '').trim();
    const shortRole = role || type;
    const fullRole = role && type && role !== type ? `${role} (${type})` : shortRole;
    const prompt = String(o.Prompt ?? o.prompt ?? o.description ?? '').trim();
    const summary = shortRole ? (prompt ? `[${shortRole}] ${prompt}` : shortRole) : prompt;
    const detail = fullRole ? (prompt ? `[${fullRole}]\n${prompt}` : `[${fullRole}]`) : prompt;
    return { summary, detail };
  }
  // Antigravity send_message: { Recipient, Message }
  if (typeof o.Recipient === 'string' || typeof o.recipient === 'string') {
    const recipient = String(o.Recipient ?? o.recipient ?? '').trim();
    const msg = String(o.Message ?? o.message ?? '').trim();
    const shortId = recipient.slice(0, 8);
    const summary = shortId ? `[→ ${shortId}] ${msg}`.trim() : msg;
    const detail = recipient ? `[→ ${recipient}]\n${msg}`.trim() : msg;
    return { summary, detail };
  }
  // Antigravity swarm: { action, name, brief, tasks }
  if (typeof o.brief === 'string' || typeof o.action === 'string') {
    const action = String(o.action ?? '').trim();
    const name = String(o.name ?? '').trim();
    const brief = String(o.brief ?? '').trim();
    const head = ['swarm', action, name].filter(Boolean).join(' ');
    const summary = brief ? `[${head}] ${brief}` : `[${head}]`;
    const tasks = Array.isArray(o.tasks) ? o.tasks.map((t, i) => `${i + 1}. ${String(t)}`).join('\n') : '';
    const detail = [summary, tasks].filter(Boolean).join('\n');
    return { summary, detail };
  }
  const fallback = String(o.description ?? o.prompt ?? o.task ?? '').trim();
  return { summary: fallback, detail: fallback };
}

/** Extract concise summary & readable detail for question tool calls (Claude/Codex/Cursor/Antigravity) */
function formatQuestionPrompt(input: unknown): { summary: string; detail: string } {
  if (!input || typeof input !== 'object') return { summary: '', detail: '' };
  const qs = (input as { questions?: unknown }).questions;
  if (!Array.isArray(qs) || !qs.length) return { summary: '', detail: '' };
  const items = qs.filter((q): q is Record<string, unknown> => !!q && typeof q === 'object');
  if (!items.length) return { summary: '', detail: '' };
  const first = String(items[0].header ?? items[0].question ?? items[0].prompt ?? '').trim();
  const summary = items.length > 1 && first ? `${first} (+${items.length - 1})` : first;
  const detail = items
    .map((q, i) => {
      const qText = String(q.question ?? q.prompt ?? q.header ?? `#${i + 1}`).trim();
      const opts = Array.isArray(q.options)
        ? q.options
            .map((o) => (typeof o === 'string' ? o : o && typeof o === 'object' ? String((o as Record<string, unknown>).label ?? (o as Record<string, unknown>).text ?? '') : ''))
            .filter(Boolean)
        : [];
      return [qText, ...opts.map((o) => `  - ${o}`)].join('\n');
    })
    .join('\n\n');
  return { summary, detail };
}

/** Tools with no real name show their title as is. Only subagent / question titles (Antigravity's invoke_subagent /
 *  send_message / swarm / ask_question when a replay leaves the name out) are mapped, so other tools' titles stay as the tool wrote them */
function isGenericTool(it: Item & { k: 'tool' }) {
  if ((it.name !== 'other' && it.name !== 'think') || !it.title || reviewToolName(it)) return false;
  const mapped = toolName(it.title, it.input);
  return mapped !== 'Task' && mapped !== 'AskUserQuestion';
}

/** Name shown for a tool call; a generic one maps to Task when its title is a subagent tool */
function shownToolName(it: Item & { k: 'tool' }) {
  const review = reviewToolName(it);
  if (review) return REVIEW_SHOWN[review];
  return isGenericTool(it) ? it.title : toolName((it.name === 'other' || it.name === 'think') && it.title ? it.title : it.name, it.input);
}

/** Subagents' own tool calls: Antigravity's, read from their transcripts (`acp.rs` gives them `agy-sub:` ids), and
 *  Codex's, from their threads' notifications (`codex.rs`, `cx-sub:`) */
const isSubagentTool = (it: Item & { k: 'tool' }) => it.id.startsWith('agy-sub:') || it.id.startsWith('cx-sub:');

/** Key argument in parentheses: paths relative to the working directory; Cursor titles carry prefixes like "Read xxx", strip them to avoid repetition */
const ARG_KEYS = ['command', 'pattern', 'query', 'file_path', 'notebook_path', 'path', 'url', 'description', 'skill', 'prompt', 'toolSummary', 'ImageName', 'Name'];

/** Key argument in parentheses: prefer common fields from the input (Cursor titles start out as just "Read File" / "Terminal"),
 *  then fall back to the title; if the title is a JSON blob, take the first short string */
function toolArg(it: Item & { k: 'tool' }, shown: string, cwd?: string) {
  const review = reviewToolName(it);
  if (review) return reviewToolArg(it, review);
  if (shown === 'Task') {
    const sub = formatTaskPrompt(it.input).summary;
    if (sub) return sub.replace(/\s+/g, ' ');
  }
  if (shown === 'AskUserQuestion') {
    const sub = formatQuestionPrompt(it.input).summary;
    return sub.replace(/\s+/g, ' ');
  }
  const input: Record<string, unknown> = it.input && typeof it.input === 'object' ? { ...(it.input as Record<string, unknown>) } : {};
  // File-editing tools check the path first: Kiro's write also puts the operation type (strReplace / create) in command
  const keys = shown === 'Update' || shown === 'Write' ? ['file_path', 'notebook_path', 'path', ...ARG_KEYS] : ARG_KEYS;
  // Antigravity names its arguments in PascalCase (CommandLine, Path, TargetFile, DirectoryPath, SearchPath…)
  const pascal: Record<string, string[]> = {
    command: ['CommandLine', 'toolSummary'],
    path: ['Path', 'TargetFile', 'AbsolutePath', 'FilePath', 'DirectoryPath', 'SearchPath', 'SearchDirectory'],
    pattern: ['Pattern', 'Query'],
    query: ['Query', 'Pattern'],
    url: ['Url'],
    prompt: ['Prompt', 'Message'],
  };
  for (const [k, aliases] of Object.entries(pascal)) {
    if (input[k] === undefined) {
      const hit = aliases.find((a) => typeof input[a] === 'string' && input[a]);
      if (hit) input[k] = input[hit];
    }
  }
  const key = keys.find((k) => typeof input[k] === 'string' && input[k]);
  const opPath = Array.isArray(input.operations) ? (input.operations[0] as { path?: string } | undefined)?.path : undefined;
  let t = key ? String(input[key]) : opPath || it.title || it.diffs[0]?.path || '';
  // Codex commands come wrapped in /bin/bash -lc '…'; the title is the unwrapped version
  const bare = it.title.replace(/^`(.*)`$/s, '$1');
  if (key === 'command' && bare && !bare.startsWith('{') && t !== bare && t.includes(bare)) t = bare;
  if (!key && t.startsWith('{')) t = (Object.values(input).find((v) => typeof v === 'string' && v.length < 200) as string) ?? t;
  const low = t.toLowerCase();
  for (const w of [shown, it.name]) if (w && low.startsWith(w.toLowerCase() + ' ')) t = t.slice(w.length + 1);
  t = t.replace(/^(Reading|Running:?|Searching for|Writing|Editing|Executing)\s+/, '').replace(/^`(.*)`$/s, '$1').replace(/^"(.*?)"?$/s, '$1').replace(/\s+/g, ' ');
  if (cwd) {
    const base = cwd.replace(/[\\/]+$/, '');
    if (base) {
      const esc = base.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      t = t.replace(new RegExp(esc + '[\\\\/]', 'g'), '').replace(new RegExp(esc + '(?=$|[\\s"\'])', 'g'), '.');
    }
  }
  return t;
}

function formatToolInput(it: Item & { k: 'tool' }, kind: string, shown: string): string {
  const inputObj = it.input && typeof it.input === 'object' ? (it.input as { command?: unknown; CommandLine?: unknown }) : undefined;
  const bashCmd = kind === 'bash' ? inputObj?.command ?? inputObj?.CommandLine : undefined;
  if (typeof bashCmd === 'string') return bashCmd;
  const taskDetail =
    shown === 'Task'
      ? formatTaskPrompt(it.input).detail
      : shown === 'AskUserQuestion'
        ? formatQuestionPrompt(it.input).detail
        : '';
  if (taskDetail) return taskDetail;
  const rawInput =
    it.input && typeof it.input === 'object' && !Array.isArray(it.input) && '_yiTaskId' in (it.input as Record<string, unknown>)
      ? Object.fromEntries(Object.entries(it.input as Record<string, unknown>).filter(([k]) => k !== '_yiTaskId'))
      : it.input;
  if (rawInput === undefined || rawInput === null) return '';
  if (typeof rawInput === 'string') return rawInput;
  if (typeof rawInput === 'object' && !Array.isArray(rawInput) && Object.keys(rawInput as Record<string, unknown>).length === 0) {
    return '';
  }
  return JSON.stringify(rawInput, null, 2);
}

const ktok = (n: number) => (n >= 1000 ? `${(n / 1000).toFixed(n >= 10000 ? 0 : 1)}k` : String(n));

/** Usage limit line in the timeline; the countdown and buttons live in `LimitDock` above the input box */
function LimitNote({ it, live, hostId, info }: { it: Extract<Item, { k: 'limit' }>; live: boolean; hostId?: string; info?: SessionInfo }) {
  useLang();
  const connected = useStore((s) => !!hostId && s.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');
  const [busy, setBusy] = useState(false);
  const resets = it.last.resetsAt ?? it.hit?.resetsAt;
  const tail = limitOutcome(it.last, live);
  const ok = it.last.phase === 'resumed';
  const isPausedRepeated = it.last.phase === 'skipped' && it.last.reason === 'repeated';
  const isCancelledUser = it.last.phase === 'cancelled' && it.last.reason === 'user';
  const watchTime = live && !!info && !info.autoResume && (isPausedRepeated || isCancelledUser);
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!watchTime) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 10_000);
    return () => clearInterval(timer);
  }, [watchTime, resets]);
  const busySession = info && (info.status === 'running' || info.status === 'starting' || info.status === 'waiting-permission');
  const resumeAt = limitResumeAt(resets);
  const alreadyReset = resumeAt != null && now >= resumeAt;
  const canRestore =
    live &&
    !!hostId &&
    !!info &&
    !info.autoResume &&
    !busySession &&
    info.mode === 'structured' &&
    (isPausedRepeated || (isCancelledUser && resumeAt != null && now < resumeAt));
  // The latest limit with no automatic continue pending (that one has the button in LimitDock): offer another tool.
  // Not after it was handed off already, or the user carried on in this session
  const settled =
    ok ||
    (it.last.phase === 'cancelled' &&
      (it.last.reason === 'handoff' ||
        it.last.reason === 'manual' ||
        it.last.reason === 'account_switched' ||
        it.last.reason === 'rate_limit_failover'));
  const offer = live && !settled && !!hostId && !!info && !info.autoResume && info.mode === 'structured';
  const restore = async () => {
    if (!hostId || !info) return;
    setBusy(true);
    try {
      await rpc(hostId, 'session.autoResume', { sessionId: info.id, action: 'restore' });
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className={`note limit-note ${ok ? 'note-muted' : 'limit-note-warn'}`}>
      <Icon name="clock" size={13} />
      <span>
        {limitHead(it.hit ?? it.last, resets)}
        {tail && t('limitTailSep', { tail })}
      </span>
      {canRestore && (
        <button className="btn small" disabled={!connected || busy} onClick={restore}>
          {isPausedRepeated && alreadyReset ? t('restoreAndContinue') : t('restoreAutoResume')}
        </button>
      )}
      {offer && (
        <button className="btn small" onClick={() => handoffSession(hostId!, info!, { limit: true })}>
          {t('continueInAnotherTool')}
        </button>
      )}
    </div>
  );
}

/** Continue with another tool: in the original session where the work went, in the new one where it came from */
function HandoffNote({ ev, hostId }: { ev: HubEvent & { kind: 'handoff' }; hostId?: string }) {
  const target = useStore((s) => (hostId ? (s.sessions[hostId] ?? []).find((x) => x.id === ev.sessionId) : undefined));
  const hello = useStore((s) => (hostId ? s.hosts.find((h) => h.config.id === hostId)?.status.hello : undefined));
  const agents = hello?.agents;
  const acpAgents = hello?.acpAgents;
  const exists = !!target;
  const tool = target
    ? formatSessionToolLabel(target, acpAgents, agents)
    : formatSessionToolLabel({ agent: ev.agent, tool: ev.tool, acpAgentId: ev.acpAgentId }, acpAgents, agents);
  return (
    <div className="note note-muted handoff-note">
      <Icon name="forward" size={13} />
      <span>{ev.to ? t('handedOffTo', { tool }) : t('tookOverFrom', { tool })}</span>
      {exists && (
        <button className="btn small" onClick={() => navigate({ kind: 'session', hostId: hostId!, sessionId: ev.sessionId })}>
          {ev.to ? t('openNewSession') : t('openOriginalSession')}
        </button>
      )}
    </div>
  );
}

/** Account switch within the same session (manual, host-active change, or automatic rate-limit failover) */
function AccountSwitchedNote({ ev }: { ev: HubEvent & { kind: 'account_switched' } }) {
  const msg =
    ev.reason === 'rate_limit'
      ? ev.fromLabel
        ? t('accountSwitchedLimit', { from: ev.fromLabel, to: ev.toLabel })
        : t('accountSwitchedLimitNoFrom', { to: ev.toLabel })
      : ev.reason === 'host_active'
        ? ev.fromLabel
          ? t('accountSwitchedHost', { from: ev.fromLabel, to: ev.toLabel })
          : t('accountSwitchedHostNoFrom', { to: ev.toLabel })
        : ev.fromLabel
          ? t('accountSwitchedManual', { from: ev.fromLabel, to: ev.toLabel })
          : t('accountSwitchedManualNoFrom', { to: ev.toLabel });
  const ctxKey =
    ev.contextCarried === 'native_resume'
      ? 'accountContextNative'
      : ev.contextCarried === 'summary_injected'
        ? 'accountContextSummary'
        : 'accountContextFresh';
  return (
    <div className="note note-muted handoff-note">
      <Icon name="key" size={13} />
      <span>{msg}</span>
      <span className="acc-badge">{t(ctxKey)}</span>
    </div>
  );
}

/** Context compaction: a spinner while running, replaced in place with the result when done (auto/manual, tokens before/after, duration) */
function CompactNote({ ev, live }: { ev: HubEvent & { kind: 'compact' }; live: boolean }) {
  useLang();
  const active = live && ev.phase === 'start';
  const sinceRef = useRef<number | null>(active ? Date.now() : null);
  if (active && sinceRef.current == null) sinceRef.current = Date.now();
  if (!active && sinceRef.current != null) sinceRef.current = null;
  const now = useNow(active);

  if (ev.phase === 'start') {
    const sec = active ? Math.max(0, Math.floor((now - (sinceRef.current ?? now)) / 1000)) : 0;
    const elapsed =
      sec >= 1
        ? sec >= 60
          ? t('durMinSec', { m: Math.floor(sec / 60), s: sec % 60 })
          : t('durSec', { s: sec })
        : '';
    return (
      <div className="note note-muted compact-note">
        {live ? (
          <>
            <span className="spinner" />
            <span>
              {t('compactingContext')}
              {elapsed ? ` ${elapsed}` : ''}
            </span>
            {sec >= 30 && <span className="compact-note-hint">· {t('compactingContextWait')}</span>}
          </>
        ) : (
          t('compactionDidNotFinish')
        )}
      </div>
    );
  }
  if (ev.phase === 'failed') return <div className="note note-err">{t('contextCompactionFailed')}</div>;
  const how = ev.trigger === 'auto' ? t('auto') : ev.trigger === 'manual' ? t('manual') : '';
  const parts: string[] = [how ? t('contextCompactedHow', { how }) : t('contextCompacted')];
  if (ev.preTokens != null && ev.postTokens != null) parts.push(`${ktok(ev.preTokens)} → ${ktok(ev.postTokens)} tokens`);
  else if (ev.preTokens != null) parts.push(t('tokensBefore', { v: ktok(ev.preTokens) }));
  if (ev.durationMs != null) parts.push(t('s', { v: Math.max(1, Math.round(ev.durationMs / 1000)) }));
  return <div className="note note-muted compact-note">{parts.join(' · ')}</div>;
}

type RunItem = Item & ({ k: 'tool' } | { k: 'thinking' });

/** Fetch images on demand and cache them inside a byte-bounded LRU */
function loadImage(hostId: string, sessionId: string, img: ImageRef) {
  const key = `${hostId}/${sessionId}/${img.id}`;
  return sessionImageCache.getOrLoad(key, () =>
    rpc<{ mimeType: string; data: string }>(hostId, 'session.image', { sessionId, imageId: img.id }).then(
      (r) => `data:${r.mimeType};base64,${r.data}`,
    ),
  );
}

export interface UserReeditTarget {
  seq: number;
  ts: number;
  rawText: string;
  images: readonly ImageRef[];
}

export async function loadSessionImageData(
  hostId: string,
  sessionId: string,
  img: ImageRef,
): Promise<{ mimeType: string; data: string; url: string }> {
  const url = await loadImage(hostId, sessionId, img);
  const comma = url.indexOf(',');
  const semi = url.indexOf(';');
  const mimeType = semi > 5 ? url.slice(5, semi) : img.mimeType;
  const data = comma >= 0 ? url.slice(comma + 1) : '';
  return { mimeType, data, url };
}

function MsgImage({ hostId, sessionId, img }: { hostId: string; sessionId: string; img: ImageRef }) {
  const [src, setSrc] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    let alive = true;
    loadImage(hostId, sessionId, img)
      .then((s) => alive && setSrc(s))
      .catch(() => alive && setFailed(true));
    return () => {
      alive = false;
    };
  }, [hostId, sessionId, img.id]);
  if (failed) return <div className="msg-img msg-img-missing">{t('imageUnavailable')}</div>;
  if (!src) return <div className="msg-img msg-img-loading" />;
  return (
    <button
      className="msg-img"
      title={t('clickToZoomRightClick')}
      onClick={() => openImage(src, { hostId, sessionId })}
      onContextMenu={(e) => imageMenu(e, src, { target: { hostId, sessionId } })}
    >
      <img src={src} alt="" />
    </button>
  );
}

export function PlanList({ entries }: { entries: PlanEntry[] }) {
  return (
    <>
      {entries.map((e, i) => (
        <div key={i} className={`plan-item ${e.status}`}>
          <span className={`plan-box ${e.status}`} aria-hidden="true">
            {e.status === 'completed' ? <Icon name="check" size={10} /> : e.status === 'in_progress' ? <i className="plan-box-dot" /> : null}
          </span>
          <span>{e.content}</span>
        </div>
      ))}
    </>
  );
}

/** Task list card in the timeline: collapses into one line when everything is done; click to see the details */
function Plan({ plan, busy }: { plan: PlanState; busy: boolean }) {
  const entries = viewEntries(plan, busy);
  const done = entries.filter((e) => e.status === 'completed').length;
  const all = entries.length > 0 && done === entries.length;
  const [open, setOpen] = useState<boolean | null>(null);
  const shown = open ?? !all;
  return (
    <div className="tl tl-tool ok tl-plan">
      <span className="tl-dot" />
      <div className="tl-main">
        <button className="tl-head plan-head" onClick={() => setOpen(!shown)} title={shown ? t('collapse') : t('expand')}>
          <span className="tl-name">{t('todo')}</span>
          {plan.title && <span className="plan-title truncate">{plan.title}</span>}
          <span className="tl-arg">{all ? t('done', { done, length: entries.length }) : `(${done}/${entries.length})`}</span>
          <span className={`chev ${shown ? 'open' : ''}`}>
            <Icon name="chevron" size={11} />
          </span>
        </button>
        {shown && (
          <div className="tl-res">
            <span className="tl-elbow" />
            <div className="tl-res-body">
              <PlanList entries={entries} />
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

/** A non-blocking question (Codex request_user_input_async); `answer` is the first user message after it */
export type AsyncAsk = { id: string; questions: Question[]; answer?: string };

/** The latest async question with no user message after it */
export function openAsyncAsk(events: HubEvent[]): AsyncAsk | null {
  let open: AsyncAsk | null = null;
  for (const e of events) {
    if (e.kind === 'async_question') open = { id: e.id, questions: e.questions };
    else if (e.kind === 'user_message' && e.origin !== ENGINE_ORIGIN && e.origin !== SCHEDULE_ORIGIN) open = null;
  }
  return open;
}

/** Card for an async question: interactive while waiting (the answer is sent as an ordinary message), otherwise its outcome */
export function AsyncAskCard({
  ask,
  tool,
  toolLabel,
  skipped,
  onSend,
  onSkip,
  compact,
}: {
  ask: AsyncAsk;
  tool?: SessionInfo['tool'];
  toolLabel?: string;
  skipped?: boolean;
  onSend?: (text: string) => Promise<void> | void;
  onSkip?: () => void;
  compact?: boolean;
}) {
  const name = toolLabel || (tool ? (TOOL_LABEL[tool] ?? tool) : 'AI');
  if (ask.answer !== undefined || skipped)
    return (
      <QuestionCard
        title={t('questionFromAi', { name })}
        questions={ask.questions}
        resolved={ask.answer !== undefined ? { optionId: 'answer', answers: asyncAnswers(ask.questions, ask.answer) } : { optionId: 'skip', answers: [] }}
      />
    );
  return (
    <QuestionCard
      title={t('aiIsWaitingForYourAnswer', { name })}
      questions={ask.questions}
      compact={compact}
      submitLabel={t('sendAnswer')}
      onSubmit={onSend ? (a) => onSend(asyncAnswer(ask.questions, a)) : undefined}
      onSkip={onSkip}
    />
  );
}

export function PermissionCard({
  it,
  onAnswer,
  compact,
}: {
  it: {
    requestId: string;
    title: string;
    titleDetail?: ErrorDetail | null;
    toolName: string;
    input: unknown;
    options: PermissionOption[];
    resolved?: string;
    questions?: Question[];
    answers?: QuestionAnswer[];
  };
  onAnswer?: (requestId: string, optionId: string, answers?: QuestionAnswer[]) => void | Promise<void>;
  compact?: boolean;
}) {
  if (it.questions?.length)
    return (
      <QuestionCard
        title={it.title}
        titleDetail={it.titleDetail}
        questions={it.questions}
        compact={compact}
        resolved={it.resolved ? { optionId: it.resolved, answers: it.answers ?? [] } : undefined}
        onSubmit={onAnswer ? (a) => onAnswer(it.requestId, 'answer', a) : undefined}
        onSkip={onAnswer ? () => onAnswer(it.requestId, 'skip') : undefined}
      />
    );
  return <PermissionBody it={it} onAnswer={onAnswer} compact={compact} />;
}

function PermissionBody({
  it,
  onAnswer,
  compact,
}: {
  it: { requestId: string; title: string; titleDetail?: ErrorDetail | null; toolName: string; input: unknown; options: PermissionOption[]; resolved?: string };
  onAnswer?: (requestId: string, optionId: string) => void | Promise<void>;
  compact?: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [showInput, setShowInput] = useState(false);
  const [folded, setFolded] = useState(false);
  const optLabel = (o: PermissionOption) => (o.labelKey ? trKey(o.labelKey, o.label) : o.label);
  const resolvedOpt = it.resolved ? it.options.find((o) => o.id === it.resolved) : undefined;
  const resolvedLabel = it.resolved
    ? it.resolved === 'cancelled'
      ? t('cancelled')
      : resolvedOpt
        ? optLabel(resolvedOpt)
        : it.resolved
    : null;
  const cmd = (it.input as any)?.command;
  return (
    <div className={`perm-card ${it.resolved ? 'resolved' : ''} ${compact ? 'compact' : ''} ${folded ? 'folded' : ''}`}>
      <div className="perm-head" onClick={!it.resolved && compact ? () => setFolded(!folded) : undefined}>
        <Icon name="shield" size={16} />
        <span className="perm-title">{trErr(it.title, it.titleDetail)}</span>
        {resolvedLabel && <span className="pill">{resolvedLabel}</span>}
        {!it.resolved && compact && (
          <button
            type="button"
            className="icon-btn card-fold-btn"
            title={folded ? t('expand2') : t('collapse2')}
            onClick={(e) => {
              e.stopPropagation();
              setFolded(!folded);
            }}
          >
            <Icon name={folded ? 'up' : 'down'} size={14} />
          </button>
        )}
      </div>
      {!folded && (
        <>
      {!it.resolved && typeof cmd === 'string' && (
        <CopyPre text={cmd} label={t('copyCommand')} className="mono perm-cmd">{cmd}</CopyPre>
      )}
      {!it.resolved && it.input !== undefined && it.input !== null && typeof cmd !== 'string' && (
        <>
          <button className="link-btn small" onClick={() => setShowInput(!showInput)}>
            {showInput ? t('hideDetails') : t('showDetails')}
          </button>
          {showInput && (() => {
            const rawIn = JSON.stringify(it.input, null, 2);
            return <CopyPre text={rawIn} label={t('copyInput')} className="mono perm-cmd">{rawIn}</CopyPre>;
          })()}
        </>
      )}
      {!it.resolved && onAnswer && (
        <div className="perm-actions">
          {it.options.map((o) => (
            <button
              key={o.id}
              disabled={busy}
              className={o.kind.startsWith('allow') ? (o.kind === 'allow_once' ? 'btn primary' : 'btn') : 'btn danger-ghost'}
              onClick={async () => {
                setBusy(true);
                try {
                  await onAnswer(it.requestId, o.id);
                } finally {
                  setBusy(false);
                }
              }}
            >
              {optLabel(o)}
            </button>
          ))}
        </div>
      )}
        </>
      )}
    </div>
  );
}

// ---------- Compact style: consecutive thinking and tool calls fold into a group with a one-line summary title; click to see each step ----------

/** UI names for tools (used by the compact style) */
function toolUiLabel(shown: string): string {
  switch (shown) {
    case 'Bash':
    case 'PowerShell':
      return t('toolBash');
    case 'Read':
      return t('toolRead');
    case 'Write':
      return t('toolWrite');
    case 'Update':
      return t('toolUpdate');
    case 'Grep':
      return t('toolGrep');
    case 'Glob':
      return t('toolGlob');
    case 'LS':
      return t('toolLS');
    case 'Search':
      return t('toolSearch');
    case 'Web Search':
      return t('toolWebSearch');
    case 'Fetch':
      return t('toolFetch');
    case 'Task':
      return t('toolTask');
    case 'AskUserQuestion':
      return t('toolAskUserQuestion');
    case 'Delete':
      return t('toolDelete');
    case 'Move':
      return t('toolMove');
    case 'Think':
      return t('toolThink');
    default:
      return shown;
  }
}

const KIND_ICON: Record<ToolKind, string> = { bash: 'terminal', read: 'file', edit: 'edit', search: 'search', other: 'settings' };

const baseName = (p: string) => p.replace(/[\\/]+$/, '').split(/[\\/]/).pop() || p;

/** What to show for one tool call; parsing shared by both styles lives here */
function toolView(it: Item & { k: 'tool' }, cwd?: string) {
  const generic = isGenericTool(it);
  let shown = shownToolName(it);
  if (shown === 'Write' && it.diffs.some((d) => d.oldText)) shown = 'Update';
  const kind = toolKind(shown, it);
  const arg = generic || shown === t('todo') ? '' : toolArg(it, shown, cwd);
  const parsed = parseOutput(it.result?.output ?? '');
  const err = !!it.result?.isError || (parsed.exitCode ?? 0) !== 0;
  if (it.desktop) {
    const desktopErr = err || it.desktop.status === 'failed' || it.desktop.status === 'stopped';
    return { shown, kind, arg: it.desktop.message, parsed, err: desktopErr, label: gatewayText(it.desktop).action };
  }
  const consoleInfo = consoleToolInfo(it);
  if (consoleInfo) return { shown, kind: consoleInfo.kind, arg: consoleInfo.arg, parsed, err, label: consoleInfo.label };
  const guide = guideToolInfo(it);
  if (guide) return { shown, kind: guide.kind, arg: guide.arg, parsed, err, label: guide.label };
  // A yi_browser or yi_computer_use call before its gateway event arrives (Codex shows the row first): label it the same way
  const browserTool = browserToolName(it);
  if (browserTool) {
    const label =
      browserTool === 'browser_call'
        ? getT('browserUse')('title')
        : getT('browserUse')('action', { tool: browserTool });
    return { shown, kind, arg: '', parsed, err, label };
  }
  const desktopTool = desktopToolName(it);
  if (desktopTool) {
    const label =
      desktopTool === 'desktop_call'
        ? getT('computerUse')('title')
        : getT('computerUse')('action', { tool: desktopTool });
    return { shown, kind, arg: '', parsed, err, label };
  }
  const memTool = memoryToolName(it);
  if (memTool) return { shown, kind, arg: memoryToolArg(it), parsed, err, label: memoryToolLabel(memTool) };
  const sessTool = sessionToolName(it);
  if (sessTool) return { shown, kind, arg: sessionToolArg(sessTool, it), parsed, err, label: sessionToolLabel(sessTool, it) };
  if (shown === 'ReviewDiff') return { shown, kind, arg, parsed, err, label: t('reviewToolDiff') };
  if (shown === 'ReviewScope') return { shown, kind, arg, parsed, err, label: t('reviewToolScope') };
  return { shown, kind, arg, parsed, err, label: generic ? it.title : toolUiLabel(shown) };
}

/** Shown names of the yi_review tools: reading and searching reuse Read / Grep, the diff and scope get their own.
 *  `review_read_file` / `review_grep` are no longer served but stay here so saved review sessions still render. */
const REVIEW_SHOWN: Record<string, string> = {
  review_read_file: 'Read',
  review_grep: 'Grep',
  review_diff: 'ReviewDiff',
  review_scope: 'ReviewScope',
};

/** The yi_review read-only tool a row calls across Claude / Codex / ACP providers. Checked before the substring
 *  guesses in `toolName`, which would read every `yi_review` name as Read because it contains "view" */
function reviewToolName(it: Item & { k: 'tool' }): string | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const m =
      /^(?:mcp__yi_review__|yi_review\.|mcp_yi_review_|@yi_review\/)(review_(?:scope|diff|read_file|grep))$/.exec(s ?? '') ??
      /^(review_(?:scope|diff|read_file|grep)) \(yi_review\)$/.exec(s ?? '');
    if (m) return m[1];
  }
  return null;
}

/** Key argument of a yi_review call: the path (with line range or revision), the search pattern, the filter, or the page */
function reviewToolArg(it: Item & { k: 'tool' }, tool: string): string {
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  const inner = (inp.params as Record<string, unknown> | undefined) ?? inp;
  const str = (k: string) => (typeof inner[k] === 'string' ? (inner[k] as string) : '');
  const num = (k: string) => (typeof inner[k] === 'number' ? (inner[k] as number) : undefined);
  const strList = (k: string) => (Array.isArray(inner[k]) ? (inner[k] as unknown[]).filter((x): x is string => typeof x === 'string' && !!x) : []);
  switch (tool) {
    case 'review_read_file': {
      const start = num('startLine');
      const end = num('endLine');
      const range = start !== undefined || end !== undefined ? `:${start ?? 1}${end !== undefined ? `-${end}` : ''}` : '';
      const rev = str('rev');
      return `${str('path')}${range}${rev ? ` @${rev}` : ''}`;
    }
    case 'review_grep': {
      const where = str('path') || str('glob');
      return where ? `${str('pattern')} · ${where}` : str('pattern');
    }
    case 'review_scope': {
      const parts = [str('path'), str('glob')].filter(Boolean);
      const offset = num('offset');
      if (offset) parts.push(t('reviewToolFromFile', { n: offset + 1 }));
      return parts.join(' · ');
    }
    case 'review_diff': {
      const list = strList('paths');
      const single = str('path');
      const files = single ? [single, ...list.filter((p) => p !== single)] : list;
      const target = files.length === 0 ? t('reviewToolAllChanges') : files.length === 1 ? files[0] : `${files[0]} (+${files.length - 1})`;
      const parts = [target];
      const fileOffset = num('fileOffset');
      if (fileOffset && files.length === 0) parts.push(t('reviewToolFromFile', { n: fileOffset + 1 }));
      const offset = num('offset');
      if (offset) parts.push(t('reviewToolFromOffset', { offset }));
      return parts.join(' · ');
    }
    default:
      return '';
  }
}

/** The yi_session tool a row calls across Claude / Codex / ACP providers (`session_guide`, `session_call`, or legacy read tools) */
function sessionToolName(it: Item & { k: 'tool' }): string | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const m =
      /^(?:mcp__yi_session__|yi_session\.|mcp_yi_session_|@yi_session\/)?(session_(?:guide|call|read|list_related))$/.exec(s ?? '') ??
      /^(session_(?:guide|call|read|list_related)) \(yi_session\)$/.exec(s ?? '');
    if (m) return m[1];
  }
  return null;
}

function sessionToolInner(it: Item & { k: 'tool' }): Record<string, unknown> {
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  return (inp.params as Record<string, unknown> | undefined) ?? inp;
}

function sessionToolLabel(tool: string, it: Item & { k: 'tool' }): string {
  if (tool === 'session_guide') return t('sessionToolGuide');
  if (tool === 'session_read') return t('sessionToolRead');
  if (tool === 'session_list_related') return t('sessionToolList');
  if (tool === 'session_call') {
    const action = typeof sessionToolInner(it).action === 'string' ? (sessionToolInner(it).action as string).trim() : '';
    switch (action) {
      case 'read':
        return t('sessionToolRead');
      case 'list_related':
        return t('sessionToolList');
      case 'rename':
        return t('sessionToolRename');
      default:
        return t('sessionToolCall');
    }
  }
  return tool;
}

function sessionToolArg(tool: string, it: Item & { k: 'tool' }): string {
  const inner = sessionToolInner(it);
  if (tool === 'session_guide') {
    return typeof inner.action === 'string' && inner.action.trim() ? inner.action.trim() : '';
  }
  const args = tool === 'session_call' ? ((inner.args as Record<string, unknown> | undefined) ?? inner) : inner;
  const action = tool === 'session_call' && typeof inner.action === 'string' ? inner.action.trim() : '';
  if (action === 'rename') {
    const parts: string[] = [];
    const title = typeof args.title === 'string' ? args.title.trim() : '';
    const branch = typeof args.branch === 'string' ? args.branch.trim() : typeof args.branchSlug === 'string' ? args.branchSlug.trim() : '';
    if (title) parts.push(title);
    if (branch) parts.push(branch);
    return parts.join(' · ');
  }
  const parts: string[] = [];
  if (typeof args.sessionId === 'string' && args.sessionId) parts.push(args.sessionId);
  if (typeof args.seq === 'number') parts.push(`#${args.seq}`);
  else if (typeof args.view === 'string' && args.view !== 'messages') parts.push(args.view);
  if (!parts.length && tool === 'session_call' && action && action !== 'read' && action !== 'list_related') {
    parts.push(action);
  }
  return parts.join(' ');
}

/** The yi_memory tool a row calls across Claude / Codex / ACP providers (including Kiro bare names) */
function memoryToolName(it: Item & { k: 'tool' }): string | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const m =
      /^(?:mcp__yi_memory__|yi_memory\.|mcp_yi_memory_|@yi_memory\/)?(memory_(?:list|read|search|save|delete))$/.exec(s ?? '') ??
      /^(memory_(?:list|read|search|save|delete)) \(yi_memory\)$/.exec(s ?? '');
    if (m) return m[1];
  }
  return null;
}

function memoryToolLabel(tool: string): string {
  const m = getT('memory');
  switch (tool) {
    case 'memory_list':
      return m('toolList');
    case 'memory_read':
      return m('toolRead');
    case 'memory_search':
      return m('toolSearch');
    case 'memory_save':
      return m('toolSave');
    case 'memory_delete':
      return m('toolDelete');
    default:
      return tool;
  }
}

function memoryToolArg(it: Item & { k: 'tool' }): string {
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  const inner = (inp.params as Record<string, unknown> | undefined) ?? inp;
  if (typeof inner.id === 'string' && inner.id) return inner.id;
  if (Array.isArray(inner.items)) {
    const ids = inner.items
      .map((x) => (x && typeof (x as { id?: unknown }).id === 'string' ? (x as { id: string }).id : ''))
      .filter(Boolean);
    if (ids.length) return ids.join(', ');
  }
  if (typeof inner.query === 'string' && inner.query) return inner.query;
  if (typeof inner.scope === 'string' && inner.scope) return inner.scope;
  return '';
}

/** Unified `yi_console` gateway tool rendering (`yi_guide` / `yi_call`) across Claude / Codex / ACP / Kiro / CodeBuddy */
function consoleToolInfo(it: Item & { k: 'tool' }): { label: string; arg: string; kind: ToolKind } | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  let tool: 'yi_guide' | 'yi_call' | null = null;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const m =
      /^(?:mcp__yi_console__|yi_console[./]|mcp_yi_console_|@yi_console\/)?(yi_guide|yi_call)$/.exec(s ?? '') ??
      /^(yi_guide|yi_call) \(yi_console\)$/.exec(s ?? '');
    if (m) {
      tool = m[1] as 'yi_guide' | 'yi_call';
      break;
    }
  }
  if (!tool) return null;
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  const inner = (inp.params as Record<string, unknown> | undefined) ?? inp;
  const str = (o: Record<string, unknown>, k: string) => (typeof o[k] === 'string' ? (o[k] as string).trim() : '');
  if (tool === 'yi_guide') {
    const domain = str(inner, 'domain');
    const action = str(inner, 'action');
    const target = action.includes('.') ? action : [domain, action].filter(Boolean).join('.');
    return { label: t('consoleToolGuide'), arg: target, kind: 'read' };
  }
  const rawAction = str(inner, 'action');
  const rawDomain = str(inner, 'domain');
  let domain = rawDomain;
  let action = rawAction;
  const dot = rawAction.indexOf('.');
  if (dot > 0) {
    domain = rawAction.slice(0, dot);
    action = rawAction.slice(dot + 1);
  }
  const args =
    inner.args && typeof inner.args === 'object' && !Array.isArray(inner.args)
      ? (inner.args as Record<string, unknown>)
      : inner;
  const m = getT('memory');
  if (domain === 'memory') {
    const labelMap: Record<string, string> = {
      list: m('toolList'),
      read: m('toolRead'),
      search: m('toolSearch'),
      save: m('toolSave'),
      delete: m('toolDelete'),
      move: t('consoleToolMemoryMove'),
      undo: t('consoleToolMemoryUndo'),
      scan_import: t('consoleToolMemoryScan'),
    };
    const arg =
      str(args, 'id') ||
      (Array.isArray(args.items)
        ? (args.items as unknown[])
            .map((x) => (x && typeof (x as { id?: unknown }).id === 'string' ? (x as { id: string }).id : ''))
            .filter(Boolean)
            .join(', ')
        : '') ||
      str(args, 'query') ||
      str(args, 'undoId') ||
      str(args, 'scope');
    const kind: ToolKind = action === 'save' || action === 'delete' || action === 'move' || action === 'undo' ? 'edit' : 'read';
    return { label: labelMap[action] ?? t('consoleToolCall'), arg, kind };
  }
  if (domain === 'session') {
    let label: string = t('consoleToolSession');
    if (action === 'read') label = t('sessionToolRead');
    else if (action === 'list_related') label = t('sessionToolList');
    else if (action === 'rename') label = t('sessionToolRename');
    const argParts: string[] = [];
    if (action === 'rename') {
      if (str(args, 'title')) argParts.push(str(args, 'title'));
      if (str(args, 'branch') || str(args, 'branchSlug')) argParts.push(str(args, 'branch') || str(args, 'branchSlug'));
    } else {
      if (action && action !== 'read' && action !== 'list_related') argParts.push(action);
      if (str(args, 'sessionId')) argParts.push(str(args, 'sessionId'));
      else if (str(args, 'query')) argParts.push(str(args, 'query'));
      else if (str(args, 'title')) argParts.push(str(args, 'title'));
      else if (str(args, 'tool')) argParts.push(str(args, 'tool'));
    }
    const kind: ToolKind = ['info', 'list_related', 'read', 'checkpoints', 'checkpoint_diff', 'list', 'search', 'history_list'].includes(action)
      ? 'read'
      : 'other';
    return { label, arg: argParts.join(' · '), kind };
  }
  if (domain === 'review') {
    if (action === 'scope') return { label: t('reviewToolScope'), arg: [str(args, 'path'), str(args, 'glob')].filter(Boolean).join(' · '), kind: 'read' };
    if (action === 'diff') {
      const single = str(args, 'path');
      const list = Array.isArray(args.paths) ? (args.paths as unknown[]).filter((x): x is string => typeof x === 'string' && !!x) : [];
      const files = single ? [single, ...list.filter((p) => p !== single)] : list;
      const target = files.length === 0 ? t('reviewToolAllChanges') : files.length === 1 ? files[0] : `${files[0]} (+${files.length - 1})`;
      return { label: t('reviewToolDiff'), arg: target, kind: 'read' };
    }
    const parts = [action, str(args, 'reviewSessionId'), str(args, 'findingId'), str(args, 'scope'), str(args, 'status')].filter(Boolean);
    return { label: t('consoleToolReview'), arg: parts.join(' · '), kind: action === 'list' || action === 'findings' ? 'read' : 'other' };
  }
  if (domain === 'worktree') {
    if (action === 'rename') {
      const br = str(args, 'branch') || str(args, 'branchSlug');
      return { label: t('worktreeToolRename'), arg: br, kind: 'other' };
    }
    const parts = [action, str(args, 'branch') || str(args, 'branchSlug'), str(args, 'path')].filter(Boolean);
    return { label: t('consoleToolWorktree'), arg: parts.join(' · '), kind: action === 'list' ? 'read' : 'other' };
  }
  const fq = [domain, action].filter(Boolean).join('.');
  return { label: t('consoleToolCall'), arg: fq, kind: 'other' };
}

/** Label and key argument for built-in guide, SOP, and 2-tool Bot/Task dispatcher calls */
function guideToolInfo(it: Item & { k: 'tool' }): { label: string; arg: string; kind: ToolKind } | null {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  let tool: string | null = null;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const norm = (s ?? '').trim().replace(/^Running:\s*/, '');
    const m =
      /^(?:mcp__(?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)__|(?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)[./]|mcp_(?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)_|@(?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)\/)?(browser_guide|desktop_guide|bot_guide|bot_call|task_guide|task_call|notes_guide|notes_call|sop_get)$/.exec(
        norm,
      ) ?? /^(browser_guide|desktop_guide|bot_guide|bot_call|task_guide|task_call|notes_guide|notes_call|sop_get) \((?:yi_browser|yi_computer_use|yi_bot|yi_task|yi_notes)\)$/.exec(norm);
    if (m) {
      tool = m[1];
      break;
    }
  }
  if (!tool) return null;
  const inp = (it.input as Record<string, unknown> | null) ?? {};
  const inner = (inp.params as Record<string, unknown> | undefined) ?? inp;
  const str = (o: Record<string, unknown>, k: string) => (typeof o[k] === 'string' ? (o[k] as string).trim() : '');
  const topic = str(inner, 'topic');
  switch (tool) {
    case 'browser_guide':
      return { label: t('guideToolBrowser'), arg: str(inner, 'action') || topic || 'overview', kind: 'read' };
    case 'desktop_guide':
      return { label: t('guideToolDesktop'), arg: str(inner, 'action') || topic || 'overview', kind: 'read' };
    case 'bot_guide':
      return { label: t('guideToolBot'), arg: str(inner, 'action') || str(inner, 'group') || topic, kind: 'read' };
    case 'task_guide':
      return { label: t('guideToolTask'), arg: str(inner, 'action') || topic, kind: 'read' };
    case 'bot_call': {
      const action = str(inner, 'action');
      const args = inner.args && typeof inner.args === 'object' ? (inner.args as Record<string, unknown>) : inner;
      const target = str(args, 'task_id') || str(args, 'id') || str(args, 'name') || str(args, 'kind') || str(args, 'channel');
      return { label: t('botToolCall'), arg: [action, target].filter(Boolean).join(' · '), kind: 'other' };
    }
    case 'task_call': {
      const action = str(inner, 'action');
      const args = inner.args && typeof inner.args === 'object' ? (inner.args as Record<string, unknown>) : inner;
      const target = str(args, 'status') || str(args, 'id') || str(args, 'kind');
      return { label: t('taskToolCall'), arg: [action, target].filter(Boolean).join(' · '), kind: 'other' };
    }
    case 'sop_get': {
      const id = str(inner, 'id');
      const reference = str(inner, 'reference');
      return { label: t('guideToolSop'), arg: [id, reference].filter(Boolean).join(' · '), kind: 'read' };
    }
    case 'notes_guide': {
      return { label: getT('notes')('notes'), arg: str(inner, 'action') || topic || 'overview', kind: 'read' };
    }
    case 'notes_call': {
      const action = str(inner, 'action');
      const args = inner.args && typeof inner.args === 'object' ? (inner.args as Record<string, unknown>) : inner;
      const target = str(args, 'path') || str(args, 'title') || str(args, 'query') || str(args, 'folder');
      const editOps = [
        'create',
        'create_artifact',
        'create_html',
        'create_notebook',
        'update_notebook',
        'patch_text',
        'update',
        'append',
        'daily',
        'patch_props',
        'rename',
        'delete',
        'toggle_check',
        'set_status',
      ];
      return {
        label: getT('notes')('notes'),
        arg: [action, target].filter(Boolean).join(' · '),
        kind: editOps.includes(action) ? 'edit' : 'read',
      };
    }
    default:
      return null;
  }
}

function fmtDur(ms: number) {
  const s = Math.max(0, Math.round(ms / 1000));
  return s < 60
    ? t('durSec', { s })
    : t('durMinSec', { m: Math.floor(s / 60), s: String(s % 60).padStart(2, '0') });
}

/** Current time refreshed every second, only enabled when something needs a timer */
function useNow(on: boolean) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!on) return;
    setNow(Date.now());
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, [on]);
  return now;
}

type SubagentInspectTarget = {
  hostId: string;
  sessionId: string;
  taskId: string;
  tool?: SessionInfo['tool'];
  live: boolean;
};

/** 3A wrapper mounted ONLY for parent Task/Agent/spawn_agent/invoke_subagent rows (outside SubagentView) so ordinary tools never subscribe to backgroundTasks. */
function ModernTaskTool({ it, active, cwd }: { it: Item & { k: 'tool' }; active: boolean; cwd?: string }) {
  const { hostId, sessionId, tool } = useContext(SubagentCtx);
  const agents = useStore((st) => (hostId ? st.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents : undefined));
  const staticId = resolveToolSubagentId(it, null, tool, agents);
  const liveMatchId = useStore((st) => {
    if (!hostId || !sessionId) return '';
    const bg = st.sessions[hostId]?.find((s) => s.id === sessionId)?.backgroundTasks;
    if (!bg?.length) return '';
    const matches = bg.filter(
      (b) => (b.inspectable || b.kind === 'local_agent') && (b.toolUseId === it.id || (staticId && b.id === staticId)),
    );
    return matches.length === 1 ? matches[0].id : '';
  });
  const subTaskId = resolveToolSubagentId(it, liveMatchId || null, tool, agents);
  const subInspect: SubagentInspectTarget | null =
    subTaskId && hostId && sessionId ? { hostId, sessionId, taskId: subTaskId, tool, live: !!liveMatchId } : null;
  return <ModernToolBody it={it} active={active} cwd={cwd} subInspect={subInspect} />;
}

/** One tool call in a group: icon + localized name + key argument; bound subagent rows click directly to inspect, others toggle inline detail */
const ModernTool = memo(function ModernTool({ it, active, cwd }: { it: Item & { k: 'tool' }; active: boolean; cwd?: string }) {
  const { inSubagentView } = useContext(SubagentCtx);
  if (!inSubagentView && shownToolName(it) === 'Task' && !isSendMessageTool(it)) {
    return <ModernTaskTool it={it} active={active} cwd={cwd} />;
  }
  return <ModernToolBody it={it} active={active} cwd={cwd} />;
});

function ModernToolBody({
  it,
  active,
  cwd,
  subInspect,
}: {
  it: Item & { k: 'tool' };
  active: boolean;
  cwd?: string;
  subInspect?: SubagentInspectTarget | null;
}) {
  const [lang] = useLang();
  const { inSubagentView } = useContext(SubagentCtx);
  const [open, setOpen] = useState(false);
  const v = useMemo(() => toolView(it, cwd), [it, it.result, it.title, it.input, it.diffs, it.desktop, cwd, lang]);
  const running = !it.result && active;
  const desc = v.kind === 'read' || v.kind === 'edit' ? baseName(v.arg) : v.arg;
  const stat = useMemo(() => {
    if (v.kind !== 'edit' || !it.diffs.length) return null;
    let add = 0;
    let del = 0;
    for (const d of it.diffs) {
      const c = countDiffLines(d);
      add += c.add;
      del += c.del;
    }
    return { add, del };
  }, [v.kind, it.diffs]);
  const out = v.parsed.text;
  // Format pretty-printed tool input only when expanded so collapsed rows skip expensive `JSON.stringify`.
  const input = useMemo(() => (open ? formatToolInput(it, v.kind, v.shown) : ''), [open, it, v.kind, v.shown]);
  const baseTitle = v.arg || it.title || it.name;
  const openSubagent = () => {
    if (!subInspect) return;
    const subStatus = subInspect.live
      ? 'running'
      : it.result?.isError
        ? 'failed'
        : it.result
          ? 'completed'
          : running
            ? 'running'
            : 'completed';
    const fallbackInput = open ? input : formatToolInput(it, v.kind, v.shown);
    openSubagentInspector(subInspect.hostId, subInspect.sessionId, {
      taskId: subInspect.taskId,
      title: desc || it.title || v.label,
      tool: subInspect.tool,
      status: subStatus,
      fallbackInput: fallbackInput || undefined,
      fallbackOutput: out || undefined,
      fallbackError: v.err || undefined,
    });
  };
  const handleHeadClick = (e: React.MouseEvent<HTMLButtonElement>) => {
    if (subInspect && !e.altKey) {
      openSubagent();
      return;
    }
    setOpen((prev) => !prev);
  };
  const handleHeadContextMenu = subInspect
    ? (e: React.MouseEvent<HTMLButtonElement>) => {
        e.stopPropagation();
        openMenu(e, [
          { label: t('inspectSubagent'), icon: 'eye', run: openSubagent },
          {
            label: open ? t('hideRawInputOutput') : t('showRawInputOutput'),
            icon: 'code',
            run: () => setOpen((prev) => !prev),
          },
        ]);
      }
    : undefined;
  return (
    <div className={`mt-row ${v.err ? 'err' : ''}`}>
      <button
        type="button"
        className={`mt-head ${subInspect ? 'mt-head-inspect' : ''}`}
        onClick={handleHeadClick}
        onContextMenu={handleHeadContextMenu}
        title={subInspect ? (baseTitle ? `${baseTitle} · ${t('inspectSubagent')}` : t('inspectSubagent')) : baseTitle}
        aria-expanded={subInspect ? (open || undefined) : open}
      >
        <span className="mt-icon">{running ? <span className="spinner mini" /> : <Icon name={v.err ? 'x' : KIND_ICON[v.kind]} size={13} />}</span>
        {!inSubagentView && isSubagentTool(it) && <span className="mt-tag">{t('subagentTag')}</span>}
        <span className="mt-name">{v.label}</span>
        {desc && <span className="mt-desc">{desc}</span>}
        {stat && (stat.add > 0 || stat.del > 0) && (
          <span className="mt-stat">
            {stat.add > 0 && <span className="add">+{stat.add}</span>}
            {stat.del > 0 && <span className="del">-{stat.del}</span>}
          </span>
        )}
        {v.err && <span className="mt-fail">{v.parsed.exitCode ? t('exit', { exitCode: v.parsed.exitCode }) : t('failed')}</span>}
        {!v.err && desktopStatus(it.desktop) && <span className="mt-desc">· {desktopStatus(it.desktop)}</span>}
        {subInspect && (
          <span className="mt-inspect-chev" aria-hidden="true">
            <Icon name="chevron" size={12} />
          </span>
        )}
      </button>
      {open && it.desktop && <DesktopShots ev={it.desktop} />}
      {open && (
        <div className="mt-detail">
          {v.kind === 'edit' && it.diffs.length > 0 ? (
            it.diffs.map((d, i) => <DiffView key={i} diff={d} />)
          ) : (
            <div className="mt-box mono">
              {input && (
                <div className="mt-sec">
                  <div className="mt-box-head">
                    <span className="mt-box-label">{t('input')}</span>
                    <InlineCopyBtn text={input} label={v.kind === 'bash' ? t('copyCommand') : t('copyInput')} size={12} />
                  </div>
                  <pre>{input}</pre>
                </div>
              )}
              {it.result ? (() => {
                const outCopy = v.parsed.tasks ? v.parsed.tasks.map((x) => `${x.done ? '☑' : '☐'} ${x.text}`).join('\n') : out;
                const outShown = v.parsed.tasks ? outCopy : out.split('\n').slice(0, 400).join('\n');
                return (
                  <div className="mt-sec">
                    <div className="mt-box-head">
                      <span className="mt-box-label">{t('output')}</span>
                      {outCopy ? <InlineCopyBtn text={outCopy} label={t('copyOutput')} size={12} /> : null}
                    </div>
                    <pre className={v.err ? 'err' : ''}>{outShown || t('noOutput')}</pre>
                  </div>
                );
              })() : (
                <div className="mt-box-label">{running ? t('running') : t('noResult2')}</div>
              )}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/** One thinking block in a group: spinner or check + "thought" · first sentence; click to see it all */
function ModernThinking({ text, live, truncated }: { text: string; live?: boolean; truncated?: boolean }) {
  useLang();
  const [open, setOpen] = useState(false);
  const has = !!text.trim();
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (live && box.current) box.current.scrollTop = box.current.scrollHeight;
  }, [live, text]);
  return (
    <div className="mt-row mt-think">
      <button className="mt-head" disabled={!has} onClick={() => setOpen(!open)} aria-expanded={open}>
        <span className="mt-icon">{live ? <span className="spinner mini" /> : <span className="ok-icon"><Icon name="check" size={12} /></span>}</span>
        <span className="mt-name">{live ? t('thinking2') : t('thought2')}</span>
        {has && <span className="mt-desc">· {text.replace(/\s+/g, ' ').slice(0, 120)}</span>}
      </button>
      {has && (open || live) && (
        <div className="mt-box mono mt-think-box" ref={box}>
          {truncated && <div className="muted small">… {t('streamTruncatedNotice')}</div>}
          <pre>{text}</pre>
        </div>
      )}
    </div>
  );
}

function isNotesCallTool(it: Item & { k: 'tool' }): boolean {
  const wrapped = (it.input as { toolName?: unknown } | null)?.toolName;
  for (const s of [it.name, typeof wrapped === 'string' ? wrapped : '', it.title]) {
    const norm = (s ?? '').trim().replace(/^Running:\s*/, '');
    if (
      /^(?:mcp__yi_notes__|yi_notes[./]|mcp_yi_notes_|@yi_notes\/)?notes_call$/.test(norm) ||
      /^notes_call \(yi_notes\)$/.test(norm)
    ) {
      return true;
    }
  }
  return false;
}

function collectArtifactCards(tools: (Item & { k: 'tool' })[]): NoteArtifactCardMeta[] {
  const byKey = new Map<string, NoteArtifactCardMeta>();
  for (const tool of tools) {
    if (!isNotesCallTool(tool)) continue;
    if (!tool.result || isToolFailed(tool)) continue;
    const meta = extractNoteArtifactMeta(tool.input, tool.result.output);
    if (!meta) continue;
    byKey.set(`${meta.vaultId}::${meta.path}`, meta);
  }
  return Array.from(byKey.values());
}

function formatArtifactCardBadge(raw: string): string | null {
  const clean = raw.trim();
  if (!clean) return null;
  return clean
    .split(/[_-\s]+/)
    .filter(Boolean)
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1).toLowerCase())
    .join(' ');
}

function ChatArtifactCard({
  meta,
  hostId,
  sessionId,
}: {
  meta: NoteArtifactCardMeta;
  hostId?: string;
  sessionId?: string;
}) {
  useLang();
  const isNb = meta.docKind === 'notebook';
  const isHtml = meta.docKind === 'html';
  const badgeText = meta.pendingId
    ? t('artifactCardPending')
    : meta.artifactType
      ? formatArtifactCardBadge(meta.artifactType)
      : isNb
        ? t('artifactCardNotebook')
        : isHtml
          ? t('artifactCardHtml')
          : null;
  const openRight = (e: React.MouseEvent) => {
    e.preventDefault();
    if ((e.metaKey || e.ctrlKey) || !hostId || !sessionId) {
      navigate({ kind: 'notes', vaultId: meta.vaultId, path: meta.path, src: effectiveNotesSrc() || undefined });
      return;
    }
    openFileInPanel(hostId, sessionId, noteTabPath(meta.vaultId, meta.path));
  };
  const openFull = (e: React.MouseEvent) => {
    e.stopPropagation();
    navigate({ kind: 'notes', vaultId: meta.vaultId, path: meta.path, src: effectiveNotesSrc() || undefined });
  };
  return (
    <div
      className={`chat-artifact-card${isNb ? ' is-notebook' : ''}${isHtml ? ' is-html' : ''}${meta.pendingId ? ' is-pending' : ''}`}
      role="button"
      tabIndex={0}
      title={hostId && sessionId ? `${meta.path} · ${t('artifactCardOpenSplit')}` : meta.path}
      onClick={openRight}
      onKeyDown={(e) => {
        if (e.target !== e.currentTarget) return;
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          if ((e.metaKey || e.ctrlKey) || !hostId || !sessionId) {
            navigate({ kind: 'notes', vaultId: meta.vaultId, path: meta.path, src: effectiveNotesSrc() || undefined });
          } else {
            openFileInPanel(hostId, sessionId, noteTabPath(meta.vaultId, meta.path));
          }
        }
      }}
    >
      <span className="chat-artifact-ic" aria-hidden="true">
        <Icon name={isNb ? 'code' : isHtml ? 'globe' : 'note'} size={15} />
      </span>
      <span className="chat-artifact-body">
        <span className="chat-artifact-head">
          <span className="chat-artifact-title truncate">{meta.title}</span>
          {badgeText && <span className={`chat-artifact-badge${meta.pendingId ? ' is-pending' : ''}`}>{badgeText}</span>}
        </span>
        <span className="chat-artifact-path truncate">{meta.path}</span>
      </span>
      <button
        type="button"
        className="btn xs chat-artifact-open-btn"
        title={t('artifactCardOpenNotes')}
        onClick={openFull}
      >
        <Icon name="external" size={12} />
        <span>{t('artifactCardOpenNotes')}</span>
      </button>
    </div>
  );
}

/** A group of steps: one title line (step-count box + summary + duration); expands automatically while running, collapses when done */
function ActGroup({
  items,
  running,
  end,
  liveThought,
  liveThoughtTruncated,
  liveStartLocal,
  clockOffsetMs,
  cwd,
  hostId,
  sessionId,
}: {
  items: RunItem[];
  running: boolean;
  /** Time of the first item after this group, used to compute the duration */
  end: number | null;
  liveThought?: string;
  liveThoughtTruncated?: boolean;
  /** Local-clock start timestamp for a pure live-thinking group (when `items` is empty) */
  liveStartLocal?: number | null;
  clockOffsetMs?: number;
  cwd?: string;
  hostId?: string;
  sessionId?: string;
}) {
  useLang();
  const { inSubagentView } = useContext(SubagentCtx);
  const [toggled, setToggled] = useState<boolean | null>(null);
  const open = toggled ?? running;
  const tools = useMemo(() => items.filter((x): x is Item & { k: 'tool' } => x.k === 'tool'), [items]);
  const artifactCards = useMemo(() => collectArtifactCards(tools), [tools]);
  const failed = useMemo(() => {
    let n = 0;
    for (const tool of tools) if (isToolFailed(tool)) n++;
    return n;
  }, [tools]);
  const allSubagentTools = !inSubagentView && tools.length > 0 && tools.every(isSubagentTool);
  const rawStart = items[0]?.ts;
  const now = useNow(running);
  const durMs = running
    ? (() => {
        const startLocal =
          rawStart != null ? serverTsToLocal(rawStart, clockOffsetMs, now) : (liveStartLocal ?? null);
        return startLocal != null && now > startLocal ? now - startLocal : null;
      })()
    : rawStart != null && end != null && end > rawStart
      ? end - rawStart
      : null;
  let summary: string;
  if (running) {
    const cur = [...tools].reverse().find((t) => !t.result);
    if (cur) {
      const v = toolView(cur, cwd);
      const d = v.kind === 'read' || v.kind === 'edit' ? baseName(v.arg) : v.arg;
      summary = d ? t('activeStepWithDetail', { label: v.label, detail: d }) : t('activeStep', { label: v.label });
    } else summary = liveThought != null || items[items.length - 1]?.k === 'thinking' ? t('thinking3') : t('working');
  } else if (!tools.length) summary = t('thought2');
  else if (allSubagentTools)
    summary = failed
      ? t('subagentToolCallsFailed', { length: tools.length, failed })
      : t('subagentToolCalls', { length: tools.length });
  else
    summary = failed
      ? t('toolCallsFailed', { length: tools.length, failed })
      : t('toolCalls', { length: tools.length });
  return (
    <>
      <div className="act-group">
        <button className="ag-head" onClick={() => setToggled(!open)} aria-expanded={open}>
          <span className={`ag-box ${open ? 'open' : ''}`}>
            <span className="ag-chev">
              <Icon name="chevron" size={12} />
            </span>
          </span>
          <span className="ag-sum">
            {summary}
            {durMs != null && durMs >= 1000 && <span className="ag-dur"> · {fmtDur(durMs)}</span>}
          </span>
        </button>
        {open && (
          <div className="ag-body">
            {items.map((x) =>
              x.k === 'tool' ? (
                <ModernTool key={x.key} it={x} active={running} cwd={cwd} />
              ) : (
                <ModernThinking key={x.key} text={x.text} truncated={x.truncated} />
              ),
            )}
            {liveThought != null && <ModernThinking text={liveThought} live truncated={liveThoughtTruncated} />}
          </div>
        )}
      </div>
      {artifactCards.length > 0 && (
        <div className="chat-artifact-list">
          {artifactCards.map((meta) => (
            <ChatArtifactCard key={`${meta.vaultId}::${meta.path}`} meta={meta} hostId={hostId} sessionId={sessionId} />
          ))}
        </div>
      )}
    </>
  );
}

type BotProcessBlock = {
  k: 'bot_process';
  key: string;
  items: Item[];
  enginePrefixes: string[];
  startTs: number | null;
  endTs: number | null;
  hasFinalReply: boolean;
  running: boolean;
};

type MBlock =
  | Exclude<Item, RunItem>
  | { k: 'group'; key: string; items: RunItem[]; end: number | null }
  | BotProcessBlock;

/** Compact style: merge adjacent thinking and tool calls into groups; a group ends at the time of the next item that has a timestamp */
function groupRuns(items: Item[]): MBlock[] {
  const out: MBlock[] = [];
  let run: RunItem[] = [];
  const flush = (next?: Item) => {
    if (!run.length) return;
    const end = next && 'ts' in next && typeof next.ts === 'number' ? next.ts : null;
    out.push({ k: 'group', key: `g${run[0].key}`, items: run, end });
    run = [];
  };
  for (const it of items) {
    if (it.k === 'tool' || it.k === 'thinking') run.push(it);
    else {
      flush(it);
      out.push(it);
    }
  }
  flush();
  return out;
}

/**
 * Bot chat style ("results only, process collapsed"):
 * Folds engine triggers, thinking, tool calls, intermediate narration before tools, and auxiliary
 * cards into one collapsed-by-default single-line disclosure per turn, leaving only human messages
 * and each turn's final assistant reply visible cleanly in the conversation.
 */
function groupBotTurns(items: Item[], hasLiveText: boolean, hasLiveThought: boolean, busy: boolean): MBlock[] {
  // Split timeline into logical turns
  const turns: Item[][] = [];
  let cur: Item[] = [];
  for (const it of items) {
    if (it.k === 'user' && cur.length > 0) {
      turns.push(cur);
      cur = [];
    }
    cur.push(it);
    if (it.k === 'turn') {
      turns.push(cur);
      cur = [];
    }
  }
  if (cur.length > 0) turns.push(cur);

  const out: MBlock[] = [];
  for (let ti = 0; ti < turns.length; ti++) {
    const turn = turns[ti];
    const hasTurnEnd = turn.some((x) => x.k === 'turn');
    const isRunningTurn = ti === turns.length - 1 && busy && !hasTurnEnd;

    // Decide which `text` item (if any) is the visible final reply of this turn
    let finalTextIdx = -1;
    if (!(isRunningTurn && hasLiveText)) {
      for (let i = turn.length - 1; i >= 0; i--) {
        if (turn[i].k === 'text') {
          // If the turn is still running and thinking/tools happened after this text, treat it as intermediate narration
          const hasWorkAfter =
            isRunningTurn &&
            (hasLiveThought ||
              turn.slice(i + 1).some((x) => x.k === 'tool' || x.k === 'thinking'));
          if (!hasWorkAfter) finalTextIdx = i;
          break;
        }
      }
    }

    const humanHeads: MBlock[] = [];
    const procItems: Item[] = [];
    const enginePrefixes: string[] = [];
    const visibleTail: MBlock[] = [];
    const turnInteractions: MBlock[] = [];
    let startTs: number | null = null;
    let endTs: number | null = null;

    for (let i = 0; i < turn.length; i++) {
      const it = turn[i];
      if ('ts' in it && typeof it.ts === 'number') {
        if (startTs === null) startTs = it.ts;
        endTs = it.ts;
      }

      if (it.k === 'user') {
        if (it.origin === ENGINE_ORIGIN) {
          procItems.push(it);
        } else {
          if (it.origin === OWNER_SYNC_ORIGIN) {
            const sp = splitLeadingEngineBlocks(it.text);
            if (sp?.prefix) enginePrefixes.push(sp.prefix);
          }
          humanHeads.push(it);
        }
        continue;
      }

      if (i === finalTextIdx) {
        visibleTail.push(it as Exclude<Item, RunItem>);
        continue;
      }

      if (it.k === 'turn') {
        // Keep turn footer only when there is a visible final reply or an abnormal stop reason
        if (finalTextIdx >= 0 || it.reason) {
          visibleTail.push(it);
        }
        continue;
      }

      // Unresolved interactive prompts and errors stay visible so user never misses required actions
      if (it.k === 'perm' && !it.resolved) {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'text' && it.ask && it.ask.answer === undefined) {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'note' && it.tone === 'err') {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'handoff' || it.k === 'account_switched' || it.k === 'limit') {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'memory' && (it.ev.action === 'pending_save' || it.ev.action === 'pending_delete')) {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'console_action' && it.ev.status === 'pending') {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'connector_offer' || it.k === 'bot_memory_receipt') {
        visibleTail.push(it);
        continue;
      }
      if (it.k === 'bot_interaction') {
        turnInteractions.push(it);
        continue;
      }

      // Everything else (thinking, tools, intermediate text, engine triggers, plan, bgdone, desktop, compact, resolved cards) folds into process
      procItems.push(it);
    }

    for (const h of humanHeads) out.push(h);

    // Hide pure `<onboarding>` trigger when no actual thinking/tools occurred, so new Bot greets cleanly with zero chrome
    const onboardingOnly =
      enginePrefixes.length === 0 &&
      procItems.length === 1 &&
      procItems[0].k === 'user' &&
      procItems[0].origin === ENGINE_ORIGIN &&
      summarizeEngineText(procItems[0].text).onboardingOnly;

    const hasFinalReply = finalTextIdx >= 0 || (isRunningTurn && hasLiveText);
    const needsFold =
      (!onboardingOnly && (procItems.length > 0 || enginePrefixes.length > 0)) ||
      (isRunningTurn && hasLiveThought);

    if (needsFold) {
      out.push({
        k: 'bot_process',
        key: `bp-${turn[0]?.key ?? ti}`,
        items: procItems,
        enginePrefixes,
        startTs,
        endTs,
        hasFinalReply,
        running: isRunningTurn && !hasLiveText,
      });
    }

    for (const v of visibleTail) out.push(v);
    for (const inter of turnInteractions) out.push(inter);
  }
  return out;
}

/** Single collapsed-by-default process line in Bot chat; expands on demand to inspect engine notes, thinking, tools & intermediate text. */
function BotProcessFold({
  block,
  liveThought,
  liveThoughtTruncated,
  clockOffsetMs,
  startTsIsLocal,
  cwd,
  hostId,
  sessionId,
}: {
  block: BotProcessBlock;
  liveThought?: string;
  liveThoughtTruncated?: boolean;
  clockOffsetMs?: number;
  startTsIsLocal?: boolean;
  cwd?: string;
  hostId?: string;
  sessionId?: string;
}) {
  useLang();
  const [open, setOpen] = useState(false);
  const now = useNow(block.running);
  const tools = useMemo(
    () => block.items.filter((x): x is Item & { k: 'tool' } => x.k === 'tool'),
    [block.items],
  );
  const artifactCards = useMemo(() => collectArtifactCards(tools), [tools]);
  const thoughts = block.items.filter((x) => x.k === 'thinking').length + (liveThought?.trim() ? 1 : 0);
  const engineUser = block.items.find((x): x is Item & { k: 'user' } => x.k === 'user' && x.origin === ENGINE_ORIGIN);
  const engineInfo = engineUser ? summarizeEngineText(engineUser.text) : null;
  const stepCount =
    tools.length +
    thoughts +
    block.items.filter((x) => x.k === 'text' || x.k === 'bgdone' || x.k === 'desktop').length;
  const durMs = (() => {
    if (block.startTs == null) return 0;
    if (!block.running) return Math.max(0, (block.endTs ?? block.startTs) - block.startTs);
    const startLocal = startTsIsLocal ? block.startTs : serverTsToLocal(block.startTs, clockOffsetMs, now);
    return startLocal != null ? Math.max(0, now - startLocal) : 0;
  })();

  let label: string;
  if (block.running) {
    const activeTool = [...tools].reverse().find((x) => !x.result);
    if (activeTool) {
      const v = toolView(activeTool, cwd);
      label = tBots('botProcessRunningTool', { tool: v.label });
    } else if (stepCount > 0) {
      label = tBots('botProcessRunningSteps', { n: stepCount });
    } else {
      label = tBots('botProcessRunning');
    }
  } else if (!block.hasFinalReply && engineInfo && !engineInfo.onboardingOnly) {
    label =
      stepCount > 0
        ? tBots('botProcessBgSummarySteps', { summary: engineInfo.summary, n: stepCount })
        : tBots('botProcessBgSummary', { summary: engineInfo.summary });
  } else if (stepCount > 0) {
    label = tBots('botProcessSteps', { n: stepCount });
  } else if (engineInfo && !engineInfo.onboardingOnly) {
    label = engineInfo.summary;
  } else {
    label = tBots('botProcessGeneric');
  }

  return (
    <>
      <div className={`bot-proc ${open ? 'open' : ''} ${block.running ? 'running' : ''}`}>
      <button type="button" className="bot-proc-head" onClick={() => setOpen((v) => !v)} aria-expanded={open}>
        <span className="bot-proc-icon">
          {block.running ? <span className="spinner mini" /> : <Icon name="chevron" size={11} />}
        </span>
        <span className="bot-proc-label truncate">{label}</span>
        {durMs >= 1000 && <span className="bot-proc-dur">· {fmtDur(durMs)}</span>}
      </button>
      {open && (
        <div className="bot-proc-body">
          {block.enginePrefixes.map((p, i) => (
            <EngineNote key={`ep-${i}`} text={p} compact />
          ))}
          {block.items.map((x) => {
            if (x.k === 'user' && x.origin === ENGINE_ORIGIN) return <EngineNote key={x.key} text={x.text} compact />;
            if (x.k === 'tool') return <ModernTool key={x.key} it={x} active={block.running} cwd={cwd} />;
            if (x.k === 'thinking') return <ModernThinking key={x.key} text={x.text} truncated={x.truncated} />;
            if (x.k === 'text')
              return (
                <div key={x.key} className="bot-proc-mid-text">
                  <Markdown text={x.text} streaming={x.streaming} />
                </div>
              );
            if (x.k === 'bgdone') return <BgTaskNote key={x.key} it={x} />;
            if (x.k === 'desktop') return <DesktopAction key={x.key} ev={x.ev} hostId={hostId} sessionId={sessionId} />;
            if (x.k === 'plan') return <Plan key={x.key} plan={x.plan} busy={block.running} />;
            if (x.k === 'note') return <div key={x.key} className="muted small">{x.text}</div>;
            return null;
          })}
          {block.running && liveThought?.trim() && <ModernThinking text={liveThought} live truncated={liveThoughtTruncated} />}
        </div>
      )}
      </div>
      {artifactCards.length > 0 && (
        <div className="chat-artifact-list">
          {artifactCards.map((meta) => (
            <ChatArtifactCard key={`${meta.vaultId}::${meta.path}`} meta={meta} hostId={hostId} sessionId={sessionId} />
          ))}
        </div>
      )}
    </>
  );
}

const WAITING_PHRASE_KEYS = [
  'waitingPhrase0',
  'waitingPhrase1',
  'waitingPhrase2',
  'waitingPhrase3',
  'waitingPhrase4',
  'waitingPhrase5',
  'waitingPhrase6',
  'waitingPhrase7',
] as const;

/** Compact-style waiting indicator: dot animation + rotating short phrases + seconds waited */
function ModernWaiting({ since, starting }: { since: number; starting?: boolean }) {
  const now = useNow(true);
  const [i, setI] = useState(() => Math.floor(Math.random() * WAITING_PHRASE_KEYS.length));
  useEffect(() => {
    const timer = setInterval(
      () => setI((x) => (x + 1 + Math.floor(Math.random() * (WAITING_PHRASE_KEYS.length - 1))) % WAITING_PHRASE_KEYS.length),
      10_000,
    );
    return () => clearInterval(timer);
  }, []);
  const sec = Math.floor((now - since) / 1000);
  return (
    <div className="m-waiting" role="status">
      <span className="dot-matrix" aria-hidden>
        {Array.from({ length: 9 }, (_, k) => (
          <i key={k} style={{ animationDelay: `${[0, 1, 2, 1, 2, 3, 2, 3, 4][k] * 0.14}s` }} />
        ))}
      </span>
      <span>{starting ? t('startingTool') : t(WAITING_PHRASE_KEYS[i % WAITING_PHRASE_KEYS.length])}</span>
      {sec >= 1 && (
        <span className="m-waiting-sec">
          {sec >= 60 ? t('durMinSec', { m: Math.floor(sec / 60), s: sec % 60 }) : t('durSec', { s: sec })}
        </span>
      )}
      {sec >= 60 && (
        <span className="m-waiting-sec">
          {isMobile()
            ? t('slowResponseTapStopTo')
            : t('slowResponsePressEscTo')}
        </span>
      )}
    </div>
  );
}

function fullTime(ms: number) {
  const t = new Date(ms);
  const p = (n: number) => String(n).padStart(2, '0');
  return `${t.getFullYear()}-${p(t.getMonth() + 1)}-${p(t.getDate())} ${p(t.getHours())}:${p(t.getMinutes())}`;
}

/** Compact-style action row under each reply: left-aligned copy, quiet duration/cost metadata, and hover timestamp; detailed tokens live in the tooltip */
function ModernTurnFooter({
  it,
  latest,
  checkpoint,
  onOpenTurnDiff,
  onBringBack,
  onSelectText,
  onSaveNote,
}: {
  it: Item & { k: 'turn' };
  latest: boolean;
  checkpoint?: TurnCheckpoint;
  onOpenTurnDiff?: (turn: number) => void;
  onBringBack?: (text: string) => void;
  onSelectText?: (text: string) => void;
  onSaveNote?: (text: string) => void;
}) {
  useLang();
  const u = it.usage;
  const parts: string[] = [];
  if (it.ms != null && it.ms >= 0) parts.push(`${t('took')} ${fmtDur(it.ms)}`);
  if (u) {
    if (u.costUsd) parts.push(`$${u.costUsd.toFixed(u.costUsd < 1 ? 3 : 2)}`);
    if (u.credits) parts.push(`${u.credits.toFixed(2)} credits`);
  }
  const tipLines: string[] = [];
  if (u) {
    tipLines.push(
      t('inputCacheReadCacheWrite', {
        inputTokens: u.inputTokens,
        cacheReadTokens: u.cacheReadTokens,
        cacheWriteTokens: u.cacheWriteTokens,
        outputTokens: u.outputTokens,
      }),
    );
  }
  if (it.model) tipLines.push(it.model);
  tipLines.push(fullTime(it.ts));
  const tip = tipLines.join('\n');
  return (
    <div className={`m-actions ${latest ? 'latest' : ''}`}>
      {it.reason && <span className="attn-text">{it.reason}</span>}
      {it.text && (
        <>
          {onBringBack && (
            <button
              type="button"
              className="turn-bring-btn"
              title={t('bringBackThisReply')}
              onClick={() => onBringBack(it.text)}
            >
              <Icon name="back" size={12} />
              <span>{t('bringBackThisReply')}</span>
            </button>
          )}
          <button
            className="m-act-btn"
            title={t('copyThisReply')}
            aria-label={t('copyThisReply')}
            onClick={async () => toast((await writeClipboard(it.text)) ? t('copied') : t('copyFailed'))}
          >
            <Icon name="copy" size={14} />
          </button>
          {onSaveNote && (
            <button
              type="button"
              className="m-act-btn"
              title={getT('notes')('saveAsNote')}
              aria-label={getT('notes')('saveAsNote')}
              onClick={() => onSaveNote(it.text)}
            >
              <Icon name="note" size={14} />
            </button>
          )}
          {onSelectText && (
            <button
              type="button"
              className="m-act-btn mobile-select-btn"
              title={t('selectText')}
              aria-label={t('selectText')}
              onClick={() => onSelectText(it.text)}
            >
              <Icon name="text" size={14} />
            </button>
          )}
        </>
      )}
      {parts.length > 0 && (
        <span className="m-act-meta" title={tip}>
          {parts.join(' · ')}
        </span>
      )}
      {checkpoint && checkpoint.filesChanged > 0 && checkpoint.endRef && onOpenTurnDiff && (
        <button type="button" className="turn-ckpt-btn" title={t('viewTurnDiff')} onClick={() => onOpenTurnDiff(checkpoint.turn)}>
          <span>{t('turnFilesChanged', { count: checkpoint.filesChanged })}</span>
          <span className="ls-a">+{checkpoint.added}</span>
          <span className="ls-d">−{checkpoint.deleted}</span>
        </button>
      )}
      <span className="m-act-time">{fullTime(it.ts)}</span>
    </div>
  );
}

const PAGE = 300;
const STICK_BOTTOM_GAP_PX = 80;
const SYNC_LEAVE_MS = 160;
const NONE_SYNC_STATE: ChatSyncState = { phase: 'none', delayMs: 0 };

interface SyncFloatView {
  phase: Exclude<ChatSyncPhase, 'none'>;
  leaving: boolean;
  error?: string;
  hasVisibleContent: boolean;
}

interface SyncFloatSnapshot {
  key: string | null;
  phase: Exclude<ChatSyncPhase, 'none'>;
  error?: string;
  hasVisibleContent: boolean;
}

function useSyncFloatPresence(
  shown: ChatSyncState,
  resetKey: string | null,
  hasVisibleContent: boolean,
): SyncFloatView | null {
  const [exiting, setExiting] = useState<SyncFloatSnapshot | null>(null);
  const lastActiveRef = useRef<SyncFloatSnapshot | null>(null);
  // Only re-run effect on content changes while actively visible so fade-out timers never restart mid-leave.
  const activeHasContent = shown.phase !== 'none' ? hasVisibleContent : null;

  useEffect(() => {
    if (shown.phase !== 'none') {
      lastActiveRef.current = {
        key: resetKey,
        phase: shown.phase,
        error: shown.error,
        hasVisibleContent: activeHasContent ?? false,
      };
      setExiting(null);
      return;
    }
    const prev = lastActiveRef.current;
    if (prev && prev.key === resetKey) {
      setExiting(prev);
      const timer = window.setTimeout(() => {
        if (lastActiveRef.current === prev) lastActiveRef.current = null;
        setExiting((cur) => (cur === prev ? null : cur));
      }, SYNC_LEAVE_MS);
      return () => window.clearTimeout(timer);
    }
    if (prev && prev.key !== resetKey) {
      lastActiveRef.current = null;
    }
    setExiting(null);
  }, [shown.phase, shown.error, resetKey, activeHasContent]);

  if (shown.phase !== 'none') {
    return { phase: shown.phase, leaving: false, error: shown.error, hasVisibleContent };
  }
  const activeBeforeLeave = lastActiveRef.current;
  if (activeBeforeLeave && activeBeforeLeave.key === resetKey) {
    return {
      phase: activeBeforeLeave.phase,
      leaving: true,
      error: activeBeforeLeave.error,
      hasVisibleContent: activeBeforeLeave.hasVisibleContent,
    };
  }
  if (exiting && exiting.key === resetKey) {
    return {
      phase: exiting.phase,
      leaving: true,
      error: exiting.error,
      hasVisibleContent: exiting.hasVisibleContent,
    };
  }
  return null;
}

function useDelayedSyncState(raw: ChatSyncState, resetKey: string | null): ChatSyncState {
  const [shown, setShown] = useState<{ key: string | null; state: ChatSyncState }>(() => ({
    key: resetKey,
    state: raw.delayMs === 0 ? raw : NONE_SYNC_STATE,
  }));
  const activeSinceRef = useRef<{ key: string | null; at: number } | null>(null);
  const shownForKey = shown.key === resetKey ? shown.state : NONE_SYNC_STATE;
  const shownPhaseRef = useRef<ChatSyncPhase>(shownForKey.phase);
  shownPhaseRef.current = shownForKey.phase;

  useEffect(() => {
    if (raw.phase === 'none') {
      activeSinceRef.current = null;
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === 'none' ? prev : { key: resetKey, state: NONE_SYNC_STATE },
      );
      return;
    }
    if (raw.delayMs === 0 || raw.phase === 'error') {
      activeSinceRef.current = null;
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === raw.phase && prev.state.error === raw.error
          ? prev
          : { key: resetKey, state: raw },
      );
      return;
    }
    const now = Date.now();
    if (!activeSinceRef.current || activeSinceRef.current.key !== resetKey) {
      activeSinceRef.current = { key: resetKey, at: now };
    }
    // Keep feedback continuous when handing off between `connecting`, `syncing`, and `error` (e.g. clicking Retry).
    if (
      shownPhaseRef.current === 'connecting' ||
      shownPhaseRef.current === 'syncing' ||
      shownPhaseRef.current === 'error'
    ) {
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === raw.phase && prev.state.error === raw.error
          ? prev
          : { key: resetKey, state: raw },
      );
      return;
    }
    const elapsed = now - activeSinceRef.current.at;
    const remaining = Math.max(0, raw.delayMs - elapsed);
    if (remaining === 0) {
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === raw.phase && prev.state.error === raw.error
          ? prev
          : { key: resetKey, state: raw },
      );
      return;
    }
    const timer = window.setTimeout(() => {
      setShown((prev) =>
        prev.key === resetKey && prev.state.phase === raw.phase && prev.state.error === raw.error
          ? prev
          : { key: resetKey, state: raw },
      );
    }, remaining);
    return () => window.clearTimeout(timer);
  }, [raw.phase, raw.delayMs, raw.error, resetKey]);

  if (raw.phase === 'none') return NONE_SYNC_STATE;
  if (raw.delayMs === 0) return raw;
  if (shownForKey.phase === 'error' || shownForKey.phase === 'connecting' || shownForKey.phase === 'syncing') {
    return raw;
  }
  return shownForKey;
}

export const ChatView = memo(function ChatView({
  events,
  live,
  liveMeta,
  liveThinking,
  liveThinkingMeta,
  info,
  hostId,
  onAnswer,
  hasMore,
  loadingOlder,
  loading,
  loaded,
  hydrating,
  syncing,
  subscribed,
  contiguousSeq,
  maxSeq,
  syncError,
  hostStatus: hostStatusProp,
  onRetrySync,
  onLoadOlder,
  focusSeq,
  focusNonce,
  jumpReq,
  onJumpDone,
  promptSeqs,
  onPromptScrollState,
  pendingOutside,
  skippedAsks,
  onOpenTurnDiff,
  onBringBack,
  onReedit,
  inSubagentView,
}: {
  events: HubEvent[];
  live: Map<string, string>;
  liveMeta?: Map<string, LiveSegmentMeta>;
  liveThinking?: Map<string, string>;
  liveThinkingMeta?: Map<string, LiveSegmentMeta>;
  info?: SessionInfo;
  /** Needed to show images in user messages */
  hostId?: string;
  onAnswer: (requestId: string, optionId: string, answers?: QuestionAnswer[]) => void | Promise<void>;
  /** yi-agentd still has older events we haven't fetched */
  hasMore?: boolean;
  loadingOlder?: boolean;
  /** Fetching the session log from the host (first open, reload) */
  loading?: boolean;
  /** Whether the session stream has finished initial load or cache hydration */
  loaded?: boolean;
  /** Whether the session stream is hydrating from local disk cache */
  hydrating?: boolean;
  /** Whether an incremental catch-up sync is currently in flight */
  syncing?: boolean;
  /** Whether this client holds an active subscription for the session */
  subscribed?: boolean;
  /** Highest contiguous persisted seq confirmed on this client */
  contiguousSeq?: number;
  /** Highest persisted seq observed on this client */
  maxSeq?: number;
  /** Latest session load/sync failure message */
  syncError?: string | null;
  /** Optional host connection status override (defaults to store lookup by hostId) */
  hostStatus?: HostStatus['status'];
  /** Retry a failed load/sync in place */
  onRetrySync?: () => void;
  onLoadOlder?: (targetSeq?: number) => void;
  /** Scroll to this message and highlight it (jumped here from session/global search) */
  focusSeq?: number;
  /** Monotonic nonce so repeated jumps to the same `focusSeq` re-scroll and replay the highlight flash */
  focusNonce?: number;
  /** Trigger an explicit jump/flash to any message seq (supports repeated jumps to the same seq) */
  jumpReq?: { seq: number; nonce: number } | null;
  onJumpDone?: () => void;
  /** Ordered seqs of all user prompts in the session (for tracking active prompt when scrolled above loaded bubbles) */
  promptSeqs?: readonly number[];
  /** Called when the visible current prompt or sticky bar visibility changes */
  onPromptScrollState?: (state: { activeSeq: number | null; stickyVisible: boolean }) => void;
  /** Pending permission requests are already shown elsewhere (above the input box) */
  pendingOutside?: boolean;
  /** Async questions (by id) the user skipped */
  skippedAsks?: string[];
  /** Open the file panel scoped to a completed turn's checkpoint diff */
  onOpenTurnDiff?: (turn: number) => void;
  /** Optional "bring back to main chat" action on each completed assistant reply (used inside side chats) */
  onBringBack?: (text: string) => void;
  /** Refill a past user message (text, context refs, and images) into the session composer for re-editing */
  onReedit?: (msg: UserReeditTarget) => void;
  /** True when rendering inside a subagent inspector pane (disables nested subagent jumps and redundant subagent badges) */
  inSubagentView?: boolean;
}) {
  const hostAgentsList = useStore((s) => (hostId ? s.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents : undefined));
  const hostAcpAgents = useStore((s) => (hostId ? s.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents : undefined));
  const caps = useMemo(() => agentCaps(info, hostAgentsList), [info, hostAgentsList]);
  const hideCompactCmd = caps.compact.hideUserBubble;
  const allowIdleCompact = caps.compact.allowIdleActive;
  const [, lang] = useLang();
  const [copiedUserKey, setCopiedUserKey] = useState<string | null>(null);
  const [rewindTarget, setRewindTarget] = useState<RewindTarget | null>(null);
  const [chatSearchOpen, setChatSearchOpen] = useState(false);
  const copyUserTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(
    () => () => {
      if (copyUserTimer.current) clearTimeout(copyUserTimer.current);
    },
    [],
  );
  const copyUserMsg = async (msgKey: string, text: string) => {
    const ok = await writeClipboard(text);
    toast(ok ? t('copied') : t('copyFailed'));
    if (!ok) return;
    setCopiedUserKey(msgKey);
    if (copyUserTimer.current) clearTimeout(copyUserTimer.current);
    copyUserTimer.current = setTimeout(() => setCopiedUserKey(null), 1500);
  };
  const { items, activeCompactKey } = useMemo(
    () => buildItems(events, hideCompactCmd, allowIdleCompact),
    [events, events.length, hideCompactCmd, allowIdleCompact, lang],
  );
  const ckptByEndSeq = useMemo(() => {
    const byEnd = new Map<number, TurnCheckpoint>();
    for (const c of info?.checkpoints ?? []) {
      if (c.turnEndSeq != null) byEnd.set(c.turnEndSeq, c);
    }
    return byEnd;
  }, [info?.checkpoints]);
  const scrollKey = hostId && info?.id ? skey(hostId, info.id) : null;
  const initialScrollRef = useRef<ChatScrollSnapshot | null | undefined>(undefined);
  if (initialScrollRef.current === undefined) {
    initialScrollRef.current = scrollKey && focusSeq == null ? getChatScrollState(scrollKey) : null;
  }
  const [limit, setLimit] = useState(() => Math.max(PAGE, initialScrollRef.current?.limit ?? PAGE));
  const ref = useRef<HTMLDivElement>(null);
  const stick = useRef(initialScrollRef.current ? initialScrollRef.current.stick : true);
  const pendingRestoreRef = useRef<ChatScrollSnapshot | null>(
    initialScrollRef.current && !initialScrollRef.current.stick ? initialScrollRef.current : null,
  );
  const restoringScrollRef = useRef(false);
  const restoredTargetTopRef = useRef(0);
  const restoreRafRef = useRef<number | null>(null);
  const prevScrollKeyRef = useRef<string | null>(scrollKey);
  const limitRef = useRef(limit);
  limitRef.current = limit;
  const itemsLenRef = useRef(items.length);
  itemsLenRef.current = items.length;
  const prevEventsStateRef = useRef<{ key: string | null; len: number }>({ key: scrollKey, len: events.length });

  // Cmd/Ctrl+F toggles in-chat search bar when chat pane is visible and owns current focus
  useEffect(() => {
    if (inSubagentView) return;
    initPaneFocusTracking();
    const onKey = (e: KeyboardEvent) => {
      if (!isPrimaryMod(e) || e.shiftKey || e.altKey || e.key.toLowerCase() !== 'f') return;
      const el = ref.current;
      // Ignore hidden keep-alive panes (e.g. closed FilePanel side-chat tabs)
      if (!el || el.offsetParent === null) return;
      const tgt = e.target as HTMLElement | null;
      if (tgt?.closest('.cm-editor, .xterm, .notes-shell, .modal-bg, .dlg-bg, .palette, .qo, [role="dialog"]')) return;
      if (document.querySelector('.modal-bg, .dlg-bg, .palette-scrim, .qo-scrim, .lightbox')) return;
      // Only block .file-panel when focus is NOT inside a side chat / review pane (.wp-side-pane)
      const focusEl = getActiveFocusElement(tgt);
      if (tgt?.closest('.file-panel') && !tgt?.closest('.wp-side-pane')) return;
      if (focusEl?.closest('.file-panel') && !focusEl?.closest('.wp-side-pane')) return;
      // Scope Cmd/Ctrl+F strictly to whichever pane currently owns focus (main vs .wp-side-pane)
      const myPane = isSecondaryPaneEl(el);
      const ownerPane = getActivePaneOwner(tgt);
      if (myPane) {
        if (ownerPane !== myPane) return;
      } else if (ownerPane) {
        return;
      }
      e.preventDefault();
      setChatSearchOpen(true);
    };
    const onJump = (e: Event) => {
      const d = (e as CustomEvent<{ sessionId?: string; seq?: number }>).detail;
      if (!d?.seq || (d.sessionId && info?.id && d.sessionId !== info.id)) return;
      const el = ref.current?.querySelector<HTMLElement>(`[data-seq="${d.seq}"], [data-prompt-seq="${d.seq}"]`);
      if (el) {
        el.scrollIntoView({ behavior: 'smooth', block: 'center' });
        el.classList.remove('chat-search-hit');
        void el.offsetWidth;
        el.classList.add('chat-search-hit');
        setTimeout(() => el.classList.remove('chat-search-hit'), 1800);
      }
    };
    window.addEventListener('keydown', onKey);
    window.addEventListener('yi-console:jump-to-seq', onJump);
    return () => {
      window.removeEventListener('keydown', onKey);
      window.removeEventListener('yi-console:jump-to-seq', onJump);
    };
  }, [inSubagentView, info?.id]);

  const busy = info && (info.status === 'running' || info.status === 'starting');
  const isBotChat = info?.bot?.role === 'bot';
  const sessionBot = useBots((s) =>
    info?.bot
      ? (s.byHost[normSrc(hostId)]?.list?.find((b) => b.config.id === info.bot!.botId) ?? null)
      : null,
  );
  const shown = useMemo(() => items.slice(Math.max(0, items.length - limit)), [items, limit]);
  const maxUserSeq = useMemo(() => {
    for (let i = shown.length - 1; i >= 0; i--) {
      const it = shown[i];
      if (it.k === 'user') return it.seq;
    }
    return 0;
  }, [shown]);
  const clockOffsetMs = getHostClockOffset(hostId);
  // Partition mutable `live`/`liveThinking` maps in render (never `useMemo`) so in-place Map mutations stay live.
  const livePart = partitionLiveSegments({
    maxUserSeq,
    live,
    liveMeta,
    liveThinking,
    liveThinkingMeta,
    clockOffsetMs,
  });
  const tailLiveText = livePart.tailText;
  const tailLiveThought = livePart.tailThought;
  const tailLiveTextTruncated = livePart.tailTextTruncated;
  const tailLiveThoughtTruncated = livePart.tailThoughtTruncated;
  const clippedOlder = items.length > shown.length || !!hasMore;
  const effectiveShown = mergeAnchoredLiveItems(shown, livePart.anchored, {
    clippedOlder,
    toItem: (seg): Item =>
      seg.kind === 'text'
        ? { k: 'text', key: seg.key, seq: seg.afterSeq, ts: seg.ts, text: seg.text, id: seg.id, streaming: true, truncated: seg.truncated }
        : { k: 'thinking', key: seg.key, seq: seg.afterSeq, ts: seg.ts, text: seg.text, streaming: true, truncated: seg.truncated },
  });
  const liveThoughtStartLocal = earliestLiveStartLocal(livePart.tailThinkingMeta, clockOffsetMs);
  const shownInteractionIds = useMemo(() => {
    const set = new Set<string>();
    for (const it of shown) {
      if (it.k === 'bot_interaction') set.add(it.ev.interactionId);
    }
    return set;
  }, [shown]);
  const fallbackPendingInteractions = useMemo(() => {
    if (!info?.bot || !sessionBot || !loaded) return [];
    const list = pendingInteractions(sessionBot);
    let filtered = list;
    if (info.bot.role === 'task') {
      const task = sessionBot.tasks.find((tk) => tk.id === info.bot!.taskId);
      // Do not project new-phase pending approvals onto archived prior-phase task sessions
      if (task?.sessionId && task.sessionId !== info.id) return [];
      filtered = list.filter((x) => x.taskId === info.bot!.taskId);
    }
    return filtered
      .filter((x) => !shownInteractionIds.has(x.id))
      .map((x) => {
        const task = x.taskId ? sessionBot.tasks.find((tk) => tk.id === x.taskId) : undefined;
        return interactionRowToEvent(x, task?.title, task);
      });
  }, [info?.bot, info?.id, sessionBot, loaded, shownInteractionIds]);
  const fallbackReadyEvents = useMemo(() => {
    if (!info?.bot || !sessionBot || !loaded) return [];
    const list = fallbackReadyTasks(sessionBot);
    let filtered = list;
    if (info.bot.role === 'task') {
      const task = sessionBot.tasks.find((tk) => tk.id === info.bot!.taskId);
      if (task?.sessionId && task.sessionId !== info.id) return [];
      filtered = list.filter((tk) => tk.id === info.bot!.taskId);
    }
    const labels = { defaultSummary: tBots('taskReadyDefaultSummary'), markDone: tBots('markDone') };
    return filtered.map((tk) => taskReadyRowToEvent(sessionBot.config.id, tk, labels));
  }, [info?.bot, info?.id, sessionBot, loaded, lang]);
  const fallbackQuestionTasks = useMemo(() => {
    if (!isBotChat || !sessionBot) return [];
    return questionTasks(sessionBot);
  }, [isBotChat, sessionBot]);
  const botHasLiveText = isBotChat && !!tailLiveText.trim();
  const botHasLiveThought = isBotChat && !!tailLiveThought.trim();
  const blocks: MBlock[] = useMemo(() => {
    // Task-type tool calls are shown by the task list instead; failed ones are shown as usual
    const list = effectiveShown.filter((x) => !(x.k === 'tool' && isPlanTool(x.name, x.input) && !x.result?.isError));
    return isBotChat ? groupBotTurns(list, botHasLiveText, botHasLiveThought, !!busy) : groupRuns(list);
  }, [effectiveShown, isBotChat, botHasLiveText, botHasLiveThought, busy]);
  // Only tools in the last turn (which has no turn end yet) can still be running
  const lastLimitKey = useMemo(() => {
    for (let i = items.length - 1; i >= 0; i--) {
      const k = items[i].k;
      if (k === 'limit') return items[i].key;
      if (k === 'user' || k === 'handoff' || k === 'account_switched') return null;
    }
    return null;
  }, [items]);
  const lastTurnEnd = useMemo(() => effectiveShown.map((x) => x.k).lastIndexOf('turn'), [effectiveShown]);
  const liveKeys = useMemo(() => new Set(effectiveShown.slice(lastTurnEnd + 1).map((x) => x.key)), [effectiveShown, lastTurnEnd]);
  const compactingTail = info?.status === 'running' && isCompactingAtTail(blocks, activeCompactKey);
  // When new content last arrived (in local clock ms, anchored to daemon activity on mount/switch-back via `clockOffsetMs`)
  const lastEventSeq = events.length > 0 ? events[events.length - 1].seq : 0;
  const lastChange = useRef(
    resolveWaitingSince({
      events,
      turnStartedAt: info?.turn?.startedAt,
      turnEndedAt: info?.turn?.endedAt,
      clockOffsetMs,
    }),
  );
  const prevWaitRef = useRef({
    scrollKey,
    eventsLen: events.length,
    lastEventSeq,
    liveTextLen: tailLiveText.length,
    liveThoughtLen: tailLiveThought.length,
    busy: !!busy,
    clockOffsetMs,
  });
  const pw = prevWaitRef.current;
  if (
    pw.scrollKey !== scrollKey ||
    pw.eventsLen !== events.length ||
    pw.lastEventSeq !== lastEventSeq ||
    pw.busy !== !!busy ||
    (pw.clockOffsetMs === undefined && clockOffsetMs !== undefined)
  ) {
    lastChange.current = resolveWaitingSince({
      events,
      turnStartedAt: info?.turn?.startedAt,
      turnEndedAt: info?.turn?.endedAt,
      clockOffsetMs,
    });
    prevWaitRef.current = {
      scrollKey,
      eventsLen: events.length,
      lastEventSeq,
      liveTextLen: tailLiveText.length,
      liveThoughtLen: tailLiveThought.length,
      busy: !!busy,
      clockOffsetMs,
    };
  } else if (pw.liveTextLen !== tailLiveText.length || pw.liveThoughtLen !== tailLiveThought.length) {
    lastChange.current = Date.now();
    prevWaitRef.current = {
      scrollKey,
      eventsLen: events.length,
      lastEventSeq,
      liveTextLen: tailLiveText.length,
      liveThoughtLen: tailLiveThought.length,
      busy: !!busy,
      clockOffsetMs,
    };
  }

  // When paging back, remember the content height before, and restore the scroll position after inserting older messages so the view doesn't jump
  const keepFrom = useRef<number | null>(null);
  const older = () => {
    const el = ref.current;
    keepFrom.current = el ? el.scrollHeight - el.scrollTop : null;
    if (items.length > shown.length) setLimit(limit + PAGE);
    else if (hasMore && onLoadOlder) {
      setLimit(limit + PAGE);
      onLoadOlder();
    }
  };
  const canOlder = items.length > shown.length || !!hasMore;
  // If a rewind truncated every loaded message in the current window while older turns exist on disk,
  // automatically fetch one older page so the conversation doesn't look empty.
  const autoOlderAfterRewindRef = useRef<string>('');
  useEffect(() => {
    if (!hasMore || loadingOlder || !onLoadOlder) return;
    const hasConversationEvent = events.some((e) => e.kind !== 'rewound' && e.kind !== 'status');
    if (hasConversationEvent) return;
    const lastRw = [...events].reverse().find((e) => e.kind === 'rewound');
    const rwKey = lastRw ? `${scrollKey ?? ''}:${lastRw.seq}` : '';
    if (!rwKey || autoOlderAfterRewindRef.current === rwKey) return;
    autoOlderAfterRewindRef.current = rwKey;
    onLoadOlder();
  }, [events, hasMore, loadingOlder, onLoadOlder, scrollKey]);

  const [away, setAway] = useState(false);
  const [selectingText, setSelectingText] = useState<string | null>(null);
  const stickyShownRef = useRef(false);
  const lastPromptReport = useRef<{ activeSeq: number | null; stickyVisible: boolean }>({
    activeSeq: null,
    stickyVisible: false,
  });
  const promptStateCb = useRef(onPromptScrollState);
  promptStateCb.current = onPromptScrollState;
  const promptSeqsRef = useRef(promptSeqs);
  promptSeqsRef.current = promptSeqs;
  const shownLenRef = useRef(0);
  shownLenRef.current = shown.length;
  const promptRaf = useRef<number | null>(null);

  const computePromptScroll = () => {
    const cb = promptStateCb.current;
    const box = ref.current;
    if (!cb || !box) return;
    const containerTop = box.getBoundingClientRect().top;
    const nodes = box.querySelectorAll<HTMLElement>('[data-prompt-seq]');
    const allSeqs = promptSeqsRef.current ?? [];
    let activeSeq: number | null = null;
    let activeNode: HTMLElement | null = null;

    if (nodes.length > 0) {
      let chosen: HTMLElement | null = null;
      for (const n of nodes) {
        if (n.getBoundingClientRect().top <= containerTop + 80) chosen = n;
        else break;
      }
      if (chosen) {
        activeNode = chosen;
        activeSeq = Number(chosen.dataset.promptSeq);
      } else {
        const firstSeq = Number(nodes[0].dataset.promptSeq);
        let earlierSeq: number | null = null;
        for (const s of allSeqs) {
          if (s < firstSeq) earlierSeq = s;
          else break;
        }
        if (earlierSeq != null) {
          activeSeq = earlierSeq;
        } else {
          activeNode = nodes[0];
          activeSeq = firstSeq;
        }
      }
    } else if (allSeqs.length > 0 && shownLenRef.current > 0) {
      activeSeq = allSeqs[allSeqs.length - 1];
    }

    let stickyVisible = false;
    if (activeSeq != null) {
      if (!activeNode) {
        stickyVisible = shownLenRef.current > 0;
      } else {
        const bottom = activeNode.getBoundingClientRect().bottom;
        stickyVisible = stickyShownRef.current ? bottom < containerTop + 44 : bottom < containerTop + 16;
      }
    }
    stickyShownRef.current = stickyVisible;
    const prev = lastPromptReport.current;
    if (prev.activeSeq !== activeSeq || prev.stickyVisible !== stickyVisible) {
      lastPromptReport.current = { activeSeq, stickyVisible };
      cb({ activeSeq, stickyVisible });
    }
  };

  const schedulePromptScroll = () => {
    if (!promptStateCb.current || promptRaf.current != null) return;
    promptRaf.current = requestAnimationFrame(() => {
      promptRaf.current = null;
      computePromptScroll();
    });
  };

  useEffect(
    () => () => {
      if (promptRaf.current != null) cancelAnimationFrame(promptRaf.current);
      if (restoreRafRef.current != null) cancelAnimationFrame(restoreRafRef.current);
    },
    [],
  );

  const saveScrollSnapshot = () => {
    if (!scrollKey || !ref.current || pendingRestoreRef.current != null || itemsLenRef.current === 0) return;
    setChatScrollState(scrollKey, captureChatScrollSnapshot(ref.current, limitRef.current, stick.current));
  };
  const saveScrollSnapshotRef = useRef(saveScrollSnapshot);
  saveScrollSnapshotRef.current = saveScrollSnapshot;

  const toBottom = (smooth = false) => {
    const el = ref.current;
    if (!el) return;
    pendingRestoreRef.current = null;
    restoringScrollRef.current = false;
    stick.current = true;
    setAway(false);
    const nextLimit = limitRef.current > MAX_STICK_CHAT_LIMIT ? PAGE : limitRef.current;
    if (nextLimit !== limitRef.current) setLimit(nextLimit);
    el.scrollTo({ top: el.scrollHeight, behavior: smooth ? 'smooth' : 'auto' });
    if (scrollKey && itemsLenRef.current > 0) {
      setChatScrollState(scrollKey, { stick: true, scrollTop: el.scrollHeight, limit: nextLimit });
    }
    schedulePromptScroll();
  };
  const toBottomRef = useRef(toBottom);
  toBottomRef.current = toBottom;
  useEffect(() => {
    if (!scrollKey) return;
    return onChatScrollToBottom(scrollKey, () => toBottomRef.current(false));
  }, [scrollKey]);
  const onScroll = () => {
    const el = ref.current;
    if (!el) return;
    if (pendingRestoreRef.current != null) return;
    if (restoringScrollRef.current) {
      restoringScrollRef.current = false;
      if (Math.abs(el.scrollTop - restoredTargetTopRef.current) <= 2) {
        schedulePromptScroll();
        return;
      }
    }
    // While older messages are loading, the layout effect restores keepFrom on every render
    // (streaming deltas, prompt-state updates, `away` toggles). Track the user's own scrolling
    // here, otherwise each render snaps the view back to where paging started until the
    // history request returns (slow over SSH / relay), and scrolling down appears stuck.
    if (keepFrom.current != null) keepFrom.current = el.scrollHeight - el.scrollTop;
    const gap = el.scrollHeight - el.scrollTop - el.clientHeight;
    stick.current = gap < STICK_BOTTOM_GAP_PX;
    const far = gap > el.clientHeight * 0.6;
    if (far !== away) setAway(far);
    if (el.scrollTop < 40 && canOlder && !loadingOlder && keepFrom.current == null) older();
    saveScrollSnapshot();
    schedulePromptScroll();
  };

  const hostEntry = useStore((st) => (hostId ? st.hosts.find((h) => h.config.id === hostId) : undefined));
  const host = hostEntry?.config;
  const effectiveHostStatus = hostStatusProp !== undefined ? hostStatusProp : hostEntry?.status.status;
  const hasVisibleContent =
    blocks.length > 0 ||
    fallbackPendingInteractions.length > 0 ||
    fallbackQuestionTasks.length > 0 ||
    !!tailLiveText.trim() ||
    !!tailLiveThought.trim();
  const rawSyncState = resolveChatSyncState({
    hostStatus: effectiveHostStatus,
    loaded,
    loading,
    hydrating,
    syncing,
    syncError,
    subscribed,
    contiguousSeq,
    maxSeq,
    infoLastSeq: info?.lastSeq,
    hasVisibleContent,
  });
  const shownSyncState = useDelayedSyncState(rawSyncState, scrollKey);
  const syncFloat = useSyncFloatPresence(shownSyncState, scrollKey, hasVisibleContent);
  const initialSyncPending = rawSyncState.phase === 'syncing' || rawSyncState.phase === 'connecting';

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    // Drain batched pre-paint table fits scoped to this ChatView before measuring or pinning scrollTop
    flushPendingTableFits(el);
    const pendingRestore = pendingRestoreRef.current;
    if (pendingRestore != null) {
      if (items.length === 0) {
        if (!initialSyncPending) {
          pendingRestoreRef.current = null;
          stick.current = true;
          if (scrollKey) deleteChatScrollState(scrollKey);
        }
        return;
      }
      if (limit < pendingRestore.limit && items.length > shown.length) {
        setLimit(pendingRestore.limit);
        return;
      }
      const targetTop = resolveRestoredScrollTop(el, pendingRestore);
      restoringScrollRef.current = true;
      restoredTargetTopRef.current = targetTop;
      el.scrollTop = targetTop;
      stick.current = false;
      const gap = el.scrollHeight - el.scrollTop - el.clientHeight;
      const far = gap > el.clientHeight * 0.6;
      if (far !== away) setAway(far);
      pendingRestoreRef.current = null;
      if (restoreRafRef.current != null) cancelAnimationFrame(restoreRafRef.current);
      restoreRafRef.current = requestAnimationFrame(() => {
        restoreRafRef.current = null;
        restoringScrollRef.current = false;
      });
      schedulePromptScroll();
      return;
    }
    if (keepFrom.current != null && prevScrollKeyRef.current === scrollKey) {
      el.scrollTop = el.scrollHeight - keepFrom.current;
      if (!loadingOlder) keepFrom.current = null;
      saveScrollSnapshot();
    } else if (stick.current && !selectingIn(el, false)) {
      el.scrollTop = el.scrollHeight;
    }
  });

  // Stay pinned to the bottom when the chat viewport shrinks (IME/composer) or passive async content grows
  // (Mermaid diagrams, pre-paint microtask table fits, lazy KaTeX, LiveMarkdown unfreeze, or inline images).
  // Avoid observing `.chat-inner` broadly so user-triggered expansions (ActGroup, BotProcessFold, tool details,
  // HTML/SVG preview cards) keep the newly opened content in view instead of yanking back to the bottom.
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const isInsideFold = (target: EventTarget | null) =>
      target instanceof Element && !!target.closest('.ag-body, .bot-proc-body, .mt-detail');
    const pinIfStuck = () => {
      if (
        stick.current &&
        keepFrom.current == null &&
        pendingRestoreRef.current == null &&
        !restoringScrollRef.current &&
        !selectingIn(el, false)
      ) {
        el.scrollTop = el.scrollHeight;
        return true;
      }
      return false;
    };
    const onBoxResize = () => {
      if (!pinIfStuck() && !stick.current && pendingRestoreRef.current == null && !restoringScrollRef.current) {
        saveScrollSnapshotRef.current();
      }
      schedulePromptScroll();
    };
    const onAsyncContentGrow = (e: Event) => {
      if (isInsideFold(e.target)) return;
      if (pinIfStuck()) schedulePromptScroll();
    };
    const onImgLoad = (e: Event) => {
      const target = e.target;
      if (
        !(target instanceof HTMLImageElement) ||
        isInsideFold(target) ||
        !target.closest('.md-rimg, .msg-imgs, .computer-use-images')
      ) {
        return;
      }
      if (pinIfStuck()) schedulePromptScroll();
    };
    const boxRo = new ResizeObserver(onBoxResize);
    boxRo.observe(el);
    el.addEventListener('yi-diagram-resize', onAsyncContentGrow);
    el.addEventListener('yi-tables-fitted', onAsyncContentGrow);
    el.addEventListener('yi-content-resize', onAsyncContentGrow);
    el.addEventListener('load', onImgLoad, true);
    return () => {
      boxRo.disconnect();
      el.removeEventListener('yi-diagram-resize', onAsyncContentGrow);
      el.removeEventListener('yi-tables-fitted', onAsyncContentGrow);
      el.removeEventListener('yi-content-resize', onAsyncContentGrow);
      el.removeEventListener('load', onImgLoad, true);
    };
  }, []);

  // A message we just sent: go back to the bottom wherever we are
  const lastUser = useMemo(() => {
    for (let i = items.length - 1; i >= 0; i--) if (items[i].k === 'user') return items[i].key;
    return '';
  }, [items]);
  const seenUser = useRef<{ key: string | null; user: string }>({ key: scrollKey, user: lastUser });
  useEffect(() => {
    if (seenUser.current.key === scrollKey && lastUser && seenUser.current.user && lastUser !== seenUser.current.user) {
      toBottom();
    }
    seenUser.current = { key: scrollKey, user: lastUser };
  }, [lastUser, scrollKey]);

  const seenJumpNonce = useRef(0);
  const handledJumpNonce = useRef(0);
  const jumpStartedLoaded = useRef(true);
  const focused = useRef<string | null>(null);
  const focusFlashTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const focusFlashElRef = useRef<Element | null>(null);

  useEffect(() => {
    if (prevScrollKeyRef.current === scrollKey) return;
    prevScrollKeyRef.current = scrollKey;
    const nextSaved = scrollKey && focusSeq == null ? getChatScrollState(scrollKey) : null;
    stick.current = nextSaved ? nextSaved.stick : true;
    pendingRestoreRef.current = nextSaved && !nextSaved.stick ? nextSaved : null;
    restoringScrollRef.current = false;
    setLimit(Math.max(PAGE, nextSaved?.limit ?? PAGE));
    setAway(false);
    setSelectingText(null);
    setRewindTarget(null);
    setChatSearchOpen(false);
    keepFrom.current = null;
    if (!autoOlderAfterRewindRef.current.startsWith(`${scrollKey ?? ''}:`)) {
      autoOlderAfterRewindRef.current = '';
    }
    focused.current = null;
    seenJumpNonce.current = 0;
    handledJumpNonce.current = 0;
    jumpStartedLoaded.current = true;
    stickyShownRef.current = false;
    lastPromptReport.current = { activeSeq: null, stickyVisible: false };
    onPromptScrollState?.({ activeSeq: null, stickyVisible: false });
  }, [scrollKey]); // eslint-disable-line react-hooks/exhaustive-deps

  // Reset scroll state if the active session is cleared (/clear) while mounted
  useEffect(() => {
    const prev = prevEventsStateRef.current;
    if (prev.key === scrollKey && prev.len > 0 && events.length === 0 && !initialSyncPending) {
      pendingRestoreRef.current = null;
      restoringScrollRef.current = false;
      stick.current = true;
      setLimit(PAGE);
      setAway(false);
      if (scrollKey) deleteChatScrollState(scrollKey);
    }
    prevEventsStateRef.current = { key: scrollKey, len: events.length };
  }, [events.length, initialSyncPending, scrollKey]);

  useEffect(() => {
    schedulePromptScroll();
  }, [blocks, promptSeqs, info?.id]);

  useEffect(
    () => () => {
      if (focusFlashTimerRef.current) {
        clearTimeout(focusFlashTimerRef.current);
        focusFlashTimerRef.current = null;
      }
      focusFlashElRef.current?.classList.remove('flash');
      focusFlashElRef.current = null;
    },
    [],
  );

  // Jump to a given message: if it isn't loaded yet, keep fetching older ones until we find it or reach the start
  useEffect(() => {
    if (focusSeq == null) return;
    const focusKey = `${focusSeq}:${focusNonce ?? 0}`;
    if (focused.current === focusKey) return;
    const el = ref.current?.querySelector(`[data-key="e${focusSeq}"]`);
    if (el) {
      focused.current = focusKey;
      pendingRestoreRef.current = null;
      restoringScrollRef.current = false;
      stick.current = false;
      el.scrollIntoView({ block: 'center' });
      if (focusFlashTimerRef.current) {
        clearTimeout(focusFlashTimerRef.current);
        focusFlashTimerRef.current = null;
      }
      if (focusFlashElRef.current && focusFlashElRef.current !== el) {
        focusFlashElRef.current.classList.remove('flash');
      }
      el.classList.remove('flash');
      void (el as HTMLElement).offsetWidth;
      el.classList.add('flash');
      focusFlashElRef.current = el;
      focusFlashTimerRef.current = setTimeout(() => {
        el.classList.remove('flash');
        if (focusFlashElRef.current === el) focusFlashElRef.current = null;
        focusFlashTimerRef.current = null;
      }, 2400);
      saveScrollSnapshot();
      return;
    }
    const first = events.find((e) => e.seq > 0)?.seq ?? Infinity;
    if (first > focusSeq && hasMore && !loadingOlder && onLoadOlder) {
      onLoadOlder(focusSeq);
    } else if (items.length > shown.length) {
      const idx = items.findIndex((x) => x.key === `e${focusSeq}`);
      const needed = idx >= 0 ? Math.max(PAGE, items.length - idx + 20) : items.length;
      if (needed > limit) setLimit(needed);
    } else if (loaded && !loading && !hydrating && !syncing && !hasMore && !loadingOlder && items.length <= shown.length) {
      // Stream has fully settled with all history rendered and target seq no longer exists (e.g. /clear or rewind)
      focused.current = focusKey;
    }
  });

  // Explicit prompt jump (from outline, tick rail, sticky bar, or Alt+Shift+Up/Down)
  useEffect(() => {
    if (!jumpReq) return;
    if (seenJumpNonce.current !== jumpReq.nonce) {
      seenJumpNonce.current = jumpReq.nonce;
      jumpStartedLoaded.current = !!ref.current?.querySelector(`[data-key="e${jumpReq.seq}"]`);
    }
    if (handledJumpNonce.current === jumpReq.nonce) return;
    pendingRestoreRef.current = null;
    restoringScrollRef.current = false;
    stick.current = false;
    keepFrom.current = null;
    const box = ref.current;
    const el = box?.querySelector(`[data-key="e${jumpReq.seq}"]`) as HTMLElement | null;
    if (el && box) {
      handledJumpNonce.current = jumpReq.nonce;
      const top = el.getBoundingClientRect().top - box.getBoundingClientRect().top + box.scrollTop - 18;
      const smooth = jumpStartedLoaded.current;
      box.scrollTo({ top: Math.max(0, top), behavior: smooth ? 'smooth' : 'auto' });
      if (!smooth) saveScrollSnapshot();
      el.classList.remove('flash');
      void el.offsetWidth;
      el.classList.add('flash');
      setTimeout(() => el.classList.remove('flash'), 2400);
      jumpStartedLoaded.current = true;
      onJumpDone?.();
      schedulePromptScroll();
      return;
    }
    const jumpIdx = items.findIndex((x) => x.key === `e${jumpReq.seq}`);
    if (jumpIdx >= 0) {
      jumpStartedLoaded.current = false;
      const needed = Math.max(PAGE, items.length - jumpIdx + 20);
      if (needed > limit) setLimit(needed);
      return;
    }
    const first = events.find((e) => e.seq > 0)?.seq ?? Infinity;
    if (first > jumpReq.seq && hasMore && !loadingOlder && onLoadOlder) {
      jumpStartedLoaded.current = false;
      onLoadOlder(jumpReq.seq);
    } else if (!hasMore && !loadingOlder) {
      handledJumpNonce.current = jumpReq.nonce;
      jumpStartedLoaded.current = true;
      onJumpDone?.();
    }
  });

  // The last group/process counts as running (expanded, timed) while it's in this turn and the reply body hasn't started;
  // skip trailing non-terminating inline Bot cards (e.g. an approval card emitted mid-turn) so we never duplicate the fold or spinner.
  let tailIdx = blocks.length - 1;
  while (
    tailIdx >= 0 &&
    (blocks[tailIdx].k === 'bot_interaction' ||
      blocks[tailIdx].k === 'connector_offer' ||
      blocks[tailIdx].k === 'bot_memory_receipt')
  ) {
    tailIdx--;
  }
  const tailBlock = tailIdx >= 0 ? blocks[tailIdx] : undefined;
  const tailGroup = tailBlock?.k === 'group' && !!busy && !tailLiveText.trim() && liveKeys.has(tailBlock.items[0].key) ? tailBlock : null;
  const tailBotProc = tailBlock?.k === 'bot_process' && tailBlock.running ? tailBlock : null;
  const lastTurnKey = useMemo(() => {
    for (let i = blocks.length - 1; i >= 0; i--) if (blocks[i].k === 'turn') return blocks[i].key;
    return '';
  }, [blocks]);


  const ONBOARDING_WAIT_MS = 20_000;
  const onboardingSeenRef = useRef<{ id: string; at: number } | null>(null);
  if (info?.id && onboardingSeenRef.current?.id !== info.id) {
    onboardingSeenRef.current = { id: info.id, at: Date.now() };
  }
  const [onboardingTick, setOnboardingTick] = useState(0);
  const computeOnboardingElapsed = () => {
    if (!info?.createdAt) return ONBOARDING_WAIT_MS;
    const now = Date.now();
    const seenAt = onboardingSeenRef.current?.id === info.id ? onboardingSeenRef.current.at : now;
    const localElapsed = Math.max(0, now - seenAt);
    const rawElapsed = now - info.createdAt;
    // Host clock ahead of client clock: anchor on local first-seen time so the spinner cannot stick indefinitely.
    if (info.createdAt > seenAt + 2_000 || rawElapsed < 0) {
      return localElapsed;
    }
    const clampedElapsed = Math.max(0, rawElapsed);
    // Remote host clock behind client clock by >20s: allow up to 20s local wait for a freshly created un-exited Bot session.
    const hostSpan = Math.max(0, (info.updatedAt ?? info.createdAt) - info.createdAt);
    if (
      clampedElapsed >= ONBOARDING_WAIT_MS &&
      host?.kind !== 'local' &&
      info.status !== 'exited' &&
      info.status !== 'error' &&
      hostSpan < ONBOARDING_WAIT_MS
    ) {
      return localElapsed;
    }
    return Math.max(clampedElapsed, localElapsed);
  };
  const onboardingElapsed = computeOnboardingElapsed();
  const onboardingWaiting =
    blocks.length === 0 &&
    !busy &&
    rawSyncState.phase === 'none' &&
    !tailLiveText.trim() &&
    isBotChat &&
    !!info?.createdAt &&
    onboardingElapsed < ONBOARDING_WAIT_MS;
  useEffect(() => {
    if (!onboardingWaiting || !info?.createdAt) return;
    const remaining = Math.min(ONBOARDING_WAIT_MS, Math.max(0, ONBOARDING_WAIT_MS - computeOnboardingElapsed()));
    const timer = window.setTimeout(() => setOnboardingTick((n) => n + 1), remaining + 20);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [onboardingWaiting, info?.id, info?.createdAt, onboardingTick]);

  const desktopCtx = useMemo(() => (hostId && info?.id ? { hostId, sessionId: info.id } : null), [hostId, info?.id]);
  const imgCtx = useMemo<ImgCtx | null>(
    () => (hostId ? { hostId, hostName: host?.name ?? hostId, local: host?.kind === 'local', cwd: info?.cwd, sessionId: info?.id } : null),
    [hostId, host?.name, host?.kind, info?.cwd, info?.id],
  );

  const subagentCtxVal = useMemo(
    () => ({ hostId, sessionId: info?.id, tool: info?.tool, inSubagentView }),
    [hostId, info?.id, info?.tool, inSubagentView],
  );

  const syncBadgeText = syncFloat
    ? syncFloat.phase === 'error'
      ? onRetrySync
        ? t('syncBadgeFailedRetry')
        : t('syncFailed')
      : syncFloat.phase === 'connecting'
        ? t('syncBadgeConnecting')
        : syncFloat.hasVisibleContent
          ? t('syncBadgeSyncing')
          : t('syncBadgeLoading')
    : '';
  const syncBadgeLabel = syncFloat
    ? syncFloat.phase === 'error'
      ? onRetrySync
        ? t('syncBadgeFailedRetry')
        : t('syncFailed')
      : syncFloat.phase === 'connecting'
        ? t('connectingToHostToSync')
        : syncFloat.hasVisibleContent
          ? t('syncingLatestMessages')
          : t('fetchingMessagesFromHost')
    : '';
  const syncBadgeTitle =
    syncFloat?.phase === 'error' && syncFloat.error
      ? `${syncBadgeLabel}: ${syncFloat.error}`
      : syncBadgeLabel;

  return (
    <ImgContext.Provider value={imgCtx}>
    <DesktopCtx.Provider value={desktopCtx}>
    <SubagentCtx.Provider value={subagentCtxVal}>
    <div
      className="chat modern"
      ref={ref}
      onScroll={onScroll}
      onClick={(e) => {
        // Click an image in a reply to enlarge it
        const t = e.target as HTMLElement;
        if (t.tagName === 'IMG' && t.closest('.md') && !t.closest('.mermaid-block, .embed-slot-box')) {
          openImage((t as HTMLImageElement).src, hostId && info?.id ? { hostId, sessionId: info.id } : undefined);
        }
      }}
      onContextMenu={(e) => {
        const t = e.target as HTMLElement;
        if (t.tagName === 'IMG' && t.closest('.md') && !t.closest('.mermaid-block, .embed-slot-box')) {
          imageMenu(e, (t as HTMLImageElement).src, hostId && info?.id ? { target: { hostId, sessionId: info.id } } : undefined);
        }
      }}
    >
      <ChatSearchBar
        open={chatSearchOpen}
        onClose={() => setChatSearchOpen(false)}
        containerRef={ref}
        contentRev={`${events.length}:${lastEventSeq}:${shown.length}:${livePart.allLiveTextLen}:${livePart.anchored.length}`}
      />
      {!inSubagentView && <SelectionQuoteBar containerRef={ref} sessionId={info?.id} source="chat" />}
      {syncFloat && (
        <div
          className="chat-sync-float-anchor"
          aria-hidden={syncFloat.leaving || undefined}
        >
          <div
            className={`chat-sync-badge${syncFloat.phase === 'error' ? ' is-error' : ''}${syncFloat.leaving ? ' is-leaving' : ''}`}
            role={syncFloat.phase === 'error' ? 'alert' : 'status'}
            title={syncBadgeTitle}
            aria-label={syncBadgeLabel}
          >
            {syncFloat.phase === 'error' ? (
              onRetrySync ? (
                <button
                  type="button"
                  className="chat-sync-badge-btn"
                  disabled={syncFloat.leaving}
                  tabIndex={syncFloat.leaving ? -1 : undefined}
                  aria-label={syncBadgeLabel}
                  onClick={syncFloat.leaving ? undefined : onRetrySync}
                >
                  <Icon name="refresh" size={14} />
                  <span className="chat-sync-badge-text">{syncBadgeText}</span>
                </button>
              ) : (
                <>
                  <Icon name="alert" size={14} />
                  <span className="chat-sync-badge-text">{syncBadgeText}</span>
                </>
              )
            ) : (
              <>
                <StatusSpinner size={15} />
                <span className="chat-sync-badge-text">{syncBadgeText}</span>
              </>
            )}
          </div>
        </div>
      )}
      <div className="chat-inner">
        {canOlder && (
          <button className="link-btn small center" disabled={loadingOlder} onClick={older}>
            {loadingOlder ? t('loadingEarlierMessages') : t('showEarlierMessages')}
          </button>
        )}
        {blocks.map((it) => {
          switch (it.k) {
            case 'bot_process':
              return (
                <BotProcessFold
                  key={it.key}
                  block={it}
                  liveThought={it === tailBotProc && tailLiveThought.trim() ? tailLiveThought : undefined}
                  liveThoughtTruncated={it === tailBotProc ? tailLiveThoughtTruncated : undefined}
                  clockOffsetMs={clockOffsetMs}
                  cwd={info?.cwd}
                  hostId={hostId}
                  sessionId={info?.id}
                />
              );
            case 'group':
              return (
                <ActGroup
                  key={it.key}
                  items={it.items}
                  running={it === tailGroup}
                  end={it.end}
                  liveThought={it === tailGroup && tailLiveThought.trim() ? tailLiveThought : undefined}
                  liveThoughtTruncated={it === tailGroup ? tailLiveThoughtTruncated : undefined}
                  clockOffsetMs={clockOffsetMs}
                  cwd={info?.cwd}
                  hostId={hostId}
                  sessionId={info?.id}
                />
              );
            case 'user': {
              if (it.origin === ENGINE_ORIGIN)
                return (
                  <div key={it.key} data-key={it.key} className="msg-engine">
                    <EngineNote text={it.text} />
                  </div>
                );
              if (it.origin === SCHEDULE_ORIGIN) {
                const parsedSched = parseScheduleMessage(it.text);
                const tSched = getT('schedule');
                const title = parsedSched?.name?.trim() || tSched('triggerDefaultName');
                const body = parsedSched?.body ?? it.text;
                const triggerLabel = parsedSched?.expr
                  ? parsedSched.expr
                  : parsedSched?.trigger === 'once'
                    ? tSched('kindOnce')
                    : '';
                return (
                  <div key={it.key} data-key={it.key} data-seq={it.seq} data-prompt-seq={it.seq} className="msg-schedule">
                    <div className="msg-schedule-card">
                      <div className="msg-schedule-head">
                        <Icon name="clock" size={13} />
                        <span className="msg-schedule-badge">{tSched('triggerBadge')}</span>
                        <strong className="msg-schedule-name truncate">{title}</strong>
                        {triggerLabel && <code className="msg-schedule-expr">{triggerLabel}</code>}
                        {parsedSched?.run != null && (
                          <span className="muted small">#{parsedSched.run}</span>
                        )}
                      </div>
                      <div className="msg-schedule-body">{body}</div>
                    </div>
                  </div>
                );
              }
              const ownerSplit = it.origin === OWNER_SYNC_ORIGIN ? splitLeadingEngineBlocks(it.text) : null;
              const userRawText = ownerSplit ? ownerSplit.body : it.text;
              const parsed = parseContextMessage(userRawText);
              const followUp = parseFindingFollowUp(parsed.text);
              const shownText = followUp.text;
              const userMediaRefs = imgCtx ? extractUserMediaPaths(shownText) : [];
              const canReedit = !!onReedit && !!(shownText.trim() || parsed.refs.length > 0 || it.images.length > 0);
              const canRewind = !busy && !inSubagentView && !!hostId && !!info && info.mode === 'structured' && !info.sideChat && !info.review && !info.bot;
              const isUserCopied = copiedUserKey === it.key;
              const userActionButtons = () => (
                <>
                  {canRewind && (
                    <button
                      type="button"
                      className="m-act-btn"
                      title={t('rewindToHere')}
                      aria-label={t('rewindToHere')}
                      onClick={(e) => {
                        const rect = e.currentTarget.getBoundingClientRect();
                        const covered = (info?.checkpoints ?? []).filter((c) => c.userSeq >= it.seq);
                        const ckpt =
                          covered.find((c) => c.userSeq === it.seq) ??
                          covered[0];
                        setRewindTarget({
                          seq: it.seq,
                          preview: shownText.trim().slice(0, 140),
                          checkpoint: ckpt,
                          checkpoints: covered,
                          anchorRect: rect,
                        });
                      }}
                    >
                      <Icon name="undo" size={13} />
                    </button>
                  )}
                  {canReedit && (
                    <button
                      type="button"
                      className="m-act-btn"
                      title={t('reeditMessage')}
                      aria-label={t('reeditMessage')}
                      onClick={() => onReedit!({ seq: it.seq, ts: it.ts, rawText: userRawText, images: it.images })}
                    >
                      <Icon name="reply" size={13} />
                    </button>
                  )}
                  {shownText.trim() && (
                    <>
                      <button
                        type="button"
                        className={`m-act-btn ${isUserCopied ? 'copied' : ''}`.trim()}
                        title={isUserCopied ? t('copied') : t('copyMessage')}
                        aria-label={isUserCopied ? t('copied') : t('copyMessage')}
                        onClick={() => void copyUserMsg(it.key, shownText)}
                      >
                        <Icon name={isUserCopied ? 'check' : 'copy'} size={13} />
                      </button>
                      <button
                        type="button"
                        className="m-act-btn mobile-select-btn"
                        title={t('selectText')}
                        aria-label={t('selectText')}
                        onClick={() => setSelectingText(shownText)}
                      >
                        <Icon name="text" size={13} />
                      </button>
                    </>
                  )}
                </>
              );
              const userBubble = (
                <div
                  key={ownerSplit && !isBotChat ? undefined : it.key}
                  data-key={it.key}
                  data-seq={it.seq}
                  data-prompt-seq={it.seq}
                  className="msg-user"
                >
                  {it.images.length > 0 && hostId && info && (
                    <div className="msg-imgs">
                      {it.images.map((img) => (
                        <MsgImage key={img.id} hostId={hostId} sessionId={info.id} img={img} />
                      ))}
                    </div>
                  )}
                  {parsed.refs.length > 0 && (
                    <ContextRefBar refs={parsed.refs} hostId={hostId} sessionId={info?.id} cwd={info?.cwd} className="msg-refs" />
                  )}
                  {followUp.ref && (
                    <div className="msg-review-ref">
                      <Icon name="review" size={12} />
                      {followUp.ref.file && (
                        <span className="mono msg-review-ref-loc">
                          {followUp.ref.file}
                          {followUp.ref.line ? `:${followUp.ref.line}` : ''}
                        </span>
                      )}
                      {followUp.ref.title && <span className="truncate">{followUp.ref.title}</span>}
                    </div>
                  )}
                  {shownText.trim() && <div className="bubble">{shownText}</div>}
                  {userMediaRefs.length > 0 && imgCtx && (
                    <div className="msg-user-media">
                      {userMediaRefs.map((m) => (
                        <ChatMediaCard
                          key={`${m.kind}:${m.path}`}
                          kind={m.kind}
                          sourceKind="file"
                          src={m.path}
                          ctx={imgCtx}
                          compact
                        />
                      ))}
                    </div>
                  )}
                  <div className="msg-user-actions">
                    <span className="msg-time">{fullTime(it.ts)}</span>
                    {userActionButtons()}
                  </div>
                </div>
              );
              if (!ownerSplit || isBotChat) return userBubble;
              return (
                <Fragment key={it.key}>
                  <div className="msg-engine">
                    <EngineNote text={ownerSplit.prefix} />
                  </div>
                  {userBubble}
                </Fragment>
              );
            }
            case 'text':
              if (it.streaming) {
                return <LiveMarkdown key={it.key} text={it.text} truncated={it.truncated} />;
              }
              if (it.ask) {
                // Async question: waiting ones are pinned above the input box; answered or skipped ones show here as a card
                const skipped = skippedAsks?.includes(it.ask.id);
                if (it.ask.answer !== undefined || skipped)
                  return (
                    <div key={it.key} data-key={it.key}>
                      <AsyncAskCard ask={it.ask} tool={info?.tool} toolLabel={info ? formatSessionToolLabel(info, hostAcpAgents, hostAgentsList) : undefined} skipped={skipped} />
                    </div>
                  );
                if (pendingOutside) return null;
              }
              return (
                <div key={it.key} data-key={it.key} data-seq={it.seq} className="tl tl-text msg-assistant">
                  <span className="tl-dot" />
                  <Markdown text={it.text} />
                </div>
              );
            case 'perm':
              // Pending permissions are pinned above the input box by the parent; don't repeat them here
              if (!it.resolved && pendingOutside) return null;
              return <PermissionCard key={it.key} it={it} onAnswer={onAnswer} />;
            case 'plan':
              return <Plan key={it.key} plan={it.plan} busy={!!busy} />;
            case 'turn': {
              const ckpt = ckptByEndSeq.get(it.seq);
              return (
                <ModernTurnFooter
                  key={it.key}
                  it={it}
                  latest={it.key === lastTurnKey}
                  checkpoint={ckpt}
                  onOpenTurnDiff={onOpenTurnDiff}
                  onBringBack={onBringBack}
                  onSelectText={setSelectingText}
                  onSaveNote={(replyText) => {
                    const src = effectiveNotesSrc() ?? '';
                    const linkHost = hostId ? (src ? unmapHost(src, hostId) ?? hostId : hostId) : undefined;
                    const project = info?.cwd?.split(/[\\/]/).filter(Boolean).pop();
                    openQuickCapture({
                      title: info?.title ? `${info.title} — Note` : undefined,
                      body: replyText,
                      project,
                      linkHostId: linkHost,
                      linkSessionId: info?.id,
                    });
                  }}
                />
              );
            }
            case 'bgdone':
              return <BgTaskNote key={it.key} it={it} />;
            case 'desktop':
              return <DesktopAction key={it.key} ev={it.ev} hostId={hostId} sessionId={info?.id} />;
            case 'note':
              return (
                <div key={it.key} className={`note note-${it.tone}`}>
                  {it.text}
                </div>
              );
            case 'compact':
              // Only a still-open compaction (not closed by turn_end / interrupted / process exit or new start) is live;
              // Kiro compacts after its /compact turn has ended, while the session is idle
              return (
                <CompactNote
                  key={it.key}
                  ev={it.ev}
                  live={isCompactLive(it.key, activeCompactKey, allowIdleCompact, info?.status)}
                />
              );
            case 'limit':
              return <LimitNote key={it.key} it={it} live={it.key === lastLimitKey} hostId={hostId} info={info} />;
            case 'handoff':
              return <HandoffNote key={it.key} ev={it.ev} hostId={hostId} />;
            case 'account_switched':
              return <AccountSwitchedNote key={it.key} ev={it.ev} />;
            case 'memory':
              return <MemoryEventCard key={it.key} ev={it.ev} hostId={hostId} cwd={info?.cwd} />;
            case 'console_action':
              return <ConsoleActionCard key={it.key} ev={it.ev} hostId={hostId} />;
            case 'connector_offer':
              return <ConnectorOfferCard key={it.key} ev={it.ev} hostId={hostId} />;
            case 'bot_memory_receipt':
              return <BotMemoryReceiptRow key={it.key} ev={it.ev} hostId={hostId} />;
            case 'bot_interaction':
              return <BotInteractionCard key={it.key} ev={it.ev} hostId={hostId} sessionId={info?.id} />;
          }
        })}
        {!isBotChat && tailLiveThought.trim() && !tailLiveText.trim() && !tailGroup && (
          <ActGroup
            key="live-think"
            items={[]}
            running
            end={null}
            liveThought={tailLiveThought}
            liveThoughtTruncated={tailLiveThoughtTruncated}
            liveStartLocal={liveThoughtStartLocal}
            clockOffsetMs={clockOffsetMs}
          />
        )}
        {isBotChat && tailLiveThought.trim() && !tailLiveText.trim() && !tailBotProc && (
          <BotProcessFold
            key="live-bot-think"
            block={{
              k: 'bot_process',
              key: 'live-bot-think',
              items: [],
              enginePrefixes: [],
              startTs: liveThoughtStartLocal ?? lastChange.current,
              endTs: null,
              hasFinalReply: false,
              running: true,
            }}
            liveThought={tailLiveThought}
            liveThoughtTruncated={tailLiveThoughtTruncated}
            startTsIsLocal
            cwd={info?.cwd}
            hostId={hostId}
            sessionId={info?.id}
          />
        )}
        {tailLiveText.trim() && <LiveMarkdown text={tailLiveText} truncated={tailLiveTextTruncated} />}
        {busy && !compactingTail && !tailLiveText.trim() && !tailLiveThought.trim() && !tailBotProc && !tailGroup?.items.some((x) => x.k === 'tool' && !x.result) && (
          <ModernWaiting key={`${scrollKey ?? ''}:${lastEventSeq}`} since={lastChange.current} starting={info?.status === 'starting'} />
        )}
        {fallbackPendingInteractions.map((ev) => (
          <BotInteractionCard key={`bi-fb-${ev.interactionId}`} ev={ev} hostId={hostId} sessionId={info?.id} />
        ))}
        {fallbackReadyEvents.map((ev) => (
          <BotInteractionCard key={`br-fb-${ev.interactionId}`} ev={ev} hostId={hostId} sessionId={info?.id} />
        ))}
        {fallbackQuestionTasks.map((qt) => (
          <div key={`qt-fb-${qt.id}:${qt.lastReport?.at ?? 0}`} className="bot-chat-question-wrap">
            <TaskQuestionCard task={qt} src={normSrc(hostId)} showTaskLink />
          </div>
        ))}
        {blocks.length === 0 &&
          fallbackPendingInteractions.length === 0 &&
          fallbackReadyEvents.length === 0 &&
          fallbackQuestionTasks.length === 0 &&
          !busy &&
          rawSyncState.phase === 'none' &&
          !tailLiveText.trim() && (
          onboardingWaiting ? (
            <div className="empty bot-greeting-wait">
              <span className="spinner mini" />
              <span>{tBots('botOnboardingWaiting')}</span>
            </div>
          ) : (
            <div className="empty">{isBotChat ? tBots('botEmptyChatHint') : t('sendAMessageToStart')}</div>
          )
        )}
        {away && (
          <button className="jump-bottom" title={t('jumpToBottom')} onClick={() => toBottom(true)}>
            <Icon name="arrow-down" size={16} />
            {busy && <span className="jump-live" />}
          </button>
        )}
      </div>
    </div>
    {selectingText !== null && createPortal(<SelectTextModal text={selectingText} sessionId={info?.id} onClose={() => setSelectingText(null)} />, document.body)}
    {rewindTarget && prevScrollKeyRef.current === scrollKey && hostId && info && createPortal(<RewindPopover hostId={hostId} sessionId={info.id} target={rewindTarget} onClose={() => setRewindTarget(null)} />, document.body)}
    </SubagentCtx.Provider>
    </DesktopCtx.Provider>
    </ImgContext.Provider>
  );
});

/** Background-task finished notice: icon + status + one-line label; subagent notices click directly to open details, bash notices expand inline */
function BgTaskNote({ it }: { it: Extract<Item, { k: 'bgdone' }> }) {
  useLang();
  const [open, setOpen] = useState(false);
  const { hostId: subHostId, sessionId: subSessionId, tool: subTool, inSubagentView } = useContext(SubagentCtx);
  const icon = it.status === 'done' ? 'check' : it.status === 'failed' ? 'x' : it.status === 'stopped' ? 'stop' : 'terminal';
  const canInspect = !!(it.subagent && it.taskId && subHostId && subSessionId && !inSubagentView);
  const mappedStatus = it.status === 'done' ? 'completed' : it.status === 'failed' ? 'failed' : it.status === 'stopped' ? 'stopped' : 'completed';
  const onClick = () => {
    if (canInspect && it.taskId && subHostId && subSessionId) {
      openSubagentInspector(subHostId, subSessionId, {
        taskId: it.taskId,
        title: it.what || it.label,
        tool: subTool,
        status: mappedStatus,
      });
      return;
    }
    setOpen((v) => !v);
  };
  return (
    <button
      type="button"
      className={`bgdone bgdone-${it.status} ${open ? 'open' : ''} ${canInspect ? 'bgdone-clickable' : ''}`}
      title={canInspect ? (it.what ? `${it.what} · ${t('inspectSubagent')}` : t('inspectSubagent')) : (open ? undefined : it.what)}
      onClick={onClick}
    >
      <span className="bgdone-icon"><Icon name={icon} size={12} /></span>
      <span className="bgdone-label">{it.label}</span>
      {it.what && <code className="bgdone-what">{it.what}</code>}
      {canInspect && (
        <span className="bgdone-chev" aria-hidden="true">
          <Icon name="chevron" size={12} />
        </span>
      )}
    </button>
  );
}

function DesktopAction({ ev, hostId, sessionId }: { ev: GatewayEvent; hostId?: string; sessionId?: string }) {
  useLang();
  const x = gatewayText(ev);
  const status = x.status[ev.status] ?? x.status.interrupted;
  return <div className="computer-use-action">
    <div className="computer-use-action-head"><Icon name={ev.kind === 'browser_use' ? 'globe' : 'laptop'} size={15} /><strong>{x.action}</strong><span className="muted small">{status}</span></div>
    {ev.message && <div className="muted small truncate">{ev.message}</div>}
    {!!ev.durationMs && <div className="muted small">{x.elapsed}</div>}
    {!!ev.images?.length && hostId && sessionId && <div className="computer-use-images">{ev.images.map((img) => <MsgImage key={img.id} hostId={hostId} sessionId={sessionId} img={img} />)}</div>}
  </div>;
}

function MemoryEventCard({ ev, hostId, cwd }: { ev: MemoryEvent; hostId?: string; cwd?: string }) {
  useLang();
  const m = getT('memory');
  const [state, setState] = useState<'idle' | 'reverted' | 'approved' | 'rejected'>('idle');
  const [busy, setBusy] = useState(false);
  const [editor, setEditor] = useState<{ kind: 'edit' | 'review'; initial: MemoryEditorInit } | null>(null);

  const scopeLabel =
    ev.scope === 'global'
      ? m('scopeGlobalShort')
      : ev.projectName
        ? m('scopeProjectNamed', { name: ev.projectName })
        : m('scopeProjectShort');
  const isPending = ev.action === 'pending_save' || ev.action === 'pending_delete';
  const heading =
    ev.action === 'deleted'
      ? m('timelineDeleted', { scope: scopeLabel, title: ev.title || ev.id })
      : ev.action === 'pending_save'
        ? m('timelinePendingSave', { scope: scopeLabel, title: ev.title || ev.id })
        : ev.action === 'pending_delete'
          ? m('timelinePendingDelete', { scope: scopeLabel, title: ev.title || ev.id })
          : m('timelineSaved', { scope: scopeLabel, title: ev.title || ev.id });

  const undo = async () => {
    if (!hostId || !ev.undoId) return;
    setBusy(true);
    try {
      await rpc(hostId, 'memory.undo', { undoId: ev.undoId });
      setState('reverted');
      toast(m('undone'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const resolvePending = async (approve: boolean) => {
    if (!hostId || !ev.pendingId) return;
    setBusy(true);
    try {
      await rpc(hostId, 'memory.resolvePending', { pendingId: ev.pendingId, approve });
      setState(approve ? 'approved' : 'rejected');
      toast(approve ? m('approved') : m('rejected'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const openEdit = async () => {
    if (!hostId) return;
    setBusy(true);
    try {
      if (isPending && ev.pendingId) {
        const list = await rpc<MemoryListResponse>(hostId, 'memory.list', { cwd });
        const found = list.pending.find((x) => x.pendingId === ev.pendingId);
        if (!found) {
          toast(m('timelineRejected'));
          return;
        }
        setEditor({
          kind: 'review',
          initial: {
            scope: found.scope,
            projectKey: found.projectKey,
            cwd,
            id: found.id,
            title: found.title,
            description: found.description,
            mode: found.mode,
            tags: found.tags,
            content: found.content,
            pendingId: found.pendingId,
          },
        });
      } else {
        const entry = await rpc<MemoryEntry>(hostId, 'memory.get', {
          scope: ev.scope,
          projectKey: ev.projectKey ?? undefined,
          cwd,
          id: ev.id,
        });
        setEditor({
          kind: 'edit',
          initial: {
            scope: entry.scope,
            projectKey: entry.projectKey,
            cwd,
            id: entry.id,
            prevId: entry.id,
            title: entry.title,
            description: entry.description,
            mode: entry.mode,
            tags: entry.tags ?? [],
            content: entry.content,
          },
        });
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={`mem-timeline-card ${isPending && state === 'idle' ? 'pending' : ''}`}>
      <div className="mem-timeline-head">
        <Icon name="book" size={14} />
        <strong className="small">{heading}</strong>
        <code className="muted small">{ev.id}</code>
        {state === 'reverted' && <span className="acc-badge acc-badge-muted">{m('timelineReverted')}</span>}
        {state === 'approved' && <span className="acc-badge acc-badge-ok">{m('timelineApproved')}</span>}
        {state === 'rejected' && <span className="acc-badge acc-badge-muted">{m('timelineRejected')}</span>}
      </div>
      {ev.description && <div className="muted small">{ev.description}</div>}
      {state === 'idle' && hostId && (
        <div className="mem-timeline-actions">
          {isPending ? (
            <>
              <button className="btn small primary" disabled={busy} onClick={() => resolvePending(true)}>
                {m('approve')}
              </button>
              {ev.action === 'pending_save' && (
                <button className="btn small" disabled={busy} onClick={openEdit}>
                  {m('editAndApprove')}
                </button>
              )}
              <button className="btn small" disabled={busy} onClick={() => resolvePending(false)}>
                {m('reject')}
              </button>
            </>
          ) : (
            <>
              {ev.action === 'saved' && (
                <button className="btn small" disabled={busy} onClick={openEdit}>
                  {m('edit')}
                </button>
              )}
              {ev.undoId && (
                <button className="btn small" disabled={busy} onClick={undo}>
                  {m('undo')}
                </button>
              )}
            </>
          )}
        </div>
      )}
      {editor && hostId &&
        createPortal(
          <MemoryEditorModal
            hostId={hostId}
            kind={editor.kind}
            initial={editor.initial}
            projects={[]}
            cwd={cwd}
            onSaved={() => {
              if (editor.kind === 'review') setState('approved');
            }}
            onClose={() => setEditor(null)}
          />,
          document.body,
        )}
    </div>
  );
}

function ConsoleActionCard({ ev, hostId }: { ev: ConsoleActionEvent; hostId?: string }) {
  useLang();
  const [busy, setBusy] = useState(false);
  const [localStatus, setLocalStatus] = useState<string | null>(null);
  const [localResult, setLocalResult] = useState<string | null>(null);
  const [localResultDetail, setLocalResultDetail] = useState<ErrorDetail | null>(null);
  const [showArgs, setShowArgs] = useState(false);

  const status = ev.status !== 'pending' ? ev.status : (localStatus ?? ev.status);
  const resultSummary = ev.resultSummary ?? localResult;
  const resultDetail = ev.resultDetail ?? localResultDetail;
  const isPending = status === 'pending';
  const fq = `${ev.domain}.${ev.action}`;
  const hasArgs = ev.args != null && typeof ev.args === 'object' && Object.keys(ev.args as Record<string, unknown>).length > 0;

  const badge =
    status === 'pending'
      ? { cls: 'acc-badge acc-badge-warn', text: t('consoleActionPending') }
      : status === 'approved'
        ? { cls: 'acc-badge acc-badge-ok', text: t('consoleActionApproved') }
        : status === 'executed'
          ? { cls: 'acc-badge acc-badge-ok', text: t('consoleActionExecuted') }
          : status === 'failed'
            ? { cls: 'acc-badge acc-badge-err', text: t('consoleActionFailed') }
            : { cls: 'acc-badge acc-badge-muted', text: t('consoleActionRejected') };

  const resolve = async (approve: boolean) => {
    if (!hostId) return;
    setBusy(true);
    try {
      const res = await rpc<{ status?: string; resultSummary?: string; resultDetail?: ErrorDetail | null }>(hostId, 'console.resolveConfirm', {
        confirmId: ev.confirmId,
        approve,
      });
      setLocalStatus(res?.status ?? (approve ? 'approved' : 'rejected'));
      if (res?.resultSummary) setLocalResult(res.resultSummary);
      if (res?.resultDetail) setLocalResultDetail(res.resultDetail);
      toast(approve ? t('consoleActionApprovedToast') : t('consoleActionRejectedToast'));
    } catch (e) {
      const msg = rpcErrorMessage(e);
      if (rpcErrorKey(e) === 'console.confirmNotFound' || /confirmation request does not exist|already been handled/i.test(msg)) {
        setLocalStatus('rejected');
        setLocalResult(msg);
        setLocalResultDetail(rpcErrorDetail(e) ?? null);
      }
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={`mem-timeline-card ${isPending ? 'pending' : ''}`}>
      <div className="mem-timeline-head">
        <Icon name="shield" size={14} />
        <strong className="small">{t('consoleActionTitle')}</strong>
        <code className="muted small">{fq}</code>
        <span className={badge.cls}>{badge.text}</span>
      </div>
      {ev.summary && <div className="small">{ev.summary}</div>}
      {(resultSummary || resultDetail) && <div className="muted small">{trErr(resultSummary ?? '', resultDetail)}</div>}
      {hasArgs && showArgs && (
        <pre className="mono small" style={{ margin: '2px 0', overflowX: 'auto', maxHeight: 200 }}>
          {JSON.stringify(ev.args, null, 2)}
        </pre>
      )}
      <div className="mem-timeline-actions">
        {isPending && hostId && (
          <>
            <button type="button" className="btn small primary" disabled={busy} onClick={() => resolve(true)}>
              {t('consoleActionApprove')}
            </button>
            <button type="button" className="btn small" disabled={busy} onClick={() => resolve(false)}>
              {t('consoleActionReject')}
            </button>
          </>
        )}
        {hasArgs && (
          <button type="button" className="btn small ghost" onClick={() => setShowArgs((v) => !v)}>
            {showArgs ? t('hideDetails') : t('showDetails')}
          </button>
        )}
      </div>
    </div>
  );
}
