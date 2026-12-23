import assert from 'node:assert/strict';
import { describe, test } from 'node:test';

import {
  buildNotebookStructuralSignature,
  clearAllOutputs,
  clearCellOutputs,
  convertCellType,
  deleteCell,
  diffNotebooks,
  duplicateCell,
  extractNotebookOutline,
  generateCellId,
  getNotebookKernelDisplayName,
  getNotebookLanguage,
  hasDetachedOutputs,
  inlineMarkdownAttachments,
  insertCell,
  isCellInputCollapsed,
  isCellOutputCollapsed,
  isOutputRef,
  isValidCellId,
  mergeAdjacentStreams,
  moveCell,
  normalizeMultiline,
  notebookToMarkdown,
  parseLatexInput,
  parseNotebook,
  resolveCellAttachmentDataUrl,
  searchNotebook,
  serializeNotebook,
  splitToSourceLines,
  updateCellMetaCollapsed,
  updateCellSource,
} from '../src/components/notebook/nbModel.ts';
import {
  DEFAULT_MIME_ORDER,
  getMimeLabelKey,
  htmlHasScripts,
  listOrderedMimes,
  selectPreferredMime,
} from '../src/components/notebook/nbMimeRegistry.ts';

describe('nbModel: nbformat v4 & v3 parsing, normalization, and lossless serialization', () => {
  test('normalizes string | string[] and round-trips splitToSourceLines losslessly', () => {
    assert.equal(normalizeMultiline('hello\nworld'), 'hello\nworld');
    assert.equal(normalizeMultiline(['hello\n', 'world']), 'hello\nworld');
    assert.equal(normalizeMultiline([]), '');
    assert.equal(normalizeMultiline(null), '');

    for (const sample of ['', 'single', 'line1\n', 'line1\nline2', 'a\nb\nc\n', '\n\n']) {
      assert.equal(normalizeMultiline(splitToSourceLines(sample)), sample);
    }
  });

  test('parses nbformat v4.0-4.5, synthesizes valid unique cell IDs, and preserves unknown metadata & indentation', () => {
    const raw =
      JSON.stringify(
        {
          cells: [
            {
              cell_type: 'markdown',
              metadata: { custom_tag: 'intro', tags: ['pinned'] },
              attachments: {
                'fig.png': { 'image/png': 'iVBORw0KGgo=' },
              },
              source: ['# Title\n', 'Body line'],
              custom_cell_field: { kept: true },
            },
            {
              id: 'dup-id',
              cell_type: 'code',
              execution_count: 7,
              metadata: { collapsed: true },
              outputs: [
                {
                  output_type: 'execute_result',
                  execution_count: 7,
                  data: { 'text/plain': ['42'] },
                  metadata: {},
                },
              ],
              source: 'x = 42',
            },
            {
              id: 'dup-id',
              cell_type: 'code',
              execution_count: null,
              metadata: {},
              outputs: [],
              source: ['print(x)'],
            },
          ],
          metadata: {
            kernelspec: { name: 'python3', display_name: 'Python 3 (venv)', language: 'python' },
            custom_nb_meta: { version: 2 },
          },
          nbformat: 4,
          nbformat_minor: 5,
          extra_top_key: 'preserved',
        },
        null,
        4,
      ) + '\n';

    const { doc, error } = parseNotebook(raw);
    assert.equal(error, null);
    assert.ok(doc);
    assert.equal(doc.cells.length, 3);
    assert.equal(getNotebookLanguage(doc), 'python');
    assert.equal(getNotebookKernelDisplayName(doc), 'Python 3 (venv)');
    assert.equal(doc._indent, '    ');
    assert.equal(doc._trailingNewline, true);

    // Every cell has a valid unique nbformat 4.5 ID
    const ids = doc.cells.map((c) => c.id);
    assert.equal(new Set(ids).size, 3);
    for (const id of ids) {
      assert.ok(isValidCellId(id), `Expected valid cell ID, got ${id}`);
    }
    assert.equal(doc.cells[1].id, 'dup-id');
    assert.notEqual(doc.cells[2].id, 'dup-id');

    // Serialize back and verify lossless metadata, attachments, execution_count, source format, and indent
    const serialized = serializeNotebook(doc);
    assert.ok(serialized.endsWith('\n'));
    assert.ok(serialized.includes('\n    "cells"'), 'Expected 4-space indentation to be preserved');

    const roundTrip = JSON.parse(serialized);
    assert.equal(roundTrip.extra_top_key, 'preserved');
    assert.deepEqual(roundTrip.metadata.custom_nb_meta, { version: 2 });
    assert.deepEqual(roundTrip.cells[0].custom_cell_field, { kept: true });
    assert.deepEqual(roundTrip.cells[0].metadata, { custom_tag: 'intro', tags: ['pinned'] });
    assert.deepEqual(roundTrip.cells[0].attachments, { 'fig.png': { 'image/png': 'iVBORw0KGgo=' } });
    assert.deepEqual(roundTrip.cells[0].source, ['# Title\n', 'Body line']);
    assert.equal(roundTrip.cells[1].source, 'x = 42');
    assert.equal(roundTrip.cells[1].execution_count, 7);
    assert.equal(isCellOutputCollapsed(doc.cells[1]), true);
  });

  test('converts legacy nbformat v3 worksheets into read-only v4 cells', () => {
    const v3Raw = JSON.stringify({
      nbformat: 3,
      nbformat_minor: 0,
      metadata: { name: 'Legacy' },
      worksheets: [
        {
          cells: [
            { cell_type: 'heading', level: 2, source: 'Legacy Section', metadata: {} },
            {
              cell_type: 'code',
              input: ['1 + 1'],
              prompt_number: 3,
              metadata: {},
              outputs: [
                { output_type: 'stream', stream: 'stdout', text: ['ok\n'] },
                { output_type: 'pyout', prompt_number: 3, text: ['2'], png: 'AAAA' },
                { output_type: 'pyerr', ename: 'ValueError', evalue: 'bad', traceback: ['tb1'] },
              ],
            },
            { cell_type: 'raw', source: 'raw block', metadata: {} },
          ],
        },
      ],
    });

    const { doc, error } = parseNotebook(v3Raw);
    assert.equal(error, null);
    assert.ok(doc);
    assert.equal(doc._convertedFromV3, true);
    assert.equal(doc.cells.length, 3);
    assert.equal(doc.cells[0].cell_type, 'markdown');
    assert.equal(doc.cells[0].source, '## Legacy Section');
    assert.equal(doc.cells[1].cell_type, 'code');
    assert.equal(doc.cells[1].source, '1 + 1');
    assert.equal(doc.cells[1].execution_count, 3);
    assert.equal(doc.cells[1].outputs?.length, 3);
    assert.equal(doc.cells[1].outputs?.[0].output_type, 'stream');
    assert.equal(doc.cells[1].outputs?.[1].output_type, 'execute_result');
    assert.equal(doc.cells[1].outputs?.[1].data['image/png'], 'AAAA');
    assert.equal(doc.cells[1].outputs?.[2].output_type, 'error');
    assert.equal(doc.cells[2].cell_type, 'raw');
  });

  test('generateCellId always yields valid unique IDs', () => {
    const seen = new Set();
    for (let i = 0; i < 64; i++) {
      const id = generateCellId(seen);
      assert.ok(isValidCellId(id));
      assert.equal(seen.has(id), false);
      seen.add(id);
    }
  });
});

