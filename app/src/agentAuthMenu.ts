import type { IconName } from './components/Icon.tsx';
import {
  findAgentInfo,
  type AccountProfileView,
  type AgentCapabilities,
  type AgentInfo,
  type ProviderCredentialView,
  type SessionStatus,
  type ToolInfo,
  type ToolKind,
} from './types.ts';

export type AuthMenuEntry =
  | {
      label: string;
      icon?: IconName;
      hint?: string;
      active?: boolean;
      run: () => void;
    }
  | '-';

/** True whenever an AI agent exposes any authentication/credential management capability (`accounts` or `providerAuth`). */
export function hasAgentAuth(caps: Pick<AgentCapabilities, 'authMode'> | null | undefined): boolean {
  return !!caps && caps.authMode !== 'none';
}

export interface ResolveAgentAuthLabelOpts {
  caps: Pick<AgentCapabilities, 'authMode'>;
  /** Live `hello.agents` snapshot (Protocol v2). */
  agents?: readonly AgentInfo[];
  /** Legacy `hello.tools` fallback (Protocol v1). */
  tools?: readonly ToolInfo[];
  /** Canonical agent identifier (`sessionAgentId(info) ?? info.tool`, or selected agent id). */
  agentId: string;
  /** Legacy tool kind used only as fallback when `hello.agents` is unavailable. */
  legacyTool?: ToolKind;
  /** Explicit account label bound to an active session (`info.accountLabel`). */
  sessionAccountLabel?: string | null;
  /** Selected account label from a pre-session account summary (`authMode === 'accounts'`). */
  selectedAccountLabel?: string | null;
  /** Fallback label when no explicit account or provider credential summary is active. */
  defaultLabel: string;
}

/** Resolve the unified compact label shown on session headers, composer chips, and status bars. */
export function resolveAgentActiveAuthLabel(opts: ResolveAgentAuthLabelOpts): string {
  if (opts.caps.authMode === 'accounts') {
    return opts.sessionAccountLabel || opts.selectedAccountLabel || opts.defaultLabel;
  }
  if (opts.caps.authMode === 'providerAuth') {
    const fromAgent = findAgentInfo(opts.agents, opts.agentId)?.activeAccountLabel;
    if (fromAgent) return fromAgent;
    const fromTool = opts.legacyTool ? opts.tools?.find((t) => t.kind === opts.legacyTool)?.activeAccountLabel : undefined;
    return fromTool || opts.defaultLabel;
  }
  return opts.defaultLabel;
}

/** Format the secondary hint text for a managed account profile item. */
export function formatAccountHint(acc: Pick<AccountProfileView, 'authKind' | 'identity'>): string {
  return [acc.authKind === 'apiKey' ? 'API' : 'OAuth', acc.identity.email].filter(Boolean).join(' · ');
}

/** Format a concise menu label for a provider credential without repeating the provider name. */
export function formatProviderCredentialLabel(cred: Pick<ProviderCredentialView, 'providerName' | 'label'>): string {
  const provider = cred.providerName.trim();
  const label = cred.label.trim();
  if (!label) return provider;
  if (!provider) return label;
  const lowProvider = provider.toLowerCase();
  const lowLabel = label.toLowerCase();
  if (
    lowLabel === lowProvider ||
    (lowLabel.startsWith(lowProvider) && /[\s·:(\/-]/.test(lowLabel[lowProvider.length] ?? ''))
  ) {
    return label;
  }
  return `${provider} · ${label}`;
}

/** Format the secondary hint text for a provider credential item. */
export function formatProviderCredentialHint(cred: Pick<ProviderCredentialView, 'authType' | 'keyPreview'>): string {
  const kind = cred.authType === 'key' ? 'API' : cred.authType === 'oauth' ? 'OAuth' : cred.authType;
  return [kind, cred.keyPreview].filter(Boolean).join(' · ');
}

/** Extract the lowercase provider prefix from a `provider/model` identifier, if present. */
export function extractModelProviderPrefix(model: string | null | undefined): string | null {
  const raw = model?.trim();
  if (!raw) return null;
  const slash = raw.indexOf('/');
  if (slash <= 0) return null;
  return raw.slice(0, slash).toLowerCase();
}

/**
 * Decide whether switching a provider credential in `LimitDock` should automatically trigger
 * `session.autoResume({ action: 'now' })`: only when the session is not already busy and either
 * has no explicit `provider/model` prefix or matches the switched provider.
 */
export function shouldAutoContinueAfterProviderSwitch(
  activeModel: string | null | undefined,
  switchedProviderId: string,
  sessionStatus?: SessionStatus | null,
): boolean {
  if (sessionStatus === 'running' || sessionStatus === 'starting' || sessionStatus === 'waiting-permission') {
    return false;
  }
  const prefix = extractModelProviderPrefix(activeModel);
  return !prefix || prefix === switchedProviderId.toLowerCase();
}

/** Stably prioritize credentials matching the active `provider/model` prefix so relevant credentials appear first. */
export function orderProviderCredentials(
  credentials: readonly ProviderCredentialView[],
  activeModel?: string | null,
): ProviderCredentialView[] {
  const prefix = extractModelProviderPrefix(activeModel);
  if (!prefix) return [...credentials];
  const matching: ProviderCredentialView[] = [];
  const rest: ProviderCredentialView[] = [];
  for (const cred of credentials) {
    if (cred.providerId.toLowerCase() === prefix) matching.push(cred);
    else rest.push(cred);
  }
  return [...matching, ...rest];
}

/** Build dropdown menu entries for `authMode === 'accounts'` agents. */
export function buildAccountsMenuItems(opts: {
  accounts: readonly AccountProfileView[];
  activeAccountId?: string | null;
  manageLabel: string;
  onSelect: (acc: AccountProfileView) => void;
  onManage: () => void;
}): AuthMenuEntry[] {
  const items: AuthMenuEntry[] = opts.accounts.map((acc) => ({
    label: acc.label,
    hint: formatAccountHint(acc) || undefined,
    active: acc.id === opts.activeAccountId,
    run: () => opts.onSelect(acc),
  }));
  if (items.length > 0) items.push('-');
  items.push({ label: opts.manageLabel, icon: 'key', run: opts.onManage });
  return items;
}

/** Build dropdown menu entries for `authMode === 'providerAuth'` agents purely from capabilities. */
export function buildProviderAuthMenuItems(opts: {
  credentials: readonly ProviderCredentialView[];
  providerMultiCredential: boolean;
  activeModel?: string | null;
  manageLabel: string;
  onSwitch: (cred: ProviderCredentialView) => void;
  onManage: () => void;
}): AuthMenuEntry[] {
  const ordered = orderProviderCredentials(opts.credentials, opts.activeModel);
  const items: AuthMenuEntry[] = ordered.map((cred) => ({
    label: formatProviderCredentialLabel(cred),
    hint: formatProviderCredentialHint(cred) || undefined,
    active: cred.active,
    run: () => {
      if (!cred.active && opts.providerMultiCredential) opts.onSwitch(cred);
      else opts.onManage();
    },
  }));
  if (items.length > 0) items.push('-');
  items.push({ label: opts.manageLabel, icon: 'key', run: opts.onManage });
  return items;
}
