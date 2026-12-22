import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { resolveHostAgentCatalog } from '../agentCatalog';
import { useBack } from '../back';
import { deleteChatScrollState, deleteReviewPaneState } from '../chatScrollState';
import { getT, useLang } from '../i18n';
import { getActiveReviewId, setActiveReviewId } from '../reviewState';
import {
  bringSideChatToMain,
  isSideChatBusy,
  sideChatMenuHint,
  sideChatNeedsDeleteConfirm,
  sideChatTitle,
} from '../sideChat';
import { resolveChatSyncState } from '../sessionStream';
import { errorToast, hydrateSessionFromCache, loadOlder, loadSession, registerVisibleChildSession, retrySessionSync, skey, useSessionData, useStore } from '../store';
import { rpc } from '../transport';
import { resolveSessionBadge, sessionAgentId, sessionToolLabel, type QuestionAnswer, type SessionInfo } from '../types';
import { openAgentPicker } from './AgentPicker';
import { AsyncAskCard, ChatView, openAsyncAsk, PermissionCard } from './ChatView';
import { BgTasks } from './BgTasks';
import { Composer, startReeditToComposer } from './Composer';
import { Icon, ToolBadge } from './Icon';
import { LimitDock } from './LimitDock';
import { askConfirm, askText } from './Overlay';
import { PlanDock } from './PlanDock';
import { deleteReviewMeta, getReviewMeta, ReviewSidePane } from './ReviewTab';
import { StatusLine } from './StatusLine';
import { MobileSubagentDrawer } from './SubagentTab';
import { useSessionPrewarm } from './useSessionPrewarm';

export * from '../sideChat';

const tx = getT('filePanel');
const tsv = getT('sessionView');
const tap = getT('agentPicker');

/** Permanently delete a side chat (or review side chat) and clear any client-side review tracking attached to it */
export async function deleteSideChatSession(
  hostId: string,
  parentSessionId: string,
  info: SessionInfo,
): Promise<boolean> {
  try {
    await rpc(hostId, 'session.delete', { sessionId: info.id });
  } catch (err) {
    errorToast(err);
    return false;
  }
  const sk = skey(hostId, info.id);
  deleteChatScrollState(sk);
  deleteReviewPaneState(sk);
  if (info.review || getReviewMeta(info.id)) {
    deleteReviewMeta(info.id);
    if (getActiveReviewId(hostId, parentSessionId) === info.id) {
      setActiveReviewId(hostId, parentSessionId, null);
    }
  }
  return true;
}

export interface SideChatsMenuProps {
  hostId: string;
  parent: SessionInfo;
  sideChats: SessionInfo[];
  connected: boolean;
  anchor: { right: number; bottom: number };
  triggerEl?: HTMLElement | null;
  onClose: () => void;
  onOpenSideChat: (sc: SessionInfo) => void;
  onCreateSideChat: (agent?: string) => void;
}

