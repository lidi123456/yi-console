// Pure helpers for local preview capability detection and SVG/image dimension fallbacks.
// Keep this module free of React, DOM, Tauri, and regex lookbehind syntax (macOS 13.0 WebKit).

const SVG_PREFIX_CHARS = 32768;

/** True when the preview base URL uses HTTP(S) (Windows/Android `http://ahfs.localhost/` or yi-web `/fsv/`),
 *  false for custom-scheme bases like `ahfs://localhost/` on macOS/Linux Tauri. */
export function isHttpPreviewBase(baseUrl: string): boolean {
  return /^https?:\/\//i.test(baseUrl.trim());
}

/** True when the preview base URL supports direct streaming for images and PDFs
 *  (both HTTP(S) bases and Tauri's `ahfs://` custom scheme on macOS/Linux). */
export function supportsDirectProtocolPreview(baseUrl: string): boolean {
  const trimmed = baseUrl.trim();
  return isHttpPreviewBase(trimmed) || /^ahfs:\/\//i.test(trimmed);
}

/** True when an image `src` is a network or custom-protocol URL rather than an inline `data:` or `blob:` URL. */
export function isStreamingImageSrc(src: string): boolean {
  const s = src.trim().toLowerCase();
  return !!s && !s.startsWith('data:') && !s.startsWith('blob:');
}

function decodeBase64Utf8(b64: string): string {
  const clean = b64.replace(/\s+/g, '');
  if (typeof atob === 'function') {
    const bin = atob(clean);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    if (typeof TextDecoder === 'function') {
      return new TextDecoder().decode(bytes);
    }
    return bin;
  }
  const Buf = (globalThis as { Buffer?: { from(s: string, enc: string): { toString(enc: string): string } } }).Buffer;
  if (Buf) return Buf.from(clean, 'base64').toString('utf8');
  throw new Error('base64 decoder unavailable');
}

function decodeUriPayload(payload: string): string {
  try {
    return decodeURIComponent(payload);
  } catch {
    return payload;
  }
}

function extractSvgOpenTag(svgText: string): string | null {
  // Strip complete comments and any unclosed comment at the tail of a truncated prefix.
  const stripped = svgText.replace(/<!--[\s\S]*?-->/g, '').replace(/<!--[\s\S]*$/, '');
  return /<svg\b[^>]*>/i.exec(stripped)?.[0] ?? null;
}

function findSvgOpenTag(payload: string, isBase64: boolean): string | null {
  if (isBase64) {
    if (payload.length > SVG_PREFIX_CHARS) {
      const prefixClean = payload.slice(0, SVG_PREFIX_CHARS + 4096).replace(/\s+/g, '');
      const alignedLen = Math.min(prefixClean.length, SVG_PREFIX_CHARS) & ~3;
      if (alignedLen > 0) {
        const prefixTag = extractSvgOpenTag(decodeBase64Utf8(prefixClean.slice(0, alignedLen)));
        if (prefixTag) return prefixTag;
      }
    }
    return extractSvgOpenTag(decodeBase64Utf8(payload));
  }
  if (payload.length > SVG_PREFIX_CHARS) {
    const prefix = payload.slice(0, SVG_PREFIX_CHARS).replace(/%[0-9a-fA-F]?$/, '');
    const prefixTag = extractSvgOpenTag(decodeUriPayload(prefix));
    if (prefixTag) return prefixTag;
  }
  return extractSvgOpenTag(decodeUriPayload(payload));
}

function matchSvgPxAttr(tag: string, attr: 'width' | 'height'): number | null {
  const re = new RegExp(`(?:^|\\s)${attr}\\s*=\\s*(?:"\\s*([0-9]+(?:\\.[0-9]+)?)\\s*(?:px)?\\s*"|'\\s*([0-9]+(?:\\.[0-9]+)?)\\s*(?:px)?\\s*')`, 'i');
  const m = re.exec(tag);
  if (!m) return null;
  const n = Number(m[1] ?? m[2]);
  return Number.isFinite(n) && n > 0 ? n : null;
}

/** Parse intrinsic dimensions from a `data:image/svg+xml` URL using explicit pixel `width`/`height` or `viewBox`. */
export function parseSvgDataUrlDimensions(src: string): { w: number; h: number } | null {
  try {
    const comma = src.indexOf(',');
    if (comma < 0) return null;
    const header = src.slice(0, comma).trim().toLowerCase();
    const params = header.split(';').map((part) => part.trim());
    if (params[0] !== 'data:image/svg+xml') return null;

    const payload = src.slice(comma + 1);
    const isBase64 = params.includes('base64');
    const tag = findSvgOpenTag(payload, isBase64);
    if (!tag) return null;

    const w = matchSvgPxAttr(tag, 'width');
    const h = matchSvgPxAttr(tag, 'height');
    if (w !== null && h !== null) {
      return { w: Math.max(1, Math.round(w)), h: Math.max(1, Math.round(h)) };
    }

    const vbMatch = /(?:^|\s)viewBox\s*=\s*(?:"\s*([^"]+?)\s*"|'\s*([^']+?)\s*')/i.exec(tag);
    if (!vbMatch) return null;
    const parts = (vbMatch[1] ?? vbMatch[2]).trim().split(/[\s,]+/);
    if (parts.length !== 4) return null;
    const nums = parts.map(Number);
    if (!nums.every(Number.isFinite)) return null;
    const vbW = nums[2];
    const vbH = nums[3];
    if (vbW <= 0 || vbH <= 0) return null;

    if (vbW >= 1 && vbH >= 1) {
      return { w: Math.round(vbW), h: Math.round(vbH) };
    }
    const scale = Math.ceil(1 / Math.min(vbW, vbH));
    return { w: Math.max(1, Math.round(vbW * scale)), h: Math.max(1, Math.round(vbH * scale)) };
  } catch {
    return null;
  }
}

/** Resolve usable image dimensions, falling back to SVG metadata or a default square size when WebKit reports 0x0. */
export function resolveImageDimensions(
  naturalWidth: number,
  naturalHeight: number,
  src: string,
  fallback = 300,
): { w: number; h: number } {
  if (naturalWidth > 0 && naturalHeight > 0) {
    return { w: naturalWidth, h: naturalHeight };
  }
  return parseSvgDataUrlDimensions(src) ?? { w: fallback, h: fallback };
}
