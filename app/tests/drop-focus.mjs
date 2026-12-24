// End-to-end Playwright verification for drop-to-composer focus recovery across Composer, FilePanel PDF iframe, IME, picker, NewSession, and NoteAiSidePane.
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';

const OUT_DIR = path.resolve('out');
const DOWNLOAD_DIR = process.env.YI_DOWNLOAD_DIR || '';
await fs.mkdir(OUT_DIR, { recursive: true });
if (DOWNLOAD_DIR) await fs.mkdir(DOWNLOAD_DIR, { recursive: true });

const PORT = 4189;
const APP_DIR = process.env.YI_APP_DIR || 'D:\\agent-build\\yi-console\\app';
const BASE = `http://127.0.0.1:${PORT}`;

const TINY_PNG_B64 =
  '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';

const vite = spawn('cmd.exe', ['/c', `npx vite --host 127.0.0.1 --port ${PORT} --strictPort`], {
  cwd: APP_DIR,
  stdio: ['ignore', 'pipe', 'pipe'],
});

async function waitServer(url, timeoutMs = 30000) {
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

const manifest = [];
async function saveShot(page, name) {
  const outPath = path.join(OUT_DIR, name);
  await page.screenshot({ path: outPath });
  const buf = await fs.readFile(outPath);
  const sha256 = crypto.createHash('sha256').update(buf).digest('hex');
  let dlPath = '';
  if (DOWNLOAD_DIR) {
    dlPath = path.join(DOWNLOAD_DIR, name);
    await fs.copyFile(outPath, dlPath);
  }
  manifest.push({ name, bytes: buf.length, sha256, ...(dlPath ? { dlPath } : {}) });
}

/** Dispatch a realistic external OS file drop onto `selector` with exact coordinates inside the element. */
async function dispatchExternalDrop(page, selector, files) {
  await page.evaluate(
    ({ sel, specs }) => {
      const target = document.querySelector(sel);
      if (!target) throw new Error(`Drop target not found: ${sel}`);
      const r = target.getBoundingClientRect();
      const dt = new DataTransfer();
      for (const spec of specs) {
        let blobPart;
        if (spec.base64) {
          const bin = atob(spec.base64);
          const bytes = new Uint8Array(bin.length);
          for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
          blobPart = bytes;
        } else {
          blobPart = spec.text ?? 'sample file content';
        }
        dt.items.add(new File([blobPart], spec.name, { type: spec.type }));
      }
      const evInit = {
        bubbles: true,
        cancelable: true,
        dataTransfer: dt,
        clientX: Math.round(r.left + r.width / 2),
        clientY: Math.round(r.top + r.height / 2),
      };
      target.dispatchEvent(new DragEvent('dragover', evInit));
      target.dispatchEvent(new DragEvent('drop', evInit));
    },
    { sel: selector, specs: files },
  );
}

const results = [];
const pass = (name, detail = '') => {
  results.push({ name, ok: true, detail });
  console.log(`PASS ${name}${detail ? ` · ${detail}` : ''}`);
};

try {
  await waitServer(`${BASE}/tests/drop-focus.html`);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    const ctx = await browser.newContext({
      viewport: { width: 1360, height: 860 },
      deviceScaleFactor: 2,
    });
    const page = await ctx.newPage();
    const errors = [];
    page.on('pageerror', (e) => {
      errors.push(e.message);
      console.error('PAGEERROR:', e.stack || e.message);
    });
    page.on('console', (m) => {
      if (m.type() === 'error') console.error('CONSOLE_ERR:', m.text());
    });

    await page.goto(`${BASE}/tests/drop-focus.html`);
    const composerTa = page.locator('.composer textarea');
    const blurBtn = page.getByTestId('blur-target');
    await composerTa.waitFor();

    // =========================================================================
    // Scenario 1: External PDF drop on main Composer + focus-stealing PDF iframe in FilePanel
    // =========================================================================
    await blurBtn.click();
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('.composer textarea')),
      false,
      'precondition: textarea should be unfocused before drop',
    );
    const beforeCalls1 = await page.evaluate(() => window.__dropFocusTelemetry.focusMainWindowCalls);

    await dispatchExternalDrop(page, '.composer', [
      { name: 'spec.pdf', type: 'application/pdf', text: '%PDF-1.4 fake pdf bytes' },
    ]);

    // Immediate focus BEFORE async WebView2 path resolution finishes
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('.composer textarea')),
      true,
      'textarea must focus immediately on drop',
    );
    assert.equal(
      await page.evaluate(() => window.__dropFocusTelemetry.focusMainWindowCalls),
      beforeCalls1 + 1,
      'focus_main_window must be invoked immediately on external drop',
    );

    // Press Shift+Tab while PDF iframe is loading (cycles permission mode; must NOT disarm focus guard!)
    await page.keyboard.press('Shift+Tab');

    // Wait for @path insertion, FilePanel mount, and PDF iframe focus-steal attempts (40ms & 140ms)
    await page.getByTestId('pdf-iframe').waitFor();
    await page.waitForFunction(() => window.__dropFocusTelemetry.iframeFocusAttempts >= 2);
    await page.waitForTimeout(160);

    // Focus MUST still be in Composer textarea (and NOT stranded in the PDF iframe) despite two focus-theft attempts!
    const diag1 = await page.evaluate(() => {
      const ifr = document.querySelector('[data-testid="pdf-iframe"]');
      return {
        docHasFocus: document.hasFocus(),
        isComposerTa: document.activeElement === document.querySelector('.composer textarea'),
        ifrHasFocus: Boolean(ifr?.contentDocument?.hasFocus?.()),
      };
    });
    assert.equal(diag1.isComposerTa, true, 'textarea must keep focus after PDF iframe focus-theft attempts');
    assert.equal(diag1.ifrHasFocus, false, 'PDF iframe must not retain Chromium keyboard focus');

    // Type directly via real keyboard WITHOUT clicking the textarea!
    await page.keyboard.type('请总结这份 PDF 的核心结论');
    const val1 = await composerTa.inputValue();
    assert.equal(val1, '@D:\\workspace\\spec.pdf 请总结这份 PDF 的核心结论');
    await page.waitForTimeout(80);
    await saveShot(page, '01-drop-pdf-focus-kept.png');
    pass('1. Main Composer PDF drop + FilePanel iframe protection', `value="${val1}"`);

    // =========================================================================
    // Scenario 2: User explicitly moves pointer into FilePanel and clicks PDF iframe -> guard yields cleanly
    // =========================================================================
    const iframeBox = await page.getByTestId('pdf-iframe').boundingBox();
    assert.ok(iframeBox, 'pdf iframe bounding box must exist');
    await page.mouse.move(iframeBox.x + 120, iframeBox.y + 120, { steps: 6 });
    await page.mouse.click(iframeBox.x + 120, iframeBox.y + 120);
    await page.waitForTimeout(120);
    const activeAfterPanelClick = await page.evaluate(() => document.activeElement?.tagName);
    assert.equal(activeAfterPanelClick, 'IFRAME', 'clicking inside PDF iframe after moving mouse into FilePanel must yield focus cleanly');
    pass('2. Explicit FilePanel PDF click yields focus cleanly', `activeElement=${activeAfterPanelClick}`);

    // =========================================================================
    // Scenario 3: External Image-only drop on Composer (previously never focused!)
    // =========================================================================
    await composerTa.fill('');
    await page.getByTestId('panel-close-btn').click();
    await blurBtn.click();
    const beforeCalls3 = await page.evaluate(() => window.__dropFocusTelemetry.focusMainWindowCalls);

    await dispatchExternalDrop(page, '.composer', [
      { name: 'mockup.png', type: 'image/png', base64: TINY_PNG_B64 },
    ]);
    await page.locator('.composer .attach img').waitFor();
    await page.waitForTimeout(80);
    assert.equal(
      await page.evaluate(() => window.__dropFocusTelemetry.focusMainWindowCalls),
      beforeCalls3 + 1,
    );
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('.composer textarea')),
      true,
      'image-only drop must focus composer textarea',
    );
    await page.keyboard.type('看看这张设计图有哪些细节需要调整');
    const val3 = await composerTa.inputValue();
    assert.equal(val3, '看看这张设计图有哪些细节需要调整');
    pass('3. Image-only drop focuses composer for immediate typing', `value="${val3}"`);

    // =========================================================================
    // Scenario 4: Remote upload + active Chinese IME composition deferral (Dark mode screenshot)
    // =========================================================================
    await page.evaluate(() => {
      window.setTheme('dark');
      window.setDropFocusTab('session-remote');
    });
    await page.waitForTimeout(100);
    await blurBtn.click();

    await dispatchExternalDrop(page, '.composer', [
      { name: 'error.log', type: 'text/plain', text: 'ERROR: timeout at line 42' },
    ]);
    // Must focus immediately while remote upload (260ms) is still running
    await page.locator('.composer .upload-chip').waitFor();
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('.composer textarea')),
      true,
      'remote upload drop must focus immediately before upload finishes',
    );

    // Start IME composition while upload is still in flight
    await page.evaluate(() => {
      const el = document.querySelector('.composer textarea');
      el.dispatchEvent(new CompositionEvent('compositionstart', { bubbles: true, data: '' }));
    });
    // Wait until upload RPC finishes (260ms) while IME is STILL composing
    await page.waitForFunction(() => document.querySelectorAll('.composer .upload-chip').length === 0);
    await page.waitForTimeout(60);
    assert.equal(
      await composerTa.inputValue(),
      '',
      '@path must NOT interrupt active IME composition before compositionend',
    );

    // Commit IME text and end composition -> deferred @path flushes cleanly right after committed text
    await page.keyboard.insertText('分析日志');
    await page.evaluate(() => {
      const el = document.querySelector('.composer textarea');
      el.dispatchEvent(new CompositionEvent('compositionend', { bubbles: true, data: '分析日志' }));
    });
    await page.waitForFunction(() =>
      document.querySelector('.composer textarea')?.value.includes('@/remote/uploads/drop-focus-remote-s2/files/error.log '),
    );
    await page.waitForTimeout(60);
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('.composer textarea')),
      true,
      'textarea must remain focused after IME flush',
    );
    await page.keyboard.type('定位根因');
    const val4 = await composerTa.inputValue();
    assert.equal(val4, '分析日志 @/remote/uploads/drop-focus-remote-s2/files/error.log 定位根因');

    // Also attach an image via '+' file picker to verify picker focus recovery + show both in Dark screenshot!
    await page.locator('.composer .add-btn').focus();
    const tmpImgPath = path.join(OUT_DIR, 'picker-shot.png');
    await fs.writeFile(tmpImgPath, Buffer.from(TINY_PNG_B64, 'base64'));
    await page.locator('.composer input[type="file"]').first().setInputFiles(tmpImgPath);
    await page.locator('.composer .attach img').waitFor();
    await page.waitForTimeout(100);
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('.composer textarea')),
      true,
      '+ file picker image selection must return focus from + button to textarea',
    );
    await page.keyboard.type('（附截图）');
    const val4Final = await composerTa.inputValue();
    assert.equal(val4Final, '分析日志 @/remote/uploads/drop-focus-remote-s2/files/error.log 定位根因（附截图）');
    await saveShot(page, '02-drop-remote-ime-picker-dark.png');
    // Also verify clicking outside while composing (compositionend -> blur) does NOT yank focus back!
    await dispatchExternalDrop(page, '.composer', [
      { name: 'queued.txt', type: 'text/plain', text: 'queued content' },
    ]);
    await page.locator('.composer .upload-chip').waitFor();
    await page.evaluate(() => {
      const el = document.querySelector('.composer textarea');
      el.dispatchEvent(new CompositionEvent('compositionstart', { bubbles: true, data: '' }));
    });
    await page.waitForFunction(() => document.querySelectorAll('.composer .upload-chip').length === 0);
    // Simulate real browser click outside while composing: pointerdown on target -> compositionend -> blur -> focus on blurBtn
    await page.evaluate(() => {
      const el = document.querySelector('.composer textarea');
      const btn = document.querySelector('[data-testid="blur-target"]');
      btn.dispatchEvent(new PointerEvent('pointerdown', { bubbles: true, cancelable: true }));
      el.dispatchEvent(new CompositionEvent('compositionend', { bubbles: true, data: '' }));
      btn.focus();
    });
    await page.waitForTimeout(80);
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('[data-testid="blur-target"]')),
      true,
      'compositionend followed immediately by blur must not steal focus back from clicked element',
    );
    assert.match(await composerTa.inputValue(), /queued\.txt/);

    // Verify immediate Enter send right after compositionend flushes pending @path synchronously without dropping it!
    await composerTa.fill('');
    await blurBtn.click();
    await dispatchExternalDrop(page, '.composer', [
      { name: 'fast-send.log', type: 'text/plain', text: 'fast log' },
    ]);
    await page.locator('.composer .upload-chip').waitFor();
    await page.evaluate(() => {
      const el = document.querySelector('.composer textarea');
      el.dispatchEvent(new CompositionEvent('compositionstart', { bubbles: true, data: '' }));
    });
    await page.waitForFunction(() => document.querySelectorAll('.composer .upload-chip').length === 0);
    await page.keyboard.insertText('立刻发送');
    await page.evaluate(() => {
      const el = document.querySelector('.composer textarea');
      el.dispatchEvent(new CompositionEvent('compositionend', { bubbles: true, data: '立刻发送' }));
      // Press Enter synchronously in the same tick before rAF fires
      el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
    });
    await page.waitForFunction(() =>
      window.__dropFocusTelemetry.rpcCalls.some(
        (c) => c.method === 'session.send' && String(c.params?.text ?? '').includes('fast-send.log'),
      ),
    );
    pass('4, 5 & IME edge cases. Remote upload + IME deferral + blur no-steal + immediate Enter send + "+" picker', `value="${val4Final}"`);

    // =========================================================================
    // Scenario 6: NewSessionPage external file + image drop & immediate typing
    // =========================================================================
    await page.evaluate(() => {
      window.setTheme('light');
      window.setDropFocusTab('new-session');
    });
    const nsTa = page.locator('.ns-composer textarea');
    await nsTa.waitFor();
    await blurBtn.click();
    const beforeCalls6 = await page.evaluate(() => window.__dropFocusTelemetry.focusMainWindowCalls);

    await dispatchExternalDrop(page, '.ns-composer', [
      { name: 'architecture.md', type: 'text/markdown', text: '# Architecture' },
      { name: 'diagram.png', type: 'image/png', base64: TINY_PNG_B64 },
    ]);
    await page.locator('.ns-composer .attach img').waitFor();
    await page.waitForFunction(() =>
      document.querySelector('.ns-composer textarea')?.value.includes('@D:\\workspace\\architecture.md '),
    );
    await page.waitForTimeout(80);
    assert.equal(
      await page.evaluate(() => window.__dropFocusTelemetry.focusMainWindowCalls),
      beforeCalls6 + 1,
    );
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('.ns-composer textarea')),
      true,
      'NewSession drop must focus textarea',
    );
    await page.keyboard.type('基于这份架构文档和示意图初始化项目');
    const val6 = await nsTa.inputValue();
    assert.equal(val6, '@D:\\workspace\\architecture.md 基于这份架构文档和示意图初始化项目');
    await saveShot(page, '03-new-session-drop-focus.png');
    pass('6. NewSession external file + image drop focuses textarea', `value="${val6}"`);

    // =========================================================================
    // Scenario 7: NoteAiSidePane live Composer external file drop & immediate typing
    // =========================================================================
    await page.evaluate(() => {
      window.setDropFocusTab('note-ai');
    });
    const noteTa = page.locator('.nai-live-composer textarea');
    await noteTa.waitFor();
    await blurBtn.click();
    const beforeCalls7 = await page.evaluate(() => window.__dropFocusTelemetry.focusMainWindowCalls);

    await dispatchExternalDrop(page, '.nai-live-composer .composer', [
      { name: 'design-note.md', type: 'text/markdown', text: '# Design Note' },
    ]);
    await page.waitForFunction(() =>
      document.querySelector('.nai-live-composer textarea')?.value.includes('@D:\\workspace\\design-note.md '),
    );
    await page.waitForTimeout(80);
    assert.equal(
      await page.evaluate(() => window.__dropFocusTelemetry.focusMainWindowCalls),
      beforeCalls7 + 1,
    );
    assert.equal(
      await page.evaluate(() => document.activeElement === document.querySelector('.nai-live-composer textarea')),
      true,
      'NoteAiSidePane live Composer drop must focus textarea',
    );
    await page.keyboard.type('把这份参考文档的核心要点整理到当前笔记中');
    const val7 = await noteTa.inputValue();
    assert.equal(val7, '@D:\\workspace\\design-note.md 把这份参考文档的核心要点整理到当前笔记中');
    await saveShot(page, '04-note-ai-live-drop-focus.png');
    pass('7. NoteAiSidePane live Composer drop focuses textarea', `value="${val7}"`);

    assert.deepEqual(errors, [], `unexpected page errors: ${errors.join('; ')}`);
    await ctx.close();

    console.log('SUMMARY', JSON.stringify({ results, manifest }, null, 2));
  } finally {
    await browser.close();
  }
} finally {
  if (vite.pid) {
    try {
      execFileSync('taskkill', ['/PID', String(vite.pid), '/T', '/F'], { stdio: 'ignore' });
    } catch {
      vite.kill();
    }
  }
}
