// Pure search and replace engine for Yi Console Notes (WYSIWYG ProseMirror + Read mode).
// Kept DOM-free and framework-free so matching, whole-word boundaries, regex expansion,
// and ProseMirror block-offset mapping can be thoroughly unit-tested in Node.

export const NOTE_SEARCH_MAX_MATCHES = 2000;

export interface NoteFindQuery {
  search: string;
  replace: string;
  caseSensitive: boolean;
  wholeWord: boolean;
  regexp: boolean;
}

export interface RegexMatchContext {
  fullText: string;
  index: number;
  captures: Array<string | undefined>;
  namedGroups?: Record<string, string | undefined>;
}

export interface NoteFindMatch {
  from: number;
  to: number;
  /** Editable document text vs embedded diagram/formula card (cards are located but not auto-replaced). */
  kind: 'text' | 'card';
  cardKind?: 'mermaid' | 'math';
  /** Original full-context regex match snapshot so lookahead/lookbehind & capture groups work during Replace. */
  matchContext?: RegexMatchContext;
}

export interface NoteFindState {
  total: number;
  /** 0-based active match index, or -1 when there is no active match. */
  current: number;
  /** Count of editable text matches eligible for Replace / Replace all. */
  replaceable: number;
  capped: boolean;
  invalidRegex: boolean;
}

export const EMPTY_FIND_STATE: NoteFindState = {
  total: 0,
  current: -1,
  replaceable: 0,
  capped: false,
  invalidRegex: false,
};

const WORD_CHAR_RE = /[A-Za-z0-9_\u00C0-\u024F]/;

function isWordChar(ch: string | undefined): boolean {
  return Boolean(ch && WORD_CHAR_RE.test(ch));
}

