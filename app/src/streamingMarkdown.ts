// Block-level incremental streaming Markdown cache for `ChatMarkdown`.
// Eliminates O(M^2) full-document re-parsing during live streaming by freezing verified
// top-level Markdown prefix blocks once separated from the active mutable tail, rebasing
// math/diagram/embed slot indices onto a unified session marker, and automatically bailing
// out to single-pass rendering whenever reference-link definitions, footnotes, ambiguous
// HTML/math/list-continuation constructs, or non-monotonic edits could retroactively affect
// earlier blocks or invert block delimiter parity.
//
// Kept free of React, DOM-at-import-time, i18n, and JS regex lookbehinds (macOS 13.0 WebKit
// and Node 22/24 native TypeScript type-stripping compatible).

import type { EmbedSpec } from './embedMarkdown.ts';
import type { MathItem } from './mathMarkdown.ts';
import type { DiagramMarkdownResult } from './util.ts';

export type StreamingMarkdownChunkParser = (
  src: string,
  opts?: { cache?: boolean; embeds?: boolean; streaming?: boolean },
) => DiagramMarkdownResult;

export interface StreamingMarkdownRenderOptions {
  embeds?: boolean;
}

export interface OpenFenceState {
  readonly char: '`' | '~';
  readonly len: number;
}

export interface StreamingMarkdownBlockScan {
  readonly splitPoints: readonly number[];
  readonly hasUnsafeConstruct: boolean;
  readonly openFence: OpenFenceState | null;
  readonly inMathBlock: boolean;
  readonly inList: boolean;
}

export interface StreamingMarkdownStats {
  readonly frozenOffset: number;
  readonly frozenChunkCount: number;
  readonly bailedOut: boolean;
  readonly tailLength: number;
}

interface ScannerState {
  scannedOffset: number;
  openFence: OpenFenceState | null;
  inMathBlock: boolean;
  mathBlockHasBody: boolean;
  inList: boolean;
  hasContent: boolean;
  pendingBlankLine: boolean;
  hasUnsafeConstruct: boolean;
  splitPoints: number[];
}

interface FrozenChunk {
  readonly raw: DiagramMarkdownResult;
  readonly mathOffset: number;
  readonly diagramOffset: number;
  readonly embedOffsets: Readonly<Record<string, number>>;
  readonly frag: DocumentFragment | null;
  rebasedHtml: string | null;
}

const EMPTY_MATHS: readonly MathItem[] = Object.freeze([]);
const EMPTY_DIAGRAMS: readonly { readonly source: string; readonly closed: boolean }[] = Object.freeze([]);
const EMPTY_EMBEDS: readonly EmbedSpec[] = Object.freeze([]);

function createScannerState(): ScannerState {
  return {
    scannedOffset: 0,
    openFence: null,
    inMathBlock: false,
    mathBlockHasBody: false,
    inList: false,
    hasContent: false,
    pendingBlankLine: false,
    hasUnsafeConstruct: false,
    splitPoints: [],
  };
}

function generateFallbackMarker(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.getRandomValues === 'function') {
    const buf = new Uint32Array(4);
    crypto.getRandomValues(buf);
    return `yi-${Array.from(buf, (n) => n.toString(16)).join('')}`;
  }
  return `yi-s-${Math.random().toString(36).slice(2)}${Date.now().toString(36)}`;
}

