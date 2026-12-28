// Playwright E2E regression & visual verification for Unified Settings Space.
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';
import { chromium } from 'playwright';

await fs.mkdir('out', { recursive: true });
const PORT = 4189;
const APP_DIR = process.env.APP_DIR ?? 'D:\\agent-build\\yi-console-settings-v5\\app';
const BASE = `http://127.0.0.1:${PORT}/tests/settings-space.html`;
const DL_DIR = process.env.USERPROFILE ? path.join(process.env.USERPROFILE, 'Downloads', 'yi-settings-e2e') : null;
if (DL_DIR) await fs.mkdir(DL_DIR, { recursive: true });

const vite = spawn('cmd.exe', ['/c', `npx vite --host 127.0.0.1 --port ${PORT} --strictPort`], { cwd: APP_DIR, stdio: 'ignore' });

async function waitServer(url, timeoutMs = 45000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      if ((await fetch(url)).ok) return;
    } catch {
      /* wait */
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  throw new Error(`Vite did not start on ${url}`);
}

async function shot(page, name) {
  await page.waitForTimeout(250);
  const f = `out/${name}.png`;
  await page.screenshot({ path: f });
  if (DL_DIR) await fs.copyFile(f, path.join(DL_DIR, `${name}.png`));
  console.error('shot:', name);
}

