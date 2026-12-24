import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  buildHostMonograms,
  buildInboxBuckets,
  findTriageActiveIndex,
  hostMonogram,
  hostToneIndex,
  matchesHostStatusFilter,
  pickHostDefaultSession,
  resolveHostRailIndicator,
  resolveTriageBarState,
  summarizeHostForRail,
} from '../src/sidebarRail.ts';
import { isTurnUnseen } from '../src/sidebarStatus.ts';
import { isSideChatSession, suppressesCompletionNotice } from '../src/types.ts';

const ZERO_USAGE = {
  inputTokens: 0,
  outputTokens: 0,
  cacheReadTokens: 0,
  cacheWriteTokens: 0,
  costUsd: 0,
  credits: 0,
};

function makeSession(overrides = {}) {
  return {
    id: 's1',
    tool: 'antigravity',
    mode: 'structured',
    cwd: '/repo/yi-console',
    title: 'Sample session',
    status: 'idle',
    externalId: null,
    createdAt: 1_700_000_000_000,
    updatedAt: 1_700_000_010_000,
    lastSeq: 4,
    pendingPermissions: 0,
    usage: { ...ZERO_USAGE },
    ...overrides,
  };
}

describe('sidebarRail pure helpers', () => {
  test('hostMonogram generates concise Latin, slug, camelCase, and CJK abbreviations', () => {
    assert.equal(hostMonogram('Local', 'local'), 'LC');
    assert.equal(hostMonogram('localhost'), 'LC');
    assert.equal(hostMonogram('prod-gpu-01'), 'PG');
    assert.equal(hostMonogram('mac-studio'), 'MS');
    assert.equal(hostMonogram('gcp-e2-50g'), 'GE');
    assert.equal(hostMonogram('devBox'), 'DB');
    assert.equal(hostMonogram('dev'), 'DE');
    assert.equal(hostMonogram('x'), 'X');
    assert.equal(hostMonogram('', 'local'), 'LC');
    assert.equal(hostMonogram(''), 'H');
    assert.equal(hostMonogram('\u672c\u673a'), '\u672c');
    assert.equal(hostMonogram('\u751f\u4ea7GPU'), '\u751fG');
    assert.equal(hostMonogram('\u963f\u91cc\u4e91-1'), '\u963f1');
    assert.equal(hostMonogram('\u963f\u91cc\u4e91-2'), '\u963f2');
    assert.equal(hostMonogram('\u5317\u4eac01'), '\u53171');
  });

  test('buildHostMonograms disambiguates colliding CJK and numbered Latin host names', () => {
    const map = buildHostMonograms([
      { id: 'local', name: '\u672c\u673a', kind: 'local' },
      { id: 'bj-test', name: '\u5317\u4eac\u6d4b\u8bd5', kind: 'ssh' },
      { id: 'bj-prod', name: '\u5317\u4eac\u751f\u4ea7', kind: 'ssh' },
      { id: 'g1', name: 'prod-gpu-01', kind: 'ssh' },
      { id: 'g2', name: 'prod-gpu-02', kind: 'ssh' },
      { id: 'ms', name: 'mac-studio', kind: 'relay' },
    ]);
    assert.equal(map.get('local'), '\u672c');
    assert.equal(map.get('bj-test'), '\u5317\u6d4b');
    assert.equal(map.get('bj-prod'), '\u5317\u751f');
    assert.equal(map.get('g1'), 'P1');
    assert.equal(map.get('g2'), 'P2');
    assert.equal(map.get('ms'), 'MS');
  });

  test('hostToneIndex pins local to 0 and maps remote hosts deterministically to 1..5', () => {
    assert.equal(hostToneIndex('local', 'local'), 0);
    assert.equal(hostToneIndex('any-id', 'local'), 0);
    const t1 = hostToneIndex('prod-gpu-01', 'ssh');
    const t2 = hostToneIndex('prod-gpu-01', 'ssh');
    assert.equal(t1, t2);
    assert.ok(t1 >= 1 && t1 <= 5);
  });

  test('matchesHostStatusFilter classifies running and pending accurately', () => {
    const runningChat = makeSession({ status: 'running' });
    const liveTerm = makeSession({ tool: 'shell', mode: 'terminal', status: 'running' });
    const waitingPerm = makeSession({ status: 'waiting-permission', pendingPermissions: 1 });
    const autoResume = makeSession({ status: 'idle', autoResume: { at: 1_700_000_500_000 } });
    const unreadDone = makeSession({ status: 'idle', turn: { endedAt: 1_700_000_010_000 } });
    const idleRead = makeSession({ status: 'idle' });

    assert.equal(matchesHostStatusFilter(runningChat, 'running', { unseen: false, active: false }), true);
    assert.equal(matchesHostStatusFilter(runningChat, 'pending', { unseen: false, active: false }), false);

    assert.equal(matchesHostStatusFilter(liveTerm, 'running', { unseen: false, active: false }), true);
    assert.equal(matchesHostStatusFilter(liveTerm, 'pending', { unseen: false, active: false }), false);

    assert.equal(matchesHostStatusFilter(autoResume, 'running', { unseen: false, active: false }), true);
    assert.equal(matchesHostStatusFilter(waitingPerm, 'pending', { unseen: false, active: false }), true);
    assert.equal(matchesHostStatusFilter(waitingPerm, 'running', { unseen: false, active: false }), false);

    assert.equal(matchesHostStatusFilter(unreadDone, 'pending', { unseen: true, active: false }), true);
    assert.equal(matchesHostStatusFilter(unreadDone, 'pending', { unseen: true, active: true }), false);

    assert.equal(matchesHostStatusFilter(idleRead, 'all', { unseen: false, active: false }), true);
    assert.equal(matchesHostStatusFilter(idleRead, 'running', { unseen: false, active: false }), false);
    assert.equal(matchesHostStatusFilter(idleRead, 'pending', { unseen: false, active: false }), false);

    assert.equal(
      matchesHostStatusFilter(idleRead, 'running', { unseen: false, active: false, sideSummary: 'busy' }),
      true,
    );
    assert.equal(
      matchesHostStatusFilter(idleRead, 'pending', { unseen: false, active: false, sideSummary: 'attn' }),
      true,
    );
  });

  test('summarizeHostForRail counts attention, running, busy (excluding live terminals), unread, pending, and excludes non-host sessions', () => {
    const now = 1_700_000_100_000;
    const sessions = [
      makeSession({ id: 'a', status: 'waiting-permission', pendingPermissions: 1 }),
      makeSession({ id: 'b', status: 'running' }),
      makeSession({ id: 't', tool: 'shell', mode: 'terminal', status: 'running' }),
      makeSession({ id: 'u', status: 'idle', turn: { endedAt: now - 5000 } }),
      makeSession({ id: 'c', status: 'idle' }),
      makeSession({ id: 'c-side', parentId: 'c', sideChat: true, status: 'waiting-permission', pendingPermissions: 1 }),
      makeSession({ id: 'bot-s', bot: { botId: 'b1', role: 'bot' }, status: 'running' }),
    ];
    const sum = summarizeHostForRail('h1', sessions, {
      isUnseen: (_hid, s) => s.id === 'u',
      now,
    });
    assert.equal(sum.total, 5);
    assert.equal(sum.attn, 2);
    assert.equal(sum.running, 2, 'running includes chat running and live terminal for 3-way filter');
    assert.equal(sum.busy, 1, 'busy excludes idle live terminal so host rail spinner only spins for active chats');
    assert.equal(sum.unread, 1);
    assert.equal(sum.pending, 3);
    assert.equal(sum.summary, 'attn');
  });

  test('resolveHostRailIndicator enforces single-slot priority and connection state semantics', () => {
    const base = { total: 1, attn: 0, running: 0, busy: 0, unread: 0, pending: 0, summary: null };

    // Offline / connecting / error never leak stale session indicators
    assert.deepEqual(
      resolveHostRailIndicator('disconnected', { ...base, attn: 3, busy: 2, unread: 1 }),
      { kind: 'none' },
    );
    assert.deepEqual(
      resolveHostRailIndicator('connecting', { ...base, attn: 3, busy: 2, unread: 1 }),
      { kind: 'loading', muted: true },
    );
    assert.deepEqual(
      resolveHostRailIndicator('error', { ...base, attn: 3, busy: 2, unread: 1 }),
      { kind: 'error' },
    );

    // Connected priority: attn (yellow number) > busy (blue spinner) > unread (blue dot) > none (calm)
    assert.deepEqual(
      resolveHostRailIndicator('connected', { ...base, attn: 2, busy: 1, unread: 1 }),
      { kind: 'attn', count: 2 },
    );
    assert.deepEqual(
      resolveHostRailIndicator('connected', { ...base, busy: 1, unread: 1 }),
      { kind: 'loading', muted: false },
    );
    assert.deepEqual(
      resolveHostRailIndicator('connected', { ...base, running: 1, busy: 0, unread: 1 }),
      { kind: 'unread' },
      'live-terminal-only host must not spin over unread',
    );
    assert.deepEqual(
      resolveHostRailIndicator('connected', { ...base, running: 1, busy: 0, unread: 0 }),
      { kind: 'none' },
      'live-terminal-only host stays calm with zero dots',
    );
    assert.deepEqual(resolveHostRailIndicator('connected', base), { kind: 'none' });
  });

  test('rate-limited autoResume waiting sessions do not trigger host rail busy spinner or mask unread dot', () => {
    const now = 1_700_000_200_000;
    const waitMain = makeSession({ id: 'w-main', status: 'idle', autoResume: { at: now + 3_600_000 } });
    const parent = makeSession({ id: 'p-idle', status: 'idle' });
    const waitSide = makeSession({
      id: 'w-side',
      parentId: 'p-idle',
      sideChat: true,
      status: 'idle',
      autoResume: { at: now + 3_600_000 },
    });
    const unreadDone = makeSession({ id: 'u-done', status: 'idle', turn: { endedAt: now - 10_000 } });

    const sumWaitOnly = summarizeHostForRail('h1', [waitMain, parent, waitSide], { now });
    assert.equal(sumWaitOnly.running, 2, 'autoResume waits still appear under Running filter');
    assert.equal(sumWaitOnly.busy, 0, 'autoResume main and side waits must not count as actively spinning busy');
    assert.deepEqual(resolveHostRailIndicator('connected', sumWaitOnly), { kind: 'none' });

    const sumWithUnread = summarizeHostForRail('h1', [waitMain, parent, waitSide, unreadDone], {
      isUnseen: (_hid, s) => s.id === 'u-done',
      now,
    });
    assert.equal(sumWithUnread.busy, 0);
    assert.equal(sumWithUnread.unread, 1);
    assert.deepEqual(
      resolveHostRailIndicator('connected', sumWithUnread),
      { kind: 'unread' },
      'rate-limited autoResume wait must not mask a real unread blue dot on the host rail',
    );
  });

  test('buildInboxBuckets aggregates cross-host sessions and bots into needsYou, running, toReview, recent', () => {
    const now = 1_700_000_100_000;
    const hosts = [
      { id: 'local', name: 'Local', kind: 'local' },
      { id: 'gpu', name: 'prod-gpu-01', kind: 'ssh' },
    ];
    const sessionsByHost = {
      local: [
        makeSession({ id: 'l-run', status: 'running', updatedAt: now - 1000 }),
        makeSession({ id: 'l-rev', status: 'idle', turn: { endedAt: now - 2000 }, updatedAt: now - 2000 }),
        makeSession({ id: 'l-idle', status: 'idle', updatedAt: now - 5000 }),
      ],
      gpu: [
        makeSession({ id: 'g-attn', status: 'waiting-permission', pendingPermissions: 2, updatedAt: now - 500 }),
      ],
    };
    const bots = [
      {
        hostId: 'local',
        hostName: 'Local',
        hostKind: 'local',
        botId: 'ops',
        botName: 'OpsBot',
        sessionId: 'bot-sess-1',
        attnCount: 1,
        dot: 'attn',
        updatedAt: now - 100,
      },
    ];
    const buckets = buildInboxBuckets(hosts, sessionsByHost, bots, {
      isUnseen: (_hid, s) => s.id === 'l-rev',
      now,
    });
    assert.equal(buckets.needsYou.length, 2);
    assert.equal(buckets.needsYou[0].kind, 'bot');
    assert.equal(buckets.needsYou[1].kind, 'session');
    assert.equal(buckets.needsYou[1].hostMono, 'PG');
    assert.equal(buckets.running.length, 1);
    assert.equal(buckets.toReview.length, 1);
    assert.equal(buckets.recent.length, 1);
  });

  test('buildInboxBuckets excludes files/browser tools from running and honors recentLimit', () => {
    const now = 1_700_000_200_000;
    const hosts = [{ id: 'local', name: 'Local', kind: 'local' }];
    const idleList = Array.from({ length: 12 }, (_, i) =>
      makeSession({ id: `idle-${i}`, status: 'idle', updatedAt: now - (i + 1) * 1000 }),
    );
    const sessionsByHost = {
      local: [
        makeSession({ id: 'f-1', tool: 'files', status: 'running', updatedAt: now - 100 }),
        makeSession({ id: 'b-1', tool: 'browser', status: 'running', updatedAt: now - 200 }),
        ...idleList,
      ],
    };

    const capped = buildInboxBuckets(hosts, sessionsByHost, [], { now });
    assert.equal(capped.running.length, 0, 'files and browser sessions must never appear in running');
    assert.equal(capped.recent.length, 8, 'default recentLimit caps recent bucket to 8');

    const uncapped = buildInboxBuckets(hosts, sessionsByHost, [], { now, recentLimit: Infinity });
    assert.equal(uncapped.running.length, 0);
    assert.equal(uncapped.recent.length, 14, 'recentLimit: Infinity preserves all idle/files/browser sessions for search');
  });

  test('findTriageActiveIndex and resolveTriageBarState handle parent+sideChat without looping and fall back to toReview', () => {
    const now = 1_700_000_300_000;
    const hosts = [{ id: 'local', name: 'Local', kind: 'local' }];
    const parent = makeSession({
      id: 'p1',
      status: 'waiting-permission',
      pendingPermissions: 1,
      updatedAt: now - 100,
    });
    const child = makeSession({
      id: 'c1',
      parentId: 'p1',
      sideChat: true,
      status: 'waiting-permission',
      pendingPermissions: 1,
      updatedAt: now - 200,
    });
    const buckets = buildInboxBuckets(hosts, { local: [parent, child] }, [], { now });
    // Parent sorts ahead of child (index 0 = p1, index 1 = c1)
    assert.equal(buckets.needsYou[0].key, 'local::p1');
    assert.equal(buckets.needsYou[1].key, 'local::c1');

    // Opening child rewrites view.sessionId to 'p1' while activeKey is 'local::c1'
    const idxChild = findTriageActiveIndex(buckets.needsYou, {
      hostId: 'local',
      sessionId: 'p1',
      activeKey: 'local::c1',
      isActiveKeySideChat: true,
    });
    assert.equal(idxChild, 1, 'exact key match must locate side chat instead of parent');
    const stChild = resolveTriageBarState(buckets, {
      hostId: 'local',
      sessionId: 'p1',
      activeKey: 'local::c1',
      isActiveKeySideChat: true,
    });
    assert.equal(stChild.mode, 'attn');
    assert.equal(stChild.activeIdx, 1);
    assert.equal(stChild.nextItem?.key, 'local::p1', 'nextItem must advance to parent instead of looping back to child');

    // After child leaves needsYou (approved), activeKey still points to child -> must NOT falsely match parent
    const onlyParent = { needsYou: [buckets.needsYou[0]], toReview: [] };
    const stAfterApprove = resolveTriageBarState(onlyParent, {
      hostId: 'local',
      sessionId: 'p1',
      activeKey: 'local::c1',
      isActiveKeySideChat: true,
    });
    assert.equal(stAfterApprove.activeIdx, -1);
    assert.equal(stAfterApprove.nextItem?.key, 'local::p1');

    // When needsYou is empty and toReview has items, resolveTriageBarState enters review mode instead of calm
    const rev1 = makeSession({ id: 'r1', status: 'idle', turn: { endedAt: now - 500 }, updatedAt: now - 500 });
    const rev2 = makeSession({ id: 'r2', status: 'idle', turn: { endedAt: now - 900 }, updatedAt: now - 900 });
    const revBuckets = buildInboxBuckets(hosts, { local: [rev1, rev2] }, [], {
      isUnseen: () => true,
      now,
    });
    const stRev = resolveTriageBarState(revBuckets, {
      hostId: 'local',
      sessionId: 'r0',
      activeKey: 'local::r0',
    });
    assert.equal(stRev.mode, 'review');
    assert.equal(stRev.total, 2);
    assert.equal(stRev.nextItem?.key, 'local::r1');

    const stCalm = resolveTriageBarState({ needsYou: [], toReview: [] }, {
      hostId: 'local',
      sessionId: 'r0',
    });
    assert.equal(stCalm.mode, 'calm');
    assert.equal(stCalm.nextItem, undefined);
  });

  test('pickHostDefaultSession recalls remembered live session, falls back to most recent host session, and ignores bots/side chats', () => {
    const now = 1_700_000_400_000;
    const list = [
      makeSession({ id: 'older', updatedAt: now - 5000 }),
      makeSession({ id: 'newer', updatedAt: now - 1000 }),
      makeSession({ id: 'side', parentId: 'older', sideChat: true, updatedAt: now }),
      makeSession({ id: 'bot1', bot: { botId: 'b1', role: 'bot' }, updatedAt: now + 1000 }),
    ];

    assert.equal(pickHostDefaultSession(list, 'older')?.id, 'older', 'remembered live host session wins');
    assert.equal(pickHostDefaultSession(list, 'deleted-id')?.id, 'newer', 'missing remembered session falls back to newest host session');
    assert.equal(pickHostDefaultSession(list, null)?.id, 'newer', 'without remembered id picks newest host session (ignoring side chats and bots)');
    assert.equal(pickHostDefaultSession([], 'older'), null, 'empty host returns null');
  });

  test('rail drawer-collapse toggle is removed while Notes auto-rail and legacy storage cleanup remain intact', () => {
    const appDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
    const sidebarDir = path.join(appDir, 'src/components/sidebar');
    const sidebarSrc = [
      fs.readFileSync(path.join(appDir, 'src/components/Sidebar.tsx'), 'utf8'),
      ...fs
        .readdirSync(sidebarDir)
        .filter((f) => /\.(ts|tsx)$/.test(f))
        .sort()
        .map((f) => fs.readFileSync(path.join(sidebarDir, f), 'utf8')),
    ].join('\n');
    const sidebarCss = fs.readFileSync(path.join(appDir, 'src/styles/sidebar.css'), 'utf8');
    const enSidebar = JSON.parse(fs.readFileSync(path.join(appDir, 'src/locales/en/sidebar.json'), 'utf8'));
    const zhSidebar = JSON.parse(fs.readFileSync(path.join(appDir, 'src/locales/zh/sidebar.json'), 'utf8'));

    assert.equal(sidebarSrc.includes("lsGet('side-drawer-collapsed'"), false, 'Sidebar.tsx must not read legacy side-drawer-collapsed');
    assert.equal(sidebarSrc.includes("lsSet('side-drawer-collapsed'"), false, 'Sidebar.tsx must not write legacy side-drawer-collapsed');
    assert.equal(sidebarSrc.includes('drawerCollapsed'), false, 'Sidebar.tsx must not keep drawerCollapsed state');
    assert.equal(sidebarSrc.includes('toggleDrawerCollapse'), false, 'Sidebar.tsx must not keep toggleDrawerCollapse handler');
    assert.equal(sidebarSrc.includes('ensureDrawerOpen'), false, 'Sidebar.tsx must not keep ensureDrawerOpen helper');
    assert.equal(sidebarSrc.includes('expandSidebarDrawer'), false, 'Sidebar.tsx must not reference expandSidebarDrawer');
    assert.equal(sidebarSrc.includes('collapseSidebarDrawer'), false, 'Sidebar.tsx must not reference collapseSidebarDrawer');
    assert.equal(sidebarSrc.includes('nav-rail-btn hide-mobile'), false, 'Sidebar.tsx must not render removed hide-mobile rail button');

    assert.equal(sidebarSrc.includes("localStorage.removeItem('side-drawer-collapsed')"), true, 'Sidebar.tsx must purge legacy side-drawer-collapsed on mount');
    assert.equal(sidebarSrc.includes('inNotesScope'), true, 'Sidebar.tsx must preserve Notes auto-rail scope check');
    assert.equal(sidebarSrc.includes('is-rail-only'), true, 'Sidebar.tsx must preserve is-rail-only class for Notes');

    assert.equal(sidebarCss.includes('.nav-rail-btn.hide-mobile'), false, 'sidebar.css must remove dead .nav-rail-btn.hide-mobile selector');
    assert.equal(sidebarCss.includes('.sidebar.is-rail-only'), true, 'sidebar.css must preserve .sidebar.is-rail-only rules for Notes');
    assert.equal(sidebarCss.includes('.nav-rail-foot'), true, 'sidebar.css must preserve .nav-rail-foot layout rules');

    assert.equal('expandSidebarDrawer' in enSidebar, false, 'en/sidebar.json must remove expandSidebarDrawer');
    assert.equal('collapseSidebarDrawer' in enSidebar, false, 'en/sidebar.json must remove collapseSidebarDrawer');
    assert.equal('expandSidebarDrawer' in zhSidebar, false, 'zh/sidebar.json must remove expandSidebarDrawer');
    assert.equal('collapseSidebarDrawer' in zhSidebar, false, 'zh/sidebar.json must remove collapseSidebarDrawer');
  });

  test('Bots rail entry stays below Notes above single divider and Icon.tsx preserves Option A bot path', () => {
    const appDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
    const sidebarSrc = fs.readFileSync(path.join(appDir, 'src/components/Sidebar.tsx'), 'utf8');
    const iconSrc = fs.readFileSync(path.join(appDir, 'src/components/Icon.tsx'), 'utf8');

    const topStart = sidebarSrc.indexOf('<div className="nav-rail-top">');
    const scopesStart = sidebarSrc.indexOf('<div className="nav-rail-scopes"');
    const footStart = sidebarSrc.indexOf('<div className="nav-rail-foot">');
    assert.ok(topStart >= 0 && scopesStart > topStart && footStart > scopesStart, 'Sidebar.tsx must contain nav-rail-top, nav-rail-scopes, and nav-rail-foot sections');

    const topSection = sidebarSrc.slice(topStart, scopesStart);
    const scopesSection = sidebarSrc.slice(scopesStart, footStart);

    const homeIdx = topSection.indexOf('is-home');
    const notesIdx = topSection.indexOf('is-notes');
    const botsIdx = topSection.indexOf('is-bots');
    const divIdx = topSection.indexOf('nav-rail-div');
    assert.ok(homeIdx >= 0 && notesIdx > homeIdx && botsIdx > notesIdx && divIdx > botsIdx, 'nav-rail-top must order is-home < is-notes < is-bots < nav-rail-div');
    assert.equal((topSection.match(/nav-rail-div/g) ?? []).length, 1, 'nav-rail-top must render exactly one nav-rail-div');

    assert.equal(scopesSection.includes('nav-rail-div'), false, 'nav-rail-scopes must not contain a redundant nav-rail-div');
    assert.equal(scopesSection.includes('is-bots'), false, 'nav-rail-scopes must not contain is-bots');

    const expectedBotPath =
      'M9.5 3.4h5M12 3.4V6.2M7.5 6.2h9a4 4 0 0 1 4 4v5.3a4 4 0 0 1-4 4h-9a4 4 0 0 1-4-4v-5.3a4 4 0 0 1 4-4zM9.2 12.25a.6.6 0 1 0 0 1.2a.6.6 0 1 0 0-1.2M14.8 12.25a.6.6 0 1 0 0 1.2a.6.6 0 1 0 0-1.2';
    assert.equal(
      iconSrc.includes(`bot: '${expectedBotPath}'`),
      true,
      'Icon.tsx must keep the exact Option A geometric bot SVG path',
    );
  });

  test('AI-dispatched sessions, side chats, and legacy collab workers stay silent across Host Rail and Inbox until userTakenOver', () => {
    const since = 1_700_000_000_000;
    const now = since + 100_000;
    const endedAt = since + 50_000;
    const isUnseen = (_hid, s) =>
      isTurnUnseen({
        endedAt: s.turn?.endedAt,
        since,
        isSideChat: isSideChatSession(s),
        sideHostInitialized: true,
        silentCompletion: suppressesCompletionNotice(s),
      });

    const parent = makeSession({ id: 'parent', status: 'idle', updatedAt: since - 1000 });
    const aiTop = makeSession({ id: 'ai-top', aiDispatched: true, status: 'idle', turn: { endedAt }, updatedAt: endedAt });
    const aiSide = makeSession({
      id: 'ai-side',
      parentId: 'parent',
      sideChat: true,
      aiDispatched: true,
      status: 'idle',
      turn: { endedAt },
      updatedAt: endedAt,
    });
    const legacyCollab = makeSession({
      id: 'collab-w1',
      parentId: 'parent',
      sideChat: true,
      collab: { runId: 'r1', taskId: 't1', attemptId: 'a1', attemptNo: 1, coordinatorPrincipalId: 'sess:parent' },
      status: 'idle',
      turn: { endedAt },
      updatedAt: endedAt,
    });

    const hosts = [{ id: 'local', name: 'Local', kind: 'local' }];
    const silentSessions = [parent, aiTop, aiSide, legacyCollab];
    const sumSilent = summarizeHostForRail('local', silentSessions, { isUnseen, now });
    assert.equal(sumSilent.unread, 0);
    assert.equal(sumSilent.pending, 0);
    assert.equal(sumSilent.summary, null);
    assert.deepEqual(resolveHostRailIndicator('connected', sumSilent), { kind: 'none' });

    const inboxSilent = buildInboxBuckets(hosts, { local: silentSessions }, [], { isUnseen, now });
    assert.equal(inboxSilent.toReview.length, 0);
    assert.equal(inboxSilent.needsYou.length, 0);

    // 2A: Permission request on an AI-dispatched session still surfaces in Host Rail and Inbox Needs You
    const aiPerm = makeSession({
      id: 'ai-perm',
      aiDispatched: true,
      status: 'waiting-permission',
      pendingPermissions: 1,
      updatedAt: now - 1000,
    });
    const sumPerm = summarizeHostForRail('local', [...silentSessions, aiPerm], { isUnseen, now });
    assert.equal(sumPerm.attn, 1);
    assert.deepEqual(resolveHostRailIndicator('connected', sumPerm), { kind: 'attn', count: 1 });
    const inboxPerm = buildInboxBuckets(hosts, { local: [...silentSessions, aiPerm] }, [], { isUnseen, now });
    assert.equal(inboxPerm.needsYou.length, 1);
    assert.equal(inboxPerm.needsYou[0].s?.id, 'ai-perm');

    // 3A: Human takeover (userTakenOver: true) restores unread dot on Host Rail and Inbox To Review
    const takenTop = { ...aiTop, userTakenOver: true };
    const takenSide = { ...aiSide, userTakenOver: true };
    const sumTaken = summarizeHostForRail('local', [parent, takenTop, takenSide, legacyCollab], { isUnseen, now });
    assert.equal(sumTaken.unread, 2);
    assert.deepEqual(resolveHostRailIndicator('connected', sumTaken), { kind: 'unread' });
    const inboxTaken = buildInboxBuckets(hosts, { local: [parent, takenTop, takenSide, legacyCollab] }, [], {
      isUnseen,
      now,
    });
    assert.deepEqual(
      inboxTaken.toReview.map((item) => item.s?.id).sort(),
      ['ai-side', 'ai-top'],
    );
  });
});
