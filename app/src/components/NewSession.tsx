import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../back';
import { canUseNativeBrowser, isLocalBrowserHost } from '../browserEngine';
import { getT, trErr, useLang } from '../i18n';
import { isImeComposing } from '../keyboard';
import { permLabel, permModes } from '../perm';
import { isUnknownMethod } from '../rpcError';
import { errorToast, getState, hostSnippets, hostStatus, navigate, onAccountsUpdated, onModelsUpdated, redetectTools, replaceView, toast, useStore, type NewSessionParams } from '../store';
import { setComposerText } from '../composerState';
import { isTauri, rpc } from '../transport';
import { nextContextRefId, serializeContextMessage, type ContextRef } from '../contextRefs';
import { getNotesClientMcpSpec, notesCall, unmapHost } from '../notes';
import { recordAgentUse, resolveHostAgentCatalog } from '../agentCatalog';
import { hasAgentAuth, resolveAgentActiveAuthLabel } from '../agentAuthMenu';
import { cancelAgentAuthMenu, openAgentAuthMenu } from './AgentAuthMenu';
import { AgentPicker } from './AgentPicker';
import { agentCaps, isHostSession, resolveAgentDisplay, sessionAgentId, sessionProjectDir, TOOL_LABEL, type AcpAgentInfo, type BrowserProfileView, type DirEntry, type ModelConfigOption, type ModelOption, type SessionInfo, type SessionMode, type SlashCommand, type Snippet, type ToolAccountsSummary, type ToolKind } from '../types';
import {
  applySlashReplacement,
  buildSlashMenuItems,
  computeSlashButtonText,
  consoleSlashDesc,
  matchSlashTrigger,
  MAX_SLASH_POPUP_ITEMS,
  PRE_SESSION_EXCLUDED_TOOL_COMMANDS,
  resolveEffectiveNewSessionCwd,
  type SlashPopItem,
} from '../slashMenu';
import { isAiTool, reconcileSelectedTool, resolveInitialTool, selectableTools, type NewSessionToolContext } from '../newSessionTools';
import { pickDefaultHostId } from '../sessionNav';
import { isMobile, lsGet, lsSet, shortPath } from '../util';
import {
  extractDroppedEntries,
  hasExternalFiles,
  imageMimeForPath,
  isMacPlatform,
  isMobilePlatform,
  looksLikeFinderFilenamePaste,
  matchClipboardEntriesToPlainNames,
  pickNativeLocalFiles,
  planComposerDrop,
  readClipboardEntries,
  resolveDroppedLocalPaths,
  shouldUseNativeFilePicker,
} from '../dropFiles';
import { computeCaretInsertion, type FocusIntent } from '../composerFocus';
import { useComposerFocusGuard, useImeInsertQueue } from './useComposerFocusGuard';
import { normalizeUrl } from './Browser';
import { BROWSER_COLORS, BROWSER_PROFILES_UPDATED, openBrowserProfileModal, type BrowserColor } from './BrowserProfileModal';
import { type Attached, FILE_MAX, IMAGE_TYPES, localPaths, readImage, readLocalImagePath, refOf, uploadChunked } from './Composer';
import { useDrives } from './FilesView';
import { Icon, ToolBadge } from './Icon';
import { openImage } from './Lightbox';
import { ModelMenu, OPEN_MODEL } from './ModelPicker';
import { NATIVE_WEB, nativeProfileClone, nativeProfileStorageId } from './NativeWeb';
import { NewSessionStats } from './NewSessionStats';
import { askText, openMenu, type MenuItem } from './Overlay';
import { nextPerm, PermPicker } from './PermPicker';
import { SlashCommandPopup } from './SlashCommandPopup';
import { useWorktreeChoice } from './WorktreePicker';
import { WorktreePopover } from './WorktreePopover';

const tx = getT('newSession');
const tc = getT('composer');
const tUtil = getT('util');
const NEW_SESSION_MODEL_TARGET = '__new-session__';
const EMPTY_SESSIONS: SessionInfo[] = [];
const EMPTY_COMMANDS: SlashCommand[] = [];
const EMPTY_SNIPPETS: Snippet[] = [];

type AccountLoadState = {
  scopeKey: string;
  status: 'idle' | 'loading' | 'ready' | 'failed';
  summary: ToolAccountsSummary | null;
  accountId: string;
};

type ScopedCommandsState = {
  scopeKey: string;
  commands: SlashCommand[];
  loading: boolean;
  error: 'unsupported' | 'failed' | null;
  errorMsg?: string;
};

