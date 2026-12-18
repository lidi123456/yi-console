// Pure, zero-DOM agent catalog resolver, MRU helper, filtering/grouping, and overflow partitioning.
// Contains zero concrete built-in AI agent names (OCP guarded).
import {
  defaultCapabilitiesFor,
  offlineBuiltinAgentIds,
  resolveAgentDisplay,
  TOOL_LABEL,
  type AcpAgentConfig,
  type AgentCapabilities,
  type AgentId,
  type Hello,
  type ToolInfo,
} from './types.ts';
import { fuzzyScore } from './fuzzy.ts';

export type AgentCategory = 'ai' | 'workspace';

export interface AgentCatalogItem {
  id: AgentId;
  displayName: string;
  color: string;
  custom: boolean;
  /** Always true for built-in agents under 1C; mirrors AcpAgentConfig.enabled for custom ACP. */
  enabled: boolean;
  available: boolean;
  path?: string | null;
  version?: string | null;
  accountCount: number;
  activeAccountLabel?: string | null;
  capabilities: AgentCapabilities;
  category: AgentCategory;
  isDraftOnly?: boolean;
}

/** Minimal structural input accepted from either AcpAgentConfig (HostTools) or McpAcpAgentRef (MCP). */
export interface DraftAcpAgentInput {
  id: string;
  name: string;
  enabled?: boolean;
  available?: boolean;
  color?: string | null;
  passMcpServers?: boolean;
}

export interface ResolveCatalogOpts {
  includeWorkspace?: boolean;
  includeShellOnly?: boolean;
  offlineFallback?: boolean;
  draftAcpAgents?: readonly (AcpAgentConfig | DraftAcpAgentInput)[];
}

const WORKSPACE_KINDS: readonly AgentId[] = ['shell', 'files', 'browser'];
const WORKSPACE_SET = new Set<string>(WORKSPACE_KINDS);

function workspaceDisplay(kind: AgentId): { displayName: string; color: string } {
  const disp = resolveAgentDisplay(kind);
  const label = (TOOL_LABEL as Record<string, string>)[kind] || disp.label;
  return { displayName: label, color: disp.color };
}

function normalizeAcpId(raw: string): AgentId {
  return raw.startsWith('acp:') ? raw : `acp:${raw}`;
}

function aiItemFromToolInfo(t: ToolInfo): AgentCatalogItem {
  const disp = resolveAgentDisplay(t.kind);
  return {
    id: t.kind,
    displayName: disp.label,
    color: disp.color,
    custom: false,
    enabled: true,
    available: t.available,
    path: t.path ?? null,
    version: t.version ?? null,
    accountCount: t.accountCount ?? 0,
    activeAccountLabel: t.activeAccountLabel ?? null,
    capabilities: defaultCapabilitiesFor(t.kind),
    category: 'ai',
  };
}

/**
 * Resolve the unified host catalog with two explicit layers:
 * 1. AI Agent layer: prefers v2 `hello.agents`, falls back to v1 `hello.tools` (+ offline base table when
 *    `offlineFallback: true`) + `hello.acpAgents`, then overlays `draftAcpAgents` preserving live availability.
 * 2. Workspace layer (`includeWorkspace` / `includeShellOnly`): always reads `shell`/`files`/`browser` from
 *    `hello.tools` even when v2 `hello.agents` is present, falling back to unavailable entries under `offlineFallback`.
 */
