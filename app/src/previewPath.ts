// Pure relative-path decoding & resolution helpers for workspace Markdown previews.

const isAbs = (p: string) => /^([a-zA-Z]:)?[\\/]/.test(p);

/** Safely decode valid percent-encoded sequences in a relative Markdown href/src without throwing on literal `%` or invalid bytes. */
export function decodeRelPath(raw: string): string {
  return raw
    .split(/[?#]/)[0]
    .replace(/(?:%[0-9a-fA-F]{2})+/g, (m) => {
      try {
        return decodeURIComponent(m);
      } catch {
        // Mixed valid ASCII percent-escapes + invalid bytes (e.g. `a%20%FF.md`): decode valid UTF-8 chunks individually
        return m.replace(/%[0-7][0-9a-fA-F]/g, (b) => {
          try {
            return decodeURIComponent(b);
          } catch {
            return b;
          }
        });
      }
    });
}

/** Resolve a path relative to dir (or workspace root for leading `/`), handling `.` and `..` while preserving UNC and Windows drive roots. */
export function resolvePath(dir: string, rel: string, root?: string): string {
  const isUnc = (p: string) => /^\\\\[^\\]/.test(p) || /^\/\/[^/]/.test(p);
  const sep = dir.includes('\\') && !dir.includes('/') ? '\\' : '/';
  let combined: string;
  if (/^[a-zA-Z]:[\\/]/.test(rel) || isUnc(rel)) {
    combined = rel;
  } else if (/^[\\/]/.test(rel)) {
    if (root) {
      combined = `${root.replace(/[\\/]+$/, '')}${sep}${rel.replace(/^[\\/]+/, '')}`;
    } else if (isUnc(dir)) {
      const m = /^([\\/]{2}[^\\/]+[\\/][^\\/]+)/.exec(dir);
      combined = m ? `${m[1]}${rel}` : rel;
    } else {
      const drv = /^([a-zA-Z]:)/.exec(dir);
      combined = drv ? `${drv[1]}${rel}` : rel;
    }
  } else {
    combined = isAbs(rel) ? rel : `${dir}/${rel}`;
  }
  const uncMatch = /^([\\/]{2})([^\\/]+)[\\/]([^\\/]+)(?:[\\/](.*))?$/.exec(combined);
  if (uncMatch) {
    const uncSep = combined.startsWith('\\\\') ? '\\' : '/';
    const prefix = `${uncSep}${uncSep}${uncMatch[2]}${uncSep}${uncMatch[3]}`;
    const rest = (uncMatch[4] ?? '').split(/[\\/]+/);
    const out: string[] = [];
    for (const x of rest) {
      if (!x || x === '.') continue;
      if (x === '..') {
        if (out.length > 0) out.pop();
      } else out.push(x);
    }
    return out.length ? `${prefix}${uncSep}${out.join(uncSep)}` : prefix;
  }
  const drvMatch = /^([a-zA-Z]:)[\\/]?(.*)$/.exec(combined);
  if (drvMatch) {
    const rest = drvMatch[2].split(/[\\/]+/);
    const out: string[] = [];
    for (const x of rest) {
      if (!x || x === '.') continue;
      if (x === '..') {
        if (out.length > 0) out.pop();
      } else out.push(x);
    }
    return `${drvMatch[1]}${sep}${out.join(sep)}`;
  }
  const leadingSlash = /^[\\/]/.test(combined);
  const parts = combined.split(/[\\/]+/);
  const out: string[] = [];
  for (const x of parts) {
    if (!x || x === '.') continue;
    if (x === '..') {
      if (out.length > 0) out.pop();
    } else out.push(x);
  }
  return leadingSlash ? `${sep}${out.join(sep)}` : out.join(sep) || '.';
}
