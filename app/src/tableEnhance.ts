import { writeClipboard, writeRichClipboard } from './clipboard';
import { buildNoteUrl } from './chatNoteParse';
import { getT } from './i18n';
import { observeTableResize } from './resizeObserverPool';
import { toast } from './store';

export { observeTableResize };

const t = getT('chatView');
const COPIED_MS = 1500;

const SVG_NS = 'http://www.w3.org/2000/svg';
export const COPY_PATH = 'M8 8h12v12H8zM4 16V4h12';
export const CHECK_PATH = 'M5 12l5 5L20 7';
export const EXPAND_PATH = 'M14 4h6v6M10 20H4v-6M20 4l-6 6M4 20l6-6';

export function makeSvgIcon(d: string, size = 14): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, 'svg');
  for (const [k, v] of Object.entries({
    width: String(size),
    height: String(size),
    viewBox: '0 0 24 24',
    fill: 'none',
    stroke: 'currentColor',
    'stroke-width': '1.8',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
    class: 'icon',
  }))
    svg.setAttribute(k, v);
  const p = document.createElementNS(SVG_NS, 'path');
  p.setAttribute('d', d);
  svg.append(p);
  return svg;
}

export function setCopyBtnState(btn: HTMLButtonElement, copied: boolean) {
  const kind = btn.dataset.copyKind;
  const idleLabel = kind === 'table' ? t('copyTable') : kind === 'math' ? t('copyFormula') : t('copyCode');
  const label = copied ? t('copied') : idleLabel;
  btn.classList.toggle('copied', copied);
  btn.title = label;
  btn.setAttribute('aria-label', label);
  btn.replaceChildren(makeSvgIcon(copied ? CHECK_PATH : COPY_PATH));
}

export function makeCopyBtn(kind: 'code' | 'table' | 'math', key: string, copied: boolean): HTMLButtonElement {
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = kind === 'table' ? 'copy-float-btn table-copy-btn' : 'copy-float-btn';
  btn.dataset.copyKind = kind;
  btn.dataset.copyKey = key;
  setCopyBtnState(btn, copied);
  return btn;
}

function makeExpandBtn(): HTMLButtonElement {
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.className = 'copy-float-btn table-expand-btn';
  btn.dataset.tableAction = 'expand';
  const label = t('expandTable');
  btn.title = label;
  btn.setAttribute('aria-label', label);
  btn.replaceChildren(makeSvgIcon(EXPAND_PATH));
  return btn;
}

function cellToMarkdown(node: Node): string {
  if (node.nodeType === Node.TEXT_NODE) return node.nodeValue ?? '';
  if (node.nodeType !== Node.ELEMENT_NODE) return '';
  const el = node as HTMLElement;
  if (el.dataset.mathTex != null) {
    return el.dataset.mathDisplay === '1' ? `$$${el.dataset.mathTex}$$` : `$${el.dataset.mathTex}$`;
  }
  const tag = el.tagName.toLowerCase();
  if (tag === 'br') return '<br>';
  if (tag === 'code') return `\`${(el.textContent ?? '').replace(/`/g, '\\`')}\``;
  const inner = Array.from(el.childNodes).map(cellToMarkdown).join('');
  if (tag === 'strong' || tag === 'b') return `**${inner}**`;
  if (tag === 'em' || tag === 'i') return `*${inner}*`;
  if (tag === 'del' || tag === 's') return `~~${inner}~~`;
  if (tag === 'a') {
    if (el.classList.contains('md-note') && el.dataset.noteVault && el.dataset.notePath) {
      const noteUrl = buildNoteUrl(el.dataset.noteVault, el.dataset.notePath, el.dataset.noteAnchor);
      const label = (el.querySelector('.md-note-label')?.textContent ?? inner).trim();
      return label ? `[${label}](${noteUrl})` : noteUrl;
    }
    const href = el.getAttribute('href') ?? el.dataset.path;
    return href ? `[${inner}](${href})` : inner;
  }
  return inner;
}

function escHtml(s: string): string {
  return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}

