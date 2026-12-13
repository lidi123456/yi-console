import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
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
import { canUseNativeBrowser, resolveBrowserEngine } from '../browserEngine';
import {
  acquirePanelCdpViewSid,
  buildUniqueWebTabKey,
  getCachedBrowserProfile,
  parseWebTab,
  recordSessionWebProfileChoice,
  releasePanelCdpViewByIdent,
  syncCdpToNativeCookies,
  syncNativeToCdpCookies,
  updatePanelCdpTabKey,
  useBrowserProfiles,
  WEB_PREFIX,
} from '../browserProfiles';
import { canUseBrowser } from '../browserUse';
import { clampZoom, isDefaultZoom } from '../browserZoom';
import { writeClipboard } from '../clipboard';
import { getT, useLang } from '../i18n';
import { isHttpPreviewBase } from '../previewSupport';
import { errorToast, hostStatus, sessionInfo, toast, useStore } from '../store';
import { hubCall, isTauri, onHubEvent, rpc } from '../transport';
import type { BrowserDownload, BrowserEngine, BrowserSessionMeta, BrowserViewStatus } from '../types';
import { AI_PREFIX, handToAiBrowser, isAiTab, ratioSize } from './AiBrowser';
import { BookmarkStarPopover, BrowserBookmarksBar } from './BrowserBookmarksBar';
import { BrowserDownloadsControl, useBrowserBookmarks, useDownloadsAutoPop } from './BrowserChrome';
import { BrowserCookieDrawer } from './BrowserCookieDrawer';
import { openBrowserProfileModal } from './BrowserProfileModal';
import { BrowserZoomControl } from './BrowserZoomControl';
import { CdpViewportPane } from './CdpViewportPane';
import { DesignModeOverlay, type DesignPickedElement, type DesignTrayItem } from './DesignModeOverlay';
import { Icon } from './Icon';
import {
  NATIVE_WEB,
  NativeWeb,
  nativeCaptureElement,
  nativeClearProfileData,
  nativeOpenDevTools,
  nativeProfileStorageId,
  nativeSetZoom,
  nativeToggleInspect,
  type WebEvent,
} from './NativeWeb';
import { askText, openMenu } from './Overlay';
import { forwardPort, isMobileApp, openUrl, openUrlExternal } from './PortsView';

export { WEB_PREFIX };

const tx = getT('browser');
const ai = getT('browserUse');
const tbs = getT('browserSession');

const RATIOS: [number, number][] = [
  [16, 9],
  [4, 3],
  [1, 1],
  [9, 16],
];
const DEVICES = ['iPhone 15', 'iPhone SE', 'Pixel 8', 'Galaxy S23', 'iPad'];
const MIN_SIZE = 200;

/** Tab key:
 *  - `web:<url>` (lightweight default without a profile; empty url = new tab; `file:<abs>` = host HTML preview)
 *  - `web:@<profileId>[+cdp][~<inst>]:<url>` (bound to a persistent Browser Profile container)
 *  - `aiweb:<sessionId>` (that session's AI browser, `AiBrowser.tsx`)
 */
export const isWebTab = (t: string) => t.startsWith(WEB_PREFIX) || isAiTab(t);
export const webTabUrl = (t: string) => (isAiTab(t) ? '' : parseWebTab(t).url);
export const webTabFile = (t: string) => (isAiTab(t) ? null : parseWebTab(t).file);
export const webTabProfileId = (t: string) => (isAiTab(t) ? '' : parseWebTab(t).profileId);

/** Name shown on the tab */
export function webTabTitle(t: string): string {
  if (isAiTab(t)) return ai('title');
  const u = webTabUrl(t);
  if (!u) return tx('newTab');
  const f = webTabFile(t);
  if (f) return f.slice(Math.max(f.lastIndexOf('/'), f.lastIndexOf('\\')) + 1);
  try {
    const x = new URL(u);
    return x.host + (x.pathname !== '/' ? x.pathname : '');
  } catch {
    return u;
  }
}

export function webTabTooltip(hostId: string, t: string, fallbackNewTab: string): string {
  if (isAiTab(t)) return webTabTitle(t);
  const parsed = parseWebTab(t);
  const label = parsed.url || fallbackNewTab;
  if (!parsed.profileId) return label;
  const prof = getCachedBrowserProfile(hostId, parsed.profileId);
  return prof ? `[${prof.name}] ${label}` : `[${parsed.profileId}] ${label}`;
}

/** User input -> full URL: 3000, localhost:3000 and example.com all work */
export function normalizeUrl(s: string): string {
  const v = s.trim();
  if (!v) return '';
  if (/^\d{1,5}(\/.*)?$/.test(v)) return `http://localhost:${v}`;
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(v)) return v;
  if (/^(localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1\])(:\d+)?(\/.*)?$/i.test(v)) return `http://${v}`;
  return `https://${v}`;
}

const LOOPBACK = new Set(['localhost', '127.0.0.1', '0.0.0.0', '[::1]', '::1']);

const tokens = new Map<string, Promise<string>>();
let transportGen = 0;
const transportSubs = new Set<() => void>();
onHubEvent((ev) => {
  if (ev?.type === 'transport' && (ev.status === 'closed' || ev.status === 'open')) {
    tokens.clear();
    if (ev.status === 'open') {
      transportGen++;
      for (const fn of transportSubs) fn();
    }
  }
});
let cachedPreviewBase: string | null = null;
async function previewBaseUrl(): Promise<string> {
  if (cachedPreviewBase) return cachedPreviewBase;
  if (isTauri) {
    const { convertFileSrc } = await import('@tauri-apps/api/core');
    cachedPreviewBase = convertFileSrc('', 'ahfs').replace(/\/?$/, '/');
  } else {
    cachedPreviewBase = `${location.origin}/fsv/`;
  }
  return cachedPreviewBase;
}

export async function supportsStreamingFilePreview(): Promise<boolean> {
  return isHttpPreviewBase(await previewBaseUrl());
}

export async function previewUrl(hostId: string, root: string, abs: string): Promise<string> {
  const k = `${hostId}\n${root}`;
  let t = tokens.get(k);
  if (!t) {
    const p = hubCall<{ token: string }>('preview.root', { id: hostId, root }).then((r) => r.token);
    t = p;
    tokens.set(k, p);
    p.catch(() => {
      if (tokens.get(k) === p) tokens.delete(k);
    });
  }
  const token = await t;
  const norm = (p: string) => p.replace(/\\/g, '/').replace(/\/+$/, '');
  const r = norm(root);
  const a = norm(abs);
  if (a !== r && !a.toLowerCase().startsWith(r.toLowerCase() + '/')) throw new Error(tx('onlyFilesInsideTheWorkspace'));
  const rel = a.slice(r.length + 1).split('/').map(encodeURIComponent).join('/');
  const base = await previewBaseUrl();
  return `${base}${token}/${rel}`;
}

