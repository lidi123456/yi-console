import { useCallback, useEffect, useState } from 'react';
import {
  buildCookieSyncSnapshot,
  createNativeSyncTracker,
  diffChangedCookies,
  shouldAutoSyncNativeToCdp,
} from './browserCookieSync';
import {
  NATIVE_WEB,
  nativeCookiesImport,
  nativeCookiesList,
  nativeProfileCookiesImport,
  nativeProfileCookiesList,
  nativeProfileCookiesState,
  nativeProfileStorageId,
} from './components/NativeWeb';
import { isLocalHostId } from './store';
import { onHubEvent, rpc } from './transport';
import type { BrowserCookie, BrowserProfileView, SessionInfo } from './types';
import { lsGet, lsSet } from './util';
import {
  AI_PREFIX,
  buildUniqueWebTabKey,
  buildWebTabKey,
  createPanelCdpViewRegistry,
  parseWebTab,
  resolveBareWebTabKey,
  resolveWebProfileChoice,
  shouldSkipPanelCdpOpen,
  WEB_PREFIX,
  type PanelCdpNavState,
  type ParsedWebTab,
  type SavedWebProfileChoice,
} from './webTabKeys';

export const BROWSER_PROFILES_UPDATED = 'yi-console:browser-profiles-updated';
export {
  AI_PREFIX,
  buildUniqueWebTabKey,
  buildWebTabKey,
  createPanelCdpViewRegistry,
  parseWebTab,
  resolveBareWebTabKey,
  resolveWebProfileChoice,
  shouldSkipPanelCdpOpen,
  WEB_PREFIX,
  type PanelCdpNavState,
  type ParsedWebTab,
};

// ---------- Host Profile Cache & Live Subscription ----------

const profilesCache = new Map<string, BrowserProfileView[]>();
const profilesInFlight = new Map<string, Promise<BrowserProfileView[]>>();
const profileCacheListeners = new Set<(hostId: string) => void>();

function emitProfilesCacheChanged(hostId: string) {
  for (const fn of profileCacheListeners) fn(hostId);
}

if (typeof window !== 'undefined') {
  window.addEventListener(BROWSER_PROFILES_UPDATED, (ev) => {
    const hid = (ev as CustomEvent<{ hostId?: string }>).detail?.hostId;
    if (hid) {
      void refreshBrowserProfiles(hid);
    } else {
      for (const h of profilesCache.keys()) void refreshBrowserProfiles(h);
    }
  });
}

export function getCachedBrowserProfiles(hostId: string): BrowserProfileView[] {
  return profilesCache.get(hostId) ?? [];
}

export function getCachedBrowserProfile(hostId: string, profileId: string | null | undefined): BrowserProfileView | undefined {
  if (!profileId) return undefined;
  return profilesCache.get(hostId)?.find((p) => p.id === profileId);
}

export async function refreshBrowserProfiles(hostId: string): Promise<BrowserProfileView[]> {
  const existing = profilesInFlight.get(hostId);
  if (existing) return existing;
  const p = rpc<BrowserProfileView[]>(hostId, 'browser.profiles.list')
    .then((list) => {
      const arr = Array.isArray(list) ? list : [];
      profilesCache.set(hostId, arr);
      emitProfilesCacheChanged(hostId);
      return arr;
    })
    .finally(() => {
      if (profilesInFlight.get(hostId) === p) profilesInFlight.delete(hostId);
    });
  profilesInFlight.set(hostId, p);
  return p;
}

