import DOMPurify from 'dompurify';
import { Marked, marked, type MarkedExtension, type Tokens } from 'marked';
import { CHAT_ALLOWED_ATTR, CHAT_ALLOWED_TAGS, CHAT_URI_SAFE_DATA_ATTR, createNoRawHtmlExtension } from './chatMarkdownHtml';
import { formatLineRange, parseContextMessage } from './contextRefs';
import { isUnsafeCssStyle, normalizeCssForFilter, SVG_URL_ATTRS } from './cssFilter';
import { getT } from './i18n';
import { createMathMarkdownExtensions, isClosedMathFence, type MathItem } from './mathMarkdown';
import { fmtTokens } from './statsCore';
import type { HubEvent, SessionInfo, SessionStatus, Usage } from './types';

export { fmtTokens, isUnsafeCssStyle, normalizeCssForFilter };

const tx = getT('util');

marked.setOptions({ gfm: true, breaks: true });

const escAttr = (s: string) => s.replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

/** Classify image URLs in replies: web is a public URL, file is a path on the host (absolute, relative to cwd, file://),
 *  data is an inline image; other schemes (javascript: and the like) aren't shown */
export function classifyImageSrc(href: string): { kind: 'web' | 'file' | 'data' | 'other'; src: string } {
  const h = href.trim();
  if (/^https?:\/\//i.test(h)) return { kind: 'web', src: h };
  if (/^data:image\//i.test(h)) return { kind: 'data', src: h };
  const p = hostPath(h);
  return p ? { kind: 'file', src: p } : { kind: 'other', src: h };
}

/** A URL from a reply as a path on the host (absolute, relative to cwd, ~, file://); null for other schemes or nothing left */
function hostPath(h: string): string | null {
  // Decode before checking the scheme: marked encodes backslashes as %5C (C:%5CUsers%5Ca.png)
  let p = h;
  if (/%[0-9a-fA-F]{2}/.test(p)) {
    try {
      p = decodeURIComponent(p);
    } catch {
      /* not valid encoding, keep as is */
    }
  }
  if (/^file:/i.test(p)) {
    // file:///C:/a.png -> C:/a.png (leading slash dropped below), file:///home/a.png -> /home/a.png
    p = p.replace(/^file:(\/\/[^/]*)?/i, '');
  } else if (/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(p) && !/^[a-zA-Z]:[\\/]/.test(p) && !/^[^\\/:]*\.[^\\/:]+:\d+(:\d+)?(#.*)?$/.test(p)) {
    // A scheme (javascript:, mailto:); a bare file name with a line (sandbox.rs:4) only looks like one
    return null;
  }
  // Codex on Windows writes /D:/repo/a.rs (URL style); the host wants D:/repo/a.rs
  if (/^\/[a-zA-Z]:[\\/]/.test(p)) p = p.slice(1);
  return p || null;
}

/** Links in replies that point at a file on the host rather than a web page. Agents (Codex especially) cite files as
 *  [name](/abs/path/file.rs:12) or [name](src/file.rs#L12-L20); returns the path and the line, if any */
export function parseFileHref(href: string): { path: string; line?: number } | null {
  const h = href.trim();
  if (!h || h.startsWith('#') || h.startsWith('//')) return null;
  let p = hostPath(h);
  if (!p) return null;
  let line: number | undefined;
  // GitHub style #L12, #L12C3, #L12-L20; any other fragment (a heading) is dropped
  const hash = p.lastIndexOf('#');
  if (hash > 0) {
    const m = /^#L(\d+)/i.exec(p.slice(hash));
    if (m) line = Number(m[1]);
    p = p.slice(0, hash);
  }
  // path:12 or path:12:3 (not the C: of a Windows drive, which is followed by a separator)
  const c = /:(\d+)(?::\d+)?$/.exec(p);
  if (c) {
    line ??= Number(c[1]);
    p = p.slice(0, c.index);
  }
  if (!p) return null;
  return { path: p, line: line && line > 0 ? line : undefined };
}

/** Inline code in a reply that may be a path on the host (`src/main.py:331`, `AGENTS.md`, `src/callbacks/*`), as agents
 *  like Qoder and Claude Code cite files without links. Only the shape is checked here: no spaces or code punctuation,
 *  and a separator or a file extension. chatFiles.ts then checks the file exists before making it clickable */
export function pathCandidate(text: string): { path: string; line?: number } | null {
  let t = text.trim();
  if (t.length < 3 || t.length > 300 || /[\s()<>{}[\]"'`=,;|$!^]/.test(t)) return null;
  if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(t) || t.startsWith('//') || t.startsWith('#')) return null;
  // src/callbacks/* or ** : the folder
  t = t.replace(/[\\/]\*\*?$/, '/');
  if (/[*?]/.test(t)) return null;
  const f = parseFileHref(t);
  if (!f) return null;
  // A separator inside the path (a slash only at the end, as in `docs/`, is too vague), or a file extension
  const hasSep = /[\\/]/.test(f.path.replace(/[\\/]$/, ''));
  const hasExt = /\.[a-zA-Z][a-zA-Z0-9]{0,7}$/.test(f.path);
  if (!hasSep && !hasExt) return null;
  return f;
}

/** For chat replies only: images aren't loaded by the browser right away but rendered as placeholder spans; ChatView decides per host and source whether to show them directly or on click */
const chatOptions: MarkedExtension = {
  gfm: true,
  breaks: true,
  renderer: {
    // File links become a chip (no href, so nothing navigates); chatFiles.ts adds the icon and opens it in the file panel
    link({ href, title, tokens }: Tokens.Link) {
      const f = parseFileHref(href ?? '');
      if (!f) return false;
      const label = this.parser.parseInline(tokens) || escAttr(basename(f.path) || f.path);
      const where = f.line ? `${f.path}:${f.line}` : f.path;
      const line = f.line ? ` data-line="${f.line}"` : '';
      return `<a class="md-file" role="link" tabindex="0" data-path="${escAttr(f.path)}"${line} title="${escAttr(title || where)}"><span class="md-file-icon"></span><span class="md-file-label">${label}</span></a>`;
    },
    // Path-like inline code keeps the code look; chatFiles.ts turns it into a link once the file is known to exist
    codespan({ text }: Tokens.Codespan) {
      const f = pathCandidate(text);
      if (!f) return false;
      const line = f.line ? ` data-line="${f.line}"` : '';
      return `<code class="md-pathcand" data-path="${escAttr(f.path)}"${line}>${escAttr(text)}</code>`;
    },
    image({ href, text, title }: Tokens.Image) {
      const c = classifyImageSrc(href ?? '');
      if (c.kind === 'data') return false;
      if (c.kind === 'other') return escAttr(text || href || '');
      const t = title ? ` data-title="${escAttr(title)}"` : '';
      return `<span class="md-rimg" data-kind="${c.kind}" data-src="${escAttr(c.src)}" data-alt="${escAttr(text ?? '')}"${t}></span>`;
    },
  },
};
const chatMarked = new Marked(chatOptions, createNoRawHtmlExtension());

// Raw HTML in chat, review, and read-mode notes is disabled at the marked layer (escaped as literal text, with `<br>`
// permitted only inside GFM table cells). This dedicated DOMPurify instance enforces a strict allowlist as defense in
// depth without affecting Markdown file previews or Mermaid sanitizing: only `<a>` keeps `href`, only `<img>` keeps
// `data:image/` `src` (Markdown `![](...)` already emits `.md-rimg` placeholders), and non-checkbox inputs are dropped.
const chatPurify = typeof window !== 'undefined' ? DOMPurify(window) : null;
chatPurify?.addHook('afterSanitizeAttributes', (node) => {
  const el = node as Element;
  if (!el.getAttribute) return;
  const tag = el.tagName.toLowerCase();
  if (tag !== 'a') el.removeAttribute('href');
  const style = el.getAttribute('style') ?? '';
  if (isUnsafeCssStyle(style)) el.removeAttribute('style');
  for (const attr of SVG_URL_ATTRS) {
    const val = el.getAttribute(attr);
    if (val && isUnsafeCssStyle(val)) el.removeAttribute(attr);
  }
  const src = el.getAttribute('src');
  if (src == null) return;
  if (tag !== 'img') return el.removeAttribute('src');
  const c = classifyImageSrc(src);
  if (c.kind === 'data') return;
  // Never let a non-data src survive into a live document
  el.removeAttribute('src');
  el.setAttribute('data-yi-kind', c.kind);
  el.setAttribute('data-yi-src', c.src);
});

/** Sanitize rendered chat Markdown (see chatPurify) */
function sanitizeChat(html: string): string {
  if (!chatPurify) return html;
  const frag = chatPurify.sanitize(html, {
    ALLOWED_TAGS: [...CHAT_ALLOWED_TAGS],
    ALLOWED_ATTR: [...CHAT_ALLOWED_ATTR],
    ADD_URI_SAFE_ATTR: [...CHAT_URI_SAFE_DATA_ATTR],
    ALLOW_DATA_ATTR: false,
    ALLOW_ARIA_ATTR: false,
    RETURN_DOM_FRAGMENT: true,
  });
  // Inputs other than task-list checkboxes have no place in a reply
  for (const el of frag.querySelectorAll('input:not([type="checkbox"])')) el.remove();
  for (const img of frag.querySelectorAll('img[data-yi-kind]')) {
    const kind = img.getAttribute('data-yi-kind')!;
    const alt = img.getAttribute('alt') ?? '';
    if (kind === 'other') {
      img.replaceWith(alt);
      continue;
    }
    const span = document.createElement('span');
    span.className = 'md-rimg';
    span.dataset.kind = kind;
    span.dataset.src = img.getAttribute('data-yi-src')!;
    span.dataset.alt = alt;
    const title = img.getAttribute('title');
    if (title) span.dataset.title = title;
    img.replaceWith(span);
  }
  const box = document.createElement('div');
  box.append(frag);
  return box.innerHTML;
}

export function renderMarkdown(src: string): string {
  return sanitizeChat(chatMarked.parse(src, { async: false }) as string);
}

/** Preserve code, diagram and math token boundaries (including fences/blocks nested in lists/quotes) during streaming. */
export function renderDiagramMarkdown(src: string, opts?: { extraExtensions?: MarkedExtension[] }) {
  const diagrams: { source: string; closed: boolean }[] = [];
  const maths: MathItem[] = [];
  const marker = `yi-${Array.from(crypto.getRandomValues(new Uint32Array(4)), (n) => n.toString(16)).join('')}`;
  const parser = new Marked(
    {
      ...chatOptions,
      renderer: {
        ...chatOptions.renderer,
        code(token: Tokens.Code) {
          const lang = token.lang?.trim().split(/\s+/)[0].toLowerCase() ?? '';
          if (lang === 'mermaid') {
            const lines = token.raw.trimEnd().split('\n');
            const fence = /^ {0,3}(`{3,}|~{3,})/.exec(lines[0]);
            const closed =
              !!fence &&
              lines.length > 1 &&
              new RegExp(`^ {0,3}${fence[1][0]}{${fence[1].length},}[ \t]*$`).test(lines[lines.length - 1]);
            const index = diagrams.push({ source: token.text, closed }) - 1;
            return `<div data-diagram="${marker}" data-index="${index}"></div>`;
          }
          if (lang === 'math' && isClosedMathFence(token.raw)) {
            const tex = token.text.trim();
            if (!tex) return false;
            const index = maths.push({ tex, display: true, raw: token.raw.trimEnd() }) - 1;
            return `<div class="md-math-block" data-math="${marker}" data-index="${index}"></div>\n`;
          }
          return false;
        },
      },
    },
    createNoRawHtmlExtension(),
    createMathMarkdownExtensions(marker, maths),
    ...(opts?.extraExtensions ?? []),
  );
  return { html: sanitizeChat(parser.parse(src, { async: false }) as string), diagrams, maths, marker };
}

export function basename(p: string): string {
  const parts = p.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? p;
}

/** Abbreviate the home directory as ~ */
export function shortPath(p: string, home?: string): string {
  if (home && p.startsWith(home)) return '~' + p.slice(home.length);
  return p;
}

export function timeAgo(ms: number): string {
  if (!ms) return '';
  const d = (Date.now() - ms) / 1000;
  if (d < 60) return tx('justNow');
  if (d < 3600) return tx('minutesAgo', { n: Math.floor(d / 60) });
  if (d < 86400) return tx('hoursAgo', { n: Math.floor(d / 3600) });
  if (d < 86400 * 7) return tx('daysAgo', { n: Math.floor(d / 86400) });
  const t = new Date(ms);
  return `${t.getFullYear()}-${String(t.getMonth() + 1).padStart(2, '0')}-${String(t.getDate()).padStart(2, '0')}`;
}

export function clock(ms: number): string {
  if (!ms) return '';
  const t = new Date(ms);
  return `${String(t.getHours()).padStart(2, '0')}:${String(t.getMinutes()).padStart(2, '0')}`;
}

export function fmtUsage(u?: Usage): string {
  if (!u) return '';
  const parts: string[] = [];
  const tokens = u.inputTokens + u.outputTokens + u.cacheReadTokens + u.cacheWriteTokens;
  if (tokens) parts.push(`${fmtTokens(tokens)} tokens`);
  if (u.costUsd) parts.push(`$${u.costUsd.toFixed(u.costUsd < 1 ? 3 : 2)}`);
  if (u.credits) parts.push(`${u.credits.toFixed(2)} credits`);
  return parts.join(' · ');
}

const STATUS_LABEL_KEYS: Record<SessionStatus, 'statusStarting' | 'statusIdle' | 'statusRunning' | 'statusWaitingPermission' | 'statusExited' | 'statusError'> = {
  starting: 'statusStarting',
  idle: 'statusIdle',
  running: 'statusRunning',
  'waiting-permission': 'statusWaitingPermission',
  exited: 'statusExited',
  error: 'statusError',
};

export const STATUS_LABEL: Record<SessionStatus, string> = new Proxy(
  {
    starting: 'Starting',
    idle: 'Idle',
    running: 'Running',
    'waiting-permission': 'Waiting approval',
    exited: 'Exited',
    error: 'Error',
  },
  {
    get(target, prop: string) {
      if (prop in STATUS_LABEL_KEYS) return tx(STATUS_LABEL_KEYS[prop as SessionStatus]);
      return target[prop as SessionStatus];
    },
  },
);

export function fmtSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

export function toB64(s: string): string {
  const bytes = new TextEncoder().encode(s);
  let bin = '';
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin);
}

export function isMobile(): boolean {
  return window.matchMedia('(max-width: 760px)').matches;
}

export function lsGet<T>(k: string, d: T): T {
  try {
    const v = localStorage.getItem(k);
    return v ? (JSON.parse(v) as T) : d;
  } catch {
    return d;
  }
}

export function lsSet(k: string, v: unknown) {
  try {
    localStorage.setItem(k, JSON.stringify(v));
  } catch {
    /* ignore */
  }
}

function fullTime(ms: number): string {
  if (!ms) return '';
  const t = new Date(ms);
  const p = (n: number) => String(n).padStart(2, '0');
  return `${t.getFullYear()}-${p(t.getMonth() + 1)}-${p(t.getDate())} ${p(t.getHours())}:${p(t.getMinutes())}`;
}

/** Export a session as Markdown: user messages, reply text and tool call summaries; thinking and tool output are not exported */
export function sessionMarkdown(info: SessionInfo, events: HubEvent[], toolLabel: string): string {
  const out: string[] = [`# ${info.title || tx('untitledSession')}`, ''];
  out.push(info.model ? tx('mdToolWithModel', { tool: toolLabel, model: info.model }) : tx('mdTool', { tool: toolLabel }));
  out.push(tx('mdDir', { cwd: info.cwd }));
  out.push(tx('mdTime', { from: fullTime(info.createdAt), to: fullTime(info.updatedAt) }));
  const usage = fmtUsage(info.usage);
  if (usage) out.push(tx('mdUsage', { usage }));
  out.push('');
  let lastRole = '';
  const tools = new Set<string>();
  for (const e of events) {
    if (e.kind === 'user_message') {
      const parsed = parseContextMessage(e.text);
      out.push('---', '', `### 🧑 ${tx('user')} · ${fullTime(e.ts)}`, '');
      if (parsed.refs.length) {
        const chips = parsed.refs.map((r) => {
          if (r.kind === 'terminal') {
            const lines = Math.max(1, r.toLine - r.fromLine + 1);
            return `\`${r.path}\` (${lines}L${r.exitCode !== undefined ? `, exit ${r.exitCode}` : ''})`;
          }
          const stat = r.kind === 'diff' && (r.added || r.deleted) ? ` (${[r.added ? `+${r.added}` : '', r.deleted ? `−${r.deleted}` : ''].filter(Boolean).join(' ')})` : '';
          const note = r.kind === 'review' && r.comment ? `: ${r.comment}` : '';
          return `\`${r.path}:${formatLineRange(r.fromLine, r.toLine)}\`${stat}${note}`;
        });
        out.push(`> 📎 ${chips.join(' · ')}`, '');
      }
      if (parsed.text) out.push(parsed.text, '');
      if (e.images?.length) out.push(tx('mdImagesAttached', { count: e.images.length }), '');
      lastRole = 'user';
    } else if (e.kind === 'assistant_text') {
      if (lastRole !== 'assistant') out.push(`### 🤖 ${toolLabel}`, '');
      out.push(e.text, '');
      lastRole = 'assistant';
    } else if (e.kind === 'tool_call' && !tools.has(e.id)) {
      tools.add(e.id);
      if (lastRole !== 'assistant') out.push(`### 🤖 ${toolLabel}`, '');
      out.push(e.title ? tx('mdToolCall', { name: e.name, title: e.title.replace(/\n/g, ' ') }) : `> 🔧 ${e.name}`, '');
      lastRole = 'assistant';
    } else if (e.kind === 'error') {
      out.push(`> ⚠️ ${e.message}`, '');
    }
  }
  return out.join('\n');
}

/** Download a text file in the browser / desktop app */
export function downloadText(name: string, text: string, type = 'text/markdown') {
  const url = URL.createObjectURL(new Blob([text], { type: `${type};charset=utf-8` }));
  const a = document.createElement('a');
  a.href = url;
  a.download = name;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 5000);
}

/** Replace characters not allowed in file names */
export function safeFileName(s: string): string {
  return (s.replace(/[\\/:*?"<>|\r\n]+/g, ' ').trim() || 'session').slice(0, 60);
}

/** Matches if the characters appear in order; higher scores rank first; returns -1 on no match */
export function fuzzyScore(text: string, q: string): number {
  const t = text.toLowerCase();
  const query = q.toLowerCase().trim();
  if (!query) return 0;
  const i = t.indexOf(query);
  if (i >= 0) return 1000 - i - t.length / 100;
  let pos = 0;
  for (const c of query) {
    if (c === ' ') continue;
    pos = t.indexOf(c, pos);
    if (pos < 0) return -1;
    pos++;
  }
  return 100 - t.length / 100;
}