function cellToHtml(node: Node): string {
  if (node.nodeType === Node.TEXT_NODE) return escHtml(node.nodeValue ?? '');
  if (node.nodeType !== Node.ELEMENT_NODE) return '';
  const el = node as HTMLElement;
  if (el.dataset.mathTex != null) {
    return escHtml(el.dataset.mathDisplay === '1' ? `$$${el.dataset.mathTex}$$` : `$${el.dataset.mathTex}$`);
  }
  const tag = el.tagName.toLowerCase();
  if (tag === 'svg' || el.classList.contains('md-file-icon') || el.classList.contains('md-note-icon')) return '';
  if (tag === 'br') return '<br>';
  if (tag === 'code') return `<code>${escHtml(el.textContent ?? '')}</code>`;
  const inner = Array.from(el.childNodes).map(cellToHtml).join('');
  if (tag === 'strong' || tag === 'b') return `<strong>${inner}</strong>`;
  if (tag === 'em' || tag === 'i') return `<em>${inner}</em>`;
  if (tag === 'del' || tag === 's') return `<del>${inner}</del>`;
  if (tag === 'a') {
    const href = el.getAttribute('href');
    return href ? `<a href="${escHtml(href)}">${inner}</a>` : inner;
  }
  return inner;
}

/** Reconstruct GFM Markdown and clean HTML from a rendered Markdown `<table>` */
export function serializeTable(table: HTMLTableElement): { text: string; html: string } {
  const allRows = Array.from(table.rows);
  if (!allRows.length) return { text: '', html: '' };
  const headRows = table.tHead ? Array.from(table.tHead.rows) : [allRows[0]];
  const headSet = new Set(headRows);
  const bodyRows = allRows.filter((r) => !headSet.has(r));
  const cols = Math.max(1, ...allRows.map((r) => r.cells.length));

  const firstHead = headRows[0];
  const aligns = Array.from({ length: cols }, (_, i) => {
    const c = firstHead?.cells[i] as HTMLElement | undefined;
    const a = (c?.style.textAlign || c?.getAttribute('align') || '').toLowerCase();
    return a === 'center' || a === 'right' || a === 'left' ? a : '';
  });

  const mdRow = (r: HTMLTableRowElement | undefined) =>
    `| ${Array.from({ length: cols }, (_, i) => {
      const cell = r?.cells[i];
      if (!cell) return '';
      return Array.from(cell.childNodes)
        .map(cellToMarkdown)
        .join('')
        .replace(/\r?\n+/g, '<br>')
        .replace(/\|/g, '\\|')
        .trim();
    }).join(' | ')} |`;

  const sepRow = `| ${aligns.map((a) => (a === 'center' ? ':---:' : a === 'right' ? '---:' : a === 'left' ? ':---' : '---')).join(' | ')} |`;
  const mdLines = [mdRow(firstHead), sepRow, ...headRows.slice(1).map(mdRow), ...bodyRows.map(mdRow)];

  const htmlRow = (r: HTMLTableRowElement, cellTag: 'th' | 'td') =>
    `<tr>${Array.from({ length: cols }, (_, i) => {
      const cell = r.cells[i];
      const align = aligns[i] ? ` style="text-align:${aligns[i]}"` : '';
      const inner = cell ? Array.from(cell.childNodes).map(cellToHtml).join('').trim() : '';
      return `<${cellTag}${align}>${inner}</${cellTag}>`;
    }).join('')}</tr>`;
  const html = `<table><thead>${headRows.map((r) => htmlRow(r, 'th')).join('')}</thead>${bodyRows.length ? `<tbody>${bodyRows.map((r) => htmlRow(r, 'td')).join('')}</tbody>` : ''}</table>`;
  return { text: mdLines.join('\n'), html };
}

export async function copyTableElement(table: HTMLTableElement): Promise<boolean> {
  const { text, html } = serializeTable(table);
  if (!text) return false;
  return writeRichClipboard(text, html);
}

