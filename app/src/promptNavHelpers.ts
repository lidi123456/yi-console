/** Pure helper functions for PromptStickyBar ordering, timestamps, and detail disclosure. */

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

/** Return a new array of prompt entries sorted newest-first by monotonic sequence number. */
export function orderPromptsNewestFirst<T extends { seq: number }>(prompts: readonly T[]): T[] {
  return [...prompts].sort((a, b) => b.seq - a.seq);
}

/** Format a compact local prompt timestamp: HH:mm today, MM-DD this year, YYYY-MM-DD otherwise. */
export function formatPromptTime(ms: number, nowMs = Date.now()): string {
  if (!ms) return '';
  const t = new Date(ms);
  const now = new Date(nowMs);
  if (Number.isNaN(t.getTime())) return '';
  const sameYear = t.getFullYear() === now.getFullYear();
  if (sameYear && t.getMonth() === now.getMonth() && t.getDate() === now.getDate()) {
    return `${pad2(t.getHours())}:${pad2(t.getMinutes())}`;
  }
  if (sameYear) {
    return `${pad2(t.getMonth() + 1)}-${pad2(t.getDate())}`;
  }
  return `${t.getFullYear()}-${pad2(t.getMonth() + 1)}-${pad2(t.getDate())}`;
}

/** Format full YYYY-MM-DD HH:mm timestamp for hover tooltips. */
export function formatPromptFullTime(ms: number): string {
  if (!ms) return '';
  const t = new Date(ms);
  if (Number.isNaN(t.getTime())) return '';
  return `${t.getFullYear()}-${pad2(t.getMonth() + 1)}-${pad2(t.getDate())} ${pad2(t.getHours())}:${pad2(t.getMinutes())}`;
}

/** Decide whether the expanded sticky card needs the full-prompt detail block above the history list. */
export function shouldShowPromptFullDetail(
  entry: { displayText: string; refs: readonly unknown[]; images: number },
  isTruncated: boolean,
  totalPrompts: number,
): boolean {
  return totalPrompts <= 1 || isTruncated || entry.displayText.includes('\n') || entry.refs.length > 0 || entry.images > 0;
}
