// Full VS Code Jupyter-parity notebook output renderer with strict CSP compliance:
// stream (ANSI + \r/\b + 50-line truncation + wrap), error (colored traceback + fold + copy),
// display_data / execute_result across 12+ MIME types, lazy __yiOutputRef hydration,
// Static-First interactive chart toggle, and per-output Change Presentation menu via Overlay.openMenu.

import DOMPurify from 'dompurify';
import {
  createElement,
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
} from 'react';
import { normalizeTerminalStream, parseAnsi, stripAnsi } from '../../ansi';
import { hydrateWebImage } from '../../chatImages';
import { createNoteReadExtensions } from '../../chatMarkdownHtml';
import { hydrateNoteLinks, openNoteLink, openNoteLinkMenu } from '../../chatNotes';
import { writeClipboard } from '../../clipboard';
import { isUnsafeCssStyle, normalizeCssForFilter, SVG_URL_ATTRS } from '../../cssFilter';
import { svgHasScripts } from '../../embedMarkdown';
import { sanitizeDeclarativeSvg } from '../../embedRuntime';
import { getT, trErr, useLang } from '../../i18n';
import { getKatexSync, hydrateMath, loadKatex } from '../../math';
import { renderDiagram } from '../../mermaid';
import { isConflict } from '../../rpcError';
import { toast } from '../../store';
import { enhanceTables, handleBlockActionClick } from '../../tableEnhance';
import { useTheme } from '../../theme';
import { fmtSize, renderDiagramMarkdown } from '../../util';
import { Icon } from '../Icon';
import { imageMenu } from '../ImageMenu';
import { openImage } from '../Lightbox';
import { openMenu, type MenuItem } from '../Overlay';
import { TableViewer } from '../TableViewer';
import {
  getMimeLabelKey,
  htmlHasScripts,
  isGeoJsonMime,
  isPlotlyHtmlMime,
  isPlotlyJsonMime,
  isRasterImageMime,
  isVdomMime,
  isVegaMime,
  isWidgetMime,
  selectPreferredMime,
} from './nbMimeRegistry';
import {
  getOutputRef,
  inlineMarkdownAttachments,
  isOutputRef,
  mergeAdjacentStreams,
  normalizeMultiline,
  parseLatexInput,
  type NotebookAttachments,
  type NotebookDisplayDataOutput,
  type NotebookErrorOutput,
  type NotebookExecuteResultOutput,
  type NotebookOutput,
  type NotebookOutputRef,
  type NotebookStreamOutput,
} from './nbModel';
import { NotebookGeoJsonView } from './NotebookGeoJsonView';
import { NotebookJsonTree } from './NotebookJsonTree';
import { NotebookSandboxOutput } from './NotebookSandboxOutput';

const t = getT('notebook');

const STREAM_LINE_LIMIT = 50;
const TRACEBACK_COLLAPSE_THRESHOLD = 14;
const VDOM_MAX_DEPTH = 48;
const VDOM_MAX_NODES = 4000;

export interface ResolvedOutputEntry {
  value: unknown;
  mime: string;
}

export type OutputLoader = (ref: NotebookOutputRef) => Promise<ResolvedOutputEntry | null>;

export interface NotebookMarkdownLinkHandlers {
  onOpenNoteLink?: (vaultId: string, path: string, anchor?: string, opts?: { newView?: boolean }) => void;
  onOpenWikilink?: (target: string) => void;
  onOpenFileLink?: (path: string, line?: number) => void;
}

// ---------- Dedicated Script-Free HTML Sanitizer (Pandas DataFrames, styled HTML tables) ----------

const SAFE_HTML_TAGS = [
  'div',
  'span',
  'p',
  'br',
  'hr',
  'h1',
  'h2',
  'h3',
  'h4',
  'h5',
  'h6',
  'ul',
  'ol',
  'li',
  'dl',
  'dt',
  'dd',
  'pre',
  'code',
  'blockquote',
  'em',
  'strong',
  'b',
  'i',
  'u',
  's',
  'del',
  'ins',
  'sub',
  'sup',
  'small',
  'mark',
  'abbr',
  'a',
  'img',
  'table',
  'thead',
  'tbody',
  'tfoot',
  'tr',
  'th',
  'td',
  'caption',
  'colgroup',
  'col',
  'details',
  'summary',
  'figure',
  'figcaption',
  'label',
  'progress',
  'meter',
];

const SAFE_HTML_ATTRS = [
  'class',
  'style',
  'title',
  'alt',
  'src',
  'href',
  'rel',
  'colspan',
  'rowspan',
  'scope',
  'align',
  'valign',
  'width',
  'height',
  'border',
  'open',
  'value',
  'min',
  'max',
  'low',
  'high',
  'optimum',
  'start',
  'dir',
  'lang',
];

