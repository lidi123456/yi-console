// Pure bidirectional Markdown <-> Tiptap/ProseMirror JSON codec for WYSIWYG Notes.
// Keeps Obsidian-compatible Markdown (.md) as the single source of truth while powering rich block editing.

import { marked, type Token, type Tokens } from 'marked';

export interface MdMark {
  type: string;
  attrs?: Record<string, unknown>;
}

export interface MdNode {
  type: string;
  attrs?: Record<string, unknown>;
  content?: MdNode[];
  marks?: MdMark[];
  text?: string;
}

const MATH_FENCE_LANG = '__yi_display_math__';

export function isExcalidrawPath(src: string): boolean {
  const clean = src.split(/[?#]/)[0].trim().toLowerCase();
  return clean.endsWith('.excalidraw.png');
}

function unescapeHtmlEntities(str: string): string {
  return str
    .replace(/&amp;/g, '&')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'");
}

/**
 * Convert standalone `$$ ... $$` display-math blocks outside fenced code blocks into sentinel code fences
 * so `marked.lexer` never mangles backslashes, underscores, or line breaks inside LaTeX expressions.
 */
function preprocessDisplayMath(md: string): { markdown: string; mapLine: (preLine: number) => number } {
  const lines = md.replace(/\r\n/g, '\n').split('\n');
  const out: string[] = [];
  const origLines: number[] = [];
  let inFence = false;
  let fenceChar = '';
  let fenceLen = 0;

  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    const trimmed = line.trim();
    const origLine1 = i + 1;

    if (!inFence) {
      const openFence = /^(`{3,}|~{3,})/.exec(trimmed);
      if (openFence) {
        inFence = true;
        fenceChar = openFence[1][0];
        fenceLen = openFence[1].length;
        out.push(line);
        origLines.push(origLine1);
        i++;
        continue;
      }
      // Single-line `$$ expr $$`
      const singleMath = /^\$\$(.+?)\$\$$/.exec(trimmed);
      if (singleMath && singleMath[1].trim()) {
        out.push(`\`\`\`${MATH_FENCE_LANG}`);
        origLines.push(origLine1);
        out.push(singleMath[1].trim());
        origLines.push(origLine1);
        out.push('```');
        origLines.push(origLine1);
        i++;
        continue;
      }
      // Multi-line `$$` ... `$$`
      if (trimmed === '$$') {
        let end = -1;
        for (let k = i + 1; k < lines.length; k++) {
          if (lines[k].trim() === '$$') {
            end = k;
            break;
          }
        }
        if (end > i) {
          out.push(`\`\`\`${MATH_FENCE_LANG}`);
          origLines.push(origLine1);
          for (let k = i + 1; k < end; k++) {
            out.push(lines[k]);
            origLines.push(k + 1);
          }
          out.push('```');
          origLines.push(end + 1);
          i = end + 1;
          continue;
        }
      }
      out.push(line);
      origLines.push(origLine1);
      i++;
    } else {
      const closeRe = new RegExp(`^\\s*${fenceChar}{${fenceLen},}\\s*$`);
      if (closeRe.test(line)) {
        inFence = false;
      }
      out.push(line);
      origLines.push(origLine1);
      i++;
    }
  }
  const mapLine = (preLine: number) => {
    if (origLines.length === 0) return Math.max(1, preLine);
    const idx = Math.max(0, Math.min(origLines.length - 1, preLine - 1));
    return origLines[idx];
  };
  return { markdown: out.join('\n'), mapLine };
}

type InlinePiece =
  | { kind: 'inline'; node: MdNode }
  | { kind: 'block'; node: MdNode };

const IMAGE_EXT_RE = /\.(?:png|jpe?g|gif|webp|svg)$/i;
const MEDIA_EXT_RE = /\.(?:pdf|mp3|wav|m4a|ogg|flac|mp4|webm|mov)$/i;

/** Parse Obsidian image size notation from alt/pipe metadata (`300`, `300x200`, `Caption|300`, `Caption|300x200`). */
export function parseImageSizeMeta(raw: string | undefined): { alt: string; width: number | null; height: number | null } {
  const s = (raw ?? '').trim();
  if (!s) return { alt: '', width: null, height: null };
  const parts = s.split('|');
  const last = parts[parts.length - 1].trim();
  const dim = /^(\d{2,4})(?:x(\d{2,4}))?$/i.exec(last);
  if (dim) {
    const width = Math.max(16, Math.min(4096, Number(dim[1])));
    const height = dim[2] ? Math.max(16, Math.min(4096, Number(dim[2]))) : null;
    const alt = parts.slice(0, -1).join('|').trim();
    return { alt, width, height };
  }
  return { alt: s, width: null, height: null };
}

