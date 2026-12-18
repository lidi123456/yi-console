import { useEffect, useMemo, useRef, useState } from 'react';
import { resolveHostAgentCatalog, type AgentCatalogItem } from '../../agentCatalog';
import { getT, trErr, useLang } from '../../i18n';
import { isUnknownMethod } from '../../rpcError';
import {
  errorToast,
  getHostAgentsVersion,
  openSettings,
  setHostAgentsIfCurrent,
  setHostToolsIfCurrent,
  setToolJob,
  toast,
  useStore,
  type HostEntry,
} from '../../store';
import { rpc } from '../../transport';
import {
  agentCaps,
  resolveAgentDisplay,
  resolveBuiltinAgentIds,
  type AcpAgentConfig,
  type AcpAgentInfo,
  type AcpTestResult,
  type AgentId,
  type AgentInfo,
  type ToolInfo,
  type ToolJob,
  type ToolKind,
  type ToolLatest,
} from '../../types';
import { openAccountManager } from '../AccountManagerModal';
import { AcpAgentModal, AcpTestResultPanel, formatArgsInput } from '../AcpAgentModal';
import { AgentRailList } from '../AgentRailList';
import { older, semver } from '../HostTools';
import { Icon, ToolBadge } from '../Icon';
import { askConfirm } from '../Overlay';
import { DirtySaveBar, SettingRow, SettingSection, StatusPill, Switch } from './primitives';
import { useHostSettings } from './useHostSettings';

const tx = getT('hostTools');
const tv = getT('settingsView');
const ts = getT('settingsSpace');
const ta = getT('acpSettings');
const tap = getT('agentPicker');

function HostOffline({ host }: { host?: HostEntry }) {
  return (
    <div className="ss-page">
      <div className="ss-offline">
        <Icon name="server" size={28} />
        <h2>{ts('hostOfflineTitle', { host: host?.config.name ?? '' })}</h2>
        <p>{ts('hostOfflineDesc')}</p>
        <button
          type="button"
          className="btn primary small"
          onClick={() => openSettings({ section: 'connect', hostId: host?.config.id })}
        >
          {ts('goConnect')}
        </button>
      </div>
    </div>
  );
}

