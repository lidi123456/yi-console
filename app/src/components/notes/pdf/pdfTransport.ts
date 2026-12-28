// Parent-side offline PDF.js asset loader, zero-Base64 HTTP 206 / remote-chunk Range transport,
// lazy CMap/StandardFont byte provider, and deduplicated PDF full-text index submission.

import {
  effectiveNotesSrc,
  notesCall,
  type AssetChunkResult,
  type AssetStreamInfo,
} from '../../../notes';
import { previewBaseUrl } from '../../../previewUrls';

export interface PdfRuntimeAssets {
  pdfJsCode: string;
  workerCode: string;
}

export interface PdfRangeSource {
  info: AssetStreamInfo;
  readRange: (begin: number, end: number) => Promise<Uint8Array>;
}

const SAFE_ASSET_NAME_RE = /^[A-Za-z0-9._-]+$/;
const REMOTE_CHUNK_MAX = 512 * 1024;
const CMAP_CACHE_MAX = 64;
const FONT_CACHE_MAX = 48;

let runtimePromise: Promise<PdfRuntimeAssets> | null = null;
const cmapCache = new Map<string, Uint8Array>();
const fontCache = new Map<string, Uint8Array>();
const indexedPdfEtags = new Set<string>();

function isHtmlFallbackResponse(resp: Response): boolean {
  const ct = (resp.headers.get('content-type') ?? '').toLowerCase();
  return ct.includes('text/html');
}

/** Fetch and cache the offline PDF.js ESM runtime + worker scripts from main-window `'self'`. */
export function loadPdfRuntimeAssets(): Promise<PdfRuntimeAssets> {
  if (runtimePromise) return runtimePromise;
  runtimePromise = (async () => {
    const [libResp, workerResp] = await Promise.all([
      fetch('./pdfjs-assets/pdf.mjs'),
      fetch('./pdfjs-assets/pdf.worker.mjs'),
    ]);
    if (!libResp.ok || isHtmlFallbackResponse(libResp)) {
      throw new Error(`Failed to load offline pdf.mjs (${libResp.status})`);
    }
    if (!workerResp.ok || isHtmlFallbackResponse(workerResp)) {
      throw new Error(`Failed to load offline pdf.worker.mjs (${workerResp.status})`);
    }
    const [pdfJsCode, workerCode] = await Promise.all([libResp.text(), workerResp.text()]);
    return { pdfJsCode, workerCode };
  })().catch((err) => {
    runtimePromise = null;
    throw err;
  });
  return runtimePromise;
}

function setBounded(map: Map<string, Uint8Array>, key: string, val: Uint8Array, cap: number) {
  if (map.has(key)) map.delete(key);
  map.set(key, val);
  if (map.size > cap) {
    const oldest = map.keys().next().value;
    if (oldest !== undefined) map.delete(oldest);
  }
}

/** Fetch an offline CJK/Unicode CMap binary (`.bcmap`) as a fresh transferable `ArrayBuffer`. */
export async function fetchPdfCMapBuffer(name: string): Promise<ArrayBuffer | null> {
  const clean = name.trim();
  if (!clean || clean.includes('..') || !SAFE_ASSET_NAME_RE.test(clean)) return null;
  const cached = cmapCache.get(clean);
  if (cached) return cached.slice().buffer;
  const file = clean.endsWith('.bcmap') ? clean : `${clean}.bcmap`;
  const resp = await fetch(`./pdfjs-assets/cmaps/${encodeURIComponent(file)}`);
  if (!resp.ok || isHtmlFallbackResponse(resp)) return null;
  const bytes = new Uint8Array(await resp.arrayBuffer());
  setBounded(cmapCache, clean, bytes, CMAP_CACHE_MAX);
  return bytes.slice().buffer;
}

/** Fetch an offline PDF.js standard font file as a fresh transferable `ArrayBuffer`. */
export async function fetchPdfStandardFontBuffer(filename: string): Promise<ArrayBuffer | null> {
  const clean = filename.trim();
  if (!clean || clean.includes('..') || !SAFE_ASSET_NAME_RE.test(clean)) return null;
  const cached = fontCache.get(clean);
  if (cached) return cached.slice().buffer;
  const resp = await fetch(`./pdfjs-assets/standard_fonts/${encodeURIComponent(clean)}`);
  if (!resp.ok || isHtmlFallbackResponse(resp)) return null;
  const bytes = new Uint8Array(await resp.arrayBuffer());
  setBounded(fontCache, clean, bytes, FONT_CACHE_MAX);
  return bytes.slice().buffer;
}

function decodeBase64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

/** Create a zero-Base64 streaming range reader backed by `preview.file` HTTP 206 locally
 *  and `notes.assetChunk` (`<= 512 KiB` per call) over remote relay or custom-scheme fallback. */