export function useBrowserProfiles(hostId: string, connected = true): {
  profiles: BrowserProfileView[];
  defaultProfile: BrowserProfileView | undefined;
  reload: () => Promise<BrowserProfileView[]>;
} {
  const [profiles, setProfiles] = useState<BrowserProfileView[]>(() => getCachedBrowserProfiles(hostId));

  useEffect(() => {
    setProfiles(getCachedBrowserProfiles(hostId));
    const onCache = (hid: string) => {
      if (hid === hostId) setProfiles(getCachedBrowserProfiles(hostId));
    };
    profileCacheListeners.add(onCache);
    if (connected) {
      void refreshBrowserProfiles(hostId).catch(() => {});
    }
    return () => {
      profileCacheListeners.delete(onCache);
    };
  }, [hostId, connected]);

  const reload = useCallback(() => refreshBrowserProfiles(hostId), [hostId]);
  const defaultProfile = profiles.find((p) => p.isDefault);
  return { profiles, defaultProfile, reload };
}

// ---------- Per-Session File Panel Web Profile Choice ----------

function sessionChoiceStorageKey(sessionKey: string): string {
  return `wp-web-prof-${sessionKey}`;
}

/**
 * Record the user's explicit Profile choice in this session's File Panel (`''` = explicit "No Profile / Lightweight").
 */
export function recordSessionWebProfileChoice(sessionKey: string, profileId: string): void {
  if (!sessionKey) return;
  lsSet(sessionChoiceStorageKey(sessionKey), {
    chosen: true,
    profileId: profileId.trim(),
  } satisfies SavedWebProfileChoice);
}

/**
 * Resolve the initial Profile ID for a newly opened File Panel `web:` tab:
 * 1. If the user already selected a Profile (or explicitly selected `''` lightweight mode) in this session, reuse it (falling back if deleted);
 * 2. Otherwise, if the host has a Default Profile (`isDefault: true`), bind to that Default Profile;
 * 3. Otherwise, return `''` ("No Profile / Lightweight Default").
 */
export function resolveSessionWebProfileId(
  hostId: string,
  sessionKey: string,
  profilesOverride?: readonly BrowserProfileView[],
): string {
  const profiles = profilesOverride ?? getCachedBrowserProfiles(hostId);
  const saved = sessionKey ? lsGet<SavedWebProfileChoice | null>(sessionChoiceStorageKey(sessionKey), null) : null;
  return resolveWebProfileChoice(saved, profiles);
}

// ---------- File Panel CDP View Registry (`fpweb-<id>`) ----------

const panelCdpViews = createPanelCdpViewRegistry({
  onStop: (hostId, viewSid) => {
    void rpc(hostId, 'session.browserUse', { sessionId: viewSid, action: 'stop' }).catch(() => {});
  },
});

export function acquirePanelCdpViewSid(hostId: string, viewIdent: string, currentTabKey: string): string {
  return panelCdpViews.acquire(hostId, viewIdent, currentTabKey);
}

export function updatePanelCdpTabKey(hostId: string, viewIdent: string, nextTabKey: string): void {
  panelCdpViews.updateTabKey(hostId, viewIdent, nextTabKey);
}

export function getPanelCdpNavState(hostId: string, viewSid: string): PanelCdpNavState | undefined {
  return panelCdpViews.getNavState(hostId, viewSid);
}

export function recordPanelCdpNavState(hostId: string, viewSid: string, patch: Partial<PanelCdpNavState>): void {
  panelCdpViews.recordNavState(hostId, viewSid, patch);
}

export function releasePanelCdpViewByIdent(hostId: string, viewIdent: string): void {
  panelCdpViews.releaseByIdent(hostId, viewIdent);
}

export function cleanupClosedWebTab(hostId: string, closedTabKey: string): void {
  panelCdpViews.cleanupClosedTab(hostId, closedTabKey);
}

// ---------- Local Windows Native WebView2 <-> Host Chrome CDP Cookie Sync ----------

const NATIVE_SYNC_MTIME_STORAGE_KEY = 'bp-native-cdp-mtime';
const nativeSyncTail = new Map<string, Promise<number>>();
const nativeSyncTracker = createNativeSyncTracker();
const nativeProactiveTimers = new Map<string, number>();

function syncStateKey(hostId: string, profileId: string): string {
  return `${hostId}|${profileId}`;
}

