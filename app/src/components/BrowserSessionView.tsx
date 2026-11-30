import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { writeClipboard } from '../clipboard';
import { getT, useLang } from '../i18n';
import { errorToast, onBrowserView, OPEN_BROWSER_COPILOT, skey, toast, useStore } from '../store';
import { hubCall, isTauri, rpc } from '../transport';
import type { BrowserBookmark, BrowserCookie, BrowserDownload, BrowserTabState, BrowserViewStatus, SessionInfo } from '../types';
import { lsGet, lsSet } from '../util';
import { normalizeUrl } from './Browser';
import { ratioSize } from './AiBrowser';
import {
  BROWSER_BOOKMARKS_UPDATED,
  BookmarkStarPopover,
  BrowserBookmarksBar,
  findMatchingBookmark,
  notifyBrowserBookmarksUpdated,
  type BookmarkPopoverState,
} from './BrowserBookmarksBar';
import { BrowserCookieDrawer } from './BrowserCookieDrawer';
import { BrowserCopilotDrawer } from './BrowserCopilotDrawer';
import { BrowserDownloadsPopover } from './BrowserDownloadsPopover';
import { notifyBrowserProfilesUpdated, openBrowserProfileModal } from './BrowserProfileModal';
import { beginWidthDrag } from './FilePanel';
import { Icon } from './Icon';
import {
  NATIVE_WEB,
  NativeWeb,
  nativeClearProfileData,
  nativeCookiesImport,
  nativeCookiesList,
  nativeOpenDevTools,
  nativeProfileStorageId,
  onNativeDownloadEvent,
  registerWebTabs,
  type WebEvent,
} from './NativeWeb';
import { askConfirm, askText, openMenu } from './Overlay';
import { forwardPort, openUrlExternal } from './PortsView';

const nativeDownloadsMap = new Map<string, BrowserDownload[]>();
const nativeUnreadMap = new Map<string, number>();
const nativeDownloadSubscribers = new Map<string, (list: BrowserDownload[], done?: { ok: boolean }) => void>();

function mergeDownloads(live: BrowserDownload[] | undefined, disk: BrowserDownload[]): BrowserDownload[] {
  const seenNames = new Set<string>();
  const out: BrowserDownload[] = [];
  for (const d of live ?? []) {
    if (d.state === 'completed' && !d.path) continue;
    out.push(d);
    if (d.name) seenNames.add(d.name.toLowerCase());
    if (d.path) {
      const base = d.path.split(/[\\/]/).pop();
      if (base) seenNames.add(base.toLowerCase());
    }
  }
  for (const d of disk) {
    const key = d.name.toLowerCase();
    if (seenNames.has(key)) continue;
    seenNames.add(key);
    out.push(d);
  }
  out.sort((a, b) => {
    const aActive = a.state === 'inProgress' ? 0 : 1;
    const bActive = b.state === 'inProgress' ? 0 : 1;
    if (aActive !== bActive) return aActive - bActive;
    return b.updatedAt - a.updatedAt;
  });
  return out;
}

const t = getT('browserSession');
const tb = getT('browser');
const tu = getT('browserUse');

