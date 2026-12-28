import { beforeEach, describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  clearSessionStatusBar,
  getGitChangedVersion,
  getSessionGitChanged,
  getSessionStatusBar,
  gitChangedKey,
  resetGlobalStatusBarStateForTests,
  setSessionGitChanged,
  setSessionStatusBar,
  subscribeGitChanged,
  subscribeSessionStatusBar,
} from '../src/globalStatusBarState.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

/** Pure model of SessionView + FilePanel mutually exclusive Diff (Changes) / Workspace Files header toggle loop. */
function createHeaderPanelToggleMachine(initial = { files: false, changesViewOpen: false }) {
  let files = initial.files;
  let changesViewOpen = initial.changesViewOpen;
  let openFilesViewSeq = 0;

  const snapshot = () => ({
    files,
    changesViewOpen,
    openFilesViewSeq,
    diffActive: files && changesViewOpen,
    filesActive: files && !changesViewOpen,
  });

  return {
    snapshot,
    clickDiff() {
      if (files && changesViewOpen) {
        files = false;
        changesViewOpen = false;
      } else {
        files = true;
        changesViewOpen = true;
      }
      return snapshot();
    },
    clickFiles() {
      if (files && changesViewOpen) {
        openFilesViewSeq += 1;
        changesViewOpen = false;
      } else {
        if (!files) {
          openFilesViewSeq += 1;
          changesViewOpen = false;
        }
        files = !files;
        if (!files) changesViewOpen = false;
      }
      return snapshot();
    },
  };
}

/** Pure model of the passive git changed-file badge text in SessionView. */
function formatDiffBadge(count) {
  if (count == null || count <= 0) return null;
  return count > 99 ? '99+' : String(count);
}

/** Pure model of WorktreeHeadPopover placement logic in SessionView.tsx. */
function computeWorktreeHeadPopoverPos({ anchor, viewport, measuredHeight = 0 }) {
  const width = Math.min(316, viewport.width - 16);
  const left = Math.max(8, Math.min(anchor.left, viewport.width - width - 8));
  const popH = measuredHeight || 210;
  const placeAbove = anchor.bottom + popH + 10 > viewport.height;
  const top = placeAbove
    ? Math.max(8, anchor.top - popH - 6)
    : Math.min(anchor.bottom + 6, Math.max(8, viewport.height - popH - 8));
  return { left, top, width, placeAbove, popH };
}

