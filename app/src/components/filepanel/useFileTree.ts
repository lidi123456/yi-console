import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type DragEvent as ReactDragEvent,
  type MutableRefObject,
  type RefObject,
} from 'react';
import {
  filePanelExpandedKey,
  readFilePanelExpanded,
  writeFilePanelExpanded,
} from '../../filePanelLayout';
import { isDirtyOpenFile, isReloadableTextDiskTab, type OpenDiskFile, type OpenFile } from '../../fileTabPredicates';
import { getT } from '../../i18n';
import { errorToast, toast } from '../../store';
import { rpc } from '../../transport';
import type { DirEntry } from '../../types';
import { lsGet, lsSet } from '../../util';
import { uploadDroppedFiles } from './fileRevalidate';
import {
  flatten,
  join,
  norm,
  rootCache,
  rootKey,
  SEARCH_LIMIT,
  searchRows,
  STALE_REOPEN_MS,
  unverbatim,
  visibleExpandedDirs,
  type TreeRow,
} from './utils';

const tx = getT('filePanel');
const EMPTY_EXPANDED_DIRS = new Set<string>();

export function useFileTree(opts: {
  hostId: string;
  sessionKey: string;
  cwd: string;
  lang: string;
  connected: boolean;
  visible: boolean;
  fileRef: MutableRefObject<OpenFile | null>;
  lastRowRef: MutableRefObject<{ path: string; isDir: boolean } | null>;
  treeBoxRef: RefObject<HTMLDivElement | null>;
  lastGitFetchAtRef: MutableRefObject<number>;
  revalidateActiveRef: MutableRefObject<(cached: OpenDiskFile, quiet?: boolean, reqPath?: string) => Promise<void>>;
  clearFileCache: () => void;
  hasUnsyncedEdits: () => boolean;
  loadGit: (quiet?: boolean) => void;
  pickView: (v: 'all' | 'changes' | 'search') => void;
  setTree: (open: boolean) => void;
  setFocusKey: (k: string | null) => void;
}) {
  const { hostId, sessionKey, cwd, lang, connected, visible } = opts;

  const [hidden, setHidden] = useState(() => lsGet('wp-hidden', true));
  const [root, setRoot] = useState<string | null>(() => rootCache.get(rootKey(hostId, cwd, hidden))?.path ?? null);
  const [kids, setKids] = useState<Record<string, DirEntry[]>>(() => {
    const c = rootCache.get(rootKey(hostId, cwd, hidden));
    return c ? { [c.path]: c.entries } : {};
  });
  const expKey = filePanelExpandedKey(sessionKey, cwd);
  const [expandedState, setExpandedState] = useState<{ key: string; dirs: Set<string>; dirty: boolean }>(() => ({
    key: expKey,
    dirs: new Set(readFilePanelExpanded(sessionKey, cwd)),
    dirty: false,
  }));
  const expanded = expandedState.key === expKey ? expandedState.dirs : EMPTY_EXPANDED_DIRS;
  const expandedRef = useRef(expanded);
  expandedRef.current = expanded;
  const expLoaded = useRef(expKey);
  const expScopeRef = useRef({ expKey, sessionKey, cwd });
  expScopeRef.current = { expKey, sessionKey, cwd };
  const setExpanded = useCallback(
    (next: Set<string> | ((prev: Set<string>) => Set<string>)) => {
      const { expKey: curKey, sessionKey: curSk, cwd: curCwd } = expScopeRef.current;
      setExpandedState((cur) => {
        const base = cur.key === curKey ? cur.dirs : new Set(readFilePanelExpanded(curSk, curCwd));
        const dirs = typeof next === 'function' ? next(base) : next;
        if (cur.key === curKey && dirs === cur.dirs) return cur;
        return { key: curKey, dirs, dirty: true };
      });
    },
    [],
  );
  const [treeLoading, setTreeLoading] = useState(false);
  const [loadingDirs, setLoadingDirs] = useState<Set<string>>(() => new Set());
  const treeGenRef = useRef(0);
  const [filter, setFilter] = useState('');
  const [search, setSearch] = useState<{ q: string; paths: string[]; truncated: boolean; error?: boolean } | null>(null);
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const [dropDir, setDropDir] = useState<string | null>(null);
  const [uploading, setUploading] = useState(0);

  const rel = useCallback(
    (p: string) => {
      if (!root) return p;
      const nr = norm(root);
      const np = norm(p);
      if (np === nr) return '.';
      if (np.startsWith(nr + '/')) {
        return p.slice(root.replace(/[\\/]+$/, '').length).replace(/^[\\/]/, '').replace(/\\/g, '/') || '.';
      }
      return p;
    },
    [root],
  );

  const load = useCallback(
    async (dir: string, quiet = false) => {
      const reqGen = treeGenRef.current;
      if (!quiet) {
        setLoadingDirs((s) => {
          const n = new Set(s);
          n.add(dir);
          return n;
        });
      }
      try {
        const r = await rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path: dir, showHidden: hidden });
        if (treeGenRef.current !== reqGen) return null;
        setKids((k) => ({ ...k, [dir]: r.entries }));
        return r.path;
      } catch (e) {
        if (treeGenRef.current !== reqGen) return null;
        if (quiet) {
          setExpanded((x) => {
            if (!x.has(dir)) return x;
            const n = new Set(x);
            n.delete(dir);
            return n;
          });
        } else errorToast(e);
        return null;
      } finally {
        if (!quiet) {
          setLoadingDirs((s) => {
            if (!s.has(dir)) return s;
            const n = new Set(s);
            n.delete(dir);
            return n;
          });
        }
      }
    },
    [hostId, hidden, setExpanded],
  );

  const loadDirsBatched = useCallback(
    async (dirs: string[], gen: number) => {
      if (!dirs.length) return;
      const CONCURRENCY = 4;
      const batchKids: Record<string, DirEntry[]> = {};
      const missing: string[] = [];
      let idx = 0;
      const worker = async () => {
        while (idx < dirs.length && treeGenRef.current === gen) {
          const d = dirs[idx++];
          try {
            const r = await rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path: d, showHidden: hidden });
            batchKids[d] = r.entries;
          } catch {
            missing.push(d);
          }
        }
      };
      await Promise.all(Array.from({ length: Math.min(CONCURRENCY, dirs.length) }, worker));
      if (treeGenRef.current !== gen) return;
      if (Object.keys(batchKids).length) {
        setKids((k) => ({ ...k, ...batchKids }));
      }
      if (missing.length) {
        const drop = new Set(missing);
        setExpanded((x) => {
          let changed = false;
          const next = new Set<string>();
          for (const d of x) {
            if (drop.has(d)) changed = true;
            else next.add(d);
          }
          return changed ? next : x;
        });
      }
    },
    [hostId, hidden],
  );

  useEffect(() => {
    const gen = ++treeGenRef.current;
    opts.clearFileCache();
    const key = rootKey(hostId, cwd, hidden);
    const c = rootCache.get(key);
    setKids(c ? { [c.path]: c.entries } : {});
    if (c) setRoot(c.path);
    let want = expandedRef.current;
    if (expLoaded.current !== expKey) {
      expLoaded.current = expKey;
      want = new Set(readFilePanelExpanded(sessionKey, cwd));
      setExpandedState({ key: expKey, dirs: want, dirty: false });
    }
    setTreeLoading(true);
    rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path: cwd, showHidden: hidden })
      .then((r) => {
        if (treeGenRef.current !== gen) return;
        rootCache.set(key, { path: r.path, entries: r.entries });
        setRoot(r.path);
        setKids((k) => ({ ...k, [r.path]: r.entries }));
        const pre = norm(r.path) + '/';
        const stale = [...want].filter((d) => !norm(d).startsWith(pre));
        if (stale.length) setExpanded((x) => new Set([...x].filter((d) => !stale.includes(d))));
        const toLoad = visibleExpandedDirs(r.path, want);
        return loadDirsBatched(toLoad, gen);
      })
      .catch(errorToast)
      .finally(() => {
        if (treeGenRef.current === gen) setTreeLoading(false);
      });
  }, [hostId, sessionKey, cwd, hidden]); // eslint-disable-line react-hooks/exhaustive-deps

  useEffect(() => {
    if (expandedState.key === expKey && expandedState.dirty) {
      writeFilePanelExpanded(sessionKey, cwd, [...expandedState.dirs].slice(-300));
    }
  }, [expandedState, expKey, sessionKey, cwd]);

  const refreshTree = () => {
    if (!root) return;
    opts.clearFileCache();
    const gen = ++treeGenRef.current;
    setTreeLoading(true);
    load(root)
      .then(() => loadDirsBatched(visibleExpandedDirs(root, expandedRef.current), gen))
      .finally(() => {
        if (treeGenRef.current === gen) setTreeLoading(false);
      });
    opts.loadGit();
  };

  const prevConnectedRef = useRef(connected);
  useEffect(() => {
    const was = prevConnectedRef.current;
    prevConnectedRef.current = connected;
    if (was || !connected) return;
    if (!root) {
      const gen = ++treeGenRef.current;
      const key = rootKey(hostId, cwd, hidden);
      const want = expandedRef.current;
      setTreeLoading(true);
      rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path: cwd, showHidden: hidden })
        .then((r) => {
          if (treeGenRef.current !== gen) return;
          rootCache.set(key, { path: r.path, entries: r.entries });
          setRoot(r.path);
          setKids((k) => ({ ...k, [r.path]: r.entries }));
          const pre = norm(r.path) + '/';
          const stale = [...want].filter((d) => !norm(d).startsWith(pre));
          if (stale.length) setExpanded((x) => new Set([...x].filter((d) => !stale.includes(d))));
          return loadDirsBatched(visibleExpandedDirs(r.path, want), gen);
        })
        .catch(errorToast)
        .finally(() => {
          if (treeGenRef.current === gen) setTreeLoading(false);
        });
      opts.loadGit(true);
    } else {
      refreshTree();
    }
    const cur = opts.fileRef.current;
    if (cur && !isDirtyOpenFile(cur) && !opts.hasUnsyncedEdits() && isReloadableTextDiskTab(cur)) {
      void opts.revalidateActiveRef.current(cur, true, cur.path);
    }
  }, [connected]); // eslint-disable-line react-hooks/exhaustive-deps

  const prevVisibleRef = useRef(visible);
  useEffect(() => {
    const was = prevVisibleRef.current;
    prevVisibleRef.current = visible;
    if (!was && visible) {
      if (Date.now() - opts.lastGitFetchAtRef.current > STALE_REOPEN_MS) {
        opts.loadGit(true);
      }
      const cur = opts.fileRef.current;
      if (cur && !isDirtyOpenFile(cur) && !opts.hasUnsyncedEdits() && isReloadableTextDiskTab(cur)) {
        void opts.revalidateActiveRef.current(cur, true, cur.path);
      }
    }
  }, [visible, opts.loadGit, opts.hasUnsyncedEdits]); // eslint-disable-line react-hooks/exhaustive-deps

  const q = filter.trim();
  useEffect(() => {
    if (!q || !root) {
      setSearch(null);
      return;
    }
    let alive = true;
    const t = setTimeout(() => {
      rpc<{ path: string; isDir: boolean }[]>(hostId, 'fs.search', { root, query: q, limit: SEARCH_LIMIT })
        .then((r) => {
          if (!alive) return;
          const files = r.filter((x) => !x.isDir).map((x) => x.path);
          const ql = q.toLowerCase();
          const exact = files.filter((p) => p.toLowerCase().includes(ql));
          setSearch({ q, paths: exact.length ? exact : files, truncated: r.length >= SEARCH_LIMIT });
          setCollapsed(new Set());
        })
        .catch(() => alive && setSearch({ q, paths: [], truncated: false, error: true }));
    }, 160);
    return () => {
      alive = false;
      clearTimeout(t);
    };
  }, [q, root, hostId]);

  const toggle = (dir: string) => {
    const next = new Set(expanded);
    if (next.has(dir)) next.delete(dir);
    else {
      next.add(dir);
      if (!kids[dir]) void load(dir);
      const unloadedSubs = visibleExpandedDirs(dir, next).filter((d) => !kids[d]);
      if (unloadedSubs.length) void loadDirsBatched(unloadedSubs, treeGenRef.current);
    }
    setExpanded(next);
  };

  const revealDir = async (path: string): Promise<boolean> => {
    let r: { path: string; entries: DirEntry[] };
    try {
      r = await rpc<{ path: string; entries: DirEntry[] }>(hostId, 'fs.list', { path, showHidden: hidden });
    } catch {
      return false;
    }
    const dir = unverbatim(r.path);
    let top = root ?? rootCache.get(rootKey(hostId, cwd, hidden))?.path;
    if (!top) {
      try {
        top = (await rpc<{ path: string }>(hostId, 'fs.list', { path: cwd, showHidden: hidden })).path;
      } catch {
        return true;
      }
    }
    top = unverbatim(top);
    const nr = norm(top);
    const nd = norm(dir);
    if (nd !== nr && !nd.startsWith(nr + '/')) {
      toast(tx('folderIsOutsideTheWorkspace', { v: dir }));
      return true;
    }
    const chain: string[] = [];
    let cur = top;
    for (const part of dir.slice(top.length).split(/[\\/]/).filter(Boolean)) chain.push((cur = join(cur, part)));
    setKids((k) => ({ ...k, [chain[chain.length - 1] ?? top]: r.entries }));
    const nextExpanded = new Set([...expandedRef.current, ...chain]);
    for (const d of chain.slice(0, -1)) if (!kids[d]) void load(d, true);
    const unloadedSubs = visibleExpandedDirs(top, nextExpanded).filter((d) => d !== chain[chain.length - 1] && !kids[d]);
    if (unloadedSubs.length) void loadDirsBatched(unloadedSubs, treeGenRef.current);
    setExpanded(nextExpanded);
    setFilter('');
    opts.pickView('all');
    opts.setTree(true);
    const target = chain[chain.length - 1];
    if (target) {
      opts.setFocusKey(target);
      opts.lastRowRef.current = { path: target, isDir: true };
      setTimeout(() => opts.treeBoxRef.current?.querySelector(`[data-key="${CSS.escape(target)}"]`)?.scrollIntoView({ block: 'center' }), 300);
    }
    return true;
  };

  const toggleCollapsed = (r: TreeRow) =>
    setCollapsed((s) => {
      const n = new Set(s);
      const k = r.key.slice(2);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });

  const toggleHidden = () => {
    lsSet('wp-hidden', !hidden);
    setHidden(!hidden);
  };

  const upload = (dir: string, list: FileList) =>
    uploadDroppedFiles({
      hostId,
      root,
      dir,
      list,
      rel,
      setUploading,
      expandDir: (d) => setExpanded((x) => new Set(x).add(d)),
      loadDir: (d) => load(d),
      loadGit: () => opts.loadGit(),
    });

  const treeDrop = {
    onDragOver: (e: ReactDragEvent) => {
      if (!e.dataTransfer.types.includes('Files') || !root) return;
      e.preventDefault();
      if (dropDir === null) setDropDir(root);
    },
    onDragLeave: (e: ReactDragEvent) => {
      if (!e.currentTarget.contains(e.relatedTarget as Node)) setDropDir(null);
    },
    onDrop: (e: ReactDragEvent) => {
      if (!e.dataTransfer.files.length || !root) return;
      e.preventDefault();
      const dir = dropDir ?? root;
      setDropDir(null);
      void upload(dir, e.dataTransfer.files);
    },
  };

  const rows = useMemo(() => (root ? flatten(root, 0, kids, expanded) : []), [root, kids, expanded, lang]);
  const sRows = useMemo(() => (root && search ? searchRows(root, search.paths, collapsed) : []), [root, search, collapsed]);

  return {
    hidden,
    root,
    kids,
    setKids,
    expanded,
    setExpanded,
    expandedRef,
    treeLoading,
    loadingDirs,
    treeGenRef,
    filter,
    setFilter,
    q,
    search,
    collapsed,
    setCollapsed,
    dropDir,
    setDropDir,
    uploading,
    rel,
    load,
    refreshTree,
    toggle,
    revealDir,
    toggleCollapsed,
    toggleHidden,
    treeDrop,
    rows,
    sRows,
  };
}
