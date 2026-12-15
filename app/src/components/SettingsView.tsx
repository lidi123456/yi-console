import { McpSettingsCard } from './McpSettingsCard';
import { openAccountManager } from './AccountManagerModal';
import { openBrowserProfileModal } from './BrowserProfileModal';
import { useEffect, useState } from 'react';
import { useBrowserProfiles } from '../browserProfiles';
import { getT } from '../i18n';
import {
  DEFAULT_SESSION_NAMING_PROMPT,
  DEFAULT_WORKTREE_NAMING_PROMPT,
  MAX_CUSTOM_NAMING_PROMPT_CHARS,
} from '../namingDefaults';
import { Icon } from './Icon';
import { errorToast, invalidateSnippets, navigate, redetectTools, toast, useStore } from '../store';
import { rpc } from '../transport';
import { TOOL_LABEL, type BrowserSettings, type ConsoleMcpSettings, type DaemonSettings, type MemorySettings, type Snippet, type StatusLineSettings, type ToolKind, type WorktreeCodenameStyle, type WorktreeNamingMode } from '../types';
import { DEFAULT_STATUS_LINE, getStatusFields, invalidateStatusLine, TEMPLATE_VARS } from './StatusLine';

const t = getT('settingsView');

export function SettingsView({ hostId }: { hostId: string }) {
  const host = useStore((s) => s.hosts.find((h) => h.config.id === hostId));
  const [s, setS] = useState<DaemonSettings | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    rpc<DaemonSettings>(hostId, 'settings.get')
      .then((v) => {
        // Include every field first (idle release, tmux, etc.), otherwise saving resets them to defaults
        const mergedOverrides = { ...(v.tools ?? {}), ...(v.agents ?? {}) };
        setS({
          ...v,
          tools: mergedOverrides,
          agents: { ...mergedOverrides },
          statusLine: { ...DEFAULT_STATUS_LINE, ...(v.statusLine ?? {}) },
          snippets: v.snippets ?? [],
        });
      })
      .catch(errorToast);
  }, [hostId]);

  if (!s) return <div className="page muted">{t('loading')}</div>;

  const setTool = (k: string, p: Partial<{ command: string; extraArgs: string[] }>) => {
    const nextEntry = {
      command: '',
      extraArgs: [],
      ...((s.agents?.[k] ?? s.tools[k]) as { command: string; extraArgs: string[] } | undefined),
      ...p,
    };
    const isEmpty = !nextEntry.command.trim() && nextEntry.extraArgs.length === 0;
    const nextTools = { ...s.tools };
    const nextAgents = { ...(s.agents ?? s.tools) };
    if (isEmpty) {
      delete nextTools[k];
      delete nextAgents[k];
    } else {
      nextTools[k] = nextEntry;
      nextAgents[k] = nextEntry;
    }
    setS({ ...s, tools: nextTools, agents: nextAgents });
  };

  const save = async () => {
    setSaving(true);
    try {
      // Drop empty tool/agent overrides from both synchronized maps
      const tools = Object.fromEntries(
        Object.entries(s.tools).filter(([, v]) => v.command.trim() || v.extraArgs.length),
      );
      const agents = Object.fromEntries(
        Object.entries(s.agents ?? s.tools).filter(([, v]) => v.command.trim() || v.extraArgs.length),
      );
      const snippets = s.snippets.filter((x) => x.name.trim() && x.text.trim()).map((x) => ({ name: x.name.trim(), text: x.text }));
      const saved = await rpc<DaemonSettings>(hostId, 'settings.set', { ...s, tools, agents, snippets });
      // Explicitly replace tools & agents from response so cleared overrides cannot survive via `{ ...s, ...saved }`
      const savedTools = saved.tools ?? {};
      const savedAgents = saved.agents ?? savedTools;
      const mergedSavedOverrides = { ...savedTools, ...savedAgents };
      setS({ ...s, ...saved, tools: mergedSavedOverrides, agents: { ...mergedSavedOverrides } });
      invalidateSnippets(hostId);
      await redetectTools(hostId);
      invalidateStatusLine(hostId);
      toast(t('saved'));
    } catch (e) {
      errorToast(e);
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="page">
      <div className="page-head">
        <h2>{host?.config.name} · {t('settings')}</h2>
        <button className="btn primary" disabled={saving} onClick={save}>
          {t('save')}
        </button>
      </div>
      <div className="card">
        <div className="card-title">{t('sessionProcesses')}</div>
        <p className="muted small">
          {t('aSessionKeepsATool')}
        </p>
        <div className="form">
          <label>
            {t('releaseAfterIdle')}
            <select
              value={s.idleReleaseMinutes ?? 30}
              onChange={(e) => setS({ ...s, idleReleaseMinutes: Number(e.target.value) })}
            >
              {[10, 30, 60, 180, 0].map((m) => (
                <option key={m} value={m}>
                  {m === 0 ? t('never') : m < 60 ? t('min', { m }) : t('h', { v: m / 60 })}
                </option>
              ))}
            </select>
          </label>
          <label>
            {t('maxRunningToolProcesses')}
            <select
              value={s.maxLiveProcesses ?? 5}
              onChange={(e) => setS({ ...s, maxLiveProcesses: Number(e.target.value) })}
            >
              {[2, 3, 5, 8, 12, 0].map((n) => (
                <option key={n} value={n}>
                  {n === 0 ? t('unlimited') : t('text', { n })}
                </option>
              ))}
            </select>
          </label>
          <label className="check">
            <input
              type="checkbox"
              checked={s.terminalTmux ?? true}
              onChange={(e) => setS({ ...s, terminalTmux: e.target.checked })}
            />
            {t('runTerminalSessionsInTmux')}
          </label>
          <label className="check">
            <input
              type="checkbox"
              checked={s.autoResume ?? true}
              onChange={(e) => setS({ ...s, autoResume: e.target.checked })}
            />
            {t('continueAfterUsageLimitsWhen')}
          </label>
          <label className={s.autoResume === false ? 'muted' : undefined}>
            {t('autoResumeMaxHits')}
            <select
              disabled={s.autoResume === false}
              value={s.autoResumeMaxHits ?? 3}
              onChange={(e) => setS({ ...s, autoResumeMaxHits: Number(e.target.value) })}
            >
              {[3, 5, 10, 0].map((n) => (
                <option key={n} value={n}>
                  {n === 0 ? t('unlimited') : t('autoResumeHitsCount', { n })}
                </option>
              ))}
            </select>
          </label>
          <p className="muted small">{t('autoResumeMaxHitsHint')}</p>
          <label>
            {t('worktreeRoot')}
            <input
              value={s.worktreeRoot ?? ''}
              placeholder="~/.yi-console/worktrees"
              onChange={(e) => setS({ ...s, worktreeRoot: e.target.value.trim() || undefined })}
            />
          </label>
          <p className="muted small">{t('worktreeRootHint')}</p>
          {(() => {
            const sessionAutoRename = s.sessionAutoRename ?? true;
            const allowAiSessionRename = s.allowAiSessionRename ?? true;
            const namingMode: WorktreeNamingMode =
              s.worktreeNamingMode ?? (s.worktreeAutoRename === false ? 'off' : 'mcp');
            const allowAiWorktreeRename = s.allowAiWorktreeRename ?? s.allowAiSessionRename ?? true;
            return (
              <>
                <label className="check">
                  <input
                    type="checkbox"
                    checked={sessionAutoRename}
                    onChange={(e) =>
                      setS({
                        ...s,
                        sessionAutoRename: e.target.checked,
                        ...(e.target.checked && s.allowAiSessionRename === false
                          ? {
                              allowAiSessionRename: true,
                              allowAiWorktreeRename: s.allowAiWorktreeRename ?? allowAiWorktreeRename,
                            }
                          : {}),
                      })
                    }
                  />
                  {t('sessionAutoRename')}
                </label>
                <p className="muted small">{t('sessionAutoRenameHint')}</p>
                <label className="check">
                  <input
                    type="checkbox"
                    checked={allowAiSessionRename}
                    onChange={(e) =>
                      setS({
                        ...s,
                        allowAiSessionRename: e.target.checked,
                        allowAiWorktreeRename: s.allowAiWorktreeRename ?? allowAiWorktreeRename,
                      })
                    }
                  />
                  {t('allowAiSessionRename')}
                </label>
                <p className="muted small">{t('allowAiSessionRenameHint')}</p>
                {sessionAutoRename && !allowAiSessionRename && (
                  <p className="small" style={{ color: 'var(--warn)' }}>
                    {t('sessionNamingMcpDisabledHint')}
                  </p>
                )}
                <label>
                  {t('sessionNamingPrompt')}
                  <textarea
                    rows={3}
                    maxLength={MAX_CUSTOM_NAMING_PROMPT_CHARS}
                    value={s.sessionNamingPrompt ?? ''}
                    placeholder={DEFAULT_SESSION_NAMING_PROMPT}
                    onChange={(e) => setS({ ...s, sessionNamingPrompt: e.target.value ? e.target.value : undefined })}
                  />
                </label>
                <p className="muted small">{t('sessionNamingPromptHint')}</p>
                <label>
                  {t('worktreeCodenameStyle')}
                  <select
                    value={s.worktreeCodenameStyle ?? 'nature'}
                    onChange={(e) => setS({ ...s, worktreeCodenameStyle: e.target.value as WorktreeCodenameStyle })}
                  >
                    <option value="nature">{t('codenameNature')}</option>
                    <option value="city">{t('codenameCity')}</option>
                    <option value="short-id">{t('codenameShortId')}</option>
                  </select>
                </label>
                <p className="muted small">{t('worktreeCodenameStyleHint')}</p>
                <label>
                  {t('worktreeNamingMode')}
                  <select
                    value={namingMode}
                    onChange={(e) => {
                      const mode = e.target.value as WorktreeNamingMode;
                      setS({
                        ...s,
                        worktreeNamingMode: mode,
                        worktreeAutoRename: mode !== 'off',
                        ...(mode === 'mcp' && !allowAiWorktreeRename ? { allowAiWorktreeRename: true } : {}),
                      });
                    }}
                  >
                    <option value="mcp">{t('namingModeMcp')}</option>
                    <option value="background-cli">{t('namingModeBackgroundCli')}</option>
                    <option value="off">{t('namingModeOff')}</option>
                  </select>
                </label>
                <p className="muted small">{t('worktreeNamingModeHint')}</p>
                <label className="check">
                  <input
                    type="checkbox"
                    checked={allowAiWorktreeRename}
                    onChange={(e) => setS({ ...s, allowAiWorktreeRename: e.target.checked })}
                  />
                  {t('allowAiWorktreeRename')}
                </label>
                <p className="muted small">{t('allowAiWorktreeRenameHint')}</p>
                {namingMode === 'mcp' && !allowAiWorktreeRename && (
                  <p className="small" style={{ color: 'var(--warn)' }}>
                    {t('worktreeNamingMcpDisabledHint')}
                  </p>
                )}
                <label>
                  {t('worktreeNamingPrompt')}
                  <textarea
                    rows={4}
                    maxLength={MAX_CUSTOM_NAMING_PROMPT_CHARS}
                    value={s.worktreeNamingPrompt ?? ''}
                    placeholder={DEFAULT_WORKTREE_NAMING_PROMPT}
                    onChange={(e) => setS({ ...s, worktreeNamingPrompt: e.target.value ? e.target.value : undefined })}
                  />
                </label>
                <p className="muted small">{t('worktreeNamingPromptHint')}</p>
              </>
            );
          })()}
        </div>
      </div>
      <div className="card">
        <div className="card-title">{t('toolAccounts')}</div>
        <p className="muted small">{t('toolAccountsDesc')}</p>
        <div className="settings-acc-list">
          {(() => {
            const helloAgents = host?.status.hello?.agents;
            const rows = helloAgents?.length
              ? helloAgents
                  .filter((a) => a.capabilities.authMode !== 'none')
                  .map((a) => ({
                    id: a.id as ToolKind,
                    label: a.displayName,
                    available: a.available,
                    activeAccountLabel: a.activeAccountLabel,
                    accountCount: a.accountCount,
                  }))
              : (['claude', 'codex', 'cursor', 'kiro', 'qoder', 'codebuddy', 'antigravity', 'opencode', 'pi'] as ToolKind[]).map((k) => {
                  const detected = host?.status.hello?.tools.find((x) => x.kind === k);
                  return {
                    id: k,
                    label: TOOL_LABEL[k],
                    available: detected?.available,
                    activeAccountLabel: detected?.activeAccountLabel,
                    accountCount: detected?.accountCount,
                  };
                });
            return rows.map((row) => (
              <div key={row.id} className="settings-acc-row">
                <div className="grow">
                  <div className="row" style={{ gap: 6, flexWrap: 'wrap' }}>
                    <strong className="small">{row.label}</strong>
                    {!row.available && <span className="muted small">({t('notFound')})</span>}
                    {row.activeAccountLabel && (
                      <span className="acc-badge acc-badge-accent">{row.activeAccountLabel}</span>
                    )}
                  </div>
                  <div className="muted small">
                    {row.accountCount
                      ? t('configuredAccounts', { n: row.accountCount })
                      : t('noConfiguredAccounts')}
                  </div>
                </div>
                <button className="btn small" onClick={() => openAccountManager({ hostId, tool: row.id })}>
                  <Icon name="key" size={14} /> {t('manageAccounts')}
                </button>
              </div>
            ));
          })()}
        </div>
      </div>
      <BrowserCard
        hostId={hostId}
        connected={host?.status.status === 'connected'}
        v={s.browser ?? {}}
        local={hostId === 'local'}
        onChange={(browser) => setS({ ...s, browser })}
      />
      <MemoryCard hostId={hostId} v={s.memory ?? { enabled: true, writePolicy: 'direct' }} onChange={(memory) => setS({ ...s, memory })} />
      <ConsoleMcpCard v={s.consoleMcp ?? {}} onChange={(consoleMcp) => setS({ ...s, consoleMcp })} />
      <McpSettingsCard
        servers={s.mcpServers ?? []}
        agents={host?.status.hello?.agents}
        acpAgents={s.acpAgents ?? host?.status.hello?.acpAgents}
        supportsPerAcp={(host?.status.hello?.protocol ?? 2) >= 2}
        onChange={(mcpServers) => setS({ ...s, mcpServers })}
      />
      <SnippetsCard list={s.snippets} onChange={(snippets) => setS({ ...s, snippets })} />
      <StatusLineCard v={s.statusLine} onChange={(statusLine) => setS({ ...s, statusLine })} />
      <div className="card">
        <div className="card-title">{t('toolPaths')}</div>
        <p className="muted small">{t('lookedUpOnPathAnd')}</p>
        <div className="form">
          {(() => {
            const helloAgents = host?.status.hello?.agents;
            const pathRows = [
              ...(helloAgents?.length
                ? helloAgents
                    .filter((a) => !a.custom)
                    .map((a) => ({ id: a.id, label: a.displayName, path: a.path }))
                : (['claude', 'codex', 'cursor', 'kiro', 'qoder', 'codebuddy', 'antigravity', 'opencode', 'pi'] as ToolKind[]).map((k) => ({
                    id: k,
                    label: TOOL_LABEL[k],
                    path: host?.status.hello?.tools.find((t) => t.kind === k)?.path,
                  }))),
              {
                id: 'shell',
                label: TOOL_LABEL.shell,
                path: host?.status.hello?.tools.find((t) => t.kind === 'shell')?.path,
              },
            ];
            return pathRows.map((row) => {
              const cur = s.agents?.[row.id] ?? s.tools[row.id];
              return (
                <label key={row.id}>
                  {row.label}
                  <input
                    value={cur?.command ?? ''}
                    onChange={(e) => setTool(row.id, { command: e.target.value })}
                    placeholder={row.path ?? t('notFound')}
                  />
                  <input
                    value={(cur?.extraArgs ?? []).join(' ')}
                    onChange={(e) => setTool(row.id, { extraArgs: e.target.value.split(' ').filter(Boolean) })}
                    placeholder={t('extraArgsSpaceSeparatedOptional')}
                  />
                </label>
              );
            });
          })()}
        </div>
      </div>
    </div>
  );
}

