import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  chatPendingSummary,
  fallbackReadyTasks,
  needsYouCount,
  pendingInteractions,
  prioritizeBoardPending,
  questionTasks,
  taskReadyRowToEvent,
  visibleAttention,
} from '../src/botPending.ts';

function makeTask(overrides = {}) {
  return {
    id: 'tsk_1',
    botId: 'bot_1',
    host: 'local',
    sessionId: 'sess_task_1',
    state: 'ready',
    title: 'Add Devin AI Agent',
    eventIds: [],
    threads: [],
    cwd: '/tmp/wt',
    workspace: '/tmp/repo',
    worktree: { path: '/tmp/wt', branch: 'feat/add-devin-agent', repo: '/tmp/repo' },
    spec: { mode: 'worktree' },
    lastReport: { state: 'ready', summary: 'All tests passed', at: 1000 },
    hold: false,
    manual: false,
    createdAt: 500,
    ...overrides,
  };
}

function makeInteraction(overrides = {}) {
  return {
    id: 'int_1',
    botId: 'bot_1',
    taskId: null,
    kind: 'confirm',
    state: 'pending',
    title: 'Confirm action',
    summary: 'Please approve',
    createdAt: 1000,
    ...overrides,
  };
}

describe('botPending helpers', () => {
  test('new daemon task_ready interaction deduplicates ready task and legacy attention with exact badge parity', () => {
    const task = makeTask();
    const inter = makeInteraction({
      id: 'int_ready_1',
      kind: 'task_ready',
      taskId: task.id,
      title: task.title,
      summary: 'All tests passed',
      expiresAt: null,
    });
    const bot = {
      interactions: [inter],
      tasks: [task],
      attention: [
        { id: 'at_dup', taskId: task.id, source: 'task', text: 'Add Devin AI Agent (ready): All tests passed', urgency: 'normal', at: 1000 },
      ],
    };

    assert.equal(pendingInteractions(bot).length, 1);
    assert.deepEqual(fallbackReadyTasks(bot), []);
    assert.deepEqual(visibleAttention(bot), []);
    assert.equal(needsYouCount(bot), 1);

    const summary = chatPendingSummary(bot);
    assert.equal(summary.total, 1);
    assert.equal(summary.approvals, 0);
    assert.equal(summary.reviews, 1);
    // Exact parity: Sidebar needsYouCount === BotView chat banner + BotView otherNeedsTotal
    const otherNeedsTotal = questionTasks(bot).length + visibleAttention(bot).length;
    assert.equal(otherNeedsTotal, 0);
    assert.equal(summary.total + otherNeedsTotal, needsYouCount(bot));
  });

  test('legacy daemon ready task with (ready) attention row projects once to chat and hides duplicate attention', () => {
    const task = makeTask();
    const bot = {
      interactions: [],
      tasks: [task],
      attention: [
        { id: 'at_legacy_ready', taskId: task.id, source: 'task', text: 'Add Devin AI Agent (ready): All tests passed', urgency: 'normal', at: 1000 },
      ],
    };

    assert.equal(fallbackReadyTasks(bot).length, 1);
    assert.deepEqual(visibleAttention(bot), []);
    assert.equal(needsYouCount(bot), 1);

    const summary = chatPendingSummary(bot);
    assert.equal(summary.total, 1);
    assert.equal(summary.approvals, 0);
    assert.equal(summary.reviews, 1);
    assert.equal(summary.total + visibleAttention(bot).length, needsYouCount(bot));

    const ev = taskReadyRowToEvent('bot_1', task, { defaultSummary: 'Ready', markDone: 'Mark done' });
    assert.equal(ev.interactionId, 'ready:tsk_1');
    assert.equal(ev.interactionKind, 'task_ready');
    assert.equal(ev.state, 'pending');
    assert.equal(ev.expiresAt, null);
    assert.equal(ev.meta?.fallbackTaskReady, true);
    assert.equal(ev.meta?.branch, 'feat/add-devin-agent');
    assert.equal(ev.meta?.hasWorktree, true);
  });

  test('mixed approvals, task reviews, failed task alert, and system alert keep exact non-overlapping counts', () => {
    const readyNew = makeTask({ id: 'tsk_ready_new' });
    const readyLegacy = makeTask({ id: 'tsk_ready_legacy', lastReport: { state: 'ready', summary: 'Legacy ready', at: 900 } });
    const failedTask = makeTask({ id: 'tsk_failed', state: 'failed' });
    const interApproval = makeInteraction({ id: 'int_app', kind: 'reply', createdAt: 100 });
    const interReady = makeInteraction({ id: 'int_ready', kind: 'task_ready', taskId: 'tsk_ready_new', createdAt: 200 });
    const interSettled = makeInteraction({ id: 'int_done', kind: 'task_ready', taskId: 'tsk_ready_legacy', state: 'resolved', createdAt: 150 });

    const bot = {
      interactions: [interApproval, interReady, interSettled],
      tasks: [readyNew, readyLegacy, failedTask],
      attention: [
        { id: 'at_dup_legacy', taskId: 'tsk_ready_legacy', source: 'task', text: 'dup ready', urgency: 'normal', at: 900 },
        { id: 'at_failed', taskId: 'tsk_failed', source: 'task', text: 'Task failed', urgency: 'high', at: 1100 },
        { id: 'at_sys', taskId: null, source: 'system', text: 'Outbox failed', urgency: 'high', at: 1200 },
      ],
    };

    const summary = chatPendingSummary(bot);
    assert.equal(summary.approvals, 1);
    assert.equal(summary.reviews, 2); // 1 task_ready interaction + 1 fallback legacy ready task
    assert.equal(summary.total, 3);
    assert.deepEqual(
      visibleAttention(bot).map((a) => a.id),
      ['at_failed', 'at_sys'],
    );
    assert.equal(needsYouCount(bot), 5);
    assert.equal(summary.total + questionTasks(bot).length + visibleAttention(bot).length, needsYouCount(bot));
  });

  test('prioritizeBoardPending puts time-sensitive approvals ahead of older task_ready cards, reports overflow, and surfaces legacy ready fallback', () => {
    const oldReady1 = makeTask({ id: 'tsk_r1', title: 'Old ready 1' });
    const oldReady2 = makeTask({ id: 'tsk_r2', title: 'Old ready 2' });
    const legacyReady = makeTask({ id: 'tsk_legacy', title: 'Legacy ready' });

    const interOldReady1 = makeInteraction({ id: 'int_r1', kind: 'task_ready', taskId: 'tsk_r1', createdAt: 100 });
    const interOldReady2 = makeInteraction({ id: 'int_r2', kind: 'task_ready', taskId: 'tsk_r2', createdAt: 200 });
    const interUrgentApproval = makeInteraction({ id: 'int_app_new', kind: 'tool', createdAt: 900 });
    const interUrgentReply = makeInteraction({ id: 'int_reply_newer', kind: 'reply', createdAt: 950 });

    // Even with 2 older task_ready interactions, both newer time-sensitive approvals take the top 2 slots
    const bot = {
      interactions: [interOldReady1, interOldReady2, interUrgentApproval, interUrgentReply],
      tasks: [oldReady1, oldReady2, legacyReady],
      attention: [],
    };
    const slice = prioritizeBoardPending(bot, 2);
    assert.equal(slice.total, 5);
    assert.equal(slice.overflow, 3);
    assert.deepEqual(
      slice.shown.map((x) => (x.kind === 'interaction' ? x.item.id : `fb:${x.task.id}`)),
      ['int_app_new', 'int_reply_newer'],
    );

    // With 1 approval + 1 legacy ready task (old daemon, zero interactions for legacy task), both show cleanly
    const legacyBot = {
      interactions: [interUrgentApproval],
      tasks: [legacyReady],
      attention: [{ id: 'at_legacy', taskId: 'tsk_legacy', source: 'task', text: 'dup', urgency: 'normal', at: 100 }],
    };
    const legacySlice = prioritizeBoardPending(legacyBot, 2);
    assert.equal(legacySlice.total, 2);
    assert.equal(legacySlice.overflow, 0);
    assert.deepEqual(
      legacySlice.shown.map((x) => (x.kind === 'interaction' ? x.item.id : `fb:${x.task.id}`)),
      ['int_app_new', 'fb:tsk_legacy'],
    );
  });

  test('approval card CSS enforces container containment and wrapping for narrow panes', () => {
    const cssPath = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../src/styles/bots.css');
    const css = fs.readFileSync(cssPath, 'utf8');
    const block = (sel) => {
      const idx = css.indexOf(`${sel} {`);
      assert.notEqual(idx, -1, `missing selector ${sel}`);
      const end = css.indexOf('}', idx);
      return css.slice(idx, end + 1);
    };

    const card = block('.bot-approval');
    assert.match(card, /max-width:\s*100%/);
    assert.match(card, /min-width:\s*0/);
    assert.match(card, /container-type:\s*inline-size/);

    const actions = block('.bot-approval-actions');
    assert.match(actions, /flex-wrap:\s*wrap/);

    const options = block('.bot-approval-options');
    assert.match(options, /flex-wrap:\s*wrap/);

    const optBtn = block('.bot-approval-options .btn');
    assert.match(optBtn, /white-space:\s*normal/);
    assert.match(optBtn, /max-width:\s*100%/);

    assert.match(css, /@container\s+bot-card\s*\(max-width:\s*480px\)/);
    assert.match(css, /@container\s+bot-card\s*\(max-width:\s*420px\)/);
  });
});
