import { useEffect, useRef, useState } from 'react';
import { canZoom, getFontPrefs, zoomFactor } from '../fontPrefs';
import {
  browserSessionIdFromPoolKey,
  createNativeWebPool,
  shouldCloseBrowserPoolKeyForSession,
  shouldCloseBrowserPoolKeyOnSync,
} from '../nativeWebPool';
import { createNativeWebStateTracker } from '../nativeWebState';
import { onHostEvicted, onHostSessionsSynced, onSessionEvicted, onSessionUpdated } from '../store';
import type { BrowserCookie } from '../types';

// Web tab as a native child webview of the main window (app/src-tauri/src/webtab.rs). A placeholder div keeps
// the space in the layout; every few frames its rectangle is sent to the backend.
//
// A native view paints above everything in the main webview, so whatever of the app's own lies on top of the
// placeholder (menu, toast, dropdown) would vanish under it. Instead, the parts of the view under those
// elements are cut out of its window region: the app's element shows through the hole and takes clicks, and
// the rest of the page stays live. Something covering most of the view (a modal with its backdrop) swaps the
// view for a screen shot of the page until it closes, like VS Code's integrated browser does.
//
// Webviews outlive the component: unmounting (switching tabs, closing the panel, switching sessions) hides and
// parks them in two isolated pools (`nativeWebPool.ts`):
// - resident pool (standalone Browser Sessions): no idle TTL, generous LRU safety cap (`RESIDENT_POOL = 16`),
//   explicitly closed on tab close / engine switch / session or container delete / host removal / renderer crash.
// - transient pool (FilePanel web tabs): bounded LRU cap (`FILE_PANEL_POOL = 5`) plus 10 min idle TTL.
// Parked views hint `SetMemoryUsageTargetLevel(LOW)` without suspending JS, restoring `NORMAL` on show.

/** Desktop app on Windows: the only platform with multiple webviews per window enabled (Cargo.toml) */
export const NATIVE_WEB = canZoom && /Windows/.test(navigator.userAgent);

export type WebEvent = {
  kind:
    | 'loading'
    | 'loaded'
    | 'title'
    | 'newWindow'
    | 'blocked'
    | 'error'
    | 'downloadStart'
    | 'downloadProgress'
    | 'downloadDone'
    | 'zoom';
  label?: string;
  url?: string;
  title?: string;
  downloadId?: string;
  path?: string;
  name?: string;
  size?: number;
  receivedBytes?: number;
  totalBytes?: number;
  ok?: boolean;
  canceled?: boolean;
  zoom?: number;
  navSeq?: number;
  navDone?: boolean;
};

const handlers = new Map<string, (e: WebEvent) => void>();
const relayoutListeners = new Set<() => void>();
const webState = createNativeWebStateTracker();
const labelDownloadKey = new Map<string, string>();
/** Retains downloadKey per active downloadId even if the originating webview label is closed or evicted before downloadDone arrives. */
const downloadIdRoute = new Map<string, string>();
const downloadListeners = new Set<(downloadKey: string, e: WebEvent) => void>();
let seq = 0;
type ParkedWebTab = { label: string; ready: Promise<unknown> };

/** Web tabs open in each panel/browser session (`registerWebTabs`): a webview whose tab is gone is closed, not parked */
const openTabs = new Map<string, Set<string>>();
const isOpen = (k: string) => [...openTabs.values()].some((s) => s.has(k));

function closeWebTabLabel(label: string) {
  labelDownloadKey.delete(label);
  webState.deleteLabel(label);
  void invoke('webtab_close', { label }).catch(() => {});
}

function closeParkedWebTab(parked: ParkedWebTab) {
  void parked.ready.catch(() => {}).then(() => closeWebTabLabel(parked.label));
}

const webPool = createNativeWebPool<ParkedWebTab>({
  onEvict: (parked) => closeParkedWebTab(parked),
});

export function onNativeDownloadEvent(fn: (downloadKey: string, e: WebEvent) => void): () => void {
  downloadListeners.add(fn);
  return () => {
    downloadListeners.delete(fn);
  };
}

/** Trigger an immediate next-frame cutout/region sync on all live Windows NativeWeb instances when an overlay opens, moves, or closes. */
export function notifyNativeWebOverlaysChanged(): void {
  for (const fn of relayoutListeners) fn();
}

/** Subscribe to overlay relayout notifications (used internally by NativeWeb instances and E2E tests). */
export function subscribeNativeWebOverlaysChanged(fn: () => void): () => void {
  relayoutListeners.add(fn);
  return () => {
    relayoutListeners.delete(fn);
  };
}

async function invoke<T = unknown>(cmd: string, args: Record<string, unknown> = {}) {
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke<T>(cmd, args);
}