/** Handle a click on `.table-expand-btn` or `.copy-float-btn` synchronously so caller link handlers run in the same event turn */
export function handleBlockActionClick(
  e: { target: EventTarget | null; preventDefault(): void; stopPropagation(): void },
  root: HTMLElement | null,
  copiedUntil: Map<string, number>,
  timers: Map<string, ReturnType<typeof setTimeout>>,
  onExpand: (table: HTMLTableElement) => void,
): boolean {
  const target = e.target as Element | null;
  const expandBtn = target?.closest?.<HTMLButtonElement>('button.table-expand-btn');
  if (expandBtn) {
    e.preventDefault();
    e.stopPropagation();
    const table = expandBtn.closest('.md-table-wrap')?.querySelector<HTMLTableElement>('table');
    if (table) onExpand(cloneCleanTable(table));
    return true;
  }
  const copyBtn = target?.closest?.<HTMLButtonElement>('button.copy-float-btn');
  if (!copyBtn) return false;
  e.preventDefault();
  e.stopPropagation();
  const kind = copyBtn.dataset.copyKind;
  const key = copyBtn.dataset.copyKey ?? '';
  let write: Promise<boolean> | null = null;
  if (kind === 'table') {
    const table = copyBtn.closest('.md-table-wrap')?.querySelector<HTMLTableElement>('table');
    if (table) write = copyTableElement(table);
  } else if (kind === 'math') {
    const tex = copyBtn.closest<HTMLElement>('.md-math-wrap')?.dataset.mathTex;
    if (tex != null) write = writeClipboard(tex);
  } else {
    const pre = copyBtn.closest('.md-code-wrap')?.querySelector('pre');
    if (pre) {
      const code = pre.querySelector('code') ?? pre;
      write = writeClipboard((code.textContent ?? '').replace(/\r?\n$/, ''));
    }
  }
  if (!write) return true;
  void write.then((ok) => {
    if (!ok) {
      toast(t('copyFailed'), 'error');
      return;
    }
    copiedUntil.set(key, Date.now() + COPIED_MS);
    setCopyBtnState(copyBtn, true);
    const old = timers.get(key);
    if (old) clearTimeout(old);
    timers.set(
      key,
      setTimeout(() => {
        timers.delete(key);
        copiedUntil.delete(key);
        const live = root?.querySelector<HTMLButtonElement>(`button.copy-float-btn[data-copy-key="${key}"]`);
        if (live) setCopyBtnState(live, false);
      }, COPIED_MS),
    );
  });
  return true;
}

/** Clone a table without transient adaptive sizing so modals or probes start clean */
export function cloneCleanTable(table: HTMLTableElement): HTMLTableElement {
  const clone = table.cloneNode(true) as HTMLTableElement;
  clone.querySelector('colgroup[data-yi-fit]')?.remove();
  clone.style.tableLayout = '';
  clone.style.width = '';
  return clone;
}

/** Sync left/right scroll fade hints on a `.md-table-wrap` */
export function syncTableScrollState(wrap: HTMLElement) {
  const scroll = wrap.querySelector<HTMLElement>('.md-table-scroll');
  if (!scroll) return;
  const maxScroll = scroll.scrollWidth - scroll.clientWidth;
  wrap.classList.toggle('has-scroll-left', maxScroll > 2 && scroll.scrollLeft > 2);
  wrap.classList.toggle('has-scroll-right', maxScroll > 2 && scroll.scrollLeft < maxScroll - 2);
}

function innerContentWidth(el: HTMLElement): number {
  const cs = getComputedStyle(el);
  return el.clientWidth - parseFloat(cs.paddingLeft || '0') - parseFloat(cs.paddingRight || '0');
}

function tagNowrapCode(table: HTMLTableElement) {
  for (const c of table.querySelectorAll('th code, td code')) {
    const txt = (c.textContent ?? '').trim();
    const spaces = txt.match(/\s/g)?.length ?? 0;
    const keepTogether = txt.length > 0 && txt.length <= 22 && !txt.includes(' / ') && spaces <= 1;
    c.classList.toggle('md-code-nowrap', keepTogether);
  }
}

export interface TableMetrics {
  headW: number[];
  maxLineW: number[];
  minTokenW: number[];
  maxCellChars: number[];
}

