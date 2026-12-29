import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import {
  buildNoteUrl,
  extractNoteArtifactMeta,
  isHtmlNotePath,
  parseNoteHref,
} from '../src/chatNoteParse.ts';
import {
  isNoteTab,
  noteTabLabel,
  noteTabPath,
  parseNoteTab,
} from '../src/noteTabPath.ts';
import {
  isDiskBackedTabKey,
  isPanelNavTab,
  isReloadableTextDiskTab,
  isWorkspaceFileTab,
} from '../src/fileTabPredicates.ts';
import {
  diffNotebooks,
  extractNotebookOutline,
  hasDetachedOutputs,
  parseNotebook,
  searchNotebook,
  serializeNotebook,
} from '../src/components/notebook/nbModel.ts';
import {
  buildCopilotContextPayload,
  buildCopilotSystemPrompt,
  buildPromoteSessionBody,
  computeNotebookPendingDiffSummary,
  resolveNoteDocKind,
} from '../src/components/notes/noteCopilotContext.ts';

const APP_ROOT = resolve(import.meta.dirname, '..');
const readApp = (rel) => readFileSync(resolve(APP_ROOT, rel), 'utf8');

describe('Phase 3 integration: Notes .ipynb, AI Artifacts, and right-side note: tabs', () => {
  it('connects yi_notes artifact tool output -> chat card meta -> note: tab -> yi-note:// URL roundtrip', () => {
    const toolInput = {
      action: 'create_notebook',
      args: {
        title: 'Latency Benchmark',
        artifact: true,
        artifactType: 'notebook',
      },
    };
    const toolOutput = JSON.stringify({
      artifact: {
        vaultId: 'default',
        path: 'AI Artifacts/yi-console/Latency Benchmark.ipynb',
        title: 'Latency Benchmark',
        docKind: 'notebook',
        artifactType: 'notebook',
        noteUrl: 'yi-note://default/AI%20Artifacts/yi-console/Latency%20Benchmark.ipynb',
      },
      undoId: 'undo-123',
    });

    const meta = extractNoteArtifactMeta(toolInput, toolOutput);
    assert.ok(meta, 'extractNoteArtifactMeta should parse notebook artifact');
    assert.equal(meta.docKind, 'notebook');
    assert.equal(meta.artifactType, 'notebook');
    assert.equal(meta.undoId, 'undo-123');

    const tab = noteTabPath(meta.vaultId, meta.path);
    assert.equal(isNoteTab(tab), true);
    assert.equal(isDiskBackedTabKey(tab), false);
    assert.equal(isPanelNavTab(tab), true);
    assert.equal(isWorkspaceFileTab({ kind: 'note', path: tab, rev: 1 }), false);
    assert.equal(isReloadableTextDiskTab({ kind: 'note', path: tab, rev: 1 }), false);

    const parsedTab = parseNoteTab(tab);
    assert.deepEqual(parsedTab, { vaultId: 'default', path: meta.path });
    assert.equal(noteTabLabel(tab), 'Latency Benchmark');

    const anchoredUrl = buildNoteUrl(meta.vaultId, meta.path, 'cell-2');
    const parsedHref = parseNoteHref(anchoredUrl);
    assert.deepEqual(parsedHref, { vaultId: 'default', path: meta.path, anchor: 'cell-2' });
  });

  it('runs detached notebook parsing, outline, search, diff, and lossless re-serialization together', () => {
    const baseNb = JSON.stringify({
      nbformat: 4,
      nbformat_minor: 5,
      metadata: { kernelspec: { language: 'python', display_name: 'Python 3', name: 'python3' } },
      cells: [
        {
          id: 'c-intro',
          cell_type: 'markdown',
          metadata: {},
          source: ['# Benchmark Summary\n', '\n', 'See yi-note://default/AI%20Artifacts/Plan.md'],
        },
        {
          id: 'c-plot',
          cell_type: 'code',
          execution_count: 1,
          metadata: {},
          source: ['plot_latency()'],
          outputs: [
            {
              output_type: 'display_data',
              metadata: {},
              data: {
                'image/png': {
                  __yiOutputRef: {
                    id: 'c1-o0-image_png',
                    mime: 'image/png',
                    bytes: 262144,
                    sha256: 'abc123def456',
                  },
                },
                'text/plain': ['<Figure size 640x480>'],
              },
            },
          ],
        },
      ],
    });

    const parsed = parseNotebook(baseNb);
    assert.ok(parsed.doc);
    assert.equal(hasDetachedOutputs(parsed.doc), true);

    const outline = extractNotebookOutline(parsed.doc);
    assert.equal(outline.length, 1);
    assert.equal(outline[0].text, 'Benchmark Summary');
    assert.equal(outline[0].cellIndex, 0);

    const hits = searchNotebook(parsed.doc, 'plot_latency', 'source');
    assert.equal(hits.length, 1);
    assert.equal(hits[0].cellIndex, 1);

    const roundtripped = serializeNotebook(parsed.doc);
    assert.ok(roundtripped.includes('"__yiOutputRef"'));
    assert.ok(roundtripped.includes('"abc123def456"'));

    const modified = {
      ...parsed.doc,
      cells: [
        ...parsed.doc.cells,
        {
          id: 'c-next',
          cell_type: 'markdown',
          metadata: {},
          source: '## Conclusion\nReady to ship.',
          outputs: [],
        },
      ],
    };
    const diff = diffNotebooks(parsed.doc, modified);
    assert.equal(diff.added, 1);
    assert.equal(diff.modified, 0);
    assert.equal(diff.removed, 0);
  });

  it('wires notebook CSS layer, i18n namespace, FilePanel, ChatView, NotesView, NoteDocumentPane, and TableViewer', () => {
    const styles = readApp('src/styles.css');
    const notesCssIdx = styles.indexOf("./styles/notes.css");
    const embedsCssIdx = styles.indexOf("./styles/embeds.css");
    const nbCssIdx = styles.indexOf("./styles/notebook.css");
    assert.ok(notesCssIdx >= 0 && embedsCssIdx >= 0 && nbCssIdx > notesCssIdx && nbCssIdx > embedsCssIdx);

    const localesIndex = readApp('src/locales/index.ts');
    assert.ok(localesIndex.includes("import zhNotebook from './zh/notebook.json'"));
    assert.ok(localesIndex.includes("import enNotebook from './en/notebook.json'"));
    assert.ok(localesIndex.includes('notebook: zhNotebook'));
    assert.ok(localesIndex.includes('notebook: enNotebook'));

    const store = [
      readApp('src/store.ts'),
      readApp('src/store/state.ts'),
      readApp('src/store/panelBridge.ts'),
    ].join('\n');
    assert.ok(store.includes("kind: 'notes'; vaultId?: string; path?: string; src?: string; anchor?: string"));
    assert.ok(store.includes('noteAnchor?: string'));

    const appTsx = readApp('src/App.tsx');
    assert.ok(appTsx.includes('anchor={view.anchor}'));

    const filePanel = readApp('src/components/FilePanel.tsx');
    assert.ok(filePanel.includes("rpc<{ path: string; content: string; size: number; modified: number; etag: string; hasDetached?: boolean }>(\n            hostId,\n            'fs.readNotebook'") || filePanel.includes("'fs.readNotebook'"));
    assert.ok(filePanel.includes("'fs.readNotebookOutput'"));
    assert.ok(filePanel.includes("'fs.writeNotebook'"));
    assert.ok(filePanel.includes('<NoteTabPane'));
    assert.ok(filePanel.includes('<NotebookView'));

    const tabBar = readApp('src/components/filepanel/TabBar.tsx');
    assert.ok(tabBar.includes('isNoteTab(t)'));
    assert.ok(tabBar.includes('wp-ftab-note'));

    const chatView = [
      readApp('src/components/ChatView.tsx'),
      readApp('src/components/chat/activity.tsx'),
    ].join('\n');
    assert.ok(chatView.includes('extractNoteArtifactMeta'));
    assert.ok(chatView.includes('ChatArtifactCard'));

    const sessionView = readApp('src/components/SessionView.tsx');
    assert.ok(sessionView.includes('noteTabPath(act.vaultId, act.path!)'));

    const noteDocPane = readApp('src/components/notes/NoteDocumentPane.tsx');
    assert.ok(noteDocPane.includes('<NotebookView'));
    assert.ok(noteDocPane.includes("'notes.notebookOutput'"));
    assert.ok(noteDocPane.includes("'notes.notebook.exportMarkdown'"));

    const notesView = readApp('src/components/notes/NotesView.tsx');
    assert.ok(notesView.includes('artifactWriteMode'));
    assert.ok(notesView.includes('allowArtifactsInPlan'));
    assert.ok(notesView.includes("docKind: 'notebook'"));

    const tableViewer = readApp('src/components/TableViewer.tsx');
    assert.ok(tableViewer.includes('hydrateNoteLinks'));
    assert.ok(tableViewer.includes('openNoteLink'));
    assert.ok(tableViewer.includes('openNoteLinkMenu'));

    const tableEnhance = readApp('src/tableEnhance.ts');
    assert.ok(tableEnhance.includes('buildNoteUrl'));
    assert.ok(tableEnhance.includes('md-note-icon'));
  });

  it('enforces Round 1 integration review contracts across FilePanel, NotesView, NoteDocumentPane, NoteTabPane, NotebookView, and ChatView', () => {
    const filePanel = readApp('src/components/FilePanel.tsx');
    assert.ok(filePanel.includes('maxInlineOutputBytes: 0'), 'FilePanel onLoadFullRaw must pass maxInlineOutputBytes: 0');
    assert.ok(!filePanel.includes('includeOutputs: true'), 'FilePanel must not send unsupported includeOutputs param to fs.readNotebook');
    assert.ok(filePanel.includes('r.detachedCount ?? 0'), 'FilePanel must derive hasDetached from detachedCount');
    assert.ok(filePanel.includes('if (isNoteTab(t)) return parseNoteTab(t) !== null;'), 'FilePanel must preserve valid note: tabs on restore');
    assert.ok(filePanel.includes('cleanupClosedNoteAndNbTabs'), 'FilePanel must clean up noteAnchors, noteTitles, and nbMetaRef on tab close');
    assert.ok(filePanel.includes('handleNotebookLoadOutput'), 'FilePanel must memoize onLoadOutput');
    assert.ok(filePanel.includes('handleNotebookConflictReload'), 'FilePanel must reload/flag conflict cleanly on 409');
    assert.ok(filePanel.includes('onSave={handleNotebookSave}'), 'FilePanel must wire Ctrl+S save for repo NotebookView');
    assert.ok(filePanel.includes('onOpenNoteLink={handleNotebookOpenNoteLink}'), 'FilePanel must wire right-panel note links in repo NotebookView');
    assert.ok(filePanel.includes('readFileWithMeta(f.path, true, true)'), 'FilePanel turn-end refresh must route through readFileWithMeta');

    const notesView = readApp('src/components/notes/NotesView.tsx');
    assert.ok(notesView.includes('anchorSignal.path && anchorSignal.path === primaryPath'), 'NotesView must scope anchorSignal to matching path');
    assert.ok(notesView.includes('!activeIsNotebook'), 'NotesView must skip Ctrl+H replace shortcut for notebooks');

    const noteDocPane = readApp('src/components/notes/NoteDocumentPane.tsx');
    assert.ok(noteDocPane.includes('activeDetail.meta.vaultId !== vaultId || activeDetail.meta.path !== notePath'), 'NoteDocumentPane must guard anchor jump against stale activeDetail');
    assert.ok(noteDocPane.includes('notebookRef.current?.openFind()'), 'NoteDocumentPane must route openFind to NotebookView');
    assert.ok(noteDocPane.includes('handleNotebookLoadOutput'), 'NoteDocumentPane must memoize NotebookView onLoadOutput');
    assert.ok(noteDocPane.includes('!pendingProposedRaw &&\n            !isBoardPending'), 'NoteDocumentPane must render pending-delete approval bar');

    const noteTabPane = readApp('src/components/notes/NoteTabPane.tsx');
    assert.ok(noteTabPane.includes('onOpenWikilink={(target) => void handleOpenWikilink(target)}'), 'NoteTabPane must wire wikilinks on NotebookView');
    assert.ok(noteTabPane.includes('onOpenNoteLink={handleNotebookOpenNoteLink}'), 'NoteTabPane must wire right-panel note links on NotebookView');

    const chatView = [
      readApp('src/components/ChatView.tsx'),
      readApp('src/components/chat/activity.tsx'),
    ].join('\n');
    assert.ok(chatView.includes('if (!tool.result || isToolFailed(tool)) continue;'), 'collectArtifactCards must skip in-flight or failed tools');
    assert.ok(chatView.includes('if (e.target !== e.currentTarget) return;'), 'ChatArtifactCard onKeyDown must not hijack nested button Enter/Space');
    assert.ok(chatView.includes('formatArtifactCardBadge'), 'ChatArtifactCard must format snake_case/kebab-case badges');

    const nbView = readApp('src/components/notebook/NotebookView.tsx');
    assert.ok(nbView.includes('forwardRef<NotebookViewHandle, NotebookViewProps>'), 'NotebookView must expose imperative openFind/closeFind handle');
    assert.ok(nbView.includes("key: 'Mod-s'"), 'NotebookView RawJsonEditor must bind Mod-s to onSave');
    assert.ok(nbView.includes('const onRootKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {\n    if (e.defaultPrevented) return;'), 'NotebookView onRootKeyDown must check e.defaultPrevented so CM6 Mod-s does not double-save');

    const nbCell = readApp('src/components/notebook/NotebookCell.tsx');
    assert.ok(nbCell.includes("key: 'Mod-s'"), 'NotebookCell ActiveCellEditor must bind Mod-s to onSave');
  });

  it('supports first-class HTML Artifacts (.html) across parser, tabs, ChatView, NoteTabPane, NoteDocumentPane, and NotesView', () => {
    const htmlToolInput = {
      action: 'create_html',
      args: { title: 'Interactive Revenue Dashboard', artifactType: 'dashboard' },
    };
    const htmlToolOutput = JSON.stringify({
      artifact: {
        vaultId: 'default',
        path: 'AI Artifacts/yi-console/Interactive Revenue Dashboard.html',
        title: 'Interactive Revenue Dashboard',
        docKind: 'html',
        artifactType: 'dashboard',
        noteUrl: 'yi-note://default/AI%20Artifacts/yi-console/Interactive%20Revenue%20Dashboard.html',
      },
      undoId: 'u-html-1',
    });

    const meta = extractNoteArtifactMeta(htmlToolInput, htmlToolOutput);
    assert.ok(meta, 'extractNoteArtifactMeta should parse create_html artifact');
    assert.equal(meta.docKind, 'html');
    assert.equal(meta.artifactType, 'dashboard');
    assert.equal(isHtmlNotePath(meta.path), true);

    const fmtMeta = extractNoteArtifactMeta(
      { action: 'create_artifact', args: { title: 'Widget', format: 'html' } },
      'Saved at yi-note://default/AI%20Artifacts/Widget.html',
    );
    assert.ok(fmtMeta);
    assert.equal(fmtMeta.docKind, 'html');

    const tab = noteTabPath(meta.vaultId, meta.path);
    assert.equal(noteTabLabel(tab), 'Interactive Revenue Dashboard');

    const chatView = [
      readApp('src/components/ChatView.tsx'),
      readApp('src/components/chat/activity.tsx'),
      readApp('src/components/chat/toolMeta.ts'),
    ].join('\n');
    assert.ok(chatView.includes("'create_html'"), 'ChatView editOps must include create_html');
    assert.ok(chatView.includes("const isHtml = meta.docKind === 'html'"), 'ChatArtifactCard must render HTML badge/icon');

    const noteTabPane = readApp('src/components/notes/NoteTabPane.tsx');
    assert.ok(noteTabPane.includes('<HtmlArtifactView'), 'NoteTabPane must render HtmlArtifactView for .html notes');

    const noteDocPane = readApp('src/components/notes/NoteDocumentPane.tsx');
    assert.ok(noteDocPane.includes('<HtmlArtifactView'), 'NoteDocumentPane must render HtmlArtifactView for .html notes');

    const notesView = readApp('src/components/notes/NotesView.tsx');
    assert.ok(notesView.includes("docKind: 'html'"), 'NotesView must support creating new HTML artifacts');
  });

  it('implements Option C Pro IDE Studio across HTML Artifacts, Notebooks, NotesView, NoteTabPane, and FilePanel', () => {
    const htmlView = readApp('src/components/notes/HtmlArtifactView.tsx');
    assert.ok(htmlView.includes('syntaxHighlighting(highlight)'), 'HtmlArtifactView must reuse shared theme-aware syntax highlighting');
    assert.ok(htmlView.includes('htmlSourceCmTheme'), 'HtmlArtifactView must use theme-aware CodeMirror CSS token theme');
    assert.ok(!htmlView.includes('htmlDarkHighlight') && !htmlView.includes('#161b26'), 'HtmlArtifactView must not hardcode a dark-only source theme');
    assert.ok(htmlView.includes('html-art-bp-group'), 'HtmlArtifactView must provide responsive breakpoint toggles (Auto/768/375)');
    assert.ok(htmlView.includes('ResizeObserver'), 'HtmlArtifactView must measure live preview viewport dimensions');
    assert.ok(htmlView.includes('html-art-ide-status'), 'HtmlArtifactView must render theme-aware IDE bottom status bar');

    const tokensCss = readApp('src/styles/tokens.css');
    assert.ok(tokensCss.includes('--hl-keyword:'), 'tokens.css must expose shared --hl-* editor syntax tokens at :root');
    assert.ok(tokensCss.includes('--cm-active:'), 'tokens.css must expose shared --cm-* editor tokens at :root');

    const notesCss = readApp('src/styles/notes.css');
    assert.ok(!notesCss.includes('#161b26') && !notesCss.includes('#1e2433'), 'notes.css HTML source styles must follow app theme tokens');

    const nbView = readApp('src/components/notebook/NotebookView.tsx');
    assert.ok(nbView.includes('nb-outline'), 'NotebookView must render collapsible left Outline / Cell Navigator rail');
    assert.ok(nbView.includes('nb-ide-status'), 'NotebookView must render theme-aware IDE bottom status bar');
    assert.ok(nbView.includes('hideModeToggle'), 'NotebookView must allow host bars to hoist Notebook | Raw JSON switcher');

    const nbCss = readApp('src/styles/notebook.css');
    assert.ok(!nbCss.includes('#1e293b'), 'notebook.css .nb-ide-status must follow app theme tokens instead of hardcoded dark slate');

    const nbCell = readApp('src/components/notebook/NotebookCell.tsx');
    assert.ok(nbCell.includes('nb-inline-lang'), 'NotebookCell must show subtle inline language label instead of loud pills');
    assert.ok(!nbCell.includes('nb-type-pill'), 'NotebookCell must remove bulky idle type pills');

    const nbOut = readApp('src/components/notebook/NotebookOutput.tsx');
    assert.ok(nbOut.includes('frameExtraActions'), 'NotebookOutput must hoist presentation menu into sandbox EmbedFrame to avoid double headers');

    const notesView = readApp('src/components/notes/NotesView.tsx');
    assert.ok(notesView.includes("activeDocKind === 'html'"), 'NotesView TabBar must dynamically swap mode switcher for HTML artifacts');
    assert.ok(notesView.includes("activeDocKind === 'notebook'"), 'NotesView TabBar must dynamically swap mode switcher for Notebooks');

    const noteDocPane = readApp('src/components/notes/NoteDocumentPane.tsx');
    assert.ok(!noteDocPane.includes('ne-notebook-title-bar'), 'NoteDocumentPane must remove redundant 56px H1 title bar for HTML & Notebook');
    assert.ok(noteDocPane.includes('ne-crumb-input'), 'NoteDocumentPane must support inline rename directly on the breadcrumb leaf');

    const noteTabPane = readApp('src/components/notes/NoteTabPane.tsx');
    assert.ok(noteTabPane.includes('hideModeBar'), 'NoteTabPane must hoist HTML mode toggle into single compact header');
    assert.ok(noteTabPane.includes('hideModeToggle'), 'NoteTabPane must hoist Notebook mode toggle into single compact header');

    const filePanel = readApp('src/components/FilePanel.tsx');
    assert.ok(filePanel.includes('hideModeToggle'), 'FilePanel must hide duplicate NotebookView mode toggle under Source | Notebook');
  });

  it('adapts Notes AI Side-Chat (Copilot) context, system prompts, cell diffs, quick intents, and quotes for HTML and Notebook', () => {
    const htmlDetail = {
      meta: {
        vaultId: 'default',
        path: 'AI Artifacts/demo/Dashboard.html',
        title: 'Dashboard',
        docKind: 'html',
        folder: 'AI Artifacts/demo',
        tags: [],
        sessions: [],
        createdAt: 1,
        updatedAt: 2,
        etag: 'e1',
      },
      raw: '<!doctype html><html><body><h1>Revenue</h1></body></html>',
      body: '',
      properties: {},
      outline: [],
      outlinks: [],
      backlinks: [],
      frontmatterLines: 0,
    };

    assert.equal(resolveNoteDocKind(htmlDetail), 'html');
    const htmlSys = buildCopilotSystemPrompt(htmlDetail, 'confirm');
    assert.ok(htmlSys.includes('sandbox="allow-scripts"'), 'HTML copilot prompt must explain offline sandbox constraint');
    assert.ok(htmlSys.includes('patch_text'), 'HTML copilot prompt must allow patch_text');
    const htmlCtx = buildCopilotContextPayload(htmlDetail, null);
    assert.ok(htmlCtx.content.includes('<h1>Revenue</h1>'), 'HTML copilot context must inject raw HTML, never empty note');
    assert.ok(buildPromoteSessionBody(htmlDetail).includes('<h1>Revenue</h1>'));

    const nbRaw = JSON.stringify({
      nbformat: 4,
      nbformat_minor: 5,
      metadata: { kernelspec: { display_name: 'Python 3', language: 'python', name: 'python3' } },
      cells: [
        { id: 'c0', cell_type: 'markdown', metadata: {}, source: '# Latency Report' },
        {
          id: 'c1',
          cell_type: 'code',
          execution_count: 1,
          metadata: {},
          source: 'plot_chart()',
          outputs: [
            {
              output_type: 'display_data',
              metadata: {},
              data: { 'image/png': 'iVBORw0KGgoAAAANSUhEUg==', 'text/plain': '<Figure>' },
            },
            { output_type: 'error', ename: 'ValueError', evalue: 'spike > 500ms', traceback: [] },
          ],
        },
      ],
    });
    const nbDetail = {
      ...htmlDetail,
      meta: { ...htmlDetail.meta, path: 'Benchmarks/Latency.ipynb', title: 'Latency', docKind: 'notebook', cellCount: 2 },
      raw: nbRaw,
      body: '',
    };

    assert.equal(resolveNoteDocKind(nbDetail), 'notebook');
    const nbSys = buildCopilotSystemPrompt(nbDetail, 'confirm');
    assert.ok(nbSys.includes('update_notebook'), 'Notebook copilot prompt must direct AI to update_notebook');
    assert.ok(nbSys.includes('NEVER call `patch_text`'), 'Notebook copilot prompt must forbid patch_text on .ipynb');
    assert.ok(nbSys.includes('get_cell_image'), 'Notebook copilot prompt must mention get_cell_image');

    const nbCtx = buildCopilotContextPayload(nbDetail, null);
    assert.ok(nbCtx.content.includes('Latency Report'), 'Notebook copilot context must include markdown cell source');
    assert.ok(nbCtx.content.includes('ValueError: spike > 500ms'), 'Notebook copilot context must include error output summary');
    assert.ok(nbCtx.content.includes('get_cell_image'), 'Notebook copilot context must hint get_cell_image for raster outputs');
    assert.ok(!nbCtx.content.includes('iVBORw0KGgo'), 'Notebook copilot context must omit raw Base64 image blobs');

    const nbNextRaw = JSON.stringify({
      ...JSON.parse(nbRaw),
      cells: [
        ...JSON.parse(nbRaw).cells,
        { id: 'c2', cell_type: 'markdown', metadata: {}, source: '## Summary' },
      ],
    });
    const nbDiff = computeNotebookPendingDiffSummary(nbRaw, nbNextRaw);
    assert.ok(nbDiff);
    assert.equal(nbDiff.added, 1);
    assert.equal(nbDiff.modified, 0);
    assert.equal(nbDiff.removed, 0);

    const notesView = readApp('src/components/notes/NotesView.tsx');
    assert.ok(notesView.includes("lsGet('notes-html-mode', 'preview')"), 'NotesView must default HTML artifacts to preview mode');

    const noteDocPane = readApp('src/components/notes/NoteDocumentPane.tsx');
    assert.ok(noteDocPane.includes('onQuoteCell='), 'NoteDocumentPane must wire NotebookView quote into AI side-pane');
    assert.ok(noteDocPane.includes('onQuoteHtml='), 'NoteDocumentPane must wire HtmlArtifactView quote into AI side-pane');
  });

  it('enforces inline review regression invariants across Notebook, HTML, Copilot, NotesView, NoteTabPane, SessionNotesTab, and FilePanel', () => {
    // ri-32: Notebook Copilot prompt must not reference nonexistent move_cell, and oversized HTML selection is capped
    const nbDetail = {
      meta: {
        vaultId: 'default',
        path: 'Demo.ipynb',
        title: 'Demo',
        docKind: 'notebook',
        folder: '',
        tags: [],
        sessions: [],
        createdAt: 1,
        updatedAt: 2,
        etag: 'e1',
        cellCount: 1,
      },
      raw: JSON.stringify({ nbformat: 4, nbformat_minor: 5, metadata: {}, cells: [] }),
      body: '',
      properties: {},
      outline: [],
      outlinks: [],
      backlinks: [],
      frontmatterLines: 0,
    };
    const nbPrompt = buildCopilotSystemPrompt(nbDetail, 'direct');
    assert.ok(!nbPrompt.includes('move_cell'), 'Notebook copilot prompt must not cite unimplemented move_cell');
    assert.ok(nbPrompt.includes('replace_cells'));

    const htmlDetail = { ...nbDetail, meta: { ...nbDetail.meta, path: 'Big.html', docKind: 'html' }, raw: '<div>ok</div>' };
    const hugeSel = 'x'.repeat(40_000);
    const capped = buildCopilotContextPayload(htmlDetail, { text: hugeSel, fromLine: 1, toLine: 500 });
    assert.ok(capped.content.length < 25_000, 'Oversized HTML selection must be truncated at MAX_HTML_CONTEXT_CHARS');
    assert.ok(capped.content.includes('truncated'));

    // ri-2 + ri-3 + ri-4 + ri-18 + ri-24: external sync guards & focus restoration
    const nbView = readApp('src/components/notebook/NotebookView.tsx');
    assert.ok(nbView.includes('Transaction.addToHistory.of(false)'), 'RawJsonEditor must suppress history pollution');
    assert.ok(nbView.includes('buildNotebookStructuralSignature'), 'NotebookView must preserve fullRaw across own skinny save echo');
    assert.ok(nbView.includes('fullRawReqRef'), 'NotebookView must guard handleLoadFullRaw against async races');
    assert.ok(nbView.includes('el.focus({ preventScroll: true })'), 'handleFinishEdit must restore focus to active cell');
    assert.ok(nbView.includes("setInternalViewMode('notebook')"), 'NotebookView path reset must not override controlled viewMode');
    assert.ok(nbView.includes('tabIndex={-1}'), 'NotebookView root must be focusable as fallback');

    const nbCell = readApp('src/components/notebook/NotebookCell.tsx');
    assert.ok(nbCell.includes('Transaction.addToHistory.of(false)'), 'ActiveCellEditor must suppress history pollution');
    assert.ok(nbCell.includes('findSearchMatchRanges'), 'StaticCodeBlock must highlight cross-token search matches');

    const htmlView = readApp('src/components/notes/HtmlArtifactView.tsx');
    assert.ok(htmlView.includes('externalSyncRef'), 'HtmlSourceEditor must guard external sync against spurious onChange');
    assert.ok(htmlView.includes('(!hideModeBar || fullscreen)'), 'HtmlArtifactView must show mode switcher in fullscreen');
    assert.ok(htmlView.includes('if (!showsSource) sourceSelectionRef.current = null'), 'HtmlArtifactView must clear stale selection when leaving source/split');

    // ri-5 + ri-30 + ri-38: FilePanel ipynb Source/Diff protection, fullscreen NoteTabPane, rename nbMetaRef migration
    const filePanel = readApp('src/components/FilePanel.tsx');
    assert.ok(filePanel.includes("viewMode={preview ? 'notebook' : 'raw'}"), 'FilePanel must keep NotebookView mounted for repo ipynb Source');
    assert.ok(filePanel.includes('fullscreen={fullscreen}'), 'FilePanel must pass fullscreen to NoteTabPane');
    assert.ok(filePanel.includes('migratedNbMeta'), 'FilePanel rename must migrate nbMetaRef keys');

    // ri-6 + ri-7 + ri-8 + ri-28 + ri-29 + ri-31 + ri-37
    const noteTabPane = readApp('src/components/notes/NoteTabPane.tsx');
    assert.ok(!noteTabPane.includes('{!isNotebook && !pendingCreate && saveState === \'conflict\'}'), 'NoteTabPane must show conflict banner for Notebook too');
    assert.ok(
      /docKind: isNb \? 'notebook' : isHtmlDoc \? 'html' : (?:isCanvasDoc \? 'canvas' : )?'markdown'/.test(noteTabPane),
      'NoteTabPane conflict copy must support HTML docKind',
    );

    const noteDocPane = readApp('src/components/notes/NoteDocumentPane.tsx');
    assert.ok(noteDocPane.includes('await flushPendingSaveAsync();\n                      const res = await notesCall'), 'NoteDocumentPane exportMarkdown must flush pending save first');

    const notesView = readApp('src/components/notes/NotesView.tsx');
    assert.ok(notesView.includes('buildPromoteSessionBody(target)'), 'NotesView dispatch must use buildPromoteSessionBody for HTML/Notebook');

    const sessTab = readApp('src/components/notes/SessionNotesTab.tsx');
    assert.ok(sessTab.includes('<HtmlArtifactView'), 'SessionNotesTab must render HtmlArtifactView for .html artifacts');
  });
});
