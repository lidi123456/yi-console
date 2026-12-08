import { beforeEach, describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  isNavTrackablePath,
  isSideOrReviewNavPath,
  PANEL_NAV_HISTORY_LIMIT,
  pruneNavHistoryState,
  recordNavJumpState,
} from '../src/panelNavHistory.ts';
import {
  MAX_SAVED_CHAT_LIMIT,
  MAX_STICK_CHAT_LIMIT,
  captureChatScrollSnapshot,
  clearAllChatScrollState,
  clearAllReviewPaneState,
  clearChatScrollStateForHost,
  clearReviewPaneStateForHost,
  deleteChatScrollState,
  deleteReviewPaneState,
  getChatScrollState,
  getReviewPaneState,
  onChatScrollToBottom,
  requestChatScrollToBottom,
  resolveRestoredScrollTop,
  sanitizeSavedChatLimit,
  setChatScrollState,
  setReviewPaneState,
} from '../src/chatScrollState.ts';

function makeMockBox({ scrollTop = 0, scrollHeight = 2000, clientHeight = 500, boxTop = 100, nodes = [] }) {
  const items = nodes.map((n) => ({
    dataset: { key: n.key },
    getAttribute: (name) => (name === 'data-key' ? n.key : null),
    getBoundingClientRect: () => ({ top: n.top, bottom: n.bottom }),
  }));
  return {
    scrollTop,
    scrollHeight,
    clientHeight,
    getBoundingClientRect: () => ({ top: boxTop, bottom: boxTop + clientHeight }),
    querySelectorAll: () => items,
    querySelector: (sel) => {
      const m = /^\[data-key="(.+)"\]$/.exec(sel);
      if (!m) return null;
      const target = m[1].replace(/\\(.)/g, '$1');
      return items.find((x) => x.dataset.key === target) ?? null;
    },
  };
}