if (NATIVE_WEB) {
  onNativeDownloadEvent((dk, e) => {
    if (e.kind === 'downloadStart') {
      const dlName = e.name || 'download';
      const now = Date.now();
      const prev = nativeDownloadsMap.get(dk) ?? [];
      const id = `${e.url || dlName}:${e.path || ''}`;
      const existing = prev.find((x) => x.state === 'inProgress' && x.id === id);
      const item: BrowserDownload = {
        id: existing ? id : `${id}:${now}`,
        name: dlName,
        url: e.url ?? '',
        state: 'inProgress',
        path: e.path ?? null,
        receivedBytes: 0,
        totalBytes: 0,
        updatedAt: now,
      };
      const next = [item, ...prev.filter((x) => x.id !== item.id)].slice(0, 50);
      nativeDownloadsMap.set(dk, next);
      nativeDownloadSubscribers.get(dk)?.(next);
    } else if (e.kind === 'downloadDone') {
      const dlName = e.name || (e.path ? e.path.split(/[\\/]/).pop() || 'download' : 'download');
      const ok = e.ok !== false;
      const size = e.size ?? 0;
      const now = Date.now();
      const prev = nativeDownloadsMap.get(dk) ?? [];
      const idx = prev.findIndex(
        (x) =>
          x.state === 'inProgress' &&
          ((e.path && x.path === e.path) || (e.url && x.url === e.url) || x.name === dlName),
      );
      const next = [...prev];
      if (idx >= 0) {
        next[idx] = {
          ...next[idx],
          name: dlName,
          path: e.path ?? next[idx].path,
          state: ok ? 'completed' : 'failed',
          receivedBytes: size,
          totalBytes: size,
          updatedAt: now,
        };
      } else {
        next.unshift({
          id: `native:${now}:${dlName}`,
          name: dlName,
          url: e.url ?? '',
          state: ok ? 'completed' : 'failed',
          path: e.path ?? null,
          receivedBytes: size,
          totalBytes: size,
          updatedAt: now,
        });
      }
      const trimmed = next.slice(0, 50);
      nativeDownloadsMap.set(dk, trimmed);
      toast(ok ? t('downloadCompletedToast', { name: dlName }) : t('downloadFailedToast', { name: dlName }));
      const sub = nativeDownloadSubscribers.get(dk);
      if (sub) {
        sub(trimmed, { ok });
      } else if (ok) {
        nativeUnreadMap.set(dk, (nativeUnreadMap.get(dk) ?? 0) + 1);
      }
    }
  });
}