/** Reactive dropdown menu for topbar "Side · N": supports opening, creating, and inline quick-deleting side chats */
export function SideChatsMenu({
  hostId,
  parent,
  sideChats,
  connected,
  anchor,
  triggerEl,
  onClose,
  onOpenSideChat,
  onCreateSideChat,
}: SideChatsMenuProps) {
  useLang();
  const menuRef = useRef<HTMLDivElement>(null);
  const handedOffRef = useRef(false);
  const prevFocusRef = useRef<HTMLElement | null>(null);
  const [confirmId, setConfirmId] = useState<string | null>(null);
  const [deletingIds, setDeletingIds] = useState<string[]>([]);
  const [pos, setPos] = useState(() => ({
    left: Math.max(4, anchor.right - 340),
    top: anchor.bottom,
  }));

  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const confirmIdRef = useRef(confirmId);
  confirmIdRef.current = confirmId;

  // Freeze row order while open: the store re-sorts sessions by updatedAt on every status
  // change, which would otherwise slide a different delete button under the pointer
  const orderRef = useRef<string[]>([]);
  const ordered = useMemo(() => {
    const byId = new Map(sideChats.map((s) => [s.id, s]));
    const ids = orderRef.current.filter((id) => byId.has(id));
    for (const s of sideChats) if (!ids.includes(s.id)) ids.push(s.id);
    orderRef.current = ids;
    return ids.map((id) => byId.get(id)!);
  }, [sideChats]);

  // Keep the right edge aligned with the trigger button while clamping inside the viewport
  useLayoutEffect(() => {
    const el = menuRef.current;
    if (!el) return;
    const r = el.getBoundingClientRect();
    setPos({
      left: Math.max(4, Math.min(anchor.right - r.width, window.innerWidth - r.width - 4)),
      top: Math.max(4, Math.min(anchor.bottom, window.innerHeight - r.height - 4)),
    });
  }, [anchor.right, anchor.bottom, sideChats.length, confirmId]);

  useEffect(() => {
    if (sideChats.length === 0) onCloseRef.current();
  }, [sideChats.length]);

  useEffect(() => {
    if (confirmId && !sideChats.some((s) => s.id === confirmId)) setConfirmId(null);
  }, [sideChats, confirmId]);

  // Auto-dismiss pending inline confirmation after inactivity
  useEffect(() => {
    if (!confirmId) return;
    const id = confirmId;
    const timer = window.setTimeout(() => {
      setConfirmId((cur) => (cur === id ? null : cur));
    }, 3500);
    return () => window.clearTimeout(timer);
  }, [confirmId]);

  // LIFO back-button order: cancel inline confirm first, then close the menu
  useBack(true, onClose);
  useBack(confirmId !== null, () => setConfirmId(null));

  // Keyboard access: focus the menu on open, restore the trigger on close (unless handed off to AgentPicker)
  useEffect(() => {
    const prev =
      document.activeElement instanceof HTMLElement && document.activeElement !== document.body
        ? document.activeElement
        : null;
    prevFocusRef.current = prev;
    menuRef.current?.querySelector<HTMLElement>('button:not(:disabled)')?.focus();
    return () => {
      if (handedOffRef.current) return;
      if (prev?.isConnected) prev.focus();
    };
  }, []);

  // Entering inline confirm moves focus to its cancel button. Leaving only restores focus when
  // the confirm controls were focused and got removed (focus fell to body); if the user already
  // navigated elsewhere, leave their focus alone.
  const prevConfirmRef = useRef<string | null>(null);
  useEffect(() => {
    const prev = prevConfirmRef.current;
    prevConfirmRef.current = confirmId;
    if (confirmId) {
      menuRef.current?.querySelector<HTMLElement>('.scm-row.confirming .scm-cancel-btn')?.focus();
    } else if (prev && (!document.activeElement || document.activeElement === document.body)) {
      const rowDel = menuRef.current?.querySelector<HTMLElement>(
        `.scm-row[data-sid="${CSS.escape(prev)}"] .scm-del:not(:disabled)`,
      );
      (rowDel ?? menuRef.current?.querySelector<HTMLElement>('button:not(:disabled)'))?.focus();
    }
  }, [confirmId]);

  const onMenuKeyDown = (e: React.KeyboardEvent) => {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    const btns = [...(menuRef.current?.querySelectorAll<HTMLElement>('button:not(:disabled)') ?? [])];
    if (!btns.length) return;
    e.preventDefault();
    const i = btns.indexOf(document.activeElement as HTMLElement);
    btns[e.key === 'ArrowDown' ? (i + 1) % btns.length : (i - 1 + btns.length) % btns.length]?.focus();
  };

  // A quick delete disables/removes the focused trash button without touching confirmId:
  // recover focus so arrow-key navigation keeps working across consecutive deletes
  useEffect(() => {
    if (document.activeElement && document.activeElement !== document.body) return;
    menuRef.current?.querySelector<HTMLElement>('button:not(:disabled)')?.focus();
  }, [deletingIds, sideChats]);

  useEffect(() => {
    const close = () => onCloseRef.current();
    const onWheel = (e: WheelEvent) => {
      if (menuRef.current && e.target instanceof Node && menuRef.current.contains(e.target)) return;
      close();
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key !== 'Escape') return;
      e.preventDefault();
      e.stopImmediatePropagation();
      if (confirmIdRef.current) setConfirmId(null);
      else close();
    };
    window.addEventListener('blur', close);
    window.addEventListener('resize', close);
    window.addEventListener('keydown', onKeyDown, true);
    window.addEventListener('wheel', onWheel, { passive: true });
    return () => {
      window.removeEventListener('blur', close);
      window.removeEventListener('resize', close);
      window.removeEventListener('keydown', onKeyDown, true);
      window.removeEventListener('wheel', onWheel);
    };
  }, []);

  const performDelete = async (sc: SessionInfo, onlyIfUnused = false) => {
    if (!connected || deletingIds.includes(sc.id)) return;
    setDeletingIds((prev) => (prev.includes(sc.id) ? prev : [...prev, sc.id]));
    setConfirmId((cur) => (cur === sc.id ? null : cur));
    try {
      if (onlyIfUnused) {
        // The client snapshot can lag a just-sent message: the server's full index has the final say
        const used = await rpc<{ items?: unknown[] }>(hostId, 'session.userMessages', { sessionId: sc.id })
          .then((r) => (r.items ?? []).length > 0)
          .catch(() => false);
        if (used) return;
      }
      await deleteSideChatSession(hostId, parent.id, sc);
    } finally {
      setDeletingIds((prev) => prev.filter((id) => id !== sc.id));
    }
  };

  const onTrashClick = (sc: SessionInfo) => {
    if (!connected || deletingIds.includes(sc.id)) return;
    const isReview = !!(sc.review || getReviewMeta(sc.id));
    if (!sideChatNeedsDeleteConfirm(hostId, sc, isReview)) {
      void performDelete(sc, true);
    } else {
      setConfirmId(sc.id);
    }
  };

  const parentAgent = sessionAgentId(parent);
  const hostHello = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello);
  const hostAcpAgents = hostHello?.acpAgents;
  const hostAgentsList = hostHello?.agents;
  const otherAgents = useMemo(
    () =>
      resolveHostAgentCatalog(hostHello).filter(
        (a) => a.category === 'ai' && a.enabled && a.available && a.capabilities.structured && a.id !== parentAgent,
      ),
    [hostHello, parentAgent],
  );

  return createPortal(
    <div
      className="ctx-scrim"
      onMouseDown={onClose}
      onContextMenu={(e) => {
        e.preventDefault();
        onClose();
      }}
    >
      <div
        ref={menuRef}
        className="ctx-menu side-chats-menu"
        role="menu"
        style={pos}
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={onMenuKeyDown}
      >
        {ordered.map((sc) => {
          const label = sideChatTitle(sc);
          const hint = sideChatMenuHint(sc, label, hostAcpAgents, hostAgentsList);
          const isReview = !!(sc.review || getReviewMeta(sc.id));
          const busy = isSideChatBusy(sc);
          const attn = sc.pendingPermissions > 0 || sc.status === 'waiting-permission';
          const running = sc.status === 'running' || sc.status === 'starting';
          const confirming = confirmId === sc.id;
          const deleting = deletingIds.includes(sc.id);
          return (
            <div
              key={sc.id}
              data-sid={sc.id}
              className={`scm-row ${confirming ? 'confirming' : ''} ${deleting ? 'deleting' : ''}`}
            >
              <button
                type="button"
                className="scm-main"
                role="menuitem"
                disabled={deleting}
                title={hint ? `${label}  ${hint}` : label}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => {
                  if (confirming) {
                    setConfirmId(null);
                    return;
                  }
                  onClose();
                  onOpenSideChat(sc);
                }}
              >
                <span className="ctx-icon">
                  <Icon name={isReview ? 'review' : 'sideChat'} size={14} />
                </span>
                <span className="grow">{label}</span>
                {!confirming && hint && (
                  <span
                    className={`ctx-hint ${attn ? 'scm-hint-attn' : running ? 'scm-hint-running' : ''}`}
                  >
                    {(attn || running) && <span className={`scm-dot ${attn ? 'attn' : 'running'}`} />}
                    {hint}
                  </span>
                )}
              </button>
              {confirming ? (
                <div className="scm-confirm-group">
                  <button
                    type="button"
                    className="scm-confirm-btn"
                    disabled={!connected || deleting}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => void performDelete(sc)}
                  >
                    {busy ? tsv('stopAndDeleteSideChat') : tsv('confirmDeleteSideChat')}
                  </button>
                  <button
                    type="button"
                    className="scm-cancel-btn"
                    title={tsv('cancelDeleteSideChat')}
                    aria-label={tsv('cancelDeleteSideChat')}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => setConfirmId(null)}
                  >
                    <Icon name="x" size={11} />
                  </button>
                </div>
              ) : (
                <>
                  <span className="scm-del-sep" aria-hidden="true" />
                  <button
                    type="button"
                    className="scm-del"
                    disabled={!connected || deleting}
                    title={deleting ? tsv('deletingSideChat') : tsv('deleteSideChat')}
                    aria-label={tsv('deleteSideChat')}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => onTrashClick(sc)}
                  >
                    <Icon name="trash" size={13} />
                  </button>
                </>
              )}
            </div>
          );
        })}
        <div className="ctx-sep" />
        <button
          type="button"
          role="menuitem"
          disabled={!connected}
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => {
            onClose();
            onCreateSideChat();
          }}
        >
          <span className="ctx-icon">
            <Icon name="plus" size={14} />
          </span>
          <span className="grow">{tsv('newSideChat')}</span>
          <span className="ctx-hint">{sessionToolLabel(parent, hostAcpAgents, hostAgentsList)}</span>
        </button>
        {otherAgents.length === 1 && (
          <button
            key={otherAgents[0].id}
            type="button"
            role="menuitem"
            disabled={!connected}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              onClose();
              onCreateSideChat(otherAgents[0].id);
            }}
          >
            <span className="ctx-icon">
              <ToolBadge
                tool={otherAgents[0].custom ? 'acp' : otherAgents[0].id}
                size={14}
                label={otherAgents[0].displayName}
                color={otherAgents[0].color}
              />
            </span>
            <span className="grow">{tsv('newSideChatWithTool', { tool: otherAgents[0].displayName })}</span>
          </button>
        )}
        {otherAgents.length >= 2 && (
          <button
            type="button"
            role="menuitem"
            className="scm-other-agents-btn"
            disabled={!connected}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              handedOffRef.current = true;
              const validTrigger = triggerEl?.isConnected && triggerEl !== document.body ? triggerEl : null;
              const validReturn =
                validTrigger ??
                (prevFocusRef.current?.isConnected && prevFocusRef.current !== document.body
                  ? prevFocusRef.current
                  : null);
              onClose();
              openAgentPicker({
                items: otherAgents,
                align: 'right',
                ...(validTrigger
                  ? { anchorEl: validTrigger }
                  : { point: { clientX: anchor.right, clientY: anchor.bottom } }),
                returnFocusEl: validReturn,
                onSelect: (id) => onCreateSideChat(id),
              });
            }}
          >
            <span className="ctx-icon">
              <Icon name="sideChatPlus" size={14} />
            </span>
            <span className="grow">{tap('otherAgentsSideChat')}</span>
            <span className="ctx-hint">{otherAgents.length}</span>
            <Icon name="chevron" size={12} />
          </button>
        )}
      </div>
    </div>,
    document.body,
  );
}

