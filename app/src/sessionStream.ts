import type { HubEvent, UserMessageSummary } from './types';

export const MAX_TERM_BACKLOG_BYTES = 2 * 1024 * 1024;
export const CATCH_UP_COOLDOWN_MS = 5_000;
export const STALE_CATCH_UP_SETTLED_MS = 300;
export const STALE_CATCH_UP_RUNNING_MS = 1_000;
export const SESSION_CACHE_SCHEMA_VERSION = 1;

export interface CachedSessionSnapshot {
  version: number;
  hostId: string;
  sessionId: string;
  events: HubEvent[];
  userMessages: UserMessageSummary[];
  userMessagesLoaded: boolean;
  contiguousSeq: number;
  clearSeq: number;
  hasMore: boolean;
  cachedAt?: number;
}

export interface StaleBackoffEntry {
  targetSeq: number;
  contiguousSeq: number;
}

export type StaleCatchUpPlan =
  | { action: 'none' }
  | { action: 'cancel' }
  | { action: 'schedule'; delayMs: number; targetSeq: number };

export type GapCatchUpPlan =
  | { action: 'none' }
  | { action: 'now' }
  | { action: 'delay'; delayMs: number };

export interface CatchUpTimerSpec {
  fireAt: number;
  targetSeq: number;
  kind: 'stale' | 'gap';
}

/**
 * Merge an incoming catch-up timer request with any existing pending timer for the same session.
 * Preserves the highest `targetSeq` and retains `'gap'` status across both keep-earlier and reschedule-earlier paths.
 */
export function mergeCatchUpTimerSpec(
  existing: CatchUpTimerSpec | undefined,
  incoming: CatchUpTimerSpec,
): { reschedule: boolean; next: CatchUpTimerSpec } {
  if (!existing) return { reschedule: true, next: { ...incoming } };
  const targetSeq = Math.max(existing.targetSeq, incoming.targetSeq);
  const kind: 'stale' | 'gap' = existing.kind === 'gap' || incoming.kind === 'gap' ? 'gap' : 'stale';
  if (incoming.fireAt >= existing.fireAt) {
    return {
      reschedule: false,
      next: { fireAt: existing.fireAt, targetSeq, kind },
    };
  }
  return {
    reschedule: true,
    next: { fireAt: incoming.fireAt, targetSeq, kind },
  };
}

/**
 * A pending catch-up timer may only be cancelled once both any local sequence gap is closed
 * (`maxSeq <= contiguousSeq`) and `contiguousSeq` has reached the timer's `targetSeq`.
 */
export function shouldCancelCatchUpTimer(
  pending: Pick<CatchUpTimerSpec, 'targetSeq' | 'kind'>,
  contiguousSeq: number,
  maxSeq: number,
): boolean {
  return maxSeq <= contiguousSeq && contiguousSeq >= pending.targetSeq;
}

/**
 * Prevent a delayed `session.subscribe` / `session.backlog` snapshot from rolling back a fresher
 * `SessionInfo` already delivered via `session.updated` or `session.list`.
 */
export function shouldApplySessionInfoSnapshot(
  currentLastSeq: number | undefined,
  incomingLastSeq: number,
): boolean {
  return currentLastSeq == null || incomingLastSeq >= currentLastSeq;
}

export const SYNC_DELAY_KNOWN_BEHIND_MS = 120;
export const SYNC_DELAY_UNCERTAIN_MS = 200;

export type ChatSyncPhase = 'none' | 'connecting' | 'syncing' | 'error';

export interface ChatSyncState {
  phase: ChatSyncPhase;
  /** Anti-flicker reveal delay in ms (0 = immediate, 120 = known-behind, 200 = uncertain sync/connecting). */
  delayMs: number;
  /** Optional localized error detail string. */
  error?: string;
}

export interface SessionStreamState {
  events: HubEvent[];
  seqs: Set<number>;
  maxSeq: number;
  /** Highest contiguous persisted seq confirmed on this client without gaps. */
  contiguousSeq: number;
  /** Lightweight index of all user messages in the session (for prompt outline navigation) */
  userMessages: UserMessageSummary[];
  userMessagesLoaded: boolean;
  userMessagesLoading: boolean;
  /** Older remote yi-agentd lacks session.userMessages; fall back to loaded events */
  userMessagesUnsupported: boolean;
  /** Latest cleared event seq so in-flight RPCs don't reintroduce pre-clear prompts */
  clearSeq: number;
  /** Monotonically incremented across clears/resets so stale pagination responses are discarded. */
  resetEpoch: number;
  /** Streaming assistant text: id -> text received so far */
  live: Map<string, string>;
  /** Streaming thinking */
  liveThinking: Map<string, string>;
  loaded: boolean;
  loading: boolean;
  /** True while hydrating an unloaded session from local disk cache. */
  hydrating: boolean;
  /** True while an incremental `catchUp` RPC is in flight for this session. */
  syncing: boolean;
  /** Latest load/sync failure message (cleared on retry, reconnect catch-up, or catching up). */
  syncError: string | null;
  /** Whether this client currently holds an active `session.subscribe` on the host for this session */
  subscribed: boolean;
  /** Opening only fetched the most recent part; older events are still on yi-agentd */
  hasMore: boolean;
  loadingOlder: boolean;
  version: number;
  /** Incremented only when diff-bearing events (tool_call diffs, cleared, force reload) change */
  diffVersion: number;
  /** Consumer of terminal output (attached by TerminalView); reset=true means clear the screen before writing the snapshot */
  term?: (data: Uint8Array, reset: boolean) => void;
  termBacklog: Uint8Array[];
  termBacklogBytes: number;
}