describe('nbModel: adjacent stream merging', () => {
  test('merges adjacent same-name streams and NEVER merges across stderr, display_data, execute_result, or error', () => {
    const detachedStreamRef = {
      __yiOutputRef: { id: 'out-stream-1', mime: 'text/plain', bytes: 256000, sha256: 'abc123' },
    };
    const outputs = [
      { output_type: 'stream', name: 'stdout', text: ['a\n'] },
      { output_type: 'stream', name: 'stdout', text: 'b\n' },
      { output_type: 'stream', name: 'stderr', text: ['warn 1\n'] },
      { output_type: 'stream', name: 'stderr', text: ['warn 2\n'] },
      { output_type: 'stream', name: 'stdout', text: 'before display\n' },
      { output_type: 'display_data', data: { 'text/plain': 'plot' }, metadata: {} },
      { output_type: 'stream', name: 'stdout', text: 'after display\n' },
      { output_type: 'execute_result', execution_count: 1, data: { 'text/plain': '1' }, metadata: {} },
      { output_type: 'stream', name: 'stdout', text: 'after result\n' },
      { output_type: 'error', ename: 'RuntimeError', evalue: 'boom', traceback: ['line 1'] },
      { output_type: 'stream', name: 'stdout', text: 'after error\n' },
      { output_type: 'stream', name: 'stdout', text: detachedStreamRef },
      { output_type: 'stream', name: 'stdout', text: 'after detached\n' },
    ];

    const merged = mergeAdjacentStreams(outputs);
    assert.equal(merged.length, 11);

    // First two stdout merged
    assert.equal(merged[0].output.output_type, 'stream');
    assert.equal(merged[0].mergedCount, 2);
    assert.equal(merged[0].output.text, 'a\nb\n');

    // Next two stderr merged separately from stdout
    assert.equal(merged[1].output.output_type, 'stream');
    assert.equal(merged[1].output.name, 'stderr');
    assert.equal(merged[1].mergedCount, 2);
    assert.equal(merged[1].output.text, 'warn 1\nwarn 2\n');

    // Never merged across display_data / execute_result / error / detached ref
    assert.equal(merged[2].output.text, 'before display\n');
    assert.equal(merged[3].output.output_type, 'display_data');
    assert.equal(merged[4].output.text, 'after display\n');
    assert.equal(merged[5].output.output_type, 'execute_result');
    assert.equal(merged[6].output.text, 'after result\n');
    assert.equal(merged[7].output.output_type, 'error');
    assert.equal(merged[8].output.text, 'after error\n');
    assert.equal(isOutputRef(merged[9].output.text), true);
    assert.equal(merged[10].output.text, 'after detached\n');
  });
});

