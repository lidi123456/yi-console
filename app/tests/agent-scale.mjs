// Playwright E2E suite & 16-scene visual verification for AI Agent scalability (Proposal v3).
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import net from 'node:net';
import path from 'node:path';
import { chromium } from 'playwright';

async function getFreePort() {
  return await new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      srv.close(() => resolve(addr.port));
    });
    srv.on('error', reject);
  });
}

const PORT = Number((process.env.AGENT_SCALE_PORT || '').trim() || (await getFreePort()));
const APP_DIR = (process.env.APP_DIR ?? 'D:\\agent-build\\tmp-agent-scale-ux\\app').trim();
const OUT_DIR = path.resolve((process.env.OUT_DIR || 'out-agent-scale').trim());
const DL_DIR =
  process.env.DL_DIR !== undefined
    ? process.env.DL_DIR.trim() || null
    : process.env.USERPROFILE
      ? path.join(process.env.USERPROFILE, 'Downloads', 'agent-scale-ux-e2e')
      : null;

await fs.mkdir(OUT_DIR, { recursive: true });
if (DL_DIR) await fs.mkdir(DL_DIR, { recursive: true });

const BASE = `http://127.0.0.1:${PORT}/tests/agent-scale.html`;

const vite = spawn('cmd.exe', ['/c', `npx vite --host 127.0.0.1 --port ${PORT} --strictPort`], {
  cwd: APP_DIR,
  stdio: ['ignore', 'pipe', 'pipe'],
});
vite.stderr?.on('data', (chunk) => process.stderr.write(chunk));

async function waitServer(url, timeoutMs = 45000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      if ((await fetch(url)).ok) return;
    } catch {
      /* waiting */
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  throw new Error(`Vite did not start on ${url}`);
}

const shots = [];
async function saveShot(page, name) {
  await page.waitForTimeout(220);
  const outPath = path.join(OUT_DIR, name);
  await page.screenshot({ path: outPath });
  if (DL_DIR) await fs.copyFile(outPath, path.join(DL_DIR, name));
  shots.push(name);
  console.error('shot:', name);
}

async function assertNoHorizontalOverflow(page, label) {
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
  assert.ok(overflow <= 1, `${label}: horizontal overflow ${overflow}px`);
}

function trackErrors(page, bucket) {
  page.on('pageerror', (e) => {
    console.error('PAGEERROR:', e.stack || e.message);
    bucket.push(`pageerror: ${e.message}`);
  });
  page.on('console', (m) => {
    if (m.type() === 'error') {
      console.error('CONSOLE.ERROR:', m.text());
      bucket.push(`console.error: ${m.text()}`);
    }
  });
}

