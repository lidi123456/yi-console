// Browser E2E fixture mounting real ChatView to verify viewport-centered frosted sync pill:
// zero layout shift (0px scrollHeight delta), concise bilingual status labels, non-blocking backdrop,
// fade-in/out, connecting -> syncing handoff, offline silence, clickable in-place error retry pill,
// static read-only ChatView (SubagentTab) never spinning, cold empty hydration centered (no empty flash),
// narrow sidecar width, and notification scroll-to-bottom.
import { useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import '../src/back';
import { ChatView } from '../src/components/ChatView';
import { ToolBadge } from '../src/components/Icon';
import { requestChatScrollToBottom, setChatScrollState } from '../src/chatScrollState';
import { setLangPref, useLang } from '../src/i18n';
import { setState } from '../src/store';
import { setTheme } from '../src/theme';
import type { HostStatus, HubEvent, SessionInfo } from '../src/types';
import '../src/styles.css';

interface FixtureState {
  sessionId: string;
  readOnlyMode: boolean;
  events: HubEvent[];
  info: SessionInfo;
  hostStatus: HostStatus['status'];
  hasMore: boolean;
  loadingOlder: boolean;
  loadOlderCalls: number;
  loaded: boolean;
  loading: boolean;
  hydrating: boolean;
  syncing: boolean;
  subscribed: boolean;
  contiguousSeq: number;
  maxSeq: number;
  syncError: string | null;
  retryCount: number;
}

function buildTurns(startSeq: number, count: number, prefix: string): HubEvent[] {
  const out: HubEvent[] = [];
  let seq = startSeq;
  const baseTs = 1732068000000 + startSeq * 1000;
  for (let i = 1; i <= count; i++) {
    out.push({
      seq: seq++,
      ts: baseTs + i * 60_000,
      kind: 'user_message',
      text: `${prefix} ${i}: Check the background sync path and confirm cached history stays completely still while fetching.`,
    });
    out.push({
      seq: seq++,
      ts: baseTs + i * 60_000 + 2_000,
      kind: 'assistant_text',
      id: `${prefix.toLowerCase().replace(/\s+/g, '-')}-a-${startSeq + i}`,
      text: [
        `${prefix} ${i} analysis: Verified incremental catch-up watermarks and session cache hydration in \`store.ts\`.`,
        '',
        `- Checked \`contiguousSeq\` advancement across out-of-order live batches`,
        `- Confirmed disk-cached snapshots hydrate before incremental \`session.subscribe\``,
        `- Verified zero scroll jolt when floating sync spinner appears and disappears`,
      ].join('\n'),
    });
    out.push({
      seq: seq++,
      ts: baseTs + i * 60_000 + 8_000,
      kind: 'turn_end',
      model: 'claude-sonnet-4-6',
      stopReason: 'end_turn',
    });
  }
  return out;
}

const CACHED_EVENTS = buildTurns(1, 5, 'Turn');
const RECENT_PAGE_EVENTS = buildTurns(101, 7, 'Recent turn');
const OLDER_PAGE_EVENTS = buildTurns(80, 7, 'Older turn');

const BASE_INFO: SessionInfo = {
  id: 'sess-sync-1',
  tool: 'claude',
  mode: 'structured',
  cwd: '/workspace/yi-console',
  title: 'Fix auth timeout',
  status: 'idle',
  createdAt: 1732068000000,
  updatedAt: 1732068900000,
  lastSeq: 42,
  pendingPermissions: 0,
  queued: 0,
  usage: { inputTokens: 1200, outputTokens: 480 },
};

setState({
  hosts: [
    {
      config: { id: 'h-remote', name: 'gcp-dev', kind: 'ssh' } as any,
      status: { status: 'connected' },
    },
  ],
  sessions: { 'h-remote': [BASE_INFO] },
});

let currentState: FixtureState = {
  sessionId: 'sess-sync-1',
  readOnlyMode: false,
  events: CACHED_EVENTS,
  info: { ...BASE_INFO, lastSeq: 42 },
  hostStatus: 'connected',
  hasMore: false,
  loadingOlder: false,
  loadOlderCalls: 0,
  loaded: true,
  loading: false,
  hydrating: false,
  syncing: true,
  subscribed: false,
  contiguousSeq: 15,
  maxSeq: 15,
  syncError: null,
  retryCount: 0,
};

let pushRender = () => {};

function updateFixture(patch: Partial<FixtureState>) {
  currentState = { ...currentState, ...patch };
  pushRender();
}

(window as any).__fixture = {
  setState: updateFixture,
  getState: () => currentState,
  setTheme: (th: 'light' | 'dark') => setTheme(th),
  setLang: (l: 'zh' | 'en') => setLangPref(l),
  saveMidScroll: (sid: string, scrollTop = 120) => {
    setChatScrollState(`h-remote::${sid}`, { stick: false, scrollTop, limit: 300 });
  },
  openViaNotification: (sid: string) => {
    requestChatScrollToBottom(`h-remote::${sid}`);
  },
  completeSyncWithoutNewMessages: () => {
    updateFixture({
      info: { ...currentState.info, lastSeq: 15 },
      loaded: true,
      loading: false,
      hydrating: false,
      syncing: false,
      subscribed: true,
      contiguousSeq: 15,
      maxSeq: 15,
      syncError: null,
    });
  },
  completeSyncWithNewReply: () => {
    const nextEvents: HubEvent[] = [
      ...CACHED_EVENTS,
      {
        seq: 16,
        ts: 1732069000000,
        kind: 'user_message',
        text: 'Please finalize the fix and run the tests.',
      },
      {
        seq: 17,
        ts: 1732069005000,
        kind: 'assistant_text',
        id: 'a-final',
        text: 'All changes are complete and all 42 unit tests passed.',
      },
      {
        seq: 18,
        ts: 1732069006000,
        kind: 'turn_end',
        model: 'claude-sonnet-4-6',
        stopReason: 'end_turn',
      },
    ];
    updateFixture({
      events: nextEvents,
      info: { ...currentState.info, lastSeq: 18 },
      loaded: true,
      loading: false,
      hydrating: false,
      syncing: false,
      subscribed: true,
      contiguousSeq: 18,
      maxSeq: 18,
      syncError: null,
    });
  },
  completeColdLoadWithMessages: () => {
    updateFixture({
      events: CACHED_EVENTS,
      info: { ...currentState.info, lastSeq: 15 },
      loaded: true,
      loading: false,
      hydrating: false,
      syncing: false,
      subscribed: true,
      contiguousSeq: 15,
      maxSeq: 15,
      syncError: null,
    });
  },
  enterScrollOlderSession: () => {
    const lastSeq = RECENT_PAGE_EVENTS[RECENT_PAGE_EVENTS.length - 1].seq;
    updateFixture({
      readOnlyMode: false,
      sessionId: 'sess-older',
      events: RECENT_PAGE_EVENTS,
      info: { ...BASE_INFO, id: 'sess-older', title: 'Scroll history loading', lastSeq },
      hostStatus: 'connected',
      hasMore: true,
      loadingOlder: false,
      loadOlderCalls: 0,
      loaded: true,
      loading: false,
      hydrating: false,
      syncing: false,
      subscribed: true,
      contiguousSeq: lastSeq,
      maxSeq: lastSeq,
      syncError: null,
    });
  },
  completeLoadOlderWithHistory: (hasMore = true) => {
    updateFixture({
      events: [...OLDER_PAGE_EVENTS, ...RECENT_PAGE_EVENTS],
      hasMore,
      loadingOlder: false,
    });
  },
};

function FixtureApp() {
  useLang();
  const [, bump] = useState(0);
  pushRender = () => bump((n) => n + 1);

  const s = currentState;
  return (
    <div className="app" style={{ height: '100vh' }}>
      <div className="app-body" style={{ height: '100%' }}>
        <main className="main" style={{ width: '100%', height: '100%' }}>
          <div className="main-body view-session" style={{ height: '100%' }}>
            <div className="session-split" style={{ height: '100%' }}>
              <div className="session-view" style={{ height: '100%' }}>
                <header className="session-head">
                  <ToolBadge tool="claude" size={20} />
                  <div className="session-meta">
                    <div className="session-title-row">
                      <div className="session-name truncate">{s.info.title}</div>
                      <span className={`status-chip st-${s.info.status}`}>{s.info.status}</span>
                    </div>
                    <div className="muted small truncate">Claude Code · /workspace/yi-console</div>
                  </div>
                </header>
                <div className="session-body-split">
                  <div className="session-chat-col">
                    <div className="chat-stage">
                      {s.readOnlyMode ? (
                        <ChatView
                          key={`ro-${s.sessionId}`}
                          events={s.events}
                          live={new Map()}
                          info={s.info}
                          hostId="h-remote"
                          onAnswer={() => {}}
                        />
                      ) : (
                        <ChatView
                          key={s.sessionId}
                          events={s.events}
                          live={new Map()}
                          info={s.info}
                          hostId="h-remote"
                          onAnswer={() => {}}
                          hasMore={s.hasMore}
                          loadingOlder={s.loadingOlder}
                          loading={s.loading}
                          loaded={s.loaded}
                          hydrating={s.hydrating}
                          syncing={s.syncing}
                          subscribed={s.subscribed}
                          contiguousSeq={s.contiguousSeq}
                          maxSeq={s.maxSeq}
                          syncError={s.syncError}
                          hostStatus={s.hostStatus}
                          onLoadOlder={() => {
                            if (currentState.loadingOlder || !currentState.hasMore) return;
                            updateFixture({
                              loadingOlder: true,
                              loadOlderCalls: currentState.loadOlderCalls + 1,
                            });
                          }}
                          onRetrySync={() => {
                            updateFixture({
                              retryCount: currentState.retryCount + 1,
                              syncError: null,
                              syncing: true,
                            });
                          }}
                        />
                      )}
                    </div>
                  </div>
                </div>
              </div>
            </div>
          </div>
        </main>
      </div>
    </div>
  );
}

setLangPref('zh');
setTheme('light');
createRoot(document.getElementById('root')!).render(<FixtureApp />);
