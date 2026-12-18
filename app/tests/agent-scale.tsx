// Comprehensive browser E2E fixture for AI Agent scalability (Proposal v3, 23+ agents across all 4 primitives & 19 touchpoints).
import { useMemo, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import { handleBack } from '../src/back';
import { OPEN_CREATE_BOT_EVENT } from '../src/bots';
import { AccountManagerModal } from '../src/components/AccountManagerModal';
import { BotAvatarModalHost } from '../src/components/BotAvatarModal';
import { BrowserCopilotDrawer } from '../src/components/BrowserCopilotDrawer';
import { ContinueCliModalHost } from '../src/components/ContinueCliModal';
import { HistoryView } from '../src/components/HistoryView';
import { Icon, ToolBadge } from '../src/components/Icon';
import { McpSettingsCard } from '../src/components/McpSettingsCard';
import { NewSessionPage } from '../src/components/NewSession';
import { NoteAiSidePane } from '../src/components/notes/NoteAiSidePane';
import { askConfirm, Overlays } from '../src/components/Overlay';
import { ProjectPanel, QuotaDialog } from '../src/components/OverviewPanels';
import { ReviewLaunchDialog } from '../src/components/ReviewTab';
import { SettingsSpace } from '../src/components/settings/SettingsSpace';
import { SettingsSidebarPane } from '../src/components/settings/SettingsSidebar';
import { SideChatsMenu } from '../src/components/SideChatTab';
import { StatsView } from '../src/components/StatsView';
import { collectAccountStats } from '../src/homeQuick';
import { setLangPref, useLang } from '../src/i18n';
import type { NoteDetail } from '../src/notes';
import type { Item } from '../src/overview';
import { openCliImportModal, openSettings, setState, useStore, type HostEntry } from '../src/store';
import { setTheme } from '../src/theme';
import type {
  AcpAgentInfo,
  AgentCapabilities,
  AgentInfo,
  DaemonSettings,
  McpServerConfig,
  SessionInfo,
  ToolInfo,
  ToolQuotasGroup,
  Usage,
} from '../src/types';
import type { HostStatsData } from '../src/statsCore';
import '../src/styles.css';

const query = new URLSearchParams(location.search);
const scene = query.get('scene') || 'new-session';
const lang = query.get('lang') === 'en' ? 'en' : 'zh';
const theme = query.get('theme') === 'dark' ? 'dark' : 'light';
const v1Mode = query.get('v1') === '1';
const copilotSub = query.get('sub') || 'both';
const historyScanningInit = query.get('scanning') === '1';
const initialToolParam = query.get('initialTool') || undefined;

setLangPref(lang);
setTheme(theme);

const rpcLog: Array<{ hostId?: string; method: string; params?: Record<string, unknown>; at: number }> = [];
const quotaConcurrency = { active: 0, peak: 0 };
const quotaDelayByHost: Record<string, number> = {
  local: Number(query.get('quotaDelay') || 90),
  'zero-acc': Number(query.get('zeroDelay') || 60),
};
let historyScanning = historyScanningInit;

function makeCaps(overrides: Partial<AgentCapabilities> = {}): AgentCapabilities {
  return {
    structured: true,
    terminal: true,
    permissionModes: { structured: ['default', 'bypass'], terminal: ['default'] },
    bypassRestart: 'never',
    midTurnSteer: { supported: true, allowWhileWaitingPerm: false, allowSlash: false, allowImages: true },
    effort: true,
    modelConfig: false,
    nativeFork: false,
    mcp: true,
    authMode: 'accounts',
    providerMultiCredential: false,
    quota: true,
    history: { supported: true, localListable: true, localReadable: true },
    compact: { hideUserBubble: false, allowIdleActive: false },
    slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
    update: { canUpdate: true },
    ...overrides,
  };
}

// 15 built-in AI agents (8 installed: 4 w/ accounts, 4 w/o; 7 uninstalled: 1 w/ account, 1 w/ saved override, 5 plain)
const BUILTIN_AGENTS: AgentInfo[] = [
  // 4 installed with managed accounts
  { id: 'claude', displayName: 'Claude Code', custom: false, enabled: true, available: true, version: '2.1.3', path: '/usr/local/bin/claude', color: '#d97757', accountCount: 3, activeAccountLabel: 'work@company.com', capabilities: makeCaps() },
  { id: 'codex', displayName: 'Codex', custom: false, enabled: true, available: true, version: '0.160.1', path: '/usr/local/bin/codex', color: '#10a37f', accountCount: 2, activeAccountLabel: 'team@openai.dev', capabilities: makeCaps() },
  { id: 'cursor', displayName: 'Cursor', custom: false, enabled: true, available: true, version: '1.4.2', path: '/usr/local/bin/cursor-agent', color: '#7c3aed', accountCount: 2, activeAccountLabel: 'pro@cursor.sh', capabilities: makeCaps({ modelConfig: true }) },
  { id: 'antigravity', displayName: 'Antigravity', custom: false, enabled: true, available: true, version: '0.9.12', path: '/usr/local/bin/agy', color: '#2563eb', accountCount: 1, activeAccountLabel: 'alice@example.com', capabilities: makeCaps() },
  // 4 installed without managed accounts
  { id: 'kiro', displayName: 'Kiro', custom: false, enabled: true, available: true, version: '0.8.4', path: '/usr/local/bin/kiro', color: '#8b5cf6', accountCount: 0, capabilities: makeCaps() },
  { id: 'qoder', displayName: 'Qoder', custom: false, enabled: true, available: true, version: '0.5.2', path: '/usr/local/bin/qoder', color: '#0ea5e9', accountCount: 0, capabilities: makeCaps() },
  { id: 'codebuddy', displayName: 'CodeBuddy', custom: false, enabled: true, available: true, version: '1.2.0', path: '/usr/local/bin/codebuddy', color: '#ec4899', accountCount: 0, capabilities: makeCaps() },
  { id: 'opencode', displayName: 'OpenCode', custom: false, enabled: true, available: true, version: '0.3.1', path: '/usr/local/bin/opencode', color: '#14b8a6', accountCount: 0, capabilities: makeCaps({ authMode: 'providerAuth', providerMultiCredential: true }) },
  // 7 uninstalled (1 w/ account: pi; 1 w/ saved override: goose; 5 plain uninstalled)
  { id: 'pi', displayName: 'Pi Agent', custom: false, enabled: true, available: false, color: '#f59e0b', accountCount: 1, activeAccountLabel: 'pi@studio.dev', capabilities: makeCaps() },
  { id: 'goose', displayName: 'Goose CLI', custom: false, enabled: true, available: false, color: '#6366f1', accountCount: 0, capabilities: makeCaps() },
  { id: 'amp', displayName: 'Amp Code', custom: false, enabled: true, available: false, color: '#ef4444', accountCount: 0, capabilities: makeCaps() },
  { id: 'devin', displayName: 'Devin CLI', custom: false, enabled: true, available: false, color: '#06b6d4', accountCount: 0, capabilities: makeCaps() },
  { id: 'aider', displayName: 'Aider', custom: false, enabled: true, available: false, color: '#84cc16', accountCount: 0, capabilities: makeCaps() },
  { id: 'cline', displayName: 'Cline CLI', custom: false, enabled: true, available: false, color: '#f97316', accountCount: 0, capabilities: makeCaps() },
  { id: 'windsurf', displayName: 'Windsurf CLI', custom: false, enabled: true, available: false, color: '#3b82f6', accountCount: 0, capabilities: makeCaps() },
];

// 5 custom ACP agents (3 enabled+available: 2 MCP on, 1 MCP off; 1 enabled uninstalled; 1 disabled)
const CUSTOM_ACP_INFO: AcpAgentInfo[] = [
  { id: 'copilot', name: 'GitHub Copilot', command: 'gh-copilot-acp', enabled: true, available: true, version: '1.2.0', color: '#24292f', passMcpServers: true },
  { id: 'kimi', name: 'Kimi CLI', command: 'kimi-acp', enabled: true, available: true, version: '0.9.0', color: '#0ea5e9', passMcpServers: true },
  { id: 'trae', name: 'Trae Agent', command: 'trae-acp', enabled: true, available: true, version: '0.4.1', color: '#22c55e', passMcpServers: false },
  { id: 'devin-acp', name: 'Devin ACP', command: 'devin-acp', enabled: true, available: false, color: '#06b6d4', passMcpServers: true },
  { id: 'internal-bot', name: 'Internal Bot', command: 'internal-acp', enabled: false, available: true, version: '1.0.0', color: '#a855f7', passMcpServers: true },
];

const CUSTOM_ACP_AGENTS: AgentInfo[] = CUSTOM_ACP_INFO.map((c) => ({
  id: `acp:${c.id}`,
  displayName: c.name,
  custom: true,
  enabled: c.enabled,
  available: c.available,
  version: c.version,
  path: c.available ? `/usr/local/bin/${c.command}` : undefined,
  color: c.color,
  capabilities: makeCaps({
    terminal: false,
    effort: false,
    mcp: !!c.passMcpServers,
    authMode: 'none',
    quota: false,
    history: { supported: false, localListable: false, localReadable: false },
    update: { canUpdate: false },
  }),
}));

const LOCAL_AGENTS: AgentInfo[] = [...BUILTIN_AGENTS, ...CUSTOM_ACP_AGENTS];

const WORKSPACE_TOOLS: ToolInfo[] = [
  { kind: 'claude', available: true, path: '/usr/local/bin/claude', version: '2.1.3', structured: true, accountCount: 3, activeAccountLabel: 'work@company.com' },
  { kind: 'codex', available: true, path: '/usr/local/bin/codex', version: '0.160.1', structured: true, accountCount: 2, activeAccountLabel: 'team@openai.dev' },
  { kind: 'cursor', available: true, path: '/usr/local/bin/cursor-agent', version: '1.4.2', structured: true, accountCount: 2, activeAccountLabel: 'pro@cursor.sh' },
  { kind: 'antigravity', available: true, path: '/usr/local/bin/agy', version: '0.9.12', structured: true, accountCount: 1, activeAccountLabel: 'alice@example.com' },
  { kind: 'shell', available: true, path: '/bin/zsh', version: '5.9', structured: false },
  { kind: 'files', available: true, structured: false },
  { kind: 'browser', available: true, structured: false },
];

// Zero-account host: 5 installed quota tools with 0 managed accounts
const ZERO_ACC_AGENTS: AgentInfo[] = BUILTIN_AGENTS.slice(0, 5).map((a) => ({
  ...a,
  available: true,
  accountCount: 0,
  activeAccountLabel: undefined,
}));

// v1 daemon host: protocol 1, no hello.agents, only legacy hello.tools
const V1_TOOLS: ToolInfo[] = [
  { kind: 'claude', available: true, path: '/usr/bin/claude', version: '2.1.0', structured: true, accountCount: 1, activeAccountLabel: 'v1@dev.local' },
  { kind: 'codex', available: true, path: '/usr/bin/codex', version: '0.150.0', structured: true },
  { kind: 'cursor', available: true, path: '/usr/bin/cursor', version: '1.3.0', structured: true },
  { kind: 'shell', available: true, path: '/bin/bash', version: '5.2', structured: false },
];

const HOSTS: HostEntry[] = [
  {
    config: { id: 'local', name: 'Workstation', kind: 'local', autoConnect: true, installService: true, relayShare: false },
    status: {
      status: 'connected',
      clientVersion: '0.10.0',
      hello: {
        protocol: 2,
        hostName: 'Workstation',
        os: 'linux',
        arch: 'x86_64',
        home: '/home/dev',
        daemonVersion: '0.10.0',
        tools: WORKSPACE_TOOLS,
        agents: LOCAL_AGENTS,
        acpAgents: CUSTOM_ACP_INFO,
      },
    },
  },
  {
    config: {
      id: 'zero-acc',
      name: 'Native-CLI-Box',
      kind: 'ssh',
      ssh: { host: '10.0.1.22', port: 22, user: 'dev', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' },
      autoConnect: true,
      installService: true,
      relayShare: false,
    },
    status: {
      status: 'connected',
      clientVersion: '0.10.0',
      hello: {
        protocol: 2,
        hostName: 'Native-CLI-Box',
        os: 'linux',
        arch: 'x86_64',
        home: '/home/dev',
        daemonVersion: '0.10.0',
        tools: WORKSPACE_TOOLS.filter((t) => t.kind === 'shell' || t.kind === 'files'),
        agents: ZERO_ACC_AGENTS,
      },
    },
  },
  {
    config: {
      id: 'v1-host',
      name: 'Legacy-v1-Host',
      kind: 'ssh',
      ssh: { host: '10.0.1.33', port: 22, user: 'dev', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' },
      autoConnect: true,
      installService: true,
      relayShare: false,
    },
    status: {
      status: 'connected',
      clientVersion: '0.9.0',
      hello: {
        protocol: 1,
        hostName: 'Legacy-v1-Host',
        os: 'linux',
        arch: 'x86_64',
        home: '/home/legacy',
        daemonVersion: '0.9.0',
        tools: V1_TOOLS,
      },
    },
  },
];

const ZERO_USAGE: Usage = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 };
const NOW = Date.now();

const SESSIONS: SessionInfo[] = [
  {
    id: 'main-1',
    agent: 'claude',
    tool: 'claude',
    mode: 'structured',
    cwd: '/workspace/yi-console',
    title: 'Implement agent scalability primitives',
    status: 'idle',
    externalId: 'ext-1',
    createdAt: NOW - 3600_000,
    updatedAt: NOW - 60_000,
    lastSeq: 12,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE, inputTokens: 12000, outputTokens: 4500 },
  },
  {
    id: 'sc-1',
    parentId: 'main-1',
    sideChat: true,
    agent: 'codex',
    tool: 'codex',
    mode: 'structured',
    cwd: '/workspace/yi-console',
    title: 'Cross-check quota queue edge cases',
    status: 'idle',
    externalId: null,
    createdAt: NOW - 1800_000,
    updatedAt: NOW - 30_000,
    lastSeq: 4,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
  },
  {
    id: 'sc-2',
    parentId: 'main-1',
    sideChat: true,
    agent: 'cursor',
    tool: 'cursor',
    mode: 'structured',
    cwd: '/workspace/yi-console',
    title: 'Inspect CSS token dark parity',
    status: 'running',
    externalId: null,
    createdAt: NOW - 1200_000,
    updatedAt: NOW - 15_000,
    lastSeq: 2,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
  },
  {
    id: 'browser-1',
    tool: 'browser',
    mode: 'terminal',
    cwd: '/workspace/yi-console',
    title: 'Browser Session',
    status: 'running',
    externalId: null,
    createdAt: NOW - 900_000,
    updatedAt: NOW - 10_000,
    lastSeq: 1,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
  },
];

// Additional project sessions across 8 tools for ProjectPanel AgentBadgeStack screenshot
const PROJECT_TOOLS = ['claude', 'codex', 'cursor', 'antigravity', 'kiro', 'qoder', 'codebuddy', 'acp:copilot'] as const;
const OVERVIEW_ITEMS: Item[] = PROJECT_TOOLS.map((agentId, idx) => ({
  hostId: 'local',
  hostName: 'Workstation',
  s: {
    id: `proj-s-${idx}`,
    agent: agentId,
    tool: agentId.startsWith('acp:') ? 'acp' : (agentId as SessionInfo['tool']),
    acpAgentId: agentId.startsWith('acp:') ? agentId.slice(4) : undefined,
    mode: 'structured',
    cwd: '/workspace/yi-console',
    title: `Workstream ${idx + 1}`,
    status: idx === 0 ? 'running' : 'idle',
    createdAt: NOW - (idx + 1) * 600_000,
    updatedAt: NOW - idx * 60_000,
    lastSeq: 4,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
  },
  bucket: idx === 0 ? 'running' : 'rest',
}));

const SETTINGS_BY_HOST: Record<string, DaemonSettings> = {
  local: {
    tools: {
      goose: { command: '/opt/goose/bin/goose', extraArgs: ['--fast'] },
    },
    agents: {
      goose: { command: '/opt/goose/bin/goose', extraArgs: ['--fast'] },
    },
    acpAgents: CUSTOM_ACP_INFO.map((c) => ({
      id: c.id,
      name: c.name,
      command: c.command,
      args: [],
      env: {},
      enabled: c.enabled,
      color: c.color,
      passMcpServers: !!c.passMcpServers,
    })),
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
    browser: { ignoreHttpsErrors: true, hiDpi: true, deniedActions: ['eval'] },
    mcpServers: [
      {
        name: 'postgres-readonly',
        enabled: true,
        transport: 'stdio',
        command: 'npx',
        args: ['-y', '@modelcontextprotocol/server-postgres'],
        env: {},
        url: '',
        headers: {},
        agents: ['claude', 'codex', 'cursor', 'antigravity', 'kiro', 'qoder', 'codebuddy', 'acp:copilot', 'acp:kimi', 'pi'],
        tools: ['claude', 'codex', 'cursor', 'antigravity', 'kiro', 'qoder', 'codebuddy'],
      },
      {
        name: 'github-issues',
        enabled: true,
        transport: 'http',
        command: '',
        args: [],
        env: {},
        url: 'https://mcp.github.example/v1',
        headers: {},
        agents: [],
        tools: [],
      },
    ],
    snippets: [],
    statusLine: { items: ['model', 'context', 'branch'], template: '', command: '', useClaude: true },
  },
};

function makeQuotaGroup(hostId: string, tool: string): ToolQuotasGroup {
  const isZero = hostId === 'zero-acc';
  const resetAt = Date.now() + 4 * 3600_000;
  const pctMap: Record<string, number> = {
    claude: 42,
    codex: 68,
    cursor: 85,
    antigravity: 24,
    kiro: 18,
    qoder: 33,
    codebuddy: 51,
    opencode: 12,
    pi: 60,
  };
  const pct = pctMap[tool] ?? 30;
  if (isZero) {
    return {
      agent: tool,
      tool: tool as ToolQuotasGroup['tool'],
      oauthIsolation: 'isolated',
      accounts: [],
      nativeQuota: {
        account: { email: `native-${tool}@${hostId}.local`, plan: 'CLI OAuth' },
        windows: [{ label: '5h', usedPercent: pct, resetAt }],
      },
    };
  }
  const agent = LOCAL_AGENTS.find((a) => a.id === tool);
  const cnt = agent?.accountCount ?? 0;
  if (cnt === 0) {
    return {
      agent: tool,
      tool: tool as ToolQuotasGroup['tool'],
      oauthIsolation: 'isolated',
      accounts: [],
      nativeQuota: {
        account: { email: `local-${tool}@dev.local`, plan: 'Free' },
        windows: [{ label: 'Daily', usedPercent: pct, resetAt }],
      },
    };
  }
  return {
    agent: tool,
    tool: tool as ToolQuotasGroup['tool'],
    oauthIsolation: tool === 'codex' ? 'hostActive' : 'isolated',
    accounts: Array.from({ length: cnt }, (_, i) => ({
      accountId: `${tool}-acc-${i + 1}`,
      label: i === 0 ? (agent?.activeAccountLabel ?? `${tool}@dev.local`) : `${tool}-backup-${i + 1}@dev.local`,
      authKind: 'oauth',
      active: i === 0,
      quota: {
        account: { email: i === 0 ? (agent?.activeAccountLabel ?? `${tool}@dev.local`) : `${tool}-backup-${i + 1}@dev.local`, plan: i === 0 ? 'Pro' : 'Team' },
        windows: [
          { label: '5h', usedPercent: Math.min(96, pct + i * 10), resetAt },
          { label: '7d', usedPercent: Math.max(8, pct - 12), resetAt: resetAt + 48 * 3600_000 },
        ],
      },
    })),
  };
}

function makeStatsData(): HostStatsData {
  const toolStatsSpec: Array<{ id: string; tokens: number; credits: number; cost: number }> = [
    { id: 'claude', tokens: 18_400_000, credits: 12, cost: 48.2 },
    { id: 'codex', tokens: 14_200_000, credits: 4, cost: 62.5 },
    { id: 'cursor', tokens: 9_800_000, credits: 180, cost: 28.1 },
    { id: 'antigravity', tokens: 7_600_000, credits: 95, cost: 19.4 },
    { id: 'kiro', tokens: 5_200_000, credits: 320, cost: 15.0 },
    { id: 'qoder', tokens: 4_100_000, credits: 150, cost: 11.8 },
    { id: 'codebuddy', tokens: 3_300_000, credits: 260, cost: 34.0 },
    { id: 'opencode', tokens: 2_600_000, credits: 45, cost: 22.5 },
    { id: 'acp:copilot', tokens: 2_100_000, credits: 80, cost: 9.2 },
    { id: 'acp:kimi', tokens: 1_750_000, credits: 60, cost: 7.4 },
    { id: 'pi', tokens: 1_300_000, credits: 25, cost: 5.1 },
    { id: 'goose', tokens: 980_000, credits: 18, cost: 3.9 },
    { id: 'amp', tokens: 720_000, credits: 14, cost: 2.8 },
    { id: 'aider', tokens: 540_000, credits: 9, cost: 1.9 },
    { id: 'cline', tokens: 390_000, credits: 6, cost: 1.4 },
  ];
  const totals: Record<string, Usage> = {};
  const models: Record<string, Record<string, number>> = {};
  const daily: HostStatsData['daily'] = [];
  const today = new Date();
  for (const spec of toolStatsSpec) {
    totals[spec.id] = {
      inputTokens: Math.round(spec.tokens * 0.72),
      outputTokens: Math.round(spec.tokens * 0.16),
      cacheReadTokens: Math.round(spec.tokens * 0.1),
      cacheWriteTokens: Math.round(spec.tokens * 0.02),
      costUsd: spec.cost,
      credits: spec.credits,
    };
    models[spec.id] = { [`${spec.id}-sonnet`]: Math.round(spec.tokens * 0.7), [`${spec.id}-mini`]: Math.round(spec.tokens * 0.3) };
  }
  for (let i = 13; i >= 0; i--) {
    const d = new Date(today.getTime() - i * 86_400_000);
    const day = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
    const factor = 0.05 + ((14 - i) % 5) * 0.02;
    for (const spec of toolStatsSpec) {
      const t = Math.round(spec.tokens * factor);
      daily.push({
        day,
        agent: spec.id,
        tool: spec.id,
        usage: {
          inputTokens: Math.round(t * 0.72),
          outputTokens: Math.round(t * 0.16),
          cacheReadTokens: Math.round(t * 0.1),
          cacheWriteTokens: Math.round(t * 0.02),
          costUsd: Number((spec.cost * factor).toFixed(2)),
          credits: Number((spec.credits * factor).toFixed(2)),
        },
      });
    }
  }
  return {
    fromLogs: ['claude', 'codex', 'cursor', 'antigravity'],
    summary: {
      sessions: 148,
      messages: 1920,
      activeDays: 14,
      cacheHitRate: 0.42,
      topModel: 'claude-sonnet',
      topModelAgent: 'claude',
      topModelTool: 'claude',
    },
    projects: [
      { cwd: '/workspace/yi-console', weight: 100 },
      { cwd: '/workspace/api-gateway', weight: 40 },
    ],
    totals,
    models,
    daily,
  };
}

function makeHistoryForTool(tool: string) {
  const entries = [0, 1].map((idx) => ({
    agent: tool,
    tool,
    id: `hist-${tool}-${idx + 1}`,
    cwd: idx === 0 ? '/workspace/yi-console' : '/workspace/api-gateway',
    projectRoot: idx === 0 ? '/workspace/yi-console' : '/workspace/api-gateway',
    branch: 'main',
    title: `Session #${idx + 1} with ${tool} agent`,
    updatedAt: NOW - (idx + 1) * 3600_000,
    readable: true,
    importedSessionId: null,
    noise: false,
  }));
  return entries;
}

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
    const cmd = req.cmd;
    if (cmd !== 'rpc') {
      const result = cmd === 'hosts.list' ? HOSTS : cmd === 'settings.get' ? { proxy: { mode: 'auto', url: '' } } : { ok: true };
      queueMicrotask(() => this.onmessage?.({ data: JSON.stringify({ id: req.id, result }) }));
      return;
    }
    const { hostId, method, params } = req.args ?? {};
    rpcLog.push({ hostId, method, params, at: Date.now() });

    if (method === 'agents.quotas' || method === 'tools.quotas') {
      const tool = String(params?.agent ?? params?.tool ?? '');
      const delay = quotaDelayByHost[hostId] ?? 80;
      quotaConcurrency.active += 1;
      if (quotaConcurrency.active > quotaConcurrency.peak) quotaConcurrency.peak = quotaConcurrency.active;
      window.setTimeout(() => {
        quotaConcurrency.active = Math.max(0, quotaConcurrency.active - 1);
        const group = makeQuotaGroup(hostId, tool);
        this.onmessage?.({ data: JSON.stringify({ id: req.id, result: { agents: [group], tools: [group] } }) });
      }, delay);
      return;
    }

    let result: unknown = { ok: true };
    if (method === 'settings.get') {
      result = SETTINGS_BY_HOST[hostId] ?? SETTINGS_BY_HOST.local;
    } else if (method === 'settings.set') {
      SETTINGS_BY_HOST[hostId] = { ...(SETTINGS_BY_HOST[hostId] ?? SETTINGS_BY_HOST.local), ...(params ?? {}) };
      result = SETTINGS_BY_HOST[hostId];
    } else if (method === 'tools.latest' || method === 'agents.latest') {
      result = {
        tools: {
          claude: { latest: '2.1.8', canUpdate: true, via: 'npm' },
          cursor: { latest: '1.5.0', canUpdate: true },
          codex: { latest: '0.160.1', canUpdate: true, via: 'npm' },
        },
        jobs: {},
      };
    } else if (method === 'tools.detect' || method === 'agents.detect') {
      result = WORKSPACE_TOOLS;
    } else if (method === 'agents.models' || method === 'tools.models') {
      result = [
        { id: 'default-pro', label: 'Default Pro', supportsEffort: true },
        { id: 'fast-mini', label: 'Fast Mini', supportsEffort: false },
      ];
    } else if (method === 'agents.modelConfig' || method === 'tools.modelConfig') {
      result = [];
    } else if (method === 'browser.profiles.list') {
      result = [];
    } else if (method === 'agents.accounts.list' || method === 'tools.accounts.list') {
      const list = LOCAL_AGENTS.filter((a) => a.capabilities.authMode === 'accounts').map((a) => ({
        agent: a.id,
        tool: a.id,
        oauthIsolation: a.id === 'codex' ? 'hostActive' : 'isolated',
        supportsInteractiveLogin: true,
        supportsDeviceAuth: false,
        autoFailover: true,
        accounts: Array.from({ length: a.accountCount ?? 0 }, (_, idx) => ({
          id: `${a.id}-a-${idx + 1}`,
          label: idx === 0 ? (a.activeAccountLabel ?? `${a.id}@dev.local`) : `${a.id}-alt-${idx + 1}@dev.local`,
          authKind: 'oauth',
          active: idx === 0,
          state: 'ready',
          allowAutoFailover: true,
          inUseSessions: idx === 0 ? 1 : 0,
          identity: { email: idx === 0 ? (a.activeAccountLabel ?? `${a.id}@dev.local`) : `${a.id}-alt-${idx + 1}@dev.local`, plan: 'Pro' },
        })),
      }));
      result = { agents: list, tools: list };
    } else if (method === 'agents.accounts.providers.list' || method === 'agents.providerAuth.list' || method === 'tools.providerAuth.list') {
      result = {
        agent: String(params?.agent ?? 'opencode'),
        tool: (params?.tool ?? 'opencode') as ToolInfo['kind'],
        credentials: [
          {
            id: 'cred-1',
            providerId: 'openai',
            providerName: 'OpenAI',
            label: 'Primary key',
            authType: 'key',
            active: true,
            keyPreview: 'sk-***89',
            updatedAt: NOW - 60_000,
          },
        ],
        catalog: [
          {
            id: 'openai',
            name: 'OpenAI',
            methods: [{ id: 'apiKey', kind: 'apiKey', label: 'API Key' }],
            envVars: ['OPENAI_API_KEY'],
          },
        ],
        detectedEnvVars: [],
        logins: [],
      };
    } else if (method === 'history.list') {
      const reqTool = String(params?.agent ?? params?.tool ?? 'claude');
      const entries = makeHistoryForTool(reqTool);
      if (historyScanning && ['kiro', 'qoder', 'codebuddy', 'opencode'].includes(reqTool)) {
        window.setTimeout(() => {
          this.onmessage?.({
            data: JSON.stringify({
              id: req.id,
              result: { entries, noiseCount: 0, fromCache: false, syncing: false, truncated: false, elapsedMs: 12 },
            }),
          });
        }, 30_000);
        return;
      }
      if (historyScanning && ['claude', 'codex', 'cursor', 'antigravity'].includes(reqTool)) {
        if (params?.cachedFirst) {
          result = { entries, noiseCount: 0, fromCache: true, syncing: true, truncated: false, elapsedMs: 4 };
        } else {
          window.setTimeout(() => {
            this.onmessage?.({
              data: JSON.stringify({
                id: req.id,
                result: { entries, noiseCount: 0, fromCache: false, syncing: false, truncated: false, elapsedMs: 12 },
              }),
            });
          }, 30_000);
          return;
        }
      } else {
        result = { entries, noiseCount: 0, fromCache: false, syncing: false, truncated: false, elapsedMs: 5 };
      }
    } else if (method === 'stats.usage') {
      result = makeStatsData();
    } else if (method === 'git.reviewScope') {
      result = {
        branch: 'feat/agent-scale-ux',
        base: 'main',
        files: [
          { path: 'app/src/agentCatalog.ts', status: 'A', added: 210, deleted: 0 },
          { path: 'app/src/components/AgentPicker.tsx', status: 'A', added: 380, deleted: 0 },
          { path: 'app/src/quotaScheduler.ts', status: 'A', added: 148, deleted: 0 },
        ],
      };
    } else if (method === 'git.log') {
      result = { commits: [] };
    } else if (method === 'git.branches') {
      result = { current: 'feat/agent-scale-ux', branches: ['main', 'feat/agent-scale-ux'], base: 'main' };
    } else if (method === 'git.status') {
      result = { branch: 'feat/agent-scale-ux', changed: 12, ahead: 1, behind: 0 };
    } else if (method === 'fs.list') {
      result = {
        path: String(params?.path ?? '/workspace/yi-console'),
        parent: '/workspace',
        entries: [
          { name: 'app', isDir: true },
          { name: 'crates', isDir: true },
        ],
      };
    } else if (method === 'session.create') {
      const createdId = `created-${rpcLog.length}`;
      const newSess: SessionInfo = {
        id: createdId,
        agent: String(params?.agent ?? params?.tool ?? 'claude'),
        tool: (params?.tool ?? 'claude') as SessionInfo['tool'],
        acpAgentId: params?.acpAgentId ? String(params.acpAgentId) : undefined,
        mode: (params?.mode ?? 'structured') as SessionInfo['mode'],
        cwd: String(params?.cwd ?? '/workspace/yi-console'),
        title: 'Created Session',
        status: 'idle',
        externalId: null,
        createdAt: Date.now(),
        updatedAt: Date.now(),
        lastSeq: 0,
        pendingPermissions: 0,
        usage: { ...ZERO_USAGE },
      };
      setState((s) => ({
        sessions: { ...s.sessions, [hostId]: [...(s.sessions[hostId] ?? []), newSess] },
      }));
      result = newSess;
    }
    queueMicrotask(() => this.onmessage?.({ data: JSON.stringify({ id: req.id, result }) }));
  }
}

