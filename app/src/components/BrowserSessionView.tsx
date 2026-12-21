import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import {
  cancelNativeDownload,
  clearFinishedNativeDownloads,
  clearNativeUnread,
  getNativeDownloads,
  getNativeUnread,
  mergeDownloads,
  removeNativeDownload,
  subscribeNativeDownloads,
} from '../browserDownloadsStore';
import {
  canUseNativeBrowser,
  isAwaitingCdpUpgrade,
  isCdpBackendReady,
  isLocalBrowserHost,
  resolveBrowserEngine,
} from '../browserEngine';
import {
  drainNativeSync,
  ensureNativeToCdpCookiesSynced,
  recordNativeToCdpSyncSnapshot,
  refreshNativeSyncBaseline,
  resetNativeSyncState,
  scheduleNativeToCdpDeltaSync,
} from '../browserProfiles';
import { clampZoom, MAX_ZOOM, MIN_ZOOM, stepZoom } from '../browserZoom';
import { writeClipboard } from '../clipboard';
import { getT, useLang } from '../i18n';
import { isImeComposing, isMacPlatform, isPrimaryMod } from '../keyboard';
import {
  errText,
  errorToast,
  onBrowserView,
  onHostEvicted,
  onHostSessionsSynced,
  onSessionEvicted,
  onSessionUpdated,
  OPEN_BROWSER_COPILOT,
  openSettings,
  skey,
  toast,
  useStore,
} from '../store';
import { createSteppedWheelAccumulator } from '../wheelZoom';
import { hubCall, isTauri, rpc } from '../transport';
import type { BrowserCookie, BrowserDownload, BrowserTabState, BrowserViewStatus, SessionInfo } from '../types';
import { lsGet, lsSet } from '../util';
import { normalizeUrl } from './Browser';
import { ratioSize } from './AiBrowser';
import { BookmarkStarPopover, BrowserBookmarksBar } from './BrowserBookmarksBar';
import { BrowserDownloadsControl, useBrowserBookmarks, useDownloadsAutoPop } from './BrowserChrome';
import { BrowserCookieDrawer } from './BrowserCookieDrawer';
import { BrowserCopilotDrawer } from './BrowserCopilotDrawer';
import { notifyBrowserProfilesUpdated, openBrowserProfileModal } from './BrowserProfileModal';
import { BrowserZoomControl } from './BrowserZoomControl';
import { beginWidthDrag } from './FilePanel';
import { Icon } from './Icon';
import {
  closeWebTabsMatching,
  NATIVE_WEB,
  NativeWeb,
  nativeCaptureElement,
  nativeClearProfileData,
  nativeCookiesList,
  nativeOpenDevTools,
  nativeProfileCookiesList,
  nativeProfileCookiesState,
  nativeProfileStorageId,
  nativeSetZoom,
  nativeToggleInspect,
  registerWebTabs,
  type WebEvent,
} from './NativeWeb';
import { DesignModeOverlay, type DesignPickedElement, type DesignTrayItem } from './DesignModeOverlay';
import { askConfirm, askText, openMenu } from './Overlay';
import { openUrlExternal } from './PortsView';

const nativeTabsCache = new Map<string, { profileId: string; tabs: BrowserTabState[]; activeId: string }>();
let nextNativeNavSeq = 0;
const nativeNavSeqByTab = new Map<string, number>();

function clearNativeSessionCache(hostId: string, sid: string) {
  const k = skey(hostId, sid);
  nativeTabsCache.delete(k);
  const navPrefix = `${k}:`;
  for (const nk of [...nativeNavSeqByTab.keys()]) {
    if (nk.startsWith(navPrefix)) nativeNavSeqByTab.delete(nk);
  }
}

function reconcileNativeSessionCache(hostId: string, info: SessionInfo) {
  if (info.tool !== 'browser') return;
  const k = skey(hostId, info.id);
  const cached = nativeTabsCache.get(k);
  const nonNative = info.browser?.engine !== 'native';
  const profileChanged = !!cached && !!info.browser?.profileId && cached.profileId !== info.browser.profileId;
  if (nonNative || profileChanged) {
    clearNativeSessionCache(hostId, info.id);
  }
}

onSessionEvicted((hostId, sid) => {
  clearNativeSessionCache(hostId, sid);
});
onHostEvicted((hostId) => {
  const prefix = `${hostId}::`;
  for (const k of [...nativeTabsCache.keys()]) {
    if (k.startsWith(prefix)) nativeTabsCache.delete(k);
  }
  for (const nk of [...nativeNavSeqByTab.keys()]) {
    if (nk.startsWith(prefix)) nativeNavSeqByTab.delete(nk);
  }
});
onSessionUpdated((hostId, info) => {
  reconcileNativeSessionCache(hostId, info);
});
onHostSessionsSynced((hostId, sessions) => {
  const byId = new Map(sessions.map((s) => [s.id, s]));
  const prefix = `${hostId}::`;
  for (const [k, cached] of [...nativeTabsCache.entries()]) {
    if (!k.startsWith(prefix)) continue;
    const sid = k.slice(prefix.length);
    const info = byId.get(sid);
    if (
      !info ||
      info.tool !== 'browser' ||
      info.browser?.engine !== 'native' ||
      (info.browser?.profileId && info.browser.profileId !== cached.profileId)
    ) {
      clearNativeSessionCache(hostId, sid);
    }
  }
  for (const nk of [...nativeNavSeqByTab.keys()]) {
    if (!nk.startsWith(prefix)) continue;
    const rest = nk.slice(prefix.length);
    const sep = rest.indexOf(':');
    const sid = sep > 0 ? rest.slice(0, sep) : '';
    const info = sid ? byId.get(sid) : undefined;
    if (sid && (!info || info.tool !== 'browser' || info.browser?.engine !== 'native')) {
      nativeNavSeqByTab.delete(nk);
    }
  }
});

function bumpNativeNavSeq(tabKey: string): number {
  const next = ++nextNativeNavSeq;
  nativeNavSeqByTab.set(tabKey, next);
  return next;
}

function resolveInitialNativeTabs(
  key: string,
  meta: SessionInfo['browser'],
): { tabs: BrowserTabState[]; activeId: string } {
  const profileId = meta?.profileId ?? '';
  const cached = nativeTabsCache.get(key);
  if (cached && cached.profileId === profileId && cached.tabs.length > 0) {
    const activeId = cached.tabs.some((x) => x.id === cached.activeId) ? cached.activeId : cached.tabs[0].id;
    return { tabs: cached.tabs, activeId };
  }
  const tabs = meta?.tabs?.length ? meta.tabs : [{ id: 'tab-1', url: '', title: '' }];
  const activeId = meta?.activeTab && tabs.some((x) => x.id === meta.activeTab) ? meta.activeTab : tabs[0].id;
  return { tabs, activeId };
}

const t = getT('browserSession');
const tb = getT('browser');
const tu = getT('browserUse');

const RATIOS: [number, number][] = [
  [16, 9],
  [4, 3],
  [1, 1],
  [9, 16],
];
const DEVICES = ['iPhone 15', 'iPhone SE', 'Pixel 8', 'Galaxy S23', 'iPad'];
const MIN_SIZE = 200;
const QUALITY: Record<string, { maxFps: number; maxWidth: number; quality: number }> = {
  low: { maxFps: 2, maxWidth: 640, quality: 40 },
  medium: { maxFps: 6, maxWidth: 960, quality: 55 },
  high: { maxFps: 20, maxWidth: 2560, quality: 80 },
};

const MOD = (e: { altKey: boolean; ctrlKey: boolean; metaKey: boolean; shiftKey: boolean }) =>
  (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
const BUTTON = ['left', 'middle', 'right', 'back', 'forward'];

const viewOps = new Map<string, Promise<void>>();
function enqueueViewOp(key: string, fn: () => Promise<void>): Promise<void> {
  const prev = viewOps.get(key) ?? Promise.resolve();
  const next = prev.catch(() => {}).then(fn);
  viewOps.set(key, next);
  next.finally(() => {
    if (viewOps.get(key) === next) viewOps.delete(key);
  });
  return next;
}

function useNarrowDrawer() {
  const [narrow, setNarrow] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 900px)').matches
      : false,
  );
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 900px)');
    const sync = () => setNarrow(mq.matches);
    sync();
    mq.addEventListener('change', sync);
    return () => mq.removeEventListener('change', sync);
  }, []);
  return narrow;
}

function tabDisplayTitle(tab: { url: string; title: string }): string {
  if (tab.title?.trim()) return tab.title.trim();
  const u = tab.url?.trim();
  if (!u || u === 'about:blank') return tb('newTab');
  try {
    const parsed = new URL(u);
    return parsed.hostname + (parsed.pathname && parsed.pathname !== '/' ? parsed.pathname : '');
  } catch {
    return u;
  }
}

