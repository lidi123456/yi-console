// VS Code Jupyter-aligned MIME priority order, static-first presentation selector,
// and script/MIME classifiers. Pure TypeScript (DOM-free) for direct Node unit testing.

import type { NotebookMimeBundle } from './nbModel.ts';

/** Default MIME presentation priority aligned with VS Code's built-in Jupyter extension. */
export const DEFAULT_MIME_ORDER: readonly string[] = [
  'application/vnd.plotly.v1+json',
  'text/vnd.plotly.v1+html',
  'application/vnd.vega.v5+json',
  'application/vnd.vega.v4+json',
  'application/vnd.vega.v3+json',
  'application/vnd.vega.v2+json',
  'application/vnd.vegalite.v5+json',
  'application/vnd.vegalite.v4+json',
  'application/vnd.vegalite.v3+json',
  'application/vnd.vegalite.v2+json',
  'application/vnd.vegalite.v1+json',
  'application/geo+json',
  'application/vdom.v1+json',
  'text/html',
  'image/svg+xml',
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/gif',
  'text/markdown',
  'text/latex',
  'application/json',
  'text/plain',
  'application/vnd.jupyter.widget-view+json',
] as const;

const MIME_RANK = new Map<string, number>(DEFAULT_MIME_ORDER.map((m, i) => [m, i]));

const STATIC_IMAGE_FALLBACK_ORDER: readonly string[] = [
  'image/png',
  'image/jpeg',
  'image/webp',
  'image/svg+xml',
  'image/gif',
];

export interface MimeSelection {
  /** Selected MIME type to display right now (or `null` when bundle is empty). */
  mime: string | null;
  /** All present MIME types sorted by priority order (for the Change Presentation menu). */
  availableMimes: string[];
  /** Present interactive chart MIME when Static-First selected a sibling static image instead. */
  interactiveAvailableMime: string | null;
  /** Present sibling static image MIME when an interactive chart is active. */
  staticFallbackMime: string | null;
}

export function isPlotlyJsonMime(mime: string): boolean {
  return mime === 'application/vnd.plotly.v1+json';
}

export function isPlotlyHtmlMime(mime: string): boolean {
  return mime === 'text/vnd.plotly.v1+html';
}

export function isVegaMime(mime: string): boolean {
  return /^application\/vnd\.vega(?:lite)?\.v\d+\+json$/i.test(mime);
}

export function isInteractiveChartMime(mime: string): boolean {
  return isPlotlyJsonMime(mime) || isPlotlyHtmlMime(mime) || isVegaMime(mime);
}

export function isRasterImageMime(mime: string): boolean {
  return mime === 'image/png' || mime === 'image/jpeg' || mime === 'image/webp' || mime === 'image/gif';
}

export function isStaticImageMime(mime: string): boolean {
  return isRasterImageMime(mime) || mime === 'image/svg+xml';
}

export function isGeoJsonMime(mime: string): boolean {
  return mime === 'application/geo+json';
}

export function isVdomMime(mime: string): boolean {
  return mime === 'application/vdom.v1+json';
}

export function isWidgetMime(mime: string): boolean {
  return mime === 'application/vnd.jupyter.widget-view+json';
}

/** True when an HTML output contains active scripts, inline tag event handlers, frames, or embedded objects. */
export function htmlHasScripts(html: string): boolean {
  const stripped = html.replace(/<!--[\s\S]*?-->/g, '');
  if (/<script\b/i.test(stripped)) return true;
  if (/<[a-zA-Z][^>]*\son[a-z]+\s*=/i.test(stripped)) return true;
  if (/<(?:iframe|object|embed|applet|base|meta)\b/i.test(stripped)) return true;
  if (/\bjavascript\s*:/i.test(stripped)) return true;
  return false;
}

