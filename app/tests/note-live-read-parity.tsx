// Browser E2E fixture verifying 0px visual parity and calm read-only ergonomics across Live <-> Read modes.
import { Suspense, lazy, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import '../src/back';
import '../src/scrollbars';
import { Lightbox } from '../src/components/Lightbox';
import { Overlays, useContextMenu } from '../src/components/Overlay';
import type { NoteEditorHandle, NoteEditorMode } from '../src/components/notes/NoteEditor';
import { PropertiesPanel } from '../src/components/notes/PropertiesPanel';
import { setLangPref } from '../src/i18n';
import type { NoteDetail, NoteMeta } from '../src/notes';
import { setTheme } from '../src/theme';
import '../src/styles.css';

// Mount NoteEditor through React.lazy + Suspense just like production NoteDocumentPane / NoteTabPane
// so Tiptap v3 + React 19 async Suspense mount races are always exercised by this E2E suite.
const NoteEditor = lazy(() => import('../src/components/notes/NoteEditor').then((m) => ({ default: m.NoteEditor })));

const INITIAL_RAW = [
  '---',
  'title: TCL Push Rust重构 4C24G 压测报告',
  'status: in_progress',
  'tags:',
  '  - release',
  '  - 1m-connections',
  '---',
  '',
  '## 七、生产容量配比与上线落地建议',
  '',
  '1. 单机 `mp-as` 规格与保护红线：`4C 24G` 在 100 万混合 TLS + `heartbeat.isReply=true` + `message.log` 按小时滚动下，8 小时均耗 CPU `29.1%`（峰值 `51.5%`）、剩余物理内存 `~6.8 GiB`。参考 [上线手册](上线手册/API.md) 与 [[Welcome]]。',
  '',
  '> 复测顺带识别的微小边际项：在 5 万推送打满 2C BS 的极端瞬时过载下，观测到 `-141 / 911,600 = -0.0155%` 极微量负向漂移。',
  '',
  '> [!TIP] 压测结论要点',
  '> 生产按每 2~3 台 `4C 8G` 独立 `mp-bs` 配比，可从容扛住级联重启洪峰并实现 BS 零掉线滚动发版。',
  '',
  '### 上线前检查清单',
  '',
  '- 混合列表普通说明项（不应渲染复选框）',
  '- [ ] 确认 `default_max_connections` 硬保护线设为 `1,150,000 ~ 1,200,000`',
  '- [x] 完成 100 万混合 TLS 长稳压测',
  '',
  '| 角色 | 推荐规格 | 8h 均值 CPU | 剩余内存 |',
  '| --- | --- | --- | --- |',
  '| mp-as | 4C 24G | 29.1% | ~6.8 GiB |',
  '| mp-bs | 4C 8G | 18.4% | ~4.2 GiB |',
  '',
  '```rust',
  'pub fn guard_session_close(login_time_ms: u64, disconnect_ms: u64) -> bool {',
  '    disconnect_ms >= login_time_ms',
  '}',
  '```',
  '',
  '```mermaid',
  'flowchart LR',
  '  Client[1M Clients] --> AS[mp-as 4C24G]',
  '  AS --> BS[mp-bs 4C8G]',
  '```',
  '',
  '以上为本期压测归档记录。',
  '',
  '> [!NOTE] 这是一段用于验证窄分屏只读模式下自动换行不溢出且不遮挡正文的超长 Callout 标题测试文本 2026-12-24',
  '> 长标题下方的正文首行应当完整可见且不被重叠遮挡。',
].join('\n');

const NOTE_META: NoteMeta = {
  vaultId: 'v1',
  path: 'TCL Push Rust重构 4C24G 压测报告.md',
  folder: '',
  title: 'TCL Push Rust重构 4C24G 压测报告',
  excerpt: '压测报告',
  status: 'in_progress',
  priority: 'high',
  pinned: false,
  tags: ['release', '1m-connections'],
  checksDone: 1,
  checksTotal: 2,
  createdAt: 1700000000000,
  updatedAt: 1700000000000,
  sizeBytes: INITIAL_RAW.length,
  etag: 'e1',
  sessions: [],
  inTrash: false,
};

declare global {
  interface Window {
    setFixtureMode?: (m: NoteEditorMode) => void;
    setFixtureTheme?: (t: 'light' | 'dark') => void;
    setFixtureRejectChecks?: (reject: boolean) => void;
    setFixtureFind?: (search: string) => { total: number; replaceable: number };
    getFixtureFindState?: () => { total: number; replaceable: number };
    getFixtureLog?: () => { toggledChecks: Array<{ line: number; checked: boolean }>; openedLinks: string[] };
  }
}

function toggleCheckboxAtLine(raw: string, lineNo: number, checked: boolean): string {
  const lines = raw.split('\n');
  const idx = lineNo - 1;
  if (idx >= 0 && idx < lines.length) {
    lines[idx] = lines[idx].replace(/\[[ xX]\]/, checked ? '[x]' : '[ ]');
  }
  return lines.join('\n');
}

function FixtureApp() {
  useContextMenu();
  const params = new URLSearchParams(window.location.search);
  const initModeParam = params.get('mode');
  const initialMode: NoteEditorMode =
    initModeParam === 'read' || initModeParam === 'source' ? initModeParam : 'live';
  const nonCanonical = params.get('nonCanonical') === '1';
  const [raw, setRaw] = useState(() =>
    nonCanonical ? INITIAL_RAW.replace('\n\n## 七、', '\n\n\n\n## 七、').replace('\n\n> ', '\n\n\n> ') : INITIAL_RAW,
  );
  const [mode, setMode] = useState<NoteEditorMode>(initialMode);
  const [rejectChecks, setRejectChecks] = useState(false);
  const [toggledChecks, setToggledChecks] = useState<Array<{ line: number; checked: boolean }>>([]);
  const [openedLinks, setOpenedLinks] = useState<string[]>([]);
  const [findSummary, setFindSummary] = useState<{ total: number; replaceable: number }>({ total: 0, replaceable: 0 });
  const editorRef = useRef<NoteEditorHandle>(null);

  window.setFixtureMode = (m) => setMode(m);
  window.setFixtureTheme = (th) => setTheme(th);
  window.setFixtureRejectChecks = (r) => setRejectChecks(r);
  window.setFixtureFind = (search) => {
    const st = editorRef.current?.setFindQuery(
      search ? { search, replace: '', caseSensitive: false, wholeWord: false, regexp: false } : null,
      { jump: true },
    );
    return { total: st?.total ?? 0, replaceable: st?.replaceable ?? 0 };
  };
  window.getFixtureFindState = () => findSummary;
  window.getFixtureLog = () => ({ toggledChecks, openedLinks });

  const detail: NoteDetail = {
    meta: NOTE_META,
    raw,
    body: raw.replace(/^---[\s\S]*?---\n+/, ''),
    properties: { title: NOTE_META.title, status: 'in_progress', tags: ['release', '1m-connections'] },
    outline: [],
    outlinks: [],
    backlinks: [],
    unlinkedMentions: [],
    frontmatterLines: 7,
  };

  return (
    <div className="notes-shell" style={{ height: '100vh', width: '100vw' }}>
      <div className="notes-main">
        <div className="ne-tabs-bar" style={{ padding: '0 14px', justifyContent: 'space-between' }}>
          <span style={{ fontSize: 12.5, fontWeight: 600, color: 'var(--text)' }}>{NOTE_META.title}</span>
          <div className="ne-mode-seg" role="group">
            <button type="button" className={`ne-mode-btn ${mode === 'live' ? 'active' : ''}`} onClick={() => setMode('live')}>
              实时预览
            </button>
            <button type="button" className={`ne-mode-btn ${mode === 'source' ? 'active' : ''}`} onClick={() => setMode('source')}>
              源码
            </button>
            <button type="button" className={`ne-mode-btn ${mode === 'read' ? 'active' : ''}`} onClick={() => setMode('read')}>
              阅读
            </button>
          </div>
        </div>
        <div className="ne-doc-scroll">
          <div className="ne-doc-canvas">
            <textarea
              rows={1}
              readOnly={mode === 'read'}
              className="ne-title ne-title-input"
              value={NOTE_META.title}
              onChange={() => {}}
            />
            <PropertiesPanel
              meta={NOTE_META}
              properties={detail.properties}
              readOnly={mode === 'read'}
              onPatch={() => {}}
            />
            <Suspense fallback={null}>
              <NoteEditor
                ref={editorRef}
                detail={detail}
                mode={mode}
                allNotes={[NOTE_META]}
                allTags={['release', '1m-connections']}
                onChangeRaw={setRaw}
                onOpenWikilink={(target) => setOpenedLinks((cur) => [...cur, target])}
                onToggleReadCheck={(line, checked) => {
                  if (rejectChecks) return false;
                  setToggledChecks((cur) => [...cur, { line, checked }]);
                  setRaw((cur) => toggleCheckboxAtLine(cur, line, checked));
                  return true;
                }}
                onFindStateChange={(st) => setFindSummary({ total: st.total, replaceable: st.replaceable })}
              />
            </Suspense>
          </div>
        </div>
      </div>
      <Overlays />
      <Lightbox />
    </div>
  );
}

setLangPref('zh');
setTheme('light');
createRoot(document.getElementById('root')!).render(<FixtureApp />);
