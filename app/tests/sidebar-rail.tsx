// Browser E2E fixture mounting the real Sidebar, Home, QuotaDialogHost, AccountManagerHost, and Overlays.
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import { Sidebar } from '../src/components/Sidebar';
import { Home } from '../src/components/Home';
import { Palette } from '../src/components/Palette';
import { SearchView } from '../src/components/SearchView';
import { Overlays } from '../src/components/Overlay';
import { AccountManagerHost } from '../src/components/AccountManagerModal';
import { QuotaDialogHost, SessionTriageBar, openQuotaDialog } from '../src/homeQuick';
import { dropHostBots, refreshBots } from '../src/bots';
import { setLangPref, useLang } from '../src/i18n';
import { markSeen, markUnread, seedSideChatBaseline } from '../src/overview';
import { getState, navigate, refreshSessions, refreshSidebarOrder, replaceView, setState, useStore, type HostEntry } from '../src/store';
import { EMPTY_SIDEBAR_ORDER, applyOptimisticScopeOrder, normalizeSidebarOrder } from '../src/sidebarOrder';
import { setTheme } from '../src/theme';
import type { SessionInfo, SidebarOrder, SidebarOrderSetParams, ToolInfo, Usage } from '../src/types';
import '../src/styles.css';

const q = new URLSearchParams(location.search);
setTheme(q.get('theme') === 'light' ? 'light' : 'dark');
setLangPref(q.get('lang') === 'en' ? 'en' : 'zh');
localStorage.removeItem('rail-last-host-session');
localStorage.removeItem('side-prefs');
localStorage.removeItem('sidebar-order-flat-local');

const NOW = Date.now();
const ZERO_USAGE: Usage = {
  inputTokens: 0,
  outputTokens: 0,
  cacheReadTokens: 0,
  cacheWriteTokens: 0,
  costUsd: 0,
  credits: 0,
};

const toolsLocal: ToolInfo[] = [
  { kind: 'claude', available: true, path: '/usr/bin/claude', version: '2.1.3', structured: true, accountCount: 2, activeAccountLabel: 'work@example.com' },
  { kind: 'codex', available: true, path: '/usr/bin/codex', version: '0.160.1', structured: true, accountCount: 1, activeAccountLabel: 'dev@example.com' },
  { kind: 'antigravity', available: true, path: '/usr/bin/agy', version: '0.9.12', structured: true, accountCount: 1, activeAccountLabel: 'me@example.com' },
  { kind: 'cursor', available: true, path: '/usr/bin/cursor-agent', version: '1.4.2', structured: true },
  { kind: 'shell', available: true, path: '/bin/zsh', version: '5.9', structured: false },
];

