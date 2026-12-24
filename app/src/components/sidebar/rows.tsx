import { getT } from '../../i18n';
import { navigate, useStore } from '../../store';
import { HighlightText } from '../../sessionContentSearch';
import {
  resolveSessionBadge,
  sessionProjectDir,
  type SessionInfo,
  type SessionSearchHit,
} from '../../types';
import { basename, clock } from '../../util';
import { openMenu, type MenuItem } from '../Overlay';
import { isLocalBrowserHost, resolveBrowserEngine } from '../../browserEngine';
import { NATIVE_WEB } from '../NativeWeb';
import { renameSession, sessionMenu } from '../SessionActions';
import { sideChatTitle } from '../../sideChat';
import { Icon, StatusSpinner, ToolBadge } from '../Icon';
import { unseenTurn } from '../../overview';
import { isTerminalLiveSession, resolveMainStatus, sessionStatusClass } from '../../sidebarStatus';
import {
  pin,
  shortAgo,
  sideStatusLabel,
  statusText,
  summarizeActiveSides,
  type RowDragBind,
} from './helpers';

const tx = getT('sidebar');

export interface SessionRowProps {
  hostId: string;
  s: SessionInfo;
  active: boolean;
  showDir?: boolean;
  hideWorktreeSub?: boolean;
  sides?: SessionInfo[];
  now: number;
  drag?: RowDragBind;
  reorderItems?: MenuItem[];
  onSelectMultiple?: () => void;
  highlightQuery?: string;
}