Object.assign(window, {
  WebSocket: FixtureSocket,
  __RPC_LOG__: rpcLog,
  __QUOTA_CONCURRENCY__: quotaConcurrency,
  __SET_QUOTA_DELAY__: (hostId: string, ms: number) => {
    quotaDelayByHost[hostId] = ms;
  },
  __RESET_QUOTA_STATS__: () => {
    quotaConcurrency.active = 0;
    quotaConcurrency.peak = 0;
  },
  __SET_HISTORY_SCANNING__: (val: boolean) => {
    historyScanning = val;
  },
  __HANDLE_BACK__: handleBack,
  __OPEN_CREATE_BOT__: () => {
    window.dispatchEvent(new CustomEvent(OPEN_CREATE_BOT_EVENT, { detail: { hostId: 'local' } }));
  },
  __OPEN_CONFIRM_DIALOG__: () => {
    void askConfirm({ title: 'Confirm', message: 'Keep underlying confirm dialog open while AgentPicker closes?' });
  },
});

setState({
  hosts: HOSTS,
  sessions: { local: SESSIONS, 'zero-acc': [], 'v1-host': [] },
  view:
    scene === 'host-tools'
      ? { kind: 'settings', section: 'tools', hostId: 'local' }
      : scene === 'mcp' && !v1Mode
        ? { kind: 'settings', section: 'ai', hostId: 'local' }
        : { kind: 'new', hostId: 'local' },
});
if (scene === 'host-tools') openSettings({ section: 'tools', hostId: 'local' });
if (scene === 'mcp' && !v1Mode) openSettings({ section: 'ai', hostId: 'local' });

