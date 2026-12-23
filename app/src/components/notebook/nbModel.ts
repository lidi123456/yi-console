// Pure Jupyter Notebook (.ipynb) data model, parser, serializer, stream merger,
// outline extractor, scoped searcher, cell-level structural diff, and immutable cell mutations.
// Kept strictly DOM-free and React-free so Node unit tests can import it directly.

import { stripAnsi } from '../../ansi.ts';

export type NotebookCellType = 'code' | 'markdown' | 'raw';

export interface NotebookOutputRef {
  id: string;
  mime: string;
  bytes: number;
  sha256: string;
}

export interface NotebookOutputRefWrapper {
  __yiOutputRef: NotebookOutputRef;
}

export type NotebookMimeValue =
  | string
  | string[]
  | Record<string, unknown>
  | unknown[]
  | number
  | boolean
  | null
  | NotebookOutputRefWrapper;

export type NotebookMimeBundle = Record<string, NotebookMimeValue>;

export interface NotebookStreamOutput {
  output_type: 'stream';
  name: string;
  text: string | string[] | NotebookOutputRefWrapper;
  [key: string]: unknown;
}

export interface NotebookDisplayDataOutput {
  output_type: 'display_data';
  data: NotebookMimeBundle;
  metadata?: Record<string, unknown>;
  transient?: Record<string, unknown>;
  [key: string]: unknown;
}

export interface NotebookExecuteResultOutput {
  output_type: 'execute_result';
  execution_count: number | null;
  data: NotebookMimeBundle;
  metadata?: Record<string, unknown>;
  transient?: Record<string, unknown>;
  [key: string]: unknown;
}

export interface NotebookErrorOutput {
  output_type: 'error';
  ename: string;
  evalue: string;
  traceback: string[] | NotebookOutputRefWrapper;
  [key: string]: unknown;
}

export interface NotebookUnknownOutput {
  output_type: string;
  [key: string]: unknown;
}

export type NotebookOutput =
  | NotebookStreamOutput
  | NotebookDisplayDataOutput
  | NotebookExecuteResultOutput
  | NotebookErrorOutput
  | NotebookUnknownOutput;

export type NotebookAttachments = Record<string, Record<string, string | string[] | NotebookOutputRefWrapper>>;

export interface NotebookCell {
  id: string;
  cell_type: NotebookCellType;
  source: string;
  /** True when the original JSON encoded `source` as a string array (nbformat convention). */
  _sourceWasArray?: boolean;
  metadata: Record<string, unknown>;
  execution_count?: number | null;
  outputs?: NotebookOutput[];
  attachments?: NotebookAttachments;
  /** Preserved unknown top-level keys on the cell object. */
  _extra?: Record<string, unknown>;
}

export interface NotebookDocument {
  nbformat: number;
  nbformat_minor: number;
  metadata: Record<string, unknown>;
  cells: NotebookCell[];
  /** Preserved unknown top-level keys on the notebook object. */
  _extra?: Record<string, unknown>;
  /** Detected JSON indentation style for lossless re-serialization. */
  _indent: string | number;
  /** Whether the original text ended with a newline. */
  _trailingNewline: boolean;
  /** True when read from a legacy nbformat v3 notebook (read-only conversion). */
  _convertedFromV3?: boolean;
}

export interface NotebookParseResult {
  doc: NotebookDocument | null;
  error: string | null;
}

export interface MergedOutputItem {
  /** First index in the cell's original `outputs` array represented by this item. */
  originalIndex: number;
  /** Number of consecutive raw outputs combined (1 unless adjacent same-name streams merged). */
  mergedCount: number;
  output: NotebookOutput;
}

export interface NotebookOutlineItem {
  level: number;
  text: string;
  cellIndex: number;
  cellId: string;
  /** 0-based heading index within this Markdown cell. */
  headingIndex: number;
}

export type NotebookSearchScope = 'all' | 'source' | 'output';

export interface NotebookSearchMatch {
  cellIndex: number;
  cellId: string;
  region: 'source' | 'output';
  outputIndex?: number;
  start: number;
  end: number;
  snippet: string;
}

export interface NotebookCellDiff {
  kind: 'added' | 'removed' | 'modified' | 'unchanged';
  /** Index in proposedDoc (or baseDoc for `removed` entries). */
  cellIndex: number;
  baseIndex?: number;
  cellId: string;
  cellType: NotebookCellType;
  beforeCellType?: NotebookCellType;
  beforeSource?: string;
  afterSource?: string;
  outputChanged: boolean;
}

export interface NotebookDiffSummary {
  cells: NotebookCellDiff[];
  added: number;
  removed: number;
  modified: number;
  unchanged: number;
  metadataChanged: boolean;
}

const VALID_CELL_ID_RE = /^[a-zA-Z0-9_-]{1,64}$/;
const KNOWN_TOP_KEYS = new Set(['nbformat', 'nbformat_minor', 'metadata', 'cells', 'worksheets']);
const KNOWN_CELL_KEYS = new Set(['id', 'cell_type', 'source', 'metadata', 'execution_count', 'outputs', 'attachments']);

let fallbackIdCounter = 0;

function isPlainRecord(v: unknown): v is Record<string, unknown> {
  return !!v && typeof v === 'object' && !Array.isArray(v);
}

function deepClone<T>(value: T): T {
  if (value === null || typeof value !== 'object') return value;
  if (Array.isArray(value)) return value.map((item) => deepClone(item)) as unknown as T;
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
    out[k] = deepClone(v);
  }
  return out as T;
}

/** Normalize an nbformat multiline field (`string | string[]`) into a single string. */
export function normalizeMultiline(value: unknown): string {
  if (typeof value === 'string') return value;
  if (Array.isArray(value)) {
    let out = '';
    for (const part of value) {
      if (typeof part === 'string') out += part;
    }
    return out;
  }
  return '';
}

/** Losslessly split a string into nbformat line-array chunks (`normalizeMultiline(splitToSourceLines(s)) === s`). */
export function splitToSourceLines(text: string): string[] {
  if (!text) return [];
  const out: string[] = [];
  let start = 0;
  for (let i = 0; i < text.length; i++) {
    if (text[i] === '\n') {
      out.push(text.slice(start, i + 1));
      start = i + 1;
    }
  }
  if (start < text.length) {
    out.push(text.slice(start));
  }
  return out;
}

/** Detect a server-detached large output placeholder `{ __yiOutputRef: { id, mime, bytes, sha256 } }`. */
export function isOutputRef(v: unknown): v is NotebookOutputRefWrapper {
  if (!isPlainRecord(v)) return false;
  const keys = Object.keys(v);
  if (keys.length !== 1 || keys[0] !== '__yiOutputRef') return false;
  const inner = v.__yiOutputRef;
  if (!isPlainRecord(inner)) return false;
  return (
    typeof inner.id === 'string' &&
    inner.id.length > 0 &&
    typeof inner.mime === 'string' &&
    typeof inner.bytes === 'number' &&
    Number.isFinite(inner.bytes) &&
    typeof inner.sha256 === 'string'
  );
}

export function getOutputRef(v: unknown): NotebookOutputRef | null {
  return isOutputRef(v) ? v.__yiOutputRef : null;
}

