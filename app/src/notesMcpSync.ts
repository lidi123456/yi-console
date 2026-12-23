// Pure DOM-free helpers for synchronizing the `yi_notes` ClientMcp spec on AI sessions.
// Kept separate from `notes.ts` (which imports React/transport) so Node unit tests can import directly.

import type { SessionClientMcp, SessionInfo } from './types';

export interface NotesClientMcpSpecLike {
  name: string;
  clientId: string;
  tools: unknown[];
  offline?: Record<string, string>;
  instructions?: string;
}

export function extractMcpToolNames(tools: readonly unknown[] | undefined): string[] {
  if (!Array.isArray(tools)) return [];
  const names: string[] = [];
  for (const item of tools) {
    if (item && typeof item === 'object' && typeof (item as { name?: unknown }).name === 'string') {
      names.push((item as { name: string }).name);
    }
  }
  return names.sort();
}

/** Return true when `info.clientMcp` already carries a matching registration `(name, clientId, toolNames)`.
 *  Deliberately ignores `instructions`, `offline`, and long tool descriptions so settings tweaks or copy updates
 *  never spam `session.setClientMcp` or restart live sessions. */
export function hasCurrentNotesMcp(
  info: Pick<SessionInfo, 'clientMcp'> | null | undefined,
  spec: NotesClientMcpSpecLike | null,
): boolean {
  if (!info || !spec) return false;
  const cur = (info.clientMcp ?? []).find((m) => m.name === spec.name);
  if (!cur || cur.clientId !== spec.clientId) return false;
  const curNames = extractMcpToolNames(cur.tools);
  const specNames = extractMcpToolNames(spec.tools);
  return curNames.length === specNames.length && curNames.every((n, i) => n === specNames[i]);
}

/**
 * Pure helper: compute the updated `clientMcp` array if `info` is missing `yi_notes` or has an outdated spec,
 * preserving all other client MCP servers. Automatically strips `instructions` on `sideChat`, `review`, `bot`,
 * and `collab` Worker sessions so artifact-creation instructions never conflict with specialized session prompts.
 * Returns `null` when no update is needed or session is ineligible.
 */
export function mergeSessionNotesMcp(
  info:
    | (Pick<SessionInfo, 'mode' | 'tool' | 'bot' | 'clientMcp'> &
        Partial<Pick<SessionInfo, 'agent' | 'acpAgentId' | 'sideChat' | 'review' | 'collab'>>)
    | null
    | undefined,
  spec: NotesClientMcpSpecLike | null,
  opts?: { onCite?: boolean; supportsMcp?: boolean },
): SessionClientMcp[] | null {
  if (!info || !spec) return null;
  if (info.mode !== 'structured') return null;
  if (info.tool === 'shell' || info.tool === 'files' || info.tool === 'browser') return null;
  if (opts?.supportsMcp === false) return null;
  if (info.bot && !opts?.onCite) return null;
  if (hasCurrentNotesMcp(info, spec)) return null;
  const existing = info.clientMcp ?? [];
  const stripInstructions = Boolean(info.sideChat || info.review || info.bot || info.collab);
  const effectiveSpec: SessionClientMcp = stripInstructions
    ? {
        name: spec.name,
        clientId: spec.clientId,
        tools: spec.tools,
        ...(spec.offline ? { offline: spec.offline } : {}),
      }
    : spec;
  return [...existing.filter((m) => m.name !== spec.name), effectiveSpec];
}
