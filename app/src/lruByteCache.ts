/**
 * Generic byte-budgeted LRU cache for async values (e.g., base64 data URLs of chat & markdown images).
 * Pure leaf module with zero React, store, or DOM dependencies.
 */

export interface PromiseByteLruOptions<V> {
  maxEntries: number;
  maxBytes: number;
  sizeOf: (value: V) => number;
  pendingBytes?: number;
}

export interface PromiseByteLru<V> {
  get(key: string): Promise<V> | undefined;
  /** Synchronously return the already-resolved cached value (or `undefined` if missing or still in flight). */
  getSync(key: string): V | undefined;
  getOrLoad(key: string, loader: () => Promise<V>): Promise<V>;
  delete(key: string): boolean;
  deletePrefix(prefix: string): number;
  clear(): void;
  stats(): { entries: number; bytes: number };
}

interface Entry<V> {
  promise: Promise<V>;
  bytes: number;
  hasValue?: boolean;
  value?: V;
}

export function createPromiseByteLru<V>(opts: PromiseByteLruOptions<V>): PromiseByteLru<V> {
  const maxEntries = Math.max(1, Math.floor(opts.maxEntries));
  const maxBytes = Math.max(1, Math.floor(opts.maxBytes));
  const pendingBytes = Math.max(0, Math.floor(opts.pendingBytes ?? 0));
  const map = new Map<string, Entry<V>>();
  let totalBytes = 0;

  const removeEntry = (key: string): boolean => {
    const cur = map.get(key);
    if (!cur) return false;
    map.delete(key);
    totalBytes = Math.max(0, totalBytes - cur.bytes);
    return true;
  };

  const evict = () => {
    while (map.size > maxEntries || (totalBytes > maxBytes && map.size > 0)) {
      const oldest = map.keys().next().value;
      if (oldest === undefined) break;
      removeEntry(oldest);
    }
  };

  const touch = (key: string, entry: Entry<V>) => {
    map.delete(key);
    map.set(key, entry);
  };

  return {
    get(key: string): Promise<V> | undefined {
      const cur = map.get(key);
      if (!cur) return undefined;
      touch(key, cur);
      return cur.promise;
    },

    getSync(key: string): V | undefined {
      const cur = map.get(key);
      if (!cur || !cur.hasValue) return undefined;
      touch(key, cur);
      return cur.value;
    },

    getOrLoad(key: string, loader: () => Promise<V>): Promise<V> {
      const existing = map.get(key);
      if (existing) {
        touch(key, existing);
        return existing.promise;
      }
      const p = Promise.resolve().then(loader);
      const entry: Entry<V> = { promise: p, bytes: pendingBytes };
      map.set(key, entry);
      totalBytes += entry.bytes;
      evict();

      p.then(
        (val) => {
          const cur = map.get(key);
          if (!cur || cur.promise !== p) return;
          const actual = Math.max(1, Math.floor(opts.sizeOf(val)));
          totalBytes = Math.max(0, totalBytes - cur.bytes);
          if (actual > maxBytes) {
            // Single oversized item still resolves to the caller, but is not pinned in the cache.
            map.delete(key);
            return;
          }
          cur.hasValue = true;
          cur.value = val;
          cur.bytes = actual;
          totalBytes += actual;
          touch(key, cur);
          evict();
        },
        () => {
          const cur = map.get(key);
          if (cur && cur.promise === p) removeEntry(key);
        },
      );
      return p;
    },

    delete(key: string): boolean {
      return removeEntry(key);
    },

    deletePrefix(prefix: string): number {
      let removed = 0;
      for (const key of [...map.keys()]) {
        if (key.startsWith(prefix) && removeEntry(key)) removed++;
      }
      return removed;
    },

    clear(): void {
      map.clear();
      totalBytes = 0;
    },

    stats(): { entries: number; bytes: number } {
      return { entries: map.size, bytes: totalBytes };
    },
  };
}
