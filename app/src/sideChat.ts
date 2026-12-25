import { recordAgentUse } from './agentCatalog';
import { getComposerSnapshot } from './composerState';
import { addContextRefToChat, type ContextRefInput } from './contextRefs';
import { getT } from './i18n';
import { getSideChatNotesClientMcp, isNotesMcpDisabled } from './notes';
import { inheritPermMode, permModes } from './perm';
import { getSession, hostAgents, hostStatus, loadSession, peekSession, skey, toast } from './store';
import { rpc } from './transport';
import { agentCaps, defaultCapabilitiesFor, isAiSession, sessionAgentId, sessionToolLabel, splitAgentId, TOOL_LABEL, type AcpAgentInfo, type AgentInfo, type HubEvent, type SessionInfo, type ToolKind } from './types';
import { STATUS_LABEL } from './util';
import { openFileInPanel } from './components/SessionActions';

const tx = getT('filePanel');

export const SIDE_PREFIX = 'side:';
export const isSideTab = (t: string) => t.startsWith(SIDE_PREFIX);
export const sideTabSession = (t: string) => t.slice(SIDE_PREFIX.length);
export const sideTabPath = (sid: string) => SIDE_PREFIX + sid;

/** Fallback permission mode for standalone side chats without a parent session (e.g. Notes AI side chat) */
export function defaultSidePerm(tool: ToolKind | string, agents?: readonly AgentInfo[]): string {
  return permModes(tool, 'structured', agents).some((m) => m[0] === 'plan') ? 'plan' : 'default';
}

/** Short title derived from the first question sent into a side chat */
export function deriveSideTitle(prompt: string): string {
  const line = prompt.trim().replace(/\s+/g, ' ');
  if (!line) return '';
  return [...line].slice(0, 28).join('') + ([...line].length > 28 ? '…' : '');
}

/** Display label for a side chat tab or list item */
export function sideChatTitle(info?: Pick<SessionInfo, 'title'> | null): string {
  const title = info?.title?.trim();
  return title || tx('sideChatDefaultTitle');
}

/** Installed built-in AI agents on a host that can back a side chat */
export function sideChatTools(hostId: string): ToolKind[] {
  const agents = hostAgents(hostId);
  if (agents.length > 0) {
    return agents
      .filter((a) => !a.custom && a.enabled && a.available && a.capabilities.structured)
      .map((a) => a.id as ToolKind);
  }
  return (hostStatus(hostId).hello?.tools ?? [])
    .filter((t) => t.available && t.kind !== 'shell' && t.kind !== 'files' && t.kind !== 'browser' && t.kind !== 'acp')
    .map((t) => t.kind);
}

/** Enabled and available custom ACP agents on a host that can back a side chat */
export function sideChatAcpAgents(hostId: string): AcpAgentInfo[] {
  const agents = hostAgents(hostId);
  if (agents.length > 0) {
    return agents
      .filter((a) => a.custom && a.enabled && a.available)
      .map((a) => ({
        id: a.id.startsWith('acp:') ? a.id.slice(4) : a.id,
        name: a.displayName,
        enabled: a.enabled,
        available: a.available,
        path: a.path,
        version: a.version,
        color: a.color,
        loginHint: a.loginHint,
      }));
  }
  return (hostStatus(hostId).hello?.acpAgents ?? []).filter((a) => a.enabled && a.available);
}

/** Unified available AI agents (built-in + custom ACP) on a host that can back a side chat */
export function sideChatAgents(hostId: string): AgentInfo[] {
  const agents = hostAgents(hostId);
  if (agents.length > 0) {
    return agents.filter((a) => a.enabled && a.available && a.capabilities.structured);
  }
  const hello = hostStatus(hostId).hello;
  const out: AgentInfo[] = [];
  for (const t of hello?.tools ?? []) {
    if (!t.available || t.kind === 'shell' || t.kind === 'files' || t.kind === 'browser' || t.kind === 'acp') continue;
    out.push({
      id: t.kind,
      displayName: TOOL_LABEL[t.kind] || t.kind,
      custom: false,
      enabled: true,
      available: true,
      path: t.path,
      version: t.version,
      capabilities: defaultCapabilitiesFor(t.kind),
    });
  }
  for (const a of hello?.acpAgents ?? []) {
    if (!a.enabled || !a.available) continue;
    out.push({
      id: `acp:${a.id}`,
      displayName: a.name,
      custom: true,
      enabled: true,
      available: true,
      path: a.path,
      version: a.version,
      color: a.color,
      loginHint: a.loginHint,
      capabilities: defaultCapabilitiesFor('acp'),
    });
  }
  return out;
}