describe('nbMimeRegistry: VS Code priority order, Static-First, and script detection', () => {
  test('orders MIMEs matching DEFAULT_MIME_ORDER and places unknown MIMEs alphabetically last', () => {
    assert.equal(DEFAULT_MIME_ORDER[0], 'application/vnd.plotly.v1+json');
    assert.equal(DEFAULT_MIME_ORDER[DEFAULT_MIME_ORDER.length - 1], 'application/vnd.jupyter.widget-view+json');

    const ordered = listOrderedMimes({
      'text/plain': 'hi',
      'application/x-zeta': 'z',
      'image/png': 'AAA',
      'text/html': '<b>hi</b>',
      'application/x-alpha': 'a',
      'application/vnd.vegalite.v5+json': {},
    });
    assert.deepEqual(ordered, [
      'application/vnd.vegalite.v5+json',
      'text/html',
      'image/png',
      'text/plain',
      'application/x-alpha',
      'application/x-zeta',
    ]);
  });

  test('selectPreferredMime applies Static-First for Plotly/Vega with sibling static image and supports explicit override', () => {
    const bundle = {
      'application/vnd.plotly.v1+json': { data: [{ x: [1], y: [2] }] },
      'image/png': 'iVBORw0KGgo=',
      'text/plain': '<Figure>',
    };

    const staticFirst = selectPreferredMime(bundle);
    assert.equal(staticFirst.mime, 'image/png');
    assert.equal(staticFirst.interactiveAvailableMime, 'application/vnd.plotly.v1+json');
    assert.equal(staticFirst.staticFallbackMime, 'image/png');

    const interactiveOverride = selectPreferredMime(bundle, 'application/vnd.plotly.v1+json');
    assert.equal(interactiveOverride.mime, 'application/vnd.plotly.v1+json');
    assert.equal(interactiveOverride.interactiveAvailableMime, null);
    assert.equal(interactiveOverride.staticFallbackMime, 'image/png');

    const noStaticBundle = {
      'application/vnd.vegalite.v5+json': { mark: 'bar' },
      'text/plain': '<VegaLite>',
    };
    const directInteractive = selectPreferredMime(noStaticBundle);
    assert.equal(directInteractive.mime, 'application/vnd.vegalite.v5+json');
    assert.equal(directInteractive.interactiveAvailableMime, null);
    assert.equal(directInteractive.staticFallbackMime, null);

    assert.equal(getMimeLabelKey('application/vnd.plotly.v1+json'), 'mimePlotly');
    assert.equal(getMimeLabelKey('application/vnd.vegalite.v5+json'), 'mimeVegaLite');
    assert.equal(getMimeLabelKey('application/geo+json'), 'mimeGeoJson');
    assert.equal(getMimeLabelKey('application/x-custom'), null);
  });

  test('htmlHasScripts distinguishes static Pandas DataFrame HTML from scripted HTML without false positives on prose', () => {
    const pandasHtml = '<div><table border="1" class="dataframe"><thead><tr><th>A</th></tr></thead><tbody><tr><td>option onclick=true and onerror=ignore</td></tr></tbody></table></div>';
    assert.equal(htmlHasScripts(pandasHtml), false);
    assert.equal(htmlHasScripts('<!-- <script>ignored</script> --><p>safe</p>'), false);
    assert.equal(htmlHasScripts('<div><script>alert(1)</script></div>'), true);
    assert.equal(htmlHasScripts('<img src="x" onerror="alert(1)">'), true);
    assert.equal(htmlHasScripts('<div\n onclick="alert(1)">hi</div>'), true);
    assert.equal(htmlHasScripts('<iframe src="https://example.com"></iframe>'), true);
    assert.equal(htmlHasScripts('<a href="javascript:void(0)">click</a>'), true);
  });
});

