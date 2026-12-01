// Browser E2E fixture mounting real PromptStickyBar with realistic chat layout for reverse-chronological history dropdown tests.
import { useState } from 'react';
import { createRoot } from 'react-dom/client';
import '@fontsource-variable/inter';
import { handleBack } from '../src/back';
import { Icon, ToolBadge } from '../src/components/Icon';
import { Overlays } from '../src/components/Overlay';
import { PromptStickyBar, buildPromptEntries, type PromptEntry } from '../src/components/PromptNav';
import { serializeContextMessage } from '../src/contextRefs';
import { setLangPref, useLang } from '../src/i18n';
import { setTheme } from '../src/theme';
import type { UserMessageSummary } from '../src/types';
import '../src/styles.css';

type ScenarioName = 'short5' | 'long5' | 'single1' | 'single1Fallback' | 'fallbackOldDaemon';

interface FixtureCall {
  type: 'jump' | 'step' | 'refill' | 'loadOlder' | 'toggleOutline';
  seq?: number;
  delta?: -1 | 1;
}

const calls: FixtureCall[] = [];

const now = new Date();
const todayAt = (h: number, m: number) =>
  new Date(now.getFullYear(), now.getMonth(), now.getDate(), h, m).getTime();
const daysAgoAt = (days: number, h: number, m: number) =>
  new Date(now.getFullYear(), now.getMonth(), now.getDate() - days, h, m).getTime();

const SHORT_5_RAW: UserMessageSummary[] = [
  { seq: 10, ts: daysAgoAt(1, 21, 18), text: '看下这个问题，macOS 下打开 svg 和 png 图片预览失败', images: 1 },
  { seq: 20, ts: todayAt(9, 34), text: '给 previewSupport 补一下单测，覆盖 svg 和 png 场景' },
  { seq: 30, ts: todayAt(9, 51), text: '图片预览在 macOS 自定义协议下会裂图，排查一下原因并修复' },
  { seq: 40, ts: todayAt(10, 6), text: '把 FilePanel.tsx 和 file-panel.md 的改动一起核对下，确认没有冲突' },
  { seq: 50, ts: todayAt(10, 12), text: '拉下远程main的代码，看下有没有冲突，然后提交到main，并push' },
];

const LONG_PROMPT_TEXT = serializeContextMessage(
  '图片预览在 macOS 自定义协议下会裂图，排查一下原因并修复，\n另外看下 FilePanel.tsx 和 ImageView 在 SVG/PNG 回退逻辑上有没有遗漏，\n修完后顺便补一下对应的单元测试。',
  [
    {
      id: 'ref-fp',
      kind: 'code',
      path: 'app/src/components/FilePanel.tsx',
      fromLine: 112,
      toLine: 145,
      content: 'const previewUrl = resolvePreviewSrc(hostId, file);',
    },
    {
      id: 'ref-ps',
      kind: 'code',
      path: 'app/src/previewSupport.ts',
      fromLine: 18,
      toLine: 44,
      content: 'export function shouldUseCustomScheme(mime: string) {\n  return true;\n}',
    },
  ],
);

const LONG_TRUNCATED_SINGLE_LINE =
  '这是一个故意写得很长很长用于在窄栏和桌面端触发单行省略号截断判断的提示词，用来验证截断时展开详情区可以完整展示全文内容而不被切掉。';

const LONG_5_RAW: UserMessageSummary[] = [
  { seq: 10, ts: daysAgoAt(1, 22, 55), text: '开始排查 macOS 图片预览问题，先看下 ahfs 协议实现' },
  { seq: 20, ts: daysAgoAt(1, 23, 18), text: '复现一下 macOS 下自定义协议加载本地图片报错日志' },
  { seq: 30, ts: daysAgoAt(1, 23, 45), text: LONG_PROMPT_TEXT, images: 1 },
  { seq: 40, ts: todayAt(9, 42), text: LONG_TRUNCATED_SINGLE_LINE },
  { seq: 50, ts: todayAt(10, 12), text: '拉下远程main的代码，看下有没有冲突，然后提交到main，并push' },
];

const SINGLE_1_RAW: UserMessageSummary[] = [
  { seq: 10, ts: todayAt(10, 12), text: '拉下远程main的代码，看下有没有冲突，然后提交到main，并push' },
];

