import { useEffect, useRef, useState } from 'react';
import { writeClipboard } from '../../clipboard';
import { getT, useLang } from '../../i18n';
import { errorToast, toast, type HostEntry } from '../../store';
import type { ExternalMcpPrincipal, ExternalMcpSettings, ExternalMcpTier } from '../../types';
import { Icon } from '../Icon';
import { askConfirm, askText } from '../Overlay';
import { Segmented, SettingRow, SettingSection, StatusPill, Switch } from './primitives';
import { useHostSettings } from './useHostSettings';

const t = getT('settingsView');

function parseRootsText(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map((x) => x.trim())
    .filter(Boolean);
}

export function ExternalMcpSection({ host }: { host: HostEntry }) {
  useLang();
  const { saved, draft, setDraft, saveImmediate } = useHostSettings();
  const curHostId = host.config.id;
  const draftRootsKey = (draft?.consoleMcp?.external?.allowedRoots ?? []).join('\n');
  const savedRootsKey = (saved?.consoleMcp?.external?.allowedRoots ?? []).join('\n');
  const [extRootsText, setExtRootsText] = useState(draftRootsKey);
  const hydratedHostRef = useRef<string | null>(draft ? curHostId : null);
  const prevSavedRootsRef = useRef(savedRootsKey);
  const textRef = useRef(extRootsText);
  textRef.current = extRootsText;

  useEffect(() => {
    const prevSaved = prevSavedRootsRef.current;
    prevSavedRootsRef.current = savedRootsKey;
    if (!draft) {
      hydratedHostRef.current = null;
      setExtRootsText('');
      return;
    }
    const hostChanged = hydratedHostRef.current !== curHostId;
    const savedChanged = savedRootsKey !== prevSaved;
    const draftDiverged = parseRootsText(textRef.current).join('\n') !== draftRootsKey;
    if (hostChanged || savedChanged || draftDiverged) {
      hydratedHostRef.current = curHostId;
      setExtRootsText(draftRootsKey);
    }
  }, [curHostId, draft, draftRootsKey, savedRootsKey]);

  if (!draft) return null;

  const extMcp: ExternalMcpSettings = draft.consoleMcp?.external ?? {};
  const extEnabled = extMcp.enabled ?? false;
  const extAllowUnregistered = extMcp.allowUnregisteredStdio ?? true;
  const extDefaultTier: ExternalMcpTier = extMcp.defaultTier ?? 'collaborator';
  const extMaxStdioTier: ExternalMcpTier = extMcp.maxStdioTier ?? 'collaborator';
  const extPrincipals: ExternalMcpPrincipal[] = extMcp.principals ?? [];

  const hostOs = host.status.hello?.os ?? '';
  const hostHome = host.status.hello?.home ?? '';
  const isWinHost = hostOs === 'windows';
  const daemonBinPath = isWinHost
    ? hostHome
      ? `${hostHome.replace(/[\\/]+$/, '')}\\.yi-console\\bin\\yi-agentd.exe`
      : '%USERPROFILE%\\.yi-console\\bin\\yi-agentd.exe'
    : hostHome
      ? `${hostHome.replace(/\/+$/, '')}/.yi-console/bin/yi-agentd`
      : '~/.yi-console/bin/yi-agentd';

  const tierOptions: readonly (readonly [ExternalMcpTier, string])[] = [
    ['readonly', t('extMcpTierReadonly')],
    ['collaborator', t('extMcpTierCollaborator')],
    ['developer', t('extMcpTierDeveloper')],
    ['operator', t('extMcpTierOperator')],
  ];

  const withExternalPatch = (cur: typeof draft, patch: Partial<ExternalMcpSettings>) => ({
    ...cur,
    consoleMcp: {
      ...(cur.consoleMcp ?? {}),
      external: {
        enabled: false,
        allowUnregisteredStdio: true,
        defaultTier: 'collaborator' as ExternalMcpTier,
        maxStdioTier: 'collaborator' as ExternalMcpTier,
        ...(cur.consoleMcp?.external ?? {}),
        ...patch,
      },
    },
  });

  const setExtImmediate = (patch: Partial<ExternalMcpSettings>) =>
    saveImmediate((cur) => withExternalPatch(cur, patch));

  const setExtDraft = (patch: Partial<ExternalMcpSettings>) =>
    setDraft((cur) => withExternalPatch(cur, patch));

  const updateExtPrincipals = (fn: (list: ExternalMcpPrincipal[]) => ExternalMcpPrincipal[]) =>
    saveImmediate((cur) =>
      withExternalPatch(cur, { principals: fn(cur.consoleMcp?.external?.principals ?? []) }),
    );

  const addExtPrincipal = async () => {
    const rawId = await askText({
      title: t('extMcpAddPrincipal'),
      label: t('extMcpPrincipalIdPrompt'),
      placeholder: 'cursor',
    });
    if (rawId === null) return;
    const id = rawId.trim().toLowerCase();
    if (!/^[a-z0-9_-]{1,64}$/.test(id)) {
      errorToast(t('extMcpPrincipalInvalid'));
      return;
    }
    if (extPrincipals.some((p) => p.id === id)) {
      errorToast(t('extMcpPrincipalExists', { id }));
      return;
    }
    const rawName = await askText({
      title: t('extMcpAddPrincipal'),
      label: t('extMcpPrincipalNamePrompt', { id }),
      placeholder: id,
    });
    if (rawName === null) return;
    void updateExtPrincipals((list) => [
      ...list,
      {
        id,
        name: rawName.trim() || undefined,
        enabled: true,
        maxTier: 'collaborator',
      },
    ]);
  };

  const copySnippet = async (kind: 'claude-code' | 'cursor' | 'claude-desktop' | 'codex') => {
    const bin = daemonBinPath;
    let label = '';
    let content = '';
    if (kind === 'claude-code') {
      label = t('extMcpCopyClaudeCode');
      content = `claude mcp add yi-console -- "${bin}" mcp --principal claude-code --client-name "Claude Code"`;
    } else if (kind === 'cursor') {
      label = t('extMcpCopyCursor');
      content = JSON.stringify(
        {
          mcpServers: {
            'yi-console': {
              command: bin,
              args: ['mcp', '--principal', 'cursor', '--client-name', 'Cursor'],
            },
          },
        },
        null,
        2,
      );
    } else if (kind === 'claude-desktop') {
      label = t('extMcpCopyClaudeDesktop');
      content = JSON.stringify(
        {
          mcpServers: {
            'yi-console': {
              command: bin,
              args: ['mcp', '--principal', 'claude-desktop', '--client-name', 'Claude Desktop'],
            },
          },
        },
        null,
        2,
      );
    } else {
      label = t('extMcpCopyCodex');
      const esc = bin.replace(/\\/g, '\\\\');
      content = `[mcp_servers.yi_console]\ncommand = "${esc}"\nargs = ["mcp", "--principal", "codex", "--client-name", "Codex"]`;
    }
    try {
      await writeClipboard(content);
      toast(t('extMcpCopied', { label }));
    } catch (e) {
      errorToast(e);
    }
  };

  return (
    <SettingSection
      title={t('extMcpTitle')}
      icon="plug"
      right={
        <button type="button" className="btn small" disabled={!extEnabled} onClick={() => void addExtPrincipal()}>
          <Icon name="plus" size={13} /> {t('extMcpAddPrincipal')}
        </button>
      }
    >
      <SettingRow title={t('extMcpEnable')} desc={t('extMcpDesc')}>
        <Switch checked={extEnabled} onChange={(enabled) => void setExtImmediate({ enabled })} />
      </SettingRow>
      <SettingRow title={t('extMcpUnregistered')} desc={t('extMcpUnregisteredHint')} disabled={!extEnabled}>
        <Switch
          checked={extAllowUnregistered}
          disabled={!extEnabled}
          onChange={(allowUnregisteredStdio) => void setExtImmediate({ allowUnregisteredStdio })}
        />
      </SettingRow>
      <SettingRow title={t('extMcpDefaultTier')} desc={t('extMcpTierHint')} disabled={!extEnabled}>
        <Segmented<ExternalMcpTier>
          value={extDefaultTier}
          disabled={!extEnabled}
          options={tierOptions}
          onChange={(defaultTier) => void setExtImmediate({ defaultTier })}
        />
      </SettingRow>
      <SettingRow title={t('extMcpMaxTier')} disabled={!extEnabled || !extAllowUnregistered}>
        <Segmented<ExternalMcpTier>
          value={extMaxStdioTier}
          disabled={!extEnabled || !extAllowUnregistered}
          options={tierOptions}
          onChange={(maxStdioTier) => void setExtImmediate({ maxStdioTier })}
        />
      </SettingRow>
      <SettingRow title={t('extMcpAllowedRoots')} desc={t('extMcpAllowedRootsHint')} disabled={!extEnabled} stack>
        <textarea
          className="ss-ta mono"
          rows={2}
          disabled={!extEnabled}
          value={extRootsText}
          placeholder={isWinHost ? 'D:\\projects' : t('extMcpAllowedRootsPlaceholder')}
          onChange={(e) => {
            setExtRootsText(e.target.value);
            setExtDraft({ allowedRoots: parseRootsText(e.target.value) });
          }}
        />
      </SettingRow>
      <SettingRow title={t('extMcpSnippets')} desc={t('extMcpSnippetsHint')} disabled={!extEnabled} stack>
        <div className="ss-chips">
          <button type="button" className="btn small" disabled={!extEnabled} onClick={() => void copySnippet('claude-code')}>
            <Icon name="copy" size={12} /> {t('extMcpCopyClaudeCode')}
          </button>
          <button type="button" className="btn small" disabled={!extEnabled} onClick={() => void copySnippet('cursor')}>
            <Icon name="copy" size={12} /> {t('extMcpCopyCursor')}
          </button>
          <button type="button" className="btn small" disabled={!extEnabled} onClick={() => void copySnippet('claude-desktop')}>
            <Icon name="copy" size={12} /> {t('extMcpCopyClaudeDesktop')}
          </button>
          <button type="button" className="btn small" disabled={!extEnabled} onClick={() => void copySnippet('codex')}>
            <Icon name="copy" size={12} /> {t('extMcpCopyCodex')}
          </button>
        </div>
      </SettingRow>
      {extPrincipals.length === 0 ? (
        <SettingRow title={t('extMcpPrincipals')} desc={t('extMcpPrincipalsEmpty')} disabled={!extEnabled} />
      ) : (
        extPrincipals.map((p) => (
          <SettingRow
            key={p.id}
            disabled={!extEnabled}
            title={
              <>
                <span>{p.name || p.id}</span>
                <StatusPill tone="info">{`ext:${p.id}`}</StatusPill>
              </>
            }
            desc={p.allowedRoots?.length ? <span className="mono">{p.allowedRoots.join(', ')}</span> : undefined}
          >
            <Segmented<ExternalMcpTier>
              value={p.maxTier ?? 'collaborator'}
              disabled={!extEnabled || !(p.enabled ?? true)}
              options={tierOptions}
              onChange={(maxTier) =>
                void updateExtPrincipals((list) => list.map((x) => (x.id === p.id ? { ...x, maxTier } : x)))
              }
            />
            <Switch
              checked={p.enabled ?? true}
              disabled={!extEnabled}
              onChange={(enabled) =>
                void updateExtPrincipals((list) => list.map((x) => (x.id === p.id ? { ...x, enabled } : x)))
              }
            />
            <button
              type="button"
              className="icon-btn"
              disabled={!extEnabled}
              title={t('extMcpRemovePrincipal')}
              onClick={async () => {
                if (
                  await askConfirm({
                    title: t('extMcpRemovePrincipal'),
                    message: t('extMcpRemovePrincipalQuestion', { id: p.id }),
                    danger: true,
                  })
                ) {
                  void updateExtPrincipals((list) => list.filter((x) => x.id !== p.id));
                }
              }}
            >
              <Icon name="trash" size={14} />
            </button>
          </SettingRow>
        ))
      )}
    </SettingSection>
  );
}