export function HostToolsSection({ host }: { host?: HostEntry }) {
  useLang();
  const hostId = host?.config.id ?? '';
  const connected = host?.status.status === 'connected';
  const hostAgents = host?.status.hello?.agents;
  const tools = host?.status.hello?.tools ?? [];
  const acpInfos: AcpAgentInfo[] = host?.status.hello?.acpAgents ?? [];
  const builtinAiIds = useMemo<AgentId[]>(() => resolveBuiltinAgentIds(hostAgents), [hostAgents]);
  const railTools = useMemo<AgentId[]>(() => [...builtinAiIds, 'shell'], [builtinAiIds]);
  const jobs = useStore((s) => s.toolJobs[hostId]) ?? {};
  const { saved, draft, dirty, saving, setDraft, saveImmediate, commitDraft, discardDraft } = useHostSettings();

  const acpConfigs = draft?.acpAgents ?? saved?.acpAgents ?? [];
  const overrideOf = (d: typeof draft, k: AgentId) => d?.agents?.[k] ?? d?.tools[k];
  // Strictly read `saved` (never `draft`) so typing in path/extraArgs never moves an item across groups mid-edit.
  const hasSavedOverride = (k: AgentId) => {
    const ov = overrideOf(saved, k);
    return !!(ov && (ov.command?.trim() || (ov.extraArgs?.length ?? 0) > 0));
  };

  const catalog = useMemo(
    () =>
      resolveHostAgentCatalog(host?.status.hello, {
        includeShellOnly: true,
        offlineFallback: true,
        draftAcpAgents: acpConfigs,
      }),
    [host?.status.hello, acpConfigs],
  );
  const builtinItems = useMemo(
    () => catalog.filter((item) => item.category === 'ai' && !item.custom),
    [catalog],
  );
  const customAcpItems = useMemo(
    () => catalog.filter((item) => item.category === 'ai' && item.custom),
    [catalog],
  );
  const shellItems = useMemo(
    () => catalog.filter((item) => item.category === 'workspace' && item.id === 'shell'),
    [catalog],
  );

  const defaultSelectedId = useMemo<AgentId>(() => {
    const primaryBuiltin = builtinItems.find(
      (item) => item.available || item.accountCount > 0 || hasSavedOverride(item.id),
    );
    if (primaryBuiltin) return primaryBuiltin.id;
    if (customAcpItems[0]) return customAcpItems[0].id;
    if (shellItems[0]) return shellItems[0].id;
    return builtinItems[0]?.id ?? builtinAiIds[0] ?? 'shell';
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [builtinItems, customAcpItems, shellItems, builtinAiIds, saved]);

  const [selected, setSelected] = useState<AgentId>(() => defaultSelectedId);
  const [statusFilter, setStatusFilter] = useState<'all' | 'installed' | 'updates'>('all');
  const prevHostIdRef = useRef(hostId);
  const userSelectedRef = useRef(false);
  const savedAlignedHostRef = useRef<string | null>(null);
  const [acpModal, setAcpModal] = useState<{ mode: 'add' } | { mode: 'edit'; agent: AcpAgentConfig } | null>(null);
  const [acpTesting, setAcpTesting] = useState<string | null>(null);
  const [acpTests, setAcpTests] = useState<Record<string, AcpTestResult>>({});
  const [latest, setLatest] = useState<Record<string, ToolLatest> | null | undefined>(undefined);
  const [checking, setChecking] = useState(false);
  const [refreshingModels, setRefreshingModels] = useState<Set<string>>(() => new Set());
  const latestReqRef = useRef(0);

  const selectAgent = (id: AgentId) => {
    userSelectedRef.current = true;
    setSelected(id);
  };

  const selectedBuiltin: AgentId | null = selected.startsWith('acp:') ? null : selected;
  const selectedAcpId: string | null = selected.startsWith('acp:') ? selected.slice(4) : null;

  const argsKey = `${hostId}:${selectedBuiltin ?? ''}`;
  const [argsText, setArgsText] = useState(() => (selectedBuiltin ? overrideOf(draft, selectedBuiltin)?.extraArgs ?? [] : []).join(' '));
  const argsKeyRef = useRef<string | null>(draft && selectedBuiltin ? argsKey : null);

  useEffect(() => {
    if (prevHostIdRef.current !== hostId) {
      prevHostIdRef.current = hostId;
      userSelectedRef.current = false;
      savedAlignedHostRef.current = null;
      setStatusFilter('all');
      setSelected(defaultSelectedId);
    }
  }, [hostId, defaultSelectedId]);

  useEffect(() => {
    if (saved && savedAlignedHostRef.current !== hostId) {
      savedAlignedHostRef.current = hostId;
      if (!userSelectedRef.current) {
        setSelected(defaultSelectedId);
      }
    }
  }, [hostId, saved, defaultSelectedId]);

  useEffect(() => {
    if (!draft || !selectedBuiltin) {
      argsKeyRef.current = null;
      setArgsText('');
      return;
    }
    if (argsKeyRef.current !== argsKey) {
      argsKeyRef.current = argsKey;
      setArgsText((overrideOf(draft, selectedBuiltin)?.extraArgs ?? []).join(' '));
    }
  }, [argsKey, draft, selectedBuiltin]);

  useEffect(() => {
    if (selectedAcpId && saved && !acpConfigs.some((a) => a.id === selectedAcpId)) {
      setSelected(defaultSelectedId);
    } else if (selectedBuiltin && !railTools.includes(selectedBuiltin)) {
      setSelected(defaultSelectedId);
    }
  }, [acpConfigs, defaultSelectedId, railTools, saved, selectedAcpId, selectedBuiltin]);

  const loadLatest = async (refresh: boolean) => {
    if (!hostId || !connected) return;
    const targetHost = hostId;
    const reqId = ++latestReqRef.current;
    const agentsVerBefore = getHostAgentsVersion(targetHost);
    setChecking(true);
    try {
      const r = await rpc<{
        agents?: Record<string, ToolLatest>;
        tools: Record<string, ToolLatest>;
        jobs: Record<string, ToolJob>;
        agentsInfo?: AgentInfo[];
        info?: ToolInfo[];
      }>(
        targetHost,
        'agents.latest',
        { refresh },
      );
      if (latestReqRef.current !== reqId) return;
      setLatest(r.agents ?? r.tools);
      if (Array.isArray(r.agentsInfo) && r.agentsInfo.length > 0) {
        setHostAgentsIfCurrent(targetHost, agentsVerBefore, r.agentsInfo);
      } else if (r.info) {
        setHostToolsIfCurrent(targetHost, agentsVerBefore, r.info);
      }
      for (const [k, j] of Object.entries(r.jobs ?? {})) setToolJob(targetHost, k, j);
    } catch (e) {
      if (latestReqRef.current !== reqId) return;
      if (isUnknownMethod(e)) setLatest(null);
      else errorToast(e);
    } finally {
      if (latestReqRef.current === reqId) setChecking(false);
    }
  };

  useEffect(() => {
    latestReqRef.current += 1;
    setLatest(undefined);
    setChecking(false);
    if (hostId && connected) void loadLatest(false);
    return () => {
      latestReqRef.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, connected]);

  const anyRunning = Object.values(jobs).some((j) => j.running);
  const wasRunning = useRef<{ hostId: string; running: boolean }>({ hostId, running: false });
  useEffect(() => {
    if (wasRunning.current.hostId === hostId && wasRunning.current.running && !anyRunning && hostId && connected) {
      void loadLatest(false);
    }
    wasRunning.current = { hostId, running: anyRunning };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [anyRunning, hostId]);

  if (!host || !connected) return <HostOffline host={host} />;

  const runUpdate = async (kind: AgentId) => {
    try {
      await rpc(hostId, 'agents.update', { agent: kind, tool: kind });
    } catch (e) {
      errorToast(e);
    }
  };

  const refreshModels = async (kind: AgentId, acpAgentId?: string, displayLabel?: string) => {
    const targetHost = hostId;
    const key = acpAgentId ? `${targetHost}:acp:${acpAgentId}` : `${targetHost}:${kind}`;
    const agentId = acpAgentId ? `acp:${acpAgentId}` : kind;
    setRefreshingModels((s) => new Set(s).add(key));
    try {
      const r = await rpc<{ models: unknown[]; added: number; changed: boolean } | unknown[]>(targetHost, 'agents.models', {
        agent: agentId,
        tool: kind,
        ...(acpAgentId ? { acpAgentId } : {}),
        refresh: true,
      });
      if (Array.isArray(r)) throw new Error(tx('needsNewerDaemonForModels'));
      const tool = displayLabel || displayNameOf(kind);
      toast(
        r.added > 0
          ? tx('modelsRefreshed', { tool, n: r.models.length, m: r.added })
          : r.changed
            ? tx('modelsRefreshedChanged', { tool, n: r.models.length })
            : tx('modelsRefreshedNoChange', { tool, n: r.models.length }),
      );
    } catch (e) {
      errorToast(e);
    } finally {
      setRefreshingModels((s) => {
        const next = new Set(s);
        next.delete(key);
        return next;
      });
    }
  };

  const saveAcpAgent = async (agent: AcpAgentConfig, isEdit: boolean): Promise<boolean> => {
    if (!connected || !saved) {
      throw new Error(ts('hostOfflineDesc'));
    }
    const ok = await saveImmediate(
      (cur) => {
        const list = cur.acpAgents ?? [];
        const next = isEdit
          ? list.map((x) => (x.id === agent.id ? agent : x))
          : [...list, agent];
        return { ...cur, acpAgents: next };
      },
      { redetect: true, rethrow: true },
    );
    if (!ok) return false;
    setSelected(`acp:${agent.id}`);
    setAcpTests((prev) => {
      const next = { ...prev };
      delete next[agent.id];
      return next;
    });
    return true;
  };

  const toggleAcpAgent = async (agent: AcpAgentConfig, enabled: boolean) => {
    await saveImmediate(
      (cur) => ({
        ...cur,
        acpAgents: (cur.acpAgents ?? []).map((x) => (x.id === agent.id ? { ...x, enabled } : x)),
      }),
      { redetect: true },
    );
  };

  const removeAcpAgent = async (agent: AcpAgentConfig) => {
    const ok = await askConfirm({
      title: ta('removeTitle'),
      message: ta('removeMessage', { name: agent.name }),
      okText: ta('remove'),
      danger: true,
    });
    if (!ok) return;
    const removed = await saveImmediate(
      (cur) => ({
        ...cur,
        acpAgents: (cur.acpAgents ?? []).filter((x) => x.id !== agent.id),
      }),
      { redetect: true },
    );
    if (removed && selected === `acp:${agent.id}`) setSelected(defaultSelectedId);
  };

  const runAcpTest = async (agent: AcpAgentConfig) => {
    setAcpTesting(agent.id);
    try {
      const res = await rpc<AcpTestResult>(hostId, 'agents.custom.test', { agent });
      setAcpTests((prev) => ({ ...prev, [agent.id]: res }));
    } catch (e) {
      errorToast(e);
    } finally {
      setAcpTesting((cur) => (cur === agent.id ? null : cur));
    }
  };

  const setToolOverride = (k: AgentId, p: Partial<{ command: string; extraArgs: string[] }>) => {
    setDraft((cur) => {
      const nextEntry = {
        command: '',
        extraArgs: [],
        ...((cur.agents?.[k] ?? cur.tools[k]) as { command: string; extraArgs: string[] } | undefined),
        ...p,
      };
      const isEmpty = !nextEntry.command.trim() && nextEntry.extraArgs.length === 0;
      const nextAgents = { ...(cur.agents ?? cur.tools) };
      const nextTools = { ...cur.tools };
      if (isEmpty) {
        delete nextAgents[k];
        delete nextTools[k];
      } else {
        nextAgents[k] = nextEntry;
        nextTools[k] = nextEntry;
      }
      return {
        ...cur,
        agents: nextAgents,
        tools: nextTools,
      };
    });
  };

  const displayNameOf = (k: AgentId) => resolveAgentDisplay(k, hostAgents).label;
  const infoOf = (k: AgentId): ToolInfo | undefined => {
    const a = hostAgents?.find((x) => x.id === k);
    if (a) {
      return {
        kind: k as ToolKind,
        available: a.available,
        path: a.path ?? null,
        version: a.version ?? null,
        structured: a.capabilities.structured,
        oauthIsolation: a.oauthIsolation,
        accountCount: a.accountCount,
        activeAccountId: a.activeAccountId ?? null,
        activeAccountLabel: a.activeAccountLabel ?? null,
      };
    }
    return tools.find((x) => x.kind === k);
  };
  const hasNewer = (k: AgentId) => {
    const tInfo = infoOf(k);
    const l = latest?.[k]?.latest;
    const c = semver(tInfo?.version);
    return !!(tInfo?.available && l && c && older(c, l));
  };

  const curInfo = selectedBuiltin ? infoOf(selectedBuiltin) : undefined;
  const curLatest = selectedBuiltin ? latest?.[selectedBuiltin] : undefined;
  const curJob = selectedBuiltin ? jobs[selectedBuiltin] : undefined;
  const curVer = semver(curInfo?.version);
  const curNewer = selectedBuiltin ? hasNewer(selectedBuiltin) : false;
  const curOverride = selectedBuiltin ? overrideOf(draft, selectedBuiltin) : undefined;
  const isShell = selectedBuiltin === 'shell';
  const curAuthMode = selectedBuiltin && !isShell ? agentCaps(selectedBuiltin, hostAgents).authMode : 'none';
  const curIsProviderAuth = curAuthMode === 'providerAuth';
  const curHasAuth = curAuthMode !== 'none';

  const curAcp = selectedAcpId ? acpConfigs.find((a) => a.id === selectedAcpId) : undefined;
  const curAcpInfo = selectedAcpId ? acpInfos.find((a) => a.id === selectedAcpId) : undefined;
  const curAcpTest = selectedAcpId ? acpTests[selectedAcpId] : undefined;

  return (
    <>
      <div className="ss-studio-top">
        <h1>{ts('navTools')}</h1>
        <span className="muted small grow">{ts('toolsSubtitle', { host: host.config.name })}</span>
        {latest === null ? (
          <span className="muted small">{tx('needsNewerDaemon')}</span>
        ) : (
          <button type="button" className="btn small" disabled={checking} onClick={() => void loadLatest(true)}>
            <Icon name="refresh" size={13} /> {checking ? tx('checking') : ts('toolCheckAll')}
          </button>
        )}
      </div>

      <div className="ss-studio">
        {(() => {
          const allCount = builtinItems.length + customAcpItems.length + shellItems.length;
          const installedCount =
            builtinItems.filter((x) => x.available).length +
            customAcpItems.filter((x) => x.available).length +
            shellItems.filter((x) => x.available).length;
          const updatesCount = [...builtinItems, ...shellItems].filter((x) => hasNewer(x.id)).length;
          const filterBuiltin =
            statusFilter === 'installed'
              ? builtinItems.filter((x) => x.available)
              : statusFilter === 'updates'
                ? builtinItems.filter((x) => hasNewer(x.id))
                : builtinItems;
          const filterCustom =
            statusFilter === 'installed'
              ? customAcpItems.filter((x) => x.available)
              : statusFilter === 'updates'
                ? []
                : customAcpItems;
          const filterShell =
            statusFilter === 'installed'
              ? shellItems.filter((x) => x.available)
              : statusFilter === 'updates'
                ? shellItems.filter((x) => hasNewer(x.id))
                : shellItems;

          const renderRailItem = (item: AgentCatalogItem) => {
            if (item.custom) {
              const slug = item.id.startsWith('acp:') ? item.id.slice(4) : item.id;
              const cfg = acpConfigs.find((x) => x.id === slug);
              const info = acpInfos.find((x) => x.id === slug);
              const active = selected === item.id;
              const enabled = cfg ? cfg.enabled : item.enabled;
              return (
                <div className={`ss-tool-item ${active ? 'active' : ''}`}>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={active}
                    className="ss-tool-item-main"
                    onClick={() => selectAgent(item.id)}
                  >
                    <ToolBadge tool="acp" size={22} label={item.displayName} color={item.color} />
                    <div className="grow min0">
                      <div className="ss-tool-item-name truncate">
                        {item.displayName}
                        {!enabled && <span className="ss-tool-item-tag muted">{ta('disabled')}</span>}
                      </div>
                      <div className="ss-tool-item-ver truncate">
                        {!enabled
                          ? ta('disabled')
                          : info?.available || item.available
                            ? info?.version || item.version || ts('installed')
                            : ts('notInstalled')}
                      </div>
                    </div>
                  </button>
                </div>
              );
            }
            const k = item.id;
            const d = infoOf(k);
            const v = semver(d?.version);
            const lat = latest?.[k];
            const upd = hasNewer(k);
            const j = jobs[k];
            const promotedOvr = !d?.available && hasSavedOverride(k);
            return (
              <div className={`ss-tool-item ${selected === k ? 'active' : ''}`}>
                <button
                  type="button"
                  role="tab"
                  aria-selected={selected === k}
                  className="ss-tool-item-main"
                  onClick={() => selectAgent(k)}
                >
                  <ToolBadge
                    tool={k}
                    size={22}
                    label={item.displayName}
                    color={item.color}
                  />
                  <div className="grow min0">
                    <div className="ss-tool-item-name truncate">
                      {item.displayName}
                      {promotedOvr && <span className="ss-tool-item-tag">{tap('configuredBadge')}</span>}
                    </div>
                    <div className="ss-tool-item-ver truncate">
                      {d?.available ? (
                        <>
                          <span>{v ?? d.version ?? ts('installed')}</span>
                          {upd && lat?.latest && <span className="ss-tool-item-new"> → {lat.latest}</span>}
                        </>
                      ) : (
                        ts('notInstalled')
                      )}
                    </div>
                  </div>
                </button>
                {j?.running ? (
                  <span className="ss-tool-upd-busy" aria-label={tx('updating')}>
                    <span className="spinner" />
                  </span>
                ) : upd && lat?.latest && lat.canUpdate ? (
                  <button
                    type="button"
                    className="ss-tool-upd-btn"
                    disabled={anyRunning}
                    title={ts('toolQuickUpdateTitle', { version: lat.latest })}
                    onClick={() => {
                      selectAgent(k);
                      void runUpdate(k);
                    }}
                  >
                    <Icon name="arrowUp" size={11} />
                    <span>{tx('update')}</span>
                  </button>
                ) : upd ? (
                  <span className="ss-dot ss-dot-info" />
                ) : null}
              </div>
            );
          };

          const mobileSelectedBadge =
            selectedBuiltin && hasNewer(selectedBuiltin) ? (
              <span className="arl-mobile-trigger-badge info">{tap('hasUpdateBadge')}</span>
            ) : curAcp && !curAcp.enabled ? (
              <span className="arl-mobile-trigger-badge">{ta('disabled')}</span>
            ) : null;

          return (
            <AgentRailList
              className="ss-tool-rail"
              role="tablist"
              ariaLabel={ts('navTools')}
              items={filterBuiltin}
              selectedId={selected}
              onSelect={selectAgent}
              isPromoted={(item) => item.accountCount > 0 || hasSavedOverride(item.id)}
              renderItem={renderRailItem}
              filters={[
                { key: 'all', label: tap('filterAll', { count: allCount }) },
                { key: 'installed', label: tap('filterInstalled', { count: installedCount }) },
                { key: 'updates', label: tap('filterUpdates', { count: updatesCount }) },
              ]}
              activeFilter={statusFilter}
              onFilterChange={(f) => setStatusFilter(f as 'all' | 'installed' | 'updates')}
              hideUninstalledWhenFiltered={statusFilter !== 'all'}
              extraSections={[
                {
                  key: 'custom-acp',
                  title: ta('railTitle'),
                  sheetTitle: ta('railTitle'),
                  separatorBefore: true,
                  items: filterCustom,
                  headerAction: (
                    <button
                      type="button"
                      className="icon-btn"
                      title={ta('addTitle')}
                      aria-label={ta('addTitle')}
                      onClick={() => setAcpModal({ mode: 'add' })}
                    >
                      <Icon name="plus" size={13} />
                    </button>
                  ),
                  emptyNode:
                    statusFilter === 'all' ? (
                      <button
                        type="button"
                        className="ss-tool-add-empty"
                        onClick={() => setAcpModal({ mode: 'add' })}
                      >
                        <Icon name="plus" size={13} />
                        <span>{ta('addFirst')}</span>
                      </button>
                    ) : null,
                },
                {
                  key: 'workspace-shell',
                  sheetTitle: tap('groupWorkspace'),
                  separatorBefore: true,
                  items: filterShell,
                },
              ]}
              mobileSelectedBadge={mobileSelectedBadge}
              mobileTrailing={
                <button
                  type="button"
                  className="arl-mobile-action"
                  title={ta('addTitle')}
                  onClick={() => setAcpModal({ mode: 'add' })}
                >
                  <span>{tap('addAcpShort')}</span>
                </button>
              }
              mobileSheetTitle={ts('navTools')}
              renderSheetSub={(item) => {
                if (item.custom) {
                  return !item.enabled
                    ? ta('disabled')
                    : item.available
                      ? item.version || ts('installed')
                      : ts('notInstalled');
                }
                const d = infoOf(item.id);
                const v = semver(d?.version);
                const lat = latest?.[item.id];
                const upd = hasNewer(item.id);
                return d?.available
                  ? `${v ?? d.version ?? ts('installed')}${upd && lat?.latest ? ` → ${lat.latest}` : ''}`
                  : ts('notInstalled');
              }}
              renderSheetBadge={(item) => {
                if (item.custom) {
                  return !item.enabled ? (
                    <span className="ap-badge muted">{ta('disabled')}</span>
                  ) : (
                    <span className="ap-badge">{tap('acpBadge')}</span>
                  );
                }
                if (hasNewer(item.id)) return <span className="ap-badge">{tap('hasUpdateBadge')}</span>;
                if (!item.available && hasSavedOverride(item.id)) {
                  return <span className="ap-badge warn">{tap('configuredBadge')}</span>;
                }
                return null;
              }}
            />
          );
        })()}

        <div className="ss-tool-insp">
          {curAcp ? (
            <div className="ss-tool-insp-in">
              <div className="ss-tool-hero">
                <ToolBadge tool="acp" size={38} label={curAcp.name} color={curAcp.color} />
                <div className="grow min0">
                  <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
                    <h2 style={{ margin: 0, fontSize: 18 }}>{curAcp.name}</h2>
                    <span className="mono muted small">{`acp:${curAcp.id}`}</span>
                    <StatusPill tone={!curAcp.enabled ? 'muted' : curAcpInfo?.available ? 'ok' : 'warn'}>
                      {!curAcp.enabled
                        ? ta('disabled')
                        : curAcpInfo?.available
                          ? ts('installed')
                          : ts('notInstalled')}
                    </StatusPill>
                  </div>
                  <div className="muted small mono truncate" style={{ marginTop: 2 }} title={curAcpInfo?.path ?? curAcp.command}>
                    {curAcpInfo?.path || `${curAcp.command} ${formatArgsInput(curAcp.args)}`.trim()}
                  </div>
                </div>
                <div className="row" style={{ gap: 6, flexWrap: 'wrap' }}>
                  <button
                    type="button"
                    className="btn small"
                    disabled={acpTesting === curAcp.id}
                    onClick={() => void runAcpTest(curAcp)}
                  >
                    {acpTesting === curAcp.id ? <span className="spinner mini" /> : <Icon name="play" size={13} />}{' '}
                    {acpTesting === curAcp.id ? ta('testing') : ta('testConnection')}
                  </button>
                  {curAcp.enabled && curAcpInfo?.available && (
                    <button
                      type="button"
                      className="btn small"
                      disabled={refreshingModels.has(`${hostId}:acp:${curAcp.id}`)}
                      title={tx('refreshModelsHint')}
                      onClick={() => void refreshModels('acp', curAcp.id, curAcp.name)}
                    >
                      {refreshingModels.has(`${hostId}:acp:${curAcp.id}`) ? (
                        <span className="spinner" aria-hidden="true" />
                      ) : (
                        <Icon name="refresh" size={13} />
                      )}{' '}
                      {refreshingModels.has(`${hostId}:acp:${curAcp.id}`) ? tx('refreshingModels') : tx('refreshModels')}
                    </button>
                  )}
                  <button
                    type="button"
                    className="btn small"
                    onClick={() => setAcpModal({ mode: 'edit', agent: curAcp })}
                  >
                    <Icon name="edit" size={13} /> {ta('edit')}
                  </button>
                  <button
                    type="button"
                    className="btn small danger"
                    onClick={() => void removeAcpAgent(curAcp)}
                  >
                    {ta('remove')}
                  </button>
                </div>
              </div>

              {curAcpTest && <AcpTestResultPanel result={curAcpTest} />}

              <SettingSection title={ta('sectionConfig')} first>
                <SettingRow title={ta('enabledLabel')} desc={ta('enabledDesc')}>
                  <Switch
                    checked={curAcp.enabled}
                    onChange={(enabled) => void toggleAcpAgent(curAcp, enabled)}
                  />
                </SettingRow>
                <SettingRow title={ta('commandLabel')}>
                  <span className="mono small">{curAcp.command}</span>
                </SettingRow>
                <SettingRow title={ta('argsLabel')}>
                  <span className="mono small">{formatArgsInput(curAcp.args) || '—'}</span>
                </SettingRow>
                <SettingRow title={ta('envLabel')}>
                  <span className="muted small">
                    {Object.keys(curAcp.env ?? {}).length
                      ? ta('envCount', { n: Object.keys(curAcp.env).length })
                      : ta('none')}
                  </span>
                </SettingRow>
                {curAcp.loginHint && (
                  <SettingRow title={ta('loginHintLabel')}>
                    <span className="mono small">{curAcp.loginHint}</span>
                  </SettingRow>
                )}
                <SettingRow title={ta('passMcpLabel')}>
                  <span className="small">{curAcp.passMcpServers ? ta('on') : ta('off')}</span>
                </SettingRow>
                {curAcp.authMethod && (
                  <SettingRow title={ta('authMethodLabel')}>
                    <span className="mono small">{curAcp.authMethod}</span>
                  </SettingRow>
                )}
                {!!curAcp.bypassArgs?.length && (
                  <SettingRow title={ta('bypassArgsLabel')}>
                    <span className="mono small">{formatArgsInput(curAcp.bypassArgs)}</span>
                  </SettingRow>
                )}
              </SettingSection>
            </div>
          ) : selectedBuiltin ? (
          <div className="ss-tool-insp-in">
            <div className="ss-tool-hero">
              <ToolBadge
                tool={selectedBuiltin}
                size={38}
                label={resolveAgentDisplay(selectedBuiltin, hostAgents).label}
                color={resolveAgentDisplay(selectedBuiltin, hostAgents).color}
              />
              <div className="grow min0">
                <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
                  <h2 style={{ margin: 0, fontSize: 18 }}>{displayNameOf(selectedBuiltin)}</h2>
                  {curInfo?.available && (curVer || curInfo.version) && (
                    <span className="mono muted small">{curVer ?? curInfo.version}</span>
                  )}
                  <StatusPill tone={curInfo?.available ? 'ok' : 'muted'}>
                    {curInfo?.available ? ts('installed') : ts('notInstalled')}
                  </StatusPill>
                </div>
                <div className="muted small mono truncate" style={{ marginTop: 2 }} title={curInfo?.path ?? ''}>
                  {curInfo?.path || (isShell ? ts('toolShellSubtitle') : tv('lookedUpOnPathAnd'))}
                </div>
              </div>
              {!isShell && curInfo?.available && (
                <button
                  type="button"
                  className="btn small"
                  disabled={refreshingModels.has(`${hostId}:${selectedBuiltin}`)}
                  title={tx('refreshModelsHint')}
                  onClick={() => void refreshModels(selectedBuiltin)}
                >
                  {refreshingModels.has(`${hostId}:${selectedBuiltin}`) ? (
                    <span className="spinner" aria-hidden="true" />
                  ) : (
                    <Icon name="refresh" size={13} />
                  )}{' '}
                  {refreshingModels.has(`${hostId}:${selectedBuiltin}`) ? tx('refreshingModels') : tx('refreshModels')}
                </button>
              )}
            </div>

            {!isShell && curJob?.running && (
              <div className="ss-banner info">
                <span className="spinner" />
                <span className="grow">{tx('updating')}</span>
              </div>
            )}
            {!isShell && !curJob?.running && curJob?.ok === false && (
              <div className="ss-banner err">
                <Icon name="alert" size={14} />
                <span className="grow">
                  {curJob.error || curJob.errorDetail ? trErr(curJob.error ?? '', curJob.errorDetail) : tx('updateFailed')}
                </span>
              </div>
            )}
            {!isShell && !curJob?.running && curNewer && curLatest?.latest && (
              <div className="ss-banner info">
                <Icon name="arrowUp" size={14} />
                <span className="grow">{ts('toolUpdateBanner', { version: curLatest.latest })}</span>
                <button
                  type="button"
                  className="btn primary small"
                  disabled={!curLatest.canUpdate || anyRunning}
                  onClick={() => void runUpdate(selectedBuiltin)}
                >
                  {ts('toolUpdateNow')}
                </button>
              </div>
            )}
            {!isShell && !curJob?.running && curJob?.ok && curJob.finishedAt && Date.now() - curJob.finishedAt < 10 * 60_000 && (
              <div className="ss-banner info">
                <Icon name="check" size={14} />
                <span className="grow">
                  {semver(curJob.from) && semver(curJob.to) && semver(curJob.from) !== semver(curJob.to)
                    ? tx('updatedFromTo', { from: semver(curJob.from)!, to: semver(curJob.to)! })
                    : tx('updateFinished')}
                </span>
              </div>
            )}

            {!isShell && curHasAuth && (
              <SettingSection
                title={curIsProviderAuth ? ts('sectionToolProviders') : ts('sectionToolAccounts')}
                first
              >
                <SettingRow
                  title={
                    curInfo?.activeAccountLabel
                      ? ts('toolActiveAccount', { label: curInfo.activeAccountLabel })
                      : curInfo?.accountCount
                        ? tv('configuredAccounts', { n: curInfo.accountCount })
                        : tv('noConfiguredAccounts')
                  }
                  desc={curIsProviderAuth ? ts('toolProvidersDesc') : tv('toolAccountsDesc')}
                >
                  <button
                    type="button"
                    className="btn small"
                    onClick={() => openAccountManager({ hostId, tool: selectedBuiltin })}
                  >
                    <Icon name="key" size={13} />{' '}
                    {curIsProviderAuth ? ts('manageProviders') : tv('manageAccounts')}
                  </button>
                </SettingRow>
              </SettingSection>
            )}

            {draft && (
              <SettingSection
                title={ts('sectionToolLaunch')}
                first={isShell || !curHasAuth}
              >
                <SettingRow title={ts('toolCommandLabel')} desc={ts('toolCommandDesc')}>
                  <input
                    className="ss-inp ss-inp-md mono"
                    value={curOverride?.command ?? ''}
                    placeholder={curInfo?.path ?? ts('autoDetect')}
                    onChange={(e) => setToolOverride(selectedBuiltin, { command: e.target.value })}
                  />
                </SettingRow>
                <SettingRow title={ts('toolArgsLabel')} desc={ts('toolArgsDesc')}>
                  <input
                    className="ss-inp ss-inp-md mono"
                    value={argsText}
                    placeholder={tv('extraArgsSpaceSeparatedOptional')}
                    onChange={(e) => {
                      const raw = e.target.value;
                      setArgsText(raw);
                      const parsed = raw.trim() ? raw.trim().split(/\s+/) : [];
                      setToolOverride(selectedBuiltin, { extraArgs: parsed });
                    }}
                  />
                </SettingRow>
                {!isShell && curInfo?.available && latest !== null && !curNewer && (
                  <SettingRow
                    title={tx('update')}
                    desc={
                      curLatest?.latest
                        ? tx('upToDate')
                        : curLatest?.error || curLatest?.errorDetail
                          ? trErr(curLatest.error ?? '', curLatest.errorDetail)
                          : undefined
                    }
                  >
                    <button
                      type="button"
                      className="btn small"
                      disabled={!curLatest?.canUpdate || anyRunning}
                      onClick={() => void runUpdate(selectedBuiltin)}
                    >
                      {tx('update')}
                    </button>
                  </SettingRow>
                )}
              </SettingSection>
            )}

            {!!curJob?.output?.length && (
              <SettingSection title={ts('sectionToolLog')}>
                <div style={{ padding: 12 }}>
                  <pre className="ss-tool-log">{curJob.output.join('\n')}</pre>
                </div>
              </SettingSection>
            )}
          </div>
          ) : null}
        </div>
      </div>

      {dirty && selectedBuiltin && (
        <DirtySaveBar
          busy={saving}
          saveLabel={ts('saveAndRedetect')}
          onDiscard={() => {
            discardDraft();
            setArgsText((overrideOf(saved, selectedBuiltin)?.extraArgs ?? []).join(' '));
          }}
          onSave={async () => {
            const before = argsText;
            const normalized = (overrideOf(draft, selectedBuiltin)?.extraArgs ?? []).join(' ');
            if (await commitDraft()) {
              setArgsText((cur) => (cur === before ? normalized : cur));
            }
          }}
        />
      )}

      {acpModal && (
        <AcpAgentModal
          hostId={hostId}
          existing={acpConfigs}
          initial={acpModal.mode === 'edit' ? acpModal.agent : null}
          close={() => setAcpModal(null)}
          onSave={(agent) => saveAcpAgent(agent, acpModal.mode === 'edit')}
        />
      )}
    </>
  );
}
