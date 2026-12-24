// Browser regression fixture for MergeDiff left-gutter "+" commenting, multi-line drag, in-flow composer,
// EOF deleted chunks, side-specific filenames, layout/collapse transitions, virtualization focus safety, and hunk right-click menu.
import { useMemo, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { MergeDiff, type DiffSnippet, type InlineReviewPlacement, type MergeDiffHandle } from '../src/components/MergeDiff';
import { buildEditorContextMenu } from '../src/components/filepanel/fileMenus';
import { Overlays } from '../src/components/Overlay';
import { setLangPref } from '../src/i18n';
import { setTheme } from '../src/theme';
import '../src/styles.css';

const BASE_OLD_LINES = [
  'export function NotesView() {',
  '  const listWidth = 260;',
  '  return (',
  '    <div',
  '      className="note-col-resizer"',
  '      role="separator"',
  '      aria-orientation="vertical"',
  '      title="Resize pane"',
  '      onMouseDown={(e) => startPaneResize(e, "list", listWidth)}',
  '      onDoubleClick={() => setListWidth(260)}',
  '    />',
  '  );',
  '}',
  '',
  'export function helperA(x: number) {',
  '  const base = x + 1;',
  '  return base * 2;',
  '}',
];

const BASE_NEW_LINES = [
  'export function NotesView() {',
  '  const listWidth = 260;',
  '  return (',
  '    <div',
  '      className="note-col-resizer"',
  '      role="separator"',
  '      aria-orientation="vertical"',
  '      title="Resize pane"',
  '      onPointerDown={(e) => {',
  '        startPaneResize(e, "list", listWidth);',
  '      }}',
  '      onDoubleClick={() => setListWidth(260)}',
  '    />',
  '  );',
  '}',
  '',
  'export function helperA(x: number) {',
  '  const base = Math.max(0, x + 1);',
  '  const clamped = Math.min(base * 2, 100);',
  '  return clamped;',
  '}',
];

const TRAILING_DELETED_LINES = [
  '',
  'export function legacyRemovedFooter() {',
  '  return "deleted-at-eof";',
  '}',
];

const LONG_UNCHANGED_LINES = Array.from({ length: 160 }, (_, i) => `export const unchangedPad_${i + 1} = ${i + 1};`);

const params = new URLSearchParams(location.search);
const isLong = params.get('mode') === 'long';
setLangPref(params.get('lang') === 'zh' ? 'zh' : 'en');
setTheme(params.get('theme') === 'dark' ? 'dark' : 'light');

const OLD_TEXT = isLong
  ? [...BASE_OLD_LINES, ...LONG_UNCHANGED_LINES, ...TRAILING_DELETED_LINES].join('\n')
  : [...BASE_OLD_LINES, ...TRAILING_DELETED_LINES].join('\n');
const NEW_TEXT = isLong
  ? [...BASE_NEW_LINES, ...LONG_UNCHANGED_LINES].join('\n')
  : BASE_NEW_LINES.join('\n');

interface SavedComment {
  id: string;
  fromLine: number;
  toLine: number;
  side?: 'a' | 'b' | 'del-file';
  comment: string;
  kind: 'diff' | 'code';
}

function Fixture() {
  const mergeRef = useRef<MergeDiffHandle>(null);
  const [layout, setLayout] = useState<'unified' | 'split'>(params.get('layout') === 'split' ? 'split' : 'unified');
  const [collapse, setCollapse] = useState(params.get('collapse') === '1');
  const [comments, setComments] = useState<SavedComment[]>([]);
  const [addedContexts, setAddedContexts] = useState<DiffSnippet[]>([]);
  const [copiedHunks, setCopiedHunks] = useState<string[]>([]);

  const inlineReviews = useMemo<InlineReviewPlacement[]>(
    () =>
      comments.map((c) => ({
        id: c.id,
        line: c.toLine,
        side: c.side === 'a' ? 'a' : 'b',
        severity: 'low',
        title: c.comment,
      })),
    [comments],
  );

  const menu = useMemo(
    () =>
      buildEditorContextMenu('/repo/src/NotesView.tsx', undefined, {
        standalone: false,
        wrap: false,
        nameOf: () => 'NotesView.tsx',
        rel: () => 'src/NotesView.tsx',
        onOpenQuick: () => {},
        onPushContextRef: (_p, snip) => setAddedContexts((cur) => [...cur, snip]),
        onAddToChat: () => {},
        onCopy: (txt) => setCopiedHunks((cur) => [...cur, txt]),
        onToggleWrap: () => {},
      }),
    [],
  );

  return (
    <div className="app" style={{ height: '100vh', display: 'flex', flexDirection: 'column' }}>
      <div className="main" style={{ flex: 1, minHeight: 0, display: 'flex', margin: 0 }}>
        <div className="file-panel" style={{ width: '100%', maxWidth: 'none', flex: 1 }}>
          <div className="wp-head" style={{ padding: '4px 10px' }}>
            <div className="wp-crumbs">
              <span className="wp-crumb">src</span>
              <span className="wp-crumb cur">NotesView.tsx</span>
            </div>
            <div className="wp-actions">
              <button
                id="btn-collapse"
                type="button"
                className="btn small"
                onClick={() => setCollapse((v) => !v)}
              >
                {collapse ? 'collapsed' : 'expanded'}
              </button>
              <button
                id="btn-layout"
                type="button"
                className="btn small"
                onClick={() => setLayout((v) => (v === 'split' ? 'unified' : 'split'))}
              >
                {layout}
              </button>
              <span data-testid="comment-count">{comments.length}</span>
              <span data-testid="context-count">{addedContexts.length}</span>
              <span data-testid="copied-count">{copiedHunks.length}</span>
              <span data-testid="last-copied">{copiedHunks[copiedHunks.length - 1] ?? ''}</span>
            </div>
          </div>
          <div className="wp-body">
            <div className="wp-main">
              <div className="wp-diff wp-diff-full">
                <MergeDiff
                  ref={mergeRef}
                  docKey={isLong ? 'gutter-fixture-long' : 'gutter-fixture'}
                  a={OLD_TEXT}
                  b={NEW_TEXT}
                  filename="NotesView.tsx"
                  sideAFilename="OldNotesView.tsx"
                  sideBFilename="NotesView.tsx"
                  layout={layout}
                  collapse={collapse}
                  wrap={false}
                  readOnly={false}
                  menu={menu}
                  onAddReview={(snip, comment) =>
                    setComments((cur) => [
                      ...cur,
                      {
                        id: `c-${cur.length + 1}`,
                        fromLine: snip.fromLine,
                        toLine: snip.toLine,
                        side: snip.side,
                        comment,
                        kind: snip.kind,
                      },
                    ])
                  }
                  onAddContext={(snip) => setAddedContexts((cur) => [...cur, snip])}
                  onCopyHunk={(content) => setCopiedHunks((cur) => [...cur, content])}
                  inlineReviews={inlineReviews}
                  renderInlineReview={(id) => {
                    const c = comments.find((x) => x.id === id);
                    if (!c) return null;
                    return (
                      <div className="human-inline-review" data-testid={`saved-${id}`}>
                        <div className="human-inline-review-head">
                          <strong>My inline comment</strong>
                          <span className="muted small mono">
                            L{c.fromLine}
                            {c.toLine > c.fromLine ? `-${c.toLine}` : ''}
                          </span>
                        </div>
                        <div className="human-inline-review-body">{c.comment}</div>
                      </div>
                    );
                  }}
                />
              </div>
            </div>
          </div>
        </div>
      </div>
      <Overlays />
    </div>
  );
}

createRoot(document.getElementById('root')!).render(<Fixture />);