const MAX_MEASURE_CACHE = 64;
const measureCache = new Map<string, TableMetrics>();
const pendingScrollLeft = new WeakMap<HTMLElement, number>();
const pendingFitRoots = new Map<HTMLElement, boolean>();
let fitMicrotaskScheduled = false;

/** Remember a `.md-table-scroll` horizontal scroll offset to restore right after its replacement `<table>` is fitted */
export function preserveTableScrollLeft(scroll: HTMLElement, scrollLeft: number) {
  if (scrollLeft > 0) pendingScrollLeft.set(scroll, scrollLeft);
  else pendingScrollLeft.delete(scroll);
}

function tableMeasureKey(table: HTMLTableElement): string {
  const cs = getComputedStyle(table);
  let sig = `${cs.fontSize}|${cs.fontFamily}|${table.rows.length}`;
  for (const r of Array.from(table.rows)) {
    for (const c of Array.from(r.cells)) {
      const icons = c.querySelectorAll('.md-file-icon, img, .md-rimg, .katex').length;
      sig += `|${(c.textContent ?? '').trim()}${icons ? `#${icons}` : ''}`;
    }
  }
  return sig;
}

function cacheTableMetrics(key: string, metrics: TableMetrics) {
  if (measureCache.size >= MAX_MEASURE_CACHE) {
    const oldest = measureCache.keys().next().value;
    if (oldest !== undefined) measureCache.delete(oldest);
  }
  measureCache.set(key, metrics);
}

function getCachedTableMetrics(key: string): TableMetrics | undefined {
  const hit = measureCache.get(key);
  if (!hit) return undefined;
  measureCache.delete(key);
  measureCache.set(key, hit);
  return hit;
}

function applyColWidths(table: HTMLTableElement, widths: number[]): boolean {
  const sig = widths.join(',');
  if (table.dataset.yiWidths === sig) return false;
  table.dataset.yiWidths = sig;
  table.querySelector('colgroup[data-yi-fit]')?.remove();
  if (!widths.length) {
    table.style.tableLayout = '';
    table.style.width = '';
    return true;
  }
  const colgroup = document.createElement('colgroup');
  colgroup.dataset.yiFit = '1';
  for (const w of widths) {
    const col = document.createElement('col');
    col.style.width = `${w}px`;
    colgroup.append(col);
  }
  table.prepend(colgroup);
  table.style.tableLayout = 'fixed';
  table.style.width = `${widths.reduce((a, b) => a + b, 0)}px`;
  return true;
}

/** Compute adaptive per-column widths from measured table metrics and available container width */
export function computeColWidths(metrics: TableMetrics, availW: number): number[] {
  const { headW, maxLineW, minTokenW, maxCellChars } = metrics;
  const cols = maxLineW.length;
  const sumMaxLine = maxLineW.reduce((a, b) => a + b, 0);
  if (sumMaxLine <= availW) return [];

  const minFloor = maxLineW.map((maxW, j) => {
    const raw = Math.max(Math.min(headW[j], 135), minTokenW[j], Math.min(maxW, 84));
    return Math.min(raw, Math.max(maxW, minTokenW[j]));
  });

  const proseFloor = Math.min(215, Math.max(165, Math.floor(availW * 0.45)));
  const minRead = maxLineW.map((maxW, j) => {
    if (maxCellChars[j] >= 55 && maxW > proseFloor) return Math.max(minFloor[j], proseFloor);
    if (maxW > 140) return Math.max(minFloor[j], Math.min(maxW, 150));
    return minFloor[j];
  });
  const sumRead = minRead.reduce((a, b) => a + b, 0);

  let widths: number[];
  if (sumRead >= availW) {
    widths = minRead;
  } else {
    const ideal = maxLineW.map((maxW, j) => Math.max(minRead[j], Math.min(maxW, maxCellChars[j] >= 65 ? 340 : 230)));
    const sumIdeal = ideal.reduce((a, b) => a + b, 0);
    if (sumIdeal <= availW) {
      const extra = availW - sumIdeal;
      const room = maxLineW.map((maxW, j) => Math.max(0, maxW - ideal[j]));
      const sumRoom = room.reduce((a, b) => a + b, 0);
      widths = ideal.map((w, j) => (sumRoom > 0 ? Math.round(w + extra * (room[j] / sumRoom)) : w));
    } else {
      const tRatio = (availW - sumRead) / Math.max(1, sumIdeal - sumRead);
      widths = minRead.map((w, j) => Math.round(w + tRatio * (ideal[j] - w)));
    }
    // Keep rounding sum within availW so a 1-2px overflow doesn't spawn an unintended horizontal scrollbar
    const drift = widths.reduce((a, b) => a + b, 0) - availW;
    if (drift > 0) {
      let widest = 0;
      for (let j = 1; j < cols; j++) {
        if (widths[j] > widths[widest]) widest = j;
      }
      widths[widest] = Math.max(minFloor[widest], widths[widest] - drift);
    }
  }

  return widths;
}