/** Return true if any output or attachment in `doc` contains a detached `__yiOutputRef` placeholder. */
export function hasDetachedOutputs(doc: NotebookDocument | null | undefined): boolean {
  if (!doc) return false;
  for (const cell of doc.cells) {
    if (Array.isArray(cell.outputs)) {
      for (const out of cell.outputs) {
        if (!isPlainRecord(out)) continue;
        if (out.output_type === 'stream' && isOutputRef(out.text)) return true;
        if (out.output_type === 'error' && isOutputRef(out.traceback)) return true;
        if ((out.output_type === 'display_data' || out.output_type === 'execute_result') && isPlainRecord(out.data)) {
          for (const val of Object.values(out.data)) {
            if (isOutputRef(val)) return true;
          }
        }
      }
    }
    if (isPlainRecord(cell.attachments)) {
      for (const bundle of Object.values(cell.attachments)) {
        if (!isPlainRecord(bundle)) continue;
        for (const val of Object.values(bundle)) {
          if (isOutputRef(val)) return true;
        }
      }
    }
  }
  return false;
}

export function isValidCellId(id: unknown): id is string {
  return typeof id === 'string' && VALID_CELL_ID_RE.test(id);
}

/** Generate a valid unique nbformat 4.5 cell ID matching `[a-zA-Z0-9_-]{1,64}`. */
export function generateCellId(existingIds?: ReadonlySet<string>): string {
  for (let attempt = 0; attempt < 32; attempt++) {
    let candidate = '';
    if (typeof globalThis.crypto?.randomUUID === 'function') {
      candidate = globalThis.crypto.randomUUID().replace(/-/g, '').slice(0, 12);
    } else if (typeof globalThis.crypto?.getRandomValues === 'function') {
      const buf = new Uint8Array(6);
      globalThis.crypto.getRandomValues(buf);
      candidate = Array.from(buf, (b) => b.toString(16).padStart(2, '0')).join('');
    } else {
      fallbackIdCounter += 1;
      candidate = `c${Date.now().toString(36)}${fallbackIdCounter.toString(36)}`;
    }
    if (!existingIds || !existingIds.has(candidate)) {
      return candidate;
    }
  }
  fallbackIdCounter += 1;
  return `cell-${Date.now().toString(36)}-${fallbackIdCounter}`;
}

/** Detect top-level JSON indentation from raw notebook text (`" "`, `"  "`, `"    "`, `"\t"`, etc.). */
export function detectJsonIndent(raw: string): string | number {
  const m = /\r?\n([ \t]+)"/.exec(raw);
  if (m && m[1]) return m[1];
  return 1;
}

function normalizeCellType(raw: unknown): NotebookCellType {
  if (raw === 'code' || raw === 'markdown' || raw === 'raw') return raw;
  return 'raw';
}

function convertV3Output(rawOut: Record<string, unknown>): NotebookOutput {
  const outType = typeof rawOut.output_type === 'string' ? rawOut.output_type : 'display_data';
  if (outType === 'stream') {
    const name = typeof rawOut.stream === 'string' ? rawOut.stream : typeof rawOut.name === 'string' ? rawOut.name : 'stdout';
    return {
      output_type: 'stream',
      name,
      text: normalizeMultiline(rawOut.text),
    };
  }
  if (outType === 'pyerr' || outType === 'error') {
    const tb = Array.isArray(rawOut.traceback)
      ? rawOut.traceback.map((line) => (typeof line === 'string' ? line : String(line)))
      : typeof rawOut.traceback === 'string'
        ? rawOut.traceback.split('\n')
        : [];
    return {
      output_type: 'error',
      ename: typeof rawOut.ename === 'string' ? rawOut.ename : 'Error',
      evalue: typeof rawOut.evalue === 'string' ? rawOut.evalue : '',
      traceback: tb,
    };
  }
  const v3MimeMap: Record<string, string> = {
    text: 'text/plain',
    html: 'text/html',
    svg: 'image/svg+xml',
    png: 'image/png',
    jpeg: 'image/jpeg',
    latex: 'text/latex',
    json: 'application/json',
    javascript: 'application/javascript',
  };
  const data: NotebookMimeBundle = {};
  for (const [k, mime] of Object.entries(v3MimeMap)) {
    if (rawOut[k] !== undefined && rawOut[k] !== null) {
      data[mime] = rawOut[k] as NotebookMimeValue;
    }
  }
  const metadata = isPlainRecord(rawOut.metadata) ? deepClone(rawOut.metadata) : {};
  if (outType === 'pyout' || outType === 'execute_result') {
    return {
      output_type: 'execute_result',
      execution_count: typeof rawOut.prompt_number === 'number' ? rawOut.prompt_number : null,
      data,
      metadata,
    };
  }
  return {
    output_type: 'display_data',
    data,
    metadata,
  };
}

function parseV3Notebook(
  obj: Record<string, unknown>,
  indent: string | number,
  trailingNewline: boolean,
): NotebookDocument {
  const usedIds = new Set<string>();
  const cells: NotebookCell[] = [];
  const worksheets = Array.isArray(obj.worksheets) ? obj.worksheets : [];
  for (const ws of worksheets) {
    if (!isPlainRecord(ws) || !Array.isArray(ws.cells)) continue;
    for (const rawCell of ws.cells) {
      if (!isPlainRecord(rawCell)) continue;
      const id = generateCellId(usedIds);
      usedIds.add(id);
      const rawType = typeof rawCell.cell_type === 'string' ? rawCell.cell_type : 'raw';
      const meta = isPlainRecord(rawCell.metadata) ? deepClone(rawCell.metadata) : {};
      if (rawType === 'heading') {
        const level = typeof rawCell.level === 'number' ? Math.max(1, Math.min(6, Math.trunc(rawCell.level))) : 1;
        const text = normalizeMultiline(rawCell.source);
        cells.push({
          id,
          cell_type: 'markdown',
          source: `${'#'.repeat(level)} ${text}`,
          _sourceWasArray: true,
          metadata: meta,
        });
      } else if (rawType === 'code') {
        const outputs = Array.isArray(rawCell.outputs)
          ? rawCell.outputs.filter(isPlainRecord).map(convertV3Output)
          : [];
        cells.push({
          id,
          cell_type: 'code',
          source: normalizeMultiline(rawCell.input ?? rawCell.source),
          _sourceWasArray: true,
          metadata: meta,
          execution_count: typeof rawCell.prompt_number === 'number' ? rawCell.prompt_number : null,
          outputs,
        });
      } else {
        cells.push({
          id,
          cell_type: rawType === 'markdown' ? 'markdown' : 'raw',
          source: normalizeMultiline(rawCell.source),
          _sourceWasArray: true,
          metadata: meta,
        });
      }
    }
  }
  const metadata = isPlainRecord(obj.metadata) ? deepClone(obj.metadata) : {};
  return {
    nbformat: typeof obj.nbformat === 'number' ? obj.nbformat : 3,
    nbformat_minor: typeof obj.nbformat_minor === 'number' ? obj.nbformat_minor : 0,
    metadata,
    cells,
    _indent: indent,
    _trailingNewline: trailingNewline,
    _convertedFromV3: true,
  };
}

