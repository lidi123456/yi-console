// End-to-end Playwright verification on Windows Chrome (desktop light/dark, table math copy, streaming fallback, MdPreview, security, mobile).
// Spawns an isolated Vite server on 127.0.0.1:4181 and cleans up its process tree on exit.
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fsSync from 'node:fs';
import fs from 'node:fs/promises';
import path from 'node:path';

await fs.mkdir('out', { recursive: true });

const PORT = Number(process.env.PW_PORT || 4181);
const APP_DIR =
  process.env.YI_APP_DIR?.trim() ||
  (import.meta.dirname ? path.resolve(import.meta.dirname, '..') : 'D:\\agent-build\\yi-console\\app');
const BASE = `http://127.0.0.1:${PORT}`;
const TAURI_CSP = JSON.parse(fsSync.readFileSync(path.join(APP_DIR, 'src-tauri', 'tauri.conf.json'), 'utf8')).app.security.csp;

function buildDevCsp(html) {
  const hashes = [];
  for (const m of html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)) {
    if (/\bsrc\s*=/i.test(m[1] ?? '')) continue;
    const body = m[2] ?? '';
    if (!body.trim()) continue;
    hashes.push(`'sha256-${crypto.createHash('sha256').update(body, 'utf8').digest('base64')}'`);
  }
  return Object.entries(TAURI_CSP)
    .map(([k, v]) => {
      if (k === 'script-src') return `${k} ${[v, ...hashes].join(' ')}`;
      if (k === 'connect-src') return `${k} ${v} ws://127.0.0.1:${PORT}`;
      return `${k} ${v}`;
    })
    .join('; ');
}

const vite = spawn('cmd.exe', ['/c', `npx vite --host 127.0.0.1 --port ${PORT} --strictPort`], {
  cwd: APP_DIR,
  stdio: ['ignore', 'pipe', 'pipe'],
});

async function waitServer(url, timeoutMs = 25000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(url);
      if (r.ok) return;
    } catch {
      /* wait */
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`Vite server did not start on ${url}`);
}