function sampleStatusLineCmd() {
  return `#!/bin/sh
# ${t('sampleStatusLineComment')}
input=$(cat)
model=$(echo "$input" | jq -r '.model.display_name')
dir=$(echo "$input" | jq -r '.workspace.current_dir')
printf '\\033[36m%s\\033[0m in %s' "$model" "\${dir##*/}"`;
}

const DOMAINS_SAMPLE = ['example.com', '*.example.com', 'localhost'].join('\n');

/** Categories the host can always refuse (`deniedActions`), the risky ones first */
const DENIABLE = ['eval', 'upload', 'download', 'network', 'storage', 'fill', 'click', 'interact'] as const;

/** Host governance settings for the unified `yi_console` MCP gateway */
function ConsoleMcpCard({ v, onChange }: { v: ConsoleMcpSettings; onChange: (v: ConsoleMcpSettings) => void }) {
  const autoAll = !!v.autoApproveHighImpact;
  const domains = new Set(v.autonomousDomains ?? []);
  const toggleDomain = (domain: string, checked: boolean) => {
    const next = new Set(domains);
    if (checked) next.add(domain);
    else next.delete(domain);
    onChange({
      ...v,
      autonomousDomains: next.size ? [...next] : undefined,
    });
  };
  return (
    <div className="card">
      <div className="card-title">{t('consoleMcpTitle')}</div>
      <p className="muted small">{t('consoleMcpDesc')}</p>
      <div className="form">
        <label className="check">
          <input
            type="checkbox"
            checked={autoAll}
            onChange={(e) => onChange({ ...v, autoApproveHighImpact: e.target.checked || undefined })}
          />
          {t('consoleMcpAutoApprove')}
        </label>
        <p className="muted small">{t('consoleMcpAutoApproveHint')}</p>
        <div className="small">{t('consoleMcpAutonomousDomains')}</div>
        <label className="check">
          <input
            type="checkbox"
            disabled={autoAll}
            checked={autoAll || domains.has('session')}
            onChange={(e) => toggleDomain('session', e.target.checked)}
          />
          {t('consoleMcpDomainSession')}
        </label>
        <label className="check">
          <input
            type="checkbox"
            disabled={autoAll}
            checked={autoAll || domains.has('worktree')}
            onChange={(e) => toggleDomain('worktree', e.target.checked)}
          />
          {t('consoleMcpDomainWorktree')}
        </label>
      </div>
    </div>
  );
}