export function BrowserSessionView({
  hostId,
  sessionId,
  info,
  connected,
}: {
  hostId: string;
  sessionId: string;
  info: SessionInfo;
  connected: boolean;
}) {
  const [, lang] = useLang();
  const key = skey(hostId, sessionId);
  const host = useStore((s) => s.hosts.find((h) => h.config.id === hostId));
  const isLocalHost = isLocalBrowserHost(host, hostId);
  const canUseNative = canUseNativeBrowser(NATIVE_WEB, isLocalHost);
  const hostSessions = useStore((s) => s.sessions[hostId]);
  const meta = info.browser;

  const effectiveEngine: 'native' | 'cdp' = resolveBrowserEngine(NATIVE_WEB, isLocalHost, meta?.engine);
  const hasMeta = !!meta;
  const metaEngine = meta?.engine;
  const cdpPersisted = isCdpBackendReady(effectiveEngine, metaEngine);
  const awaitingCdpUpgrade = isAwaitingCdpUpgrade(effectiveEngine, metaEngine);
  const [engineErr, setEngineErr] = useState('');
  const [switching, setSwitching] = useState(false);
  const [retrySeq, setRetrySeq] = useState(0);
  useEffect(() => {
    setEngineErr('');
  }, [key]);

  // Transparently switch clients or remote hosts that do not support native WebView to Host Chrome CDP once
  const upgradedKeyRef = useRef('');
  const activeUpgradeKeyRef = useRef('');
  const upgradeKey = `${key}:${retrySeq}`;
  activeUpgradeKeyRef.current = upgradeKey;
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  useEffect(() => {
    if (!host || !hasMeta || canUseNative || metaEngine === 'cdp' || !connected) return;
    if (upgradedKeyRef.current === upgradeKey) return;
    upgradedKeyRef.current = upgradeKey;
    setEngineErr('');
    rpc(hostId, 'browser.session.update', { sessionId, engine: 'cdp' }).catch((e) => {
      if (mountedRef.current && activeUpgradeKeyRef.current === upgradeKey) {
        setEngineErr(errText(e));
      }
    });
  }, [host, hostId, sessionId, upgradeKey, hasMeta, metaEngine, connected, canUseNative]);

  // Right drawer state & width
  const drawerKey = `bs-drawer-${key}`;
  const copilotKey = `bs-copilot-${key}`;
  const [drawer, setDrawer] = useState<'none' | 'cookies' | 'copilot'>(() => {
    const saved = lsGet<string>(drawerKey, 'none');
    return saved === 'cookies' || saved === 'copilot' ? saved : 'none';
  });
  const [selectedSideId, setSelectedSideId] = useState<string | null>(() => lsGet<string | null>(copilotKey, null));
  const [drawerW, setDrawerW] = useState(() => lsGet<number>('bs-drawer-w', 390));
  const splitRef = useRef<HTMLDivElement>(null);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => dragCleanupRef.current?.(), []);

  useEffect(() => {
    const saved = lsGet<string>(drawerKey, 'none');
    setDrawer(saved === 'cookies' || saved === 'copilot' ? saved : 'none');
    setSelectedSideId(lsGet<string | null>(copilotKey, null));
  }, [drawerKey, copilotKey]);

  const setDrawerMode = useCallback(
    (next: 'none' | 'cookies' | 'copilot') => {
      setDrawer(next);
      lsSet(drawerKey, next);
    },
    [drawerKey],
  );
  const selectSide = useCallback(
    (id: string | null) => {
      setSelectedSideId(id);
      lsSet(copilotKey, id);
    },
    [copilotKey],
  );

  useEffect(() => {
    const onOpenCopilot = (e: Event) => {
      const d = (e as CustomEvent<{ hostId: string; sessionId: string; sideSessionId: string }>).detail;
      if (d?.hostId !== hostId || d?.sessionId !== sessionId) return;
      setDrawerMode('copilot');
      if (d.sideSessionId) selectSide(d.sideSessionId);
    };
    window.addEventListener(OPEN_BROWSER_COPILOT, onOpenCopilot);
    return () => window.removeEventListener(OPEN_BROWSER_COPILOT, onOpenCopilot);
  }, [hostId, sessionId, setDrawerMode, selectSide]);

  const narrowDrawer = useNarrowDrawer();
  useBack(narrowDrawer && drawer !== 'none', () => setDrawerMode('none'));

  const dragDrawer = (e: React.PointerEvent<HTMLDivElement>) => {
    const drawerEl = e.currentTarget.nextElementSibling as HTMLElement | null;
    const w0 = Math.round(drawerEl?.getBoundingClientRect().width ?? drawerW);
    const max = Math.max(340, (splitRef.current?.clientWidth ?? 1200) - 360);
    beginWidthDrag(e, {
      initialWidth: w0,
      min: 300,
      max,
      onMove: (w) => splitRef.current?.style.setProperty('--bs-drawer-w', `${w}px`),
      onEnd: (w) => {
        setDrawerW(w);
        lsSet('bs-drawer-w', w);
      },
      cleanupRef: dragCleanupRef,
    });
  };

  const profileId = meta?.profileId ?? '';

  // Native multi-tab state (persisted in info.browser.tabs/activeTab, cached across session switches)
  const initialNativeRef = useRef<{ tabs: BrowserTabState[]; activeId: string } | null>(null);
  if (!initialNativeRef.current) initialNativeRef.current = resolveInitialNativeTabs(key, meta);
  const [nativeTabs, setNativeTabs] = useState<BrowserTabState[]>(initialNativeRef.current.tabs);
  const [nativeActiveId, setNativeActiveId] = useState<string>(initialNativeRef.current.activeId);
  const lastSavedTabsJsonRef = useRef(
    JSON.stringify({ tabs: initialNativeRef.current.tabs, activeTab: initialNativeRef.current.activeId }),
  );
  useEffect(() => {
    if (!meta) return;
    const resolved =
      effectiveEngine === 'native'
        ? resolveInitialNativeTabs(key, meta)
        : {
            tabs: meta.tabs?.length ? meta.tabs : [{ id: 'tab-1', url: '', title: '' }],
            activeId:
              meta.activeTab && meta.tabs?.some((x) => x.id === meta.activeTab)
                ? meta.activeTab
                : meta.tabs?.[0]?.id || 'tab-1',
          };
    const snap = JSON.stringify({ tabs: resolved.tabs, activeTab: resolved.activeId });
    if (snap === lastSavedTabsJsonRef.current) return;
    lastSavedTabsJsonRef.current = snap;
    setNativeTabs(resolved.tabs);
    setNativeActiveId(resolved.activeId);
  }, [key, meta?.profileId, effectiveEngine]); // eslint-disable-line react-hooks/exhaustive-deps

  const persistTabsTimerRef = useRef<number | null>(null);
  const pendingPersistRef = useRef<{
    hostId: string;
    sessionId: string;
    tabs: BrowserTabState[];
    activeId: string;
  } | null>(null);
  const cancelPersistTabs = useCallback(() => {
    if (persistTabsTimerRef.current) {
      clearTimeout(persistTabsTimerRef.current);
      persistTabsTimerRef.current = null;
    }
    pendingPersistRef.current = null;
  }, []);
  const flushPersistTabs = useCallback(() => {
    if (persistTabsTimerRef.current) {
      clearTimeout(persistTabsTimerRef.current);
      persistTabsTimerRef.current = null;
    }
    const p = pendingPersistRef.current;
    pendingPersistRef.current = null;
    if (!p) return;
    void rpc(p.hostId, 'browser.session.update', {
      sessionId: p.sessionId,
      tabs: p.tabs,
      activeTab: p.activeId,
    }).catch(() => {});
  }, []);
  useEffect(() => () => flushPersistTabs(), [flushPersistTabs]);
  const schedulePersistTabs = useCallback(
    (tabsToSave: BrowserTabState[], activeIdToSave: string) => {
      if (profileId && effectiveEngine === 'native') {
        nativeTabsCache.set(key, { profileId, tabs: tabsToSave, activeId: activeIdToSave });
      }
      lastSavedTabsJsonRef.current = JSON.stringify({ tabs: tabsToSave, activeTab: activeIdToSave });
      pendingPersistRef.current = { hostId, sessionId, tabs: tabsToSave, activeId: activeIdToSave };
      if (persistTabsTimerRef.current) clearTimeout(persistTabsTimerRef.current);
      persistTabsTimerRef.current = window.setTimeout(flushPersistTabs, 250);
    },
    [key, profileId, effectiveEngine, hostId, sessionId, flushPersistTabs],
  );

  // Native WebView parking (mirrors FilePanel.tsx; local Windows host only)
  const panelId = useRef(`bs-${Math.random()}`).current;
  const nativeStorageId = canUseNative && profileId ? nativeProfileStorageId(hostId, true, profileId) : '';
  const nativePoolKey = useCallback(
    (tabId: string) => `bs:${hostId}:${sessionId}:${profileId}:${tabId}`,
    [hostId, sessionId, profileId],
  );
  useLayoutEffect(() => {
    registerWebTabs(
      panelId,
      effectiveEngine === 'native' && profileId
        ? nativeTabs.filter((x) => !!x.url && x.url !== 'about:blank').map((x) => nativePoolKey(x.id))
        : [],
    );
  }, [panelId, effectiveEngine, profileId, nativeTabs, nativePoolKey]);
  useEffect(() => () => void setTimeout(() => registerWebTabs(panelId, null), 0), [panelId]);

  const activeNativeTab = nativeTabs.find((x) => x.id === nativeActiveId) ?? nativeTabs[0] ?? { id: 'tab-1', url: '', title: '' };
  const [nativeReload, setNativeReload] = useState(0);
  const [nativeNav, setNativeNav] = useState<{ n: number; action: 'back' | 'forward' }>({ n: 0, action: 'back' });
  const [activeNativeLabel, setActiveNativeLabel] = useState('');
  const [nativeLoading, setNativeLoading] = useState(false);
  const [nativeZoom, setNativeZoom] = useState(1);
  const [nativeResolved, setNativeResolved] = useState<
    { src: string; forTab: string; navSeq?: number } | { error: string; forTab: string } | null
  >(null);
  const pendingNativeImportRef = useRef<{ cookies: BrowserCookie[]; switchNotified: boolean } | null>(null);
  const deferredImportToastRef = useRef(false);
  const selfNavRef = useRef<{ tabId: string; url: string } | null>(null);
  const pendingNavByTabRef = useRef(new Map<string, { url: string; navSeq: number }>());
  useEffect(() => {
    pendingNavByTabRef.current.clear();
  }, [key, effectiveEngine]);

  // Validate and resolve URL for local Native WebView mode
  useEffect(() => {
    if (effectiveEngine !== 'native') {
      setNativeLoading(false);
      return;
    }
    const raw = activeNativeTab.url.trim();
    const selfNav = selfNavRef.current;
    selfNavRef.current = null;
    if (selfNav && selfNav.tabId === activeNativeTab.id && selfNav.url === raw) {
      return;
    }
    if (!raw || raw === 'about:blank') {
      pendingNavByTabRef.current.delete(activeNativeTab.id);
      setNativeResolved(null);
      setNativeLoading(false);
      return;
    }
    const navSeq = nativeNavSeqByTab.get(`${key}:${activeNativeTab.id}`) ?? 0;
    let u: URL;
    try {
      u = new URL(raw);
    } catch {
      const pending = pendingNavByTabRef.current.get(activeNativeTab.id);
      if (pending && pending.navSeq === navSeq) pendingNavByTabRef.current.delete(activeNativeTab.id);
      setNativeLoading(false);
      setNativeResolved({ error: tb('invalidAddress'), forTab: activeNativeTab.id });
      return;
    }
    if (!/^https?:$/.test(u.protocol)) {
      const pending = pendingNavByTabRef.current.get(activeNativeTab.id);
      if (pending && pending.navSeq === navSeq) pendingNavByTabRef.current.delete(activeNativeTab.id);
      setNativeLoading(false);
      setNativeResolved({ error: tb('onlyHttpAndHttpsAddresses'), forTab: activeNativeTab.id });
      return;
    }
    if (u.origin === location.origin) {
      const pending = pendingNavByTabRef.current.get(activeNativeTab.id);
      if (pending && pending.navSeq === navSeq) pendingNavByTabRef.current.delete(activeNativeTab.id);
      setNativeLoading(false);
      setNativeResolved({ error: tb('thisAddressIsYiConsole'), forTab: activeNativeTab.id });
      return;
    }
    setNativeResolved({ src: u.toString(), forTab: activeNativeTab.id, navSeq });
  }, [effectiveEngine, activeNativeTab.id, activeNativeTab.url, key]);

  const activeNativeLabelRef = useRef('');
  const handleNativeLabelReady = useCallback((label: string) => {
    activeNativeLabelRef.current = label;
    setActiveNativeLabel(label);
  }, []);

  const consumePendingNativeCookies = useCallback(() => {
    const pending = pendingNativeImportRef.current;
    pendingNativeImportRef.current = null;
    if (!pending || pending.cookies.length === 0) return null;
    deferredImportToastRef.current = pending.switchNotified;
    return pending.cookies;
  }, []);

  const handleInitialCookiesImported = useCallback(
    (res: { imported: number; skipped: number }) => {
      if (canUseNative && profileId) {
        void refreshNativeSyncBaseline(hostId, true, profileId, activeNativeLabelRef.current || undefined);
      }
      const alreadyNotified = deferredImportToastRef.current;
      deferredImportToastRef.current = false;
      if (alreadyNotified) {
        toast(t('cookiesImported', { imported: res.imported, skipped: res.skipped }));
        return;
      }
      toast(
        res.skipped > 0
          ? t('switchedToNativeMigratedSkipped', { count: res.imported, skipped: res.skipped })
          : t('switchedToNativeMigrated', { count: res.imported }),
      );
    },
    [canUseNative, hostId, profileId],
  );

  const handleInitialCookiesError = useCallback((e: unknown) => {
    deferredImportToastRef.current = false;
    errorToast(e);
  }, []);

  const handleNativeNavSettled = useCallback((tabId: string, settledSeq: number) => {
    const pending = pendingNavByTabRef.current.get(tabId);
    if (pending && settledSeq >= pending.navSeq) {
      pendingNavByTabRef.current.delete(tabId);
    }
  }, []);

  const handleNativeWebEvent = useCallback(
    (e: WebEvent) => {
      const pending = pendingNavByTabRef.current.get(activeNativeTab.id);
      const staleForPending = !!pending && (typeof e.navSeq !== 'number' || e.navSeq < pending.navSeq);
      if (e.kind === 'loading') setNativeLoading(true);
      else if ((e.kind === 'loaded' || e.kind === 'error' || e.kind === 'blocked') && !staleForPending) {
        setNativeLoading(false);
      }

      if (e.kind === 'loaded' && !staleForPending && canUseNative && profileId) {
        scheduleNativeToCdpDeltaSync(hostId, true, profileId, activeNativeLabel);
      }

      if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.url && /^https?:/i.test(e.url)) {
        if (staleForPending) return;
        const mapped = e.url;
        setNativeResolved((prev) =>
          prev && 'src' in prev && prev.forTab === activeNativeTab.id && prev.src !== e.url
            ? { ...prev, src: e.url! }
            : prev,
        );
        if (mapped !== activeNativeTab.url) {
          selfNavRef.current = { tabId: activeNativeTab.id, url: mapped };
        }
        setNativeTabs((prev) => {
          let changed = false;
          const next = prev.map((item) => {
            if (item.id !== activeNativeTab.id) return item;
            const nextTitle = e.title !== undefined ? e.title : item.title;
            if (item.url === mapped && item.title === nextTitle) return item;
            changed = true;
            return { ...item, url: mapped, title: nextTitle };
          });
          if (!changed) return prev;
          schedulePersistTabs(next, activeNativeTab.id);
          return next;
        });
      } else if (e.kind === 'newWindow' && e.url && /^https?:/i.test(e.url)) {
        const mapped = e.url;
        const newId = `tab-${Date.now().toString(36)}`;
        setNativeTabs((prev) => {
          const next = [...prev, { id: newId, url: mapped, title: '' }];
          setNativeActiveId(newId);
          schedulePersistTabs(next, newId);
          return next;
        });
      } else if (e.kind === 'zoom' && typeof e.zoom === 'number') {
        setNativeZoom(clampZoom(e.zoom));
      } else if (e.kind === 'blocked') {
        toast(tb('blockedNavigation', { url: e.url ?? '' }));
      } else if (e.kind === 'error' && !staleForPending) {
        setNativeResolved({ error: e.title ?? '', forTab: activeNativeTab.id });
      }
    },
    [activeNativeTab.id, activeNativeTab.url, schedulePersistTabs, canUseNative, profileId, hostId, activeNativeLabel],
  );

  // Downloads popover & state (Native WebView2 + CDP disk/live)
  const [cdpStatus, setCdpStatus] = useState<BrowserViewStatus | null>(null);
  const [dlPopOpen, setDlPopOpen] = useState(false);
  const dlPopOpenRef = useRef(dlPopOpen);
  dlPopOpenRef.current = dlPopOpen;
  const addrWrapRef = useRef<HTMLDivElement>(null);

  const cdpTabs: (BrowserTabState & { current?: boolean })[] =
    effectiveEngine === 'cdp' && cdpStatus?.running && cdpStatus.tabs?.length
      ? cdpStatus.tabs.map((x) => ({
          id: x.id,
          url: x.url === 'about:blank' ? '' : x.url,
          title: x.title,
          current: x.current,
        }))
      : nativeTabs.map((x) => ({ ...x, current: x.id === nativeActiveId }));
  const curTab = cdpTabs.find((x) => x.current) ?? cdpTabs[0] ?? { id: 'tab-1', url: '', title: '' };
  const activeUrl =
    effectiveEngine === 'cdp' && cdpStatus?.running
      ? cdpStatus.url && cdpStatus.url !== 'about:blank'
        ? cdpStatus.url
        : curTab.url
      : activeNativeTab.url;

  const {
    showBookmarksBar,
    setShowBookmarksBar,
    bookmarks,
    setBookmarks,
    bmPopState,
    setBmPopState,
    matchedBookmark,
    loadBookmarks,
    handleStarClick,
  } = useBrowserBookmarks(hostId, connected, activeUrl, curTab.title || '');

  const [diskDownloads, setDiskDownloads] = useState<BrowserDownload[]>([]);
  const [downloadsDir, setDownloadsDir] = useState('');
  const [downloadsLoading, setDownloadsLoading] = useState(false);
  const [nativeDownloads, setNativeDownloads] = useState<BrowserDownload[]>(() => getNativeDownloads(key));
  const [unreadDownloads, setUnreadDownloads] = useState(() => getNativeUnread(key));
  const seenCdpLiveInitRef = useRef(false);
  const seenCdpCompletedRef = useRef(new Set<string>());
  const seenCdpStartedRef = useRef(new Set<string>());

  const handleDlOpenChange = useCallback(
    (next: boolean) => {
      if (next) {
        setBmPopState(null);
        setUnreadDownloads(0);
        clearNativeUnread(key);
      }
      setDlPopOpen(next);
    },
    [key, setBmPopState],
  );
  const { triggerAutoPop, cancelAutoPop } = useDownloadsAutoPop(handleDlOpenChange, dlPopOpen);

  useEffect(() => {
    pendingNativeImportRef.current = null;
    deferredImportToastRef.current = false;
    setNativeLoading(false);
    setNativeZoom(1);
    setNativeDownloads(getNativeDownloads(key));
    setUnreadDownloads(getNativeUnread(key));
    setDiskDownloads([]);
    setDownloadsDir('');
    cancelAutoPop();
    setDlPopOpen(false);
    setBmPopState(null);
    seenCdpLiveInitRef.current = false;
    seenCdpCompletedRef.current.clear();
    seenCdpStartedRef.current.clear();
  }, [key, cancelAutoPop, setBmPopState]);

  useEffect(
    () =>
      subscribeNativeDownloads(key, (list, ev) => {
        setNativeDownloads(list);
        if (ev?.autoOpen) {
          if (dlPopOpenRef.current) clearNativeUnread(key);
          triggerAutoPop();
        }
      }),
    [key, triggerAutoPop],
  );

  const fetchDiskDownloads = useCallback(async () => {
    if (!connected || effectiveEngine !== 'cdp') return;
    setDownloadsLoading(true);
    try {
      const r = await rpc<{ dir?: string; downloads?: BrowserDownload[] }>(hostId, 'browser.session.downloads', {
        sessionId,
        action: 'list',
      });
      if (r.dir) setDownloadsDir(r.dir);
      const list = Array.isArray(r.downloads) ? r.downloads : [];
      setDiskDownloads(list);
    } catch {
      // ignore background list failure
    } finally {
      setDownloadsLoading(false);
    }
  }, [hostId, sessionId, connected, effectiveEngine]);

  useEffect(() => {
    if (effectiveEngine === 'cdp' && connected) {
      void fetchDiskDownloads();
    }
  }, [effectiveEngine, connected, dlPopOpen, fetchDiskDownloads]);

  const [hasFrame, setHasFrame] = useState(false);
  const [pageVisible, setPageVisible] = useState(() => document.visibilityState === 'visible');
  const [quality, setQuality] = useState<string | null>(null);
  const [cdpBusy, setCdpBusy] = useState(false);
  const [promptText, setPromptText] = useState('');
  const [hasDisplay, setHasDisplay] = useState(false);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const boxRef = useRef<HTMLDivElement>(null);
  const keysRef = useRef<HTMLTextAreaElement>(null);
  const frameMetaRef = useRef<{ deviceWidth?: number; deviceHeight?: number }>({});
  const composingRef = useRef(false);

  useEffect(() => {
    const onVis = () => setPageVisible(document.visibilityState === 'visible');
    document.addEventListener('visibilitychange', onVis);
    return () => document.removeEventListener('visibilitychange', onVis);
  }, []);

  const fitCanvas = useCallback(() => {
    const c = canvasRef.current;
    const b = boxRef.current;
    if (!c || !b || !c.width || !c.height) return;
    const s = Math.min(b.clientWidth / c.width, b.clientHeight / c.height);
    c.style.width = `${Math.floor(c.width * s)}px`;
    c.style.height = `${Math.floor(c.height * s)}px`;
  }, []);

  useEffect(() => {
    const b = boxRef.current;
    if (!b) return;
    const ro = new ResizeObserver(fitCanvas);
    ro.observe(b);
    return () => ro.disconnect();
  }, [fitCanvas]);

  const attachCdp = cdpPersisted && connected && pageVisible;
  useEffect(() => {
    if (!attachCdp) {
      setCdpStatus(null);
      setHasFrame(false);
      return;
    }
    let alive = true;
    let drawing = false;
    let pending: { seq: number; data: string; metadata: { deviceWidth?: number; deviceHeight?: number } } | null = null;
    const draw = async () => {
      if (drawing || !pending) return;
      drawing = true;
      const f = pending;
      pending = null;
      try {
        const img = new Image();
        img.src = `data:image/jpeg;base64,${f.data}`;
        await img.decode();
        const c = canvasRef.current;
        if (alive && c) {
          if (c.width !== img.naturalWidth || c.height !== img.naturalHeight) {
            c.width = img.naturalWidth;
            c.height = img.naturalHeight;
            fitCanvas();
          }
          c.getContext('2d')?.drawImage(img, 0, 0);
          frameMetaRef.current = f.metadata ?? {};
          setHasFrame(true);
        }
      } catch {
        // Skip invalid frame
      }
      rpc(hostId, 'browser.view.ack', { sessionId, seq: f.seq }).catch(() => {});
      drawing = false;
      if (pending) void draw();
    };
    const off = onBrowserView((h, method, p) => {
      if (h !== hostId || p?.sessionId !== sessionId) return;
      if (method === 'browser.status') {
        setCdpStatus(p as BrowserViewStatus);
      } else {
        pending = p;
        void draw();
      }
    });
    const viewKey = `${hostId}/${sessionId}`;
    void enqueueViewOp(viewKey, async () => {
      if (!alive) return;
      try {
        await rpc(hostId, 'browser.view.attach', { sessionId, ...(quality ? QUALITY[quality] : {}) });
        if (alive) setEngineErr('');
      } catch (e) {
        if (alive) setEngineErr(errText(e));
      }
    });
    rpc<{ hasDisplay?: boolean }>(hostId, 'browserUse.status', { sessionId })
      .then((r) => alive && setHasDisplay(!!r.hasDisplay))
      .catch(() => {});
    return () => {
      alive = false;
      off();
      void enqueueViewOp(viewKey, () => rpc(hostId, 'browser.view.detach', { sessionId }).catch(() => {}));
    };
  }, [attachCdp, hostId, sessionId, quality, fitCanvas, retrySeq]);

  // Auto-start CDP Chrome if initial/saved tabs have an http(s) URL
  const [cdpTabsReady, setCdpTabsReady] = useState(false);
  useEffect(() => {
    setCdpTabsReady(false);
  }, [key, effectiveEngine, cdpPersisted, retrySeq]);

  const autoStartKeyRef = useRef('');
  const inFlightStartKeyRef = useRef('');
  const activeStartKeyRef = useRef('');
  activeStartKeyRef.current = `${key}:${effectiveEngine}:${retrySeq}`;

  useEffect(() => {
    if (!cdpPersisted || !connected || !cdpStatus) return;
    const startKey = `${key}:${effectiveEngine}:${retrySeq}`;
    const hasSavedHttp = nativeTabs.some((x) => /^https?:/i.test(x.url));
    const liveHasHttp = (cdpStatus.tabs ?? []).some((x) => /^https?:/i.test(x.url));
    if (!hasSavedHttp || (cdpStatus.running && liveHasHttp)) {
      if (inFlightStartKeyRef.current !== startKey) {
        autoStartKeyRef.current = startKey;
        setCdpTabsReady(true);
      }
      return;
    }
    if (autoStartKeyRef.current === startKey) return;
    autoStartKeyRef.current = startKey;
    inFlightStartKeyRef.current = startKey;
    void (async () => {
      if (canUseNative && profileId) {
        await ensureNativeToCdpCookiesSynced(hostId, true, profileId);
      }
      if (activeStartKeyRef.current !== startKey) return;
      await rpc(hostId, 'browser.session.tabs', {
        sessionId,
        action: 'start',
        tabs: nativeTabs,
        activeTab: nativeActiveId,
      });
    })()
      .then(() => {
        if (inFlightStartKeyRef.current === startKey) inFlightStartKeyRef.current = '';
        if (activeStartKeyRef.current === startKey) setCdpTabsReady(true);
      })
      .catch((e) => {
        if (inFlightStartKeyRef.current === startKey) inFlightStartKeyRef.current = '';
        if (activeStartKeyRef.current === startKey) setEngineErr(errText(e));
      });
  }, [cdpPersisted, effectiveEngine, connected, cdpStatus, key, retrySeq, hostId, sessionId, nativeTabs, nativeActiveId, canUseNative, profileId]);

  // Sync live CDP tabs back into persisted session metadata occasionally when they diverge
  const cdpTabsSyncRef = useRef('');
  useEffect(() => {
    if (effectiveEngine !== 'cdp' || !cdpTabsReady || !cdpStatus?.running || !cdpStatus.tabs?.length) return;
    const mapped: BrowserTabState[] = cdpStatus.tabs.map((x) => ({
      id: x.id,
      url: x.url === 'about:blank' ? '' : x.url,
      title: x.title,
    }));
    const curId = cdpStatus.tabs.find((x) => x.current)?.id ?? mapped[0]?.id ?? '';
    const sig = JSON.stringify({ mapped, curId });
    if (sig === cdpTabsSyncRef.current) return;
    cdpTabsSyncRef.current = sig;
    schedulePersistTabs(mapped, curId);
  }, [effectiveEngine, cdpTabsReady, cdpStatus?.running, cdpStatus?.tabs, schedulePersistTabs]);

  // Track newly started / completed CDP downloads for auto-pop progress feedback and disk sync
  useEffect(() => {
    if (effectiveEngine !== 'cdp' || !cdpStatus) return;
    if (cdpStatus.downloadsDir) setDownloadsDir(cdpStatus.downloadsDir);
    const live = cdpStatus.downloads ?? [];
    if (!seenCdpLiveInitRef.current) {
      seenCdpLiveInitRef.current = true;
      seenCdpStartedRef.current = new Set(live.filter((d) => d.state === 'inProgress').map((d) => d.id));
      seenCdpCompletedRef.current = new Set(live.filter((d) => d.state === 'completed').map((d) => d.id));
      return;
    }
    let newlyStarted = 0;
    let newlyDone = 0;
    for (const d of live) {
      if (d.state === 'inProgress' && !seenCdpStartedRef.current.has(d.id)) {
        seenCdpStartedRef.current.add(d.id);
        newlyStarted += 1;
      }
      if (d.state === 'completed' && !seenCdpCompletedRef.current.has(d.id)) {
        seenCdpCompletedRef.current.add(d.id);
        newlyDone += 1;
      }
    }
    if (newlyStarted > 0 || newlyDone > 0) {
      triggerAutoPop();
    }
    if (newlyDone > 0) {
      void fetchDiskDownloads();
    }
  }, [effectiveEngine, cdpStatus, fetchDiskDownloads, triggerAutoPop]);

  const effectiveDownloads = useMemo(
    () => (effectiveEngine === 'native' ? nativeDownloads : mergeDownloads(cdpStatus?.downloads, diskDownloads)),
    [effectiveEngine, nativeDownloads, cdpStatus?.downloads, diskDownloads],
  );

  const deleteDownloadItem = async (item: BrowserDownload) => {
    if (effectiveEngine === 'native') {
      setNativeDownloads(removeNativeDownload(key, item.id));
      return;
    }
    const baseName =
      item.state === 'completed' && item.path ? (item.path.split(/[\\/]/).pop() || '').trim() : '';
    await rpc(hostId, 'browser.session.downloads', {
      sessionId,
      action: 'delete',
      id: item.id.startsWith('disk:') ? undefined : item.id,
      name: baseName || undefined,
    });
    setDiskDownloads((prev) => prev.filter((x) => x.id !== item.id && x.path !== item.path));
    await fetchDiskDownloads();
  };

  const clearDownloads = async () => {
    if (effectiveEngine === 'native') {
      setNativeDownloads(clearFinishedNativeDownloads(key));
      return;
    }
    await rpc(hostId, 'browser.session.downloads', { sessionId, action: 'clear' });
    setDiskDownloads([]);
    await fetchDiskDownloads();
  };

  const cancelDownloadItem = async (item: BrowserDownload) => {
    if (effectiveEngine === 'native') {
      setNativeDownloads(await cancelNativeDownload(key, item.id, activeNativeLabel));
    }
  };

  // Copilot busy/glow state
  const copilotChats = useMemo(
    () => (hostSessions ?? []).filter((s) => s.parentId === sessionId && s.sideChat),
    [hostSessions, sessionId],
  );
  const copilotBusy = copilotChats.some(
    (s) => s.status === 'running' || s.status === 'starting' || s.pendingPermissions > 0,
  );
  const designTargetSessionId =
    (selectedSideId && copilotChats.some((s) => s.id === selectedSideId) ? selectedSideId : copilotChats[0]?.id) ?? undefined;
  const [designMode, setDesignMode] = useState(false);
  const [picked, setPicked] = useState<DesignPickedElement | null>(null);
  const [designTray, setDesignTray] = useState<DesignTrayItem[]>([]);
  const designModeRef = useRef(designMode);
  designModeRef.current = designMode;

  const canDesignMode =
    effectiveEngine === 'native'
      ? !!activeNativeLabel && !!activeNativeTab.url && activeNativeTab.url !== 'about:blank'
      : !!cdpStatus?.running && hasFrame;

  const toggleDesignMode = useCallback(
    async (next?: boolean) => {
      const target = next ?? !designModeRef.current;
      setDesignMode(target);
      if (!target) setPicked(null);
      try {
        if (effectiveEngine === 'native') {
          if (activeNativeLabel) await nativeToggleInspect(activeNativeLabel, target);
        } else if (cdpStatus?.running) {
          await rpc(hostId, 'browser.inspect.toggle', { sessionId, enabled: target });
        }
      } catch (e) {
        if (target) {
          setDesignMode(false);
          errorToast(e);
        }
      }
    },
    [effectiveEngine, activeNativeLabel, cdpStatus?.running, hostId, sessionId],
  );

  useBack(designMode, () => void toggleDesignMode(false));

  // Tear down active inspect overlay cleanly when switching tabs, engine, or unmounting.
  useEffect(() => {
    const labelAtStart = activeNativeLabel;
    const engineAtStart = effectiveEngine;
    return () => {
      if (designModeRef.current) {
        if (engineAtStart === 'native' && labelAtStart) {
          void nativeToggleInspect(labelAtStart, false).catch(() => {});
        } else if (engineAtStart === 'cdp') {
          void rpc(hostId, 'browser.inspect.toggle', { sessionId, enabled: false }).catch(() => {});
        }
      }
      setDesignMode(false);
      setPicked(null);
    };
  }, [effectiveEngine, activeNativeLabel, activeNativeTab.id, hostId, sessionId]);

  // Listen for Windows native WebView2 element pick/cancel events
  useEffect(() => {
    if (effectiveEngine !== 'native' || !activeNativeLabel || !isTauri) return;
    let unlistenPick: (() => void) | undefined;
    let unlistenCancel: (() => void) | undefined;
    let alive = true;
    void import('@tauri-apps/api/event')
      .then(async ({ listen }) => {
        if (!alive) return;
        unlistenPick = await listen<DesignPickedElement & { label?: string }>('webtab-inspect-picked', (ev) => {
          if (ev.payload?.label && ev.payload.label !== activeNativeLabel) return;
          const payload = ev.payload;
          setPicked(payload);
          if (!payload.screenshot && payload.rect) {
            void nativeCaptureElement(activeNativeLabel, payload.rect).then((shot) => {
              if (!alive || !shot) return;
              setPicked((cur) => (cur === payload ? { ...cur, screenshot: shot } : cur));
            });
          }
        });
        unlistenCancel = await listen<{ label?: string }>('webtab-inspect-cancelled', (ev) => {
          if (ev.payload?.label && ev.payload.label !== activeNativeLabel) return;
          setDesignMode(false);
          setPicked(null);
        });
      })
      .catch(() => {});
    return () => {
      alive = false;
      unlistenPick?.();
      unlistenCancel?.();
    };
  }, [effectiveEngine, activeNativeLabel]);

  // Cmd/Ctrl+Shift+C toggles Design Mode; Escape exits Design Mode in standalone BrowserSessionView
  useEffect(() => {
    if (!canDesignMode) return;
    const onKey = (e: KeyboardEvent) => {
      if (isPrimaryMod(e) && e.shiftKey && !e.altKey && e.key.toLowerCase() === 'c') {
        if (document.querySelector('.modal-bg, .dlg-bg, .palette-scrim')) return;
        e.preventDefault();
        void toggleDesignMode();
      } else if (e.key === 'Escape' && designModeRef.current) {
        e.preventDefault();
        void toggleDesignMode(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [canDesignMode, toggleDesignMode]);
  const aiActing = copilotBusy && !cdpStatus?.paused;
  const [glow, setGlow] = useState(false);
  const lastAiToolRef = useRef('');
  if (aiActing && cdpStatus?.busy) lastAiToolRef.current = cdpStatus.busy;
  useEffect(() => {
    if (aiActing) {
      setGlow(true);
      return;
    }
    const timer = setTimeout(() => setGlow(false), 1200);
    return () => clearTimeout(timer);
  }, [aiActing]);

  const stopCopilot = async () => {
    const running = copilotChats.filter((s) => s.status === 'running' || s.status === 'starting');
    await Promise.all(running.map((s) => rpc(hostId, 'session.interrupt', { sessionId: s.id }).catch(errorToast)));
  };

  const openDevTools = useCallback(async () => {
    if (effectiveEngine === 'native') {
      if (!canUseNative) {
        toast(t('devtoolsDesktopOnly'));
        return;
      }
      if (!activeNativeLabel) {
        toast(t('nativeNoTabForDevtools'));
        return;
      }
      try {
        await nativeOpenDevTools(activeNativeLabel);
      } catch (e) {
        errorToast(e);
      }
      return;
    }
    if (!isTauri) {
      toast(t('devtoolsDesktopOnly'));
      return;
    }
    if (!cdpStatus?.running) {
      toast(t('devtoolsCdpNotRunning'));
      return;
    }
    try {
      const res = await hubCall<{ url: string }>('browser.devtools.open', { id: hostId, sessionId });
      openUrlExternal(res.url);
      toast(t('devtoolsOpenedToast'));
    } catch (e) {
      errorToast(e);
    }
  }, [canUseNative, effectiveEngine, activeNativeLabel, cdpStatus?.running, hostId, sessionId]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const k = e.key.toLowerCase();
      const isDevtoolsHotkey =
        e.key === 'F12' ||
        ((e.ctrlKey || e.metaKey) && e.shiftKey && k === 'i') ||
        (isMacPlatform() && e.metaKey && e.altKey && !e.ctrlKey && !e.shiftKey && (k === 'i' || e.code === 'KeyI'));
      if (!isDevtoolsHotkey) return;
      if (document.querySelector('.modal-bg, .palette')) return;
      e.preventDefault();
      void openDevTools();
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [openDevTools]);

  // Input queue for CDP canvas
  const inputQueue = useRef<object[]>([]);
  const sendingInput = useRef(false);
  const lastMoveRef = useRef(0);
  const flushInput = async () => {
    if (sendingInput.current || !inputQueue.current.length) return;
    sendingInput.current = true;
    const events = inputQueue.current.splice(0);
    try {
      await rpc(hostId, 'browser.view.input', { sessionId, events });
    } catch (e) {
      errorToast(e);
    } finally {
      sendingInput.current = false;
      if (inputQueue.current.length) void flushInput();
    }
  };
  const sendInput = (ev: object) => {
    inputQueue.current.push(ev);
    void flushInput();
  };

  const cdpControl = useCallback(
    async (action: string, params: Record<string, unknown> = {}) => {
      if (!cdpPersisted) return;
      setCdpBusy(true);
      try {
        if ((action === 'start' || action === 'open') && canUseNative && profileId) {
          await ensureNativeToCdpCookiesSynced(hostId, true, profileId);
        }
        const next = await rpc<BrowserViewStatus>(hostId, 'session.browserUse', { sessionId, action, ...params });
        if (next && typeof next === 'object') setCdpStatus(next);
      } catch (e) {
        errorToast(e);
      } finally {
        setCdpBusy(false);
      }
    },
    [cdpPersisted, canUseNative, profileId, hostId, sessionId],
  );

  const pageMinZoom = effectiveEngine === 'cdp' ? clampZoom(cdpStatus?.minZoom ?? MIN_ZOOM) : MIN_ZOOM;
  const pageMaxZoom = Math.max(
    pageMinZoom,
    effectiveEngine === 'cdp' ? clampZoom(cdpStatus?.maxZoom ?? MAX_ZOOM) : MAX_ZOOM,
  );
  const pageZoom = effectiveEngine === 'native' ? nativeZoom : clampZoom(cdpStatus?.zoom ?? 1, pageMinZoom, pageMaxZoom);
  const applyZoom = useCallback(
    (next: number) => {
      const clean = clampZoom(next, pageMinZoom, pageMaxZoom);
      if (Math.abs(clean - pageZoom) < 0.005) return;
      if (effectiveEngine === 'native') {
        if (!activeNativeLabel) return;
        setNativeZoom(clean);
        void nativeSetZoom(activeNativeLabel, clean).catch(errorToast);
        return;
      }
      void cdpControl('zoom', { zoom: clean });
    },
    [effectiveEngine, activeNativeLabel, cdpControl, pageMinZoom, pageMaxZoom, pageZoom],
  );

  const pointerAt = (e: { clientX: number; clientY: number }) => {
    const c = canvasRef.current!;
    const r = c.getBoundingClientRect();
    const w = frameMetaRef.current.deviceWidth || c.width;
    const h = frameMetaRef.current.deviceHeight || c.height;
    return {
      x: Math.round(((e.clientX - r.left) / r.width) * w),
      y: Math.round(((e.clientY - r.top) / r.height) * h),
    };
  };
  const canInput = effectiveEngine === 'cdp' && !!cdpStatus?.running && hasFrame;
  const touchRef = useRef<{ x: number; y: number; moved: boolean } | null>(null);
  const pointerHandlers = {
    onPointerDown: (e: React.PointerEvent<HTMLCanvasElement>) => {
      if (!canInput) return;
      if (designModeRef.current) {
        e.preventDefault();
        const pt = pointerAt(e);
        void rpc<DesignPickedElement>(hostId, 'browser.inspect.pick', { sessionId, x: pt.x, y: pt.y })
          .then((res) => setPicked(res))
          .catch(errorToast);
        return;
      }
      keysRef.current?.focus({ preventScroll: true });
      e.preventDefault();
      if (e.pointerType === 'touch') {
        touchRef.current = { x: e.clientX, y: e.clientY, moved: false };
        return;
      }
      e.currentTarget.setPointerCapture(e.pointerId);
      sendInput({
        type: 'mouse',
        event: 'down',
        ...pointerAt(e),
        button: BUTTON[e.button] ?? 'left',
        buttons: e.buttons,
        clickCount: e.detail || 1,
        modifiers: MOD(e),
      });
    },
    onPointerMove: (e: React.PointerEvent<HTMLCanvasElement>) => {
      if (!canInput) return;
      if (e.pointerType === 'touch') {
        const t0 = touchRef.current;
        if (!t0) return;
        const dx = t0.x - e.clientX;
        const dy = t0.y - e.clientY;
        if (!t0.moved && Math.hypot(dx, dy) < 8) return;
        const r = e.currentTarget.getBoundingClientRect();
        const scale = (frameMetaRef.current.deviceWidth || e.currentTarget.width) / r.width;
        touchRef.current = { x: e.clientX, y: e.clientY, moved: true };
        sendInput({ type: 'mouse', event: 'wheel', ...pointerAt(e), deltaX: dx * scale, deltaY: dy * scale });
        return;
      }
      const now = performance.now();
      if (!e.buttons && now - lastMoveRef.current < 50) return;
      lastMoveRef.current = now;
      sendInput({ type: 'mouse', event: 'move', ...pointerAt(e), buttons: e.buttons, modifiers: MOD(e) });
    },
    onPointerUp: (e: React.PointerEvent<HTMLCanvasElement>) => {
      if (!canInput) return;
      if (e.pointerType === 'touch') {
        const t0 = touchRef.current;
        touchRef.current = null;
        if (t0 && !t0.moved) {
          sendInput({ type: 'mouse', event: 'down', ...pointerAt(e), button: 'left', buttons: 1, clickCount: 1 });
          sendInput({ type: 'mouse', event: 'up', ...pointerAt(e), button: 'left', buttons: 0, clickCount: 1 });
        }
        return;
      }
      sendInput({
        type: 'mouse',
        event: 'up',
        ...pointerAt(e),
        button: BUTTON[e.button] ?? 'left',
        buttons: e.buttons,
        clickCount: e.detail || 1,
        modifiers: MOD(e),
      });
    },
    onContextMenu: (e: React.MouseEvent) => e.preventDefault(),
  };

  const cdpZoomAccRef = useRef(createSteppedWheelAccumulator());
  const cdpWheelRef = useRef<(e: WheelEvent) => void>(() => {});
  cdpWheelRef.current = (e: WheelEvent) => {
    const isZoomGesture = (e.ctrlKey && !e.metaKey) || (isMacPlatform() && e.metaKey && !e.ctrlKey);
    if (isZoomGesture) {
      e.preventDefault();
      e.stopPropagation();
      if (canInput) {
        const dir = cdpZoomAccRef.current.push(e);
        if (dir !== 0) {
          const next = stepZoom(pageZoom, dir, pageMinZoom, pageMaxZoom);
          if (Math.abs(next - pageZoom) >= 0.005) applyZoom(next);
        }
      }
      return;
    }
    if (!canInput) return;
    e.preventDefault();
    const k = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 600 : 1;
    sendInput({
      type: 'mouse',
      event: 'wheel',
      ...pointerAt(e),
      deltaX: e.deltaX * k,
      deltaY: e.deltaY * k,
      modifiers: MOD(e),
    });
  };

  useEffect(() => {
    if (engineErr || effectiveEngine === 'native') return;
    const canvas = canvasRef.current;
    if (!canvas) return;
    const onWheel = (e: WheelEvent) => cdpWheelRef.current(e);
    canvas.addEventListener('wheel', onWheel, { passive: false });
    return () => canvas.removeEventListener('wheel', onWheel);
  }, [effectiveEngine, engineErr]);

  const keyHandlers = {
    onKeyDown: (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      const k = e.key.toLowerCase();
      if (
        e.key === 'F12' ||
        ((e.ctrlKey || e.metaKey) && e.shiftKey && k === 'i') ||
        (isMacPlatform() && e.metaKey && e.altKey && !e.ctrlKey && !e.shiftKey && (k === 'i' || e.code === 'KeyI'))
      ) {
        e.preventDefault();
        e.stopPropagation();
        void openDevTools();
        return;
      }
      if (!canInput || composingRef.current || isImeComposing(e) || e.key === 'Dead') return;
      // Let native Cmd+V / Ctrl+V fire `onPaste` on the hidden textarea so pasted text works on macOS and remote Chrome
      if (isPrimaryMod(e) && !e.altKey && !e.shiftKey && k === 'v') return;
      e.preventDefault();
      const macAltChar = isMacPlatform() && e.altKey && !e.ctrlKey && !e.metaKey;
      const printable = e.key.length === 1 && !e.ctrlKey && !e.metaKey && (!e.altKey || macAltChar);
      const text = printable ? e.key : e.key === 'Enter' ? '\r' : '';
      sendInput({ type: 'key', event: 'down', key: e.key, code: e.code, keyCode: e.keyCode, text, modifiers: MOD(e), repeat: e.repeat });
    },
    onKeyUp: (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (!canInput || composingRef.current || isImeComposing(e)) return;
      if (isPrimaryMod(e) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'v') return;
      e.preventDefault();
      sendInput({ type: 'key', event: 'up', key: e.key, code: e.code, keyCode: e.keyCode, modifiers: MOD(e) });
    },
    onCompositionStart: () => {
      composingRef.current = true;
    },
    onCompositionEnd: (e: React.CompositionEvent<HTMLTextAreaElement>) => {
      composingRef.current = false;
      if (canInput && e.data) sendInput({ type: 'text', text: e.data });
      e.currentTarget.value = '';
    },
    onInput: (e: React.FormEvent<HTMLTextAreaElement>) => {
      const el = e.currentTarget;
      if (composingRef.current) return;
      if (canInput && el.value) sendInput({ type: 'text', text: el.value });
      el.value = '';
    },
    onPaste: (e: React.ClipboardEvent<HTMLTextAreaElement>) => {
      e.preventDefault();
      const text = e.clipboardData.getData('text/plain');
      if (canInput && text) sendInput({ type: 'text', text });
    },
  };

  const [address, setAddress] = useState(activeUrl);
  const [editingAddr, setEditingAddr] = useState(false);
  const addrInputRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (!editingAddr) setAddress(activeUrl || '');
  }, [activeUrl, editingAddr]);

  const openUrlInSession = async (raw: string) => {
    const clean = normalizeUrl(raw);
    if (!clean || awaitingCdpUpgrade) return;
    if (effectiveEngine === 'native') {
      selfNavRef.current = null;
      if (clean !== activeNativeTab.url) {
        const navSeq = bumpNativeNavSeq(`${key}:${activeNativeTab.id}`);
        pendingNavByTabRef.current.set(activeNativeTab.id, { url: clean, navSeq });
        setNativeLoading(true);
      } else if (!pendingNavByTabRef.current.has(activeNativeTab.id)) {
        setNativeReload((n) => n + 1);
      }
      setNativeTabs((prev) => {
        const next = prev.map((x) => (x.id === activeNativeTab.id ? { ...x, url: clean } : x));
        schedulePersistTabs(next, activeNativeTab.id);
        return next;
      });
      return;
    }
    setNativeTabs((prev) => {
      const next = prev.map((x) => (x.id === nativeActiveId ? { ...x, url: clean } : x));
      schedulePersistTabs(next, nativeActiveId);
      return next;
    });
    await cdpControl('open', { url: clean });
  };

  const addNewTab = async (initialUrl?: string) => {
    if (awaitingCdpUpgrade) return;
    const clean = initialUrl ? normalizeUrl(initialUrl) : '';
    if (effectiveEngine === 'native' || !cdpStatus?.running) {
      selfNavRef.current = null;
      setNativeZoom(1);
      const newId = `tab-${Date.now().toString(36)}`;
      if (clean) {
        const navSeq = bumpNativeNavSeq(`${key}:${newId}`);
        if (effectiveEngine === 'native') {
          pendingNavByTabRef.current.set(newId, { url: clean, navSeq });
          setNativeLoading(true);
        } else {
          setNativeLoading(false);
        }
      } else {
        setNativeLoading(false);
      }
      setNativeTabs((prev) => {
        const next = [...prev, { id: newId, url: clean, title: '' }];
        setNativeActiveId(newId);
        schedulePersistTabs(next, newId);
        return next;
      });
      if (!clean) setTimeout(() => addrInputRef.current?.focus(), 0);
      return;
    }
    setCdpBusy(true);
    try {
      if (clean && canUseNative && profileId) {
        await ensureNativeToCdpCookiesSynced(hostId, true, profileId);
      }
      await rpc(hostId, 'browser.session.tabs', {
        sessionId,
        action: 'new',
        ...(clean ? { url: clean } : {}),
      });
      if (!clean) setTimeout(() => addrInputRef.current?.focus(), 0);
    } catch (e) {
      errorToast(e);
    } finally {
      setCdpBusy(false);
    }
  };

  const selectTab = async (tabId: string) => {
    if (effectiveEngine === 'native' || !cdpStatus?.running) {
      if (tabId !== nativeActiveId) {
        selfNavRef.current = null;
        setNativeLoading(pendingNavByTabRef.current.has(tabId));
        setNativeZoom(1);
        setNativeActiveId(tabId);
        schedulePersistTabs(nativeTabs, tabId);
      }
      return;
    }
    setCdpBusy(true);
    try {
      await rpc(hostId, 'browser.session.tabs', { sessionId, action: 'select', tab: tabId });
    } catch (e) {
      errorToast(e);
    } finally {
      setCdpBusy(false);
    }
  };

  const closeTab = async (tabId: string, e?: React.MouseEvent) => {
    e?.stopPropagation();
    if (cdpTabs.length <= 1) return;
    if (effectiveEngine === 'native' || !cdpStatus?.running) {
      pendingNavByTabRef.current.delete(tabId);
      if (nativeActiveId === tabId) {
        selfNavRef.current = null;
        setNativeLoading(false);
        setNativeZoom(1);
      }
      setNativeTabs((prev) => {
        if (prev.length <= 1) return prev;
        const idx = prev.findIndex((x) => x.id === tabId);
        const next = prev.filter((x) => x.id !== tabId);
        const nextActive = nativeActiveId === tabId ? next[Math.max(0, idx - 1)].id : nativeActiveId;
        setNativeActiveId(nextActive);
        schedulePersistTabs(next, nextActive);
        return next;
      });
      return;
    }
    setCdpBusy(true);
    try {
      await rpc(hostId, 'browser.session.tabs', { sessionId, action: 'close', tab: tabId });
    } catch (err) {
      errorToast(err);
    } finally {
      setCdpBusy(false);
    }
  };
  const closeActiveTabRef = useRef<() => boolean>(() => false);
  closeActiveTabRef.current = () => {
    if (cdpTabs.length <= 1 || !curTab?.id) return false;
    void closeTab(curTab.id);
    return true;
  };
  useEffect(() => {
    const onCloseActiveTab = (ev: Event) => {
      if (ev.defaultPrevented) return;
      if (closeActiveTabRef.current()) ev.preventDefault();
    };
    window.addEventListener('yi-console:close-active-tab', onCloseActiveTab);
    return () => window.removeEventListener('yi-console:close-active-tab', onCloseActiveTab);
  }, []);

  const switchEngine = async (to: 'native' | 'cdp') => {
    if (!meta || switching || !canUseNative || to === effectiveEngine) return;
    setSwitching(true);
    setEngineErr('');
    try {
      if (to === 'cdp') {
        pendingNativeImportRef.current = null;
        deferredImportToastRef.current = false;
        cancelPersistTabs();
        nativeTabsCache.delete(key);
        const startKey = `${key}:cdp:${retrySeq}`;
        setCdpTabsReady(false);
        const beforeState = nativeStorageId
          ? await nativeProfileCookiesState(nativeStorageId).catch(() => ({ mtimeMs: 0, hasLiveWebview: false }))
          : { mtimeMs: 0, hasLiveWebview: false };
        const cookies = activeNativeLabel
          ? await nativeCookiesList(activeNativeLabel, true).catch(() =>
              nativeStorageId ? nativeProfileCookiesList(nativeStorageId).catch(() => []) : [],
            )
          : nativeStorageId
            ? await nativeProfileCookiesList(nativeStorageId).catch(() => [])
            : [];
        const snapshotTabs = nativeTabs;
        autoStartKeyRef.current = startKey;
        inFlightStartKeyRef.current = startKey;
        await rpc(hostId, 'browser.session.update', {
          sessionId,
          engine: 'cdp',
          tabs: snapshotTabs,
          activeTab: nativeActiveId,
        });
        // Guarantee no resident native WebView2 instances remain parked after switching this session to CDP
        closeWebTabsMatching((k) => k.startsWith(`bs:${hostId}:${sessionId}:`));
        let migrated = 0;
        let importSucceeded = cookies.length === 0;
        if (cookies.length > 0) {
          try {
            const imp = await rpc<{ imported: number }>(hostId, 'browser.session.cookies', {
              sessionId,
              action: 'import',
              cookies,
            });
            migrated = imp.imported ?? 0;
            importSucceeded = true;
          } catch {
            importSucceeded = false;
          }
        }
        if (meta.profileId && importSucceeded) {
          await recordNativeToCdpSyncSnapshot(hostId, true, meta.profileId, cookies, beforeState.mtimeMs);
        }
        try {
          if (snapshotTabs.some((x) => /^https?:/i.test(x.url))) {
            await rpc(hostId, 'browser.session.tabs', {
              sessionId,
              action: 'start',
              tabs: snapshotTabs,
              activeTab: nativeActiveId,
            });
          }
          if (inFlightStartKeyRef.current === startKey) inFlightStartKeyRef.current = '';
          setCdpTabsReady(true);
        } catch (err) {
          if (inFlightStartKeyRef.current === startKey) inFlightStartKeyRef.current = '';
          throw err;
        }
        toast(t('switchedToCdpMigrated', { count: migrated }));
      } else {
        cancelPersistTabs();
        void hubCall('browser.devtools.close', { id: hostId, sessionId }).catch(() => {});
        const res = await rpc<{ cookies: BrowserCookie[] }>(hostId, 'browser.session.cookies', {
          sessionId,
          action: 'list',
          all: true,
        }).catch(() => ({ cookies: [] }));
        const snapshotTabs = cdpTabs.map((x) => ({ id: x.id, url: x.url, title: x.title }));
        const nextNativeTabs = snapshotTabs.length ? snapshotTabs : [{ id: 'tab-1', url: '', title: '' }];
        const snapshotActive = curTab.id || nextNativeTabs[0].id;
        const activeTabObj = nextNativeTabs.find((x) => x.id === snapshotActive) ?? nextNativeTabs[0];
        const activeHasHttp = /^https?:/i.test(activeTabObj?.url ?? '');
        const cookies = res.cookies ?? [];
        const shouldNotifySwitchNow = cookies.length === 0 || !activeHasHttp;
        pendingNativeImportRef.current = cookies.length > 0 ? { cookies, switchNotified: shouldNotifySwitchNow } : null;
        deferredImportToastRef.current = false;
        if (meta.profileId) {
          nativeTabsCache.set(key, { profileId: meta.profileId, tabs: nextNativeTabs, activeId: snapshotActive });
        }
        setNativeTabs(nextNativeTabs);
        setNativeActiveId(snapshotActive);
        lastSavedTabsJsonRef.current = JSON.stringify({ tabs: nextNativeTabs, activeTab: snapshotActive });
        await rpc(hostId, 'browser.session.update', {
          sessionId,
          engine: 'native',
          tabs: nextNativeTabs,
          activeTab: snapshotActive,
        });
        if (shouldNotifySwitchNow) {
          toast(t('switchedToNative'));
        }
      }
    } catch (e) {
      pendingNativeImportRef.current = null;
      deferredImportToastRef.current = false;
      setEngineErr(errText(e));
      errorToast(e);
    } finally {
      setSwitching(false);
    }
  };

  const renameContainer = async () => {
    if (!meta) return;
    const next = (await askText({ title: t('renameContainer'), value: meta.profileName, okText: t('save') }))?.trim();
    if (!next || next === meta.profileName) return;
    try {
      await rpc(hostId, 'browser.profiles.update', { id: meta.profileId, name: next, color: meta.color });
      notifyBrowserProfilesUpdated(hostId);
    } catch (e) {
      errorToast(e);
    }
  };

  const clearContainerScope = async (target: 'cache' | 'cookies' | 'all') => {
    if (!meta) return;
    const title = target === 'cache' ? t('clearCacheConfirmTitle') : target === 'cookies' ? t('clearCookiesConfirmTitle') : t('clearAllConfirmTitle');
    const message = target === 'cache' ? t('clearCacheConfirmMsg') : target === 'cookies' ? t('clearCookiesConfirmMsg') : t('clearAllConfirmMsg');
    const ok = await askConfirm({ title, message, okText: t('confirmClear'), danger: target !== 'cache' });
    if (!ok) return;
    try {
      if (target === 'cookies' || target === 'all') {
        pendingNativeImportRef.current = null;
        deferredImportToastRef.current = false;
        resetNativeSyncState(hostId, meta.profileId);
        await drainNativeSync(hostId, meta.profileId);
      }
      await rpc(hostId, 'browser.session.clearData', {
        sessionId,
        cookies: target === 'cookies' || target === 'all',
        cache: target === 'cache' || target === 'all',
      });
      if (canUseNative && nativeStorageId) {
        await nativeClearProfileData(nativeStorageId, target);
      }
      if (effectiveEngine === 'native' && activeNativeLabel) {
        setNativeReload((n) => n + 1);
      }
      toast(t('dataCleared'));
    } catch (e) {
      errorToast(e);
    }
  };

  const qualityMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu(
      { clientX: r.right - 200, clientY: r.bottom + 4 },
      [
        { label: tu('qualityAuto'), active: quality === null, run: () => setQuality(null) },
        { label: tu('qualityLow'), active: quality === 'low', run: () => setQuality('low') },
        { label: tu('qualityMedium'), active: quality === 'medium', run: () => setQuality('medium') },
        { label: tu('qualityHigh'), active: quality === 'high', run: () => setQuality('high') },
      ],
    );
  };

  const sizeMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    const b = boxRef.current;
    const aw = Math.max(MIN_SIZE, Math.floor(b?.clientWidth ?? 0));
    const ah = Math.max(MIN_SIZE, Math.floor(b?.clientHeight ?? 0));
    const cw = frameMetaRef.current.deviceWidth ?? 0;
    const ch = frameMetaRef.current.deviceHeight ?? 0;
    const device = cdpStatus?.device ?? null;
    const near = (w: number, h: number) => !device && Math.abs(cw - w) <= 20 && Math.abs(ch - h) <= 2;
    const size = (w: number, h: number) => void cdpControl('size', { width: w, height: h });
    openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, [
      { label: tu('sizeFit'), hint: `${aw}×${ah}`, icon: 'fit', active: near(aw, ah), run: () => size(aw, ah) },
      ...RATIOS.map(([rw, rh]) => {
        const [w, h] = ratioSize(rw, rh, aw, ah);
        return { label: `${rw}:${rh}`, hint: `${w}×${h}`, active: near(w, h) && !near(aw, ah), run: () => size(w, h) };
      }),
      '-',
      ...DEVICES.map((d) => ({ label: d, active: device === d, run: () => void cdpControl('size', { device: d }) })),
      '-',
      {
        label: tu('sizeCustom'),
        hint: cw && ch ? `${cw}×${ch}` : undefined,
        run: async () => {
          const v = await askText({ title: tu('sizeCustomTitle'), value: cw && ch ? `${cw}x${ch}` : '1280x720', placeholder: '1280x720' });
          const m = v?.trim().match(/^(\d+)\s*[x×*, ]\s*(\d+)$/i);
          if (m) size(Number(m[1]), Number(m[2]));
        },
      },
      { label: tu('sizeDefault'), run: () => void cdpControl('size') },
    ]);
  };

  const pillMenu = (e: React.MouseEvent<HTMLElement>) => {
    if (!meta) return;
    const r = e.currentTarget.getBoundingClientRect();
    openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, [
      ...(canUseNative
        ? [
            {
              label: effectiveEngine === 'native' ? t('switchToCdpWithMigrate') : t('switchToNativeWithMigrate'),
              icon: 'swap',
              disabled: switching,
              run: () => void switchEngine(effectiveEngine === 'native' ? 'cdp' : 'native'),
            },
          ]
        : [
            {
              label: isLocalHost ? t('remoteCdpOnlyHint') : t('remoteHostCdpOnlyHint'),
              icon: 'globe',
              disabled: true,
              run: () => {},
            },
          ]),
      '-',
      { label: t('renameContainer'), icon: 'edit', run: () => void renameContainer() },
      { label: t('manageContainersTitle'), icon: 'layers', run: () => openBrowserProfileModal(hostId) },
      {
        label: showBookmarksBar ? t('hideBookmarksBar') : t('showBookmarksBar'),
        icon: 'star',
        run: () => setShowBookmarksBar(!showBookmarksBar),
      },
      { label: t('openDevtoolsMenu'), icon: 'code', run: () => void openDevTools() },
      '-',
      { label: t('clearCache'), icon: 'refresh', run: () => void clearContainerScope('cache') },
      { label: t('clearCookies'), icon: 'cookie', run: () => void clearContainerScope('cookies') },
      { label: t('clearAllData'), icon: 'trash', danger: true, run: () => void clearContainerScope('all') },
    ]);
  };

  const cdpStatusLabel = useMemo(() => {
    if (!cdpStatus) return '';
    if (cdpStatus.paused) return tu('viewPaused');
    if (aiActing || glow) {
      return tu('viewAiActing', { tool: (cdpStatus.busy || lastAiToolRef.current || 'browser').replace(/^browser_/, '') });
    }
    if (!cdpStatus.running) return tu('viewNotStarted');
    if (!cdpStatus.headless) return tu('viewHeaded');
    return cdpStatus.loading ? tu('viewLoading') : tu('viewIdle');
  }, [aiActing, cdpStatus, glow, lang]); // eslint-disable-line react-hooks/exhaustive-deps

  if (!meta) {
    return <div className="center-msg">{t('missingBrowserMeta')}</div>;
  }

  const runningCdp = effectiveEngine === 'cdp' && !!cdpStatus?.running;
  const isBlankUrl = !activeUrl || activeUrl === 'about:blank';
  const showStartPage = isBlankUrl && !(effectiveEngine === 'cdp' && (cdpStatus?.loading || cdpStatus?.busy));
  const nativeReady =
    effectiveEngine === 'native' &&
    !!nativeResolved &&
    'src' in nativeResolved &&
    nativeResolved.forTab === activeNativeTab.id;

  return (
    <div
      ref={splitRef}
      className={`bs-page bs-accent-${meta.color || 'blue'}`}
      style={{ '--bs-drawer-w': `${drawerW}px` } as React.CSSProperties}
    >
      <div className="bs-main">
        {/* Multi-tab strip + container/engine pill */}
        <div className="bs-tabs">
          <div className="bs-tabs-scroll" role="tablist">
            {cdpTabs.map((tab) => {
              const active = !!tab.current;
              return (
                <div
                  key={tab.id}
                  role="tab"
                  aria-selected={active}
                  tabIndex={0}
                  className={`bs-tab ${active ? 'active' : ''}`}
                  title={tab.url || tb('newTab')}
                  onClick={() => void selectTab(tab.id)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') void selectTab(tab.id);
                  }}
                >
                  <Icon name="globe" size={12} />
                  <span className="truncate">{tabDisplayTitle(tab)}</span>
                  {cdpTabs.length > 1 && (
                    <button
                      type="button"
                      className="bs-tab-close"
                      title={t('closeTab')}
                      onClick={(ev) => void closeTab(tab.id, ev)}
                    >
                      <Icon name="x" size={11} />
                    </button>
                  )}
                </div>
              );
            })}
            <button type="button" className="bs-tab-add" title={t('newTab')} disabled={awaitingCdpUpgrade} onClick={() => void addNewTab()}>
              <Icon name="plus" size={13} />
            </button>
          </div>
          <button
            type="button"
            className="bs-pill"
            title={t('containerEnginePillTip')}
            onClick={pillMenu}
          >
            <span className={`bs-dot bs-bg-${meta.color || 'blue'}`} />
            <span className="truncate">{meta.profileName}</span>
            <span className="bs-pill-sep">·</span>
            <span className="bs-pill-eng">{effectiveEngine === 'native' ? t('engineNativeShort') : 'CDP'}</span>
            {(switching || awaitingCdpUpgrade) && <span className="spinner mini" />}
            <Icon name="down" size={11} />
          </button>
        </div>

        {/* Navigation bar */}
        <div className="wb-bar bs-nav">
          <button
            type="button"
            className="icon-btn"
            title={tb('back')}
            disabled={effectiveEngine === 'native' ? !activeNativeTab.url : !runningCdp || cdpBusy}
            onClick={() => {
              if (effectiveEngine === 'native') {
                pendingNavByTabRef.current.delete(activeNativeTab.id);
                setNativeNav((v) => ({ n: v.n + 1, action: 'back' }));
              } else void cdpControl('back');
            }}
          >
            <Icon name="back" size={14} />
          </button>
          <button
            type="button"
            className="icon-btn"
            title={tb('forward')}
            disabled={effectiveEngine === 'native' ? !activeNativeTab.url : !runningCdp || cdpBusy}
            onClick={() => {
              if (effectiveEngine === 'native') {
                pendingNavByTabRef.current.delete(activeNativeTab.id);
                setNativeNav((v) => ({ n: v.n + 1, action: 'forward' }));
              } else void cdpControl('forward');
            }}
          >
            <Icon name="forward" size={14} />
          </button>
          <button
            type="button"
            className="icon-btn"
            title={tb('reload')}
            disabled={effectiveEngine === 'native' ? !activeNativeTab.url : !runningCdp || cdpBusy}
            onClick={() => {
              if (effectiveEngine === 'native') {
                pendingNavByTabRef.current.delete(activeNativeTab.id);
                setNativeReload((n) => n + 1);
              } else void cdpControl('reload');
            }}
          >
            <Icon name="refresh" size={14} />
          </button>
          <div ref={addrWrapRef} className="bs-addr-wrap">
            <form
              className="wb-addr"
              onSubmit={(e) => {
                e.preventDefault();
                setEditingAddr(false);
                addrInputRef.current?.blur();
                if (address.trim()) void openUrlInSession(address);
              }}
            >
              {(effectiveEngine === 'native' ? nativeLoading : Boolean(awaitingCdpUpgrade || cdpStatus?.loading || cdpStatus?.busy)) && <span className="spinner" />}
              <input
                ref={addrInputRef}
                value={address}
                disabled={awaitingCdpUpgrade}
                onChange={(e) => setAddress(e.target.value)}
                onFocus={(e) => {
                  setEditingAddr(true);
                  e.target.select();
                }}
                onBlur={() => setEditingAddr(false)}
                placeholder={isLocalHost ? tb('addressOrPortEG') : tb('addressOrPortRemote', { name: host?.config.name ?? tb('theHostFallback') })}
                aria-label={tb('address')}
                spellCheck={false}
              />
              <BrowserZoomControl
                zoom={pageZoom}
                minZoom={pageMinZoom}
                maxZoom={pageMaxZoom}
                disabled={effectiveEngine === 'native' ? !activeNativeLabel || isBlankUrl : !runningCdp || cdpBusy}
                onChange={applyZoom}
              />
              <button
                type="button"
                className={`bs-star-btn ${matchedBookmark ? 'starred' : ''}`}
                title={matchedBookmark ? t('bookmarkEditTooltip') : t('bookmarkAddTooltip')}
                aria-label={matchedBookmark ? t('bookmarkEditTooltip') : t('bookmarkAddTooltip')}
                onClick={() => {
                  cancelAutoPop();
                  handleDlOpenChange(false);
                  void handleStarClick();
                }}
              >
                <Icon name="star" size={14} />
              </button>
            </form>
            <BookmarkStarPopover
              open={bmPopState !== null}
              state={bmPopState}
              anchorRef={addrWrapRef}
              hostId={hostId}
              bookmarks={bookmarks}
              onClose={() => setBmPopState(null)}
              onSaved={(bm) => setBookmarks((prev) => prev.map((x) => (x.id === bm.id ? bm : x)))}
              onDeleted={(id) => setBookmarks((prev) => prev.filter((x) => x.id !== id && x.parentId !== id))}
              onFolderCreated={(folder) => setBookmarks((prev) => [...prev, folder])}
            />
          </div>
          <button
            type="button"
            className="icon-btn hide-mobile"
            title={tb('copyAddress')}
            disabled={!activeUrl}
            onClick={() => activeUrl && void writeClipboard(activeUrl).then(() => toast(tb('copied')))}
          >
            <Icon name="copy" size={14} />
          </button>
          {activeUrl && (
            <button
              type="button"
              className="icon-btn hide-mobile"
              title={tb('openInSystemBrowser')}
              onClick={() => openUrlExternal(activeUrl)}
            >
              <Icon name="external" size={14} />
            </button>
          )}
          {effectiveEngine === 'cdp' && (
            <>
              <button
                type="button"
                className="icon-btn hide-mobile"
                title={tu('sizeMenu')}
                disabled={!runningCdp || cdpBusy}
                onClick={sizeMenu}
              >
                <Icon name="maximize" size={14} />
              </button>
              <button type="button" className="icon-btn hide-mobile" title={tu('quality')} onClick={qualityMenu}>
                <Icon name="settings" size={14} />
              </button>
              {isLocalHost && hasDisplay && runningCdp && (
                <button
                  type="button"
                  className="icon-btn hide-mobile"
                  title={cdpStatus?.headless ? tu('viewHeadedButton') : tu('viewHeadlessButton')}
                  disabled={cdpBusy}
                  onClick={() => void cdpControl(cdpStatus?.headless ? 'headed' : 'headless')}
                >
                  <Icon name={cdpStatus?.headless ? 'external' : 'minimize'} size={14} />
                </button>
              )}
            </>
          )}
          {canDesignMode && (
            <button
              type="button"
              className={`dm-toggle-pill ${designMode ? 'active' : ''}`}
              title={tu('designModeToggleHint')}
              aria-pressed={designMode}
              onClick={() => void toggleDesignMode()}
            >
              <Icon name="target" size={13} />
              <span className="dm-toggle-label">{tu('pickElementShort')}</span>
            </button>
          )}
          <button
            type="button"
            className="icon-btn hide-mobile bs-devtools-btn"
            title={t('openDevtoolsTooltip')}
            onClick={() => void openDevTools()}
          >
            <Icon name="code" size={14} />
          </button>
          <span className="head-sep" aria-hidden="true" />
          <button
            type="button"
            className={`bs-drawer-btn ${drawer === 'cookies' ? 'active' : ''}`}
            aria-pressed={drawer === 'cookies'}
            title={t('cookiesDrawerButton')}
            onClick={() => setDrawerMode(drawer === 'cookies' ? 'none' : 'cookies')}
          >
            <Icon name="cookie" size={14} />
            <span className="hide-mobile">{t('cookiesShort')}</span>
          </button>
          <button
            type="button"
            className={`bs-drawer-btn ${drawer === 'copilot' ? 'active' : ''}`}
            aria-pressed={drawer === 'copilot'}
            title={t('copilotDrawerButton')}
            onClick={() => setDrawerMode(drawer === 'copilot' ? 'none' : 'copilot')}
          >
            <Icon name="bot" size={14} />
            <span className="hide-mobile">{t('copilotShort')}</span>
            {copilotBusy && <span className="bs-live-dot" />}
          </button>
          <BrowserDownloadsControl
            hostId={hostId}
            effectiveEngine={effectiveEngine}
            isLocalHost={isLocalHost}
            downloads={effectiveDownloads}
            downloadsDir={effectiveEngine === 'cdp' ? downloadsDir : ''}
            loading={downloadsLoading}
            unreadCount={unreadDownloads}
            open={dlPopOpen}
            onOpenChange={handleDlOpenChange}
            onInteract={cancelAutoPop}
            onCancel={effectiveEngine === 'native' ? cancelDownloadItem : undefined}
            onDelete={deleteDownloadItem}
            onClear={clearDownloads}
          />
        </div>

        {/* Chrome-style global bookmarks bar */}
        <BrowserBookmarksBar
          bookmarks={bookmarks}
          visible={showBookmarksBar}
          activeUrl={activeUrl}
          activeTitle={curTab.title || ''}
          hostId={hostId}
          onOpenUrl={(u) => void openUrlInSession(u)}
          onOpenNewTab={(u) => void addNewTab(u)}
          onEditBookmark={(bm) => {
            cancelAutoPop();
            handleDlOpenChange(false);
            setBmPopState({ bookmark: bm, isNew: false });
          }}
          onBookmarksChanged={() => void loadBookmarks()}
          onHideBar={() => setShowBookmarksBar(false)}
        />

        {/* CDP status & dialog strips */}
        {effectiveEngine === 'cdp' && runningCdp && (
          <div className={`aiweb-status ${aiActing || glow ? 'acting' : ''} ${cdpStatus?.paused ? 'paused' : ''}`} role="status">
            <span className="aiweb-dot" />
            <span className="truncate">{cdpStatusLabel}</span>
            {cdpStatus?.frame && <span className="muted truncate">{tu('viewInFrame', { frame: cdpStatus.frame })}</span>}
            {cdpStatus?.title && <span className="muted truncate aiweb-title">{cdpStatus.title}</span>}
          </div>
        )}
        {effectiveEngine === 'cdp' && cdpStatus?.dialog && (
          <div className="aiweb-dialog" role="alertdialog">
            <div>
              <strong>{tu('viewDialog', { kind: cdpStatus.dialog.kind })}</strong> {cdpStatus.dialog.message}
            </div>
            {cdpStatus.dialog.kind === 'prompt' && (
              <input value={promptText} placeholder={cdpStatus.dialog.defaultPrompt} onChange={(e) => setPromptText(e.target.value)} />
            )}
            <div className="dlg-actions">
              <button type="button" className="btn" onClick={() => sendInput({ type: 'dialog', accept: false })}>
                {tu('viewDismiss')}
              </button>
              <button
                type="button"
                className="btn primary"
                onClick={() =>
                  sendInput({
                    type: 'dialog',
                    accept: true,
                    ...(cdpStatus.dialog!.kind === 'prompt' ? { text: promptText || cdpStatus.dialog!.defaultPrompt } : {}),
                  })
                }
              >
                {tu('viewAccept')}
              </button>
            </div>
          </div>
        )}

        {/* Main viewport */}
        <div className="bs-stage" ref={boxRef}>
          {engineErr ? (
            <div className="wp-empty bs-err-card">
              <div className="wp-empty-title">{t('browserStartFailed')}</div>
              <div className="muted small bs-err-msg">{engineErr}</div>
              {effectiveEngine === 'cdp' && (
                <div className="muted small bs-err-hint">
                  {!isLocalHost ? t('remoteCdpLaunchHint') : t('localCdpLaunchHint')}
                </div>
              )}
              <div className="bs-err-actions">
                {effectiveEngine === 'cdp' && (
                  <button
                    type="button"
                    className="btn primary small"
                    onClick={() => openSettings({ hostId, section: 'ai' })}
                  >
                    <Icon name="settings" size={13} />
                    <span>{t('openHostBrowserSettings')}</span>
                  </button>
                )}
                <button
                  type="button"
                  className="btn small"
                  onClick={() => {
                    setEngineErr('');
                    upgradedKeyRef.current = '';
                    autoStartKeyRef.current = '';
                    inFlightStartKeyRef.current = '';
                    setRetrySeq((n) => n + 1);
                  }}
                >
                  <Icon name="refresh" size={13} />
                  <span>{t('retry')}</span>
                </button>
              </div>
            </div>
          ) : effectiveEngine === 'native' ? (
            showStartPage ? (
              <BrowserStartPage hostId={hostId} isLocal={isLocalHost} onOpen={(u) => void openUrlInSession(u)} />
            ) : nativeResolved && 'error' in nativeResolved ? (
              <div className="wp-empty">
                <div className="wp-empty-title">{tb('cannotOpenThisAddress')}</div>
                <div className="muted small">{nativeResolved.error}</div>
              </div>
            ) : nativeReady && 'src' in nativeResolved! ? (
              <NativeWeb
                key={nativePoolKey(activeNativeTab.id)}
                src={nativeResolved.src}
                navSeq={nativeResolved.navSeq}
                poolKey={nativePoolKey(activeNativeTab.id)}
                resident
                profileId={nativeStorageId}
                downloadKey={key}
                reload={nativeReload}
                nav={nativeNav}
                onEvent={handleNativeWebEvent}
                onLabelReady={handleNativeLabelReady}
                onNavSettled={(seq) => handleNativeNavSettled(activeNativeTab.id, seq)}
                consumeInitialCookies={consumePendingNativeCookies}
                onInitialCookiesImported={handleInitialCookiesImported}
                onInitialCookiesError={handleInitialCookiesError}
              />
            ) : (
              <div className="wb-native" />
            )
          ) : (
            <>
              <div className={`aiweb-stage ${hasFrame && runningCdp && !showStartPage ? '' : 'hidden'} ${glow ? 'glow' : ''} ${designMode ? 'design-mode' : ''}`}>
                <canvas ref={canvasRef} className="aiweb-canvas" tabIndex={-1} aria-label={tu('viewCanvas')} {...pointerHandlers} />
                {cdpStatus?.pointer && hasFrame && !showStartPage && (
                  <AiCursor
                    p={cdpStatus.pointer}
                    w={frameMetaRef.current.deviceWidth || canvasRef.current?.width || 1}
                    h={frameMetaRef.current.deviceHeight || canvasRef.current?.height || 1}
                  />
                )}
              </div>
              {glow && (
                <div className="aiweb-acting" role="status">
                  <span className="aiweb-acting-dot" />
                  <span>{tu('viewActingBanner')}</span>
                  {copilotBusy && (
                    <button type="button" className="aiweb-stop" title={tu('viewStopHint')} onClick={() => void stopCopilot()}>
                      <Icon name="stop" size={12} /> {tu('viewStop')}
                    </button>
                  )}
                </div>
              )}
              <textarea
                ref={keysRef}
                className="aiweb-keys"
                aria-label={tu('viewKeyboard')}
                autoCapitalize="off"
                autoComplete="off"
                spellCheck={false}
                {...keyHandlers}
              />
              {showStartPage && !awaitingCdpUpgrade ? (
                <BrowserStartPage
                  hostId={hostId}
                  isLocal={isLocalHost}
                  onOpen={(u) => void openUrlInSession(u)}
                />
              ) : !(hasFrame && runningCdp) ? (
                <div className="wp-empty aiweb-empty">
                  {!connected || awaitingCdpUpgrade || !cdpStatus ? (
                    <div className="muted small">{tu('viewConnecting')}</div>
                  ) : !runningCdp ? (
                    <>
                      <div className="wp-empty-title">{tu('viewNotStartedTitle')}</div>
                      <div className="muted small">{tu('viewNotStartedHint')}</div>
                      <button
                        type="button"
                        className="btn"
                        disabled={cdpBusy}
                        onClick={() =>
                          void rpc(hostId, 'browser.session.tabs', {
                            sessionId,
                            action: 'start',
                            tabs: nativeTabs,
                            activeTab: nativeActiveId,
                          }).catch(errorToast)
                        }
                      >
                        {tu('viewStart')}
                      </button>
                    </>
                  ) : (
                    <div className="muted small">{tu('viewWaitingFrame')}</div>
                  )}
                </div>
              ) : null}
            </>
          )}
          <DesignModeOverlay
            hostId={hostId}
            sessionId={designTargetSessionId}
            picked={picked}
            onDismissPicked={() => setPicked(null)}
            tray={designTray}
            onAddToTray={(item) => setDesignTray((cur) => [...cur, item])}
            onRemoveFromTray={(id) => setDesignTray((cur) => cur.filter((x) => x.id !== id))}
            onClearTray={() => setDesignTray([])}
            onSent={() => {
              setDrawerMode('copilot');
              void toggleDesignMode(false);
            }}
            onNoTarget={() => {
              setDrawerMode('copilot');
              toast(tu('designStartCopilotFirst'));
            }}
          />
        </div>
      </div>

      {/* Right drawer (Cookies or AI Copilot) */}
      {drawer !== 'none' && (
        <>
          {!narrowDrawer && (
            <div className="bs-drawer-resizer" onPointerDown={dragDrawer} title={t('dragToResize')} />
          )}
          <aside className={`bs-drawer ${narrowDrawer ? 'mobile-sheet' : ''}`} role={narrowDrawer ? 'dialog' : undefined}>
            <div className="bs-drawer-tabs">
              <button
                type="button"
                className={drawer === 'cookies' ? 'active' : ''}
                onClick={() => setDrawerMode('cookies')}
              >
                <Icon name="cookie" size={13} />
                <span>{t('cookiesDrawerTab')}</span>
              </button>
              <button
                type="button"
                className={drawer === 'copilot' ? 'active' : ''}
                onClick={() => setDrawerMode('copilot')}
              >
                <Icon name="bot" size={13} />
                <span>{t('copilotDrawerTab')}</span>
                {copilotBusy && <span className="bs-live-dot" />}
              </button>
              <span className="grow" />
              <button
                type="button"
                className="icon-btn"
                title={t('close')}
                onClick={() => setDrawerMode('none')}
              >
                <Icon name="x" size={14} />
              </button>
            </div>
            <div className="bs-drawer-body">
              {drawer === 'cookies' ? (
                <BrowserCookieDrawer
                  hostId={hostId}
                  sessionId={sessionId}
                  meta={meta}
                  effectiveEngine={effectiveEngine}
                  cdpReady={effectiveEngine !== 'cdp' || (cdpPersisted && cdpTabsReady)}
                  isLocalHost={isLocalHost}
                  activeUrl={activeUrl}
                  activeNativeLabel={activeNativeLabel}
                  switching={switching}
                  onSwitchEngine={canUseNative ? switchEngine : undefined}
                  onOpenProfiles={() => openBrowserProfileModal(hostId)}
                  onDataCleared={(scope) => {
                    if (scope === 'cookies' || scope === 'all') {
                      pendingNativeImportRef.current = null;
                      deferredImportToastRef.current = false;
                    }
                    if (effectiveEngine === 'native' && activeNativeLabel) {
                      setNativeReload((n) => n + 1);
                    }
                  }}
                />
              ) : (
                <BrowserCopilotDrawer
                  hostId={hostId}
                  sessionId={sessionId}
                  info={info}
                  isLocalHost={isLocalHost}
                  effectiveEngine={effectiveEngine}
                  connected={connected && !awaitingCdpUpgrade}
                  switching={switching || awaitingCdpUpgrade}
                  selectedSideId={selectedSideId}
                  onSelectSide={selectSide}
                  onSwitchToCdp={() => switchEngine('cdp')}
                />
              )}
            </div>
          </aside>
        </>
      )}
    </div>
  );
}

