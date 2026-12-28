import { useCallback, useSyncExternalStore } from 'react';
import { lsGet, lsSet } from '../util';
import { deleteChatScrollState, deleteReviewPaneState } from '../chatScrollState';
import { dismissComposerReedit } from '../composerState';
import {
  applyEventsToStream,
  applySnapshotToStream,
  buildSessionCacheSnapshot,
  createSessionCacheCoordinator,
  createSessionStream,
  createSessionSyncFence,
  createUnsubscribeQueue,
  hydrateStreamFromCache,
  isStaleHistoryResponse,
  mergeCatchUpTimerSpec,
  mergeUserMessages,
  nextStaleBackoff,
  pickEvictableSessions,
  planGapCatchUp,
  planStaleCatchUp,
  pushTermChunk,
  releaseInactiveStreamBuffers,
  sessionCacheFingerprint,
  shouldApplySessionInfoSnapshot,
  shouldCancelCatchUpTimer,
  updateHostClockSample,
  type CachedSessionSnapshot,
  type HostClockSample,
  type LiveSegmentMeta,
  type SessionStreamState,
  type StaleBackoffEntry,
} from '../sessionStream';
import { getLang, getT } from '../i18n';
import { isUnknownMethod, type ErrorDetail } from '../rpcError';
import { hubCall, rpc } from '../transport';
import { markSeen, unseenTurn } from '../overview';
import type {
  ClientSettings,
  HubEvent,
  LiveStreamSnapshot,
  SessionCacheStats,
  SessionInfo,
  UserMessageSummary,
} from '../types';
import { getAndroidBridge, hasAndroidBg } from '../androidBridge';
import {
  DEFAULT_BACKGROUND,
  DEFAULT_NOTIFY,
  DEFAULT_SESSION_CACHE,
  errText,
  isMobile,
  setState,
  skey,
  state,
  syncUiState,
  toast,
  visibleChildSessions,
} from './state';
import { hostStatus, sessionInfo, upsertSession } from './agents';
import { createDeltaCoalescer, onHostEvicted, onSessionEvicted } from './bus';

const t = getT('store');

// ---------- Session event streams ----------

export type SessionData = SessionStreamState;

export interface SessionLiveData {
  live: Map<string, string>;
  liveMeta: Map<string, LiveSegmentMeta>;
  liveThinking: Map<string, string>;
  liveThinkingMeta: Map<string, LiveSegmentMeta>;
  liveVersion: number;
}

export const sessionData = new Map<string, SessionData>();
/** Full session subscribers (`useSessionData`): notified on both structural updates and coalesced live delta ticks. */
export const sessionSubs = new Map<string, Set<() => void>>();
/** Structural-only session subscribers (`useSessionStructure` / `useSessionDiffEvents`): never notified on pure live delta ticks. */
export const sessionStructSubs = new Map<string, Set<() => void>>();
/** Live-stream subscribers (`useSessionLive`): notified on coalesced live delta ticks and structural updates that may mutate live buffers. */
export const sessionLiveSubs = new Map<string, Set<() => void>>();
const sessionStructVersions = new Map<string, number>();
const sessionLiveVersions = new Map<string, number>();
const liveDeltaCoalescer = createDeltaCoalescer((key) => bumpLive(key));
export const inactiveTimers = new Map<string, ReturnType<typeof setTimeout>>();
export const inFlightUnsub = new Map<string, Promise<void>>();
export const catchUpTimers = new Map<
  string,
  { timer: ReturnType<typeof setTimeout>; fireAt: number; targetSeq: number; kind: 'stale' | 'gap' }
>();
export const staleBackoff = new Map<string, StaleBackoffEntry>();
export const persistTimers = new Map<string, ReturnType<typeof setTimeout>>();
export const persistedFingerprints = new Map<string, string>();
export const inFlightHydrate = new Map<string, Promise<boolean>>();
/** Calibrated `serverNow - localNow` samples per host from `session.subscribe` / `session.backlog`. */
export const hostClockSamples = new Map<string, HostClockSample>();
const cacheOps = createSessionCacheCoordinator();
export const unsubQueue = createUnsubscribeQueue(5_000);

export function recordHostServerNow(
  hostId: string,
  serverNow: unknown,
  opts?: { t0?: number; t1?: number; isBulk?: boolean },
): void {
  const next = updateHostClockSample(hostClockSamples.get(hostId), {
    serverNow,
    t0: opts?.t0,
    t1: opts?.t1,
    isBulk: opts?.isBulk,
  });
  if (next) hostClockSamples.set(hostId, next);
}

/** Estimated `daemonTime - localTime` (ms) for a host (`0` for local host, `undefined` until calibrated on remote). */
export function getHostClockOffset(hostId: string | undefined): number | undefined {
  if (!hostId) return undefined;
  const measured = hostClockSamples.get(hostId);
  if (measured !== undefined) return measured.offsetMs;
  const h = state.hosts.find((x) => x.config.id === hostId);
  return h?.config.kind === 'local' ? 0 : undefined;
}

/** Max recently visited inactive sessions kept warm in `sessionData` before LRU eviction. */
const MAX_INACTIVE_SESSIONS = 16;
/** Grace period before unsubscribing an unmounted session so quick switches / StrictMode don't thrash. */
const INACTIVE_UNSUBSCRIBE_DELAY_MS = 5_000;
/** Max buffered events retained on an inactive cached session after it unsubscribes. */
const INACTIVE_TRIM_EVENTS = 400;
/** Debounce window before persisting settled turn updates to local disk cache. */
const CACHE_PERSIST_DEBOUNCE_MS = 2_500;

function parseSessionKey(key: string): [string, string] | null {
  const i = key.indexOf('::');
  if (i <= 0 || i + 2 >= key.length) return null;
  return [key.slice(0, i), key.slice(i + 2)];
}

export function touchSession(key: string, d: SessionData) {
  sessionData.delete(key);
  sessionData.set(key, d);
}

export function cancelInactiveCleanup(key: string) {
  const t = inactiveTimers.get(key);
  if (t !== undefined) {
    clearTimeout(t);
    inactiveTimers.delete(key);
  }
}

export function cancelCatchUpTimer(key: string) {
  const entry = catchUpTimers.get(key);
  if (entry !== undefined) {
    clearTimeout(entry.timer);
    catchUpTimers.delete(key);
  }
}