/** Host settings of personal long-term memory (`yi_memory`) */
function MemoryCard({ hostId, v, onChange }: { hostId: string; v: MemorySettings; onChange: (v: MemorySettings) => void }) {
  const m = getT('memory');
  return (
    <div className="card">
      <div className="row" style={{ justifyContent: 'space-between', alignItems: 'center', marginBottom: 4 }}>
        <div className="card-title" style={{ marginBottom: 0 }}>{m('settingsTitle')}</div>
        <button type="button" className="btn small" onClick={() => navigate({ kind: 'memory', hostId })}>
          <Icon name="book" size={14} /> {m('manageMemories')}
        </button>
      </div>
      <p className="muted small">{m('settingsDesc')}</p>
      <div className="form">
        <label className="check">
          <input
            type="checkbox"
            checked={v.enabled ?? true}
            onChange={(e) => onChange({ ...v, enabled: e.target.checked })}
          />
          {m('settingsEnabled')}
        </label>
        <label>
          {m('settingsPolicy')}
          <select
            value={v.writePolicy || 'direct'}
            disabled={!(v.enabled ?? true)}
            onChange={(e) => onChange({ ...v, writePolicy: e.target.value })}
          >
            <option value="direct">{m('policyDirect')}</option>
            <option value="confirm">{m('policyConfirm')}</option>
            <option value="readonly">{m('policyReadonly')}</option>
          </select>
        </label>
      </div>
    </div>
  );
}

