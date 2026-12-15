import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { isSendMessageTool, resolveToolSubagentId, supportsSubagentReplay } from '../src/subagentTaskId.ts';

describe('subagentTaskId resolution', () => {
  test('never treats send_message or Recipient fields as child subagent spawns', () => {
    assert.equal(isSendMessageTool({ name: 'send_message' }), true);
    assert.equal(isSendMessageTool({ name: 'other', title: 'send_message' }), true);
    assert.equal(isSendMessageTool({ name: 'invoke_subagent' }), false);

    // Antigravity subagent reporting back to parent session id via send_message
    assert.equal(
      resolveToolSubagentId({
        name: 'send_message',
        input: { Recipient: '27a3c621-8e66-47a2-9fb4-1316a5e81f34', Message: 'All checks done.' },
        result: { output: 'Message sent to "27a3c621-8e66-47a2-9fb4-1316a5e81f34".', isError: false },
      }, null, 'antigravity'),
      null,
    );

    // Replay with generic name and send_message title, even if liveTaskId or _yiTaskId were present
    assert.equal(
      resolveToolSubagentId(
        {
          name: 'other',
          title: 'send_message',
          input: { _yiTaskId: 'parent-1', Recipient: 'parent-1', Message: 'Done' },
        },
        'live-1',
        'antigravity',
      ),
      null,
    );

    // Recipient / recipient alone must never resolve to a taskId on any tool
    assert.equal(
      resolveToolSubagentId({
        name: 'Task',
        input: { Recipient: '27a3c621-8e66-47a2-9fb4-1316a5e81f34', recipient: '27a3c621-8e66-47a2-9fb4-1316a5e81f34' },
      }, null, 'claude'),
      null,
    );
  });

  test('enforces token boundaries on output fallback and rejects non-add swarm / unsupported tools / multi-batches', () => {
    assert.equal(supportsSubagentReplay('claude'), true);
    assert.equal(supportsSubagentReplay('codex'), true);
    assert.equal(supportsSubagentReplay('antigravity'), true);
    assert.equal(supportsSubagentReplay('cursor'), false);
    assert.equal(supportsSubagentReplay('kiro'), false);
    assert.equal(supportsSubagentReplay('qoder'), false);
    assert.equal(supportsSubagentReplay('codebuddy'), false);

    // Substring identifiers like subtask_id / my_agent_id / parent-task_id must NOT match
    for (const output of [
      'Checked subtask_id: abc123 in report.',
      'Logged my_agent_id=xyz789 successfully.',
      'See parent-task_id: t999 for details.',
      'Refactored custom_agentId: c42.',
    ]) {
      assert.equal(
        resolveToolSubagentId({ name: 'Agent', input: { prompt: 'Inspect' }, result: { output, isError: false } }, null, 'claude'),
        null,
        `must not match: ${output}`,
      );
    }

    // Non-add swarm calls must never resolve even if output contains task_id
    for (const action of ['status', 'models', 'kill', 'title', 'model', '']) {
      assert.equal(
        resolveToolSubagentId(
          {
            name: 'swarm',
            input: action ? { action } : {},
            result: { output: 'task_id: worker_1', isError: false },
          },
          null,
          'antigravity',
        ),
        null,
        `swarm action=${action} must not bind`,
      );
    }

    // Unsupported session tools (Cursor, Kiro, Qoder, CodeBuddy) must not hijack rows via output regex or static fields
    for (const tool of ['cursor', 'kiro', 'qoder', 'codebuddy']) {
      assert.equal(
        resolveToolSubagentId(
          {
            name: 'Task',
            input: { prompt: 'Run', agentThreadId: 't-1' },
            result: { output: 'agentId: claude_sub_77', isError: false },
          },
          null,
          tool,
        ),
        null,
        `${tool} without live task must not bind`,
      );
      // Still allows explicit liveTaskId if daemon actually tracked an active background task
      assert.equal(
        resolveToolSubagentId({ name: 'Task', input: { prompt: 'Run' } }, 'live-9', tool),
        'live-9',
      );
    }

    // Multi-subagent batches must stay expandable inline instead of hijacking to one subagent
    assert.equal(
      resolveToolSubagentId(
        {
          name: 'spawn_agent',
          input: { receiverThreadIds: ['codex-rx-1', 'codex-rx-2'] },
        },
        null,
        'codex',
      ),
      null,
    );
    assert.equal(
      resolveToolSubagentId(
        {
          name: 'invoke_subagent',
          input: { Subagents: [{ Role: 'A', Prompt: '1' }, { Role: 'B', Prompt: '2' }] },
          result: { output: 'task_id: only_first', isError: false },
        },
        null,
        'antigravity',
      ),
      null,
    );
    assert.equal(
      resolveToolSubagentId(
        {
          name: 'swarm',
          input: { action: 'add', name: 'worker', n: 3, brief: 'Shard work' },
          result: { output: 'task_id: worker-1', isError: false },
        },
        null,
        'antigravity',
      ),
      null,
    );
  });

  test('resolves genuine single-subagent spawn ids across Claude, Codex, and Antigravity', () => {
    assert.equal(
      resolveToolSubagentId({ name: 'invoke_subagent', input: { Role: 'Inspector', _yiTaskId: 'agy-task-1' } }, null, 'antigravity'),
      'agy-task-1',
    );
    assert.equal(
      resolveToolSubagentId({ name: 'spawn_agent', input: { agentThreadId: 'codex-thread-9' } }, null, 'codex'),
      'codex-thread-9',
    );
    assert.equal(
      resolveToolSubagentId({ name: 'spawn_agent', input: { receiverThreadIds: ['codex-rx-2'] } }, null, 'codex'),
      'codex-rx-2',
    );
    assert.equal(
      resolveToolSubagentId(
        {
          name: 'Agent',
          input: { prompt: 'Run tests' },
          result: { output: 'Done.\nagentId: claude_sub_77', isError: false },
        },
        null,
        'claude',
      ),
      'claude_sub_77',
    );
    assert.equal(
      resolveToolSubagentId(
        {
          name: 'swarm',
          input: { action: 'add', name: 'helper', brief: 'Single worker' },
          result: { output: 'Spawned worker (task_id: swarm_helper_1)', isError: false },
        },
        null,
        'antigravity',
      ),
      'swarm_helper_1',
    );
    assert.equal(
      resolveToolSubagentId({ name: 'Agent', input: { prompt: 'Running' } }, 'live-sub-3', 'claude'),
      'live-sub-3',
    );
  });

  test('honors live capabilities.subagentLogReplay for open agents', () => {
    const syntheticAgents = [
      {
        id: 'acme-agent',
        displayName: 'Acme Agent',
        custom: false,
        enabled: true,
        available: true,
        capabilities: {
          structured: true,
          terminal: false,
          permissionModes: { structured: ['default'], terminal: [] },
          bypassRestart: 'never',
          midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
          effort: false,
          modelConfig: false,
          nativeFork: false,
          mcp: true,
          authMode: 'none',
          providerMultiCredential: false,
          quota: false,
          subagentLogReplay: true,
          nativeStatusline: false,
          history: { supported: false, localListable: false, localReadable: false },
          compact: { hideUserBubble: false, allowIdleActive: false },
          slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
          update: { canUpdate: false },
        },
      },
    ];
    assert.equal(supportsSubagentReplay('acme-agent'), false);
    assert.equal(supportsSubagentReplay('acme-agent', syntheticAgents), true);
    assert.equal(
      resolveToolSubagentId(
        { name: 'Agent', input: { prompt: 'Check' }, result: { output: 'agentId: acme_sub_1', isError: false } },
        null,
        'acme-agent',
        syntheticAgents,
      ),
      'acme_sub_1',
    );
  });
});
