// Full-app Playwright E2E regression & visual showcase fixture for the UI redesign.
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import { App } from '../src/App';
import { clearFilePanelSessionStorage, filePanelOpenKey, filePanelTreeOpenKey } from '../src/filePanelLayout';
import { setLangPref } from '../src/i18n';
import { sideTabPath } from '../src/sideChat';
import { navigate, openFileInPanel, openNewSession, openSettings, setState, type HostEntry } from '../src/store';
import { setTheme } from '../src/theme';
import type { DaemonSettings, HubEvent, SessionInfo, ToolInfo } from '../src/types';
import '../src/styles.css';

const query = new URLSearchParams(location.search);
const now = Date.now();
const min = 60_000;
const hr = 3_600_000;
const day = 86_400_000;

const localTools: ToolInfo[] = [
  { kind: 'claude', available: true, path: '/usr/local/bin/claude', version: '2.1.7 (Claude Code)', structured: true, accountCount: 3, activeAccountLabel: 'work@company.com' },
  { kind: 'codex', available: true, path: '/usr/local/bin/codex', version: 'codex-cli 0.160.1', structured: true, accountCount: 2, activeAccountLabel: 'API Key · azure' },
  { kind: 'cursor', available: true, path: '/usr/local/bin/cursor-agent', version: '1.5.0', structured: true },
  { kind: 'antigravity', available: true, path: '/usr/local/bin/agy', version: '0.9.12', structured: true, accountCount: 1, activeAccountLabel: 'dev@example.com' },
  { kind: 'shell', available: true, path: '/bin/zsh', version: '5.9', structured: false },
];

const remoteTools: ToolInfo[] = [
  { kind: 'claude', available: true, path: '/home/ops/.local/bin/claude', version: '2.1.7', structured: true, accountCount: 1, activeAccountLabel: 'prod@company.com' },
  { kind: 'codex', available: true, path: '/usr/local/bin/codex', version: '0.160.1', structured: true },
  { kind: 'shell', available: true, path: '/bin/bash', version: '5.2', structured: false },
];

