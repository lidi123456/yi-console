import { useEffect, useMemo, useRef } from 'react';
import { getT, useLang } from '../i18n';
import { unseenTurn, useSeenVersion } from '../overview';
import {
  buildSideByParentMap,
  dirWorkspaceSessions,
  getProtectionReasons,
  hasActiveSideChats,
  isFoldedOldSession,
  isSessionBusy,
  selectDeletable,
  type BatchDeleteRule,
} from '../sessionBatchDelete';
import { isTerminalLiveSession, resolveMainStatus } from '../sidebarStatus';
import { useStore } from '../store';
import { normDirPath, sessionAcpAgent, type SessionInfo } from '../types';
import { basename, clock } from '../util';
import { openBatchDeleteModal } from './BatchDeleteModal';
import { Icon, StatusSpinner, ToolBadge } from './Icon';

const tx = getT('sidebar');

function shortAgo(ms: number): string {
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

function TriCheckbox({
  checked,
  indeterminate,
  onChange,
  ariaLabel,
}: {
  checked: boolean;
  indeterminate?: boolean;
  onChange: () => void;
  ariaLabel?: string;
}) {
  const ref = useRef<HTMLInputElement>(null);
  useEffect(() => {
    if (ref.current) ref.current.indeterminate = !!indeterminate;
  }, [indeterminate]);
  return (
    <input
      ref={ref}
      type="checkbox"
      className="batch-cb"
      checked={checked}
      aria-label={ariaLabel}
      onChange={onChange}
    />
  );
}

function BatchSessionRow({
  hostId,
  s,
  checked,
  active,
  hideWorktreeSub,
  onToggle,
}: {
  hostId: string;
  s: SessionInfo;
  checked: boolean;
  active: boolean;
  hideWorktreeSub?: boolean;
  onToggle: (id: string) => void;
}) {
  const acpAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const acpAgent = sessionAcpAgent(s, acpAgents);
  const wt = s.worktree;
  const showWtLine = !!wt && !hideWorktreeSub;
  const wtBranch = wt ? wt.branch.replace(/^yi\//, '') : '';
  const termLive = isTerminalLiveSession(s);
  const main = resolveMainStatus(s, { unseen: unseenTurn(hostId, s), active });

  const statusSlot =
    main.kind === 'attn-count' ? (
      <span className="pill pill-attn">{main.count}</span>
    ) : main.kind === 'busy' ? (
      <StatusSpinner size={12} />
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
    ) : (
      <span className="row-time">{shortAgo(s.updatedAt)}</span>
    );

  const mainLine = (
    <>
      <TriCheckbox checked={checked} onChange={() => onToggle(s.id)} />
      <span className="row-badge">
        <ToolBadge tool={s.agent ?? s.tool} size={15} label={acpAgent?.name || s.acpAgentName} color={acpAgent?.color} />
        {s.mode === 'terminal' && s.tool !== 'shell' && (
          <span className={`row-badge-term ${termLive ? 'is-live' : ''}`}>
            <Icon name="terminal" size={9} />
          </span>
        )}
        {s.tool === 'shell' && termLive && <span className="row-badge-live" aria-hidden="true" />}
      </span>
      <span className="session-title">{s.title || tx('newSession')}</span>
      <span className="row-end">
        {s.pinned && <span className="batch-pin-pill">{tx('pinned')}</span>}
        {statusSlot}
      </span>
    </>
  );

  return (
    <div className={`session-row-wrap ${showWtLine ? 'has-wt' : ''}`}>
      <label
        className={`session-row batch-row ${checked ? 'is-selected' : ''} ${showWtLine ? 'row-wt' : ''}`}
        title={s.title || tx('newSession')}
      >
        {showWtLine && wt ? (
          <>
            <span className="row-main">{mainLine}</span>
            <span className="row-wt-line batch-wt-line">
              <span className={`row-wt-sub ${wt.temporaryBranch ? 'is-temp' : ''}`}>
                <Icon name="git-branch" size={10} />
                <span>{wtBranch}</span>
              </span>
            </span>
          </>
        ) : (
          mainLine
        )}
      </label>
    </div>
  );
}

export function SidebarBatchPane({
  hostId,
  cwd,
  connected,
  sessions,
  staleDays,
  now,
  activeSessionId,
  selectedIds,
  activePreset,
  onSelectionChange,
  onExit,
}: {
  hostId: string;
  cwd: string;
  connected: boolean;
  sessions: readonly SessionInfo[];
  staleDays: number;
  now: number;
  activeSessionId: string | null;
  selectedIds: ReadonlySet<string>;
  activePreset: BatchDeleteRule | 'none' | '';
  onSelectionChange: (next: Set<string>, preset: BatchDeleteRule | 'none' | '') => void;
  onExit: () => void;
}) {
  useLang();
  const seenV = useSeenVersion();

  const ctx = useMemo(
    () => ({
      staleDays,
      now,
      isUnseen: (s: SessionInfo) => unseenTurn(hostId, s),
      activeSessionId,
    }),
    // seenV refreshes unseen checks
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [hostId, staleDays, now, activeSessionId, seenV],
  );

  const sideByParent = useMemo(() => buildSideByParentMap(sessions), [sessions]);
  const dirSessions = useMemo(() => dirWorkspaceSessions(sessions, cwd), [sessions, cwd]);

  const { exitedSel, foldedOldSel, allSel } = useMemo(
    () => ({
      exitedSel: selectDeletable(sessions, cwd, 'exited', ctx),
      foldedOldSel: staleDays > 0 ? selectDeletable(sessions, cwd, 'foldedOld', ctx) : null,
      allSel: selectDeletable(sessions, cwd, 'all', ctx),
    }),
    [sessions, cwd, staleDays, ctx],
  );

  const { pinnedList, recentList, oldList } = useMemo(() => {
    const pinnedList: SessionInfo[] = [];
    const recentList: SessionInfo[] = [];
    const oldList: SessionInfo[] = [];
    for (const s of dirSessions) {
      if (s.pinned) {
        pinnedList.push(s);
      } else if (
        isFoldedOldSession(s, {
          staleDays,
          now,
          unseen: ctx.isUnseen(s),
          hasActiveSide: hasActiveSideChats(sideByParent.get(s.id), { now, isUnseen: ctx.isUnseen }),
        })
      ) {
        oldList.push(s);
      } else {
        recentList.push(s);
      }
    }
    return { pinnedList, recentList, oldList };
  }, [dirSessions, staleDays, now, ctx, sideByParent]);

  const orderedAll = useMemo(() => [...pinnedList, ...recentList, ...oldList], [pinnedList, recentList, oldList]);
  const selectedList = useMemo(
    () => orderedAll.filter((s) => selectedIds.has(s.id)),
    [orderedAll, selectedIds],
  );
  const selectedBusyCount = useMemo(() => selectedList.filter((s) => isSessionBusy(s)).length, [selectedList]);
  const selectedPinnedCount = useMemo(() => selectedList.filter((s) => !!s.pinned).length, [selectedList]);

  const unselectedProtectedCount = useMemo(() => {
    let n = 0;
    for (const s of dirSessions) {
      if (selectedIds.has(s.id)) continue;
      const reasons = getProtectionReasons(s, {
        now,
        isUnseen: ctx.isUnseen,
        activeSessionId,
        sides: sideByParent.get(s.id),
      });
      if (reasons.length > 0) n++;
    }
    return n;
  }, [dirSessions, selectedIds, now, ctx, activeSessionId, sideByParent]);

  const toggleOne = (sid: string) => {
    const next = new Set(selectedIds);
    if (next.has(sid)) next.delete(sid);
    else next.add(sid);
    onSelectionChange(next, '');
  };

  const toggleGroup = (members: readonly SessionInfo[]) => {
    const allOn = members.every((m) => selectedIds.has(m.id));
    const next = new Set(selectedIds);
    for (const m of members) {
      if (allOn) next.delete(m.id);
      else next.add(m.id);
    }
    onSelectionChange(next, '');
  };

  const applyPreset = (rule: BatchDeleteRule | 'none') => {
    if (rule === 'none') {
      onSelectionChange(new Set(), 'none');
      return;
    }
    const sel = rule === 'exited' ? exitedSel : rule === 'foldedOld' ? foldedOldSel : allSel;
    onSelectionChange(new Set(sel?.defaultSelectedIds ?? []), rule);
  };

  const openConfirm = () => {
    if (!connected || selectedList.length === 0) return;
    openBatchDeleteModal({
      hostId,
      cwd,
      candidates: selectedList,
      defaultSelectedIds: selectedList.map((s) => s.id),
      protectedCount: unselectedProtectedCount,
      onComplete: (res) => {
        if (res.failedIds.length > 0) {
          onSelectionChange(new Set(res.failedIds), '');
        } else {
          onExit();
        }
      },
    });
  };

  const warnText =
    selectedBusyCount > 0 && selectedPinnedCount > 0
      ? tx('batchWarnBusyAndPinned', { busy: selectedBusyCount, pinned: selectedPinnedCount })
      : selectedBusyCount > 0
        ? tx('batchWarnBusyOnly', { busy: selectedBusyCount })
        : selectedPinnedCount > 0
          ? tx('batchWarnPinnedOnly', { pinned: selectedPinnedCount })
          : '';

  const renderRecentWithWorktrees = () => {
    const wtCounts = new Map<string, SessionInfo[]>();
    for (const s of recentList) {
      if (!s.worktree?.branch) continue;
      const wk = `${normDirPath(s.cwd)}::${s.worktree.branch}`;
      const arr = wtCounts.get(wk) ?? [];
      arr.push(s);
      wtCounts.set(wk, arr);
    }
    const renderedWt = new Set<string>();
    return recentList.map((s) => {
      const wk = s.worktree?.branch ? `${normDirPath(s.cwd)}::${s.worktree.branch}` : '';
      const members = wk ? wtCounts.get(wk) : undefined;
      if (!members || members.length < 2) {
        return (
          <BatchSessionRow
            key={s.id}
            hostId={hostId}
            s={s}
            checked={selectedIds.has(s.id)}
            active={activeSessionId === s.id}
            onToggle={toggleOne}
          />
        );
      }
      if (renderedWt.has(wk)) return null;
      renderedWt.add(wk);
      const checkedCount = members.filter((m) => selectedIds.has(m.id)).length;
      const allOn = checkedCount === members.length;
      const someOn = checkedCount > 0 && checkedCount < members.length;
      return (
        <div className="wt-group" key={`bwt-${wk}`}>
          <label className="wt-group-head batch-wt-head">
            <TriCheckbox
              checked={allOn}
              indeterminate={someOn}
              onChange={() => toggleGroup(members)}
              ariaLabel={s.worktree!.branch}
            />
            <Icon name="git-branch" size={11} />
            <span className="wt-group-branch truncate">{s.worktree!.branch}</span>
            <span className="wt-group-meta">
              <span className="wt-count-pill">
                {checkedCount}/{members.length}
              </span>
            </span>
          </label>
          <div className="wt-group-body">
            {members.map((m) => (
              <BatchSessionRow
                key={m.id}
                hostId={hostId}
                s={m}
                checked={selectedIds.has(m.id)}
                active={activeSessionId === m.id}
                hideWorktreeSub
                onToggle={toggleOne}
              />
            ))}
          </div>
        </div>
      );
    });
  };

  return (
    <>
      <div className="batch-head">
        <div className="batch-head-main">
          <Icon name="check-sq" size={14} />
          <span className="batch-head-title">{tx('batchSelectTitle')}</span>
          <span className="batch-cnt-pill">{tx('batchSelectedShort', { n: selectedList.length })}</span>
        </div>
        <button type="button" className="batch-done-btn" onClick={onExit}>
          {tx('batchDone')}
        </button>
      </div>

      <div className="batch-chips" role="toolbar" aria-label={tx('batchPresetsAria')}>
        <button
          type="button"
          className={`batch-chip ${activePreset === 'exited' ? 'active' : ''}`}
          disabled={exitedSel.defaultSelectedIds.length === 0}
          onClick={() => applyPreset('exited')}
        >
          {tx('batchPresetExited', { n: exitedSel.defaultSelectedIds.length })}
        </button>
        {foldedOldSel && (
          <button
            type="button"
            className={`batch-chip ${activePreset === 'foldedOld' ? 'active' : ''}`}
            disabled={foldedOldSel.defaultSelectedIds.length === 0}
            onClick={() => applyPreset('foldedOld')}
          >
            {tx('batchPresetFoldedOld', { n: foldedOldSel.defaultSelectedIds.length })}
          </button>
        )}
        <button
          type="button"
          className={`batch-chip ${activePreset === 'all' ? 'active' : ''}`}
          disabled={allSel.defaultSelectedIds.length === 0}
          onClick={() => applyPreset('all')}
        >
          {tx('batchPresetUnprotected', { n: allSel.defaultSelectedIds.length })}
        </button>
        <button
          type="button"
          className="batch-chip"
          disabled={selectedList.length === 0}
          onClick={() => applyPreset('none')}
        >
          {tx('batchPresetClear')}
        </button>
      </div>

      <div className="hosts-scroll">
        <div className="host-body">
          <div className="batch-dir-hd" title={cwd}>
            <Icon name="folder" size={12} />
            <span className="truncate">{basename(cwd) || cwd}</span>
            <span className="batch-dir-total">{dirSessions.length}</span>
          </div>

          {pinnedList.map((s) => (
            <BatchSessionRow
              key={s.id}
              hostId={hostId}
              s={s}
              checked={selectedIds.has(s.id)}
              active={activeSessionId === s.id}
              onToggle={toggleOne}
            />
          ))}

          {renderRecentWithWorktrees()}

          {oldList.length > 0 && (
            <>
              <div className="batch-old-sep">
                <span>{tx('batchOldDivider', { n: oldList.length })}</span>
              </div>
              {oldList.map((s) => (
                <BatchSessionRow
                  key={s.id}
                  hostId={hostId}
                  s={s}
                  checked={selectedIds.has(s.id)}
                  active={activeSessionId === s.id}
                  onToggle={toggleOne}
                />
              ))}
            </>
          )}
        </div>
      </div>

      <div className="batch-foot-bar">
        {warnText && <div className="batch-foot-warn">{warnText}</div>}
        <div className="batch-foot-row">
          <button type="button" className="btn small batch-cancel-btn" onClick={onExit}>
            {tx('batchCancel')}
          </button>
          <button
            type="button"
            className="btn small danger batch-del-btn"
            disabled={!connected || selectedList.length === 0}
            onClick={openConfirm}
          >
            <Icon name="trash" size={12} />
            <span>{tx('batchDeleteBtn', { n: selectedList.length })}</span>
          </button>
        </div>
      </div>
    </>
  );
}
