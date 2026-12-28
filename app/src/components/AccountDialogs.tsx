// Account manager sub-dialogs: the add chooser, the sign-in dialog (device code / link / paste code / terminal),
// the API key drawer, import and export. Each tool gets its own options and fields (`TOOL_SPEC`).
import { useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useBack } from '../back';
import { readClipboard, writeClipboard } from '../clipboard';
import { getT, trErr, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import {
  computeLoginDialogEmailState,
  isPlaceholderAccountLabel,
  shouldProbeLoginEmail,
} from '../loginDialogState';
import { isUnknownMethod, rpcErrorDetail, type ErrorDetail } from '../rpcError';
import { errorToast, toast } from '../store';
import { rpc } from '../transport';
import {
  resolveAgentDisplay,
  type AccountLoginUpdate,
  type AccountProfileView,
  type ActualAuth,
  type AgentId,
  type ApiKeyConfig,
  type ApiKeyFieldSpec,
  type ToolAccountsSummary,
} from '../types';
import { asIconName, Icon, type IconName } from './Icon';

export const tx = getT('accounts');
const txDyn = (k: string): string => String(tx(k as never));

export async function copyText(text: string) {
  if (await writeClipboard(text)) {
    toast(tx('copied'), 'info');
  }
}

/** How a tool's in-app sign-in works, which decides the login dialog's layout */
export type LoginKind = 'device' | 'link' | 'paste';

/** One entry of the add chooser */
export type AddOption =
  | { kind: 'login'; mode?: string; loginKind: LoginKind; title: string; sub: string; icon: IconName }
  | { kind: 'terminal'; title: string; sub: string; icon: IconName }
  | { kind: 'apiKey'; title: string; sub?: string; icon: IconName }
  | { kind: 'capture'; source?: 'oauth' | 'apiKey'; title: string; sub?: string; icon: IconName }
  | { kind: 'import'; title: string; sub: string; icon: IconName };

interface ApiSpec {
  key: ApiKeyFieldSpec;
  baseUrl?: ApiKeyFieldSpec | null;
  model?: ApiKeyFieldSpec | null;
  authToken?: ApiKeyFieldSpec | null;
  supportsProvider: boolean;
  keyOnly: boolean;
  hintKey?: string | null;
  nameTitleKey?: string | null;
  /** `agents.accounts.test` can check this API key endpoint */
  test: boolean;
}

const DEFAULT_API_SPEC: ApiSpec = {
  key: { advanced: false },
  supportsProvider: false,
  keyOnly: false,
  test: false,
};

function resolveApiSpec(summary?: ToolAccountsSummary): ApiSpec {
  const schema = summary?.authSchema;
  const form = schema?.apiKeyForm;
  if (!form) {
    return { ...DEFAULT_API_SPEC, test: !!schema?.supportsEndpointTest };
  }
  return {
    key: form.key,
    baseUrl: form.baseUrl ?? undefined,
    model: form.model ?? undefined,
    authToken: form.authToken ?? undefined,
    supportsProvider: !!form.supportsProvider,
    keyOnly: !!form.keyOnly,
    hintKey: form.hintKey ?? undefined,
    nameTitleKey: form.nameTitleKey ?? undefined,
    test: !!schema?.supportsEndpointTest,
  };
}

/** The sign-in dialog kind an agent offers in the app, driven by `AgentAuthSchema.loginFlows`. */
export function loginKindOf(_tool: AgentId, mode?: string, summary?: ToolAccountsSummary): LoginKind {
  const flows = summary?.authSchema?.loginFlows;
  if (flows && flows.length > 0) {
    const match =
      (mode ? flows.find((f) => f.mode === mode || f.id === mode) : undefined) ??
      flows.find((f) => f.dialogKind !== 'terminal');
    if (match && match.dialogKind !== 'terminal') return match.dialogKind;
  }
  return 'paste';
}

export function loginTitle(
  tool: AgentId,
  mode?: string,
  summary?: ToolAccountsSummary,
  agentLabel?: string,
) {
  const flows = summary?.authSchema?.loginFlows;
  if (flows && flows.length > 0) {
    const match =
      (mode ? flows.find((f) => f.mode === mode || f.id === mode) : undefined) ??
      flows.find((f) => f.dialogKind !== 'terminal');
    if (match?.titleKey) return txDyn(match.titleKey);
  }
  return tx('loginTitleAgent', { agent: agentLabel || resolveAgentDisplay(tool).label });
}

export const nativeWho = (s?: ToolAccountsSummary) => s?.nativeStatus?.email || s?.nativeStatus?.plan || '';

/** The add chooser's options for an agent, driven by `AgentAuthSchema` + live `nativeStatus`. */
export function addOptions(
  tool: AgentId,
  summary: ToolAccountsSummary | undefined,
  isLocal: boolean,
  agentLabel?: string,
): AddOption[] {
  const ns = summary?.nativeStatus;
  const schema = summary?.authSchema;
  const who = nativeWho(summary);
  const label = agentLabel || resolveAgentDisplay(tool).label;
  const capture: AddOption = {
    kind: 'capture',
    source: ns?.authMethod === 'env_api_key' && ns?.hasLocalOauth ? 'oauth' : undefined,
    title: tx('optCapture'),
    sub: who ? tx('optCaptureWho', { who }) : tx('optCaptureSub', { tool: label }),
    icon: 'download',
  };
  const importOpt: AddOption = { kind: 'import', title: tx('optImport'), sub: tx('optImportSub'), icon: 'upload' };
  const out: AddOption[] = [];

  if (schema) {
    for (const flow of schema.loginFlows ?? []) {
      if (flow.localOnly && !isLocal) continue;
      if (flow.dialogKind === 'terminal') {
        out.push({
          kind: 'terminal',
          title: txDyn(flow.titleKey),
          sub: flow.subtitleKey ? txDyn(flow.subtitleKey) : '',
          icon: asIconName(flow.icon, 'terminal'),
        });
      } else {
        out.push({
          kind: 'login',
          mode: flow.mode ?? undefined,
          loginKind: flow.dialogKind,
          title: txDyn(flow.titleKey),
          sub: flow.subtitleKey ? txDyn(flow.subtitleKey) : '',
          icon: asIconName(flow.icon, 'key'),
        });
      }
    }
    const form = schema.apiKeyForm;
    if (form || summary?.supportsApiKey) {
      const apiTitle = form?.addTitleKey
        ? txDyn(form.addTitleKey)
        : form?.key.label || tx('optApiKey');
      const apiSub = form?.addSubtitleKey ? txDyn(form.addSubtitleKey) : undefined;
      out.push({ kind: 'apiKey', title: apiTitle, sub: apiSub, icon: 'settings' });
    }
  } else if (summary?.supportsApiKey) {
    out.push({ kind: 'apiKey', title: tx('optApiKey'), icon: 'settings' });
  }

  // Agents whose only interactive flow is a terminal guide already end in a capture; offer direct capture once logged in.
  const loginFlows = schema?.loginFlows ?? [];
  const terminalOnlyFlows =
    !!schema && loginFlows.length > 0 && loginFlows.every((f) => f.dialogKind === 'terminal');
  if (!terminalOnlyFlows || ns?.loggedIn) out.push(capture);
  if (ns?.actual && ns.hasLocalOauth)
    out.push({
      kind: 'capture',
      source: 'oauth',
      title: tx('optCaptureCodexOauth'),
      sub: tx('optCaptureCodexOauthSub', { provider: ns.actual.provider }),
      icon: 'download',
    });
  if (ns?.authMethod === 'env_api_key' && !ns.envApiKeyMatchedId) {
    const envVar = schema?.apiKeyForm?.key.env || schema?.apiKeyForm?.key.label || 'API_KEY';
    out.push({
      kind: 'capture',
      source: 'apiKey',
      title: tx('optEnvApiKey', { env: envVar }),
      sub: tx('optEnvApiKeySub', { env: envVar }),
      icon: 'download',
    });
  }
  out.push(importOpt);
  // A login already on the machine but not saved: saving it is the quickest way
  if (ns?.loggedIn && !ns.matchedAccountId) {
    const i = out.indexOf(capture);
    if (i > 0) {
      out.splice(i, 1);
      out.unshift(capture);
    }
  }
  return out;
}

/** A layer inside the account manager (scrim + content); only explicit close actions or Esc / Android back dismiss it (not backdrop clicks) */
export function Layer({
  onClose,
  drawer,
  children,
  wide,
  className,
}: {
  onClose: () => void;
  drawer?: boolean;
  wide?: boolean;
  className?: string;
  children: ReactNode;
}) {
  useBack(true, onClose);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      if (e.key === 'Escape' && !e.defaultPrevented) {
        e.preventDefault();
        onClose();
      }
    };
    // Capture phase so the top layer handles Esc before the modal itself
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [onClose]);
  const cls = drawer ? 'acc-drawer' : ['acc-dlg', wide ? 'wide' : '', className ?? ''].filter(Boolean).join(' ');
  return (
    <div className="acc-layer">
      <div className={cls} role="dialog">
        {children}
      </div>
    </div>
  );
}