const MOCK_NOTE: NoteDetail = {
  meta: {
    vaultId: 'v-main',
    path: 'specs/agent-scale.md',
    folder: 'specs',
    title: 'Agent Scale Specification',
    excerpt: 'Design rules for 20+ agents',
    pinned: false,
    tags: ['design'],
    checksDone: 2,
    checksTotal: 5,
    createdAt: NOW - 86_400_000,
    updatedAt: NOW - 10_000,
    sizeBytes: 1024,
    etag: 'etag-1',
    sessions: [],
    inTrash: false,
  },
  raw: '# Agent Scale Specification\n\nNotes for copilot testing.\n',
  body: '# Agent Scale Specification\n\nNotes for copilot testing.\n',
  properties: {},
  outline: [],
  outlinks: [],
  backlinks: [],
  frontmatterLines: 0,
};

function SideChatScene() {
  const sessions = useStore((s) => s.sessions.local ?? []);
  const parent = sessions.find((s) => s.id === 'main-1')!;
  const sideChats = sessions.filter((s) => s.parentId === 'main-1');
  const [anchor, setAnchor] = useState<{ right: number; bottom: number } | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const [picked, setPicked] = useState<string>('');

  return (
    <div className="app" style={{ height: '100vh', minHeight: 0, padding: 12 }}>
      <main className="main" style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
        <header className="session-head">
          <ToolBadge tool={parent.tool} size={20} />
          <div className="session-meta">
            <div className="session-title-row">
              <div className="session-name truncate">{parent.title}</div>
            </div>
            <div className="muted small truncate">Claude Code · /workspace/yi-console</div>
          </div>
          <div className="head-toolbar">
            <button
              ref={triggerRef}
              type="button"
              className={`head-side-btn ${anchor ? 'open' : ''}`}
              aria-expanded={!!anchor}
              onClick={(e) => {
                if (anchor) {
                  setAnchor(null);
                  return;
                }
                const r = e.currentTarget.getBoundingClientRect();
                setAnchor({ right: r.right, bottom: r.bottom + 4 });
              }}
            >
              <Icon name="sideChat" size={13} />
              <span>Side · {sideChats.length}</span>
              <Icon name="down" size={11} />
            </button>
            {anchor && (
              <SideChatsMenu
                hostId="local"
                parent={parent}
                sideChats={sideChats}
                connected
                anchor={anchor}
                triggerEl={triggerRef.current}
                onClose={() => setAnchor(null)}
                onOpenSideChat={() => {}}
                onCreateSideChat={(tool) => setPicked(tool ?? 'same')}
              />
            )}
          </div>
        </header>
        <div style={{ padding: 20 }}>
          <div data-testid="sidechat-picked" className="muted small">Picked: {picked || 'none'}</div>
        </div>
      </main>
    </div>
  );
}