function escapeRegExp(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function escapeAttrSelector(s: string): string {
  return s.replace(/\\/g, '\\\\').replace(/"/g, '\\"');
}

function isBlankLine(line: string): boolean {
  for (let i = 0; i < line.length; i++) {
    const c = line.charCodeAt(i);
    if (c !== 32 && c !== 9) return false;
  }
  return true;
}

/** Match CommonMark §4.1 thematic break (up to 3 leading spaces, 3+ matching `-`, `*`, or `_` with optional spaces/tabs). */
function isThematicBreakLine(line: string): boolean {
  let i = 0;
  while (i < line.length && i < 3 && line[i] === ' ') i++;
  const ch = line[i];
  if (ch !== '-' && ch !== '*' && ch !== '_') return false;
  let count = 0;
  while (i < line.length) {
    if (line[i] === ch) {
      count++;
    } else if (line[i] !== ' ' && line[i] !== '\t') {
      return false;
    }
    i++;
  }
  return count >= 3;
}

/** Match CommonMark §4.5 opening fenced code block (up to 3 leading spaces, 3+ backticks or tildes). */
function matchOpeningFence(line: string): OpenFenceState | null {
  let i = 0;
  while (i < line.length && i < 3 && line[i] === ' ') i++;
  const ch = line[i];
  if (ch !== '`' && ch !== '~') return null;
  let count = 0;
  while (i < line.length && line[i] === ch) {
    count++;
    i++;
  }
  if (count < 3) return null;
  // Backtick fence info strings cannot contain backticks (distinguishes inline code spans from fences)
  if (ch === '`' && line.indexOf('`', i) >= 0) return null;
  return { char: ch, len: count };
}

/** Match CommonMark §4.5 closing code fence (up to 3 leading spaces, exact char, >= opening length, trailing whitespace only). */
function isClosingFenceLine(line: string, char: '`' | '~', minLen: number): boolean {
  let i = 0;
  while (i < line.length && i < 3 && line[i] === ' ') i++;
  let count = 0;
  while (i < line.length && line[i] === char) {
    count++;
    i++;
  }
  if (count < minLen) return false;
  while (i < line.length && (line[i] === ' ' || line[i] === '\t')) i++;
  return i === line.length;
}

/** Scan a single line for an unescaped `$$` delimiter (mirrors `mathMarkdown.ts` `findClosingDoubleDollar`). */
function findUnescapedDoubleDollar(line: string, start: number): number {
  for (let i = start; i < line.length - 1; i++) {
    if (line[i] === '\\') {
      i++;
      continue;
    }
    if (line[i] === '$' && line[i + 1] === '$') return i;
  }
  return -1;
}

/**
 * Classify a line starting with `^ {0,3}\$\$`:
 * - `'none'`: not a multi-line `$$` opener (no opening `$$` or already closes on the same line)
 * - `'clean'`: standalone `$$` opener (`^ {0,3}\$\$[ \t]*$`) eligible for incremental math-block tracking
 * - `'ambiguous'`: `$$` followed by non-whitespace prose/body on the same line without a closing `$$`
 *   (e.g. `$$ is the shell PID`), which may backtrack in `mathMarkdown.ts` and therefore triggers bailout
 */
function classifyMathOpener(line: string): 'none' | 'clean' | 'ambiguous' {
  let i = 0;
  while (i < line.length && i < 3 && line[i] === ' ') i++;
  if (line[i] !== '$' || line[i + 1] !== '$') return 'none';
  if (findUnescapedDoubleDollar(line, i + 2) >= 0) return 'none';
  return isBlankLine(line.slice(i + 2)) ? 'clean' : 'ambiguous';
}

/** True when a line opens a multi-line `$$` block (either clean or ambiguous) without closing on the same line. */
function opensMultilineMathBlock(line: string): boolean {
  return classifyMathOpener(line) !== 'none';
}

/**
 * True when a line starts an unclosed CommonMark §4.6 Type 1/2/5 HTML block (`<pre>`, `<script>`,
 * `<style>`, `<textarea>`, `<!--`, `<![CDATA[`). Because `renderDiagramMarkdown` disables raw HTML
 * via `createNoRawHtmlExtension()` while raw CommonMark parsers enter an HTML block, immediately
 * bailing out on unclosed Type 1/2/5 openers is sound for both and prevents fence-parity inversion.
 */
function hasUnclosedHtmlBlockOpener(line: string): boolean {
  let i = 0;
  while (i < line.length && i < 3 && line[i] === ' ') i++;
  if (line[i] !== '<') return false;
  const rest = line.slice(i);
  if (rest.startsWith('<!--')) {
    return !rest.includes('-->');
  }
  if (rest.startsWith('<![CDATA[')) {
    return !rest.includes(']]>');
  }
  const m = /^<(pre|script|style|textarea)(?:[ \t>]|$)/i.exec(rest);
  if (!m) return false;
  const tag = m[1].toLowerCase();
  if (tag === 'pre') return !/<\/pre>/i.test(rest);
  if (tag === 'script') return !/<\/script>/i.test(rest);
  if (tag === 'style') return !/<\/style>/i.test(rest);
  return !/<\/textarea>/i.test(rest);
}

/** Strip leading CommonMark blockquote markers (`>`) while preserving remaining indentation. */
function stripBlockquotePrefixes(line: string): string {
  let s = line;
  while (true) {
    const bq = /^ {0,3}>[ \t]?/.exec(s);
    if (!bq) break;
    s = s.slice(bq[0].length);
  }
  return s;
}

/** True when `line` (directly or inside blockquotes) begins an unordered or ordered list item. */
function isListStartLine(line: string): boolean {
  const s = stripBlockquotePrefixes(line);
  if (!s || isThematicBreakLine(s)) return false;
  return /^ {0,3}(?:[-*+]|\d{1,9}[.)])(?:[ \t]|$)/.test(s);
}

/** Strip leading CommonMark blockquote (`>`) and list markers (`- `, `1. `) to detect nested ref defs or inline fences. */
function stripContainerPrefixes(line: string): { rest: string; strippedList: boolean } {
  let s = line;
  let strippedList = false;
  while (true) {
    const bq = /^ {0,3}>[ \t]?/.exec(s);
    if (bq) {
      s = s.slice(bq[0].length);
      continue;
    }
    if (!isThematicBreakLine(s)) {
      const list = /^ {0,3}(?:[-*+]|\d{1,9}[.)])[ \t]+/.exec(s);
      if (list) {
        s = s.slice(list[0].length);
        strippedList = true;
        continue;
      }
    }
    break;
  }
  return { rest: s, strippedList };
}