export function createSessionStream(): SessionStreamState {
  return {
    events: [],
    seqs: new Set(),
    maxSeq: 0,
    contiguousSeq: 0,
    userMessages: [],
    userMessagesLoaded: false,
    userMessagesLoading: false,
    userMessagesUnsupported: false,
    clearSeq: 0,
    resetEpoch: 0,
    live: new Map(),
    liveThinking: new Map(),
    loaded: false,
    loading: false,
    hydrating: false,
    syncing: false,
    syncError: null,
    subscribed: false,
    hasMore: false,
    loadingOlder: false,
    version: 0,
    diffVersion: 0,
    termBacklog: [],
    termBacklogBytes: 0,
  };
}

export function mergeUserMessages(cur: UserMessageSummary[], incoming: UserMessageSummary[], clearSeq: number): UserMessageSummary[] {
  const bySeq = new Map<number, UserMessageSummary>();
  for (const m of cur) {
    if (m.seq > clearSeq) bySeq.set(m.seq, m);
  }
  for (const m of incoming) {
    if (m.seq > clearSeq) bySeq.set(m.seq, m);
  }
  return [...bySeq.values()].sort((a, b) => a.seq - b.seq);
}

export function advanceContiguous(d: SessionStreamState): void {
  while (d.seqs.has(d.contiguousSeq + 1)) d.contiguousSeq++;
}

export function isStaleHistoryResponse(d: SessionStreamState, clearBefore: number, epochBefore: number): boolean {
  return d.clearSeq !== clearBefore || d.resetEpoch !== epochBefore;
}

export function pushTermChunk(d: SessionStreamState, data: Uint8Array, reset: boolean): void {
  if (d.term) {
    d.term(data, reset);
    return;
  }
  if (!reset && d.loaded) return;
  if (reset) {
    d.termBacklog = [];
    d.termBacklogBytes = 0;
  }
  let chunk = data;
  if (chunk.byteLength > MAX_TERM_BACKLOG_BYTES) {
    chunk = chunk.subarray(chunk.byteLength - MAX_TERM_BACKLOG_BYTES);
    d.termBacklog = [];
    d.termBacklogBytes = 0;
  }
  d.termBacklog.push(chunk);
  d.termBacklogBytes += chunk.byteLength;
  while (d.termBacklogBytes > MAX_TERM_BACKLOG_BYTES && d.termBacklog.length > 0) {
    const dropped = d.termBacklog.shift()!;
    d.termBacklogBytes -= dropped.byteLength;
  }
}

export function drainTermBacklog(d: SessionStreamState): Uint8Array[] {
  const out = d.termBacklog;
  d.termBacklog = [];
  d.termBacklogBytes = 0;
  return out;
}

/**
 * Trim an inactive session's buffered event array down to the latest `maxEvents` entries
 * while keeping `maxSeq`, `contiguousSeq`, `clearSeq`, and `userMessages` intact.
 */
export function trimStreamToTail(d: SessionStreamState, maxEvents: number): boolean {
  const keep = Math.max(1, Math.floor(maxEvents));
  if (d.events.length <= keep) return false;
  const dropCount = d.events.length - keep;
  for (let i = 0; i < dropCount; i++) {
    const seq = d.events[i].seq;
    if (seq > 0) d.seqs.delete(seq);
  }
  d.events = d.events.slice(dropCount);
  d.hasMore = true;
  return true;
}

/**
 * Release transient buffers on an inactive session stream (live streaming text/thinking,
 * buffered terminal bytes, and excess historical events) while keeping watermarks intact.
 */