/** Host settings of the AI browser (`yi_browser`) */
function BrowserCard({
  hostId,
  connected,
  v,
  local,
  onChange,
}: {
  hostId: string;
  connected: boolean;
  v: BrowserSettings;
  local: boolean;
  onChange: (v: BrowserSettings) => void;
}) {
  const b = getT('browserUse');
  const tbs = getT('browserSession');
  const { profiles, defaultProfile } = useBrowserProfiles(hostId, connected);
  const denied = new Set(v.deniedActions ?? []);
  const [domains, setDomains] = useState((v.allowedDomains ?? []).join('\n'));
  const label: Record<(typeof DENIABLE)[number], string> = {
    eval: b('catEval'),
    upload: b('catUpload'),
    download: b('catDownload'),
    network: b('catNetwork'),
    storage: b('catStorage'),
    fill: b('catFill'),
    click: b('catClick'),
    interact: b('catInteract'),
  };
  return (
    <div className="card">
      <div className="card-title">{b('settingsTitle')}</div>
      <p className="muted small">{b('settingsDesc')}</p>
      <div className="form">
        <label>
          {b('settingsPath')}
          <input
            value={v.executablePath ?? ''}
            placeholder={b('settingsPathPlaceholder')}
            onChange={(e) => onChange({ ...v, executablePath: e.target.value.trim() || undefined })}
          />
        </label>
        <div className="settings-acc-row">
          <div className="grow">
            <div className="row" style={{ gap: 6, flexWrap: 'wrap' }}>
              <strong className="small">{b('settingsProfilesLabel')}</strong>
              {defaultProfile ? (
                <span className="acc-badge acc-badge-accent">
                  {b('settingsDefaultProfileBadge', { name: defaultProfile.name })}
                </span>
              ) : (
                <span className="muted small">{b('settingsProfilesNoneDefault')}</span>
              )}
            </div>
            <div className="muted small">{b('settingsProfilesHint', { count: profiles.length })}</div>
          </div>
          <button type="button" className="btn small" onClick={() => openBrowserProfileModal(hostId)}>
            <Icon name="layers" size={14} /> {tbs('manageContainersTitle')}
          </button>
        </div>
        <label className="check">
          <input type="checkbox" checked={!!v.ignoreHttpsErrors} onChange={(e) => onChange({ ...v, ignoreHttpsErrors: e.target.checked || undefined })} />
          {b('settingsIgnoreCert')}
        </label>
        <p className="muted small">{b('settingsIgnoreCertHint')}</p>
        {local && (
          <>
            <label className="check">
              <input type="checkbox" checked={!!v.hiDpi} onChange={(e) => onChange({ ...v, hiDpi: e.target.checked || undefined })} />
              {b('settingsHiDpi')}
            </label>
            <p className="muted small">{b('settingsHiDpiHint')}</p>
          </>
        )}
        <label>
          {b('settingsDomains')}
          <textarea
            rows={3}
            value={domains}
            placeholder={DOMAINS_SAMPLE}
            onChange={(e) => {
              setDomains(e.target.value);
              const list = e.target.value.split(/[\s,]+/).map((x) => x.trim()).filter(Boolean);
              onChange({ ...v, allowedDomains: list.length ? list : undefined });
            }}
          />
        </label>
        <p className="muted small">{b('settingsDomainsHint')}</p>
        <div className="small">{b('settingsDenied')}</div>
        <div className="row" style={{ gap: 12, flexWrap: 'wrap' }}>
          {DENIABLE.map((c) => (
            <label key={c} className="check">
              <input
                type="checkbox"
                checked={denied.has(c)}
                onChange={(e) => {
                  const next = new Set(denied);
                  if (e.target.checked) next.add(c);
                  else next.delete(c);
                  onChange({ ...v, deniedActions: next.size ? [...next] : undefined });
                }}
              />
              {label[c]}
            </label>
          ))}
        </div>
      </div>
    </div>
  );
}

