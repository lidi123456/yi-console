export interface GrepParams {
  root: string;
  query: string;
  caseSensitive: boolean;
  wholeWord: boolean;
  regex: boolean;
  include: string;
  exclude: string;
  openOnly: boolean;
  openKey: string;
  withRep: boolean;
  replace: string;
  preserveCase: boolean;
  dirtyKey: string;
}

/** Deterministic fast string fingerprint for dirty draft change detection. */
export function dirtyDraftSignature(dirty: { rel: string; draft: string } | null): string {
  if (!dirty) return '';
  let h1 = 0xdeadbeef ^ dirty.draft.length;
  let h2 = 0x41c6ce57 ^ dirty.draft.length;
  for (let i = 0; i < dirty.draft.length; i++) {
    const ch = dirty.draft.charCodeAt(i);
    h1 = Math.imul(h1 ^ ch, 2654435761);
    h2 = Math.imul(h2 ^ ch, 1597334677);
  }
  h1 = Math.imul(h1 ^ (h1 >>> 16), 2246822507) ^ Math.imul(h2 ^ (h2 >>> 13), 3266489909);
  h2 = Math.imul(h2 ^ (h2 >>> 16), 2246822507) ^ Math.imul(h1 ^ (h1 >>> 13), 3266489909);
  return `${dirty.rel}\0${dirty.draft.length}\0${(h1 >>> 0).toString(36)}_${(h2 >>> 0).toString(36)}`;
}

/** True when the live search/replace inputs differ from the snapshot that produced `resParams`. */
export function isGrepStale(resParams: GrepParams | undefined, live: GrepParams): boolean {
  if (!resParams) return true;
  if (
    resParams.root !== live.root ||
    resParams.query !== live.query ||
    resParams.caseSensitive !== live.caseSensitive ||
    resParams.wholeWord !== live.wholeWord ||
    resParams.regex !== live.regex ||
    resParams.include !== live.include ||
    resParams.exclude !== live.exclude ||
    resParams.openOnly !== live.openOnly ||
    resParams.openKey !== live.openKey ||
    resParams.withRep !== live.withRep ||
    resParams.dirtyKey !== live.dirtyKey
  ) {
    return true;
  }
  if (live.withRep && (resParams.replace !== live.replace || resParams.preserveCase !== live.preserveCase)) {
    return true;
  }
  return false;
}

/** True when live inputs or the synchronous live editor draft no longer match `resParams`. */
export function isGrepStaleWithLiveDirty(
  resParams: GrepParams | undefined,
  live: GrepParams,
  liveDirty: { rel: string; draft: string } | null | undefined,
  fallbackDirty: { rel: string; draft: string } | null,
): boolean {
  if (isGrepStale(resParams, live)) return true;
  const dirtyForCheck = liveDirty !== undefined ? liveDirty : fallbackDirty;
  return isGrepStale(resParams, { ...live, dirtyKey: dirtyDraftSignature(dirtyForCheck) });
}

/** Build `fs.replace` RPC options strictly from the snapshotted search params (never live React state). */
export function buildGrepReplaceOpts(p: GrepParams) {
  return {
    root: p.root,
    query: p.query,
    caseSensitive: p.caseSensitive,
    wholeWord: p.wholeWord,
    regex: p.regex,
    replace: p.replace,
    preserveCase: p.preserveCase,
  };
}
