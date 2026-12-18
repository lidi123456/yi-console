// Playwright E2E verification for the Orca-style left App Rail, host monograms, 3-way status filter,
// and Option A Home Inbox with quick Accounts / Quota / Usage actions (Desktop Dark/Light + Mobile).
import { chromium } from 'playwright';
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import path from 'node:path';

const OUT_DIR = path.resolve('out');
const DL_DIR = process.env.YI_DOWNLOAD_DIR || '';
await fs.mkdir(OUT_DIR, { recursive: true });
if (DL_DIR) await fs.mkdir(DL_DIR, { recursive: true });

const PORT = Number(process.env.YI_VITE_PORT || 4195);
const APP_DIR = process.env.YI_APP_DIR || 'D:\\agent-build\\yi-console\\app';
const BASE = `http://127.0.0.1:${PORT}/tests/sidebar-rail.html`;
const BOT_OPTION_A_PATH =
  'M9.5 3.4h5M12 3.4V6.2M7.5 6.2h9a4 4 0 0 1 4 4v5.3a4 4 0 0 1-4 4h-9a4 4 0 0 1-4-4v-5.3a4 4 0 0 1 4-4zM9.2 12.25a.6.6 0 1 0 0 1.2a.6.6 0 1 0 0-1.2M14.8 12.25a.6.6 0 1 0 0 1.2a.6.6 0 1 0 0-1.2';

async function assertBotsRailOrder(targetPage, ctx) {
  assert.equal(
    await targetPage.locator('.nav-rail-top .nav-rail-btn.is-bots').count(),
    1,
    `${ctx}: Bots button must live inside .nav-rail-top`,
  );
  assert.equal(
    await targetPage.locator('.nav-rail-scopes .nav-rail-btn.is-bots').count(),
    0,
    `${ctx}: Bots button must not remain inside .nav-rail-scopes`,
  );
  assert.equal(await targetPage.locator('.nav-rail-div').count(), 1, `${ctx}: rail must render exactly one divider`);
  assert.equal(
    await targetPage.locator('.nav-rail-top .nav-rail-div').count(),
    1,
    `${ctx}: sole divider must live inside .nav-rail-top`,
  );
  assert.equal(
    await targetPage.locator('.nav-rail-scopes .nav-rail-div').count(),
    0,
    `${ctx}: .nav-rail-scopes must not contain a second divider`,
  );
  const botPathD = await targetPage.locator('.nav-rail-top .nav-rail-btn.is-bots > svg.icon path').getAttribute('d');
  assert.equal(botPathD, BOT_OPTION_A_PATH, `${ctx}: Bots rail icon must use Option A SVG path`);

  const homeBox = await targetPage.locator('.nav-rail-top .nav-rail-btn.is-home').boundingBox();
  const notesBox = await targetPage.locator('.nav-rail-top .nav-rail-btn.is-notes').boundingBox();
  const botsBox = await targetPage.locator('.nav-rail-top .nav-rail-btn.is-bots').boundingBox();
  const divBox = await targetPage.locator('.nav-rail-top .nav-rail-div').boundingBox();
  const firstHostBox = await targetPage.locator('.nav-rail-scopes .nav-rail-btn.is-host').first().boundingBox();
  assert.ok(homeBox && notesBox && botsBox && divBox && firstHostBox, `${ctx}: rail entries must have bounding boxes`);
  assert.ok(
    homeBox.y < notesBox.y && notesBox.y < botsBox.y && botsBox.y < divBox.y && divBox.y < firstHostBox.y,
    `${ctx}: expected Home(${homeBox.y}) < Notes(${notesBox.y}) < Bots(${botsBox.y}) < divider(${divBox.y}) < firstHost(${firstHostBox.y})`,
  );
}

const vite = spawn('cmd.exe', ['/c', `npx vite --host 127.0.0.1 --port ${PORT} --strictPort`], {
  cwd: APP_DIR,
  stdio: ['ignore', 'pipe', 'pipe'],
});

async function waitServer(url, timeoutMs = 35000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      if ((await fetch(url)).ok) return;
    } catch {
      /* wait */
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`Vite did not start on ${url}`);
}

async function shot(page, name) {
  await page.waitForTimeout(180);
  const p = path.join(OUT_DIR, `${name}.png`);
  await page.screenshot({ path: p });
  if (DL_DIR) await fs.copyFile(p, path.join(DL_DIR, `${name}.png`));
  console.error('shot:', name);
}

