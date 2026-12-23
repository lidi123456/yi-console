// Purified Global A2 External App Directory & Multi-Account Management Sheets (v4).
// Shows ONLY external app connectors (built-in triggers & App notifications live in Bot Details;
// developer-only connectors such as `example-echo` appear only when Developer Mode is enabled).
// Developer controls (YCP gateway, custom standalone WS connector, install from folder/Git, dev mode)
// live tucked inside the top-right `⋯` menu.

import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { writeClipboard } from '../clipboard';
import { getT, useLang } from '../i18n';
import { errorToast, navigate, toast, useStore } from '../store';
import { lsGet, lsSet, timeAgo } from '../util';
import {
  CONNECTORS_CHANGED_EVENT,
  formatCommandArgv,
  normSrc,
  parseCommandArgv,
  refreshBots,
  useBotCall,
  useBotList,
  useBotSource,
  useBots,
  type ActionPolicy,
  type BotEntry,
  type ConnectorBinding,
  type ConnectorToolDef,
  type ConnectorsOverview,
  type DiscoveredManifest,
  type ExternalConnector,
  type ExternalConnectorEntry,
  type GatewayStatus,
  type LiveConnectorStatus,
  type OutboxRow,
  type PolicyDecision,
  type SchemaProp,
} from '../bots';
import { fmtTime } from './BotActivity';
import { askConfirm, askText, openMenu } from './Overlay';
import { Icon } from './Icon';
import { BotAvatar } from './BotAvatar';
import {
  ConnectorAppIcon,
  categorySortKey,
  groupManifests,
  matchManifestForEntry,
  resolveExternalMeta,
  type ManifestAppGroup,
} from './ConnectorIcons';
import {
  ConnectAppModal,
  TokenRevealModal,
  appGroupName,
  appGroupValue,
  parseConfigObject,
  schemaDefaults,
  type ConnectRevealInfo,
} from './ConnectAppModal';
import { SchemaField } from './ConnectorSchemaField';
import { effectiveConnectorLocale, resolveManifestName } from '../connectorI18n';
import { ConnectorAuthPanel, type ConfirmedAuthState } from './ConnectorAuthPanel';
import {
  areStringSetsEqual,
  isConnectorConfigDirty,
  isPrimaryBackdropPointerDown,
  shouldCloseModalOnBackdrop,
} from '../connectorModalGuard';

const t = getT('bots');
const ALL_SCOPES = ['inbox:write', 'outbox:write', 'mcp:expose', 'interactions:resolve', 'resources:read'] as const;
const DEV_MODE_KEY = 'conn-dev-mode';

async function copyClip(text: string, label: string) {
  if (await writeClipboard(text)) {
    toast(t('copiedLabel', { label }), 'info');
  } else {
    toast(t('copyFailed'), 'error');
  }
}

function capLabel(c: string): string {
  switch (c) {
    case 'inbox':
      return t('capInbox');
    case 'outbox':
      return t('capOutbox');
    case 'outbox.interactive':
      return t('capInteractive');
    case 'outbox.update':
      return t('capUpdate');
    case 'outbox.stream':
      return t('capStream');
    case 'outbox.react':
      return t('capReact');
    case 'mcp':
      return t('capMcp');
    case 'tools':
      return t('capTools');
    case 'resources.context':
    case 'context.read':
      return t('capContext');
    case 'resources.media':
    case 'media.fetch':
      return t('capMedia');
    case 'interactions':
      return t('capInteractive');
    default:
      return c;
  }
}

function categoryLabel(cat: string): string {
  switch (cat) {
    case 'messaging':
      return t('catMessaging');
    case 'productivity':
      return t('catProductivity');
    case 'automation':
      return t('catAutomation');
    case 'developer':
      return t('catDeveloper');
    default:
      return cat.charAt(0).toUpperCase() + cat.slice(1);
  }
}

function outboxStateLabel(s: string) {
  switch (s) {
    case 'sent':
      return t('outboxSent');
    case 'leased':
      return t('outboxLeased');
    case 'gone':
      return t('outboxGone');
    case 'failed':
      return t('outboxFailed');
    default:
      return t('outboxPending');
  }
}

function riskLabel(r: string) {
  if (r === 'read') return t('toolReadOnly');
  if (r === 'destructive') return t('toolDestructive');
  return t('toolWrites');
}

function defaultDecisionForRisk(policy: ActionPolicy | undefined, risk: string): PolicyDecision {
  if (risk === 'read') return policy?.toolRead ?? 'auto';
  if (risk === 'destructive') return policy?.toolDestructive ?? 'confirm';
  return policy?.toolWrite ?? 'confirm';
}

/** Secondary User OAuth (e.g. Feishu UAT) status badge, interactive Device Flow panel, and 1-click revoke.
 * Strictly decoupled from `connectors.update` (never passes secondary authSessionId to config save). */
function SecondaryAuthSection({
  connectorId,
  config,
  live,
  secondaryAuth,
  onChanged,
  onActiveChange,
}: {
  connectorId: string;
  config: Record<string, unknown>;
  live: LiveConnectorStatus | null;
  secondaryAuth: { mode: string; requiresFields?: string[] };
  onChanged: () => void;
  onActiveChange?: (active: boolean) => void;
}) {
  useLang();
  const botCall = useBotCall();
  const [localConfirmed, setLocalConfirmed] = useState(false);
  const [localLabel, setLocalLabel] = useState<string>('');
  const [panelResetKey, setPanelResetKey] = useState(0);
  const [revoking, setRevoking] = useState(false);

  const metrics = live?.metrics && typeof live.metrics === 'object' ? live.metrics : {};
  const liveAuthorized = Boolean(metrics.uatAuthorized);
  const prevLiveAuthRef = useRef<boolean>(liveAuthorized);

  useEffect(() => {
    setLocalConfirmed(false);
    setLocalLabel('');
    setPanelResetKey((k) => k + 1);
    prevLiveAuthRef.current = Boolean(live?.metrics && typeof live.metrics === 'object' && live.metrics.uatAuthorized);
  }, [connectorId]);

  useEffect(() => {
    const prev = prevLiveAuthRef.current;
    prevLiveAuthRef.current = liveAuthorized;
    if (liveAuthorized) {
      // Daemon live metrics have caught up; hand off source-of-truth from local optimistic state.
      setLocalConfirmed(false);
      setLocalLabel('');
    } else if (prev && !liveAuthorized) {
      // External revocation (e.g. via AI tool or sibling modal): clear optimistic state & reset panel.
      setLocalConfirmed(false);
      setLocalLabel('');
      setPanelResetKey((k) => k + 1);
    }
  }, [liveAuthorized]);

  const uatAuthorized = liveAuthorized || localConfirmed;
  const uatUserName =
    (typeof metrics.uatUserName === 'string' && metrics.uatUserName.trim()) ||
    localLabel ||
    (typeof metrics.uatUserOpenId === 'string' ? metrics.uatUserOpenId.trim() : '');
  const uatScopeCount = typeof metrics.uatScopeCount === 'number' ? metrics.uatScopeCount : 0;

  const missingReq = (secondaryAuth.requiresFields ?? []).filter((k) => {
    const v = config[k];
    return v === undefined || v === null || (typeof v === 'string' && !v.trim());
  });

  const revoke = async () => {
    if (
      !(await askConfirm({
        title: t('uatRevokeConfirmTitle'),
        message: t('uatRevokeConfirmBody'),
        danger: true,
      }))
    ) {
      return;
    }
    setRevoking(true);
    try {
      await botCall('connectors.auth', { action: 'revoke', id: connectorId });
      setLocalConfirmed(false);
      setLocalLabel('');
      setPanelResetKey((k) => k + 1);
      toast(t('uatRevokedToast'), 'info');
      onChanged();
    } catch (e) {
      errorToast(e);
    } finally {
      setRevoking(false);
    }
  };

  return (
    <div className="conn-uat-section">
      <div className="row wrap conn-uat-head">
        <div className="row wrap">
          <strong className="small">{t('uatSectionTitle')}</strong>
          <span className={`pill conn-uat-badge ${uatAuthorized ? 'is-ok' : 'is-off'}`}>
            <span className={`conn-dot ${uatAuthorized ? 'ok' : 'idle'}`} />
            {uatAuthorized ? t('uatAuthorizedBadge') : t('uatNotAuthorizedBadge')}
          </span>
        </div>
        <span className="bot-bar-fill" />
        {uatAuthorized && (
          <button
            type="button"
            className="btn small conn-btn-danger"
            disabled={revoking}
            onClick={() => void revoke()}
          >
            <Icon name="trash" size={12} /> {t('uatRevokeBtn')}
          </button>
        )}
      </div>

      {uatAuthorized && (uatUserName || uatScopeCount > 0) && (
        <div className="conn-uat-meta muted small">
          {uatUserName && <span>{uatUserName}</span>}
          {uatUserName && uatScopeCount > 0 && <span className="conn-sep">·</span>}
          {uatScopeCount > 0 && <span>{t('uatScopeCount', { n: uatScopeCount })}</span>}
        </div>
      )}

      {missingReq.length > 0 ? (
        <p className="muted small conn-qr-lead">{t('uatMissingBaseCredsHint')}</p>
      ) : (
        <ConnectorAuthPanel
          key={panelResetKey}
          mode="secondary_oauth"
          secondaryAuth
          connectorId={connectorId}
          config={config}
          onConfirmed={(st) => {
            setLocalConfirmed(true);
            if (st.accountLabel) setLocalLabel(st.accountLabel);
            onChanged();
          }}
          onCleared={() => {}}
          onActiveChange={onActiveChange}
        />
      )}
    </div>
  );
}