export function classifyEmbedSyntaxTarget(target: string): 'whiteboard' | 'image' | 'media' | 'note' {
  const pagePart = target.split('#')[0].trim();
  if (isExcalidrawPath(pagePart)) return 'whiteboard';
  if (IMAGE_EXT_RE.test(pagePart)) return 'image';
  if (MEDIA_EXT_RE.test(pagePart)) return 'media';
  return 'note';
}

function pushTextWithWikilinks(raw: string, marks: MdMark[], out: InlinePiece[]) {
  if (!raw) return;
  // Match embeds `![[...]]` strictly before wikilinks `[[...]]`
  const re = /!\[\[([^\]|]+?)(?:\|([^\]]*))?\]\]|\[\[([^\]|]+?)(?:\|([^\]]*))?\]\]|==([^=\n]+?)==/gi;
  let last = 0;
  let m: RegExpExecArray | null;
  while ((m = re.exec(raw)) !== null) {
    if (m.index > last) {
      const seg = raw.slice(last, m.index);
      if (seg) {
        out.push({ kind: 'inline', node: marks.length ? { type: 'text', text: seg, marks: [...marks] } : { type: 'text', text: seg } });
      }
    }
    if (m[1]) {
      const embedTarget = m[1].trim();
      const pipeMeta = (m[2] ?? '').trim();
      const kind = classifyEmbedSyntaxTarget(embedTarget);
      if (kind === 'whiteboard' || kind === 'image') {
        const src = embedTarget.split('#')[0].trim();
        const { alt, width, height } = parseImageSizeMeta(pipeMeta);
        out.push({
          kind: 'block',
          node: {
            type: kind === 'whiteboard' ? 'noteWhiteboard' : 'noteImage',
            attrs: { src, alt, wiki: true, width, height },
          },
        });
      } else if (kind === 'media') {
        out.push({
          kind: 'block',
          node: {
            type: 'noteMediaEmbed',
            attrs: { target: embedTarget, alias: pipeMeta || null },
          },
        });
      } else {
        out.push({
          kind: 'block',
          node: {
            type: 'noteEmbed',
            attrs: { target: embedTarget, alias: pipeMeta || null },
          },
        });
      }
    } else if (m[3]) {
      const target = m[3].trim();
      const alias = (m[4] ?? '').trim();
      out.push({
        kind: 'inline',
        node: {
          type: 'noteWikilink',
          attrs: { target, alias: alias || null },
        },
      });
    } else if (m[5]) {
      const hlMarks = marks.some((mk) => mk.type === 'highlight') ? marks : [...marks, { type: 'highlight' }];
      out.push({
        kind: 'inline',
        node: { type: 'text', text: m[5], marks: hlMarks },
      });
    }
    last = m.index + m[0].length;
  }
  if (last < raw.length) {
    const tail = raw.slice(last);
    if (tail) {
      out.push({ kind: 'inline', node: marks.length ? { type: 'text', text: tail, marks: [...marks] } : { type: 'text', text: tail } });
    }
  }
}

