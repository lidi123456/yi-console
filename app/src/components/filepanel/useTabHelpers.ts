import { useEffect, useLayoutEffect, useRef, useState, type MutableRefObject } from 'react';
import {
  buildUniqueWebTabKey,
  getCachedBrowserProfiles,
  refreshBrowserProfiles,
  resolveSessionWebProfileId,
} from '../../browserProfiles';
import { deleteChatScrollState, deleteReviewPaneState } from '../../chatScrollState';
import { deleteDirtyDraft, getDirtyDraft } from '../../draftCache';
import {
  diffTabPath,
  hasTextBuffer,
  isCacheableDiskFile,
  isDiffTab,
  isDirtyOpenFile,
  isDiskBackedTabKey,
  isWorkspaceFileTab,
  stripDiffTabPrefix,
  type OpenDiskFile,
  type OpenFile,
} from '../../fileTabPredicates';
import {
  decidePostCloseAction,
  hasOtherTabForDiskPath,
  renameOpenTabInPlace,
  replaceTabPath,
  resolveFallbackTab,
} from '../../fileTabState';
import { getT } from '../../i18n';
import { isNoteTab } from '../../noteTabPath';
import { hostStatus, skey } from '../../store';
import { getSubagentMeta, isSubagentTab, subagentTabOwnerSession, subagentTabTaskId } from '../../subagentTab';
import { rpc } from '../../transport';
import { resolveAgentDisplay, sessionToolLabel, type SessionInfo } from '../../types';
import { isWebTab, WEB_PREFIX, webTabFile } from '../Browser';
import { isCommitTab, parseCommitTab } from '../GitHistory';
import { askConfirm } from '../Overlay';
import { deleteReviewMeta, getReviewMeta, isReviewTab, reviewTabSession } from '../ReviewTab';
import { isSideTab, sideChatHasMessages, sideChatTitle, sideTabSession } from '../SideChatTab';
import { gitMark } from '../fileIcons';
import { baseName, isUntitled, norm, type GitFile, type SaveState } from './utils';

const tx = getT('filePanel');
const tBg = getT('bgTasks');

