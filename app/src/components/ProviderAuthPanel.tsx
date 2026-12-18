// Multi-provider credential management panel inside AccountManagerModal (OpenCode and Pi).
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { getT, trErr, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import { errorToast, notifyModelsUpdated, onAccountLogin, onAccountsUpdated, toast, useStore } from '../store';
import { rpc } from '../transport';
import {
  agentCaps,
  resolveAgentDisplay,
  type AccountLoginUpdate,
  type AgentId,
  type ProviderAuthField,
  type ProviderAuthMethod,
  type ProviderAuthSummary,
  type ProviderAuthUiHints,
  type ProviderCatalogEntry,
  type ProviderCredentialView,
} from '../types';
import { Icon, ToolBadge } from './Icon';
import { askConfirm } from './Overlay';
import { openTerminal } from './SessionActions';
import { ExportDialog, Layer, copyText } from './AccountDialogs';

const tx = getT('accounts');
const txDyn = (k: string): string => String(tx(k as never));

const AVATAR_COLORS = ['#0969da', '#8250df', '#bf8700', '#1a7f37', '#cf222e', '#6e7781', '#bc4c00', '#1b7c83'];
function avatarColor(s: string) {
  let h = 0;
  for (const c of s) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return AVATAR_COLORS[h % AVATAR_COLORS.length];
}

type SubLayer =
  | { k: 'add'; presetProviderId?: string }
  | { k: 'login'; providerId: string; providerName: string; method: string; answers?: Record<string, string> }
  | { k: 'import' }
  | { k: 'export'; text: string };

export function ProviderAuthPanel({
  hostId,
  tool,
  onClose,
  onCountChange,
  onLayerChange,
}: {
  hostId: string;
  tool: AgentId;
  onClose: () => void;
  onCountChange?: (tool: AgentId, count: number) => void;
  onLayerChange?: (open: boolean) => void;
}) {
  const [, lang] = useLang();
  const hostAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const agentDisplay = resolveAgentDisplay(tool, hostAgents);
  const agentLabel = agentDisplay.label;
  const caps = agentCaps(tool, hostAgents);
  const [summary, setSummary] = useState<ProviderAuthSummary | null>(null);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [layer, setLayer] = useState<SubLayer | null>(null);
  const [loginJob, setLoginJob] = useState<AccountLoginUpdate | null>(null);
  const mountedRef = useRef(true);
  const reqRef = useRef(0);
  const loginReqSeqRef = useRef(0);
  const loginCancelledRef = useRef(false);
  const onCountChangeRef = useRef(onCountChange);
  onCountChangeRef.current = onCountChange;
  const onLayerChangeRef = useRef(onLayerChange);
  onLayerChangeRef.current = onLayerChange;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      onLayerChangeRef.current?.(false);
    };
  }, []);

  useEffect(() => {
    onLayerChangeRef.current?.(!!layer);
  }, [layer]);

  const refreshModelsBg = useCallback(() => {
    rpc(hostId, 'agents.models', { agent: tool, tool, refresh: true })
      .then(() => notifyModelsUpdated(hostId, tool))
      .catch(() => {});
  }, [hostId, tool]);

  const load = useCallback(async () => {
    const reqId = ++reqRef.current;
    setLoading(true);
    try {
      const res = await rpc<ProviderAuthSummary>(hostId, 'agents.accounts.providers.list', { agent: tool, tool });
      if (!mountedRef.current || reqRef.current !== reqId) return;
      setSummary(res);
      onCountChangeRef.current?.(tool, res.credentials.length);
      const running = (res.logins ?? []).find((j) => (j.agent ?? j.tool) === tool && j.running);
      if (running && !loginCancelledRef.current) {
        const pid = running.providerId ?? '';
        const cat = res.catalog.find((c) => c.id === pid);
        setLoginJob((cur) => (cur && cur.jobId === running.jobId ? cur : running));
        setLayer((cur) => cur ?? { k: 'login', providerId: pid, providerName: cat?.name ?? pid, method: running.mode });
      }
    } catch (e) {
      if (mountedRef.current && reqRef.current === reqId) errorToast(e);
    } finally {
      if (mountedRef.current && reqRef.current === reqId) setLoading(false);
    }
  }, [hostId, tool]);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    const offAcc = onAccountsUpdated((h, updatedTool) => {
      if (h !== hostId) return;
      if (!updatedTool || updatedTool === tool) void load();
    });
    const offLogin = onAccountLogin((h, upd) => {
      if (h !== hostId || (upd.agent ?? upd.tool) !== tool) return;
      if (loginCancelledRef.current) {
        if (upd.running) {
          rpc(hostId, 'agents.accounts.providers.loginCancel', { jobId: upd.jobId }).catch(() => {});
        }
        return;
      }
      setLoginJob((cur) => (cur && cur.jobId !== upd.jobId && cur.running ? cur : upd));
      if (!upd.running) {
        void load();
        if (upd.ok) refreshModelsBg();
      }
    });
    return () => {
      offAcc();
      offLogin();
    };
  }, [hostId, tool, load, refreshModelsBg]);

  const runAction = async (fn: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    try {
      await fn();
    } catch (e) {
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const groups = useMemo(() => {
    void lang;
    const map = new Map<string, { providerId: string; providerName: string; items: ProviderCredentialView[] }>();
    for (const c of summary?.credentials ?? []) {
      const existing = map.get(c.providerId);
      if (existing) existing.items.push(c);
      else map.set(c.providerId, { providerId: c.providerId, providerName: c.providerName, items: [c] });
    }
    return Array.from(map.values());
  }, [summary, lang]);

  const doSwitch = (c: ProviderCredentialView) =>
    runAction(async () => {
      const next = await rpc<ProviderAuthSummary>(hostId, 'agents.accounts.providers.switch', {
        agent: tool,
        tool,
        providerId: c.providerId,
        credentialId: c.id,
      });
      setSummary(next);
      onCountChangeRef.current?.(tool, next.credentials.length);
      toast(tx('providerSwitched', { provider: c.providerName, label: c.label }), 'info');
      refreshModelsBg();
    });

  const doRemove = async (c: ProviderCredentialView) => {
    const ok = await askConfirm({
      title: tx('providerRemoveTitle', { provider: c.providerName }),
      message: tx('providerRemoveMsg', { provider: c.providerName, label: c.label }),
      danger: true,
      okText: tx('delete'),
    });
    if (!ok) return;
    await runAction(async () => {
      const next = await rpc<ProviderAuthSummary>(hostId, 'agents.accounts.providers.remove', {
        agent: tool,
        tool,
        providerId: c.providerId,
        credentialId: c.id,
      });
      setSummary(next);
      onCountChangeRef.current?.(tool, next.credentials.length);
      toast(tx('providerRemoved', { provider: c.providerName, label: c.label }), 'info');
      refreshModelsBg();
    });
  };

  const doExport = () =>
    runAction(async () => {
      const r = await rpc<{ bundle: string }>(hostId, 'agents.accounts.providers.export', { agent: tool, tool });
      setLayer({ k: 'export', text: r.bundle });
    });

  const startDeviceLogin = async (
    providerId: string,
    providerName: string,
    method: string,
    answers?: Record<string, string>,
  ) => {
    const reqId = ++loginReqSeqRef.current;
    loginCancelledRef.current = false;
    setLoginJob(null);
    setLayer({ k: 'login', providerId, providerName, method, answers });
    try {
      const upd = await rpc<AccountLoginUpdate>(hostId, 'agents.accounts.providers.loginStart', {
        agent: tool,
        tool,
        providerId,
        method,
        ...(answers && Object.keys(answers).length > 0 ? { answers } : {}),
      });
      if (!mountedRef.current || loginReqSeqRef.current !== reqId || loginCancelledRef.current) {
        if (loginReqSeqRef.current === reqId) loginCancelledRef.current = false;
        rpc(hostId, 'agents.accounts.providers.loginCancel', { jobId: upd.jobId }).catch(() => {});
        return;
      }
      // Keep any fresher event (code/URL or fast failure) already received over onAccountLogin for this job.
      setLoginJob((cur) => (cur && cur.jobId === upd.jobId ? cur : upd));
    } catch (e) {
      const wasCancelled = loginCancelledRef.current;
      if (loginReqSeqRef.current === reqId) loginCancelledRef.current = false;
      if (mountedRef.current && loginReqSeqRef.current === reqId && !wasCancelled) {
        errorToast(e);
        setLayer(null);
      }
    }
  };

  const credsCount = summary?.credentials.length ?? 0;
  const envVars = summary?.detectedEnvVars ?? [];
  const uiHints = summary?.uiHints ?? undefined;
  const emptyDesc = uiHints?.emptyDescKey ? txDyn(uiHints.emptyDescKey) : tx('providerEmptyDesc');

  return (
    <div className="acc2-main">
      <div className="acc2-head">
        <ToolBadge tool={tool} size={22} label={agentDisplay.label} color={agentDisplay.color} />
        <h3>{agentLabel}</h3>
        <span className="acc-chip" title={tx('chipMultiProviderTip')}>
          {tx('chipMultiProvider')}
        </span>
        <span className="grow" />
        <button className="icon-btn" title={tx('providerImportBtn')} disabled={busy} onClick={() => setLayer({ k: 'import' })}>
          <Icon name="upload" size={15} />
        </button>
        {credsCount > 0 && (
          <button className="icon-btn" title={tx('providerExportBtn')} disabled={busy} onClick={() => void doExport()}>
            <Icon name="download" size={15} />
          </button>
        )}
        <button className="icon-btn" title={tx('recheck')} disabled={loading || busy} onClick={() => void load()}>
          <Icon name="refresh" size={15} />
        </button>
        <button className="btn small primary" disabled={busy} onClick={() => setLayer({ k: 'add' })}>
          <Icon name="plus" size={12} /> <span className="acc2-hide-sm">{tx('providerAdd')}</span>
          <span className="acc2-show-sm">{tx('addShort')}</span>
        </button>
        <button className="icon-btn" title={tx('close')} onClick={onClose}>
          <Icon name="x" size={15} />
        </button>
      </div>

      {envVars.length > 0 && (
        <div className="acc-strip">
          <span className="acc-dot" />
          <span className="grow">{tx('providerEnvDetected', { vars: envVars.join(', ') })}</span>
        </div>
      )}

      <div className="acc-hint">{tx('providerMultiHint', { tool: agentLabel })}</div>

      <div className="acc2-list">
        {loading && !summary ? (
          <div className="muted small acc2-empty">…</div>
        ) : groups.length === 0 ? (
          <div className="acc2-empty">
            <b>{tx('providerEmptyTitle', { tool: agentLabel })}</b>
            <span className="acc-sub">{emptyDesc}</span>
            <div className="acc-btn-row">
              <button className="btn primary" onClick={() => setLayer({ k: 'add' })}>
                <Icon name="plus" size={13} /> {tx('providerAdd')}
              </button>
              <button className="btn" onClick={() => setLayer({ k: 'import' })}>
                <Icon name="upload" size={13} /> {tx('providerImportBtn')}
              </button>
            </div>
          </div>
        ) : (
          groups.map((grp) => (
            <div key={grp.providerId} className="prov-group">
              <div className="prov-group-head">
                <div className="acc2-av prov-av" style={{ background: avatarColor(grp.providerName) }}>
                  {(grp.providerName.trim()[0] ?? '?').toUpperCase()}
                </div>
                <span className="prov-group-title">{grp.providerName}</span>
                <span className="acc-chip mono">{grp.providerId}</span>
                <span className="grow" />
                <button
                  type="button"
                  className="btn xs"
                  disabled={busy}
                  onClick={() => setLayer({ k: 'add', presetProviderId: grp.providerId })}
                >
                  <Icon name="plus" size={11} /> {tx('addShort')}
                </button>
              </div>
              <div className="prov-cred-list">
                {grp.items.map((c) => (
                  <div key={c.id} className={`prov-cred-row ${c.active ? 'active' : ''}`}>
                    <div className="acc2-body">
                      <div className="acc2-nm">
                        <span className="prov-cred-label">{c.label}</span>
                        {c.active && <span className="acc-chip dark">{tx('activeBadge')}</span>}
                        <span className="acc-chip">
                          {c.authType === 'key' ? tx('authApiKey') : c.authType === 'oauth' ? tx('authOauth') : c.authType}
                        </span>
                        {c.keyPreview && <span className="muted small mono">{c.keyPreview}</span>}
                      </div>
                    </div>
                    <div className="acc2-acts">
                      {!c.active && (
                        <button type="button" className="btn xs" disabled={busy} onClick={() => void doSwitch(c)}>
                          {tx('providerUse')}
                        </button>
                      )}
                      <button
                        type="button"
                        className="icon-btn"
                        title={tx('delete')}
                        disabled={busy}
                        onClick={() => void doRemove(c)}
                      >
                        <Icon name="trash" size={14} />
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            </div>
          ))
        )}
      </div>

      {layer?.k === 'add' && (
        <AddProviderDialog
          hostId={hostId}
          tool={tool}
          agentLabel={agentLabel}
          supportsMultiPerProvider={!!caps.providerMultiCredential}
          uiHints={uiHints}
          catalog={summary?.catalog ?? []}
          presetProviderId={layer.presetProviderId}
          onClose={() => setLayer(null)}
          onSaved={(next) => {
            setSummary(next);
            onCountChangeRef.current?.(tool, next.credentials.length);
            setLayer(null);
            refreshModelsBg();
          }}
          onStartDevice={(pid, pname, method, answers) => void startDeviceLogin(pid, pname, method, answers)}
          onOpenTerminal={() => {
            setLayer(null);
            onClose();
            void openTerminal(hostId);
          }}
          onRefresh={() => void load()}
        />
      )}

      {layer?.k === 'login' && (
        <ProviderDeviceLoginDialog
          hostId={hostId}
          providerName={layer.providerName}
          job={loginJob}
          onRetry={() => void startDeviceLogin(layer.providerId, layer.providerName, layer.method, layer.answers)}
          onCancelPending={() => {
            loginCancelledRef.current = true;
          }}
          onClose={() => {
            setLayer(null);
            setLoginJob(null);
            void load();
          }}
        />
      )}

      {layer?.k === 'import' && (
        <ImportProviderDialog
          hostId={hostId}
          tool={tool}
          agentLabel={agentLabel}
          uiHints={uiHints}
          onClose={() => setLayer(null)}
          onDone={(next) => {
            setSummary(next);
            onCountChangeRef.current?.(tool, next.credentials.length);
            setLayer(null);
            refreshModelsBg();
          }}
        />
      )}

      {layer?.k === 'export' && <ExportDialog text={layer.text} onClose={() => setLayer(null)} />}
    </div>
  );
}

function AddProviderDialog({
  hostId,
  tool,
  agentLabel,
  supportsMultiPerProvider,
  uiHints,
  catalog,
  presetProviderId,
  onClose,
  onSaved,
  onStartDevice,
  onOpenTerminal,
  onRefresh,
}: {
  hostId: string;
  tool: AgentId;
  agentLabel: string;
  supportsMultiPerProvider: boolean;
  uiHints?: ProviderAuthUiHints;
  catalog: ProviderCatalogEntry[];
  presetProviderId?: string;
  onClose: () => void;
  onSaved: (summary: ProviderAuthSummary) => void;
  onStartDevice: (providerId: string, providerName: string, method: string, answers?: Record<string, string>) => void;
  onOpenTerminal: () => void;
  onRefresh: () => void;
}) {
  useLang();
  const [selectedId, setSelectedId] = useState<string>(presetProviderId ?? catalog[0]?.id ?? 'openai');
  const [customId, setCustomId] = useState<string>(
    presetProviderId && !catalog.some((c) => c.id === presetProviderId) ? presetProviderId : '',
  );
  const [isCustom, setIsCustom] = useState<boolean>(
    !!presetProviderId && !catalog.some((c) => c.id === presetProviderId),
  );
  const [query, setQuery] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [showKey, setShowKey] = useState(false);
  const [label, setLabel] = useState('');
  const [active, setActive] = useState(true);
  const [saving, setSaving] = useState(false);
  const [fieldValues, setFieldValues] = useState<Record<string, string>>({});

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return catalog;
    return catalog.filter((c) => c.name.toLowerCase().includes(q) || c.id.toLowerCase().includes(q));
  }, [catalog, query]);

  const currentEntry = isCustom ? null : catalog.find((c) => c.id === selectedId) ?? catalog[0] ?? null;
  const effectiveId = isCustom ? customId.trim() : currentEntry?.id ?? '';
  const effectiveName = isCustom ? effectiveId || tx('providerCustom') : currentEntry?.name ?? effectiveId;
  const oauthMethods = isCustom
    ? []
    : (currentEntry?.methods ?? []).filter((m) => m.kind === 'device' || m.kind === 'oauth');
  const supportsKey = isCustom || !!currentEntry?.methods.some((m) => m.kind === 'apiKey');
  const showTerminalFallback = isCustom || (oauthMethods.length === 0 && !supportsKey);
  const oauthFields = useMemo(() => {
    const seen = new Set<string>();
    const out: ProviderAuthField[] = [];
    for (const m of oauthMethods) {
      for (const f of m.fields ?? []) {
        if (!seen.has(f.key)) {
          seen.add(f.key);
          out.push(f);
        }
      }
    }
    return out;
  }, [oauthMethods]);
  const fieldLabel = (f: ProviderAuthField) => {
    if (f.key === 'enterpriseUrl') return tx('providerFieldEnterpriseUrl');
    if (f.key === 'instanceUrl') return tx('providerFieldInstanceUrl');
    if (f.key === 'host') return tx('providerFieldWorkspaceHost');
    return f.label;
  };
  const collectAnswers = (m: ProviderAuthMethod): Record<string, string> | undefined => {
    if (!m.fields?.length) return undefined;
    const out: Record<string, string> = {};
    for (const f of m.fields) {
      const v = (fieldValues[f.key] ?? f.defaultValue ?? '').trim();
      if (v) out[f.key] = v;
    }
    return Object.keys(out).length > 0 ? out : undefined;
  };
  const cliBase = uiHints?.cliLoginCommand?.trim() || `${tool} auth login {provider}`;
  const providerToken = effectiveId || '<provider>';
  const cliCmd = cliBase.replace(/\{provider\}/g, providerToken);

  const submitKey = async () => {
    if (!effectiveId || !apiKey.trim() || saving) return;
    setSaving(true);
    try {
      const next = await rpc<ProviderAuthSummary>(hostId, 'agents.accounts.providers.saveKey', {
        agent: tool,
        tool,
        providerId: effectiveId,
        apiKey: apiKey.trim(),
        label: label.trim() || undefined,
        active,
      });
      toast(tx('providerKeySaved', { provider: effectiveName }), 'info');
      onSaved(next);
    } catch (e) {
      errorToast(e);
    } finally {
      setSaving(false);
    }
  };

  return (
    <Layer onClose={onClose} className="prov-add-dlg">
      <div className="acc-dlg-head">
          <Icon name="plug" size={16} />
          <h3>{tx('providerAddTitle', { tool: agentLabel })}</h3>
          <button type="button" className="icon-btn" title={tx('close')} onClick={onClose}>
            <Icon name="x" size={15} />
          </button>
        </div>

        <div className="prov-picker">
          <div className="prov-search">
            <Icon name="search" size={13} />
            <input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder={tx('providerSearchPlaceholder')}
            />
          </div>
          <div className="prov-pills">
            {filtered.map((c) => (
              <button
                key={c.id}
                type="button"
                className={`prov-pill ${!isCustom && selectedId === c.id ? 'on' : ''}`}
                onClick={() => {
                  setIsCustom(false);
                  setSelectedId(c.id);
                  setFieldValues({});
                }}
              >
                {c.name}
              </button>
            ))}
            <button
              type="button"
              className={`prov-pill ${isCustom ? 'on' : ''}`}
              onClick={() => setIsCustom(true)}
            >
              + {tx('providerCustom')}
            </button>
          </div>
          {isCustom && (
            <label className="prov-field">
              <span className="small muted">{tx('providerCustomIdLabel', { tool: agentLabel })}</span>
              <input
                className="mono"
                value={customId}
                onChange={(e) => setCustomId(e.target.value)}
                placeholder={tx('providerCustomIdPlaceholder')}
              />
            </label>
          )}
        </div>

        {oauthMethods.length > 0 && effectiveId && (
          <div className="acc-opts">
            {oauthFields.map((f) => (
              <label key={f.key} className="prov-field">
                <span className="small muted">{fieldLabel(f)}</span>
                <input
                  className="mono"
                  value={fieldValues[f.key] ?? f.defaultValue ?? ''}
                  onChange={(e) => setFieldValues((prev) => ({ ...prev, [f.key]: e.target.value }))}
                  placeholder={f.placeholder ?? ''}
                />
              </label>
            ))}
            {oauthMethods.map((m, idx) => {
              const missingRequired = (m.fields ?? []).some(
                (f) => f.required && !(fieldValues[f.key] ?? f.defaultValue ?? '').trim(),
              );
              return (
              <button
                key={m.id}
                type="button"
                className={`acc-opt ${idx === 0 ? 'rec' : ''}`}
                disabled={missingRequired}
                onClick={() => onStartDevice(effectiveId, effectiveName, m.id, collectAnswers(m))}
              >
                <span className="acc-opt-ic">
                  <Icon name="link" size={16} />
                </span>
                <span className="acc-opt-text">
                  <b>
                    {m.kind === 'oauth'
                      ? tx('providerOauthBtn', { provider: effectiveName })
                      : tx('providerDeviceBtn', { provider: effectiveName })}
                    {idx === 0 && <span className="acc-chip dark">{tx('recommended')}</span>}
                  </b>
                  <span className="muted small">
                    {m.kind === 'oauth' ? tx('providerOauthDesc') : tx('providerDeviceDesc')}
                  </span>
                </span>
              </button>
              );
            })}
          </div>
        )}

        {supportsKey && (
          <div className="prov-key-box">
            <div className="prov-key-title">
              <Icon name="key" size={14} /> <b>{tx('providerKeySection', { provider: effectiveName })}</b>
            </div>
            <label className="prov-field">
              <span className="small muted">{tx('fieldApiKey')}</span>
              <div className="acc-input-wrap">
                <input
                  type={showKey ? 'text' : 'password'}
                  className="mono"
                  value={apiKey}
                  onChange={(e) => setApiKey(e.target.value)}
                  placeholder="sk-…"
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && !isImeComposing(e) && apiKey.trim() && effectiveId) void submitKey();
                  }}
                />
                <button type="button" className="icon-btn" title={tx('reveal')} onClick={() => setShowKey((v) => !v)}>
                  <Icon name="eye" size={14} />
                </button>
              </div>
            </label>
            {supportsMultiPerProvider && (
              <>
                <label className="prov-field">
                  <span className="small muted">{tx('providerLabelOptional')}</span>
                  <input
                    value={label}
                    onChange={(e) => setLabel(e.target.value)}
                    placeholder={tx('providerLabelPlaceholder', { provider: effectiveName })}
                  />
                </label>
                <label className="prov-check small">
                  <input type="checkbox" checked={active} onChange={(e) => setActive(e.target.checked)} />
                  <span>{tx('providerSetActive')}</span>
                </label>
              </>
            )}
            <div className="acc-btn-row">
              <button
                type="button"
                className="btn small primary"
                disabled={saving || !effectiveId || !apiKey.trim()}
                onClick={() => void submitKey()}
              >
                {saving ? tx('providerSaving') : tx('save')}
              </button>
            </div>
          </div>
        )}

        {showTerminalFallback && (
          <div className="prov-term-box">
            <div className="small muted">{tx('providerTerminalHint', { tool: agentLabel })}</div>
            <div className="acc-cmd">
              <code>{cliCmd}</code>
              <button type="button" className="icon-btn" title={tx('copy')} onClick={() => void copyText(cliCmd)}>
                <Icon name="copy" size={14} />
              </button>
            </div>
            <div className="acc-btn-row">
              <button type="button" className="btn small" onClick={onOpenTerminal}>
                <Icon name="terminal" size={13} /> {tx('openTerminal')}
              </button>
              <button
                type="button"
                className="btn small"
                onClick={() => {
                  onRefresh();
                  onClose();
                }}
              >
                <Icon name="refresh" size={13} /> {tx('providerDoneRefresh')}
              </button>
            </div>
          </div>
        )}
    </Layer>
  );
}