function walkInlineTokens(tokens: Token[] | undefined, marks: MdMark[], out: InlinePiece[]) {
  if (!tokens) return;
  for (const tok of tokens) {
    switch (tok.type) {
      case 'text': {
        const t = tok as Tokens.Text;
        if (t.tokens && t.tokens.length > 0) {
          walkInlineTokens(t.tokens, marks, out);
        } else {
          pushTextWithWikilinks(unescapeHtmlEntities(t.text), marks, out);
        }
        break;
      }
      case 'escape': {
        const t = tok as Tokens.Escape;
        const txt = unescapeHtmlEntities(t.text);
        if (txt) {
          out.push({ kind: 'inline', node: marks.length ? { type: 'text', text: txt, marks: [...marks] } : { type: 'text', text: txt } });
        }
        break;
      }
      case 'strong': {
        const t = tok as Tokens.Strong;
        walkInlineTokens(t.tokens, [...marks, { type: 'bold' }], out);
        break;
      }
      case 'em': {
        const t = tok as Tokens.Em;
        walkInlineTokens(t.tokens, [...marks, { type: 'italic' }], out);
        break;
      }
      case 'del': {
        const t = tok as Tokens.Del;
        walkInlineTokens(t.tokens, [...marks, { type: 'strike' }], out);
        break;
      }
      case 'codespan': {
        const t = tok as Tokens.Codespan;
        const txt = unescapeHtmlEntities(t.text);
        if (txt) {
          out.push({
            kind: 'inline',
            node: { type: 'text', text: txt, marks: [...marks, { type: 'code' }] },
          });
        }
        break;
      }
      case 'br': {
        out.push({ kind: 'inline', node: { type: 'hardBreak' } });
        break;
      }
      case 'link': {
        const t = tok as Tokens.Link;
        const nextMarks = [...marks, { type: 'link', attrs: { href: t.href, target: '_blank' } }];
        if (t.tokens && t.tokens.length > 0) {
          walkInlineTokens(t.tokens, nextMarks, out);
        } else if (t.text) {
          out.push({ kind: 'inline', node: { type: 'text', text: unescapeHtmlEntities(t.text), marks: nextMarks } });
        }
        break;
      }
      case 'image': {
        const t = tok as Tokens.Image;
        const src = (t.href ?? '').trim();
        const rawAlt = unescapeHtmlEntities(t.text ?? '');
        const { alt, width, height } = parseImageSizeMeta(rawAlt);
        if (src) {
          out.push({
            kind: 'block',
            node: {
              type: isExcalidrawPath(src) ? 'noteWhiteboard' : 'noteImage',
              attrs: { src, alt, wiki: false, width, height },
            },
          });
        }
        break;
      }
      case 'html': {
        const t = tok as Tokens.HTML;
        if (t.raw) {
          if (/^<br\s*\/?>$/i.test(t.raw.trim())) {
            out.push({ kind: 'inline', node: { type: 'hardBreak' } });
          } else {
            out.push({ kind: 'inline', node: marks.length ? { type: 'text', text: t.raw, marks: [...marks] } : { type: 'text', text: t.raw } });
          }
        }
        break;
      }
      default: {
        const raw = 'raw' in tok && typeof tok.raw === 'string' ? tok.raw : '';
        if (raw) {
          out.push({ kind: 'inline', node: marks.length ? { type: 'text', text: raw, marks: [...marks] } : { type: 'text', text: raw } });
        }
        break;
      }
    }
  }
}

/** Flush inline + promoted block pieces (images/whiteboards) into valid block nodes. */
function piecesToBlocks(pieces: InlinePiece[]): MdNode[] {
  const blocks: MdNode[] = [];
  let inlineBuf: MdNode[] = [];

  const flushInline = () => {
    // Trim whitespace-only text buffers surrounding standalone block embeds
    const meaningful = inlineBuf.some((n) => n.type !== 'text' || (n.text ?? '').trim().length > 0);
    if (meaningful) {
      blocks.push({ type: 'paragraph', content: inlineBuf });
    }
    inlineBuf = [];
  };

  for (const p of pieces) {
    if (p.kind === 'block') {
      flushInline();
      blocks.push(p.node);
    } else {
      inlineBuf.push(p.node);
    }
  }
  flushInline();
  return blocks;
}

function formatImageMarkdown(attrs: Record<string, unknown> | undefined): string {
  const src = String(attrs?.src ?? '').trim();
  const alt = String(attrs?.alt ?? '').trim();
  const wiki = Boolean(attrs?.wiki);
  const w = typeof attrs?.width === 'number' && attrs.width > 0 ? Math.round(attrs.width) : null;
  const h = typeof attrs?.height === 'number' && attrs.height > 0 ? Math.round(attrs.height) : null;
  const sizePart = w && h ? `${w}x${h}` : w ? `${w}` : '';
  if (!src) return '';
  if (wiki) {
    if (alt && sizePart) return `![[${src}|${alt}|${sizePart}]]`;
    if (alt) return `![[${src}|${alt}]]`;
    if (sizePart) return `![[${src}|${sizePart}]]`;
    return `![[${src}]]`;
  }
  const altPart = alt && sizePart ? `${alt}|${sizePart}` : sizePart ? `|${sizePart}` : alt;
  return `![${altPart}](${src})`;
}

