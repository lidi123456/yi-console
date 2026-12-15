import { type HistoryEntry, type HistoryListResponse, type ToolKind } from './types';
import { rpc } from './transport';

export {
  entryKey,
  filterHistoryEntries,
  formatFileSize,
  groupHistoryByProject,
  HISTORY_TOOLS,
  LOCAL_HISTORY_TOOLS,
  mergeHistoryWithLiveSessions,
  normDir,
  underDir,
  type FilterHistoryOpts,
  type HistoryRange,
  type ProjectGroup,
} from './historyModel';

export interface HostHistoryCache {
  entries: HistoryEntry[];
  noiseCount: number;
  elapsedMs: number;
  updatedAt: number;
}

const hostCache = new Map<string, HostHistoryCache>();

export function getHostHistoryCache(hostId: string): HostHistoryCache | undefined {
  return hostCache.get(hostId);
}

export function setHostHistoryCache(hostId: string, cache: HostHistoryCache) {
  hostCache.set(hostId, cache);
}

export function clearHostHistoryCache(hostId: string) {
  hostCache.delete(hostId);
}

export interface FetchHostHistoryOpts {
  hostId: string;
  tools: ToolKind[];
  cwd?: string;
  sinceMs?: number;
  includeNoise?: boolean;
  refresh?: boolean;
  cachedFirst?: boolean;
  localOnly?: boolean;
  isAlive: () => boolean;
  onToolDone: (tool: ToolKind, res: HistoryListResponse) => void;
  onSyncChange: (tool: ToolKind, syncing: boolean) => void;
  onToolError: (tool: ToolKind, err: unknown) => void;
}

function normalizeListResponse(raw: HistoryListResponse | HistoryEntry[]): HistoryListResponse {
  if (Array.isArray(raw)) {
    return {
      entries: raw,
      noiseCount: 0,
      fromCache: false,
      syncing: false,
      truncated: false,
      elapsedMs: 0,
    };
  }
  return raw;
}

/** Query each tool in parallel; if a tool returns a stale cache with `syncing: true`, refresh it in the background. */
export function fetchHostHistory(opts: FetchHostHistoryOpts) {
  const {
    hostId,
    tools,
    cwd,
    sinceMs,
    includeNoise = false,
    refresh = false,
    cachedFirst = true,
    localOnly = false,
    isAlive,
    onToolDone,
    onSyncChange,
    onToolError,
  } = opts;

  for (const tool of tools) {
    rpc<HistoryListResponse | HistoryEntry[]>(hostId, 'history.list', {
      agent: tool,
      tool,
      cwd: cwd || undefined,
      sinceMs: sinceMs && sinceMs > 0 ? sinceMs : undefined,
      includeNoise,
      refresh,
      cachedFirst,
      localOnly,
      envelope: true,
    })
      .then((raw) => {
        if (!isAlive()) return;
        const res = normalizeListResponse(raw);
        onToolDone(tool, res);
        if (res.syncing && !refresh && !localOnly) {
          onSyncChange(tool, true);
          rpc<HistoryListResponse | HistoryEntry[]>(hostId, 'history.list', {
            agent: tool,
            tool,
            cwd: cwd || undefined,
            sinceMs: sinceMs && sinceMs > 0 ? sinceMs : undefined,
            includeNoise,
            refresh: true,
            cachedFirst: false,
            localOnly: false,
            envelope: true,
          })
            .then((freshRaw) => {
              if (!isAlive()) return;
              onToolDone(tool, normalizeListResponse(freshRaw));
            })
            .catch(() => {})
            .finally(() => {
              if (isAlive()) onSyncChange(tool, false);
            });
        }
      })
      .catch((err) => {
        if (isAlive()) onToolError(tool, err);
      });
  }
}