function ReviewScene() {
  const [open, setOpen] = useState(true);
  return (
    <div className="app" style={{ height: '100vh', padding: 16 }}>
      <main className="main" style={{ flex: 1, padding: 20 }}>
        <div data-testid="review-status">{open ? 'open' : 'closed'}</div>
        <button type="button" className="btn" onClick={() => setOpen(true)}>Reopen Review</button>
      </main>
      {open && (
        <ReviewLaunchDialog
          hostId="local"
          cwd="/workspace/yi-console"
          parentSessionId="main-1"
          currentAgent="claude"
          currentTool="claude"
          defaultScope="uncommitted"
          currentBranch="feat/agent-scale-ux"
          uncommittedCount={3}
          branchCount={2}
          onStarted={() => setOpen(false)}
          onClose={() => setOpen(false)}
        />
      )}
    </div>
  );
}

function McpScene() {
  const host = useStore((s) => s.hosts.find((h) => h.config.id === 'v1-host'));
  const [servers, setServers] = useState<McpServerConfig[]>([
    {
      name: 'legacy-mcp',
      enabled: true,
      transport: 'stdio',
      command: 'npx',
      args: ['-y', '@example/legacy'],
      env: {},
      url: '',
      headers: {},
      agents: ['claude', 'acp:copilot'],
      tools: ['claude'],
    },
  ]);
  if (!v1Mode) {
    return (
      <div className="app" style={{ height: '100vh', minHeight: 0 }}>
        <main className="main" style={{ flex: 1, minHeight: 0, overflow: 'auto', padding: 16 }}>
          <SettingsSpace />
        </main>
      </div>
    );
  }
  return (
    <div className="app" style={{ height: '100vh', padding: 20 }}>
      <main className="main" style={{ flex: 1, padding: 20, overflow: 'auto' }}>
        <McpSettingsCard
          servers={servers}
          agents={host?.status.hello?.agents}
          tools={host?.status.hello?.tools}
          acpAgents={CUSTOM_ACP_INFO}
          supportsPerAcp={false}
          onChange={setServers}
        />
        <pre data-testid="mcp-state" style={{ display: 'none' }}>{JSON.stringify(servers)}</pre>
      </main>
    </div>
  );
}

