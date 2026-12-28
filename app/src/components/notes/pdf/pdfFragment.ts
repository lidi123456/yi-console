// Pure Obsidian-compatible PDF fragment parser & serializer:
// Supports `#page=N`, `#page=N&selection=beginIdx,beginOff,endIdx,endOff`,
// `#page=N&rect=x1,y1,x2,y2`, `#page=N&height=420`, and `#search=term`.

export type PdfSelectionTuple = [number, number, number, number];
export type PdfRectTuple = [number, number, number, number];

export interface ParsedPdfFragment {
  page: number;
  hasExplicitPage: boolean;
  selection?: PdfSelectionTuple;
  rect?: PdfRectTuple;
  height?: number;
  search?: string;
}

function parseNonNegInt(raw: string): number | null {
  const s = raw.trim();
  if (!/^\d+$/.test(s)) return null;
  const n = Number(s);
  return Number.isSafeInteger(n) && n >= 0 ? n : null;
}

function parseFiniteNum(raw: string): number | null {
  const n = Number(raw.trim());
  return Number.isFinite(n) ? n : null;
}

/** Parse an Obsidian PDF anchor fragment (with or without leading `#`). */
export function parsePdfFragment(rawFrag: string | null | undefined): ParsedPdfFragment {
  const clean = (rawFrag ?? '').trim().replace(/^#/, '');
  let page = 1;
  let hasExplicitPage = false;
  let selection: PdfSelectionTuple | undefined;
  let rect: PdfRectTuple | undefined;
  let height: number | undefined;
  let search: string | undefined;

  if (!clean) {
    return { page, hasExplicitPage };
  }

  // Bare integer shorthand (e.g. `#3`)
  if (/^\d+$/.test(clean)) {
    const n = Number(clean);
    if (Number.isSafeInteger(n) && n >= 1) {
      return { page: n, hasExplicitPage: true };
    }
  }

  const pairs = clean.split('&');
  for (const part of pairs) {
    if (!part) continue;
    const eq = part.indexOf('=');
    if (eq < 0) continue;
    const k = part.slice(0, eq).trim().toLowerCase();
    let v = part.slice(eq + 1).trim();
    try {
      v = decodeURIComponent(v);
    } catch {
      // Keep raw value when percent encoding is malformed
    }
    if (k === 'page') {
      const p = parseNonNegInt(v);
      if (p !== null && p >= 1) {
        page = p;
        hasExplicitPage = true;
      }
    } else if (k === 'selection') {
      const nums = v.split(',').map(parseNonNegInt);
      if (nums.length === 4 && nums.every((n): n is number => n !== null)) {
        const [a, b, c, d] = nums;
        if (a < c || (a === c && b <= d)) {
          selection = [a, b, c, d];
        } else {
          selection = [c, d, a, b];
        }
      }
    } else if (k === 'rect') {
      const nums = v.split(',').map(parseFiniteNum);
      if (nums.length === 4 && nums.every((n): n is number => n !== null)) {
        const [rx1, ry1, rx2, ry2] = nums;
        const x1 = Math.min(rx1, rx2);
        const y1 = Math.min(ry1, ry2);
        const x2 = Math.max(rx1, rx2);
        const y2 = Math.max(ry1, ry2);
        if (x2 - x1 >= 1 && y2 - y1 >= 1) {
          rect = [x1, y1, x2, y2];
        }
      }
    } else if (k === 'height') {
      const h = parseNonNegInt(v);
      if (h !== null && h >= 120) {
        height = Math.min(1600, h);
      }
    } else if (k === 'search' && v) {
      search = v;
    }
  }

  return {
    page,
    hasExplicitPage,
    ...(selection ? { selection } : {}),
    ...(rect ? { rect } : {}),
    ...(height !== undefined ? { height } : {}),
    ...(search ? { search } : {}),
  };
}

/** Build a canonical Obsidian PDF fragment string (`page=2&rect=72,540,520,710`). */
export function buildPdfFragment(opts: {
  page: number;
  selection?: PdfSelectionTuple;
  rect?: PdfRectTuple;
  height?: number;
}): string {
  const parts: string[] = [`page=${Math.max(1, Math.floor(opts.page))}`];
  if (opts.selection) {
    parts.push(`selection=${opts.selection.map((n) => Math.max(0, Math.floor(n))).join(',')}`);
  }
  if (opts.rect) {
    parts.push(`rect=${opts.rect.map((n) => Math.round(n)).join(',')}`);
  }
  if (opts.height !== undefined && Number.isFinite(opts.height)) {
    parts.push(`height=${Math.max(120, Math.min(1600, Math.round(opts.height)))}`);
  }
  return parts.join('&');
}

/** Format an Obsidian embed link `![[doc.pdf#page=2&rect=...]]` or wikilink `[[doc.pdf#page=2&selection=...]]`. */
export function formatPdfWikiRef(
  relPath: string,
  opts: {
    page: number;
    selection?: PdfSelectionTuple;
    rect?: PdfRectTuple;
    embed?: boolean;
    alias?: string;
  },
): string {
  const frag = buildPdfFragment({
    page: opts.page,
    selection: opts.selection,
    rect: opts.rect,
  });
  const prefix = opts.embed ? '!' : '';
  const alias = opts.alias?.trim();
  return alias ? `${prefix}[[${relPath}#${frag}|${alias}]]` : `${prefix}[[${relPath}#${frag}]]`;
}

/** Format a quoted PDF excerpt as an Obsidian callout citing the exact page & selection anchor. */
export function formatPdfQuoteCallout(
  relPath: string,
  page: number,
  text: string,
  selection?: PdfSelectionTuple,
): string {
  const fileName = relPath.split('/').pop() || relPath;
  const link = formatPdfWikiRef(relPath, {
    page,
    selection,
    embed: false,
    alias: `${fileName}, p.${page}`,
  });
  const quotedLines = text
    .trim()
    .split(/\r?\n/)
    .map((line) => `> ${line}`)
    .join('\n');
  return `> [!quote] ${link}\n${quotedLines}`;
}

/** Split a wikilink target (`papers/arch.pdf#page=3&rect=...`) into path + parsed fragment. */
export function parsePdfTarget(rawTarget: string): { relPath: string; frag: string; parsed: ParsedPdfFragment } {
  const trimmed = rawTarget.trim();
  const hashIdx = trimmed.indexOf('#');
  const relPath = (hashIdx >= 0 ? trimmed.slice(0, hashIdx) : trimmed).trim();
  const frag = hashIdx >= 0 ? trimmed.slice(hashIdx + 1).trim() : '';
  return { relPath, frag, parsed: parsePdfFragment(frag) };
}
