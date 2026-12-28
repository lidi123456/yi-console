export const PROMOTED_CONSOLE_TOOLS: Readonly<Record<string, readonly [string, string]>> = {
  spawn_subagent: ['collab', 'spawn'],
  wait_subagent: ['collab', 'wait'],
};

export interface ParsedConsoleTool {
  tool: string;
  isGuide: boolean;
  domain: string;
  action: string;
  args: Record<string, unknown>;
}

const isKnownConsoleTool = (name: string): boolean =>
  name === 'yi_guide' || name === 'yi_call' || Object.prototype.hasOwnProperty.call(PROMOTED_CONSOLE_TOOLS, name);

/**
 * Normalize `yi_console` MCP tool calls (`yi_guide`, `yi_call`, and declaratively promoted
 * shortcuts like `spawn_subagent` / `wait_subagent`) across Claude, Codex, ACP, Kiro, and CodeBuddy.
 */
export function parseConsoleToolCall(it: {
  name?: string;
  title?: string;
  input?: unknown;
}): ParsedConsoleTool | null {
  const inp = (it.input && typeof it.input === 'object' ? (it.input as Record<string, unknown>) : null) ?? {};
  const wrapped = typeof inp.toolName === 'string' ? inp.toolName : '';
  let tool: string | null = null;
  for (const s of [it.name, wrapped, it.title]) {
    const norm = (s ?? '').trim().replace(/^Running:\s*/, '');
    const m =
      /^(?:mcp__yi_console__|yi_console[./]|mcp_yi_console_|@yi_console\/)?([a-z0-9_]+)$/.exec(norm) ??
      /^([a-z0-9_]+) \(yi_console\)$/.exec(norm);
    if (m && isKnownConsoleTool(m[1])) {
      tool = m[1];
      break;
    }
  }
  if (!tool) return null;

  const inner =
    inp.params && typeof inp.params === 'object' && !Array.isArray(inp.params)
      ? (inp.params as Record<string, unknown>)
      : inp;
  const str = (o: Record<string, unknown>, k: string) =>
    typeof o[k] === 'string' ? (o[k] as string).trim() : '';

  if (tool === 'yi_guide') {
    return {
      tool,
      isGuide: true,
      domain: str(inner, 'domain'),
      action: str(inner, 'action'),
      args: inner,
    };
  }

  const promoted = PROMOTED_CONSOLE_TOOLS[tool];
  let domain = promoted ? promoted[0] : str(inner, 'domain');
  let action = promoted ? promoted[1] : str(inner, 'action');
  if (!promoted) {
    const dot = action.indexOf('.');
    if (dot > 0) {
      domain = action.slice(0, dot);
      action = action.slice(dot + 1);
    }
  }
  const args =
    !promoted && inner.args && typeof inner.args === 'object' && !Array.isArray(inner.args)
      ? (inner.args as Record<string, unknown>)
      : inner;

  return { tool, isGuide: false, domain, action, args };
}