function ProviderDeviceLoginDialog({
  hostId,
  providerName,
  job,
  onRetry,
  onCancelPending,
  onClose,
}: {
  hostId: string;
  providerName: string;
  job: AccountLoginUpdate | null;
  onRetry: () => void;
  onCancelPending: () => void;
  onClose: () => void;
}) {
  useLang();
  const [showCli, setShowCli] = useState(false);
  const [pasteInput, setPasteInput] = useState('');
  const [sendingInput, setSendingInput] = useState(false);
  const doneOk = job?.ok === true;
  const failed = job?.ok === false;

  const submitInput = async () => {
    if (!job?.jobId || !pasteInput.trim() || sendingInput) return;
    setSendingInput(true);
    try {
      await rpc(hostId, 'agents.accounts.loginInput', { jobId: job.jobId, input: pasteInput.trim() });
      setPasteInput('');
    } catch (e) {
      errorToast(e);
    } finally {
      setSendingInput(false);
    }
  };

  const cancel = async () => {
    if (job?.running) {
      try {
        await rpc(hostId, 'agents.accounts.providers.loginCancel', { jobId: job.jobId });
      } catch {
        /* ignore */
      }
    } else if (!job) {
      // loginStart RPC is still in flight; mark cancelled so its resolved jobId gets cancelled immediately.
      onCancelPending();
    }
    onClose();
  };

  return (
    <Layer onClose={() => void cancel()}>
      <div className="acc-dlg-head">
          <Icon name="link" size={16} />
          <h3>{tx('providerDeviceTitle', { provider: providerName })}</h3>
          <button type="button" className="icon-btn" title={tx('close')} onClick={() => void cancel()}>
            <Icon name="x" size={15} />
          </button>
        </div>

        {doneOk ? (
          <div className="acc-ok-banner">
            <b>
              <Icon name="check" size={15} /> {tx('providerDeviceDone', { provider: providerName })}
            </b>
          </div>
        ) : failed ? (
          <div className="acc-err-box">
            <b>{tx('loginFailed')}</b>
            <span>{trErr(job?.error ?? '', job?.errorDetail)}</span>
          </div>
        ) : (
          <>
            {job?.code ? (
              <div className="acc-code-big" onClick={() => void copyText(job.code!)}>
                {job.code}
              </div>
            ) : !job?.url ? (
              <div className="acc-wait">
                <span className="acc-spin" />
                <span>{tx('loginStarting')}</span>
              </div>
            ) : null}
            <div className="acc-btn-row">
              {job?.code && (
                <button type="button" className="btn small" onClick={() => void copyText(job.code!)}>
                  <Icon name="copy" size={13} /> {tx('copyCode')}
                </button>
              )}
              {job?.url && (
                <a className="btn small primary" href={job.url} target="_blank" rel="noopener noreferrer">
                  <Icon name="external" size={13} /> {tx('openAuthLink')}
                </a>
              )}
              {job?.url && (
                <button type="button" className="icon-btn" title={tx('copyLink')} onClick={() => void copyText(job.url!)}>
                  <Icon name="copy" size={13} />
                </button>
              )}
            </div>
            {job?.needsInput ? (
              <div className="prov-key-box">
                {job.inputError && (
                  <div className="acc-err-box">
                    <span>{job.inputError}</span>
                  </div>
                )}
                <div className="small muted">{tx('providerPasteHint')}</div>
                <div className="acc-input-wrap">
                  <input
                    className="mono"
                    value={pasteInput}
                    onChange={(e) => setPasteInput(e.target.value)}
                    placeholder={tx('providerPastePlaceholder')}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' && !isImeComposing(e) && pasteInput.trim()) void submitInput();
                    }}
                  />
                  <button
                    type="button"
                    className="btn small primary"
                    disabled={sendingInput || !pasteInput.trim()}
                    onClick={() => void submitInput()}
                  >
                    {tx('providerPasteSubmit')}
                  </button>
                </div>
              </div>
            ) : job?.url ? (
              <div className="acc-wait">
                <span className="acc-spin" />
                <span>{tx('waitingBrowser')}</span>
              </div>
            ) : null}
          </>
        )}

        {(job?.output?.length ?? 0) > 0 && (
          <div className="acc-cli">
            <button type="button" className="acc-fold" onClick={() => setShowCli((v) => !v)}>
              <Icon name={showCli ? 'down' : 'chevron'} size={12} /> {tx('cliOutput', { n: job!.output.length })}
            </button>
            {showCli && <pre className="host-tool-log">{job!.output.join('\n')}</pre>}
          </div>
        )}

        <div className="acc-dlg-foot">
          {failed && (
            <button type="button" className="btn small" onClick={onRetry}>
              {tx('retry')}
            </button>
          )}
          <button type="button" className={`btn small ${doneOk ? 'primary' : ''}`} onClick={() => void cancel()}>
            {doneOk ? tx('close') : tx('cancel')}
          </button>
        </div>
    </Layer>
  );
}