export function releaseInactiveStreamBuffers(
  d: SessionStreamState,
  maxEvents: number,
): { wasSubscribed: boolean; changed: boolean } {
  const wasSubscribed = d.subscribed;
  d.subscribed = false;
  const hadSyncError = d.syncError !== null;
  d.syncError = null;
  const hadLive = d.live.size > 0 || d.liveThinking.size > 0;
  d.live.clear();
  d.liveThinking.clear();
  const hadTerm = d.termBacklog.length > 0;
  drainTermBacklog(d);
  const trimmed = trimStreamToTail(d, maxEvents);
  return { wasSubscribed, changed: wasSubscribed || hadSyncError || hadLive || hadTerm || trimmed };
}

export interface UnsubscribeQueue {
  beginSubscribe(hostId: string, sid: string): number;
  finishSubscribe(hostId: string, sid: string, op: number): void;
  requestUnsubscribe(hostId: string, sid: string, connected: boolean, now?: number): { send: boolean; op: number };
  requestOrphanUnsubscribe(hostId: string, sid: string, connected: boolean, now?: number): { send: boolean; op: number };
  completeUnsubscribe(hostId: string, sid: string, op: number, ok: boolean, isActiveNow: boolean): void;
  pendingForHost(hostId: string): string[];
  clearSession(hostId: string, sid: string): void;
  clearHost(hostId: string): void;
}

/**
 * Tracks pending remote `session.unsubscribe` requests across host disconnects, RPC failures,
 * LRU evictions, and rate-limited orphan event cleanups without overlapping subscribe/unsubscribe ops.
 */
export function createUnsubscribeQueue(cooldownMs = 5_000): UnsubscribeQueue {
  const pending = new Map<string, Set<string>>();
  const lastSent = new Map<string, number>();
  const latestOp = new Map<string, number>();
  const inFlightUnsub = new Map<string, number>();
  let nextOp = 0;

  const sk = (hostId: string, sid: string) => `${hostId}::${sid}`;

  const markPending = (hostId: string, sid: string) => {
    let set = pending.get(hostId);
    if (!set) pending.set(hostId, (set = new Set()));
    set.add(sid);
  };

  const unmarkPending = (hostId: string, sid: string) => {
    const set = pending.get(hostId);
    if (!set) return;
    set.delete(sid);
    if (set.size === 0) pending.delete(hostId);
  };

  const requestUnsubscribe = (
    hostId: string,
    sid: string,
    connected: boolean,
    now = Date.now(),
  ): { send: boolean; op: number } => {
    const key = sk(hostId, sid);
    markPending(hostId, sid);
    if (!connected) return { send: false, op: 0 };
    const curOp = latestOp.get(key);
    if (curOp !== undefined && inFlightUnsub.get(key) === curOp) {
      return { send: false, op: 0 };
    }
    const op = ++nextOp;
    latestOp.set(key, op);
    inFlightUnsub.set(key, op);
    lastSent.set(key, now);
    if (lastSent.size > 64) {
      for (const [entryKey, ts] of lastSent) {
        if (now - ts > cooldownMs * 2) lastSent.delete(entryKey);
      }
    }
    return { send: true, op };
  };

  return {
    beginSubscribe(hostId, sid) {
      const key = sk(hostId, sid);
      const op = ++nextOp;
      latestOp.set(key, op);
      unmarkPending(hostId, sid);
      lastSent.delete(key);
      return op;
    },
    finishSubscribe(hostId, sid, op) {
      const key = sk(hostId, sid);
      if (latestOp.get(key) === op) latestOp.delete(key);
    },
    requestUnsubscribe,
    requestOrphanUnsubscribe(hostId, sid, connected, now = Date.now()) {
      const key = sk(hostId, sid);
      if (connected && now - (lastSent.get(key) ?? 0) < cooldownMs) {
        return { send: false, op: 0 };
      }
      return requestUnsubscribe(hostId, sid, connected, now);
    },
    completeUnsubscribe(hostId, sid, op, ok, isActiveNow) {
      const key = sk(hostId, sid);
      if (inFlightUnsub.get(key) === op) inFlightUnsub.delete(key);
      if (latestOp.get(key) !== op) return;
      latestOp.delete(key);
      if (ok || isActiveNow) {
        unmarkPending(hostId, sid);
      }
    },
    pendingForHost(hostId) {
      return [...(pending.get(hostId) ?? [])];
    },
    clearSession(hostId, sid) {
      const key = sk(hostId, sid);
      unmarkPending(hostId, sid);
      lastSent.delete(key);
      latestOp.delete(key);
      inFlightUnsub.delete(key);
    },
    clearHost(hostId) {
      pending.delete(hostId);
      const prefix = `${hostId}::`;
      for (const key of [...lastSent.keys()]) if (key.startsWith(prefix)) lastSent.delete(key);
      for (const key of [...latestOp.keys()]) if (key.startsWith(prefix)) latestOp.delete(key);
      for (const key of [...inFlightUnsub.keys()]) if (key.startsWith(prefix)) inFlightUnsub.delete(key);
    },
  };
}