const nbHtmlPurify = typeof window !== 'undefined' ? DOMPurify(window) : null;
nbHtmlPurify?.addHook('afterSanitizeAttributes', (node) => {
  const el = node as Element;
  if (!el.getAttribute) return;
  const tag = el.tagName.toLowerCase();

  const style = el.getAttribute('style');
  if (style) {
    const normStyle = normalizeCssForFilter(style);
    if (isUnsafeCssStyle(style) || /\bposition\s*:\s*(?:fixed|sticky)\b/i.test(normStyle)) {
      el.removeAttribute('style');
    }
  }
  for (const attr of SVG_URL_ATTRS) {
    const val = el.getAttribute(attr);
    if (val && isUnsafeCssStyle(val)) el.removeAttribute(attr);
  }
  if (tag === 'img') {
    const src = (el.getAttribute('src') ?? '').trim();
    // Main-window CSP & privacy: only allow inline data:image/* in sanitized HTML output
    if (!/^data:image\/(?:png|jpe?g|gif|webp|bmp|svg\+xml);/i.test(src)) {
      el.removeAttribute('src');
      el.setAttribute('data-blocked-img', '1');
    }
  } else {
    el.removeAttribute('src');
  }
  if (tag === 'a') {
    const href = (el.getAttribute('href') ?? '').trim();
    if (!/^(?:https?:\/\/|mailto:|#)/i.test(href)) {
      el.removeAttribute('href');
    } else {
      el.setAttribute('rel', 'noopener noreferrer');
    }
  } else {
    el.removeAttribute('href');
  }
});

function sanitizeNotebookHtml(rawHtml: string): string {
  if (!nbHtmlPurify) return '';
  return nbHtmlPurify.sanitize(rawHtml, {
    ALLOWED_TAGS: SAFE_HTML_TAGS,
    ALLOWED_ATTR: SAFE_HTML_ATTRS,
    FORBID_TAGS: ['script', 'style', 'iframe', 'object', 'embed', 'form', 'input', 'textarea', 'select', 'button', 'meta', 'link', 'base'],
    ALLOW_DATA_ATTR: false,
  });
}

// ---------- Safe VDOM (`application/vdom.v1+json`) React Builder ----------

const VDOM_ALLOWED_TAGS = new Set([
  'div',
  'span',
  'p',
  'br',
  'hr',
  'h1',
  'h2',
  'h3',
  'h4',
  'h5',
  'h6',
  'ul',
  'ol',
  'li',
  'dl',
  'dt',
  'dd',
  'pre',
  'code',
  'blockquote',
  'em',
  'strong',
  'b',
  'i',
  'u',
  's',
  'del',
  'sub',
  'sup',
  'small',
  'mark',
  'a',
  'img',
  'table',
  'thead',
  'tbody',
  'tfoot',
  'tr',
  'th',
  'td',
  'caption',
  'details',
  'summary',
  'figure',
  'figcaption',
]);

const VDOM_VOID_TAGS = new Set(['br', 'hr', 'img']);

function toCamelCssProp(k: string): string {
  return k.replace(/-([a-z])/g, (_, ch: string) => ch.toUpperCase());
}

function sanitizeVdomStyle(raw: unknown): CSSProperties | undefined {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return undefined;
  const out: Record<string, string | number> = {};
  for (const [k, v] of Object.entries(raw as Record<string, unknown>)) {
    if (typeof v !== 'string' && typeof v !== 'number') continue;
    const str = String(v);
    if (isUnsafeCssStyle(str)) continue;
    const prop = toCamelCssProp(k.trim());
    if (!/^[a-zA-Z][a-zA-Z0-9]*$/.test(prop)) continue;
    const normVal = normalizeCssForFilter(str).trim();
    if (prop === 'position' && /^(?:fixed|sticky)$/i.test(normVal)) continue;
    out[prop] = v;
  }
  return Object.keys(out).length > 0 ? (out as CSSProperties) : undefined;
}

function buildVdomNode(
  node: unknown,
  key: string | number,
  depth: number,
  budget: { count: number },
): ReactNode {
  if (node === null || node === undefined || typeof node === 'boolean') return null;
  if (depth > VDOM_MAX_DEPTH || budget.count >= VDOM_MAX_NODES) return null;
  if (typeof node === 'string' || typeof node === 'number') {
    budget.count += 1;
    return String(node);
  }
  if (Array.isArray(node)) {
    budget.count += 1;
    const items: ReactNode[] = [];
    for (let idx = 0; idx < node.length; idx++) {
      if (budget.count >= VDOM_MAX_NODES) break;
      const built = buildVdomNode(node[idx], `${key}-${idx}`, depth + 1, budget);
      if (built !== null && built !== undefined) items.push(built);
    }
    return items;
  }
  if (typeof node !== 'object') return null;
  budget.count += 1;

  const obj = node as { tagName?: unknown; attributes?: unknown; children?: unknown };
  const rawTag = typeof obj.tagName === 'string' ? obj.tagName.trim().toLowerCase() : '';
  if (!VDOM_ALLOWED_TAGS.has(rawTag)) {
    // Gracefully render children of disallowed non-script wrappers (skip script/style/iframe trees entirely)
    if (rawTag === 'script' || rawTag === 'style' || rawTag === 'iframe' || rawTag === 'object' || rawTag === 'embed') {
      return null;
    }
    return obj.children ? buildVdomNode(obj.children, `${key}-c`, depth + 1, budget) : null;
  }

  const attrs =
    obj.attributes && typeof obj.attributes === 'object' && !Array.isArray(obj.attributes)
      ? (obj.attributes as Record<string, unknown>)
      : {};

  const safeProps: Record<string, unknown> = { key };
  for (const [k, v] of Object.entries(attrs)) {
    const lk = k.toLowerCase();
    if (lk.startsWith('on') || lk === 'dangerouslysetinnerhtml' || lk === 'srcdoc') continue;
    if (lk === 'class' || lk === 'classname') {
      if (typeof v === 'string') safeProps.className = v;
    } else if (lk === 'title' || lk === 'alt' || lk === 'align' || lk === 'scope') {
      if (typeof v === 'string') safeProps[lk] = v;
    } else if (lk === 'colspan' || lk === 'rowspan') {
      const n = Number(v);
      if (Number.isInteger(n) && n > 0 && n <= 100) safeProps[lk === 'colspan' ? 'colSpan' : 'rowSpan'] = n;
    } else if (lk === 'width' || lk === 'height') {
      if (typeof v === 'number' || typeof v === 'string') safeProps[lk] = v;
    } else if (lk === 'open' && rawTag === 'details') {
      safeProps.open = Boolean(v);
    } else if (lk === 'href' && rawTag === 'a' && typeof v === 'string') {
      if (/^(?:https?:\/\/|mailto:|#)/i.test(v.trim())) {
        safeProps.href = v.trim();
        safeProps.rel = 'noopener noreferrer';
      }
    } else if (lk === 'src' && rawTag === 'img' && typeof v === 'string') {
      if (/^data:image\/(?:png|jpe?g|gif|webp|bmp|svg\+xml);/i.test(v.trim())) {
        safeProps.src = v.trim();
      }
    } else if (lk === 'style') {
      const st = sanitizeVdomStyle(v);
      if (st) safeProps.style = st;
    }
  }

  if (VDOM_VOID_TAGS.has(rawTag)) {
    return createElement(rawTag, safeProps);
  }
  const children = obj.children !== undefined ? buildVdomNode(obj.children, `${key}-ch`, depth + 1, budget) : null;
  return createElement(rawTag, safeProps, children);
}

// ---------- Shared ANSI Text Helper ----------

function AnsiText({ text }: { text: string }) {
  const spans = useMemo(() => parseAnsi(text), [text]);
  return (
    <>
      {spans.map((span, i) => (
        <span key={i} style={span.style}>
          {span.text}
        </span>
      ))}
    </>
  );
}

// ---------- Shared Rich Markdown Body (reused by Markdown Cells & `text/markdown` Outputs) ----------

function sanitizeSvgForAttachment(rawSvg: string): string | null {
  if (svgHasScripts(rawSvg)) return null;
  return sanitizeDeclarativeSvg(rawSvg)?.svg ?? null;
}

function highlightDomQuery(root: HTMLElement, query: string) {
  const trimmed = query.trim();
  if (!trimmed) return;
  const lower = trimmed.toLowerCase();
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
    acceptNode(node) {
      const parent = node.parentElement;
      if (!parent) return NodeFilter.FILTER_REJECT;
      if (parent.closest('.katex, style, script, mark.nb-find-hit, button')) return NodeFilter.FILTER_REJECT;
      return (node.nodeValue ?? '').toLowerCase().includes(lower) ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP;
    },
  });
  const textNodes: Text[] = [];
  let cur = walker.nextNode();
  while (cur && textNodes.length < 200) {
    textNodes.push(cur as Text);
    cur = walker.nextNode();
  }
  for (const node of textNodes) {
    const val = node.nodeValue ?? '';
    const hay = val.toLowerCase();
    const frag = document.createDocumentFragment();
    let pos = 0;
    let idx = hay.indexOf(lower, pos);
    while (idx >= 0) {
      if (idx > pos) frag.append(document.createTextNode(val.slice(pos, idx)));
      const mark = document.createElement('mark');
      mark.className = 'nb-find-hit';
      mark.textContent = val.slice(idx, idx + trimmed.length);
      frag.append(mark);
      pos = idx + trimmed.length;
      idx = hay.indexOf(lower, pos);
    }
    if (pos < val.length) frag.append(document.createTextNode(val.slice(pos)));
    node.parentNode?.replaceChild(frag, node);
  }
}

