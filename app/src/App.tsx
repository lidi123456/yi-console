import { Suspense, lazy, useEffect, useState } from 'react';
import { FilesView } from './components/FilesView';
import { Home } from './components/Home';
import { Icon } from './components/Icon';
import { NewSessionPage } from './components/NewSession';
import { MemoryView } from './components/MemoryView';
import { Sidebar } from './components/Sidebar';
import { StatsView } from './components/StatsView';
import { PortsView } from './components/PortsView';
import { BotCreatingView, ConnectAppModalHost } from './components/BotsSection';
import { ScheduleModalHost } from './components/ScheduleModal';
import { BotEventsView } from './components/BotActivity';
import { BotSource } from './bots';
import { Palette, useShortcuts } from './components/Palette';
import { useNotesState } from './notes';
import { getKeepAwakeMode, isSettingsView, setState, skey, useStore, type KeepAwakeMode } from './store';
import { countPendingApprovalSessions, unseenTurn, useSeenVersion } from './overview';
import { isTauri } from './transport';
import { isHostSession } from './types';
import { Overlays, useContextMenu } from './components/Overlay';
import { GlobalStatusBar } from './components/GlobalStatusBar';
import { customFrame, TitleBar } from './components/TitleBar';
import { TitleBarStatus } from './components/TitleBarStatus';
import { Lightbox } from './components/Lightbox';
import { UpgradeOverlay } from './components/Upgrade';
import { AccountManagerHost } from './components/AccountManagerModal';
import { QuotaDialogHost } from './homeQuick';
import { BrowserProfileModalHost } from './components/BrowserProfileModal';
import { WorktreeSpaceModalHost } from './components/WorktreeSpaceModal';
import { BatchDeleteModalHost } from './components/BatchDeleteModal';
import { ViewErrorBoundary } from './components/ViewErrorBoundary';
import { getT, useLang } from './i18n';

// Route-level and on-demand modal code splitting for modules with zero static consumers outside App.tsx.
// Views whose modules also export synchronous helpers imported elsewhere (PortsView, StatsView, BotsSection,
// BotActivity, MemoryView, NewSession, FilesView) stay statically imported to avoid Rollup mixed-import warnings.
const SessionView = lazy(() => import('./components/SessionView').then((m) => ({ default: m.SessionView })));
const SettingsSpace = lazy(() => import('./components/settings/SettingsSpace').then((m) => ({ default: m.SettingsSpace })));
const HistoryView = lazy(() => import('./components/HistoryView').then((m) => ({ default: m.HistoryView })));
const NotesView = lazy(() => import('./components/notes/NotesView').then((m) => ({ default: m.NotesView })));
const BotView = lazy(() => import('./components/BotView').then((m) => ({ default: m.BotView })));
const ConnectorsView = lazy(() => import('./components/ConnectorsView').then((m) => ({ default: m.ConnectorsView })));
const SearchView = lazy(() => import('./components/SearchView').then((m) => ({ default: m.SearchView })));
const ContinueCliModalHost = lazy(() =>
  import('./components/ContinueCliModal').then((m) => ({ default: m.ContinueCliModalHost })),
);
const QuickCaptureHost = lazy(() =>
  import('./components/notes/QuickCaptureModal').then((m) => ({ default: m.QuickCaptureHost })),
);
const NoteQuickSwitcherHost = lazy(() =>
  import('./components/notes/NoteQuickSwitcher').then((m) => ({ default: m.NoteQuickSwitcherHost })),
);

const t = getT('app');

function Toasts() {
  const toasts = useStore((s) => s.toasts);
  return (
    <div className="toasts">
      {toasts.map((t) => (
        <div key={t.id} className={`toast toast-${t.kind}`}>
          {t.kind === 'loading' && <span className="spinner" />}
          {t.kind === 'error' && (
            <span className="toast-err-ico">
              <Icon name="alert" size={14} />
            </span>
          )}
          <span>{t.text}</span>
          {t.action && (
            <button
              className="link-btn"
              onClick={() => {
                t.action!.run();
                setState((s) => ({ toasts: s.toasts.filter((x) => x.id !== t.id) }));
              }}
            >
              {t.action.label}
            </button>
          )}
        </div>
      ))}
    </div>
  );
}

