import { useEffect, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { fmtLeft } from '../limit';
import { isUnknownMethod, rpcErrorMessage } from '../rpcError';
import {
  errorToast,
  getHostClockOffset,
  isSchedulesUnsupported,
  markSchedulesUnsupported,
  sessionInfo,
  toast,
  useStore,
} from '../store';
import { rpc } from '../transport';
import {
  resolveSessionBadge,
  sessionToolLabel,
  type ScheduleOverlapPolicy,
  type SchedulePreviewResult,
  type SessionSchedule,
  type SessionScheduleKind,
} from '../types';
import { Icon, ToolBadge } from './Icon';

const t = getT('schedule');

export const OPEN_SCHEDULE_MODAL_EVENT = 'yi-open-schedule-modal';

export interface ScheduleModalRequest {
  hostId: string;
  sessionId: string;
  schedule?: SessionSchedule;
}

export function requestScheduleModal(req: ScheduleModalRequest) {
  window.dispatchEvent(new CustomEvent<ScheduleModalRequest>(OPEN_SCHEDULE_MODAL_EVENT, { detail: req }));
}

function formatHostIsoWall(iso: string): string {
  // "2026-12-23T09:00:00+08:00" -> "2026-12-23 09:00"
  const m = /^(\d{4}-\d{2}-\d{2})T(\d{2}:\d{2})/.exec(iso.trim());
  return m ? `${m[1]} ${m[2]}` : iso;
}

function toDatetimeLocalInput(ms: number, includeSeconds = false): string {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, '0');
  const base = `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
  return includeSeconds ? `${base}:${pad(d.getSeconds())}` : base;
}

function ScheduleDialog({
  hostId,
  sessionId,
  editing,
  onClose,
}: {
  hostId: string;
  sessionId: string;
  editing?: SessionSchedule;
  onClose: () => void;
}) {
  useLang();
  useBack(true, onClose);

  const info = sessionInfo(hostId, sessionId);
  const hostHello = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello);

  const [name, setName] = useState(editing?.name ?? '');
  const [prompt, setPrompt] = useState(editing?.prompt ?? '');
  const [kind, setKind] = useState<SessionScheduleKind>(editing?.kind ?? 'cron');
  const [cronExpr, setCronExpr] = useState(editing?.cronExpr ?? '0 9 * * 1-5');
  const [onceMode, setOnceMode] = useState<'delay' | 'at'>(editing?.kind === 'once' ? 'at' : 'delay');
  const [delayMinutes, setDelayMinutes] = useState('30');
  const [initialRunAtLocal] = useState(() => {
    const hostNow = Date.now() + (getHostClockOffset(hostId) ?? 0);
    const hasFutureOnce = editing?.kind === 'once' && editing.nextRunAt && editing.nextRunAt > hostNow;
    return toDatetimeLocalInput(
      hasFutureOnce ? editing.nextRunAt! : hostNow + 30 * 60 * 1000,
      !!hasFutureOnce,
    );
  });
  const [runAtLocal, setRunAtLocal] = useState(initialRunAtLocal);
  const [overlapPolicy, setOverlapPolicy] = useState<ScheduleOverlapPolicy>(
    editing?.overlapPolicy ?? (editing?.kind === 'once' ? 'queue' : 'skip'),
  );
  const [maxRunsStr, setMaxRunsStr] = useState(editing?.kind === 'cron' && editing.maxRuns ? String(editing.maxRuns) : '');
  const [initialExpiresAtLocal] = useState(() =>
    editing?.expiresAt ? toDatetimeLocalInput(editing.expiresAt) : '',
  );
  const [expiresAtLocal, setExpiresAtLocal] = useState(initialExpiresAtLocal);
  const [enabled, setEnabled] = useState(editing ? editing.enabled : true);
  const [busy, setBusy] = useState(false);

  const [preview, setPreview] = useState<SchedulePreviewResult | null>(null);
  const [previewErr, setPreviewErr] = useState<string | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);

  const switchKind = (next: SessionScheduleKind) => {
    setKind(next);
    if (!editing) {
      setOverlapPolicy(next === 'once' ? 'queue' : 'skip');
    }
  };

  useEffect(() => {
    let alive = true;
    const params: Record<string, unknown> = { count: 3 };
    if (kind === 'cron') {
      const expr = cronExpr.trim();
      if (!expr) {
        setPreviewLoading(false);
        setPreview(null);
        setPreviewErr(null);
        return;
      }
      params.cron = expr;
    } else if (onceMode === 'delay') {
      const mins = Number(delayMinutes);
      if (!Number.isFinite(mins) || mins < 1) {
        setPreviewLoading(false);
        setPreview(null);
        setPreviewErr(t('invalidDelay'));
        return;
      }
      params.delaySeconds = Math.round(mins * 60);
    } else {
      if (!runAtLocal.trim()) {
        setPreviewLoading(false);
        setPreview(null);
        setPreviewErr(null);
        return;
      }
      const parsedMs = new Date(runAtLocal).getTime();
      if (!Number.isFinite(parsedMs)) {
        setPreviewLoading(false);
        setPreview(null);
        setPreviewErr(t('invalidTimestamp'));
        return;
      }
      params.runAt = parsedMs;
    }

    setPreviewLoading(true);
    const timer = window.setTimeout(() => {
      rpc<SchedulePreviewResult>(hostId, 'session.schedules.preview', params)
        .then((res) => {
          if (!alive) return;
          setPreview(res);
          setPreviewErr(null);
        })
        .catch((e) => {
          if (!alive) return;
          setPreview(null);
          if (isUnknownMethod(e)) {
            markSchedulesUnsupported(hostId);
            setPreviewErr(t('daemonUnsupported'));
          } else {
            setPreviewErr(rpcErrorMessage(e));
          }
        })
        .finally(() => {
          if (alive) setPreviewLoading(false);
        });
    }, 240);

    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [hostId, kind, cronExpr, onceMode, delayMinutes, runAtLocal]);

  const permMode = info?.permissionMode || 'default';
  const showPermWarning = permMode === 'default' || permMode === 'acceptEdits' || permMode === 'plan';
  const highFreqCron =
    kind === 'cron' &&
    preview?.minGapSecs != null &&
    preview.minGapSecs < 300 &&
    !maxRunsStr.trim() &&
    !expiresAtLocal.trim();

  const cronPresets = [
    { label: t('preset15m'), expr: '*/15 * * * *' },
    { label: t('presetHourly'), expr: '0 * * * *' },
    { label: t('presetDaily9'), expr: '0 9 * * *' },
    { label: t('presetWeekday9'), expr: '0 9 * * 1-5' },
    { label: t('presetMonday9'), expr: '0 9 * * 1' },
  ];

  const delayPresets = [
    { label: t('delay10m'), mins: '10' },
    { label: t('delay30m'), mins: '30' },
    { label: t('delay1h'), mins: '60' },
    { label: t('delay3h'), mins: '180' },
  ];

  const keepExistingOnceTrigger =
    editing?.kind === 'once' &&
    kind === 'once' &&
    onceMode === 'at' &&
    runAtLocal === initialRunAtLocal &&
    (!enabled || editing.enabled);

  const previewBlocksSave =
    !!previewErr && (isSchedulesUnsupported(hostId) || !(keepExistingOnceTrigger && !enabled));

  const submit = async () => {
    if (busy) return;
    const cleanPrompt = prompt.trim();
    if (!cleanPrompt) {
      toast(t('promptRequired'), 'error');
      return;
    }

    const payload: Record<string, unknown> = {
      name: name.trim() || undefined,
      prompt: cleanPrompt,
      overlapPolicy,
    };
    if (!editing || enabled !== editing.enabled) {
      payload.enabled = enabled;
    }

    if (kind === 'cron') {
      payload.cron = cronExpr.trim();
      const trimmedMax = maxRunsStr.trim();
      if (trimmedMax) {
        const n = Number.parseInt(trimmedMax, 10);
        if (!Number.isFinite(n) || n < 1) {
          toast(t('invalidMaxRuns'), 'error');
          return;
        }
        payload.maxRuns = n;
      } else if (editing) {
        payload.maxRuns = null;
      }
    } else if (onceMode === 'delay') {
      const mins = Number(delayMinutes);
      if (!Number.isFinite(mins) || mins < 1) {
        toast(t('invalidDelay'), 'error');
        return;
      }
      payload.delaySeconds = Math.round(mins * 60);
    } else if (!keepExistingOnceTrigger) {
      const ms = new Date(runAtLocal).getTime();
      if (!Number.isFinite(ms)) {
        toast(t('invalidTimestamp'), 'error');
        return;
      }
      payload.runAt = ms;
    }

    const keepExistingExpired =
      !!editing && !enabled && expiresAtLocal === initialExpiresAtLocal && !!editing.expiresAt;
    if (!keepExistingExpired) {
      if (expiresAtLocal.trim()) {
        const expMs = new Date(expiresAtLocal).getTime();
        if (!Number.isFinite(expMs)) {
          toast(t('invalidTimestamp'), 'error');
          return;
        }
        payload.expiresAt = expMs;
      } else if (editing) {
        payload.expiresAt = null;
      }
    }

    setBusy(true);
    try {
      if (editing) {
        await rpc(hostId, 'session.schedules.update', { id: editing.id, ...payload });
        toast(t('updatedToast'), 'info');
      } else {
        await rpc(hostId, 'session.schedules.create', { sessionId, ...payload });
        toast(t('createdToast'), 'info');
      }
      onClose();
    } catch (e) {
      if (isUnknownMethod(e)) {
        markSchedulesUnsupported(hostId);
        toast(t('daemonUnsupported'), 'error');
      } else {
        errorToast(e);
      }
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal sched-modal" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="sched-modal-head">
          <div>
            <strong>{editing ? t('editTitle') : t('createTitle')}</strong>
            <div className="muted small">{t('modalSubtitle')}</div>
          </div>
          <button type="button" className="icon-btn" title={t('close')} aria-label={t('close')} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>

        {info &&
          (() => {
            const badge = resolveSessionBadge(info, hostHello?.agents, hostHello?.acpAgents);
            const label = sessionToolLabel(info, hostHello?.acpAgents, hostHello?.agents);
            return (
              <div className="sched-modal-ctx">
                <div className="row">
                  <ToolBadge tool={badge.tool} size={14} label={badge.label} color={badge.color} />
                  <strong className="truncate">{info.title || info.cwd}</strong>
                  <span className="muted small">· {label}</span>
                </div>
                <span className="mono muted small truncate">{info.worktree?.branch || info.cwd}</span>
              </div>
            );
          })()}

        <div className="sched-tabs" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={kind === 'cron'}
            className={`sched-tab${kind === 'cron' ? ' active' : ''}`}
            onClick={() => switchKind('cron')}
          >
            <Icon name="refresh" size={13} />
            <span>{t('kindCron')}</span>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={kind === 'once'}
            className={`sched-tab${kind === 'once' ? ' active' : ''}`}
            onClick={() => switchKind('once')}
          >
            <Icon name="clock" size={13} />
            <span>{t('kindOnce')}</span>
          </button>
        </div>

        <div className="field">
          <label>{t('nameLabel')}</label>
          <input
            type="text"
            value={name}
            maxLength={80}
            onChange={(e) => setName(e.target.value)}
            placeholder={t('namePlaceholder')}
          />
        </div>

        <div className="field">
          <label>{t('promptLabel')}</label>
          <textarea
            rows={3}
            value={prompt}
            onChange={(e) => setPrompt(e.target.value)}
            placeholder={t('promptPlaceholder')}
          />
        </div>

        {kind === 'cron' ? (
          <div className="field">
            <label>{t('cronLabel')}</label>
            <input
              type="text"
              className="mono"
              value={cronExpr}
              onChange={(e) => setCronExpr(e.target.value)}
              placeholder="0 9 * * 1-5"
            />
            <div className="sched-presets">
              {cronPresets.map((p) => (
                <button
                  key={p.expr}
                  type="button"
                  className={`sched-preset${cronExpr.trim() === p.expr ? ' active' : ''}`}
                  onClick={() => setCronExpr(p.expr)}
                >
                  {p.label}
                </button>
              ))}
            </div>
          </div>
        ) : (
          <div className="field">
            <label>{t('onceTriggerLabel')}</label>
            <div className="sched-once-switch">
              <label className="sched-radio">
                <input
                  type="radio"
                  name="sched-once-mode"
                  checked={onceMode === 'delay'}
                  onChange={() => setOnceMode('delay')}
                />
                <span>{t('onceByDelay')}</span>
              </label>
              <label className="sched-radio">
                <input
                  type="radio"
                  name="sched-once-mode"
                  checked={onceMode === 'at'}
                  onChange={() => setOnceMode('at')}
                />
                <span>{t('onceByTime')}</span>
              </label>
            </div>
            {onceMode === 'delay' ? (
              <>
                <div className="sched-delay-row">
                  <input
                    type="number"
                    min={1}
                    step={1}
                    value={delayMinutes}
                    onChange={(e) => setDelayMinutes(e.target.value)}
                  />
                  <span className="muted small">{t('minutesLater')}</span>
                </div>
                <div className="sched-presets">
                  {delayPresets.map((p) => (
                    <button
                      key={p.mins}
                      type="button"
                      className={`sched-preset${delayMinutes === p.mins ? ' active' : ''}`}
                      onClick={() => setDelayMinutes(p.mins)}
                    >
                      {p.label}
                    </button>
                  ))}
                </div>
              </>
            ) : (
              <input
                type="datetime-local"
                step={1}
                value={runAtLocal}
                onChange={(e) => setRunAtLocal(e.target.value)}
              />
            )}
          </div>
        )}

        <div className="sched-preview-box">
          <div className="sched-preview-head">
            <span className="small">{t('previewTitle')}</span>
            {preview?.hostTimezone && (
              <span className="sched-tz-pill mono">{t('hostTimezone', { tz: preview.hostTimezone })}</span>
            )}
          </div>
          {previewLoading && !preview && !previewErr && <div className="muted small">{t('previewLoading')}</div>}
          {previewErr && <div className="sched-preview-err small">{previewErr}</div>}
          {preview && !previewErr && (
            <ul className="sched-preview-list mono small">
              {preview.nextRuns.map((ms, idx) => {
                const hostNow = Date.now() + (getHostClockOffset(hostId) ?? 0);
                return (
                  <li key={ms}>
                    <span>{formatHostIsoWall(preview.nextRunsIso[idx] ?? '')}</span>
                    <span className="muted">({fmtLeft(ms - hostNow)})</span>
                  </li>
                );
              })}
            </ul>
          )}
        </div>

        <div className="sched-opts-grid">
          <div className="field">
            <label>{t('overlapLabel')}</label>
            <select
              value={overlapPolicy}
              onChange={(e) => setOverlapPolicy(e.target.value as ScheduleOverlapPolicy)}
            >
              <option value="skip">{t('overlapSkip')}</option>
              <option value="queue">{t('overlapQueue')}</option>
            </select>
          </div>
          {kind === 'cron' && (
            <div className="field">
              <label>{t('maxRunsLabel')}</label>
              <input
                type="number"
                min={1}
                step={1}
                value={maxRunsStr}
                onChange={(e) => setMaxRunsStr(e.target.value)}
                placeholder={t('unlimitedPlaceholder')}
              />
            </div>
          )}
          <div className="field">
            <label>{t('expiresAtLabel')}</label>
            <input
              type="datetime-local"
              value={expiresAtLocal}
              onChange={(e) => setExpiresAtLocal(e.target.value)}
            />
          </div>
        </div>

        {editing && (
          <label className="sched-check-row">
            <input type="checkbox" checked={enabled} onChange={(e) => setEnabled(e.target.checked)} />
            <span className="small">{t('enabledLabel')}</span>
          </label>
        )}

        {showPermWarning && (
          <div className="sched-notice small">
            <Icon name="alert" size={14} />
            <span>{t('permissionWarning', { mode: permMode })}</span>
          </div>
        )}

        {highFreqCron && (
          <div className="sched-notice small">
            <Icon name="alert" size={14} />
            <span>{t('highFreqWarning')}</span>
          </div>
        )}

        <div className="row sched-modal-foot">
          <span className="grow" />
          <button type="button" className="btn small" onClick={onClose}>
            {t('cancel')}
          </button>
          <button
            type="button"
            className="btn small primary"
            disabled={busy || !prompt.trim() || previewBlocksSave}
            onClick={() => void submit()}
          >
            {busy ? t('saving') : editing ? t('saveBtn') : t('createBtn')}
          </button>
        </div>
      </div>
    </div>
  );
}

/** Top-level modal host mounted in App.tsx so both SessionActions and ScheduleDock can open it. */
export function ScheduleModalHost() {
  useLang();
  const [req, setReq] = useState<ScheduleModalRequest | null>(null);

  useEffect(() => {
    const onOpen = (e: Event) => {
      const detail = (e as CustomEvent<ScheduleModalRequest>).detail;
      if (detail?.hostId && detail?.sessionId) {
        setReq(detail);
      }
    };
    window.addEventListener(OPEN_SCHEDULE_MODAL_EVENT, onOpen);
    return () => window.removeEventListener(OPEN_SCHEDULE_MODAL_EVENT, onOpen);
  }, []);

  if (!req) return null;
  return (
    <ScheduleDialog
      hostId={req.hostId}
      sessionId={req.sessionId}
      editing={req.schedule}
      onClose={() => setReq(null)}
    />
  );
}