const errors = [];
try {
  await waitServer(BASE);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });

  try {
    // ---- 1. New Session AgentPicker: Desktop Light & Dark + MRU + 23 items search/grouping ----
    const page = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(page, errors);

    await page.goto(`${BASE}?scene=new-session&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await page.evaluate(() => {
      localStorage.setItem('agent-mru', JSON.stringify(['claude', 'codex', 'acp:copilot', 'cursor']));
    });
    await page.reload({ waitUntil: 'networkidle' });
    await page.locator('.ns-chip[aria-haspopup="dialog"]').first().click();
    await page.waitForSelector('[data-agent-picker]');
    assert.equal(await page.locator('[data-agent-picker] .ap-search-bar input').count(), 1, 'Search bar shows when > 6 items');
    assert.ok((await page.locator('[data-agent-picker] .ap-item').count()) >= 14, 'Installed AI + Custom ACP + Workspace items rendered');
    await assertNoHorizontalOverflow(page, 'new-session desktop light');
    await saveShot(page, '01-new-session-picker-desktop-light.png');

    // Search filters by custom ACP slug
    const searchInput = page.locator('[data-agent-picker] .ap-search-bar input');
    await searchInput.fill('copilot');
    await page.waitForTimeout(100);
    assert.equal(await page.locator('[data-agent-picker] .ap-item').count(), 1, 'Fuzzy search matches GitHub Copilot');
    // [m1] Pressing Enter while focused on a non-footer button (.ap-search-clear) must execute that button instead of selecting an agent
    const clearBtn = page.locator('[data-agent-picker] .ap-search-clear');
    await clearBtn.focus();
    await page.keyboard.press('Enter');
    await page.waitForTimeout(80);
    assert.equal(await page.locator('[data-agent-picker]').count(), 1, 'Enter on clear-search button must NOT hijack and select/close AgentPicker');
    assert.equal(await searchInput.inputValue(), '', 'Enter on clear-search button clears the search input');
    // Re-enter query and verify IME composition Escape does NOT close picker
    await searchInput.fill('copilot');
    await page.waitForTimeout(80);
    await page.evaluate(() => {
      const ev = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
      Object.defineProperty(ev, 'keyCode', { value: 229 });
      Object.defineProperty(ev, 'isComposing', { value: true });
      document.activeElement?.dispatchEvent(ev);
    });
    assert.equal(await page.locator('[data-agent-picker]').count(), 1, 'IME Escape (keyCode 229) must not close AgentPicker');
    // Normal Escape closes picker
    await page.keyboard.press('Escape');
    await page.waitForSelector('[data-agent-picker]', { state: 'detached' });

    // Dark desktop shot
    await page.goto(`${BASE}?scene=new-session&theme=dark&lang=zh`, { waitUntil: 'networkidle' });
    await page.locator('.ns-chip[aria-haspopup="dialog"]').first().click();
    await page.waitForSelector('[data-agent-picker]');
    await assertNoHorizontalOverflow(page, 'new-session desktop dark');
    await saveShot(page, '02-new-session-picker-desktop-dark.png');
    await page.close();

    // ---- 2. Mobile 390x844 & Landscape 667x375 Bottom Sheet ----
    const mobPage = await browser.newPage({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, hasTouch: true, locale: 'zh-CN' });
    trackErrors(mobPage, errors);
    await mobPage.goto(`${BASE}?scene=new-session&theme=dark&lang=zh`, { waitUntil: 'networkidle' });
    await mobPage.evaluate(() => localStorage.setItem('agent-mru', JSON.stringify(['claude', 'codex', 'acp:copilot', 'cursor'])));
    await mobPage.reload({ waitUntil: 'networkidle' });
    await mobPage.locator('.ns-chip[aria-haspopup="dialog"]').first().click();
    await mobPage.waitForSelector('[data-agent-picker].ap-sheet');
    const sheetBox = await mobPage.locator('[data-agent-picker].ap-sheet').boundingBox();
    assert.ok(sheetBox && sheetBox.y >= 0 && sheetBox.y + sheetBox.height <= 845, `Mobile sheet within viewport: ${JSON.stringify(sheetBox)}`);
    await assertNoHorizontalOverflow(mobPage, 'new-session mobile 390x844');
    await saveShot(mobPage, '03-new-session-picker-mobile-sheet.png');

    await mobPage.setViewportSize({ width: 667, height: 375 });
    await mobPage.waitForTimeout(200);
    const landBox = await mobPage.locator('[data-agent-picker].ap-sheet').boundingBox();
    assert.ok(landBox && landBox.y >= 40 && landBox.y + landBox.height <= 376, `Landscape sheet unclipped: ${JSON.stringify(landBox)}`);
    await assertNoHorizontalOverflow(mobPage, 'new-session landscape 667x375');
    await saveShot(mobPage, '04-new-session-picker-landscape-sheet.png');
    await mobPage.close();

    // ---- 3. ReviewLaunchDialog Narrow (920x760) + Nested Escape / Backdrop / useBack LIFO ----
    const revPage = await browser.newPage({ viewport: { width: 920, height: 760 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(revPage, errors);
    await revPage.goto(`${BASE}?scene=review&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await revPage.waitForSelector('.wp-review-modal .ap-trigger');
    assert.equal(await revPage.locator('.wp-review-tools').count(), 0, 'Button wall .wp-review-tools must be removed');
    await revPage.locator('.wp-review-modal .ap-trigger').click();
    await revPage.waitForSelector('[data-agent-picker]');
    await assertNoHorizontalOverflow(revPage, 'review modal 920x760');
    await saveShot(revPage, '05-review-modal-desktop-narrow.png');

    // Escape closes ONLY AgentPicker, keeping ReviewLaunchDialog open
    await revPage.keyboard.press('Escape');
    await revPage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    assert.equal(await revPage.locator('.wp-review-modal').count(), 1, 'Escape on AgentPicker must keep ReviewLaunchDialog open');

    // Reopen and click backdrop scrim -> closes ONLY AgentPicker
    await revPage.locator('.wp-review-modal .ap-trigger').click();
    await revPage.waitForSelector('[data-agent-picker]');
    await revPage.locator('.ap-scrim').click({ position: { x: 10, y: 10 } });
    await revPage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    assert.equal(await revPage.locator('.wp-review-modal').count(), 1, 'Backdrop click on AgentPicker must keep ReviewLaunchDialog open');

    // useBack LIFO: 1st back closes AgentPicker & restores focus to trigger; 2nd back closes ReviewLaunchDialog
    await revPage.locator('.wp-review-modal .ap-trigger').click();
    await revPage.waitForSelector('[data-agent-picker]');
    await revPage.evaluate(() => window.__HANDLE_BACK__());
    await revPage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    assert.equal(await revPage.locator('.wp-review-modal').count(), 1, '1st useBack closes AgentPicker only');
    assert.equal(
      await revPage.evaluate(() => document.activeElement?.classList.contains('ap-trigger')),
      true,
      '1st useBack restores focus to AgentPicker trigger',
    );
    await revPage.evaluate(() => window.__HANDLE_BACK__());
    await revPage.waitForSelector('.wp-review-modal', { state: 'detached' });
    await revPage.close();

    // ---- 4. SideChatsMenu -> AgentPicker WKWebView body-focus alignment + handedOffRef ----
    const sidePage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(sidePage, errors);
    await sidePage.goto(`${BASE}?scene=sidechat&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    // Simulate WKWebView where clicking a button leaves activeElement === document.body
    await sidePage.evaluate(() => {
      document.querySelector('.head-side-btn')?.addEventListener(
        'mousedown',
        (e) => {
          e.preventDefault();
          if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
        },
        { once: true },
      );
    });
    await sidePage.locator('.head-side-btn').click();
    await sidePage.waitForSelector('.side-chats-menu .scm-other-agents-btn');
    await sidePage.locator('.scm-other-agents-btn').click();
    await sidePage.waitForSelector('[data-agent-picker]');
    const trigBox = await sidePage.locator('.head-side-btn').boundingBox();
    const popBox = await sidePage.locator('[data-agent-picker]').boundingBox();
    assert.ok(
      trigBox && popBox && Math.abs((popBox.x + popBox.width) - (trigBox.x + trigBox.width)) <= 16,
      `WKWebView right-alignment check failed: trigger=${JSON.stringify(trigBox)} picker=${JSON.stringify(popBox)}`,
    );
    await saveShot(sidePage, '06-sidechat-menu-and-picker.png');
    await sidePage.keyboard.press('Escape');
    await sidePage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    assert.equal(
      await sidePage.evaluate(() => document.activeElement?.classList.contains('head-side-btn')),
      true,
      'Closing handed-off AgentPicker restores focus to .head-side-btn',
    );
    await sidePage.close();

    // ---- 5. HostToolsSection Desktop & Mobile + Saved Override Float + No-Jump Typing + Search-Through ----
    const toolsPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(toolsPage, errors);
    await toolsPage.goto(`${BASE}?scene=host-tools&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await toolsPage.waitForSelector('.ss-tool-rail .ss-tool-item');
    // goose is uninstalled but has a saved override -> must float in main group even while uninstalled disclosure is closed
    assert.equal(await toolsPage.locator('.ss-tool-rail .ss-tool-item', { hasText: 'Goose CLI' }).count(), 1, 'Uninstalled tool with saved override must float into primary group');
    // Uninstalled disclosure shows remaining 6 uninstalled tools (amp, devin, aider, cline, windsurf, pi)
    const disclosure = toolsPage.locator('.arl-disclosure');
    assert.equal(await disclosure.count(), 1, 'Uninstalled disclosure present');
    await assertNoHorizontalOverflow(toolsPage, 'host-tools desktop');
    await saveShot(toolsPage, '07-host-tools-desktop.png');

    // Search-through finds hidden uninstalled tool "Windsurf CLI", clearing restores folded state
    const railSearch = toolsPage.locator('.arl-search input');
    await railSearch.fill('windsurf');
    await toolsPage.waitForTimeout(100);
    assert.equal(await toolsPage.locator('.ss-tool-rail .ss-tool-item', { hasText: 'Windsurf CLI' }).count(), 1, 'Search penetrates collapsed uninstalled section');
    // Escape in non-empty rail search clears search without exiting SettingsSpace
    await toolsPage.keyboard.press('Escape');
    await toolsPage.waitForTimeout(100);
    assert.equal(await railSearch.inputValue(), '', 'Escape clears rail search');
    assert.equal(await toolsPage.locator('[data-testid="settings-view-kind"]').textContent(), 'settings', 'Clearing search via Escape must NOT exit settings');

    // Expand uninstalled, select Amp Code, type in extraArgs -> must NOT jump out of uninstalled group before saving!
    await disclosure.click();
    await toolsPage.locator('.ss-tool-rail .ss-tool-item', { hasText: 'Amp Code' }).click();
    const extraArgsInput = toolsPage.locator('.ss-studio input.ss-inp').nth(1);
    await extraArgsInput.fill('--debug');
    await toolsPage.waitForTimeout(100);
    // Collapse disclosure: Amp Code should still belong to uninstalled group since override is unsaved
    await disclosure.click();
    assert.equal(await toolsPage.locator('.ss-tool-rail .ss-tool-item', { hasText: 'Amp Code' }).count(), 0, 'Typing unsaved extraArgs must not jump tool into primary group');

    // Mobile 390px HostTools + active SettingsSidebarPane Escape guard verification
    await toolsPage.setViewportSize({ width: 390, height: 844 });
    await toolsPage.waitForTimeout(200);
    await toolsPage.locator('.arl-mobile-trigger').click();
    await toolsPage.waitForSelector('[data-agent-picker].ap-sheet');
    await assertNoHorizontalOverflow(toolsPage, 'host-tools mobile');
    await saveShot(toolsPage, '08-host-tools-mobile.png');
    // Escape while AgentPicker sheet is open closes ONLY the sheet and keeps SettingsSpace active
    await toolsPage.keyboard.press('Escape');
    await toolsPage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    assert.equal(await toolsPage.locator('[data-testid="settings-view-kind"]').textContent(), 'settings', 'Escape closing AgentPicker sheet must NOT exit SettingsSpace');
    // Blur any input and press Escape again with no picker open -> proves SettingsSidebarPane Escape listener really IS active!
    await toolsPage.evaluate(() => {
      if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
    });
    await toolsPage.keyboard.press('Escape');
    await toolsPage.waitForTimeout(100);
    assert.notEqual(await toolsPage.locator('[data-testid="settings-view-kind"]').textContent(), 'settings', 'Bare Escape with active SettingsSidebarPane leaves settings (proving listener is registered)');
    await toolsPage.close();

    // ---- 6. AccountManagerModal Desktop & Mobile (Dark) + [M1] One-Shot Reveal + Search Esc/IME + ProviderAuth Mobile ----
    const accPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(accPage, errors);
    await accPage.goto(`${BASE}?scene=accounts&theme=dark&lang=zh`, { waitUntil: 'networkidle' });
    await accPage.waitForSelector('.modal.acc2 .acc2-rail');
    // Pi Agent is uninstalled but has 1 managed account -> must float into primary group
    assert.equal(await accPage.locator('.modal.acc2 .acc2-ti', { hasText: 'Pi Agent' }).count(), 1, 'Uninstalled tool with account must float into primary group');
    await assertNoHorizontalOverflow(accPage, 'accounts desktop dark');
    await saveShot(accPage, '09-accounts-desktop.png');

    // Search Escape clears text without closing AccountManagerModal; IME Escape does not even clear text
    const accSearch = accPage.locator('.modal.acc2 .arl-search input');
    await accSearch.fill('windsurf');
    await accPage.waitForTimeout(80);
    assert.equal(await accPage.locator('.modal.acc2 .acc2-ti', { hasText: 'Windsurf CLI' }).count(), 1, 'Account rail search penetrates uninstalled section');
    await accPage.evaluate(() => {
      const ev = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
      Object.defineProperty(ev, 'keyCode', { value: 229 });
      Object.defineProperty(ev, 'isComposing', { value: true });
      document.activeElement?.dispatchEvent(ev);
    });
    assert.equal(await accSearch.inputValue(), 'windsurf', 'IME Escape must not clear account rail search');
    await accPage.keyboard.press('Escape');
    assert.equal(await accSearch.inputValue(), '', 'Normal Escape clears account rail search');
    assert.equal(await accPage.locator('.modal.acc2').count(), 1, 'Clearing search via Escape must NOT close AccountManagerModal');

    // Mobile 390px AccountManagerModal (standard accounts mode + ProviderAuth OpenCode mode)
    await accPage.setViewportSize({ width: 390, height: 844 });
    await accPage.waitForTimeout(200);
    assert.equal(await accPage.locator('.modal.acc2 .acc2-host-btn').count(), 1, 'Exactly one host switcher button in DOM (no desktop/mobile duplicate)');
    assert.equal(await accPage.locator('.modal.acc2 .arl-mobile-action.icon-only').count(), 1, 'Standard accounts mode shows topbar import icon on mobile');
    await accPage.locator('.arl-mobile-trigger').click();
    await accPage.waitForSelector('[data-agent-picker].ap-sheet');
    await assertNoHorizontalOverflow(accPage, 'accounts mobile dark');
    await saveShot(accPage, '10-accounts-mobile.png');
    // Switch to OpenCode (real authMode: 'providerAuth') -> topbar hides duplicate import icon, sheet footer exposes it!
    await accPage.locator('[data-agent-picker] .ap-item', { hasText: 'OpenCode' }).click();
    await accPage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    await accPage.waitForTimeout(200);
    assert.equal(await accPage.locator('.modal.acc2 .arl-mobile-action.icon-only').count(), 0, 'ProviderAuth mode must hide duplicate topbar import icon on 390px mobile');
    await accPage.locator('.arl-mobile-trigger').click();
    await accPage.waitForSelector('[data-agent-picker].ap-sheet .ap-footer-btn');
    assert.ok((await accPage.locator('[data-agent-picker].ap-sheet .ap-footer-btn').count()) >= 1, 'ProviderAuth mobile sheet must expose import action in footer');
    await accPage.keyboard.press('Escape');
    await accPage.waitForSelector('[data-agent-picker]', { state: 'detached' });

    // [M1] Explicit initialTool targeting an uninstalled agent auto-expands once, then respects manual collapse across re-renders
    await accPage.setViewportSize({ width: 1440, height: 900 });
    await accPage.goto(`${BASE}?scene=accounts&theme=dark&lang=zh&initialTool=goose`, { waitUntil: 'networkidle' });
    await accPage.waitForSelector('.modal.acc2 .arl-disclosure');
    assert.equal(await accPage.locator('.modal.acc2 .arl-disclosure').getAttribute('aria-expanded'), 'true', 'initialTool in uninstalled group auto-expands disclosure on open');
    assert.equal(await accPage.locator('.modal.acc2 .acc2-ti', { hasText: 'Goose CLI' }).count(), 1, 'Targeted uninstalled Goose CLI is visible');
    // Manually collapse the uninstalled disclosure, then switch tool to trigger parent re-renders
    await accPage.locator('.modal.acc2 .arl-disclosure').click();
    assert.equal(await accPage.locator('.modal.acc2 .arl-disclosure').getAttribute('aria-expanded'), 'false', 'User can manually collapse uninstalled disclosure');
    await accPage.locator('.modal.acc2 .acc2-ti', { hasText: 'Claude Code' }).click();
    await accPage.waitForTimeout(150);
    assert.equal(await accPage.locator('.modal.acc2 .arl-disclosure').getAttribute('aria-expanded'), 'false', 'Subsequent parent re-renders must NOT re-expand manually collapsed disclosure');
    assert.equal(await accPage.locator('.modal.acc2 .acc2-ti', { hasText: 'Goose CLI' }).count(), 0, 'Collapsed uninstalled tool stays hidden after parent re-render');
    await accPage.close();

    // ---- 7. McpSettingsCard + AgentMultiSelect (v2 + v1 supportsPerAcp=false) ----
    const mcpPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(mcpPage, errors);
    await mcpPage.goto(`${BASE}?scene=mcp&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await mcpPage.waitForSelector('.ams-sum .ams-sum-more');
    assert.ok((await mcpPage.locator('.ams-sum .ams-sum-more').count()) >= 1, 'MCP row summarizes >3 scopes with +N pill');
    // Open editor modal on first MCP server
    await mcpPage.locator('.ss-row', { hasText: 'postgres-readonly' }).locator('button.btn.small').first().click();
    await mcpPage.waitForSelector('.ams-wrap');
    await assertNoHorizontalOverflow(mcpPage, 'mcp editor v2');
    await saveShot(mcpPage, '11-mcp-multiselect-and-row.png');

    // Search Escape isolation inside McpEditorModal
    const mcpSearch = mcpPage.locator('.ams-search input');
    await mcpSearch.fill('copilot');
    await mcpPage.evaluate(() => {
      const ev = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
      Object.defineProperty(ev, 'keyCode', { value: 229 });
      Object.defineProperty(ev, 'isComposing', { value: true });
      document.activeElement?.dispatchEvent(ev);
    });
    assert.equal(await mcpSearch.inputValue(), 'copilot', 'IME Escape must not clear MCP search');
    await mcpPage.keyboard.press('Escape');
    assert.equal(await mcpSearch.inputValue(), '', 'Escape clears MCP search without closing McpEditorModal');
    assert.equal(await mcpPage.locator('.ams-wrap').count(), 1, 'McpEditorModal remains open after clearing search');

    // v1 supportsPerAcp === false strict check
    await mcpPage.goto(`${BASE}?scene=mcp&v1=1&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await mcpPage.locator('.mcp-server-row button.btn.small').first().click();
    await mcpPage.waitForSelector('.ams-wrap');
    assert.equal(
      await mcpPage.locator('[data-ams-custom-group] [data-scope^="acp:"]').count(),
      0,
      'supportsPerAcp === false must NOT render per-ACP chips in custom group',
    );
    assert.equal(
      await mcpPage.locator('[data-ams-custom-group] [data-scope="acp"]').count(),
      1,
      'supportsPerAcp === false must still render wildcard "acp" chip in custom group',
    );
    // Click "Select installed" -> selects the 3 installed v1 built-in MCP agents (Claude Code, Codex, Cursor) and NEVER acp:<slug>
    await mcpPage.locator('[data-ams-select-installed]').click();
    const activeChipTexts = await mcpPage.locator('.ams-wrap .ui-chip.active').allInnerTexts();
    assert.equal(activeChipTexts.length, 3, `v1 Select installed must select exactly 3 installed built-in agents, got: ${JSON.stringify(activeChipTexts)}`);
    assert.ok(activeChipTexts.some((txt) => txt.includes('Claude Code')), 'v1 Select installed includes Claude Code');
    assert.ok(activeChipTexts.some((txt) => txt.includes('Codex')), 'v1 Select installed includes Codex');
    assert.ok(activeChipTexts.some((txt) => txt.includes('Cursor')), 'v1 Select installed includes Cursor');
    assert.ok(!activeChipTexts.some((txt) => txt.includes('Copilot') || txt.includes('Kimi')), `v1 Select installed must never select acp:<slug>: ${JSON.stringify(activeChipTexts)}`);
    await mcpPage.close();

    // ---- 8. HistoryView + ContinueCliModal AgentFilterStrip ----
    const histPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(histPage, errors);
    await histPage.goto(`${BASE}?scene=history&theme=light&lang=zh&scanning=1`, { waitUntil: 'networkidle' });
    await histPage.waitForSelector('.afs-strip .afs-more-btn');
    await histPage.locator('.afs-more-btn').first().click();
    await histPage.waitForSelector('[data-agent-picker]');
    await assertNoHorizontalOverflow(histPage, 'history filter strip');
    await saveShot(histPage, '12-history-continue-cli-filter.png');
    await histPage.keyboard.press('Escape');
    // Open ContinueCliModal and verify nested AgentPicker Escape keeps ContinueCliModal open
    await histPage.locator('[data-testid="open-cli-import"]').click();
    await histPage.waitForSelector('.qm-modal .afs-more-btn');
    await histPage.locator('.qm-modal .afs-more-btn').click();
    await histPage.waitForSelector('[data-agent-picker]');
    await histPage.keyboard.press('Escape');
    await histPage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    assert.equal(await histPage.locator('.qm-modal').count(), 1, 'Escape on overflow AgentPicker must keep ContinueCliModal open');
    await histPage.close();

    // ---- 9. BrowserCopilotDrawer (360px) & NoteAiSidePane (B2 MCP filter + splitAgentId dual-write) ----
    const copPage = await browser.newPage({ viewport: { width: 920, height: 760 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(copPage, errors);
    await copPage.goto(`${BASE}?scene=copilot&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await copPage.waitForSelector('.bs-copilot-drawer .bs-copilot-cta-pick');
    await copPage.locator('.bs-copilot-drawer .bs-copilot-cta-pick').click();
    await copPage.waitForSelector('[data-agent-picker]');
    const copItems = await copPage.locator('[data-agent-picker] .ap-item').allInnerTexts();
    assert.ok(copItems.some((t) => t.includes('GitHub Copilot')), 'BrowserCopilot must include passMcpServers:true custom ACP');
    assert.ok(!copItems.some((t) => t.includes('Trae Agent')), 'BrowserCopilot must exclude passMcpServers:false custom ACP');
    await saveShot(copPage, '13-browser-copilot-narrow.png');
    // Pick GitHub Copilot -> verify session.create dual-write { agent: 'acp:copilot', tool: 'acp', acpAgentId: 'copilot' }
    await copPage.locator('[data-agent-picker] .ap-item', { hasText: 'GitHub Copilot' }).click();
    await copPage.waitForTimeout(200);
    const copCreate = await copPage.evaluate(() => window.__RPC_LOG__.find((r) => r.method === 'session.create'));
    assert.equal(copCreate?.params?.agent, 'acp:copilot', 'BrowserCopilot session.create must send agent: acp:copilot');
    assert.equal(copCreate?.params?.tool, 'acp', 'BrowserCopilot session.create must dual-write tool: acp');
    assert.equal(copCreate?.params?.acpAgentId, 'copilot', 'BrowserCopilot session.create must dual-write acpAgentId: copilot');

    // NoteAiSidePane picker -> also excludes Trae Agent, includes GitHub Copilot, and dual-writes session.create
    await copPage.evaluate(() => {
      window.__RPC_LOG__.length = 0;
    });
    await copPage.locator('.nai-pane .bs-copilot-cta-pick[aria-haspopup="dialog"]').first().click();
    await copPage.waitForSelector('[data-agent-picker]');
    const noteItems = await copPage.locator('[data-agent-picker] .ap-item').allInnerTexts();
    assert.ok(noteItems.some((t) => t.includes('GitHub Copilot')), 'NoteAiSidePane must include passMcpServers:true custom ACP');
    assert.ok(!noteItems.some((t) => t.includes('Trae Agent')), 'NoteAiSidePane must exclude passMcpServers:false custom ACP');
    await copPage.locator('[data-agent-picker] .ap-item', { hasText: 'GitHub Copilot' }).click();
    await copPage.waitForTimeout(200);
    const noteCreate = await copPage.evaluate(() =>
      window.__RPC_LOG__.find((r) => r.method === 'session.create' && r.params?.agent === 'acp:copilot'),
    );
    assert.equal(noteCreate?.params?.tool, 'acp', 'NoteAiSidePane session.create must dual-write tool: acp');
    assert.equal(noteCreate?.params?.acpAgentId, 'copilot', 'NoteAiSidePane session.create must dual-write acpAgentId: copilot');
    await copPage.close();

    // ---- 10. BotAvatarModal & Overlay Dialog + AgentPicker Escape Isolation ----
    const botPage = await browser.newPage({ viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(botPage, errors);
    await botPage.goto(`${BASE}?scene=bot-dialog&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await botPage.locator('[data-testid="open-bot-modal"]').click();
    await botPage.waitForSelector('.bot-av-modal .bot-av-meta-chip[aria-haspopup="dialog"]');
    await botPage.locator('.bot-av-modal .bot-av-meta-chip[aria-haspopup="dialog"]').click();
    await botPage.waitForSelector('[data-agent-picker]');
    await botPage.keyboard.press('Escape');
    await botPage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    assert.equal(await botPage.locator('.bot-av-modal').count(), 1, 'Escape on AgentPicker must keep BotAvatarModal open');
    await botPage.keyboard.press('Escape');
    await botPage.waitForSelector('.bot-av-modal', { state: 'detached' });

    // Overlay Dialog + AgentPicker stacked
    await botPage.locator('[data-testid="open-confirm-dialog"]').click();
    await botPage.waitForSelector('.modal-bg .modal');
    const dialogText = await botPage.locator('.modal-bg .modal').innerText();
    assert.ok(dialogText.includes('Confirm') && dialogText.includes('Underlying overlay confirm dialog'), `askConfirm dialog must render real title and message, got: ${dialogText}`);
    await botPage.evaluate(async () => {
      const mod = await import('/src/components/AgentPicker.tsx');
      mod.openAgentPicker({
        point: { clientX: 400, clientY: 200 },
        items: [{ id: 'claude', displayName: 'Claude Code', category: 'ai', custom: false, enabled: true, available: true, color: '#d97757', capabilities: {} }],
        onSelect: () => {},
      });
    });
    await botPage.waitForSelector('[data-agent-picker]');
    await botPage.keyboard.press('Escape');
    await botPage.waitForSelector('[data-agent-picker]', { state: 'detached' });
    assert.equal(await botPage.locator('.modal-bg .modal').count(), 1, 'Escape on AgentPicker must keep underlying Overlay Dialog open');
    await botPage.close();

    // ---- 11. QuotaDialog 5A Lazy Disclosure + Bounded Concurrency <= 3 + Zero-Account Fallback + Host Switch Cancel ----
    const quotaPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(quotaPage, errors);
    await quotaPage.goto(`${BASE}?scene=quota&theme=light&lang=zh&quotaDelay=120&zeroDelay=60`, { waitUntil: 'networkidle' });
    await quotaPage.waitForSelector('.modal.ov-quota .qd-other-toggle');
    await quotaPage.waitForTimeout(450);

    // Primary has 5 configured tools (claude, codex, cursor, antigravity, pi); secondary has 4 unconfigured (kiro, qoder, codebuddy, opencode)
    const secondaryInitRpcs = await quotaPage.evaluate(() =>
      window.__RPC_LOG__.filter((r) => r.method === 'agents.quotas' && ['kiro', 'qoder', 'codebuddy', 'opencode'].includes(String(r.params?.agent))).length,
    );
    assert.equal(secondaryInitRpcs, 0, 'Secondary unconfigured quota tools must fire 0 RPCs before disclosure');
    const peakInit = await quotaPage.evaluate(() => window.__QUOTA_CONCURRENCY__.peak);
    assert.ok(peakInit <= 3, `Initial quota probe concurrency exceeded 3: peak=${peakInit}`);
    // Refresh icon must NOT be disabled while secondary tools are idle
    const refreshDisabled = await quotaPage.locator('.modal.ov-quota .ov-quota-acts .icon-btn').first().isDisabled();
    assert.equal(refreshDisabled, false, 'Refresh button must not be disabled when secondary tools are idle');

    // Expand secondary disclosure -> probes 4 secondary tools with concurrency <= 3
    await quotaPage.evaluate(() => window.__RESET_QUOTA_STATS__());
    await quotaPage.locator('.modal.ov-quota .qd-other-toggle').click();
    await quotaPage.waitForTimeout(550);
    const peakSec = await quotaPage.evaluate(() => window.__QUOTA_CONCURRENCY__.peak);
    assert.ok(peakSec <= 3, `Secondary quota probe concurrency exceeded 3: peak=${peakSec}`);
    await quotaPage.evaluate(() => {
      const body = document.querySelector('.ov-quota-body');
      if (body) body.scrollTop = body.scrollHeight;
    });
    await saveShot(quotaPage, '14-quota-5a-lazy-and-zero-account.png');

    // Switch to zero-acc host (5 tools, 0 managed accounts) -> promotes 1 primary tool, hides Expand all until secondary opened!
    await quotaPage.evaluate(() => window.__SET_QUOTA_DELAY__('local', 600));
    await quotaPage.locator('.modal.ov-quota .ov-seg button').nth(1).click();
    await quotaPage.waitForTimeout(30);
    await quotaPage.locator('.modal.ov-quota .ov-seg button').nth(0).click();
    await quotaPage.waitForTimeout(30);
    await quotaPage.locator('.modal.ov-quota .ov-seg button').nth(1).click();
    await quotaPage.waitForTimeout(260);
    assert.equal(await quotaPage.locator('.modal.ov-quota .qd-tool').count(), 1, 'Zero-account host (>3 tools) promotes exactly 1 primary tool');
    assert.equal(
      await quotaPage.locator('.modal.ov-quota .ov-quota-acts button', { hasText: /全部展开|全部收起|Expand all|Collapse all/ }).count(),
      0,
      'Expand/Collapse all hidden when revealedTools.length === 1',
    );
    await quotaPage.locator('.modal.ov-quota .qd-other-toggle').click();
    await quotaPage.waitForTimeout(300);
    assert.equal(
      await quotaPage.locator('.modal.ov-quota .ov-quota-acts button', { hasText: /全部展开|全部收起|Expand all|Collapse all/ }).count(),
      1,
      'Expand/Collapse all appears once secondary tools are revealed',
    );
    // Wait for slow local RPCs to finish and verify they did not pollute Native-CLI-Box
    await quotaPage.waitForTimeout(500);
    const emailsText = await quotaPage.locator('.modal.ov-quota .ov-quota-body').innerText();
    assert.ok(!emailsText.includes('work@company.com'), 'Delayed RPC from previous host must not pollute current host DOM');
    await quotaPage.close();

    // ---- 12. StatsView Top-6 Metric Ranking + Expand Remaining + --c-other Bar Chart & Legend ----
    const statsPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(statsPage, errors);
    await statsPage.goto(`${BASE}?scene=stats&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await statsPage.waitForSelector('.stat-tiles .tile');
    assert.equal(await statsPage.locator('.stat-tiles .tile').count(), 6, 'Stats tiles cap at Top 6 by default');
    assert.equal(await statsPage.locator('.stat-tiles-toggle').count(), 1, 'Expand remaining agents toggle visible for 15 tools');
    assert.equal(await statsPage.locator('.chart-legend-other').count(), 1, 'Bar chart legend shows Other (+9) entry');
    const firstTileTokens = await statsPage.locator('.stat-tiles .tile').first().innerText();
    assert.match(firstTileTokens, /Claude Code/, 'Tokens metric ranks Claude Code #1');
    await statsPage.locator('.stat-tiles').scrollIntoViewIfNeeded();
    await statsPage.waitForTimeout(150);
    await saveShot(statsPage, '15-stats-top6-tiles-and-legend.png');

    // Switch metric to Cost -> Codex ($62.5) rises to #1
    await statsPage.locator('.page-head .seg').nth(1).locator('button').nth(2).click();
    await statsPage.waitForTimeout(100);
    const firstTileCost = await statsPage.locator('.stat-tiles .tile').first().innerText();
    assert.match(firstTileCost, /Codex/, 'Cost metric re-ranks Codex to #1');

    // Expand remaining tiles -> all 15 shown
    await statsPage.locator('.stat-tiles-toggle').click();
    assert.equal(await statsPage.locator('.stat-tiles .tile').count(), 15, 'Expanding toggle reveals all 15 tiles');
    await statsPage.close();

    // ---- 13. Overview ProjectPanel AgentBadgeStack + collectAccountStats Tooltip ----
    const ovPage = await browser.newPage({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1.5, locale: 'zh-CN' });
    trackErrors(ovPage, errors);
    await ovPage.goto(`${BASE}?scene=overview&theme=light&lang=zh`, { waitUntil: 'networkidle' });
    await ovPage.waitForSelector('.abs-stack .abs-overflow');
    assert.equal((await ovPage.locator('.abs-stack .abs-overflow').first().innerText()).trim(), '+4', '8 project tools render 4 badges + "+4"');
    const tipText = (await ovPage.locator('[data-testid="accounts-tip-preview"]').innerText()).trim();
    assert.match(tipText, /\+1/, '5 configured tools on host cap tooltip at 4 entries + "+1 more"');
    await saveShot(ovPage, '16-overview-project-badges-and-tooltip.png');
    await ovPage.close();

    assert.deepEqual(errors, [], `Unexpected errors:\n${errors.join('\n')}`);
    console.log(`PASS: agent-scale E2E (${shots.length} screenshots, 0 errors).`);
  } finally {
    await browser.close();
  }
} finally {
  if (vite.pid) {
    try {
      execFileSync('taskkill', ['/T', '/F', '/PID', String(vite.pid)], { stdio: 'ignore' });
    } catch {
      /* exited */
    }
  }
}
