import { Fragment, memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { taskReadyRowToEvent } from '../botPending';
import { normSrc, unmapHost, useBots } from '../bots';
import { type ImgCtx } from '../chatImages';
import { mergeAnchoredLiveItems, partitionLiveSegments } from '../chatLivePlacement';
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
import { writeClipboard } from '../clipboard';
import { isCompactLive, isCompactingAtTail } from '../compactTimeline';
import { parseContextMessage } from '../contextRefs';
import { extractUserMediaPaths } from '../embedMarkdown';
import { getT, useLang } from '../i18n';
import { isPrimaryMod } from '../keyboard';
import { effectiveNotesSrc, openQuickCapture } from '../notes';
import { getActiveFocusElement, getActivePaneOwner, initPaneFocusTracking, isSecondaryPaneEl } from '../paneFocus';
import { isPlanTool } from '../plan';
import { parseFindingFollowUp } from '../reviewState';
import { parseScheduleMessage, SCHEDULE_ORIGIN } from '../scheduleMessage';
import {
  earliestLiveStartLocal,
  resolveChatSyncState,
  resolveWaitingSince,
  type LiveSegmentMeta,
} from '../sessionStream';
import { getHostClockOffset, skey, toast, useSessionLive, useStore } from '../store';
import { flushPendingTableFits } from '../tableEnhance';
import {
  agentCaps,
  sessionToolLabel as formatSessionToolLabel,
  type HostStatus,
  type HubEvent,
  type QuestionAnswer,
  type SessionInfo,
  type TurnCheckpoint,
} from '../types';
import { BotInteractionCard, BotMemoryReceiptRow, ConnectorOfferCard, interactionRowToEvent } from './BotChatCards';
import { TaskQuestionCard, fallbackReadyTasks, pendingInteractions, questionTasks } from './BotsSection';
import { ChatMediaCard } from './ChatMediaCard';
import { ChatSearchBar } from './ChatSearchBar';
import { ContextRefBar } from './ContextRefBar';
import { ENGINE_ORIGIN, EngineNote, OWNER_SYNC_ORIGIN, splitLeadingEngineBlocks } from './EngineNote';
import { Icon, StatusSpinner } from './Icon';
import { imageMenu } from './ImageMenu';
import { openImage } from './Lightbox';
import { RewindPopover, type RewindTarget } from './RewindPopover';
import { SelectionQuoteBar } from './SelectionQuoteBar';
import {
  ActGroup,
  BotProcessFold,
  ModernTurnFooter,
  ModernWaiting,
  fullTime,
  groupBotTurns,
  groupRuns,
  type MBlock,
} from './chat/activity';
import {
  AccountSwitchedNote,
  AsyncAskCard,
  BgTaskNote,
  CompactNote,
  ConsoleActionCard,
  DesktopAction,
  HandoffNote,
  LimitNote,
  MemoryEventCard,
  MsgImage,
  PermissionCard,
  Plan,
} from './chat/cards';
import { DesktopCtx, ImgContext, SubagentCtx, type Item, type UserReeditTarget } from './chat/contexts';
import { Markdown, SelectTextModal, selectingIn } from './chat/markdown';
import { buildItems } from './chat/timeline';
import { PAGE, STICK_BOTTOM_GAP_PX, useDelayedSyncState, useSyncFloatPresence } from './chat/useSyncFloat';

export type { UserReeditTarget, AsyncAsk } from './chat/contexts';
export { openAsyncAsk } from './chat/timeline';
export { loadSessionImageData, PlanList, AsyncAskCard, PermissionCard } from './chat/cards';

const t = getT('chatView');
const tBots = getT('bots');

/** Streaming body: don't refresh while the user is selecting text (or holding touch), otherwise each new chunk redraws the block and breaks selection */
const LiveMarkdown = memo(function LiveMarkdown({ text, truncated }: { text: string; truncated?: boolean }) {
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
  }, [shown, wakeTick]);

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
});

