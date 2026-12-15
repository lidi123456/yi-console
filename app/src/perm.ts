import { getT } from './i18n';
import { agentCaps, type AgentCapabilities, type AgentInfo, type SessionInfo, type SessionMode, type ToolKind } from './types';

const tx = getT('util');

export function getPermModesList(): [string, string, string][] {
  return [
    ['default', tx('permDefaultLabel'), tx('permDefaultDesc')],
    ['acceptEdits', tx('permAcceptEditsLabel'), tx('permAcceptEditsDesc')],
    ['auto', tx('permAutoLabel'), tx('permAutoDesc')],
    ['plan', tx('permPlanLabel'), tx('permPlanDesc')],
    ['bypass', tx('permBypassLabel'), tx('permBypassDesc')],
  ];
}

/** Permission modes supported by an AI agent, driven by `AgentCapabilities.permissionModes` with offline fallback. */
export function permModes(
  toolOrSession: ToolKind | string | Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'>,
  mode: SessionMode,
  capsOrAgents?: AgentCapabilities | readonly AgentInfo[],
) {
  const caps = Array.isArray(capsOrAgents) || !capsOrAgents
    ? agentCaps(toolOrSession, capsOrAgents as readonly AgentInfo[] | undefined)
    : (capsOrAgents as AgentCapabilities);
  const allowed = mode === 'terminal' ? caps.permissionModes.terminal : caps.permissionModes.structured;
  const known = new Map(getPermModesList().map((m) => [m[0], m] as const));
  return allowed.map((m) => known.get(m) ?? [m, m, '']);
}

/** When the agent switches itself to a mode we don't know (e.g. Claude's dontAsk), show its raw name */
export function permLabel(mode?: string | null) {
  return getPermModesList().find((m) => m[0] === (mode || 'default'))?.[1] ?? mode!;
}

/** Inherit a parent session's permission mode when the target agent supports it, otherwise fall back to `default` */
export function inheritPermMode(
  toolOrSession: ToolKind | string | Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'>,
  parentMode?: string | null,
  mode: SessionMode = 'structured',
  capsOrAgents?: AgentCapabilities | readonly AgentInfo[],
): string {
  const want = parentMode?.trim() || 'default';
  return permModes(toolOrSession, mode, capsOrAgents).some((m) => m[0] === want) ? want : 'default';
}
