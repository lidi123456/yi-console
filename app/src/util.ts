import DOMPurify from 'dompurify';
import { Marked, marked, type MarkedExtension, type Tokens } from 'marked';
import {
  CHAT_ALLOWED_ATTR,
  CHAT_ALLOWED_TAGS,
  CHAT_URI_SAFE_DATA_ATTR,
  createNoRawHtmlExtension,
  createNoteBareLinkExtension,
  extractCodespanRawText,
  noteDefaultLabel,
  renderNoteLinkHtml,
} from './chatMarkdownHtml';
import { parseNoteHref } from './chatNoteParse';
import { formatLineRange, parseContextMessage } from './contextRefs';
import { isUnsafeCssStyle, normalizeCssForFilter, SVG_URL_ATTRS } from './cssFilter';
import {
  classifyMediaExt,
  isClosedCodeFence,
  isUnfinishedStreamingLine,
  parseFenceMeta,
  type EmbedSpec,
} from './embedMarkdown';
import { fuzzyScore } from './fuzzy';
import { getT } from './i18n';
import { createMathMarkdownExtensions, isClosedMathFence, type MathItem } from './mathMarkdown';
import { fmtTokens } from './statsCore';
import { formatSideHeaderUsage } from './components/globalStatusBarHelpers';
import type { HubEvent, SessionInfo, SessionStatus, Usage } from './types';

