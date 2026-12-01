import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import {
  createCompactTracker,
  isCompactLive,
  isCompactingAtTail,
} from '../src/compactTimeline.ts';

function runEvents(events, allowPostTurnCompact = false) {
  const items = [];
  const compact = createCompactTracker(allowPostTurnCompact);
  for (const e of events) {
    const key = `e${e.seq}`;
    switch (e.kind) {
      case 'user_message':
        items.push({ k: 'user', key, seq: e.seq, text: e.text, ts: e.ts });
        break;
      case 'assistant_text':
        items.push({ k: 'text', key, ts: e.ts, text: e.text, id: e.id });
        break;
      case 'tool_call':
        items.push({ k: 'tool', key, id: e.id, ts: e.ts, name: e.name });
        break;
      case 'handoff':
        compact.close();
        items.push({ k: 'handoff', key, ev: e });
        break;
      case 'account_switched':
        compact.close();
        items.push({ k: 'account_switched', key, ev: e });
        break;
      case 'interrupted':
        compact.close();
        items.push({ k: 'note', key, text: 'interrupted' });
        break;
      case 'status':
        if (e.status === 'starting' || e.status === 'error' || e.status === 'exited') compact.close();
        if (e.status === 'exited') items.push({ k: 'note', key, text: 'exited' });
        break;
      case 'compact': {
        const item = compact.onCompact(key, e);
        if (item) items.push(item);
        break;
      }
      case 'turn_end':
        compact.onTurnEnd(e.stopReason);
        items.push({ k: 'turn', key, seq: e.seq, ts: e.ts });
        break;
    }
  }
  return { items, activeCompactKey: compact.active?.key ?? null };
}

