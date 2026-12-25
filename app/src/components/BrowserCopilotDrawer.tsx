import { useMemo, useState } from 'react';
import { getAgentMru, queryAgentCatalog, recordAgentUse, resolveHostAgentCatalog } from '../agentCatalog';
import { canUseNativeBrowser } from '../browserEngine';
import { getT, useLang } from '../i18n';
import { getSideChatNotesClientMcp, isNotesMcpDisabled } from '../notes';
import { errorToast, useStore } from '../store';
import { rpc } from '../transport';
import { resolveSessionBadge, splitAgentId, type AgentId, type SessionInfo } from '../types';
import { AgentPicker } from './AgentPicker';
import { Icon, ToolBadge } from './Icon';
import { NATIVE_WEB } from './NativeWeb';
import { openMenu } from './Overlay';
import { SideChatPane } from './SideChatTab';

const t = getT('browserSession');
const tap = getT('agentPicker');

export function BrowserCopilotDrawer({
  hostId,
  sessionId,
  info,
  isLocalHost,
  effectiveEngine,
  connected,
  switching,
  selectedSideId,
  onSelectSide,
  onSwitchToCdp,
}: {
  hostId: string;
  sessionId: string;
  info: SessionInfo;
  isLocalHost: boolean;
  effectiveEngine: 'native' | 'cdp';
  connected: boolean;
  switching: boolean;
  selectedSideId: string | null;
  onSelectSide: (id: string | null) => void;
  onSwitchToCdp: () => Promise<void>;
}) {
  useLang();
  const canUseNative = canUseNativeBrowser(NATIVE_WEB, isLocalHost);
  const sessions = useStore((s) => s.sessions[hostId]);
  const hostHello = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello);
  const [creating, setCreating] = useState(false);

  const copilotChats = (sessions ?? [])
    .filter((s) => s.parentId === sessionId && s.sideChat)
    .sort((a, b) => a.createdAt - b.createdAt);
  const activeIdx = copilotChats.findIndex((s) => s.id === selectedSideId);
  const resolvedIdx = activeIdx >= 0 ? activeIdx : copilotChats.length - 1;
  const active = resolvedIdx >= 0 ? copilotChats[resolvedIdx] : null;
  const copilotLabel = (c: SessionInfo, idx: number) => c.title?.trim() || t('copilotDefaultTitle', { n: idx + 1 });
  const availableAgents = useMemo(
    () =>
      queryAgentCatalog(resolveHostAgentCatalog(hostHello), {
        requireAvailable: true,
        requireEnabled: true,
        requireStructured: true,
        requireMcp: true,
        category: 'ai',
      }).flat,
    [hostHello],
  );

  const primaryAgent = useMemo(() => {
    if (!availableAgents.length) return null;
    const byId = new Map(availableAgents.map((a) => [a.id, a]));
    for (const id of getAgentMru()) {
      const hit = byId.get(id);
      if (hit) return hit;
    }
    return availableAgents[0];
  }, [availableAgents]);

  const createCopilot = async (agentId: AgentId) => {
    if (creating || !connected) return;
    setCreating(true);
    try {
      const { tool, acpAgentId } = splitAgentId(agentId);
      const selected = availableAgents.find((a) => a.id === agentId);
      const notesClientMcp = getSideChatNotesClientMcp(hostId, agentId, selected?.capabilities.mcp);
      const disableInheritClientMcp = isNotesMcpDisabled();
      const created = await rpc<SessionInfo>(hostId, 'session.create', {
        agent: agentId,
        tool,
        ...(acpAgentId ? { acpAgentId } : {}),
        mode: 'structured',
        cwd: info.cwd,
        parentId: sessionId,
        sideChat: true,
        browserUse: true,
        permissionMode: 'default',
        ...(notesClientMcp ? { clientMcp: notesClientMcp } : {}),
        ...(disableInheritClientMcp ? { inheritParentClientMcp: false } : {}),
      });
      recordAgentUse(agentId);
      onSelectSide(created.id);
    } catch (e) {
      errorToast(e);
    } finally {
      setCreating(false);
    }
  };

  if (effectiveEngine === 'native') {
    return (
      <div className="bs-copilot-upgrade">
        <div className="bs-copilot-upgrade-ico">
          <Icon name="bot" size={24} />
        </div>
        <div className="bs-copilot-upgrade-title">{t('copilotNeedsCdpTitle')}</div>
        <p className="muted small">{t('copilotNeedsCdpDesc')}</p>
        {canUseNative ? (
          <button
            type="button"
            className="btn primary"
            disabled={switching || !connected}
            onClick={() => void onSwitchToCdp()}
          >
            {switching && <span className="spinner mini" />}
            <Icon name="swap" size={14} />
            <span>{switching ? t('switchingEngine') : t('migrateAndSwitchToCdp')}</span>
          </button>
        ) : (
          <div className="muted small">{isLocalHost ? t('remoteCdpOnlyHint') : t('remoteHostCdpOnlyHint')}</div>
        )}
      </div>
    );
  }

  if (!availableAgents.length && copilotChats.length === 0) {
    return (
      <div className="bs-copilot-upgrade">
        <Icon name="bot" size={24} />
        <div className="bs-copilot-upgrade-title">{t('copilotNoAiToolTitle')}</div>
        <p className="muted small">{t('copilotNoAiToolDesc')}</p>
      </div>
    );
  }

  return (
    <div className="bs-copilot-drawer">
      <div className="bs-copilot-bar">
        {copilotChats.length > 0 ? (
          <button
            type="button"
            className="bs-copilot-picker"
            onClick={(e) => {
              const r = e.currentTarget.getBoundingClientRect();
              openMenu(
                { clientX: r.left, clientY: r.bottom + 4 },
                copilotChats.map((c, idx) => {
                  const badge = resolveSessionBadge(c, hostHello?.agents, hostHello?.acpAgents);
                  return {
                    label: copilotLabel(c, idx),
                    tool: badge.tool,
                    toolLabel: badge.label,
                    toolColor: badge.color,
                    active: c.id === active?.id,
                    run: () => onSelectSide(c.id),
                  };
                }),
              );
            }}
          >
            {active &&
              (() => {
                const badge = resolveSessionBadge(active, hostHello?.agents, hostHello?.acpAgents);
                return <ToolBadge tool={badge.tool} size={14} label={badge.label} color={badge.color} />;
              })()}
            <span className="truncate">{active ? copilotLabel(active, resolvedIdx) : t('copilotSelect')}</span>
            <Icon name="down" size={11} />
          </button>
        ) : (
          <span className="bs-copilot-bar-title">
            <Icon name="bot" size={14} />
            <span>{t('copilotTitle')}</span>
          </span>
        )}
        <span className="grow" />
        {availableAgents.length === 1 && (
          <button
            type="button"
            className="btn small"
            disabled={!connected || creating}
            onClick={() => void createCopilot(availableAgents[0].id)}
          >
            <Icon name="plus" size={12} />
            <span>{t('newCopilotChat')}</span>
          </button>
        )}
        {availableAgents.length > 1 && (
          <AgentPicker
            items={availableAgents}
            align="right"
            disabled={!connected || creating}
            footerNote={tap('mcpOnlyFooterHint')}
            onSelect={(id) => void createCopilot(id)}
            renderTrigger={({ open, toggle, ref }) => (
              <button
                ref={ref}
                type="button"
                className={`btn small${open ? ' active' : ''}`}
                disabled={!connected || creating}
                aria-expanded={open}
                aria-haspopup="dialog"
                onClick={toggle}
              >
                <Icon name="plus" size={12} />
                <span>{t('newCopilotChat')}</span>
                <Icon name="down" size={10} />
              </button>
            )}
          />
        )}
      </div>

      {active ? (
        <div className="bs-copilot-pane">
          <SideChatPane
            key={active.id}
            hostId={hostId}
            parentSessionId={sessionId}
            sideSessionId={active.id}
            hideBringBack
            defaultTitle={t('copilotDefaultTitle', { n: resolvedIdx + 1 })}
            onDeleted={() => onSelectSide(null)}
          />
        </div>
      ) : (
        <div className="bs-copilot-upgrade">
          <div className="bs-copilot-upgrade-ico">
            <Icon name="bot" size={24} />
          </div>
          <div className="bs-copilot-upgrade-title">{t('copilotReadyTitle')}</div>
          <p className="muted small">{t('copilotReadyDesc')}</p>
          {primaryAgent && (
            <div className="bs-copilot-cta-row">
              <button
                type="button"
                className="bs-copilot-cta-main"
                disabled={!connected || creating}
                onClick={() => void createCopilot(primaryAgent.id)}
              >
                <ToolBadge
                  tool={primaryAgent.custom ? 'acp' : primaryAgent.id}
                  size={15}
                  label={primaryAgent.displayName}
                  color={primaryAgent.color}
                />
                <span className="truncate">{tap('startWithAgent', { name: primaryAgent.displayName })}</span>
              </button>
              {availableAgents.length > 1 && (
                <AgentPicker
                  items={availableAgents}
                  value={primaryAgent.id}
                  align="right"
                  disabled={!connected || creating}
                  footerNote={tap('mcpOnlyFooterHint')}
                  onSelect={(id) => void createCopilot(id)}
                  renderTrigger={({ open, toggle, ref }) => (
                    <button
                      ref={ref}
                      type="button"
                      className="bs-copilot-cta-pick"
                      disabled={!connected || creating}
                      aria-expanded={open}
                      aria-haspopup="dialog"
                      aria-label={tap('switchAgent')}
                      title={tap('switchAgent')}
                      onClick={toggle}
                    >
                      <Icon name="down" size={12} />
                    </button>
                  )}
                />
              )}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
