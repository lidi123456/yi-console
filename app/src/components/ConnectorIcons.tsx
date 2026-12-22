// Solid-brand squircle app icons and category taxonomy for the Connector Directory (A2 style).
// Adding a new external connector requires zero UI edits: declare `"category"` and `"icon"` in `manifest.json`.

import type { DiscoveredManifest, ExternalConnectorEntry } from '../bots';

export const CANONICAL_CATEGORIES = ['messaging', 'productivity', 'automation', 'developer'] as const;

export type KnownCategory = (typeof CANONICAL_CATEGORIES)[number];

/** Canonical sort weight for known categories; third-party custom categories follow alphabetically. */
export function categorySortKey(cat: string): [number, string] {
  const idx = CANONICAL_CATEGORIES.indexOf(cat as KnownCategory);
  return [idx >= 0 ? idx : 100, cat];
}

export function normalizeCategory(raw?: string | null): string {
  const s = (raw ?? '').trim().toLowerCase();
  if (!s) return 'developer';
  if (['im', 'chat', 'channel', 'channels', 'notify', 'notification', 'messaging'].includes(s)) return 'messaging';
  if (['docs', 'knowledge', 'calendar', 'mail', 'email', 'office', 'collaboration', 'productivity'].includes(s)) {
    return 'productivity';
  }
  if (['trigger', 'triggers', 'schedule', 'cron', 'workflow', 'automation'].includes(s)) return 'automation';
  if (['dev', 'devtools', 'code', 'ops', 'debug', 'custom', 'developer'].includes(s)) return 'developer';
  return s;
}

const KNOWN_ICONS = new Set([
  'feishu',
  'app-channel',
  'schedule',
  'system-events',
  'echo',
  'wecom',
  'wechat',
  'slack',
  'discord',
  'telegram',
  'dingtalk',
  'email',
  'notion',
  'calendar',
  'linear',
  'jira',
  'github',
  'gitlab',
  'webhook',
  'database',
  'browser',
  'custom',
]);

export function normalizeIconKey(raw?: string | null): string {
  const s = (raw ?? '').trim().toLowerCase();
  if (!s) return 'custom';
  if (KNOWN_ICONS.has(s)) return s;
  if (s.includes('feishu') || s.includes('lark')) return 'feishu';
  if (s.includes('wecom')) return 'wecom';
  if (s.includes('wechat') || s.includes('weixin') || s.includes('ilink') || s.includes('wx')) return 'wechat';
  if (s.includes('slack')) return 'slack';
  if (s.includes('discord')) return 'discord';
  if (s.includes('telegram') || s.includes('tg')) return 'telegram';
  if (s.includes('dingtalk') || s.includes('ding')) return 'dingtalk';
  if (s.includes('mail') || s.includes('imap') || s.includes('smtp')) return 'email';
  if (s.includes('notion') || s.includes('doc') || s.includes('wiki')) return 'notion';
  if (s.includes('cal')) return 'calendar';
  if (s.includes('jira')) return 'jira';
  if (s.includes('linear')) return 'linear';
  if (s.includes('gitlab')) return 'gitlab';
  if (s.includes('github') || s.includes('git')) return 'github';
  if (s.includes('hook')) return 'webhook';
  if (s.includes('cron') || s.includes('sched') || s.includes('timer')) return 'schedule';
  if (s.includes('system') || s.includes('session') || s.includes('event')) return 'system-events';
  if (s.includes('app') || s.includes('bell') || s.includes('notify')) return 'app-channel';
  if (s.includes('echo') || s.includes('term') || s.includes('cli')) return 'echo';
  if (s.includes('db') || s.includes('sql') || s.includes('data')) return 'database';
  if (s.includes('browser') || s.includes('web')) return 'browser';
  return 'custom';
}

function normPath(p?: string | null): string {
  return (p ?? '').trim().replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
}

