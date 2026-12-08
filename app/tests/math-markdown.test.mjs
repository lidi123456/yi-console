import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { Marked } from 'marked';
import katex from 'katex';
import { createMathMarkdownExtensions, isClosedMathFence } from '../src/mathMarkdown.ts';

function parseWithMath(src) {
  const maths = [];
  const marker = 'test-math';
  const parser = new Marked(
    {
      gfm: true,
      breaks: true,
      renderer: {
        code(token) {
          const lang = token.lang?.trim().split(/\s+/)[0].toLowerCase() ?? '';
          if (lang === 'math' && isClosedMathFence(token.raw)) {
            const tex = token.text.trim();
            if (!tex) return false;
            const index = maths.push({ tex, display: true, raw: token.raw.trimEnd() }) - 1;
            return `<div class="md-math-block" data-math="${marker}" data-index="${index}"></div>\n`;
          }
          return false;
        },
      },
    },
    createMathMarkdownExtensions(marker, maths),
  );
  const html = parser.parse(src, { async: false });
  return { html, maths, marker };
}

describe('mathMarkdown and CJK bold punctuation extensions', () => {
  test('parses inline and display math syntax variants accurately', () => {
    const md = [
      '比如 $12 = 2 \\times 2 \\times 3$，以及单数字 $0$ 到 $1$。',
      '',
      '还有**黎曼 $\\zeta$ 函数**和 $-2, -4, -6 \\dots$。',
      '',
      '- 高斯：约为 $\\frac{N}{\\ln N}$。',
      '- 欧拉：把所有自然数的倒数次方加起来：',
      '  $$\\zeta(s) = 1 + \\frac{1}{2^s} + \\frac{1}{3^s} + \\frac{1}{4^s} + \\dots$$',
      '  欧拉惊奇地发现它等于质数乘积。',
      '',
      '> 引用块公式：',
      '> $$',
      '> \\sum_{n=1}^{\\infty} \\frac{1}{n^s}',
      '> $$',
      '',
      '$$',
      '\\int_{-\\infty}^{\\infty} e^{-x^2} dx = \\sqrt{\\pi}',
      '$$',
      '',
      '```math',
      'a^2 + b^2 = c^2',
      '```',
    ].join('\n');

    const { html, maths } = parseWithMath(md);
    assert.deepEqual(
      maths.map((m) => [m.display, m.tex]),
      [
        [false, '12 = 2 \\times 2 \\times 3'],
        [false, '0'],
        [false, '1'],
        [false, '\\zeta'],
        [false, '-2, -4, -6 \\dots'],
        [false, '\\frac{N}{\\ln N}'],
        [true, '\\zeta(s) = 1 + \\frac{1}{2^s} + \\frac{1}{3^s} + \\frac{1}{4^s} + \\dots'],
        [true, '\\sum_{n=1}^{\\infty} \\frac{1}{n^s}'],
        [true, '\\int_{-\\infty}^{\\infty} e^{-x^2} dx = \\sqrt{\\pi}'],
        [true, 'a^2 + b^2 = c^2'],
      ],
    );
    assert.match(html, /<strong>黎曼 <span class="md-math-inline"[^>]+><\/span> 函数<\/strong>/);
    // Inline display $$...$$ inside a tight list item should not produce stray <br> tags right around it
    assert.doesNotMatch(html, /加起来：<br>\s*<span class="md-math-block"/);
    assert.doesNotMatch(html, /<span class="md-math-block"[^>]+><\/span>\s*<br>\s*欧拉惊奇地发现/);
    assert.match(html, /<blockquote>[\s\S]*<div class="md-math-block"/);
  });

  test('leaves CommonMark escaped brackets and parens as literal text', () => {
    const md = [
      '4. **\\[LOW\\] ri-3：重连 `refreshSessions` 同步清理过期非活跃占位**',
      '   - `store.ts`：清理过期占位',
      '',
      '5. \\[LOW\\] **ri-4：RTT 中点时钟校准，防止慢速 bulk 历史拉取污染偏移**',
      '   - `sessionStream.ts`：校准偏移',
      '',
      '索引 arr\\[i\\]，说明 \\(optional\\) 与 \\(E = mc^2\\)，中文**\\[LOW\\]**标签。',
      '',
      '\\[',
      '\\int_{-\\infty}^{\\infty} e^{-x^2} dx = \\sqrt{\\pi}',
      '\\]',
    ].join('\n');

    const { html, maths } = parseWithMath(md);
    assert.equal(maths.length, 0);
    assert.doesNotMatch(html, /md-math-block|md-math-inline/);
    assert.match(html, /<strong>\[LOW\] ri-3：重连 <code>refreshSessions<\/code> 同步清理过期非活跃占位<\/strong>/);
    assert.match(html, /\[LOW\] <strong>ri-4：RTT 中点时钟校准，防止慢速 bulk 历史拉取污染偏移<\/strong>/);
    assert.match(html, /索引 arr\[i\]，说明 \(optional\) 与 \(E = mc\^2\)，中文<strong>\[LOW\]<\/strong>标签。/);
  });

  test('keeps unclosed math fences and latex/tex code fences as code blocks', () => {
    const unclosed = '```math\na^2 + b^2 = c^2';
    const r1 = parseWithMath(unclosed);
    assert.equal(r1.maths.length, 0);
    assert.match(r1.html, /<pre><code class="language-math">/);

    const latexCode = '```latex\n\\frac{1}{2}\n```\n\n```tex\n$x$\n```';
    const r2 = parseWithMath(latexCode);
    assert.equal(r2.maths.length, 0);
    assert.match(r2.html, /language-latex/);
    assert.match(r2.html, /language-tex/);
  });

  test('prevents false positives on currencies, env vars, escapes, and code spans', () => {
    const md = [
      'Costs $5 or $10 - $20 or $0.05 / $0.10 or 100$.',
      '',
      '价格 $5 到 $10，公式 $x = 1$；或者 ($5+$10)和$y=2$。',
      '',
      'Env $HOME/$USER and foo$bar$ and \\$100 and \\$a$ and `$z$` and $5 with `$`.',
      '',
      'Escaped backslash before math: \\\\$w$.',
      '',
      'Price inside math: $\\text{cost} = \\$5$.',
      '',
      'Compact CJK: 售价$10，占比$\\alpha$；价格$5（约$\\frac{1}{2}$折）；价格$5，范围$-2, -4$；($5+$\\frac{1}{2}$)；$N$(整数)。',
      '',
      '```bash',
      'echo $HOME $1 $PATH',
      '```',
    ].join('\n');

    const { html, maths } = parseWithMath(md);
    assert.deepEqual(
      maths.map((m) => m.tex),
      ['x = 1', 'y=2', 'w', '\\text{cost} = \\$5', '\\alpha', '\\frac{1}{2}', '-2, -4', '\\frac{1}{2}', 'N'],
    );
    assert.match(html, /<code>\$z\$<\/code>/);
    assert.match(html, /Costs \$5 or \$10 - \$20/);
  });

  test('masks math operators from breaking outer markdown emphasis', () => {
    const md = '**乘积 $a * b$ 与下标 $x_1 + y_1$**，以及 *$p_1 * p_2$*。';
    const { html, maths } = parseWithMath(md);
    assert.equal(maths.length, 3);
    assert.match(html, /<strong>乘积 <span class="md-math-inline"[^>]+><\/span> 与下标 <span class="md-math-inline"[^>]+><\/span><\/strong>/);
    assert.match(html, /<em><span class="md-math-inline"[^>]+><\/span><\/em>/);
  });

  test('handles inline-context $$...$$ followed by same-line prose cleanly', () => {
    const md = '前缀\n$$x$$ + 1 后面';
    const { html, maths } = parseWithMath(md);
    assert.equal(maths.length, 1);
    assert.equal(maths[0].display, true);
    assert.equal(maths[0].tex, 'x');
    assert.match(html, /<span class="md-math-block"[^>]+><\/span> \+ 1 后面/);
  });

  test('fixes CJK bold adjacent to punctuation without breaking normal markdown or code', () => {
    const md = [
      '这些点就叫**"零点"**。',
      '',
      '- 太简单了，叫**"平凡零点"**，不用管它们。',
      '- 狭长地带里，叫**"非平凡零点"**。',
      '- **"非平凡零点"**的解释，还有**“零点”**与**“极点”**。',
      '- 这是**"含 $\\zeta$ 的词"**。',
      '- 代码里保留原样：`叫**"零点"**` 和 unclosed 叫**"零点。',
      '- 解包 **kwargs，**注意**参数顺序。',
      '- 匹配 src/**/*.ts，**注意**不要漏掉。',
      '- 使用 **args（**可选**）。',
      '- 幂运算 2**n，**注意**溢出。',
      '- **提示：**请先检查。',
      '- English **bold** and **"quoted"** keep working.',
    ].join('\n');

    const { html, maths } = parseWithMath(md);
    assert.equal(maths.length, 1);
    assert.match(html, /这些点就叫<strong>&quot;零点&quot;<\/strong>。/);
    assert.match(html, /叫<strong>&quot;平凡零点&quot;<\/strong>，/);
    assert.match(html, /叫<strong>&quot;非平凡零点&quot;<\/strong>。/);
    assert.match(html, /<strong>&quot;非平凡零点&quot;<\/strong>的解释/);
    assert.match(html, /<strong>“零点”<\/strong>与<strong>“极点”<\/strong>。/);
    assert.match(html, /这是<strong>&quot;含 <span class="md-math-inline"[^>]+><\/span> 的词&quot;<\/strong>。/);
    assert.match(html, /<code>叫\*\*&quot;零点&quot;\*\*<\/code>/);
    assert.match(html, /unclosed 叫\*\*&quot;零点。/);
    assert.match(html, /解包 \*\*kwargs，<strong>注意<\/strong>参数顺序/);
    assert.match(html, /匹配 src\/\*\*\/\*\.ts，<strong>注意<\/strong>不要漏掉/);
    assert.match(html, /使用 \*\*args（<strong>可选<\/strong>）/);
    assert.match(html, /幂运算 2\*\*n，<strong>注意<\/strong>溢出/);
    assert.match(html, /<strong>提示：<\/strong>请先检查/);
    assert.match(html, /English <strong>bold<\/strong> and <strong>&quot;quoted&quot;<\/strong>/);
  });

  test('KaTeX trust:false blocks javascript links and throwOnError rejects broken LaTeX', () => {
    const safeHtml = katex.renderToString('\\href{javascript:alert(1)}{click}', {
      trust: false,
      strict: 'ignore',
      throwOnError: true,
    });
    assert.doesNotMatch(safeHtml, /<a\b|\bhref=/i);

    const safeStyle = katex.renderToString('\\htmlStyle{background:url(x)}{y}', {
      trust: false,
      strict: 'ignore',
      throwOnError: true,
    });
    assert.doesNotMatch(safeStyle, /style="[^"]*url\(/i);

    assert.throws(() => {
      katex.renderToString('\\frac{1}{', { throwOnError: true, strict: 'ignore', trust: false });
    });
  });
});