/**
 * Given LRU-ordered session keys (oldest first), return inactive keys exceeding `maxInactive`.
 */
export function pickEvictableSessions(
  keys: Iterable<string>,
  isActive: (key: string) => boolean,
  maxInactive: number,
): string[] {
  const inactive: string[] = [];
  for (const key of keys) {
    if (!isActive(key)) inactive.push(key);
  }
  const keep = Math.max(0, Math.floor(maxInactive));
  if (inactive.length <= keep) return [];
  return inactive.slice(0, inactive.length - keep);
}

/**
 * Decide whether an active, loaded session stream needs a debounced `catchUp` based on `SessionInfo.lastSeq`.
 * Normal FIFO traffic already satisfies `contiguousSeq >= infoLastSeq` (O(1) `'cancel'`, no timers/RPCs),
 * and per-target backoff prevents retry loops when a catch-up cannot advance `contiguousSeq`.
 */
export function planStaleCatchUp(params: {
  active: boolean;
  loaded: boolean;
  loading: boolean;
  catching: boolean;
  contiguousSeq: number;
  infoLastSeq: number;
  infoStatus?: string;
  now: number;
  lastCatchAt: number;
  backoff?: StaleBackoffEntry;
  cooldownMs?: number;
  settledDelayMs?: number;
  runningDelayMs?: number;
}): StaleCatchUpPlan {
  if (!params.active || !params.loaded || params.loading || params.catching) {
    return { action: 'none' };
  }
  if (params.infoLastSeq <= 0 || params.infoLastSeq <= params.contiguousSeq) {
    return { action: 'cancel' };
  }
  if (
    params.backoff &&
    params.infoLastSeq <= params.backoff.targetSeq &&
    params.contiguousSeq <= params.backoff.contiguousSeq
  ) {
    return { action: 'none' };
  }
  const settled =
    params.infoStatus === 'idle' ||
    params.infoStatus === 'exited' ||
    params.infoStatus === 'error';
  const baseDelay = settled
    ? (params.settledDelayMs ?? STALE_CATCH_UP_SETTLED_MS)
    : (params.runningDelayMs ?? STALE_CATCH_UP_RUNNING_MS);
  const cooldownMs = params.cooldownMs ?? CATCH_UP_COOLDOWN_MS;
  const cooldownRemaining =
    params.lastCatchAt > 0 ? Math.max(0, cooldownMs - (params.now - params.lastCatchAt)) : 0;
  return {
    action: 'schedule',
    delayMs: Math.max(baseDelay, cooldownRemaining),
    targetSeq: params.infoLastSeq,
  };
}

/**
 * Update anti-loop backoff after a `catchUp` completes.
 * Clears backoff once `contiguousSeq` reaches `targetSeq` or makes forward progress;
 * records backoff only when a catch-up makes zero progress toward `targetSeq`.
 */
export function nextStaleBackoff(
  prevContiguousSeq: number,
  nextContiguousSeq: number,
  targetSeq: number,
): StaleBackoffEntry | undefined {
  if (targetSeq <= 0 || nextContiguousSeq >= targetSeq) return undefined;
  if (nextContiguousSeq > prevContiguousSeq) return undefined;
  return { targetSeq, contiguousSeq: nextContiguousSeq };
}

/**
 * Decide whether a live `gapDetected` event should catch up immediately or schedule a trailing retry
 * once the cooldown window elapses.
 */
export function planGapCatchUp(params: {
  gapDetected: boolean;
  active: boolean;
  now: number;
  lastCatchAt: number;
  cooldownMs?: number;
}): GapCatchUpPlan {
  if (!params.gapDetected || !params.active) return { action: 'none' };
  const cooldownMs = params.cooldownMs ?? CATCH_UP_COOLDOWN_MS;
  const elapsed = params.lastCatchAt > 0 ? params.now - params.lastCatchAt : cooldownMs;
  const remaining = cooldownMs - elapsed;
  if (remaining <= 0) return { action: 'now' };
  return { action: 'delay', delayMs: remaining };
}