function StatusLineCard({ v, onChange }: { v: StatusLineSettings; onChange: (v: StatusLineSettings) => void }) {
  const [sample, setSample] = useState(false);
  const on = (id: string) => v.items.includes(id);
  const toggle = (id: string) =>
    onChange({ ...v, items: on(id) ? v.items.filter((x) => x !== id) : [...v.items, id] });
  const move = (id: string, d: -1 | 1) => {
    const a = [...v.items];
    const i = a.indexOf(id);
    const j = i + d;
    if (i < 0 || j < 0 || j >= a.length) return;
    [a[i], a[j]] = [a[j], a[i]];
    onChange({ ...v, items: a });
  };
  // Selected fields first in order, unselected ones after
  const statusFields = getStatusFields();
  const fields = [
    ...v.items.map((id) => statusFields.find((f) => f[0] === id)).filter(Boolean),
    ...statusFields.filter((f) => !v.items.includes(f[0])),
  ] as [string, string, string][];
  return (
    <div className="card">
      <div className="card-title">{t('sessionStatusLine')}</div>
      <p className="muted small">
        {t('shownUnderTheSessionInput')}
      </p>
      <div className="field">
        <span>{t('builtInFieldsCheckAnd')}</span>
        <div className="sl-fields">
          {fields.map(([id, name, desc]) => (
            <div key={id} className={`sl-field ${on(id) ? 'on' : ''}`}>
              <label className="check">
                <input type="checkbox" checked={on(id)} onChange={() => toggle(id)} />
                <span>{name}</span>
                <span className="muted small">{desc}</span>
              </label>
              {on(id) && (
                <span className="sl-move">
                  <button className="icon-btn" title={t('moveUp')} onClick={() => move(id, -1)} disabled={v.items[0] === id}>
                    ↑
                  </button>
                  <button className="icon-btn" title={t('moveDown')} onClick={() => move(id, 1)} disabled={v.items[v.items.length - 1] === id}>
                    ↓
                  </button>
                </span>
              )}
            </div>
          ))}
        </div>
      </div>
      <div className="form">
        <label>
          {t('customFormatOptionalReplacesThe')}
          <input
            value={v.template}
            onChange={(e) => onChange({ ...v, template: e.target.value })}
            placeholder="{model} · {branch}{dirty} · {context} · {cost}"
          />
          <span className="muted small">{t('variables')}{TEMPLATE_VARS.map((k) => `{${k}}`).join(' ')}</span>
        </label>
        <label>
          {t('statusCommandOptional')}
          <input
            className="mono"
            value={v.command}
            onChange={(e) => onChange({ ...v, command: e.target.value })}
            placeholder={t('eGYiConsoleStatusline')}
          />
          <span className="muted small">
            {t('runsInTheSessionDirectory')}
            <button className="link-btn small" onClick={() => setSample(!sample)}>
              {sample ? t('hideSample') : t('showSampleScript')}
            </button>
          </span>
          {sample && <pre className="sl-sample mono small">{sampleStatusLineCmd()}</pre>}
        </label>
        <label className="check">
          <input type="checkbox" checked={v.useClaude} onChange={(e) => onChange({ ...v, useClaude: e.target.checked })} />
          {t('whenNoCommandIsSet')}
        </label>
      </div>
    </div>
  );
}

