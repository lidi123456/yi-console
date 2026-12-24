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
function preprocessDisplayMath(md: string): string {
  const lines = md.replace(/\r\n/g, '\n').split('\n');
  const out: string[] = [];
  let inFence = false;
  let fenceChar = '';
  let fenceLen = 0;

  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    const trimmed = line.trim();

    if (!inFence) {
      const openFence = /^(`{3,}|~{3,})/.exec(trimmed);
      if (openFence) {
        inFence = true;
        fenceChar = openFence[1][0];
        fenceLen = openFence[1].length;
        out.push(line);
        i++;
        continue;
      }
      // Single-line `$$ expr $$`
      const singleMath = /^\$\$(.+?)\$\$$/.exec(trimmed);
      if (singleMath && singleMath[1].trim()) {
        out.push(`\`\`\`${MATH_FENCE_LANG}`);
        out.push(singleMath[1].trim());
        out.push('```');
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
          for (let k = i + 1; k < end; k++) out.push(lines[k]);
          out.push('```');
          i = end + 1;
          continue;
        }
      }
      out.push(line);
      i++;
    } else {
      const closeRe = new RegExp(`^\\s*${fenceChar}{${fenceLen},}\\s*$`);
      if (closeRe.test(line)) {
        inFence = false;
      }
      out.push(line);
      i++;
    }
  }
  return out.join('\n');
}

type InlinePiece =
  | { kind: 'inline'; node: MdNode }
  | { kind: 'block'; node: MdNode };