/** Recent outbound deliveries & one-click retry */
function DeliveriesPanel({ connectorId }: { connectorId: string }) {
  const botCall = useBotCall();
  const [rows, setRows] = useState<OutboxRow[] | null>(null);
  const [retrying, setRetrying] = useState<string | null>(null);
  const reqIdRef = useRef(0);

  const load = () => {
    const reqId = ++reqIdRef.current;
    return botCall<{ items: OutboxRow[] }>('connectors.outbox', { connectorId, limit: 40 })
      .then((r) => {
        if (reqId !== reqIdRef.current) return;
        setRows(r.items ?? []);
      })
      .catch((e) => {
        if (reqId !== reqIdRef.current) return;
        errorToast(e);
      });
  };

  useEffect(() => {
    setRows(null);
    void load();
    return () => {
      reqIdRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connectorId]);

  const retry = async (id: string) => {
    setRetrying(id);
    try {
      await botCall('connectors.retryOutbox', { id });
      await load();
    } catch (e) {
      errorToast(e);
    } finally {
      setRetrying(null);
    }
  };

  return (
    <div className="conn-tab-panel">
      <div className="conn-drawer-head">
        <strong>{t('deliveriesTitle')}</strong>
        <button type="button" className="icon-btn" title={t('refresh')} onClick={load}>
          <Icon name="refresh" size={13} />
        </button>
      </div>
      {!rows ? (
        <p className="muted small">{t('loading')}</p>
      ) : rows.length === 0 ? (
        <p className="muted small">{t('outboxEmpty')}</p>
      ) : (
        <div className="bot-outbox-list">
          {rows.map((o) => (
            <div key={o.id} className="bot-outbox-row">
              <span className="muted small">{fmtTime(o.createdAt)}</span>
              <span className={`pill bot-outbox-${o.state}`}>{outboxStateLabel(o.state)}</span>
              <span className="bot-outbox-text truncate" title={o.payload?.text ?? ''}>
                {o.payload?.text || o.id}
              </span>
              {o.attempts > 1 && <span className="muted small">{t('outboxRetry', { n: o.attempts })}</span>}
              {o.error && (
                <span className="muted small truncate" title={o.error}>
                  {o.error}
                </span>
              )}
              {(o.state === 'failed' || o.state === 'pending') && (
                <button
                  type="button"
                  className="btn small"
                  disabled={retrying === o.id}
                  onClick={() => retry(o.id)}
                >
                  {t('retryOutbox')}
                </button>
              )}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/** User-facing Capabilities & Per-Tool Autonomy switches (Auto / Confirm / Deny), with JSON debugger tucked away. */
function CapabilitiesPanel({
  entry,
  bots,
  src,
  devMode,
}: {
  entry: ExternalConnectorEntry;
  bots: BotEntry[];
  src: string;
  devMode: boolean;
}) {
  const [, lang] = useLang();
  const botCall = useBotCall();
  const servers = entry.live?.mcpServers ?? [];
  const boundBots = useMemo(
    () => bots.filter((b) => entry.bindings.some((x) => x.botId === b.config.id && x.enabled)),
    [bots, entry.bindings],
  );
  const [targetBotId, setTargetBotId] = useState<string>(() => boundBots[0]?.config.id ?? '');
  useEffect(() => {
    if (!boundBots.some((b) => b.config.id === targetBotId)) {
      setTargetBotId(boundBots[0]?.config.id ?? '');
    }
  }, [boundBots, targetBotId]);

  const activeBot = useMemo(
    () => boundBots.find((b) => b.config.id === targetBotId) ?? boundBots[0] ?? null,
    [boundBots, targetBotId],
  );

  const [tools, setTools] = useState<ConnectorToolDef[] | null>(null);
  const [searchQuery, setSearchQuery] = useState('');
  const [errors, setErrors] = useState<{ name: string; error: string }[]>([]);
  const [savingKey, setSavingKey] = useState<string | null>(null);
  const [showDebug, setShowDebug] = useState(devMode);
  const [selectedTool, setSelectedTool] = useState<{ server: string; name: string } | null>(null);
  const [inputJson, setInputJson] = useState('{}');
  const [running, setRunning] = useState(false);
  const [output, setOutput] = useState<string | null>(null);

  const reqIdRef = useRef(0);

  const filteredTools = useMemo(() => {
    if (!tools) return [];
    const q = searchQuery.trim().toLowerCase();
    if (!q) return tools;
    return tools.filter(
      (tl) =>
        tl.name.toLowerCase().includes(q) ||
        (tl.description ?? '').toLowerCase().includes(q) ||
        (tl.risk ?? '').toLowerCase().includes(q) ||
        riskLabel(tl.risk).toLowerCase().includes(q),
    );
  }, [tools, searchQuery, lang]);

  const loadTools = () => {
    const reqId = ++reqIdRef.current;
    if (servers.length === 0) {
      setTools([]);
      setErrors([]);
      return;
    }
    setTools(null);
    botCall<{
      servers?: { server: { name: string }; tools: ConnectorToolDef[]; error?: string }[];
      tools?: ConnectorToolDef[];
    }>('connectors.tools', { connectorId: entry.connector.id })
      .then((res) => {
        if (reqId !== reqIdRef.current) return;
        const list = res.tools ?? [];
        setTools(list);
        setErrors(
          (res.servers ?? [])
            .filter((s) => s.error)
            .map((s) => ({ name: s.server.name, error: s.error! })),
        );
        if (list.length > 0) {
          setSelectedTool((cur) => {
            if (cur && list.some((tl) => (tl.server ?? servers[0]?.name ?? '') === cur.server && tl.name === cur.name)) {
              return cur;
            }
            return { server: list[0].server ?? servers[0]?.name ?? '', name: list[0].name };
          });
        } else {
          setSelectedTool(null);
        }
      })
      .catch((e) => {
        if (reqId !== reqIdRef.current) return;
        setTools([]);
        errorToast(e);
      });
  };

  useEffect(() => {
    setSearchQuery('');
    loadTools();
    return () => {
      reqIdRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [entry.connector.id, servers.length]);

  const setToolPolicy = async (toolKey: string, decision: PolicyDecision) => {
    if (!activeBot) return;
    setSavingKey(toolKey);
    try {
      const nextPolicy: ActionPolicy = {
        replyOwner: activeBot.config.policy?.replyOwner ?? 'auto',
        replyExternal: activeBot.config.policy?.replyExternal ?? 'confirm',
        sendExternal: activeBot.config.policy?.sendExternal ?? 'confirm',
        spawnReadonlyTask: activeBot.config.policy?.spawnReadonlyTask ?? 'auto',
        spawnMutateTask: activeBot.config.policy?.spawnMutateTask ?? 'confirm',
        toolRead: activeBot.config.policy?.toolRead ?? 'auto',
        toolWrite: activeBot.config.policy?.toolWrite ?? 'confirm',
        toolDestructive: activeBot.config.policy?.toolDestructive ?? 'confirm',
        toolOverrides: {
          ...(activeBot.config.policy?.toolOverrides ?? {}),
          [toolKey]: decision,
        },
      };
      await botCall('bots.save', { config: { ...activeBot.config, policy: nextPolicy } });
      await refreshBots(src);
    } catch (e) {
      errorToast(e);
    } finally {
      setSavingKey(null);
    }
  };

  const runTool = async () => {
    if (!selectedTool) return;
    const parsed = parseConfigObject(inputJson);
    if (!parsed) {
      toast(t('invalidJson'), 'error');
      return;
    }
    setRunning(true);
    setOutput(null);
    try {
      const res = await botCall('connectors.callTool', {
        connectorId: entry.connector.id,
        server: selectedTool.server,
        name: selectedTool.name,
        arguments: parsed,
      });
      setOutput(JSON.stringify(res, null, 2));
    } catch (e) {
      errorToast(e);
    } finally {
      setRunning(false);
    }
  };

  return (
    <div className="conn-tab-panel">
      <div className="conn-drawer-head">
        <strong>{t('capabilitiesAndPermsTitle')}</strong>
        <div className="row">
          {boundBots.length > 1 && (
            <select
              className="conn-bot-select"
              value={activeBot?.config.id ?? ''}
              onChange={(e) => setTargetBotId(e.target.value)}
            >
              {boundBots.map((b) => (
                <option key={b.config.id} value={b.config.id}>
                  {b.config.name}
                </option>
              ))}
            </select>
          )}
          <button type="button" className="icon-btn" title={t('refresh')} onClick={loadTools}>
            <Icon name="refresh" size={13} />
          </button>
        </div>
      </div>

      <p className="muted small">
        {activeBot
          ? t('capabilitiesPolicyHint', { bot: activeBot.config.name })
          : t('capabilitiesNoBotHint')}
      </p>

      {errors.map((e) => (
        <div key={e.name} className="bot-card-err small">
          {t('mcpServerError', { name: e.name, error: e.error })}
        </div>
      ))}

      {servers.length === 0 ? (
        <p className="muted small">{t('noMcpServers')}</p>
      ) : tools === null ? (
        <p className="muted small">{t('loading')}</p>
      ) : tools.length === 0 ? (
        <p className="muted small">{t('noTools')}</p>
      ) : (
        <>
          <div className="conn-cap-search-row">
            <label className="conn-search conn-cap-search grow">
              <Icon name="search" size={13} />
              <input
                type="search"
                value={searchQuery}
                onChange={(e) => setSearchQuery(e.target.value)}
                placeholder={t('capSearchPlaceholder')}
              />
            </label>
            <span className="conn-cap-count muted small">
              {searchQuery.trim()
                ? t('capSearchCountFiltered', { shown: filteredTools.length, total: tools.length })
                : t('capSearchCountTotal', { n: tools.length })}
            </span>
          </div>
          {filteredTools.length === 0 ? (
            <p className="muted small">{t('capSearchNoMatch')}</p>
          ) : (
            <div className="conn-cap-list">
              {filteredTools.map((tl) => {
                const srvName = tl.server ?? servers[0]?.name ?? '';
                const toolKey = `${srvName}:${tl.name}`;
                const defDec = defaultDecisionForRisk(activeBot?.config.policy, tl.risk);
                const curDec = activeBot?.config.policy?.toolOverrides?.[toolKey] ?? defDec;
                const busy = savingKey === toolKey;
                return (
                  <div key={toolKey} className="conn-cap-row">
                    <div className="conn-cap-info">
                      <div className="row wrap">
                        <strong className="mono conn-cap-name">{tl.name}</strong>
                        <span className={`pill ${tl.risk === 'destructive' ? 'pill-warn' : ''}`}>{riskLabel(tl.risk)}</span>
                      </div>
                      {tl.description && <div className="muted small conn-cap-desc">{tl.description}</div>}
                    </div>
                    {activeBot && (
                      <div className="conn-seg" role="radiogroup" aria-label={tl.name}>
                        {(['auto', 'confirm', 'deny'] as const).map((dec) => (
                          <button
                            key={dec}
                            type="button"
                            disabled={busy}
                            className={`conn-seg-btn ${curDec === dec ? `active tone-${dec}` : ''}`}
                            onClick={() => void setToolPolicy(toolKey, dec)}
                          >
                            {dec === 'auto' ? t('segAuto') : dec === 'confirm' ? t('segConfirm') : t('segDeny')}
                          </button>
                        ))}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </>
      )}

      {/* Tucked developer debug tool runner */}
      {tools && tools.length > 0 && (
        <div className="conn-dev-box">
          <button
            type="button"
            className="link-btn small conn-adv-toggle"
            onClick={() => setShowDebug((v) => !v)}
          >
            <Icon name={showDebug ? 'down' : 'chevron'} size={11} /> {t('devToolRunnerToggle')}
          </button>
          {showDebug && (
            <div className="conn-tool-runner">
              <div className="field">
                <label className="small muted">{t('selectToolLabel')}</label>
                <select
                  value={selectedTool ? `${selectedTool.server}:${selectedTool.name}` : ''}
                  onChange={(e) => {
                    const idx = e.target.value.indexOf(':');
                    if (idx >= 0) {
                      setSelectedTool({
                        server: e.target.value.slice(0, idx),
                        name: e.target.value.slice(idx + 1),
                      });
                    }
                  }}
                >
                  {tools.map((tl) => {
                    const srv = tl.server ?? servers[0]?.name ?? '';
                    const key = `${srv}:${tl.name}`;
                    return (
                      <option key={key} value={key}>
                        {key}
                      </option>
                    );
                  })}
                </select>
              </div>
              <label className="small muted">{t('toolTestInput')}</label>
              <textarea
                className="mono"
                rows={3}
                value={inputJson}
                onChange={(e) => setInputJson(e.target.value)}
              />
              <div className="row">
                <button type="button" className="btn small primary" disabled={running || !selectedTool} onClick={runTool}>
                  <Icon name="play" size={12} /> {t('runToolTest')}
                </button>
              </div>
              {output !== null && <pre className="bot-approval-input">{output}</pre>}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/** Inline Bot Bindings & Scopes editor tab */
function BindingsTabPanel({
  entry,
  bots,
  onSaved,
  onStateChange,
}: {
  entry: ExternalConnectorEntry;
  bots: { id: string; name: string }[];
  onSaved: () => void;
  onStateChange?: (state: { dirty: boolean; busy: boolean }) => void;
}) {
  const botCall = useBotCall();
  type Draft = { botId: string; bound: boolean; enabled: boolean; scopes: string[]; metaStr: string };
  const buildDrafts = (botList: { id: string; name: string }[], bindings: ConnectorBinding[]): Draft[] =>
    botList.map((b) => {
      const ex = bindings.find((x) => x.botId === b.id);
      return {
        botId: b.id,
        bound: !!ex,
        enabled: ex?.enabled ?? true,
        scopes: ex?.scopes ?? [...ALL_SCOPES],
        metaStr: JSON.stringify(ex?.meta ?? {}, null, 0),
      };
    });

  const dirtyRef = useRef(false);
  const mountedRef = useRef(true);
  const onStateChangeRef = useRef(onStateChange);
  onStateChangeRef.current = onStateChange;
  const prevConnectorIdRef = useRef(entry.connector.id);
  const [drafts, setDrafts] = useState<Draft[]>(() => buildDrafts(bots, entry.bindings));
  const [showScopes, setShowScopes] = useState(false);
  const [dirty, setDirty] = useState(false);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      onStateChangeRef.current?.({ dirty: false, busy: false });
    };
  }, []);

  useEffect(() => {
    onStateChangeRef.current?.({ dirty, busy });
  }, [dirty, busy]);

  useEffect(() => {
    const switched = prevConnectorIdRef.current !== entry.connector.id;
    if (switched) {
      prevConnectorIdRef.current = entry.connector.id;
      dirtyRef.current = false;
      setDirty(false);
    }
    if (switched || !dirtyRef.current) {
      setDrafts(buildDrafts(bots, entry.bindings));
    }
  }, [entry.connector.id, entry.bindings, bots]);

  const patch = (botId: string, fn: (d: Draft) => Draft) => {
    dirtyRef.current = true;
    setDirty(true);
    setDrafts((prev) => prev.map((d) => (d.botId === botId ? fn(d) : d)));
  };

  const save = async () => {
    const payload: Array<Partial<ConnectorBinding>> = [];
    for (const d of drafts) {
      if (!d.bound) continue;
      const meta = parseConfigObject(d.metaStr);
      if (!meta) {
        toast(t('invalidJson'), 'error');
        return;
      }
      payload.push({ botId: d.botId, enabled: d.enabled, scopes: d.scopes, meta });
    }
    setBusy(true);
    try {
      await botCall('connectors.saveBindings', { connectorId: entry.connector.id, bindings: payload });
      if (!mountedRef.current) return;
      dirtyRef.current = false;
      setDirty(false);
      toast(t('saved'), 'info');
      onSaved();
    } catch (e) {
      errorToast(e);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  return (
    <div className="conn-tab-panel">
      <div className="row">
        <p className="muted small grow">{t('bindingsHint')}</p>
        <button type="button" className="link-btn small" onClick={() => setShowScopes((v) => !v)}>
          {showScopes ? t('hideAdvancedScopes') : t('showAdvancedScopes')}
        </button>
      </div>
      {bots.length === 0 ? (
        <p className="muted small">{t('noBots')}</p>
      ) : (
        <div className="conn-bindings-list">
          {drafts.map((d) => {
            const botName = bots.find((b) => b.id === d.botId)?.name ?? d.botId;
            return (
              <div key={d.botId} className={`conn-binding-card ${d.bound ? '' : 'off'}`}>
                <div className="row">
                  <label className="row check">
                    <input
                      type="checkbox"
                      checked={d.bound}
                      onChange={(e) => patch(d.botId, (x) => ({ ...x, bound: e.target.checked }))}
                    />
                    <strong>{botName}</strong>
                  </label>
                  <span className="bot-bar-fill" />
                  {d.bound && (
                    <label className="row check small">
                      <input
                        type="checkbox"
                        checked={d.enabled}
                        onChange={(e) => patch(d.botId, (x) => ({ ...x, enabled: e.target.checked }))}
                      />
                      {t('instanceEnabled')}
                    </label>
                  )}
                </div>
                {d.bound && showScopes && (
                  <>
                    <div className="row wrap">
                      {ALL_SCOPES.map((sc) => {
                        const has = d.scopes.includes(sc);
                        return (
                          <label key={sc} className="pill mono conn-check-pill">
                            <input
                              type="checkbox"
                              checked={has}
                              onChange={() =>
                                patch(d.botId, (x) => ({
                                  ...x,
                                  scopes: has ? x.scopes.filter((s) => s !== sc) : [...x.scopes, sc],
                                }))
                              }
                            />
                            {sc}
                          </label>
                        );
                      })}
                    </div>
                    <input
                      className="mono small"
                      value={d.metaStr}
                      onChange={(e) => patch(d.botId, (x) => ({ ...x, metaStr: e.target.value }))}
                      placeholder='{"chatId": "..."}'
                    />
                  </>
                )}
              </div>
            );
          })}
        </div>
      )}
      {bots.length > 0 && (
        <div className="row">
          <span className="bot-bar-fill" />
          <button type="button" className="btn small primary" disabled={busy} onClick={save}>
            {t('save')}
          </button>
        </div>
      )}
    </div>
  );
}

/** Focused YCP Gateway Settings Modal (opened from top-right `⋯` menu) */
function GatewayModal({
  gateway,
  onEditPort,
  onClose,
}: {
  gateway: GatewayStatus;
  onEditPort: () => void;
  onClose: () => void;
}) {
  useBack(true, onClose);
  const backdropDownRef = useRef(false);
  const backdropUpRef = useRef(false);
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
        if (shouldCloseModalOnBackdrop({ startedOnBackdrop, endedOnBackdrop })) {
          onClose();
        }
      }}
    >
      <div className="modal conn-modal" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="bot-ref-head">
          <div className="row">
            <span className={`conn-dot ${gateway.running ? 'ok' : 'err'}`} />
            <strong>{t('ycpGatewayTitle')}</strong>
            <span className="pill mono">{t('ycpVersionBadge', { v: gateway.protocolVersion })}</span>
          </div>
          <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>
        <p className="muted small">{t('ycpOverviewHint')}</p>
        <div className="conn-detail-box">
          <dl className="bot-kv">
            <dt>{t('gatewayUrl')}</dt>
            <dd className="mono">{gateway.url || t('gatewayStopped')}</dd>
            <dt>{t('discoveryFile')}</dt>
            <dd className="mono small muted">{gateway.discoveryPath}</dd>
          </dl>
          {gateway.error && <div className="bot-card-err small">{gateway.error}</div>}
        </div>
        <div className="row wrap">
          {gateway.url && (
            <button type="button" className="btn small" onClick={() => copyClip(gateway.url, t('gatewayUrl'))}>
              <Icon name="copy" size={12} /> {t('copyUrl')}
            </button>
          )}
          <button type="button" className="btn small" onClick={onEditPort}>
            {t('changePort')}
          </button>
          <span className="bot-bar-fill" />
          <button type="button" className="btn small primary" onClick={onClose}>
            {t('done')}
          </button>
        </div>
      </div>
    </div>
  );
}

/** Install a third-party connector extension from a local directory or Git URL */
function InstallExtensionModal({
  onInstalled,
  onClose,
}: {
  onInstalled: () => void;
  onClose: () => void;
}) {
  const botCall = useBotCall();
  const [source, setSource] = useState('');
  const [busy, setBusy] = useState(false);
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
    if (busy) return false;
    onClose();
  });

  const install = async () => {
    const src = source.trim();
    if (!src) return;
    setBusy(true);
    try {
      const res = await botCall<{ manifest?: { name?: string; id?: string } }>('connectors.install', {
        source: src,
      });
      if (!mountedRef.current) return;
      toast(t('installExtensionOk', { name: res.manifest?.name || res.manifest?.id || src }), 'info');
      onInstalled();
    } catch (e) {
      errorToast(e);
      if (mountedRef.current) setBusy(false);
    }
  };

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
            busy,
            dirty: source.trim().length > 0,
          })
        ) {
          onClose();
        }
      }}
    >
      <div className="modal conn-modal" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="bot-ref-head">
          <strong>{t('installExtensionTitle')}</strong>
          <button type="button" className="icon-btn" title={t('close')} disabled={busy} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>
        <p className="muted small">{t('installExtensionHint')}</p>
        <div className="form">
          <div className="field">
            <label>{t('installSourceLabel')}</label>
            <input
              className="mono"
              value={source}
              onChange={(e) => setSource(e.target.value)}
              placeholder={t('installSourcePlaceholder')}
            />
          </div>
        </div>
        <div className="row">
          <span className="bot-bar-fill" />
          <button type="button" className="btn" disabled={busy} onClick={onClose}>
            {t('cancel')}
          </button>
          <button type="button" className="btn primary" disabled={busy || !source.trim()} onClick={() => void install()}>
            {busy ? t('installingExtension') : t('installExtensionBtn')}
          </button>
        </div>
      </div>
    </div>
  );
}

/** Custom / Standalone Connector Create or Edit modal */
function CustomConnectorModal({
  initial,
  manifest,
  live,
  bots,
  onSecondaryChanged,
  onSaved,
  onClose,
}: {
  initial?: ExternalConnector;
  manifest?: DiscoveredManifest;
  live?: LiveConnectorStatus | null;
  bots: { id: string; name: string }[];
  onSecondaryChanged?: () => void;
  onSaved: (reveal?: ConnectRevealInfo) => void;
  onClose: () => void;
}) {
  const [langPref, lang] = useLang();
  const locale = effectiveConnectorLocale(
    langPref,
    lang,
    typeof navigator !== 'undefined' ? navigator.language : undefined,
  );
  const botCall = useBotCall();
  const isEdit = !!initial;

  const { schemaProps, schemaReqSet } = useMemo(() => {
    const schema = manifest?.configSchema as { required?: string[]; properties?: Record<string, SchemaProp> } | undefined;
    const raw = schema?.properties;
    return {
      schemaProps: raw ? (Object.entries(raw) as [string, SchemaProp][]) : [],
      schemaReqSet: new Set(schema?.required ?? []),
    };
  }, [manifest]);

  const initialConfig = useMemo<Record<string, unknown>>(() => {
    if (!initial) return schemaDefaults(manifest);
    const base: Record<string, unknown> = { ...(initial.config ?? {}) };
    for (const [k, prop] of schemaProps) {
      if (prop.type === 'boolean' && schemaReqSet.has(k) && base[k] === undefined) {
        base[k] = typeof prop.default === 'boolean' ? prop.default : false;
      }
    }
    return base;
  }, [initial, manifest, schemaProps, schemaReqSet]);

  const initialNameRef = useRef(initial?.name ?? resolveManifestName(manifest, locale) ?? manifest?.name ?? '');
  const [name, setName] = useState(initialNameRef.current);
  const [id, setId] = useState(initial?.id ?? '');
  const [mode, setMode] = useState<'standalone' | 'managed'>(
    (initial?.mode as 'standalone' | 'managed') ?? (manifest ? 'managed' : 'standalone'),
  );
  const [commandStr, setCommandStr] = useState(() => formatCommandArgv(initial?.command ?? manifest?.command ?? []));
  const [cwd, setCwd] = useState(initial?.cwd ?? manifest?.dir ?? '');
  const [cfgObj, setCfgObj] = useState<Record<string, unknown>>(() => initialConfig);
  const [configStr, setConfigStr] = useState(() => JSON.stringify(initialConfig, null, 2));
  const [rawJson, setRawJson] = useState(() => schemaProps.length === 0);
  const [enabled, setEnabled] = useState(initial?.enabled ?? true);
  const initialSelectedBotsRef = useRef<string[]>(!isEdit && bots.length === 1 ? [bots[0].id] : []);
  const [selectedBots, setSelectedBots] = useState<string[]>(() => initialSelectedBotsRef.current);
  const [busy, setBusy] = useState(false);
  const [authState, setAuthState] = useState<ConfirmedAuthState | null>(null);
  const [authActive, setAuthActive] = useState(false);
  const [secondaryAuthActive, setSecondaryAuthActive] = useState(false);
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
    if (busy) return false;
    onClose();
  });

  const isInteractiveAuth =
    manifest?.setup?.authType === 'qrcode' || manifest?.setup?.authType === 'interactive';
  const initialName = initialNameRef.current;
  const initialId = initial?.id ?? '';
  const initialMode: 'standalone' | 'managed' =
    (initial?.mode as 'standalone' | 'managed') ?? (manifest ? 'managed' : 'standalone');
  const initialCommandStr = formatCommandArgv(initial?.command ?? manifest?.command ?? []);
  const initialCwd = initial?.cwd ?? manifest?.dir ?? '';
  const initialEnabled = initial?.enabled ?? true;
  const initialConfigStr = useMemo(() => JSON.stringify(initialConfig, null, 2), [initialConfig]);
  const isCustomDirty = useMemo(() => {
    if (authActive || authState) return true;
    if (name !== initialName || id !== initialId || mode !== initialMode || enabled !== initialEnabled) return true;
    if (commandStr !== initialCommandStr || cwd !== initialCwd) return true;
    if (!isEdit && !areStringSetsEqual(selectedBots, initialSelectedBotsRef.current)) return true;
    if (rawJson) return configStr.trim() !== initialConfigStr.trim();
    return isConnectorConfigDirty(cfgObj, initialConfig);
  }, [
    authActive,
    authState,
    name,
    initialName,
    id,
    initialId,
    mode,
    initialMode,
    enabled,
    initialEnabled,
    commandStr,
    initialCommandStr,
    cwd,
    initialCwd,
    isEdit,
    selectedBots,
    rawJson,
    configStr,
    initialConfigStr,
    cfgObj,
    initialConfig,
  ]);

  const toggleBot = (bid: string) =>
    setSelectedBots((prev) => (prev.includes(bid) ? prev.filter((x) => x !== bid) : [...prev, bid]));

  const submit = async () => {
    if (!name.trim()) return;
    let parsedConfig: Record<string, unknown> = {};
    if (rawJson) {
      const parsed = parseConfigObject(configStr);
      if (!parsed) {
        toast(t('invalidJson'), 'error');
        return;
      }
      parsedConfig = parsed;
    } else {
      parsedConfig = cfgObj;
    }
    const command = parseCommandArgv(commandStr);
    if (mode === 'managed' && command.length === 0) {
      toast(t('managedCommandRequired'), 'error');
      return;
    }
    setBusy(true);
    try {
      if (isEdit && initial) {
        const res = await botCall<{
          connector?: ExternalConnector;
          token?: string;
          gateway?: { url: string };
        }>('connectors.update', {
          id: initial.id,
          name: name.trim(),
          mode,
          enabled,
          command,
          cwd: cwd.trim(),
          config: parsedConfig,
          authSessionId: authState?.authSessionId,
          claimOwnerFromAuth: authState ? claimOwnerFromAuth : undefined,
        });
        if (!mountedRef.current) return;
        if (mode === 'standalone' && res?.token) {
          onSaved({
            connectorId: initial.id,
            name: name.trim(),
            token: res.token,
            gatewayUrl: res.gateway?.url ?? '',
          });
        } else {
          toast(t('saved'), 'info');
          onSaved();
        }
      } else {
        const res = await botCall<{
          connector: ExternalConnector;
          token: string;
          gateway: { url: string };
        }>('connectors.create', {
          id: id.trim() || undefined,
          name: name.trim(),
          mode,
          enabled,
          command,
          cwd: cwd.trim(),
          config: parsedConfig,
          manifestId: manifest?.id,
          manifestDir: manifest?.dir ?? '',
          authSessionId: authState?.authSessionId,
          claimOwnerFromAuth: authState ? claimOwnerFromAuth : undefined,
          bindings: selectedBots.map((botId) => ({ botId, enabled: true })),
        });
        if (!mountedRef.current) return;
        if (mode === 'standalone') {
          onSaved({
            connectorId: res.connector.id,
            name: res.connector.name,
            token: res.token,
            gatewayUrl: res.gateway?.url ?? '',
          });
        } else {
          toast(t('connectedAppToast', { app: res.connector.name }), 'info');
          onSaved();
        }
      }
    } catch (e) {
      errorToast(e);
      if (mountedRef.current) setBusy(false);
    }
  };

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
            busy: busy || authActive || secondaryAuthActive,
            dirty: isCustomDirty,
          })
        ) {
          onClose();
        }
      }}
    >
      <div className="modal conn-modal" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="bot-ref-head">
          <strong>{isEdit ? t('editConnectorTitle') : t('newCustomConnector')}</strong>
          <button type="button" className="icon-btn" title={t('close')} disabled={busy} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>

        <div className="form">
          <div className="field">
            <label>{t('name')}</label>
            <input value={name} onChange={(e) => setName(e.target.value)} placeholder={t('connectorNamePlaceholder')} />
          </div>
          {!isEdit && (
            <div className="field">
              <label>{t('connectorIdLabel')}</label>
              <input className="mono" value={id} onChange={(e) => setId(e.target.value)} placeholder={t('connectorIdAuto')} />
            </div>
          )}
          <div className="field">
            <label>{t('transportMode')}</label>
            <div className="row wrap">
              <label className="row check small">
                <input type="radio" checked={mode === 'standalone'} onChange={() => setMode('standalone')} />
                {t('modeStandalone')}
              </label>
              <label className="row check small">
                <input type="radio" checked={mode === 'managed'} onChange={() => setMode('managed')} />
                {t('modeManaged')}
              </label>
            </div>
          </div>
          {mode === 'managed' && (
            <>
              <div className="field">
                <label>{t('managedCommand')}</label>
                <input className="mono" value={commandStr} onChange={(e) => setCommandStr(e.target.value)} placeholder="python3 main.py" />
              </div>
              <div className="field">
                <label>{t('managedCwd')}</label>
                <input className="mono" value={cwd} onChange={(e) => setCwd(e.target.value)} />
              </div>
            </>
          )}
          {isInteractiveAuth && mode === 'managed' && (
            <>
              <ConnectorAuthPanel
                connectorId={isEdit ? initial?.id : undefined}
                manifestId={!isEdit ? manifest?.id : undefined}
                manifestDir={!isEdit ? manifest?.dir : undefined}
                config={cfgObj}
                isReauth={isEdit}
                onConfirmed={(st) => setAuthState(st)}
                onCleared={() => setAuthState(null)}
                onActiveChange={setAuthActive}
              />
              {authState?.ownerHint?.id && (
                <label className="row check small conn-auth-owner-check">
                  <input
                    type="checkbox"
                    checked={claimOwnerFromAuth}
                    onChange={(e) => setClaimOwnerFromAuth(e.target.checked)}
                  />
                  <span>{t('authClaimOwnerCheck')}</span>
                </label>
              )}
            </>
          )}
          {isEdit && initial?.id && mode === 'managed' && manifest?.setup?.secondaryAuth && (
            <SecondaryAuthSection
              connectorId={initial.id}
              config={rawJson ? (parseConfigObject(configStr) ?? cfgObj) : cfgObj}
              live={live ?? null}
              secondaryAuth={manifest.setup.secondaryAuth}
              onChanged={() => onSecondaryChanged?.()}
              onActiveChange={setSecondaryAuthActive}
            />
          )}
          <div className="field">
            <div className="row">
              <label className="grow">{t('connectorConfigJson')}</label>
              {schemaProps.length > 0 && (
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
              )}
            </div>
            {!rawJson && schemaProps.length > 0 ? (
              <div className="conn-schema-fields">
                {schemaProps.map(([k, prop]) => (
                  <SchemaField
                    key={`${initial?.id ?? manifest?.id ?? 'custom'}:${k}`}
                    fieldKey={k}
                    prop={prop}
                    value={cfgObj[k]}
                    required={schemaReqSet.has(k)}
                    onChange={(nextVal) => setCfgObj((prev) => ({ ...prev, [k]: nextVal }))}
                    onClear={() =>
                      setCfgObj((prev) => {
                        const next = { ...prev };
                        delete next[k];
                        return next;
                      })
                    }
                  />
                ))}
              </div>
            ) : (
              <textarea className="mono" rows={4} value={configStr} onChange={(e) => setConfigStr(e.target.value)} />
            )}
          </div>
          {!isEdit && bots.length > 0 && (
            <div className="field">
              <label>{t('bindBotsLabel')}</label>
              <div className="row wrap">
                {bots.map((b) => (
                  <label key={b.id} className="pill conn-check-pill">
                    <input type="checkbox" checked={selectedBots.includes(b.id)} onChange={() => toggleBot(b.id)} />
                    {b.name}
                  </label>
                ))}
              </div>
            </div>
          )}
          <label className="row check small">
            <input type="checkbox" checked={enabled} onChange={(e) => setEnabled(e.target.checked)} />
            {t('instanceEnabled')}
          </label>
        </div>

        <div className="row">
          <span className="bot-bar-fill" />
          <button type="button" className="btn" disabled={busy} onClick={onClose}>
            {t('cancel')}
          </button>
          <button type="button" className="btn primary" disabled={busy || !name.trim()} onClick={submit}>
            {isEdit ? t('save') : t('createConnector')}
          </button>
        </div>
      </div>
    </div>
  );
}

/** Helper computing actionable user-facing status for one external connector account */
function entryHealth(entry: ExternalConnectorEntry): {
  tone: 'ok' | 'warn' | 'err' | 'idle';
  label: string;
  reason?: string;
} {
  const c = entry.connector;
  const live = entry.live;
  const enabledBindings = entry.bindings.filter((b) => b.enabled);
  if (!c.enabled) {
    return { tone: 'err', label: t('tileDisabled'), reason: t('statusReasonDisabled') };
  }
  if (live?.health?.state === 'error') {
    return { tone: 'err', label: t('statusError'), reason: live.health.detail || t('statusReasonCreds') };
  }
  if (c.mode === 'managed' && !entry.managedRunning && !live?.online) {
    return { tone: 'err', label: t('statusStopped'), reason: t('statusReasonProcessDown') };
  }
  if (enabledBindings.length === 0) {
    return { tone: 'warn', label: t('statusUnbound'), reason: t('statusReasonUnbound') };
  }
  if (live?.online) {
    return { tone: 'ok', label: t('statusOnline') };
  }
  return { tone: 'idle', label: t('statusWaiting') };
}

/** Multi-Account Tabbed Detail Sheet for a connected External App group */
function ExternalDetailModal({
  entries,
  initialId,
  iconKey,
  iconData,
  group,
  manifests,
  bots,
  src,
  devMode,
  onReload,
  onEdit,
  onRotateToken,
  onDelete,
  onAddAccount,
  onClose,
}: {
  entries: ExternalConnectorEntry[];
  initialId: string;
  iconKey: string;
  iconData?: string;
  group?: ManifestAppGroup;
  manifests: DiscoveredManifest[];
  bots: BotEntry[];
  src: string;
  devMode: boolean;
  onReload: () => void;
  onEdit: (entry: ExternalConnectorEntry) => void;
  onRotateToken: (c: ExternalConnector) => void;
  onDelete: (c: ExternalConnector) => void;
  onAddAccount?: (groupId: string) => void;
  onClose: () => void;
}) {
  const [langPref, lang] = useLang();
  const locale = effectiveConnectorLocale(
    langPref,
    lang,
    typeof navigator !== 'undefined' ? navigator.language : undefined,
  );
  const botCall = useBotCall();
  const [activeId, setActiveId] = useState(initialId);
  const [tab, setTab] = useState<'overview' | 'capabilities' | 'bindings' | 'deliveries'>('overview');
  const [bindingsState, setBindingsState] = useState({ dirty: false, busy: false });
  const [secondaryAuthActive, setSecondaryAuthActive] = useState(false);
  const modalBusy = bindingsState.busy || secondaryAuthActive;
  const backdropDownRef = useRef(false);
  const backdropUpRef = useRef(false);

  useBack(true, () => {
    if (modalBusy) return false;
    onClose();
  });

  const entry = useMemo(
    () => entries.find((e) => e.connector.id === activeId) ?? entries[0],
    [entries, activeId],
  );
  const activeManifest = useMemo(
    () => (entry ? matchManifestForEntry(entry, manifests) : undefined),
    [entry, manifests],
  );
  const botChoices = useMemo(() => bots.map((b) => ({ id: b.config.id, name: b.config.name })), [bots]);

  if (!entry) return null;
  const c = entry.connector;
  const live = entry.live;
  const health = entryHealth(entry);
  const botNameOf = (bid: string) => bots.find((b) => b.config.id === bid)?.config.name ?? bid;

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
            busy: modalBusy,
            dirty: bindingsState.dirty,
          })
        ) {
          onClose();
        }
      }}
    >
      <div className="modal conn-modal conn-detail-modal" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="conn-detail-head">
          <ConnectorAppIcon iconKey={iconKey} iconData={iconData} size="sm" />
          <div className="conn-detail-title">
            <strong>{group ? appGroupName(group, locale) : c.name}</strong>
            <div className="conn-detail-sub small">
              <span className={`conn-dot ${health.tone}`} />
              <span>{health.label}</span>
              {entry.lastEventAt ? (
                <>
                  <span className="conn-sep">·</span>
                  <span>{t('lastMessageAgo', { ago: timeAgo(entry.lastEventAt) })}</span>
                </>
              ) : null}
            </div>
          </div>
          <button type="button" className="btn small" onClick={() => onEdit(entry)}>
            <Icon name="edit" size={12} /> {t('edit')}
          </button>
          <button type="button" className="icon-btn" title={t('close')} disabled={modalBusy} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>

        {/* Multi-account switcher bar */}
        {(entries.length > 1 || (group && onAddAccount)) && (
          <div className="conn-acct-bar">
            {entries.map((e) => {
              const h = entryHealth(e);
              const active = e.connector.id === c.id;
              return (
                <button
                  key={e.connector.id}
                  type="button"
                  className={`conn-acct-pill ${active ? 'active' : ''}`}
                  onClick={() => setActiveId(e.connector.id)}
                >
                  <span className={`conn-dot ${h.tone}`} />
                  <span className="truncate">{e.connector.name}</span>
                </button>
              );
            })}
            {group && onAddAccount && (
              <button
                type="button"
                className="conn-acct-pill add"
                onClick={() => onAddAccount(group.groupId)}
              >
                <Icon name="plus" size={11} /> {t('addAnotherAccount')}
              </button>
            )}
          </div>
        )}

        {/* Actionable warning/error callout when unbound or broken */}
        {health.reason && (health.tone === 'warn' || health.tone === 'err') && (
          <div className={`conn-alert-banner tone-${health.tone} small`}>
            <Icon name="alert" size={14} />
            <span className="grow">{health.reason}</span>
            {health.tone === 'warn' && (
              <button type="button" className="btn small" onClick={() => setTab('bindings')}>
                {t('bindBotNow')}
              </button>
            )}
          </div>
        )}

        <div className="conn-sheet-tabs" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'overview'}
            className={`conn-sheet-tab ${tab === 'overview' ? 'active' : ''}`}
            onClick={() => setTab('overview')}
          >
            {t('tabOverview')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'capabilities'}
            className={`conn-sheet-tab ${tab === 'capabilities' ? 'active' : ''}`}
            onClick={() => setTab('capabilities')}
          >
            {t('tabCapabilities')}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'bindings'}
            className={`conn-sheet-tab ${tab === 'bindings' ? 'active' : ''}`}
            onClick={() => setTab('bindings')}
          >
            {t('bindingsBtn', { n: entry.bindings.length })}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === 'deliveries'}
            className={`conn-sheet-tab ${tab === 'deliveries' ? 'active' : ''}`}
            onClick={() => setTab('deliveries')}
          >
            {t('tabDeliveries')}
            {entry.pendingOutbox > 0 ? ` (${entry.pendingOutbox})` : ''}
          </button>
        </div>

        <div className="conn-sheet-body">
          {tab === 'overview' && (
            <div className="conn-tab-panel">
              <div className="conn-detail-box">
                <dl className="bot-kv">
                  <dt>{t('accountAliasLabel')}</dt>
                  <dd>{c.name}</dd>
                  <dt>{t('boundBots')}</dt>
                  <dd className="row wrap">
                    {entry.bindings.length === 0 ? (
                      <span className="muted small">{t('noBoundBotsShort')}</span>
                    ) : (
                      entry.bindings.map((b) => {
                        const matched = bots.find((x) => x.config.id === b.botId);
                        return (
                          <span key={b.id} className={`pill bot-pill-with-avatar ${b.enabled ? '' : 'off'}`}>
                            <BotAvatar avatar={matched?.config.avatar} botId={b.botId} name={botNameOf(b.botId)} size={14} /> {botNameOf(b.botId)}
                          </span>
                        );
                      })
                    )}
                  </dd>
                  {entry.lastEventAt ? (
                    <>
                      <dt>{t('lastMessageLabel')}</dt>
                      <dd>{timeAgo(entry.lastEventAt)}</dd>
                    </>
                  ) : null}
                  {live && live.capabilities.length > 0 && (
                    <>
                      <dt>{t('capabilitiesLabel')}</dt>
                      <dd className="muted small">{Array.from(new Set(live.capabilities.map(capLabel))).join(' · ')}</dd>
                    </>
                  )}
                  {(devMode || c.mode === 'standalone') && (
                    <>
                      <dt>{t('connectorIdReadOnly')}</dt>
                      <dd className="mono small">{c.id}</dd>
                      <dt>{t('tokenLabel')}</dt>
                      <dd className="mono small">{c.tokenPrefix}</dd>
                    </>
                  )}
                </dl>
              </div>

              {c.mode === 'managed' && activeManifest?.setup?.secondaryAuth && (
                <SecondaryAuthSection
                  connectorId={c.id}
                  config={c.config ?? {}}
                  live={live}
                  secondaryAuth={activeManifest.setup.secondaryAuth}
                  onChanged={onReload}
                  onActiveChange={setSecondaryAuthActive}
                />
              )}

              <div className="conn-detail-actions row wrap">
                <button
                  type="button"
                  className="btn small"
                  onClick={() =>
                    botCall('connectors.setEnabled', { id: c.id, enabled: !c.enabled }).then(onReload).catch(errorToast)
                  }
                >
                  <Icon name={c.enabled ? 'pause' : 'play'} size={12} /> {c.enabled ? t('disable') : t('enable')}
                </button>
                {c.mode === 'managed' &&
                  (entry.managedRunning ? (
                    <button
                      type="button"
                      className="btn small"
                      onClick={() => botCall('connectors.stopManaged', { id: c.id }).then(onReload).catch(errorToast)}
                    >
                      <Icon name="stop" size={12} /> {t('stopProcess')}
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="btn small"
                      onClick={() => botCall('connectors.startManaged', { id: c.id }).then(onReload).catch(errorToast)}
                    >
                      <Icon name="play" size={12} /> {t('startProcess')}
                    </button>
                  ))}
                {live?.online && (
                  <button
                    type="button"
                    className="btn small"
                    onClick={() => botCall('connectors.kick', { id: c.id }).then(onReload).catch(errorToast)}
                  >
                    {t('disconnectConn')}
                  </button>
                )}
                {(devMode || c.mode === 'standalone') && (
                  <button type="button" className="btn small" onClick={() => onRotateToken(c)}>
                    <Icon name="key" size={12} /> {t('rotateToken')}
                  </button>
                )}
                <span className="bot-bar-fill" />
                <button type="button" className="btn small conn-btn-danger" onClick={() => onDelete(c)}>
                  <Icon name="trash" size={12} /> {t('delete')}
                </button>
              </div>
            </div>
          )}

          {tab === 'capabilities' && <CapabilitiesPanel key={c.id} entry={entry} bots={bots} src={src} devMode={devMode} />}
          {tab === 'bindings' && (
            <BindingsTabPanel
              key={c.id}
              entry={entry}
              bots={botChoices}
              onSaved={onReload}
              onStateChange={setBindingsState}
            />
          )}
          {tab === 'deliveries' && <DeliveriesPanel key={c.id} connectorId={c.id} />}
        </div>
      </div>
    </div>
  );
}

