import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createSessionPrewarmController, isReviewSessionBusy } from '../src/sessionPrewarm.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

describe('createSessionPrewarmController', () => {
  test('triggers resume once for exited/error structured sessions and ignores non-eligible states', () => {
    const calls = [];
    const ctrl = createSessionPrewarmController(async (hostId, sessionId) => {
      calls.push([hostId, sessionId]);
    });

    // Disconnected, terminal mode, missing info, or already alive states do not prewarm
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'exited' }, connected: false }), false);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'terminal', status: 'exited' }, connected: true }), false);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'idle' }, connected: true }), false);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'running' }, connected: true }), false);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: undefined, connected: true }), false);
    assert.deepEqual(calls, []);

    // Exited structured session triggers once and deduplicates subsequent keystrokes
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'exited' }, connected: true }), true);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'exited' }, connected: true }), false);
    assert.deepEqual(calls, [['h1', 's1']]);

    // After status recovers (starting -> idle) and later exits again, prewarm fires again
    ctrl.sync('h1', { id: 's1', status: 'starting' }, true);
    ctrl.sync('h1', { id: 's1', status: 'exited' }, true);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'error' }, connected: true }), true);
    assert.deepEqual(calls, [['h1', 's1'], ['h1', 's1']]);
  });

  test('resets dedupe across disconnect/reconnect even when status remains exited', () => {
    const calls = [];
    const ctrl = createSessionPrewarmController(async (hostId, sessionId) => {
      calls.push([hostId, sessionId]);
    });

    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'exited' }, connected: true }), true);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'exited' }, connected: true }), false);

    // Host disconnects before `starting` arrives, then reconnects with session still `exited`
    ctrl.sync('h1', { id: 's1', status: 'exited' }, false);
    ctrl.sync('h1', { id: 's1', status: 'exited' }, true);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 's1', mode: 'structured', status: 'exited' }, connected: true }), true);
    assert.deepEqual(calls, [['h1', 's1'], ['h1', 's1']]);
  });

  test('failed resume clears dedupe only for the matching session key and attempt sequence', async () => {
    const pending = [];
    const calls = [];
    const ctrl = createSessionPrewarmController((hostId, sessionId) => {
      calls.push([hostId, sessionId]);
      return new Promise((resolve, reject) => {
        pending.push({ hostId, sessionId, resolve, reject });
      });
    });

    // Trigger session A (#0), switch to B (#1), switch back to A (#2)
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 'sA', mode: 'structured', status: 'exited' }, connected: true }), true);
    ctrl.sync('h1', { id: 'sB', status: 'exited' }, true);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 'sB', mode: 'structured', status: 'exited' }, connected: true }), true);
    ctrl.sync('h1', { id: 'sA', status: 'exited' }, true);
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 'sA', mode: 'structured', status: 'exited' }, connected: true }), true);

    // Late rejection from B (#1) and earlier A attempt (#0) must NOT clear current A attempt (#2)
    pending[1].reject(new Error('stale B'));
    pending[0].reject(new Error('stale A #1'));
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 'sA', mode: 'structured', status: 'exited' }, connected: true }), false);

    // Rejection of the active A attempt (#2) allows retry on next input
    pending[2].reject(new Error('active A #2'));
    await Promise.resolve();
    await Promise.resolve();
    assert.equal(ctrl.trigger({ hostId: 'h1', info: { id: 'sA', mode: 'structured', status: 'exited' }, connected: true }), true);
    assert.deepEqual(calls, [['h1', 'sA'], ['h1', 'sB'], ['h1', 'sA'], ['h1', 'sA']]);
  });
});

describe('isReviewSessionBusy', () => {
  test('distinguishes active review turns from idle prewarm starting states', () => {
    assert.equal(isReviewSessionBusy(undefined), false);
    assert.equal(isReviewSessionBusy(null), false);
    assert.equal(isReviewSessionBusy({ status: 'idle', lastSeq: 12 }), false);
    assert.equal(isReviewSessionBusy({ status: 'exited', lastSeq: 12, turn: { startedAt: 1, endedAt: 2 } }), false);
    assert.equal(isReviewSessionBusy({ status: 'error', lastSeq: 12 }), false);
    assert.equal(isReviewSessionBusy({ status: 'waiting-permission', lastSeq: 12 }), false);

    // Running is always busy
    assert.equal(isReviewSessionBusy({ status: 'running', lastSeq: 12 }), true);

    // Starting on initial cold review launch (lastSeq === 0) or with an open turn is busy
    assert.equal(isReviewSessionBusy({ status: 'starting', lastSeq: 0 }), true);
    assert.equal(isReviewSessionBusy({ status: 'starting', lastSeq: 12, turn: { startedAt: 10 } }), true);

    // Starting triggered by session.resume prewarm (ended prior turn or existing history without open turn) is NOT busy
    assert.equal(isReviewSessionBusy({ status: 'starting', lastSeq: 12, turn: { startedAt: 1, endedAt: 2 } }), false);
    assert.equal(isReviewSessionBusy({ status: 'starting', lastSeq: 12 }), false);
  });
});