export function scheduleCatchUpTimer(
  hostId: string,
  sid: string,
  delayMs: number,
  targetSeq: number,
  kind: 'stale' | 'gap',
) {
  const key = skey(hostId, sid);
  const now = Date.now();
  const clampedDelay = Math.max(0, delayMs);
  const existing = catchUpTimers.get(key);
  const merged = mergeCatchUpTimerSpec(existing, {
    fireAt: now + clampedDelay,
    targetSeq,
    kind,
  });
  if (!merged.reschedule && existing) {
    existing.targetSeq = merged.next.targetSeq;
    existing.kind = merged.next.kind;
    return;
  }
  if (existing) {
    clearTimeout(existing.timer);
    catchUpTimers.delete(key);
  }
  const entry = {
    fireAt: merged.next.fireAt,
    targetSeq: merged.next.targetSeq,
    kind: merged.next.kind,
    timer: setTimeout(() => {
      if (catchUpTimers.get(key) === entry) catchUpTimers.delete(key);
      if (!isSessionActive(key) || hostStatus(hostId).status !== 'connected') return;
      const d = sessionData.get(key);
      if (!d || !d.loaded || d.loading || catching.has(key)) return;
      const info = sessionInfo(hostId, sid);
      const needsGap = d.maxSeq > d.contiguousSeq;
      const needsInfo = !!info && info.lastSeq > d.contiguousSeq;
      if (!needsGap && !needsInfo) return;
      void catchUp(hostId, sid, needsInfo ? info!.lastSeq : undefined);
    }, clampedDelay),
  };
  catchUpTimers.set(key, entry);
}

export function reconcileActiveStreamWithInfo(hostId: string, info: SessionInfo) {
  const key = skey(hostId, info.id);
  if (info.lastSeq <= 0 || !isSessionActive(key)) return;
  const d = sessionData.get(key);
  if (!d || !d.loaded || d.syncError) return;
  if (d.contiguousSeq >= info.lastSeq) {
    staleBackoff.delete(key);
    const pending = catchUpTimers.get(key);
    if (pending && shouldCancelCatchUpTimer(pending, d.contiguousSeq, d.maxSeq)) {
      cancelCatchUpTimer(key);
    }
    return;
  }
  if (hostStatus(hostId).status !== 'connected') return;
  const plan = planStaleCatchUp({
    active: true,
    loaded: d.loaded,
    loading: d.loading,
    catching: catching.has(key),
    contiguousSeq: d.contiguousSeq,
    infoLastSeq: info.lastSeq,
    infoStatus: info.status,
    now: Date.now(),
    lastCatchAt: lastCatch.get(key) ?? 0,
    backoff: staleBackoff.get(key),
  });
  if (plan.action === 'cancel') {
    const pending = catchUpTimers.get(key);
    if (pending && shouldCancelCatchUpTimer(pending, d.contiguousSeq, d.maxSeq)) {
      cancelCatchUpTimer(key);
    }
  } else if (plan.action === 'schedule') {
    scheduleCatchUpTimer(hostId, info.id, plan.delayMs, plan.targetSeq, 'stale');
  }
}

function clearResolvedCatchUpState(key: string, d: SessionData) {
  const pending = catchUpTimers.get(key);
  if (pending && shouldCancelCatchUpTimer(pending, d.contiguousSeq, d.maxSeq)) {
    cancelCatchUpTimer(key);
  }
  const bo = staleBackoff.get(key);
  if (bo && d.contiguousSeq > bo.contiguousSeq) {
    staleBackoff.delete(key);
  }
}

export function upsertSnapshotInfo(hostId: string, info: SessionInfo) {
  const cur = sessionInfo(hostId, info.id);
  if (!shouldApplySessionInfoSnapshot(cur?.lastSeq, info.lastSeq)) return;
  upsertSession(hostId, info);
}

export function isSessionActive(key: string): boolean {
  if (
    (sessionSubs.get(key)?.size ?? 0) > 0 ||
    (sessionStructSubs.get(key)?.size ?? 0) > 0 ||
    (sessionLiveSubs.get(key)?.size ?? 0) > 0
  ) {
    return true;
  }
  if (visibleChildSessions.has(key)) return true;
  if (catching.has(key)) return true;
  const v = state.view;
  if (v.kind === 'session' && skey(v.hostId, v.sessionId) === key) return true;
  const d = sessionData.get(key);
  if (d && (d.term != null || d.loading || d.hydrating || d.syncing)) return true;
  return false;
}

function dispatchUnsubscribe(hostId: string, sid: string, op: number) {
  const key = skey(hostId, sid);
  const p = rpc(hostId, 'session.unsubscribe', { sessionId: sid })
    .then(
      () => unsubQueue.completeUnsubscribe(hostId, sid, op, true, isSessionActive(key)),
      () => unsubQueue.completeUnsubscribe(hostId, sid, op, false, isSessionActive(key)),
    )
    .finally(() => {
      if (inFlightUnsub.get(key) === p) inFlightUnsub.delete(key);
    });
  inFlightUnsub.set(key, p);
}

export function unsubscribeRemote(hostId: string, sid: string) {
  const key = skey(hostId, sid);
  if (isSessionActive(key)) {
    unsubQueue.clearSession(hostId, sid);
    return;
  }
  const connected = hostStatus(hostId).status === 'connected';
  const req = unsubQueue.requestUnsubscribe(hostId, sid, connected);
  if (req.send) dispatchUnsubscribe(hostId, sid, req.op);
}

export function maybeUnsubscribeOrphan(hostId: string, sid: string) {
  const key = skey(hostId, sid);
  if (isSessionActive(key)) return;
  const connected = hostStatus(hostId).status === 'connected';
  const req = unsubQueue.requestOrphanUnsubscribe(hostId, sid, connected);
  if (req.send) dispatchUnsubscribe(hostId, sid, req.op);
}

export function releaseInactiveStream(key: string, sendUnsubscribe: boolean, forceRemoteUnsub = false, evicting = false) {
  cancelCatchUpTimer(key);
  cancelLiveDeltaTimer(key);
  const d = sessionData.get(key);
  if (!d) return;
  const parsed = parseSessionKey(key);
  if (parsed) persistSessionCacheNow(parsed[0], parsed[1]);
  const info = parsed ? sessionInfo(parsed[0], parsed[1]) : undefined;
  const preserveLiveForRunning =
    !evicting && !!info && info.status === 'running' && d.loaded && info.lastSeq <= d.contiguousSeq;
  const { wasSubscribed, changed } = releaseInactiveStreamBuffers(d, Math.max(historyTail(), INACTIVE_TRIM_EVENTS), {
    preserveLiveForRunning,
  });
  if (changed) {
    d.version++;
    sessionStructVersions.set(key, (sessionStructVersions.get(key) ?? 0) + 1);
    sessionLiveVersions.set(key, (sessionLiveVersions.get(key) ?? 0) + 1);
  }
  if (sendUnsubscribe && (wasSubscribed || forceRemoteUnsub)) {
    if (parsed) unsubscribeRemote(parsed[0], parsed[1]);
  }
}