interface ProbeJob {
  key: string;
  table: HTMLTableElement;
  hostRoot: HTMLElement;
  cols: number;
  headW: number[];
  maxLineW: number[];
  minTokenW: number[];
  maxCellChars: number[];
  probeBox: HTMLDivElement;
  probe: HTMLTableElement;
}

/** Measure multiple uncached tables across one or more roots in at most 2 layout passes total (nowrap + min-token) */
function measureTableColumnsBatch(
  requests: readonly { key: string; table: HTMLTableElement; hostRoot: HTMLElement }[],
): Map<string, TableMetrics> {
  const results = new Map<string, TableMetrics>();
  if (!requests.length) return results;

  const jobs: ProbeJob[] = [];
  for (const req of requests) {
    const rows = Array.from(req.table.rows);
    const cols = Math.max(1, ...rows.map((r) => r.cells.length));
    const headW = new Array<number>(cols).fill(48);
    const maxLineW = new Array<number>(cols).fill(48);
    const minTokenW = new Array<number>(cols).fill(48);
    const maxCellChars = new Array<number>(cols).fill(0);
    for (const r of rows) {
      for (let j = 0; j < cols; j++) {
        maxCellChars[j] = Math.max(maxCellChars[j], (r.cells[j]?.textContent ?? '').trim().length);
      }
    }
    const probeBox = document.createElement('div');
    probeBox.className = 'md-table-probe';
    probeBox.setAttribute('aria-hidden', 'true');
    const probe = cloneCleanTable(req.table);
    probe.classList.add('yi-probe-nowrap');
    probeBox.append(probe);
    req.hostRoot.append(probeBox);
    jobs.push({ key: req.key, table: req.table, hostRoot: req.hostRoot, cols, headW, maxLineW, minTokenW, maxCellChars, probeBox, probe });
  }

  try {
    // Pass 1 (single layout for all probes): natural unwrapped widths
    for (const job of jobs) {
      const pRows = Array.from(job.probe.rows);
      const hasHead = !!job.probe.tHead && job.probe.tHead.rows.length > 0;
      for (let i = 0; i < pRows.length; i++) {
        const cells = pRows[i].cells;
        for (let j = 0; j < cells.length; j++) {
          const w = Math.ceil(cells[j].getBoundingClientRect().width);
          if (i === 0 && hasHead) job.headW[j] = Math.max(job.headW[j], w);
          else job.maxLineW[j] = Math.max(job.maxLineW[j], w);
        }
      }
      if (!hasHead && pRows[0]) {
        for (let j = 0; j < pRows[0].cells.length; j++) {
          job.headW[j] = job.maxLineW[j];
        }
      }
    }

    // Switch all probes to min-token mode in one write batch
    for (const job of jobs) {
      job.probe.classList.remove('yi-probe-nowrap');
      job.probe.classList.add('yi-probe-min');
    }

    // Pass 2 (single layout for all probes): unbreakable minimum column widths
    for (const job of jobs) {
      const pRows = Array.from(job.probe.rows);
      // In table-layout: auto without colspan, every cell in column j shares the exact column width, so reading the widest row suffices
      const fullRow = pRows.find((r) => r.cells.length === job.cols);
      if (fullRow) {
        for (let j = 0; j < job.cols; j++) {
          job.minTokenW[j] = Math.max(job.minTokenW[j], Math.ceil(fullRow.cells[j].getBoundingClientRect().width));
        }
      } else {
        for (const r of pRows) {
          for (let j = 0; j < r.cells.length; j++) {
            job.minTokenW[j] = Math.max(job.minTokenW[j], Math.ceil(r.cells[j].getBoundingClientRect().width));
          }
        }
      }
    }
  } finally {
    for (const job of jobs) job.probeBox.remove();
  }

  for (const job of jobs) {
    for (let j = 0; j < job.cols; j++) {
      job.maxLineW[j] = Math.max(job.maxLineW[j], job.headW[j]);
    }
    const metrics: TableMetrics = {
      headW: job.headW,
      maxLineW: job.maxLineW,
      minTokenW: job.minTokenW,
      maxCellChars: job.maxCellChars,
    };
    cacheTableMetrics(job.key, metrics);
    results.set(job.key, metrics);
  }
  return results;
}

