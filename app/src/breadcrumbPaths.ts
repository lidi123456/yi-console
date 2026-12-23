export interface BreadcrumbItem {
  label: string;
  /** Absolute directory path to list in DirPopover when clicked; null for the current item or non-browsable relative segments */
  dir: string | null;
  isCurrent: boolean;
}

const normPath = (p: string): string => {
  const replaced = p.replace(/\\/g, '/');
  const s = replaced.replace(/\/+$/, '');
  if (s === '' && replaced.startsWith('/')) return '/';
  return /^[a-z]:/i.test(s) ? s.toLowerCase() : s;
};

const sepOfPath = (p: string): string => (p.includes('\\') && !p.includes('/') ? '\\' : '/');

const joinPath = (dir: string, name: string): string => {
  const sep = sepOfPath(dir);
  return dir.endsWith(sep) ? dir + name : dir + sep + name;
};

const baseNameOf = (p: string): string => p.slice(Math.max(p.lastIndexOf('/'), p.lastIndexOf('\\')) + 1);

/**
 * Build breadcrumb segments for `Breadcrumbs.tsx`, supporting both workspace-relative paths
 * and external absolute paths (Windows drive paths, Windows UNC shares, and POSIX paths).
 */
export function buildBreadcrumbItems(root: string, filePath: string): BreadcrumbItem[] {
  const nr = normPath(root);
  const np = normPath(filePath);
  const inRoot = !!nr && (np === nr || (nr === '/' ? np.startsWith('/') : np.startsWith(nr + '/')));

  if (inRoot) {
    const rootClean = nr === '/' ? '/' : root.replace(/[\\/]+$/, '');
    const segs = filePath.slice(rootClean.length).split(/[\\/]/).filter(Boolean);
    const rootLabel = nr === '/' ? '/' : baseNameOf(rootClean) || root;
    const rootDir = nr === '/' ? '/' : root;
    const items: BreadcrumbItem[] = [
      { label: rootLabel, dir: segs.length === 0 ? null : rootDir, isCurrent: segs.length === 0 },
    ];
    for (let i = 0; i < segs.length; i++) {
      const last = i === segs.length - 1;
      items.push({
        label: segs[i],
        dir: last ? null : joinPath(rootDir, segs.slice(0, i + 1).join(sepOfPath(rootDir))),
        isCurrent: last,
      });
    }
    return items;
  }

  // External path outside workspace root: build browsable absolute parent directories
  // 1. Windows UNC path: \\server\share\dir\file (or //server/share/dir/file)
  const uncMatch = /^(?:\\\\|\/\/)([^\\/]+)[\\/]([^\\/]+)(.*)$/.exec(filePath);
  if (uncMatch) {
    const [, server, share, rest] = uncMatch;
    const sep = filePath.startsWith('\\\\') ? '\\' : '/';
    const shareRoot = `${sep}${sep}${server}${sep}${share}`;
    const restSegs = rest.split(/[\\/]/).filter(Boolean);
    const items: BreadcrumbItem[] = [
      { label: shareRoot, dir: restSegs.length === 0 ? null : `${shareRoot}${sep}`, isCurrent: restSegs.length === 0 },
    ];
    for (let i = 0; i < restSegs.length; i++) {
      const last = i === restSegs.length - 1;
      items.push({
        label: restSegs[i],
        dir: last ? null : `${shareRoot}${sep}${restSegs.slice(0, i + 1).join(sep)}`,
        isCurrent: last,
      });
    }
    return items;
  }

  // 2. Windows drive-letter path: C:\Users\windows\Downloads\a.zip (or C:/Users/...)
  const driveMatch = /^([a-zA-Z]:)(?:[\\/](.*))?$/.exec(filePath);
  if (driveMatch) {
    const [, drive, rest = ''] = driveMatch;
    const sep = filePath.includes('\\') || !filePath.includes('/') ? '\\' : '/';
    const restSegs = rest.split(/[\\/]/).filter(Boolean);
    // Keep trailing separator on Windows drive roots (`C:\`, not `C:`)
    const items: BreadcrumbItem[] = [
      { label: drive, dir: restSegs.length === 0 ? null : `${drive}${sep}`, isCurrent: restSegs.length === 0 },
    ];
    for (let i = 0; i < restSegs.length; i++) {
      const last = i === restSegs.length - 1;
      items.push({
        label: restSegs[i],
        dir: last ? null : `${drive}${sep}${restSegs.slice(0, i + 1).join(sep)}`,
        isCurrent: last,
      });
    }
    return items;
  }

  // 3. POSIX absolute path: /Users/foo/Downloads/a.zip or /archive.zip
  if (filePath.startsWith('/')) {
    const segs = filePath.split('/').filter(Boolean);
    const items: BreadcrumbItem[] = [{ label: '/', dir: segs.length === 0 ? null : '/', isCurrent: segs.length === 0 }];
    for (let i = 0; i < segs.length; i++) {
      const last = i === segs.length - 1;
      items.push({
        label: segs[i],
        dir: last ? null : '/' + segs.slice(0, i + 1).join('/'),
        isCurrent: last,
      });
    }
    return items;
  }

  // 4. Unanchored relative path outside root: render parent segments non-clickable
  const segs = filePath.split(/[\\/]/).filter(Boolean);
  return segs.map((s, i) => ({
    label: s,
    dir: null,
    isCurrent: i === segs.length - 1,
  }));
}