function pruneInactiveSessions() {
  const evictKeys = pickEvictableSessions(sessionData.keys(), isSessionActive, MAX_INACTIVE_SESSIONS);
  for (const key of evictKeys) {
    cancelInactiveCleanup(key);
    cancelCatchUpTimer(key);
    cancelPersistTimer(key);
    cancelLiveDeltaTimer(key);
    releaseInactiveStream(key, true, false, true);
    sessionData.delete(key);
    sessionStructSubs.delete(key);
    sessionLiveSubs.delete(key);
    sessionStructVersions.delete(key);
    sessionLiveVersions.delete(key);
    lastCatch.delete(key);
    catching.delete(key);
    syncGen.delete(key);
    olderGen.delete(key);
    staleBackoff.delete(key);
    persistedFingerprints.delete(key);
    inFlightHydrate.delete(key);
  }
}

onSessionEvicted((hostId, sid) => {
  const key = skey(hostId, sid);
  cancelLiveDeltaTimer(key);
  sessionStructSubs.delete(key);
  sessionLiveSubs.delete(key);
  sessionStructVersions.delete(key);
  sessionLiveVersions.delete(key);
});

onHostEvicted((hostId) => {
  cancelHostLiveDeltaTimers(hostId);
  const prefix = `${hostId}::`;
  for (const key of [...sessionStructSubs.keys()]) {
    if (key.startsWith(prefix)) sessionStructSubs.delete(key);
  }
  for (const key of [...sessionLiveSubs.keys()]) {
    if (key.startsWith(prefix)) sessionLiveSubs.delete(key);
  }
  for (const key of [...sessionStructVersions.keys()]) {
    if (key.startsWith(prefix)) sessionStructVersions.delete(key);
  }
  for (const key of [...sessionLiveVersions.keys()]) {
    if (key.startsWith(prefix)) sessionLiveVersions.delete(key);
  }
});

export function scheduleInactiveCleanup(key: string) {
  if (!sessionData.has(key) || isSessionActive(key)) return;
  cancelInactiveCleanup(key);
  const timer = setTimeout(() => {
    inactiveTimers.delete(key);
    if (!sessionData.has(key) || isSessionActive(key)) return;
    releaseInactiveStream(key, true);
    pruneInactiveSessions();
  }, INACTIVE_UNSUBSCRIBE_DELAY_MS);
  inactiveTimers.set(key, timer);
}

/** Notify the store that an attached consumer (e.g. TerminalView) detached so inactive cleanup can run. */
export function notifySessionDetached(key: string) {
  scheduleInactiveCleanup(key);
}

/** Read an existing session stream without allocating an empty placeholder entry in `sessionData`. */
export function peekSession(key: string): SessionData | undefined {
  return sessionData.get(key);
}

export function getSession(key: string): SessionData {
  let d = sessionData.get(key);
  if (!d) {
    d = createSessionStream();
    sessionData.set(key, d);
  }
  return d;
}

function cacheWindowSize(): number {
  return Math.max(historyTail(), INACTIVE_TRIM_EVENTS);
}

function isDiskCacheEnabled(): boolean {
  return (state.client?.sessionCache?.maxMb ?? DEFAULT_SESSION_CACHE.maxMb) > 0;
}

function isDiskCacheEligible(hostId: string, sid: string): boolean {
  if (!isDiskCacheEnabled()) return false;
  if (!hostId || !sid || hostId === 'local') return false;
  const host = state.hosts.find((h) => h.config.id === hostId);
  if (!host || host.config.kind === 'local') return false;
  const info = sessionInfo(hostId, sid);
  if (!info) return false;
  return info.mode === 'structured' && info.tool !== 'shell' && info.tool !== 'files' && info.tool !== 'browser';
}

export function cancelPersistTimer(key: string) {
  const t = persistTimers.get(key);
  if (t !== undefined) {
    clearTimeout(t);
    persistTimers.delete(key);
  }
}

function resetDiskCacheTracking() {
  for (const t of persistTimers.values()) clearTimeout(t);
  persistTimers.clear();
  persistedFingerprints.clear();
}

export function persistSessionCacheNow(hostId: string, sid: string) {
  const key = skey(hostId, sid);
  cancelPersistTimer(key);
  if (!isDiskCacheEligible(hostId, sid)) return;
  const d = sessionData.get(key);
  if (!d || !d.loaded || d.contiguousSeq <= 0) return;
  const win = cacheWindowSize();
  const fp = sessionCacheFingerprint(d, win);
  if (persistedFingerprints.get(key) === fp) return;
  const snap = buildSessionCacheSnapshot(hostId, sid, d, win);
  if (!snap) return;
  persistedFingerprints.set(key, fp);
  void cacheOps.enqueuePut(hostId, sid, async () => {
    try {
      await hubCall('sessionCache.put', { ...snap });
    } catch {
      if (persistedFingerprints.get(key) === fp) persistedFingerprints.delete(key);
    }
  });
}

export function schedulePersistSessionCache(hostId: string, sid: string, immediate = false) {
  if (immediate) {
    persistSessionCacheNow(hostId, sid);
    return;
  }
  if (!isDiskCacheEligible(hostId, sid)) return;
  const key = skey(hostId, sid);
  cancelPersistTimer(key);
  const timer = setTimeout(() => {
    persistTimers.delete(key);
    persistSessionCacheNow(hostId, sid);
  }, CACHE_PERSIST_DEBOUNCE_MS);
  persistTimers.set(key, timer);
}

export function deleteSessionDiskCache(hostId: string, sid?: string) {
  if (sid) {
    const key = skey(hostId, sid);
    cancelPersistTimer(key);
    persistedFingerprints.delete(key);
    void cacheOps.enqueueDeleteSession(hostId, sid, async () => {
      await hubCall('sessionCache.delete', { hostId, sessionId: sid });
    });
    return;
  }
  const prefix = `${hostId}::`;
  for (const key of [...persistTimers.keys()]) {
    if (key.startsWith(prefix)) cancelPersistTimer(key);
  }
  for (const key of [...persistedFingerprints.keys()]) {
    if (key.startsWith(prefix)) persistedFingerprints.delete(key);
  }
  void cacheOps.enqueueDeleteHost(hostId, async () => {
    await hubCall('sessionCache.delete', { hostId });
  });
}

export async function getSessionCacheStats(): Promise<SessionCacheStats> {
  return hubCall<SessionCacheStats>('sessionCache.stats');
}

