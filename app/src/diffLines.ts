import { structuredPatch } from 'diff';
import type { FileDiff } from './types';

export interface DiffLine {
  t: 'add' | 'del' | 'ctx' | 'hunk';
  text: string;
  /** Line number: from the old file for deleted lines, from the new file for the rest */
  n?: number;
}

const HUNK_HEAD_RE = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/;
const DIFF_HEADER_RE =
  /^(?:diff --git |---|\+\+\+|index [0-9a-f]+\.\.[0-9a-f]+|new file mode |deleted file mode |old mode |new mode |similarity index |dissimilarity index |rename from |rename to |copy from |copy to |Binary files |GIT binary patch)/;

/** Take the old and new start line numbers from the @@ header, then number every line */
function numbered(raw: DiffLine[]): DiffLine[] {
  let o = 0;
  let nn = 0;
  return raw.map((l) => {
    if (l.t === 'hunk') {
      const m = /^@@ -(\d+)(?:,\d+)? \+(\d+)/.exec(l.text);
      if (m) {
        o = +m[1];
        nn = +m[2];
      }
      return l;
    }
    if (l.t === 'del') return { ...l, n: o++ };
    if (l.t === 'add') return { ...l, n: nn++ };
    o++;
    return { ...l, n: nn++ };
  });
}

export function diffLines(d: FileDiff): DiffLine[] {
  if (d.unified) {
    const out: DiffLine[] = [];
    let oldRem = 0;
    let newRem = 0;
    let inHunk = false;
    const normalized = d.unified.replace(/\r\n/g, '\n').replace(/\r/g, '\n');
    const hasHunkHeader = /(?:^|\n)@@/.test(normalized);
    // A patch ends with a newline: drop it so it doesn't show up as an extra empty context line
    for (const l of normalized.replace(/\n$/, '').split('\n')) {
      // "\ No newline at end of file" is a marker, not a line of the file
      if (l.startsWith('\\')) continue;
      if (inHunk) {
        if (l.startsWith('+') && newRem > 0) {
          out.push({ t: 'add', text: l.slice(1) });
          newRem--;
          if (oldRem === 0 && newRem === 0) inHunk = false;
          continue;
        }
        if (l.startsWith('-') && oldRem > 0) {
          out.push({ t: 'del', text: l.slice(1) });
          oldRem--;
          if (oldRem === 0 && newRem === 0) inHunk = false;
          continue;
        }
        if ((l.startsWith(' ') || l === '') && oldRem > 0 && newRem > 0) {
          out.push({ t: 'ctx', text: l.startsWith(' ') ? l.slice(1) : '' });
          oldRem--;
          newRem--;
          if (oldRem === 0 && newRem === 0) inHunk = false;
          continue;
        }
        // Unexpected non-body line (e.g. truncated hunk or next file header): exit hunk and re-classify
        inHunk = false;
        oldRem = 0;
        newRem = 0;
      }
      const hm = HUNK_HEAD_RE.exec(l);
      if (hm) {
        oldRem = hm[2] !== undefined ? +hm[2] : 1;
        newRem = hm[4] !== undefined ? +hm[4] : 1;
        inHunk = oldRem > 0 || newRem > 0;
        out.push({ t: 'hunk', text: l });
        continue;
      }
      if (l.startsWith('@@')) {
        // Fallback for combined or non-standard @@ headers without numeric counts
        oldRem = Number.POSITIVE_INFINITY;
        newRem = Number.POSITIVE_INFINITY;
        inHunk = true;
        out.push({ t: 'hunk', text: l });
        continue;
      }
      if (DIFF_HEADER_RE.test(l)) {
        // Keep file/binary headers as hunk rows; skip noisy git extended metadata (index, mode, rename/copy)
        if (l.startsWith('---') || l.startsWith('+++') || l.startsWith('diff --git ') || l.startsWith('Binary files ')) {
          out.push({ t: 'hunk', text: l });
        }
        continue;
      }
      // Headerless synthetic diff snippet (no @@ headers anywhere in the payload)
      if (!hasHunkHeader) {
        if (l.startsWith('+')) out.push({ t: 'add', text: l.slice(1) });
        else if (l.startsWith('-')) out.push({ t: 'del', text: l.slice(1) });
        else if (l.startsWith(' ')) out.push({ t: 'ctx', text: l.slice(1) });
      }
    }
    return numbered(out);
  }
  const p = structuredPatch(d.path, d.path, d.oldText ?? '', d.newText ?? '', '', '', { context: 3 });
  const out: DiffLine[] = [];
  for (const h of p.hunks) {
    out.push({ t: 'hunk', text: `@@ -${h.oldStart},${h.oldLines} +${h.newStart},${h.newLines} @@` });
    for (const l of h.lines) {
      if (l.startsWith('\\')) continue;
      out.push({ t: l[0] === '+' ? 'add' : l[0] === '-' ? 'del' : 'ctx', text: l.slice(1) });
    }
  }
  return numbered(out);
}

