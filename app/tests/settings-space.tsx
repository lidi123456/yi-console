import { createRoot } from 'react-dom/client';
import { App } from '../src/App';
import { setLangPref } from '../src/i18n';
import { navigate, openSettings, setState, type HostEntry, type SettingsSection } from '../src/store';
import type { DaemonSettings, ToolInfo } from '../src/types';
import '../src/styles.css';

const query = new URLSearchParams(location.search);
const initialSection = (query.get('section') as SettingsSection) || 'sessions';
const initialHost = query.get('host') || 'local';

const rpcLog: { method: string; hostId?: string; params?: unknown }[] = [];
Object.assign(window, { __RPC_LOG__: rpcLog });

const localTools: ToolInfo[] = [
  { kind: 'claude', available: true, path: 'C:\\Users\\demo\\.local\\bin\\claude.exe', version: '2.1.3 (Claude Code)', structured: true, accountCount: 3, activeAccountLabel: 'work@company.com' },
  { kind: 'codex', available: true, path: 'C:\\Users\\demo\\AppData\\Roaming\\npm\\codex.cmd', version: 'codex-cli 0.160.1', structured: true, accountCount: 2, activeAccountLabel: 'API Key · azure' },
  { kind: 'cursor', available: true, path: 'C:\\Users\\demo\\.local\\bin\\cursor-agent.cmd', version: '1.4.2', structured: true },
  { kind: 'antigravity', available: true, path: 'C:\\Users\\demo\\.antigravity\\bin\\agy.exe', version: '0.9.12', structured: true, accountCount: 1, activeAccountLabel: 'dev@example.com' },
  { kind: 'kiro', available: false, path: null, version: null, structured: true },
  { kind: 'qoder', available: false, path: null, version: null, structured: true },
  { kind: 'codebuddy', available: false, path: null, version: null, structured: true },
  { kind: 'shell', available: true, path: 'pwsh.exe', version: '7.4', structured: false },
];

const devTools: ToolInfo[] = [
  { kind: 'claude', available: true, path: '/home/dev/.local/bin/claude', version: '2.1.3 (Claude Code)', structured: true, accountCount: 2, activeAccountLabel: 'work@company.com' },
  { kind: 'codex', available: true, path: '/usr/local/bin/codex', version: 'codex-cli 0.160.1', structured: true },
  { kind: 'cursor', available: true, path: '/home/dev/.local/bin/cursor-agent', version: '1.4.2', structured: true },
  { kind: 'shell', available: true, path: '/bin/zsh', version: '5.9', structured: false },
];