if (NATIVE_WEB) {
  // Webviews of a previous page load (reload, HMR) are orphans now
  labelDownloadKey.clear();
  downloadIdRoute.clear();
  webState.clearAll();
  void invoke('webtab_reset').catch(() => {});
  void import('@tauri-apps/api/event').then(({ listen }) =>
    listen<WebEvent & { label: string }>('webtab', (e) => {
      let p = e.payload;
      if (p.kind === 'downloadStart' || p.kind === 'downloadProgress' || p.kind === 'downloadDone') {
        const dk = (p.downloadId ? downloadIdRoute.get(p.downloadId) : undefined) ?? labelDownloadKey.get(p.label);
        if (p.downloadId && dk) {
          if (p.kind === 'downloadDone') downloadIdRoute.delete(p.downloadId);
          else downloadIdRoute.set(p.downloadId, dk);
        }
        if (dk) {
          for (const fn of downloadListeners) fn(dk, p);
          return;
        }
      }
      if (p.kind === 'error' && typeof p.navSeq !== 'number') {
        const pending = webState.pendingNavSeq(p.label);
        if (pending > 0) p = { ...p, navSeq: pending, navDone: true };
      }
      const handler = handlers.get(p.label);
      if (p.kind === 'error' && !handler) {
        // Evict crashed parked webviews immediately across both resident and FilePanel pools
        webPool.evictByLabel(p.label);
        webState.recordEvent(p.label, p);
        return;
      }
      if (!webState.recordEvent(p.label, p)) return;
      handler?.(p);
    }),
  );
}

type Rect = { x: number; y: number; w: number; h: number; r?: number };
type Cover = { full: boolean; holes: Rect[] };

const clear = (c: string) => c === 'transparent' || /rgba\(.*,\s*0\)$/.test(c);
/** The element draws something of its own (background, shadow, border, backdrop blur) */
function painted(cs: CSSStyleDeclaration) {
  return !clear(cs.backgroundColor) || cs.boxShadow !== 'none' || (cs.backdropFilter && cs.backdropFilter !== 'none') || (cs.borderStyle !== 'none' && parseFloat(cs.borderWidth) > 0 && !clear(cs.borderColor));
}

const OVERLAY_SEL =
  '.modal-bg, .ctx-scrim, .ctx-menu, .palette-scrim, .palette, .pop, .wp-pop, .cref-pop, .toasts, .upgrade-bg, .tb-status-pop, .acc-drawer, .nav-picker, .nav-peek, .bs-drawer.mobile-sheet, .dm-card, .dm-tray, [role="dialog"], [role="menu"], [role="listbox"]';

function rectsOverlap(a: { left: number; right: number; top: number; bottom: number }, b: { left: number; right: number; top: number; bottom: number }): boolean {
  return a.right > b.left && a.left < b.right && a.bottom > b.top && a.top < b.bottom;
}

function pointInRect(b: { left: number; right: number; top: number; bottom: number }, x: number, y: number): boolean {
  return x >= b.left && x <= b.right && y >= b.top && y <= b.bottom;
}

function visibleOverlaysOver(el: HTMLElement, r: DOMRect): DOMRect[] {
  const els = document.querySelectorAll(OVERLAY_SEL);
  const hits: DOMRect[] = [];
  for (let i = 0; i < els.length; i++) {
    const o = els[i];
    if (o === el || o.contains(el) || el.contains(o)) continue;
    const cs = getComputedStyle(o);
    if (cs.display === 'none' || cs.visibility === 'hidden') continue;
    const b = o.getBoundingClientRect();
    if (b.width <= 0 || b.height <= 0) continue;
    if (rectsOverlap(b, r)) hits.push(b);
  }
  return hits;
}

/**
 * What of the app lies over the placeholder: elementFromPoint on a grid (plus the intersection center of
 * every visible overlay selector hit), and for each hit the outermost ancestor containing that hit point
 * that paints something (so a transparent click-catching scrim doesn't count, and a painted toolbar bar
 * sitting above the placeholder — even with subpixel DPI bleed — cannot swallow an overflowing dropdown).
 * Rects are relative to the placeholder, in CSS px.
 */