function getTableMetrics(table: HTMLTableElement, hostRoot: HTMLElement): TableMetrics {
  const key = tableMeasureKey(table);
  const hit = getCachedTableMetrics(key);
  if (hit) return hit;
  return measureTableColumnsBatch([{ key, table, hostRoot }]).get(key)!;
}

/** Allocate adaptive column widths so words/short-code never break mid-token and dense tables scroll smoothly instead of crushing columns */
export function fitTable(table: HTMLTableElement, availW: number, hostRoot: HTMLElement) {
  if (!table.rows.length || availW <= 40) return;
  tagNowrapCode(table);

  // Skip fixed colgroup distribution when cells span columns/rows; CSS word-break + scroll wrapper still protects readability
  if (table.querySelector('[colspan], [rowspan]')) {
    applyColWidths(table, []);
    return;
  }

  const metrics = getTableMetrics(table, hostRoot);
  applyColWidths(table, computeColWidths(metrics, availW));
}

/** Wrap tables in `.md-table-wrap > .md-table-scroll` with floating Expand + Copy actions and fit column widths */
export function enhanceTables(root: HTMLElement, copiedUntil?: Map<string, number>, withActions = true, fit = true) {
  const now = Date.now();
  let tableIdx = 0;
  for (const table of Array.from(root.querySelectorAll<HTMLTableElement>('table'))) {
    if (table.closest('.mermaid-block, .embed-slot-box, .md-embed-portal') || table.parentElement?.closest('table')) continue;
    let wrap = table.closest<HTMLElement>('.md-table-wrap');
    const key = `table:${tableIdx++}`;
    if (!wrap) {
      wrap = document.createElement('div');
      wrap.className = 'md-table-wrap';
      const scroll = document.createElement('div');
      scroll.className = 'md-table-scroll';
      scroll.addEventListener('scroll', () => syncTableScrollState(wrap!), { passive: true });
      table.replaceWith(wrap);
      scroll.append(table);
      wrap.append(scroll);
      if (withActions) {
        const anchor = document.createElement('div');
        anchor.className = 'copy-float-anchor';
        const actions = document.createElement('div');
        actions.className = 'table-actions';
        actions.append(makeExpandBtn(), makeCopyBtn('table', key, (copiedUntil?.get(key) ?? 0) > now));
        anchor.append(actions);
        wrap.prepend(anchor);
      }
    } else if (withActions) {
      const expandBtn = wrap.querySelector<HTMLButtonElement>('.table-expand-btn');
      if (expandBtn) {
        const label = t('expandTable');
        if (expandBtn.title !== label) {
          expandBtn.title = label;
          expandBtn.setAttribute('aria-label', label);
        }
      }
      const copyBtn = wrap.querySelector<HTMLButtonElement>('.table-copy-btn');
      if (copyBtn) {
        const copied = (copiedUntil?.get(key) ?? 0) > now;
        const expectedTitle = copied ? t('copied') : t('copyTable');
        if (
          copyBtn.dataset.copyKey !== key ||
          copyBtn.classList.contains('copied') !== copied ||
          copyBtn.title !== expectedTitle
        ) {
          copyBtn.dataset.copyKey = key;
          setCopyBtnState(copyBtn, copied);
        }
      }
    }
  }
  if (fit) fitTables(root);
}

