import { useEffect, useRef, useState } from 'react';
import { useBrowserProfiles } from '../../browserProfiles';
import { getT, useLang } from '../../i18n';
import {
  DEFAULT_SESSION_NAMING_PROMPT,
  DEFAULT_WORKTREE_NAMING_PROMPT,
  MAX_CUSTOM_NAMING_PROMPT_CHARS,
} from '../../namingDefaults';
import { navigate, openSettings, type HostEntry } from '../../store';
import {
  type BrowserSettings,
  type ConsoleMcpSettings,
  type McpServerConfig,
  type MemorySettings,
  type Snippet,
  type StatusLineSettings,
  type WorktreeCodenameStyle,
  type WorktreeNamingMode,
} from '../../types';
import { AgentScopeSummary } from '../AgentMultiSelect';
import { Icon } from '../Icon';
import { openBrowserProfileModal } from '../BrowserProfileModal';
import { blankMcpServer, effectiveMcpScopes, McpEditorModal, mcpScopeLabel, type McpAcpAgentRef } from '../McpSettingsCard';
import { askConfirm } from '../Overlay';
import { getStatusFields, TEMPLATE_VARS } from '../StatusLine';
import { ExternalMcpSection } from './ExternalMcpSection';
import { DirtySaveBar, Segmented, SettingPageHeader, SettingRow, SettingSection, StatusPill, Switch } from './primitives';
import { useHostSettings } from './useHostSettings';

const t = getT('settingsView');
const ts = getT('settingsSpace');
const tm = getT('memory');
const tb = getT('browserUse');
const tbs = getT('browserSession');
const tmcp = getT('mcpSettings');

function sampleStatusLineCmd() {
  return `#!/bin/sh
# ${t('sampleStatusLineComment')}
input=$(cat)
model=$(echo "$input" | jq -r '.model.display_name')
dir=$(echo "$input" | jq -r '.workspace.current_dir')
printf '\\033[36m%s\\033[0m in %s' "$model" "\${dir##*/}"`;
}

const DOMAINS_SAMPLE = ['example.com', '*.example.com', 'localhost'].join('\n');
const DENIABLE = ['eval', 'upload', 'download', 'network', 'storage', 'fill', 'click', 'interact'] as const;

