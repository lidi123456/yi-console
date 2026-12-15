import { agentCaps, type AgentInfo } from './types.ts';

export interface SubagentToolRef {
  name: string;
  title?: string;
  input?: unknown;
  result?: { output: string; isError: boolean };
}

const SPAWN_TOOL_NAMES = new Set([
  'task',
  'agent',
  'invoke_subagent',
  'dispatch_agent',
  'subagent',
  'delegate',
  'spawn_agent',
]);

function normalizedToolName(it: Pick<SubagentToolRef, 'name' | 'title'>): string {
  const n = it.name.trim().toLowerCase();
  if (n === 'other' || n === 'think') {
    const title = (it.title ?? '').trim().toLowerCase();
    if (title) return title;
  }
  return n;
}

/** True when the session's agent backend supports `session.taskEvents` disk/subagent log replay. */
export function supportsSubagentReplay(tool?: string, agents?: readonly AgentInfo[]): boolean {
  return !!tool && !!agentCaps(tool, agents).subagentLogReplay;
}

/** True when a tool call is inter-agent messaging (e.g. Antigravity `send_message`), not a subagent spawn. */
export function isSendMessageTool(it: Pick<SubagentToolRef, 'name' | 'title'>): boolean {
  const n = normalizedToolName(it);
  return n === 'send_message' || n.startsWith('send_message ');
}

function isNonAddSwarm(rawName: string, obj: Record<string, unknown> | null): boolean {
  if (rawName !== 'swarm' && !rawName.startsWith('swarm ')) return false;
  const action = typeof obj?.action === 'string' ? obj.action.trim().toLowerCase() : '';
  return action !== 'add';
}

function isMultiSubagentBatch(rawName: string, obj: Record<string, unknown> | null): boolean {
  if (!obj) return false;
  if (Array.isArray(obj.Subagents) && obj.Subagents.length > 1) return true;
  if (Array.isArray(obj.receiverThreadIds) && obj.receiverThreadIds.length > 1) return true;
  if (rawName === 'swarm' || rawName.startsWith('swarm ')) {
    if (Array.isArray(obj.tasks) && obj.tasks.length > 1) return true;
    if (typeof obj.n === 'number' && obj.n > 1) return true;
  }
  return false;
}

const OUTPUT_ID_RE = /(?:^|[^A-Za-z0-9_-])(?:agentId|agent_id|task_id)\s*[:=]\s*([A-Za-z0-9_-]+)/;

/** Resolve a subagent taskId from a parent Task / Agent / spawn_agent / invoke_subagent tool call (for 3A replay). */
export function resolveToolSubagentId(
  it: SubagentToolRef,
  liveTaskId?: string | null,
  tool?: string,
  agents?: readonly AgentInfo[],
): string | null {
  if (isSendMessageTool(it)) return null;
  const rawName = normalizedToolName(it);
  const obj = it.input && typeof it.input === 'object' ? (it.input as Record<string, unknown>) : null;
  if (isNonAddSwarm(rawName, obj)) return null;

  const explicitYiId = obj && typeof obj._yiTaskId === 'string' && obj._yiTaskId.trim() ? obj._yiTaskId.trim() : null;
  // Multi-subagent batch calls cannot map cleanly to one tab; keep them expandable inline unless bound to a single explicit _yiTaskId.
  if (!explicitYiId && isMultiSubagentBatch(rawName, obj)) return null;

  // Tool backends without `session.taskEvents` disk replay only bind when an active live background task exists.
  if (tool && !supportsSubagentReplay(tool, agents)) {
    return liveTaskId?.trim() || null;
  }

  if (explicitYiId) return explicitYiId;
  if (obj) {
    if (typeof obj.agentThreadId === 'string' && obj.agentThreadId.trim()) return obj.agentThreadId.trim();
    if (
      Array.isArray(obj.receiverThreadIds) &&
      obj.receiverThreadIds.length === 1 &&
      typeof obj.receiverThreadIds[0] === 'string' &&
      obj.receiverThreadIds[0].trim()
    ) {
      return obj.receiverThreadIds[0].trim();
    }
  }
  if (liveTaskId?.trim()) return liveTaskId.trim();

  // Only inspect raw text output for genuine spawn tools (and swarm add), requiring a non-identifier boundary before the key.
  const isSpawnLike = SPAWN_TOOL_NAMES.has(rawName) || rawName === 'swarm';
  if (isSpawnLike && it.result?.output) {
    const m = OUTPUT_ID_RE.exec(it.result.output);
    if (m?.[1]) return m[1];
  }
  return null;
}