export function computeNativeWebCover(el: HTMLElement, r: DOMRect): Cover {
  const overlays = visibleOverlaysOver(el, r);
  if (overlays.length === 0) {
    let uncovered = true;
    for (const fx of [0.1, 0.5, 0.9]) {
      for (const fy of [0.1, 0.5, 0.9]) {
        const hit = document.elementFromPoint(r.left + r.width * fx, r.top + r.height * fy);
        if (hit && hit !== el && !el.contains(hit)) {
          uncovered = false;
          break;
        }
      }
      if (!uncovered) break;
    }
    if (uncovered) return { full: false, holes: [] };
  }
  const step = 28;
  const nx = Math.max(3, Math.min(40, Math.ceil(r.width / step)));
  const ny = Math.max(3, Math.min(40, Math.ceil(r.height / step)));
  const paintedCache = new Map<Element, boolean>();
  const rectCache = new Map<Element, DOMRect>();
  const roots = new Set<Element>();
  const isPainted = (n: Element): boolean => {
    let v = paintedCache.get(n);
    if (v === undefined) {
      v = painted(getComputedStyle(n));
      paintedCache.set(n, v);
    }
    return v;
  };
  const rectOf = (n: Element): DOMRect => {
    let b = rectCache.get(n);
    if (!b) {
      b = n.getBoundingClientRect();
      rectCache.set(n, b);
    }
    return b;
  };
  const recordHit = (px: number, py: number) => {
    const hit = document.elementFromPoint(px, py);
    if (!hit || hit === el || el.contains(hit)) return;
    let root: Element | null = null;
    let top: Element | null = null;
    for (let n: Element | null = hit; n && n !== document.body && !n.contains(el); n = n.parentElement) {
      top = n;
      if (isPainted(n) && pointInRect(rectOf(n), px, py)) {
        root = n;
      }
    }
    // Bare text or an image with no box of its own still shows; a lone transparent scrim doesn't
    if (!root && top !== hit) root = hit;
    if (root) roots.add(root);
  };
  for (const b of overlays) {
    const x1 = Math.max(r.left, b.left);
    const y1 = Math.max(r.top, b.top);
    const x2 = Math.min(r.right, b.right);
    const y2 = Math.min(r.bottom, b.bottom);
    if (x2 > x1 && y2 > y1) {
      recordHit((x1 + x2) / 2, (y1 + y2) / 2);
    }
  }
  for (let i = 0; i < nx; i++) {
    for (let j = 0; j < ny; j++) {
      recordHit(r.left + ((i + 0.5) * r.width) / nx, r.top + ((j + 0.5) * r.height) / ny);
    }
  }
  const holes: Rect[] = [];
  let area = 0;
  for (const n of roots) {
    const b = rectOf(n);
    const rad = Math.max(0, parseFloat(getComputedStyle(n).borderTopLeftRadius) || 0);
    const x1 = Math.max(r.left, b.left);
    const y1 = Math.max(r.top, b.top);
    const x2 = Math.min(r.right, b.right);
    const y2 = Math.min(r.bottom, b.bottom);
    if (x2 <= x1 || y2 <= y1) continue;
    holes.push({ x: x1 - r.left, y: y1 - r.top, w: x2 - x1, h: y2 - y1, ...(rad > 0 ? { r: rad } : {}) });
    area += (x2 - x1) * (y2 - y1);
  }
  return { full: area > 0.6 * r.width * r.height, holes };
}