describe('Composer and side-chat prewarm wiring', () => {
  test('all Composer hosts wire useSessionPrewarm into onPrewarm and hook syncs connected state', () => {
    const hosts = [
      'components/SessionView.tsx',
      'components/SideChatTab.tsx',
      'components/ReviewTab.tsx',
      'components/notes/NoteAiSidePane.tsx',
    ];
    for (const rel of hosts) {
      const src = fs.readFileSync(path.join(APP_SRC, rel), 'utf8');
      assert.match(src, /useSessionPrewarm/, `${rel} should use useSessionPrewarm`);
      assert.match(src, /onPrewarm=\{prewarm\}/, `${rel} should pass onPrewarm={prewarm} to <Composer>`);
    }

    const hookSrc = fs.readFileSync(path.join(APP_SRC, 'components/useSessionPrewarm.ts'), 'utf8');
    assert.match(hookSrc, /sync\(hostId,\s*info,\s*connected\)/);
    assert.match(hookSrc, /\[hostId,\s*info\?\.id,\s*info\?\.status,\s*connected\]/);
  });

  test('ReviewTab and FilePanel derive review busy state through isReviewSessionBusy', () => {
    const reviewSrc = fs.readFileSync(path.join(APP_SRC, 'components/ReviewTab.tsx'), 'utf8');
    assert.match(reviewSrc, /const busy = isReviewSessionBusy\(info\);/);

    const filePanelSrc = fs.readFileSync(path.join(APP_SRC, 'components/FilePanel.tsx'), 'utf8');
    assert.match(filePanelSrc, /const activeReviewBusy = isReviewSessionBusy\(activeReviewInfo\);/);
  });

  test('Composer triggers onPrewarm on typing, paste, drop, and attachment pickers, not on focus', () => {
    const src = fs.readFileSync(path.join(APP_SRC, 'components/Composer.tsx'), 'utf8');
    const onChangeBlock = src.slice(src.indexOf('onChange={(e) => {'), src.indexOf('onSelect={syncCaret}'));
    assert.match(onChangeBlock, /onPrewarm\?\.\(\)/);

    const onFocusBlock = src.slice(src.indexOf('onFocus={() => {'), src.indexOf('onPaste={(e) => {'));
    assert.doesNotMatch(onFocusBlock, /onPrewarm/, 'onFocus must not prewarm to avoid evicting other sessions when browsing');

    const onPasteBlock = src.slice(src.indexOf('onPaste={(e) => {'), src.indexOf('onKeyDown={onKeyDown}'));
    const preventCount = (onPasteBlock.match(/e\.preventDefault\(\)/g) ?? []).length;
    const prewarmCount = (onPasteBlock.match(/onPrewarm\?\.\(\)/g) ?? []).length;
    assert.equal(preventCount, 4, 'expected 4 preventDefault paste branches');
    assert.equal(prewarmCount, preventCount, 'each preventDefault paste branch must trigger onPrewarm');

    const onDropBlock = src.slice(src.indexOf('onDrop={(e) => {'), src.indexOf('{popOpen &&'));
    assert.match(onDropBlock, /if \(!connected\) return;\s*onPrewarm\?\.\(\);/);

    const attachBlock = src.slice(src.indexOf('const attach = (fs: Iterable<File>) => {'), src.indexOf('const uploadFile ='));
    assert.match(attachBlock, /if \(!list\.length\) return;\s*onPrewarm\?\.\(\);/);

    const pickBlock = src.slice(src.indexOf('const attachLocalDiskPaths = (paths: string[]'), src.indexOf('const attachFinderEntries ='));
    assert.match(pickBlock, /if \(!paths\.length\) return;\s*onPrewarm\?\.\(\);/);
  });
});
