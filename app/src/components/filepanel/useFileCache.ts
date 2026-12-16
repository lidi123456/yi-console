import { useCallback, useRef } from 'react';
import { isCacheableDiskFile, stripDiffTabPrefix, type OpenDiskFile, type OpenFile } from '../../fileTabPredicates';
import { FILE_CACHE_MAX_BYTES, FILE_CACHE_MAX_ENTRIES, norm } from './utils';

const cacheKey = (p: string) => stripDiffTabPrefix(p);

/** Bounded in-memory LRU cache of clean disk files and monotonic `rev` counter for `FilePanel`. */
export function useFileCache() {
  const fileCacheRef = useRef<Map<string, { file: OpenDiskFile; bytes: number }>>(new Map());
  const fileCacheBytesRef = useRef(0);
  const nextFileRevRef = useRef(0);

  const nextFileRev = useCallback(() => {
    nextFileRevRef.current = Math.max(Date.now(), nextFileRevRef.current + 1);
    return nextFileRevRef.current;
  }, []);

  const deleteCacheKey = useCallback((k: string) => {
    const old = fileCacheRef.current.get(k);
    if (!old) return;
    fileCacheBytesRef.current = Math.max(0, fileCacheBytesRef.current - old.bytes);
    fileCacheRef.current.delete(k);
  }, []);

  const dropCachedFile = useCallback(
    (p: string) => {
      const exact = cacheKey(p);
      deleteCacheKey(exact);
      const targetNorm = norm(exact);
      for (const k of [...fileCacheRef.current.keys()]) {
        if (norm(k) === targetNorm) deleteCacheKey(k);
      }
    },
    [deleteCacheKey],
  );

  const clearFileCache = useCallback(() => {
    fileCacheRef.current.clear();
    fileCacheBytesRef.current = 0;
  }, []);

  const putCachedFile = useCallback(
    (f: OpenFile) => {
      if (!isCacheableDiskFile(f)) return;
      let bytes = 0;
      let stored: OpenDiskFile;
      switch (f.kind) {
        case 'text':
          bytes = f.content.length * 2;
          stored = { ...f, path: cacheKey(f.path), draft: f.content };
          break;
        case 'image':
          bytes = f.image.length;
          stored = { ...f, path: cacheKey(f.path) };
          break;
        case 'pdf':
          if (f.pdf && f.pdf.length > 2 * 1024 * 1024) return;
          bytes = (f.pdf?.length ?? 0) * 2 + (f.pdfSrc?.length ?? 0);
          stored = { ...f, path: cacheKey(f.path) };
          break;
        case 'video':
        case 'audio':
          bytes = f.mediaSrc.length;
          stored = { ...f, path: cacheKey(f.path) };
          break;
        case 'binary':
          bytes = 0;
          stored = { ...f, path: cacheKey(f.path) };
          break;
      }
      if (bytes > 2 * 1024 * 1024) return;
      const k = stored.path;
      deleteCacheKey(k);
      const cache = fileCacheRef.current;
      while (cache.size >= FILE_CACHE_MAX_ENTRIES || fileCacheBytesRef.current + bytes > FILE_CACHE_MAX_BYTES) {
        const oldest = cache.keys().next().value;
        if (oldest === undefined) break;
        deleteCacheKey(oldest);
      }
      cache.set(k, { file: stored, bytes });
      fileCacheBytesRef.current += bytes;
    },
    [deleteCacheKey],
  );

  const getCachedFile = useCallback(
    (p: string): OpenDiskFile | null => {
      const k = cacheKey(p);
      const entry = fileCacheRef.current.get(k);
      if (!entry || cacheKey(entry.file.path) !== k) return null;
      fileCacheRef.current.delete(k);
      fileCacheRef.current.set(k, entry);
      const rev = nextFileRev();
      if (entry.file.kind === 'text') {
        return { ...entry.file, draft: entry.file.content, rev };
      }
      return { ...entry.file, rev };
    },
    [nextFileRev],
  );

  const hasCachedFile = useCallback((p: string): boolean => {
    const k = cacheKey(p);
    const entry = fileCacheRef.current.get(k);
    return !!entry && cacheKey(entry.file.path) === k;
  }, []);

  return {
    nextFileRev,
    dropCachedFile,
    clearFileCache,
    putCachedFile,
    getCachedFile,
    hasCachedFile,
  };
}