interface FitEntry {
  root: HTMLElement;
  wrap: HTMLElement;
  scroll: HTMLElement;
  table: HTMLTableElement;
  container: HTMLElement;
  spanSkipped: boolean;
  availW: number;
  key: string;
  metrics?: TableMetrics;
}

/** Batch-fit tables across one or more roots in separated read/write phases to avoid layout thrashing and paint flicker */
function fitTablesBatch(targets: readonly { root: HTMLElement; onlyUnfitted: boolean }[]): Set<HTMLElement> {
  const entries: FitEntry[] = [];
  for (const { root, onlyUnfitted } of targets) {
    if (!root.isConnected) continue;
    for (const wrap of Array.from(root.querySelectorAll<HTMLElement>('.md-table-wrap'))) {
      const scroll = wrap.querySelector<HTMLElement>(':scope > .md-table-scroll');
      const table = scroll?.querySelector<HTMLTableElement>(':scope > table');
      if (!scroll || !table || !table.rows.length) continue;
      if (onlyUnfitted && table.dataset.yiWidths !== undefined) continue;
      entries.push({
        root,
        wrap,
        scroll,
        table,
        container: wrap.parentElement ?? root,
        spanSkipped: false,
        availW: 0,
        key: '',
      });
    }
  }
  const changedRoots = new Set<HTMLElement>();
  if (!entries.length) return changedRoots;

  // Phase 1 (write): tag short inline code tokens and clear spans before any layout reads
  for (const entry of entries) {
    tagNowrapCode(entry.table);
    if (entry.table.querySelector('[colspan], [rowspan]')) {
      entry.spanSkipped = true;
      if (applyColWidths(entry.table, [])) changedRoots.add(entry.root);
    }
  }

  // Phase 2 (read): measure container widths and cache keys in one clean read pass
  const uncachedByKey = new Map<string, { key: string; table: HTMLTableElement; hostRoot: HTMLElement }>();
  for (const entry of entries) {
    if (entry.spanSkipped) continue;
    const availW = Math.floor(innerContentWidth(entry.container) - 2);
    if (availW <= 40) continue;
    entry.availW = availW;
    const key = tableMeasureKey(entry.table);
    entry.key = key;
    const hit = getCachedTableMetrics(key);
    if (hit) {
      entry.metrics = hit;
    } else if (!uncachedByKey.has(key)) {
      uncachedByKey.set(key, { key, table: entry.table, hostRoot: entry.root });
    }
  }

  // Phase 3 (batched probe): at most 2 layout passes total for all uncached tables
  if (uncachedByKey.size > 0) {
    const measured = measureTableColumnsBatch(Array.from(uncachedByKey.values()));
    for (const entry of entries) {
      if (!entry.metrics && entry.key) {
        entry.metrics = measured.get(entry.key);
      }
    }
  }

  // Phase 4 (write): apply adaptive colgroup widths and restore preserved scrollLeft offsets
  for (const entry of entries) {
    if (!entry.spanSkipped && entry.metrics && entry.availW > 40) {
      if (applyColWidths(entry.table, computeColWidths(entry.metrics, entry.availW))) {
        changedRoots.add(entry.root);
      }
    }
    const savedLeft = pendingScrollLeft.get(entry.scroll);
    if (savedLeft !== undefined) {
      pendingScrollLeft.delete(entry.scroll);
      entry.scroll.scrollLeft = savedLeft;
    }
  }

  // Phase 5 (read then write): sync left/right horizontal scroll fade hints
  const scrollStates = entries.map((entry) => {
    const maxScroll = entry.scroll.scrollWidth - entry.scroll.clientWidth;
    const left = maxScroll > 2 && entry.scroll.scrollLeft > 2;
    const right = maxScroll > 2 && entry.scroll.scrollLeft < maxScroll - 2;
    return { wrap: entry.wrap, left, right };
  });
  for (const st of scrollStates) {
    st.wrap.classList.toggle('has-scroll-left', st.left);
    st.wrap.classList.toggle('has-scroll-right', st.right);
  }

  return changedRoots;
}