function normalizeV4Output(rawOut: unknown): NotebookOutput | null {
  if (!isPlainRecord(rawOut)) return null;
  const cloned = deepClone(rawOut);
  const outType = typeof cloned.output_type === 'string' ? cloned.output_type : 'unknown';
  cloned.output_type = outType;
  if (outType === 'stream') {
    if (typeof cloned.name !== 'string' || !cloned.name) cloned.name = 'stdout';
    if (!isOutputRef(cloned.text) && cloned.text === undefined) cloned.text = '';
  } else if (outType === 'error') {
    if (typeof cloned.ename !== 'string') cloned.ename = String(cloned.ename ?? 'Error');
    if (typeof cloned.evalue !== 'string') cloned.evalue = String(cloned.evalue ?? '');
    if (!isOutputRef(cloned.traceback)) {
      if (typeof cloned.traceback === 'string') {
        cloned.traceback = cloned.traceback.split('\n');
      } else if (!Array.isArray(cloned.traceback)) {
        cloned.traceback = [];
      } else {
        cloned.traceback = cloned.traceback.map((t) => (typeof t === 'string' ? t : String(t)));
      }
    }
  } else if (outType === 'display_data' || outType === 'execute_result') {
    if (!isPlainRecord(cloned.data)) cloned.data = {};
    if (cloned.metadata !== undefined && !isPlainRecord(cloned.metadata)) cloned.metadata = {};
    if (outType === 'execute_result' && cloned.execution_count === undefined) {
      cloned.execution_count = null;
    }
  }
  return cloned as NotebookOutput;
}

/** Parse an `.ipynb` JSON string (nbformat v4.0–v4.5 plus read-only v3 worksheets compatibility). */
export function parseNotebook(raw: string): NotebookParseResult {
  if (typeof raw !== 'string') {
    return { doc: null, error: 'Notebook content must be a string' };
  }
  const trimmed = raw.trim();
  if (!trimmed) {
    return { doc: null, error: 'Notebook file is empty' };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch (e) {
    return { doc: null, error: e instanceof Error ? e.message : 'Invalid JSON' };
  }
  if (!isPlainRecord(parsed)) {
    return { doc: null, error: 'Notebook root must be a JSON object' };
  }

  const indent = detectJsonIndent(raw);
  const trailingNewline = raw.endsWith('\n');

  const nbformat = typeof parsed.nbformat === 'number' ? parsed.nbformat : 4;
  if (nbformat === 3 && Array.isArray(parsed.worksheets) && !Array.isArray(parsed.cells)) {
    return { doc: parseV3Notebook(parsed, indent, trailingNewline), error: null };
  }
  if (!Array.isArray(parsed.cells)) {
    return { doc: null, error: 'Missing "cells" array in notebook JSON' };
  }

  const nbformat_minor = typeof parsed.nbformat_minor === 'number' ? parsed.nbformat_minor : 5;
  const metadata = isPlainRecord(parsed.metadata) ? deepClone(parsed.metadata) : {};
  const topExtra: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(parsed)) {
    if (!KNOWN_TOP_KEYS.has(k)) topExtra[k] = deepClone(v);
  }

  const usedIds = new Set<string>();
  const cells: NotebookCell[] = [];
  for (const rawCell of parsed.cells) {
    if (!isPlainRecord(rawCell)) continue;
    let id: string;
    if (isValidCellId(rawCell.id) && !usedIds.has(rawCell.id)) {
      id = rawCell.id;
    } else {
      id = generateCellId(usedIds);
    }
    usedIds.add(id);

    const cellType = normalizeCellType(rawCell.cell_type);
    const sourceWasArray = Array.isArray(rawCell.source);
    const source = normalizeMultiline(rawCell.source);
    const cellMeta = isPlainRecord(rawCell.metadata) ? deepClone(rawCell.metadata) : {};
    const cellExtra: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(rawCell)) {
      if (!KNOWN_CELL_KEYS.has(k)) cellExtra[k] = deepClone(v);
    }

    const cell: NotebookCell = {
      id,
      cell_type: cellType,
      source,
      _sourceWasArray: sourceWasArray,
      metadata: cellMeta,
    };
    if (Object.keys(cellExtra).length > 0) cell._extra = cellExtra;
    if (cellType === 'code') {
      cell.execution_count = typeof rawCell.execution_count === 'number' ? rawCell.execution_count : null;
      cell.outputs = Array.isArray(rawCell.outputs)
        ? rawCell.outputs.map(normalizeV4Output).filter((o): o is NotebookOutput => o !== null)
        : [];
    } else {
      if (rawCell.execution_count !== undefined) {
        cell.execution_count = typeof rawCell.execution_count === 'number' ? rawCell.execution_count : null;
      }
      if (Array.isArray(rawCell.outputs)) {
        cell.outputs = rawCell.outputs.map(normalizeV4Output).filter((o): o is NotebookOutput => o !== null);
      }
    }
    if (isPlainRecord(rawCell.attachments)) {
      cell.attachments = deepClone(rawCell.attachments) as NotebookAttachments;
    }
    cells.push(cell);
  }

  const doc: NotebookDocument = {
    nbformat,
    nbformat_minor,
    metadata,
    cells,
    _indent: indent,
    _trailingNewline: trailingNewline,
  };
  if (Object.keys(topExtra).length > 0) doc._extra = topExtra;
  return { doc, error: null };
}

/** Losslessly serialize a `NotebookDocument` back to `.ipynb` JSON while preserving untouched `__yiOutputRef` placeholders. */
export function serializeNotebook(doc: NotebookDocument): string {
  const outCells = doc.cells.map((cell) => {
    const obj: Record<string, unknown> = {};
    if (cell._extra) {
      for (const [k, v] of Object.entries(cell._extra)) {
        obj[k] = deepClone(v);
      }
    }
    obj.cell_type = cell.cell_type;
    if (cell.cell_type === 'code') {
      obj.execution_count = cell.execution_count ?? null;
    }
    obj.id = cell.id;
    obj.metadata = deepClone(cell.metadata ?? {});
    if (cell.attachments && Object.keys(cell.attachments).length > 0) {
      obj.attachments = deepClone(cell.attachments);
    }
    if (cell.cell_type === 'code') {
      obj.outputs = Array.isArray(cell.outputs) ? deepClone(cell.outputs) : [];
    }
    obj.source = cell._sourceWasArray === false ? cell.source : splitToSourceLines(cell.source);
    return obj;
  });

  const root: Record<string, unknown> = {};
  if (doc._extra) {
    for (const [k, v] of Object.entries(doc._extra)) {
      root[k] = deepClone(v);
    }
  }
  root.cells = outCells;
  root.metadata = deepClone(doc.metadata ?? {});
  root.nbformat = doc.nbformat;
  // nbformat 4.0-4.4 schemas forbid cell `id` fields; upgrade minor to >= 5 when emitting cell IDs.
  const wroteCellIds = outCells.some((c) => typeof c.id === 'string' && c.id.length > 0);
  root.nbformat_minor =
    doc.nbformat === 4 && wroteCellIds
      ? Math.max(doc.nbformat_minor, 5)
      : doc.nbformat_minor;

  const json = JSON.stringify(root, null, doc._indent);
  return doc._trailingNewline ? `${json}\n` : json;
}