function pushTextWithWikilinks(raw: string, marks: MdMark[], out: InlinePiece[]) {
  if (!raw) return;
  const re = /!\[\[([^\]|]+?\.(?:png|jpe?g|gif|webp))(?:\|([^\]]*))?\]\]|\[\[([^\]|]+?)(?:\|([^\]]*))?\]\]|==([^=\n]+?)==/gi;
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
      const src = m[1].trim();
      const alt = (m[2] ?? '').trim();
      out.push({
        kind: 'block',
        node: {
          type: isExcalidrawPath(src) ? 'noteWhiteboard' : 'noteImage',
          attrs: { src, alt, wiki: true },
        },
      });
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
        const alt = unescapeHtmlEntities(t.text ?? '');
        if (src) {
          out.push({
            kind: 'block',
            node: {
              type: isExcalidrawPath(src) ? 'noteWhiteboard' : 'noteImage',
              attrs: { src, alt, wiki: false },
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

/** Only keep inline nodes (used inside headings & table cells where block embeds cannot nest). */
function piecesToInline(pieces: InlinePiece[]): MdNode[] {
  const out: MdNode[] = [];
  for (const p of pieces) {
    if (p.kind === 'inline') {
      out.push(p.node);
    } else if (p.node.type === 'noteImage' || p.node.type === 'noteWhiteboard') {
      const src = String(p.node.attrs?.src ?? '');
      const alt = String(p.node.attrs?.alt ?? '');
      const wiki = Boolean(p.node.attrs?.wiki);
      out.push({ type: 'text', text: wiki ? `![[${src}]]` : `![${alt}](${src})` });
    }
  }
  return out;
}

function walkBlockTokens(tokens: Token[] | undefined): MdNode[] {
  if (!tokens) return [];
  const blocks: MdNode[] = [];

  for (const tok of tokens) {
    switch (tok.type) {
      case 'space':
        break;
      case 'heading': {
        const t = tok as Tokens.Heading;
        const pieces: InlinePiece[] = [];
        walkInlineTokens(t.tokens, [], pieces);
        const content = piecesToInline(pieces);
        blocks.push({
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
          blocks.push(...produced);
        } else {
          blocks.push({ type: 'paragraph' });
        }
        break;
      }
      case 'code': {
        const t = tok as Tokens.Code;
        const lang = (t.lang ?? '').trim();
        if (lang === MATH_FENCE_LANG) {
          blocks.push({ type: 'noteMath', attrs: { tex: t.text } });
        } else if (lang.toLowerCase() === 'mermaid') {
          blocks.push({ type: 'noteMermaid', attrs: { code: t.text } });
        } else {
          blocks.push({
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
            ? walkBlockTokens(marked.lexer(preprocessDisplayMath(restMd), { gfm: true, breaks: false }))
            : [];
          blocks.push({
            type: 'noteCallout',
            attrs: { kind, title },
            content: inner.length ? inner : [{ type: 'paragraph' }],
          });
          break;
        }
        const inner = walkBlockTokens(t.tokens);
        blocks.push({
          type: 'blockquote',
          content: inner.length ? inner : [{ type: 'paragraph' }],
        });
        break;
      }
      case 'hr': {
        blocks.push({ type: 'horizontalRule' });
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

        const flushRun = () => {
          if (runItems.length === 0 || runIsTask === null) return;
          if (runIsTask) {
            blocks.push({ type: 'taskList', content: runItems });
          } else if (t.ordered) {
            const start = baseStart + runStartOffset;
            blocks.push({ type: 'orderedList', attrs: { start }, content: runItems });
          } else {
            blocks.push({ type: 'bulletList', content: runItems });
          }
          runItems = [];
        };

        t.items.forEach((it, idx) => {
          const isTaskItem = Boolean(it.task);
          if (runIsTask !== null && runIsTask !== isTaskItem) {
            flushRun();
          }
          if (runItems.length === 0) {
            runIsTask = isTaskItem;
            runStartOffset = idx;
          }
          const itemBlocks: MdNode[] = [];
          for (const sub of it.tokens ?? []) {
            if (sub.type === 'text') {
              const st = sub as Tokens.Text;
              const pieces: InlinePiece[] = [];
              if (st.tokens && st.tokens.length > 0) {
                walkInlineTokens(st.tokens, [], pieces);
              } else {
                pushTextWithWikilinks(unescapeHtmlEntities(st.text), [], pieces);
              }
              const subBlocks = piecesToBlocks(pieces);
              if (subBlocks.length > 0) itemBlocks.push(...subBlocks);
              else itemBlocks.push({ type: 'paragraph' });
            } else {
              itemBlocks.push(...walkBlockTokens([sub]));
            }
          }
          // ProseMirror listItem / taskItem requires first child to be a paragraph
          if (itemBlocks.length === 0 || itemBlocks[0].type !== 'paragraph') {
            itemBlocks.unshift({ type: 'paragraph' });
          }
          if (isTaskItem) {
            runItems.push({
              type: 'taskItem',
              attrs: { checked: Boolean(it.checked) },
              content: itemBlocks,
            });
          } else {
            runItems.push({
              type: 'listItem',
              content: itemBlocks,
            });
          }
        });
        flushRun();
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
        blocks.push({ type: 'table', content: rows });
        break;
      }
      case 'html': {
        const t = tok as Tokens.HTML;
        const text = t.raw.replace(/\r?\n$/, '');
        if (text.trim()) {
          blocks.push({ type: 'paragraph', content: [{ type: 'text', text }] });
        }
        break;
      }
      default: {
        const raw = 'raw' in tok && typeof tok.raw === 'string' ? tok.raw.trim() : '';
        if (raw) {
          blocks.push({ type: 'paragraph', content: [{ type: 'text', text: raw }] });
        }
        break;
      }
    }
  }

  return blocks;
}

/** Parse a Markdown body (without YAML frontmatter) into a Tiptap/ProseMirror JSON document. */
export function markdownToTiptapDoc(markdown: string): MdNode {
  const cleaned = preprocessDisplayMath(markdown);
  const tokens = marked.lexer(cleaned, { gfm: true, breaks: false });
  const content = walkBlockTokens(tokens);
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
      const parts = (cell.content ?? []).map((p) => serializeInline(p.content, true));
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
    case 'noteImage': {
      const src = String(node.attrs?.src ?? '').trim();
      const alt = String(node.attrs?.alt ?? '');
      const wiki = Boolean(node.attrs?.wiki);
      if (!src) return '';
      return wiki ? `![[${src}]]` : `![${alt}](${src})`;
    }
    case 'noteMermaid': {
      const code = String(node.attrs?.code ?? '').trimEnd();
      return `\`\`\`mermaid\n${code}\n\`\`\``;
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
