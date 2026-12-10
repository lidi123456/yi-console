export const SUBAGENT_PREFIX = 'subagent:';

export interface ParsedSubagentTab {
  /** Owning child/side session id when encoded as `subagent:<ownerSessionId>/<taskId>`, else null (FilePanel's own session). */
  ownerSessionId: string | null;
  taskId: string;
}

/** Parse a `subagent:<taskId>` or `subagent:<ownerSessionId>/<taskId>` FilePanel tab key. */
export function parseSubagentTab(t: string | null | undefined): ParsedSubagentTab | null {
  if (!t || !t.startsWith(SUBAGENT_PREFIX)) return null;
  const rest = t.slice(SUBAGENT_PREFIX.length);
  if (!rest) return null;
  const slash = rest.indexOf('/');
  if (slash < 0) return { ownerSessionId: null, taskId: rest };
  const ownerSessionId = rest.slice(0, slash);
  const taskId = rest.slice(slash + 1);
  if (!ownerSessionId || !taskId || taskId.includes('/')) return null;
  return { ownerSessionId, taskId };
}

export const isSubagentTab = (t: string | null | undefined): boolean => parseSubagentTab(t) !== null;

export const subagentTabTaskId = (t: string): string =>
  parseSubagentTab(t)?.taskId ?? t.slice(SUBAGENT_PREFIX.length);

/** Resolve the session that owns this subagent tab (defaults to the hosting FilePanel's session id). */
export function subagentTabOwnerSession(t: string, panelSessionId: string): string {
  return parseSubagentTab(t)?.ownerSessionId ?? panelSessionId;
}

/**
 * Build a FilePanel tab path for a subagent.
 * Main-session subagents keep `subagent:<taskId>`; child/side-chat subagents hosted inside their parent's
 * FilePanel encode the owning session as `subagent:<ownerSessionId>/<taskId>` so FilePanel and SubagentView
 * query the side chat's `session.taskEvents` and `backgroundTasks` instead of the parent's.
 */
export function subagentTabPath(
  taskId: string,
  ownerSessionId?: string | null,
  hostPanelSessionId?: string | null,
): string {
  if (ownerSessionId && hostPanelSessionId && ownerSessionId !== hostPanelSessionId) {
    return `${SUBAGENT_PREFIX}${ownerSessionId}/${taskId}`;
  }
  return `${SUBAGENT_PREFIX}${taskId}`;
}
