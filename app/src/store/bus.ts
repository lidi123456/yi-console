import { rpc } from '../transport';
import { createBotNotifyDeduper } from '../botNotify';
import type { AccountLoginUpdate, AgentId, SessionInfo, SessionSchedule, Snippet } from '../types';

export const sessionEvictListeners = new Set<(hostId: string, sid: string) => void>();
export const hostEvictListeners = new Set<(hostId: string) => void>();
export const sessionUpdatedListeners = new Set<(hostId: string, info: SessionInfo) => void>();
export const hostSessionsSyncedListeners = new Set<(hostId: string, sessions: readonly SessionInfo[]) => void>();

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

export const accountListeners = new Set<(hostId: string, tool?: AgentId) => void>();
export const loginListeners = new Set<(hostId: string, upd: AccountLoginUpdate) => void>();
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
export const browserViewListeners = new Set<(hostId: string, method: string, p: any) => void>();
export function onBrowserView(fn: (hostId: string, method: string, p: any) => void): () => void {
  browserViewListeners.add(fn);
  return () => browserViewListeners.delete(fn);
}

/** Host personal memories or pending proposals changed (`memory.changed`) */
export const memoryListeners = new Set<(hostId: string) => void>();
export function onMemoryChanged(fn: (hostId: string) => void): () => void {
  memoryListeners.add(fn);
  return () => memoryListeners.delete(fn);
}

/** Backend review findings or dispositions changed (`review.updated`) */
export const reviewListeners = new Set<(hostId: string, reviewSessionId: string, parentSessionId?: string | null) => void>();
export function onReviewUpdated(fn: (hostId: string, reviewSessionId: string, parentSessionId?: string | null) => void): () => void {
  reviewListeners.add(fn);
  return () => reviewListeners.delete(fn);
}

/** Pending L2 Confirm `yi_console` action changed (`console.confirmUpdated`) */
export const consoleConfirmListeners = new Set<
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
export const schedulesListeners = new Set<
  (hostId: string, sessionId: string, schedules: SessionSchedule[]) => void
>();
export function onSchedulesUpdated(
  fn: (hostId: string, sessionId: string, schedules: SessionSchedule[]) => void,
): () => void {
  schedulesListeners.add(fn);
  return () => schedulesListeners.delete(fn);
}

/** Hosts whose daemon returned `METHOD_NOT_FOUND` for `session.schedules.*` (cleared on reconnect) */
export const schedulesUnsupportedHosts = new Set<string>();
export function isSchedulesUnsupported(hostId: string): boolean {
  return schedulesUnsupportedHosts.has(hostId);
}
export function markSchedulesUnsupported(hostId: string): void {
  schedulesUnsupportedHosts.add(hostId);
}

/** Prompt snippets from host settings, cached per host */
export const snippetCache = new Map<string, Promise<Snippet[]>>();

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

export const upgradeHostSeq = new Map<string, number>();

export const botNotifyDeduper = createBotNotifyDeduper();

/** Coalescing window (ms) for high-frequency streaming text/thinking delta notifications (matches Tauri hub_events.rs). */
export const LIVE_DELTA_COALESCE_MS = 32;

export interface DeltaCoalescerOptions {
  windowMs?: number;
  now?: () => number;
  setTimer?: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimer?: (handle: ReturnType<typeof setTimeout>) => void;
}

export interface DeltaCoalescer {
  /** Schedule a coalesced notification for `key` (leading edge immediate when idle >= windowMs, trailing coalesced to windowMs). */
  schedule(key: string): void;
  /** Cancel any pending coalesced timer for `key` and reset its coalescing window. Returns true if an unnotified trailing update was pending. */
  cancel(key: string): boolean;
  /** Cancel all pending timers whose keys start with `prefix`. Returns count of keys that had unnotified pending updates. */
  cancelPrefix(prefix: string): number;
  /** Cancel all pending timers across all keys. */
  cancelAll(): void;
  /** True when `key` currently has an unnotified trailing update waiting on a timer. */
  hasPending(key: string): boolean;
}

/**
 * Leading+trailing coalescer keyed by session key.
 * Underlying delta state is mutated synchronously before calling `schedule(key)`;
 * only subscriber notification bumps are coalesced to at most once per `windowMs`.
 */
export function createDeltaCoalescer(
  onNotify: (key: string) => void,
  opts?: DeltaCoalescerOptions,
): DeltaCoalescer {
  const windowMs = opts?.windowMs ?? LIVE_DELTA_COALESCE_MS;
  const now = opts?.now ?? Date.now;
  const setTimer = opts?.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
  const clearTimer = opts?.clearTimer ?? ((handle) => clearTimeout(handle));

  interface Entry {
    timer: ReturnType<typeof setTimeout> | null;
    lastNotifyAt: number;
    pending: boolean;
  }

  const entries = new Map<string, Entry>();

  return {
    schedule(key: string) {
      const existing = entries.get(key);
      if (existing && existing.timer !== null) {
        existing.pending = true;
        return;
      }
      const t = now();
      const rawElapsed = existing ? t - existing.lastNotifyAt : windowMs;
      // Guard against backward wall-clock jumps so timers never stall.
      const elapsed = rawElapsed < 0 ? windowMs : rawElapsed;
      if (elapsed >= windowMs) {
        entries.set(key, { timer: null, lastNotifyAt: t, pending: false });
        onNotify(key);
        return;
      }
      const delay = Math.max(1, windowMs - elapsed);
      const entry: Entry = {
        timer: null,
        lastNotifyAt: existing!.lastNotifyAt,
        pending: true,
      };
      entries.set(key, entry);
      const handle = setTimer(() => {
        if (entries.get(key) !== entry) return;
        entry.timer = null;
        entry.pending = false;
        entry.lastNotifyAt = now();
        onNotify(key);
      }, delay);
      if (entries.get(key) === entry && entry.pending) {
        entry.timer = handle;
      }
    },

    cancel(key: string): boolean {
      const entry = entries.get(key);
      if (!entry) return false;
      const hadPending = entry.pending;
      if (entry.timer !== null) clearTimer(entry.timer);
      entries.delete(key);
      return hadPending;
    },

    cancelPrefix(prefix: string): number {
      let pendingCount = 0;
      for (const key of [...entries.keys()]) {
        if (!key.startsWith(prefix)) continue;
        const entry = entries.get(key);
        if (!entry) continue;
        if (entry.timer !== null) clearTimer(entry.timer);
        if (entry.pending) pendingCount++;
        entries.delete(key);
      }
      return pendingCount;
    },

    cancelAll(): void {
      for (const entry of entries.values()) {
        if (entry.timer !== null) clearTimer(entry.timer);
      }
      entries.clear();
    },

    hasPending(key: string): boolean {
      return entries.get(key)?.pending === true;
    },
  };
}
