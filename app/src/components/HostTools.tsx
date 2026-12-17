import { useEffect, useMemo, useState } from 'react';
import { getT, trErr, useLang } from '../i18n';
import { isUnknownMethod } from '../rpcError';
import { errorToast, getHostAgentsVersion, setHostAgentsIfCurrent, setHostToolsIfCurrent, setToolJob, toast, useStore } from '../store';
import { rpc } from '../transport';
import { TOOL_LABEL, defaultCapabilitiesFor, type AgentInfo, type ToolInfo, type ToolJob, type ToolKind, type ToolLatest } from '../types';
import { lsGet, lsSet } from '../util';
import { openAccountManager } from './AccountManagerModal';
import { Icon, ToolBadge } from './Icon';

const tx = getT('hostTools');

/** First x.y.z in a `--version` line ("2.1.3 (Claude Code)", "codex-cli 0.160.1") */
export const semver = (v?: string | null) => v?.match(/\d+\.\d+\.\d+(?:[-+][\w.]+)?/)?.[0] ?? null;

/** a < b by numeric x.y.z; prerelease suffixes are ignored */
export function older(a: string, b: string) {
  const p = (s: string) => s.split(/[-+]/)[0].split('.').map(Number);
  const [x, y] = [p(a), p(b)];
  for (let i = 0; i < 3; i++) if ((x[i] ?? 0) !== (y[i] ?? 0)) return (x[i] ?? 0) < (y[i] ?? 0);
  return false;
}