function readSyncedMtimeMap(): Record<string, number> {
  const raw = lsGet<Record<string, number> | null>(NATIVE_SYNC_MTIME_STORAGE_KEY, null);
  return raw && typeof raw === 'object' ? raw : {};
}

function getLastSyncedNativeMtime(profileId: string): number {
  const v = readSyncedMtimeMap()[profileId];
  return typeof v === 'number' && Number.isFinite(v) && v > 0 ? v : 0;
}

function setLastSyncedNativeMtime(profileId: string, mtimeMs: number): void {
  const cur = readSyncedMtimeMap();
  if (mtimeMs <= 0) {
    if (!(profileId in cur)) return;
    delete cur[profileId];
  } else if (cur[profileId] === mtimeMs) {
    return;
  } else {
    cur[profileId] = mtimeMs;
  }
  lsSet(NATIVE_SYNC_MTIME_STORAGE_KEY, cur);
}

function enqueueProfileSync(key: string, fn: () => Promise<number>): Promise<number> {
  const prev = nativeSyncTail.get(key) ?? Promise.resolve(0);
  const next = prev.catch(() => 0).then(fn);
  nativeSyncTail.set(key, next);
  void next.finally(() => {
    if (nativeSyncTail.get(key) === next) nativeSyncTail.delete(key);
  });
  return next;
}

function cancelProactiveTimer(key: string): void {
  const t = nativeProactiveTimers.get(key);
  if (t !== undefined) {
    window.clearTimeout(t);
    nativeProactiveTimers.delete(key);
  }
}

async function readNativeProfileStateSafe(storageId: string): Promise<{ mtimeMs: number; hasLiveWebview: boolean }> {
  return nativeProfileCookiesState(storageId).catch(() => ({ mtimeMs: 0, hasLiveWebview: false }));
}

export function resetNativeSyncState(hostId: string, profileId: string): void {
  if (!profileId) return;
  const k = syncStateKey(hostId, profileId);
  cancelProactiveTimer(k);
  nativeSyncTracker.markReset(k);
  setLastSyncedNativeMtime(profileId, 0);
}

/** Wait for any already-in-flight sync task on `(hostId, profileId)` to settle (e.g. before clear/delete RPCs). */
export async function drainNativeSync(hostId: string, profileId: string): Promise<void> {
  if (!profileId) return;
  const pending = nativeSyncTail.get(syncStateKey(hostId, profileId));
  if (pending) await pending.catch(() => {});
}

export async function recordNativeToCdpSyncSnapshot(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  cookies: readonly BrowserCookie[],
  beforeMtimeMs = 0,
): Promise<void> {
  if (!NATIVE_WEB || !isLocalHost || !profileId) return;
  const k = syncStateKey(hostId, profileId);
  const epochAtCall = nativeSyncTracker.getResetEpoch(k);
  const dirtyGenAtCall = nativeSyncTracker.getDirtyGen(k);
  cancelProactiveTimer(k);
  await enqueueProfileSync(k, async () => {
    if (nativeSyncTracker.getResetEpoch(k) !== epochAtCall) return 0;
    const storageId = nativeProfileStorageId(hostId, true, profileId);
    const afterState = await readNativeProfileStateSafe(storageId);
    if (nativeSyncTracker.getResetEpoch(k) !== epochAtCall) return 0;
    const mergedMtime = Math.max(beforeMtimeMs, afterState.mtimeMs);
    if (
      nativeSyncTracker.commitSync(k, {
        expectedEpoch: epochAtCall,
        readDirtyGen: dirtyGenAtCall,
        nextSnapshot: buildCookieSyncSnapshot(cookies),
      }) &&
      mergedMtime > 0
    ) {
      setLastSyncedNativeMtime(profileId, mergedMtime);
    }
    return 0;
  });
}

/**
 * Refresh the in-memory snapshot and persisted mtime baseline from WebView2 without pushing to CDP
 * (e.g. right after importing CDP cookies into WebView2 during a `CDP -> Native` engine switch).
 */