export function NotebookMarkdownBody({
  markdown,
  attachments,
  onResolveImage,
  onOpenNoteLink,
  onOpenWikilink,
  onOpenFileLink,
  searchQuery,
  className = '',
}: {
  markdown: string;
  attachments?: NotebookAttachments;
  onResolveImage?: (relPath: string) => Promise<string | null>;
  searchQuery?: string;
  className?: string;
} & NotebookMarkdownLinkHandlers) {
  const [, lang] = useLang();
  const [, dark] = useTheme();
  const rootRef = useRef<HTMLDivElement>(null);
  const copiedUntilRef = useRef(new Map<string, number>());
  const copyTimersRef = useRef(new Map<string, ReturnType<typeof setTimeout>>());
  const [expandedTable, setExpandedTable] = useState<HTMLTableElement | null>(null);
  const [katexReady, setKatexReady] = useState(() => getKatexSync() !== null);

  const resolvedSource = useMemo(
    () => inlineMarkdownAttachments(markdown, attachments, sanitizeSvgForAttachment),
    [markdown, attachments],
  );

  const rendered = useMemo(
    () => renderDiagramMarkdown(resolvedSource, { extraExtensions: [createNoteReadExtensions()] }),
    [resolvedSource],
  );

  useEffect(() => {
    if (rendered.maths.length > 0 && !katexReady) {
      void loadKatex()
        .then(() => setKatexReady(true))
        .catch(() => {});
    }
  }, [rendered.maths.length, katexReady]);

  useEffect(() => {
    const root = rootRef.current;
    if (!root) return;
    let alive = true;
    const blobUrls: string[] = [];

    root.replaceChildren(rendered.cloneContent());

    // Hydrate KaTeX formulas
    if (rendered.maths.length > 0) {
      hydrateMath(root, rendered.marker, rendered.maths, {
        copiedUntil: copiedUntilRef.current,
        withCopy: true,
      });
    }

    // Hydrate Mermaid diagrams into safe sanitized SVG Blob <img>
    if (rendered.diagrams.length > 0) {
      root.querySelectorAll<HTMLElement>(`[data-diagram="${rendered.marker}"]`).forEach((el) => {
        const idx = Number(el.dataset.index);
        const item = rendered.diagrams[idx];
        if (!item) return;
        el.className = 'nb-md-diagram';
        el.textContent = t('renderingDiagram');
        void renderDiagram(item.source, dark, 'Inter, sans-serif', 13)
          .then((res) => {
            if (!alive || !res.svg) return;
            const url = URL.createObjectURL(new Blob([res.svg], { type: 'image/svg+xml' }));
            blobUrls.push(url);
            const img = document.createElement('img');
            img.src = url;
            img.alt = t('mermaidDiagram');
            img.className = 'nb-md-diagram-img';
            img.onclick = (e) => {
              e.stopPropagation();
              openImage(url);
            };
            img.oncontextmenu = (e) => {
              e.preventDefault();
              e.stopPropagation();
              imageMenu(e, url);
            };
            el.replaceChildren(img);
          })
          .catch(() => {
            if (!alive) return;
            const pre = document.createElement('pre');
            const code = document.createElement('code');
            code.textContent = item.source;
            pre.append(code);
            el.replaceChildren(pre);
          });
      });
    }

    // Hydrate `yi-note://` chips (`a.md-note`) with inline note/notebook icons
    hydrateNoteLinks(root);

    // Hydrate relative/Vault & web images inside `.md-rimg` placeholders
    const showImgFallback = (el: HTMLElement, srcAttr: string, altAttr: string) => {
      const span = document.createElement('span');
      span.className = 'nb-md-img-fallback';
      span.textContent = altAttr || srcAttr;
      span.title = srcAttr;
      el.replaceChildren(span);
    };

    root.querySelectorAll<HTMLElement>('.md-rimg').forEach((el) => {
      const srcAttr = el.dataset.src ?? '';
      const altAttr = el.dataset.alt ?? '';
      if (!srcAttr) return;
      if (/^https?:\/\//i.test(srcAttr)) {
        hydrateWebImage(el, srcAttr, altAttr);
        return;
      }
      if (!onResolveImage) {
        showImgFallback(el, srcAttr, altAttr);
        return;
      }
      void onResolveImage(srcAttr)
        .then((url) => {
          if (!alive) return;
          if (!url) {
            showImgFallback(el, srcAttr, altAttr);
            return;
          }
          const img = document.createElement('img');
          img.src = url;
          img.alt = altAttr;
          img.className = 'nb-md-img';
          img.onclick = (e) => {
            e.stopPropagation();
            openImage(url);
          };
          img.oncontextmenu = (e) => {
            e.preventDefault();
            e.stopPropagation();
            imageMenu(e, url);
          };
          el.replaceChildren(img);
        })
        .catch(() => {
          if (alive) showImgFallback(el, srcAttr, altAttr);
        });
    });

    // Enable lightbox & context menu on inline data:image/* attachments
    root.querySelectorAll<HTMLImageElement>('img').forEach((img) => {
      if (img.onclick) return;
      const src = img.getAttribute('src') ?? '';
      if (!src) return;
      img.classList.add('nb-md-img');
      img.onclick = (e) => {
        e.stopPropagation();
        openImage(src);
      };
      img.oncontextmenu = (e) => {
        e.preventDefault();
        e.stopPropagation();
        imageMenu(e, src);
      };
    });

    enhanceTables(root, copiedUntilRef.current, true, true);

    if (searchQuery) {
      highlightDomQuery(root, searchQuery);
    }

    return () => {
      alive = false;
      for (const u of blobUrls) URL.revokeObjectURL(u);
    };
  }, [rendered, dark, katexReady, onResolveImage, searchQuery, lang]);

  useEffect(() => {
    const timers = copyTimersRef.current;
    return () => {
      for (const timer of timers.values()) clearTimeout(timer);
      timers.clear();
    };
  }, []);

  const handleLinkActivation = (e: {
    target: EventTarget | null;
    metaKey?: boolean;
    ctrlKey?: boolean;
    preventDefault(): void;
    stopPropagation(): void;
  }): boolean => {
    const node = e.target as Node | null;
    const targetEl = node instanceof Element ? node : node?.parentElement ?? null;
    const noteEl = targetEl?.closest?.<HTMLElement>('a.md-note');
    if (noteEl) {
      if (onOpenNoteLink) {
        e.preventDefault();
        e.stopPropagation();
        const vaultId = (noteEl.dataset.noteVault ?? '').trim();
        const notePath = (noteEl.dataset.notePath ?? '').trim();
        const anchor = (noteEl.dataset.noteAnchor ?? '').trim() || undefined;
        if (vaultId && notePath) {
          onOpenNoteLink(vaultId, notePath, anchor, { newView: Boolean(e.metaKey || e.ctrlKey) });
        }
        return true;
      }
      return openNoteLink(e, null);
    }
    const wikiEl = targetEl?.closest?.<HTMLElement>('a.note-read-wikilink');
    if (wikiEl && onOpenWikilink) {
      const target = (wikiEl.dataset.wikilink ?? '').trim();
      if (target) {
        e.preventDefault();
        e.stopPropagation();
        onOpenWikilink(target);
        return true;
      }
    }
    const fileEl = targetEl?.closest?.<HTMLElement>('a.md-file');
    if (fileEl && onOpenFileLink) {
      const filePath = (fileEl.dataset.path ?? '').trim();
      if (filePath) {
        e.preventDefault();
        e.stopPropagation();
        const rawLine = fileEl.dataset.line;
        const line = rawLine ? Number(rawLine) : undefined;
        onOpenFileLink(filePath, Number.isFinite(line) ? line : undefined);
        return true;
      }
    }
    return false;
  };

  return (
    <>
      <div
        ref={rootRef}
        className={`md nb-md-body ${className}`.trim()}
        onClick={(e) => {
          if (
            handleBlockActionClick(e, rootRef.current, copiedUntilRef.current, copyTimersRef.current, (tbl) =>
              setExpandedTable(tbl),
            )
          ) {
            return;
          }
          handleLinkActivation(e);
        }}
        onKeyDown={(e) => {
          if (e.key === 'Enter' || e.key === ' ') {
            handleLinkActivation(e);
          }
        }}
        onContextMenu={(e) => {
          openNoteLinkMenu(e, null);
        }}
      />
      {expandedTable && <TableViewer table={expandedTable} onClose={() => setExpandedTable(null)} />}
    </>
  );
}