function DlgHead({ title, onClose }: { title: ReactNode; onClose: () => void }) {
  return (
    <div className="acc-dlg-head">
      <h3>{title}</h3>
      <button className="icon-btn" title={tx('close')} onClick={onClose}>
        <Icon name="x" size={16} />
      </button>
    </div>
  );
}

export function AddChooser({
  tool,
  agentLabel,
  options,
  onPick,
  onClose,
}: {
  tool: AgentId;
  agentLabel?: string;
  options: AddOption[];
  onPick: (o: AddOption) => void;
  onClose: () => void;
}) {
  useLang();
  const label = agentLabel || resolveAgentDisplay(tool).label;
  return (
    <Layer onClose={onClose}>
      <DlgHead title={tx('addTitle', { tool: label })} onClose={onClose} />
      <div className="acc-opts">
        {options.map((o, i) => (
          <button key={i} type="button" className={`acc-opt ${i === 0 ? 'rec' : ''}`} onClick={() => onPick(o)}>
            <span className="acc-opt-ic">
              <Icon name={o.icon} size={16} />
            </span>
            <span className="acc-opt-text">
              <b>
                {o.title}
                {i === 0 && <span className="acc-chip dark">{tx('recommended')}</span>}
              </b>
              {o.sub && <span className="acc-sub">{o.sub}</span>}
            </span>
            <Icon name="chevron" size={14} />
          </button>
        ))}
      </div>
    </Layer>
  );
}

function Steps({ items, cur }: { items: string[]; cur: number }) {
  return (
    <div className="acc-steps">
      {items.map((s, i) => (
        <span key={s} className="acc-step-wrap">
          {i > 0 && <span className="acc-step-ln" />}
          <span className={`acc-step ${i < cur ? 'done' : i === cur ? 'cur' : ''}`}>
            <i>{i < cur ? <Icon name="check" size={11} /> : i + 1}</i>
            {s}
          </span>
        </span>
      ))}
    </div>
  );
}

const hostOf = (url: string) => {
  try {
    return new URL(url.includes('://') ? url : `https://${url}`).host;
  } catch {
    return url;
  }
};

function isOfficialOpenaiUrl(url: string) {
  const u = url.trim();
  if (!u) return true;
  try {
    const h = new URL(u.includes('://') ? u : `https://${u}`).hostname.toLowerCase();
    return h === 'api.openai.com' || h.endsWith('.api.openai.com');
  } catch {
    return false;
  }
}

