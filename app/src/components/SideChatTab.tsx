import { useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { hasAgentAuth, resolveAgentActiveAuthLabel } from '../agentAuthMenu';
import { resolveHostAgentCatalog } from '../agentCatalog';
import { useBack } from '../back';
import { deleteChatScrollState, deleteReviewPaneState } from '../chatScrollState';
import { getT, useLang } from '../i18n';
import { ensureSessionNotesMcp, useNotesState } from '../notes';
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
import { agentCaps, isAiSession, resolveAgentDisplay, resolveSessionBadge, sessionAgentId, sessionToolLabel, type QuestionAnswer, type SessionInfo } from '../types';
import { fmtCompactUsageWithContext, fmtUsage } from '../util';
import { cancelAgentAuthMenu, openAgentAuthMenu } from './AgentAuthMenu';
import { openAgentPicker } from './AgentPicker';
import { AsyncAskCard, ChatView, openAsyncAsk, PermissionCard } from './ChatView';
import { BgTasks } from './BgTasks';
import { Composer, startReeditToComposer } from './Composer';
import { Icon, sideSessionIcon, ToolBadge } from './Icon';
import { LimitDock } from './LimitDock';
import { askConfirm, askText } from './Overlay';
import { PlanDock } from './PlanDock';
import { deleteReviewMeta, getReviewMeta, ReviewSidePane } from './ReviewTab';
import { StatusLine } from './StatusLine';
import { MobileSubagentDrawer } from './SubagentTab';
import { UsageDialog } from './UsageDialog';
import { useSessionPrewarm } from './useSessionPrewarm';

export * from '../sideChat';

const tx = getT('filePanel');
const tsv = getT('sessionView');
const tap = getT('agentPicker');

/** Permanently delete a side chat (or review side chat) and clear any client-side review tracking attached to it */
export async function deleteSideChatSession(
  hostId: string,
  parentSessionId: string | undefined,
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
    if (parentSessionId && getActiveReviewId(hostId, parentSessionId) === info.id) {
      setActiveReviewId(hostId, parentSessionId, null);
    }
  }
  return true;
}

export interface SideChatMenuEntry {
  hostId: string;
  info: SessionInfo;
  hostLabel?: string;
}

export interface SideChatsMenuProps {
  hostId: string;
  /** Present in SessionView; omitted for standalone side-chat hosts (e.g. Notes). */
  parent?: SessionInfo;
  sideChats: SessionInfo[];
  /** Optional multi-host entries (used by Notes when copilot side chats span multiple hosts). */
  entries?: SideChatMenuEntry[];
  /** Currently active side-chat key (`skey(hostId, id)` or `id`) to highlight in the list. */
  activeSideKey?: string;
  /** Default agent ID when creating a new side chat without `parent`. */
  defaultAgentId?: string;
  /** Restrict "Other Agents" picker to MCP-capable AI agents (e.g. Notes `yi_notes` MCP). */
  requireMcp?: boolean;
  /** Optional footer note displayed inside the secondary AgentPicker. */
  agentPickerFooterNote?: string;
  /** Render per-row Agent ToolBadge instead of generic sideChat icon. */
  showToolBadges?: boolean;
  /** Optional custom delete callback; defaults to `deleteSideChatSession`. */
  onDeleteSideChat?: (entry: SideChatMenuEntry) => Promise<boolean>;
  connected: boolean;
  anchor: { right?: number; left?: number; bottom: number };
  triggerEl?: HTMLElement | null;
  onClose: () => void;
  onOpenSideChat: (sc: SessionInfo, hostId: string) => void;
  onCreateSideChat: (agent?: string) => void;
}

