// Full-app Playwright E2E fixture mounting the real <App /> (Sidebar + SessionView + ChatView + BgTasks + FilePanel + MobileSubagentDrawer)
// against an in-page stubbed WebSocket transport, so screenshots and assertions reflect the exact production layout.
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import { App } from '../src/App';
import { handleBack } from '../src/back';
import { setLangPref } from '../src/i18n';
import { loadSession, openFileInPanel, setState } from '../src/store';
import { setTheme } from '../src/theme';
import type { HubEvent, SessionInfo, TaskEventsResponse, Usage } from '../src/types';
import '../src/styles.css';

const query = new URLSearchParams(location.search);
const DELAY_FS_LIST = Math.max(0, Number(query.get('delayFsList') ?? 0) || 0);
const NOW = Date.now();
const ZERO_USAGE: Usage = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 };

const calls: Array<{ method: string; params: Record<string, unknown> }> = [];
const finishedTasks = new Set<string>();

function makeInitialSessions(): SessionInfo[] {
  return [
    {
      id: 'main-sub-1',
      tool: 'claude',
      mode: 'structured',
      cwd: '/repo/hardware-eda',
      title: 'PCB 符号、封装与 3D 导出验证',
      status: 'running',
      model: 'claude-opus-4-6',
      permissionMode: 'acceptEdits',
      externalId: 'ext-main-1',
      createdAt: NOW - 3600_000,
      updatedAt: NOW,
      lastSeq: 8,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE, inputTokens: 42000, outputTokens: 8900, costUsd: 11.04 },
      backgroundTasks: [
        {
          id: 'a90b1234',
          kind: 'local_agent',
          description: 'Footprint and 3D features',
          startedAt: NOW - 50 * 60_000 - 31_000,
          toolUseId: 'toolu_live_1',
          activity: 'Bash',
          activityDetail: 'pytest tests/test_3d_exporter.py -q',
          toolUses: 18,
          totalTokens: 42600,
          inspectable: true,
        },
        {
          id: 'b12c5678',
          kind: 'local_agent',
          description: 'Exemplar gallery, evidence audit',
          startedAt: NOW - 49 * 60_000 - 50_000,
          toolUseId: 'toolu_live_2',
          activity: 'Read',
          activityDetail: '/repo/hardware-eda/src/gallery/render_cards.ts :1-60',
          toolUses: 9,
          totalTokens: 19200,
          inspectable: true,
        },
        {
          id: 'bash_99',
          kind: 'local_bash',
          description: 'pytest full python suite',
          startedAt: NOW - 26_000,
          outputFile: '/tmp/bash_99.output',
        },
      ],
    },
    {
      id: 'side-review-1',
      parentId: 'main-sub-1',
      sideChat: true,
      tool: 'claude',
      mode: 'structured',
      cwd: '/repo/hardware-eda',
      title: '评估 gts-api-rs 生产就绪度',
      status: 'idle',
      model: 'claude-opus-5-5',
      permissionMode: 'bypass',
      externalId: 'ext-side-1',
      createdAt: NOW - 300_000,
      updatedAt: NOW - 5_000,
      lastSeq: 6,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE, inputTokens: 12000, outputTokens: 2400, costUsd: 0.999 },
      backgroundTasks: [
        {
          id: 'side-sub-1',
          kind: 'local_agent',
          description: 'Java/Rust 业务等价性审查',
          startedAt: NOW - 45_000,
          toolUseId: 'toolu_side_1',
          activity: 'Read',
          activityDetail: '/repo/hardware-eda/src/parity.rs :1-120',
          toolUses: 7,
          totalTokens: 15800,
          inspectable: true,
        },
        {
          id: 'side-sub-2',
          kind: 'local_agent',
          description: 'Rust 稳定性与故障模式审查',
          startedAt: NOW - 44_000,
          toolUseId: 'toolu_side_2',
          activity: 'Grep',
          activityDetail: 'unwrap() in src/',
          toolUses: 5,
          totalTokens: 11200,
          inspectable: true,
        },
        {
          id: 'side-sub-3',
          kind: 'local_agent',
          description: 'Rust HTTP 层与安全审查',
          startedAt: NOW - 43_000,
          toolUseId: 'toolu_side_3',
          activity: 'Read',
          activityDetail: '/repo/hardware-eda/src/http.rs',
          toolUses: 4,
          totalTokens: 9400,
          inspectable: true,
        },
      ],
    },
    {
      id: 'other-sess-2',
      tool: 'codex',
      mode: 'structured',
      cwd: '/repo/hardware-eda',
      title: 'DRC 规则矩阵梳理',
      status: 'idle',
      model: 'gpt-5.3-codex',
      externalId: 'ext-other-2',
      createdAt: NOW - 7200_000,
      updatedAt: NOW - 1800_000,
      lastSeq: 4,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
    },
  ];
}