/**
 * True when a line outside code fences could retroactively resolve earlier links or footnotes
 * (including backslash-escaped brackets such as `[a\]b]: url`), or opens a multi-line fence/math
 * block directly on a list-marker line.
 */
function lineHasUnsafeConstruct(line: string): boolean {
  const { rest, strippedList } = stripContainerPrefixes(line);
  // Disjoint escape/non-escape branches avoid exponential backtracking while matching `[a\]b]: url` and `[^fn]: ...`
  if (/^ {0,3}\[(?:\\[^\r\n]|[^\\\]\r\n])+\]:/.test(rest)) return true;
  // Closing line of a multi-line link reference label (`[multi\nline]: url`)
  if (/^ {0,3}(?:\\[^\r\n]|[^\\[\r\n])*\]:(?:[ \t]*\S|[ \t]*$)/.test(rest)) return true;
  // List-marker line opening a multi-line code fence (`- ```js`), display math (`- $$`), or unclosed HTML block
  if (
    strippedList &&
    (matchOpeningFence(rest) !== null || opensMultilineMathBlock(rest) || hasUnclosedHtmlBlockOpener(rest))
  ) {
    return true;
  }
  return false;
}

/**
 * CommonMark §5.2 shifts the 0..3 leading-space window inside list items by the list marker width
 * (e.g. 2 spaces for `- `, 4 spaces for `10. `). While inside a list, bail out whenever an indented
 * continuation line opens a code fence, multi-line display math, unclosed HTML block, or ref-def so
 * list-relative indentation cannot invert fence/math parity or hide 4+ space indented ref-defs.
 */
function listContinuationHasUnsafeConstruct(line: string): boolean {
  const afterBq = stripBlockquotePrefixes(line);
  const isIndented =
    line[0] === ' ' ||
    line[0] === '\t' ||
    (afterBq.length > 0 && (afterBq[0] === ' ' || afterBq[0] === '\t'));
  if (!isIndented) return false;
  const trimmed = stripBlockquotePrefixes(line.trimStart()).trimStart();
  if (!trimmed) return false;
  return (
    lineHasUnsafeConstruct(trimmed) ||
    matchOpeningFence(trimmed) !== null ||
    opensMultilineMathBlock(trimmed) ||
    hasUnclosedHtmlBlockOpener(trimmed)
  );
}

/**
 * True when `line` (immediately following at least one top-level blank line outside fences
 * and display math) safely begins an independent top-level Markdown block.
 */
function isSafeSplitStartLine(line: string): boolean {
  if (!line) return false;
  const first = line[0];
  // Strictly column 0: never split indented code blocks, loose list continuations, nested lists, or indented fences
  if (first === ' ' || first === '\t') return false;
  // Blockquotes
  if (first === '>') return false;
  // Leading-pipe GFM table rows
  if (first === '|') return false;
  // Unordered list markers (`- `, `* `, `+ `, or bare marker)
  if ((first === '-' || first === '*' || first === '+') && (line.length === 1 || line[1] === ' ' || line[1] === '\t')) {
    return false;
  }
  // Ordered list markers (`1. `, `2) `, up to 9 digits per CommonMark)
  if (first >= '0' && first <= '9' && /^\d{1,9}[.)](?:[ \t]|$)/.test(line)) {
    return false;
  }
  // Setext heading underlines (`===`, `---`) and thematic breaks (`---`, `***`, `___`, `- - -`)
  if (first === '=' && /^=+[ \t]*$/.test(line)) return false;
  if (
    (first === '-' || first === '*' || first === '_') &&
    (/^(?:-+|\*+|_+)[ \t]*$/.test(line) || isThematicBreakLine(line))
  ) {
    return false;
  }
  // Pipe-less GFM table delimiter rows (`--- | ---`, `:--- | ---:`)
  if ((first === ':' || first === '-') && /^:?-{1,}:?[ \t]*\|/.test(line)) {
    return false;
  }
  return true;
}

