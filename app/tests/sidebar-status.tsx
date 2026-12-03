// Browser E2E fixture mounting the real Sidebar + Overlay components against reactive store & seen state.
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import { Sidebar } from '../src/components/Sidebar';
import { Overlays } from '../src/components/Overlay';
import { setLangPref, useLang } from '../src/i18n';
import { markSeen, markUnread, seedSideChatBaseline } from '../src/overview';
import { getState, setState, useStore } from '../src/store';
import { setTheme } from '../src/theme';
import type { SessionInfo, Usage } from '../src/types';
import '../src/styles.css';

const query = new URLSearchParams(location.search);
const themeParam = query.get('theme') === 'dark' ? 'dark' : 'light';
setTheme(themeParam);
setLangPref('zh');

const HOST_ID = 'gcp-e2-50g';
const REPO_DIR = '/data/git/yi-console';
const OTHER_DIR = '/data/git/video-call-v2';
const NOW = Date.now();

// Pre-fold the second directory so folded directory summary rollups render cleanly on load
localStorage.setItem(`fold-dirs-${HOST_ID}`, JSON.stringify([OTHER_DIR]));

const ZERO_USAGE: Usage = {
  inputTokens: 0,
  outputTokens: 0,
  cacheReadTokens: 0,
  cacheWriteTokens: 0,
  costUsd: 0,
  credits: 0,
};

function makeSessions(): SessionInfo[] {
  return [
    {
      id: 's-attn',
      tool: 'claude',
      mode: 'structured',
      cwd: `${REPO_DIR}/.wt/perm-modal-refactor`,
      title: '重构权限审批弹窗逻辑',
      status: 'waiting-permission',
      externalId: 'ext-attn',
      createdAt: NOW - 600_000,
      updatedAt: NOW - 15_000,
      lastSeq: 12,
      pendingPermissions: 1,
      usage: { ...ZERO_USAGE },
      worktree: { repoRoot: REPO_DIR, branch: 'yi/perm-modal-refactor' },
    },
    {
      id: 's-busy-q',
      tool: 'antigravity',
      mode: 'structured',
      cwd: `${REPO_DIR}/.wt/mid-turn-steer-research`,
      title: '调研工具运行中继续输入',
      status: 'running',
      externalId: 'ext-bq',
      createdAt: NOW - 500_000,
      updatedAt: NOW - 20_000,
      lastSeq: 18,
      pendingPermissions: 0,
      queued: [{ id: 'q1', text: '顺便看下取消逻辑', at: NOW - 10_000 }],
      usage: { ...ZERO_USAGE },
      worktree: { repoRoot: REPO_DIR, branch: 'yi/mid-turn-steer-research' },
    },
    {
      id: 's-busy',
      tool: 'antigravity',
      mode: 'structured',
      cwd: `${REPO_DIR}/.wt/frontend-design-review`,
      title: '前端设计审查与优化方案',
      status: 'running',
      externalId: 'ext-b',
      createdAt: NOW - 480_000,
      updatedAt: NOW - 30_000,
      lastSeq: 8,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
      worktree: { repoRoot: REPO_DIR, branch: 'yi/frontend-design-review' },
    },
    {
      id: 's-unread',
      tool: 'codex',
      mode: 'structured',
      cwd: `${REPO_DIR}/.wt/usage-stats-today-preset`,
      title: '用量统计增加今天快捷筛选',
      status: 'idle',
      externalId: 'ext-u',
      createdAt: NOW - 900_000,
      updatedAt: NOW - 180_000,
      lastSeq: 22,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
      turn: { startedAt: NOW - 240_000, endedAt: NOW - 180_000, filesChanged: 3 },
      worktree: { repoRoot: REPO_DIR, branch: 'yi/usage-stats-today-preset' },
    },
    {
      id: 's-err',
      tool: 'antigravity',
      mode: 'structured',
      cwd: `${REPO_DIR}/.wt/diff-ctrl-click-jump`,
      title: '排查 Diff 中 Ctrl+点击跳转',
      status: 'error',
      externalId: 'ext-e',
      createdAt: NOW - 1800_000,
      updatedAt: NOW - 720_000,
      lastProcessErrorAt: NOW - 720_000,
      lastSeq: 6,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
      worktree: { repoRoot: REPO_DIR, branch: 'yi/diff-ctrl-click-jump' },
    },
    {
      id: 's-wait',
      tool: 'claude',
      mode: 'structured',
      cwd: `${REPO_DIR}/.wt/inspect-worktree-naming`,
      title: '检查 worktree 命名提示',
      status: 'idle',
      externalId: 'ext-w',
      createdAt: NOW - 2400_000,
      updatedAt: NOW - 1200_000,
      lastSeq: 10,
      pendingPermissions: 0,
      autoResume: { at: NOW + 1800_000, attempts: 1 },
      usage: { ...ZERO_USAGE },
      worktree: { repoRoot: REPO_DIR, branch: 'yi/inspect-worktree-naming' },
    },
    {
      id: 's-side-parent',
      tool: 'antigravity',
      mode: 'structured',
      cwd: `${REPO_DIR}/.wt/quota-accordion-polish`,
      title: '优化配额面板折叠样式',
      status: 'idle',
      externalId: 'ext-sp',
      createdAt: NOW - 7200_000,
      updatedAt: NOW - 3600_000,
      lastSeq: 14,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
      worktree: { repoRoot: REPO_DIR, branch: 'yi/quota-accordion-polish' },
    },
    {
      id: 'sc-review-running',
      parentId: 's-side-parent',
      sideChat: true,
      tool: 'codex',
      mode: 'structured',
      cwd: `${REPO_DIR}/.wt/quota-accordion-polish`,
      title: 'AI 审阅 · 未提交改动',
      status: 'running',
      externalId: null,
      createdAt: NOW - 120_000,
      updatedAt: NOW - 10_000,
      lastSeq: 3,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
      review: { scope: 'uncommitted', scopeLabel: '未提交' },
    },
    {
      id: 's-term-live',
      tool: 'claude',
      mode: 'terminal',
      cwd: REPO_DIR,
      title: '前端 dev server 日志监控',
      status: 'running',
      externalId: null,
      createdAt: NOW - 10_000_000,
      updatedAt: NOW - 7_200_000,
      lastSeq: 1,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
    },
    {
      id: 's-shell-live',
      tool: 'shell',
      mode: 'terminal',
      cwd: REPO_DIR,
      title: '构建脚本终端',
      status: 'running',
      externalId: null,
      createdAt: NOW - 12_000_000,
      updatedAt: NOW - 10_800_000,
      lastSeq: 1,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
    },
    {
      id: 's-idle-read',
      tool: 'kiro',
      mode: 'structured',
      cwd: REPO_DIR,
      title: '帮我在 windows 上打包测试',
      status: 'idle',
      externalId: 'ext-ir',
      createdAt: NOW - 70_000_000,
      updatedAt: NOW - 61_200_000,
      lastSeq: 20,
      pendingPermissions: 0,
      turn: { startedAt: NOW - 62_000_000, endedAt: NOW - 61_200_000, filesChanged: 1 },
      usage: { ...ZERO_USAGE },
    },
    {
      id: 's-old-exited-unread',
      tool: 'codex',
      mode: 'structured',
      cwd: REPO_DIR,
      title: '旧会话退出后未读不折叠',
      status: 'exited',
      externalId: 'ext-oeu',
      createdAt: NOW - 10 * 86400_000,
      updatedAt: NOW - 10 * 86400_000,
      lastSeq: 16,
      pendingPermissions: 0,
      turn: { startedAt: NOW - 10 * 86400_000 - 60_000, endedAt: NOW - 10 * 86400_000, filesChanged: 2 },
      usage: { ...ZERO_USAGE },
    },
    // Folded directory with a running session so GroupSummaryMark shows a mini spinner
    {
      id: 's-folded-run',
      tool: 'antigravity',
      mode: 'structured',
      cwd: OTHER_DIR,
      title: '切到 release-1.1.0 分支排查',
      status: 'running',
      externalId: 'ext-fr',
      createdAt: NOW - 300_000,
      updatedAt: NOW - 60_000,
      lastSeq: 5,
      pendingPermissions: 0,
      usage: { ...ZERO_USAGE },
    },
  ];
}

