// P2: Hand to Bot modal — adopt a live standalone coding session in-place as a managed Bot task
// without restarting its process or losing conversation history.

import { useEffect, useMemo, useState } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, sessionInfo, toast, useStore } from '../store';
import { resolveSessionBadge, sessionToolLabel } from '../types';
import {
  OPEN_ADOPT_SESSION_EVENT,
  botCall,
  normSrc,
  refreshBots,
  useBots,
  type BotEntry,
} from '../bots';
import { Icon, ToolBadge } from './Icon';
import { BotAvatar } from './BotAvatar';

const t = getT('bots');

function AdoptSessionDialog({
  hostId,
  sessionId,
  bots,
  onClose,
}: {
  hostId: string;
  sessionId: string;
  bots: BotEntry[];
  onClose: () => void;
}) {
  useLang();
  useBack(true, onClose);

  const info = sessionInfo(hostId, sessionId);
  const hostHello = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello);
  const enabledBots = useMemo(() => bots.filter((b) => b.config.enabled), [bots]);
  const [selectedBot, setSelectedBot] = useState<string>(() => {
    const withBinding = enabledBots.find((b) => (b.bindings ?? []).some((x) => x.enabled));
    return (withBinding ?? enabledBots[0])?.config.id ?? '';
  });
  useEffect(() => {
    if (!enabledBots.some((b) => b.config.id === selectedBot)) {
      const withBinding = enabledBots.find((b) => (b.bindings ?? []).some((x) => x.enabled));
      const next = (withBinding ?? enabledBots[0])?.config.id ?? '';
      if (next !== selectedBot) setSelectedBot(next);
    }
  }, [selectedBot, enabledBots]);
  const [goal, setGoal] = useState('');
  const [notifyOnDone, setNotifyOnDone] = useState(true);
  const [busy, setBusy] = useState(false);

  const pickedBot = enabledBots.find((b) => b.config.id === selectedBot);

  const submit = async () => {
    if (!pickedBot || busy) return;
    setBusy(true);
    try {
      await botCall(
        'bots.adoptSession',
        {
          botId: pickedBot.config.id,
          sessionId,
          goal: goal.trim() || undefined,
          notifyOnDone,
        },
        hostId,
      );
      void refreshBots(hostId);
      toast(t('adoptSuccess', { bot: pickedBot.config.name || 'Bot' }), 'info');
      onClose();
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="modal-bg" onClick={onClose}>
      <div className="modal bot-adopt-modal" role="dialog" aria-modal="true" onClick={(e) => e.stopPropagation()}>
        <div className="bot-ref-head">
          <div>
            <strong>{t('adoptTitle')}</strong>
            <div className="muted small">{t('adoptSubtitle')}</div>
          </div>
          <button type="button" className="icon-btn" title={t('close')} onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>

        {info &&
          (() => {
            const badge = resolveSessionBadge(info, hostHello?.agents, hostHello?.acpAgents);
            const label = sessionToolLabel(info, hostHello?.acpAgents, hostHello?.agents);
            return (
              <div className="bot-adopt-ctx">
                <div className="row">
                  <ToolBadge tool={badge.tool} size={14} label={badge.label} color={badge.color} />
                  <strong className="truncate">{info.title || info.cwd}</strong>
                  <span className="muted small">· {label}</span>
                </div>
                <span className="mono muted small truncate">
                  {info.worktree?.branch || info.cwd}
                </span>
              </div>
            );
          })()}

        <div className="field">
          <label>{t('adoptChooseBot')}</label>
          {enabledBots.length === 0 ? (
            <div className="muted small">{t('adoptNoEnabledBots')}</div>
          ) : (
            <div className="bot-adopt-list">
              {enabledBots.map((b) => {
                const picked = b.config.id === selectedBot;
                const connCount = (b.bindings ?? []).filter((x) => x.enabled).length;
                return (
                  <label key={b.config.id} className={`bot-adopt-choice${picked ? ' is-picked' : ''}`}>
                    <input
                      type="radio"
                      name="adopt-bot"
                      checked={picked}
                      onChange={() => setSelectedBot(b.config.id)}
                    />
                    <BotAvatar avatar={b.config.avatar} botId={b.config.id} name={b.config.name || t('untitledBot')} size={24} />
                    <div className="bot-adopt-choice-body">
                      <div className="row">
                        <strong>{b.config.name || t('untitledBot')}</strong>
                        {connCount > 0 && (
                          <span className="pill bot-offer-badge-ok">
                            {t('adoptConnectedApps', { n: connCount })}
                          </span>
                        )}
                      </div>
                      <span className="muted small truncate">
                        {b.config.prompt.role?.trim() || t('adoptBotDefaultDesc')}
                      </span>
                    </div>
                  </label>
                );
              })}
            </div>
          )}
        </div>

        <div className="field">
          <label>{t('adoptGoalLabel')}</label>
          <textarea
            rows={3}
            value={goal}
            onChange={(e) => setGoal(e.target.value)}
            placeholder={t('adoptGoalPlaceholder')}
          />
        </div>

        <label className="bot-drawer-toggle">
          <input type="checkbox" checked={notifyOnDone} onChange={(e) => setNotifyOnDone(e.target.checked)} />
          <span className="small">{t('adoptNotifyCheck')}</span>
        </label>

        {pickedBot && (
          <div className="bot-adopt-preview small">
            <BotAvatar avatar={pickedBot.config.avatar} botId={pickedBot.config.id} name={pickedBot.config.name || t('untitledBot')} size={16} />
            <span>{t('adoptPreviewBanner', { bot: pickedBot.config.name || t('untitledBot') })}</span>
          </div>
        )}

        <div className="row">
          <span className="grow" />
          <button type="button" className="btn small" onClick={onClose}>
            {t('cancel')}
          </button>
          <button
            type="button"
            className="btn small primary"
            disabled={busy || !pickedBot}
            onClick={() => void submit()}
          >
            {busy ? t('adoptWorking') : t('adoptConfirmBtn')}
          </button>
        </div>
      </div>
    </div>
  );
}

/** Top-level host mounted alongside ConnectAppModalHost so any session menu can open Hand-to-Bot. */
export function AdoptSessionModalHost() {
  useLang();
  const [req, setReq] = useState<{ hostId: string; sessionId: string } | null>(null);

  useEffect(() => {
    const onReq = (e: Event) => {
      const d = (e as CustomEvent<{ hostId?: string; sessionId?: string }>).detail;
      if (!d?.sessionId) return;
      const hostId = normSrc(d.hostId);
      void refreshBots(hostId);
      setReq({ hostId, sessionId: d.sessionId });
    };
    window.addEventListener(OPEN_ADOPT_SESSION_EVENT, onReq);
    return () => window.removeEventListener(OPEN_ADOPT_SESSION_EVENT, onReq);
  }, []);

  const hostBots = useBots((s) => (req ? s.byHost[req.hostId]?.list ?? null : null));
  if (!req) return null;
  return (
    <AdoptSessionDialog
      key={`${req.hostId}:${req.sessionId}`}
      hostId={req.hostId}
      sessionId={req.sessionId}
      bots={hostBots ?? []}
      onClose={() => setReq(null)}
    />
  );
}
