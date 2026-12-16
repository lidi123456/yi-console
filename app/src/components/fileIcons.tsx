import { getT } from '../i18n';

const tx = getT('filePanel');

const extOf = (name: string) => (name.includes('.') ? name.slice(name.lastIndexOf('.') + 1).toLowerCase() : '');

/** "+12 −3": shown only in the Changes view */
export function LineStat({ a, d }: { a?: number | null; d?: number | null }) {
  if (a == null && d == null) return null;
  return (
    <span className="wp-stat">
      {!!a && <span className="add">+{a}</span>}
      {!!d && <span className="del">−{d}</span>}
    </span>
  );
}

/** porcelain status code -> letter and color to display */
export function gitMark(status: string): [string, string] {
  if (status === 'new' || status === '??') return ['U', 'g-new'];
  if (status.includes('U')) return ['!', 'g-del'];
  if (status.includes('D')) return ['D', 'g-del'];
  if (status.includes('A')) return ['A', 'g-new'];
  if (status.includes('R')) return ['R', 'g-ren'];
  return ['M', 'g-mod'];
}

export function gitText(code: string): string {
  if (code === 'U') return tx('untracked');
  if (code === 'A') return tx('added');
  if (code === 'D') return tx('deleted');
  if (code === 'R') return tx('renamed');
  if (code === 'M') return tx('modified');
  if (code === '!') return tx('conflict');
  return code;
}

// ---------- File icons: shape and color by extension ----------

type Glyph = 'doc' | 'code' | 'term' | 'json' | 'image' | 'video' | 'audio' | 'md' | 'gear' | 'table' | 'pdf';
const GLYPH: Record<Glyph, string> = {
  doc: 'M4 1.5h5.5L13 5v9.5H4zM9.5 1.5V5H13',
  code: 'M6 4.5L2.5 8 6 11.5M10 4.5L13.5 8 10 11.5',
  term: 'M2 3h12v10H2zM4.5 6.5L6.5 8l-2 1.5M8 10h3',
  json: 'M6 2.5C4.5 2.5 4.5 3.5 4.5 5S4 8 3 8c1 0 1.5 1.5 1.5 3s0 2.5 1.5 2.5M10 2.5c1.5 0 1.5 1 1.5 2.5S12 8 13 8c-1 0-1.5 1.5-1.5 3s0 2.5-1.5 2.5',
  image: 'M2 3h12v10H2zM2 11l3.5-3.5 3 3 2-2L14 12M10.5 6h.01',
  video: 'M2 3.5h12v9H2zM6.5 6l4 2-4 2z',
  audio: 'M6 12V4.5l7-1.5v7.5M4.5 12a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3zM11.5 10.5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3z',
  md: 'M1.5 4h13v8h-13zM3.5 10V6l2 2 2-2v4M11 6v4M9.5 8.5L11 10l1.5-1.5',
  table: 'M2 3h12v10H2zM2 6.5h12M2 10h12M6 3v10',
  pdf: 'M4 1.5h5.5L13 5v9.5H4zM9.5 1.5V5H13M6 11.5c1.5-1 2.5-3 2.5-5 0 2 1 4 2.5 4.5',
  gear: 'M8 10a2 2 0 1 0 0-4 2 2 0 0 0 0 4zM8 1.5v2M8 12.5v2M1.5 8h2M12.5 8h2M3.4 3.4l1.4 1.4M11.2 11.2l1.4 1.4M3.4 12.6l1.4-1.4M11.2 4.8l1.4-1.4',
};
const KINDS: [RegExp, Glyph, string][] = [
  [/^(ts|tsx|mts|cts)$/, 'code', '#3178c6'],
  [/^(js|jsx|mjs|cjs)$/, 'code', '#c9a400'],
  [/^rs$/, 'code', '#ce7a3d'],
  [/^(py|pyi)$/, 'code', '#3572a5'],
  [/^go$/, 'code', '#00add8'],
  [/^(java|kt|kts|scala|groovy)$/, 'code', '#b07219'],
  [/^(c|h|cc|cpp|hpp|cxx|m|mm)$/, 'code', '#6866b8'],
  [/^(cs|fs|vb)$/, 'code', '#178600'],
  [/^(html|htm|xml|xaml|vue|svelte)$/, 'code', '#e34c26'],
  [/^(css|scss|sass|less)$/, 'code', '#7a55c7'],
  [/^(rb|php|swift|dart|lua|r|pl|sql)$/, 'code', '#cc5a3d'],
  [/^(sh|bash|zsh|fish|ps1|psm1|bat|cmd)$/, 'term', '#2e9d5b'],
  [/^(json|jsonc|json5)$/, 'json', '#c9a400'],
  [/^(md|markdown|mdx)$/, 'md', '#519aba'],
  [/^(yml|yaml|toml|ini|cfg|conf|env|properties|lock)$/, 'gear', '#8b929d'],
  [/^(csv|tsv|xlsx|xls)$/, 'table', '#1f9d55'],
  [/^pdf$/, 'pdf', '#d1453b'],
  [/^(png|jpg|jpeg|gif|webp|bmp|ico|svg|avif)$/, 'image', '#a074c4'],
  [/^(mp4|webm|mov|m4v|ogv|mkv|avi)$/, 'video', '#2563eb'],
  [/^(mp3|wav|ogg|oga|m4a|flac|aac|opus|weba)$/, 'audio', '#0d9488'],
];

function fileKind(name: string): [Glyph, string] {
  const lower = name.toLowerCase();
  if (lower === 'dockerfile' || lower === 'makefile') return ['gear', '#2496ed'];
  if (lower.startsWith('.env') || lower.startsWith('.git')) return ['gear', '#8b929d'];
  const ext = extOf(name);
  for (const [re, g, c] of KINDS) if (re.test(ext)) return [g, c];
  return ['doc', 'var(--text-3)'];
}

export function FileIcon({ name, size = 14 }: { name: string; size?: number }) {
  const [d, color] = fileGlyph(name);
  return (
    <svg
      className="wp-ficon"
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke={color}
      strokeWidth="1.4"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d={d} />
    </svg>
  );
}

/** Icon shape (16×16 path) and color for a file name; also used for file links in chat (chatFiles.ts) */
export function fileGlyph(name: string): [string, string] {
  const [g, color] = fileKind(name);
  return [GLYPH[g], color];
}
