import type { HubEvent, LiveStreamSegment, LiveStreamSnapshot, UserMessageSummary } from './types';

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

export type ChatSyncPhase = 'none' | 'connecting' | 'syncing' | 'loading_older' | 'error';

export interface ChatSyncState {
  phase: ChatSyncPhase;
  /** Anti-flicker reveal delay in ms (0 = immediate, 120 = known-behind, 200 = uncertain sync/connecting). */
  delayMs: number;
  /** Optional localized error detail string. */
  error?: string;
}

export interface LiveSegmentMeta {
  /** Highest per-segment deltaSeq applied (0 if unknown / legacy daemon). */
  seq: number;
  /** Persisted event seq committed before this segment began. */
  afterSeq: number;
  /** Daemon wall-clock ms (when `startedAtServer` is true) or local ms otherwise. */
  startedAt: number;
  /** True when `startedAt` is a daemon-clock timestamp needing host clock-offset conversion. */
  startedAtServer: boolean;
  /** True when older prefix bytes were dropped by the daemon's sliding-window cap. */
  truncated: boolean;
  /** True when this client has observed every delta contiguously since start or last daemon snapshot (no deltaSeq gap). */
  contiguous: boolean;
}

export interface PendingLiveDelta {
  kind: 'assistant_delta' | 'thinking_delta';
  id: string;
  delta: string;
  deltaSeq?: number;
  /** First daemon deltaSeq covered when a transport batcher coalesced contiguous chunks into one event. */
  deltaSeqStart?: number;
  /** Causal persisted seq committed before this segment started (from daemon or local watermark fallback). */
  afterSeq: number;
  ts: number;
}