function countTextLines(text: string): number {
  if (!text) return 0;
  let nl = 0;
  for (let i = 0; i < text.length; i++) {
    if (text.charCodeAt(i) === 10) nl++;
  }
  return text.charCodeAt(text.length - 1) === 10 ? nl : nl + 1;
}

/** Fast `+add` / `-del` line counts matching `diffLines(d)` without allocating `DiffLine[]`, numbering lines,
 *  or running Myers diff for pure file creations / deletions / unified patches. */
export function countDiffLines(d: FileDiff): { add: number; del: number } {
  if (d.unified) {
    let add = 0;
    let del = 0;
    let oldRem = 0;
    let newRem = 0;
    let inHunk = false;
    const normalized = d.unified.replace(/\r\n/g, '\n').replace(/\r/g, '\n');
    const hasHunkHeader = /(?:^|\n)@@/.test(normalized);
    for (const l of normalized.replace(/\n$/, '').split('\n')) {
      if (l.startsWith('\\')) continue;
      if (inHunk) {
        if (l.startsWith('+') && newRem > 0) {
          add++;
          newRem--;
          if (oldRem === 0 && newRem === 0) inHunk = false;
          continue;
        }
        if (l.startsWith('-') && oldRem > 0) {
          del++;
          oldRem--;
          if (oldRem === 0 && newRem === 0) inHunk = false;
          continue;
        }
        if ((l.startsWith(' ') || l === '') && oldRem > 0 && newRem > 0) {
          oldRem--;
          newRem--;
          if (oldRem === 0 && newRem === 0) inHunk = false;
          continue;
        }
        inHunk = false;
        oldRem = 0;
        newRem = 0;
      }
      const hm = HUNK_HEAD_RE.exec(l);
      if (hm) {
        oldRem = hm[2] !== undefined ? +hm[2] : 1;
        newRem = hm[4] !== undefined ? +hm[4] : 1;
        inHunk = oldRem > 0 || newRem > 0;
        continue;
      }
      if (l.startsWith('@@')) {
        oldRem = Number.POSITIVE_INFINITY;
        newRem = Number.POSITIVE_INFINITY;
        inHunk = true;
        continue;
      }
      if (DIFF_HEADER_RE.test(l)) continue;
      if (!hasHunkHeader) {
        if (l.startsWith('+')) add++;
        else if (l.startsWith('-')) del++;
      }
    }
    return { add, del };
  }
  const oldText = d.oldText ?? '';
  const newText = d.newText ?? '';
  if (oldText === newText) return { add: 0, del: 0 };
  if (!oldText) return { add: countTextLines(newText), del: 0 };
  if (!newText) return { add: 0, del: countTextLines(oldText) };
  const p = structuredPatch(d.path, d.path, oldText, newText, '', '', { context: 3 });
  let add = 0;
  let del = 0;
  for (const h of p.hunks) {
    for (const l of h.lines) {
      if (l.startsWith('\\')) continue;
      if (l.charCodeAt(0) === 43) add++;
      else if (l.charCodeAt(0) === 45) del++;
    }
  }
  return { add, del };
}