function HostGuard({ host, loading }: { host?: HostEntry; loading: boolean }) {
  if (!host || host.status.status !== 'connected') {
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
  if (loading) return <div className="ss-page muted">{t('loading')}</div>;
  return null;
}

function AutoSaveBadge({ lastAt, saving }: { lastAt: number; saving: boolean }) {
  const [visible, setVisible] = useState(false);
  useEffect(() => {
    if (!lastAt) return;
    setVisible(true);
    const id = setTimeout(() => setVisible(false), 3500);
    return () => clearTimeout(id);
  }, [lastAt]);
  if (saving) return <StatusPill tone="muted">{ts('saving')}</StatusPill>;
  if (!visible) return null;
  return (
    <StatusPill tone="ok" icon="check">
      {ts('autoSaved')}
    </StatusPill>
  );
}

export function HostSessionsSection({ host }: { host?: HostEntry }) {
  useLang();
  const { draft, loading, dirty, saving, lastAutoSavedAt, setDraft, saveImmediate, commitDraft, discardDraft } = useHostSettings();
  const guard = HostGuard({ host, loading: loading || !draft });
  if (guard || !draft || !host) return guard;

  const isWinHost = host.status.hello?.os?.toLowerCase().includes('win') ?? false;
  const autoResumeOff = draft.autoResume === false;
  const sessionAutoRename = draft.sessionAutoRename ?? true;
  const allowAiSessionRename = draft.allowAiSessionRename ?? true;
  const namingMode: WorktreeNamingMode =
    draft.worktreeNamingMode ?? (draft.worktreeAutoRename === false ? 'off' : 'mcp');
  const allowAiWorktreeRename = draft.allowAiWorktreeRename ?? draft.allowAiSessionRename ?? true;
  const hasCustomSessionPrompt = !!(draft.sessionNamingPrompt && draft.sessionNamingPrompt.trim());
  const hasCustomWorktreePrompt = !!(draft.worktreeNamingPrompt && draft.worktreeNamingPrompt.trim());

  return (
    <>
      <div className="ss-page">
        <SettingPageHeader
          title={ts('navSessions')}
          subtitle={ts('sessionsSubtitle', { host: host.config.name })}
          right={<AutoSaveBadge lastAt={lastAutoSavedAt} saving={saving} />}
        />

        <SettingSection title={ts('sectionProcess')} first>
          <SettingRow title={t('releaseAfterIdle')} desc={ts('releaseAfterIdleDesc')}>
            <select
              value={draft.idleReleaseMinutes ?? 30}
              onChange={(e) => {
                const v = Number(e.target.value);
                void saveImmediate((cur) => ({ ...cur, idleReleaseMinutes: v }));
              }}
            >
              {[10, 30, 60, 180, 0].map((m) => (
                <option key={m} value={m}>
                  {m === 0 ? t('never') : m < 60 ? t('min', { m }) : t('h', { v: m / 60 })}
                </option>
              ))}
            </select>
          </SettingRow>

          <SettingRow title={t('maxRunningToolProcesses')} desc={ts('maxProcessesDesc')}>
            <select
              value={draft.maxLiveProcesses ?? 5}
              onChange={(e) => {
                const v = Number(e.target.value);
                void saveImmediate((cur) => ({ ...cur, maxLiveProcesses: v }));
              }}
            >
              {[2, 3, 5, 8, 12, 0].map((n) => (
                <option key={n} value={n}>
                  {n === 0 ? t('unlimited') : t('text', { n })}
                </option>
              ))}
            </select>
          </SettingRow>

          <SettingRow
            title={ts('tmuxLabel')}
            desc={isWinHost ? ts('tmuxWindowsDesc') : ts('tmuxDesc')}
            disabled={isWinHost}
          >
            {isWinHost && <StatusPill>{ts('linuxMacOnly')}</StatusPill>}
            <Switch
              checked={!isWinHost && (draft.terminalTmux ?? true)}
              disabled={isWinHost}
              onChange={(v) => void saveImmediate((cur) => ({ ...cur, terminalTmux: v }))}
            />
          </SettingRow>
        </SettingSection>

        <SettingSection title={ts('sectionAutoResume')}>
          <SettingRow title={ts('autoResumeLabel')} desc={ts('autoResumeDesc')}>
            <Switch
              checked={draft.autoResume ?? true}
              onChange={(v) => void saveImmediate((cur) => ({ ...cur, autoResume: v }))}
            />
          </SettingRow>

          <SettingRow title={t('autoResumeMaxHits')} desc={t('autoResumeMaxHitsHint')} sub disabled={autoResumeOff}>
            <select
              disabled={autoResumeOff}
              value={draft.autoResumeMaxHits ?? 3}
              onChange={(e) => {
                const v = Number(e.target.value);
                void saveImmediate((cur) => ({ ...cur, autoResumeMaxHits: v }));
              }}
            >
              {[3, 5, 10, 0].map((n) => (
                <option key={n} value={n}>
                  {n === 0 ? t('unlimited') : t('autoResumeHitsCount', { n })}
                </option>
              ))}
            </select>
          </SettingRow>
        </SettingSection>

        <SettingSection title={ts('sectionSessionNaming')}>
          <SettingRow title={t('sessionAutoRename')} desc={t('sessionAutoRenameHint')}>
            <Switch
              checked={sessionAutoRename}
              onChange={(v) =>
                void saveImmediate((cur) => ({
                  ...cur,
                  sessionAutoRename: v,
                  ...(v && cur.allowAiSessionRename === false
                    ? {
                        allowAiSessionRename: true,
                        allowAiWorktreeRename: cur.allowAiWorktreeRename ?? allowAiWorktreeRename,
                      }
                    : {}),
                }))
              }
            />
          </SettingRow>

          <SettingRow
            title={t('allowAiSessionRename')}
            desc={
              <>
                <div>{t('allowAiSessionRenameHint')}</div>
                {sessionAutoRename && !allowAiSessionRename && (
                  <div style={{ color: 'var(--warn)', marginTop: 4 }}>{t('sessionNamingMcpDisabledHint')}</div>
                )}
              </>
            }
          >
            <Switch
              checked={allowAiSessionRename}
              onChange={(v) =>
                void saveImmediate((cur) => ({
                  ...cur,
                  allowAiSessionRename: v,
                  allowAiWorktreeRename: cur.allowAiWorktreeRename ?? allowAiWorktreeRename,
                }))
              }
            />
          </SettingRow>

          <SettingRow
            title={
              <>
                <span>{t('sessionNamingPrompt')}</span>
                <button
                  type="button"
                  className="btn ghost small"
                  onClick={() =>
                    setDraft((cur) => ({
                      ...cur,
                      sessionNamingPrompt: hasCustomSessionPrompt ? undefined : DEFAULT_SESSION_NAMING_PROMPT,
                    }))
                  }
                >
                  {hasCustomSessionPrompt ? t('namingPromptResetDefault') : t('namingPromptFillDefault')}
                </button>
              </>
            }
            desc={t('sessionNamingPromptHint')}
            stack
          >
            <textarea
              className="ss-ta"
              rows={3}
              maxLength={MAX_CUSTOM_NAMING_PROMPT_CHARS}
              value={draft.sessionNamingPrompt ?? ''}
              placeholder={DEFAULT_SESSION_NAMING_PROMPT}
              onChange={(e) =>
                setDraft((cur) => ({
                  ...cur,
                  sessionNamingPrompt: e.target.value ? e.target.value : undefined,
                }))
              }
            />
          </SettingRow>
        </SettingSection>

        <SettingSection title={ts('sectionWorktree')}>
          <SettingRow title={t('worktreeRoot')} desc={t('worktreeRootHint')}>
            <input
              className="ss-inp ss-inp-md mono"
              value={draft.worktreeRoot ?? ''}
              placeholder="~/.yi-console/worktrees"
              onChange={(e) => setDraft((cur) => ({ ...cur, worktreeRoot: e.target.value.trim() || undefined }))}
            />
          </SettingRow>

          <SettingRow title={t('worktreeCodenameStyle')} desc={t('worktreeCodenameStyleHint')}>
            <select
              value={draft.worktreeCodenameStyle ?? 'nature'}
              onChange={(e) => {
                const style = e.target.value as WorktreeCodenameStyle;
                void saveImmediate((cur) => ({ ...cur, worktreeCodenameStyle: style }));
              }}
            >
              <option value="nature">{t('codenameNature')}</option>
              <option value="city">{t('codenameCity')}</option>
              <option value="short-id">{t('codenameShortId')}</option>
            </select>
          </SettingRow>

          <SettingRow title={t('worktreeNamingMode')} desc={t('worktreeNamingModeHint')}>
            <select
              value={namingMode}
              onChange={(e) => {
                const mode = e.target.value as WorktreeNamingMode;
                void saveImmediate((cur) => ({
                  ...cur,
                  worktreeNamingMode: mode,
                  worktreeAutoRename: mode !== 'off',
                  ...(mode === 'mcp' && !allowAiWorktreeRename ? { allowAiWorktreeRename: true } : {}),
                }));
              }}
            >
              <option value="mcp">{t('namingModeMcp')}</option>
              <option value="background-cli">{t('namingModeBackgroundCli')}</option>
              <option value="off">{t('namingModeOff')}</option>
            </select>
          </SettingRow>

          <SettingRow
            title={t('allowAiWorktreeRename')}
            desc={
              <>
                <div>{t('allowAiWorktreeRenameHint')}</div>
                {namingMode === 'mcp' && !allowAiWorktreeRename && (
                  <div style={{ color: 'var(--warn)', marginTop: 4 }}>{t('worktreeNamingMcpDisabledHint')}</div>
                )}
              </>
            }
          >
            <Switch
              checked={allowAiWorktreeRename}
              onChange={(v) => void saveImmediate((cur) => ({ ...cur, allowAiWorktreeRename: v }))}
            />
          </SettingRow>

          <SettingRow
            title={
              <>
                <span>{t('worktreeNamingPrompt')}</span>
                <button
                  type="button"
                  className="btn ghost small"
                  onClick={() =>
                    setDraft((cur) => ({
                      ...cur,
                      worktreeNamingPrompt: hasCustomWorktreePrompt ? undefined : DEFAULT_WORKTREE_NAMING_PROMPT,
                    }))
                  }
                >
                  {hasCustomWorktreePrompt ? t('namingPromptResetDefault') : t('namingPromptFillDefault')}
                </button>
              </>
            }
            desc={t('worktreeNamingPromptHint')}
            stack
          >
            <textarea
              className="ss-ta"
              rows={4}
              maxLength={MAX_CUSTOM_NAMING_PROMPT_CHARS}
              value={draft.worktreeNamingPrompt ?? ''}
              placeholder={DEFAULT_WORKTREE_NAMING_PROMPT}
              onChange={(e) =>
                setDraft((cur) => ({
                  ...cur,
                  worktreeNamingPrompt: e.target.value ? e.target.value : undefined,
                }))
              }
            />
          </SettingRow>
        </SettingSection>
      </div>

      {dirty && (
        <DirtySaveBar
          busy={saving}
          saveLabel={t('save')}
          onDiscard={discardDraft}
          onSave={() => void commitDraft()}
        />
      )}
    </>
  );
}

export function HostAiSection({ host }: { host?: HostEntry }) {
  useLang();
  const { saved, draft, loading, dirty, saving, lastAutoSavedAt, setDraft, saveImmediate, commitDraft, discardDraft } = useHostSettings();
  const curHostId = host?.config.id ?? '';
  const { profiles: browserProfiles, defaultProfile: defaultBrowserProfile } = useBrowserProfiles(
    curHostId,
    host?.status.status === 'connected',
  );
  const [domainsText, setDomainsText] = useState(() => (draft?.browser?.allowedDomains ?? []).join('\n'));
  const hydratedHostRef = useRef<string | null>(draft ? curHostId : null);
  const [editingMcp, setEditingMcp] = useState<number | null>(null);

  useEffect(() => {
    if (!draft) {
      hydratedHostRef.current = null;
      setDomainsText('');
      return;
    }
    if (hydratedHostRef.current !== curHostId) {
      hydratedHostRef.current = curHostId;
      setDomainsText((draft.browser?.allowedDomains ?? []).join('\n'));
    }
  }, [curHostId, draft]);

  const guard = HostGuard({ host, loading: loading || !draft });
  if (guard || !draft || !host) return guard;

  const hostId = host.config.id;
  const isLocal = host.config.kind === 'local';
  const mem: MemorySettings = draft.memory ?? { enabled: true, writePolicy: 'direct' };
  const consoleMcp: ConsoleMcpSettings = draft.consoleMcp ?? {};
  const consoleAutoAll = !!consoleMcp.autoApproveHighImpact;
  const consoleDomains = new Set(consoleMcp.autonomousDomains ?? []);
  const browser: BrowserSettings = draft.browser ?? {};
  const denied = new Set(browser.deniedActions ?? []);
  const servers: McpServerConfig[] = draft.mcpServers ?? [];
  const acpAgents: McpAcpAgentRef[] = (() => {
    const byId = new Map<string, McpAcpAgentRef>();
    for (const a of host.status.hello?.acpAgents ?? []) {
      byId.set(a.id, {
        id: a.id,
        name: a.name,
        enabled: a.enabled,
        available: a.available,
        color: a.color,
      });
    }
    for (const a of host.status.hello?.agents ?? []) {
      if (!a.custom) continue;
      const slug = a.id.startsWith('acp:') ? a.id.slice(4) : a.id;
      const prev = byId.get(slug);
      byId.set(slug, {
        id: slug,
        name: a.displayName || prev?.name || slug,
        enabled: a.enabled,
        available: a.available,
        color: a.color ?? prev?.color,
        passMcpServers: a.capabilities.mcp,
      });
    }
    for (const a of draft.acpAgents ?? []) {
      const prev = byId.get(a.id);
      byId.set(a.id, {
        id: a.id,
        name: a.name,
        enabled: a.enabled,
        available: prev ? prev.available : undefined,
        color: a.color ?? prev?.color,
        passMcpServers: a.passMcpServers,
      });
    }
    return Array.from(byId.values());
  })();
  const supportsPerAcp = (host.status.hello?.protocol ?? 2) >= 2;

  const denyLabels: Record<(typeof DENIABLE)[number], string> = {
    eval: tb('catEval'),
    upload: tb('catUpload'),
    download: tb('catDownload'),
    network: tb('catNetwork'),
    storage: tb('catStorage'),
    fill: tb('catFill'),
    click: tb('catClick'),
    interact: tb('catInteract'),
  };

  const setMem = (patch: Partial<MemorySettings>) =>
    void saveImmediate((cur) => ({ ...cur, memory: { enabled: true, writePolicy: 'direct', ...(cur.memory ?? {}), ...patch } }));

  const setConsoleMcp = (patch: Partial<ConsoleMcpSettings>) =>
    void saveImmediate((cur) => ({ ...cur, consoleMcp: { ...(cur.consoleMcp ?? {}), ...patch } }));

  const toggleConsoleDomain = (domain: string, checked: boolean) => {
    void saveImmediate((cur) => {
      const next = new Set(cur.consoleMcp?.autonomousDomains ?? []);
      if (checked) next.add(domain);
      else next.delete(domain);
      return {
        ...cur,
        consoleMcp: {
          ...(cur.consoleMcp ?? {}),
          autonomousDomains: next.size ? [...next] : undefined,
        },
      };
    });
  };

  const setBrowserImmediate = (patch: Partial<BrowserSettings>) =>
    void saveImmediate((cur) => ({ ...cur, browser: { ...(cur.browser ?? {}), ...patch } }));

  const setBrowserDraft = (patch: Partial<BrowserSettings>) =>
    setDraft((cur) => ({ ...cur, browser: { ...(cur.browser ?? {}), ...patch } }));

  const updateMcp = (fn: (list: McpServerConfig[]) => McpServerConfig[]) =>
    void saveImmediate((cur) => ({ ...cur, mcpServers: fn(cur.mcpServers ?? []) }));

  return (
    <>
      <div className="ss-page">
        <SettingPageHeader
          title={ts('navAi')}
          subtitle={ts('aiSubtitle', { host: host.config.name })}
          right={<AutoSaveBadge lastAt={lastAutoSavedAt} saving={saving} />}
        />

        <SettingSection
          title={tm('settingsTitle')}
          icon="book"
          first
          right={
            <button type="button" className="btn small" onClick={() => navigate({ kind: 'memory', hostId })}>
              <Icon name="book" size={13} /> {tm('manageMemories')}
            </button>
          }
        >
          <SettingRow title={tm('settingsEnabled')} desc={tm('settingsDesc')}>
            <Switch checked={mem.enabled ?? true} onChange={(enabled) => setMem({ enabled })} />
          </SettingRow>
          <SettingRow
            title={tm('settingsPolicy')}
            desc={
              mem.writePolicy === 'confirm'
                ? tm('policyConfirm')
                : mem.writePolicy === 'readonly'
                  ? tm('policyReadonly')
                  : tm('policyDirect')
            }
            disabled={!(mem.enabled ?? true)}
          >
            <Segmented<string>
              value={mem.writePolicy || 'direct'}
              disabled={!(mem.enabled ?? true)}
              options={[
                ['direct', ts('memoryPolicyDirectShort')],
                ['confirm', ts('memoryPolicyConfirmShort')],
                ['readonly', ts('memoryPolicyReadonlyShort')],
              ]}
              onChange={(writePolicy) => setMem({ writePolicy })}
            />
          </SettingRow>
        </SettingSection>

        <SettingSection title={t('consoleMcpTitle')} icon="shield">
          <SettingRow title={t('consoleMcpAutoApprove')} desc={t('consoleMcpDesc')}>
            <Switch
              checked={consoleAutoAll}
              onChange={(v) => setConsoleMcp({ autoApproveHighImpact: v || undefined })}
            />
          </SettingRow>
          <SettingRow
            title={t('consoleMcpDomainSession')}
            desc={t('consoleMcpAutonomousDomains')}
            disabled={consoleAutoAll}
          >
            <Switch
              checked={consoleAutoAll || consoleDomains.has('session')}
              disabled={consoleAutoAll}
              onChange={(v) => toggleConsoleDomain('session', v)}
            />
          </SettingRow>
          <SettingRow
            title={t('consoleMcpDomainWorktree')}
            desc={t('consoleMcpAutoApproveHint')}
            disabled={consoleAutoAll}
          >
            <Switch
              checked={consoleAutoAll || consoleDomains.has('worktree')}
              disabled={consoleAutoAll}
              onChange={(v) => toggleConsoleDomain('worktree', v)}
            />
          </SettingRow>
        </SettingSection>

        <ExternalMcpSection host={host} />

        <SettingSection title={tb('settingsTitle')} icon="globe">
          <SettingRow title={tb('settingsPath')} desc={tb('settingsDesc')}>
            <input
              className="ss-inp ss-inp-md mono"
              value={browser.executablePath ?? ''}
              placeholder={tb('settingsPathPlaceholder')}
              onChange={(e) => setBrowserDraft({ executablePath: e.target.value.trim() || undefined })}
            />
          </SettingRow>
          <SettingRow
            title={
              <>
                <span>{tb('settingsProfilesLabel')}</span>
                {defaultBrowserProfile ? (
                  <StatusPill tone="info">{tb('settingsDefaultProfileBadge', { name: defaultBrowserProfile.name })}</StatusPill>
                ) : (
                  <span className="muted small">{tb('settingsProfilesNoneDefault')}</span>
                )}
              </>
            }
            desc={tb('settingsProfilesHint', { count: browserProfiles.length })}
          >
            <button type="button" className="btn small" onClick={() => openBrowserProfileModal(hostId)}>
              <Icon name="layers" size={13} /> {tbs('manageContainersTitle')}
            </button>
          </SettingRow>
          <SettingRow title={tb('settingsIgnoreCert')} desc={tb('settingsIgnoreCertHint')}>
            <Switch checked={!!browser.ignoreHttpsErrors} onChange={(v) => setBrowserImmediate({ ignoreHttpsErrors: v || undefined })} />
          </SettingRow>
          {isLocal && (
            <SettingRow title={tb('settingsHiDpi')} desc={tb('settingsHiDpiHint')}>
              <Switch checked={!!browser.hiDpi} onChange={(v) => setBrowserImmediate({ hiDpi: v || undefined })} />
            </SettingRow>
          )}
          <SettingRow title={tb('settingsDomains')} desc={tb('settingsDomainsHint')} stack>
            <textarea
              className="ss-ta mono"
              rows={3}
              value={domainsText}
              placeholder={DOMAINS_SAMPLE}
              onChange={(e) => {
                setDomainsText(e.target.value);
                const list = e.target.value
                  .split(/[\s,]+/)
                  .map((x) => x.trim())
                  .filter(Boolean);
                setBrowserDraft({ allowedDomains: list.length ? list : undefined });
              }}
            />
          </SettingRow>
          <SettingRow
            title={
              <>
                <span>{tb('settingsDenied')}</span>
                <span className="muted small">{ts('browserDeniedCount', { n: denied.size })}</span>
              </>
            }
            stack
          >
            <div className="ss-chips">
              {DENIABLE.map((c) => {
                const on = denied.has(c);
                return (
                  <button
                    key={c}
                    type="button"
                    aria-pressed={on}
                    className={`ss-chip ${on ? 'deny' : ''}`}
                    onClick={() => {
                      void saveImmediate((cur) => {
                        const next = new Set(cur.browser?.deniedActions ?? []);
                        if (next.has(c)) next.delete(c);
                        else next.add(c);
                        return {
                          ...cur,
                          browser: { ...(cur.browser ?? {}), deniedActions: next.size ? [...next] : undefined },
                        };
                      });
                    }}
                  >
                    {on && <Icon name="x" size={11} />}
                    {denyLabels[c]}
                  </button>
                );
              })}
            </div>
          </SettingRow>
        </SettingSection>

        <SettingSection
          title={tmcp('title')}
          icon="plug"
          right={
            <button type="button" className="btn primary small" onClick={() => setEditingMcp(-1)}>
              <Icon name="plus" size={13} /> {tmcp('add')}
            </button>
          }
        >
          {servers.length === 0 ? (
            <SettingRow title={tmcp('empty')} desc={tmcp('description')} />
          ) : (
            servers.map((server, idx) => (
              <SettingRow
                key={server.name || idx}
                title={
                  <>
                    <span>{server.name}</span>
                    <StatusPill>{server.transport === 'http' ? tmcp('http') : tmcp('stdio')}</StatusPill>
                    <AgentScopeSummary
                      scopes={effectiveMcpScopes(server)}
                      max={3}
                      allLabel={tmcp('allTools')}
                      resolveLabel={(scope) => mcpScopeLabel(scope, acpAgents, host.status.hello?.agents)}
                    />
                  </>
                }
                desc={
                  <span className="mono">
                    {server.transport === 'http' ? server.url : [server.command, ...server.args].filter(Boolean).join(' ')}
                  </span>
                }
              >
                <Switch
                  checked={server.enabled}
                  onChange={(enabled) =>
                    updateMcp((list) =>
                      list.map((s, i) => ((server.name ? s.name === server.name : i === idx) ? { ...s, enabled } : s)),
                    )
                  }
                />
                <button type="button" className="btn small" onClick={() => setEditingMcp(idx)}>
                  {tmcp('edit')}
                </button>
                <button
                  type="button"
                  className="icon-btn"
                  title={tmcp('remove')}
                  onClick={async () => {
                    if (await askConfirm({ title: tmcp('remove'), message: tmcp('removeQuestion', { name: server.name }), danger: true })) {
                      updateMcp((list) => list.filter((s, i) => !(server.name ? s.name === server.name : i === idx)));
                    }
                  }}
                >
                  <Icon name="trash" size={14} />
                </button>
              </SettingRow>
            ))
          )}
        </SettingSection>
      </div>

      {editingMcp !== null && (
        <McpEditorModal
          initial={editingMcp < 0 ? blankMcpServer() : servers[editingMcp]}
          agents={host.status.hello?.agents}
          tools={host.status.hello?.tools}
          acpAgents={acpAgents}
          supportsPerAcp={supportsPerAcp}
          close={() => setEditingMcp(null)}
          save={(server) => {
            const editIdx = editingMcp;
            const prevName = editIdx < 0 ? null : servers[editIdx]?.name;
            if (servers.some((s, i) => i !== editIdx && s.name === server.name)) throw new Error(tmcp('duplicate'));
            updateMcp((list) =>
              editIdx < 0
                ? [...list, server]
                : list.map((s, i) => ((prevName ? s.name === prevName : i === editIdx) ? server : s)),
            );
            setEditingMcp(null);
          }}
        />
      )}

      {dirty && (
        <DirtySaveBar
          busy={saving}
          saveLabel={t('save')}
          onDiscard={() => {
            discardDraft();
            setDomainsText((saved?.browser?.allowedDomains ?? []).join('\n'));
          }}
          onSave={async () => {
            const before = domainsText;
            const normalized = (draft.browser?.allowedDomains ?? []).join('\n');
            if (await commitDraft()) {
              setDomainsText((cur) => (cur === before ? normalized : cur));
            }
          }}
        />
      )}
    </>
  );
}

const PREVIEW_SAMPLES: Record<string, string> = {
  model: 'Claude Opus',
  context: '34% ctx',
  tokens: '42.8k',
  cost: '$0.18',
  lastTurn: '6.2s',
  branch: 'yi/settings *3',
  dirty: '*',
  changed: '3',
  ahead: '+1',
  behind: '',
  dir: 'yi-console',
  cwd: '~/yi-console',
  status: 'idle',
  tool: 'Claude Code',
  account: 'work',
  title: 'Settings redesign',
  quota: '28%',
  command: '',
};

function renderStatusPreview(v: StatusLineSettings): string {
  if (v.template.trim()) {
    return v.template.replace(/\{(\w+)\}/g, (_, k: string) => PREVIEW_SAMPLES[k] ?? '');
  }
  return v.items
    .map((id) => PREVIEW_SAMPLES[id])
    .filter(Boolean)
    .join(' · ');
}

export function HostSnippetsStatusSection({ host }: { host?: HostEntry }) {
  useLang();
  const { draft, loading, dirty, saving, lastAutoSavedAt, setDraft, saveImmediate, commitDraft, discardDraft } = useHostSettings();
  const [showSample, setShowSample] = useState(false);

  const guard = HostGuard({ host, loading: loading || !draft });
  if (guard || !draft || !host) return guard;

  const list: Snippet[] = draft.snippets ?? [];
  const sl: StatusLineSettings = draft.statusLine;

  const setSnippet = (i: number, p: Partial<Snippet>) =>
    setDraft((cur) => ({ ...cur, snippets: cur.snippets.map((x, j) => (j === i ? { ...x, ...p } : x)) }));

  const setSlImmediate = (patch: Partial<StatusLineSettings>) =>
    void saveImmediate((cur) => ({ ...cur, statusLine: { ...cur.statusLine, ...patch } }));

  const setSlDraft = (patch: Partial<StatusLineSettings>) =>
    setDraft((cur) => ({ ...cur, statusLine: { ...cur.statusLine, ...patch } }));

  const isFieldOn = (id: string) => sl.items.includes(id);
  const toggleField = (id: string) =>
    void saveImmediate((cur) => {
      const items = cur.statusLine.items;
      return {
        ...cur,
        statusLine: {
          ...cur.statusLine,
          items: items.includes(id) ? items.filter((x) => x !== id) : [...items, id],
        },
      };
    });

  const moveField = (id: string, d: -1 | 1) =>
    void saveImmediate((cur) => {
      const a = [...cur.statusLine.items];
      const i = a.indexOf(id);
      const j = i + d;
      if (i < 0 || j < 0 || j >= a.length) return cur;
      [a[i], a[j]] = [a[j], a[i]];
      return { ...cur, statusLine: { ...cur.statusLine, items: a } };
    });

  const statusFields = getStatusFields();
  const orderedFields = [
    ...sl.items.map((id) => statusFields.find((f) => f[0] === id)).filter(Boolean),
    ...statusFields.filter((f) => !sl.items.includes(f[0])),
  ] as [string, string, string][];

  const addExamples = () => {
    const examples: Snippet[] = [
      { name: 'review', text: t('exampleSnippetReview') },
      { name: 'test', text: t('exampleSnippetTest') },
      { name: 'explain', text: t('exampleSnippetExplain') },
    ];
    void saveImmediate((cur) => ({ ...cur, snippets: examples }));
  };

  return (
    <>
      <div className="ss-page">
        <SettingPageHeader
          title={ts('navSnippets')}
          subtitle={ts('snippetsSubtitle', { host: host.config.name })}
          right={<AutoSaveBadge lastAt={lastAutoSavedAt} saving={saving} />}
        />

        <SettingSection
          title={t('promptSnippets')}
          first
          right={
            <>
              {list.length === 0 && (
                <button type="button" className="btn small" onClick={addExamples}>
                  {t('startWithExamples')}
                </button>
              )}
              <button
                type="button"
                className="btn primary small"
                onClick={() => setDraft((cur) => ({ ...cur, snippets: [...cur.snippets, { name: '', text: '' }] }))}
              >
                <Icon name="plus" size={13} /> {t('addSnippet')}
              </button>
            </>
          }
        >
          {list.length === 0 ? (
            <SettingRow title={ts('snippetEmpty')} desc={t('savedCommandsForThisHost')} />
          ) : (
            list.map((x, i) => (
              <div key={i} className="ss-snip-item">
                <div className="row">
                  <input
                    className="ss-inp ss-inp-sm mono"
                    value={x.name}
                    placeholder={t('nameEGReview')}
                    onChange={(e) => setSnippet(i, { name: e.target.value.replace(/\s+/g, '-') })}
                  />
                  <span className="grow" />
                  <button
                    type="button"
                    className="icon-btn"
                    title={t('delete')}
                    onClick={() => setDraft((cur) => ({ ...cur, snippets: cur.snippets.filter((_, j) => j !== i) }))}
                  >
                    <Icon name="trash" size={14} />
                  </button>
                </div>
                <textarea
                  className="ss-ta"
                  rows={2}
                  value={x.text}
                  placeholder={t('snippetText')}
                  onChange={(e) => setSnippet(i, { text: e.target.value })}
                />
              </div>
            ))
          )}
          <div className="ss-card-foot">
            <span>{ts('snippetsCount', { n: list.length })}</span>
          </div>
        </SettingSection>

        <SettingSection title={t('sessionStatusLine')}>
          <div className="ss-sl-live">
            <span className="muted small">{ts('statusLinePreview')}</span>
            <div className="ss-sl-bar">{renderStatusPreview(sl) || '—'}</div>
          </div>

          <div style={{ padding: '10px 16px 0' }}>
            <div className="muted small">{ts('statusLineShowFields')}</div>
          </div>
          <div className="ss-sl-grid">
            {orderedFields.map(([id, name, desc]) => {
              const on = isFieldOn(id);
              return (
                <div key={id} className={`ss-sl-item ${on ? '' : 'off'}`}>
                  <button type="button" className="ss-sl-toggle" onClick={() => toggleField(id)}>
                    <span className={`ss-dot ${on ? 'ss-dot-ok' : ''}`} />
                    <strong className="small">{name}</strong>
                    <span className="muted small truncate">{desc}</span>
                  </button>
                  {on && (
                    <span className="ss-sl-ord">
                      <button type="button" title={t('moveUp')} disabled={sl.items[0] === id} onClick={() => moveField(id, -1)}>
                        <Icon name="up" size={12} />
                      </button>
                      <button
                        type="button"
                        title={t('moveDown')}
                        disabled={sl.items[sl.items.length - 1] === id}
                        onClick={() => moveField(id, 1)}
                      >
                        <Icon name="down" size={12} />
                      </button>
                    </span>
                  )}
                </div>
              );
            })}
          </div>

          <SettingRow
            title={t('customFormatOptionalReplacesThe')}
            desc={`${t('variables')}${TEMPLATE_VARS.map((k) => `{${k}}`).join(' ')}`}
          >
            <input
              className="ss-inp ss-inp-md mono"
              value={sl.template}
              placeholder="{model} · {branch}{dirty} · {context} · {cost}"
              onChange={(e) => setSlDraft({ template: e.target.value })}
            />
          </SettingRow>

          <SettingRow title={t('statusCommandOptional')} desc={t('runsInTheSessionDirectory')}>
            <input
              className="ss-inp ss-inp-md mono"
              value={sl.command}
              placeholder={t('eGYiConsoleStatusline')}
              onChange={(e) => setSlDraft({ command: e.target.value })}
            />
            <button type="button" className="btn small" onClick={() => setShowSample((s) => !s)}>
              <Icon name="code" size={13} /> {showSample ? t('hideSample') : ts('statusLineSampleBtn')}
            </button>
          </SettingRow>
          {showSample && (
            <div style={{ padding: '0 16px 12px' }}>
              <pre className="ss-tool-log">{sampleStatusLineCmd()}</pre>
            </div>
          )}

          <SettingRow title={t('whenNoCommandIsSet')}>
            <Switch checked={sl.useClaude} onChange={(useClaude) => setSlImmediate({ useClaude })} />
          </SettingRow>
        </SettingSection>
      </div>

      {dirty && (
        <DirtySaveBar
          busy={saving}
          saveLabel={t('save')}
          onDiscard={discardDraft}
          onSave={() => void commitDraft()}
        />
      )}
    </>
  );
}
