import { createRoot } from 'react-dom/client';
import { App } from '../src/App';
import { setLangPref } from '../src/i18n';
import { recordChange } from '../src/overview';
import { navigate, setState, type HostEntry } from '../src/store';
import type { SessionInfo, ToolInfo, ToolQuotasGroup } from '../src/types';
import '../src/styles.css';

const query = new URLSearchParams(location.search);
const withAttn = query.has('attn');
const initialPage = query.get('page') || 'home';

const rpcLog: { method: string; hostId?: string; params?: unknown }[] = [];
Object.assign(window, { __RPC_LOG__: rpcLog });

const now = Date.now();
const mins = (m: number) => now - m * 60_000;
const hours = (h: number) => now + h * 3600_000;

const localTools: ToolInfo[] = [
  { kind: 'antigravity', available: true, path: 'C:\\Users\\demo\\.antigravity\\bin\\agy.exe', version: '0.9.12', structured: true, accountCount: 1, activeAccountLabel: 'alice@example.com' },
  { kind: 'codex', available: true, path: 'C:\\Users\\demo\\codex.cmd', version: '0.160.1', structured: true, accountCount: 3, activeAccountLabel: 'bob@example.com' },
  { kind: 'codebuddy', available: true, path: 'C:\\Users\\demo\\codebuddy.cmd', version: '1.2.0', structured: true, accountCount: 2, activeAccountLabel: 'demo-user' },
  { kind: 'cursor', available: true, path: 'C:\\Users\\demo\\cursor-agent.cmd', version: '1.4.2', structured: true, accountCount: 2, activeAccountLabel: 'pro@example.dev' },
  { kind: 'claude', available: true, path: 'C:\\Users\\demo\\claude.exe', version: '2.1.3', structured: true },
  { kind: 'shell', available: true, path: 'pwsh.exe', version: '7.4', structured: false },
];

const remoteTools: ToolInfo[] = [
  { kind: 'codex', available: true, path: '/usr/local/bin/codex', version: '0.160.1', structured: true, accountCount: 3, activeAccountLabel: 'bob@example.com' },
  { kind: 'antigravity', available: true, path: '/usr/local/bin/agy', version: '0.9.12', structured: true, accountCount: 1, activeAccountLabel: 'alice@example.com' },
  { kind: 'codebuddy', available: true, path: '/usr/local/bin/codebuddy', version: '1.2.0', structured: true, accountCount: 2, activeAccountLabel: 'demo-user' },
  { kind: 'cursor', available: true, path: '/usr/local/bin/cursor-agent', version: '1.4.2', structured: true, accountCount: 2, activeAccountLabel: 'pro@example.dev' },
  { kind: 'claude', available: true, path: '/usr/local/bin/claude', version: '2.1.3', structured: true },
  { kind: 'shell', available: true, path: '/bin/bash', version: '5.2', structured: false },
];

const hosts: HostEntry[] = [
  {
    config: { id: 'local', name: '本机', kind: 'local', autoConnect: true, installService: true, relayShare: false },
    status: {
      status: 'connected',
      clientVersion: '0.9.3',
      hello: { hostName: '本机', os: 'windows', arch: 'x86_64', home: 'C:\\Users\\demo', daemonVersion: '0.9.3', tools: localTools },
    },
  },
  {
    config: {
      id: 'dev-box',
      name: 'dev-box',
      kind: 'ssh',
      ssh: { host: '10.0.1.10', port: 22, user: 'demo', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' },
      autoConnect: true,
      installService: true,
      relayShare: false,
    },
    status: {
      status: 'connected',
      clientVersion: '0.9.3',
      hello: { hostName: 'dev-box', os: 'linux', arch: 'x86_64', home: '/home/demo', daemonVersion: '0.9.3', tools: remoteTools },
    },
  },
];

const zeroUsage = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0 };

