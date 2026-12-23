// Reusable interactive authentication panel (`connectors.auth`) supporting QR code login,
// OAuth Device Code flows, multi-step 2FA/selection prompts, and existing connector re-auth.
// Secrets stay inside daemon memory under `authSessionId`; only `providedKeys` and display hints reach the UI.

import { useCallback, useEffect, useRef, useState } from 'react';
import QRCode from 'qrcode';
import { getT, useLang } from '../i18n';
import { writeClipboard } from '../clipboard';
import { isImeComposing } from '../keyboard';
import { areRequiredFieldsFilled } from '../connectorModalGuard';
import { toast } from '../store';
import {
  useBotCall,
  type ConnectorAuthOwnerHint,
  type ConnectorAuthSnapshot,
  type SchemaProp,
} from '../bots';
import { Icon } from './Icon';
import { openUrl } from './PortsView';
import { SchemaField } from './ConnectorSchemaField';

const t = getT('bots');

export interface ConfirmedAuthState {
  authSessionId: string;
  providedKeys: string[];
  accountLabel?: string | null;
  detail?: string | null;
  ownerHint?: ConnectorAuthOwnerHint | null;
}

const POLL_INTERVAL_MS = 650;
const ACTIVE_STATUSES = new Set(['starting', 'pending', 'scanned', 'working']);

function isSafeRasterDataUrl(raw?: string): boolean {
  if (!raw) return false;
  const lower = raw.trim().toLowerCase();
  return (
    lower.startsWith('data:image/png;base64,') ||
    lower.startsWith('data:image/jpeg;base64,') ||
    lower.startsWith('data:image/webp;base64,')
  );
}

function safeHttpUrl(raw?: string | null): string {
  const trimmed = (raw ?? '').trim();
  return /^https?:\/\//i.test(trimmed) ? trimmed : '';
}