export async function createPdfRangeSource(
  vaultId: string,
  relPath: string,
  notePath?: string,
  notesSrc?: string,
): Promise<PdfRangeSource> {
  const effSrc = effectiveNotesSrc(notesSrc) ?? '';
  let localBase = !effSrc ? await previewBaseUrl() : '';

  const requestStreamInfo = async (): Promise<AssetStreamInfo> => {
    const info = await notesCall<AssetStreamInfo>(
      'notes.assetStream',
      { vaultId, relPath, notePath, httpStream: false },
      notesSrc,
    );
    if (!info || info.kind !== 'pdf' || !info.sizeBytes) {
      throw new Error('Target asset is not a readable PDF');
    }
    return info;
  };

  let info = await requestStreamInfo();
  const buildLocalUrl = (cur: AssetStreamInfo) =>
    !effSrc && cur.previewToken && localBase
      ? `${localBase}${cur.previewToken}/${encodeURIComponent(cur.previewName)}?v=${encodeURIComponent(cur.etag)}`
      : null;

  let localUrl = buildLocalUrl(info);

  const readRemoteRange = async (begin: number, end: number): Promise<Uint8Array> => {
    const wanted = Math.max(0, end - begin);
    const out = new Uint8Array(wanted);
    let filled = 0;
    while (filled < wanted) {
      const reqLen = Math.min(wanted - filled, REMOTE_CHUNK_MAX);
      const chunk = await notesCall<AssetChunkResult>(
        'notes.assetChunk',
        { vaultId, relPath: info.relPath, notePath, offset: begin + filled, length: reqLen },
        notesSrc,
      );
      if (chunk.dataBase64) {
        const bytes = decodeBase64ToBytes(chunk.dataBase64);
        const take = Math.min(bytes.length, wanted - filled);
        out.set(bytes.subarray(0, take), filled);
        filled += take;
      }
      if (chunk.eof || chunk.length === 0) break;
    }
    return filled === wanted ? out : out.subarray(0, filled);
  };

  const readLocalRange = async (begin: number, end: number, allowRefresh: boolean): Promise<Uint8Array> => {
    if (!localUrl) return readRemoteRange(begin, end);
    const wanted = Math.max(0, end - begin);
    const out = new Uint8Array(wanted);
    let filled = 0;
    while (filled < wanted) {
      const curStart = begin + filled;
      const curEndInclusive = end - 1;
      let resp: Response;
      try {
        resp = await fetch(localUrl, {
          headers: { Range: `bytes=${curStart}-${curEndInclusive}` },
        });
      } catch {
        // Custom-scheme WebKit / CORS fallback: seamlessly switch to chunked IPC reads
        localUrl = null;
        return readRemoteRange(begin, end);
      }
      if ((resp.status === 404 || resp.status === 410) && allowRefresh) {
        // Preview LRU token expired after idle period — mint a fresh token once and retry
        localBase = await previewBaseUrl();
        info = await requestStreamInfo();
        localUrl = buildLocalUrl(info);
        return readLocalRange(begin, end, false);
      }
      if (resp.status === 206) {
        const chunk = new Uint8Array(await resp.arrayBuffer());
        if (chunk.length === 0) break;
        const take = Math.min(chunk.length, wanted - filled);
        out.set(chunk.subarray(0, take), filled);
        filled += take;
      } else if (resp.status === 200) {
        const full = new Uint8Array(await resp.arrayBuffer());
        const slice = full.subarray(curStart, Math.min(full.length, end));
        out.set(slice, filled);
        filled += slice.length;
        break;
      } else {
        localUrl = null;
        return readRemoteRange(begin, end);
      }
    }
    return filled === wanted ? out : out.subarray(0, filled);
  };

  const readRange = async (begin: number, end: number): Promise<Uint8Array> => {
    const safeBegin = Math.max(0, Math.min(info.sizeBytes, Math.floor(begin)));
    const safeEnd = Math.max(safeBegin, Math.min(info.sizeBytes, Math.floor(end)));
    if (safeEnd <= safeBegin) return new Uint8Array(0);
    if (localUrl) {
      return readLocalRange(safeBegin, safeEnd, true);
    }
    return readRemoteRange(safeBegin, safeEnd);
  };

  return { info, readRange };
}

/** Deduplicated submission of per-page PDF text into `notes-search.db` via `notes.pdf.indexText`. */
export async function submitPdfExtractedPages(
  vaultId: string,
  relPath: string,
  etag: string,
  pages: Array<{ page: number; text: string }>,
  notesSrc?: string,
): Promise<boolean> {
  const effSrc = effectiveNotesSrc(notesSrc) ?? '';
  const key = `${effSrc}::${vaultId}::${relPath}::${etag}`;
  if (indexedPdfEtags.has(key)) return false;
  const nonEmpty = pages.filter((p) => p.page > 0 && p.text.trim().length > 0);
  if (nonEmpty.length === 0) {
    indexedPdfEtags.add(key);
    return false;
  }
  try {
    const res = await notesCall<{ ok?: boolean; indexedPages?: number; cached?: boolean }>(
      'notes.pdf.indexText',
      { vaultId, relPath, etag, pages: nonEmpty },
      notesSrc,
    );
    if (indexedPdfEtags.size > 256) {
      const first = indexedPdfEtags.values().next().value;
      if (first) indexedPdfEtags.delete(first);
    }
    indexedPdfEtags.add(key);
    return res?.cached !== true && (res?.indexedPages ?? 0) > 0;
  } catch {
    return false;
  }
}

export function isPdfEtagLocallyIndexed(vaultId: string, relPath: string, etag: string, notesSrc?: string): boolean {
  const effSrc = effectiveNotesSrc(notesSrc) ?? '';
  return indexedPdfEtags.has(`${effSrc}::${vaultId}::${relPath}::${etag}`);
}