/** Reactive dropdown menu for side chats: supports switching, creating, and inline quick-deleting */
export function SideChatsMenu({
  hostId,
  parent,
  sideChats,
  entries,
  activeSideKey,
  defaultAgentId,
  requireMcp = false,
  agentPickerFooterNote,
  showToolBadges = false,
  onDeleteSideChat,
  connected,
  anchor,
  triggerEl,
  onClose,
  onOpenSideChat,
  onCreateSideChat,
}: SideChatsMenuProps) {
  useLang();
  const hosts = useStore((s) => s.hosts);
  const menuRef = useRef<HTMLDivElement>(null);
  const handedOffRef = useRef(false);
  const prevFocusRef = useRef<HTMLElement | null>(null);
  const [confirmKey, setConfirmKey] = useState<string | null>(null);
  const [deletingKeys, setDeletingKeys] = useState<string[]>([]);
  const [pos, setPos] = useState(() => ({
    left: anchor.left !== undefined ? Math.max(4, anchor.left) : Math.max(4, (anchor.right ?? 344) - 340),
    top: anchor.bottom,
  }));

  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const confirmKeyRef = useRef(confirmKey);
  confirmKeyRef.current = confirmKey;

  const resolvedEntries = useMemo<SideChatMenuEntry[]>(
    () => entries ?? sideChats.map((info) => ({ hostId, info })),
    [entries, hostId, sideChats],
  );

  // Freeze row order while open: the store re-sorts sessions by updatedAt on every status
  // change, which would otherwise slide a different delete button under the pointer
  const orderRef = useRef<string[]>([]);
  const ordered = useMemo(() => {
    const byKey = new Map(resolvedEntries.map((e) => [skey(e.hostId, e.info.id), e]));
    const keys = orderRef.current.filter((k) => byKey.has(k));
    for (const e of resolvedEntries) {
      const k = skey(e.hostId, e.info.id);
      if (!keys.includes(k)) keys.push(k);
    }
    orderRef.current = keys;
    return keys.map((k) => ({ key: k, entry: byKey.get(k)! }));
  }, [resolvedEntries]);

  // Keep the menu aligned with the trigger edge while clamping inside the viewport
  useLayoutEffect(() => {
    const el = menuRef.current;
    if (!el) return;
    const r = el.getBoundingClientRect();
    const rawLeft = anchor.left !== undefined ? anchor.left : (anchor.right ?? r.width + 4) - r.width;
    setPos({
      left: Math.max(4, Math.min(rawLeft, window.innerWidth - r.width - 4)),
      top: Math.max(4, Math.min(anchor.bottom, window.innerHeight - r.height - 4)),
    });
  }, [anchor.left, anchor.right, anchor.bottom, resolvedEntries.length, confirmKey]);

  useEffect(() => {
    if (resolvedEntries.length === 0) onCloseRef.current();
  }, [resolvedEntries.length]);

  useEffect(() => {
    if (confirmKey && !resolvedEntries.some((e) => skey(e.hostId, e.info.id) === confirmKey)) {
      setConfirmKey(null);
    }
  }, [resolvedEntries, confirmKey]);

  // Auto-dismiss pending inline confirmation after inactivity
  useEffect(() => {
    if (!confirmKey) return;
    const k = confirmKey;
    const timer = window.setTimeout(() => {
      setConfirmKey((cur) => (cur === k ? null : cur));
    }, 3500);
    return () => window.clearTimeout(timer);
  }, [confirmKey]);

  // LIFO back-button order: cancel inline confirm first, then close the menu
  useBack(true, onClose);
  useBack(confirmKey !== null, () => setConfirmKey(null));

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
    prevConfirmRef.current = confirmKey;
    if (confirmKey) {
      menuRef.current?.querySelector<HTMLElement>('.scm-row.confirming .scm-cancel-btn')?.focus();
    } else if (prev && (!document.activeElement || document.activeElement === document.body)) {
      const rowDel = menuRef.current?.querySelector<HTMLElement>(
        `.scm-row[data-skey="${CSS.escape(prev)}"] .scm-del:not(:disabled)`,
      );
      (rowDel ?? menuRef.current?.querySelector<HTMLElement>('button:not(:disabled)'))?.focus();
    }
  }, [confirmKey]);

  const onMenuKeyDown = (e: React.KeyboardEvent) => {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    const btns = [...(menuRef.current?.querySelectorAll<HTMLElement>('button:not(:disabled)') ?? [])];
    if (!btns.length) return;
    e.preventDefault();
    const i = btns.indexOf(document.activeElement as HTMLElement);
    btns[e.key === 'ArrowDown' ? (i + 1) % btns.length : (i - 1 + btns.length) % btns.length]?.focus();
  };

  // A quick delete disables/removes the focused trash button without touching confirmKey:
  // recover focus so arrow-key navigation keeps working across consecutive deletes
  useEffect(() => {
    if (document.activeElement && document.activeElement !== document.body) return;
    menuRef.current?.querySelector<HTMLElement>('button:not(:disabled)')?.focus();
  }, [deletingKeys, resolvedEntries]);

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
      if (confirmKeyRef.current) setConfirmKey(null);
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

  const isEntryConnected = (entryHostId: string) =>
    entries ? hosts.some((h) => h.config.id === entryHostId && h.status.status === 'connected') : connected;

  const performDelete = async (entry: SideChatMenuEntry, onlyIfUnused = false) => {
    const k = skey(entry.hostId, entry.info.id);
    if (!isEntryConnected(entry.hostId) || deletingKeys.includes(k)) return;
    setDeletingKeys((prev) => (prev.includes(k) ? prev : [...prev, k]));
    setConfirmKey((cur) => (cur === k ? null : cur));
    try {
      if (onlyIfUnused) {
        // The client snapshot can lag a just-sent message: the server's full index has the final say
        const used = await rpc<{ items?: unknown[] }>(entry.hostId, 'session.userMessages', {
          sessionId: entry.info.id,
        })
          .then((r) => (r.items ?? []).length > 0)
          .catch(() => false);
        if (used) return;
      }
      if (onDeleteSideChat) {
        await onDeleteSideChat(entry);
      } else {
        await deleteSideChatSession(entry.hostId, parent?.id, entry.info);
      }
    } finally {
      setDeletingKeys((prev) => prev.filter((id) => id !== k));
    }
  };

  const onTrashClick = (entry: SideChatMenuEntry) => {
    const k = skey(entry.hostId, entry.info.id);
    if (!isEntryConnected(entry.hostId) || deletingKeys.includes(k)) return;
    const isReview = !!(entry.info.review || getReviewMeta(entry.info.id));
    if (!sideChatNeedsDeleteConfirm(entry.hostId, entry.info, isReview)) {
      void performDelete(entry, true);
    } else {
      setConfirmKey(k);
    }
  };

  const primaryAgentId = parent ? sessionAgentId(parent) : (defaultAgentId || null);
  const hostHello = hosts.find((h) => h.config.id === hostId)?.status.hello;
  const hostAcpAgents = hostHello?.acpAgents;
  const hostAgentsList = hostHello?.agents;
  const primaryAgentLabel = parent
    ? sessionToolLabel(parent, hostAcpAgents, hostAgentsList)
    : primaryAgentId
      ? resolveAgentDisplay(primaryAgentId, hostAgentsList, hostAcpAgents).label
      : '';
  const otherAgents = useMemo(
    () =>
      resolveHostAgentCatalog(hostHello).filter(
        (a) =>
          a.category === 'ai' &&
          a.enabled &&
          a.available &&
          a.capabilities.structured &&
          (!requireMcp || a.capabilities.mcp) &&
          a.id !== primaryAgentId,
      ),
    [hostHello, primaryAgentId, requireMcp],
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
        {ordered.map(({ key: rowKey, entry }) => {
          const sc = entry.info;
          const entryHello = hosts.find((h) => h.config.id === entry.hostId)?.status.hello;
          const label = sideChatTitle(sc);
          const baseHint = sideChatMenuHint(sc, label, entryHello?.acpAgents, entryHello?.agents);
          const hint = [entry.hostLabel, baseHint].filter(Boolean).join(' · ');
          const isReview = !!(sc.review || getReviewMeta(sc.id));
          const busy = isSideChatBusy(sc);
          const attn = sc.pendingPermissions > 0 || sc.status === 'waiting-permission';
          const running = sc.status === 'running' || sc.status === 'starting';
          const confirming = confirmKey === rowKey;
          const deleting = deletingKeys.includes(rowKey);
          const isActive = !!activeSideKey && (activeSideKey === rowKey || activeSideKey === sc.id);
          const rowConnected = isEntryConnected(entry.hostId);
          const badge = showToolBadges ? resolveSessionBadge(sc, entryHello?.agents, entryHello?.acpAgents) : null;
          return (
            <div
              key={rowKey}
              data-sid={sc.id}
              data-skey={rowKey}
              className={`scm-row ${isActive ? 'active' : ''} ${confirming ? 'confirming' : ''} ${deleting ? 'deleting' : ''}`}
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
                    setConfirmKey(null);
                    return;
                  }
                  onClose();
                  onOpenSideChat(sc, entry.hostId);
                }}
              >
                <span className="ctx-icon">
                  {badge && !isReview ? (
                    <ToolBadge tool={badge.tool} size={14} label={badge.label} color={badge.color} />
                  ) : (
                    <Icon name={sideSessionIcon(isReview)} size={14} />
                  )}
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
                    disabled={!rowConnected || deleting}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => void performDelete(entry)}
                  >
                    {busy ? tsv('stopAndDeleteSideChat') : tsv('confirmDeleteSideChat')}
                  </button>
                  <button
                    type="button"
                    className="scm-cancel-btn"
                    title={tsv('cancelDeleteSideChat')}
                    aria-label={tsv('cancelDeleteSideChat')}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => setConfirmKey(null)}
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
                    disabled={!rowConnected || deleting}
                    title={deleting ? tsv('deletingSideChat') : tsv('deleteSideChat')}
                    aria-label={tsv('deleteSideChat')}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => onTrashClick(entry)}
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
          disabled={!connected || (!primaryAgentId && !parent)}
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
          {primaryAgentLabel && <span className="ctx-hint">{primaryAgentLabel}</span>}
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
              const alignRight = anchor.left === undefined;
              onClose();
              openAgentPicker({
                items: otherAgents,
                align: alignRight ? 'right' : 'left',
                ...(agentPickerFooterNote ? { footerNote: agentPickerFooterNote } : {}),
                ...(validTrigger
                  ? { anchorEl: validTrigger }
                  : { point: { clientX: alignRight ? (anchor.right ?? 0) : (anchor.left ?? 0), clientY: anchor.bottom } }),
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
  const notesMcpSpec = useNotesState((s) => s.bootstrap?.mcpSpec ?? null);
  useEffect(() => {
    if (!connected || !info || !notesMcpSpec) return;
    void ensureSessionNotesMcp(hostId, info);
  }, [connected, hostId, info?.id, info?.mode, info?.tool, info?.agent, info?.acpAgentId, info?.clientMcp, notesMcpSpec]);
  const [usageOpen, setUsageOpen] = useState(false);
  const [mobileViewport, setMobileViewport] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 760px)').matches
      : false,
  );
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 760px)');
    const sync = () => setMobileViewport(mq.matches);
    sync();
    mq.addEventListener('change', sync);
    return () => mq.removeEventListener('change', sync);
  }, []);
  const infoCaps = useMemo(() => agentCaps(info ?? null, hostHello?.agents), [info, hostHello?.agents]);
  const canSwitchAuth = !!info && hasAgentAuth(infoCaps);
  const authCtxRef = useRef({ mounted: true, hostId, sessionId: sideSessionId, visible });
  authCtxRef.current = { mounted: true, hostId, sessionId: sideSessionId, visible };
  useEffect(
    () => () => {
      authCtxRef.current.mounted = false;
      cancelAgentAuthMenu();
    },
    [],
  );
  useEffect(() => {
    cancelAgentAuthMenu();
    setUsageOpen(false);
  }, [hostId, sideSessionId]);
  useEffect(() => {
    if (!visible) {
      cancelAgentAuthMenu();
      setUsageOpen(false);
    }
  }, [visible]);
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
    hasMore: data.hasMore,
    loadingOlder: data.loadingOlder,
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
        </div>
        <div className="wp-side-head-acts">
          {canSwitchAuth && (
            <button
              type="button"
              className="wp-side-meta-btn"
              disabled={!connected}
              title={tsv('switchAccountTitle')}
              onClick={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                const agentId = sessionAgentId(info) ?? info.tool;
                const snapHost = hostId;
                const snapSid = info.id;
                void openAgentAuthMenu({
                  hostId: snapHost,
                  agentId,
                  legacyTool: info.tool,
                  caps: infoCaps,
                  anchor: { clientX: r.left, clientY: r.bottom + 4 },
                  session: info,
                  isValid: () =>
                    authCtxRef.current.mounted &&
                    authCtxRef.current.visible &&
                    authCtxRef.current.hostId === snapHost &&
                    authCtxRef.current.sessionId === snapSid,
                  manageLabel: tsv('manageAccounts'),
                });
              }}
            >
              <Icon name="key" size={11} />
              <span className="truncate hide-mobile">
                {resolveAgentActiveAuthLabel({
                  caps: infoCaps,
                  agents: hostHello?.agents,
                  tools: hostHello?.tools,
                  agentId: sessionAgentId(info) ?? info.tool,
                  legacyTool: info.tool,
                  sessionAccountLabel: info.accountLabel,
                  defaultLabel: tsv('defaultAccount'),
                })}
              </span>
            </button>
          )}
          {isAiSession(info) && (() => {
            const fullUsage = fmtUsage(info.usage);
            const shortUsage = fmtCompactUsageWithContext(info.usage, info.contextPercent);
            const ctxTip =
              info.contextPercent != null && Number.isFinite(info.contextPercent)
                ? `${tsv('context')} ${Math.round(info.contextPercent)}%`
                : '';
            const usageTitle = [tsv('viewSessionUsageAndAccount'), fullUsage, ctxTip].filter(Boolean).join(' · ');
            return (
              <button
                type="button"
                className="wp-side-meta-btn wp-side-usage-btn"
                title={usageTitle}
                aria-label={tsv('usage')}
                onClick={() => setUsageOpen(true)}
              >
                <Icon name="chart" size={12} />
                {shortUsage && <span className="hide-mobile">{shortUsage}</span>}
              </button>
            );
          })()}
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
        {mobileViewport && (
          <StatusLine
            hostId={hostId}
            info={info}
            events={data.events}
            compact
            onClick={isAiSession(info) ? () => setUsageOpen(true) : undefined}
          />
        )}
      </div>
      {visible && <MobileSubagentDrawer hostId={hostId} info={info} />}
      {visible && usageOpen && <UsageDialog hostId={hostId} info={info} onClose={() => setUsageOpen(false)} />}
    </div>
  );
}
