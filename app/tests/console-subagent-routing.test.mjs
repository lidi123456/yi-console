import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseConsoleToolCall } from '../src/components/chat/consoleTool.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

describe('yi_console promoted tools and internal slash command UI wiring', () => {
  test('parseConsoleToolCall normalizes promoted spawn_subagent / wait_subagent across all CLI formats', () => {
    for (const [name, title, input] of [
      ['mcp__yi_console__spawn_subagent', '', { title: 'Audit auth', prompt: 'Check JWT', agent: 'codex' }],
      ['yi_console.spawn_subagent', '', { title: 'Audit auth', prompt: 'Check JWT' }],
      ['mcp_yi_console_spawn_subagent', '', { params: { title: 'Audit auth', prompt: 'Check JWT' } }],
      ['other', 'spawn_subagent (yi_console)', { title: 'Audit auth', prompt: 'Check JWT' }],
      ['DeferExecuteTool', '', { toolName: 'mcp__yi_console__spawn_subagent', title: 'Audit auth', prompt: 'Check JWT' }],
    ]) {
      const parsed = parseConsoleToolCall({ name, title, input });
      assert.ok(parsed, `expected match for ${name} / ${title}`);
      assert.equal(parsed.isGuide, false);
      assert.equal(parsed.domain, 'collab');
      assert.equal(parsed.action, 'spawn');
      assert.equal(parsed.args.title, 'Audit auth');
    }

    const waitParsed = parseConsoleToolCall({
      name: 'mcp__yi_console__wait_subagent',
      input: { runId: 'run-123', waitFor: 'all', cursor: 2 },
    });
    assert.ok(waitParsed);
    assert.equal(waitParsed.domain, 'collab');
    assert.equal(waitParsed.action, 'wait');
    assert.equal(waitParsed.args.runId, 'run-123');

    const callParsed = parseConsoleToolCall({
      name: 'mcp__yi_console__yi_call',
      input: { action: 'collab.diff', args: { taskId: 'task-9' } },
    });
    assert.ok(callParsed);
    assert.equal(callParsed.domain, 'collab');
    assert.equal(callParsed.action, 'diff');
    assert.equal(callParsed.args.taskId, 'task-9');

    const guideParsed = parseConsoleToolCall({
      name: 'yi_guide (yi_console)',
      input: { domain: 'collab' },
    });
    assert.ok(guideParsed);
    assert.equal(guideParsed.isGuide, true);
    assert.equal(guideParsed.domain, 'collab');

    assert.equal(parseConsoleToolCall({ name: 'invoke_subagent', input: { Prompt: 'x' } }), null);
    assert.equal(parseConsoleToolCall({ name: 'mcp__yi_console__unknown_shortcut', input: {} }), null);
  });

  test('Composer refreshes session.commands on permissionMode changes and groups console commands under Yi Console', () => {
    const composer = fs.readFileSync(path.join(APP_SRC, 'components/Composer.tsx'), 'utf8');
    assert.ok(
      composer.includes('info.permissionMode]),') || composer.includes('info.permissionMode]);'),
      'Composer session.commands effect must depend on info.permissionMode',
    );
    assert.ok(composer.includes("c.kind === 'console'"), 'Composer must group kind === console under Yi Console');
    assert.ok(composer.includes('subagentSlashDesc'), 'Composer must translate subagentSlashDesc');

    const enComposer = JSON.parse(fs.readFileSync(path.join(APP_SRC, 'locales/en/composer.json'), 'utf8'));
    const zhComposer = JSON.parse(fs.readFileSync(path.join(APP_SRC, 'locales/zh/composer.json'), 'utf8'));
    assert.ok(enComposer.subagentSlashDesc && zhComposer.subagentSlashDesc);

    const enChat = JSON.parse(fs.readFileSync(path.join(APP_SRC, 'locales/en/chatView.json'), 'utf8'));
    const zhChat = JSON.parse(fs.readFileSync(path.join(APP_SRC, 'locales/zh/chatView.json'), 'utf8'));
    for (const k of ['consoleToolCollab', 'consoleToolCollabSpawn', 'consoleToolCollabWait']) {
      assert.ok(enChat[k] && zhChat[k], `missing chatView i18n key: ${k}`);
    }

    const enErr = JSON.parse(fs.readFileSync(path.join(APP_SRC, 'locales/en/errors.json'), 'utf8'));
    const zhErr = JSON.parse(fs.readFileSync(path.join(APP_SRC, 'locales/zh/errors.json'), 'utf8'));
    assert.ok(enErr.console?.slashUnavailable?.includes('{{command}}'));
    assert.ok(zhErr.console?.slashUnavailable?.includes('{{command}}'));
  });
});
