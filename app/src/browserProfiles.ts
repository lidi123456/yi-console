import { useCallback, useEffect, useState } from 'react';
import {
  NATIVE_WEB,
  nativeCookiesImport,
  nativeCookiesList,
  nativeProfileCookiesImport,
  nativeProfileCookiesList,
  nativeProfileStorageId,
} from './components/NativeWeb';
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

export async function syncNativeToCdpCookies(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  activeNativeLabel?: string,
): Promise<number> {
  if (!NATIVE_WEB || !isLocalHost || !profileId) return 0;
  try {
    const storageId = nativeProfileStorageId(hostId, true, profileId);
    const cookies = activeNativeLabel
      ? await nativeCookiesList(activeNativeLabel, true)
      : await nativeProfileCookiesList(storageId);
    if (!cookies.length) return 0;
    const r = await rpc<{ imported?: number }>(hostId, 'browser.session.cookies', {
      profileId,
      action: 'import',
      cookies,
    });
    return r?.imported ?? cookies.length;
  } catch {
    return 0;
  }
}

export async function syncCdpToNativeCookies(
  hostId: string,
  isLocalHost: boolean,
  profileId: string,
  activeNativeLabel?: string,
): Promise<number> {
  if (!NATIVE_WEB || !isLocalHost || !profileId) return 0;
  try {
    const r = await rpc<{ cookies?: BrowserCookie[] }>(hostId, 'browser.session.cookies', {
      profileId,
      action: 'list',
      all: true,
    });
    const cookies = r?.cookies ?? [];
    if (!cookies.length) return 0;
    const storageId = nativeProfileStorageId(hostId, true, profileId);
    const res = activeNativeLabel
      ? await nativeCookiesImport(activeNativeLabel, cookies)
      : await nativeProfileCookiesImport(storageId, cookies);
    return res?.imported ?? 0;
  } catch {
    return 0;
  }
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
    if (nextPid && NATIVE_WEB && ev.hostId === 'local') {
      void syncNativeToCdpCookies(ev.hostId, true, nextPid);
    }
  }
});
