import { type DragEvent } from 'react';
import { getT } from '../../i18n';
import { rpc } from '../../transport';
import { errorToast, type HostEntry } from '../../store';
import { isHostSession, type SessionInfo } from '../../types';
import { clock, isMobile } from '../../util';
import { type MenuItem } from '../Overlay';
import { Icon, StatusSpinner } from '../Icon';
import { sideActiveStatus, unseenTurn } from '../../overview';
import {
  GROUP_SUMMARY_PRIO,
  isSessionUnread,
  type GroupSummaryKind,
  type SidebarSideKind,
} from '../../sidebarStatus';

const tx = getT('sidebar');

export const SIDE_DEFAULT = 248;
const SIDE_MIN = 228;
const SIDE_MAX = 480;
export const clampSide = (w: number) => Math.round(Math.max(SIDE_MIN, Math.min(SIDE_MAX, Number(w) || SIDE_DEFAULT)));

function hostStatusLabel(s?: string) {
  switch (s) {
    case 'connected':
      return tx('connected');
    case 'connecting':
      return tx('connecting');
    case 'error':
      return tx('connectionFailed');
    default:
      return tx('disconnected');
  }
}

export function hostMetaSubtitle(h: HostEntry): string {
  const st = h.status.status;
  if (st !== 'connected') return hostStatusLabel(st);
  if (h.config.kind === 'local') {
    return h.status.hello ? `${h.status.hello.os}/${h.status.hello.arch}` : tx('connected');
  }
  if (h.config.kind === 'ssh' && h.config.ssh?.host) {
    const user = h.config.ssh.user ? `${h.config.ssh.user}@` : '';
    return `ssh · ${user}${h.config.ssh.host}`;
  }
  if (h.config.kind === 'relay' || h.config.kind === 'proxy') {
    return h.status.hello ? `relay · ${h.status.hello.os}` : 'relay';
  }
  return hostStatusLabel(st);
}

export function statusText(cls: string) {
  switch (cls) {
    case 'attn':
      return tx('waitingForApproval');
    case 'busy':
      return tx('running');
    case 'err':
      return tx('error');
    case 'off':
      return tx('exited');
    default:
      return tx('activeWaitingForInput');
  }
}

export function pin(hostId: string, s: SessionInfo) {
  rpc(hostId, 'session.pin', { sessionId: s.id, pinned: !s.pinned }).catch(errorToast);
}

/** Time on the right of the sidebar: just now / 5 min / 3 h / yesterday / 4 days / 10/12 */
export function shortAgo(ms: number): string {
  if (!ms) return '';
  const d = (Date.now() - ms) / 1000;
  if (d < 60) return tx('now');
  if (d < 3600) return tx('shortMinutes', { n: Math.floor(d / 60) });
  if (d < 86400) return tx('shortHours', { n: Math.floor(d / 3600) });
  if (d < 2 * 86400) return tx('yesterday');
  if (d < 7 * 86400) return tx('shortDays', { n: Math.floor(d / 86400) });
  const t = new Date(ms);
  return `${t.getMonth() + 1}/${t.getDate()}`;
}

export interface SideSummary {
  cls: SidebarSideKind | null;
  pending: number;
  waitAt?: number;
  active: { s: SessionInfo; kind: SidebarSideKind }[];
}

function sideKindOf(hostId: string, s: SessionInfo, now: number): SidebarSideKind | null {
  const active = sideActiveStatus(s, now);
  if (active) return active;
  if (isSessionUnread(s, { unseen: unseenTurn(hostId, s), active: false })) return 'unread';
  return null;
}

export function summarizeActiveSides(hostId: string, sides: readonly SessionInfo[] | undefined, now: number): SideSummary {
  if (!sides?.length) return { cls: null, pending: 0, active: [] };
  const active: { s: SessionInfo; kind: SidebarSideKind }[] = [];
  let pending = 0;
  let waitAt: number | undefined;
  for (const s of sides) {
    const kind = sideKindOf(hostId, s, now);
    if (!kind) continue;
    active.push({ s, kind });
    pending += s.pendingPermissions;
    if (s.autoResume && (waitAt === undefined || s.autoResume.at < waitAt)) waitAt = s.autoResume.at;
  }
  if (!active.length) return { cls: null, pending: 0, active: [] };
  active.sort((a, b) => GROUP_SUMMARY_PRIO[a.kind] - GROUP_SUMMARY_PRIO[b.kind] || b.s.updatedAt - a.s.updatedAt);
  return { cls: active[0].kind, pending, waitAt, active };
}

