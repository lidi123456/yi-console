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
