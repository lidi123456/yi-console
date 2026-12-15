import { test } from 'node:test';
import assert from 'node:assert/strict';
import { canUseComputer } from '../src/computerUse.ts';
import { canUseBrowser } from '../src/browserUse.ts';
const chat = (tool = 'kiro') => ({ tool, mode: 'structured' });
const windows = { os: 'windows', arch: 'x86_64' };
test('all AI chat adapters share the Windows desktop entry', () => {
  for (const tool of ['claude', 'codex', 'cursor', 'kiro', 'qoder', 'codebuddy', 'antigravity', 'opencode', 'pi']) assert.equal(canUseComputer(windows, chat(tool)), true);
});
test('macOS hosts on either architecture show the entry, Linux hosts never do', () => {
  for (const arch of ['x86_64', 'aarch64']) assert.equal(canUseComputer({ os: 'macos', arch }, chat()), true);
  for (const arch of ['x86_64', 'aarch64']) assert.equal(canUseComputer({ os: 'linux', arch }, chat()), false);
});
test('unknown hosts, unsupported architectures and non-AI sessions are excluded', () => {
  assert.equal(canUseComputer(undefined, chat()), false);
  assert.equal(canUseComputer({ os: 'windows', arch: 'aarch64' }, chat()), false);
  for (const tool of ['files', 'shell', 'browser']) assert.equal(canUseComputer(windows, chat(tool)), false);
  assert.equal(canUseComputer(windows, { tool: 'kiro', mode: 'terminal' }), false);
});
test('custom ACP agents without MCP forwarding cannot use computer use or AI browser', () => {
  const mkAgent = (id, mcp) => ({
    id,
    displayName: id,
    custom: true,
    enabled: true,
    available: true,
    capabilities: { mcp },
  });
  const hello = {
    os: 'windows',
    arch: 'x86_64',
    agents: [mkAgent('acp:with-mcp', true), mkAgent('acp:no-mcp', false)],
  };
  assert.equal(canUseComputer(hello, { agent: 'acp:with-mcp', tool: 'acp', acpAgentId: 'with-mcp', mode: 'structured' }), true);
  assert.equal(canUseBrowser(hello, { agent: 'acp:with-mcp', tool: 'acp', acpAgentId: 'with-mcp', mode: 'structured' }), true);
  assert.equal(canUseComputer(hello, { agent: 'acp:no-mcp', tool: 'acp', acpAgentId: 'no-mcp', mode: 'structured' }), false);
  assert.equal(canUseBrowser(hello, { agent: 'acp:no-mcp', tool: 'acp', acpAgentId: 'no-mcp', mode: 'structured' }), false);
});
