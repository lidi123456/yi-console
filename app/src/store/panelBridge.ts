import { filePanelOpenKey } from '../filePanelLayout';
import { lsSet } from '../util';
import { skey, state, type View } from './state';
import { sessionInfo } from './agents';

/** Which session a notification points at: clicking the system notification brings the window to front and opens it */
export type NotifyTarget = { hostId: string; sessionId: string; parentId?: string; sideChat?: boolean };

/** When the session page receives this, it opens the file panel and the panel opens the file left in pendingFiles */
export const OPEN_FILE = 'yi-console:open-file';
export interface OpenFileReq {
  path: string;
  line?: number;
  endLine?: number;
  diff?: boolean;
  noteAnchor?: string;
}
/** Same reason as pendingChanges: a closed panel mounts after the event and takes the queued requests then */
export const pendingFiles = new Map<string, OpenFileReq[]>();
export function takeOpenFiles(hostId: string, sessionId: string): OpenFileReq[] {
  const k = skey(hostId, sessionId);
  const list = pendingFiles.get(k) ?? [];
  pendingFiles.delete(k);
  return list;
}
export function takeOpenFile(hostId: string, sessionId: string): OpenFileReq | undefined {
  const k = skey(hostId, sessionId);
  const list = pendingFiles.get(k);
  if (!list?.length) return undefined;
  const next = list.shift();
  if (list.length === 0) pendingFiles.delete(k);
  return next;
}

/** Side chats and review tabs have no file panel of their own; they live inside the parent's panel, so file and
 *  "changes" requests from them go to the parent session (bottom terminals keep their own id) */
export function panelSessionId(hostId: string, sessionId: string): string {
  const info = sessionInfo(hostId, sessionId);
  const parentId = info?.parentId;
  if (!parentId || !(info?.sideChat || info?.review || (info?.mode === 'structured' && info.tool !== 'shell'))) return sessionId;
  return state.sessions[hostId]?.some((x) => x.id === parentId) ? parentId : sessionId;
}

function enqueueOpenFiles(hostId: string, targetId: string, reqs: OpenFileReq[]) {
  if (!reqs.length) return;
  const sessionId = panelSessionId(hostId, targetId);
  const k = skey(hostId, sessionId);
  lsSet(filePanelOpenKey(k), true);
  const q = pendingFiles.get(k) ?? [];
  for (const r of reqs) {
    const idx = q.findIndex((x) => x.path === r.path);
    if (idx >= 0) q.splice(idx, 1);
    q.push(r);
  }
  pendingFiles.set(k, q);
  setTimeout(() => window.dispatchEvent(new CustomEvent(OPEN_FILE, { detail: { hostId, sessionId } })), 0);
}

/** Open a file (a link or context pill in chat) in the session's file panel, optionally at a line/range or diff view */
export function openFileInPanel(
  hostId: string,
  sessionId: string,
  path: string,
  opts?: number | { line?: number; endLine?: number; diff?: boolean; noteAnchor?: string },
) {
  const req: OpenFileReq =
    typeof opts === 'number'
      ? { path, line: opts }
      : { path, line: opts?.line, endLine: opts?.endLine, diff: opts?.diff, noteAnchor: opts?.noteAnchor };
  enqueueOpenFiles(hostId, sessionId, [req]);
}

/** Open multiple files sequentially in the session's file panel (last one becomes active) */
export function openFilesInPanel(hostId: string, sessionId: string, paths: string[]) {
  const unique = [...new Set(paths.filter(Boolean))];
  if (!unique.length) return;
  enqueueOpenFiles(
    hostId,
    sessionId,
    unique.map((path) => ({ path })),
  );
}

export const OPEN_BROWSER_COPILOT = 'yi-console:open-browser-copilot';

export function openBrowserCopilot(hostId: string, sessionId: string, sideSessionId: string) {
  const k = skey(hostId, sessionId);
  lsSet(`bs-drawer-${k}`, 'copilot');
  lsSet(`bs-copilot-${k}`, sideSessionId);
  setTimeout(
    () => window.dispatchEvent(new CustomEvent(OPEN_BROWSER_COPILOT, { detail: { hostId, sessionId, sideSessionId } })),
    0,
  );
}

/** Resolve a hidden child session (side chat, review tab, bottom terminal) to its parent session + embedded panel opener */
export function resolveChildSession(
  hostId: string,
  sessionId: string,
  hint?: { parentId?: string; sideChat?: boolean },
): { view: Extract<View, { kind: 'session' }>; openPanel?: () => void } {
  const info = sessionInfo(hostId, sessionId);
  const parentId = info?.parentId ?? hint?.parentId;
  if (!parentId) return { view: { kind: 'session', hostId, sessionId } };
  const hostList = state.sessions[hostId];
  const parentInfo = hostList?.find((x) => x.id === parentId);
  if (hostList && !parentInfo) {
    return { view: { kind: 'session', hostId, sessionId } };
  }
  const isSide = info ? !!(info.sideChat || info.review) : !!hint?.sideChat;
  if (isSide) {
    if (parentInfo?.tool === 'browser' && !info?.review) {
      return {
        view: { kind: 'session', hostId, sessionId: parentId },
        openPanel: () => openBrowserCopilot(hostId, parentId, sessionId),
      };
    }
    return {
      view: { kind: 'session', hostId, sessionId: parentId },
      openPanel: () => openFileInPanel(hostId, parentId, `side:${sessionId}`),
    };
  }
  if ((info && info.mode === 'structured' && info.tool !== 'shell' && info.tool !== 'files' && info.tool !== 'browser') || (!info && hint?.parentId)) {
    return {
      view: { kind: 'session', hostId, sessionId: parentId },
      openPanel: () => openFileInPanel(hostId, parentId, `review:${sessionId}`),
    };
  }
  if (info && info.tool === 'shell') {
    return {
      view: { kind: 'session', hostId, sessionId: parentId },
      openPanel: () => {
        lsSet(`term-panel-${skey(hostId, parentId)}`, true);
        lsSet(`term-tab-${parentId}`, sessionId);
      },
    };
  }
  return { view: { kind: 'session', hostId, sessionId } };
}
