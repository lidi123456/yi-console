import type { BrowserCookie } from './types.ts';

/** Canonical uniqueness key matching RFC 6265 + CHIPS partitionKey semantics (preserves leading `.` vs host-only). */
export function cookieSyncKey(c: Pick<BrowserCookie, 'domain' | 'path' | 'name' | 'partitionKey'>): string {
  const pk = c.partitionKey !== undefined && c.partitionKey !== null ? JSON.stringify(c.partitionKey) : '';
  return `${c.domain}|${c.path || '/'}|${c.name}|${pk}`;
}

/** In-memory content fingerprint used to detect newly added or updated cookies without persisting raw values. */
export function cookieSyncFingerprint(
  c: Pick<BrowserCookie, 'value' | 'expires' | 'httpOnly' | 'secure' | 'sameSite'>,
): string {
  return `${c.value}\0${c.expires ?? ''}\0${c.httpOnly ? 1 : 0}\0${c.secure ? 1 : 0}\0${c.sameSite ?? ''}`;
}

export function buildCookieSyncSnapshot(cookies: readonly BrowserCookie[]): Map<string, string> {
  const map = new Map<string, string>();
  for (const c of cookies) {
    map.set(cookieSyncKey(c), cookieSyncFingerprint(c));
  }
  return map;
}

/**
 * Compute only cookies that are new or changed relative to `prevSnapshot`.
 * When `prevSnapshot` is absent, returns the full list so the initial sync seeds every cookie.
 */
export function diffChangedCookies(
  prevSnapshot: ReadonlyMap<string, string> | undefined,
  currentCookies: readonly BrowserCookie[],
): { changed: BrowserCookie[]; nextSnapshot: Map<string, string> } {
  const nextSnapshot = buildCookieSyncSnapshot(currentCookies);
  if (!prevSnapshot) {
    return { changed: [...currentCookies], nextSnapshot };
  }
  const changed: BrowserCookie[] = [];
  for (const c of currentCookies) {
    const key = cookieSyncKey(c);
    if (prevSnapshot.get(key) !== nextSnapshot.get(key)) {
      changed.push(c);
    }
  }
  return { changed, nextSnapshot };
}

export type AutoSyncDecision = 'skip' | 'dirty' | 'live_webview' | 'disk_newer';

/**
 * Decide whether an automatic pre-open WebView2 -> CDP sync should run for a profile.
 * - `dirty`: live WebView2 loaded a page or mutated cookies since the last sync -> sync now.
 * - `live_webview`: an active WebView2 instance holds this profile in memory -> read directly from memory
 *   (no temp WebView2 spawn) and delta-diff so SPA/XHR logins and session cookies are never missed.
 * - `disk_newer`: no live WebView2, and on-disk Cookies DB mtime is newer than our last sync -> sync now.
 * - `skip`: no live WebView2 and disk mtime unchanged -> avoid spawning a temp WebView2 and preserve CDP cookies.
 */
export function shouldAutoSyncNativeToCdp(opts: {
  isDirty: boolean;
  hasLiveWebview: boolean;
  diskMtimeMs: number;
  lastSyncedMtimeMs: number;
}): AutoSyncDecision {
  if (opts.isDirty) return 'dirty';
  if (opts.hasLiveWebview) return 'live_webview';
  if (opts.diskMtimeMs > 0 && opts.diskMtimeMs > opts.lastSyncedMtimeMs) return 'disk_newer';
  return 'skip';
}

interface SyncKeyEntry {
  dirtyGen: number;
  syncedDirtyGen: number;
  resetEpoch: number;
  snapshot?: Map<string, string>;
}

/**
 * Pure generation/epoch state tracker guarding WebView2 <-> CDP cookie sync against:
 * 1. In-flight syncs erasing a newer `dirty` signal produced while awaiting RPCs (`dirtyGen` > `readDirtyGen`).
 * 2. In-flight/queued syncs resurrecting cleared cookies or deleted containers (`resetEpoch` mismatch).
 */
export function createNativeSyncTracker() {
  const map = new Map<string, SyncKeyEntry>();

  const ensure = (key: string): SyncKeyEntry => {
    let e = map.get(key);
    if (!e) {
      e = { dirtyGen: 0, syncedDirtyGen: 0, resetEpoch: 0 };
      map.set(key, e);
    }
    return e;
  };

  return {
    markDirty(key: string): number {
      const e = ensure(key);
      e.dirtyGen += 1;
      return e.dirtyGen;
    },
    markReset(key: string): number {
      const e = ensure(key);
      e.resetEpoch += 1;
      e.syncedDirtyGen = e.dirtyGen;
      e.snapshot = undefined;
      return e.resetEpoch;
    },
    getDirtyGen(key: string): number {
      return map.get(key)?.dirtyGen ?? 0;
    },
    getResetEpoch(key: string): number {
      return map.get(key)?.resetEpoch ?? 0;
    },
    isDirty(key: string): boolean {
      const e = map.get(key);
      return !!e && e.dirtyGen > e.syncedDirtyGen;
    },
    getSnapshot(key: string): ReadonlyMap<string, string> | undefined {
      return map.get(key)?.snapshot;
    },
    /**
     * Commit a completed sync or baseline refresh.
     * Returns `false` and makes no changes if `resetEpoch` advanced while the operation was in flight.
     */
    commitSync(
      key: string,
      opts: { expectedEpoch: number; readDirtyGen: number; nextSnapshot: Map<string, string> },
    ): boolean {
      const e = ensure(key);
      if (e.resetEpoch !== opts.expectedEpoch) return false;
      e.snapshot = opts.nextSnapshot;
      if (opts.readDirtyGen > e.syncedDirtyGen) {
        e.syncedDirtyGen = opts.readDirtyGen;
      }
      return true;
    },
  };
}