function CopilotScene() {
  const browserSess = SESSIONS.find((s) => s.id === 'browser-1')!;
  const [selectedSideId, setSelectedSideId] = useState<string | null>(null);
  return (
    <div className="app" style={{ height: '100vh', padding: 16 }}>
      <main className="main" style={{ flex: 1, display: 'flex', flexDirection: 'row', gap: 16, padding: 16, overflow: 'auto', alignItems: 'flex-start' }}>
        {(copilotSub === 'both' || copilotSub === 'browser') && (
          <div style={{ width: 360, height: 640, border: '1px solid var(--border)', borderRadius: 10, overflow: 'hidden', display: 'flex', flexDirection: 'column', flex: 'none' }}>
            <BrowserCopilotDrawer
              hostId="local"
              sessionId="browser-1"
              info={browserSess}
              isLocalHost
              effectiveEngine="cdp"
              connected
              switching={false}
              selectedSideId={selectedSideId}
              onSelectSide={setSelectedSideId}
              onSwitchToCdp={async () => {}}
            />
          </div>
        )}
        {(copilotSub === 'both' || copilotSub === 'note') && (
          <div style={{ width: 380, height: 640, border: '1px solid var(--border)', borderRadius: 10, overflow: 'hidden', display: 'flex', flexDirection: 'column', flex: 'none' }}>
            <NoteAiSidePane
              detail={MOCK_NOTE}
              src="local"
              width={380}
              selection={null}
              onClearSelection={() => {}}
              pendingWrite={null}
              pendingProposedRaw={null}
              onAcceptPending={() => {}}
              onRejectPending={() => {}}
              onUndoActivity={() => {}}
              onClose={() => {}}
            />
          </div>
        )}
      </main>
    </div>
  );
}