/** Find matching discovered manifest for a configured external connector (by manifestDir, clientInfo.name, or id). */
export function matchManifestForEntry(
  entry: ExternalConnectorEntry,
  manifests: DiscoveredManifest[],
): DiscoveredManifest | undefined {
  const mdir = normPath(entry.connector.manifestDir);
  if (mdir) {
    const byDir = manifests.find((m) => normPath(m.dir) === mdir);
    if (byDir) return byDir;
  }
  const clientName = (entry.live?.clientInfo?.name ?? '').trim().toLowerCase();
  if (clientName) {
    const byClient = manifests.find((m) => m.id.toLowerCase() === clientName);
    if (byClient) return byClient;
  }
  const cid = entry.connector.id.toLowerCase();
  const byId = manifests.find((m) => cid === m.id.toLowerCase() || cid === `ext_${m.id.toLowerCase()}`);
  return byId;
}

/** Resolve directory category, group, and brand icon (including bundled manifest iconData) for an external connector. */
export function resolveExternalMeta(
  entry: ExternalConnectorEntry,
  manifests: DiscoveredManifest[],
): { category: string; icon: string; iconData?: string; groupId: string; manifest?: DiscoveredManifest } {
  const manifest = matchManifestForEntry(entry, manifests);
  const cfg = entry.connector.config ?? {};
  const cfgCat = typeof cfg._category === 'string' ? cfg._category : undefined;
  const cfgIcon = typeof cfg._icon === 'string' ? cfg._icon : undefined;

  const hint = [
    manifest?.icon,
    manifest?.id,
    entry.live?.clientInfo?.name,
    entry.connector.id,
    entry.connector.name,
  ]
    .filter(Boolean)
    .join(' ');

  const icon = normalizeIconKey(cfgIcon || manifest?.icon || hint);
  const groupId = (manifest?.group || manifest?.id || icon || entry.connector.id).trim().toLowerCase();

  let category = cfgCat || manifest?.category || '';
  if (!category) {
    if (['feishu', 'app-channel', 'wecom', 'wechat', 'slack', 'discord', 'telegram', 'dingtalk'].includes(icon)) {
      category = 'messaging';
    } else if (['notion', 'calendar', 'email', 'linear', 'jira'].includes(icon)) {
      category = 'productivity';
    } else if (['schedule', 'system-events', 'webhook'].includes(icon)) {
      category = 'automation';
    } else {
      category = 'developer';
    }
  }

  return { category: normalizeCategory(category), icon, iconData: manifest?.iconData, groupId, manifest };
}

export interface ManifestAppGroup {
  groupId: string;
  category: string;
  icon: string;
  iconData?: string;
  primary: DiscoveredManifest;
  variants: DiscoveredManifest[];
  developerOnly: boolean;
}

/** Merge related extension manifests declaring the same `group` into single user-facing app groups. */
export function groupManifests(manifests: DiscoveredManifest[], includeDev = false): ManifestAppGroup[] {
  const buckets = new Map<string, DiscoveredManifest[]>();
  for (const m of manifests) {
    if (m.developerOnly && !includeDev) continue;
    const gid = (m.group || m.id).trim().toLowerCase();
    const arr = buckets.get(gid) ?? [];
    arr.push(m);
    buckets.set(gid, arr);
  }
  const groups: ManifestAppGroup[] = [];
  for (const [groupId, list] of buckets.entries()) {
    list.sort((a, b) => {
      const aRec = a.setup?.recommended ? 1 : 0;
      const bRec = b.setup?.recommended ? 1 : 0;
      if (aRec !== bRec) return bRec - aRec;
      const aExp = a.setup?.experimental ? 1 : 0;
      const bExp = b.setup?.experimental ? 1 : 0;
      if (aExp !== bExp) return aExp - bExp;
      return a.id.localeCompare(b.id);
    });
    const primary = list[0];
    groups.push({
      groupId,
      category: normalizeCategory(primary.category || 'developer'),
      icon: normalizeIconKey(primary.icon || primary.id),
      iconData: primary.iconData,
      primary,
      variants: list,
      developerOnly: list.every((m) => !!m.developerOnly),
    });
  }
  groups.sort((a, b) => {
    const [wa, ka] = categorySortKey(a.category);
    const [wb, kb] = categorySortKey(b.category);
    if (wa !== wb) return wa - wb;
    if (ka !== kb) return ka.localeCompare(kb);
    return a.groupId.localeCompare(b.groupId);
  });
  return groups;
}

