import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Lexer, Marked } from 'marked';
import {
  CHAT_ALLOWED_ATTR,
  CHAT_ALLOWED_TAGS,
  CHAT_URI_SAFE_DATA_ATTR,
  createNoRawHtmlExtension,
  createNoteReadExtensions,
} from '../src/chatMarkdownHtml.ts';
import { createMathMarkdownExtensions } from '../src/mathMarkdown.ts';

function parseChat(src, { noteMode = false } = {}) {
  const maths = [];
  const marker = 'test-math';
  const exts = [createNoRawHtmlExtension(), createMathMarkdownExtensions(marker, maths)];
  if (noteMode) exts.push(createNoteReadExtensions());
  const parser = new Marked({ gfm: true, breaks: true }, ...exts);
  return { html: parser.parse(src, { async: false }), maths };
}

describe('chatMarkdownHtml: disabling raw HTML while preserving Markdown', () => {
  test('renders unclosed <audio controls> in review prose literally without swallowing trailing text', () => {
    const md =
      '本次变更主要完成两项国际化改进：新增自定义声纹回放组件 VoiceprintAudioPlayer 替换原生 <audio controls>，避免控制条菜单跟随系统语言；以及为预置会议室增加中英双语映射与匹配。';
    const { html } = parseChat(md);
    assert.doesNotMatch(html, /<audio\b/i);
    assert.match(html, /&lt;audio controls&gt;，避免控制条菜单跟随系统语言；以及为预置会议室增加中英双语映射与匹配。/);
  });

  test('escapes media, form, interactive, layout, comment, custom component, and generic tags', () => {
    const md = [
      'Media: <audio controls></audio> <video controls src="x.mp4"></video> <canvas></canvas> <svg><rect/></svg>',
      'Forms: <button>Save</button> <input type="text"> <select><option>A</option></select> <textarea>hi</textarea> <form></form>',
      'Formatting & comments: <b>bold</b> <details><summary>s</summary>x</details> <kbd>Ctrl</kbd> <img src="https://example.com/a.png"> <div style="background:url(https://example.com/bg.png)">bg</div> <!-- hidden -->',
      'Code mentions: <VoiceprintAudioPlayer> <router-view> Vec<String> Result<T, E>',
    ].join('\n\n');
    const { html } = parseChat(md);
    assert.doesNotMatch(
      html,
      /<(?:audio|video|canvas|svg|button|input|select|option|textarea|form|b|details|summary|kbd|img|div|a|voiceprintaudioplayer|router-view)\b/i,
    );
    assert.doesNotMatch(html, /<!--/);
    assert.match(html, /&lt;audio controls&gt;&lt;\/audio&gt;/);
    assert.match(html, /&lt;button&gt;Save&lt;\/button&gt;/);
    assert.match(html, /&lt;input type=&quot;text&quot;&gt;/);
    assert.match(html, /&lt;details&gt;&lt;summary&gt;s&lt;\/summary&gt;x&lt;\/details&gt;/);
    assert.match(html, /&lt;img src=&quot;https:\/\/example\.com\/a\.png&quot;&gt;/);
    assert.match(html, /&lt;div style=&quot;background:url\(https:\/\/example\.com\/bg\.png\)&quot;&gt;bg&lt;\/div&gt;/);
    assert.match(html, /&lt;!-- hidden --&gt;/);
    assert.match(html, /&lt;VoiceprintAudioPlayer&gt; &lt;router-view&gt; Vec&lt;String&gt;/);
  });

  test('does not let start-of-line block HTML tags swallow subsequent Markdown or split paragraphs', () => {
    const md1 = '<audio controls>\n后面还有 **加粗** 和 `code`';
    const r1 = parseChat(md1);
    assert.equal(r1.html, '<p>&lt;audio controls&gt;<br>后面还有 <strong>加粗</strong> 和 <code>code</code></p>\n');

    const md2 = '<style>\n- **问题 1**\n- **问题 2**';
    const r2 = parseChat(md2);
    assert.equal(r2.html, '<p>&lt;style&gt;</p>\n<ul>\n<li><strong>问题 1</strong></li>\n<li><strong>问题 2</strong></li>\n</ul>\n');

    const md3 = '第一行\n<div>\n第三行\n</div>';
    const r3 = parseChat(md3);
    assert.equal(r3.html, '<p>第一行<br>&lt;div&gt;<br>第三行<br>&lt;/div&gt;</p>\n');
  });

  test('keeps GFM tables intact when rows start with raw HTML tags without mutating global marked rules', () => {
    const beforeParagraph = Lexer.rules.block.gfm.paragraph;
    const beforeTable = Lexer.rules.block.gfm.table;

    const md = ['Tag | Desc', '--- | ---', '<div> | container', '<audio controls> | player'].join('\n');
    const { html } = parseChat(md);
    assert.match(html, /<td>&lt;div&gt;<\/td>\s*<td>container<\/td>/);
    assert.match(html, /<td>&lt;audio controls&gt;<\/td>\s*<td>player<\/td>/);

    // Global rules must remain untouched so FilePreview's independent Marked instance still supports README HTML.
    assert.equal(Lexer.rules.block.gfm.paragraph, beforeParagraph);
    assert.equal(Lexer.rules.block.gfm.table, beforeTable);
    const previewParser = new Marked({ gfm: true, breaks: true });
    assert.match(previewParser.parse('<details><summary>more</summary>ok</details>', { async: false }), /<details><summary>more<\/summary>/);
  });

  test('allows <br> and <br/> strictly inside GFM table cells while escaping <br> everywhere else', () => {
    const md = [
      '正文里的 <br> 和 <BR /> 不应换行。',
      '',
      '- 列表里的 <br> 也不应换行',
      '',
      '> 引用里的 <br/> 也不应换行',
      '',
      '| 标题<br>二行 | 代码与转义 |',
      '| --- | --- |',
      '| 第一行<br>第二行<br/>**加粗<br>换行** | `<br>` 与 \\<br> 与 &lt;br&gt; 与 <audio controls> |',
      '| **“中文<br>粗体”** | $a < b$ |',
    ].join('\n');

    const { html, maths } = parseChat(md);
    assert.match(html, /<p>正文里的 &lt;br&gt; 和 &lt;BR \/&gt; 不应换行。<\/p>/);
    assert.match(html, /<li>列表里的 &lt;br&gt; 也不应换行<\/li>/);
    assert.match(html, /<blockquote>\s*<p>引用里的 &lt;br\/&gt; 也不应换行<\/p>\s*<\/blockquote>/);
    assert.match(html, /<th>标题<br>二行<\/th>/);
    assert.match(html, /<td>第一行<br>第二行<br><strong>加粗<br>换行<\/strong><\/td>/);
    assert.match(html, /<td><code>&lt;br&gt;<\/code> 与 &lt;br&gt; 与 &lt;br&gt; 与 &lt;audio controls&gt;<\/td>/);
    assert.match(html, /<td><strong>“中文<br>粗体”<\/strong><\/td>/);
    assert.equal(maths.length, 1);
    assert.equal(maths[0].tex, 'a < b');
  });

  test('preserves autolinks, task lists, code spans, and fenced code blocks', () => {
    const md = [
      'Visit <https://example.com> or <dev@example.com>.',
      '',
      '- [x] Checked <button>btn</button>',
      '',
      '- [ ] Unchecked item',
      '',
      'Inline `<audio controls>` and fenced:',
      '',
      '```html',
      '<audio controls></audio>',
      '```',
    ].join('\n');

    const { html } = parseChat(md);
    assert.match(html, /<a href="https:\/\/example\.com">https:\/\/example\.com<\/a>/);
    assert.match(html, /<a href="mailto:dev@example\.com">dev@example\.com<\/a>/);
    assert.match(html, /<input checked="" disabled="" type="checkbox">/);
    assert.match(html, /&lt;button&gt;btn&lt;\/button&gt;/);
    assert.match(html, /<code>&lt;audio controls&gt;<\/code>/);
    assert.match(html, /<pre><code class="language-html">&lt;audio controls&gt;&lt;\/audio&gt;\n<\/code><\/pre>/);
  });

  test('supports Notes read-mode ==highlight== and [[wikilink]] extensions without enabling raw HTML', () => {
    const md = [
      '重点 ==需要关注==，不是 a === b，也不是 `==code==` 或 $a == b$。',
      '',
      '嵌套语法：==**加粗**==、==`inlineCode`==、==[链接](https://example.com)==、==$x^2$==、==[[Design Doc|设计文档]]==。',
      '',
      '等号与代码：==x = 1==、==key=value==、==https://example.com?a=1==、==`a == b`==、==$a == b$==、==a === b==、==a \\== b==。',
      '',
      '金额与美元符号：==$5== and ==$10==、==$10==/$20、==foo$bar== and ==baz$qux==。',
      '',
      '| 表格高亮 | 正文对比 |',
      '| --- | --- |',
      '| ==第一行<br>第二行== | ==`a == b`== |',
      '',
      '正文高亮内 <br> 不换行：==甲<br>乙==。',
      '',
      '链接 [[Design Doc]]、[[Design Doc|设计文档]]、[[Spec#Intro|简介]]，跳过 ![[diagram.png]] 与 `[[code]]`。',
      '',
      '安全测试：==<audio controls>== 与 [[<script>alert(1)</script>]] 以及正文 <audio controls>。',
    ].join('\n');

    const { html, maths } = parseChat(md, { noteMode: true });
    assert.match(html, /<mark class="nw-hl">需要关注<\/mark>/);
    assert.match(html, /不是 a === b/);
    assert.match(html, /<code>==code==<\/code>/);

    // Nested inline Markdown inside ==highlight==
    assert.match(html, /<mark class="nw-hl"><strong>加粗<\/strong><\/mark>/);
    assert.match(html, /<mark class="nw-hl"><code>inlineCode<\/code><\/mark>/);
    assert.match(html, /<mark class="nw-hl"><a href="https:\/\/example\.com">链接<\/a><\/mark>/);
    assert.match(html, /<mark class="nw-hl"><span class="md-math-inline"[^>]+><\/span><\/mark>/);
    assert.match(html, /<mark class="nw-hl"><a class="note-read-wikilink" data-wikilink="Design Doc">设计文档<\/a><\/mark>/);

    // Single `=`, `===`, escaped `\==`, and `==` inside code/math spans
    assert.match(html, /<mark class="nw-hl">x = 1<\/mark>/);
    assert.match(html, /<mark class="nw-hl">key=value<\/mark>/);
    assert.match(html, /<mark class="nw-hl"><a href="https:\/\/example\.com\?a=1">https:\/\/example\.com\?a=1<\/a><\/mark>/);
    assert.match(html, /<mark class="nw-hl"><code>a == b<\/code><\/mark>/);
    assert.match(html, /<mark class="nw-hl">a === b<\/mark>/);
    assert.match(html, /<mark class="nw-hl">a == b<\/mark>/);

    // Currencies and `$` identifiers must not be mistaken for inline math across highlight boundaries
    assert.match(html, /<mark class="nw-hl">\$5<\/mark> and <mark class="nw-hl">\$10<\/mark>/);
    assert.match(html, /<mark class="nw-hl">\$10<\/mark>\/\$20/);
    assert.match(html, /<mark class="nw-hl">foo\$bar<\/mark> and <mark class="nw-hl">baz\$qux<\/mark>/);

    // Table-cell `<br>` works inside highlighted cells while prose `<br>` stays escaped
    assert.match(html, /<td><mark class="nw-hl">第一行<br>第二行<\/mark><\/td>/);
    assert.match(html, /<mark class="nw-hl">甲&lt;br&gt;乙<\/mark>/);

    assert.deepEqual(
      maths.map((m) => m.tex),
      ['a == b', 'x^2', 'a == b'],
    );
    assert.match(html, /<a class="note-read-wikilink" data-wikilink="Design Doc">Design Doc<\/a>/);
    assert.match(html, /<a class="note-read-wikilink" data-wikilink="Design Doc">设计文档<\/a>/);
    assert.match(html, /<a class="note-read-wikilink" data-wikilink="Spec">简介<\/a>/);
    assert.match(html, /<span class="md-rimg" data-kind="file" data-src="diagram\.png" data-alt="diagram\.png"><\/span>/);
    assert.match(html, /<code>\[\[code\]\]<\/code>/);
    assert.match(html, /<mark class="nw-hl">&lt;audio controls&gt;<\/mark>/);
    assert.match(html, /<a class="note-read-wikilink" data-wikilink="&lt;script&gt;alert\(1\)&lt;\/script&gt;">&lt;script&gt;alert\(1\)&lt;\/script&gt;<\/a>/);
    assert.doesNotMatch(html, /<(?:audio|script)\b/i);
  });

  test('exports strict DOMPurify allowlists free of media, form, style, and script tags', () => {
    const tags = new Set(CHAT_ALLOWED_TAGS);
    for (const forbidden of [
      'audio',
      'video',
      'source',
      'button',
      'form',
      'select',
      'option',
      'textarea',
      'canvas',
      'svg',
      'style',
      'script',
      'iframe',
      'dialog',
      'meter',
      'progress',
      'details',
    ]) {
      assert.equal(tags.has(forbidden), false, `tag <${forbidden}> must not be allowed`);
    }
    const attrs = new Set(CHAT_ALLOWED_ATTR);
    for (const forbiddenAttr of ['style', 'srcset', 'poster', 'background', 'ping', 'onclick', 'onerror']) {
      assert.equal(attrs.has(forbiddenAttr), false, `attribute ${forbiddenAttr} must not be allowed`);
    }
    const uriSafeData = new Set(CHAT_URI_SAFE_DATA_ATTR);
    for (const a of CHAT_ALLOWED_ATTR) {
      if (a.startsWith('data-')) {
        assert.equal(uriSafeData.has(a), true, `${a} must be listed in CHAT_URI_SAFE_DATA_ATTR so Windows drive paths survive ALLOW_DATA_ATTR: false`);
      }
    }
    assert.equal(uriSafeData.has('href'), false);
    assert.equal(uriSafeData.has('src'), false);
    const utilSrc = fs.readFileSync(
      path.join(path.dirname(fileURLToPath(import.meta.url)), '../src/util.ts'),
      'utf8',
    );
    assert.match(utilSrc, /ADD_URI_SAFE_ATTR:\s*\[\.\.\.CHAT_URI_SAFE_DATA_ATTR\]/);
  });
});