export function SessionRow({
  hostId,
  s,
  active,
  showDir,
  hideWorktreeSub,
  sides,
  now,
  drag,
  reorderItems,
  onSelectMultiple,
  highlightQuery,
}: SessionRowProps) {
  const cls = sessionStatusClass(s);
  const hostKind = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.config.kind);
  const hostAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const acpAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const badge = resolveSessionBadge(s, hostAgents, acpAgents);
  const browserEngine =
    s.tool === 'browser' && s.browser
      ? resolveBrowserEngine(
          NATIVE_WEB,
          isLocalBrowserHost(hostKind ? { config: { kind: hostKind } } : undefined, hostId),
          s.browser.engine,
        )
      : null;
  const wt = s.worktree;
  const showWtLine = !!wt && !hideWorktreeSub;
  const wtBranch = wt ? wt.branch.replace(/^yi\//, '') : '';
  const termLive = isTerminalLiveSession(s);
  const main = resolveMainStatus(s, { unseen: unseenTurn(hostId, s), active });
  const unread = main.kind === 'unread';
  const side = summarizeActiveSides(hostId, sides, now);

  const mainStatus =
    main.kind === 'attn-count' ? (
      <span className="pill pill-attn">{main.count}</span>
    ) : main.kind === 'busy' ? (
      <StatusSpinner size={13} />
    ) : main.kind === 'attn' || main.kind === 'err' || main.kind === 'unread' ? (
      <span className={`sdot sdot-${main.kind}`} />
    ) : main.kind === 'wait' ? (
      <span className="row-time row-wait">
        <Icon name="clock" size={11} />
        {clock(main.at)}
      </span>
    ) : main.kind === 'paused' ? (
      <span className="row-time row-wait row-paused">
        <Icon name="pause" size={11} />
        {tx('autoResumePausedShort')}
      </span>
    ) : null;

  const sideStatus =
    side.pending > 0 ? (
      <span className="pill pill-attn pill-side">{side.pending}</span>
    ) : side.cls === 'busy' ? (
      <span className="side-spin-halo">
        <StatusSpinner size={11} />
      </span>
    ) : side.cls === 'attn' || side.cls === 'err' || side.cls === 'unread' ? (
      <span className={`sdot sdot-${side.cls} sdot-side`} />
    ) : side.cls === 'wait' && side.waitAt ? (
      <span className="row-time row-wait row-wait-side">
        <Icon name="clock" size={11} />
        {clock(side.waitAt)}
      </span>
    ) : null;

  const sideTip = side.active
    .map(({ s: sc, kind }) =>
      sc.review
        ? tx('reviewSideTooltipLine', { title: sideChatTitle(sc), status: sideStatusLabel(sc, kind) })
        : tx('sideChatTooltipLine', { title: sideChatTitle(sc), status: sideStatusLabel(sc, kind) }),
    )
    .join('\n');

  const mainLine = (
    <>
      <span className="row-badge">
        <ToolBadge tool={badge.tool} size={16} label={badge.label} color={badge.color} />
        {s.mode === 'terminal' && s.tool !== 'shell' && (
          <span className={`row-badge-term ${termLive ? 'is-live' : ''}`}>
            <Icon name="terminal" size={9} />
          </span>
        )}
        {s.tool === 'shell' && termLive && <span className="row-badge-live" aria-hidden="true" />}
      </span>
      <span className="session-title">
        {s.tool === 'browser' && s.browser && (
          <span className={`bs-dot bs-bg-${s.browser.color || 'blue'}`} aria-hidden="true" />
        )}
        {highlightQuery ? <HighlightText text={s.title || tx('newSession')} query={highlightQuery} /> : s.title || tx('newSession')}
        {showDir && (
          <span className="row-dir">
            {' '}
            · {s.tool === 'browser' ? s.browser?.profileName || '' : basename(sessionProjectDir(s))}
          </span>
        )}
      </span>
      <span className="row-end">
        {(s.activeScheduleCount ?? 0) > 0 && (
          <span
            className="row-sched"
            title={tx('activeSchedulesTooltip', { count: s.activeScheduleCount! })}
            aria-label={tx('activeSchedulesTooltip', { count: s.activeScheduleCount! })}
          >
            <Icon name="clock" size={11} />
          </span>
        )}
        {(s.queued?.length ?? 0) > 0 && (
          <span className="row-queued" title={tx('queuedMessages')}>
            +{s.queued!.length}
          </span>
        )}
        {mainStatus}
        {sideStatus}
        {!mainStatus && !sideStatus && <span className="row-time">{shortAgo(s.updatedAt)}</span>}
      </span>
    </>
  );

  const mainStateLabel =
    s.tool === 'files'
      ? tx('files')
      : s.restartInterrupted
        ? tx('interruptedByRestart')
        : s.autoResume
          ? tx('usageLimitReachedContinuesAt', { v: clock(s.autoResume.at) })
          : s.autoResumePaused
            ? tx('autoResumePausedTooltip')
            : unread
              ? tx('completedUnread')
              : termLive
                ? tx('terminalActive')
                : statusText(cls);

  const rowTitle =
    s.tool === 'browser' && s.browser
      ? `${s.title || tx('newSession')}\n${s.browser.profileName} · ${browserEngine === 'cdp' ? 'Chrome (CDP)' : tx('nativeWebviewEngine')}${s.browser.tabs?.length ? ` · ${tx('tabsCount', { count: s.browser.tabs.length })}` : ''}${sideTip ? `\n${sideTip}` : ''}`
      : `${s.title || tx('newSession')}\n${s.cwd}\n${mainStateLabel}${(s.activeScheduleCount ?? 0) > 0 ? `\n${tx('activeSchedulesTooltip', { count: s.activeScheduleCount! })}` : ''}${s.mode === 'terminal' ? tx('terminalMode') : ''}${s.mode === 'terminal' && cls !== 'off' && cls !== 'err' ? tx('notStoppedAutomaticallyStopThe') : ''}${sideTip ? `\n${sideTip}` : ''}`;

  const menuOpts =
    reorderItems?.length || onSelectMultiple
      ? {
          ...(reorderItems?.length ? { reorderItems } : {}),
          ...(onSelectMultiple ? { onSelectMultiple } : {}),
        }
      : undefined;
  const wrapClass = [
    'session-row-wrap',
    active ? 'active' : '',
    showWtLine ? 'has-wt' : '',
    drag?.dragging ? 'is-dragging' : '',
    drag?.dropPos === 'before' ? 'is-drop-before' : '',
    drag?.dropPos === 'after' ? 'is-drop-after' : '',
  ]
    .filter(Boolean)
    .join(' ');

  return (
    <div
      className={wrapClass}
      onDragOver={drag?.onDragOver}
      onDragLeave={drag?.onDragLeave}
      onDrop={drag?.onDrop}
    >
      <div
        role="button"
        tabIndex={0}
        className={`session-row s-${cls} ${active ? 'active' : ''} ${unread ? 'is-unread' : ''} ${showWtLine ? 'row-wt' : ''}`}
        draggable={drag?.draggable || undefined}
        onDragStart={drag?.onDragStart}
        onDragEnd={drag?.onDragEnd}
        onClick={() => {
          if (drag?.shouldSuppressClick?.()) return;
          navigate({ kind: 'session', hostId, sessionId: s.id });
        }}
        onContextMenu={(e) => openMenu(e, sessionMenu(hostId, s, menuOpts))}
        onKeyDown={(e) => {
          if (e.key === 'F2') {
            e.preventDefault();
            renameSession(hostId, s);
          } else if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            navigate({ kind: 'session', hostId, sessionId: s.id });
          }
        }}
        title={rowTitle}
      >
        {showWtLine && wt ? (
          <>
            <span className="row-main">{mainLine}</span>
            <span className="row-wt-line">
              <span
                className={`row-wt-sub ${wt.temporaryBranch ? 'is-temp' : ''}`}
                title={`${wt.branch}${wt.temporaryBranch ? ` (${tx('worktreePendingRename')})` : ''} · ${s.cwd}`}
              >
                <Icon name="git-branch" size={10} />
                <span>{wtBranch}</span>
              </span>
            </span>
          </>
        ) : (
          mainLine
        )}
      </div>
      <div className="row-actions">
        <button
          className={`row-act ${s.pinned ? 'on' : ''}`}
          draggable={false}
          title={s.pinned ? tx('unpin') : tx('pin')}
          onClick={() => pin(hostId, s)}
        >
          <Icon name="pin" size={13} />
        </button>
        <button
          className="row-act"
          draggable={false}
          title={tx('more')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.left, clientY: r.bottom + 2 }, sessionMenu(hostId, s, menuOpts));
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
    </div>
  );
}

