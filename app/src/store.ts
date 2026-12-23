import { lsGet, lsSet } from './util';
import { createPendingDeleteTracker } from './botCleanup';
import {
  clearChatScrollStateForHost,
  clearReviewPaneStateForHost,
  deleteChatScrollState,
  deleteReviewPaneState,
  requestChatScrollToBottom,
} from './chatScrollState';
import { clearComposerState, dismissComposerReedit } from './composerState';
import { focusDesktopWindow } from './composerFocus';
import { clearDirtyDraftsForHost } from './draftCache';
import { clearHostImageCaches, clearSessionImageCache } from './imageCache';
import {
  applyEventsToStream,
  applySnapshotToStream,
  buildSessionCacheSnapshot,
  createSessionCacheCoordinator,
  createSessionStream,
  createSessionSyncFence,
  createUnsubscribeQueue,
  hydrateStreamFromCache,
  invalidateStaleLivePlaceholder,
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
  type SessionStreamState,
  type StaleBackoffEntry,
} from './sessionStream';
// Global state: hosts, session list and the current view live in one small store;
// each session's event stream is stored separately (large, changes often) and subscribers are notified per session.

import { useSyncExternalStore } from 'react';
import { getLang, getT, onLangChange, trErr } from './i18n';
import { fmtAt } from './limit';
import { isUnknownMethod, RPC_ERR, rpcErrorCode, rpcErrorDetail, rpcErrorKey, type ErrorDetail } from './rpcError';
import {
  EMPTY_SIDEBAR_ORDER,
  createSidebarOrderSync,
  isSidebarOrderEmpty,
  normalizeSidebarOrder,
  type LocalFlatOrderRecord,
} from './sidebarOrder';
import { hubCall, onHubEvent, rpc, isTauri } from './transport';
import { forgetHost, forgetSessions, markSeen, pruneHostSessions, recordChange, seedSideChatBaseline, unseenTurn } from './overview';
import { dropHostBots, findBot, findTask, notifyBotsTransportReconnected, refreshBots } from './bots';
import { isDocumentForeground } from './botAttention';
import { createBotNotifyDeduper, isChatBackedBotEvent, isViewingInteractionTarget } from './botNotify';
import {
  dropRemoteDesktopHost,
  isOwnDesktopClient,
  onNotesActivity,
  onNotesChanged,
  onNotesRemoteHostDisconnected,
  refreshNotesBootstrap,
  refreshRemoteDesktopHost,
  registerNotesHostAgentsLookup,
  remoteDesktopKey,
} from './notes';
import { recordSessionVisit, resolveAfterSessionRemoval, type SessionRef } from './sessionNav';
import {
  agentCaps,
  findAgentInfo,
  isHostSession,
  isSideChatSession,
  localizeHostEntries,
  suppressesCompletionNotice,
  type AccountLoginUpdate,
  type AcpAgentInfo,
  type AgentCapabilities,
  type AgentId,
  type AgentInfo,
  type BackgroundPrefs,
  type ClientSettings,
  type HostConfig,
  type HostStatus,
  type HubEvent,
  type LiveStreamSnapshot,
  type NotifyPrefs,
  type SessionCachePrefs,
  type SessionCacheStats,
  type SessionInfo,
  type SessionSchedule,
  type SidebarOrder,
  type SidebarOrderSetParams,
  type Snippet,
  type ToolInfo,
  type ToolJob,
  type ToolKind,
  type UserMessageSummary,
} from './types';
import { getAndroidBridge, hasAndroidBg } from './androidBridge';

const t = getT('store');
const isMobile = isTauri && typeof navigator !== 'undefined' && /Android|iPhone|iPad/i.test(navigator.userAgent);

export type SettingsSection =
  | 'appearance'
  | 'notify'
  | 'about'
  | 'connect'
  | 'tools'
  | 'sessions'
  | 'ai'
  | 'snippets';

export type View =
  | { kind: 'home' }
  | { kind: 'hosts'; editId?: string }
  /** seq: scroll to this message after opening (jumped here from session/global search); jumpNonce distinguishes repeated jumps to the same seq */
  | { kind: 'session'; hostId: string; sessionId: string; seq?: number; jumpNonce?: number }
  | { kind: 'search'; q?: string }
  /** cwd: only history sessions under this directory (including subdirectories) */
  | { kind: 'history'; hostId: string; cwd?: string }
  | { kind: 'files'; hostId: string; path?: string }
  | { kind: 'stats'; hostId: string }
  | { kind: 'ports'; hostId: string }
  | { kind: 'memory'; hostId: string; cwd?: string }
  | { kind: 'settings'; hostId?: string; section?: SettingsSection; addKind?: 'ssh' | 'relay' }
  | { kind: 'prefs' }
  /** Transient chat shell shown immediately (0ms) while a newly clicked Bot finishes creating */
  | { kind: 'botCreating'; hostId: string; name: string; tool: AgentId; avatar?: string }
  /** A Bot's details. src: hostId (defaults to 'local') */
  | { kind: 'bot'; botId: string; src?: string }
  /** Bot connectors and YCP gateway management */
  | { kind: 'connectors'; src?: string }
  /** Every event a Bot received */
  | { kind: 'botEvents'; botId: string; src?: string }
  /** Unified Notes & Requirements workspace */
  | { kind: 'notes'; vaultId?: string; path?: string; src?: string; anchor?: string }
  /** New session page (`NewSession.tsx`) */
  | ({ kind: 'new' } & NewSessionParams);

/** What the new session page opens with */
export interface NewSessionParams {
  hostId?: string;
  cwd?: string;
  tool?: string;
  acpAgentId?: string;
  resumeId?: string;
  title?: string;
  /** Continue with another tool: the original session's tool (the new session can't pick it), the prefilled first
   *  message, the original session (`session.create` handoffFrom), its permission mode (kept if the new tool has it,
   *  else default, never raised) and tools to avoid as the default pick (sessions of theirs wait for a limit reset) */
  handoff?: { from: ToolKind; fromAcpAgentId?: string | null; prompt: string; fromId?: string; perm?: string | null; avoid?: ToolKind[] };
  /** Dispatched note context from the Notes workspace */
  noteRef?: {
    vaultId: string;
    path: string;
    title: string;
    body: string;
    planMode?: boolean;
    src?: string;
    role?: string;
  };
}

export interface HostEntry {
  config: HostConfig;
  status: HostStatus;
}

export interface Toast {
  id: number;
  text: string;
  kind: 'info' | 'error' | 'loading';
  action?: { label: string; run: () => void };
}

export interface Upgrade {
  /** waiting: waiting for the turn to end; uploading / restarting: upgrading, UI temporarily unusable */
  phase: 'waiting' | 'uploading' | 'restarting' | 'done' | 'error';
  message: string;
  detail?: ErrorDetail | null;
  progress?: number | null;
  /** Collapsed from UpgradeOverlay into the title-bar status pill */
  background?: boolean;
}

export interface State {
  hosts: HostEntry[];
  hostsLoaded: boolean;
  localSupported: boolean;
  sessions: Record<string, SessionInfo[]>;
  /** Host-wide custom sidebar ordering synced from daemon (`daemon_meta`) or legacy localStorage fallback */
  sidebarOrder: Record<string, SidebarOrder>;
  view: View;
  deploy: Record<string, string[]>;
  /** yi-agentd upgrade progress, per host */
  upgrades: Record<string, Upgrade>;
  /** Tool upgrade jobs (`tools.updating`), per host and tool */
  toolJobs: Record<string, Record<string, ToolJob>>;
  toasts: Toast[];
  transport: 'open' | 'closed' | 'connecting';
  sidebarOpen: boolean;
  /** This device's settings (proxy, notifications), stored in the client data directory */
  client: ClientSettings | null;
  detectedProxy: string | null;
  detectedProxyDetail: ErrorDetail | null;
  /** Ctrl+K command palette */
  palette: boolean;
  /** Quick modal to continue or batch-import external CLI sessions */
  cliImportModal: { hostId: string; cwd?: string } | null;
  /** Desktop: sidebar collapsed */
  sidebarHidden: boolean;
  /** Whether back / forward are possible (title bar buttons) */
  canBack: boolean;
  canForward: boolean;
}

let state: State = {
  hosts: [],
  hostsLoaded: false,
  localSupported: true,
  sessions: {},
  sidebarOrder: {},
  view: { kind: 'new' },
  deploy: {},
  upgrades: {},
  toolJobs: {},
  toasts: [],
  transport: 'connecting',
  sidebarOpen: false,
  client: null,
  detectedProxy: null,
  detectedProxyDetail: null,
  palette: false,
  cliImportModal: null,
  sidebarHidden: (() => {
    try {
      return localStorage.getItem('yi-console-sidebar-hidden') === '1';
    } catch {
      return false;
    }
  })(),
  canBack: false,
  canForward: false,
};

const subs = new Set<() => void>();

export function getState() {
  return state;
}

export function setState(patch: Partial<State> | ((s: State) => Partial<State>)) {
  const p = typeof patch === 'function' ? patch(state) : patch;
  const next = p.hosts ? { ...p, hosts: localizeHostEntries(p.hosts) } : p;
  state = { ...state, ...next };
  for (const f of subs) f();
}

if (typeof window !== 'undefined') {
  onLangChange(() => {
    const next = localizeHostEntries(state.hosts);
    if (next !== state.hosts) setState({ hosts: next });
  });
}

export function useStore<T>(sel: (s: State) => T): T {
  return useSyncExternalStore(
    (cb) => {
      subs.add(cb);
      return () => subs.delete(cb);
    },
    () => sel(state),
  );
}

// ---------- Session event streams ----------

export type SessionData = SessionStreamState;

const sessionData = new Map<string, SessionData>();
const sessionSubs = new Map<string, Set<() => void>>();
const inactiveTimers = new Map<string, ReturnType<typeof setTimeout>>();
const inFlightUnsub = new Map<string, Promise<void>>();
const catchUpTimers = new Map<
  string,
  { timer: ReturnType<typeof setTimeout>; fireAt: number; targetSeq: number; kind: 'stale' | 'gap' }
>();
const staleBackoff = new Map<string, StaleBackoffEntry>();
const persistTimers = new Map<string, ReturnType<typeof setTimeout>>();
const persistedFingerprints = new Map<string, string>();
const inFlightHydrate = new Map<string, Promise<boolean>>();
/** Calibrated `serverNow - localNow` samples per host from `session.subscribe` / `session.backlog`. */
const hostClockSamples = new Map<string, HostClockSample>();
const cacheOps = createSessionCacheCoordinator();
const unsubQueue = createUnsubscribeQueue(5_000);

