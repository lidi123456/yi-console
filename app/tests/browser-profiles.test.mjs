import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  buildUniqueWebTabKey,
  buildWebTabKey,
  createPanelCdpViewRegistry,
  parseWebTab,
  resolveBareWebTabKey,
  resolveWebProfileChoice,
  shouldSkipPanelCdpOpen,
} from '../src/webTabKeys.ts';
import { browserToolName, isDesktopTool } from '../src/gatewayFold.ts';
import {
  buildCookieSyncSnapshot,
  cookieSyncKey,
  createNativeSyncTracker,
  diffChangedCookies,
  shouldAutoSyncNativeToCdp,
} from '../src/browserCookieSync.ts';

describe('File Panel web tab profile key encoding & parsing', () => {
  test('parses legacy unprofiled, file preview, AI browser, and profiled web tab keys accurately', () => {
    assert.deepEqual(parseWebTab('web:'), {
      isAi: false,
      profileId: '',
      instance: '',
      url: '',
      file: null,
    });
    assert.deepEqual(parseWebTab('web:https://example.com/app?x=1'), {
      isAi: false,
      profileId: '',
      instance: '',
      url: 'https://example.com/app?x=1',
      file: null,
    });
    assert.deepEqual(parseWebTab('web:file:/workspace/index.html'), {
      isAi: false,
      profileId: '',
      instance: '',
      url: 'file:/workspace/index.html',
      file: '/workspace/index.html',
    });
    assert.deepEqual(parseWebTab('aiweb:sess-123'), {
      isAi: true,
      profileId: '',
      instance: '',
      url: '',
      file: null,
    });
    assert.deepEqual(parseWebTab('web:@bp-a1b2c3d4e5f6:https://github.com'), {
      isAi: false,
      profileId: 'bp-a1b2c3d4e5f6',
      engine: undefined,
      instance: '',
      url: 'https://github.com',
      file: null,
    });
    assert.deepEqual(parseWebTab('web:@bp-work+cdp~t2:http://localhost:3000/dashboard'), {
      isAi: false,
      profileId: 'bp-work',
      engine: 'cdp',
      instance: 't2',
      url: 'http://localhost:3000/dashboard',
      file: null,
    });
    assert.deepEqual(parseWebTab('web:~t5:http://localhost:5173'), {
      isAi: false,
      profileId: '',
      engine: undefined,
      instance: 't5',
      url: 'http://localhost:5173',
      file: null,
    });
  });

  test('buildWebTabKey and buildUniqueWebTabKey keep file previews unprofiled and disambiguate duplicate tabs', () => {
    assert.equal(
      buildWebTabKey({ url: 'file:/repo/demo.html', profileId: 'bp-work', engine: 'cdp' }),
      'web:file:/repo/demo.html',
    );
    assert.equal(
      buildWebTabKey({ url: 'https://example.com', profileId: 'bp-work', engine: 'cdp' }),
      'web:@bp-work+cdp:https://example.com',
    );
    assert.equal(
      buildWebTabKey({ url: 'https://example.com', profileId: 'bp-work' }),
      'web:@bp-work:https://example.com',
    );

    const existing = ['web:@bp-work:https://example.com'];
    // Navigating/updating the active tab itself does not add a disambiguator
    assert.equal(
      buildUniqueWebTabKey({ url: 'https://example.com', profileId: 'bp-work' }, existing, existing[0]),
      'web:@bp-work:https://example.com',
    );
    // Opening a second tab with the same profile + URL produces a distinct web: key
    const second = buildUniqueWebTabKey({ url: 'https://example.com', profileId: 'bp-work' }, existing);
    assert.notEqual(second, existing[0]);
    assert.ok(second.startsWith('web:@bp-work~'));
    assert.equal(parseWebTab(second).profileId, 'bp-work');
    assert.equal(parseWebTab(second).url, 'https://example.com');
  });

  test('resolveWebProfileChoice respects session explicit choice, deleted fallback, and Default Profile', () => {
    const profiles = [
      { id: 'bp-personal', isDefault: false },
      { id: 'bp-work', isDefault: true },
    ];
    // No prior choice in session -> host Default Profile
    assert.equal(resolveWebProfileChoice(null, profiles), 'bp-work');
    // No Default Profile on host -> lightweight unprofiled ('')
    assert.equal(resolveWebProfileChoice(null, [{ id: 'bp-personal', isDefault: false }]), '');
    // Explicit "No Profile" choice in session overrides Default Profile
    assert.equal(resolveWebProfileChoice({ chosen: true, profileId: '' }, profiles), '');
    // Explicit named profile choice in session is preserved
    assert.equal(resolveWebProfileChoice({ chosen: true, profileId: 'bp-personal' }, profiles), 'bp-personal');
    // Deleted profile falls back to Default Profile
    assert.equal(resolveWebProfileChoice({ chosen: true, profileId: 'bp-deleted' }, profiles), 'bp-work');
  });

  test('resolveBareWebTabKey upgrades bare terminal web: links to session/default profile without touching explicit or file tabs', () => {
    assert.equal(
      resolveBareWebTabKey('web:http://localhost:3000', () => 'bp-work'),
      'web:@bp-work:http://localhost:3000',
    );
    // Explicit lightweight choice ('') keeps bare web: key
    assert.equal(
      resolveBareWebTabKey('web:http://localhost:3000', () => ''),
      'web:http://localhost:3000',
    );
    // Already-open explicit lightweight tab is focused in place rather than rewritten
    assert.equal(
      resolveBareWebTabKey('web:http://localhost:3000', () => 'bp-work', ['web:http://localhost:3000']),
      'web:http://localhost:3000',
    );
    // Static HTML file previews, AI browser tabs, and already-profiled/disambiguated keys stay untouched
    assert.equal(
      resolveBareWebTabKey('web:file:/repo/index.html', () => 'bp-work'),
      'web:file:/repo/index.html',
    );
    assert.equal(
      resolveBareWebTabKey('aiweb:sess-1', () => 'bp-work'),
      'aiweb:sess-1',
    );
    assert.equal(
      resolveBareWebTabKey('web:@bp-personal:http://localhost:3000', () => 'bp-work'),
      'web:@bp-personal:http://localhost:3000',
    );
    assert.equal(
      resolveBareWebTabKey('web:~t2:http://localhost:3000', () => 'bp-work'),
      'web:~t2:http://localhost:3000',
    );
  });
});