function processCompleteLine(state: ScannerState, rawLine: string, lineStart: number): void {
  const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine;

  if (state.openFence !== null) {
    if (isClosingFenceLine(line, state.openFence.char, state.openFence.len)) {
      state.openFence = null;
    }
    state.hasContent = true;
    state.pendingBlankLine = false;
    return;
  }

  if (state.inMathBlock) {
    // `matchBlockMath` in mathMarkdown.ts backtracks when no closing `$$` exists, the body is empty,
    // or non-whitespace follows the closing `$$`. Always check for ref-defs, fences, HTML openers,
    // and backtracking closes so fence/ref-def handling can never desynchronize.
    const trimmed = line.trimStart();
    if (
      !state.hasUnsafeConstruct &&
      (lineHasUnsafeConstruct(line) ||
        (trimmed !== line && lineHasUnsafeConstruct(trimmed)) ||
        matchOpeningFence(trimmed) !== null ||
        hasUnclosedHtmlBlockOpener(trimmed))
    ) {
      state.hasUnsafeConstruct = true;
    }
    const closeIdx = findUnescapedDoubleDollar(line, 0);
    if (closeIdx >= 0) {
      const beforeCloseBlank = isBlankLine(line.slice(0, closeIdx));
      const afterCloseBlank = isBlankLine(line.slice(closeIdx + 2));
      if (!afterCloseBlank || (!state.mathBlockHasBody && beforeCloseBlank)) {
        state.hasUnsafeConstruct = true;
      }
      state.inMathBlock = false;
      state.mathBlockHasBody = false;
    } else if (!isBlankLine(line)) {
      state.mathBlockHasBody = true;
    }
    state.hasContent = true;
    state.pendingBlankLine = false;
    return;
  }

  if (isBlankLine(line)) {
    if (state.hasContent) state.pendingBlankLine = true;
    return;
  }

  const lineStartsList = isListStartLine(line);
  if (state.inList && state.pendingBlankLine && line[0] !== ' ' && line[0] !== '\t' && !lineStartsList) {
    state.inList = false;
  }

  if (!state.hasUnsafeConstruct) {
    if (lineHasUnsafeConstruct(line) || hasUnclosedHtmlBlockOpener(line)) {
      state.hasUnsafeConstruct = true;
    } else if (state.inList && listContinuationHasUnsafeConstruct(line)) {
      state.hasUnsafeConstruct = true;
    }
  }

  if (state.pendingBlankLine) {
    if (isSafeSplitStartLine(line)) {
      state.splitPoints.push(lineStart);
    }
    state.pendingBlankLine = false;
  }

  if (lineStartsList) {
    state.inList = true;
  } else {
    const col0 = line[0] !== ' ' && line[0] !== '\t';
    const fence = matchOpeningFence(line);
    if (fence !== null) {
      if (col0) state.inList = false;
      state.openFence = fence;
    } else {
      const mathOpen = classifyMathOpener(line);
      if (mathOpen === 'clean') {
        if (col0) state.inList = false;
        state.inMathBlock = true;
        state.mathBlockHasBody = false;
      } else if (mathOpen === 'ambiguous') {
        state.hasUnsafeConstruct = true;
      } else if (col0 && line[0] === '#' && /^#{1,6}(?:[ \t]|$)/.test(line)) {
        state.inList = false;
      }
    }
  }

  state.hasContent = true;
}

/** Advance `state` incrementally over all newly completed lines (terminated by `\n`) in `text`. */
function advanceScanner(state: ScannerState, text: string): void {
  let pos = state.scannedOffset;
  while (pos < text.length) {
    const nl = text.indexOf('\n', pos);
    if (nl < 0) break;
    processCompleteLine(state, text.slice(pos, nl), pos);
    pos = nl + 1;
  }
  state.scannedOffset = pos;
}

/** Inspect an incomplete trailing line (without trailing `\n`) for unsafe constructs without mutating `state`. */
function incompleteLineHasUnsafeConstruct(state: ScannerState, incompleteLine: string): boolean {
  if (!incompleteLine) return false;
  // CommonMark fenced code blocks never backtrack and cannot host active reference-link definitions.
  if (state.openFence !== null) return false;
  const line = incompleteLine.endsWith('\r') ? incompleteLine.slice(0, -1) : incompleteLine;
  if (!line || isBlankLine(line)) return false;

  if (state.inMathBlock) {
    const trimmed = line.trimStart();
    return (
      lineHasUnsafeConstruct(line) ||
      (trimmed !== line && lineHasUnsafeConstruct(trimmed)) ||
      matchOpeningFence(trimmed) !== null ||
      hasUnclosedHtmlBlockOpener(trimmed)
    );
  }

  if (lineHasUnsafeConstruct(line) || hasUnclosedHtmlBlockOpener(line)) {
    return true;
  }

  const stillInList =
    state.inList && !(state.pendingBlankLine && line[0] !== ' ' && line[0] !== '\t' && !isListStartLine(line));
  if (stillInList && listContinuationHasUnsafeConstruct(line)) {
    return true;
  }

  return false;
}