const errors = [];
try {
  await waitServer(BASE);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    // 1. Desktop Light: Sessions & Worktree + Auto-save vs DirtySaveBar verification
    const page = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    page.on('pageerror', (e) => errors.push(`pageerror: ${e}`));
    page.on('console', (m) => {
      if (m.type() === 'error') errors.push(`console.error: ${m.text()}`);
    });

    await page.goto(`${BASE}?section=sessions&host=local`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.ss-page');
    // Verify Windows host disables tmux switch
    const tmuxSwitch = page.locator('.ss-row.disabled .ss-switch');
    assert.equal(await tmuxSwitch.isDisabled(), true, 'tmux switch should be disabled on Windows host');
    await shot(page, 'E2E-1-sessions-worktree-light');

    // Toggle autoResume switch -> should immediately call settings.set WITHOUT tools.detect
    const beforeLog = await page.evaluate(() => window.__RPC_LOG__.length);
    await page.locator('.ss-section').nth(1).locator('.ss-switch').first().click();
    await page.waitForTimeout(200);
    const afterToggle = await page.evaluate((n) => window.__RPC_LOG__.slice(n), beforeLog);
    assert.ok(afterToggle.some((x) => x.method === 'settings.set'), 'toggle should auto-save via settings.set');
    assert.ok(!afterToggle.some((x) => x.method === 'tools.detect'), 'non-tool toggle must not call tools.detect');

    // Edit worktree branch prefix -> live preview updates + DirtySaveBar appears -> Save persists
    const prefixInput = page.locator('.ss-section').nth(2).locator('input').nth(1);
    await prefixInput.fill('feat/ui');
    await page.waitForTimeout(150);
    assert.ok((await page.locator('.ss-section').nth(2).textContent()).includes('feat/ui/fix-login'), 'branch preview should update live');
    await page.waitForSelector('.ss-savebar');
    await page.locator('.ss-savebar .ss-sb-btn.primary').click();
    await page.waitForTimeout(200);
    assert.equal(await page.locator('.ss-savebar').count(), 0, 'savebar should disappear after save');

    // 2. Host Switcher Popover & Connection & Remote (Local QR + Add Form Esc/Switch + Dev SSH)
    await page.locator('.ss-nav-btn', { hasText: '连接与远程' }).click();
    await page.waitForSelector('.ss-host-pills');
    await page.locator('button', { hasText: '生成配对二维码' }).click();
    await page.waitForSelector('.ss-qr-img');
    await page.locator('.ss-host-trigger').click();
    await page.waitForSelector('.ss-host-pop');
    await shot(page, 'E2E-2-connect-local-qr-and-switcher');

    // Escape should close the host switcher popover without leaving Settings Space (ri-11)
    await page.keyboard.press('Escape');
    await page.waitForTimeout(100);
    assert.equal(await page.locator('.ss-host-pop').count(), 0, 'Escape should close host switcher popover');
    assert.equal(await page.locator('.ss-sidebar').count(), 1, 'Escape closing popover must not leave Settings Space');

    // Open Add SSH Host form, type into it, then switch host via sidebar switcher (ri-0, ri-6)
    await page.locator('.ss-hd-right .btn.primary').click();
    const newNameInput = page.locator('.ss-section input').first();
    await newNameInput.fill('staging-box');
    assert.equal(await newNameInput.inputValue(), 'staging-box', 'new host form input should not reset on render');
    await page.locator('.ss-host-trigger').click();
    await page.waitForSelector('.ss-host-pop');
    await page.locator('.ss-host-opt', { hasText: 'dev-server' }).click();
    await page.waitForTimeout(200);
    assert.ok((await page.locator('.ss-tool-hero h2').textContent()).includes('dev-server'), 'switching host in sidebar should exit add-host form');
    await shot(page, 'E2E-3-connect-ssh-dev');

    // 3. Agents & Accounts Split Studio (inline new-version hint + quick upgrade button + space-separated extraArgs)
    await page.locator('.ss-nav-btn', { hasText: 'Agent 与账号' }).click();
    await page.waitForSelector('.ss-tool-rail');
    await page.waitForSelector('.ss-tool-upd-btn');
    const railText = await page.locator('.ss-tool-rail').textContent();
    assert.ok(railText.includes('2.1.7') && railText.includes('1.5.0'), 'left rail should display new version hints');
    assert.equal(await page.locator('.ss-tool-upd-btn').count(), 2, 'left rail should show quick upgrade buttons for updatable tools');
    await shot(page, 'E2E-4-ai-tools-studio');

    // Typing spaces in extraArgs must not swallow spaces (ri-10)
    const argsInput = page.locator('.ss-tool-insp input.ss-inp').nth(1);
    await argsInput.click();
    await argsInput.fill('');
    await argsInput.type('--verbose --debug');
    assert.equal(await argsInput.inputValue(), '--verbose --debug', 'extraArgs input should preserve typed spaces');
    await page.locator('.ss-savebar .ss-sb-btn').first().click();
    await page.waitForTimeout(100);
    assert.equal(await argsInput.inputValue(), '--verbose', 'discarding draft should restore saved extraArgs');

    // Click quick upgrade button on Cursor in left rail -> triggers tools.update and selects Cursor
    const beforeUpdLog = await page.evaluate(() => window.__RPC_LOG__.length);
    await page.locator('.ss-tool-upd-btn').nth(1).click();
    await page.waitForTimeout(150);
    const afterUpd = await page.evaluate((n) => window.__RPC_LOG__.slice(n), beforeUpdLog);
    assert.ok(afterUpd.some((x) => x.method === 'tools.update' && x.params?.tool === 'cursor'), 'quick upgrade button should call tools.update');

    // 4. AI Capabilities & Extensions (concurrent chip toggles + domainsText preserved + flush ui-modal)
    await page.locator('.ss-nav-btn', { hasText: 'AI 能力与扩展' }).click();
    await page.waitForSelector('.ss-chips');
    await shot(page, 'E2E-5-ai-capabilities');

    // Edit domains textarea, then fire two chip clicks synchronously (0ms apart) while first RPC is in-flight:
    // both chips must stick in UI and final settings.set payload, and domains textarea must stay intact (ri-1, ri-5)
    const domainsTa = page.locator('textarea.ss-ta');
    await domainsTa.fill('example.org\nfoo.dev');
    const chip0 = page.locator('.ss-chips .ss-chip').nth(0);
    const chip1 = page.locator('.ss-chips .ss-chip').nth(1);
    const chip0WasDeny = await chip0.evaluate((el) => el.classList.contains('deny'));
    const chip1WasDeny = await chip1.evaluate((el) => el.classList.contains('deny'));
    const beforeChipsLog = await page.evaluate(() => window.__RPC_LOG__.length);
    await page.evaluate(() => {
      const chips = document.querySelectorAll('.ss-chips .ss-chip');
      chips[0].click();
      chips[1].click();
    });
    await page.waitForTimeout(250);
    assert.equal(await chip0.evaluate((el) => el.classList.contains('deny')), !chip0WasDeny, 'first rapid chip toggle should stick');
    assert.equal(await chip1.evaluate((el) => el.classList.contains('deny')), !chip1WasDeny, 'second rapid chip toggle should stick');
    const chipWrites = await page.evaluate((n) => window.__RPC_LOG__.slice(n).filter((x) => x.method === 'settings.set'), beforeChipsLog);
    assert.equal(chipWrites.length, 2, 'two rapid chip clicks should serialize into two settings.set writes');
    assert.deepEqual(chipWrites[1].params?.browser?.deniedActions, ['upload'], 'second serialized write must include both chip toggles');
    assert.equal(await domainsTa.inputValue(), 'example.org\nfoo.dev', 'domains textarea must not reset after unrelated auto-save');
    await page.locator('.ss-savebar .ss-sb-btn').first().click();
    await page.waitForTimeout(100);

    // Open MCP Editor Modal and verify flush .modal.ui-modal padding (ri-3) + low-specificity search input (ri-2)
    await page.locator('button', { hasText: '添加 MCP' }).click();
    await page.waitForSelector('.mcp-editor .ui-modal-hd');
    const modalPad = await page.locator('.modal.ui-modal.mcp-editor').evaluate((el) => getComputedStyle(el).paddingTop);
    assert.equal(modalPad, '0px', '.modal.ui-modal must override .modal padding to 0px');
    const searchPad = await page.locator('.ss-side-search input').evaluate((el) => getComputedStyle(el).paddingLeft);
    assert.equal(searchPad, '0px', 'base input:where(...) must not override .ss-side-search input padding');
    await page.locator('.mcp-scope-box .ss-switch').click();
    await page.waitForSelector('.mcp-tool-scopes .ui-chip');
    await page.locator('.mcp-tool-scopes .ui-chip').first().click();
    assert.equal(await page.locator('.mcp-tool-scopes .ui-chip.active').count(), 1, 'MCP tool chip should toggle active');
    await shot(page, 'E2E-11-mcp-editor-modal');
    await page.locator('.mcp-editor .ui-modal-ft button', { hasText: '取消' }).click();
    await page.waitForTimeout(100);

    // 5. Device Appearance (modern chat style only — no Claude/minimal style picker)
    await page.locator('.ss-nav-btn', { hasText: '外观与排版' }).click();
    await page.waitForSelector('.ss-themes');
    assert.equal(await page.locator('.ss-chat-styles').count(), 0, 'Claude/minimal chat style picker should be removed');
    await shot(page, 'E2E-6-appearance-light');

    // Search test: type "状态栏" and press Enter
    await page.locator('.ss-side-search input').fill('状态栏');
    await page.waitForTimeout(100);
    assert.ok((await page.locator('.ss-search-hit').count()) >= 1, 'search should find status line section');
    await page.locator('.ss-side-search input').press('Enter');
    await page.waitForSelector('.ss-sl-live');
    assert.equal(await page.locator('.toast-error').count(), 0, 'desktop flow should have zero error toasts');
    await page.close();

    // 6. Dark Mode: Snippets & Status Line + HostKey Error
    const darkPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    darkPage.on('pageerror', (e) => errors.push(`dark pageerror: ${e}`));
    darkPage.on('console', (m) => {
      if (m.type() === 'error') errors.push(`dark console.error: ${m.text()}`);
    });
    await darkPage.goto(`${BASE}?section=snippets&host=local&dark=1`, { waitUntil: 'networkidle' });
    await darkPage.waitForSelector('.ss-sl-live');
    await shot(darkPage, 'E2E-7-snippets-statusline-dark');

    await darkPage.goto(`${BASE}?section=connect&host=gpu&dark=1`, { waitUntil: 'networkidle' });
    await darkPage.waitForSelector('.ss-banner');
    assert.equal(await darkPage.locator('.toast-error').count(), 0, 'dark connect page should have zero error toasts');
    await shot(darkPage, 'E2E-8-connect-hostkey-dark');
    await darkPage.close();

    // 7. Mobile Viewport (390x800)
    const mobPage = await browser.newPage({ viewport: { width: 390, height: 800 }, deviceScaleFactor: 2, locale: 'zh-CN' });
    mobPage.on('pageerror', (e) => errors.push(`mob pageerror: ${e}`));
    mobPage.on('console', (m) => {
      if (m.type() === 'error') errors.push(`mob console.error: ${m.text()}`);
    });
    await mobPage.goto(`${BASE}?section=sessions&host=local`, { waitUntil: 'networkidle' });
    await mobPage.waitForSelector('.ss-mobile-nav');
    assert.equal(await mobPage.locator('.toast-error').count(), 0, 'mobile page should have zero error toasts');
    await shot(mobPage, 'E2E-9-mobile-sessions');
    await mobPage.close();

    // 8. Unified Memory Management Page + Editor Modal
    const memPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    memPage.on('pageerror', (e) => errors.push(`mem pageerror: ${e}`));
    memPage.on('console', (m) => {
      if (m.type() === 'error') errors.push(`mem console.error: ${m.text()}`);
    });
    await memPage.goto(`${BASE}?page=memory&host=local`, { waitUntil: 'networkidle' });
    await memPage.waitForSelector('.mem-rail');
    await memPage.waitForSelector('.mem-item');
    assert.equal(await memPage.locator('.toast-error').count(), 0, 'memory page should have zero error toasts');
    await shot(memPage, 'E2E-10-memory-page-light');
    // Verify Memory Editor Modal opens with Segmented controls
    await memPage.locator('.ui-page-actions .btn.primary').click();
    await memPage.waitForSelector('.mem-modal .ss-seg');
    await memPage.locator('.mem-modal .ui-modal-ft button', { hasText: '取消' }).click();
    await memPage.close();

    // 9. Unified Ports Forwarding Page (aligned 28px inputs & buttons)
    const portsPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    portsPage.on('pageerror', (e) => errors.push(`ports pageerror: ${e}`));
    portsPage.on('console', (m) => {
      if (m.type() === 'error') errors.push(`ports console.error: ${m.text()}`);
    });
    await portsPage.goto(`${BASE}?page=ports&host=dev`, { waitUntil: 'networkidle' });
    await portsPage.waitForSelector('.ports-add-grid');
    await portsPage.waitForSelector('.ports-row');
    assert.equal(await portsPage.locator('.toast-error').count(), 0, 'ports page should have zero error toasts');
    await shot(portsPage, 'E2E-12-ports-page-light');
    await portsPage.close();

    // 10. Overview Page: QuickStart removed + Accounts quick button with count pill + multi-host modal switcher
    const ovPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    ovPage.on('pageerror', (e) => errors.push(`ov pageerror: ${e}`));
    ovPage.on('console', (m) => {
      if (m.type() === 'error') errors.push(`ov console.error: ${m.text()}`);
    });
    await ovPage.goto(`${BASE}?page=home`, { waitUntil: 'networkidle' });
    await ovPage.waitForSelector('.ov-head');
    assert.equal(await ovPage.locator('.ov-qs').count(), 0, 'QuickStart input box should be removed from Overview');
    const accBtn = ovPage.locator('.ov-head button', { hasText: '账号' });
    assert.equal(await accBtn.count(), 1, 'Overview header should show Accounts quick button');
    assert.equal(await accBtn.locator('.ov-acc-cnt').textContent(), '8', 'Accounts button should show aggregated count pill (6 + 2)');
    await shot(ovPage, 'E2E-13-overview-accounts-entry');

    // Click Accounts button -> opens AccountManagerModal with multi-host switcher
    await accBtn.click();
    await ovPage.waitForSelector('.modal.acc2 .acc2-host-btn');
    await ovPage.waitForSelector('.modal.acc2 .acc2-card');
    assert.ok((await ovPage.locator('.modal.acc2 .acc2-host-btn').textContent()).includes('本机'), 'modal should open on default connected host');
    await ovPage.locator('.modal.acc2 .acc2-host-btn').click();
    await ovPage.waitForSelector('.ctx-menu');
    await ovPage.locator('.ctx-menu button', { hasText: 'dev-server' }).click();
    await ovPage.waitForTimeout(200);
    assert.ok((await ovPage.locator('.modal.acc2 .acc2-host-btn').textContent()).includes('dev-server'), 'host switcher should switch modal to dev-server');
    assert.ok((await ovPage.locator('.modal.acc2 .acc2-list').textContent()).includes('dev-work@company.com'), 'switched host accounts should load');
    await shot(ovPage, 'E2E-14-account-modal-host-switcher');
    await ovPage.locator('.modal.acc2 .acc2-head .icon-btn').last().click();
    await ovPage.waitForTimeout(100);

    // Persistent brand check: entering & leaving Settings via rail gear preserves active brand button position (0px shift) & filter state
    const brandSel = await ovPage.evaluate(() =>
      document.documentElement.dataset.tbBrand === '1' ? '.tb-brand-btn' : '.nav-rail-brand',
    );
    const brandBefore = await ovPage.locator(brandSel).boundingBox();
    assert.ok(brandBefore, `expected visible brand button (${brandSel})`);
    await ovPage.locator('.side-pane-main .side-search input').fill('keep-filter');
    await ovPage.locator('.nav-rail-settings').click();
    await ovPage.waitForSelector('.ss-sidebar');
    await ovPage.waitForTimeout(220);
    const brandInSettings = await ovPage.locator(brandSel).boundingBox();
    assert.ok(brandInSettings, `expected visible brand button in Settings (${brandSel})`);
    assert.equal(Math.round(brandBefore.x), Math.round(brandInSettings.x), 'brand X must not shift when entering Settings');
    assert.equal(Math.round(brandBefore.y), Math.round(brandInSettings.y), 'brand Y must not shift when entering Settings');
    // Nav labels must truncate cleanly with ellipsis in narrow sidebars
    const navEllipsis = await ovPage
      .locator('.ss-nav-btn .nav-label')
      .first()
      .evaluate((el) => getComputedStyle(el).textOverflow);
    assert.equal(navEllipsis, 'ellipsis', '.nav-item .nav-label must apply text-overflow: ellipsis');
    // Switch to a non-appearance section, leave Settings, and verify the active highlight doesn't jump back to Appearance mid-slide-out
    await ovPage.locator('.ss-nav-btn', { hasText: '片段与状态栏' }).click();
    await ovPage.waitForSelector('.ss-sl-live');
    await ovPage.locator('.nav-rail-settings.active').click();
    assert.equal(
      await ovPage.locator('.ss-nav-btn.active').textContent(),
      '片段与状态栏',
      'leaving Settings must keep the last active section highlighted during slide-out',
    );
    await ovPage.waitForTimeout(220);
    assert.equal(await ovPage.locator('.ss-sidebar').count(), 0, 'clicking active gear button should return to previous view');
    assert.equal(
      await ovPage.locator('.side-pane-main .side-search input').inputValue(),
      'keep-filter',
      'persistent session sidebar should keep filter input alive across Settings round-trip',
    );
    assert.equal(await ovPage.locator('.toast-error').count(), 0, 'overview + accounts flow should have zero error toasts');
    await ovPage.close();

    assert.equal(errors.length, 0, `Browser errors:\n${errors.join('\n')}`);
    console.error('ALL E2E ASSERTIONS PASSED');
  } finally {
    await browser.close();
  }
} finally {
  try {
    execFileSync('taskkill', ['/pid', String(vite.pid), '/t', '/f'], { stdio: 'ignore' });
  } catch {
    vite.kill();
  }
}