/** Plan B lower-section row for a session matched via user-message content inside a single host drawer. */
export function MessageMatchSessionRow({
  hostId,
  s,
  hit,
  query,
  active,
  sides,
  now,
  onSelectMultiple,
}: {
  hostId: string;
  s: SessionInfo;
  hit: SessionSearchHit;
  query: string;
  active: boolean;
  sides?: SessionInfo[];
  now: number;
  onSelectMultiple?: () => void;
}) {
  const cls = sessionStatusClass(s);
  const hostAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const acpAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const badge = resolveSessionBadge(s, hostAgents, acpAgents);
  const termLive = isTerminalLiveSession(s);
  const main = resolveMainStatus(s, { unseen: unseenTurn(hostId, s), active });
  const unread = main.kind === 'unread';
  const side = summarizeActiveSides(hostId, sides, now);
  const dirLabel = s.tool === 'browser' ? s.browser?.profileName || '' : basename(sessionProjectDir(s));
  const extraMatches = hit.matchCount > 1 ? hit.matchCount - 1 : 0;

  const mainStatus =
    main.kind === 'attn-count' ? (
      <span className="pill pill-attn">{main.count}</span>
    ) : main.kind === 'busy' ? (
      <StatusSpinner size={13} />
    ) : main.kind === 'attn' || main.kind === 'err' || main.kind === 'unread' ? (
      <span className={`sdot sdot-${main.kind}`} />
    ) : main.kind === 'wait' ? (
      <span className="row-time row-wait">
        <Icon name="clock" size={11} />
        {clock(main.at)}
      </span>
    ) : main.kind === 'paused' ? (
      <span className="row-time row-wait row-paused">
        <Icon name="pause" size={11} />
        {tx('autoResumePausedShort')}
      </span>
    ) : null;

  const sideStatus =
    side.pending > 0 ? (
      <span className="pill pill-attn pill-side">{side.pending}</span>
    ) : side.cls === 'busy' ? (
      <span className="side-spin-halo">
        <StatusSpinner size={11} />
      </span>
    ) : side.cls === 'attn' || side.cls === 'err' || side.cls === 'unread' ? (
      <span className={`sdot sdot-${side.cls} sdot-side`} />
    ) : side.cls === 'wait' && side.waitAt ? (
      <span className="row-time row-wait row-wait-side">
        <Icon name="clock" size={11} />
        {clock(side.waitAt)}
      </span>
    ) : null;

  const menuOpts = onSelectMultiple ? { onSelectMultiple } : undefined;
  const openTarget = () => navigate({ kind: 'session', hostId, sessionId: s.id, seq: hit.seq });

  return (
    <div className={`session-row-wrap has-match ${active ? 'active' : ''}`}>
      <div
        role="button"
        tabIndex={0}
        className={`session-row s-${cls} row-match ${active ? 'active' : ''} ${unread ? 'is-unread' : ''}`}
        onClick={openTarget}
        onContextMenu={(e) => openMenu(e, sessionMenu(hostId, s, menuOpts))}
        onKeyDown={(e) => {
          if (e.key === 'F2') {
            e.preventDefault();
            renameSession(hostId, s);
          } else if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            openTarget();
          }
        }}
        title={`${s.title || tx('newSession')}\n${s.cwd}\n${hit.snippet}`}
      >
        <span className="row-main">
          <span className="row-badge">
            <ToolBadge tool={badge.tool} size={16} label={badge.label} color={badge.color} />
            {s.mode === 'terminal' && s.tool !== 'shell' && (
              <span className={`row-badge-term ${termLive ? 'is-live' : ''}`}>
                <Icon name="terminal" size={9} />
              </span>
            )}
            {s.tool === 'shell' && termLive && <span className="row-badge-live" aria-hidden="true" />}
          </span>
          <span className="session-title">
            {s.title || tx('newSession')}
            {dirLabel && <span className="row-dir"> · {dirLabel}</span>}
          </span>
          <span className="row-end">
            {mainStatus}
            {sideStatus}
            {!mainStatus && !sideStatus && <span className="row-time">{shortAgo(hit.ts || s.updatedAt)}</span>}
          </span>
        </span>
        <span className="row-match-line">
          <span className="row-match-icon" aria-hidden="true">↳</span>
          <span className="row-match-text">
            <HighlightText text={hit.snippet} query={query} />
          </span>
          {extraMatches > 0 && (
            <span className="row-match-cnt" title={tx('matchCountTooltip', { count: hit.matchCount })}>
              +{extraMatches}
            </span>
          )}
        </span>
      </div>
      <div className="row-actions">
        <button
          className={`row-act ${s.pinned ? 'on' : ''}`}
          draggable={false}
          title={s.pinned ? tx('unpin') : tx('pin')}
          onClick={() => pin(hostId, s)}
        >
          <Icon name="pin" size={13} />
        </button>
        <button
          className="row-act"
          draggable={false}
          title={tx('more')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.left, clientY: r.bottom + 2 }, sessionMenu(hostId, s, menuOpts));
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
    </div>
  );
}

