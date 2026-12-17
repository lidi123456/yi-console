// Preview URL helpers for `ahfs` (Tauri) and `/fsv/` (yi-web):
// - `previewUrl`: directory root token for Browser tabs (`mode: 'browser'`)
// - `previewChatRootUrl`: separate offline-only directory token for chat HTML embeds (`mode: 'chat'`)
// - `previewFileUrl`: single-file streaming token (image / pdf / video / audio / standalone html)
// - `previewInlineUrl`: bounded in-memory sandbox token for inline HTML / scripted SVG
import { resolveRelativeInsideRoot } from './embedMarkdown';
import { getT } from './i18n';
import { isHttpPreviewBase, supportsDirectProtocolPreview } from './previewSupport';
import { hubCall, isTauri, onHubEvent } from './transport';

const tx = getT('browser');

const tokens = new Map<string, Promise<string>>();
const inlineUrlCache = new Map<string, string>();
const MAX_INLINE_URL_CACHE = 32;
let transportGen = 0;
const transportSubs = new Set<() => void>();

onHubEvent((ev) => {
  if (ev?.type === 'transport' && (ev.status === 'closed' || ev.status === 'open')) {
    tokens.clear();
    inlineUrlCache.clear();
    if (ev.status === 'open') {
      transportGen++;
      for (const fn of transportSubs) fn();
    }
  }
});

export function getPreviewTransportGen(): number {
  return transportGen;
}

export function onPreviewTransportOpen(cb: () => void): () => void {
  transportSubs.add(cb);
  return () => {
    transportSubs.delete(cb);
  };
}

let cachedPreviewBase: string | null = null;
export async function previewBaseUrl(): Promise<string> {
  if (cachedPreviewBase) return cachedPreviewBase;
  if (isTauri) {
    const { convertFileSrc } = await import('@tauri-apps/api/core');
    cachedPreviewBase = convertFileSrc('', 'ahfs').replace(/\/?$/, '/');
  } else {
    cachedPreviewBase = `${location.origin}/fsv/`;
  }
  return cachedPreviewBase;
}

export async function supportsStreamingFilePreview(): Promise<boolean> {
  return isHttpPreviewBase(await previewBaseUrl());
}

export async function supportsImagePdfStreamPreview(): Promise<boolean> {
  return supportsDirectProtocolPreview(await previewBaseUrl());
}

export function isPathInsideRoot(root: string, abs: string): boolean {
  return resolveRelativeInsideRoot(root, abs) !== null;
}

async function rootPreviewUrl(hostId: string, root: string, abs: string, mode: 'browser' | 'chat'): Promise<string> {
  const relRaw = resolveRelativeInsideRoot(root, abs);
  if (relRaw === null) {
    throw new Error(tx('onlyFilesInsideTheWorkspace'));
  }
  const k = `${mode}\n${hostId}\n${root}`;
  let t = tokens.get(k);
  if (!t) {
    const args = mode === 'chat' ? { id: hostId, root, mode: 'chat' } : { id: hostId, root };
    const p = hubCall<{ token: string }>('preview.root', args).then((r) => r.token);
    t = p;
    tokens.set(k, p);
    p.catch(() => {
      if (tokens.get(k) === p) tokens.delete(k);
    });
  }
  const token = await t;
  const rel = relRaw ? relRaw.split('/').map(encodeURIComponent).join('/') : '';
  const base = await previewBaseUrl();
  return `${base}${token}/${rel}`;
}

export async function previewUrl(hostId: string, root: string, abs: string): Promise<string> {
  return rootPreviewUrl(hostId, root, abs, 'browser');
}

export async function previewChatRootUrl(hostId: string, root: string, abs: string): Promise<string> {
  return rootPreviewUrl(hostId, root, abs, 'chat');
}

export type PreviewFileKind = 'image' | 'pdf' | 'video' | 'audio' | 'html';

export async function previewFileUrl(
  hostId: string,
  path: string,
  kind?: PreviewFileKind,
  opts?: { allowExternal?: boolean; cacheBust?: number },
): Promise<{ url: string; path: string; size?: number; modified?: number; mimeType?: string; rangeSupported?: boolean }> {
  const defaultBase = await previewBaseUrl();
  const wantHttpStream = (kind === 'video' || kind === 'audio') && !isHttpPreviewBase(defaultBase);
  const r = await hubCall<{
    token: string;
    path: string;
    size?: number;
    modified?: number;
    mimeType?: string;
    rangeSupported?: boolean;
    httpBase?: string;
  }>('preview.file', {
    id: hostId,
    path,
    kind,
    ...(opts?.allowExternal ? { allowExternal: true } : {}),
    ...(wantHttpStream ? { httpStream: true } : {}),
  });
  const base = wantHttpStream && r.httpBase ? r.httpBase.replace(/\/?$/, '/') : defaultBase;
  const fallbackName = kind === 'pdf' ? 'file.pdf' : kind === 'html' ? 'index.html' : 'file';
  const name = (r.path || path).split(/[\\/]/).pop() || fallbackName;
  const ver = opts?.cacheBust ?? r.modified;
  const q = ver != null ? `?v=${ver}` : '';
  return { ...r, url: `${base}${r.token}/${encodeURIComponent(name)}${q}` };
}

function inlineCacheKey(html: string, kind: 'html' | 'svg', allowExternal: boolean): string {
  return `${kind}:${allowExternal ? '1' : '0'}:${html}`;
}

/** Synchronous lookup of a recently issued `preview.inline` URL (cleared automatically on transport reset),
 *  avoiding a spinner flash when a streaming `LiveMarkdown` hands off to the finalized message item. */
export function getCachedPreviewInlineUrl(
  html: string,
  kind: 'html' | 'svg' = 'html',
  allowExternal = false,
): string | null {
  const key = inlineCacheKey(html, kind, allowExternal);
  const hit = inlineUrlCache.get(key);
  if (!hit) return null;
  inlineUrlCache.delete(key);
  inlineUrlCache.set(key, hit);
  return hit;
}

export async function previewInlineUrl(
  html: string,
  kind: 'html' | 'svg' = 'html',
  allowExternal = false,
  forceRefresh = false,
): Promise<string> {
  const key = inlineCacheKey(html, kind, allowExternal);
  if (!forceRefresh) {
    const cached = inlineUrlCache.get(key);
    if (cached) {
      inlineUrlCache.delete(key);
      inlineUrlCache.set(key, cached);
      return cached;
    }
  }
  const r = await hubCall<{ token: string }>('preview.inline', {
    html,
    kind,
    allowExternal,
  });
  const base = await previewBaseUrl();
  const url = `${base}${r.token}/index.html`;
  inlineUrlCache.set(key, url);
  while (inlineUrlCache.size > MAX_INLINE_URL_CACHE) {
    const oldest = inlineUrlCache.keys().next().value;
    if (oldest === undefined) break;
    inlineUrlCache.delete(oldest);
  }
  return url;
}