/** Scan a full Markdown document for safe top-level streaming split offsets and unsafe constructs. */
export function scanStreamingMarkdownBlocks(text: string): StreamingMarkdownBlockScan {
  const state = createScannerState();
  advanceScanner(state, text);
  const tailUnsafe = !state.hasUnsafeConstruct && incompleteLineHasUnsafeConstruct(state, text.slice(state.scannedOffset));
  return {
    splitPoints: state.splitPoints,
    hasUnsafeConstruct: state.hasUnsafeConstruct || tailUnsafe,
    openFence: state.openFence,
    inMathBlock: state.inMathBlock,
    inList: state.inList,
  };
}

/** True when `text` contains constructs (reference-link definitions, footnotes, ambiguous HTML/math/list blocks) requiring single-pass parsing. */
export function hasUnsafeIncrementalConstructs(text: string): boolean {
  return scanStreamingMarkdownBlocks(text).hasUnsafeConstruct;
}

/** Rebase `data-math`, `data-diagram`, `data-embed` markers and slot/index offsets inside a rendered chunk HTML string. */
export function rebaseChunkHtml(
  html: string,
  oldMarker: string,
  newMarker: string,
  mathOffset: number,
  diagramOffset: number,
  embedSlotOffsets: Readonly<Record<string, number>>,
): string {
  if (!oldMarker || !html.includes(oldMarker)) return html;
  const hasEmbedOffset = Object.values(embedSlotOffsets).some((n) => n > 0);
  if (oldMarker === newMarker && mathOffset === 0 && diagramOffset === 0 && !hasEmbedOffset) {
    return html;
  }
  const tagRe = new RegExp(
    `<(?:div|span)\\b[^>]*\\bdata-(math|diagram|embed)="${escapeRegExp(oldMarker)}"[^>]*>`,
    'g',
  );
  return html.replace(tagRe, (tag, attrKind: string) => {
    let out = tag;
    if (oldMarker !== newMarker) {
      out = out.replace(`data-${attrKind}="${oldMarker}"`, `data-${attrKind}="${newMarker}"`);
    }
    if (attrKind === 'math' && mathOffset > 0) {
      out = out.replace(/\bdata-index="(\d+)"/, (_, n: string) => `data-index="${Number(n) + mathOffset}"`);
    } else if (attrKind === 'diagram' && diagramOffset > 0) {
      out = out.replace(/\bdata-index="(\d+)"/, (_, n: string) => `data-index="${Number(n) + diagramOffset}"`);
    } else if (attrKind === 'embed' && hasEmbedOffset) {
      out = out.replace(/\bdata-slot="([a-z-]+):(\d+)"/, (full, kind: string, n: string) => {
        const off = embedSlotOffsets[kind] ?? 0;
        return off > 0 ? `data-slot="${kind}:${Number(n) + off}"` : full;
      });
    }
    return out;
  });
}

