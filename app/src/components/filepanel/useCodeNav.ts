import { useCallback, useEffect, useRef, useState } from 'react';
import { resolveCodeNavJump } from '../../codeNavTarget';
import { isDiffTab, type OpenFile } from '../../fileTabPredicates';
import { getT } from '../../i18n';
import { outline } from '../../outline';
import {
  isNavTrackablePath,
  isSideOrReviewNavPath,
  pruneNavHistoryState,
  recordNavJumpState,
  type PanelNavHistoryState,
} from '../../panelNavHistory';
import { isUnknownMethod } from '../../rpcError';
import { errorToast } from '../../store';
import { rpc } from '../../transport';
import type { NavDefinitionResult, NavLocation, NavReferenceHit, NavReferencesResult } from '../../types';
import type { GotoTarget } from '../CodeEditor';
import type { NavCoords, NavTrigger } from '../EditorCodeNav';
import { openUrl } from '../PortsView';
import { baseName, join, norm, sepOf, type NavPoint } from './utils';

const tx = getT('filePanel');

export const isNavTrackable = isNavTrackablePath;

/** Code navigation state, 50-entry Back/Forward history stack, definition picker and peek references. */
export function useCodeNav({
  hostId,
  cwd,
  root,
  rel,
  fileRef,
  secondRef,
  compareRef,
  hasChangeRef,
  isDeletedRef,
  openFileInternalRef,
  isPathAvailableRef,
}: {
  hostId: string;
  cwd: string;
  root: string | null;
  rel: (p: string) => string;
  fileRef: React.MutableRefObject<OpenFile | null>;
  secondRef: React.MutableRefObject<OpenFile | null>;
  compareRef: React.MutableRefObject<{ path: string; text: string; replace?: boolean } | null>;
  hasChangeRef: React.MutableRefObject<(path: string) => boolean>;
  isDeletedRef: React.MutableRefObject<(path: string) => boolean>;
  openFileInternalRef: React.MutableRefObject<
    (
      path0: string,
      diff?: boolean,
      at?: Omit<GotoTarget, 'n'>,
      opts?: { skipHistory?: boolean; comparePath?: string; quiet?: boolean },
    ) => Promise<'opened' | 'cancelled' | 'failed'>
  >;
  isPathAvailableRef?: React.MutableRefObject<(path: string) => boolean>;
}) {
  const navHistRef = useRef<PanelNavHistoryState>({ entries: [], index: -1 });
  const [navState, setNavState] = useState({ canBack: false, canForward: false });
  const curPosRef = useRef<{ path: string; line: number; col: number; side?: 'a' | 'b' | 'del-file' }>({ path: '', line: 1, col: 0 });
  const navSteppingRef = useRef(false);
  const navStepChainRef = useRef<Promise<void>>(Promise.resolve());
  const navReqIdRef = useRef(0);
  const noticeTimerRef = useRef<number | null>(null);
  const [navPicker, setNavPicker] = useState<{
    symbol: string;
    locations: NavLocation[];
    coords: NavCoords;
    origin: NavPoint;
    originNavPath: string;
  } | null>(null);
  const [navPeek, setNavPeek] = useState<{
    symbol: string;
    loading: boolean;
    result: NavReferencesResult | null;
    coords: NavCoords;
    origin: NavPoint;
    originNavPath: string;
  } | null>(null);
  const [navNotice, setNavNotice] = useState<string | null>(null);

  const cancelPendingNav = useCallback(() => {
    navReqIdRef.current += 1;
    setNavPicker(null);
    setNavPeek(null);
  }, []);

  useEffect(
    () => () => {
      if (noticeTimerRef.current != null) window.clearTimeout(noticeTimerRef.current);
    },
    [],
  );

  const showNavNotice = useCallback((msg: string) => {
    if (noticeTimerRef.current != null) window.clearTimeout(noticeTimerRef.current);
    setNavNotice(msg);
    noticeTimerRef.current = window.setTimeout(() => {
      setNavNotice(null);
      noticeTimerRef.current = null;
    }, 1800);
  }, []);

  const syncNavState = useCallback(() => {
    const h = navHistRef.current;
    setNavState({ canBack: h.index > 0, canForward: h.index >= 0 && h.index < h.entries.length - 1 });
  }, []);

  const recordNavJump = useCallback(
    (from: NavPoint | null, to: NavPoint) => {
      const prev = navHistRef.current;
      const next = recordNavJumpState(prev, from, to);
      if (next === prev) return;
      navHistRef.current = next;
      syncNavState();
    },
    [syncNavState],
  );

  const pruneNavHistory = useCallback(
    (keep: (path: string) => boolean) => {
      const prev = navHistRef.current;
      if (prev.entries.length === 0) return;
      const next = pruneNavHistoryState(prev, keep);
      const unchanged =
        next.index === prev.index &&
        next.entries.length === prev.entries.length &&
        next.entries.every((e, i) => e === prev.entries[i]);
      if (unchanged) return;
      navHistRef.current = next;
      syncNavState();
    },
    [syncNavState],
  );

  useEffect(() => {
    navHistRef.current = { entries: [], index: -1 };
    syncNavState();
    cancelPendingNav();
  }, [hostId, cwd, syncNavState, cancelPendingNav]);

  const stepHistory = useCallback(
    (delta: -1 | 1) => {
      navStepChainRef.current = navStepChainRef.current.then(async () => {
        const avail = isPathAvailableRef?.current;
        if (avail && navHistRef.current.entries.some((e) => !avail(e.path))) {
          navHistRef.current = pruneNavHistoryState(navHistRef.current, avail);
          syncNavState();
        }
        const h = navHistRef.current;
        if (h.index < 0) return;
        const entriesSnapshot = h.entries;
        const prevIdx = h.index;
        const curFile = fileRef.current;
        const curWasPruned =
          !!curFile &&
          !!avail &&
          !avail(curFile.path) &&
          norm(h.entries[prevIdx].path) !== norm(curFile.path);
        const nextIdx = curWasPruned ? prevIdx : prevIdx + delta;
        if (nextIdx < 0 || nextIdx >= h.entries.length) return;
        let updatedPrev: NavPoint | null = null;
        if (
          curFile &&
          !isSideOrReviewNavPath(curFile.path) &&
          h.entries[prevIdx] &&
          norm(h.entries[prevIdx].path) === norm(curFile.path)
        ) {
          if (norm(curPosRef.current.path) === norm(curFile.path)) {
            updatedPrev = {
              ...h.entries[prevIdx],
              line: curPosRef.current.line,
              col: curPosRef.current.col,
              side: curPosRef.current.side,
            };
          }
        }
        const target = h.entries[nextIdx];
        const isSideTarget = isSideOrReviewNavPath(target.path);
        cancelPendingNav();
        navSteppingRef.current = true;
        let res: 'opened' | 'cancelled' | 'failed' = 'failed';
        try {
          res = await openFileInternalRef.current(
            target.path,
            isSideTarget ? false : !!target.diff,
            isSideTarget ? undefined : { line: target.line, col: target.col, side: target.side },
            { skipHistory: true, comparePath: isSideTarget ? undefined : target.comparePath },
          );
        } finally {
          navSteppingRef.current = false;
        }
        if (res === 'opened' && navHistRef.current.entries === entriesSnapshot && navHistRef.current.index === prevIdx) {
          if (updatedPrev) navHistRef.current.entries[prevIdx] = updatedPrev;
          navHistRef.current.index = nextIdx;
          syncNavState();
        }
      });
      return navStepChainRef.current;
    },
    [cancelPendingNav, syncNavState, fileRef, openFileInternalRef, isPathAvailableRef],
  );
  const stepHistoryRef = useRef(stepHistory);
  stepHistoryRef.current = stepHistory;

  const jumpToNavTarget = useCallback(
    (origin: NavPoint, originNavPath: string, targetAbsPath: string, line: number, col: number, len = 0) => {
      navStepChainRef.current = navStepChainRef.current.then(async () => {
        cancelPendingNav();
        navSteppingRef.current = true;
        const resolved = resolveCodeNavJump({
          origin,
          originNavPath,
          targetAbsPath,
          line,
          col,
          len,
          targetHasChange: hasChangeRef.current(targetAbsPath),
          targetIsDeleted: isDeletedRef.current(targetAbsPath),
        });
        let res: 'opened' | 'cancelled' | 'failed' = 'failed';
        try {
          res = await openFileInternalRef.current(
            resolved.openPath,
            resolved.diff,
            resolved.at,
            { skipHistory: true, comparePath: resolved.comparePath },
          );
        } finally {
          navSteppingRef.current = false;
        }
        if (res === 'opened') {
          const openedFile = fileRef.current;
          const openedPath = openedFile?.path ?? resolved.openPath;
          const openedDiff = isDiffTab(openedPath) || openedFile?.kind === 'commit' || !!resolved.comparePath;
          recordNavJump(origin, { ...resolved.destPoint, path: openedPath, diff: openedDiff });
        }
      });
    },
    [cancelPendingNav, recordNavJump, openFileInternalRef, fileRef, hasChangeRef, isDeletedRef],
  );

  const handleCodeNav = useCallback(
    async (
      trigger: NavTrigger,
      navPath: string,
      originPath: string,
      source: 'main' | 'second' | 'diff',
      originRev?: string,
      comparePath?: string,
    ) => {
      cancelPendingNav();
      const reqId = navReqIdRef.current;

      if (trigger.token.kind === 'url') {
        openUrl(trigger.token.text);
        return;
      }

      const expectedDiff = source === 'diff';
      const isOriginStillActive = () => {
        if (navReqIdRef.current !== reqId) return false;
        if (source === 'second') {
          return (
            norm(secondRef.current?.path ?? '') === norm(originPath) &&
            !isDiffTab(fileRef.current?.path) &&
            fileRef.current?.kind !== 'commit' &&
            !compareRef.current
          );
        }
        const curF = fileRef.current;
        if (!curF || norm(curF.path) !== norm(originPath)) return false;
        const curIsDiff = isDiffTab(curF.path) || curF.kind === 'commit' || !!compareRef.current;
        if (curIsDiff !== expectedDiff) return false;
        if (comparePath != null && norm(compareRef.current?.path ?? '') !== norm(comparePath)) return false;
        return true;
      };

      const workspaceRoot = root ?? cwd;
      const origin: NavPoint = {
        path: originPath,
        line: trigger.token.line,
        col: trigger.token.col,
        diff: expectedDiff,
        side: trigger.side,
        comparePath,
        rev: originRev,
      };
      const charSliceToUtf16 = (txt: string, charStart: number, charLen: number): [number, number] => {
        const chars = [...txt];
        const s = Math.max(0, Math.min(chars.length, charStart));
        const e = Math.max(s, Math.min(chars.length, s + Math.max(0, charLen)));
        return [chars.slice(0, s).join('').length, chars.slice(s, e).join('').length];
      };

      const runReferences = async (symbol: string) => {
        if (!isOriginStillActive()) return;
        setNavPeek({ symbol, loading: true, result: null, coords: trigger.coords, origin, originNavPath: navPath });
        try {
          let res: NavReferencesResult;
          try {
            res = await rpc<NavReferencesResult>(hostId, 'nav.references', {
              root: workspaceRoot,
              path: navPath,
              line: trigger.token.line,
              col: trigger.token.col,
              symbol,
              content: trigger.content,
              includeDeclaration: false,
              contextLines: 3,
              limit: 200,
            });
          } catch (e) {
            if (!isUnknownMethod(e)) throw e;
            // Fallback for older daemons using existing fs.grep
            const g = await rpc<{ hits: { path: string; line: number; col: number; len: number; offset: number; text: string; matches?: [number, number, string][] }[]; truncated: boolean; files: number }>(
              hostId,
              'fs.grep',
              { root: workspaceRoot, query: symbol, caseSensitive: true, wholeWord: true, regex: false, limit: 200 },
            );
            const hits: NavReferenceHit[] = [];
            for (const h of g.hits) {
              const cols = h.matches?.length ? h.matches.map((m) => [m[0] - h.offset, m[1]] as const) : [[h.col, h.len] as const];
              for (const [charCol, charLen] of cols) {
                const [c16, l16] = charSliceToUtf16(h.text, charCol, charLen);
                hits.push({
                  path: h.path,
                  absPath: join(workspaceRoot, h.path.split('/').join(sepOf(workspaceRoot))),
                  line: h.line,
                  col: c16,
                  len: l16,
                  text: h.text,
                  isDefinition: false,
                  contextStartLine: h.line,
                  context: [h.text],
                });
              }
            }
            res = {
              provider: 'grep-fallback',
              symbol,
              truncated: g.truncated,
              totalFiles: g.files,
              totalHits: hits.length,
              hits,
            };
          }
          if (!isOriginStillActive()) return;
          if (!res.hits.length) {
            setNavPeek(null);
            showNavNotice(tx('navNoReferences', { v: symbol }));
            return;
          }
          setNavPeek({ symbol, loading: false, result: res, coords: trigger.coords, origin, originNavPath: navPath });
        } catch (e) {
          if (!isOriginStillActive()) return;
          setNavPeek(null);
          errorToast(e);
        }
      };

      if (trigger.mode === 'references') {
        await runReferences(trigger.token.text);
        return;
      }

      try {
        let res: NavDefinitionResult;
        try {
          res = await rpc<NavDefinitionResult>(hostId, 'nav.definition', {
            root: workspaceRoot,
            path: navPath,
            line: trigger.token.line,
            col: trigger.token.col,
            symbol: trigger.token.kind === 'symbol' ? trigger.token.text : undefined,
            kind: trigger.token.kind,
            pathText: trigger.token.kind === 'path' ? trigger.token.text : undefined,
            container: trigger.token.container,
            content: trigger.content,
            limit: 30,
          });
        } catch (e) {
          if (!isUnknownMethod(e)) throw e;
          // Graceful fallback for older daemons: current-buffer outline/line scan or fs.search
          if (trigger.token.kind === 'path') {
            const cleaned = trigger.token.text.replace(/^mod:/, '').replace(/:\d+(?::\d+)?$/, '');
            const base = cleaned.slice(cleaned.lastIndexOf('/') + 1);
            const found = await rpc<{ path: string; isDir: boolean }[]>(hostId, 'fs.search', { root: workspaceRoot, query: base, limit: 15 });
            const locs: NavLocation[] = found
              .filter((x) => !x.isDir)
              .map((x) => ({
                path: x.path,
                absPath: join(workspaceRoot, x.path.split('/').join(sepOf(workspaceRoot))),
                line: 1,
                col: 0,
                len: 0,
                kind: 'file',
                symbol: base,
                preview: x.path,
                score: 500,
                source: 'path',
              }));
            res = { provider: 'fallback', kind: 'path', query: trigger.token.text, atDefinition: false, locations: locs };
          } else {
            const sym = trigger.token.text;
            const syms = outline(baseName(navPath), trigger.content).filter(
              (s) => s.name === sym || s.name.endsWith(`.${sym}`) || s.name.endsWith(`:${sym}`),
            );
            const atDef = syms.some((s) => s.line === trigger.token.line);
            const locs: NavLocation[] = syms
              .filter((s) => !(atDef && s.line === trigger.token.line))
              .map((s) => ({
                path: rel(navPath),
                absPath: navPath,
                line: s.line,
                col: 0,
                len: s.name.length,
                kind: s.kind,
                symbol: s.name,
                preview: trigger.content.split('\n')[s.line - 1]?.trim() ?? s.name,
                score: 900,
                source: 'same-file',
              }));
            res = { provider: 'fallback', kind: 'symbol', query: trigger.token.text, atDefinition: atDef, locations: locs };
          }
        }
        if (!isOriginStillActive()) return;

        if (res.atDefinition) {
          if ((trigger.mode === 'click' || res.locations.length === 0) && trigger.token.kind === 'symbol') {
            await runReferences(trigger.token.text);
            return;
          }
          if (res.locations.length === 1) {
            const loc = res.locations[0];
            jumpToNavTarget(origin, navPath, loc.absPath, loc.line, loc.col, loc.len);
            return;
          }
          if (res.locations.length > 1) {
            setNavPicker({ symbol: trigger.token.text, locations: res.locations, coords: trigger.coords, origin, originNavPath: navPath });
            return;
          }
        }

        if (res.locations.length === 0) {
          showNavNotice(
            trigger.token.kind === 'path'
              ? tx('navPathNotFound', { v: trigger.token.text })
              : tx('navDefNotFound', { v: trigger.token.text }),
          );
          return;
        }

        const first = res.locations[0];
        const secondLoc = res.locations[1];
        const highConfidenceSingle =
          res.locations.length === 1 ||
          first.source === 'import' ||
          first.source === 'local' ||
          (first.score >= 900 && (!secondLoc || first.score - secondLoc.score >= 120));
        if (highConfidenceSingle) {
          jumpToNavTarget(origin, navPath, first.absPath, first.line, first.col, first.len);
          return;
        }

        setNavPicker({ symbol: trigger.token.text, locations: res.locations, coords: trigger.coords, origin, originNavPath: navPath });
      } catch (e) {
        if (!isOriginStillActive()) return;
        errorToast(e);
      }
    },
    [hostId, root, cwd, rel, fileRef, secondRef, compareRef, cancelPendingNav, jumpToNavTarget, showNavNotice],
  );

  return {
    navHistRef,
    navState,
    curPosRef,
    navSteppingRef,
    navPicker,
    setNavPicker,
    navPeek,
    setNavPeek,
    navNotice,
    showNavNotice,
    cancelPendingNav,
    syncNavState,
    recordNavJump,
    pruneNavHistory,
    stepHistory,
    stepHistoryRef,
    jumpToNavTarget,
    handleCodeNav,
  };
}