// Align with backend INLINE_OUTPUT_THRESHOLD / DEFAULT_INLINE_OUTPUT_BYTES (128 KiB compact UTF-8 JSON)
const SIG_DETACH_JSON_BYTES = 128 * 1024;
const sigUtf8Encoder = new TextEncoder();

function summarizeOutputValueForSig(val: unknown): string {
  if (val === undefined || val === null) return '';
  if (isOutputRef(val)) return '__detached__';
  const serialized = JSON.stringify(val);
  if (sigUtf8Encoder.encode(serialized).length > SIG_DETACH_JSON_BYTES) {
    return '__detached__';
  }
  return serialized;
}

/**
 * Build a stable structural signature of a notebook that is invariant to whether large outputs
 * (>128 KiB) are inline or detached as `__yiOutputRef` placeholders, while still detecting
 * changes to cell sources, metadata, and inline output contents. Used to recognize our own
 * Raw JSON save echo after backend re-detachment without swallowing subsequent external edits.
 */
export function buildNotebookStructuralSignature(doc: NotebookDocument): string {
  const cellsSig = doc.cells.map((c) => {
    const outs = Array.isArray(c.outputs)
      ? c.outputs.map((o) => {
          const rec = o as Record<string, unknown>;
          const ot = typeof rec.output_type === 'string' ? rec.output_type : '';
          if (ot === 'stream') {
            return {
              ot,
              name: typeof rec.name === 'string' ? rec.name : '',
              text: summarizeOutputValueForSig(rec.text),
            };
          }
          if (ot === 'error') {
            return {
              ot,
              ename: typeof rec.ename === 'string' ? rec.ename : '',
              evalue: typeof rec.evalue === 'string' ? rec.evalue : '',
              tb: summarizeOutputValueForSig(rec.traceback),
            };
          }
          const dataObj = isPlainRecord(rec.data) ? rec.data : null;
          const entries = dataObj
            ? Object.keys(dataObj)
                .sort()
                .map((mime) => [mime, summarizeOutputValueForSig(dataObj[mime])])
            : [];
          return { ot, data: entries };
        })
      : [];
    return {
      t: c.cell_type,
      id: c.id,
      s: c.source,
      ec: c.execution_count ?? null,
      m: c.metadata ?? {},
      o: outs,
    };
  });
  return JSON.stringify({
    nb: doc.nbformat,
    m: doc.metadata ?? {},
    c: cellsSig,
  });
}

/** Resolve primary code language from notebook metadata (`kernelspec` / `language_info`), defaulting to `python`. */
export function getNotebookLanguage(doc: NotebookDocument): string {
  const meta = doc.metadata;
  const ks = isPlainRecord(meta.kernelspec) ? meta.kernelspec : null;
  if (ks && typeof ks.language === 'string' && ks.language.trim()) {
    return ks.language.trim().toLowerCase();
  }
  const li = isPlainRecord(meta.language_info) ? meta.language_info : null;
  if (li && typeof li.name === 'string' && li.name.trim()) {
    return li.name.trim().toLowerCase();
  }
  if (li) {
    const cm = li.codemirror_mode;
    if (typeof cm === 'string' && cm.trim()) return cm.trim().toLowerCase();
    if (isPlainRecord(cm) && typeof cm.name === 'string' && cm.name.trim()) return cm.name.trim().toLowerCase();
  }
  return 'python';
}

/** Resolve human-readable kernel display label from notebook metadata. */
export function getNotebookKernelDisplayName(doc: NotebookDocument): string {
  const meta = doc.metadata;
  const ks = isPlainRecord(meta.kernelspec) ? meta.kernelspec : null;
  if (ks && typeof ks.display_name === 'string' && ks.display_name.trim()) return ks.display_name.trim();
  if (ks && typeof ks.name === 'string' && ks.name.trim()) return ks.name.trim();
  const lang = getNotebookLanguage(doc);
  return lang.charAt(0).toUpperCase() + lang.slice(1);
}

/**
 * Merge ONLY adjacent `stream` outputs with identical `name` (`stdout` or `stderr`).
 * Never merges across `display_data`, `execute_result`, `error`, different stream names,
 * or detached `__yiOutputRef` stream placeholders.
 */
export function mergeAdjacentStreams(outputs: readonly NotebookOutput[] | undefined): MergedOutputItem[] {
  if (!outputs || outputs.length === 0) return [];
  const merged: MergedOutputItem[] = [];
  for (let i = 0; i < outputs.length; i++) {
    const out = outputs[i];
    if (out.output_type === 'stream') {
      const streamOut = out as NotebookStreamOutput;
      const name = typeof streamOut.name === 'string' && streamOut.name ? streamOut.name : 'stdout';
      if (isOutputRef(streamOut.text)) {
        merged.push({ originalIndex: i, mergedCount: 1, output: { ...streamOut, name } });
        continue;
      }
      const text = normalizeMultiline(streamOut.text);
      const prev = merged[merged.length - 1];
      if (
        prev &&
        prev.output.output_type === 'stream' &&
        !isOutputRef((prev.output as NotebookStreamOutput).text) &&
        ((prev.output as NotebookStreamOutput).name || 'stdout') === name
      ) {
        const prevStream = prev.output as NotebookStreamOutput;
        prev.output = {
          ...prevStream,
          name,
          text: normalizeMultiline(prevStream.text) + text,
        };
        prev.mergedCount += 1;
      } else {
        merged.push({
          originalIndex: i,
          mergedCount: 1,
          output: { ...streamOut, name, text },
        });
      }
    } else {
      merged.push({ originalIndex: i, mergedCount: 1, output: out });
    }
  }
  return merged;
}

function cleanHeadingText(raw: string): string {
  return raw
    .replace(/\s+#+\s*$/, '')
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/`([^`]+)`/g, '$1')
    .replace(/[*_~]+/g, '')
    .trim();
}

/** Extract Markdown cell ATX headings for Outline / TOC navigation, skipping fenced code blocks and code cells. */
export function extractNotebookOutline(doc: NotebookDocument): NotebookOutlineItem[] {
  const items: NotebookOutlineItem[] = [];
  for (let cellIndex = 0; cellIndex < doc.cells.length; cellIndex++) {
    const cell = doc.cells[cellIndex];
    if (cell.cell_type !== 'markdown') continue;
    const lines = cell.source.split(/\r?\n/);
    let fenceChar = '';
    let fenceLen = 0;
    let headingIndex = 0;
    for (const line of lines) {
      const fenceMatch = /^\s{0,3}(`{3,}|~{3,})/.exec(line);
      if (fenceMatch) {
        const ch = fenceMatch[1][0];
        const len = fenceMatch[1].length;
        if (!fenceChar) {
          fenceChar = ch;
          fenceLen = len;
          continue;
        }
        if (ch === fenceChar && len >= fenceLen && line.trim().length === len) {
          fenceChar = '';
          fenceLen = 0;
          continue;
        }
      }
      if (fenceChar) continue;
      const m = /^\s{0,3}(#{1,6})\s+(.+?)\s*$/.exec(line);
      if (!m) continue;
      const text = cleanHeadingText(m[2]);
      if (!text) continue;
      items.push({
        level: m[1].length,
        text,
        cellIndex,
        cellId: cell.id,
        headingIndex,
      });
      headingIndex += 1;
    }
  }
  return items;
}

