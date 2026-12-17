// Overview board grouped by Bot across all connected hosts, showing pending Interactions first.

import { getT, useLang } from '../i18n';
import { requestChatScrollToBottom } from '../chatScrollState';
import { errorToast, navigate, skey, useStore } from '../store';
import { ACTIVE_TASK, normSrc, requestBotSuggestionsDrawer, resolveBotAttentionManual, useBots, type BotEntry, type TaskRow } from '../bots';
import {
  FallbackReadyCard,
  InteractionCard,
  TaskAnsweredBanner,
  TaskQuestionCard,
  answeredWaitingTasks,
  botDot,
  botMenu,
  botStateLabel,
  needsYouCount,
  openOn,
  prioritizeBoardPending,
  questionTasks,
  taskDot,
  taskMenu,
  taskStateLabel,
  visibleAttention,
} from './BotsSection';
import { openMenu } from './Overlay';
import { Icon, StatusSpinner, ToolBadge } from './Icon';
import { BotAvatar } from './BotAvatar';
import { resolveAgentDisplay, resolveSessionBadge } from '../types';
import { timeAgo } from '../util';

const t = getT('bots');

interface Row {
  b: BotEntry;
  src: string;
  device?: string;
}

function rank(b: BotEntry) {
  if (needsYouCount(b) > 0 || b.tasks.some((x) => x.state === 'needsYou')) return 0;
  if (b.state === 'error') return 1;
  if (b.tasks.some((x) => ACTIVE_TASK.includes(x.state)) || b.state === 'running') return 2;
  return b.config.enabled ? 3 : 4;
}

export function useBotRows(): Row[] {
  const byHost = useBots((s) => s.byHost);
  const hosts = useStore((s) => s.hosts);
  const rows: Row[] = [];
  for (const [hid, entry] of Object.entries(byHost)) {
    const device = hid === 'local' ? undefined : (hosts.find((h) => h.config.id === hid)?.config.name ?? hid);
    for (const b of entry.list ?? []) rows.push({ b, src: hid, device });
  }
  return rows.sort((x, y) => rank(x.b) - rank(y.b) || x.b.config.name.localeCompare(y.b.config.name));
}

function BoardTask({ task, src }: { task: TaskRow; src: string }) {
  const dot = taskDot(task.state);
  const hostHello = useStore((s) => s.hosts.find((h) => h.config.id === src)?.status.hello);
  const liveSession = useStore((s) =>
    task.sessionId ? s.sessions[src]?.find((x) => x.id === task.sessionId) : undefined,
  );
  const badge = liveSession
    ? resolveSessionBadge(liveSession, hostHello?.agents, hostHello?.acpAgents)
    : (() => {
        const id = String(task.spec.tool ?? 'claude');
        const d = resolveAgentDisplay(id, hostHello?.agents, hostHello?.acpAgents);
        return { tool: id, label: d.label, color: d.color };
      })();
  return (
    <button
      className="bot-card-task"
      onClick={() => task.sessionId && openOn(src, task.host, task.sessionId)}
      onContextMenu={(e) => openMenu(e, taskMenu(task, src))}
    >
      <ToolBadge tool={badge.tool} size={14} label={badge.label} color={badge.color} />
      <span className="bot-card-task-text">
        <span className="truncate">{task.title}</span>
        {task.lastReport?.question ? (
          <span className="muted small truncate">{task.lastReport.question}</span>
        ) : task.lastReport?.summary ? (
          <span className="muted small truncate">{task.lastReport.summary}</span>
        ) : null}
      </span>
      {dot === 'busy' ? <StatusSpinner size={12} /> : dot && <span className={`sdot sdot-${dot}`} />}
      <span className="small">{taskStateLabel(task.state)}</span>
    </button>
  );
}