export function OldList({
  k,
  old,
  open,
  onToggle,
  showDir,
  hostId,
  isActive,
  sideByParent,
  now,
  makeRowDrag,
  makeRowReorderItems,
  onSelectMultipleFor,
  highlightQuery,
}: {
  k: string;
  old: SessionInfo[];
  open: boolean;
  onToggle: (k: string) => void;
  showDir?: boolean;
  hostId: string;
  isActive: (s: SessionInfo) => boolean;
  sideByParent: Map<string, SessionInfo[]>;
  now: number;
  makeRowDrag?: (s: SessionInfo) => RowDragBind | undefined;
  makeRowReorderItems?: (s: SessionInfo, idx: number) => MenuItem[] | undefined;
  onSelectMultipleFor?: (s: SessionInfo) => (() => void) | undefined;
  highlightQuery?: string;
}) {
  if (old.length === 0) return null;
  const rows = open ? old : old.filter(isActive);
  return (
    <>
      {rows.map((s, idx) => (
        <SessionRow
          key={s.id}
          hostId={hostId}
          s={s}
          active={isActive(s)}
          showDir={showDir}
          sides={sideByParent.get(s.id)}
          now={now}
          drag={open ? makeRowDrag?.(s) : undefined}
          reorderItems={open ? makeRowReorderItems?.(s, idx) : undefined}
          onSelectMultiple={onSelectMultipleFor?.(s)}
          highlightQuery={highlightQuery}
        />
      ))}
      <button
        className="old-toggle"
        title={open ? tx('hideSessionsIdleForA') : tx('moreSessionsIdleForA', { length: old.length })}
        onClick={() => onToggle(k)}
      >
        <span className={`old-toggle-icon ${open ? 'up' : ''}`}>
          <Icon name="chevron" size={12} />
        </span>
        {open ? tx('showLess') : tx('showMore', { length: old.length })}
      </button>
    </>
  );
}