export async function refreshNativeSyncBaseline(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  activeNativeLabel?: string,
): Promise<void> {
  if (!NATIVE_WEB || !isLocalHost || !profileId) return;
  const k = syncStateKey(hostId, profileId);
  const epochAtCall = nativeSyncTracker.getResetEpoch(k);
  cancelProactiveTimer(k);
  await enqueueProfileSync(k, async () => {
    try {
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtCall) return 0;
      const storageId = nativeProfileStorageId(hostId, true, profileId);
      const beforeState = await readNativeProfileStateSafe(storageId);
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtCall) return 0;
      const dirtyGenBeforeRead = nativeSyncTracker.getDirtyGen(k);
      const cookies = activeNativeLabel
        ? await nativeCookiesList(activeNativeLabel, true).catch(() => nativeProfileCookiesList(storageId))
        : await nativeProfileCookiesList(storageId);
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtCall) return 0;
      const afterState = await readNativeProfileStateSafe(storageId);
      const mergedMtime = Math.max(beforeState.mtimeMs, afterState.mtimeMs);
      if (
        nativeSyncTracker.commitSync(k, {
          expectedEpoch: epochAtCall,
          readDirtyGen: dirtyGenBeforeRead,
          nextSnapshot: buildCookieSyncSnapshot(cookies),
        }) &&
        mergedMtime > 0
      ) {
        setLastSyncedNativeMtime(profileId, mergedMtime);
      }
      return 0;
    } catch {
      return 0;
    }
  });
}

export async function syncNativeToCdpCookies(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  activeNativeLabel?: string,
  opts?: { force?: boolean; deltaOnly?: boolean },
): Promise<number> {
  if (!NATIVE_WEB || !isLocalHost || !profileId) return 0;
  const k = syncStateKey(hostId, profileId);
  const force = opts?.force ?? true;
  const deltaOnly = opts?.deltaOnly ?? false;
  const epochAtEnqueue = nativeSyncTracker.getResetEpoch(k);
  cancelProactiveTimer(k);
  return enqueueProfileSync(k, async () => {
    try {
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      const storageId = nativeProfileStorageId(hostId, true, profileId);
      const beforeState = await readNativeProfileStateSafe(storageId);
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      const lastMtime = getLastSyncedNativeMtime(profileId);
      const isDirty = nativeSyncTracker.isDirty(k);
      if (!force && !deltaOnly) {
        const decision = shouldAutoSyncNativeToCdp({
          isDirty,
          hasLiveWebview: beforeState.hasLiveWebview || !!activeNativeLabel,
          diskMtimeMs: beforeState.mtimeMs,
          lastSyncedMtimeMs: lastMtime,
        });
        if (decision === 'skip') return 0;
      }
      const dirtyGenBeforeRead = nativeSyncTracker.getDirtyGen(k);
      const cookies = activeNativeLabel
        ? await nativeCookiesList(activeNativeLabel, true).catch(() => nativeProfileCookiesList(storageId))
        : await nativeProfileCookiesList(storageId);
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      // Re-read disk mtime after reading (and after any temporary WebView2 closes/checkpoints SQLite)
      // so we never record a stale pre-read mtime that would trigger endless temp-webview re-opens.
      const afterState = await readNativeProfileStateSafe(storageId);
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      const mergedMtime = Math.max(beforeState.mtimeMs, afterState.mtimeMs);

      const prevSnapshot = nativeSyncTracker.getSnapshot(k);
      const { changed, nextSnapshot } = force
        ? { changed: cookies, nextSnapshot: buildCookieSyncSnapshot(cookies) }
        : diffChangedCookies(prevSnapshot, cookies);

      let imported = 0;
      if (changed.length > 0) {
        if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
        const r = await rpc<{ imported?: number }>(hostId, 'browser.session.cookies', {
          profileId,
          action: 'import',
          cookies: changed,
        });
        if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
        imported = r?.imported ?? changed.length;
      }
      if (
        nativeSyncTracker.commitSync(k, {
          expectedEpoch: epochAtEnqueue,
          readDirtyGen: dirtyGenBeforeRead,
          nextSnapshot,
        }) &&
        mergedMtime > 0
      ) {
        setLastSyncedNativeMtime(profileId, mergedMtime);
      }
      return imported;
    } catch {
      return 0;
    }
  });
}

