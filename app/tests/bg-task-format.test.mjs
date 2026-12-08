import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { bgTasksHeaderKind, formatActivityDetail, isSubagentBgTask } from '../src/bgTaskFormat.ts';

describe('bgTaskFormat', () => {
  test('bgTasksHeaderKind distinguishes subagents-only, commands-only, and mixed lists', () => {
    assert.equal(bgTasksHeaderKind([]), 'tasks');
    assert.equal(
      bgTasksHeaderKind([
        { kind: 'local_agent', inspectable: true },
        { kind: 'local_agent', inspectable: true },
      ]),
      'subagents',
    );
    assert.equal(
      bgTasksHeaderKind([{ kind: 'local_bash' }, { kind: 'local_bash' }]),
      'commands',
    );
    assert.equal(
      bgTasksHeaderKind([
        { kind: 'local_agent', inspectable: true },
        { kind: 'local_bash' },
      ]),
      'tasks',
    );
    assert.equal(bgTasksHeaderKind([{ kind: 'timer' }]), 'tasks');
    assert.equal(isSubagentBgTask({ kind: 'local_agent' }), true);
    assert.equal(isSubagentBgTask({ kind: 'local_bash' }), false);
  });

  test('formatActivityDetail shortens repo-relative paths and normalizes line ranges', () => {
    const cwd = '/home/gcpadmin/.yi-console/worktrees/yi-console-9a291419/quiet-wren';
    assert.equal(
      formatActivityDetail(`${cwd}/docs/internals/sessions.md :1-60`, cwd),
      'docs/internals/sessions.md :1–60',
    );
    assert.equal(
      formatActivityDetail('D:\\git\\yi-console\\crates\\proto\\src\\lib.rs :15-120', 'd:\\git\\yi-console'),
      'crates/proto/src/lib.rs :15–120',
    );
    assert.equal(
      formatActivityDetail('/opt/very/deep/external/workspace/crates/proto/src/lib.rs', cwd),
      '…/proto/src/lib.rs',
    );
    assert.equal(
      formatActivityDetail('pytest tests/test_3d_exporter.py -q', cwd),
      'pytest tests/test_3d_exporter.py -q',
    );
  });

  test('formatActivityDetail recovers clean paths/commands from legacy complete and truncated JSON payloads', () => {
    const cwd = '/home/gcpadmin/.yi-console/worktrees/yi-console-9a291419/quiet-wren';
    assert.equal(
      formatActivityDetail(
        JSON.stringify({ ByteOffset: 46080, EndLine: 60, Path: `${cwd}/docs/internals/sessions.md` }),
        cwd,
      ),
      'docs/internals/sessions.md :1–60',
    );
    // Truncated JSON from older daemon (mid-string cutoff, no closing quote or brace)
    assert.equal(
      formatActivityDetail(
        `{"ByteOffset":46080,"EndLine":60,"Path":"/home/gcpadmin/.yi-console/worktrees/yi-console-9a291419/quiet-wren/docs/inter`,
        cwd,
      ),
      'docs/inter :1–60',
    );
    // Truncated Windows paths containing \node_modules, \tests, \readme must not corrupt backslashes via multi-pass unescape
    assert.equal(
      formatActivityDetail(
        '{"EndLine":40,"Path":"D:\\\\git\\\\node_modules\\\\tests\\\\readme',
        'D:\\git',
      ),
      'node_modules/tests/readme :1–40',
    );
    assert.equal(
      formatActivityDetail('{"CommandLine":"echo hello\\nworld\\t!","WaitMsBeforeAsync":5000}', cwd),
      'echo hello world !',
    );
    assert.equal(
      formatActivityDetail('{"CommandLine":"git status --short","WaitMsBeforeAsync":5000}', cwd),
      'git status --short',
    );
    // Valid JSON with unrecognized keys preserves the compact payload instead of blanking it out (empty {} still collapses)
    assert.equal(formatActivityDetail('{"ids":["a","b"]}', cwd), '{"ids":["a","b"]}');
    assert.equal(formatActivityDetail('{}', cwd), '');
  });
});