function extractSearchableOutputText(out: NotebookOutput): string {
  if (out.output_type === 'stream') {
    const s = out as NotebookStreamOutput;
    if (isOutputRef(s.text)) return '';
    return stripAnsi(normalizeMultiline(s.text));
  }
  if (out.output_type === 'error') {
    const err = out as NotebookErrorOutput;
    const parts = [err.ename, err.evalue];
    if (!isOutputRef(err.traceback) && Array.isArray(err.traceback)) {
      parts.push(...err.traceback);
    }
    return stripAnsi(parts.filter(Boolean).join('\n'));
  }
  if (out.output_type === 'display_data' || out.output_type === 'execute_result') {
    const data = (out as NotebookDisplayDataOutput | NotebookExecuteResultOutput).data;
    if (!isPlainRecord(data)) return '';
    const pieces: string[] = [];
    for (const mime of ['text/plain', 'text/markdown', 'text/latex', 'application/json', 'text/html']) {
      const val = data[mime];
      if (val === undefined || val === null || isOutputRef(val)) continue;
      if (mime === 'application/json') {
        pieces.push(typeof val === 'string' ? val : JSON.stringify(val));
      } else if (mime === 'text/html') {
        const rawHtml = normalizeMultiline(val);
        pieces.push(rawHtml.replace(/<[^>]+>/g, ' '));
      } else {
        pieces.push(stripAnsi(normalizeMultiline(val)));
      }
    }
    return pieces.join('\n');
  }
  return '';
}

function makeSnippet(text: string, start: number, end: number): string {
  const from = Math.max(0, start - 28);
  const to = Math.min(text.length, end + 36);
  const raw = text.slice(from, to).replace(/\s+/g, ' ');
  return `${from > 0 ? '…' : ''}${raw}${to < text.length ? '…' : ''}`;
}

/** Search notebook cells scoped to `'all'`, `'source'`, or `'output'`. */
export function searchNotebook(
  doc: NotebookDocument,
  query: string,
  scope: NotebookSearchScope = 'all',
  opts?: { caseSensitive?: boolean; maxMatches?: number },
): NotebookSearchMatch[] {
  if (!query) return [];
  const caseSensitive = opts?.caseSensitive === true;
  const maxMatches = opts?.maxMatches ?? 2000;
  const needle = caseSensitive ? query : query.toLowerCase();
  const matches: NotebookSearchMatch[] = [];

  const scan = (
    text: string,
    cellIndex: number,
    cellId: string,
    region: 'source' | 'output',
    outputIndex?: number,
  ) => {
    if (!text || matches.length >= maxMatches) return;
    const hay = caseSensitive ? text : text.toLowerCase();
    let pos = 0;
    while (pos <= hay.length - needle.length) {
      const idx = hay.indexOf(needle, pos);
      if (idx < 0) break;
      const end = idx + needle.length;
      matches.push({
        cellIndex,
        cellId,
        region,
        ...(outputIndex !== undefined ? { outputIndex } : {}),
        start: idx,
        end,
        snippet: makeSnippet(text, idx, end),
      });
      if (matches.length >= maxMatches) return;
      pos = end;
    }
  };

  for (let i = 0; i < doc.cells.length; i++) {
    const cell = doc.cells[i];
    if (scope === 'all' || scope === 'source') {
      scan(cell.source, i, cell.id, 'source');
    }
    if ((scope === 'all' || scope === 'output') && Array.isArray(cell.outputs)) {
      for (let oi = 0; oi < cell.outputs.length; oi++) {
        scan(extractSearchableOutputText(cell.outputs[oi]), i, cell.id, 'output', oi);
      }
    }
    if (matches.length >= maxMatches) break;
  }
  return matches;
}

function stableJson(v: unknown): string {
  if (v === null || v === undefined) return String(v);
  if (typeof v !== 'object') return JSON.stringify(v);
  if (Array.isArray(v)) return `[${v.map(stableJson).join(',')}]`;
  const entries = Object.entries(v as Record<string, unknown>).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  return `{${entries.map(([k, val]) => `${JSON.stringify(k)}:${stableJson(val)}`).join(',')}}`;
}

function outputsEqual(a: readonly NotebookOutput[] | undefined, b: readonly NotebookOutput[] | undefined): boolean {
  const la = a ?? [];
  const lb = b ?? [];
  if (la.length !== lb.length) return false;
  for (let i = 0; i < la.length; i++) {
    if (stableJson(la[i]) !== stableJson(lb[i])) return false;
  }
  return true;
}

function lcsPairs(aKeys: readonly string[], bKeys: readonly string[]): Array<[number, number]> {
  const n = aKeys.length;
  const m = bKeys.length;
  if (n === 0 || m === 0) return [];
  // Bound DP matrix size on huge notebooks so diff stays fast
  if (n * m > 400_000) {
    const bMap = new Map<string, number[]>();
    for (let j = 0; j < m; j++) {
      const list = bMap.get(bKeys[j]);
      if (list) list.push(j);
      else bMap.set(bKeys[j], [j]);
    }
    const pairs: Array<[number, number]> = [];
    let lastJ = -1;
    for (let i = 0; i < n; i++) {
      const list = bMap.get(aKeys[i]);
      if (!list) continue;
      const nextJ = list.find((j) => j > lastJ);
      if (nextJ !== undefined) {
        pairs.push([i, nextJ]);
        lastJ = nextJ;
      }
    }
    return pairs;
  }
  const dp: Uint32Array[] = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
  for (let i = n - 1; i >= 0; i--) {
    const row = dp[i];
    const nextRow = dp[i + 1];
    for (let j = m - 1; j >= 0; j--) {
      if (aKeys[i] === bKeys[j]) row[j] = nextRow[j + 1] + 1;
      else row[j] = nextRow[j] >= row[j + 1] ? nextRow[j] : row[j + 1];
    }
  }
  const pairs: Array<[number, number]> = [];
  let i = 0;
  let j = 0;
  while (i < n && j < m) {
    if (aKeys[i] === bKeys[j]) {
      pairs.push([i, j]);
      i++;
      j++;
    } else if (dp[i + 1][j] >= dp[i][j + 1]) {
      i++;
    } else {
      j++;
    }
  }
  return pairs;
}

/**
 * Compute a cell-level structural diff between `baseDoc` and `proposedDoc` for AI diff review.
 * Aligns cells by `id` when IDs overlap (preserving move/insert/delete structure), falling back
 * to exact-content LCS + positional pairing when notebooks do not share cell IDs.
 */