const MAIN_EVENTS: HubEvent[] = [
  { seq: 1, ts: NOW - 120_000, kind: 'user_message', text: '并行验证封装、3D 导出和模板图库，顺便复查 DRC 规则矩阵。' },
  {
    seq: 2,
    ts: NOW - 115_000,
    kind: 'tool_call',
    id: 'toolu_hist_codex',
    name: 'spawn_agent',
    title: 'Verify DRC rule matrix',
    input: { description: 'Verify DRC rule matrix', agentThreadId: 'hist-codex-1', _yiTaskId: 'hist-codex-1' },
    diffs: [],
  },
  {
    seq: 3,
    ts: NOW - 95_000,
    kind: 'tool_result',
    id: 'toolu_hist_codex',
    output: 'DRC matrix verified across 42 rules.',
    isError: false,
  },
  {
    seq: 4,
    ts: NOW - 94_000,
    kind: 'tool_call',
    id: 'toolu_hist_failed',
    name: 'Agent',
    title: 'Run sandbox check',
    input: { prompt: 'Run failing sandbox check', _yiTaskId: 'hist-failed-missing' },
    diffs: [],
  },
  {
    seq: 5,
    ts: NOW - 92_000,
    kind: 'tool_result',
    id: 'toolu_hist_failed',
    output: 'Error: permission denied in sandbox',
    isError: true,
  },
  {
    seq: 6,
    ts: NOW - 90_000,
    kind: 'system',
    text: 'Background task completed: subagent Legacy footprint check',
    detail: { key: 'bgTask.completed', params: { what: 'Legacy footprint check', subagent: true, taskId: 'hist-missing-2' } },
  },
  {
    seq: 7,
    ts: NOW - 60_000,
    kind: 'assistant_text',
    id: 'msg-1',
    text: '已完成 DRC 规则矩阵复查，并在后台并行拉起了 **Footprint / 3D 导出** 与 **Exemplar gallery** 两个子代理以及完整 Python 测试套件。\n\n有三点当前限制：\n- Xpedition 的多单元符号导出暂不支持；Altium 和 PADS 导出正常。\n- 功能分区 IC 的 NC 引脚保持可见，固定类型 NC 引脚继续隐藏。\n- 等两项后台子代理完成后，我会汇总回归测试并交付最终流程。',
  },
  { seq: 8, ts: NOW - 58_000, kind: 'turn_end' },
];

const SIDE_EVENTS: HubEvent[] = [
  { seq: 1, ts: NOW - 90_000, kind: 'user_message', text: '你来评估下主会话重构的rs版本，看下它是否具备上生产的能力' },
  {
    seq: 2,
    ts: NOW - 45_000,
    kind: 'tool_call',
    id: 'toolu_side_1',
    name: 'Agent',
    title: 'Java/Rust 业务等价性审查',
    input: { description: 'Java/Rust 业务等价性审查', prompt: 'Compare Java and Rust business logic parity.', _yiTaskId: 'side-sub-1' },
    diffs: [],
  },
  {
    seq: 3,
    ts: NOW - 44_000,
    kind: 'tool_call',
    id: 'toolu_side_2',
    name: 'Agent',
    title: 'Rust 稳定性与故障模式审查',
    input: { description: 'Rust 稳定性与故障模式审查', prompt: 'Audit Rust failure modes and timeouts.', _yiTaskId: 'side-sub-2' },
    diffs: [],
  },
  {
    seq: 4,
    ts: NOW - 43_000,
    kind: 'tool_call',
    id: 'toolu_side_3',
    name: 'Agent',
    title: 'Rust HTTP 层与安全审查',
    input: { description: 'Rust HTTP 层与安全审查', prompt: 'Audit HTTP layer and security headers.', _yiTaskId: 'side-sub-3' },
    diffs: [],
  },
  {
    seq: 5,
    ts: NOW - 10_000,
    kind: 'assistant_text',
    id: 'side-msg-1',
    text: 'Three review agents are still running in parallel. I will put the combined conclusion together once their results come back.',
  },
  { seq: 6, ts: NOW - 5_000, kind: 'turn_end' },
];

