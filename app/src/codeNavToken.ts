// Pure, CodeMirror-independent token extraction for code navigation (Ctrl/Cmd+Hover, F12, Shift+F12).
// Kept free of regex lookbehinds for macOS 13 WebKit compatibility.

export interface NavToken {
  kind: 'symbol' | 'path' | 'url';
  text: string;
  from: number;
  to: number;
  line: number;
  col: number;
  container?: string;
}

const NON_NAV_KEYWORDS = new Set([
  'abstract', 'as', 'async', 'await', 'break', 'case', 'catch', 'class', 'comptime', 'const', 'continue', 'crate',
  'debugger', 'default', 'def', 'defer', 'del', 'delete', 'do', 'dyn', 'elif', 'else', 'elseif', 'end', 'enum',
  'except', 'export', 'extends', 'extern', 'false', 'fileprivate', 'finally', 'fn', 'for', 'from', 'func', 'function',
  'global', 'go', 'goto', 'if', 'impl', 'implements', 'import', 'in', 'instanceof', 'interface', 'is', 'lambda',
  'let', 'local', 'loop', 'match', 'mixin', 'mod', 'module', 'mut', 'mutating', 'namespace', 'new', 'nil', 'nonlocal',
  'null', 'of', 'or', 'orelse', 'override', 'package', 'pass', 'private', 'protected', 'pub', 'public', 'raise',
  'readonly', 'ref', 'repeat', 'return', 'select', 'static', 'struct', 'super', 'switch', 'then', 'trait', 'true',
  'try', 'type', 'typealias', 'typedef', 'typeof', 'undefined', 'unreachable', 'unsafe', 'until', 'use', 'var', 'void',
  'where', 'while', 'with', 'yield', 'and', 'not', 'sizeof', 'const_cast', 'static_cast',
]);

const FILE_EXT_PAT =
  'tsx?|jsx?|mts|cts|mjs|cjs|rs|pyi?|go|java|kts?|scala|cs|c|h|cc|cpp|hpp|cxx|hh|hxx|ixx|lua|swift|dart|zig|proto|sql|ps1|psm1|rb|php|css|scss|less|html?|md|mdx|json|toml|ya?ml|sh';