export async function clearSessionCache(): Promise<SessionCacheStats> {
  resetDiskCacheTracking();
  return cacheOps.enqueueClear(() => hubCall<SessionCacheStats>('sessionCache.clear'));
}

/**
 * Hydrate an unloaded remote structured chat session from the local ClientHub disk cache.
 * Safe to invoke while the host is disconnected (read-only offline viewing) or before incremental catch-up.
 */
export async function hydrateSessionFromCache(hostId: string, sid: string): Promise<boolean> {
  if (!isDiskCacheEligible(hostId, sid)) return false;
  const key = skey(hostId, sid);
  const d = getSession(key);
  if (d.loaded || d.loading || d.events.length > 0 || d.clearSeq > 0) return false;
  const existing = inFlightHydrate.get(key);
  if (existing) return existing;
  const epochBefore = d.resetEpoch;
  d.hydrating = true;
  bump(key);
  let p!: Promise<boolean>;
  p = (async () => {
    try {
      const r = await hubCall<{ hit: boolean; snapshot?: CachedSessionSnapshot }>('sessionCache.get', {
        hostId,
        sessionId: sid,
      });
      if (!r?.hit || !r.snapshot) return false;
      if (
        sessionData.get(key) !== d ||
        d.loaded ||
        d.loading ||
        d.events.length > 0 ||
        d.resetEpoch !== epochBefore ||
        d.clearSeq > 0
      ) {
        return false;
      }
      const info = sessionInfo(hostId, sid);
      const ok = hydrateStreamFromCache(d, r.snapshot, info?.lastSeq);
      if (!ok) {
        deleteSessionDiskCache(hostId, sid);
        return false;
      }
      persistedFingerprints.set(key, sessionCacheFingerprint(d, cacheWindowSize()));
      bump(key);
      return true;
    } catch {
      return false;
    } finally {
      if (inFlightHydrate.get(key) === p) inFlightHydrate.delete(key);
      if (d.hydrating) {
        d.hydrating = false;
        if (sessionData.get(key) === d) bump(key);
      }
    }
  })();
  inFlightHydrate.set(key, p);
  return p;
}

function notifySet(map: Map<string, Set<() => void>>, key: string) {
  const subs = map.get(key);
  if (!subs) return;
  for (const f of subs) f();
}

export function cancelLiveDeltaTimer(key: string): boolean {
  return liveDeltaCoalescer.cancel(key);
}

export function cancelHostLiveDeltaTimers(hostId: string): number {
  return liveDeltaCoalescer.cancelPrefix(`${hostId}::`);
}

export function hasPendingLiveDelta(key: string): boolean {
  return liveDeltaCoalescer.hasPending(key);
}

export function getSessionStructureVersion(key: string): number {
  return sessionStructVersions.get(key) ?? 0;
}

export function getSessionLiveVersion(key: string): number {
  return sessionLiveVersions.get(key) ?? 0;
}

/** Notify live-stream subscribers (`useSessionLive`) and backwards-compatible `useSessionData` subscribers without waking structural-only subscribers (`useSessionStructure`). */
export function bumpLive(key: string) {
  const d = getSession(key);
  d.version++;
  sessionLiveVersions.set(key, (sessionLiveVersions.get(key) ?? 0) + 1);
  notifySet(sessionSubs, key);
  notifySet(sessionLiveSubs, key);
}

/** Structural session update: cancels any pending coalesced delta timer and notifies structural, live, and full subscribers. */
export function bump(key: string) {
  liveDeltaCoalescer.cancel(key);
  const d = getSession(key);
  d.version++;
  sessionStructVersions.set(key, (sessionStructVersions.get(key) ?? 0) + 1);
  sessionLiveVersions.set(key, (sessionLiveVersions.get(key) ?? 0) + 1);
  notifySet(sessionStructSubs, key);
  notifySet(sessionSubs, key);
  notifySet(sessionLiveSubs, key);
}

const EMPTY_SESSION_DATA: SessionData = createSessionStream();
const EMPTY_SESSION_LIVE: SessionLiveData = {
  live: EMPTY_SESSION_DATA.live,
  liveMeta: EMPTY_SESSION_DATA.liveMeta,
  liveThinking: EMPTY_SESSION_DATA.liveThinking,
  liveThinkingMeta: EMPTY_SESSION_DATA.liveThinkingMeta,
  liveVersion: 0,
};
const EMPTY_EVENTS: HubEvent[] = [];
const noopUnsub = () => {};

function subscribeToMap(map: Map<string, Set<() => void>>, key: string, cb: () => void): () => void {
  cancelInactiveCleanup(key);
  const d = getSession(key);
  touchSession(key, d);
  let s = map.get(key);
  if (!s) map.set(key, (s = new Set()));
  s.add(cb);
  return () => {
    s!.delete(cb);
    if (s!.size === 0) {
      if (map.get(key) === s) map.delete(key);
      scheduleInactiveCleanup(key);
    }
  };
}

export function subscribeSessionData(key: string, cb: () => void): () => void {
  return subscribeToMap(sessionSubs, key, cb);
}

export function subscribeSessionStructure(key: string, cb: () => void): () => void {
  return subscribeToMap(sessionStructSubs, key, cb);
}

export function subscribeSessionLive(key: string, cb: () => void): () => void {
  return subscribeToMap(sessionLiveSubs, key, cb);
}

export function useSessionData(key: string, enabled = true): SessionData {
  const active = enabled && !!key;
  const subscribe = useCallback(
    (cb: () => void) => (active ? subscribeSessionData(key, cb) : noopUnsub),
    [active, key],
  );
  useSyncExternalStore(
    subscribe,
    () => (active ? getSession(key).version : -1),
  );
  return active ? getSession(key) : EMPTY_SESSION_DATA;
}

/** Subscribe only to structural session changes (events, sync state, userMessages), skipping pure streaming text/thinking deltas. */
export function useSessionStructure(key: string, enabled = true): SessionData {
  const active = enabled && !!key;
  const subscribe = useCallback(
    (cb: () => void) => (active ? subscribeSessionStructure(key, cb) : noopUnsub),
    [active, key],
  );
  useSyncExternalStore(
    subscribe,
    () => (active ? getSessionStructureVersion(key) : -1),
  );
  return active ? getSession(key) : EMPTY_SESSION_DATA;
}

/** Subscribe narrowly to coalesced live streaming text/thinking buffers for a session. */
export function useSessionLive(key: string, enabled = true): SessionLiveData {
  const active = enabled && !!key;
  const subscribe = useCallback(
    (cb: () => void) => (active ? subscribeSessionLive(key, cb) : noopUnsub),
    [active, key],
  );
  const liveVersion = useSyncExternalStore(
    subscribe,
    () => (active ? getSessionLiveVersion(key) : -1),
  );
  if (!active) return EMPTY_SESSION_LIVE;
  const d = getSession(key);
  return {
    live: d.live,
    liveMeta: d.liveMeta,
    liveThinking: d.liveThinking,
    liveThinkingMeta: d.liveThinkingMeta,
    liveVersion,
  };
}