describe('panelNavHistory', () => {
  test('trackability includes side/review/files and excludes web/aiweb/untitled', () => {
    assert.equal(isNavTrackablePath('side:sc-1'), true);
    assert.equal(isNavTrackablePath('review:rev-1'), true);
    assert.equal(isNavTrackablePath('/repo/src/main.ts'), true);
    assert.equal(isNavTrackablePath('D:\\repo\\img.png'), true);
    assert.equal(isNavTrackablePath('git:abc1234:src/main.ts'), true);

    assert.equal(isNavTrackablePath('web:https://example.com'), false);
    assert.equal(isNavTrackablePath('aiweb:s1'), false);
    assert.equal(isNavTrackablePath('untitled:Untitled-1'), false);
    assert.equal(isNavTrackablePath(''), false);

    assert.equal(isSideOrReviewNavPath('side:sc-1'), true);
    assert.equal(isSideOrReviewNavPath('review:r-1'), true);
    assert.equal(isSideOrReviewNavPath('/repo/side:sc-1'), false);
  });

  test('records bidirectional side-chat and file jumps, truncates forward branch, and enforces cap', () => {
    let h = { entries: [], index: -1 };
    const side1 = { path: 'side:sc-1', line: 1, col: 0, diff: false };
    const fileA = { path: '/repo/a.ts', line: 42, col: 0, diff: false };
    const side2 = { path: 'side:sc-2', line: 1, col: 0, diff: false };
    const img = { path: '/repo/pic.png', line: 1, col: 0, diff: false };

    // Jumping directly from an existing side chat pushes both origin and destination
    h = recordNavJumpState(h, side1, fileA);
    assert.deepEqual(h.entries.map((e) => e.path), ['side:sc-1', '/repo/a.ts']);
    assert.equal(h.index, 1);

    h = recordNavJumpState(h, fileA, side2);
    h = recordNavJumpState(h, side2, img);
    assert.deepEqual(h.entries.map((e) => e.path), ['side:sc-1', '/repo/a.ts', 'side:sc-2', '/repo/pic.png']);
    assert.equal(h.index, 3);

    // Stepping back to index 1 (fileA) then opening a web tab does nothing
    const stepped = { ...h, index: 1 };
    assert.equal(recordNavJumpState(stepped, fileA, { path: 'web:https://x.test', line: 1, col: 0 }), stepped);
    assert.equal(recordNavJumpState(stepped, fileA, { path: 'aiweb:main', line: 1, col: 0 }), stepped);

    // Opening a new file from index 1 drops forward entries (side2, img)
    const fileB = { path: '/repo/b.ts', line: 10, col: 2, diff: true, side: 'b' };
    const branched = recordNavJumpState(stepped, fileA, fileB);
    assert.deepEqual(branched.entries.map((e) => e.path), ['side:sc-1', '/repo/a.ts', '/repo/b.ts']);
    assert.equal(branched.index, 2);

    // Windows path deduplication (both normal and diff: tabs)
    const win1 = { path: 'D:\\Repo\\Src\\A.ts', line: 5, col: 0, diff: false };
    const win2 = { path: 'd:/repo/src/a.ts', line: 5, col: 0, diff: false };
    const dedup = recordNavJumpState({ entries: [win1], index: 0 }, win1, win2);
    assert.equal(dedup.entries.length, 1);

    const diffWin1 = { path: 'diff:D:\\Repo\\Src\\A.ts', line: 5, col: 0, diff: true, side: 'b' };
    const diffWin2 = { path: 'diff:d:/repo/src/a.ts', line: 5, col: 0, diff: true, side: 'b' };
    assert.equal(recordNavJumpState({ entries: [diffWin1], index: 0 }, diffWin1, diffWin2).entries.length, 1);
    // Normal tab and diff tab for the same file remain distinct history entries
    const normalToDiff = recordNavJumpState({ entries: [win1], index: 0 }, win1, diffWin1);
    assert.equal(normalToDiff.entries.length, 2);

    // 50-entry cap
    let capped = { entries: [], index: -1 };
    for (let i = 0; i < PANEL_NAV_HISTORY_LIMIT + 10; i++) {
      capped = recordNavJumpState(capped, null, { path: `/repo/f${i}.ts`, line: 1, col: 0 });
    }
    assert.equal(capped.entries.length, PANEL_NAV_HISTORY_LIMIT);
    assert.equal(capped.index, PANEL_NAV_HISTORY_LIMIT - 1);
    assert.equal(capped.entries[0].path, '/repo/f10.ts');
  });

  test('pruneNavHistoryState removes deleted side chats, deduplicates neighbors, and adjusts index', () => {
    const fileA = { path: '/repo/a.ts', line: 10, col: 0, diff: false };
    const side1 = { path: 'side:dead', line: 1, col: 0, diff: false };
    const fileB = { path: '/repo/b.ts', line: 20, col: 0, diff: false };

    // [fileA, dead, fileA] -> [fileA]
    const dupCollapsed = pruneNavHistoryState(
      { entries: [fileA, side1, fileA], index: 2 },
      (p) => p !== 'side:dead',
    );
    assert.deepEqual(dupCollapsed.entries, [fileA]);
    assert.equal(dupCollapsed.index, 0);

    // Index on dead entry in middle falls back to predecessor
    const midDead = pruneNavHistoryState(
      { entries: [fileA, side1, fileB], index: 1 },
      (p) => p !== 'side:dead',
    );
    assert.deepEqual(midDead.entries, [fileA, fileB]);
    assert.equal(midDead.index, 0);

    // Index on dead entry at head clamps to new 0
    const headDead = pruneNavHistoryState(
      { entries: [side1, fileB], index: 0 },
      (p) => p !== 'side:dead',
    );
    assert.deepEqual(headDead.entries, [fileB]);
    assert.equal(headDead.index, 0);

    // Index after dead entry shifts down accurately
    const tailKeep = pruneNavHistoryState(
      { entries: [fileA, side1, fileB], index: 2 },
      (p) => p !== 'side:dead',
    );
    assert.deepEqual(tailKeep.entries, [fileA, fileB]);
    assert.equal(tailKeep.index, 1);

    // All removed -> empty
    const empty = pruneNavHistoryState({ entries: [side1], index: 0 }, () => false);
    assert.deepEqual(empty, { entries: [], index: -1 });
  });
});