const initialSessions = makeSessions();
seedSideChatBaseline(HOST_ID, initialSessions);
// Mark s-unread and s-old-exited-unread explicitly unread and s-idle-read explicitly seen
markUnread(HOST_ID, 's-unread', NOW - 180_000);
markUnread(HOST_ID, 's-old-exited-unread', NOW - 10 * 86400_000);
markSeen([{ hostId: HOST_ID, sessionId: 's-idle-read', endedAt: NOW - 61_200_000 }]);

setState({
  hosts: [
    {
      config: { id: HOST_ID, name: HOST_ID, kind: 'ssh' },
      status: { status: 'connected' },
    },
  ],
  sessions: { [HOST_ID]: initialSessions },
  view: { kind: 'new' },
});

declare global {
  interface Window {
    fixtureSetTheme: (t: 'light' | 'dark') => void;
    fixtureMarkUnread: (sid: string) => void;
    fixtureFloodSeen: (count: number) => void;
    fixtureGetView: () => unknown;
  }
}

window.fixtureSetTheme = (t) => setTheme(t);
window.fixtureMarkUnread = (sid) => {
  const s = initialSessions.find((x) => x.id === sid);
  if (s?.turn?.endedAt) markUnread(HOST_ID, sid, s.turn.endedAt);
};
window.fixtureFloodSeen = (count) => {
  const items = [];
  for (let i = 0; i < count; i++) {
    items.push({ hostId: HOST_ID, sessionId: `flood-${i}`, endedAt: NOW + 10_000 + i });
  }
  markSeen(items);
};
window.fixtureGetView = () => getState().view;

function Harness() {
  useLang();
  const view = useStore((s) => s.view);
  return (
    <div className="app" style={{ height: '100vh' }}>
      <div className="app-body">
        <Sidebar />
        <main className="main">
          <div style={{ padding: 28, color: 'var(--text-2)', fontSize: 13 }}>
            <div style={{ fontSize: 16, fontWeight: 650, color: 'var(--text)', marginBottom: 8 }}>
              Yi Console · Sidebar Session Status Verification
            </div>
            <div>Active view: {view.kind === 'session' ? view.sessionId : view.kind}</div>
          </div>
        </main>
      </div>
      <Overlays />
    </div>
  );
}

createRoot(document.getElementById('root')!).render(<Harness />);
