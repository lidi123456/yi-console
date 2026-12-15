import {
  isHostSession,
  offlineBuiltinAgentIds,
  sessionAgentId,
  type AgentId,
  type AgentInfo,
  type HistoryEntry,
  type SessionInfo,
} from './types.ts';

/** Resolve queryable built-in history agent IDs from live `hello.agents` with offline/v1 fallback. */
export function resolveHistoryAgents(
  hello?: { agents?: readonly AgentInfo[]; tools?: readonly { kind: string; available?: boolean }[] } | null,
): AgentId[] {
  if (hello?.agents && hello.agents.length > 0) {
    return hello.agents
      .filter(
        (a) =>
          !a.custom &&
          a.capabilities.history.supported &&
          ((a.capabilities.history.localListable ?? a.capabilities.history.localReadable) || a.available),
      )
      .map((a) => a.id);
  }
  const avail = hello?.tools ? new Set(hello.tools.filter((x) => x.available).map((x) => x.kind)) : null;
  return offlineBuiltinAgentIds(
    (caps, id) =>
      caps.history.supported &&
      ((caps.history.localListable ?? caps.history.localReadable) || !avail || avail.has(id)),
  );
}

export type HistoryRange = '7d' | '30d' | 'all';

export interface ProjectGroup {
  key: string;
  name: string;
  path: string;
  branch: string | null;
  worktreeCount: number;
  entries: HistoryEntry[];
  tools: AgentId[];
  latestUpdatedAt: number;
  importableCount: number;
  importedCount: number;
}

export function normDir(p: string, home?: string): string {
  let d = p.trim();
  if (home && (d === '~' || d.startsWith('~/') || d.startsWith('~\\'))) d = home + d.slice(1);
  d = d.replace(/\\/g, '/').replace(/\/+$/, '');
  return /^[a-z]:/i.test(d) ? d.toLowerCase() : d;
}

export function underDir(p: string, dir: string): boolean {
  return p === dir || (dir === '/' && p.startsWith('/')) || p.startsWith(dir + '/');
}

export function formatFileSize(bytes?: number | null): string {
  if (!bytes || bytes <= 0) return '';
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GB`;
  if (bytes >= 1024 * 1024) return `${Math.round(bytes / (1024 * 1024))} MB`;
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${bytes} B`;
}

export function entryKey(h: Pick<HistoryEntry, 'agent' | 'tool' | 'id'>): string {
  return `${h.agent ?? h.tool}::${h.id}`;
}

/** Merge backend `importedSessionId` with live sessions in store so imports/deletions reflect instantly. */
export function mergeHistoryWithLiveSessions(
  entries: HistoryEntry[],
  liveSessions: SessionInfo[] | undefined,
): HistoryEntry[] {
  if (!liveSessions) return entries;
  const liveByExt = new Map<string, string>();
  const liveById = new Map<string, SessionInfo>();
  for (const s of liveSessions) {
    if (!isHostSession(s)) continue;
    liveById.set(s.id, s);
    if (s.externalId) liveByExt.set(`${sessionAgentId(s) ?? s.tool}::${s.externalId}`, s.id);
  }
  return entries.map((e) => {
    const liveMatch = liveByExt.get(entryKey(e));
    if (liveMatch) {
      return e.importedSessionId === liveMatch ? e : { ...e, importedSessionId: liveMatch };
    }
    if (e.importedSessionId) {
      const bound = liveById.get(e.importedSessionId);
      if (!bound || (sessionAgentId(bound) ?? bound.tool) !== (e.agent ?? e.tool) || bound.externalId !== e.id) {
        return { ...e, importedSessionId: null };
      }
    }
    return e;
  });
}

export interface FilterHistoryOpts {
  dir?: string;
  home?: string;
  tool?: AgentId | '';
  q?: string;
  hideImported?: boolean;
  range?: HistoryRange;
  now?: number;
}

