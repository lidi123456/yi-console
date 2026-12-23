// Lightweight 1-Step App Connection Modal (Chat-First v4).
// Merges related variants under one solid-icon card,
// shows collapsible setup guidance + live credential validation, auto-binds the current Bot,
// hides command/cwd/JSON behind "Advanced", and skips token reveal for managed connectors.

import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { writeClipboard } from '../clipboard';
import { getLang, getLangPref, getT, useLang } from '../i18n';
import {
  effectiveConnectorLocale,
  formatMissingSchemaFields,
  resolveManifestGroupName,
  resolveManifestModeLabel,
  resolveManifestName,
  resolveManifestSteps,
  resolveManifestSummary,
  resolveSchemaFieldText,
} from '../connectorI18n';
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
import { ConnectorAuthPanel, type ConfirmedAuthState } from './ConnectorAuthPanel';
import { SchemaField } from './ConnectorSchemaField';
import {
  areStringSetsEqual,
  isConnectorConfigDirty,
  isPrimaryBackdropPointerDown,
  shouldCloseModalOnBackdrop,
} from '../connectorModalGuard';
import { Icon } from './Icon';
import { BotAvatar } from './BotAvatar';
import { openUrl } from './PortsView';

export { SchemaField };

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

function currentConnectorLocale(): string {
  return effectiveConnectorLocale(
    getLangPref(),
    getLang(),
    typeof navigator !== 'undefined' ? navigator.language : undefined,
  );
}

/** Localized display name for a grouped external app (e.g. merged Feishu card). */
export function appGroupName(g: ManifestAppGroup, locale = currentConnectorLocale()): string {
  const fromManifest = resolveManifestGroupName(g.primary, locale);
  if (fromManifest) return fromManifest;
  if (g.groupId === 'feishu') return t('appGroupFeishuName');
  if (g.groupId === 'wechat') return t('appGroupWechatName');
  if (g.groupId === 'webhook') return t('appGroupWebhookName');
  if (g.groupId === 'email') return t('appGroupEmailName');
  if (g.groupId === 'gitlab') return t('appGroupGitlabName');
  if (g.groupId === 'jira') return t('appGroupJiraName');
  if (g.groupId === 'example-echo') return t('manifestExampleEchoName');
  return g.primary.groupName || g.primary.name || g.groupId;
}

/** Human-oriented value copy for a grouped app card (no low-level protocol jargon). */
export function appGroupValue(g: ManifestAppGroup, locale = currentConnectorLocale()): string {
  const fromManifest = resolveManifestSummary(g.primary, locale);
  if (fromManifest) return fromManifest;
  if (g.groupId === 'feishu') return t('appGroupFeishuValue');
  if (g.groupId === 'wechat') return t('appGroupWechatValue');
  if (g.groupId === 'webhook') return t('appGroupWebhookValue');
  if (g.groupId === 'email') return t('appGroupEmailValue');
  if (g.groupId === 'gitlab') return t('appGroupGitlabValue');
  if (g.groupId === 'jira') return t('appGroupJiraValue');
  if (g.groupId === 'example-echo') return t('manifestExampleEchoShort');
  return g.primary.setup?.summary || g.primary.description || g.primary.language || t('tileLocalExt');
}

/** Short mode label for variant pills inside a merged app. */
export function variantModeLabel(m: DiscoveredManifest, locale = currentConnectorLocale()): string {
  const fromManifest = resolveManifestModeLabel(m, locale);
  if (fromManifest) return fromManifest;
  if (m.id === 'feishu-bot') return t('variantFeishuEnterprise');
  if (m.id === 'wechat-ilink') return t('variantWechatPersonal');
  if (m.id === 'webhook') return t('variantWebhookGateway');
  if (m.id === 'email') return t('variantEmailImapSmtp');
  if (m.id === 'gitlab') return t('variantGitlabToken');
  if (m.id === 'jira') return t('variantJiraDual');
  return m.setup?.modeLabel || resolveManifestName(m, locale) || m.name || m.id;
}

