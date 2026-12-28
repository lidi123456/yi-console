// Doc-kind-aware AI Copilot context, system prompt, and cell/line diff helpers shared by
// NoteAiSidePane (Notes right-dock AI side-chat) across Markdown (.md), HTML Artifacts (.html),
// and Jupyter Notebooks (.ipynb).

import type { NoteDetail } from '../../notes.ts';
import {
  diffNotebooks,
  getNotebookKernelDisplayName,
  normalizeMultiline,
  parseNotebook,
  type NotebookDiffSummary,
} from '../notebook/nbModel.ts';
import type { NoteSelectionContext } from './NoteEditor.tsx';

export type NoteCopilotPolicy = 'confirm' | 'direct';
export type NoteCopilotDocKind = 'notebook' | 'html' | 'canvas' | 'markdown';

const MAX_HTML_CONTEXT_CHARS = 24_000;
const MAX_NOTEBOOK_CONTEXT_CHARS = 20_000;
const MAX_NOTEBOOK_CELL_TEXT_OUT_CHARS = 400;

export function capHtmlContextText(text: string, maxChars = MAX_HTML_CONTEXT_CHARS): string {
  if (text.length <= maxChars) return text;
  return `${text.slice(0, maxChars)}\n<!-- truncated ${text.length - maxChars} chars; call notes_call(action="get") for full HTML -->`;
}

export function resolveNoteDocKind(detail: Pick<NoteDetail, 'meta'>): NoteCopilotDocKind {
  const k = detail.meta.docKind;
  if (k === 'notebook') return 'notebook';
  if (k === 'html') return 'html';
  if (k === 'canvas') return 'canvas';
  const p = detail.meta.path.toLowerCase();
  if (p.endsWith('.ipynb')) return 'notebook';
  if (p.endsWith('.html') || p.endsWith('.htm')) return 'html';
  if (p.endsWith('.canvas')) return 'canvas';
  return 'markdown';
}