function SnippetsCard({ list, onChange }: { list: Snippet[]; onChange: (v: Snippet[]) => void }) {
  const set = (i: number, p: Partial<Snippet>) => onChange(list.map((x, j) => (j === i ? { ...x, ...p } : x)));
  return (
    <div className="card">
      <div className="card-title">{t('promptSnippets')}</div>
      <p className="muted small">
        {t('savedCommandsForThisHost')}
      </p>
      {list.map((x, i) => (
        <div key={i} className="snippet-row">
          <div className="row">
            <input value={x.name} placeholder={t('nameEGReview')} onChange={(e) => set(i, { name: e.target.value.replace(/\s+/g, '-') })} />
            <button className="icon-btn" title={t('delete')} onClick={() => onChange(list.filter((_, j) => j !== i))}>
              <Icon name="trash" size={15} />
            </button>
          </div>
          <textarea rows={3} value={x.text} placeholder={t('snippetText')} onChange={(e) => set(i, { text: e.target.value })} />
        </div>
      ))}
      <div className="row">
        <button className="btn small" onClick={() => onChange([...list, { name: '', text: '' }])}>
          <Icon name="plus" size={14} /> {t('addSnippet')}
        </button>
        {list.length === 0 && (
          <button
            className="btn small"
            onClick={() =>
              onChange([
                { name: 'review', text: t('exampleSnippetReview') },
                { name: 'test', text: t('exampleSnippetTest') },
                { name: 'explain', text: t('exampleSnippetExplain') },
              ])
            }
          >
            {t('startWithExamples')}
          </button>
        )}
      </div>
    </div>
  );
}