export function sideStatusLabel(s: SessionInfo, kind: SidebarSideKind): string {
  switch (kind) {
    case 'attn':
      return s.pendingPermissions > 0 || s.status === 'waiting-permission'
        ? tx('waitingForApproval')
        : s.restartInterrupted
          ? tx('sideChatRestartInterrupted')
          : s.autoResumePaused
            ? tx('sideChatAutoResumePaused')
            : tx('waitingForApproval');
    case 'busy':
      return tx('running');
    case 'err':
      return tx('error');
    case 'wait':
      return tx('sideChatWaitingLimit', { v: clock(s.autoResume!.at) });
    case 'unread':
      return tx('completedUnread');
  }
}

function groupSummaryTitle(kind: GroupSummaryKind): string {
  switch (kind) {
    case 'attn':
      return tx('sessionWaitingForApproval');
    case 'busy':
      return tx('sessionRunning');
    case 'err':
      return tx('sessionError');
    case 'wait':
      return tx('sessionWaitingLimit');
    case 'unread':
      return tx('sessionUnread');
  }
}

export function GroupSummaryMark({ kind }: { kind: GroupSummaryKind }) {
  if (kind === 'busy') {
    return <StatusSpinner size={11} title={groupSummaryTitle(kind)} />;
  }
  if (kind === 'wait') {
    return (
      <span className="row-wait" title={groupSummaryTitle(kind)}>
        <Icon name="clock" size={11} />
      </span>
    );
  }
  return <span className={`sdot sdot-${kind}`} title={groupSummaryTitle(kind)} />;
}

export const SIDEBAR_DRAG_MIME = 'application/x-yi-sidebar-order';

export type SidebarDrag =
  | { kind: 'pinned'; id: string }
  | { kind: 'browsers'; id: string }
  | { kind: 'dir'; dirKey: string }
  | { kind: 'dir-item'; dirKey: string; key: string }
  | { kind: 'wt-member'; dirKey: string; wtKey: string; id: string }
  | { kind: 'old-item'; dirKey: string; id: string }
  | { kind: 'flat-recent'; id: string }
  | { kind: 'flat-old'; id: string };

export interface SidebarDropTarget {
  scopeKey: string;
  targetKey: string;
  position: 'before' | 'after';
}

export interface RowDragBind {
  draggable?: boolean;
  dragging?: boolean;
  dropPos?: 'before' | 'after' | null;
  onDragStart?: (e: DragEvent<HTMLDivElement>) => void;
  onDragOver?: (e: DragEvent<HTMLDivElement>) => void;
  onDragLeave?: (e: DragEvent<HTMLDivElement>) => void;
  onDrop?: (e: DragEvent<HTMLDivElement>) => void;
  onDragEnd?: () => void;
  shouldSuppressClick?: () => boolean;
}

function isTouchReorderUi(): boolean {
  if (typeof window === 'undefined') return false;
  return window.matchMedia('(pointer: coarse)').matches || isMobile();
}

export function buildTouchReorderItems(
  index: number,
  total: number,
  onMove: (dir: 'up' | 'down' | 'top') => void,
): MenuItem[] {
  if (!isTouchReorderUi() || total <= 1 || index < 0) return [];
  const items: MenuItem[] = [];
  if (index > 0) {
    items.push({ label: tx('moveToTop'), icon: 'arrowUp', run: () => onMove('top') });
    items.push({ label: tx('moveUp'), icon: 'up', run: () => onMove('up') });
  }
  if (index < total - 1) {
    items.push({ label: tx('moveDown'), icon: 'down', run: () => onMove('down') });
  }
  return items;
}

export const listed = isHostSession;