const remoteSessions: SessionInfo[] = [
  ...(withAttn
    ? [
        {
          id: 's-attn-1',
          tool: 'claude' as const,
          mode: 'structured' as const,
          cwd: '/workspace/demo-console',
          title: '帮我把发布脚本里的构建参数检查一下',
          status: 'running' as const,
          createdAt: mins(12),
          updatedAt: mins(1),
          pendingPermissions: 1,
          pending: {
            requestId: 'req-1',
            title: 'Run shell command',
            detail: 'cargo test --workspace --no-fail-fast',
            detailKind: 'command' as const,
            at: mins(1),
            options: [
              { id: 'allow-once', label: 'Allow once', kind: 'allow_once' },
              { id: 'reject-once', label: 'Reject', kind: 'reject_once' },
            ],
          },
          usage: zeroUsage,
          model: 'claude-opus-5.5',
          permissionMode: 'default',
        } satisfies SessionInfo,
      ]
    : []),
  {
    id: 's-run-1',
    tool: 'codebuddy',
    mode: 'structured',
    cwd: '/workspace/demo-console',
    title: '构建最新桌面端安装包并验证产物',
    status: 'running',
    createdAt: mins(5),
    updatedAt: mins(0.5),
    pendingPermissions: 0,
    usage: { inputTokens: 24_000, outputTokens: 3200, cacheReadTokens: 180_000, cacheWriteTokens: 0, costUsd: 0 },
    model: 'claude-opus-5.5',
    permissionMode: 'bypassPermissions',
    contextPercent: 6,
    turn: {
      startedAt: mins(0.4),
      filesChanged: 0,
      activity: { name: 'Bash', title: 'cd /workspace/demo-console && cargo build --release' },
    },
  },
  {
    id: 's-run-2',
    tool: 'antigravity',
    mode: 'structured',
    cwd: '/home/demo/.yi-console/worktrees/demo-console',
    title: '优化配额与总览布局并补充回归测试',
    status: 'running',
    createdAt: mins(10),
    updatedAt: mins(0.2),
    pendingPermissions: 0,
    usage: { inputTokens: 48_000, outputTokens: 8900, cacheReadTokens: 210_000, cacheWriteTokens: 0, costUsd: 0 },
    model: 'gemini-4-neon',
    permissionMode: 'bypassPermissions',
    contextPercent: 6,
    turn: {
      startedAt: mins(2.5),
      filesChanged: 2,
      activity: { name: 'update_steps', title: 'Run update_steps' },
    },
  },
  {
    id: 's-idle-1',
    tool: 'antigravity',
    mode: 'structured',
    cwd: '/workspace/demo-console',
    title: '检查设置页中的主机管理与同步逻辑',
    status: 'idle',
    createdAt: mins(40),
    updatedAt: mins(4),
    pendingPermissions: 0,
    usage: zeroUsage,
  },
  {
    id: 's-idle-2',
    tool: 'antigravity',
    mode: 'structured',
    cwd: '/workspace/demo-console',
    title: '梳理前端双语国际化文案键名',
    status: 'idle',
    createdAt: mins(90),
    updatedAt: mins(21),
    pendingPermissions: 0,
    usage: zeroUsage,
  },
];

const localSessions: SessionInfo[] = [
  {
    id: 's-rev-1',
    tool: 'antigravity',
    mode: 'structured',
    cwd: 'D:\\projects\\demo-media',
    title: '分析视频转码任务的内存峰值问题',
    status: 'idle',
    createdAt: mins(20),
    updatedAt: mins(3),
    pendingPermissions: 0,
    usage: zeroUsage,
    turn: { startedAt: mins(4), endedAt: now + 500, filesChanged: 0 },
  },
  {
    id: 's-rev-2',
    tool: 'cursor',
    mode: 'structured',
    cwd: 'D:\\projects\\notes',
    title: '整理周末徒步行程与装备清单',
    status: 'idle',
    createdAt: mins(250),
    updatedAt: mins(240),
    pendingPermissions: 0,
    usage: zeroUsage,
    turn: { startedAt: mins(241), endedAt: now + 200, filesChanged: 2 },
  },
  {
    id: 's-idle-3',
    tool: 'codex',
    mode: 'structured',
    cwd: 'D:\\projects\\demo-gateway',
    title: '从请求 header 截取 Authorization 做鉴权校验',
    status: 'idle',
    createdAt: mins(120),
    updatedAt: mins(15),
    pendingPermissions: 0,
    usage: zeroUsage,
  },
  {
    id: 's-idle-4',
    tool: 'cursor',
    mode: 'structured',
    cwd: 'D:\\projects\\demo-notes',
    title: '排查测试环境容器 OOM 告警',
    status: 'idle',
    createdAt: mins(200),
    updatedAt: mins(130),
    pendingPermissions: 0,
    usage: zeroUsage,
  },
];