function Main() {
  const view = useStore((s) => s.view);
  switch (view.kind) {
    case 'session':
      return (
        <SessionView
          key={skey(view.hostId, view.sessionId)}
          hostId={view.hostId}
          sessionId={view.sessionId}
          seq={view.seq}
          focusNonce={view.jumpNonce}
        />
      );
    case 'hosts':
    case 'settings':
    case 'prefs':
      return <SettingsSpace />;
    case 'history':
      return <HistoryView key={view.hostId} hostId={view.hostId} cwd={view.cwd} />;
    case 'files':
      return <FilesView key={view.hostId} hostId={view.hostId} path={view.path} />;
    case 'ports':
      return <PortsView key={view.hostId} hostId={view.hostId} />;
    case 'memory':
      return <MemoryView key={view.hostId + (view.cwd ?? '')} hostId={view.hostId} cwd={view.cwd} />;
    case 'notes':
      return <NotesView key={`${view.src ?? ''}:${view.vaultId ?? ''}`} vaultId={view.vaultId} path={view.path} src={view.src} anchor={view.anchor} />;
    case 'stats':
      return <StatsView key={view.hostId} hostId={view.hostId} />;
    case 'botCreating':
      return <BotCreatingView hostId={view.hostId} name={view.name} tool={view.tool} avatar={view.avatar} />;
    case 'bot':
      return (
        <BotSource.Provider value={view.src || 'local'}>
          {view.botId ? <BotView key={`${view.src || 'local'}/${view.botId}`} botId={view.botId} /> : <div className="page muted" />}
        </BotSource.Provider>
      );
    case 'botEvents':
      return (
        <BotSource.Provider value={view.src || 'local'}>
          <BotEventsView key={`${view.src || 'local'}/${view.botId}`} botId={view.botId} />
        </BotSource.Provider>
      );
    case 'connectors':
      return (
        <BotSource.Provider value={view.src || 'local'}>
          <ConnectorsView key={view.src || 'local'} />
        </BotSource.Provider>
      );
    case 'new': {
      // Opened again with other parameters (another directory, a hand-off): start over
      const { kind: _k, ...p } = view;
      return <NewSessionPage key={JSON.stringify(p)} params={p} />;
    }
    case 'search':
      return <SearchView key={view.q ?? ''} initial={view.q} />;
    default:
      return <Home />;
  }
}