function OverviewScene() {
  const hosts = useStore((s) => s.hosts);
  const [filter, setFilter] = useState<string | null>(null);
  const accountStats = useMemo(() => collectAccountStats(hosts), [hosts]);
  return (
    <div className="app" style={{ height: '100vh', padding: 20 }}>
      <main className="main" style={{ flex: 1, padding: 20, overflow: 'auto', display: 'flex', flexDirection: 'column', gap: 16 }}>
        <div className="card" style={{ padding: 14 }}>
          <div className="row" style={{ gap: 10, alignItems: 'center' }}>
            <button type="button" className="btn small" data-testid="accounts-quick-btn" title={accountStats.tip}>
              Accounts ({accountStats.total})
            </button>
            <span className="muted small" data-testid="accounts-tip-preview">{accountStats.tip}</span>
          </div>
        </div>
        <ProjectPanel items={OVERVIEW_ITEMS} filter={filter} setFilter={setFilter} multi />
      </main>
    </div>
  );
}

function HostToolsScene() {
  const view = useStore((s) => s.view);
  return (
    <div className="app" style={{ height: '100vh', minHeight: 0, display: 'flex', flexDirection: 'row' }}>
      <aside className="sidebar" style={{ width: 248, flex: 'none', height: '100%' }}>
        <SettingsSidebarPane active attn={0} />
      </aside>
      <main className="main" style={{ flex: 1, minHeight: 0, overflow: 'auto' }}>
        <div data-testid="settings-view-kind" style={{ display: 'none' }}>{view.kind}</div>
        <SettingsSpace />
      </main>
    </div>
  );
}

