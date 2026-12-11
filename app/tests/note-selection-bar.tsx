// Browser E2E fixture for the Feishu-style floating Notes selection toolbar (Live + Source modes).
import { useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import '../src/back';
import { Overlays, useContextMenu } from '../src/components/Overlay';
import { NoteEditor } from '../src/components/notes/NoteEditor';
import { setLangPref } from '../src/i18n';
import type { NoteDetail, NoteMeta } from '../src/notes';
import { setTheme } from '../src/theme';
import '../src/styles.css';

const INITIAL_RAW = [
  '---',
  'title: API Gateway 2026.3 上线手册',
  'status: in_progress',
  'tags:',
  '  - release',
  '  - api-gateway',
  '---',
  '',
  '## 一、版本概览与线上基线',
  '',
  '### 1.1 版本基线对照',
  '',
  '| 项目 | 当前线上基线 | 目标发布版本 |',
  '| --- | --- | --- |',
  '| Git 分支 | `feature-2026.1-release` (tag `2026.1-release`) | `feature-2026.3-release` |',
  '| Commit | `443335d` (2026-04-13) | 最新调优提交 |',
  '| 主应用镜像 | `api-gateway:v443335d-prod` | **提交调优后重新构建的新正式镜像** |',
  '| 已有测试镜像 | — | 功能测试 `ve62c60b-20261202084945`；压测 `v17c19c0` |',
  '| 数据库变更 | — | 无 Migration / 无 DDL 变更 |',
  '',
  '上线前需逐项核查网关配置与镜像版本，确认压测指标达标后再切流发布。',
  '',
  '第二段说明用于测试多行选区定位与块样式切换，以及内联超链接编辑和更多菜单操作。',
  '',
  '- 列表项用于测试从列表直接切换为标题样式',
  '',
  'Token a end',
].join('\n');

const SECOND_RAW = [
  '---',
  'title: 第二篇对照笔记',
  '---',
  '',
  '第二篇笔记正文内容，用于验证 Source 模式切换笔记不会残留旧工具栏或误改内容。',
].join('\n');

const ALL_NOTES: NoteMeta[] = [
  {
    vaultId: 'v1',
    path: '上线手册/API Gateway 2026.3 上线手册.md',
    title: 'API Gateway 2026.3 上线手册',
    folder: '上线手册',
    tags: ['release', 'api-gateway'],
    status: 'in_progress',
    priority: 'high',
    pinned: false,
    inTrash: false,
    updatedAt: Date.now(),
    createdAt: Date.now(),
    size: INITIAL_RAW.length,
    excerpt: 'API Gateway 2026.3 上线手册',
    checkTotal: 0,
    checkDone: 0,
    wordCount: 200,
    outlinks: [],
    backlinkCount: 0,
  },
  {
    vaultId: 'v1',
    path: '上线手册/第二篇对照笔记.md',
    title: '第二篇对照笔记',
    folder: '上线手册',
    tags: [],
    status: 'todo',
    priority: 'medium',
    pinned: false,
    inTrash: false,
    updatedAt: Date.now(),
    createdAt: Date.now(),
    size: SECOND_RAW.length,
    excerpt: '第二篇对照笔记',
    checkTotal: 0,
    checkDone: 0,
    wordCount: 40,
    outlinks: [],
    backlinkCount: 0,
  },
];

declare global {
  interface Window {
    setFixtureMode?: (m: 'live' | 'source') => void;
    setFixtureTheme?: (t: 'light' | 'dark') => void;
    setFixtureLang?: (l: 'zh' | 'en') => void;
    switchFixtureNote?: (idx: 0 | 1) => void;
    getFixtureLog?: () => { ai: string[]; extracted: string[]; raw: string; rawByNote: [string, string] };
    __yiConsoleBack?: () => boolean;
  }
}

function FixtureApp() {
  useContextMenu();
  const [raws, setRaws] = useState<[string, string]>([INITIAL_RAW, SECOND_RAW]);
  const [noteIdx, setNoteIdx] = useState<0 | 1>(0);
  const [mode, setMode] = useState<'live' | 'source'>('live');
  const [log, setLog] = useState<{ ai: string[]; extracted: string[] }>({ ai: [], extracted: [] });

  const raw = raws[noteIdx];
  const setRaw = (next: string) => {
    setRaws((prev) => (noteIdx === 0 ? [next, prev[1]] : [prev[0], next]));
  };

  window.setFixtureMode = (m) => setMode(m);
  window.setFixtureTheme = (th) => setTheme(th);
  window.setFixtureLang = (l) => setLangPref(l);
  window.switchFixtureNote = (idx) => setNoteIdx(idx);
  window.getFixtureLog = () => ({ ...log, raw, rawByNote: raws });

  const detail: NoteDetail = {
    meta: ALL_NOTES[noteIdx],
    raw,
    body: raw.replace(/^---[\s\S]*?---\n+/, ''),
    etag: `etag-${noteIdx + 1}`,
    frontmatter: { title: ALL_NOTES[noteIdx].title },
    outline: [
      { level: 2, text: '一、版本概览与线上基线', line: 9 },
      { level: 3, text: '1.1 版本基线对照', line: 11 },
    ],
    backlinks: [],
    unlinkedMentions: [],
    linkedSessions: [],
  };

  return (
    <div style={{ display: 'flex', height: '100vh', width: '100vw', background: 'var(--bg)' }}>
      {/* Simulate left app sidebar + notes explorer width (~335px) matching real desktop window */}
      <div
        className="fixture-explorer"
        tabIndex={0}
        style={{
          width: 335,
          flex: 'none',
          borderRight: '1px solid var(--hairline)',
          background: 'var(--surface)',
          padding: '16px 14px',
          display: 'flex',
          flexDirection: 'column',
          gap: 10,
        }}
      >
        <div style={{ fontWeight: 700, fontSize: 14 }}>Notes Explorer</div>
        <div style={{ fontSize: 12, color: 'var(--text-3)' }}>API Gateway 2026.3 上线手册</div>
        <div style={{ display: 'flex', gap: 6, marginTop: 8 }}>
          <button type="button" className="btn xs" onClick={() => setMode('live')}>
            Live
          </button>
          <button type="button" className="btn xs" onClick={() => setMode('source')}>
            Source
          </button>
        </div>
      </div>

      {/* Active NoteDocumentPane shell */}
      <div className="note-doc-pane" style={{ flex: 1, minWidth: 0, display: 'flex', flexDirection: 'column', height: '100vh' }}>
        <div
          className="ne-subbar"
          style={{
            height: 44,
            flex: 'none',
            borderBottom: '1px solid var(--hairline)',
            display: 'flex',
            alignItems: 'center',
            padding: '0 20px',
            fontSize: 12.5,
            color: 'var(--text-2)',
          }}
        >
          Notes / 上线手册 / API Gateway 2026.3 上线手册
        </div>
        <div className="ne-doc-scroll" style={{ flex: 1, overflowY: 'auto', padding: '24px 36px 80px' }}>
          <div style={{ maxWidth: 680, margin: '0 auto' }}>
            <h1 style={{ fontSize: 28, fontWeight: 700, margin: '0 0 16px', letterSpacing: '-0.02em' }}>
              API Gateway 2026.3 上线手册
            </h1>
            <NoteEditor
              detail={detail}
              mode={mode}
              allNotes={ALL_NOTES}
              allTags={['release', 'api-gateway']}
              onChangeRaw={setRaw}
              onOpenWikilink={() => {}}
              onAskAiSelection={(sel) => {
                setLog((prev) => ({ ...prev, ai: [...prev.ai, sel.text] }));
              }}
              onExtractSelection={(text, replaceWith) => {
                setLog((prev) => ({ ...prev, extracted: [...prev.extracted, text] }));
                replaceWith(`[[${text.slice(0, 12)}]]`);
              }}
            />
          </div>
        </div>
      </div>
      <Overlays />
    </div>
  );
}

setLangPref('zh');
setTheme('light');
createRoot(document.getElementById('root')!).render(<FixtureApp />);
