import { formatErrorDetail, getT, trErr, trKey } from '../i18n';
import { isUnknownMethod } from '../rpcError';
import type { Quota, QuotaWindow } from '../types';

const tx = getT('statsView');
const usage = getT('usageDialog');

export type QuotaSeverity = 'ok' | 'warn' | 'hot';

export function quotaSeverity(usedPercent: number | null | undefined): QuotaSeverity | null {
  if (usedPercent == null || Number.isNaN(usedPercent)) return null;
  if (usedPercent >= 90) return 'hot';
  if (usedPercent >= 65) return 'warn';
  return 'ok';
}

export function quotaWindowLabel(w: QuotaWindow): string {
  return w.labelKey ? trKey(w.labelKey, w.label, w.labelParams ?? undefined) : w.label;
}

export function quotaWindowDetail(w: QuotaWindow): string | null {
  const detail = w.detailI18n ? formatErrorDetail(w.detailI18n, w.detail ?? '') : w.detail;
  return detail || null;
}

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
export function QuotaBody({
  q,
  layout = 'stack',
}: {
  q: Quota | string | null | undefined;
  layout?: 'stack' | 'grid';
}) {
  if (q === undefined) return <div className="muted small">{tx('loading')}</div>;
  if (q === null) return <div className="muted small">{usage('thisToolDidNotReport')}</div>;
  if (typeof q === 'string') return <div className="muted small">{tx('failed')}{q}</div>;

  const noteText = q.note || q.noteDetail ? trErr(q.note ?? '', q.noteDetail) : '';

  if (q.windows.length === 0 && !noteText) {
    return <div className="muted small">{usage('thisToolDidNotReport')}</div>;
  }

  if (layout === 'grid') {
    return (
      <>
        {q.windows.length > 0 && (
          <div className={`quota-wins-grid${q.windows.length === 1 ? ' is-single' : ''}`}>
            {q.windows.map((w, i) => {
              const label = quotaWindowLabel(w);
              const detail = quotaWindowDetail(w);
              const resetText = fmtQuotaReset(w.resetsAt);
              const sev = quotaSeverity(w.usedPercent);
              const pct = w.usedPercent != null ? Math.min(100, Math.max(0, w.usedPercent)) : null;
              const valText = detail ?? (pct != null ? `${Math.round(pct)}%` : '');
              return (
                <div key={`${w.labelKey || ''}:${w.label}:${i}`} className="quota-win-g">
                  <div className="quota-wl">
                    <span className="quota-wl-lbl truncate" title={label}>{label}</span>
                    {valText && (
                      <span className={`quota-wl-val${sev ? ` q-${sev}` : ' muted'}`}>{valText}</span>
                    )}
                  </div>
                  {pct != null && (
                    <div className="quota-track">
                      <i
                        style={{ width: pct > 0 ? `${Math.max(1.5, pct)}%` : '0%' }}
                        className={sev ?? ''}
                      />
                    </div>
                  )}
                  {resetText && <div className="quota-wr">{resetText}</div>}
                </div>
              );
            })}
          </div>
        )}
        {noteText && <div className="muted small quota-note">{noteText}</div>}
      </>
    );
  }

  return (
    <>
      {q.windows.map((w, i) => {
        const label = quotaWindowLabel(w);
        const detail = quotaWindowDetail(w);
        const resetText = fmtQuotaReset(w.resetsAt);
        const sev = quotaSeverity(w.usedPercent);
        const pct = w.usedPercent != null ? Math.min(100, Math.max(0, w.usedPercent)) : null;
        return (
          <div key={`${w.labelKey || ''}:${w.label}:${i}`} className="quota-win">
            <div className="row small">
              <span>{label}</span>
              <span className="grow" />
              <span className="muted">
                {detail ?? (pct != null ? tx('used', { v: Math.round(pct) }) : '')}
                {resetText && ` · ${resetText}`}
              </span>
            </div>
            {pct != null && (
              <div className="bar">
                <i
                  style={{ width: pct > 0 ? `${Math.max(1.5, pct)}%` : '0%' }}
                  className={sev ?? ''}
                />
              </div>
            )}
          </div>
        );
      })}
      {noteText && <div className="muted small">{noteText}</div>}
    </>
  );
}