export function diffNotebooks(baseDoc: NotebookDocument, proposedDoc: NotebookDocument): NotebookDiffSummary {
  const baseCells = baseDoc.cells;
  const propCells = proposedDoc.cells;

  const baseIdSet = new Set(baseCells.map((c) => c.id));
  const sharesAnyId = propCells.some((c) => baseIdSet.has(c.id));

  const anchors: Array<[number, number]> = sharesAnyId
    ? lcsPairs(
        baseCells.map((c) => c.id),
        propCells.map((c) => c.id),
      )
    : lcsPairs(
        baseCells.map((c) => `${c.cell_type}\0${c.source}`),
        propCells.map((c) => `${c.cell_type}\0${c.source}`),
      );

  const cells: NotebookCellDiff[] = [];
  let added = 0;
  let removed = 0;
  let modified = 0;
  let unchanged = 0;

  const emitMatched = (bi: number, pi: number) => {
    const bc = baseCells[bi];
    const pc = propCells[pi];
    const sourceChanged = bc.source !== pc.source || bc.cell_type !== pc.cell_type;
    const outputChanged = !outputsEqual(bc.outputs, pc.outputs);
    if (sourceChanged || outputChanged) {
      modified += 1;
      cells.push({
        kind: 'modified',
        cellIndex: pi,
        baseIndex: bi,
        cellId: pc.id,
        cellType: pc.cell_type,
        ...(bc.cell_type !== pc.cell_type ? { beforeCellType: bc.cell_type } : {}),
        beforeSource: bc.source,
        afterSource: pc.source,
        outputChanged,
      });
    } else {
      unchanged += 1;
      cells.push({
        kind: 'unchanged',
        cellIndex: pi,
        baseIndex: bi,
        cellId: pc.id,
        cellType: pc.cell_type,
        beforeSource: bc.source,
        afterSource: pc.source,
        outputChanged: false,
      });
    }
  };

  const emitGap = (bStart: number, bEnd: number, pStart: number, pEnd: number) => {
    if (!sharesAnyId) {
      // Pair positional replacements cleanly as `modified` when IDs are absent
      const paired = Math.min(bEnd - bStart, pEnd - pStart);
      for (let k = 0; k < paired; k++) {
        emitMatched(bStart + k, pStart + k);
      }
      for (let bi = bStart + paired; bi < bEnd; bi++) {
        const bc = baseCells[bi];
        removed += 1;
        cells.push({
          kind: 'removed',
          cellIndex: bi,
          baseIndex: bi,
          cellId: bc.id,
          cellType: bc.cell_type,
          beforeSource: bc.source,
          outputChanged: (bc.outputs?.length ?? 0) > 0,
        });
      }
      for (let pi = pStart + paired; pi < pEnd; pi++) {
        const pc = propCells[pi];
        added += 1;
        cells.push({
          kind: 'added',
          cellIndex: pi,
          cellId: pc.id,
          cellType: pc.cell_type,
          afterSource: pc.source,
          outputChanged: (pc.outputs?.length ?? 0) > 0,
        });
      }
      return;
    }

    for (let bi = bStart; bi < bEnd; bi++) {
      const bc = baseCells[bi];
      removed += 1;
      cells.push({
        kind: 'removed',
        cellIndex: bi,
        baseIndex: bi,
        cellId: bc.id,
        cellType: bc.cell_type,
        beforeSource: bc.source,
        outputChanged: (bc.outputs?.length ?? 0) > 0,
      });
    }
    for (let pi = pStart; pi < pEnd; pi++) {
      const pc = propCells[pi];
      added += 1;
      cells.push({
        kind: 'added',
        cellIndex: pi,
        cellId: pc.id,
        cellType: pc.cell_type,
        afterSource: pc.source,
        outputChanged: (pc.outputs?.length ?? 0) > 0,
      });
    }
  };

  let bi = 0;
  let pi = 0;
  for (const [ai, aj] of anchors) {
    emitGap(bi, ai, pi, aj);
    emitMatched(ai, aj);
    bi = ai + 1;
    pi = aj + 1;
  }
  emitGap(bi, baseCells.length, pi, propCells.length);

  return {
    cells,
    added,
    removed,
    modified,
    unchanged,
    metadataChanged: stableJson(baseDoc.metadata) !== stableJson(proposedDoc.metadata),
  };
}

// ---------- Immutable Cell Mutations ----------

export function insertCell(
  doc: NotebookDocument,
  index: number,
  cellType: NotebookCellType = 'code',
  initialSource = '',
): { doc: NotebookDocument; cellId: string; index: number } {
  const existing = new Set(doc.cells.map((c) => c.id));
  const cellId = generateCellId(existing);
  const clampedIndex = Math.max(0, Math.min(doc.cells.length, index));
  const newCell: NotebookCell = {
    id: cellId,
    cell_type: cellType,
    source: initialSource,
    _sourceWasArray: true,
    metadata: {},
    ...(cellType === 'code' ? { execution_count: null, outputs: [] } : {}),
  };
  const cells = [...doc.cells.slice(0, clampedIndex), newCell, ...doc.cells.slice(clampedIndex)];
  return { doc: { ...doc, cells }, cellId, index: clampedIndex };
}

export function deleteCell(doc: NotebookDocument, index: number): NotebookDocument {
  if (index < 0 || index >= doc.cells.length) return doc;
  const cells = [...doc.cells.slice(0, index), ...doc.cells.slice(index + 1)];
  return { ...doc, cells };
}

export function moveCell(doc: NotebookDocument, fromIndex: number, toIndex: number): NotebookDocument {
  const len = doc.cells.length;
  if (fromIndex < 0 || fromIndex >= len) return doc;
  const clampedTo = Math.max(0, Math.min(len - 1, toIndex));
  if (fromIndex === clampedTo) return doc;
  const cells = [...doc.cells];
  const [moved] = cells.splice(fromIndex, 1);
  cells.splice(clampedTo, 0, moved);
  return { ...doc, cells };
}

export function duplicateCell(
  doc: NotebookDocument,
  index: number,
): { doc: NotebookDocument; cellId: string; index: number } | null {
  if (index < 0 || index >= doc.cells.length) return null;
  const existing = new Set(doc.cells.map((c) => c.id));
  const cellId = generateCellId(existing);
  const copy = deepClone(doc.cells[index]);
  copy.id = cellId;
  const insertAt = index + 1;
  const cells = [...doc.cells.slice(0, insertAt), copy, ...doc.cells.slice(insertAt)];
  return { doc: { ...doc, cells }, cellId, index: insertAt };
}

export function updateCellSource(doc: NotebookDocument, index: number, source: string): NotebookDocument {
  if (index < 0 || index >= doc.cells.length) return doc;
  if (doc.cells[index].source === source) return doc;
  const cells = doc.cells.map((cell, i) => (i === index ? { ...cell, source } : cell));
  return { ...doc, cells };
}

export function convertCellType(
  doc: NotebookDocument,
  index: number,
  nextType: NotebookCellType,
): NotebookDocument {
  if (index < 0 || index >= doc.cells.length) return doc;
  const cur = doc.cells[index];
  if (cur.cell_type === nextType) return doc;
  const updated: NotebookCell = {
    ...cur,
    cell_type: nextType,
  };
  if (nextType === 'code') {
    updated.execution_count = cur.execution_count ?? null;
    updated.outputs = Array.isArray(cur.outputs) ? cur.outputs : [];
  } else {
    delete updated.execution_count;
    delete updated.outputs;
  }
  const cells = doc.cells.map((cell, i) => (i === index ? updated : cell));
  return { ...doc, cells };
}