export function applyEventsToStream(
  d: SessionStreamState,
  evs: HubEvent[],
  opts?: { authoritative?: boolean; sinceSeq?: number; reset?: boolean; onClear?: () => void },
): { changed: boolean; diffChanged: boolean; gapDetected: boolean } {
  if (evs.length === 0) return { changed: false, diffChanged: false, gapDetected: false };

  // O(1) fast path for streaming text/thinking deltas (seq === 0): skip sorting, maxSeq scans, and clear scans.
  let deltaOnly = true;
  for (let i = 0; i < evs.length; i++) {
    const k = evs[i].kind;
    if (k !== 'assistant_delta' && k !== 'thinking_delta') {
      deltaOnly = false;
      break;
    }
  }
  if (deltaOnly) {
    let changed = false;
    for (let i = 0; i < evs.length; i++) {
      const e = evs[i];
      if (e.kind === 'assistant_delta') {
        d.live.set(e.id, (d.live.get(e.id) ?? '') + e.delta);
        changed = true;
      } else if (e.kind === 'thinking_delta') {
        d.liveThinking.set(e.id, (d.liveThinking.get(e.id) ?? '') + e.delta);
        changed = true;
      }
    }
    return { changed, diffChanged: false, gapDetected: false };
  }

  let changed = false;
  let diffChanged = false;
  let inOrder = true;
  let lastSeq = d.events.length ? d.events[d.events.length - 1].seq : 0;
  let authMax = 0;
  let incomingMax = 0;
  const addedUsers: UserMessageSummary[] = [];

  for (const e of evs) {
    if (e.kind === 'assistant_delta') {
      d.live.set(e.id, (d.live.get(e.id) ?? '') + e.delta);
      changed = true;
      continue;
    }
    if (e.kind === 'thinking_delta') {
      d.liveThinking.set(e.id, (d.liveThinking.get(e.id) ?? '') + e.delta);
      changed = true;
      continue;
    }
    if (e.seq > 0) {
      if (e.seq <= d.clearSeq) continue;
      if (e.seq > authMax) authMax = e.seq;
      if (e.seq > incomingMax) incomingMax = e.seq;
      if (d.seqs.has(e.seq)) continue;
      d.seqs.add(e.seq);
      if (e.seq > d.maxSeq) d.maxSeq = e.seq;
      if (e.seq < lastSeq) inOrder = false;
      else lastSeq = e.seq;
    }
    if (e.kind === 'assistant_text' || e.kind === 'thinking') {
      const m = e.kind === 'thinking' ? d.liveThinking : d.live;
      for (const id of [...m.keys()]) {
        if (e.id === id || e.id.startsWith(id + ':')) m.delete(id);
      }
    }
    if (e.kind === 'assistant_text' || e.kind === 'tool_call') d.liveThinking.clear();
    if (e.kind === 'turn_end' || (e.kind === 'status' && (e.status === 'exited' || e.status === 'error'))) {
      d.live.clear();
      d.liveThinking.clear();
    }
    if (e.kind === 'user_message' && e.seq > 0 && e.seq > d.clearSeq) {
      addedUsers.push({
        seq: e.seq,
        ts: e.ts,
        text: e.text,
        images: e.images?.length || 0,
        origin: e.origin,
      });
    }
    if (e.kind === 'tool_call' && e.diffs?.length) diffChanged = true;
    d.events.push(e);
    changed = true;
  }

  if (changed) {
    if (!inOrder) d.events.sort((a, b) => a.seq - b.seq);
    let cut = -1;
    for (let i = d.events.length - 1; i >= 0; i--) {
      if (d.events[i].kind === 'cleared') {
        cut = i;
        break;
      }
    }
    if (cut >= 0) {
      diffChanged = true;
      const clearedAt = d.events[cut].seq;
      d.clearSeq = Math.max(d.clearSeq, clearedAt);
      d.resetEpoch++;
      for (const e of d.events.slice(0, cut + 1)) d.seqs.delete(e.seq);
      d.seqs.add(clearedAt);
      d.events = d.events.slice(cut + 1);
      let m = clearedAt;
      for (const e of d.events) if (e.seq > m) m = e.seq;
      d.maxSeq = m;
      if (clearedAt > d.contiguousSeq) d.contiguousSeq = clearedAt;
      d.hasMore = false;
      d.userMessages = d.userMessages.filter((um) => um.seq > d.clearSeq);
      d.userMessagesLoaded = true;
      d.live.clear();
      d.liveThinking.clear();
      d.syncError = null;
      opts?.onClear?.();
    }
    const postUsers = addedUsers.filter((um) => um.seq > d.clearSeq);
    if (postUsers.length > 0) {
      d.userMessages = mergeUserMessages(d.userMessages, postUsers, d.clearSeq);
    }
  }

  if (opts?.authoritative && (opts.reset || opts.sinceSeq == null || opts.sinceSeq <= d.contiguousSeq)) {
    if (authMax > d.contiguousSeq) d.contiguousSeq = authMax;
  }
  advanceContiguous(d);

  const gapDetected = !opts?.authoritative && d.loaded && incomingMax > d.clearSeq && incomingMax > d.contiguousSeq;
  return { changed, diffChanged, gapDetected };
}

/**
 * Apply a `session.subscribe` snapshot while preserving sequenced events and in-flight live deltas
 * that arrived after the snapshot boundary before the RPC response returned.
 */
