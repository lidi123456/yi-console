// Notes AI Side-Chat Pane (Desktop right dock + Mobile bottom sheet).
// Supports multiple standalone Yi Console AI side-chat sessions (`sideChat: true`, hidden from
// the main sidebar) linked to the active note (`role: 'copilot'`), aligned with SessionView's
// SideChatsMenu + instant-create flow, with in-place account switching, UsageDialog quota view,
// automatic Notes vault workspace mounting, selection context pills, and per-session Confirm/Direct policy.

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { hasAgentAuth, resolveAgentActiveAuthLabel } from '../../agentAuthMenu';
import { getAgentMru, queryAgentCatalog, recordAgentUse, resolveHostAgentCatalog } from '../../agentCatalog';
import { useBack } from '../../back';
import { mapHost, unmapHost } from '../../bots';
import { extractNoteImageRefs, serializeContextMessage, type ContextRefInput } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import {
  dismissNoteActivity,
  ensureSessionNotesMcp,
  getSideChatNotesClientMcp,
  notesCall,
  useNotesState,
  type NoteDetail,
  type PendingWrite,
} from '../../notes';
import { inheritPermMode } from '../../perm';
import { resolveChatSyncState } from '../../sessionStream';
import { defaultSidePerm, isSideChatBusy, sideChatHasMessages, sideChatTitle } from '../../sideChat';
import {
  agentCapsOf,
  errorToast,
  hostAgents,
  hydrateSessionFromCache,
  loadOlder,
  loadSession,
  onAccountsUpdated,
  openNewSession,
  registerVisibleChildSession,
  retrySessionSync,
  skey,
  toast,
  useSessionData,
  useStore,
} from '../../store';
import { rpc } from '../../transport';
import {
  agentCaps,
  isAiSession,
  resolveAgentDisplay,
  resolveSessionBadge,
  sessionAgentId,
  sessionToolLabel,
  splitAgentId,
  type AgentId,
  type QuestionAnswer,
  type SessionInfo,
  type ToolAccountsSummary,
} from '../../types';
import { fmtCompactUsageWithContext, fmtUsage, lsGet, lsSet } from '../../util';
import { cancelAgentAuthMenu, openAgentAuthMenu } from '../AgentAuthMenu';
import { AgentPicker, openAgentPicker } from '../AgentPicker';
import { BgTasks } from '../BgTasks';
import { AsyncAskCard, ChatView, openAsyncAsk, PermissionCard } from '../ChatView';
import { Composer, startReeditToComposer } from '../Composer';
import { Icon, StatusSpinner, ToolBadge } from '../Icon';
import { LimitDock } from '../LimitDock';
import { prefModel, PREFS_KEY, type ToolPrefs } from '../NewSession';
import { askConfirm, askText, openMenu, type MenuItem } from '../Overlay';
import { PlanDock } from '../PlanDock';
import {
  deleteSideChatSession,
  SideChatsMenu,
  type SideChatMenuEntry,
} from '../SideChatTab';
import { MobileSubagentDrawer } from '../SubagentTab';
import { UsageDialog } from '../UsageDialog';
import { useSessionPrewarm } from '../useSessionPrewarm';
import {
  buildCopilotContextPayload,
  buildCopilotSystemPrompt,
  buildPromoteSessionBody,
  computeNotebookPendingDiffSummary,
  resolveNoteDocKind,
  type NoteCopilotPolicy,
} from './noteCopilotContext';
import { computeNoteDiff } from './noteDiff';
import type { NoteSelectionContext } from './NoteEditor';

const t = getT('notes');
const txNs = getT('newSession');
const tap = getT('agentPicker');
const txSv = getT('sessionView');
const txFp = getT('filePanel');

export type { NoteCopilotPolicy };

// Remember the last active copilot side chat per note across tab/note switches.
const lastActiveSideByNote = new Map<string, { hostId: string; sessionId: string }>();
// Remember per-side-chat write policy overrides in memory so switching side chats keeps each policy.
const policyBySideKey = new Map<string, NoteCopilotPolicy>();

function getDefaultPolicy(): NoteCopilotPolicy {
  return lsGet<string>('notes-copilot-policy', 'confirm') === 'direct' ? 'direct' : 'confirm';
}

export interface NoteAiSidePaneProps {
  detail: NoteDetail;
  src: string;
  mobile?: boolean;
  embedded?: boolean;
  width?: number;
  selection: NoteSelectionContext | null;
  onClearSelection: () => void;
  pendingWrite: PendingWrite | null;
  pendingProposedRaw: string | null;
  onAcceptPending: () => void;
  onRejectPending: () => void;
  onUndoActivity: (undoId: string, actId: string) => void;
  onClose: () => void;
}

