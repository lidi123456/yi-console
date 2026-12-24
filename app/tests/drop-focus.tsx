// Browser E2E fixture mounting real Composer, ChatView, NewSessionPage, NoteAiSidePane, and a focus-stealing PDF iframe FilePanel.
import { telemetry } from './drop-focus-shim';
import { useEffect, useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import '../src/back';
import { ChatView } from '../src/components/ChatView';
import { Composer } from '../src/components/Composer';
import { Icon, ToolBadge } from '../src/components/Icon';
import { NewSessionPage } from '../src/components/NewSession';
import { NoteAiSidePane } from '../src/components/notes/NoteAiSidePane';
import { Overlays } from '../src/components/Overlay';
import { prewarmDropListener } from '../src/dropFiles';
import { setLangPref, useLang } from '../src/i18n';
import type { NoteDetail } from '../src/notes';
import { OPEN_FILE, setState, takeOpenFiles, useStore } from '../src/store';
import { setTheme } from '../src/theme';
import type { HostState, HubEvent, SessionInfo } from '../src/types';
import '../src/styles.css';

prewarmDropListener();

const LOCAL_HOST: HostState = {
  config: { id: 'local', name: 'Local PC', kind: 'local' },
  status: {
    status: 'connected',
    hello: {
      daemonVersion: '0.10.0',
      hostname: 'dev-win',
      os: 'windows',
      home: 'C:\\Users\\di3.li',
      tools: [
        { kind: 'claude', available: true, version: '2.1.0', supportsStructured: true },
        { kind: 'codex', available: true, version: '0.1.0', supportsStructured: true },
      ],
    },
  },
};

const REMOTE_HOST: HostState = {
  config: { id: 'remote-ssh', name: 'Prod Linux (SSH)', kind: 'ssh', host: '10.0.0.8' },
  status: {
    status: 'connected',
    hello: {
      daemonVersion: '0.10.0',
      hostname: 'prod-box',
      os: 'linux',
      home: '/home/dev',
      tools: [{ kind: 'claude', available: true, version: '2.1.0', supportsStructured: true }],
    },
  },
};

const LOCAL_SESSION: SessionInfo = {
  id: 'drop-focus-local-s1',
  title: '修复拖拽文件后输入框失焦',
  cwd: 'D:\\workspace\\yi-console',
  tool: 'claude',
  mode: 'structured',
  status: 'idle',
  model: 'claude-sonnet-4-6',
  permissionMode: 'default',
  createdAt: 1733700000000,
  updatedAt: 1733700060000,
  lastSeq: 3,
  contextPercent: 14,
  queued: [],
};

const REMOTE_SESSION: SessionInfo = {
  ...LOCAL_SESSION,
  id: 'drop-focus-remote-s2',
  title: '远程主机上传与中文输入法验证',
  cwd: '/home/dev/project',
};

const NOTE_COPILOT_SESSION: SessionInfo = {
  ...LOCAL_SESSION,
  id: 'drop-focus-note-sc1',
  sideChat: true,
  title: '笔记 AI 旁路',
  cwd: 'D:\\notes-vault',
  lastSeq: 0,
  usage: {
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    cacheWriteTokens: 0,
    costUsd: 0,
    credits: 0,
  },
};

const EVENTS: HubEvent[] = [
  {
    seq: 1,
    ts: 1733700000000,
    kind: 'user_message',
    text: '排查一下拖拽文件或图片到对话框后输入框失焦的问题。',
  },
  {
    seq: 2,
    ts: 1733700004000,
    kind: 'assistant_text',
    id: 'a-1',
    text: '已接入原生桌面窗口聚焦 `focus_main_window`、全输入框即时聚焦保护、右侧面板 PDF/HTML iframe 防抢焦，以及异步插入时的中文输入法（IME）安全队列。可以直接拖入文件或图片测试连续输入。',
  },
  {
    seq: 3,
    ts: 1733700005000,
    kind: 'turn_end',
    model: 'claude-sonnet-4-6',
    stopReason: 'end_turn',
  },
];

const NOTE_DETAIL: NoteDetail = {
  meta: {
    vaultId: 'v-main',
    path: 'architecture/drop-focus-design.md',
    folder: 'architecture',
    title: '拖拽文件焦点恢复设计',
    excerpt: '支持拖拽本地文件到笔记 AI 侧栏后立即继续输入。',
    project: 'yi-console',
    pinned: false,
    tags: ['ux', 'desktop'],
    checksDone: 2,
    checksTotal: 3,
    createdAt: 1733700000000,
    updatedAt: 1733700000000,
    sizeBytes: 1024,
    etag: 'e2e-etag-1',
    sessions: [
      {
        id: 'lnk-drop-1',
        hostId: 'local',
        sessionId: NOTE_COPILOT_SESSION.id,
        role: 'copilot',
        titleSnapshot: NOTE_COPILOT_SESSION.title,
        toolSnapshot: 'claude',
        createdAt: 1733700000000,
      },
    ],
    inTrash: false,
  },
  body: '# 拖拽文件焦点恢复设计\n\n支持拖拽本地文件到笔记 AI 侧栏后立即继续输入。',
  raw: '---\ntitle: 拖拽文件焦点恢复设计\n---\n# 拖拽文件焦点恢复设计\n',
  properties: { title: '拖拽文件焦点恢复设计' },
  outline: [{ level: 1, text: '拖拽文件焦点恢复设计', line: 1 }],
  outlinks: [],
  backlinks: [],
  frontmatterLines: 3,
};

setState({
  hosts: [LOCAL_HOST, REMOTE_HOST],
  hostsLoaded: true,
  transport: 'open',
  sessions: {
    local: [LOCAL_SESSION, NOTE_COPILOT_SESSION],
    'remote-ssh': [REMOTE_SESSION],
  },
});

const PDF_IFRAME_SRCDOC = `<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<style>
  body { margin: 0; font-family: Inter, system-ui, sans-serif; background: #1e222a; color: #e5e7eb; display: flex; flex-direction: column; height: 100vh; }
  .bar { height: 34px; background: #2c313c; display: flex; align-items: center; justify-content: space-between; padding: 0 12px; font-size: 12px; border-bottom: 1px solid #3c4352; }
  .sheet { margin: 18px auto; width: 82%; flex: 1; background: #ffffff; color: #111827; border-radius: 6px; padding: 20px 24px; box-shadow: 0 6px 24px rgba(0,0,0,0.35); box-sizing: border-box; }
  .sheet h2 { margin: 0 0 10px; font-size: 16px; }
  .sheet p { margin: 6px 0; font-size: 13px; line-height: 1.6; color: #374151; }
  .pdf-probe { margin-top: 14px; padding: 6px 10px; border: 1px solid #d1d5db; border-radius: 4px; width: 100%; box-sizing: border-box; font-size: 12px; }
</style>
</head>
<body>
  <div class="bar"><span>PDF 预览 · spec.pdf</span><span>1 / 1 · 100%</span></div>
  <div class="sheet">
    <h2>Yi Console 拖拽焦点保护规格书</h2>
    <p>此内嵌 PDF iframe 在加载完成时会主动调用 focus() 模拟 Chromium 内置 PDF 查看器的抢焦行为。</p>
    <p>验证目标：左侧输入框应保持焦点，且用户主动移入右侧面板点击后可正常交互。</p>
    <input id="pdf-viewer-input" class="pdf-probe" value="PDF Viewer Internal Focus Target (click to test yield)" readonly />
  </div>
  <script>
    function stealFocus() {
      var el = document.getElementById('pdf-viewer-input');
      if (el) el.focus();
      window.focus();
      try { parent.postMessage({ __yiIframeStoleFocus: true }, '*'); } catch {}
    }
    window.addEventListener('load', function () {
      setTimeout(stealFocus, 40);
      setTimeout(stealFocus, 140);
    });
  </script>
</body>
</html>`;

type DemoTab = 'session-local' | 'session-remote' | 'new-session' | 'note-ai';

let setTabExternal: (tab: DemoTab) => void = () => {};

function Toasts() {
  const toasts = useStore((s) => s.toasts);
  return (
    <div className="toasts">
      {toasts.map((t) => (
        <div key={t.id} className={`toast toast-${t.kind}`}>
          {t.kind === 'loading' && <span className="spinner" />}
          <span>{t.text}</span>
        </div>
      ))}
    </div>
  );
}

function FocusStatusBadge({ activeDesc }: { activeDesc: string }) {
  const isTextareaFocused = activeDesc.includes('TEXTAREA');
  return (
    <div
      data-testid="focus-hud"
      style={{
        display: 'inline-flex',
        alignItems: 'center',
        gap: 8,
        padding: '4px 10px',
        borderRadius: 999,
        fontSize: 12,
        fontWeight: 500,
        background: isTextareaFocused ? 'rgba(16, 185, 129, 0.14)' : 'rgba(245, 158, 11, 0.14)',
        color: isTextareaFocused ? '#059669' : '#d97706',
        border: `1px solid ${isTextareaFocused ? 'rgba(16, 185, 129, 0.35)' : 'rgba(245, 158, 11, 0.35)'}`,
      }}
    >
      <span
        style={{
          width: 7,
          height: 7,
          borderRadius: '50%',
          background: isTextareaFocused ? '#10b981' : '#f59e0b',
        }}
      />
      <span>Focus: {activeDesc}</span>
      <span style={{ opacity: 0.75 }}>·</span>
      <span>WinActivate: {telemetry.focusMainWindowCalls}</span>
      {telemetry.iframeFocusAttempts > 0 && (
        <>
          <span style={{ opacity: 0.75 }}>·</span>
          <span>PDF抢焦拦截: {telemetry.iframeFocusAttempts}</span>
        </>
      )}
    </div>
  );
}

function Fixture() {
  useLang();
  const [tab, setTab] = useState<DemoTab>('session-local');
  const [panelFiles, setPanelFiles] = useState<string[]>([]);
  const [activeDesc, setActiveDesc] = useState('BODY');
  setTabExternal = (next) => {
    setPanelFiles([]);
    setTab(next);
  };

  const sessionHostId = tab === 'session-remote' ? 'remote-ssh' : 'local';
  const sessionInfo = tab === 'session-remote' ? REMOTE_SESSION : LOCAL_SESSION;

  useEffect(() => {
    const syncActive = () => {
      const a = document.activeElement as HTMLElement | null;
      if (!a) {
        setActiveDesc('NONE');
        return;
      }
      const cls = typeof a.className === 'string' && a.className.trim() ? `.${a.className.trim().split(/\s+/)[0]}` : '';
      const inside = a.closest('.composer')
        ? ' (Composer)'
        : a.closest('.file-panel')
          ? ' (FilePanel)'
          : a.closest('.sidebar')
            ? ' (Sidebar)'
            : '';
      setActiveDesc(`${a.tagName}${cls}${inside}`);
    };
    syncActive();
    const id = window.setInterval(syncActive, 50);
    window.addEventListener('focusin', syncActive, true);
    window.addEventListener('blur', syncActive);
    return () => {
      window.clearInterval(id);
      window.removeEventListener('focusin', syncActive, true);
      window.removeEventListener('blur', syncActive);
    };
  }, []);

  useEffect(() => {
    const onOpenFile = (e: Event) => {
      const d = (e as CustomEvent<{ hostId: string; sessionId: string }>).detail;
      if (!d || d.hostId !== sessionHostId || d.sessionId !== sessionInfo.id) return;
      const reqs = takeOpenFiles(d.hostId, d.sessionId);
      if (reqs.length) setPanelFiles(reqs.map((r) => r.path));
    };
    window.addEventListener(OPEN_FILE, onOpenFile);
    return () => window.removeEventListener(OPEN_FILE, onOpenFile);
  }, [sessionHostId, sessionInfo.id]);

  const activeFile = panelFiles[panelFiles.length - 1] ?? '';

  return (
    <div className="app" style={{ height: '100vh', minHeight: 0, display: 'flex', flexDirection: 'row' }}>
      <aside className="sidebar hide-mobile" style={{ width: 236, flexShrink: 0, padding: '14px 10px', display: 'flex', flexDirection: 'column', gap: 6 }}>
        <div className="host-name" style={{ padding: '4px 10px 8px' }}>Yi Console</div>
        <button
          type="button"
          data-testid="blur-target"
          className="btn small"
          style={{ justifyContent: 'flex-start', margin: '0 6px 8px' }}
        >
          失焦测试按钮（模拟切去外部窗口）
        </button>
        {(
          [
            ['session-local', '主会话（本地 + PDF面板）'],
            ['session-remote', '主会话（远程上传 + IME）'],
            ['new-session', '新建会话页 NewSession'],
            ['note-ai', '笔记 AI 侧栏草稿框'],
          ] as const
        ).map(([id, label]) => (
          <button
            key={id}
            type="button"
            data-testid={`tab-${id}`}
            onClick={() => setTabExternal(id)}
            className={`session-row ${tab === id ? 'active' : ''}`}
            style={{
              display: 'flex',
              alignItems: 'center',
              gap: 8,
              padding: '7px 10px',
              borderRadius: 8,
              border: 'none',
              cursor: 'pointer',
              textAlign: 'left',
              background: tab === id ? 'var(--side-active)' : 'transparent',
              color: 'inherit',
            }}
          >
            <ToolBadge tool="claude" size={15} />
            <span className="session-title truncate">{label}</span>
          </button>
        ))}
      </aside>

      <main className="main" style={{ minHeight: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden', flex: 1 }}>
        <div style={{ padding: '8px 16px', borderBottom: '1px solid var(--border)', display: 'flex', alignItems: 'center', justifyContent: 'space-between', background: 'var(--bg)' }}>
          <strong style={{ fontSize: 13 }}>Drop-to-Composer Focus E2E</strong>
          <FocusStatusBadge activeDesc={activeDesc} />
        </div>

        {(tab === 'session-local' || tab === 'session-remote') && (
          <div className="session-split" style={{ flex: 1, minHeight: 0, display: 'flex', '--panel-w': '460px' } as React.CSSProperties}>
            <div className="session-view" style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
              <header className="session-head">
                <ToolBadge tool="claude" size={20} />
                <div className="session-meta">
                  <div className="session-name truncate">{sessionInfo.title}</div>
                  <div className="muted small truncate">
                    Claude Code · {sessionHostId === 'local' ? 'Local PC' : 'Prod Linux (SSH)'} · {sessionInfo.cwd}
                  </div>
                </div>
                <button className="icon-btn" type="button" title="More">
                  <Icon name="more" size={18} />
                </button>
              </header>
              <div className="chat-stage" style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
                <ChatView events={EVENTS} live={new Map()} liveThinking={new Map()} info={sessionInfo} hostId={sessionHostId} onAnswer={() => {}} />
              </div>
              <div className="composer-wrap">
                <Composer
                  key={`${sessionHostId}::${sessionInfo.id}`}
                  hostId={sessionHostId}
                  info={sessionInfo}
                  connected
                  openDroppedInPanel
                  onPrewarm={() => {}}
                  onInterrupt={() => {}}
                  onExport={() => {}}
                  onRename={() => {}}
                />
              </div>
            </div>

            {activeFile && (
              <aside
                className="file-panel"
                data-testid="e2e-file-panel"
                style={{ width: 460, borderLeft: '1px solid var(--border)', display: 'flex', flexDirection: 'column', background: 'var(--bg)' }}
              >
                <div className="wp-top" style={{ padding: '8px 12px', borderBottom: '1px solid var(--border)', display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                  <span className="truncate" style={{ fontSize: 12, fontWeight: 600 }} data-testid="panel-opened-file">
                    {activeFile}
                  </span>
                  <button
                    type="button"
                    data-testid="panel-close-btn"
                    className="icon-btn"
                    onClick={() => setPanelFiles([])}
                    title="Close"
                  >
                    <Icon name="x" size={14} />
                  </button>
                </div>
                {activeFile.toLowerCase().endsWith('.pdf') ? (
                  <iframe
                    className="wp-pdf"
                    data-testid="pdf-iframe"
                    title="PDF Preview"
                    srcDoc={PDF_IFRAME_SRCDOC}
                    style={{ flex: 1, width: '100%', border: 'none' }}
                  />
                ) : (
                  <div style={{ padding: 16, fontSize: 13 }}>
                    <div className="muted small">Opened in FilePanel:</div>
                    <pre style={{ marginTop: 8, padding: 12, borderRadius: 8, background: 'var(--bg-2)', overflow: 'auto' }}>{activeFile}</pre>
                  </div>
                )}
              </aside>
            )}
          </div>
        )}

        {tab === 'new-session' && (
          <div style={{ flex: 1, minHeight: 0, overflow: 'auto', display: 'flex', flexDirection: 'column' }}>
            <NewSessionPage params={{ hostId: 'local', cwd: 'D:\\workspace\\yi-console', tool: 'claude' }} />
          </div>
        )}

        {tab === 'note-ai' && (
          <div style={{ flex: 1, minHeight: 0, display: 'flex', background: 'var(--bg)' }}>
            <div style={{ flex: 1, padding: '24px 32px', borderRight: '1px solid var(--border)' }}>
              <h2 style={{ margin: '0 0 12px', fontSize: 20 }}>拖拽文件焦点恢复设计</h2>
              <p className="muted" style={{ fontSize: 14, lineHeight: 1.7 }}>
                右侧是真实的 NoteAiSidePane 实时 Composer 输入框。拖入本地文件后，窗口与输入框立即聚焦，用户可直接继续打字无需重新点击。
              </p>
            </div>
            <div style={{ width: 420, display: 'flex', flexDirection: 'column', minHeight: 0 }}>
              <NoteAiSidePane
                detail={NOTE_DETAIL}
                src=""
                embedded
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
          </div>
        )}
      </main>
      <Toasts />
      <Overlays />
    </div>
  );
}

Object.assign(window, {
  setDropFocusTab: (t: DemoTab) => setTabExternal(t),
  setTheme,
  setLangPref,
});

setLangPref('zh');
setTheme('light');
createRoot(document.getElementById('root')!).render(<Fixture />);