export function applySnapshotToStream(
  d: SessionStreamState,
  snapshotEvents: HubEvent[],
  opts: {
    sinceSeq: number;
    reset: boolean;
    authoritative: boolean;
    clearHistoryBeforeApply?: boolean;
    onClear?: () => void;
  },
): { changed: boolean; diffChanged: boolean; gapDetected: boolean } {
  let changed = false;
  let diffChanged = false;
  let trailingEvents: HubEvent[] = [];
  let savedLive = new Map<string, string>();
  let savedLiveThinking = new Map<string, string>();

  if (opts.clearHistoryBeforeApply) {
    let snapshotMax = 0;
    for (const e of snapshotEvents) {
      if (e.seq > snapshotMax) snapshotMax = e.seq;
    }
    const floor = Math.max(snapshotMax, d.clearSeq);
    trailingEvents = d.events.filter((e) => e.seq > floor);
    if (!d.loaded) {
      savedLive = new Map(d.live);
      savedLiveThinking = new Map(d.liveThinking);
    }
    d.events = [];
    d.seqs.clear();
    d.maxSeq = 0;
    d.contiguousSeq = 0;
    d.live.clear();
    d.liveThinking.clear();
    d.resetEpoch++;
    d.diffVersion++;
    changed = true;
    diffChanged = true;
  }

  const snapRes = applyEventsToStream(d, snapshotEvents, {
    authoritative: opts.authoritative,
    sinceSeq: opts.sinceSeq,
    reset: opts.reset,
    onClear: opts.onClear,
  });
  changed = changed || snapRes.changed;
  diffChanged = diffChanged || snapRes.diffChanged;

  const trailRes =
    trailingEvents.length > 0
      ? applyEventsToStream(d, trailingEvents, { onClear: opts.onClear })
      : { changed: false, diffChanged: false, gapDetected: false };
  changed = changed || trailRes.changed;
  diffChanged = diffChanged || trailRes.diffChanged;

  if (savedLive.size > 0 || savedLiveThinking.size > 0) {
    const hasFinalInSnapshot = (kind: 'assistant_text' | 'thinking', id: string) =>
      snapshotEvents.some((e) => e.kind === kind && (e.id === id || e.id.startsWith(id + ':')));
    for (const [id, text] of savedLive) {
      if (!hasFinalInSnapshot('assistant_text', id) && !d.live.has(id)) {
        d.live.set(id, text);
        changed = true;
      }
    }
    for (const [id, text] of savedLiveThinking) {
      if (!hasFinalInSnapshot('thinking', id) && !d.liveThinking.has(id)) {
        d.liveThinking.set(id, text);
        changed = true;
      }
    }
  }

  if (opts.authoritative && d.syncError !== null) {
    d.syncError = null;
    changed = true;
  }

  return {
    changed,
    diffChanged,
    gapDetected: snapRes.gapDetected || trailRes.gapDetected,
  };
}

/**
 * Resolve the user-visible sync/loading state for a chat timeline (`ChatView` and side panes).
 *
 * - Disconnected / error hosts never spin (offline read-only cached view).
 * - Connecting hosts show `'connecting'` whenever cached content is displayed or `infoLastSeq > 0`.
 * - Active loads/syncs show `'syncing'` with 0ms delay on cold empty loads, 120ms when known behind,
 *   and 200ms when lag is uncertain (e.g. background wakeup before `info.lastSeq` refreshes).
 * - Sync failures show `'error'` immediately (`0ms`) while the stream still needs synchronization.
 */
export function resolveChatSyncState(params: {
  hostStatus?: 'connecting' | 'connected' | 'disconnected' | 'error';
  loaded?: boolean;
  loading?: boolean;
  hydrating?: boolean;
  syncing?: boolean;
  syncError?: string | null;
  subscribed?: boolean;
  contiguousSeq?: number;
  maxSeq?: number;
  infoLastSeq?: number;
  hasVisibleContent: boolean;
}): ChatSyncState {
  const hostStatus = params.hostStatus;
  if (hostStatus === 'disconnected' || hostStatus === 'error') {
    return { phase: 'none', delayMs: 0 };
  }

  const loaded = !!params.loaded;
  const loading = !!params.loading;
  const hydrating = !!params.hydrating;
  const syncing = !!params.syncing;
  const subscribed = !!params.subscribed;
  const contiguousSeq = params.contiguousSeq ?? 0;
  const maxSeq = params.maxSeq ?? 0;
  const infoLastSeq = params.infoLastSeq ?? 0;
  const syncError = params.syncError ?? null;
  const hasVisibleContent = params.hasVisibleContent;
  const knownBehind = infoLastSeq > contiguousSeq || maxSeq > contiguousSeq;

  if (hostStatus === 'connecting') {
    if (!hasVisibleContent && infoLastSeq <= 0 && !loading && !syncing) {
      return { phase: 'none', delayMs: 0 };
    }
    if (!hasVisibleContent && infoLastSeq > 0) {
      return { phase: 'connecting', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS };
    }
    return {
      phase: 'connecting',
      delayMs: knownBehind ? SYNC_DELAY_KNOWN_BEHIND_MS : SYNC_DELAY_UNCERTAIN_MS,
    };
  }

  if (loading || syncing || hydrating) {
    if (!hasVisibleContent) {
      return {
        phase: 'syncing',
        delayMs: loading ? 0 : SYNC_DELAY_KNOWN_BEHIND_MS,
      };
    }
    return {
      phase: 'syncing',
      delayMs: loading || knownBehind ? SYNC_DELAY_KNOWN_BEHIND_MS : SYNC_DELAY_UNCERTAIN_MS,
    };
  }

  if (syncError) {
    const needsSync = !loaded || !subscribed || knownBehind;
    if (needsSync) {
      return { phase: 'error', delayMs: 0, error: syncError };
    }
  }

  if (hostStatus === 'connected') {
    if (!loaded && infoLastSeq > 0) {
      return { phase: 'syncing', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS };
    }
    if (loaded && !subscribed && knownBehind) {
      return { phase: 'syncing', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS };
    }
  }

  return { phase: 'none', delayMs: 0 };
}