export const ChatView = memo(function ChatView({
  events,
  live,
  liveMeta,
  liveThinking,
  liveThinkingMeta,
  streamVersion,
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
  /** Omit to subscribe narrowly to live streaming buffers via `useSessionLive(skey(hostId, info.id))` without re-rendering parent containers. */
  live?: Map<string, string>;
  liveMeta?: Map<string, LiveSegmentMeta>;
  liveThinking?: Map<string, string>;
  liveThinkingMeta?: Map<string, LiveSegmentMeta>;
  /** Structural stream version from `useSessionStructure` so `React.memo` invalidates on in-place `events` mutations. */
  streamVersion?: number;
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
  void streamVersion;
  const scrollKey = hostId && info?.id ? skey(hostId, info.id) : null;
  const liveKey = live === undefined && !inSubagentView && scrollKey ? scrollKey : '';
  const liveSnap = useSessionLive(liveKey, !!liveKey);
  const effectiveLive = live ?? liveSnap.live;
  const effectiveLiveMeta = live !== undefined ? liveMeta : liveSnap.liveMeta;
  const effectiveLiveThinking = live !== undefined ? liveThinking : liveSnap.liveThinking;
  const effectiveLiveThinkingMeta = live !== undefined ? liveThinkingMeta : liveSnap.liveThinkingMeta;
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
  const copyUserMsg = useCallback(async (msgKey: string, text: string) => {
    const ok = await writeClipboard(text);
    toast(ok ? t('copied') : t('copyFailed'));
    if (!ok) return;
    setCopiedUserKey(msgKey);
    if (copyUserTimer.current) clearTimeout(copyUserTimer.current);
    copyUserTimer.current = setTimeout(() => setCopiedUserKey(null), 1500);
  }, []);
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
  const [scrollRestoreTick, setScrollRestoreTick] = useState(0);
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
    live: effectiveLive,
    liveMeta: effectiveLiveMeta,
    liveThinking: effectiveLiveThinking,
    liveThinkingMeta: effectiveLiveThinkingMeta,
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
    hasMore,
    loadingOlder,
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
      setAway((prev) => (prev === far ? prev : far));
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
  }, [
    scrollKey,
    scrollRestoreTick,
    blocks,
    tailLiveText,
    tailLiveTextTruncated,
    tailLiveThought,
    tailLiveThoughtTruncated,
    items.length,
    shown.length,
    limit,
    canOlder,
    loadingOlder,
    initialSyncPending,
    busy,
    skippedAsks,
    fallbackPendingInteractions,
    fallbackReadyEvents,
    fallbackQuestionTasks,
  ]);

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
    if (nextSaved && !nextSaved.stick) setScrollRestoreTick((n) => n + 1);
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
  }, [
    focusSeq,
    focusNonce,
    scrollKey,
    events,
    events.length,
    items,
    shown.length,
    limit,
    hasMore,
    loadingOlder,
    onLoadOlder,
    loaded,
    loading,
    hydrating,
    syncing,
  ]);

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
  }, [
    jumpReq,
    scrollKey,
    events,
    events.length,
    items,
    shown.length,
    limit,
    hasMore,
    loadingOlder,
    onLoadOlder,
    onJumpDone,
  ]);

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
        : syncFloat.phase === 'loading_older'
          ? t('syncBadgeLoading')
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
        : syncFloat.phase === 'loading_older'
          ? t('loadingEarlierMessages')
          : syncFloat.hasVisibleContent
            ? t('syncingLatestMessages')
            : t('fetchingMessagesFromHost')
    : '';
  const syncBadgeTitle =
    syncFloat?.phase === 'error' && syncFloat.error
      ? `${syncBadgeLabel}: ${syncFloat.error}`
      : syncBadgeLabel;

  const activeTailThought =
    (tailBotProc || tailGroup) && tailLiveThought.trim() ? tailLiveThought : undefined;
  const activeTailThoughtTruncated =
    tailBotProc || tailGroup ? tailLiveThoughtTruncated : undefined;

  const renderedBlocks = useMemo(
    () =>
      blocks.map((it) => {
        switch (it.k) {
          case 'bot_process':
            return (
              <BotProcessFold
                key={it.key}
                block={it}
                liveThought={it === tailBotProc ? activeTailThought : undefined}
                liveThoughtTruncated={it === tailBotProc ? activeTailThoughtTruncated : undefined}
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
                liveThought={it === tailGroup ? activeTailThought : undefined}
                liveThoughtTruncated={it === tailGroup ? activeTailThoughtTruncated : undefined}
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
                    <Icon name="aiReview" size={12} />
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
      }),
    [
      blocks,
      tailBotProc,
      tailGroup,
      activeTailThought,
      activeTailThoughtTruncated,
      clockOffsetMs,
      info,
      hostId,
      imgCtx,
      onReedit,
      busy,
      inSubagentView,
      copiedUserKey,
      copyUserMsg,
      isBotChat,
      skippedAsks,
      hostAcpAgents,
      hostAgentsList,
      pendingOutside,
      onAnswer,
      ckptByEndSeq,
      lastTurnKey,
      onOpenTurnDiff,
      onBringBack,
      activeCompactKey,
      allowIdleCompact,
      lastLimitKey,
      lang,
    ],
  );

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
        {renderedBlocks}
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
