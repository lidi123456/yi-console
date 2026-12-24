import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { Marked } from 'marked';
import {
  createNoRawHtmlExtension,
  createNoteBareLinkExtension,
  extractCodespanRawText,
  noteDefaultLabel,
  renderNoteLinkHtml,
} from '../src/chatMarkdownHtml.ts';
import { parseNoteHref } from '../src/chatNoteParse.ts';
import { reconcileMarkdownBlocks } from '../src/embedDomReconcile.ts';
import {
  classifyMediaExt,
  isClosedCodeFence,
  isUnfinishedStreamingLine,
  parseFenceMeta,
} from '../src/embedMarkdown.ts';
import { createMathMarkdownExtensions, isClosedMathFence } from '../src/mathMarkdown.ts';
import { observeTableResize } from '../src/resizeObserverPool.ts';
import {
  createStreamingMarkdownRenderer,
  hasUnsafeIncrementalConstructs,
  rebaseChunkHtml,
  rebaseEmbeds,
  scanStreamingMarkdownBlocks,
  StreamingMarkdownSession,
} from '../src/streamingMarkdown.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

// Mirror of `app/src/util.ts` `renderDiagramMarkdown` using the exact same Marked extensions
// and renderers so unit tests can assert 100% byte-for-byte equivalence under Node without DOM/i18n.
const escAttr = (s) =>
  s.replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

function basename(p) {
  const parts = p.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? p;
}

