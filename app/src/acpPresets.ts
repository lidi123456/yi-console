import type { AcpAgentConfig } from './types';

export interface AcpPreset {
  id: string;
  name: string;
  command: string;
  args: string[];
  color: string;
  loginHint: string;
  descKey: string;
}

/** Curated offline presets for popular ACP-native coding CLIs (zero network / zero CSP impact). */
export const ACP_PRESETS: readonly AcpPreset[] = [
  {
    id: 'copilot',
    name: 'GitHub Copilot',
    command: 'copilot',
    args: ['--acp', '--stdio'],
    color: '#2563eb',
    loginHint: 'copilot login',
    descKey: 'presetCopilotDesc',
  },
  {
    id: 'kimi',
    name: 'Kimi Code',
    command: 'kimi',
    args: ['acp'],
    color: '#0ea5e9',
    loginHint: 'kimi login',
    descKey: 'presetKimiDesc',
  },
  {
    id: 'trae',
    name: 'TRAE CLI',
    command: 'traecli',
    args: ['acp', 'serve'],
    color: '#10b981',
    loginHint: 'traecli login',
    descKey: 'presetTraeDesc',
  },
  {
    id: 'qwen',
    name: 'Qwen Code',
    command: 'qwen',
    args: ['--acp'],
    color: '#7c3aed',
    loginHint: 'qwen',
    descKey: 'presetQwenDesc',
  },
  {
    id: 'cline',
    name: 'Cline',
    command: 'cline',
    args: ['--acp'],
    color: '#f59e0b',
    loginHint: 'cline auth',
    descKey: 'presetClineDesc',
  },
  {
    id: 'goose',
    name: 'Goose',
    command: 'goose',
    args: ['acp'],
    color: '#ec4899',
    loginHint: 'goose configure',
    descKey: 'presetGooseDesc',
  },
];

export const ACP_COLOR_SWATCHES: readonly string[] = [
  '#4f46e5',
  '#2563eb',
  '#0ea5e9',
  '#0d9488',
  '#10b981',
  '#f59e0b',
  '#e11d48',
  '#7c3aed',
  '#ec4899',
  '#64748b',
];

export function blankAcpAgent(): AcpAgentConfig {
  return {
    id: '',
    name: '',
    enabled: true,
    command: '',
    args: [],
    env: {},
    color: '#4f46e5',
    loginHint: '',
    passMcpServers: true,
    authMethod: '',
    bypassArgs: [],
    bypassEnv: {},
  };
}

export function acpAgentFromPreset(preset: AcpPreset, existingIds: Set<string>): AcpAgentConfig {
  let id = preset.id;
  if (existingIds.has(id)) {
    let n = 2;
    while (existingIds.has(`${preset.id}-${n}`)) n += 1;
    id = `${preset.id}-${n}`;
  }
  return {
    id,
    name: preset.name,
    enabled: true,
    command: preset.command,
    args: [...preset.args],
    env: {},
    color: preset.color,
    loginHint: preset.loginHint,
    passMcpServers: true,
    authMethod: '',
    bypassArgs: [],
    bypassEnv: {},
  };
}

export function slugifyAcpId(name: string): string {
  return name
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 64);
}

/**
 * Parse a shell-style argument string while preserving Windows paths (e.g. `D:\tools\cli.js` and
 * `"C:\Program Files\Agent\cli.js"`).
 * - Outside quotes, `\` only escapes whitespace, `"`, and `'` (other backslashes stay literal).
 * - Inside double quotes, `\` only unescapes `\"` and `\\` (other backslashes stay literal).
 * - Inside single quotes, everything is literal until the closing `'`.
 */
export function parseArgsInput(raw: string): string[] {
  const out: string[] = [];
  let cur = '';
  let quote: '"' | "'" | null = null;
  let hasToken = false;
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i];
    if (quote) {
      if (ch === quote) {
        quote = null;
      } else if (quote === '"' && ch === '\\' && i + 1 < raw.length && (raw[i + 1] === '"' || raw[i + 1] === '\\')) {
        cur += raw[++i];
      } else {
        cur += ch;
      }
      continue;
    }
    if (/\s/.test(ch)) {
      if (hasToken) {
        out.push(cur);
        cur = '';
        hasToken = false;
      }
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      hasToken = true;
      continue;
    }
    if (ch === '\\' && i + 1 < raw.length && /[\s"']/.test(raw[i + 1])) {
      cur += raw[++i];
      hasToken = true;
      continue;
    }
    cur += ch;
    hasToken = true;
  }
  if (hasToken) out.push(cur);
  return out;
}

/**
 * Format arguments for the single-line input so `parseArgsInput(formatArgsInput(args))` round-trips
 * losslessly for any argument (including Windows paths and trailing backslashes) without doubling
 * ordinary path separators.
 */
export function formatArgsInput(args: readonly string[]): string {
  return args
    .map((a) => {
      if (!a) return '""';
      if (/[\s"']/.test(a) || a.endsWith('\\')) {
        const escaped = a.replace(/\\(?=[\\"]|$)/g, '\\\\').replace(/"/g, '\\"');
        return `"${escaped}"`;
      }
      return a;
    })
    .join(' ');
}
