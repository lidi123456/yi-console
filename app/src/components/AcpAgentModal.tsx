import { useState } from 'react';
import {
  ACP_COLOR_SWATCHES,
  ACP_PRESETS,
  acpAgentFromPreset,
  blankAcpAgent,
  formatArgsInput,
  parseArgsInput,
  slugifyAcpId,
} from '../acpPresets';
import { useBack } from '../back';
import { getT, trErr, useLang } from '../i18n';
import { rpc } from '../transport';
import type { AcpAgentConfig, AcpTestResult } from '../types';
import { Icon, ToolBadge } from './Icon';
import { StatusPill, Switch } from './settings/primitives';

export { formatArgsInput, parseArgsInput };

const t = getT('acpSettings');

export function AcpTestResultPanel({ result }: { result: AcpTestResult }) {
  useLang();
  const caps: [boolean, string][] = [
    [result.capabilities.image, t('capImage')],
    [result.capabilities.resume, t('capResume')],
    [result.capabilities.loadSession, t('capLoad')],
    [result.capabilities.httpMcp, t('capHttpMcp')],
    [result.capabilities.planMode, t('capPlan')],
    [result.capabilities.thoughtLevel, t('capThought')],
    [result.capabilities.list, t('capList')],
  ];
  const supported = caps.filter(([ok]) => ok);
  if (result.ok) {
    const identity = [result.agentName, result.agentVersion].filter(Boolean).join(' ');
    return (
      <div className="acp-test-panel ok">
        <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
          <Icon name="check" size={14} />
          <strong>{t('testSuccess')}</strong>
          {identity && <span className="mono small">{identity}</span>}
          {result.protocolVersion != null && (
            <span className="muted small">{`ACP v${result.protocolVersion}`}</span>
          )}
          <span className="muted small">
            {t('modelsCount', { n: result.models?.length ?? 0 })}
          </span>
        </div>
        {result.resolvedPath && (
          <div className="muted small mono truncate" title={result.resolvedPath}>
            {result.resolvedPath}
          </div>
        )}
        {supported.length > 0 && (
          <div className="acp-cap-list">
            {supported.map(([, label]) => (
              <StatusPill key={label} tone="ok">
                {label}
              </StatusPill>
            ))}
          </div>
        )}
        {!!result.authMethods?.length && (
          <div className="muted small">
            {t('authMethodsLabel', { methods: result.authMethods.join(', ') })}
          </div>
        )}
      </div>
    );
  }
  return (
    <div className="acp-test-panel err">
      <div className="row" style={{ gap: 8, alignItems: 'flex-start' }}>
        <Icon name="alert" size={14} />
        <div className="grow min0">
          <div style={{ fontWeight: 600 }}>{t('testFailed')}</div>
          <div className="small" style={{ whiteSpace: 'pre-wrap', wordBreak: 'break-word', marginTop: 2 }}>
            {result.error || result.errorDetail
              ? trErr(result.error ?? '', result.errorDetail)
              : t('testFailedUnknown')}
          </div>
        </div>
      </div>
      {result.diagnostics && (
        <pre className="acp-diag-pre">{result.diagnostics}</pre>
      )}
    </div>
  );
}

