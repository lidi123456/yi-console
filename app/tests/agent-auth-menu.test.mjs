import { test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  buildAccountsMenuItems,
  buildProviderAuthMenuItems,
  extractModelProviderPrefix,
  formatAccountHint,
  formatProviderCredentialHint,
  formatProviderCredentialLabel,
  hasAgentAuth,
  orderProviderCredentials,
  resolveAgentActiveAuthLabel,
  shouldAutoContinueAfterProviderSwitch,
} from '../src/agentAuthMenu.ts';
import { agentCaps } from '../src/types.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

test('hasAgentAuth enables every authMode except none (including synthetic future agents)', () => {
  assert.equal(hasAgentAuth({ authMode: 'none' }), false);
  assert.equal(hasAgentAuth(null), false);
  assert.equal(hasAgentAuth(undefined), false);
  assert.equal(hasAgentAuth({ authMode: 'accounts' }), true);
  assert.equal(hasAgentAuth({ authMode: 'providerAuth' }), true);

  // Built-in defaults and a synthetic 10th agent with providerAuth all resolve uniformly.
  for (const id of ['claude', 'codex', 'cursor', 'kiro', 'qoder', 'codebuddy', 'antigravity', 'opencode', 'pi']) {
    assert.equal(hasAgentAuth(agentCaps(id)), true, `expected ${id} to expose auth entry`);
  }
  for (const id of ['shell', 'files', 'browser', 'acp:custom']) {
    assert.equal(hasAgentAuth(agentCaps(id)), false, `expected ${id} not to expose auth entry`);
  }

  const syntheticAgents = [
    {
      id: 'acme-agent',
      displayName: 'Acme Agent',
      custom: false,
      enabled: true,
      available: true,
      activeAccountLabel: 'Vertex, Anthropic',
      capabilities: { ...agentCaps('claude'), authMode: 'providerAuth', providerMultiCredential: true },
    },
  ];
  assert.equal(hasAgentAuth(agentCaps('acme-agent', syntheticAgents)), true);
  assert.equal(
    resolveAgentActiveAuthLabel({
      caps: agentCaps('acme-agent', syntheticAgents),
      agents: syntheticAgents,
      agentId: 'acme-agent',
      defaultLabel: 'Default Account',
    }),
    'Vertex, Anthropic',
  );
});

test('resolveAgentActiveAuthLabel handles accounts, providerAuth (v2 + v1 fallback), and empty defaults', () => {
  const agents = [
    {
      id: 'agent-multi',
      displayName: 'Multi',
      custom: false,
      enabled: true,
      available: true,
      activeAccountLabel: 'OpenAI, Anthropic',
      capabilities: { ...agentCaps('claude'), authMode: 'providerAuth', providerMultiCredential: true },
    },
    {
      id: 'agent-empty',
      displayName: 'Empty',
      custom: false,
      enabled: true,
      available: true,
      activeAccountLabel: null,
      capabilities: { ...agentCaps('claude'), authMode: 'providerAuth', providerMultiCredential: false },
    },
  ];

  // Accounts mode prefers explicit session label, then selected account label, then default.
  assert.equal(
    resolveAgentActiveAuthLabel({
      caps: { authMode: 'accounts' },
      agentId: 'claude',
      sessionAccountLabel: 'Work',
      selectedAccountLabel: 'Personal',
      defaultLabel: 'Default Account',
    }),
    'Work',
  );
  assert.equal(
    resolveAgentActiveAuthLabel({
      caps: { authMode: 'accounts' },
      agentId: 'claude',
      sessionAccountLabel: null,
      selectedAccountLabel: 'Personal',
      defaultLabel: 'Default Account',
    }),
    'Personal',
  );
  assert.equal(
    resolveAgentActiveAuthLabel({
      caps: { authMode: 'accounts' },
      agentId: 'claude',
      defaultLabel: 'Default Account',
    }),
    'Default Account',
  );

  // ProviderAuth mode uses live hello.agents.activeAccountLabel, falling back to v1 hello.tools, then default.
  assert.equal(
    resolveAgentActiveAuthLabel({
      caps: { authMode: 'providerAuth' },
      agents,
      agentId: 'agent-multi',
      defaultLabel: 'Default Account',
    }),
    'OpenAI, Anthropic',
  );
  assert.equal(
    resolveAgentActiveAuthLabel({
      caps: { authMode: 'providerAuth' },
      agents,
      agentId: 'agent-empty',
      defaultLabel: 'Default Account',
    }),
    'Default Account',
  );
  assert.equal(
    resolveAgentActiveAuthLabel({
      caps: { authMode: 'providerAuth' },
      tools: [{ kind: 'opencode', available: true, path: null, version: null, structured: true, activeAccountLabel: 'OpenAI' }],
      agentId: 'opencode',
      legacyTool: 'opencode',
      defaultLabel: 'Default Account',
    }),
    'OpenAI',
  );
});