describe('compactTimeline', () => {
  test('1. normal compaction replaces start in place and computes or preserves durationMs', () => {
    const computed = runEvents([
      { seq: 1, ts: 1000, kind: 'user_message', text: '/compact' },
      { seq: 2, ts: 2000, kind: 'compact', phase: 'start' },
      { seq: 3, ts: 9500, kind: 'compact', phase: 'done', trigger: 'manual' },
      { seq: 4, ts: 10000, kind: 'turn_end', stopReason: 'end_turn' },
    ]);
    assert.equal(computed.activeCompactKey, null);
    const compactsA = computed.items.filter((x) => x.k === 'compact');
    assert.equal(compactsA.length, 1);
    assert.equal(compactsA[0].key, 'e2');
    assert.equal(compactsA[0].ev.phase, 'done');
    assert.equal(compactsA[0].ev.trigger, 'manual');
    assert.equal(compactsA[0].ev.durationMs, 7500);

    const preserved = runEvents([
      { seq: 1, ts: 1000, kind: 'compact', phase: 'start' },
      { seq: 2, ts: 9000, kind: 'compact', phase: 'done', trigger: 'auto', preTokens: 170000, postTokens: 42000, durationMs: 12000 },
    ]);
    assert.equal(preserved.activeCompactKey, null);
    assert.equal(preserved.items[0].ev.durationMs, 12000);
    assert.equal(preserved.items[0].ev.preTokens, 170000);
    assert.equal(preserved.items[0].ev.postTokens, 42000);
  });

  test('2. repeated start within the same turn is deduplicated', () => {
    const { items, activeCompactKey } = runEvents([
      { seq: 1, ts: 1000, kind: 'user_message', text: 'go' },
      { seq: 2, ts: 2000, kind: 'compact', phase: 'start' },
      { seq: 3, ts: 32000, kind: 'compact', phase: 'start' },
    ]);
    assert.equal(activeCompactKey, 'e2');
    const compacts = items.filter((x) => x.k === 'compact');
    assert.equal(compacts.length, 1);
    assert.equal(compacts[0].key, 'e2');
    assert.equal(isCompactLive('e2', activeCompactKey, 'claude', 'running'), true);
    assert.equal(isCompactLive('e2', activeCompactKey, 'claude', 'starting'), false);
  });

  test('3. interrupted compaction closes active key so it never resurrects as live on later turns', () => {
    const { items, activeCompactKey } = runEvents([
      { seq: 1, ts: 1000, kind: 'user_message', text: 'turn 1' },
      { seq: 2, ts: 2000, kind: 'compact', phase: 'start' },
      { seq: 3, ts: 5000, kind: 'turn_end', stopReason: 'interrupted' },
      { seq: 4, ts: 6000, kind: 'user_message', text: 'turn 2 normal' },
      { seq: 5, ts: 7000, kind: 'tool_call', id: 't1', name: 'Bash' },
    ]);
    assert.equal(activeCompactKey, null);
    const c1 = items.find((x) => x.k === 'compact');
    assert.equal(c1.ev.phase, 'start');
    assert.equal(isCompactLive(c1.key, activeCompactKey, 'claude', 'running'), false);
    assert.equal(isCompactLive(c1.key, activeCompactKey, 'kiro', 'idle'), false);
  });

  test('4. subsequent turn compaction stays isolated from prior interrupted compaction', () => {
    const mid = runEvents([
      { seq: 1, ts: 1000, kind: 'user_message', text: 'turn 1' },
      { seq: 2, ts: 2000, kind: 'compact', phase: 'start' },
      { seq: 3, ts: 5000, kind: 'turn_end', stopReason: 'interrupted' },
      { seq: 4, ts: 6000, kind: 'user_message', text: 'turn 2' },
      { seq: 5, ts: 7000, kind: 'compact', phase: 'start' },
    ]);
    assert.equal(mid.activeCompactKey, 'e5');
    const midCompacts = mid.items.filter((x) => x.k === 'compact');
    assert.equal(midCompacts.length, 2);
    assert.equal(isCompactLive('e2', mid.activeCompactKey, 'claude', 'running'), false);
    assert.equal(isCompactLive('e5', mid.activeCompactKey, 'claude', 'running'), true);

    const done = runEvents([
      { seq: 1, ts: 1000, kind: 'user_message', text: 'turn 1' },
      { seq: 2, ts: 2000, kind: 'compact', phase: 'start' },
      { seq: 3, ts: 5000, kind: 'turn_end', stopReason: 'interrupted' },
      { seq: 4, ts: 6000, kind: 'user_message', text: 'turn 2' },
      { seq: 5, ts: 7000, kind: 'compact', phase: 'start' },
      { seq: 6, ts: 15000, kind: 'compact', phase: 'done', trigger: 'auto', durationMs: 8000 },
      { seq: 7, ts: 16000, kind: 'turn_end', stopReason: 'end_turn' },
    ]);
    assert.equal(done.activeCompactKey, null);
    const doneCompacts = done.items.filter((x) => x.k === 'compact');
    assert.equal(doneCompacts.length, 2);
    assert.equal(doneCompacts[0].ev.phase, 'start');
    assert.equal(doneCompacts[1].ev.phase, 'done');
    assert.equal(doneCompacts[1].ev.durationMs, 8000);
  });

  test('5. dropped-start done in Turn 2 does not overwrite Turn 1 interrupted start', () => {
    const { items, activeCompactKey } = runEvents([
      { seq: 1, ts: 1000, kind: 'user_message', text: 'turn 1' },
      { seq: 2, ts: 2000, kind: 'compact', phase: 'start' },
      { seq: 3, ts: 5000, kind: 'turn_end', stopReason: 'interrupted' },
      { seq: 4, ts: 6000, kind: 'user_message', text: 'turn 2' },
      { seq: 5, ts: 15000, kind: 'compact', phase: 'done', trigger: 'auto' },
    ]);
    assert.equal(activeCompactKey, null);
    const compacts = items.filter((x) => x.k === 'compact');
    assert.equal(compacts.length, 2);
    assert.equal(compacts[0].key, 'e2');
    assert.equal(compacts[0].ev.phase, 'start');
    assert.equal(compacts[1].key, 'e5');
    assert.equal(compacts[1].ev.phase, 'done');
    assert.equal(compacts[1].ev.durationMs, undefined);
  });

  test('6. restart interrupted, status starting/error/exited, handoff, and account_switched all close open compaction', () => {
    for (const boundary of [
      { seq: 3, ts: 4000, kind: 'interrupted', reason: 'restart' },
      { seq: 3, ts: 4000, kind: 'status', status: 'starting' },
      { seq: 3, ts: 4000, kind: 'status', status: 'error', message: 'boom' },
      { seq: 3, ts: 4000, kind: 'status', status: 'exited' },
      { seq: 3, ts: 4000, kind: 'handoff', to: true, tool: 'codex', sessionId: 'other' },
      { seq: 3, ts: 4000, kind: 'account_switched', toId: 'a2', toLabel: 'A2', reason: 'manual', contextCarried: 'summary_injected' },
    ]) {
      const res = runEvents([
        { seq: 1, ts: 1000, kind: 'user_message', text: 'turn 1' },
        { seq: 2, ts: 2000, kind: 'compact', phase: 'start' },
        boundary,
        { seq: 4, ts: 5000, kind: 'user_message', text: 'turn 2' },
        { seq: 5, ts: 9000, kind: 'compact', phase: 'done', trigger: 'auto' },
      ]);
      assert.equal(res.activeCompactKey, null);
      const compacts = res.items.filter((x) => x.k === 'compact');
      assert.equal(compacts.length, 2, `boundary ${boundary.kind} should prevent overwriting start`);
      assert.equal(compacts[0].ev.phase, 'start');
      assert.equal(compacts[1].ev.phase, 'done');
    }
  });

  test('7. Kiro post-turn idle compaction stays live on idle and across cancelled queued prompt, then closes on next turn, starting, or exit', () => {
    const idleOpen = runEvents(
      [
        { seq: 1, ts: 1000, kind: 'user_message', text: '/compact' },
        { seq: 2, ts: 1500, kind: 'turn_end', stopReason: 'end_turn' },
        { seq: 3, ts: 2000, kind: 'compact', phase: 'start' },
      ],
      true,
    );
    assert.equal(idleOpen.activeCompactKey, 'e3');
    assert.equal(isCompactLive('e3', idleOpen.activeCompactKey, 'kiro', 'idle'), true);
    assert.equal(isCompactLive('e3', idleOpen.activeCompactKey, 'kiro', 'starting'), false);

    // Cancelling a held queued prompt while Kiro is compacting emits TurnEnd('cancelled'), which keeps it open
    const cancelledWait = runEvents(
      [
        { seq: 1, ts: 1000, kind: 'user_message', text: '/compact' },
        { seq: 2, ts: 1500, kind: 'turn_end', stopReason: 'end_turn' },
        { seq: 3, ts: 2000, kind: 'compact', phase: 'start' },
        { seq: 4, ts: 3000, kind: 'turn_end', stopReason: 'cancelled' },
      ],
      true,
    );
    assert.equal(cancelledWait.activeCompactKey, 'e3');
    assert.equal(isCompactLive('e3', cancelledWait.activeCompactKey, 'kiro', 'idle'), true);

    // Subsequent completed turn, process restart (starting -> idle), or exit closes an orphaned Kiro compaction
    const closedByNextTurn = runEvents(
      [
        { seq: 1, ts: 1000, kind: 'user_message', text: '/compact' },
        { seq: 2, ts: 1500, kind: 'turn_end', stopReason: 'end_turn' },
        { seq: 3, ts: 2000, kind: 'compact', phase: 'start' },
        { seq: 4, ts: 4000, kind: 'user_message', text: 'next' },
        { seq: 5, ts: 5000, kind: 'turn_end', stopReason: 'end_turn' },
      ],
      true,
    );
    assert.equal(closedByNextTurn.activeCompactKey, null);
    assert.equal(isCompactLive('e3', closedByNextTurn.activeCompactKey, 'kiro', 'idle'), false);

    const closedByStarting = runEvents(
      [
        { seq: 1, ts: 1000, kind: 'user_message', text: '/compact' },
        { seq: 2, ts: 1500, kind: 'turn_end', stopReason: 'end_turn' },
        { seq: 3, ts: 2000, kind: 'compact', phase: 'start' },
        { seq: 4, ts: 4000, kind: 'status', status: 'starting' },
        { seq: 5, ts: 4500, kind: 'status', status: 'idle' },
      ],
      true,
    );
    assert.equal(closedByStarting.activeCompactKey, null);
    assert.equal(isCompactLive('e3', closedByStarting.activeCompactKey, 'kiro', 'idle'), false);

    const closedByExit = runEvents(
      [
        { seq: 1, ts: 1000, kind: 'user_message', text: '/compact' },
        { seq: 2, ts: 1500, kind: 'turn_end', stopReason: 'end_turn' },
        { seq: 3, ts: 2000, kind: 'compact', phase: 'start' },
        { seq: 4, ts: 4000, kind: 'status', status: 'exited' },
      ],
      true,
    );
    assert.equal(closedByExit.activeCompactKey, null);
    assert.equal(isCompactLive('e3', closedByExit.activeCompactKey, 'kiro', 'idle'), false);
  });

  test('8. Antigravity direct done without start pushes cleanly without clobbering abandoned start', () => {
    const { items, activeCompactKey } = runEvents([
      { seq: 1, ts: 1000, kind: 'user_message', text: '/compact' },
      { seq: 2, ts: 2000, kind: 'compact', phase: 'start' },
      { seq: 3, ts: 4000, kind: 'turn_end', stopReason: 'interrupted' },
      { seq: 4, ts: 5000, kind: 'user_message', text: 'continue' },
      { seq: 5, ts: 9000, kind: 'compact', phase: 'done', trigger: 'auto', preTokens: 120000, postTokens: 30000, durationMs: 4000 },
    ]);
    assert.equal(activeCompactKey, null);
    const compacts = items.filter((x) => x.k === 'compact');
    assert.equal(compacts.length, 2);
    assert.equal(compacts[0].ev.phase, 'start');
    assert.equal(compacts[1].ev.phase, 'done');
    assert.equal(compacts[1].ev.preTokens, 120000);
  });

  test('9. isCompactingAtTail handles active tail, steering user messages, and non-tail states', () => {
    assert.equal(
      isCompactingAtTail([{ k: 'user', key: 'e1' }, { k: 'compact', key: 'e2' }], 'e2'),
      true,
    );
    assert.equal(
      isCompactingAtTail([{ k: 'compact', key: 'e2' }, { k: 'user', key: 'e3' }], 'e2'),
      true,
    );
    assert.equal(
      isCompactingAtTail([{ k: 'compact', key: 'e2' }, { k: 'tool', key: 'e4' }], 'e2'),
      false,
    );
    assert.equal(
      isCompactingAtTail([{ k: 'compact', key: 'e2' }, { k: 'text', key: 'e4' }], 'e2'),
      false,
    );
    assert.equal(
      isCompactingAtTail([{ k: 'compact', key: 'e2' }, { k: 'turn', key: 'e4' }], 'e2'),
      false,
    );
    assert.equal(isCompactingAtTail([{ k: 'compact', key: 'e2' }], null), false);
    assert.equal(isCompactingAtTail([{ k: 'compact', key: 'e2' }], 'e9'), false);
  });
});