export function AcpAgentModal({
  hostId,
  existing,
  initial,
  close,
  onSave,
}: {
  hostId: string;
  existing: AcpAgentConfig[];
  initial?: AcpAgentConfig | null;
  close: () => void;
  onSave: (agent: AcpAgentConfig) => Promise<boolean | void>;
}) {
  useLang();
  const isEdit = !!initial;
  const existingIds = new Set(existing.map((a) => a.id));
  const [draft, setDraft] = useState<AcpAgentConfig>(() =>
    initial
      ? {
          ...initial,
          args: [...initial.args],
          env: { ...initial.env },
          bypassArgs: [...(initial.bypassArgs ?? [])],
          bypassEnv: { ...(initial.bypassEnv ?? {}) },
        }
      : blankAcpAgent(),
  );
  const [idTouched, setIdTouched] = useState(isEdit);
  const [argsText, setArgsText] = useState(() => formatArgsInput(draft.args));
  const [envText, setEnvText] = useState(() =>
    Object.keys(draft.env).length ? JSON.stringify(draft.env, null, 2) : '{}',
  );
  const [bypassArgsText, setBypassArgsText] = useState(() =>
    formatArgsInput(draft.bypassArgs ?? []),
  );
  const [bypassEnvText, setBypassEnvText] = useState(() =>
    Object.keys(draft.bypassEnv ?? {}).length ? JSON.stringify(draft.bypassEnv, null, 2) : '{}',
  );
  const [showAdvanced, setShowAdvanced] = useState(
    () =>
      !draft.passMcpServers ||
      !!draft.authMethod ||
      !!draft.bypassArgs?.length ||
      !!Object.keys(draft.bypassEnv ?? {}).length,
  );
  const [testing, setTesting] = useState(false);
  const [saving, setSaving] = useState(false);
  const [testResult, setTestResult] = useState<AcpTestResult | null>(null);
  const [error, setError] = useState('');

  useBack(true, close);

  const parseStringMap = (text: string): Record<string, string> => {
    const trimmed = text.trim();
    if (!trimmed) return {};
    const parsed: unknown = JSON.parse(trimmed);
    if (
      !parsed ||
      Array.isArray(parsed) ||
      typeof parsed !== 'object' ||
      Object.values(parsed).some((v) => typeof v !== 'string')
    ) {
      throw new Error(t('stringMapError'));
    }
    return parsed as Record<string, string>;
  };

  const buildCandidate = (requireUniqueId: boolean): AcpAgentConfig => {
    const id = draft.id.trim();
    const name = draft.name.trim();
    const command = draft.command.trim();
    if (!/^[a-z0-9_-]{1,64}$/.test(id)) throw new Error(t('invalidId'));
    if (requireUniqueId && !isEdit && existingIds.has(id)) throw new Error(t('duplicateId'));
    if (!name || name.length > 64) throw new Error(t('invalidName'));
    if (!command) throw new Error(t('commandRequired'));
    const env = parseStringMap(envText);
    const bypassEnv = parseStringMap(bypassEnvText);
    const color = draft.color?.trim() || undefined;
    if (color && !/^#([0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/.test(color)) {
      throw new Error(t('invalidColor'));
    }
    const args = parseArgsInput(argsText);
    const bypassArgs = parseArgsInput(bypassArgsText);
    const loginHint = draft.loginHint?.trim() || undefined;
    const authMethod = draft.authMethod?.trim() || undefined;
    return {
      id,
      name,
      enabled: draft.enabled,
      command,
      args,
      env,
      color,
      loginHint,
      passMcpServers: draft.passMcpServers,
      authMethod,
      bypassArgs: bypassArgs.length ? bypassArgs : undefined,
      bypassEnv: Object.keys(bypassEnv).length ? bypassEnv : undefined,
    };
  };

  const applyPreset = (presetId: string) => {
    setError('');
    setTestResult(null);
    if (!presetId) {
      const blank = blankAcpAgent();
      setDraft(blank);
      setIdTouched(false);
      setArgsText('');
      setEnvText('{}');
      setBypassArgsText('');
      setBypassEnvText('{}');
      return;
    }
    const preset = ACP_PRESETS.find((p) => p.id === presetId);
    if (!preset) return;
    const next = acpAgentFromPreset(preset, existingIds);
    setDraft(next);
    setIdTouched(true);
    setArgsText(formatArgsInput(next.args));
    setEnvText('{}');
    setBypassArgsText('');
    setBypassEnvText('{}');
  };

  const runTest = async () => {
    setError('');
    let candidate: AcpAgentConfig;
    try {
      candidate = buildCandidate(false);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      return;
    }
    setTesting(true);
    setTestResult(null);
    try {
      const res = await rpc<AcpTestResult>(hostId, 'agents.custom.test', { agent: candidate });
      setTestResult(res);
    } catch (e) {
      setError(trErr(e));
    } finally {
      setTesting(false);
    }
  };

  const submit = async () => {
    setError('');
    let candidate: AcpAgentConfig;
    try {
      candidate = buildCandidate(true);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      return;
    }
    setSaving(true);
    try {
      const ok = await onSave(candidate);
      if (ok !== false) close();
    } catch (e) {
      setError(trErr(e));
    } finally {
      setSaving(false);
    }
  };

  const baseExecChanged =
    isEdit &&
    !!initial &&
    (initial.command !== draft.command.trim() ||
      JSON.stringify(initial.args) !== JSON.stringify(parseArgsInput(argsText)));
  const bypassExecChanged =
    isEdit &&
    !!initial &&
    (baseExecChanged ||
      JSON.stringify(initial.bypassArgs ?? []) !== JSON.stringify(parseArgsInput(bypassArgsText)));
  const maskedChangedHint =
    (baseExecChanged && envText.includes('"********"')) ||
    (bypassExecChanged && bypassEnvText.includes('"********"'));

  return (
    <div className="modal-bg" onMouseDown={close}>
      <section
        tabIndex={-1}
        className="modal ui-modal acp-editor"
        role="dialog"
        aria-modal="true"
        aria-label={isEdit ? t('editTitle') : t('addTitle')}
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === 'Escape') close();
        }}
      >
        <div className="ui-modal-hd">
          <div className="row" style={{ gap: 8 }}>
            <ToolBadge tool="acp" size={20} label={draft.name || draft.id} color={draft.color} />
            <h3>{isEdit ? t('editTitle') : t('addTitle')}</h3>
          </div>
          <button type="button" className="icon-btn" aria-label={t('close')} onClick={close}>
            <Icon name="x" size={15} />
          </button>
        </div>

        <div className="ui-modal-body form">
          {!isEdit && (
            <div className="field">
              <span>{t('presetsLabel')}</span>
              <div className="acp-preset-grid">
                {ACP_PRESETS.map((p) => {
                  const active = draft.command === p.command && formatArgsInput(p.args) === argsText.trim();
                  return (
                    <button
                      key={p.id}
                      type="button"
                      className={`acp-preset-btn ${active ? 'active' : ''}`}
                      onClick={() => applyPreset(p.id)}
                    >
                      <ToolBadge tool="acp" size={18} label={p.name} color={p.color} />
                      <span className="grow min0">
                        <span className="acp-preset-name truncate">{p.name}</span>
                        <span className="acp-preset-cmd mono truncate">
                          {p.command} {p.args.join(' ')}
                        </span>
                      </span>
                    </button>
                  );
                })}
                <button
                  type="button"
                  className={`acp-preset-btn ${!draft.command ? 'active' : ''}`}
                  onClick={() => applyPreset('')}
                >
                  <ToolBadge tool="acp" size={18} color="#64748b" />
                  <span className="grow min0">
                    <span className="acp-preset-name truncate">{t('presetCustom')}</span>
                    <span className="acp-preset-cmd truncate">{t('presetCustomDesc')}</span>
                  </span>
                </button>
              </div>
            </div>
          )}

          <div className="mcp-grid-2">
            <label>
              {t('nameLabel')}
              <input
                autoFocus
                value={draft.name}
                placeholder="GitHub Copilot"
                onChange={(e) => {
                  const name = e.target.value;
                  setDraft((d) => ({
                    ...d,
                    name,
                    id: idTouched ? d.id : slugifyAcpId(name),
                  }));
                }}
              />
            </label>
            <label>
              {t('idLabel')}
              <input
                className="mono"
                value={draft.id}
                disabled={isEdit}
                placeholder="copilot"
                onChange={(e) => {
                  setIdTouched(true);
                  setDraft((d) => ({ ...d, id: e.target.value.toLowerCase() }));
                }}
              />
            </label>
          </div>

          <div className="mcp-grid-2">
            <label>
              {t('commandLabel')}
              <input
                className="mono"
                value={draft.command}
                placeholder="copilot"
                onChange={(e) => setDraft((d) => ({ ...d, command: e.target.value }))}
              />
            </label>
            <label>
              {t('argsLabel')}
              <input
                className="mono"
                value={argsText}
                placeholder="--acp --stdio"
                onChange={(e) => setArgsText(e.target.value)}
              />
            </label>
          </div>

          <div className="mcp-grid-2">
            <label>
              {t('loginHintLabel')}
              <input
                className="mono"
                value={draft.loginHint ?? ''}
                placeholder="copilot login"
                onChange={(e) => setDraft((d) => ({ ...d, loginHint: e.target.value }))}
              />
            </label>
            <div className="field">
              <span>{t('colorLabel')}</span>
              <div className="acp-swatch-row">
                {ACP_COLOR_SWATCHES.map((hex) => (
                  <button
                    key={hex}
                    type="button"
                    className={`acp-swatch ${draft.color?.toLowerCase() === hex ? 'active' : ''}`}
                    style={{ background: hex }}
                    aria-label={hex}
                    onClick={() => setDraft((d) => ({ ...d, color: hex }))}
                  />
                ))}
              </div>
            </div>
          </div>

          <label>
            {t('envLabel')}
            <textarea
              className="mono"
              rows={3}
              value={envText}
              onChange={(e) => setEnvText(e.target.value)}
              spellCheck={false}
            />
          </label>
          {maskedChangedHint && (
            <div className="ss-banner warn">
              <Icon name="alert" size={14} />
              <span className="small">{t('maskedSecretReentryHint')}</span>
            </div>
          )}

          <div className="acp-adv-toggle">
            <button
              type="button"
              className="btn ghost small"
              onClick={() => setShowAdvanced((v) => !v)}
            >
              <Icon name={showAdvanced ? 'down' : 'chevron'} size={12} /> {t('advancedSection')}
            </button>
          </div>

          {showAdvanced && (
            <div className="acp-adv-box">
              <div className="row" style={{ justifyContent: 'space-between', gap: 12 }}>
                <div>
                  <div style={{ fontWeight: 500, fontSize: 13 }}>{t('passMcpLabel')}</div>
                  <div className="muted small">{t('passMcpDesc')}</div>
                </div>
                <Switch
                  checked={draft.passMcpServers}
                  onChange={(passMcpServers) => setDraft((d) => ({ ...d, passMcpServers }))}
                />
              </div>
              <div className="mcp-grid-2">
                <label>
                  {t('authMethodLabel')}
                  <input
                    className="mono"
                    value={draft.authMethod ?? ''}
                    placeholder={t('authMethodPlaceholder')}
                    onChange={(e) => setDraft((d) => ({ ...d, authMethod: e.target.value }))}
                  />
                </label>
                <label>
                  {t('bypassArgsLabel')}
                  <input
                    className="mono"
                    value={bypassArgsText}
                    placeholder="--allow-all"
                    onChange={(e) => setBypassArgsText(e.target.value)}
                  />
                </label>
              </div>
              <label>
                {t('bypassEnvLabel')}
                <textarea
                  className="mono"
                  rows={2}
                  value={bypassEnvText}
                  onChange={(e) => setBypassEnvText(e.target.value)}
                  spellCheck={false}
                />
              </label>
            </div>
          )}

          {testResult && <AcpTestResultPanel result={testResult} />}
          {error && (
            <div className="ss-banner err">
              <Icon name="alert" size={14} />
              <span className="small" style={{ whiteSpace: 'pre-wrap' }}>{error}</span>
            </div>
          )}
        </div>

        <div className="ui-modal-ft">
          <button
            type="button"
            className="btn"
            disabled={testing || saving}
            onClick={() => void runTest()}
          >
            {testing ? <span className="spinner mini" /> : <Icon name="play" size={13} />}{' '}
            {testing ? t('testing') : t('testConnection')}
          </button>
          <span className="grow" />
          <button type="button" className="btn" disabled={saving} onClick={close}>
            {t('cancel')}
          </button>
          <button
            type="button"
            className="btn primary"
            disabled={saving || testing}
            onClick={() => void submit()}
          >
            {saving ? t('saving') : t('save')}
          </button>
        </div>
      </section>
    </div>
  );
}
