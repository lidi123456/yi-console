/** Max parked FilePanel temporary webviews retained in memory before LRU eviction. */
export const FILE_PANEL_POOL = 5;

/** Safety cap for parked resident Browser Session webviews (LRU eviction) to avoid unbounded RAM growth. */
export const RESIDENT_POOL = 16;

/** Close parked hidden FilePanel WebView2 instances automatically after 10 minutes of inactivity. */
export const PARKED_TTL_MS = 10 * 60_000;

export type TimerHandle = ReturnType<typeof setTimeout>;

export interface NativeWebPoolOptions<T extends { label: string }> {
  filePanelMax?: number;
  residentMax?: number;
  ttlMs?: number;
  onEvict: (entry: T, key: string) => void;
  setTimer?: (fn: () => void, ms: number) => TimerHandle;
  clearTimer?: (handle: TimerHandle) => void;
}

interface PoolRecord<T> {
  entry: T;
  idleTimer?: TimerHandle;
}

export interface NativeWebPool<T extends { label: string }> {
  /** Park a hidden webview in either the resident Browser Session pool or the bounded FilePanel pool. */
  park(key: string, entry: T, resident: boolean): void;
  /** Take over a parked webview by key from either pool (canceling any pending idle timer). */
  take(key: string): T | undefined;
  /** Evict and return a parked webview by its backend label across both pools (e.g. after ProcessFailed). */
  evictByLabel(label: string): T | undefined;
  /** Evict every parked webview whose key satisfies `predicate` across both pools. */
  closeMatching(predicate: (key: string) => boolean): number;
  /** Evict previously open keys that are no longer open in any panel across both pools. */
  closeClosedTabs(beforeKeys: Iterable<string>, isStillOpen: (key: string) => boolean): number;
  /** Check whether `key` is currently parked in either pool. */
  has(key: string): boolean;
  /** Current parked counts per pool (for diagnostics and tests). */
  sizes(): { resident: number; transient: number };
  /** Clear all timers and entries; optionally invoke `onEvict` for each entry. */
  clearAll(evict?: boolean): void;
}

export interface BrowserSessionSyncInfo {
  id: string;
  tool?: string;
  browser?: {
    engine?: string;
    profileId?: string;
  } | null;
}

/** Parse `{ sessionId, profileId }` from a standalone Browser Session pool key (`bs:<hostId>:<sessionId>:<profileId>:<tabId>`). */
export function parseBrowserSessionPoolKey(
  poolKey: string,
  hostId: string,
): { sessionId: string; profileId: string } | null {
  const prefix = `bs:${hostId}:`;
  if (!poolKey.startsWith(prefix)) return null;
  const rest = poolKey.slice(prefix.length);
  const sep1 = rest.indexOf(':');
  if (sep1 <= 0) return null;
  const sessionId = rest.slice(0, sep1);
  const afterSid = rest.slice(sep1 + 1);
  const sep2 = afterSid.indexOf(':');
  const profileId = sep2 > 0 ? afterSid.slice(0, sep2) : afterSid;
  if (!profileId) return null;
  return { sessionId, profileId };
}

/** Extract the session ID from a standalone Browser Session pool key (`bs:<hostId>:<sessionId>:<profileId>:<tabId>`). */
export function browserSessionIdFromPoolKey(poolKey: string, hostId: string): string | null {
  return parseBrowserSessionPoolKey(poolKey, hostId)?.sessionId ?? null;
}

/**
 * True if a parked Browser Session native pool key is invalidated by an updated session record
 * (e.g. another client switched the session to CDP or changed its container profile).
 */
export function shouldCloseBrowserPoolKeyForSession(
  poolKey: string,
  hostId: string,
  session: BrowserSessionSyncInfo,
): boolean {
  const parsed = parseBrowserSessionPoolKey(poolKey, hostId);
  if (!parsed || parsed.sessionId !== session.id) return false;
  if (session.tool !== 'browser') return true;
  if (session.browser?.engine !== 'native') return true;
  if (session.browser?.profileId && session.browser.profileId !== parsed.profileId) return true;
  return false;
}

/**
 * True if a parked Browser Session native pool key is invalidated when reconciling against a full host `session.list`
 * (session deleted while offline, switched away from native engine, or switched to a different container profile).
 */
export function shouldCloseBrowserPoolKeyOnSync(
  poolKey: string,
  hostId: string,
  sessionsById: ReadonlyMap<string, BrowserSessionSyncInfo>,
): boolean {
  const parsed = parseBrowserSessionPoolKey(poolKey, hostId);
  if (!parsed) return false;
  const info = sessionsById.get(parsed.sessionId);
  if (!info) return true;
  return shouldCloseBrowserPoolKeyForSession(poolKey, hostId, info);
}