export function SideChatPane({
  hostId,
  parentSessionId,
  sideSessionId,
  visible = true,
  hideBringBack = false,
  defaultTitle,
  navBtns,
  onOpenFile,
  onDeleted,
}: {
  hostId: string;
  parentSessionId: string;
  sideSessionId: string;
  visible?: boolean;
  hideBringBack?: boolean;
  defaultTitle?: string;
  navBtns?: ReactNode;
  onOpenFile?: (relPath: string, line?: number) => void;
  onDeleted: () => void;
}) {
  const info = useStore((s) => s.sessions[hostId]?.find((x) => x.id === sideSessionId));
  const isReviewSide = !!(info?.review || getReviewMeta(sideSessionId));

  if (isReviewSide) {
    return (
      <ReviewSidePane
        hostId={hostId}
        reviewSessionId={sideSessionId}
        parentSessionId={parentSessionId}
        visible={visible}
        navBtns={navBtns}
        onOpenFile={onOpenFile}
        onDeleted={onDeleted}
      />
    );
  }

  return (
    <RegularSideChatPane
      hostId={hostId}
      parentSessionId={parentSessionId}
      sideSessionId={sideSessionId}
      visible={visible}
      hideBringBack={hideBringBack}
      defaultTitle={defaultTitle}
      navBtns={navBtns}
      onDeleted={onDeleted}
    />
  );
}