function hostPath(h) {
  let p = h;
  if (/%[0-9a-fA-F]{2}/.test(p)) {
    try {
      p = decodeURIComponent(p);
    } catch {
      /* keep raw */
    }
  }
  if (/^file:/i.test(p)) {
    p = p.replace(/^file:(\/\/[^/]*)?/i, '');
  } else if (
    /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(p) &&
    !/^[a-zA-Z]:[\\/]/.test(p) &&
    !/^[^\\/:]*\.[^\\/:]+:\d+(:\d+)?(#.*)?$/.test(p)
  ) {
    return null;
  }
  if (/^\/[a-zA-Z]:[\\/]/.test(p)) p = p.slice(1);
  return p || null;
}

function classifyImageSrc(href) {
  const h = href.trim();
  if (/^https?:\/\//i.test(h)) return { kind: 'web', src: h };
  if (/^data:image\//i.test(h)) return { kind: 'data', src: h };
  const p = hostPath(h);
  return p ? { kind: 'file', src: p } : { kind: 'other', src: h };
}

function parseFileHref(href) {
  const h = href.trim();
  if (!h || h.startsWith('#') || h.startsWith('//')) return null;
  let p = hostPath(h);
  if (!p) return null;
  let line;
  const hash = p.lastIndexOf('#');
  if (hash > 0) {
    const m = /^#L(\d+)/i.exec(p.slice(hash));
    if (m) line = Number(m[1]);
    p = p.slice(0, hash);
  }
  const c = /:(\d+)(?::\d+)?$/.exec(p);
  if (c) {
    line ??= Number(c[1]);
    p = p.slice(0, c.index);
  }
  if (!p) return null;
  return { path: p, line: line && line > 0 ? line : undefined };
}

function pathCandidate(text) {
  let t = text.trim();
  if (t.length < 3 || t.length > 300 || /[\s()<>{}[\]"'`=,;|$!^]/.test(t)) return null;
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(t) || t.startsWith('//') || t.startsWith('#')) return null;
  t = t.replace(/[\\/]\*\*?$/, '/');
  if (/[*?]/.test(t)) return null;
  const f = parseFileHref(t);
  if (!f) return null;
  const hasSep = /[\\/]/.test(f.path.replace(/[\\/]$/, ''));
  const hasExt = /\.[a-zA-Z][a-zA-Z0-9]{0,7}$/.test(f.path);
  if (!hasSep && !hasExt) return null;
  return f;
}

function createMirrorDiagramMarkdown() {
  let activeCtx = null;
  let seq = 0;

  const advanceScanPos = (ctx, raw) => {
    if (!raw) return;
    const idx = ctx.src.indexOf(raw, ctx.scanPos);
    if (idx >= 0) ctx.scanPos = idx + raw.length;
  };

  const nextSlotKey = (ctx, kind) => {
    const idx = ctx.slotCounts[kind] ?? 0;
    ctx.slotCounts[kind] = idx + 1;
    return `${kind}:${idx}`;
  };

  const parser = new Marked(
    {
      gfm: true,
      breaks: true,
      renderer: {
        link({ href, title, tokens }) {
          const rawHref = (href ?? '').trim();
          if (/^yi-note:/i.test(rawHref)) {
            const note = parseNoteHref(rawHref);
            if (!note) return this.parser.parseInline(tokens) || escAttr(rawHref);
            const label = this.parser.parseInline(tokens) || escAttr(noteDefaultLabel(note));
            return renderNoteLinkHtml(note, label, title);
          }
          const f = parseFileHref(rawHref);
          if (!f) return false;
          const label = this.parser.parseInline(tokens) || escAttr(basename(f.path) || f.path);
          const where = f.line ? `${f.path}:${f.line}` : f.path;
          const line = f.line ? ` data-line="${f.line}"` : '';
          return `<a class="md-file" role="link" tabindex="0" data-path="${escAttr(f.path)}"${line} title="${escAttr(title || where)}"><span class="md-file-icon"></span><span class="md-file-label">${label}</span></a>`;
        },
        codespan(token) {
          if (!token.inLink) {
            const note = parseNoteHref(extractCodespanRawText(token));
            if (note) return renderNoteLinkHtml(note, escAttr(noteDefaultLabel(note)));
          }
          const { text } = token;
          const f = pathCandidate(text);
          if (!f) return false;
          const line = f.line ? ` data-line="${f.line}"` : '';
          return `<code class="md-pathcand" data-path="${escAttr(f.path)}"${line}>${escAttr(text)}</code>`;
        },
        code(token) {
          const ctx = activeCtx;
          advanceScanPos(ctx, token.raw);
          const meta = parseFenceMeta(token.lang);
          const lang = meta.lang;
          if (lang === 'mermaid') {
            const closed = isClosedCodeFence(token.raw);
            const index = ctx.diagrams.push({ source: token.text, closed }) - 1;
            if (ctx.embedsEnabled) {
              const slotKey = nextSlotKey(ctx, 'mermaid');
              ctx.embeds.push({ slotKey, kind: 'mermaid', source: token.text, closed });
              return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>`;
            }
            return `<div data-diagram="${ctx.marker}" data-index="${index}"></div>`;
          }
          if (lang === 'math' && isClosedMathFence(token.raw)) {
            const tex = token.text.trim();
            if (!tex) return false;
            const index = ctx.maths.push({ tex, display: true, raw: token.raw.trimEnd() }) - 1;
            return `<div class="md-math-block" data-math="${ctx.marker}" data-index="${index}"></div>\n`;
          }
          if (ctx.embedsEnabled && (lang === 'html' || lang === 'svg')) {
            const closed = isClosedCodeFence(token.raw);
            const kind = lang === 'html' ? 'html-code' : 'svg-code';
            const slotKey = nextSlotKey(ctx, kind);
            ctx.embeds.push({
              slotKey,
              kind,
              source: token.text,
              closed,
              autoPreview: meta.preview,
              lang,
            });
            return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>`;
          }
          return false;
        },
        image({ href, text, title }) {
          const c = classifyImageSrc(href ?? '');
          if (c.kind === 'data') return false;
          if (c.kind === 'other') return escAttr(text || href || '');
          const ctx = activeCtx;
          if (ctx.embedsEnabled) {
            const mediaKind = classifyMediaExt(c.src);
            if (mediaKind === 'video' || mediaKind === 'audio') {
              const slotKey = nextSlotKey(ctx, mediaKind);
              ctx.embeds.push({
                slotKey,
                kind: mediaKind,
                sourceKind: c.kind === 'web' ? 'web' : 'file',
                src: c.src,
                title: text || title || basename(c.src) || c.src,
              });
              return `<span class="md-embed-slot md-embed-inline" data-embed="${ctx.marker}" data-slot="${slotKey}"></span>`;
            }
          }
          const t = title ? ` data-title="${escAttr(title)}"` : '';
          return `<span class="md-rimg" data-kind="${c.kind}" data-src="${escAttr(c.src)}" data-alt="${escAttr(text ?? '')}"${t}></span>`;
        },
        paragraph(token) {
          const ctx = activeCtx;
          if (!ctx.embedsEnabled || !token.tokens?.length) return false;
          let linkTok = null;
          for (const child of token.tokens) {
            if (child.type === 'text' && !child.raw.trim()) continue;
            if (child.type === 'link' && !linkTok) {
              linkTok = child;
              continue;
            }
            advanceScanPos(ctx, token.raw);
            return false;
          }
          if (!linkTok || !linkTok.href) {
            advanceScanPos(ctx, token.raw);
            return false;
          }
          if (ctx.streaming) {
            const check = isUnfinishedStreamingLine(ctx.src, token.raw, ctx.scanPos);
            ctx.scanPos = check.nextPos;
            if (check.unfinished) return false;
          } else {
            advanceScanPos(ctx, token.raw);
          }
          const rawHref = linkTok.href.trim();
          const labelText = (linkTok.text || '').trim();
          if (/^https?:\/\//i.test(rawHref)) {
            const mediaKind = classifyMediaExt(rawHref);
            if (mediaKind === 'video' || mediaKind === 'audio') {
              const slotKey = nextSlotKey(ctx, mediaKind);
              ctx.embeds.push({
                slotKey,
                kind: mediaKind,
                sourceKind: 'web',
                src: rawHref,
                title: labelText || linkTok.title || basename(rawHref.split(/[?#]/)[0]) || rawHref,
              });
              return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>\n`;
            }
            return false;
          }
          const f = parseFileHref(rawHref);
          if (!f || f.line) return false;
          const mediaKind = classifyMediaExt(f.path);
          if (mediaKind === 'video' || mediaKind === 'audio') {
            const slotKey = nextSlotKey(ctx, mediaKind);
            ctx.embeds.push({
              slotKey,
              kind: mediaKind,
              sourceKind: 'file',
              src: f.path,
              title: labelText || linkTok.title || basename(f.path) || f.path,
            });
            return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>\n`;
          }
          if (mediaKind === 'html') {
            const slotKey = nextSlotKey(ctx, 'html-file');
            ctx.embeds.push({
              slotKey,
              kind: 'html-file',
              path: f.path,
              title: labelText || linkTok.title || basename(f.path) || f.path,
            });
            return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>\n`;
          }
          return false;
        },
      },
    },
    createNoRawHtmlExtension(),
    createNoteBareLinkExtension(),
    createMathMarkdownExtensions(() => activeCtx),
  );

  return function renderDiagramMarkdown(src, opts = {}) {
    const embedsEnabled = opts.embeds === true;
    const streaming = opts.streaming === true;
    const diagrams = [];
    const embeds = [];
    const maths = [];
    const marker = `yi-test-${++seq}`;
    const prev = activeCtx;
    activeCtx = {
      marker,
      src,
      scanPos: 0,
      streaming,
      diagrams,
      embeds,
      embedsEnabled,
      slotCounts: {},
      maths,
    };
    let html;
    try {
      html = parser.parse(src, { async: false });
    } finally {
      activeCtx = prev;
    }
    return Object.freeze({
      html,
      diagrams: Object.freeze(diagrams.map((d) => Object.freeze({ ...d }))),
      embeds: Object.freeze(embeds.map((e) => Object.freeze({ ...e }))),
      maths: Object.freeze(maths.map((m) => Object.freeze({ ...m }))),
      marker,
      cloneContent() {
        throw new Error('DOM cloneContent not wired in headless mirror');
      },
    });
  };
}

function normalizeMarker(html, marker) {
  if (!marker) return html;
  return html.split(marker).join('__MARKER__');
}

function assertEquivalent(inc, full, label) {
  assert.equal(
    normalizeMarker(inc.html, inc.marker),
    normalizeMarker(full.html, full.marker),
    `HTML mismatch at ${label}`,
  );
  assert.deepEqual(inc.maths, full.maths, `maths mismatch at ${label}`);
  assert.deepEqual(inc.diagrams, full.diagrams, `diagrams mismatch at ${label}`);
  assert.deepEqual(inc.embeds, full.embeds, `embeds mismatch at ${label}`);

  // Every placeholder in incremental HTML must carry the unified `inc.marker` (no leaked chunk markers)
  for (const m of inc.html.matchAll(/data-(?:math|diagram|embed)="([^"]+)"/g)) {
    assert.equal(m[1], inc.marker, `un-unified marker "${m[1]}" != "${inc.marker}" at ${label}`);
  }
}

function chunkOffsetsBySize(text, step) {
  const offsets = [];
  for (let i = step; i < text.length; i += step) offsets.push(i);
  offsets.push(text.length);
  return offsets;
}

function chunkOffsetsByLine(text) {
  const offsets = [];
  let pos = 0;
  while (pos < text.length) {
    const nl = text.indexOf('\n', pos);
    if (nl < 0) {
      offsets.push(text.length);
      break;
    }
    offsets.push(nl + 1);
    pos = nl + 1;
  }
  if (offsets.length === 0) offsets.push(0);
  return offsets;
}

const COMPLEX_DOCUMENT = [
  '# Architecture Overview',
  '',
  'Introductory paragraph with inline math $E = mc^2$ and file reference `app/src/streamingMarkdown.ts:12`.',
  '',
  'Setext Primary Heading',
  '======================',
  '',
  'Setext Secondary Heading',
  '------------------------',
  '',
  'A paragraph before a 3-backtick code fence:',
  '',
  '```ts',
  'export function sum(a: number, b: number): number {',
  '',
  '  return a + b;',
  '}',
  '```',
  '',
  'Now a 4-backtick outer fence wrapping a 3-backtick inner fence with blank lines:',
  '',
  '````markdown',
  'Inner example:',
  '```js',
  'const x = 1;',
  '',
  'const y = 2;',
  '```',
  'Still inside the 4-backtick block.',
  '````',
  '',
  'Tilde fenced code block:',
  '',
  '~~~python',
  'def fib(n):',
  '',
  '    return n if n < 2 else fib(n - 1) + fib(n - 2)',
  '~~~',
  '',
  '- Loose list item 1 with inline formula $\\alpha + \\beta$',
  '',
  '  Indented continuation paragraph belonging to item 1.',
  '',
  '- Loose list item 2 with nested sublist:',
  '  - Nested item A',
  '  - Nested item B',
  '',
  '1. Ordered item one',
  '',
  '2. Ordered item two',
  '',
  '> Blockquote paragraph 1',
  '>',
  '> Blockquote paragraph 2 with $x_1^2 + x_2^2 = r^2$',
  '',
  '| Component | Complexity | Formula |',
  '| --- | :---: | ---: |',
  '| Incremental Cache | $O(M)$ | $\\sum_{i=1}^{n} c_i$ |',
  '| Shared Observer | $O(1)$ | $1$ |',
  '',
  'Display math block spanning a blank line:',
  '',
  '$$',
  '\\int_{-\\infty}^{\\infty} e^{-x^2} \\, dx = \\sqrt{\\pi}',
  '',
  '\\zeta(2) = \\frac{\\pi^2}{6}',
  '$$',
  '',
  'First Mermaid diagram:',
  '',
  '```mermaid',
  'graph TD',
  '  A[Stream Chunk] --> B[Incremental Cache]',
  '```',
  '',
  'Interactive HTML preview embed:',
  '',
  '```html preview',
  '<div class="demo"><strong>Live Card</strong></div>',
  '```',
  '',
  'Standalone streaming media link:',
  '',
  '[demo.mp4](/tmp/demo.mp4)',
  '',
  'Second Mermaid diagram (verifies slot rebasing to mermaid:1):',
  '',
  '```mermaid',
  'sequenceDiagram',
  '  Client->>Parser: delta',
  '  Parser-->>Client: rebased fragment',
  '```',
  '',
  'Second HTML preview embed (verifies slot rebasing to html-code:1):',
  '',
  '```html preview',
  '<section>Second preview</section>',
  '```',
  '',
  'Closed math fence:',
  '',
  '```math',
  'a^2 + b^2 = c^2',
  '```',
  '',
  '---',
  '',
  'Final summary paragraph with **bold**, *italic*, and `inline code`.',
].join('\n');

describe('streamingMarkdown: chunk-by-chunk equivalence against full renderDiagramMarkdown', () => {
  const renderFull = createMirrorDiagramMarkdown();

  test('1-char, 7-char, 64-char, and line-by-line streaming match full parse at every step (embeds: true)', () => {
    const schedules = [
      { name: '1-char', offsets: chunkOffsetsBySize(COMPLEX_DOCUMENT, 1) },
      { name: '7-char', offsets: chunkOffsetsBySize(COMPLEX_DOCUMENT, 7) },
      { name: '64-char', offsets: chunkOffsetsBySize(COMPLEX_DOCUMENT, 64) },
      { name: 'line-by-line', offsets: chunkOffsetsByLine(COMPLEX_DOCUMENT) },
    ];

    for (const sched of schedules) {
      const session = createStreamingMarkdownRenderer(renderFull);
      assert.ok(session instanceof StreamingMarkdownSession);
      for (let i = 0; i < sched.offsets.length; i++) {
        const end = sched.offsets[i];
        const prefix = COMPLEX_DOCUMENT.slice(0, end);
        const inc = session.render(prefix, { embeds: true });
        const full = renderFull(prefix, { cache: false, embeds: true, streaming: true });
        assertEquivalent(inc, full, `${sched.name} step ${i} (len=${end})`);
      }
      const stats = session.getStats();
      assert.equal(stats.bailedOut, false, `${sched.name}: should not bail out on clean document`);
      assert.ok(stats.frozenChunkCount >= 8, `${sched.name}: expected multiple frozen chunks, got ${stats.frozenChunkCount}`);
      assert.ok(stats.frozenOffset > COMPLEX_DOCUMENT.length * 0.7, `${sched.name}: expected most of document frozen`);
    }
  });

  test('embeds: false mode rebases legacy data-diagram indices identically across streaming chunks', () => {
    const session = createStreamingMarkdownRenderer(renderFull);
    for (const end of chunkOffsetsBySize(COMPLEX_DOCUMENT, 19)) {
      const prefix = COMPLEX_DOCUMENT.slice(0, end);
      const inc = session.render(prefix, { embeds: false });
      const full = renderFull(prefix, { cache: false, embeds: false, streaming: true });
      assertEquivalent(inc, full, `embeds=false len=${end}`);
    }
    const finalRes = session.render(COMPLEX_DOCUMENT, { embeds: false });
    assert.equal(finalRes.diagrams.length, 2);
    assert.equal(finalRes.embeds.length, 0);
    assert.match(finalRes.html, /data-diagram="[^"]+" data-index="0"/);
    assert.match(finalRes.html, /data-diagram="[^"]+" data-index="1"/);
  });

  test('unclosed mid-stream code fences, math fences, and display math blocks match full parse char-by-char', () => {
    const unclosedCases = [
      'Para 1\n\nPara 2\n\n```ts\nconst a = 1;\n\nconst b = 2;',
      'Para 1\n\nPara 2\n\n````md\n```js\nhello\n\nworld\n```',
      'Para 1\n\nPara 2\n\n~~~bash\necho 1\n\necho 2',
      'Para 1\n\nPara 2\n\n```mermaid\ngraph LR\n  A --> B',
      'Para 1\n\nPara 2\n\n```html preview\n<div>streaming...',
      'Para 1\n\nPara 2\n\n```math\nx^2 + y^2',
      'Para 1\n\nPara 2\n\n$$\na = 1\n\nb = 2',
    ];

    for (const doc of unclosedCases) {
      const session = createStreamingMarkdownRenderer(renderFull);
      for (let i = 1; i <= doc.length; i++) {
        const prefix = doc.slice(0, i);
        const inc = session.render(prefix, { embeds: true });
        const full = renderFull(prefix, { cache: false, embeds: true, streaming: true });
        assertEquivalent(inc, full, `unclosed case "${doc.slice(0, 28)}..." len=${i}`);
      }
    }
  });

  test('CRLF line endings and pipe-less GFM tables stream with exact fidelity', () => {
    const doc = [
      'Paragraph one.',
      '',
      'Col A | Col B',
      '--- | ---',
      'alpha | beta',
      'gamma | delta',
      '',
      'Paragraph two.',
      '',
      'Paragraph three.',
      '',
    ].join('\r\n');

    const session = createStreamingMarkdownRenderer(renderFull);
    for (const end of chunkOffsetsBySize(doc, 3)) {
      const prefix = doc.slice(0, end);
      const inc = session.render(prefix, { embeds: true });
      const full = renderFull(prefix, { cache: false, embeds: true, streaming: true });
      assertEquivalent(inc, full, `crlf len=${end}`);
    }
    assert.ok(session.getStats().frozenChunkCount >= 1);
  });
});

describe('streamingMarkdown: safety bailout and non-monotonic reset', () => {
  const renderFull = createMirrorDiagramMarkdown();

  test('bails out seamlessly when reference-link definitions arrive anywhere in the stream', () => {
    const doc = [
      'Please review the [API guide][docs] and [spec].',
      '',
      'First middle paragraph with **emphasis**.',
      '',
      'Second middle paragraph with $x + y = z$.',
      '',
      'Third middle paragraph before definitions.',
      '',
      '[docs]: https://example.com/api "API Guide"',
      '[spec]: https://example.com/spec',
    ].join('\n');

    const session = createStreamingMarkdownRenderer(renderFull);
    let frozeBeforeRef = false;
    for (let i = 1; i <= doc.length; i++) {
      const prefix = doc.slice(0, i);
      const inc = session.render(prefix, { embeds: true });
      const full = renderFull(prefix, { cache: false, embeds: true, streaming: true });
      assertEquivalent(inc, full, `ref-link len=${i}`);
      if (!prefix.includes('[docs]:') && session.getStats().frozenChunkCount > 0) {
        frozeBeforeRef = true;
      }
    }
    assert.equal(frozeBeforeRef, true, 'prefix should freeze before ref definition arrives');
    assert.equal(session.getStats().bailedOut, true, 'must bail out once ref definition arrives');
    const finalRes = session.render(doc, { embeds: true });
    assert.match(finalRes.html, /<a href="https:\/\/example\.com\/api" title="API Guide">API guide<\/a>/);
    assert.match(finalRes.html, /<a href="https:\/\/example\.com\/spec">spec<\/a>/);
  });

  test('bails out on footnotes, nested blockquote/list ref defs, and list-inline fences, but ignores ref defs inside code fences', () => {
    assert.equal(hasUnsafeIncrementalConstructs('Intro\n\n[^1]: Footnote body\n'), true);
    assert.equal(hasUnsafeIncrementalConstructs('Intro\n\n> [docs]: https://example.com\n'), true);
    assert.equal(hasUnsafeIncrementalConstructs('Intro\n\n- [docs]: https://example.com\n'), true);
    assert.equal(hasUnsafeIncrementalConstructs('Intro\n\n[multi\nline]: https://example.com\n'), true);
    assert.equal(hasUnsafeIncrementalConstructs('Intro\n\n- ```js\n  const x = 1;\n  ```\n'), true);

    // Reference-link-looking text inside fenced or indented code blocks must NOT trigger bailout
    const insideFence = 'Para 1\n\nPara 2\n\n```md\n[docs]: https://example.com\n```\n\nPara 3\n';
    assert.equal(hasUnsafeIncrementalConstructs(insideFence), false);

    const insideIndented = 'Para 1\n\n    [docs]: https://example.com\n\nPara 2\n';
    assert.equal(hasUnsafeIncrementalConstructs(insideIndented), false);

    // Verify list-inline fence parity case still matches full parse 100% identically via bailout
    const listFenceDoc = [
      'Para 1',
      '',
      '- ```js',
      '  x = 1',
      '  ```',
      '',
      '```',
      'a = 1',
      '',
      'b = 2',
      '```',
      '',
      'End',
    ].join('\n');
    const session = createStreamingMarkdownRenderer(renderFull);
    for (const end of chunkOffsetsBySize(listFenceDoc, 5)) {
      const prefix = listFenceDoc.slice(0, end);
      assertEquivalent(
        session.render(prefix, { embeds: true }),
        renderFull(prefix, { cache: false, embeds: true, streaming: true }),
        `list-fence len=${end}`,
      );
    }
    assert.equal(session.getStats().bailedOut, true);
  });

  test('bails out cleanly on unclosed <script>/<!-- prose so createNoRawHtmlExtension never inverts fences or hides ref-defs', () => {
    const scriptFenceDoc = [
      'Intro paragraph.',
      '',
      'Second paragraph.',
      '',
      '<script>',
      '',
      '```html',
      '</script>',
      '```',
      '',
      '```ts',
      'const a = 1;',
      '',
      'const b = 2;',
      '```',
      '',
      'Outro.',
    ].join('\n');

    const session1 = createStreamingMarkdownRenderer(renderFull);
    for (let i = 1; i <= scriptFenceDoc.length; i++) {
      const prefix = scriptFenceDoc.slice(0, i);
      assertEquivalent(
        session1.render(prefix, { embeds: true }),
        renderFull(prefix, { cache: false, embeds: true, streaming: true }),
        `script-prose len=${i}`,
      );
    }
    assert.equal(session1.getStats().bailedOut, true);

    const commentRefDoc = [
      'Check [guide] for details.',
      '',
      'Para 1.',
      '',
      '<!-- unclosed html comment in prose',
      '',
      '```html',
      '-->',
      '```',
      '',
      '[guide]: https://example.com/guide',
    ].join('\n');

    const session2 = createStreamingMarkdownRenderer(renderFull);
    for (let i = 1; i <= commentRefDoc.length; i++) {
      const prefix = commentRefDoc.slice(0, i);
      assertEquivalent(
        session2.render(prefix, { embeds: true }),
        renderFull(prefix, { cache: false, embeds: true, streaming: true }),
        `comment-prose len=${i}`,
      );
    }
    assert.equal(session2.getStats().bailedOut, true);
    assert.match(session2.render(commentRefDoc, { embeds: true }).html, /<a href="https:\/\/example\.com\/guide">guide<\/a>/);

    // Single-line escaped tags/comments must NOT trigger unnecessary bailout
    const inlineTagsDoc = [
      'Para 0 with <audio controls> and <b>bold</b>.',
      '',
      '<!-- inline comment -->',
      '',
      'Para 2.',
      '',
      'Para 3.',
      '',
    ].join('\n');
    const session3 = createStreamingMarkdownRenderer(renderFull);
    const r3 = session3.render(inlineTagsDoc, { embeds: true });
    assertEquivalent(r3, renderFull(inlineTagsDoc, { cache: false, embeds: true, streaming: true }), 'inline-tags');
    assert.equal(session3.getStats().bailedOut, false);
    assert.ok(session3.getStats().frozenChunkCount >= 1);
  });

  test('handles speculative $$ backtracking prose, nested fences, empty blocks, and ref-defs inside unclosed $$', () => {
    // Prose starting with `$$ is the shell PID` followed by bash fence containing `echo $$ done` and a second fence
    const shellPidDoc = [
      'See [bash-ref] below.',
      '',
      'Para 1.',
      '',
      '$$ is the shell PID',
      '',
      '```bash',
      'echo $$ done',
      '```',
      '',
      '```ts',
      'const first = 1;',
      '',
      'const second = 2;',
      '```',
      '',
      '[bash-ref]: https://example.com/bash',
    ].join('\n');

    const session1 = createStreamingMarkdownRenderer(renderFull);
    for (let i = 1; i <= shellPidDoc.length; i++) {
      const prefix = shellPidDoc.slice(0, i);
      assertEquivalent(
        session1.render(prefix, { embeds: true }),
        renderFull(prefix, { cache: false, embeds: true, streaming: true }),
        `shell-pid-math len=${i}`,
      );
    }
    assert.equal(session1.getStats().bailedOut, true);
    assert.match(session1.render(shellPidDoc, { embeds: true }).html, /<a href="https:\/\/example\.com\/bash">bash-ref<\/a>/);

    // Clean standalone `$$` opener followed by a code fence with backtracking `echo $$ done`
    const cleanBacktrackDoc = [
      'Para 0.',
      '',
      'Para 1.',
      '',
      '$$',
      '```bash',
      'echo $$ done',
      '```',
      '',
      '```ts',
      'const x = 1;',
      '',
      'const y = 2;',
      '```',
    ].join('\n');

    const session2 = createStreamingMarkdownRenderer(renderFull);
    for (let i = 1; i <= cleanBacktrackDoc.length; i++) {
      const prefix = cleanBacktrackDoc.slice(0, i);
      assertEquivalent(
        session2.render(prefix, { embeds: true }),
        renderFull(prefix, { cache: false, embeds: true, streaming: true }),
        `clean-math-backtrack len=${i}`,
      );
    }
    assert.equal(session2.getStats().bailedOut, true);

    // Unclosed `$$` followed by a ref-def (even without trailing newline) must resolve `[docs]` immediately
    const unclosedMathRefDoc = [
      'Read [docs] here.',
      '',
      'Para 1.',
      '',
      'Para 2.',
      '',
      '$$',
      'x + y',
      '',
      '[docs]: https://example.com/math-docs',
    ].join('\n');

    const session3 = createStreamingMarkdownRenderer(renderFull);
    for (let i = 1; i <= unclosedMathRefDoc.length; i++) {
      const prefix = unclosedMathRefDoc.slice(0, i);
      assertEquivalent(
        session3.render(prefix, { embeds: true }),
        renderFull(prefix, { cache: false, embeds: true, streaming: true }),
        `unclosed-math-ref len=${i}`,
      );
    }
    assert.equal(session3.getStats().bailedOut, true);
    assert.match(session3.render(unclosedMathRefDoc, { embeds: true }).html, /<a href="https:\/\/example\.com\/math-docs">docs<\/a>/);

    // Empty `$$\n\n$$` backtracks in mathMarkdown.ts and bails out cleanly
    const emptyMathDoc = 'Para 0.\n\nPara 1.\n\n$$\n\n$$\n\nPara 2.\n';
    const session4 = createStreamingMarkdownRenderer(renderFull);
    assertEquivalent(
      session4.render(emptyMathDoc, { embeds: true }),
      renderFull(emptyMathDoc, { cache: false, embeds: true, streaming: true }),
      'empty-math',
    );
    assert.equal(session4.getStats().bailedOut, true);
  });

  test('bails out on CommonMark §5.2 list-continuation fences, display math, and 4+ space indented ref-defs without affecting ordinary lists', () => {
    const listCases = [
      {
        name: '2-space fence closed at 4 spaces inside - item',
        doc: [
          'Para 0.',
          '',
          'Para 1.',
          '',
          '- item',
          '',
          '  ```js',
          '  const a = 1;',
          '    ```',
          '',
          '```ts',
          'const x = 1;',
          '',
          'const y = 2;',
          '```',
        ].join('\n'),
      },
      {
        name: '4-space fence closed at 2 spaces inside 10. item',
        doc: [
          'Para 0.',
          '',
          'Para 1.',
          '',
          '10. item',
          '',
          '    ```js',
          '    const a = 1;',
          '  ```',
          '',
          '```ts',
          'const x = 1;',
          '',
          'const y = 2;',
          '```',
        ].join('\n'),
      },
      {
        name: 'unclosed 2-space fence inside - item terminated by col-0 paragraph after blank line',
        doc: [
          'Para 0.',
          '',
          'Para 1.',
          '',
          '- item',
          '',
          '  ```js',
          '  const a = 1;',
          '',
          'Paragraph outside list.',
          '',
          '```ts',
          'const x = 1;',
          '',
          'const y = 2;',
          '```',
        ].join('\n'),
      },
      {
        name: '4-space indented ref-def inside 10. item (including without trailing newline)',
        doc: [
          'See [docs] above.',
          '',
          'Para 1.',
          '',
          'Para 2.',
          '',
          '10. item',
          '',
          '    [docs]: https://example.com/list-ref',
        ].join('\n'),
      },
      {
        name: 'indented display math block inside - item',
        doc: [
          'Para 0.',
          '',
          'Para 1.',
          '',
          '- item',
          '',
          '  $$',
          '  a = 1',
          '    $$',
          '',
          'After list.',
        ].join('\n'),
      },
    ];

    for (const tc of listCases) {
      const session = createStreamingMarkdownRenderer(renderFull);
      for (let i = 1; i <= tc.doc.length; i++) {
        const prefix = tc.doc.slice(0, i);
        assertEquivalent(
          session.render(prefix, { embeds: true }),
          renderFull(prefix, { cache: false, embeds: true, streaming: true }),
          `${tc.name} len=${i}`,
        );
      }
      assert.equal(session.getStats().bailedOut, true, `${tc.name}: expected bailout`);
    }

    // Ordinary loose/nested lists and subsequent top-level indented code blocks must still freeze in O(M)
    const cleanListAndCode = [
      'Intro paragraph.',
      '',
      '- Loose item 1',
      '',
      '  Continuation paragraph of item 1.',
      '',
      '- Loose item 2',
      '  - Nested bullet A',
      '  - Nested bullet B',
      '',
      'Paragraph terminating the list.',
      '',
      '    [not-a-ref]: https://example.com',
      '',
      'Closing paragraph 1.',
      '',
      'Closing paragraph 2.',
      '',
    ].join('\n');

    const cleanSession = createStreamingMarkdownRenderer(renderFull);
    for (const end of chunkOffsetsBySize(cleanListAndCode, 11)) {
      const prefix = cleanListAndCode.slice(0, end);
      assertEquivalent(
        cleanSession.render(prefix, { embeds: true }),
        renderFull(prefix, { cache: false, embeds: true, streaming: true }),
        `clean-list-code len=${end}`,
      );
    }
    assert.equal(cleanSession.getStats().bailedOut, false);
    assert.ok(cleanSession.getStats().frozenChunkCount >= 2);
  });

  test('bails out on reference-link definitions with backslash-escaped brackets without ReDoS', () => {
    const escapedRefDoc = [
      'Link to [a\\]b] here.',
      '',
      'Middle paragraph 1.',
      '',
      'Middle paragraph 2.',
      '',
      '[a\\]b]: https://example.com/escaped-bracket',
    ].join('\n');

    assert.equal(hasUnsafeIncrementalConstructs(escapedRefDoc), true);
    const session = createStreamingMarkdownRenderer(renderFull);
    for (let i = 1; i <= escapedRefDoc.length; i++) {
      const prefix = escapedRefDoc.slice(0, i);
      assertEquivalent(
        session.render(prefix, { embeds: true }),
        renderFull(prefix, { cache: false, embeds: true, streaming: true }),
        `escaped-ref len=${i}`,
      );
    }
    assert.equal(session.getStats().bailedOut, true);
    assert.match(
      session.render(escapedRefDoc, { embeds: true }).html,
      /<a href="https:\/\/example\.com\/escaped-bracket">a\]b<\/a>/,
    );

    // Pathological backslash run without closing `]:` must evaluate linearly without hanging
    const backslashStress = `[${'\\'.repeat(2000)}unterminated\n`;
    assert.equal(hasUnsafeIncrementalConstructs(backslashStress), false);
  });

  test('handles non-monotonic edits, truncation, stream reset, mode toggle, and idempotent repeats cleanly', () => {
    const renderSpyCalls = [];
    const session = createStreamingMarkdownRenderer((src, opts) => {
      renderSpyCalls.push(src);
      return renderFull(src, opts);
    });

    const msgA = 'Alpha 0\n\nAlpha 1\n\nAlpha 2\n\nAlpha 3\n';
    const rA1 = session.render(msgA, { embeds: true });
    assertEquivalent(rA1, renderFull(msgA, { cache: false, embeds: true, streaming: true }), 'msgA');
    assert.ok(session.getStats().frozenChunkCount > 0);

    // Identical repeat is O(1) memoized with zero extra parse calls
    const callsBeforeRepeat = renderSpyCalls.length;
    const rA2 = session.render(msgA, { embeds: true });
    assert.strictEqual(rA2, rA1);
    assert.equal(renderSpyCalls.length, callsBeforeRepeat);

    // Non-monotonic replacement (`abc` -> `xyz`) resets cleanly and produces exact output
    const msgB = 'xyz replacement paragraph';
    const rB = session.render(msgB, { embeds: true });
    assertEquivalent(rB, renderFull(msgB, { cache: false, embeds: true, streaming: true }), 'msgB');
    assert.equal(session.getStats().frozenChunkCount, 0);

    // Subsequent monotonic streaming on msgB re-engages incremental freezing
    const msgB2 = `${msgB}\n\nSecond B\n\nThird B\n\nFourth B\n`;
    const rB2 = session.render(msgB2, { embeds: true });
    assertEquivalent(rB2, renderFull(msgB2, { cache: false, embeds: true, streaming: true }), 'msgB2');
    assert.ok(session.getStats().frozenChunkCount >= 1);

    // Truncation resets cleanly
    const rShort = session.render('xyz', { embeds: true });
    assertEquivalent(rShort, renderFull('xyz', { cache: false, embeds: true, streaming: true }), 'truncated');

    // Toggling embeds option resets cleanly
    const withMermaid = 'P0\n\nP1\n\n```mermaid\ngraph TD\n  A-->B\n```\n\nP2\n';
    const rEmbOn = session.render(withMermaid, { embeds: true });
    const rEmbOff = session.render(withMermaid, { embeds: false });
    assertEquivalent(rEmbOn, renderFull(withMermaid, { cache: false, embeds: true, streaming: true }), 'embeds on');
    assertEquivalent(rEmbOff, renderFull(withMermaid, { cache: false, embeds: false, streaming: true }), 'embeds off');

    // Explicit reset clears cached prefix state
    session.reset();
    assert.equal(session.getStats().frozenOffset, 0);
    assert.equal(session.getStats().frozenChunkCount, 0);
  });
});

describe('streamingMarkdown: O(M) parse complexity verification on 200-paragraph stream', () => {
  const renderFull = createMirrorDiagramMarkdown();

  test('frozen prefix blocks are never re-parsed as a 200-paragraph response streams in 64-byte chunks', () => {
    const paragraphs = [];
    for (let i = 0; i < 200; i++) {
      const id = String(i).padStart(3, '0');
      if (i % 25 === 5) {
        paragraphs.push(`\`\`\`ts\nconst block_${id} = ${i};\n\`\`\``);
      } else if (i % 25 === 12) {
        paragraphs.push(`\`\`\`mermaid\ngraph LR\n  N${id} --> M${id}\n\`\`\``);
      } else if (i % 25 === 18) {
        paragraphs.push(`$$\nx_{${id}} = ${i}^2 + 1\n$$`);
      } else {
        paragraphs.push(
          `Paragraph #${id}: streaming incremental markdown cache keeps frozen prefix blocks untouched while $y_{${id}} = ${i}$ evolves.`,
        );
      }
    }
    const doc = `${paragraphs.join('\n\n')}\n`;
    const offsets = chunkOffsetsBySize(doc, 64);

    let totalIncrementalChars = 0;
    let totalNaiveChars = 0;
    let p000ParseCount = 0;
    let p000SeenAfterFreeze = 0;

    const session = createStreamingMarkdownRenderer((src, opts) => {
      totalIncrementalChars += src.length;
      if (src.includes('Paragraph #000:')) {
        p000ParseCount++;
        if (session.getStats().frozenOffset > 0) p000SeenAfterFreeze++;
      }
      return renderFull(src, opts);
    });

    let lastInc = null;
    for (const end of offsets) {
      totalNaiveChars += end;
      lastInc = session.render(doc.slice(0, end), { embeds: true });
    }

    const fullFinal = renderFull(doc, { cache: false, embeds: true, streaming: true });
    assertEquivalent(lastInc, fullFinal, '200-paragraph final');

    // Paragraph #000 must never be re-parsed once frozen into the prefix cache
    assert.equal(p000SeenAfterFreeze, 0, 'Paragraph #000 was re-parsed after being frozen');
    assert.ok(p000ParseCount <= 12, `expected Paragraph #000 parsed only during initial window, got ${p000ParseCount}`);

    // Total characters parsed must be O(M), drastically below O(M^2) naive full-text re-parsing
    const ratio = totalIncrementalChars / totalNaiveChars;
    assert.ok(
      ratio < 0.08,
      `expected incremental parsed bytes < 8% of naive O(M^2) (${totalIncrementalChars} vs ${totalNaiveChars}, ratio=${ratio.toFixed(4)})`,
    );
    assert.ok(
      session.getStats().frozenChunkCount >= 150,
      `expected >= 150 frozen chunks across 200 paragraphs, got ${session.getStats().frozenChunkCount}`,
    );
  });
});

describe('streamingMarkdown: slot/marker rebasing helpers and DOM portal stability', () => {
  test('rebaseChunkHtml and rebaseEmbeds shift markers, math/diagram indices, and per-kind embed slots accurately', () => {
    const html = [
      '<p>Inline <span class="md-math-inline" data-math="m-old" data-index="0"></span></p>',
      '<div class="md-math-block" data-index="1" data-math="m-old"></div>',
      '<div class="md-embed-slot" data-embed="m-old" data-slot="mermaid:0"></div>',
      '<div class="md-embed-slot" data-embed="m-old" data-slot="html-code:0"></div>',
      '<div data-diagram="m-old" data-index="0"></div>',
    ].join('\n');

    const rebased = rebaseChunkHtml(html, 'm-old', 'm-session', 4, 2, { mermaid: 3, 'html-code': 1 });
    assert.equal(rebased.includes('m-old'), false);
    assert.match(rebased, /data-math="m-session" data-index="4"/);
    assert.match(rebased, /data-index="5" data-math="m-session"/);
    assert.match(rebased, /data-embed="m-session" data-slot="mermaid:3"/);
    assert.match(rebased, /data-embed="m-session" data-slot="html-code:1"/);
    assert.match(rebased, /data-diagram="m-session" data-index="2"/);

    const embeds = rebaseEmbeds(
      [
        { slotKey: 'mermaid:0', kind: 'mermaid', source: 'graph TD; A-->B', closed: true },
        { slotKey: 'html-code:0', kind: 'html-code', source: '<div>hi</div>', closed: true, autoPreview: true, lang: 'html' },
        { slotKey: 'mermaid:1', kind: 'mermaid', source: 'graph LR; C-->D', closed: true },
      ],
      { mermaid: 3, 'html-code': 1 },
    );
    assert.deepEqual(
      embeds.map((e) => e.slotKey),
      ['mermaid:3', 'html-code:1', 'mermaid:4'],
    );
  });

  test('scanStreamingMarkdownBlocks tracks fences, math blocks, and CommonMark HTML blocks accurately', () => {
    const scan1 = scanStreamingMarkdownBlocks('Intro\n\n```js\na\n\nb\n');
    assert.deepEqual(scan1.openFence, { char: '`', len: 3 });
    assert.equal(scan1.splitPoints.length, 1);

    const scan2 = scanStreamingMarkdownBlocks('Intro\n\n$$\nx = 1\n\ny = 2\n');
    assert.equal(scan2.inMathBlock, true);
    assert.equal(scan2.splitPoints.length, 1);

    const scan3 = scanStreamingMarkdownBlocks('Intro\n\n<!-- comment\n\nstill comment\n');
    assert.equal(scan3.hasUnsafeConstruct, true);

    const scan4 = scanStreamingMarkdownBlocks('Intro\n\n<!-- inline comment -->\n\nAfter\n');
    assert.equal(scan4.hasUnsafeConstruct, false);
    assert.equal(scan4.splitPoints.length, 2);

    const scan5 = scanStreamingMarkdownBlocks('Intro\n\n- item 1\n\n  continuation\n');
    assert.equal(scan5.inList, true);
    assert.equal(scan5.hasUnsafeConstruct, false);

    const scan6 = scanStreamingMarkdownBlocks('Intro\n\n- item 1\n\nAfter list\n');
    assert.equal(scan6.inList, false);
    assert.equal(scan6.hasUnsafeConstruct, false);
  });

  test('DOM cloneContent rebasing keeps live portal targets attached with zero detaches in reconcileMarkdownBlocks', () => {
    // Minimal DOM implementation mirroring embed-markdown.test.mjs to exercise the browser DocumentFragment path
    class MockNode {
      constructor(nodeType, ownerDocument) {
        this.nodeType = nodeType;
        this.ownerDocument = ownerDocument;
        this.parentNode = null;
        this.childNodes = [];
        this.detachCount = 0;
      }
      get firstChild() {
        return this.childNodes[0] ?? null;
      }
      get lastChild() {
        return this.childNodes[this.childNodes.length - 1] ?? null;
      }
      get nextSibling() {
        if (!this.parentNode) return null;
        const idx = this.parentNode.childNodes.indexOf(this);
        return idx >= 0 ? (this.parentNode.childNodes[idx + 1] ?? null) : null;
      }
      contains(other) {
        let cur = other;
        while (cur) {
          if (cur === this) return true;
          cur = cur.parentNode;
        }
        return false;
      }
      _isConnected() {
        let cur = this;
        while (cur.parentNode) cur = cur.parentNode;
        return cur === this.ownerDocument._root;
      }
      _detach() {
        if (!this.parentNode) return;
        const wasConnected = this._isConnected();
        const idx = this.parentNode.childNodes.indexOf(this);
        if (idx >= 0) this.parentNode.childNodes.splice(idx, 1);
        this.parentNode = null;
        if (wasConnected) {
          const mark = (n) => {
            n.detachCount++;
            for (const c of n.childNodes) mark(c);
          };
          mark(this);
        }
      }
      remove() {
        this._detach();
      }
      insertBefore(node, refNode) {
        if (node.nodeType === 11) {
          for (const c of [...node.childNodes]) this.insertBefore(c, refNode);
          return node;
        }
        node._detach();
        const idx = refNode ? this.childNodes.indexOf(refNode) : -1;
        if (idx >= 0) this.childNodes.splice(idx, 0, node);
        else this.childNodes.push(node);
        node.parentNode = this;
        return node;
      }
      append(...nodes) {
        for (const n of nodes) this.insertBefore(n, null);
      }
      replaceWith(node) {
        const parent = this.parentNode;
        if (!parent) return;
        parent.insertBefore(node, this);
        this._detach();
      }
      replaceChildren(...nodes) {
        for (const c of [...this.childNodes]) c._detach();
        this.append(...nodes);
      }
    }

    class MockText extends MockNode {
      constructor(text, doc) {
        super(3, doc);
        this.nodeValue = text;
        this.textContent = text;
      }
      cloneNode() {
        return new MockText(this.textContent, this.ownerDocument);
      }
    }

    class MockElement extends MockNode {
      constructor(tag, doc, attrs = {}) {
        super(1, doc);
        this.tagName = tag.toUpperCase();
        this._attrs = new Map(Object.entries(attrs));
        this.dataset = {};
        for (const [k, v] of Object.entries(attrs)) {
          if (k.startsWith('data-')) this.dataset[k.slice(5)] = String(v);
        }
        this.classList = {
          contains: (name) => (this._attrs.get('class') ?? '').split(/\s+/).includes(name),
        };
      }
      get attributes() {
        return Array.from(this._attrs.entries(), ([name, value]) => ({ name, value }));
      }
      get outerHTML() {
        const attrs = Array.from(this._attrs.entries(), ([k, v]) => ` ${k}="${v}"`).join('');
        const inner = this.childNodes.map((c) => (c.nodeType === 1 ? c.outerHTML : c.textContent)).join('');
        return `<${this.tagName.toLowerCase()}${attrs}>${inner}</${this.tagName.toLowerCase()}>`;
      }
      getAttribute(k) {
        return this._attrs.get(k) ?? null;
      }
      setAttribute(k, v) {
        this._attrs.set(k, String(v));
        if (k.startsWith('data-')) this.dataset[k.slice(5)] = String(v);
      }
      removeAttribute(k) {
        this._attrs.delete(k);
        if (k.startsWith('data-')) delete this.dataset[k.slice(5)];
      }
      matches(sel) {
        const m = /^\[(data-[a-z-]+)="([^"]+)"\]$/.exec(sel);
        return !!(m && this.getAttribute(m[1]) === m[2]);
      }
      querySelectorAll(sel) {
        const out = [];
        const walk = (n) => {
          for (const c of n.childNodes) {
            if (c.nodeType === 1) {
              if (c.matches(sel)) out.push(c);
              walk(c);
            }
          }
        };
        walk(this);
        return out;
      }
      cloneNode(deep = false) {
        const copy = new MockElement(this.tagName, this.ownerDocument, Object.fromEntries(this._attrs.entries()));
        if (deep) {
          for (const c of this.childNodes) copy.append(c.cloneNode(true));
        }
        return copy;
      }
    }

    class MockFragment extends MockNode {
      constructor(doc) {
        super(11, doc);
      }
      querySelectorAll(sel) {
        return MockElement.prototype.querySelectorAll.call(this, sel);
      }
      cloneNode(deep = false) {
        const copy = new MockFragment(this.ownerDocument);
        if (deep) {
          for (const c of this.childNodes) copy.append(c.cloneNode(true));
        }
        return copy;
      }
    }

    const mockDoc = {
      _root: null,
      createElement: (tag, attrs) => new MockElement(tag, mockDoc, attrs),
      createTextNode: (text) => new MockText(text, mockDoc),
      createDocumentFragment: () => new MockFragment(mockDoc),
    };
    mockDoc._root = mockDoc.createElement('div', { class: 'md' });

    const renderFull = createMirrorDiagramMarkdown();
    const domParser = (src, opts) => {
      const base = renderFull(src, opts);
      return Object.freeze({
        ...base,
        cloneContent() {
          const frag = mockDoc.createDocumentFragment();
          // Materialize top-level placeholders & blocks from `base.html` for DOM fragment testing
          const tokenRe = /<div class="md-embed-slot" data-embed="([^"]+)" data-slot="([^"]+)"><\/div>|<div class="md-math-block" data-math="([^"]+)" data-index="([^"]+)"><\/div>|<p>([\s\S]*?)<\/p>/g;
          let m;
          while ((m = tokenRe.exec(base.html)) !== null) {
            if (m[1]) {
              frag.append(mockDoc.createElement('div', { class: 'md-embed-slot', 'data-embed': m[1], 'data-slot': m[2] }));
            } else if (m[3]) {
              frag.append(mockDoc.createElement('div', { class: 'md-math-block', 'data-math': m[3], 'data-index': m[4] }));
            } else {
              const p = mockDoc.createElement('p');
              p.append(mockDoc.createTextNode(m[5]));
              frag.append(p);
            }
          }
          return frag;
        },
      });
    };

    const prevDocument = globalThis.document;
    globalThis.document = mockDoc;
    try {
      const session = createStreamingMarkdownRenderer(domParser);
      const targets = new Map();
      const iframe0 = mockDoc.createElement('iframe', { src: 'about:blank' });
      const host0 = mockDoc.createElement('div', { class: 'md-embed-portal' });
      host0.append(iframe0);
      targets.set('html-code:0', host0);

      const iframe1 = mockDoc.createElement('iframe', { src: 'about:blank' });
      const host1 = mockDoc.createElement('div', { class: 'md-embed-portal' });
      host1.append(iframe1);
      targets.set('html-code:1', host1);

      const streamSteps = [
        '```html preview\n<div>Card 0</div>\n```\n',
        '```html preview\n<div>Card 0</div>\n```\n\n$$\nx = 1\n$$\n',
        '```html preview\n<div>Card 0</div>\n```\n\n$$\nx = 1\n$$\n\nMiddle para\n',
        '```html preview\n<div>Card 0</div>\n```\n\n$$\nx = 1\n$$\n\nMiddle para\n\n```html preview\n<div>Card 1</div>\n```\n',
        '```html preview\n<div>Card 0</div>\n```\n\n$$\nx = 1\n$$\n\nMiddle para\n\n```html preview\n<div>Card 1</div>\n```\n\n$$\ny = 2\n$$\n\nClosing tail',
      ];

      let prevFps = [];
      for (const stepText of streamSteps) {
        const model = session.render(stepText, { embeds: true });
        const frag = model.cloneContent();
        const nextFps = frag.childNodes.map((n) => {
          if (n.nodeType !== 1) return `T:${n.textContent}`;
          return `E:${n.outerHTML.split(model.marker).join('__M__')}`;
        });
        const activeTargets = new Map();
        for (const e of model.embeds) {
          const h = targets.get(e.slotKey);
          if (h) activeTargets.set(e.slotKey, h);
        }
        reconcileMarkdownBlocks(
          mockDoc._root,
          frag,
          prevFps,
          nextFps,
          prevFps.length > 0,
          {
            placeholderSelector: `[data-embed="${model.marker}"]`,
            getSlotKey: (ph) => ph.dataset.slot,
            targetsBySlot: activeTargets,
          },
        );
        prevFps = nextFps;
      }

      assert.equal(host0.detachCount, 0, 'first HTML preview portal host must never detach when prefix freezes');
      assert.equal(iframe0.detachCount, 0, 'first iframe must never reload across prefix freezes');
      assert.equal(host1.detachCount, 0, 'second HTML preview portal host must never detach');
      assert.equal(iframe1.detachCount, 0, 'second iframe must never reload');
      assert.equal(mockDoc._root.contains(iframe0), true);
      assert.equal(mockDoc._root.contains(iframe1), true);

      // Final cloned fragment must have rebased math indices 0 and 1 under a unified marker
      const finalModel = session.render(streamSteps[streamSteps.length - 1], { embeds: true });
      const finalFrag = finalModel.cloneContent();
      const mathEls = finalFrag.querySelectorAll(`[data-math="${finalModel.marker}"]`);
      assert.deepEqual(
        mathEls.map((el) => el.getAttribute('data-index')),
        ['0', '1'],
      );
      const embedEls = finalFrag.querySelectorAll(`[data-embed="${finalModel.marker}"]`);
      assert.deepEqual(
        embedEls.map((el) => el.getAttribute('data-slot')),
        ['html-code:0', 'html-code:1'],
      );
    } finally {
      if (prevDocument === undefined) delete globalThis.document;
      else globalThis.document = prevDocument;
    }
  });
});

describe('resizeObserverPool, tableEnhance, and ChatMarkdown integration', () => {
  test('observeTableResize shares 1 ResizeObserver across 50 elements, routes callbacks, unobserves, disconnects at 0, and recreates cleanly', () => {
    const instances = [];
    class MockResizeObserver {
      constructor(cb) {
        this.cb = cb;
        this.observed = new Set();
        this.observeCalls = 0;
        this.unobserveCalls = 0;
        this.disconnectCalls = 0;
        instances.push(this);
      }
      observe(el) {
        this.observeCalls++;
        this.observed.add(el);
      }
      unobserve(el) {
        this.unobserveCalls++;
        this.observed.delete(el);
      }
      disconnect() {
        this.disconnectCalls++;
        this.observed.clear();
      }
      trigger(targets) {
        this.cb(targets.map((target) => ({ target })));
      }
    }

    const prevRO = globalThis.ResizeObserver;
    globalThis.ResizeObserver = MockResizeObserver;
    try {
      const elements = Array.from({ length: 50 }, (_, i) => ({ id: `el-${i}` }));
      const counts = new Array(50).fill(0);
      const cleanups = elements.map((el, i) => observeTableResize(el, () => counts[i]++));

      // All 50 elements must share exactly 1 ResizeObserver instance
      assert.equal(instances.length, 1);
      const ro1 = instances[0];
      assert.equal(ro1.observeCalls, 50);
      assert.equal(ro1.observed.size, 50);

      // Callbacks route strictly to matching targets (decoy ignored)
      ro1.trigger([elements[0], elements[17], elements[49], { id: 'decoy' }]);
      assert.equal(counts[0], 1);
      assert.equal(counts[17], 1);
      assert.equal(counts[49], 1);
      assert.equal(counts[1], 0);

      // Idempotent unsubscribe on element 17 calls unobserve once and stops further notifications
      cleanups[17]();
      cleanups[17]();
      assert.equal(ro1.unobserveCalls, 1);
      assert.equal(ro1.observed.has(elements[17]), false);
      assert.equal(ro1.disconnectCalls, 0);
      ro1.trigger([elements[17], elements[1]]);
      assert.equal(counts[17], 1);
      assert.equal(counts[1], 1);

      // Replacing callback on element 0 reuses the existing observation without double-observing,
      // and invoking the stale cleanup must not detach the replacement callback
      let replacedCount = 0;
      const cleanup0Replaced = observeTableResize(elements[0], () => replacedCount++);
      assert.equal(ro1.observeCalls, 50);
      cleanups[0]();
      ro1.trigger([elements[0]]);
      assert.equal(counts[0], 1);
      assert.equal(replacedCount, 1);
      assert.equal(ro1.observed.has(elements[0]), true);

      // Unsubscribing every remaining element disconnects the singleton observer once count reaches 0
      cleanup0Replaced();
      for (let i = 1; i < 50; i++) {
        if (i !== 17) cleanups[i]();
      }
      assert.equal(ro1.observed.size, 0);
      assert.equal(ro1.disconnectCalls, 1);

      // Subscribing again after disconnect lazily creates a fresh singleton observer
      let freshHits = 0;
      const freshEl = { id: 'fresh' };
      const freshCleanup = observeTableResize(freshEl, () => freshHits++);
      assert.equal(instances.length, 2);
      const ro2 = instances[1];
      assert.equal(ro2.observeCalls, 1);
      ro2.trigger([freshEl]);
      assert.equal(freshHits, 1);
      freshCleanup();
      assert.equal(ro2.disconnectCalls, 1);
    } finally {
      if (prevRO === undefined) delete globalThis.ResizeObserver;
      else globalThis.ResizeObserver = prevRO;
    }
  });

  test('observeTableResize degrades to a safe no-op when ResizeObserver is undefined', () => {
    const prevRO = globalThis.ResizeObserver;
    globalThis.ResizeObserver = undefined;
    try {
      const cleanup = observeTableResize({ id: 'ssr-el' }, () => {});
      assert.equal(typeof cleanup, 'function');
      assert.doesNotThrow(() => cleanup());
    } finally {
      if (prevRO === undefined) delete globalThis.ResizeObserver;
      else globalThis.ResizeObserver = prevRO;
    }
  });

  test('tableEnhance re-exports observeTableResize from resizeObserverPool and clears resizeFitTimer in cancelFitTables and fitTables', () => {
    const poolSrc = fs.readFileSync(path.join(APP_SRC, 'resizeObserverPool.ts'), 'utf8');
    assert.match(poolSrc, /new WeakMap<Element,\s*\(\) => void>\(\)/);
    assert.match(poolSrc, /export function observeTableResize\(el: Element,\s*onResize: \(\) => void\): \(\) => void/);
    assert.match(poolSrc, /sharedResizeObserver\s*=\s*new ResizeObserver\(/);
    assert.match(poolSrc, /sharedResizeObserver\?\.unobserve\(el\)/);
    assert.match(poolSrc, /sharedResizeObserver\.disconnect\(\)/);

    const tblSrc = fs.readFileSync(path.join(APP_SRC, 'tableEnhance.ts'), 'utf8');
    assert.match(tblSrc, /import \{ observeTableResize \} from '\.\/resizeObserverPool';/);
    assert.match(tblSrc, /export \{ observeTableResize \};/);
    assert.match(tblSrc, /export function scheduleResizeFitTables\(root: HTMLElement\)/);
    // Both cancelFitTables and fitTables must clear resizeFitTimer when pendingResizeFitRoots empties
    const clearTimerMatches = tblSrc.match(/if \(pendingResizeFitRoots\.size === 0 && resizeFitTimer !== null\)/g) ?? [];
    assert.equal(clearTimerMatches.length, 2, 'cancelFitTables and fitTables should both clear idle resizeFitTimer');
  });

  test('ChatMarkdown wires StreamingMarkdownSession and uses shared observeTableResize with zero per-bubble ResizeObservers', () => {
    const chatMdSrc = fs.readFileSync(path.join(APP_SRC, 'components/ChatMarkdown.tsx'), 'utf8');
    assert.doesNotMatch(chatMdSrc, /\bnew ResizeObserver\s*\(/, 'ChatMarkdown must not allocate per-bubble ResizeObservers');
    assert.match(chatMdSrc, /observeTableResize\(root,/);
    assert.match(chatMdSrc, /scheduleResizeFitTables\(root\)/);
    assert.match(chatMdSrc, /createStreamingMarkdownRenderer\(renderDiagramMarkdown\)/);
    assert.match(chatMdSrc, /streamSessionRef\.current\?\.reset\(\)/);
    assert.match(chatMdSrc, /renderDiagramMarkdown\(text,\s*\{\s*cache:\s*true,\s*embeds:\s*embedsEnabled,\s*streaming:\s*false\s*\}\)/);
  });

  test('all modified and new files satisfy WebKit lookbehind, CSP, and English-only constraints', () => {
    const files = [
      path.join(APP_SRC, 'streamingMarkdown.ts'),
      path.join(APP_SRC, 'resizeObserverPool.ts'),
      path.join(APP_SRC, 'components/ChatMarkdown.tsx'),
      path.join(APP_SRC, 'tableEnhance.ts'),
      path.join(__dirname, 'incremental-stream-markdown.test.mjs'),
    ];
    const lookbehindRe = new RegExp('\\(\\?<[=!]');
    const cspRe = new RegExp('\\b(?:eval|new\\s+Function)\\s*\\(');
    for (const file of files) {
      const text = fs.readFileSync(file, 'utf8');
      assert.doesNotMatch(text, lookbehindRe, `${path.basename(file)} must not use regex lookbehind`);
      assert.doesNotMatch(text, cspRe, `${path.basename(file)} must satisfy CSP`);
      assert.doesNotMatch(text, /[\u4e00-\u9fff]/, `${path.basename(file)} must contain zero Chinese characters`);
    }
  });
});
