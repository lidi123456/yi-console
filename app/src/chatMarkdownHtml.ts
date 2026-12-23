import { Lexer, type MarkedExtension, type Token, type TokenizerAndRendererExtension, type Tokens } from 'marked';
import {
  NOTE_URL_EXCLUDED_CHARS,
  noteTitleFromPath,
  parseNoteHref,
  trimNoteUrlCandidate,
  type ParsedNoteHref,
} from './chatNoteParse.ts';
import { findInlineSingleDollarEnd } from './mathMarkdown.ts';

interface NoteBareLinkToken extends Tokens.Generic {
  type: 'noteBareLink';
  note: ParsedNoteHref;
}

interface NoteHighlightToken extends Tokens.Generic {
  type: 'noteHighlight';
  tokens: Token[];
}

interface NoteWikilinkToken extends Tokens.Generic {
  type: 'noteWikilink';
  target: string;
  label: string;
}

interface NoteEmbedToken extends Tokens.Generic {
  type: 'noteEmbed';
  target: string;
  alt: string;
  isMedia: boolean;
}

const escHtml = (s: string) =>
  s.replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/'/g, '&#39;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

/** Strip CommonMark block-HTML termination lookahead from marked's GFM paragraph/table rules
 *  so lines starting with raw tags like `<div>` or `<style>` stay inside paragraphs and tables. */
function stripHtmlBlockLookahead(re: RegExp): RegExp {
  const htmlAlt = /\|<\\\/\?\(\?:address[^)]+\)\(\?: \+\|\\n\|\\\/\?>\)\|<(?:\(\?:script\|pre\|style\|textarea\|!--\))/g;
  const next = re.source.replace(htmlAlt, '');
  if (next === re.source) return re;
  try {
    return new RegExp(next, re.flags);
  } catch {
    return re;
  }
}

const NO_HTML_PARAGRAPH_RE = stripHtmlBlockLookahead(Lexer.rules.block.gfm.paragraph);
const NO_HTML_TABLE_RE = stripHtmlBlockLookahead(Lexer.rules.block.gfm.table);

const TABLE_BR_RE = /^<br\s*\/?>$/i;

/** Convert literal `<br>` / `<br/>` tags inside GFM table cells into line-break tokens,
 *  leaving inline code spans, math spans, backslash escapes, and prose outside tables untouched. */
function expandTableCellBreaks(tokens: Token[]): Token[] {
  const out: Token[] = [];
  for (const tok of tokens) {
    if ('tokens' in tok && Array.isArray(tok.tokens)) {
      tok.tokens = expandTableCellBreaks(tok.tokens);
      out.push(tok);
      continue;
    }
    if (tok.type === 'html' && typeof tok.text === 'string' && TABLE_BR_RE.test(tok.text)) {
      out.push({ type: 'br', raw: tok.raw });
      continue;
    }
    out.push(tok);
  }
  return out;
}

/** Disable raw block and inline HTML in marked so literal tags (e.g. `<audio controls>`, `<VoiceprintAudioPlayer>`)
 *  render as escaped plain text without creating widgets, dropping text, or breaking surrounding Markdown.
 *  Preserves `<br>` / `<br/>` line breaks strictly inside GFM table cells where Markdown has no native alternative. */
export function createNoRawHtmlExtension(): MarkedExtension {
  return {
    tokenizer: {
      html() {
        return undefined;
      },
      tag(src: string): Tokens.Tag | undefined {
        // Consume raw HTML tags/comments atomically without mutating lexer inLink/inRawBlock state,
        // so renderer.html escapes them as literal text and GFM bare-URL autolinks never mangle tag attributes.
        const cap = this.rules.inline.tag.exec(src);
        if (!cap) return undefined;
        return {
          type: 'html',
          inLink: false,
          inRawBlock: false,
          block: false,
          raw: cap[0],
          text: cap[0],
        };
      },
      paragraph(src: string) {
        const cap = NO_HTML_PARAGRAPH_RE.exec(src);
        if (!cap) return undefined;
        const text = cap[1].endsWith('\n') ? cap[1].slice(0, -1) : cap[1];
        return {
          type: 'paragraph',
          raw: cap[0],
          text,
          tokens: this.lexer.inline(text),
        };
      },
      table() {
        // Clone only this parser instance's rules object so global Lexer.rules.block.gfm stays untouched for FilePreview.
        if (this.rules.block.table !== NO_HTML_TABLE_RE) {
          this.rules = { ...this.rules, block: { ...this.rules.block, table: NO_HTML_TABLE_RE } };
        }
        return false;
      },
    },
    renderer: {
      html({ text }: Tokens.HTML | Tokens.Tag) {
        return escHtml(text);
      },
    },
    walkTokens(token: Token) {
      if (token.type !== 'table') return;
      const table = token as Tokens.Table;
      for (const cell of table.header) cell.tokens = expandTableCellBreaks(cell.tokens);
      for (const row of table.rows) {
        for (const cell of row) cell.tokens = expandTableCellBreaks(cell.tokens);
      }
    },
  };
}