describe('File Panel CDP view slot registry across navigation and remounts', () => {
  test('reuses fpweb viewSid, preserves navigation state across tab switches, and cleans up with zero leaks', () => {
    let seq = 0;
    const stopped = [];
    const reg = createPanelCdpViewRegistry({
      makeSid: () => `fpweb-test-${++seq}`,
      onStop: (hostId, viewSid) => stopped.push(`${hostId}:${viewSid}`),
    });

    const tab0 = 'web:@bp-work+cdp:https://a.example';
    const sid0 = reg.acquire('remote-1', tab0, tab0);
    assert.equal(sid0, 'fpweb-test-1');
    assert.equal(reg.size(), 1);

    // Address-bar navigation updates tab key while BrowserPane keeps initial viewIdent = tab0
    const tab1 = 'web:@bp-work+cdp:https://b.example';
    reg.updateTabKey('remote-1', tab0, tab1);
    reg.recordNavState('remote-1', sid0, {
      profileId: 'bp-work',
      lastNavKey: `${sid0}|bp-work|1|https://b.example|0`,
      lastNavSeq: 1,
      lastUrl: 'https://b.example',
    });

    // User switches to a code file (unmounting BrowserPane) and back: new BrowserPane mounts with viewIdent = tab1
    const sidAfterRemount = reg.acquire('remote-1', tab1, tab1);
    assert.equal(sidAfterRemount, sid0);
    assert.equal(reg.size(), 1);
    assert.deepEqual(reg.getNavState('remote-1', sidAfterRemount), {
      profileId: 'bp-work',
      lastNavKey: `${sid0}|bp-work|1|https://b.example|0`,
      lastNavSeq: 1,
      lastUrl: 'https://b.example',
    });

    // Subsequent in-page navigation to tab2, followed by another remount, then closing tab2 stops the single slot
    const tab2 = 'web:@bp-work+cdp:https://b.example/dashboard';
    reg.updateTabKey('remote-1', tab1, tab2);
    reg.recordNavState('remote-1', sid0, { lastUrl: 'https://b.example/dashboard' });
    assert.equal(reg.acquire('remote-1', tab2, tab2), sid0);
    assert.equal(reg.size(), 1);

    reg.cleanupClosedTab('remote-1', tab2);
    assert.equal(reg.size(), 0);
    assert.deepEqual(stopped, ['remote-1:fpweb-test-1']);
  });

  test('shouldSkipPanelCdpOpen skips open on back/in-page return to previously typed URL while executing new address-bar submits', () => {
    const reg = createPanelCdpViewRegistry({ makeSid: () => 'fpweb-back-1' });
    const sid = reg.acquire('local', 'web:@bp-work+cdp:', 'web:@bp-work+cdp:');

    // 1. User submits http://localhost:3000 from blank start page (navSeq = 1): must open
    const navKey1 = `${sid}|bp-work|1|http://localhost:3000|0`;
    assert.equal(
      shouldSkipPanelCdpOpen({
        saved: reg.getNavState('local', sid),
        profileId: 'bp-work',
        navKey: navKey1,
        navSeq: 1,
        url: 'http://localhost:3000',
        retryN: 0,
      }),
      false,
    );
    reg.recordNavState('local', sid, {
      profileId: 'bp-work',
      lastNavKey: navKey1,
      lastNavSeq: 1,
      lastUrl: 'http://localhost:3000',
    });

    // 2. User clicks an in-page link to /login (navSeq = 0, browser.status updates lastUrl): must skip open
    reg.recordNavState('local', sid, { lastUrl: 'http://localhost:3000/login' });
    const navKeyLogin = `${sid}|bp-work|0|http://localhost:3000/login|0`;
    assert.equal(
      shouldSkipPanelCdpOpen({
        saved: reg.getNavState('local', sid),
        profileId: 'bp-work',
        navKey: navKeyLogin,
        navSeq: 0,
        url: 'http://localhost:3000/login',
        retryN: 0,
      }),
      true,
    );
    reg.recordNavState('local', sid, { lastNavKey: navKeyLogin });

    // 3. User clicks Back (or in-page link) returning to http://localhost:3000: even if navSeq is still 1, must skip open!
    reg.recordNavState('local', sid, { lastUrl: 'http://localhost:3000' });
    assert.equal(
      shouldSkipPanelCdpOpen({
        saved: reg.getNavState('local', sid),
        profileId: 'bp-work',
        navKey: navKey1,
        navSeq: 1,
        url: 'http://localhost:3000',
        retryN: 0,
      }),
      true,
    );

    // 4. From /login, user explicitly submits http://localhost:3000 in address bar again (navSeq bumped to 2 > lastNavSeq): must open!
    reg.recordNavState('local', sid, { lastUrl: 'http://localhost:3000/login' });
    const navKey2 = `${sid}|bp-work|2|http://localhost:3000|0`;
    assert.equal(
      shouldSkipPanelCdpOpen({
        saved: reg.getNavState('local', sid),
        profileId: 'bp-work',
        navKey: navKey2,
        navSeq: 2,
        url: 'http://localhost:3000',
        retryN: 0,
      }),
      false,
    );
  });
});