const quotaGroupsByTool: Record<string, ToolQuotasGroup> = {
  antigravity: {
    tool: 'antigravity',
    oauthIsolation: 'hostActive',
    activeAccountId: 'agy-1',
    accounts: [
      {
        accountId: 'agy-1',
        label: 'alice@example.com',
        authKind: 'oauth',
        isolation: 'hostActive',
        active: true,
        quota: {
          tool: 'antigravity',
          account: { email: 'alice@example.com' },
          fetchedAt: mins(2),
          windows: [
            { label: 'Gemini 5-hour', labelKey: 'quota.groupFiveHour', labelParams: { group: 'Gemini' }, usedPercent: 18, resetsAt: hours(3.2) },
            { label: 'Gemini Weekly', labelKey: 'quota.groupWeekly', labelParams: { group: 'Gemini' }, usedPercent: 42, resetsAt: hours(72) },
            { label: 'Claude / GPT 5-hour', labelKey: 'quota.groupFiveHour', labelParams: { group: 'Claude / GPT' }, usedPercent: 76, resetsAt: hours(0.85) },
            { label: 'Claude / GPT Weekly', labelKey: 'quota.groupWeekly', labelParams: { group: 'Claude / GPT' }, usedPercent: 54, resetsAt: hours(72) },
          ],
        },
      },
    ],
  },
  codex: {
    tool: 'codex',
    oauthIsolation: 'isolated',
    activeAccountId: 'cx-def',
    accounts: [
      {
        accountId: 'cx-api',
        label: 'codex (api-demo)',
        authKind: 'apiKey',
        isolation: 'isolated',
        active: false,
        quota: {
          tool: 'codex',
          fetchedAt: mins(2),
          windows: [],
          note: 'API key pay-as-you-go (no fixed subscription cycle quota)',
          noteDetail: { key: 'quota.apiKeyBillingNote' },
        },
      },
      {
        accountId: 'cx-def',
        label: 'bob@example.com',
        authKind: 'oauth',
        isolation: 'isolated',
        active: true,
        quota: {
          tool: 'codex',
          account: { email: 'bob@example.com', plan: 'Plus' },
          fetchedAt: mins(2),
          windows: [
            { label: '5-hour', labelKey: 'quota.fiveHour', usedPercent: 0, resetsAt: hours(4.35) },
            { label: 'Weekly', labelKey: 'quota.weekly', usedPercent: 37, resetsAt: hours(90) },
          ],
        },
      },
      {
        accountId: 'cx-pro',
        label: 'alice@example.com',
        authKind: 'oauth',
        isolation: 'isolated',
        active: false,
        quota: {
          tool: 'codex',
          account: { email: 'alice@example.com', plan: 'Pro' },
          fetchedAt: mins(2),
          windows: [
            { label: '5-hour', labelKey: 'quota.fiveHour', usedPercent: 64, resetsAt: hours(1.1) },
            { label: 'Weekly', labelKey: 'quota.weekly', usedPercent: 92, resetsAt: hours(30) },
          ],
        },
      },
    ],
  },
  codebuddy: {
    tool: 'codebuddy',
    oauthIsolation: 'hostActive',
    activeAccountId: 'cb-1',
    accounts: [
      {
        accountId: 'cb-1',
        label: 'demo-user',
        authKind: 'oauth',
        isolation: 'hostActive',
        active: true,
        quota: {
          tool: 'codebuddy',
          fetchedAt: mins(2),
          windows: [
            { label: 'Enterprise Shared Quota', labelKey: 'quota.enterpriseSharedQuota', usedPercent: 25, detail: '1,250 / 5,000', resetsAt: hours(240) },
            { label: 'Personal Bonus Credits', labelKey: 'quota.personalBonusCredits', usedPercent: null, detail: 'Used 320, unlimited', detailI18n: { key: 'quota.usedUnlimited', params: { used: '320' } } },
          ],
        },
      },
      {
        accountId: 'cb-2',
        label: 'demo-backup',
        authKind: 'oauth',
        isolation: 'hostActive',
        active: false,
        quota: {
          tool: 'codebuddy',
          fetchedAt: mins(2),
          windows: [],
          note: 'Host-active account: activate to probe or click "Check all account quotas"',
          noteDetail: { key: 'quota.hostActiveInactiveNote' },
        },
      },
    ],
  },
  cursor: {
    tool: 'cursor',
    oauthIsolation: 'hostActive',
    activeAccountId: 'cur-1',
    accounts: [
      {
        accountId: 'cur-1',
        label: 'pro@example.dev',
        authKind: 'oauth',
        isolation: 'hostActive',
        active: true,
        quota: {
          tool: 'cursor',
          account: { email: 'pro@example.dev', plan: 'Pro' },
          fetchedAt: mins(2),
          windows: [{ label: 'Auto Models', labelKey: 'quota.autoModels', usedPercent: 12, resetsAt: hours(180) }],
        },
      },
      {
        accountId: 'cur-2',
        label: 'team@example.dev',
        authKind: 'oauth',
        isolation: 'hostActive',
        active: false,
        quota: {
          tool: 'cursor',
          account: { email: 'team@example.dev', plan: 'Business' },
          fetchedAt: mins(2),
          windows: [{ label: 'Auto Models', labelKey: 'quota.autoModels', usedPercent: 48, resetsAt: hours(180) }],
        },
      },
    ],
  },
  claude: {
    tool: 'claude',
    oauthIsolation: 'isolated',
    accounts: [],
    nativeQuota: {
      tool: 'claude',
      fetchedAt: mins(2),
      windows: [],
      note: 'No subscription quota information for this account (e.g. API key billing)',
      noteDetail: { key: 'quota.noSubscriptionQuota' },
    },
  },
};

