import type { HubEvent, UserMessageSummary } from './types';

export const MAX_TERM_BACKLOG_BYTES = 2 * 1024 * 1024;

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

  return {
    changed,
    diffChanged,
    gapDetected: snapRes.gapDetected || trailRes.gapDetected,
  };
}
