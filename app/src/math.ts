import type { MathItem } from './mathMarkdown';
import { makeCopyBtn } from './tableEnhance';

type KatexModule = typeof import('katex');
type RenderResult = { html: string } | { error: string };

const MAX_CACHE = 256;
const renderCache = new Map<string, RenderResult>();

let katexMod: KatexModule | null = null;
let katexLoading: Promise<KatexModule> | null = null;

/** Return loaded KaTeX module synchronously if already initialized */
export function getKatexSync(): KatexModule | null {
  return katexMod;
}

/** Lazy-load KaTeX and its CSS (`.woff2` math fonts only via Vite config) */
export function loadKatex(): Promise<KatexModule> {
  if (katexMod) return Promise.resolve(katexMod);
  if (!katexLoading) {
    katexLoading = Promise.all([import('katex'), import('./katexCss')])
      .then(([mod]) => {
        const resolved = ((mod as unknown as { default?: KatexModule }).default ?? mod) as KatexModule;
        katexMod = resolved;
        return resolved;
      })
      .catch((err) => {
        katexLoading = null;
        throw err;
      });
  }
  return katexLoading;
}

function renderFormula(katex: KatexModule, tex: string, displayMode: boolean): RenderResult {
  const key = `${displayMode ? 'D' : 'I'}:${tex}`;
  const hit = renderCache.get(key);
  if (hit) {
    renderCache.delete(key);
    renderCache.set(key, hit);
    return hit;
  }

  let res: RenderResult;
  try {
    const html = katex.renderToString(tex, {
      displayMode,
      throwOnError: true,
      strict: 'ignore',
      trust: false,
      maxSize: 10,
      maxExpand: 1000,
    });
    res = { html };
  } catch (err) {
    res = { error: err instanceof Error ? err.message : String(err) };
  }

  renderCache.set(key, res);
  if (renderCache.size > MAX_CACHE) {
    const oldest = renderCache.keys().next().value;
    if (oldest !== undefined) renderCache.delete(oldest);
  }
  return res;
}

/** Hydrate `[data-math="<marker>"]` placeholders using KaTeX if loaded, or fall back cleanly to raw source */
export function hydrateMath(
  root: HTMLElement,
  marker: string,
  maths: readonly MathItem[],
  opts?: { streaming?: boolean; copiedUntil?: Map<string, number>; withCopy?: boolean; startBlockIdx?: number },
): boolean {
  const nodes = root.querySelectorAll<HTMLElement>(`[data-math="${marker}"]`);
  if (!nodes.length) return true;

  const katex = katexMod;
  const now = Date.now();
  const streaming = !!opts?.streaming;
  const withCopy = opts?.withCopy !== false;
  let blockIdx = opts?.startBlockIdx ?? 0;

  for (const el of Array.from(nodes)) {
    const item = maths[Number(el.dataset.index)];
    if (!item) continue;

    el.dataset.mathTex = item.tex;
    el.dataset.mathDisplay = item.display ? '1' : '0';

    if (!katex) {
      el.classList.add('md-math-raw');
      el.classList.remove('md-math-err');
      el.removeAttribute('title');
      el.textContent = item.raw;
      continue;
    }

    el.classList.remove('md-math-raw', 'md-math-err');
    el.removeAttribute('title');

    const rendered = renderFormula(katex, item.tex, item.display);
    if (item.display) {
      const key = `math:${blockIdx++}`;
      el.classList.add('md-math-wrap');
      const scroll = document.createElement('span');
      scroll.className = 'md-math-scroll';
      if ('html' in rendered) {
        scroll.innerHTML = rendered.html;
        if (withCopy) {
          const btn = makeCopyBtn('math', key, (opts?.copiedUntil?.get(key) ?? 0) > now);
          el.replaceChildren(btn, scroll);
        } else {
          el.replaceChildren(scroll);
        }
      } else {
        scroll.classList.add('md-math-raw');
        scroll.textContent = item.raw;
        if (!streaming) {
          el.classList.add('md-math-err');
          el.title = rendered.error;
        }
        el.replaceChildren(scroll);
      }
    } else if ('html' in rendered) {
      el.innerHTML = rendered.html;
    } else {
      el.classList.add('md-math-raw');
      el.textContent = item.raw;
      if (!streaming) {
        el.classList.add('md-math-err');
        el.title = rendered.error;
      }
    }
  }

  return katex !== null;
}
