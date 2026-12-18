import type { AccountProfileView } from './types';

export interface LoginDialogEmailState {
  placeholderLabel: boolean;
  waitingEmail: boolean;
  shownName: string;
  bannerText: string | null;
  showReadingSpinner: boolean;
}

/** True when a freshly signed-in OAuth account still carries a placeholder label without an email. */
export function isPlaceholderAccountLabel(acc: AccountProfileView | undefined): boolean {
  return !!acc && !acc.identity.email && /oauth|pending/i.test(acc.label);
}

/** Decide whether `LoginDialog` should trigger a one-shot `agents.quota` email probe. */
export function shouldProbeLoginEmail(params: {
  accId: string | undefined;
  supportsQuota: boolean;
  placeholderLabel: boolean;
  probedAccId: string | null;
}): boolean {
  const { accId, supportsQuota, placeholderLabel, probedAccId } = params;
  return !!accId && supportsQuota && placeholderLabel && probedAccId !== accId;
}

/** Derive banner / spinner / editable name state for `LoginDialog`'s post-login save screen.
 * Checks `waitingEmail` before falling back to `workspace` so quota-capable agents never hide
 * the spinner prematurely while reading the email or flash placeholder labels on the first frame. */
export function computeLoginDialogEmailState(params: {
  acc: AccountProfileView | undefined;
  name: string | null;
  probingEmail: boolean;
  pendingProbe?: boolean;
}): LoginDialogEmailState {
  const { acc, name, probingEmail, pendingProbe = false } = params;
  const placeholderLabel = isPlaceholderAccountLabel(acc);
  const waitingEmail = (probingEmail || pendingProbe) && placeholderLabel;
  const shownName = name ?? (acc && !waitingEmail ? acc.label : '');
  const bannerParts = acc
    ? [acc.identity.email, acc.identity.plan || acc.identity.workspace].filter(
        (v): v is string => !!v,
      )
    : [];
  const bannerText = !waitingEmail && bannerParts.length > 0 ? bannerParts.join(' · ') : null;
  return {
    placeholderLabel,
    waitingEmail,
    shownName,
    bannerText,
    showReadingSpinner: waitingEmail,
  };
}