export function DirPicker({
  hostId,
  start,
  onPick,
  onClose,
}: {
  hostId: string;
  start: string;
  onPick: (p: string) => void;
  onClose: () => void;
}) {
  const [path, setPath] = useState(start || '~');
  const [list, setList] = useState<{ path: string; parent: string | null; entries: DirEntry[] } | null>(null);
  const [loading, setLoading] = useState(true);
  const [err, setErr] = useState('');
  const drives = useDrives(hostId);
  const reqRef = useRef(0);
  const listRef = useRef<HTMLDivElement>(null);
  const [rowH, setRowH] = useState(30);
  const rowHRef = useRef(rowH);
  rowHRef.current = rowH;
  const [win, setWin] = useState<[number, number]>([0, 40]);

  useEffect(() => {
    setPath(start || '~');
  }, [hostId, start]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (isImeComposing(e)) return;
      if (e.key === 'Escape' && !e.defaultPrevented) {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);
  useEffect(() => {
    const req = ++reqRef.current;
    setLoading(true);
    rpc<{ path: string; parent: string | null; entries: DirEntry[] }>(hostId, 'fs.list', { path })
      .then((r) => {
        if (reqRef.current !== req) return;
        setList(r);
        setErr('');
        setLoading(false);
      })
      .catch((e) => {
        if (reqRef.current !== req) return;
        // If the start directory doesn't exist on this host, fall back to the home directory so there's still something to pick
        if (path !== '~' && !list) setPath('~');
        else {
          setErr(String(e.message ?? e));
          setLoading(false);
        }
      });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, path]);

  const dirs = useMemo(() => (list?.entries ?? []).filter((e) => e.isDir), [list]);
  const virtual = dirs.length > 120;

  useLayoutEffect(() => {
    const el = listRef.current;
    if (!el) return;
    el.scrollTop = 0;
    setWin([0, 40]);
  }, [list?.path]);

  useLayoutEffect(() => {
    const el = listRef.current;
    if (!virtual || !el) return;
    let raf = 0;
    const calc = () => {
      const sample = el.querySelector<HTMLElement>('.dirpicker-row');
      const h = sample?.offsetHeight || rowHRef.current;
      if (h !== rowHRef.current) setRowH(h);
      const from = Math.max(0, Math.floor(el.scrollTop / h) - 12);
      const to = Math.min(dirs.length, Math.ceil((el.scrollTop + (el.clientHeight || 320)) / h) + 12);
      setWin((p) => (p[0] === from && p[1] === to ? p : [from, to]));
    };
    const onScroll = () => {
      if (raf) return;
      raf = requestAnimationFrame(() => {
        raf = 0;
        calc();
      });
    };
    calc();
    el.addEventListener('scroll', onScroll, { passive: true });
    const ro = new ResizeObserver(onScroll);
    ro.observe(el);
    return () => {
      el.removeEventListener('scroll', onScroll);
      ro.disconnect();
      if (raf) cancelAnimationFrame(raf);
    };
  }, [virtual, dirs.length]);

  // New folder in the current directory, then go into it so "Select this directory" picks it (like the native
  // folder dialogs; a nested name such as a/b creates both levels, as in VS Code)
  const newFolder = async () => {
    if (!list) return;
    const name = (await askText({ title: tx('newFolder'), label: list.path, placeholder: tx('folderName') }))?.trim();
    if (!name) return;
    const sep = list.path.includes('\\') && !list.path.includes('/') ? '\\' : '/';
    try {
      const r = await rpc<{ path: string }>(hostId, 'fs.mkdir', { path: list.path.endsWith(sep) ? list.path + name : list.path + sep + name });
      setPath(r.path);
    } catch (e) {
      setErr(String((e as Error).message ?? e));
    }
  };
  const from = virtual ? Math.min(win[0], dirs.length) : 0;
  const to = virtual ? Math.min(Math.max(win[1], from), dirs.length) : dirs.length;
  return (
    <div className="dirpicker">
      <div className="dirpicker-head">
        <button className="icon-btn" disabled={!list?.parent || loading} onClick={() => list?.parent && setPath(list.parent)} title={tx('up')}>
          <Icon name="up" size={16} />
        </button>
        <span className="mono truncate grow">{list?.path ?? path}</span>
        {loading && <span className="spinner mini" aria-label={tx('loadingDirectory')} />}
        {drives.length > 1 && (
          <select value="" onChange={(e) => e.target.value && setPath(e.target.value)} title={tx('switchDrive')}>
            <option value="">{tx('drive')}</option>
            {drives.map((d) => (
              <option key={d} value={d}>
                {d}
              </option>
            ))}
          </select>
        )}
        <button className="icon-btn" disabled={!list} onClick={newFolder} title={tx('newFolder')}>
          <Icon name="new-folder" size={16} />
        </button>
      </div>
      {err && <div className="error-text">{err}</div>}
      <div className="dirpicker-list" ref={listRef}>
        {loading && !list ? (
          <div className="dirpicker-loading" role="status">
            <span className="spinner mini" />
            <span>{tx('loadingDirectory')}</span>
          </div>
        ) : (
          <div
            className="dirpicker-inner"
            style={virtual ? { paddingTop: from * rowH, paddingBottom: (dirs.length - to) * rowH } : undefined}
          >
            {dirs.slice(from, to).map((e) => (
              <button key={e.path} className="dirpicker-row" onClick={() => setPath(e.path)}>
                <Icon name="folder" size={14} /> <span className="truncate">{e.name}</span>
              </button>
            ))}
          </div>
        )}
      </div>
      <div className="row end">
        <button className="btn" onClick={onClose}>
          {tx('cancel')}
        </button>
        <button className="btn primary" disabled={!list} onClick={() => list && onPick(list.path)}>
          {tx('selectDirectory')}
        </button>
      </div>
    </div>
  );
}

/** Last choices per tool when creating a session: UI, permission mode, model, thinking level (stored in localStorage `new-session-prefs`) */
/** `config`: Cursor model parameters chosen here {id: value} */
export type ToolPrefs = { mode?: 'structured' | 'terminal'; perm?: string; model?: string; effort?: string; config?: Record<string, string> };

/**
 * The remembered model for a tool. Old Cursor versions put the parameters in the model name
 * (`grok-4.7[context=256k,fast=true]`); those values are dropped, the parameters are chosen in the menu now
 */
export const prefModel = (p: ToolPrefs) => (p.model ?? '').split('[')[0];

/** The chosen parameters the model offers, for `session.create` */
export function pickConfig(options: ModelConfigOption[] | null | undefined, config: Record<string, string> | undefined) {
  const out: Record<string, string> = {};
  for (const o of options ?? []) {
    const v = config?.[o.id];
    if (v && o.options.some((c) => c.value === v)) out[o.id] = v;
  }
  return out;
}
export const PREFS_KEY = 'new-session-prefs';
const LAST_HOST_KEY = 'last-host';
const RECENT_KEY = 'recent-dirs';
const RECENT_MAX = 8;
/** At most this many directories in the directory menu (recent ones first, then those of existing sessions) */
const DIR_MENU_MAX = 10;

/** Directories used recently on a host, newest first (localStorage `recent-dirs`; falls back to the single `recent-cwd` older versions kept) */
export function recentDirs(hostId: string): string[] {
  const all = lsGet<Record<string, string[]>>(RECENT_KEY, {});
  if (all[hostId]) return all[hostId];
  const old = lsGet<Record<string, string>>('recent-cwd', {})[hostId];
  return old ? [old] : [];
}

export function rememberDir(hostId: string, dir: string) {
  const all = lsGet<Record<string, string[]>>(RECENT_KEY, {});
  all[hostId] = [dir, ...recentDirs(hostId).filter((d) => d !== dir)].slice(0, RECENT_MAX);
  lsSet(RECENT_KEY, all);
}

function toolContext(ns: NewSessionParams, hasOtherAcpAgent = false): NewSessionToolContext {
  return {
    resumeId: ns.resumeId,
    resumeTool: ns.tool as ToolKind | undefined,
    handoffFrom: ns.handoff?.from,
    handoffAvoid: ns.handoff?.avoid,
    hasOtherAcpAgent,
  };
}

function resolveInitialHost(ns: NewSessionParams): string {
  if (ns.hostId) return ns.hostId;
  const hosts = getState().hosts.filter((h) => h.status.status === 'connected');
  return pickDefaultHostId(
    hosts.map((h) => ({ id: h.config.id, connected: true })),
    lsGet<string>(LAST_HOST_KEY, ''),
  );
}

const LAST_ACP_AGENT_KEY = 'last-acp-agent-id';

function usableAcpAgents(list: readonly AcpAgentInfo[] | undefined, ns: NewSessionParams): AcpAgentInfo[] {
  return (list ?? []).filter(
    (a) => a.enabled && a.available && !(ns.handoff?.from === 'acp' && ns.handoff.fromAcpAgentId === a.id),
  );
}

/** The tool selected when the page opens */
function initialTool(ns: NewSessionParams): ToolKind {
  const hostId = resolveInitialHost(ns);
  const hello = hostId ? hostStatus(hostId).hello : undefined;
  const acpList = usableAcpAgents(hello?.acpAgents, ns);
  return resolveInitialTool({
    explicitTool: ns.tool as ToolKind | undefined,
    lastTool: lsGet<ToolKind>('last-tool', 'claude'),
    tools: hello?.tools,
    ctx: toolContext(ns, acpList.length > 0),
  });
}

function initialAcpAgentId(ns: NewSessionParams): string {
  const hostId = resolveInitialHost(ns);
  const acpList = usableAcpAgents(hostId ? hostStatus(hostId).hello?.acpAgents : undefined, ns);
  const explicit = ns.acpAgentId?.trim();
  if (explicit) return explicit;
  const saved = lsGet<string>(LAST_ACP_AGENT_KEY, '');
  if (saved && acpList.some((a) => a.id === saved)) return saved;
  return acpList[0]?.id ?? saved;
}

/** A file added to the first message: images are sent with it in chat mode, everything else is uploaded after the session exists */
interface Pending {
  id: number;
  file: File;
  img?: Attached;
}
let pendingSeq = 0;

const baseName = (p: string) => p.split(/[\\/]/).filter(Boolean).pop() || p;

/** Open a menu under the button that was clicked */
const menuUnder = (e: React.MouseEvent<HTMLElement>, items: (MenuItem | '-')[]) => {
  const r = e.currentTarget.getBoundingClientRect();
  openMenu({ clientX: r.left, clientY: r.bottom + 4 }, items);
};

/**
 * The new session page: the input box for the first message is the main thing; where to run (host, directory) and
 * what to run (tool, UI) are chips above it, permission mode and model sit in its bottom bar as in a session
 */
export function NewSessionPage({ params }: { params: NewSessionParams }) {
  // The page is keyed by its parameters (App.tsx), so they never change while it's mounted; keep one object for effect deps
  const [ns] = useState(params);
  const [, lang] = useLang();
  const hosts = useStore((s) => s.hosts);
  const hostsLoaded = useStore((s) => s.hostsLoaded);
  const transport = useStore((s) => s.transport);
  const hostSessions = useStore((s) => s.sessions);
  const [hostId, setHostId] = useState(() => resolveInitialHost(ns));
  const [cwd, setCwd] = useState(() => ns.cwd ?? (hostId ? recentDirs(hostId)[0] : undefined) ?? '~');
  const userPickedCwdRef = useRef(!!ns.cwd);
  const pickCwd = (next: string) => {
    userPickedCwdRef.current = true;
    setCwd(next);
  };
  const [tool, setTool] = useState<ToolKind>(() => initialTool(ns));
  const [acpAgentId, setAcpAgentId] = useState<string>(() => initialAcpAgentId(ns));
  const [accountState, setAccountState] = useState<AccountLoadState>({
    scopeKey: '',
    status: 'idle',
    summary: null,
    accountId: '',
  });
  const accountReqSeqRef = useRef(0);
  const latestAccountScopeRef = useRef('');
  const [modelsReloadTick, setModelsReloadTick] = useState(0);
  const [mode, setMode] = useState<'structured' | 'terminal'>('structured');
  const [perm, setPerm] = useState('default');
  const [model, setModel] = useState('');
  const [effort, setEffort] = useState('');
  // Cursor: the model's parameters (null while loading) and the values chosen for them
  const [cfgOptions, setCfgOptions] = useState<ModelConfigOption[] | null>(null);
  const [config, setConfig] = useState<Record<string, string>>({});
  const [text, setText] = useState(ns.handoff?.prompt ?? '');
  const [caret, setCaret] = useState(() => (ns.handoff?.prompt ?? '').length);
  const [sel, setSel] = useState(0);
  const [dismissedSlash, setDismissedSlash] = useState('');
  const [cmdState, setCmdState] = useState<ScopedCommandsState>({
    scopeKey: '',
    commands: EMPTY_COMMANDS,
    loading: false,
    error: null,
  });
  const [snippetsState, setSnippetsState] = useState<{ hostId: string; connGen: number; list: Snippet[] }>({
    hostId: '',
    connGen: 0,
    list: EMPTY_SNIPPETS,
  });
  const [attachedNote, setAttachedNote] = useState(() => ns.noteRef ?? null);
  const [items, setItems] = useState<Pending[]>([]);
  const [picking, setPicking] = useState(false);
  const [busy, setBusy] = useState(false);
  const [resolvingFiles, setResolvingFiles] = useState(0);
  const [progress, setProgress] = useState<{ name: string; sent: number; total: number } | null>(null);
  const [detecting, setDetecting] = useState(false);
  const [models, setModels] = useState<ModelOption[] | null>(null);
  const [permOpen, setPermOpen] = useState(false);
  const [wtOpen, setWtOpen] = useState(false);
  const [drag, setDrag] = useState(false);
  const [statsOpen, setStatsOpen] = useState(() =>
    isMobile() ? lsGet<boolean>('ns-stats-open-mobile', false) : lsGet<boolean>('ns-stats-open', true),
  );
  // Web Browser session fields (no engine picker here: always defaults to Native WebView on creation)
  const [browserProfiles, setBrowserProfiles] = useState<BrowserProfileView[]>([]);
  const [browserChoice, setBrowserChoice] = useState<
    { kind: 'new' } | { kind: 'share'; profileId: string } | { kind: 'clone'; profileId: string }
  >({ kind: 'new' });
  const [browserUrl, setBrowserUrl] = useState('');
  const [browserName, setBrowserName] = useState('');
  const [browserColor, setBrowserColor] = useState<BrowserColor>('blue');
  const [browserPersist, setBrowserPersist] = useState(true);
  const ta = useRef<HTMLTextAreaElement>(null);
  const composerRef = useRef<HTMLDivElement>(null);
  const slashBtnRef = useRef<HTMLButtonElement>(null);
  const textRef = useRef(text);
  textRef.current = text;
  const caretRef = useRef(caret);
  caretRef.current = caret;
  const popNavMode = useRef<'key' | 'mouse'>('key');
  const selKeyRef = useRef<string | null>(null);
  const blurTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const popupInteractingRef = useRef(false);
  const cmdReqSeqRef = useRef(0);
  const latestCmdScopeRef = useRef('');
  const unsupportedCmdConnRef = useRef<Map<string, number>>(new Map());
  const connMetaRef = useRef<{ hostId: string; connected: boolean; ver: string; gen: number }>({
    hostId: '',
    connected: false,
    ver: '',
    gen: 0,
  });
  const focusGuard = useComposerFocusGuard(ta, `${hostId}/${tool}`);
  const imeQueue = useImeInsertQueue(undefined, `${hostId}/${tool}`);
  const cmdInput = useRef<HTMLInputElement>(null);
  const browserUrlInput = useRef<HTMLInputElement>(null);
  const fileInput = useRef<HTMLInputElement>(null);
  const imageInput = useRef<HTMLInputElement>(null);
  const wtChipRef = useRef<HTMLButtonElement>(null);

  const host = hosts.find((h) => h.config.id === hostId);
  const resolvingFilesRef = useRef(0);
  const mountedRef = useRef(true);
  useEffect(() => {
    return () => {
      mountedRef.current = false;
      if (blurTimerRef.current) {
        clearTimeout(blurTimerRef.current);
        blurTimerRef.current = null;
      }
      cancelAgentAuthMenu();
    };
  }, []);
  const hostKindRef = useRef(host?.config.kind);
  hostKindRef.current = host?.config.kind;
  const busyRef = useRef(busy);
  busyRef.current = busy;
  const st = host?.status ?? {};
  const connected = st.status === 'connected';
  const daemonVersion = st.hello?.daemonVersion ?? '';
  const prevConn = connMetaRef.current;
  if (prevConn.hostId !== hostId) {
    connMetaRef.current = { hostId, connected, ver: daemonVersion, gen: prevConn.gen + 1 };
  } else if (connected && (!prevConn.connected || prevConn.ver !== daemonVersion)) {
    unsupportedCmdConnRef.current.delete(hostId);
    connMetaRef.current = { hostId, connected: true, ver: daemonVersion, gen: prevConn.gen + 1 };
  } else if (!connected && prevConn.connected) {
    unsupportedCmdConnRef.current.delete(hostId);
    connMetaRef.current = { hostId, connected: false, ver: '', gen: prevConn.gen + 1 };
  }
  const connGen = connMetaRef.current.gen;
  const tools = st.hello?.tools ?? [];
  const acpAgents = st.hello?.acpAgents ?? [];
  const home = st.hello?.home;
  const connectedHosts = useMemo(
    () => hosts.filter((h) => h.status.status === 'connected'),
    [hosts],
  );
  const enabledAcpAgents = useMemo(() => usableAcpAgents(acpAgents, ns), [acpAgents, ns]);
  const ctx = useMemo(() => toolContext(ns, enabledAcpAgents.length > 0), [ns, enabledAcpAgents.length]);
  const visibleTools = useMemo(() => selectableTools(tools, ctx), [tools, ctx]);
  const visibleBuiltinTools = useMemo(() => visibleTools.filter((t) => t.kind !== 'acp'), [visibleTools]);
  const curAcp = useMemo(
    () => (tool === 'acp' ? enabledAcpAgents.find((a) => a.id === acpAgentId) ?? acpAgents.find((a) => a.id === acpAgentId) : undefined),
    [tool, enabledAcpAgents, acpAgents, acpAgentId],
  );
  const hostAgentsList = host?.status.hello?.agents;
  const pickerItems = useMemo(() => {
    const raw = resolveHostAgentCatalog(st.hello, {
      includeWorkspace: !ns.handoff && !ns.resumeId,
    });
    return raw.filter((item) => {
      if (!item.available) return false;
      if (item.custom && !item.enabled) return false;
      if (ns.handoff) {
        if (item.category !== 'ai') return false;
        if (ns.handoff.from === 'acp') {
          if (ns.handoff.fromAcpAgentId && item.id === `acp:${ns.handoff.fromAcpAgentId}`) return false;
        } else if (item.id === ns.handoff.from) {
          return false;
        }
      }
      return true;
    });
  }, [st.hello, ns.handoff, ns.resumeId]);
  const hasAnyUsable = pickerItems.length > 0 || visibleBuiltinTools.length > 0 || enabledAcpAgents.length > 0;
  const noUsableTool = !ns.resumeId && (tools.length > 0 || (hostAgentsList?.length ?? 0) > 0) && !hasAnyUsable;
  const selectedAgentId = tool === 'acp' && acpAgentId ? `acp:${acpAgentId}` : tool;
  const toolReady =
    !!ns.resumeId ||
    pickerItems.some((item) => item.id === selectedAgentId) ||
    (tool === 'acp'
      ? enabledAcpAgents.some((a) => a.id === acpAgentId)
      : tools.length > 0 && visibleBuiltinTools.some((t) => t.kind === tool));
  // Terminal, Files, and Web Browser sessions don't talk to an AI coding tool directly here
  const aiTool = !noUsableTool && isAiTool(tool);
  const isAcpTool = tool === 'acp';
  const isFilesMode = !noUsableTool && !ns.handoff && tool === 'files';
  const isShellMode = !noUsableTool && !ns.handoff && tool === 'shell';
  const isBrowserMode = !noUsableTool && !ns.handoff && tool === 'browser';
  const authCtxRef = useRef({ hostId, agentId: selectedAgentId });
  authCtxRef.current = { hostId, agentId: selectedAgentId };
  useEffect(() => {
    cancelAgentAuthMenu();
  }, [hostId, selectedAgentId]);
  const selectedCaps = useMemo(() => agentCaps(selectedAgentId, hostAgentsList), [selectedAgentId, hostAgentsList]);
  const effectiveMode: SessionMode = isShellMode ? 'terminal' : isFilesMode || isBrowserMode || !selectedCaps.terminal ? 'structured' : mode;
  const prefKey = isAcpTool && acpAgentId ? `acp:${acpAgentId}` : tool;
  // Continue with another tool: require a selectable installed AI tool
  const handoffBlocked = !!ns.handoff && !toolReady;
  // Continuing a history session keeps it as it was: no first message
  const hasInput = !isFilesMode && !isBrowserMode && !ns.resumeId;
  const canAttach = hasInput && aiTool;

  // Fit the textarea to its wrapped content (up to 320 px for hand-off, 240 px otherwise)
  useLayoutEffect(() => {
    const el = ta.current;
    if (!el || !hasInput) return;
    const maxH = ns.handoff ? 320 : 240;
    const fit = () => {
      el.style.height = '0px';
      const border = el.offsetHeight - el.clientHeight;
      el.style.height = `${Math.min(maxH, el.scrollHeight + border)}px`;
    };
    fit();
    let lastW = el.clientWidth;
    const ro = new ResizeObserver(() => {
      if (el.clientWidth === lastW) return;
      lastW = el.clientWidth;
      fit();
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [text, hasInput, ns.handoff]);

  const accountScopeKey = useMemo(
    () => JSON.stringify([hostId, connGen, selectedAgentId]),
    [hostId, connGen, selectedAgentId],
  );
  latestAccountScopeRef.current = accountScopeKey;
  const accountSummary = accountState.scopeKey === accountScopeKey ? accountState.summary : null;
  const accountId = accountState.scopeKey === accountScopeKey ? accountState.accountId : '';
  const accountReady =
    selectedCaps.authMode !== 'accounts' ||
    (accountState.scopeKey === accountScopeKey &&
      (accountState.status === 'ready' || accountState.status === 'failed'));
  const pickAccountId = useCallback(
    (nextId: string) => {
      setAccountState((prev) => ({
        scopeKey: accountScopeKey,
        status: prev.scopeKey === accountScopeKey && prev.status === 'failed' ? 'failed' : 'ready',
        summary: prev.scopeKey === accountScopeKey ? prev.summary : null,
        accountId: nextId,
      }));
    },
    [accountScopeKey],
  );

  useEffect(() => {
    const reqScope = accountScopeKey;
    if (!hostId || !connected || !toolReady || selectedCaps.authMode !== 'accounts') {
      accountReqSeqRef.current += 1;
      setAccountState({ scopeKey: reqScope, status: 'idle', summary: null, accountId: '' });
      return;
    }
    let alive = true;
    const loadAccs = (isInitial: boolean) => {
      const reqId = ++accountReqSeqRef.current;
      if (isInitial) {
        setAccountState((prev) =>
          prev.scopeKey === reqScope
            ? { ...prev, status: 'loading' }
            : { scopeKey: reqScope, status: 'loading', summary: null, accountId: '' },
        );
      }
      rpc<{ agents?: ToolAccountsSummary[]; tools: ToolAccountsSummary[] }>(hostId, 'agents.accounts.list', {
        agent: selectedAgentId,
        tool,
        checkNative: false,
      })
        .then((r) => {
          if (!alive || accountReqSeqRef.current !== reqId || latestAccountScopeRef.current !== reqScope) return;
          const sum = (r.agents ?? r.tools)?.[0] ?? null;
          setAccountState((prev) => {
            const cur = prev.scopeKey === reqScope ? prev.accountId : '';
            const nextId = cur && sum?.accounts.some((a) => a.id === cur) ? cur : (sum?.activeAccountId ?? '');
            return { scopeKey: reqScope, status: 'ready', summary: sum, accountId: nextId };
          });
        })
        .catch(() => {
          if (!alive || accountReqSeqRef.current !== reqId || latestAccountScopeRef.current !== reqScope) return;
          // Preserve an already-chosen explicit account on refresh failure instead of silently resetting to default.
          setAccountState((prev) =>
            prev.scopeKey === reqScope
              ? { ...prev, status: 'failed' }
              : { scopeKey: reqScope, status: 'failed', summary: null, accountId: '' },
          );
        });
    };
    loadAccs(true);
    const off = onAccountsUpdated((h, updatedTool) => {
      if (h === hostId && (!updatedTool || updatedTool === tool || updatedTool === selectedAgentId)) {
        loadAccs(false);
      }
    });
    return () => {
      alive = false;
      off();
    };
  }, [accountScopeKey, hostId, tool, selectedAgentId, selectedCaps.authMode, connected, toolReady]);

  // Refresh available models after background model refreshes complete (provider auth changes)
  // or when single-account profiles update.
  useEffect(() => {
    if (!hostId || !connected || !toolReady || !hasAgentAuth(selectedCaps)) return;
    const matches = (h: string, updated?: string) =>
      h === hostId && (!updated || updated === tool || updated === selectedAgentId);
    const offModels = onModelsUpdated((h, updatedAgent) => {
      if (matches(h, updatedAgent)) setModelsReloadTick((n) => n + 1);
    });
    const offAcc =
      selectedCaps.authMode === 'accounts'
        ? onAccountsUpdated((h, updatedTool) => {
            if (matches(h, updatedTool)) setModelsReloadTick((n) => n + 1);
          })
        : () => {};
    return () => {
      offModels();
      offAcc();
    };
  }, [hostId, tool, selectedAgentId, selectedCaps.authMode, connected, toolReady]);

  // The agent's available models on the chosen account: returned directly if yi-agentd has them saved, otherwise it
  // starts the agent once to ask (a few seconds)
  const modelAccount = accountId || undefined;
  const modelAcpAgent = isAcpTool ? acpAgentId || undefined : undefined;
  const modelsKeyRef = useRef('');
  useEffect(() => {
    const scopeKey = `${hostId}|${selectedAgentId}|${modelAccount ?? ''}|${modelAcpAgent ?? ''}`;
    if (modelsKeyRef.current !== scopeKey) {
      modelsKeyRef.current = scopeKey;
      setModels(null);
    }
    if (!hostId || !aiTool || !connected || !toolReady) return;
    if (isAcpTool && !modelAcpAgent) return;
    let alive = true;
    rpc<ModelOption[]>(hostId, 'agents.models', {
      agent: selectedAgentId,
      tool,
      accountId: modelAccount,
      acpAgentId: modelAcpAgent,
    })
      .then((m) => alive && setModels(m))
      .catch(() => alive && setModels([]));
    return () => {
      alive = false;
    };
  }, [hostId, tool, selectedAgentId, isAcpTool, aiTool, connected, toolReady, modelAccount, modelAcpAgent, modelsReloadTick]);

  // Dynamic model parameters (e.g. Cursor): cached by the host, else read once (a few seconds).
  const cwdRef = useRef(cwd);
  cwdRef.current = cwd;
  const cursorModel = selectedCaps.modelConfig && connected && toolReady && mode === 'structured' ? model : '';
  useEffect(() => {
    setCfgOptions(null);
    if (!hostId || !cursorModel) return;
    let alive = true;
    rpc<ModelConfigOption[]>(hostId, 'agents.modelConfig', {
      agent: selectedAgentId,
      tool,
      model: cursorModel,
      cwd: cwdRef.current.trim(),
      accountId: accountId || undefined,
    })
      .then((o) => alive && setCfgOptions(o))
      .catch(() => alive && setCfgOptions([]));
    return () => {
      alive = false;
    };
  }, [hostId, selectedAgentId, tool, cursorModel, accountId]);
  const shownConfig = useMemo(() => {
    if (!cursorModel || !cfgOptions) return undefined;
    const chosen = pickConfig(cfgOptions, config);
    return cfgOptions.map((o) => (chosen[o.id] ? { ...o, currentValue: chosen[o.id] } : o));
  }, [cursorModel, cfgOptions, config]);

  const hostAgentsListRef = useRef(hostAgentsList);
  hostAgentsListRef.current = hostAgentsList;
  const selectedCapsRef = useRef(selectedCaps);
  selectedCapsRef.current = selectedCaps;
  const selectedAgentIdRef = useRef(selectedAgentId);
  selectedAgentIdRef.current = selectedAgentId;

  // When the tool changes (including on open), bring back that tool's last choices without resetting on background agent refreshes
  useEffect(() => {
    const p = lsGet<Record<string, ToolPrefs>>(PREFS_KEY, {})[prefKey] ?? {};
    const caps = selectedCapsRef.current;
    const agents = hostAgentsListRef.current;
    const aid = selectedAgentIdRef.current;
    // Continue with another tool and chat-only agents (no terminal capability) stay in chat mode
    const m = ns.handoff || ns.noteRef || !caps.terminal ? 'structured' : (p.mode ?? lsGet<'structured' | 'terminal'>('last-mode', 'structured'));
    setMode(m);
    // Continue with another tool keeps the original session's permission mode when this agent has it, else default
    const want = ns.handoff ? ns.handoff.perm || 'default' : ns.noteRef?.planMode ? 'plan' : p.perm;
    setPerm(want && permModes(aid, m, agents).some((x) => x[0] === want) ? want : 'default');
    setModel(prefModel(p));
    setEffort(p.effort ?? '');
    setConfig(p.config ?? {});
  }, [ns, tool, prefKey]);

  // Narrow capability constraint effect: clamp mode/perm only if live capabilities disallow the current selection
  useEffect(() => {
    if (!selectedCaps.terminal && mode !== 'structured') {
      setMode('structured');
    }
    const effMode: SessionMode = !selectedCaps.terminal ? 'structured' : mode;
    setPerm((cur) => (permModes(selectedAgentId, effMode, hostAgentsList).some((x) => x[0] === cur) ? cur : 'default'));
  }, [selectedAgentId, selectedCaps.terminal, hostAgentsList, mode]);

  // Keep the selected tool (and custom ACP agent id) aligned with installed and mode-allowed tools
  useEffect(() => {
    if (ns.resumeId) return;
    if (pickerItems.some((item) => item.id === selectedAgentId)) return;
    if (tool === 'acp') {
      if (enabledAcpAgents.length > 0) {
        if (!enabledAcpAgents.some((a) => a.id === acpAgentId)) {
          const saved = lsGet<string>(LAST_ACP_AGENT_KEY, '');
          setAcpAgentId(enabledAcpAgents.some((a) => a.id === saved) ? saved : enabledAcpAgents[0].id);
        }
        return;
      }
      // No enabled+available custom ACP agents on this host: fall back to a built-in selectable tool
      const next = reconcileSelectedTool('claude', tools.filter((t) => t.kind !== 'acp'), ctx);
      if (next !== 'acp' && visibleBuiltinTools.some((t) => t.kind === next)) {
        setTool(next);
      } else if (visibleBuiltinTools[0]) {
        setTool(visibleBuiltinTools[0].kind);
      } else if (pickerItems[0]) {
        const first = pickerItems[0];
        if (first.id.startsWith('acp:')) {
          setTool('acp');
          setAcpAgentId(first.id.slice(4));
        } else {
          setTool(first.id as ToolKind);
        }
      }
      return;
    }
    const next = reconcileSelectedTool(tool, tools, ctx);
    if (next !== tool) {
      setTool(next);
      if (next === 'acp' && enabledAcpAgents.length > 0 && !enabledAcpAgents.some((a) => a.id === acpAgentId)) {
        const saved = lsGet<string>(LAST_ACP_AGENT_KEY, '');
        setAcpAgentId(enabledAcpAgents.some((a) => a.id === saved) ? saved : enabledAcpAgents[0].id);
      }
    } else if (pickerItems.length > 0 && !pickerItems.some((item) => item.id === selectedAgentId)) {
      const firstAi = pickerItems.find((item) => item.category === 'ai');
      const fallback = firstAi ?? pickerItems.find((item) => item.id === 'files') ?? pickerItems[0];
      if (fallback.id.startsWith('acp:')) {
        setTool('acp');
        setAcpAgentId(fallback.id.slice(4));
      } else {
        setTool(fallback.id as ToolKind);
      }
    }
  }, [ns.resumeId, ctx, hostId, tools, tool, enabledAcpAgents, acpAgentId, visibleBuiltinTools, pickerItems, selectedAgentId]);

  useEffect(() => {
    if (ns.hostId) return;
    const hasCurrent = !!hostId && hosts.some((h) => h.config.id === hostId);
    if (hasCurrent) return;
    if (!connectedHosts.length) {
      if (hostId && !hosts.some((h) => h.config.id === hostId)) setHostId('');
      return;
    }
    const nextHost = pickDefaultHostId(
      connectedHosts.map((h) => ({ id: h.config.id, connected: true })),
      lsGet<string>(LAST_HOST_KEY, ''),
    );
    if (!nextHost) return;
    setHostId(nextHost);
    if (!userPickedCwdRef.current) {
      setCwd(recentDirs(nextHost)[0] ?? '~');
    }
  }, [ns.hostId, hostId, hosts, connectedHosts]);

  useEffect(() => {
    setBrowserChoice({ kind: 'new' });
  }, [hostId]);

  useEffect(() => {
    if (!isBrowserMode || !hostId || !connected) {
      setBrowserProfiles([]);
      return;
    }
    let alive = true;
    const loadProfiles = () => {
      rpc<BrowserProfileView[]>(hostId, 'browser.profiles.list')
        .then((list) => {
          if (!alive) return;
          setBrowserProfiles(list);
          setBrowserChoice((cur) => (cur.kind !== 'new' && !list.some((p) => p.id === cur.profileId) ? { kind: 'new' } : cur));
        })
        .catch(() => alive && setBrowserProfiles([]));
    };
    loadProfiles();
    const onUpdated = (e: Event) => {
      const hid = (e as CustomEvent<{ hostId?: string }>).detail?.hostId;
      if (!hid || hid === hostId) loadProfiles();
    };
    window.addEventListener(BROWSER_PROFILES_UPDATED, onUpdated);
    return () => {
      alive = false;
      window.removeEventListener(BROWSER_PROFILES_UPDATED, onUpdated);
    };
  }, [isBrowserMode, hostId, connected]);

  useEffect(() => {
    if (isMobile() || !connected) return;
    const active = document.activeElement;
    if (active && active !== document.body && active !== ta.current && active !== cmdInput.current && active !== browserUrlInput.current) return;
    const el = isBrowserMode ? browserUrlInput.current : (ta.current ?? cmdInput.current);
    el?.focus();
    el?.setSelectionRange(el.value.length, el.value.length);
  }, [tool, hostId, connected, isBrowserMode]);

  useBack(picking, () => setPicking(false));

  // The list shown as "tool default" in the model menu: the tool's own default entry if it has one (Claude), else one that
  // stands for no --model, with the thinking levels of the first model (what the tool would use)
  const modelList = useMemo(() => {
    if (!models) return null;
    if (models.some((m) => m.id === 'default')) return models;
    return [{ id: '', name: tx('toolDefault'), efforts: models[0]?.efforts, defaultEffort: models[0]?.defaultEffort }, ...models];
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [models, lang]);
  // Thinking levels available for the current model; don't send a remembered level the model doesn't support
  const curModel = modelList?.find((x) => x.id === model) ?? (!model ? modelList?.[0] : undefined);
  const effortList = curModel?.efforts ?? [];
  const sendEffort = effort && (models === null || effortList.includes(effort)) ? effort : '';

  // Directory menu: directories used recently from this page, then those of this host's sessions (newest first)
  const curHostSessions = hostSessions[hostId] ?? EMPTY_SESSIONS;
  const dirs = useMemo(() => {
    const fromSessions = curHostSessions
      .filter((s) => isHostSession(s) && s.tool !== 'browser')
      .sort((a, b) => b.updatedAt - a.updatedAt)
      .map(sessionProjectDir);
    return [...new Set([...recentDirs(hostId), ...fromSessions])].slice(0, DIR_MENU_MAX);
  }, [hostId, curHostSessions]);

  const wtEnabled = connected && aiTool && toolReady && !ns.resumeId && effectiveMode === 'structured';
  const wt = useWorktreeChoice({
    hostId,
    connected,
    cwd,
    enabled: wtEnabled,
    hostSessions: curHostSessions,
    defaultToMain: !!ns.handoff,
  });
  const closeWt = useCallback(() => setWtOpen(false), []);
  useEffect(() => {
    setWtOpen(false);
  }, [hostId, cwd, wtEnabled, wt.canUseWorktree, busy]);

  const wtChipSnapshotRef = useRef<{ key: string; visible: boolean; active: boolean; label: string }>({
    key: '',
    visible: false,
    active: false,
    label: '',
  });
  if (!busy) {
    const nextVisible = wtEnabled && wt.canUseWorktree;
    const curKey = `${hostId}::${cwd}::${lang}`;
    const prev = wtChipSnapshotRef.current;
    if (wtOpen && nextVisible && prev.visible && prev.key === curKey) {
      // Freeze trigger chip label and active styling while the popover is open within the same
      // (hostId, cwd, lang) context so background Tier-1/Tier-2 updates cannot wrap `.ns-chips`.
    } else {
      wtChipSnapshotRef.current = {
        key: curKey,
        visible: nextVisible,
        active: wt.choice.kind !== 'main',
        label: wt.chipLabel,
      };
    }
  }
  const wtChipView = wtChipSnapshotRef.current;

  const switchHost = (id: string) => {
    if (id === hostId) return;
    // After switching hosts the old directory probably doesn't exist there; use the directory last used on that host
    lsSet(LAST_HOST_KEY, id);
    userPickedCwdRef.current = false;
    setHostId(id);
    setCwd(recentDirs(id)[0] ?? '~');
  };

  const switchMode = (m: 'structured' | 'terminal') => {
    setMode(m);
    // Some tools have fewer permission modes in the terminal UI
    if (!permModes(selectedAgentId, m, hostAgentsList).some((x) => x[0] === perm)) setPerm('default');
  };

  const effectiveModeRef = useRef(effectiveMode);
  effectiveModeRef.current = effectiveMode;
  const aiToolRef = useRef(aiTool);
  aiToolRef.current = aiTool;
  useEffect(() => {
    if (!connected || busy || !canAttach) setDrag(false);
  }, [connected, busy, canAttach]);

  const runFileResolve = (fn: () => Promise<void>) => {
    resolvingFilesRef.current += 1;
    setResolvingFiles((n) => n + 1);
    void fn().finally(() => {
      resolvingFilesRef.current = Math.max(0, resolvingFilesRef.current - 1);
      if (mountedRef.current) setResolvingFiles((n) => Math.max(0, n - 1));
    });
  };

  const applyDraftText = (next: string, nextCaret: number, opts?: { focus?: boolean }) => {
    textRef.current = next;
    caretRef.current = nextCaret;
    setText(next);
    setCaret(nextCaret);
    if (opts?.focus === false) return;
    requestAnimationFrame(() => {
      const curEl = ta.current;
      if (!curEl || !curEl.isConnected || curEl.disabled) return;
      curEl.focus();
      curEl.setSelectionRange(nextCaret, nextCaret);
    });
  };

  const applyInsertNow = (fragment: string, focus: boolean, padSpace = true) => {
    if (!mountedRef.current || busyRef.current) return;
    const cur = textRef.current;
    const el = ta.current;
    const useSel = !!el && el.value === cur;
    const { nextText, caret: nextCaret } = computeCaretInsertion(
      cur,
      fragment,
      useSel ? el.selectionStart : null,
      useSel ? el.selectionEnd : null,
      { padSpace },
    );
    applyDraftText(nextText, nextCaret, { focus });
  };

  // ---------- / slash commands popup (reuses daemon cold cache via `agents.commands`) ----------
  const effectiveCommandCwd = useMemo(
    () =>
      resolveEffectiveNewSessionCwd({
        cwd,
        wtEnabled,
        isGitRepo: wt.isGitRepo,
        choice: wt.choice,
        mainDir: wt.mainDir,
        curLinkedWt: wt.curLinkedWt,
      }),
    [cwd, wtEnabled, wt.isGitRepo, wt.choice, wt.mainDir, wt.curLinkedWt],
  );
  const slashEnabled = hasInput && aiTool && !handoffBlocked;
  const slashQuery = slashEnabled ? matchSlashTrigger(text, caret) : null;
  const slashTrigger = slashQuery !== null ? `/${slashQuery}` : '';
  const slashTriggerRef = useRef(slashTrigger);
  slashTriggerRef.current = slashTrigger;
  const popOpen = slashEnabled && !!slashTrigger && slashTrigger !== dismissedSlash && connected && !busy;

  const cancelBlurTimer = useCallback(() => {
    if (blurTimerRef.current) {
      clearTimeout(blurTimerRef.current);
      blurTimerRef.current = null;
    }
  }, []);

  const closeSlashMenu = useCallback(() => {
    cancelBlurTimer();
    popupInteractingRef.current = false;
    if (slashTriggerRef.current) {
      setDismissedSlash(slashTriggerRef.current);
    }
  }, [cancelBlurTimer]);

  // Clear dismissal suppression once the user deletes or leaves the leading `/` token.
  useEffect(() => {
    if (!slashTrigger) setDismissedSlash('');
  }, [slashTrigger]);

  useBack(popOpen, closeSlashMenu);

  useEffect(() => {
    if (picking || permOpen || wtOpen || busy) {
      closeSlashMenu();
    }
  }, [picking, permOpen, wtOpen, busy, closeSlashMenu]);

  const cmdScopeKey = useMemo(
    () =>
      JSON.stringify([
        hostId,
        connGen,
        selectedAgentId,
        modelAcpAgent ?? '',
        effectiveCommandCwd,
        accountId,
        effectiveMode,
        perm,
        modelsReloadTick,
      ]),
    [hostId, connGen, selectedAgentId, modelAcpAgent, effectiveCommandCwd, accountId, effectiveMode, perm, modelsReloadTick],
  );
  latestCmdScopeRef.current = cmdScopeKey;

  // Fetch cached/probed agent commands on demand when `/` opens (0ms on open; 150ms debounce on rapid cwd/worktree changes while open).
  const prevSlashOpenRef = useRef(false);
  const prevFetchCwdRef = useRef(effectiveCommandCwd);
  useEffect(() => {
    const isOpen = popOpen;
    const justOpened = isOpen && !prevSlashOpenRef.current;
    const cwdChanged = prevFetchCwdRef.current !== effectiveCommandCwd;
    prevSlashOpenRef.current = isOpen;
    prevFetchCwdRef.current = effectiveCommandCwd;

    if (!isOpen || !hostId || !connected) return;

    // Host snippets (cached per host in `snippetCache`).
    let alive = true;
    const reqHost = hostId;
    const reqConnGen = connGen;
    hostSnippets(reqHost)
      .then((list) => {
        if (!alive || !mountedRef.current) return;
        setSnippetsState({ hostId: reqHost, connGen: reqConnGen, list });
      })
      .catch(() => {
        if (!alive || !mountedRef.current) return;
        setSnippetsState((prev) =>
          prev.hostId === reqHost && prev.connGen === reqConnGen
            ? prev
            : { hostId: reqHost, connGen: reqConnGen, list: EMPTY_SNIPPETS },
        );
      });

    if (effectiveMode !== 'structured' || !toolReady || (isAcpTool && !modelAcpAgent)) {
      return () => {
        alive = false;
      };
    }
    if (!accountReady) {
      setCmdState((prev) =>
        prev.scopeKey === cmdScopeKey
          ? { ...prev, loading: true }
          : { scopeKey: cmdScopeKey, commands: EMPTY_COMMANDS, loading: true, error: null },
      );
      return () => {
        alive = false;
      };
    }
    if (unsupportedCmdConnRef.current.get(reqHost) === reqConnGen) {
      setCmdState({ scopeKey: cmdScopeKey, commands: EMPTY_COMMANDS, loading: false, error: 'unsupported' });
      return () => {
        alive = false;
      };
    }

    const reqScope = cmdScopeKey;
    const runFetch = () => {
      if (!alive || !mountedRef.current || latestCmdScopeRef.current !== reqScope) return;
      const reqId = ++cmdReqSeqRef.current;
      setCmdState((prev) =>
        prev.scopeKey === reqScope
          ? { ...prev, loading: true, error: null, errorMsg: undefined }
          : { scopeKey: reqScope, commands: EMPTY_COMMANDS, loading: true, error: null },
      );
      rpc<SlashCommand[]>(reqHost, 'agents.commands', {
        agent: selectedAgentId,
        tool,
        acpAgentId: modelAcpAgent,
        cwd: effectiveCommandCwd,
        accountId: accountId || undefined,
        mode: effectiveMode,
        permissionMode: perm,
      })
        .then((list) => {
          if (!alive || !mountedRef.current || cmdReqSeqRef.current !== reqId || latestCmdScopeRef.current !== reqScope) {
            return;
          }
          setCmdState({ scopeKey: reqScope, commands: Array.isArray(list) ? list : EMPTY_COMMANDS, loading: false, error: null });
        })
        .catch((err) => {
          if (!alive || !mountedRef.current || cmdReqSeqRef.current !== reqId || latestCmdScopeRef.current !== reqScope) {
            return;
          }
          if (isUnknownMethod(err)) {
            unsupportedCmdConnRef.current.set(reqHost, reqConnGen);
            setCmdState({ scopeKey: reqScope, commands: EMPTY_COMMANDS, loading: false, error: 'unsupported' });
            return;
          }
          setCmdState({
            scopeKey: reqScope,
            commands: EMPTY_COMMANDS,
            loading: false,
            error: 'failed',
            errorMsg: tc('commandsLoadFailed', { error: trErr(err) }),
          });
        });
    };

    const delayMs = !justOpened && cwdChanged ? 150 : 0;
    const timer = delayMs > 0 ? setTimeout(runFetch, delayMs) : null;
    if (delayMs === 0) runFetch();
    return () => {
      alive = false;
      if (timer) clearTimeout(timer);
    };
  }, [
    popOpen,
    cmdScopeKey,
    hostId,
    connGen,
    connected,
    toolReady,
    tool,
    selectedAgentId,
    isAcpTool,
    modelAcpAgent,
    effectiveCommandCwd,
    accountId,
    accountReady,
    effectiveMode,
    perm,
  ]);

  const activeCommands =
    effectiveMode === 'structured' && cmdState.scopeKey === cmdScopeKey ? cmdState.commands : EMPTY_COMMANDS;
  const activeCommandsLoading =
    effectiveMode === 'structured' &&
    toolReady &&
    !(isAcpTool && !modelAcpAgent) &&
    (!accountReady || (cmdState.scopeKey === cmdScopeKey && cmdState.loading));
  const activeCommandsError =
    effectiveMode === 'structured' && cmdState.scopeKey === cmdScopeKey && cmdState.error === 'failed'
      ? cmdState.errorMsg ?? null
      : null;
  const activeSnippets =
    snippetsState.hostId === hostId && snippetsState.connGen === connGen ? snippetsState.list : EMPTY_SNIPPETS;

  const replaceSlashTrigger = useCallback(
    (rep: string, opts?: { focus?: boolean }) => {
      const curText = textRef.current;
      const curCaret = caretRef.current;
      const trig = slashTriggerRef.current;
      const replaced = applySlashReplacement(curText, curCaret, trig, rep);
      if (!replaced) {
        closeSlashMenu();
        return;
      }
      setDismissedSlash('');
      applyDraftText(replaced.nextText, replaced.nextCaret, opts);
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [closeSlashMenu],
  );

  const clearSlash = useCallback(
    (opts?: { focus?: boolean }) => replaceSlashTrigger('', opts),
    [replaceSlashTrigger],
  );

  const slashItems: SlashPopItem[] = useMemo(() => {
    if (!popOpen) return [];
    const q = slashQuery ?? '';
    const permModeList = permModes(selectedAgentId, effectiveMode === 'terminal' ? 'terminal' : 'structured', hostAgentsList);
    const builtin: SlashPopItem[] = [
      {
        key: 'b-model',
        label: 'model',
        desc: tc('switchModel'),
        group: 'Yi Console',
        icon: 'chat',
        apply: () => {
          closeSlashMenu();
          clearSlash({ focus: false });
          window.dispatchEvent(new CustomEvent(OPEN_MODEL, { detail: { sessionId: NEW_SESSION_MODEL_TARGET } }));
        },
      },
      {
        key: 'b-mode',
        label: 'mode',
        desc: tc('permissionModeCurrent', { v: permLabel(perm) }),
        group: 'Yi Console',
        icon: 'shield',
        apply: () => {
          closeSlashMenu();
          clearSlash({ focus: false });
          setPermOpen(true);
        },
      },
      ...permModeList.map(([id, label, desc]) => ({
        key: `b-mode-${id}`,
        label: `mode ${id}`,
        desc: `${label}${tUtil('colonSep')}${desc}`,
        group: 'Yi Console',
        icon: 'shield' as const,
        apply: () => {
          closeSlashMenu();
          clearSlash();
          setPerm(id);
          toast(tc('permissionMode', { v: permLabel(id) }));
        },
      })),
    ];
    return buildSlashMenuItems({
      snippets: activeSnippets,
      builtin,
      commands: activeCommands,
      query: q,
      labels: {
        snippets: tc('snippets'),
        toolCommands: tc('toolCommands'),
        skills: tc('skillsGroup'),
      },
      consoleDesc: (c) => consoleSlashDesc(c, tc('subagentSlashDesc')),
      onApplySnippet: (s) => replaceSlashTrigger(s.text),
      onApplyCommand: (c) => replaceSlashTrigger(`/${c.name} `),
      excludeToolNames: PRE_SESSION_EXCLUDED_TOOL_COMMANDS,
    }).slice(0, MAX_SLASH_POPUP_ITEMS);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [popOpen, slashQuery, activeSnippets, activeCommands, selectedAgentId, effectiveMode, hostAgentsList, perm, lang, closeSlashMenu, clearSlash, replaceSlashTrigger]);

  // Reset selection on trigger change; preserve selected item by key when async commands arrive.
  useEffect(() => {
    popNavMode.current = 'key';
    selKeyRef.current = null;
    setSel(0);
  }, [slashTrigger]);

  useEffect(() => {
    if (!popOpen || slashItems.length === 0) return;
    if (selKeyRef.current) {
      const idx = slashItems.findIndex((it) => it.key === selKeyRef.current);
      if (idx >= 0) {
        setSel(idx);
        return;
      }
    }
    setSel((cur) => {
      const next = cur >= slashItems.length ? 0 : cur;
      selKeyRef.current = slashItems[next]?.key ?? null;
      return next;
    });
  }, [popOpen, slashItems]);

  const selectSlashIndex = useCallback(
    (idx: number) => {
      setSel(idx);
      selKeyRef.current = slashItems[idx]?.key ?? null;
    },
    [slashItems],
  );

  const insertPlainVerbatim = (plain: string) => {
    if (!plain) return;
    imeQueue.enqueueOrRun(plain, true, (frag, f) => applyInsertNow(frag, f, false));
  };

  const flushPendingIme = (): string => {
    const pending = imeQueue.takePending();
    if (pending?.text) applyInsertNow(pending.text, false);
    return textRef.current;
  };

  const addResolvedFiles = async (
    fs: File[],
    local: (string | undefined)[] | null,
    dirHints: boolean[] | undefined,
    inlineImages: boolean,
    focusIntent?: FocusIntent,
  ) => {
    const refs: string[] = [];
    let addedItems = 0;
    for (const [i, f] of fs.entries()) {
      try {
        // A local session can use the original file or folder on this machine: reference its path, nothing to upload
        const at = local?.[i];
        if (at) {
          refs.push(refOf(at));
          continue;
        }
        if (inlineImages && IMAGE_TYPES.includes(f.type)) {
          const img = await readImage(f);
          if (!mountedRef.current || busyRef.current) return;
          setItems((l) => [...l, { id: ++pendingSeq, file: f, img }]);
          addedItems += 1;
          continue;
        }
        if (dirHints?.[i]) throw new Error(tc('isAFolderOrEmpty', { name: f.name }));
        if (f.size > FILE_MAX) throw new Error(tc('exceeds50mb', { name: f.name }));
        if (!f.size && !f.type) throw new Error(tc('isAFolderOrEmpty', { name: f.name }));
        setItems((l) => [...l, { id: ++pendingSeq, file: f }]);
        addedItems += 1;
      } catch (e) {
        errorToast(e);
      }
    }
    if (!mountedRef.current || busyRef.current) return;
    const keepFocus = focusIntent ? focusIntent.isActive() : true;
    if (refs.length) {
      imeQueue.enqueueOrRun(refs.join(''), keepFocus, applyInsertNow);
    } else if (addedItems > 0 && keepFocus) {
      if (focusIntent) focusIntent.restoreFocus();
      else ta.current?.focus();
    }
  };

  const dropFiles = (dt: DataTransfer, dropPoint?: { x: number; y: number }) => {
    if (!connected || busy || !canAttach) return;
    const entries = extractDroppedEntries(dt);
    if (!entries.length) return;
    const focusIntent = focusGuard.beginFocusIntent({ activateWindow: true, dropPoint });
    const isLocalHost = host?.config.kind === 'local';
    const inlineImages = aiTool && effectiveMode === 'structured';
    const fs = entries.map((e) => e.file);
    const hints = entries.map((e) => e.isDirHint);
    const needsLocalPaths = isLocalHost && !(inlineImages && fs.every((f) => IMAGE_TYPES.includes(f.type)));
    const resolvePromise = needsLocalPaths ? resolveDroppedLocalPaths(fs) : Promise.resolve(null);
    runFileResolve(async () => {
      const resolved = await resolvePromise;
      if (!mountedRef.current || busyRef.current) return;
      const stillLocal = hostKindRef.current === 'local';
      const curInlineImages = aiToolRef.current && effectiveModeRef.current === 'structured';
      const plan = planComposerDrop(fs, {
        isLocalHost: stillLocal,
        resolved: stillLocal ? resolved : null,
        dirHints: hints,
        imageTypes: IMAGE_TYPES,
        openInPanel: false,
        inlineImages: curInlineImages,
      });
      await addResolvedFiles(fs, plan.localPaths, plan.dirHints, curInlineImages, focusIntent);
    });
  };

  const attachFinderEntries = async (entries: Array<{ path: string; isDir: boolean }>) => {
    const refs: string[] = [];
    let addedItems = 0;
    const curInlineImages = aiToolRef.current && effectiveModeRef.current === 'structured';
    for (const ent of entries) {
      try {
        if (curInlineImages && !ent.isDir && imageMimeForPath(ent.path)) {
          const img = await readLocalImagePath(hostId, ent.path);
          if (!mountedRef.current || busyRef.current) return;
          const dummyFile = new File([], img.name, { type: img.mimeType });
          setItems((l) => [...l, { id: ++pendingSeq, file: dummyFile, img }]);
          addedItems += 1;
          continue;
        }
        refs.push(refOf(ent.path));
      } catch (e) {
        errorToast(e);
      }
    }
    if (!mountedRef.current || busyRef.current) return;
    if (refs.length) {
      imeQueue.enqueueOrRun(refs.join(''), true, applyInsertNow);
    } else if (addedItems > 0) {
      ta.current?.focus();
    }
  };

  const pasteFiles = (fs: File[], fallbackPlain?: string) => {
    if (!connected || busy || !canAttach) return;
    const isLocalHost = host?.config.kind === 'local';
    const inlineImages = aiTool && effectiveMode === 'structured';
    const isMacLocalDesktop = isLocalHost && isTauri && !isMobilePlatform() && isMacPlatform();
    if (!fs.length && !isMacLocalDesktop) return;
    const others = inlineImages ? fs.filter((f) => !IMAGE_TYPES.includes(f.type)) : fs;
    const pathsPromise = !isMacLocalDesktop && isLocalHost && others.length > 0 ? localPaths(others) : Promise.resolve(null);
    runFileResolve(async () => {
      if (isMacLocalDesktop) {
        const entries = await readClipboardEntries();
        if (!mountedRef.current || busyRef.current) return;
        if (entries.length > 0) {
          await attachFinderEntries(entries);
          return;
        }
        if (!fs.length) {
          if (fallbackPlain) insertPlainVerbatim(fallbackPlain);
          return;
        }
      }
      const paths = await pathsPromise;
      if (!mountedRef.current || busyRef.current) return;
      const stillLocal = hostKindRef.current === 'local';
      const curInlineImages = aiToolRef.current && effectiveModeRef.current === 'structured';
      const local =
        stillLocal && paths
          ? fs.map((f) => (curInlineImages && IMAGE_TYPES.includes(f.type) ? undefined : paths[others.indexOf(f)]))
          : null;
      await addResolvedFiles(fs, local, undefined, curInlineImages);
    });
  };

  const attachNativeDiskPaths = (paths: string[], focusIntent?: FocusIntent) => {
    if (!paths.length || !connected || busy || !canAttach) return;
    runFileResolve(async () => {
      const refs: string[] = [];
      let addedItems = 0;
      const curInlineImages = aiToolRef.current && effectiveModeRef.current === 'structured';
      for (const p of paths) {
        try {
          if (curInlineImages && imageMimeForPath(p)) {
            const img = await readLocalImagePath(hostId, p);
            if (!mountedRef.current || busyRef.current) return;
            const dummyFile = new File([], img.name, { type: img.mimeType });
            setItems((l) => [...l, { id: ++pendingSeq, file: dummyFile, img }]);
            addedItems += 1;
            continue;
          }
          refs.push(refOf(p));
        } catch (e) {
          errorToast(e);
        }
      }
      if (!mountedRef.current || busyRef.current) return;
      const keepFocus = focusIntent ? focusIntent.isActive() : true;
      if (refs.length) {
        imeQueue.enqueueOrRun(refs.join(''), keepFocus, applyInsertNow);
      } else if (addedItems > 0 && keepFocus) {
        if (focusIntent) focusIntent.restoreFocus();
        else ta.current?.focus();
      }
    });
  };

  const pickFiles = (fs: File[]) => {
    if (!fs.length || !connected || busy || !canAttach) return;
    const focusIntent = focusGuard.beginFocusIntent({ activateWindow: true });
    const isLocalHost = host?.config.kind === 'local';
    const inlineImages = aiTool && effectiveMode === 'structured';
    const needsLocalPaths = isLocalHost && !(inlineImages && fs.every((f) => IMAGE_TYPES.includes(f.type)));
    const resolvePromise = needsLocalPaths ? resolveDroppedLocalPaths(fs, { fromPicker: true }) : Promise.resolve(null);
    runFileResolve(async () => {
      const resolved = await resolvePromise;
      if (!mountedRef.current || busyRef.current) return;
      const stillLocal = hostKindRef.current === 'local';
      const curInlineImages = aiToolRef.current && effectiveModeRef.current === 'structured';
      const plan = planComposerDrop(fs, {
        isLocalHost: stillLocal,
        resolved: stillLocal ? resolved : null,
        imageTypes: IMAGE_TYPES,
        openInPanel: false,
        inlineImages: curInlineImages,
      });
      await addResolvedFiles(fs, plan.localPaths, plan.dirHints, curInlineImages, focusIntent);
    });
  };

  const redetect = async () => {
    if (!hostId) return;
    setDetecting(true);
    try {
      await redetectTools(hostId);
    } catch (e) {
      errorToast(e);
    } finally {
      setDetecting(false);
    }
  };

  const create = async () => {
    if (isBrowserMode) {
      if (busy || !toolReady || !connected) return;
      setBusy(true);
      try {
        const isLocal = isLocalBrowserHost(host, hostId);
        const canUseNative = canUseNativeBrowser(NATIVE_WEB, isLocal);
        const cleanUrl = browserUrl.trim() ? normalizeUrl(browserUrl.trim()) : undefined;
        const created = await rpc<SessionInfo>(hostId, 'session.create', {
          tool: 'browser',
          cwd: '',
          mode: 'structured',
          browserEngine: canUseNative ? 'native' : 'cdp',
          browserUrl: cleanUrl,
          browserPersist,
          ...(browserChoice.kind === 'share'
            ? { browserProfileId: browserChoice.profileId }
            : browserChoice.kind === 'clone'
              ? {
                  browserCloneFrom: browserChoice.profileId,
                  browserProfileName: browserName.trim() || undefined,
                  browserColor,
                }
              : {
                  browserProfileName: browserName.trim() || undefined,
                  browserColor,
                }),
        });
        if (browserChoice.kind === 'clone' && canUseNative && created.browser?.profileId) {
          await nativeProfileClone(
            nativeProfileStorageId(hostId, true, browserChoice.profileId),
            nativeProfileStorageId(hostId, true, created.browser.profileId),
          ).catch(errorToast);
        }
        lsSet(LAST_HOST_KEY, hostId);
        lsSet('last-tool', tool);
        replaceView({ kind: 'session', hostId, sessionId: created.id });
      } catch (e) {
        errorToast(e);
      } finally {
        setBusy(false);
      }
      return;
    }
    if (busy || resolvingFilesRef.current > 0 || !cwd.trim() || handoffBlocked || !toolReady || !connected) return;
    closeSlashMenu();
    setBusy(true);
    const chat = aiTool && effectiveMode === 'structured';
    const latestText = hasInput && aiTool ? flushPendingIme() : text;
    const rawPrompt = hasInput && aiTool ? latestText.trim() : '';
    const noteRefPayload: ContextRef | null =
      chat && attachedNote
        ? {
            id: nextContextRefId(),
            kind: 'note',
            vaultId: attachedNote.vaultId,
            path: attachedNote.path,
            label: attachedNote.title,
            fromLine: 1,
            toLine: Math.max(1, attachedNote.body.split(/\r?\n/).length),
            content: attachedNote.body,
          }
        : null;
    const prompt = noteRefPayload ? serializeContextMessage(rawPrompt, [noteRefPayload]) : rawPrompt;
    const notesMcp = chat && selectedCaps.mcp ? getNotesClientMcpSpec() : null;
    // Chat mode sends images with the message; files (and images in terminal mode) are uploaded into the new session
    // first and referenced as @paths, so then the message goes out with session.send once they are there
    const images = chat ? items.filter((i) => i.img).map((i) => ({ mimeType: i.img!.mimeType, data: i.img!.data })) : [];
    const uploads = aiTool && hasInput ? items.filter((i) => !(chat && i.img)) : [];
    const later = uploads.length > 0;
    let info: SessionInfo | null = null;
    let message = prompt;
    try {
      const resolved = wtEnabled ? await wt.resolveForSubmit() : null;
      const targetCwd = resolveEffectiveNewSessionCwd({
        cwd,
        wtEnabled: wtEnabled && !!resolved,
        isGitRepo: !!resolved?.isGitRepo,
        choice: resolved?.choice ?? { kind: 'main' },
        mainDir: resolved?.mainDir ?? cwd.trim(),
        curLinkedWt: resolved?.curLinkedWt ?? null,
      });
      info = await rpc<SessionInfo>(hostId, 'session.create', {
        agent: selectedAgentId,
        tool,
        acpAgentId: isAcpTool ? acpAgentId || undefined : undefined,
        cwd: targetCwd,
        mode: effectiveMode,
        accountId: aiTool && !isAcpTool && accountId ? accountId : undefined,
        prompt: later ? undefined : prompt || undefined,
        pendingPrompt: later ? prompt || undefined : undefined,
        images: later || !images.length ? undefined : images,
        permissionMode: aiTool && permModes(selectedAgentId, effectiveMode === 'terminal' ? 'terminal' : 'structured', hostAgentsList).some((m) => m[0] === perm) ? perm : 'default',
        model: aiTool ? model || undefined : undefined,
        effort: aiTool ? sendEffort || undefined : undefined,
        modelConfig: cursorModel ? pickConfig(cfgOptions, config) : undefined,
        command: isShellMode ? text.trim() || undefined : undefined,
        resumeId: ns.resumeId,
        handoffFrom: ns.handoff?.fromId,
        title: ns.title ?? attachedNote?.title,
        clientMcp: notesMcp ? [notesMcp] : undefined,
        worktree: resolved && resolved.choice.kind === 'new' ? true : undefined,
        worktreeBranch:
          resolved && resolved.choice.kind === 'new' && resolved.choice.branch ? resolved.choice.branch : undefined,
        worktreeBase:
          resolved && resolved.choice.kind === 'new' && resolved.choice.base && resolved.choice.base !== 'HEAD'
            ? resolved.choice.base
            : undefined,
        cols: 120,
        rows: 32,
      });
      if (attachedNote && info) {
        const linkHost = attachedNote.src ? unmapHost(attachedNote.src, hostId) ?? hostId : hostId;
        void notesCall(
          'notes.links.add',
          {
            vaultId: attachedNote.vaultId,
            path: attachedNote.path,
            hostId: linkHost,
            sessionId: info.id,
            role: attachedNote.role ?? 'implement',
            title: info.title || attachedNote.title,
            agent: sessionAgentId(info) ?? info.tool,
            tool: info.tool,
          },
          attachedNote.src,
        ).catch(() => {});
      }
      lsSet(LAST_HOST_KEY, hostId);
      rememberDir(hostId, info.worktree?.repoRoot ?? info.cwd);
      lsSet('last-tool', tool);
      if (isAcpTool && acpAgentId) lsSet(LAST_ACP_AGENT_KEY, acpAgentId);
      if (aiTool) {
        recordAgentUse(selectedAgentId);
        // Continue with another tool and generic ACP always use chat mode; don't record that as the user's chosen UI
        if (!ns.handoff && !isAcpTool) lsSet('last-mode', mode);
        const all = lsGet<Record<string, ToolPrefs>>(PREFS_KEY, {});
        all[prefKey] = {
          mode: ns.handoff || isAcpTool ? all[prefKey]?.mode : mode,
          perm: ns.handoff ? all[prefKey]?.perm : perm,
          model,
          effort: sendEffort,
          config,
        };
        lsSet(PREFS_KEY, all);
      }
      if (later) {
        const refs: string[] = [];
        for (const it of uploads) {
          setProgress({ name: it.file.name, sent: 0, total: it.file.size });
          const path = await uploadChunked(hostId, info.id, it.file, (sent) => setProgress((p) => p && { ...p, sent }));
          if (path) refs.push(refOf(path).trim());
        }
        setProgress(null);
        message = [prompt, ...refs].filter(Boolean).join(' ');
        await rpc(hostId, 'session.send', { sessionId: info.id, text: message, images, queue: true });
      }
      replaceView({ kind: 'session', hostId, sessionId: info.id });
    } catch (e) {
      errorToast(e);
      setProgress(null);
      if (info) {
        // The session exists but the first message didn't go out: open it with the message in its input box
        if (message) setComposerText(`${hostId}::${info.id}`, message);
        replaceView({ kind: 'session', hostId, sessionId: info.id });
      }
    } finally {
      setBusy(false);
    }
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (isImeComposing(e)) return;
    if (popOpen && slashItems.length > 0) {
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        popNavMode.current = 'key';
        selectSlashIndex((sel + 1) % slashItems.length);
        return;
      }
      if (e.key === 'ArrowUp') {
        e.preventDefault();
        popNavMode.current = 'key';
        selectSlashIndex((sel - 1 + slashItems.length) % slashItems.length);
        return;
      }
      if (e.key === 'Enter' || (e.key === 'Tab' && !e.shiftKey)) {
        e.preventDefault();
        slashItems[sel]?.apply();
        return;
      }
    }
    if (popOpen && e.key === 'Escape') {
      e.preventDefault();
      closeSlashMenu();
      return;
    }
    if (e.key === 'Tab' && e.shiftKey && aiTool) {
      e.preventDefault();
      setPerm(nextPerm(selectedAgentId, effectiveMode, perm, hostAgentsList));
      return;
    }
    if (e.key === 'Enter' && !e.shiftKey && !isMobile()) {
      e.preventDefault();
      create();
    }
  };

  const hostLocked = !!ns.resumeId || !!ns.handoff || connectedHosts.length < 2;
  const toolLocked = !!ns.resumeId;
  const curTool = noUsableTool ? undefined : tools.find((t) => t.kind === tool);

  const title = ns.resumeId
    ? tx('resumeSession')
    : ns.handoff
      ? tx('continueInAnotherTool')
      : isBrowserMode
        ? tx('titleBrowser')
        : isShellMode
          ? tx('titleShell')
          : isFilesMode
            ? tx('titleFiles')
            : tx('whatShouldItDo');
  const anyHostConnecting = hosts.some((h) => h.status.status === 'connecting');
  const waitingForHost = !connected && (!hostsLoaded || transport === 'connecting' || anyHostConnecting);
  const noConnectedHosts = !connected && hostsLoaded && transport === 'open' && connectedHosts.length === 0 && !anyHostConnecting;
  const placeholder = waitingForHost
    ? tx('connectingHost')
    : !connected
      ? tx('hostNotConnected')
      : isShellMode
        ? tx('commandLeaveEmptyForDefault')
        : effectiveMode === 'terminal'
          ? tx('firstMessageTerminal')
          : ns.handoff
            ? tx('initialPrompt')
            : tx('describeTask');
  const goLabel = busy
    ? aiTool || isShellMode
      ? tx('starting')
      : tx('creating')
    : ns.resumeId
      ? tx('resume')
      : isFilesMode || isShellMode
        ? tx('open')
        : tx('create');
  const canGo = !busy && resolvingFiles === 0 && (isBrowserMode || !!cwd.trim()) && !handoffBlocked && toolReady && connected;
  const selectedBrowserProf = browserChoice.kind === 'new' ? undefined : browserProfiles.find((p) => p.id === browserChoice.profileId);
  const browserChipLabel =
    browserChoice.kind === 'share'
      ? tx('shareContainerChip', { name: selectedBrowserProf?.name ?? '' })
      : browserChoice.kind === 'clone'
        ? tx('cloneContainerChip', { name: selectedBrowserProf?.name ?? '' })
        : tx('newEmptyContainer');
  const showStats = !ns.resumeId && !ns.handoff && aiTool && connectedHosts.length > 0;
  const toggleStats = () => {
    const next = !statsOpen;
    setStatsOpen(next);
    lsSet(isMobile() ? 'ns-stats-open-mobile' : 'ns-stats-open', next);
  };

  return (
    <div className="page ns-page">
      <div className={`ns-center${showStats ? ' ns-with-stats' : ''}`}>
        <div className="ns-hero">
          {showStats ? (
            <button type="button" className="ns-title ns-title-toggle" aria-expanded={statsOpen} onClick={toggleStats}>
              <span>{title}</span>
              <Icon name={statsOpen ? 'up' : 'down'} size={14} />
            </button>
          ) : (
            <h2 className="ns-title">{title}</h2>
          )}
          {showStats && (
            <NewSessionStats
              hosts={connectedHosts}
              currentHostId={hostId}
              currentTool={selectedAgentId}
              collapsed={!statsOpen}
            />
          )}
        </div>
        <div className="ns-bottom">
          <div className="ns-chips">
          <button
            type="button"
            className="ns-chip"
            disabled={hostLocked}
            title={tx('host')}
            onClick={(e) => {
              closeSlashMenu();
              menuUnder(
                e,
                connectedHosts.map((h) => ({
                  label: h.config.name,
                  icon: h.config.kind === 'local' ? 'laptop' : 'server',
                  active: h.config.id === hostId,
                  run: () => switchHost(h.config.id),
                })),
              );
            }}
          >
            {waitingForHost ? (
              <span className="spinner mini" />
            ) : (
              <Icon name={host?.config.kind === 'local' ? 'laptop' : 'server'} size={14} />
            )}
            <span className="truncate">
              {host?.config.name ?? (hostId || (waitingForHost ? tx('connectingHost') : tx('noConnectedHost')))}
            </span>
            {!hostLocked && <Icon name="down" size={11} />}
          </button>
          {!isBrowserMode && (
          <button
            type="button"
            className="ns-chip"
            disabled={!hostId || !connected}
            title={cwd}
            onClick={(e) => {
              closeSlashMenu();
              menuUnder(e, [
                ...dirs.map((d) => ({ label: shortPath(d, home), icon: 'folder', active: d === cwd, run: () => pickCwd(d) })),
                '-',
                { label: tx('browse'), icon: 'folder', run: () => setPicking(true) },
                {
                  label: tx('enterPath'),
                  icon: 'edit',
                  run: async () => {
                    const v = (await askText({ title: tx('workingDirectory'), value: cwd, placeholder: '~/project' }))?.trim();
                    if (v) pickCwd(v);
                  },
                },
              ]);
            }}
          >
            <Icon name="folder" size={14} />
            <span className="truncate">{baseName(shortPath(cwd, home))}</span>
            <Icon name="down" size={11} />
          </button>
          )}
          {wtChipView.visible && (
            <>
              <button
                ref={wtChipRef}
                type="button"
                disabled={busy}
                className={`ns-chip ns-wt-chip ${wtChipView.active ? 'active' : ''}`}
                title={tx('worktreeChipTip')}
                aria-expanded={!busy && wtOpen}
                aria-haspopup="dialog"
                onPointerDown={(e) => {
                  if (busy || wtOpen || (e.pointerType === 'mouse' && e.button !== 0)) return;
                  wt.ensureExpandedData(wt.choice.kind === 'existing' ? 'existing' : 'new');
                }}
                onClick={() => setWtOpen((v) => !v)}
              >
                <Icon name="git-branch" size={14} />
                <span className="truncate">{wtChipView.label}</span>
                <Icon name="down" size={11} />
              </button>
              {!busy && wtOpen && wtChipRef.current && (
                <WorktreePopover
                  anchor={wtChipRef.current}
                  home={home}
                  currentBranch={wt.currentBranch}
                  defaultBranch={wt.defaultBranch}
                  detachedHead={wt.detachedHead}
                  detachedSha={wt.detachedSha}
                  hasCommits={wt.hasCommits}
                  busyInMain={wt.busyInMain}
                  choice={wt.choice}
                  branches={wt.branches}
                  branchesLoading={wt.branchesLoading}
                  existingWorktrees={wt.existingWorktrees}
                  detailsLoading={wt.detailsLoading}
                  hostSessions={curHostSessions}
                  onOpenTab={wt.ensureExpandedData}
                  onSelect={wt.selectChoice}
                  onClose={closeWt}
                />
              )}
            </>
          )}
          <AgentPicker
            items={pickerItems}
            value={noUsableTool ? '' : selectedAgentId}
            disabled={toolLocked || !hostId || !connected}
            onSelect={(id) => {
              if (id.startsWith('acp:')) {
                setTool('acp');
                setAcpAgentId(id.slice(4));
              } else {
                setTool(id as ToolKind);
              }
            }}
            footerActions={[
              {
                key: 'manage-acp',
                label: tx('manageAcpAgents'),
                icon: 'settings',
                run: () => navigate({ kind: 'settings', section: 'tools', hostId }),
              },
              {
                key: 'redetect',
                label: detecting ? tx('redetecting') : tx('redetectTools'),
                icon: 'refresh',
                disabled: detecting,
                run: redetect,
              },
            ]}
            renderTrigger={({ open, toggle, ref }) => {
              const selectedItem = pickerItems.find((x) => x.id === selectedAgentId);
              const disp = isAcpTool ? null : resolveAgentDisplay(selectedAgentId, hostAgentsList);
              return (
                <button
                  ref={ref}
                  type="button"
                  className={`ns-chip${open ? ' active' : ''}`}
                  disabled={toolLocked || !hostId || !connected}
                  aria-expanded={open}
                  aria-haspopup="dialog"
                  title={
                    noUsableTool
                      ? tx('noAvailableTool')
                      : selectedItem?.version ?? selectedItem?.path ?? (isAcpTool
                        ? curAcp?.version ?? curAcp?.path ?? curAcp?.name ?? tx('tool')
                        : (curTool?.version ?? curTool?.path ?? tx('tool')))
                  }
                  onClick={() => {
                    closeSlashMenu();
                    toggle();
                  }}
                >
                  {noUsableTool ? (
                    <Icon name="alert" size={14} />
                  ) : (
                    <ToolBadge
                      tool={tool}
                      size={14}
                      label={isAcpTool ? (selectedItem?.displayName ?? curAcp?.name) : disp?.label}
                      color={isAcpTool ? (selectedItem?.color ?? curAcp?.color) : disp?.color}
                    />
                  )}
                  <span className="truncate">
                    {noUsableTool
                      ? tx('noAvailableTool')
                      : selectedItem?.displayName ||
                        (isAcpTool
                          ? curAcp?.name || TOOL_LABEL.acp
                          : hostAgentsList?.find((a) => a.id === selectedAgentId)?.displayName || TOOL_LABEL[tool] || tool)}
                  </span>
                  {detecting && <span className="spinner mini" />}
                  {!toolLocked && <Icon name="down" size={11} />}
                </button>
              );
            }}
          />
          {aiTool && !ns.handoff && selectedCaps.terminal && (
            <button
              type="button"
              className="ns-chip"
              title={tx('interface')}
              onClick={(e) => {
                closeSlashMenu();
                menuUnder(e, [
                  { label: tx('chat'), icon: 'chat', active: mode === 'structured', run: () => switchMode('structured') },
                  { label: tx('terminal'), icon: 'terminal', active: mode === 'terminal', run: () => switchMode('terminal') },
                ]);
              }}
            >
              <Icon name={mode === 'terminal' ? 'terminal' : 'chat'} size={14} />
              <span>{mode === 'terminal' ? tx('terminal') : tx('chat')}</span>
              <Icon name="down" size={11} />
            </button>
          )}
          {aiTool && hasAgentAuth(selectedCaps) && (
            <button
              type="button"
              className="ns-chip"
              disabled={!hostId || !connected}
              title={tx('account')}
              onClick={(e) => {
                closeSlashMenu();
                const r = e.currentTarget.getBoundingClientRect();
                const snapHost = hostId;
                const snapAgent = selectedAgentId;
                void openAgentAuthMenu({
                  hostId: snapHost,
                  agentId: snapAgent,
                  legacyTool: tool,
                  caps: selectedCaps,
                  anchor: { clientX: r.left, clientY: r.bottom + 4 },
                  preloadedAccounts: selectedCaps.authMode === 'accounts' ? accountSummary?.accounts : undefined,
                  selectedAccountId: accountId,
                  activeModel: model || undefined,
                  onPickAccountId: pickAccountId,
                  isValid: () =>
                    mountedRef.current &&
                    authCtxRef.current.hostId === snapHost &&
                    authCtxRef.current.agentId === snapAgent,
                  manageLabel: tx('manageAccounts'),
                });
              }}
            >
              <Icon name="key" size={14} />
              <span className="truncate">
                {resolveAgentActiveAuthLabel({
                  caps: selectedCaps,
                  agents: hostAgentsList,
                  tools,
                  agentId: selectedAgentId,
                  legacyTool: tool,
                  selectedAccountLabel: accountSummary?.accounts.find((a) => a.id === accountId)?.label,
                  defaultLabel: tx('defaultAccount'),
                })}
              </span>
              <Icon name="down" size={11} />
            </button>
          )}
          {isBrowserMode && (
            <button
              type="button"
              className="ns-chip"
              disabled={!hostId || !connected}
              title={tx('containerChipTip')}
              onClick={(e) =>
                menuUnder(e, [
                  {
                    label: tx('newEmptyContainer'),
                    icon: 'plus',
                    active: browserChoice.kind === 'new',
                    run: () => setBrowserChoice({ kind: 'new' }),
                  },
                  ...(browserProfiles.length > 0 ? (['-'] as const) : []),
                  ...browserProfiles.map((p) => ({
                    label: tx('shareContainerItem', { name: p.name }),
                    icon: 'layers',
                    hint: p.sessionCount > 0 ? tx('containerSessionsHint', { count: p.sessionCount }) : undefined,
                    active: browserChoice.kind === 'share' && browserChoice.profileId === p.id,
                    run: () => setBrowserChoice({ kind: 'share', profileId: p.id }),
                  })),
                  ...(browserProfiles.length > 0 ? (['-'] as const) : []),
                  ...browserProfiles.map((p) => ({
                    label: tx('cloneContainerItem', { name: p.name }),
                    icon: 'copy',
                    active: browserChoice.kind === 'clone' && browserChoice.profileId === p.id,
                    run: () => {
                      setBrowserChoice({ kind: 'clone', profileId: p.id });
                      if (!browserName.trim()) setBrowserName(tx('clonedNameDefault', { name: p.name }));
                      setBrowserColor((BROWSER_COLORS.includes(p.color as BrowserColor) ? p.color : 'blue') as BrowserColor);
                    },
                  })),
                  '-',
                  {
                    label: tx('manageContainers'),
                    icon: 'settings',
                    run: () => openBrowserProfileModal(hostId),
                  },
                ])
              }
            >
              <Icon name="layers" size={14} />
              <span className="truncate">{browserChipLabel}</span>
              <Icon name="down" size={11} />
            </button>
          )}
          {isFilesMode && (
            <button type="button" className="btn primary ns-open" disabled={!canGo} onClick={create}>
              {goLabel}
            </button>
          )}
        </div>
        {isFilesMode ? null : isBrowserMode ? (
          <div className="composer ns-composer ns-browser-card">
            <div className="ns-browser-row">
              <Icon name="globe" size={15} />
              <input
                ref={browserUrlInput}
                className="ns-browser-url"
                value={browserUrl}
                placeholder={tx('browserUrlPlaceholder')}
                disabled={!connected || busy}
                onChange={(e) => setBrowserUrl(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && !isImeComposing(e)) {
                    e.preventDefault();
                    void create();
                  }
                }}
              />
            </div>
            {browserChoice.kind !== 'share' ? (
              <div className="ns-browser-meta">
                <input
                  className="ns-browser-name"
                  value={browserName}
                  placeholder={tx('browserContainerNamePlaceholder')}
                  disabled={!connected || busy}
                  onChange={(e) => setBrowserName(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && !isImeComposing(e)) {
                      e.preventDefault();
                      void create();
                    }
                  }}
                />
                <div className="ns-color-dots" role="radiogroup" aria-label={tx('browserContainerColor')}>
                  {BROWSER_COLORS.map((c) => (
                    <button
                      key={c}
                      type="button"
                      className={`ns-color-dot bs-bg-${c} ${browserColor === c ? 'active' : ''}`}
                      title={c}
                      aria-checked={browserColor === c}
                      onClick={() => setBrowserColor(c)}
                    />
                  ))}
                </div>
              </div>
            ) : (
              selectedBrowserProf && (
                <div className="ns-browser-shared-info muted small">
                  <span className={`bs-dot bs-bg-${selectedBrowserProf.color || 'blue'}`} />
                  <span>{tx('sharingContainerSummary', { name: selectedBrowserProf.name, count: selectedBrowserProf.sessionCount })}</span>
                </div>
              )
            )}
            <div className="ns-browser-foot">
              {browserChoice.kind !== 'share' ? (
                <label className="ns-browser-persist">
                  <input
                    type="checkbox"
                    checked={browserPersist}
                    disabled={busy}
                    onChange={(e) => setBrowserPersist(e.target.checked)}
                  />
                  <span>{tx('browserPersistLabel')}</span>
                </label>
              ) : (
                <span />
              )}
              <button type="button" className="btn primary ns-open" disabled={!canGo} onClick={() => void create()}>
                {busy && <span className="spinner mini" />}
                {busy ? tx('creating') : tx('openBrowser')}
              </button>
            </div>
          </div>
        ) : isShellMode ? (
          // A command is one line: a prompt, the command and an Open button
          <div className="composer ns-composer ns-shell">
            <span className="ns-prompt mono" aria-hidden="true">
              $
            </span>
            <input
              ref={cmdInput}
              className="mono"
              value={text}
              placeholder={placeholder}
              disabled={!connected || busy}
              onChange={(e) => setText(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !isImeComposing(e)) {
                  e.preventDefault();
                  create();
                }
              }}
            />
            <button type="button" className="btn primary ns-open" disabled={!canGo} onClick={create}>
              {busy && <span className="spinner mini" />}
              {goLabel}
            </button>
          </div>
        ) : (
          <div
            ref={composerRef}
            className={`composer ns-composer ${drag ? 'drag' : ''}`}
            onDragOver={(e) => {
              if (canAttach && connected && !busy && hasExternalFiles(e.dataTransfer)) {
                e.preventDefault();
                e.dataTransfer.dropEffect = 'copy';
                setDrag(true);
              }
            }}
            onDragLeave={(e) => {
              if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDrag(false);
            }}
            onDrop={(e) => {
              setDrag(false);
              if (!hasExternalFiles(e.dataTransfer)) return;
              e.preventDefault();
              if (!canAttach || !connected || busy) return;
              dropFiles(e.dataTransfer, { x: e.clientX, y: e.clientY });
            }}
          >
            {attachedNote && (
              <div className="upload-row">
                <span className="upload-chip notes-attached-chip" title={attachedNote.path}>
                  <Icon name="note" size={13} />
                  <span className="truncate">{attachedNote.title}</span>
                  <button
                    type="button"
                    className="icon-btn"
                    style={{ width: 18, height: 18 }}
                    onClick={() => setAttachedNote(null)}
                    aria-label={getT('notes')('close')}
                  >
                    <Icon name="x" size={11} />
                  </button>
                </span>
              </div>
            )}
            {progress && (
              <div className="upload-row" aria-live="polite">
                <span className="upload-chip" title={progress.name}>
                  <span className="spinner mini" />
                  <span className="truncate">{tc('uploading', { name: progress.name })}</span>
                  {progress.total > 0 && <span className="upload-pct">{Math.floor((progress.sent / progress.total) * 100)}%</span>}
                </span>
              </div>
            )}
            {canAttach && items.some((i) => !i.img) && (
              <div className="upload-row">
                {items
                  .filter((i) => !i.img)
                  .map((i) => (
                    <span key={i.id} className="upload-chip" title={i.file.name}>
                      <Icon name="file" size={12} />
                      <span className="truncate">{i.file.name}</span>
                      <button className="upload-x" title={tc('remove')} aria-label={tc('remove')} disabled={busy} onClick={() => setItems((l) => l.filter((x) => x.id !== i.id))}>
                        <Icon name="x" size={12} />
                      </button>
                    </span>
                  ))}
              </div>
            )}
            {canAttach && items.some((i) => i.img) && (
              <div className="attach-row">
                {items
                  .filter((i) => i.img)
                  .map((i) => (
                    <div key={i.id} className="attach" title={tc('doubleClickToZoom', { name: i.img!.name })}>
                      <img src={i.img!.url} alt="" onDoubleClick={() => openImage(i.img!.url)} />
                      <button className="attach-x" title={tc('remove')} disabled={busy} onClick={() => setItems((l) => l.filter((x) => x.id !== i.id))}>
                        <Icon name="x" size={12} />
                      </button>
                    </div>
                  ))}
              </div>
            )}
            {hasInput && (
              <div className="composer-row">
                <textarea
                  ref={ta}
                  value={text}
                  rows={1}
                  placeholder={placeholder}
                  disabled={!connected || busy}
                  onChange={(e) => {
                    const nextVal = e.target.value;
                    const nextCaret = e.target.selectionStart ?? nextVal.length;
                    textRef.current = nextVal;
                    caretRef.current = nextCaret;
                    setText(nextVal);
                    setCaret(nextCaret);
                  }}
                  onSelect={(e) => {
                    const pos = e.currentTarget.selectionStart ?? 0;
                    caretRef.current = pos;
                    setCaret(pos);
                  }}
                  onClick={(e) => {
                    const pos = e.currentTarget.selectionStart ?? 0;
                    caretRef.current = pos;
                    setCaret(pos);
                  }}
                  onKeyUp={(e) => {
                    const pos = e.currentTarget.selectionStart ?? 0;
                    caretRef.current = pos;
                    setCaret(pos);
                  }}
                  onCompositionStart={() => imeQueue.onCompositionStart()}
                  onCompositionEnd={() => imeQueue.onCompositionEnd((combined, focus) => applyInsertNow(combined, focus))}
                  onFocus={() => {
                    cancelBlurTimer();
                    imeQueue.onFocus?.();
                    setDismissedSlash('');
                  }}
                  onBlur={() => {
                    imeQueue.onBlur((combined, focus) => applyInsertNow(combined, focus));
                    cancelBlurTimer();
                    if (popupInteractingRef.current) return;
                    const snapTrigger = slashTriggerRef.current;
                    if (!snapTrigger) return;
                    blurTimerRef.current = setTimeout(() => {
                      blurTimerRef.current = null;
                      if (popupInteractingRef.current) return;
                      if (document.activeElement !== ta.current && slashTriggerRef.current === snapTrigger) {
                        setDismissedSlash(snapTrigger);
                      }
                    }, 150);
                  }}
                  onKeyDown={onKeyDown}
                  onPaste={(e) => {
                    const fs = Array.from(e.clipboardData.files);
                    const types = Array.from(e.clipboardData.types ?? []);
                    const plain = e.clipboardData.getData('text/plain');
                    const isMacLocalDesktop =
                      host?.config.kind === 'local' && isTauri && !isMobilePlatform() && isMacPlatform();
                    if ((fs.length || (isMacLocalDesktop && types.includes('Files'))) && canAttach && connected && !busy) {
                      e.preventDefault();
                      pasteFiles(fs, plain);
                      return;
                    }
                    if (isMacLocalDesktop && plain && canAttach && connected && !busy && looksLikeFinderFilenamePaste(plain)) {
                      e.preventDefault();
                      runFileResolve(async () => {
                        const entries = await readClipboardEntries();
                        if (!mountedRef.current || busyRef.current) return;
                        const matched = matchClipboardEntriesToPlainNames(plain, entries);
                        if (matched?.length) {
                          await attachFinderEntries(matched);
                        } else {
                          insertPlainVerbatim(plain);
                        }
                      });
                    }
                  }}
                />
              </div>
            )}
            <div className="composer-tools">
              {canAttach && (
                <>
                  <button
                    type="button"
                    className="icon-btn add-btn"
                    title={tc('attachImagesOrFilesOr')}
                    disabled={!connected || busy}
                    onClick={(e) => {
                      if (!isMobile()) {
                        if (shouldUseNativeFilePicker(host?.config.kind === 'local')) {
                          const focusIntent = focusGuard.beginFocusIntent({ activateWindow: true });
                          void pickNativeLocalFiles(false).then((paths) => {
                            if (paths.length) attachNativeDiskPaths(paths, focusIntent);
                          });
                          return;
                        }
                        return fileInput.current?.click();
                      }
                      const r = e.currentTarget.getBoundingClientRect();
                      openMenu({ clientX: r.left, clientY: r.top - 96 }, [
                        { label: tc('photoLibrary'), icon: 'image', run: () => imageInput.current?.click() },
                        { label: tc('file'), icon: 'file', run: () => fileInput.current?.click() },
                      ]);
                    }}
                  >
                    <Icon name="plus" size={16} />
                  </button>
                  <input
                    ref={fileInput}
                    type="file"
                    multiple
                    hidden
                    onChange={(e) => {
                      if (e.target.files) pickFiles(Array.from(e.target.files));
                      e.target.value = '';
                    }}
                  />
                  <input
                    ref={imageInput}
                    type="file"
                    accept="image/*"
                    multiple
                    hidden
                    onChange={(e) => {
                      if (e.target.files) pickFiles(Array.from(e.target.files));
                      e.target.value = '';
                    }}
                  />
                </>
              )}
              {aiTool && (
                <PermPicker
                  tool={selectedAgentId}
                  agents={hostAgentsList}
                  mode={effectiveMode === 'terminal' ? 'terminal' : 'structured'}
                  value={perm}
                  onChange={setPerm}
                  open={permOpen}
                  setOpen={setPermOpen}
                />
              )}
              {slashEnabled && (
                <button
                  ref={slashBtnRef}
                  type="button"
                  className="tool-chip"
                  title={tc('slashCommandsSnippets')}
                  disabled={!connected || busy}
                  onPointerDown={(e) => {
                    cancelBlurTimer();
                    if (e.pointerType === 'mouse') e.preventDefault();
                  }}
                  onClick={() => {
                    cancelBlurTimer();
                    const { nextText, nextCaret } = computeSlashButtonText(textRef.current);
                    setDismissedSlash('');
                    applyDraftText(nextText, nextCaret, { focus: true });
                  }}
                >
                  /
                </button>
              )}
              <span className="composer-spacer" />
              {aiTool && (
                <ModelMenu
                  tool={selectedAgentId}
                  agents={hostAgentsList}
                  model={model}
                  effort={sendEffort}
                  models={modelList}
                  openEvent
                  openEventSessionId={NEW_SESSION_MODEL_TARGET}
                  openEventIgnoreGeneric
                  onOpen={closeSlashMenu}
                  resetKey={`${hostId}/${prefKey}`}
                  onModel={(id) => {
                    setModel(id);
                    // A level the new model doesn't have is dropped when sending; clear it so the button doesn't show it
                    const m = modelList?.find((x) => x.id === id);
                    if (effort && m && !(m.efforts ?? []).includes(effort)) setEffort('');
                  }}
                  onEffort={setEffort}
                  configOptions={shownConfig}
                  configPending={!!cursorModel && cfgOptions === null}
                  onConfig={(id, value) => setConfig((c) => ({ ...c, [id]: value }))}
                  onCustom={async () => {
                    const v = (await askText({ title: tx('model'), value: model, placeholder: tx('leaveEmptyForToolDefault') }))?.trim();
                    if (v !== undefined) setModel(v);
                  }}
                />
              )}
              <button
                type="button"
                className={`send-btn ${busy ? 'loading' : ''}`}
                disabled={!canGo}
                onClick={create}
                title={goLabel}
                aria-label={goLabel}
              >
                {busy ? <span className="spinner send-spin" /> : <Icon name="arrowUp" size={18} />}
              </button>
            </div>
            <SlashCommandPopup
              open={popOpen}
              anchorRef={composerRef}
              triggerBtnRef={slashBtnRef}
              items={slashItems}
              selectedIndex={sel}
              onSelectIndex={selectSlashIndex}
              navModeRef={popNavMode}
              loading={activeCommandsLoading}
              loadingLabel={tc('loadingCommands')}
              errorText={activeCommandsError}
              onInteractStart={cancelBlurTimer}
              onInteractingChange={(active) => {
                popupInteractingRef.current = active;
              }}
              onMouseInteractEnd={() => {
                const el = ta.current;
                if (el && el.isConnected && !el.disabled && document.activeElement === document.body) {
                  el.focus({ preventScroll: true });
                }
              }}
              onDismiss={closeSlashMenu}
            />
          </div>
        )}
        {!!ns.handoff && noUsableTool && <p className="muted small ns-note">{tx('noOtherToolIsInstalled')}</p>}
        {noConnectedHosts && (
          <p className="muted small ns-note ns-host-note">
            <span>{tx('noConnectedHostHint')}</span>
            <button type="button" className="link-btn" onClick={() => navigate({ kind: 'hosts' })}>
              {tx('manageHosts')}
            </button>
          </p>
        )}
        </div>
      </div>
      {picking && (
        <div className="modal-bg" onClick={() => setPicking(false)}>
          <div className="modal" onClick={(e) => e.stopPropagation()}>
            <div className="modal-head">
              <h3>{tx('workingDirectory')}</h3>
              <button className="icon-btn" onClick={() => setPicking(false)} aria-label={tx('cancel')}>
                <Icon name="x" />
              </button>
            </div>
            <DirPicker
              hostId={hostId}
              start={cwd}
              onPick={(p) => {
                pickCwd(p);
                setPicking(false);
              }}
              onClose={() => setPicking(false)}
            />
          </div>
        </div>
      )}
    </div>
  );
}