test('formatProviderCredentialLabel avoids duplicating provider prefix while preserving distinct labels', () => {
  assert.equal(formatProviderCredentialLabel({ providerName: 'OpenAI', label: 'OpenAI' }), 'OpenAI');
  assert.equal(formatProviderCredentialLabel({ providerName: 'OpenAI', label: 'Work' }), 'OpenAI · Work');
  assert.equal(formatProviderCredentialLabel({ providerName: 'Anthropic', label: 'Anthropic API Key' }), 'Anthropic API Key');
  assert.equal(formatProviderCredentialLabel({ providerName: 'OpenAI', label: 'OpenAI (Team)' }), 'OpenAI (Team)');
  assert.equal(formatProviderCredentialLabel({ providerName: 'Open', label: 'OpenAI' }), 'Open · OpenAI');
  assert.equal(formatProviderCredentialLabel({ providerName: 'Vertex', label: '' }), 'Vertex');

  assert.equal(formatProviderCredentialHint({ authType: 'key', keyPreview: 'sk-a…89' }), 'API · sk-a…89');
  assert.equal(formatProviderCredentialHint({ authType: 'oauth', keyPreview: null }), 'OAuth');
  assert.equal(formatAccountHint({ authKind: 'apiKey', identity: { email: 'a@b.com' } }), 'API · a@b.com');
  assert.equal(formatAccountHint({ authKind: 'oauth', identity: {} }), 'OAuth');
});

test('orderProviderCredentials stably prioritizes credentials matching active provider/model prefix', () => {
  assert.equal(extractModelProviderPrefix('openai/gpt-5.4'), 'openai');
  assert.equal(extractModelProviderPrefix('Anthropic/claude-sonnet-4-6'), 'anthropic');
  assert.equal(extractModelProviderPrefix('gpt-5.4'), null);
  assert.equal(extractModelProviderPrefix(''), null);

  const creds = [
    { id: '1', providerId: 'anthropic', providerName: 'Anthropic', label: 'Main', authType: 'key', active: true, updatedAt: 1 },
    { id: '2', providerId: 'openai', providerName: 'OpenAI', label: 'Personal', authType: 'oauth', active: true, updatedAt: 2 },
    { id: '3', providerId: 'openai', providerName: 'OpenAI', label: 'Work', authType: 'key', active: false, keyPreview: 'sk-…1', updatedAt: 3 },
    { id: '4', providerId: 'google', providerName: 'Google', label: 'Gemini', authType: 'key', active: true, updatedAt: 4 },
  ];

  const ordered = orderProviderCredentials(creds, 'openai/gpt-5.4');
  assert.deepEqual(
    ordered.map((c) => c.id),
    ['2', '3', '1', '4'],
  );
  assert.deepEqual(
    orderProviderCredentials(creds, 'no-prefix-model').map((c) => c.id),
    ['1', '2', '3', '4'],
  );
});

test('shouldAutoContinueAfterProviderSwitch guards mismatched providers and busy sessions', () => {
  // Matching provider on idle / exited session allows auto-continue.
  assert.equal(shouldAutoContinueAfterProviderSwitch('openai/gpt-5.4', 'openai', 'idle'), true);
  assert.equal(shouldAutoContinueAfterProviderSwitch('OpenAI/gpt-5.4', 'openai', 'exited'), true);
  // Model without provider/ prefix allows auto-continue when idle.
  assert.equal(shouldAutoContinueAfterProviderSwitch('gpt-5.4', 'openai', 'idle'), true);
  assert.equal(shouldAutoContinueAfterProviderSwitch(null, 'openai', 'idle'), true);
  // Mismatched provider must NOT auto-continue a rate-limited session using a different provider.
  assert.equal(shouldAutoContinueAfterProviderSwitch('google-ai-plan/gemini-2.5-pro', 'openai', 'idle'), false);
  // Busy sessions must NOT fire auto-resume (would silently cancel as busy).
  assert.equal(shouldAutoContinueAfterProviderSwitch('openai/gpt-5.4', 'openai', 'running'), false);
  assert.equal(shouldAutoContinueAfterProviderSwitch('openai/gpt-5.4', 'openai', 'starting'), false);
  assert.equal(shouldAutoContinueAfterProviderSwitch('openai/gpt-5.4', 'openai', 'waiting-permission'), false);
});

