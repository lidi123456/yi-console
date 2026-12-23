import type { ActionPolicy, ConnectorToolDef, McpServerRef, PolicyDecision } from './bots';

export type McpServerOrigin = 'builtin' | 'external' | 'native';
export type RiskFilter = 'all' | 'read' | 'write' | 'destructive';

export interface ConnectorToolsServerGroup {
  server: McpServerRef;
  tools: ConnectorToolDef[];
  error?: string;
}

export interface CapTreeSelection {
  kind: 'all' | 'server' | 'subgroup';
  serverName?: string;
  groupId?: string;
}

export interface CapTreeSubgroup {
  id: string;
  label: string;
  totalCount: number;
  matchedCount: number;
  tools: ConnectorToolDef[];
}

export interface CapTreeServerNode {
  server: McpServerRef;
  name: string;
  origin: McpServerOrigin;
  totalCount: number;
  matchedCount: number;
  error?: string;
  tools: ConnectorToolDef[];
  subgroups: CapTreeSubgroup[];
}

export interface CapabilitiesTreeModel {
  allTotalCount: number;
  allMatchedCount: number;
  builtinServers: CapTreeServerNode[];
  externalServers: CapTreeServerNode[];
  showTree: boolean;
  defaultExpandedServers: string[];
  allNodesByName: Map<string, CapTreeServerNode>;
}

export interface ResolvedToolPolicyState {
  decision: PolicyDecision;
  defaultDecision: PolicyDecision;
  customized: boolean;
  matchedKey: string | null;
}

export const SUBGROUP_TOOL_THRESHOLD = 15;
export const OTHER_SUBGROUP_ID = '__other__';

/** Compute a deterministic structural signature across all McpServerRef fields for silent hot-refresh. */
export function buildMcpServersSignature(servers: readonly McpServerRef[]): string {
  return servers
    .map((s) =>
      JSON.stringify([
        s.name ?? '',
        s.transport ?? '',
        s.url ?? '',
        s.command ?? '',
        s.args ?? [],
        s.mount ?? '',
        s.riskDefault ?? '',
        s.source ?? '',
        s.description ?? '',
      ]),
    )
    .join('|');
}

function isLoopbackPrimaryMcpUrl(rawUrl: string | null | undefined): boolean {
  if (!rawUrl || typeof rawUrl !== 'string') return false;
  try {
    const u = new URL(rawUrl);
    if (u.protocol !== 'http:') return false;
    const host = u.hostname.toLowerCase().replace(/^\[|\]$/g, '');
    const isLoopback = host === '127.0.0.1' || host === 'localhost' || host === '::1';
    if (!isLoopback) return false;
    const pathname = u.pathname.replace(/\/+$/, '') || '/';
    return pathname === '/mcp';
  } catch {
    return false;
  }
}

/**
 * Classify each declared MCP server into `builtin`, `native`, or `external`.
 *
 * - Explicit `server.source` always wins (`builtin` / `native` / `external`; unknown custom tags map to `external`).
 * - When `source` is omitted (older connectors or third-party servers), ONLY the first loopback `/mcp`
 *   HTTP server (when no earlier server is already `builtin`) is inferred as `builtin`; any additional
 *   loopback `/mcp` servers on other ports, `/mcp/upstream`, or `stdio` servers are classified as `external`.
 */
export function classifyMcpServerOrigins(servers: readonly McpServerRef[]): Map<string, McpServerOrigin> {
  const result = new Map<string, McpServerOrigin>();
  let hasBuiltin = servers.some((s) => (s.source ?? '').trim().toLowerCase() === 'builtin');

  for (const srv of servers) {
    const raw = (srv.source ?? '').trim().toLowerCase();
    let origin: McpServerOrigin;
    if (raw === 'builtin') {
      origin = 'builtin';
    } else if (raw === 'native') {
      origin = 'native';
    } else if (raw) {
      origin = 'external';
    } else if (!hasBuiltin && (srv.transport === 'http' || !srv.transport) && isLoopbackPrimaryMcpUrl(srv.url)) {
      origin = 'builtin';
      hasBuiltin = true;
    } else {
      origin = 'external';
    }
    result.set(srv.name, origin);
  }
  return result;
}