/** Explicit DOMPurify allowlist for rendered chat, review, and read-mode note HTML (defense-in-depth). */
export const CHAT_ALLOWED_TAGS: readonly string[] = [
  'p',
  'br',
  'hr',
  'h1',
  'h2',
  'h3',
  'h4',
  'h5',
  'h6',
  'ul',
  'ol',
  'li',
  'blockquote',
  'pre',
  'code',
  'em',
  'strong',
  'del',
  'a',
  'img',
  'span',
  'div',
  'table',
  'thead',
  'tbody',
  'tr',
  'th',
  'td',
  'input',
  'mark',
];

/** Hydration `data-*` attributes emitted by our Markdown renderers.
 *  Passed to DOMPurify `ADD_URI_SAFE_ATTR` because `ALLOW_DATA_ATTR: false` otherwise runs
 *  DOMPurify's URI-scheme check against `data-path` / `data-src` / `data-title`, stripping
 *  Windows drive paths (`D:/...`) and colon-containing values as unknown URL schemes. */
export const CHAT_URI_SAFE_DATA_ATTR: readonly string[] = [
  'data-path',
  'data-line',
  'data-kind',
  'data-src',
  'data-alt',
  'data-title',
  'data-diagram',
  'data-embed',
  'data-slot',
  'data-math',
  'data-index',
  'data-wikilink',
  'data-note-vault',
  'data-note-path',
  'data-note-anchor',
];

/** Explicit DOMPurify attribute allowlist for chat/review/note Markdown output and its hydration placeholders. */
export const CHAT_ALLOWED_ATTR: readonly string[] = [
  'href',
  'title',
  'alt',
  'src',
  'class',
  'align',
  'start',
  'type',
  'checked',
  'disabled',
  'role',
  'tabindex',
  ...CHAT_URI_SAFE_DATA_ATTR,
];

function isEscaped(src: string, idx: number): boolean {
  let slashes = 0;
  for (let i = idx - 1; i >= 0 && src[i] === '\\'; i--) slashes++;
  return slashes % 2 === 1;
}

function prevEndsWithChar(tokens: Token[] | undefined, ch: string): boolean {
  const last = tokens?.length ? tokens[tokens.length - 1] : undefined;
  if (!last || last.type === 'escape' || !last.raw) return false;
  return last.raw.endsWith(ch);
}

function prevIsEscapeOf(tokens: Token[] | undefined, ch: string): boolean {
  const last = tokens?.length ? tokens[tokens.length - 1] : undefined;
  return last?.type === 'escape' && last.raw === `\\${ch}`;
}

/** Find the closing `==` of an inline `==highlight==` on the same line, allowing single `=`
 *  and skipping backslash escapes, closed backtick code spans, inline `$...$` math, and `===` runs. */
function findNoteHighlightClose(src: string): number {
  let i = 2;
  while (i < src.length - 1) {
    const ch = src[i];
    if (ch === '\n' || ch === '\r') return -1;
    if (ch === '\\') {
      i += 2;
      continue;
    }
    if (ch === '`') {
      let ticks = 0;
      while (src[i + ticks] === '`') ticks++;
      let j = i + ticks;
      let closed = -1;
      while (j < src.length && src[j] !== '\n' && src[j] !== '\r') {
        if (src[j] === '`') {
          let run = 0;
          while (src[j + run] === '`') run++;
          if (run === ticks) {
            closed = j + run;
            break;
          }
          j += run;
          continue;
        }
        j++;
      }
      i = closed > 0 ? closed : i + ticks;
      continue;
    }
    if (ch === '$') {
      const end = findInlineSingleDollarEnd(src.slice(i), src[i - 1] ?? '');
      if (end > 0) {
        i += end + 1;
        continue;
      }
    }
    if (ch === '=' && src[i + 1] === '=') {
      if (src[i + 2] === '=') {
        while (src[i] === '=') i++;
        continue;
      }
      return i > 2 ? i : -1;
    }
    i++;
  }
  return -1;
}