function BotCard({ b, src, device }: Row) {
  const dot = botDot(b);
  const boardPending = prioritizeBoardPending(b, 2);
  const questions = questionTasks(b);
  const answered = answeredWaitingTasks(b);
  const attn = visibleAttention(b);
  const active = b.tasks.filter((x) => ACTIVE_TASK.includes(x.state));
  const ready = b.tasks.filter((x) => x.state === 'ready');
  const today = new Date().setHours(0, 0, 0, 0);
  const endedToday = b.tasks.filter((x) => !ACTIVE_TASK.includes(x.state) && (x.endedAt ?? 0) >= today).length;
  return (
    <div className={`card bot-card ${rank(b) === 0 ? 'attn' : ''} ${b.config.enabled ? '' : 's-off'}`}>
      <div className="bot-card-head">
        <BotAvatar avatar={b.config.avatar} botId={b.config.id} name={b.config.name} size={24} />
        <button className="bot-card-name" onClick={() => b.session && openOn(src, b.session.host, b.session.sessionId)} title={t('openBotSession')}>
          {b.config.name}
        </button>
        {b.config.dryRun && <span className="pill">{t('dryRunBadge')}</span>}
        {device && <span className="pill">{device}</span>}
        <span className="grow" />
        {dot === 'busy' ? <StatusSpinner size={12} /> : dot && <span className={`sdot sdot-${dot}`} />}
        <span className="muted small">{botStateLabel(b.config.enabled ? b.state : 'disabled')}</span>
        <button
          className="icon-btn"
          title={t('more')}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            openMenu({ clientX: r.left, clientY: r.bottom + 2 }, botMenu(b, src));
          }}
        >
          <Icon name="more" size={14} />
        </button>
      </div>
      {b.state === 'error' && b.error && <div className="bot-card-err small">{b.error}</div>}
      {boardPending.shown.map((entry) =>
        entry.kind === 'interaction' ? (
          <InteractionCard key={entry.item.id} item={entry.item} src={src} compact />
        ) : (
          <FallbackReadyCard key={`ready:${entry.task.id}`} task={entry.task} src={src} compact />
        ),
      )}
      {boardPending.overflow > 0 && (
        <div className="bot-card-more">
          <button
            type="button"
            className="link-btn small"
            onClick={() => {
              if (b.session) {
                requestChatScrollToBottom(skey(normSrc(src), b.session.sessionId));
                openOn(src, b.session.host, b.session.sessionId);
              } else {
                navigate({ kind: 'bot', botId: b.config.id, src: normSrc(src) });
              }
            }}
          >
            {t('boardMorePending', { n: boardPending.overflow })}
          </button>
        </div>
      )}
      {questions.map((qt) => (
        <TaskQuestionCard key={qt.id} task={qt} src={src} showTaskLink compact />
      ))}
      {answered.map((at) => (
        <TaskAnsweredBanner key={at.id} task={at} />
      ))}
      {attn.map((a) => (
        <div key={a.id} className="bot-card-attn">
          <span className="sdot sdot-attn" />
          <span className="grow">{a.text}</span>
          <span className="muted small">{timeAgo(a.at)}</span>
          <button className="link-btn small" onClick={() => resolveBotAttentionManual(src, b.config.id, { id: a.id }).catch(errorToast)}>
            {t('resolve')}
          </button>
        </div>
      ))}
      {[...active, ...ready].map((x) => (
        <BoardTask key={x.id} task={x} src={src} />
      ))}
      {active.length === 0 && ready.length === 0 && attn.length === 0 && questions.length === 0 && boardPending.total === 0 && (
        <div className="muted small">{t('boardIdle')}</div>
      )}
      <div className="bot-card-foot muted small">
        {(b.openSuggestions ?? 0) > 0 && (
          <button
            type="button"
            className="link-btn small"
            onClick={() => {
              if (b.session) openOn(src, b.session.host, b.session.sessionId);
              requestBotSuggestionsDrawer(src, b.config.id);
            }}
          >
            {t('lookAroundPillCount', { n: b.openSuggestions ?? 0 })}
          </button>
        )}
        {b.waiting > 0 && <span>{t('boardWaiting', { n: b.waiting })}</span>}
        {endedToday > 0 && <span>{t('boardEndedToday', { n: endedToday })}</span>}
      </div>
    </div>
  );
}

export function BotBoard() {
  useLang();
  const rows = useBotRows();
  if (rows.length === 0) return <div className="muted">{t('noBots')}</div>;
  return (
    <div className="bot-board">
      {rows.map((r) => (
        <BotCard key={`${r.src}/${r.b.config.id}`} {...r} />
      ))}
    </div>
  );
}