describe('globalStatusBarState session bridge and passive git count cache', () => {
  beforeEach(() => {
    resetGlobalStatusBarStateForTests();
  });

  test('setSessionStatusBar publishes bridge and clearSessionStatusBar only clears matching (hostId, sessionId)', () => {
    let notifications = 0;
    const unsub = subscribeSessionStatusBar(() => {
      notifications += 1;
    });

    try {
      const bridgeA = {
        hostId: 'local',
        hostName: 'Local',
        hostConnected: true,
        sessionId: 'sess-a',
        info: { id: 'sess-a', cwd: '/repo/app', tool: 'demo-agent', mode: 'structured', status: 'idle', title: 'A' },
        events: [],
        toolLabel: 'Demo Agent',
        canSwitchAuth: true,
        activeAccountLabel: 'Work',
        branch: 'feat/demo',
        cwdShort: '~/repo/app',
        isTerminalMode: false,
        isFilesOnly: false,
        isBrowserOnly: false,
        browserMeta: null,
      };
      setSessionStatusBar(bridgeA);
      assert.equal(notifications, 1);
      assert.equal(getSessionStatusBar()?.sessionId, 'sess-a');
      assert.equal(getSessionStatusBar()?.branch, 'feat/demo');

      // Stale unmount of another session or host must never clear the active session's bridge.
      clearSessionStatusBar('local', 'sess-other');
      clearSessionStatusBar('remote-1', 'sess-a');
      assert.equal(notifications, 1);
      assert.equal(getSessionStatusBar()?.sessionId, 'sess-a');

      // Matching (hostId, sessionId) clears cleanly.
      clearSessionStatusBar('local', 'sess-a');
      assert.equal(notifications, 2);
      assert.equal(getSessionStatusBar(), null);

      // Clearing when already null is a no-op.
      clearSessionStatusBar('local', 'sess-a');
      assert.equal(notifications, 2);
    } finally {
      unsub();
    }
  });

  test('passive git changed-file cache normalizes paths, deduplicates unchanged writes, and clears on null/invalid', () => {
    let calls = 0;
    const unsub = subscribeGitChanged(() => {
      calls += 1;
    });

    try {
      const v0 = getGitChangedVersion();
      assert.equal(getSessionGitChanged('local', '/repo/app'), null);

      // Empty hostId or cwd is safely ignored.
      setSessionGitChanged('', '/repo/app', 3);
      setSessionGitChanged('local', '', 3);
      assert.equal(getGitChangedVersion(), v0);
      assert.equal(calls, 0);

      // Windows path normalization matches across slash/casing variants.
      assert.equal(gitChangedKey('win1', 'C:\\Work\\Proj\\'), gitChangedKey('win1', 'c:/work/proj'));
      setSessionGitChanged('win1', 'C:\\Work\\Proj\\', 7.9);
      assert.equal(getSessionGitChanged('win1', 'c:/work/proj'), 7);
      assert.equal(calls, 1);
      const v1 = getGitChangedVersion();
      assert.equal(v1, v0 + 1);

      // Re-writing the same count does not trigger redundant subscriber notifications.
      setSessionGitChanged('win1', 'c:/work/proj', 7);
      assert.equal(getGitChangedVersion(), v1);
      assert.equal(calls, 1);

      // Zero is stored distinctly from null (badge hides on 0, cache still records clean repo).
      setSessionGitChanged('win1', 'c:/work/proj', 0);
      assert.equal(getSessionGitChanged('win1', 'c:/work/proj'), 0);
      assert.equal(formatDiffBadge(getSessionGitChanged('win1', 'c:/work/proj')), null);
      assert.equal(calls, 2);

      // Null and invalid values remove the entry; repeated removal is a no-op.
      setSessionGitChanged('win1', 'c:/work/proj', null);
      assert.equal(getSessionGitChanged('win1', 'c:/work/proj'), null);
      assert.equal(calls, 3);

      setSessionGitChanged('win1', 'c:/work/proj', -1);
      assert.equal(calls, 3);
    } finally {
      unsub();
    }
  });
});

describe('session header Diff vs Workspace Files mutually exclusive toggle state machine', () => {
  test('all core transitions maintain strict mutual exclusivity between Diff (Changes view) and Workspace Files', () => {
    const m = createHeaderPanelToggleMachine();
    assert.deepEqual(m.snapshot(), {
      files: false,
      changesViewOpen: false,
      openFilesViewSeq: 0,
      diffActive: false,
      filesActive: false,
    });

    // 1. closed -> Diff: opens FilePanel on existing Changes view (plain showChanges)
    let s = m.clickDiff();
    assert.equal(s.files, true);
    assert.equal(s.changesViewOpen, true);
    assert.equal(s.diffActive, true);
    assert.equal(s.filesActive, false);

    // 2. Diff -> Diff: closes panel
    s = m.clickDiff();
    assert.equal(s.files, false);
    assert.equal(s.changesViewOpen, false);
    assert.equal(s.diffActive, false);
    assert.equal(s.filesActive, false);

    // 3. closed -> Diff -> Files: stays open and switches back to Workspace Files view via openFilesViewSeq
    m.clickDiff();
    s = m.clickFiles();
    assert.equal(s.files, true);
    assert.equal(s.changesViewOpen, false);
    assert.equal(s.openFilesViewSeq, 1);
    assert.equal(s.diffActive, false);
    assert.equal(s.filesActive, true);

    // 4. Files -> Diff: switches to Changes view while keeping panel open
    s = m.clickDiff();
    assert.equal(s.files, true);
    assert.equal(s.changesViewOpen, true);
    assert.equal(s.diffActive, true);
    assert.equal(s.filesActive, false);

    // Exit back to Files, then 5. Files -> Files: closes panel
    m.clickFiles();
    s = m.clickFiles();
    assert.equal(s.files, false);
    assert.equal(s.changesViewOpen, false);
    assert.equal(s.diffActive, false);
    assert.equal(s.filesActive, false);

    // 6. closed -> Files: opens Workspace Files view cleanly without landing on stale Changes view
    s = m.clickFiles();
    assert.equal(s.files, true);
    assert.equal(s.changesViewOpen, false);
    assert.equal(s.diffActive, false);
    assert.equal(s.filesActive, true);
  });

  test('diff badge formats counts and caps > 99 at 99+', () => {
    assert.equal(formatDiffBadge(null), null);
    assert.equal(formatDiffBadge(0), null);
    assert.equal(formatDiffBadge(1), '1');
    assert.equal(formatDiffBadge(42), '42');
    assert.equal(formatDiffBadge(99), '99');
    assert.equal(formatDiffBadge(100), '99+');
    assert.equal(formatDiffBadge(250), '99+');
  });
});

