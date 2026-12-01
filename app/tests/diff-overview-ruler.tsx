// Browser regression fixture for Left Diff Overview Ruler in unified, split, collapsed, and AI review modes.
import { useEffect, useMemo, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { MergeDiff, type InlineReviewPlacement, type MergeDiffHandle } from '../src/components/MergeDiff';
import { Icon } from '../src/components/Icon';
import { setLangPref } from '../src/i18n';
import { setTheme } from '../src/theme';
import type { GotoTarget } from '../src/components/CodeEditor';
import type { DiffRulerStats } from '../src/diffOverviewModel';
import '../src/styles.css';

function buildFixtureTexts(): { oldText: string; newText: string } {
  const base: string[] = [];
  for (let i = 1; i <= 90; i++) {
    base.push(`export function step_${String(i).padStart(3, '0')}(input: number): number {`);
    base.push(`  const factor = ${i % 7 + 1};`);
    base.push(`  return input * factor + ${i};`);
    base.push(`}`);
  }
  const linesA = [...base];
  const linesB = [...base];

  // Hunk 5 (~line 336): pure addition
  linesB.splice(336, 0, '  // Added trailing guard', '  if (input < 0) return 0;');

  // Hunk 4 (~line 260): modification (delete 2, add 3)
  linesB.splice(260, 2, '  const mode = "strict";', '  const capped = Math.min(input * 2, 1024);', '  return capped;');

  // Hunk 3 (~line 180): pure deletion (delete 3 lines)
  linesB.splice(180, 3);

  // Hunk 2 (~line 96): modification (delete 2, add 3)
  linesB.splice(96, 2, '  const timeoutMs = 1500;', '  const retryBudget = 3;', '  return input + timeoutMs * retryBudget;');

  // Hunk 1 (~line 14): pure addition
  linesB.splice(14, 0, '  const normalized = Math.max(0, input);', '  if (normalized === 0) return 1;');

  return { oldText: linesA.join('\n'), newText: linesB.join('\n') };
}

const { oldText, newText } = buildFixtureTexts();
const LAST_NEW_LINE = newText.split('\n').length;

const REVIEWS: InlineReviewPlacement[] = [
  { id: 'rev-1', line: 130, severity: 'high', title: 'Validate timeoutMs overflow' },
  { id: 'rev-2', line: 300, severity: 'medium', title: 'Extract strict cap constant' },
];

const EDGE_REVIEWS: InlineReviewPlacement[] = [
  { id: 'rev-top', line: 1, severity: 'high', title: 'Top boundary review' },
  { id: 'rev-bot', line: LAST_NEW_LINE, severity: 'low', title: 'Bottom boundary review' },
];

const params = new URLSearchParams(location.search);
setLangPref(params.get('lang') === 'en' ? 'en' : 'zh');
setTheme(params.get('theme') === 'light' ? 'light' : 'dark');

type FixtureMode = 'normal' | 'normal-alt' | 'same' | 'new-file' | 'new-file-review';

function Fixture() {
  const mergeRef = useRef<MergeDiffHandle>(null);
  const [layout, setLayout] = useState<'unified' | 'split'>(params.get('layout') === 'split' ? 'split' : 'unified');
  const [collapse, setCollapse] = useState(params.get('collapse') === '1');
  const [mode, setMode] = useState<FixtureMode>('normal');
  const [override, setOverride] = useState<{ rev: number; same: boolean; readOnly: boolean } | null>(null);
  const [stats, setStats] = useState<DiffRulerStats>({ activeIndex: -1, total: 0 });
  const [goto, setGoto] = useState<GotoTarget | null>(null);
  const [focusedReview, setFocusedReview] = useState('');

  useEffect(() => {
    setStats({ activeIndex: -1, total: 0 });
  }, [mode]);

  useEffect(() => {
    const win = window as unknown as {
      __setFixtureRevSame?: (ro: boolean) => void;
      __clearFixtureOverride?: () => void;
    };
    win.__setFixtureRevSame = (ro: boolean) => setOverride((cur) => ({ rev: (cur?.rev ?? 0) + 1, same: true, readOnly: ro }));
    win.__clearFixtureOverride = () => setOverride(null);
    return () => {
      delete win.__setFixtureRevSame;
      delete win.__clearFixtureOverride;
    };
  }, []);

  const { a, b, readOnly, markers } = useMemo(() => {
    if (override?.same) return { a: newText, b: newText, readOnly: override.readOnly, markers: [] as InlineReviewPlacement[] };
    if (mode === 'normal-alt') return { a: oldText, b: newText, readOnly: false, markers: EDGE_REVIEWS };
    if (mode === 'same') return { a: newText, b: newText, readOnly: true, markers: [] as InlineReviewPlacement[] };
    if (mode === 'new-file') return { a: '', b: newText, readOnly: false, markers: [] as InlineReviewPlacement[] };
    if (mode === 'new-file-review') return { a: '', b: newText, readOnly: false, markers: REVIEWS };
    return { a: oldText, b: newText, readOnly: false, markers: REVIEWS };
  }, [mode, override]);

  return (
    <div className="app" style={{ height: '100vh', display: 'flex', flexDirection: 'column' }}>
      <div className="main" style={{ flex: 1, minHeight: 0, display: 'flex', margin: 0 }}>
        <div className="file-panel" style={{ width: '100%', maxWidth: 'none', flex: 1 }}>
          <div className="wp-head" style={{ padding: '4px 10px' }}>
            <div className="wp-crumbs">
              <span className="wp-crumb">src</span>
              <span className="wp-crumb-sep"><Icon name="chevron" size={11} /></span>
              <span className="wp-crumb cur">MergeDiff.tsx</span>
            </div>
            <div className="wp-actions">
              <div className="seg wp-seg">
                {(['normal', 'normal-alt', 'same', 'new-file', 'new-file-review'] as FixtureMode[]).map((m) => (
                  <button
                    key={m}
                    id={`mode-${m}`}
                    type="button"
                    className={mode === m ? 'active' : ''}
                    onClick={() => {
                      setMode(m);
                      setOverride(null);
                      setGoto(null);
                    }}
                  >
                    {m}
                  </button>
                ))}
              </div>
              <span id="focused-review" className="muted small" data-testid="focused-review">
                {focusedReview}
              </span>
              {stats.total > 0 && (
                <span className="wp-diff-cnt" data-testid="diff-counter">
                  {`${Math.max(1, stats.activeIndex + 1)} / ${stats.total}`}
                </span>
              )}
              <button
                id="btn-prev"
                type="button"
                className="icon-btn"
                title="Previous change"
                onClick={() => mergeRef.current?.prev()}
              >
                <Icon name="up" size={14} />
              </button>
              <button
                id="btn-next"
                type="button"
                className="icon-btn"
                title="Next change"
                onClick={() => mergeRef.current?.next()}
              >
                <Icon name="down" size={14} />
              </button>
              <button
                id="btn-collapse"
                type="button"
                className={`icon-btn ${collapse ? 'active' : ''}`}
                title="Collapse unchanged"
                onClick={() => setCollapse((v) => !v)}
              >
                <Icon name={collapse ? 'unfold-all' : 'fold-all'} size={14} />
              </button>
              <button
                id="btn-layout"
                type="button"
                className={`icon-btn ${layout === 'split' ? 'active' : ''}`}
                title="Toggle split/unified"
                onClick={() => setLayout((v) => (v === 'split' ? 'unified' : 'split'))}
              >
                <Icon name={layout === 'split' ? 'rows' : 'columns'} size={14} />
              </button>
            </div>
          </div>
          <div className="wp-body">
            <div className="wp-main">
              <div className="wp-diff wp-diff-full">
                <MergeDiff
                  ref={mergeRef}
                  docKey={`fixture-${mode}-r${override?.rev ?? 0}`}
                  a={a}
                  b={b}
                  filename="MergeDiff.tsx"
                  layout={layout}
                  collapse={collapse}
                  wrap={false}
                  readOnly={readOnly}
                  goto={goto}
                  onChunksChange={setStats}
                  reviewMarkers={markers}
                  inlineReviews={markers}
                  onFocusReview={(id, line) => {
                    setFocusedReview(`${id}@${line}`);
                    setGoto({ line, n: Date.now() });
                  }}
                  renderInlineReview={(id) => {
                    const found = markers.find((it) => it.id === id);
                    if (!found) return null;
                    return (
                      <div
                        style={{
                          padding: '6px 10px',
                          margin: '4px 0',
                          borderRadius: 6,
                          border: '1px solid var(--border-2)',
                          background: 'var(--bg-2)',
                          fontSize: 12,
                        }}
                      >
                        <strong>[{found.severity}]</strong> {found.title}
                      </div>
                    );
                  }}
                />
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}

createRoot(document.getElementById('root')!).render(<Fixture />);