function taskEventsFor(sessionId: string, taskId: string): TaskEventsResponse {
  if (taskId.startsWith('side-sub-')) {
    if (sessionId !== 'side-review-1') {
      return {
        taskId,
        tool: 'claude',
        status: 'unknown',
        description: '',
        missing: true,
        truncated: false,
        events: [],
      };
    }
    const done = finishedTasks.has(taskId);
    const title =
      taskId === 'side-sub-1'
        ? 'Java/Rust 业务等价性审查'
        : taskId === 'side-sub-2'
          ? 'Rust 稳定性与故障模式审查'
          : 'Rust HTTP 层与安全审查';
    return {
      taskId,
      tool: 'claude',
      status: done ? 'completed' : 'running',
      description: title,
      prompt: `Side-chat audit prompt for ${title}`,
      startedAt: NOW - 45_000,
      endedAt: done ? NOW : undefined,
      toolUses: done ? 9 : 7,
      totalTokens: done ? 18400 : 15800,
      missing: false,
      truncated: false,
      source: `subagents/agent-${taskId}.jsonl`,
      events: [
        {
          seq: 1,
          ts: NOW - 30_000,
          kind: 'tool_call',
          id: `${taskId}-c1`,
          name: 'Read',
          title: 'src/parity.rs',
          input: { file_path: 'src/parity.rs' },
          diffs: [],
        },
        { seq: 2, ts: NOW - 28_000, kind: 'tool_result', id: `${taskId}-c1`, output: 'pub fn evaluate_route() -> bool { true }', isError: false },
        ...(done
          ? [{ seq: 3, ts: NOW - 1_000, kind: 'assistant_text' as const, id: `${taskId}-m1`, text: `${title} 完成，未发现阻断性回归。` }]
          : []),
      ],
    };
  }
  if (sessionId !== 'main-sub-1') {
    return {
      taskId,
      tool: 'claude',
      status: 'unknown',
      description: '',
      missing: true,
      truncated: false,
      events: [],
    };
  }
  if (taskId === 'a90b1234') {
    const done = finishedTasks.has(taskId);
    return {
      taskId,
      tool: 'claude',
      status: done ? 'completed' : 'running',
      description: 'Footprint and 3D features',
      prompt:
        'Audit the 3D STEP/VRML exporter across Altium, PADS, and Xpedition outputs.\nConfirm pin-1 markers, silkscreen orientation, and model transforms pass every regression test.',
      startedAt: NOW - 50 * 60_000 - 31_000,
      endedAt: done ? NOW : undefined,
      toolUses: done ? 20 : 18,
      totalTokens: done ? 45100 : 42600,
      missing: false,
      truncated: false,
      source: 'subagents/agent-a90b1234.jsonl',
      events: [
        { seq: 1, ts: NOW - 45_000, kind: 'thinking', id: 'th1', text: 'Checking STEP bounding-box tolerances before running pytest.' },
        {
          seq: 2,
          ts: NOW - 40_000,
          kind: 'tool_call',
          id: 'sub-c1',
          name: 'Read',
          title: 'src/export.py',
          input: { file_path: 'src/export.py' },
          diffs: [],
        },
        { seq: 3, ts: NOW - 39_000, kind: 'tool_result', id: 'sub-c1', output: 'def export_step(board):\n    return True', isError: false },
        {
          seq: 4,
          ts: NOW - 10_000,
          kind: 'tool_call',
          id: 'sub-c2',
          name: 'Bash',
          title: 'pytest tests/test_3d_exporter.py -q',
          input: { command: 'pytest tests/test_3d_exporter.py -q' },
          diffs: [],
        },
        ...(done
          ? [
              { seq: 5, ts: NOW - 2_000, kind: 'tool_result' as const, id: 'sub-c2', output: '14 passed in 3.2s', isError: false },
              { seq: 6, ts: NOW - 1_000, kind: 'assistant_text' as const, id: 'sub-m1', text: 'All 14 3D exporter regression tests passed with zero geometry drift.' },
            ]
          : []),
      ],
    };
  }
  if (taskId === 'b12c5678') {
    return {
      taskId,
      tool: 'claude',
      status: 'running',
      description: 'Exemplar gallery, evidence audit',
      prompt: 'Inspect gallery card thumbnails and verify evidence links.',
      startedAt: NOW - 49 * 60_000 - 50_000,
      toolUses: 9,
      totalTokens: 19200,
      missing: false,
      truncated: false,
      source: 'subagents/agent-b12c5678.jsonl',
      events: [
        {
          seq: 1,
          ts: NOW - 20_000,
          kind: 'tool_call',
          id: 'sub2-c1',
          name: 'Read',
          title: 'src/gallery/render_cards.ts',
          input: { file_path: 'src/gallery/render_cards.ts' },
          diffs: [],
        },
      ],
    };
  }
  if (taskId === 'hist-codex-1') {
    return {
      taskId,
      tool: 'codex',
      status: 'completed',
      description: 'Verify DRC rule matrix',
      startedAt: NOW - 115_000,
      endedAt: NOW - 95_000,
      toolUses: 3,
      totalTokens: 8400,
      missing: false,
      truncated: false,
      source: 'thread:hist-codex-1',
      events: [
        {
          seq: 1,
          ts: NOW - 110_000,
          kind: 'tool_call',
          id: 'agy-sub:hist-codex-1:0:0',
          name: 'shell',
          title: 'python scripts/verify_drc.py',
          input: { command: 'python scripts/verify_drc.py' },
          diffs: [],
        },
        { seq: 2, ts: NOW - 98_000, kind: 'tool_result', id: 'agy-sub:hist-codex-1:0:0', output: '42/42 DRC rules verified.', isError: false },
        {
          seq: 3,
          ts: NOW - 97_500,
          kind: 'tool_call',
          id: 'agy-sub:hist-codex-1:1:0',
          name: 'invoke_subagent',
          title: 'Nested Helper',
          input: { Role: 'Nested Helper', Prompt: 'Check nested rule', _yiTaskId: 'grandchild-1' },
          diffs: [],
        },
        { seq: 4, ts: NOW - 97_000, kind: 'tool_result', id: 'agy-sub:hist-codex-1:1:0', output: 'Nested helper finished.', isError: false },
        {
          seq: 5,
          ts: NOW - 96_500,
          kind: 'tool_call',
          id: 'agy-sub:hist-codex-1:2:0',
          name: 'send_message',
          title: 'send_message',
          input: { Recipient: 'ext-main-1', Message: 'DRC rule matrix summary sent back to parent.' },
          diffs: [],
        },
        { seq: 6, ts: NOW - 96_200, kind: 'tool_result', id: 'agy-sub:hist-codex-1:2:0', output: 'Message sent to "ext-main-1".', isError: false },
        { seq: 7, ts: NOW - 96_000, kind: 'assistant_text', id: 'cx-m1', text: 'DRC rule matrix verified cleanly across Altium, PADS, and Xpedition.' },
      ],
    };
  }
  if (taskId === 'hist-failed-missing') {
    return {
      taskId,
      tool: 'claude',
      status: 'failed',
      description: 'Run sandbox check',
      missing: true,
      truncated: false,
      events: [],
    };
  }
  return {
    taskId,
    tool: 'claude',
    status: 'completed',
    description: 'Legacy footprint check',
    missing: true,
    truncated: false,
    events: [],
  };
}