/**
 * Propagate a single Native WebView2 cookie deletion directly to Host Chrome CDP (or its idle seed/delete files),
 * then refresh the local WebView2 baseline snapshot and mtime.
 */
export async function syncNativeCookieDeleteToCdp(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  cookie: Pick<BrowserCookie, 'name' | 'domain' | 'path' | 'partitionKey'>,
  activeNativeLabel?: string,
): Promise<void> {
  if (!NATIVE_WEB || !isLocalHost || !profileId) return;
  const k = syncStateKey(hostId, profileId);
  const epochAtEnqueue = nativeSyncTracker.getResetEpoch(k);
  cancelProactiveTimer(k);
  await enqueueProfileSync(k, async () => {
    try {
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      await rpc(hostId, 'browser.session.cookies', {
        profileId,
        action: 'delete',
        name: cookie.name,
        domain: cookie.domain,
        path: cookie.path || '/',
        ...(cookie.partitionKey !== undefined && cookie.partitionKey !== null
          ? { partitionKey: cookie.partitionKey }
          : {}),
      });
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      const storageId = nativeProfileStorageId(hostId, true, profileId);
      const beforeState = await readNativeProfileStateSafe(storageId);
      const dirtyGenBeforeRead = nativeSyncTracker.getDirtyGen(k);
      const latestNative = activeNativeLabel
        ? await nativeCookiesList(activeNativeLabel, true).catch(() => nativeProfileCookiesList(storageId))
        : await nativeProfileCookiesList(storageId);
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      const afterState = await readNativeProfileStateSafe(storageId);
      const mergedMtime = Math.max(beforeState.mtimeMs, afterState.mtimeMs);
      if (
        nativeSyncTracker.commitSync(k, {
          expectedEpoch: epochAtEnqueue,
          readDirtyGen: dirtyGenBeforeRead,
          nextSnapshot: buildCookieSyncSnapshot(latestNative),
        }) &&
        mergedMtime > 0
      ) {
        setLastSyncedNativeMtime(profileId, mergedMtime);
      }
      return 0;
    } catch {
      return 0;
    }
  });
}

/**
 * Ensure local Windows WebView2 cookies are synced into Host Chrome CDP before opening/starting a CDP view.
 * - If a live WebView2 holds the profile in memory, reads directly from memory and applies only changed deltas
 *   (catching SPA/XHR logins and session cookies without spawning a temp view or overwriting fresher CDP cookies).
 * - If no live WebView2 exists, skips immediately when disk mtime is unchanged since the last sync.
 */
export async function ensureNativeToCdpCookiesSynced(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  activeNativeLabel?: string,
): Promise<number> {
  return syncNativeToCdpCookies(hostId, isLocalHost, profileId, activeNativeLabel, { force: false });
}

/**
 * Mark a named local WebView2 profile as having fresh activity and schedule a debounced delta sync into CDP
 * (writes `.yi-cookie-seed.json` if Chrome is idle, or pushes directly if Chrome is running), eliminating races
 * when AI tools or CDP tabs later open pages in the same profile.
 */
export function scheduleNativeToCdpDeltaSync(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  activeNativeLabel?: string,
  delayMs = 1200,
): void {
  if (!NATIVE_WEB || !isLocalHost || !profileId) return;
  const k = syncStateKey(hostId, profileId);
  nativeSyncTracker.markDirty(k);
  cancelProactiveTimer(k);
  const run = () => {
    nativeProactiveTimers.delete(k);
    void syncNativeToCdpCookies(hostId, true, profileId, activeNativeLabel, {
      force: false,
      deltaOnly: true,
    });
  };
  if (delayMs <= 0) {
    run();
  } else if (typeof window !== 'undefined') {
    nativeProactiveTimers.set(k, window.setTimeout(run, delayMs));
  }
}