/**
 * Compute a lightweight fingerprint for a stream's persistable state so identical
 * snapshots are not re-serialized and re-written to disk.
 */
export function sessionCacheFingerprint(d: SessionStreamState, maxEvents: number): string {
  const keep = Math.max(1, Math.floor(maxEvents));
  const persistedCount = d.events.reduce(
    (n, e) => (e.seq > 0 && e.seq > d.clearSeq && e.seq <= d.contiguousSeq ? n + 1 : n),
    0,
  );
  const effectiveCount = Math.min(persistedCount, keep);
  const effectiveHasMore = d.hasMore || persistedCount > keep;
  return `${d.contiguousSeq}:${d.clearSeq}:${effectiveCount}:${effectiveHasMore ? 1 : 0}:${d.userMessagesLoaded ? 1 : 0}:${d.userMessages.length}`;
}

/**
 * Extract a clean, contiguous, tail-bounded snapshot suitable for persisting to the
 * local ClientHub disk cache. Returns `null` when the stream has nothing authoritative to save.
 */
export function buildSessionCacheSnapshot(
  hostId: string,
  sessionId: string,
  d: SessionStreamState,
  maxEvents: number,
): CachedSessionSnapshot | null {
  if (!d.loaded || d.contiguousSeq <= 0) return null;
  const keep = Math.max(1, Math.floor(maxEvents));
  const persisted = d.events.filter(
    (e) => e.seq > 0 && e.seq > d.clearSeq && e.seq <= d.contiguousSeq,
  );
  if (persisted.length === 0) return null;
  const trimmed = persisted.length > keep;
  const events = trimmed ? persisted.slice(persisted.length - keep) : persisted.slice();
  const userMessages = d.userMessages.filter((m) => m.seq > d.clearSeq);
  return {
    version: SESSION_CACHE_SCHEMA_VERSION,
    hostId,
    sessionId,
    events,
    userMessages,
    userMessagesLoaded: d.userMessagesLoaded,
    contiguousSeq: d.contiguousSeq,
    clearSeq: d.clearSeq,
    hasMore: d.hasMore || trimmed,
  };
}

/**
 * Hydrate an empty, unloaded session stream from a local disk cache snapshot.
 * Refuses to overwrite an already-loaded or cleared stream, and rejects snapshots
 * that appear ahead of the daemon's reported `infoLastSeq`.
 */
export function hydrateStreamFromCache(
  d: SessionStreamState,
  snap: CachedSessionSnapshot,
  infoLastSeq?: number,
): boolean {
  if (d.loaded || d.events.length > 0 || d.clearSeq > 0) return false;
  if (!snap || snap.contiguousSeq <= 0 || !Array.isArray(snap.events) || snap.events.length === 0) {
    return false;
  }
  if (infoLastSeq != null && infoLastSeq > 0 && snap.contiguousSeq > infoLastSeq) {
    return false;
  }
  const clearSeq = Math.max(0, snap.clearSeq || 0);
  const bySeq = new Map<number, HubEvent>();
  for (const e of snap.events) {
    if (e && typeof e.seq === 'number' && e.seq > 0 && e.seq > clearSeq && e.seq <= snap.contiguousSeq) {
      bySeq.set(e.seq, e);
    }
  }
  if (bySeq.size === 0) return false;
  const events = [...bySeq.values()].sort((a, b) => a.seq - b.seq);
  d.events = events;
  d.seqs = new Set(events.map((e) => e.seq));
  d.clearSeq = clearSeq;
  d.contiguousSeq = snap.contiguousSeq;
  d.maxSeq = Math.max(snap.contiguousSeq, events[events.length - 1].seq);
  d.hasMore = !!snap.hasMore;
  const fromSnap = mergeUserMessages([], snap.userMessages ?? [], clearSeq);
  if (!d.hasMore && !snap.userMessagesLoaded) {
    const derived: UserMessageSummary[] = [];
    for (const e of events) {
      if (e.kind === 'user_message' && e.seq > 0 && e.seq > clearSeq) {
        derived.push({
          seq: e.seq,
          ts: e.ts,
          text: e.text,
          images: e.images?.length || 0,
          origin: e.origin,
        });
      }
    }
    d.userMessages = mergeUserMessages(fromSnap, derived, clearSeq);
    d.userMessagesLoaded = true;
  } else {
    d.userMessages = fromSnap;
    d.userMessagesLoaded = !!snap.userMessagesLoaded;
  }
  d.loaded = true;
  d.subscribed = false;
  d.diffVersion++;
  return true;
}