/** Subscribe only to session diff-bearing events / clears (avoids streaming text delta re-renders) */
export function useSessionDiffEvents(key: string, enabled: boolean): HubEvent[] {
  const active = enabled && !!key;
  const subscribe = useCallback(
    (cb: () => void) => (active ? subscribeSessionStructure(key, cb) : noopUnsub),
    [active, key],
  );
  useSyncExternalStore(
    subscribe,
    () => (active ? getSession(key).diffVersion : -1),
  );
  return active ? getSession(key).events : EMPTY_EVENTS;
}

function isLiveDeltaEvent(ev: HubEvent): boolean {
  return ev.kind === 'assistant_delta' || ev.kind === 'thinking_delta';
}

export function addEvents(
  key: string,
  evs: HubEvent[],
  opts?: { authoritative?: boolean; sinceSeq?: number; reset?: boolean; historical?: boolean },
): { gapDetected: boolean } {
  if (evs.length === 0) return { gapDetected: false };
  const deltaOnly = evs.every(isLiveDeltaEvent);
  const hadPendingLive = deltaOnly ? false : cancelLiveDeltaTimer(key);
  const d = getSession(key);
  const res = applyEventsToStream(d, evs, {
    ...opts,
    onClear: () => {
      cancelLiveDeltaTimer(key);
      dismissComposerReedit(key);
      deleteChatScrollState(key);
      deleteReviewPaneState(key);
      const parsed = parseSessionKey(key);
      if (parsed) deleteSessionDiskCache(parsed[0], parsed[1]);
    },
    onRewind: () => {
      cancelLiveDeltaTimer(key);
      deleteChatScrollState(key);
      deleteReviewPaneState(key);
      persistedFingerprints.delete(key);
      const parsed = parseSessionKey(key);
      if (parsed) deleteSessionDiskCache(parsed[0], parsed[1]);
    },
  });
  if (res.diffChanged) d.diffVersion++;
  clearResolvedCatchUpState(key, d);
  if (res.changed) {
    if (deltaOnly) {
      liveDeltaCoalescer.schedule(key);
    } else {
      bump(key);
    }
  } else if (hadPendingLive) {
    bumpLive(key);
  }
  return { gapDetected: res.gapDetected };
}

export function addSnapshotEvents(
  key: string,
  evs: HubEvent[],
  opts: {
    authoritative: boolean;
    sinceSeq: number;
    reset: boolean;
    clearHistoryBeforeApply?: boolean;
    live?: LiveStreamSnapshot;
    infoStatus?: string;
    infoLastSeq?: number;
  },
): { changed: boolean; gapDetected: boolean } {
  const hadPendingLive = cancelLiveDeltaTimer(key);
  const d = getSession(key);
  const res = applySnapshotToStream(d, evs, {
    ...opts,
    onClear: () => {
      cancelLiveDeltaTimer(key);
      dismissComposerReedit(key);
      deleteChatScrollState(key);
      deleteReviewPaneState(key);
      const parsed = parseSessionKey(key);
      if (parsed) deleteSessionDiskCache(parsed[0], parsed[1]);
    },
    onRewind: () => {
      cancelLiveDeltaTimer(key);
      deleteChatScrollState(key);
      deleteReviewPaneState(key);
      persistedFingerprints.delete(key);
      const parsed = parseSessionKey(key);
      if (parsed) deleteSessionDiskCache(parsed[0], parsed[1]);
    },
  });
  if (res.diffChanged) d.diffVersion++;
  clearResolvedCatchUpState(key, d);
  if (res.changed) {
    bump(key);
  } else if (hadPendingLive) {
    bumpLive(key);
  }
  return { changed: res.changed, gapDetected: res.gapDetected };
}

export function writeTerm(key: string, data: Uint8Array, reset: boolean) {
  const d = getSession(key);
  pushTermChunk(d, data, reset);
}