function AiCursor({ p, w, h }: { p: { x: number; y: number; clicks: number }; w: number; h: number }) {
  const style = { left: `${(p.x / w) * 100}%`, top: `${(p.y / h) * 100}%` };
  return (
    <div className="aiweb-cursor" style={style} aria-hidden="true">
      {p.clicks > 0 && <span key={p.clicks} className="aiweb-click" />}
      <svg width="18" height="22" viewBox="0 0 18 22">
        <path d="M1 1 L1 17 L5.5 13 L8.5 20 L11.5 18.8 L8.6 12 L14.5 12 Z" fill="#ea580c" stroke="#fff" strokeWidth="1.5" strokeLinejoin="round" />
      </svg>
    </div>
  );
}

function BrowserStartPage({
  hostId,
  isLocal,
  onOpen,
}: {
  hostId: string;
  isLocal: boolean;
  onOpen: (url: string) => void;
}) {
  const [ports, setPorts] = useState<{ port: number; process?: string | null }[] | null>(null);
  const [quickUrl, setQuickUrl] = useState('');
  useEffect(() => {
    rpc<{ ports: { port: number; process?: string | null }[] }>(hostId, 'ports.list')
      .then((r) => setPorts(r.ports))
      .catch(() => setPorts([]));
  }, [hostId]);

  return (
    <div className="wb-start bs-start">
      <div className="wb-start-title">{tb('openAPage')}</div>
      <div className="muted small">
        {tb('enterAnAddressOrPort')}
        {isLocal ? '' : t('remoteStartLocalhostHint')}
      </div>
      <form
        className="bs-start-form"
        onSubmit={(e) => {
          e.preventDefault();
          if (quickUrl.trim()) onOpen(quickUrl);
        }}
      >
        <input
          value={quickUrl}
          onChange={(e) => setQuickUrl(e.target.value)}
          placeholder={t('startUrlPlaceholder')}
          spellCheck={false}
        />
        <button type="submit" className="btn primary small" disabled={!quickUrl.trim()}>
          {t('go')}
        </button>
      </form>
      {ports && ports.length > 0 && (
        <>
          <div className="section-title">{tb('portsListeningOnTheHost')}</div>
          <div className="wb-ports">
            {ports.map((p) => (
              <button key={p.port} type="button" className="wb-port" onClick={() => onOpen(`http://localhost:${p.port}/`)}>
                <span className="mono">{p.port}</span>
                <span className="muted truncate">{p.process || ''}</span>
              </button>
            ))}
          </div>
        </>
      )}
    </div>
  );
}
