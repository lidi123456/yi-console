/** Matches if query characters appear in order; higher scores rank first; returns -1 on no match. */
export function fuzzyScore(text: string, q: string): number {
  const t = text.toLowerCase();
  const query = q.toLowerCase().trim();
  if (!query) return 0;
  const i = t.indexOf(query);
  if (i >= 0) return 1000 - i - t.length / 100;
  let pos = 0;
  for (const c of query) {
    if (c === ' ') continue;
    pos = t.indexOf(c, pos);
    if (pos < 0) return -1;
    pos++;
  }
  return 100 - t.length / 100;
}
