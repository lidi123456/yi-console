import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  isAiTool,
  isToolAllowedInMode,
  pickFallbackTool,
  reconcileSelectedTool,
  resolveInitialTool,
  selectableTools,
} from '../src/newSessionTools.ts';

const ALL_KINDS = [
  'claude',
  'codex',
  'cursor',
  'kiro',
  'qoder',
  'codebuddy',
  'antigravity',
  'opencode',
  'pi',
  'acp',
  'shell',
  'files',
  'browser',
];

function makeTools(available) {
  return ALL_KINDS.map((kind) => ({
    kind,
    available: available.includes(kind),
    path: null,
    version: null,
    structured: isAiTool(kind),
  }));
}

describe('newSessionTools', () => {
  test('ordinary mode hides uninstalled tools and keeps installed AI tools, shell, files, and browser', () => {
    const tools = makeTools(['codex', 'antigravity', 'shell', 'files', 'browser']);
    const list = selectableTools(tools, {});
    assert.deepEqual(
      list.map((t) => t.kind),
      ['codex', 'antigravity', 'shell', 'files', 'browser'],
    );
    assert.equal(isToolAllowedInMode('claude', {}), true);
    assert.equal(isToolAllowedInMode('files', {}), true);
    assert.equal(isToolAllowedInMode('browser', {}), true);
    assert.equal(isToolAllowedInMode('browser', { handoffFrom: 'claude' }), false);
    assert.equal(isToolAllowedInMode('browser', { isBot: true }), false);
  });

  test('ordinary mode with zero AI tools defaults to files (not shell)', () => {
    const tools = makeTools(['shell', 'files']);
    assert.deepEqual(
      selectableTools(tools, {}).map((t) => t.kind),
      ['shell', 'files'],
    );
    assert.equal(pickFallbackTool(tools, {}), 'files');
    assert.equal(
      resolveInitialTool({
        lastTool: 'claude',
        tools,
        ctx: {},
      }),
      'files',
    );
    assert.equal(reconcileSelectedTool('claude', tools, {}), 'files');
  });

  test('ordinary mode preserves installed lastTool and falls back to first installed AI tool when uninstalled', () => {
    const tools = makeTools(['codex', 'qoder', 'shell', 'files']);
    assert.equal(resolveInitialTool({ lastTool: 'shell', tools, ctx: {} }), 'shell');
    assert.equal(resolveInitialTool({ lastTool: 'files', tools, ctx: {} }), 'files');
    assert.equal(resolveInitialTool({ lastTool: 'qoder', tools, ctx: {} }), 'qoder');
    assert.equal(resolveInitialTool({ lastTool: 'claude', tools, ctx: {} }), 'codex');
  });

  test('host switching via reconcileSelectedTool falls back to first installed AI tool or files', () => {
    const hostWithCodex = makeTools(['codex', 'shell', 'files']);
    const hostWithNoAi = makeTools(['shell', 'files']);

    assert.equal(reconcileSelectedTool('claude', hostWithCodex, {}), 'codex');
    assert.equal(reconcileSelectedTool('codex', hostWithCodex, {}), 'codex');
    assert.equal(reconcileSelectedTool('claude', hostWithNoAi, {}), 'files');
    assert.equal(reconcileSelectedTool('shell', hostWithNoAi, {}), 'shell');
  });

  test('handoff mode hides uninstalled tools, shell, files, and handoffFrom; honors handoffAvoid on init only', () => {
    const tools = makeTools(['claude', 'codex', 'cursor', 'shell', 'files']);
    const ctx = { handoffFrom: 'claude', handoffAvoid: ['codex'] };

    assert.deepEqual(
      selectableTools(tools, ctx).map((t) => t.kind),
      ['codex', 'cursor'],
    );

    // Avoided tool is skipped on initial selection when a non-avoided installed AI tool exists.
    assert.equal(resolveInitialTool({ lastTool: 'codex', tools, ctx }), 'cursor');
    assert.equal(resolveInitialTool({ lastTool: 'claude', tools, ctx }), 'cursor');

    // Manual pick of an avoided installed tool is preserved by reconcileSelectedTool.
    assert.equal(reconcileSelectedTool('codex', tools, ctx), 'codex');

    // Falls back to the avoided tool when it is the only remaining installed AI tool.
    const onlyAvoided = makeTools(['claude', 'codex', 'shell', 'files']);
    assert.equal(resolveInitialTool({ lastTool: 'claude', tools: onlyAvoided, ctx }), 'codex');
    assert.equal(pickFallbackTool(onlyAvoided, ctx), 'codex');

    // Returns empty list / null fallback when no other AI tool is installed.
    const noOther = makeTools(['claude', 'shell', 'files']);
    assert.deepEqual(selectableTools(noOther, ctx), []);
    assert.equal(pickFallbackTool(noOther, ctx), null);
  });

  test('bot mode hides uninstalled tools, shell, and files, and never gets stuck on files/shell', () => {
    const ctx = { isBot: true };
    const withAi = makeTools(['cursor', 'shell', 'files']);
    assert.deepEqual(
      selectableTools(withAi, ctx).map((t) => t.kind),
      ['cursor'],
    );
    assert.equal(resolveInitialTool({ lastTool: 'files', tools: withAi, ctx }), 'cursor');
    assert.equal(resolveInitialTool({ lastTool: 'shell', tools: withAi, ctx }), 'cursor');

    const withoutAi = makeTools(['shell', 'files']);
    assert.deepEqual(selectableTools(withoutAi, ctx), []);
    assert.equal(pickFallbackTool(withoutAi, ctx), null);
    assert.equal(resolveInitialTool({ lastTool: 'files', tools: withoutAi, ctx }), 'claude');
    assert.equal(resolveInitialTool({ lastTool: 'shell', tools: withoutAi, ctx }), 'claude');
  });

  test('resume mode keeps resumeTool/explicitTool even before or with tool list', () => {
    const tools = makeTools(['shell', 'files']);
    const ctx = { resumeId: 'sess-1', resumeTool: 'codex' };
    assert.equal(
      resolveInitialTool({
        explicitTool: 'codex',
        lastTool: 'claude',
        tools,
        ctx,
      }),
      'codex',
    );
    assert.equal(reconcileSelectedTool('codex', tools, ctx), 'codex');
  });

  test('custom acp tool is allowed in ordinary and cross-acp handoff modes, excluded from bot mode', () => {
    const tools = makeTools(['acp', 'shell', 'files']);
    assert.equal(isAiTool('acp'), true);
    assert.equal(isToolAllowedInMode('acp', {}), true);
    assert.equal(isToolAllowedInMode('acp', { isBot: true }), false);
    assert.equal(isToolAllowedInMode('acp', { handoffFrom: 'claude' }), true);
    assert.equal(isToolAllowedInMode('acp', { handoffFrom: 'acp', hasOtherAcpAgent: false }), false);
    assert.equal(isToolAllowedInMode('acp', { handoffFrom: 'acp', hasOtherAcpAgent: true }), true);
    assert.deepEqual(
      selectableTools(tools, { isBot: true }).map((t) => t.kind),
      [],
    );
    assert.equal(pickFallbackTool(tools, {}), 'acp');
  });
});