describe('yi_browser browser_profile gateway folding', () => {
  test('unwraps browser_profile and plural aliases inside browser_call', () => {
    for (const raw of ['browser_profile', 'profile', 'profiles', 'browser_profiles']) {
      const toolRow = {
        name: 'mcp__yi_browser__browser_call',
        title: 'browser_call',
        input: { action: raw, args: { action: 'use', profile: 'Work' } },
      };
      assert.equal(browserToolName(toolRow), 'browser_profile');
      assert.equal(isDesktopTool(toolRow, { kind: 'browser_use', tool: 'browser_profile' }), true);
    }
  });
});

describe('WebView2 <-> CDP cookie sync diffing and freshness guards', () => {
  test('cookieSyncKey preserves leading-dot domain vs host-only scope and partitionKey', () => {
    const hostOnly = { name: 'sid', value: '1', domain: 'github.com', path: '/' };
    const subDomain = { name: 'sid', value: '2', domain: '.github.com', path: '/' };
    const partitioned = {
      name: 'sid',
      value: '3',
      domain: 'github.com',
      path: '/',
      partitionKey: { topLevelSite: 'https://parent.example' },
    };
    assert.notEqual(cookieSyncKey(hostOnly), cookieSyncKey(subDomain));
    assert.notEqual(cookieSyncKey(hostOnly), cookieSyncKey(partitioned));
  });

  test('diffChangedCookies sends full list on initial sync and only added/updated cookies thereafter', () => {
    const initial = [
      { name: '__Host-session', value: 'v1', domain: 'app.example.com', path: '/', httpOnly: true, secure: true, sameSite: 'Strict' },
      { name: 'prefs', value: 'dark', domain: '.example.com', path: '/', httpOnly: false, secure: true, sameSite: 'Lax' },
    ];
    const first = diffChangedCookies(undefined, initial);
    assert.equal(first.changed.length, 2);

    // No changes -> empty delta (protects fresher CDP cookies from being clobbered)
    const unchanged = diffChangedCookies(first.nextSnapshot, initial);
    assert.deepEqual(unchanged.changed, []);

    // New login cookie added + existing cookie value rotated -> only those 2 are returned
    const updated = [
      initial[0],
      { ...initial[1], value: 'light' },
      { name: 'sso_tok', value: 'fresh', domain: '.sso.example.com', path: '/', httpOnly: true, secure: true, sameSite: 'None' },
    ];
    const second = diffChangedCookies(first.nextSnapshot, updated);
    assert.deepEqual(
      second.changed.map((c) => c.name),
      ['prefs', 'sso_tok'],
    );
    assert.equal(second.nextSnapshot.size, 3);
    assert.equal(buildCookieSyncSnapshot(updated).size, 3);
  });

  test('shouldAutoSyncNativeToCdp triggers on dirty, live webview, or newer disk mtime and skips otherwise', () => {
    assert.equal(
      shouldAutoSyncNativeToCdp({ isDirty: true, hasLiveWebview: false, diskMtimeMs: 0, lastSyncedMtimeMs: 0 }),
      'dirty',
    );
    assert.equal(
      shouldAutoSyncNativeToCdp({ isDirty: true, hasLiveWebview: true, diskMtimeMs: 100, lastSyncedMtimeMs: 200 }),
      'dirty',
    );
    // Live WebView2 reads directly from memory (catching SPA/XHR logins & session cookies) even when clean
    assert.equal(
      shouldAutoSyncNativeToCdp({ isDirty: false, hasLiveWebview: true, diskMtimeMs: 500, lastSyncedMtimeMs: 500 }),
      'live_webview',
    );
    assert.equal(
      shouldAutoSyncNativeToCdp({ isDirty: false, hasLiveWebview: false, diskMtimeMs: 500, lastSyncedMtimeMs: 0 }),
      'disk_newer',
    );
    assert.equal(
      shouldAutoSyncNativeToCdp({ isDirty: false, hasLiveWebview: false, diskMtimeMs: 500, lastSyncedMtimeMs: 400 }),
      'disk_newer',
    );
    assert.equal(
      shouldAutoSyncNativeToCdp({ isDirty: false, hasLiveWebview: false, diskMtimeMs: 500, lastSyncedMtimeMs: 500 }),
      'skip',
    );
    assert.equal(
      shouldAutoSyncNativeToCdp({ isDirty: false, hasLiveWebview: false, diskMtimeMs: 0, lastSyncedMtimeMs: 0 }),
      'skip',
    );
  });

  test('createNativeSyncTracker preserves newer dirtyGen during in-flight sync and aborts commits after resetEpoch', () => {
    const tracker = createNativeSyncTracker();
    const k = 'local|bp-work';

    // 1. Page load #1 marks dirty (gen=1); sync starts and captures epoch=0, readDirtyGen=1
    assert.equal(tracker.markDirty(k), 1);
    assert.equal(tracker.isDirty(k), true);
    const epoch1 = tracker.getResetEpoch(k);
    const readGen1 = tracker.getDirtyGen(k);

    // While sync #1 is awaiting RPC, page load #2 marks dirty again (gen=2)
    assert.equal(tracker.markDirty(k), 2);

    // Sync #1 finishes: commits snapshot & advances syncedDirtyGen to 1, but gen=2 MUST stay dirty!
    const snap1 = buildCookieSyncSnapshot([
      { name: 'a', value: '1', domain: 'example.com', path: '/' },
    ]);
    assert.equal(tracker.commitSync(k, { expectedEpoch: epoch1, readDirtyGen: readGen1, nextSnapshot: snap1 }), true);
    assert.equal(tracker.isDirty(k), true);
    assert.equal(tracker.getSnapshot(k)?.size, 1);

    // Sync #2 reads at gen=2 and commits cleanly -> now clean
    const readGen2 = tracker.getDirtyGen(k);
    const snap2 = buildCookieSyncSnapshot([
      { name: 'a', value: '1', domain: 'example.com', path: '/' },
      { name: 'b', value: '2', domain: 'example.com', path: '/' },
    ]);
    assert.equal(tracker.commitSync(k, { expectedEpoch: epoch1, readDirtyGen: readGen2, nextSnapshot: snap2 }), true);
    assert.equal(tracker.isDirty(k), false);

    // 2. Sync #3 starts at epoch=0; while in flight, user clears cookies / deletes container (resetEpoch -> 1)
    assert.equal(tracker.markDirty(k), 3);
    const epoch3 = tracker.getResetEpoch(k);
    const readGen3 = tracker.getDirtyGen(k);
    assert.equal(tracker.markReset(k), 1);
    assert.equal(tracker.isDirty(k), false);
    assert.equal(tracker.getSnapshot(k), undefined);

    // Stale sync #3 tries to commit -> rejected, snapshot stays undefined and isDirty stays false
    assert.equal(tracker.commitSync(k, { expectedEpoch: epoch3, readDirtyGen: readGen3, nextSnapshot: snap2 }), false);
    assert.equal(tracker.getSnapshot(k), undefined);
    assert.equal(tracker.isDirty(k), false);
  });
});