/** Rebase `data-math`, `data-diagram`, `data-embed` attributes in-place on a detached `DocumentFragment`. */
export function rebaseChunkFragment(
  frag: DocumentFragment,
  oldMarker: string,
  newMarker: string,
  mathOffset: number,
  diagramOffset: number,
  embedSlotOffsets: Readonly<Record<string, number>>,
): DocumentFragment {
  if (!oldMarker) return frag;
  const needsMarkerSwap = oldMarker !== newMarker;
  const hasEmbedOffset = Object.values(embedSlotOffsets).some((n) => n > 0);
  if (!needsMarkerSwap && mathOffset === 0 && diagramOffset === 0 && !hasEmbedOffset) {
    return frag;
  }
  const selMarker = escapeAttrSelector(oldMarker);

  if (needsMarkerSwap || mathOffset > 0) {
    for (const el of Array.from(frag.querySelectorAll<HTMLElement>(`[data-math="${selMarker}"]`))) {
      if (needsMarkerSwap) el.setAttribute('data-math', newMarker);
      if (mathOffset > 0) {
        const rawIdx = el.getAttribute('data-index');
        if (rawIdx !== null) {
          const idx = Number(rawIdx);
          if (Number.isFinite(idx)) el.setAttribute('data-index', String(idx + mathOffset));
        }
      }
    }
  }

  if (needsMarkerSwap || diagramOffset > 0) {
    for (const el of Array.from(frag.querySelectorAll<HTMLElement>(`[data-diagram="${selMarker}"]`))) {
      if (needsMarkerSwap) el.setAttribute('data-diagram', newMarker);
      if (diagramOffset > 0) {
        const rawIdx = el.getAttribute('data-index');
        if (rawIdx !== null) {
          const idx = Number(rawIdx);
          if (Number.isFinite(idx)) el.setAttribute('data-index', String(idx + diagramOffset));
        }
      }
    }
  }

  if (needsMarkerSwap || hasEmbedOffset) {
    for (const el of Array.from(frag.querySelectorAll<HTMLElement>(`[data-embed="${selMarker}"]`))) {
      if (needsMarkerSwap) el.setAttribute('data-embed', newMarker);
      if (hasEmbedOffset) {
        const slot = el.getAttribute('data-slot');
        if (slot) {
          const colon = slot.lastIndexOf(':');
          if (colon > 0) {
            const kind = slot.slice(0, colon);
            const idx = Number(slot.slice(colon + 1));
            const off = embedSlotOffsets[kind] ?? 0;
            if (off > 0 && Number.isFinite(idx)) {
              el.setAttribute('data-slot', `${kind}:${idx + off}`);
            }
          }
        }
      }
    }
  }

  return frag;
}

/** Rebase `EmbedSpec.slotKey` (`${kind}:${slotIndex}`) entries by per-kind cumulative offsets. */
export function rebaseEmbeds(
  embeds: readonly EmbedSpec[],
  slotOffsets: Readonly<Record<string, number>>,
): EmbedSpec[] {
  if (embeds.length === 0) return [];
  const counts: Record<string, number> = { ...slotOffsets };
  return embeds.map((embed) => {
    const idx = counts[embed.kind] ?? 0;
    counts[embed.kind] = idx + 1;
    const slotKey = `${embed.kind}:${idx}`;
    return slotKey === embed.slotKey ? embed : Object.freeze({ ...embed, slotKey });
  });
}

/**
 * Stateful block-level incremental Markdown renderer for a single streaming message.
 * Freezes completed top-level prefix blocks (always retaining at least 1 completed block plus
 * the active incomplete tail unfrozen) so long streaming replies parse in O(M) instead of O(M^2).
 */
export class StreamingMarkdownSession {
  private readonly parseChunk: StreamingMarkdownChunkParser;
  private scanner: ScannerState;
  private lastText: string;
  private lastEmbeds: boolean;
  private lastResult: DiagramMarkdownResult | null;
  private sessionMarker: string;
  private frozenOffset: number;
  private frozenChunks: FrozenChunk[];
  private frozenMaths: MathItem[];
  private frozenMathsSnapshot: readonly MathItem[];
  private frozenDiagrams: { readonly source: string; readonly closed: boolean }[];
  private frozenDiagramsSnapshot: readonly { readonly source: string; readonly closed: boolean }[];
  private frozenEmbeds: EmbedSpec[];
  private frozenEmbedsSnapshot: readonly EmbedSpec[];
  private frozenEmbedCounts: Record<string, number>;
  private frozenHtmlPrefix: string;
  private frozenHtmlCount: number;
  private bailedOut: boolean;

  constructor(parseChunk: StreamingMarkdownChunkParser) {
    this.parseChunk = parseChunk;
    this.scanner = createScannerState();
    this.lastText = '';
    this.lastEmbeds = false;
    this.lastResult = null;
    this.sessionMarker = '';
    this.frozenOffset = 0;
    this.frozenChunks = [];
    this.frozenMaths = [];
    this.frozenMathsSnapshot = EMPTY_MATHS;
    this.frozenDiagrams = [];
    this.frozenDiagramsSnapshot = EMPTY_DIAGRAMS;
    this.frozenEmbeds = [];
    this.frozenEmbedsSnapshot = EMPTY_EMBEDS;
    this.frozenEmbedCounts = {};
    this.frozenHtmlPrefix = '';
    this.frozenHtmlCount = 0;
    this.bailedOut = false;
  }