/**
 * Manages two isolated parked WebView2 pools:
 * - `resident`: standalone Browser Session tabs — no idle TTL, generous LRU safety cap (`RESIDENT_POOL`).
 * - `transient`: FilePanel web tabs — bounded LRU cap (`FILE_PANEL_POOL`) plus idle TTL (`PARKED_TTL_MS`).
 */
export function createNativeWebPool<T extends { label: string }>(
  opts: NativeWebPoolOptions<T>,
): NativeWebPool<T> {
  const filePanelMax = opts.filePanelMax ?? FILE_PANEL_POOL;
  const residentMax = opts.residentMax ?? RESIDENT_POOL;
  const ttlMs = opts.ttlMs ?? PARKED_TTL_MS;
  const schedule = opts.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
  const cancel = opts.clearTimer ?? ((h) => clearTimeout(h));
  const residentPool = new Map<string, PoolRecord<T>>();
  const transientPool = new Map<string, PoolRecord<T>>();

  const clearRecordTimer = (rec: PoolRecord<T>) => {
    if (rec.idleTimer !== undefined) {
      cancel(rec.idleTimer);
      rec.idleTimer = undefined;
    }
  };

  const removeFromPool = (map: Map<string, PoolRecord<T>>, key: string): PoolRecord<T> | undefined => {
    const rec = map.get(key);
    if (!rec) return undefined;
    clearRecordTimer(rec);
    map.delete(key);
    return rec;
  };

  const removeAny = (key: string): PoolRecord<T> | undefined =>
    removeFromPool(residentPool, key) ?? removeFromPool(transientPool, key);

  return {
    park(key, entry, resident) {
      const old = removeAny(key);
      if (old && old.entry.label !== entry.label) {
        opts.onEvict(old.entry, key);
      }
      if (resident) {
        residentPool.set(key, { entry });
        while (residentPool.size > residentMax) {
          const oldest = residentPool.entries().next().value as [string, PoolRecord<T>] | undefined;
          if (!oldest) break;
          const [ok, rec] = oldest;
          clearRecordTimer(rec);
          residentPool.delete(ok);
          opts.onEvict(rec.entry, ok);
        }
        return;
      }

      const rec: PoolRecord<T> = { entry };
      if (ttlMs > 0) {
        rec.idleTimer = schedule(() => {
          if (transientPool.get(key) !== rec) return;
          rec.idleTimer = undefined;
          transientPool.delete(key);
          opts.onEvict(rec.entry, key);
        }, ttlMs);
      }
      transientPool.set(key, rec);
      while (transientPool.size > filePanelMax) {
        const oldest = transientPool.entries().next().value as [string, PoolRecord<T>] | undefined;
        if (!oldest) break;
        const [ok, oldRec] = oldest;
        clearRecordTimer(oldRec);
        transientPool.delete(ok);
        opts.onEvict(oldRec.entry, ok);
      }
    },

    take(key) {
      return removeAny(key)?.entry;
    },

    evictByLabel(label) {
      for (const map of [residentPool, transientPool]) {
        for (const [k, rec] of [...map.entries()]) {
          if (rec.entry.label === label) {
            clearRecordTimer(rec);
            map.delete(k);
            opts.onEvict(rec.entry, k);
            return rec.entry;
          }
        }
      }
      return undefined;
    },

    closeMatching(predicate) {
      let closed = 0;
      for (const map of [residentPool, transientPool]) {
        for (const [k, rec] of [...map.entries()]) {
          if (!predicate(k)) continue;
          clearRecordTimer(rec);
          map.delete(k);
          opts.onEvict(rec.entry, k);
          closed++;
        }
      }
      return closed;
    },

    closeClosedTabs(beforeKeys, isStillOpen) {
      let closed = 0;
      for (const k of beforeKeys) {
        if (isStillOpen(k)) continue;
        const rec = removeAny(k);
        if (rec) {
          opts.onEvict(rec.entry, k);
          closed++;
        }
      }
      return closed;
    },

    has(key) {
      return residentPool.has(key) || transientPool.has(key);
    },

    sizes() {
      return { resident: residentPool.size, transient: transientPool.size };
    },

    clearAll(evict = false) {
      for (const map of [residentPool, transientPool]) {
        for (const [k, rec] of [...map.entries()]) {
          clearRecordTimer(rec);
          map.delete(k);
          if (evict) opts.onEvict(rec.entry, k);
        }
      }
    },
  };
}