describe('nbModel: __yiOutputRef preservation across mutations & serialization', () => {
  test('detects detached outputs and preserves __yiOutputRef verbatim across reorder, insert, duplicate, and save', () => {
    const bigRef = {
      __yiOutputRef: {
        id: 'cell-plot-0',
        mime: 'image/png',
        bytes: 2_400_000,
        sha256: 'deadbeef0123456789',
      },
    };
    const raw = JSON.stringify(
      {
        nbformat: 4,
        nbformat_minor: 5,
        metadata: {},
        cells: [
          {
            id: 'c-md',
            cell_type: 'markdown',
            metadata: {},
            source: ['# Report'],
          },
          {
            id: 'c-plot',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: ['plt.plot([1, 2, 3])'],
            outputs: [
              {
                output_type: 'display_data',
                data: {
                  'image/png': bigRef,
                  'text/plain': '<Figure size 640x480>',
                },
                metadata: { 'image/png': { width: 640 } },
              },
            ],
          },
        ],
      },
      null,
      2,
    );

    const { doc } = parseNotebook(raw);
    assert.ok(doc);
    assert.equal(isOutputRef(bigRef), true);
    assert.equal(hasDetachedOutputs(doc), true);

    // Insert a cell at top, move plot cell, duplicate plot cell, edit markdown cell
    let next = insertCell(doc, 0, 'markdown', '# Cover').doc;
    next = moveCell(next, 2, 0); // plot cell moves to index 0
    const dup = duplicateCell(next, 0);
    assert.ok(dup);
    next = updateCellSource(dup.doc, 2, '# Updated Report');

    const saved = serializeNotebook(next);
    const reparsed = parseNotebook(saved).doc;
    assert.ok(reparsed);
    assert.equal(hasDetachedOutputs(reparsed), true);

    // Both original and duplicated cells retain the exact __yiOutputRef placeholder verbatim
    const out0 = reparsed.cells[0].outputs?.[0].data['image/png'];
    const out1 = reparsed.cells[1].outputs?.[0].data['image/png'];
    assert.deepEqual(out0, bigRef);
    assert.deepEqual(out1, bigRef);
    assert.notEqual(reparsed.cells[0].id, reparsed.cells[1].id);
  });
});