export function useTabOverflow(hasFile: boolean, filePath: string | undefined, tabsLength: number) {
  const tabsRef = useRef<HTMLDivElement>(null);
  const [tabsOverflow, setTabsOverflow] = useState(false);
  const [tabsMoreRight, setTabsMoreRight] = useState(false);

  const measureTabs = () => {
    const el = tabsRef.current;
    const ov = !!el && el.scrollWidth > el.clientWidth + 1;
    setTabsOverflow(ov);
    setTabsMoreRight(ov && el!.scrollLeft + el!.clientWidth < el!.scrollWidth - 1);
  };

  const revealActiveTab = () => {
    const bar = tabsRef.current;
    const tab = bar?.querySelector<HTMLElement>('.wp-ftab.active');
    if (!bar || !tab) return;
    const b = bar.getBoundingClientRect();
    const r = tab.getBoundingClientRect();
    const left = r.left - b.left + bar.scrollLeft;
    const right = left + r.width;
    const pad = r.width + 16 <= bar.clientWidth ? 16 : 0;
    if (left < bar.scrollLeft) bar.scrollLeft = left;
    else if (right > bar.scrollLeft + bar.clientWidth - pad) {
      bar.scrollLeft = Math.min(bar.scrollWidth - bar.clientWidth, right - bar.clientWidth + pad);
    }
  };

  useEffect(() => {
    const el = tabsRef.current;
    if (!el) return;
    const ro = new ResizeObserver(() => {
      revealActiveTab();
      measureTabs();
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [hasFile]);

  useLayoutEffect(() => {
    revealActiveTab();
    measureTabs();
  }, [filePath, tabsLength]);

  return { tabsRef, tabsOverflow, tabsMoreRight, measureTabs };
}

export function createTabSessionHelpers(opts: {
  hostId: string;
  sessionId: string;
  sessionKey: string;
  hostConnected: boolean;
  hostSessions: SessionInfo[];
  untitled: Map<string, string>;
  openTabsRef: MutableRefObject<string[]>;
  fileRef: MutableRefObject<OpenFile | null>;
  secondRef: MutableRefObject<OpenFile | null>;
  compareRef: MutableRefObject<{ path: string; text: string; replace?: boolean } | null>;
  openSeqRef: MutableRefObject<number>;
  pendingOpenPathRef: MutableRefObject<string | null>;
  curPosRef: MutableRefObject<{ path: string; line: number; col: number; side?: 'a' | 'b' | 'del-file' }>;
  nextFileRev: () => number;
  nameOf: (t: string) => string;
  diffGitOf: (path: string) => GitFile | undefined;
  readFileWithMeta: (
    path: string,
    quiet?: boolean,
    force?: boolean,
  ) => Promise<{ file: OpenDiskFile; fromCache: true } | { file: OpenFile; fromCache: false } | null>;
  revalidateActiveCached: (cached: OpenDiskFile, quiet?: boolean, reqPath?: string) => Promise<void>;
  openFile: (path0: string, diff?: boolean) => Promise<boolean>;
  commitTabs: (next: string[] | ((prev: string[]) => string[])) => string[];
  commitFile: (next: OpenFile | null) => void;
  clearActiveFile: () => void;
  setFile: (updater: OpenFile | null | ((cur: OpenFile | null) => OpenFile | null)) => void;
  setSecond: (f: OpenFile | null) => void;
  setCompare: (c: { path: string; text: string; replace?: boolean } | null) => void;
  setSaveState: (s: SaveState) => void;
  setSaveError: (msg: string) => void;
  setPreview: (v: boolean) => void;
  setMdSplit: (v: boolean) => void;
  setOpeningPath: (p: string | null) => void;
  previewFor: (path: string, at?: unknown) => void;
  pruneNavHistory: (keep: (p: string) => boolean) => void;
}) {
  const openWeb = (url = '') => {
    if (url.startsWith('file:')) {
      void opts.openFile(WEB_PREFIX + url);
      return;
    }
    const cached = getCachedBrowserProfiles(opts.hostId);
    if (cached.length === 0 && opts.hostConnected) {
      void refreshBrowserProfiles(opts.hostId)
        .catch(() => [])
        .then((list) => {
          const pid = resolveSessionWebProfileId(opts.hostId, opts.sessionKey, list);
          void opts.openFile(buildUniqueWebTabKey({ url, profileId: pid }, opts.openTabsRef.current));
        });
      return;
    }
    const pid = resolveSessionWebProfileId(opts.hostId, opts.sessionKey, cached);
    void opts.openFile(buildUniqueWebTabKey({ url, profileId: pid }, opts.openTabsRef.current));
  };

  const navigateWeb = (from: string, to: string) => {
    if (from === to || !opts.openTabsRef.current.includes(from)) return;
    opts.commitTabs((t) => renameOpenTabInPlace(t, from, to) ?? t);
    const cur = opts.fileRef.current;
    if (cur && cur.kind === 'web' && cur.path === from) {
      const next: OpenFile = { ...cur, path: to, rev: opts.nextFileRev() };
      opts.fileRef.current = next;
      opts.setFile((c) => (c && c.kind === 'web' && c.path === from ? next : c));
    }
  };

  const cleanupReviewTab = (t: string) => {
    if (!isReviewTab(t)) return;
    const rsid = reviewTabSession(t);
    deleteReviewMeta(rsid);
    deleteChatScrollState(skey(opts.hostId, rsid));
    deleteReviewPaneState(skey(opts.hostId, rsid));
    opts.pruneNavHistory((p) => p !== t);
    rpc(opts.hostId, 'session.delete', { sessionId: rsid }).catch(() => {});
  };

  const cleanupSideTab = (t: string) => {
    if (!isSideTab(t)) return;
    const ssid = sideTabSession(t);
    const s = opts.hostSessions.find((x) => x.id === ssid);
    if (!s || s.review || getReviewMeta(ssid)) return;
    if (sideChatHasMessages(opts.hostId, ssid, s)) return;
    rpc<{ items?: unknown[] }>(opts.hostId, 'session.userMessages', { sessionId: ssid })
      .then((r) => {
        if ((r.items ?? []).length === 0) {
          deleteChatScrollState(skey(opts.hostId, ssid));
          deleteReviewPaneState(skey(opts.hostId, ssid));
          opts.pruneNavHistory((p) => p !== t);
          return rpc(opts.hostId, 'session.delete', { sessionId: ssid });
        }
      })
      .catch(() => {});
  };

  const sideTabInfo = (t: string) => opts.hostSessions.find((x) => x.id === sideTabSession(t));
  const sideTabLabel = (t: string) => sideChatTitle(sideTabInfo(t));

  const subagentTabInfo = (t: string) => {
    const ownerSid = subagentTabOwnerSession(t, opts.sessionId);
    const tid = subagentTabTaskId(t);
    const ownerSess = opts.hostSessions.find((x) => x.id === ownerSid);
    const liveTask = ownerSess?.backgroundTasks?.find((b) => b.id === tid);
    const meta = getSubagentMeta(opts.hostId, ownerSid, tid);
    const running = !!liveTask;
    const status = running ? 'running' : meta?.status ?? 'completed';
    const raw = liveTask?.description || meta?.title || tid.slice(0, 8);
    const label = running ? tBg('tabLabelLive', { title: raw }) : tBg('tabLabelHistory', { title: raw });
    return { label, running, status };
  };

  const reviewTabLabel = (t: string) => {
    const rsid = reviewTabSession(t);
    const meta = getReviewMeta(rsid);
    const reviewSess = opts.hostSessions.find((x) => x.id === rsid);
    const hello = hostStatus(opts.hostId).hello;
    const label = reviewSess
      ? sessionToolLabel(reviewSess, hello?.acpAgents, hello?.agents)
      : meta
        ? meta.acpAgentName || resolveAgentDisplay(meta.tool, hello?.agents, hello?.acpAgents).label
        : tx('reviewTabShort');
    return `${tx('reviewTabPrefix')} (${label})`;
  };

  const loadFallbackTab = async (
    preferredIndex: number,
    preferredPath?: string | null,
    quiet = false,
    initialTried?: ReadonlySet<string>,
  ) => {
    const seq = ++opts.openSeqRef.current;
    opts.setOpeningPath(null);
    opts.pendingOpenPathRef.current = null;
    try {
      const outcome = await resolveFallbackTab<{ file: OpenFile; fromCache: boolean; isDeleted?: boolean }>({
        getTabs: () => opts.openTabsRef.current,
        isStale: () => opts.openSeqRef.current !== seq,
        preferredIndex,
        preferredPath,
        initialTried,
        onAttempt: (p) => {
          opts.pendingOpenPathRef.current = p;
        },
        load: async (target) => {
          const isSpecial =
            isSideTab(target) ||
            isSubagentTab(target) ||
            isReviewTab(target) ||
            isNoteTab(target) ||
            isWebTab(target) ||
            isUntitled(target) ||
            !!parseCommitTab(target);
          const diskTarget = isSpecial ? target : stripDiffTabPrefix(target);
          const g = !isSpecial ? opts.diffGitOf(diskTarget) : undefined;
          const isDel = !!g && gitMark(g.status)[0] === 'D';
          if (isDel) {
            return {
              file: { kind: 'deleted', path: isDiffTab(target) ? target : diffTabPath(diskTarget), rev: opts.nextFileRev() },
              fromCache: false,
              isDeleted: true,
            };
          }
          const res = await opts.readFileWithMeta(target, quiet);
          if (!res) return null;
          return { file: res.file, fromCache: res.fromCache };
        },
      });
      if (outcome.status === 'stale') return;
      if (outcome.status === 'empty') {
        opts.clearActiveFile();
        return;
      }
      const { requestedPath, value } = outcome;
      const f = value.file;
      if (f.path !== requestedPath) {
        opts.commitTabs((prev) => replaceTabPath(prev, requestedPath, f.path));
      }
      opts.curPosRef.current = { path: f.path, line: 1, col: 0, side: undefined };
      opts.commitFile(f);
      opts.setCompare(null);
      opts.setSaveState(null);
      opts.setSaveError('');
      if (isDiffTab(f.path)) {
        opts.setPreview(false);
        opts.setMdSplit(false);
      } else {
        opts.previewFor(f.path);
      }
      if (value.fromCache && isCacheableDiskFile(f)) void opts.revalidateActiveCached(f, quiet, f.path);
    } finally {
      if (opts.openSeqRef.current === seq) {
        opts.pendingOpenPathRef.current = null;
        opts.setOpeningPath(null);
      }
    }
  };

  const reconcileAfterTabClose = async (
    remainingTabs: readonly string[],
    closedPaths: ReadonlySet<string>,
    preferredIndex: number,
    preferredPath?: string | null,
    quiet = false,
  ) => {
    const action = decidePostCloseAction({
      remainingTabs,
      activePath: opts.fileRef.current?.path ?? null,
      pendingPath: opts.pendingOpenPathRef.current,
      closedPaths,
      preferredIndex,
      preferredPath,
    });
    if (action.kind === 'keep') return;
    if (action.kind === 'cancel-pending') {
      ++opts.openSeqRef.current;
      opts.pendingOpenPathRef.current = null;
      opts.setOpeningPath(null);
      return;
    }
    if (action.kind === 'clear') {
      ++opts.openSeqRef.current;
      opts.pendingOpenPathRef.current = null;
      opts.setOpeningPath(null);
      opts.clearActiveFile();
      return;
    }
    await loadFallbackTab(preferredIndex, preferredPath ?? action.target, quiet);
  };

  const confirmLoseUnsavedTabs = async (list: string[], closingSet: ReadonlySet<string>) => {
    const cur = opts.fileRef.current;
    const curDiskNorm =
      cur && isWorkspaceFileTab(cur) && cur.kind !== 'untitled' ? norm(stripDiffTabPrefix(cur.path)) : null;
    const lostNames: string[] = [];
    const seenDiskNorms = new Set<string>();
    const orphanedDiskNorms: string[] = [];
    for (const x of list) {
      if (isUntitled(x)) {
        const isActive = cur?.path === x && hasTextBuffer(cur);
        const hasDraft = isActive ? cur.draft !== cur.content : !!opts.untitled.get(x);
        if (hasDraft) lostNames.push(opts.nameOf(x));
      } else if (isDiskBackedTabKey(x)) {
        const dp = stripDiffTabPrefix(x);
        const dn = norm(dp);
        if (seenDiskNorms.has(dn)) continue;
        seenDiskNorms.add(dn);
        const hasDraft = !!getDirtyDraft(opts.hostId, dn) || (curDiskNorm === dn && isDirtyOpenFile(cur));
        if (hasDraft && !hasOtherTabForDiskPath(opts.openTabsRef.current, closingSet, dp)) {
          lostNames.push(opts.nameOf(x));
          orphanedDiskNorms.push(dn);
        }
      }
    }
    if (!lostNames.length) return true;
    const ok = await askConfirm({
      title: tx('discardChangesTo', { v: lostNames.join(', ') }),
      message: tx('unsavedEditsWillBeDiscarded'),
      okText: tx('discard'),
      danger: true,
    });
    if (ok) {
      for (const dn of orphanedDiskNorms) deleteDirtyDraft(opts.hostId, dn);
    }
    return ok;
  };

  const tabDiskPath = (t: string): string | null => {
    if (isSideTab(t) || isSubagentTab(t) || isReviewTab(t) || isNoteTab(t) || isCommitTab(t) || isUntitled(t)) return null;
    if (isWebTab(t)) return webTabFile(t);
    return stripDiffTabPrefix(t);
  };

  const closeRemovedTabs = async (matchPath: (absPath: string) => boolean) => {
    const curTabs = opts.openTabsRef.current;
    const isMatchedTab = (t: string) => {
      const dp = tabDiskPath(t);
      return dp !== null && matchPath(dp);
    };
    const closedList = curTabs.filter(isMatchedTab);
    const closedSet = new Set(closedList);
    const cur = opts.fileRef.current;
    const curPath = cur?.path;
    const closingCur = !!curPath && isMatchedTab(curPath);
    const rest = curTabs.filter((t) => !isMatchedTab(t));
    if (rest.length !== curTabs.length) {
      opts.commitTabs(rest);
    }
    if (opts.secondRef.current && matchPath(opts.secondRef.current.path)) {
      opts.secondRef.current = null;
      opts.setSecond(null);
    }
    if (opts.compareRef.current && matchPath(opts.compareRef.current.path)) opts.setCompare(null);
    if (closingCur || closedSet.size > 0) {
      const i = curPath ? curTabs.indexOf(curPath) : rest.length - 1;
      await reconcileAfterTabClose(rest, closedSet, i >= 0 ? i : rest.length - 1, null, true);
    }
  };

  const isSameOrInside = (candidate: string, target: string) => {
    const nc = norm(candidate);
    const nt = norm(target);
    return nc === nt || nc.startsWith(nt + '/');
  };

  const confirmDeletePath = (path: string, isDir: boolean) => {
    const name = baseName(path);
    return askConfirm({
      title: isDir ? tx('deleteFolder', { name }) : tx('delete', { name }),
      message: isDir ? tx('thisCannotBeUndoneFolder', { path }) : tx('thisCannotBeUndone', { path }),
      okText: tx('delete2'),
      danger: true,
    });
  };

  return {
    openWeb,
    navigateWeb,
    cleanupReviewTab,
    cleanupSideTab,
    sideTabInfo,
    sideTabLabel,
    subagentTabInfo,
    reviewTabLabel,
    loadFallbackTab,
    reconcileAfterTabClose,
    confirmLoseUnsavedTabs,
    closeRemovedTabs,
    isSameOrInside,
    confirmDeletePath,
  };
}
