// Built-in and vault-discovered Note Templates with {{date}} / {{time}} / {{title}} variable expansion.

import type { NoteMeta } from '../../notes';
import type { IconName } from '../Icon.tsx';

export interface NoteTemplateDef {
  id: string;
  kind: 'builtin' | 'vault';
  labelKey?: string;
  descKey?: string;
  icon: IconName;
  /** Literal title for vault-discovered template notes */
  customLabel?: string;
  /** Relative vault path when `kind === 'vault'` */
  vaultPath?: string;
  defaultTitle: string;
  body: string;
  properties?: Record<string, unknown>;
}

export const BUILTIN_TEMPLATES: readonly NoteTemplateDef[] = [
  {
    id: 'blank',
    kind: 'builtin',
    labelKey: 'tplBlank',
    descKey: 'tplBlankDesc',
    icon: 'note',
    defaultTitle: 'Untitled',
    body: '',
  },
  {
    id: 'prd',
    kind: 'builtin',
    labelKey: 'tplPrd',
    descKey: 'tplPrdDesc',
    icon: 'check-sq',
    defaultTitle: 'PRD - {{date}}',
    properties: { status: 'todo', tags: ['prd'] },
    body: [
      '## Background & Goal',
      '',
      '> [!NOTE] Problem Statement',
      '> Describe the user pain point and target outcome.',
      '',
      '## Proposed Solution',
      '',
      '- ',
      '',
      '## Acceptance Checklist',
      '',
      '- [ ] ',
      '- [ ] ',
      '',
    ].join('\n'),
  },
  {
    id: 'daily',
    kind: 'builtin',
    labelKey: 'tplDaily',
    descKey: 'tplDailyDesc',
    icon: 'calendar',
    defaultTitle: '{{date}}',
    properties: { tags: ['daily'] },
    body: [
      '## Focus Today',
      '',
      '- [ ] ',
      '',
      '## Notes & Log',
      '',
      '- {{time}} ',
      '',
    ].join('\n'),
  },
  {
    id: 'meeting',
    kind: 'builtin',
    labelKey: 'tplMeeting',
    descKey: 'tplMeetingDesc',
    icon: 'comment',
    defaultTitle: 'Meeting - {{date}}',
    properties: { tags: ['meeting'] },
    body: [
      '## Attendees & Context',
      '',
      '- Date: {{date}} {{time}}',
      '- Attendees: ',
      '',
      '## Key Decisions',
      '',
      '- ',
      '',
      '## Action Items',
      '',
      '- [ ] ',
      '',
    ].join('\n'),
  },
  {
    id: 'adr',
    kind: 'builtin',
    labelKey: 'tplAdr',
    descKey: 'tplAdrDesc',
    icon: 'layers',
    defaultTitle: 'ADR - {{date}}',
    properties: { status: 'in_progress', tags: ['adr', 'architecture'] },
    body: [
      '## Context',
      '',
      '',
      '## Decision',
      '',
      '> [!TIP] Chosen Direction',
      '> Summarize the chosen approach and key trade-offs.',
      '',
      '## Consequences',
      '',
      '- Pros:',
      '- Risks / Mitigations:',
      '',
    ].join('\n'),
  },
];

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

/** Expand `{{date}}`, `{{time}}`, and `{{title}}` template tokens using local wall clock time. */
export function expandTemplateVars(text: string, title: string, now = new Date()): string {
  const dateStr = `${now.getFullYear()}-${pad2(now.getMonth() + 1)}-${pad2(now.getDate())}`;
  const timeStr = `${pad2(now.getHours())}:${pad2(now.getMinutes())}`;
  return text
    .replace(/\{\{\s*date\s*\}\}/gi, dateStr)
    .replace(/\{\{\s*time\s*\}\}/gi, timeStr)
    .replace(/\{\{\s*title\s*\}\}/gi, title);
}

/** Discover custom user templates stored inside `_templates/` or `Templates/` folders in the vault. */
export function discoverVaultTemplates(notes: readonly NoteMeta[]): NoteTemplateDef[] {
  const out: NoteTemplateDef[] = [];
  for (const n of notes) {
    if (n.inTrash) continue;
    const folderLow = (n.folder || '').toLowerCase();
    const isTplDir =
      folderLow === '_templates' ||
      folderLow.startsWith('_templates/') ||
      folderLow === 'templates' ||
      folderLow.startsWith('templates/');
    if (!isTplDir) continue;
    out.push({
      id: `vault:${n.path}`,
      kind: 'vault',
      icon: 'template',
      customLabel: n.title,
      vaultPath: n.path,
      defaultTitle: `${n.title} - {{date}}`,
      body: '',
    });
  }
  return out.sort((a, b) => (a.customLabel ?? '').localeCompare(b.customLabel ?? ''));
}
