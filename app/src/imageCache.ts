/**
 * Shared bounded LRU image caches for chat attachments/screenshots and Markdown host images.
 * Kept in a leaf module so `store.ts` can evict entries on session/host removal without circular imports.
 */
import { createPromiseByteLru } from './lruByteCache';

/** Approximate UTF-16 heap cost of a base64 data URL string. */
const dataUrlBytes = (url: string) => url.length * 2;

/** Chat attachments and Computer Use / AI Browser tool screenshots (`hostId/sessionId/imageId`). */
export const sessionImageCache = createPromiseByteLru<string>({
  maxEntries: 60,
  maxBytes: 48 * 1024 * 1024,
  sizeOf: dataUrlBytes,
});

/** Markdown host file images loaded via `fs.read` (`hostId\npath`). */
export const markdownImageCache = createPromiseByteLru<string>({
  maxEntries: 40,
  maxBytes: 48 * 1024 * 1024,
  sizeOf: dataUrlBytes,
});

export function clearSessionImageCache(hostId: string, sessionId: string): void {
  sessionImageCache.deletePrefix(`${hostId}/${sessionId}/`);
}

export function clearHostImageCaches(hostId: string): void {
  sessionImageCache.deletePrefix(`${hostId}/`);
  markdownImageCache.deletePrefix(`${hostId}\n`);
}
