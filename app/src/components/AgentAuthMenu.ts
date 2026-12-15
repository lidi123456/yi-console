import {
  buildAccountsMenuItems,
  buildProviderAuthMenuItems,
  formatProviderCredentialLabel,
  hasAgentAuth,
  shouldAutoContinueAfterProviderSwitch,
} from '../agentAuthMenu';
import { getT } from '../i18n';
import { errorToast, notifyModelsUpdated, sessionInfo, toast } from '../store';
import { rpc } from '../transport';
import type {
  AccountProfileView,
  AgentCapabilities,
  ProviderAuthSummary,
  ProviderCredentialView,
  SessionInfo,
  ToolAccountsSummary,
  ToolKind,
} from '../types';
import { openAccountManager } from './AccountManagerModal';
import { openMenu } from './Overlay';

let openMenuSeq = 0;

/** Cancel any in-flight `openAgentAuthMenu` fetch (e.g. when switching host, agent, session, or unmounting). */
export function cancelAgentAuthMenu(): void {
  openMenuSeq++;
}

export interface OpenAgentAuthMenuOpts {
  hostId: string;
  agentId: string;
  legacyTool: ToolKind;
  caps: Pick<AgentCapabilities, 'authMode' | 'providerMultiCredential'>;
  anchor: { clientX: number; clientY: number };
  /** Present when invoked inside an existing session (in-place switch + session-scoped account manager). */
  session?: Pick<SessionInfo, 'id' | 'accountId' | 'model' | 'status' | 'autoResume' | 'autoResumePaused'>;
  /** Preloaded accounts list for `authMode === 'accounts'` (opens synchronously when provided). */
  preloadedAccounts?: readonly AccountProfileView[];
  /** Currently selected account ID in pre-session pickers (`NewSession`, `NoteAiSidePane`). */
  selectedAccountId?: string | null;
  /** Active model ID (`session.model` or pre-session `model`) used to prioritize matching provider credentials. */
  activeModel?: string | null;
  /** Pre-session account selection callback (`authMode === 'accounts'`). */
  onPickAccountId?: (accountId: string) => void;
  /** When true (e.g. `LimitDock`), switching also triggers an immediate resume on the rate-limited session. */
  autoContinue?: boolean;
  /** Optional busy-state toggle while a switch RPC is running. */
  onBusy?: (busy: boolean) => void;
  /** Optional liveness guard checked before opening menus, showing errors, or mutating pre-session selection. */
  isValid?: () => boolean;
  /** Localized label for the "Manage Accounts…" footer item. */
  manageLabel: string;
}

/**
 * Open a unified, capability-driven account / credential quick menu for any AI agent whose
 * `capabilities.authMode !== 'none'`. Branches exclusively on `authMode` and `providerMultiCredential`.
 */