/** Only keep inline nodes (used inside headings & table cells where block embeds cannot nest). */
function piecesToInline(pieces: InlinePiece[]): MdNode[] {
  const out: MdNode[] = [];
  for (const p of pieces) {
    if (p.kind === 'inline') {
      out.push(p.node);
    } else if (p.node.type === 'noteImage' || p.node.type === 'noteWhiteboard') {
      const text = formatImageMarkdown(p.node.attrs);
      if (text) out.push({ type: 'text', text });
    } else if (p.node.type === 'noteEmbed' || p.node.type === 'noteMediaEmbed') {
      const target = String(p.node.attrs?.target ?? '').trim();
      const alias = String(p.node.attrs?.alias ?? '').trim();
      if (target) {
        out.push({
          type: 'text',
          text: alias && alias !== target ? `![[${target}|${alias}]]` : `![[${target}]]`,
        });
      }
    }
  }
  return out;
}

function countLines(text: string): number {
  if (!text) return 0;
  let n = 0;
  for (let i = 0; i < text.length; i++) {
    if (text.charCodeAt(i) === 10) n++;
  }
  return n;
}

function attachSourceLines(node: MdNode, startLine: number, endLine: number): MdNode {
  if (startLine <= 0) return node;
  return {
    ...node,
    attrs: {
      ...(node.attrs ?? {}),
      srcLineStart: startLine,
      srcLineEnd: Math.max(startLine, endLine),
    },
  };
}

