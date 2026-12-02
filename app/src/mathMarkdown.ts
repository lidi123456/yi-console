import type { MarkedExtension, Token, TokenizerAndRendererExtension, Tokens } from 'marked';

export interface MathItem {
  tex: string;
  display: boolean;
  raw: string;
}

interface MathBlockToken extends Tokens.Generic {
  type: 'mathBlock';
  tex: string;
}

interface MathInlineToken extends Tokens.Generic {
  type: 'mathInline';
  tex: string;
  display: boolean;
}

interface CjkStrongToken extends Tokens.Generic {
  type: 'cjkStrong';
  tokens: Token[];
}

const CJK_RE = /[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}]/u;
const CJK_OR_ZH_PUNCT_RE =
  /[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}\uFF0C\u3002\uFF1B\uFF01\uFF1F\u3001\uFF08\uFF09\u300A\u300B\u3010\u3011\u300C\u300D\u300E\u300F]/u;
const OPEN_PUNCT_RE = /^[\p{Ps}\p{Pi}"'`$@#+\-~\\]$/u;
const CLOSE_PUNCT_RE = /^[\p{Pe}\p{Pf}"'`$\u3002\uFF01\uFF1F\uFF1A.!?:%]$/u;

function isEscaped(src: string, idx: number): boolean {
  let slashes = 0;
  for (let i = idx - 1; i >= 0 && src[i] === '\\'; i--) slashes++;
  return slashes % 2 === 1;
}

function findClosingDoubleDollar(src: string, start: number): number {
  for (let i = start; i < src.length - 1; i++) {
    if (src[i] === '\\') {
      i++;
      continue;
    }
    if (src[i] === '$' && src[i + 1] === '$') return i;
  }
  return -1;
}

function findClosingBracketCommand(src: string, start: number, closeChar: ']' | ')', singleBlock: boolean): number {
  for (let i = start; i < src.length - 1; i++) {
    if (singleBlock && src[i] === '\n') {
      const rest = src.slice(i + 1);
      if (/^[ \t]*\r?\n/.test(rest)) return -1;
    }
    if (src[i] === '\\') {
      if (src[i + 1] === closeChar) return i;
      i++;
    }
  }
  return -1;
}

function findClosingBackticksOnLine(src: string, idx: number): number {
  let ticks = 0;
  while (src[idx + ticks] === '`') ticks++;
  let i = idx + ticks;
  while (i < src.length && src[i] !== '\n' && src[i] !== '\r') {
    if (src[i] === '`') {
      let run = 0;
      while (src[i + run] === '`') run++;
      if (run === ticks) return i + run;
      i += run;
      continue;
    }
    i++;
  }
  return -1;
}

/** Match inline `$...$` from index 0 using coding-safe Pandoc/GitHub delimiter rules so currencies and env vars stay plain text */
function findInlineSingleDollarEnd(src: string, prevChar: string): number {
  if (src[0] !== '$' || src[1] === undefined || src[1] === '$' || /[ \t\r\n]/.test(src[1])) return -1;
  if (prevChar && /[a-zA-Z0-9$]/.test(prevChar)) return -1;

  for (let i = 1; i < src.length; i++) {
    const ch = src[i];
    if (ch === '\n' || ch === '\r') return -1;
    if (ch === '\\') {
      i++;
      continue;
    }
    if (ch === '`' && findClosingBackticksOnLine(src, i) > 0) return -1;
    if (ch === '$') {
      if (i <= 1) return -1;
      if (/[ \t]/.test(src[i - 1])) return -1;
      const nextChar = src[i + 1] ?? '';
      if (nextChar && /[a-zA-Z0-9$\\]/.test(nextChar)) return -1;
      const body = src.slice(1, i);
      // Avoid matching currency spans (e.g. `$0.10 or 100$`, or `$10` followed by CJK prose) starting with a digit and containing spaces or CJK prose without math operators
      if (/^\d/.test(body) && (/\s/.test(body) || CJK_OR_ZH_PUNCT_RE.test(body)) && !/[=+\-*/^_\\<>()[\]{}|~,:]/.test(body)) return -1;
      return i;
    }
  }
  return -1;
}

function matchBlockMath(src: string): { raw: string; tex: string } | null {
  const dd = /^ {0,3}\$\$/.exec(src);
  if (dd) {
    const close = findClosingDoubleDollar(src, dd[0].length);
    if (close < 0) return null;
    const body = src.slice(dd[0].length, close).trim();
    if (!body) return null;
    const tail = /^[ \t]*(?:\r?\n|$)/.exec(src.slice(close + 2));
    if (!tail) return null;
    return { raw: src.slice(0, close + 2 + tail[0].length), tex: body };
  }

  const br = /^ {0,3}\\\[/.exec(src);
  if (br) {
    const close = findClosingBracketCommand(src, br[0].length, ']', false);
    if (close < 0) return null;
    const body = src.slice(br[0].length, close).trim();
    if (!body) return null;
    const tail = /^[ \t]*(?:\r?\n|$)/.exec(src.slice(close + 2));
    if (!tail) return null;
    return { raw: src.slice(0, close + 2 + tail[0].length), tex: body };
  }

  return null;
}

function prevTokenInfo(tokens?: Token[]): { char: string; escapedDollar: boolean } {
  const last = tokens?.length ? tokens[tokens.length - 1] : undefined;
  if (!last?.raw) return { char: '', escapedDollar: false };
  return {
    char: last.raw[last.raw.length - 1],
    escapedDollar: last.type === 'escape' && last.raw === '\\$',
  };
}

function matchInlineMath(src: string, tokens?: Token[]): { raw: string; tex: string; display: boolean } | null {
  const prev = prevTokenInfo(tokens);

  // Consume single surrounding newlines around inline-context $$...$$ or \[...\] (e.g. inside list items) so breaks:true does not emit <br>
  const leadMatch = /^\r?\n[ \t]*/.exec(src);
  const afterLeadIdx = leadMatch ? leadMatch[0].length : 0;
  const bodySlice = afterLeadIdx ? src.slice(afterLeadIdx) : src;

  if (bodySlice.startsWith('$$') && (leadMatch || !prev.escapedDollar)) {
    const close = findClosingDoubleDollar(bodySlice, 2);
    if (close >= 0) {
      const tex = bodySlice.slice(2, close).trim();
      if (tex) {
        const tail = /^(?:[ \t]*\r?\n(?![ \t]*\r?\n))?/.exec(bodySlice.slice(close + 2));
        return {
          raw: src.slice(0, afterLeadIdx + close + 2 + (tail?.[0].length ?? 0)),
          tex,
          display: true,
        };
      }
    }
  }

  if (bodySlice.startsWith('\\[') && (leadMatch || !prev.escapedDollar)) {
    const close = findClosingBracketCommand(bodySlice, 2, ']', false);
    if (close >= 0) {
      const tex = bodySlice.slice(2, close).trim();
      if (tex) {
        const tail = /^(?:[ \t]*\r?\n(?![ \t]*\r?\n))?/.exec(bodySlice.slice(close + 2));
        return {
          raw: src.slice(0, afterLeadIdx + close + 2 + (tail?.[0].length ?? 0)),
          tex,
          display: true,
        };
      }
    }
  }

  if (leadMatch) return null;

  if (src.startsWith('\\(')) {
    const close = findClosingBracketCommand(src, 2, ')', true);
    if (close >= 0) {
      const tex = src.slice(2, close).trim();
      if (tex) return { raw: src.slice(0, close + 2), tex, display: false };
    }
    return null;
  }

  if (src[0] === '$' && !prev.escapedDollar) {
    const end = findInlineSingleDollarEnd(src, prev.char);
    if (end > 0) {
      const tex = src.slice(1, end).trim();
      if (tex) return { raw: src.slice(0, end + 1), tex, display: false };
    }
  }

  return null;
}

/** Replace math spans with equal-length placeholders during marked's delimiter scan so `*` / `_` inside formulas never break outer emphasis */
function maskMathForEmStrong(src: string): string {
  let out = '';
  let i = 0;
  while (i < src.length) {
    if (src[i] === '\\') {
      if (src[i + 1] === '[' || src[i + 1] === '(') {
        const closeChar = src[i + 1] === '[' ? ']' : ')';
        const close = findClosingBracketCommand(src, i + 2, closeChar, closeChar === ')');
        if (close >= 0) {
          const len = close + 2 - i;
          out += '[' + 'a'.repeat(len - 2) + ']';
          i = close + 2;
          continue;
        }
      }
      out += src.slice(i, i + 2);
      i += 2;
      continue;
    }

    if (src[i] === '$') {
      if (src[i + 1] === '$') {
        const close = findClosingDoubleDollar(src, i + 2);
        if (close >= 0) {
          const len = close + 2 - i;
          out += '[' + 'a'.repeat(len - 2) + ']';
          i = close + 2;
          continue;
        }
      } else {
        const prev = i > 0 ? src[i - 1] : '';
        const end = findInlineSingleDollarEnd(src.slice(i), prev);
        if (end > 0) {
          const len = end + 1;
          out += '[' + 'a'.repeat(len - 2) + ']';
          i += len;
          continue;
        }
      }
    }

    out += src[i];
    i++;
  }
  return out;
}

function skipBackticks(src: string, idx: number): number {
  let ticks = 0;
  while (src[idx + ticks] === '`') ticks++;
  let i = idx + ticks;
  while (i < src.length) {
    if (src[i] === '`') {
      let run = 0;
      while (src[i + run] === '`') run++;
      if (run === ticks) return i + run;
      i += run;
      continue;
    }
    i++;
  }
  return idx + ticks;
}

function findCjkStrongClose(src: string): number {
  let i = 2;
  while (i < src.length - 1) {
    const ch = src[i];
    if (ch === '\\') {
      if (src[i + 1] === '[' || src[i + 1] === '(') {
        const closeChar = src[i + 1] === '[' ? ']' : ')';
        const close = findClosingBracketCommand(src, i + 2, closeChar, closeChar === ')');
        if (close >= 0) {
          i = close + 2;
          continue;
        }
      }
      i += 2;
      continue;
    }
    if (ch === '\n' && /^[ \t]*\r?\n/.test(src.slice(i + 1))) return -1;
    if (ch === '`') {
      i = skipBackticks(src, i);
      continue;
    }
    if (ch === '$') {
      if (src[i + 1] === '$') {
        const close = findClosingDoubleDollar(src, i + 2);
        if (close >= 0) {
          i = close + 2;
          continue;
        }
      } else {
        const end = findInlineSingleDollarEnd(src.slice(i), src[i - 1] ?? '');
        if (end > 0) {
          i += end + 1;
          continue;
        }
      }
    }
    if (ch === '*' && src[i + 1] === '*') {
      if (src[i + 2] === '*') {
        while (src[i] === '*') i++;
        continue;
      }
      if (i > 2 && !/\s/.test(src[i - 1]) && src[i - 1] !== '*') return i;
      i += 2;
      continue;
    }
    i++;
  }
  return -1;
}

/** Check whether a ```math or ~~~math fence is closed (mirrors util.ts mermaid handling during streaming) */
export function isClosedMathFence(raw: string): boolean {
  const lines = raw.trimEnd().split('\n');
  const fence = /^ {0,3}(`{3,}|~{3,})/.exec(lines[0] ?? '');
  return (
    !!fence &&
    lines.length > 1 &&
    new RegExp(`^ {0,3}${fence[1][0]}{${fence[1].length},}[ \t]*$`).test(lines[lines.length - 1])
  );
}

/** Build marked extensions and hooks for LaTeX math ($...$, $$...$$, \(...\), \[...\]) and CJK bold punctuation (**“...”**) */
export function createMathMarkdownExtensions(marker: string, maths: MathItem[]): MarkedExtension {
  const mathBlock: TokenizerAndRendererExtension = {
    name: 'mathBlock',
    level: 'block',
    start(src: string) {
      const re = /\r?\n(?= {0,3}(?:\$\$|\\\[))/g;
      let m: RegExpExecArray | null;
      while ((m = re.exec(src))) {
        if (matchBlockMath(src.slice(m.index + m[0].length))) return m.index;
      }
      return undefined;
    },
    tokenizer(src: string) {
      const m = matchBlockMath(src);
      if (!m) return undefined;
      return { type: 'mathBlock', raw: m.raw, tex: m.tex } as MathBlockToken;
    },
    renderer(token) {
      const t = token as MathBlockToken;
      const index = maths.push({ tex: t.tex, display: true, raw: t.raw.trim() }) - 1;
      return `<div class="md-math-block" data-math="${marker}" data-index="${index}"></div>\n`;
    },
  };

  const mathInline: TokenizerAndRendererExtension = {
    name: 'mathInline',
    level: 'inline',
    start(src: string) {
      let best = Infinity;
      const nlRe = /\r?\n[ \t]*(?:\$\$|\\\[)/g;
      let nlMatch: RegExpExecArray | null;
      while ((nlMatch = nlRe.exec(src))) {
        if (matchInlineMath(src.slice(nlMatch.index))) {
          best = nlMatch.index;
          break;
        }
      }
      for (let i = 0; i < src.length && i < best; i++) {
        if (src[i] === '$' && !isEscaped(src, i)) {
          best = i;
          break;
        }
        if (src[i] === '\\' && (src[i + 1] === '[' || src[i + 1] === '(') && !isEscaped(src, i)) {
          best = i;
          break;
        }
      }
      return best < Infinity ? best : undefined;
    },
    tokenizer(src: string, tokens: Token[]) {
      const m = matchInlineMath(src, tokens);
      if (!m) return undefined;
      return { type: 'mathInline', raw: m.raw, tex: m.tex, display: m.display } as MathInlineToken;
    },
    renderer(token) {
      const t = token as MathInlineToken;
      const index = maths.push({ tex: t.tex, display: t.display, raw: t.raw.trim() }) - 1;
      const cls = t.display ? 'md-math-block' : 'md-math-inline';
      return `<span class="${cls}" data-math="${marker}" data-index="${index}"></span>`;
    },
  };

  // CommonMark fails to open/close `**` between CJK ideographs and adjacent punctuation (e.g. CJK char + `**"word"**` + fullwidth period).
  const cjkStrong: TokenizerAndRendererExtension = {
    name: 'cjkStrong',
    level: 'inline',
    start(src: string) {
      for (let i = 0; i < src.length - 1; i++) {
        if (src[i] === '*' && src[i + 1] === '*' && src[i + 2] !== '*' && !isEscaped(src, i)) {
          return i;
        }
      }
      return undefined;
    },
    tokenizer(src: string, tokens: Token[]) {
      if (!src.startsWith('**') || !src[2] || src[2] === '*' || /\s/.test(src[2])) return undefined;
      const prev = prevTokenInfo(tokens);
      if (prev.char === '*') return undefined;
      const close = findCjkStrongClose(src);
      if (close < 0) return undefined;
      const openNeedsFix = CJK_RE.test(prev.char) && OPEN_PUNCT_RE.test(src[2]);
      const closeNeedsFix = CLOSE_PUNCT_RE.test(src[close - 1]) && CJK_RE.test(src[close + 2] ?? '');
      if (!openNeedsFix && !closeNeedsFix) return undefined;
      const inner = src.slice(2, close);
      return {
        type: 'cjkStrong',
        raw: src.slice(0, close + 2),
        tokens: this.lexer.inlineTokens(inner),
      } as CjkStrongToken;
    },
    renderer(token) {
      const t = token as CjkStrongToken;
      return `<strong>${this.parser.parseInline(t.tokens ?? [])}</strong>`;
    },
  };

  return {
    extensions: [mathBlock, mathInline, cjkStrong],
    hooks: {
      emStrongMask: maskMathForEmStrong,
    },
  };
}