function RegularSideChatPane({
  hostId,
  parentSessionId,
  sideSessionId,
  visible = true,
  hideBringBack = false,
  defaultTitle,
  navBtns,
  onDeleted,
}: {
  hostId: string;
  parentSessionId: string;
  sideSessionId: string;
  visible?: boolean;
  hideBringBack?: boolean;
  defaultTitle?: string;
  navBtns?: ReactNode;
  onDeleted: () => void;
}) {
  useLang();
  const key = skey(hostId, sideSessionId);
  const data = useSessionData(key);
  const info = useStore((s) => s.sessions[hostId]?.find((x) => x.id === sideSessionId));
  const hasInfo = !!info;
  const hostState = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.status);
  const hostHello = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello);
  const acpAgents = hostHello?.acpAgents;
  const infoToolLabel = info ? sessionToolLabel(info, acpAgents, hostHello?.agents) : '';
  const connected = hostState === 'connected';
  const prewarm = useSessionPrewarm(hostId, info, connected);
  const prevLoadCtxRef = useRef('');

  useEffect(() => {
    const ctx = `${hostId}::${sideSessionId}::${connected ? 1 : 0}::${hasInfo ? 1 : 0}`;
    const ctxChanged = prevLoadCtxRef.current !== ctx;
    prevLoadCtxRef.current = ctx;
    if (connected && hasInfo) {
      if (ctxChanged) {
        void retrySessionSync(hostId, sideSessionId);
      } else if (!data.syncError && (!data.loaded || !data.subscribed)) {
        void loadSession(hostId, sideSessionId).catch(() => {});
      }
    } else if (!connected && hasInfo && !data.loaded) {
      hydrateSessionFromCache(hostId, sideSessionId).catch(() => {});
    }
  }, [hostId, sideSessionId, connected, hasInfo, data.loaded, data.subscribed, data.syncError]);

  useEffect(() => (hasInfo && visible ? registerVisibleChildSession(hostId, sideSessionId) : undefined), [hostId, sideSessionId, hasInfo, visible]);

  const pending = useMemo(() => {
    const open = new Map<string, any>();
    for (const e of data.events) {
      if (e.kind === 'permission_request') open.set(e.requestId, e);
      if (e.kind === 'permission_resolved') open.delete(e.requestId);
    }
    return [...open.values()];
  }, [data.events, data.events.length]);

  const openAsk = useMemo(() => openAsyncAsk(data.events), [data.events, data.events.length]);
  const busy = info?.status === 'running' || info?.status === 'starting';
  const alive = !!info && info.status !== 'exited' && info.status !== 'error';
  const hasMessages = useMemo(
    () => data.events.some((e) => e.kind === 'user_message' || e.kind === 'assistant_text'),
    [data.events, data.events.length],
  );
  const sideSyncState = resolveChatSyncState({
    hostStatus: hostState,
    loaded: data.loaded,
    loading: data.loading,
    hydrating: data.hydrating,
    syncing: data.syncing,
    syncError: data.syncError,
    subscribed: data.subscribed,
    contiguousSeq: data.contiguousSeq,
    maxSeq: data.maxSeq,
    infoLastSeq: info?.lastSeq,
    hasVisibleContent: hasMessages,
  });

  const answer = (requestId: string, optionId: string, answers?: QuestionAnswer[]) => {
    rpc(hostId, 'session.permission', {
      sessionId: sideSessionId,
      requestId,
      optionId,
      answers,
    }).catch(errorToast);
  };

  const sendAskReply = async (raw: string) => {
    const body = raw.trim();
    if (!body || !connected || !info) return;
    try {
      await rpc(hostId, 'session.send', { sessionId: sideSessionId, text: body });
    } catch (err) {
      errorToast(err);
    }
  };

  const stop = () => rpc(hostId, 'session.interrupt', { sessionId: sideSessionId }).catch(errorToast);

  const rename = async () => {
    if (!info) return;
    const next = await askText({ title: tx('sideChatRenameTitle'), value: info.title || '' });
    if (next == null) return;
    rpc(hostId, 'session.rename', { sessionId: sideSessionId, title: next.trim() }).catch(errorToast);
  };

  const displayTitle = info?.title?.trim() || defaultTitle || sideChatTitle(info);

  const remove = async () => {
    if (!info) {
      onDeleted();
      return;
    }
    const used = hasMessages || info.lastSeq > 0;
    if (used) {
      const ok = await askConfirm({
        title: tx('sideChatDelete'),
        message: tx('sideChatDeleteConfirm', { title: displayTitle }),
        danger: true,
      });
      if (!ok) return;
    }
    if (!(await deleteSideChatSession(hostId, parentSessionId, info))) return;
    onDeleted();
  };

  if (!info) {
    return (
      <div className="wp-side-pane">
        <div className="wp-side-empty">
          <Icon name="sideChat" size={22} />
          <div className="wp-side-empty-title">{tx('sideChatUnavailable')}</div>
          <button type="button" className="btn small" onClick={onDeleted}>
            {tx('close')}
          </button>
        </div>
      </div>
    );
  }

  return (
    <div className="wp-side-pane">
      <div className="wp-head wp-side-chat-head">
        {navBtns}
        <div className="wp-side-head-left">
          {(() => {
            const badge = resolveSessionBadge(info, hostHello?.agents, acpAgents);
            return <ToolBadge tool={badge.tool} size={15} label={badge.label} color={badge.color} />;
          })()}
          <button
            type="button"
            className="wp-side-title truncate"
            title={tx('sideChatRenameHint')}
            onDoubleClick={rename}
            onClick={rename}
          >
            {displayTitle}
          </button>
          <span className="wp-side-sub muted hide-mobile">· {tx('sideChatHiddenBadge')}</span>
        </div>
        <div className="wp-side-head-acts">
          <button
            type="button"
            className="icon-btn"
            title={tx('sideChatDelete')}
            aria-label={tx('sideChatDelete')}
            onClick={remove}
          >
            <Icon name="trash" size={14} />
          </button>
        </div>
      </div>

      <div className="wp-side-body">
        {!hasMessages && !busy && sideSyncState.phase === 'none' ? (
          <div className="wp-side-empty">
            <div className="wp-side-empty-ico">
              <Icon name="sideChat" size={20} />
            </div>
            <div className="wp-side-empty-title">{tx('sideChatEmptyTitle')}</div>
            <p className="wp-side-empty-desc">{tx('sideChatEmptyDesc', { tool: infoToolLabel })}</p>
          </div>
        ) : (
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
            onRetrySync={() => void retrySessionSync(hostId, sideSessionId)}
            onLoadOlder={(targetSeq) => loadOlder(hostId, sideSessionId, targetSeq).catch(errorToast)}
            pendingOutside
            onBringBack={hideBringBack ? undefined : (replyText) => bringSideChatToMain(hostId, parentSessionId, info, replyText)}
            onReedit={(msg) => startReeditToComposer(hostId, sideSessionId, msg)}
          />
        )}
      </div>

      {(pending.length > 0 || openAsk) && (
        <div className="wp-side-perms">
          {pending.map((p) => (
            <PermissionCard key={p.requestId} it={p} onAnswer={answer} compact />
          ))}
          {openAsk && (
            <AsyncAskCard key={openAsk.id} ask={openAsk} tool={info.tool} toolLabel={infoToolLabel} compact onSend={sendAskReply} onSkip={() => {}} />
          )}
        </div>
      )}

      <div className="composer-wrap wp-side-composer">
        <LimitDock hostId={hostId} info={info} connected={connected} />
        <Composer
          hostId={hostId}
          info={info}
          connected={connected}
          sheets={
            <>
              <BgTasks hostId={hostId} info={info} />
              <PlanDock events={data.events} busy={busy} alive={connected && alive} />
            </>
          }
          onPrewarm={prewarm}
          onInterrupt={stop}
          onRename={rename}
          placeholder={tx('sideChatPlaceholder')}
          compact
        />
        <StatusLine hostId={hostId} info={info} events={data.events} compact />
      </div>
      {visible && <MobileSubagentDrawer hostId={hostId} info={info} />}
    </div>
  );
}
