import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  createBotNotifyDeduper,
  isChatBackedBotEvent,
  isViewingInteractionTarget,
} from '../src/botNotify.ts';

function rustTruncate(s, max) {
  const chars = [...s];
  if (chars.length <= max) return s;
  return `${chars.slice(0, max - 1).join('')}…`;
}

describe('botNotify helpers', () => {
  test('new daemon events with exact IDs deduplicate strictly by ID and allow rapid identical alerts', () => {
    let now = 10_000;
    const deduper = createBotNotifyDeduper({ windowMs: 3_000, now: () => now });

    // bots.interaction exact ID dedup + distinct IDs with identical title/summary both pass
    const i1 = { type: 'bots.interaction', id: 'int_1', botId: 'bot_1', title: 'Deploy?', summary: 'Push v1' };
    const i2 = { type: 'bots.interaction', id: 'int_2', botId: 'bot_1', title: 'Deploy?', summary: 'Push v1' };
    assert.equal(deduper.shouldNotify('local', i1), true);
    assert.equal(deduper.shouldNotify('local', i1), false);
    assert.equal(deduper.shouldNotify('local', i2), true);

    // bots.notify with attentionId deduplicates exact ID and never suppresses distinct IDs with identical text
    const n1 = {
      type: 'bots.notify',
      attentionId: 'at_1',
      botId: 'bot_1',
      source: 'notify',
      title: 'OpsBot',
      body: 'Build green',
    };
    const n2 = { ...n1, attentionId: 'at_2' };
    assert.equal(deduper.shouldNotify('local', n1), true);
    assert.equal(deduper.shouldNotify('local', n1), false);
    assert.equal(deduper.shouldNotify('local', n2), true);

    // Fallback bots.attention carrying attentionId deduplicates exact ID across channels
    const a1 = {
      type: 'bots.attention',
      attentionId: 'at_1',
      botId: 'bot_1',
      source: 'notify',
      text: 'Build green',
    };
    const a3 = {
      type: 'bots.attention',
      attentionId: 'at_3',
      botId: 'bot_1',
      source: 'notify',
      text: 'Build green',
    };
    assert.equal(deduper.shouldNotify('local', a1), false);
    assert.equal(deduper.shouldNotify('local', a3), true);
    assert.equal(deduper.shouldNotify('local', a3), false);

    // After window expiry, exact ID is accepted again
    now += 3_001;
    assert.equal(deduper.shouldNotify('local', n1), true);
  });

  test('legacy remote daemon Pair A (interaction <-> notify) deduplicates in both arrival orders across truncation limits', () => {
    const cases = [
      { label: 'short', title: 'Confirm reply', summary: 'Send reply to Alice' },
      { label: 'empty summary', title: 'Approve action', summary: '' },
      { label: 'summary > 240 chars', title: 'Task needs decision', summary: 'A'.repeat(280) },
      { label: 'long title > 260 chars', title: `Approve ${'X'.repeat(265)}`, summary: 'Details here' },
      { label: 'ultra-long title >= 300 chars', title: `Ultra ${'Y'.repeat(310)}`, summary: 'Tail' },
    ];

    for (const c of cases) {
      let now = 50_000;
      const forward = createBotNotifyDeduper({ windowMs: 3_000, now: () => now });
      const interEv = {
        type: 'bots.interaction',
        id: `int_${c.label}`,
        botId: 'bot_legacy',
        title: c.title,
        summary: rustTruncate(c.summary, 240),
      };
      const notifyEv = {
        type: 'bots.notify',
        botId: 'bot_legacy',
        title: c.title,
        body: rustTruncate(`${c.title}: ${c.summary}`, 300),
      };

      assert.equal(forward.shouldNotify('ssh-1', interEv), true, `forward inter (${c.label})`);
      assert.equal(forward.shouldNotify('ssh-1', notifyEv), false, `forward notify suppressed (${c.label})`);

      const reverse = createBotNotifyDeduper({ windowMs: 3_000, now: () => now });
      assert.equal(reverse.shouldNotify('ssh-1', notifyEv), true, `reverse notify (${c.label})`);
      assert.equal(reverse.shouldNotify('ssh-1', interEv), false, `reverse inter suppressed (${c.label})`);

      // Beyond windowMs, events are allowed again
      now += 3_500;
      assert.equal(forward.shouldNotify('ssh-1', notifyEv), true, `expired window passes (${c.label})`);
    }
  });

  test('legacy remote daemon Pair B (attention <-> notify) deduplicates in both arrival orders across truncation and CRLF', () => {
    const cases = [
      { label: 'short', botName: 'DevBot', text: 'Deploy finished cleanly', sep: '\n' },
      { label: 'crlf', botName: 'DevBot', text: 'Check logs now', sep: '\r\n' },
      { label: 'body > 300 chars', botName: 'DevBot', text: 'Z'.repeat(360), sep: '\n' },
      { label: 'text > 500 chars', botName: 'DevBot', text: 'W'.repeat(560), sep: '\n' },
    ];

    for (const c of cases) {
      const now = 80_000;
      const attnEv = {
        type: 'bots.attention',
        botId: 'bot_legacy',
        text: rustTruncate(c.text, 500),
      };
      const notifyEv = {
        type: 'bots.notify',
        botId: 'bot_legacy',
        title: c.botName,
        body: rustTruncate(`${c.botName}${c.sep}${c.text}`, 300),
      };

      const forward = createBotNotifyDeduper({ windowMs: 3_000, now: () => now });
      assert.equal(forward.shouldNotify('ssh-2', attnEv), true, `forward attn (${c.label})`);
      assert.equal(forward.shouldNotify('ssh-2', notifyEv), false, `forward notify suppressed (${c.label})`);

      const reverse = createBotNotifyDeduper({ windowMs: 3_000, now: () => now });
      assert.equal(reverse.shouldNotify('ssh-2', notifyEv), true, `reverse notify (${c.label})`);
      assert.equal(reverse.shouldNotify('ssh-2', attnEv), false, `reverse attn suppressed (${c.label})`);
    }
  });

  test('distinct tasks sharing a title and consecutive identical legacy pairs never falsely suppress', () => {
    const now = 100_000;
    const deduper = createBotNotifyDeduper({ windowMs: 3_000, now: () => now });

    // Interleaved distinct short summaries ("Step 1" vs "Step 10") with identical title "Deploy" -> exactly 2 popups
    const events = [
      { type: 'bots.interaction', id: 'int_s1', botId: 'bot_1', title: 'Deploy', summary: 'Step 1' },
      { type: 'bots.interaction', id: 'int_s10', botId: 'bot_1', title: 'Deploy', summary: 'Step 10' },
      { type: 'bots.notify', botId: 'bot_1', title: 'Deploy', body: 'Deploy: Step 1' },
      { type: 'bots.notify', botId: 'bot_1', title: 'Deploy', body: 'Deploy: Step 10' },
    ];
    const results = events.map((ev) => deduper.shouldNotify('ssh-1', ev));
    assert.deepEqual(results, [true, true, false, false]);

    // Consecutive identical legacy (interaction, notify) pairs consume once per match -> exactly 2 popups
    const deduper2 = createBotNotifyDeduper({ windowMs: 3_000, now: () => now });
    const pair1Inter = { type: 'bots.interaction', id: 'int_p1', botId: 'bot_1', title: 'Approve', summary: 'Run job' };
    const pair1Notify = { type: 'bots.notify', botId: 'bot_1', title: 'Approve', body: 'Approve: Run job' };
    const pair2Inter = { type: 'bots.interaction', id: 'int_p2', botId: 'bot_1', title: 'Approve', summary: 'Run job' };
    const pair2Notify = { type: 'bots.notify', botId: 'bot_1', title: 'Approve', body: 'Approve: Run job' };
    assert.deepEqual(
      [pair1Inter, pair1Notify, pair2Inter, pair2Notify].map((ev) => deduper2.shouldNotify('ssh-1', ev)),
      [true, false, true, false],
    );
  });

  test('isChatBackedBotEvent protects legacy bots.notify system/failed alerts from chat suppression', () => {
    // New daemon bots.notify: only source === 'notify' without taskId is chat-backed
    assert.equal(isChatBackedBotEvent({ type: 'bots.notify', source: 'notify', taskId: null }), true);
    assert.equal(isChatBackedBotEvent({ type: 'bots.notify', source: 'notify', taskId: 'tsk_1' }), false);
    assert.equal(isChatBackedBotEvent({ type: 'bots.notify', source: 'task', taskId: 'tsk_1' }), false);
    assert.equal(isChatBackedBotEvent({ type: 'bots.notify', source: 'system', taskId: null }), false);
    // Legacy daemon bots.notify omits source: MUST return false so failed/system alerts are never suppressed
    assert.equal(isChatBackedBotEvent({ type: 'bots.notify' }), false);
    assert.equal(isChatBackedBotEvent({ type: 'bots.notify', source: undefined, taskId: undefined }), false);

    // bots.attention delegates to isChatBackedAttention
    assert.equal(isChatBackedBotEvent({ type: 'bots.attention', source: 'notify', taskId: null }), true);
    assert.equal(isChatBackedBotEvent({ type: 'bots.attention', source: undefined, taskId: null }), true);
    assert.equal(isChatBackedBotEvent({ type: 'bots.attention', source: 'system', taskId: null }), false);
    assert.equal(isChatBackedBotEvent({ type: 'bots.attention', source: 'task', taskId: 'tsk_1' }), false);
    assert.equal(isChatBackedBotEvent({ type: 'bots.interaction', source: 'notify' }), false);
  });

  test('multi-host isolation, clearHost, and clearAll keep host state independent', () => {
    const deduper = createBotNotifyDeduper({ windowMs: 3_000, now: () => 200_000 });
    const ev = {
      type: 'bots.notify',
      attentionId: 'at_same',
      botId: 'bot_1',
      source: 'notify',
      title: 'OpsBot',
      body: 'Ping',
    };
    const legacyInter = { type: 'bots.interaction', id: 'int_same', botId: 'bot_1', title: 'Confirm', summary: 'Go' };
    const legacyNotify = { type: 'bots.notify', botId: 'bot_1', title: 'Confirm', body: 'Confirm: Go' };

    assert.equal(deduper.shouldNotify('host-a', ev), true);
    assert.equal(deduper.shouldNotify('host-b', ev), true);
    assert.equal(deduper.shouldNotify('host-a', ev), false);
    assert.equal(deduper.shouldNotify('host-b', ev), false);

    assert.equal(deduper.shouldNotify('host-a', legacyInter), true);
    assert.equal(deduper.shouldNotify('host-b', legacyNotify), true);

    // clearHost('host-a') resets host-a only; host-b remains deduplicated
    deduper.clearHost('host-a');
    assert.equal(deduper.shouldNotify('host-a', ev), true);
    assert.equal(deduper.shouldNotify('host-b', ev), false);

    // clearAll() resets every host
    deduper.clearAll();
    assert.equal(deduper.shouldNotify('host-a', ev), true);
    assert.equal(deduper.shouldNotify('host-b', ev), true);
  });

  test('isViewingInteractionTarget suppresses only unobstructed foreground Bot or Task session views', () => {
    const base = {
      view: { kind: 'session', hostId: 'local', sessionId: 'sess_bot' },
      hostId: 'local',
      botSessionId: 'sess_bot',
      taskSessionId: 'sess_task',
      foreground: true,
      obstructed: false,
    };

    assert.equal(isViewingInteractionTarget(base), true);
    assert.equal(
      isViewingInteractionTarget({ ...base, view: { kind: 'session', hostId: 'local', sessionId: 'sess_task' } }),
      true,
    );
    // Background / unfocused window must NEVER suppress (so desktop notifications still fire)
    assert.equal(isViewingInteractionTarget({ ...base, foreground: false }), false);
    // Sidebar / command palette obstruction must NOT suppress
    assert.equal(isViewingInteractionTarget({ ...base, obstructed: true }), false);
    // Different host, different session, or non-session view must NOT suppress
    assert.equal(isViewingInteractionTarget({ ...base, hostId: 'remote-1' }), false);
    assert.equal(
      isViewingInteractionTarget({ ...base, view: { kind: 'session', hostId: 'local', sessionId: 'sess_other' } }),
      false,
    );
    assert.equal(isViewingInteractionTarget({ ...base, view: { kind: 'bot' } }), false);
  });
});
