import { getT } from './i18n';
import type { SessionMode, ToolKind } from './types';

const tx = getT('util');

export function getPermModesList(): [string, string, string][] {
  return [
    ['default', tx('permDefaultLabel'), tx('permDefaultDesc')],
    ['acceptEdits', tx('permAcceptEditsLabel'), tx('permAcceptEditsDesc')],
    ['auto', tx('permAutoLabel'), tx('permAutoDesc')],
    ['plan', tx('permPlanLabel'), tx('permPlanDesc')],
    ['bypass', tx('permBypassLabel'), tx('permBypassDesc')],
  ];
}

/** Permission modes each tool actually supports; keep in sync with yi-agentd's `permission_modes` */
export function permModes(tool: ToolKind, mode: SessionMode) {
  const ids: Record<ToolKind, string[]> = {
    claude: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
    codex: mode === 'structured' ? ['default', 'acceptEdits', 'auto', 'plan', 'bypass'] : ['default', 'auto', 'plan', 'bypass'],
    cursor: mode === 'structured' ? ['default', 'acceptEdits', 'plan', 'bypass'] : ['default', 'plan', 'bypass'],
    kiro: mode === 'structured' ? ['default', 'acceptEdits', 'plan', 'bypass'] : ['default', 'bypass'],
    qoder: ['default', 'acceptEdits', 'bypass'],
    codebuddy: ['default', 'acceptEdits', 'plan', 'bypass'],
    antigravity: ['default', 'acceptEdits', 'auto', 'plan', 'bypass'],
    opencode: mode === 'structured' ? ['default', 'acceptEdits', 'plan', 'bypass'] : ['default', 'bypass'],
    pi: mode === 'structured' ? ['default', 'acceptEdits', 'plan', 'bypass'] : ['default', 'plan'],
    acp: mode === 'structured' ? ['default', 'acceptEdits', 'plan', 'bypass'] : [],
    shell: [],
    files: [],
    browser: [],
  };
  return getPermModesList().filter((m) => ids[tool].includes(m[0]));
}

/** When the tool switches itself to a mode we don't know (e.g. Claude's dontAsk), show its raw name */
export function permLabel(mode?: string | null) {
  return getPermModesList().find((m) => m[0] === (mode || 'default'))?.[1] ?? mode!;
}

/** Inherit a parent session's permission mode when the target tool supports it, otherwise fall back to `default` */
export function inheritPermMode(tool: ToolKind, parentMode?: string | null, mode: SessionMode = 'structured'): string {
  const want = parentMode?.trim() || 'default';
  return permModes(tool, mode).some((m) => m[0] === want) ? want : 'default';
}