const URL_RE = /https?:\/\/[^\s"'`<>()[\]{}]+/g;
const PATH_IN_COMMENT_RE = new RegExp(
  `(?:\\.{1,2}\\/[A-Za-z0-9_.@-]+(?:\\/[A-Za-z0-9_.@-]+)*|[A-Za-z0-9_.@-]+(?:\\/[A-Za-z0-9_.-]+)+|[A-Za-z0-9_.-]+\\.(?:${FILE_EXT_PAT}))(?::\\d+(?::\\d+)?)?`,
  'g',
);
const IMPORT_LINE_RE =
  /^\s*(?:import\s|export\b.*\bfrom\s|export\s+['"]|part\s+(?:of\s+)?['"]|.*@import\s*\(|.*(?:require|dofile|loadfile)\s*\(|.*\brequire\s+['"]|#include\s)/;
const LUA_MODULE_LINE_RE = /(?:^|[^A-Za-z0-9_])(?:require|dofile|loadfile)\s*(?:\(\s*['"]|['"])/;
const LUA_MOD_SPEC_RE = /^[A-Za-z0-9_.-]+(?:\/[A-Za-z0-9_.-]+)*$/;
const DART_PKG_RE = /^package:[A-Za-z0-9_.-]+\/[A-Za-z0-9_.@/-]+$/;
const IMPORT_BARE_FILE_RE = /^[A-Za-z0-9_.-]+\.[A-Za-z0-9]{1,10}(?::\d+(?::\d+)?)?$/;
const PATH_IN_STRING_RE = new RegExp(
  `^(?:\\.{1,2}(?:\\/[A-Za-z0-9_.@-]+)*|[A-Za-z0-9_@~.-]+\\/[A-Za-z0-9_.@/-]+|[A-Za-z0-9_.-]+\\.(?:${FILE_EXT_PAT}))(?::\\d+(?::\\d+)?)?$`,
);
const RUST_MOD_RE = /^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;/;
const ID_START_RE = /[A-Za-z_$]/;
const ID_CHAR_RE = /[A-Za-z0-9_$]/;

function isWordAt(ch: string): boolean {
  return ID_CHAR_RE.test(ch);
}

function isLuaFile(filename: string): boolean {
  return /\.lua$/i.test(filename);
}

function findQuotedSpan(lineText: string, offset: number): { innerStart: number; innerEnd: number; text: string } | null {
  let activeQuote: string | null = null;
  let quoteStart = -1;
  for (let i = 0; i < lineText.length; i++) {
    const ch = lineText[i];
    if (activeQuote) {
      if (ch === '\\') {
        i++;
        continue;
      }
      if (ch === activeQuote) {
        if (offset >= quoteStart + 1 && offset <= i) {
          return { innerStart: quoteStart + 1, innerEnd: i, text: lineText.slice(quoteStart + 1, i) };
        }
        activeQuote = null;
        quoteStart = -1;
      }
    } else if (ch === '\'' || ch === '"' || ch === '`' || ch === '<') {
      if (ch === '<' && !/^\s*#include\s+</.test(lineText.slice(0, i + 1))) continue;
      activeQuote = ch === '<' ? '>' : ch;
      quoteStart = i;
    }
  }
  return null;
}

export function extractContainerBefore(lineText: string, identStart: number, filename = ''): string | undefined {
  let i = identStart - 1;
  while (i >= 0 && /\s/.test(lineText[i])) i--;
  if (i < 0) return undefined;
  let sepLen = 0;
  if (lineText[i] === '.') {
    sepLen = i > 0 && lineText[i - 1] === '?' ? 2 : 1;
  } else if (i > 0 && lineText[i] === ':' && lineText[i - 1] === ':') {
    sepLen = 2;
  } else if (lineText[i] === ':' && isLuaFile(filename) && (i === 0 || lineText[i - 1] !== ':')) {
    // Lua method call syntax: `obj:method()` / `self:method()`. Scoped to `.lua` so TS/Rust/Python type annotations aren't treated as containers.
    sepLen = 1;
  } else if (i > 0 && lineText[i] === '>' && lineText[i - 1] === '-') {
    sepLen = 2;
  }
  if (!sepLen) return undefined;
  let end = i - sepLen;
  while (end >= 0 && /\s/.test(lineText[end])) end--;
  if (end < 0 || !isWordAt(lineText[end])) return undefined;
  let start = end;
  while (start > 0 && isWordAt(lineText[start - 1])) start--;
  const word = lineText.slice(start, end + 1);
  return ID_START_RE.test(word[0] ?? '') ? word : undefined;
}

export function extractTokenFromLine(
  lineText: string,
  lineNum: number,
  lineFrom: number,
  offset: number,
  filename: string,
  nodeNames: string[],
): NavToken | null {
  if (offset < 0 || offset > lineText.length) return null;

  // 1. External http(s) URLs anywhere on the line
  URL_RE.lastIndex = 0;
  let um: RegExpExecArray | null;
  while ((um = URL_RE.exec(lineText)) !== null) {
    const clean = um[0].replace(/[.,;:!?)\]}'"]+$/, '');
    if (offset >= um.index && offset <= um.index + clean.length) {
      return {
        kind: 'url',
        text: clean,
        from: lineFrom + um.index,
        to: lineFrom + um.index + clean.length,
        line: lineNum,
        col: um.index,
      };
    }
  }

  const isComment = nodeNames.some((n) => /comment/i.test(n));
  const isString = nodeNames.some((n) => /string|template|heredoc/i.test(n));
  const isNumber = nodeNames.some((n) => /number|integer|float/i.test(n));
  const isKeyword = nodeNames.some((n) => /keyword|boolean|null|undefined/i.test(n));

  // 2. Import / quoted path strings (also works before Lezer grammar finishes lazy-loading)
  const quoted = findQuotedSpan(lineText, offset);
  if (quoted || isString) {
    if (quoted) {
      const inner = quoted.text.trim();
      const looksLikeImport = IMPORT_LINE_RE.test(lineText);
      const isLuaModule =
        isLuaFile(filename) &&
        LUA_MODULE_LINE_RE.test(lineText) &&
        inner.length > 0 &&
        LUA_MOD_SPEC_RE.test(inner);
      const isDartPkg = looksLikeImport && DART_PKG_RE.test(inner);
      const isPkgPath =
        looksLikeImport &&
        inner.length > 0 &&
        !/\s/.test(inner) &&
        (inner.startsWith('.') ||
          inner.startsWith('@') ||
          inner.startsWith('~') ||
          inner.startsWith('/') ||
          inner.includes('/') ||
          IMPORT_BARE_FILE_RE.test(inner));
      if (isLuaModule || isDartPkg || isPkgPath || PATH_IN_STRING_RE.test(inner)) {
        return {
          kind: 'path',
          text: inner,
          from: lineFrom + quoted.innerStart,
          to: lineFrom + quoted.innerEnd,
          line: lineNum,
          col: quoted.innerStart,
        };
      }
    }
    if (isString) return null;
  }

  // 3. Paths / file:line references inside comments
  if (isComment) {
    PATH_IN_COMMENT_RE.lastIndex = 0;
    let pm: RegExpExecArray | null;
    while ((pm = PATH_IN_COMMENT_RE.exec(lineText)) !== null) {
      if (offset >= pm.index && offset <= pm.index + pm[0].length) {
        return {
          kind: 'path',
          text: pm[0],
          from: lineFrom + pm.index,
          to: lineFrom + pm.index + pm[0].length,
          line: lineNum,
          col: pm.index,
        };
      }
    }
    return null;
  }

  // 4. Rust `mod foo;` declaration
  if (!filename || /\.rs$/i.test(filename)) {
    const rm = RUST_MOD_RE.exec(lineText);
    if (rm) {
      const modName = rm[1];
      const idx = lineText.indexOf(modName, rm[0].indexOf('mod'));
      if (idx >= 0 && offset >= idx && offset <= idx + modName.length) {
        return {
          kind: 'path',
          text: `mod:${modName}`,
          from: lineFrom + idx,
          to: lineFrom + idx + modName.length,
          line: lineNum,
          col: idx,
        };
      }
    }
  }

  if (isNumber || isKeyword) return null;

  // 5. CSS custom properties (`--var`)
  if (/\.(?:css|scss|sass|less)$/i.test(filename)) {
    let s = offset;
    let e = offset;
    const cssCh = (c: string) => /[A-Za-z0-9_-]/.test(c);
    while (s > 0 && cssCh(lineText[s - 1])) s--;
    while (e < lineText.length && cssCh(lineText[e])) e++;
    const cssWord = lineText.slice(s, e);
    if (cssWord.startsWith('--') && cssWord.length > 2) {
      return { kind: 'symbol', text: cssWord, from: lineFrom + s, to: lineFrom + e, line: lineNum, col: s };
    }
  }

  // 6. Standard identifier
  let anchor = offset;
  if (anchor === lineText.length || !isWordAt(lineText[anchor])) {
    if (anchor > 0 && isWordAt(lineText[anchor - 1])) anchor--;
    else return null;
  }
  let start = anchor;
  let end = anchor + 1;
  while (start > 0 && isWordAt(lineText[start - 1])) start--;
  while (end < lineText.length && isWordAt(lineText[end])) end++;
  const word = lineText.slice(start, end);
  if (!word || !ID_START_RE.test(word[0])) return null;

  const container = extractContainerBefore(lineText, start, filename);
  const dotAccess =
    !!container ||
    (start > 0 &&
      (lineText[start - 1] === '.' ||
        lineText.slice(Math.max(0, start - 2), start) === '::' ||
        (isLuaFile(filename) && lineText[start - 1] === ':')));
  if (!dotAccess && NON_NAV_KEYWORDS.has(word)) return null;
  if (word === 'this' || word === 'self') return null;

  return {
    kind: 'symbol',
    text: word,
    from: lineFrom + start,
    to: lineFrom + end,
    line: lineNum,
    col: start,
    container,
  };
}