const hosts: HostEntry[] = [
  {
    config: { id: 'local', name: 'Local', kind: 'local', autoConnect: true, installService: true, relayShare: true },
    status: { status: 'connected', hello: { hostName: 'Local', os: 'linux', arch: 'x86_64', daemonVersion: '0.11.0', tools: toolsLocal } },
  },
  {
    config: {
      id: 'gpu',
      name: 'prod-gpu-01',
      kind: 'ssh',
      ssh: { host: '10.0.2.15', port: 22, user: 'root', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' },
      autoConnect: true,
      installService: true,
      relayShare: true,
    },
    status: { status: 'connected', hello: { hostName: 'prod-gpu-01', os: 'linux', arch: 'x86_64', daemonVersion: '0.11.0', tools: toolsLocal } },
  },
  {
    config: { id: 'mac', name: 'mac-studio', kind: 'relay', autoConnect: true, installService: true, relayShare: true },
    status: { status: 'connected', hello: { hostName: 'mac-studio', os: 'macos', arch: 'aarch64', daemonVersion: '0.11.0', tools: toolsLocal } },
  },
  {
    config: { id: 'dev', name: 'dev-box', kind: 'ssh', autoConnect: false, installService: true, relayShare: true },
    status: { status: 'disconnected' },
  },
];

const localSessions: SessionInfo[] = [
  {
    id: 'l-attn',
    tool: 'cursor',
    mode: 'structured',
    cwd: '/data/git/yi-console',
    title: 'Fix WebSocket reconnect',
    status: 'waiting-permission',
    externalId: 'e1',
    createdAt: NOW - 600_000,
    updatedAt: NOW - 30_000,
    lastSeq: 10,
    pendingPermissions: 1,
    usage: { ...ZERO_USAGE },
  },
  {
    id: 'l-run',
    tool: 'antigravity',
    mode: 'structured',
    cwd: '/data/git/yi-console/.wt/sidebar-rail',
    title: 'Sidebar rail redesign',
    status: 'running',
    externalId: 'e2',
    createdAt: NOW - 400_000,
    updatedAt: NOW - 15_000,
    lastSeq: 12,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
    worktree: { repoRoot: '/data/git/yi-console', branch: 'feat/sidebar-rail' },
  },
  {
    id: 'l-rev',
    tool: 'codex',
    mode: 'structured',
    cwd: '/data/git/yi-console/.wt/sidebar-rail',
    title: 'CSS token dark parity audit',
    status: 'idle',
    externalId: 'e3',
    createdAt: NOW - 800_000,
    updatedAt: NOW - 120_000,
    lastSeq: 16,
    pendingPermissions: 0,
    turn: { startedAt: NOW - 180_000, endedAt: NOW - 120_000, filesChanged: 2 },
    usage: { ...ZERO_USAGE },
    worktree: { repoRoot: '/data/git/yi-console', branch: 'feat/sidebar-rail' },
  },
  {
    id: 'l-idle',
    tool: 'claude',
    mode: 'structured',
    cwd: '/data/git/api-gateway',
    title: 'Rate limiter load tests',
    status: 'idle',
    externalId: 'e4',
    createdAt: NOW - 3600_000,
    updatedAt: NOW - 1800_000,
    lastSeq: 8,
    pendingPermissions: 0,
    turn: { startedAt: NOW - 1900_000, endedAt: NOW - 1800_000, filesChanged: 1 },
    usage: { ...ZERO_USAGE },
  },
];

const gpuSessions: SessionInfo[] = [
  {
    id: 'g-attn',
    tool: 'codex',
    mode: 'structured',
    cwd: '/srv/llm-trainer/.wt/fa3',
    title: 'Eval benchmark harness',
    status: 'waiting-permission',
    externalId: 'g1',
    createdAt: NOW - 500_000,
    updatedAt: NOW - 10_000,
    lastSeq: 14,
    pendingPermissions: 2,
    usage: { ...ZERO_USAGE },
    worktree: { repoRoot: '/srv/llm-trainer', branch: 'perf/fa3-kernel' },
  },
  {
    id: 'g-run',
    tool: 'claude',
    mode: 'structured',
    cwd: '/srv/llm-trainer/.wt/fa3',
    title: 'FlashAttention kernel opt',
    status: 'running',
    externalId: 'g2',
    createdAt: NOW - 450_000,
    updatedAt: NOW - 20_000,
    lastSeq: 20,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
    worktree: { repoRoot: '/srv/llm-trainer', branch: 'perf/fa3-kernel' },
  },
  {
    id: 'g-term',
    tool: 'shell',
    mode: 'terminal',
    cwd: '/srv/infra-scripts',
    title: 'nvidia-smi monitor',
    status: 'running',
    externalId: 'g3',
    createdAt: NOW - 700_000,
    updatedAt: NOW - 300_000,
    lastSeq: 3,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
  },
];

const macSessions: SessionInfo[] = [
  {
    id: 'm-idle',
    tool: 'claude',
    mode: 'structured',
    cwd: '/Users/dev/ios-app',
    title: 'Tauri iOS signing setup',
    status: 'idle',
    externalId: 'm1',
    createdAt: NOW - 7200_000,
    updatedAt: NOW - 3600_000,
    lastSeq: 9,
    pendingPermissions: 0,
    turn: { startedAt: NOW - 3700_000, endedAt: NOW - 3600_000, filesChanged: 1 },
    usage: { ...ZERO_USAGE },
  },
];

seedSideChatBaseline('local', localSessions);
seedSideChatBaseline('gpu', gpuSessions);
markUnread('local', 'l-rev', NOW - 120_000);
markSeen([
  { hostId: 'local', sessionId: 'l-idle', endedAt: NOW - 1800_000 },
  { hostId: 'mac', sessionId: 'm-idle', endedAt: NOW - 3600_000 },
]);

const coldStart = q.has('coldStart');
const initialSessions = { local: localSessions, gpu: gpuSessions, mac: macSessions, dev: [] };

let mockBotsByHost: Record<string, unknown[]> = {};
let mockSearchSessionsByHost: Record<string, unknown[]> = {};
let mockSearchMessagesByHost: Record<string, unknown[]> = {};
const mockSidebarOrders: Record<string, SidebarOrder> = {};

class FixtureSocket {
  readyState = 0;
  onopen?: () => void;
  onmessage?: (event: { data: string }) => void;
  constructor() {
    setTimeout(() => {
      this.readyState = 1;
      this.onopen?.();
    });
  }
  send(raw: string) {
    const req = JSON.parse(raw);
    let result: unknown = null;
    if (req.cmd === 'rpc') {
      const { hostId, method, params } = req.args;
      if (method === 'bots.list') {
        if (hostId in mockBotsByHost) {
          result = { bots: mockBotsByHost[hostId], gateway: { running: true, port: 19800, connectors: [] } };
        } else {
          setTimeout(() => {
            this.onmessage?.({ data: JSON.stringify({ id: req.id, error: 'unknown method: bots.list' }) });
          });
          return;
        }
      } else if (method === 'session.list') {
        result = getState().sessions[hostId] ?? initialSessions[hostId] ?? [];
      } else if (method === 'sidebar.order.get') {
        result = mockSidebarOrders[hostId] ?? EMPTY_SIDEBAR_ORDER;
      } else if (method === 'sidebar.order.set') {
        const cur = mockSidebarOrders[hostId] ?? EMPTY_SIDEBAR_ORDER;
        const p = (params ?? {}) as SidebarOrderSetParams;
        if (typeof p.expectedRev === 'number' && p.expectedRev !== cur.rev) {
          setTimeout(() => {
            this.onmessage?.({
              data: JSON.stringify({
                id: req.id,
                error: 'Sidebar order changed on another device',
                errorCode: -32001,
                errorDetail: { key: 'sidebar.orderConflict' },
              }),
            });
          });
          return;
        }
        const next = normalizeSidebarOrder(applyOptimisticScopeOrder(cur, p));
        next.rev = cur.rev + 1;
        mockSidebarOrders[hostId] = next;
        result = next;
      } else if (method === 'session.pin') {
        const sid = params?.sessionId;
        const pinned = Boolean(params?.pinned);
        setState((s) => ({
          sessions: {
            ...s.sessions,
            [hostId]: (s.sessions[hostId] ?? []).map((x) => (x.id === sid ? { ...x, pinned } : x)),
          },
        }));
        if (!pinned && mockSidebarOrders[hostId] && mockSidebarOrders[hostId].pinned.includes(sid)) {
          const cur = mockSidebarOrders[hostId];
          mockSidebarOrders[hostId] = { ...cur, rev: cur.rev + 1, pinned: cur.pinned.filter((x) => x !== sid) };
        }
        result = null;
      } else if (method === 'agents.quotas' || method === 'tools.quotas') {
        result = { tools: [] };
      } else if (method === 'stats.usage') {
        result = { fromLogs: true, days: 7, sessions: 0, messages: 0, daily: [], totals: {}, models: {}, projects: [] };
      } else if (method === 'git.status') {
        result = null;
      } else if (method === 'agents.accounts.list' || method === 'tools.accounts.list') {
        result = { tools: [] };
      } else if (method === 'search.sessions') {
        const list = mockSearchSessionsByHost[hostId] ?? [];
        const qStr = String(params?.query ?? '').trim().toLowerCase();
        const scope = String(params?.scope ?? 'host');
        result = (list as { sessionId: string; seq: number; ts: number; snippet: string; matchCount: number; scope?: string }[])
          .filter((h) => {
            if (scope === 'host' && h.scope === 'bot') return false;
            return !qStr || h.snippet.toLowerCase().includes(qStr);
          });
      } else if (method === 'search.messages') {
        const list = mockSearchMessagesByHost[hostId] ?? [];
        const qStr = String(params?.query ?? '').trim().toLowerCase();
        const role = String(params?.role ?? 'all');
        result = (list as { sessionId: string; seq: number; ts: number; kind: string; title: string; tool: string; cwd: string; snippet: string }[])
          .filter((h) => (role === 'all' || h.kind === role) && (!qStr || h.snippet.toLowerCase().includes(qStr)));
      }
    }
    setTimeout(() => {
      this.onmessage?.({ data: JSON.stringify({ id: req.id, result }) });
    });
  }
  close() {
    this.readyState = 3;
  }
}
Object.assign(window, { WebSocket: FixtureSocket });

if (coldStart) {
  setState({ hosts: [], sessions: {}, view: { kind: 'new' } });
} else {
  setState({
    hosts,
    sessions: initialSessions,
  });
  void refreshSessions('local');
  void refreshSidebarOrder('local');
  navigate({ kind: 'home' });
}

Object.assign(window, {
  __RAIL_TEST__: {
    hosts,
    sessions: initialSessions,
    setState,
    navigate,
    replaceView,
    refreshSessions,
    refreshSidebarOrder,
    getMockSidebarOrder: (hostId: string) => mockSidebarOrders[hostId] ?? EMPTY_SIDEBAR_ORDER,
    openQuotaDialog,
    markUnread,
    markSeen,
    setMockBots: async (byHost: Record<string, unknown[]>) => {
      mockBotsByHost = byHost;
      for (const hid of Object.keys(byHost)) await refreshBots(hid);
      if (Object.keys(byHost).length === 0) dropHostBots('local');
    },
    setMockSearchSessions: (byHost: Record<string, unknown[]>) => {
      mockSearchSessionsByHost = byHost;
    },
    setMockSearchMessages: (byHost: Record<string, unknown[]>) => {
      mockSearchMessagesByHost = byHost;
    },
  },
});

function Harness() {
  useLang();
  const view = useStore((s) => s.view);
  const sessions = useStore((s) => s.sessions);
  const activeSession =
    view.kind === 'session' ? sessions[view.hostId]?.find((x) => x.id === view.sessionId) : undefined;
  return (
    <div className="app" style={{ height: '100vh' }}>
      <div className="app-body">
        <Sidebar />
        <main className="main">
          <div className="mobile-bar">
            <button className="icon-btn" onClick={() => setState({ sidebarOpen: true })} aria-label="Menu">
              ☰
            </button>
            <span className="mobile-title">Yi Console</span>
          </div>
          <div className={`main-body view-${view.kind}`}>
            {view.kind === 'home' ? (
              <Home />
            ) : view.kind === 'search' ? (
              <SearchView initial={view.q} />
            ) : (
              <div className="session-view" style={{ height: '100%' }}>
                {view.kind === 'session' && activeSession && (
                  <SessionTriageBar hostId={view.hostId} sessionId={view.sessionId} info={activeSession} />
                )}
                <div style={{ padding: 28 }}>
                  <h2 style={{ margin: '0 0 8px', fontSize: 16 }}>
                    {view.kind === 'session'
                      ? `Session: ${view.hostId}/${view.sessionId}${view.seq != null ? ` @seq=${view.seq}` : ''}`
                      : `View: ${view.kind}`}
                  </h2>
                  <p className="muted small">Triaging session inside Option A Home Inbox keeps left triage list active.</p>
                </div>
              </div>
            )}
          </div>
        </main>
      </div>
      <Palette />
      <AccountManagerHost />
      <QuotaDialogHost />
      <Overlays />
    </div>
  );
}

createRoot(document.getElementById('root')!).render(<Harness />);
