import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import { rpc } from '../transport';
import type { BrowserBookmark, BrowserDownload } from '../types';
import { lsGet, lsSet } from '../util';
import {
  BROWSER_BOOKMARKS_UPDATED,
  findMatchingBookmark,
  notifyBrowserBookmarksUpdated,
  type BookmarkPopoverState,
} from './BrowserBookmarksBar';
import { BrowserDownloadsPopover } from './BrowserDownloadsPopover';
import { Icon } from './Icon';

const t = getT('browserSession');
export const BROWSER_BOOKMARKS_BAR_TOGGLED = 'yi-browser-bookmarks-bar-toggled';
const CHROME_DOWNLOADS_AUTO_MS = 4500;

export function useBrowserBookmarks(
  hostId: string,
  connected: boolean,
  activeUrl: string,
  activeTitle: string,
) {
  const [showBookmarksBar, setShowBookmarksBarState] = useState(() => lsGet<boolean>('bs-show-bookmarks', true));
  const [bookmarks, setBookmarks] = useState<BrowserBookmark[]>([]);
  const [bmPopState, setBmPopState] = useState<BookmarkPopoverState | null>(null);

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
    const onBarToggled = (e: Event) => {
      const visible = (e as CustomEvent<{ visible?: boolean }>).detail?.visible;
      if (typeof visible === 'boolean') setShowBookmarksBarState(visible);
    };
    window.addEventListener(BROWSER_BOOKMARKS_UPDATED, onBookmarksUpdated);
    window.addEventListener(BROWSER_BOOKMARKS_BAR_TOGGLED, onBarToggled);
    return () => {
      window.removeEventListener(BROWSER_BOOKMARKS_UPDATED, onBookmarksUpdated);
      window.removeEventListener(BROWSER_BOOKMARKS_BAR_TOGGLED, onBarToggled);
    };
  }, [hostId, loadBookmarks]);

  const setShowBookmarksBar = useCallback((next: boolean) => {
    setShowBookmarksBarState(next);
    lsSet('bs-show-bookmarks', next);
    window.dispatchEvent(new CustomEvent(BROWSER_BOOKMARKS_BAR_TOGGLED, { detail: { visible: next } }));
  }, []);

  const matchedBookmark = useMemo(() => findMatchingBookmark(bookmarks, activeUrl), [bookmarks, activeUrl]);

  const handleStarClick = useCallback(async () => {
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
      const fallbackTitle = activeTitle.trim() || new URL(cleanUrl).hostname || cleanUrl;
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
  }, [activeUrl, activeTitle, hostId, matchedBookmark]);

  return {
    showBookmarksBar,
    setShowBookmarksBar,
    bookmarks,
    setBookmarks,
    bmPopState,
    setBmPopState,
    matchedBookmark,
    loadBookmarks,
    handleStarClick,
  };
}

export function useDownloadsAutoPop(setOpen: (next: boolean) => void, open = false) {
  const timerRef = useRef<number | null>(null);
  const openRef = useRef(open);
  openRef.current = open;

  const cancelAutoPop = useCallback(() => {
    if (timerRef.current !== null) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
  }, []);

  const triggerAutoPop = useCallback(() => {
    // Keep manually opened or user-inspected popovers pinned open instead of starting a dismiss timer.
    if (openRef.current && timerRef.current === null) return;
    cancelAutoPop();
    setOpen(true);
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      setOpen(false);
    }, CHROME_DOWNLOADS_AUTO_MS);
  }, [cancelAutoPop, setOpen]);

  useEffect(() => {
    if (!open) cancelAutoPop();
  }, [open, cancelAutoPop]);

  useEffect(() => () => cancelAutoPop(), [cancelAutoPop]);

  return { triggerAutoPop, cancelAutoPop };
}

export function BrowserDownloadsControl({
  hostId,
  effectiveEngine,
  isLocalHost,
  downloads,
  downloadsDir,
  loading,
  unreadCount,
  open,
  onOpenChange,
  onInteract,
  onCancel,
  onDelete,
  onClear,
}: {
  hostId: string;
  effectiveEngine: 'native' | 'cdp';
  isLocalHost: boolean;
  downloads: BrowserDownload[];
  downloadsDir: string;
  loading: boolean;
  unreadCount: number;
  open: boolean;
  onOpenChange: (next: boolean) => void;
  onInteract?: () => void;
  onCancel?: (item: BrowserDownload) => Promise<void>;
  onDelete: (item: BrowserDownload) => Promise<void>;
  onClear: () => Promise<void>;
}) {
  useLang();
  const wrapRef = useRef<HTMLDivElement>(null);

  const activeDownloads = useMemo(
    () => downloads.filter((d) => d.state === 'inProgress'),
    [downloads],
  );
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

  return (
    <div ref={wrapRef} className="bs-dl-wrap">
      <button
        type="button"
        className={`icon-btn bs-dl-btn ${open ? 'active' : ''} ${activeDownloadsCount > 0 ? 'downloading' : ''}`}
        aria-expanded={open}
        aria-label={t('downloadsDrawerButton')}
        title={t('downloadsDrawerButton')}
        onClick={() => {
          onInteract?.();
          onOpenChange(!open);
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
        {activeDownloadsCount === 0 && unreadCount > 0 && <span className="bs-dl-dot" />}
      </button>
      <BrowserDownloadsPopover
        open={open}
        anchorRef={wrapRef}
        hostId={hostId}
        effectiveEngine={effectiveEngine}
        isLocalHost={isLocalHost}
        downloads={downloads}
        downloadsDir={downloadsDir}
        loading={loading}
        onClose={() => {
          onInteract?.();
          onOpenChange(false);
        }}
        onInteract={onInteract}
        onCancel={onCancel}
        onDelete={onDelete}
        onClear={onClear}
      />
    </div>
  );
}