function glyphSvg(icon: string, px: number) {
  const p = {
    width: px,
    height: px,
    viewBox: '0 0 24 24',
    fill: 'none',
    'aria-hidden': true as const,
  };
  switch (icon) {
    case 'feishu':
      return (
        <svg {...p}>
          <path
            fill="currentColor"
            d="M4.5 5.4c4 1.3 8.2 3.5 11.8 7 1.7 1.7 3 3.4 4 5.2-3.4-1.3-6.5-1.6-9.8-.7-2.2.6-4.1 1.6-5.8 3 .3-4.8.1-9.6-.2-14.5Z"
          />
        </svg>
      );
    case 'app-channel':
      return (
        <svg {...p}>
          <path
            stroke="currentColor"
            strokeWidth="1.9"
            strokeLinecap="round"
            strokeLinejoin="round"
            d="M18 8a6 6 0 1 0-12 0c0 7-3 8.5-3 8.5h18S18 15 18 8ZM10.3 20a2 2 0 0 0 3.4 0"
          />
        </svg>
      );
    case 'schedule':
      return (
        <svg {...p}>
          <circle cx="12" cy="12" r="7.8" stroke="currentColor" strokeWidth="1.9" />
          <path stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" d="M12 7.8V12l3 2" />
        </svg>
      );
    case 'system-events':
      return (
        <svg {...p}>
          <path
            stroke="currentColor"
            strokeWidth="2"
            strokeLinecap="round"
            strokeLinejoin="round"
            d="M3.5 12h4l2.5-5.8 4 11.6 2.5-5.8h4"
          />
        </svg>
      );
    case 'echo':
      return (
        <svg {...p}>
          <path
            stroke="#34d399"
            strokeWidth="2.1"
            strokeLinecap="round"
            strokeLinejoin="round"
            d="m6.5 9.2 3.2 2.8-3.2 2.8"
          />
          <path stroke="currentColor" strokeWidth="2.1" strokeLinecap="round" d="M12 14.8h5.5" />
        </svg>
      );
    case 'wecom':
      return (
        <svg {...p}>
          <rect x="4" y="4.5" width="12.5" height="9.5" rx="2.6" stroke="currentColor" strokeWidth="1.9" />
          <path
            stroke="currentColor"
            strokeWidth="1.9"
            strokeLinecap="round"
            strokeLinejoin="round"
            d="M15.5 10h2A2.5 2.5 0 0 1 20 12.5v4a2.5 2.5 0 0 1-2.5 2.5H16v2l-2.8-2H11a2.5 2.5 0 0 1-2.5-2.5V15"
          />
        </svg>
      );
    case 'wechat':
      return (
        <svg {...p}>
          <path
            fill="currentColor"
            d="M9.6 5.2c-3.5 0-6.2 2.2-6.2 5 0 1.6.9 3 2.3 3.9l-.6 1.9 2.1-1.1c.7.2 1.6.3 2.4.3.3 0 .6 0 .9-.1-.2-.5-.3-1.1-.3-1.7 0-2.7 2.6-4.8 5.9-4.8.2 0 .4 0 .6.1-.6-2-3.5-3.5-7.1-3.5Zm-2 3.9a.9.9 0 1 1 0-1.8.9.9 0 0 1 0 1.8Zm4.1 0a.9.9 0 1 1 0-1.8.9.9 0 0 1 0 1.8Z"
          />
          <path
            fill="currentColor"
            d="M16 9.8c-2.9 0-5.2 1.8-5.2 4.1 0 2.3 2.3 4.1 5.2 4.1.6 0 1.3-.1 1.9-.3l1.7.9-.5-1.5c1.3-.8 2.1-2 2.1-3.2 0-2.3-2.3-4.1-5.2-4.1Zm-1.7 3.4a.8.8 0 1 1 0-1.6.8.8 0 0 1 0 1.6Zm3.4 0a.8.8 0 1 1 0-1.6.8.8 0 0 1 0 1.6Z"
          />
        </svg>
      );
    case 'slack':
      return (
        <svg {...p}>
          <path stroke="currentColor" strokeWidth="2" strokeLinecap="round" d="M9 4.5v15M15 4.5v15M4.5 9h15M4.5 15h15" />
        </svg>
      );
    case 'discord':
      return (
        <svg {...p}>
          <path
            stroke="currentColor"
            strokeWidth="1.8"
            strokeLinecap="round"
            strokeLinejoin="round"
            d="M7 7.5c1.8-1 3.5-1.3 5-1.3s3.2.3 5 1.3l1.5 8.5c-1.5 1.2-3.2 1.8-4.5 1.8l-1-1.5h-2l-1 1.5c-1.3 0-3-.6-4.5-1.8L7 7.5Z"
          />
          <circle cx="9.6" cy="12" r="1.2" fill="currentColor" />
          <circle cx="14.4" cy="12" r="1.2" fill="currentColor" />
        </svg>
      );
    case 'telegram':
      return (
        <svg {...p}>
          <path
            stroke="currentColor"
            strokeWidth="1.9"
            strokeLinecap="round"
            strokeLinejoin="round"
            d="M20.5 4.8 3.8 11.4l5.4 2.1 2.1 5.6 3.1-3.4 4.3 3.1 1.8-14Z"
          />
        </svg>
      );
    case 'dingtalk':
      return (
        <svg {...p}>
          <path
            fill="currentColor"
            d="M18.6 6.2c-2.8-.6-6.2-1.8-9.2-2.7-1.1-.3-1.9.6-1.4 1.6l1.7 3.6-3.2-.8c-.9-.2-1.5.7-1 1.5l2.5 3.8 4.4-.5-1.6 6.5 7.4-8.4-3.7.4 4.5-3.4c.7-.5.5-1.4-.4-1.6Z"
          />
        </svg>
      );
    case 'email':
      return (
        <svg {...p}>
          <rect x="3.5" y="5.5" width="17" height="13" rx="2.5" stroke="currentColor" strokeWidth="1.9" />
          <path stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round" d="m4.5 7.2 7.5 5.4 7.5-5.4" />
        </svg>
      );
    case 'notion':
      return (
        <svg {...p}>
          <path stroke="currentColor" strokeWidth="2.1" strokeLinecap="round" strokeLinejoin="round" d="M7.5 17V7l9 10V7" />
        </svg>
      );
    case 'calendar':
      return (
        <svg {...p}>
          <rect x="4" y="5.5" width="16" height="14" rx="2.5" stroke="currentColor" strokeWidth="1.9" />
          <path stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" d="M8.5 3.8v3M15.5 3.8v3M4 10h16" />
        </svg>
      );
    case 'linear':
      return (
        <svg {...p}>
          <circle cx="12" cy="12" r="7.8" stroke="currentColor" strokeWidth="1.9" />
          <path stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" d="M6.8 14.2 14.2 6.8M9.5 16.9 16.9 9.5" />
        </svg>
      );
    case 'jira':
      return (
        <svg {...p}>
          <path
            fill="currentColor"
            d="M19.8 4.4H12c0 2 1.6 3.6 3.6 3.6h1.4v1.4c0 2 1.6 3.6 3.6 3.6V5.2c0-.4-.4-.8-.8-.8ZM15.5 8.8H7.7c0 2 1.6 3.6 3.6 3.6h1.4v1.4c0 2 1.6 3.6 3.6 3.6V9.6c0-.4-.4-.8-.8-.8ZM11.2 13.1H3.4c0 2 1.6 3.6 3.6 3.6h1.4v1.4c0 2 1.6 3.6 3.6 3.6v-7.8c0-.4-.4-.8-.8-.8Z"
          />
        </svg>
      );
    case 'gitlab':
      return (
        <svg {...p}>
          <path
            fill="currentColor"
            d="M12 20.2 15.4 9.8H8.6L12 20.2Zm0 0-3.4-10.4H3.8L12 20.2Zm-8.2-10.4L2.8 13c-.2.5 0 1.1.4 1.4L12 20.2 3.8 9.8Zm0 0h4.8L6.5 3.6c-.2-.5-.9-.5-1.1 0L3.8 9.8Zm8.2 10.4 3.4-10.4h4.8L12 20.2Zm8.2-10.4 1 3.2c.2.5 0 1.1-.4 1.4L12 20.2l8.2-10.4Zm0 0h-4.8l2.1-6.2c.2-.5.9-.5 1.1 0l1.6 6.2Z"
          />
        </svg>
      );
    case 'github':
      return (
        <svg {...p}>
          <path
            fill="currentColor"
            d="M12 3.5a8.5 8.5 0 0 0-2.69 16.57c.42.08.58-.18.58-.41v-1.45c-2.36.51-2.86-1.14-2.86-1.14-.38-.98-.94-1.24-.94-1.24-.77-.52.06-.51.06-.51.85.06 1.3.87 1.3.87.75 1.3 1.98.92 2.47.7.08-.55.3-.92.54-1.13-1.88-.21-3.86-.94-3.86-4.19 0-.93.33-1.69.87-2.28-.09-.22-.38-1.08.08-2.25 0 0 .71-.23 2.33.87a8.1 8.1 0 0 1 4.24 0c1.62-1.1 2.33-.87 2.33-.87.46 1.17.17 2.03.08 2.25.54.59.87 1.35.87 2.28 0 3.26-1.99 3.98-3.88 4.19.31.26.58.78.58 1.58v2.34c0 .23.15.49.59.41A8.5 8.5 0 0 0 12 3.5Z"
          />
        </svg>
      );
    case 'webhook':
      return (
        <svg {...p}>
          <circle cx="6.8" cy="17.2" r="2.2" stroke="currentColor" strokeWidth="1.9" />
          <circle cx="17.2" cy="17.2" r="2.2" stroke="currentColor" strokeWidth="1.9" />
          <circle cx="12" cy="6.8" r="2.2" stroke="currentColor" strokeWidth="1.9" />
          <path stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" d="M10.8 8.7 7.9 15.2M13.2 8.7l2.9 6.5M9 17.2h6" />
        </svg>
      );
    case 'database':
      return (
        <svg {...p}>
          <ellipse cx="12" cy="6.5" rx="6.5" ry="2.5" stroke="currentColor" strokeWidth="1.9" />
          <path stroke="currentColor" strokeWidth="1.9" d="M5.5 6.5v11c0 1.4 2.9 2.5 6.5 2.5s6.5-1.1 6.5-2.5v-11" />
          <path stroke="currentColor" strokeWidth="1.9" d="M5.5 12c0 1.4 2.9 2.5 6.5 2.5s6.5-1.1 6.5-2.5" />
        </svg>
      );
    case 'browser':
      return (
        <svg {...p}>
          <circle cx="12" cy="12" r="8" stroke="currentColor" strokeWidth="1.9" />
          <path stroke="currentColor" strokeWidth="1.7" d="M4.2 12h15.6M12 4a12 12 0 0 1 0 16M12 4a12 12 0 0 0 0 16" />
        </svg>
      );
    default:
      return (
        <svg {...p}>
          <path
            stroke="currentColor"
            strokeWidth="1.9"
            strokeLinecap="round"
            strokeLinejoin="round"
            d="M9 4v4.5M15 4v4.5M6.5 8.5h11v3a5.5 5.5 0 0 1-11 0v-3ZM12 17v3.5"
          />
        </svg>
      );
  }
}

/** Solid-brand squircle icon badge (A2 aesthetic), supporting bundled manifest SVG/PNG data URLs. */
export function ConnectorAppIcon({
  iconKey,
  iconData,
  size = 'md',
}: {
  iconKey: string;
  iconData?: string;
  size?: 'md' | 'sm' | 'xs';
}) {
  const key = normalizeIconKey(iconKey);
  const glyphPx = size === 'xs' ? 12 : size === 'sm' ? 19 : 22;
  const szCls = size === 'xs' ? 'xs' : size === 'sm' ? 'sm' : '';
  if (iconData) {
    return (
      <span className={`conn-app-icon conn-ic-bundled ${szCls}`} aria-hidden="true">
        <img className="conn-app-icon-img" src={iconData} alt="" />
      </span>
    );
  }
  return (
    <span className={`conn-app-icon conn-ic-${key} ${szCls}`} aria-hidden="true">
      {glyphSvg(key, glyphPx)}
    </span>
  );
}
