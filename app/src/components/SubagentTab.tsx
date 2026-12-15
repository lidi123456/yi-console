import { useEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { errorToast, useStore } from '../store';
import {
  closeMobileSubagentDrawer,
  fmtCompactTokens,
  fmtSubagentElapsed,
  selectMobileSubagent,
  upsertSubagentMeta,
  useSessionSubagentUi,
} from '../subagentTab';
import { rpc } from '../transport';
import { resolveAgentDisplay, sessionAgentId, type SessionInfo, type TaskEventsResponse } from '../types';
import { ChatView } from './ChatView';
import { Icon } from './Icon';

const tx = getT('bgTasks');
const tChat = getT('chatView');

const EMPTY_LIVE = new Map<string, string>();

function statusKind(status: string): 'running' | 'completed' | 'failed' | 'stopped' | 'unknown' {
  switch (status) {
    case 'running':
      return 'running';
    case 'completed':
      return 'completed';
    case 'failed':
      return 'failed';
    case 'stopped':
    case 'killed':
    case 'interrupted':
      return 'stopped';
    default:
      return 'unknown';
  }
}

export interface SubagentViewProps {
  hostId: string;
  sessionId: string;
  taskId: string;
  /** Compact layout used inside the mobile bottom drawer */
  compact?: boolean;
  /** Optional navigation buttons (back/forward) supplied by FilePanel on desktop */
  navBtns?: ReactNode;
  /** Optional close callback (used by mobile drawer) */
  onClose?: () => void;
}

/** Read-only live/historical subagent activity viewer reusing ChatView. */
export function SubagentView({ hostId, sessionId, taskId, compact, navBtns, onClose }: SubagentViewProps) {
  const [, lang] = useLang();
  const parentInfo = useStore((st) => st.sessions[hostId]?.find((s) => s.id === sessionId));
  const hostAgents = useStore((st) => st.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const ui = useSessionSubagentUi(hostId, sessionId);
  const meta = ui.metas[taskId];
  const liveBg = parentInfo?.backgroundTasks?.find((t) => t.id === taskId);
  const isLiveBg = !!liveBg;

  const [data, setData] = useState<TaskEventsResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadErr, setLoadErr] = useState<string | null>(null);
  const [promptExpanded, setPromptExpanded] = useState(false);
  const [stopping, setStopping] = useState(false);
  const [now, setNow] = useState(Date.now());
  const prevLiveRef = useRef(isLiveBg);
  const respStatus = data?.status ?? (isLiveBg ? 'running' : meta?.status ?? 'unknown');
  const effectiveStatus = isLiveBg ? 'running' : statusKind(respStatus);
  const isRunning = effectiveStatus === 'running';

  // Tick elapsed timer once per second while running
  useEffect(() => {
    if (!isRunning) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [isRunning]);

  // Initial fetch & state reset whenever the inspected (hostId, sessionId, taskId) changes
  useEffect(() => {
    let alive = true;
    setData(null);
    setLoading(true);
    setLoadErr(null);
    setPromptExpanded(false);
    prevLiveRef.current = isLiveBg;

    void rpc<TaskEventsResponse>(hostId, 'session.taskEvents', {
      sessionId,
      taskId,
      limit: 300,
    })
      .then((res) => {
        if (!alive) return;
        setData(res);
        setLoadErr(null);
        upsertSubagentMeta(hostId, sessionId, {
          taskId,
          title: res.description || undefined,
          tool: res.agent ?? res.tool,
          status: res.status,
        });
      })
      .catch((e) => {
        if (!alive) return;
        setLoadErr(e instanceof Error ? e.message : String(e));
      })
      .finally(() => {
        if (alive) setLoading(false);
      });

    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, sessionId, taskId]);

  // 2s incremental polling ONLY while running; stops cleanly when finished without issuing an extra full reload
  useEffect(() => {
    if (!isRunning) return;
    let alive = true;
    const poll = setInterval(() => {
      void rpc<TaskEventsResponse>(hostId, 'session.taskEvents', {
        sessionId,
        taskId,
        limit: 300,
      })
        .then((res) => {
          if (!alive) return;
          setData(res);
          setLoadErr(null);
          upsertSubagentMeta(hostId, sessionId, {
            taskId,
            title: res.description || undefined,
            tool: res.agent ?? res.tool,
            status: res.status,
          });
        })
        .catch(() => {});
    }, 2000);
    return () => {
      alive = false;
      clearInterval(poll);
    };
  }, [hostId, sessionId, taskId, isRunning]);

  // Perform one final settling fetch right when a running task leaves `backgroundTasks`
  useEffect(() => {
    const wasLive = prevLiveRef.current;
    prevLiveRef.current = isLiveBg;
    if (wasLive && !isLiveBg) {
      let alive = true;
      void rpc<TaskEventsResponse>(hostId, 'session.taskEvents', { sessionId, taskId, limit: 300 })
        .then((res) => {
          if (!alive) return;
          setData(res);
          upsertSubagentMeta(hostId, sessionId, {
            taskId,
            title: res.description || undefined,
            tool: res.agent ?? res.tool,
            status: res.status,
          });
        })
        .catch(() => {});
      return () => {
        alive = false;
      };
    }
  }, [hostId, sessionId, taskId, isLiveBg]);

  const stop = async () => {
    if (stopping || !isLiveBg || liveBg?.unstoppable) return;
    setStopping(true);
    try {
      await rpc(hostId, 'session.stopTask', { sessionId, taskId });
    } catch (e) {
      errorToast(e);
    } finally {
      setStopping(false);
    }
  };

  const tool = data?.agent ?? data?.tool ?? sessionAgentId(parentInfo) ?? meta?.tool ?? parentInfo?.tool ?? '';
  const title = liveBg?.description || data?.description || meta?.title || taskId.slice(0, 12);
  const startedAt = liveBg?.startedAt ?? data?.startedAt;
  const endedAt = isRunning ? undefined : data?.endedAt;
  const elapsedMs = startedAt ? Math.max(0, (endedAt ?? now) - startedAt) : null;
  const toolUses = liveBg?.toolUses ?? data?.toolUses;
  const totalTokens = liveBg?.totalTokens ?? data?.totalTokens;
  const prompt = data?.prompt?.trim() || '';
  const events = data?.events ?? [];
  const fallbackInput = meta?.fallbackInput?.trim() || '';
  const fallbackOutput = meta?.fallbackOutput?.trim() || '';
  const hasFallback = !!(fallbackInput || fallbackOutput);

  const syntheticInfo = useMemo<SessionInfo | undefined>(() => {
    if (!parentInfo) return undefined;
    return {
      ...parentInfo,
      status: isRunning ? 'running' : 'idle',
      backgroundTasks: [],
      pendingPermissions: 0,
    };
  }, [parentInfo, isRunning]);

  const statusLabel = useMemo(() => {
    switch (effectiveStatus) {
      case 'running':
        return tx('statusRunningSync');
      case 'completed':
        return tx('statusCompleted');
      case 'failed':
        return tx('statusFailed');
      case 'stopped':
        return tx('statusStopped');
      default:
        return tx('statusArchived');
    }
  }, [effectiveStatus, lang]);

  const { label: toolBadgeLabel, color: toolBadgeColor } = resolveAgentDisplay(tool, hostAgents);
  const shortId = taskId.length > 10 ? `#${taskId.slice(0, 8)}` : `#${taskId}`;

  return (
    <div className={`sub-pane ${compact ? 'compact' : ''}`}>
      <div className="sub-head">
        <div className="sub-head-top">
          {navBtns}
          {toolBadgeLabel && (
            <span
              className="sub-tool-badge"
              style={{ '--sub-tool-color': toolBadgeColor } as CSSProperties}
            >
              {tx('toolSubagentBadge', { tool: toolBadgeLabel })}
            </span>
          )}
          <span className="sub-title truncate" title={`${title}\n${taskId}`}>
            {title}
          </span>
          {isLiveBg && !liveBg?.unstoppable && (
            <button
              type="button"
              className="btn small danger-ghost sub-stop-btn"
              disabled={stopping}
              onClick={() => void stop()}
            >
              <Icon name="stop" size={11} />
              <span>{tx('stop')}</span>
            </button>
          )}
          {onClose && (
            <button type="button" className="icon-btn sub-close-btn" onClick={onClose} aria-label={tx('close')}>
              <Icon name="x" size={15} />
            </button>
          )}
        </div>
        <div className="sub-meta">
          <span className={`sub-status-pill st-${effectiveStatus}`}>
            {effectiveStatus === 'running' ? <span className="sub-dot-live" /> : null}
            {effectiveStatus === 'completed' ? <Icon name="check" size={11} /> : null}
            {effectiveStatus === 'failed' ? <Icon name="x" size={11} /> : null}
            {effectiveStatus === 'stopped' ? <Icon name="stop" size={10} /> : null}
            <span>{statusLabel}</span>
          </span>
          {elapsedMs != null && (
            <span className="sub-meta-item">
              <Icon name="clock" size={11} />
              <span>{fmtSubagentElapsed(elapsedMs)}</span>
            </span>
          )}
          {toolUses != null && toolUses > 0 && (
            <span className="sub-meta-item">{tx('toolUsesCount', { count: toolUses })}</span>
          )}
          {totalTokens != null && totalTokens > 0 && (
            <span className="sub-meta-item">{tx('tokensCompact', { value: fmtCompactTokens(totalTokens) })}</span>
          )}
          <span className="sub-meta-item mono">{shortId}</span>
        </div>
      </div>

      {prompt && (
        <div className={`sub-prompt ${promptExpanded ? 'open' : ''}`}>
          <button
            type="button"
            className="sub-prompt-head"
            aria-expanded={promptExpanded}
            onClick={() => setPromptExpanded((v) => !v)}
          >
            <span>{tx('assignedPrompt')}</span>
            <span className="sub-prompt-toggle">{promptExpanded ? tx('collapse') : tx('expandFull')}</span>
          </button>
          <div className="sub-prompt-body">{prompt}</div>
        </div>
      )}

      {data?.truncated && <div className="sub-trunc-banner">{tx('truncatedNotice', { count: events.length })}</div>}

      <div className="sub-body">
        {loading && !data ? (
          <div className="sub-empty">
            <span className="spinner" />
            <span>{tx('loading')}</span>
          </div>
        ) : loadErr ? (
          <div className="sub-empty err">
            <Icon name="alert" size={16} />
            <span>{loadErr}</span>
          </div>
        ) : data?.missing ? (
          hasFallback ? (
            <div className="sub-fallback-wrap">
              <div className="sub-fallback-notice">
                <Icon name="file" size={15} />
                <span>{tx('logMissing')}</span>
              </div>
              <div className="sub-fallback-box mono">
                {fallbackInput && (
                  <div className="mt-sec">
                    <div className="mt-box-head">
                      <span className="mt-box-label">{tChat('input')}</span>
                    </div>
                    <pre>{fallbackInput}</pre>
                  </div>
                )}
                {fallbackOutput && (
                  <div className="mt-sec">
                    <div className="mt-box-head">
                      <span className="mt-box-label">{tChat('output')}</span>
                    </div>
                    <pre className={meta?.fallbackError ? 'err' : ''}>{fallbackOutput}</pre>
                  </div>
                )}
              </div>
            </div>
          ) : (
            <div className="sub-empty">
              <Icon name="file" size={18} />
              <span>{tx('logMissing')}</span>
            </div>
          )
        ) : events.length === 0 ? (
          !isRunning && hasFallback ? (
            <div className="sub-fallback-wrap">
              <div className="sub-fallback-notice">
                <Icon name="file" size={15} />
                <span>{tx('noStepsRecorded')}</span>
              </div>
              <div className="sub-fallback-box mono">
                {fallbackInput && (
                  <div className="mt-sec">
                    <div className="mt-box-head">
                      <span className="mt-box-label">{tChat('input')}</span>
                    </div>
                    <pre>{fallbackInput}</pre>
                  </div>
                )}
                {fallbackOutput && (
                  <div className="mt-sec">
                    <div className="mt-box-head">
                      <span className="mt-box-label">{tChat('output')}</span>
                    </div>
                    <pre className={meta?.fallbackError ? 'err' : ''}>{fallbackOutput}</pre>
                  </div>
                )}
              </div>
            </div>
          ) : (
            <div className="sub-empty">
              {isRunning && <span className="spinner" />}
              <span>{isRunning ? tx('waitingActivity') : tx('noStepsRecorded')}</span>
            </div>
          )
        ) : (
          <ChatView
            events={events}
            live={EMPTY_LIVE}
            info={syntheticInfo}
            hostId={hostId}
            inSubagentView
            onAnswer={() => {}}
          />
        )}
      </div>

      <div className="sub-foot">
        <span className="truncate">
          {data?.source ? tx('readOnlyViewSource', { source: data.source }) : tx('readOnlyView')}
        </span>
        {!isRunning && !data?.missing && <span className="sub-foot-tag">{tx('archivedReplay')}</span>}
      </div>
    </div>
  );
}

const HIGHER_OVERLAY_SELECTOR =
  '.table-viewer-bg, .select-text-modal, .excalidraw-modal-bg, .lightbox, .palette-scrim, .modal-bg.dlg-bg, .ctx-menu, .ctx-scrim, .upgrade-bg';

/** Dedicated mobile & standalone-pane bottom drawer for inspecting running and historical subagents without entering FilePanel. */
export function MobileSubagentDrawer({ hostId, info }: { hostId: string; info: SessionInfo }) {
  useLang();
  const ui = useSessionSubagentUi(hostId, info.id);
  const close = () => closeMobileSubagentDrawer(hostId, info.id);

  const liveSubs = useMemo(
    () => (info.backgroundTasks ?? []).filter((t) => t.inspectable || t.kind === 'local_agent'),
    [info.backgroundTasks],
  );

  // Merge running subagents + any explicitly opened historical subagents into the pill switcher
  const pills = useMemo(() => {
    const seen = new Set<string>();
    const list: { id: string; label: string; running: boolean; status: string }[] = [];
    for (const t of liveSubs) {
      if (seen.has(t.id)) continue;
      seen.add(t.id);
      list.push({ id: t.id, label: t.description || t.id.slice(0, 8), running: true, status: 'running' });
    }
    for (const id of ui.mobileOpenedIds) {
      if (seen.has(id)) continue;
      seen.add(id);
      const m = ui.metas[id];
      list.push({
        id,
        label: m?.title || id.slice(0, 8),
        running: false,
        status: m?.status || 'completed',
      });
    }
    return list;
  }, [liveSubs, ui.mobileOpenedIds, ui.metas]);

  const activeId = ui.mobileActiveTaskId || pills[0]?.id;
  const open = ui.mobileOpen && !!activeId;

  useBack(open, close);

  useEffect(() => {
    if (!open) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key !== 'Escape') return;
      // Yield Escape to any higher-layer overlay opened above the subagent drawer (z-index > 70)
      if (document.querySelector(HIGHER_OVERLAY_SELECTOR)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      closeMobileSubagentDrawer(hostId, info.id);
    };
    window.addEventListener('keydown', onKeyDown, true);
    return () => window.removeEventListener('keydown', onKeyDown, true);
  }, [open, hostId, info.id]);

  if (!open || !activeId) return null;

  return createPortal(
    <div className="sub-drawer-scrim" onClick={close} role="dialog" aria-modal="true" aria-label={tx('subagentDetails')}>
      <div className="sub-drawer" onClick={(e) => e.stopPropagation()}>
        <div className="sub-drawer-grab" aria-hidden />
        {pills.length > 1 && (
          <div className="sub-drawer-pills" role="tablist" aria-label={tx('subagent')}>
            {pills.map((p) => (
              <button
                key={p.id}
                type="button"
                role="tab"
                aria-selected={p.id === activeId}
                className={`sub-drawer-pill ${p.id === activeId ? 'active' : ''}`}
                onClick={() => selectMobileSubagent(hostId, info.id, p.id)}
              >
                {p.running ? (
                  <span className="sub-dot-live" />
                ) : (
                  <Icon name={statusKind(p.status) === 'failed' ? 'x' : 'check'} size={11} />
                )}
                <span className="truncate">{p.label}</span>
              </button>
            ))}
          </div>
        )}
        <SubagentView
          key={`${hostId}:${info.id}:${activeId}`}
          hostId={hostId}
          sessionId={info.id}
          taskId={activeId}
          compact
          onClose={close}
        />
      </div>
    </div>,
    document.body,
  );
}
