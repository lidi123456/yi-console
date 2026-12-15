import { useEffect, useState } from 'react';
import { getT, useLang } from '../i18n';
import { fmtAt, fmtLeft, limitName, limitResumeAt } from '../limit';
import { agentCapsOf, errorToast, toast } from '../store';
import { rpc } from '../transport';
import { sessionAgentId, type SessionInfo, type ToolAccountsSummary, type ToolKind } from '../types';
import { openAccountManager } from './AccountManagerModal';
import { Icon } from './Icon';
import { openMenu } from './Overlay';
import { handoffSession } from './SessionActions';

const t = getT('limitDock');
const tLimit = getT('limit');

/** Above the input box while an automatic continue is pending or paused after repeated limit hits */
export function LimitDock({ hostId, info, connected }: { hostId: string; info: SessionInfo; connected: boolean }) {
  useLang();
  const ar = info.autoResume;
  const paused = !ar ? info.autoResumePaused : undefined;
  const [now, setNow] = useState(Date.now());
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    if (!ar && !paused) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [ar?.at, paused?.resetsAt, paused?.hits]);
  if (!ar && !paused) return null;

  const act = async (action: 'cancel' | 'now' | 'restore' | 'dismiss', notifyRestored = false) => {
    setBusy(true);
    try {
      await rpc(hostId, 'session.autoResume', { sessionId: info.id, action });
      if (notifyRestored) toast(t('autoResumeRestored'), 'info');
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const openBackupAccounts = async (e: React.MouseEvent<HTMLButtonElement>) => {
    const coords = { clientX: e.clientX, clientY: e.clientY };
    try {
      const res = await rpc<{ agents?: ToolAccountsSummary[]; tools: ToolAccountsSummary[] }>(hostId, 'agents.accounts.list', {
        agent: sessionAgentId(info) ?? info.tool,
        tool: info.tool,
        checkNative: false,
      });
      const accounts = (res.agents ?? res.tools)?.[0]?.accounts ?? [];
      openMenu(coords, [
        ...accounts.map((acc) => ({
          label: acc.label,
          hint: [acc.authKind === 'apiKey' ? 'API' : 'OAuth', acc.identity.email].filter(Boolean).join(' · '),
          active: acc.id === info.accountId,
          run: async () => {
            setBusy(true);
            try {
              const switching = acc.id !== info.accountId;
              const updated = await rpc<SessionInfo>(hostId, 'session.switchAccount', {
                sessionId: info.id,
                accountId: acc.id,
                ...(switching ? { autoContinue: true } : {}),
              });
              toast(
                switching && (updated.status === 'running' || updated.status === 'starting')
                  ? t('switchedBackupAccountContinuing', { label: acc.label })
                  : t('switchedBackupAccount', { label: acc.label }),
                'info',
              );
            } catch (err) {
              errorToast(err);
            } finally {
              setBusy(false);
            }
          },
        })),
        ...(accounts.length ? (['-'] as const) : []),
        {
          label: t('manageAccounts'),
          icon: 'key',
          run: () =>
            openAccountManager({
              hostId,
              tool: (sessionAgentId(info) ?? info.tool) as ToolKind,
              sessionId: info.id,
              accountId: info.accountId,
            }),
        },
      ]);
    } catch (err) {
      errorToast(err);
    }
  };

  const switchAccountBtn = agentCapsOf(hostId, info).authMode === 'accounts' && (
    <button
      className="btn small"
      disabled={!connected || busy}
      onClick={openBackupAccounts}
      title={t('switchBackupAccountTitle')}
    >
      <span className="lbl-long">{t('switchBackupAccount')}</span>
      <span className="lbl-short">{t('switchAccountShort')}</span>
    </button>
  );

  if (ar) {
    const name = limitName(ar.limit);
    const left = ar.at - now;
    return (
      // Size container for the breakpoints in styles.css: they follow the dock's own width, which a pinned prompt outline also narrows
      <div className="limit-dock-box">
        <div className="limit-dock" role="status">
          <Icon name="clock" size={14} />
          <span className="limit-dock-text">
            <span>{name ? tLimit('usageLimitReachedWith', { extra: name }) : tLimit('usageLimitReached')}</span>
            <span className="limit-dock-when">
              {left > 0 ? (
                <>
                  <span className="lbl-long">{t('continuesAtIn', { v: fmtAt(ar.at), v2: fmtLeft(left) })}</span>
                  <span className="lbl-short">{t('autoAt', { v: fmtAt(ar.at), v2: fmtLeft(left) })}</span>
                </>
              ) : (
                t('continuing')
              )}
            </span>
          </span>
          {/* Buttons move to their own row when the chat area is narrow (container queries in styles.css) */}
          <div className="limit-dock-actions">
            <button className="btn small" disabled={!connected || busy} onClick={() => act('now')} title={t('sendContinueRightAway')}>
              <span className="lbl-long">{t('continueNow')}</span>
              <span className="lbl-short">{t('continue')}</span>
            </button>
            {switchAccountBtn}
            <button className="btn small" disabled={!connected || busy} onClick={() => handoffSession(hostId, info, { limit: true })} title={t('handOffToAnotherToolTitle')}>
              <span className="lbl-long">{t('handOffToAnotherTool')}</span>
              <span className="lbl-short">{t('switchTool')}</span>
            </button>
            <button className="btn small" disabled={!connected || busy} onClick={() => act('cancel')}>
              {t('cancel')}
            </button>
          </div>
        </div>
      </div>
    );
  }

  const p = paused!;
  const name = limitName(p.limit);
  const resumeAt = limitResumeAt(p.resetsAt);
  const alreadyReset = resumeAt != null && now >= resumeAt;
  const whenText =
    p.resetsAt != null
      ? now < p.resetsAt
        ? t('pausedResetsIn', { v: fmtAt(p.resetsAt), v2: fmtLeft(p.resetsAt - now) })
        : !alreadyReset
          ? t('pausedResetsSoon', { v: fmtLeft(resumeAt! - now) })
          : t('pausedShouldBeReady', { v: fmtAt(p.resetsAt) })
      : t('pausedUnknownReset');

  return (
    <div className="limit-dock-box">
      <div className="limit-dock limit-dock-paused" role="status">
        <Icon name="pause" size={14} />
        <span className="limit-dock-text">
          <span>{name ? t('pausedTitleNamed', { n: p.hits, name }) : t('pausedTitle', { n: p.hits })}</span>
          <span className="limit-dock-when">{whenText}</span>
        </span>
        <div className="limit-dock-actions">
          <button
            className="btn small primary"
            disabled={!connected || busy}
            onClick={() => act('restore', !alreadyReset)}
            title={alreadyReset ? t('restoreAndContinueTitle') : t('restoreAutoResumeTitle')}
          >
            <span className="lbl-long">{alreadyReset ? t('restoreAndContinue') : t('restoreAutoResume')}</span>
            <span className="lbl-short">{alreadyReset ? t('restoreAndContinueShort') : t('restoreShort')}</span>
          </button>
          {!alreadyReset && (
            <button className="btn small" disabled={!connected || busy} onClick={() => act('now')} title={t('sendContinueRightAway')}>
              <span className="lbl-long">{t('continueNow')}</span>
              <span className="lbl-short">{t('continue')}</span>
            </button>
          )}
          {switchAccountBtn}
          <button className="btn small" disabled={!connected || busy} onClick={() => handoffSession(hostId, info, { limit: true })} title={t('handOffToAnotherToolTitle')}>
            <span className="lbl-long">{t('handOffToAnotherTool')}</span>
            <span className="lbl-short">{t('switchTool')}</span>
          </button>
          <button
            className="btn small limit-dock-dismiss"
            disabled={!connected || busy}
            onClick={() => act('dismiss')}
            title={t('dismiss')}
            aria-label={t('dismiss')}
          >
            <Icon name="x" size={13} />
          </button>
        </div>
      </div>
    </div>
  );
}