/** Schedule batched pre-paint table fitting (runs in a single microtask before paint, or earlier via `flushPendingTableFits`) */
export function scheduleFitTables(root: HTMLElement, opts?: { onlyUnfitted?: boolean }) {
  const nextOnly = opts?.onlyUnfitted === true;
  const prevOnly = pendingFitRoots.get(root);
  pendingFitRoots.set(root, prevOnly === undefined ? nextOnly : prevOnly && nextOnly);
  if (fitMicrotaskScheduled) return;
  fitMicrotaskScheduled = true;
  queueMicrotask(() => {
    fitMicrotaskScheduled = false;
    const changedRoots = drainPendingTableFits();
    // Notify ancestor scroll containers (e.g. ChatView) before paint when fitting ran outside ChatView's commit
    for (const r of changedRoots) {
      if (r.isConnected) r.dispatchEvent(new Event('yi-tables-fitted', { bubbles: true }));
    }
  });
}

const pendingResizeFitRoots = new Set<HTMLElement>();
let resizeFitTimer: ReturnType<typeof setTimeout> | null = null;

function flushResizeFitTables() {
  resizeFitTimer = null;
  if (pendingResizeFitRoots.size === 0) return;
  const batch: { root: HTMLElement; onlyUnfitted: boolean }[] = [];
  for (const root of pendingResizeFitRoots) {
    if (root.isConnected) batch.push({ root, onlyUnfitted: false });
  }
  pendingResizeFitRoots.clear();
  if (batch.length > 0) fitTablesBatch(batch);
}

/** Coalesce panel drag / viewport resize refits across all resized roots into a single batched layout pass */
export function scheduleResizeFitTables(root: HTMLElement) {
  pendingResizeFitRoots.add(root);
  if (resizeFitTimer !== null) clearTimeout(resizeFitTimer);
  const delay = typeof document !== 'undefined' && document.body?.classList.contains('resizing') ? 90 : 32;
  resizeFitTimer = setTimeout(flushResizeFitTables, delay);
}

/** Remove an unmounting root from pending pre-paint and resize fit batches */
export function cancelFitTables(root: HTMLElement) {
  pendingFitRoots.delete(root);
  pendingResizeFitRoots.delete(root);
  if (pendingResizeFitRoots.size === 0 && resizeFitTimer !== null) {
    clearTimeout(resizeFitTimer);
    resizeFitTimer = null;
  }
}

function drainPendingTableFits(scope?: HTMLElement): Set<HTMLElement> {
  if (pendingFitRoots.size === 0) return new Set();
  const batch: { root: HTMLElement; onlyUnfitted: boolean }[] = [];
  for (const [root, onlyUnfitted] of Array.from(pendingFitRoots.entries())) {
    if (!root.isConnected) {
      pendingFitRoots.delete(root);
      continue;
    }
    if (!scope || scope.contains(root)) {
      pendingFitRoots.delete(root);
      batch.push({ root, onlyUnfitted });
    }
  }
  if (batch.length === 0) return new Set();
  return fitTablesBatch(batch);
}

/** Synchronously drain pending pre-paint table fits (scoped to `scope` when provided so sibling containers keep their own pre-paint `yi-tables-fitted` notifications) */
export function flushPendingTableFits(scope?: HTMLElement): boolean {
  return drainPendingTableFits(scope).size > 0;
}

/** Recompute adaptive widths and scroll hints for every enhanced table in `root` */
export function fitTables(root: HTMLElement) {
  pendingFitRoots.delete(root);
  pendingResizeFitRoots.delete(root);
  if (pendingResizeFitRoots.size === 0 && resizeFitTimer !== null) {
    clearTimeout(resizeFitTimer);
    resizeFitTimer = null;
  }
  fitTablesBatch([{ root, onlyUnfitted: false }]);
}
