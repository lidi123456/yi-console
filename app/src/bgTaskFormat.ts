export interface BgTaskKindLike {
  kind: string;
  inspectable?: boolean;
}

const JSON_DETAIL_KEYS = [
  'file_path',
  'Path',
  'TargetFile',
  'path',
  'DirectoryPath',
  'command',
  'CommandLine',
  'cmd',
  'query',
  'Query',
  'pattern',
  'Pattern',
  'url',
  'Url',
  'toolSummary',
  'description',
  'Role',
  'Message',
  'message',
] as const;

const LINE_RANGE_RE = /^(.*?)\s+:(\d+)(?:[-–](\d+))?$/;

/** Collapse multi-line commands or summaries into a single trimmed line. */
export function oneLine(s: string): string {
  return s.replace(/\s+/g, ' ').trim();
}

/** True when a background task represents an inspectable subagent. */
export function isSubagentBgTask(t: BgTaskKindLike): boolean {
  return !!(t.inspectable || t.kind === 'local_agent');
}

/** Pick header phrasing based on whether all running items are subagents, all bash commands, or mixed tasks. */
export function bgTasksHeaderKind(tasks: readonly BgTaskKindLike[]): 'subagents' | 'commands' | 'tasks' {
  if (!tasks.length) return 'tasks';
  if (tasks.every((t) => isSubagentBgTask(t) || t.kind === 'remote_agent')) return 'subagents';
  if (tasks.every((t) => t.kind === 'local_bash')) return 'commands';
  return 'tasks';
}

function posInt(v: unknown): number | null {
  return typeof v === 'number' && Number.isFinite(v) && v > 0 ? Math.floor(v) : null;
}

function formatLineRange(start: number | null, end: number | null): string {
  if (start && end && end >= start) return ` :${start}–${end}`;
  if (start) return ` :${start}`;
  if (end) return ` :1–${end}`;
  return '';
}

function extractFromJsonLike(raw: string): string | null {
  try {
    const parsed = JSON.parse(raw) as unknown;
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      const obj = parsed as Record<string, unknown>;
      for (const k of JSON_DETAIL_KEYS) {
        const val = obj[k];
        if (typeof val === 'string' && val.trim()) {
          const isPathKey =
            k === 'file_path' || k === 'Path' || k === 'TargetFile' || k === 'path' || k === 'DirectoryPath';
          const start = isPathKey ? posInt(obj.StartLine ?? obj.start_line) : null;
          const end = isPathKey ? posInt(obj.EndLine ?? obj.end_line) : null;
          return oneLine(val) + formatLineRange(start, end);
        }
      }
      return Object.keys(obj).length === 0 ? '' : null;
    }
  } catch {
    // Older daemons could truncate raw JSON mid-string; extract the primary field cleanly via regex.
  }

  for (const k of JSON_DETAIL_KEYS) {
    const re = new RegExp(`"${k}"\\s*:\\s*"((?:[^"\\\\]|\\\\.)*)(?:"|$)`);
    const m = re.exec(raw);
    if (m?.[1]?.trim()) {
      const unescaped = m[1].replace(/\\(.)/g, (_, c: string) => (c === 'n' || c === 't' || c === 'r' ? ' ' : c));
      const isPathKey =
        k === 'file_path' || k === 'Path' || k === 'TargetFile' || k === 'path' || k === 'DirectoryPath';
      if (!isPathKey) return oneLine(unescaped);
      const sm = /"(?:StartLine|start_line)"\s*:\s*(\d+)/.exec(raw);
      const em = /"(?:EndLine|end_line)"\s*:\s*(\d+)/.exec(raw);
      const start = sm ? posInt(Number(sm[1])) : null;
      const end = em ? posInt(Number(em[1])) : null;
      return oneLine(unescaped) + formatLineRange(start, end);
    }
  }
  return null;
}

function normSlash(p: string): string {
  return p.replace(/\\/g, '/').replace(/\/+$/, '');
}

function looksLikePath(s: string): boolean {
  return /^(?:[A-Za-z]:[\\/]|\/|~\/)/.test(s);
}

function shortenPath(rawPath: string, cwd?: string): string {
  if (!looksLikePath(rawPath)) return rawPath;
  const p = normSlash(rawPath);
  const isWin = /^[A-Za-z]:\//.test(p);

  if (cwd) {
    const base = normSlash(cwd);
    if (base) {
      const pCmp = isWin ? p.toLowerCase() : p;
      const bCmp = isWin ? base.toLowerCase() : base;
      if (pCmp === bCmp) return '.';
      if (pCmp.startsWith(bCmp + '/')) {
        return p.slice(base.length + 1);
      }
    }
  }

  if (p.length > 42) {
    const parts = p.split('/').filter(Boolean);
    if (parts.length >= 4) {
      return `…/${parts.slice(-3).join('/')}`;
    }
  }
  return p;
}

/** Format a subagent live activity detail into concise, human-readable text (stripping legacy JSON and shortening paths relative to cwd). */
export function formatActivityDetail(raw: string | undefined, cwd?: string): string {
  if (!raw) return '';
  let text = oneLine(raw);
  if (!text) return '';

  if (text.startsWith('{')) {
    const extracted = extractFromJsonLike(text);
    if (extracted !== null) text = extracted;
  }
  if (!text) return '';

  const rangeMatch = LINE_RANGE_RE.exec(text);
  let main = text;
  let rangeSuffix = '';
  if (rangeMatch && looksLikePath(rangeMatch[1])) {
    main = rangeMatch[1];
    rangeSuffix = rangeMatch[3] ? ` :${rangeMatch[2]}–${rangeMatch[3]}` : ` :${rangeMatch[2]}`;
  }

  return shortenPath(main, cwd) + rangeSuffix;
}
