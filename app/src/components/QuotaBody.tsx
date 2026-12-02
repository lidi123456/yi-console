import { formatErrorDetail, getT, trErr, trKey } from '../i18n';
import { isUnknownMethod } from '../rpcError';
import type { Quota } from '../types';

const tx = getT('statsView');
const usage = getT('usageDialog');

export const quotaErrText = (e: unknown) => {
  return isUnknownMethod(e) ? tx('thisHostSDaemonIs') : trErr(e);
};

export const fmtQuotaReset = (v: number | string | null | undefined) => {
  if (v == null) return '';
  const d = new Date(v);
  const ts = d.getTime();
  if (isNaN(ts) || ts <= 0) return '';
  const ms = ts - Date.now();
  if (ms <= 0) return tx('resetsSoon');
  const h = Math.floor(ms / 3600000);
  const mins = Math.ceil((ms % 3600000) / 60000);
  if (h < 24) return h > 0 ? tx('resetsInHoursMins', { h, mins }) : tx('resetsInMins', { mins });
  const clock = `${d.getMonth() + 1}/${d.getDate()} ${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
  return tx('resetsAt', { clock });
};

/** Quota windows for one tool or account profile: undefined while loading, null if unavailable, a string on error */
export function QuotaBody({ q }: { q: Quota | string | null | undefined }) {
  return (
    <>
      {q === undefined && <div className="muted small">{tx('loading')}</div>}
      {q === null && <div className="muted small">{usage('thisToolDidNotReport')}</div>}
      {typeof q === 'string' && <div className="muted small">{tx('failed')}{q}</div>}
      {q !== null && typeof q === 'object' && (
        <>
          {q.windows.map((w) => {
            const label = w.labelKey ? trKey(w.labelKey, w.label, w.labelParams ?? undefined) : w.label;
            const detail = w.detailI18n ? formatErrorDetail(w.detailI18n, w.detail ?? '') : w.detail;
            const resetText = fmtQuotaReset(w.resetsAt);
            return (
              <div key={w.labelKey || w.label} className="quota-win">
                <div className="row small">
                  <span>{label}</span>
                  <span className="grow" />
                  <span className="muted">
                    {detail ?? (w.usedPercent != null ? tx('used', { v: Math.round(w.usedPercent) }) : '')}
                    {resetText && ` · ${resetText}`}
                  </span>
                </div>
                {w.usedPercent != null && (
                  <div className="bar">
                    <i
                      style={{ width: `${Math.min(100, Math.max(0, w.usedPercent))}%` }}
                      className={w.usedPercent >= 90 ? 'hot' : ''}
                    />
                  </div>
                )}
              </div>
            );
          })}
          {(q.note || q.noteDetail) && <div className="muted small">{trErr(q.note ?? '', q.noteDetail)}</div>}
        </>
      )}
    </>
  );
}