function slugProviderId(raw: string) {
  const s = raw
    .trim()
    .replace(/[^A-Za-z0-9_-]+/g, '-')
    .replace(/^[-_]+|[-_]+$/g, '');
  if (!s) return '';
  return /^(openai|amazon-bedrock|amazon-bedrock-runtime|gcp|ollama|lmstudio|ollama-chat)$/i.test(s) ? `${s}-custom` : s;
}

function useNow(active: boolean) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (!active) return;
    const t = setInterval(() => setNow(Date.now()), 15000);
    return () => clearInterval(t);
  }, [active]);
  return now;
}

function CliOutput({ lines }: { lines: string[] }) {
  const [open, setOpen] = useState(false);
  if (!lines.length) return null;
  return (
    <div className="acc-cli">
      <button type="button" className="acc-fold" onClick={() => setOpen((v) => !v)}>
        <Icon name={open ? 'down' : 'chevron'} size={12} /> {tx('cliOutput', { n: lines.length })}
      </button>
      {open && <pre className="acc-log mono small">{lines.join('\n')}</pre>}
    </div>
  );
}

/** Sign-in dialog: the CLI's sign-in in progress, then naming the new account */
export function LoginDialog({
  hostId,
  tool,
  agentLabel,
  mode,
  job,
  loginKind,
  relogin,
  summary,
  isolation,
  supportsQuota = false,
  onRetry,
  onClose,
  onSaved,
  onReload,
}: {
  hostId: string;
  tool: AgentId;
  agentLabel?: string;
  mode?: string;
  job: AccountLoginUpdate | null;
  loginKind: LoginKind;
  /** Signing in again to this account (not a new one) */
  relogin?: AccountProfileView;
  summary?: ToolAccountsSummary;
  isolation?: string;
  /** Whether this agent supports `agents.quota` probing (used to backfill missing emails) */
  supportsQuota?: boolean;
  onRetry: () => void;
  onClose: () => void;
  onSaved: () => void;
  /** Reload the account list (after the quota probe filled in the email) */
  onReload: () => void | Promise<unknown>;
}) {
  useLang();
  const mountedRef = useRef(true);
  const probeReqRef = useRef(0);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const [input, setInput] = useState('');
  const [busy, setBusy] = useState(false);
  const [name, setName] = useState<string | null>(null);
  const [makeDefault, setMakeDefault] = useState(false);
  const running = !job || job.running;
  const now = useNow(running && !!job?.expiresAt);
  const acc = job?.ok && job.accountId ? summary?.accounts.find((a) => a.id === job.accountId) : undefined;
  const accId = acc?.id;
  const [probedAccId, setProbedAccId] = useState<string | null>(null);
  const [probingEmail, setProbingEmail] = useState(false);
  const pendingProbe = shouldProbeLoginEmail({
    accId,
    supportsQuota,
    placeholderLabel: isPlaceholderAccountLabel(acc),
    probedAccId,
  });
  const { waitingEmail, shownName, bannerText, showReadingSpinner } = computeLoginDialogEmailState({
    acc,
    name,
    probingEmail,
    pendingProbe,
  });
  useEffect(() => {
    if (!pendingProbe) return;
    const reqId = ++probeReqRef.current;
    setProbedAccId(accId ?? null);
    setProbingEmail(true);
    void rpc(hostId, 'agents.quota', { agent: tool, tool, accountId: accId, refresh: true })
      .catch(() => {})
      .then(() => Promise.resolve(onReload()).catch(() => {}))
      .finally(() => {
        if (mountedRef.current && probeReqRef.current === reqId) {
          setProbingEmail(false);
        }
      });
  }, [accId, pendingProbe, hostId, tool, onReload]);

  const send = async () => {
    if (!job || !input.trim()) return;
    setBusy(true);
    try {
      await rpc(hostId, 'agents.accounts.loginInput', { jobId: job.jobId, input: input.trim() });
      setInput('');
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };
  const cancel = async () => {
    if (job?.running) await rpc(hostId, 'agents.accounts.loginCancel', { jobId: job.jobId }).catch(() => {});
    onClose();
  };
  const save = async () => {
    if (!acc) return onClose();
    setBusy(true);
    try {
      const label = shownName.trim();
      if (label && label !== acc.label) await rpc(hostId, 'agents.accounts.save', { agent: tool, tool, id: acc.id, label });
      if (makeDefault && !acc.active) await rpc(hostId, 'agents.accounts.activate', { agent: tool, tool, accountId: acc.id });
      toast(tx('savedToast', { label: label || acc.label }), 'info');
      onSaved();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };
  const discard = async () => {
    if (!acc) return onClose();
    setBusy(true);
    try {
      await rpc(hostId, 'agents.accounts.delete', { agent: tool, tool, accountId: acc.id });
      onSaved();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const title = relogin ? tx('loginTitleRelogin', { label: relogin.label }) : loginTitle(tool, mode, summary, agentLabel);
  const label = agentLabel || resolveAgentDisplay(tool).label;
  const steps = [tx('stepChoose'), tx('stepAuthorize'), tx('stepSave')];
  const step = job?.ok ? 2 : 1;
  const url = job?.url ?? undefined;
  const minsLeft = job?.expiresAt ? Math.ceil((job.expiresAt - now) / 60000) : null;
  const failed = job && !job.running && !job.ok;
  // Closing while it runs cancels it; after a success the account is kept as it is
  const close = () => (job?.ok ? onClose() : void cancel());

  return (
    <Layer onClose={close}>
      <DlgHead title={title} onClose={close} />
      <Steps items={steps} cur={failed ? 1 : step} />
      {job?.ok ? (
        <>
          <div className="acc-ok-banner">
            <b>
              <Icon name="check" size={14} /> {tx('loggedIn')}
            </b>
            {showReadingSpinner ? (
              <span className="acc-wait">
                <span className="acc-spin" />
                {tx('readingEmail')}
              </span>
            ) : (
              bannerText && <span>{bannerText}</span>
            )}
          </div>
          <label className="acc-field">
            <span>{tx('nameLabel')}</span>
            <input
              value={shownName}
              placeholder={waitingEmail ? tx('namePlaceholderWait') : tx('fieldNamePlaceholder')}
              onChange={(e) => setName(e.target.value)}
              autoFocus
            />
          </label>
          {acc && !acc.active && (
            <label className="acc-switch">
              <input type="checkbox" checked={makeDefault} onChange={(e) => setMakeDefault(e.target.checked)} />
              <i />
              {tx('setAsDefault', { tool: label })}
            </label>
          )}
          <div className="acc-dlg-foot">
            {!relogin && (
              <button className="btn" disabled={busy} onClick={() => void discard()}>
                {tx('dontSave')}
              </button>
            )}
            <button className="btn primary" disabled={busy} onClick={() => void save()}>
              {tx('save')}
            </button>
          </div>
        </>
      ) : failed ? (
        <>
          <div className="acc-err-box">
            <b>{tx('loginFailed')}</b>
            {(job.error || job.errorDetail) && <span>{trErr(job.error ?? '', job.errorDetail)}</span>}
          </div>
          <CliOutput lines={job.output} />
          <div className="acc-dlg-foot">
            <button className="btn" onClick={onClose}>
              {tx('close')}
            </button>
            <button className="btn primary" onClick={onRetry}>
              {tx('retry')}
            </button>
          </div>
        </>
      ) : (
        <>
          {loginKind === 'device' && (
            <>
              <div>{tx('deviceIntro')}</div>
              <div className="acc-code-big">{job?.code ?? '····-····'}</div>
              <div className="acc-btn-row">
                {url ? (
                  <a className="btn primary grow" href={url} target="_blank" rel="noopener noreferrer">
                    <Icon name="external" size={14} /> {tx('openHost', { host: hostOf(url) })}
                  </a>
                ) : (
                  <button className="btn primary grow" disabled>
                    {tx('loginStarting')}
                  </button>
                )}
                <button className="btn" disabled={!job?.code} onClick={() => job?.code && void copyText(job.code)}>
                  <Icon name="copy" size={14} /> {tx('copyCode')}
                </button>
                <button className="btn" disabled={!url} onClick={() => url && void copyText(url)}>
                  <Icon name="copy" size={14} /> {tx('copyLink')}
                </button>
              </div>
            </>
          )}
          {loginKind === 'link' && (
            <>
              <div>{tx('linkIntro')}</div>
              <div className="acc-btn-row">
                {url ? (
                  <a className="btn primary grow" href={url} target="_blank" rel="noopener noreferrer">
                    <Icon name="external" size={14} /> {tx('openHost', { host: hostOf(url) })}
                  </a>
                ) : (
                  <button className="btn primary grow" disabled>
                    {tx('loginStarting')}
                  </button>
                )}
                <button className="btn" disabled={!url} onClick={() => url && void copyText(url)}>
                  <Icon name="copy" size={14} /> {tx('copyLink')}
                </button>
              </div>
              <div className="acc-hint">{tx('linkRemoteHint')}</div>
            </>
          )}
          {loginKind === 'paste' && (
            <>
              <ol className="acc-ol">
                <li>{tx('pasteStep1')}</li>
                <li>{tx('pasteStep2')}</li>
              </ol>
              <div className="acc-btn-row">
                {url ? (
                  <a className="btn primary grow" href={url} target="_blank" rel="noopener noreferrer">
                    <Icon name="external" size={14} /> {tx('openHost', { host: hostOf(url) })}
                  </a>
                ) : (
                  <button className="btn primary grow" disabled>
                    {tx('loginStarting')}
                  </button>
                )}
                <button className="btn" disabled={!url} onClick={() => url && void copyText(url)}>
                  <Icon name="copy" size={14} /> {tx('copyLink')}
                </button>
              </div>
            </>
          )}
          {(loginKind === 'paste' || job?.needsInput) && (
            <label className="acc-field">
              <span>{job?.needsInput && job.prompt && loginKind !== 'paste' ? `${tx('cliPrompt')} ${job.prompt}` : tx('pasteLabel')}</span>
              <span className="acc-btn-row">
                <input
                  className="grow"
                  value={input}
                  placeholder={tx('pastePlaceholder')}
                  disabled={!job}
                  onChange={(e) => setInput(e.target.value)}
                  onKeyDown={(e) => {
                    if (isImeComposing(e)) return;
                    if (e.key === 'Enter') void send();
                  }}
                />
                <button className="btn primary" disabled={busy || !input.trim() || !job} onClick={() => void send()}>
                  {tx('submit')}
                </button>
              </span>
            </label>
          )}
          {loginKind === 'paste' && <div className="acc-hint">{tx('pasteLocalHint')}</div>}
          <div className="acc-wait">
            <span className="acc-spin" />
            {tx('waitingBrowser')}
            {minsLeft != null && <span>{minsLeft > 0 ? tx('expiresIn', { n: minsLeft }) : tx('expired')}</span>}
          </div>
          {isolation === 'hostActive' && <div className="acc-note">{tx('hostActiveLoginNote', { tool: label })}</div>}
          <CliOutput lines={job?.output ?? []} />
          <div className="acc-dlg-foot">
            <button className="btn" onClick={() => void cancel()}>
              {tx('cancelLogin')}
            </button>
          </div>
        </>
      )}
    </Layer>
  );
}

/** Sign-ins the app can't run (CodeBuddy's /login, Kiro's Google / GitHub / Identity Center): a guide, then capture */
export function TerminalGuide({
  tool,
  agentLabel,
  summary,
  onRecheck,
  onCapture,
  onClose,
  onOpenTerminal,
}: {
  tool: AgentId;
  agentLabel?: string;
  summary?: ToolAccountsSummary;
  onRecheck: () => Promise<void>;
  onCapture: () => void;
  onClose: () => void;
  /** Open a terminal session on the host (leaves the account manager) */
  onOpenTerminal: () => void;
}) {
  useLang();
  const label = agentLabel || resolveAgentDisplay(tool).label;
  const [checking, setChecking] = useState(false);
  const ns = summary?.nativeStatus;
  const matched = ns?.matchedAccountId ? summary?.accounts.find((a) => a.id === ns.matchedAccountId) : undefined;
  const terminalFlow = (summary?.authSchema?.loginFlows ?? []).find((f) => f.dialogKind === 'terminal');
  const cmd = terminalFlow?.terminalCommand || `${tool} login`;
  const titleKey = terminalFlow?.terminalTitleKey || 'terminalTitleCodebuddy';
  const stepKey = terminalFlow?.terminalStepKey || 'terminalStep2Codebuddy';
  const noteKey = terminalFlow?.terminalNoteKey || 'codebuddyIdeNote';
  return (
    <Layer onClose={onClose}>
      <DlgHead title={txDyn(titleKey)} onClose={onClose} />
      <ol className="acc-ol">
        <li>{tx('terminalStep1')}</li>
        <li>
          {txDyn(stepKey)}
          <div className="acc-cmd">
            <code>{cmd}</code>
            <button className="icon-btn" title={tx('copy')} onClick={() => void copyText(cmd)}>
              <Icon name="copy" size={14} />
            </button>
          </div>
        </li>
        <li>{tx('terminalStep3')}</li>
      </ol>
      <div className="acc-strip">
        <span className={`acc-dot ${ns?.loggedIn ? '' : 'g'}`} />
        <span className="grow">
          {matched
            ? tx('terminalSaved', { label: matched.label })
            : ns?.loggedIn
              ? tx('terminalDetected', { who: nativeWho(summary) || label })
              : tx('terminalNotDetected', { tool: label })}
        </span>
        <button
          className="btn xs"
          disabled={checking}
          onClick={() => {
            setChecking(true);
            void onRecheck().finally(() => setChecking(false));
          }}
        >
          <Icon name="refresh" size={12} /> {tx('recheck')}
        </button>
      </div>
      <div className="acc-note warn">{txDyn(noteKey)}</div>
      <div className="acc-dlg-foot">
        <button
          className="btn"
          onClick={onOpenTerminal}
        >
          <Icon name="terminal" size={14} /> {tx('openTerminal')}
        </button>
        <button className="btn primary" disabled={!ns?.loggedIn || !!matched} onClick={onCapture}>
          {tx('optCapture')}
        </button>
      </div>
    </Layer>
  );
}

const REDACTED = '********';
const EMPTY_API: ApiKeyConfig = { apiKey: '', authToken: '', baseUrl: '', defaultModel: '', providerName: '', extraEnv: {} };

interface EnvRow {
  k: string;
  v: string;
}

export interface DrawerTarget {
  /** Editing an existing account; absent: a new API key profile */
  acc?: AccountProfileView;
}

/** Create or edit an account: API key profiles get schema-driven fields, login accounts only name and failover */
export function AccountDrawer({
  hostId,
  tool,
  agentLabel,
  summary,
  target,
  onClose,
  onSaved,
}: {
  hostId: string;
  tool: AgentId;
  agentLabel?: string;
  summary?: ToolAccountsSummary;
  target: DrawerTarget;
  onClose: () => void;
  onSaved: () => void;
}) {
  useLang();
  const agentName = agentLabel || resolveAgentDisplay(tool).label;
  const acc = target.acc;
  const isApi = !acc || acc.authKind === 'apiKey';
  const spec = resolveApiSpec(summary);
  const api = acc?.apiConfig;
  const [label, setLabel] = useState(acc?.label ?? '');
  const [apiKey, setApiKey] = useState(api?.apiKey ?? '');
  const [authToken, setAuthToken] = useState(api?.authToken ?? '');
  const [baseUrl, setBaseUrl] = useState(api?.baseUrl ?? '');
  const [model, setModel] = useState(api?.defaultModel ?? '');
  const [provider, setProvider] = useState(api?.providerName || acc?.actual?.provider || '');
  const [useProvider, setUseProvider] = useState(
    () => !!(api?.providerName || acc?.actual || (spec.supportsProvider && api?.baseUrl && !isOfficialOpenaiUrl(api.baseUrl))),
  );
  const [env, setEnv] = useState<EnvRow[]>(() => Object.entries(api?.extraEnv ?? {}).map(([k, v]) => ({ k, v })));
  const [allow, setAllow] = useState(acc ? acc.allowAutoFailover : false);
  const [reveal, setReveal] = useState(false);
  const [revealing, setRevealing] = useState(false);
  const [unredacted, setUnredacted] = useState<ApiKeyConfig | null>(null);
  const [busy, setBusy] = useState(false);
  const [test, setTest] = useState<{ running?: boolean; ok?: boolean; n?: number; err?: string; errDetail?: ErrorDetail | null } | null>(null);
  const [adv, setAdv] = useState(
    () =>
      !!(
        api?.authToken ||
        Object.keys(api?.extraEnv ?? {}).length ||
        (spec.baseUrl?.advanced && api?.baseUrl) ||
        (spec.model?.advanced && api?.defaultModel)
      ),
  );
  const keyEnv = spec.supportsProvider && useProvider ? acc?.actual?.envKey || spec.key.env || 'OPENAI_API_KEY' : spec.key.env ?? undefined;
  const suggestedProvider = slugProviderId(label) || slugProviderId(hostOf(baseUrl)) || 'custom';
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const config = (forSave = false): ApiKeyConfig => {
    const keepIfUnchanged = (val: string, orig?: string) => {
      const t = val.trim();
      return forSave && acc && unredacted && orig && t === orig ? REDACTED : t;
    };
    return {
      apiKey: keepIfUnchanged(apiKey, unredacted?.apiKey),
      authToken: keepIfUnchanged(authToken, unredacted?.authToken),
      baseUrl: baseUrl.trim(),
      defaultModel: model.trim(),
      providerName: spec.supportsProvider && useProvider ? provider.trim() || suggestedProvider : '',
      extraEnv: Object.fromEntries(
        env
          .filter((r) => r.k.trim())
          .map((r) => {
            const k = r.k.trim();
            const orig = unredacted?.extraEnv?.[k];
            const v = forSave && acc && unredacted && orig !== undefined && r.v === orig && api?.extraEnv?.[k] === REDACTED ? REDACTED : r.v;
            return [k, v];
          }),
      ),
    };
  };

  const toggleReveal = async () => {
    if (reveal) {
      setReveal(false);
      return;
    }
    const needsReveal =
      !!acc &&
      isApi &&
      !unredacted &&
      (apiKey === REDACTED || authToken === REDACTED || env.some((r) => r.v === REDACTED));
    if (!needsReveal || !acc) {
      setReveal(true);
      return;
    }
    if (revealing) return;
    setRevealing(true);
    try {
      let cfg: ApiKeyConfig | undefined;
      try {
        cfg = await rpc<ApiKeyConfig>(hostId, 'agents.accounts.reveal', { agent: tool, tool, accountId: acc.id });
      } catch (e) {
        // Older remote daemons lack reveal: fall back to export
        if (isUnknownMethod(e)) {
          const bundle = await rpc<{ account?: { apiConfig?: ApiKeyConfig | null } }>(hostId, 'agents.accounts.export', {
            agent: tool,
            tool,
            accountId: acc.id,
          });
          cfg = bundle.account?.apiConfig ?? undefined;
        } else {
          throw e;
        }
      }
      if (!mounted.current) return;
      const resolved = cfg ?? EMPTY_API;
      setUnredacted(resolved);
      setApiKey((cur) => (cur === REDACTED ? resolved.apiKey ?? '' : cur));
      setAuthToken((cur) => (cur === REDACTED ? resolved.authToken ?? '' : cur));
      setEnv((rows) =>
        rows.map((r) => {
          if (r.v !== REDACTED) return r;
          const k = r.k.trim();
          return k && resolved.extraEnv && k in resolved.extraEnv ? { ...r, v: resolved.extraEnv[k] } : r;
        }),
      );
      setReveal(true);
    } catch (e) {
      if (mounted.current) errorToast(e);
    } finally {
      if (mounted.current) setRevealing(false);
    }
  };

  const save = async () => {
    setBusy(true);
    try {
      const view = await rpc<AccountProfileView>(hostId, 'agents.accounts.save', {
        agent: tool,
        tool,
        id: acc?.id,
        label: label.trim() || undefined,
        authKind: isApi ? 'apiKey' : 'oauth',
        allowAutoFailover: allow,
        apiConfig: isApi ? config(true) : undefined,
      });
      toast(tx('savedToast', { label: view.label }), 'info');
      onSaved();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };
  const runTest = async () => {
    setTest({ running: true });
    try {
      const r = await rpc<{ ok: boolean; models?: number; error?: string; errorDetail?: ErrorDetail | null }>(hostId, 'agents.accounts.test', {
        agent: tool,
        tool,
        apiConfig: config(),
        accountId: acc?.id,
      });
      setTest(r.ok ? { ok: true, n: r.models ?? 0 } : { ok: false, err: r.error, errDetail: r.errorDetail });
    } catch (e) {
      setTest({ ok: false, err: trErr(e), errDetail: rpcErrorDetail(e) ?? null });
    }
  };
  const pasteKey = async () => {
    const pasted = await readClipboard(true);
    if (pasted) setApiKey(pasted);
  };

  const keyFirstLayout = !!spec.hintKey && !spec.supportsProvider;
  const kindName = spec.key.label ?? (spec.key.titleKey ? txDyn(spec.key.titleKey) : 'API Key');
  const title = acc ? tx('drawerEdit', { label: acc.label }) : tx('drawerNew', { kind: kindName });
  const envTag = (e?: string | null) => (e ? <span className="acc-env">{e}</span> : null);
  const baseUrlEnv = spec.supportsProvider
    ? useProvider
      ? 'config.toml base_url'
      : 'config.toml openai_base_url'
    : spec.baseUrl?.env;
  const onBaseUrlChange = (v: string) => {
    setBaseUrl(v);
    if (spec.supportsProvider && v.trim() && !isOfficialOpenaiUrl(v)) {
      setUseProvider(true);
    }
  };
  const baseUrlLabel = spec.baseUrl?.titleKey ? txDyn(spec.baseUrl.titleKey) : tx('fieldBaseUrl');
  const showBaseUrlOptionalHint = !spec.baseUrl?.titleKey && !(spec.supportsProvider && useProvider);
  const urlField = spec.baseUrl && (
    <label className="acc-field">
      <span>
        {baseUrlLabel} {showBaseUrlOptionalHint && <em>{tx('fieldBaseUrlHint')}</em>}
        {envTag(baseUrlEnv)}
      </span>
      <input
        value={baseUrl}
        placeholder={spec.supportsProvider && useProvider ? 'https://…/v1' : spec.baseUrl.placeholder ?? undefined}
        onChange={(e) => onBaseUrlChange(e.target.value)}
      />
    </label>
  );
  const modelField = spec.model && (
    <label className="acc-field">
      <span>
        {spec.model.titleKey ? txDyn(spec.model.titleKey) : tx('fieldModel')}
        {envTag(spec.model.env)}
      </span>
      <input value={model} placeholder={tx('fieldModelPlaceholder', { tool: agentName })} onChange={(e) => setModel(e.target.value)} />
    </label>
  );

  return (
    <Layer onClose={onClose} drawer>
      <div className="acc-drawer-head">
        <b>{title}</b>
        <span className="grow" />
        <button className="icon-btn" title={tx('close')} onClick={onClose}>
          <Icon name="x" size={16} />
        </button>
      </div>
      <div className="acc-drawer-body">
        {isApi && spec.hintKey && <div className="acc-hint">{txDyn(spec.hintKey)}</div>}
        {isApi && keyFirstLayout && (
          <KeyInput
            label={kindName}
            env={spec.key.env ?? undefined}
            value={apiKey}
            placeholder={spec.key.placeholder ?? undefined}
            reveal={reveal}
            revealing={revealing}
            onReveal={() => void toggleReveal()}
            onPaste={() => void pasteKey()}
            onChange={setApiKey}
          />
        )}
        <label className="acc-field">
          <span>{isApi && spec.nameTitleKey ? txDyn(spec.nameTitleKey) : tx('fieldName')}</span>
          <input value={label} placeholder={tx('fieldNamePlaceholder')} onChange={(e) => setLabel(e.target.value)} />
        </label>
        {!isApi && <div className="acc-hint">{tx('oauthEditHint')}</div>}
        {isApi && !keyFirstLayout && (
          <div className="acc-sec">
            <div className="acc-sec-t">{tx('sectionEndpoint')}</div>
            {spec.supportsProvider && (
              <div className="acc-field">
                <span>{tx('fieldInterface')}</span>
                <div className="acc-seg">
                  <button
                    type="button"
                    className={!useProvider ? 'on' : ''}
                    onClick={() => {
                      setUseProvider(false);
                      if (!isOfficialOpenaiUrl(baseUrl)) setBaseUrl('');
                    }}
                  >
                    {tx('codexKindOfficial')}
                  </button>
                  <button type="button" className={useProvider ? 'on' : ''} onClick={() => setUseProvider(true)}>
                    {tx('codexKindProvider')}
                  </button>
                </div>
              </div>
            )}
            {spec.supportsProvider && useProvider && (
              <label className="acc-field">
                <span>
                  {tx('fieldProvider')} <em>{tx('fieldProviderHint')}</em>
                  {envTag('config.toml model_provider')}
                </span>
                <input value={provider} placeholder={suggestedProvider} onChange={(e) => setProvider(e.target.value)} />
              </label>
            )}
            {spec.supportsProvider && urlField}
            <KeyInput
              label={spec.key.label ?? (spec.key.titleKey ? txDyn(spec.key.titleKey) : tx('fieldApiKey'))}
              env={keyEnv}
              value={apiKey}
              placeholder={spec.key.placeholder ?? undefined}
              reveal={reveal}
              revealing={revealing}
              onReveal={() => void toggleReveal()}
              onPaste={() => void pasteKey()}
              onChange={setApiKey}
            />
            {!spec.supportsProvider && !spec.baseUrl?.advanced && urlField}
            {!spec.model?.advanced && modelField}
            {spec.keyOnly && <div className="acc-hint">{tx('keyOnlyHint', { tool: agentName })}</div>}
            {spec.test && (
              <div className="acc-btn-row">
                <button className="btn xs" disabled={test?.running || !apiKey.trim()} onClick={() => void runTest()}>
                  {tx('testConnection')}
                </button>
                {test && (
                  <span className={`acc-hint ${test.ok === false ? 'err' : test.ok ? 'ok' : ''}`}>
                    {test.running
                      ? tx('testing')
                      : test.ok
                        ? tx('testOk', { n: test.n ?? 0 })
                        : tx('testFail', { err: trErr(test.err ?? '', test.errDetail) })}
                  </span>
                )}
              </div>
            )}
          </div>
        )}
        <div className="acc-sec">
          <div className="acc-sec-t">{tx('sectionFailover')}</div>
          <label className="acc-switch">
            <input type="checkbox" checked={allow} onChange={(e) => setAllow(e.target.checked)} />
            <i />
            {tx('allowFailoverLabel')}
          </label>
        </div>
        {isApi && (
          <>
            <button type="button" className="acc-fold strong" onClick={() => setAdv((v) => !v)}>
              <Icon name={adv ? 'down' : 'chevron'} size={12} /> {tx('advanced')}
            </button>
            {adv && (
              <div className="acc-adv">
                {spec.baseUrl?.advanced && urlField}
                {spec.model?.advanced && modelField}
                {spec.authToken && (
                  <label className="acc-field">
                    <span>
                      {spec.authToken.titleKey ? txDyn(spec.authToken.titleKey) : tx('fieldAuthToken')} <em>{tx('fieldAuthTokenHint')}</em>
                      {envTag(spec.authToken.env)}
                    </span>
                    <input value={authToken} type={reveal ? 'text' : 'password'} onChange={(e) => setAuthToken(e.target.value)} />
                  </label>
                )}
                <div className="acc-field">
                  <span>{tx('fieldExtraEnv')}</span>
                  {env.map((r, i) => (
                    <div key={i} className="acc-kv">
                      <input className="mono" value={r.k} placeholder={tx('envName')} onChange={(e) => setEnv(env.map((x, j) => (j === i ? { ...x, k: e.target.value } : x)))} />
                      <input className="mono" value={r.v} placeholder={tx('envValue')} onChange={(e) => setEnv(env.map((x, j) => (j === i ? { ...x, v: e.target.value } : x)))} />
                      <button className="icon-btn" onClick={() => setEnv(env.filter((_, j) => j !== i))}>
                        <Icon name="x" size={14} />
                      </button>
                    </div>
                  ))}
                  <button type="button" className="acc-link" onClick={() => setEnv([...env, { k: '', v: '' }])}>
                    <Icon name="plus" size={12} /> {tx('addEnv')}
                  </button>
                </div>
              </div>
            )}
          </>
        )}
      </div>
      <div className="acc-drawer-foot">
        <span className="acc-hint grow">{tx('drawerFootHint')}</span>
        <button className="btn" onClick={onClose}>
          {tx('cancel')}
        </button>
        <button
          className="btn primary"
          disabled={
            busy ||
            (isApi && !acc && !apiKey.trim()) ||
            (isApi && spec.supportsProvider && useProvider && !baseUrl.trim() && !acc?.actual?.baseUrl)
          }
          onClick={() => void save()}
        >
          {tx('save')}
        </button>
      </div>
    </Layer>
  );
}

function KeyInput({
  label,
  env,
  value,
  placeholder,
  reveal,
  revealing,
  onReveal,
  onPaste,
  onChange,
}: {
  label: string;
  env?: string;
  value: string;
  placeholder?: string;
  reveal: boolean;
  revealing?: boolean;
  onReveal: () => void;
  onPaste: () => void;
  onChange: (v: string) => void;
}) {
  return (
    <label className="acc-field">
      <span>
        {label}
        {env && env !== label && <span className="acc-env">{env}</span>}
      </span>
      <span className="acc-input-wrap">
        <input className="grow" value={value} type={reveal ? 'text' : 'password'} placeholder={placeholder} autoComplete="off" onChange={(e) => onChange(e.target.value)} />
        <button type="button" className={`icon-btn ${reveal ? 'active' : ''}`} title={tx('reveal')} aria-pressed={reveal} disabled={revealing} onClick={onReveal}>
          <Icon name="eye" size={14} />
        </button>
        <button type="button" className="icon-btn" title={tx('paste')} onClick={onPaste}>
          <Icon name="paste" size={14} />
        </button>
      </span>
    </label>
  );
}

export function ImportDialog({ hostId, onClose, onDone }: { hostId: string; onClose: () => void; onDone: (v: AccountProfileView) => void }) {
  useLang();
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const submit = async () => {
    setBusy(true);
    try {
      const view = await rpc<AccountProfileView>(hostId, 'agents.accounts.import', { bundle: JSON.parse(text) });
      toast(tx('importedToast', { label: view.label }), 'info');
      onDone(view);
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Layer onClose={onClose}>
      <DlgHead title={tx('importTitle')} onClose={onClose} />
      <textarea rows={7} className="mono small" value={text} placeholder={tx('importPlaceholder')} onChange={(e) => setText(e.target.value)} />
      <div className="acc-dlg-foot">
        <label className="btn">
          <Icon name="upload" size={14} /> {tx('loadFile')}
          <input
            type="file"
            accept=".json,application/json"
            style={{ display: 'none' }}
            onChange={(e) => {
              const file = e.target.files?.[0];
              if (file) file.text().then(setText).catch(errorToast);
            }}
          />
        </label>
        <span className="grow" />
        <button className="btn" onClick={onClose}>
          {tx('cancel')}
        </button>
        <button className="btn primary" disabled={busy || !text.trim()} onClick={() => void submit()}>
          {tx('importSubmit')}
        </button>
      </div>
    </Layer>
  );
}

export function ExportDialog({ text, onClose }: { text: string; onClose: () => void }) {
  useLang();
  return (
    <Layer onClose={onClose}>
      <DlgHead title={tx('exportTitle')} onClose={onClose} />
      <div className="acc-note warn">{tx('exportWarn')}</div>
      <textarea rows={8} className="mono small" readOnly value={text} />
      <div className="acc-dlg-foot">
        <button className="btn primary" onClick={() => void copyText(text)}>
          <Icon name="copy" size={14} /> {tx('copy')}
        </button>
      </div>
    </Layer>
  );
}

/** Codex: which provider config.toml selects and where its key comes from */
export function ActualAuthLines({ a, oauthUnused }: { a: ActualAuth; oauthUnused: boolean }) {
  useLang();
  return (
    <>
      <div className="small">
        {a.baseUrl ? tx('actualProviderLine', { provider: a.provider, url: a.baseUrl }) : tx('actualProviderLineNoUrl', { provider: a.provider })}
      </div>
      {a.method === 'providerApiKey' && a.envKey && (
        <div className={a.keySet ? 'muted small' : 'acc-warn small'}>
          {a.keySet ? tx('actualKeyFromEnv', { env: a.envKey }) : tx('actualKeyMissing', { env: a.envKey })}
        </div>
      )}
      {a.method === 'providerOpenaiAuth' && <div className="muted small">{tx('actualOpenaiAuthLine')}</div>}
      {oauthUnused && a.method !== 'providerOpenaiAuth' && <div className="muted small">{tx('actualOauthUnused')}</div>}
    </>
  );
}

/** Short name for what a Codex custom provider authenticates with */
export function actualMethodLabel(a: ActualAuth) {
  return a.method === 'providerApiKey'
    ? tx('actualProviderApiKey', { provider: a.provider })
    : a.method === 'providerOpenaiAuth'
      ? tx('actualProviderOpenaiAuth', { provider: a.provider })
      : tx('actualProviderNoAuth', { provider: a.provider });
}

export const useMemoLang = <T,>(f: () => T, deps: unknown[]) => {
  const lang = useLang();
  // eslint-disable-next-line react-hooks/exhaustive-deps
  return useMemo(f, [lang, ...deps]);
};
