import { useEffect, useRef, useState } from 'react';
import { getT, trErr, useLang } from '../../i18n';
import { isUnknownMethod } from '../../rpcError';
import { errorToast, openSettings, setHostTools, setToolJob, toast, useStore, type HostEntry } from '../../store';
import { rpc } from '../../transport';
import { supportsAccountsTool, supportsProviderAuthTool, TOOL_LABEL, type ToolInfo, type ToolJob, type ToolKind, type ToolLatest } from '../../types';
import { openAccountManager } from '../AccountManagerModal';
import { older, semver } from '../HostTools';
import { Icon, ToolBadge } from '../Icon';
import { DirtySaveBar, SettingRow, SettingSection, StatusPill } from './primitives';
import { useHostSettings } from './useHostSettings';

const tx = getT('hostTools');
const tv = getT('settingsView');
const ts = getT('settingsSpace');

const AI_TOOLS: ToolKind[] = ['claude', 'codex', 'cursor', 'kiro', 'qoder', 'codebuddy', 'antigravity', 'opencode', 'pi'];
const ALL_TOOLS: ToolKind[] = [...AI_TOOLS, 'shell'];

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
  const tools = host?.status.hello?.tools ?? [];
  const jobs = useStore((s) => s.toolJobs[hostId]) ?? {};
  const { saved, draft, dirty, saving, setDraft, commitDraft, discardDraft } = useHostSettings();

  const [selected, setSelected] = useState<ToolKind>('claude');
  const [latest, setLatest] = useState<Record<string, ToolLatest> | null | undefined>(undefined);
  const [checking, setChecking] = useState(false);
  const [refreshingModels, setRefreshingModels] = useState<Set<string>>(() => new Set());
  const latestReqRef = useRef(0);

  const argsKey = `${hostId}:${selected}`;
  const [argsText, setArgsText] = useState(() => (draft?.tools[selected]?.extraArgs ?? []).join(' '));
  const argsKeyRef = useRef<string | null>(draft ? argsKey : null);

  useEffect(() => {
    if (!draft) {
      argsKeyRef.current = null;
      setArgsText('');
      return;
    }
    if (argsKeyRef.current !== argsKey) {
      argsKeyRef.current = argsKey;
      setArgsText((draft.tools[selected]?.extraArgs ?? []).join(' '));
    }
  }, [argsKey, draft, selected]);

  const loadLatest = async (refresh: boolean) => {
    if (!hostId || !connected) return;
    const targetHost = hostId;
    const reqId = ++latestReqRef.current;
    setChecking(true);
    try {
      const r = await rpc<{ tools: Record<string, ToolLatest>; jobs: Record<string, ToolJob>; info?: ToolInfo[] }>(
        targetHost,
        'tools.latest',
        { refresh },
      );
      if (latestReqRef.current !== reqId) return;
      setLatest(r.tools);
      if (r.info) setHostTools(targetHost, r.info);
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

  const runUpdate = async (kind: ToolKind) => {
    try {
      await rpc(hostId, 'tools.update', { tool: kind });
    } catch (e) {
      errorToast(e);
    }
  };

  const refreshModels = async (kind: ToolKind) => {
    const targetHost = hostId;
    const key = `${targetHost}:${kind}`;
    setRefreshingModels((s) => new Set(s).add(key));
    try {
      const r = await rpc<{ models: unknown[]; added: number; changed: boolean } | unknown[]>(targetHost, 'tools.models', {
        tool: kind,
        refresh: true,
      });
      if (Array.isArray(r)) throw new Error(tx('needsNewerDaemonForModels'));
      const tool = TOOL_LABEL[kind];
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

  const setToolOverride = (k: ToolKind, p: Partial<{ command: string; extraArgs: string[] }>) => {
    setDraft((cur) => ({
      ...cur,
      tools: {
        ...cur.tools,
        [k]: { command: '', extraArgs: [], ...(cur.tools[k] as { command: string; extraArgs: string[] } | undefined), ...p },
      },
    }));
  };

  const infoOf = (k: ToolKind) => tools.find((x) => x.kind === k);
  const hasNewer = (k: ToolKind) => {
    const tInfo = infoOf(k);
    const l = latest?.[k]?.latest;
    const c = semver(tInfo?.version);
    return !!(tInfo?.available && l && c && older(c, l));
  };

  const curInfo = infoOf(selected);
  const curLatest = latest?.[selected];
  const curJob = jobs[selected];
  const curVer = semver(curInfo?.version);
  const curNewer = hasNewer(selected);
  const curOverride = draft?.tools[selected];
  const isShell = selected === 'shell';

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
        <div className="ss-tool-rail" role="tablist" aria-label={ts('navTools')}>
          {ALL_TOOLS.map((k, idx) => {
            const d = infoOf(k);
            const v = semver(d?.version);
            const lat = latest?.[k];
            const upd = hasNewer(k);
            const j = jobs[k];
            return (
              <div key={k}>
                {idx === AI_TOOLS.length && <div className="ss-tool-sep" />}
                <div className={`ss-tool-item ${selected === k ? 'active' : ''}`}>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={selected === k}
                    className="ss-tool-item-main"
                    onClick={() => setSelected(k)}
                  >
                    <ToolBadge tool={k} size={22} />
                    <div className="grow min0">
                      <div className="ss-tool-item-name truncate">{TOOL_LABEL[k]}</div>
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
                        setSelected(k);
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
              </div>
            );
          })}
        </div>

        <div className="ss-tool-insp">
          <div className="ss-tool-insp-in">
            <div className="ss-tool-hero">
              <ToolBadge tool={selected} size={38} />
              <div className="grow min0">
                <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
                  <h2 style={{ margin: 0, fontSize: 18 }}>{TOOL_LABEL[selected]}</h2>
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
                  disabled={refreshingModels.has(`${hostId}:${selected}`)}
                  title={tx('refreshModelsHint')}
                  onClick={() => void refreshModels(selected)}
                >
                  {refreshingModels.has(`${hostId}:${selected}`) ? (
                    <span className="spinner" aria-hidden="true" />
                  ) : (
                    <Icon name="refresh" size={13} />
                  )}{' '}
                  {refreshingModels.has(`${hostId}:${selected}`) ? tx('refreshingModels') : tx('refreshModels')}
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
                  onClick={() => void runUpdate(selected)}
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

            {!isShell && (supportsAccountsTool(selected) || supportsProviderAuthTool(selected)) && (
              <SettingSection
                title={supportsProviderAuthTool(selected) ? ts('sectionToolProviders') : ts('sectionToolAccounts')}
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
                  desc={supportsProviderAuthTool(selected) ? ts('toolProvidersDesc') : tv('toolAccountsDesc')}
                >
                  <button
                    type="button"
                    className="btn small"
                    onClick={() => openAccountManager({ hostId, tool: selected })}
                  >
                    <Icon name="key" size={13} />{' '}
                    {supportsProviderAuthTool(selected) ? ts('manageProviders') : tv('manageAccounts')}
                  </button>
                </SettingRow>
              </SettingSection>
            )}

            {draft && (
              <SettingSection
                title={ts('sectionToolLaunch')}
                first={isShell || (!supportsAccountsTool(selected) && !supportsProviderAuthTool(selected))}
              >
                <SettingRow title={ts('toolCommandLabel')} desc={ts('toolCommandDesc')}>
                  <input
                    className="ss-inp ss-inp-md mono"
                    value={curOverride?.command ?? ''}
                    placeholder={curInfo?.path ?? ts('autoDetect')}
                    onChange={(e) => setToolOverride(selected, { command: e.target.value })}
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
                      setToolOverride(selected, { extraArgs: parsed });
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
                      onClick={() => void runUpdate(selected)}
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
        </div>
      </div>

      {dirty && (
        <DirtySaveBar
          busy={saving}
          saveLabel={ts('saveAndRedetect')}
          onDiscard={() => {
            discardDraft();
            setArgsText((saved?.tools[selected]?.extraArgs ?? []).join(' '));
          }}
          onSave={async () => {
            const before = argsText;
            const normalized = (draft?.tools[selected]?.extraArgs ?? []).join(' ');
            if (await commitDraft()) {
              setArgsText((cur) => (cur === before ? normalized : cur));
            }
          }}
        />
      )}
    </>
  );
}
