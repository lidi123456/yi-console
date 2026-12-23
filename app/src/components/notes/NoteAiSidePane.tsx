// Notes AI Side-Chat Pane (Desktop right panel + Mobile bottom sheet).
// Runs a real standalone Yi Console AI session (`sideChat: true`, hidden from main sidebar)
// with `yi_notes` Client MCP mounted, codebase-aware host/cwd selection, selection context pills,
// and live toggle between Confirm-Diff review mode (default) and Direct-Write + 1-click Undo mode.

import { useEffect, useMemo, useRef, useState } from 'react';
import { getAgentMru, queryAgentCatalog, recordAgentUse, resolveHostAgentCatalog } from '../../agentCatalog';
import { useBack } from '../../back';
import { mapHost, unmapHost } from '../../bots';
import { extractNoteImageRefs, serializeContextMessage, type ContextRefInput } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import {
  dismissNoteActivity,
  ensureSessionNotesMcp,
  getNotesClientMcpSpec,
  notesCall,
  useNotesState,
  type NoteDetail,
  type PendingWrite,
} from '../../notes';
import { permModes } from '../../perm';
import { defaultSidePerm, deriveSideTitle } from '../../sideChat';
import {
  agentCapsOf,
  errorToast,
  hostAgents,
  loadOlder,
  hydrateSessionFromCache,
  loadSession,
  onAccountsUpdated,
  onModelsUpdated,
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
  isHostSession,
  resolveAgentDisplay,
  resolveSessionBadge,
  sessionAgentId,
  splitAgentId,
  type AgentId,
  type ModelConfigOption,
  type ModelOption,
  type QuestionAnswer,
  type SessionInfo,
  type ToolAccountsSummary,
} from '../../types';
import { lsGet, lsSet } from '../../util';
import { extractDroppedEntries, hasExternalFiles, resolveDroppedLocalPaths, supportsLocalDropPaths } from '../../dropFiles';
import { computeCaretInsertion } from '../../composerFocus';
import { useComposerFocusGuard, useImeInsertQueue } from '../useComposerFocusGuard';
import { useSessionPrewarm } from '../useSessionPrewarm';
import { hasAgentAuth, resolveAgentActiveAuthLabel } from '../../agentAuthMenu';
import { cancelAgentAuthMenu, openAgentAuthMenu } from '../AgentAuthMenu';
import { AgentPicker } from '../AgentPicker';
import { AsyncAskCard, ChatView, openAsyncAsk, PermissionCard } from '../ChatView';
import { BgTasks } from '../BgTasks';
import { Composer, refOf, startReeditToComposer } from '../Composer';
import { Icon, ToolBadge } from '../Icon';
import { LimitDock } from '../LimitDock';
import { ModelMenu } from '../ModelPicker';
import { pickConfig, prefModel, PREFS_KEY, type ToolPrefs } from '../NewSession';
import { askText, openMenu } from '../Overlay';
import { nextPerm, PermPicker } from '../PermPicker';
import { PlanDock } from '../PlanDock';
import { StatusLine } from '../StatusLine';
import { MobileSubagentDrawer } from '../SubagentTab';
import { computeNoteDiff } from './noteDiff';
import {
  buildCopilotContextPayload,
  buildCopilotSystemPrompt,
  buildPromoteSessionBody,
  computeNotebookPendingDiffSummary,
  resolveNoteDocKind,
  type NoteCopilotPolicy,
} from './noteCopilotContext';
import type { NoteSelectionContext } from './NoteEditor';

const t = getT('notes');
const txNs = getT('newSession');
const tap = getT('agentPicker');
const txSv = getT('sessionView');