export function NativeWeb({
  src,
  navSeq,
  poolKey,
  resident,
  profileId,
  downloadKey,
  reload,
  nav,
  onEvent,
  onLabelReady,
  onNavSettled,
  consumeInitialCookies,
  onInitialCookiesImported,
  onInitialCookiesError,
}: {
  src: string;
  /** Monotonic sequence incremented only by explicit user navigation (address bar / bookmark / new tab). */
  navSeq?: number;
  /** Tab key: a parked webview with this key is taken over instead of opening a new one */
  poolKey: string;
  /** Keep parked webview in the resident Browser Session pool (no idle TTL, isolated from FilePanel LRU). */
  resident?: boolean;
  /** Persistent container id (`AppData/web-profiles/<profileId>`) for WebView2 data_directory isolation */
  profileId?: string;
  /** Persistent session key for routing downloadStart/downloadDone events even while unmounted */
  downloadKey?: string;
  reload: number;
  nav: { n: number; action: 'back' | 'forward' };
  onEvent: (e: WebEvent) => void;
  onLabelReady?: (label: string) => void;
  onNavSettled?: (navSeq: number, ok: boolean) => void;
  consumeInitialCookies?: () => BrowserCookie[] | null;
  onInitialCookiesImported?: (res: { imported: number; skipped: number }) => void;
  onInitialCookiesError?: (error: unknown) => void;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const labelRef = useRef('');
  const ev = useRef(onEvent);
  ev.current = onEvent;
  const onReadyRef = useRef(onLabelReady);
  onReadyRef.current = onLabelReady;
  const onNavSettledRef = useRef(onNavSettled);
  onNavSettledRef.current = onNavSettled;
  const consumeInitialCookiesRef = useRef(consumeInitialCookies);
  consumeInitialCookiesRef.current = consumeInitialCookies;
  const onInitialCookiesRef = useRef(onInitialCookiesImported);
  onInitialCookiesRef.current = onInitialCookiesImported;
  const onInitialCookiesErrorRef = useRef(onInitialCookiesError);
  onInitialCookiesErrorRef.current = onInitialCookiesError;
  const keyRef = useRef(poolKey);
  keyRef.current = poolKey;
  const residentRef = useRef(!!resident);
  residentRef.current = !!resident;
  const mountedRef = useRef(false);
  const ready = useRef<Promise<unknown> | null>(null);
  const shownSrc = useRef(src);
  const lastPropSrc = useRef(src);
  const lastNavSeq = useRef(navSeq ?? 0);
  const lastReload = useRef(reload);
  const lastNav = useRef(nav.n);
  // Screen shot shown while the view is covered by a modal
  const [still, setStill] = useState('');

  useEffect(() => {
    mountedRef.current = true;
    const parked = webPool.take(poolKey);
    const reused = !!parked;
    let label: string;
    let prevReady: Promise<unknown> | null = null;
    if (parked) {
      label = parked.label;
      prevReady = parked.ready;
      shownSrc.current = webState.lastUrl(label) ?? src;
    } else {
      // A fresh label per webview (StrictMode mounts twice; the first one is parked by then and reused)
      label = `webtab-${++seq}-${Date.now().toString(36)}`;
      shownSrc.current = src;
    }
    labelRef.current = label;
    lastPropSrc.current = src;
    lastNavSeq.current = navSeq ?? 0;
    if (downloadKey) labelDownloadKey.set(label, downloadKey);
    let dead = false;
    let openFailed = false;
    let wasInFlightOnReuse = false;
    let raf = 0;
    let frame = 0;
    let last = '';
    let mode: 'live' | 'still' | 'hidden' = 'live';
    let clearStillTimer: ReturnType<typeof setTimeout> | null = null;
    const cancelClearStill = () => {
      if (clearStillTimer !== null) {
        clearTimeout(clearStillTimer);
        clearStillTimer = null;
      }
    };
    const capture = () => invoke<string>('webtab_capture', { label }).catch(() => '');
    handlers.set(label, (e) => {
      if (e.kind === 'error') {
        openFailed = true;
      }
      if ((e.kind === 'loading' || e.kind === 'loaded' || e.kind === 'title') && e.url && /^https?:/i.test(e.url)) {
        shownSrc.current = e.url;
      }
      if (
        typeof e.navSeq === 'number' &&
        e.navSeq > 0 &&
        (e.navDone || e.kind === 'loaded' || e.kind === 'blocked' || e.kind === 'error')
      ) {
        onNavSettledRef.current?.(e.navSeq, e.kind !== 'error');
      }
      ev.current(e);
    });
    // Bounds updates go one at a time, and only the newest pending one is sent
    let busy = false;
    let boundsChain: Promise<unknown> = Promise.resolve();
    let pending: { b: Rect; visible: boolean; holes: Rect[]; lowMemory?: boolean } | null = null;
    const flush = () => {
      if (busy || !pending || !ready.current) return;
      const p = pending;
      pending = null;
      busy = true;
      const run = ready.current
        .then(() =>
          invoke('webtab_bounds', {
            label,
            bounds: p.b,
            visible: p.visible,
            holes: p.holes,
            ...(p.lowMemory !== undefined ? { lowMemory: p.lowMemory } : {}),
          }),
        )
        .catch(() => {});
      boundsChain = run;
      void run.finally(() => {
        busy = false;
        if (!dead) flush();
      });
    };
    const zoom = () => (canZoom ? zoomFactor(getFontPrefs().zoom) : 1);
    const rect = () => {
      const el = ref.current;
      if (!el) return null;
      const r = el.getBoundingClientRect();
      const z = zoom();
      return { r, z, b: { x: r.left * z, y: r.top * z, w: r.width * z, h: r.height * z } };
    };
    const first = rect();
    const initialCookies = consumeInitialCookiesRef.current?.() ?? null;
    const hasInitialCookies = !!(initialCookies && initialCookies.length > 0);
    const importInitialCookiesOnReuse = (targetLabel: string) =>
      hasInitialCookies
        ? nativeCookiesImport(targetLabel, initialCookies!).then(
            (res) => {
              onInitialCookiesRef.current?.({ imported: res?.imported ?? 0, skipped: res?.skipped ?? 0 });
            },
            (err) => {
              onInitialCookiesErrorRef.current?.(err);
            },
          )
        : Promise.resolve();
    if (!reused) {
      webState.beginNav(label, src, navSeq);
      webState.markLoading(label, true);
      ev.current({ kind: 'loading' });
      const openLabel = label;
      ready.current = invoke<{ imported?: number; skipped?: number }>('webtab_open', {
        label: openLabel,
        url: src,
        bounds: first?.b ?? { x: 0, y: 0, w: 1, h: 1 },
        ...(profileId ? { profileId } : {}),
        ...(typeof navSeq === 'number' && navSeq > 0 ? { navSeq } : {}),
        ...(hasInitialCookies ? { cookies: initialCookies } : {}),
      }).then(
        (res) => {
          webState.finishNav(openLabel, src, navSeq, true);
          if (hasInitialCookies) {
            onInitialCookiesRef.current?.({
              imported: res?.imported ?? 0,
              skipped: res?.skipped ?? 0,
            });
          }
        },
        (e) => {
          openFailed = true;
          webState.finishNav(openLabel, src, navSeq, false);
          webState.markLoading(openLabel, false);
          webPool.evictByLabel(openLabel);
          if (!dead) {
            if (typeof navSeq === 'number' && navSeq > 0) {
              onNavSettledRef.current?.(navSeq, false);
            }
            ev.current({ kind: 'error', title: String(e?.message ?? e) });
          }
          throw e;
        },
      );
      ready.current.catch(() => {});
    } else if (webState.shouldNavigateOnReuse(label, src, navSeq)) {
      shownSrc.current = src;
      webState.beginNav(label, src, navSeq);
      webState.markLoading(label, true);
      ev.current({ kind: 'loading' });
      const lastZoom = webState.lastZoom(label);
      if (lastZoom !== undefined) {
        ev.current({ kind: 'zoom', zoom: lastZoom });
      }
      const navLabel = label;
      ready.current = prevReady!.then(
        () =>
          importInitialCookiesOnReuse(navLabel)
            .then(() =>
              invoke('webtab_nav', {
                label: navLabel,
                action: 'go',
                url: src,
                ...(typeof navSeq === 'number' && navSeq > 0 ? { navSeq } : {}),
              }),
            )
            .then(
              () => {
                webState.finishNav(navLabel, src, navSeq, true);
              },
              () => {
                webState.finishNav(navLabel, src, navSeq, false);
                webState.markLoading(navLabel, false);
                if (!dead) {
                  if (typeof navSeq === 'number' && navSeq > 0) {
                    onNavSettledRef.current?.(navSeq, false);
                  }
                  ev.current({ kind: 'loaded' });
                }
              },
            ),
        (e) => {
          openFailed = true;
          webState.finishNav(navLabel, src, navSeq, false);
          webState.markLoading(navLabel, false);
          if (!dead) {
            if (typeof navSeq === 'number' && navSeq > 0) {
              onNavSettledRef.current?.(navSeq, false);
            }
            ev.current({ kind: 'error', title: String(e?.message ?? e) });
          }
          throw e;
        },
      );
      ready.current.catch(() => {});
    } else if (hasInitialCookies) {
      const reuseLabel = label;
      const lastZoom = webState.lastZoom(reuseLabel);
      webState.clearPendingNav(reuseLabel);
      if (typeof navSeq === 'number' && navSeq > 0) {
        onNavSettledRef.current?.(navSeq, true);
      }
      webState.markLoading(reuseLabel, true);
      ev.current({ kind: 'loading' });
      if (lastZoom !== undefined) {
        ev.current({ kind: 'zoom', zoom: lastZoom });
      }
      ready.current = prevReady!.then(
        () =>
          importInitialCookiesOnReuse(reuseLabel)
            .then(() =>
              invoke('webtab_nav', {
                label: reuseLabel,
                action: 'reload',
                ...(src ? { url: src } : {}),
              }),
            )
            .catch(() => {
              webState.markLoading(reuseLabel, false);
              if (!dead) {
                ev.current({ kind: 'loaded' });
              }
            }),
        (e) => {
          openFailed = true;
          webState.markLoading(reuseLabel, false);
          if (!dead) {
            ev.current({ kind: 'error', title: String(e?.message ?? e) });
          }
          throw e;
        },
      );
      ready.current.catch(() => {});
    } else {
      wasInFlightOnReuse = webState.isLoading(label);
      const pendingSeq = webState.pendingNavSeq(label);
      const settledSeq = webState.lastSettledNavSeq(label);
      const committed = webState.isPendingNavCommitted(label);
      const lastUrl = pendingSeq > 0 && !committed ? undefined : webState.lastUrl(label);
      const lastTitle = pendingSeq > 0 && !committed ? undefined : webState.lastTitle(label);
      const lastZoom = webState.lastZoom(label);
      if (pendingSeq === 0 && typeof navSeq === 'number' && navSeq > 0 && settledSeq >= navSeq) {
        onNavSettledRef.current?.(navSeq, true);
      }
      ev.current({
        kind: pendingSeq > 0 || wasInFlightOnReuse ? 'loading' : 'loaded',
        ...(lastUrl ? { url: lastUrl } : {}),
        ...(lastTitle !== undefined ? { title: lastTitle } : {}),
        ...(pendingSeq > 0 ? { navSeq: pendingSeq } : settledSeq > 0 ? { navSeq: settledSeq, navDone: true } : {}),
      });
      if (lastZoom !== undefined) {
        ev.current({ kind: 'zoom', zoom: lastZoom });
      }
      const reuseLabel = label;
      ready.current = prevReady!.catch((e) => {
        openFailed = true;
        webState.markLoading(reuseLabel, false);
        if (!dead) {
          if (typeof navSeq === 'number' && navSeq > 0) {
            onNavSettledRef.current?.(navSeq, false);
          }
          ev.current({ kind: 'error', title: String(e?.message ?? e) });
        }
        throw e;
      });
      ready.current.catch(() => {});
    }
    const readyLabel = label;
    void ready.current
      ?.then(() => {
        if (dead) return;
        onReadyRef.current?.(readyLabel);
        if (typeof navSeq === 'number' && navSeq > 0) {
          if (webState.lastSettledNavSeq(readyLabel) >= navSeq) {
            onNavSettledRef.current?.(navSeq, true);
          } else if (webState.lastConsumedNavSeq(readyLabel) < navSeq && webState.pendingNavSeq(readyLabel) === 0) {
            onNavSettledRef.current?.(navSeq, false);
          }
        }
        if (wasInFlightOnReuse && !webState.isLoading(readyLabel) && webState.pendingNavSeq(readyLabel) === 0) {
          const settledSeq = webState.lastSettledNavSeq(readyLabel);
          const lastUrl = webState.lastUrl(readyLabel);
          const lastTitle = webState.lastTitle(readyLabel);
          ev.current({
            kind: 'loaded',
            ...(lastUrl ? { url: lastUrl } : {}),
            ...(lastTitle !== undefined ? { title: lastTitle } : {}),
            ...(settledSeq > 0 ? { navSeq: settledSeq, navDone: true } : {}),
          });
        }
      })
      .catch(() => {});
    const stopLoop = () => {
      if (raf) {
        cancelAnimationFrame(raf);
        raf = 0;
      }
    };
    const syncLayout = (): boolean => {
      if (dead) return false;
      const m = rect();
      if (!m) return false;
      const { r, z, b } = m;
      const on = r.width > 2 && r.height > 2 && !document.hidden;
      const cover = on ? computeNativeWebCover(ref.current!, r) : { full: false, holes: [] };
      const next = !on ? 'hidden' : cover.full ? 'still' : 'live';
      const holes =
        next === 'live'
          ? cover.holes.map((h) => ({
              x: h.x * z,
              y: h.y * z,
              w: h.w * z,
              h: h.h * z,
              ...(h.r ? { r: h.r * z } : {}),
            }))
          : [];
      const lowMemory = next === 'hidden' && document.hidden;
      const key = `${next}|${lowMemory ? 1 : 0}|${b.x},${b.y},${b.w},${b.h}|${holes.map((h) => `${h.x},${h.y},${h.w},${h.h},${h.r ?? 0}`).join(';')}`;
      if (key !== last) {
        last = key;
        // What the native view does now: 1 live, h live with holes, 0 hidden or replaced by the screen shot (for tests)
        ref.current?.setAttribute('data-shown', next === 'live' ? (holes.length ? 'h' : '1') : '0');
        if (next === 'still' && mode !== 'still') {
          // Capture on demand right before hiding the live view (avoids continuous background screenshot polling)
          cancelClearStill();
          void ready.current
            ?.then(capture)
            .then((u) => {
              if (!dead && mode === 'still' && u) setStill(u);
            })
            .finally(() => {
              if (dead || mode !== 'still') return;
              pending = { b, visible: false, holes: [], lowMemory: false };
              flush();
            });
        } else {
          if (next === 'live' && mode === 'still') {
            cancelClearStill();
            clearStillTimer = setTimeout(() => {
              clearStillTimer = null;
              if (!dead && mode === 'live') setStill('');
            }, 120);
          }
          if (next === 'hidden') {
            cancelClearStill();
            setStill('');
          }
          pending = { b, visible: next === 'live', holes, lowMemory };
          flush();
        }
        mode = next;
      }
      return on;
    };
    const tick = () => {
      raf = 0;
      if (dead) return;
      if (frame++ % 6 !== 0) {
        raf = requestAnimationFrame(tick);
        return;
      }
      if (syncLayout()) {
        raf = requestAnimationFrame(tick);
      }
    };
    const wakeLoop = () => {
      if (dead) return;
      frame = 0;
      if (document.hidden) {
        stopLoop();
        syncLayout();
        return;
      }
      if (!raf) raf = requestAnimationFrame(tick);
    };
    const onVisibility = () => wakeLoop();
    relayoutListeners.add(wakeLoop);
    document.addEventListener('visibilitychange', onVisibility);
    window.addEventListener('resize', wakeLoop);
    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined' && ref.current) {
      ro = new ResizeObserver(() => wakeLoop());
      ro.observe(ref.current);
    }
    wakeLoop();
    return () => {
      dead = true;
      mountedRef.current = false;
      relayoutListeners.delete(wakeLoop);
      cancelClearStill();
      stopLoop();
      document.removeEventListener('visibilitychange', onVisibility);
      window.removeEventListener('resize', wakeLoop);
      ro?.disconnect();
      handlers.delete(label!);
      onReadyRef.current?.('');
      // Park it hidden, right away so a panel effect closing the tab in the same commit finds it;
      // resident Browser Session views stay in the resident pool (no TTL), while FilePanel views use the bounded transient pool
      const k = keyRef.current;
      const baseReady = ready.current ?? Promise.resolve();
      // Serialize teardown/park hide strictly after open/nav and any in-flight bounds update
      const settledBounds = baseReady.catch(() => {}).then(() => boundsChain.catch(() => {}));
      if (openFailed || !isOpen(k)) {
        closeParkedWebTab({ label: label!, ready: settledBounds });
        return;
      }
      const parkHide = settledBounds.then(() => {
        if (handlers.has(label!)) return;
        return invoke('webtab_bounds', {
          label,
          bounds: first?.b ?? { x: 0, y: 0, w: 1, h: 1 },
          visible: false,
          holes: [],
          lowMemory: true,
        }).catch(() => {});
      });
      // Preserve open/nav error propagation while forcing any immediate remount to wait for parkHide before showing
      const parkedReady = baseReady.then(
        () => parkHide,
        (err) => parkHide.then(() => Promise.reject(err)),
      );
      parkedReady.catch(() => {});
      webPool.park(k, { label: label!, ready: parkedReady }, residentRef.current);
    };
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  // A new address or explicit user navigation from the address bar
  useEffect(() => {
    const label = labelRef.current;
    if (!label) return;
    const explicitPending = typeof navSeq === 'number' && navSeq > webState.effectiveNavSeq(label);
    if (!explicitPending && src === lastPropSrc.current && (navSeq ?? 0) === lastNavSeq.current) return;
    lastPropSrc.current = src;
    lastNavSeq.current = navSeq ?? lastNavSeq.current;
    if (!explicitPending && src === shownSrc.current) {
      webState.setRequestedSrc(label, src);
      return;
    }
    webState.beginNav(label, src, navSeq);
    shownSrc.current = src;
    webState.markLoading(label, true);
    ev.current({ kind: 'loading' });
    const prev = ready.current ?? Promise.resolve();
    const next = prev.then(
      () =>
        invoke('webtab_nav', {
          label,
          action: 'go',
          url: src,
          ...(typeof navSeq === 'number' && navSeq > 0 ? { navSeq } : {}),
        }).then(
          () => {
            webState.finishNav(label, src, navSeq, true);
          },
          () => {
            webState.finishNav(label, src, navSeq, false);
            webState.markLoading(label, false);
            if (mountedRef.current && labelRef.current === label) {
              if (typeof navSeq === 'number' && navSeq > 0) {
                onNavSettledRef.current?.(navSeq, false);
              }
              ev.current({ kind: 'loaded' });
            }
          },
        ),
      (e) => {
        webState.finishNav(label, src, navSeq, false);
        if (mountedRef.current && labelRef.current === label && typeof navSeq === 'number' && navSeq > 0) {
          onNavSettledRef.current?.(navSeq, false);
        }
        throw e;
      },
    );
    next.catch(() => {});
    ready.current = next;
  }, [src, navSeq]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (reload === lastReload.current) return;
    lastReload.current = reload;
    const label = labelRef.current;
    if (!label) return;
    const fallbackUrl = shownSrc.current || src;
    webState.clearPendingNav(label);
    webState.markLoading(label, true);
    ev.current({ kind: 'loading' });
    void ready.current
      ?.then(() =>
        invoke('webtab_nav', {
          label,
          action: 'reload',
          ...(fallbackUrl ? { url: fallbackUrl } : {}),
        }),
      )
      .catch(() => {
        webState.markLoading(label, false);
        if (mountedRef.current && labelRef.current === label) {
          ev.current({ kind: 'loaded' });
        }
      });
  }, [reload]); // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (nav.n === lastNav.current) return;
    lastNav.current = nav.n;
    const label = labelRef.current;
    if (label) webState.clearPendingNav(label);
    void ready.current?.then(() => invoke('webtab_nav', { label, action: nav.action })).catch(() => {});
  }, [nav]); // eslint-disable-line react-hooks/exhaustive-deps

  return <div ref={ref} className="wb-native">{still && <img className="wb-still" src={still} alt="" draggable={false} />}</div>;
}

