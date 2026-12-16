// Pure helpers for chat rich embeds (video, audio, inline/disk HTML & SVG animations, Mermaid).
// Kept free of React, DOM, Tauri, and regex lookbehind syntax (macOS 13.0 WebKit compatibility).

export const VIDEO_EXTS = new Set(['mp4', 'webm', 'mov', 'm4v', 'ogv', 'mkv', 'avi']);
export const AUDIO_EXTS = new Set(['mp3', 'wav', 'ogg', 'oga', 'm4a', 'flac', 'aac', 'opus', 'weba']);
export const HTML_EXTS = new Set(['html', 'htm']);

export type EmbedSpec =
  | {
      readonly slotKey: string;
      readonly kind: 'mermaid';
      readonly source: string;
      readonly closed: boolean;
    }
  | {
      readonly slotKey: string;
      readonly kind: 'video' | 'audio';
      readonly sourceKind: 'file' | 'web';
      readonly src: string;
      readonly title: string;
    }
  | {
      readonly slotKey: string;
      readonly kind: 'html-code' | 'svg-code';
      readonly source: string;
      readonly closed: boolean;
      readonly autoPreview: boolean;
      readonly lang: string;
    }
  | {
      readonly slotKey: string;
      readonly kind: 'html-file';
      readonly path: string;
      readonly title: string;
    };