describe('WorktreeHeadPopover upward and downward placement math', () => {
  test('opens downward when anchored from top session header with ample space below', () => {
    const res = computeWorktreeHeadPopoverPos({
      anchor: { left: 220, top: 44, bottom: 62 },
      viewport: { width: 1440, height: 900 },
      measuredHeight: 190,
    });
    assert.equal(res.placeAbove, false);
    assert.equal(res.width, 316);
    assert.equal(res.left, 220);
    assert.equal(res.top, 68);
  });

  test('flips upward above the anchor when triggered from the bottom GlobalStatusBar', () => {
    const res = computeWorktreeHeadPopoverPos({
      anchor: { left: 160, top: 874, bottom: 900 },
      viewport: { width: 1440, height: 900 },
      measuredHeight: 190,
    });
    assert.equal(res.placeAbove, true);
    assert.equal(res.top, 678);
    assert.equal(res.top + res.popH, 868);
    assert.equal(res.left, 160);
  });

  test('falls back to 210px height before layout measurement and clamps inside tiny viewports', () => {
    const bottomFallback = computeWorktreeHeadPopoverPos({
      anchor: { left: 120, top: 874, bottom: 900 },
      viewport: { width: 1280, height: 900 },
      measuredHeight: 0,
    });
    assert.equal(bottomFallback.placeAbove, true);
    assert.equal(bottomFallback.popH, 210);
    assert.equal(bottomFallback.top, 658);

    const tinyViewport = computeWorktreeHeadPopoverPos({
      anchor: { left: 24, top: 174, bottom: 200 },
      viewport: { width: 320, height: 200 },
      measuredHeight: 210,
    });
    assert.equal(tinyViewport.placeAbove, true);
    assert.equal(tinyViewport.top, 8);
    assert.equal(tinyViewport.width, 304);
    assert.equal(tinyViewport.left, 8);

    const rightEdge = computeWorktreeHeadPopoverPos({
      anchor: { left: 1180, top: 874, bottom: 900 },
      viewport: { width: 1280, height: 900 },
      measuredHeight: 180,
    });
    assert.equal(rightEdge.left, 1280 - 316 - 8);
  });
});