export function App() {
  useShortcuts();
  useContextMenu();
  useLang();
  const view = useStore((s) => s.view);
  const sessions = useStore((s) => s.sessions);
  const sideHidden = useStore((s) => s.sidebarHidden);
  const cliImportOpen = useStore((s) => !!s.cliImportModal);
  const quickCaptureOpen = useNotesState((s) => !!s.quickCapture);
  const quickSwitcherOpen = useNotesState((s) => s.quickSwitcherOpen);
  // Keep NoteQuickSwitcherHost mounted after first open so its `useEffect([open])` sessionGenRef
  // cancellation guard runs when Escape closes an in-flight search/create request.
  const [quickSwitcherLoaded, setQuickSwitcherLoaded] = useState(false);
  useEffect(() => {
    if (quickSwitcherOpen) setQuickSwitcherLoaded(true);
  }, [quickSwitcherOpen]);
  const seenV = useSeenVersion();
  const attn = useStore((s) => countPendingApprovalSessions(s.sessions));
  const [awakeMode, setAwakeMode] = useState<KeepAwakeMode>(getKeepAwakeMode);
  useEffect(() => {
    const onAwake = () => setAwakeMode(getKeepAwakeMode());
    window.addEventListener('yi-console:keep-awake-changed', onAwake);
    return () => window.removeEventListener('yi-console:keep-awake-changed', onAwake);
  }, []);
  useEffect(() => {
    if (!isTauri) return;
    let off: (() => void) | undefined;
    let cancelled = false;
    import('@tauri-apps/api/event')
      .then(({ listen }) =>
        listen('app-close-shortcut', async () => {
          const ev = new CustomEvent('yi-console:close-active-tab', { cancelable: true });
          window.dispatchEvent(ev);
          if (!ev.defaultPrevented) {
            try {
              const { invoke } = await import('@tauri-apps/api/core');
              await invoke('hide_main_window');
            } catch {
              /* ignore */
            }
          }
        }),
      )
      .then((unlisten) => {
        if (cancelled) unlisten();
        else off = unlisten;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      off?.();
    };
  }, []);
  useEffect(() => {
    document.title = attn > 0 ? `(${attn}) Yi Console` : 'Yi Console';
  }, [attn]);
  // Sync desktop tray badge & OS keep-awake assertion when running / waiting / unread counts change
  useEffect(() => {
    if (!isTauri) return;
    let running = 0;
    let unread = 0;
    for (const [hostId, list] of Object.entries(sessions)) {
      for (const s of list) {
        if (!isHostSession(s)) continue;
        if (s.status === 'running' || s.status === 'starting') running++;
        const isCur = view.kind === 'session' && view.hostId === hostId && view.sessionId === s.id;
        if (!isCur && unseenTurn(hostId, s)) unread++;
      }
    }
    const wantAwake = awakeMode === 'on' || (awakeMode === 'agent' && (running > 0 || attn > 0));
    void import('@tauri-apps/api/core')
      .then(({ invoke }) => {
        void invoke('set_tray_badge', { attention: attn, running, unread }).catch(() => {});
        void invoke('set_keep_awake', { enabled: wantAwake }).catch(() => {});
      })
      .catch(() => {});
  }, [sessions, attn, view, seenV, awakeMode]);
  const inSettings = isSettingsView(view);
  return (
    <div className={`app ${sideHidden && !inSettings ? 'side-hidden' : ''} ${customFrame ? 'framed' : ''}`}>
      <TitleBar />
      <div className="app-body">
      <Sidebar />
      <main className="main">
        <div className="mobile-bar">
          <button className="icon-btn" onClick={() => setState({ sidebarOpen: true })} aria-label={t('menu')}>
            <Icon name="menu" />
            {attn > 0 && <span className="badge">{attn}</span>}
          </button>
          <span className="mobile-title">Yi Console</span>
          <TitleBarStatus mobile />
        </div>
        <div className={`main-body view-${view.kind}`}>
          <ViewErrorBoundary resetKey={view}>
            <Suspense fallback={<div className="page muted" />}>
              <Main />
            </Suspense>
          </ViewErrorBoundary>
        </div>
      </main>
      </div>
      <GlobalStatusBar />
      <AccountManagerHost />
      <QuotaDialogHost />
      <BrowserProfileModalHost />
      <WorktreeSpaceModalHost />
      <BatchDeleteModalHost />
      <ConnectAppModalHost />
      <ScheduleModalHost />
      <Palette />
      {quickCaptureOpen && (
        <Suspense fallback={null}>
          <QuickCaptureHost />
        </Suspense>
      )}
      {(quickSwitcherOpen || quickSwitcherLoaded) && (
        <Suspense fallback={null}>
          <NoteQuickSwitcherHost />
        </Suspense>
      )}
      {cliImportOpen && (
        <Suspense fallback={null}>
          <ContinueCliModalHost />
        </Suspense>
      )}
      <Toasts />
      <Lightbox />
      <Overlays />
      <UpgradeOverlay />
    </div>
  );
}
