import { useCallback, useEffect, useRef, useState } from 'react';
import { useBack } from '../back';
import {
  cancelNativeDownload,
  clearFinishedNativeDownloads,
  clearNativeUnread,
  getNativeDownloads,
  getNativeUnread,
  removeNativeDownload,
  subscribeNativeDownloads,
} from '../browserDownloadsStore';
import { canUseBrowser } from '../browserUse';
import { clampZoom, isDefaultZoom } from '../browserZoom';
import { writeClipboard } from '../clipboard';
import { getT } from '../i18n';
import { isHttpPreviewBase } from '../previewSupport';
import { errorToast, hostStatus, sessionInfo, toast, useStore } from '../store';
import { hubCall, isTauri, onHubEvent, rpc } from '../transport';
import type { BrowserDownload } from '../types';
import { AI_PREFIX, handToAiBrowser, isAiTab } from './AiBrowser';
import { BookmarkStarPopover, BrowserBookmarksBar } from './BrowserBookmarksBar';
import { BrowserDownloadsControl, useBrowserBookmarks, useDownloadsAutoPop } from './BrowserChrome';
import { BrowserCookieDrawer } from './BrowserCookieDrawer';
import { BrowserZoomControl } from './BrowserZoomControl';
import { Icon } from './Icon';
import { NATIVE_WEB, NativeWeb, nativeCaptureElement, nativeOpenDevTools, nativeSetZoom, nativeToggleInspect, type WebEvent } from './NativeWeb';
import { DesignModeOverlay, type DesignPickedElement, type DesignTrayItem } from './DesignModeOverlay';
import { openMenu } from './Overlay';
import { forwardPort, isMobileApp, openUrl, openUrlExternal } from './PortsView';

const tx = getT('browser');
const ai = getT('browserUse');
const tbs = getT('browserSession');

// Browser tab in the file panel: a native child webview on Windows desktop (NativeWeb.tsx), an iframe elsewhere.
// With the native webview, sites that forbid embedding work and the address bar follows navigation; the
// notes below about the iframe apply to the other platforms and to HTML previews (always a sandboxed iframe).
// - localhost addresses on a remote host are first port-forwarded to this machine, then opened in the iframe;
// - HTML files on the host are fetched by directory via the ahfs protocol (/fsv/ in yi-web), so relative resources load too;
// - addresses on the app's own origin are never loaded, and HTML previews go into a sandbox without allow-same-origin, so pages can't touch the app's APIs.
// After navigating via a link in a cross-origin page we can't read the new URL, so the address bar doesn't follow; sites that forbid embedding show blank, and we offer "Open in system browser".

/** Tab key: web:<url>, an empty url is a new tab; file:<absolute path> is an HTML file on the host; aiweb:<session> is
 *  that session's AI browser (AiBrowser.tsx), counted as a web tab so file operations leave it alone */
export const WEB_PREFIX = 'web:';
export const isWebTab = (t: string) => t.startsWith(WEB_PREFIX) || isAiTab(t);
export const webTabUrl = (t: string) => (isAiTab(t) ? '' : t.slice(WEB_PREFIX.length));
export const webTabFile = (t: string) => (webTabUrl(t).startsWith('file:') ? webTabUrl(t).slice(5) : null);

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

/** True when the preview base uses HTTP(S) (Windows/Android `http://ahfs.localhost/` or yi-web `/fsv/`),
 *  false on custom-scheme Tauri platforms (`ahfs://localhost/` on macOS/Linux) where WKWebView may block cross-scheme subresources. */
export async function supportsStreamingFilePreview(): Promise<boolean> {
  return isHttpPreviewBase(await previewBaseUrl());
}

/** Preview URL for a file in a directory on the host */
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

/** Streaming preview URL for a single file (images / PDFs), avoiding Base64/RPC overhead on local hosts */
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

