// Lightweight 1-Step App Connection Modal (Chat-First v4).
// Merges related variants (e.g., Feishu Enterprise Bot + Personal Bridge) into one solid-icon card,
// shows collapsible setup guidance + live credential validation, auto-binds the current Bot,
// hides command/cwd/JSON behind "Advanced", and skips token reveal for managed connectors.

import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, toast } from '../store';
import {
  formatCommandArgv,
  parseCommandArgv,
  useBotCall,
  type ConnectorsOverview,
  type DiscoveredManifest,
  type ExternalConnector,
  type SchemaProp,
} from '../bots';
import { ConnectorAppIcon, groupManifests, type ManifestAppGroup } from './ConnectorIcons';
import { Icon } from './Icon';
import { openUrl } from './PortsView';

const t = getT('bots');

/** Parse a JSON config string and ensure it yields a plain object (never null, array, or primitive). */
export function parseConfigObject(raw: string): Record<string, unknown> | null {
  const trimmed = raw.trim();
  if (!trimmed) return {};
  try {
    const parsed: unknown = JSON.parse(trimmed);
    if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
      return parsed as Record<string, unknown>;
    }
    return null;
  } catch {
    return null;
  }
}

/** Localized display name for a grouped external app (e.g. merged Feishu card). */
export function appGroupName(g: ManifestAppGroup): string {
  if (g.groupId === 'feishu') return t('appGroupFeishuName');
  if (g.groupId === 'example-echo') return t('manifestExampleEchoName');
  return g.primary.groupName || g.primary.name || g.groupId;
}

/** Human-oriented value copy for a grouped app card (no low-level protocol jargon). */
export function appGroupValue(g: ManifestAppGroup): string {
  if (g.groupId === 'feishu') return t('appGroupFeishuValue');
  if (g.groupId === 'example-echo') return t('manifestExampleEchoShort');
  return g.primary.setup?.summary || g.primary.description || g.primary.language || t('tileLocalExt');
}

/** Short mode label for variant pills inside a merged app (e.g., Enterprise Bot vs Personal Bridge). */
export function variantModeLabel(m: DiscoveredManifest): string {
  if (m.id === 'feishu-bot') return t('variantFeishuEnterprise');
  if (m.id === 'feishu-personal') return t('variantFeishuPersonal');
  return m.setup?.modeLabel || m.name || m.id;
}

/** Localized setup steps for first-party connectors, falling back to manifest `setup.steps`. */
function setupStepsFor(m: DiscoveredManifest): string[] {
  if (m.id === 'feishu-bot') {
    return [t('feishuSetupStep1'), t('feishuSetupStep2'), t('feishuSetupStep3')];
  }
  if (m.id === 'feishu-personal') {
    return [t('feishuPersonalStep1'), t('feishuPersonalStep2')];
  }
  return m.setup?.steps ?? [];
}

/** Build initial config object from a manifest's JSON Schema defaults (initializing required booleans to false). */
export function schemaDefaults(m?: DiscoveredManifest): Record<string, unknown> {
  const schema = m?.configSchema as
    | { required?: string[]; properties?: Record<string, SchemaProp> }
    | undefined;
  const raw = schema?.properties ?? {};
  const reqSet = new Set(schema?.required ?? []);
  const out: Record<string, unknown> = {};
  for (const [k, p] of Object.entries(raw)) {
    if (p.default !== undefined) {
      out[k] = p.default;
    } else if (p.type === 'boolean' && reqSet.has(k)) {
      out[k] = false;
    }
  }
  return out;
}

function parseNumericValue(v: unknown, integer: boolean): number | null {
  if (typeof v === 'number') {
    if (!Number.isFinite(v)) return null;
    const n = integer ? Math.trunc(v) : v;
    return n === 0 ? 0 : n;
  }
  if (typeof v === 'string') {
    const trimmed = v.trim();
    if (!trimmed) return null;
    const n = Number(trimmed);
    if (!Number.isFinite(n)) return null;
    const norm = integer ? Math.trunc(n) : n;
    return norm === 0 ? 0 : norm;
  }
  return null;
}