function makeDailyStats() {
  const daily = [];
  const weights = [380, 520, 310, 640, 470, 810, 746];
  for (let i = 0; i < 7; i++) {
    const d = new Date(Date.now() - (6 - i) * 86400_000);
    const day = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
    const totalM = weights[i] * 1_000_000;
    daily.push({
      day,
      tool: 'antigravity',
      usage: {
        inputTokens: Math.round(totalM * 0.05),
        outputTokens: Math.round(totalM * 0.02),
        cacheReadTokens: Math.round(totalM * 0.93),
        cacheWriteTokens: 0,
        costUsd: 0,
      },
    });
  }
  return {
    fromLogs: true,
    days: 7,
    sessions: 42,
    messages: 618,
    daily,
    totals: {
      antigravity: { inputTokens: 190_000_000, outputTokens: 78_000_000, cacheReadTokens: 3_660_000_000, cacheWriteTokens: 0, costUsd: 0 },
    },
    models: {
      antigravity: { 'gemini-4-neon': 2_470_000_000 },
      claude: { 'claude-opus-5.5': 1_458_000_000 },
    },
    projects: [],
  };
}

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
    const cmd = req.cmd;
    let result: unknown = null;
    if (cmd === 'rpc') {
      const { hostId, method, params } = req.args;
      rpcLog.push({ method, hostId, params });
      if (method === 'agents.quotas' || method === 'tools.quotas') {
        const tool = (params?.agent ?? params?.tool) as string | undefined;
        result = { tools: tool && quotaGroupsByTool[tool] ? [quotaGroupsByTool[tool]] : Object.values(quotaGroupsByTool) };
      } else if (method === 'stats.usage') {
        result = hostId === 'local' ? makeDailyStats() : { fromLogs: true, days: 7, sessions: 0, messages: 0, daily: [], totals: {}, models: {}, projects: [] };
      } else if (method === 'git.status') {
        const cwd = String(params?.cwd ?? '');
        if (cwd.includes('demo-console')) result = { branch: 'main', ahead: 9, behind: 0, changed: 0 };
        else if (cwd.includes('demo-media')) result = { branch: 'feature-video-codec', ahead: 0, behind: 0, changed: 2 };
        else if (cwd.includes('demo-gateway')) result = { branch: 'feature-auth-header', ahead: 0, behind: 0, changed: 6 };
        else if (cwd.includes('demo-notes')) result = { branch: 'feature-readonly-view', ahead: 0, behind: 0, changed: 0 };
        else result = null;
      } else if (method === 'session.permission') {
        result = { ok: true };
      } else if (method === 'agents.models' || method === 'tools.models') {
        result = [{ id: 'gemini-4-neon', label: 'Gemini 4 Neon', isDefault: true }];
      } else if (method === 'agents.modelConfig' || method === 'tools.modelConfig' || method === 'browser.profiles.list' || method === 'fs.roots') {
        result = [];
      } else if (method === 'agents.accounts.list' || method === 'tools.accounts.list') {
        result = {
          tools: [
            {
              tool: 'antigravity',
              oauthIsolation: 'hostActive',
              supportsInteractiveLogin: true,
              supportsDeviceAuth: false,
              autoFailover: false,
              accounts: [
                {
                  id: 'agy-1',
                  label: 'alice@example.com',
                  authKind: 'oauth',
                  active: true,
                  state: 'ready',
                  allowAutoFailover: false,
                  inUseSessions: 0,
                  identity: { email: 'alice@example.com' },
                },
              ],
            },
            {
              tool: 'codex',
              oauthIsolation: 'isolated',
              supportsInteractiveLogin: true,
              supportsDeviceAuth: true,
              autoFailover: true,
              accounts: [
                {
                  id: 'cx-def',
                  label: 'bob@example.com',
                  authKind: 'oauth',
                  active: true,
                  state: 'ready',
                  allowAutoFailover: true,
                  inUseSessions: 0,
                  identity: { email: 'bob@example.com', plan: 'Plus' },
                },
              ],
            },
          ],
          logins: [],
        };
      } else if (method === 'fs.list') {
        result = { path: 'D:\\projects\\demo-media', parent: 'D:\\projects', entries: [] };
      } else {
        result = {};
      }
    } else {
      rpcLog.push({ method: cmd, params: req.args });
      if (cmd === 'hosts.list') result = { hosts, localSupported: true };
      else if (cmd === 'bots.list') result = { supported: false, bots: [] };
      else if (cmd === 'client.getSettings') result = { proxy: { mode: 'auto', url: '' }, notify: { enabled: true, onTurnEnd: true, onPermission: true, when: 'away', showPreview: true } };
      else result = [];
    }
    setTimeout(() => this.onmessage?.({ data: JSON.stringify({ id: req.id, result }) }));
  }
}

Object.assign(window, { WebSocket: FixtureSocket });
localStorage.setItem('ov-ws-tab', JSON.stringify('projects'));
localStorage.setItem('ns-stats-open', JSON.stringify(true));
localStorage.setItem('last-tool', JSON.stringify('antigravity'));
setLangPref(query.get('lang') === 'en' ? 'en' : 'zh');
document.documentElement.dataset.theme = query.has('dark') ? 'dark' : 'light';

setState({
  hosts,
  hostsLoaded: true,
  sessions: { local: localSessions, 'dev-box': remoteSessions },
  transport: 'open',
});

// Seed an activity feed entry for testing the Activity tab
recordChange('local', { ...localSessions[0], status: 'running', turn: { startedAt: mins(4), filesChanged: 0 } }, localSessions[0]);

if (initialPage === 'new') navigate({ kind: 'new', hostId: 'local' });
else navigate({ kind: 'home' });

createRoot(document.getElementById('root')!).render(<App />);