export function filterHistoryEntries(
  entries: HistoryEntry[],
  { dir = '', home, tool = '', q = '', hideImported = true, range = 'all', now = Date.now() }: FilterHistoryOpts,
): { inDir: HistoryEntry[]; inRange: HistoryEntry[]; filtered: HistoryEntry[]; importedHidden: number } {
  const normFilterDir = dir ? normDir(dir, home) : '';
  const inDir = normFilterDir
    ? entries.filter((h) => {
        const cwdMatch = !!h.cwd && underDir(normDir(h.cwd, home), normFilterDir);
        const rootMatch = !!h.projectRoot && underDir(normDir(h.projectRoot, home), normFilterDir);
        return cwdMatch || rootMatch;
      })
    : entries;

  const since =
    range === '7d'
      ? now - 7 * 86_400_000
      : range === '30d'
        ? now - 30 * 86_400_000
        : 0;
  const inRange = since > 0 ? inDir.filter((h) => h.updatedAt >= since) : inDir;

  const ql = q.trim().toLowerCase();
  const importedHidden = inRange.filter((h) => !!h.importedSessionId).length;
  const filtered = inRange.filter((h) => {
    if (hideImported && h.importedSessionId) return false;
    if (tool && (h.agent ?? h.tool) !== tool) return false;
    if (!ql) return true;
    const hay = `${h.title} ${h.cwd} ${h.projectRoot ?? ''} ${h.branch ?? ''} ${h.id}`.toLowerCase();
    return hay.includes(ql);
  });

  return { inDir, inRange, filtered, importedHidden };
}

/** Group entries by git repository root (or normalized cwd), rolling linked worktrees into one group. */
export function groupHistoryByProject(
  entries: HistoryEntry[],
  home?: string,
  agentOrder?: readonly AgentId[],
): ProjectGroup[] {
  const order = agentOrder ?? offlineBuiltinAgentIds((c) => c.history.supported);
  const map = new Map<
    string,
    {
      path: string;
      branch: string | null;
      worktreePaths: Set<string>;
      entries: HistoryEntry[];
      tools: Set<AgentId>;
      latestUpdatedAt: number;
      importableCount: number;
      importedCount: number;
    }
  >();

  for (const h of entries) {
    const rawRoot = h.projectRoot || h.cwd || '';
    const normKey = rawRoot ? normDir(rawRoot, home) : '__unknown__';
    let g = map.get(normKey);
    if (!g) {
      g = {
        path: rawRoot,
        branch: null,
        worktreePaths: new Set(),
        entries: [],
        tools: new Set(),
        latestUpdatedAt: 0,
        importableCount: 0,
        importedCount: 0,
      };
      map.set(normKey, g);
    }
    g.entries.push(h);
    g.tools.add(h.agent ?? h.tool);
    if (h.updatedAt > g.latestUpdatedAt) g.latestUpdatedAt = h.updatedAt;
    if (h.importedSessionId) g.importedCount += 1;
    else g.importableCount += 1;
    if (h.projectRoot && h.cwd && normDir(h.cwd, home) !== normDir(h.projectRoot, home)) {
      g.worktreePaths.add(normDir(h.cwd, home));
    } else if (!g.branch && h.branch) {
      g.branch = h.branch;
    }
    if (!g.branch && h.branch) {
      g.branch = h.branch;
    }
  }

  const out: ProjectGroup[] = [];
  for (const [key, g] of map) {
    const clean = g.path.replace(/\\/g, '/').replace(/\/+$/, '');
    const name = clean ? clean.split('/').filter(Boolean).pop() || clean : '';
    g.entries.sort((a, b) => b.updatedAt - a.updatedAt);
    out.push({
      key,
      name,
      path: g.path,
      branch: g.branch,
      worktreeCount: g.worktreePaths.size,
      entries: g.entries,
      tools: [
        ...order.filter((t) => g.tools.has(t)),
        ...Array.from(g.tools).filter((t) => !order.includes(t)),
      ],
      latestUpdatedAt: g.latestUpdatedAt,
      importableCount: g.importableCount,
      importedCount: g.importedCount,
    });
  }
  out.sort((a, b) => b.latestUpdatedAt - a.latestUpdatedAt);
  return out;
}
