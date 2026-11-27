// Browser E2E fixture for FilePanel Back/Forward with side chats & AI review + persistent ChatView/ReviewSidePane scroll restoration.
import { useEffect, useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import '../src/back';
import { ChatView, setChatStyle } from '../src/components/ChatView';
import { FilePanel } from '../src/components/FilePanel';
import { Overlays } from '../src/components/Overlay';
import { setLangPref, useLang } from '../src/i18n';
import { getState, loadSession, openFileInPanel, setState, skey, startEventLoop, useSessionData, useStore } from '../src/store';
import { setTheme } from '../src/theme';
import type { HubEvent, SessionInfo, Usage } from '../src/types';
import '../src/styles.css';

localStorage.clear();
sessionStorage.clear();

const TINY_PNG_B64 =
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkWPjfDwAEfQHzbpFsPDAAAAAElFTkSuQmCC';

const ZERO_USAGE: Usage = {
  inputTokens: 0,
  outputTokens: 0,
  cacheReadTokens: 0,
  cacheWriteTokens: 0,
  costUsd: 0,
  credits: 0,
};

function makeLongFileText(prefix: string, lines = 80): string {
  return Array.from({ length: lines }, (_, i) => `export const ${prefix}_line_${i + 1} = ${i + 1};`).join('\n');
}

const FILE_A_TEXT = makeLongFileText('alpha', 80);
const FILE_B_HEAD = makeLongFileText('beta', 80);
const FILE_B_WORK = FILE_B_HEAD.replace('beta_line_7 = 7;', 'beta_line_7 = 777; // updated');

function makeChatHistory(prefix: string, count: number, includeLinks = false): HubEvent[] {
  const out: HubEvent[] = [];
  let seq = 1;
  const baseTs = 1732068000000;
  for (let i = 1; i <= count; i++) {
    out.push({
      seq: seq++,
      ts: baseTs + i * 2000,
      kind: 'user_message',
      text: `${prefix} 问题 #${i}：请分析一下模块加载与状态同步的细节，需要确认多轮对话的滚动定位表现。`,
    });
    const linkPart =
      includeLinks && i === 4
        ? `\n\n请查看代码 [src/a.ts](src/a.ts:12) 和图片 [pic.png](assets/pic.png) 以核对详情。`
        : includeLinks && i === 5
          ? `\n\n另可对照 [src/a.ts](src/a.ts:20) 的实现逻辑。`
          : '';
    out.push({
      seq: seq++,
      ts: baseTs + i * 2000 + 500,
      kind: 'assistant_text',
      id: `${prefix}-a-${i}`,
      text:
        `${prefix} 回复 #${i}：这是第 ${i} 轮分析内容，用来填充足够高的消息列表以便在桌面视口下测试滚动条位置保持与锚点恢复。` +
        `补充说明第 ${i} 条细节：渲染块高度变化、缓存恢复、历史跳转均应保持流畅稳定。${linkPart}`,
    });
    out.push({
      seq: seq++,
      ts: baseTs + i * 2000 + 900,
      kind: 'turn_end',
      model: 'claude-sonnet-4-6',
      stopReason: 'end_turn',
    });
  }
  return out;
}

function makeReviewEvents(): HubEvent[] {
  const issues = Array.from({ length: 14 }, (_, idx) => {
    const n = idx + 1;
    const sev = n <= 3 ? 'high' : n <= 10 ? 'medium' : 'low';
    return {
      id: `issue-${n}`,
      severity: sev,
      title: `审阅发现 #${n}：状态同步边界校验 (${sev})`,
      file: n === 8 ? 'src/b.ts' : 'src/a.ts',
      line: n === 8 ? 7 : n * 3,
      summary: `第 ${n} 条审阅说明：确保异步回调在切换视图与回退历史时不会覆盖最新状态，需要关注滚动容器位置保存与防重入。`,
      suggestion: `建议为第 ${n} 项补充边界守卫与单测验证。`,
    };
  });
  const jsonText =
    `已完成代码变更审阅，发现 ${issues.length} 个值得关注的问题：\n\n` +
    '```yi-review-json\n' +
    JSON.stringify(issues, null, 2) +
    '\n```';
  const processEvents = makeChatHistory('审阅过程', 8, true);
  const lastSeq = processEvents[processEvents.length - 1].seq;
  return [
    ...processEvents,
    {
      seq: lastSeq + 1,
      ts: 1732069000000,
      kind: 'assistant_text',
      id: 'rev-final',
      text: jsonText,
    },
    {
      seq: lastSeq + 2,
      ts: 1732069001000,
      kind: 'turn_end',
      model: 'codex',
      stopReason: 'end_turn',
    },
  ];
}

const sessionEvents: Record<string, HubEvent[]> = {
  'sc-1': makeChatHistory('旁路分析', 12, true),
  'sc-rev': makeReviewEvents(),
  'norm-a': makeChatHistory('主会话 A', 14, false),
  'norm-b': makeChatHistory('主会话 B', 14, false),
};

function makeInitialSessions(): SessionInfo[] {
  const now = 1732068000000;
  return [
    {
      id: 'main-1',
      tool: 'claude',
      mode: 'structured',
      cwd: '/repo',
      title: '主工作会话',
      status: 'idle',
      externalId: null,
      createdAt: now,
      updatedAt: now,
      lastSeq: 1,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
    },
    {
      id: 'sc-1',
      parentId: 'main-1',
      sideChat: true,
      tool: 'claude',
      mode: 'structured',
      cwd: '/repo',
      title: '旁路讨论链路',
      status: 'idle',
      externalId: null,
      createdAt: now + 1000,
      updatedAt: now + 1000,
      lastSeq: sessionEvents['sc-1'].length,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
    },
    {
      id: 'sc-rev',
      parentId: 'main-1',
      sideChat: true,
      tool: 'codex',
      mode: 'structured',
      cwd: '/repo',
      title: 'Codex 审阅 · 未提交',
      status: 'idle',
      externalId: null,
      createdAt: now + 2000,
      updatedAt: now + 2000,
      lastSeq: sessionEvents['sc-rev'].length,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
      review: {
        scope: 'uncommitted',
        uncommittedFilter: 'all',
        scopeLabel: '未提交',
      },
    },
    {
      id: 'norm-a',
      tool: 'claude',
      mode: 'structured',
      cwd: '/repo',
      title: '正常会话 A',
      status: 'idle',
      externalId: null,
      createdAt: now + 3000,
      updatedAt: now + 3000,
      lastSeq: sessionEvents['norm-a'].length,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
    },
    {
      id: 'norm-b',
      tool: 'codex',
      mode: 'structured',
      cwd: '/repo',
      title: '正常会话 B',
      status: 'idle',
      externalId: null,
      createdAt: now + 4000,
      updatedAt: now + 4000,
      lastSeq: sessionEvents['norm-b'].length,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
    },
  ];
}

const outerMouseNav: number[] = [];

class FixtureSocket {
  readyState = 0;
  onopen?: () => void;
  onmessage?: (event: { data: string }) => void;
  constructor() {
    setTimeout(() => {
      this.readyState = 1;
      this.onopen?.();
    }, 5);
  }
  send(raw: string) {
    const req = JSON.parse(raw);
    const reply = (result: unknown) => {
      queueMicrotask(() => {
        this.onmessage?.({ data: JSON.stringify({ id: req.id, result }) });
      });
    };
    if (req.cmd === 'hosts.list') {
      reply({ hosts: getState().hosts, localSupported: false });
      return;
    }
    if (req.cmd === 'bots.list') {
      reply({ bots: [], clientId: 'test-client' });
      return;
    }
    if (req.cmd === 'client.getSettings') {
      reply({ settings: {}, detectedProxy: null });
      return;
    }
    if (req.cmd !== 'rpc') {
      reply({});
      return;
    }
    const { method, params } = req.args ?? {};
    if (method === 'clients.list') {
      reply([]);
      return;
    }
    if (method === 'session.list') {
      reply(getState().sessions.h1 ?? []);
      return;
    }
    if (method === 'session.subscribe') {
      const sid = String(params?.sessionId ?? '');
      const since = Number(params?.sinceSeq ?? 0);
      const all = sessionEvents[sid] ?? [];
      const events = since > 0 ? all.filter((e) => e.seq > since) : all;
      const info = getState().sessions.h1?.find((x) => x.id === sid);
      reply({ events, hasMore: false, reset: since === 0, ...(info ? { info } : {}) });
      return;
    }
    if (method === 'session.userMessages') {
      const sid = String(params?.sessionId ?? '');
      const items = (sessionEvents[sid] ?? [])
        .filter((e) => e.kind === 'user_message')
        .map((e: any) => ({ seq: e.seq, ts: e.ts, text: e.text, images: 0 }));
      reply({ items });
      return;
    }
    if (method === 'session.delete') {
      const targetId = String(params?.sessionId ?? '');
      setState((s) => ({
        sessions: { ...s.sessions, h1: (s.sessions.h1 ?? []).filter((x) => x.id !== targetId) },
      }));
      reply({ ok: true });
      return;
    }
    if (method === 'fs.list') {
      const p = String(params?.path ?? '/repo');
      if (p === '/repo') {
        reply({
          path: '/repo',
          entries: [
            { name: 'src', path: '/repo/src', isDir: true },
            { name: 'assets', path: '/repo/assets', isDir: true },
          ],
        });
        return;
      }
      if (p === '/repo/src') {
        reply({
          path: '/repo/src',
          entries: [
            { name: 'a.ts', path: '/repo/src/a.ts', isDir: false },
            { name: 'b.ts', path: '/repo/src/b.ts', isDir: false },
          ],
        });
        return;
      }
      if (p === '/repo/assets') {
        reply({
          path: '/repo/assets',
          entries: [{ name: 'pic.png', path: '/repo/assets/pic.png', isDir: false }],
        });
        return;
      }
      reply({ path: p, entries: [] });
      return;
    }
    if (method === 'fs.read') {
      const p = String(params?.path ?? '');
      if (p.endsWith('pic.png')) {
        reply({ path: '/repo/assets/pic.png', size: 68, modified: 1000, base64: TINY_PNG_B64 });
        return;
      }
      if (p.endsWith('b.ts')) {
        reply({ path: '/repo/src/b.ts', content: FILE_B_WORK, binary: false, truncated: false, size: FILE_B_WORK.length, modified: 1000 });
        return;
      }
      reply({ path: '/repo/src/a.ts', content: FILE_A_TEXT, binary: false, truncated: false, size: FILE_A_TEXT.length, modified: 1000 });
      return;
    }
    if (method === 'git.changes') {
      reply({
        repo: '/repo',
        branch: 'main',
        head: 'abc1234',
        files: [
          {
            path: 'src/b.ts',
            status: 'M',
            diff: '@@ -5,3 +5,3 @@\n-export const beta_line_7 = 7;\n+export const beta_line_7 = 777; // updated\n',
            added: 1,
            deleted: 1,
          },
        ],
        ignored: [],
      });
      return;
    }
    if (method === 'git.blob') {
      reply({ exists: true, text: FILE_B_HEAD, binary: false, tooLarge: false, notUtf8: false });
      return;
    }
    if (method === 'git.worktrees') {
      reply({ repo: '/repo', current: 'main', defaultBranch: 'main', worktrees: [] });
      return;
    }
    if (method === 'git.branches') {
      reply({
        repo: '/repo',
        current: 'main',
        defaultBranch: 'main',
        branches: [{ name: 'main', current: true }],
        remoteBranches: [],
      });
      return;
    }
    reply({});
  }
}

setState({
  hosts: [
    {
      config: { id: 'h1', name: 'remote-dev', kind: 'ssh' },
      status: {
        status: 'connected',
        hello: {
          version: 'test',
          home: '/home/dev',
          tools: [
            { kind: 'claude', available: true },
            { kind: 'codex', available: true },
          ],
        } as any,
      },
    },
  ],
  sessions: { h1: makeInitialSessions() },
});

let setAppMode: (m: 'panel' | 'sessions') => void = () => {};
let setActiveNorm: (sid: string, focusSeq?: number) => void = () => {};
let bumpSessionsUi: () => void = () => {};

function emitSessionEvent(sid: string, ev: HubEvent) {
  sessionEvents[sid] = [...(sessionEvents[sid] ?? []), ev];
  const sock = (window as any).__lastSock as FixtureSocket | undefined;
  if (sock?.onmessage) {
    sock.onmessage({
      data: JSON.stringify({
        event: { type: 'notification', hostId: 'h1', method: 'session.event', params: { sessionId: sid, event: ev } },
      }),
    });
  }
  bumpSessionsUi();
}

const WrappedSocket = class extends FixtureSocket {
  constructor() {
    super();
    (window as any).__lastSock = this;
  }
};

window.addEventListener('mouseup', (e) => {
  if (!e.defaultPrevented && (e.button === 3 || e.button === 4)) {
    outerMouseNav.push(e.button);
  }
});

Object.assign(window, {
  WebSocket: WrappedSocket,
  fixtureOuterMouseNav: outerMouseNav,
  fixtureSetTheme: setTheme,
  fixtureSetLang: setLangPref,
  fixtureOpenPanelTab: (path: string) => openFileInPanel('h1', 'main-1', path),
  fixtureDeleteSide: (sid: string) => {
    setState((s) => ({
      sessions: { ...s.sessions, h1: (s.sessions.h1 ?? []).filter((x) => x.id !== sid) },
    }));
  },
  fixtureSwitchMode: (m: 'panel' | 'sessions') => setAppMode(m),
  fixtureSwitchNorm: (sid: string, focusSeq?: number) => setActiveNorm(sid, focusSeq),
  fixtureAppendAssistant: (sid: string, text: string) => {
    const list = sessionEvents[sid] ?? [];
    const nextSeq = (list[list.length - 1]?.seq ?? 0) + 1;
    emitSessionEvent(sid, { seq: nextSeq, ts: Date.now(), kind: 'assistant_text', id: `bg-${nextSeq}`, text });
  },
  fixtureAppendUser: (sid: string, text: string) => {
    const list = sessionEvents[sid] ?? [];
    const nextSeq = (list[list.length - 1]?.seq ?? 0) + 1;
    emitSessionEvent(sid, { seq: nextSeq, ts: Date.now(), kind: 'user_message', text });
  },
});
startEventLoop();

function NormalSessionViewer({ sid, focusSeq }: { sid: string; focusSeq?: number }) {
  const key = skey('h1', sid);
  const data = useSessionData(key);
  const info = useStore((s) => s.sessions.h1?.find((x) => x.id === sid));
  useEffect(() => {
    void loadSession('h1', sid);
  }, [sid]);
  return (
    <div className="session-chat-col" style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
      <div className="chat-stage" style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
        <ChatView
          events={data.events}
          live={data.live}
          liveThinking={data.liveThinking}
          info={info}
          hostId="h1"
          loading={data.loading}
          focusSeq={focusSeq}
          onAnswer={() => {}}
        />
      </div>
    </div>
  );
}

function Fixture() {
  useLang();
  const [mode, setMode] = useState<'panel' | 'sessions'>('panel');
  const [normState, setNormState] = useState<{ sid: string; focusSeq?: number }>({ sid: 'norm-a' });
  const [, setTick] = useState(0);
  setAppMode = setMode;
  setActiveNorm = (sid, focusSeq) => setNormState({ sid, focusSeq });
  bumpSessionsUi = () => setTick((n) => n + 1);

  useEffect(() => {
    openFileInPanel('h1', 'main-1', 'side:sc-1');
  }, []);

  return (
    <div className="app" style={{ height: '100vh', minHeight: 0 }}>
      <main className="main" style={{ minHeight: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
        <div className="wp-top" style={{ gap: 8, padding: '6px 12px', borderBottom: '1px solid var(--border)' }}>
          <button type="button" className={`btn small ${mode === 'panel' ? 'primary' : ''}`} onClick={() => setMode('panel')}>
            Panel
          </button>
          <button type="button" className={`btn small ${mode === 'sessions' ? 'primary' : ''}`} onClick={() => setMode('sessions')}>
            Sessions
          </button>
          {mode === 'sessions' && (
            <>
              <button
                type="button"
                data-norm-btn="norm-a"
                className={`btn small ${normState.sid === 'norm-a' ? 'primary' : ''}`}
                onClick={() => setNormState({ sid: 'norm-a' })}
              >
                norm-a
              </button>
              <button
                type="button"
                data-norm-btn="norm-b"
                className={`btn small ${normState.sid === 'norm-b' ? 'primary' : ''}`}
                onClick={() => setNormState({ sid: 'norm-b' })}
              >
                norm-b
              </button>
            </>
          )}
        </div>
        {mode === 'panel' ? (
          <div className="session-split" style={{ flex: 1, minHeight: 0, display: 'flex', ['--panel-w' as string]: '900px' }}>
            <FilePanel
              hostId="h1"
              cwd="/repo"
              sessionId="main-1"
              status="idle"
              visible
              fullscreen={false}
              onFullscreen={() => {}}
              onClose={() => {}}
            />
          </div>
        ) : (
          <NormalSessionViewer key={`h1::${normState.sid}`} sid={normState.sid} focusSeq={normState.focusSeq} />
        )}
      </main>
      <Overlays />
    </div>
  );
}

setLangPref('zh');
setTheme('light');
setChatStyle('modern');
createRoot(document.getElementById('root')!).render(<Fixture />);
