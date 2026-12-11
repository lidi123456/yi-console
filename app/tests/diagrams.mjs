// Run via windows-remote pw-run.sh while Vite listens on port 3001.
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
await fs.mkdir('out', { recursive: true });
const browser = await chromium.launch({ channel: 'chrome', headless: true });
const context = await browser.newContext({ acceptDownloads: true, permissions: ['clipboard-read', 'clipboard-write'] });
const page = await context.newPage();
const errors = [];
page.on('pageerror', (e) => errors.push(e.message));
const baseUrl = (process.env.VITE_URL || 'http://127.0.0.1:3001').replace(/\/+$/, '');
await page.goto(`${baseUrl}/tests/diagrams.html`);
await page.waitForFunction(() => window.setMessage);
const source = 'flowchart TD\n A[开始] --> B{成功?}\n B -->|是| C[完成]\n B -->|否| A';
const fence = '```mermaid\n' + source;
const set = (text, streaming = true) => page.evaluate((v) => window.setMessage(v), { text, streaming });
await set(fence);
await page.getByText('Generating diagram…').waitFor();
assert.equal(await page.locator('.mermaid-scroll img').count(), 0);
assert.equal(await page.locator('.mermaid-block pre').count(), 0, 'half-written source stays hidden while streaming');
await page.getByRole('button', { name: 'Show source', exact: true }).click();
assert.equal(await page.locator('.mermaid-block pre').count(), 1, 'the Source tab still shows streaming code');
await page.getByRole('button', { name: 'Show diagram', exact: true }).click();
await set(fence + '\n```\n');
await page.locator('.mermaid-scroll img').waitFor();
await page.waitForFunction(() => document.querySelector('.mermaid-scroll img')?.naturalWidth > 0);
const image = await page.locator('.mermaid-scroll img').getAttribute('src');
assert.ok((await page.locator('.mermaid-toolbar-inline').boundingBox()).height <= 34, 'desktop header should stay compact');
await page.getByRole('button', { name: 'Show source', exact: true }).click();
await set(fence + '\n```\n\nMore streaming text');
assert.equal(await page.getByRole('button', { name: 'Show source', exact: true }).getAttribute('aria-pressed'), 'true');
await page.getByRole('button', { name: 'Show diagram', exact: true }).click();
assert.equal(await page.locator('.mermaid-scroll img').getAttribute('src'), image, 'completed diagram should keep its blob URL');
await page.getByRole('button', { name: 'Copy source', exact: true }).click();
assert.equal(await page.evaluate(async () => (await navigator.clipboard.readText()).replace(/\r\n/g, '\n')), source);
for (const format of ['SVG', 'PNG']) {
  const download = page.waitForEvent('download');
  await page.getByRole('button', { name: 'Export image', exact: true }).click();
  await page.getByRole('button', { name: `Export ${format}`, exact: true }).click();
  const file = await download;
  await file.saveAs(`out/diagram.${format.toLowerCase()}`);
  const bytes = await fs.readFile(`out/diagram.${format.toLowerCase()}`);
  assert.ok(bytes.length > 100);
  if (format === 'PNG') assert.equal(bytes.subarray(1, 4).toString(), 'PNG');
  else assert.match(bytes.toString(), /<svg/);
}
await page.getByRole('button', { name: 'View fullscreen', exact: true }).click();
await page.getByRole('dialog').waitFor();
await page.getByRole('button', { name: 'Zoom in', exact: true }).click();
await page.mouse.move(500, 400);
await page.mouse.down();
await page.mouse.move(580, 440);
await page.mouse.up();
await page.screenshot({ path: 'out/fullscreen.png' });
await page.keyboard.press('Escape');
assert.equal(await page.getByRole('dialog').count(), 0);
await page.evaluate(() => window.setTheme('dark'));
await page.waitForFunction(
  (old) =>
    document.querySelector('.mermaid-scroll img')?.getAttribute('src') !== old &&
    document.querySelector('.mermaid-scroll img')?.naturalWidth > 0,
  image,
);
await page.screenshot({ path: 'out/dark.png' });
await page.setViewportSize({ width: 390, height: 844 });
await page.screenshot({ path: 'out/mobile.png' });
assert.ok((await page.locator('.mermaid-toolbar-inline').boundingBox()).height <= 42, 'mobile header should stay on one line');
await page.getByRole('button', { name: 'Export image', exact: true }).click();
await page.getByRole('button', { name: 'Export SVG', exact: true }).waitFor();
assert.equal(await page.evaluate(() => window.__yiConsoleBack()), true);
assert.equal(await page.locator('.ctx-menu').count(), 0);
assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= 390));
await set('```mermaid\nflowchart TD\nA -->\n```', false);
await page.getByText('Could not render the diagram. Check the source syntax.').waitFor();
await set('```mermaid\nflowchart TD\nA --> B\nclick A "https://example.com"\n```', false);
await page.waitForFunction(() => document.querySelector('.mermaid-scroll img')?.naturalWidth > 0);
await set('```mermaid\nflowchart LR\n' + Array.from({ length: 301 }, (_, i) => `n${i} --> n${i + 1}`).join('\n') + '\n```', false);
await page.getByText(/exceeds the size limit/).waitFor();
await set(fence, false);
await page.getByText('The diagram code fence is unclosed. Source preserved.').waitFor();
await set(
  '> ```mermaid\n> flowchart LR\n> A --> B\n> ```\n\n- item\n\n  ~~~mermaid\n  sequenceDiagram\n  Alice->>Bob: Hello\n  ~~~',
  false,
);
await page.waitForFunction(() => [...document.querySelectorAll('.mermaid-scroll img')].filter((i) => i.naturalWidth > 0).length === 2);
assert.equal(await page.locator('blockquote .mermaid-block').count(), 1);
await page.evaluate(async () => {
  const cases = [
    'flowchart LR\n A-->B',
    'sequenceDiagram\n A->>B: Hello',
    'stateDiagram-v2\n [*] --> Active',
    'classDiagram\n Animal <|-- Duck',
    'erDiagram\n CUSTOMER ||--o{ ORDER : places',
    'gantt\n title Work\n section Phase\n Task :a, 2026-01-01, 1d',
    'pie\n "A" : 1',
    'mindmap\n root((Root))\n  Child',
    'timeline\n 2026 : Start',
    'gitGraph\n commit',
    'flowchart TB\r\n subgraph L1["用户层"]\r\n  U1["Web"]\r\n end\r\n U1 -. 调用 .-> S1\r\n classDef user fill:#E8F1FF,stroke:#4A78C2,color:#1F3B6D\r\n class U1 user\r\n style S1 fill:#FFF4E5,stroke-width:2px,stroke-dasharray: 5 5\r\n linkStyle 0 stroke:#888',
    'stateDiagram-v2\n [*] --> A\n classDef hot fill:#f00,font-weight:bold\n class A hot',
  ];
  for (const source of cases) {
    const d = await window.renderDiagram(source, false, 'system-ui', 14);
    const doc = new DOMParser().parseFromString(d.svg, 'image/svg+xml');
    if (!doc.querySelector('text, tspan')) throw new Error('Missing text labels: ' + source);
    const blob = await window.diagramPng(d);
    if (!blob.size) throw new Error('Empty PNG: ' + source);
  }
  // Nothing is filtered by syntax any more (strict mode + CSP + sanitized <img>): these all render, with no active content
  for (const source of [
    '---\nconfig:\n  securityLevel: loose\n  htmlLabels: true\n---\nflowchart LR\nA["<b>bold</b><br/>next"]-->B',
    'flowchart LR\n%%{init: {"securityLevel": "loose", "flowchart": {"htmlLabels": true}}}%%\nA["<img src=x onerror=alert(1)>"]-->B',
    'flowchart LR\nA-->B\nclick A "javascript:alert(1)"\nclick B href "https://example.com"',
    'flowchart LR\nA-->B\nclassDef x fill:#f00,background-image:none\nstyle A fill:red,stroke-width:4px\nlinkStyle 0 stroke:red !important\nclass B x',
    'stateDiagram-v2\n classDef xss fill:red</style></svg><script>window.__pwn=1</script><svg><style>a:b\n [*] --> A:::xss',
    'flowchart TB\n A["first<br/>second<br>third"] --> B["x<BR />y"]',
    'architecture-beta\n service db(database)[DB]\n service api(server)[API]\n db:L -- R:api',
    'sankey-beta\nA,B,10\nB,C,5',
  ]) {
    const d = await window.renderDiagram(source, false, 'system-ui', 14);
    if (/<script|<foreignObject|\son[a-z]+=|href=|javascript:/i.test(d.svg)) throw new Error('Active content in SVG: ' + source);
    if (window.__pwn) throw new Error('Injected script ran: ' + source);
  }
  for (const big of ['flowchart LR\n' + 'x'.repeat(30001)]) {
    let rejected = false;
    try {
      window.validateDiagram(big);
    } catch {
      rejected = true;
    }
    if (!rejected) throw new Error('Oversized source accepted');
  }
});
// Raw HTML in replies is disabled and rendered as literal text (nothing renders widgets, swallows text, or loads resources),
// while Markdown images stay click-to-load placeholders and `<br>` still breaks lines inside GFM table cells.
await set(
  [
    'Replace native <audio controls>, avoiding locale-bound controls; second item stays visible.',
    '',
    'A <b>bold</b> <kbd>Ctrl</kbd> <img src="https://example.com/raw.png" alt="raw" srcset="https://example.com/s.png 2x"> ![md](https://example.com/md.png)',
    '',
    '<div style="background:url(https://example.com/bg.png)">bg</div>',
    '',
    '<style>body{display:none}</style>',
    '',
    '<video poster="https://example.com/p.png" src="https://example.com/v.mp4"></video>',
    '',
    '<details><summary>more</summary>x<br>y</details>',
    '',
    '<button>rawBtn</button> <svg><image href="https://example.com/i.png"/></svg>',
    '',
    '| Col |',
    '| --- |',
    '| line1<br>line2 |',
  ].join('\n'),
  false,
);
await page.locator('.md-rimg[data-kind="web"]').waitFor();
const raw = await page.evaluate(() => {
  const r = document.getElementById('root');
  const text = r.textContent ?? '';
  return {
    widgets: [...r.querySelectorAll('audio, video, button, details, kbd, b, svg, style, form, input, select, textarea')]
      .filter((e) => !e.closest('.table-actions, .md-rimg'))
      .map((e) => e.tagName.toLowerCase()),
    loaders: [...r.querySelectorAll('[src], [srcset], [poster], [href]:not(a), style, [style*="url"]')].map((e) => e.outerHTML),
    img: r.querySelectorAll('img').length,
    rimg: r.querySelectorAll('.md-rimg[data-kind="web"]').length,
    tableBr: r.querySelectorAll('td br').length,
    proseBr: [...r.querySelectorAll('p br')].length,
    hasAudioLiteral: text.includes('<audio controls>, avoiding locale-bound controls; second item stays visible.'),
    hasRawImgLiteral: text.includes('<img src="https://example.com/raw.png"'),
  };
});
assert.deepEqual(raw.widgets, [], 'no raw HTML widgets or formatting tags render');
assert.deepEqual(raw.loaders, [], 'nothing in raw HTML loads by itself');
assert.equal(raw.img, 0);
assert.equal(raw.rimg, 1, 'Markdown image stays a click-to-load placeholder');
assert.equal(raw.tableBr, 1, '<br> breaks lines inside GFM table cells');
assert.equal(raw.proseBr, 0, '<br> in prose stays literal text');
assert.ok(raw.hasAudioLiteral, 'unclosed <audio controls> stays literal without swallowing trailing text');
assert.ok(raw.hasRawImgLiteral, 'raw <img> tag stays literal text');
assert.equal(await page.evaluate(() => getComputedStyle(document.body).display), 'block');
// Real DOMPurify sanitization through ChatMarkdown / renderDiagramMarkdown must preserve Windows drive paths
// (`D:/...`) and colon-containing metadata in allowlisted `data-*` hydration attributes when `ALLOW_DATA_ATTR: false`,
// while continuing to block `javascript:` links and non-allowlisted `data-*` attributes.
await set(
  [
    'Open [nuxt.config.ts#L243](file:///D:/git/tcl/meeting-summary/nuxt.config.ts#L243) and [a.ts](D:/repo/a.ts:12).',
    '',
    'Inline path `D:/repo/src/app.ts:42` and image ![win shot](D:/img/a.png "title: detail").',
    '',
    'Bad link [xss](javascript:alert(1)) and raw <a data-evil="1" href="javascript:alert(2)">raw</a>.',
  ].join('\n'),
  false,
);
await page.locator('a.md-file[data-path="D:/git/tcl/meeting-summary/nuxt.config.ts"]').waitFor();
const winSanitize = await page.evaluate(() => {
  const r = document.getElementById('root');
  const links = [...r.querySelectorAll('a.md-file')].map((a) => ({
    path: a.getAttribute('data-path'),
    line: a.getAttribute('data-line'),
    stroke: a.querySelector('.md-file-icon svg')?.getAttribute('stroke') ?? '',
  }));
  const cand = r.querySelector('code.md-pathcand');
  const img = r.querySelector('.md-rimg[data-kind="file"]');
  return {
    links,
    candPath: cand?.getAttribute('data-path') ?? null,
    candLine: cand?.getAttribute('data-line') ?? null,
    imgSrc: img?.getAttribute('data-src') ?? null,
    imgTitle: img?.getAttribute('data-title') ?? null,
    jsHrefCount: r.querySelectorAll('a[href^="javascript:"], a[href*="javascript:"]').length,
    evilAttrCount: r.querySelectorAll('[data-evil]').length,
  };
});
assert.deepEqual(winSanitize.links, [
  { path: 'D:/git/tcl/meeting-summary/nuxt.config.ts', line: '243', stroke: '#3178c6' },
  { path: 'D:/repo/a.ts', line: '12', stroke: '#3178c6' },
]);
assert.equal(winSanitize.candPath, 'D:/repo/src/app.ts');
assert.equal(winSanitize.candLine, '42');
assert.equal(winSanitize.imgSrc, 'D:/img/a.png');
assert.equal(winSanitize.imgTitle, 'title: detail');
assert.equal(winSanitize.jsHrefCount, 0, 'javascript: links must stay blocked');
assert.equal(winSanitize.evilAttrCount, 0, 'non-allowlisted data-* attributes must stay blocked');
assert.deepEqual(errors, []);
console.log(
  'PASS: streaming, stable portals, source/copy, SVG/PNG downloads, fullscreen zoom/pan/Escape, theme, mobile, errors, nested fences, 10 diagram types, unfiltered syntax without active content, size limits, raw HTML disabled, and Windows drive data-* preservation.',
);
await browser.close();