function escapeRegexLiteral(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function passesWholeWord(text: string, start: number, end: number): boolean {
  if (start >= end) return false;
  const first = text[start];
  const last = text[end - 1];
  if (isWordChar(first) && start > 0 && isWordChar(text[start - 1])) return false;
  if (isWordChar(last) && end < text.length && isWordChar(text[end])) return false;
  return true;
}

/** Compile a reusable global RegExp for the search query. Returns `{ invalid: true }` on bad regexp syntax. */
export function compileNoteFindRegex(q: NoteFindQuery): { regex: RegExp | null; invalid: boolean } {
  if (!q.search) return { regex: null, invalid: false };
  const flags = q.caseSensitive ? 'gu' : 'giu';
  const pattern = q.regexp ? q.search : escapeRegexLiteral(q.search);
  try {
    return { regex: new RegExp(pattern, flags), invalid: false };
  } catch {
    // Fallback without 'u' flag for legacy regex syntax (e.g. redundant escapes like `\/` or `\-`)
    try {
      return { regex: new RegExp(pattern, q.caseSensitive ? 'g' : 'gi'), invalid: false };
    } catch {
      return { regex: null, invalid: true };
    }
  }
}

export interface StringMatchSpan {
  start: number;
  end: number;
  matchContext?: RegexMatchContext;
}

/** Find all non-empty matches in a plain string, guarding against zero-length regex loops and match caps. */
export function findMatchesInString(
  text: string,
  q: NoteFindQuery,
  maxMatches = NOTE_SEARCH_MAX_MATCHES,
): { matches: StringMatchSpan[]; capped: boolean; invalid: boolean } {
  const { regex, invalid } = compileNoteFindRegex(q);
  if (invalid) return { matches: [], capped: false, invalid: true };
  if (!regex || !text) return { matches: [], capped: false, invalid: false };

  const matches: StringMatchSpan[] = [];
  let capped = false;
  regex.lastIndex = 0;

  let m: RegExpExecArray | null;
  while ((m = regex.exec(text)) !== null) {
    const start = m.index;
    const end = start + m[0].length;
    if (end === start) {
      // Avoid infinite loop on zero-width regex matches (e.g. `^`, `$`, `a*`)
      if (regex.lastIndex >= text.length) break;
      regex.lastIndex += 1;
      continue;
    }
    if (!q.wholeWord || passesWholeWord(text, start, end)) {
      if (matches.length >= maxMatches) {
        capped = true;
        break;
      }
      if (q.regexp) {
        matches.push({
          start,
          end,
          matchContext: {
            fullText: text,
            index: start,
            captures: Array.from(m),
            namedGroups: m.groups ? { ...m.groups } : undefined,
          },
        });
      } else {
        matches.push({ start, end });
      }
    }
  }
  return { matches, capped, invalid: false };
}

/** Expand standard backslash escapes (`\n`, `\t`, `\\`) in regex replacement strings. */
function unescapeRegexReplacement(rep: string): string {
  return rep.replace(/\\([nt\\])/g, (_all, ch: string) => (ch === 'n' ? '\n' : ch === 't' ? '\t' : '\\'));
}

/** Expand ECMAScript replacement tokens (`$$`, `$&`, `` $` ``, `$'`, `$1`..`$99`, `$<name>`) from a captured match. */
function expandRegexReplacement(template: string, ctx: RegexMatchContext): string {
  const matched = ctx.captures[0] ?? '';
  const maxGroup = ctx.captures.length - 1;
  return template.replace(/\$(?:\$|&|`|'|(\d{1,2})|<([^>]+)>)/g, (tok, digits?: string, groupName?: string) => {
    if (tok === '$$') return '$';
    if (tok === '$&') return matched;
    if (tok === '$`') return ctx.fullText.slice(0, ctx.index);
    if (tok === "$'") return ctx.fullText.slice(ctx.index + matched.length);
    if (groupName !== undefined) {
      if (ctx.namedGroups && Object.prototype.hasOwnProperty.call(ctx.namedGroups, groupName)) {
        return ctx.namedGroups[groupName] ?? '';
      }
      return tok;
    }
    if (digits !== undefined) {
      const n = Number(digits);
      if (n >= 1 && n <= maxGroup) {
        return ctx.captures[n] ?? '';
      }
      if (digits.length === 2) {
        const first = Number(digits[0]);
        if (first >= 1 && first <= maxGroup) {
          return `${ctx.captures[first] ?? ''}${digits[1]}`;
        }
      }
      return tok;
    }
    return tok;
  });
}

/** Compute the replacement text for a single matched substring (literal unless regexp mode is enabled). */
export function computeNoteReplacement(
  matchedText: string,
  q: NoteFindQuery,
  matchContext?: RegexMatchContext,
): string {
  if (!q.regexp) return q.replace;
  const expandedTemplate = unescapeRegexReplacement(q.replace);
  if (matchContext) {
    return expandRegexReplacement(expandedTemplate, matchContext);
  }
  const { regex } = compileNoteFindRegex(q);
  if (!regex) return q.replace;
  const singleFlags = regex.flags.replace('g', '');
  try {
    const single = new RegExp(regex.source, singleFlags);
    return matchedText.replace(single, expandedTemplate);
  } catch {
    return q.replace;
  }
}

/** Minimal ProseMirror-like Node interface so `findMatchesInDoc` runs in both Tiptap and plain Node unit tests. */
export interface SearchableDocNode {
  type: { name: string };
  isText?: boolean;
  isTextblock?: boolean;
  text?: string | null;
  nodeSize: number;
  attrs?: Record<string, unknown>;
  descendants: (f: (node: SearchableDocNode, pos: number) => boolean | void) => void;
}

interface TextRun {
  /** Character start index inside the concatenated textblock string */
  strStart: number;
  /** ProseMirror document start position of this text leaf */
  docStart: number;
  len: number;
}

/**
 * Search a ProseMirror document in reading order:
 * - Concatenates text runs per textblock so matches spanning inline marks (bold/italic/code/links) are found.
 * - Inspects `noteMermaid` (`attrs.code`) and `noteMath` (`attrs.tex`) atom cards so users can locate diagram/formula hits.
 */
export function findMatchesInDoc(
  doc: SearchableDocNode,
  q: NoteFindQuery,
  maxMatches = NOTE_SEARCH_MAX_MATCHES,
): { matches: NoteFindMatch[]; capped: boolean; invalid: boolean } {
  const { regex, invalid } = compileNoteFindRegex(q);
  if (invalid) return { matches: [], capped: false, invalid: true };
  if (!regex) return { matches: [], capped: false, invalid: false };

  const matches: NoteFindMatch[] = [];
  let capped = false;

  doc.descendants((node, pos) => {
    if (capped) return false;

    if (node.type.name === 'noteMermaid' || node.type.name === 'noteMath') {
      const src =
        node.type.name === 'noteMermaid' ? String(node.attrs?.code ?? '') : String(node.attrs?.tex ?? '');
      if (src) {
        const hit = findMatchesInString(src, q, 1);
        if (hit.matches.length > 0) {
          if (matches.length >= maxMatches) {
            capped = true;
            return false;
          }
          matches.push({
            from: pos,
            to: pos + node.nodeSize,
            kind: 'card',
            cardKind: node.type.name === 'noteMermaid' ? 'mermaid' : 'math',
          });
        }
      }
      return false;
    }

    if (!node.isTextblock) return;

    interface TextSegment {
      text: string;
      runs: TextRun[];
    }
    const segments: TextSegment[] = [];
    let curSeg: TextSegment | null = null;
    const flushSeg = () => {
      if (curSeg && curSeg.text.length > 0) segments.push(curSeg);
      curSeg = null;
    };
    const blockContentStart = pos + 1;

    node.descendants((child, relPos) => {
      if (child.isText && child.text) {
        if (!curSeg) curSeg = { text: '', runs: [] };
        curSeg.runs.push({
          strStart: curSeg.text.length,
          docStart: blockContentStart + relPos,
          len: child.text.length,
        });
        curSeg.text += child.text;
      } else {
        // Split text segments at inline atom nodes (e.g. noteWikilink, hardBreak) so matches and replacements never span across and destroy them.
        flushSeg();
      }
      return false;
    });
    flushSeg();

    if (!segments.length) return false;

    for (const seg of segments) {
      if (capped) break;
      const remaining = maxMatches - matches.length;
      const found = findMatchesInString(seg.text, q, remaining);
      if (found.capped) capped = true;

      const mapOffset = (strIdx: number, isEnd: boolean): number | null => {
        for (const r of seg.runs) {
          if (isEnd ? strIdx > r.strStart && strIdx <= r.strStart + r.len : strIdx >= r.strStart && strIdx < r.strStart + r.len) {
            return r.docStart + (strIdx - r.strStart);
          }
        }
        return null;
      };

      for (const span of found.matches) {
        const from = mapOffset(span.start, false);
        const to = mapOffset(span.end, true);
        if (from !== null && to !== null && to > from) {
          matches.push(
            span.matchContext
              ? { from, to, kind: 'text', matchContext: span.matchContext }
              : { from, to, kind: 'text' },
          );
        }
      }
    }
    return false;
  });

  return { matches, capped, invalid: false };
}

/** Pick the first match at or after `anchorPos`, wrapping to index 0 if none follow. */
export function pickNearestMatchIndex(matches: readonly { from: number; to: number }[], anchorPos: number): number {
  if (!matches.length) return -1;
  let lo = 0;
  let hi = matches.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (matches[mid].from < anchorPos) lo = mid + 1;
    else hi = mid;
  }
  return lo < matches.length ? lo : 0;
}