/** Built-in AI agents on one host in the host manager: version, newest version, accounts, and schema-driven upgrade */
export function HostTools({ hostId, tools }: { hostId: string; tools: ToolInfo[] }) {
  useLang();
  const helloAgents = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const jobs = useStore((s) => s.toolJobs[hostId]) ?? {};
  // undefined: loading; null: the daemon is too old for agents.latest / tools.latest
  const [latest, setLatest] = useState<Record<string, ToolLatest> | null | undefined>(undefined);
  const [checking, setChecking] = useState(false);
  const [open, setOpen] = useState<string | null>(null);
  // Collapsed by default, remembered per host on this device
  const [expanded, setExpanded] = useState(() => lsGet<boolean>(`host-tools-open:${hostId}`, false));
  const flip = () => {
    lsSet(`host-tools-open:${hostId}`, !expanded);
    setExpanded(!expanded);
  };

  const load = async (refresh: boolean) => {
    setChecking(true);
    const verBefore = getHostAgentsVersion(hostId);
    try {
      const r = await rpc<{
        agents?: Record<string, ToolLatest>;
        tools: Record<string, ToolLatest>;
        jobs: Record<string, ToolJob>;
        agentsInfo?: AgentInfo[];
        info?: ToolInfo[];
      }>(hostId, 'agents.latest', {
        refresh,
      });
      setLatest(r.agents ?? r.tools);
      // Apply the returned agent snapshot only if no newer `agents.updated` arrived while checking
      if (Array.isArray(r.agentsInfo) && r.agentsInfo.length > 0) setHostAgentsIfCurrent(hostId, verBefore, r.agentsInfo);
      else if (r.info) setHostToolsIfCurrent(hostId, verBefore, r.info);
      for (const [k, j] of Object.entries(r.jobs ?? {})) setToolJob(hostId, k, j);
    } catch (e) {
      if (isUnknownMethod(e)) setLatest(null);
      else errorToast(e);
    } finally {
      setChecking(false);
    }
  };
  useEffect(() => {
    load(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId]);

  const update = async (agentId: string) => {
    setOpen(agentId);
    try {
      await rpc(hostId, 'agents.update', { agent: agentId, tool: agentId });
    } catch (e) {
      errorToast(e);
    }
  };
  const [refreshingModels, setRefreshingModels] = useState<Set<string>>(() => new Set());
  const refreshModels = async (agent: AgentInfo) => {
    setRefreshingModels((s) => new Set(s).add(agent.id));
    try {
      const r = await rpc<{ models: unknown[]; added: number; changed: boolean } | unknown[]>(hostId, 'agents.models', {
        agent: agent.id,
        tool: agent.id,
        refresh: true,
      });
      // An older daemon ignores `refresh` and answers with its saved list
      if (Array.isArray(r)) throw new Error(tx('needsNewerDaemonForModels'));
      const tool = agent.displayName || TOOL_LABEL[agent.id as ToolKind] || agent.id;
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
        next.delete(agent.id);
        return next;
      });
    }
  };
  // A finished upgrade changes the installed version: look up again so "update available" goes away
  const doneAt = Object.values(jobs)
    .map((j) => j.finishedAt ?? 0)
    .reduce((a, b) => Math.max(a, b), 0);
  useEffect(() => {
    if (doneAt) load(false);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [doneAt]);

  const anyRunning = Object.values(jobs).some((j) => j.running);
  const list = useMemo<AgentInfo[]>(() => {
    if (helloAgents && helloAgents.length > 0) {
      return helloAgents.filter((a) => !a.custom);
    }
    return tools
      .filter((t) => t.kind !== 'shell' && t.kind !== 'files' && t.kind !== 'browser' && t.kind !== 'acp')
      .map((t) => ({
        id: t.kind,
        displayName: TOOL_LABEL[t.kind] || t.kind,
        custom: false,
        enabled: true,
        available: t.available,
        path: t.path,
        version: t.version,
        oauthIsolation: t.oauthIsolation,
        accountCount: t.accountCount,
        activeAccountId: t.activeAccountId,
        activeAccountLabel: t.activeAccountLabel,
        capabilities: defaultCapabilitiesFor(t.kind),
      }));
  }, [helloAgents, tools]);
  // An upgrade (also one started from another device) opens the list, and it stays open afterwards so the result shows;
  // this isn't remembered, only the user's own toggling is
  useEffect(() => {
    if (anyRunning) setExpanded(true);
  }, [anyRunning]);
  const show = expanded || anyRunning;
  const installed = list.filter((a) => a.available).length;
  const newerCount = list.filter((a) => {
    const l = latest?.[a.id]?.latest;
    const c = semver(a.version);
    return a.available && l && c && older(c, l);
  }).length;
  return (
    <div className="host-tools">
      <div className="host-tools-head">
        <button className="host-tools-toggle" aria-expanded={show} onClick={flip}>
          <span className={show ? 'host-tools-chev open' : 'host-tools-chev'}>
            <Icon name="chevron" size={12} />
          </span>
          <span className="small" style={{ fontWeight: 600 }}>
            {tx('tools')}
          </span>
          <span className="muted small">
            {newerCount ? tx('summaryWithUpdates', { n: installed, m: newerCount }) : tx('summary', { n: installed })}
          </span>
        </button>
        {show &&
          (latest === null ? (
            <span className="muted small">{tx('needsNewerDaemon')}</span>
          ) : (
            <button className="btn small" disabled={checking} onClick={() => load(true)}>
              {checking ? tx('checking') : tx('checkForUpdates')}
            </button>
          ))}
      </div>
      {show &&
        list.map((a) => {
          const job = jobs[a.id];
          const info = latest?.[a.id];
          const cur = semver(a.version);
          const newer = !!(info?.latest && cur && older(cur, info.latest));
          let status: React.ReactNode = null;
          if (!a.available) status = <span className="muted">{tx('notInstalled')}</span>;
          else if (job?.running)
            status = (
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                <span className="spinner" /> {tx('updating')}
              </span>
            );
          else if (job?.ok === false)
            status = (
              <span className="error-text">
                {job.error || job.errorDetail ? trErr(job.error ?? '', job.errorDetail) : tx('updateFailed')}
              </span>
            );
          else if (job?.ok && job.finishedAt && Date.now() - job.finishedAt < 10 * 60_000) {
            const [from, to] = [semver(job.from), semver(job.to)];
            status =
              from && to && from !== to ? (
                <span className="ok-text">{tx('updatedFromTo', { from, to })}</span>
              ) : (
                <span className="muted">{tx('updateFinished')}</span>
              );
          } else if (newer) status = <span className="attn-text">{tx('newVersion', { v: info!.latest! })}</span>;
          else if (info?.latest && cur) status = <span className="muted">{tx('upToDate')}</span>;
          else if (info?.error || info?.errorDetail)
            status = (
              <span className="muted" title={trErr(info.error ?? '', info.errorDetail)}>
                {tx('couldNotCheck')}
              </span>
            );
          const showLog = open === a.id && !!job?.output?.length;
          const canManageAuth = a.capabilities.authMode !== 'none';
          const updateCmd = a.capabilities.update.displayCommand || `${a.id} update`;
          return (
            <div key={a.id} className="host-tool">
              <div className="host-tool-row">
                <ToolBadge tool={a.id} size={18} label={a.displayName} color={a.color} />
                <div className="grow host-tool-main">
                  <div>
                    <span style={{ fontWeight: 600 }}>{a.displayName || TOOL_LABEL[a.id as ToolKind] || a.id}</span>
                    {a.available && <span className="muted small mono"> {cur ?? a.version ?? ''}</span>}
                    {info?.via === 'npm' && <span className="muted small">{` · ${info.via}`}</span>}
                    {a.activeAccountLabel && (
                      <span className="acc-badge acc-badge-accent" style={{ marginLeft: 6 }}>
                        {a.activeAccountLabel}
                      </span>
                    )}
                  </div>
                  {a.path && (
                    <div className="muted small mono truncate" title={a.path}>
                      {a.path}
                    </div>
                  )}
                </div>
                <div className="small host-tool-status">{status}</div>
                {!!job?.output?.length && (
                  <button className="btn small" onClick={() => setOpen(open === a.id ? null : a.id)}>
                    {showLog ? tx('hideOutput') : tx('showOutput')}
                  </button>
                )}
                {a.available && (
                  <button
                    className="btn small"
                    disabled={refreshingModels.has(a.id)}
                    title={tx('refreshModelsHint')}
                    onClick={() => void refreshModels(a)}
                  >
                    {refreshingModels.has(a.id) ? <span className="spinner" aria-hidden="true" /> : <Icon name="refresh" size={14} />}{' '}
                    {refreshingModels.has(a.id) ? tx('refreshingModels') : tx('refreshModels')}
                  </button>
                )}
                {canManageAuth && (
                  <button
                    className="btn small"
                    onClick={() => openAccountManager({ hostId, tool: a.id as ToolKind })}
                    title={tx('manageAccounts')}
                  >
                    <Icon name="key" size={14} />{' '}
                    {a.accountCount ? tx('accountsCount', { n: a.accountCount }) : tx('accounts')}
                  </button>
                )}
                {a.available && latest !== null && (
                  <button
                    className={`btn small ${newer ? 'primary' : ''}`}
                    disabled={!info?.canUpdate || anyRunning}
                    title={tx('runsCommand', { cmd: updateCmd })}
                    onClick={() => update(a.id)}
                  >
                    {tx('update')}
                  </button>
                )}
              </div>
              {showLog && <pre className="host-tool-log">{job!.output.join('\n')}</pre>}
            </div>
          );
        })}
    </div>
  );
}
