export interface DirtyDraftEntry {
  draft: string;
  content: string;
  modified: number;
  size: number;
}

export function dirtyDraftKey(hostId: string, normPath: string): string {
  return `${hostId}\n${normPath}`;
}

/** Bounded LRU cache keeping unsaved disk-file drafts across component unmounts (disconnect, worktree/session switch). */
export function createDirtyDraftCache(maxEntries = 20, maxBytes = 4 * 1024 * 1024) {
  const entries = new Map<string, { entry: DirtyDraftEntry; bytes: number }>();
  let totalBytes = 0;

  const delKey = (key: string) => {
    const old = entries.get(key);
    if (!old) return;
    totalBytes = Math.max(0, totalBytes - old.bytes);
    entries.delete(key);
  };

  return {
    get(hostId: string, normPath: string): DirtyDraftEntry | null {
      const k = dirtyDraftKey(hostId, normPath);
      const hit = entries.get(k);
      if (!hit) return null;
      entries.delete(k);
      entries.set(k, hit);
      return { ...hit.entry };
    },
    set(hostId: string, normPath: string, entry: DirtyDraftEntry): void {
      const k = dirtyDraftKey(hostId, normPath);
      delKey(k);
      if (entry.draft === entry.content) return;
      const bytes = (entry.draft.length + entry.content.length) * 2;
      if (bytes > maxBytes) return;
      while (entries.size >= maxEntries || totalBytes + bytes > maxBytes) {
        const oldest = entries.keys().next().value;
        if (oldest === undefined) break;
        delKey(oldest);
      }
      entries.set(k, { entry: { ...entry }, bytes });
      totalBytes += bytes;
    },
    delete(hostId: string, normPath: string): void {
      delKey(dirtyDraftKey(hostId, normPath));
    },
    clearHost(hostId: string): void {
      const prefix = `${hostId}\n`;
      for (const k of [...entries.keys()]) {
        if (k.startsWith(prefix)) delKey(k);
      }
    },
    clearAll(): void {
      entries.clear();
      totalBytes = 0;
    },
    stats() {
      return { size: entries.size, totalBytes };
    },
  };
}

const defaultCache = createDirtyDraftCache();

export const getDirtyDraft = (hostId: string, normPath: string) => defaultCache.get(hostId, normPath);
export const setDirtyDraft = (hostId: string, normPath: string, entry: DirtyDraftEntry) =>
  defaultCache.set(hostId, normPath, entry);
export const deleteDirtyDraft = (hostId: string, normPath: string) => defaultCache.delete(hostId, normPath);
export const clearDirtyDraftsForHost = (hostId: string) => defaultCache.clearHost(hostId);
export const _resetDirtyDraftCacheForTests = () => defaultCache.clearAll();
