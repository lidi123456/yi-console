import type { BrowserDownload } from './types';

const EXECUTABLE_EXTENSIONS = new Set([
  'exe',
  'msi',
  'msp',
  'bat',
  'cmd',
  'com',
  'scr',
  'pif',
  'ps1',
  'psm1',
  'vbs',
  'vbe',
  'js',
  'jse',
  'wsf',
  'wsh',
  'hta',
  'lnk',
  'reg',
  'msc',
  'jar',
  'sh',
  'command',
  'app',
  'dmg',
  'pkg',
  'appimage',
  'deb',
  'rpm',
]);

/** Returns true when a file name or path has an executable or script extension that warrants confirmation before opening. */
export function isExecutableFileName(nameOrPath: string): boolean {
  const base = (nameOrPath || '').trim().split(/[\\/]/).pop() ?? '';
  const dot = base.lastIndexOf('.');
  if (dot <= 0 || dot === base.length - 1) return false;
  return EXECUTABLE_EXTENSIONS.has(base.slice(dot + 1).toLowerCase());
}

/**
 * Locate a native download entry for progress or completion events.
 * Events with an explicit downloadId match strictly by ID to keep concurrent downloads of the same URL isolated.
 */
export function findNativeDownloadIndex(
  list: BrowserDownload[],
  match: {
    downloadId?: string;
    path?: string;
    url?: string;
    name?: string;
    inProgressOnly?: boolean;
  },
): number {
  const dlId = (match.downloadId || '').trim();
  if (dlId) {
    return list.findIndex((x) => x.id === dlId && (!match.inProgressOnly || x.state === 'inProgress'));
  }
  return list.findIndex(
    (x) =>
      x.state === 'inProgress' &&
      ((match.path && x.path === match.path) ||
        (match.url && x.url === match.url) ||
        (match.name && x.name === match.name)),
  );
}