const hosts: HostEntry[] = [
  {
    config: { id: 'local', name: 'MacBook-Pro', kind: 'local', autoConnect: true, installService: true, relayShare: true },
    status: {
      status: 'connected',
      clientVersion: '0.9.4',
      hello: { protocol: 1, hostname: 'MacBook-Pro', home: '/Users/dev', os: 'macos', arch: 'aarch64', daemonVersion: '0.9.4', tools: localTools },
    },
  },
  {
    config: {
      id: 'gcp',
      name: 'gcp-prod',
      kind: 'ssh',
      ssh: { host: '10.0.8.12', port: 22, user: 'ops', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' },
      autoConnect: true,
      installService: true,
      relayShare: true,
    },
    status: {
      status: 'connected',
      clientVersion: '0.9.4',
      hello: { protocol: 1, hostname: 'gcp-prod', home: '/home/ops', os: 'linux', arch: 'x86_64', daemonVersion: '0.9.4', tools: remoteTools },
    },
  },
];

const localSessions: SessionInfo[] = [
  {
    id: 's-chat-demo',
    tool: 'claude',
    mode: 'structured',
    cwd: '/Users/dev/worktrees/yi-console/ui-tokens',
    title: '重构前端设计 Token 与对比度体系',
    status: 'idle',
    externalId: null,
    createdAt: now - 35 * min,
    updatedAt: now - 2 * min,
    lastSeq: 10,
    pendingPermissions: 0,
    model: 'claude-opus-4-6',
    effort: 'high',
    contextPercent: 42,
    accountLabel: 'work@company.com',
    worktree: {
      repoRoot: '/Users/dev/yi-console',
      branch: 'yi/ui-tokens',
      baseBranch: 'main',
    },
    usage: { inputTokens: 82400, outputTokens: 11200, cacheReadTokens: 142000, cacheWriteTokens: 18500, costUsd: 0.38, credits: 0 },
    turn: { startedAt: now - 4 * min, endedAt: now - 2 * min, filesChanged: 4 },
  },
  {
    id: 's-attn-1',
    tool: 'claude',
    mode: 'structured',
    cwd: '/Users/dev/yi-console',
    title: '修复反向 SSH 隧道重连超时逻辑',
    status: 'waiting-permission',
    externalId: null,
    createdAt: now - 25 * min,
    updatedAt: now - 3 * min,
    lastSeq: 6,
    pendingPermissions: 1,
    pending: {
      requestId: 'req-1',
      toolName: 'Bash',
      title: 'Run shell command',
      detailKind: 'command',
      detail: 'cargo test --workspace --locked',
      at: now - 3 * min,
      options: [
        { id: 'allow_once', label: 'Allow', kind: 'allow_once' },
        { id: 'reject_once', label: 'Reject', kind: 'reject_once' },
      ],
    },
    model: 'claude-opus-4-6',
    usage: { inputTokens: 45000, outputTokens: 6400, cacheReadTokens: 60000, cacheWriteTokens: 8000, costUsd: 0.24, credits: 0 },
  },
  {
    id: 's-attn-2',
    tool: 'codex',
    mode: 'structured',
    cwd: '/Users/dev/yi-console',
    title: '更新 Tauri CSP 字体与资源策略',
    status: 'waiting-permission',
    externalId: null,
    createdAt: now - 40 * min,
    updatedAt: now - 6 * min,
    lastSeq: 5,
    pendingPermissions: 1,
    pending: {
      requestId: 'req-2',
      toolName: 'Edit',
      title: 'Edit file',
      detailKind: 'file',
      detail: '/Users/dev/yi-console/app/src-tauri/tauri.conf.json',
      at: now - 6 * min,
      options: [
        { id: 'allow_once', label: 'Allow', kind: 'allow_once' },
        { id: 'reject_once', label: 'Reject', kind: 'reject_once' },
      ],
    },
    model: 'gpt-5.3-codex',
    usage: { inputTokens: 32000, outputTokens: 4100, cacheReadTokens: 42000, cacheWriteTokens: 5200, costUsd: 0.16, credits: 0 },
  },
  {
    id: 's-run-1',
    tool: 'claude',
    mode: 'structured',
    cwd: '/Users/dev/yi-console',
    title: '统一新建会话上下文导轨与统计区',
    status: 'running',
    externalId: null,
    createdAt: now - 14 * min,
    updatedAt: now - 10_000,
    lastSeq: 9,
    pendingPermissions: 0,
    model: 'claude-opus-4-6',
    effort: 'high',
    contextPercent: 62,
    usage: { inputTokens: 112000, outputTokens: 14800, cacheReadTokens: 196000, cacheWriteTokens: 21000, costUsd: 0.42, credits: 0 },
    turn: {
      startedAt: now - 4 * min,
      filesChanged: 3,
      activity: { name: 'Edit', title: '/Users/dev/yi-console/app/src/styles/tokens.css', at: now - 10_000 },
    },
  },
  {
    id: 's-run-2',
    tool: 'cursor',
    mode: 'structured',
    cwd: '/Users/dev/relay-server',
    title: '新增会话多路复用心跳保活协议',
    status: 'running',
    externalId: null,
    createdAt: now - 18 * min,
    updatedAt: now - 20_000,
    lastSeq: 7,
    pendingPermissions: 0,
    model: 'sonnet-4.6',
    contextPercent: 41,
    usage: { inputTokens: 61000, outputTokens: 8900, cacheReadTokens: 98000, cacheWriteTokens: 9200, costUsd: 0.18, credits: 0 },
    turn: {
      startedAt: now - 2 * min,
      filesChanged: 1,
      activity: { name: 'Bash', title: 'cargo check -p yi-relay', at: now - 20_000 },
    },
  },
  {
    id: 's-review-1',
    tool: 'antigravity',
    mode: 'structured',
    cwd: '/Users/dev/yi-console',
    title: '实现深墨主题顶部导航与卡片扁平化',
    status: 'idle',
    externalId: null,
    createdAt: now - 55 * min,
    updatedAt: now - 5 * min,
    lastSeq: 12,
    pendingPermissions: 0,
    model: 'gemini-3-pro',
    usage: { inputTokens: 92000, outputTokens: 13400, cacheReadTokens: 164000, cacheWriteTokens: 12000, costUsd: 0.31, credits: 0 },
    turn: { startedAt: now - 11 * min, endedAt: now + 5_000, filesChanged: 4 },
  },
  {
    id: 's-review-2',
    tool: 'codex',
    mode: 'structured',
    cwd: '/Users/dev/relay-server',
    title: '排查 WebSocket 断线重连竞态问题',
    status: 'idle',
    externalId: null,
    createdAt: now - 90 * min,
    updatedAt: now - 14 * min,
    lastSeq: 10,
    pendingPermissions: 0,
    model: 'gpt-5.3-codex',
    usage: { inputTokens: 54000, outputTokens: 7800, cacheReadTokens: 88000, cacheWriteTokens: 7100, costUsd: 0.21, credits: 0 },
    turn: { startedAt: now - 21 * min, endedAt: now + 2_000, filesChanged: 2 },
  },
  {
    id: 's-rest-1',
    tool: 'claude',
    mode: 'structured',
    cwd: '/Users/dev/yi-console',
    title: '审查 OAuth 令牌自动刷新逻辑',
    status: 'exited',
    externalId: null,
    createdAt: now - 5 * hr,
    updatedAt: now - 2 * hr,
    lastSeq: 14,
    pendingPermissions: 0,
    usage: { inputTokens: 40000, outputTokens: 5000, cacheReadTokens: 60000, cacheWriteTokens: 4000, costUsd: 0.14, credits: 0 },
  },
  {
    id: 's-rest-2',
    tool: 'shell',
    mode: 'terminal',
    cwd: '/Users/dev/yi-console',
    title: '本地开发调试终端',
    status: 'running',
    externalId: null,
    createdAt: now - 8 * hr,
    updatedAt: now - 3 * hr,
    lastSeq: 1,
    pendingPermissions: 0,
    usage: { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 },
  },
];

const gcpSessions: SessionInfo[] = [
  {
    id: 's-gcp-1',
    tool: 'claude',
    mode: 'structured',
    cwd: '/home/ops/infra-gateway',
    title: '调优边缘节点限流与连接池参数',
    status: 'idle',
    externalId: null,
    createdAt: now - 6 * hr,
    updatedAt: now - 4 * hr,
    lastSeq: 8,
    pendingPermissions: 0,
    usage: { inputTokens: 34000, outputTokens: 4200, cacheReadTokens: 48000, cacheWriteTokens: 3200, costUsd: 0.12, credits: 0 },
  },
  {
    id: 's-gcp-2',
    tool: 'codex',
    mode: 'structured',
    cwd: '/home/ops/infra-gateway',
    title: '验证定时数据库备份与校验脚本',
    status: 'exited',
    externalId: null,
    createdAt: now - 2 * day,
    updatedAt: now - 1 * day,
    lastSeq: 6,
    pendingPermissions: 0,
    usage: { inputTokens: 21000, outputTokens: 3100, cacheReadTokens: 28000, cacheWriteTokens: 2100, costUsd: 0.08, credits: 0 },
  },
];

const chatEvents: HubEvent[] = [
  {
    seq: 1,
    ts: now - 5 * min,
    kind: 'user_message',
    text: '审查 tokens.css 的深浅色对比度，将 18 个散乱字号收敛为严格 4 阶排版体系，并统一外壳配色使其与品牌图标一致。',
  },
  {
    seq: 2,
    ts: now - 4 * min - 50_000,
    kind: 'tool_call',
    id: 'tc-1',
    name: 'Read',
    title: 'Read app/src/styles/tokens.css',
    input: { file_path: 'app/src/styles/tokens.css' },
  },
  {
    seq: 3,
    ts: now - 4 * min - 45_000,
    kind: 'tool_result',
    id: 'tc-1',
    output: 'Read 261 lines from app/src/styles/tokens.css',
    isError: false,
  },
  {
    seq: 4,
    ts: now - 4 * min - 40_000,
    kind: 'tool_call',
    id: 'tc-2',
    name: 'Edit',
    title: 'Edit app/src/styles/tokens.css',
    input: { file_path: 'app/src/styles/tokens.css' },
  },
  {
    seq: 5,
    ts: now - 4 * min - 32_000,
    kind: 'tool_result',
    id: 'tc-2',
    output: 'Updated Light & Dark shell tokens, WCAG AA muted colors, and 4-step typography scale.',
    isError: false,
  },
  {
    seq: 6,
    ts: now - 4 * min - 28_000,
    kind: 'tool_call',
    id: 'tc-3',
    name: 'Bash',
    title: 'npm test -- tests/styles-layers.test.mjs',
    input: { command: 'npm test -- tests/styles-layers.test.mjs' },
  },
  {
    seq: 7,
    ts: now - 4 * min - 22_000,
    kind: 'tool_result',
    id: 'tc-3',
    output: '✔ styles.css imports every file uniquely\n✔ prefers-color-scheme: dark keeps exact parity with :root[data-theme="dark"]\n✔ 3 passed (42ms)',
    isError: false,
  },
  {
    seq: 8,
    ts: now - 4 * min - 15_000,
    kind: 'assistant_text',
    id: 'asst-1',
    text: [
      '已完成 `tokens.css` 的品牌配色重构与 WCAG AA 对比度修复，并将正文字号收敛为 4 阶体系：',
      '',
      '- 将深色外壳从旧橄榄棕 `#4a4616` 切换为与品牌图标一致的深墨海蓝 `#0e131d → #090d16`，内画布统一为 `#131720`。',
      '- 将 `--text-3` 提升至 `#5b6778`（浅色 5.74:1）与 `#8292a8`（深色 5.66:1），`--shell-muted` 全线突破 6.1:1。',
      '- 引入 `--ts-display` / `--ts-title` / `--ts-body` / `--ts-ui` / `--ts-meta` 规范，正文段落保持完整对话列宽。',
      '',
      '```css',
      ':root[data-theme="dark"] {',
      '  --bg: #131720;',
      '  --shell-top: #0e131d;',
      '  --text-3: #8292a8;',
      '  --brand-accent: #3b82f6;',
      '}',
      '```',
      '',
      '右侧已同步打开 `tokens.css` 改动对比视图，深浅双块校验测试全部通过。',
    ].join('\n'),
  },
  {
    seq: 9,
    ts: now - 4 * min - 14_500,
    kind: 'usage',
    usage: { inputTokens: 18400, outputTokens: 1920, cacheReadTokens: 32000, cacheWriteTokens: 2400, costUsd: 0.084, credits: 0 },
  },
  {
    seq: 10,
    ts: now - 4 * min - 14_000,
    kind: 'turn_end',
    model: 'claude-opus-4-6',
  },
];

const sideReviewEvents: HubEvent[] = [
  { seq: 1, ts: now - 3 * min, kind: 'user_message', text: '审阅当前未提交改动中的主题 Token 与状态栏样式调整。' },
  {
    seq: 2,
    ts: now - 2 * min,
    kind: 'assistant_text',
    id: 'rev-1',
    text: [
      '已完成 3 个改动文件的静态与交互审阅：',
      '',
      '```yi-review-json',
      JSON.stringify([
        {
          severity: 'medium',
          title: '深色模式 muted 文本对比度仍需复核边界色阶',
          file: 'app/src/styles/tokens.css',
          line: 9,
          summary: '--shell-muted 在深色底栏与悬停背景叠加时对比度接近 WCAG AA 下限。',
          suggestion: '建议保持 #8896ab 及以上明度并补充暗色底栏回归截图校验。',
        },
        {
          severity: 'low',
          title: '表面层级 --bg-2 与 --panel 同值时建议补充 hairline 边框',
          file: 'app/src/styles/tokens.css',
          line: 4,
          summary: '暗色卡片背景与二级表面同为 #191e2a，依赖 1px hairline 区分层次。',
          suggestion: '确保卡片与状态栏统一使用 var(--hairline) 保持轮廓清晰。',
        },
      ]),
      '```',
    ].join('\n'),
  },
  { seq: 3, ts: now - 2 * min + 500, kind: 'turn_end', model: 'gemini-3-pro' },
];

const sideChatEvents: HubEvent[] = [
  { seq: 1, ts: now - 4 * min, kind: 'user_message', text: '帮我核对一下桌面端旁路输入框与主对话输入框的底部边距是否完全一致？' },
  {
    seq: 2,
    ts: now - 3 * min,
    kind: 'assistant_text',
    id: 'sc-1',
    text: '已核对：`chat.css` 与 `review-git.css` 底部 `padding-bottom` 均为 `16px`，`textarea` 最小高度均为 `42px`。去掉桌面端旁路底部的 `<StatusLine compact />` 并将上下文百分比收口到顶栏后，左右两个输入框严格 `0px` 齐平。',
  },
  { seq: 3, ts: now - 3 * min + 500, kind: 'turn_end', model: 'claude-sonnet-4-6' },
];

const sideDemoSessions: SessionInfo[] = [
  {
    id: 's-side-review',
    tool: 'antigravity',
    mode: 'structured',
    cwd: '/Users/dev/worktrees/yi-console/ui-tokens',
    title: 'Antigravity 审阅 · 未提交',
    status: 'idle',
    externalId: null,
    createdAt: now - 10 * min,
    updatedAt: now - 2 * min,
    lastSeq: 3,
    pendingPermissions: 0,
    parentId: 's-chat-demo',
    sideChat: true,
    model: 'gemini-3-pro',
    effort: 'high',
    contextPercent: 18,
    accountLabel: 'dev@example.com',
    usage: { inputTokens: 9800, outputTokens: 2500, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0.04, credits: 0 },
    review: {
      scope: 'uncommitted',
      scopeLabel: '未提交',
      includedFiles: ['app/src/styles/tokens.css', 'app/src/styles/sidebar.css', 'app/src/styles/overview.css'],
      totalFilesCount: 3,
    },
  },
  {
    id: 's-side-chat',
    tool: 'claude',
    mode: 'structured',
    cwd: '/Users/dev/worktrees/yi-console/ui-tokens',
    title: '核对旁路上下文收口与对齐细节',
    status: 'idle',
    externalId: null,
    createdAt: now - 12 * min,
    updatedAt: now - 3 * min,
    lastSeq: 3,
    pendingPermissions: 0,
    parentId: 's-chat-demo',
    sideChat: true,
    model: 'claude-sonnet-4-6',
    effort: 'high',
    contextPercent: 24,
    accountLabel: 'work@company.com',
    usage: { inputTokens: 11200, outputTokens: 1600, cacheReadTokens: 4200, cacheWriteTokens: 0, costUsd: 0.06, credits: 0 },
  },
];

const rawSide = query.get('side');
const sideParam = rawSide === 'review' || rawSide === 'chat' ? rawSide : null;
const activeLocalSessions: SessionInfo[] = sideParam ? [...localSessions, ...sideDemoSessions] : localSessions;

const OLD_TOKENS_SAMPLE = `:root[data-theme='dark'] {
  --bg: #1a1a1a;
  --bg-2: #202020;
  --panel: #202020;
  --text: #d6dbe0;
  --text-2: #9198a1;
  --text-3: #6e7681;
  --shell-top: #4a4616;
  --shell-bottom: #0a1423;
  --shell-muted: rgba(255, 255, 255, 0.45);
  --link: #4493f8;
  --code-bg: #141414;
}
`;

const NEW_TOKENS_SAMPLE = `:root[data-theme='dark'] {
  --bg: #131720;
  --bg-2: #191e2a;
  --panel: #191e2a;
  --text: #e6edf5;
  --text-2: #94a3b8;
  --text-3: #8292a8;
  --shell-top: #0e131d;
  --shell-bottom: #090d16;
  --shell-muted: #8896ab;
  --brand-accent: #3b82f6;
  --link: #60a5fa;
  --code-bg: #0c1017;
}
`;

const TOKENS_DIFF = `diff --git a/app/src/styles/tokens.css b/app/src/styles/tokens.css
index 3a9f102..8c4d21e 100644
--- a/app/src/styles/tokens.css
+++ b/app/src/styles/tokens.css
@@ -1,13 +1,14 @@
 :root[data-theme='dark'] {
-  --bg: #1a1a1a;
-  --bg-2: #202020;
-  --panel: #202020;
-  --text: #d6dbe0;
-  --text-2: #9198a1;
-  --text-3: #6e7681;
-  --shell-top: #4a4616;
-  --shell-bottom: #0a1423;
-  --shell-muted: rgba(255, 255, 255, 0.45);
-  --link: #4493f8;
-  --code-bg: #141414;
+  --bg: #131720;
+  --bg-2: #191e2a;
+  --panel: #191e2a;
+  --text: #e6edf5;
+  --text-2: #94a3b8;
+  --text-3: #8292a8;
+  --shell-top: #0e131d;
+  --shell-bottom: #090d16;
+  --shell-muted: #8896ab;
+  --brand-accent: #3b82f6;
+  --link: #60a5fa;
+  --code-bg: #0c1017;
 }
`;

// Deterministic 365-day usage generator for realistic heatmap and 7d stacked bars
function buildMockStats(hostId: string) {
  const daily: { day: string; tool: string; usage: { inputTokens: number; outputTokens: number; cacheReadTokens: number; cacheWriteTokens: number; costUsd: number; credits: number } }[] = [];
  const today = new Date();
  today.setHours(12, 0, 0, 0);
  const tools = hostId === 'local' ? ['claude', 'codex', 'cursor'] : ['claude', 'codex'];
  for (let i = 364; i >= 0; i--) {
    const d = new Date(today.getTime() - i * day);
    const key = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
    const seed = (i * 2654435761 + (hostId === 'local' ? 17 : 91)) >>> 0;
    const density = i < 90 ? 0.78 : i < 210 ? 0.58 : 0.35;
    if ((seed % 100) / 100 > density) continue;
    for (const tool of tools) {
      const s2 = (seed ^ (tool.charCodeAt(0) * 9973)) >>> 0;
      if (tool !== 'claude' && (s2 % 10) > 5) continue;
      const mult = tool === 'claude' ? 1 : 0.45;
      const base = Math.round((((s2 % 900) + 120) * 1000) * mult * (i < 45 ? 1.5 : 1));
      daily.push({
        day: key,
        tool,
        usage: {
          inputTokens: Math.round(base * 0.25),
          outputTokens: Math.round(base * 0.08),
          cacheReadTokens: Math.round(base * 0.62),
          cacheWriteTokens: Math.round(base * 0.05),
          costUsd: Number(((base / 1_000_000) * 1.4).toFixed(2)),
          credits: 0,
        },
      });
    }
  }
  const totals: Record<string, { inputTokens: number; outputTokens: number; cacheReadTokens: number; cacheWriteTokens: number; costUsd: number; credits: number }> = {};
  for (const row of daily) {
    const cur = (totals[row.tool] ??= { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 });
    cur.inputTokens += row.usage.inputTokens;
    cur.outputTokens += row.usage.outputTokens;
    cur.cacheReadTokens += row.usage.cacheReadTokens;
    cur.cacheWriteTokens += row.usage.cacheWriteTokens;
    cur.costUsd += row.usage.costUsd;
  }
  return {
    daily,
    totals,
    models: {
      claude: { 'claude-opus-4-6': 8_420_000, 'claude-sonnet-4-6': 2_610_000 },
      codex: { 'gpt-5.3-codex': 1_790_000 },
    },
    summary: {
      sessions: hostId === 'local' ? 34 : 8,
      messages: hostId === 'local' ? 412 : 76,
      activeDays: hostId === 'local' ? 19 : 11,
      cacheHitRate: 0.842,
      topModel: 'claude-opus-4-6',
      topModelTool: 'claude',
    },
    projects:
      hostId === 'local'
        ? [
            { cwd: '/Users/dev/yi-console', weight: 12 },
            { cwd: '/Users/dev/relay-server', weight: 5 },
          ]
        : [{ cwd: '/home/ops/infra-gateway', weight: 3 }],
  };
}

const mockStatsByHost: Record<string, ReturnType<typeof buildMockStats>> = {
  local: buildMockStats('local'),
  gcp: buildMockStats('gcp'),
};

const defaultSettings: DaemonSettings = {
  tools: {},
  idleReleaseMinutes: 30,
  maxLiveProcesses: 5,
  terminalTmux: true,
  autoResume: true,
  autoResumeMaxHits: 3,
  worktreeRoot: '',
  worktreeAutoRename: true,
  memory: { enabled: true, writePolicy: 'direct' },
  browser: { ignoreHttpsErrors: true, hiDpi: true, deniedActions: ['eval', 'upload'] },
  mcpServers: [],
  snippets: [],
  statusLine: { items: ['model', 'context', 'branch', 'tokens', 'cost'], template: '', command: '', useClaude: true },
};

const clientSettings = {
  proxy: { mode: 'auto' as const, url: '' },
  notify: { enabled: true, onTurnEnd: true, onPermission: true, when: 'away' as const, showPreview: true },
};

class FixtureSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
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
      if (method === 'session.list') result = hostId === 'gcp' ? gcpSessions : activeLocalSessions;
      else if (method === 'session.subscribe') {
        const sid = String(params?.sessionId ?? '');
        const s = activeLocalSessions.find((x) => x.id === sid) ?? activeLocalSessions[0];
        const evs = sid === 's-side-review' ? sideReviewEvents : sid === 's-side-chat' ? sideChatEvents : chatEvents;
        result = { info: s, events: evs, hasMore: false, live: {}, liveThinking: {} };
      } else if (method === 'review.findings.get') {
        result = { findings: [], prose: '', round: 0, hasStructured: false, dispositions: {} };
      } else if (method === 'review.finding.resolve') {
        result = { ok: true };
      } else if (method === 'session.userMessages') {
        result = { items: [{ seq: 1, ts: chatEvents[0].ts, text: (chatEvents[0] as { text: string }).text }] };
      } else if (method === 'stats.usage') {
        const base = mockStatsByHost[hostId] ?? mockStatsByHost.local;
        const from = params?.from as string | undefined;
        const to = params?.to as string | undefined;
        const daily = base.daily.filter((r) => (!from || r.day >= from) && (!to || r.day <= to));
        const totals: typeof base.totals = {};
        for (const r of daily) {
          const cur = (totals[r.tool] ??= { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, costUsd: 0, credits: 0 });
          cur.inputTokens += r.usage.inputTokens;
          cur.outputTokens += r.usage.outputTokens;
          cur.cacheReadTokens += r.usage.cacheReadTokens;
          cur.cacheWriteTokens += r.usage.cacheWriteTokens;
          cur.costUsd += r.usage.costUsd;
        }
        result = { ...base, daily, totals };
      } else if (method === 'git.status') {
        const cwd = String(params?.cwd ?? '');
        result = cwd.includes('relay-server')
          ? { branch: 'feat/mux', ahead: 1, behind: 0, changed: 0 }
          : { branch: 'main', ahead: 2, behind: 0, changed: 4 };
      } else if (method === 'git.worktrees') {
        result = {
          repoRoot: '/Users/dev/yi-console',
          currentBranch: 'main',
          defaultBranch: 'main',
          hasCommits: true,
          worktrees: [
            { path: '/Users/dev/yi-console', branch: 'main', isMain: true, dirtyCount: 0 },
            { path: '/Users/dev/worktrees/yi-console/ui-tokens', branch: 'yi/ui-tokens', isMain: false, dirtyCount: 3 },
          ],
        };
      } else if (method === 'git.changes') {
        result = {
          repo: '/Users/dev/worktrees/yi-console/ui-tokens',
          branch: 'yi/ui-tokens',
          head: '8c4d21e',
          ahead: 2,
          behind: 0,
          files: [
            { path: 'app/src/styles/tokens.css', status: 'M', diff: TOKENS_DIFF, added: 13, deleted: 12 },
            { path: 'app/src/styles/sidebar.css', status: 'M', diff: '', added: 53, deleted: 23 },
            { path: 'app/src/styles/overview.css', status: 'M', diff: '', added: 148, deleted: 72 },
          ],
          ignored: [],
        };
      } else if (method === 'git.diff') {
        result = { diff: TOKENS_DIFF, oldContent: OLD_TOKENS_SAMPLE, newContent: NEW_TOKENS_SAMPLE };
      } else if (method === 'git.blob') {
        result = { exists: true, content: OLD_TOKENS_SAMPLE, binary: false, truncated: false };
      } else if (method === 'fs.list') {
        result = {
          path: params?.path ?? '/Users/dev/worktrees/yi-console/ui-tokens',
          parent: '/Users/dev/worktrees/yi-console',
          entries: [
            { name: 'app', path: '/Users/dev/worktrees/yi-console/ui-tokens/app', isDir: true, size: 0 },
            { name: 'crates', path: '/Users/dev/worktrees/yi-console/ui-tokens/crates', isDir: true, size: 0 },
            { name: 'AGENTS.md', path: '/Users/dev/worktrees/yi-console/ui-tokens/AGENTS.md', isDir: false, size: 4200 },
          ],
        };
      } else if (method === 'fs.read') {
        result = {
          path: String(params?.path ?? '/Users/dev/worktrees/yi-console/ui-tokens/app/src/styles/tokens.css'),
          content: NEW_TOKENS_SAMPLE,
          size: NEW_TOKENS_SAMPLE.length,
          modified: now,
          truncated: false,
          binary: false,
        };
      } else if (method === 'agents.models' || method === 'tools.models') {
        result = [
          { id: 'claude-opus-4-6', name: 'Claude Opus 4.6', efforts: ['low', 'medium', 'high'] },
          { id: 'claude-sonnet-4-6', name: 'Claude Sonnet 4.6', efforts: ['low', 'medium', 'high'] },
        ];
      } else if (method === 'agents.accounts.list' || method === 'tools.accounts.list') {
        result = {
          tools: [
            {
              tool: 'claude',
              activeAccountId: 'acc-1',
              accounts: [
                { id: 'acc-1', label: 'work@company.com', authKind: 'oauth', active: true, state: 'ready', allowAutoFailover: true, inUseSessions: 2, identity: { email: 'work@company.com' } },
              ],
            },
          ],
          logins: [],
        };
      } else if (method === 'settings.get') {
        result = defaultSettings;
      } else if (method === 'session.statusLine') {
        result = {
          git: { branch: 'yi/ui-tokens', ahead: 2, behind: 0, changed: 3 },
          command: { text: '\x1b[36mcustom-cli\x1b[0m · 142ms', source: 'custom' },
        };
      } else if (method === 'session.permission') {
        result = { ok: true };
      } else if (method === 'agents.quotas' || method === 'tools.quotas' || method === 'clients.list' || method === 'settings.uiLang') {
        result = method === 'agents.quotas' || method === 'tools.quotas' ? { tools: [] } : [];
      }
    } else {
      if (cmd === 'hosts.list') result = { hosts, localSupported: true };
      else if (cmd === 'client.getSettings') result = clientSettings;
      else if (cmd === 'bots.list') result = { supported: false, bots: [] };
      else if (cmd === 'relay.known' || cmd === 'ports.forwards') result = [];
    }
    setTimeout(() => this.onmessage?.({ data: JSON.stringify({ id: req.id, result }) }));
  }
}