export async function previewFileUrl(
  hostId: string,
  path: string,
  kind?: 'image' | 'pdf',
): Promise<{ url: string; path: string; size?: number; modified?: number; mimeType?: string }> {
  const r = await hubCall<{ token: string; path: string; size?: number; modified?: number; mimeType?: string }>('preview.file', {
    id: hostId,
    path,
    kind,
  });
  const base = await previewBaseUrl();
  const name = (r.path || path).split(/[\\/]/).pop() || (kind === 'pdf' ? 'file.pdf' : 'file');
  const q = r.modified != null ? `?v=${r.modified}` : '';
  return { ...r, url: `${base}${r.token}/${encodeURIComponent(name)}${q}` };
}

type Resolved =
  | { src: string; sandboxed: boolean; via?: string; back?: string; forwardOrigin?: string; view?: string; navSeq?: number }
  | { error: string };

let nextFileTabNavSeq = 0;
const fileTabNavSeq = new Map<string, number>();

function bumpFileTabNavSeq(hostId: string, tabKey: string): number {
  const next = ++nextFileTabNavSeq;
  fileTabNavSeq.set(`${hostId}|${tabKey}`, next);
  return next;
}

export function BrowserPane({
  hostId,
  root,
  tab,
  reload,
  onNavigate,
  sessionId,
  sessionKey = '',
  openTabs = [],
  onOpenTab,
}: {
  hostId: string;
  root: string;
  /** The session of the file panel: "Hand to AI browser" opens the page in its AI browser */
  sessionId?: string;
  /** Session storage key (`skey(hostId, sessionId)`) used to remember this session's last chosen Profile */
  sessionKey?: string;
  /** All currently open tab keys in FilePanel so navigating/switching profiles never clobbers another open tab */
  openTabs?: readonly string[];
  onOpenTab?: (tab: string) => void;
  /** Tab key (`web:…`) */
  tab: string;
  /** Reload when this changes (e.g. after saving an HTML file) */
  reload?: number;
  /** The address bar or profile pill changed the tab key: replace in place */
  onNavigate: (tab: string) => void;
}) {
  useLang();
  const host = useStore((s) => s.hosts.find((h) => h.config.id === hostId));
  const isLocal = host?.config.kind === 'local';
  const isConnected = host?.status.status === 'connected';
  const { profiles } = useBrowserProfiles(hostId, isConnected);

  const parsed = useMemo(() => parseWebTab(tab), [tab]);
  const url = parsed.url;
  const file = parsed.file;
  const profileId = !file ? parsed.profileId : '';
  const activeProfile = useMemo(
    () => (profileId ? profiles.find((p) => p.id === profileId) : undefined),
    [profiles, profileId],
  );
  const canUseNative = canUseNativeBrowser(NATIVE_WEB, isLocal);
  // Lightweight unprofiled tabs keep existing behavior (NativeWeb on Windows, port-forward + iframe elsewhere).
  // Profiled tabs match BrowserSessionView's dual-engine model: Native WebView2 (or user-toggled CDP) on local Windows,
  // and Host Chrome CDP on remote hosts and non-Windows clients.
  const effectiveEngine: BrowserEngine = profileId
    ? resolveBrowserEngine(NATIVE_WEB, isLocal, parsed.engine)
    : 'native';
  const isCdpMode = !!profileId && !file && effectiveEngine === 'cdp';

  const downloadKey = profileId ? `wb:${hostId}:${profileId}` : `wb:${hostId}`;
  const [input, setInput] = useState(file ?? url);
  const [res, setRes] = useState<Resolved | null>(null);
  const [n, setN] = useState(0);
  const [tGen, setTGen] = useState(transportGen);
  useEffect(() => {
    const bump = () => setTGen(transportGen);
    transportSubs.add(bump);
    return () => {
      transportSubs.delete(bump);
    };
  }, []);
  const [loading, setLoading] = useState(false);
  const [switchingEngine, setSwitchingEngine] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);
  const addrWrapRef = useRef<HTMLDivElement>(null);

  const [shownInfo, setShownInfo] = useState<{ view: string; url: string }>({ view: '', url: '' });
  const [pageTitle, setPageTitle] = useState('');
  const [activeNativeLabel, setActiveNativeLabel] = useState('');
  const [zoomState, setZoomState] = useState<{ view: string; value: number }>({ view: '', value: 1 });
  const [cookieOpen, setCookieOpen] = useState(false);
  const [designMode, setDesignMode] = useState(false);
  const [picked, setPicked] = useState<DesignPickedElement | null>(null);
  const [designTray, setDesignTray] = useState<DesignTrayItem[]>([]);
  const [dlPopOpen, setDlPopOpen] = useState(false);
  const dlPopOpenRef = useRef(dlPopOpen);
  dlPopOpenRef.current = dlPopOpen;
  const [nativeDownloads, setNativeDownloads] = useState<BrowserDownload[]>(() => getNativeDownloads(downloadKey));
  const [diskDownloads, setDiskDownloads] = useState<BrowserDownload[]>([]);
  const [downloadsDir, setDownloadsDir] = useState('');
  const [downloadsLoading, setDownloadsLoading] = useState(false);
  const [unreadDownloads, setUnreadDownloads] = useState(() => getNativeUnread(downloadKey));
  const seenCdpCompletedRef = useRef<Set<string> | null>(null);
  const [nav, setNav] = useState<{ n: number; action: 'back' | 'forward' }>({ n: 0, action: 'back' });
  const [cdpStatus, setCdpStatus] = useState<BrowserViewStatus | null>(null);
  const [cdpQuality, setCdpQuality] = useState<string | null>(null);
  const [cdpDims, setCdpDims] = useState<{ aw: number; ah: number; cw: number; ch: number }>({ aw: 0, ah: 0, cw: 0, ch: 0 });
  const [hasDisplay, setHasDisplay] = useState(false);

  const selfNav = useRef<string | null>(null);
  const typedNav = useRef<string | null>(null);
  const pendingNavRef = useRef<{ view: string; tab: string; navSeq: number } | null>(null);

  const ident = useRef({ tab, view: tab });
  if (ident.current.tab !== tab) {
    const same = selfNav.current === tab || typedNav.current === tab;
    ident.current = { tab, view: same ? ident.current.view : tab };
  }
  const view = ident.current.view;
  const shown = shownInfo.view === view ? shownInfo.url : '';
  const cdpViewSid = useMemo(
    () => (isCdpMode ? acquirePanelCdpViewSid(hostId, view, tab) : ''),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [isCdpMode, hostId, view],
  );
  useEffect(() => {
    if (isCdpMode) updatePanelCdpTabKey(hostId, view, tab);
  }, [isCdpMode, hostId, view, tab]);

  useEffect(() => {
    if (!isCdpMode || !isConnected || !cdpViewSid) return;
    rpc<{ hasDisplay?: boolean }>(hostId, 'browserUse.status', { sessionId: cdpViewSid })
      .then((r) => setHasDisplay(!!r.hasDisplay))
      .catch(() => {});
  }, [isCdpMode, isConnected, hostId, cdpViewSid]);

  const zoom = isCdpMode
    ? clampZoom(cdpStatus?.zoom ?? 1)
    : zoomState.view === view
      ? zoomState.value
      : 1;

  useEffect(() => setInput(file ?? url), [tab]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    setPageTitle('');
    seenCdpCompletedRef.current = null;
  }, [view]);
  useEffect(() => {
    if (file) setCookieOpen(false);
  }, [file]);

  const buildNextKey = useCallback(
    (nextUrl: string, overrides?: { profileId?: string; engine?: BrowserEngine; keepInstance?: boolean }) => {
      const targetPid = overrides?.profileId !== undefined ? overrides.profileId : profileId;
      const targetEng = overrides?.engine !== undefined ? overrides.engine : parsed.engine;
      const keepInst = overrides?.keepInstance ?? true;
      return buildUniqueWebTabKey(
        {
          url: nextUrl,
          profileId: targetPid,
          engine: targetPid ? targetEng : undefined,
          instance: keepInst ? parsed.instance : undefined,
        },
        openTabs,
        tab,
      );
    },
    [profileId, parsed.engine, parsed.instance, openTabs, tab],
  );

  // Resolution effect for Native WebView2 / iframe mode (skipped in CDP mode, where host Chrome opens the URL directly)
  useEffect(() => {
    if (isCdpMode) {
      setRes(null);
      setLoading(false);
      if (!url) inputRef.current?.focus();
      return;
    }
    if (selfNav.current === tab) {
      selfNav.current = null;
      return;
    }
    typedNav.current = null;
    let alive = true;
    setRes((r) => (NATIVE_WEB && r && 'src' in r && !r.sandboxed ? r : null));
    if (!url) {
      if (pendingNavRef.current?.view === view) pendingNavRef.current = null;
      inputRef.current?.focus();
      return;
    }
    const navSeq = fileTabNavSeq.get(`${hostId}|${tab}`) ?? 0;
    (async (): Promise<Resolved> => {
      if (file) return { src: await previewUrl(hostId, root, file), sandboxed: true };
      let u: URL;
      try {
        u = new URL(url);
      } catch {
        return { error: tx('invalidAddress') };
      }
      if (!/^https?:$/.test(u.protocol)) return { error: tx('onlyHttpAndHttpsAddresses') };
      if (!isLocal && LOOPBACK.has(u.hostname)) {
        const port = Number(u.port || (u.protocol === 'https:' ? 443 : 80));
        const f = await forwardPort(hostId, port);
        const remote = tx('hostPort', { name: host?.config.name ?? tx('hostFallback'), port });
        const back = u.origin;
        u.hostname = 'localhost';
        u.port = String(f.localPort);
        return { src: u.toString(), sandboxed: false, via: `${remote} → localhost:${f.localPort}`, back, forwardOrigin: u.origin };
      }
      if (u.origin === location.origin) return { error: tx('thisAddressIsYiConsole') };
      return { src: u.toString(), sandboxed: false };
    })()
      .then((r) => {
        if (!alive) return;
        setRes('src' in r ? { ...r, view, navSeq } : r);
        if ('error' in r) {
          if (pendingNavRef.current?.view === view && pendingNavRef.current.navSeq === navSeq) {
            pendingNavRef.current = null;
          }
          setLoading(false);
        } else if (!NATIVE_WEB || r.sandboxed) {
          setLoading(true);
        }
      })
      .catch((e) => {
        if (!alive) return;
        if (pendingNavRef.current?.view === view && pendingNavRef.current.navSeq === navSeq) {
          pendingNavRef.current = null;
        }
        setLoading(false);
        setRes({ error: String(e?.message ?? e) });
      });
    return () => {
      alive = false;
    };
  }, [tab, hostId, root, isLocal, isCdpMode, file ? tGen : 0, n]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (reload) setN((x) => x + 1);
  }, [reload]);

  const currentNavSeq = fileTabNavSeq.get(`${hostId}|${tab}`) ?? 0;

  const go = () => {
    const v = input.trim();
    if (file && v === file) return setN((x) => x + 1);
    const cleanUrl = normalizeUrl(v);
    const next = buildNextKey(cleanUrl);
    typedNav.current = next;
    if (next === tab) {
      if (!(pendingNavRef.current && pendingNavRef.current.view === view && pendingNavRef.current.tab === next)) {
        setN((x) => x + 1);
      }
    } else {
      const navSeq = bumpFileTabNavSeq(hostId, next);
      if (NATIVE_WEB && !isCdpMode) {
        pendingNavRef.current = { view, tab: next, navSeq };
        setLoading(true);
      }
      onNavigate(next);
    }
  };

  const src = res && 'src' in res ? res.src : '';
  const native = !isCdpMode && NATIVE_WEB && !!res && 'src' in res && !res.sandboxed;
  const nativeReady = native && 'view' in res && res.view === view;
  const nativeStorageId = profileId && canUseNative ? nativeProfileStorageId(hostId, true, profileId) : undefined;

  const designModeRef = useRef(designMode);
  designModeRef.current = designMode;
  const activeNativeLabelRef = useRef(activeNativeLabel);
  activeNativeLabelRef.current = activeNativeLabel;

  const toggleDesignMode = useCallback(
    async (forceNext?: boolean) => {
      const next = forceNext ?? !designModeRef.current;
      setDesignMode(next);
      if (!next) setPicked(null);
      try {
        if (isCdpMode && cdpViewSid) {
          await rpc(hostId, 'browser.inspect.toggle', { sessionId: cdpViewSid, enabled: next });
        } else if (native && activeNativeLabelRef.current) {
          await nativeToggleInspect(activeNativeLabelRef.current, next);
        }
      } catch (e) {
        if (next) {
          setDesignMode(false);
          errorToast(e);
        }
      }
    },
    [isCdpMode, cdpViewSid, hostId, native],
  );

  useBack(designMode, () => void toggleDesignMode(false));

  useEffect(() => {
    return () => {
      if (designModeRef.current) {
        if (isCdpMode && cdpViewSid) {
          void rpc(hostId, 'browser.inspect.toggle', { sessionId: cdpViewSid, enabled: false }).catch(() => {});
        } else if (activeNativeLabel) {
          void nativeToggleInspect(activeNativeLabel, false).catch(() => {});
        }
      }
      setDesignMode(false);
      setPicked(null);
    };
  }, [activeNativeLabel, view, isCdpMode, cdpViewSid, hostId]);

  useEffect(() => {
    if (!native || !activeNativeLabel || !isTauri) return;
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
  }, [native, activeNativeLabel]);

  const canInspect = !file && ((native && !!activeNativeLabel) || (isCdpMode && !!cdpStatus?.running));

  useEffect(() => {
    if (!canInspect) return;
    const isMac = /Mac|iPhone|iPad/.test(navigator.platform);
    const onKey = (e: KeyboardEvent) => {
      const mod = isMac ? e.metaKey : e.ctrlKey;
      if (mod && e.shiftKey && !e.altKey && e.key.toLowerCase() === 'c') {
        if (document.querySelector('.modal-bg, .dlg-bg, .palette-scrim')) return;
        e.preventDefault();
        void toggleDesignMode();
      } else if (e.key === 'Escape' && designModeRef.current && isCdpMode) {
        e.preventDefault();
        void toggleDesignMode(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [canInspect, isCdpMode, toggleDesignMode]);

  const mapBack = useCallback(
    (u: string) => {
      if (!res || !('back' in res) || !res.back || !res.forwardOrigin) return u;
      try {
        const a = new URL(u);
        return a.origin === res.forwardOrigin ? res.back + a.pathname + a.search + a.hash : u;
      } catch {
        return u;
      }
    },
    [res],
  );

  const activeUrl = !file
    ? isCdpMode
      ? (cdpStatus?.url && cdpStatus.url !== 'about:blank' ? cdpStatus.url : url)
      : native && shown
        ? mapBack(shown)
        : url
    : '';
  const external = !file
    ? isCdpMode
      ? activeUrl
      : res && 'src' in res && !res.sandboxed
        ? (native && shown) || res.src
        : ''
    : '';
  const remoteHint = !isCdpMode && !native && !file && url && !LOOPBACK.has(safeHost(url));
  const effectiveTitle = isCdpMode ? (cdpStatus?.title ?? '') : pageTitle;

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
  } = useBrowserBookmarks(hostId, isConnected, activeUrl, effectiveTitle);

  const handleDlOpenChange = useCallback(
    (next: boolean) => {
      if (next) {
        setBmPopState(null);
        setUnreadDownloads(0);
        clearNativeUnread(downloadKey);
      }
      setDlPopOpen(next);
    },
    [downloadKey, setBmPopState],
  );
  const { triggerAutoPop, cancelAutoPop } = useDownloadsAutoPop(handleDlOpenChange);

  useEffect(() => {
    setNativeDownloads(getNativeDownloads(downloadKey));
    setUnreadDownloads(getNativeUnread(downloadKey));
    setDiskDownloads([]);
    setDownloadsDir('');
    cancelAutoPop();
    setDlPopOpen(false);
  }, [downloadKey, cancelAutoPop]);

  useEffect(
    () =>
      subscribeNativeDownloads(downloadKey, (list, done) => {
        setNativeDownloads(list);
        if (done?.ok) {
          if (done.autoOpen) {
            triggerAutoPop();
          } else if (dlPopOpenRef.current) {
            clearNativeUnread(downloadKey);
          } else {
            setUnreadDownloads((c) => c + 1);
            clearNativeUnread(downloadKey);
          }
        }
      }),
    [downloadKey, triggerAutoPop],
  );

  const fetchDiskDownloads = useCallback(async () => {
    if (!isConnected || !isCdpMode || !profileId) return;
    setDownloadsLoading(true);
    try {
      const r = await rpc<{ dir?: string; downloads?: BrowserDownload[] }>(hostId, 'browser.session.downloads', {
        sessionId: cdpViewSid,
        profileId,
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
  }, [isConnected, isCdpMode, profileId, hostId, cdpViewSid]);

  useEffect(() => {
    if (isCdpMode && isConnected) {
      void fetchDiskDownloads();
    }
  }, [isCdpMode, isConnected, dlPopOpen, fetchDiskDownloads]);

  useEffect(() => {
    if (!isCdpMode || !cdpStatus) return;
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
      }
    }
    if (newlyDone > 0) {
      triggerAutoPop();
      void fetchDiskDownloads();
    }
  }, [isCdpMode, cdpStatus, fetchDiskDownloads, triggerAutoPop]);

  const effectiveDownloads = useMemo(
    () => (isCdpMode ? mergeDownloads(cdpStatus?.downloads, diskDownloads) : nativeDownloads),
    [isCdpMode, cdpStatus?.downloads, diskDownloads, nativeDownloads],
  );

  const openUrlFromBar = (raw: string) => {
    const clean = normalizeUrl(raw);
    if (!clean) return;
    const next = buildNextKey(clean);
    typedNav.current = next;
    if (next === tab) {
      if (!(pendingNavRef.current && pendingNavRef.current.view === view && pendingNavRef.current.tab === next)) {
        setN((x) => x + 1);
      }
    } else {
      const navSeq = bumpFileTabNavSeq(hostId, next);
      if (NATIVE_WEB && !isCdpMode) {
        pendingNavRef.current = { view, tab: next, navSeq };
        setLoading(true);
      }
      onNavigate(next);
    }
  };

  const switchProfile = (nextProfileId: string) => {
    if (nextProfileId === profileId) return;
    if (sessionKey) recordSessionWebProfileChoice(sessionKey, nextProfileId);
    if (isCdpMode) releasePanelCdpViewByIdent(hostId, view);
    const currentUrl = activeUrl || url;
    const next = buildNextKey(currentUrl, {
      profileId: nextProfileId,
      engine: undefined,
      keepInstance: false,
    });
    bumpFileTabNavSeq(hostId, next);
    onNavigate(next);
  };

  const switchEngine = async (targetEngine: BrowserEngine) => {
    if (!profileId || !canUseNative || targetEngine === effectiveEngine || switchingEngine) return;
    setSwitchingEngine(true);
    try {
      if (targetEngine === 'cdp') {
        await syncNativeToCdpCookies(hostId, isLocal, profileId, activeNativeLabel);
      } else {
        await syncCdpToNativeCookies(hostId, isLocal, profileId, activeNativeLabel);
        releasePanelCdpViewByIdent(hostId, view);
      }
      const currentUrl = activeUrl || url;
      const next = buildNextKey(currentUrl, {
        profileId,
        engine: targetEngine === 'cdp' ? 'cdp' : undefined,
        keepInstance: false,
      });
      bumpFileTabNavSeq(hostId, next);
      onNavigate(next);
    } catch (e) {
      errorToast(e);
    } finally {
      setSwitchingEngine(false);
    }
  };

  const applyZoom = (next: number) => {
    const clean = clampZoom(next);
    setZoomState({ view, value: clean });
    if (isCdpMode && cdpViewSid && profileId) {
      void rpc(hostId, 'session.browserUse', {
        sessionId: cdpViewSid,
        profileId,
        action: 'zoom',
        zoom: clean,
      }).catch(errorToast);
    } else if (native && activeNativeLabel) {
      void nativeSetZoom(activeNativeLabel, clean).catch(errorToast);
    }
  };

  const openDevTools = useCallback(async () => {
    if (file) return;
    if (isCdpMode) {
      if (!isTauri) {
        toast(tbs('devtoolsDesktopOnly'));
        return;
      }
      if (!cdpViewSid || !cdpStatus?.running) {
        toast(tbs('nativeNoTabForDevtools'));
        return;
      }
      try {
        const r = await hubCall<{ url: string }>('browser.devtools.open', { id: hostId, sessionId: cdpViewSid });
        if (r?.url) openUrlExternal(r.url);
      } catch (e) {
        errorToast(e);
      }
      return;
    }
    if (!NATIVE_WEB) {
      toast(tbs('devtoolsDesktopOnly'));
      return;
    }
    if (!activeNativeLabel) {
      toast(tbs('nativeNoTabForDevtools'));
      return;
    }
    try {
      await nativeOpenDevTools(activeNativeLabel);
    } catch (e) {
      errorToast(e);
    }
  }, [file, isCdpMode, cdpViewSid, cdpStatus?.running, hostId, activeNativeLabel]);

  useEffect(() => {
    const enabled = !file && ((native && !!activeNativeLabel) || (isCdpMode && !!cdpStatus?.running));
    if (!enabled) return;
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
  }, [native, isCdpMode, cdpStatus?.running, file, activeNativeLabel, openDevTools]);

  const deleteDownloadItem = async (item: BrowserDownload) => {
    if (isCdpMode && profileId) {
      const baseName = item.state === 'completed' && item.path ? (item.path.split(/[\\/]/).pop() || '').trim() : '';
      await rpc(hostId, 'browser.session.downloads', {
        sessionId: cdpViewSid,
        profileId,
        action: 'delete',
        id: item.id.startsWith('disk:') ? undefined : item.id,
        name: baseName || undefined,
      });
      setDiskDownloads((prev) => prev.filter((x) => x.id !== item.id && x.path !== item.path));
      await fetchDiskDownloads();
      return;
    }
    setNativeDownloads(removeNativeDownload(downloadKey, item.id));
  };

  const clearDownloads = async () => {
    if (isCdpMode && profileId) {
      await rpc(hostId, 'browser.session.downloads', {
        sessionId: cdpViewSid,
        profileId,
        action: 'clear',
      });
      setDiskDownloads([]);
      await fetchDiskDownloads();
      return;
    }
    setNativeDownloads(clearFinishedNativeDownloads(downloadKey));
  };

  const cancelDownloadItem = async (item: BrowserDownload) => {
    if (!isCdpMode) {
      setNativeDownloads(await cancelNativeDownload(downloadKey, item.id, activeNativeLabel));
    }
  };

  const handleNavSettled = useCallback(
    (settledSeq: number) => {
      if (pendingNavRef.current && pendingNavRef.current.view === view && settledSeq >= pendingNavRef.current.navSeq) {
        pendingNavRef.current = null;
      }
    },
    [view],
  );

  const openChildTab = useCallback(
    (childUrl: string) => {
      if (!onOpenTab || !/^https?:/i.test(childUrl)) return;
      const next = buildUniqueWebTabKey(
        {
          url: childUrl,
          profileId,
          engine: profileId ? parsed.engine : undefined,
        },
        openTabs,
      );
      onOpenTab(next);
    },
    [onOpenTab, profileId, parsed.engine, openTabs],
  );

  const onWeb = (e: WebEvent) => {
    const pending = pendingNavRef.current && pendingNavRef.current.view === view ? pendingNavRef.current : null;
    const staleForPending = !!pending && (typeof e.navSeq !== 'number' || e.navSeq < pending.navSeq);
    if (e.kind === 'loading') setLoading(true);
    else if ((e.kind === 'loaded' || e.kind === 'error' || e.kind === 'blocked') && !staleForPending) setLoading(false);
    if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.title !== undefined && !staleForPending) {
      setPageTitle(e.title);
    }
    if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.url && /^https?:/i.test(e.url)) {
      if (staleForPending) return;
      setShownInfo({ view, url: e.url });
      const mapped = mapBack(e.url);
      const key = buildNextKey(mapped);
      if (key !== tab) {
        selfNav.current = key;
        onNavigate(key);
      }
    } else if (e.kind === 'zoom' && typeof e.zoom === 'number') {
      setZoomState({ view, value: clampZoom(e.zoom) });
    } else if (e.kind === 'newWindow' && e.url) {
      openChildTab(mapBack(e.url));
    } else if (e.kind === 'blocked') {
      toast(tx('blockedNavigation', { url: e.url ?? '' }));
    } else if (e.kind === 'error' && !staleForPending) {
      setRes({ error: e.title ?? '' });
    }
  };

  const handleCdpPageUrlChange = useCallback(
    (liveUrl: string) => {
      if (!/^https?:/i.test(liveUrl)) return;
      setInput(liveUrl);
      const key = buildNextKey(liveUrl);
      if (key !== tab) {
        fileTabNavSeq.delete(`${hostId}|${key}`);
        selfNav.current = key;
        onNavigate(key);
      }
    },
    [buildNextKey, tab, hostId, onNavigate],
  );

  const openProfileMenu = (e: React.MouseEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    openMenu({ clientX: Math.max(8, r.left), clientY: r.bottom + 4 }, [
      {
        label: tx('noProfileOption'),
        icon: 'globe',
        active: !profileId,
        run: () => switchProfile(''),
      },
      ...(profiles.length > 0 ? ['-' as const] : []),
      ...profiles.map((p) => ({
        label: p.isDefault ? tbs('profileOptionDefault', { name: p.name }) : p.name,
        icon: 'layers' as const,
        active: p.id === profileId,
        run: () => switchProfile(p.id),
      })),
      ...(profileId
        ? [
            '-' as const,
            ...(canUseNative
              ? [
                  {
                    label:
                      effectiveEngine === 'native'
                        ? tbs('switchToCdpWithMigrate')
                        : tbs('switchToNativeWithMigrate'),
                    icon: 'swap' as const,
                    disabled: switchingEngine,
                    run: () => void switchEngine(effectiveEngine === 'native' ? 'cdp' : 'native'),
                  },
                ]
              : [
                  {
                    label: isLocal ? tbs('remoteCdpOnlyHint') : tbs('remoteHostCdpOnlyHint'),
                    icon: 'globe' as const,
                    disabled: true,
                    run: () => {},
                  },
                ]),
          ]
        : []),
      '-',
      {
        label: tbs('manageContainersTitle'),
        icon: 'layers',
        run: () => openBrowserProfileModal(hostId),
      },
    ]);
  };

  const openCdpSizeMenu = (r: DOMRect) => {
    if (!isCdpMode || !cdpViewSid) return;
    const aw = Math.max(MIN_SIZE, cdpDims.aw);
    const ah = Math.max(MIN_SIZE, cdpDims.ah);
    const { cw, ch } = cdpDims;
    const device = cdpStatus?.device ?? null;
    const near = (w: number, h: number) => !device && Math.abs(cw - w) <= 20 && Math.abs(ch - h) <= 2;
    const setSize = (w: number, h: number) =>
      void rpc(hostId, 'session.browserUse', { sessionId: cdpViewSid, profileId, action: 'size', width: w, height: h }).catch(errorToast);
    openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, [
      { label: ai('sizeFit'), hint: `${aw}×${ah}`, icon: 'fit', active: near(aw, ah), run: () => setSize(aw, ah) },
      ...RATIOS.map(([rw, rh]) => {
        const [w, h] = ratioSize(rw, rh, aw, ah);
        return { label: `${rw}:${rh}`, hint: `${w}×${h}`, active: near(w, h) && !near(aw, ah), run: () => setSize(w, h) };
      }),
      '-',
      ...DEVICES.map((d) => ({
        label: d,
        active: device === d,
        run: () => void rpc(hostId, 'session.browserUse', { sessionId: cdpViewSid, profileId, action: 'size', device: d }).catch(errorToast),
      })),
      '-',
      {
        label: ai('sizeCustom'),
        hint: cw && ch ? `${cw}×${ch}` : undefined,
        run: async () => {
          const v = await askText({ title: ai('sizeCustomTitle'), value: cw && ch ? `${cw}x${ch}` : '1280x720', placeholder: '1280x720' });
          const m = v?.trim().match(/^(\d+)\s*[x×*, ]\s*(\d+)$/i);
          if (m) setSize(Number(m[1]), Number(m[2]));
        },
      },
      {
        label: ai('sizeDefault'),
        run: () => void rpc(hostId, 'session.browserUse', { sessionId: cdpViewSid, profileId, action: 'size' }).catch(errorToast),
      },
    ]);
  };

  const openCdpQualityMenu = (r: DOMRect) => {
    openMenu({ clientX: r.right - 200, clientY: r.bottom + 4 }, [
      { label: ai('qualityAuto'), active: cdpQuality === null, run: () => setCdpQuality(null) },
      { label: ai('qualityLow'), active: cdpQuality === 'low', run: () => setCdpQuality('low') },
      { label: ai('qualityMedium'), active: cdpQuality === 'medium', run: () => setCdpQuality('medium') },
      { label: ai('qualityHigh'), active: cdpQuality === 'high', run: () => setCdpQuality('high') },
    ]);
  };

  const profileDrawerMeta: BrowserSessionMeta | undefined = profileId
    ? {
        profileId,
        profileName: activeProfile?.name ?? profileId,
        color: activeProfile?.color ?? 'blue',
        engine: effectiveEngine,
        persist: true,
      }
    : undefined;

  const handleDataCleared = async (scope: 'cache' | 'cookies' | 'all') => {
    if (!profileId) return;
    try {
      if (effectiveEngine === 'native' && canUseNative && nativeStorageId) {
        await nativeClearProfileData(nativeStorageId, scope);
      } else if (isCdpMode) {
        await rpc(hostId, 'browser.session.clearData', {
          sessionId: cdpViewSid,
          profileId,
          cookies: scope === 'cookies' || scope === 'all',
          cache: scope === 'cache' || scope === 'all',
        });
      }
      setN((x) => x + 1);
    } catch (e) {
      errorToast(e);
    }
  };

  const info = sessionId ? sessionInfo(hostId, sessionId) : undefined;
  const handoffUrl = activeUrl || url;
  const aiOk = !!info && !!onOpenTab && canUseBrowser(hostStatus(hostId).hello, info) && /^https?:/i.test(handoffUrl);
  const canHistoryNav = native || (isCdpMode && !!cdpStatus?.running);
  const canReload = isCdpMode ? /^https?:/i.test(url) : !!src;
  const showAdvancedControls = !file && (native || isCdpMode);
  const isBusyLoading = isCdpMode ? !!cdpStatus?.loading : loading;

  return (
    <div className="wb">
      <div className="wb-bar">
        {canHistoryNav && (
          <>
            <button
              className="icon-btn"
              title={tx('back')}
              onClick={() => {
                if (isCdpMode && cdpViewSid) {
                  void rpc(hostId, 'session.browserUse', { sessionId: cdpViewSid, profileId, action: 'back' }).catch(errorToast);
                  return;
                }
                if (pendingNavRef.current?.view === view) pendingNavRef.current = null;
                setNav((v) => ({ n: v.n + 1, action: 'back' }));
              }}
            >
              <Icon name="back" size={14} />
            </button>
            <button
              className="icon-btn"
              title={tx('forward')}
              onClick={() => {
                if (isCdpMode && cdpViewSid) {
                  void rpc(hostId, 'session.browserUse', { sessionId: cdpViewSid, profileId, action: 'forward' }).catch(errorToast);
                  return;
                }
                if (pendingNavRef.current?.view === view) pendingNavRef.current = null;
                setNav((v) => ({ n: v.n + 1, action: 'forward' }));
              }}
            >
              <Icon name="forward" size={14} />
            </button>
          </>
        )}
        <button
          className="icon-btn"
          title={tx('reload')}
          disabled={!canReload}
          onClick={() => {
            if (pendingNavRef.current?.view === view) pendingNavRef.current = null;
            setN((x) => x + 1);
          }}
        >
          <Icon name="refresh" size={14} />
        </button>
        {!file && (
          <button
            type="button"
            className="bs-pill"
            title={profileId ? tbs('containerEnginePillTip') : tx('profilePickerTip')}
            onClick={openProfileMenu}
          >
            {profileId ? (
              <>
                <span className={`bs-dot bs-bg-${activeProfile?.color || 'blue'}`} />
                <span className="truncate">{activeProfile?.name ?? profileId}</span>
              </>
            ) : (
              <>
                <Icon name="layers" size={12} />
                <span className="truncate">{tx('noProfileShort')}</span>
              </>
            )}
            {switchingEngine && <span className="spinner mini" />}
            <Icon name="down" size={11} />
          </button>
        )}
        <div ref={addrWrapRef} className="bs-addr-wrap">
          <form
            className="wb-addr"
            onSubmit={(e) => {
              e.preventDefault();
              go();
            }}
          >
            {isBusyLoading && <span className="spinner" />}
            <input
              ref={inputRef}
              value={input}
              onChange={(e) => setInput(e.target.value)}
              onFocus={(e) => e.target.select()}
              placeholder={
                isLocal
                  ? tx('addressOrPortEG')
                  : tx('addressOrPortRemote', { name: host?.config.name ?? tx('theHostFallback') })
              }
              aria-label={tx('address')}
              spellCheck={false}
            />
            <BrowserZoomControl
              zoom={zoom}
              disabled={isCdpMode ? !cdpStatus?.running : !src || (native && !activeNativeLabel)}
              onChange={applyZoom}
            />
            {!file && (
              <button
                type="button"
                className={`bs-star-btn ${matchedBookmark ? 'starred' : ''}`}
                title={matchedBookmark ? tbs('bookmarkEditTooltip') : tbs('bookmarkAddTooltip')}
                aria-label={matchedBookmark ? tbs('bookmarkEditTooltip') : tbs('bookmarkAddTooltip')}
                onClick={() => {
                  cancelAutoPop();
                  handleDlOpenChange(false);
                  void handleStarClick();
                }}
                onContextMenu={(e) => {
                  e.preventDefault();
                  openMenu(e, [
                    {
                      label: showBookmarksBar ? tbs('hideBookmarksBar') : tbs('showBookmarksBar'),
                      icon: 'star',
                      run: () => setShowBookmarksBar(!showBookmarksBar),
                    },
                  ]);
                }}
              >
                <Icon name="star" size={14} />
              </button>
            )}
          </form>
          {!file && (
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
          )}
        </div>
        {!isCdpMode && res && 'via' in res && res.via && res.forwardOrigin && safeOrigin(native && shown ? shown : src) === res.forwardOrigin && (
          <span className="wb-via truncate" title={tx('forwarded', { via: res.via })}>
            <Icon name="forward" size={11} /> {tx('forwarded2')}
          </span>
        )}
        {aiOk && (
          <button
            className="icon-btn"
            title={ai('handToAi')}
            disabled={!handoffUrl || !!file}
            onClick={() => {
              void (async () => {
                if (profileId && effectiveEngine === 'native') {
                  await syncNativeToCdpCookies(hostId, isLocal, profileId, activeNativeLabel);
                }
                await handToAiBrowser(hostId, sessionId!, handoffUrl, profileId || undefined);
                onOpenTab?.(AI_PREFIX + sessionId);
              })().catch(errorToast);
            }}
          >
            <Icon name="bot" size={14} />
          </button>
        )}
        {canInspect && (
          <button
            type="button"
            className={`dm-toggle-pill ${designMode ? 'active' : ''}`}
            title={ai('designModeToggleHint')}
            aria-pressed={designMode}
            onClick={() => void toggleDesignMode()}
          >
            <Icon name="target" size={13} />
            <span className="dm-toggle-label">{ai('pickElementShort')}</span>
          </button>
        )}
        {showAdvancedControls && (
          <>
            <button
              type="button"
              className={`icon-btn ${cookieOpen ? 'active' : ''}`}
              aria-pressed={cookieOpen}
              title={tbs('cookiesDrawerButton')}
              onClick={() => setCookieOpen((v) => !v)}
            >
              <Icon name="cookie" size={14} />
            </button>
            <BrowserDownloadsControl
              hostId={hostId}
              effectiveEngine={isCdpMode ? 'cdp' : 'native'}
              isLocalHost={isLocal}
              downloads={effectiveDownloads}
              downloadsDir={isCdpMode ? downloadsDir : ''}
              loading={isCdpMode ? downloadsLoading : false}
              unreadCount={unreadDownloads}
              open={dlPopOpen}
              onOpenChange={handleDlOpenChange}
              onInteract={cancelAutoPop}
              onCancel={cancelDownloadItem}
              onDelete={deleteDownloadItem}
              onClear={clearDownloads}
            />
          </>
        )}
        <button
          type="button"
          className="icon-btn"
          title={ai('browserStatusSettings')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, [
              {
                label: tx('copyAddress'),
                icon: 'copy',
                disabled: !external,
                run: () => void writeClipboard(external).then(() => toast(tx('copied'))),
              },
              ...(isMobileApp && !isCdpMode
                ? [
                    {
                      label: tx('openInAppBrowser'),
                      icon: 'maximize' as const,
                      disabled: !external,
                      run: () => openUrl(external),
                    },
                  ]
                : []),
              {
                label: tx('openInSystemBrowser'),
                icon: 'external',
                disabled: !external,
                run: () => openUrlExternal(external),
              },
              ...(!file
                ? [
                    {
                      label: showBookmarksBar ? tbs('hideBookmarksBar') : tbs('showBookmarksBar'),
                      icon: 'star' as const,
                      run: () => setShowBookmarksBar(!showBookmarksBar),
                    },
                  ]
                : []),
              ...(showAdvancedControls
                ? [
                    '-' as const,
                    {
                      label: tbs('openDevtoolsMenu'),
                      icon: 'code' as const,
                      disabled: isCdpMode ? !cdpStatus?.running : !activeNativeLabel,
                      run: () => void openDevTools(),
                    },
                  ]
                : []),
              ...(isCdpMode
                ? [
                    '-' as const,
                    {
                      label: ai('sizeMenu'),
                      icon: 'maximize' as const,
                      disabled: !cdpStatus?.running,
                      run: () => openCdpSizeMenu(r),
                    },
                    {
                      label: ai('quality'),
                      icon: 'settings' as const,
                      run: () => openCdpQualityMenu(r),
                    },
                    ...(isLocal && hasDisplay && cdpStatus?.running
                      ? [
                          {
                            label: cdpStatus.headless ? ai('viewHeadedButton') : ai('viewHeadlessButton'),
                            icon: (cdpStatus.headless ? 'external' : 'minimize') as 'external' | 'minimize',
                            run: () =>
                              void rpc(hostId, 'session.browserUse', {
                                sessionId: cdpViewSid,
                                profileId,
                                action: cdpStatus.headless ? 'headed' : 'headless',
                              }).catch(errorToast),
                          },
                        ]
                      : []),
                  ]
                : []),
            ]);
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
      {!file && (
        <BrowserBookmarksBar
          bookmarks={bookmarks}
          visible={showBookmarksBar}
          activeUrl={activeUrl}
          activeTitle={effectiveTitle}
          hostId={hostId}
          onOpenUrl={openUrlFromBar}
          onOpenNewTab={(u) => openChildTab(u)}
          onEditBookmark={(bm) => {
            cancelAutoPop();
            handleDlOpenChange(false);
            setBmPopState({ bookmark: bm, isNew: false });
          }}
          onBookmarksChanged={() => void loadBookmarks()}
          onHideBar={() => setShowBookmarksBar(false)}
        />
      )}
      {remoteHint && src && (
        <div className="wb-tip">
          {tx('blankPageSomeSitesRefuse')}
          {isMobileApp && (
            <>
              <button className="link-btn" onClick={() => openUrl(src)}>
                {tx('openInAppBrowser')}
              </button>
              {' · '}
            </>
          )}
          <button className="link-btn" onClick={() => openUrlExternal(src)}>
            {tx('openInSystemBrowser')}
          </button>
        </div>
      )}
      <div className="wb-split">
        <div className="wb-body">
          {isCdpMode ? (
            <CdpViewportPane
              key={cdpViewSid}
              hostId={hostId}
              viewSid={cdpViewSid}
              profileId={profileId}
              url={url}
              navSeq={currentNavSeq}
              reloadSeq={n}
              quality={cdpQuality}
              connected={isConnected}
              designMode={designMode}
              emptyView={<StartPage hostId={hostId} isLocal={isLocal} onOpen={(u) => openUrlFromBar(u)} />}
              onStatus={setCdpStatus}
              onPageUrlChange={handleCdpPageUrlChange}
              onPopupUrl={openChildTab}
              onElementPicked={(el) => setPicked(el)}
              onFrameDim={setCdpDims}
            />
          ) : !url ? (
            <StartPage hostId={hostId} isLocal={isLocal} onOpen={(u) => openUrlFromBar(u)} />
          ) : res && 'error' in res ? (
            <div className="wp-empty">
              <div className="wp-empty-title">{tx('cannotOpenThisAddress')}</div>
              <div className="muted small">{res.error}</div>
            </div>
          ) : src && native ? (
            nativeReady ? (
              <NativeWeb
                key={view}
                src={src}
                navSeq={res && 'navSeq' in res ? res.navSeq : undefined}
                poolKey={`${hostId}|${tab}`}
                profileId={nativeStorageId}
                downloadKey={!file ? downloadKey : undefined}
                reload={n}
                nav={nav}
                onEvent={onWeb}
                onLabelReady={setActiveNativeLabel}
                onNavSettled={handleNavSettled}
              />
            ) : (
              <div className="wb-native" />
            )
          ) : src ? (
            <div className="wb-frame-wrap">
              <iframe
                key={`${src}#${n}`}
                className="wb-frame"
                src={src}
                title={webTabTitle(tab)}
                style={
                  !isDefaultZoom(zoom)
                    ? {
                        width: `${100 / zoom}%`,
                        height: `${100 / zoom}%`,
                        transform: `scale(${zoom})`,
                        transformOrigin: '0 0',
                      }
                    : undefined
                }
                sandbox={
                  res && 'sandboxed' in res && res.sandboxed
                    ? 'allow-scripts allow-forms allow-modals allow-popups allow-downloads'
                    : 'allow-scripts allow-same-origin allow-forms allow-modals allow-popups allow-popups-to-escape-sandbox allow-downloads'
                }
                referrerPolicy="no-referrer"
                allow="clipboard-write; fullscreen"
                onLoad={() => setLoading(false)}
              />
            </div>
          ) : null}
        </div>
        {showAdvancedControls && cookieOpen && (
          <aside className="wb-cookie-drawer">
            <BrowserCookieDrawer
              hostId={hostId}
              sessionId={isCdpMode ? cdpViewSid : undefined}
              meta={profileDrawerMeta}
              effectiveEngine={isCdpMode ? 'cdp' : 'native'}
              cdpReady={isCdpMode ? !!cdpStatus?.running : true}
              isLocalHost={isLocal}
              activeUrl={activeUrl}
              activeNativeLabel={activeNativeLabel}
              switching={switchingEngine}
              onSwitchEngine={profileId && canUseNative ? switchEngine : undefined}
              onOpenProfiles={profileId ? () => openBrowserProfileModal(hostId) : undefined}
              onDataCleared={(sc) => void handleDataCleared(sc)}
            />
          </aside>
        )}
      </div>
      <DesignModeOverlay
        hostId={hostId}
        sessionId={sessionId}
        picked={picked}
        onDismissPicked={() => setPicked(null)}
        tray={designTray}
        onAddToTray={(item) => setDesignTray((cur) => [...cur, item])}
        onRemoveFromTray={(id) => setDesignTray((cur) => cur.filter((x) => x.id !== id))}
        onClearTray={() => setDesignTray([])}
        onSent={() => void toggleDesignMode(false)}
      />
    </div>
  );
}