describe('source contracts for SessionView, FilePanel, NoteTabPane, and SessionActions', () => {
  const sessionViewSrc = fs.readFileSync(path.join(APP_SRC, 'components/SessionView.tsx'), 'utf8');
  const filePanelSrc = fs.readFileSync(path.join(APP_SRC, 'components/FilePanel.tsx'), 'utf8');
  const noteTabPaneSrc = fs.readFileSync(path.join(APP_SRC, 'components/notes/NoteTabPane.tsx'), 'utf8');
  const sessionActionsSrc = fs.readFileSync(path.join(APP_SRC, 'components/SessionActions.ts'), 'utf8');
  const reviewGitCss = fs.readFileSync(path.join(APP_SRC, 'styles/review-git.css'), 'utf8');

  test('SessionActions keeps plain showChanges behavior without forcing combined diff mode', () => {
    assert.match(sessionActionsSrc, /export function showChanges\(hostId: string, targetId: string, cwd\?: string\)/);
    assert.equal(sessionActionsSrc.includes('takeOpenChangesCombined'), false);
    assert.equal(sessionActionsSrc.includes('pendingChangesCombined'), false);
    assert.match(sessionActionsSrc, /lsSet\(filePanelTreeOpenKey\(k\), true\);\s*\n\s*lsSet\(filePanelViewKey\(k\), 'changes'\);/);
  });

  test('FilePanel wires changes-view sync, defaultCwd guard, passive git count feed, and NoteTabPane deduplication', () => {
    assert.match(filePanelSrc, /onChangesViewChange\?:\s*\(active:\s*boolean\)\s*=>\s*void/);
    assert.match(filePanelSrc, /openFilesViewSeq\?:\s*number/);
    assert.match(filePanelSrc, /onChangesViewChangeRef\.current\?\.\(visible\s*&&\s*\(view\s*===\s*'changes'\s*\|\|\s*combinedDiffOpen\)\)/);
    assert.match(filePanelSrc, /forChanges\.current\s*=\s*true;\s*\n\s*setCombinedDiffOpen\(false\);\s*\n\s*pickView\('changes'\);/);
    assert.match(filePanelSrc, /setSessionGitChanged\(hostId,\s*cwd,\s*git\s*\?\s*\(git\.total\s*\?\?\s*git\.files\.size\)\s*:\s*null\)/);
    assert.equal(filePanelSrc.includes('git.files.length'), false, 'GitInfo.files is a Map and must use .size');
    assert.match(filePanelSrc, /defaultCwd\?:\s*string/);
    assert.match(filePanelSrc, /const targetCwd = d\.cwd \|\| defaultCwd \|\| baseCwd;\s*\n\s*if \(targetCwd && norm\(targetCwd\) !== norm\(cwd\)\) return;/);
    assert.match(filePanelSrc, /<NoteTabPane[\s\S]*?\bhidePanelActions\b/);
  });

  test('NoteTabPane supports optional hidePanelActions to omit redundant fullscreen and close icons', () => {
    assert.match(noteTabPaneSrc, /hidePanelActions\?:\s*boolean/);
    assert.match(noteTabPaneSrc, /hidePanelActions\s*=\s*false/);
    assert.match(noteTabPaneSrc, /\{!hidePanelActions\s*&&\s*onFullscreen\s*&&\s*\(/);
    assert.match(noteTabPaneSrc, /\{!hidePanelActions\s*&&\s*onClose\s*&&\s*\(/);
  });

  test('SessionView promotes Diff icon button using plain showChanges, publishes GlobalStatusBar bridge, avoids desktop StatusLine double polling, and keeps SideChatsMenu', () => {
    assert.match(sessionViewSrc, /className=\{`head-toggle-btn head-diff-btn hide-mobile \$\{files && changesViewOpen \? 'active' : ''\}`\}/);
    assert.match(sessionViewSrc, /aria-pressed=\{files && changesViewOpen\}/);
    assert.match(sessionViewSrc, /title=\{getT\('sessionActions'\)\('viewChanges'\)\}/);
    assert.equal(sessionViewSrc.includes('combined: true'), false, 'SessionView must use plain showChanges without forcing combined diff');
    assert.match(sessionViewSrc, /className=\{`head-toggle-btn \$\{files && !changesViewOpen \? 'active' : ''\}`\}/);
    assert.match(sessionViewSrc, /aria-pressed=\{files && !changesViewOpen\}/);
    assert.match(sessionViewSrc, /className="head-live-badge head-diff-badge"/);
    assert.match(reviewGitCss, /\.head-live-badge\s*\{[\s\S]*?position:\s*absolute;/);
    assert.match(reviewGitCss, /\.head-toggle-btn\.active\s+\.head-live-badge:not\(\.attn\)\s*\{/);
    assert.match(sessionViewSrc, /useSyncExternalStore\(subscribeGitChanged,\s*getGitChangedVersion/);
    assert.match(sessionViewSrc, /getSessionGitChanged\(hostId,\s*activeFileCwd\)/);
    assert.match(sessionViewSrc, /setSessionStatusBar\(\{/);
    assert.match(sessionViewSrc, /onOpenChanges:\s*!filesOnly\s*&&\s*!browserOnly\s*&&\s*info\.tool\s*!==\s*'shell'\s*&&\s*info\.bot\?\.role\s*!==\s*'bot'\s*\?\s*handleOpenChanges\s*:\s*undefined/);
    assert.match(sessionViewSrc, /clearSessionStatusBar\(hostId,\s*sessionId\)/);
    assert.equal(
      (sessionViewSrc.match(/defaultCwd=\{defaultPanelCwd\}/g) ?? []).length,
      (sessionViewSrc.match(/<FilePanel\b/g) ?? []).length,
      'every FilePanel mount in SessionView (including filesOnly standalone) must pass defaultCwd={defaultPanelCwd}',
    );
    assert.match(sessionViewSrc, /onChangesViewChange=\{setChangesViewOpen\}/);
    assert.match(sessionViewSrc, /openFilesViewSeq=\{openFilesViewSeq\}/);
    assert.match(sessionViewSrc, /<SideChatsMenu/);
    assert.match(sessionViewSrc, /<Icon name="sideChatPlus"/);
    assert.equal(sessionViewSrc.includes('usage-btn'), false, 'desktop header usage-btn must be removed in favor of GlobalStatusBar');

    // Every inline <StatusLine mount in SessionView must be gated by mobileViewport to avoid duplicate RPC polling on desktop.
    const statusLineMatches = sessionViewSrc.match(/<StatusLine\b/g) ?? [];
    assert.equal(statusLineMatches.length, 2, 'SessionView should only have chat and terminal inline StatusLine mounts');
    assert.match(sessionViewSrc, /\{mobileViewport\s*&&\s*\(\s*<div className="term-status">\s*<StatusLine\b/);
    assert.match(sessionViewSrc, /\{mobileViewport\s*&&\s*<StatusLine\b[^>]*reserveSpace\s*\/>\}/);

    // WorktreeHeadPopover stays mounted outside mobileViewport gating and flips upward for bottom anchors.
    assert.match(sessionViewSrc, /\{wtMenuAnchor\s*&&\s*info\.worktree\s*&&\s*\(\s*<WorktreeHeadPopover/);
    assert.match(sessionViewSrc, /popRef\.current\?\.offsetHeight\s*\|\|\s*210/);
    assert.match(sessionViewSrc, /ar\.bottom\s*\+\s*popH\s*\+\s*10\s*>\s*window\.innerHeight/);
    assert.match(sessionViewSrc, /Math\.max\(8,\s*ar\.top\s*-\s*popH\s*-\s*6\)/);
  });

  test('owned files contain zero Chinese characters and zero concrete AI agent branches', () => {
    const owned = [
      ['components/SessionView.tsx', sessionViewSrc],
      ['components/FilePanel.tsx', filePanelSrc],
      ['components/notes/NoteTabPane.tsx', noteTabPaneSrc],
      ['tests/session-diff-toggle.test.mjs', fs.readFileSync(path.join(__dirname, 'session-diff-toggle.test.mjs'), 'utf8')],
    ];
    const concreteAgentBranchRe =
      /[=!]==?\s*['"](claude|codex|cursor|kiro|qoder|codebuddy|antigravity|opencode|pi|github-copilot|copilot|kimi|trae|goose|amp|devin|grok)['"]/;

    for (const [label, content] of owned) {
      assert.doesNotMatch(content, /[\u4e00-\u9fff]/, `${label} must contain zero Chinese characters`);
      assert.doesNotMatch(content, concreteAgentBranchRe, `${label} must not branch on concrete built-in agent names`);
    }
  });
});
