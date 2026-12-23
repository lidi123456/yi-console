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
export const SUBGROUP_MIN_CLUSTER_SIZE = 2;
export const OTHER_SUBGROUP_ID = '__other__';

const GENERIC_ACTION_VERBS = new Set([
  'abort',
  'accept',
  'add',
  'all',
  'and',
  'append',
  'approve',
  'archive',
  'assign',
  'attach',
  'award',
  'batch',
  'browse',
  'bulk',
  'by',
  'cancel',
  'check',
  'cherry',
  'clean',
  'cleanup',
  'clear',
  'clone',
  'close',
  'compare',
  'complete',
  'confirm',
  'convert',
  'copy',
  'count',
  'create',
  'current',
  'decline',
  'delete',
  'demote',
  'describe',
  'detach',
  'diff',
  'disable',
  'download',
  'draft',
  'edit',
  'enable',
  'execute',
  'export',
  'extract',
  'fetch',
  'find',
  'flush',
  'for',
  'fork',
  'format',
  'forward',
  'from',
  'get',
  'health',
  'import',
  'in',
  'info',
  'insert',
  'inspect',
  'invite',
  'join',
  'kick',
  'kill',
  'leave',
  'link',
  'list',
  'lock',
  'lookup',
  'mark',
  'merge',
  'move',
  'my',
  'new',
  'of',
  'on',
  'open',
  'or',
  'overwrite',
  'parse',
  'patch',
  'pause',
  'pick',
  'pin',
  'ping',
  'play',
  'post',
  'promote',
  'prune',
  'publish',
  'pull',
  'purge',
  'push',
  'put',
  'query',
  'quote',
  'read',
  'rebase',
  'recall',
  'refresh',
  'reject',
  'remove',
  'rename',
  'render',
  'reopen',
  'reply',
  'reset',
  'resolve',
  'resume',
  'retry',
  'revert',
  'revoke',
  'run',
  'schedule',
  'search',
  'send',
  'set',
  'share',
  'show',
  'spawn',
  'star',
  'start',
  'status',
  'stop',
  'submit',
  'subscribe',
  'sync',
  'test',
  'to',
  'toggle',
  'transition',
  'trigger',
  'unapprove',
  'unarchive',
  'unassign',
  'unlink',
  'unlock',
  'unpin',
  'unresolve',
  'unstar',
  'unsubscribe',
  'unwatch',
  'update',
  'upload',
  'validate',
  'verify',
  'view',
  'watch',
  'with',
  'write',
]);

/** Compound domain phrases checked before skipping leading verbs (e.g. `create_merge_request` -> `merge_request`). */
const COMPOUND_DOMAIN_PAIRS: ReadonlyArray<readonly [string, string, string]> = [
  ['merge', 'request', 'merge_request'],
  ['pull', 'request', 'pull_request'],
  ['push', 'rule', 'push_rule'],
  ['work', 'item', 'work_item'],
  ['watch', 'rule', 'watch_rule'],
  ['deploy', 'key', 'deploy_key'],
  ['deploy', 'token', 'deploy_token'],
  ['access', 'token', 'access_token'],
  ['feature', 'flag', 'feature_flag'],
  ['custom', 'field', 'custom_field'],
  ['service', 'desk', 'service_desk'],
];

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

function singularizeToken(token: string): string {
  if (token.length <= 3) return token;
  if (token.endsWith('ies') && token.length > 4) {
    return `${token.slice(0, -3)}y`;
  }
  if (/(ches|shes|xes|zes|sses)$/.test(token)) {
    return token.slice(0, -2);
  }
  if (token === 'statuses') return 'status';
  if (token === 'aliases') return 'alias';
  if (token.endsWith('s') && !token.endsWith('ss') && !token.endsWith('us') && !token.endsWith('is')) {
    return token.slice(0, -1);
  }
  return token;
}

/**
 * Two-stage generic domain cluster extraction for large MCP tool catalogs (>= 15 tools):
 * 1. Strip matching leading server/connector prefix tokens (e.g. `gitlab_`, `jira_`, `feishu_`).
 * 2. Check compound domain phrases (e.g. `merge_request`, `pull_request`), skip leading generic
 *    CRUD/action verbs (`get`, `list`, `create`, `delete`, ...), and singularize the resource noun.
 */