/** A panel's open web tabs; parked webviews of tabs it closed go across both pools. `null`: the panel is gone */
export function registerWebTabs(panel: string, keys: string[] | null) {
  const before = openTabs.get(panel);
  if (keys) openTabs.set(panel, new Set(keys));
  else openTabs.delete(panel);
  if (!keys) return;
  if (before) {
    webPool.closeClosedTabs(before, isOpen);
  }
}

export function closeWebTabsMatching(predicate: (poolKey: string) => boolean) {
  webPool.closeMatching(predicate);
  for (const [, set] of openTabs) {
    for (const k of [...set]) {
      if (predicate(k)) set.delete(k);
    }
  }
}

// Module-level lifecycle subscriptions: parked resident Browser Session WebView2 instances remain
// alive after BrowserSessionView unmounts, so cleanup must not depend on component mount lifetime.
onSessionEvicted((hostId, sid) => {
  closeWebTabsMatching((k) => browserSessionIdFromPoolKey(k, hostId) === sid);
});
onHostEvicted((hostId) => {
  closeWebTabsMatching((k) => k.startsWith(`bs:${hostId}:`) || k.startsWith(`${hostId}|`));
});
onSessionUpdated((hostId, info) => {
  if (info.tool !== 'browser') return;
  closeWebTabsMatching((k) => shouldCloseBrowserPoolKeyForSession(k, hostId, info));
});
onHostSessionsSynced((hostId, sessions) => {
  const byId = new Map(sessions.map((s) => [s.id, s]));
  closeWebTabsMatching((k) => shouldCloseBrowserPoolKeyOnSync(k, hostId, byId));
});