  /** Clear all cached frozen prefix state (e.g. when streaming completes or component unmounts). */
  reset(): void {
    this.scanner = createScannerState();
    this.lastText = '';
    this.lastResult = null;
    this.sessionMarker = '';
    this.frozenOffset = 0;
    this.frozenChunks = [];
    this.frozenMaths = [];
    this.frozenMathsSnapshot = EMPTY_MATHS;
    this.frozenDiagrams = [];
    this.frozenDiagramsSnapshot = EMPTY_DIAGRAMS;
    this.frozenEmbeds = [];
    this.frozenEmbedsSnapshot = EMPTY_EMBEDS;
    this.frozenEmbedCounts = {};
    this.frozenHtmlPrefix = '';
    this.frozenHtmlCount = 0;
    this.bailedOut = false;
  }

  getStats(): StreamingMarkdownStats {
    return {
      frozenOffset: this.frozenOffset,
      frozenChunkCount: this.frozenChunks.length,
      bailedOut: this.bailedOut,
      tailLength: Math.max(0, this.lastText.length - this.frozenOffset),
    };
  }

  render(text: string, opts?: StreamingMarkdownRenderOptions): DiagramMarkdownResult {
    const embeds = opts?.embeds === true;

    if (this.lastResult !== null && this.lastEmbeds === embeds && text === this.lastText) {
      return this.lastResult;
    }

    if (this.lastEmbeds !== embeds || (this.lastText.length > 0 && !text.startsWith(this.lastText))) {
      this.reset();
      this.lastEmbeds = embeds;
    } else if (this.lastResult === null) {
      this.lastEmbeds = embeds;
    }

    advanceScanner(this.scanner, text);

    const tailUnsafe =
      !this.scanner.hasUnsafeConstruct &&
      incompleteLineHasUnsafeConstruct(this.scanner, text.slice(this.scanner.scannedOffset));

    this.lastText = text;

    if (this.scanner.hasUnsafeConstruct || tailUnsafe) {
      this.bailedOut = true;
      if (this.scanner.hasUnsafeConstruct && this.frozenChunks.length > 0) {
        this.clearFrozenBuffers();
      }
      const full = this.parseChunk(text, { cache: false, embeds, streaming: true });
      this.lastResult = full;
      return full;
    }

    this.bailedOut = false;

    // Keep at least 1 completed block + active mutable tail unfrozen so setext headings,
    // loose lists, and GFM table continuations across newline boundaries never split early.
    const splits = this.scanner.splitPoints;
    const targetFreezeOffset = splits.length >= 2 ? splits[splits.length - 2] : 0;

    if (targetFreezeOffset > this.frozenOffset) {
      const newFrozenSrc = text.slice(this.frozenOffset, targetFreezeOffset);
      const parsedChunk = this.parseChunk(newFrozenSrc, { cache: false, embeds, streaming: false });
      this.appendFrozenChunk(parsedChunk);
      this.frozenOffset = targetFreezeOffset;
    }

    if (this.frozenChunks.length === 0) {
      const res = this.parseChunk(text, { cache: false, embeds, streaming: true });
      this.lastResult = res;
      return res;
    }

    const tailText = text.slice(this.frozenOffset);
    const tailResult = this.parseChunk(tailText, { cache: false, embeds, streaming: true });
    const combined = this.combineWithTail(tailResult);
    this.lastResult = combined;
    return combined;
  }

  private clearFrozenBuffers(): void {
    this.sessionMarker = '';
    this.frozenOffset = 0;
    this.frozenChunks = [];
    this.frozenMaths = [];
    this.frozenMathsSnapshot = EMPTY_MATHS;
    this.frozenDiagrams = [];
    this.frozenDiagramsSnapshot = EMPTY_DIAGRAMS;
    this.frozenEmbeds = [];
    this.frozenEmbedsSnapshot = EMPTY_EMBEDS;
    this.frozenEmbedCounts = {};
    this.frozenHtmlPrefix = '';
    this.frozenHtmlCount = 0;
  }