export function extractToolDomainCluster(toolName: string, serverName: string): string {
  const rawTokens = toolName
    .trim()
    .replace(/([a-z0-9])([A-Z])/g, '$1_$2')
    .replace(/([A-Z]+)([A-Z][a-z])/g, '$1_$2')
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '_')
    .split('_')
    .filter(Boolean);
  if (rawTokens.length === 0) return OTHER_SUBGROUP_ID;

  const baseServer = serverName
    .trim()
    .toLowerCase()
    .replace(/(?:_|-)(?:ext|native|upstream|mcp|bot|server)$/i, '');
  const prefixTokens = baseServer
    .replace(/[^a-z0-9]+/g, '_')
    .split('_')
    .filter(Boolean);

  let idx = 0;
  if (prefixTokens.length > 0) {
    // Strip full prefix token sequence if it matches and leaves at least 1 token
    if (
      rawTokens.length > prefixTokens.length &&
      prefixTokens.every((pt, i) => rawTokens[i] === pt)
    ) {
      idx = prefixTokens.length;
    } else if (rawTokens.length > 1 && rawTokens[0] === prefixTokens[0]) {
      idx = 1;
    }
  }

  let cursor = idx;
  while (cursor < rawTokens.length) {
    const cur = rawTokens[cursor];
    const next = cursor + 1 < rawTokens.length ? singularizeToken(rawTokens[cursor + 1]) : '';
    const compound = COMPOUND_DOMAIN_PAIRS.find(([a, b]) => cur === a && next === b);
    if (compound) {
      return compound[2];
    }
    if (GENERIC_ACTION_VERBS.has(cur)) {
      cursor += 1;
      continue;
    }
    return singularizeToken(cur);
  }

  // Fallback: if all tokens were in the verb table (e.g. `search` or `ping`), return last meaningful token
  return singularizeToken(rawTokens[rawTokens.length - 1] ?? OTHER_SUBGROUP_ID);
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
  if (clusterId && clusterId !== OTHER_SUBGROUP_ID && clusterId.includes(query)) return true;
  return false;
}

/** Build the complete capabilities directory tree model from `connectors.tools` server groups. */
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

    const useSubgroups = rawTools.length >= SUBGROUP_TOOL_THRESHOLD;
    const clusterBuckets = new Map<string, ConnectorToolDef[]>();
    const toolClusterByKey = new Map<string, string>();

    if (useSubgroups) {
      for (const tl of rawTools) {
        const cluster = extractToolDomainCluster(tl.name, srvName);
        const list = clusterBuckets.get(cluster) ?? [];
        list.push(tl);
        clusterBuckets.set(cluster, list);
      }

      // Collapse small clusters (< 2 tools) into `__other__`
      const otherTools: ConnectorToolDef[] = [];
      for (const [cid, list] of [...clusterBuckets.entries()]) {
        if (cid === OTHER_SUBGROUP_ID || list.length < SUBGROUP_MIN_CLUSTER_SIZE) {
          otherTools.push(...list);
          clusterBuckets.delete(cid);
        }
      }
      if (otherTools.length > 0) {
        clusterBuckets.set(OTHER_SUBGROUP_ID, otherTools);
      }
      for (const [cid, list] of clusterBuckets.entries()) {
        for (const tl of list) {
          toolClusterByKey.set(tl.name, cid);
        }
      }
    }

    const matchedServerTools: ConnectorToolDef[] = [];
    for (const tl of rawTools) {
      const cid = useSubgroups ? (toolClusterByKey.get(tl.name) ?? OTHER_SUBGROUP_ID) : null;
      if (matchesToolFilter(tl, srvName, cid, q, riskFilter, riskLabelFn)) {
        matchedServerTools.push(tl);
      }
    }
    allMatchedCount += matchedServerTools.length;

    const subgroups: CapTreeSubgroup[] = [];
    if (useSubgroups && clusterBuckets.size > 1) {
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