/** Marked inline extensions for Obsidian-style `==highlight==` and `[[wikilink]]` in Notes read mode
 *  without relying on raw HTML injection. */
export function createNoteReadExtensions(): MarkedExtension {
  const noteHighlight: TokenizerAndRendererExtension = {
    name: 'noteHighlight',
    level: 'inline',
    childTokens: ['tokens'],
    start(src: string) {
      for (let i = 0; i < src.length - 1; i++) {
        if (src[i] === '=' && src[i + 1] === '=') {
          if (src[i + 2] === '=') {
            while (i + 1 < src.length && src[i + 1] === '=') i++;
            continue;
          }
          if (!isEscaped(src, i)) return i;
        }
      }
      return undefined;
    },
    tokenizer(src: string, tokens: Token[]) {
      if (!src.startsWith('==') || src[2] === '=' || prevEndsWithChar(tokens, '=') || prevIsEscapeOf(tokens, '=')) {
        return undefined;
      }
      const close = findNoteHighlightClose(src);
      if (close < 0) return undefined;
      const inner = src.slice(2, close);
      return {
        type: 'noteHighlight',
        raw: src.slice(0, close + 2),
        tokens: this.lexer.inlineTokens(inner),
      } as NoteHighlightToken;
    },
    renderer(token) {
      const t = token as NoteHighlightToken;
      return `<mark class="nw-hl">${this.parser.parseInline(t.tokens ?? [])}</mark>`;
    },
  };

  const noteWikilink: TokenizerAndRendererExtension = {
    name: 'noteWikilink',
    level: 'inline',
    start(src: string) {
      for (let i = 0; i < src.length - 1; i++) {
        if (src[i] === '[' && src[i + 1] === '[' && !isEscaped(src, i) && (i === 0 || src[i - 1] !== '!')) {
          return i;
        }
      }
      return undefined;
    },
    tokenizer(src: string, tokens: Token[]) {
      if (!src.startsWith('[[') || prevEndsWithChar(tokens, '!') || prevIsEscapeOf(tokens, '[')) return undefined;
      const m = /^\[\[([^[\]\r\n]+?)\]\]/.exec(src);
      if (!m) return undefined;
      const inner = m[1];
      const [left, alias] = inner.split('|');
      const target = (left ?? '').split('#')[0].trim();
      const label = (alias ?? left ?? target).trim();
      if (!target) return undefined;
      return {
        type: 'noteWikilink',
        raw: m[0],
        target,
        label,
      } as NoteWikilinkToken;
    },
    renderer(token) {
      const t = token as NoteWikilinkToken;
      return `<a class="note-read-wikilink" data-wikilink="${escHtml(t.target)}">${escHtml(t.label)}</a>`;
    },
  };

  const noteEmbed: TokenizerAndRendererExtension = {
    name: 'noteEmbed',
    level: 'inline',
    start(src: string) {
      for (let i = 0; i < src.length - 2; i++) {
        if (src[i] === '!' && src[i + 1] === '[' && src[i + 2] === '[' && !isEscaped(src, i)) {
          return i;
        }
      }
      return undefined;
    },
    tokenizer(src: string, tokens: Token[]) {
      if (!src.startsWith('![[') || prevIsEscapeOf(tokens, '!')) return undefined;
      const m = /^!\[\[([^[\]\r\n]+?)\]\]/.exec(src);
      if (!m) return undefined;
      const inner = m[1];
      const [left, alias] = inner.split('|');
      const rawTarget = (left ?? '').trim();
      const targetNoFrag = rawTarget.split('#')[0].trim();
      const alt = (alias ?? rawTarget).trim();
      if (!targetNoFrag) return undefined;
      const isMedia = /\.(?:png|jpe?g|gif|webp|svg|bmp|ico|avif|excalidraw)$/i.test(targetNoFrag);
      return {
        type: 'noteEmbed',
        raw: m[0],
        target: isMedia ? targetNoFrag : rawTarget,
        alt,
        isMedia,
      } as NoteEmbedToken;
    },
    renderer(token) {
      const t = token as NoteEmbedToken;
      if (t.isMedia) {
        return `<span class="md-rimg" data-kind="file" data-src="${escHtml(t.target)}" data-alt="${escHtml(t.alt)}"></span>`;
      }
      return `<a class="note-read-wikilink" data-wikilink="${escHtml(t.target)}">${escHtml(t.alt)}</a>`;
    },
  };

  return {
    extensions: [noteHighlight, noteEmbed, noteWikilink],
  };
}