describe('chatScrollState', () => {
  beforeEach(() => {
    clearAllChatScrollState();
    clearAllReviewPaneState();
  });

  test('LRU eviction, host clearing, and ReviewPaneUiState persistence', () => {
    for (let i = 0; i < 100; i++) {
      setChatScrollState(`h1::s${i}`, { stick: false, scrollTop: i, limit: 80 });
    }
    // Touch s0 so s1 becomes the oldest entry
    assert.equal(getChatScrollState('h1::s0')?.scrollTop, 0);
    setChatScrollState('h1::s100', { stick: true, scrollTop: 100, limit: 80 });
    assert.ok(getChatScrollState('h1::s0'));
    assert.equal(getChatScrollState('h1::s1'), null);

    // Host prefix clear must not hit h10::
    setChatScrollState('h10::keep', { stick: false, scrollTop: 333, limit: 80 });
    clearChatScrollStateForHost('h1');
    assert.equal(getChatScrollState('h1::s0'), null);
    assert.equal(getChatScrollState('h10::keep')?.scrollTop, 333);

    deleteChatScrollState('h10::keep');
    assert.equal(getChatScrollState('h10::keep'), null);

    // ReviewPaneUiState partial patches + host clear
    setReviewPaneState('h1::rev1', { viewMode: 'process', issuesScrollTop: 240 });
    setReviewPaneState('h1::rev1', { sevFilter: 'high', showDismissed: true });
    assert.deepEqual(getReviewPaneState('h1::rev1'), {
      viewMode: 'process',
      sevFilter: 'high',
      showDismissed: true,
      issuesScrollTop: 240,
    });
    setReviewPaneState('h2::rev2', { viewMode: 'issues', issuesScrollTop: 55 });
    clearReviewPaneStateForHost('h1');
    assert.equal(getReviewPaneState('h1::rev1'), null);
    assert.equal(getReviewPaneState('h2::rev2')?.issuesScrollTop, 55);
    deleteReviewPaneState('h2::rev2');
    assert.equal(getReviewPaneState('h2::rev2'), null);
  });

  test('captureChatScrollSnapshot and resolveRestoredScrollTop anchor compensation & clamping', () => {
    // stick=true omits anchor
    const boxBottom = makeMockBox({
      scrollTop: 1500,
      scrollHeight: 2000,
      clientHeight: 500,
      nodes: [{ key: 'e9', top: 100, bottom: 200 }],
    });
    assert.deepEqual(captureChatScrollSnapshot(boxBottom, 80, true), {
      stick: true,
      scrollTop: 1500,
      limit: 80,
    });

    // stick=false picks first intersecting [data-key] node
    const boxScrolled = makeMockBox({
      scrollTop: 420,
      scrollHeight: 2000,
      clientHeight: 500,
      boxTop: 100,
      nodes: [
        { key: 'e1', top: -100, bottom: 95 },
        { key: 'e2', top: 118, bottom: 260 },
        { key: 'e3', top: 270, bottom: 480 },
      ],
    });
    const snap = captureChatScrollSnapshot(boxScrolled, 160, false);
    assert.deepEqual(snap, {
      stick: false,
      scrollTop: 420,
      limit: 160,
      anchorKey: 'e2',
      anchorOffset: 18,
    });

    // Restore on remount when preceding content grew by 130px (e2 top at fresh scrollTop=0 is 520 + 130 + 18 = 668)
    const boxRemounted = makeMockBox({
      scrollTop: 0,
      scrollHeight: 2130,
      clientHeight: 500,
      boxTop: 100,
      nodes: [
        { key: 'e1', top: 100, bottom: 650 },
        { key: 'e2', top: 668, bottom: 810 },
      ],
    });
    assert.equal(resolveRestoredScrollTop(boxRemounted, snap), 550);

    // Fallback to clamped scrollTop when anchor is absent
    const boxNoAnchor = makeMockBox({
      scrollTop: 0,
      scrollHeight: 800,
      clientHeight: 500,
      boxTop: 100,
      nodes: [{ key: 'e99', top: 100, bottom: 200 }],
    });
    assert.equal(resolveRestoredScrollTop(boxNoAnchor, snap), 300);
  });

  test('sanitizeSavedChatLimit prevents Infinity and huge limits from being persisted', () => {
    assert.equal(sanitizeSavedChatLimit(Infinity, false), MAX_SAVED_CHAT_LIMIT);
    assert.equal(sanitizeSavedChatLimit(Infinity, true), MAX_STICK_CHAT_LIMIT);
    assert.equal(sanitizeSavedChatLimit(Number.NaN, false), MAX_SAVED_CHAT_LIMIT);
    assert.equal(sanitizeSavedChatLimit(0, true), MAX_STICK_CHAT_LIMIT);
    assert.equal(sanitizeSavedChatLimit(5000, false), MAX_SAVED_CHAT_LIMIT);
    assert.equal(sanitizeSavedChatLimit(5000, true), MAX_STICK_CHAT_LIMIT);
    assert.equal(sanitizeSavedChatLimit(120, false), 120);

    setChatScrollState('h1::huge', { stick: false, scrollTop: 900, limit: Infinity });
    assert.equal(getChatScrollState('h1::huge')?.limit, MAX_SAVED_CHAT_LIMIT);

    const boxBottom = makeMockBox({ scrollTop: 1500, scrollHeight: 2000, clientHeight: 500 });
    assert.equal(captureChatScrollSnapshot(boxBottom, Infinity, true).limit, MAX_STICK_CHAT_LIMIT);
  });

  test('requestChatScrollToBottom clears saved scroll snapshot and notifies mounted listeners', () => {
    setChatScrollState('h1::s-notify', { stick: false, scrollTop: 320, limit: 120 });
    assert.ok(getChatScrollState('h1::s-notify'));

    let calls = 0;
    const unsub = onChatScrollToBottom('h1::s-notify', () => {
      calls++;
    });

    requestChatScrollToBottom('h1::s-notify');
    assert.equal(getChatScrollState('h1::s-notify'), null);
    assert.equal(calls, 1);

    unsub();
    requestChatScrollToBottom('h1::s-notify');
    assert.equal(calls, 1);
  });
});