export async function openAgentAuthMenu(opts: OpenAgentAuthMenuOpts): Promise<void> {
  if (!hasAgentAuth(opts.caps)) return;
  const seq = ++openMenuSeq;
  const stillValid = () => seq === openMenuSeq && (!opts.isValid || opts.isValid());
  const tSession = getT('sessionView');
  const tLimit = getT('limitDock');
  const tAccounts = getT('accounts');

  const openManager = () =>
    openAccountManager({
      hostId: opts.hostId,
      tool: opts.agentId as ToolKind,
      ...(opts.session ? { sessionId: opts.session.id, accountId: opts.session.accountId } : {}),
    });

  if (opts.caps.authMode === 'accounts') {
    try {
      let accounts: readonly AccountProfileView[];
      if (opts.preloadedAccounts !== undefined) {
        accounts = opts.preloadedAccounts;
      } else {
        const res = await rpc<{ agents?: ToolAccountsSummary[]; tools: ToolAccountsSummary[] }>(
          opts.hostId,
          'agents.accounts.list',
          {
            agent: opts.agentId,
            tool: opts.legacyTool,
            checkNative: false,
          },
        );
        if (!stillValid()) return;
        accounts = (res.agents ?? res.tools)?.[0]?.accounts ?? [];
      }

      if (!stillValid()) return;
      const activeAccountId = opts.session ? opts.session.accountId : opts.selectedAccountId;
      const items = buildAccountsMenuItems({
        accounts,
        activeAccountId,
        manageLabel: opts.manageLabel,
        onManage: openManager,
        onSelect: (acc) => {
          if (!opts.session) {
            if (!opts.isValid || opts.isValid()) opts.onPickAccountId?.(acc.id);
            return;
          }
          const sid = opts.session.id;
          const curAccId = opts.session.accountId;
          void (async () => {
            opts.onBusy?.(true);
            try {
              const switching = acc.id !== curAccId;
              const updated = await rpc<SessionInfo>(opts.hostId, 'session.switchAccount', {
                sessionId: sid,
                accountId: acc.id,
                ...(opts.autoContinue && switching ? { autoContinue: true } : {}),
              });
              if (opts.autoContinue) {
                toast(
                  switching && (updated.status === 'running' || updated.status === 'starting')
                    ? tLimit('switchedBackupAccountContinuing', { label: acc.label })
                    : tLimit('switchedBackupAccount', { label: acc.label }),
                  'info',
                );
              } else {
                toast(tSession('switchedAccount', { label: acc.label }), 'info');
              }
            } catch (err) {
              errorToast(err);
            } finally {
              opts.onBusy?.(false);
            }
          })();
        },
      });
      openMenu(opts.anchor, items);
    } catch (err) {
      if (stillValid()) errorToast(err);
    }
    return;
  }

  if (opts.caps.authMode === 'providerAuth') {
    try {
      const summary = await rpc<ProviderAuthSummary>(opts.hostId, 'agents.accounts.providers.list', {
        agent: opts.agentId,
        tool: opts.legacyTool,
      });
      if (!stillValid()) return;

      const onSwitch = (cred: ProviderCredentialView) => {
        void (async () => {
          opts.onBusy?.(true);
          try {
            await rpc<ProviderAuthSummary>(opts.hostId, 'agents.accounts.providers.switch', {
              agent: opts.agentId,
              tool: opts.legacyTool,
              providerId: cred.providerId,
              credentialId: cred.id,
            });
            rpc(opts.hostId, 'agents.models', {
              agent: opts.agentId,
              tool: opts.legacyTool,
              refresh: true,
            })
              .then(() => notifyModelsUpdated(opts.hostId, opts.agentId))
              .catch(() => {});

            if (opts.autoContinue && opts.session) {
              const live = sessionInfo(opts.hostId, opts.session.id) ?? opts.session;
              const waitingLimit = !!(live.autoResume || live.autoResumePaused);
              const canContinue =
                waitingLimit &&
                shouldAutoContinueAfterProviderSwitch(
                  live.model ?? opts.activeModel,
                  cred.providerId,
                  live.status,
                );
              let continued = false;
              if (canContinue) {
                try {
                  await rpc(opts.hostId, 'session.autoResume', {
                    sessionId: opts.session.id,
                    action: 'now',
                  });
                  const after = sessionInfo(opts.hostId, opts.session.id);
                  continued =
                    !after ||
                    (after.status !== 'waiting-permission' &&
                      after.status !== 'exited' &&
                      after.status !== 'error');
                } catch {
                  // Auto-resume may have already cleared; credential switch itself succeeded.
                }
              }
              toast(
                continued
                  ? tLimit('switchedBackupAccountContinuing', { label: formatProviderCredentialLabel(cred) })
                  : tAccounts('providerSwitched', { provider: cred.providerName, label: cred.label }),
                'info',
              );
            } else {
              toast(tAccounts('providerSwitched', { provider: cred.providerName, label: cred.label }), 'info');
            }
          } catch (err) {
            errorToast(err);
          } finally {
            opts.onBusy?.(false);
          }
        })();
      };

      const items = buildProviderAuthMenuItems({
        credentials: summary.credentials ?? [],
        providerMultiCredential: opts.caps.providerMultiCredential,
        activeModel: opts.activeModel ?? opts.session?.model,
        manageLabel: opts.manageLabel,
        onSwitch,
        onManage: openManager,
      });
      openMenu(opts.anchor, items);
    } catch (err) {
      if (stillValid()) errorToast(err);
    }
  }
}
