import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  applySlashReplacement,
  buildSlashMenuItems,
  cmdScore,
  computeSlashButtonText,
  computeSlashPopoverLayout,
  consoleSlashDesc,
  matchSlashTrigger,
  MAX_SLASH_POPUP_ITEMS,
  PRE_SESSION_EXCLUDED_TOOL_COMMANDS,
  resolveEffectiveNewSessionCwd,
} from '../src/slashMenu.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

describe('shared slash menu logic (Composer & NewSession)', () => {
  test('matchSlashTrigger matches only index-0 slash token before caret', () => {
    assert.equal(matchSlashTrigger('/', 1), '');
    assert.equal(matchSlashTrigger('/sub', 4), 'sub');
    assert.equal(matchSlashTrigger('/sub extra', 4), 'sub');
    assert.equal(matchSlashTrigger('/sub extra', 10), null);
    assert.equal(matchSlashTrigger('hello /sub', 10), null);
    assert.equal(matchSlashTrigger('line1\n/sub', 10), null);
    assert.equal(matchSlashTrigger('', 0), null);
  });

  test('computeSlashButtonText preserves handoff prose and avoids duplicating leading slash', () => {
    assert.deepEqual(computeSlashButtonText(''), { nextText: '/', nextCaret: 1 });
    assert.deepEqual(computeSlashButtonText('Please continue'), { nextText: '/Please continue', nextCaret: 1 });
    assert.deepEqual(computeSlashButtonText('/sub'), { nextText: '/sub', nextCaret: 4 });
    assert.deepEqual(computeSlashButtonText('/subagent fix bug'), { nextText: '/subagent fix bug', nextCaret: 9 });
  });

  test('applySlashReplacement guards against drifted caret and pads space before prose', () => {
    assert.deepEqual(applySlashReplacement('/Please continue', 1, '/', '/subagent '), {
      nextText: '/subagent Please continue',
      nextCaret: 10,
    });
    assert.deepEqual(applySlashReplacement('/Please continue', 1, '/', 'Review carefully'), {
      nextText: 'Review carefully Please continue',
      nextCaret: 17,
    });
    assert.deepEqual(applySlashReplacement('/sub', 4, '/sub', '/subagent '), {
      nextText: '/subagent ',
      nextCaret: 10,
    });
    // Drifted text/caret returns null safely without corrupting input
    assert.equal(applySlashReplacement('changed text', 4, '/sub', '/subagent '), null);
  });

  test('buildSlashMenuItems groups, deduplicates, filters pre-session lifecycle commands without dropping skills', () => {
    const applied = [];
    const items = buildSlashMenuItems({
      snippets: [{ name: 'perf-audit', text: 'Audit latency' }],
      builtin: [
        { key: 'b-model', label: 'model', desc: 'Switch model', group: 'Yi Console', icon: 'chat', apply: () => applied.push('model') },
        { key: 'b-mode', label: 'mode', desc: 'Permission mode', group: 'Yi Console', icon: 'shield', apply: () => applied.push('mode') },
      ],
      commands: [
        { name: 'subagent', description: 'raw', hint: '<task>', kind: 'console', scope: 'yi-console' },
        { name: 'Clear', description: 'Clear chat', hint: '' },
        { name: 'compact', description: 'Compact chat', hint: '' },
        { name: 'model', description: 'Tool model command', hint: '' },
        { name: 'init', description: 'Initialize project', hint: '' },
        { name: 'review', description: 'Review diff', hint: '' },
        { name: 'clear', description: 'Custom clear skill', hint: '', kind: 'skill', scope: 'repo' },
        { name: 'my-skill', description: 'Workspace skill', hint: '', kind: 'skill', scope: 'repo' },
      ],
      query: '',
      labels: { snippets: 'Snippets', toolCommands: 'Tool Commands', skills: 'Skills' },
      consoleDesc: (c) => consoleSlashDesc(c, 'Localized subagent'),
      onApplySnippet: (s) => applied.push(`snip:${s.name}`),
      onApplyCommand: (c) => applied.push(`cmd:${c.name}`),
      excludeToolNames: PRE_SESSION_EXCLUDED_TOOL_COMMANDS,
    });

    assert.deepEqual(
      items.map((x) => [x.group, x.label]),
      [
        ['Snippets', 'perf-audit'],
        ['Yi Console', 'subagent <task>'],
        ['Yi Console', 'model'],
        ['Yi Console', 'mode'],
        ['Tool Commands', 'init'],
        ['Tool Commands', 'review'],
        ['Skills', 'clear'],
        ['Skills', 'my-skill'],
      ],
    );
    assert.equal(items[1].desc, 'Localized subagent');

    // Ranking keeps prefix matches above description matches
    assert.ok(cmdScore('subagent <task>', 'Delegate', 'sub') > cmdScore('init', 'Run subagent helper', 'sub'));
  });

  test('resolveEffectiveNewSessionCwd matches create() worktree directory rules', () => {
    assert.equal(
      resolveEffectiveNewSessionCwd({
        cwd: '/repo',
        wtEnabled: true,
        isGitRepo: true,
        choice: { kind: 'existing', path: '/wt/feat-a', branch: 'feat-a' },
        mainDir: '/repo',
        curLinkedWt: null,
      }),
      '/wt/feat-a',
    );
    assert.equal(
      resolveEffectiveNewSessionCwd({
        cwd: '/wt/feat-a',
        wtEnabled: true,
        isGitRepo: true,
        choice: { kind: 'new', base: 'HEAD' },
        mainDir: '/repo',
        curLinkedWt: { path: '/wt/feat-a', branch: 'feat-a' },
      }),
      '/repo',
    );
    assert.equal(
      resolveEffectiveNewSessionCwd({
        cwd: '/wt/feat-a',
        wtEnabled: true,
        isGitRepo: true,
        choice: { kind: 'main' },
        mainDir: '/repo',
        curLinkedWt: { path: '/wt/feat-a', branch: 'feat-a' },
      }),
      '/repo',
    );
    assert.equal(
      resolveEffectiveNewSessionCwd({
        cwd: ' ~/proj ',
        wtEnabled: false,
        isGitRepo: false,
        choice: { kind: 'main' },
        mainDir: '~/proj',
        curLinkedWt: null,
      }),
      '~/proj',
    );
  });

  test('computeSlashPopoverLayout opens above when ample space, flips below when cramped, and respects visualViewport', () => {
    const above = computeSlashPopoverLayout(
      { left: 100, right: 700, top: 500, bottom: 620, width: 600 },
      { width: 1200, height: 800 },
    );
    assert.equal(above.placement, 'above');
    assert.equal(above.left, 108);
    assert.equal(above.width, 584);
    assert.equal(above.bottom, 306);
    assert.equal(above.maxHeight, 360);

    // Cramped above (only 100px) with plenty of room below -> flips below
    const below = computeSlashPopoverLayout(
      { left: 100, right: 700, top: 100, bottom: 200, width: 600 },
      { width: 1200, height: 800 },
    );
    assert.equal(below.placement, 'below');
    assert.equal(below.top, 206);
    assert.equal(below.maxHeight, 360);

    // Mobile visualViewport shrunk by soft keyboard clamps maxHeight cleanly
    const mobileKb = computeSlashPopoverLayout(
      { left: 12, right: 378, top: 240, bottom: 340, width: 366 },
      { width: 390, height: 844, visualHeight: 380, visualTop: 10 },
    );
    assert.equal(mobileKb.placement, 'above');
    assert.equal(mobileKb.width, 350);
    assert.equal(mobileKb.maxHeight, 216);

    // Cramped soft-keyboard viewport (<120px on both sides) must never stretch maxHeight past available space
    const ultraCrampedAbove = computeSlashPopoverLayout(
      { left: 12, right: 378, top: 100, bottom: 260, width: 366 },
      { width: 390, height: 844, visualHeight: 320, visualTop: 10 },
    );
    assert.equal(ultraCrampedAbove.placement, 'above');
    assert.equal(ultraCrampedAbove.maxHeight, 76);

    const ultraCrampedBelow = computeSlashPopoverLayout(
      { left: 12, right: 378, top: 60, bottom: 210, width: 366 },
      { width: 390, height: 844, visualHeight: 310, visualTop: 10 },
    );
    assert.equal(ultraCrampedBelow.placement, 'below');
    assert.equal(ultraCrampedBelow.maxHeight, 96);
  });

  test('NewSession and SlashCommandPopup uphold review invariants (dismiss reset, 80-item cap, Shift+Tab, scrollbar blur guard)', () => {
    assert.equal(MAX_SLASH_POPUP_ITEMS, 80);
    const ns = fs.readFileSync(path.join(APP_SRC, 'components/NewSession.tsx'), 'utf8');
    const pop = fs.readFileSync(path.join(APP_SRC, 'components/SlashCommandPopup.tsx'), 'utf8');

    assert.ok(!ns.includes("setDismissedSlash(slashTriggerRef.current || '/')"), 'closeSlashMenu must not pollute dismissedSlash when trigger is empty');
    assert.ok(ns.includes("if (!slashTrigger) setDismissedSlash('')"), 'dismissedSlash must reset when trigger clears');
    assert.ok(ns.includes('.slice(0, MAX_SLASH_POPUP_ITEMS)'), 'NewSession keyboard navigation must share MAX_SLASH_POPUP_ITEMS cap');
    assert.ok(ns.includes("e.key === 'Enter' || (e.key === 'Tab' && !e.shiftKey)"), 'Shift+Tab must fall through to permission cycling while slash menu is open');
    assert.ok(pop.includes('MAX_SLASH_POPUP_ITEMS'), 'SlashCommandPopup must use shared MAX_SLASH_POPUP_ITEMS constant');
    assert.ok(pop.includes('e.target !== e.currentTarget'), 'SlashCommandPopup container onMouseDown must distinguish non-scrollbar children from scrollbar drags');
  });

  test('bilingual i18n keys exist for NewSession slash loading/errors and backend error keys', () => {
    for (const lang of ['en', 'zh']) {
      const comp = JSON.parse(fs.readFileSync(path.join(APP_SRC, `locales/${lang}/composer.json`), 'utf8'));
      assert.ok(comp.loadingCommands, `${lang}/composer.json missing loadingCommands`);
      assert.ok(comp.commandsLoadFailed?.includes('{{error}}'), `${lang}/composer.json missing commandsLoadFailed`);

      const errs = JSON.parse(fs.readFileSync(path.join(APP_SRC, `locales/${lang}/errors.json`), 'utf8'));
      for (const k of ['commandsProbeBusy', 'conflictingPrompts', 'pendingPromptWithImages']) {
        assert.ok(errs.session?.[k], `${lang}/errors.json missing session.${k}`);
      }
    }
  });
});
