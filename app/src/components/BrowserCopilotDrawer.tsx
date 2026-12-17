import { useState } from 'react';
import { canUseNativeBrowser } from '../browserEngine';
import { getT, useLang } from '../i18n';
import { sideChatTools } from '../sideChat';
import { errorToast, useStore } from '../store';
import { rpc } from '../transport';
import { resolveAgentDisplay, resolveSessionBadge, type SessionInfo, type ToolKind } from '../types';
import { Icon, ToolBadge } from './Icon';
import { NATIVE_WEB } from './NativeWeb';
import { openMenu } from './Overlay';
import { SideChatPane } from './SideChatTab';

const t = getT('browserSession');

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
  const availableTools = sideChatTools(hostId);

  const createCopilot = async (tool: ToolKind) => {
    if (creating || !connected) return;
    setCreating(true);
    try {
      const created = await rpc<SessionInfo>(hostId, 'session.create', {
        tool,
        mode: 'structured',
        cwd: info.cwd,
        parentId: sessionId,
        sideChat: true,
        browserUse: true,
        permissionMode: 'default',
      });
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

  if (!availableTools.length && copilotChats.length === 0) {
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
        {availableTools.length > 0 && (
          <button
            type="button"
            className="btn small"
            disabled={!connected || creating}
            onClick={(e) => {
              if (availableTools.length === 1) {
                void createCopilot(availableTools[0]);
                return;
              }
              const r = e.currentTarget.getBoundingClientRect();
              openMenu(
                { clientX: r.right - 180, clientY: r.bottom + 4 },
                availableTools.map((tk) => {
                  const disp = resolveAgentDisplay(tk, hostHello?.agents, hostHello?.acpAgents);
                  return {
                    label: disp.label,
                    tool: tk,
                    toolLabel: disp.label,
                    toolColor: disp.color,
                    run: () => void createCopilot(tk),
                  };
                }),
              );
            }}
          >
            <Icon name="plus" size={12} />
            <span>{t('newCopilotChat')}</span>
          </button>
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
          <div className="bs-copilot-tool-btns">
            {availableTools.map((tk) => {
              const disp = resolveAgentDisplay(tk, hostHello?.agents, hostHello?.acpAgents);
              return (
                <button
                  key={tk}
                  type="button"
                  className="btn small"
                  disabled={!connected || creating}
                  onClick={() => void createCopilot(tk)}
                >
                  <ToolBadge tool={tk} size={14} label={disp.label} color={disp.color} />
                  <span>{disp.label}</span>
                </button>
              );
            })}
          </div>
        </div>
      )}
    </div>
  );
}