export function buildCopilotSystemPrompt(detail: NoteDetail, policy: NoteCopilotPolicy): string {
  const docKind = resolveNoteDocKind(detail);
  const modeHint =
    policy === 'confirm'
      ? docKind === 'notebook'
        ? 'Write policy is CONFIRM: every edit you make with yi_notes is staged as a cell-level Diff preview for the user to review and accept/reject.'
        : docKind === 'html'
          ? 'Write policy is CONFIRM: every edit you make with yi_notes is staged as a live HTML Preview + Source Diff for the user to review and accept/reject.'
          : docKind === 'canvas'
            ? 'Write policy is CONFIRM: every edit you make with yi_notes is staged as a live Canvas Proposal preview for the user to review and accept/reject.'
            : 'Write policy is CONFIRM: every edit you make with yi_notes is staged as a live Diff preview for the user to review and accept/reject.'
      : 'Write policy is DIRECT: edits apply immediately with a 1-click Undo snapshot.';

  if (docKind === 'canvas') {
    return [
      'You are an inline AI spatial canvas architect inside Yi Console Notes.',
      `Active JSON Canvas 1.0 board (.canvas): vaultId="${detail.meta.vaultId}", path="${detail.meta.path}", title="${detail.meta.title}".`,
      modeHint,
      'Rules:',
      '- Always use `yi_notes` (`notes_call`) to inspect or modify this `.canvas` board.',
      '- NEVER call `patch_text`, `update`, or `append` on `.canvas` files; ALWAYS use `notes_call(action="get_canvas", args={ vaultId, path })` to read nodes/edges and `notes_call(action="patch_canvas", args={ vaultId, path, addNodes?, updateNodes?, removeNodes?, addEdges?, updateEdges?, removeEdges? })` for structured edits.',
      '- Preserve untouched node positions, colors, and existing connections unless the user explicitly asks to rearrange them.',
      '- Never create cyclic `.canvas` file-card references.',
      '- Your working directory is the Notes vault (when running on the vault host). NEVER use native file-editing tools or shell commands to modify, create, or delete canvas or note files directly on disk—always go through `yi_notes` (`notes_call`) so Diff review, version history, and 1-click Undo stay intact.',
      '- Keep replies concise and summarize which nodes or edges you added, updated, or connected.',
    ].join('\n');
  }

  if (docKind === 'notebook') {
    return [
      'You are an inline AI notebook assistant inside Yi Console Notes.',
      `Active Jupyter notebook (.ipynb): vaultId="${detail.meta.vaultId}", path="${detail.meta.path}", title="${detail.meta.title}".`,
      modeHint,
      'Rules:',
      '- Always use `yi_notes` (`notes_call`) to inspect or modify this notebook.',
      '- NEVER call `patch_text`, `update`, or `append` on `.ipynb` files; ALWAYS use `notes_call(action="update_notebook", args={ vaultId, path, ops: [...] })` with structured cell operations (`replace_cells`, `update_cell`, `insert_cell`, `delete_cell`, `clear_outputs`).',
      '- Call `notes_call(action="get", args={ vaultId, path })` first if you need exact cell indices, cell IDs, or full cell sources.',
      '- To inspect embedded chart or raster image outputs visually, call `notes_call(action="get_cell_image", args={ vaultId, path, cellIndex, outputIndex })`.',
      '- Preserve untouched cells and existing execution outputs unless the user asks to modify or clear them.',
      '- Your working directory is the Notes vault (when running on the vault host). NEVER use native file-editing tools or shell commands to modify, create, or delete notebook or note files directly on disk—always go through `yi_notes` (`notes_call`) so Diff review, version history, and 1-click Undo stay intact.',
      '- Keep replies concise and summarize which cells you added, edited, or fixed.',
    ].join('\n');
  }

  if (docKind === 'html') {
    return [
      'You are an inline AI HTML artifact designer and engineer inside Yi Console Notes.',
      `Active HTML artifact (.html): vaultId="${detail.meta.vaultId}", path="${detail.meta.path}", title="${detail.meta.title}".`,
      modeHint,
      'Rules:',
      '- Always use `yi_notes` (`notes_call`) to inspect or modify this HTML artifact.',
      '- Prefer `patch_text` with surgical `{ oldText, newText }` edits for targeted HTML/CSS/JS adjustments; use `update` (`args: { vaultId, path, html }`) only when restructuring most of the document.',
      '- Call `notes_call(action="get", args={ vaultId, path })` first if you need exact current HTML lines before patching.',
      '- The artifact renders in a strict `sandbox="allow-scripts"` iframe that is offline by default: keep styles, scripts, and SVG charts self-contained inline without requiring external CDN links unless the user explicitly asks for one.',
      '- Keep responsive layout clean in both full-width Notes view and narrow side-panel preview, and preserve `<meta name="yi-artifact">` tags.',
      '- Your working directory is the Notes vault (when running on the vault host). NEVER use native file-editing tools or shell commands to modify, create, or delete HTML artifact or note files directly on disk—always go through `yi_notes` (`notes_call`) so Diff review, version history, and 1-click Undo stay intact.',
      '- Keep replies concise and summarize the visual or interactive changes you made.',
    ].join('\n');
  }

  return [
    'You are an inline AI writing and editing assistant inside Yi Console Notes.',
    `Active note: vaultId="${detail.meta.vaultId}", path="${detail.meta.path}", title="${detail.meta.title}".`,
    modeHint,
    'Rules:',
    '- Always use `yi_notes` (`notes_call`) to inspect or modify notes. Prefer `patch_text` with surgical `{ oldText, newText }` edits rather than rewriting the whole file.',
    '- Call `notes_call(action="get", args={ vaultId, path })` first if you need exact current text or line numbers before patching.',
    '- For embedded `.excalidraw.png` whiteboards, use `get_board` to read nodes/arrows and `patch_board` (prefer incremental `ops` over `replaceMermaid`) to edit them while preserving manual layout; use `create_board` to generate a new editable whiteboard.',
    '- Your working directory is the Notes vault (when running on the vault host). NEVER use native file-editing tools or shell commands to modify, create, or delete note or whiteboard files directly on disk—always go through `yi_notes` (`notes_call`) so Diff review, version history, and 1-click Undo stay intact.',
    '- Keep replies concise and summarize exactly what you changed in the note.',
  ].join('\n');
}

/** Build a compact, Base64-free summary of a Jupyter notebook suitable for AI side-chat context. */
export function summarizeNotebookForCopilot(raw: string, maxChars = MAX_NOTEBOOK_CONTEXT_CHARS): string {
  const { doc, error } = parseNotebook(raw);
  if (!doc) {
    return error ? `(unparseable notebook JSON: ${error})` : '(empty notebook)';
  }
  const kernel = getNotebookKernelDisplayName(doc);
  const lines: string[] = [
    `Jupyter Notebook (${kernel}, ${doc.cells.length} cells, nbformat ${doc.nbformat}.${doc.nbformat_minor})`,
  ];

  for (let i = 0; i < doc.cells.length; i++) {
    const cell = doc.cells[i];
    const exec =
      cell.cell_type === 'code'
        ? cell.execution_count != null
          ? ` [${cell.execution_count}]`
          : ' [ ]'
        : '';
    const hdr = `--- Cell ${i} (${cell.cell_type}${exec}, id=${cell.id}) ---`;
    const body = cell.source.trim() || '(empty cell)';
    const outHints: string[] = [];

    if (cell.cell_type === 'code' && cell.outputs && cell.outputs.length > 0) {
      for (let oi = 0; oi < cell.outputs.length; oi++) {
        const out = cell.outputs[oi];
        if (out.output_type === 'stream') {
          const txt = normalizeMultiline(out.text).trim();
          const clipped =
            txt.length > MAX_NOTEBOOK_CELL_TEXT_OUT_CHARS
              ? `${txt.slice(0, MAX_NOTEBOOK_CELL_TEXT_OUT_CHARS)}…`
              : txt;
          outHints.push(`[output ${oi} ${out.name}]: ${clipped}`);
        } else if (out.output_type === 'error') {
          outHints.push(`[output ${oi} error]: ${out.ename}: ${out.evalue}`);
        } else if (out.output_type === 'display_data' || out.output_type === 'execute_result') {
          const dataObj =
            'data' in out && out.data && typeof out.data === 'object'
              ? (out.data as Record<string, unknown>)
              : null;
          const mimes = dataObj ? Object.keys(dataObj) : [];
          const hasImage = mimes.some((m) => m.startsWith('image/'));
          const plain =
            dataObj && dataObj['text/plain'] !== undefined
              ? normalizeMultiline(dataObj['text/plain']).trim()
              : '';
          const plainHint =
            plain && !hasImage
              ? ` — ${plain.length > 180 ? `${plain.slice(0, 180)}…` : plain}`
              : '';
          const imgHint = hasImage
            ? ` (use get_cell_image with cellIndex=${i}, outputIndex=${oi})`
            : '';
          outHints.push(`[output ${oi} ${out.output_type}: ${mimes.join(', ')}]${plainHint}${imgHint}`);
        }
      }
    }

    const block = [hdr, body, ...outHints].join('\n');
    const curLen = lines.reduce((acc, s) => acc + s.length + 1, 0);
    if (curLen + block.length > maxChars) {
      lines.push(
        `... (truncated ${doc.cells.length - i} remaining cell(s); call notes_call(action="get") to inspect full notebook)`,
      );
      break;
    }
    lines.push(block);
  }

  return lines.join('\n\n');
}

