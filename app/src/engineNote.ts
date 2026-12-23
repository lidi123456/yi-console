export const ENGINE_ORIGIN = 'bot-engine';
export const OWNER_SYNC_ORIGIN = 'bot-owner';

export interface EngineBlock {
  tag: string;
  attrs: Record<string, string>;
  body: string;
}

export const SYNC_BLOCK_TAGS: ReadonlySet<string> = new Set([
  'notes',
  'soul-updated',
  'memories',
  'connectors',
  'connectors-updated',
  'sops',
  'sops-updated',
]);

const BLOCK = /<([a-z][a-z-]*)((?:\s+[a-z_-]+="[^"]*")*)\s*>([\s\S]*?)<\/\1>/g;
const ATTR = /([a-z_-]+)="([^"]*)"/g;
const LEADING_SYNC_BLOCK = /^<(notes|soul-updated|memories|connectors|connectors-updated|sops|sops-updated)((?:\s+[a-z_-]+="[^"]*")*)\s*>([\s\S]*?)<\/\1>(?:\s+|$)/;

/** The tagged blocks of an engine message; text outside them (instructions for the AI) is left out */
export function parseEngine(text: string): EngineBlock[] {
  const out: EngineBlock[] = [];
  for (const m of text.matchAll(BLOCK)) {
    const attrs: Record<string, string> = {};
    for (const a of m[2].matchAll(ATTR)) attrs[a[1]] = a[2];
    out.push({ tag: m[1], attrs, body: m[3].trim() });
  }
  return out;
}

/** Split leading engine sync blocks (`<notes>`, `<soul-updated>`, `<memories>`, `<connectors>`, `<connectors-updated>`, `<sops>`, `<sops-updated>`) from an owner message */
export function splitLeadingEngineBlocks(text: string): { prefix: string; body: string } | null {
  let rest = text;
  const blocks: string[] = [];
  while (true) {
    const m = LEADING_SYNC_BLOCK.exec(rest);
    if (!m) break;
    blocks.push(m[0].trimEnd());
    rest = rest.slice(m[0].length);
  }
  if (blocks.length === 0) return null;
  return { prefix: blocks.join('\n\n'), body: rest };
}