export interface SessionCacheCoordinator {
  enqueuePut(hostId: string, sid: string, run: () => Promise<void>): Promise<void>;
  enqueueDeleteSession(hostId: string, sid: string, run: () => Promise<void>): Promise<void>;
  enqueueDeleteHost(hostId: string, run: () => Promise<void>): Promise<void>;
  enqueueClear<T>(run: () => Promise<T>): Promise<T>;
}

/**
 * Serializes local disk cache `put` / `delete` / `clear` RPCs per session and across
 * host/global barriers so small delete/clear requests never overtake in-flight large puts,
 * and superseded queued puts are dropped before hitting IPC.
 */
export function createSessionCacheCoordinator(): SessionCacheCoordinator {
  let globalEpoch = 0;
  const hostEpoch = new Map<string, number>();
  const sessionEpoch = new Map<string, number>();
  const sessionChain = new Map<string, Promise<void>>();
  const hostBarrier = new Map<string, Promise<void>>();
  let globalBarrier: Promise<void> = Promise.resolve();

  const sk = (hostId: string, sid: string) => `${hostId}::${sid}`;

  const trackSession = (key: string, next: Promise<void>) => {
    sessionChain.set(key, next);
    void next.finally(() => {
      if (sessionChain.get(key) === next) sessionChain.delete(key);
    });
    return next;
  };

  return {
    enqueuePut(hostId, sid, run) {
      const key = sk(hostId, sid);
      const g = globalEpoch;
      const h = hostEpoch.get(hostId) ?? 0;
      const s = (sessionEpoch.get(key) ?? 0) + 1;
      sessionEpoch.set(key, s);
      const prev = Promise.all([
        globalBarrier,
        hostBarrier.get(hostId) ?? Promise.resolve(),
        sessionChain.get(key) ?? Promise.resolve(),
      ]).then(() => {});
      const next = prev
        .then(async () => {
          if (globalEpoch !== g || (hostEpoch.get(hostId) ?? 0) !== h || sessionEpoch.get(key) !== s) {
            return;
          }
          await run();
        })
        .catch(() => {});
      return trackSession(key, next);
    },

    enqueueDeleteSession(hostId, sid, run) {
      const key = sk(hostId, sid);
      sessionEpoch.set(key, (sessionEpoch.get(key) ?? 0) + 1);
      const prev = Promise.all([
        globalBarrier,
        hostBarrier.get(hostId) ?? Promise.resolve(),
        sessionChain.get(key) ?? Promise.resolve(),
      ]).then(() => {});
      const next = prev.then(() => run()).catch(() => {});
      return trackSession(key, next);
    },

    enqueueDeleteHost(hostId, run) {
      hostEpoch.set(hostId, (hostEpoch.get(hostId) ?? 0) + 1);
      const prefix = `${hostId}::`;
      const pending: Promise<void>[] = [globalBarrier, hostBarrier.get(hostId) ?? Promise.resolve()];
      for (const [k, p] of sessionChain) {
        if (k.startsWith(prefix)) pending.push(p);
      }
      const next = Promise.all(pending)
        .then(() => run())
        .catch(() => {});
      hostBarrier.set(hostId, next);
      void next.finally(() => {
        if (hostBarrier.get(hostId) === next) hostBarrier.delete(hostId);
      });
      return next;
    },

    enqueueClear<T>(run: () => Promise<T>): Promise<T> {
      globalEpoch++;
      hostEpoch.clear();
      sessionEpoch.clear();
      const pending: Promise<void>[] = [globalBarrier, ...hostBarrier.values(), ...sessionChain.values()];
      const result = Promise.all(pending).then(() => run());
      const settled = result.then(
        () => {},
        () => {},
      );
      globalBarrier = settled;
      return result;
    },
  };
}