Object.assign(window, { WebSocket: FixtureSocket });

// Seed realistic preferences before mount
localStorage.setItem('recent-dirs', JSON.stringify({ local: ['/Users/dev/yi-console', '/Users/dev/relay-server'], gcp: ['/home/ops/infra-gateway'] }));
localStorage.setItem('last-host', JSON.stringify('local'));
localStorage.setItem('last-tool', JSON.stringify('claude'));
localStorage.setItem('ns-stats-open', JSON.stringify(true));
localStorage.setItem('ns-stats-open-mobile', JSON.stringify(false));
// Mark old sessions seen and set baseline 1h ago so s-review-1 and s-review-2 appear in "To review"
localStorage.setItem('ov-since', JSON.stringify(now - hr));
localStorage.setItem(
  'ov-seen',
  JSON.stringify({
    'local::s-chat-demo': now,
    'local::s-rest-1': now,
    'gcp::s-gcp-1': now,
  }),
);

// Reset persisted FilePanel state for the demo session before applying query-driven panel mode
// so cross-view navigations in the same browser context never leak stale tree/tab state.
clearFilePanelSessionStorage('local', 's-chat-demo');
if (query.get('split') === '1' || sideParam) {
  localStorage.setItem(filePanelOpenKey('local::s-chat-demo'), JSON.stringify(true));
  if (sideParam) localStorage.setItem(filePanelTreeOpenKey('local::s-chat-demo'), JSON.stringify(false));
}

setLangPref(query.get('lang') === 'en' ? 'en' : 'zh');
setTheme(query.get('theme') === 'dark' ? 'dark' : 'light');

setState({
  hosts,
  hostsLoaded: true,
  sessions: { local: activeLocalSessions, gcp: gcpSessions },
  client: clientSettings,
  transport: 'open',
});

const viewParam = query.get('view') || 'new';
if (viewParam === 'home') {
  navigate({ kind: 'home' });
} else if (viewParam === 'chat') {
  navigate({ kind: 'session', hostId: 'local', sessionId: 's-chat-demo' });
  if (sideParam === 'review') {
    openFileInPanel('local', 's-chat-demo', sideTabPath('s-side-review'));
  } else if (sideParam === 'chat') {
    openFileInPanel('local', 's-chat-demo', sideTabPath('s-side-chat'));
  }
} else if (viewParam === 'settings') {
  openSettings({ section: 'appearance', hostId: 'local' });
} else {
  openNewSession({ hostId: 'local', cwd: '/Users/dev/yi-console' });
}

createRoot(document.getElementById('root')!).render(<App />);