const hosts: HostEntry[] = [
  {
    config: { id: 'local', name: '本机', kind: 'local', autoConnect: true, installService: true, relayShare: true },
    status: {
      status: 'connected',
      clientVersion: '0.9.3',
      hello: { hostName: '本机', os: 'windows', arch: 'x86_64', daemonVersion: '0.9.3', tools: localTools },
    },
  },
  {
    config: {
      id: 'dev',
      name: 'dev-server',
      kind: 'ssh',
      ssh: { host: '10.0.3.21', port: 22, user: 'root', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' },
      autoConnect: true,
      installService: true,
      relayShare: true,
    },
    status: {
      status: 'connected',
      clientVersion: '0.9.3',
      versionMismatch: true,
      hello: { hostName: 'dev-server', os: 'linux', arch: 'x86_64', daemonVersion: '0.9.2', tools: devTools },
    },
  },
  {
    config: {
      id: 'gpu',
      name: 'gpu-box',
      kind: 'ssh',
      ssh: { host: '10.0.4.8', port: 22, user: 'ubuntu', auth: 'key', keyPath: '~/.ssh/id_ed25519_gpu', keyText: '', passphrase: '', password: '', jumpHostId: 'dev' },
      autoConnect: false,
      installService: true,
      relayShare: true,
    },
    status: {
      status: 'error',
      code: 'HOSTKEY_UNKNOWN',
      error: 'HOSTKEY_UNKNOWN:SHA256:9xK2vR8mQ4tN7wZ1pL4aE6cH0bY3dF5gJ',
    },
  },
];

const settingsByHost: Record<string, DaemonSettings> = {
  local: {
    tools: {},
    idleReleaseMinutes: 30,
    maxLiveProcesses: 5,
    terminalTmux: true,
    autoResume: true,
    autoResumeMaxHits: 3,
    worktreeRoot: '',
    worktreeAutoRename: true,
    sessionAutoRename: true,
    allowAiSessionRename: true,
    allowAiWorktreeRename: true,
    memory: { enabled: true, writePolicy: 'direct' },
    browser: { ignoreHttpsErrors: true, hiDpi: true, deniedActions: ['eval', 'upload'] },
    mcpServers: [
      { name: 'postgres-readonly', enabled: true, transport: 'stdio', command: 'npx', args: ['-y', '@modelcontextprotocol/server-postgres'], env: {}, url: '', headers: {}, tools: [] },
    ],
    snippets: [
      { name: 'review', text: '帮我 review 这次的改动：指出 bug、边界情况和可以简化的地方。' },
      { name: 'test', text: '给刚才改动的代码补上单元测试并运行。' },
    ],
    statusLine: { items: ['model', 'context', 'branch', 'tokens', 'cost'], template: '', command: '', useClaude: true },
  },
  dev: {
    tools: { claude: { command: '', extraArgs: ['--verbose'] } },
    idleReleaseMinutes: 60,
    maxLiveProcesses: 8,
    terminalTmux: true,
    autoResume: true,
    autoResumeMaxHits: 5,
    worktreeRoot: '/data/worktrees',
    worktreeAutoRename: true,
    worktreeNamingPrompt: 'Use feat/<slug> or fix/<slug>',
    memory: { enabled: true, writePolicy: 'confirm' },
    browser: { deniedActions: ['eval'] },
    mcpServers: [],
    snippets: [],
    statusLine: { items: ['model', 'branch', 'cost'], template: '', command: '', useClaude: true },
  },
};

let clientSettings = {
  proxy: { mode: 'auto', url: '' },
  notify: { enabled: true, onTurnEnd: true, onPermission: true, when: 'away' as const, showPreview: true },
};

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
      if (method === 'settings.get') result = settingsByHost[hostId] ?? settingsByHost.local;
      else if (method === 'settings.set') {
        settingsByHost[hostId] = { ...(settingsByHost[hostId] ?? settingsByHost.local), ...params };
        result = settingsByHost[hostId];
      } else if (method === 'tools.detect') {
        result = hostId === 'dev' ? devTools : localTools;
      } else if (method === 'tools.latest') {
        result = {
          tools: {
            claude: { latest: '2.1.7', canUpdate: true, via: 'npm' },
            codex: { latest: '0.160.1', canUpdate: true, via: 'npm' },
            cursor: { latest: '1.5.0', canUpdate: true },
            antigravity: { latest: '0.9.12', canUpdate: true },
          },
          jobs: {
            claude: { running: false, ok: true, from: '2.1.0', to: '2.1.3', finishedAt: Date.now() - 3600_000, output: ['$ npm update -g @anthropic-ai/claude-code', 'changed 1 package in 3.8s'] },
          },
        };
      } else if (method === 'tools.update') {
        result = { ok: true };
      } else if (method === 'relay.pairing') {
        result = { configured: true, enabled: true, online: true, url: 'wss://relay.example.com', deviceId: 'dev_8f3a29c1' };
      } else if (method === 'relay.clients') {
        result = [
          { id: 'c1', name: 'Pixel 8', createdAt: 1700000000, lastSeen: Math.floor(Date.now() / 1000) - 20, online: true },
          { id: 'c2', name: 'MacBook Pro', createdAt: 1700000000, lastSeen: Math.floor(Date.now() / 1000) - 7200, online: false },
        ];
      } else if (method === 'relay.pairStart') {
        result = { uri: 'yiconsole://pair?r=wss%3A%2F%2Frelay.example.com&t=demo123', expiresAt: Math.floor(Date.now() / 1000) + 300 };
      } else if (method === 'memory.list') {
        result = {
          settings: { enabled: true, writePolicy: 'confirm' },
          global: [
            { scope: 'global', id: 'git-commit-style', title: 'Commit 与 PR 约定', description: '提交代码或撰写 PR 说明前阅读', mode: 'on-demand', tags: ['git', 'workflow'], size: 612, updatedAt: Date.now() },
          ],
          project: [],
          projects: [
            { key: 'yi-console', displayName: 'yi-console', rootPath: '/home/demo/yi-console', count: 2 },
            { key: 'api-gateway', displayName: 'api-gateway', rootPath: '/home/demo/api-gateway', count: 1 },
          ],
          resolvedProject: { key: 'yi-console', displayName: 'yi-console', rootPath: '/home/demo/yi-console', count: 2 },
          byProject: {
            'yi-console': [
              { scope: 'project', projectKey: 'yi-console', id: 'windows-build-e2e', title: 'Windows 编译与增量同步红线', description: '本项目的编译、构建与 E2E 测试统一在 Windows 机器上进行，单包不超过 ~200 KB。', mode: 'always', tags: ['windows', 'build', 'e2e'], size: 286, updatedAt: Date.now() },
              { scope: 'project', projectKey: 'yi-console', id: 'relay-ops', title: 'Relay 中继联调与端口转发约定', description: '排查远程主机中继断流或升级协议时阅读。', mode: 'on-demand', tags: ['relay', 'network'], size: 1420, updatedAt: Date.now() },
            ],
            'api-gateway': [
              { scope: 'project', projectKey: 'api-gateway', id: 'rate-limit', title: '网关限流配置', description: '修改网关限流规则前阅读', mode: 'on-demand', tags: ['ops'], size: 512, updatedAt: Date.now() },
            ],
          },
          pending: [
            {
              pendingId: 'p1',
              action: 'save',
              scope: 'project',
              projectKey: 'yi-console',
              projectName: 'yi-console',
              id: 'e2e-shots-rule',
              title: 'Windows E2E 截图输出规范',
              description: 'Playwright 截图统一放到 Windows 下载目录',
              mode: 'on-demand',
              tags: ['e2e'],
              content: 'Playwright E2E 截图统一同步至 %USERPROFILE%\\Downloads。',
              createdAt: Date.now(),
            },
          ],
        };
      } else if (method === 'ports.list') {
        result = {
          ports: [
            { port: 5173, addr: '127.0.0.1', pid: 4120, process: 'node (vite)' },
            { port: 3001, addr: '127.0.0.1', pid: 4188, process: 'yi-web' },
            { port: 5432, addr: '0.0.0.0', pid: 1092, process: 'postgres' },
          ],
        };
      } else if (method === 'tools.accounts.list') {
        const isDev = hostId === 'dev';
        result = {
          tools: [
            {
              tool: 'claude',
              oauthIsolation: 'isolated',
              supportsInteractiveLogin: true,
              supportsDeviceAuth: false,
              autoFailover: true,
              accounts: isDev
                ? [
                    { id: 'dev-c1', label: 'dev-work@company.com', authKind: 'oauth', active: true, state: 'ready', allowAutoFailover: true, inUseSessions: 1, identity: { email: 'dev-work@company.com', plan: 'Max' } },
                    { id: 'dev-c2', label: 'dev-backup@studio.dev', authKind: 'oauth', active: false, state: 'ready', allowAutoFailover: true, inUseSessions: 0, identity: { email: 'dev-backup@studio.dev', plan: 'Pro' } },
                  ]
                : [
                    { id: 'loc-c1', label: 'work@company.com', authKind: 'oauth', active: true, state: 'ready', allowAutoFailover: true, inUseSessions: 2, identity: { email: 'work@company.com', plan: 'Pro' } },
                    { id: 'loc-c2', label: 'backup@studio.dev', authKind: 'oauth', active: false, state: 'ready', allowAutoFailover: true, inUseSessions: 0, identity: { email: 'backup@studio.dev', plan: 'Max' } },
                    { id: 'loc-c3', label: 'Anthropic API Key', authKind: 'apiKey', active: false, state: 'ready', allowAutoFailover: true, inUseSessions: 0, identity: {} },
                  ],
              nativeStatus: { loggedIn: true, authMethod: 'OAuth', matchedAccountId: isDev ? 'dev-c1' : 'loc-c1' },
            },
            {
              tool: 'codex',
              oauthIsolation: 'isolated',
              supportsInteractiveLogin: true,
              supportsDeviceAuth: true,
              autoFailover: true,
              accounts: isDev
                ? []
                : [
                    { id: 'loc-x1', label: 'API Key · azure', authKind: 'apiKey', active: true, state: 'ready', allowAutoFailover: true, inUseSessions: 0, identity: {} },
                    { id: 'loc-x2', label: 'chatgpt-backup', authKind: 'oauth', active: false, state: 'ready', allowAutoFailover: true, inUseSessions: 0, identity: { email: 'dev@example.com' } },
                  ],
              nativeStatus: { loggedIn: false },
            },
          ],
          logins: [],
        };
      } else if (method === 'tools.quotas') {
        result = { tools: [] };
      } else if (method === 'session.list' || method === 'clients.list') {
        result = [];
      } else if (method === 'settings.uiLang') {
        result = {};
      }
    } else {
      rpcLog.push({ method: cmd, params: req.args });
      if (cmd === 'hosts.list') result = { hosts, localSupported: true };
      else if (cmd === 'ports.forwards') {
        result = [
          { hostId: 'dev', port: 5173, localPort: 5173, direct: false, conns: 2, error: null, label: null },
          { hostId: 'dev', port: 8080, localPort: 8080, direct: false, conns: 0, error: null, label: null },
        ];
      }
      else if (cmd === 'client.getSettings') result = clientSettings;
      else if (cmd === 'client.setSettings') {
        clientSettings = { ...clientSettings, ...req.args };
        result = clientSettings;
      } else if (cmd === 'relay.known') result = [];
      else if (cmd === 'bots.list') result = { supported: false, bots: [] };
    }
    setTimeout(() => this.onmessage?.({ data: JSON.stringify({ id: req.id, result }) }));
  }
}

Object.assign(window, { WebSocket: FixtureSocket });
setLangPref(query.get('lang') === 'en' ? 'en' : 'zh');
if (query.has('dark')) document.documentElement.dataset.theme = 'dark';
else document.documentElement.dataset.theme = 'light';

setState({
  hosts,
  client: clientSettings,
  transport: 'open',
});
const initialPage = query.get('page');
if (initialPage === 'home') navigate({ kind: 'home' });
else if (initialPage === 'memory') navigate({ kind: 'memory', hostId: initialHost, cwd: '/home/demo/yi-console' });
else if (initialPage === 'ports') navigate({ kind: 'ports', hostId: initialHost });
else openSettings({ section: initialSection, hostId: initialHost });

createRoot(document.getElementById('root')!).render(<App />);