test('buildProviderAuthMenuItems switches inactive credentials only when providerMultiCredential is true', () => {
  const creds = [
    { id: 'c1', providerId: 'openai', providerName: 'OpenAI', label: 'Personal', authType: 'oauth', active: true, updatedAt: 1 },
    { id: 'c2', providerId: 'openai', providerName: 'OpenAI', label: 'Work', authType: 'key', active: false, keyPreview: 'sk-…9', updatedAt: 2 },
  ];

  const switched = [];
  let managed = 0;
  const multiItems = buildProviderAuthMenuItems({
    credentials: creds,
    providerMultiCredential: true,
    activeModel: 'openai/gpt-5.4',
    manageLabel: 'Manage Accounts…',
    onSwitch: (c) => switched.push(c.id),
    onManage: () => {
      managed++;
    },
  });

  assert.equal(multiItems.length, 4); // 2 creds + separator + manage
  assert.equal(multiItems[0].label, 'OpenAI · Personal');
  assert.equal(multiItems[0].active, true);
  assert.equal(multiItems[1].label, 'OpenAI · Work');
  assert.equal(multiItems[1].hint, 'API · sk-…9');
  assert.equal(multiItems[1].active, false);
  assert.equal(multiItems[2], '-');
  assert.equal(multiItems[3].label, 'Manage Accounts…');

  // Active item opens manager; inactive item triggers switch when providerMultiCredential is true.
  multiItems[0].run();
  assert.equal(managed, 1);
  assert.deepEqual(switched, []);
  multiItems[1].run();
  assert.deepEqual(switched, ['c2']);
  assert.equal(managed, 1);

  // When providerMultiCredential is false, clicking any credential opens manager rather than switching.
  const switchedSingle = [];
  let managedSingle = 0;
  const singleItems = buildProviderAuthMenuItems({
    credentials: creds,
    providerMultiCredential: false,
    manageLabel: 'Manage Accounts…',
    onSwitch: (c) => switchedSingle.push(c.id),
    onManage: () => {
      managedSingle++;
    },
  });
  singleItems[1].run();
  assert.deepEqual(switchedSingle, []);
  assert.equal(managedSingle, 1);

  // Empty credentials list omits separator and shows only the manage item.
  const emptyItems = buildProviderAuthMenuItems({
    credentials: [],
    providerMultiCredential: true,
    manageLabel: 'Manage Accounts…',
    onSwitch: () => {},
    onManage: () => {},
  });
  assert.equal(emptyItems.length, 1);
  assert.equal(emptyItems[0].label, 'Manage Accounts…');
});

test('buildAccountsMenuItems produces standard items + separator + manage action', () => {
  const picked = [];
  let managed = 0;
  const items = buildAccountsMenuItems({
    accounts: [
      { id: 'a1', label: 'Work', authKind: 'oauth', state: 'ready', active: true, failover: true, isolation: 'isolated', identity: { email: 'w@co.io' }, inUseSessions: 1 },
      { id: 'a2', label: 'API', authKind: 'apiKey', state: 'ready', active: false, failover: true, isolation: 'isolated', identity: {}, inUseSessions: 0 },
    ],
    activeAccountId: 'a1',
    manageLabel: 'Manage Accounts…',
    onSelect: (a) => picked.push(a.id),
    onManage: () => {
      managed++;
    },
  });
  assert.equal(items.length, 4);
  assert.equal(items[0].active, true);
  assert.equal(items[0].hint, 'OAuth · w@co.io');
  assert.equal(items[1].active, false);
  assert.equal(items[1].hint, 'API');
  assert.equal(items[2], '-');
  items[1].run();
  items[3].run();
  assert.deepEqual(picked, ['a2']);
  assert.equal(managed, 1);
});

test('unified auth menu modules contain zero concrete agent ID branches', () => {
  const concretePattern = /['"](?:claude|codex|cursor|kiro|qoder|codebuddy|antigravity|opencode|pi|devin|grok)['"]/i;
  for (const rel of ['agentAuthMenu.ts', 'components/AgentAuthMenu.ts']) {
    const src = fs.readFileSync(path.join(APP_SRC, rel), 'utf8');
    assert.equal(concretePattern.test(src), false, `${rel} must remain 100% capability-driven with zero concrete agent IDs`);
  }
  for (const rel of [
    'components/SessionView.tsx',
    'components/SideChatTab.tsx',
    'components/NewSession.tsx',
    'components/SessionActions.ts',
    'components/LimitDock.tsx',
    'components/notes/NoteAiSidePane.tsx',
  ]) {
    const src = fs.readFileSync(path.join(APP_SRC, rel), 'utf8');
    assert.equal(
      src.includes('supportsAccountsTool') || src.includes('supportsProviderAuthTool'),
      false,
      `${rel} must use capability-driven hasAgentAuth instead of legacy tool-name helpers`,
    );
  }
});