export function NoteAiSidePane({
  detail,
  src,
  mobile = false,
  embedded = false,
  width,
  selection,
  onClearSelection,
  pendingWrite,
  pendingProposedRaw,
  onAcceptPending,
  onRejectPending,
  onUndoActivity,
  onClose,
}: NoteAiSidePaneProps) {
  useLang();
  useBack(mobile, onClose);

  const hosts = useStore((s) => s.hosts);
  const sessionsByHost = useStore((s) => s.sessions);
  const activities = useNotesState((s) => s.activities);
  const activeVault = useNotesState(
    (s) => s.bootstrap?.vaults.find((v) => v.id === detail.meta.vaultId) ?? null,
  );
  const vaultRootPath = activeVault?.rootPath?.trim() || '';

  const noteKey = `${src}::${detail.meta.vaultId}::${detail.meta.path}`;
  const noteKeyRef = useRef(noteKey);
  noteKeyRef.current = noteKey;

  const [defaultPolicy, setDefaultPolicy] = useState<NoteCopilotPolicy>(getDefaultPolicy);
  const [policyTick, setPolicyTick] = useState(0);
  const [sheetExpanded, setSheetExpanded] = useState(false);
  const [creating, setCreating] = useState(false);
  const [usageOpen, setUsageOpen] = useState(false);
  const [sideMenuAnchor, setSideMenuAnchor] = useState<{ left: number; bottom: number } | null>(null);
  const sideTriggerRef = useRef<HTMLButtonElement>(null);

  const connectedHosts = useMemo(
    () => hosts.filter((h) => h.status.status === 'connected'),
    [hosts],
  );
  const connectedAiHosts = useMemo(
    () =>
      connectedHosts.filter(
        (h) =>
          queryAgentCatalog(resolveHostAgentCatalog(h.status.hello), {
            requireAvailable: true,
            requireEnabled: true,
            requireStructured: true,
            requireMcp: true,
            category: 'ai',
          }).flat.length > 0,
      ),
    [connectedHosts],
  );
  const multiHost = connectedAiHosts.length > 1;

  // The host that owns the notes vault filesystem (local desktop, or mapped paired desktop when remote).
  const vaultOwnerHostId = useMemo(() => {
    const knownHost = (id: string) => hosts.some((h) => h.config.id === id);
    if (src) return mapHost(src, 'local', knownHost) ?? null;
    return hosts.find((h) => h.config.kind === 'local')?.config.id ?? null;
  }, [hosts, src]);

  // Prefer the vault-owning host when it has an available MCP AI agent so `cwd` mounts the notes vault directly.
  const defaultHostId = useMemo(() => {
    if (vaultOwnerHostId && connectedAiHosts.some((h) => h.config.id === vaultOwnerHostId)) {
      return vaultOwnerHostId;
    }
    return connectedAiHosts[0]?.config.id ?? connectedHosts[0]?.config.id ?? '';
  }, [vaultOwnerHostId, connectedAiHosts, connectedHosts]);

  const [pickedHostId, setPickedHostId] = useState<string>('');
  const [pickedTool, setPickedTool] = useState<AgentId | ''>('');
  const [activeRef, setActiveRef] = useState<{ hostId: string; sessionId: string } | null>(null);
  // Keep a freshly created session immediately renderable before `notes.links.add` refreshes `detail.meta.sessions`.
  const [optimistic, setOptimistic] = useState<{ noteKey: string; hostId: string; info: SessionInfo } | null>(null);

  const hostId =
    pickedHostId && connectedHosts.some((h) => h.config.id === pickedHostId)
      ? pickedHostId
      : defaultHostId;
  const targetHostHello = useMemo(
    () => (hostId ? hosts.find((h) => h.config.id === hostId)?.status.hello : undefined),
    [hostId, hosts],
  );
  const availableAgents = useMemo(
    () =>
      hostId
        ? queryAgentCatalog(resolveHostAgentCatalog(targetHostHello), {
            requireAvailable: true,
            requireEnabled: true,
            requireStructured: true,
            requireMcp: true,
            category: 'ai',
          }).flat
        : [],
    [hostId, targetHostHello],
  );
  const tool: AgentId | '' = useMemo(() => {
    if (!availableAgents.length) return '';
    const availableIds = new Set(availableAgents.map((a) => a.id));
    if (pickedTool && availableIds.has(pickedTool)) return pickedTool;
    const mruHit = getAgentMru().find((id) => availableIds.has(id));
    if (mruHit) return mruHit;
    const last = lsGet<string>('last-tool', '');
    const lastAcp = lsGet<string>('last-acp-agent-id', '');
    const legacyId = last === 'acp' && lastAcp ? `acp:${lastAcp}` : last;
    if (legacyId && availableIds.has(legacyId)) return legacyId;
    return availableAgents[0]?.id ?? '';
  }, [availableAgents, pickedTool]);

  // Mount the notes vault root when running on the vault-owning host; on remote hosts fall back to host home
  // so we never mount an unrelated project repository or fail with `fs.dirNotFound`.
  const resolveWorkspaceCwd = useCallback(
    (targetHostId: string): string => {
      if (targetHostId === vaultOwnerHostId && vaultRootPath) {
        return vaultRootPath;
      }
      return hosts.find((h) => h.config.id === targetHostId)?.status.hello?.home || '~';
    },
    [hosts, vaultOwnerHostId, vaultRootPath],
  );

  // Resolve ALL live `copilot` side chats linked to the active note (most recent first).
  const liveSideChats = useMemo<SideChatMenuEntry[]>(() => {
    const knownHost = (id: string) => hosts.some((h) => h.config.id === id);
    const seen = new Set<string>();
    const out: SideChatMenuEntry[] = [];
    const pushEntry = (localHost: string, info: SessionInfo) => {
      const k = skey(localHost, info.id);
      if (seen.has(k)) return;
      seen.add(k);
      const hName = multiHost ? hosts.find((h) => h.config.id === localHost)?.config.name : undefined;
      out.push({ hostId: localHost, info, ...(hName ? { hostLabel: hName } : {}) });
    };
    if (optimistic && optimistic.noteKey === noteKey) {
      const storeHit = (sessionsByHost[optimistic.hostId] ?? []).find((s) => s.id === optimistic.info.id);
      pushEntry(optimistic.hostId, storeHit ?? optimistic.info);
    }
    for (const l of detail.meta.sessions) {
      if (l.role !== 'copilot') continue;
      const localHost = src ? mapHost(src, l.hostId, knownHost) ?? l.hostId : l.hostId;
      const info = (sessionsByHost[localHost] ?? []).find((s) => s.id === l.sessionId);
      if (info) pushEntry(localHost, info);
    }
    return out;
  }, [detail.meta.sessions, hosts, multiHost, noteKey, optimistic, sessionsByHost, src]);

  // Clear optimistic snapshot once the backend link has arrived in `detail.meta.sessions`.
  useEffect(() => {
    if (!optimistic) return;
    if (optimistic.noteKey !== noteKey) {
      setOptimistic(null);
      return;
    }
    const knownHost = (id: string) => hosts.some((h) => h.config.id === id);
    const linked = detail.meta.sessions.some((l) => {
      if (l.role !== 'copilot' || l.sessionId !== optimistic.info.id) return false;
      const localHost = src ? mapHost(src, l.hostId, knownHost) ?? l.hostId : l.hostId;
      return localHost === optimistic.hostId;
    });
    const inStore = (sessionsByHost[optimistic.hostId] ?? []).some((s) => s.id === optimistic.info.id);
    if (linked && inStore) setOptimistic(null);
  }, [detail.meta.sessions, hosts, noteKey, optimistic, sessionsByHost, src]);

  const selectSideChat = useCallback(
    (targetHostId: string, targetSessionId: string) => {
      const ref = { hostId: targetHostId, sessionId: targetSessionId };
      lastActiveSideByNote.set(noteKeyRef.current, ref);
      setActiveRef(ref);
      setUsageOpen(false);
    },
    [],
  );

  // Reset transient UI state when switching notes, and restore the remembered or latest side chat.
  const prevNoteKeyRef = useRef('');
  useEffect(() => {
    const noteChanged = prevNoteKeyRef.current !== noteKey;
    if (noteChanged) {
      prevNoteKeyRef.current = noteKey;
      setSideMenuAnchor(null);
      setUsageOpen(false);
      setOptimistic(null);
      const remembered = lastActiveSideByNote.get(noteKey);
      if (remembered && liveSideChats.some((e) => e.hostId === remembered.hostId && e.info.id === remembered.sessionId)) {
        setActiveRef(remembered);
      } else if (liveSideChats.length > 0) {
        const first = { hostId: liveSideChats[0].hostId, sessionId: liveSideChats[0].info.id };
        lastActiveSideByNote.set(noteKey, first);
        setActiveRef(first);
      } else {
        setActiveRef(null);
      }
      return;
    }

    // Same note: keep current selection if still alive; otherwise fall back cleanly.
    if (activeRef) {
      const stillAlive = liveSideChats.some(
        (e) => e.hostId === activeRef.hostId && e.info.id === activeRef.sessionId,
      );
      if (!stillAlive) {
        if (liveSideChats.length > 0) {
          const fallback = { hostId: liveSideChats[0].hostId, sessionId: liveSideChats[0].info.id };
          lastActiveSideByNote.set(noteKey, fallback);
          setActiveRef(fallback);
        } else {
          lastActiveSideByNote.delete(noteKey);
          setActiveRef(null);
          setUsageOpen(false);
        }
      }
      return;
    }

    if (liveSideChats.length > 0) {
      const remembered = lastActiveSideByNote.get(noteKey);
      const hit = remembered
        ? liveSideChats.find((e) => e.hostId === remembered.hostId && e.info.id === remembered.sessionId)
        : undefined;
      const next = hit
        ? { hostId: hit.hostId, sessionId: hit.info.id }
        : { hostId: liveSideChats[0].hostId, sessionId: liveSideChats[0].info.id };
      lastActiveSideByNote.set(noteKey, next);
      setActiveRef(next);
    }
  }, [noteKey, liveSideChats, activeRef]);

  useEffect(() => {
    if (liveSideChats.length === 0) setSideMenuAnchor(null);
  }, [liveSideChats.length]);

  const activeInfo: SessionInfo | undefined = useMemo(() => {
    if (!activeRef) return undefined;
    const fromStore = (sessionsByHost[activeRef.hostId] ?? []).find((s) => s.id === activeRef.sessionId);
    if (fromStore) return fromStore;
    if (optimistic && optimistic.noteKey === noteKey && optimistic.hostId === activeRef.hostId && optimistic.info.id === activeRef.sessionId) {
      return optimistic.info;
    }
    return undefined;
  }, [activeRef, noteKey, optimistic, sessionsByHost]);

  const activeKey = activeRef ? skey(activeRef.hostId, activeRef.sessionId) : '__none__';
  const policy: NoteCopilotPolicy = useMemo(() => {
    void policyTick;
    if (activeRef) return policyBySideKey.get(activeKey) ?? defaultPolicy;
    return defaultPolicy;
  }, [activeRef, activeKey, defaultPolicy, policyTick]);

  // Keep per-session policy synced to backend whenever active copilot session or toggle changes
  useEffect(() => {
    if (!activeRef) return;
    const desktopHost = src ? unmapHost(src, activeRef.hostId) ?? activeRef.hostId : activeRef.hostId;
    void notesCall(
      'notes.sessionPolicy.set',
      { hostId: desktopHost, sessionId: activeRef.sessionId, policy },
      src,
    ).catch(() => {});
  }, [activeRef, policy, src]);

  const data = useSessionData(activeKey, !!activeInfo);
  const activeHostState = useStore((s) =>
    activeRef ? s.hosts.find((h) => h.config.id === activeRef.hostId)?.status.status : undefined,
  );
  const connected = activeRef ? activeHostState === 'connected' : connectedHosts.length > 0;
  const prewarm = useSessionPrewarm(activeRef?.hostId, activeInfo, connected);
  const notesMcpSpec = useNotesState((s) => s.bootstrap?.mcpSpec ?? null);

  useEffect(() => {
    if (!activeRef || !activeInfo || !connected || !notesMcpSpec) return;
    void ensureSessionNotesMcp(activeRef.hostId, activeInfo);
  }, [activeRef, activeInfo, connected, notesMcpSpec]);

  const effectiveHostId = activeRef ? activeRef.hostId : hostId;
  const effectiveHostHello = useStore((s) =>
    effectiveHostId ? s.hosts.find((h) => h.config.id === effectiveHostId)?.status.hello : undefined,
  );
  const effectiveAgentsList = effectiveHostHello?.agents;
  const effectiveAcpAgents = effectiveHostHello?.acpAgents;
  const effectiveToolsList = effectiveHostHello?.tools;
  const effectiveTool: AgentId | '' = activeInfo ? (sessionAgentId(activeInfo) ?? activeInfo.tool) : tool;
  const effectiveAvailableAgents = useMemo(
    () =>
      effectiveHostId
        ? queryAgentCatalog(resolveHostAgentCatalog(effectiveHostHello), {
            requireAvailable: true,
            requireEnabled: true,
            requireStructured: true,
            requireMcp: true,
            category: 'ai',
          }).flat
        : [],
    [effectiveHostHello, effectiveHostId],
  );

  const authCtxRef = useRef({
    mounted: true,
    hostId: effectiveHostId,
    agentId: effectiveTool,
    sessionId: activeInfo?.id ?? null,
  });
  authCtxRef.current = {
    mounted: true,
    hostId: effectiveHostId,
    agentId: effectiveTool,
    sessionId: activeInfo?.id ?? null,
  };
  useEffect(
    () => () => {
      authCtxRef.current.mounted = false;
      cancelAgentAuthMenu();
    },
    [],
  );
  useEffect(() => {
    cancelAgentAuthMenu();
  }, [effectiveHostId, effectiveTool, activeInfo?.id]);

  const effectiveCaps = useMemo(
    () => agentCaps(activeInfo ?? (effectiveTool || null), effectiveAgentsList),
    [activeInfo, effectiveTool, effectiveAgentsList],
  );
  const canPickAccount = !!effectiveHostId && !!effectiveTool && hasAgentAuth(effectiveCaps);

  const [accountSummary, setAccountSummary] = useState<ToolAccountsSummary | null>(null);
  const [accountId, setAccountId] = useState<string>('');

  // Load agent accounts (matches NewSession & SessionView) and stay synced on account manager changes
  useEffect(() => {
    setAccountSummary(null);
    setAccountId('');
    if (!effectiveHostId || !connected || !effectiveTool || effectiveCaps.authMode !== 'accounts') return;
    let alive = true;
    const loadAccs = () => {
      const { tool: legacyTool } = splitAgentId(effectiveTool);
      rpc<{ agents?: ToolAccountsSummary[]; tools: ToolAccountsSummary[] }>(effectiveHostId, 'agents.accounts.list', {
        agent: effectiveTool,
        tool: legacyTool,
        checkNative: false,
      })
        .then((r) => {
          if (!alive) return;
          const sum = (r.agents ?? r.tools)?.[0] ?? null;
          setAccountSummary(sum);
          setAccountId((cur) => {
            if (cur && sum?.accounts.some((a) => a.id === cur)) return cur;
            return sum?.activeAccountId ?? '';
          });
        })
        .catch(() => alive && setAccountSummary(null));
    };
    loadAccs();
    const off = onAccountsUpdated((h, updatedTool) => {
      if (h === effectiveHostId && (!updatedTool || updatedTool === effectiveTool)) loadAccs();
    });
    return () => {
      alive = false;
      off();
    };
  }, [effectiveHostId, effectiveTool, effectiveCaps.authMode, connected]);

  const prevLoadCtxRef = useRef('');
  useEffect(() => {
    const ctx = `${activeRef?.hostId ?? ''}::${activeRef?.sessionId ?? ''}::${connected ? 1 : 0}::${activeInfo ? 1 : 0}`;
    const ctxChanged = prevLoadCtxRef.current !== ctx;
    prevLoadCtxRef.current = ctx;
    if (activeRef && connected && activeInfo) {
      if (ctxChanged) {
        void retrySessionSync(activeRef.hostId, activeRef.sessionId);
      } else if (!data.syncError && (!data.loaded || !data.subscribed)) {
        void loadSession(activeRef.hostId, activeRef.sessionId).catch(() => {});
      }
    } else if (activeRef && !connected && activeInfo && !data.loaded) {
      hydrateSessionFromCache(activeRef.hostId, activeRef.sessionId).catch(() => {});
    }
  }, [activeRef, connected, activeInfo, data.loaded, data.subscribed, data.syncError]);

  useEffect(() => {
    if (activeRef && activeInfo) {
      return registerVisibleChildSession(activeRef.hostId, activeRef.sessionId);
    }
  }, [activeRef, activeInfo]);

  const pendingPerms = useMemo(() => {
    const open = new Map<string, any>();
    for (const e of data.events) {
      if (e.kind === 'permission_request') open.set(e.requestId, e);
      if (e.kind === 'permission_resolved') open.delete(e.requestId);
    }
    return [...open.values()];
  }, [data.events, data.events.length]);

  const rawAsk = useMemo(() => openAsyncAsk(data.events), [data.events, data.events.length]);
  const skipKey = activeRef ? `asyncAskSkipped:${activeRef.hostId}:${activeRef.sessionId}` : '';
  const [skippedAsks, setSkippedAsks] = useState<string[]>(() => (skipKey ? lsGet<string[]>(skipKey, []) : []));
  useEffect(() => {
    setSkippedAsks(skipKey ? lsGet<string[]>(skipKey, []) : []);
  }, [skipKey]);
  const skipAsk = (id: string) => {
    if (!skipKey) return;
    const next = [...skippedAsks.filter((x) => x !== id), id].slice(-50);
    setSkippedAsks(next);
    lsSet(skipKey, next);
  };
  const openAsk = rawAsk && !skippedAsks.includes(rawAsk.id) ? rawAsk : null;

  const busy = activeInfo?.status === 'running' || activeInfo?.status === 'starting';
  const hasVisibleEvents = useMemo(
    () =>
      data.events.some(
        (e) =>
          e.kind === 'user_message' ||
          e.kind === 'assistant_text' ||
          e.kind === 'thinking' ||
          e.kind === 'tool_call' ||
          e.kind === 'async_question' ||
          e.kind === 'error' ||
          e.kind === 'system' ||
          e.kind === 'rate_limit' ||
          e.kind === 'account_switched' ||
          e.kind === 'permission_request',
      ),
    [data.events, data.events.length],
  );
  const sideSyncState = resolveChatSyncState({
    hostStatus: activeHostState,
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
    infoLastSeq: activeInfo?.lastSeq,
    hasVisibleContent: hasVisibleEvents,
  });

  const docKind = useMemo(() => resolveNoteDocKind(detail), [detail.meta.docKind, detail.meta.path]);

  const diffSummary = useMemo(() => {
    if (docKind === 'notebook') return null;
    const proposed = pendingProposedRaw ?? pendingWrite?.proposedRaw;
    if (!pendingWrite || !proposed) return null;
    return computeNoteDiff(detail.raw, proposed);
  }, [docKind, detail.raw, pendingWrite, pendingProposedRaw]);

  const nbDiffSummary = useMemo(() => {
    if (docKind !== 'notebook') return null;
    const proposed = pendingProposedRaw ?? pendingWrite?.proposedRaw;
    if (!pendingWrite || !proposed) return null;
    return computeNotebookPendingDiffSummary(detail.raw, proposed);
  }, [docKind, detail.raw, pendingWrite, pendingProposedRaw]);

  const recentUndoActivity = useMemo(() => {
    const imgRefs = extractNoteImageRefs(detail.body).map((r) => r.replace(/\\/g, '/').trim().toLowerCase());
    return (
      activities.find((a) => {
        if (a.dismissed || !a.undoId || a.vaultId !== detail.meta.vaultId) return false;
        if (activeRef && a.sessionId !== activeRef.sessionId) return false;
        if (a.path === detail.meta.path) return true;
        const ap = a.path.replace(/\\/g, '/').trim().toLowerCase();
        if (!ap.endsWith('.excalidraw.png')) return false;
        const base = ap.split('/').pop() ?? ap;
        return imgRefs.some((r) => r === ap || r === base || r.endsWith(`/${base}`));
      }) ?? null
    );
  }, [activities, detail.meta.vaultId, detail.meta.path, detail.body, activeRef]);

  const formatPromptWithSelection = (rawText: string): string => {
    const clean = rawText.trim();
    if (!selection && clean.includes(`kind="note" path="${detail.meta.path}"`)) {
      return clean;
    }
    const payload = buildCopilotContextPayload(detail, selection);
    const ref: ContextRefInput = {
      kind: 'note',
      path: detail.meta.path,
      vaultId: detail.meta.vaultId,
      label: detail.meta.title,
      fromLine: payload.fromLine,
      toLine: payload.toLine,
      ...(payload.comment ? { comment: payload.comment } : {}),
      content: payload.content,
    };
    return serializeContextMessage(clean, [ref]);
  };

  // Instant-create a real `sideChat` session aligned with SessionView's `startSideChat`.
  const createNoteSideChat = async (opts?: {
    agent?: AgentId;
    hostId?: string;
    initialPrompt?: string;
  }): Promise<SessionInfo | null> => {
    if (creating) return null;
    const targetHost = opts?.hostId || (activeRef ? activeRef.hostId : hostId);
    const targetHostObj = hosts.find((h) => h.config.id === targetHost);
    if (!targetHost || targetHostObj?.status.status !== 'connected') {
      toast(t('aiSideNoHost'), 'error');
      return null;
    }
    const targetCatalog = queryAgentCatalog(resolveHostAgentCatalog(targetHostObj.status.hello), {
      requireAvailable: true,
      requireEnabled: true,
      requireStructured: true,
      requireMcp: true,
      category: 'ai',
    }).flat;
    const targetIds = new Set(targetCatalog.map((a) => a.id));
    const currentAgent = activeInfo ? (sessionAgentId(activeInfo) ?? activeInfo.tool) : null;
    let targetAgent: AgentId | '' = '';
    if (opts?.agent && targetIds.has(opts.agent)) {
      targetAgent = opts.agent;
    } else if (currentAgent && targetIds.has(currentAgent)) {
      targetAgent = currentAgent;
    } else if (tool && targetIds.has(tool)) {
      targetAgent = tool;
    } else {
      targetAgent = targetCatalog[0]?.id ?? '';
    }
    if (!targetAgent) {
      toast(t('aiSideNoHost'), 'error');
      return null;
    }

    const targetCwd = resolveWorkspaceCwd(targetHost);
    const originKey = noteKey;
    const originVaultId = detail.meta.vaultId;
    const originPath = detail.meta.path;
    const targetSrc = src;
    const targetPolicy = policy;

    setCreating(true);
    try {
      const targetAgents = hostAgents(targetHost);
      const clientMcp = getSideChatNotesClientMcp(
        targetHost,
        targetAgent,
        agentCapsOf(targetHost, targetAgent).mcp,
      );
      const { tool: legacyTool, acpAgentId } = splitAgentId(targetAgent);
      const sameAgent =
        !!activeInfo && activeRef?.hostId === targetHost && targetAgent === currentAgent;
      const savedPrefs = lsGet<Record<string, ToolPrefs>>(PREFS_KEY, {})[targetAgent] ?? {};
      const resolvedPerm =
        sameAgent && activeInfo.permissionMode
          ? inheritPermMode(targetAgent, activeInfo.permissionMode, 'structured', targetAgents)
          : defaultSidePerm(targetAgent, targetAgents);
      const resolvedModel = (sameAgent && activeInfo.model) || prefModel(savedPrefs) || undefined;
      const resolvedEffort = (sameAgent && activeInfo.effort) || savedPrefs.effort || undefined;
      const resolvedAccountId = !acpAgentId
        ? (sameAgent && activeInfo.accountId) ||
          (!activeInfo && targetHost === effectiveHostId && targetAgent === effectiveTool && accountId
            ? accountId
            : undefined)
        : undefined;

      const created = await rpc<SessionInfo>(targetHost, 'session.create', {
        agent: targetAgent,
        tool: legacyTool,
        ...(acpAgentId ? { acpAgentId } : {}),
        mode: 'structured',
        cwd: targetCwd,
        sideChat: true,
        ...(resolvedAccountId ? { accountId: resolvedAccountId } : {}),
        permissionMode: resolvedPerm,
        ...(resolvedModel ? { model: resolvedModel } : {}),
        ...(resolvedEffort ? { effort: resolvedEffort } : {}),
        ...(clientMcp ? { clientMcp } : {}),
        appendSystemPrompt: buildCopilotSystemPrompt(detail, targetPolicy),
      });
      recordAgentUse(targetAgent);

      const createdKey = skey(targetHost, created.id);
      policyBySideKey.set(createdKey, targetPolicy);

      const desktopHost = targetSrc ? unmapHost(targetSrc, targetHost) ?? targetHost : targetHost;
      await notesCall(
        'notes.sessionPolicy.set',
        { hostId: desktopHost, sessionId: created.id, policy: targetPolicy },
        targetSrc,
      ).catch(() => {});
      await notesCall(
        'notes.links.add',
        {
          vaultId: originVaultId,
          path: originPath,
          hostId: desktopHost,
          sessionId: created.id,
          role: 'copilot',
          title: created.title || '',
          agent: sessionAgentId(created) ?? created.tool,
          tool: created.tool,
        },
        targetSrc,
      ).catch(() => {});

      if (noteKeyRef.current === originKey) {
        setOptimistic({ noteKey: originKey, hostId: targetHost, info: created });
        selectSideChat(targetHost, created.id);
        setPickedTool(targetAgent);
      }

      if (opts?.initialPrompt?.trim()) {
        const fullPrompt = formatPromptWithSelection(opts.initialPrompt);
        if (noteKeyRef.current === originKey) onClearSelection();
        await rpc(targetHost, 'session.send', { sessionId: created.id, text: fullPrompt });
      }
      return created;
    } catch (e) {
      errorToast(e);
      return null;
    } finally {
      setCreating(false);
    }
  };

  const deleteNoteSideChat = async (targetHostId: string, info: SessionInfo): Promise<boolean> => {
    const originKey = noteKey;
    const originVaultId = detail.meta.vaultId;
    const originPath = detail.meta.path;
    const targetSrc = src;
    const ok = await deleteSideChatSession(targetHostId, undefined, info);
    if (!ok) return false;
    const desktopHost = targetSrc ? unmapHost(targetSrc, targetHostId) ?? targetHostId : targetHostId;
    void notesCall(
      'notes.links.remove',
      {
        vaultId: originVaultId,
        path: originPath,
        hostId: desktopHost,
        sessionId: info.id,
      },
      targetSrc,
    ).catch(() => {});
    policyBySideKey.delete(skey(targetHostId, info.id));

    const remaining = liveSideChats.filter(
      (e) => !(e.hostId === targetHostId && e.info.id === info.id),
    );
    const remembered = lastActiveSideByNote.get(originKey);
    if (remembered && remembered.hostId === targetHostId && remembered.sessionId === info.id) {
      if (remaining.length > 0) {
        lastActiveSideByNote.set(originKey, { hostId: remaining[0].hostId, sessionId: remaining[0].info.id });
      } else {
        lastActiveSideByNote.delete(originKey);
      }
    }

    if (noteKeyRef.current !== originKey) return true;

    if (optimistic && optimistic.hostId === targetHostId && optimistic.info.id === info.id) {
      setOptimistic(null);
    }
    if (activeRef && activeRef.hostId === targetHostId && activeRef.sessionId === info.id) {
      if (remaining.length > 0) {
        selectSideChat(remaining[0].hostId, remaining[0].info.id);
      } else {
        setActiveRef(null);
        setUsageOpen(false);
      }
    }
    return true;
  };

  const deleteCurrentSideChat = async () => {
    if (!activeRef || !activeInfo) return;
    const title = sideChatTitle(activeInfo);
    const needsConfirm =
      isSideChatBusy(activeInfo) || sideChatHasMessages(activeRef.hostId, activeInfo.id, activeInfo);
    if (needsConfirm) {
      const ok = await askConfirm({
        title: txFp('sideChatDelete'),
        message: txFp('sideChatDeleteConfirm', { title }),
        danger: true,
      });
      if (!ok) return;
    }
    await deleteNoteSideChat(activeRef.hostId, activeInfo);
  };

  const renameCurrentSideChat = async () => {
    if (!activeRef || !activeInfo) return;
    const next = await askText({ title: txFp('sideChatRenameTitle'), value: activeInfo.title || '' });
    if (next == null) return;
    rpc(activeRef.hostId, 'session.rename', { sessionId: activeRef.sessionId, title: next.trim() }).catch(errorToast);
  };

  const sendQuickIntent = async (instruction: string) => {
    if (activeRef && activeInfo) {
      if (!connected) return;
      const originKey = noteKey;
      const fullPrompt = formatPromptWithSelection(instruction);
      try {
        await rpc(activeRef.hostId, 'session.send', { sessionId: activeRef.sessionId, text: fullPrompt });
        if (noteKeyRef.current === originKey) onClearSelection();
      } catch (e) {
        errorToast(e);
      }
      return;
    }
    await createNoteSideChat({ initialPrompt: instruction });
  };

  const quickIntents =
    docKind === 'html'
      ? selection
        ? [
            { label: t('quickHtmlRefactorSel'), prompt: t('quickHtmlRefactorSelPrompt') },
            { label: t('quickHtmlStyleSel'), prompt: t('quickHtmlStyleSelPrompt') },
            { label: t('quickHtmlExplainSel'), prompt: t('quickHtmlExplainSelPrompt') },
          ]
        : [
            { label: t('quickHtmlPolish'), prompt: t('quickHtmlPolishPrompt') },
            { label: t('quickHtmlInteractive'), prompt: t('quickHtmlInteractivePrompt') },
            { label: t('quickHtmlResponsive'), prompt: t('quickHtmlResponsivePrompt') },
            { label: t('quickHtmlCheck'), prompt: t('quickHtmlCheckPrompt') },
          ]
      : docKind === 'canvas'
        ? [
            { label: t('quickCanvasOrganize'), prompt: t('quickCanvasOrganizePrompt') },
            { label: t('quickCanvasConnect'), prompt: t('quickCanvasConnectPrompt') },
            { label: t('quickCanvasSummary'), prompt: t('quickCanvasSummaryPrompt') },
          ]
      : docKind === 'notebook'
        ? selection
          ? [
              { label: t('quickNbOptimizeCell'), prompt: t('quickNbOptimizeCellPrompt') },
              { label: t('quickNbFixCell'), prompt: t('quickNbFixCellPrompt') },
              { label: t('quickNbExplainCell'), prompt: t('quickNbExplainCellPrompt') },
            ]
          : [
              { label: t('quickNbExplain'), prompt: t('quickNbExplainPrompt') },
              { label: t('quickNbDocs'), prompt: t('quickNbDocsPrompt') },
              { label: t('quickNbFixErrors'), prompt: t('quickNbFixErrorsPrompt') },
              { label: t('quickNbSummary'), prompt: t('quickNbSummaryPrompt') },
            ]
        : selection
          ? [
              { label: t('quickPolishSel'), prompt: t('quickPolishSelPrompt') },
              { label: t('quickShortenSel'), prompt: t('quickShortenSelPrompt') },
              { label: t('quickTranslateEn'), prompt: t('quickTranslateEnPrompt') },
            ]
          : [
              { label: t('quickPolish'), prompt: t('quickPolishPrompt') },
              { label: t('quickShorten'), prompt: t('quickShortenPrompt') },
              { label: t('quickReviewNote'), prompt: t('quickReviewNotePrompt') },
              { label: t('quickMakeTodos'), prompt: t('quickMakeTodosPrompt') },
            ];

  const promoteToFullSession = () => {
    const targetHost = activeRef ? activeRef.hostId : hostId;
    openNewSession({
      hostId: targetHost || undefined,
      noteRef: {
        vaultId: detail.meta.vaultId,
        path: detail.meta.path,
        title: detail.meta.title,
        body: buildPromoteSessionBody(detail),
        src: src || undefined,
        role: 'implement',
      },
    });
  };

  const togglePolicy = () => {
    const next: NoteCopilotPolicy = policy === 'confirm' ? 'direct' : 'confirm';
    if (activeRef) {
      // Only mutate the active side chat's policy so other existing side chats are not silently flipped.
      policyBySideKey.set(activeKey, next);
      setPolicyTick((n) => n + 1);
      return;
    }
    setDefaultPolicy(next);
    lsSet('notes-copilot-policy', next);
  };

  const openAccountPicker = (e: React.MouseEvent<HTMLButtonElement>) => {
    if (!effectiveHostId || !effectiveTool) return;
    const r = e.currentTarget.getBoundingClientRect();
    const snapHost = effectiveHostId;
    const snapAgent = effectiveTool;
    const snapSessionId = activeInfo?.id ?? null;
    const legacyTool = activeInfo ? activeInfo.tool : splitAgentId(snapAgent).tool;
    void openAgentAuthMenu({
      hostId: snapHost,
      agentId: snapAgent,
      legacyTool,
      caps: effectiveCaps,
      anchor: { clientX: r.left, clientY: r.bottom + 4 },
      session: activeInfo,
      preloadedAccounts: effectiveCaps.authMode === 'accounts' ? accountSummary?.accounts : undefined,
      selectedAccountId: activeInfo ? activeInfo.accountId : accountId,
      activeModel: activeInfo ? activeInfo.model : undefined,
      onPickAccountId: setAccountId,
      isValid: () =>
        authCtxRef.current.mounted &&
        authCtxRef.current.hostId === snapHost &&
        authCtxRef.current.agentId === snapAgent &&
        authCtxRef.current.sessionId === snapSessionId,
      manageLabel: txNs('manageAccounts'),
    });
  };

  const openHostPicker = (e: React.MouseEvent<HTMLButtonElement>) => {
    if (connectedAiHosts.length <= 1) return;
    openMenu(
      e,
      connectedAiHosts.map((h) => ({
        label: h.config.name,
        icon: h.config.kind === 'local' ? 'laptop' : 'server',
        active: h.config.id === hostId,
        run: () => setPickedHostId(h.config.id),
      })),
    );
  };

  const openMoreMenu = (e: React.MouseEvent<HTMLButtonElement>) => {
    if (!activeRef || !activeInfo) return;
    const triggerEl = e.currentTarget;
    const r = triggerEl.getBoundingClientRect();
    const otherAgents = effectiveAvailableAgents.filter((a) => a.id !== effectiveTool);
    const otherHosts = connectedAiHosts.filter((h) => h.config.id !== effectiveHostId);
    const items: (MenuItem | '-')[] = [
      {
        label: txFp('sideChatRenameTitle'),
        icon: 'edit',
        disabled: !connected,
        run: () => void renameCurrentSideChat(),
      },
      ...(otherAgents.length > 0
        ? [
            {
              label: tap('otherAgentsSideChat'),
              icon: 'sideChatPlus',
              hint: String(otherAgents.length),
              disabled: !connected,
              run: () => {
                openAgentPicker({
                  items: otherAgents,
                  align: 'right',
                  footerNote: tap('mcpOnlyFooterHint'),
                  anchorEl: triggerEl.isConnected ? triggerEl : undefined,
                  point: { clientX: r.right, clientY: r.bottom + 4 },
                  onSelect: (id) => void createNoteSideChat({ agent: id }),
                });
              },
            },
          ]
        : []),
      ...(otherHosts.length > 0
        ? [
            '-' as const,
            ...otherHosts.map((h) => ({
              label: t('aiSideNewOnHost', { host: h.config.name }),
              icon: h.config.kind === 'local' ? 'laptop' : 'server',
              run: () => void createNoteSideChat({ hostId: h.config.id }),
            })),
          ]
        : []),
      {
        label: t('aiSidePromote'),
        icon: 'external',
        run: promoteToFullSession,
      },
      '-',
      {
        label: txFp('sideChatDelete'),
        icon: 'trash',
        danger: true,
        disabled: !connected,
        run: () => void deleteCurrentSideChat(),
      },
    ];
    openMenu({ clientX: r.right - 220, clientY: r.bottom + 4 }, items);
  };

  const liveRunningCount = liveSideChats.filter(
    (e) => e.info.status === 'running' || e.info.status === 'starting',
  ).length;
  const liveAttnCount = liveSideChats.filter(
    (e) => e.info.pendingPermissions > 0 || e.info.status === 'waiting-permission',
  ).length;

  const effectiveHostObj = hosts.find((h) => h.config.id === effectiveHostId);
  const effectiveHostName = effectiveHostObj?.config.name;

  const activeBadge = activeInfo
    ? resolveSessionBadge(activeInfo, effectiveAgentsList, effectiveAcpAgents)
    : tool
      ? (() => {
          const d = resolveAgentDisplay(tool, effectiveAgentsList, effectiveAcpAgents);
          return { tool: splitAgentId(tool).tool, label: d.label, color: d.color };
        })()
      : null;
  const activeToolLabel = activeBadge?.label || (activeInfo ? sessionToolLabel(activeInfo, effectiveAcpAgents, effectiveAgentsList) : tool || t('aiSideNoTool'));
  const activeAuthLabel = effectiveTool
    ? resolveAgentActiveAuthLabel({
        caps: effectiveCaps,
        agents: effectiveAgentsList,
        tools: effectiveToolsList,
        agentId: effectiveTool,
        legacyTool: activeInfo ? activeInfo.tool : splitAgentId(effectiveTool).tool,
        sessionAccountLabel: activeInfo?.accountLabel,
        selectedAccountLabel: activeInfo
          ? accountSummary?.accounts.find((a) => a.id === activeInfo.accountId)?.label
          : accountSummary?.accounts.find((a) => a.id === accountId)?.label,
        defaultLabel: txNs('defaultAccount'),
      })
    : '';
  const usageLabel = activeInfo ? fmtCompactUsageWithContext(activeInfo.usage, activeInfo.contextPercent) : '';
  const fullUsageLabel = activeInfo
    ? [
        fmtUsage(activeInfo.usage),
        activeInfo.contextPercent != null && Number.isFinite(activeInfo.contextPercent)
          ? `${txSv('context')} ${Math.round(activeInfo.contextPercent)}%`
          : '',
      ]
        .filter(Boolean)
        .join(' · ')
    : '';

  const innerContent = (
    <>
      {mobile && (
        <button
          type="button"
          className="nai-sheet-handle-btn"
          onClick={() => setSheetExpanded((v) => !v)}
          aria-label={t('aiSideToggleHeight')}
        >
          <span className="nai-sheet-handle" />
        </button>
      )}

      {(!embedded || mobile) && (
        <div className="nai-hd">
          <span className="nai-hd-title">
            <Icon name="sideChat" size={14} />
            <span>{t('aiSideTitle')}</span>
          </span>
          <div className="nai-hd-acts">
            <button
              type="button"
              className="icon-btn"
              title={t('aiSidePromote')}
              onClick={promoteToFullSession}
            >
              <Icon name="external" size={13} />
            </button>
            <button
              type="button"
              className="icon-btn"
              title={t('close')}
              onClick={onClose}
            >
              <Icon name="x" size={14} />
            </button>
          </div>
        </div>
      )}

      {/* Plan A Header: Row 1 (Side-chat Switcher + New + Usage + More) & Row 2 (Account + Dir + Write Policy) */}
      {activeRef && activeInfo ? (
        <>
          <div className="nai-row-primary">
            <button
              ref={sideTriggerRef}
              type="button"
              className={`nai-picker-btn${sideMenuAnchor ? ' open' : ''}`}
              aria-expanded={!!sideMenuAnchor}
              title={t('aiSideMenuTip')}
              onClick={(e) => {
                if (sideMenuAnchor) {
                  setSideMenuAnchor(null);
                  return;
                }
                const r = e.currentTarget.getBoundingClientRect();
                setSideMenuAnchor({ left: r.left, bottom: r.bottom + 4 });
              }}
            >
              {liveAttnCount > 0 ? (
                <span className="wp-side-dot attn" />
              ) : liveRunningCount > 0 ? (
                <StatusSpinner size={12} />
              ) : null}
              {activeBadge && (
                <ToolBadge
                  tool={activeBadge.tool}
                  size={13}
                  label={activeBadge.label}
                  color={activeBadge.color}
                />
              )}
              <span className="truncate">{sideChatTitle(activeInfo)}</span>
              <span className="nai-count-pill">{liveSideChats.length}</span>
              <Icon name="down" size={10} />
            </button>

            {sideMenuAnchor && (
              <SideChatsMenu
                hostId={effectiveHostId}
                entries={liveSideChats}
                sideChats={liveSideChats.map((e) => e.info)}
                activeSideKey={activeKey}
                defaultAgentId={effectiveTool || tool || undefined}
                requireMcp
                agentPickerFooterNote={tap('mcpOnlyFooterHint')}
                showToolBadges
                connected={connected}
                anchor={sideMenuAnchor}
                triggerEl={sideTriggerRef.current}
                onClose={() => setSideMenuAnchor(null)}
                onOpenSideChat={(sc, hId) => selectSideChat(hId, sc.id)}
                onCreateSideChat={(agent) => void createNoteSideChat({ agent })}
                onDeleteSideChat={(entry) => deleteNoteSideChat(entry.hostId, entry.info)}
              />
            )}

            <div className="nai-primary-acts">
              <button
                type="button"
                className="icon-btn xs"
                disabled={!connected || creating || effectiveAvailableAgents.length === 0}
                title={t('aiSideNewThread')}
                aria-label={t('aiSideNewThread')}
                onClick={() => void createNoteSideChat()}
              >
                <Icon name="plus" size={13} />
              </button>
              {isAiSession(activeInfo) && (
                <button
                  type="button"
                  className="nai-usage-btn"
                  title={fullUsageLabel ? `${txSv('viewSessionUsageAndAccount')} · ${fullUsageLabel}` : txSv('viewSessionUsageAndAccount')}
                  aria-label={txSv('usage')}
                  onClick={() => setUsageOpen(true)}
                >
                  <Icon name="chart" size={12} />
                  {usageLabel && <span className="nai-usage-val">{usageLabel}</span>}
                </button>
              )}
              <button
                type="button"
                className="icon-btn xs"
                title={t('more')}
                aria-label={t('more')}
                onClick={openMoreMenu}
              >
                <Icon name="more" size={13} />
              </button>
            </div>
          </div>

          <div className="nai-row-meta">
            {canPickAccount && effectiveTool && (
              <button
                type="button"
                className="nai-meta-btn is-account"
                disabled={!connected}
                title={txSv('switchAccountTitle')}
                onClick={openAccountPicker}
              >
                <Icon name="key" size={11} />
                <span className="truncate">{activeAuthLabel}</span>
                <Icon name="down" size={9} />
              </button>
            )}

            <button
              type="button"
              className={`nai-policy-btn ${policy === 'confirm' ? 'accent' : 'direct'}`}
              title={t('aiSidePolicyHint')}
              onClick={togglePolicy}
            >
              <span>{policy === 'confirm' ? t('aiSidePolicyConfirm') : t('aiSidePolicyDirect')}</span>
            </button>
          </div>
        </>
      ) : (
        <div className="nai-row-meta">
          {canPickAccount && effectiveTool && (
            <button
              type="button"
              className="nai-meta-btn is-account"
              disabled={!connected}
              title={txNs('account')}
              onClick={openAccountPicker}
            >
              <Icon name="key" size={11} />
              <span className="truncate">{activeAuthLabel}</span>
              <Icon name="down" size={9} />
            </button>
          )}

          {multiHost && effectiveHostName && (
            <button
              type="button"
              className="nai-meta-btn"
              title={t('aiSideSwitchHost')}
              onClick={openHostPicker}
            >
              <Icon name={effectiveHostObj?.config.kind === 'local' ? 'laptop' : 'server'} size={11} />
              <span className="truncate">{effectiveHostName}</span>
              <Icon name="down" size={9} />
            </button>
          )}

          <button
            type="button"
            className={`nai-policy-btn ${policy === 'confirm' ? 'accent' : 'direct'}`}
            title={t('aiSidePolicyHint')}
            onClick={togglePolicy}
          >
            <span>{policy === 'confirm' ? t('aiSidePolicyConfirm') : t('aiSidePolicyDirect')}</span>
          </button>
        </div>
      )}

      {/* Main Message Stream or Instant-Start Empty Onboarding */}
      <div className="nai-body">
        {activeRef && activeInfo ? (
          !hasVisibleEvents &&
          !busy &&
          activeInfo.status !== 'error' &&
          activeInfo.status !== 'exited' &&
          data.live.size === 0 &&
          data.liveThinking.size === 0 &&
          sideSyncState.phase === 'none' ? (
            <div className="nai-empty">
              <div className="nai-empty-ic">
                {activeBadge ? (
                  <ToolBadge
                    tool={activeBadge.tool}
                    size={18}
                    label={activeBadge.label}
                    color={activeBadge.color}
                  />
                ) : (
                  <Icon name="sideChat" size={18} />
                )}
              </div>
              <div className="nai-empty-title">{t('aiSideReadyTitle', { tool: activeToolLabel })}</div>
              <p className="nai-empty-desc">{t('aiSideReadyDesc')}</p>
            </div>
          ) : (
            <ChatView
              key={skey(activeRef.hostId, activeRef.sessionId)}
              events={data.events}
              live={data.live}
              liveMeta={data.liveMeta}
              liveThinking={data.liveThinking}
              liveThinkingMeta={data.liveThinkingMeta}
              info={activeInfo}
              hostId={activeRef.hostId}
              onAnswer={(requestId, optionId, answers) =>
                rpc(activeRef.hostId, 'session.permission', {
                  sessionId: activeRef.sessionId,
                  requestId,
                  optionId,
                  answers,
                }).catch(errorToast)
              }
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
              onRetrySync={() => void retrySessionSync(activeRef.hostId, activeRef.sessionId)}
              onLoadOlder={(seq) => loadOlder(activeRef.hostId, activeRef.sessionId, seq).catch(errorToast)}
              pendingOutside
              onReedit={(msg) => startReeditToComposer(activeRef.hostId, activeRef.sessionId, msg)}
            />
          )
        ) : (
          <div className="nai-empty">
            <div className="nai-empty-ic">
              <Icon name="sideChat" size={18} />
            </div>
            <div className="nai-empty-title">{t('aiSideEmptyTitle')}</div>
            <p className="nai-empty-desc">{hostId && tool ? t('aiSideEmptyDesc') : t('aiSideNoHost')}</p>
            {hostId && tool && activeBadge && (
              <div className="bs-copilot-cta-row">
                <button
                  type="button"
                  className="bs-copilot-cta-main"
                  disabled={!connected || creating}
                  onClick={() => void createNoteSideChat({ agent: tool })}
                >
                  <ToolBadge
                    tool={activeBadge.tool}
                    size={15}
                    label={activeBadge.label}
                    color={activeBadge.color}
                  />
                  <span className="truncate">{tap('startWithAgent', { name: activeToolLabel })}</span>
                </button>
                {availableAgents.length > 1 && (
                  <AgentPicker
                    items={availableAgents}
                    value={tool}
                    align="right"
                    disabled={!connected || creating}
                    footerNote={tap('mcpOnlyFooterHint')}
                    onSelect={(id) => {
                      setPickedTool(id);
                      void createNoteSideChat({ agent: id });
                    }}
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

        {/* Live Pending Diff Card (Confirm Mode) */}
        {pendingWrite && (diffSummary || nbDiffSummary || pendingWrite.proposedAssetBase64) && (
          <div className="nai-patch-card">
            <div className="nai-patch-hd">
              <span className="truncate">{pendingWrite.assetRelPath ?? detail.meta.path}</span>
              {nbDiffSummary ? (
                <span className="nai-patch-stat mono">
                  {t('aiSideNbDiffBadge', {
                    added: nbDiffSummary.added,
                    modified: nbDiffSummary.modified,
                    removed: nbDiffSummary.removed,
                  })}
                </span>
              ) : (
                diffSummary && (
                  <span className="nai-patch-stat">
                    <span className="diff-add">{`+${diffSummary.totalAdded}`}</span>
                    <span className="diff-del">{`-${diffSummary.totalRemoved}`}</span>
                  </span>
                )
              )}
            </div>
            <div className="nai-patch-bd">{pendingWrite.summary}</div>
            <div className="nai-patch-ft">
              <button type="button" className="btn xs" onClick={onRejectPending}>
                {t('reject')}
              </button>
              <button type="button" className="btn xs note-btn-accept" onClick={onAcceptPending}>
                <Icon name="check" size={11} /> {t('aiSideApplyDiff')}
              </button>
            </div>
          </div>
        )}

        {/* Direct Write Undo Card */}
        {!pendingWrite && recentUndoActivity && recentUndoActivity.undoId && (
          <div className="nai-patch-card">
            <div className="nai-patch-hd">
              <span className="nai-ok-lbl">
                <Icon name="check" size={12} /> {t('aiSideAppliedDirect')}
              </span>
              <button
                type="button"
                className="icon-btn"
                style={{ width: 20, height: 20 }}
                onClick={() => dismissNoteActivity(recentUndoActivity.id)}
                aria-label={t('close')}
              >
                <Icon name="x" size={11} />
              </button>
            </div>
            <div className="nai-patch-ft">
              <span className="muted small truncate">{recentUndoActivity.summary}</span>
              <button
                type="button"
                className="btn xs"
                onClick={() => onUndoActivity(recentUndoActivity.undoId!, recentUndoActivity.id)}
              >
                <Icon name="undo" size={11} /> {t('undo')}
              </button>
            </div>
          </div>
        )}
      </div>

      {/* Pending Permissions / Questions for active copilot session */}
      {activeRef && activeInfo && (pendingPerms.length > 0 || openAsk) && (
        <div className="nai-perms">
          {pendingPerms.map((p) => (
            <PermissionCard
              key={p.requestId}
              it={p}
              compact
              onAnswer={(requestId, optionId, answers?: QuestionAnswer[]) =>
                rpc(activeRef.hostId, 'session.permission', {
                  sessionId: activeRef.sessionId,
                  requestId,
                  optionId,
                  answers,
                }).catch(errorToast)
              }
            />
          ))}
          {openAsk && (
            <AsyncAskCard
              key={openAsk.id}
              ask={openAsk}
              tool={activeInfo.tool}
              toolLabel={activeToolLabel}
              compact
              onSend={(txt) =>
                rpc(activeRef.hostId, 'session.send', { sessionId: activeRef.sessionId, text: txt }).catch(errorToast)
              }
              onSkip={() => skipAsk(openAsk.id)}
            />
          )}
        </div>
      )}

      {/* Selection Reference Chip + Quick Intents + Live Composer */}
      <div className="nai-comp-wrap">
        {selection && (
          <div className="nai-sel-pill">
            <Icon name="quote" size={11} />
            <span className="truncate">
              {t('aiSideSelectionRef', {
                from: selection.fromLine,
                to: selection.toLine,
                preview: selection.text.replace(/\s+/g, ' ').slice(0, 34),
              })}
            </span>
            <button
              type="button"
              className="icon-btn"
              style={{ width: 18, height: 18 }}
              onClick={onClearSelection}
              aria-label={t('close')}
            >
              <Icon name="x" size={10} />
            </button>
          </div>
        )}

        {(!activeRef || !activeInfo) && (
          <div className="nai-empty-quick-hint">{t('aiSideEmptyQuickHint')}</div>
        )}

        <div className="nai-quick-pills">
          {quickIntents.map((q) => (
            <button
              key={q.label}
              type="button"
              className="nai-qpill"
              disabled={creating || (activeRef && activeInfo ? !connected : !connected || !hostId || !tool)}
              onClick={() => void sendQuickIntent(q.prompt)}
            >
              {q.label}
            </button>
          ))}
        </div>

        {activeRef && activeInfo && (
          <div className="nai-live-composer">
            <LimitDock hostId={activeRef.hostId} info={activeInfo} connected={connected} />
            <Composer
              hostId={activeRef.hostId}
              info={activeInfo}
              connected={connected}
              compact
              sheets={
                <>
                  <BgTasks hostId={activeRef.hostId} info={activeInfo} />
                  <PlanDock
                    events={data.events}
                    busy={activeInfo.status === 'running' || activeInfo.status === 'starting'}
                    alive={connected && activeInfo.status !== 'exited' && activeInfo.status !== 'error'}
                  />
                </>
              }
              placeholder={t('aiSidePlaceholder')}
              onPrewarm={prewarm}
              onInterrupt={() =>
                rpc(activeRef.hostId, 'session.interrupt', { sessionId: activeRef.sessionId }).catch(errorToast)
              }
              onRename={renameCurrentSideChat}
              transformSend={(txt) => formatPromptWithSelection(txt)}
              onAfterSend={() => onClearSelection()}
            />
            <MobileSubagentDrawer hostId={activeRef.hostId} info={activeInfo} />
          </div>
        )}
      </div>

      {usageOpen && activeRef && activeInfo && (
        <UsageDialog hostId={activeRef.hostId} info={activeInfo} onClose={() => setUsageOpen(false)} />
      )}
    </>
  );

  if (mobile) {
    return (
      <div className="nai-sheet-scrim" onClick={onClose}>
        <section
          className={`nai-sheet ${sheetExpanded ? 'expanded' : ''}`}
          onClick={(e) => e.stopPropagation()}
        >
          {innerContent}
        </section>
      </div>
    );
  }

  if (embedded) {
    return <div className="nai-pane is-embedded">{innerContent}</div>;
  }

  return (
    <aside className="nai-pane" style={width ? { width } : undefined}>
      {innerContent}
    </aside>
  );
}
