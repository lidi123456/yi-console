import '@fontsource-variable/inter';
import { useCallback, useEffect, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { setLangPref, useLang } from '../src/i18n';
import '../src/styles.css';
import type { BrowserBookmark, BrowserDownload } from '../src/types';
import {
  BookmarkStarPopover,
  BrowserBookmarksBar,
  type BookmarkPopoverState,
} from '../src/components/BrowserBookmarksBar';
import { BrowserDownloadsControl, useDownloadsAutoPop } from '../src/components/BrowserChrome';
import { BrowserZoomControl } from '../src/components/BrowserZoomControl';
import { Icon } from '../src/components/Icon';
import { computeNativeWebCover, subscribeNativeWebOverlaysChanged } from '../src/components/NativeWeb';

declare global {
  interface Window {
    __BP_TEST__?: {
      setTheme: (theme: 'light' | 'dark') => void;
      setLang: (lang: 'zh' | 'en') => void;
      setDownloads: (list: BrowserDownload[]) => void;
      setDrawerOpen: (open: boolean, width?: number) => void;
      setBookmarksVisible: (visible: boolean) => void;
      triggerDownloadStart: (item: BrowserDownload) => void;
      updateDownloadProgress: (id: string, receivedBytes: number, totalBytes: number) => void;
      completeDownload: (id: string, size: number) => void;
      getCanceledIds: () => string[];
      getZoom: () => number;
      getRelayoutCount: () => number;
      resetRelayoutCount: () => void;
      computeStageCover: () => ReturnType<typeof computeNativeWebCover>;
    };
  }
}

const INITIAL_BOOKMARKS: BrowserBookmark[] = [
  { id: 'b0', kind: 'bookmark', title: 'Google Cloud Console', url: 'https://console.cloud.google.com', position: 0, createdAt: 1 },
  { id: 'b1', kind: 'bookmark', title: 'Anthropic Docs', url: 'https://docs.anthropic.com', position: 1, createdAt: 2 },
  { id: 'f1', kind: 'folder', title: '常用工具', position: 2, createdAt: 3 },
  {
    id: 'b2',
    kind: 'bookmark',
    title: 'Gemini',
    url: 'https://gemini.google.com/app/73839e6af00b5e0a',
    parentId: 'f1',
    position: 0,
    createdAt: 4,
  },
  {
    id: 'b3',
    kind: 'bookmark',
    title: 'GitHub',
    url: 'https://github.com',
    position: 3,
    createdAt: 5,
  },
];

function Fixture() {
  useLang();
  const [downloads, setDownloads] = useState<BrowserDownload[]>([
    {
      id: 'ndl-1',
      name: 'dot-jump-game-v2.zip',
      url: 'https://gemini.google.com/export/dot-jump-game-v2.zip',
      state: 'inProgress',
      path: 'C:\\Users\\demo\\Downloads\\dot-jump-game-v2.zip',
      receivedBytes: 18_400_000,
      totalBytes: 50_000_000,
      updatedAt: Date.now(),
    },
    {
      id: 'ndl-2',
      name: 'stream-export.bin',
      url: 'https://gemini.google.com/export/stream-export.bin',
      state: 'inProgress',
      path: 'C:\\Users\\demo\\Downloads\\stream-export.bin',
      receivedBytes: 2_450_000,
      totalBytes: 0,
      updatedAt: Date.now() - 1000,
    },
    {
      id: 'ndl-3',
      name: 'design-spec.pdf',
      url: 'https://gemini.google.com/export/design-spec.pdf',
      state: 'completed',
      path: 'C:\\Users\\demo\\Downloads\\design-spec.pdf',
      receivedBytes: 1_248_576,
      totalBytes: 1_248_576,
      updatedAt: Date.now() - 5000,
    },
  ]);
  const [dlOpen, setDlOpen] = useState(false);
  const [unread, setUnread] = useState(0);
  const [zoom, setZoom] = useState(1);
  const [bmPop, setBmPop] = useState<BookmarkPopoverState | null>(null);
  const [bookmarks, setBookmarks] = useState<BrowserBookmark[]>(INITIAL_BOOKMARKS);
  const [bmVisible, setBmVisible] = useState(true);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [drawerWidth, setDrawerWidth] = useState(360);
  const canceledRef = useRef<string[]>([]);
  const relayoutCountRef = useRef(0);
  const addrWrapRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);

  useEffect(() => subscribeNativeWebOverlaysChanged(() => {
    relayoutCountRef.current += 1;
  }), []);

  const handleDlOpenChange = useCallback((next: boolean) => {
    if (next) {
      setBmPop(null);
      setUnread(0);
    }
    setDlOpen(next);
  }, []);
  const { triggerAutoPop, cancelAutoPop } = useDownloadsAutoPop(handleDlOpenChange, dlOpen);

  useEffect(() => {
    window.__BP_TEST__ = {
      setTheme: (theme) => {
        document.documentElement.setAttribute('data-theme', theme);
      },
      setLang: (lang) => setLangPref(lang),
      setDownloads: (list) => setDownloads(list),
      setDrawerOpen: (open, width) => {
        if (typeof width === 'number') setDrawerWidth(width);
        setDrawerOpen(open);
      },
      setBookmarksVisible: (visible) => setBmVisible(visible),
      triggerDownloadStart: (item) => {
        setDownloads((prev) => [item, ...prev.filter((x) => x.id !== item.id)]);
        triggerAutoPop();
      },
      updateDownloadProgress: (id, receivedBytes, totalBytes) => {
        setDownloads((prev) =>
          prev.map((x) => (x.id === id ? { ...x, receivedBytes, totalBytes, updatedAt: Date.now() } : x)),
        );
      },
      completeDownload: (id, size) => {
        setDownloads((prev) =>
          prev.map((x) =>
            x.id === id
              ? { ...x, state: 'completed', receivedBytes: size, totalBytes: size, updatedAt: Date.now() }
              : x,
          ),
        );
        triggerAutoPop();
      },
      getCanceledIds: () => [...canceledRef.current],
      getZoom: () => zoom,
      getRelayoutCount: () => relayoutCountRef.current,
      resetRelayoutCount: () => {
        relayoutCountRef.current = 0;
      },
      computeStageCover: () => {
        const el = stageRef.current!;
        return computeNativeWebCover(el, el.getBoundingClientRect());
      },
    };
  }, [triggerAutoPop, zoom]);

  return (
    <div style={{ height: '100vh', display: 'flex', flexDirection: 'column', background: 'var(--bg)' }}>
      <div className="bs-page bs-accent-blue" style={{ '--bs-drawer-w': `${drawerWidth}px` } as React.CSSProperties}>
        <div className="bs-main">
          <div className="bs-tabs">
            <div className="bs-tabs-scroll" role="tablist">
              <div role="tab" aria-selected="true" className="bs-tab active">
                <Icon name="globe" size={12} />
                <span className="truncate">无限弹跳网页游戏开发</span>
              </div>
              <div role="tab" aria-selected="false" className="bs-tab">
                <Icon name="globe" size={12} />
                <span className="truncate">Google Flow - 打造...</span>
              </div>
              <button type="button" className="bs-tab-add">
                <Icon name="plus" size={13} />
              </button>
            </div>
            <button type="button" className="bs-pill">
              <span className="bs-dot bs-bg-blue" />
              <span className="truncate">gemini</span>
              <span className="bs-pill-sep">·</span>
              <span className="bs-pill-eng">原生 WebView</span>
              <Icon name="down" size={11} />
            </button>
          </div>

          <div className="wb-bar bs-nav">
            <button type="button" className="icon-btn">
              <Icon name="back" size={14} />
            </button>
            <button type="button" className="icon-btn">
              <Icon name="forward" size={14} />
            </button>
            <button type="button" className="icon-btn">
              <Icon name="refresh" size={14} />
            </button>
            <div ref={addrWrapRef} className="bs-addr-wrap">
              <form className="wb-addr" onSubmit={(e) => e.preventDefault()}>
                <input
                  readOnly
                  value="https://gemini.google.com/app/73839e6af00b5e0a"
                  aria-label="Address"
                />
                <BrowserZoomControl zoom={zoom} onChange={setZoom} />
                <button
                  type="button"
                  className="bs-star-btn"
                  data-testid="star-btn"
                  onClick={() => {
                    cancelAutoPop();
                    handleDlOpenChange(false);
                    setBmPop((cur) => (cur ? null : { bookmark: INITIAL_BOOKMARKS[3], isNew: false }));
                  }}
                >
                  <Icon name="star" size={14} />
                </button>
              </form>
              <BookmarkStarPopover
                open={bmPop !== null}
                state={bmPop}
                anchorRef={addrWrapRef}
                hostId="local"
                bookmarks={bookmarks}
                onClose={() => setBmPop(null)}
                onSaved={(bm) => setBookmarks((prev) => prev.map((x) => (x.id === bm.id ? bm : x)))}
                onDeleted={(id) => setBookmarks((prev) => prev.filter((x) => x.id !== id))}
                onFolderCreated={(folder) => setBookmarks((prev) => [...prev, folder])}
              />
            </div>
            <button type="button" className="dm-toggle-pill">
              <Icon name="target" size={13} />
              <span className="dm-toggle-label">拾取元素</span>
            </button>
            <button type="button" className="icon-btn bs-devtools-btn">
              <Icon name="code" size={14} />
            </button>
            <span className="head-sep" aria-hidden="true" />
            <button
              type="button"
              className={`bs-drawer-btn ${drawerOpen ? 'active' : ''}`}
              data-testid="drawer-toggle"
              onClick={() => setDrawerOpen((v) => !v)}
            >
              <Icon name="cookie" size={14} />
              <span>Cookie</span>
            </button>
            <button type="button" className="bs-drawer-btn">
              <Icon name="bot" size={14} />
              <span>问问 AI</span>
            </button>
            <BrowserDownloadsControl
              hostId="local"
              effectiveEngine="native"
              isLocalHost={true}
              downloads={downloads}
              downloadsDir=""
              loading={false}
              unreadCount={unread}
              open={dlOpen}
              onOpenChange={handleDlOpenChange}
              onInteract={cancelAutoPop}
              onCancel={async (item) => {
                canceledRef.current.push(item.id);
                setDownloads((prev) =>
                  prev.map((x) => (x.id === item.id ? { ...x, state: 'canceled' } : x)),
                );
              }}
              onDelete={async (item) => {
                setDownloads((prev) => prev.filter((x) => x.id !== item.id));
              }}
              onClear={async () => {
                setDownloads((prev) => prev.filter((x) => x.state === 'inProgress'));
              }}
            />
          </div>

          <BrowserBookmarksBar
            bookmarks={bookmarks}
            visible={bmVisible}
            activeUrl="https://gemini.google.com/app/73839e6af00b5e0a"
            activeTitle="Gemini"
            hostId="local"
            onOpenUrl={() => {}}
            onOpenNewTab={() => {}}
            onEditBookmark={(bm) => setBmPop({ bookmark: bm, isNew: false })}
            onBookmarksChanged={() => {}}
            onHideBar={() => setBmVisible(false)}
          />

          <div className="bs-stage">
            <div
              ref={stageRef}
              className="wb-native"
              data-testid="native-stage"
              style={{
                background: 'linear-gradient(180deg, var(--bg-2) 0%, var(--bg) 100%)',
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'center',
                color: 'var(--text-3)',
                fontSize: '13px',
              }}
            >
              Native WebView2 Viewport Placeholder
            </div>
          </div>
        </div>

        {drawerOpen && (
          <aside className="bs-drawer" data-testid="right-drawer">
            <div className="bs-drawer-tabs">
              <span style={{ fontSize: '12.5px', fontWeight: 600 }}>Cookie 调试器</span>
            </div>
            <div
              data-testid="unrelated-scroller"
              style={{ flex: 1, overflowY: 'auto', padding: '10px' }}
            >
              <div style={{ height: '1200px' }}>Scrollable drawer content</div>
            </div>
          </aside>
        )}
      </div>
    </div>
  );
}

createRoot(document.getElementById('root')!).render(<Fixture />);
