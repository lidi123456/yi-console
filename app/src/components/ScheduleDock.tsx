import { useEffect, useState } from 'react';
import { getT, useLang } from '../i18n';
import { fmtAt, fmtLeft } from '../limit';
import { isUnknownMethod } from '../rpcError';
import {
  errorToast,
  getHostClockOffset,
  isSchedulesUnsupported,
  markSchedulesUnsupported,
  onSchedulesUpdated,
  toast,
} from '../store';
import { parseCronSummary } from '../scheduleMessage';
import { rpc } from '../transport';
import {
  isScheduleEligibleSession,
  type SessionInfo,
  type SessionSchedule,
  type SessionScheduleRun,
} from '../types';
import { Icon } from './Icon';
import { askConfirm } from './Overlay';
import { requestScheduleModal } from './ScheduleModal';

const t = getT('schedule');

function formatHostIsoShort(iso?: string, fallbackMs?: number): string {
  if (iso) {
    const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}:\d{2})/.exec(iso.trim());
    if (m) {
      const now = new Date();
      const today = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}-${String(now.getDate()).padStart(2, '0')}`;
      return `${m[1]}-${m[2]}-${m[3]}` === today ? m[4] : `${Number(m[2])}/${Number(m[3])} ${m[4]}`;
    }
  }
  return fallbackMs ? fmtAt(fallbackMs) : '-';
}

function formatCronCadence(expr?: string): string | null {
  const s = parseCronSummary(expr);
  if (!s) return null;
  switch (s.kind) {
    case 'everyMinute':
      return t('cronEveryMinute');
    case 'everyNMinutes':
      return t('cronEveryNMinutes', { n: s.n });
    case 'hourly':
      return s.onTheHour ? t('cronHourly') : t('cronHourlyAt', { minute: s.minute });
    case 'everyNHours':
      return s.onTheHour
        ? t('cronEveryNHours', { n: s.n })
        : t('cronEveryNHoursAt', { n: s.n, minute: s.minute });
    case 'daily':
      return t('cronDaily', { time: s.time });
    case 'weekdays':
      return t('cronWeekdays', { time: s.time });
    case 'weekends':
      return t('cronWeekends', { time: s.time });
    case 'weekly': {
      const day =
        s.weekday === 0
          ? t('weekday0')
          : s.weekday === 1
            ? t('weekday1')
            : s.weekday === 2
              ? t('weekday2')
              : s.weekday === 3
                ? t('weekday3')
                : s.weekday === 4
                  ? t('weekday4')
                  : s.weekday === 5
                    ? t('weekday5')
                    : t('weekday6');
      return t('cronWeekly', { day, time: s.time });
    }
    case 'monthly':
      return t('cronMonthly', { day: s.day, time: s.time });
  }
}

function statusBadge(s: SessionSchedule): { cls: string; text: string } {
  if (s.enabled) return { cls: 'sched-pill ok', text: t('statusActive') };
  switch (s.pausedReason) {
    case 'completed':
      return { cls: 'sched-pill muted', text: t('statusCompleted') };
    case 'missed':
      return { cls: 'sched-pill warn', text: t('statusMissed') };
    case 'skipped':
      return { cls: 'sched-pill warn', text: t('statusSkipped') };
    case 'expired':
      return { cls: 'sched-pill muted', text: t('statusExpired') };
    case 'consecutive_errors':
    case 'failed':
      return { cls: 'sched-pill err', text: t('statusError') };
    case 'adopted_by_bot':
      return { cls: 'sched-pill muted', text: t('statusAdoptedByBot') };
    default:
      return { cls: 'sched-pill muted', text: t('statusPaused') };
  }
}

function runStatusLabel(status: string): string {
  switch (status) {
    case 'sent':
      return t('runSent');
    case 'queued':
      return t('runQueued');
    case 'skipped':
      return t('runSkipped');
    case 'missed':
      return t('runMissed');
    case 'failed':
      return t('runFailed');
    default:
      return status;
  }
}

function runReasonLabel(reason?: string): string {
  if (!reason) return '';
  switch (reason) {
    case 'session_busy':
      return t('reasonSessionBusy');
    case 'already_queued':
      return t('reasonAlreadyQueued');
    case 'rate_limited':
      return t('reasonRateLimited');
    case 'terminal_mode':
      return t('reasonTerminalMode');
    case 'busy_transition':
      return t('reasonBusyTransition');
    case 'adopted_by_bot':
      return t('reasonAdoptedByBot');
    case 'misfire_window_exceeded':
      return t('reasonMisfire');
    default:
      return reason;
  }
}

/**
 * Compact sheet above the Composer showing this session's daemon-hosted scheduled tasks.
 * Hidden when the session has 0 schedules; expands in place for full pause/run/edit/history/delete controls.
 */
export function ScheduleDock({
  hostId,
  info,
  connected,
}: {
  hostId: string;
  info: SessionInfo;
  connected: boolean;
}) {
  useLang();
  const eligible = isScheduleEligibleSession(info);
  const [schedules, setSchedules] = useState<SessionSchedule[]>([]);
  const [expanded, setExpanded] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [runsFor, setRunsFor] = useState<string | null>(null);
  const [runsList, setRunsList] = useState<SessionScheduleRun[]>([]);
  const [runsLoading, setRunsLoading] = useState(false);
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    setExpanded(false);
    setRunsFor(null);
    setRunsList([]);
    setSchedules([]);
  }, [hostId, info.id]);

  useEffect(() => {
    if (!eligible || !connected || isSchedulesUnsupported(hostId)) return;
    if (info.scheduleCount === 0) {
      setSchedules([]);
      return;
    }
    let alive = true;
    rpc<SessionSchedule[]>(hostId, 'session.schedules.list', { sessionId: info.id })
      .then((list) => {
        if (alive && Array.isArray(list)) setSchedules(list);
      })
      .catch((e) => {
        if (isUnknownMethod(e)) markSchedulesUnsupported(hostId);
      });
    return () => {
      alive = false;
    };
  }, [hostId, info.id, info.scheduleCount, info.activeScheduleCount, eligible, connected]);

  useEffect(() => {
    if (!eligible) return;
    return onSchedulesUpdated((h, sid, list) => {
      if (h === hostId && sid === info.id) {
        setSchedules(list);
      }
    });
  }, [hostId, info.id, eligible]);

  const activeList = schedules.filter((s) => s.enabled);
  const soonest = activeList
    .filter((s) => typeof s.nextRunAt === 'number')
    .sort((a, b) => (a.nextRunAt ?? 0) - (b.nextRunAt ?? 0))[0];

  const hostClockOffset = getHostClockOffset(hostId) ?? 0;
  const hostNow = now + hostClockOffset;

  useEffect(() => {
    if (!soonest?.nextRunAt) return;
    setNow(Date.now());
    const delta = soonest.nextRunAt - (Date.now() + (getHostClockOffset(hostId) ?? 0));
    const intervalMs = delta > 0 && delta < 120_000 ? 1000 : 15_000;
    const timer = window.setInterval(() => setNow(Date.now()), intervalMs);
    return () => window.clearInterval(timer);
  }, [hostId, soonest?.nextRunAt]);

  if (!eligible || schedules.length === 0) return null;

  const toggleEnabled = async (s: SessionSchedule) => {
    setBusyId(s.id);
    try {
      await rpc(hostId, 'session.schedules.update', { id: s.id, enabled: !s.enabled });
      toast(s.enabled ? t('pausedToast') : t('resumedToast'), 'info');
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyId(null);
    }
  };

  const runNow = async (s: SessionSchedule) => {
    setBusyId(s.id);
    try {
      const run = await rpc<SessionScheduleRun>(hostId, 'session.schedules.runNow', { id: s.id });
      if (run.status === 'sent') toast(t('runNowSentToast', { name: s.name }), 'info');
      else if (run.status === 'queued') toast(t('runNowQueuedToast', { name: s.name }), 'info');
      else if (run.status === 'skipped') toast(t('runNowSkippedToast', { reason: runReasonLabel(run.reason) }), 'info');
      else toast(t('runNowFailedToast', { reason: run.reason || '' }), 'error');
      if (runsFor === s.id) {
        void loadRuns(s.id);
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyId(null);
    }
  };

  const remove = async (s: SessionSchedule) => {
    const ok = await askConfirm({
      title: t('deleteConfirmTitle'),
      message: t('deleteConfirmMsg', { name: s.name }),
      okText: t('deleteBtn'),
      danger: true,
    });
    if (!ok) return;
    setBusyId(s.id);
    try {
      await rpc(hostId, 'session.schedules.delete', { id: s.id });
      if (runsFor === s.id) {
        setRunsFor(null);
        setRunsList([]);
      }
      toast(t('deletedToast'), 'info');
    } catch (e) {
      errorToast(e);
    } finally {
      setBusyId(null);
    }
  };

  const loadRuns = async (scheduleId: string) => {
    setRunsLoading(true);
    try {
      const list = await rpc<SessionScheduleRun[]>(hostId, 'session.schedules.runs', { id: scheduleId, limit: 15 });
      setRunsList(Array.isArray(list) ? list : []);
    } catch (e) {
      errorToast(e);
    } finally {
      setRunsLoading(false);
    }
  };

  const toggleRuns = (scheduleId: string) => {
    if (runsFor === scheduleId) {
      setRunsFor(null);
      setRunsList([]);
      return;
    }
    setRunsFor(scheduleId);
    void loadRuns(scheduleId);
  };

  const summaryTitle =
    activeList.length > 0
      ? t('dockSummaryActive', { active: activeList.length, total: schedules.length })
      : t('dockSummaryPaused', { total: schedules.length });

  const nextSub = soonest?.nextRunAt
    ? t('dockNextRun', {
        at: formatHostIsoShort(soonest.nextRunAtIso, soonest.nextRunAt),
        left: fmtLeft(soonest.nextRunAt - hostNow),
      })
    : undefined;

  return (
    <div className={`sched-dock${expanded ? ' expanded' : ''}`} role="region" aria-label={t('dockAriaLabel')}>
      <div className="sched-dock-bar">
        <button
          type="button"
          className="sched-dock-toggle"
          aria-expanded={expanded}
          onClick={() => setExpanded((v) => !v)}
        >
          <Icon name="clock" size={14} />
          <span className="sched-dock-title">{summaryTitle}</span>
          {nextSub && <span className="sched-dock-sub hide-mobile">{nextSub}</span>}
          <span className="sched-dock-chev" aria-hidden="true">
            <Icon name="chevron" size={12} />
          </span>
        </button>
        <button
          type="button"
          className="btn small"
          disabled={!connected}
          title={t('addSchedule')}
          onClick={() => requestScheduleModal({ hostId, sessionId: info.id })}
        >
          <Icon name="plus" size={12} />
          <span className="hide-mobile">{t('addShort')}</span>
        </button>
      </div>

      {expanded && (
        <div className="sched-dock-list">
          {schedules.map((s) => {
            const st = statusBadge(s);
            const isBusy = busyId === s.id;
            const isMissed = !s.enabled && s.pausedReason === 'missed';
            const canToggle = s.enabled || (s.kind === 'cron' && s.pausedReason !== 'expired');
            const runsShown = runsFor === s.id;
            const cronDesc = s.kind === 'cron' ? formatCronCadence(s.cronExpr) : null;
            return (
              <div key={s.id} className={`sched-item${s.enabled ? '' : ' is-paused'}`}>
                <div className="sched-item-top">
                  <div className="sched-item-meta">
                    <span className={st.cls}>{st.text}</span>
                    <strong className="sched-item-name truncate" title={s.name}>
                      {s.name}
                    </strong>
                    {s.kind === 'cron' ? (
                      <>
                        {cronDesc && <span className="sched-cadence small">{cronDesc}</span>}
                        <code className="sched-expr">{s.cronExpr}</code>
                      </>
                    ) : (
                      <code className="sched-expr">{t('kindOnce')}</code>
                    )}
                    {s.enabled && s.nextRunAt && (
                      <span className="muted small sched-next">
                        {t('itemNext', {
                          at: formatHostIsoShort(s.nextRunAtIso, s.nextRunAt),
                          left: fmtLeft(s.nextRunAt - hostNow),
                        })}
                      </span>
                    )}
                    <span className="muted small">
                      {s.maxRuns
                        ? t('runCountCapped', { count: s.runCount, max: s.maxRuns })
                        : t('runCount', { count: s.runCount })}
                    </span>
                  </div>
                  <div className="sched-item-acts">
                    <button
                      type="button"
                      className={`btn small${isMissed ? ' primary' : ''}`}
                      disabled={!connected || isBusy}
                      title={isMissed ? t('runMissedTitle') : t('runNowTitle')}
                      onClick={() => void runNow(s)}
                    >
                      <Icon name="play" size={11} />
                      <span>{isMissed ? t('runMissedBtn') : t('runNowBtn')}</span>
                    </button>
                    {canToggle && (
                      <button
                        type="button"
                        className="icon-btn"
                        disabled={!connected || isBusy}
                        title={s.enabled ? t('pauseBtn') : t('resumeBtn')}
                        aria-label={s.enabled ? t('pauseBtn') : t('resumeBtn')}
                        onClick={() => void toggleEnabled(s)}
                      >
                        <Icon name={s.enabled ? 'pause' : 'play'} size={13} />
                      </button>
                    )}
                    <button
                      type="button"
                      className={`icon-btn${runsShown ? ' active' : ''}`}
                      disabled={!connected || isBusy}
                      title={t('historyBtn')}
                      aria-label={t('historyBtn')}
                      onClick={() => toggleRuns(s.id)}
                    >
                      <Icon name="history" size={13} />
                    </button>
                    <button
                      type="button"
                      className="icon-btn"
                      disabled={!connected || isBusy}
                      title={t('editBtn')}
                      aria-label={t('editBtn')}
                      onClick={() => requestScheduleModal({ hostId, sessionId: info.id, schedule: s })}
                    >
                      <Icon name="edit" size={13} />
                    </button>
                    <button
                      type="button"
                      className="icon-btn"
                      disabled={!connected || isBusy}
                      title={t('deleteBtn')}
                      aria-label={t('deleteBtn')}
                      onClick={() => void remove(s)}
                    >
                      <Icon name="trash" size={13} />
                    </button>
                  </div>
                </div>
                <div className="sched-item-prompt muted small truncate" title={s.prompt}>
                  {s.prompt}
                </div>
                {s.lastError && (
                  <div className="sched-item-err small">
                    <Icon name="alert" size={12} />
                    <span className="truncate" title={s.lastError}>
                      {s.lastError}
                    </span>
                  </div>
                )}
                {runsShown && (
                  <div className="sched-runs">
                    {runsLoading ? (
                      <div className="muted small">{t('loadingRuns')}</div>
                    ) : runsList.length === 0 ? (
                      <div className="muted small">{t('noRunsYet')}</div>
                    ) : (
                      runsList.map((r) => (
                        <div key={r.id} className="sched-run-row small">
                          <span className={`sched-run-status st-${r.status}`}>{runStatusLabel(r.status)}</span>
                          <span className="mono muted">{fmtAt(r.triggeredAt)}</span>
                          {r.manual && <span className="sched-pill muted">{t('manualTag')}</span>}
                          {r.reason && (
                            <span className="muted truncate" title={r.reason}>
                              {runReasonLabel(r.reason)}
                            </span>
                          )}
                        </div>
                      ))
                    )}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