/** Default human-readable label for a `yi-note://` chip when no explicit link text is given. */
export function noteDefaultLabel(note: ParsedNoteHref): string {
  const stem = noteTitleFromPath(note.path);
  return note.anchor ? `${stem} #${note.anchor}` : stem;
}

/** Render an href-less interactive `<a class="md-note">` chip safe for DOMPurify and `guardLink`. */
export function renderNoteLinkHtml(note: ParsedNoteHref, labelHtml: string, title?: string | null): string {
  const where = note.anchor ? `${note.path}#${note.anchor}` : note.path;
  const anchorAttr = note.anchor ? ` data-note-anchor="${escHtml(note.anchor)}"` : '';
  return `<a class="md-note" role="link" tabindex="0" data-note-vault="${escHtml(note.vaultId)}" data-note-path="${escHtml(note.path)}"${anchorAttr} title="${escHtml(title || where)}"><span class="md-note-icon"></span><span class="md-note-label">${labelHtml}</span></a>`;
}

/** Extract unescaped inline code text from a marked `Codespan` token without double-escaping HTML entities. */
export function extractCodespanRawText(token: Pick<Tokens.Codespan, 'raw' | 'text'>): string {
  const raw = token.raw;
  if (typeof raw === 'string' && raw.startsWith('`')) {
    let ticks = 0;
    while (ticks < raw.length && raw[ticks] === '`') ticks++;
    if (ticks > 0 && raw.length >= ticks * 2 && raw.endsWith('`'.repeat(ticks))) {
      let inner = raw.slice(ticks, raw.length - ticks).replace(/\r\n?|\n/g, ' ');
      if (inner.length >= 2 && inner.startsWith(' ') && inner.endsWith(' ') && /[^ ]/.test(inner)) {
        inner = inner.slice(1, -1);
      }
      return inner;
    }
  }
  return token.text;
}

const BARE_NOTE_START_RE = /yi-note:\/\//gi;
const BARE_NOTE_TOKEN_RE = new RegExp(`^yi-note:\\/\\/[^${NOTE_URL_EXCLUDED_CHARS}]+`, 'i');

function markCodespansInLink(tokens: Token[] | undefined): void {
  if (!tokens) return;
  for (const tok of tokens) {
    if (tok.type === 'codespan') {
      (tok as Tokens.Codespan & { inLink?: boolean }).inLink = true;
    } else if ('tokens' in tok && Array.isArray(tok.tokens)) {
      markCodespansInLink(tok.tokens);
    }
  }
}

/**
 * Marked inline extension converting bare `yi-note://...` URLs in prose (outside code spans and links)
 * into `<a class="md-note">` chips, and tagging codespans inside links so `renderer.codespan` never nests `<a>`.
 */
export function createNoteBareLinkExtension(): MarkedExtension {
  const noteBareLink: TokenizerAndRendererExtension = {
    name: 'noteBareLink',
    level: 'inline',
    start(src: string) {
      BARE_NOTE_START_RE.lastIndex = 0;
      let m: RegExpExecArray | null;
      while ((m = BARE_NOTE_START_RE.exec(src)) !== null) {
        if (m.index > 0 && /[a-zA-Z0-9_-]/.test(src[m.index - 1])) continue;
        return m.index;
      }
      return undefined;
    },
    tokenizer(src: string, tokens: Token[]) {
      if (this.lexer.state?.inLink) return undefined;
      const last = tokens.length ? tokens[tokens.length - 1] : undefined;
      if (last?.raw && /[a-zA-Z0-9_-]$/.test(last.raw)) return undefined;
      const m = BARE_NOTE_TOKEN_RE.exec(src);
      if (!m) return undefined;
      const rawUrl = trimNoteUrlCandidate(m[0]);
      if (!rawUrl) return undefined;
      const note = parseNoteHref(rawUrl);
      if (!note) return undefined;
      return {
        type: 'noteBareLink',
        raw: rawUrl,
        note,
      } as NoteBareLinkToken;
    },
    renderer(token) {
      const t = token as NoteBareLinkToken;
      return renderNoteLinkHtml(t.note, escHtml(noteDefaultLabel(t.note)));
    },
  };

  return {
    extensions: [noteBareLink],
    walkTokens(token: Token) {
      if (token.type === 'link') {
        markCodespansInLink((token as Tokens.Link).tokens);
      }
    },
  };
}
