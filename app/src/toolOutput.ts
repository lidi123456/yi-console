export interface ParsedOut {
  text: string;
  exitCode?: number;
  count?: number;
  tasks?: { done: boolean; text: string }[];
}

export function parseOutput(raw: string): ParsedOut {
  let v: unknown = raw;
  for (let i = 0; i < 2 && typeof v === 'string' && /^\s*["{]/.test(v); i++) {
    try {
      v = JSON.parse(v);
    } catch {
      break;
    }
  }
  if (typeof v === 'string') {
    // A failed Kiro command only returns one line, "exit code: N"
    const ec = /^exit code: (-?\d+)\s*/.exec(v);
    if (ec) return { text: v.slice(ec[0].length), exitCode: +ec[1] };
    // OpenCode appends a trailing "exit code: N" line on non-zero shell exits
    const tailEc = /(?:^|\n)exit code: (-?\d+)\s*$/.exec(v);
    if (tailEc) return { text: v.slice(0, tailEc.index), exitCode: +tailEc[1] };
    // Claude's Grep / Glob: no results, or "Found N files" at the start in files_with_matches mode
    if (/^No (files|matches) found/i.test(v)) return { text: v, count: 0 };
    const m = /^Found (\d+) (files?|matches?|lines?)/i.exec(v);
    return { text: v, count: m ? +m[1] : undefined };
  }
  if (!v || typeof v !== 'object') return { text: raw };
  let o = v as Record<string, unknown>;
  // Kiro: {"items":[{"Json":{…}}]} or {"items":[{"Text":"…"}]}
  const first = Array.isArray(o.items) ? (o.items[0] as Record<string, unknown> | undefined) : undefined;
  if (first && typeof first.Text === 'string') return parseOutput(first.Text);
  if (first?.Json && typeof first.Json === 'object') o = first.Json as Record<string, unknown>;
  if (typeof o.content === 'string') return { text: o.content };
  if (Array.isArray(o.tasks)) {
    const tasks = (o.tasks as Record<string, unknown>[]).map((t) => ({ done: !!t.completed, text: String(t.task_description ?? t.content ?? '') }));
    return { text: raw, tasks };
  }
  if ('exitCode' in o || 'stdout' in o) {
    const text = [o.stdout, o.stderr].filter((x) => typeof x === 'string' && x).join('\n');
    return { text, exitCode: typeof o.exitCode === 'number' ? o.exitCode : undefined };
  }
  const n = o.totalMatches ?? o.numMatches ?? o.totalFiles ?? o.numFiles;
  if (typeof n === 'number') return { text: raw, count: n };
  return { text: raw };
}

function isWhitespaceChar(s: string, idx: number): boolean {
  const c = s.charCodeAt(idx);
  if (c === 32 || (c >= 9 && c <= 13)) return true;
  return c > 127 && /\s/.test(s[idx]);
}

/** Find the first non-whitespace character without slicing or scanning past leading whitespace. */
function firstNonWhitespaceChar(s: string): string {
  for (let i = 0; i < s.length; i++) {
    if (!isWhitespaceChar(s, i)) return s[i];
  }
  return '';
}

/** Fast failure predicate matching `toolView(it).err` without running `toolArg` or full `JSON.parse` on 64 KiB outputs
 *  in collapsed `ActGroup` rows. Falls back to `parseOutput` only when JSON-wrapped output contains an exit-code marker. */
export function isToolFailed(it: {
  result?: { isError?: boolean; output?: string };
  desktop?: { status?: string };
}): boolean {
  if (it.result?.isError) return true;
  if (it.desktop?.status === 'failed') return true;
  const raw = it.result?.output;
  if (!raw) return false;
  const first = firstNonWhitespaceChar(raw);
  if (first === '{' || first === '"') {
    if (!raw.includes('exitCode') && !raw.includes('exit code:')) return false;
    return (parseOutput(raw).exitCode ?? 0) !== 0;
  }
  const head = raw.length > 32 ? raw.slice(0, 32) : raw;
  const headEc = /^exit code: (-?\d+)\s*/.exec(head);
  if (headEc) return +headEc[1] !== 0;
  // Walk backwards past any amount of trailing whitespace so long trailing blank lines never defeat detection.
  let end = raw.length;
  while (end > 0 && isWhitespaceChar(raw, end - 1)) end--;
  if (end === 0) return false;
  // Only allow matching `^` when no prefix was truncated; when sliced mid-string require a preceding `\n`.
  const start = Math.max(0, end - 48);
  const tail = raw.slice(start, end);
  const tailEc = start === 0 ? /(?:^|\n)exit code: (-?\d+)$/.exec(tail) : /\nexit code: (-?\d+)$/.exec(tail);
  if (tailEc) return +tailEc[1] !== 0;
  return false;
}