export function resolveHostAgentCatalog(
  hello: Partial<Pick<Hello, 'agents' | 'tools' | 'acpAgents'>> | null | undefined,
  opts?: ResolveCatalogOpts,
): AgentCatalogItem[] {
  const aiItems: AgentCatalogItem[] = [];
  const byId = new Map<AgentId, AgentCatalogItem>();

  const pushOrUpdate = (item: AgentCatalogItem) => {
    const existing = byId.get(item.id);
    if (existing) {
      Object.assign(existing, item);
      return;
    }
    byId.set(item.id, item);
    aiItems.push(item);
  };

  const liveAgents = hello?.agents;
  if (liveAgents && liveAgents.length > 0) {
    for (const a of liveAgents) {
      if (WORKSPACE_SET.has(a.id) || a.id === 'acp') continue;
      const disp = resolveAgentDisplay(a.id, liveAgents, hello?.acpAgents);
      pushOrUpdate({
        id: a.id,
        displayName: a.displayName || disp.label,
        color: a.color || disp.color,
        custom: a.custom,
        // Under 1C, built-in agents are always enabled; custom ACP mirrors AcpAgentConfig.enabled.
        enabled: a.custom ? a.enabled : true,
        available: a.available,
        path: a.path ?? null,
        version: a.version ?? null,
        accountCount: a.accountCount ?? 0,
        activeAccountLabel: a.activeAccountLabel ?? null,
        capabilities: a.capabilities ?? defaultCapabilitiesFor(a.custom ? 'acp' : a.id),
        category: 'ai',
      });
    }
  } else {
    if (opts?.offlineFallback) {
      for (const id of offlineBuiltinAgentIds()) {
        if (id === 'acp') continue;
        const disp = resolveAgentDisplay(id);
        pushOrUpdate({
          id,
          displayName: disp.label,
          color: disp.color,
          custom: false,
          enabled: true,
          available: false,
          path: null,
          version: null,
          accountCount: 0,
          activeAccountLabel: null,
          capabilities: defaultCapabilitiesFor(id),
          category: 'ai',
        });
      }
    }
    for (const t of hello?.tools ?? []) {
      if (WORKSPACE_SET.has(t.kind) || t.kind === 'acp') continue;
      const existing = byId.get(t.kind);
      if (existing) {
        existing.available = t.available;
        existing.path = t.path ?? null;
        existing.version = t.version ?? null;
        existing.accountCount = t.accountCount ?? 0;
        existing.activeAccountLabel = t.activeAccountLabel ?? null;
      } else {
        pushOrUpdate(aiItemFromToolInfo(t));
      }
    }
    for (const a of hello?.acpAgents ?? []) {
      const id = normalizeAcpId(a.id);
      pushOrUpdate({
        id,
        displayName: a.name || a.id,
        color: a.color || 'var(--c-acp)',
        custom: true,
        enabled: a.enabled,
        available: a.available,
        path: a.path ?? null,
        version: a.version ?? null,
        accountCount: 0,
        activeAccountLabel: null,
        capabilities: defaultCapabilitiesFor('acp'),
        category: 'ai',
      });
    }
  }

  // Overlay draft / unsaved custom ACP entries while keeping live availability when already known.
  if (opts?.draftAcpAgents) {
    for (const draft of opts.draftAcpAgents) {
      if (!draft.id) continue;
      const id = normalizeAcpId(draft.id);
      const existing = byId.get(id);
      const baseCaps = existing?.capabilities ?? defaultCapabilitiesFor('acp');
      const nextCaps: AgentCapabilities =
        draft.passMcpServers !== undefined ? { ...baseCaps, mcp: draft.passMcpServers } : baseCaps;
      if (existing) {
        existing.displayName = draft.name || existing.displayName;
        if (draft.enabled !== undefined) existing.enabled = draft.enabled;
        if (draft.color) existing.color = draft.color;
        existing.capabilities = nextCaps;
        existing.isDraftOnly = false;
      } else {
        const hasLiveAvail = 'available' in draft && draft.available !== undefined;
        pushOrUpdate({
          id,
          displayName: draft.name || (id.startsWith('acp:') ? id.slice(4) : id),
          color: draft.color || 'var(--c-acp)',
          custom: true,
          enabled: draft.enabled ?? true,
          available: hasLiveAvail ? Boolean(draft.available) : false,
          path: null,
          version: null,
          accountCount: 0,
          activeAccountLabel: null,
          capabilities: nextCaps,
          category: 'ai',
          isDraftOnly: !hasLiveAvail,
        });
      }
    }
  }

  // Workspace layer: always reads from hello.tools regardless of v2 hello.agents presence.
  const workspaceTargets: readonly AgentId[] = opts?.includeWorkspace
    ? WORKSPACE_KINDS
    : opts?.includeShellOnly
      ? ['shell']
      : [];
  const workspaceItems: AgentCatalogItem[] = [];
  if (workspaceTargets.length > 0) {
    const toolsByKind = new Map<string, ToolInfo>();
    for (const t of hello?.tools ?? []) toolsByKind.set(t.kind, t);
    for (const kind of workspaceTargets) {
      const live = toolsByKind.get(kind);
      if (live) {
        const { displayName, color } = workspaceDisplay(kind);
        workspaceItems.push({
          id: kind,
          displayName,
          color,
          custom: false,
          enabled: true,
          available: live.available,
          path: live.path ?? null,
          version: live.version ?? null,
          accountCount: 0,
          activeAccountLabel: null,
          capabilities: defaultCapabilitiesFor(kind),
          category: 'workspace',
        });
      } else if (opts?.offlineFallback) {
        const { displayName, color } = workspaceDisplay(kind);
        workspaceItems.push({
          id: kind,
          displayName,
          color,
          custom: false,
          enabled: true,
          available: false,
          path: null,
          version: null,
          accountCount: 0,
          activeAccountLabel: null,
          capabilities: defaultCapabilitiesFor(kind),
          category: 'workspace',
        });
      }
    }
  }

  return [...aiItems, ...workspaceItems];
}