const FALLBACK_RAW: UserMessageSummary[] = [
  { seq: 20, ts: todayAt(9, 34), text: '给 previewSupport 补一下单测，覆盖 svg 和 png 场景' },
  { seq: 30, ts: todayAt(9, 51), text: '图片预览在 macOS 自定义协议下会裂图，排查一下原因并修复' },
  { seq: 40, ts: todayAt(10, 12), text: '拉下远程main的代码，看下有没有冲突，然后提交到main，并push' },
];

interface FixtureState {
  scenario: ScenarioName;
  activeSeq: number;
  mobile: boolean;
  jumpingSeq: number | null;
  stageHeight: number | null;
}

let updateFixture: (fn: (prev: FixtureState) => FixtureState) => void = () => {};

function getScenarioConfig(s: ScenarioName) {
  switch (s) {
    case 'short5':
      return {
        raw: SHORT_5_RAW,
        loadedSeqs: new Set([20, 30, 40, 50]),
        hasMore: false,
        fullIndexed: true,
        defaultActive: 50,
      };
    case 'long5':
      return {
        raw: LONG_5_RAW,
        loadedSeqs: new Set([30, 40, 50]),
        hasMore: false,
        fullIndexed: true,
        defaultActive: 30,
      };
    case 'single1':
      return {
        raw: SINGLE_1_RAW,
        loadedSeqs: new Set([10]),
        hasMore: false,
        fullIndexed: true,
        defaultActive: 10,
      };
    case 'single1Fallback':
      return {
        raw: SINGLE_1_RAW,
        loadedSeqs: new Set([10]),
        hasMore: true,
        fullIndexed: false,
        defaultActive: 10,
      };
    case 'fallbackOldDaemon':
      return {
        raw: FALLBACK_RAW,
        loadedSeqs: new Set([20, 30, 40]),
        hasMore: true,
        fullIndexed: false,
        defaultActive: 40,
      };
  }
}

Object.assign(window, {
  fixtureCalls: calls,
  setLangPref,
  setTheme,
  handleBack,
  clearFixtureCalls: () => {
    calls.length = 0;
  },
  setScenario: (scenario: ScenarioName) => {
    const cfg = getScenarioConfig(scenario);
    updateFixture((prev) => ({
      ...prev,
      scenario,
      activeSeq: cfg.defaultActive,
      jumpingSeq: null,
    }));
  },
  setActiveSeq: (activeSeq: number) => {
    updateFixture((prev) => ({ ...prev, activeSeq }));
  },
  setMobileMode: (mobile: boolean) => {
    updateFixture((prev) => ({ ...prev, mobile }));
  },
  setJumpingSeq: (jumpingSeq: number | null) => {
    updateFixture((prev) => ({ ...prev, jumpingSeq }));
  },
  setStageHeight: (stageHeight: number | null) => {
    updateFixture((prev) => ({ ...prev, stageHeight }));
  },
});