export function clearCellOutputs(doc: NotebookDocument, index: number): NotebookDocument {
  if (index < 0 || index >= doc.cells.length) return doc;
  const cur = doc.cells[index];
  if (cur.cell_type !== 'code') return doc;
  if ((!cur.outputs || cur.outputs.length === 0) && cur.execution_count === null) return doc;
  const cells = doc.cells.map((cell, i) =>
    i === index ? { ...cell, outputs: [], execution_count: null } : cell,
  );
  return { ...doc, cells };
}

export function clearAllOutputs(doc: NotebookDocument): NotebookDocument {
  let changed = false;
  const cells = doc.cells.map((cell) => {
    if (cell.cell_type !== 'code') return cell;
    if ((cell.outputs && cell.outputs.length > 0) || cell.execution_count !== null) {
      changed = true;
      return { ...cell, outputs: [], execution_count: null };
    }
    return cell;
  });
  return changed ? { ...doc, cells } : doc;
}

export function isCellInputCollapsed(cell: NotebookCell): boolean {
  const jup = isPlainRecord(cell.metadata?.jupyter) ? cell.metadata.jupyter : null;
  return Boolean(jup?.source_hidden);
}

export function isCellOutputCollapsed(cell: NotebookCell): boolean {
  const jup = isPlainRecord(cell.metadata?.jupyter) ? cell.metadata.jupyter : null;
  if (jup && typeof jup.outputs_hidden === 'boolean') return jup.outputs_hidden;
  return Boolean(cell.metadata?.collapsed);
}

export function updateCellMetaCollapsed(
  doc: NotebookDocument,
  index: number,
  target: 'input' | 'output',
  collapsed: boolean,
): NotebookDocument {
  if (index < 0 || index >= doc.cells.length) return doc;
  const cur = doc.cells[index];
  const nextMeta = deepClone(cur.metadata ?? {});
  const nextJupyter = isPlainRecord(nextMeta.jupyter) ? { ...nextMeta.jupyter } : {};
  if (target === 'input') {
    if (collapsed) nextJupyter.source_hidden = true;
    else delete nextJupyter.source_hidden;
  } else {
    if (collapsed) {
      nextJupyter.outputs_hidden = true;
    } else {
      delete nextJupyter.outputs_hidden;
      delete nextMeta.collapsed;
    }
  }
  if (Object.keys(nextJupyter).length > 0) nextMeta.jupyter = nextJupyter;
  else delete nextMeta.jupyter;
  const cells = doc.cells.map((cell, i) => (i === index ? { ...cell, metadata: nextMeta } : cell));
  return { ...doc, cells };
}

// ---------- Markdown Cell Attachments & Export ----------

const ATTACHMENT_IMAGE_MIMES = ['image/png', 'image/jpeg', 'image/webp', 'image/gif', 'image/svg+xml'];

function utf8ToBase64(str: string): string {
  if (typeof globalThis.btoa === 'function') {
    const bytes = new TextEncoder().encode(str);
    let bin = '';
    for (let i = 0; i < bytes.length; i += 0x8000) {
      bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
    }
    return globalThis.btoa(bin);
  }
  // Node fallback without DOM globals
  const Buf = (globalThis as { Buffer?: { from(s: string, enc: string): { toString(enc: string): string } } }).Buffer;
  return Buf ? Buf.from(str, 'utf8').toString('base64') : '';
}

function base64ToUtf8(b64: string): string {
  try {
    if (typeof globalThis.atob === 'function') {
      const bin = globalThis.atob(b64);
      const bytes = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
      return new TextDecoder('utf-8', { fatal: false }).decode(bytes);
    }
    const Buf = (globalThis as { Buffer?: { from(s: string, enc: string): { toString(enc: string): string } } }).Buffer;
    return Buf ? Buf.from(b64, 'base64').toString('utf8') : '';
  } catch {
    return '';
  }
}

const SAFE_RASTER_DATA_URL_RE = /^data:image\/(?:png|jpe?g|gif|webp|bmp);base64,[A-Za-z0-9+/=\s]+$/i;
const SAFE_RASTER_MIME_RE = /^image\/(?:png|jpe?g|gif|webp|bmp)$/i;

function decodeSvgPayload(text: string): string {
  const trimmed = text.trim();
  if (!trimmed) return '';
  if (trimmed.startsWith('<')) return trimmed;
  const b64Match = /^data:image\/svg\+xml(?:;[^,]*)?;base64,([\s\S]+)$/i.exec(trimmed);
  if (b64Match) return base64ToUtf8(b64Match[1].replace(/\s+/g, ''));
  const plainMatch = /^data:image\/svg\+xml(?:;[^,]*)?,([\s\S]+)$/i.exec(trimmed);
  if (plainMatch) {
    try {
      return decodeURIComponent(plainMatch[1]);
    } catch {
      return plainMatch[1];
    }
  }
  return base64ToUtf8(trimmed.replace(/\s+/g, ''));
}

/** Resolve a Jupyter cell `attachment:<name>` reference into a safe inline `data:image/...` URL. */
export function resolveCellAttachmentDataUrl(
  attachments: NotebookAttachments | undefined,
  rawName: string,
  svgSanitizer?: (svg: string) => string | null,
): string | null {
  if (!attachments) return null;
  let name = rawName.trim();
  let bundle = attachments[name];
  if (!bundle) {
    try {
      const decoded = decodeURIComponent(name);
      if (decoded !== name) {
        name = decoded;
        bundle = attachments[name];
      }
    } catch {
      /* ignore invalid percent encoding */
    }
  }
  if (!isPlainRecord(bundle)) return null;

  const mime =
    ATTACHMENT_IMAGE_MIMES.find((m) => m in bundle) ??
    Object.keys(bundle).find((m) => m.toLowerCase().startsWith('image/'));
  if (!mime) return null;

  const rawVal = bundle[mime];
  if (isOutputRef(rawVal)) return null;
  const text = normalizeMultiline(rawVal).trim();
  if (!text) return null;

  if (mime.toLowerCase() === 'image/svg+xml' || /^data:image\/svg\+xml\b/i.test(text)) {
    const svgXml = decodeSvgPayload(text);
    if (!svgXml) return null;
    const clean = svgSanitizer ? svgSanitizer(svgXml) : svgXml;
    if (!clean) return null;
    return `data:image/svg+xml;base64,${utf8ToBase64(clean)}`;
  }

  if (/^data:/i.test(text)) {
    if (!SAFE_RASTER_DATA_URL_RE.test(text)) return null;
    const comma = text.indexOf(',');
    return `${text.slice(0, comma + 1)}${text.slice(comma + 1).replace(/\s+/g, '')}`;
  }

  if (!SAFE_RASTER_MIME_RE.test(mime)) return null;
  const cleanB64 = text.replace(/\s+/g, '');
  if (!cleanB64 || !/^[A-Za-z0-9+/=]+$/.test(cleanB64)) return null;
  return `data:${mime};base64,${cleanB64}`;
}

