import { rpc } from '../transport';
import { markSeen, recordChange, unseenTurn } from '../overview';
import { registerNotesHostAgentsLookup } from '../notes';
import {
  agentCaps,
  findAgentInfo,
  isHostSession,
  isSideChatSession,
  type AcpAgentInfo,
  type AgentCapabilities,
  type AgentInfo,
  type HostStatus,
  type SessionInfo,
  type ToolInfo,
  type ToolKind,
} from '../types';
import { isChildSessionVisible, isMainSessionVisible, setState, state } from './state';

export function upsertSession(hostId: string, info: SessionInfo) {
  const curList = state.sessions[hostId] ?? [];
  recordChange(hostId, curList.find((x) => x.id === info.id), info, curList);
  const embeddedSide = isSideChatSession(info) || (!!info.sideChat && !info.bot);
  const visible = embeddedSide ? isChildSessionVisible(hostId, info.id) : isMainSessionVisible(hostId, info.id);
  if (visible && info.turn?.endedAt && unseenTurn(hostId, info)) {
    markSeen([{ hostId, sessionId: info.id, endedAt: info.turn.endedAt }]);
  }
  setState((s) => {
    const list = [...(s.sessions[hostId] ?? [])];
    const i = list.findIndex((x) => x.id === info.id);
    if (i >= 0) list[i] = info;
    else list.unshift(info);
    list.sort((a, b) => b.updatedAt - a.updatedAt);
    return { sessions: { ...s.sessions, [hostId]: list } };
  });
}

export function hostStatus(hostId: string): HostStatus {
  return state.hosts.find((h) => h.config.id === hostId)?.status ?? {};
}

export function isLocalHostId(hostId: string): boolean {
  const host = state.hosts.find((h) => h.config.id === hostId);
  return host ? host.config.kind === 'local' : hostId === 'local';
}

/** Unified v2 detected AI agents on a host (`hello.agents`). */
export function hostAgents(hostId: string): AgentInfo[] {
  return hostStatus(hostId).hello?.agents ?? [];
}
registerNotesHostAgentsLookup(hostAgents);

/** Look up live `AgentInfo` for an agent id or session on `hostId`. */
export function agentInfoOf(
  hostId: string,
  idOrSession: string | Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'> | null | undefined,
): AgentInfo | undefined {
  return findAgentInfo(hostAgents(hostId), idOrSession);
}

/** Resolve live `AgentCapabilities` for an agent id or session on `hostId`, with offline fallback. */
export function agentCapsOf(
  hostId: string,
  idOrSession: string | Pick<SessionInfo, 'agent' | 'tool' | 'acpAgentId'> | null | undefined,
): AgentCapabilities {
  return agentCaps(idOrSession, hostAgents(hostId));
}

function agentInfoToToolInfo(m: AgentInfo): ToolInfo {
  return {
    kind: m.id as ToolKind,
    available: m.available,
    path: m.path ?? null,
    version: m.version ?? null,
    structured: m.capabilities.structured,
    oauthIsolation: m.oauthIsolation,
    accountCount: m.accountCount,
    activeAccountId: m.activeAccountId ?? null,
    activeAccountLabel: m.activeAccountLabel ?? null,
  };
}

function mirrorAgentsToLegacy(
  agents: AgentInfo[],
  prevTools?: ToolInfo[],
): { tools: ToolInfo[]; acpAgents: AcpAgentInfo[] } {
  const acpAgents: AcpAgentInfo[] = agents
    .filter((a) => a.custom)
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
  const builtins = agents.filter((a) => !a.custom);
  const hasAcp = acpAgents.some((a) => a.enabled && a.available);
  if (!prevTools) {
    const tools = builtins.map(agentInfoToToolInfo);
    if (acpAgents.length > 0) {
      tools.push({
        kind: 'acp',
        available: hasAcp,
        path: null,
        version: null,
        structured: true,
      });
    }
    return { tools, acpAgents };
  }
  const byId = new Map(builtins.map((a) => [a.id, a]));
  const seenBuiltin = new Set<string>();
  let sawAcp = false;
  const tools = prevTools.map((t) => {
    if (t.kind === 'acp') {
      sawAcp = true;
      return { ...t, available: hasAcp };
    }
    const m = byId.get(t.kind);
    if (!m) return t;
    seenBuiltin.add(m.id);
    return {
      ...t,
      available: m.available,
      path: m.path ?? null,
      version: m.version ?? null,
      structured: m.capabilities.structured,
      oauthIsolation: m.oauthIsolation ?? t.oauthIsolation,
      accountCount: m.accountCount ?? t.accountCount,
      activeAccountId: m.activeAccountId ?? null,
      activeAccountLabel: m.activeAccountLabel ?? null,
    };
  });
  const extraBuiltins = builtins.filter((a) => !seenBuiltin.has(a.id)).map(agentInfoToToolInfo);
  if (extraBuiltins.length > 0) {
    const tailIdx = tools.findIndex((t) => t.kind === 'acp' || t.kind === 'shell' || t.kind === 'files' || t.kind === 'browser');
    if (tailIdx >= 0) tools.splice(tailIdx, 0, ...extraBuiltins);
    else tools.push(...extraBuiltins);
  }
  if (!sawAcp && acpAgents.length > 0) {
    tools.push({
      kind: 'acp',
      available: hasAcp,
      path: null,
      version: null,
      structured: true,
    });
  }
  return { tools, acpAgents };
}

export function normalizeHostStatus(status: HostStatus): HostStatus {
  const hello = status.hello;
  if (!hello?.agents?.length) return status;
  const { tools, acpAgents } = mirrorAgentsToLegacy(hello.agents, hello.tools);
  return {
    ...status,
    hello: {
      ...hello,
      acpAgents,
      tools,
    },
  };
}