// ---------- LaTeX Output (`text/latex`) ----------

function LatexOutput({ raw }: { raw: string }) {
  useLang();
  const [katexMod, setKatexMod] = useState(getKatexSync);
  const [copied, setCopied] = useState(false);

  const parsed = useMemo(() => parseLatexInput(raw), [raw]);

  useEffect(() => {
    if (parsed.mode !== 'katex' || katexMod) return;
    let alive = true;
    void loadKatex()
      .then((mod) => {
        if (alive) setKatexMod(() => mod);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [parsed.mode, katexMod]);

  const renderedHtml = useMemo(() => {
    if (parsed.mode !== 'katex' || !katexMod || !parsed.tex) return null;
    try {
      return katexMod.renderToString(parsed.tex, {
        displayMode: parsed.display,
        throwOnError: false,
        strict: 'ignore',
        trust: false,
        maxSize: 10,
        maxExpand: 1000,
      });
    } catch {
      return null;
    }
  }, [parsed, katexMod]);

  const copyTex = async () => {
    const ok = await writeClipboard(raw);
    if (ok) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  if (parsed.mode === 'markdown') {
    return <NotebookMarkdownBody markdown={parsed.tex} />;
  }

  return (
    <div className="nb-latex-out">
      <button
        type="button"
        className={`nb-out-float-btn ${copied ? 'copied' : ''}`}
        title={copied ? t('copied') : t('copyLatex')}
        aria-label={copied ? t('copied') : t('copyLatex')}
        onClick={() => void copyTex()}
      >
        <Icon name={copied ? 'check' : 'copy'} size={12} />
      </button>
      {renderedHtml ? (
        <div className="nb-latex-scroll" dangerouslySetInnerHTML={{ __html: renderedHtml }} />
      ) : (
        <pre className="nb-plain-pre mono">{raw}</pre>
      )}
    </div>
  );
}

// ---------- Declarative SVG (`image/svg+xml`) via Sanitized Blob -> <img> ----------

function DeclarativeSvgOutput({
  svgText,
  width,
  height,
  unconfined,
}: {
  svgText: string;
  width?: number;
  height?: number;
  unconfined?: boolean;
}) {
  useLang();
  const sanitized = useMemo(() => sanitizeDeclarativeSvg(svgText), [svgText]);
  const [blobUrl, setBlobUrl] = useState<string | null>(null);

  useEffect(() => {
    if (!sanitized) {
      setBlobUrl(null);
      return;
    }
    const url = URL.createObjectURL(new Blob([sanitized.svg], { type: 'image/svg+xml' }));
    setBlobUrl(url);
    return () => URL.revokeObjectURL(url);
  }, [sanitized]);

  if (!sanitized || !blobUrl) {
    return <div className="nb-out-notice">{t('svgRenderFailed')}</div>;
  }

  const style: CSSProperties = {
    ...(width ? { width } : {}),
    ...(height ? { height } : {}),
    ...(unconfined ? { maxWidth: 'none' } : { maxWidth: '100%' }),
  };

  return (
    <div className={`nb-img-out ${unconfined ? 'is-unconfined' : ''}`}>
      <img
        src={blobUrl}
        alt={t('svgOutputAlt')}
        className="nb-img-el"
        style={style}
        onClick={() => openImage(blobUrl)}
        onContextMenu={(e) => {
          e.preventDefault();
          e.stopPropagation();
          imageMenu(e, blobUrl);
        }}
      />
    </div>
  );
}

// ---------- Raster Image (`image/png|jpeg|gif|webp`) ----------

const SAFE_RASTER_DATA_URL_RE = /^data:image\/(?:png|jpe?g|gif|webp|bmp);base64,[A-Za-z0-9+/=\s]+$/i;
const SAFE_RASTER_MIME_RE = /^image\/(?:png|jpe?g|gif|webp|bmp)$/i;
const PURE_BASE64_RE = /^[A-Za-z0-9+/=]+$/;

function RasterImageOutput({
  mime,
  rawVal,
  width,
  height,
  unconfined,
  needsBackground,
}: {
  mime: string;
  rawVal: unknown;
  width?: number;
  height?: number;
  unconfined?: boolean;
  needsBackground?: 'light' | 'dark';
}) {
  useLang();
  const src = useMemo(() => {
    const raw = normalizeMultiline(rawVal).trim();
    if (!raw) return '';
    if (/^data:/i.test(raw)) {
      if (!SAFE_RASTER_DATA_URL_RE.test(raw)) return '';
      const comma = raw.indexOf(',');
      const b64 = raw.slice(comma + 1).replace(/\s+/g, '');
      if (!b64 || !PURE_BASE64_RE.test(b64)) return '';
      return `${raw.slice(0, comma + 1)}${b64}`;
    }
    if (!SAFE_RASTER_MIME_RE.test(mime)) return '';
    const cleanB64 = raw.replace(/\s+/g, '');
    if (!cleanB64 || !PURE_BASE64_RE.test(cleanB64)) return '';
    return `data:${mime};base64,${cleanB64}`;
  }, [mime, rawVal]);

  if (!src) return null;
  const style: CSSProperties = {
    ...(width ? { width } : {}),
    ...(height ? { height } : {}),
    ...(unconfined ? { maxWidth: 'none' } : { maxWidth: '100%' }),
  };

  const bgCls =
    needsBackground === 'light'
      ? 'is-bg-light'
      : needsBackground === 'dark'
        ? 'is-bg-dark'
        : '';

  return (
    <div className={`nb-img-out ${unconfined ? 'is-unconfined' : ''} ${bgCls}`.trim()}>
      <img
        src={src}
        alt={t('imageOutputAlt')}
        className="nb-img-el"
        style={style}
        onClick={() => openImage(src)}
        onContextMenu={(e) => {
          e.preventDefault();
          e.stopPropagation();
          imageMenu(e, src);
        }}
      />
    </div>
  );
}

// ---------- Text / Stream Output (ANSI + \r/\b + 50-line truncation + Word Wrap + Copy) ----------

function StreamOrPlainOutput({
  rawText,
  variant,
}: {
  rawText: string;
  variant: 'stdout' | 'stderr' | 'plain';
}) {
  useLang();
  const [expanded, setExpanded] = useState(false);
  const [wrap, setWrap] = useState(true);
  const [copied, setCopied] = useState(false);

  const normalized = useMemo(() => normalizeTerminalStream(rawText), [rawText]);
  const lines = useMemo(() => normalized.split('\n'), [normalized]);
  const isTruncated = !expanded && lines.length > STREAM_LINE_LIMIT;
  const shownText = useMemo(
    () => (isTruncated ? lines.slice(0, STREAM_LINE_LIMIT).join('\n') : normalized),
    [isTruncated, lines, normalized],
  );

  const doCopy = async () => {
    const ok = await writeClipboard(stripAnsi(normalized));
    if (ok) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  return (
    <div className={`nb-stream-out is-${variant}`}>
      <div className="nb-stream-actions">
        <button
          type="button"
          className={`nb-mini-btn ${wrap ? 'is-active' : ''}`}
          title={wrap ? t('disableWordWrap') : t('enableWordWrap')}
          aria-label={wrap ? t('disableWordWrap') : t('enableWordWrap')}
          aria-pressed={wrap}
          onClick={() => setWrap((w) => !w)}
        >
          <Icon name="wrap" size={12} />
        </button>
        <button
          type="button"
          className={`nb-mini-btn ${copied ? 'copied' : ''}`}
          title={copied ? t('copied') : t('copyOutput')}
          aria-label={copied ? t('copied') : t('copyOutput')}
          onClick={() => void doCopy()}
        >
          <Icon name={copied ? 'check' : 'copy'} size={12} />
        </button>
      </div>
      <pre className={`nb-stream-pre mono ${wrap ? 'is-wrap' : 'is-nowrap'}`}>
        <AnsiText text={shownText} />
      </pre>
      {lines.length > STREAM_LINE_LIMIT && (
        <div className="nb-stream-trunc">
          <button type="button" className="nb-inline-link" onClick={() => setExpanded((e) => !e)}>
            {expanded
              ? t('showFewerLines', { limit: STREAM_LINE_LIMIT })
              : t('showAllLines', { count: lines.length })}
          </button>
        </div>
      )}
    </div>
  );
}

// ---------- Error Output (`ename: evalue` + ANSI Traceback + Folding + Copy) ----------

function ErrorOutputView({ output }: { output: NotebookErrorOutput }) {
  useLang();
  const [copied, setCopied] = useState(false);

  const frames = useMemo(() => {
    if (isOutputRef(output.traceback)) return [];
    return Array.isArray(output.traceback) ? output.traceback : [];
  }, [output.traceback]);

  const [collapsed, setCollapsed] = useState(() => frames.length > TRACEBACK_COLLAPSE_THRESHOLD);

  const fullPlain = useMemo(() => {
    const header = [output.ename, output.evalue].filter(Boolean).join(': ');
    const tb = frames.map(stripAnsi).join('\n');
    return tb ? `${header}\n${tb}` : header;
  }, [output.ename, output.evalue, frames]);

  const copyTraceback = async () => {
    const ok = await writeClipboard(fullPlain);
    if (ok) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } else {
      toast(t('copyFailed'), 'error');
    }
  };

  return (
    <div className="nb-error-out">
      <div className="nb-error-head">
        <div className="nb-error-title mono">
          <span className="nb-error-name">{output.ename || 'Error'}</span>
          {output.evalue ? (
            <>
              <span>: </span>
              <span className="nb-error-val">{output.evalue}</span>
            </>
          ) : null}
        </div>
        <div className="nb-error-actions">
          {frames.length > 0 && (
            <button
              type="button"
              className="nb-mini-btn"
              onClick={() => setCollapsed((c) => !c)}
            >
              <Icon name={collapsed ? 'chevron' : 'down'} size={12} />
              <span>{collapsed ? t('expandTraceback', { count: frames.length }) : t('collapseTraceback')}</span>
            </button>
          )}
          <button
            type="button"
            className={`nb-mini-btn ${copied ? 'copied' : ''}`}
            title={copied ? t('copied') : t('copyTraceback')}
            onClick={() => void copyTraceback()}
          >
            <Icon name={copied ? 'check' : 'copy'} size={12} />
            <span>{copied ? t('copied') : t('copyTraceback')}</span>
          </button>
        </div>
      </div>
      {frames.length > 0 && !collapsed && (
        <pre className="nb-error-tb mono">
          <AnsiText text={frames.join('\n')} />
        </pre>
      )}
    </div>
  );
}

// ---------- Detached Output (`__yiOutputRef`) Viewport Lazy Loader ----------

function DetachedOutputGate({
  outputRef,
  resolvedCache,
  reloadGen,
  onLoadOutput,
  onConflictReload,
  children,
}: {
  outputRef: NotebookOutputRef;
  resolvedCache: Map<string, ResolvedOutputEntry>;
  reloadGen: number;
  onLoadOutput?: OutputLoader;
  onConflictReload?: () => void;
  children: (resolved: ResolvedOutputEntry) => ReactNode;
}) {
  useLang();
  const cacheKey = `${outputRef.id}:${outputRef.sha256}`;
  const [entry, setEntry] = useState<ResolvedOutputEntry | null>(() => resolvedCache.get(cacheKey) ?? null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [retryGen, setRetryGen] = useState(0);
  const slotRef = useRef<HTMLDivElement>(null);
  const triggeredRef = useRef(false);
  const mountedRef = useRef(true);
  const reqSeqRef = useRef(0);
  const activeCacheKeyRef = useRef(cacheKey);
  activeCacheKeyRef.current = cacheKey;
  const hadConflictRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadNow = useCallback(async () => {
    const reqKey = cacheKey;
    const cached = resolvedCache.get(reqKey);
    if (cached) {
      if (mountedRef.current && activeCacheKeyRef.current === reqKey) {
        hadConflictRef.current = false;
        setEntry(cached);
        setError(null);
        setLoading(false);
      }
      return;
    }
    if (!onLoadOutput) return;
    const seq = ++reqSeqRef.current;
    setLoading(true);
    setError(null);
    try {
      const res = await onLoadOutput(outputRef);
      if (res) {
        resolvedCache.set(reqKey, res);
      }
      if (!mountedRef.current || reqSeqRef.current !== seq || activeCacheKeyRef.current !== reqKey) {
        return;
      }
      if (res) {
        hadConflictRef.current = false;
        setEntry(res);
      } else {
        setError(t('detachedOutputUnavailable'));
      }
    } catch (e) {
      if (!mountedRef.current || reqSeqRef.current !== seq || activeCacheKeyRef.current !== reqKey) {
        return;
      }
      if (isConflict(e)) {
        hadConflictRef.current = true;
        onConflictReload?.();
        setError(t('detachedOutputConflict'));
      } else {
        setError(trErr(e).replace(/^Error:\s*/, '') || t('detachedOutputLoadFailed'));
      }
    } finally {
      if (mountedRef.current && reqSeqRef.current === seq && activeCacheKeyRef.current === reqKey) {
        setLoading(false);
      }
    }
  }, [cacheKey, outputRef, onLoadOutput, onConflictReload, resolvedCache]);

  // Reset local state if cacheKey changes (different outputRef)
  useEffect(() => {
    reqSeqRef.current += 1;
    hadConflictRef.current = false;
    const cached = resolvedCache.get(cacheKey) ?? null;
    setEntry(cached);
    setError(null);
    setLoading(false);
    triggeredRef.current = cached !== null;
  }, [cacheKey, resolvedCache]);

  // Automatically re-arm fetch after parent completes a CONFLICT reload (fresh raw or fresh onLoadOutput etag)
  useEffect(() => {
    if (!hadConflictRef.current || entry) return;
    hadConflictRef.current = false;
    triggeredRef.current = false;
    setError(null);
    setRetryGen((n) => n + 1);
  }, [reloadGen, onLoadOutput, entry]);

  // Automatically hydrate when scrolled near viewport
  useEffect(() => {
    if (entry || !onLoadOutput || triggeredRef.current) return;
    const el = slotRef.current;
    if (!el || typeof IntersectionObserver === 'undefined') {
      triggeredRef.current = true;
      void loadNow();
      return;
    }
    const io = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting) && !triggeredRef.current) {
          triggeredRef.current = true;
          io.disconnect();
          void loadNow();
        }
      },
      { rootMargin: '300px' },
    );
    io.observe(el);
    return () => io.disconnect();
  }, [entry, onLoadOutput, loadNow, retryGen]);

  if (entry) {
    return <>{children(entry)}</>;
  }

  return (
    <div ref={slotRef} className="nb-detached-card">
      <div className="nb-detached-info">
        {loading ? <span className="spinner mini" /> : <Icon name="layers" size={14} />}
        <span>
          {loading
            ? t('loadingLargeOutput', { size: fmtSize(outputRef.bytes) })
            : error
              ? error
              : t('detachedLargeOutput', { mime: outputRef.mime, size: fmtSize(outputRef.bytes) })}
        </span>
      </div>
      {!loading && onLoadOutput && (
        <button
          type="button"
          className="btn xs"
          onClick={() => {
            triggeredRef.current = true;
            void loadNow();
          }}
        >
          {error ? t('retryLoadOutput') : t('loadOutput')}
        </button>
      )}
    </div>
  );
}

// ---------- Rich MIME Bundle Renderer (`display_data` / `execute_result`) ----------

function parseMaybeJson(val: unknown): unknown {
  if (typeof val === 'string') {
    try {
      return JSON.parse(val);
    } catch {
      return val;
    }
  }
  if (Array.isArray(val) && val.every((x) => typeof x === 'string')) {
    const joined = val.join('');
    try {
      return JSON.parse(joined);
    } catch {
      return val;
    }
  }
  return val;
}

function readImageMeta(metadata: Record<string, unknown> | undefined, mime: string) {
  const perMime =
    metadata && typeof metadata[mime] === 'object' && metadata[mime] !== null
      ? (metadata[mime] as Record<string, unknown>)
      : undefined;
  const width = typeof perMime?.width === 'number' && perMime.width > 0 ? perMime.width : undefined;
  const height = typeof perMime?.height === 'number' && perMime.height > 0 ? perMime.height : undefined;
  const unconfined = Boolean(perMime?.unconfined);
  const bg = metadata?.needs_background;
  const needsBackground: 'light' | 'dark' | undefined = bg === 'light' || bg === 'dark' ? bg : undefined;
  return { width, height, unconfined, needsBackground };
}

function renderMimeLabel(mime: string): string {
  const key = getMimeLabelKey(mime);
  switch (key) {
    case 'mimePlotly':
      return t('mimePlotly');
    case 'mimePlotlyHtml':
      return t('mimePlotlyHtml');
    case 'mimeVega':
      return t('mimeVega');
    case 'mimeVegaLite':
      return t('mimeVegaLite');
    case 'mimeGeoJson':
      return t('mimeGeoJson');
    case 'mimeVdom':
      return t('mimeVdom');
    case 'mimeHtml':
      return t('mimeHtml');
    case 'mimeSvg':
      return t('mimeSvg');
    case 'mimeImage':
      return t('mimeImage');
    case 'mimeMarkdown':
      return t('mimeMarkdown');
    case 'mimeLatex':
      return t('mimeLatex');
    case 'mimeJson':
      return t('mimeJson');
    case 'mimePlainText':
      return t('mimePlainText');
    case 'mimeWidget':
      return t('mimeWidget');
    default:
      return mime;
  }
}

const ResolvedMimeContent = memo(function ResolvedMimeContent({
  mime,
  value,
  metadata,
  attachments,
  fallbackMime,
  onSwitchStatic,
  onSelectMime,
  onResolveImage,
  onOpenNoteLink,
  onOpenWikilink,
  onOpenFileLink,
  searchQuery,
  frameExtraActions,
}: {
  mime: string;
  value: unknown;
  metadata?: Record<string, unknown>;
  attachments?: NotebookAttachments;
  fallbackMime: string | null;
  onSwitchStatic?: () => void;
  onSelectMime: (nextMime: string) => void;
  onResolveImage?: (relPath: string) => Promise<string | null>;
  searchQuery?: string;
  frameExtraActions?: ReactNode;
} & NotebookMarkdownLinkHandlers) {
  useLang();

  const needsJsonParse =
    isPlotlyJsonMime(mime) ||
    isVegaMime(mime) ||
    isGeoJsonMime(mime) ||
    isVdomMime(mime) ||
    mime === 'application/json' ||
    isWidgetMime(mime);

  const parsedJson = useMemo(() => (needsJsonParse ? parseMaybeJson(value) : null), [needsJsonParse, value]);

  const htmlPayload = useMemo(() => {
    if (mime !== 'text/html') return null;
    const rawHtml = normalizeMultiline(value);
    const scripted = htmlHasScripts(rawHtml);
    return {
      rawHtml,
      scripted,
      cleanHtml: scripted ? '' : sanitizeNotebookHtml(rawHtml),
    };
  }, [mime, value]);

  const vdomNode = useMemo(() => {
    if (!isVdomMime(mime)) return null;
    const budget = { count: 0 };
    return buildVdomNode(parsedJson, 'vdom-root', 0, budget);
  }, [mime, parsedJson]);

  const imgMeta = useMemo(() => readImageMeta(metadata, mime), [metadata, mime]);

  if (isRasterImageMime(mime)) {
    return (
      <RasterImageOutput
        mime={mime}
        rawVal={value}
        width={imgMeta.width}
        height={imgMeta.height}
        unconfined={imgMeta.unconfined}
        needsBackground={imgMeta.needsBackground}
      />
    );
  }

  if (mime === 'image/svg+xml') {
    const svgText = normalizeMultiline(value);
    if (svgHasScripts(svgText)) {
      return <NotebookSandboxOutput key={mime} mode="svg" source={svgText} extraActions={frameExtraActions} />;
    }
    return (
      <DeclarativeSvgOutput
        svgText={svgText}
        width={imgMeta.width}
        height={imgMeta.height}
        unconfined={imgMeta.unconfined}
      />
    );
  }

  if (mime === 'text/markdown') {
    return (
      <NotebookMarkdownBody
        markdown={normalizeMultiline(value)}
        attachments={attachments}
        onResolveImage={onResolveImage}
        onOpenNoteLink={onOpenNoteLink}
        onOpenWikilink={onOpenWikilink}
        onOpenFileLink={onOpenFileLink}
        searchQuery={searchQuery}
      />
    );
  }

  if (mime === 'text/latex') {
    return <LatexOutput raw={normalizeMultiline(value)} />;
  }

  if (mime === 'text/html' && htmlPayload) {
    if (htmlPayload.scripted) {
      return (
        <NotebookSandboxOutput
          key={mime}
          mode="html"
          source={htmlPayload.rawHtml}
          onSwitchStatic={onSwitchStatic}
          extraActions={frameExtraActions}
        />
      );
    }
    return (
      <div
        className="nb-html-out"
        dangerouslySetInnerHTML={{ __html: htmlPayload.cleanHtml }}
      />
    );
  }

  if (isPlotlyJsonMime(mime)) {
    return (
      <NotebookSandboxOutput
        key={mime}
        mode="plotly"
        spec={parsedJson}
        onSwitchStatic={onSwitchStatic}
        extraActions={frameExtraActions}
      />
    );
  }

  if (isPlotlyHtmlMime(mime)) {
    return (
      <NotebookSandboxOutput
        key={mime}
        mode="html"
        badgeLabel="Plotly"
        source={normalizeMultiline(value)}
        onSwitchStatic={onSwitchStatic}
        extraActions={frameExtraActions}
      />
    );
  }

  if (isVegaMime(mime)) {
    const isLite = /vegalite/i.test(mime);
    return (
      <NotebookSandboxOutput
        key={mime}
        mode="vega"
        badgeLabel={isLite ? 'Vega-Lite' : 'Vega'}
        spec={parsedJson}
        onSwitchStatic={onSwitchStatic}
        extraActions={frameExtraActions}
      />
    );
  }

  if (isGeoJsonMime(mime)) {
    return <NotebookGeoJsonView data={parsedJson} />;
  }

  if (isVdomMime(mime)) {
    return <div className="nb-vdom-out">{vdomNode}</div>;
  }

  if (mime === 'application/json') {
    return <NotebookJsonTree data={parsedJson} />;
  }

  if (isWidgetMime(mime)) {
    const w = parsedJson as { model_id?: unknown } | null;
    const modelId = w && typeof w === 'object' && typeof w.model_id === 'string' ? w.model_id : '';
    return (
      <div className="nb-widget-card">
        <div className="nb-widget-head">
          <Icon name="plug" size={14} />
          <span>{t('widgetStaticNotice')}</span>
          {modelId && <span className="nb-widget-id mono">{modelId.slice(0, 12)}</span>}
        </div>
        {fallbackMime && (
          <button
            type="button"
            className="btn xs"
            onClick={() => onSelectMime(fallbackMime)}
          >
            {t('switchToFallbackMime', { mime: renderMimeLabel(fallbackMime) })}
          </button>
        )}
      </div>
    );
  }

  // `text/plain` and unknown text/JSON fallback
  const text =
    typeof value === 'string' || Array.isArray(value)
      ? normalizeMultiline(value)
      : JSON.stringify(value, null, 2);
  return <StreamOrPlainOutput rawText={text} variant="plain" />;
});

function RichOutputItem({
  output,
  attachments,
  resolvedCache,
  reloadGen,
  onLoadOutput,
  onConflictReload,
  onResolveImage,
  onOpenNoteLink,
  onOpenWikilink,
  onOpenFileLink,
  searchQuery,
}: {
  output: NotebookDisplayDataOutput | NotebookExecuteResultOutput;
  attachments?: NotebookAttachments;
  resolvedCache: Map<string, ResolvedOutputEntry>;
  reloadGen: number;
  onLoadOutput?: OutputLoader;
  onConflictReload?: () => void;
  onResolveImage?: (relPath: string) => Promise<string | null>;
  searchQuery?: string;
} & NotebookMarkdownLinkHandlers) {
  useLang();
  const [mimeOverride, setMimeOverride] = useState<string | null>(null);
  const selection = useMemo(() => selectPreferredMime(output.data, mimeOverride), [output.data, mimeOverride]);
  const activeMime = selection.mime;
  const staticFallbackMime = selection.staticFallbackMime;

  const handleSwitchStatic = useMemo(
    () => (staticFallbackMime ? () => setMimeOverride(staticFallbackMime) : undefined),
    [staticFallbackMime],
  );

  const handleSelectMime = useCallback((nextMime: string) => {
    setMimeOverride(nextMime);
  }, []);

  const openPresentationMenu = (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    const items: MenuItem[] = selection.availableMimes.map((mime) => ({
      label: renderMimeLabel(mime),
      hint: mime,
      active: mime === activeMime,
      icon: mime === activeMime ? 'check' : undefined,
      run: () => setMimeOverride(mime),
    }));
    openMenu(e, items);
  };

  if (!activeMime) return null;

  const rawValue = output.data[activeMime];
  const ref = getOutputRef(rawValue);
  const execCount = output.output_type === 'execute_result' ? output.execution_count : undefined;
  const rendersOwnFrame =
    !ref &&
    (isPlotlyJsonMime(activeMime) ||
      isPlotlyHtmlMime(activeMime) ||
      isVegaMime(activeMime) ||
      (activeMime === 'text/html' && htmlHasScripts(normalizeMultiline(rawValue))) ||
      (activeMime === 'image/svg+xml' && svgHasScripts(normalizeMultiline(rawValue))));
  const showFullOutBar = !rendersOwnFrame && Boolean(selection.interactiveAvailableMime);
  const showFloatingPresBtn =
    !rendersOwnFrame && !showFullOutBar && selection.availableMimes.length > 1;
  const framePresentationAction =
    rendersOwnFrame && selection.availableMimes.length > 1 ? (
      <button
        type="button"
        title={t('changePresentation')}
        aria-label={t('changePresentation')}
        onClick={openPresentationMenu}
      >
        <Icon name="more" size={14} />
      </button>
    ) : undefined;
  const widgetFallback = selection.availableMimes.find((m) => m !== activeMime) ?? null;

  return (
    <div className="nb-out-item is-rich">
      {execCount !== undefined && (
        <div className="nb-out-prompt mono" aria-hidden="true">
          {execCount !== null ? `Out[${execCount}]:` : 'Out[ ]:'}
        </div>
      )}
      <div className="nb-out-content">
        {showFullOutBar && (
          <div className="nb-out-bar">
            <span className="nb-out-mime-label">{renderMimeLabel(activeMime)}</span>
            <div className="nb-out-bar-actions">
              {selection.interactiveAvailableMime && (
                <button
                  type="button"
                  className="nb-interactive-pill"
                  title={t('switchToInteractive')}
                  onClick={() => setMimeOverride(selection.interactiveAvailableMime)}
                >
                  <Icon name="spark" size={11} />
                  <span>{t('interactiveView')}</span>
                </button>
              )}
              {selection.availableMimes.length > 1 && (
                <button
                  type="button"
                  className="nb-pres-btn"
                  title={t('changePresentation')}
                  aria-label={t('changePresentation')}
                  onClick={openPresentationMenu}
                >
                  <Icon name="more" size={13} />
                </button>
              )}
            </div>
          </div>
        )}
        {showFloatingPresBtn && (
          <button
            type="button"
            className="nb-pres-btn nb-out-float-pres"
            title={t('changePresentation')}
            aria-label={t('changePresentation')}
            onClick={openPresentationMenu}
          >
            <Icon name="more" size={13} />
          </button>
        )}
        {ref ? (
          <DetachedOutputGate
            outputRef={ref}
            resolvedCache={resolvedCache}
            reloadGen={reloadGen}
            onLoadOutput={onLoadOutput}
            onConflictReload={onConflictReload}
          >
            {(resolved) => (
              <ResolvedMimeContent
                mime={resolved.mime || activeMime}
                value={resolved.value}
                metadata={output.metadata}
                attachments={attachments}
                fallbackMime={widgetFallback}
                onSwitchStatic={handleSwitchStatic}
                onSelectMime={handleSelectMime}
                onResolveImage={onResolveImage}
                onOpenNoteLink={onOpenNoteLink}
                onOpenWikilink={onOpenWikilink}
                onOpenFileLink={onOpenFileLink}
                searchQuery={searchQuery}
              />
            )}
          </DetachedOutputGate>
        ) : (
          <ResolvedMimeContent
            mime={activeMime}
            value={rawValue}
            metadata={output.metadata}
            attachments={attachments}
            fallbackMime={widgetFallback}
            onSwitchStatic={handleSwitchStatic}
            onSelectMime={handleSelectMime}
            onResolveImage={onResolveImage}
            onOpenNoteLink={onOpenNoteLink}
            onOpenWikilink={onOpenWikilink}
            onOpenFileLink={onOpenFileLink}
            searchQuery={searchQuery}
            frameExtraActions={framePresentationAction}
          />
        )}
      </div>
    </div>
  );
}

// ---------- Output List Container (merges adjacent same-name streams) ----------

export function NotebookOutputList({
  outputs,
  attachments,
  resolvedCache,
  reloadGen = 0,
  onLoadOutput,
  onConflictReload,
  onResolveImage,
  onOpenNoteLink,
  onOpenWikilink,
  onOpenFileLink,
  searchQuery,
}: {
  outputs: readonly NotebookOutput[];
  attachments?: NotebookAttachments;
  resolvedCache: Map<string, ResolvedOutputEntry>;
  reloadGen?: number;
  onLoadOutput?: OutputLoader;
  onConflictReload?: () => void;
  onResolveImage?: (relPath: string) => Promise<string | null>;
  searchQuery?: string;
} & NotebookMarkdownLinkHandlers) {
  const merged = useMemo(() => mergeAdjacentStreams(outputs), [outputs]);
  if (merged.length === 0) return null;

  return (
    <div className="nb-outputs">
      {merged.map((item) => {
        const out = item.output;
        const key = `${item.originalIndex}-${out.output_type}`;

        if (out.output_type === 'stream') {
          const streamOut = out as NotebookStreamOutput;
          const variant = streamOut.name === 'stderr' ? 'stderr' : 'stdout';
          const ref = getOutputRef(streamOut.text);
          return (
            <div key={key} className="nb-out-item is-stream">
              <div className="nb-out-content">
                {ref ? (
                  <DetachedOutputGate
                    outputRef={ref}
                    resolvedCache={resolvedCache}
                    reloadGen={reloadGen}
                    onLoadOutput={onLoadOutput}
                    onConflictReload={onConflictReload}
                  >
                    {(resolved) => (
                      <StreamOrPlainOutput rawText={normalizeMultiline(resolved.value)} variant={variant} />
                    )}
                  </DetachedOutputGate>
                ) : (
                  <StreamOrPlainOutput rawText={normalizeMultiline(streamOut.text)} variant={variant} />
                )}
              </div>
            </div>
          );
        }

        if (out.output_type === 'error') {
          const errOut = out as NotebookErrorOutput;
          const tbRef = getOutputRef(errOut.traceback);
          return (
            <div key={key} className="nb-out-item is-error">
              <div className="nb-out-content">
                {tbRef ? (
                  <DetachedOutputGate
                    outputRef={tbRef}
                    resolvedCache={resolvedCache}
                    reloadGen={reloadGen}
                    onLoadOutput={onLoadOutput}
                    onConflictReload={onConflictReload}
                  >
                    {(resolved) => (
                      <ErrorOutputView
                        output={{
                          ...errOut,
                          traceback: Array.isArray(resolved.value)
                            ? resolved.value.map(String)
                            : normalizeMultiline(resolved.value).split('\n'),
                        }}
                      />
                    )}
                  </DetachedOutputGate>
                ) : (
                  <ErrorOutputView output={errOut} />
                )}
              </div>
            </div>
          );
        }

        if (out.output_type === 'display_data' || out.output_type === 'execute_result') {
          return (
            <RichOutputItem
              key={key}
              output={out as NotebookDisplayDataOutput | NotebookExecuteResultOutput}
              attachments={attachments}
              resolvedCache={resolvedCache}
              reloadGen={reloadGen}
              onLoadOutput={onLoadOutput}
              onConflictReload={onConflictReload}
              onResolveImage={onResolveImage}
              onOpenNoteLink={onOpenNoteLink}
              onOpenWikilink={onOpenWikilink}
              onOpenFileLink={onOpenFileLink}
              searchQuery={searchQuery}
            />
          );
        }

        return (
          <div key={key} className="nb-out-item is-unknown">
            <div className="nb-out-content">
              <NotebookJsonTree data={out} rootLabel={out.output_type} />
            </div>
          </div>
        );
      })}
    </div>
  );
}
