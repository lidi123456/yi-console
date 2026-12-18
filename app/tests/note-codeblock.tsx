// Browser E2E fixture for Notes code block rendering (no line wrapping + horizontal scrollbar across Live & Read modes).
import { useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import '../src/back';
import '../src/scrollbars';
import { Overlays, useContextMenu } from '../src/components/Overlay';
import { NoteEditor, type NoteEditorHandle, type NoteEditorMode } from '../src/components/notes/NoteEditor';
import { setLangPref } from '../src/i18n';
import type { NoteDetail, NoteMeta } from '../src/notes';
import { setTheme } from '../src/theme';
import '../src/styles.css';

const INITIAL_RAW = [
  '---',
  'title: 代码块横向滚动测试',
  '---',
  '',
  '发布配置后再重启服务：',
  '',
  '```properties',
  'code.review.scheduler.enabled=true',
  'agent.config.re-review-public-base-url=https://demo-review-gateway.api.example.invalid/demo-review-assistant-api',
  'agent.config.re-review-link-secret=example_dummy_secret_0000000000000000000000000000000000000000_tail01',
  '```',
  '',
  '短代码块不应出现多余横向滚动条：',
  '',
  '```typescript',
  'const enabled = true;',
  'console.log(enabled);',
  '```',
  '',
  '> [!NOTE] Callout 内长代码块',
  '> ```bash',
  '> curl -H "Authorization: Bearer example_dummy_token_000000000000000000000000000000000000000000" https://demo-review-gateway.api.example.invalid/demo-review-assistant-api/v1/health/details?verbose=true',
  '> ```',
  '',
  '- [ ] 任务列表内的长代码块：',
  '  ```json',
  '  {"service":"demo-review-assistant-api","endpoint":"https://demo-review-gateway.api.example.invalid/demo-review-assistant-api/v1/review/webhook","secretTail":"tail01"}',
  '  ```',
].join('\n');

const NOTE_META: NoteMeta = {
  vaultId: 'v1',
  path: '测试/代码块横向滚动测试.md',
  folder: '测试',
  title: '代码块横向滚动测试',
  excerpt: '代码块横向滚动测试',
  status: 'in_progress',
  priority: 'medium',
  pinned: false,
  tags: ['notes', 'code'],
  checksDone: 0,
  checksTotal: 1,
  createdAt: Date.now(),
  updatedAt: Date.now(),
  sizeBytes: INITIAL_RAW.length,
  etag: 'etag-1',
  sessions: [],
  inTrash: false,
};

declare global {
  interface Window {
    setFixtureMode?: (m: NoteEditorMode) => void;
    setFixtureTheme?: (t: 'light' | 'dark') => void;
    setFixtureFind?: (search: string) => void;
    getFixtureRaw?: () => string;
  }
}

function FixtureApp() {
  useContextMenu();
  const [raw, setRaw] = useState(INITIAL_RAW);
  const [mode, setMode] = useState<NoteEditorMode>('live');
  const editorRef = useRef<NoteEditorHandle>(null);

  window.setFixtureMode = (m) => setMode(m);
  window.setFixtureTheme = (th) => setTheme(th);
  window.setFixtureFind = (search) => {
    editorRef.current?.setFindQuery(
      search ? { search, replace: '', caseSensitive: false, wholeWord: false, regexp: false } : null,
      { jump: true },
    );
  };
  window.getFixtureRaw = () => raw;

  const detail: NoteDetail = {
    meta: NOTE_META,
    raw,
    body: raw.replace(/^---[\s\S]*?---\n+/, ''),
    properties: { title: NOTE_META.title },
    outline: [],
    outlinks: [],
    backlinks: [],
    unlinkedMentions: [],
    frontmatterLines: 3,
  };

  return (
    <div className="notes-shell" style={{ height: '100vh', width: '100vw' }}>
      <div className="notes-main">
        <div className="ne-subbar" style={{ height: 42, display: 'flex', alignItems: 'center', gap: 8, padding: '0 20px', borderBottom: '1px solid var(--hairline)' }}>
          <span style={{ fontSize: 12.5, color: 'var(--text-2)' }}>Notes / 测试 / 代码块横向滚动测试</span>
          <div style={{ marginLeft: 'auto', display: 'flex', gap: 6 }}>
            <button type="button" className="btn xs" onClick={() => setMode('live')}>Live</button>
            <button type="button" className="btn xs" onClick={() => setMode('read')}>Read</button>
          </div>
        </div>
        <div className="ne-doc-scroll">
          <div className="ne-doc-canvas">
            <NoteEditor
              ref={editorRef}
              detail={detail}
              mode={mode}
              allNotes={[NOTE_META]}
              allTags={['notes', 'code']}
              onChangeRaw={setRaw}
              onOpenWikilink={() => {}}
              onToggleReadCheck={() => {}}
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