export { fmtTokens, fuzzyScore, isUnsafeCssStyle, normalizeCssForFilter };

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
    // Note links (`yi-note://...`) become href-less chips before file links; invalid `yi-note:` links render as plain text
    // so marked never emits `<a href="yi-note://...">`.
    // File links become a chip (no href, so nothing navigates); chatFiles.ts adds the icon and opens it in the file panel.
    link({ href, title, tokens }: Tokens.Link) {
      const rawHref = (href ?? '').trim();
      if (/^yi-note:/i.test(rawHref)) {
        const note = parseNoteHref(rawHref);
        if (!note) return this.parser.parseInline(tokens) || escAttr(rawHref);
        const label = this.parser.parseInline(tokens) || escAttr(noteDefaultLabel(note));
        return renderNoteLinkHtml(note, label, title);
      }
      const f = parseFileHref(rawHref);
      if (!f) return false;
      const label = this.parser.parseInline(tokens) || escAttr(basename(f.path) || f.path);
      const where = f.line ? `${f.path}:${f.line}` : f.path;
      const line = f.line ? ` data-line="${f.line}"` : '';
      return `<a class="md-file" role="link" tabindex="0" data-path="${escAttr(f.path)}"${line} title="${escAttr(title || where)}"><span class="md-file-icon"></span><span class="md-file-label">${label}</span></a>`;
    },
    // Backtick-wrapped `yi-note://...` becomes a clickable note chip (outside links); other path-like code keeps the code look
    codespan(token: Tokens.Codespan) {
      if (!(token as Tokens.Codespan & { inLink?: boolean }).inLink) {
        const note = parseNoteHref(extractCodespanRawText(token));
        if (note) return renderNoteLinkHtml(note, escAttr(noteDefaultLabel(note)));
      }
      const { text } = token;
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
const chatMarked = new Marked(chatOptions, createNoRawHtmlExtension(), createNoteBareLinkExtension());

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

/** Sanitize rendered chat Markdown into a DocumentFragment (see chatPurify) */
function sanitizeChatFragment(html: string): DocumentFragment | null {
  if (!chatPurify || typeof document === 'undefined') return null;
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
  return frag;
}

/** Sanitize rendered chat Markdown (see chatPurify) */
function sanitizeChat(html: string): string {
  const frag = sanitizeChatFragment(html);
  if (!frag) return html;
  const box = document.createElement('div');
  box.append(frag);
  return box.innerHTML;
}

export function renderMarkdown(src: string): string {
  return sanitizeChat(chatMarked.parse(src, { async: false }) as string);
}

export interface DiagramMarkdownResult {
  readonly html: string;
  readonly diagrams: readonly { readonly source: string; readonly closed: boolean }[];
  readonly embeds: readonly EmbedSpec[];
  readonly maths: readonly MathItem[];
  readonly marker: string;
  cloneContent(): DocumentFragment;
}

interface DiagramRenderCtx {
  marker: string;
  src: string;
  scanPos: number;
  streaming: boolean;
  diagrams: { source: string; closed: boolean }[];
  embeds: EmbedSpec[];
  embedsEnabled: boolean;
  slotCounts: Record<string, number>;
  maths: MathItem[];
}

function advanceScanPos(ctx: DiagramRenderCtx, raw: string) {
  if (!raw) return;
  const idx = ctx.src.indexOf(raw, ctx.scanPos);
  if (idx >= 0) ctx.scanPos = idx + raw.length;
}

function nextSlotKey(ctx: DiagramRenderCtx, kind: EmbedSpec['kind']): string {
  const idx = ctx.slotCounts[kind] ?? 0;
  ctx.slotCounts[kind] = idx + 1;
  return `${kind}:${idx}`;
}

function makeDiagramCodeRenderer(getCtx: () => DiagramRenderCtx) {
  return function code(token: Tokens.Code) {
    const ctx = getCtx();
    advanceScanPos(ctx, token.raw);
    const meta = parseFenceMeta(token.lang);
    const lang = meta.lang;
    if (lang === 'mermaid') {
      const closed = isClosedCodeFence(token.raw);
      const index = ctx.diagrams.push({ source: token.text, closed }) - 1;
      if (ctx.embedsEnabled) {
        const slotKey = nextSlotKey(ctx, 'mermaid');
        ctx.embeds.push({ slotKey, kind: 'mermaid', source: token.text, closed });
        return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>`;
      }
      return `<div data-diagram="${ctx.marker}" data-index="${index}"></div>`;
    }
    if (lang === 'math' && isClosedMathFence(token.raw)) {
      const tex = token.text.trim();
      if (!tex) return false;
      const index = ctx.maths.push({ tex, display: true, raw: token.raw.trimEnd() }) - 1;
      return `<div class="md-math-block" data-math="${ctx.marker}" data-index="${index}"></div>\n`;
    }
    if (ctx.embedsEnabled && (lang === 'html' || lang === 'svg')) {
      const closed = isClosedCodeFence(token.raw);
      const kind = lang === 'html' ? 'html-code' : 'svg-code';
      const slotKey = nextSlotKey(ctx, kind);
      ctx.embeds.push({
        slotKey,
        kind,
        source: token.text,
        closed,
        autoPreview: meta.preview,
        lang,
      });
      return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>`;
    }
    return false;
  };
}

function makeDiagramImageRenderer(getCtx: () => DiagramRenderCtx) {
  return function image({ href, text, title }: Tokens.Image) {
    const c = classifyImageSrc(href ?? '');
    if (c.kind === 'data') return false;
    if (c.kind === 'other') return escAttr(text || href || '');
    const ctx = getCtx();
    if (ctx.embedsEnabled) {
      const mediaKind = classifyMediaExt(c.src);
      // Only video and audio use Markdown image syntax `![desc](...)`; disk `.html` uses standalone link syntax.
      if (mediaKind === 'video' || mediaKind === 'audio') {
        const slotKey = nextSlotKey(ctx, mediaKind);
        ctx.embeds.push({
          slotKey,
          kind: mediaKind,
          sourceKind: c.kind === 'web' ? 'web' : 'file',
          src: c.src,
          title: text || title || basename(c.src) || c.src,
        });
        return `<span class="md-embed-slot md-embed-inline" data-embed="${ctx.marker}" data-slot="${slotKey}"></span>`;
      }
    }
    const t = title ? ` data-title="${escAttr(title)}"` : '';
    return `<span class="md-rimg" data-kind="${c.kind}" data-src="${escAttr(c.src)}" data-alt="${escAttr(text ?? '')}"${t}></span>`;
  };
}

function makeDiagramParagraphRenderer(getCtx: () => DiagramRenderCtx) {
  return function paragraph(this: { parser: { parseInline(tokens: Tokens.Generic[]): string } }, token: Tokens.Paragraph) {
    const ctx = getCtx();
    if (!ctx.embedsEnabled || !token.tokens?.length) return false;
    // Recognize a standalone link paragraph: `[label](path_or_url)` with only optional whitespace around it
    let linkTok: Tokens.Link | null = null;
    for (const child of token.tokens) {
      if (child.type === 'text' && !child.raw.trim()) continue;
      if (child.type === 'link' && !linkTok) {
        linkTok = child as Tokens.Link;
        continue;
      }
      advanceScanPos(ctx, token.raw);
      return false;
    }
    if (!linkTok || !linkTok.href) {
      advanceScanPos(ctx, token.raw);
      return false;
    }
    // While streaming, do not upgrade an unfinished trailing line (`[demo.mp4](/path)` with no newline yet)
    // so mid-sentence links like `[demo.mp4](/path) has been generated` never flash as embed cards.
    if (ctx.streaming) {
      const check = isUnfinishedStreamingLine(ctx.src, token.raw, ctx.scanPos);
      ctx.scanPos = check.nextPos;
      if (check.unfinished) return false;
    } else {
      advanceScanPos(ctx, token.raw);
    }
    const rawHref = linkTok.href.trim();
    const labelText = (linkTok.text || '').trim();

    // Public direct video/audio URL on its own line
    if (/^https?:\/\//i.test(rawHref)) {
      const mediaKind = classifyMediaExt(rawHref);
      if (mediaKind === 'video' || mediaKind === 'audio') {
        const slotKey = nextSlotKey(ctx, mediaKind);
        ctx.embeds.push({
          slotKey,
          kind: mediaKind,
          sourceKind: 'web',
          src: rawHref,
          title: labelText || linkTok.title || basename(rawHref.split(/[?#]/)[0]) || rawHref,
        });
        return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>\n`;
      }
      return false;
    }

    // Host file link on its own line (video, audio, or disk `.html` preview card)
    const f = parseFileHref(rawHref);
    if (!f || f.line) return false;
    const mediaKind = classifyMediaExt(f.path);
    if (mediaKind === 'video' || mediaKind === 'audio') {
      const slotKey = nextSlotKey(ctx, mediaKind);
      ctx.embeds.push({
        slotKey,
        kind: mediaKind,
        sourceKind: 'file',
        src: f.path,
        title: labelText || linkTok.title || basename(f.path) || f.path,
      });
      return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>\n`;
    }
    if (mediaKind === 'html') {
      const slotKey = nextSlotKey(ctx, 'html-file');
      ctx.embeds.push({
        slotKey,
        kind: 'html-file',
        path: f.path,
        title: labelText || linkTok.title || basename(f.path) || f.path,
      });
      return `<div class="md-embed-slot" data-embed="${ctx.marker}" data-slot="${slotKey}"></div>\n`;
    }
    return false;
  };
}

let activeDiagramCtx: DiagramRenderCtx | null = null;
const diagramMarked = new Marked(
  {
    ...chatOptions,
    renderer: {
      ...chatOptions.renderer,
      code: makeDiagramCodeRenderer(() => {
        if (!activeDiagramCtx) throw new Error('diagramMarked invoked without active render context');
        return activeDiagramCtx;
      }),
      image: makeDiagramImageRenderer(() => {
        if (!activeDiagramCtx) throw new Error('diagramMarked image invoked without active render context');
        return activeDiagramCtx;
      }),
      paragraph: makeDiagramParagraphRenderer(() => {
        if (!activeDiagramCtx) throw new Error('diagramMarked paragraph invoked without active render context');
        return activeDiagramCtx;
      }),
    },
  },
  createNoRawHtmlExtension(),
  createNoteBareLinkExtension(),
  createMathMarkdownExtensions(() => {
    if (!activeDiagramCtx) throw new Error('diagramMarked math extension invoked without active render context');
    return activeDiagramCtx;
  }),
);

const DIAGRAM_CACHE_MAX = 256;
const DIAGRAM_CACHE_MAX_SRC = 64 * 1024;
const diagramMarkdownCache = new Map<string, DiagramMarkdownResult>();

function makeDiagramResult(
  rawHtml: string,
  diagrams: { source: string; closed: boolean }[],
  embeds: EmbedSpec[],
  maths: MathItem[],
  marker: string,
): DiagramMarkdownResult {
  const frag = sanitizeChatFragment(rawHtml);
  let tpl: HTMLTemplateElement | null = null;
  let cachedHtml: string | null = null;
  if (frag) {
    tpl = document.createElement('template');
    tpl.content.append(frag);
  } else {
    cachedHtml = rawHtml;
  }
  const frozenDiagrams = Object.freeze(diagrams.map((d) => Object.freeze({ ...d })));
  const frozenEmbeds = Object.freeze(embeds.map((e) => Object.freeze({ ...e })));
  const frozenMaths = Object.freeze(maths.map((m) => Object.freeze({ ...m })));
  const result: DiagramMarkdownResult = {
    get html() {
      if (cachedHtml === null) cachedHtml = tpl ? tpl.innerHTML : rawHtml;
      return cachedHtml;
    },
    diagrams: frozenDiagrams,
    embeds: frozenEmbeds,
    maths: frozenMaths,
    marker,
    cloneContent() {
      if (tpl) return tpl.content.cloneNode(true) as DocumentFragment;
      const fallback = document.createElement('template');
      fallback.innerHTML = cachedHtml ?? rawHtml;
      return fallback.content;
    },
  };
  return Object.freeze(result);
}

/** Preserve code, diagram, embed, and math token boundaries (including fences/blocks nested in lists/quotes) during streaming. */
export function renderDiagramMarkdown(
  src: string,
  opts?: { extraExtensions?: MarkedExtension[]; cache?: boolean; embeds?: boolean; streaming?: boolean },
): DiagramMarkdownResult {
  const hasExtra = !!(opts?.extraExtensions && opts.extraExtensions.length > 0);
  const embedsEnabled = opts?.embeds === true;
  const streaming = opts?.streaming === true;
  const cacheKey = `${embedsEnabled ? 'E' : 'D'}:${src}`;
  const useCache = !hasExtra && !streaming && opts?.cache !== false && src.length <= DIAGRAM_CACHE_MAX_SRC;
  if (useCache) {
    const hit = diagramMarkdownCache.get(cacheKey);
    if (hit) {
      diagramMarkdownCache.delete(cacheKey);
      diagramMarkdownCache.set(cacheKey, hit);
      return hit;
    }
  }

  const diagrams: { source: string; closed: boolean }[] = [];
  const embeds: EmbedSpec[] = [];
  const maths: MathItem[] = [];
  const marker = `yi-${Array.from(crypto.getRandomValues(new Uint32Array(4)), (n) => n.toString(16)).join('')}`;
  let rawHtml: string;
  if (hasExtra) {
    const localCtx: DiagramRenderCtx = {
      marker,
      src,
      scanPos: 0,
      streaming,
      diagrams,
      embeds,
      embedsEnabled,
      slotCounts: {},
      maths,
    };
    const parser = new Marked(
      {
        ...chatOptions,
        renderer: {
          ...chatOptions.renderer,
          code: makeDiagramCodeRenderer(() => localCtx),
          image: makeDiagramImageRenderer(() => localCtx),
          paragraph: makeDiagramParagraphRenderer(() => localCtx),
        },
      },
      createNoRawHtmlExtension(),
      createNoteBareLinkExtension(),
      createMathMarkdownExtensions(marker, maths),
      ...(opts?.extraExtensions ?? []),
    );
    rawHtml = parser.parse(src, { async: false }) as string;
  } else {
    const prevCtx = activeDiagramCtx;
    activeDiagramCtx = {
      marker,
      src,
      scanPos: 0,
      streaming,
      diagrams,
      embeds,
      embedsEnabled,
      slotCounts: {},
      maths,
    };
    try {
      rawHtml = diagramMarked.parse(src, { async: false }) as string;
    } finally {
      activeDiagramCtx = prevCtx;
    }
  }

  const res = makeDiagramResult(rawHtml, diagrams, embeds, maths, marker);
  if (useCache) {
    diagramMarkdownCache.set(cacheKey, res);
    if (diagramMarkdownCache.size > DIAGRAM_CACHE_MAX) {
      const oldest = diagramMarkdownCache.keys().next().value;
      if (oldest !== undefined) diagramMarkdownCache.delete(oldest);
    }
  }
  return res;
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

/** Ultra-compact single-metric usage badge for narrow side-chat headers (full breakdown goes in tooltip / UsageDialog). */
export function fmtCompactUsage(u?: Usage): string {
  if (!u) return '';
  const tokens = u.inputTokens + u.outputTokens + u.cacheReadTokens + u.cacheWriteTokens;
  if (tokens) return fmtTokens(tokens);
  if (u.costUsd) return `$${u.costUsd.toFixed(u.costUsd < 1 ? 3 : 2)}`;
  if (u.credits) return `${u.credits.toFixed(1)}c`;
  return '';
}

/** Compact usage + context% badge for side-chat, review, and note AI side-pane headers (e.g. "12.3k · 18%", "18%", or ""). */
export function fmtCompactUsageWithContext(u?: Usage, contextPercent?: number | null): string {
  return formatSideHeaderUsage(u, contextPercent);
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

/** Encode raw bytes to standard base64 in chunks (safe for large buffers without call-stack overflow). */
export function bytesToB64(bytes: Uint8Array): string {
  let bin = '';
  for (let i = 0; i < bytes.length; i += 0x8000) {
    bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(bin);
}

export function toB64(s: string): string {
  return bytesToB64(new TextEncoder().encode(s));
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

/**
 * Save bytes as a local file:
 * - On Tauri desktop, opens the native Save As dialog (`save_file`) because macOS WKWebView has no
 *   built-in `<a download>` handler. Returns `false` if the user cancels the dialog.
 * - On web / mobile fallback, triggers a browser Blob download and returns `true`.
 */
export async function saveBytesFile(
  name: string,
  bytes: Uint8Array,
  type = 'application/octet-stream',
): Promise<boolean> {
  if (typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window) {
    try {
      const { invoke } = await import('@tauri-apps/api/core');
      return await invoke<boolean>('save_file', { name, data: bytesToB64(bytes) });
    } catch {
      // Mobile has no native Save As dialog; fall through to browser download
    }
  }
  const buf = new Uint8Array(bytes.byteLength);
  buf.set(bytes);
  const url = URL.createObjectURL(new Blob([buf], { type }));
  const a = document.createElement('a');
  a.href = url;
  a.download = name;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 5000);
  return true;
}

/** Download a text file in the browser / desktop app. Returns `false` if cancelled in a native Save dialog. */
export function downloadText(name: string, text: string, type = 'text/markdown'): Promise<boolean> {
  return saveBytesFile(name, new TextEncoder().encode(text), `${type};charset=utf-8`);
}

/** Replace characters not allowed in file names */
export function safeFileName(s: string): string {
  return (s.replace(/[\\/:*?"<>|\r\n]+/g, ' ').trim() || 'session').slice(0, 60);
}