function walkBlockTokens(tokens: Token[] | undefined, startLine = 1): MdNode[] {
  if (!tokens) return [];
  const blocks: MdNode[] = [];
  let cursorLine = startLine;

  for (const tok of tokens) {
    const rawStr = 'raw' in tok && typeof tok.raw === 'string' ? tok.raw : '';
    const tokStart = cursorLine;
    const rawNewlines = countLines(rawStr);
    const trimmedRaw = rawStr.replace(/\n+$/, '');
    const tokEnd = tokStart + countLines(trimmedRaw);
    cursorLine += rawNewlines;

    const pushStamped = (n: MdNode) => {
      blocks.push(attachSourceLines(n, tokStart, tokEnd));
    };

    switch (tok.type) {
      case 'space':
        break;
      case 'heading': {
        const t = tok as Tokens.Heading;
        const pieces: InlinePiece[] = [];
        walkInlineTokens(t.tokens, [], pieces);
        const content = piecesToInline(pieces);
        pushStamped({
          type: 'heading',
          attrs: { level: Math.min(6, Math.max(1, t.depth)) },
          content: content.length ? content : undefined,
        });
        break;
      }
      case 'paragraph': {
        const t = tok as Tokens.Paragraph;
        const pieces: InlinePiece[] = [];
        walkInlineTokens(t.tokens, [], pieces);
        const produced = piecesToBlocks(pieces);
        if (produced.length > 0) {
          for (const p of produced) pushStamped(p);
        } else {
          pushStamped({ type: 'paragraph' });
        }
        break;
      }
      case 'code': {
        const t = tok as Tokens.Code;
        const lang = (t.lang ?? '').trim();
        if (lang === MATH_FENCE_LANG) {
          pushStamped({ type: 'noteMath', attrs: { tex: t.text } });
        } else if (lang.toLowerCase() === 'mermaid') {
          pushStamped({ type: 'noteMermaid', attrs: { code: t.text } });
        } else if (lang.toLowerCase() === 'query') {
          pushStamped({ type: 'noteQuery', attrs: { query: t.text.trimEnd() } });
        } else {
          pushStamped({
            type: 'codeBlock',
            attrs: { language: lang || null },
            content: t.text ? [{ type: 'text', text: t.text }] : undefined,
          });
        }
        break;
      }
      case 'blockquote': {
        const t = tok as Tokens.Blockquote;
        const text = (t.text ?? '').replace(/\r\n/g, '\n');
        const firstNl = text.indexOf('\n');
        const firstLine = (firstNl >= 0 ? text.slice(0, firstNl) : text).trim();
        const calloutMatch = /^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\](?:[ \t]+(.+))?$/i.exec(firstLine);
        if (calloutMatch) {
          const kind = calloutMatch[1].toLowerCase();
          const title = (calloutMatch[2] ?? '').trim();
          const restMd = firstNl >= 0 ? text.slice(firstNl + 1) : '';
          const inner = restMd.trim()
            ? (() => {
                const sub = preprocessDisplayMath(restMd);
                return walkBlockTokens(marked.lexer(sub.markdown, { gfm: true, breaks: false }), 1).map((n) =>
                  remapNodeSourceLines(n, sub.mapLine, tokStart),
                );
              })()
            : [];
          pushStamped({
            type: 'noteCallout',
            attrs: { kind, title },
            content: inner.length ? inner : [{ type: 'paragraph' }],
          });
          break;
        }
        const inner = walkBlockTokens(t.tokens, tokStart);
        pushStamped({
          type: 'blockquote',
          content: inner.length ? inner : [{ type: 'paragraph' }],
        });
        break;
      }
      case 'hr': {
        pushStamped({ type: 'horizontalRule' });
        break;
      }
      case 'list': {
        const t = tok as Tokens.List;
        const baseStart = typeof t.start === 'number' && t.start !== 1 ? t.start : 1;
        // Split mixed lists into contiguous task vs non-task runs so plain bullets/numbered items
        // are never promoted to fake taskItem checkboxes (preserving 1:1 DOM <-> Markdown checkbox parity).
        let runIsTask: boolean | null = null;
        let runStartOffset = 0;
        let runItems: MdNode[] = [];
        let runStartLine = tokStart;
        let itemCursor = tokStart;

        const flushRun = (runEndLine: number) => {
          if (runItems.length === 0 || runIsTask === null) return;
          if (runIsTask) {
            blocks.push(attachSourceLines({ type: 'taskList', content: runItems }, runStartLine, runEndLine));
          } else if (t.ordered) {
            const start = baseStart + runStartOffset;
            blocks.push(
              attachSourceLines({ type: 'orderedList', attrs: { start }, content: runItems }, runStartLine, runEndLine),
            );
          } else {
            blocks.push(attachSourceLines({ type: 'bulletList', content: runItems }, runStartLine, runEndLine));
          }
          runItems = [];
        };

        t.items.forEach((it, idx) => {
          const isTaskItem = Boolean(it.task);
          const itemRaw = typeof it.raw === 'string' ? it.raw : '';
          const itemLineStart = itemCursor;
          const itemLineEnd = itemLineStart + countLines(itemRaw.replace(/\n+$/, ''));
          itemCursor += Math.max(1, countLines(itemRaw));

          if (runIsTask !== null && runIsTask !== isTaskItem) {
            flushRun(Math.max(runStartLine, itemLineStart - 1));
          }
          if (runItems.length === 0) {
            runIsTask = isTaskItem;
            runStartOffset = idx;
            runStartLine = itemLineStart;
          }
          const itemBlocks: MdNode[] = [];
          let subLine = itemLineStart;
          for (const sub of it.tokens ?? []) {
            const subRaw = 'raw' in sub && typeof sub.raw === 'string' ? sub.raw : '';
            if (sub.type === 'text') {
              const st = sub as Tokens.Text;
              const pieces: InlinePiece[] = [];
              if (st.tokens && st.tokens.length > 0) {
                walkInlineTokens(st.tokens, [], pieces);
              } else {
                pushTextWithWikilinks(unescapeHtmlEntities(st.text), [], pieces);
              }
              const subBlocks = piecesToBlocks(pieces);
              const subEnd = subLine + countLines(subRaw.replace(/\n+$/, ''));
              if (subBlocks.length > 0) {
                for (const sb of subBlocks) itemBlocks.push(attachSourceLines(sb, subLine, subEnd));
              } else {
                itemBlocks.push(attachSourceLines({ type: 'paragraph' }, subLine, subEnd));
              }
            } else {
              itemBlocks.push(...walkBlockTokens([sub], subLine));
            }
            subLine += countLines(subRaw);
          }
          // ProseMirror listItem / taskItem requires first child to be a paragraph
          if (itemBlocks.length === 0 || itemBlocks[0].type !== 'paragraph') {
            itemBlocks.unshift(attachSourceLines({ type: 'paragraph' }, itemLineStart, itemLineStart));
          }
          if (isTaskItem) {
            runItems.push(
              attachSourceLines(
                {
                  type: 'taskItem',
                  attrs: { checked: Boolean(it.checked) },
                  content: itemBlocks,
                },
                itemLineStart,
                itemLineEnd,
              ),
            );
          } else {
            runItems.push(
              attachSourceLines(
                {
                  type: 'listItem',
                  content: itemBlocks,
                },
                itemLineStart,
                itemLineEnd,
              ),
            );
          }
        });
        flushRun(tokEnd);
        break;
      }
      case 'table': {
        const t = tok as Tokens.Table;
        const rows: MdNode[] = [];
        const headerCells: MdNode[] = t.header.map((cell) => {
          const pieces: InlinePiece[] = [];
          walkInlineTokens(cell.tokens, [], pieces);
          const content = piecesToInline(pieces);
          return {
            type: 'tableHeader',
            content: [{ type: 'paragraph', content: content.length ? content : undefined }],
          };
        });
        rows.push({ type: 'tableRow', content: headerCells });
        for (const r of t.rows) {
          const bodyCells: MdNode[] = r.map((cell) => {
            const pieces: InlinePiece[] = [];
            walkInlineTokens(cell.tokens, [], pieces);
            const content = piecesToInline(pieces);
            return {
              type: 'tableCell',
              content: [{ type: 'paragraph', content: content.length ? content : undefined }],
            };
          });
          rows.push({ type: 'tableRow', content: bodyCells });
        }
        pushStamped({ type: 'table', content: rows });
        break;
      }
      case 'html': {
        const t = tok as Tokens.HTML;
        const text = t.raw.replace(/\r?\n$/, '');
        if (text.trim()) {
          pushStamped({ type: 'paragraph', content: [{ type: 'text', text }] });
        }
        break;
      }
      default: {
        const raw = 'raw' in tok && typeof tok.raw === 'string' ? tok.raw.trim() : '';
        if (raw) {
          pushStamped({ type: 'paragraph', content: [{ type: 'text', text: raw }] });
        }
        break;
      }
    }
  }

  return blocks;
}

