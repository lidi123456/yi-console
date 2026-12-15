// Pure MCP server target-scope helpers kept free of DOM/React/i18n imports for Node unit tests.

import { LEGACY_V1_AI_TOOLS, type McpServerConfig, type ToolKind } from './types.ts';

/**
 * Frozen v1 wire `ToolKind` projection set strictly for populating legacy `McpServerConfig.tools`.
 * Open v2 built-in agents (not in v1 `ToolKind`) are written only to `McpServerConfig.agents`
 * so the backend's `Vec<ToolKind>` deserializer never fails.
 */
export const LEGACY_V1_MCP_TOOL_SET = new Set<string>(LEGACY_V1_AI_TOOLS);

/**
 * Effective scope IDs for display/editing: exact agent IDs (`"claude"`, `"acme-agent"`, `"acp:foo"`, ...)
 * plus `"acp"` only when the explicit all-custom-ACP wildcard is present in `tools`.
 */
export function effectiveMcpScopes(server: McpServerConfig): string[] {
  const out: string[] = [];
  const push = (id: string) => {
    if (id && !out.includes(id)) out.push(id);
  };
  const agents = server.agents ?? [];
  if (agents.length > 0) {
    for (const a of agents) push(a);
    if (server.tools.includes('acp')) push('acp');
    return out;
  }
  for (const tk of server.tools) push(tk);
  return out;
}

/**
 * Build synchronized `(agents, tools)` fields from exact scope IDs without widening
 * specific custom ACP IDs (`"acp:<slug>"`) into the legacy all-ACP wildcard `"acp"` and
 * without projecting unknown v2 built-in agent IDs into the frozen v1 `tools: ToolKind[]` field.
 */
export function buildMcpSelectionFields(
  all: boolean,
  selected: string[],
): { agents: string[]; tools: ToolKind[] } {
  if (all || selected.length === 0) {
    return { agents: [], tools: [] };
  }
  const uniq = Array.from(new Set(selected.filter(Boolean)));
  const agents = uniq.filter((s) => s !== 'acp');
  const tools: ToolKind[] = [];
  for (const s of uniq) {
    if (s === 'acp' || LEGACY_V1_MCP_TOOL_SET.has(s)) {
      tools.push(s as ToolKind);
    }
  }
  return { agents, tools };
}