export interface HostClockSample {
  /** Estimated `serverNow - localNow` (ms). */
  offsetMs: number;
  /** Effective RTT uncertainty (ms) of the calibration sample (`Infinity` for unmeasured push events). */
  rttMs: number;
  /** Local wall-clock ms when this sample was recorded. */
  recordedAt: number;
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
  /** Per-segment metadata for `live` (sequence numbers, start timestamps, truncation flags) */
  liveMeta: Map<string, LiveSegmentMeta>;
  /** Streaming thinking */
  liveThinking: Map<string, string>;
  /** Per-segment metadata for `liveThinking` */
  liveThinkingMeta: Map<string, LiveSegmentMeta>;
  /** In-flight streaming deltas captured while subscribing/syncing for race-free snapshot merge */
  pendingLiveDeltas: PendingLiveDelta[];
  /** Non-null when inactive `running` stream retained same-step live state as a switch-back placeholder */
  livePlaceholderSeq: number | null;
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
    liveMeta: new Map(),
    liveThinking: new Map(),
    liveThinkingMeta: new Map(),
    pendingLiveDeltas: [],
    livePlaceholderSeq: null,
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

export function liveIdMatches(liveId: string, finalId: string): boolean {
  return finalId === liveId || finalId.startsWith(`${liveId}:`);
}

function clearLiveText(d: SessionStreamState): void {
  d.live.clear();
  d.liveMeta.clear();
}

function clearLiveThinking(d: SessionStreamState): void {
  d.liveThinking.clear();
  d.liveThinkingMeta.clear();
}

function clearAllLive(d: SessionStreamState): void {
  clearLiveText(d);
  clearLiveThinking(d);
}

function clearLiveMapBefore(
  textMap: Map<string, string>,
  metaMap: Map<string, LiveSegmentMeta>,
  seq: number,
): void {
  if (seq <= 0) {
    textMap.clear();
    metaMap.clear();
    return;
  }
  for (const id of [...textMap.keys()]) {
    const segMeta = metaMap.get(id);
    if (segMeta && segMeta.afterSeq >= seq) continue;
    textMap.delete(id);
    metaMap.delete(id);
  }
}

function clearLiveThinkingBefore(d: SessionStreamState, seq: number): void {
  clearLiveMapBefore(d.liveThinking, d.liveThinkingMeta, seq);
}

function clearAllLiveBefore(d: SessionStreamState, seq: number): void {
  clearLiveMapBefore(d.live, d.liveMeta, seq);
  clearLiveMapBefore(d.liveThinking, d.liveThinkingMeta, seq);
}

function liveStateFingerprint(d: SessionStreamState): string {
  const fmt = (map: Map<string, string>, meta: Map<string, LiveSegmentMeta>) => {
    let out = '';
    for (const [id, text] of map) {
      const m = meta.get(id);
      out += `${id}:${text.length}:${m?.seq ?? 0}:${m?.afterSeq ?? 0}:${m?.truncated ? 1 : 0}:${m?.startedAt ?? 0}|`;
    }
    return out;
  };
  return `${fmt(d.live, d.liveMeta)}#${fmt(d.liveThinking, d.liveThinkingMeta)}`;
}

const HOST_CLOCK_MAX_AGE_MS = 5 * 60 * 1000;

/**
 * Decide whether to accept a new `serverNow` clock-offset calibration sample for a host.
 * Uses the RTT midpoint `(t0 + t1) / 2` for normal RPCs, anchors bulk history fetches (`sinceSeq === 0`)
 * near `t0` (since `serverNow` is stamped before bulk history transfer), and avoids letting high-RTT
 * or unmeasured push samples overwrite a recent low-RTT calibration.
 */
export function updateHostClockSample(
  prev: HostClockSample | undefined,
  params: {
    serverNow: unknown;
    t0?: number;
    t1?: number;
    isBulk?: boolean;
  },
): HostClockSample | undefined {
  if (typeof params.serverNow !== 'number' || !Number.isFinite(params.serverNow) || params.serverNow <= 0) {
    return prev;
  }
  const t1 = params.t1 ?? Date.now();
  const hasT0 = typeof params.t0 === 'number' && Number.isFinite(params.t0) && params.t0 <= t1;
  const rttMs = hasT0 ? Math.max(0, t1 - params.t0!) : Infinity;
  const localRef = hasT0
    ? params.isBulk
      ? params.t0! + Math.min(rttMs / 2, 250)
      : (params.t0! + t1) / 2
    : t1;
  const candidate: HostClockSample = {
    offsetMs: Math.round(params.serverNow - localRef),
    rttMs: params.isBulk ? Math.max(rttMs, 1_000) : rttMs,
    recordedAt: t1,
  };
  if (!prev) return candidate;
  if (t1 - prev.recordedAt > HOST_CLOCK_MAX_AGE_MS) return candidate;
  if (candidate.rttMs > prev.rttMs * 1.5 + 200) return prev;
  return candidate;
}

/**
 * Convert a daemon timestamp (ms) into local browser clock ms using the measured `serverNow - localNow` offset.
 * Clamps future timestamps to `localNow` to stay resilient when clock offset has not yet been calibrated.
 */
export function serverTsToLocal(
  serverTs: number | null | undefined,
  clockOffsetMs: number | undefined,
  localNow = Date.now(),
): number | null {
  if (serverTs == null || !Number.isFinite(serverTs) || serverTs <= 0) return null;
  if (clockOffsetMs !== undefined && Number.isFinite(clockOffsetMs)) {
    return Math.min(serverTs - clockOffsetMs, localNow);
  }
  // Uncalibrated remote host: ignore wildly skewed future/stale timestamps.
  if (serverTs > localNow + 2_000) return localNow;
  if (localNow - serverTs > 12 * 3600 * 1000) return null;
  return serverTs;
}

/**
 * Earliest start timestamp (in local clock ms) across currently active streaming segments.
 */
export function earliestLiveStartLocal(
  metaMap: Map<string, LiveSegmentMeta> | undefined,
  clockOffsetMs: number | undefined,
  localNow = Date.now(),
): number | null {
  if (!metaMap || metaMap.size === 0) return null;
  let earliest: number | null = null;
  for (const m of metaMap.values()) {
    const t = m.startedAtServer
      ? serverTsToLocal(m.startedAt, clockOffsetMs, localNow)
      : Math.min(m.startedAt, localNow);
    if (t != null && (earliest === null || t < earliest)) earliest = t;
  }
  return earliest;
}

/**
 * Resolve the initial waiting-timer start (in local clock ms) when mounting or resuming a busy chat turn,
 * anchoring on the latest persisted activity in the current open turn (or `turn.startedAt`) rather than resetting to 0s.
 */
export function resolveWaitingSince(params: {
  events: HubEvent[];
  turnStartedAt?: number | null;
  turnEndedAt?: number | null;
  clockOffsetMs?: number;
  localNow?: number;
}): number {
  const localNow = params.localNow ?? Date.now();
  let anchorServerTs: number | null = null;
  if (params.turnStartedAt && params.turnEndedAt == null) {
    anchorServerTs = params.turnStartedAt;
  }
  for (let i = params.events.length - 1; i >= 0; i--) {
    const e = params.events[i];
    if (e.kind === 'turn_end' || e.kind === 'cleared' || e.kind === 'rewound' || e.kind === 'interrupted') break;
    if (e.seq > 0 && typeof e.ts === 'number' && e.ts > 0) {
      if (anchorServerTs === null || e.ts > anchorServerTs) {
        anchorServerTs = e.ts;
      }
      break;
    }
  }
  const local = serverTsToLocal(anchorServerTs, params.clockOffsetMs, localNow);
  return local ?? localNow;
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
 * Release transient buffers on an inactive session stream (buffered terminal bytes, excess historical
 * events, and live streaming buffers unless retained as a same-step placeholder for a running turn).
 */
export function releaseInactiveStreamBuffers(
  d: SessionStreamState,
  maxEvents: number,
  opts?: { preserveLiveForRunning?: boolean },
): { wasSubscribed: boolean; changed: boolean } {
  const wasSubscribed = d.subscribed;
  d.subscribed = false;
  const hadSyncError = d.syncError !== null;
  d.syncError = null;
  d.pendingLiveDeltas = [];
  const hasLive = d.live.size > 0 || d.liveThinking.size > 0;
  let clearedLive = false;
  if (opts?.preserveLiveForRunning && hasLive) {
    d.livePlaceholderSeq = d.contiguousSeq;
  } else {
    d.livePlaceholderSeq = null;
    if (hasLive) {
      clearAllLive(d);
      clearedLive = true;
    }
  }
  const hadTerm = d.termBacklog.length > 0;
  drainTermBacklog(d);
  const trimmed = trimStreamToTail(d, maxEvents);
  return { wasSubscribed, changed: wasSubscribed || hadSyncError || clearedLive || hadTerm || trimmed };
}

/**
 * Clear a retained inactive live-stream placeholder as soon as `session.updated` reports that
 * the session left `running` or committed newer persisted events beyond the placeholder seq.
 */
export function invalidateStaleLivePlaceholder(
  d: SessionStreamState,
  info: { status?: string; lastSeq?: number },
): boolean {
  if (d.livePlaceholderSeq === null) return false;
  const stillSameStep =
    info.status === 'running' && (info.lastSeq == null || info.lastSeq <= d.livePlaceholderSeq);
  if (stillSameStep) return false;
  d.livePlaceholderSeq = null;
  const had = d.live.size > 0 || d.liveThinking.size > 0;
  clearAllLive(d);
  return had;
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

const MAX_PENDING_LIVE_DELTAS = 4096;

function isSubagentBindToolCall(e: HubEvent): boolean {
  if (e.kind !== 'tool_call') return false;
  const input = e.input;
  return !!input && typeof input === 'object' && !Array.isArray(input) && '_yiTaskId' in input;
}

function isRetrySystemEvent(e: HubEvent): boolean {
  if (e.kind !== 'system') return false;
  const key = e.detail?.key;
  if (!key) return false;
  return (
    key === 'session.retrying' ||
    key === 'session.retryingGeneric' ||
    key.endsWith('.apiRetry') ||
    key.endsWith('.apiRetryStatus') ||
    key.endsWith('.apiRetryWait') ||
    key.endsWith('.apiRetryStatusWait') ||
    key.endsWith('.safeguardRetry')
  );
}

function hasUserMessageBetween(events: HubEvent[], fromAfterSeq: number, toAfterSeq: number): boolean {
  if (toAfterSeq <= fromAfterSeq) return false;
  for (let i = events.length - 1; i >= 0; i--) {
    const ev = events[i];
    if (ev.seq <= fromAfterSeq) break;
    if (ev.seq <= toAfterSeq && ev.kind === 'user_message') return true;
  }
  return false;
}

function isSameTurnStep(events: HubEvent[], seqA: number, seqB: number): boolean {
  const lo = Math.min(seqA, seqB);
  const hi = Math.max(seqA, seqB);
  return !hasUserMessageBetween(events, lo, hi);
}

function isCandidateNewerThanExisting(
  cand: { afterSeq: number; startedAt: number; startedAtServer: boolean },
  existing: LiveSegmentMeta,
): boolean {
  if (cand.afterSeq !== existing.afterSeq) {
    return cand.afterSeq > existing.afterSeq;
  }
  if (cand.startedAtServer && existing.startedAtServer && cand.startedAt > 0 && existing.startedAt > 0) {
    return cand.startedAt > existing.startedAt;
  }
  return false;
}

function applyLiveDelta(
  d: SessionStreamState,
  e: {
    kind: 'assistant_delta' | 'thinking_delta';
    id: string;
    delta: string;
    deltaSeq?: number;
    deltaSeqStart?: number;
    afterSeq?: number;
    ts: number;
  },
  recordPending: boolean,
): boolean {
  const afterSeq = e.afterSeq ?? Math.max(d.contiguousSeq, d.maxSeq);
  if (recordPending && (!d.subscribed || d.loading || d.syncing)) {
    if (d.pendingLiveDeltas.length < MAX_PENDING_LIVE_DELTAS) {
      d.pendingLiveDeltas.push({
        kind: e.kind,
        id: e.id,
        delta: e.delta,
        deltaSeq: e.deltaSeq,
        deltaSeqStart: e.deltaSeqStart,
        afterSeq,
        ts: e.ts,
      });
    }
  }
  const isThink = e.kind === 'thinking_delta';
  const textMap = isThink ? d.liveThinking : d.live;
  const metaMap = isThink ? d.liveThinkingMeta : d.liveMeta;
  const prevMeta = metaMap.get(e.id);
  const seqEnd = e.deltaSeq;
  const seqStart = e.deltaSeqStart ?? e.deltaSeq;
  // If a newer incarnation of the same id starts after a higher persisted seq (e.g. Claude multi-block msg_id),
  // start a clean segment rather than deduping against the earlier incarnation's deltaSeq.
  const isNewIncarnation = prevMeta != null && e.afterSeq != null && e.afterSeq > prevMeta.afterSeq;
  if (!isNewIncarnation && seqEnd != null && prevMeta && prevMeta.seq > 0) {
    if (seqEnd <= prevMeta.seq) {
      return false;
    }
    if (seqStart != null && seqStart <= prevMeta.seq) {
      // Coalesced batch partially overlaps already-applied prefix: replace cleanly if it starts at seq 1
      // (complete untruncated prefix), otherwise mark non-contiguous rather than duplicating overlapped bytes.
      if (seqStart === 1 && !prevMeta.truncated) {
        textMap.set(e.id, e.delta);
        prevMeta.seq = seqEnd;
        prevMeta.contiguous = true;
        return true;
      }
      prevMeta.contiguous = false;
      return false;
    }
  }
  if (!prevMeta && textMap.size > 0) {
    // A new streaming segment id within the same turn step supersedes any abandoned earlier segment
    // (preserving older-daemon pre-steer segments separated by an intervening user_message).
    const evictedIds: string[] = [];
    for (const [oldId, oldMeta] of [...metaMap.entries()]) {
      if (oldId === e.id) continue;
      if (oldMeta.afterSeq <= afterSeq && !hasUserMessageBetween(d.events, oldMeta.afterSeq, afterSeq)) {
        textMap.delete(oldId);
        metaMap.delete(oldId);
        evictedIds.push(oldId);
      }
    }
    if (recordPending && evictedIds.length > 0) {
      const evicted = new Set(evictedIds);
      prunePendingDeltas(d, (pd) => pd.kind === e.kind && evicted.has(pd.id) && pd.afterSeq <= afterSeq);
    }
  }
  if (!prevMeta || isNewIncarnation) {
    const hasServerTs = typeof e.ts === 'number' && e.ts > 0;
    textMap.set(e.id, e.delta);
    metaMap.set(e.id, {
      seq: seqEnd ?? 0,
      afterSeq,
      startedAt: hasServerTs ? e.ts : Date.now(),
      startedAtServer: hasServerTs,
      truncated: false,
      contiguous: seqStart == null || seqStart === 1,
    });
  } else {
    textMap.set(e.id, (textMap.get(e.id) ?? '') + e.delta);
    if (seqEnd != null) {
      const checkStart = seqStart ?? seqEnd;
      if (prevMeta.seq > 0 && checkStart !== prevMeta.seq + 1) {
        prevMeta.contiguous = false;
      } else if (prevMeta.seq === 0 && checkStart > 1) {
        prevMeta.contiguous = false;
      }
      if (seqEnd > prevMeta.seq) prevMeta.seq = seqEnd;
    }
  }
  return true;
}

function prunePendingDeltas(
  d: SessionStreamState,
  predicate: (pd: PendingLiveDelta) => boolean,
): void {
  if (d.pendingLiveDeltas.length === 0) return;
  d.pendingLiveDeltas = d.pendingLiveDeltas.filter((pd) => !predicate(pd));
}

function isLiveSegmentSuperseded(
  kind: 'text' | 'thinking',
  seg: { id: string; afterSeq?: number },
  events: HubEvent[],
  clearSeq: number,
): boolean {
  const afterSeq = seg.afterSeq ?? 0;
  if (clearSeq > afterSeq) return true;
  for (let i = events.length - 1; i >= 0; i--) {
    const e = events[i];
    if (e.seq <= 0) continue;
    // `events` is ordered by ascending seq; events at or before `afterSeq` preceded this segment.
    if (e.seq <= afterSeq) break;
    if (kind === 'text' && e.kind === 'assistant_text') return true;
    if (kind === 'thinking' && (e.kind === 'thinking' || e.kind === 'assistant_text')) return true;
    if (e.kind === 'tool_call' && !isSubagentBindToolCall(e)) return true;
    if (
      e.kind === 'error' ||
      isRetrySystemEvent(e) ||
      e.kind === 'turn_end' ||
      e.kind === 'cleared' ||
      e.kind === 'rewound' ||
      e.kind === 'interrupted' ||
      (e.kind === 'status' && (e.status === 'exited' || e.status === 'error'))
    ) {
      return true;
    }
  }
  return false;
}

export function applyEventsToStream(
  d: SessionStreamState,
  evs: HubEvent[],
  opts?: {
    authoritative?: boolean;
    sinceSeq?: number;
    reset?: boolean;
    replay?: boolean;
    historical?: boolean;
    onClear?: () => void;
    onRewind?: () => void;
  },
): { changed: boolean; diffChanged: boolean; gapDetected: boolean } {
  if (evs.length === 0) return { changed: false, diffChanged: false, gapDetected: false };
  const recordPending = !opts?.authoritative && !opts?.replay;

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
      if (e.kind === 'assistant_delta' || e.kind === 'thinking_delta') {
        if (applyLiveDelta(d, e, recordPending)) changed = true;
      }
    }
    return { changed, diffChanged: false, gapDetected: false };
  }

  let changed = false;
  let diffChanged = false;
  let inOrder = true;
  const prevMaxSeq = d.maxSeq;
  let prevMinSeq = 0;
  for (let i = 0; i < d.events.length; i++) {
    if (d.events[i].seq > 0) {
      prevMinSeq = d.events[i].seq;
      break;
    }
  }
  let lastSeq = d.events.length ? d.events[d.events.length - 1].seq : 0;
  let authMax = 0;
  let incomingMax = 0;
  const addedUsers: UserMessageSummary[] = [];

  for (const e of evs) {
    if (e.kind === 'assistant_delta' || e.kind === 'thinking_delta') {
      if (applyLiveDelta(d, e, recordPending)) changed = true;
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
    if (e.kind === 'thinking') {
      clearLiveThinkingBefore(d, e.seq);
      if (recordPending) {
        prunePendingDeltas(d, (pd) => pd.kind === 'thinking_delta' && (e.seq <= 0 || pd.afterSeq < e.seq));
      }
    }
    if (e.kind === 'assistant_text') {
      clearAllLiveBefore(d, e.seq);
      if (recordPending) {
        prunePendingDeltas(d, (pd) => e.seq <= 0 || pd.afterSeq < e.seq);
      }
    }
    if (e.kind === 'tool_call' && !isSubagentBindToolCall(e)) {
      clearAllLiveBefore(d, e.seq);
      if (recordPending) {
        prunePendingDeltas(d, (pd) => e.seq <= 0 || pd.afterSeq < e.seq);
      }
    }
    if (
      e.kind === 'error' ||
      isRetrySystemEvent(e) ||
      e.kind === 'turn_end' ||
      e.kind === 'interrupted' ||
      (e.kind === 'status' && (e.status === 'exited' || e.status === 'error'))
    ) {
      clearAllLiveBefore(d, e.seq);
      if (e.seq <= 0 || d.livePlaceholderSeq === null || d.livePlaceholderSeq < e.seq) {
        d.livePlaceholderSeq = null;
      }
      if (recordPending) {
        prunePendingDeltas(d, (pd) => e.seq <= 0 || pd.afterSeq < e.seq);
      }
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
      const droppedExisting = prevMinSeq > 0 && prevMinSeq <= clearedAt;
      const isHistoricalClear = !!opts?.historical || (prevMaxSeq > 0 && clearedAt < prevMaxSeq && !droppedExisting);
      d.clearSeq = Math.max(d.clearSeq, clearedAt);
      if (!isHistoricalClear) d.resetEpoch++;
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
      clearAllLiveBefore(d, clearedAt);
      if (clearedAt <= 0 || d.livePlaceholderSeq === null || d.livePlaceholderSeq < clearedAt) {
        d.livePlaceholderSeq = null;
      }
      prunePendingDeltas(d, (pd) => clearedAt <= 0 || pd.afterSeq < clearedAt);
      if (!isHistoricalClear) {
        d.loadingOlder = false;
        d.syncError = null;
        opts?.onClear?.();
      }
    }
    const postUsers = addedUsers.filter((um) => um.seq > d.clearSeq);
    if (postUsers.length > 0) {
      d.userMessages = mergeUserMessages(d.userMessages, postUsers, d.clearSeq);
    }
    const rewoundEvents = d.events.filter((e): e is Extract<HubEvent, { kind: 'rewound' }> => e.kind === 'rewound');
    if (rewoundEvents.length > 0) {
      let anyDropped = false;
      let anyLiveDropped = false;
      let maxDroppedRewindSeq = 0;
      let maxLiveRewindSeq = 0;
      if (!opts?.historical) {
        for (const e of evs) {
          if (e.kind === 'rewound' && e.seq > d.clearSeq && (prevMaxSeq === 0 || e.seq >= prevMaxSeq)) {
            if (e.seq > maxLiveRewindSeq) maxLiveRewindSeq = e.seq;
          }
        }
      }
      const incomingLiveRewind = maxLiveRewindSeq > 0;
      // Advance `contiguousSeq` across any newly-inserted contiguous events before evaluating rewind bridges.
      advanceContiguous(d);
      // Apply all `rewound` markers in chronological ascending seq order so multi-rewind backlogs never resurrect earlier turns.
      for (const rw of rewoundEvents) {
        const hadDropped = d.events.some((e) => e.seq >= rw.toSeq && e.seq < rw.seq);
        if (hadDropped) {
          anyDropped = true;
          if (rw.seq > maxDroppedRewindSeq) maxDroppedRewindSeq = rw.seq;
          if (
            !opts?.historical &&
            (prevMaxSeq === 0 || (prevMinSeq > 0 && prevMinSeq < rw.seq && prevMaxSeq >= rw.toSeq))
          ) {
            anyLiveDropped = true;
          }
          const kept: HubEvent[] = [];
          for (const e of d.events) {
            if (e.seq >= rw.toSeq && e.seq < rw.seq) {
              d.seqs.delete(e.seq);
              continue;
            }
            kept.push(e);
          }
          d.events = kept;
        }
        d.userMessages = d.userMessages.filter((um) => um.seq < rw.toSeq || um.seq > rw.seq);
        if (rw.toSeq <= 1) {
          d.hasMore = false;
        }
        // Only bridge `contiguousSeq` across the truncated seq hole when no gap existed before `rw.toSeq`.
        if (d.contiguousSeq >= rw.toSeq - 1) {
          if (rw.seq > d.contiguousSeq) d.contiguousSeq = rw.seq;
          advanceContiguous(d);
        }
      }
      if (anyDropped) {
        diffChanged = true;
      }
      const rewindClearSeq = Math.max(maxDroppedRewindSeq, maxLiveRewindSeq);
      if (rewindClearSeq > 0) {
        clearAllLiveBefore(d, rewindClearSeq);
        if (d.livePlaceholderSeq !== null && d.livePlaceholderSeq < rewindClearSeq) {
          d.livePlaceholderSeq = null;
        }
        prunePendingDeltas(d, (pd) => pd.afterSeq < rewindClearSeq);
      }
      if (anyLiveDropped || incomingLiveRewind) {
        d.resetEpoch++;
        d.loadingOlder = false;
        opts?.onRewind?.();
      }
    }
  }

  if (opts?.authoritative && (opts.reset || opts.sinceSeq == null || opts.sinceSeq <= d.contiguousSeq)) {
    if (authMax > d.contiguousSeq) d.contiguousSeq = authMax;
  }
  advanceContiguous(d);

  const gapDetected =
    !opts?.authoritative && !opts?.historical && d.loaded && incomingMax > d.clearSeq && incomingMax > d.contiguousSeq;
  return { changed, diffChanged, gapDetected };
}

/**
 * Apply a `session.subscribe` / `session.backlog` snapshot while preserving sequenced events and
 * reconciling daemon in-flight streaming snapshots (`opts.live`) with concurrent live deltas without duplication.
 */
export function applySnapshotToStream(
  d: SessionStreamState,
  snapshotEvents: HubEvent[],
  opts: {
    sinceSeq: number;
    reset: boolean;
    authoritative: boolean;
    clearHistoryBeforeApply?: boolean;
    live?: LiveStreamSnapshot;
    infoStatus?: string;
    infoLastSeq?: number;
    onClear?: () => void;
    onRewind?: () => void;
  },
): { changed: boolean; diffChanged: boolean; gapDetected: boolean } {
  let changed = false;
  let diffChanged = false;
  let trailingEvents: HubEvent[] = [];
  let savedLive = new Map<string, string>();
  let savedLiveMeta = new Map<string, LiveSegmentMeta>();
  let savedLiveThinking = new Map<string, string>();
  let savedLiveThinkingMeta = new Map<string, LiveSegmentMeta>();

  const pendingDeltas = d.pendingLiveDeltas;
  d.pendingLiveDeltas = [];
  const prevLiveKey = liveStateFingerprint(d);
  const hadPlaceholder = d.livePlaceholderSeq !== null;
  d.livePlaceholderSeq = null;
  // When already subscribed (e.g. unexpected `session.backlog` from reconnect retry or resync),
  // preserve contiguous local live state that is strictly fresher than the incoming daemon snapshot.
  const preserveFresherLocal = d.subscribed && !hadPlaceholder;
  const existingLive = preserveFresherLocal ? new Map(d.live) : null;
  const existingLiveMeta = preserveFresherLocal
    ? new Map([...d.liveMeta.entries()].map(([k, v]) => [k, { ...v }]))
    : null;
  const existingLiveThinking = preserveFresherLocal ? new Map(d.liveThinking) : null;
  const existingLiveThinkingMeta = preserveFresherLocal
    ? new Map([...d.liveThinkingMeta.entries()].map(([k, v]) => [k, { ...v }]))
    : null;

  let snapshotMax = 0;
  for (const e of snapshotEvents) {
    if (e.seq > snapshotMax) snapshotMax = e.seq;
  }

  if (opts.clearHistoryBeforeApply) {
    const floor = Math.max(snapshotMax, d.clearSeq);
    trailingEvents = d.events.filter((e) => e.seq > floor);
    if (!d.loaded && opts.live === undefined) {
      savedLive = new Map(d.live);
      savedLiveMeta = new Map(d.liveMeta);
      savedLiveThinking = new Map(d.liveThinking);
      savedLiveThinkingMeta = new Map(d.liveThinkingMeta);
    }
    d.events = [];
    d.seqs.clear();
    if (d.clearSeq > 0) d.seqs.add(d.clearSeq);
    d.maxSeq = d.clearSeq;
    d.contiguousSeq = d.clearSeq;
    clearAllLive(d);
    d.loadingOlder = false;
    d.resetEpoch++;
    d.diffVersion++;
    changed = true;
    diffChanged = true;
  }

  const snapRes = applyEventsToStream(d, snapshotEvents, {
    authoritative: opts.authoritative,
    sinceSeq: opts.sinceSeq,
    reset: opts.reset,
    replay: true,
    onClear: opts.onClear,
    onRewind: opts.onRewind,
  });
  changed = changed || snapRes.changed;
  diffChanged = diffChanged || snapRes.diffChanged;

  const trailRes =
    trailingEvents.length > 0
      ? applyEventsToStream(d, trailingEvents, { replay: true, onClear: opts.onClear, onRewind: opts.onRewind })
      : { changed: false, diffChanged: false, gapDetected: false };
  changed = changed || trailRes.changed;
  diffChanged = diffChanged || trailRes.diffChanged;

  if (opts.live !== undefined) {
    const infoStale = opts.infoLastSeq != null && snapshotMax > opts.infoLastSeq;
    const settledStatus =
      !infoStale &&
      (opts.infoStatus === 'idle' || opts.infoStatus === 'exited' || opts.infoStatus === 'error');
    const snapshotSeqBound = Math.max(snapshotMax, opts.sinceSeq, opts.infoLastSeq ?? 0);
    const isStale = (kind: 'text' | 'thinking', id: string, afterSeq: number) =>
      isLiveSegmentSuperseded(kind, { id, afterSeq }, d.events, d.clearSeq) ||
      (settledStatus && afterSeq <= snapshotSeqBound);

    clearAllLive(d);
    const supersededTextAfter = new Map<string, number>();
    const supersededThinkAfter = new Map<string, number>();

    const applySnapshotSegments = (
      kind: 'text' | 'thinking',
      segs: LiveStreamSegment[] | undefined,
      targetMap: Map<string, string>,
      targetMeta: Map<string, LiveSegmentMeta>,
      superseded: Map<string, number>,
      localMap: Map<string, string> | null,
      localMeta: Map<string, LiveSegmentMeta> | null,
    ) => {
      for (const seg of segs ?? []) {
        const segAfter = seg.afterSeq ?? 0;
        if (isStale(kind, seg.id, segAfter)) {
          const prev = superseded.get(seg.id);
          if (prev === undefined || segAfter > prev) {
            superseded.set(seg.id, segAfter);
          }
          continue;
        }
        const exText = localMap?.get(seg.id);
        const exMeta = localMeta?.get(seg.id);
        const localIsNewerIncarnation = exMeta != null && exMeta.afterSeq > segAfter;
        const localIsAheadSameIncarnation = exMeta != null && exMeta.afterSeq === segAfter && exMeta.seq > seg.seq;
        if (
          exText !== undefined &&
          exMeta &&
          exMeta.contiguous &&
          (localIsNewerIncarnation || localIsAheadSameIncarnation)
        ) {
          targetMap.set(seg.id, exText);
          targetMeta.set(seg.id, {
            ...exMeta,
            startedAt: localIsNewerIncarnation
              ? exMeta.startedAt
              : exMeta.startedAtServer
                ? exMeta.startedAt
                : seg.startedAt,
            startedAtServer: localIsNewerIncarnation ? exMeta.startedAtServer : true,
            truncated: localIsNewerIncarnation ? exMeta.truncated : exMeta.truncated || !!seg.truncated,
          });
        } else {
          targetMap.set(seg.id, seg.text);
          targetMeta.set(seg.id, {
            seq: seg.seq,
            afterSeq: segAfter,
            startedAt: seg.startedAt,
            startedAtServer: true,
            truncated: !!seg.truncated,
            contiguous: true,
          });
        }
      }
      if (localMap && localMeta) {
        for (const [id, text] of localMap) {
          if (targetMap.has(id)) continue;
          const exMeta = localMeta.get(id);
          if (!exMeta || !exMeta.contiguous) continue;
          const supAfter = superseded.get(id);
          if (supAfter !== undefined && exMeta.afterSeq <= supAfter) continue;
          if (isStale(kind, id, exMeta.afterSeq)) continue;
          // Arbitrate same-step cross-id conflicts against segments already present from `opts.live`:
          // only replace when strictly newer (higher afterSeq, or same afterSeq with strictly newer server startedAt).
          const conflictIds: string[] = [];
          let blocked = false;
          for (const [existId, existMeta] of targetMeta) {
            if (!isSameTurnStep(d.events, exMeta.afterSeq, existMeta.afterSeq)) continue;
            if (isCandidateNewerThanExisting(exMeta, existMeta)) {
              conflictIds.push(existId);
            } else {
              blocked = true;
              break;
            }
          }
          if (blocked) continue;
          for (const cid of conflictIds) {
            targetMap.delete(cid);
            targetMeta.delete(cid);
          }
          targetMap.set(id, text);
          targetMeta.set(id, exMeta);
        }
      }
    };

    applySnapshotSegments(
      'text',
      opts.live.text,
      d.live,
      d.liveMeta,
      supersededTextAfter,
      existingLive,
      existingLiveMeta,
    );
    applySnapshotSegments(
      'thinking',
      opts.live.thinking,
      d.liveThinking,
      d.liveThinkingMeta,
      supersededThinkAfter,
      existingLiveThinking,
      existingLiveThinkingMeta,
    );

    // Track earliest server timestamp per (kind, id, afterSeq) so later chunks of an abandoned earlier segment
    // cannot override a newer daemon snapshot segment during pending-delta replay.
    const pendingStartTs = new Map<string, number>();
    for (const pd of pendingDeltas) {
      if (typeof pd.ts === 'number' && pd.ts > 0) {
        const pk = `${pd.kind}\0${pd.id}\0${pd.afterSeq}`;
        const prevTs = pendingStartTs.get(pk);
        if (prevTs === undefined || pd.ts < prevTs) {
          pendingStartTs.set(pk, pd.ts);
        }
      }
    }

    for (const pd of pendingDeltas) {
      const kind = pd.kind === 'assistant_delta' ? 'text' : 'thinking';
      const superseded = kind === 'text' ? supersededTextAfter : supersededThinkAfter;
      const supAfter = superseded.get(pd.id);
      if (supAfter !== undefined && pd.afterSeq <= supAfter) continue;
      if (isStale(kind, pd.id, pd.afterSeq)) continue;
      const targetMap = kind === 'thinking' ? d.liveThinking : d.live;
      const targetMeta = kind === 'thinking' ? d.liveThinkingMeta : d.liveMeta;
      if (!targetMap.has(pd.id) && targetMeta.size > 0) {
        const pk = `${pd.kind}\0${pd.id}\0${pd.afterSeq}`;
        const startTs = pendingStartTs.get(pk) ?? 0;
        const cand = {
          afterSeq: pd.afterSeq,
          startedAt: startTs,
          startedAtServer: startTs > 0,
        };
        let blocked = false;
        for (const [, existMeta] of targetMeta) {
          if (!isSameTurnStep(d.events, pd.afterSeq, existMeta.afterSeq)) continue;
          if (!isCandidateNewerThanExisting(cand, existMeta)) {
            blocked = true;
            break;
          }
        }
        if (blocked) continue;
      }
      applyLiveDelta(d, pd, false);
    }
  } else if (savedLive.size > 0 || savedLiveThinking.size > 0) {
    const hasFinalInSnapshot = (kind: 'assistant_text' | 'thinking', id: string, afterSeq: number) =>
      snapshotEvents.some((e) => e.seq > afterSeq && e.kind === kind && liveIdMatches(id, e.id));
    for (const [id, text] of savedLive) {
      const meta = savedLiveMeta.get(id);
      if (!hasFinalInSnapshot('assistant_text', id, meta?.afterSeq ?? 0) && !d.live.has(id)) {
        d.live.set(id, text);
        if (meta) d.liveMeta.set(id, meta);
        changed = true;
      }
    }
    for (const [id, text] of savedLiveThinking) {
      const meta = savedLiveThinkingMeta.get(id);
      if (!hasFinalInSnapshot('thinking', id, meta?.afterSeq ?? 0) && !d.liveThinking.has(id)) {
        d.liveThinking.set(id, text);
        if (meta) d.liveThinkingMeta.set(id, meta);
        changed = true;
      }
    }
  } else if (hadPlaceholder && opts.infoStatus && opts.infoStatus !== 'running') {
    clearAllLive(d);
  }

  if (liveStateFingerprint(d) !== prevLiveKey) {
    changed = true;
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
 * - Paging back for older history (`loadingOlder`) shows `'loading_older'` with 120ms anti-flicker
 *   delay when messages are visible (0ms when empty, e.g. auto-loading after a rewind).
 * - Sync failures show `'error'` immediately (`0ms`) while the stream still needs synchronization.
 */
export function resolveChatSyncState(params: {
  hostStatus?: 'connecting' | 'connected' | 'disconnected' | 'error';
  loaded?: boolean;
  loading?: boolean;
  hydrating?: boolean;
  syncing?: boolean;
  hasMore?: boolean;
  loadingOlder?: boolean;
  syncError?: string | null;
  subscribed?: boolean;
  contiguousSeq?: number;
  maxSeq?: number;
  infoLastSeq?: number;
  hasVisibleContent: boolean;
}): ChatSyncState {
  // Static/read-only ChatView callers (e.g. SubagentTab, HistoryView) pass none of the stream lifecycle props.
  const hasStreamTracking =
    params.loaded !== undefined ||
    params.loading !== undefined ||
    params.hydrating !== undefined ||
    params.syncing !== undefined ||
    params.loadingOlder !== undefined ||
    params.subscribed !== undefined ||
    params.syncError !== undefined;
  if (!hasStreamTracking) {
    return { phase: 'none', delayMs: 0 };
  }

  const hostStatus = params.hostStatus;
  if (hostStatus === 'disconnected' || hostStatus === 'error') {
    return { phase: 'none', delayMs: 0 };
  }

  const loaded = !!params.loaded;
  const loading = !!params.loading;
  const hydrating = !!params.hydrating;
  const syncing = !!params.syncing;
  const loadingOlder = !!params.loadingOlder && params.hasMore !== false;
  const subscribed = !!params.subscribed;
  const contiguousSeq = params.contiguousSeq ?? 0;
  const maxSeq = params.maxSeq ?? 0;
  const infoLastSeq = params.infoLastSeq ?? 0;
  const syncError = params.syncError ?? null;
  const hasVisibleContent = params.hasVisibleContent;
  const knownBehind = infoLastSeq > contiguousSeq || maxSeq > contiguousSeq;

  if (hostStatus === 'connecting') {
    if (!hasVisibleContent && infoLastSeq <= 0 && !loading && !syncing && !loadingOlder) {
      return { phase: 'none', delayMs: 0 };
    }
    if (!hasVisibleContent && infoLastSeq > 0) {
      return { phase: 'connecting', delayMs: SYNC_DELAY_KNOWN_BEHIND_MS };
    }
    return {
      phase: 'connecting',
      delayMs: knownBehind || loadingOlder ? SYNC_DELAY_KNOWN_BEHIND_MS : SYNC_DELAY_UNCERTAIN_MS,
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

  if (loadingOlder) {
    return {
      phase: 'loading_older',
      delayMs: hasVisibleContent ? SYNC_DELAY_KNOWN_BEHIND_MS : 0,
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

export interface SessionSyncFence {
  next(key: string): number;
  get(key: string): number | undefined;
  isCurrent(key: string, gen: number): boolean;
  invalidateHost(hostId: string, extraKeys?: Iterable<string>): void;
  delete(key: string): void;
  deleteHost(hostId: string): void;
}

/**
 * Monotonic per-session sync epoch fence shared across `loadSession`, `catchUp`, and host disconnects.
 * Uses a global monotonic counter so evicted/recreated session keys can never collide with stale generations.
 */
export function createSessionSyncFence(): SessionSyncFence {
  const gens = new Map<string, number>();
  let seq = 0;

  return {
    next(key) {
      const g = ++seq;
      gens.set(key, g);
      return g;
    },
    get(key) {
      return gens.get(key);
    },
    isCurrent(key, gen) {
      return gens.get(key) === gen;
    },
    invalidateHost(hostId, extraKeys) {
      const prefix = `${hostId}::`;
      const seen = new Set<string>();
      for (const key of gens.keys()) {
        if (key.startsWith(prefix)) seen.add(key);
      }
      if (extraKeys) {
        for (const key of extraKeys) {
          if (key.startsWith(prefix)) seen.add(key);
        }
      }
      for (const key of seen) {
        gens.set(key, ++seq);
      }
    },
    delete(key) {
      gens.delete(key);
    },
    deleteHost(hostId) {
      const prefix = `${hostId}::`;
      for (const key of [...gens.keys()]) {
        if (key.startsWith(prefix)) gens.delete(key);
      }
    },
  };
}