function safeOrigin(u: string) {
  try {
    return new URL(u).origin;
  } catch {
    return '';
  }
}

function safeHost(u: string) {
  try {
    return new URL(u).hostname;
  } catch {
    return '';
  }
}

/** New tab: list the ports listening on the host; click one to open it */
function StartPage({ hostId, isLocal, onOpen }: { hostId: string; isLocal: boolean; onOpen: (url: string) => void }) {
  const [ports, setPorts] = useState<{ port: number; process?: string | null }[] | null>(null);
  useEffect(() => {
    rpc<{ ports: { port: number; process?: string | null }[] }>(hostId, 'ports.list')
      .then((r) => setPorts(r.ports))
      .catch(() => setPorts([]));
  }, [hostId]);
  return (
    <div className="wb-start">
      <div className="wb-start-title">{tx('openAPage')}</div>
      <div className="muted small">
        {tx('enterAnAddressOrPort')}
        {isLocal ? '' : tx('localhostMeansThisHostAnd')}
        {tx('rightClickAnHtmlFile')}
      </div>
      {ports && ports.length > 0 && (
        <>
          <div className="section-title">{tx('portsListeningOnTheHost')}</div>
          <div className="wb-ports">
            {ports.map((p) => (
              <button key={p.port} className="wb-port" onClick={() => onOpen(`http://localhost:${p.port}/`)}>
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