/** Re-detect installed AI agents (built-in + custom ACP) on a host via v2 `agents.detect`. */
export async function redetectAgents(hostId: string): Promise<void> {
  const agents = await rpc<AgentInfo[]>(hostId, 'agents.detect');
  if (Array.isArray(agents)) {
    setHostAgents(hostId, agents);
  }
}

/** Legacy alias for `redetectAgents`. */
export const redetectTools = redetectAgents;

const hostAgentsVersion = new Map<string, number>();

export function bumpHostAgentsVersion(hostId: string): number {
  const next = (hostAgentsVersion.get(hostId) ?? 0) + 1;
  hostAgentsVersion.set(hostId, next);
  return next;
}

/** Monotonic client-side revision of a host's `hello.agents` / `hello.tools` snapshot. */
export function getHostAgentsVersion(hostId: string): number {
  return hostAgentsVersion.get(hostId) ?? 0;
}

export function setHostAgents(hostId: string, agents: AgentInfo[]) {
  bumpHostAgentsVersion(hostId);
  setState((s) => ({
    hosts: s.hosts.map((h) => {
      if (h.config.id !== hostId || !h.status.hello) return h;
      const { tools, acpAgents } = mirrorAgentsToLegacy(agents, h.status.hello.tools);
      return {
        ...h,
        status: {
          ...h.status,
          hello: {
            ...h.status.hello,
            agents,
            acpAgents,
            ...(tools ? { tools } : {}),
          },
        },
      };
    }),
  }));
}

/** Apply `agents` only if no newer agent-list update arrived since `expectedVersion`. */
export function setHostAgentsIfCurrent(hostId: string, expectedVersion: number, agents: AgentInfo[]): boolean {
  if (getHostAgentsVersion(hostId) !== expectedVersion) return false;
  setHostAgents(hostId, agents);
  return true;
}

export function setHostTools(hostId: string, tools: ToolInfo[]) {
  bumpHostAgentsVersion(hostId);
  setState((s) => ({
    hosts: s.hosts.map((h) => {
      if (h.config.id !== hostId || !h.status.hello) return h;
      const agents = h.status.hello.agents;
      if (!agents || agents.length === 0) {
        return { ...h, status: { ...h.status, hello: { ...h.status.hello, tools } } };
      }
      const incomingByKind = new Map(tools.map((t) => [t.kind as string, t]));
      // Keep incoming `tools` fresh fields and sync matching built-in `hello.agents` entries
      // instead of overwriting fresh fields with stale cached `agents`.
      const updatedAgents = agents.map((a) => {
        if (a.custom) return a;
        const fresh = incomingByKind.get(a.id);
        if (!fresh) return a;
        return {
          ...a,
          available: fresh.available,
          path: fresh.path,
          version: fresh.version,
          oauthIsolation: fresh.oauthIsolation ?? a.oauthIsolation,
          accountCount: fresh.accountCount ?? a.accountCount,
          activeAccountId: fresh.activeAccountId ?? null,
          activeAccountLabel: fresh.activeAccountLabel ?? null,
        };
      });
      const mergedTools = [...tools];
      const extraBuiltins = updatedAgents
        .filter((a) => !a.custom && !incomingByKind.has(a.id))
        .map(agentInfoToToolInfo);
      if (extraBuiltins.length > 0) {
        const tailIdx = mergedTools.findIndex(
          (t) => t.kind === 'acp' || t.kind === 'shell' || t.kind === 'files' || t.kind === 'browser',
        );
        if (tailIdx >= 0) mergedTools.splice(tailIdx, 0, ...extraBuiltins);
        else mergedTools.push(...extraBuiltins);
      }
      return {
        ...h,
        status: {
          ...h.status,
          hello: { ...h.status.hello, agents: updatedAgents, tools: mergedTools },
        },
      };
    }),
  }));
}

/** Apply legacy `tools` only if no newer agent-list update arrived since `expectedVersion`. */
export function setHostToolsIfCurrent(hostId: string, expectedVersion: number, tools: ToolInfo[]): boolean {
  if (getHostAgentsVersion(hostId) !== expectedVersion) return false;
  setHostTools(hostId, tools);
  return true;
}

export function setHostAcpAgents(hostId: string, acpAgents: AcpAgentInfo[]) {
  bumpHostAgentsVersion(hostId);
  const hasAcp = acpAgents.some((a) => a.enabled && a.available);
  setState((s) => ({
    hosts: s.hosts.map((h) => {
      if (h.config.id !== hostId || !h.status.hello) return h;
      let sawAcp = false;
      const tools = h.status.hello.tools.map((t) => {
        if (t.kind !== 'acp') return t;
        sawAcp = true;
        return { ...t, available: hasAcp };
      });
      if (!sawAcp && acpAgents.length > 0) {
        tools.push({
          kind: 'acp',
          available: hasAcp,
          path: null,
          version: null,
          structured: true,
        });
      }
      return { ...h, status: { ...h.status, hello: { ...h.status.hello, acpAgents, tools } } };
    }),
  }));
}

export function sessionInfo(hostId: string, sid: string): SessionInfo | undefined {
  return state.sessions[hostId]?.find((s) => s.id === sid);
}

/** All host sessions in sidebar order (for switching to the previous / next session and the command palette) */
export function orderedSessions(): { hostId: string; s: SessionInfo }[] {
  const out: { hostId: string; s: SessionInfo }[] = [];
  for (const h of state.hosts) {
    const list = (state.sessions[h.config.id] ?? []).filter(isHostSession);
    const pinned = list.filter((x) => x.pinned);
    for (const s of [...pinned, ...list.filter((x) => !x.pinned)]) out.push({ hostId: h.config.id, s });
  }
  return out;
}