/** `back`: the original origin when `src` is a port forwarded to this machine, to map navigation back to it */
/** `view`: the webview identity it was resolved for (a native view only shows a resolution of its own tab) */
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
  onOpenTab,
}: {
  hostId: string;
  root: string;
  /** The session of the file panel: "Hand to AI browser" opens the page in its AI browser */
  sessionId?: string;
  onOpenTab?: (tab: string) => void;
  /** Tab key (web:…) */
  tab: string;
  /** Reload when this changes (e.g. after saving an HTML file) */
  reload?: number;
  /** The address bar changed the URL: switch to the new tab key */
  onNavigate: (tab: string) => void;
}) {
  const host = useStore((s) => s.hosts.find((h) => h.config.id === hostId));
  const isLocal = host?.config.kind === 'local';
  const isConnected = host?.status.status === 'connected';
  const url = webTabUrl(tab);
  const file = webTabFile(tab);
  const downloadKey = `wb:${hostId}`;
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
  const inputRef = useRef<HTMLInputElement>(null);
  const addrWrapRef = useRef<HTMLDivElement>(null);
  // Native webview: the page it shows now, and the tab key we switched to because of that (not a new address)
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
  const [unreadDownloads, setUnreadDownloads] = useState(() => getNativeUnread(downloadKey));
  const [nav, setNav] = useState<{ n: number; action: 'back' | 'forward' }>({ n: 0, action: 'back' });
  const selfNav = useRef<string | null>(null);
  // The tab key we switched to from our own address bar: same webview, it just navigates
  const typedNav = useRef<string | null>(null);
  const pendingNavRef = useRef<{ view: string; tab: string; navSeq: number } | null>(null);
  // Identity of the native webview: changes only when the panel switches to another tab, not when this tab's
  // key follows the page or the address bar (worked out during render, so the key and the pool key change together)
  const ident = useRef({ tab, view: tab });
  if (ident.current.tab !== tab) {
    const same = selfNav.current === tab || typedNav.current === tab;
    ident.current = { tab, view: same ? ident.current.view : tab };
  }
  const view = ident.current.view;
  const shown = shownInfo.view === view ? shownInfo.url : '';
  const zoom = zoomState.view === view ? zoomState.value : 1;

  useEffect(() => setInput(file ?? url), [tab]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    setPageTitle('');
  }, [view]);
  useEffect(() => {
    if (file) setCookieOpen(false);
  }, [file]);

  useEffect(() => {
    if (selfNav.current === tab) {
      selfNav.current = null;
      return;
    }
    typedNav.current = null;
    let alive = true;
    // A native webview stays and navigates to the new address once it's resolved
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
      // localhost on a remote host is that machine itself, so forward it to this machine first
      if (!isLocal && LOOPBACK.has(u.hostname)) {
        const port = Number(u.port || (u.protocol === 'https:' ? 443 : 80));
        const f = await forwardPort(hostId, port);
        const remote = tx('hostPort', { name: host?.config.name ?? tx('hostFallback'), port });
        const back = u.origin;
        u.hostname = 'localhost';
        u.port = String(f.localPort);
        return { src: u.toString(), sandboxed: false, via: `${remote} → localhost:${f.localPort}`, back, forwardOrigin: u.origin };
      }
      // Pages on the app's own origin could call the app's APIs directly; don't open them here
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
  }, [tab, hostId, root, isLocal, file ? tGen : 0, n]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (reload) setN((x) => x + 1);
  }, [reload]);

  const go = () => {
    const v = input.trim();
    if (file && v === file) return setN((x) => x + 1);
    const next = WEB_PREFIX + normalizeUrl(v);
    typedNav.current = next;
    if (next === tab) {
      if (!(pendingNavRef.current && pendingNavRef.current.view === view && pendingNavRef.current.tab === next)) {
        setN((x) => x + 1);
      }
    } else {
      const navSeq = bumpFileTabNavSeq(hostId, next);
      if (NATIVE_WEB) {
        pendingNavRef.current = { view, tab: next, navSeq };
        setLoading(true);
      }
      onNavigate(next);
    }
  };
  const src = res && 'src' in res ? res.src : '';
  const native = NATIVE_WEB && !!res && 'src' in res && !res.sandboxed;
  const nativeReady = native && 'view' in res && res.view === view;
  const designModeRef = useRef(designMode);
  designModeRef.current = designMode;
  const activeNativeLabelRef = useRef(activeNativeLabel);
  activeNativeLabelRef.current = activeNativeLabel;

  const exitDesignMode = useCallback(() => {
    const lbl = activeNativeLabelRef.current;
    setDesignMode(false);
    setPicked(null);
    if (lbl) void nativeToggleInspect(lbl, false).catch(() => {});
  }, []);

  useBack(designMode, exitDesignMode);

  // Cleanly tear down injected Design Mode overlay on label change, tab switch, or unmount so WebView2 never stays desynced.
  useEffect(() => {
    return () => {
      if (designModeRef.current && activeNativeLabel) {
        void nativeToggleInspect(activeNativeLabel, false).catch(() => {});
      }
      setDesignMode(false);
      setPicked(null);
    };
  }, [activeNativeLabel, view]);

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

  useEffect(() => {
    if (!native || file || !activeNativeLabel) return;
    const isMac = /Mac|iPhone|iPad/.test(navigator.platform);
    const onKey = (e: KeyboardEvent) => {
      const mod = isMac ? e.metaKey : e.ctrlKey;
      if (mod && e.shiftKey && !e.altKey && e.key.toLowerCase() === 'c') {
        if (document.querySelector('.modal-bg, .dlg-bg, .palette-scrim')) return;
        e.preventDefault();
        const next = !designModeRef.current;
        setDesignMode(next);
        if (!next) setPicked(null);
        void nativeToggleInspect(activeNativeLabel, next).catch((err) => {
          setDesignMode(false);
          errorToast(err);
        });
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [native, file, activeNativeLabel]);
  const external = res && 'src' in res && !res.sandboxed ? (native && shown) || res.src : '';
  const remoteHint = !native && !file && url && !LOOPBACK.has(safeHost(url));
  /** A page address in the webview -> the address as the user knows it (undoing the port forward) */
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
  const activeUrl = !file ? (native && shown ? mapBack(shown) : url) : '';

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
  } = useBrowserBookmarks(hostId, isConnected, activeUrl, pageTitle);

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

  const openUrlFromBar = (raw: string) => {
    const clean = normalizeUrl(raw);
    if (!clean) return;
    const next = WEB_PREFIX + clean;
    typedNav.current = next;
    if (next === tab) {
      if (!(pendingNavRef.current && pendingNavRef.current.view === view && pendingNavRef.current.tab === next)) {
        setN((x) => x + 1);
      }
    } else {
      const navSeq = bumpFileTabNavSeq(hostId, next);
      if (NATIVE_WEB) {
        pendingNavRef.current = { view, tab: next, navSeq };
        setLoading(true);
      }
      onNavigate(next);
    }
  };

  const applyZoom = (next: number) => {
    const clean = clampZoom(next);
    setZoomState({ view, value: clean });
    if (native && activeNativeLabel) {
      void nativeSetZoom(activeNativeLabel, clean).catch(errorToast);
    }
  };

  const openDevTools = useCallback(async () => {
    if (file) return;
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
  }, [file, activeNativeLabel]);

  useEffect(() => {
    if (!native || file || !activeNativeLabel) return;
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
  }, [native, file, activeNativeLabel, openDevTools]);

  const deleteDownloadItem = async (item: BrowserDownload) => {
    setNativeDownloads(removeNativeDownload(downloadKey, item.id));
  };

  const clearDownloads = async () => {
    setNativeDownloads(clearFinishedNativeDownloads(downloadKey));
  };

  const cancelDownloadItem = async (item: BrowserDownload) => {
    setNativeDownloads(await cancelNativeDownload(downloadKey, item.id, activeNativeLabel));
  };

  const handleNavSettled = useCallback(
    (settledSeq: number) => {
      if (pendingNavRef.current && pendingNavRef.current.view === view && settledSeq >= pendingNavRef.current.navSeq) {
        pendingNavRef.current = null;
      }
    },
    [view],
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
      const key = WEB_PREFIX + mapBack(e.url);
      if (key !== tab) {
        selfNav.current = key;
        onNavigate(key);
      }
    } else if (e.kind === 'zoom' && typeof e.zoom === 'number') {
      setZoomState({ view, value: clampZoom(e.zoom) });
    } else if (e.kind === 'newWindow' && e.url) {
      if (/^https?:/i.test(e.url)) onOpenTab?.(WEB_PREFIX + mapBack(e.url));
    } else if (e.kind === 'blocked') {
      toast(tx('blockedNavigation', { url: e.url ?? '' }));
    } else if (e.kind === 'error' && !staleForPending) {
      setRes({ error: e.title ?? '' });
    }
  };
  const info = sessionId ? sessionInfo(hostId, sessionId) : undefined;
  // The original address: on a remote host, localhost is that host, which is where the AI browser runs too
  const aiOk = !!info && !!onOpenTab && canUseBrowser(hostStatus(hostId).hello, info) && /^https?:/i.test(url);

  return (
    <div className="wb">
      <div className="wb-bar">
        {native && (
          <>
            <button
              className="icon-btn"
              title={tx('back')}
              onClick={() => {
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
          disabled={!src}
          onClick={() => {
            if (pendingNavRef.current?.view === view) pendingNavRef.current = null;
            setN((x) => x + 1);
          }}
        >
          <Icon name="refresh" size={14} />
        </button>
        <div ref={addrWrapRef} className="bs-addr-wrap">
          <form
            className="wb-addr"
            onSubmit={(e) => {
              e.preventDefault();
              go();
            }}
          >
            {loading && <span className="spinner" />}
            <input
              ref={inputRef}
              value={input}
              onChange={(e) => setInput(e.target.value)}
              onFocus={(e) => e.target.select()}
              placeholder={isLocal ? tx('addressOrPortEG') : tx('addressOrPortRemote', { name: host?.config.name ?? tx('theHostFallback') })}
              aria-label={tx('address')}
              spellCheck={false}
            />
            <BrowserZoomControl
              zoom={zoom}
              disabled={!src || (native && !activeNativeLabel)}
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
        {res && 'via' in res && res.via && res.forwardOrigin && safeOrigin(native && shown ? shown : src) === res.forwardOrigin && (
          <span className="wb-via truncate" title={tx('forwarded', { via: res.via })}>
            <Icon name="forward" size={11} /> {tx('forwarded2')}
          </span>
        )}
        <button className="icon-btn" title={tx('copyAddress')} disabled={!external} onClick={() => writeClipboard(external).then(() => toast(tx('copied')))}>
          <Icon name="copy" size={14} />
        </button>
        {isMobileApp && (
          <button className="icon-btn" title={tx('openInAppBrowser')} disabled={!external} onClick={() => openUrl(external)}>
            <Icon name="maximize" size={14} />
          </button>
        )}
        <button className="icon-btn" title={tx('openInSystemBrowser')} disabled={!external} onClick={() => openUrlExternal(external)}>
          <Icon name="external" size={14} />
        </button>
        {aiOk && (
          <button
            className="icon-btn"
            title={ai('handToAi')}
            disabled={!url || !!file}
            onClick={() =>
              handToAiBrowser(hostId, sessionId!, url)
                .then(() => onOpenTab?.(AI_PREFIX + sessionId))
                .catch(errorToast)
            }
          >
            <Icon name="bot" size={14} />
          </button>
        )}
        {native && !file && activeNativeLabel && (
          <button
            type="button"
            className={`dm-toggle-pill ${designMode ? 'active' : ''}`}
            title={ai('designModeToggleHint')}
            aria-pressed={designMode}
            onClick={() => {
              const next = !designMode;
              setDesignMode(next);
              if (!next) setPicked(null);
              void nativeToggleInspect(activeNativeLabel, next).catch((e) => {
                setDesignMode(false);
                errorToast(e);
              });
            }}
          >
            <Icon name="target" size={13} />
            <span className="dm-toggle-label">{ai('pickElementShort')}</span>
          </button>
        )}
        {native && !file && (
          <>
            <button
              type="button"
              className="icon-btn hide-mobile bs-devtools-btn"
              title={tbs('openDevtoolsTooltip')}
              disabled={!activeNativeLabel}
              onClick={() => void openDevTools()}
            >
              <Icon name="code" size={14} />
            </button>
            <button
              type="button"
              className={`bs-drawer-btn ${cookieOpen ? 'active' : ''}`}
              aria-pressed={cookieOpen}
              title={tbs('cookiesDrawerButton')}
              onClick={() => setCookieOpen((v) => !v)}
            >
              <Icon name="cookie" size={14} />
              <span className="hide-mobile">{tbs('cookiesShort')}</span>
            </button>
            <BrowserDownloadsControl
              hostId={hostId}
              effectiveEngine="native"
              isLocalHost={isLocal}
              downloads={nativeDownloads}
              downloadsDir=""
              loading={false}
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
      </div>
      {!file && (
        <BrowserBookmarksBar
          bookmarks={bookmarks}
          visible={showBookmarksBar}
          activeUrl={activeUrl}
          activeTitle={pageTitle}
          hostId={hostId}
          onOpenUrl={openUrlFromBar}
          onOpenNewTab={(u) => onOpenTab?.(WEB_PREFIX + u)}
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
          {!url ? (
            <StartPage hostId={hostId} isLocal={isLocal} onOpen={(u) => onNavigate(WEB_PREFIX + u)} />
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
                // Remote pages have their own origin and may use cookies and localStorage; HTML files on the host get no same-origin rights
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
        {native && !file && cookieOpen && (
          <aside className="wb-cookie-drawer">
            <BrowserCookieDrawer
              hostId={hostId}
              effectiveEngine="native"
              isLocalHost={isLocal}
              activeUrl={activeUrl}
              activeNativeLabel={activeNativeLabel}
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
        onSent={() => {
          setDesignMode(false);
          if (activeNativeLabel) void nativeToggleInspect(activeNativeLabel, false).catch(() => {});
        }}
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