try {
  await waitServer(`${BASE}/tests/math.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    const context = await browser.newContext({
      viewport: { width: 1024, height: 960 },
      deviceScaleFactor: 1,
      permissions: ['clipboard-read', 'clipboard-write'],
    });
    const page = await context.newPage();
    const errors = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await page.addInitScript(() => {
      window.__cspViolations = [];
      document.addEventListener('securitypolicyviolation', (e) => {
        window.__cspViolations.push(`${e.violatedDirective}:${e.blockedURI || 'inline'}`);
      });
    });
    await page.route(`${BASE}/tests/math.html`, async (route) => {
      const res = await route.fetch();
      const html = await res.text();
      await route.fulfill({
        response: res,
        body: html,
        headers: { ...res.headers(), 'content-security-policy': buildDevCsp(html) },
      });
    });

    const navRes = await page.goto(`${BASE}/tests/math.html`);
    assert.ok(navRes?.headers()['content-security-policy']?.includes("font-src 'self' data:"));
    await page.waitForFunction(() => window.setMessage);

    const set = (text, streaming = false) => page.evaluate((v) => window.setMessage(v), { text, streaming });

    const RIEMANN_MD = [
      '质数是数学世界的“原子”或“乐高积木”，任何大于 1 的整数都能由质数相乘拼出来（比如 $12 = 2 \\times 2 \\times 3$）。',
      '数学家做梦都想知道：**小于某个数 $N$ 的质数到底有多少个？它们有精确规律吗？**',
      '',
      '**第 2 步：高斯看出了“轮廓”，欧拉搭起了“桥梁”**',
      '',
      '- **高斯（看大趋势）**：小于 $N$ 的质数个数可以用一个平滑的公式估算大概（约为 $\\frac{N}{\\ln N}$）。',
      '- **欧拉（找密码本）**：大数学家欧拉研究了一个式子，把所有自然数的倒数次方加起来：',
      '  $$\\zeta(s) = 1 + \\frac{1}{2^s} + \\frac{1}{3^s} + \\frac{1}{4^s} + \\dots$$',
      '  欧拉惊奇地发现，这个把所有普通数字加起来的式子，竟然完全等于一个把**所有质数乘起来**的式子！',
      '',
      '**第 3 步：黎曼的神来之笔——把公式变成“音乐”**',
      '',
      '1859 年，德国数学家黎曼接手了欧拉的这个式子（后人称之为**黎曼 $\\zeta$ 函数**）。以前的人只往 $s$ 里填普通的数（比如 $s=2, 3$），而黎曼往 $s$ 里填入了**复数**。',
      '',
      '在这张地图上，有些坐标点代进去会让函数算出结果等于 $0$，这些点就叫**"零点"**。',
      '',
      '- 有一批零点特别好找（在横坐标 $-2, -4, -6 \\dots$ 上），太简单了，叫**"平凡零点"**，不用管它们。',
      '- 真正神秘的是另一批零点，它们全都躲在横坐标 $0$ 到 $1$ 之间的狭长地带里，叫**"非平凡零点"**。',
      '',
      '```math',
      '\\pi(x) \\sim \\operatorname{Li}(x) = \\int_2^x \\frac{dt}{\\ln t}',
      '```',
    ].join('\n');

    await set(RIEMANN_MD, false);
    await page.locator('.msg-assistant .katex').first().waitFor();
    await page.waitForFunction(() => document.querySelectorAll('.msg-assistant .katex').length === 14);
    await page.evaluate(async () => {
      await document.fonts.ready;
    });

    const riemannCheck = await page.evaluate(() => {
      const root = document.querySelector('.msg-assistant');
      const clone = root.cloneNode(true);
      for (const el of clone.querySelectorAll('.katex-mathml')) el.remove();
      const visible = clone.textContent ?? '';
      const strongs = Array.from(root.querySelectorAll('strong')).map((s) => s.textContent?.trim() ?? '');
      const katexFonts = Array.from(document.fonts).filter((f) => f.family.startsWith('KaTeX') && f.status === 'loaded');
      const brAroundDisplay = Array.from(root.querySelectorAll('.md-math-block')).some(
        (b) => b.previousElementSibling?.tagName === 'BR' || b.nextElementSibling?.tagName === 'BR',
      );
      return {
        visible,
        katexCount: root.querySelectorAll('.katex').length,
        displayCount: root.querySelectorAll('.md-math-wrap .katex-display').length,
        strongs,
        loadedFontCount: katexFonts.length,
        brAroundDisplay,
      };
    });

    assert.equal(riemannCheck.katexCount, 14);
    assert.equal(riemannCheck.displayCount, 2);
    assert.ok(riemannCheck.loadedFontCount > 0, 'KaTeX woff2 fonts should load');
    assert.equal(riemannCheck.brAroundDisplay, false, 'inline display math should have no stray <br> around it');
    assert.ok(!/\$|\\frac|\\zeta|\*\*/.test(riemannCheck.visible), `raw syntax leaked into visible text: ${riemannCheck.visible}`);
    assert.ok(riemannCheck.strongs.includes('"零点"'));
    assert.ok(riemannCheck.strongs.includes('"平凡零点"'));
    assert.ok(riemannCheck.strongs.includes('"非平凡零点"'));
    assert.ok(riemannCheck.strongs.some((s) => s.startsWith('黎曼') && s.endsWith('函数')));

    await page.screenshot({ path: 'out/math-light.png', fullPage: true });

    // Hover and click copy button on the first display formula (Euler zeta series)
    const firstWrap = page.locator('.msg-assistant .md-math-wrap').first();
    await firstWrap.hover();
    const copyBtn = firstWrap.locator('button.copy-float-btn[data-copy-kind="math"]');
    await copyBtn.click();
    await firstWrap.locator('button.copy-float-btn.copied').waitFor();
    assert.equal(
      await page.evaluate(async () => (await navigator.clipboard.readText()).replace(/\r\n/g, '\n')),
      '\\zeta(s) = 1 + \\frac{1}{2^s} + \\frac{1}{3^s} + \\frac{1}{4^s} + \\dots',
    );

    // Dark mode screenshot
    await page.evaluate(() => window.setTheme('dark'));
    await page.waitForTimeout(100);
    await page.screenshot({ path: 'out/math-dark.png', fullPage: true });

    // Coding-safe anti-false-positives + table with math + streaming partial fallback + security
    await page.evaluate(() => window.setTheme('light'));
    const ANTI_FP_AND_TABLE = [
      'Price $5 to $20, $5 with `$`, env $HOME/$USER, code `$x$`, math $x = 1$.',
      '',
      '4. **\\[LOW\\] ri-3：重连 `refreshSessions` 同步清理过期非活跃占位**',
      '5. \\[LOW\\] **ri-4：RTT 中点时钟校准（\\(optional\\)）**',
      '',
      '| 函数 | 公式 |',
      '| :--- | :--- |',
      '| 素数计数 | $\\frac{N}{\\ln N}$ |',
      '| 欧拉乘积 | $\\prod_p (1 - p^{-s})^{-1}$ |',
    ].join('\n');

    await set(ANTI_FP_AND_TABLE, false);
    await page.waitForFunction(() => document.querySelectorAll('.msg-assistant .katex').length === 3);
    const escapedBracketCheck = await page.evaluate(() => {
      const root = document.querySelector('.msg-assistant');
      const items = Array.from(root.querySelectorAll('ol > li')).map((li) => ({
        text: li.textContent?.trim() ?? '',
        mathBlocks: li.querySelectorAll('.md-math-wrap, .md-math-block, .katex').length,
      }));
      return {
        katexCount: root.querySelectorAll('.katex').length,
        displayCount: root.querySelectorAll('.md-math-wrap').length,
        items,
      };
    });
    assert.equal(escapedBracketCheck.katexCount, 3);
    assert.equal(escapedBracketCheck.displayCount, 0);
    assert.deepEqual(escapedBracketCheck.items, [
      { text: '[LOW] ri-3：重连 refreshSessions 同步清理过期非活跃占位', mathBlocks: 0 },
      { text: '[LOW] ri-4：RTT 中点时钟校准（(optional)）', mathBlocks: 0 },
    ]);
    const tableWrap = page.locator('.msg-assistant .md-table-wrap');
    await tableWrap.hover();
    const tableCopyBtn = tableWrap.locator('.table-copy-btn');
    await tableCopyBtn.click();
    await tableWrap.locator('.table-copy-btn.copied').waitFor();
    const copiedTable = await page.evaluate(async () => (await navigator.clipboard.readText()).replace(/\r\n/g, '\n'));
    assert.match(copiedTable, /\| 素数计数 \| \$\\frac\{N\}\{\\ln N\}\$ \|/);
    assert.match(copiedTable, /\| 欧拉乘积 \| \$\\prod_p \(1 - p\^\{-s\}\)\^\{-1\}\$ \|/);

    // Streaming partial formula must not show red error box
    await set('正在推导：$$\\zeta(s) = \\frac{1}{', true);
    assert.equal(await page.locator('.msg-assistant .md-math-err').count(), 0);
    assert.equal(await page.locator('.msg-assistant .katex-error').count(), 0);

    // Complete the streaming formula
    await set('正在推导：$$\\zeta(s) = \\frac{1}{2^s}$$', true);
    await page.locator('.msg-assistant .md-math-wrap .katex-display').waitFor();

    // Finished broken LaTeX shows subtle error marker with tooltip, not raw KaTeX red text
    await set('错误公式 $\\frac{1}{$', false);
    await page.locator('.msg-assistant .md-math-err').waitFor();
    assert.equal(await page.locator('.msg-assistant .katex-error').count(), 0);

    // Security check 1: KaTeX trust:false strips javascript: links with zero CSP violations
    await set('$\\href{javascript:alert(1)}{click}$', false);
    await page.locator('.msg-assistant .katex').waitFor();
    const katexSec = await page.evaluate(() => ({
      links: document.querySelectorAll('.msg-assistant .katex a[href]').length,
      xss: Boolean(window.__xss),
      csp: [...window.__cspViolations],
    }));
    assert.deepEqual(katexSec, { links: 0, xss: false, csp: [] });

    // Security check 2: raw HTML <img onerror=...> is sanitized by DOMPurify into a harmless placeholder.
    // Chrome's DOMParser inside DOMPurify emits a `script-src-attr:inline` CSP report while parsing
    // the untrusted `onerror` attribute before DOMPurify strips it; verify the attribute is removed from
    // the DOM and that no other CSP directive fires.
    await set('<img src="x" onerror="window.__xss=1">', false);
    await page.locator('.msg-assistant .md-rimg').waitFor();
    const rawHtmlSec = await page.evaluate(() => {
      const root = document.querySelector('.msg-assistant');
      const unexpectedCsp = window.__cspViolations.filter((v) => v !== 'script-src-attr:inline');
      window.__cspViolations.length = 0;
      return {
        imgs: root.querySelectorAll('img').length,
        hasOnerror: /\bonerror\b/i.test(root.innerHTML),
        xss: Boolean(window.__xss),
        unexpectedCsp,
      };
    });
    assert.deepEqual(rawHtmlSec, { imgs: 0, hasOnerror: false, xss: false, unexpectedCsp: [] });

    // MdPreview check
    await page.evaluate(() => {
      window.setShowPreview(true);
      window.setPreviewText('# 文档标题\n\n行内 $a^2 + b^2 = c^2$\n\n$$\n\\sum_{k=1}^{n} k = \\frac{n(n+1)}{2}\n$$');
    });
    await page.waitForFunction(() => document.querySelectorAll('.wp-md .katex').length === 2 && document.querySelectorAll('.wp-md .md-ln').length >= 3);

    // Mobile wide formula horizontal scroll check (viewport 390px must not overflow page)
    await page.setViewportSize({ width: 390, height: 844 });
    await page.evaluate(() => window.setShowPreview(false));
    await set(
      [
        '移动端长公式横向滚动测试：',
        '',
        '$$\\zeta(s) = 1 + \\frac{1}{2^s} + \\frac{1}{3^s} + \\frac{1}{4^s} + \\frac{1}{5^s} + \\frac{1}{6^s} + \\frac{1}{7^s} + \\frac{1}{8^s} + \\frac{1}{9^s} + \\dots$$',
      ].join('\n'),
      false,
    );
    await page.locator('.msg-assistant .md-math-wrap .katex-display').waitFor();
    const mobileCheck = await page.evaluate(() => {
      const scroll = document.querySelector('.msg-assistant .md-math-scroll');
      return {
        pageScrollW: document.documentElement.scrollWidth,
        clientW: document.documentElement.clientWidth,
        formulaScrollW: scroll.scrollWidth,
        formulaClientW: scroll.clientWidth,
      };
    });
    assert.ok(mobileCheck.pageScrollW <= mobileCheck.clientW, `page overflowed horizontally on mobile: ${JSON.stringify(mobileCheck)}`);
    assert.ok(mobileCheck.formulaClientW <= mobileCheck.clientW, `formula container overflowed viewport: ${JSON.stringify(mobileCheck)}`);
    assert.ok(mobileCheck.formulaScrollW > mobileCheck.formulaClientW, `long equation should scroll inside .md-math-scroll: ${JSON.stringify(mobileCheck)}`);
    await page.screenshot({ path: 'out/math-mobile.png', fullPage: true });

    assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
    const cspViolations = await page.evaluate(() => window.__cspViolations);
    assert.deepEqual(cspViolations, [], `unexpected CSP violations: ${cspViolations.join('; ')}`);
    await context.close();
    console.log('PASS: Riemann Hypothesis math & CJK bold, hover copy, dark mode, anti-false-positive, table math copy, streaming fallback, MdPreview, security, and mobile scroll.');
  } finally {
    await browser.close();
  }
} finally {
  if (vite.pid) {
    try {
      execFileSync('taskkill', ['/T', '/F', '/PID', String(vite.pid)], { stdio: 'ignore' });
    } catch {
      /* already exited */
    }
  }
}