function Fixture() {
  const [, lang] = useLang();
  const [st, setSt] = useState<FixtureState>({
    scenario: 'short5',
    activeSeq: 50,
    mobile: window.innerWidth <= 760,
    jumpingSeq: null,
    stageHeight: null,
  });
  updateFixture = setSt;

  const cfg = getScenarioConfig(st.scenario);
  const prompts = buildPromptEntries(cfg.raw, cfg.loadedSeqs, true, {
    images: (n) => (lang === 'en' ? `[${n} image(s)]` : `[${n} 张图片]`),
    refs: (n) => (lang === 'en' ? `[${n} ref(s)]` : `[${n} 个引用]`),
    empty: lang === 'en' ? '[Empty prompt]' : '[空提问]',
  });

  const stepPrompt = (delta: -1 | 1) => {
    calls.push({ type: 'step', delta });
    const idx = prompts.findIndex((p) => p.seq === st.activeSeq);
    const cur = idx >= 0 ? idx : prompts.length - 1;
    const next = prompts[Math.max(0, Math.min(prompts.length - 1, cur + delta))];
    if (next) setSt((prev) => ({ ...prev, activeSeq: next.seq }));
  };

  return (
    <div className="app" style={{ height: '100vh', minHeight: 0 }}>
      <aside className="sidebar hide-mobile" style={{ width: 224, padding: '14px 10px', display: 'flex', flexDirection: 'column', gap: 4 }}>
        <div className="host-name" style={{ padding: '4px 10px 10px' }}>Yi Console</div>
        <div className="project-name" style={{ padding: '8px 10px 4px' }}>yi-console</div>
        <div className="session-row active" style={{ display: 'flex', alignItems: 'center', gap: 8, padding: '6px 10px', borderRadius: 8, background: 'var(--side-active)' }}>
          <ToolBadge tool="antigravity" size={16} />
          <span className="session-title truncate">看下这个问题，macOS…</span>
        </div>
      </aside>
      <main className="main" style={{ minHeight: 0, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
        <div className="session-view" style={{ flex: 1, minHeight: 0, display: 'flex', flexDirection: 'column' }}>
          <header className="session-head">
            <ToolBadge tool="antigravity" size={20} />
            <div className="session-meta">
              <div className="session-name truncate">看下这个问题，macOS 图片预览</div>
              <div className="muted small truncate">空闲 · Antigravity · 34.1M tokens</div>
            </div>
            <button className="icon-btn" type="button" title="More">
              <Icon name="more" size={18} />
            </button>
          </header>
          <div className="session-body-split">
            <div className="session-chat-col">
              <div
                className="chat-stage"
                style={st.stageHeight != null ? { flex: 'none', height: st.stageHeight, maxHeight: st.stageHeight } : undefined}
              >
                <PromptStickyBar
                  prompts={prompts}
                  activeSeq={st.activeSeq}
                  visible
                  mobile={st.mobile}
                  outlineOpen={false}
                  hasRail={!st.mobile}
                  hostId="local"
                  sessionId={`fixture-${st.scenario}`}
                  cwd="/data/git/yi-console"
                  jumpingSeq={st.jumpingSeq}
                  hasMore={cfg.hasMore}
                  fullIndexed={cfg.fullIndexed}
                  loadingIndex={false}
                  loadingOlder={false}
                  onJump={(seq) => {
                    calls.push({ type: 'jump', seq });
                  }}
                  onStep={stepPrompt}
                  onToggleOutline={() => {
                    calls.push({ type: 'toggleOutline' });
                  }}
                  onRefill={(entry: PromptEntry) => {
                    calls.push({ type: 'refill', seq: entry.seq });
                  }}
                  onLoadOlder={() => {
                    calls.push({ type: 'loadOlder' });
                  }}
                />
                <div className="chat" style={{ padding: '60px 28px 24px', overflowY: 'auto' }}>
                  <div className="chat-inner" style={{ maxWidth: 768, margin: '0 auto', display: 'flex', flexDirection: 'column', gap: 14 }}>
                    <div className="msg-assistant modern">
                      <div className="md">
                        <p>其中 <code>b90fad1</code> 也修改了 <code>FilePanel.tsx</code> 与 <code>file-panel.md</code>，但与本次图片/PDF 预览及 <code>ImageView</code> 改动位置完全不重叠。</p>
                        <p>执行 <code>git rebase origin/main</code> 无任何文本或逻辑冲突，一次性顺利完成变基。</p>
                        <p><strong>2. 提交与推送结果</strong></p>
                        <ul>
                          <li>提交哈希：<code>bd693f3</code></li>
                          <li>提交信息：<code>fix(file-panel,macos): fall back to fs.read for custom-scheme previews</code></li>
                          <li>包含文件（7 个，+364 / -11）：</li>
                        </ul>
                        <ul>
                          <li><code>lib.rs</code></li>
                          <li><code>Browser.tsx</code></li>
                          <li><code>FilePanel.tsx</code></li>
                          <li><code>FilePreview.tsx</code></li>
                          <li><code>previewSupport.ts</code></li>
                          <li><code>preview-support.test.mjs</code></li>
                          <li><code>file-panel.md</code></li>
                        </ul>
                        <p><strong>推送验证：</strong>已在主工作区 <code>/data/git/yi-console</code> fast-forward 更新 <code>main</code> 并成功推送至 <code>origin/main</code>。</p>
                      </div>
                    </div>
                  </div>
                </div>
              </div>
              <div className="composer-wrap" style={{ padding: '8px 28px 14px' }}>
                <div className="composer" style={{ maxWidth: 768, margin: '0 auto', padding: '10px 14px' }}>
                  <div className="muted">输入消息，Enter 发送；/ 命令和片段，@ 引用文件</div>
                </div>
              </div>
            </div>
          </div>
        </div>
      </main>
      <Overlays />
    </div>
  );
}

setLangPref('zh');
createRoot(document.getElementById('root')!).render(<Fixture />);