/** Normalize a raw connector-declared or backend domain identifier into a lowercase `[a-z0-9_]` slug (`1..=32` chars). */
export function normalizeDomainId(raw: unknown): string | null {
  if (typeof raw !== 'string') return null;
  const cleaned = raw
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '_')
    .replace(/^_+|_+$/g, '');
  if (!cleaned || cleaned.length > 32) return null;
  return cleaned;
}

/** Extract an explicit domain declared by the connector in MCP tool `annotations` (`yiDomain` -> `domain` -> `category`). */
export function extractExplicitToolDomain(annotations: Record<string, unknown> | undefined): string | null {
  if (!annotations || typeof annotations !== 'object') return null;
  for (const key of ['yiDomain', 'domain', 'category'] as const) {
    const norm = normalizeDomainId(annotations[key]);
    if (norm) return norm;
  }
  return null;
}

/** Resolve a tool's connector-declared domain (`annotations.yiDomain`/`domain`/`category` -> backend `tool.domain`). */
export function resolveDeclaredToolDomain(tool: ConnectorToolDef): string | null {
  return extractExplicitToolDomain(tool.annotations) ?? normalizeDomainId(tool.domain);
}

/** Extract unique non-MCP channel capabilities (filtering out `mcp` and legacy `tools` alias). */
export function extractChannelCapabilities(
  capabilities: readonly string[] | undefined,
  labelFn: (cap: string) => string,
): string[] {
  if (!capabilities || capabilities.length === 0) return [];
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of capabilities) {
    const norm = String(raw ?? '').trim().toLowerCase();
    if (!norm || norm === 'mcp' || norm === 'tools') continue;
    const label = labelFn(raw).trim();
    if (!label || seen.has(label)) continue;
    seen.add(label);
    out.push(label);
  }
  return out;
}

export function defaultDecisionForRisk(policy: ActionPolicy | undefined, risk: string): PolicyDecision {
  if (risk === 'read') return policy?.toolRead ?? 'auto';
  if (risk === 'destructive') return policy?.toolDestructive ?? 'confirm';
  return policy?.toolWrite ?? 'confirm';
}

/**
 * Resolve effective per-tool decision matching Rust `ActionPolicy::resolve_tool`:
 * 1. Exact `server:tool` override
 * 2. Legacy bare `tool` override fallback
 * 3. Risk-tier default (`toolRead` / `toolWrite` / `toolDestructive`)
 */
export function resolveToolPolicyState(
  policy: ActionPolicy | undefined,
  serverName: string,
  toolName: string,
  risk: string,
): ResolvedToolPolicyState {
  const defaultDecision = defaultDecisionForRisk(policy, risk);
  const overrides = policy?.toolOverrides;
  const scopedKey = serverName ? `${serverName}:${toolName}` : toolName;
  if (overrides && Object.prototype.hasOwnProperty.call(overrides, scopedKey)) {
    return {
      decision: overrides[scopedKey],
      defaultDecision,
      customized: true,
      matchedKey: scopedKey,
    };
  }
  if (serverName && overrides && Object.prototype.hasOwnProperty.call(overrides, toolName)) {
    return {
      decision: overrides[toolName],
      defaultDecision,
      customized: true,
      matchedKey: toolName,
    };
  }
  return {
    decision: defaultDecision,
    defaultDecision,
    customized: false,
    matchedKey: null,
  };
}

export interface BatchPolicyUpdateResult {
  nextOverrides: Record<string, PolicyDecision>;
  changedCount: number;
  writeCount: number;
  destructiveCount: number;
}

/**
 * Compute next `toolOverrides` atomically for a scoped batch permission update or default reset.
 *
 * `writeCount` and `destructiveCount` count ONLY write / destructive tools whose effective
 * decision is newly changing to `decision` (e.g. tools newly promoted to `'auto'`), so an
 * already-`'auto'` write or destructive tool never triggers a false confirmation warning.
 */