/** Extract lowercase extension from a host path or URL (ignoring query strings and fragments). */
export function mediaExtOf(src: string): string {
  const clean = src.trim().split(/[?#]/)[0].replace(/[\\/]+$/, '');
  const seg = clean.slice(Math.max(clean.lastIndexOf('/'), clean.lastIndexOf('\\')) + 1);
  const dot = seg.lastIndexOf('.');
  if (dot <= 0 || dot === seg.length - 1) return '';
  return seg.slice(dot + 1).toLowerCase();
}

export function classifyMediaExt(src: string): 'video' | 'audio' | 'html' | null {
  const ext = mediaExtOf(src);
  if (!ext) return null;
  if (VIDEO_EXTS.has(ext)) return 'video';
  if (AUDIO_EXTS.has(ext)) return 'audio';
  if (HTML_EXTS.has(ext)) return 'html';
  return null;
}

export function isVideoPath(path: string): boolean {
  return VIDEO_EXTS.has(mediaExtOf(path));
}

export function isAudioPath(path: string): boolean {
  return AUDIO_EXTS.has(mediaExtOf(path));
}

export function isStreamMediaPath(path: string): boolean {
  const ext = mediaExtOf(path);
  return VIDEO_EXTS.has(ext) || AUDIO_EXTS.has(ext);
}

/** Parse a fenced code block info string such as `html`, `html preview`, `html live`, `html-preview`, `svg preview`. */
export function parseFenceMeta(rawLang?: string): { lang: string; preview: boolean } {
  const trimmed = (rawLang ?? '').trim();
  if (!trimmed) return { lang: '', preview: false };
  const parts = trimmed.split(/\s+/);
  const first = parts[0].toLowerCase();
  if (first === 'html-preview' || first === 'html:preview') {
    return { lang: 'html', preview: true };
  }
  if (first === 'svg-preview' || first === 'svg:preview') {
    return { lang: 'svg', preview: true };
  }
  const rest = parts.slice(1).map((p) => p.toLowerCase());
  const preview = (first === 'html' || first === 'svg') && rest.some((p) => p === 'preview' || p === 'live');
  return { lang: first, preview };
}

/** True when a fenced code block has its matching closing fence line (same rule as Mermaid/Math fences). */
export function isClosedCodeFence(raw: string): boolean {
  const lines = raw.trimEnd().split('\n');
  const fence = /^ {0,3}(`{3,}|~{3,})/.exec(lines[0] ?? '');
  if (!fence || lines.length <= 1) return false;
  return new RegExp(`^ {0,3}${fence[1][0]}{${fence[1].length},}[ \t]*$`).test(lines[lines.length - 1] ?? '');
}

/** Standard XML namespace URLs that are never fetched by browsers and must not trigger external CDN warnings. */
function isXmlNamespaceUrl(url: string): boolean {
  const lower = url.toLowerCase();
  return (
    lower.startsWith('http://www.w3.org/') ||
    lower.startsWith('https://www.w3.org/') ||
    lower.startsWith('http://ns.adobe.com/') ||
    lower.startsWith('http://purl.org/') ||
    lower.startsWith('http://creativecommons.org/')
  );
}

/** Detect external `http(s)://` hosts referenced by an HTML/SVG source (ignoring standard XML namespaces). */
export function detectExternalHosts(source: string): string[] {
  const hosts = new Set<string>();
  // Strip HTML comments before scanning so commented-out CDN examples do not trigger banners
  const stripped = source.replace(/<!--[\s\S]*?-->/g, '');
  const re = /https?:\/\/[^\s"'`<>()\\]+/gi;
  let m: RegExpExecArray | null;
  while ((m = re.exec(stripped)) !== null) {
    const raw = m[0].replace(/[),.;]+$/, '');
    if (isXmlNamespaceUrl(raw)) continue;
    try {
      const u = new URL(raw);
      if (u.hostname) hosts.add(u.host);
    } catch {
      /* ignore malformed URL literals */
    }
  }
  return Array.from(hosts);
}

/** True when an SVG source contains `<script>`, inline `on*=` event handlers, or `javascript:` URIs
 *  and must run inside an isolated sandbox iframe rather than a sanitized `<img>`. */
export function svgHasScripts(svg: string): boolean {
  const stripped = svg.replace(/<!--[\s\S]*?-->/g, '');
  if (/<script\b/i.test(stripped)) return true;
  if (/\son[a-z]+\s*=/i.test(stripped)) return true;
  if (/\bjavascript\s*:/i.test(stripped)) return true;
  if (/<foreignobject\b/i.test(stripped)) return true;
  return false;
}

/** Extract `@path` or `@"path with spaces"` media references from a user message bubble
 *  (ignoring email addresses like `user@example.com` and deduplicating in first-seen order). */
export function extractUserMediaPaths(text: string): { path: string; kind: 'video' | 'audio' }[] {
  const out: { path: string; kind: 'video' | 'audio' }[] = [];
  const seen = new Set<string>();
  const add = (raw: string) => {
    const clean = raw.replace(/[),.;:!?]+$/, '').trim();
    if (!clean || seen.has(clean)) return;
    const kind = classifyMediaExt(clean);
    if (kind !== 'video' && kind !== 'audio') return;
    // Skip bare hostnames / URLs accidentally preceded by `@`
    if (/^https?:\/\//i.test(clean)) return;
    seen.add(clean);
    out.push({ path: clean, kind });
  };

  let i = 0;
  while (i < text.length) {
    if (text[i] === '@') {
      const prev = i > 0 ? text[i - 1] : '';
      // Avoid matching emails (`a@b.mp4` where char before `@` is alphanumeric or `.` / `_` / `-`)
      const boundary = i === 0 || /[\s([{'"`<>|,;:\u3000-\u303f\uff00-\uffef]/.test(prev);
      if (boundary) {
        if (text[i + 1] === '"') {
          const end = text.indexOf('"', i + 2);
          if (end > i + 2) {
            add(text.slice(i + 2, end));
            i = end + 1;
            continue;
          }
        } else {
          let j = i + 1;
          while (j < text.length && !/[\s"'`<>]/.test(text[j])) j++;
          if (j > i + 1) {
            add(text.slice(i + 1, j));
            i = j;
            continue;
          }
        }
      }
    }
    i++;
  }
  return out;
}

/** Lexically normalize `.` and `..` segments in a POSIX or Windows path (using `/` separators). */
export function normalizeLexicalPath(raw: string): string {
  const s = raw.replace(/\\/g, '/').trim();
  if (!s) return '';

  let prefix = '';
  let rest = s;
  const drive = /^([a-zA-Z]:)(?:\/(.*))?$/.exec(s);
  if (drive) {
    prefix = `${drive[1]}/`;
    rest = drive[2] ?? '';
  } else if (s.startsWith('//')) {
    prefix = '//';
    rest = s.slice(2);
  } else if (s.startsWith('/')) {
    prefix = '/';
    rest = s.slice(1);
  }

  const stack: string[] = [];
  for (const seg of rest.split('/')) {
    if (!seg || seg === '.') continue;
    if (seg === '..') {
      if (stack.length > 0 && stack[stack.length - 1] !== '..') {
        stack.pop();
      } else if (!prefix) {
        stack.push('..');
      }
      continue;
    }
    stack.push(seg);
  }

  if (prefix === '/') return '/' + stack.join('/');
  if (prefix === '//') return '//' + stack.join('/');
  if (prefix) return stack.length > 0 ? `${prefix}${stack.join('/')}` : prefix;
  return stack.join('/');
}

/** Resolve `abs` relative to `root` after lexical `.` / `..` normalization.
 *  Returns `null` if `abs` escapes outside `root` (e.g. `/repo/../outside.html`), or the clean
 *  relative `/` path inside `root` (e.g. `demo.html` for `/repo/sub/../demo.html`). */
export function resolveRelativeInsideRoot(root: string, abs: string): string | null {
  const r = normalizeLexicalPath(root);
  const a = normalizeLexicalPath(abs);
  if (!r || !a) return null;
  const rLower = r.toLowerCase();
  const aLower = a.toLowerCase();
  if (r === '/') {
    return a.startsWith('/') ? a.slice(1) : null;
  }
  if (r.endsWith('/')) {
    return aLower.startsWith(rLower) ? a.slice(r.length) : null;
  }
  if (aLower === rLower) return '';
  if (aLower.startsWith(rLower + '/')) return a.slice(r.length + 1);
  return null;
}

/** True when a standalone-link paragraph (`tokenRaw`) sits on an unfinished trailing line of a
 *  streaming Markdown message (no newline has arrived after it yet), so mid-sentence links like
 *  `[demo.mp4](/path) has been created` do not briefly flash as full embed cards. */
export function isUnfinishedStreamingLine(
  src: string,
  tokenRaw: string,
  searchFrom: number,
): { unfinished: boolean; nextPos: number } {
  if (src.endsWith('\n')) {
    const idx = src.indexOf(tokenRaw, searchFrom);
    return { unfinished: false, nextPos: idx >= 0 ? idx + tokenRaw.length : searchFrom };
  }
  let pos = searchFrom;
  while (pos <= src.length) {
    const idx = src.indexOf(tokenRaw, pos);
    if (idx < 0) break;
    const lineStart = src.lastIndexOf('\n', idx - 1) + 1;
    const prefix = src.slice(lineStart, idx);
    if (/^[ \t]*(?:(?:>[ \t]*)*(?:[-*+]|\d+[.)])[ \t]+|(?:>[ \t]*)*)$/.test(prefix)) {
      const after = idx + tokenRaw.length;
      const rest = src.slice(after);
      return {
        unfinished: !rest.includes('\n') && rest.trim().length === 0,
        nextPos: after,
      };
    }
    pos = idx + 1;
  }
  const trimmed = src.trimEnd();
  return {
    unfinished: trimmed.endsWith(tokenRaw.trimEnd()),
    nextPos: searchFrom,
  };
}