function remapNodeSourceLines(node: MdNode, mapLine: (preLine: number) => number, fmOffset: number): MdNode {
  let nextAttrs = node.attrs;
  if (nextAttrs && typeof nextAttrs.srcLineStart === 'number') {
    const mappedStart = fmOffset + mapLine(nextAttrs.srcLineStart);
    const rawEnd = typeof nextAttrs.srcLineEnd === 'number' ? nextAttrs.srcLineEnd : nextAttrs.srcLineStart;
    const mappedEnd = fmOffset + mapLine(rawEnd);
    nextAttrs = {
      ...nextAttrs,
      srcLineStart: mappedStart,
      srcLineEnd: Math.max(mappedStart, mappedEnd),
    };
  }
  const nextContent = node.content?.map((child) => remapNodeSourceLines(child, mapLine, fmOffset));
  return {
    ...node,
    ...(nextAttrs !== undefined ? { attrs: nextAttrs } : {}),
    ...(nextContent !== undefined ? { content: nextContent } : {}),
  };
}

/** Parse a Markdown body (without YAML frontmatter) into a Tiptap/ProseMirror JSON document.
 *  `frontmatterLines` offsets transient 1-based source line spans so arbitrary line jumps work accurately. */
export function markdownToTiptapDoc(markdown: string, frontmatterLines = 0): MdNode {
  const { markdown: cleaned, mapLine } = preprocessDisplayMath(markdown);
  const tokens = marked.lexer(cleaned, { gfm: true, breaks: false });
  const rawContent = walkBlockTokens(tokens, 1);
  const content = rawContent.map((n) => remapNodeSourceLines(n, mapLine, frontmatterLines));
  return {
    type: 'doc',
    content: content.length > 0 ? content : [{ type: 'paragraph' }],
  };
}

// ---------------------------------------------------------------------------
// Serializer: Tiptap/ProseMirror JSON -> Clean Obsidian-compatible Markdown
// ---------------------------------------------------------------------------