let currentSessions = makeInitialSessions();
let mainEvents: HubEvent[] = [...MAIN_EVENTS];

class FixtureSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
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
    const cmd = req.cmd as string;
    const args = (req.args ?? {}) as Record<string, unknown>;
    let result: unknown = { ok: true };

    if (cmd === 'rpc') {
      const method = String(args.method ?? '');
      const params = (args.params ?? {}) as Record<string, unknown>;
      calls.push({ method, params });

      if (method === 'session.subscribe') {
        const info = currentSessions.find((s) => s.id === params.sessionId) ?? currentSessions[0];
        const events = info.id === 'main-sub-1' ? mainEvents : info.id === 'side-review-1' ? SIDE_EVENTS : [];
        result = { info, events, hasMore: false, reset: true };
      } else if (method === 'session.unsubscribe') {
        result = { ok: true };
      } else if (method === 'session.userMessages') {
        const sid = String(params.sessionId ?? 'main-sub-1');
        const src = sid === 'side-review-1' ? SIDE_EVENTS : MAIN_EVENTS;
        const first = src[0];
        result = { messages: [{ seq: 1, ts: first.ts, text: first.kind === 'user_message' ? first.text : '' }] };
      } else if (method === 'session.statusLine') {
        result = { branch: 'feat/3d-exporter', dirty: true, ahead: 1, behind: 0, trusted: true };
      } else if (method === 'session.taskEvents') {
        result = taskEventsFor(String(params.sessionId ?? ''), String(params.taskId ?? ''));
      } else if (method === 'fs.read') {
        const p = String(params.path ?? '');
        if (p === '/tmp/bash_99.output') {
          result = { path: p, content: 'collected 38 items\n38 passed in 14.2s\n', binary: false, truncated: false, size: 42, modified: NOW };
        } else {
          result = {
            path: p || '/repo/hardware-eda/src/export.py',
            content: 'def export_step(board):\n    return board.to_step()\n',
            binary: false,
            truncated: false,
            size: 52,
            modified: NOW,
          };
        }
      } else if (method === 'fs.list') {
        result = {
          path: String(params.path ?? '/repo/hardware-eda'),
          entries: [{ name: 'src', path: '/repo/hardware-eda/src', dir: true, size: 0, modified: NOW }],
        };
      } else if (method === 'git.status') {
        result = { repo: '/repo/hardware-eda', branch: 'feat/3d-exporter', changes: [], ahead: 1, behind: 0 };
      } else if (method === 'git.worktrees') {
        result = { worktrees: [] };
      } else if (method === 'tools.commands') {
        result = { commands: [] };
      } else if (method === 'tools.models') {
        result = { models: [] };
      } else if (method === 'tools.accounts.list') {
        result = { accounts: [], active: null };
      } else if (method === 'session.stopTask') {
        result = { ok: true };
      } else if (method === 'session.list') {
        result = { sessions: currentSessions };
      }
    } else if (cmd === 'hosts_list') {
      result = [];
    } else if (cmd === 'settings_get') {
      result = {};
    }

    const respond = () => {
      this.onmessage?.({ data: JSON.stringify({ id: req.id, result }) });
    };
    if (cmd === 'rpc' && String(args.method ?? '') === 'fs.list' && DELAY_FS_LIST > 0) {
      setTimeout(respond, DELAY_FS_LIST);
    } else {
      queueMicrotask(respond);
    }
  }
}