interface ConnectedAppTile {
  groupId: string;
  category: string;
  icon: string;
  iconData?: string;
  name: string;
  subtitle: string;
  tone: 'ok' | 'warn' | 'err' | 'idle';
  statusText: string;
  entries: ExternalConnectorEntry[];
  group?: ManifestAppGroup;
  searchText: string;
}

export function ConnectorsView() {
  const [langPref, lang] = useLang();
  const locale = effectiveConnectorLocale(
    langPref,
    lang,
    typeof navigator !== 'undefined' ? navigator.language : undefined,
  );
  const src = useBotSource();
  const botCall = useBotCall();
  const bots = useBotList(src) ?? [];
  const byHost = useBots((s) => s.byHost);
  const hosts = useStore((s) => s.hosts);
  const botChoices = useMemo(() => bots.map((b) => ({ id: b.config.id, name: b.config.name })), [bots]);

  const hostNameOf = (hid: string) => hosts.find((h) => h.config.id === hid)?.config.name ?? hid;
  const hostIconOf = (hid: string): 'laptop' | 'cloud' | 'server' => {
    const kind = hosts.find((h) => h.config.id === hid)?.config.kind ?? (hid === 'local' ? 'local' : 'ssh');
    return kind === 'local' ? 'laptop' : kind === 'relay' || kind === 'proxy' ? 'cloud' : 'server';
  };
  const orderedBotHosts = useMemo(
    () =>
      Object.keys(byHost).sort((a, b) => {
        if (a === 'local') return -1;
        if (b === 'local') return 1;
        return hostNameOf(a).localeCompare(hostNameOf(b)) || a.localeCompare(b);
      }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [byHost, hosts],
  );

  const [data, setData] = useState<ConnectorsOverview | null>(null);
  const [devMode, setDevMode] = useState<boolean>(() => lsGet(DEV_MODE_KEY, false));
  const [activeCat, setActiveCat] = useState<string>('all');
  const [query, setQuery] = useState('');
  const [showGateway, setShowGateway] = useState(false);
  const [showInstall, setShowInstall] = useState(false);
  const [connectModal, setConnectModal] = useState<{ groupId?: string } | null>(null);
  const [detailGroupId, setDetailGroupId] = useState<string | null>(null);
  const [customModal, setCustomModal] = useState<{
    edit?: ExternalConnector;
    manifest?: DiscoveredManifest;
    live?: LiveConnectorStatus | null;
  } | null>(null);
  const [revealToken, setRevealToken] = useState<ConnectRevealInfo | null>(null);

  const loadReqIdRef = useRef(0);
  const load = () => {
    const reqId = ++loadReqIdRef.current;
    return botCall<ConnectorsOverview>('connectors.list')
      .then((res) => {
        if (reqId !== loadReqIdRef.current) return;
        setData(res);
      })
      .catch((e) => {
        if (reqId !== loadReqIdRef.current) return;
        errorToast(e);
      });
  };

  useEffect(() => {
    void load();
    return () => {
      loadReqIdRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [src]);

  useEffect(() => {
    const onChanged = (e: Event) => {
      const hid = (e as CustomEvent<{ hostId?: string }>).detail?.hostId;
      if (!hid || normSrc(hid) === normSrc(src)) void load();
    };
    window.addEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    return () => window.removeEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [src]);

  // Gently poll while any enabled connector is still connecting so tiles flip to Online automatically.
  const hasConnectingExternal = useMemo(
    () => (data?.external ?? []).some((e) => e.connector.enabled && !e.live?.online),
    [data],
  );
  useEffect(() => {
    if (!hasConnectingExternal) return;
    const id = window.setInterval(() => {
      void load();
    }, 1500);
    return () => window.clearInterval(id);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [src, hasConnectingExternal]);

  const toggleDevMode = () => {
    const next = !devMode;
    setDevMode(next);
    lsSet(DEV_MODE_KEY, next);
  };

  const manifests = useMemo(() => data?.manifests ?? [], [data]);
  const manifestGroups = useMemo(
    () => groupManifests(manifests, devMode),
    [manifests, devMode],
  );
  const groupById = useMemo(() => {
    const map = new Map<string, ManifestAppGroup>();
    for (const g of manifestGroups) map.set(g.groupId, g);
    return map;
  }, [manifestGroups]);

  // 1. Connected External App cards (grouped by app so multiple Feishu accounts live under 1 card!)
  const connectedTiles = useMemo<ConnectedAppTile[]>(() => {
    if (!data) return [];
    const buckets = new Map<string, { entries: ExternalConnectorEntry[]; icon: string; iconData?: string; category: string }>();
    for (const entry of data.external) {
      const meta = resolveExternalMeta(entry, manifests);
      const cur = buckets.get(meta.groupId);
      if (cur) {
        cur.entries.push(entry);
      } else {
        buckets.set(meta.groupId, {
          entries: [entry],
          icon: meta.icon,
          iconData: meta.iconData,
          category: meta.category,
        });
      }
    }

    const out: ConnectedAppTile[] = [];
    for (const [groupId, bucket] of buckets.entries()) {
      const grp = groupById.get(groupId);
      const entries = bucket.entries;
      const healths = entries.map(entryHealth);
      // Priority: err > warn > ok > idle
      const topTone: 'ok' | 'warn' | 'err' | 'idle' = healths.some((h) => h.tone === 'err')
        ? 'err'
        : healths.some((h) => h.tone === 'warn')
          ? 'warn'
          : healths.some((h) => h.tone === 'ok')
            ? 'ok'
            : 'idle';
      const topHealth = healths.find((h) => h.tone === topTone) ?? healths[0];

      const uniqueBotIds = new Set<string>();
      let latestEvent = 0;
      for (const e of entries) {
        for (const b of e.bindings) if (b.enabled) uniqueBotIds.add(b.botId);
        if (e.lastEventAt && e.lastEventAt > latestEvent) latestEvent = e.lastEventAt;
      }

      const subParts: string[] = [];
      if (entries.length > 1) subParts.push(t('accountsCountShort', { n: entries.length }));
      if (uniqueBotIds.size > 0) {
        subParts.push(t('tileBotsCount', { n: uniqueBotIds.size }));
      } else if (topTone === 'warn') {
        subParts.push(t('statusUnboundSub'));
      }
      if (latestEvent > 0) subParts.push(t('lastMessageAgo', { ago: timeAgo(latestEvent) }));

      const name = entries.length === 1 ? entries[0].connector.name : grp ? appGroupName(grp, locale) : entries[0].connector.name;
      const botNames = [...uniqueBotIds].map((id) => bots.find((b) => b.config.id === id)?.config.name ?? id).join(' ');

      const unboundCount = entries.filter(
        (e) => e.connector.enabled && e.bindings.filter((b) => b.enabled).length === 0,
      ).length;
      const statusText =
        topTone === 'warn' && entries.length > 1 && uniqueBotIds.size > 0 && unboundCount > 0
          ? t('statusPartialUnbound', { n: unboundCount })
          : topHealth.label;

      out.push({
        groupId,
        category: bucket.category,
        icon: bucket.icon,
        iconData: bucket.iconData,
        name,
        subtitle: subParts.join(' · ') || (grp ? appGroupValue(grp, locale) : ''),
        tone: topTone,
        statusText,
        entries,
        group: grp,
        searchText: `${name} ${groupId} ${bucket.category} ${botNames} ${entries.map((e) => e.connector.name).join(' ')}`.toLowerCase(),
      });
    }
    out.sort((a, b) => a.name.localeCompare(b.name));
    return out;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [data, manifests, groupById, bots, lang, locale]);

  const connectedGroupIds = useMemo(() => new Set(connectedTiles.map((x) => x.groupId)), [connectedTiles]);

  // 2. Available (unconnected) External Apps
  const availableGroups = useMemo(() => {
    const q = query.trim().toLowerCase();
    return manifestGroups.filter((g) => {
      if (connectedGroupIds.has(g.groupId)) return false;
      if (activeCat !== 'all' && g.category !== activeCat) return false;
      if (q) {
        const hay = `${appGroupName(g, locale)} ${g.groupId} ${g.category} ${appGroupValue(g, locale)} ${g.variants.map((v) => v.id).join(' ')}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [manifestGroups, connectedGroupIds, activeCat, query, lang, locale]);

  const filteredConnected = useMemo(() => {
    const q = query.trim().toLowerCase();
    return connectedTiles.filter((tile) => {
      if (activeCat !== 'all' && tile.category !== activeCat) return false;
      if (q && !tile.searchText.includes(q)) return false;
      return true;
    });
  }, [connectedTiles, activeCat, query]);

  const totalCatalogCount = connectedTiles.length + manifestGroups.filter((g) => !connectedGroupIds.has(g.groupId)).length;
  const categories = useMemo(() => {
    const counts = new Map<string, number>();
    for (const c of connectedTiles) counts.set(c.category, (counts.get(c.category) ?? 0) + 1);
    for (const g of manifestGroups) {
      if (!connectedGroupIds.has(g.groupId)) counts.set(g.category, (counts.get(g.category) ?? 0) + 1);
    }
    return [...counts.entries()]
      .sort(([a], [b]) => {
        const [wa, ka] = categorySortKey(a);
        const [wb, kb] = categorySortKey(b);
        return wa !== wb ? wa - wb : ka.localeCompare(kb);
      })
      .map(([id, count]) => ({ id, count }));
  }, [connectedTiles, manifestGroups, connectedGroupIds]);

  // Avoid over-structuring when there are only a handful of connectors
  const showCategoryTabs = totalCatalogCount > 12 || (categories.length > 1 && activeCat !== 'all');
  const showSearch = totalCatalogCount > 6 || query.trim().length > 0;

  const editGatewayPort = async () => {
    const cur = String(data?.gateway.preferredPort ?? 19800);
    const next = await askText({ title: t('editGatewayPortTitle'), value: cur, placeholder: '19800' });
    if (!next) return;
    const port = Number(next.trim());
    if (!Number.isInteger(port) || port < 1024 || port > 65535) {
      toast(t('invalidPort'), 'error');
      return;
    }
    try {
      await botCall('connectors.setGateway', { port });
      toast(t('gatewayUpdated'), 'info');
      await load();
    } catch (e) {
      errorToast(e);
    }
  };

  const rotateToken = async (c: ExternalConnector) => {
    if (!(await askConfirm({ title: t('rotateTokenTitle', { name: c.name }), message: t('rotateTokenMessage'), danger: true }))) {
      return;
    }
    try {
      const r = await botCall<{ connector: ExternalConnector; token: string }>('connectors.rotateToken', { id: c.id });
      setRevealToken({
        connectorId: c.id,
        name: c.name,
        token: r.token,
        gatewayUrl: data?.gateway.url ?? '',
      });
      await load();
    } catch (e) {
      errorToast(e);
    }
  };

  const deleteExternal = async (c: ExternalConnector) => {
    if (!(await askConfirm({ title: t('deleteConnectorTitle', { name: c.name }), message: t('deleteConnectorMessage'), danger: true }))) {
      return;
    }
    try {
      await botCall('connectors.delete', { id: c.id });
      const curTile = detailGroupId ? connectedTiles.find((x) => x.groupId === detailGroupId) : null;
      if (curTile && curTile.entries.every((e) => e.connector.id === c.id)) {
        setDetailGroupId(null);
      }
      await load();
      void refreshBots(src);
    } catch (e) {
      errorToast(e);
    }
  };

  useEffect(() => {
    if (data && detailGroupId && !connectedTiles.some((x) => x.groupId === detailGroupId)) {
      setDetailGroupId(null);
    }
  }, [data, detailGroupId, connectedTiles]);

  const detailTile = useMemo(
    () => (detailGroupId ? connectedTiles.find((x) => x.groupId === detailGroupId) ?? null : null),
    [connectedTiles, detailGroupId],
  );

  const showHostSwitcher =
    orderedBotHosts.length > 1 || (orderedBotHosts.length > 0 && !orderedBotHosts.includes(src));

  return (
    <div className="page bot-page conn-hub-page">
      <div className="page-head conn-hub-head">
        <div>
          <h2>
            {t('plugins')}
            {!showHostSwitcher && src !== 'local' && <span className="pill">{hostNameOf(src)}</span>}
          </h2>
          <p className="muted small conn-hub-sub">{t('connectorsHubSubtitle')}</p>
        </div>
        <div className="conn-head-actions">
          {showHostSwitcher && (
            <button
              type="button"
              className="btn small"
              title={t('switchConnectorHost')}
              onClick={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                openMenu(
                  { clientX: r.left, clientY: r.bottom + 4 },
                  orderedBotHosts.map((hid) => ({
                    label: hostNameOf(hid),
                    icon: hostIconOf(hid),
                    active: hid === src,
                    hint: hid === 'local' ? t('defaultTag') : undefined,
                    run: () => {
                      if (hid !== src) navigate({ kind: 'connectors', src: hid });
                    },
                  })),
                );
              }}
            >
              <Icon name={hostIconOf(src)} size={13} /> {hostNameOf(src)} <Icon name="chevron" size={11} />
            </button>
          )}
          <button type="button" className="btn small primary" onClick={() => setConnectModal({})}>
            <Icon name="plus" size={13} /> {t('connectAppBtn')}
          </button>
          <button type="button" className="icon-btn" title={t('refresh')} onClick={load}>
            <Icon name="refresh" size={14} />
          </button>
          <button
            type="button"
            className="icon-btn"
            title={t('more')}
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              const gwLabel = data?.gateway.running
                ? t('menuYcpGatewayRunning', { port: data.gateway.port })
                : t('menuYcpGatewayStopped');
              openMenu({ clientX: r.left, clientY: r.bottom + 4 }, [
                {
                  label: t('installExtensionMenu'),
                  icon: 'download',
                  run: () => setShowInstall(true),
                },
                {
                  label: t('newCustomConnector'),
                  icon: 'code',
                  run: () => setCustomModal({}),
                },
                '-',
                {
                  label: gwLabel,
                  icon: 'server',
                  run: () => setShowGateway(true),
                },
                {
                  label: devMode ? t('devModeDisable') : t('devModeEnable'),
                  icon: 'settings',
                  active: devMode,
                  run: toggleDevMode,
                },
              ]);
            }}
          >
            <Icon name="more" size={16} />
          </button>
        </div>
      </div>

      {devMode && (
        <div className="conn-dev-strip small">
          <span className="pill">{t('devModeBadge')}</span>
          {data && (
            <button type="button" className="link-btn small mono" onClick={() => setShowGateway(true)}>
              {data.gateway.running ? `YCP :${data.gateway.port}` : t('gatewayStopped')}
            </button>
          )}
          <span className="bot-bar-fill" />
          <button type="button" className="link-btn small" onClick={toggleDevMode}>
            {t('exitDevMode')}
          </button>
        </div>
      )}

      {(showCategoryTabs || showSearch) && (
        <div className="conn-toolbar">
          {showCategoryTabs && (
            <div className="conn-cat-tabs" role="tablist">
              <button
                type="button"
                role="tab"
                aria-selected={activeCat === 'all'}
                className={`conn-cat-tab ${activeCat === 'all' ? 'active' : ''}`}
                onClick={() => setActiveCat('all')}
              >
                {t('catAll')}
                <span className="conn-cat-n">{totalCatalogCount}</span>
              </button>
              {categories.map((cat) => (
                <button
                  type="button"
                  key={cat.id}
                  role="tab"
                  aria-selected={activeCat === cat.id}
                  className={`conn-cat-tab ${activeCat === cat.id ? 'active' : ''}`}
                  onClick={() => setActiveCat(cat.id)}
                >
                  {categoryLabel(cat.id)}
                  <span className="conn-cat-n">{cat.count}</span>
                </button>
              ))}
            </div>
          )}
          {showSearch && (
            <label className="conn-search">
              <Icon name="search" size={13} />
              <input
                type="search"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                placeholder={t('searchConnectors')}
              />
            </label>
          )}
        </div>
      )}

      {!data ? (
        <p className="muted small">{t('loading')}</p>
      ) : filteredConnected.length === 0 && availableGroups.length === 0 ? (
        <div className="conn-empty muted small">{t('noConnectorsMatch')}</div>
      ) : (
        <div className="conn-sections">
          {/* Section 1: Connected Apps */}
          {filteredConnected.length > 0 && (
            <section className="conn-section">
              <h3 className="conn-sec-title">
                <span>{t('sectionConnectedApps')}</span>
                <span className="conn-sec-count">{filteredConnected.length}</span>
              </h3>
              <div className="conn-a2-grid">
                {filteredConnected.map((tile) => (
                  <button
                    type="button"
                    key={tile.groupId}
                    className={`conn-a2-tile is-connected tone-card-${tile.tone}`}
                    onClick={() => setDetailGroupId(tile.groupId)}
                  >
                    <div className="conn-a2-top">
                      <ConnectorAppIcon iconKey={tile.icon} iconData={tile.iconData} />
                      <span className={`conn-a2-status tone-${tile.tone}`}>
                        <span className={`conn-dot ${tile.tone}`} />
                        <span className="conn-a2-status-text">{tile.statusText}</span>
                      </span>
                    </div>
                    <div className="conn-a2-body">
                      <div className="conn-a2-name">{tile.name}</div>
                      <div className="conn-a2-sub">{tile.subtitle}</div>
                    </div>
                  </button>
                ))}
              </div>
            </section>
          )}

          {/* Section 2: Available Apps */}
          {availableGroups.length > 0 && (
            <section className="conn-section">
              <h3 className="conn-sec-title">
                <span>{t('sectionAvailableApps')}</span>
                <span className="conn-sec-count">{availableGroups.length}</span>
              </h3>
              <div className="conn-a2-grid">
                {availableGroups.map((g) => (
                  <button
                    type="button"
                    key={g.groupId}
                    className="conn-a2-tile"
                    onClick={() => setConnectModal({ groupId: g.groupId })}
                  >
                    <div className="conn-a2-top">
                      <ConnectorAppIcon iconKey={g.icon} iconData={g.iconData} />
                      <span className="conn-a2-plus" aria-hidden="true">
                        <Icon name="plus" size={15} />
                      </span>
                    </div>
                    <div className="conn-a2-body">
                      <div className="conn-a2-name">{appGroupName(g, locale)}</div>
                      <div className="conn-a2-sub">{appGroupValue(g, locale)}</div>
                    </div>
                  </button>
                ))}
              </div>
            </section>
          )}
        </div>
      )}

      {connectModal && data && (
        <ConnectAppModal
          bots={botChoices}
          overview={data}
          initialGroupId={connectModal.groupId}
          showDev={devMode}
          onConnected={(reveal) => {
            setConnectModal(null);
            if (reveal) setRevealToken(reveal);
            void load();
            void refreshBots(src);
          }}
          onClose={() => setConnectModal(null)}
        />
      )}

      {detailTile && (
        <ExternalDetailModal
          entries={detailTile.entries}
          initialId={detailTile.entries[0].connector.id}
          iconKey={detailTile.icon}
          iconData={detailTile.iconData}
          group={detailTile.group}
          manifests={manifests}
          bots={bots}
          src={src}
          devMode={devMode}
          onReload={() => {
            void load();
            void refreshBots(src);
          }}
          onEdit={(entry) => {
            const manifest = matchManifestForEntry(entry, manifests);
            setCustomModal({ edit: entry.connector, manifest, live: entry.live });
          }}
          onRotateToken={rotateToken}
          onDelete={deleteExternal}
          onAddAccount={(gid) => {
            setDetailGroupId(null);
            setConnectModal({ groupId: gid });
          }}
          onClose={() => setDetailGroupId(null)}
        />
      )}

      {showGateway && data && (
        <GatewayModal gateway={data.gateway} onEditPort={editGatewayPort} onClose={() => setShowGateway(false)} />
      )}

      {showInstall && (
        <InstallExtensionModal
          onInstalled={() => {
            setShowInstall(false);
            void load();
          }}
          onClose={() => setShowInstall(false)}
        />
      )}

      {customModal && (
        <CustomConnectorModal
          initial={customModal.edit}
          manifest={customModal.manifest}
          live={
            customModal.edit
              ? data?.external.find((e) => e.connector.id === customModal.edit!.id)?.live ?? customModal.live ?? null
              : null
          }
          bots={botChoices}
          onSecondaryChanged={() => {
            void load();
            void refreshBots(src);
          }}
          onClose={() => setCustomModal(null)}
          onSaved={(reveal) => {
            setCustomModal(null);
            if (reveal) setRevealToken(reveal);
            void load();
            void refreshBots(src);
          }}
        />
      )}

      {revealToken && <TokenRevealModal info={revealToken} onClose={() => setRevealToken(null)} />}
    </div>
  );
}