/** Order all present non-undefined MIME keys in `data` by `DEFAULT_MIME_ORDER`, appending unknown MIMEs alphabetically. */
export function listOrderedMimes(data: NotebookMimeBundle | undefined | null): string[] {
  if (!data || typeof data !== 'object') return [];
  const keys = Object.keys(data).filter((k) => data[k] !== undefined && data[k] !== null);
  return keys.sort((a, b) => {
    const ra = MIME_RANK.get(a);
    const rb = MIME_RANK.get(b);
    if (ra !== undefined && rb !== undefined) return ra - rb;
    if (ra !== undefined) return -1;
    if (rb !== undefined) return 1;
    return a < b ? -1 : a > b ? 1 : 0;
  });
}

/**
 * Select the preferred MIME representation for a cell output bundle.
 * Implements Static-First: when an interactive chart MIME (Plotly / Vega / Vega-Lite) has a sibling
 * static image (`image/png` / `image/jpeg` / `image/webp` / `image/svg+xml` / `image/gif`), renders
 * the static image immediately and exposes `interactiveAvailableMime` so the user can toggle Interactive mode.
 */
export function selectPreferredMime(
  data: NotebookMimeBundle | undefined | null,
  userOverride?: string | null,
): MimeSelection {
  const availableMimes = listOrderedMimes(data);
  if (availableMimes.length === 0 || !data) {
    return {
      mime: null,
      availableMimes: [],
      interactiveAvailableMime: null,
      staticFallbackMime: null,
    };
  }

  const firstInteractive = availableMimes.find(isInteractiveChartMime) ?? null;
  const firstStaticImage = STATIC_IMAGE_FALLBACK_ORDER.find((m) => m in data && data[m] !== undefined && data[m] !== null) ?? null;

  if (userOverride && userOverride in data && data[userOverride] !== undefined && data[userOverride] !== null) {
    const isInteractive = isInteractiveChartMime(userOverride);
    return {
      mime: userOverride,
      availableMimes,
      interactiveAvailableMime: isInteractive ? null : firstInteractive,
      staticFallbackMime: isInteractive ? firstStaticImage : null,
    };
  }

  const top = availableMimes[0];
  if (isInteractiveChartMime(top) && firstStaticImage) {
    return {
      mime: firstStaticImage,
      availableMimes,
      interactiveAvailableMime: top,
      staticFallbackMime: firstStaticImage,
    };
  }

  return {
    mime: top,
    availableMimes,
    interactiveAvailableMime: null,
    staticFallbackMime: isInteractiveChartMime(top) ? firstStaticImage : null,
  };
}

export type MimeLabelKey =
  | 'mimePlotly'
  | 'mimePlotlyHtml'
  | 'mimeVega'
  | 'mimeVegaLite'
  | 'mimeGeoJson'
  | 'mimeVdom'
  | 'mimeHtml'
  | 'mimeSvg'
  | 'mimeImage'
  | 'mimeMarkdown'
  | 'mimeLatex'
  | 'mimeJson'
  | 'mimePlainText'
  | 'mimeWidget';

/** Map a well-known MIME type to its localized label key in `notebook.json`, or `null` for raw MIME display. */
export function getMimeLabelKey(mime: string): MimeLabelKey | null {
  if (isPlotlyJsonMime(mime)) return 'mimePlotly';
  if (isPlotlyHtmlMime(mime)) return 'mimePlotlyHtml';
  if (/^application\/vnd\.vegalite\.v\d+\+json$/i.test(mime)) return 'mimeVegaLite';
  if (/^application\/vnd\.vega\.v\d+\+json$/i.test(mime)) return 'mimeVega';
  if (isGeoJsonMime(mime)) return 'mimeGeoJson';
  if (isVdomMime(mime)) return 'mimeVdom';
  if (mime === 'text/html') return 'mimeHtml';
  if (mime === 'image/svg+xml') return 'mimeSvg';
  if (isRasterImageMime(mime)) return 'mimeImage';
  if (mime === 'text/markdown') return 'mimeMarkdown';
  if (mime === 'text/latex') return 'mimeLatex';
  if (mime === 'application/json') return 'mimeJson';
  if (mime === 'text/plain') return 'mimePlainText';
  if (isWidgetMime(mime)) return 'mimeWidget';
  return null;
}