// --- Device-local MRU (strictly 3A: automatic MRU only, zero manual pinning) ---

export const AGENT_MRU_KEY = 'agent-mru';
export const AGENT_MRU_MAX = 20;

export function getAgentMru(): AgentId[] {
  if (typeof localStorage === 'undefined') return [];
  try {
    const raw = localStorage.getItem(AGENT_MRU_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    const out: AgentId[] = [];
    const seen = new Set<string>();
    for (const entry of parsed) {
      if (typeof entry !== 'string') continue;
      const trimmed = entry.trim();
      if (!trimmed || WORKSPACE_SET.has(trimmed) || seen.has(trimmed)) continue;
      seen.add(trimmed);
      out.push(trimmed);
      if (out.length >= AGENT_MRU_MAX) break;
    }
    return out;
  } catch {
    return [];
  }
}

export function recordAgentUse(agentId: AgentId): AgentId[] {
  const id = (agentId ?? '').trim();
  const prev = getAgentMru();
  if (!id || WORKSPACE_SET.has(id) || id === 'acp') return prev;
  const next = [id, ...prev.filter((x) => x !== id)].slice(0, AGENT_MRU_MAX);
  if (typeof localStorage !== 'undefined') {
    try {
      localStorage.setItem(AGENT_MRU_KEY, JSON.stringify(next));
    } catch {
      /* ignore private mode / quota errors */
    }
  }
  return next;
}

// --- Filtering, Grouping, Search-through & Overflow ---

export interface QueryCatalogOpts {
  query?: string;
  requireAvailable?: boolean;
  requireEnabled?: boolean;
  requireStructured?: boolean;
  requireMcp?: boolean;
  requireAuth?: boolean;
  requireQuota?: boolean;
  isBot?: boolean;
  excludeIds?: readonly AgentId[];
  category?: AgentCategory | 'all';
  mru?: readonly AgentId[];
  mruThreshold?: number;
  mruLimit?: number;
}

export interface AgentCatalogGroup {
  key: 'recent' | 'ai' | 'custom' | 'workspace' | 'search';
  items: AgentCatalogItem[];
}

export function scoreAgentMatch(item: Pick<AgentCatalogItem, 'id' | 'displayName'>, query: string): number {
  const q = query.trim();
  if (!q) return 0;
  const slug = item.id.startsWith('acp:') ? item.id.slice(4) : '';
  let best = fuzzyScore(item.displayName, q);
  best = Math.max(best, fuzzyScore(item.id, q));
  if (slug) best = Math.max(best, fuzzyScore(slug, q));
  return best;
}

export function queryAgentCatalog(
  items: readonly AgentCatalogItem[],
  opts?: QueryCatalogOpts,
): {
  total: number;
  showSearch: boolean;
  groups: AgentCatalogGroup[];
  flat: AgentCatalogItem[];
} {
  const exclude = opts?.excludeIds?.length ? new Set(opts.excludeIds) : null;
  const cat = opts?.category ?? 'all';
  const filtered = items.filter((item) => {
    if (exclude?.has(item.id)) return false;
    if (cat !== 'all' && item.category !== cat) return false;
    if (opts?.requireAvailable && !item.available) return false;
    if (opts?.requireEnabled && !item.enabled) return false;
    if (opts?.isBot) {
      if (item.category !== 'ai' || item.custom || !item.available || !item.capabilities.structured || !item.capabilities.mcp) {
        return false;
      }
    } else {
      if (opts?.requireStructured && !item.capabilities.structured) return false;
      if (opts?.requireMcp && !item.capabilities.mcp) return false;
      if (opts?.requireAuth && item.capabilities.authMode === 'none') return false;
      if (opts?.requireQuota && !item.capabilities.quota) return false;
    }
    return true;
  });

  const total = filtered.length;
  const threshold = opts?.mruThreshold ?? 6;
  const showSearch = total > threshold;
  const mruList = opts?.mru ?? [];
  const mruRank = new Map<string, number>();
  mruList.forEach((id, idx) => {
    if (!mruRank.has(id)) mruRank.set(id, idx);
  });

  const q = (opts?.query ?? '').trim();
  if (q) {
    const scored = filtered
      .map((item, index) => ({ item, index, score: scoreAgentMatch(item, q) }))
      .filter((x) => x.score >= 0)
      .sort((a, b) => {
        if (b.score !== a.score) return b.score - a.score;
        const ra = mruRank.get(a.item.id) ?? Number.MAX_SAFE_INTEGER;
        const rb = mruRank.get(b.item.id) ?? Number.MAX_SAFE_INTEGER;
        if (ra !== rb) return ra - rb;
        return a.index - b.index;
      })
      .map((x) => x.item);
    const groups: AgentCatalogGroup[] = scored.length > 0 ? [{ key: 'search', items: scored }] : [];
    return { total, showSearch, groups, flat: scored };
  }

  const groups: AgentCatalogGroup[] = [];
  const recentIds = new Set<string>();
  if (showSearch && mruList.length > 0) {
    const mruLimit = opts?.mruLimit ?? 4;
    const byId = new Map(filtered.map((item) => [item.id, item]));
    const recent: AgentCatalogItem[] = [];
    for (const id of mruList) {
      const hit = byId.get(id);
      if (hit && hit.category === 'ai' && !recentIds.has(hit.id)) {
        recentIds.add(hit.id);
        recent.push(hit);
        if (recent.length >= mruLimit) break;
      }
    }
    if (recent.length > 0) {
      groups.push({ key: 'recent', items: recent });
    }
  }

  const ai: AgentCatalogItem[] = [];
  const custom: AgentCatalogItem[] = [];
  const workspace: AgentCatalogItem[] = [];
  for (const item of filtered) {
    if (recentIds.has(item.id)) continue;
    if (item.category === 'workspace') workspace.push(item);
    else if (item.custom) custom.push(item);
    else ai.push(item);
  }

  if (ai.length > 0) groups.push({ key: 'ai', items: ai });
  if (custom.length > 0) groups.push({ key: 'custom', items: custom });
  if (workspace.length > 0) groups.push({ key: 'workspace', items: workspace });

  const flat = groups.flatMap((g) => g.items);
  return { total, showSearch, groups, flat };
}

export function partitionManagementCatalog(
  items: readonly AgentCatalogItem[],
  opts: {
    query?: string;
    isPromoted?: (item: AgentCatalogItem) => boolean;
    sortPrimary?: (a: AgentCatalogItem, b: AgentCatalogItem) => number;
  } = {},
): {
  searching: boolean;
  primary: AgentCatalogItem[];
  uninstalled: AgentCatalogItem[];
} {
  const q = (opts.query ?? '').trim();
  if (q) {
    const matched = items
      .map((item, index) => ({ item, index, score: scoreAgentMatch(item, q) }))
      .filter((x) => x.score >= 0)
      .sort((a, b) => (b.score !== a.score ? b.score - a.score : a.index - b.index))
      .map((x) => x.item);
    return { searching: true, primary: matched, uninstalled: [] };
  }

  const primary: AgentCatalogItem[] = [];
  const uninstalled: AgentCatalogItem[] = [];
  for (const item of items) {
    if (item.available || opts.isPromoted?.(item)) primary.push(item);
    else uninstalled.push(item);
  }
  if (opts.sortPrimary) {
    const order = new Map(primary.map((item, idx) => [item.id, idx]));
    primary.sort((a, b) => opts.sortPrimary!(a, b) || (order.get(a.id) ?? 0) - (order.get(b.id) ?? 0));
  }
  return { searching: false, primary, uninstalled };
}

export function partitionOverflowAgents<T extends { id: AgentId; count?: number; pending?: boolean }>(
  items: readonly T[],
  opts: {
    maxVisible: number;
    activeId?: AgentId | '';
    keepZeroCountInOverflow?: boolean;
    freezeOrder?: boolean;
  },
): {
  visible: T[];
  overflow: T[];
} {
  const maxVisible = Math.max(0, opts.maxVisible);
  const activeId = opts.activeId || '';
  const keepZero = !!opts.keepZeroCountInOverflow;
  const freeze = !!opts.freezeOrder;

  const nonZero: T[] = [];
  const zeroTail: T[] = [];
  for (const item of items) {
    const cnt = item.count ?? 0;
    if (keepZero && cnt <= 0 && item.id !== activeId) {
      zeroTail.push(item);
    } else {
      nonZero.push(item);
    }
  }

  const ranked = freeze
    ? nonZero
    : nonZero
        .map((item, idx) => ({ item, idx }))
        .sort((a, b) => {
          const diff = (b.item.count ?? 0) - (a.item.count ?? 0);
          return diff !== 0 ? diff : a.idx - b.idx;
        })
        .map((x) => x.item);

  const visible = ranked.slice(0, maxVisible);
  const restRanked = ranked.slice(maxVisible);

  // Guarantee the active filter item never falls into the overflow menu when maxVisible > 0.
  if (activeId && maxVisible > 0 && !visible.some((x) => x.id === activeId)) {
    const idxInRest = restRanked.findIndex((x) => x.id === activeId);
    if (idxInRest >= 0) {
      const [activeItem] = restRanked.splice(idxInRest, 1);
      if (visible.length >= maxVisible) {
        const displaced = visible.pop()!;
        restRanked.unshift(displaced);
      }
      visible.push(activeItem);
    } else {
      const idxInZero = zeroTail.findIndex((x) => x.id === activeId);
      if (idxInZero >= 0) {
        const [activeItem] = zeroTail.splice(idxInZero, 1);
        if (visible.length >= maxVisible) {
          const displaced = visible.pop()!;
          restRanked.unshift(displaced);
        }
        visible.push(activeItem);
      }
    }
  }

  return {
    visible,
    overflow: [...restRanked, ...zeroTail],
  };
}