function AccountsScene() {
  const [open, setOpen] = useState(true);
  return (
    <div className="app" style={{ height: '100vh', padding: 16 }}>
      <main className="main" style={{ flex: 1, padding: 16 }}>
        <div data-testid="accounts-modal-status">{open ? 'open' : 'closed'}</div>
        <button type="button" className="btn" onClick={() => setOpen(true)}>Reopen Accounts</button>
      </main>
      {open && <AccountManagerModal hostId="local" initialTool={initialToolParam} onClose={() => setOpen(false)} />}
    </div>
  );
}

function HistoryScene() {
  return (
    <div className="app" style={{ height: '100vh', padding: 16 }}>
      <main className="main" style={{ flex: 1, overflow: 'auto', padding: 16 }}>
        <div style={{ marginBottom: 10 }}>
          <button
            type="button"
            className="btn small"
            data-testid="open-cli-import"
            onClick={() => openCliImportModal('local', '/workspace/yi-console')}
          >
            Continue CLI
          </button>
        </div>
        <HistoryView hostId="local" />
      </main>
      <ContinueCliModalHost />
    </div>
  );
}

function BotDialogScene() {
  return (
    <div className="app" style={{ height: '100vh', padding: 20 }}>
      <main className="main" style={{ flex: 1, padding: 20, display: 'flex', gap: 12, alignItems: 'flex-start' }}>
        <button
          type="button"
          className="btn"
          data-testid="open-bot-modal"
          onClick={() => window.dispatchEvent(new CustomEvent(OPEN_CREATE_BOT_EVENT, { detail: { hostId: 'local' } }))}
        >
          Open Create Bot
        </button>
        <button
          type="button"
          className="btn"
          data-testid="open-confirm-dialog"
          onClick={() => void askConfirm({ title: 'Confirm', message: 'Underlying overlay confirm dialog' })}
        >
          Open Confirm Dialog
        </button>
      </main>
      <BotAvatarModalHost onCreateBot={async () => true} />
    </div>
  );
}