export function b64(s: string): Uint8Array {
  const bin = atob(s);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

/** How many recent events to fetch when opening a session (adjustable in system settings under "Chat appearance", remembered per device); paging back fetches this many each time */
export const TAIL_OPTIONS = [100, 200, 500, 1000];
export const DEFAULT_TAIL = 200;
export function historyTail(): number {
  const n = Number(lsGet('history-tail', DEFAULT_TAIL));
  return TAIL_OPTIONS.includes(n) ? n : DEFAULT_TAIL;
}
export function setHistoryTail(n: number) {
  lsSet('history-tail', n);
}

/** Fetch the lightweight index of all user messages for prompt outline navigation (silently degrades on older daemons) */
export async function loadUserMessages(hostId: string, sid: string, force = false): Promise<void> {
  const key = skey(hostId, sid);
  const d = getSession(key);
  if (d.userMessagesUnsupported && !force) return;
  if ((d.userMessagesLoaded || d.userMessagesLoading) && !force) return;
  if (d.loaded && !d.hasMore && !force) {
    const fromEvents: UserMessageSummary[] = [];
    for (const e of d.events) {
      if (e.kind === 'user_message' && e.seq > 0 && e.seq > d.clearSeq) {
        fromEvents.push({
          seq: e.seq,
          ts: e.ts,
          text: e.text,
          images: e.images?.length || 0,
          origin: e.origin,
        });
      }
    }
    d.userMessages = mergeUserMessages(d.userMessages, fromEvents, d.clearSeq);
    d.userMessagesLoaded = true;
    bump(key);
    return;
  }
  d.userMessagesLoading = true;
  bump(key);
  try {
    const r = await rpc<{ items?: UserMessageSummary[] }>(hostId, 'session.userMessages', { sessionId: sid });
    d.userMessages = mergeUserMessages(d.userMessages, r.items ?? [], d.clearSeq);
    d.userMessagesLoaded = true;
    d.userMessagesUnsupported = false;
    if (d.loaded) schedulePersistSessionCache(hostId, sid, false);
  } catch (e) {
    if (isUnknownMethod(e)) {
      d.userMessagesUnsupported = true;
    }
  } finally {
    d.userMessagesLoading = false;
    bump(key);
  }
}

export const olderGen = createSessionSyncFence();

/** Page back: fetch historyTail() events (or enough to reach targetSeq in one call) before the current earliest one */
export async function loadOlder(hostId: string, sid: string, targetSeq?: number) {
  const key = skey(hostId, sid);
  const d = getSession(key);
  if (!d.hasMore || d.loadingOlder) return;
  const myGen = olderGen.next(key);
  d.loadingOlder = true;
  bump(key);
  const clearBefore = d.clearSeq;
  const epochBefore = d.resetEpoch;
  let committed = false;
  try {
    const first = d.events.find((e) => e.seq > 0)?.seq;
    const limit =
      targetSeq != null && first != null && first > targetSeq
        ? Math.min(20000, Math.max(historyTail(), first - targetSeq + 80))
        : historyTail();
    const r = await rpc(hostId, 'session.history', { sessionId: sid, beforeSeq: first, limit });
    if (
      sessionData.get(key) !== d ||
      !olderGen.isCurrent(key, myGen) ||
      isStaleHistoryResponse(d, clearBefore, epochBefore)
    ) {
      return;
    }
    committed = true;
    d.hasMore = !!r.hasMore;
    addEvents(key, r.events, { historical: true });
  } finally {
    if (
      olderGen.isCurrent(key, myGen) &&
      sessionData.get(key) === d &&
      (committed || !isStaleHistoryResponse(d, clearBefore, epochBefore))
    ) {
      d.loadingOlder = false;
      bump(key);
    }
  }
}

export async function loadSession(hostId: string, sid: string, force = false) {
  const key = skey(hostId, sid);
  cancelInactiveCleanup(key);
  const d = getSession(key);
  touchSession(key, d);
  if (d.loading && !force) return;
  let replaceCachedWindow = false;
  if (d.loaded && !force) {
    const info = sessionInfo(hostId, sid);
    const delta = info && info.lastSeq > d.contiguousSeq ? info.lastSeq - d.contiguousSeq : 0;
    if (delta > historyTail()) {
      replaceCachedWindow = true;
    } else {
      const bo = staleBackoff.get(key);
      const behindInfo =
        !!info &&
        info.lastSeq > d.contiguousSeq &&
        !(bo && info.lastSeq <= bo.targetSeq && d.contiguousSeq <= bo.contiguousSeq);
      if (!d.subscribed || d.maxSeq > d.contiguousSeq || behindInfo) {
        await catchUp(hostId, sid, info?.lastSeq);
      } else if (d.syncError !== null) {
        d.syncError = null;
        bump(key);
      }
      return;
    }
  }
  if (!force && !d.loaded && isDiskCacheEligible(hostId, sid)) {
    await hydrateSessionFromCache(hostId, sid);
    if (sessionData.get(key) !== d) return;
    if (d.loading) return;
    if (d.loaded) {
      const info = sessionInfo(hostId, sid);
      const delta = info && info.lastSeq > d.contiguousSeq ? info.lastSeq - d.contiguousSeq : 0;
      if (delta <= historyTail()) {
        if (hostStatus(hostId).status === 'connected') {
          const bo = staleBackoff.get(key);
          const behindInfo =
            !!info &&
            info.lastSeq > d.contiguousSeq &&
            !(bo && info.lastSeq <= bo.targetSeq && d.contiguousSeq <= bo.contiguousSeq);
          if (!d.subscribed || d.maxSeq > d.contiguousSeq || behindInfo) {
            await catchUp(hostId, sid, info?.lastSeq);
          } else if (d.syncError !== null) {
            d.syncError = null;
            bump(key);
          }
        }
        return;
      }
      // Large gap since last cached snapshot: keep cached messages visible while fetching a fresh tail window.
      replaceCachedWindow = true;
    }
  }
  cancelCatchUpTimer(key);
  cancelLiveDeltaTimer(key);
  const myGen = syncGen.next(key);
  catching.delete(key);
  const needsSyncBeforeLoad = !d.loaded || !d.subscribed || replaceCachedWindow;
  d.loading = true;
  d.syncing = false;
  d.syncError = null;
  staleBackoff.delete(key);
  bump(key);
  const subOp = unsubQueue.beginSubscribe(hostId, sid);
  try {
    const pendingUnsub = inFlightUnsub.get(key);
    if (pendingUnsub) await pendingUnsub.catch(() => {});
    if (sessionData.get(key) !== d || !syncGen.isCurrent(key, myGen)) return;
    const clearBefore = d.clearSeq;
    // Unloaded sessions (and forced reloads) always fetch a fresh tail window from sinceSeq=0 so gaps never persist.
    const since = 0;
    // The first open only fetches the latest historyTail() events (200 by default), so long sessions (lots of tool output) open quickly even over SSH/relay; older ones are fetched when paging back
    const subT0 = Date.now();
    const r = await rpc(hostId, 'session.subscribe', { sessionId: sid, sinceSeq: since, tail: historyTail() });
    if (sessionData.get(key) !== d || !syncGen.isCurrent(key, myGen)) return;
    recordHostServerNow(hostId, r.serverNow, { t0: subT0, t1: Date.now(), isBulk: true });
    const clearedDuringLoad = d.clearSeq > clearBefore;
    const clearHistoryBeforeApply = (force || r.reset || !d.loaded || replaceCachedWindow) && !clearedDuringLoad;
    if (clearHistoryBeforeApply) {
      d.userMessages = [];
      d.userMessagesLoaded = false;
    }
    if ((force || replaceCachedWindow) && !clearedDuringLoad) {
      d.userMessagesUnsupported = false;
      d.clearSeq = 0;
    }
    d.hasMore = clearedDuringLoad ? false : !!r.hasMore;
    addSnapshotEvents(key, r.events ?? [], {
      authoritative: !clearedDuringLoad,
      sinceSeq: since,
      reset: true,
      clearHistoryBeforeApply,
      live: r.live as LiveStreamSnapshot | undefined,
      infoStatus: r.info?.status,
      infoLastSeq: r.info?.lastSeq,
    });
    if (r.terminal !== undefined) writeTerm(key, b64(r.terminal), true);
    if (r.info) upsertSnapshotInfo(hostId, r.info);
    d.loaded = true;
    d.subscribed = true;
    d.syncError = null;
    if (!d.hasMore) {
      d.userMessagesLoaded = true;
    } else {
      loadUserMessages(hostId, sid).catch(() => {});
    }
    // Debounce disk-cache persistence after initial load so first-frame rendering isn't competing with a large IPC write.
    schedulePersistSessionCache(hostId, sid, false);
  } catch (err) {
    if (!syncGen.isCurrent(key, myGen)) return;
    if (sessionData.get(key) === d) {
      d.pendingLiveDeltas = [];
      if (
        hostStatus(hostId).status === 'connected' &&
        (needsSyncBeforeLoad || !d.loaded || !d.subscribed)
      ) {
        d.syncError = errText(err);
      }
    }
    throw err;
  } finally {
    unsubQueue.finishSubscribe(hostId, sid, subOp);
    if (syncGen.isCurrent(key, myGen)) {
      d.loading = false;
      if (sessionData.get(key) === d) {
        bump(key);
        if (d.loaded && !d.syncError) {
          const curInfo = sessionInfo(hostId, sid);
          if (d.maxSeq > d.contiguousSeq) {
            void catchUp(hostId, sid, curInfo?.lastSeq);
          } else if (curInfo) {
            reconcileActiveStreamWithInfo(hostId, curInfo);
          }
        }
        if (!isSessionActive(key)) scheduleInactiveCleanup(key);
      }
    }
  }
}

function showSyncRetryToast(hostId: string, sid: string, message: string) {
  toast(message, 'error', {
    label: t('retry'),
    run: () => void retrySessionSync(hostId, sid, true),
  });
}

/** Clear any recorded sync failure and re-run `loadSession` (used by inline Retry buttons and mount/reconnect hooks). */
export async function retrySessionSync(hostId: string, sid: string, toastOnError = false): Promise<void> {
  const key = skey(hostId, sid);
  const d = getSession(key);
  if (d.syncError !== null) {
    d.syncError = null;
    bump(key);
  }
  try {
    await loadSession(hostId, sid);
    // `loadSession` may delegate to `catchUp()`, which swallows rejections into `d.syncError`; surface a retryable toast for non-ChatView callers.
    if (toastOnError && sessionData.get(key) === d && d.syncError) {
      showSyncRetryToast(hostId, sid, d.syncError);
    }
  } catch (err) {
    if (toastOnError) showSyncRetryToast(hostId, sid, errText(err));
  }
}

export const catching = new Map<string, Promise<void>>();
export const lastCatch = new Map<string, number>();
export const syncGen = createSessionSyncFence();

/**
 * Catch up an active opened session from the highest contiguous seq confirmed on the client. ClientHub also catches up on reconnect, but it counts from the seq it received itself:
 * when the WebView is paused while the phone is in the background, events reach Rust but not the UI, or a failed catch-up on reconnect makes it drop the subscription, leaving the session stuck on old content.
 * On failure, mark it unloaded so it reloads next time it's opened (or on the session page currently being viewed)
 */
export function catchUp(hostId: string, sid: string, expectedLastSeq?: number): Promise<void> {
  const key = skey(hostId, sid);
  const existing = catching.get(key);
  if (existing) return existing;
  const d = sessionData.get(key);
  if (!d || !d.loaded || d.loading) return Promise.resolve();
  cancelCatchUpTimer(key);
  cancelLiveDeltaTimer(key);
  const myGen = syncGen.next(key);
  const subOp = unsubQueue.beginSubscribe(hostId, sid);
  lastCatch.set(key, Date.now());
  d.syncing = true;
  d.syncError = null;
  bump(key);
  let p!: Promise<void>;
  p = (async () => {
    try {
      const pendingUnsub = inFlightUnsub.get(key);
      if (pendingUnsub) await pendingUnsub.catch(() => {});
      if (sessionData.get(key) !== d || !syncGen.isCurrent(key, myGen)) return;
      const since = d.contiguousSeq;
      const clearBefore = d.clearSeq;
      const wasSubscribed = d.subscribed;
      const subT0 = Date.now();
      const hintLastSeq = Math.max(expectedLastSeq ?? 0, sessionInfo(hostId, sid)?.lastSeq ?? 0);
      // Matches `ClientHub`'s `BULK_CATCHUP_MIN_DELTA`: gaps > 8 offload to `BulkLane::Session`,
      // so `serverNow` is sampled before bulk transfer finishes and must calibrate with `isBulk: true`.
      const isBulkCatchUp = since === 0 || (hintLastSeq > since && hintLastSeq - since > 8);
      const subParams: Record<string, unknown> = { sessionId: sid, sinceSeq: since, tail: historyTail() };
      if (since > 0 && hintLastSeq > since) {
        subParams.expectedLastSeq = hintLastSeq;
      }
      const r = await rpc(hostId, 'session.subscribe', subParams);
      if (sessionData.get(key) !== d || !syncGen.isCurrent(key, myGen)) return;
      recordHostServerNow(hostId, r.serverNow, { t0: subT0, t1: Date.now(), isBulk: isBulkCatchUp });
      const sameClear = d.clearSeq === clearBefore;
      const clearHistoryBeforeApply = !!r.reset && sameClear;
      if (clearHistoryBeforeApply) {
        d.hasMore = !!r.hasMore;
        d.userMessages = [];
        d.userMessagesLoaded = !d.hasMore;
      }
      const snap = addSnapshotEvents(key, r.events ?? [], {
        authoritative: sameClear,
        sinceSeq: since,
        reset: !!r.reset,
        clearHistoryBeforeApply,
        live: r.live as LiveStreamSnapshot | undefined,
        infoStatus: r.info?.status,
        infoLastSeq: r.info?.lastSeq,
      });
      if (clearHistoryBeforeApply) {
        if (!d.hasMore) {
          d.userMessagesLoaded = true;
        } else {
          loadUserMessages(hostId, sid).catch(() => {});
        }
      }
      if (r.terminal !== undefined) writeTerm(key, b64(r.terminal), true);
      if (r.info) upsertSnapshotInfo(hostId, r.info);
      d.subscribed = true;
      d.syncError = null;
      if (!wasSubscribed && !snap.changed) bump(key);
      // Only attribute backoff to the lastSeq targeted/returned by this RPC, never to a higher concurrent update.
      const targetSeq = Math.max(expectedLastSeq ?? 0, r.info?.lastSeq ?? 0);
      const nextBo = nextStaleBackoff(since, d.contiguousSeq, targetSeq);
      if (nextBo) staleBackoff.set(key, nextBo);
      else staleBackoff.delete(key);
      if (snap.changed || clearHistoryBeforeApply) {
        schedulePersistSessionCache(hostId, sid, false);
      }
    } catch (err) {
      if (!syncGen.isCurrent(key, myGen)) return;
      if (sessionData.get(key) === d) {
        d.pendingLiveDeltas = [];
        if (hostStatus(hostId).status === 'connected') {
          d.loaded = false;
          d.syncError = errText(err);
        } else {
          d.syncError = null;
        }
        d.subscribed = false;
        staleBackoff.delete(key);
      }
    } finally {
      unsubQueue.finishSubscribe(hostId, sid, subOp);
      if (catching.get(key) === p) catching.delete(key);
      if (syncGen.isCurrent(key, myGen) && sessionData.get(key) === d) {
        d.syncing = false;
        bump(key);
        if (!isSessionActive(key)) {
          scheduleInactiveCleanup(key);
        } else if (!d.syncError) {
          if (d.loaded && d.maxSeq > d.contiguousSeq && hostStatus(hostId).status === 'connected') {
            const gapPlan = planGapCatchUp({
              gapDetected: true,
              active: true,
              now: Date.now(),
              lastCatchAt: lastCatch.get(key) ?? 0,
            });
            if (gapPlan.action === 'now') {
              void catchUp(hostId, sid, sessionInfo(hostId, sid)?.lastSeq);
            } else if (gapPlan.action === 'delay') {
              scheduleCatchUpTimer(hostId, sid, gapPlan.delayMs, d.maxSeq, 'gap');
            }
          }
          const curInfo = sessionInfo(hostId, sid);
          if (curInfo) reconcileActiveStreamWithInfo(hostId, curInfo);
        }
      }
    }
  })();
  catching.set(key, p);
  return p;
}

export function catchUpHost(hostId: string) {
  const prefix = `${hostId}::`;
  for (const [key, d] of [...sessionData.entries()]) {
    if (!key.startsWith(prefix)) continue;
    const sid = key.slice(prefix.length);
    if (isSessionActive(key)) {
      if (d.syncError !== null) {
        d.syncError = null;
        bump(key);
      }
      if (d.loaded) {
        const info = sessionInfo(hostId, sid);
        const delta = info && info.lastSeq > d.contiguousSeq ? info.lastSeq - d.contiguousSeq : 0;
        if (delta > historyTail()) {
          loadSession(hostId, sid, true).catch(() => {});
        } else {
          void catchUp(hostId, sid, info?.lastSeq);
        }
      } else if (!d.loading) {
        loadSession(hostId, sid).catch(() => {});
      }
    } else {
      cancelInactiveCleanup(key);
      releaseInactiveStream(key, true);
    }
  }
  for (const sid of unsubQueue.pendingForHost(hostId)) {
    const key = skey(hostId, sid);
    if (isSessionActive(key)) unsubQueue.clearSession(hostId, sid);
    else unsubscribeRemote(hostId, sid);
  }
  pruneInactiveSessions();
}

// Catch up once when returning to the foreground (phone back from background, desktop restored from minimized)
if (typeof document !== 'undefined') {
  let hiddenAt = 0;
  const iosLifecycle = isMobile && !hasAndroidBg();
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'hidden') {
      if (iosLifecycle) {
        hiddenAt = Date.now();
        hubCall('client.setUiState', {
          foreground: false,
          activeHostId: '',
          activeSessionId: '',
          lang: getLang(),
        }).catch(() => {});
      }
      return;
    }
    if (document.visibilityState !== 'visible') return;
    if (iosLifecycle) {
      const suspendedSecs = hiddenAt ? Math.max(0, Math.floor((Date.now() - hiddenAt) / 1000)) : 0;
      hiddenAt = 0;
      hubCall('client.foregroundResume', { suspendedSecs }).catch(() => {});
    }
    // Returning to a foreground window while viewing a session whose turn finished in the background marks it seen
    if (state.view.kind === 'session') {
      const info = sessionInfo(state.view.hostId, state.view.sessionId);
      if (info?.turn?.endedAt && unseenTurn(state.view.hostId, info)) {
        markSeen([{ hostId: state.view.hostId, sessionId: info.id, endedAt: info.turn.endedAt }]);
      }
    }
    syncUiState();
    for (const h of state.hosts) if (h.status.status === 'connected') catchUpHost(h.config.id);
  });
  if (iosLifecycle && typeof window !== 'undefined') {
    const pushNet = () => {
      hubCall('client.networkChanged', { available: navigator.onLine, kind: 'other' }).catch(() => {});
    };
    window.addEventListener('online', pushNet);
    window.addEventListener('offline', pushNet);
  }
}