export interface NoteHeadingItem {
  /** 0-based heading index in body order (matches ProseMirror / Read DOM heading order) */
  index: number;
  level: number;
  text: string;
  /** 1-based line number within `body` */
  line: number;
}

function stripInlineMarkdown(raw: string): string {
  return raw
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/\[\[([^\]|]+)\|([^\]]+)\]\]/g, '$2')
    .replace(/\[\[([^\]]+)\]\]/g, '$1')
    .replace(/`([^`]+)`/g, '$1')
    .replace(/(\*\*|__|~~|\*|_)/g, '')
    .trim();
}

/** Extract ATX headings from note body Markdown while skipping fenced code blocks. */
export function extractNoteHeadings(body: string): NoteHeadingItem[] {
  if (!body) return [];
  const lines = body.split(/\r?\n/);
  const out: NoteHeadingItem[] = [];
  let inFence = false;
  let fenceChar = '`';
  let fenceLen = 0;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    const trimmed = line.trimStart();
    if (!inFence) {
      const fm = /^(`{3,}|~{3,})/.exec(trimmed);
      if (fm) {
        inFence = true;
        fenceChar = fm[1][0];
        fenceLen = fm[1].length;
        continue;
      }
    } else {
      const closeRe = new RegExp(`^${fenceChar}{${fenceLen},}\\s*$`);
      if (closeRe.test(trimmed)) {
        inFence = false;
      }
      continue;
    }

    const hm = /^(#{1,6})\s+(.+?)\s*#*\s*$/.exec(trimmed);
    if (hm) {
      const clean = stripInlineMarkdown(hm[2]);
      if (clean) {
        out.push({
          index: out.length,
          level: hm[1].length,
          text: clean,
          line: i + 1,
        });
      }
    }
  }
  return out;
}

export interface SearchHighlightPart {
  text: string;
  hit: boolean;
}

/** Split `text` into highlighted and plain spans matching whitespace-separated query tokens (case-insensitive). */
export function highlightSearchMatches(text: string, query: string): SearchHighlightPart[] {
  const clean = query.trim();
  if (!text || !clean) return text ? [{ text, hit: false }] : [];
  const rawTerms = Array.from(
    new Set(
      [clean, ...clean.split(/\s+/).filter((s) => s.length >= 1)].sort((a, b) => b.length - a.length),
    ),
  );
  if (rawTerms.length === 0) return [{ text, hit: false }];
  const re = new RegExp(`(${rawTerms.map(escapeRegexLiteral).join('|')})`, 'gi');
  const out: SearchHighlightPart[] = [];
  let last = 0;
  let m: RegExpExecArray | null;
  while ((m = re.exec(text)) !== null) {
    if (m[0].length === 0) {
      re.lastIndex += 1;
      continue;
    }
    if (m.index > last) out.push({ text: text.slice(last, m.index), hit: false });
    out.push({ text: m[0], hit: true });
    last = m.index + m[0].length;
  }
  if (last < text.length) out.push({ text: text.slice(last), hit: false });
  return out.length > 0 ? out : [{ text, hit: false }];
}