function QuotaScene() {
  const hosts = useStore((s) => s.hosts);
  const [open, setOpen] = useState(true);
  return (
    <div className="app" style={{ height: '100vh', padding: 16 }}>
      <main className="main" style={{ flex: 1, padding: 16 }}>
        <button type="button" className="btn" onClick={() => setOpen(true)}>Open Quota</button>
      </main>
      {open && <QuotaDialog hosts={hosts.filter((h) => h.config.id !== 'v1-host')} initialHostId="local" onClose={() => setOpen(false)} />}
    </div>
  );
}

function FixtureApp() {
  useLang();
  return (
    <>
      {scene === 'new-session' && (
        <div className="app" style={{ height: '100vh', minHeight: 0 }}>
          <main className="main" style={{ flex: 1, minHeight: 0, overflow: 'hidden', display: 'flex', flexDirection: 'column' }}>
            <NewSessionPage params={{ hostId: 'local', cwd: '/workspace/yi-console' }} />
          </main>
        </div>
      )}
      {scene === 'review' && <ReviewScene />}
      {scene === 'sidechat' && <SideChatScene />}
      {scene === 'host-tools' && <HostToolsScene />}
      {scene === 'accounts' && <AccountsScene />}
      {scene === 'mcp' && <McpScene />}
      {scene === 'history' && <HistoryScene />}
      {scene === 'copilot' && <CopilotScene />}
      {scene === 'bot-dialog' && <BotDialogScene />}
      {scene === 'quota' && <QuotaScene />}
      {scene === 'stats' && (
        <div className="app" style={{ height: '100vh', minHeight: 0 }}>
          <main className="main" style={{ flex: 1, minHeight: 0, overflow: 'auto' }}>
            <StatsView hostId="local" />
          </main>
        </div>
      )}
      {scene === 'overview' && <OverviewScene />}
      <Overlays />
    </>
  );
}

createRoot(document.getElementById('root')!).render(<FixtureApp />);