function ImportProviderDialog({
  hostId,
  tool,
  agentLabel,
  uiHints,
  onClose,
  onDone,
}: {
  hostId: string;
  tool: AgentId;
  agentLabel: string;
  uiHints?: ProviderAuthUiHints;
  onClose: () => void;
  onDone: (summary: ProviderAuthSummary) => void;
}) {
  useLang();
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const importPlaceholder = uiHints?.importPlaceholderKey
    ? txDyn(uiHints.importPlaceholderKey)
    : tx('providerImportPlaceholder');

  const submit = async () => {
    if (!text.trim() || busy) return;
    setBusy(true);
    try {
      const res = await rpc<{ imported: number; summary: ProviderAuthSummary }>(hostId, 'agents.accounts.providers.import', {
        agent: tool,
        tool,
        bundle: text.trim(),
      });
      toast(tx('providerImported', { count: res.imported }), 'info');
      onDone(res.summary);
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Layer onClose={onClose}>
      <div className="acc-dlg-head">
        <Icon name="upload" size={16} />
        <h3>{tx('providerImportTitle', { tool: agentLabel })}</h3>
        <button type="button" className="icon-btn" title={tx('close')} onClick={onClose}>
          <Icon name="x" size={15} />
        </button>
      </div>
      <textarea
        className="mono"
        rows={7}
        value={text}
        onChange={(e) => setText(e.target.value)}
        placeholder={importPlaceholder}
      />
      <div className="acc-dlg-foot">
        <button type="button" className="btn small" onClick={onClose}>
          {tx('cancel')}
        </button>
        <button type="button" className="btn small primary" disabled={busy || !text.trim()} onClick={() => void submit()}>
          {busy ? tx('providerSaving') : tx('providerImportSubmit')}
        </button>
      </div>
    </Layer>
  );
}
