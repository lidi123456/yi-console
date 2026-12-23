// Shared ANSI SGR escape parser and terminal stream normalizer (`\r` carriage-return overwrite & `\b` backspace).
// Pure TypeScript (DOM-free) so it can be reused by StatusLine, Notebook stream/error outputs, and Node tests.

import type { CSSProperties } from 'react';

const ANSI_COLORS = ['#3b3f45', '#d1453b', '#1f9d55', '#b7791f', '#2f6fdb', '#a347ba', '#1b9aa8', '#8b929d'];
const ANSI_BRIGHT = ['#6b7280', '#ef5f55', '#2fbf71', '#d69e2e', '#4c8dff', '#c26ad6', '#2bb8c6', '#c9ced6'];

export function xterm256(n: number): string {
  const idx = Math.max(0, Math.min(255, Number.isFinite(n) ? Math.trunc(n) : 0));
  if (idx < 8) return ANSI_COLORS[idx];
  if (idx < 16) return ANSI_BRIGHT[idx - 8];
  if (idx >= 232) {
    const v = 8 + (idx - 232) * 10;
    return `rgb(${v},${v},${v})`;
  }
  const i = idx - 16;
  const c = (x: number) => (x === 0 ? 0 : 55 + x * 40);
  return `rgb(${c(Math.floor(i / 36))},${c(Math.floor(i / 6) % 6)},${c(i % 6)})`;
}

export interface AnsiSpan {
  text: string;
  style: CSSProperties;
}

const TRAILING_ESCAPE_RE = /(?:\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\))$/;

/** Remove one trailing Unicode code point (handling UTF-16 surrogate pairs) from `s`. */
function dropLastCodePoint(s: string): string {
  if (!s) return s;
  const len = s.length;
  if (len >= 2) {
    const lo = s.charCodeAt(len - 1);
    const hi = s.charCodeAt(len - 2);
    if (lo >= 0xdc00 && lo <= 0xdfff && hi >= 0xd800 && hi <= 0xdbff) {
      return s.slice(0, -2);
    }
  }
  return s.slice(0, -1);
}

/**
 * Normalize terminal stream control characters (`\r\n` -> `\n`, lone `\r` overwrites the current line
 * like tqdm/progress bars while preserving trailing `\r` / `\r\r\n` content, and `\b` deletes the previous
 * Unicode code point on the current line without corrupting trailing CSI/OSC escape sequences).
 */
export function normalizeTerminalStream(raw: string): string {
  if (!raw || (!raw.includes('\r') && !raw.includes('\b'))) return raw;
  const normalized = raw.replace(/\r\n/g, '\n');
  const outLines: string[] = [];
  let line = '';
  let pendingCr = false;
  let i = 0;
  while (i < normalized.length) {
    const ch = normalized[i];
    if (ch === '\n') {
      outLines.push(line);
      line = '';
      pendingCr = false;
      i += 1;
      continue;
    }
    if (ch === '\r') {
      // Defer clearing until a subsequent non-control character actually overwrites from column 0
      pendingCr = true;
      i += 1;
      continue;
    }
    if (ch === '\b') {
      // At column 0 right after `\r`, backspace is a no-op
      if (!pendingCr && line.length > 0 && !TRAILING_ESCAPE_RE.test(line)) {
        line = dropLastCodePoint(line);
      }
      i += 1;
      continue;
    }
    if (pendingCr) {
      line = '';
      pendingCr = false;
    }
    line += ch;
    i += 1;
  }
  outLines.push(line);
  return outLines.join('\n');
}

/** Split text with ANSI SGR escapes into styled segments; other escapes (cursor, private CSI, OSC hyperlinks, etc.) are dropped. */
export function parseAnsi(s: string): AnsiSpan[] {
  const out: AnsiSpan[] = [];
  let style: CSSProperties = {};
  // OSC (e.g. 8 for hyperlinks): ESC ] ... (BEL | ESC \)
  s = s.replace(/\x1b\][^\x07\x1b]*(\x07|\x1b\\)/g, '');
  const re = /\x1b\[([0-9;?]*)([A-Za-z])/g;
  let last = 0;
  let m: RegExpExecArray | null;
  const push = (t: string) => {
    if (t) out.push({ text: t, style });
  };
  while ((m = re.exec(s))) {
    push(s.slice(last, m.index));
    last = re.lastIndex;
    if (m[2] !== 'm' || m[1].includes('?')) continue;
    const codes = (m[1] || '0').split(';').map(Number);
    const st: CSSProperties = { ...style };
    for (let i = 0; i < codes.length; i++) {
      const c = codes[i];
      if (c === 0) Object.keys(st).forEach((k) => delete (st as Record<string, unknown>)[k]);
      else if (c === 1) st.fontWeight = 600;
      else if (c === 2) st.opacity = 0.65;
      else if (c === 3) st.fontStyle = 'italic';
      else if (c === 4) st.textDecoration = 'underline';
      else if (c === 22) {
        delete st.fontWeight;
        delete st.opacity;
      } else if (c === 23) delete st.fontStyle;
      else if (c === 24) delete st.textDecoration;
      else if (c >= 30 && c <= 37) st.color = ANSI_COLORS[c - 30];
      else if (c >= 90 && c <= 97) st.color = ANSI_BRIGHT[c - 90];
      else if (c === 39) delete st.color;
      else if (c >= 40 && c <= 47) st.background = ANSI_COLORS[c - 40];
      else if (c >= 100 && c <= 107) st.background = ANSI_BRIGHT[c - 100];
      else if (c === 49) delete st.background;
      else if (c === 38 || c === 48) {
        const key = c === 38 ? 'color' : 'background';
        if (codes[i + 1] === 5) {
          st[key] = xterm256(codes[i + 2] ?? 0);
          i += 2;
        } else if (codes[i + 1] === 2) {
          st[key] = `rgb(${codes[i + 2] ?? 0},${codes[i + 3] ?? 0},${codes[i + 4] ?? 0})`;
          i += 4;
        }
      }
    }
    style = st;
  }
  push(s.slice(last));
  return out;
}

/** Remove all ANSI escapes and return plain text. */
export function stripAnsi(s: string): string {
  return parseAnsi(s)
    .map((p) => p.text)
    .join('');
}