export type { NoteCopilotPolicy };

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
  const [, lang] = useLang();
  useBack(mobile, onClose);

  const hosts = useStore((s) => s.hosts);
  const sessionsByHost = useStore((s) => s.sessions);
  const activities = useNotesState((s) => s.activities);

  const [policy, setPolicy] = useState<NoteCopilotPolicy>(() =>
    (lsGet<string>('notes-copilot-policy', 'confirm') === 'direct' ? 'direct' : 'confirm'),
  );
  const [sheetExpanded, setSheetExpanded] = useState(false);
  const [draftPrompt, setDraftPrompt] = useState('');
  const draftPromptRef = useRef(draftPrompt);
  draftPromptRef.current = draftPrompt;
  const [draftDrag, setDraftDrag] = useState(false);
  const [creating, setCreating] = useState(false);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const draftNoteKey = `${detail.meta.vaultId}::${detail.meta.path}`;
  const focusGuard = useComposerFocusGuard(inputRef, draftNoteKey);
  const imeQueue = useImeInsertQueue(undefined, draftNoteKey);

  const connectedHosts = useMemo(
    () => hosts.filter((h) => h.status.status === 'connected'),
    [hosts],
  );

  // Guess best host + cwd from note's `project` property or most recent connected host
  const defaultTarget = useMemo(() => {
    const proj = detail.meta.project?.toLowerCase();
    if (proj) {
      for (const h of connectedHosts) {
        const list = sessionsByHost[h.config.id] ?? [];
        const hit = list.find(
          (s) =>
            isHostSession(s) &&
            (s.cwd.toLowerCase() === proj || s.cwd.replace(/\\/g, '/').split('/').pop()?.toLowerCase() === proj),
        );
        if (hit) return { hostId: h.config.id, cwd: hit.cwd };
      }
    }
    const first = connectedHosts[0];
    if (!first) return { hostId: '', cwd: '~' };
    const recent = (sessionsByHost[first.config.id] ?? []).find((s) => isHostSession(s) && s.cwd);
    return { hostId: first.config.id, cwd: recent?.cwd || first.status.hello?.home || '~' };
  }, [connectedHosts, sessionsByHost, detail.meta.project]);

  const [pickedHostId, setPickedHostId] = useState<string>('');
  const [pickedTool, setPickedTool] = useState<AgentId | ''>('');
  const [pickedCwd, setPickedCwd] = useState<string>('');
  const [activeRef, setActiveRef] = useState<{ hostId: string; sessionId: string } | null>(null);

  const hostId = pickedHostId && connectedHosts.some((h) => h.config.id === pickedHostId)
    ? pickedHostId
    : defaultTarget.hostId;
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
  const cwd = pickedCwd || defaultTarget.cwd;

  // Pre-session & live session AI tool configuration: approval mode, model/effort, Cursor config, and account
  const [accountSummary, setAccountSummary] = useState<ToolAccountsSummary | null>(null);
  const [accountId, setAccountId] = useState<string>('');
  const [modelsReloadTick, setModelsReloadTick] = useState(0);
  const [perm, setPerm] = useState<string>(() => (tool ? defaultSidePerm(tool, hostId ? hostAgents(hostId) : undefined) : 'default'));
  const [permOpen, setPermOpen] = useState(false);
  const [model, setModel] = useState<string>('');
  const [effort, setEffort] = useState<string>('');
  const [models, setModels] = useState<ModelOption[] | null>(null);
  const [cfgOptions, setCfgOptions] = useState<ModelConfigOption[] | null>(null);
  const [config, setConfig] = useState<Record<string, string>>({});

  // Sync per-tool remembered model/effort/config and default side-chat permission mode when tool changes
  useEffect(() => {
    if (!tool) return;
    const p = lsGet<Record<string, ToolPrefs>>(PREFS_KEY, {})[tool] ?? {};
    setPerm(defaultSidePerm(tool, hostId ? hostAgents(hostId) : undefined));
    setModel(prefModel(p));
    setEffort(p.effort ?? '');
    setConfig(p.config ?? {});
  }, [tool, hostId]);

  const noteKeyRef = useRef(`${detail.meta.vaultId}::${detail.meta.path}`);
  noteKeyRef.current = `${detail.meta.vaultId}::${detail.meta.path}`;
  const manualNewThreadRef = useRef(false);
  const draftHostIdRef = useRef(hostId);
  draftHostIdRef.current = hostId;
  const creatingRef = useRef(creating);
  creatingRef.current = creating;
  const activeRefStateRef = useRef(activeRef);
  activeRefStateRef.current = activeRef;
  const draftDropGenRef = useRef(0);
  const mountedRef = useRef(true);
  useEffect(() => {
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // Reset per-note state when switching notes
  useEffect(() => {
    manualNewThreadRef.current = false;
    draftDropGenRef.current += 1;
    setActiveRef(null);
    setPickedCwd('');
    setDraftDrag(false);
  }, [detail.meta.vaultId, detail.meta.path]);

  useEffect(() => {
    if (creating || !hostId || !tool) setDraftDrag(false);
  }, [creating, hostId, tool]);

  const applyDraftInsertNow = (fragment: string, focus: boolean) => {
    if (!mountedRef.current || creatingRef.current || activeRefStateRef.current) return;
    const cur = draftPromptRef.current;
    const el = inputRef.current;
    const useSel = !!el && el.value === cur;
    const { nextText, caret } = computeCaretInsertion(
      cur,
      fragment,
      useSel ? el.selectionStart : null,
      useSel ? el.selectionEnd : null,
    );
    draftPromptRef.current = nextText;
    setDraftPrompt(nextText);
    if (!focus) return;
    requestAnimationFrame(() => {
      const curEl = inputRef.current;
      if (!curEl || !curEl.isConnected || curEl.disabled) return;
      curEl.focus();
      curEl.setSelectionRange(caret, caret);
    });
  };

  const flushDraftIme = (): string => {
    const pending = imeQueue.takePending();
    if (pending?.text) applyDraftInsertNow(pending.text, false);
    return draftPromptRef.current;
  };

  // Auto-bind to an existing live `copilot` side-chat linked to this note (also catches late-arriving `sessionsByHost`)
  useEffect(() => {
    if (activeRef || manualNewThreadRef.current) return;
    const knownHost = (id: string) => hosts.some((h) => h.config.id === id);
    const links = detail.meta.sessions.filter((l) => l.role === 'copilot');
    for (const l of links) {
      const localHost = src ? mapHost(src, l.hostId, knownHost) ?? l.hostId : l.hostId;
      const exists = (sessionsByHost[localHost] ?? []).some((s) => s.id === l.sessionId);
      if (exists) {
        setActiveRef({ hostId: localHost, sessionId: l.sessionId });
        return;
      }
    }
  }, [detail.meta.vaultId, detail.meta.path, detail.meta.sessions, sessionsByHost, hosts, src, activeRef]);

  // Keep per-session policy synced to backend whenever copilot session or toggle changes
  useEffect(() => {
    if (!activeRef) return;
    const desktopHost = src ? unmapHost(src, activeRef.hostId) ?? activeRef.hostId : activeRef.hostId;
    void notesCall(
      'notes.sessionPolicy.set',
      { hostId: desktopHost, sessionId: activeRef.sessionId, policy },
      src,
    ).catch(() => {});
  }, [activeRef, policy, src]);

  const activeInfo: SessionInfo | undefined = activeRef
    ? (sessionsByHost[activeRef.hostId] ?? []).find((s) => s.id === activeRef.sessionId)
    : undefined;

  const activeKey = activeRef ? skey(activeRef.hostId, activeRef.sessionId) : '__none__';
  const data = useSessionData(activeKey, !!activeInfo);
  const connected = activeRef
    ? hosts.some((h) => h.config.id === activeRef.hostId && h.status.status === 'connected')
    : connectedHosts.length > 0;
  const prewarm = useSessionPrewarm(activeRef?.hostId, activeInfo, connected);
  const notesMcpSpec = useNotesState((s) => s.bootstrap?.mcpSpec ?? null);

  useEffect(() => {
    if (!activeRef || !activeInfo || !connected || !notesMcpSpec) return;
    void ensureSessionNotesMcp(activeRef.hostId, activeInfo);
  }, [activeRef, activeInfo, connected, notesMcpSpec]);

  const effectiveHostId = activeRef ? activeRef.hostId : hostId;
  const effectiveAgentsList = useStore((s) => (effectiveHostId ? s.hosts.find((h) => h.config.id === effectiveHostId)?.status.hello?.agents : undefined));
  const effectiveAcpAgents = useStore((s) => (effectiveHostId ? s.hosts.find((h) => h.config.id === effectiveHostId)?.status.hello?.acpAgents : undefined));
  const effectiveToolsList = useStore((s) => (effectiveHostId ? s.hosts.find((h) => h.config.id === effectiveHostId)?.status.hello?.tools : undefined));
  const effectiveTool: AgentId | '' = activeInfo ? (sessionAgentId(activeInfo) ?? activeInfo.tool) : tool;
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
  const effectiveCaps = useMemo(() => agentCaps(activeInfo ?? (effectiveTool || null), effectiveAgentsList), [activeInfo, effectiveTool, effectiveAgentsList]);
  const canPickAccount = !!effectiveHostId && !!effectiveTool && hasAgentAuth(effectiveCaps);

  // Load agent accounts (matches NewSession & SessionView) and stay synced on account manager changes
  useEffect(() => {
    setAccountSummary(null);
    setAccountId('');
    if (!effectiveHostId || !connected || !effectiveTool || effectiveCaps.authMode !== 'accounts') return;
    let alive = true;
    const loadAccs = () => {
      rpc<{ agents?: ToolAccountsSummary[]; tools: ToolAccountsSummary[] }>(effectiveHostId, 'agents.accounts.list', {
        agent: effectiveTool,
        tool: effectiveTool,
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

  // Refresh pre-session available models after background model refreshes complete (provider auth)
  // or when single-account profiles update.
  useEffect(() => {
    if (activeInfo || !effectiveHostId || !connected || !effectiveTool || !hasAgentAuth(effectiveCaps)) return;
    const matches = (h: string, updated?: string) => h === effectiveHostId && (!updated || updated === effectiveTool);
    const offModels = onModelsUpdated((h, updatedAgent) => {
      if (matches(h, updatedAgent)) setModelsReloadTick((n) => n + 1);
    });
    const offAcc =
      effectiveCaps.authMode === 'accounts'
        ? onAccountsUpdated((h, updatedTool) => {
            if (matches(h, updatedTool)) setModelsReloadTick((n) => n + 1);
          })
        : () => {};
    return () => {
      offModels();
      offAcc();
    };
  }, [activeInfo, effectiveHostId, effectiveTool, effectiveCaps.authMode, connected]);

  // Pre-session available models for the chosen agent & account
  const modelAccount = accountId || undefined;
  const modelsKeyRef = useRef('');
  useEffect(() => {
    const scopeKey = `${activeInfo ? 'live' : 'pre'}|${hostId}|${tool}|${modelAccount ?? ''}`;
    if (modelsKeyRef.current !== scopeKey) {
      modelsKeyRef.current = scopeKey;
      setModels(null);
    }
    if (activeInfo || !hostId || !tool || !connected) return;
    let alive = true;
    const { tool: legacyTool, acpAgentId } = splitAgentId(tool);
    rpc<ModelOption[]>(hostId, 'agents.models', {
      agent: tool,
      tool: legacyTool,
      ...(acpAgentId ? { acpAgentId } : {}),
      accountId: modelAccount,
    })
      .then((m) => alive && setModels(m))
      .catch(() => alive && setModels([]));
    return () => {
      alive = false;
    };
  }, [activeInfo, hostId, tool, connected, modelAccount, modelsReloadTick]);

  // Pre-session dynamic model parameters (e.g. Cursor, matches NewSession)
  const cwdRef = useRef(cwd);
  cwdRef.current = cwd;
  const cursorModel = !activeInfo && effectiveCaps.modelConfig && connected ? model : '';
  useEffect(() => {
    setCfgOptions(null);
    if (!hostId || !cursorModel || !tool) return;
    let alive = true;
    const { tool: legacyTool, acpAgentId } = splitAgentId(tool);
    rpc<ModelConfigOption[]>(hostId, 'agents.modelConfig', {
      agent: tool,
      tool: legacyTool,
      ...(acpAgentId ? { acpAgentId } : {}),
      model: cursorModel,
      cwd: cwdRef.current.trim(),
      accountId: accountId || undefined,
    })
      .then((o) => alive && setCfgOptions(o))
      .catch(() => alive && setCfgOptions([]));
    return () => {
      alive = false;
    };
  }, [hostId, tool, cursorModel, accountId]);

  const shownConfig = useMemo(() => {
    if (!cursorModel || !cfgOptions) return undefined;
    const chosen = pickConfig(cfgOptions, config);
    return cfgOptions.map((o) => (chosen[o.id] ? { ...o, currentValue: chosen[o.id] } : o));
  }, [cursorModel, cfgOptions, config]);

  const modelList = useMemo(() => {
    if (!models) return null;
    if (models.some((m) => m.id === 'default')) return models;
    return [{ id: '', name: txNs('toolDefault'), efforts: models[0]?.efforts, defaultEffort: models[0]?.defaultEffort }, ...models];
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [models, lang]);
  const curModel = modelList?.find((x) => x.id === model) ?? (!model ? modelList?.[0] : undefined);
  const effortList = curModel?.efforts ?? [];
  const sendEffort = effort && (models === null || effortList.includes(effort)) ? effort : '';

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
    return activities.find((a) => {
      if (a.dismissed || !a.undoId || a.vaultId !== detail.meta.vaultId) return false;
      if (activeRef && a.sessionId !== activeRef.sessionId) return false;
      if (a.path === detail.meta.path) return true;
      const ap = a.path.replace(/\\/g, '/').trim().toLowerCase();
      if (!ap.endsWith('.excalidraw.png')) return false;
      const base = ap.split('/').pop() ?? ap;
      return imgRefs.some((r) => r === ap || r === base || r.endsWith(`/${base}`));
    }) ?? null;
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

  const startAndSend = async (promptText: string) => {
    const clean = promptText.trim();
    if (!clean || creating) return;
    if (!hostId || !tool) {
      toast(t('aiSideNoHost'), 'error');
      return;
    }
    const originKey = `${detail.meta.vaultId}::${detail.meta.path}`;
    const originVaultId = detail.meta.vaultId;
    const originPath = detail.meta.path;
    const originTitle = detail.meta.title;
    const targetHost = hostId;
    const targetSrc = src;
    draftDropGenRef.current += 1;
    setCreating(true);
    try {
      const targetAgents = hostAgents(targetHost);
      const mcpSpec = agentCapsOf(targetHost, tool).mcp ? getNotesClientMcpSpec() : null;
      const fullPrompt = formatPromptWithSelection(clean);
      const { tool: legacyTool, acpAgentId } = splitAgentId(tool);
      const created = await rpc<SessionInfo>(targetHost, 'session.create', {
        agent: tool,
        tool: legacyTool,
        ...(acpAgentId ? { acpAgentId } : {}),
        mode: 'structured',
        cwd,
        sideChat: true,
        accountId: !acpAgentId && accountId ? accountId : undefined,
        permissionMode: permModes(tool, 'structured', targetAgents).some((m) => m[0] === perm)
          ? perm
          : defaultSidePerm(tool, targetAgents),
        model: model || undefined,
        effort: sendEffort || undefined,
        modelConfig: cursorModel ? pickConfig(cfgOptions, config) : undefined,
        clientMcp: mcpSpec ? [mcpSpec] : undefined,
        appendSystemPrompt: buildCopilotSystemPrompt(detail, policy),
        title: deriveSideTitle(`Notes · ${originTitle}`),
      });
      recordAgentUse(tool);
      const desktopHost = targetSrc ? unmapHost(targetSrc, targetHost) ?? targetHost : targetHost;
      await notesCall(
        'notes.sessionPolicy.set',
        { hostId: desktopHost, sessionId: created.id, policy },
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
          title: created.title || originTitle,
          agent: sessionAgentId(created) ?? created.tool,
          tool: created.tool,
        },
        targetSrc,
      ).catch(() => {});

      if (noteKeyRef.current === originKey) {
        manualNewThreadRef.current = false;
        setActiveRef({ hostId: targetHost, sessionId: created.id });
        imeQueue.reset();
        draftPromptRef.current = '';
        setDraftPrompt('');
        onClearSelection();
      }
      await rpc(targetHost, 'session.send', { sessionId: created.id, text: fullPrompt });
    } catch (e) {
      errorToast(e);
    } finally {
      setCreating(false);
    }
  };

  const sendQuickIntent = async (instruction: string) => {
    if (activeRef && activeInfo) {
      const fullPrompt = formatPromptWithSelection(instruction);
      onClearSelection();
      try {
        await rpc(activeRef.hostId, 'session.send', { sessionId: activeRef.sessionId, text: fullPrompt });
      } catch (e) {
        errorToast(e);
      }
      return;
    }
    await startAndSend(instruction);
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
            { label: t('quickCheckCode'), prompt: t('quickCheckCodePrompt') },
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
              { label: t('quickCheckCode'), prompt: t('quickCheckCodePrompt') },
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
              { label: t('quickCheckCode'), prompt: t('quickCheckCodePrompt') },
              { label: t('quickMakeTodos'), prompt: t('quickMakeTodosPrompt') },
            ];

  const promoteToFullSession = () => {
    openNewSession({
      hostId: hostId || undefined,
      cwd: cwd !== '~' ? cwd : undefined,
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

  const startNewThread = () => {
    manualNewThreadRef.current = true;
    setActiveRef(null);
    setDraftPrompt('');
    requestAnimationFrame(() => inputRef.current?.focus());
  };

  const togglePolicy = () => {
    const next: NoteCopilotPolicy = policy === 'confirm' ? 'direct' : 'confirm';
    setPolicy(next);
    lsSet('notes-copilot-policy', next);
  };

  const cwdShort = cwd.replace(/\\/g, '/').split('/').filter(Boolean).pop() || cwd;
  const activeBadge = activeInfo
    ? resolveSessionBadge(activeInfo, effectiveAgentsList, effectiveAcpAgents)
    : tool
      ? (() => {
          const d = resolveAgentDisplay(tool, effectiveAgentsList, effectiveAcpAgents);
          return { tool: splitAgentId(tool).tool, label: d.label, color: d.color };
        })()
      : null;
  const activeToolLabel = activeBadge?.label || (activeInfo ? activeInfo.tool : tool || t('aiSideNoTool'));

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
            {activeRef && (
              <button
                type="button"
                className="icon-btn"
                title={t('aiSideNewThread')}
                onClick={startNewThread}
              >
                <Icon name="plus" size={14} />
              </button>
            )}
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

      {/* Compact Tool / Account / Project Directory / Policy Chips */}
      <div className="nai-subbar">
        <AgentPicker
          items={availableAgents}
          value={tool}
          disabled={!!activeInfo || availableAgents.length === 0}
          footerNote={tap('mcpOnlyFooterHint')}
          onSelect={(tk) => setPickedTool(tk)}
          renderTrigger={({ open, toggle, ref }) => (
            <button
              ref={ref}
              type="button"
              className={`nai-chip${open ? ' active' : ''}`}
              disabled={!!activeInfo || availableAgents.length === 0}
              aria-expanded={open}
              aria-haspopup="dialog"
              onClick={toggle}
            >
              {activeBadge ? <ToolBadge tool={activeBadge.tool} size={12} label={activeBadge.label} color={activeBadge.color} /> : null}
              <span className="truncate">{activeToolLabel}</span>
              {!activeInfo && availableAgents.length > 1 && <Icon name="down" size={10} />}
            </button>
          )}
        />

        {canPickAccount && effectiveTool && (
          <button
            type="button"
            className="nai-chip nai-account-chip"
            disabled={!connected}
            title={activeInfo ? txSv('switchAccountTitle') : txNs('account')}
            onClick={(e) => {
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
                activeModel: activeInfo ? activeInfo.model : model || undefined,
                onPickAccountId: setAccountId,
                isValid: () =>
                  authCtxRef.current.mounted &&
                  authCtxRef.current.hostId === snapHost &&
                  authCtxRef.current.agentId === snapAgent &&
                  authCtxRef.current.sessionId === snapSessionId,
                manageLabel: txNs('manageAccounts'),
              });
            }}
          >
            <Icon name="key" size={11} />
            <span className="truncate">
              {resolveAgentActiveAuthLabel({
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
              })}
            </span>
            <Icon name="down" size={10} />
          </button>
        )}

        {!mobile && (
          <button
            type="button"
            className="nai-chip"
            disabled={!!activeInfo}
            title={cwd}
            onClick={async (e) => {
              const recentCwds = Array.from(
                new Set(
                  (sessionsByHost[hostId] ?? [])
                    .filter((s) => isHostSession(s) && s.cwd)
                    .map((s) => s.cwd),
                ),
              ).slice(0, 6);
              openMenu(e, [
                ...recentCwds.map((dir) => ({
                  label: dir.replace(/\\/g, '/').split('/').filter(Boolean).pop() || dir,
                  icon: 'folder',
                  active: dir === cwd,
                  run: () => setPickedCwd(dir),
                })),
                ...(recentCwds.length ? (['-'] as const) : []),
                {
                  label: t('aiSidePickDir'),
                  icon: 'edit',
                  run: async () => {
                    const next = (await askText({ title: t('aiSidePickDir'), value: cwd }))?.trim();
                    if (next) setPickedCwd(next);
                  },
                },
                ...(connectedHosts.length > 1
                  ? [
                      '-' as const,
                      ...connectedHosts.map((h) => ({
                        label: h.config.name,
                        icon: h.config.kind === 'local' ? 'laptop' : 'server',
                        active: h.config.id === hostId,
                        run: () => setPickedHostId(h.config.id),
                      })),
                    ]
                  : []),
              ]);
            }}
          >
            <Icon name="folder" size={11} />
            <span className="truncate">{cwdShort}</span>
            {!activeInfo && <Icon name="down" size={10} />}
          </button>
        )}

        <button
          type="button"
          className={`nai-chip ${policy === 'confirm' ? 'accent' : 'direct'}`}
          title={t('aiSidePolicyHint')}
          onClick={togglePolicy}
        >
          <span>{policy === 'confirm' ? t('aiSidePolicyConfirm') : t('aiSidePolicyDirect')}</span>
        </button>

        {embedded && !mobile && (
          <div className="nai-sub-acts">
            {activeRef && (
              <button
                type="button"
                className="icon-btn"
                style={{ width: 22, height: 22 }}
                title={t('aiSideNewThread')}
                onClick={startNewThread}
              >
                <Icon name="plus" size={13} />
              </button>
            )}
            <button
              type="button"
              className="icon-btn"
              style={{ width: 22, height: 22 }}
              title={t('aiSidePromote')}
              onClick={promoteToFullSession}
            >
              <Icon name="external" size={12} />
            </button>
          </div>
        )}
      </div>

      {/* Main Message Stream or Empty Onboarding */}
      <div className="nai-body">
        {activeRef && activeInfo ? (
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
        ) : (
          <div className="nai-empty">
            <div className="nai-empty-ic">
              <Icon name="sideChat" size={18} />
            </div>
            <div className="nai-empty-title">{t('aiSideEmptyTitle')}</div>
            <p className="nai-empty-desc">{t('aiSideEmptyDesc')}</p>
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

      {/* Selection Reference Chip + Quick Intents + Composer */}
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
            <button type="button" className="icon-btn" style={{ width: 18, height: 18 }} onClick={onClearSelection} aria-label={t('close')}>
              <Icon name="x" size={10} />
            </button>
          </div>
        )}

        <div className="nai-quick-pills">
          {quickIntents.map((q) => (
            <button
              key={q.label}
              type="button"
              className="nai-qpill"
              disabled={creating || !hostId || !tool}
              onClick={() => void sendQuickIntent(q.prompt)}
            >
              {q.label}
            </button>
          ))}
        </div>

        {activeRef && activeInfo ? (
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
              transformSend={(txt) => formatPromptWithSelection(txt)}
              onAfterSend={() => onClearSelection()}
            />
            {!mobile && <StatusLine hostId={activeRef.hostId} info={activeInfo} events={data.events} compact />}
            <MobileSubagentDrawer hostId={activeRef.hostId} info={activeInfo} />
          </div>
        ) : (
          <div
            className={`composer nai-draft-box ${draftDrag ? 'drag' : ''}`}
            onDragOver={(e) => {
              const isLocalDraftHost = hosts.find((h) => h.config.id === hostId)?.config.kind === 'local';
              if (supportsLocalDropPaths() && isLocalDraftHost && !creating && hostId && tool && hasExternalFiles(e.dataTransfer)) {
                e.preventDefault();
                e.dataTransfer.dropEffect = 'copy';
                setDraftDrag(true);
              }
            }}
            onDragLeave={(e) => {
              if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDraftDrag(false);
            }}
            onDrop={(e) => {
              setDraftDrag(false);
              if (!hasExternalFiles(e.dataTransfer)) return;
              const isLocalDraftHost = hosts.find((h) => h.config.id === hostId)?.config.kind === 'local';
              if (!supportsLocalDropPaths() || !isLocalDraftHost || creating || !hostId || !tool) return;
              e.preventDefault();
              const entries = extractDroppedEntries(e.dataTransfer);
              if (!entries.length) return;
              const focusIntent = focusGuard.beginFocusIntent({
                activateWindow: true,
                dropPoint: { x: e.clientX, y: e.clientY },
              });
              const fs = entries.map((x) => x.file);
              const originNoteKey = noteKeyRef.current;
              const originHostId = hostId;
              const originGen = draftDropGenRef.current;
              void resolveDroppedLocalPaths(fs).then((resolved) => {
                if (
                  !resolved ||
                  !mountedRef.current ||
                  noteKeyRef.current !== originNoteKey ||
                  draftHostIdRef.current !== originHostId ||
                  draftDropGenRef.current !== originGen ||
                  creatingRef.current ||
                  activeRefStateRef.current
                ) {
                  return;
                }
                const refs = resolved.filter((r): r is { path: string; isDir: boolean } => Boolean(r?.path)).map((r) => refOf(r.path));
                if (refs.length) {
                  imeQueue.enqueueOrRun(refs.join(''), focusIntent.isActive(), applyDraftInsertNow);
                }
              });
            }}
          >
            <textarea
              ref={inputRef}
              rows={mobile ? 2 : 3}
              value={draftPrompt}
              placeholder={hostId && tool ? t('aiSidePlaceholder') : t('aiSideNoHost')}
              disabled={creating || !hostId || !tool}
              onChange={(e) => {
                draftPromptRef.current = e.target.value;
                setDraftPrompt(e.target.value);
              }}
              onCompositionStart={() => imeQueue.onCompositionStart()}
              onCompositionEnd={() => imeQueue.onCompositionEnd((combined, focus) => applyDraftInsertNow(combined, focus))}
              onFocus={() => imeQueue.onFocus?.()}
              onBlur={() => imeQueue.onBlur((combined, focus) => applyDraftInsertNow(combined, focus))}
              onKeyDown={(e) => {
                if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                if (e.key === 'Tab' && e.shiftKey && tool) {
                  e.preventDefault();
                  setPerm(nextPerm(tool, 'structured', perm, effectiveAgentsList));
                  return;
                }
                if (e.key === 'Enter' && !e.shiftKey && !mobile) {
                  e.preventDefault();
                  void startAndSend(flushDraftIme());
                }
              }}
            />
            <div className="composer-tools nai-draft-tools">
              {tool && (
                <PermPicker
                  tool={tool}
                  agents={effectiveAgentsList}
                  mode="structured"
                  value={perm}
                  onChange={setPerm}
                  open={permOpen}
                  setOpen={setPermOpen}
                />
              )}
              <span className="composer-spacer" />
              {tool && (
                <ModelMenu
                  tool={tool}
                  agents={effectiveAgentsList}
                  model={model}
                  effort={sendEffort}
                  models={modelList}
                  portal
                  resetKey={`${hostId}/${tool}`}
                  configOptions={shownConfig}
                  configPending={!!cursorModel && cfgOptions === null}
                  onModel={(id) => {
                    setModel(id);
                    const m = modelList?.find((x) => x.id === id);
                    if (effort && m && !(m.efforts ?? []).includes(effort)) setEffort('');
                  }}
                  onEffort={setEffort}
                  onConfig={(id, value) => setConfig((c) => ({ ...c, [id]: value }))}
                  onCustom={async () => {
                    const v = (
                      await askText({
                        title: txNs('model'),
                        value: model,
                        placeholder: txNs('leaveEmptyForToolDefault'),
                      })
                    )?.trim();
                    if (v !== undefined) setModel(v);
                  }}
                />
              )}
              <button
                type="button"
                className={`send-btn ${creating ? 'loading' : ''}`}
                disabled={creating || !draftPrompt.trim() || !hostId || !tool}
                onClick={() => void startAndSend(flushDraftIme())}
                aria-label={t('aiSideSend')}
                title={t('aiSideSend')}
              >
                {creating ? <span className="spinner send-spin" /> : <Icon name="arrowUp" size={16} />}
              </button>
            </div>
          </div>
        )}
      </div>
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