export function buildCopilotContextPayload(
  detail: NoteDetail,
  selection: NoteSelectionContext | null,
): { content: string; fromLine: number; toLine: number; comment?: string } {
  const docKind = resolveNoteDocKind(detail);
  if (selection) {
    const content =
      selection.text.length > MAX_HTML_CONTEXT_CHARS
        ? docKind === 'html'
          ? capHtmlContextText(selection.text)
          : `${selection.text.slice(0, MAX_HTML_CONTEXT_CHARS)}\n... (truncated ${selection.text.length - MAX_HTML_CONTEXT_CHARS} chars; call notes_call(action="get") for full content)`
        : selection.text;
    return {
      content,
      fromLine: selection.fromLine,
      toLine: selection.toLine,
      comment:
        selection.fromLine === selection.toLine
          ? `L${selection.fromLine}`
          : `L${selection.fromLine}-${selection.toLine}`,
    };
  }

  if (docKind === 'html') {
    const raw = detail.raw || '';
    const totalLines = Math.max(1, raw.split('\n').length);
    if (!raw.trim()) {
      return { content: '(empty HTML artifact)', fromLine: 1, toLine: 1 };
    }
    return { content: capHtmlContextText(raw), fromLine: 1, toLine: totalLines };
  }

  if (docKind === 'canvas') {
    const raw = detail.raw || '';
    const totalLines = Math.max(1, raw.split('\n').length);
    if (!raw.trim()) {
      return { content: '(empty JSON Canvas)', fromLine: 1, toLine: 1 };
    }
    const content =
      raw.length > MAX_HTML_CONTEXT_CHARS
        ? `${raw.slice(0, MAX_HTML_CONTEXT_CHARS)}\n... (truncated ${raw.length - MAX_HTML_CONTEXT_CHARS} chars; call notes_call(action="get_canvas") for full canvas)`
        : raw;
    return { content, fromLine: 1, toLine: totalLines };
  }

  if (docKind === 'notebook') {
    const summary = summarizeNotebookForCopilot(detail.raw || '');
    const cellCount = Math.max(1, detail.meta.cellCount ?? 1);
    return {
      content: summary,
      fromLine: 1,
      toLine: cellCount,
      comment: `${detail.meta.cellCount ?? 0} cells`,
    };
  }

  const totalLines = Math.max(1, detail.body.split('\n').length);
  return {
    content: detail.body.trim() || '(empty note)',
    fromLine: 1,
    toLine: totalLines,
  };
}

export function buildPromoteSessionBody(detail: NoteDetail): string {
  const docKind = resolveNoteDocKind(detail);
  if (docKind === 'html') {
    const raw = detail.raw || '';
    return raw.length > MAX_HTML_CONTEXT_CHARS
      ? `${raw.slice(0, MAX_HTML_CONTEXT_CHARS)}\n<!-- truncated -->`
      : raw;
  }
  if (docKind === 'canvas') {
    const raw = detail.raw || '';
    return raw.length > MAX_HTML_CONTEXT_CHARS
      ? `${raw.slice(0, MAX_HTML_CONTEXT_CHARS)}\n... (truncated)`
      : raw;
  }
  if (docKind === 'notebook') {
    return summarizeNotebookForCopilot(detail.raw || '');
  }
  return detail.body;
}

export function computeNotebookPendingDiffSummary(
  currentRaw: string,
  proposedRaw: string | null | undefined,
): NotebookDiffSummary | null {
  if (!proposedRaw) return null;
  const cur = parseNotebook(currentRaw).doc;
  const next = parseNotebook(proposedRaw).doc;
  if (!cur || !next) return null;
  return diffNotebooks(cur, next);
}
