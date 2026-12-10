// Pure CSS sanitization helpers shared by chat Markdown and workspace Markdown preview.

export const LOADS_IN_CSS = /(?:url|image-set|image|cross-fade|expression)\s*\(|@import|behavior\s*:|-moz-binding\s*:/i;

/** SVG presentation attributes that accept CSS `url(...)` references and can initiate remote fetches. */
export const SVG_URL_ATTRS = [
  'filter',
  'fill',
  'stroke',
  'mask',
  'clip-path',
  'marker-start',
  'marker-mid',
  'marker-end',
] as const;

function decodeCssEscapes(prep: string): string {
  return prep
    .replace(/\\([0-9a-fA-F]{1,6})[\t\n ]?/g, (_, hex: string) => {
      const cp = parseInt(hex, 16);
      return cp > 0 && cp <= 0x10ffff ? String.fromCodePoint(cp) : '';
    })
    .replace(/\\([^\n0-9a-fA-F])/g, '$1');
}

function consumeCssEscape(prep: string, backslashIdx: number): { chunk: string; nextIdx: number } {
  if (backslashIdx + 1 >= prep.length) {
    return { chunk: '\\', nextIdx: backslashIdx };
  }
  const next = prep[backslashIdx + 1];
  if (/[0-9a-fA-F]/.test(next)) {
    // CSS Syntax Level 3 §4.3.7: 1..6 hex digits + optional single whitespace (space, tab, or normalized LF)
    let end = backslashIdx + 2;
    while (end < prep.length && end < backslashIdx + 7 && /[0-9a-fA-F]/.test(prep[end])) {
      end++;
    }
    if (end < prep.length && (prep[end] === ' ' || prep[end] === '\t' || prep[end] === '\n')) {
      end++;
    }
    return { chunk: prep.slice(backslashIdx, end), nextIdx: end - 1 };
  }
  return { chunk: prep.slice(backslashIdx, backslashIdx + 2), nextIdx: backslashIdx + 1 };
}

/**
 * Normalize CSS according to CSS Syntax Level 3 preprocessing & tokenization order:
 * 1) Normalize CRLF/CR/FF to LF so `\75\r\nrl(...)` consumes the full newline terminator.
 * 2) Strip real CSS comments ONLY outside quoted strings BEFORE decoding backslash escapes
 *    (preventing `'/*'...url(...)'*\/'`, `\2f\2a...url(...)\2a\2f`, and `"\41\n/*"` desync bypasses).
 * 3) Decode CSS hex and single-character backslash escapes.
 */
export function normalizeCssForFilter(css: string): string {
  const prep = css.replace(/\r\n|\r|\f/g, '\n');
  let noComments = '';
  let quote = '';
  for (let i = 0; i < prep.length; i++) {
    const ch = prep[i];
    if (quote) {
      if (ch === '\\') {
        const esc = consumeCssEscape(prep, i);
        noComments += esc.chunk;
        i = esc.nextIdx;
      } else {
        noComments += ch;
        if (ch === quote || ch === '\n') {
          // CSS Syntax Level 3 §4.3.5: an unescaped newline ends a string as <bad-string-token>
          quote = '';
        }
      }
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      noComments += ch;
      continue;
    }
    if (ch === '\\') {
      const esc = consumeCssEscape(prep, i);
      noComments += esc.chunk;
      i = esc.nextIdx;
      continue;
    }
    if (ch === '/' && prep[i + 1] === '*') {
      const end = prep.indexOf('*/', i + 2);
      if (end < 0) break;
      i = end + 1;
      continue;
    }
    noComments += ch;
  }
  return decodeCssEscapes(noComments);
}

/** True if an inline CSS style string may initiate a remote resource fetch or legacy CSS script load. */
export function isUnsafeCssStyle(style: string): boolean {
  if (!style) return false;
  const prep = style.replace(/\r\n|\r|\f/g, '\n');
  return (
    LOADS_IN_CSS.test(style) ||
    LOADS_IN_CSS.test(decodeCssEscapes(prep)) ||
    LOADS_IN_CSS.test(normalizeCssForFilter(style))
  );
}