function resetFixture() {
  calls.length = 0;
  finishedTasks.clear();
  currentSessions = makeInitialSessions();
  const wantPanelOpen = query.get('panel') === 'open';
  localStorage.setItem('file-panel-local::main-sub-1', JSON.stringify(wantPanelOpen));
  localStorage.setItem('file-panel-local::other-sess-2', JSON.stringify(wantPanelOpen));
  localStorage.setItem(
    'wp-open-local::main-sub-1::/repo/hardware-eda',
    JSON.stringify({ tabs: ['/repo/hardware-eda/src/export.py'], current: '/repo/hardware-eda/src/export.py' }),
  );
  localStorage.setItem(
    'wp-open-local::other-sess-2::/repo/hardware-eda',
    JSON.stringify({ tabs: ['/repo/hardware-eda/src/drc.py'], current: '/repo/hardware-eda/src/drc.py' }),
  );
  localStorage.setItem('wp-tree-local::main-sub-1', JSON.stringify(false));
  localStorage.setItem('wp-tree-local::other-sess-2', JSON.stringify(false));
  localStorage.setItem('file-panel-w', JSON.stringify(540));

  setState({
    hosts: [
      {
        config: { id: 'local', name: 'local', kind: 'local' },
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
    sessions: { local: currentSessions },
    view: { kind: 'session', hostId: 'local', sessionId: 'main-sub-1' },
  });
}

resetFixture();
setLangPref(query.get('lang') === 'en' ? 'en' : 'zh');
setTheme(query.get('theme') === 'dark' ? 'dark' : 'light');

Object.assign(window, {
  WebSocket: FixtureSocket,
  fixtureCalls: calls,
  fixtureBack: handleBack,
  fixtureSetTheme: setTheme,
  fixtureSetLang: setLangPref,
  fixtureFinishLiveSubagent: (taskId: string, sessionId = 'main-sub-1') => {
    finishedTasks.add(taskId);
    currentSessions = currentSessions.map((x) =>
      x.id === sessionId
        ? { ...x, backgroundTasks: (x.backgroundTasks ?? []).filter((b) => b.id !== taskId) }
        : x,
    );
    setState((s) => ({
      sessions: {
        ...s.sessions,
        local: currentSessions,
      },
    }));
  },
  fixtureOpenSideChat: (sideSessionId = 'side-review-1') => {
    openFileInPanel('local', 'main-sub-1', `side:${sideSessionId}`);
  },
  fixtureDeleteSession: (sessionId: string) => {
    currentSessions = currentSessions.filter((x) => x.id !== sessionId);
    setState((s) => ({
      sessions: {
        ...s.sessions,
        local: currentSessions,
      },
    }));
  },
  fixtureShowPlan: () => {
    mainEvents = [
      ...MAIN_EVENTS,
      {
        seq: 9,
        ts: Date.now(),
        kind: 'plan',
        entries: [
          { content: 'Verify footprint pin-1 orientation', status: 'completed' },
          { content: 'Run STEP/VRML regression suite', status: 'in_progress' },
          { content: 'Audit exemplar gallery cards', status: 'pending' },
        ],
      },
    ];
    return loadSession('local', 'main-sub-1', true);
  },
});

createRoot(document.getElementById('root')!).render(<App />);