export function buildBatchPolicyOverrides(
  policy: ActionPolicy | undefined,
  tools: readonly ConnectorToolDef[],
  defaultServerName: string,
  decision: PolicyDecision | 'default',
): BatchPolicyUpdateResult {
  const next: Record<string, PolicyDecision> = { ...(policy?.toolOverrides ?? {}) };
  let changedCount = 0;
  let writeCount = 0;
  let destructiveCount = 0;

  for (const tl of tools) {
    const srv = tl.server ?? defaultServerName;
    const scopedKey = srv ? `${srv}:${tl.name}` : tl.name;
    const currentState = resolveToolPolicyState(policy, srv, tl.name, tl.risk);

    if (decision === 'default') {
      let deleted = false;
      if (Object.prototype.hasOwnProperty.call(next, scopedKey)) {
        delete next[scopedKey];
        deleted = true;
      }
      if (srv && Object.prototype.hasOwnProperty.call(next, tl.name)) {
        delete next[tl.name];
        deleted = true;
      }
      if (deleted) changedCount += 1;
    } else {
      const overrideChanges = next[scopedKey] !== decision;
      const effectiveChanges = currentState.decision !== decision;
      if (overrideChanges) {
        next[scopedKey] = decision;
        changedCount += 1;
      }
      if (effectiveChanges) {
        if (tl.risk === 'destructive') {
          destructiveCount += 1;
        } else if (tl.risk !== 'read') {
          writeCount += 1;
        }
      }
    }
  }

  return { nextOverrides: next, changedCount, writeCount, destructiveCount };
}

function normalizeRiskTier(risk: string | undefined): 'read' | 'write' | 'destructive' {
  if (risk === 'read') return 'read';
  if (risk === 'destructive') return 'destructive';
  return 'write';
}

function matchesToolFilter(
  tl: ConnectorToolDef,
  serverName: string,
  clusterId: string | null,
  query: string,
  riskFilter: RiskFilter,
  riskLabelFn: (r: string) => string,
): boolean {
  if (riskFilter !== 'all' && normalizeRiskTier(tl.risk) !== riskFilter) {
    return false;
  }
  if (!query) return true;
  if (tl.name.toLowerCase().includes(query)) return true;
  if ((tl.description ?? '').toLowerCase().includes(query)) return true;
  if ((tl.risk ?? '').toLowerCase().includes(query)) return true;
  if (riskLabelFn(tl.risk).toLowerCase().includes(query)) return true;
  if (serverName.toLowerCase().includes(query)) return true;
  const dom =
    clusterId && clusterId !== OTHER_SUBGROUP_ID
      ? clusterId
      : resolveDeclaredToolDomain(tl);
  if (dom && dom !== 'other') {
    if (dom.includes(query) || dom.replace(/_/g, ' ').includes(query)) return true;
  }
  return false;
}

/** Build the complete capabilities directory tree model from `connectors.tools` server groups.
 *
 * Domain subgroups are created purely from connector-declared domains (`annotations.yiDomain` /
 * `domain` / `category` or backend-resolved `tool.domain`). Unannotated third-party servers stay
 * flat under their server node with zero heuristic verb/noun guessing.
 */
