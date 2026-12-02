// Wording for usage limits and the automatic continue (`rate_limit` events, `SessionInfo.autoResume`)

import { getT, isEn } from './i18n';
import type { HubEvent } from './types';
import { clock } from './util';

const t = getT('limit');

export const AUTO_RESUME_DELAY_MS = 60_000;

export function limitResumeAt(resetsAt?: number | null): number | null {
  return resetsAt != null ? resetsAt + AUTO_RESUME_DELAY_MS : null;
}

export type LimitEvent = HubEvent & { kind: 'rate_limit' };

/** five_hour / seven_day / … as reported by the tool */
export function limitName(limit?: string | null): string {
  switch (limit) {
    case 'five_hour':
      return t('n5HourLimit');
    case 'seven_day':
      return t('weeklyLimit');
    case 'seven_day_opus':
      return t('weeklyOpusLimit');
    case 'seven_day_sonnet':
      return t('weeklySonnetLimit');
    case null:
    case undefined:
    case '':
      return '';
    default:
      return limit;
  }
}

/** A time that is usually within a day: "15:05", or "11/4 15:05" on another day */
export function fmtAt(ms: number): string {
  const t = new Date(ms);
  const now = new Date();
  const sameDay = t.toDateString() === now.toDateString();
  return sameDay ? clock(ms) : `${t.getMonth() + 1}/${t.getDate()} ${clock(ms)}`;
}

/** Time left: "1h 05m" / "12m" / "40s" (localized via i18n) */
export function fmtLeft(ms: number): string {
  const s = Math.max(0, Math.ceil(ms / 1000));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (h) return t('leftHoursMins', { h, m: isEn() ? String(m).padStart(2, '0') : String(m) });
  if (m) return t('leftMins', { m });
  return t('leftSecs', { s });
}

/** First half of the timeline line: "Usage limit reached (5-hour limit, resets 15:04)" */
export function limitHead(hit: LimitEvent | undefined, resetsAt?: number): string {
  const name = limitName(hit?.limit);
  const at = resetsAt ?? hit?.resetsAt;
  const extra = [name, at ? t('resets', { v: fmtAt(at) }) : ''].filter(Boolean).join(t('extraSep'));
  return extra ? t('usageLimitReachedWith', { extra }) : t('usageLimitReached');
}

/** Second half: what happens / happened with the automatic continue. `live`: hit without a decision yet (probing) */
export function limitOutcome(e: LimitEvent, live: boolean): string {
  switch (e.phase) {
    case 'hit':
      return live ? t('lookingUpWhenItResets') : '';
    case 'scheduled':
      return e.resumeAt
        ? t(e.reason === 'restored' ? 'restoredWillContinueAt' : 'willContinueAutomaticallyAt', { v: fmtAt(e.resumeAt) })
        : '';
    case 'skipped':
      switch (e.reason) {
        case 'off':
          return t('automaticContinueIsTurnedOff');
        case 'unknown':
          return t('couldnTFindWhenIt');
        case 'far':
          return t('resetsMoreThanADay');
        case 'repeated':
          return t('hitTheLimitAgainSeveral');
        default:
          return t('wonTContinueAutomatically');
      }
    case 'resumed':
      return e.reason === 'restored'
        ? t('restoredAndContinuedNow')
        : e.reason === 'now'
          ? t('continuedNowByHand')
          : t('limitResetSentContinueAutomatically');
    case 'cancelled':
      switch (e.reason) {
        case 'user':
          return t('automaticContinueCancelled');
        case 'manual':
          return t('youSentAMessageAutomatic');
        case 'mode':
          return t('switchedToTheTerminalUi');
        case 'off':
          return t('automaticContinueIsTurnedOff');
        case 'busy':
          return t('theSessionWasBusyAutomatic');
        case 'handoff':
          return t('handedOffAutomaticContinueCancelled');
        case 'account_switched':
        case 'rate_limit_failover':
          return t('switchedAccountAutomaticContinueCancelled');
        default:
          return t('automaticContinueCancelled2');
      }
  }
}
