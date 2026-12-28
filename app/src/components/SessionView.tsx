import { ComputerUsePanel } from './ComputerUsePanel';
import { BrowserUsePanel } from './BrowserUsePanel';
import { canUseComputer } from '../computerUse';
import { resolveBrowserEngine } from '../browserEngine';
import { canUseBrowser } from '../browserUse';
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type CSSProperties } from 'react';
import { createPortal } from 'react-dom';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { hasNoPrimaryOrCtrlMod, isImeComposing, isMacPlatform, isPrimaryMod } from '../keyboard';
import { errorToast, getSessionStructureVersion, getState, hostStatus, hydrateSessionFromCache, loadOlder, loadUserMessages, navigate, openBrowserCopilot, replaceView, retrySessionSync, setState, skey, toast, useSessionStructure, useStore } from '../store';
import { rpc } from '../transport';
import { countPendingApprovalSessions } from '../overview';
import { agentCaps, isAiSession, normDirPath, resolveSessionBadge, sessionAgentId, sessionToolLabel, type QuestionAnswer } from '../types';
import { hasAgentAuth, resolveAgentActiveAuthLabel } from '../agentAuthMenu';
import { isMobile, lsGet, lsSet, shortPath, STATUS_LABEL } from '../util';
import {
  clearSessionStatusBar,
  getGitChangedVersion,
  getSessionGitChanged,
  setSessionStatusBar,
  subscribeGitChanged,
  type SessionBrowserBarMeta,
} from '../globalStatusBarState';
import { cancelAgentAuthMenu, openAgentAuthMenu } from './AgentAuthMenu';
import { openMenu } from './Overlay';
import { writeClipboard } from '../clipboard';
import { exportSession, OPEN_CHANGES, OPEN_FILE, openFileInPanel, openFilesInPanel, renameSession, renameWorktreeBranch, sessionMenu, showChanges, showTurnDiff, takeOpenChangesCwd } from './SessionActions';
import { AI_PREFIX } from './AiBrowser';
import { beginWidthDrag, FilePanel } from './FilePanel';
import {
  NARROW_SPLIT_OVERLAY_PX,
  filePanelCwdKey,
  filePanelOpenKey,
  filePanelViewKey,
  readFilePanelFull,
  resolveInitialPanelFull,
  resolvePanelFullOnOpen,
  writeFilePanelFull,
} from '../filePanelLayout';
import { openWorktreeSpaceModal } from './WorktreeSpaceModal';
import { SideChatsMenu, sideTabPath, startSideChat } from './SideChatTab';
import { useSessionPrewarm } from './useSessionPrewarm';
import { TermPanel } from './TermPanel';
import { AsyncAskCard, ChatView, openAsyncAsk, PermissionCard, type UserReeditTarget } from './ChatView';
import { PlanDock } from './PlanDock';
import { LimitDock } from './LimitDock';
import { ScheduleDock } from './ScheduleDock';
import { WorktreeDock } from './WorktreeDock';
import { Composer, FILE_MAX, startReeditToComposer, uploadChunked } from './Composer';
import { extractDroppedEntries, hasExternalFiles, planChatDrop, resolveDroppedLocalPaths } from '../dropFiles';
import { Icon, StatusSpinner, ToolBadge } from './Icon';
import { PromptOutlinePanel, PromptOutlineSheet, PromptStickyBar, PromptTickRail, buildPromptEntries, type PromptEntry } from './PromptNav';
import { TerminalView } from './TerminalView';
import { TermTools } from './TermTools';
import { StatusLine } from './StatusLine';
import { BgTasks } from './BgTasks';
import { MobileSubagentDrawer } from './SubagentTab';
import { UsageDialog } from './UsageDialog';
import { SessionMemoryDrawer } from './MemoryView';
import { SessionNotesTab } from './notes/SessionNotesTab';
import { dismissNoteActivity, dismissNoteActivityByPendingId, ensureSessionNotesMcp, notesCall, useNotesState } from '../notes';
import { filterSessionComposerNoteActivities, isHtmlNotePath, isNotebookNotePath } from '../chatNoteParse';
import { rpcErrorDetail } from '../rpcError';
import { noteTabPath } from '../noteTabPath';
import { SessionBotBar } from './BotsSection';
import { BotAvatar } from './BotAvatar';
import { normSrc, requestEditBotAvatar, useBots } from '../bots';
import { SessionTriageBar } from '../homeQuick';
import { BrowserSessionView } from './BrowserSessionView';
import { NATIVE_WEB } from './NativeWeb';

const t = getT('sessionView');
const tc = getT('composer');
const tp = getT('promptNav');
/** Sessions whose AI browser view was opened automatically in this window */
const autoOpened = new Set<string>();

function useNarrowViewport() {
  const [narrow, setNarrow] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 760px)').matches
      : isMobile(),
  );
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 760px)');
    const sync = () => setNarrow(mq.matches);
    sync();
    mq.addEventListener('change', sync);
    return () => mq.removeEventListener('change', sync);
  }, []);
  return narrow;
}