function recordHostServerNow(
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

export const skey = (hostId: string, sid: string) => `${hostId}::${sid}`;

function parseSessionKey(key: string): [string, string] | null {
  const i = key.indexOf('::');
  if (i <= 0 || i + 2 >= key.length) return null;
  return [key.slice(0, i), key.slice(i + 2)];
}

function touchSession(key: string, d: SessionData) {
  sessionData.delete(key);
  sessionData.set(key, d);
}

function cancelInactiveCleanup(key: string) {
  const t = inactiveTimers.get(key);
  if (t !== undefined) {
    clearTimeout(t);
    inactiveTimers.delete(key);
  }
}

function cancelCatchUpTimer(key: string) {
  const entry = catchUpTimers.get(key);
  if (entry !== undefined) {
    clearTimeout(entry.timer);
    catchUpTimers.delete(key);
  }
}

function scheduleCatchUpTimer(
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

function reconcileActiveStreamWithInfo(hostId: string, info: SessionInfo) {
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

function upsertSnapshotInfo(hostId: string, info: SessionInfo) {
  const cur = sessionInfo(hostId, info.id);
  if (!shouldApplySessionInfoSnapshot(cur?.lastSeq, info.lastSeq)) return;
  upsertSession(hostId, info);
}

function isSessionActive(key: string): boolean {
  if ((sessionSubs.get(key)?.size ?? 0) > 0) return true;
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

function unsubscribeRemote(hostId: string, sid: string) {
  const key = skey(hostId, sid);
  if (isSessionActive(key)) {
    unsubQueue.clearSession(hostId, sid);
    return;
  }
  const connected = hostStatus(hostId).status === 'connected';
  const req = unsubQueue.requestUnsubscribe(hostId, sid, connected);
  if (req.send) dispatchUnsubscribe(hostId, sid, req.op);
}

function maybeUnsubscribeOrphan(hostId: string, sid: string) {
  const key = skey(hostId, sid);
  if (isSessionActive(key)) return;
  const connected = hostStatus(hostId).status === 'connected';
  const req = unsubQueue.requestOrphanUnsubscribe(hostId, sid, connected);
  if (req.send) dispatchUnsubscribe(hostId, sid, req.op);
}

function releaseInactiveStream(key: string, sendUnsubscribe: boolean, forceRemoteUnsub = false, evicting = false) {
  cancelCatchUpTimer(key);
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
  if (changed) d.version++;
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
    releaseInactiveStream(key, true, false, true);
    sessionData.delete(key);
    lastCatch.delete(key);
    catching.delete(key);
    syncGen.delete(key);
    staleBackoff.delete(key);
    persistedFingerprints.delete(key);
    inFlightHydrate.delete(key);
  }
}

function scheduleInactiveCleanup(key: string) {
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

function cancelPersistTimer(key: string) {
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

function persistSessionCacheNow(hostId: string, sid: string) {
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

function schedulePersistSessionCache(hostId: string, sid: string, immediate = false) {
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

function deleteSessionDiskCache(hostId: string, sid?: string) {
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

function bump(key: string) {
  const d = getSession(key);
  d.version++;
  for (const f of sessionSubs.get(key) ?? []) f();
}

const EMPTY_SESSION_DATA: SessionData = createSessionStream();
const EMPTY_EVENTS: HubEvent[] = [];

export function useSessionData(key: string, enabled = true): SessionData {
  const active = enabled && !!key;
  useSyncExternalStore(
    (cb) => {
      if (!active) return () => {};
      cancelInactiveCleanup(key);
      const d = getSession(key);
      touchSession(key, d);
      let s = sessionSubs.get(key);
      if (!s) sessionSubs.set(key, (s = new Set()));
      s.add(cb);
      return () => {
        s!.delete(cb);
        if (s!.size === 0) {
          sessionSubs.delete(key);
          scheduleInactiveCleanup(key);
        }
      };
    },
    () => (active ? getSession(key).version : -1),
  );
  return active ? getSession(key) : EMPTY_SESSION_DATA;
}

/** Subscribe only to session diff-bearing events / clears (avoids streaming text delta re-renders) */
export function useSessionDiffEvents(key: string, enabled: boolean): HubEvent[] {
  useSyncExternalStore(
    (cb) => {
      if (!enabled || !key) return () => {};
      cancelInactiveCleanup(key);
      const d = getSession(key);
      touchSession(key, d);
      let s = sessionSubs.get(key);
      if (!s) sessionSubs.set(key, (s = new Set()));
      s.add(cb);
      return () => {
        s!.delete(cb);
        if (s!.size === 0) {
          sessionSubs.delete(key);
          scheduleInactiveCleanup(key);
        }
      };
    },
    () => (enabled && key ? getSession(key).diffVersion : -1),
  );
  return enabled && key ? getSession(key).events : EMPTY_EVENTS;
}

function addEvents(
  key: string,
  evs: HubEvent[],
  opts?: { authoritative?: boolean; sinceSeq?: number; reset?: boolean; historical?: boolean },
): { gapDetected: boolean } {
  const d = getSession(key);
  const res = applyEventsToStream(d, evs, {
    ...opts,
    onClear: () => {
      dismissComposerReedit(key);
      deleteChatScrollState(key);
      deleteReviewPaneState(key);
      const parsed = parseSessionKey(key);
      if (parsed) deleteSessionDiskCache(parsed[0], parsed[1]);
    },
    onRewind: () => {
      deleteChatScrollState(key);
      deleteReviewPaneState(key);
      persistedFingerprints.delete(key);
      const parsed = parseSessionKey(key);
      if (parsed) deleteSessionDiskCache(parsed[0], parsed[1]);
    },
  });
  if (res.diffChanged) d.diffVersion++;
  clearResolvedCatchUpState(key, d);
  if (res.changed) bump(key);
  return { gapDetected: res.gapDetected };
}

function addSnapshotEvents(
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
  const d = getSession(key);
  const res = applySnapshotToStream(d, evs, {
    ...opts,
    onClear: () => {
      dismissComposerReedit(key);
      deleteChatScrollState(key);
      deleteReviewPaneState(key);
      const parsed = parseSessionKey(key);
      if (parsed) deleteSessionDiskCache(parsed[0], parsed[1]);
    },
    onRewind: () => {
      deleteChatScrollState(key);
      deleteReviewPaneState(key);
      persistedFingerprints.delete(key);
      const parsed = parseSessionKey(key);
      if (parsed) deleteSessionDiskCache(parsed[0], parsed[1]);
    },
  });
  if (res.diffChanged) d.diffVersion++;
  clearResolvedCatchUpState(key, d);
  if (res.changed) bump(key);
  return { changed: res.changed, gapDetected: res.gapDetected };
}

function writeTerm(key: string, data: Uint8Array, reset: boolean) {
  const d = getSession(key);
  pushTermChunk(d, data, reset);
}

function b64(s: string): Uint8Array {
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

/** Page back: fetch historyTail() events (or enough to reach targetSeq in one call) before the current earliest one */
export async function loadOlder(hostId: string, sid: string, targetSeq?: number) {
  const key = skey(hostId, sid);
  const d = getSession(key);
  if (!d.hasMore || d.loadingOlder) return;
  d.loadingOlder = true;
  bump(key);
  const clearBefore = d.clearSeq;
  const epochBefore = d.resetEpoch;
  try {
    const first = d.events.find((e) => e.seq > 0)?.seq;
    const limit =
      targetSeq != null && first != null && first > targetSeq
        ? Math.min(20000, Math.max(historyTail(), first - targetSeq + 80))
        : historyTail();
    const r = await rpc(hostId, 'session.history', { sessionId: sid, beforeSeq: first, limit });
    if (sessionData.get(key) !== d || isStaleHistoryResponse(d, clearBefore, epochBefore)) return;
    d.hasMore = !!r.hasMore;
    addEvents(key, r.events, { historical: true });
  } finally {
    d.loadingOlder = false;
    if (sessionData.get(key) === d) bump(key);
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
    if (delta > cacheWindowSize()) {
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
      if (delta <= cacheWindowSize()) {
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

const catching = new Map<string, Promise<void>>();
const lastCatch = new Map<string, number>();
const syncGen = createSessionSyncFence();

/**
 * Catch up an active opened session from the highest contiguous seq confirmed on the client. ClientHub also catches up on reconnect, but it counts from the seq it received itself:
 * when the WebView is paused while the phone is in the background, events reach Rust but not the UI, or a failed catch-up on reconnect makes it drop the subscription, leaving the session stuck on old content.
 * On failure, mark it unloaded so it reloads next time it's opened (or on the session page currently being viewed)
 */
function catchUp(hostId: string, sid: string, expectedLastSeq?: number): Promise<void> {
  const key = skey(hostId, sid);
  const existing = catching.get(key);
  if (existing) return existing;
  const d = sessionData.get(key);
  if (!d || !d.loaded || d.loading) return Promise.resolve();
  cancelCatchUpTimer(key);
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
      const r = await rpc(hostId, 'session.subscribe', { sessionId: sid, sinceSeq: since, tail: historyTail() });
      if (sessionData.get(key) !== d || !syncGen.isCurrent(key, myGen)) return;
      recordHostServerNow(hostId, r.serverNow, { t0: subT0, t1: Date.now(), isBulk: since === 0 });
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

function catchUpHost(hostId: string) {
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
        if (delta > cacheWindowSize()) {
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

// ---------- Hosts and session list ----------

const sessionEvictListeners = new Set<(hostId: string, sid: string) => void>();
const hostEvictListeners = new Set<(hostId: string) => void>();
const sessionUpdatedListeners = new Set<(hostId: string, info: SessionInfo) => void>();
const hostSessionsSyncedListeners = new Set<(hostId: string, sessions: readonly SessionInfo[]) => void>();

export function onSessionEvicted(fn: (hostId: string, sid: string) => void): () => void {
  sessionEvictListeners.add(fn);
  return () => {
    sessionEvictListeners.delete(fn);
  };
}

export function onHostEvicted(fn: (hostId: string) => void): () => void {
  hostEvictListeners.add(fn);
  return () => {
    hostEvictListeners.delete(fn);
  };
}

export function onSessionUpdated(fn: (hostId: string, info: SessionInfo) => void): () => void {
  sessionUpdatedListeners.add(fn);
  return () => {
    sessionUpdatedListeners.delete(fn);
  };
}

export function onHostSessionsSynced(fn: (hostId: string, sessions: readonly SessionInfo[]) => void): () => void {
  hostSessionsSyncedListeners.add(fn);
  return () => {
    hostSessionsSyncedListeners.delete(fn);
  };
}

function evictSession(hostId: string, sid: string) {
  const key = skey(hostId, sid);
  cancelInactiveCleanup(key);
  cancelCatchUpTimer(key);
  cancelPersistTimer(key);
  unsubQueue.clearSession(hostId, sid);
  clearComposerState(key);
  deleteChatScrollState(key);
  deleteReviewPaneState(key);
  clearSessionImageCache(hostId, sid);
  for (const fn of sessionEvictListeners) fn(hostId, sid);
  sessionData.delete(key);
  sessionSubs.delete(key);
  lastCatch.delete(key);
  catching.delete(key);
  syncGen.delete(key);
  staleBackoff.delete(key);
  inFlightUnsub.delete(key);
  persistedFingerprints.delete(key);
  inFlightHydrate.delete(key);
  pendingFiles.delete(key);
}

function evictHost(hostId: string) {
  hostClockSamples.delete(hostId);
  for (const fn of hostEvictListeners) fn(hostId);
  const prefix = `${hostId}::`;
  for (const key of [...sessionData.keys()]) {
    if (key.startsWith(prefix)) evictSession(hostId, key.slice(prefix.length));
  }
  for (const key of [...inactiveTimers.keys()]) {
    if (key.startsWith(prefix)) cancelInactiveCleanup(key);
  }
  for (const key of [...catchUpTimers.keys()]) {
    if (key.startsWith(prefix)) cancelCatchUpTimer(key);
  }
  for (const key of [...persistTimers.keys()]) {
    if (key.startsWith(prefix)) cancelPersistTimer(key);
  }
  for (const key of [...sessionSubs.keys()]) {
    if (key.startsWith(prefix)) sessionSubs.delete(key);
  }
  for (const key of [...lastCatch.keys()]) {
    if (key.startsWith(prefix)) lastCatch.delete(key);
  }
  for (const key of [...catching.keys()]) {
    if (key.startsWith(prefix)) catching.delete(key);
  }
  syncGen.deleteHost(hostId);
  for (const key of [...staleBackoff.keys()]) {
    if (key.startsWith(prefix)) staleBackoff.delete(key);
  }
  for (const key of [...inFlightUnsub.keys()]) {
    if (key.startsWith(prefix)) inFlightUnsub.delete(key);
  }
  for (const key of [...persistedFingerprints.keys()]) {
    if (key.startsWith(prefix)) persistedFingerprints.delete(key);
  }
  for (const key of [...inFlightHydrate.keys()]) {
    if (key.startsWith(prefix)) inFlightHydrate.delete(key);
  }
  for (const key of [...pendingFiles.keys()]) {
    if (key.startsWith(prefix)) pendingFiles.delete(key);
  }
  deleteSessionDiskCache(hostId);
  unsubQueue.clearHost(hostId);
  clearDirtyDraftsForHost(hostId);
  clearChatScrollStateForHost(hostId);
  clearReviewPaneStateForHost(hostId);
  clearHostImageCaches(hostId);
  snippetCache.delete(hostId);
  dropHostBots(hostId);
  botNotifyDeduper.clearHost(hostId);
  upgradeHostSeq.delete(hostId);
  setState((s) => {
    const sessions = { ...s.sessions };
    const deploy = { ...s.deploy };
    const upgrades = { ...s.upgrades };
    const toolJobs = { ...s.toolJobs };
    delete sessions[hostId];
    delete deploy[hostId];
    delete upgrades[hostId];
    delete toolJobs[hostId];
    return { sessions, deploy, upgrades, toolJobs };
  });
  applySessionRemoval((r) => r.hostId === hostId);
  markHostSessionsDisconnected(hostId);
  sidebarOrderSync.onDisconnect(hostId);
  forgetHost(hostId);
}

export async function refreshHosts() {
  const prevIds = state.hosts.map((h) => h.config.id);
  const r = await hubCall<{
    hosts: HostEntry[];
    localSupported: boolean;
    upgrades?: Record<string, { phase: Upgrade['phase']; message: string; detail?: ErrorDetail | null; progress?: number | null; seq?: number }>;
    upgradeSeq?: number;
  }>('hosts.list');
  const hosts = localizeHostEntries(
    r.hosts.map((h) => ({ ...h, status: normalizeHostStatus(h.status ?? { status: 'disconnected' as const }) })),
  );
  const nextIds = new Set(hosts.map((h) => h.config.id));
  for (const id of prevIds) {
    if (!nextIds.has(id)) evictHost(id);
  }
  const snapSeq = typeof r.upgradeSeq === 'number' ? r.upgradeSeq : undefined;
  setState((s) => {
    const patch: Partial<State> = { hosts, hostsLoaded: true, localSupported: r.localSupported };
    if (r.upgrades && typeof r.upgrades === 'object') {
      const upgrades: Record<string, Upgrade> = {};
      for (const [id, cur] of Object.entries(s.upgrades)) {
        if (!nextIds.has(id)) continue;
        const curHostSeq = upgradeHostSeq.get(id) ?? 0;
        if (cur.phase === 'error' || (snapSeq !== undefined && curHostSeq > snapSeq)) {
          upgrades[id] = cur;
        }
      }
      for (const [id, active] of Object.entries(r.upgrades)) {
        if (!nextIds.has(id)) continue;
        const prev = s.upgrades[id];
        if (typeof active.seq === 'number') {
          const curHostSeq = upgradeHostSeq.get(id) ?? 0;
          if (active.seq < curHostSeq) continue;
          if (active.seq === curHostSeq && !prev) continue;
          upgradeHostSeq.set(id, active.seq);
        }
        const background =
          active.phase === 'waiting'
            ? false
            : prev && prev.phase !== 'waiting'
              ? Boolean(prev.background)
              : false;
        upgrades[id] = {
          phase: active.phase,
          message: active.message,
          detail: active.detail ?? null,
          progress: active.progress,
          background,
        };
      }
      patch.upgrades = upgrades;
    }
    return patch;
  });
  for (const h of hosts) if (h.status.status === 'connected') {
    refreshSessions(h.config.id);
    refreshSidebarOrder(h.config.id);
    reportLang(h.config.id);
    refreshBots(h.config.id);
    void refreshRemoteDesktopHost(h.config.id).then(() => {
      void refreshNotesBootstrap();
    });
  }
  return hosts;
}

/** Tell yi-agentd the UI language, so the "continue" it sends by itself after a usage limit matches it. Older daemons lack the method */
function reportLang(hostId: string) {
  rpc(hostId, 'settings.uiLang', { lang: getLang() }).catch(() => {});
}

// ---------- Host-wide custom sidebar order (daemon-synced with legacy localStorage fallback) ----------

function sidebarOrderLocalKey(hostId: string): string {
  return `sidebar-order-${hostId}`;
}

function sidebarOrderLocalFlatKey(hostId: string): string {
  return `sidebar-order-flat-${hostId}`;
}

function readLocalSidebarOrder(hostId: string): SidebarOrder | null {
  const raw = lsGet<Partial<SidebarOrder> | null>(sidebarOrderLocalKey(hostId), null);
  if (!raw || typeof raw !== 'object') return null;
  const norm = normalizeSidebarOrder(raw);
  return isSidebarOrderEmpty(norm) ? null : norm;
}

function clearLocalSidebarOrder(hostId: string) {
  try {
    localStorage.removeItem(sidebarOrderLocalKey(hostId));
  } catch {
    /* ignore storage errors */
  }
}

function readLocalSidebarFlatOrder(hostId: string): LocalFlatOrderRecord | null {
  const raw = lsGet<unknown>(sidebarOrderLocalFlatKey(hostId), null);
  if (Array.isArray(raw)) {
    const ids = normalizeSidebarOrder({ flat: raw as string[] }).flat;
    return ids.length > 0 ? { ids } : null;
  }
  if (raw && typeof raw === 'object' && Array.isArray((raw as { ids?: unknown }).ids)) {
    const ids = normalizeSidebarOrder({ flat: (raw as { ids: string[] }).ids }).flat;
    if (ids.length === 0) return null;
    const rawRev = (raw as { baseRev?: unknown }).baseRev;
    const baseRev =
      typeof rawRev === 'number' && Number.isFinite(rawRev) && rawRev >= 0 ? Math.floor(rawRev) : undefined;
    return baseRev !== undefined ? { ids, baseRev } : { ids };
  }
  return null;
}

function clearLocalSidebarFlatOrder(hostId: string) {
  try {
    localStorage.removeItem(sidebarOrderLocalFlatKey(hostId));
  } catch {
    /* ignore storage errors */
  }
}

const sidebarOrderSync = createSidebarOrderSync({
  rpcGet: (hostId) => rpc<SidebarOrder>(hostId, 'sidebar.order.get'),
  rpcSet: (hostId, params) => rpc<SidebarOrder>(hostId, 'sidebar.order.set', { ...params }),
  getUiOrder: (hostId) => state.sidebarOrder[hostId] ?? EMPTY_SIDEBAR_ORDER,
  setUiOrder: (hostId, order) => {
    setState((s) => ({
      sidebarOrder: { ...s.sidebarOrder, [hostId]: order },
    }));
  },
  readLocal: readLocalSidebarOrder,
  writeLocal: (hostId, order) => lsSet(sidebarOrderLocalKey(hostId), order),
  clearLocal: clearLocalSidebarOrder,
  readLocalFlat: readLocalSidebarFlatOrder,
  writeLocalFlat: (hostId, record) => lsSet(sidebarOrderLocalFlatKey(hostId), record),
  clearLocalFlat: clearLocalSidebarFlatOrder,
  isUnknownMethod,
  isConflict: (err) =>
    rpcErrorCode(err) === RPC_ERR.CONFLICT || rpcErrorKey(err) === 'sidebar.orderConflict',
  onConflict: (err) => {
    toast(trErr(err instanceof Error ? err.message : String(err), rpcErrorDetail(err)), 'info');
  },
  onError: errorToast,
});

export function refreshSidebarOrder(hostId: string, forceApply = false): Promise<boolean> {
  return sidebarOrderSync.refresh(hostId, forceApply);
}

export function hasLoadedSidebarOrder(hostId: string): boolean {
  return sidebarOrderSync.hasLoaded(hostId);
}

// Tracks whether `session.list` has completed in the host's current connected cycle (prevents snapshotting partial/stale lists).
const loadedSessionsHosts = new Set<string>();
const sessionLoadGen = new Map<string, number>();

function markHostSessionsDisconnected(hostId: string) {
  loadedSessionsHosts.delete(hostId);
  sessionLoadGen.set(hostId, (sessionLoadGen.get(hostId) ?? 0) + 1);
}

export function hasLoadedSessions(hostId: string): boolean {
  return loadedSessionsHosts.has(hostId);
}

/** Update or reset one sidebar order scope with optimistic UI and serialized optimistic-lock writes.
 *  Resolves `true` only when the change genuinely persisted (daemon or legacy local fallback). */
export function updateSidebarOrder(
  hostId: string,
  params: Omit<SidebarOrderSetParams, 'expectedRev'>,
): Promise<boolean> {
  return sidebarOrderSync.update(hostId, params);
}

function isMainSessionVisible(hostId: string, sessionId: string): boolean {
  const v = state.view;
  const visible = typeof document === 'undefined' || document.visibilityState === 'visible';
  if (!visible) return false;
  return (v.kind === 'session' && v.hostId === hostId && v.sessionId === sessionId) || isChildSessionVisible(hostId, sessionId);
}

export async function refreshSessions(hostId: string) {
  const gen = sessionLoadGen.get(hostId) ?? 0;
  try {
    const list = await rpc<SessionInfo[]>(hostId, 'session.list');
    if ((sessionLoadGen.get(hostId) ?? 0) !== gen) return;
    pruneHostSessions(hostId, list);
    for (const fn of hostSessionsSyncedListeners) fn(hostId, list);
    seedSideChatBaseline(hostId, list);
    const before = new Map((state.sessions[hostId] ?? []).map((x) => [x.id, x]));
    const seenNow: { hostId: string; sessionId: string; endedAt: number }[] = [];
    for (const x of list) {
      recordChange(hostId, before.get(x.id), x, list);
      const embeddedSide = isSideChatSession(x) || (!!x.sideChat && !x.bot);
      const visible = embeddedSide ? isChildSessionVisible(hostId, x.id) : isMainSessionVisible(hostId, x.id);
      if (visible && x.turn?.endedAt && unseenTurn(hostId, x)) {
        seenNow.push({ hostId, sessionId: x.id, endedAt: x.turn.endedAt });
      }
    }
    if (seenNow.length) markSeen(seenNow);
    setState((s) => ({ sessions: { ...s.sessions, [hostId]: list } }));
    loadedSessionsHosts.add(hostId);
    tryRestoreLastSession(hostId, list);
    for (const x of list) {
      const k = skey(hostId, x.id);
      const cached = sessionData.get(k);
      if (cached && invalidateStaleLivePlaceholder(cached, x)) {
        bump(k);
      }
      if (isSessionActive(k)) reconcileActiveStreamWithInfo(hostId, x);
    }
  } catch {
    /* host not connected */
  }
}

function upsertSession(hostId: string, info: SessionInfo) {
  const curList = state.sessions[hostId] ?? [];
  recordChange(hostId, curList.find((x) => x.id === info.id), info, curList);
  const embeddedSide = isSideChatSession(info) || (!!info.sideChat && !info.bot);
  const visible = embeddedSide ? isChildSessionVisible(hostId, info.id) : isMainSessionVisible(hostId, info.id);
  if (visible && info.turn?.endedAt && unseenTurn(hostId, info)) {
    markSeen([{ hostId, sessionId: info.id, endedAt: info.turn.endedAt }]);
  }
  setState((s) => {
    const list = [...(s.sessions[hostId] ?? [])];
    const i = list.findIndex((x) => x.id === info.id);
    if (i >= 0) list[i] = info;
    else list.unshift(info);
    list.sort((a, b) => b.updatedAt - a.updatedAt);
    return { sessions: { ...s.sessions, [hostId]: list } };
  });
}

export function hostStatus(hostId: string): HostStatus {
  return state.hosts.find((h) => h.config.id === hostId)?.status ?? {};
}

export function isLocalHostId(hostId: string): boolean {
  const host = state.hosts.find((h) => h.config.id === hostId);
  return host ? host.config.kind === 'local' : hostId === 'local';
}

/** Unified v2 detected AI agents on a host (`hello.agents`). */
export function hostAgents(hostId: string): AgentInfo[] {
  return hostStatus(hostId).hello?.agents ?? [];
}
registerNotesHostAgentsLookup(hostAgents);

/** Look up live `AgentInfo` for an agent id or session on `hostId`. */
export function agentInfoOf(
  hostId: string,
  idOrSession: string | Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'> | null | undefined,
): AgentInfo | undefined {
  return findAgentInfo(hostAgents(hostId), idOrSession);
}

/** Resolve live `AgentCapabilities` for an agent id or session on `hostId`, with offline fallback. */
export function agentCapsOf(
  hostId: string,
  idOrSession: string | Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'> | null | undefined,
): AgentCapabilities {
  return agentCaps(idOrSession, hostAgents(hostId));
}

function agentInfoToToolInfo(m: AgentInfo): ToolInfo {
  return {
    kind: m.id as ToolKind,
    available: m.available,
    path: m.path ?? null,
    version: m.version ?? null,
    structured: m.capabilities.structured,
    oauthIsolation: m.oauthIsolation,
    accountCount: m.accountCount,
    activeAccountId: m.activeAccountId ?? null,
    activeAccountLabel: m.activeAccountLabel ?? null,
  };
}

function mirrorAgentsToLegacy(
  agents: AgentInfo[],
  prevTools?: ToolInfo[],
): { tools: ToolInfo[]; acpAgents: AcpAgentInfo[] } {
  const acpAgents: AcpAgentInfo[] = agents
    .filter((a) => a.custom)
    .map((a) => ({
      id: a.id.startsWith('acp:') ? a.id.slice(4) : a.id,
      name: a.displayName,
      enabled: a.enabled,
      available: a.available,
      path: a.path,
      version: a.version,
      color: a.color,
      loginHint: a.loginHint,
    }));
  const builtins = agents.filter((a) => !a.custom);
  const hasAcp = acpAgents.some((a) => a.enabled && a.available);
  if (!prevTools) {
    const tools = builtins.map(agentInfoToToolInfo);
    if (acpAgents.length > 0) {
      tools.push({
        kind: 'acp',
        available: hasAcp,
        path: null,
        version: null,
        structured: true,
      });
    }
    return { tools, acpAgents };
  }
  const byId = new Map(builtins.map((a) => [a.id, a]));
  const seenBuiltin = new Set<string>();
  let sawAcp = false;
  const tools = prevTools.map((t) => {
    if (t.kind === 'acp') {
      sawAcp = true;
      return { ...t, available: hasAcp };
    }
    const m = byId.get(t.kind);
    if (!m) return t;
    seenBuiltin.add(m.id);
    return {
      ...t,
      available: m.available,
      path: m.path ?? null,
      version: m.version ?? null,
      structured: m.capabilities.structured,
      oauthIsolation: m.oauthIsolation ?? t.oauthIsolation,
      accountCount: m.accountCount ?? t.accountCount,
      activeAccountId: m.activeAccountId ?? null,
      activeAccountLabel: m.activeAccountLabel ?? null,
    };
  });
  const extraBuiltins = builtins.filter((a) => !seenBuiltin.has(a.id)).map(agentInfoToToolInfo);
  if (extraBuiltins.length > 0) {
    const tailIdx = tools.findIndex((t) => t.kind === 'acp' || t.kind === 'shell' || t.kind === 'files' || t.kind === 'browser');
    if (tailIdx >= 0) tools.splice(tailIdx, 0, ...extraBuiltins);
    else tools.push(...extraBuiltins);
  }
  if (!sawAcp && acpAgents.length > 0) {
    tools.push({
      kind: 'acp',
      available: hasAcp,
      path: null,
      version: null,
      structured: true,
    });
  }
  return { tools, acpAgents };
}

function normalizeHostStatus(status: HostStatus): HostStatus {
  const hello = status.hello;
  if (!hello?.agents?.length) return status;
  const { tools, acpAgents } = mirrorAgentsToLegacy(hello.agents, hello.tools);
  return {
    ...status,
    hello: {
      ...hello,
      acpAgents,
      tools,
    },
  };
}

/** Re-detect installed AI agents (built-in + custom ACP) on a host via v2 `agents.detect`. */
export async function redetectAgents(hostId: string): Promise<void> {
  const agents = await rpc<AgentInfo[]>(hostId, 'agents.detect');
  if (Array.isArray(agents)) {
    setHostAgents(hostId, agents);
  }
}

/** Legacy alias for `redetectAgents`. */
export const redetectTools = redetectAgents;

const hostAgentsVersion = new Map<string, number>();

function bumpHostAgentsVersion(hostId: string): number {
  const next = (hostAgentsVersion.get(hostId) ?? 0) + 1;
  hostAgentsVersion.set(hostId, next);
  return next;
}

/** Monotonic client-side revision of a host's `hello.agents` / `hello.tools` snapshot. */
export function getHostAgentsVersion(hostId: string): number {
  return hostAgentsVersion.get(hostId) ?? 0;
}

export function setHostAgents(hostId: string, agents: AgentInfo[]) {
  bumpHostAgentsVersion(hostId);
  setState((s) => ({
    hosts: s.hosts.map((h) => {
      if (h.config.id !== hostId || !h.status.hello) return h;
      const { tools, acpAgents } = mirrorAgentsToLegacy(agents, h.status.hello.tools);
      return {
        ...h,
        status: {
          ...h.status,
          hello: {
            ...h.status.hello,
            agents,
            acpAgents,
            ...(tools ? { tools } : {}),
          },
        },
      };
    }),
  }));
}

/** Apply `agents` only if no newer agent-list update arrived since `expectedVersion`. */
export function setHostAgentsIfCurrent(hostId: string, expectedVersion: number, agents: AgentInfo[]): boolean {
  if (getHostAgentsVersion(hostId) !== expectedVersion) return false;
  setHostAgents(hostId, agents);
  return true;
}

export function setHostTools(hostId: string, tools: ToolInfo[]) {
  bumpHostAgentsVersion(hostId);
  setState((s) => ({
    hosts: s.hosts.map((h) => {
      if (h.config.id !== hostId || !h.status.hello) return h;
      const agents = h.status.hello.agents;
      if (!agents || agents.length === 0) {
        return { ...h, status: { ...h.status, hello: { ...h.status.hello, tools } } };
      }
      const incomingByKind = new Map(tools.map((t) => [t.kind as string, t]));
      // Keep incoming `tools` fresh fields and sync matching built-in `hello.agents` entries
      // instead of overwriting fresh fields with stale cached `agents`.
      const updatedAgents = agents.map((a) => {
        if (a.custom) return a;
        const fresh = incomingByKind.get(a.id);
        if (!fresh) return a;
        return {
          ...a,
          available: fresh.available,
          path: fresh.path,
          version: fresh.version,
          oauthIsolation: fresh.oauthIsolation ?? a.oauthIsolation,
          accountCount: fresh.accountCount ?? a.accountCount,
          activeAccountId: fresh.activeAccountId ?? null,
          activeAccountLabel: fresh.activeAccountLabel ?? null,
        };
      });
      const mergedTools = [...tools];
      const extraBuiltins = updatedAgents
        .filter((a) => !a.custom && !incomingByKind.has(a.id))
        .map(agentInfoToToolInfo);
      if (extraBuiltins.length > 0) {
        const tailIdx = mergedTools.findIndex(
          (t) => t.kind === 'acp' || t.kind === 'shell' || t.kind === 'files' || t.kind === 'browser',
        );
        if (tailIdx >= 0) mergedTools.splice(tailIdx, 0, ...extraBuiltins);
        else mergedTools.push(...extraBuiltins);
      }
      return {
        ...h,
        status: {
          ...h.status,
          hello: { ...h.status.hello, agents: updatedAgents, tools: mergedTools },
        },
      };
    }),
  }));
}

/** Apply legacy `tools` only if no newer agent-list update arrived since `expectedVersion`. */
export function setHostToolsIfCurrent(hostId: string, expectedVersion: number, tools: ToolInfo[]): boolean {
  if (getHostAgentsVersion(hostId) !== expectedVersion) return false;
  setHostTools(hostId, tools);
  return true;
}

export function setHostAcpAgents(hostId: string, acpAgents: AcpAgentInfo[]) {
  bumpHostAgentsVersion(hostId);
  const hasAcp = acpAgents.some((a) => a.enabled && a.available);
  setState((s) => ({
    hosts: s.hosts.map((h) => {
      if (h.config.id !== hostId || !h.status.hello) return h;
      let sawAcp = false;
      const tools = h.status.hello.tools.map((t) => {
        if (t.kind !== 'acp') return t;
        sawAcp = true;
        return { ...t, available: hasAcp };
      });
      if (!sawAcp && acpAgents.length > 0) {
        tools.push({
          kind: 'acp',
          available: hasAcp,
          path: null,
          version: null,
          structured: true,
        });
      }
      return { ...h, status: { ...h.status, hello: { ...h.status.hello, acpAgents, tools } } };
    }),
  }));
}

const accountListeners = new Set<(hostId: string, tool?: AgentId) => void>();
const loginListeners = new Set<(hostId: string, upd: AccountLoginUpdate) => void>();
const modelsUpdatedListeners = new Set<(hostId: string, agent?: string) => void>();

export function onAccountsUpdated(fn: (hostId: string, tool?: AgentId) => void): () => void {
  accountListeners.add(fn);
  return () => accountListeners.delete(fn);
}

export function onAccountLogin(fn: (hostId: string, upd: AccountLoginUpdate) => void): () => void {
  loginListeners.add(fn);
  return () => loginListeners.delete(fn);
}

export function onModelsUpdated(fn: (hostId: string, agent?: string) => void): () => void {
  modelsUpdatedListeners.add(fn);
  return () => modelsUpdatedListeners.delete(fn);
}

/** Notify mounted pre-session views after a background `agents.models({ refresh: true })` completes. */
export function notifyModelsUpdated(hostId: string, agent?: string): void {
  for (const fn of modelsUpdatedListeners) fn(hostId, agent);
}

/** Live views of AI browsers: `browser.frame` / `browser.status` arrive only on connections that attached */
const browserViewListeners = new Set<(hostId: string, method: string, p: any) => void>();
export function onBrowserView(fn: (hostId: string, method: string, p: any) => void): () => void {
  browserViewListeners.add(fn);
  return () => browserViewListeners.delete(fn);
}

/** Host personal memories or pending proposals changed (`memory.changed`) */
const memoryListeners = new Set<(hostId: string) => void>();
export function onMemoryChanged(fn: (hostId: string) => void): () => void {
  memoryListeners.add(fn);
  return () => memoryListeners.delete(fn);
}

/** Backend review findings or dispositions changed (`review.updated`) */
const reviewListeners = new Set<(hostId: string, reviewSessionId: string, parentSessionId?: string | null) => void>();
export function onReviewUpdated(fn: (hostId: string, reviewSessionId: string, parentSessionId?: string | null) => void): () => void {
  reviewListeners.add(fn);
  return () => reviewListeners.delete(fn);
}

/** Pending L2 Confirm `yi_console` action changed (`console.confirmUpdated`) */
const consoleConfirmListeners = new Set<
  (
    hostId: string,
    p: {
      confirmId?: string;
      sessionId?: string;
      principalId?: string;
      clientName?: string;
      domain?: string;
      action?: string;
      summary?: string;
      status?: string;
    },
  ) => void
>();
export function onConsoleConfirmUpdated(
  fn: (
    hostId: string,
    p: {
      confirmId?: string;
      sessionId?: string;
      principalId?: string;
      clientName?: string;
      domain?: string;
      action?: string;
      summary?: string;
      status?: string;
    },
  ) => void,
): () => void {
  consoleConfirmListeners.add(fn);
  return () => consoleConfirmListeners.delete(fn);
}

/** Session scheduled tasks changed (`session.schedulesUpdated`) */
const schedulesListeners = new Set<
  (hostId: string, sessionId: string, schedules: SessionSchedule[]) => void
>();
export function onSchedulesUpdated(
  fn: (hostId: string, sessionId: string, schedules: SessionSchedule[]) => void,
): () => void {
  schedulesListeners.add(fn);
  return () => schedulesListeners.delete(fn);
}

/** Hosts whose daemon returned `METHOD_NOT_FOUND` for `session.schedules.*` (cleared on reconnect) */
const schedulesUnsupportedHosts = new Set<string>();
export function isSchedulesUnsupported(hostId: string): boolean {
  return schedulesUnsupportedHosts.has(hostId);
}
export function markSchedulesUnsupported(hostId: string): void {
  schedulesUnsupportedHosts.add(hostId);
}

export function sessionInfo(hostId: string, sid: string): SessionInfo | undefined {
  return state.sessions[hostId]?.find((s) => s.id === sid);
}

/** All host sessions in sidebar order (for switching to the previous / next session and the command palette) */
export function orderedSessions(): { hostId: string; s: SessionInfo }[] {
  const out: { hostId: string; s: SessionInfo }[] = [];
  for (const h of state.hosts) {
    const list = (state.sessions[h.config.id] ?? []).filter(isHostSession);
    const pinned = list.filter((x) => x.pinned);
    for (const s of [...pinned, ...list.filter((x) => !x.pinned)]) out.push({ hostId: h.config.id, s });
  }
  return out;
}

/** Prompt snippets from host settings, cached per host */
const snippetCache = new Map<string, Promise<Snippet[]>>();

export function hostSnippets(hostId: string): Promise<Snippet[]> {
  let p = snippetCache.get(hostId);
  if (!p) {
    p = rpc<{ snippets?: Snippet[] }>(hostId, 'settings.get').then((r) => r.snippets ?? []);
    p.catch(() => snippetCache.delete(hostId));
    snippetCache.set(hostId, p);
  }
  return p;
}

export function invalidateSnippets(hostId: string) {
  snippetCache.delete(hostId);
}

// ---------- Toasts and notifications ----------

let toastId = 1;

/** Shows a toast. A 'loading' toast stays until dismissed; the returned function removes it. info/error auto-dismiss. */
export function toast(text: string, kind: Toast['kind'] = 'info', action?: Toast['action'], durationMs?: number): () => void {
  const t: Toast = { id: toastId++, text, kind, action };
  setState((s) => ({ toasts: [...s.toasts.slice(-3), t] }));
  const close = () => setState((s) => ({ toasts: s.toasts.filter((x) => x.id !== t.id) }));
  if (kind !== 'loading') setTimeout(close, durationMs ?? (kind === 'error' ? 8000 : action ? 6000 : 4000));
  return close;
}

/// Turn all kinds of errors into one sentence: Tauri mobile plugins reject with objects like {message, code}
export function errText(e: unknown): string {
  if (e instanceof Error) return trErr(e);
  if (typeof e === 'string') return trErr(e);
  if (e && typeof e === 'object') {
    const detail = rpcErrorDetail(e);
    const m = (e as { message?: unknown; error?: unknown }).message ?? (e as { error?: unknown }).error;
    if (detail) return trErr(typeof m === 'string' ? m : '', detail);
    if (typeof m === 'string' && m) return trErr(m);
    try {
      return JSON.stringify(e);
    } catch {
      /* circular references and such: fall back to String */
    }
  }
  return trErr(String(e));
}

export function errorToast(e: unknown) {
  toast(errText(e), 'error');
}

export const DEFAULT_NOTIFY: NotifyPrefs = {
  enabled: true,
  onTurnEnd: true,
  onPermission: true,
  when: 'away',
  showPreview: true,
};

export const DEFAULT_BACKGROUND: BackgroundPrefs = {
  enabled: true,
  backToBackground: true,
  excludeFromRecents: false,
};

export const DEFAULT_SESSION_CACHE: SessionCachePrefs = {
  maxMb: 100,
};

export const SESSION_CACHE_LIMIT_OPTIONS = [0, 50, 100, 200, 500, 1024];

function syncUiState(foreground?: boolean) {
  if (!isMobile) return;
  const v = state.view;
  const activeHostId = v.kind === 'session' ? v.hostId : '';
  const activeSessionId = v.kind === 'session' ? v.sessionId : '';
  // Omit `foreground` on normal UI navigation so native Activity/Window lifecycle stays authoritative; pass it explicitly on IPC reconnect.
  hubCall('client.setUiState', {
    ...(foreground !== undefined ? { foreground } : {}),
    activeHostId,
    activeSessionId,
    lang: getLang(),
  }).catch(() => {});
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

let notifyAllowed: boolean | null = null;

/** Query (and request if needed) the system notification permission; returns granted / denied / unsupported */
export async function notifyPermission(ask: boolean): Promise<'granted' | 'denied' | 'default' | 'unsupported'> {
  try {
    if (isTauri) {
      const n = await import('@tauri-apps/plugin-notification');
      let ok = await n.isPermissionGranted();
      if (!ok && ask) ok = (await n.requestPermission()) === 'granted';
      notifyAllowed = ok;
      return ok ? 'granted' : ask ? 'denied' : 'default';
    }
    if (!('Notification' in window)) return 'unsupported';
    if (Notification.permission === 'default' && ask) await Notification.requestPermission();
    return Notification.permission;
  } catch {
    return 'unsupported';
  }
}

/** Which session a notification points at: clicking the system notification brings the window to front and opens it */
type NotifyTarget = { hostId: string; sessionId: string; parentId?: string; sideChat?: boolean };

/** When the session page receives this, it opens the file panel and the panel opens the file left in pendingFiles */
export const OPEN_FILE = 'yi-console:open-file';
export interface OpenFileReq {
  path: string;
  line?: number;
  endLine?: number;
  diff?: boolean;
  noteAnchor?: string;
}
/** Same reason as pendingChanges: a closed panel mounts after the event and takes the queued requests then */
const pendingFiles = new Map<string, OpenFileReq[]>();
export function takeOpenFiles(hostId: string, sessionId: string): OpenFileReq[] {
  const k = skey(hostId, sessionId);
  const list = pendingFiles.get(k) ?? [];
  pendingFiles.delete(k);
  return list;
}
export function takeOpenFile(hostId: string, sessionId: string): OpenFileReq | undefined {
  const k = skey(hostId, sessionId);
  const list = pendingFiles.get(k);
  if (!list?.length) return undefined;
  const next = list.shift();
  if (list.length === 0) pendingFiles.delete(k);
  return next;
}

/** Side chats and review tabs have no file panel of their own; they live inside the parent's panel, so file and
 *  "changes" requests from them go to the parent session (bottom terminals keep their own id) */
export function panelSessionId(hostId: string, sessionId: string): string {
  const info = sessionInfo(hostId, sessionId);
  const parentId = info?.parentId;
  if (!parentId || !(info?.sideChat || info?.review || (info?.mode === 'structured' && info.tool !== 'shell'))) return sessionId;
  return state.sessions[hostId]?.some((x) => x.id === parentId) ? parentId : sessionId;
}

function enqueueOpenFiles(hostId: string, targetId: string, reqs: OpenFileReq[]) {
  if (!reqs.length) return;
  const sessionId = panelSessionId(hostId, targetId);
  const k = skey(hostId, sessionId);
  lsSet(`file-panel-${k}`, true);
  const q = pendingFiles.get(k) ?? [];
  for (const r of reqs) {
    const idx = q.findIndex((x) => x.path === r.path);
    if (idx >= 0) q.splice(idx, 1);
    q.push(r);
  }
  pendingFiles.set(k, q);
  setTimeout(() => window.dispatchEvent(new CustomEvent(OPEN_FILE, { detail: { hostId, sessionId } })), 0);
}

/** Open a file (a link or context pill in chat) in the session's file panel, optionally at a line/range or diff view */
export function openFileInPanel(
  hostId: string,
  sessionId: string,
  path: string,
  opts?: number | { line?: number; endLine?: number; diff?: boolean; noteAnchor?: string },
) {
  const req: OpenFileReq =
    typeof opts === 'number'
      ? { path, line: opts }
      : { path, line: opts?.line, endLine: opts?.endLine, diff: opts?.diff, noteAnchor: opts?.noteAnchor };
  enqueueOpenFiles(hostId, sessionId, [req]);
}

/** Open multiple files sequentially in the session's file panel (last one becomes active) */
export function openFilesInPanel(hostId: string, sessionId: string, paths: string[]) {
  const unique = [...new Set(paths.filter(Boolean))];
  if (!unique.length) return;
  enqueueOpenFiles(
    hostId,
    sessionId,
    unique.map((path) => ({ path })),
  );
}

/** Embedded child panes (side chat / review tabs) currently mounted and visible inside their parent session's right panel */
const visibleChildSessions = new Map<string, number>();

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

export function isChildSessionVisible(hostId: string, childSessionId: string): boolean {
  return (visibleChildSessions.get(skey(hostId, childSessionId)) ?? 0) > 0;
}

export const OPEN_BROWSER_COPILOT = 'yi-console:open-browser-copilot';

export function openBrowserCopilot(hostId: string, sessionId: string, sideSessionId: string) {
  const k = skey(hostId, sessionId);
  lsSet(`bs-drawer-${k}`, 'copilot');
  lsSet(`bs-copilot-${k}`, sideSessionId);
  setTimeout(
    () => window.dispatchEvent(new CustomEvent(OPEN_BROWSER_COPILOT, { detail: { hostId, sessionId, sideSessionId } })),
    0,
  );
}

/** Resolve a hidden child session (side chat, review tab, bottom terminal) to its parent session + embedded panel opener */
function resolveChildSession(
  hostId: string,
  sessionId: string,
  hint?: { parentId?: string; sideChat?: boolean },
): { view: Extract<View, { kind: 'session' }>; openPanel?: () => void } {
  const info = sessionInfo(hostId, sessionId);
  const parentId = info?.parentId ?? hint?.parentId;
  if (!parentId) return { view: { kind: 'session', hostId, sessionId } };
  const hostList = state.sessions[hostId];
  const parentInfo = hostList?.find((x) => x.id === parentId);
  if (hostList && !parentInfo) {
    return { view: { kind: 'session', hostId, sessionId } };
  }
  const isSide = info ? !!(info.sideChat || info.review) : !!hint?.sideChat;
  if (isSide) {
    if (parentInfo?.tool === 'browser' && !info?.review) {
      return {
        view: { kind: 'session', hostId, sessionId: parentId },
        openPanel: () => openBrowserCopilot(hostId, parentId, sessionId),
      };
    }
    return {
      view: { kind: 'session', hostId, sessionId: parentId },
      openPanel: () => openFileInPanel(hostId, parentId, `side:${sessionId}`),
    };
  }
  if ((info && info.mode === 'structured' && info.tool !== 'shell' && info.tool !== 'files' && info.tool !== 'browser') || (!info && hint?.parentId)) {
    return {
      view: { kind: 'session', hostId, sessionId: parentId },
      openPanel: () => openFileInPanel(hostId, parentId, `review:${sessionId}`),
    };
  }
  if (info && info.tool === 'shell') {
    return {
      view: { kind: 'session', hostId, sessionId: parentId },
      openPanel: () => {
        lsSet(`term-panel-${skey(hostId, parentId)}`, true);
        lsSet(`term-tab-${parentId}`, sessionId);
      },
    };
  }
  return { view: { kind: 'session', hostId, sessionId } };
}

async function focusWindow() {
  if (isTauri) {
    await focusDesktopWindow();
  } else window.focus();
}

function openSessionTarget(t: NotifyTarget) {
  requestChatScrollToBottom(skey(t.hostId, t.sessionId));
  const resolved = resolveChildSession(t.hostId, t.sessionId, { parentId: t.parentId, sideChat: t.sideChat });
  resolved.openPanel?.();
  navigate(resolved.view);
}

function openTarget(t: NotifyTarget) {
  focusWindow().catch(() => {});
  openSessionTarget(t);
}

if (typeof window !== 'undefined') {
  (window as unknown as { __yiOpenTarget?: (target: NotifyTarget) => void }).__yiOpenTarget = (target) => {
    if (target?.hostId && target?.sessionId) openSessionTarget(target);
  };
}

export function consumePendingAndroidNav() {
  const raw = getAndroidBridge()?.takePendingNav?.();
  if (!raw) return;
  try {
    const target = JSON.parse(raw) as Partial<NotifyTarget>;
    if (target?.hostId && target?.sessionId) {
      openSessionTarget({
        hostId: target.hostId,
        sessionId: target.sessionId,
        ...(typeof target.parentId === 'string' && target.parentId ? { parentId: target.parentId } : {}),
        ...(typeof target.sideChat === 'boolean' ? { sideChat: target.sideChat } : {}),
      });
    }
  } catch {
    /* ignore malformed nav payload */
  }
}

/** On desktop, clicks are only reported if an onAction listener exists when the notification is sent, so register before the first one */
let actionListener: Promise<unknown> | null = null;
function listenNotifyClick(n: typeof import('@tauri-apps/plugin-notification')) {
  actionListener ??= n
    .onAction((e) => {
      const x = e.notification?.extra as Partial<NotifyTarget> | undefined;
      if (x?.hostId && x.sessionId) {
        openTarget({
          hostId: x.hostId,
          sessionId: x.sessionId,
          ...(typeof x.parentId === 'string' && x.parentId ? { parentId: x.parentId } : {}),
          ...(typeof x.sideChat === 'boolean' ? { sideChat: x.sideChat } : {}),
        });
      }
    })
    .catch(() => null);
  return actionListener;
}

export async function systemNotify(title: string, body: string, target?: NotifyTarget, tag?: string) {
  try {
    if (isTauri) {
      const n = await import('@tauri-apps/plugin-notification');
      if (notifyAllowed === null) {
        notifyAllowed = await n.isPermissionGranted();
        if (!notifyAllowed) notifyAllowed = (await n.requestPermission()) === 'granted';
      }
      if (!notifyAllowed) return;
      await listenNotifyClick(n);
      // Never pass `tag` to `@tauri-apps/plugin-notification`: its Options schema rejects string `tag`.
      n.sendNotification({ title, body, extra: target });
    } else if ('Notification' in window) {
      if (Notification.permission === 'default') await Notification.requestPermission();
      if (Notification.permission !== 'granted') return;
      const note = new Notification(title, tag ? { body, tag } : { body });
      if (target)
        note.onclick = () => {
          note.close();
          openTarget(target);
        };
    }
  } catch {
    /* ignore when notifications are unavailable */
  }
}

// Page back/forward and per-launch session MRU: kept in memory instead of browser/localStorage history
const past: View[] = [];
const future: View[] = [];
let recentSessions: SessionRef[] = [];
let lastNonSettingsView: View = { kind: 'new' };
let lastSettingsHostId = '';
const pendingDeletes = createPendingDeleteTracker();
let sessionJumpNonce = 0;

/** Strip transient one-shot jump metadata (`seq`, `jumpNonce`) so Back/Forward and Settings return never replay old search jumps. */
export function stripSessionJump(view: View): View {
  if (view.kind !== 'session') return view;
  if (view.seq === undefined && view.jumpNonce === undefined) return view;
  return { kind: 'session', hostId: view.hostId, sessionId: view.sessionId };
}

const sameView = (a: View, b: View) => JSON.stringify(stripSessionJump(a)) === JSON.stringify(stripSessionJump(b));
const syncNav = () => setState({ canBack: past.length > 0, canForward: future.length > 0 });

export function isSettingsView(view: View): boolean {
  return view.kind === 'settings' || view.kind === 'hosts' || view.kind === 'prefs';
}

/** Pick the best default host id for host-scoped settings: explicit -> remembered -> active view's host -> local -> first host */
export function defaultSettingsHostId(preferred?: string, hostsList: HostEntry[] = state.hosts): string {
  const valid = (id?: string) => !!id && hostsList.some((h) => h.config.id === id);
  if (valid(preferred)) return preferred!;
  if (valid(lastSettingsHostId)) return lastSettingsHostId;
  const cur = state.view;
  if ('hostId' in cur && valid(cur.hostId)) return cur.hostId!;
  const local = hostsList.find((h) => h.config.kind === 'local');
  if (local) return local.config.id;
  return hostsList[0]?.config.id ?? '';
}

export function resolveSettingsView(
  view: View,
  hostsList: HostEntry[] = state.hosts,
): { section: SettingsSection; hostId: string; addKind?: 'ssh' | 'relay' } {
  if (view.kind === 'prefs') {
    return { section: 'appearance', hostId: defaultSettingsHostId(undefined, hostsList) };
  }
  if (view.kind === 'hosts') {
    return { section: 'connect', hostId: defaultSettingsHostId(view.editId, hostsList) };
  }
  if (view.kind === 'settings') {
    const hostId = defaultSettingsHostId(view.hostId, hostsList);
    if (view.section) return { section: view.section, hostId, addKind: view.addKind };
    const h = hostsList.find((x) => x.config.id === hostId);
    const connected = h?.status.status === 'connected';
    return { section: connected ? 'sessions' : 'connect', hostId, addKind: view.addKind };
  }
  return { section: 'appearance', hostId: defaultSettingsHostId(undefined, hostsList) };
}

function normalizeView(view: View): View {
  if (!isSettingsView(view)) return view;
  const r = resolveSettingsView(view);
  if (r.hostId) lastSettingsHostId = r.hostId;
  return {
    kind: 'settings',
    section: r.section,
    ...(r.hostId ? { hostId: r.hostId } : {}),
    ...(r.addKind ? { addKind: r.addKind } : {}),
  };
}

/** Open the unified Settings Space at a specific section and optional host */
export function openSettings(opts: { section?: SettingsSection; hostId?: string; addKind?: 'ssh' | 'relay' } = {}) {
  navigate({ kind: 'settings', ...opts });
}

/** Leave Settings Space and return directly to the last non-settings view (typically the active session) */
export function leaveSettings() {
  const target = lastNonSettingsView;
  if (target.kind === 'session' && !isValidSessionFallback({ hostId: target.hostId, sessionId: target.sessionId })) {
    navigate({ kind: 'new' });
    return;
  }
  navigate(target);
}

function isValidSessionFallback(ref: SessionRef): boolean {
  if (pendingDeletes.has(skey(ref.hostId, ref.sessionId))) return false;
  const host = state.hosts.find((h) => h.config.id === ref.hostId);
  if (!host || host.status.status !== 'connected') return false;
  const info = sessionInfo(ref.hostId, ref.sessionId);
  return !!info && !info.parentId;
}

/** Mark sessions as being deleted (e.g. directory batch deletion or Bot task record deletion) so intermediate notifications do not jump to them. */
export function markSessionsDeleting(hostId: string, sessionIds: string[]): () => void {
  const keys = sessionIds.map((id) => skey(hostId, id));
  return pendingDeletes.mark(keys);
}

function applySessionRemoval(isRemovedSession: (ref: SessionRef) => boolean) {
  const res = resolveAfterSessionRemoval<View>({
    recent: recentSessions,
    past,
    future,
    currentView: getState().view,
    isRemovedSession,
    isValidFallback: isValidSessionFallback,
    makeSessionView: (ref) => ({ kind: 'session', hostId: ref.hostId, sessionId: ref.sessionId }),
    fallbackView: { kind: 'new' },
  });
  recentSessions = res.recent;
  past.splice(0, past.length, ...res.past);
  future.splice(0, future.length, ...res.future);
  if (res.changedView) show(res.nextView, { skipPrevSeen: true });
  syncNav();
}

/** Prune deleted sessions from navigation history and, if viewing one of them, return to the previous visited session (or New Session). */
export function handleSessionsRemoved(hostId: string, sessionIds: string[]) {
  if (!sessionIds.length) return;
  const removed = new Set(sessionIds);
  applySessionRemoval((r) => r.hostId === hostId && removed.has(r.sessionId));
  forgetSessions(hostId, sessionIds);
}

export function goBack() {
  const v = past.pop();
  if (!v) return;
  future.push(stripSessionJump(getState().view));
  show(v);
  syncNav();
}

export function goForward() {
  const v = future.pop();
  if (!v) return;
  past.push(stripSessionJump(getState().view));
  show(v);
  syncNav();
}

export function toggleSidebar() {
  const hidden = !getState().sidebarHidden;
  setState({ sidebarHidden: hidden });
  try {
    localStorage.setItem('yi-console-sidebar-hidden', hidden ? '1' : '0');
  } catch {
    /* storage unavailable */
  }
}

const LAST_SESSION_KEY = 'yi-console-last-session';
const RESTORE_LAST_VIEW_KEY = 'yi-console-restore-last-view';
const KEEP_AWAKE_MODE_KEY = 'yi-console-keep-awake';
let startupRestoreAttempted = false;

export type KeepAwakeMode = 'agent' | 'on' | 'off';

export function getRestoreLastView(): boolean {
  try {
    return localStorage.getItem(RESTORE_LAST_VIEW_KEY) !== '0';
  } catch {
    return true;
  }
}

export function setRestoreLastView(enabled: boolean) {
  try {
    localStorage.setItem(RESTORE_LAST_VIEW_KEY, enabled ? '1' : '0');
  } catch { /* ignore */ }
}

export function getKeepAwakeMode(): KeepAwakeMode {
  try {
    const v = localStorage.getItem(KEEP_AWAKE_MODE_KEY);
    if (v === 'on' || v === 'off' || v === 'agent') return v;
  } catch { /* ignore */ }
  return 'agent';
}

export function setKeepAwakeMode(mode: KeepAwakeMode) {
  try {
    localStorage.setItem(KEEP_AWAKE_MODE_KEY, mode);
    window.dispatchEvent(new CustomEvent('yi-console:keep-awake-changed', { detail: mode }));
  } catch { /* ignore */ }
}

function readSavedLastSession(): SessionRef | null {
  try {
    const raw = localStorage.getItem(LAST_SESSION_KEY);
    if (!raw) return null;
    const obj = JSON.parse(raw);
    if (obj && typeof obj.hostId === 'string' && typeof obj.sessionId === 'string') {
      return { hostId: obj.hostId, sessionId: obj.sessionId };
    }
  } catch { /* ignore */ }
  return null;
}

function saveLastSession(ref: SessionRef) {
  try {
    localStorage.setItem(LAST_SESSION_KEY, JSON.stringify(ref));
  } catch { /* ignore */ }
}

function tryRestoreLastSession(hostId: string, list: SessionInfo[]) {
  if (startupRestoreAttempted || !getRestoreLastView()) return;
  if (state.view.kind !== 'new' || past.length > 0) {
    startupRestoreAttempted = true;
    return;
  }
  const saved = readSavedLastSession();
  if (!saved) {
    startupRestoreAttempted = true;
    return;
  }
  if (saved.hostId !== hostId) return;
  const hit = list.find((s) => s.id === saved.sessionId && isHostSession(s));
  startupRestoreAttempted = true;
  if (hit) {
    replaceView({ kind: 'session', hostId, sessionId: hit.id });
  }
}

export function navigate(view: View) {
  startupRestoreAttempted = true;
  let next = normalizeView(view);
  if (next.kind === 'session') {
    const resolved = resolveChildSession(next.hostId, next.sessionId);
    if (resolved.openPanel) {
      resolved.openPanel();
      next = resolved.view;
    }
    if (next.kind === 'session' && next.seq != null) {
      next = { ...next, jumpNonce: ++sessionJumpNonce };
    }
  }
  const cur = getState().view;
  if (!sameView(cur, next)) {
    past.push(stripSessionJump(cur));
    if (past.length > 50) past.shift();
    future.length = 0;
    syncNav();
  }
  show(next);
}

/** Open the new session page */
export function openNewSession(p: NewSessionParams = {}) {
  navigate({ kind: 'new', ...p });
}

/** Show a view in place of the current one, without a back entry (the new session page hands over to its session) */
export function replaceView(view: View) {
  let next = normalizeView(view);
  if (next.kind === 'session') {
    const resolved = resolveChildSession(next.hostId, next.sessionId);
    if (resolved.openPanel) {
      resolved.openPanel();
      next = resolved.view;
    }
  }
  future.length = 0;
  syncNav();
  show(next);
}

export function openCliImportModal(hostId: string, cwd?: string) {
  setState({ cliImportModal: { hostId, cwd }, palette: false, sidebarOpen: false });
}

export function closeCliImportModal() {
  setState({ cliImportModal: null });
}

function show(view: View, opts?: { skipPrevSeen?: boolean }) {
  const prevView = state.view;
  // A turn that ended while its session was open, or that the user opens now, has been seen (overview board).
  // Skip `prevView` when leaving a deleted or evicted session so it is not re-inserted into `ov-seen`.
  const seenTargets = opts?.skipPrevSeen ? [view] : [prevView, view];
  markSeen(
    seenTargets.flatMap((v) => {
      if (v.kind !== 'session') return [];
      const info = sessionInfo(v.hostId, v.sessionId);
      if (info) return info.turn?.endedAt ? [{ hostId: v.hostId, sessionId: v.sessionId, endedAt: info.turn.endedAt }] : [];
      return [{ hostId: v.hostId, sessionId: v.sessionId }];
    }),
  );
  if (view.kind === 'session') {
    const nextKey = skey(view.hostId, view.sessionId);
    cancelInactiveCleanup(nextKey);
    const cur = sessionData.get(nextKey);
    if (cur) touchSession(nextKey, cur);
    recentSessions = recordSessionVisit(recentSessions, { hostId: view.hostId, sessionId: view.sessionId });
    saveLastSession({ hostId: view.hostId, sessionId: view.sessionId });
  }
  if (!isSettingsView(view)) {
    lastNonSettingsView = stripSessionJump(view);
  } else if (view.kind === 'settings' && view.hostId) {
    lastSettingsHostId = view.hostId;
  }
  setState({ view, sidebarOpen: false, palette: false });
  if (
    prevView.kind === 'session' &&
    (view.kind !== 'session' || prevView.hostId !== view.hostId || prevView.sessionId !== view.sessionId)
  ) {
    const prevKey = skey(prevView.hostId, prevView.sessionId);
    persistSessionCacheNow(prevView.hostId, prevView.sessionId);
    scheduleInactiveCleanup(prevKey);
    for (const s of state.sessions[prevView.hostId] ?? []) {
      if (s.parentId === prevView.sessionId) {
        persistSessionCacheNow(prevView.hostId, s.id);
        scheduleInactiveCleanup(skey(prevView.hostId, s.id));
      }
    }
  }
  syncUiState();
}

// ---------- Event entry point ----------

let upgradeEvSeq = 0;
const upgradeHostSeq = new Map<string, number>();

export function dismissHostUpgrade(hostId: string) {
  setState((s) => {
    if (!(hostId in s.upgrades)) return {};
    const upgrades = { ...s.upgrades };
    delete upgrades[hostId];
    return { upgrades };
  });
}

export function backgroundHostUpgrade(hostId: string) {
  setState((s) => {
    const cur = s.upgrades[hostId];
    if (!cur || cur.phase === 'waiting') return {};
    return { upgrades: { ...s.upgrades, [hostId]: { ...cur, background: true } } };
  });
}

export function foregroundHostUpgrade(hostId: string) {
  setState((s) => {
    const cur = s.upgrades[hostId];
    if (!cur || cur.phase === 'waiting') return {};
    return { upgrades: { ...s.upgrades, [hostId]: { ...cur, background: false } } };
  });
}

export async function cancelHostUpgrade(hostId: string) {
  dismissHostUpgrade(hostId);
  await hubCall('hosts.cancelUpgrade', { id: hostId }).catch(() => {});
}

export async function triggerHostUpgrade(hostId: string) {
  foregroundHostUpgrade(hostId);
  const beforeSeq = upgradeEvSeq;
  try {
    await hubCall('hosts.upgrade', { id: hostId });
  } catch (e) {
    let hasVisibleErrorModal = false;
    const fallbackMsg = errText(e);
    setState((s) => {
      const cur = s.upgrades[hostId];
      if (!cur) return {};
      const shouldFallback =
        cur.phase === 'uploading' || cur.phase === 'restarting' || (cur.phase === 'error' && upgradeEvSeq === beforeSeq);
      if (shouldFallback) {
        hasVisibleErrorModal = !cur.background;
        return {
          upgrades: {
            ...s.upgrades,
            [hostId]: {
              phase: 'error',
              message: fallbackMsg,
              detail: rpcErrorDetail(e) ?? null,
              progress: null,
              background: cur.background,
            },
          },
        };
      }
      if (cur.phase === 'error' && !cur.background) hasVisibleErrorModal = true;
      return {};
    });
    if (!hasVisibleErrorModal) errorToast(e);
  }
}

export function startEventLoop() {
  onLangChange(() => {
    syncUiState();
    for (const h of state.hosts) if (h.status.status === 'connected') reportLang(h.config.id);
  });
  onHubEvent((ev) => {
    switch (ev.type) {
      case 'lifecycle.resumed': {
        syncUiState();
        refreshHosts().catch(() => {});
        const v = state.view;
        if (v.kind === 'session' && hostStatus(v.hostId).status === 'connected') {
          catchUp(v.hostId, v.sessionId);
        }
        for (const h of state.hosts) if (h.status.status === 'connected') catchUpHost(h.config.id);
        break;
      }
      case 'transport':
        setState({ transport: ev.status });
        if (ev.status === 'open') {
          if (isMobile && typeof document !== 'undefined' && !document.hidden) {
            syncUiState(true);
          } else {
            syncUiState();
          }
          refreshHosts()
            .then((hosts) => {
              for (const h of hosts) if (h.status.status === 'connected') catchUpHost(h.config.id);
              consumePendingAndroidNav();
            })
            .catch(() => {});
          loadClientSettings();
          void refreshNotesBootstrap();
          notifyBotsTransportReconnected();
          botNotifyDeduper.clearAll();
          schedulesUnsupportedHosts.clear();
        }
        break;
      case 'host.status': {
        const { type: _t, hostId, ...rawStatus } = ev;
        const status = normalizeHostStatus(rawStatus);
        if (status.hello) bumpHostAgentsVersion(hostId);
        setState((s) => ({
          hosts: s.hosts.map((h) => (h.config.id === hostId ? { ...h, status } : h)),
        }));
        if (status.status === 'connected') {
          schedulesUnsupportedHosts.delete(hostId);
          refreshSessions(hostId);
          refreshSidebarOrder(hostId);
          catchUpHost(hostId);
          reportLang(hostId);
          refreshBots(hostId);
          void refreshRemoteDesktopHost(hostId).then(() => {
            void refreshNotesBootstrap();
          });
        } else {
          const prefix = `${hostId}::`;
          for (const key of [...catchUpTimers.keys()]) {
            if (key.startsWith(prefix)) cancelCatchUpTimer(key);
          }
          for (const key of [...catching.keys()]) {
            if (key.startsWith(prefix)) catching.delete(key);
          }
          syncGen.invalidateHost(hostId, sessionData.keys());
          for (const [key, d] of sessionData) {
            if (!key.startsWith(prefix)) continue;
            let dirty = false;
            d.pendingLiveDeltas = [];
            if (d.loading) {
              d.loading = false;
              dirty = true;
            }
            if (d.syncing) {
              d.syncing = false;
              dirty = true;
            }
            if (d.subscribed) {
              d.subscribed = false;
              dirty = true;
            }
            if (d.syncError !== null) {
              d.syncError = null;
              dirty = true;
            }
            if (dirty) bump(key);
          }
          dropHostBots(hostId);
          botNotifyDeduper.clearHost(hostId);
          dropRemoteDesktopHost(hostId);
          onNotesRemoteHostDisconnected(hostId);
          markHostSessionsDisconnected(hostId);
          sidebarOrderSync.onDisconnect(hostId);
        }
        break;
      }
      case 'hosts.changed':
        refreshHosts().catch(() => {});
        break;
      case 'upgrade': {
        const { hostId, phase, message, detail, progress, seq } = ev;
        if (typeof seq === 'number') {
          const last = upgradeHostSeq.get(hostId) ?? 0;
          if (seq <= last) break;
          upgradeHostSeq.set(hostId, seq);
        }
        upgradeEvSeq++;
        let notifyBgError = false;
        setState((s) => {
          const upgrades = { ...s.upgrades };
          const prev = upgrades[hostId];
          if (phase === 'done' || phase === 'cancelled') {
            delete upgrades[hostId];
          } else {
            const background =
              phase === 'waiting'
                ? false
                : prev && prev.phase !== 'waiting'
                  ? Boolean(prev.background)
                  : false;
            if (phase === 'error' && background) notifyBgError = true;
            upgrades[hostId] = { phase, message, detail: detail ?? null, progress, background };
          }
          return { upgrades };
        });
        if (phase === 'done') {
          const name = state.hosts.find((h) => h.config.id === hostId)?.config.name ?? hostId;
          toast(t('yiAgentdOnHasBeen', { name }));
        } else if (notifyBgError) {
          toast(trErr(message, detail), 'error');
        }
        break;
      }
      case 'deploy': {
        const msg = trErr(ev.message, ev.detail);
        setState((s) => ({ deploy: { ...s.deploy, [ev.hostId]: [...(s.deploy[ev.hostId] ?? []), msg] } }));
        toast(msg);
        break;
      }
      case 'notification':
        onNotification(ev.hostId, ev.method, ev.params);
        break;
      case 'notes.changed':
        onNotesChanged('', ev);
        break;
      case 'notes.activity':
        onNotesActivity(ev, '');
        break;
      case 'notes.boardRender':
        void import('./components/notes/boardBridge').then((m) => m.handleBoardRenderEvent(ev));
        break;
    }
  });
}

/** Merge a tool upgrade job from `tools.latest` or a `tools.updating` event */
export function setToolJob(hostId: string, tool: string, job: ToolJob, line?: string) {
  setState((s) => {
    const prev = s.toolJobs[hostId]?.[tool];
    // Line events carry the job without its output, so keep appending to what we have
    const output = line !== undefined ? [...(prev?.output ?? []), line].slice(-200) : job.output;
    return { toolJobs: { ...s.toolJobs, [hostId]: { ...s.toolJobs[hostId], [tool]: { ...job, output } } } };
  });
}

const botNotifyDeduper = createBotNotifyDeduper();

/** A Bot needs confirmation (unified Interaction): toast with quick link if its session isn't open */
function interactionNeeded(ev: any, hostId: string) {
  if (!botNotifyDeduper.shouldNotify(hostId, ev)) return;
  const botSessionId =
    findBot(ev.botId, hostId)?.session?.sessionId ??
    (typeof ev.sessionId === 'string' && ev.sessionId ? ev.sessionId : null);
  const taskSessionId =
    typeof ev.taskId === 'string' && ev.taskId
      ? findTask(ev.taskId, hostId)?.sessionId ?? null
      : null;
  const away = !isDocumentForeground();
  const viewingTarget = isViewingInteractionTarget({
    view: state.view,
    hostId,
    botSessionId,
    taskSessionId,
    foreground: !away,
    obstructed: state.sidebarOpen || !!state.palette,
  });
  const title = ev.title || ev.botName || t('botNeedsYou');
  const body = ev.summary || '';
  const prefs = state.client?.notify ?? DEFAULT_NOTIFY;
  const target: NotifyTarget | undefined = botSessionId
    ? { hostId, sessionId: botSessionId }
    : undefined;
  const tag = typeof ev.id === 'string' && ev.id ? `inter:${hostId}:${ev.id}` : undefined;
  if (!hasAndroidBg() && prefs.enabled && (prefs.when === 'always' || away)) {
    const showPreview = prefs.showPreview ?? true;
    systemNotify(
      showPreview ? title : t('botNeedsYou'),
      showPreview ? body : t('newBotMessageHidden'),
      target,
      tag,
    );
  }
  if (viewingTarget) return;
  toast(body ? `${title} · ${body}` : title, 'info', {
    label: t('view'),
    run: () => {
      const sid = findBot(ev.botId, hostId)?.session?.sessionId ?? botSessionId;
      if (sid && sessionInfo(hostId, sid)) {
        requestChatScrollToBottom(skey(hostId, sid));
        navigate({ kind: 'session', hostId, sessionId: sid });
      } else {
        navigate({ kind: 'bot', botId: ev.botId, src: hostId });
      }
    },
  });
}

/** A task upgraded in place from read-only `repo` to a new `worktree` session: follow it if currently open */
function taskUpgraded(ev: any, hostId: string) {
  const v = state.view;
  if (ev.sessionId && v.kind === 'session' && v.hostId === hostId && v.sessionId === ev.oldSessionId) {
    navigate({ kind: 'session', hostId, sessionId: ev.sessionId });
    toast(t('taskUpgraded'), 'info');
  }
}

/** A Bot notification or call for attention from any host's daemon */
function botToast(ev: any, hostId: string) {
  if (!botNotifyDeduper.shouldNotify(hostId, ev)) return;
  const botId: string | undefined = ev.botId;
  const isChatAttention = isChatBackedBotEvent(ev);
  const taskId = typeof ev.taskId === 'string' && ev.taskId ? ev.taskId : null;
  const chatSessionId = isChatAttention
    ? findBot(botId ?? '', hostId)?.session?.sessionId ??
      (typeof ev.sessionId === 'string' && ev.sessionId ? ev.sessionId : null)
    : null;
  const taskSessionId = taskId
    ? findTask(taskId, hostId)?.sessionId ??
      (typeof ev.sessionId === 'string' && ev.sessionId ? ev.sessionId : null)
    : null;
  const targetSessionId = chatSessionId ?? taskSessionId;
  const away = !isDocumentForeground();
  const viewingTarget = isViewingInteractionTarget({
    view: state.view,
    hostId,
    botSessionId: chatSessionId,
    taskSessionId,
    foreground: !away,
    obstructed: state.sidebarOpen || !!state.palette,
  });
  const title: string =
    ev.type === 'bots.notify'
      ? ev.title || t('botNeedsYou')
      : (typeof ev.botName === 'string' && ev.botName) || t('botNeedsYou');
  const body: string = (ev.type === 'bots.notify' ? ev.body : ev.text) ?? '';
  const prefs = state.client?.notify ?? DEFAULT_NOTIFY;
  const target: NotifyTarget | undefined = targetSessionId
    ? { hostId, sessionId: targetSessionId }
    : undefined;
  const tag =
    typeof ev.attentionId === 'string' && ev.attentionId
      ? `attn:${hostId}:${ev.attentionId}`
      : undefined;
  if (!hasAndroidBg() && prefs.enabled && (prefs.when === 'always' || away)) {
    const showPreview = prefs.showPreview ?? true;
    systemNotify(
      showPreview ? title : t('botNeedsYou'),
      showPreview ? body : t('newBotMessageHidden'),
      target,
      tag,
    );
  }
  if (viewingTarget) return;
  const go = botId
    ? {
        label: t('view'),
        run: () => {
          const sid = isChatAttention
            ? findBot(botId, hostId)?.session?.sessionId ?? chatSessionId
            : taskId
              ? findTask(taskId, hostId)?.sessionId ?? taskSessionId
              : null;
          if (sid && sessionInfo(hostId, sid)) {
            requestChatScrollToBottom(skey(hostId, sid));
            navigate({ kind: 'session', hostId, sessionId: sid });
          } else {
            navigate({ kind: 'bot', botId, src: hostId });
          }
        },
      }
    : undefined;
  toast(body ? `${title} · ${body}` : title, 'info', go);
}

function onNotification(hostId: string, method: string, p: any) {
  switch (method) {
    case 'bots.event': {
      const ev = p;
      if (!ev) break;
      if (ev.type === 'bots.changed' || ev.type === 'bots.attention' || ev.type === 'bots.interaction') {
        refreshBots(hostId);
      }
      if (ev.type === 'bots.notify' || ev.type === 'bots.attention') botToast(ev, hostId);
      if (ev.type === 'bots.interaction') interactionNeeded(ev, hostId);
      if (ev.type === 'bots.taskUpgraded') taskUpgraded(ev, hostId);
      break;
    }
    // Desktop apps registered with this daemon (e.g. remote Notes access from mobile/web)
    case 'clients.changed':
      void refreshRemoteDesktopHost(hostId).then(() => {
        void refreshNotesBootstrap();
      });
      break;
    case 'client.event': {
      const ev = p?.event;
      const key = remoteDesktopKey(hostId, p?.clientId);
      // This app's own events arrive directly; on the local daemon they are echoed back
      if (!ev || isOwnDesktopClient(p?.clientId)) break;
      if (ev.type === 'notes.changed') onNotesChanged(key, ev);
      if (ev.type === 'notes.activity') onNotesActivity(ev, key);
      break;
    }
    case 'agents.updating':
    case 'tools.updating':
      setToolJob(hostId, p.agent ?? p.tool, p.job, p.line);
      if (Array.isArray(p.agents)) setHostAgents(hostId, p.agents);
      else if (Array.isArray(p.tools)) setHostTools(hostId, p.tools);
      break;
    case 'agents.updated':
      if (Array.isArray(p?.agents)) setHostAgents(hostId, p.agents);
      break;
    case 'acp.agentsUpdated':
      if (Array.isArray(p?.agents)) setHostAcpAgents(hostId, p.agents);
      break;
    case 'accounts.updated':
      redetectAgents(hostId).catch(() => {});
      for (const fn of accountListeners) fn(hostId, (p?.agent ?? p?.tool) as AgentId | undefined);
      break;
    case 'browser.frame':
    case 'browser.status':
      for (const fn of browserViewListeners) fn(hostId, method, p);
      break;
    case 'memory.changed':
      for (const fn of memoryListeners) fn(hostId);
      break;
    case 'review.updated':
      if (p?.sessionId) {
        for (const fn of reviewListeners) fn(hostId, p.sessionId, p.parentSessionId ?? null);
      }
      break;
    case 'console.confirmUpdated':
      for (const fn of consoleConfirmListeners) fn(hostId, p ?? {});
      break;
    case 'session.schedulesUpdated':
      if (p?.sessionId && Array.isArray(p?.schedules)) {
        schedulesUnsupportedHosts.delete(hostId);
        for (const fn of schedulesListeners) fn(hostId, p.sessionId, p.schedules as SessionSchedule[]);
      }
      break;
    case 'agents.accountLogin':
    case 'tools.accountLogin':
      if (p) for (const fn of loginListeners) fn(hostId, p as AccountLoginUpdate);
      break;
    case 'session.updated': {
      upsertSession(hostId, p);
      for (const fn of sessionUpdatedListeners) fn(hostId, p);
      const updKey = skey(hostId, p.id);
      const updData = sessionData.get(updKey);
      if (updData && invalidateStaleLivePlaceholder(updData, p)) {
        bump(updKey);
      }
      reconcileActiveStreamWithInfo(hostId, p);
      if (
        (p.status === 'idle' || p.status === 'exited' || p.status === 'error') &&
        updData?.loaded
      ) {
        schedulePersistSessionCache(hostId, p.id, false);
      }
      break;
    }
    case 'session.removed':
      evictSession(hostId, p.sessionId);
      deleteSessionDiskCache(hostId, p.sessionId);
      setState((s) => ({
        sessions: { ...s.sessions, [hostId]: (s.sessions[hostId] ?? []).filter((x) => x.id !== p.sessionId) },
      }));
      handleSessionsRemoved(hostId, [p.sessionId]);
      break;
    case 'sidebar.orderUpdated': {
      sidebarOrderSync.onNotification(hostId, p);
      break;
    }
    case 'session.event': {
      const key = skey(hostId, p.sessionId);
      const d = sessionData.get(key);
      if (!d || (!d.subscribed && !isSessionActive(key))) {
        maybeUnsubscribeOrphan(hostId, p.sessionId);
        break;
      }
      const prevContiguous = d.contiguousSeq;
      const { gapDetected } = addEvents(key, [p.event]);
      if (!gapDetected && d.subscribed && d.contiguousSeq > prevContiguous && d.syncError !== null) {
        d.syncError = null;
        bump(key);
      }
      if (
        d.loaded &&
        (p.event?.kind === 'turn_end' ||
          (p.event?.kind === 'status' &&
            (p.event.status === 'idle' || p.event.status === 'exited' || p.event.status === 'error')))
      ) {
        schedulePersistSessionCache(hostId, p.sessionId, false);
      }
      const gapPlan = planGapCatchUp({
        gapDetected,
        active: isSessionActive(key),
        now: Date.now(),
        lastCatchAt: lastCatch.get(key) ?? 0,
      });
      if (gapPlan.action === 'now') {
        void catchUp(hostId, p.sessionId);
      } else if (gapPlan.action === 'delay') {
        scheduleCatchUpTimer(hostId, p.sessionId, gapPlan.delayMs, d.maxSeq, 'gap');
      }
      break;
    }
    case 'session.backlog': {
      const key = skey(hostId, p.sessionId);
      if (!sessionData.has(key) || !isSessionActive(key)) {
        if (p.info) upsertSnapshotInfo(hostId, p.info);
        cancelInactiveCleanup(key);
        if (sessionData.has(key)) {
          releaseInactiveStream(key, true, true);
        } else {
          unsubscribeRemote(hostId, p.sessionId);
        }
        break;
      }
      unsubQueue.clearSession(hostId, p.sessionId);
      cancelCatchUpTimer(key);
      recordHostServerNow(hostId, p.serverNow);
      const d = getSession(key);
      const wasSubscribed = d.subscribed;
      const wasLoaded = d.loaded;
      const prevContiguous = d.contiguousSeq;
      const clearHistoryBeforeApply = !!p.reset;
      if (clearHistoryBeforeApply) {
        d.hasMore = !!p.hasMore;
        d.userMessages = [];
        d.userMessagesLoaded = !d.hasMore;
      }
      const sinceSeq = typeof p.sinceSeq === 'number' ? p.sinceSeq : 0;
      const snap = addSnapshotEvents(key, p.events ?? [], {
        authoritative: true,
        sinceSeq,
        reset: !!p.reset,
        clearHistoryBeforeApply,
        live: p.live as LiveStreamSnapshot | undefined,
        infoStatus: p.info?.status,
        infoLastSeq: p.info?.lastSeq,
      });
      if (p.terminal !== undefined) writeTerm(key, b64(p.terminal), true);
      if (p.reset || sinceSeq === 0 || (prevContiguous > 0 && sinceSeq <= prevContiguous)) {
        d.loaded = true;
      }
      if (clearHistoryBeforeApply) {
        if (!d.hasMore) {
          d.userMessagesLoaded = true;
        } else {
          loadUserMessages(hostId, p.sessionId).catch(() => {});
        }
      }
      d.subscribed = true;
      d.syncError = null;
      if (p.info) {
        upsertSnapshotInfo(hostId, p.info);
        const latestInfo = sessionInfo(hostId, p.sessionId) ?? p.info;
        reconcileActiveStreamWithInfo(hostId, latestInfo);
      }
      if ((p.reset || !wasSubscribed || (!wasLoaded && d.loaded)) && !snap.changed) bump(key);
      if (d.loaded && ((p.events?.length ?? 0) > 0 || p.reset)) {
        schedulePersistSessionCache(hostId, p.sessionId, true);
      }
      break;
    }
    case 'pty.output': {
      const key = skey(hostId, p.sessionId);
      const d = sessionData.get(key);
      if (!d || (!d.subscribed && !isSessionActive(key))) {
        maybeUnsubscribeOrphan(hostId, p.sessionId);
        break;
      }
      writeTerm(key, b64(p.data), false);
      break;
    }
    case 'notify': {
      const prefs = state.client?.notify ?? DEFAULT_NOTIFY;
      const v = state.view;
      const sess = sessionInfo(hostId, p.sessionId);
      if (p.kind !== 'permission' && sess && suppressesCompletionNotice(sess)) {
        break;
      }
      const parentId = sess?.parentId ?? (typeof p.parentId === 'string' && p.parentId ? p.parentId : undefined);
      const isReview = !!(sess?.review ?? p.review);
      const sideChat = !!(sess?.sideChat ?? p.sideChat ?? isReview);
      const viewingParent = v.kind === 'session' && v.hostId === hostId && !!parentId && v.sessionId === parentId;
      const viewingStandaloneSide = sideChat && !parentId && isChildSessionVisible(hostId, p.sessionId);
      const viewingCompareOrEmbedded = isChildSessionVisible(hostId, p.sessionId);
      const viewing =
        viewingStandaloneSide ||
        viewingCompareOrEmbedded ||
        (v.kind === 'session' &&
          v.hostId === hostId &&
          (v.sessionId === p.sessionId || (viewingParent && isChildSessionVisible(hostId, p.sessionId))));
      // A window behind others (covered, minimized) also counts as not watching, hence hasFocus rather than just hidden
      const away = document.hidden || !document.hasFocus() || !viewing;
      const want = p.kind === 'permission' ? prefs.onPermission : prefs.onTurnEnd;
      let title: string = trErr(p.title ?? '', p.titleDetail);
      let body: string = trErr(p.body || '', p.bodyDetail);
      if (p.kind === 'rate_limit' && p.limit) {
        // Usage limit: built here so it follows this device's language
        const at: number | null = p.limit.resumeAt ?? null;
        title = t('usageLimitReached', { name: p.limit.name });
        body = [
          sess?.title,
          at
            ? t('continuesAutomaticallyAt', { v: fmtAt(at) })
            : p.limit.probing
              ? t('continuesAutomaticallyOnceTheLimit')
              : t('wonTContinueAutomatically'),
        ]
          .filter(Boolean)
          .join(' · ');
      }
      const target: NotifyTarget = {
        hostId,
        sessionId: p.sessionId,
        ...(parentId ? { parentId } : {}),
        ...(sideChat ? { sideChat: true } : {}),
      };
      const showPreview = prefs.showPreview ?? true;
      const hostName = state.hosts.find((h) => h.config.id === hostId)?.config.name;
      const sysTitle = showPreview ? title : hostName || 'Yi Console';
      const sysBody = showPreview
        ? body
        : p.kind === 'permission'
          ? t('newPermissionHidden')
          : p.kind === 'rate_limit'
            ? t('usageLimitHidden')
            : t('newReplyHidden');
      if (!hasAndroidBg() && prefs.enabled && want && (prefs.when === 'always' || away)) {
        systemNotify(sysTitle, sysBody, target);
      }
      // In-app toast: remind the user when they're in another session (review side chats stay quiet while viewing their parent session)
      if (!viewing && !(isReview && viewingParent)) {
        toast(title, 'info', {
          label: t('view'),
          run: () => openSessionTarget(target),
        });
      }
      break;
    }
  }
}