export async function syncCdpToNativeCookies(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  activeNativeLabel?: string,
): Promise<number> {
  if (!NATIVE_WEB || !isLocalHost || !profileId) return 0;
  const k = syncStateKey(hostId, profileId);
  const epochAtEnqueue = nativeSyncTracker.getResetEpoch(k);
  cancelProactiveTimer(k);
  return enqueueProfileSync(k, async () => {
    try {
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      const r = await rpc<{ cookies?: BrowserCookie[] }>(hostId, 'browser.session.cookies', {
        profileId,
        action: 'list',
        all: true,
      });
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      const cookies = r?.cookies ?? [];
      if (!cookies.length) return 0;
      const storageId = nativeProfileStorageId(hostId, true, profileId);
      const res = activeNativeLabel
        ? await nativeCookiesImport(activeNativeLabel, cookies)
        : await nativeProfileCookiesImport(storageId, cookies);
      if (nativeSyncTracker.getResetEpoch(k) !== epochAtEnqueue) return 0;
      // Refresh our WebView2 baseline snapshot and post-import disk mtime so imported CDP cookies are not bounced back.
      const beforeState = await readNativeProfileStateSafe(storageId);
      const dirtyGenBeforeRead = nativeSyncTracker.getDirtyGen(k);
      const latestNative = activeNativeLabel
        ? await nativeCookiesList(activeNativeLabel, true).catch(() => cookies)
        : await nativeProfileCookiesList(storageId).catch(() => cookies);
      const afterState = await readNativeProfileStateSafe(storageId);
      const mergedMtime = Math.max(beforeState.mtimeMs, afterState.mtimeMs);
      if (
        nativeSyncTracker.commitSync(k, {
          expectedEpoch: epochAtEnqueue,
          readDirtyGen: dirtyGenBeforeRead,
          nextSnapshot: buildCookieSyncSnapshot(latestNative),
        }) &&
        mergedMtime > 0
      ) {
        setLastSyncedNativeMtime(profileId, mergedMtime);
      }
      return res?.imported ?? 0;
    } catch {
      return 0;
    }
  });
}

// Automatically sync local Windows WebView2 cookies -> Host Chrome CDP whenever an AI session binds or switches
// to a named Profile (including AI-initiated `browser_profile(use/create)` MCP calls), and refresh the profile cache
// when an unknown profileId appears.
const lastObservedAiSessionProfile = new Map<string, string>();

onHubEvent((ev) => {
  if (ev?.type !== 'notification') return;
  if (ev.method === 'session.removed' && ev.params?.sessionId) {
    lastObservedAiSessionProfile.delete(`${ev.hostId}|${ev.params.sessionId}`);
    return;
  }
  if (ev.method === 'session.updated' && ev.params) {
    const info = ev.params as SessionInfo;
    if (!info?.id) return;
    const key = `${ev.hostId}|${info.id}`;
    const nextPid = info.browserUse && info.browserProfileId ? info.browserProfileId : '';
    if (nextPid && profilesCache.has(ev.hostId) && !profilesCache.get(ev.hostId)?.some((p) => p.id === nextPid)) {
      void refreshBrowserProfiles(ev.hostId).catch(() => {});
    }
    const prevPid = lastObservedAiSessionProfile.get(key) ?? '';
    if (prevPid === nextPid) return;
    lastObservedAiSessionProfile.set(key, nextPid);
    if (nextPid && NATIVE_WEB && isLocalHostId(ev.hostId)) {
      void ensureNativeToCdpCookiesSynced(ev.hostId, true, nextPid);
    }
  }
});