export function nativeCookiesList(label: string, all = true, url?: string): Promise<BrowserCookie[]> {
  return invoke<BrowserCookie[]>('webtab_cookies_list', { label, all, ...(url ? { url } : {}) });
}

export function nativeCookiesSet(label: string, cookie: BrowserCookie, url?: string): Promise<void> {
  return invoke<void>('webtab_cookies_set', { label, cookie, ...(url ? { url } : {}) });
}

export function nativeCookiesImport(label: string, cookies: BrowserCookie[]): Promise<{ imported: number; skipped: number }> {
  return invoke<{ imported: number; skipped: number }>('webtab_cookies_import', { label, cookies });
}

export interface NativeProfileCookiesState {
  mtimeMs: number;
  hasLiveWebview: boolean;
}

export function nativeProfileCookiesState(profileId: string): Promise<NativeProfileCookiesState> {
  return invoke<NativeProfileCookiesState>('webtab_profile_cookies_state', { profileId });
}

export function nativeProfileCookiesList(profileId: string): Promise<BrowserCookie[]> {
  return invoke<BrowserCookie[]>('webtab_profile_cookies_list', { profileId });
}

export function nativeProfileCookiesImport(
  profileId: string,
  cookies: BrowserCookie[],
): Promise<{ imported: number; skipped: number }> {
  return invoke<{ imported: number; skipped: number }>('webtab_profile_cookies_import', { profileId, cookies });
}