function formatNumericValue(v: unknown): string {
  if (typeof v === 'number' && Number.isFinite(v)) return String(v === 0 ? 0 : v);
  if (typeof v === 'string') return v;
  return '';
}

const INT_DRAFT_RE = /^-?\d*$/;
const NUM_DRAFT_RE = /^(?:-?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d*)?|-?\.?)$/;

function SchemaNumberField({
  labelText,
  prop,
  value,
  required,
  onChange,
  onClear,
}: {
  labelText: string;
  prop: SchemaProp;
  value: unknown;
  required?: boolean;
  onChange: (nextVal: unknown) => void;
  onClear: () => void;
}) {
  const isInteger = prop.type === 'integer';
  const [draft, setDraft] = useState<string>(() => formatNumericValue(value));

  useEffect(() => {
    const extNum = parseNumericValue(value, isInteger);
    setDraft((cur) => {
      const curNum = parseNumericValue(cur, isInteger);
      if (extNum !== null && extNum === curNum) return cur;
      return formatNumericValue(value);
    });
  }, [value, isInteger]);

  return (
    <div className="field">
      <label className="small">
        {labelText}
        {required && <span className="conn-req">*</span>}
      </label>
      <input
        type="text"
        inputMode={isInteger ? 'numeric' : 'decimal'}
        autoComplete="off"
        value={draft}
        placeholder={prop.default !== undefined ? String(prop.default) : ''}
        onChange={(e) => {
          const rawVal = e.target.value;
          const allowed = isInteger ? INT_DRAFT_RE : NUM_DRAFT_RE;
          if (!allowed.test(rawVal)) {
            return;
          }
          setDraft(rawVal);
          const trimmed = rawVal.trim();
          if (trimmed === '') {
            onClear();
            return;
          }
          if (trimmed === '-' || trimmed === '.' || trimmed === '-.' || /[eE][+-]?$/.test(trimmed)) {
            return;
          }
          const num = Number(trimmed);
          if (Number.isFinite(num)) {
            const next = isInteger ? Math.trunc(num) : num;
            onChange(next === 0 ? 0 : next);
          }
        }}
        onBlur={() => {
          setDraft(formatNumericValue(value));
        }}
      />
      {prop.description && <span className="muted small">{prop.description}</span>}
    </div>
  );
}

/** Shared typed JSON-Schema form control (boolean checkbox, enum select, number/integer input, text/secret input). */
export function SchemaField({
  fieldKey,
  prop,
  value,
  required,
  onChange,
  onClear,
}: {
  fieldKey: string;
  prop: SchemaProp;
  value: unknown;
  required?: boolean;
  onChange: (nextVal: unknown) => void;
  onClear: () => void;
}) {
  const labelText = prop.title || fieldKey;

  if (prop.type === 'boolean') {
    const checked =
      typeof value === 'boolean' ? value : typeof prop.default === 'boolean' ? prop.default : false;
    return (
      <div className="field">
        <label className="row check small">
          <input
            type="checkbox"
            checked={checked}
            onChange={(e) => onChange(e.target.checked)}
          />
          <span>
            {labelText}
            {required && <span className="conn-req">*</span>}
          </span>
        </label>
        {prop.description && <span className="muted small">{prop.description}</span>}
      </div>
    );
  }

  if (Array.isArray(prop.enum) && prop.enum.length > 0) {
    const rawOpts = prop.enum.map((v) => String(v));
    const strVal = value !== undefined && value !== null ? String(value) : '';
    const hasEmptyOption = rawOpts.includes('');
    const valueInOpts = rawOpts.includes(strVal);
    return (
      <div className="field">
        <label className="small">
          {labelText}
          {required && <span className="conn-req">*</span>}
        </label>
        <select
          value={valueInOpts ? strVal : ''}
          onChange={(e) => {
            const rawVal = e.target.value;
            if (rawVal === '' && !hasEmptyOption) {
              onClear();
              return;
            }
            if (prop.type === 'number' || prop.type === 'integer') {
              const num = Number(rawVal);
              if (Number.isFinite(num)) {
                onChange(prop.type === 'integer' ? Math.trunc(num) : num);
                return;
              }
            }
            onChange(rawVal);
          }}
        >
          {(!required || !valueInOpts) && !hasEmptyOption && (
            <option value="">{t('notSet')}</option>
          )}
          {rawOpts.map((opt) => (
            <option key={opt} value={opt}>
              {opt}
            </option>
          ))}
        </select>
        {prop.description && <span className="muted small">{prop.description}</span>}
      </div>
    );
  }

  if (prop.type === 'number' || prop.type === 'integer') {
    return (
      <SchemaNumberField
        labelText={labelText}
        prop={prop}
        value={value}
        required={required}
        onChange={onChange}
        onClear={onClear}
      />
    );
  }

  return (
    <div className="field">
      <label className="small">
        {labelText}
        {required && <span className="conn-req">*</span>}
      </label>
      <input
        type={prop['x-secret'] ? 'password' : 'text'}
        value={value !== undefined && value !== null ? String(value) : ''}
        placeholder={prop.default !== undefined ? String(prop.default) : ''}
        onChange={(e) => onChange(e.target.value)}
      />
      {prop.description && <span className="muted small">{prop.description}</span>}
    </div>
  );
}