/** Localized setup steps: manifest `i18n.<lang>.setup.steps`, falling back to built-in locales then `setup.steps`. */
function setupStepsFor(m: DiscoveredManifest, locale = currentConnectorLocale()): string[] {
  const fromManifest = resolveManifestSteps(m, locale);
  if (fromManifest) return fromManifest;
  if (m.id === 'feishu-bot') {
    return [t('feishuSetupStep1'), t('feishuSetupStep2'), t('feishuSetupStep3')];
  }
  if (m.id === 'wechat-ilink') {
    return [t('wechatSetupStep1'), t('wechatSetupStep2'), t('wechatSetupStep3')];
  }
  if (m.id === 'webhook') {
    return [t('webhookSetupStep1'), t('webhookSetupStep2'), t('webhookSetupStep3')];
  }
  if (m.id === 'email') {
    return [t('emailSetupStep1'), t('emailSetupStep2'), t('emailSetupStep3')];
  }
  if (m.id === 'gitlab') {
    return [t('gitlabSetupStep1'), t('gitlabSetupStep2'), t('gitlabSetupStep3')];
  }
  if (m.id === 'jira') {
    return [t('jiraSetupStep1'), t('jiraSetupStep2'), t('jiraSetupStep3')];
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

export interface ConnectRevealInfo {
  connectorId: string;
  name: string;
  token: string;
  gatewayUrl: string;
}

async function copyRevealText(text: string, label: string) {
  if (await writeClipboard(text)) {
    toast(t('copiedLabel', { label }), 'info');
  } else {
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
  // One-time irrecoverable secret: require explicit Done / close button instead of backdrop click.
  return (
    <div className="modal-bg">
      <div className="modal conn-modal" role="dialog" aria-modal="true">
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
  botAvatar,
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
  botAvatar?: string | null;
  bots: { id: string; name: string }[];
  overview: ConnectorsOverview;
  initialGroupId?: string;
  showDev?: boolean;
  onConnected: (reveal?: ConnectRevealInfo) => void;
  onOpenGlobal?: () => void;
  onClose: () => void;
}) {
  const [langPref, lang] = useLang();
  const locale = effectiveConnectorLocale(
    langPref,
    lang,
    typeof navigator !== 'undefined' ? navigator.language : undefined,
  );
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
  const initialSelectedBotsRef = useRef<string[]>(
    botId ? [botId] : bots.length === 1 ? [bots[0].id] : [],
  );
  const [selectedBots, setSelectedBots] = useState<string[]>(() => initialSelectedBotsRef.current);
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<{ ok: boolean; msg: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const [authState, setAuthState] = useState<ConfirmedAuthState | null>(null);
  const [authActive, setAuthActive] = useState(false);
  const [claimOwnerFromAuth, setClaimOwnerFromAuth] = useState(true);
  const backdropDownRef = useRef(false);
  const backdropUpRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useBack(true, () => {
    if (busy || testing) return false;
    onClose();
  });

  const defaultConfig = useMemo(() => schemaDefaults(activeManifest ?? undefined), [activeManifest]);
  const defaultAccountName = activeGroup
    ? appGroupName(activeGroup, locale)
    : (resolveManifestName(activeManifest, locale) ?? activeManifest?.name ?? '');
  const autoAccountNameRef = useRef<string>('');
  const defaultCommandStr = formatCommandArgv(activeManifest?.command ?? []);
  const defaultCwd = activeManifest?.dir ?? '';
  const isFormDirty = useMemo(() => {
    if (!activeManifest) return false;
    if (authActive || authState || testResult) return true;
    if (rawJson && configStr.trim() !== JSON.stringify(defaultConfig, null, 2).trim()) return true;
    if (isConnectorConfigDirty(cfgObj, defaultConfig)) return true;
    if (accountName.trim() !== '' && accountName !== defaultAccountName) return true;
    if (mode !== 'managed') return true;
    if (commandStr !== defaultCommandStr || cwd !== defaultCwd) return true;
    if (!botId && !areStringSetsEqual(selectedBots, initialSelectedBotsRef.current)) return true;
    return false;
  }, [
    activeManifest,
    authActive,
    authState,
    testResult,
    rawJson,
    configStr,
    defaultConfig,
    cfgObj,
    accountName,
    defaultAccountName,
    mode,
    commandStr,
    defaultCommandStr,
    cwd,
    defaultCwd,
    botId,
    selectedBots,
  ]);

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
  const activeSelectionRef = useRef({ manifest: activeManifest, group: activeGroup, locale });
  activeSelectionRef.current = { manifest: activeManifest, group: activeGroup, locale };

  // Reset form ONLY when the selected manifest ID changes so background overview refreshes never wipe user input
  useEffect(() => {
    const { manifest, group, locale: curLocale } = activeSelectionRef.current;
    if (!manifest) return;
    const defaults = schemaDefaults(manifest);
    const nextDefaultName = group
      ? appGroupName(group, curLocale)
      : (resolveManifestName(manifest, curLocale) ?? manifest.name);
    setCfgObj(defaults);
    setConfigStr(JSON.stringify(defaults, null, 2));
    autoAccountNameRef.current = nextDefaultName;
    setAccountName(nextDefaultName);
    setMode('managed');
    setCommandStr(formatCommandArgv(manifest.command ?? []));
    setCwd(manifest.dir ?? '');
    setRawJson(false);
    setShowAdvanced(false);
    setTestResult(null);
    setAuthState(null);
    setAuthActive(false);
    setClaimOwnerFromAuth(true);
  }, [activeManifestId]);

  // Keep unmodified default accountName in sync when UI/system language changes while modal is open.
  useEffect(() => {
    if (!activeManifestId) return;
    const prevAuto = autoAccountNameRef.current;
    if (prevAuto === defaultAccountName) return;
    autoAccountNameRef.current = defaultAccountName;
    setAccountName((cur) => (cur === prevAuto ? defaultAccountName : cur));
  }, [defaultAccountName, activeManifestId]);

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
    // fields marked `"x-advanced": true` or legacy secondary keys tucked in Advanced!
    const secondaryKeys = new Set(['domain', 'defaultChatId', 'ownerOpenId', 'ownerId', 'outboundWebhookUrl']);
    const isSecondary = ([k, prop]: [string, SchemaProp]) =>
      !reqSet.has(k) && (Boolean(prop['x-advanced']) || secondaryKeys.has(k));
    const primary = entries.filter((e) => !isSecondary(e));
    const secondary = entries.filter((e) => isSecondary(e));
    return { primary, secondary, reqSet };
  }, [activeManifest]);

  const isInteractiveAuth =
    activeManifest?.setup?.authType === 'qrcode' || activeManifest?.setup?.authType === 'interactive';
  const authProvidedKeys = useMemo(() => new Set(authState?.providedKeys ?? []), [authState]);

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
    // Client-side required field check with localized field labels (skipping keys already supplied
    // server-side via a confirmed interactive authSessionId).
    const missing: string[] = [];
    for (const [k, prop] of [...schemaProps.primary, ...schemaProps.secondary]) {
      if (!schemaProps.reqSet.has(k)) continue;
      if (authProvidedKeys.has(k)) continue;
      const v = cfg[k];
      if (v === undefined || v === null || (typeof v === 'string' && !v.trim())) {
        missing.push(resolveSchemaFieldText(prop, k, locale).title);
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
        authSessionId: authState?.authSessionId,
      });
      if (!mountedRef.current) return false;
      if (res.ok) {
        setTestResult({ ok: true, msg: res.detail || t('connectTestOk') });
        return true;
      }
      const schemaRawProps = (activeManifest.configSchema as { properties?: Record<string, SchemaProp> } | undefined)
        ?.properties;
      const errMsg = res.error?.startsWith('Missing required field(s):')
        ? t('missingRequiredFields', {
            fields: formatMissingSchemaFields(
              res.error.replace(/^Missing required field\(s\):\s*/i, '').split(','),
              schemaRawProps,
              locale,
            ).join(' / '),
          })
        : res.error || t('connectTestFailed');
      setTestResult({ ok: false, msg: errMsg });
      return false;
    } catch (e) {
      if (mountedRef.current) {
        setTestResult({ ok: false, msg: String((e as Error)?.message ?? e) });
      }
      return false;
    } finally {
      if (mountedRef.current) setTesting(false);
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
        if (!mountedRef.current) return;
        if (!ok) {
          setBusy(false);
          return;
        }
      }
      if (!mountedRef.current) return;
      const label = accountName.trim() || appGroupName(activeGroup, locale);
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
        manifestId: activeManifest.id,
        manifestDir: activeManifest.dir,
        authSessionId: authState?.authSessionId,
        claimOwnerFromAuth: authState ? claimOwnerFromAuth : undefined,
        bindings: targetBots.map((id) => ({ botId: id, enabled: true })),
      });
      if (!mountedRef.current) return;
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
      if (mountedRef.current) setBusy(false);
    }
  };

  const toggleBot = (bid: string) =>
    setSelectedBots((prev) => (prev.includes(bid) ? prev.filter((x) => x !== bid) : [...prev, bid]));

  const steps = activeManifest ? setupStepsFor(activeManifest, locale) : [];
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
    <div
      className="modal-bg"
      onPointerDown={(e) => {
        backdropDownRef.current = isPrimaryBackdropPointerDown(e);
        backdropUpRef.current = false;
      }}
      onPointerUp={(e) => {
        if (e.isPrimary === false) return;
        backdropUpRef.current = e.target === e.currentTarget;
      }}
      onPointerCancel={() => {
        backdropDownRef.current = false;
        backdropUpRef.current = false;
      }}
      onClick={() => {
        const startedOnBackdrop = backdropDownRef.current;
        const endedOnBackdrop = backdropUpRef.current;
        backdropDownRef.current = false;
        backdropUpRef.current = false;
        if (
          shouldCloseModalOnBackdrop({
            startedOnBackdrop,
            endedOnBackdrop,
            busy: testing || busy || authActive,
            dirty: isFormDirty,
          })
        ) {
          onClose();
        }
      }}
    >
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
          <button type="button" className="icon-btn" title={t('close')} disabled={busy || testing} onClick={onClose}>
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
                    <div className="conn-pick-name">{appGroupName(g, locale)}</div>
                    <div className="conn-pick-desc">{appGroupValue(g, locale)}</div>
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
                    <strong>{appGroupName(activeGroup, locale)}</strong>
                    {groups.length === 1 && (connectedCountByGroup.get(activeGroup.groupId) ?? 0) > 0 && (
                      <span className="conn-a2-status tone-ok">
                        <span className="conn-dot ok" />
                        <span>{t('connectedCountShort', { n: connectedCountByGroup.get(activeGroup.groupId) ?? 0 })}</span>
                      </span>
                    )}
                    {botName && (
                      <span className="pill bot-pill-with-avatar">
                        <BotAvatar avatar={botAvatar} botId={botId} name={botName} size={14} /> {t('autoBindBotChip', { name: botName })}
                      </span>
                    )}
                  </div>
                  <div className="muted small">{appGroupValue(activeGroup, locale)}</div>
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
                      <span>{variantModeLabel(v, locale)}</span>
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

            {/* Interactive QR / Device-Code authentication panel when manifest declares authType=qrcode|interactive */}
            {isInteractiveAuth && mode === 'managed' && (
              <ConnectorAuthPanel
                manifestId={activeManifest.id}
                manifestDir={activeManifest.dir}
                config={cfgObj}
                onConfirmed={(st) => {
                  setAuthState(st);
                  setTestResult(null);
                }}
                onCleared={() => {
                  setAuthState(null);
                }}
                onActiveChange={setAuthActive}
              />
            )}

            {isInteractiveAuth && authState?.ownerHint?.id && (
              <label className="row check small conn-auth-owner-check">
                <input
                  type="checkbox"
                  checked={claimOwnerFromAuth}
                  onChange={(e) => setClaimOwnerFromAuth(e.target.checked)}
                />
                <span>{t('authClaimOwnerCheck')}</span>
              </label>
            )}

            {/* Essential credential inputs */}
            <div className="form conn-auth-fields">
              {!rawJson ? (
                (isInteractiveAuth
                  ? schemaProps.primary.filter(([k]) => !authProvidedKeys.has(k) && !schemaProps.reqSet.has(k))
                  : schemaProps.primary
                ).map(renderField)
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

              {/* Hint that secondary user OAuth (e.g. Feishu UAT) can be enabled immediately after saving */}
              {activeManifest.setup?.secondaryAuth && (
                <div className="conn-claim-hint small">
                  <Icon name="key" size={13} />
                  <span>{t('secondaryAuthAfterSaveHint')}</span>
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
                  {!rawJson &&
                    (isInteractiveAuth
                      ? [
                          ...schemaProps.primary.filter(([k]) => schemaProps.reqSet.has(k) || authProvidedKeys.has(k)),
                          ...schemaProps.secondary,
                        ]
                      : schemaProps.secondary
                    ).map(renderField)}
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

            </div>
          </div>
          )}
        </div>

        {activeGroup && activeManifest && (
          <>
            {/* Live credential check feedback pinned above footer actions so failures are never hidden below scroll fold */}
            {testResult && (
              <div
                className={`conn-test-banner small ${testResult.ok ? 'ok' : 'err'}`}
                role={testResult.ok ? 'status' : 'alert'}
              >
                <Icon name={testResult.ok ? 'check' : 'alert'} size={13} />
                <span>{testResult.msg}</span>
              </div>
            )}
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
              <button type="button" className="btn small" disabled={busy || testing} onClick={onClose}>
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
          </>
        )}

        {onOpenGlobal && (
          <div className="conn-connect-foot">
            <button type="button" className="link-btn small" disabled={busy || testing} onClick={onOpenGlobal}>
              {t('manageAllConnectorsLink')} →
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
