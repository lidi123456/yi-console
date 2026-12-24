import { useCallback, useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT, trErr } from '../i18n';
import { isUnknownMethod } from '../rpcError';
import { agentCapsOf, errorToast, hostAgents, hostStatus, onAccountsUpdated, toast } from '../store';
import { rpc } from '../transport';
import { isAiSession, resolveSessionBadge, sessionAgentId, sessionToolLabel, type Quota, type SessionInfo, type ToolKind, type ToolQuotasGroup, type ToolsQuotasResponse } from '../types';
import { fmtTokens } from '../util';
import { isAccountManagerOpen, openAccountManager } from './AccountManagerModal';
import { Icon, ToolBadge } from './Icon';
import { QuotaBody, quotaErrText as errText } from './QuotaBody';

const t = getT('usageDialog');

/** "Usage" on the session page: how much this session used, and how much quota is left on this tool account */
export function UsageDialog({ hostId, info, onClose }: { hostId: string; info: SessionInfo; onClose: () => void }) {
  const [quota, setQuota] = useState<Quota | string | null | undefined>(undefined);
  const [allGroup, setAllGroup] = useState<ToolQuotasGroup | null>(null);
  const [switchingId, setSwitchingId] = useState<string | null>(null);
  const reqRef = useRef(0);
  useBack(true, onClose);
  const load = useCallback(
    (refresh: boolean, refreshInactive = false) => {
      const reqId = ++reqRef.current;
      const stale = () => reqRef.current !== reqId;
      const agentId = sessionAgentId(info) ?? info.tool;
      const caps = agentCapsOf(hostId, info);
      const loadSingle = () => {
        rpc<Quota>(hostId, 'agents.quota', { agent: agentId, tool: info.tool, accountId: info.accountId ?? undefined, refresh })
          .then((q) => {
            if (!stale()) setQuota(q);
          })
          .catch((e) => {
            if (!stale()) setQuota(errText(e));
          });
      };
      setQuota(undefined);
      if (!caps.quota) {
        setAllGroup(null);
        setQuota(null);
        return;
      }
      if (caps.authMode !== 'accounts') {
        setAllGroup(null);
        loadSingle();
        return;
      }
      rpc<ToolsQuotasResponse>(hostId, 'agents.quotas', { agent: agentId, tool: info.tool, refresh, refreshInactive })
        .then((r) => {
          if (stale()) return;
          const group = (r.agents ?? r.tools)?.[0] ?? null;
          setAllGroup(group);
          if (!group) {
            loadSingle();
            return;
          }
          if (group.accounts.length > 0) {
            const entry = info.accountId
              ? group.accounts.find((a) => a.accountId === info.accountId)
              : group.accounts.find((a) => a.accountId === group.activeAccountId) ??
                group.accounts.find((a) => a.active) ??
                group.accounts[0];
            if (!entry) {
              loadSingle();
            } else {
              setQuota(
                entry.error || entry.errorDetail
                  ? trErr(entry.error ?? '', entry.errorDetail)
                  : entry.quota ?? null,
              );
            }
          } else if (group.error || group.errorDetail) {
            setQuota(trErr(group.error ?? '', group.errorDetail));
          } else if (group.nativeQuota) {
            setQuota(group.nativeQuota);
          } else {
            loadSingle();
          }
        })
        .catch((e) => {
          if (stale()) return;
          if (isUnknownMethod(e)) loadSingle();
          else setQuota(errText(e));
        });
    },
    [hostId, info.agent, info.tool, info.acpAgentId, info.accountId],
  );
  useEffect(() => load(false, false), [load]);
  useEffect(() => {
    const agentId = sessionAgentId(info) ?? info.tool;
    const off = onAccountsUpdated((h, updatedTool) => {
      if (h === hostId && (!updatedTool || updatedTool === agentId || updatedTool === info.tool)) load(false, false);
    });
    return off;
  }, [hostId, info.agent, info.tool, info.acpAgentId, load]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !e.defaultPrevented && !isAccountManagerOpen()) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const u = info.usage;
  const total = u.inputTokens + u.outputTokens + u.cacheReadTokens + u.cacheWriteTokens;
  const caps = agentCapsOf(hostId, info);
  const usageMode = caps.sessionUsageMode ?? 'tokens';
  const agentsList = hostAgents(hostId);
  const acpAgents = hostStatus(hostId).hello?.acpAgents;
  const agentLabel = sessionToolLabel(info, acpAgents, agentsList);
  const noTokens = total === 0 && u.credits === 0 && (usageMode === 'none' || info.mode === 'terminal');
  const creditsOnly = !noTokens && total === 0 && (u.credits > 0 || usageMode === 'credits');
  const rows: [string, string][] = creditsOnly
    ? []
    : [
        [t('input'), fmtTokens(u.inputTokens)],
        [t('output'), fmtTokens(u.outputTokens)],
        [t('cacheRead'), fmtTokens(u.cacheReadTokens)],
        [t('cacheWrite'), fmtTokens(u.cacheWriteTokens)],
        [t('total'), fmtTokens(total)],
      ];
  if (u.costUsd) rows.push([t('cost'), `$${u.costUsd.toFixed(u.costUsd < 1 ? 3 : 2)}`]);
  if (u.credits || creditsOnly) rows.push(['Credits', u.credits.toFixed(2)]);
  if (info.contextPercent != null) rows.push([t('context'), `${Math.round(info.contextPercent)}%`]);
  if (info.model) rows.push([t('model'), info.model]);

  return createPortal(
    <div className="modal-bg usage-dlg-bg" onClick={onClose}>
      <div className="modal usage-dlg" onClick={(e) => e.stopPropagation()}>
        <div className="modal-head">
          <h3>{t('usage')}</h3>
          <button className="icon-btn" onClick={onClose}>
            <Icon name="x" />
          </button>
        </div>
        <div className="card-title">{t('thisSession')}</div>
        {noTokens ? (
          <div className="muted small">
            {info.mode === 'terminal'
              ? t('terminalModeDoesNotReport')
              : t('agentDoesNotReportPerTurn', { agent: agentLabel })}
          </div>
        ) : (
          <>
            <div className="usage-grid">
              {rows.map(([k, v]) => (
                <div key={k} className="usage-cell">
                  <span className="muted small">{k}</span>
                  <b className="truncate" title={v}>
                    {v}
                  </b>
                </div>
              ))}
            </div>
            {creditsOnly && (
              <div className="muted small" style={{ marginTop: 6 }}>
                {t('billedInCreditsNote')}
              </div>
            )}
          </>
        )}
        {isAiSession(info) && (() => {
          const quotaObj = typeof quota === 'object' ? quota : null;
          const accountBadge =
            info.accountLabel ||
            (quotaObj?.accountLabel && quotaObj.accountLabel !== quotaObj.account?.email ? quotaObj.accountLabel : null);
          // Exclude the account already displayed above (explicit session account, or resolved default/active account)
          const shownAccountId =
            info.accountId ??
            quotaObj?.accountId ??
            allGroup?.activeAccountId ??
            allGroup?.accounts.find((a) => a.active)?.accountId ??
            allGroup?.accounts[0]?.accountId ??
            null;
          const otherAccounts = allGroup ? allGroup.accounts.filter((acc) => acc.accountId !== shownAccountId) : [];
          const badge = resolveSessionBadge(info, agentsList, acpAgents);
          const authMode = caps.authMode;
          return (
            <>
              <div className="card-title row usage-quota-head">
                <ToolBadge tool={badge.tool} size={16} label={badge.label} color={badge.color} />
                <span style={{ whiteSpace: 'nowrap' }}>{agentLabel} {t('quota')}</span>
                <span className="grow" />
                <span className="usage-quota-acts">
                  {authMode !== 'none' && (
                    <button
                      className="btn xs"
                      onClick={() =>
                        openAccountManager({
                          hostId,
                          tool: (sessionAgentId(info) ?? info.tool) as ToolKind,
                          sessionId: info.id,
                          accountId: info.accountId,
                        })
                      }
                    >
                      <Icon name="key" size={12} /> {t('manageAccounts')}
                    </button>
                  )}
                  <button
                    className="btn xs icon-only"
                    title={t('refresh')}
                    aria-label={t('refresh')}
                    disabled={quota === undefined}
                    onClick={() => load(true, false)}
                  >
                    <Icon name="refresh" size={12} />
                  </button>
                </span>
              </div>
              {(accountBadge || (quotaObj && (quotaObj.account?.plan || quotaObj.account?.email))) && (
                <div className="row usage-quota-sub">
                  {accountBadge && <span className="acc-badge acc-badge-accent">{accountBadge}</span>}
                  {quotaObj && (quotaObj.account?.plan || quotaObj.account?.email) && (
                    <span className="muted small" style={{ wordBreak: 'break-all' }}>
                      {[quotaObj.account.plan, quotaObj.account.email].filter(Boolean).join(' · ')}
                    </span>
                  )}
                </div>
              )}
              <div className="quota">
                <QuotaBody q={quota} />
              </div>
              {otherAccounts.length > 0 && (
                <div className="usage-all-accounts">
                  <div className="row" style={{ marginTop: 12, marginBottom: 6, gap: 6 }}>
                    <span className="card-title" style={{ margin: 0 }}>
                      {shownAccountId ? t('otherAccountsQuota') : t('allAccountsQuota')}
                    </span>
                    <span className="grow" />
                    {allGroup?.oauthIsolation === 'hostActive' &&
                      otherAccounts.some((acc) => acc.isolation === 'hostActive' && !acc.active) && (
                        <button className="btn xs" disabled={quota === undefined} onClick={() => load(true, true)}>
                          {t('probeAll')}
                        </button>
                      )}
                  </div>
                  <div className="quota-accounts">
                    {otherAccounts.map((acc) => (
                      <div key={acc.accountId} className="quota-acc">
                        <div className="row small" style={{ gap: 6, flexWrap: 'wrap' }}>
                          <strong>{acc.label}</strong>
                          <span className="acc-badge">{acc.authKind === 'apiKey' ? 'API' : 'OAuth'}</span>
                          <span className="grow" />
                          <button
                            className="btn xs"
                            disabled={switchingId === acc.accountId}
                            onClick={async () => {
                              setSwitchingId(acc.accountId);
                              try {
                                await rpc(hostId, 'session.switchAccount', {
                                  sessionId: info.id,
                                  accountId: acc.accountId,
                                });
                                toast(t('switchedAccount', { label: acc.label }), 'info');
                              } catch (e) {
                                errorToast(e);
                              } finally {
                                setSwitchingId(null);
                              }
                            }}
                          >
                            {t('switchToThisAccount')}
                          </button>
                        </div>
                        <QuotaBody
                          q={
                            acc.error || acc.errorDetail
                              ? trErr(acc.error ?? '', acc.errorDetail)
                              : acc.quota ?? undefined
                          }
                        />
                      </div>
                    ))}
                  </div>
                </div>
              )}
            </>
          );
        })()}
      </div>
    </div>,
    document.body,
  );
}