export function nativeCookiesDelete(label: string, name: string, domain: string, path = '/'): Promise<void> {
  return invoke<void>('webtab_cookies_delete', { label, name, domain, path });
}

function hashHostId(hostId: string): string {
  let h1 = 0x811c9dc5;
  let h2 = 0x9e3779b1;
  for (let i = 0; i < hostId.length; i++) {
    const c = hostId.charCodeAt(i);
    h1 = Math.imul(h1 ^ c, 0x01000193) >>> 0;
    h2 = Math.imul(h2 ^ (c + i), 0x85ebca6b) >>> 0;
  }
  return h1.toString(16).padStart(8, '0') + h2.toString(16).padStart(8, '0');
}

export function nativeProfileStorageId(hostId: string, isLocalHost: boolean, profileId: string): string {
  if (isLocalHost) return profileId;
  return `r_${hashHostId(hostId)}_${profileId}`;
}

export function nativeClearData(label: string, scope: 'cookies' | 'cache' | 'all'): Promise<void> {
  return invoke<void>('webtab_clear_data', { label, scope });
}

export function nativeClearProfileData(profileId: string, scope: 'cookies' | 'cache' | 'all'): Promise<void> {
  return invoke<void>('webtab_clear_profile_data', { profileId, scope });
}

export function nativeProfileSize(profileId: string): Promise<number> {
  return invoke<number>('webtab_profile_size', { profileId });
}