export function buildCapabilitiesTree(
  servers: readonly ConnectorToolsServerGroup[],
  searchQuery: string,
  riskFilter: RiskFilter,
  riskLabelFn: (risk: string) => string,
  otherLabel: string,
): CapabilitiesTreeModel {
  const q = searchQuery.trim().toLowerCase();
  const originMap = classifyMcpServerOrigins(servers.map((g) => g.server));
  const builtinServers: CapTreeServerNode[] = [];
  const externalServers: CapTreeServerNode[] = [];
  const allNodesByName = new Map<string, CapTreeServerNode>();

  let allTotalCount = 0;
  let allMatchedCount = 0;

  for (const group of servers) {
    const srvName = group.server.name;
    const origin = originMap.get(srvName) ?? 'external';
    const rawTools = (group.tools ?? []).map((tl) => ({
      ...tl,
      server: tl.server || srvName,
    }));
    allTotalCount += rawTools.length;

    const clusterBuckets = new Map<string, ConnectorToolDef[]>();
    const toolClusterByKey = new Map<string, string>();
    let hasDeclaredDomains = false;

    if (rawTools.length >= SUBGROUP_TOOL_THRESHOLD) {
      for (const tl of rawTools) {
        const declared = resolveDeclaredToolDomain(tl);
        if (declared && declared !== 'other') {
          hasDeclaredDomains = true;
        }
        const cid = !declared || declared === 'other' ? OTHER_SUBGROUP_ID : declared;
        const list = clusterBuckets.get(cid) ?? [];
        list.push(tl);
        clusterBuckets.set(cid, list);
        toolClusterByKey.set(tl.name, cid);
      }
    }

    const useSubgroups = hasDeclaredDomains && clusterBuckets.size > 1;

    const matchedServerTools: ConnectorToolDef[] = [];
    for (const tl of rawTools) {
      const cid = useSubgroups ? (toolClusterByKey.get(tl.name) ?? OTHER_SUBGROUP_ID) : null;
      if (matchesToolFilter(tl, srvName, cid, q, riskFilter, riskLabelFn)) {
        matchedServerTools.push(tl);
      }
    }
    allMatchedCount += matchedServerTools.length;

    const subgroups: CapTreeSubgroup[] = [];
    if (useSubgroups) {
      const entries = [...clusterBuckets.entries()].sort(([aId, aList], [bId, bList]) => {
        if (aId === OTHER_SUBGROUP_ID) return 1;
        if (bId === OTHER_SUBGROUP_ID) return -1;
        if (bList.length !== aList.length) return bList.length - aList.length;
        return aId.localeCompare(bId);
      });
      for (const [cid, list] of entries) {
        const matched = list.filter((tl) => matchesToolFilter(tl, srvName, cid, q, riskFilter, riskLabelFn));
        subgroups.push({
          id: cid,
          label: cid === OTHER_SUBGROUP_ID ? otherLabel : cid.replace(/_/g, ' '),
          totalCount: list.length,
          matchedCount: matched.length,
          tools: matched,
        });
      }
    }

    const node: CapTreeServerNode = {
      server: group.server,
      name: srvName,
      origin,
      totalCount: rawTools.length,
      matchedCount: matchedServerTools.length,
      error: group.error,
      tools: matchedServerTools,
      subgroups,
    };

    allNodesByName.set(srvName, node);
    if (origin === 'builtin') {
      builtinServers.push(node);
    } else {
      externalServers.push(node);
    }
  }

  const hasSubgroupedServer = [...allNodesByName.values()].some((n) => n.subgroups.length > 0);
  const showTree = servers.length > 1 || hasSubgroupedServer || externalServers.length > 0;
  const defaultExpandedServers: string[] = [];
  if (servers.length === 1) {
    const only = [...allNodesByName.values()][0];
    if (only && only.subgroups.length > 0) {
      defaultExpandedServers.push(only.name);
    }
  }

  return {
    allTotalCount,
    allMatchedCount,
    builtinServers,
    externalServers,
    showTree,
    defaultExpandedServers,
    allNodesByName,
  };
}

/** Resolve the currently visible tool list + active header context for a tree selection. */
export function selectToolsFromTree(
  model: CapabilitiesTreeModel,
  selection: CapTreeSelection,
): { tools: ConnectorToolDef[]; activeServer: CapTreeServerNode | null; activeSubgroup: CapTreeSubgroup | null } {
  if (selection.kind === 'server' && selection.serverName) {
    const node = model.allNodesByName.get(selection.serverName) ?? null;
    if (node) {
      return { tools: node.tools, activeServer: node, activeSubgroup: null };
    }
  }
  if (selection.kind === 'subgroup' && selection.serverName && selection.groupId) {
    const node = model.allNodesByName.get(selection.serverName) ?? null;
    const sub = node?.subgroups.find((g) => g.id === selection.groupId) ?? null;
    if (node && sub) {
      return { tools: sub.tools, activeServer: node, activeSubgroup: sub };
    }
    if (node) {
      return { tools: node.tools, activeServer: node, activeSubgroup: null };
    }
  }
  const all: ConnectorToolDef[] = [];
  for (const s of model.builtinServers) all.push(...s.tools);
  for (const s of model.externalServers) all.push(...s.tools);
  return { tools: all, activeServer: null, activeSubgroup: null };
}