export function SessionView({
  hostId,
  sessionId,
  seq,
  focusNonce,
}: {
  hostId: string;
  sessionId: string;
  seq?: number;
  focusNonce?: number;
}) {
  const key = skey(hostId, sessionId);
  const hostSessions = useStore((s) => s.sessions[hostId]);
  const info = useMemo(() => hostSessions?.find((x) => x.id === sessionId), [hostSessions, sessionId]);
  const sessionBot = useBots((s) =>
    info?.bot?.role === 'bot' ? s.byHost[normSrc(hostId)]?.list?.find((b) => b.config.id === info.bot!.botId) : undefined,
  );
  const hasInfo = !!info;
  const data = useSessionStructure(key, hasInfo);
  const streamVersion = hasInfo ? getSessionStructureVersion(key) : -1;
  const parentExists = !!info?.parentId && !!hostSessions?.some((x) => x.id === info.parentId);
  useEffect(() => {
    if (!info?.parentId || !parentExists) return;
    const pid = info.parentId;
    const parentInfo = hostSessions?.find((x) => x.id === pid);
    if (info.sideChat && parentInfo?.tool === 'browser' && !info.review) {
      openBrowserCopilot(hostId, pid, info.id);
    } else if (info.sideChat || info.review) {
      openFileInPanel(hostId, pid, sideTabPath(info.id));
    } else if (info.mode === 'structured' && info.tool !== 'shell' && info.tool !== 'files' && info.tool !== 'browser') {
      openFileInPanel(hostId, pid, `review:${info.id}`);
    } else if (info.tool === 'shell') {
      lsSet(`term-panel-${skey(hostId, pid)}`, true);
      lsSet(`term-tab-${pid}`, info.id);
    }
    replaceView({ kind: 'session', hostId, sessionId: pid });
  }, [hostId, info?.id, info?.parentId, info?.sideChat, info?.review, info?.mode, info?.tool, parentExists]);
  const sideChats = useMemo(
    () => (hostSessions ? hostSessions.filter((x) => x.parentId === sessionId && (x.sideChat || !!x.review)) : []),
    [hostSessions, sessionId],
  );
  const liveSideCount = sideChats.filter((x) => x.status === 'running' || x.status === 'starting').length;
  const attnSideCount = sideChats.filter((x) => x.pendingPermissions > 0 || x.status === 'waiting-permission').length;
  const connected = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.status === 'connected');
  const everConnectedKeyRef = useRef('');
  if (connected) everConnectedKeyRef.current = key;
  const everConnected = everConnectedKeyRef.current === key;
  const hostKind = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.config.kind);
  const hostName = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.config.name) || hostId;
  const agents = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const hostTools = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.tools);
  const acpAgents = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.acpAgents);
  const infoToolLabel = info ? sessionToolLabel(info, acpAgents, agents) : '';
  const [chatDrag, setChatDrag] = useState(false);
  const [wtMenuAnchor, setWtMenuAnchor] = useState<HTMLElement | null>(null);
  const authCtxRef = useRef({ mounted: true, hostId, sessionId });
  authCtxRef.current = { mounted: true, hostId, sessionId };
  useEffect(
    () => () => {
      authCtxRef.current.mounted = false;
      cancelAgentAuthMenu();
    },
    [],
  );
  useBack(!!wtMenuAnchor, () => setWtMenuAnchor(null));
  useEffect(() => {
    setChatDrag(false);
    setWtMenuAnchor(null);
    cancelAgentAuthMenu();
  }, [key, connected]);
  useEffect(() => {
    if (!info?.worktree) setWtMenuAnchor(null);
  }, [info?.worktree]);
  const attn = useStore((s) => countPendingApprovalSessions(s.sessions));
  const home = hostStatus(hostId).hello?.home;
  const desktopRevision = useMemo(() => data.events.reduce((seq, event) => event.kind === 'computer_use' && event.status === 'control' ? event.seq : seq, 0), [data.events, data.events.length]);
  const browserRevision = useMemo(() => data.events.reduce((seq, event) => event.kind === 'browser_use' ? event.seq : seq, 0), [data.events, data.events.length]);
  // The AI starts using the browser: show its live view in the file panel, once per session (closing the tab sticks)
  const lastAiAction = useMemo(() => {
    for (let i = data.events.length - 1; i >= 0; i--) {
      const e = data.events[i];
      if (e.kind === 'browser_use' && e.status === 'running') return e.seq;
    }
    return 0;
  }, [data.events, data.events.length]);
  const seenAiAction = useRef<number | null>(null);
  useEffect(() => {
    if (!data.loaded) return;
    if (seenAiAction.current === null) {
      seenAiAction.current = lastAiAction;
      return;
    }
    if (lastAiAction <= seenAiAction.current) return;
    seenAiAction.current = lastAiAction;
    if (autoOpened.has(key) || isMobile()) return;
    autoOpened.add(key);
    // Wide enough to read the page (not remembered as the panel width)
    setPanelW((w) => Math.max(w, Math.min(960, Math.round(window.innerWidth * 0.55))));
    openFileInPanel(hostId, sessionId, AI_PREFIX + sessionId);
  }, [lastAiAction, data.loaded]); // eslint-disable-line react-hooks/exhaustive-deps
  // Files session: no process and no chat, the page is the file panel (plus the bottom terminal)
  const filesOnly = info?.tool === 'files';
  // Browser session: persistent cookie-isolated web session with Cookie & AI Copilot drawer
  const browserOnly = info?.tool === 'browser';
  const standalonePanel = filesOnly || browserOnly;
  const sideTriggerRef = useRef<HTMLButtonElement>(null);
  const split = useRef<HTMLDivElement>(null);
  // Width of the workspace file panel (drag the left edge) and per-session full-screen state
  const [panelW, setPanelW] = useState(() => lsGet('file-panel-w', 640));
  const shouldOpenPanelOverlay = () => {
    if (typeof window === 'undefined' || window.innerWidth <= 760) return false;
    const w = split.current?.clientWidth ?? 0;
    return w > 0 && w < NARROW_SPLIT_OVERLAY_PX;
  };
  // Whether the file panel is open: remembered per session (like the bottom terminal), so opening it in one session doesn't open it in others
  const filesKey = filePanelOpenKey(key);
  const [files, setFiles] = useState(() => lsGet(filesKey, false));
  // Option 1A keep-alive: mount FilePanel on first open in this session and keep it mounted via CSS hidden until session unmount
  const [filesMounted, setFilesMounted] = useState(() => lsGet(filesKey, false));
  const [full, setFull] = useState(() =>
    resolveInitialPanelFull({
      open: lsGet(filesKey, false),
      savedFull: readFilePanelFull(key),
      standalone: standalonePanel,
      narrowOverlay: false,
    }),
  );
  const setPanelFull = (next: boolean) => {
    writeFilePanelFull(key, next);
    setFull(next);
  };
  const closeFilesPanel = () => {
    lsSet(filesKey, false);
    setFiles(false);
    writeFilePanelFull(key, false);
    setFull(false);
  };
  const openClosedFilesPanel = () => {
    lsSet(filesKey, true);
    setFiles(true);
    setFilesMounted(true);
    writeFilePanelFull(key, false);
    setFull(
      resolvePanelFullOnOpen({
        wasFull: false,
        savedFull: false,
        standalone: standalonePanel,
        narrowOverlay: shouldOpenPanelOverlay(),
      }),
    );
  };
  useEffect(() => {
    const f = lsGet(filesKey, false);
    setFiles(f);
    setFilesMounted(f);
    setFull(
      resolveInitialPanelFull({
        open: f,
        savedFull: readFilePanelFull(key),
        standalone: standalonePanel,
        narrowOverlay: shouldOpenPanelOverlay(),
      }),
    );
  }, [key, filesKey]); // eslint-disable-line react-hooks/exhaustive-deps
  const overlayInitKey = useRef('');
  useEffect(() => {
    if (!hasInfo || overlayInitKey.current === filesKey) return;
    overlayInitKey.current = filesKey;
    setFull(
      resolveInitialPanelFull({
        open: lsGet(filesKey, false),
        savedFull: readFilePanelFull(key),
        standalone: standalonePanel,
        narrowOverlay: shouldOpenPanelOverlay(),
      }),
    );
  }, [hasInfo, key, filesKey, standalonePanel]);
  // Lift Cmd/Ctrl+P QuickOpen globally inside SessionView when FilePanel is closed (FilePanel handles it when open)
  useEffect(() => {
    if (standalonePanel || files) return;
    const onKey = (e: KeyboardEvent) => {
      if (isImeComposing(e) || getState().palette) return;
      if (!isPrimaryMod(e) || e.shiftKey || e.altKey || e.key.toLowerCase() !== 'p') return;
      if (document.querySelector('.modal-bg, .dlg-bg, .palette-scrim, .qo-scrim')) return;
      const tgt = e.target as HTMLElement | null;
      if (tgt?.closest('.xterm, .term, .modal-bg, .dlg-bg, .palette, .qo')) return;
      e.preventDefault();
      openClosedFilesPanel();
      setTimeout(() => {
        window.dispatchEvent(new CustomEvent('yi-console:open-quick', { detail: { hostId, sessionId, mode: '' } }));
      }, 60);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [files, key, filesKey, standalonePanel, hostId, sessionId]);
  // Active directory in the file panel (defaults to info.cwd; can switch to any detected git worktree of the same repo)
  const panelCwdKey = filePanelCwdKey(key);
  const [panelCwd, setPanelCwd] = useState(() => lsGet(panelCwdKey, ''));
  // One-shot directory override from Overview's ProjectPanel / side chat "View changes" (never persisted to localStorage)
  const [tempPanelCwd, setTempPanelCwd] = useState(() => takeOpenChangesCwd(hostId, sessionId) ?? '');
  const prevInfoCwd = useRef(info?.cwd);
  useEffect(() => {
    setPanelCwd(lsGet(panelCwdKey, ''));
    setTempPanelCwd(takeOpenChangesCwd(hostId, sessionId) ?? '');
    prevInfoCwd.current = info?.cwd;
  }, [panelCwdKey]); // eslint-disable-line react-hooks/exhaustive-deps
  // Auto-follow the session's active workspace when a worktree is entered or changed
  useEffect(() => {
    if (!info?.cwd) return;
    if (prevInfoCwd.current && prevInfoCwd.current !== info.cwd) {
      lsSet(panelCwdKey, '');
      setPanelCwd('');
      setTempPanelCwd('');
    }
    prevInfoCwd.current = info.cwd;
  }, [info?.cwd, panelCwdKey]);
  const switchPanelCwd = (next: string) => {
    const val = !next || next === info?.cwd ? '' : next;
    lsSet(panelCwdKey, val);
    setPanelCwd(val);
    setTempPanelCwd('');
  };
  const defaultPanelCwd = panelCwd || info?.cwd || '';
  const activeFileCwd = tempPanelCwd || defaultPanelCwd;
  const [changesViewOpen, setChangesViewOpen] = useState(false);
  const [openFilesViewSeq, setOpenFilesViewSeq] = useState(0);
  useEffect(() => {
    setChangesViewOpen(false);
    setOpenFilesViewSeq(0);
  }, [hostId, sessionId]);
  useEffect(() => {
    if (!files) setChangesViewOpen(false);
  }, [files]);
  const gitChangedVersion = useSyncExternalStore(subscribeGitChanged, getGitChangedVersion, getGitChangedVersion);
  void gitChangedVersion;
  const passiveGitChanged = activeFileCwd ? getSessionGitChanged(hostId, activeFileCwd) : null;
  const toggleFiles = () => {
    if (files) closeFilesPanel();
    else openClosedFilesPanel();
  };
  // "View changes" / a file link in a reply: open the file panel (which switches itself to "Changes" or opens the file)
  useEffect(() => {
    const on = (e: Event) => {
      const d = (e as CustomEvent<{ hostId: string; sessionId: string; cwd?: string }>).detail;
      if (d.hostId !== hostId || d.sessionId !== sessionId) return;
      if (e.type === OPEN_CHANGES) {
        const oneShot = takeOpenChangesCwd(hostId, sessionId) ?? d.cwd ?? '';
        setTempPanelCwd(oneShot && oneShot !== defaultPanelCwd ? oneShot : '');
      } else {
        setTempPanelCwd('');
      }
      lsSet(filesKey, true);
      setFiles(true);
      setFilesMounted(true);
      setFull((prev) =>
        resolvePanelFullOnOpen({
          wasFull: prev,
          savedFull: readFilePanelFull(key),
          standalone: standalonePanel,
          narrowOverlay: shouldOpenPanelOverlay(),
        }),
      );
    };
    window.addEventListener(OPEN_CHANGES, on);
    window.addEventListener(OPEN_FILE, on);
    return () => {
      window.removeEventListener(OPEN_CHANGES, on);
      window.removeEventListener(OPEN_FILE, on);
    };
  }, [hostId, sessionId, key, filesKey, standalonePanel, defaultPanelCwd]);
  // Bottom terminal panel: toggle remembered per session, so opening it in one session doesn't pop up a terminal in others
  const termKey = `term-panel-${key}`;
  const [, bumpTerm] = useState(0);
  const term = lsGet(termKey, false);
  const toggleTerm = () => {
    lsSet(termKey, !term);
    bumpTerm((n) => n + 1);
  };
  // Mobile back key: collapse the file panel and the bottom terminal first (last opened closes first)
  useBack(files && !filesOnly, toggleFiles);
  useBack(term, toggleTerm);
  // A file is open in the panel: wider and resizable; with only the tree it's a narrow column
  const [fileOpen, setFileOpen] = useState(false);
  const [startingSide, setStartingSide] = useState(false);
  const [sideMenuAnchor, setSideMenuAnchor] = useState<{ right: number; bottom: number } | null>(null);
  const [usage, setUsage] = useState(false);
  const [memoryOpen, setMemoryOpen] = useState(false);
  const [notesOpen, setNotesOpen] = useState(false);
  const noteActivities = useNotesState((s) => s.activities);
  const notesMcpSpec = useNotesState((s) => s.bootstrap?.mcpSpec ?? null);
  useEffect(() => {
    if (!connected || !info || !notesMcpSpec) return;
    void ensureSessionNotesMcp(hostId, info);
  }, [connected, hostId, info?.id, info?.mode, info?.tool, info?.clientMcp, notesMcpSpec]);
  const sessionNoteActivities = useMemo(
    () => filterSessionComposerNoteActivities(noteActivities, sessionId),
    [noteActivities, sessionId],
  );
  useBack(notesOpen, () => setNotesOpen(false));
  const [recovering, setRecovering] = useState(false);
  const panelDragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => () => panelDragCleanupRef.current?.(), []);
  const dragPanel = (e: React.PointerEvent<HTMLDivElement>) => {
    const panelEl = e.currentTarget.nextElementSibling as HTMLElement | null;
    const w0 = Math.round(panelEl?.getBoundingClientRect().width ?? panelW);
    const splitW = split.current?.clientWidth ?? 1200;
    const minChat = Math.min(window.innerWidth <= 1100 ? 380 : 420, Math.floor(splitW / 2));
    const max = Math.max(0, splitW - minChat);
    const min = Math.min(420, max);
    beginWidthDrag(e, {
      initialWidth: w0,
      min,
      max,
      onMove: (w) => split.current?.style.setProperty('--panel-w', `${w}px`),
      onEnd: (w) => {
        setPanelW(w);
        lsSet('file-panel-w', w);
      },
      cleanupRef: panelDragCleanupRef,
    });
  };

  // When the session has exited, start the tool process as soon as the user starts typing/pasting (resuming takes 1–4 s), so it's mostly ready by send time
  const prewarm = useSessionPrewarm(hostId, info, connected);

  const isChatMode = !!info && info.tool !== 'files' && info.tool !== 'shell' && info.tool !== 'browser' && info.mode === 'structured';
  const prevLoadCtxRef = useRef('');
  useEffect(() => {
    const ctx = `${hostId}::${sessionId}::${connected ? 1 : 0}::${hasInfo ? 1 : 0}`;
    const ctxChanged = prevLoadCtxRef.current !== ctx;
    prevLoadCtxRef.current = ctx;
    if (connected && hasInfo) {
      if (ctxChanged) {
        void retrySessionSync(hostId, sessionId, !isChatMode);
      } else if (!data.syncError && (!data.loaded || !data.subscribed)) {
        void retrySessionSync(hostId, sessionId, !isChatMode);
      }
    } else if (!connected && hasInfo && !data.loaded) {
      hydrateSessionFromCache(hostId, sessionId).catch(() => {});
    }
    // data.loaded / data.subscribed: when a catch-up fetch failed or an inactive stream was released, reload/resubscribe
  }, [hostId, sessionId, connected, hasInfo, data.loaded, data.subscribed, data.syncError, isChatMode]);

  const pending = useMemo(() => {
    const open = new Map<string, any>();
    for (const e of data.events) {
      if (e.kind === 'permission_request') open.set(e.requestId, e);
      if (e.kind === 'permission_resolved') open.delete(e.requestId);
    }
    return [...open.values()];
  }, [data.events, data.events.length]);
  // Async questions (Codex request_user_input_async) don't block the tool; the one still unanswered is pinned with the approvals
  const ask = useMemo(() => openAsyncAsk(data.events), [data.events, data.events.length]);
  const skipKey = `asyncAskSkipped:${hostId}:${sessionId}`;
  const [skippedAsks, setSkippedAsks] = useState<string[]>(() => lsGet<string[]>(skipKey, []));
  useEffect(() => setSkippedAsks(lsGet<string[]>(skipKey, [])), [skipKey]);
  const skipAsk = (id: string) => {
    const next = [...skippedAsks.filter((x) => x !== id), id].slice(-50);
    setSkippedAsks(next);
    lsSet(skipKey, next);
  };
  const openAsk = ask && !skippedAsks.includes(ask.id) ? ask : null;

  const [, lang] = useLang();
  const mobileViewport = useNarrowViewport();
  useEffect(() => {
    setWtMenuAnchor(null);
  }, [mobileViewport]);
  const pinKey = `prompt-outline-pin-${key}`;
  const [outlinePinned, setOutlinePinned] = useState(() => lsGet(pinKey, false));
  useEffect(() => {
    setOutlinePinned(lsGet(pinKey, false));
  }, [pinKey]);
  const [outlineMode, setOutlineMode] = useState<'none' | 'hover' | 'click'>('none');
  const [promptScroll, setPromptScroll] = useState<{ activeSeq: number | null; stickyVisible: boolean }>({
    activeSeq: null,
    stickyVisible: false,
  });
  const [jumpReq, setJumpReq] = useState<{ seq: number; nonce: number } | null>(null);
  const [jumpingSeq, setJumpingSeq] = useState<number | null>(null);
  const jumpNonce = useRef(0);
  const stepAnchorRef = useRef<{ seq: number; until: number } | null>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const hoverTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const searchFocused = useRef(false);

  const clearHoverTimer = () => {
    if (hoverTimer.current) {
      clearTimeout(hoverTimer.current);
      hoverTimer.current = null;
    }
  };

  useEffect(() => {
    clearHoverTimer();
    searchFocused.current = false;
    stepAnchorRef.current = null;
    setOutlineMode('none');
    setJumpReq(null);
    setJumpingSeq(null);
    setPromptScroll({ activeSeq: null, stickyVisible: false });
    setSideMenuAnchor(null);
  }, [key]);

  useEffect(() => {
    if (!isChatMode || sideChats.length === 0) setSideMenuAnchor(null);
  }, [isChatMode, sideChats.length]);

  useEffect(() => () => clearHoverTimer(), []);

  const docked = isChatMode && outlinePinned && !mobileViewport && !files;

  const loadedUserSeqs = useMemo(() => {
    const s = new Set<number>();
    for (const e of data.events) {
      if (e.kind === 'user_message' && e.seq > 0) s.add(e.seq);
    }
    return s;
  }, [data.events, data.events.length]);

  const hostAgentsList = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const infoCaps = useMemo(() => agentCaps(info, hostAgentsList), [info, hostAgentsList]);
  const hideCompactCmd = infoCaps.compact.hideUserBubble;
  const prompts = useMemo(
    () =>
      buildPromptEntries(data.userMessages, loadedUserSeqs, hideCompactCmd, {
        images: (n) => tp('imagesSummary', { count: n }),
        refs: (n) => tp('refsSummary', { count: n }),
        empty: tp('emptyPromptFallback'),
      }),
    [data.userMessages, loadedUserSeqs, hideCompactCmd, lang],
  );
  const promptSeqs = useMemo(() => prompts.map((p) => p.seq), [prompts]);

  useEffect(() => {
    if (
      connected &&
      isChatMode &&
      data.loaded &&
      data.hasMore &&
      !data.userMessagesLoaded &&
      !data.userMessagesLoading &&
      !data.userMessagesUnsupported
    ) {
      loadUserMessages(hostId, sessionId).catch(() => {});
    }
  }, [
    connected,
    isChatMode,
    hostId,
    sessionId,
    data.loaded,
    data.hasMore,
    data.userMessagesLoaded,
    data.userMessagesLoading,
    data.userMessagesUnsupported,
  ]);

  const jumpToPrompt = (targetSeq: number) => {
    stepAnchorRef.current = { seq: targetSeq, until: Date.now() + 900 };
    setJumpingSeq(targetSeq);
    setJumpReq({ seq: targetSeq, nonce: ++jumpNonce.current });
  };

  const stepPrompt = (delta: -1 | 1) => {
    if (!prompts.length) return;
    const anchorSeq =
      stepAnchorRef.current && Date.now() < stepAnchorRef.current.until
        ? stepAnchorRef.current.seq
        : promptScroll.activeSeq;
    let curIdx = anchorSeq != null ? prompts.findIndex((p) => p.seq === anchorSeq) : prompts.length - 1;
    if (curIdx < 0) curIdx = prompts.length - 1;
    const nextIdx = Math.max(0, Math.min(prompts.length - 1, curIdx + delta));
    const target = prompts[nextIdx];
    if (target && (nextIdx !== curIdx || target.seq !== anchorSeq)) {
      jumpToPrompt(target.seq);
    }
  };

  const stepPromptRef = useRef(stepPrompt);
  stepPromptRef.current = stepPrompt;
  useEffect(() => {
    if (!isChatMode || prompts.length === 0) return;
    const onKey = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      if (getState().palette) return;
      if (!e.altKey || !e.shiftKey || !hasNoPrimaryOrCtrlMod(e)) return;
      if (isMacPlatform()) {
        const el = e.target instanceof Element ? e.target : document.activeElement;
        if (el?.closest('input, textarea, [contenteditable="true"], [contenteditable=""], .cm-editor')) return;
      }
      if (e.key === 'ArrowUp' || e.key === 'ArrowDown') {
        e.preventDefault();
        stepPromptRef.current(e.key === 'ArrowUp' ? -1 : 1);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [isChatMode, prompts.length]);

  const scheduleHoverClose = () => {
    clearHoverTimer();
    hoverTimer.current = setTimeout(() => {
      if (!searchFocused.current) setOutlineMode((m) => (m === 'hover' ? 'none' : m));
    }, 220);
  };

  const openHoverOutline = () => {
    clearHoverTimer();
    hoverTimer.current = setTimeout(() => {
      hoverTimer.current = null;
      setOutlineMode((m) => (m === 'none' ? 'hover' : m));
    }, 180);
  };

  const closeOutline = () => {
    clearHoverTimer();
    searchFocused.current = false;
    if (docked) {
      setOutlinePinned(false);
      lsSet(pinKey, false);
    }
    setOutlineMode('none');
  };

  const togglePinOutline = () => {
    const next = !outlinePinned;
    setOutlinePinned(next);
    lsSet(pinKey, next);
    clearHoverTimer();
    if (next && files && !mobileViewport) {
      closeFilesPanel();
      setFileOpen(false);
    }
    setOutlineMode(next ? 'none' : 'click');
  };

  const toggleOutlineBtn = () => {
    clearHoverTimer();
    if (docked) {
      setOutlinePinned(false);
      lsSet(pinKey, false);
      setOutlineMode('none');
      return;
    }
    setOutlineMode((m) => (m === 'click' ? 'none' : 'click'));
  };

  useBack(!mobileViewport && !docked && outlineMode === 'click', () => setOutlineMode('none'));

  useEffect(() => {
    if (mobileViewport || docked || outlineMode === 'none') return;
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        clearHoverTimer();
        searchFocused.current = false;
        setOutlineMode('none');
      }
    };
    const onDown = (e: PointerEvent) => {
      const target = e.target as HTMLElement | null;
      if (target?.closest('[data-outline-trigger]')) return;
      if (popoverRef.current && target && !popoverRef.current.contains(target)) {
        clearHoverTimer();
        searchFocused.current = false;
        setOutlineMode('none');
      }
    };
    window.addEventListener('keydown', onKey, true);
    document.addEventListener('pointerdown', onDown);
    return () => {
      window.removeEventListener('keydown', onKey, true);
      document.removeEventListener('pointerdown', onDown);
    };
  }, [mobileViewport, docked, outlineMode]);

  const showRail = isChatMode && !mobileViewport && !docked && !files && prompts.length >= 2;
  const outlineActive = docked || outlineMode !== 'none';
  const refillPrompt = (entry: PromptEntry) => {
    const ev = data.events.find((e) => e.kind === 'user_message' && e.seq === entry.seq);
    const images = ev && ev.kind === 'user_message' ? (ev.images ?? []) : [];
    startReeditToComposer(hostId, sessionId, {
      seq: entry.seq,
      ts: entry.ts,
      rawText: entry.rawText,
      images,
    });
  };

  const answer = useCallback(
    async (requestId: string, optionId: string, answers?: QuestionAnswer[]) => {
      try {
        await rpc(hostId, 'session.permission', { sessionId, requestId, optionId, answers });
      } catch (e) {
        errorToast(e);
      }
    },
    [hostId, sessionId],
  );
  const handleRetrySync = useCallback(() => {
    void retrySessionSync(hostId, sessionId);
  }, [hostId, sessionId]);
  const handleLoadOlder = useCallback(
    (targetSeq?: number) => {
      loadOlder(hostId, sessionId, targetSeq).catch(errorToast);
    },
    [hostId, sessionId],
  );
  const handleJumpDone = useCallback(() => {
    setJumpingSeq(null);
  }, []);
  const handlePromptScrollState = useCallback(
    (st: { activeSeq: number | null; stickyVisible: boolean }) => {
      if (stepAnchorRef.current && st.activeSeq === stepAnchorRef.current.seq) {
        stepAnchorRef.current = null;
      }
      setPromptScroll(st);
    },
    [],
  );
  const handleOpenTurnDiff = useCallback(
    (turn: number) => {
      showTurnDiff(hostId, sessionId, turn);
    },
    [hostId, sessionId],
  );
  const handleReedit = useCallback(
    (msg: UserReeditTarget) => {
      startReeditToComposer(hostId, sessionId, msg);
    },
    [hostId, sessionId],
  );

  const canSwitchAuth = !!info && hasAgentAuth(infoCaps);
  const activeAccountLabel = useMemo(() => {
    if (!info || !canSwitchAuth) return '';
    return resolveAgentActiveAuthLabel({
      caps: infoCaps,
      agents,
      tools: hostTools,
      agentId: sessionAgentId(info) ?? info.tool,
      legacyTool: info.tool,
      sessionAccountLabel: info.accountLabel,
      defaultLabel: t('defaultAccount'),
    });
  }, [info, canSwitchAuth, infoCaps, agents, hostTools, lang]);
  const browserMeta = useMemo<SessionBrowserBarMeta | null>(() => {
    if (!browserOnly || !info?.browser) return null;
    const engine = resolveBrowserEngine(
      NATIVE_WEB,
      hostKind ? hostKind === 'local' : hostId === 'local',
      info.browser.engine,
    );
    return {
      profileName: info.browser.profileName,
      color: info.browser.color,
      engineLabel: engine === 'native' ? t('browserEngineNativeShort') : 'Chrome (CDP)',
    };
  }, [browserOnly, info?.browser, hostKind, hostId, lang]);
  const cwdShort = useMemo(
    () => (info ? shortPath(info.worktree?.repoRoot ?? info.cwd, home) : ''),
    [info?.worktree?.repoRoot, info?.cwd, home],
  );
  const isTerminalMode = !!info && !filesOnly && !browserOnly && info.mode === 'terminal';

  const statusBarRef = useRef({ info, infoCaps, connected, activeFileCwd });
  statusBarRef.current = { info, infoCaps, connected, activeFileCwd };

  const handleOpenAuthMenu = useCallback(
    (anchor: { clientX: number; clientY: number }) => {
      const cur = statusBarRef.current;
      if (!cur.connected || !cur.info || !hasAgentAuth(cur.infoCaps)) return;
      const agentId = sessionAgentId(cur.info) ?? cur.info.tool;
      const snapHost = hostId;
      const snapSession = sessionId;
      void openAgentAuthMenu({
        hostId: snapHost,
        agentId,
        legacyTool: cur.info.tool,
        caps: cur.infoCaps,
        anchor,
        session: cur.info,
        isValid: () =>
          authCtxRef.current.mounted &&
          authCtxRef.current.hostId === snapHost &&
          authCtxRef.current.sessionId === snapSession,
        manageLabel: t('manageAccounts'),
      });
    },
    [hostId, sessionId],
  );

  const handleOpenWorktreeMenu = useCallback((anchorEl: HTMLElement) => {
    setWtMenuAnchor((cur) => (cur === anchorEl ? null : anchorEl));
  }, []);

  const handleOpenUsage = useCallback(() => {
    setUsage(true);
  }, []);

  const handleOpenChanges = useCallback(() => {
    const cur = statusBarRef.current;
    if (!cur.info) return;
    showChanges(
      hostId,
      sessionId,
      cur.activeFileCwd && cur.activeFileCwd !== cur.info.cwd ? cur.activeFileCwd : undefined,
    );
  }, [hostId, sessionId]);

  const handleCopyPath = useCallback(() => {
    const cwdToCopy = statusBarRef.current.info?.cwd;
    if (!cwdToCopy) return;
    void writeClipboard(cwdToCopy).then((ok) => {
      if (ok) toast(t('pathCopied'));
    });
  }, []);

  useEffect(() => {
    if (!info || (info.parentId && parentExists)) {
      clearSessionStatusBar(hostId, sessionId);
      return;
    }
    setSessionStatusBar({
      hostId,
      hostName,
      hostConnected: connected,
      sessionId,
      info,
      events: data.events,
      home,
      toolLabel: infoToolLabel,
      agents,
      acpAgents,
      canSwitchAuth,
      activeAccountLabel,
      branch: info.worktree?.branch ?? null,
      cwdShort,
      isTerminalMode,
      isFilesOnly: filesOnly,
      isBrowserOnly: browserOnly,
      browserMeta,
      onOpenAuthMenu: canSwitchAuth ? handleOpenAuthMenu : undefined,
      onOpenWorktreeMenu: info.worktree ? handleOpenWorktreeMenu : undefined,
      onOpenUsage: !filesOnly && !browserOnly && info.tool !== 'shell' ? handleOpenUsage : undefined,
      onOpenChanges:
        !filesOnly && !browserOnly && info.tool !== 'shell' && info.bot?.role !== 'bot'
          ? handleOpenChanges
          : undefined,
      onCopyPath: info.cwd ? handleCopyPath : undefined,
    });
  }, [
    hostId,
    hostName,
    connected,
    sessionId,
    info,
    parentExists,
    data.events,
    data.events.length,
    streamVersion,
    home,
    infoToolLabel,
    agents,
    acpAgents,
    canSwitchAuth,
    activeAccountLabel,
    cwdShort,
    isTerminalMode,
    filesOnly,
    browserOnly,
    browserMeta,
    handleOpenAuthMenu,
    handleOpenWorktreeMenu,
    handleOpenUsage,
    handleOpenChanges,
    handleCopyPath,
  ]);

  useEffect(
    () => () => {
      clearSessionStatusBar(hostId, sessionId);
    },
    [hostId, sessionId],
  );

  if (!info) {
    return (
      <div className="center-msg">
        {connected ? t('sessionNotFoundOrDeleted') : t('hostNotConnected')}
        <button className="btn" onClick={() => navigate({ kind: 'home' })}>
          {t('backToOverview')}
        </button>
      </div>
    );
  }
  if (info.parentId && parentExists) {
    return null;
  }

  const alive = info.status !== 'exited' && info.status !== 'error';

  const sendText = async (text: string) => {
    try {
      await rpc(hostId, 'session.send', { sessionId, text, images: [], queue: true });
    } catch (e) {
      errorToast(e);
    }
  };

  const act = async (method: string, params: Record<string, unknown> = {}, ok?: string) => {
    try {
      await rpc(hostId, method, { sessionId, ...params });
      if (ok) toast(ok);
    } catch (e) {
      errorToast(e);
    }
  };

  const rename = () => renameSession(hostId, info);

  const handleChatDrop = async (dt: DataTransfer) => {
    const entries = extractDroppedEntries(dt);
    if (!entries.length) return;
    if (!connected) {
      toast(t('hostNotConnected'), 'error');
      return;
    }
    const dropFiles = entries.map((e) => e.file);
    const hints = entries.map((e) => e.isDirHint);
    const isLocalHost = hostKind === 'local';
    const resolved = isLocalHost ? await resolveDroppedLocalPaths(dropFiles) : null;
    const plan = planChatDrop(dropFiles, { isLocalHost, resolved, dirHints: hints });
    const opened: string[] = [];
    for (const item of plan) {
      if (item.kind === 'open-local') {
        opened.push(item.path);
        continue;
      }
      if (item.kind === 'error-dir') {
        errorToast(new Error(tc('isAFolderOrEmpty', { name: item.name })));
        continue;
      }
      const f = item.file;
      try {
        if (f.size > FILE_MAX) throw new Error(tc('exceeds50mb', { name: f.name }));
        if (!f.size && !f.type) throw new Error(tc('isAFolderOrEmpty', { name: f.name }));
        const done = toast(t('openingDroppedFile', { name: f.name }), 'loading');
        try {
          const uploadedPath = await uploadChunked(hostId, sessionId, f, () => {});
          if (uploadedPath) opened.push(uploadedPath);
        } finally {
          done();
        }
      } catch (err) {
        errorToast(err);
      }
    }
    if (opened.length) openFilesInPanel(hostId, sessionId, opened);
  };

  // Manual recovery after the tool process exited abnormally (killed, crashed): restart it on the original tool session without sending a message
  const recover = async () => {
    setRecovering(true);
    try {
      await rpc(hostId, 'session.resume', { sessionId });
    } catch (e) {
      errorToast(e);
    } finally {
      setRecovering(false);
    }
  };

  return (
    <div className="session-split" ref={split} style={{ '--panel-w': `${panelW}px` } as React.CSSProperties}>
    <div className="session-view">
      <SessionTriageBar hostId={hostId} sessionId={sessionId} info={info} />
      <header className="session-head">
        <button className="icon-btn show-mobile session-nav-btn" onClick={() => setState({ sidebarOpen: true })} aria-label={t('menu')}>
          <Icon name="menu" />
          {attn > 0 && <span className="badge">{attn}</span>}
        </button>
        {info.bot?.role === 'bot' ? (
          <BotAvatar
            avatar={sessionBot?.config.avatar}
            botId={info.bot.botId}
            name={sessionBot?.config.name || info.title}
            size={28}
            editable={!!sessionBot}
            onClick={sessionBot ? () => requestEditBotAvatar(hostId, info.bot!.botId) : undefined}
          />
        ) : (() => {
          const badge = resolveSessionBadge(info, agents, acpAgents);
          return <ToolBadge tool={badge.tool} size={20} label={badge.label} color={badge.color} />;
        })()}
        <div className="session-meta">
          <div className="session-title-row">
            <div
              className="session-name truncate"
              onDoubleClick={rename}
              title={info.title || t('newSession')}
            >
              {info.title || t('newSession')}
            </div>
            {mobileViewport && info.worktree && (
              <button
                type="button"
                className="wt-head-pill"
                aria-expanded={!!wtMenuAnchor}
                aria-haspopup="dialog"
                title={t('worktreeHeadPillTip', { branch: info.worktree.branch, cwd: info.cwd })}
                onClick={(e) => handleOpenWorktreeMenu(e.currentTarget)}
                onContextMenu={(e) => {
                  e.preventDefault();
                  setWtMenuAnchor(null);
                  const sa = getT('sessionActions');
                  openMenu({ clientX: e.clientX, clientY: e.clientY }, [
                    { label: sa('renameWorktreeBranch'), icon: 'edit', run: () => void renameWorktreeBranch(hostId, info) },
                    {
                      label: sa('copyBranchName'),
                      icon: 'copy',
                      run: () => void writeClipboard(info.worktree!.branch).then(() => toast(sa('branchNameCopied'))),
                    },
                    '-',
                    { label: sa('viewChanges'), icon: 'diff', run: () => showChanges(hostId, sessionId) },
                    { label: t('wtPopoverManageSpace'), icon: 'git-worktree', run: () => openWorktreeSpaceModal(hostId) },
                  ]);
                }}
              >
                <Icon name="git-branch" size={11} />
                <span>{info.worktree.branch}</span>
                <Icon name="down" size={10} />
              </button>
            )}
            {wtMenuAnchor && info.worktree && (
              <WorktreeHeadPopover
                anchor={wtMenuAnchor}
                branch={info.worktree.branch}
                baseBranch={info.worktree.baseBranch}
                temporaryBranch={!!info.worktree.temporaryBranch}
                cwd={info.cwd}
                home={home}
                onRename={() => {
                  setWtMenuAnchor(null);
                  void renameWorktreeBranch(hostId, info);
                }}
                onCopyBranch={() => {
                  setWtMenuAnchor(null);
                  const sa = getT('sessionActions');
                  void writeClipboard(info.worktree!.branch).then(() => toast(sa('branchNameCopied')));
                }}
                onCopyDir={() => {
                  setWtMenuAnchor(null);
                  const sa = getT('sessionActions');
                  void writeClipboard(info.cwd).then(() => toast(sa('pathCopied')));
                }}
                onViewChanges={() => {
                  setWtMenuAnchor(null);
                  showChanges(hostId, sessionId);
                }}
                onManageSpace={() => {
                  setWtMenuAnchor(null);
                  openWorktreeSpaceModal(hostId);
                }}
                onClose={() => setWtMenuAnchor(null)}
              />
            )}
            {!filesOnly && !browserOnly && <span className={`status-chip st-${info.status}`}>{STATUS_LABEL[info.status]}</span>}
          </div>
          {mobileViewport && (
            <div className="muted small truncate">
              {infoToolLabel}
              {canSwitchAuth && (
                <>
                  {' · '}
                  <button
                    type="button"
                    className="link-btn small acc-session-btn"
                    disabled={!connected}
                    title={t('switchAccountTitle')}
                    onClick={(e) => handleOpenAuthMenu({ clientX: e.clientX, clientY: e.clientY })}
                  >
                    {activeAccountLabel}
                  </button>
                </>
              )}
              {info.mode === 'terminal' && info.model ? ` · ${info.model}` : ''}
              {browserMeta ? (
                <>
                  {' · '}
                  <span className={`bs-dot bs-bg-${browserMeta.color || 'blue'}`} aria-hidden="true" />{' '}
                  {browserMeta.profileName}
                  {' · '}
                  {browserMeta.engineLabel}
                </>
              ) : (
                ` · ${cwdShort}`
              )}
              {info.contextPercent != null && ` · ${t('context')} ${Math.round(info.contextPercent)}%`}
            </div>
          )}
        </div>
        <div className="head-toolbar">
          {sideChats.length > 0 && isChatMode && (
            <>
              <button
                ref={sideTriggerRef}
                type="button"
                className={`head-side-btn ${files || sideMenuAnchor ? 'open' : ''}`}
                aria-expanded={!!sideMenuAnchor}
                title={t('sideChatsMenuTip')}
                onClick={(e) => {
                  if (sideMenuAnchor) {
                    setSideMenuAnchor(null);
                    return;
                  }
                  const r = e.currentTarget.getBoundingClientRect();
                  setSideMenuAnchor({ right: r.right, bottom: r.bottom + 4 });
                }}
              >
                {attnSideCount > 0 ? <span className="wp-side-dot attn" /> : liveSideCount > 0 ? <StatusSpinner size={12} /> : <Icon name="sideChat" size={13} />}
                <span>{t('sideChatsCount', { count: sideChats.length })}</span>
                <Icon name="down" size={11} />
              </button>
              {sideMenuAnchor && (
                <SideChatsMenu
                  hostId={hostId}
                  parent={info}
                  sideChats={sideChats}
                  connected={connected}
                  anchor={sideMenuAnchor}
                  triggerEl={sideTriggerRef.current}
                  onClose={() => setSideMenuAnchor(null)}
                  onOpenSideChat={(sc) => openFileInPanel(hostId, sessionId, sideTabPath(sc.id))}
                  onCreateSideChat={(agent) => void startSideChat({ hostId, parent: info, agent }).catch(errorToast)}
                />
              )}
            </>
          )}
          {info.tool !== 'shell' && !filesOnly && !browserOnly && isChatMode && !info.sideChat && info.bot?.role !== 'bot' && (
            <>
              <div className="head-group hide-mobile">
                <button
                  type="button"
                  className="head-ghost-btn"
                  disabled={!connected || startingSide}
                  onClick={async () => {
                    setStartingSide(true);
                    try {
                      await startSideChat({ hostId, parent: info });
                    } catch (e) {
                      errorToast(e);
                    } finally {
                      setStartingSide(false);
                    }
                  }}
                  title={t('newSideChatTip')}
                  aria-label={t('newSideChat')}
                >
                  <Icon name="sideChatPlus" size={14} />
                  <span className="narrow-hide">{t('addSideChat')}</span>
                </button>
              </div>
              <span className="head-sep hide-mobile" aria-hidden="true" />
            </>
          )}
          <div className="head-group head-layout-group">
            {/* On mobile this spot holds "Usage" (desktop Usage lives in GlobalStatusBar), and the bottom terminal panel moves into "More" */}
            {info.tool !== 'shell' && !filesOnly && !browserOnly && (
              <button
                type="button"
                className="head-toggle-btn show-mobile"
                title={t('viewSessionUsageAndAccount')}
                aria-label={t('usage')}
                onClick={() => setUsage(true)}
              >
                <Icon name="chart" size={16} />
              </button>
            )}
            {!filesOnly && !browserOnly && info.tool !== 'shell' && info.bot?.role !== 'bot' && (
              <button
                type="button"
                className={`head-toggle-btn head-diff-btn hide-mobile ${files && changesViewOpen ? 'active' : ''}`}
                aria-pressed={files && changesViewOpen}
                title={getT('sessionActions')('viewChanges')}
                aria-label={getT('sessionActions')('viewChanges')}
                onClick={() => {
                  if (files && changesViewOpen) {
                    toggleFiles();
                  } else {
                    showChanges(
                      hostId,
                      sessionId,
                      activeFileCwd && activeFileCwd !== info.cwd ? activeFileCwd : undefined,
                    );
                  }
                }}
              >
                <Icon name="diff" size={16} />
                {passiveGitChanged != null && passiveGitChanged > 0 && (
                  <span className="head-live-badge head-diff-badge">{passiveGitChanged > 99 ? '99+' : passiveGitChanged}</span>
                )}
              </button>
            )}
            {info.tool !== 'shell' && info.bot?.role !== 'bot' && (
              <button
                type="button"
                className={`head-toggle-btn ${filesOnly || browserOnly ? '' : 'hide-mobile'} ${term ? 'active' : ''}`}
                aria-pressed={term}
                title={term ? t('hideTerminal') : t('openTerminal')}
                aria-label={term ? t('hideTerminal') : t('openTerminal')}
                onClick={toggleTerm}
              >
                <Icon name="panelBottom" size={16} />
              </button>
            )}
            {!filesOnly && !browserOnly && isChatMode && info.bot?.role !== 'bot' && (
              <button
                type="button"
                className={`head-toggle-btn ${notesOpen ? 'active' : ''}`}
                aria-pressed={notesOpen}
                title={getT('notes')('notes')}
                aria-label={getT('notes')('notes')}
                onClick={() => setNotesOpen((v) => !v)}
              >
                <Icon name="note" size={16} />
              </button>
            )}
            {!filesOnly && !browserOnly && info.bot?.role !== 'bot' && (
              <button
                type="button"
                className={`head-toggle-btn ${files && !changesViewOpen ? 'active' : ''}`}
                aria-pressed={files && !changesViewOpen}
                title={t('workspaceFiles')}
                aria-label={t('workspaceFiles')}
                onClick={() => {
                  if (files && changesViewOpen) {
                    setOpenFilesViewSeq((n) => n + 1);
                  } else {
                    if (!files) {
                      const viewKey = filePanelViewKey(key);
                      if (lsGet<string>(viewKey, 'all') === 'changes') lsSet(viewKey, 'all');
                      setOpenFilesViewSeq((n) => n + 1);
                    }
                    toggleFiles();
                  }
                }}
              >
                <Icon name="panelRight" size={16} />
                {attnSideCount > 0 ? (
                  <span className="head-live-badge attn">{attnSideCount}</span>
                ) : (
                  liveSideCount > 0 && <span className="head-live-badge">{liveSideCount}</span>
                )}
              </button>
            )}
            <button
              type="button"
              className="head-toggle-btn"
              title={t('more')}
              aria-label={t('more')}
              onClick={(e) => {
                const r = e.currentTarget.getBoundingClientRect();
                const anchor = { clientX: r.right - 200, clientY: r.bottom + 4 };
                openMenu(
                  anchor,
                  sessionMenu(hostId, info, {
                    inSession: true,
                    onMemory: () => setMemoryOpen(true),
                    onNotes: () => setNotesOpen(true),
                    onNewSideChat: isChatMode && connected && !info.sideChat ? () => void startSideChat({ hostId, parent: info }).catch(errorToast) : undefined,
                    onPromptOutline: isChatMode ? toggleOutlineBtn : undefined,
                    outlineActive,
                    promptCount: prompts.length,
                    term,
                    onToggleTerm: toggleTerm,
                    menuAnchor: anchor,
                  }),
                );
              }}
            >
              <Icon name="more" size={16} />
            </button>
          </div>
        </div>
      </header>
      {info.bot && (
        <SessionBotBar
          hostId={hostId}
          info={info}
          chatReady={connected && data.loaded && !data.syncError && (!isChatMode || data.subscribed)}
        />
      )}

      {browserOnly ? (
        connected || everConnected ? (
          <BrowserSessionView
            key={`${hostId}/${sessionId}`}
            hostId={hostId}
            sessionId={sessionId}
            info={info}
            connected={connected}
          />
        ) : (
          <div className="center-msg">{t('hostNotConnected')}</div>
        )
      ) : filesOnly ? (
        connected || everConnected ? (
          <FilePanel
            key={`${hostId}/${sessionId}/${activeFileCwd}`}
            hostId={hostId}
            cwd={activeFileCwd}
            baseCwd={info.cwd}
            defaultCwd={defaultPanelCwd}
            onSwitchCwd={switchPanelCwd}
            sessionId={sessionId}
            status={info.status}
            fullscreen={false}
            onFullscreen={() => {}}
            onClose={() => {}}
            standalone
          />
        ) : (
          <div className="center-msg">{t('hostNotConnected')}</div>
        )
      ) : info.mode === 'terminal' ? (
        <>
          <TerminalView hostId={hostId} sessionId={sessionId} running={alive} />
          {mobileViewport && (
            <div className="term-status">
              <StatusLine hostId={hostId} info={info} events={data.events} />
              <TermTools />
            </div>
          )}
          {!alive && (
            <div className="term-restart">
              {t('processExited')}
              <button className="btn primary small" onClick={() => act('session.resume', { cols: 120, rows: 32 })}>
                {t('restart')}
              </button>
            </div>
          )}
        </>
      ) : (
        <div className="session-body-split">
          <div className="session-chat-col">
            <div
              className={`chat-stage${chatDrag ? ' drop-active' : ''}`}
              onDragOver={(e) => {
                if (!hasExternalFiles(e.dataTransfer)) return;
                e.preventDefault();
                e.dataTransfer.dropEffect = 'copy';
                if (connected && !chatDrag) setChatDrag(true);
              }}
              onDragLeave={(e) => {
                if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setChatDrag(false);
              }}
              onDrop={(e) => {
                if (!hasExternalFiles(e.dataTransfer)) return;
                e.preventDefault();
                setChatDrag(false);
                void handleChatDrop(e.dataTransfer);
              }}
            >
              {chatDrag && (
                <div className="chat-drop-overlay" aria-hidden="true">
                  <div className="chat-drop-card">
                    <Icon name="panelRight" size={18} />
                    <span>{t('dropToOpenInFilePanel')}</span>
                  </div>
                </div>
              )}
              <PromptStickyBar
                prompts={prompts}
                activeSeq={promptScroll.activeSeq}
                visible={promptScroll.stickyVisible && (info.bot?.role === 'bot' ? prompts.length > 1 : prompts.length > 0)}
                mobile={mobileViewport}
                outlineOpen={outlineActive}
                hasRail={showRail}
                hostId={hostId}
                sessionId={sessionId}
                cwd={info.cwd}
                jumpingSeq={jumpingSeq}
                fullIndexed={data.userMessagesLoaded && !data.userMessagesUnsupported}
                hasMore={data.hasMore}
                loadingIndex={data.userMessagesLoading}
                loadingOlder={data.loadingOlder}
                onJump={jumpToPrompt}
                onStep={stepPrompt}
                onToggleOutline={toggleOutlineBtn}
                onRefill={refillPrompt}
                onLoadOlder={() => loadOlder(hostId, sessionId).catch(errorToast)}
              />
              {showRail && (
                <PromptTickRail
                  prompts={prompts}
                  activeSeq={promptScroll.activeSeq}
                  lit={outlineMode !== 'none'}
                  onHoverEnter={openHoverOutline}
                  onHoverLeave={scheduleHoverClose}
                  onJump={jumpToPrompt}
                />
              )}
              {!mobileViewport && !docked && outlineMode !== 'none' && (
                <div
                  ref={popoverRef}
                  className={`outline-card outline-popover ${showRail ? '' : 'no-rail'}`}
                  onMouseEnter={clearHoverTimer}
                  onMouseLeave={() => {
                    if (outlineMode === 'hover') scheduleHoverClose();
                  }}
                >
                  <PromptOutlinePanel
                    mode="popover"
                    prompts={prompts}
                    activeSeq={promptScroll.activeSeq}
                    jumpingSeq={jumpingSeq}
                    fullIndexed={data.userMessagesLoaded && !data.userMessagesUnsupported}
                    hasMore={data.hasMore}
                    loadingIndex={data.userMessagesLoading}
                    loadingOlder={data.loadingOlder}
                    pinned={outlinePinned}
                    onJump={jumpToPrompt}
                    onStep={stepPrompt}
                    onRefill={refillPrompt}
                    onTogglePin={togglePinOutline}
                    onClose={() => {
                      clearHoverTimer();
                      searchFocused.current = false;
                      setOutlineMode('none');
                    }}
                    onLoadOlder={() => loadOlder(hostId, sessionId).catch(errorToast)}
                    onSearchFocusChange={(focused) => {
                      searchFocused.current = focused;
                      if (focused) clearHoverTimer();
                    }}
                  />
                </div>
              )}
              <ChatView
                events={data.events}
                streamVersion={streamVersion}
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
                onRetrySync={handleRetrySync}
                onLoadOlder={handleLoadOlder}
                focusSeq={seq}
                focusNonce={focusNonce}
                jumpReq={jumpReq}
                onJumpDone={handleJumpDone}
                promptSeqs={promptSeqs}
                onPromptScrollState={handlePromptScrollState}
                pendingOutside
                skippedAsks={skippedAsks}
                onOpenTurnDiff={connected ? handleOpenTurnDiff : undefined}
                onReedit={handleReedit}
              />
            </div>
            <div className="composer-wrap">
              <LimitDock hostId={hostId} info={info} connected={connected} />
              {info.status === 'exited' &&
                !!info.externalId &&
                info.lastSeq === 0 &&
                isAiSession(info) &&
                !agentCaps(info, agents).history.localReadable &&
                data.events.length === 0 && (
                  <div className="session-recover" role="status">
                    <span className="session-recover-text">
                      {t('silentImportedReplayHint', { tool: infoToolLabel })}
                    </span>
                    <button className="btn primary small" disabled={!connected || recovering} onClick={recover}>
                      {recovering && <span className="spinner" />}
                      {recovering ? t('loadingHistory') : t('loadHistory')}
                    </button>
                  </div>
                )}
              {info.status === 'error' && (
                <div className="session-recover" role="status">
                  <span className="session-recover-text">
                    {t('theToolProcessExitedUnexpectedly')}
                  </span>
                  <button className="btn primary small" disabled={!connected || recovering} onClick={recover}>
                    {recovering && <span className="spinner" />}
                    {recovering ? t('resuming') : t('resumeSession')}
                  </button>
                </div>
              )}
              {(pending.length > 0 || openAsk) && (
                <div className="pending-perms">
                  {pending.map((p) => (
                    <PermissionCard key={p.requestId} it={p} onAnswer={answer} compact />
                  ))}
                  {openAsk && (
                    <AsyncAskCard key={openAsk.id} ask={openAsk} tool={info.tool} toolLabel={infoToolLabel} compact onSend={sendText} onSkip={() => skipAsk(openAsk.id)} />
                  )}
                </div>
              )}
              {sessionNoteActivities.length > 0 && (
                <div className="note-activity-bar">
                  {sessionNoteActivities.slice(0, 3).map((act) => {
                    const tn = getT('notes');
                    const isDeleted = act.action === 'deleted';
                    const label = isDeleted
                      ? tn('aiActivityDeleted', { title: act.title || act.path })
                      : tn('aiActivityPending', { title: act.title || act.path });
                    const isNbAct = Boolean(act.path && isNotebookNotePath(act.path));
                    const isHtmlAct = Boolean(act.path && isHtmlNotePath(act.path));
                    return (
                      <div key={act.id} className="note-activity-card">
                        <Icon name={isNbAct ? 'code' : isHtmlAct ? 'globe' : 'note'} size={14} />
                        <span className="note-activity-text truncate">{label}</span>
                        <div className="note-activity-acts">
                          {act.path && !isDeleted && (
                            <>
                              <button
                                type="button"
                                className="btn small"
                                onClick={() => openFileInPanel(hostId, sessionId, noteTabPath(act.vaultId, act.path!))}
                              >
                                <Icon name="panelRight" size={12} />
                                <span>{tn('viewInSplit')}</span>
                              </button>
                              <button
                                type="button"
                                className="btn small"
                                title={tn('openFullNote')}
                                onClick={() => navigate({ kind: 'notes', vaultId: act.vaultId, path: act.path, src: act.src || undefined })}
                              >
                                {tn('openFullNote')}
                              </button>
                            </>
                          )}
                          {isDeleted && act.undoId && (
                            <button
                              type="button"
                              className="btn small"
                              onClick={async () => {
                                try {
                                  await notesCall('notes.undo', { undoId: act.undoId }, act.src);
                                  dismissNoteActivity(act.id);
                                  toast(tn('undone'));
                                } catch (e) {
                                  if (rpcErrorDetail(e)?.key === 'notes.undoNotFound') {
                                    dismissNoteActivity(act.id);
                                  }
                                  errorToast(e);
                                }
                              }}
                            >
                              <Icon name="undo" size={12} />
                              <span>{tn('undo')}</span>
                            </button>
                          )}
                          {act.pendingId && (
                            <>
                              <button
                                type="button"
                                className="btn primary small"
                                onClick={async () => {
                                  try {
                                    await notesCall('notes.resolvePending', { pendingId: act.pendingId, approve: true }, act.src);
                                    toast(tn('saved'));
                                  } catch (e) {
                                    errorToast(e);
                                  }
                                }}
                              >
                                {tn('approve')}
                              </button>
                              <button
                                type="button"
                                className="btn small"
                                onClick={async () => {
                                  try {
                                    await notesCall('notes.resolvePending', { pendingId: act.pendingId, approve: false }, act.src);
                                  } catch (e) {
                                    errorToast(e);
                                  }
                                }}
                              >
                                {tn('reject')}
                              </button>
                            </>
                          )}
                          <button
                            type="button"
                            className="icon-btn"
                            style={{ width: 22, height: 22 }}
                            onClick={() =>
                              act.pendingId
                                ? dismissNoteActivityByPendingId(act.pendingId, act.src)
                                : dismissNoteActivity(act.id)
                            }
                            aria-label={tn('close')}
                          >
                            <Icon name="x" size={12} />
                          </button>
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}
              <Composer
                hostId={hostId}
                info={info}
                connected={connected}
                openDroppedInPanel
                sheets={
                  <>
                    <WorktreeDock hostId={hostId} info={info} connected={connected} />
                    <ScheduleDock hostId={hostId} info={info} connected={connected} />
                    <BgTasks hostId={hostId} info={info} />
                    <PlanDock events={data.events} busy={info.status === 'running' || info.status === 'starting'} alive={connected && alive} />
                  </>
                }
                desktopControls={
                  canUseComputer(hostStatus(hostId).hello, info) || canUseBrowser(hostStatus(hostId).hello, info) ? (
                    <>
                      {canUseComputer(hostStatus(hostId).hello, info) && <ComputerUsePanel hostId={hostId} info={info} connected={connected} revision={desktopRevision} />}
                      {canUseBrowser(hostStatus(hostId).hello, info) && <BrowserUsePanel hostId={hostId} info={info} connected={connected} revision={browserRevision} />}
                    </>
                  ) : undefined
                }
                onPrewarm={prewarm}
                onInterrupt={() => act('session.interrupt')}
                onExport={() => exportSession(hostId, info, 'download')}
                onRename={rename}
              />
              {mobileViewport && <StatusLine hostId={hostId} info={info} events={data.events} reserveSpace />}
            </div>
          </div>
          {docked && (
            <aside className="outline-dock">
              <PromptOutlinePanel
                mode="dock"
                prompts={prompts}
                activeSeq={promptScroll.activeSeq}
                jumpingSeq={jumpingSeq}
                fullIndexed={data.userMessagesLoaded && !data.userMessagesUnsupported}
                hasMore={data.hasMore}
                loadingIndex={data.userMessagesLoading}
                loadingOlder={data.loadingOlder}
                pinned={outlinePinned}
                onJump={jumpToPrompt}
                onStep={stepPrompt}
                onRefill={refillPrompt}
                onTogglePin={togglePinOutline}
                onClose={closeOutline}
                onLoadOlder={() => loadOlder(hostId, sessionId).catch(errorToast)}
              />
            </aside>
          )}
        </div>
      )}
      {term && connected && info.tool !== 'shell' && (
        <TermPanel key={`term-${hostId}-${normDirPath(info.cwd)}`} hostId={hostId} info={info} onClose={toggleTerm} />
      )}
    </div>
      {!filesOnly && !browserOnly && files && full && <div className="panel-scrim hide-mobile" onClick={() => setPanelFull(false)} title={t('exitFullscreen')} />}
      {!filesOnly && !browserOnly && files && !full && fileOpen && <div className="panel-resizer hide-mobile" onPointerDown={dragPanel} title={t('dragToResize')} />}
      {!filesOnly && !browserOnly && filesMounted && (
        <FilePanel
          key={`${hostId}/${sessionId}/${activeFileCwd}`}
          visible={files}
          hostId={hostId}
          cwd={activeFileCwd}
          baseCwd={info.cwd}
          defaultCwd={defaultPanelCwd}
          onSwitchCwd={switchPanelCwd}
          sessionId={sessionId}
          status={info.status}
          fullscreen={full}
          onFullscreen={() => setPanelFull(!full)}
          onClose={toggleFiles}
          onFileOpen={setFileOpen}
          onChangesViewChange={setChangesViewOpen}
          openFilesViewSeq={openFilesViewSeq}
        />
      )}
      {usage && <UsageDialog hostId={hostId} info={info} onClose={() => setUsage(false)} />}
      {!filesOnly && !browserOnly && <MobileSubagentDrawer hostId={hostId} info={info} />}
      {memoryOpen && connected && <SessionMemoryDrawer hostId={hostId} cwd={info.cwd} onClose={() => setMemoryOpen(false)} />}
      {notesOpen && (
        <div className="modal-bg" onClick={() => setNotesOpen(false)}>
          <div className="modal ui-modal notes-session-modal" onClick={(e) => e.stopPropagation()}>
            <div className="ui-modal-hd">
              <h3>{getT('notes')('notes')}</h3>
              <button type="button" className="icon-btn" onClick={() => setNotesOpen(false)} aria-label={getT('notes')('close')}>
                <Icon name="x" size={15} />
              </button>
            </div>
            <div className="ui-modal-body" style={{ padding: 0 }}>
              <SessionNotesTab
                hostId={hostId}
                sessionId={sessionId}
                projectName={shortPath(info.worktree?.repoRoot ?? info.cwd, home).split(/[\\/]/).filter(Boolean).pop()}
              />
            </div>
          </div>
        </div>
      )}
      {isChatMode && mobileViewport && (
        <PromptOutlineSheet
          open={outlineMode !== 'none'}
          prompts={prompts}
          activeSeq={promptScroll.activeSeq}
          jumpingSeq={jumpingSeq}
          fullIndexed={data.userMessagesLoaded && !data.userMessagesUnsupported}
          hasMore={data.hasMore}
          loadingIndex={data.userMessagesLoading}
          loadingOlder={data.loadingOlder}
          pinned={false}
          onJump={jumpToPrompt}
          onStep={stepPrompt}
          onRefill={refillPrompt}
          onClose={() => setOutlineMode('none')}
          onLoadOlder={() => loadOlder(hostId, sessionId).catch(errorToast)}
        />
      )}
    </div>
  );
}

function WorktreeHeadPopover({
  anchor,
  branch,
  baseBranch,
  temporaryBranch,
  cwd,
  home,
  onRename,
  onCopyBranch,
  onCopyDir,
  onViewChanges,
  onManageSpace,
  onClose,
}: {
  anchor: HTMLElement;
  branch: string;
  baseBranch?: string | null;
  temporaryBranch: boolean;
  cwd: string;
  home?: string;
  onRename: () => void;
  onCopyBranch: () => void;
  onCopyDir: () => void;
  onViewChanges: () => void;
  onManageSpace: () => void;
  onClose: () => void;
}) {
  useLang();
  const popRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<CSSProperties | null>(null);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || e.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      onClose();
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, [onClose]);

  useLayoutEffect(() => {
    const place = () => {
      const ar = anchor.getBoundingClientRect();
      const width = Math.min(316, window.innerWidth - 16);
      const left = Math.max(8, Math.min(ar.left, window.innerWidth - width - 8));
      const popH = popRef.current?.offsetHeight || 210;
      const top =
        ar.bottom + popH + 10 > window.innerHeight
          ? Math.max(8, ar.top - popH - 6)
          : Math.min(ar.bottom + 6, Math.max(8, window.innerHeight - popH - 8));
      setPos({ left, top, width });
    };
    place();
    window.addEventListener('resize', place);
    return () => window.removeEventListener('resize', place);
  }, [anchor, baseBranch, temporaryBranch]);

  const initialHiddenStyle: CSSProperties = {
    visibility: 'hidden',
    width: typeof window !== 'undefined' ? Math.min(316, window.innerWidth - 16) : 316,
  };

  return createPortal(
    <div className="wp-bw-scrim" onMouseDown={onClose}>
      <div
        ref={popRef}
        className="wt-head-pop"
        role="dialog"
        aria-label={t('wtPopoverAria')}
        style={pos ?? initialHiddenStyle}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="wt-head-pop-head">
          <span className="wt-head-pop-k">{t('wtPopoverCurrentBranch')}</span>
          <span className="wt-head-pop-branch mono truncate" title={branch}>
            {branch}
          </span>
          {temporaryBranch && <span className="wt-head-pop-temp">{t('wtPopoverPendingTag')}</span>}
        </div>
        <div className="wt-head-pop-actions">
          <button type="button" className="btn small" onClick={onRename}>
            <Icon name="edit" size={12} />
            <span>{t('wtPopoverRename')}</span>
          </button>
          <button type="button" className="btn small" onClick={onCopyBranch}>
            <Icon name="copy" size={12} />
            <span>{t('wtPopoverCopy')}</span>
          </button>
          <button type="button" className="btn small" onClick={onViewChanges}>
            <Icon name="diff" size={12} />
            <span>{t('wtPopoverViewChanges')}</span>
          </button>
          <button type="button" className="btn small" onClick={onManageSpace}>
            <Icon name="git-worktree" size={12} />
            <span>{t('wtPopoverManageSpace')}</span>
          </button>
        </div>
        <div className="wt-head-pop-meta">
          <button
            type="button"
            className="wt-head-pop-row"
            onClick={onCopyDir}
            title={t('wtPopoverCopyDirTip', { cwd })}
          >
            <span className="wt-head-pop-k">{t('wtPopoverDir')}</span>
            <span className="wt-head-pop-v mono truncate">{shortPath(cwd, home)}</span>
          </button>
          {baseBranch && (
            <div className="wt-head-pop-row static">
              <span className="wt-head-pop-k">{t('wtPopoverBase')}</span>
              <span className="wt-head-pop-v mono truncate">{baseBranch}</span>
            </div>
          )}
        </div>
      </div>
    </div>,
    document.body,
  );
}