function wrapInlineCode(text: string): string {
  const runs = text.match(/`+/g);
  const maxTicks = runs ? Math.max(...runs.map((r) => r.length)) : 0;
  const delim = '`'.repeat(maxTicks + 1);
  const needsPad = text.startsWith('`') || text.endsWith('`');
  return needsPad ? `${delim} ${text} ${delim}` : `${delim}${text}${delim}`;
}

function serializeInline(nodes: MdNode[] | undefined, inTableCell = false): string {
  if (!nodes || nodes.length === 0) return '';
  let out = '';
  for (const n of nodes) {
    if (n.type === 'hardBreak') {
      out += inTableCell ? '<br>' : '  \n';
      continue;
    }
    if (n.type === 'noteWikilink') {
      const target = String(n.attrs?.target ?? '').trim();
      const alias = String(n.attrs?.alias ?? '').trim();
      if (target) {
        out += alias && alias !== target ? `[[${target}|${alias}]]` : `[[${target}]]`;
      }
      continue;
    }
    if (n.type === 'text') {
      let text = n.text ?? '';
      if (inTableCell) text = text.replace(/\|/g, '\\|').replace(/\r?\n/g, ' ');
      const marks = n.marks ?? [];
      const hasCode = marks.some((m) => m.type === 'code');
      const hasHighlight = marks.some((m) => m.type === 'highlight');
      const hasBold = marks.some((m) => m.type === 'bold');
      const hasItalic = marks.some((m) => m.type === 'italic');
      const hasStrike = marks.some((m) => m.type === 'strike');
      const linkMark = marks.find((m) => m.type === 'link');

      if (hasCode) text = wrapInlineCode(text);
      if (hasHighlight) text = `==${text}==`;
      if (hasStrike) text = `~~${text}~~`;
      if (hasItalic) text = `*${text}*`;
      if (hasBold) text = `**${text}**`;
      if (linkMark && typeof linkMark.attrs?.href === 'string' && linkMark.attrs.href) {
        text = `[${text}](${linkMark.attrs.href})`;
      }
      out += text;
    }
  }
  return out;
}

function serializeListItem(item: MdNode, marker: string, indent: string, childIndentWidth = 2): string {
  const children = item.content ?? [];
  if (children.length === 0) return `${indent}${marker}`;
  const lines: string[] = [];
  // CommonMark aligns nested items to the structural list marker width:
  // 2 spaces for `- ` / `- [ ] ` (task lists are still `- ` list items!) and marker.length (e.g. 3 for `1. `) for ordered lists.
  const childIndent = `${indent}${' '.repeat(Math.max(2, childIndentWidth))}`;
  children.forEach((child, idx) => {
    if (idx === 0 && child.type === 'paragraph') {
      const txt = serializeInline(child.content);
      lines.push(`${indent}${marker}${txt}`);
    } else if (child.type === 'bulletList' || child.type === 'orderedList' || child.type === 'taskList') {
      lines.push(serializeList(child, childIndent));
    } else {
      const block = serializeBlock(child, childIndent);
      if (idx === 0) {
        lines.push(`${indent}${marker}${block.trimStart()}`);
      } else {
        lines.push(
          block
            .split('\n')
            .map((l) => (l ? `${childIndent}${l}` : ''))
            .join('\n'),
        );
      }
    }
  });
  return lines.join('\n');
}

function serializeList(list: MdNode, indent = ''): string {
  const items = list.content ?? [];
  const start = typeof list.attrs?.start === 'number' ? list.attrs.start : 1;
  return items
    .map((item, idx) => {
      if (list.type === 'taskList') {
        const checked = Boolean(item.attrs?.checked);
        return serializeListItem(item, checked ? '- [x] ' : '- [ ] ', indent, 2);
      }
      if (list.type === 'orderedList') {
        const marker = `${start + idx}. `;
        return serializeListItem(item, marker, indent, marker.length);
      }
      return serializeListItem(item, '- ', indent, 2);
    })
    .join('\n');
}

function serializeTable(table: MdNode): string {
  const rows = table.content ?? [];
  if (rows.length === 0) return '';
  const matrix: string[][] = rows.map((row) =>
    (row.content ?? []).map((cell) => {
      const parts = (cell.content ?? []).map((p) =>
        p.type === 'paragraph'
          ? serializeInline(p.content, true)
          : serializeBlock(p).replace(/\|/g, '\\|').replace(/\r?\n/g, '<br>'),
      );
      return parts.join('<br>').trim();
    }),
  );
  const colCount = Math.max(1, ...matrix.map((r) => r.length));
  const norm = (r: string[]) => {
    const padded = [...r];
    while (padded.length < colCount) padded.push('');
    return `| ${padded.join(' | ')} |`;
  };
  const header = norm(matrix[0]);
  const sep = `| ${Array(colCount).fill('---').join(' | ')} |`;
  const body = matrix.slice(1).map(norm);
  return [header, sep, ...body].join('\n');
}

function serializeBlock(node: MdNode, indent = ''): string {
  switch (node.type) {
    case 'paragraph':
      return serializeInline(node.content);
    case 'heading': {
      const level = Math.min(6, Math.max(1, Number(node.attrs?.level ?? 1)));
      return `${'#'.repeat(level)} ${serializeInline(node.content)}`;
    }
    case 'bulletList':
    case 'orderedList':
    case 'taskList':
      return serializeList(node, indent);
    case 'blockquote': {
      const inner = (node.content ?? []).map((c) => serializeBlock(c)).join('\n\n');
      return inner
        .split('\n')
        .map((l) => (l ? `> ${l}` : '>'))
        .join('\n');
    }
    case 'noteCallout': {
      const kind = String(node.attrs?.kind ?? 'note').toUpperCase();
      const title = String(node.attrs?.title ?? '').trim();
      const header = title ? `> [!${kind}] ${title}` : `> [!${kind}]`;
      const inner = (node.content ?? []).map((c) => serializeBlock(c)).join('\n\n').trimEnd();
      if (!inner) return header;
      const bodyLines = inner
        .split('\n')
        .map((l) => (l ? `> ${l}` : '>'))
        .join('\n');
      return `${header}\n${bodyLines}`;
    }
    case 'codeBlock': {
      const lang = typeof node.attrs?.language === 'string' ? node.attrs.language.trim() : '';
      const code = (node.content ?? []).map((c) => c.text ?? '').join('');
      const runs = code.match(/`{3,}/g);
      const fenceLen = runs ? Math.max(3, ...runs.map((r) => r.length + 1)) : 3;
      const fence = '`'.repeat(fenceLen);
      return `${fence}${lang}\n${code}\n${fence}`;
    }
    case 'horizontalRule':
      return '---';
    case 'table':
      return serializeTable(node);
    case 'noteWhiteboard':
    case 'noteImage':
      return formatImageMarkdown(node.attrs);
    case 'noteEmbed':
    case 'noteMediaEmbed': {
      const target = String(node.attrs?.target ?? '').trim();
      const alias = String(node.attrs?.alias ?? '').trim();
      if (!target) return '';
      return alias && alias !== target ? `![[${target}|${alias}]]` : `![[${target}]]`;
    }
    case 'noteMermaid': {
      const code = String(node.attrs?.code ?? '').trimEnd();
      return `\`\`\`mermaid\n${code}\n\`\`\``;
    }
    case 'noteQuery': {
      const q = String(node.attrs?.query ?? '').trimEnd();
      const runs = q.match(/`{3,}/g);
      const fenceLen = runs ? Math.max(3, ...runs.map((r) => r.length + 1)) : 3;
      const fence = '`'.repeat(fenceLen);
      return `${fence}query\n${q}\n${fence}`;
    }
    case 'noteMath': {
      const tex = String(node.attrs?.tex ?? '').trim();
      return `$$\n${tex}\n$$`;
    }
    default:
      return serializeInline(node.content);
  }
}

/** Serialize a Tiptap/ProseMirror JSON document back into clean, canonical Obsidian-compatible Markdown. */
export function tiptapDocToMarkdown(doc: MdNode): string {
  const blocks = doc.content ?? [];
  if (blocks.length === 0) return '';
  if (blocks.length === 1 && blocks[0].type === 'paragraph' && (!blocks[0].content || blocks[0].content.length === 0)) {
    return '';
  }
  const parts: string[] = [];
  for (let i = 0; i < blocks.length; i++) {
    const b = blocks[i];
    // Use `***` for a leading horizontal rule so Markdown/Obsidian parsers never confuse it with YAML frontmatter `---`
    const s = i === 0 && b.type === 'horizontalRule' ? '***' : serializeBlock(b);
    if (s !== '') parts.push(s);
  }
  // Join non-empty blocks with blank lines without globally collapsing intentional blank lines inside fenced code blocks
  const md = parts.join('\n\n');
  return md.endsWith('\n') ? md : `${md}\n`;
}