const LOOPBACK = new Set(['localhost', '127.0.0.1', '0.0.0.0', '[::1]', '::1']);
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
  const isLocalHost = host?.config.kind === 'local';
  const hostSessions = useStore((s) => s.sessions[hostId]);
  const meta = info.browser;

  const effectiveEngine: 'native' | 'cdp' = NATIVE_WEB ? (meta?.engine ?? 'native') : 'cdp';
  const [engineErr, setEngineErr] = useState('');
  const [switching, setSwitching] = useState(false);
  const [retrySeq, setRetrySeq] = useState(0);

  // Transparently switch `!NATIVE_WEB` clients (web / mobile / macOS / Linux) to Host Chrome CDP once
  const upgradedKeyRef = useRef('');
  useEffect(() => {
    if (!meta || NATIVE_WEB || meta.engine === 'cdp' || !connected) return;
    const upgradeKey = `${key}:${retrySeq}`;
    if (upgradedKeyRef.current === upgradeKey) return;
    upgradedKeyRef.current = upgradeKey;
    setEngineErr('');
    rpc(hostId, 'browser.session.update', { sessionId, engine: 'cdp' }).catch((e) => {
      setEngineErr(String(e?.message ?? e));
    });
  }, [hostId, sessionId, key, retrySeq, meta, connected]);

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

  // Native multi-tab state (persisted in info.browser.tabs/activeTab)
  const [nativeTabs, setNativeTabs] = useState<BrowserTabState[]>(() =>
    meta?.tabs?.length ? meta.tabs : [{ id: 'tab-1', url: '', title: '' }],
  );
  const [nativeActiveId, setNativeActiveId] = useState<string>(
    () => meta?.activeTab || meta?.tabs?.[0]?.id || 'tab-1',
  );
  const lastSavedTabsJsonRef = useRef('');
  useEffect(() => {
    if (!meta) return;
    const incoming = meta.tabs?.length ? meta.tabs : [{ id: 'tab-1', url: '', title: '' }];
    const incomingActive = meta.activeTab || incoming[0].id;
    const snap = JSON.stringify({ tabs: incoming, activeTab: incomingActive });
    if (snap === lastSavedTabsJsonRef.current) return;
    setNativeTabs(incoming);
    setNativeActiveId(incomingActive);
  }, [sessionId, meta?.profileId, effectiveEngine]); // eslint-disable-line react-hooks/exhaustive-deps

  const persistTabsTimerRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      if (persistTabsTimerRef.current) clearTimeout(persistTabsTimerRef.current);
    },
    [],
  );
  const schedulePersistTabs = useCallback(
    (tabsToSave: BrowserTabState[], activeIdToSave: string) => {
      lastSavedTabsJsonRef.current = JSON.stringify({ tabs: tabsToSave, activeTab: activeIdToSave });
      if (persistTabsTimerRef.current) clearTimeout(persistTabsTimerRef.current);
      persistTabsTimerRef.current = window.setTimeout(() => {
        rpc(hostId, 'browser.session.update', {
          sessionId,
          tabs: tabsToSave,
          activeTab: activeIdToSave,
        }).catch(() => {});
      }, 250);
    },
    [hostId, sessionId],
  );

  // Native WebView parking (mirrors FilePanel.tsx)
  const panelId = useRef(`bs-${Math.random()}`).current;
  const profileId = meta?.profileId ?? '';
  const nativeStorageId = profileId ? nativeProfileStorageId(hostId, isLocalHost, profileId) : '';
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
  const [nativeResolved, setNativeResolved] = useState<{ src: string; via?: string; back?: string; forTab: string } | { error: string; forTab: string } | null>(null);
  const pendingNativeImportRef = useRef<BrowserCookie[] | null>(null);
  const selfNavRef = useRef<{ tabId: string; url: string } | null>(null);

  // Resolve remote host loopback -> forwarded localhost URL when running in Native mode
  useEffect(() => {
    if (effectiveEngine !== 'native') return;
    const raw = activeNativeTab.url.trim();
    if (selfNavRef.current && selfNavRef.current.tabId === activeNativeTab.id && selfNavRef.current.url === raw) {
      selfNavRef.current = null;
      return;
    }
    if (!raw || raw === 'about:blank') {
      setNativeResolved(null);
      setNativeLoading(false);
      return;
    }
    let alive = true;
    (async () => {
      let u: URL;
      try {
        u = new URL(raw);
      } catch {
        return { error: tb('invalidAddress'), forTab: activeNativeTab.id };
      }
      if (!/^https?:$/.test(u.protocol)) {
        return { error: tb('onlyHttpAndHttpsAddresses'), forTab: activeNativeTab.id };
      }
      if (!isLocalHost && LOOPBACK.has(u.hostname)) {
        const port = Number(u.port || (u.protocol === 'https:' ? 443 : 80));
        const f = await forwardPort(hostId, port);
        const remote = tb('hostPort', { name: host?.config.name ?? tb('hostFallback'), port });
        const back = u.origin;
        u.hostname = 'localhost';
        u.port = String(f.localPort);
        return { src: u.toString(), via: `${remote} -> localhost:${f.localPort}`, back, forTab: activeNativeTab.id };
      }
      if (u.origin === location.origin) {
        return { error: tb('thisAddressIsYiConsole'), forTab: activeNativeTab.id };
      }
      return { src: u.toString(), forTab: activeNativeTab.id };
    })()
      .then((r) => {
        if (!alive) return;
        setNativeResolved(r);
        setNativeLoading(!('error' in r));
      })
      .catch((e) => alive && setNativeResolved({ error: String(e?.message ?? e), forTab: activeNativeTab.id }));
    return () => {
      alive = false;
    };
  }, [effectiveEngine, activeNativeTab.id, activeNativeTab.url, hostId, isLocalHost, host?.config.name]);

  const mapBackUrl = useCallback(
    (u: string) => {
      if (!nativeResolved || !('back' in nativeResolved) || !nativeResolved.back || !('src' in nativeResolved)) return u;
      try {
        const parsed = new URL(u);
        return parsed.origin === new URL(nativeResolved.src).origin
          ? nativeResolved.back + parsed.pathname + parsed.search + parsed.hash
          : u;
      } catch {
        return u;
      }
    },
    [nativeResolved],
  );

  // Import pending CDP cookies when Native WebView2 becomes ready after engine switch
  const handleNativeLabelReady = useCallback((label: string) => {
    setActiveNativeLabel(label);
    const pending = pendingNativeImportRef.current;
    if (label && pending && pending.length > 0) {
      pendingNativeImportRef.current = null;
      void nativeCookiesImport(label, pending)
        .then((res) => {
          setNativeReload((n) => n + 1);
          toast(
            res.skipped > 0
              ? t('switchedToNativeMigratedSkipped', { count: res.imported, skipped: res.skipped })
              : t('switchedToNativeMigrated', { count: res.imported }),
          );
        })
        .catch(errorToast);
    }
  }, []);

  const handleNativeWebEvent = useCallback(
    (e: WebEvent) => {
      if (e.kind === 'loading') setNativeLoading(true);
      else if (e.kind === 'loaded') setNativeLoading(false);

      if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.url && /^https?:/i.test(e.url)) {
        const mapped = mapBackUrl(e.url);
        selfNavRef.current = { tabId: activeNativeTab.id, url: mapped };
        setNativeTabs((prev) => {
          const next = prev.map((item) =>
            item.id === activeNativeTab.id
              ? {
                  ...item,
                  url: mapped,
                  ...(e.title !== undefined ? { title: e.title } : {}),
                }
              : item,
          );
          schedulePersistTabs(next, activeNativeTab.id);
          return next;
        });
      } else if (e.kind === 'newWindow' && e.url && /^https?:/i.test(e.url)) {
        const mapped = mapBackUrl(e.url);
        const newId = `tab-${Date.now().toString(36)}`;
        setNativeTabs((prev) => {
          const next = [...prev, { id: newId, url: mapped, title: '' }];
          setNativeActiveId(newId);
          schedulePersistTabs(next, newId);
          return next;
        });
      } else if (e.kind === 'blocked') {
        toast(tb('blockedNavigation', { url: e.url ?? '' }));
      } else if (e.kind === 'error') {
        setNativeResolved({ error: e.title ?? '', forTab: activeNativeTab.id });
      }
    },
    [activeNativeTab.id, mapBackUrl, schedulePersistTabs],
  );

  // Downloads popover & state (Native WebView2 + CDP disk/live)
  const [dlPopOpen, setDlPopOpen] = useState(false);
  const dlPopOpenRef = useRef(dlPopOpen);
  dlPopOpenRef.current = dlPopOpen;
  const dlWrapRef = useRef<HTMLDivElement>(null);

  // Global bookmarks bar & star popover
  const [showBookmarksBar, setShowBookmarksBar] = useState(() => lsGet<boolean>('bs-show-bookmarks', true));
  const [bookmarks, setBookmarks] = useState<BrowserBookmark[]>([]);
  const [bmPopState, setBmPopState] = useState<BookmarkPopoverState | null>(null);
  const addrWrapRef = useRef<HTMLDivElement>(null);

  const loadBookmarks = useCallback(async () => {
    if (!connected) return;
    try {
      const list = await rpc<BrowserBookmark[]>(hostId, 'browser.bookmarks.list');
      setBookmarks(Array.isArray(list) ? list : []);
    } catch {
      // Retry automatically on reconnect or next bookmark mutation
    }
  }, [hostId, connected]);

  useEffect(() => {
    void loadBookmarks();
  }, [loadBookmarks]);

  useEffect(() => {
    const onBookmarksUpdated = (e: Event) => {
      const d = (e as CustomEvent<{ hostId?: string }>).detail;
      if (d?.hostId && d.hostId !== hostId) return;
      void loadBookmarks();
    };
    window.addEventListener(BROWSER_BOOKMARKS_UPDATED, onBookmarksUpdated);
    return () => window.removeEventListener(BROWSER_BOOKMARKS_UPDATED, onBookmarksUpdated);
  }, [hostId, loadBookmarks]);

  const [diskDownloads, setDiskDownloads] = useState<BrowserDownload[]>([]);
  const [downloadsDir, setDownloadsDir] = useState('');
  const [downloadsLoading, setDownloadsLoading] = useState(false);
  const [nativeDownloads, setNativeDownloads] = useState<BrowserDownload[]>(() => nativeDownloadsMap.get(key) ?? []);
  const [unreadDownloads, setUnreadDownloads] = useState(() => nativeUnreadMap.get(key) ?? 0);
  const seenCdpCompletedRef = useRef<Set<string> | null>(null);

  useEffect(() => {
    setNativeDownloads(nativeDownloadsMap.get(key) ?? []);
    setUnreadDownloads(nativeUnreadMap.get(key) ?? 0);
    setDiskDownloads([]);
    setDownloadsDir('');
    setDlPopOpen(false);
    setBmPopState(null);
    seenCdpCompletedRef.current = null;
  }, [key]);

  useEffect(() => {
    nativeDownloadSubscribers.set(key, (list, done) => {
      setNativeDownloads(list);
      if (done?.ok) {
        if (dlPopOpenRef.current) {
          nativeUnreadMap.delete(key);
        } else {
          setUnreadDownloads((c) => c + 1);
          nativeUnreadMap.delete(key);
        }
      }
    });
    return () => {
      nativeDownloadSubscribers.delete(key);
    };
  }, [key]);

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
      if (seenCdpCompletedRef.current === null) {
        seenCdpCompletedRef.current = new Set(list.filter((d) => d.state === 'completed').map((d) => d.id));
      }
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

  const [cdpStatus, setCdpStatus] = useState<BrowserViewStatus | null>(null);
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

  const attachCdp = effectiveEngine === 'cdp' && connected && pageVisible;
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
        if (alive) setEngineErr(String((e as Error)?.message ?? e));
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
  }, [key, effectiveEngine, retrySeq]);

  const autoStartKeyRef = useRef('');
  const inFlightStartKeyRef = useRef('');
  const activeStartKeyRef = useRef('');
  activeStartKeyRef.current = `${key}:${effectiveEngine}:${retrySeq}`;

  useEffect(() => {
    if (effectiveEngine !== 'cdp' || !connected || !cdpStatus) return;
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
    void rpc(hostId, 'browser.session.tabs', {
      sessionId,
      action: 'start',
      tabs: nativeTabs,
      activeTab: nativeActiveId,
    })
      .then(() => {
        if (inFlightStartKeyRef.current === startKey) inFlightStartKeyRef.current = '';
        if (activeStartKeyRef.current === startKey) setCdpTabsReady(true);
      })
      .catch((e) => {
        if (inFlightStartKeyRef.current === startKey) inFlightStartKeyRef.current = '';
        if (activeStartKeyRef.current === startKey) setEngineErr(String(e?.message ?? e));
      });
  }, [effectiveEngine, connected, cdpStatus, key, retrySeq, hostId, sessionId, nativeTabs, nativeActiveId]);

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

  // Track newly completed CDP downloads for completion toasts, unread badge, and disk sync
  useEffect(() => {
    if (effectiveEngine !== 'cdp' || !cdpStatus) return;
    if (cdpStatus.downloadsDir) setDownloadsDir(cdpStatus.downloadsDir);
    const live = cdpStatus.downloads ?? [];
    if (seenCdpCompletedRef.current === null) {
      seenCdpCompletedRef.current = new Set(live.filter((d) => d.state === 'completed').map((d) => d.id));
      return;
    }
    let newlyDone = 0;
    for (const d of live) {
      if (d.state === 'completed' && !seenCdpCompletedRef.current.has(d.id)) {
        seenCdpCompletedRef.current.add(d.id);
        newlyDone += 1;
        toast(t('downloadCompletedToast', { name: d.name }));
      }
    }
    if (newlyDone > 0) {
      if (!dlPopOpenRef.current) setUnreadDownloads((c) => c + newlyDone);
      void fetchDiskDownloads();
    }
  }, [effectiveEngine, cdpStatus, fetchDiskDownloads]);

  const effectiveDownloads = useMemo(
    () => (effectiveEngine === 'native' ? nativeDownloads : mergeDownloads(cdpStatus?.downloads, diskDownloads)),
    [effectiveEngine, nativeDownloads, cdpStatus?.downloads, diskDownloads],
  );
  const activeDownloads = effectiveDownloads.filter((d) => d.state === 'inProgress');
  const activeDownloadsCount = activeDownloads.length;
  const dlRingPct = useMemo(() => {
    if (activeDownloads.length === 0) return null;
    let received = 0;
    let total = 0;
    for (const d of activeDownloads) {
      received += d.receivedBytes || 0;
      total += d.totalBytes || 0;
    }
    if (total <= 0) return -1;
    return Math.max(4, Math.min(100, Math.round((received / total) * 100)));
  }, [activeDownloads]);

  const deleteDownloadItem = async (item: BrowserDownload) => {
    if (effectiveEngine === 'native') {
      setNativeDownloads((prev) => {
        const next = prev.filter((x) => x.id !== item.id);
        nativeDownloadsMap.set(key, next);
        return next;
      });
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
      setNativeDownloads((prev) => {
        const next = prev.filter((x) => x.state === 'inProgress');
        nativeDownloadsMap.set(key, next);
        return next;
      });
      return;
    }
    await rpc(hostId, 'browser.session.downloads', { sessionId, action: 'clear' });
    setDiskDownloads([]);
    await fetchDiskDownloads();
  };

  // Copilot busy/glow state
  const copilotChats = useMemo(
    () => (hostSessions ?? []).filter((s) => s.parentId === sessionId && s.sideChat),
    [hostSessions, sessionId],
  );
  const copilotBusy = copilotChats.some(
    (s) => s.status === 'running' || s.status === 'starting' || s.pendingPermissions > 0,
  );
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
      if (!NATIVE_WEB) {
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
  }, [effectiveEngine, activeNativeLabel, cdpStatus?.running, hostId, sessionId]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const isDevtoolsHotkey =
        e.key === 'F12' || ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === 'i');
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
    onWheel: (e: React.WheelEvent<HTMLCanvasElement>) => {
      if (!canInput) return;
      const k = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 600 : 1;
      sendInput({
        type: 'mouse',
        event: 'wheel',
        ...pointerAt(e),
        deltaX: e.deltaX * k,
        deltaY: e.deltaY * k,
        modifiers: MOD(e),
      });
    },
    onContextMenu: (e: React.MouseEvent) => e.preventDefault(),
  };

  const keyHandlers = {
    onKeyDown: (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (e.key === 'F12' || ((e.ctrlKey || e.metaKey) && e.shiftKey && e.key.toLowerCase() === 'i')) {
        e.preventDefault();
        e.stopPropagation();
        void openDevTools();
        return;
      }
      if (!canInput || composingRef.current || e.nativeEvent.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      const printable = e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey;
      const text = printable ? e.key : e.key === 'Enter' ? '\r' : '';
      sendInput({ type: 'key', event: 'down', key: e.key, code: e.code, keyCode: e.keyCode, text, modifiers: MOD(e), repeat: e.repeat });
    },
    onKeyUp: (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (!canInput || composingRef.current || e.keyCode === 229) return;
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

  // Active tab & URL normalization across both engines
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

  const [address, setAddress] = useState(activeUrl);
  const [editingAddr, setEditingAddr] = useState(false);
  const addrInputRef = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (!editingAddr) setAddress(activeUrl || '');
  }, [activeUrl, editingAddr]);

  const matchedBookmark = useMemo(() => findMatchingBookmark(bookmarks, activeUrl), [bookmarks, activeUrl]);
  const handleStarClick = async () => {
    setDlPopOpen(false);
    const cleanUrl = (activeUrl ?? '').trim();
    if (!(cleanUrl.startsWith('http://') || cleanUrl.startsWith('https://'))) {
      toast(t('bookmarkEmptyUrl'));
      return;
    }
    if (matchedBookmark) {
      setBmPopState((cur) =>
        cur?.bookmark.id === matchedBookmark.id ? null : { bookmark: matchedBookmark, isNew: false },
      );
      return;
    }
    try {
      const fallbackTitle = curTab.title?.trim() || new URL(cleanUrl).hostname || cleanUrl;
      const created = await rpc<BrowserBookmark>(hostId, 'browser.bookmarks.create', {
        kind: 'bookmark',
        title: fallbackTitle,
        url: cleanUrl,
      });
      setBookmarks((prev) => [...prev, created]);
      notifyBrowserBookmarksUpdated(hostId);
      setBmPopState({ bookmark: created, isNew: true });
    } catch (e) {
      errorToast(e);
    }
  };

  const cdpControl = async (action: string, params: Record<string, unknown> = {}) => {
    setCdpBusy(true);
    try {
      const next = await rpc<BrowserViewStatus>(hostId, 'session.browserUse', { sessionId, action, ...params });
      if (next && typeof next === 'object') setCdpStatus(next);
    } catch (e) {
      errorToast(e);
    } finally {
      setCdpBusy(false);
    }
  };

  const openUrlInSession = async (raw: string) => {
    const clean = normalizeUrl(raw);
    if (!clean) return;
    if (effectiveEngine === 'native') {
      selfNavRef.current = null;
      setNativeTabs((prev) => {
        const next = prev.map((x) => (x.id === activeNativeTab.id ? { ...x, url: clean } : x));
        schedulePersistTabs(next, activeNativeTab.id);
        return next;
      });
      if (clean === activeNativeTab.url) setNativeReload((n) => n + 1);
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
    const clean = initialUrl ? normalizeUrl(initialUrl) : '';
    if (effectiveEngine === 'native' || !cdpStatus?.running) {
      const newId = `tab-${Date.now().toString(36)}`;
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
      setNativeActiveId(tabId);
      schedulePersistTabs(nativeTabs, tabId);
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

  const closeTab = async (tabId: string, e: React.MouseEvent) => {
    e.stopPropagation();
    if (cdpTabs.length <= 1) return;
    if (effectiveEngine === 'native' || !cdpStatus?.running) {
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

  const switchEngine = async (to: 'native' | 'cdp') => {
    if (!meta || switching || !NATIVE_WEB || to === effectiveEngine) return;
    setSwitching(true);
    setEngineErr('');
    try {
      if (to === 'cdp') {
        const startKey = `${key}:cdp:${retrySeq}`;
        setCdpTabsReady(false);
        const cookies = activeNativeLabel ? await nativeCookiesList(activeNativeLabel, true).catch(() => []) : [];
        const snapshotTabs = nativeTabs;
        autoStartKeyRef.current = startKey;
        inFlightStartKeyRef.current = startKey;
        await rpc(hostId, 'browser.session.update', {
          sessionId,
          engine: 'cdp',
          tabs: snapshotTabs,
          activeTab: nativeActiveId,
        });
        let migrated = 0;
        if (cookies.length > 0) {
          const imp = await rpc<{ imported: number }>(hostId, 'browser.session.cookies', {
            sessionId,
            action: 'import',
            cookies,
          }).catch(() => ({ imported: 0 }));
          migrated = imp.imported ?? 0;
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
        void hubCall('browser.devtools.close', { id: hostId, sessionId }).catch(() => {});
        const res = await rpc<{ cookies: BrowserCookie[] }>(hostId, 'browser.session.cookies', {
          sessionId,
          action: 'list',
          all: true,
        }).catch(() => ({ cookies: [] }));
        const snapshotTabs = cdpTabs.map((x) => ({ id: x.id, url: x.url, title: x.title }));
        const snapshotActive = curTab.id;
        pendingNativeImportRef.current = res.cookies ?? [];
        setNativeTabs(snapshotTabs.length ? snapshotTabs : [{ id: 'tab-1', url: '', title: '' }]);
        setNativeActiveId(snapshotActive);
        lastSavedTabsJsonRef.current = JSON.stringify({ tabs: snapshotTabs, activeTab: snapshotActive });
        await rpc(hostId, 'browser.session.update', {
          sessionId,
          engine: 'native',
          tabs: snapshotTabs,
          activeTab: snapshotActive,
        });
        if (!(res.cookies?.length) || !snapshotTabs.some((x) => /^https?:/i.test(x.url))) {
          toast(t('switchedToNative'));
        }
      }
    } catch (e) {
      setEngineErr(String((e as Error)?.message ?? e));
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
      await rpc(hostId, 'browser.session.clearData', {
        sessionId,
        cookies: target === 'cookies' || target === 'all',
        cache: target === 'cache' || target === 'all',
      });
      if (NATIVE_WEB && nativeStorageId) {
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
      ...(NATIVE_WEB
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
              label: t('remoteCdpOnlyHint'),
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
        run: () => {
          const next = !showBookmarksBar;
          setShowBookmarksBar(next);
          lsSet('bs-show-bookmarks', next);
        },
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
            <button type="button" className="bs-tab-add" title={t('newTab')} onClick={() => void addNewTab()}>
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
            {switching && <span className="spinner mini" />}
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
              if (effectiveEngine === 'native') setNativeNav((v) => ({ n: v.n + 1, action: 'back' }));
              else void cdpControl('back');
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
              if (effectiveEngine === 'native') setNativeNav((v) => ({ n: v.n + 1, action: 'forward' }));
              else void cdpControl('forward');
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
              if (effectiveEngine === 'native') setNativeReload((n) => n + 1);
              else void cdpControl('reload');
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
              {(nativeLoading || cdpStatus?.loading || cdpStatus?.busy) && <span className="spinner" />}
              <input
                ref={addrInputRef}
                value={address}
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
              <button
                type="button"
                className={`bs-star-btn ${matchedBookmark ? 'starred' : ''}`}
                title={matchedBookmark ? t('bookmarkEditTooltip') : t('bookmarkAddTooltip')}
                aria-label={matchedBookmark ? t('bookmarkEditTooltip') : t('bookmarkAddTooltip')}
                onClick={() => void handleStarClick()}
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
          {effectiveEngine === 'native' && nativeResolved && 'via' in nativeResolved && nativeResolved.via && (
            <span className="wb-via truncate" title={tb('forwarded', { via: nativeResolved.via })}>
              <Icon name="forward" size={11} /> {tb('forwarded2')}
            </span>
          )}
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
            <Icon name="sparkles" size={14} />
            <span className="hide-mobile">{t('copilotShort')}</span>
            {copilotBusy && <span className="bs-live-dot" />}
          </button>
          <div ref={dlWrapRef} className="bs-dl-wrap">
            <button
              type="button"
              className={`icon-btn bs-dl-btn ${dlPopOpen ? 'active' : ''} ${activeDownloadsCount > 0 ? 'downloading' : ''}`}
              aria-expanded={dlPopOpen}
              title={t('downloadsDrawerButton')}
              onClick={() => {
                setBmPopState(null);
                setDlPopOpen((v) => {
                  const next = !v;
                  if (next) {
                    setUnreadDownloads(0);
                    nativeUnreadMap.delete(key);
                  }
                  return next;
                });
              }}
            >
              <Icon name="download" size={14} />
              {dlRingPct !== null && (
                <svg
                  className={`bs-dl-ring ${dlRingPct < 0 ? 'indet' : ''}`}
                  viewBox="0 0 28 28"
                  aria-hidden="true"
                >
                  <circle className="bs-dl-ring-bg" cx="14" cy="14" r="12" />
                  <circle
                    className="bs-dl-ring-fg"
                    cx="14"
                    cy="14"
                    r="12"
                    strokeDasharray="75.4"
                    strokeDashoffset={dlRingPct < 0 ? 52 : 75.4 * (1 - dlRingPct / 100)}
                  />
                </svg>
              )}
              {activeDownloadsCount === 0 && unreadDownloads > 0 && <span className="bs-dl-dot" />}
            </button>
            <BrowserDownloadsPopover
              open={dlPopOpen}
              anchorRef={dlWrapRef}
              hostId={hostId}
              effectiveEngine={effectiveEngine}
              isLocalHost={isLocalHost}
              downloads={effectiveDownloads}
              downloadsDir={downloadsDir}
              loading={downloadsLoading}
              onClose={() => setDlPopOpen(false)}
              onRefresh={() => void fetchDiskDownloads()}
              onDelete={deleteDownloadItem}
              onClear={clearDownloads}
            />
          </div>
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
            setDlPopOpen(false);
            setBmPopState({ bookmark: bm, isNew: false });
          }}
          onBookmarksChanged={() => void loadBookmarks()}
          onHideBar={() => {
            setShowBookmarksBar(false);
            lsSet('bs-show-bookmarks', false);
          }}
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
            <div className="wp-empty">
              <div className="wp-empty-title">{t('browserStartFailed')}</div>
              <div className="muted small">{engineErr}</div>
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
                {t('retry')}
              </button>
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
                poolKey={nativePoolKey(activeNativeTab.id)}
                profileId={nativeStorageId}
                downloadKey={key}
                reload={nativeReload}
                nav={nativeNav}
                onEvent={handleNativeWebEvent}
                onLabelReady={handleNativeLabelReady}
              />
            ) : (
              <div className="wb-native" />
            )
          ) : (
            <>
              <div className={`aiweb-stage ${hasFrame && runningCdp && !showStartPage ? '' : 'hidden'} ${glow ? 'glow' : ''}`}>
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
              {showStartPage ? (
                <BrowserStartPage
                  hostId={hostId}
                  isLocal={isLocalHost}
                  onOpen={(u) => void openUrlInSession(u)}
                />
              ) : !(hasFrame && runningCdp) ? (
                <div className="wp-empty aiweb-empty">
                  {!connected || !cdpStatus ? (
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
                <Icon name="sparkles" size={13} />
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
                  cdpReady={effectiveEngine !== 'cdp' || cdpTabsReady}
                  isLocalHost={isLocalHost}
                  activeUrl={activeUrl}
                  activeNativeLabel={activeNativeLabel}
                  switching={switching}
                  onSwitchEngine={switchEngine}
                  onOpenProfiles={() => openBrowserProfileModal(hostId)}
                  onDataCleared={() => {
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
                  effectiveEngine={effectiveEngine}
                  connected={connected}
                  switching={switching}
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
        {isLocal ? '' : tb('localhostMeansThisHostAnd')}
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