describe('nbModel: structural cell-level diff, scoped search, outline extraction, attachments & mutations', () => {
  test('diffNotebooks aligns cells by ID and detects added, removed, modified, outputChanged, and metadataChanged', () => {
    const base = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: { title: 'v1' },
        cells: [
          { id: 'c1', cell_type: 'markdown', metadata: {}, source: '# Intro' },
          {
            id: 'c2',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: 'a = 1',
            outputs: [{ output_type: 'stream', name: 'stdout', text: '1\n' }],
          },
          { id: 'c3', cell_type: 'code', execution_count: null, metadata: {}, source: 'old()', outputs: [] },
        ],
      }),
    ).doc;
    assert.ok(base);

    const proposed = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: { title: 'v2' },
        cells: [
          { id: 'c1', cell_type: 'markdown', metadata: {}, source: '# Intro' },
          {
            id: 'c2',
            cell_type: 'code',
            execution_count: 2,
            metadata: {},
            source: 'a = 2',
            outputs: [{ output_type: 'stream', name: 'stdout', text: '2\n' }],
          },
          { id: 'c4', cell_type: 'markdown', metadata: {}, source: '## Conclusion' },
        ],
      }),
    ).doc;
    assert.ok(proposed);

    const diff = diffNotebooks(base, proposed);
    assert.equal(diff.unchanged, 1);
    assert.equal(diff.modified, 1);
    assert.equal(diff.removed, 1);
    assert.equal(diff.added, 1);
    assert.equal(diff.metadataChanged, true);

    const mod = diff.cells.find((c) => c.kind === 'modified');
    assert.ok(mod);
    assert.equal(mod.cellId, 'c2');
    assert.equal(mod.beforeSource, 'a = 1');
    assert.equal(mod.afterSource, 'a = 2');
    assert.equal(mod.outputChanged, true);

    const rem = diff.cells.find((c) => c.kind === 'removed');
    assert.equal(rem?.cellId, 'c3');
    const add = diff.cells.find((c) => c.kind === 'added');
    assert.equal(add?.cellId, 'c4');
  });

  test('diffNotebooks falls back to positional pairing when IDs do not overlap', () => {
    const base = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 4,
        metadata: {},
        cells: [
          { id: 'old-a', cell_type: 'code', execution_count: null, metadata: {}, source: 'x = 1', outputs: [] },
          { id: 'old-b', cell_type: 'markdown', metadata: {}, source: 'Same', outputs: undefined },
        ],
      }),
    ).doc;
    assert.ok(base);
    const proposed = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 4,
        metadata: {},
        cells: [
          { id: 'new-a', cell_type: 'code', execution_count: null, metadata: {}, source: 'x = 2', outputs: [] },
          { id: 'new-b', cell_type: 'markdown', metadata: {}, source: 'Same' },
        ],
      }),
    ).doc;
    assert.ok(proposed);

    const diff = diffNotebooks(base, proposed);
    assert.equal(diff.modified, 1);
    assert.equal(diff.unchanged, 1);
    assert.equal(diff.added, 0);
    assert.equal(diff.removed, 0);
  });

  test('searchNotebook respects all / source / output scopes, strips ANSI, and skips detached/binary outputs', () => {
    const doc = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: {},
        cells: [
          { id: 'm1', cell_type: 'markdown', metadata: {}, source: 'Analysis of alpha metric' },
          {
            id: 'c1',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: 'print("running")',
            outputs: [
              { output_type: 'stream', name: 'stdout', text: '\x1b[32malpha\x1b[0m = 0.99\n' },
              {
                output_type: 'display_data',
                data: {
                  'image/png': 'alphaBase64ShouldNotMatch',
                  'text/plain': { __yiOutputRef: { id: 'r1', mime: 'text/plain', bytes: 999999, sha256: 'alpha' } },
                },
                metadata: {},
              },
            ],
          },
        ],
      }),
    ).doc;
    assert.ok(doc);

    const allHits = searchNotebook(doc, 'alpha', 'all');
    assert.equal(allHits.length, 2);
    assert.equal(allHits[0].cellIndex, 0);
    assert.equal(allHits[0].region, 'source');
    assert.equal(allHits[0].start, 12);
    assert.equal(allHits[0].end, 17);
    assert.equal(allHits[1].cellIndex, 1);
    assert.equal(allHits[1].region, 'output');
    assert.equal(allHits[1].outputIndex, 0);
    assert.equal(allHits[1].start, 0);
    assert.equal(allHits[1].end, 5);

    assert.equal(searchNotebook(doc, 'alpha', 'source').length, 1);
    assert.equal(searchNotebook(doc, 'alpha', 'output').length, 1);
  });

  test('extractNotebookOutline extracts Markdown headings only and skips fenced code blocks and code comments', () => {
    const doc = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: {},
        cells: [
          {
            id: 'm1',
            cell_type: 'markdown',
            metadata: {},
            source: '# Main Title\n```python\n# not a heading\n```\n## Sub **Section**',
          },
          {
            id: 'c1',
            cell_type: 'code',
            execution_count: null,
            metadata: {},
            source: '# Python comment should be ignored\nprint(1)',
            outputs: [],
          },
          {
            id: 'm2',
            cell_type: 'markdown',
            metadata: {},
            source: '### Final Notes',
          },
        ],
      }),
    ).doc;
    assert.ok(doc);

    const outline = extractNotebookOutline(doc);
    assert.deepEqual(outline, [
      { level: 1, text: 'Main Title', cellIndex: 0, cellId: 'm1', headingIndex: 0 },
      { level: 2, text: 'Sub Section', cellIndex: 0, cellId: 'm1', headingIndex: 1 },
      { level: 3, text: 'Final Notes', cellIndex: 2, cellId: 'm2', headingIndex: 0 },
    ]);
  });

  test('inlines cell attachments while skipping fenced and inline code, and supports cell mutations & markdown export', () => {
    const attachments = {
      'chart.png': { 'image/png': 'iVBORw0KGgo=' },
    };
    const md = 'Here: ![Chart](attachment:chart.png)\nInline `![Skip](attachment:chart.png)`\n```\n![Fence](attachment:chart.png)\n```';
    const inlined = inlineMarkdownAttachments(md, attachments);
    assert.ok(inlined.includes('![Chart](data:image/png;base64,iVBORw0KGgo=)'));
    assert.ok(inlined.includes('`![Skip](attachment:chart.png)`'));
    assert.ok(inlined.includes('![Fence](attachment:chart.png)'));

    let doc = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: { kernelspec: { language: 'python', display_name: 'Python 3' } },
        cells: [
          {
            id: 'c1',
            cell_type: 'code',
            execution_count: 3,
            metadata: {},
            source: 'print(1)',
            outputs: [{ output_type: 'stream', name: 'stdout', text: '1\n' }],
          },
        ],
      }),
    ).doc;
    assert.ok(doc);

    doc = updateCellMetaCollapsed(doc, 0, 'input', true);
    assert.equal(isCellInputCollapsed(doc.cells[0]), true);
    doc = updateCellMetaCollapsed(doc, 0, 'output', true);
    assert.equal(isCellOutputCollapsed(doc.cells[0]), true);

    const exported = notebookToMarkdown(doc, 'Demo');
    assert.ok(exported.includes('# Demo'));
    assert.ok(exported.includes('```python\nprint(1)\n```'));

    const clearedOne = clearCellOutputs(doc, 0);
    assert.equal(clearedOne.cells[0].outputs?.length, 0);
    assert.equal(clearedOne.cells[0].execution_count, null);

    const clearedAll = clearAllOutputs(doc);
    assert.equal(clearedAll.cells[0].outputs?.length, 0);

    const converted = convertCellType(doc, 0, 'markdown');
    assert.equal(converted.cells[0].cell_type, 'markdown');
    assert.equal(converted.cells[0].outputs, undefined);

    const afterDelete = deleteCell(converted, 0);
    assert.equal(afterDelete.cells.length, 0);
  });

  test('resolveCellAttachmentDataUrl restricts raster data: passthrough and routes SVG payloads through svgSanitizer', () => {
    const rejectScriptSvg = (xml) => (xml.includes('<script') ? null : xml);

    // Valid raster base64 data URL passes through
    assert.equal(
      resolveCellAttachmentDataUrl(
        { 'ok.png': { 'image/png': 'data:image/png;base64,iVBORw0KGgo=' } },
        'ok.png',
        rejectScriptSvg,
      ),
      'data:image/png;base64,iVBORw0KGgo=',
    );

    // Malformed / non-base64 / non-allowlisted data: URLs under raster MIME are rejected
    assert.equal(
      resolveCellAttachmentDataUrl(
        { 'bad1.png': { 'image/png': 'data:image/png,not-base64' } },
        'bad1.png',
        rejectScriptSvg,
      ),
      null,
    );
    assert.equal(
      resolveCellAttachmentDataUrl(
        { 'bad2.png': { 'image/png': 'data:image/x-icon;base64,AAAA' } },
        'bad2.png',
        rejectScriptSvg,
      ),
      null,
    );

    // SVG smuggled inside a raster MIME key MUST still go through svgSanitizer
    assert.equal(
      resolveCellAttachmentDataUrl(
        { 'evil.png': { 'image/png': 'data:image/svg+xml;utf8,<svg><script>alert(1)</script></svg>' } },
        'evil.png',
        rejectScriptSvg,
      ),
      null,
    );
    const safeSvgUrl = resolveCellAttachmentDataUrl(
      { 'safe.png': { 'image/png': 'data:image/svg+xml;utf8,<svg><circle r="5"/></svg>' } },
      'safe.png',
      rejectScriptSvg,
    );
    assert.ok(safeSvgUrl && safeSvgUrl.startsWith('data:image/svg+xml;base64,'));
  });

  test('parseLatexInput handles single-block vs multi-block delimiters and notebookToMarkdown escapes backtick fences', () => {
    assert.deepEqual(parseLatexInput('$$E = mc^2$$'), { mode: 'katex', tex: 'E = mc^2', display: true });
    assert.deepEqual(parseLatexInput('\\[a + b\\]'), { mode: 'katex', tex: 'a + b', display: true });
    assert.deepEqual(parseLatexInput('\\(x + y\\)'), { mode: 'katex', tex: 'x + y', display: false });
    assert.deepEqual(parseLatexInput('$z$'), { mode: 'katex', tex: 'z', display: false });
    assert.deepEqual(parseLatexInput('\\begin{align}a &= 1\\end{align}'), {
      mode: 'katex',
      tex: '\\begin{align}a &= 1\\end{align}',
      display: true,
    });

    // Multi-block LaTeX must NOT strip outer delimiters into broken KaTeX
    const multiDollar = parseLatexInput('$$a = 1$$\n\n$$b = 2$$');
    assert.equal(multiDollar.mode, 'markdown');
    assert.equal(multiDollar.tex, '$$a = 1$$\n\n$$b = 2$$');

    const multiBracket = parseLatexInput('\\[a = 1\\]\n\\[b = 2\\]');
    assert.equal(multiBracket.mode, 'markdown');
    assert.ok(multiBracket.tex.includes('$$\na = 1\n$$'));
    assert.ok(multiBracket.tex.includes('$$\nb = 2\n$$'));

    const multiParen = parseLatexInput('\\(x\\) and \\(y\\)');
    assert.equal(multiParen.mode, 'markdown');
    assert.equal(multiParen.tex, '$x$ and $y$');

    // Backtick fence escaping in notebookToMarkdown
    const docWithFences = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: { kernelspec: { language: 'python' } },
        cells: [
          {
            id: 'c1',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: 'md = """```python\nprint(1)\n```"""',
            outputs: [{ output_type: 'stream', name: 'stdout', text: '```json\n{}\n```\n~~~~\n' }],
          },
        ],
      }),
    ).doc;
    assert.ok(docWithFences);
    const exported = notebookToMarkdown(docWithFences);
    assert.ok(exported.includes('~~~~python\nmd = """```python\nprint(1)\n```"""\n~~~~'));
    assert.ok(exported.includes('~~~~~text\n```json\n{}\n```\n~~~~\n~~~~~'));
  });

  test('upgrades nbformat_minor to 5 when emitting cell IDs, matches skinny save echoes, and validates pure base64 attachments', () => {
    // ri-21: nbformat 4.4 notebook serialized with cell IDs upgrades nbformat_minor to 5
    const v44 = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 4,
        metadata: {},
        cells: [{ cell_type: 'code', execution_count: null, metadata: {}, source: 'x = 1', outputs: [] }],
      }),
    ).doc;
    assert.ok(v44);
    const reserialized = JSON.parse(serializeNotebook(v44));
    assert.equal(reserialized.nbformat, 4);
    assert.equal(reserialized.nbformat_minor, 5);
    assert.ok(typeof reserialized.cells[0].id === 'string' && reserialized.cells[0].id.length > 0);

    // ri-4 + ri1-1: structural signature matches large inline output against backend skinny __yiOutputRef echo,
    // while detecting inline output-only changes (e.g. external process updating stdout or text/plain)
    const bigPng = 'A'.repeat(140_000);
    const fullDoc = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: { title: 'Sig' },
        cells: [
          {
            id: 'c1',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: 'plot()',
            outputs: [
              { output_type: 'stream', name: 'stdout', text: 'v1\n' },
              { output_type: 'display_data', metadata: {}, data: { 'image/png': bigPng, 'text/plain': 'fig1' } },
            ],
          },
        ],
      }),
    ).doc;
    const skinnyDoc = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: { title: 'Sig' },
        cells: [
          {
            id: 'c1',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: 'plot()',
            outputs: [
              { output_type: 'stream', name: 'stdout', text: 'v1\n' },
              {
                output_type: 'display_data',
                metadata: {},
                data: {
                  'image/png': { __yiOutputRef: { id: 'c0-o1-image_png', mime: 'image/png', bytes: 140002, sha256: 'abc' } },
                  'text/plain': 'fig1',
                },
              },
            ],
          },
        ],
      }),
    ).doc;
    const outputChangedDoc = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: { title: 'Sig' },
        cells: [
          {
            id: 'c1',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: 'plot()',
            outputs: [
              { output_type: 'stream', name: 'stdout', text: 'v2-external\n' },
              {
                output_type: 'display_data',
                metadata: {},
                data: {
                  'image/png': { __yiOutputRef: { id: 'c0-o1-image_png', mime: 'image/png', bytes: 140002, sha256: 'abc' } },
                  'text/plain': 'fig1',
                },
              },
            ],
          },
        ],
      }),
    ).doc;
    assert.ok(fullDoc && skinnyDoc && outputChangedDoc);
    assert.equal(buildNotebookStructuralSignature(fullDoc), buildNotebookStructuralSignature(skinnyDoc));
    assert.notEqual(buildNotebookStructuralSignature(fullDoc), buildNotebookStructuralSignature(outputChangedDoc));

    // ri2-1: UTF-8 JSON byte threshold (128 KiB) matches backend detachment for multi-byte CJK,
    // ANSI escapes (\u001b), and dense string[] arrays whose UTF-16 length is <= 65,536
    const cjkLarge = '\u6c49'.repeat(50_000); // 50k UTF-16 chars, ~150 KiB UTF-8 JSON
    const ansiLarge = '\x1b'.repeat(25_000); // 25k UTF-16 chars, ~150 KiB JSON (\u001b)
    const arrLarge = Array.from({ length: 35_000 }, () => 'a'); // 35k joined chars, ~140 KiB JSON
    const multiByteFull = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: {},
        cells: [
          {
            id: 'mb1',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: 'run()',
            outputs: [
              { output_type: 'stream', name: 'stdout', text: cjkLarge },
              { output_type: 'error', ename: 'Err', evalue: 'x', traceback: [ansiLarge] },
              { output_type: 'stream', name: 'stderr', text: arrLarge },
            ],
          },
        ],
      }),
    ).doc;
    const multiByteSkinny = parseNotebook(
      JSON.stringify({
        nbformat: 4,
        nbformat_minor: 5,
        metadata: {},
        cells: [
          {
            id: 'mb1',
            cell_type: 'code',
            execution_count: 1,
            metadata: {},
            source: 'run()',
            outputs: [
              { output_type: 'stream', name: 'stdout', text: { __yiOutputRef: { id: 'c0-o0-stream_stdout', mime: 'stream/stdout', bytes: 150002, sha256: 'a' } } },
              { output_type: 'error', ename: 'Err', evalue: 'x', traceback: { __yiOutputRef: { id: 'c0-o1-error_traceback', mime: 'error/traceback', bytes: 150004, sha256: 'b' } } },
              { output_type: 'stream', name: 'stderr', text: { __yiOutputRef: { id: 'c0-o2-stream_stderr', mime: 'stream/stderr', bytes: 140001, sha256: 'c' } } },
            ],
          },
        ],
      }),
    ).doc;
    assert.ok(multiByteFull && multiByteSkinny);
    assert.equal(
      buildNotebookStructuralSignature(multiByteFull),
      buildNotebookStructuralSignature(multiByteSkinny),
    );

    // ri-19: pure base64 attachment branch rejects invalid characters
    assert.equal(
      resolveCellAttachmentDataUrl({ 'bad.png': { 'image/png': 'not!valid@base64#chars' } }, 'bad.png'),
      null,
    );
    assert.equal(
      resolveCellAttachmentDataUrl({ 'ok.png': { 'image/png': 'iVBORw0KGgo=' } }, 'ok.png'),
      'data:image/png;base64,iVBORw0KGgo=',
    );
  });
});
