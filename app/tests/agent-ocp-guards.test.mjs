import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  offlineBuiltinAgentIds,
  resolveAgentDisplay,
  resolveBuiltinAgentIds,
} from '../src/types.ts';
import { buildMcpSelectionFields, effectiveMcpScopes } from '../src/mcpScope.ts';
import { groupHistoryByProject, resolveHistoryAgents } from '../src/historyModel.ts';
import { usageToolColor } from '../src/statsCore.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');

describe('frontend AI Agent OCP guards', () => {
  test('business components and chat.css contain zero hardcoded agent arrays or tool-specific badge rules', () => {
    const files = [
      'agentCatalog.ts',
      'quotaScheduler.ts',
      'components/AgentPicker.tsx',
      'components/AgentRailList.tsx',
      'components/AgentMultiSelect.tsx',
      'components/AgentFilterStrip.tsx',
      'components/AccountManagerModal.tsx',
      'components/AccountDialogs.tsx',
      'loginDialogState.ts',
      'components/ProviderAuthPanel.tsx',
      'components/McpSettingsCard.tsx',
      'components/SettingsView.tsx',
      'components/settings/HostToolsSection.tsx',
      'components/HistoryView.tsx',
      'components/ContinueCliModal.tsx',
      'components/SubagentTab.tsx',
      'components/StatsView.tsx',
      'perm.ts',
      'slashMenu.ts',
      'components/SlashCommandPopup.tsx',
      'historyModel.ts',
      'historyCache.ts',
      'statsCore.ts',
      'botCleanup.ts',
    ];
    for (const rel of files) {
      const content = fs.readFileSync(path.join(APP_SRC, rel), 'utf8');
      assert.doesNotMatch(
        content,
        /['"]claude['"]\s*,\s*['"]codex['"]/,
        `${rel} must not hardcode a built-in agent array; derive from hello.agents or types.ts offline helper`,
      );
      assert.doesNotMatch(
        content,
        /\b(ACCOUNT_TOOLS|BUILTIN_MCP_TOOLS|AI_TOOLS|HISTORY_TOOLS|LOCAL_HISTORY_TOOLS)\b/,
        `${rel} must not reintroduce closed built-in agent array constants`,
      );
      assert.doesNotMatch(
        content,
        /[=!]==?\s*['"](claude|codex|cursor|kiro|qoder|codebuddy|antigravity|opencode|pi|github-copilot|copilot|kimi|trae|goose|amp|devin|grok)['"]/,
        `${rel} must not branch on concrete built-in agent names; drive behavior from AgentCapabilities / AgentInfo`,
      );
    }

    const chatCss = fs.readFileSync(path.join(APP_SRC, 'styles/chat.css'), 'utf8');
    assert.doesNotMatch(
      chatCss,
      /\.sub-tool-badge\.tool-/,
      'styles/chat.css must style .sub-tool-badge via --sub-tool-color instead of per-agent .tool-* classes',
    );
  });

  test('buildMcpSelectionFields keeps open built-in agents in agents[] without polluting v1 tools[]', () => {
    const onlyOpen = buildMcpSelectionFields(false, ['acme-agent']);
    assert.deepEqual(onlyOpen, { agents: ['acme-agent'], tools: [] });

    const mixed = buildMcpSelectionFields(false, ['claude', 'acme-agent', 'acp:copilot']);
    assert.deepEqual(mixed, {
      agents: ['claude', 'acme-agent', 'acp:copilot'],
      tools: ['claude'],
    });

    const wildcardAndOpen = buildMcpSelectionFields(false, ['acp', 'acme-agent']);
    assert.deepEqual(wildcardAndOpen, {
      agents: ['acme-agent'],
      tools: ['acp'],
    });

    assert.deepEqual(
      effectiveMcpScopes({
        name: 'demo',
        enabled: true,
        transport: 'stdio',
        command: 'echo',
        args: [],
        env: {},
        url: '',
        headers: {},
        agents: ['acme-agent'],
        tools: [],
      }),
      ['acme-agent'],
    );
  });

  test('open 10th built-in agent flows through display, discovery, history, and stats helpers', () => {
    const acmeAgent = {
      id: 'acme-agent',
      displayName: 'Acme Agent',
      custom: false,
      enabled: true,
      available: true,
      color: '#10b981',
      capabilities: {
        structured: true,
        terminal: false,
        permissionModes: { structured: ['default', 'bypass'], terminal: [] },
        bypassRestart: 'never',
        midTurnSteer: { supported: false, allowWhileWaitingPerm: false, allowSlash: false, allowImages: false },
        effort: false,
        modelConfig: false,
        nativeFork: false,
        mcp: true,
        authMode: 'accounts',
        providerMultiCredential: false,
        quota: true,
        history: { supported: true, localListable: true, localReadable: true },
        compact: { hideUserBubble: false, allowIdleActive: false },
        slashCommands: { skillAtZero: true, supportsBuiltinReview: false },
        update: { canUpdate: false },
      },
    };

    assert.deepEqual(resolveBuiltinAgentIds([acmeAgent]), ['acme-agent']);
    assert.ok(offlineBuiltinAgentIds().length >= 9, 'offline fallback should populate disconnected hosts');
    assert.deepEqual(resolveAgentDisplay('acme-agent', [acmeAgent]), {
      label: 'Acme Agent',
      color: '#10b981',
    });
    assert.deepEqual(resolveAgentDisplay('acme-agent', []), {
      label: 'acme-agent',
      color: 'var(--c-acme-agent, var(--c-acp))',
    });
    assert.deepEqual(resolveAgentDisplay('acme_agent', []), {
      label: 'acme_agent',
      color: 'var(--c-acme_agent, var(--c-acp))',
    });
    assert.equal(usageToolColor('acme-agent', [], [acmeAgent]), '#10b981');
    assert.equal(usageToolColor('acme-agent', [], []), 'var(--c-acme-agent, var(--text-3))');
    assert.equal(usageToolColor('acme_agent', [], []), 'var(--c-acme_agent, var(--text-3))');

    assert.deepEqual(resolveHistoryAgents({ agents: [acmeAgent] }), ['acme-agent']);
    const groups = groupHistoryByProject(
      [
        {
          agent: 'acme-agent',
          tool: 'acp',
          id: 'h-1',
          cwd: '/repo/demo',
          title: 'Acme run',
          updatedAt: 1000,
          projectRoot: '/repo/demo',
          branch: 'main',
          readable: true,
          importedSessionId: null,
          noise: false,
        },
      ],
      undefined,
      ['acme-agent'],
    );
    assert.deepEqual(groups[0].tools, ['acme-agent']);
  });
});