const errors = [];
try {
  await waitServer(BASE);
  const browser = await chromium.launch({ channel: 'chrome', headless: true });
  try {
    // 1. Desktop Dark: Home Inbox + Option A non-duplicative dashboard + quick Accounts/Quota/Usage buttons
    const page = await browser.newPage({ viewport: { width: 1360, height: 840 }, deviceScaleFactor: 1.5 });
    page.on('pageerror', (e) => errors.push(`pageerror: ${e.message}`));

    await page.goto(`${BASE}?theme=dark`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.nav-rail');
    await page.waitForSelector('.inbox-sec.is-attn .inbox-row');

    // Verify 4 host monogram tiles: localized Local ("本" in zh) + PG, MS, DB (no "All" button)
    const monos = await page.locator('.nav-rail .rail-mono').allTextContents();
    assert.deepEqual(monos, ['本', 'PG', 'MS', 'DB'], 'rail must display deterministic host monograms');

    // Verify strict R1 deduplication on Overview page: left drawer titled "收件箱", quick bar hidden on Overview, no bottom hint, no duplicate host pills, 2-line repo context
    assert.equal((await page.locator('.scope-title').innerText()).trim(), '收件箱', 'left drawer should be titled Inbox');
    assert.equal(await page.locator('.inbox-quick-bar').count(), 0, 'quick bar stays hidden on Overview page to avoid duplication');
    assert.equal(await page.locator('.drawer-hint').count(), 0, 'instructional bottom hint bar should be removed');
    assert.equal(await page.locator('.ov-hosts').count(), 0, 'Overview header should not duplicate rail host pills');
    assert.ok((await page.locator('.inbox-row .inbox-row-sub').count()) >= 3, 'Inbox rows show 2-line repo/branch context');
    const inboxSearchY = (await page.locator('.side-pane-main .side-search').boundingBox()).y;

    // Verify Option A Home page does NOT duplicate the 4-column board
    assert.equal(await page.locator('.ov-board').count(), 0, 'Option A Home must not duplicate the 4-column card wall');
    assert.equal(await page.locator('.ov-triage-strip').count(), 1, 'Option A Home renders sleek triage callout banner');
    assert.equal(await page.locator('.ov-head button', { hasText: '用量统计' }).count(), 1, 'Home header has Usage shortcut');
    await shot(page, 'rail-1-home-inbox-dark');

    // Verify entering & leaving Settings keeps .nav-rail-brand stationary at 0px shift and preserves search filter
    const brandBefore = await page.locator('.nav-rail-brand').boundingBox();
    await page.locator('.side-pane-main .side-search input').fill('keep-filter');
    await page.locator('.nav-rail-settings').click();
    await page.waitForSelector('.ss-sidebar');
    await page.waitForTimeout(200);
    const brandAfter = await page.locator('.nav-rail-brand').boundingBox();
    assert.equal(Math.round(brandBefore.x), Math.round(brandAfter.x), 'rail brand X must stay 0px shifted in Settings');
    assert.equal(Math.round(brandBefore.y), Math.round(brandAfter.y), 'rail brand Y must stay 0px shifted in Settings');
    await page.locator('.nav-rail-settings.active').click();
    await page.waitForTimeout(200);
    assert.equal(await page.locator('.ss-sidebar').count(), 0, 'clicking active gear leaves Settings');
    assert.equal(await page.locator('.side-pane-main .side-search input').inputValue(), 'keep-filter', 'search filter survives Settings round-trip');
    await page.locator('.side-pane-main .side-search input').fill('');

    // Click top waiting item in Home Inbox -> right opens session with R2 triage bar while left STAYS on Inbox and reveals contextual quick bar
    await page.locator('.inbox-sec.is-attn .inbox-row').first().click();
    await page.waitForTimeout(120);
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: gpu/g-attn'), 'clicking inbox item opens its session');
    assert.equal(await page.locator('.nav-rail-btn.is-home.active').count(), 1, 'rail stays on Inbox while triaging');
    assert.equal(await page.locator('.inbox-quick-bar').count(), 1, 'contextual quick bar appears under search while viewing a session');
    const quickText = await page.locator('.inbox-quick-bar').innerText();
    assert.ok(quickText.includes('账号') && quickText.includes('额度') && quickText.includes('用量'), 'quick bar contains Accounts, Quota, Usage');
    const accClipped = await page.locator('.inbox-quick-bar button').first().locator('.truncate').evaluate((el) => el.scrollWidth > el.clientWidth);
    assert.equal(accClipped, false, 'Accounts quick button label must not truncate at default 248px width');
    assert.equal(await page.locator('.session-triage-bar').count(), 1, 'R2 contextual triage bar appears on top of triaged session');
    assert.ok((await page.locator('.session-triage-count').innerText()).includes('1 / 2'), 'triage bar displays live 1 / 2 counter');
    await shot(page, 'rail-2-home-triaging-session-dark');

    // ri-2 (review round 2): opening and closing Settings while triaging preserves triage bar and Inbox scope
    await page.locator('.nav-rail-settings').click();
    await page.waitForSelector('.ss-sidebar');
    await page.locator('.nav-rail-settings.active').click();
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.ss-sidebar').count(), 0, 'leaving Settings closes settings pane');
    assert.equal(await page.locator('.nav-rail-btn.is-home.active').count(), 1, 'leaving Settings back to triaged session preserves Inbox scope');
    assert.equal(await page.locator('.session-triage-bar').count(), 1, 'leaving Settings back to triaged session preserves SessionTriageBar');

    // Clicking Next inside right SessionTriageBar advances to next waiting session, and Back returns to Overview cleanly
    await page.locator('.session-triage-next').click();
    await page.waitForTimeout(120);
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: local/l-attn'), 'SessionTriageBar Next advances to 2nd waiting session');

    // Click Quota quick button from Home Inbox -> opens QuotaDialog even while viewing a session
    await page.locator('.inbox-quick-bar button', { hasText: '额度' }).click();
    await page.waitForSelector('.ov-quota');
    await page.keyboard.press('Escape');
    await page.waitForTimeout(100);
    assert.equal(await page.locator('.ov-quota').count(), 0, 'Escape closes QuotaDialog');

    await page.locator('.session-triage-back').click();
    await page.waitForTimeout(120);
    assert.equal(await page.locator('.session-triage-bar').count(), 0, 'Back button exits triage and hides triage bar');
    assert.equal(await page.locator('.inbox-quick-bar').count(), 0, 'Back to Overview hides duplicate Inbox quick bar');

    // ri-3 (review round 2): clicking Overview "Start triaging" opens item 1/2 (newest first, matching Inbox top row)
    await page.locator('.ov-triage-strip .ov-allow-btn').click();
    await page.waitForTimeout(120);
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: gpu/g-attn'), 'Overview Start triaging opens top Inbox waiting item');
    assert.ok((await page.locator('.session-triage-count').innerText()).includes('1 / 2'), 'Overview Start triaging starts at 1 / 2');
    await page.locator('.session-triage-back').click();
    await page.waitForTimeout(120);

    // Switch to Host PG (prod-gpu-01) from Overview via rail monogram -> right immediately switches to PG's session (not stuck on Overview!), plus 0px search jump & 3-way filter
    await page.locator('.nav-rail-btn.is-host', { hasText: 'PG' }).click();
    await page.waitForSelector('.side-status-seg');
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: gpu/g-attn'), 'switching from Overview to Host PG opens PG session instead of leaving Overview open');
    const hostSearchY = (await page.locator('.side-pane-main .side-search').boundingBox()).y;
    assert.ok(Math.abs(hostSearchY - inboxSearchY) <= 1, `search bar must stay locked at Row 2 (0px jump), inbox=${inboxSearchY} host=${hostSearchY}`);
    assert.equal(await page.locator('.side-drawer .session-row').count(), 3, 'All shows all 3 gpu sessions');
    // Pick g-run on PG, switch to Local (opens local/l-run), switch back to PG (recalls gpu/g-run!), and switch to empty host DB (opens New Session)
    await page.locator('.side-drawer .session-row', { hasText: 'FlashAttention kernel opt' }).click();
    await page.waitForTimeout(100);
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: gpu/g-run'), 'clicking row opens gpu/g-run');
    await page.locator('.nav-rail-btn.is-host', { hasText: '本' }).click();
    await page.waitForTimeout(120);
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: local/'), 'switching to Local opens a local session');
    await page.locator('.nav-rail-btn.is-host', { hasText: 'PG' }).click();
    await page.waitForTimeout(120);
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: gpu/g-run'), 'switching back to PG recalls last visited session gpu/g-run');
    await page.locator('.nav-rail-btn.is-host', { hasText: 'DB' }).click();
    await page.waitForTimeout(120);
    assert.ok((await page.locator('.main h2').innerText()).includes('View: new'), 'switching to host with 0 sessions opens New Session');
    await page.locator('.nav-rail-btn.is-host', { hasText: 'PG' }).click();
    await page.waitForSelector('.side-status-seg');
    await page.locator('.side-status-seg button', { hasText: '运行中' }).click();
    assert.equal(await page.locator('.side-drawer .session-row').count(), 2, 'Running shows chat running + live terminal');
    await page.locator('.side-status-seg button', { hasText: '待处理' }).click();
    assert.equal(await page.locator('.side-drawer .session-row').count(), 1, 'Pending shows waiting-permission session');
    await page.locator('.side-status-seg button', { hasText: '全部' }).click();

    // Hover Local monogram to verify portalled rail tooltip renders cleanly outside rail
    await page.locator('.nav-rail-btn.is-host', { hasText: '本' }).hover();
    await page.waitForSelector('.rail-tooltip');
    await shot(page, 'rail-3-host-scope-dark');

    // Rail footer only renders the Settings gear (no drawer-collapse button) and migrates legacy side-drawer-collapsed state cleanly
    assert.equal(await page.locator('.nav-rail-foot .nav-rail-btn').count(), 1, 'rail footer must render only the Settings gear button');
    assert.equal(await page.locator('.nav-rail-foot .nav-rail-btn.nav-rail-settings').count(), 1, 'sole rail footer button must be Settings gear');
    assert.equal(await page.locator('.nav-rail-btn.hide-mobile').count(), 0, 'removed drawer-collapse toggle must not exist in DOM');

    await page.evaluate(() => localStorage.setItem('side-drawer-collapsed', 'true'));
    await page.reload({ waitUntil: 'networkidle' });
    await page.waitForSelector('.nav-rail');
    await page.waitForFunction(() => localStorage.getItem('side-drawer-collapsed') === null);
    assert.equal(await page.locator('.sidebar.is-rail-only').count(), 0, 'legacy side-drawer-collapsed must not collapse sidebar after upgrade');
    const migratedBox = await page.locator('aside.sidebar').boundingBox();
    assert.ok(migratedBox && migratedBox.width > 200, `sidebar must stay expanded after legacy key migration, got ${migratedBox?.width}`);
    assert.equal(await page.locator('.nav-rail-foot .nav-rail-btn').count(), 1, 'rail footer remains Settings-only after reload');
    assert.equal(await page.locator('.nav-rail-foot .nav-rail-btn.nav-rail-settings').count(), 1, 'sole rail footer button remains Settings gear after reload');

    // ri-0: Leaving Settings directly via a Host rail click keeps the clicked host scope (does not bounce back)
    await page.locator('.nav-rail-btn.is-home').click();
    await page.waitForSelector('.inbox-sec.is-attn');
    await page.locator('.nav-rail-settings').click();
    await page.waitForSelector('.ss-sidebar');
    await page.locator('.nav-rail-btn.is-host', { hasText: 'PG' }).click();
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.ss-sidebar').count(), 0, 'ri-0: clicking Host rail leaves Settings');
    assert.equal(await page.locator('.nav-rail-btn.is-host.active', { hasText: 'PG' }).count(), 1, 'ri-0: PG host stays active after leaving Settings');
    assert.equal(await page.locator('.side-status-seg').count(), 1, 'ri-0: PG host drawer stays visible after leaving Settings');

    // Notes owns the secondary sidebar slot: entering Notes ALWAYS collapses .sidebar to 52px rail-only (no Inbox drawer next to Notes!),
    // Settings round-trips expand then restore 52px rail-only, and clicking a Host expands drawer with single active indicator
    await page.locator('.nav-rail-top .nav-rail-btn.is-notes').click();
    await page.waitForTimeout(150);
    const notesRailBox = await page.locator('aside.sidebar').boundingBox();
    assert.equal(Math.round(notesRailBox.width), 52, 'Notes view must automatically collapse app sidebar to 52px rail-only (no duplicate Inbox drawer)');
    assert.equal(await page.locator('.sidebar.is-rail-only').count(), 1, 'Notes view applies .sidebar.is-rail-only');
    assert.equal(await page.locator('.nav-rail-btn.active').count(), 1, 'Notes rail button is the sole active button');
    assert.equal(await page.locator('.nav-rail-foot .nav-rail-btn').count(), 1, 'Notes rail footer keeps only Settings gear');

    // Notes -> Settings expands SettingsSidebarPane; leaving Settings returns to Notes 52px auto-rail
    await page.locator('.nav-rail-settings').click();
    await page.waitForSelector('.ss-sidebar');
    await page.waitForTimeout(200);
    assert.equal(await page.locator('.sidebar.is-rail-only').count(), 0, 'entering Settings from Notes expands secondary drawer');
    const settingsFromNotesBox = await page.locator('aside.sidebar').boundingBox();
    assert.ok(settingsFromNotesBox && settingsFromNotesBox.width > 200, `Settings opened from Notes must expand sidebar, got ${settingsFromNotesBox?.width}`);
    assert.equal(await page.locator('.nav-rail-settings.active').count(), 1, 'Settings gear is active while in Settings');
    await page.locator('.nav-rail-settings.active').click();
    await page.waitForTimeout(200);
    assert.equal(await page.locator('.ss-sidebar').count(), 0, 'clicking active Settings gear leaves Settings back to Notes');
    assert.equal(await page.locator('.sidebar.is-rail-only').count(), 1, 'returning to Notes from Settings restores .sidebar.is-rail-only');
    const notesReturnBox = await page.locator('aside.sidebar').boundingBox();
    assert.equal(Math.round(notesReturnBox.width), 52, 'returning to Notes from Settings restores 52px rail-only width');
    assert.equal(await page.locator('.nav-rail-btn.active').count(), 1, 'Notes rail button stays the sole active button after Settings round-trip');

    await page.locator('.nav-rail-btn.is-host', { hasText: 'PG' }).click();
    await page.waitForTimeout(150);
    const expandedBox = await page.locator('aside.sidebar').boundingBox();
    assert.ok(expandedBox.width > 200, `clicking Host from Notes must expand drawer, got ${expandedBox.width}`);
    assert.equal(await page.locator('.nav-rail-btn.active').count(), 1, 'rail must have only one active button (no dual highlight)');
    assert.equal(await page.locator('.nav-rail-btn.is-host.active', { hasText: 'PG' }).count(), 1, 'Host PG is the sole active rail button');
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: gpu/'), 'clicking Host PG from Notes opens PG session on right');

    // ri-2 (Cmd+K / external nav from Home) & ri-3 (uncapped recent search alongside active) & ri-5 (side chat Next rotation) & ri-6 (autoResumePaused badge) & ri-7 (QuotaDialog hostId + disconnect reset)
    await page.locator('.nav-rail-btn.is-home').click();
    await page.waitForSelector('.inbox-sec.is-attn');
    // External session navigation (like Command Palette) from Home syncs rail to target host
    await page.evaluate(() => window.__RAIL_TEST__.navigate({ kind: 'session', hostId: 'mac', sessionId: 'm-idle' }));
    await page.waitForTimeout(120);
    assert.equal(await page.locator('.nav-rail-btn.is-host.active', { hasText: 'MS' }).count(), 1, 'ri-2: external session nav from Home syncs rail to target host');
    assert.equal(await page.locator('.session-triage-bar').count(), 0, 'non-triage session navigation must NOT display triage bar');

    // Return to Home and inject: 10 older idle sessions (ri-3), waiting side chat (ri-5), and autoResumePaused session (ri-6)
    await page.locator('.nav-rail-btn.is-home').click();
    await page.waitForSelector('.inbox-sec.is-attn');
    await page.evaluate(() => {
      const t = window.__RAIL_TEST__;
      const now = Date.now();
      const extraIdle = Array.from({ length: 10 }, (_, i) => ({
        ...t.sessions.local[3],
        id: `idle-extra-${i}`,
        title: i === 9 ? 'Target alpha-older-idle' : `Filler idle ${i}`,
        updatedAt: now - (3000 + i * 100) * 1000,
      }));
      const sideAttn = {
        ...t.sessions.local[0],
        id: 'l-side-attn',
        parentId: 'l-idle',
        sideChat: true,
        title: 'Side chat alpha-side-review',
        pendingPermissions: 1,
        status: 'waiting-permission',
        updatedAt: now - 1000,
      };
      const pausedSess = {
        ...t.sessions.local[3],
        id: 'l-paused',
        title: 'Paused alpha-auto-resume',
        status: 'idle',
        pendingPermissions: 0,
        autoResumePaused: { reason: 'rate-limit', at: now - 2000 },
        updatedAt: now - 5000,
      };
      t.setState({
        sessions: {
          ...t.sessions,
          local: [...t.sessions.local, sideAttn, pausedSess, ...extraIdle],
        },
      });
    });
    await page.waitForTimeout(150);

    // ri-6: autoResumePaused session renders .row-paused badge in Needs You
    assert.equal(await page.locator('.inbox-sec.is-attn .row-paused').count(), 1, 'ri-6: autoResumePaused session must display paused badge in Inbox');

    // ri-3: search matches both active items and 10th idle session simultaneously
    await page.locator('.side-pane-main .side-search input').fill('alpha');
    await page.waitForTimeout(120);
    assert.ok(await page.locator('.inbox-sec.is-attn .inbox-row', { hasText: 'Side chat alpha-side-review' }).count() >= 1, 'ri-3: search shows matching active item');
    assert.equal(await page.locator('.inbox-row', { hasText: 'Target alpha-older-idle' }).count(), 1, 'ri-3: search shows matching 10th idle session alongside active hits');
    await page.locator('.side-pane-main .side-search input').fill('');
    await page.waitForTimeout(120);

    // ri-5: clicking side chat highlights it and Next advances to next waiting item without looping
    const sideRow = page.locator('.inbox-sec.is-attn .inbox-row', { hasText: 'Side chat alpha-side-review' });
    await sideRow.click();
    await page.waitForTimeout(120);
    assert.equal(await sideRow.evaluate((el) => el.classList.contains('active')), true, 'ri-5: clicked side chat row must appear active');
    await page.locator('.inbox-next-btn').click();
    await page.waitForTimeout(120);
    assert.ok((await page.locator('.main h2').innerText()).includes('Session: local/l-paused'), 'ri-5: Next button advances past side chat to next waiting item');

    // ri-7: openQuotaDialog honors hostId and resets open state on disconnect/reconnect
    await page.evaluate(() => window.__RAIL_TEST__.openQuotaDialog('gpu'));
    await page.waitForSelector('.ov-quota');
    const selectedTab = await page.locator('.ov-quota [role="tab"][aria-selected="true"]').innerText();
    assert.equal(selectedTab.trim(), 'prod-gpu-01', 'ri-7: openQuotaDialog(hostId) must pre-select requested host');
    await page.evaluate(() => {
      const t = window.__RAIL_TEST__;
      t.setState({ hosts: t.hosts.map((h) => ({ ...h, status: { status: 'disconnected' } })) });
    });
    await page.waitForTimeout(120);
    assert.equal(await page.locator('.ov-quota').count(), 0, 'ri-7: QuotaDialog closes when all hosts disconnect');
    await page.evaluate(() => {
      const t = window.__RAIL_TEST__;
      t.setState({ hosts: t.hosts });
    });
    await page.waitForTimeout(120);
    assert.equal(await page.locator('.ov-quota').count(), 0, 'ri-7: QuotaDialog stays closed after reconnect');

    // ri-2 (Cold start async host load): mounts with empty hosts on view=new, then loads hosts -> switches from Home to first host
    await page.goto(`${BASE}?theme=dark&coldStart=1`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.nav-rail');
    assert.equal(await page.locator('.nav-rail-btn.is-home.active').count(), 1, 'ri-2 cold start: starts on Home while hosts empty');
    await page.evaluate(() => {
      const t = window.__RAIL_TEST__;
      t.setState({ hosts: t.hosts, sessions: t.sessions });
    });
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.nav-rail-btn.is-host.active', { hasText: '本' }).count(), 1, 'ri-2 cold start: resolves to first host once hosts load');
    await page.evaluate(() => {
      window.__RAIL_TEST__.replaceView({ kind: 'session', hostId: 'gpu', sessionId: 'g-run' });
    });
    await page.waitForTimeout(150);
    assert.equal(await page.locator('.nav-rail-btn.is-host.active', { hasText: 'PG' }).count(), 1, 'ri-2 cold start: tryRestoreLastSession syncs rail to restored session host');

    // 2. Desktop Light theme verification
    await page.goto(`${BASE}?theme=light`, { waitUntil: 'networkidle' });
    await page.waitForSelector('.inbox-sec.is-attn');
    await shot(page, 'rail-4-home-inbox-light');
    await page.locator('.nav-rail-btn.is-host', { hasText: '本' }).click();
    await page.waitForSelector('.side-status-seg');
    await shot(page, 'rail-5-host-scope-light');
    await page.close();

    // 2b. Single-slot Host Rail & Bots Spinner showcase + assertions (Light & Dark + 2x closeup)
    async function verifyAllRailStates(theme, fullShot, closeShot) {
      const p = await browser.newPage({ viewport: { width: 1360, height: 840 }, deviceScaleFactor: 2 });
      p.on('pageerror', (e) => errors.push(`${theme} states pageerror: ${e.message}`));
      await p.goto(`${BASE}?theme=${theme}`, { waitUntil: 'networkidle' });
      await p.waitForSelector('.nav-rail');

      await p.evaluate(async () => {
        const t = window.__RAIL_TEST__;
        const now = Date.now();
        const baseHello = t.hosts[0].status.hello;
        const baseS = t.sessions.local[3]; // idle seen session template
        const allHosts = [
          { config: { id: 'local', name: 'Local', kind: 'local', autoConnect: true, installService: true, relayShare: true }, status: { status: 'connected', hello: baseHello } },
          { config: { id: 'gcp', name: 'gcp-e2-50g', kind: 'ssh', ssh: { host: '136.115.1.10', port: 22, user: 'gcpadmin', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' }, autoConnect: true, installService: true, relayShare: true }, status: { status: 'connected', hello: { ...baseHello, hostName: 'gcp-e2-50g' } } },
          { config: { id: 'au', name: 'aws-us', kind: 'ssh', ssh: { host: '10.0.4.2', port: 22, user: 'dev', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' }, autoConnect: true, installService: true, relayShare: true }, status: { status: 'connected', hello: { ...baseHello, hostName: 'aws-us' } } },
          { config: { id: 'gpu', name: 'prod-gpu-01', kind: 'ssh', ssh: { host: '10.0.2.15', port: 22, user: 'root', auth: 'agent', keyPath: '', keyText: '', passphrase: '', password: '', jumpHostId: '' }, autoConnect: true, installService: true, relayShare: true }, status: { status: 'connected', hello: { ...baseHello, hostName: 'prod-gpu-01' } } },
          { config: { id: 'term', name: 'term-box', kind: 'ssh', autoConnect: true, installService: true, relayShare: true }, status: { status: 'connected', hello: { ...baseHello, hostName: 'term-box' } } },
          { config: { id: 'dev', name: 'dev-box', kind: 'ssh', autoConnect: false, installService: true, relayShare: true }, status: { status: 'disconnected' } },
          { config: { id: 'conn', name: 'cn-node', kind: 'ssh', autoConnect: true, installService: true, relayShare: true }, status: { status: 'connecting' } },
          { config: { id: 'err', name: 'eu-relay', kind: 'relay', autoConnect: true, installService: true, relayShare: true }, status: { status: 'error', error: 'Connection timed out' } },
        ];
        const allSessions = {
          local: [{ ...baseS, id: 's-idle', title: 'Calm idle session', status: 'idle', updatedAt: now - 600_000, turn: { startedAt: now - 700_000, endedAt: now - 600_000 } }],
          gcp: [
            { ...t.sessions.local[1], id: 'ge-run', title: '扫描 macOS 与 Windows 兼容', status: 'running', updatedAt: now - 5_000 },
            { ...baseS, id: 'ge-unread', title: '调研 Bot 头像美化方案', status: 'idle', updatedAt: now - 30_000, turn: { startedAt: now - 60_000, endedAt: now - 30_000 } },
            { ...baseS, id: 'ge-idle', title: '左侧导航栏双列 UI 优化', status: 'idle', updatedAt: now - 120_000, turn: { startedAt: now - 150_000, endedAt: now - 120_000 } },
          ],
          au: [
            { ...baseS, id: 'au-unread', title: '夜间回归测试报告', status: 'idle', updatedAt: now - 20_000, turn: { startedAt: now - 40_000, endedAt: now - 20_000 } },
          ],
          gpu: [
            { ...t.sessions.gpu[0], id: 'pg-attn-1', title: 'Eval benchmark harness', status: 'waiting-permission', pendingPermissions: 1, updatedAt: now - 10_000 },
            { ...t.sessions.gpu[0], id: 'pg-attn-2', title: 'CUDA kernel memory audit', status: 'waiting-permission', pendingPermissions: 1, updatedAt: now - 15_000 },
            { ...t.sessions.gpu[1], id: 'pg-run', title: 'FlashAttention kernel opt', status: 'running', updatedAt: now - 20_000 },
          ],
          term: [
            { ...t.sessions.gpu[2], id: 'tb-shell', title: 'htop live shell', tool: 'shell', mode: 'terminal', status: 'running', updatedAt: now - 10_000 },
          ],
          dev: [],
          conn: [],
          err: [],
        };
        t.markSeen([
          { hostId: 'local', sessionId: 's-idle', endedAt: now - 600_000 },
          { hostId: 'gcp', sessionId: 'ge-idle', endedAt: now - 120_000 },
        ]);
        t.markUnread('au', 'au-unread', now - 20_000);
        t.markUnread('gcp', 'ge-unread', now - 30_000);
        t.setState({ hosts: allHosts, sessions: allSessions });
        await t.setMockBots({
          local: [
            {
              config: { id: 'ops-bot', name: 'OpsBot', tool: 'claude', cwd: '/repo', enabled: true },
              session: null,
              tasks: [{ id: 't1', botId: 'ops-bot', host: 'local', state: 'working', title: 'Deploy staging', eventIds: [], threads: [], cwd: '/repo', workspace: '/repo', spec: {}, hold: false, manual: false, createdAt: now - 10_000 }],
              interactions: [],
              attention: [],
              suggestions: [],
            },
          ],
        });
      });
      await p.waitForTimeout(180);

      // Select GE so the running host is active in the showcase screenshot
      await p.locator('.nav-rail-btn.is-host', { hasText: 'GE' }).click();
      await p.waitForTimeout(180);

      // Zero legacy bottom-right connection dots anywhere in the rail
      assert.equal(await p.locator('.rail-dot').count(), 0, `${theme}: legacy .rail-dot must be completely removed`);
      assert.equal(await p.locator('.rail-run-dot').count(), 0, `${theme}: legacy .rail-run-dot must be replaced`);

      // Verify exact single-slot state for every host tile
      const hostBtn = (mono) => p.locator('.nav-rail-btn.is-host', { hasText: mono });
      for (const m of ['本', 'GE', 'AU', 'PG', 'TB', 'DB', 'CN', 'ER']) {
        assert.equal(await hostBtn(m).count(), 1, `${theme}: rail must render host tile ${m}`);
      }
      // 本 (connected idle): colored, zero indicators
      assert.equal(await hostBtn('本').locator('.rail-mono.is-off').count(), 0, `${theme}: connected idle host must not be grayed out`);
      assert.equal(await hostBtn('本').locator('.rail-badge, .rail-spin-badge, .rail-unread-dot').count(), 0, `${theme}: connected idle host has zero dots/badges`);

      // GE (connected running + unread -> running spinner wins)
      assert.equal(await hostBtn('GE').locator('.rail-spin-badge:not(.is-muted) .status-spin svg').count(), 1, `${theme}: running host displays cobalt loading spinner`);
      assert.equal(await hostBtn('GE').locator('.rail-unread-dot, .rail-badge').count(), 0, `${theme}: running host displays single indicator only`);

      // AU (connected unread -> blue dot)
      assert.equal(await hostBtn('AU').locator('.rail-unread-dot').count(), 1, `${theme}: unread host displays blue dot`);
      assert.equal(await hostBtn('AU').locator('.rail-spin-badge, .rail-badge').count(), 0, `${theme}: unread host displays single indicator only`);

      // PG (connected 2 attn + running -> amber number 2 wins)
      assert.equal((await hostBtn('PG').locator('.rail-badge-attn').innerText()).trim(), '2', `${theme}: attention host displays yellow count 2`);
      assert.equal(await hostBtn('PG').locator('.rail-spin-badge, .rail-unread-dot').count(), 0, `${theme}: attention host displays single indicator only`);

      // TB (connected live terminal only -> calm, zero spinner)
      assert.equal(await hostBtn('TB').locator('.rail-spin-badge, .rail-unread-dot, .rail-badge').count(), 0, `${theme}: live-terminal-only host must not spin`);

      // DB (disconnected -> gray dashed, zero indicators)
      assert.equal(await hostBtn('DB').locator('.rail-mono.is-off').count(), 1, `${theme}: disconnected host is grayed out`);
      assert.equal(await hostBtn('DB').locator('.rail-badge, .rail-spin-badge, .rail-unread-dot').count(), 0, `${theme}: disconnected host has zero indicators`);

      // CN (connecting -> gray dashed + muted loading spinner)
      assert.equal(await hostBtn('CN').locator('.rail-mono.is-off').count(), 1, `${theme}: connecting host is grayed out`);
      assert.equal(await hostBtn('CN').locator('.rail-spin-badge.is-muted .status-spin svg').count(), 1, `${theme}: connecting host shows muted loading spinner`);

      // ER (error -> gray dashed + red ! badge)
      assert.equal(await hostBtn('ER').locator('.rail-mono.is-off').count(), 1, `${theme}: error host is grayed out`);
      assert.equal((await hostBtn('ER').locator('.rail-badge-err').innerText()).trim(), '!', `${theme}: error host shows red ! badge`);

      // Bots rail button: directly below Notes in .nav-rail-top, single divider, Option A icon, running task shows cobalt spinner
      await assertBotsRailOrder(p, `${theme} running bots`);
      assert.equal(await p.locator('.nav-rail-btn.is-bots .rail-spin-badge .status-spin svg').count(), 1, `${theme}: running Bots icon displays cobalt loading spinner`);

      // Capture full-window and 2x closeup rail screenshots
      await shot(p, fullShot);
      const closePath = path.join(OUT_DIR, `${closeShot}.png`);
      await p.screenshot({ path: closePath, clip: { x: 0, y: 0, width: 320, height: 640 } });
      if (DL_DIR) await fs.copyFile(closePath, path.join(DL_DIR, `${closeShot}.png`));
      console.error('shot:', closeShot);

      // Verify Bots attention priority overrides Bots spinner
      await p.evaluate(async () => {
        const t = window.__RAIL_TEST__;
        const now = Date.now();
        await t.setMockBots({
          local: [
            {
              config: { id: 'ops-bot', name: 'OpsBot', tool: 'claude', cwd: '/repo', enabled: true },
              session: null,
              tasks: [{ id: 't1', botId: 'ops-bot', host: 'local', state: 'working', title: 'Deploy staging', eventIds: [], threads: [], cwd: '/repo', workspace: '/repo', spec: {}, hold: false, manual: false, createdAt: now - 10_000 }],
              interactions: [{ id: 'i1', botId: 'ops-bot', kind: 'confirm', state: 'pending', title: 'Approve', summary: 'Approve deploy', createdAt: now - 5_000 }],
              attention: [],
              suggestions: [],
            },
          ],
        });
      });
      await p.waitForTimeout(150);
      assert.equal((await p.locator('.nav-rail-btn.is-bots .rail-badge-attn').innerText()).trim(), '1', `${theme}: Bots attention pill overrides spinner`);
      assert.equal(await p.locator('.nav-rail-btn.is-bots .rail-spin-badge').count(), 0);

      // Verify empty Bot list still keeps Bots directly under Notes with zero badges/spinners
      await p.evaluate(async () => {
        await window.__RAIL_TEST__.setMockBots({ local: [] });
      });
      await p.waitForTimeout(150);
      await assertBotsRailOrder(p, `${theme} empty bot list`);
      assert.equal(
        await p.locator('.nav-rail-top .nav-rail-btn.is-bots .rail-badge, .nav-rail-top .nav-rail-btn.is-bots .rail-spin-badge').count(),
        0,
        `${theme}: empty bot list renders zero badges or spinners`,
      );

      // Verify no Bot hosts removes Bots button while preserving exactly one divider above hosts
      await p.evaluate(async () => {
        await window.__RAIL_TEST__.setMockBots({});
      });
      await p.waitForTimeout(150);
      assert.equal(await p.locator('.nav-rail-btn.is-bots').count(), 0, `${theme}: no Bot hosts hides Bots rail entry`);
      assert.equal(await p.locator('.nav-rail-div').count(), 1, `${theme}: no Bot hosts keeps exactly one divider`);
      assert.equal(await p.locator('.nav-rail-top .nav-rail-div').count(), 1, `${theme}: sole divider remains inside .nav-rail-top`);
      const homeNoBots = await p.locator('.nav-rail-top .nav-rail-btn.is-home').boundingBox();
      const notesNoBots = await p.locator('.nav-rail-top .nav-rail-btn.is-notes').boundingBox();
      const divNoBots = await p.locator('.nav-rail-top .nav-rail-div').boundingBox();
      const hostNoBots = await p.locator('.nav-rail-scopes .nav-rail-btn.is-host').first().boundingBox();
      assert.ok(
        homeNoBots && notesNoBots && divNoBots && hostNoBots && homeNoBots.y < notesNoBots.y && notesNoBots.y < divNoBots.y && divNoBots.y < hostNoBots.y,
        `${theme}: no Bot hosts preserves Home < Notes < divider < firstHost ordering`,
      );
      await p.close();
    }

    await verifyAllRailStates('light', 'rail-7-host-states-light', 'rail-9-host-rail-closeup-light');
    await verifyAllRailStates('dark', 'rail-8-host-states-dark', 'rail-10-host-rail-closeup-dark');

    // 3. Mobile dual-column drawer (390x844) + ri-4 active indicator + mobile Inbox stay-open switch
    const mob = await browser.newPage({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2 });
    mob.on('pageerror', (e) => errors.push(`mob pageerror: ${e.message}`));
    await mob.goto(`${BASE}?theme=dark`, { waitUntil: 'networkidle' });
    await mob.locator('.mobile-bar .icon-btn').click();
    await mob.waitForSelector('.sidebar.open');
    assert.equal(await mob.locator('.nav-rail-btn.hide-mobile').count(), 0, 'removed drawer-collapse toggle must not exist in mobile DOM');
    assert.equal(await mob.locator('.nav-rail-foot .nav-rail-btn').count(), 1, 'mobile rail footer must only render Settings gear');
    assert.equal(await mob.locator('.nav-rail-foot .nav-rail-btn.nav-rail-settings').count(), 1, 'sole mobile rail footer button must be Settings gear');
    assert.equal(await mob.locator('.side-pane-main .kbd-btn.hide-mobile').isVisible(), false, 'desktop kbd shortcut chip must stay hidden on mobile');
    // Before Bot hosts load (hasBotHosts === false): no Bots rail entry and strictly one divider
    assert.equal(await mob.locator('.nav-rail-btn.is-bots').count(), 0, 'mobile rail hides Bots when hasBotHosts is false');
    assert.equal(await mob.locator('.nav-rail-div').count(), 1, 'mobile rail keeps exactly one divider when hasBotHosts is false');
    await mob.locator('.nav-rail-btn.is-host', { hasText: 'PG' }).click();
    await mob.waitForTimeout(120);
    const mobIndLeft = await mob.locator('.nav-rail-btn.is-host.active').evaluate((el) => {
      const rect = el.getBoundingClientRect();
      const beforeLeft = parseFloat(getComputedStyle(el, '::before').left);
      return rect.left + beforeLeft;
    });
    assert.ok(mobIndLeft >= -0.5, `ri-4: mobile active rail indicator must not be clipped off-left, got x=${mobIndLeft}`);
    // Tapping Inbox rail icon while on a Host inside the open mobile drawer switches to Inbox WITHOUT closing drawer
    await mob.locator('.nav-rail-btn.is-home').click();
    await mob.waitForTimeout(120);
    assert.equal(await mob.locator('.sidebar.open').count(), 1, 'mobile drawer must stay open when switching from Host back to Inbox');
    assert.equal((await mob.locator('.scope-title').innerText()).trim(), '收件箱', 'mobile drawer switched cleanly to Inbox');

    // Inject Bot hosts on mobile: verify Home < Notes < Bots < divider < firstHost, active indicator unclipped, drawer stays open on click
    await mob.evaluate(async () => {
      const now = Date.now();
      await window.__RAIL_TEST__.setMockBots({
        local: [
          {
            config: { id: 'ops-bot', name: 'OpsBot', tool: 'claude', cwd: '/repo', enabled: true },
            session: null,
            tasks: [{ id: 't1', botId: 'ops-bot', host: 'local', state: 'working', title: 'Deploy staging', eventIds: [], threads: [], cwd: '/repo', workspace: '/repo', spec: {}, hold: false, manual: false, createdAt: now - 10_000 }],
            interactions: [],
            attention: [],
            suggestions: [],
          },
        ],
      });
    });
    await mob.waitForTimeout(150);
    await assertBotsRailOrder(mob, 'mobile');
    await mob.locator('.nav-rail-top .nav-rail-btn.is-bots').click();
    await mob.waitForTimeout(120);
    assert.equal(await mob.locator('.sidebar.open').count(), 1, 'mobile drawer must stay open when switching to Bots');
    assert.equal(await mob.locator('.nav-rail-top .nav-rail-btn.is-bots.active').count(), 1, 'mobile Bots rail button becomes active');
    const mobBotsIndLeft = await mob.locator('.nav-rail-top .nav-rail-btn.is-bots.active').evaluate((el) => {
      const rect = el.getBoundingClientRect();
      const beforeLeft = parseFloat(getComputedStyle(el, '::before').left);
      return rect.left + beforeLeft;
    });
    assert.ok(mobBotsIndLeft >= -0.5, `mobile active Bots rail indicator must not be clipped off-left, got x=${mobBotsIndLeft}`);
    await shot(mob, 'rail-6-mobile-drawer-dark');
    await mob.close();

    // 4. Custom sidebar ordering & direct drag-and-drop (no grip handle, workspace-scoped, immune to updatedAt)
    const ord = await browser.newPage({ viewport: { width: 1360, height: 840 }, deviceScaleFactor: 1.5 });
    ord.on('pageerror', (e) => errors.push(`order pageerror: ${e.message}`));
    await ord.goto(`${BASE}?theme=dark`, { waitUntil: 'networkidle' });
    await ord.locator('.nav-rail-btn.is-host', { hasText: '本' }).click();
    await ord.waitForSelector('.dir-group');

    const getDirNames = () =>
      ord.locator('.dir-group:not(.web-group) .project-toggle .truncate').allTextContents();
    const getYiItems = () =>
      ord
        .locator('.dir-group', { hasText: 'yi-console' })
        .locator('.session-row .session-title')
        .allTextContents();
    const openViewSortMenu = async () => {
      await ord.locator('.scope-acts button[title*="列表与排序"]').click();
      await ord.waitForSelector('.ctx-menu');
    };

    // Default mode is By Directory + Recent Activity (exact pre-upgrade behavior; zero dragging).
    assert.deepEqual(await getDirNames(), ['yi-console', 'api-gateway'], 'default dir order follows max(updatedAt) DESC');
    assert.deepEqual(
      await getYiItems(),
      ['Sidebar rail redesign', 'CSS token dark parity audit', 'Fix WebSocket reconnect'],
      'default session order follows updatedAt DESC with wt-group at topmost member',
    );
    assert.equal(
      await ord.locator('.dir-group .session-row').first().getAttribute('draggable'),
      null,
      'recent-activity mode disables row dragging by default',
    );
    assert.equal(
      await ord.locator('.dir-group .project-toggle').first().getAttribute('draggable'),
      null,
      'recent-activity mode disables directory dragging by default',
    );

    // Activity spike in Recent Activity mode dynamically moves active directory & session to the top.
    await ord.evaluate(() => {
      const t = window.__RAIL_TEST__;
      const base = Date.now();
      t.setState({
        sessions: {
          ...t.sessions,
          local: t.sessions.local.map((s) => {
            if (s.id === 'l-idle') return { ...s, updatedAt: base + 50_000 };
            if (s.id === 'l-attn') return { ...s, updatedAt: base + 40_000 };
            return s;
          }),
        },
      });
    });
    await ord.waitForTimeout(150);
    assert.deepEqual(
      await getDirNames(),
      ['api-gateway', 'yi-console'],
      'recent-activity mode moves newly active api-gateway directory to top',
    );
    assert.deepEqual(
      await getYiItems(),
      ['Fix WebSocket reconnect', 'Sidebar rail redesign', 'CSS token dark parity audit'],
      'recent-activity mode moves newly active session above wt-group',
    );

    // Pinned section also obeys Recent Activity mode (sorted by updatedAt DESC, non-draggable).
    const yiDir = ord.locator('.dir-group', { hasText: 'yi-console' });
    const apiDir = ord.locator('.dir-group', { hasText: 'api-gateway' });
    await yiDir.locator('.session-row-wrap', { hasText: 'Fix WebSocket reconnect' }).hover();
    await yiDir.locator('.session-row-wrap', { hasText: 'Fix WebSocket reconnect' }).locator('.row-act').first().click();
    await ord.waitForTimeout(100);
    await apiDir.locator('.session-row-wrap', { hasText: 'Rate limiter load tests' }).hover();
    await apiDir.locator('.session-row-wrap', { hasText: 'Rate limiter load tests' }).locator('.row-act').first().click();
    await ord.waitForTimeout(100);

    const pinnedSec = ord.locator('.project', { hasText: '置顶' }).first();
    const getPinnedTitles = async () =>
      (await pinnedSec.locator('.session-row .session-title').allTextContents()).map((x) => x.split(' · ')[0].trim());
    assert.deepEqual(
      await getPinnedTitles(),
      ['Rate limiter load tests', 'Fix WebSocket reconnect'],
      'pinned section sorts by updatedAt DESC in recent-activity mode',
    );
    assert.equal(
      await pinnedSec.locator('.session-row').first().getAttribute('draggable'),
      null,
      'pinned rows are non-draggable in recent-activity mode',
    );
    // Activity spike on Fix WebSocket reconnect reorders Pinned dynamically in recent-activity mode.
    await ord.evaluate(() => {
      const t = window.__RAIL_TEST__;
      const bump = Date.now() + 80_000;
      t.setState((prev) => ({
        sessions: {
          ...prev.sessions,
          local: prev.sessions.local.map((s) => (s.id === 'l-attn' ? { ...s, updatedAt: bump } : s)),
        },
      }));
    });
    await ord.waitForTimeout(120);
    assert.deepEqual(
      await getPinnedTitles(),
      ['Fix WebSocket reconnect', 'Rate limiter load tests'],
      'pinned section dynamically updates on activity in recent-activity mode',
    );

    // Unpin both and make api-gateway newest so first switch to Fixed Order proves zero-jump snapshot freeze.
    for (const title of ['Fix WebSocket reconnect', 'Rate limiter load tests']) {
      const wrap = ord.locator('.session-row-wrap', { hasText: title }).first();
      await wrap.hover();
      await wrap.locator('.row-act.on').click();
      await ord.waitForTimeout(80);
    }
    await ord.evaluate(() => {
      const t = window.__RAIL_TEST__;
      const bump = Date.now() + 90_000;
      t.setState((prev) => ({
        sessions: {
          ...prev.sessions,
          local: prev.sessions.local.map((s) => (s.id === 'l-idle' ? { ...s, updatedAt: bump } : s)),
        },
      }));
    });
    await ord.waitForTimeout(120);
    assert.deepEqual(await getDirNames(), ['api-gateway', 'yi-console']);

    // Switch to Fixed Order via View & Sort menu: initial snapshot freezes current recent order with zero jump!
    await openViewSortMenu();
    await ord.locator('.ctx-menu button', { hasText: '固定顺序（可拖拽）' }).click();
    await ord.waitForTimeout(150);
    assert.deepEqual(
      await getDirNames(),
      ['api-gateway', 'yi-console'],
      'first switch to Fixed Order freezes current recent-activity directory order without jumping',
    );
    assert.deepEqual(
      await getYiItems(),
      ['Fix WebSocket reconnect', 'Sidebar rail redesign', 'CSS token dark parity audit'],
      'first switch to Fixed Order freezes current recent-activity session order without jumping',
    );

    // Activity spike in Fixed Order must NOT move directories or sessions.
    await ord.evaluate(() => {
      const t = window.__RAIL_TEST__;
      const bump = Date.now() + 200_000;
      t.setState((prev) => ({
        sessions: {
          ...prev.sessions,
          local: prev.sessions.local.map((s) => (s.id === 'l-rev' ? { ...s, updatedAt: bump } : s)),
        },
      }));
    });
    await ord.waitForTimeout(150);
    assert.deepEqual(await getDirNames(), ['api-gateway', 'yi-console'], 'activity update must not jump directory order in Fixed Order');
    assert.deepEqual(
      await getYiItems(),
      ['Fix WebSocket reconnect', 'Sidebar rail redesign', 'CSS token dark parity audit'],
      'activity update must not jump session order in Fixed Order',
    );

    async function html5Drag(srcLocator, dstLocator, pos = 'before') {
      const srcBox = await srcLocator.boundingBox();
      const dstBox = await dstLocator.boundingBox();
      assert.ok(srcBox && dstBox, 'drag elements must have bounding boxes');
      const clientY = pos === 'before' ? dstBox.y + 4 : dstBox.y + dstBox.height - 4;
      const clientX = dstBox.x + dstBox.width / 2;
      await srcLocator.evaluate((el) => {
        const dt = new DataTransfer();
        window.__TEST_DT__ = dt;
        el.dispatchEvent(new DragEvent('dragstart', { bubbles: true, cancelable: true, dataTransfer: dt }));
      });
      await dstLocator.evaluate(
        (el, { cx, cy }) => {
          const dt = window.__TEST_DT__;
          el.dispatchEvent(new DragEvent('dragover', { bubbles: true, cancelable: true, dataTransfer: dt, clientX: cx, clientY: cy }));
          el.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer: dt, clientX: cx, clientY: cy }));
        },
        { cx: clientX, cy: clientY },
      );
      await srcLocator.evaluate((el) => {
        const dt = window.__TEST_DT__;
        el.dispatchEvent(new DragEvent('dragend', { bubbles: true, cancelable: true, dataTransfer: dt }));
        delete window.__TEST_DT__;
      });
      await ord.waitForTimeout(120);
    }

    // Drag wt-group card before Fix WebSocket reconnect inside yi-console (no grip handle).
    await html5Drag(
      yiDir.locator('.wt-group-toggle'),
      yiDir.locator('.session-row', { hasText: 'Fix WebSocket reconnect' }),
      'before',
    );
    assert.deepEqual(
      await getYiItems(),
      ['Sidebar rail redesign', 'CSS token dark parity audit', 'Fix WebSocket reconnect'],
      'dragging wt-group before session row reorders them inside directory',
    );

    // Drag inside wt-group: swap CSS token dark parity audit before Sidebar rail redesign.
    await html5Drag(
      yiDir.locator('.wt-group .session-row', { hasText: 'CSS token dark parity audit' }),
      yiDir.locator('.wt-group .session-row', { hasText: 'Sidebar rail redesign' }),
      'before',
    );
    assert.deepEqual(
      await getYiItems(),
      ['CSS token dark parity audit', 'Sidebar rail redesign', 'Fix WebSocket reconnect'],
      'dragging inside wt-group reorders branch members without moving card',
    );

    // Cross-directory drag (yi-console session onto api-gateway session) must be rejected.
    await html5Drag(
      yiDir.locator('.session-row', { hasText: 'Fix WebSocket reconnect' }),
      apiDir.locator('.session-row', { hasText: 'Rate limiter load tests' }),
      'before',
    );
    assert.deepEqual(
      await getYiItems(),
      ['CSS token dark parity audit', 'Sidebar rail redesign', 'Fix WebSocket reconnect'],
      'cross-directory drop must be ignored and keep workspace order intact',
    );

    // Drag directory header yi-console before api-gateway.
    await html5Drag(yiDir.locator('.project-toggle'), apiDir, 'before');
    assert.deepEqual(await getDirNames(), ['yi-console', 'api-gateway'], 'dragging directory header reorders directories');
    await shot(ord, 'rail-11-custom-order-dark');

    // Pin two sessions and switch to Flat List while staying in Fixed Order: BOTH Pinned and Flat rows are draggable!
    await yiDir.locator('.session-row-wrap', { hasText: 'Fix WebSocket reconnect' }).hover();
    await yiDir.locator('.session-row-wrap', { hasText: 'Fix WebSocket reconnect' }).locator('.row-act').first().click();
    await ord.waitForTimeout(100);
    await apiDir.locator('.session-row-wrap', { hasText: 'Rate limiter load tests' }).hover();
    await apiDir.locator('.session-row-wrap', { hasText: 'Rate limiter load tests' }).locator('.row-act').first().click();
    await ord.waitForTimeout(100);

    await openViewSortMenu();
    await ord.locator('.ctx-menu button', { hasText: '平铺列表' }).click();
    await ord.waitForTimeout(120);
    const pinnedRows = ord.locator('.project', { hasText: '置顶' }).first().locator('.session-row');
    assert.equal(await pinnedRows.count(), 2, 'Pinned section shows both pinned sessions in flat layout');
    assert.equal(await pinnedRows.first().getAttribute('draggable'), 'true', 'Pinned rows are draggable in Fixed Order');
    const flatRows = ord.locator('.project', { hasText: '全部会话' }).first().locator('.session-row');
    assert.equal(await flatRows.first().getAttribute('draggable'), 'true', 'Flat unpinned rows are draggable in Fixed Order');

    // Drag flat unpinned rows to verify flat custom ordering.
    const flatBefore = await flatRows.locator('.session-title').allTextContents();
    await html5Drag(flatRows.nth(1), flatRows.nth(0), 'before');
    assert.deepEqual(
      await flatRows.locator('.session-title').allTextContents(),
      [flatBefore[1], flatBefore[0]],
      'dragging flat unpinned rows reorders them in Fixed Order',
    );

    // Switching to Recent Activity while in Flat layout disables dragging on BOTH Pinned and Flat rows.
    await openViewSortMenu();
    await ord.locator('.ctx-menu button', { hasText: '按最近活跃排序' }).click();
    await ord.waitForTimeout(120);
    assert.equal(await pinnedRows.first().getAttribute('draggable'), null, 'Pinned rows become non-draggable in recent-activity mode');
    const recentRows = ord.locator('.project', { hasText: '最近' }).first().locator('.session-row');
    assert.equal(await recentRows.first().getAttribute('draggable'), null, 'Flat rows become non-draggable in recent-activity mode');

    // ri-3: Switch back to By Directory + Fixed Order and assert saved custom order is restored without re-snapshotting.
    const revBeforeReturn = await ord.evaluate(() => window.__RAIL_TEST__.getMockSidebarOrder('local').rev);
    await openViewSortMenu();
    await ord.locator('.ctx-menu button', { hasText: '按目录分组' }).click();
    await ord.waitForTimeout(100);
    await openViewSortMenu();
    await ord.locator('.ctx-menu button', { hasText: '固定顺序（可拖拽）' }).click();
    await ord.waitForTimeout(120);
    assert.deepEqual(
      await getYiItems(),
      ['CSS token dark parity audit', 'Sidebar rail redesign'],
      'ri-3: switching back to Fixed Order restores manually dragged session order',
    );
    assert.equal(
      await ord.evaluate(() => window.__RAIL_TEST__.getMockSidebarOrder('local').rev),
      revBeforeReturn,
      'ri-3: switching back to Fixed Order must not re-snapshot or mutate daemon rev',
    );

    // Reset all order via View & Sort menu, then unpin both so directories show creation order cleanly.
    await openViewSortMenu();
    await ord.locator('.ctx-menu button', { hasText: '恢复按创建时间排序' }).click();
    await ord.waitForTimeout(150);
    for (const title of ['Fix WebSocket reconnect', 'Rate limiter load tests']) {
      const wrap = ord.locator('.session-row-wrap', { hasText: title }).first();
      await wrap.hover();
      await wrap.locator('.row-act.on').click();
      await ord.waitForTimeout(80);
    }
    assert.deepEqual(await getDirNames(), ['yi-console', 'api-gateway'], 'reset restores directory creation order');
    assert.deepEqual(
      await getYiItems(),
      ['Sidebar rail redesign', 'CSS token dark parity audit', 'Fix WebSocket reconnect'],
      'reset restores session creation order',
    );

    // ri-1: After an explicit reset (rev > 0, empty), toggling Recent -> Fixed must NOT re-snapshot or overwrite the reset!
    const revAfterReset = await ord.evaluate(() => window.__RAIL_TEST__.getMockSidebarOrder('local').rev);
    assert.ok(revAfterReset > 0, 'explicit reset bumps daemon rev above 0');
    await ord.evaluate(() => {
      const t = window.__RAIL_TEST__;
      const bump = Date.now() + 300_000;
      t.setState((prev) => ({
        sessions: {
          ...prev.sessions,
          local: prev.sessions.local.map((s) => (s.id === 'l-idle' ? { ...s, updatedAt: bump } : s)),
        },
      }));
    });
    await openViewSortMenu();
    await ord.locator('.ctx-menu button', { hasText: '按最近活跃排序' }).click();
    await ord.waitForTimeout(120);
    assert.deepEqual(await getDirNames(), ['api-gateway', 'yi-console'], 'recent mode shows active api-gateway first');
    await openViewSortMenu();
    await ord.locator('.ctx-menu button', { hasText: '固定顺序（可拖拽）' }).click();
    await ord.waitForTimeout(150);
    assert.deepEqual(
      await getDirNames(),
      ['yi-console', 'api-gateway'],
      'ri-1: toggling Recent -> Fixed after explicit reset keeps creation order without re-snapshotting',
    );
    assert.equal(
      await ord.evaluate(() => window.__RAIL_TEST__.getMockSidebarOrder('local').rev),
      revAfterReset,
      'ri-1: toggling Recent -> Fixed after explicit reset must not write a new snapshot rev',
    );

    // ri-6: draggable sidebar elements use non-<button> role="button" containers with -webkit-user-drag for Firefox/WebKit compatibility
    const rowTagAndDrag = await yiDir
      .locator('.session-row')
      .first()
      .evaluate((el) => ({
        tag: el.tagName,
        role: el.getAttribute('role'),
        draggable: el.getAttribute('draggable'),
        webkitDrag: getComputedStyle(el).getPropertyValue('-webkit-user-drag'),
      }));
    assert.equal(rowTagAndDrag.tag, 'DIV', 'ri-6: draggable session row must not be a native <button>');
    assert.equal(rowTagAndDrag.role, 'button', 'ri-6: draggable session row keeps button accessibility role');
    assert.equal(rowTagAndDrag.draggable, 'true', 'ri-6: connected session row is draggable in Fixed Order');
    assert.equal(rowTagAndDrag.webkitDrag, 'element', 'ri-6: draggable session row sets -webkit-user-drag: element');

    const dirTag = await yiDir.locator('.project-toggle').evaluate((el) => el.tagName);
    const wtTag = await yiDir.locator('.wt-group-toggle').evaluate((el) => el.tagName);
    assert.equal(dirTag, 'DIV', 'ri-6: draggable directory header must not be a native <button>');
    assert.equal(wtTag, 'DIV', 'ri-6: draggable worktree header must not be a native <button>');

    // ri-5: disconnecting the host disables dragging across rows and directories
    await ord.evaluate(() => {
      const t = window.__RAIL_TEST__;
      t.setState({
        hosts: t.hosts.map((h) => (h.config.id === 'local' ? { ...h, status: { status: 'disconnected' } } : h)),
      });
    });
    await ord.waitForTimeout(120);
    assert.equal(await yiDir.locator('.session-row').first().getAttribute('draggable'), null, 'ri-5: disconnected host disables session dragging');
    assert.equal(await yiDir.locator('.project-toggle').getAttribute('draggable'), null, 'ri-5: disconnected host disables directory dragging');
    assert.equal(await yiDir.locator('.wt-group-toggle').getAttribute('draggable'), null, 'ri-5: disconnected host disables worktree dragging');
    await ord.close();

    assert.equal(errors.length, 0, `Errors:\n${errors.join('\n')}`);
    console.error('SIDEBAR_RAIL_E2E_PASSED');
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