export async function loadClientSettings() {
  try {
    const r = await hubCall<{ settings: ClientSettings; detectedProxy: string | null; detectedProxyDetail?: ErrorDetail | null }>('client.getSettings');
    setState({
      client: {
        ...r.settings,
        notify: { ...DEFAULT_NOTIFY, ...(r.settings.notify ?? {}) },
        background: { ...DEFAULT_BACKGROUND, ...(r.settings.background ?? {}) },
        sessionCache: { ...DEFAULT_SESSION_CACHE, ...(r.settings.sessionCache ?? {}) },
      },
      detectedProxy: r.detectedProxy,
      detectedProxyDetail: r.detectedProxyDetail ?? null,
    });
    syncUiState();
  } catch {
    /* older client core doesn't have this command */
  }
}

/** Only change the given parts; returns the full settings after saving */
export async function saveClientSettings(patch: Partial<ClientSettings>) {
  if (patch.sessionCache) {
    resetDiskCacheTracking();
  }
  const send = () =>
    hubCall<{ settings: ClientSettings; detectedProxy: string | null; detectedProxyDetail?: ErrorDetail | null }>(
      'client.setSettings',
      { settings: patch },
    );
  const r = patch.sessionCache ? await cacheOps.enqueueClear(send) : await send();
  const background = { ...DEFAULT_BACKGROUND, ...(r.settings.background ?? {}) };
  const sessionCache = { ...DEFAULT_SESSION_CACHE, ...(r.settings.sessionCache ?? {}) };
  setState({
    client: {
      ...r.settings,
      notify: { ...DEFAULT_NOTIFY, ...(r.settings.notify ?? {}) },
      background,
      sessionCache,
    },
    detectedProxy: r.detectedProxy,
    detectedProxyDetail: r.detectedProxyDetail ?? null,
  });
  if (patch.background) {
    getAndroidBridge()?.syncBackgroundPrefs?.(
      background.enabled,
      background.backToBackground,
      background.excludeFromRecents,
    );
  }
  return r.settings;
}

export function registerVisibleChildSession(hostId: string, childSessionId: string): () => void {
  const k = skey(hostId, childSessionId);
  cancelInactiveCleanup(k);
  visibleChildSessions.set(k, (visibleChildSessions.get(k) ?? 0) + 1);
  const info = sessionInfo(hostId, childSessionId);
  if (info?.turn?.endedAt) {
    markSeen([{ hostId, sessionId: childSessionId, endedAt: info.turn.endedAt }]);
  }
  return () => {
    const n = (visibleChildSessions.get(k) ?? 0) - 1;
    if (n > 0) visibleChildSessions.set(k, n);
    else {
      visibleChildSessions.delete(k);
      scheduleInactiveCleanup(k);
    }
  };
}
