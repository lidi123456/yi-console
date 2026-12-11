import { useEffect } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, getState, loadOlder, loadSession, navigate, registerVisibleChildSession, sessionInfo, skey, toast, useSessionData, useStore } from '../store';
import { rpc } from '../transport';
import { isHostSession, normDirPath, TOOL_LABEL, type QuestionAnswer } from '../types';
import { ChatView } from './ChatView';
import { Composer } from './Composer';
import { Icon, ToolBadge } from './Icon';
import { openMenu } from './Overlay';

const t = getT('sessionView');

/**
 * Right-side split compare pane allowing two AI sessions (e.g. Claude + Codex on the same worktree)
 * to run side-by-side inside one workspace view.
 */
export function CompareSessionPane({
  hostId,
  sessionId,
  primarySessionId,
  primaryCwd,
  onSwitchSession,
  onClose,
}: {
  hostId: string;
  sessionId: string;
  primarySessionId?: string;
  primaryCwd?: string;
  onSwitchSession?: (nextSessionId: string) => void;
  onClose: () => void;
}) {
  useLang();
  const info = useStore((s) => s.sessions[hostId]?.find((x) => x.id === sessionId)) ?? sessionInfo(hostId, sessionId);
  const host = useStore((s) => s.hosts.find((h) => h.config.id === hostId));
  const connected = host?.status.status === 'connected';
  const key = skey(hostId, sessionId);
  const data = useSessionData(key);

  useBack(true, onClose);

  useEffect(() => {
    if (!sessionId) return;
    return registerVisibleChildSession(hostId, sessionId);
  }, [hostId, sessionId]);

  useEffect(() => {
    if (!connected || !sessionId) return;
    loadSession(hostId, sessionId).catch(() => {});
  }, [connected, hostId, sessionId]);

  const openSessionSwitcher = (e: React.MouseEvent<HTMLButtonElement>) => {
    if (!onSwitchSession) return;
    const baseCwd = primaryCwd ?? info?.cwd ?? '';
    const peers = (getState().sessions[hostId] ?? [])
      .filter(
        (s) =>
          isHostSession(s) &&
          s.id !== primarySessionId &&
          s.tool !== 'files' &&
          s.tool !== 'browser' &&
          s.tool !== 'shell' &&
          s.mode !== 'terminal',
      )
      .sort((a, b) => {
        const sameA = baseCwd && normDirPath(a.cwd) === normDirPath(baseCwd) ? 0 : 1;
        const sameB = baseCwd && normDirPath(b.cwd) === normDirPath(baseCwd) ? 0 : 1;
        return sameA - sameB || b.updatedAt - a.updatedAt;
      });
    if (!peers.length) {
      toast(t('noOtherSessionToCompare'));
      return;
    }
    const r = e.currentTarget.getBoundingClientRect();
    openMenu(
      { clientX: r.left, clientY: r.bottom + 4 },
      peers.slice(0, 14).map((p) => ({
        label: p.title || t('newSession'),
        hint: `${TOOL_LABEL[p.tool]}${p.worktree?.branch ? ` · ${p.worktree.branch}` : ''}`,
        active: p.id === sessionId,
        run: () => onSwitchSession(p.id),
      })),
    );
  };

  if (!info) {
    return (
      <aside className="compare-pane">
        <div className="compare-pane-head">
          <span className="muted small">{t('sessionNotFound')}</span>
          <div className="grow" />
          <button type="button" className="icon-btn" onClick={onClose} title={t('closeComparePane')}>
            <Icon name="x" size={14} />
          </button>
        </div>
      </aside>
    );
  }

  const answer = (requestId: string, optionId: string, answers?: QuestionAnswer[]) =>
    rpc(hostId, 'session.permission', { sessionId, requestId, optionId, ...(answers ? { answers } : {}) }).catch(errorToast);

  const subtitle = [TOOL_LABEL[info.tool], info.model, info.worktree?.branch].filter(Boolean).join(' · ');

  return (
    <aside className="compare-pane" aria-label={t('splitComparePane')}>
      <div className="compare-pane-head">
        <ToolBadge tool={info.tool} size={18} />
        <div className="compare-pane-meta">
          {onSwitchSession ? (
            <button
              type="button"
              className="compare-pane-title-btn"
              title={t('switchCompareSession')}
              onClick={openSessionSwitcher}
            >
              <span className="compare-pane-title truncate">{info.title || t('newSession')}</span>
              <Icon name="down" size={11} />
            </button>
          ) : (
            <span className="compare-pane-title truncate" title={info.title || t('newSession')}>
              {info.title || t('newSession')}
            </span>
          )}
          <div className="compare-pane-sub muted small truncate" title={subtitle}>
            {subtitle}
          </div>
        </div>
        <button
          type="button"
          className="icon-btn"
          title={t('openFullSession')}
          onClick={() => navigate({ kind: 'session', hostId, sessionId })}
        >
          <Icon name="external" size={13} />
        </button>
        <button type="button" className="icon-btn" title={t('closeComparePane')} onClick={onClose}>
          <Icon name="x" size={14} />
        </button>
      </div>
      <div className="compare-pane-body">
        <ChatView
          events={data.events}
          live={data.live}
          liveMeta={data.liveMeta}
          liveThinking={data.liveThinking}
          liveThinkingMeta={data.liveThinkingMeta}
          info={info}
          hostId={hostId}
          onAnswer={answer}
          hasMore={data.hasMore}
          loadingOlder={data.loadingOlder}
          loading={data.loading}
          loaded={data.loaded}
          hydrating={data.hydrating}
          syncing={data.syncing}
          subscribed={data.subscribed}
          contiguousSeq={data.contiguousSeq}
          maxSeq={data.maxSeq}
          syncError={data.syncError}
          hostStatus={host?.status.status}
          onLoadOlder={(targetSeq) => loadOlder(hostId, sessionId, targetSeq).catch(errorToast)}
        />
        <div className="composer-wrap compare-composer">
          <Composer
            hostId={hostId}
            info={info}
            connected={connected}
            compact
            onInterrupt={() => void rpc(hostId, 'session.interrupt', { sessionId }).catch(errorToast)}
          />
        </div>
      </div>
    </aside>
  );
}