export function nativeProfileClone(srcId: string, dstId: string): Promise<void> {
  return invoke<void>('webtab_profile_clone', { srcId, dstId });
}

export function nativeProfileDelete(profileId: string): Promise<void> {
  return invoke<void>('webtab_profile_delete', { profileId });
}

export function nativeOpenDevTools(label: string): Promise<void> {
  return invoke<void>('webtab_open_devtools', { label });
}

export function nativeSetZoom(label: string, zoom: number): Promise<void> {
  webState.setZoom(label, zoom);
  return invoke<void>('webtab_set_zoom', { label, zoom });
}

export function nativeDownloadsDir(): Promise<string> {
  return invoke<string>('webtab_downloads_dir');
}

export function nativeOpenPath(path: string, reveal: boolean): Promise<void> {
  return invoke<void>('webtab_open_path', { path, reveal });
}

export function nativeCancelDownload(label: string, downloadId: string): Promise<void> {
  return invoke<void>('webtab_cancel_download', { label, downloadId });
}

export function nativeToggleInspect(label: string, enabled: boolean): Promise<boolean> {
  return invoke<boolean>('webtab_toggle_inspect', { label, enabled });
}

/**
 * Best-effort cropped element thumbnail for Windows WebView2 Design Mode using `webtab_capture` + offscreen canvas.
 */
export async function nativeCaptureElement(
  label: string,
  rect?: { x: number; y: number; width: number; height: number; viewportWidth?: number; viewportHeight?: number },
): Promise<string | null> {
  if (!label || !rect || rect.width <= 0 || rect.height <= 0) return null;
  try {
    const dataUrl = await invoke<string>('webtab_capture', { label });
    if (!dataUrl || !dataUrl.startsWith('data:image/')) return null;
    const img = new Image();
    await new Promise<void>((resolve, reject) => {
      img.onload = () => resolve();
      img.onerror = () => reject(new Error('load failed'));
      img.src = dataUrl;
    });
    const vw = rect.viewportWidth && rect.viewportWidth > 0 ? rect.viewportWidth : img.naturalWidth;
    const vh = rect.viewportHeight && rect.viewportHeight > 0 ? rect.viewportHeight : img.naturalHeight;
    const sxScale = img.naturalWidth / Math.max(1, vw);
    const syScale = img.naturalHeight / Math.max(1, vh);
    const pad = 12;
    const sx = Math.max(0, Math.floor((rect.x - pad) * sxScale));
    const sy = Math.max(0, Math.floor((rect.y - pad) * syScale));
    const sw = Math.min(img.naturalWidth - sx, Math.max(8, Math.ceil((rect.width + pad * 2) * sxScale)));
    const sh = Math.min(img.naturalHeight - sy, Math.max(8, Math.ceil((rect.height + pad * 2) * syScale)));
    const canvas = document.createElement('canvas');
    canvas.width = sw;
    canvas.height = sh;
    const ctx = canvas.getContext('2d');
    if (!ctx) return null;
    ctx.drawImage(img, sx, sy, sw, sh, 0, 0, sw, sh);
    return canvas.toDataURL('image/png');
  } catch {
    return null;
  }
}