/** Create a hidden side chat attached to `parent` and open it as a tab in the right workspace panel */
export async function startSideChat(opts: {
  hostId: string;
  parent: SessionInfo;
  prompt?: string;
  agent?: string;
  tool?: ToolKind;
  acpAgentId?: string;
  permissionMode?: string;
}): Promise<SessionInfo | null> {
  const { hostId, parent } = opts;
  const prompt = opts.prompt?.trim() ?? '';
  const agents = hostAgents(hostId);
  let targetAgent =
    opts.agent ??
    (opts.tool
      ? opts.tool === 'acp' && opts.acpAgentId
        ? `acp:${opts.acpAgentId}`
        : opts.tool
      : isAiSession(parent)
        ? sessionAgentId(parent) ?? undefined
        : sideChatAgents(hostId)[0]?.id ?? sideChatTools(hostId)[0]);
  if (!targetAgent) {
    const firstAcp = sideChatAcpAgents(hostId)[0];
    if (firstAcp) targetAgent = `acp:${firstAcp.id}`;
  }
  if (!targetAgent) {
    toast(tx('sideChatNoToolAvailable'), 'error');
    return null;
  }
  const { tool, acpAgentId } = splitAgentId(targetAgent);
  const parentAgent = sessionAgentId(parent);
  const sameAgent = targetAgent === parentAgent;
  const notesClientMcp = getSideChatNotesClientMcp(hostId, targetAgent, agentCaps(targetAgent, agents).mcp);
  const disableInheritClientMcp = isNotesMcpDisabled();
  const created = await rpc<SessionInfo>(hostId, 'session.create', {
    agent: targetAgent,
    tool,
    ...(acpAgentId ? { acpAgentId } : {}),
    mode: 'structured',
    cwd: parent.cwd,
    parentId: parent.id,
    sideChat: true,
    permissionMode: inheritPermMode(targetAgent, opts.permissionMode ?? parent.permissionMode, 'structured', agents),
    ...(sameAgent && parent.model ? { model: parent.model } : {}),
    ...(sameAgent && parent.effort ? { effort: parent.effort } : {}),
    ...(sameAgent && parent.accountId ? { accountId: parent.accountId } : {}),
    ...(notesClientMcp ? { clientMcp: notesClientMcp } : {}),
    ...(disableInheritClientMcp ? { inheritParentClientMcp: false } : {}),
    ...(prompt ? { prompt } : {}),
  });
  recordAgentUse(targetAgent);
  openFileInPanel(hostId, parent.id, sideTabPath(created.id));
  return created;
}

/** Whether a side chat has ever had a user message or an unsent draft (used to auto-delete unused side chats on tab close) */
export function sideChatHasMessages(hostId: string, sideSid: string, info?: SessionInfo): boolean {
  const key = skey(hostId, sideSid);
  const data = peekSession(key);
  if (data?.events.some((e) => e.kind === 'user_message' || e.kind === 'assistant_text')) return true;
  // The user-message index covers the whole history even when only a recent event window is loaded
  if ((data?.userMessages.length ?? 0) > 0) return true;
  // /clear wipes events and the index but keeps the session: it was used
  if ((data?.clearSeq ?? 0) > 0) return true;
  const draft = getComposerSnapshot(key);
  if (
    draft.text.trim() ||
    draft.imgs.length > 0 ||
    draft.refs.length > 0 ||
    draft.pendingUploads > 0 ||
    draft.uploads.length > 0 ||
    draft.sending ||
    draft.waitSend
  )
    return true;
  if (data?.loaded && !data.hasMore) return false;
  if (data?.loaded && data.userMessagesLoaded && !data.userMessagesUnsupported) return false;
  // Partial or unloaded history: startup status events bump lastSeq too, so it only proves
  // "something happened", not "someone talked". Stay conservative and keep the confirmation.
  return !!info && (info.lastSeq > 0 || info.turn != null || info.status === 'running');
}

