// Lightweight, zero-extra-dependency syntax highlighter for WYSIWYG code blocks
// powered by the already-bundled `@codemirror/language-data` + `@lezer/highlight`.

import { LanguageDescription } from '@codemirror/language';
import { languages } from '@codemirror/language-data';
import { classHighlighter, highlightTree } from '@lezer/highlight';

export interface CodeHighlightSpan {
  from: number;
  to: number;
  className: string;
}

interface ParserLike {
  parse: (input: string) => Parameters<typeof highlightTree>[0];
}

const parserCache = new Map<string, ParserLike | null>();
const inflight = new Map<string, Promise<void>>();
const listeners = new Set<() => void>();

const LANG_ALIASES: Record<string, string> = {
  ts: 'typescript',
  tsx: 'tsx',
  js: 'javascript',
  jsx: 'jsx',
  py: 'python',
  rs: 'rust',
  sh: 'shell',
  bash: 'shell',
  zsh: 'shell',
  yml: 'yaml',
  md: 'markdown',
  'c++': 'cpp',
  cpp: 'cpp',
  cs: 'csharp',
};

function normalizeLang(lang: string): string {
  const clean = lang.trim().toLowerCase();
  return LANG_ALIASES[clean] ?? clean;
}

export function subscribeCodeHighlight(cb: () => void): () => void {
  listeners.add(cb);
  return () => listeners.delete(cb);
}

function notifyLoaded() {
  for (const fn of listeners) fn();
}

function ensureParser(lang: string): ParserLike | null {
  const norm = normalizeLang(lang);
  if (!norm) return null;
  if (parserCache.has(norm)) return parserCache.get(norm) ?? null;
  if (!inflight.has(norm)) {
    const desc = LanguageDescription.matchLanguageName(languages, norm, true);
    if (!desc) {
      parserCache.set(norm, null);
      return null;
    }
    const p = desc
      .load()
      .then((support) => {
        const parser = (support.language as unknown as { parser?: ParserLike })?.parser ?? null;
        parserCache.set(norm, parser);
        notifyLoaded();
      })
      .catch(() => {
        parserCache.set(norm, null);
      })
      .finally(() => {
        inflight.delete(norm);
      });
    inflight.set(norm, p);
  }
  return null;
}

/**
 * Synchronously compute syntax highlight spans for a code block string if its Lezer grammar is loaded;
 * otherwise kicks off lazy grammar loading and notifies subscribers when ready.
 */
export function highlightCodeSpans(code: string, lang: string): CodeHighlightSpan[] {
  if (!code || !lang || code.length > 40_000) return [];
  const parser = ensureParser(lang);
  if (!parser) return [];
  try {
    const tree = parser.parse(code);
    const spans: CodeHighlightSpan[] = [];
    highlightTree(tree, classHighlighter, (from, to, classes) => {
      if (to > from && classes) {
        spans.push({ from, to, className: classes });
      }
    });
    return spans;
  } catch {
    return [];
  }
}