/**
 * Rewrite `![alt](attachment:name)` image references in Markdown cell source to inline `data:image/...` URLs
 * while skipping fenced code blocks and inline backtick code spans.
 */
export function inlineMarkdownAttachments(
  source: string,
  attachments?: NotebookAttachments,
  svgSanitizer?: (svg: string) => string | null,
): string {
  if (!attachments || !source.includes('attachment:')) return source;

  const replaceInline = (line: string): string => {
    let out = '';
    let i = 0;
    while (i < line.length) {
      if (line[i] === '`') {
        let ticks = 0;
        while (line[i + ticks] === '`') ticks++;
        let j = i + ticks;
        let closed = -1;
        while (j < line.length) {
          if (line[j] === '`') {
            let run = 0;
            while (line[j + run] === '`') run++;
            if (run === ticks) {
              closed = j + run;
              break;
            }
            j += run;
            continue;
          }
          j++;
        }
        const end = closed > 0 ? closed : i + ticks;
        out += line.slice(i, end);
        i = end;
        continue;
      }
      if (line[i] === '!' && line[i + 1] === '[') {
        const rest = line.slice(i);
        const m = /^!\[([^\]]*)\]\(\s*attachment:([^)\s]+)((?:\s+"[^"]*")?)\s*\)/.exec(rest);
        if (m) {
          const dataUrl = resolveCellAttachmentDataUrl(attachments, m[2], svgSanitizer);
          if (dataUrl) {
            out += `![${m[1]}](${dataUrl}${m[3] ?? ''})`;
            i += m[0].length;
            continue;
          }
        }
      }
      out += line[i];
      i++;
    }
    return out;
  };

  const lines = source.split('\n');
  let fenceChar = '';
  let fenceLen = 0;
  return lines
    .map((line) => {
      const fm = /^\s{0,3}(`{3,}|~{3,})/.exec(line);
      if (fm) {
        const ch = fm[1][0];
        const len = fm[1].length;
        if (!fenceChar) {
          fenceChar = ch;
          fenceLen = len;
          return line;
        }
        if (ch === fenceChar && len >= fenceLen && line.trim().length === len) {
          fenceChar = '';
          fenceLen = 0;
          return line;
        }
      }
      if (fenceChar) return line;
      return replaceInline(line);
    })
    .join('\n');
}

export interface ParsedLatexInput {
  mode: 'katex' | 'markdown';
  tex: string;
  display: boolean;
}

/**
 * Classify a `text/latex` output payload for direct KaTeX rendering vs mixed Markdown+math rendering.
 * Strips outer `$$...$$`, `\[...\]`, `\(...\)`, or `$...$` ONLY when no interior delimiters exist,
 * so multi-block LaTeX (e.g. `$$a$$\n$$b$$`) falls through cleanly to `'markdown'` mode.
 */
export function parseLatexInput(raw: string): ParsedLatexInput {
  const s = raw.trim();
  if (!s) return { mode: 'katex', tex: '', display: true };
  if (s.startsWith('$$') && s.endsWith('$$') && s.length >= 4) {
    const inner = s.slice(2, -2);
    if (!inner.includes('$$')) {
      return { mode: 'katex', tex: inner.trim(), display: true };
    }
  }
  if (s.startsWith('\\[') && s.endsWith('\\]') && s.length >= 4) {
    const inner = s.slice(2, -2);
    if (!inner.includes('\\[') && !inner.includes('\\]')) {
      return { mode: 'katex', tex: inner.trim(), display: true };
    }
  }
  if (s.startsWith('\\(') && s.endsWith('\\)') && s.length >= 4) {
    const inner = s.slice(2, -2);
    if (!inner.includes('\\(') && !inner.includes('\\)')) {
      return { mode: 'katex', tex: inner.trim(), display: false };
    }
  }
  if (s.startsWith('$') && !s.startsWith('$$') && s.endsWith('$') && s.length >= 2) {
    const inner = s.slice(1, -1);
    if (!inner.includes('$')) {
      return { mode: 'katex', tex: inner.trim(), display: inner.includes('\n') };
    }
  }
  if (/^\\begin\{[a-zA-Z*]+\}/.test(s) && !s.includes('$$') && !s.includes('\\[')) {
    return { mode: 'katex', tex: s, display: true };
  }
  // Multi-block or prose+math payloads: normalize `\[...\]` / `\(...\)` to `$$...$$` / `$...$` for Markdown math hydration
  if (s.includes('$') || s.includes('\\[') || s.includes('\\(')) {
    const normalized = s
      .replace(/\\\[([\s\S]*?)\\\]/g, (_, inner: string) => `$$\n${inner.trim()}\n$$`)
      .replace(/\\\(([\s\S]*?)\\\)/g, (_, inner: string) => `$${inner.trim()}$`);
    return { mode: 'markdown', tex: normalized, display: true };
  }
  return { mode: 'katex', tex: s, display: true };
}

function makeFencedBlock(lang: string, body: string): string {
  if (!body.includes('```')) {
    return `\`\`\`${lang}\n${body}\n\`\`\``;
  }
  let fence = '~~~~';
  while (body.includes(fence)) {
    fence += '~';
  }
  return `${fence}${lang}\n${body}\n${fence}`;
}

/** Convert a notebook into clean standalone Markdown (code blocks + Markdown cells + text outputs). */
export function notebookToMarkdown(doc: NotebookDocument, title?: string): string {
  const lang = getNotebookLanguage(doc);
  const parts: string[] = [];
  if (title) parts.push(`# ${title}`);
  for (const cell of doc.cells) {
    const src = cell.source.trimEnd();
    if (cell.cell_type === 'markdown') {
      if (src) parts.push(src);
      continue;
    }
    if (cell.cell_type === 'raw') {
      parts.push(makeFencedBlock('text', src));
      continue;
    }
    parts.push(makeFencedBlock(lang, src));
    const merged = mergeAdjacentStreams(cell.outputs);
    for (const item of merged) {
      const out = item.output;
      if (out.output_type === 'stream' && !isOutputRef((out as NotebookStreamOutput).text)) {
        const txt = stripAnsi(normalizeMultiline((out as NotebookStreamOutput).text)).trimEnd();
        if (txt) parts.push(makeFencedBlock('text', txt));
      } else if (out.output_type === 'error') {
        const err = out as NotebookErrorOutput;
        parts.push(makeFencedBlock('text', `${err.ename}: ${err.evalue}`));
      } else if (out.output_type === 'display_data' || out.output_type === 'execute_result') {
        const data = (out as NotebookDisplayDataOutput | NotebookExecuteResultOutput).data;
        if (typeof data['text/markdown'] === 'string' || Array.isArray(data['text/markdown'])) {
          const md = normalizeMultiline(data['text/markdown']).trimEnd();
          if (md) parts.push(md);
        } else if (typeof data['text/plain'] === 'string' || Array.isArray(data['text/plain'])) {
          const txt = stripAnsi(normalizeMultiline(data['text/plain'])).trimEnd();
          if (txt && !txt.startsWith('<Figure ')) {
            parts.push(makeFencedBlock('text', txt));
          }
        }
      }
    }
  }
  return `${parts.join('\n\n')}\n`;
}