/** Whether a side chat currently has an active turn, running background tasks, or pending approval/question */
export function isSideChatBusy(info: Pick<SessionInfo, 'status' | 'pendingPermissions' | 'backgroundTasks'>): boolean {
  return (
    info.status === 'running' ||
    info.status === 'starting' ||
    info.status === 'waiting-permission' ||
    info.pendingPermissions > 0 ||
    (info.backgroundTasks?.length ?? 0) > 0
  );
}

/** Whether deleting a side chat from the header menu should require inline confirmation */
export function sideChatNeedsDeleteConfirm(hostId: string, info: SessionInfo, isReview: boolean): boolean {
  return isReview || isSideChatBusy(info) || sideChatHasMessages(hostId, info.id, info);
}

/** Build the compact right-side hint for a side chat item without repeating tool/scope already shown in the title */
export function sideChatMenuHint(
  info: SessionInfo,
  label: string,
  acpAgents?: readonly AcpAgentInfo[],
  agents?: readonly AgentInfo[],
): string {
  const toolLabel = sessionToolLabel(info, acpAgents, agents);
  const scope = info.review?.scopeLabel;
  const status = STATUS_LABEL[info.status];
  return [
    toolLabel && !label.includes(toolLabel) ? toolLabel : null,
    scope && !label.includes(scope) ? scope : null,
    status,
  ]
    .filter(Boolean)
    .join(' · ');
}

/** Extract a concise 1-line summary from markdown text for the context pill */
function summarizeOneLine(text: string): string {
  for (const raw of text.split(/\r?\n/)) {
    const clean = raw
      .replace(/^#+\s*/, '')
      .replace(/^[-*+]\s+/, '')
      .replace(/[`*_~]/g, '')
      .trim();
    if (clean.length >= 4) {
      return [...clean].slice(0, 44).join('') + ([...clean].length > 44 ? '…' : '');
    }
  }
  return '';
}

/** Extract the latest assistant answer (or a compact Q&A transcript) from a side chat's events */
export function extractSideChatNotes(events: readonly HubEvent[], live?: Map<string, string>, specificText?: string): string {
  if (specificText && specificText.trim()) return specificText.trim();
  const streaming = live ? [...live.values()].join('\n').trim() : '';
  if (streaming) return streaming;
  for (let i = events.length - 1; i >= 0; i--) {
    const e = events[i];
    if (e.kind === 'assistant_text' && e.text.trim()) return e.text.trim();
  }
  const parts: string[] = [];
  for (const e of events) {
    if (e.kind === 'user_message' && e.text.trim()) parts.push(`Q: ${e.text.trim()}`);
  }
  return parts.join('\n\n');
}

/** Build a ContextRefInput carrying a side chat's answer back to the parent composer */
export function buildSideChatContextRef(
  sideInfo: Pick<SessionInfo, 'id' | 'title'>,
  content: string,
): ContextRefInput | null {
  const clean = content.trim();
  if (!clean) return null;
  const lines = clean.split('\n').length;
  return {
    kind: 'side',
    path: sideChatTitle(sideInfo),
    fromLine: 1,
    toLine: Math.max(1, lines),
    comment: summarizeOneLine(clean) || undefined,
    sideSessionId: sideInfo.id,
    content: clean,
  };
}

/** Load (if needed) and bring a side chat's conclusion into the parent session's composer as a ContextRef pill */
export async function bringSideChatToMain(
  hostId: string,
  parentSessionId: string,
  sideInfo: Pick<SessionInfo, 'id' | 'title'>,
  specificText?: string,
): Promise<boolean> {
  let content = specificText?.trim() ?? '';
  if (!content) {
    const k = skey(hostId, sideInfo.id);
    await loadSession(hostId, sideInfo.id).catch(() => {});
    const d = getSession(k);
    content = extractSideChatNotes(d.events, d.live);
  }
  const ref = buildSideChatContextRef(sideInfo, content);
  if (!ref) {
    toast(tx('sideChatNothingToAdd'), 'info');
    return false;
  }
  addContextRefToChat(parentSessionId, ref, { focus: true });
  toast(tx('sideChatAddedToMain'));
  return true;
}