  private appendFrozenChunk(chunk: DiagramMarkdownResult): void {
    if (!this.sessionMarker) {
      this.sessionMarker = chunk.marker || generateFallbackMarker();
    }
    const mathOffset = this.frozenMaths.length;
    const diagramOffset = this.frozenDiagrams.length;
    const embedOffsets: Record<string, number> = { ...this.frozenEmbedCounts };

    let frag: DocumentFragment | null = null;
    if (typeof document !== 'undefined') {
      frag = rebaseChunkFragment(
        chunk.cloneContent(),
        chunk.marker,
        this.sessionMarker,
        mathOffset,
        diagramOffset,
        embedOffsets,
      );
    }

    this.frozenChunks.push({
      raw: chunk,
      mathOffset,
      diagramOffset,
      embedOffsets,
      frag,
      rebasedHtml: null,
    });

    if (chunk.maths.length > 0) {
      for (const m of chunk.maths) this.frozenMaths.push(m);
      this.frozenMathsSnapshot = Object.freeze(this.frozenMaths.slice());
    }
    if (chunk.diagrams.length > 0) {
      for (const d of chunk.diagrams) this.frozenDiagrams.push(d);
      this.frozenDiagramsSnapshot = Object.freeze(this.frozenDiagrams.slice());
    }
    if (chunk.embeds.length > 0) {
      const rebased = rebaseEmbeds(chunk.embeds, embedOffsets);
      for (const e of rebased) {
        this.frozenEmbeds.push(e);
        this.frozenEmbedCounts[e.kind] = (this.frozenEmbedCounts[e.kind] ?? 0) + 1;
      }
      this.frozenEmbedsSnapshot = Object.freeze(this.frozenEmbeds.slice());
    }
  }

  private getChunkHtml(chunk: FrozenChunk, marker: string): string {
    if (chunk.rebasedHtml === null) {
      chunk.rebasedHtml = rebaseChunkHtml(
        chunk.raw.html,
        chunk.raw.marker,
        marker,
        chunk.mathOffset,
        chunk.diagramOffset,
        chunk.embedOffsets,
      );
    }
    return chunk.rebasedHtml;
  }

  private getFrozenHtmlPrefix(chunks: FrozenChunk[], count: number, marker: string): string {
    if (chunks === this.frozenChunks && count >= this.frozenHtmlCount) {
      for (let i = this.frozenHtmlCount; i < count; i++) {
        this.frozenHtmlPrefix += this.getChunkHtml(chunks[i], marker);
      }
      this.frozenHtmlCount = count;
      return this.frozenHtmlPrefix;
    }
    let out = '';
    for (let i = 0; i < count; i++) {
      out += this.getChunkHtml(chunks[i], marker);
    }
    return out;
  }

  private combineWithTail(tailResult: DiagramMarkdownResult): DiagramMarkdownResult {
    const chunks = this.frozenChunks;
    const chunkCount = chunks.length;
    const marker = this.sessionMarker;
    const mathOffset = this.frozenMaths.length;
    const diagramOffset = this.frozenDiagrams.length;
    const embedOffsets: Record<string, number> = { ...this.frozenEmbedCounts };

    const maths: readonly MathItem[] =
      tailResult.maths.length === 0
        ? this.frozenMathsSnapshot
        : Object.freeze([...this.frozenMaths, ...tailResult.maths]);

    const diagrams: readonly { readonly source: string; readonly closed: boolean }[] =
      tailResult.diagrams.length === 0
        ? this.frozenDiagramsSnapshot
        : Object.freeze([...this.frozenDiagrams, ...tailResult.diagrams]);

    const embeds: readonly EmbedSpec[] =
      tailResult.embeds.length === 0
        ? this.frozenEmbedsSnapshot
        : Object.freeze([...this.frozenEmbeds, ...rebaseEmbeds(tailResult.embeds, embedOffsets)]);

    const self = this;
    let cachedHtml: string | null = null;

    const result: DiagramMarkdownResult = {
      get html() {
        if (cachedHtml === null) {
          const prefixHtml = self.getFrozenHtmlPrefix(chunks, chunkCount, marker);
          const tailHtml = rebaseChunkHtml(
            tailResult.html,
            tailResult.marker,
            marker,
            mathOffset,
            diagramOffset,
            embedOffsets,
          );
          cachedHtml = prefixHtml + tailHtml;
        }
        return cachedHtml;
      },
      diagrams,
      embeds,
      maths,
      marker,
      cloneContent() {
        if (typeof document === 'undefined') {
          throw new Error('cloneContent() requires a DOM document');
        }
        const out = document.createDocumentFragment();
        for (let i = 0; i < chunkCount; i++) {
          const f = chunks[i].frag;
          if (f) {
            out.append(f.cloneNode(true));
          } else {
            const tpl = document.createElement('template');
            tpl.innerHTML = self.getChunkHtml(chunks[i], marker);
            out.append(tpl.content);
          }
        }
        out.append(
          rebaseChunkFragment(
            tailResult.cloneContent(),
            tailResult.marker,
            marker,
            mathOffset,
            diagramOffset,
            embedOffsets,
          ),
        );
        return out;
      },
    };
    return Object.freeze(result);
  }
}

export function createStreamingMarkdownRenderer(
  parseChunk: StreamingMarkdownChunkParser,
): StreamingMarkdownSession {
  return new StreamingMarkdownSession(parseChunk);
}
