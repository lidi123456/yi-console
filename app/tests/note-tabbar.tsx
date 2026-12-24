// Browser E2E fixture for Notes NoteTabBar (Plan A flat-underline overflowable tab bar).
import { useMemo, useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import '../src/back';
import '../src/scrollbars';
import { Icon } from '../src/components/Icon';
import { Overlays, useContextMenu } from '../src/components/Overlay';
import { NoteTabBar } from '../src/components/notes/NoteTabBar';
import type { NoteDraft } from '../src/components/notes/noteDrafts';
import type { NoteTab } from '../src/components/notes/noteWorkspace';
import { setLangPref } from '../src/i18n';
import type { NoteMeta } from '../src/notes';
import { setTheme } from '../src/theme';
import '../src/styles.css';

function makeMeta(path: string, title: string, folder = '', docKind: 'markdown' | 'html' | 'notebook' = 'markdown'): NoteMeta {
  return {
    vaultId: 'v1',
    path,
    folder,
    title,
    excerpt: title,
    status: null,
    priority: null,
    pinned: false,
    tags: [],
    checksDone: 0,
    checksTotal: 0,
    createdAt: 1700000000000,
    updatedAt: 1700000000000,
    sizeBytes: 512,
    etag: 'e1',
    sessions: [],
    inTrash: false,
    docKind,
  };
}

const INITIAL_METAS: NoteMeta[] = [
  makeMeta('Welcome.md', 'Welcome'),
  makeMeta('账号.md', '账号'),
  makeMeta('上线手册/API Gateway 2026.3 上线手册.md', 'API Gateway 2026.3 上线手册', '上线手册'),
  makeMeta('Daily/2026-12-17.md', '2026-12-17', 'Daily'),
  makeMeta('上线手册/GitLab AI Assistant MR 审核指南.md', 'GitLab AI Assistant MR 审核指南', '上线手册'),
  makeMeta('AI Artifacts/容量架构图.html', '容量架构图', 'AI Artifacts', 'html'),
  makeMeta('AI Artifacts/压测数据分析.ipynb', '压测数据分析', 'AI Artifacts', 'notebook'),
  makeMeta('TCL Push Rust重构 4C24G 压测报告.md', 'TCL Push Rust重构 4C24G 压测报告'),
];

const INITIAL_DRAFT: NoteDraft = {
  id: '__draft__:1',
  src: '',
  vaultId: 'v1',
  docKind: 'markdown',
  folder: '',
  title: '未命名草稿',
  frontmatterPrefix: '',
  body: '草稿内容',
  properties: {},
  raw: '草稿内容',
  seq: 1,
  dirty: true,
  createdAt: 1700000000000,
  updatedAt: 1700000000000,
};

const INITIAL_TABS: NoteTab[] = [
  { path: 'Welcome.md', pinned: true },
  { path: '账号.md' },
  { path: '上线手册/API Gateway 2026.3 上线手册.md' },
  { path: 'Daily/2026-12-17.md' },
  { path: '上线手册/GitLab AI Assistant MR 审核指南.md' },
  { path: 'AI Artifacts/容量架构图.html' },
  { path: 'AI Artifacts/压测数据分析.ipynb' },
  { path: '__draft__:1' },
  { path: 'TCL Push Rust重构 4C24G 压测报告.md' },
];

declare global {
  interface Window {
    setFixtureTheme?: (t: 'light' | 'dark') => void;
    setFixtureWidth?: (w: number) => void;
    setFixtureTabs?: (tabs: NoteTab[], active: string | null) => void;
    setFixtureActive?: (path: string | null) => void;
    getFixtureState?: () => { tabs: NoteTab[]; activePath: string | null; newCount: number };
  }
}

function FixtureApp() {
  useContextMenu();
  const [tabs, setTabs] = useState<NoteTab[]>(INITIAL_TABS);
  const [activePath, setActivePath] = useState<string | null>('TCL Push Rust重构 4C24G 压测报告.md');
  const [width, setWidth] = useState<number>(1060);
  const [newCount, setNewCount] = useState<number>(0);
  const [drafts, setDrafts] = useState<NoteDraft[]>([INITIAL_DRAFT]);

  const noteByPath = useMemo(() => new Map(INITIAL_METAS.map((m) => [m.path, m])), []);
  const draftById = useMemo(() => new Map(drafts.map((d) => [d.id, d])), [drafts]);

  window.setFixtureTheme = (th) => setTheme(th);
  window.setFixtureWidth = (w) => setWidth(w);
  window.setFixtureTabs = (nextTabs, nextActive) => {
    setTabs(nextTabs);
    setActivePath(nextActive);
  };
  window.setFixtureActive = (p) => setActivePath(p);
  window.getFixtureState = () => ({ tabs, activePath, newCount });

  const handleNewTab = () => {
    const seq = newCount + 2;
    const id = `__draft__:${seq}`;
    setNewCount((c) => c + 1);
    setDrafts((cur) => [
      ...cur,
      {
        ...INITIAL_DRAFT,
        id,
        title: `新草稿 ${seq}`,
      },
    ]);
    setTabs((cur) => [...cur, { path: id }]);
    setActivePath(id);
  };

  const handleCloseTab = (path: string) => {
    setTabs((cur) => {
      const idx = cur.findIndex((x) => x.path === path);
      if (idx < 0) return cur;
      const next = cur.filter((x) => x.path !== path);
      if (activePath === path) {
        setActivePath(next.length ? next[Math.min(idx, next.length - 1)].path : null);
      }
      return next;
    });
  };

  const activeTitle =
    (activePath && draftById.get(activePath)?.title) ||
    (activePath && noteByPath.get(activePath)?.title) ||
    activePath ||
    '';

  return (
    <div style={{ minHeight: '100vh', background: 'var(--bg-2)', padding: 20 }}>
      <div
        className="notes-editor-area"
        data-testid="editor-frame"
        style={{
          width,
          height: 520,
          margin: '0 auto',
          border: '1px solid var(--border)',
          borderRadius: 10,
          overflow: 'hidden',
          background: 'var(--bg)',
          display: 'flex',
          flexDirection: 'column',
        }}
      >
        <NoteTabBar
          tabs={tabs}
          activeTabPath={activePath}
          draftById={draftById}
          noteByPath={noteByPath}
          onSelectTab={(p) => setActivePath(p)}
          onCloseTab={handleCloseTab}
          onTabContextMenu={(e) => e.preventDefault()}
          onNewTab={handleNewTab}
          rightControls={
            <>
              <div className="ne-mode-seg" role="group" aria-label="Mode">
                <button type="button" className="ne-mode-btn active">
                  实时预览
                </button>
                <button type="button" className="ne-mode-btn">
                  源码
                </button>
                <button type="button" className="ne-mode-btn">
                  阅读
                </button>
              </div>
              <button type="button" className="icon-btn ne-hist-btn" aria-label="Split">
                <Icon name="columns" size={14} />
              </button>
              <button type="button" className="ne-outline-btn ne-ai-btn">
                <Icon name="sideChat" size={13} />
                <span>AI 旁路</span>
              </button>
              <button type="button" className="icon-btn ne-hist-btn" aria-label="Inspector">
                <Icon name="panelRight" size={14} />
              </button>
            </>
          }
        />
        <div className="ne-subbar">
          <span style={{ fontSize: 12, color: 'var(--text-3)' }}>Notes /</span>
          <span style={{ fontSize: 12.5, color: 'var(--text)', fontWeight: 500 }}>{activeTitle}</span>
        </div>
        <div style={{ padding: '20px 32px', color: 'var(--text-2)', fontSize: 14, lineHeight: 1.7 }}>
          <h2 style={{ color: 'var(--text)', fontSize: 18, marginBottom: 10 }}>{activeTitle}</h2>
          <p>
            七、生产容量配比与上线落地建议：单机 mp-as 在 100 万混合 TLS + heartbeat 下 8 小时均耗 CPU 29.1%，
            剩余物理内存 ~6.8 GiB。
          </p>
        </div>
      </div>
      <Overlays />
    </div>
  );
}

setLangPref('zh');
setTheme('light');
createRoot(document.getElementById('root')!).render(<FixtureApp />);
