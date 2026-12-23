export const SCHEDULE_ORIGIN = 'schedule';

export interface ParsedScheduleMessage {
  id: string;
  name: string;
  trigger: string;
  expr?: string;
  run?: number;
  scheduledAt?: string;
  body: string;
}

function unescapeXmlAttr(s: string): string {
  let out = '';
  let i = 0;
  while (i < s.length) {
    if (s[i] === '&') {
      if (s.startsWith('&quot;', i)) {
        out += '"';
        i += 6;
        continue;
      }
      if (s.startsWith('&lt;', i)) {
        out += '<';
        i += 4;
        continue;
      }
      if (s.startsWith('&gt;', i)) {
        out += '>';
        i += 4;
        continue;
      }
      if (s.startsWith('&amp;', i)) {
        out += '&';
        i += 5;
        continue;
      }
    }
    out += s[i];
    i += 1;
  }
  return out;
}

/**
 * Parse a `<yi-schedule ...>body</yi-schedule>` envelope emitted by `yi-agentd`'s `SessionScheduler`.
 * Always returns plain decoded text (never rendered as raw HTML).
 */
export function parseScheduleMessage(text: string): ParsedScheduleMessage | null {
  const trimmed = text.trim();
  if (!trimmed.startsWith('<yi-schedule') || !trimmed.endsWith('</yi-schedule>')) {
    return null;
  }
  const restAfterTag = trimmed.slice('<yi-schedule'.length);
  if (!restAfterTag || !/\s/.test(restAfterTag[0])) {
    return null;
  }
  const withoutClose = trimmed.slice(0, -'</yi-schedule>'.length);
  const scan = withoutClose.slice('<yi-schedule'.length);

  let inQuote = false;
  let gt = -1;
  for (let i = 0; i < scan.length; i++) {
    const ch = scan[i];
    if (ch === '"') inQuote = !inQuote;
    else if (ch === '>' && !inQuote) {
      gt = i;
      break;
    }
  }
  if (gt < 0) return null;

  const attrStr = scan.slice(0, gt);
  const body = scan.slice(gt + 1).trim();

  let id = '';
  let name = '';
  let trigger = '';
  let expr: string | undefined;
  let run: number | undefined;
  let scheduledAt: string | undefined;

  let cur = attrStr.trimStart();
  while (cur.length > 0) {
    const eq = cur.indexOf('=');
    if (eq < 0) return null;
    const key = cur.slice(0, eq).trim();
    const afterEq = cur.slice(eq + 1).trimStart();
    if (!afterEq.startsWith('"')) return null;
    const endQ = afterEq.indexOf('"', 1);
    if (endQ < 0) return null;
    const val = unescapeXmlAttr(afterEq.slice(1, endQ));
    if (key === 'id') id = val;
    else if (key === 'name') name = val;
    else if (key === 'trigger') trigger = val;
    else if (key === 'expr' && val) expr = val;
    else if (key === 'run') {
      const n = Number.parseInt(val, 10);
      if (Number.isFinite(n)) run = n;
    } else if (key === 'scheduledAt' && val) scheduledAt = val;
    cur = afterEq.slice(endQ + 1).trimStart();
  }

  if (!id) return null;
  return { id, name, trigger, expr, run, scheduledAt, body };
}

/** Compact single-line representation of a scheduled trigger message for outlines and queue items. */
export function formatScheduleSingleLine(text: string): string {
  const parsed = parseScheduleMessage(text);
  if (!parsed) return text.replace(/\s+/g, ' ').trim();
  const name = parsed.name.trim();
  const body = parsed.body.replace(/\s+/g, ' ').trim();
  if (name && body && name !== body) return `${name} — ${body}`;
  return name || body || parsed.id;
}

export type CronSummary =
  | { kind: 'everyMinute' }
  | { kind: 'everyNMinutes'; n: number }
  | { kind: 'hourly'; minute: string; onTheHour: boolean }
  | { kind: 'everyNHours'; n: number; minute: string; onTheHour: boolean }
  | { kind: 'daily'; time: string }
  | { kind: 'weekdays'; time: string }
  | { kind: 'weekends'; time: string }
  | { kind: 'weekly'; weekday: number; time: string }
  | { kind: 'monthly'; day: number; time: string };

function parseBoundedInt(raw: string, min: number, max: number): number | null {
  if (!/^\d{1,2}$/.test(raw)) return null;
  const n = Number.parseInt(raw, 10);
  return n >= min && n <= max ? n : null;
}

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

/**
 * Parse common 5-field Cron expressions into a structured cadence descriptor for localized display.
 * Returns `null` for complex/non-standard expressions (callers fall back to showing the raw Cron).
 */
export function parseCronSummary(expr?: string | null): CronSummary | null {
  if (!expr) return null;
  const parts = expr.trim().split(/\s+/);
  if (parts.length !== 5) return null;
  const [min, hour, dom, mon, dow] = parts;
  if (mon !== '*') return null;

  if (min === '*' && hour === '*' && dom === '*' && dow === '*') {
    return { kind: 'everyMinute' };
  }
  if (min.startsWith('*/') && hour === '*' && dom === '*' && dow === '*') {
    const n = parseBoundedInt(min.slice(2), 2, 59);
    return n != null ? { kind: 'everyNMinutes', n } : null;
  }

  const m = parseBoundedInt(min, 0, 59);
  if (m == null) return null;

  if (hour === '*' && dom === '*' && dow === '*') {
    return { kind: 'hourly', minute: pad2(m), onTheHour: m === 0 };
  }
  if (hour.startsWith('*/') && dom === '*' && dow === '*') {
    const n = parseBoundedInt(hour.slice(2), 2, 23);
    return n != null ? { kind: 'everyNHours', n, minute: pad2(m), onTheHour: m === 0 } : null;
  }

  const h = parseBoundedInt(hour, 0, 23);
  if (h == null) return null;
  const time = `${pad2(h)}:${pad2(m)}`;

  if (dom === '*' && dow === '*') {
    return { kind: 'daily', time };
  }
  if (dom === '*') {
    if (dow === '1-5') return { kind: 'weekdays', time };
    if (dow === '0,6' || dow === '6,0') return { kind: 'weekends', time };
    const w = parseBoundedInt(dow, 0, 7);
    if (w != null) return { kind: 'weekly', weekday: w % 7, time };
    return null;
  }
  if (dow === '*') {
    const d = parseBoundedInt(dom, 1, 31);
    return d != null ? { kind: 'monthly', day: d, time } : null;
  }
  return null;
}