export function ConnectorAuthPanel({
  connectorId,
  manifestId,
  manifestDir,
  config,
  isReauth = false,
  mode = 'primary',
  secondaryAuth = false,
  onConfirmed,
  onCleared,
  onActiveChange,
}: {
  connectorId?: string;
  manifestId?: string;
  manifestDir?: string;
  config: Record<string, unknown>;
  isReauth?: boolean;
  mode?: 'primary' | 'secondary_oauth';
  secondaryAuth?: boolean;
  onConfirmed: (state: ConfirmedAuthState) => void;
  onCleared: () => void;
  onActiveChange?: (active: boolean) => void;
}) {
  useLang();
  const isSecondary = mode === 'secondary_oauth' || secondaryAuth;
  const botCall = useBotCall();
  const [snap, setSnap] = useState<ConnectorAuthSnapshot | null>(null);
  const [qrImg, setQrImg] = useState<string>('');
  const [busy, setBusy] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [stepInput, setStepInput] = useState<Record<string, unknown>>({});
  const [nowMs, setNowMs] = useState(() => Date.now());

  const activeSessionRef = useRef<string | null>(null);
  const confirmedRef = useRef(false);
  const lastQrKeyRef = useRef('');
  const mountedRef = useRef(true);
  const botCallRef = useRef(botCall);
  const onConfirmedRef = useRef(onConfirmed);
  const onClearedRef = useRef(onCleared);
  const onActiveChangeRef = useRef(onActiveChange);
  botCallRef.current = botCall;
  onConfirmedRef.current = onConfirmed;
  onClearedRef.current = onCleared;
  onActiveChangeRef.current = onActiveChange;

  const cancelSession = useCallback(async (sid: string | null) => {
    if (!sid) return;
    try {
      await botCallRef.current('connectors.auth', { action: 'cancel', authSessionId: sid });
    } catch {
      // Ignore cleanup cancellation errors.
    }
  }, []);

  // Cancel any unfinished auth session on unmount (confirmed sessions are kept until save/TTL).
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      onActiveChangeRef.current?.(false);
      const sid = activeSessionRef.current;
      if (sid && !confirmedRef.current) {
        activeSessionRef.current = null;
        void cancelSession(sid);
      }
    };
  }, [cancelSession]);

  // Reset when switching target manifest/connector.
  useEffect(() => {
    const prev = activeSessionRef.current;
    if (prev && !confirmedRef.current) {
      void cancelSession(prev);
    }
    activeSessionRef.current = null;
    confirmedRef.current = false;
    lastQrKeyRef.current = '';
    setSnap(null);
    setQrImg('');
    setStepInput({});
    onClearedRef.current();
  }, [connectorId, manifestId, manifestDir, cancelSession]);

  // Clear previous step form values whenever a new multi-step prompt arrives (including retry prompts).
  const inputFieldsKey = snap?.inputFields ? JSON.stringify(snap.inputFields) : '';
  const inputPromptKey = snap?.status === 'input_required' ? `${snap.inputPrompt ?? ''}:${snap.updatedAt ?? ''}` : '';
  useEffect(() => {
    setStepInput({});
  }, [inputFieldsKey, inputPromptKey]);

  // Render QR data URL whenever primitive QR payload values change (never cancel in-flight render on poll re-renders).
  const qrImageDataUrl = snap?.qr?.qrImageDataUrl?.trim() || '';
  const qrContent = snap?.qr?.qrContent?.trim() || '';
  const qrVerificationUrl = safeHttpUrl(snap?.qr?.verificationUrl);
  useEffect(() => {
    if (!qrImageDataUrl && !qrContent && !qrVerificationUrl) {
      setQrImg('');
      lastQrKeyRef.current = '';
      return;
    }
    if (qrImageDataUrl && isSafeRasterDataUrl(qrImageDataUrl)) {
      lastQrKeyRef.current = qrImageDataUrl;
      setQrImg(qrImageDataUrl);
      return;
    }
    const content = qrContent || qrVerificationUrl;
    if (!content) {
      setQrImg('');
      lastQrKeyRef.current = '';
      return;
    }
    if (content === lastQrKeyRef.current) return;
    lastQrKeyRef.current = content;
    let alive = true;
    QRCode.toDataURL(content, { margin: 3, width: 440, errorCorrectionLevel: 'M' })
      .then((url) => {
        if (alive && mountedRef.current) setQrImg(url);
      })
      .catch(() => {
        if (alive && mountedRef.current) setQrImg('');
      });
    return () => {
      alive = false;
    };
  }, [qrImageDataUrl, qrContent, qrVerificationUrl]);

  // Countdown tick while a QR with expiresAt is displayed.
  const isActiveStatus = !!snap && ACTIVE_STATUSES.has(snap.status);
  const isAuthInProgress = busy || submitting || isActiveStatus || snap?.status === 'input_required';
  useEffect(() => {
    onActiveChangeRef.current?.(isAuthInProgress);
  }, [isAuthInProgress]);
  useEffect(() => {
    if (!snap?.qr?.expiresAt || !isActiveStatus) return;
    const id = window.setInterval(() => setNowMs(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [snap?.qr?.expiresAt, isActiveStatus]);

  const applySnapshot = useCallback((next: ConnectorAuthSnapshot) => {
    if (!mountedRef.current) return;
    setSnap(next);
    if (next.status === 'confirmed') {
      confirmedRef.current = true;
      onConfirmedRef.current({
        authSessionId: next.authSessionId,
        providedKeys: next.providedKeys ?? [],
        accountLabel: next.accountLabel,
        detail: next.detail,
        ownerHint: next.ownerHint,
      });
    }
  }, []);

  // Self-rescheduling polling loop over daemon memory state while session is active.
  const activeSid = snap?.authSessionId ?? '';
  useEffect(() => {
    if (!activeSid || !isActiveStatus) return;
    let stopped = false;
    let timer: number | null = null;

    const pollOnce = async () => {
      if (stopped || activeSessionRef.current !== activeSid) return;
      try {
        const res = await botCallRef.current<ConnectorAuthSnapshot>('connectors.auth', {
          action: 'poll',
          authSessionId: activeSid,
        });
        if (stopped || activeSessionRef.current !== activeSid) return;
        applySnapshot(res);
        if (ACTIVE_STATUSES.has(res.status)) {
          timer = window.setTimeout(() => void pollOnce(), POLL_INTERVAL_MS);
        }
      } catch (e) {
        if (!stopped && mountedRef.current && activeSessionRef.current === activeSid) {
          setSnap((prev) =>
            prev
              ? {
                  ...prev,
                  status: 'error',
                  message: String((e as Error)?.message ?? e),
                  retryable: true,
                }
              : prev,
          );
        }
      }
    };

    timer = window.setTimeout(() => void pollOnce(), POLL_INTERVAL_MS);
    return () => {
      stopped = true;
      if (timer !== null) window.clearTimeout(timer);
    };
  }, [activeSid, isActiveStatus, applySnapshot]);

  const startAuth = async () => {
    const prev = activeSessionRef.current;
    if (prev) {
      activeSessionRef.current = null;
      confirmedRef.current = false;
      onClearedRef.current();
      void cancelSession(prev);
    }
    setBusy(true);
    setStepInput({});
    try {
      const params: Record<string, unknown> = {
        action: 'start',
        config,
      };
      if (isSecondary) {
        params.secondaryAuth = true;
      }
      if (connectorId) {
        params.id = connectorId;
      } else {
        if (manifestId) params.manifestId = manifestId;
        if (manifestDir) params.manifestDir = manifestDir;
      }
      const res = await botCall<ConnectorAuthSnapshot>('connectors.auth', params);
      if (!mountedRef.current) {
        void cancelSession(res.authSessionId);
        return;
      }
      activeSessionRef.current = res.authSessionId;
      confirmedRef.current = false;
      applySnapshot(res);
    } catch (e) {
      if (mountedRef.current) {
        setSnap({
          authSessionId: '',
          status: 'error',
          message: String((e as Error)?.message ?? e),
          retryable: true,
        });
      }
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const inputEntries = snap?.inputFields?.properties
    ? (Object.entries(snap.inputFields.properties) as [string, SchemaProp][])
    : [];
  const inputReqSet = new Set(snap?.inputFields?.required ?? []);
  const canSubmitInput = areRequiredFieldsFilled(stepInput, inputReqSet);

  const submitStep = async () => {
    if (!snap?.authSessionId || submitting || !canSubmitInput) return;
    setSubmitting(true);
    try {
      const res = await botCall<ConnectorAuthSnapshot>('connectors.auth', {
        action: 'submit',
        authSessionId: snap.authSessionId,
        input: stepInput,
      });
      if (mountedRef.current) {
        setStepInput({});
        applySnapshot(res);
      }
    } catch (e) {
      toast(String((e as Error)?.message ?? e), 'error');
    } finally {
      if (mountedRef.current) setSubmitting(false);
    }
  };

  const cancelCurrent = async () => {
    const sid = activeSessionRef.current;
    activeSessionRef.current = null;
    confirmedRef.current = false;
    setSnap(null);
    setQrImg('');
    setStepInput({});
    onClearedRef.current();
    await cancelSession(sid);
  };

  const remainingSec =
    snap?.qr?.expiresAt ? Math.max(0, Math.ceil((snap.qr.expiresAt - nowMs) / 1000)) : null;

  const statusText = (() => {
    if (!snap) return '';
    switch (snap.status) {
      case 'starting':
        return t('authStatusStarting');
      case 'pending':
        return snap.message || t('authStatusPendingQr');
      case 'scanned':
        return snap.accountHint
          ? t('authStatusScannedAccount', { account: snap.accountHint })
          : snap.message || t('authStatusScanned');
      case 'working':
        return snap.message || t('authStatusWorking');
      case 'input_required':
        return snap.inputPrompt || snap.message || t('authStatusInputRequired');
      case 'confirmed':
        if (isSecondary) {
          return snap.accountLabel
            ? t('authSecondaryConfirmedAccount', { account: snap.accountLabel })
            : snap.detail || t('authSecondaryConfirmed');
        }
        return snap.accountLabel
          ? t('authStatusConfirmedAccount', { account: snap.accountLabel })
          : snap.detail || t('authStatusConfirmed');
      case 'expired':
        return snap.message || t('authStatusExpired');
      case 'cancelled':
        return snap.message || t('authStatusCancelled');
      case 'error':
        return snap.message || t('authStatusError');
      default:
        return '';
    }
  })();

  const safeVerificationUrl = safeHttpUrl(snap?.qr?.verificationUrl);

  return (
    <div className="conn-qr-box">
      <div className="row wrap conn-qr-head">
        <strong className="small">
          {isSecondary ? t('authSecondaryTitle') : isReauth ? t('authReauthTitle') : t('authQrTitle')}
        </strong>
        <span className="bot-bar-fill" />
        {!snap || ['expired', 'cancelled', 'error'].includes(snap.status) ? (
          <button type="button" className="btn small primary" disabled={busy} onClick={() => void startAuth()}>
            {busy
              ? t('authStartingBtn')
              : snap
                ? isSecondary
                  ? t('authSecondaryStartBtn')
                  : t('authRefreshQrBtn')
                : isSecondary
                  ? t('authSecondaryStartBtn')
                  : isReauth
                    ? t('authRescanBtn')
                    : t('authGetQrBtn')}
          </button>
        ) : snap.status === 'confirmed' ? (
          <button type="button" className="btn small" disabled={busy} onClick={() => void startAuth()}>
            {isSecondary ? t('authSecondaryReauthBtn') : t('authRescanBtn')}
          </button>
        ) : (
          <button type="button" className="btn small" onClick={() => void cancelCurrent()}>
            {t('cancel')}
          </button>
        )}
      </div>

      {!snap && (
        <p className="muted small conn-qr-lead">
          {isSecondary ? t('authSecondaryLead') : isReauth ? t('authReauthHint') : t('authQrLead')}
        </p>
      )}

      {snap && (
        <div className="conn-qr-body">
          {qrImg && ['pending', 'scanned', 'working'].includes(snap.status) && (
            <div className="conn-qr-img-wrap">
              <img className="conn-qr-img" src={qrImg} alt={t('authQrTitle')} />
              {snap.status === 'scanned' && (
                <div className="conn-qr-overlay">
                  <Icon name="check" size={18} />
                  <span>{t('authStatusScannedShort')}</span>
                </div>
              )}
            </div>
          )}

          {(snap.qr?.userCode || safeVerificationUrl) && ['pending', 'scanned'].includes(snap.status) && (
            <div className="row wrap conn-qr-code-row">
              {snap.qr?.userCode && (
                <>
                  <span className="muted small">{t('authUserCodeLabel')}</span>
                  <code className="conn-qr-user-code">{snap.qr.userCode}</code>
                  <button
                    type="button"
                    className="btn small"
                    onClick={async () => {
                      if (await writeClipboard(snap.qr?.userCode ?? '')) {
                        toast(t('copiedLabel', { label: t('authUserCodeLabel') }), 'info');
                      }
                    }}
                  >
                    {t('copy')}
                  </button>
                </>
              )}
              {safeVerificationUrl && (
                <button
                  type="button"
                  className="btn small"
                  onClick={() => openUrl(safeVerificationUrl)}
                >
                  {t('authOpenVerificationUrl')} ↗
                </button>
              )}
            </div>
          )}

          {snap.status === 'input_required' && inputEntries.length > 0 && (
            <div
              className="form conn-qr-step-form"
              onKeyDown={(e) => {
                if (
                  e.key === 'Enter' &&
                  !submitting &&
                  canSubmitInput &&
                  !isImeComposing(e) &&
                  !e.shiftKey &&
                  !e.ctrlKey &&
                  !e.metaKey &&
                  !e.altKey &&
                  !(e.target instanceof HTMLTextAreaElement) &&
                  !(e.target instanceof HTMLSelectElement)
                ) {
                  e.preventDefault();
                  void submitStep();
                }
              }}
            >
              {inputEntries.map(([k, prop]) => (
                <SchemaField
                  key={k}
                  fieldKey={k}
                  prop={prop}
                  value={stepInput[k]}
                  required={inputReqSet.has(k)}
                  onChange={(v) => setStepInput((prev) => ({ ...prev, [k]: v }))}
                  onClear={() =>
                    setStepInput((prev) => {
                      const next = { ...prev };
                      delete next[k];
                      return next;
                    })
                  }
                />
              ))}
              <div className="row">
                <span className="bot-bar-fill" />
                <button
                  type="button"
                  className="btn small primary"
                  disabled={submitting || !canSubmitInput}
                  onClick={() => void submitStep()}
                >
                  {submitting ? t('authSubmittingBtn') : t('authSubmitStepBtn')}
                </button>
              </div>
            </div>
          )}

          <div
            className={`conn-test-banner small ${
              snap.status === 'confirmed'
                ? 'ok'
                : snap.status === 'error' || snap.status === 'expired'
                  ? 'err'
                  : ''
            }`}
          >
            <Icon
              name={snap.status === 'confirmed' ? 'check' : snap.status === 'error' || snap.status === 'expired' ? 'alert' : 'clock'}
              size={13}
            />
            <span>
              {statusText}
              {remainingSec !== null && ['pending', 'scanned'].includes(snap.status) && remainingSec > 0
                ? ` (${remainingSec}s)`
                : ''}
            </span>
          </div>

          {snap.qr?.hint && ['pending', 'scanned'].includes(snap.status) && (
            <div className="muted small">{snap.qr.hint}</div>
          )}
        </div>
      )}
    </div>
  );
}