export interface ConnectRevealInfo {
  connectorId: string;
  name: string;
  token: string;
  gatewayUrl: string;
}

async function copyRevealText(text: string, label: string) {
  try {
    await navigator.clipboard.writeText(text);
    toast(t('copiedLabel', { label }), 'info');
  } catch {
    toast(t('copyFailed'), 'error');
  }
}

/** One-time credential reveal modal shown ONLY for standalone WebSocket connectors or explicit token rotation */
export function TokenRevealModal({ info, onClose }: { info: ConnectRevealInfo; onClose: () => void }) {
  useLang();
  useBack(true, onClose);
  const snippet = JSON.stringify(
    {
      gatewayUrl: info.gatewayUrl,
      connectorId: info.connectorId,
      token: info.token,
    },
    null,
    2,
  );
  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal conn-modal" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="bot-ref-head">
          <strong>{t('tokenRevealTitle', { name: info.name })}</strong>
          <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>
        <p className="muted small">{t('tokenRevealHint')}</p>
        <div className="field">
          <label>{t('tokenLabel')}</label>
          <div className="row">
            <input className="mono grow" readOnly value={info.token} />
            <button type="button" className="btn small" onClick={() => void copyRevealText(info.token, t('tokenLabel'))}>
              {t('copy')}
            </button>
          </div>
        </div>
        <div className="field">
          <label>{t('quickConnectConfig')}</label>
          <pre className="bot-approval-input">{snippet}</pre>
          <div className="row">
            <button type="button" className="btn small" onClick={() => void copyRevealText(snippet, t('quickConnectConfig'))}>
              {t('copyJson')}
            </button>
            <span className="bot-bar-fill" />
            <button type="button" className="btn primary" onClick={onClose}>
              {t('done')}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

export function ConnectAppModal({
  botId,
  botName,
  bots,
  overview,
  initialGroupId,
  showDev = false,
  onConnected,
  onOpenGlobal,
  onClose,
}: {
  botId?: string;
  botName?: string;
  bots: { id: string; name: string }[];
  overview: ConnectorsOverview;
  initialGroupId?: string;
  showDev?: boolean;
  onConnected: (reveal?: ConnectRevealInfo) => void;
  onOpenGlobal?: () => void;
  onClose: () => void;
}) {
  useBack(true, onClose);
  const [, lang] = useLang();
  const botCall = useBotCall();

  const groups = useMemo(
    () => groupManifests(overview.manifests ?? [], showDev),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [overview.manifests, showDev, lang],
  );

  const initialMatch = useMemo(() => {
    const needle = (initialGroupId ?? '').trim().toLowerCase();
    if (!needle) return { groupId: groups.length === 1 ? groups[0].groupId : '', variantId: '' };
    const exactGroup = groups.find((g) => g.groupId.toLowerCase() === needle);
    if (exactGroup) return { groupId: exactGroup.groupId, variantId: '' };
    for (const g of groups) {
      const v = g.variants.find((x) => x.id.toLowerCase() === needle);
      if (v) return { groupId: g.groupId, variantId: v.id };
    }
    const fuzzy = groups.find(
      (g) =>
        g.groupId.toLowerCase().includes(needle) ||
        g.primary.name.toLowerCase().includes(needle) ||
        (g.primary.groupName ?? '').toLowerCase().includes(needle),
    );
    if (fuzzy) return { groupId: fuzzy.groupId, variantId: '' };
    return { groupId: groups.length === 1 ? groups[0].groupId : '', variantId: '' };
  }, [groups, initialGroupId]);

  const [selectedGroupId, setSelectedGroupId] = useState<string>(() => initialMatch.groupId);

  const activeGroup = useMemo(
    () => groups.find((g) => g.groupId === selectedGroupId) ?? null,
    [groups, selectedGroupId],
  );

  const [variantId, setVariantId] = useState<string>(() => initialMatch.variantId);
  const activeManifest = useMemo(() => {
    if (!activeGroup) return null;
    return activeGroup.variants.find((v) => v.id === variantId) ?? activeGroup.primary;
  }, [activeGroup, variantId]);

  const [cfgObj, setCfgObj] = useState<Record<string, unknown>>({});
  const [accountName, setAccountName] = useState('');
  const [mode, setMode] = useState<'managed' | 'standalone'>('managed');
  const [commandStr, setCommandStr] = useState('');
  const [cwd, setCwd] = useState('');
  const [rawJson, setRawJson] = useState(false);
  const [configStr, setConfigStr] = useState('{}');
  const [showGuide, setShowGuide] = useState(false);
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [selectedBots, setSelectedBots] = useState<string[]>(() => {
    if (botId) return [botId];
    return bots.length === 1 ? [bots[0].id] : [];
  });
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<{ ok: boolean; msg: string } | null>(null);
  const [busy, setBusy] = useState(false);

  // Existing connected count per app group (for subtle badge on cards)
  const connectedCountByGroup = useMemo(() => {
    const counts = new Map<string, number>();
    const manifests = overview.manifests ?? [];
    for (const e of overview.external) {
      if (botId && !e.bindings.some((b) => b.botId === botId && b.enabled)) continue;
      const dir = (e.connector.manifestDir ?? '').toLowerCase();
      const cid = e.connector.id.toLowerCase();
      const m = manifests.find(
        (x) => (dir && x.dir.toLowerCase() === dir) || cid === x.id.toLowerCase() || cid.startsWith(`ext_${x.id.toLowerCase()}`),
      );
      const gid = (m?.group || m?.id || '').toLowerCase();
      if (gid) counts.set(gid, (counts.get(gid) ?? 0) + 1);
    }
    return counts;
  }, [overview, botId]);

  const activeManifestId = activeManifest?.id ?? '';
  const activeSelectionRef = useRef({ manifest: activeManifest, group: activeGroup });
  activeSelectionRef.current = { manifest: activeManifest, group: activeGroup };

  // Reset form ONLY when the selected manifest ID changes so background overview refreshes never wipe user input
  useEffect(() => {
    const { manifest, group } = activeSelectionRef.current;
    if (!manifest) return;
    const defaults = schemaDefaults(manifest);
    setCfgObj(defaults);
    setConfigStr(JSON.stringify(defaults, null, 2));
    setAccountName(group ? appGroupName(group) : manifest.name);
    setMode('managed');
    setCommandStr(formatCommandArgv(manifest.command ?? []));
    setCwd(manifest.dir ?? '');
    setRawJson(false);
    setShowAdvanced(false);
    setTestResult(null);
  }, [activeManifestId]);

  const selectGroup = (g: ManifestAppGroup) => {
    setSelectedGroupId(g.groupId);
    setVariantId(g.primary.id);
    setShowGuide(false);
  };

  const schemaProps = useMemo(() => {
    const schema = activeManifest?.configSchema as
      | { required?: string[]; properties?: Record<string, SchemaProp> }
      | undefined;
    const entries = Object.entries(schema?.properties ?? {}) as [string, SchemaProp][];
    const reqSet = new Set(schema?.required ?? []);
    // Keep primary form ultra-focused: required fields (or primary credentials/port) up top;
    // optional/secondary fields like `domain`, `defaultChatId`, `ownerOpenId` tucked in Advanced!
    const secondaryKeys = new Set(['domain', 'defaultChatId', 'ownerOpenId', 'ownerId', 'outboundWebhookUrl']);
    const primary = entries.filter(([k]) => reqSet.has(k) || !secondaryKeys.has(k));
    const secondary = entries.filter(([k]) => !reqSet.has(k) && secondaryKeys.has(k));
    return { primary, secondary, reqSet };
  }, [activeManifest]);

  const currentConfig = (): Record<string, unknown> | null => {
    if (!rawJson) return cfgObj;
    const parsed = parseConfigObject(configStr);
    if (!parsed) {
      toast(t('invalidJson'), 'error');
      return null;
    }
    return parsed;
  };

  const runTest = async (): Promise<boolean> => {
    if (!activeManifest) return false;
    const cfg = currentConfig();
    if (!cfg) return false;
    // Client-side required field check with localized field labels (avoids raw English backend schema errors)
    const missing: string[] = [];
    for (const [k, prop] of [...schemaProps.primary, ...schemaProps.secondary]) {
      if (!schemaProps.reqSet.has(k)) continue;
      const v = cfg[k];
      if (v === undefined || v === null || (typeof v === 'string' && !v.trim())) {
        missing.push(prop.title || k);
      }
    }
    if (missing.length > 0) {
      setTestResult({ ok: false, msg: t('missingRequiredFields', { fields: missing.join(' / ') }) });
      return false;
    }
    setTesting(true);
    setTestResult(null);
    try {
      const cmd = parseCommandArgv(commandStr);
      const res = await botCall<{ ok: boolean; detail?: string; error?: string }>('connectors.test', {
        manifestId: activeManifest.id,
        manifestDir: activeManifest.dir,
        command: mode === 'managed' ? cmd : [],
        cwd: mode === 'managed' ? cwd.trim() : '',
        config: cfg,
      });
      if (res.ok) {
        setTestResult({ ok: true, msg: res.detail || t('connectTestOk') });
        return true;
      }
      const errMsg = res.error?.startsWith('Missing required field(s):')
        ? t('missingRequiredFields', { fields: res.error.replace(/^Missing required field\(s\):\s*/i, '') })
        : res.error || t('connectTestFailed');
      setTestResult({ ok: false, msg: errMsg });
      return false;
    } catch (e) {
      setTestResult({ ok: false, msg: String((e as Error)?.message ?? e) });
      return false;
    } finally {
      setTesting(false);
    }
  };

  const submit = async () => {
    if (!activeManifest || !activeGroup) return;
    const cfg = currentConfig();
    if (!cfg) return;
    const cmd = parseCommandArgv(commandStr);
    if (mode === 'managed' && cmd.length === 0) {
      toast(t('managedCommandRequired'), 'error');
      return;
    }
    setBusy(true);
    try {
      // Validate credentials/schema first when managed so broken credentials are caught immediately
      if (mode === 'managed' && !testResult?.ok) {
        const ok = await runTest();
        if (!ok) {
          setBusy(false);
          return;
        }
      }
      const label = accountName.trim() || appGroupName(activeGroup);
      const targetBots = botId ? [botId] : selectedBots;
      const res = await botCall<{
        connector: ExternalConnector;
        token: string;
        gateway: { url: string };
      }>('connectors.create', {
        name: label,
        mode,
        enabled: true,
        command: mode === 'managed' ? cmd : [],
        cwd: mode === 'managed' ? cwd.trim() : '',
        config: cfg,
        manifestDir: activeManifest.dir,
        bindings: targetBots.map((id) => ({ botId: id, enabled: true })),
      });
      // Managed connectors authenticate automatically via daemon stdio/env — never confuse normal users with a raw Token popup!
      if (mode === 'standalone') {
        onConnected({
          connectorId: res.connector.id,
          name: res.connector.name,
          token: res.token,
          gatewayUrl: res.gateway?.url ?? '',
        });
      } else {
        toast(
          botName
            ? t('connectedAppToBotToast', { app: res.connector.name, bot: botName })
            : t('connectedAppToast', { app: res.connector.name }),
          'info',
        );
        onConnected();
      }
    } catch (e) {
      errorToast(e);
      setBusy(false);
    }
  };

  const toggleBot = (bid: string) =>
    setSelectedBots((prev) => (prev.includes(bid) ? prev.filter((x) => x !== bid) : [...prev, bid]));

  const steps = activeManifest ? setupStepsFor(activeManifest) : [];
  const rawDocsUrl = activeManifest?.setup?.docsUrl?.trim() ?? '';
  const safeDocsUrl = /^https?:\/\//i.test(rawDocsUrl) ? rawDocsUrl : '';

  const renderField = ([k, prop]: [string, SchemaProp]) => (
    <SchemaField
      key={`${activeManifest?.id ?? 'custom'}:${k}`}
      fieldKey={k}
      prop={prop}
      value={cfgObj[k]}
      required={schemaProps.reqSet.has(k)}
      onChange={(nextVal) => {
        setCfgObj((prev) => ({ ...prev, [k]: nextVal }));
        setTestResult(null);
      }}
      onClear={() => {
        setCfgObj((prev) => {
          const next = { ...prev };
          delete next[k];
          return next;
        });
        setTestResult(null);
      }}
    />
  );

  return (
    <div className="modal-bg" onClick={onClose}>
      <div
        className="modal conn-modal conn-connect-modal"
        role="dialog"
        aria-modal="true"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="bot-ref-head">
          <div className="row">
            <Icon name="plug" size={15} />
            <strong>{botName ? t('connectAppToBotTitle', { name: botName }) : t('connectAppTitle')}</strong>
          </div>
          <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>

        <div className="conn-connect-body">
          <p className="muted small conn-connect-lead">{t('connectAppLead')}</p>

          {/* Step 1: Compact A2 solid-icon app picker (shown only when 2+ app families exist; single-app jumps straight to auth) */}
          {groups.length === 0 ? (
            <div className="conn-detail-box muted small">{t('noAppsDiscovered')}</div>
          ) : groups.length > 1 ? (
            <div className="conn-pick-grid">
              {groups.map((g) => {
                const selected = activeGroup?.groupId === g.groupId;
                const boundN = connectedCountByGroup.get(g.groupId) ?? 0;
                return (
                  <button
                    type="button"
                    key={g.groupId}
                    className={`conn-pick-card ${selected ? 'selected' : ''}`}
                    onClick={() => selectGroup(g)}
                  >
                    <div className="conn-pick-top">
                      <ConnectorAppIcon iconKey={g.icon} iconData={g.iconData} size="sm" />
                      {boundN > 0 && (
                        <span className="conn-a2-status tone-ok">
                          <span className="conn-dot ok" />
                          <span>{t('connectedCountShort', { n: boundN })}</span>
                        </span>
                      )}
                    </div>
                    <div className="conn-pick-name">{appGroupName(g)}</div>
                    <div className="conn-pick-desc">{appGroupValue(g)}</div>
                  </button>
                );
              })}
            </div>
          ) : null}

          {/* Step 2: 1-step inline authorization form for selected app */}
          {activeGroup && activeManifest && (
            <div className="conn-auth-box">
              <div className="conn-auth-head">
                <ConnectorAppIcon iconKey={activeManifest.icon || activeGroup.icon} iconData={activeManifest.iconData} size="sm" />
                <div className="grow">
                  <div className="row wrap">
                    <strong>{appGroupName(activeGroup)}</strong>
                    {groups.length === 1 && (connectedCountByGroup.get(activeGroup.groupId) ?? 0) > 0 && (
                      <span className="conn-a2-status tone-ok">
                        <span className="conn-dot ok" />
                        <span>{t('connectedCountShort', { n: connectedCountByGroup.get(activeGroup.groupId) ?? 0 })}</span>
                      </span>
                    )}
                    {botName && (
                      <span className="pill">
                        <Icon name="bot" size={11} /> {t('autoBindBotChip', { name: botName })}
                      </span>
                    )}
                  </div>
                  <div className="muted small">{appGroupValue(activeGroup)}</div>
                </div>
              </div>

            {/* Variant switcher when an app has multiple modes (e.g. Feishu Enterprise vs Personal) */}
            {activeGroup.variants.length > 1 && (
              <div className="conn-variant-bar" role="radiogroup">
                {activeGroup.variants.map((v) => {
                  const active = activeManifest.id === v.id;
                  return (
                    <button
                      type="button"
                      key={v.id}
                      className={`conn-variant-pill ${active ? 'active' : ''}`}
                      onClick={() => setVariantId(v.id)}
                    >
                      <span>{variantModeLabel(v)}</span>
                      {v.setup?.recommended && <span className="conn-tag-rec">{t('tagRecommended')}</span>}
                      {v.setup?.experimental && <span className="conn-tag-exp">{t('tagExperimental')}</span>}
                    </button>
                  );
                })}
              </div>
            )}

            {/* Honest experimental note for personal bridges */}
            {activeManifest.setup?.experimental && (
              <div className="conn-exp-note small">
                <Icon name="alert" size={13} />
                <span>{t('experimentalBridgeNote')}</span>
              </div>
            )}

            {/* Collapsible 3-step setup guidance */}
            {steps.length > 0 && (
              <div className="conn-guide-wrap">
                <div className="conn-guide-head">
                  <button
                    type="button"
                    className="conn-guide-toggle"
                    aria-expanded={showGuide}
                    onClick={() => setShowGuide((v) => !v)}
                  >
                    <Icon name={showGuide ? 'down' : 'chevron'} size={12} />
                    <span>{t('setupGuideToggle', { n: steps.length })}</span>
                  </button>
                  {safeDocsUrl && (
                    <button
                      type="button"
                      className="conn-guide-link"
                      onClick={() => openUrl(safeDocsUrl)}
                    >
                      {t('openPlatformConsole')} ↗
                    </button>
                  )}
                </div>
                {showGuide && (
                  <ol className="conn-guide-steps small">
                    {steps.map((s, idx) => (
                      <li key={idx}>{s}</li>
                    ))}
                  </ol>
                )}
              </div>
            )}

            {/* Essential credential inputs */}
            <div className="form conn-auth-fields">
              {!rawJson ? (
                schemaProps.primary.map(renderField)
              ) : (
                <div className="field">
                  <label className="small">{t('connectorConfigJson')}</label>
                  <textarea
                    className="mono"
                    rows={4}
                    value={configStr}
                    onChange={(e) => {
                      setConfigStr(e.target.value);
                      setTestResult(null);
                    }}
                  />
                </div>
              )}

              {/* Reassuring Owner Auto-Claim hint */}
              {activeManifest.setup?.supportsOwnerClaim && (
                <div className="conn-claim-hint small">
                  <Icon name="check" size={13} />
                  <span>{t('ownerAutoClaimHint')}</span>
                </div>
              )}

              {/* Bot picker only when opened globally (no pre-bound botId) */}
              {!botId && bots.length > 0 && (
                <div className="field">
                  <label className="small">{t('bindBotsLabel')}</label>
                  <div className="row wrap">
                    {bots.map((b) => (
                      <label key={b.id} className="pill conn-check-pill">
                        <input
                          type="checkbox"
                          checked={selectedBots.includes(b.id)}
                          onChange={() => toggleBot(b.id)}
                        />
                        {b.name}
                      </label>
                    ))}
                  </div>
                </div>
              )}

              {/* Advanced disclosure: name, optional fields, transport/command/cwd, raw JSON */}
              <button
                type="button"
                className="link-btn small conn-adv-toggle"
                onClick={() => setShowAdvanced((v) => !v)}
              >
                <Icon name={showAdvanced ? 'down' : 'chevron'} size={11} /> {t('advancedSettings')}
              </button>

              {showAdvanced && (
                <div className="conn-adv-panel">
                  <div className="field">
                    <label className="small">{t('accountAliasLabel')}</label>
                    <input value={accountName} onChange={(e) => setAccountName(e.target.value)} />
                  </div>
                  {!rawJson && schemaProps.secondary.map(renderField)}
                  <div className="field">
                    <label className="small">{t('transportMode')}</label>
                    <div className="row wrap">
                      <label className="row check small">
                        <input type="radio" checked={mode === 'managed'} onChange={() => setMode('managed')} />
                        {t('modeManaged')}
                      </label>
                      <label className="row check small">
                        <input type="radio" checked={mode === 'standalone'} onChange={() => setMode('standalone')} />
                        {t('modeStandalone')}
                      </label>
                    </div>
                  </div>
                  {mode === 'managed' && (
                    <>
                      <div className="field">
                        <label className="small">{t('managedCommand')}</label>
                        <input className="mono" value={commandStr} onChange={(e) => setCommandStr(e.target.value)} />
                      </div>
                      <div className="field">
                        <label className="small">{t('managedCwd')}</label>
                        <input className="mono" value={cwd} onChange={(e) => setCwd(e.target.value)} />
                      </div>
                    </>
                  )}
                  <button
                    type="button"
                    className="link-btn small"
                    onClick={() => {
                      if (!rawJson) {
                        setConfigStr(JSON.stringify(cfgObj, null, 2));
                        setRawJson(true);
                      } else {
                        const parsed = parseConfigObject(configStr);
                        if (!parsed) {
                          toast(t('invalidJson'), 'error');
                          return;
                        }
                        setCfgObj(parsed);
                        setRawJson(false);
                      }
                    }}
                  >
                    {rawJson ? t('formFieldsMode') : t('rawJsonMode')}
                  </button>
                </div>
              )}

              {/* Live credential check feedback */}
              {testResult && (
                <div className={`conn-test-banner small ${testResult.ok ? 'ok' : 'err'}`}>
                  <Icon name={testResult.ok ? 'check' : 'alert'} size={13} />
                  <span>{testResult.msg}</span>
                </div>
              )}
            </div>
          </div>
          )}
        </div>

        {activeGroup && activeManifest && (
          <div className="row wrap conn-auth-actions conn-connect-actions">
            <button
              type="button"
              className="btn small"
              disabled={testing || busy}
              onClick={() => void runTest()}
            >
              {testing ? t('testingConnection') : t('testConnectionBtn')}
            </button>
            <span className="bot-bar-fill" />
            <button type="button" className="btn small" onClick={onClose}>
              {t('cancel')}
            </button>
            <button
              type="button"
              className="btn small primary"
              disabled={busy || testing}
              onClick={() => void submit()}
            >
              {busy ? t('connectingApp') : t('verifyAndConnectBtn')}
            </button>
          </div>
        )}

        {onOpenGlobal && (
          <div className="conn-connect-foot">
            <button type="button" className="link-btn small" onClick={onOpenGlobal}>
              {t('manageAllConnectorsLink')} →
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
