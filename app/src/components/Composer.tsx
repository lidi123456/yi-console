import { type ReactNode, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { useBack } from '../back';
import { getT, useLang } from '../i18n';
import { fmtShortcut } from '../keyboard';
import { agentCapsOf, errorToast, hostAgents, hostSnippets, hostStatus, navigate, openNewSession, peekSession, sessionInfo, toast, useStore } from '../store';
import {
  addComposerUpload,
  appendComposerText,
  armWaitSend,
  beginComposerReedit,
  beginSend,
  beginUploadJob,
  cancelComposerUpload,
  clearWaitSend,
  completeSendSuccess,
  endSend,
  endUploadJob,
  finishReeditImages,
  focusComposer,
  focusComposerAtEnd,
  getComposerSnapshot,
  insertOrAppendComposerText,
  isComposerUploadCancelled,
  registerActiveComposer,
  removeComposerUpload,
  restoreReeditDraft,
  setComposerImages,
  setComposerRefs,
  setComposerText,
  subscribeComposer,
  updateComposerUpload,
  type Attached,
  type Upload,
} from '../composerState';
import { clearSession, openFilesInPanel, showChanges } from './SessionActions';
import { SCHEDULE_ORIGIN } from '../scheduleMessage';
import { isTauri, rpc } from '../transport';
import { agentCaps, isAiSession, sessionAgentId, sessionToolLabel, type ImageRef, type SendDelivery, type SessionInfo, type SlashCommand, type Snippet } from '../types';
import { fuzzyScore, isMobile, toB64 as toB64Str } from '../util';
import {
  DRAG_REF,
  extractDroppedEntries,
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
import {
  ADD_CONTEXT_REF,
  REMOVE_REVIEW_CONTEXT_REF,
  formatLineRange,
  nextContextRefId,
  parseContextMessage,
  sameContextRef,
  serializeContextMessage,
  type AddContextRefOptions,
  type ContextRef,
  type ContextRefInput,
} from '../contextRefs';
import { unmapHost } from '../bots';
import {
  effectiveNotesSrc,
  ensureSessionNotesMcp,
  notesCall,
  useNotesState,
  type NoteDetail,
  type NoteMeta,
  type NotesListResult,
  type SearchHit,
} from '../notes';
import { ContextRefBar } from './ContextRefBar';
import { parseFindingFollowUp, unadoptFindingByRef } from '../reviewState';
import { loadSessionImageData } from './ChatView';

import { openImage } from './Lightbox';
import { imageMenu } from './ImageMenu';
import { Icon, sideSessionIcon, type IconName } from './Icon';
import { askText, openMenu } from './Overlay';
import { getCopiedRef, INSERT_COMPOSER, toB64 } from '../composerBridge';
import { consumeBotComposerPrefill, PREFILL_BOT_COMPOSER_EVENT } from '../bots';
import { permLabel, permModes } from '../perm';
import { nextPerm, PermPicker } from './PermPicker';
import { ModelPicker, OPEN_MODEL } from './ModelPicker';
import { QueueList } from './QueueList';
import { bringSideChatToMain, sideChatTitle, startSideChat } from '../sideChat';
import { canReferenceSessions, referenceableSessions, referenceSession, sessionRefIds, settleSessionRefs } from '../sessionRefs';
import { botCall, noteOwnerMessage } from '../bots';
import { isDisconnectedOrTimeout, isUnknownMethod } from '../rpcError';

const t = getT('composer');
const tChat = getT('chatView');
const tUtil = getT('util');

const reeditToastCloser = new Map<string, () => void>();
function closeReeditToast(key: string) {
  reeditToastCloser.get(key)?.();
  reeditToastCloser.delete(key);
}

/** Refill a past user prompt (text + <yi-context> pills) into this session's input box */
export const RESTORE_COMPOSER = 'yi-console:restore-composer';
export function restoreToComposer(sessionId: string, text: string) {
  window.dispatchEvent(new CustomEvent(RESTORE_COMPOSER, { detail: { sessionId, text } }));
}

/** Start re-editing a past user message: stash any active draft (with a toast action to restore), load text/context refs, and fetch historical images */
export function startReeditToComposer(
  hostId: string,
  sessionId: string,
  msg: { seq?: number; ts?: number; rawText: string; images?: readonly ImageRef[] },
) {
  const key = `${hostId}::${sessionId}`;
  const parsed = parseContextMessage(msg.rawText);
  const cleanText = parseFindingFollowUp(parsed.text).text;
  const refs = parsed.refs.map((r) => ({ ...r, id: nextContextRefId() }));
  const images = msg.images ?? [];
  const { nonce, hasStashedDraft } = beginComposerReedit(key, {
    text: cleanText,
    refs,
    loadingImages: images.length,
  });
  focusComposerAtEnd(key);
  closeReeditToast(key);
  if (hasStashedDraft) {
    reeditToastCloser.set(
      key,
      toast(t('reeditStashedToast'), 'info', {
        label: t('restoreStashedDraft'),
        run: () => {
          reeditToastCloser.delete(key);
          if (restoreReeditDraft(key, nonce)) {
            toast(t('draftRestored'));
            focusComposerAtEnd(key);
          }
        },
      }),
    );
  } else {
    reeditToastCloser.set(key, toast(t('reeditFilledToast')));
  }
  if (images.length === 0) return;
  void Promise.allSettled(
    images.map((img, idx) =>
      loadSessionImageData(hostId, sessionId, img).then((d) => ({
        ...d,
        name: tChat('reeditImageName', { index: idx + 1 }),
      })),
    ),
  ).then((results) => {
    const loaded: Attached[] = [];
    let failed = 0;
    for (const r of results) {
      if (r.status === 'fulfilled') loaded.push(r.value);
      else failed += 1;
    }
    finishReeditImages(key, nonce, loaded);
    if (failed > 0 && getComposerSnapshot(key).reedit?.nonce === nonce) {
      toast(
        loaded.length === 0
          ? tChat('reeditImagesFailed')
          : tChat('reeditImagesPartialFailed', { loaded: loaded.length, total: images.length }),
        'error',
      );
    }
  });
}

/** Matching for / commands: name prefix > word start in name > name contains > displayName > description contains > name subsequence; descriptions aren't fuzzy-matched, or everything would match */
function cmdScore(label: string, desc: string, q: string, extra?: string) {
  const name = label.toLowerCase();
  const query = q.toLowerCase();
  if (name.startsWith(query)) return 5000 - name.length;
  if (new RegExp(`[\\s:_-]${query.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}`).test(name)) return 4000 - name.length;
  const i = name.indexOf(query);
  if (i >= 0) return 3000 - i;
  if (extra) {
    const alt = extra.toLowerCase();
    if (alt.startsWith(query)) return 2500 - alt.length;
    const j = alt.indexOf(query);
    if (j >= 0) return 2000 - j;
  }
  if (desc.toLowerCase().includes(query)) return 1000;
  return query.length >= 2 && fuzzyScore(name, query) >= 0 ? 500 - name.length : -1;
}

const IMAGE_MAX = 5 * 1024 * 1024;
export const IMAGE_TYPES = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];

export type { Attached };

/** Size limit for pasted / dropped regular files (same as yi-agentd's fs.upload) */
export const FILE_MAX = 50 * 1024 * 1024;
/** Upload item counter (React key) */
let uploadSeq = 0;
/** Chunk size for chunked uploads: allows cancelling between chunks and showing progress */
const CHUNK = 1024 * 1024;
const CANCELLED = new Error('cancelled');

/**
 * Upload a file to the session's upload directory on the host in chunks and return its path there; null if
 * `cancelled()` turned true between chunks. On cancel or error, whatever was already uploaded is deleted
 */
export async function uploadChunked(
  hostId: string,
  sessionId: string,
  f: File,
  onProgress: (sent: number) => void,
  cancelled: () => boolean = () => false,
): Promise<string | null> {
  let path = '';
  try {
    for (let off = 0; off === 0 || off < f.size; off += CHUNK) {
      if (cancelled()) throw CANCELLED;
      const data = toB64(await f.slice(off, off + CHUNK).arrayBuffer());
      if (!path) path = (await rpc<{ path: string }>(hostId, 'session.attachFile', { sessionId, name: f.name, data })).path;
      else await rpc(hostId, 'session.attachAppend', { sessionId, path, data });
      onProgress(Math.min(f.size, off + CHUNK));
    }
    if (cancelled()) throw CANCELLED;
    return path;
  } catch (e) {
    if (path) rpc(hostId, 'fs.delete', { path }).catch(() => {});
    if (e === CANCELLED) return null;
    throw e;
  }
}

/** @-reference: quote paths that contain spaces */
export const refOf = (path: string) => (/\s/.test(path) ? `@"${path}" ` : `@${path} `);
const baseName = (p: string) => p.split(/[\\/]/).pop() ?? p;

/**
 * In the desktop app, pasted files are local files (copied in Explorer / Finder): read their paths from the system clipboard;
 * they only count if each one matches an entry in `files` by name; otherwise (clipboard changed, can't read) return null and upload as usual
 */
export async function localPaths(files: File[]): Promise<string[] | null> {
  if (!isTauri || isMobilePlatform() || !files.length) return null;
  try {
    const { invoke } = await import('@tauri-apps/api/core');
    const paths = await invoke<string[]>('clipboard_files');
    const out = files.map((f) => {
      const target = f.name.normalize('NFC');
      return paths.find((p) => baseName(p).normalize('NFC') === target);
    });
    return out.every(Boolean) ? (out as string[]) : null;
  } catch {
    return null;
  }
}

/** Read a local image file on the daemon into an inline `Attached` image (for native `pick_files` on macOS/Linux). */
export async function readLocalImagePath(hostId: string, path: string): Promise<Attached> {
  const mime = imageMimeForPath(path);
  if (!mime) throw new Error(t('unsupportedImageFormatUsePng', { v: baseName(path) }));
  const r = await rpc<{ base64: string }>(hostId, 'fs.read', { path, raw: true });
  const approxBytes = Math.floor((r.base64.length * 3) / 4);
  if (approxBytes > IMAGE_MAX) {
    throw new Error(t('imageExceeds5mbMbPlease', { v: (approxBytes / 1048576).toFixed(1) }));
  }
  return { mimeType: mime, data: r.base64, url: `data:${mime};base64,${r.base64}`, name: baseName(path) };
}

export function readImage(f: File): Promise<Attached> {
  return new Promise((resolve, reject) => {
    if (!IMAGE_TYPES.includes(f.type))
      return reject(
        new Error(
          t('unsupportedImageFormatUsePng', { v: f.type || f.name }),
        ),
      );
    if (f.size > IMAGE_MAX)
      return reject(
        new Error(
          t('imageExceeds5mbMbPlease', { v: (f.size / 1048576).toFixed(1) }),
        ),
      );
    const r = new FileReader();
    r.onload = () => {
      const url = String(r.result);
      resolve({ mimeType: f.type, data: url.slice(url.indexOf(',') + 1), url, name: f.name || t('pastedImage') });
    };
    r.onerror = () => reject(new Error(t('failedToReadImage')));
    r.readAsDataURL(f);
  });
}

/** An item in the / and @ menus */
interface PopItem {
  key: string;
  label: string;
  desc?: string;
  searchExtra?: string;
  group: string;
  icon: IconName;
  apply: () => void;
}


async function setPermMode(hostId: string, info: SessionInfo, mode: string) {
  if ((info.permissionMode || 'default') === mode) return;
  try {
    await rpc(hostId, 'session.setPermissionMode', { sessionId: info.id, mode });
    const busy = info.status === 'running' || info.status === 'waiting-permission';
    const restartPolicy = agentCapsOf(hostId, info).bypassRestart;
    const prevBypass = (info.permissionMode || 'default') === 'bypass';
    const willRestart =
      (restartPolicy === 'onEnter' && mode === 'bypass' && !prevBypass) ||
      (restartPolicy === 'onToggle' && (mode === 'bypass') !== prevBypass);
    if (willRestart && info.status !== 'exited' && info.status !== 'error') {
      const label = sessionToolLabel(info, hostStatus(hostId).hello?.acpAgents, hostAgents(hostId)) || info.tool;
      const modeLabel = permLabel(mode);
      toast(
        busy
          ? t('switchedPermRestartAfterTurn', { mode: modeLabel, tool: label })
          : t('switchedPermRestarted', { mode: modeLabel, tool: label }),
      );
    } else toast(t('permissionMode', { v: permLabel(mode) }));
  } catch (e) {
    errorToast(e);
  }
}

export function Composer({
  hostId,
  info,
  connected,
  onPrewarm,
  onInterrupt,
  onExport,
  onRename,
  desktopControls,
  placeholder,
  compact = false,
  openDroppedInPanel = false,
  sheets,
  topSlot,
  transformSend,
  onAfterSend,
}: {
  hostId: string;
  info: SessionInfo;
  connected: boolean;
  onPrewarm?: () => void;
  onInterrupt: () => void;
  onExport?: () => void;
  onRename?: () => void;
  desktopControls?: ReactNode;
  placeholder?: string;
  /** Compact variant used inside embedded side chats: keeps full composer UX while hiding full-page navigation commands */
  compact?: boolean;
  /** Open non-image files dropped onto this composer in the session's right-side file panel */
  openDroppedInPanel?: boolean;
  /** Optional status strips rendered above queued messages inside the unified `.composer-sheets` tray */
  sheets?: ReactNode;
  /** Optional chip/banner rendered above the textarea row (e.g. focused review finding tag) */
  topSlot?: ReactNode;
  /** Optional message body transformer executed right before sending (when no text-only bypass happens) */
  transformSend?: (text: string) => string;
  /** Optional hook invoked right after `session.send` succeeds */
  onAfterSend?: () => void;
}) {
  const key = `${hostId}::${info.id}`;
  const [, lang] = useLang();
  // Stable callbacks: a fresh `subscribe` each render would resubscribe every commit, and dropping the last subscriber
  // of an idle entry discards it, so the next snapshot would differ and re-render forever (React #185)
  const subscribe = useCallback((cb: () => void) => subscribeComposer(key, cb), [key]);
  const getSnap = useCallback(() => getComposerSnapshot(key), [key]);
  const snap = useSyncExternalStore(subscribe, getSnap);
  const { text, imgs, refs, sending, uploads, waitSend, reedit } = snap;
  const setText = (next: string | ((cur: string) => string)) => setComposerText(key, next);
  const setImgs = (next: Attached[] | ((cur: Attached[]) => Attached[])) => setComposerImages(key, next);
  const setRefs = (next: ContextRef[] | ((cur: ContextRef[]) => ContextRef[])) => setComposerRefs(key, next);
  const hostKind = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.config.kind);
  const [drag, setDrag] = useState(false);
  const [permOpen, setPermOpen] = useState(false);
  const [caret, setCaret] = useState(0);
  const [sel, setSel] = useState(0);
  const [dismissed, setDismissed] = useState('');
  const [commands, setCommands] = useState<SlashCommand[]>([]);
  const [snippets, setSnippets] = useState<Snippet[]>([]);
  const [files, setFiles] = useState<{ path: string; isDir: boolean }[] | null>(null);
  const [noteHits, setNoteHits] = useState<NoteMeta[]>([]);
  const notesBoot = useNotesState((s) => s.bootstrap);
  const ta = useRef<HTMLTextAreaElement>(null);
  const keyRef = useRef(key);
  keyRef.current = key;
  const focusGuard = useComposerFocusGuard(ta, key);
  const imeQueue = useImeInsertQueue((pending, prevKey) => {
    if (prevKey && pending) appendComposerText(prevKey, pending);
  }, key);
  const popNavMode = useRef<'key' | 'mouse'>('key');
  const fileInput = useRef<HTMLInputElement>(null);
  // On mobile, "+" first asks image or file: with accept=image/* the system opens the photo picker; only without accept does it open the file manager
  const imageInput = useRef<HTMLInputElement>(null);

  const agentsList = useStore((s) => s.hosts.find((h) => h.config.id === hostId)?.status.hello?.agents);
  const caps = useMemo(() => agentCaps(info, agentsList), [info, agentsList]);
  const running = info.status === 'running' || info.status === 'starting' || info.status === 'waiting-permission';
  const busy = info.status === 'running' || info.status === 'waiting-permission';
  const queued = info.queued ?? [];
  const sc = caps.midTurnSteer;
  const canSteer =
    sc.supported &&
    (info.status === 'running' || (info.status === 'waiting-permission' && sc.allowWhileWaitingPerm)) &&
    (sc.allowSlash || !text.trimStart().startsWith('/')) &&
    (sc.allowImages || imgs.length === 0);
  const steer = queued.length === 0 && canSteer;
  const histIdxRef = useRef(-1);
  const histDraftRef = useRef('');
  const lastPasteUndoRef = useRef<{ refId: string; pasted: string; at: number } | null>(null);
  const longPressTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const longPressFiredRef = useRef(false);

  useEffect(() => {
    setDismissed('');
    setDrag(false);
    setPermOpen(false);
    setCaret(0);
    popNavMode.current = 'key';
    setSel(0);
    setCommands([]);
    setFiles(null);
    histIdxRef.current = -1;
    histDraftRef.current = '';
    lastPasteUndoRef.current = null;
  }, [key]);

  // "Add to chat" from the workspace files: append @path to the end of the draft, and consume queued Bot prefills
  useEffect(() => {
    let rafId: number | null = null;
    const focusAtEnd = () => {
      if (rafId !== null) cancelAnimationFrame(rafId);
      rafId = requestAnimationFrame(() => {
        rafId = null;
        const el = ta.current;
        if (!el) return;
        el.focus();
        el.setSelectionRange(el.value.length, el.value.length);
        setCaret(el.value.length);
      });
    };
    const applyPrefill = (nextText: string) => {
      setComposerText(key, nextText);
      focusAtEnd();
    };

    const pending = consumeBotComposerPrefill(info.id);
    if (pending) applyPrefill(pending);

    const onInsert = (e: Event) => {
      const d = (e as CustomEvent<{ sessionId: string; text: string }>).detail;
      if (d.sessionId !== info.id) return;
      if (d.text) setComposerText(key, (t) => (t && !/\s$/.test(t) ? t + ' ' : t) + d.text);
      focusAtEnd();
    };
    window.addEventListener(INSERT_COMPOSER, onInsert);
    const onPrefill = (e: Event) => {
      const d = (e as CustomEvent<{ sessionId: string; text: string; handled?: boolean }>).detail;
      if (d?.sessionId !== info.id || !d.text) return;
      d.handled = true;
      applyPrefill(d.text);
    };
    window.addEventListener(PREFILL_BOT_COMPOSER_EVENT, onPrefill);
    return () => {
      if (rafId !== null) cancelAnimationFrame(rafId);
      window.removeEventListener(INSERT_COMPOSER, onInsert);
      window.removeEventListener(PREFILL_BOT_COMPOSER_EVENT, onPrefill);
    };
  }, [key, info.id]);

  // Code / diff / review / terminal snippet referenced into chat: add as a compact pill above the input box
  useEffect(() => {
    const onAddRef = (e: Event) => {
      const d = (e as CustomEvent<{ sessionId: string; ref: ContextRefInput } & AddContextRefOptions>).detail;
      if (d.sessionId !== info.id) return;
      setRefs((cur) => (cur.some((x) => sameContextRef(x, d.ref)) ? cur : [...cur, { ...d.ref, id: nextContextRefId() }]));
      if (d.prompt) {
        setText((cur) => (cur.trim() ? cur : d.prompt!));
      }
      if (d.focus !== false) requestAnimationFrame(() => ta.current?.focus());
    };
    window.addEventListener(ADD_CONTEXT_REF, onAddRef);
    return () => window.removeEventListener(ADD_CONTEXT_REF, onAddRef);
  }, [info.id]);

  // Remove a review finding pill when un-adopted from the Review Side Pane or Diff inline card before send
  useEffect(() => {
    const onRmReviewRef = (e: Event) => {
      const d = (e as CustomEvent<{ sessionId: string; sideSessionId: string; findingId: string }>).detail;
      if (d.sessionId !== info.id) return;
      setRefs((cur) => cur.filter((x) => !(x.kind === 'review' && x.sideSessionId === d.sideSessionId && x.reviewFindingId === d.findingId)));
    };
    window.addEventListener(REMOVE_REVIEW_CONTEXT_REF, onRmReviewRef);
    return () => window.removeEventListener(REMOVE_REVIEW_CONTEXT_REF, onRmReviewRef);
  }, [info.id]);

  // Refill a past prompt from the prompt outline or sticky current-prompt bar
  useEffect(() => {
    const onRestore = (e: Event) => {
      const d = (e as CustomEvent<{ sessionId: string; text: string }>).detail;
      if (d.sessionId !== info.id) return;
      restoreMessageToComposer(d.text);
      requestAnimationFrame(() => {
        const el = ta.current;
        if (!el) return;
        el.focus();
        el.setSelectionRange(el.value.length, el.value.length);
        setCaret(el.value.length);
      });
    };
    window.addEventListener(RESTORE_COMPOSER, onRestore);
    return () => window.removeEventListener(RESTORE_COMPOSER, onRestore);
  }, [info.id]);

  // ---------- / and @ popup menus ----------
  const before = text.slice(0, caret);
  const slash = /^\/(\S*)$/.exec(before);
  const at = slash ? null : /(?:^|\s)@([^\s@]*)$/.exec(before);
  const trigger = slash ? `/${slash[1]}` : at ? `@${at[1]}` : '';
  const popOpen = !!trigger && trigger !== dismissed && connected;
  useBack(popOpen, () => setDismissed(trigger));

  // The tool's slash commands and snippets: fetched when / is typed (and refreshed if session status settles while open)
  useEffect(() => {
    if (!slash) return;
    let alive = true;
    rpc<SlashCommand[]>(hostId, 'session.commands', { sessionId: info.id })
      .then((r) => alive && setCommands(r))
      .catch(() => alive && setCommands([]));
    hostSnippets(hostId)
      .then((r) => alive && setSnippets(r))
      .catch(() => alive && setSnippets([]));
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [!!slash, hostId, info.id, info.status, info.cwd, info.accountId, info.permissionMode]);

  // @ files and notes: search the session directory and Notes vault after a debounce
  const atQuery = at?.[1];
  useEffect(() => {
    if (atQuery === undefined) return;
    let alive = true;
    const t = setTimeout(() => {
      rpc<{ path: string; isDir: boolean }[]>(hostId, 'fs.search', { root: info.cwd, query: atQuery, limit: 30 })
        .then((r) => alive && setFiles(r))
        .catch(() => alive && setFiles([]));
      if (notesBoot) {
        const q = atQuery.trim();
        if (q) {
          notesCall<{ hits: SearchHit[] }>('notes.search', { vaultId: notesBoot.activeVaultId, query: q, limit: 8 })
            .then((r) => alive && setNoteHits((r.hits ?? []).map((h) => h.meta)))
            .catch(() => alive && setNoteHits([]));
        } else {
          notesCall<NotesListResult>('notes.list', { vaultId: notesBoot.activeVaultId, sort: 'updated' })
            .then((r) => alive && setNoteHits((r.notes ?? []).slice(0, 6)))
            .catch(() => alive && setNoteHits([]));
        }
      } else {
        setNoteHits([]);
      }
    }, 120);
    return () => {
      alive = false;
      clearTimeout(t);
    };
  }, [atQuery, hostId, info.cwd, notesBoot]);

  /** Replace the trigger word before the cursor with rep */
  const replaceTrigger = (rep: string, keepOpen = false) => {
    const start = caret - trigger.length;
    const next = text.slice(0, start) + rep + text.slice(caret);
    setText(next);
    const pos = start + rep.length;
    setCaret(pos);
    if (!keepOpen) setDismissed('');
    requestAnimationFrame(() => {
      ta.current?.focus();
      ta.current?.setSelectionRange(pos, pos);
    });
  };

  const clearSlash = () => replaceTrigger('');

  const isBotMain = info.bot?.role === 'bot';
  const canSideChat = info.mode === 'structured' && isAiSession(info) && !info.sideChat && !isBotMain;
  const hostSessions = useStore((s) => s.sessions[hostId]);
  const sideChats = useMemo(
    () => (hostSessions ? hostSessions.filter((x) => x.parentId === info.id && x.sideChat) : []),
    [hostSessions, info.id],
  );
  const canRefSessions = canReferenceSessions(info);
  const refSessions = useMemo(
    () => (canRefSessions ? referenceableSessions(hostSessions, info) : []),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [canRefSessions, hostSessions, info.id, info.parentId, info.cwd],
  );

  const items: PopItem[] = useMemo(() => {
    if (!popOpen) return [];
    if (at) {
      const q = at[1].toLowerCase();
      const hello = hostStatus(hostId).hello;
      const acpAgents = hello?.acpAgents;
      const refAgents = hello?.agents;
      const sideItems: PopItem[] = canSideChat
        ? sideChats
            .filter((sc) => {
              if (!q) return true;
              const sideAgentId = sessionAgentId(sc) ?? sc.tool;
              return (
                sideChatTitle(sc).toLowerCase().includes(q) ||
                sessionToolLabel(sc, acpAgents, refAgents).toLowerCase().includes(q) ||
                sideAgentId.toLowerCase().includes(q)
              );
            })
            .map((sc) => ({
              key: `side-${sc.id}`,
              label: sideChatTitle(sc),
              desc: sc.status === 'running' || sc.status === 'starting' ? t('sideChatRunningHint') : t('sideChatMentionHint'),
              group: t('sideChatsGroup'),
              icon: sideSessionIcon(!!sc.review),
              apply: () => {
                replaceTrigger('');
                void bringSideChatToMain(hostId, info.id, sc);
              },
            }))
        : [];
      // Other sessions on this host: no query shows a few recent ones from the same directory, a query matches title / tool
      const sessionItems: PopItem[] = refSessions
        .filter((rs) => {
          if (!q) return rs.cwd === info.cwd;
          const refAgentId = sessionAgentId(rs) ?? rs.tool;
          return (
            (rs.title || '').toLowerCase().includes(q) ||
            sessionToolLabel(rs, acpAgents, refAgents).toLowerCase().includes(q) ||
            refAgentId.toLowerCase().includes(q)
          );
        })
        .slice(0, q ? 8 : 5)
        .map((rs) => {
          const rsTool = sessionToolLabel(rs, acpAgents, refAgents);
          return {
            key: `session-${rs.id}`,
            label: rs.title?.trim() || t('untitledSessionRef'),
            desc: rs.cwd === info.cwd ? t('sessionMentionHint', { tool: rsTool }) : t('sessionMentionHintCwd', { tool: rsTool, cwd: rs.cwd }),
            group: t('sessionsGroup'),
            icon: 'chat',
            apply: () => {
              replaceTrigger('');
              referenceSession(hostId, info.id, rs);
            },
          };
        });
      const tn = getT('notes');
      const noteItems: PopItem[] = noteHits.map((n) => ({
        key: `note-${n.vaultId}-${n.path}`,
        label: n.title,
        desc: [n.project, n.folder || n.path].filter(Boolean).join(' · '),
        group: tn('notes'),
        icon: 'note',
        apply: () => {
          replaceTrigger('');
          void (async () => {
            try {
              const detail = await notesCall<NoteDetail>('notes.get', { vaultId: n.vaultId, path: n.path });
              const refInput: ContextRefInput = {
                kind: 'note',
                vaultId: detail.meta.vaultId,
                path: detail.meta.path,
                label: detail.meta.title,
                fromLine: 1,
                toLine: Math.max(1, detail.body.split(/\r?\n/).length),
                content: detail.body,
              };
              setRefs((cur) => (cur.some((x) => sameContextRef(x, refInput)) ? cur : [...cur, { ...refInput, id: nextContextRefId() }]));
              void ensureSessionNotesMcp(hostId, info, { onCite: true });
              const src = effectiveNotesSrc() ?? '';
              const linkHost = src ? unmapHost(src, hostId) ?? hostId : hostId;
              void notesCall('notes.links.add', {
                vaultId: detail.meta.vaultId,
                path: detail.meta.path,
                hostId: linkHost,
                sessionId: info.id,
                role: 'ref',
                title: info.title,
                agent: sessionAgentId(info) ?? info.tool,
                tool: info.tool,
              }).catch(() => {});
            } catch (err) {
              errorToast(err);
            }
          })();
        },
      }));
      const fileItems: PopItem[] = (files ?? []).map((f) => ({
        key: f.path,
        label: f.path + (f.isDir ? '/' : ''),
        group: t('files'),
        icon: f.isDir ? 'folder' : 'file',
        apply: () => (f.isDir ? replaceTrigger(`@${f.path}/`, true) : replaceTrigger(`@${f.path} `)),
      }));
      return [...sideItems, ...sessionItems, ...noteItems, ...fileItems];
    }
    const q = slash![1];
    const builtin: PopItem[] = [
      ...(canSideChat
        ? [
            {
              key: 'b-side',
              label: 'side',
              desc: t('sideChatSlashDesc'),
              group: 'Yi Console',
              icon: 'sideChat' as const,
              apply: () => replaceTrigger('/side '),
            },
            {
              key: 'b-btw',
              label: 'btw',
              desc: t('sideChatBtwDesc'),
              group: 'Yi Console',
              icon: 'sideChat' as const,
              apply: () => replaceTrigger('/btw '),
            },
          ]
        : []),
      { key: 'b-model', label: 'model', desc: t('switchModel'), group: 'Yi Console', icon: 'chat', apply: () => (clearSlash(), window.dispatchEvent(new CustomEvent(OPEN_MODEL, { detail: { sessionId: info.id } }))) },
      { key: 'b-mode', label: 'mode', desc: t('permissionModeCurrent', { v: permLabel(info.permissionMode) }), group: 'Yi Console', icon: 'shield', apply: () => (clearSlash(), setPermOpen(true)) },
      ...permModes(info, info.mode, agentsList).map(([id, label, desc]) => ({
        key: `b-mode-${id}`,
        label: `mode ${id}`,
        desc: `${label}${tUtil('colonSep')}${desc}`,
        group: 'Yi Console',
        icon: 'shield' as const,
        apply: () => (clearSlash(), setPermMode(hostId, info, id)),
      })),
      ...(!compact && !isBotMain && caps.slashCommands.supportsBuiltinReview
        ? [{ key: 'b-diff', label: 'diff', desc: t('viewWorkspaceChangesSameAs'), group: 'Yi Console', icon: 'edit' as const, apply: () => (clearSlash(), showChanges(hostId, info.id)) }]
        : []),
      ...(!compact && !isBotMain
        ? [{ key: 'b-changes', label: 'changes', desc: t('viewFilesModifiedInThis'), group: 'Yi Console', icon: 'edit' as const, apply: () => (clearSlash(), showChanges(hostId, info.id)) }]
        : []),
      ...(onExport
        ? [{ key: 'b-export', label: 'export', desc: t('exportAsMarkdown'), group: 'Yi Console', icon: 'copy' as const, apply: () => (clearSlash(), onExport()) }]
        : []),
      ...(onRename
        ? [{ key: 'b-rename', label: 'rename', desc: t('renameSession'), group: 'Yi Console', icon: 'edit' as const, apply: () => (clearSlash(), onRename()) }]
        : []),
      ...(!compact
        ? [
            ...(!isBotMain
              ? [
                  {
                    key: 'b-new',
                    label: 'new',
                    desc: t('newSessionInTheSame'),
                    group: 'Yi Console',
                    icon: 'plus' as const,
                    apply: () => {
                      clearSlash();
                      const aid = sessionAgentId(info);
                      openNewSession({
                        hostId,
                        cwd: info.cwd,
                        tool: aid && !aid.startsWith('acp:') ? aid : info.tool,
                        acpAgentId: info.acpAgentId ?? undefined,
                      });
                    },
                  },
                  { key: 'b-files', label: 'files', desc: t('browseWorkingDirectory'), group: 'Yi Console', icon: 'folder' as const, apply: () => (clearSlash(), navigate({ kind: 'files', hostId, path: info.cwd })) },
                ]
              : []),
            { key: 'b-search', label: 'search', desc: t('searchMessagesAcrossAllSessions'), group: 'Yi Console', icon: 'search' as const, apply: () => (clearSlash(), navigate({ kind: 'search' })) },
          ]
        : []),
    ];
    const insertIdx = Math.max(0, builtin.findIndex((b) => b.key === 'b-model') + 2 + permModes(info, info.mode, agentsList).length);
    if (info.mode !== 'terminal')
      builtin.splice(insertIdx, 0, {
        key: 'b-compact',
        label: 'compact',
        desc: t('compactContextSummarizeEarlierConversation'),
        group: 'Yi Console',
        icon: 'refresh',
        apply: () => (clearSlash(), rpc(hostId, 'session.compact', { sessionId: info.id }).then(() => toast(t('compactingContext')), errorToast)),
      });
    if (info.mode !== 'terminal')
      builtin.splice(insertIdx + 1, 0, {
        key: 'b-clear',
        label: 'clear',
        desc: t('clearConversationDeleteMessagesReset'),
        group: 'Yi Console',
        icon: 'trash',
        apply: () => (clearSlash(), clearSession(hostId, info)),
      });
    if (running) builtin.push({ key: 'b-stop', label: 'stop', desc: t('interruptCurrentTurnEsc'), group: 'Yi Console', icon: 'stop', apply: () => (clearSlash(), onInterrupt()) });
    const snip: PopItem[] = snippets.map((s, i) => ({
      key: `s-${i}`,
      label: s.name,
      desc: s.text.replace(/\s+/g, ' ').slice(0, 80),
      group: t('snippets'),
      icon: 'file',
      apply: () => replaceTrigger(s.text),
    }));
    const consoleDesc = (c: SlashCommand): string | undefined => {
      const known: Record<string, string> = {
        subagent: t('subagentSlashDesc'),
      };
      return known[c.name.toLowerCase()] ?? c.description;
    };
    const consoleRaw = commands.filter(
      (c) => c.kind === 'console' && !builtin.some((b) => b.label.toLowerCase() === c.name.toLowerCase()),
    );
    const consoleCmds: PopItem[] = consoleRaw.map((c) => ({
      key: `c-${c.name}`,
      label: c.name + (c.hint ? ` ${c.hint}` : ''),
      desc: consoleDesc(c),
      searchExtra: c.displayName,
      group: 'Yi Console',
      icon: 'bot' as const,
      apply: () => replaceTrigger(`/${c.name} `),
    }));
    if (consoleCmds.length > 0) {
      const modelIdx = builtin.findIndex((b) => b.key === 'b-model');
      builtin.splice(modelIdx >= 0 ? modelIdx : 0, 0, ...consoleCmds);
    }
    const consoleNames = new Set(consoleRaw.map((c) => c.name.toLowerCase()));
    const nonBuiltin = commands.filter(
      (c) =>
        c.kind !== 'console' &&
        !consoleNames.has(c.name.toLowerCase()) &&
        !builtin.some((b) => b.label.toLowerCase() === c.name.toLowerCase()),
    );
    const toToolItem = (c: SlashCommand, group: string): PopItem => ({
      key: `t-${c.name}`,
      label: c.name + (c.hint ? ` ${c.hint}` : ''),
      desc: c.description,
      searchExtra: c.displayName,
      group,
      icon: 'terminal',
      apply: () => replaceTrigger(`/${c.name} `),
    });
    const tool: PopItem[] = nonBuiltin.filter((c) => c.kind !== 'skill').map((c) => toToolItem(c, t('toolCommands')));
    const skills: PopItem[] = nonBuiltin.filter((c) => c.kind === 'skill').map((c) => toToolItem(c, t('skillsGroup')));
    const all = [...snip, ...builtin, ...tool, ...skills];
    if (!q) return all;
    return all
      .map((it) => ({ it, s: cmdScore(it.label, it.desc ?? '', q, it.searchExtra) }))
      .filter((x) => x.s >= 0)
      .sort((a, b) => b.s - a.s)
      .map((x) => x.it);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [popOpen, trigger, files, noteHits, commands, snippets, info.permissionMode, info.mode, agentsList, running, lang, canSideChat, sideChats, refSessions]);

  useEffect(() => {
    popNavMode.current = 'key';
    setSel(0);
  }, [trigger]);
  const listRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (popNavMode.current !== 'key') return;
    listRef.current?.querySelector('.active')?.scrollIntoView({ block: 'nearest' });
  }, [sel]);

  // ---------- Sending ----------
  /** Apply a text insertion immediately at the current caret (or end), optionally focusing the textarea */
  const applyInsertNow = (s: string, focus = true, padSpace = true) => {
    const cur = getComposerSnapshot(key).text;
    const el = ta.current;
    const useSel = !!el && el.value === cur;
    const { nextText, caret: pos } = computeCaretInsertion(
      cur,
      s,
      useSel ? el.selectionStart : null,
      useSel ? el.selectionEnd : null,
      { padSpace },
    );
    setComposerText(key, nextText);
    if (!focus) return;
    requestAnimationFrame(() => {
      const curEl = ta.current;
      if (!curEl || !curEl.isConnected || curEl.disabled) return;
      curEl.focus();
      curEl.setSelectionRange(pos, pos);
      setCaret(pos);
    });
  };

  /** Synchronously flush any IME-deferred @path fragments into the store before sending */
  const flushPendingImeToStore = (targetKey: string) => {
    if (targetKey !== keyRef.current) return;
    const pending = imeQueue.takePending();
    if (pending?.text) applyInsertNow(pending.text, false);
  };

  /** Insert text at the cursor (padding with a leading space unless `padSpace: false`), deferring while an IME composition is active */
  const insertAtCaret = (s: string, opts?: { focus?: boolean; padSpace?: boolean }) => {
    const focus = opts?.focus !== false;
    const padSpace = opts?.padSpace !== false;
    imeQueue.enqueueOrRun(s, focus, (frag, f) => applyInsertNow(frag, f, padSpace));
  };

  useEffect(
    () =>
      registerActiveComposer(key, {
        insertAtCaret: (s, opts) => insertAtCaret(s, opts),
        focus: () => ta.current?.focus(),
        focusAtEnd: () => {
          requestAnimationFrame(() => {
            const el = ta.current;
            if (!el || !el.isConnected) return;
            el.focus();
            el.setSelectionRange(el.value.length, el.value.length);
            setCaret(el.value.length);
          });
        },
      }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [key],
  );

  const runUploadJob = (from: string, fn: () => Promise<void>) => {
    beginUploadJob(from);
    return fn().finally(() => {
      const runner = endUploadJob(from);
      if (runner) void runner();
    });
  };

  /** Images are sent as images; on local desktop hosts non-image files use their original disk path directly, otherwise saved to uploads/ */
  const attach = (fs: Iterable<File>) => {
    const list = Array.from(fs);
    if (!list.length) return;
    onPrewarm?.();
    const from = key;
    const hId = hostId;
    const sid = info.id;
    const isLocalHost = hostKind === 'local';
    const focusIntent = focusGuard.beginFocusIntent({ activateWindow: true });
    const needsLocalPaths = isLocalHost && !list.every((f) => IMAGE_TYPES.includes(f.type));
    const resolvePromise = needsLocalPaths
      ? resolveDroppedLocalPaths(list, { fromPicker: true })
      : Promise.resolve(null);
    return runUploadJob(from, async () => {
      const resolved = await resolvePromise;
      const plan = planComposerDrop(list, {
        isLocalHost,
        resolved,
        imageTypes: IMAGE_TYPES,
        openInPanel: false,
      });
      await attachNow(from, hId, sid, list, plan.localPaths, { dirHints: plan.dirHints, focusIntent });
    });
  };

  /** Upload one file in chunks and return its path on the host; returns null if cancelled. On cancel or error, delete whatever was already uploaded */
  const uploadFile = async (from: string, hId: string, sid: string, f: File, up: Upload): Promise<string | null> => {
    try {
      return await uploadChunked(
        hId,
        sid,
        f,
        (sent) => updateComposerUpload(from, up.id, sent),
        () => isComposerUploadCancelled(from, up.id),
      );
    } finally {
      removeComposerUpload(from, up.id);
    }
  };

  const cancelUpload = (id: number) => cancelComposerUpload(key, id);

  const attachNow = async (
    from: string,
    hId: string,
    sid: string,
    fs: File[],
    local?: (string | undefined)[],
    opts?: { openInPanel?: boolean; dirHints?: boolean[]; focusIntent?: FocusIntent },
  ) => {
    const refs: string[] = [];
    const opened: string[] = [];
    let attachedImages = 0;
    for (const [i, f] of fs.entries()) {
      // Local file or folder: reference the original path directly, no upload needed
      const at = local?.[i];
      if (at) {
        refs.push(refOf(at));
        if (!opts?.dirHints?.[i]) opened.push(at);
        continue;
      }
      const up = IMAGE_TYPES.includes(f.type) ? null : { id: ++uploadSeq, name: f.name, sent: 0, total: f.size };
      try {
        if (IMAGE_TYPES.includes(f.type)) {
          const a = await readImage(f);
          setComposerImages(from, (cur) => [...cur, a]);
          attachedImages += 1;
          continue;
        }
        if (opts?.dirHints?.[i]) throw new Error(t('isAFolderOrEmpty', { name: f.name }));
        if (f.size > FILE_MAX) throw new Error(t('exceeds50mb', { name: f.name }));
        if (!f.size && !f.type) throw new Error(t('isAFolderOrEmpty', { name: f.name }));
        if (up) addComposerUpload(from, up);
        const path = await uploadFile(from, hId, sid, f, up!);
        if (path) {
          refs.push(refOf(path));
          opened.push(path);
        } else clearWaitSend(from);
      } catch (e) {
        clearWaitSend(from);
        errorToast(e);
      } finally {
        if (up) removeComposerUpload(from, up.id);
      }
    }
    const keepFocus = opts?.focusIntent ? opts.focusIntent.isActive() : true;
    if (refs.length) {
      insertOrAppendComposerText(from, refs.join(''), { focus: keepFocus });
    } else if (attachedImages > 0 && keepFocus) {
      if (opts?.focusIntent) opts.focusIntent.restoreFocus();
      else focusComposer(from);
    }
    if (opts?.openInPanel && opened.length) {
      if (opts.focusIntent?.isActive()) opts.focusIntent.armPanelGuard();
      else if (keyRef.current === from) focusGuard.armPanelGuardIfFocused();
      openFilesInPanel(hId, sid, opened);
    }
  };

  /** Dropping external files onto the composer: attach/@reference as usual, and open non-image files in the file panel */
  const dropFiles = (dt: DataTransfer, dropPoint?: { x: number; y: number }) => {
    const entries = extractDroppedEntries(dt);
    if (!entries.length) return;
    const from = key;
    const hId = hostId;
    const sid = info.id;
    const isLocalHost = hostKind === 'local';
    const openInPanel = !!openDroppedInPanel;
    const fs = entries.map((e) => e.file);
    const hints = entries.map((e) => e.isDirHint);
    const hasNonImage = !fs.every((f) => IMAGE_TYPES.includes(f.type));
    const focusIntent = focusGuard.beginFocusIntent({
      activateWindow: true,
      expectPanelOpen: openInPanel && hasNonImage,
      dropPoint,
    });
    const needsLocalPaths = isLocalHost && hasNonImage;
    const resolvePromise = needsLocalPaths ? resolveDroppedLocalPaths(fs) : Promise.resolve(null);
    return runUploadJob(from, async () => {
      const resolved = await resolvePromise;
      const plan = planComposerDrop(fs, {
        isLocalHost,
        resolved,
        dirHints: hints,
        imageTypes: IMAGE_TYPES,
        openInPanel,
      });
      await attachNow(from, hId, sid, fs, plan.localPaths, {
        openInPanel: plan.shouldOpenInPanel,
        dirHints: plan.dirHints,
        focusIntent,
      });
    });
  };

  /** Attach disk paths picked via Tauri's native `pick_files` sheet on macOS/Linux local sessions. */
  const attachLocalDiskPaths = (paths: string[], focusIntent?: FocusIntent) => {
    if (!paths.length) return;
    onPrewarm?.();
    const from = key;
    const hId = hostId;
    const inlineImages = info.mode !== 'terminal';
    return runUploadJob(from, async () => {
      const refs: string[] = [];
      let attachedImages = 0;
      for (const p of paths) {
        try {
          if (inlineImages && imageMimeForPath(p)) {
            const a = await readLocalImagePath(hId, p);
            setComposerImages(from, (cur) => [...cur, a]);
            attachedImages += 1;
            continue;
          }
          refs.push(refOf(p));
        } catch (e) {
          clearWaitSend(from);
          errorToast(e);
        }
      }
      const keepFocus = focusIntent ? focusIntent.isActive() : true;
      if (refs.length) {
        insertOrAppendComposerText(from, refs.join(''), { focus: keepFocus });
      } else if (attachedImages > 0 && keepFocus) {
        if (focusIntent) focusIntent.restoreFocus();
        else focusComposer(from);
      }
    });
  };

  /** Attach macOS Finder clipboard entries: inline images for image files when supported, `@path` refs for other files and folders. */
  const attachFinderEntries = async (
    from: string,
    hId: string,
    entries: Array<{ path: string; isDir: boolean }>,
    inlineImages: boolean,
  ) => {
    const refs: string[] = [];
    let attachedImages = 0;
    for (const ent of entries) {
      try {
        if (inlineImages && !ent.isDir && imageMimeForPath(ent.path)) {
          const a = await readLocalImagePath(hId, ent.path);
          setComposerImages(from, (cur) => [...cur, a]);
          attachedImages += 1;
          continue;
        }
        refs.push(refOf(ent.path));
      } catch (e) {
        clearWaitSend(from);
        errorToast(e);
      }
    }
    if (refs.length) {
      insertOrAppendComposerText(from, refs.join(''), { focus: true });
    } else if (attachedImages > 0) {
      focusComposer(from);
    }
  };

  /** Pasting files: on macOS local desktop prioritize OS Finder file URLs (avoiding Finder icon PNGs); otherwise reference non-images by path */
  const pasteFiles = (fs: File[], fallbackPlain?: string) => {
    const from = key;
    const hId = hostId;
    const sid = info.id;
    const isLocalHost = hostKind === 'local';
    const inlineImages = info.mode !== 'terminal';
    return runUploadJob(from, async () => {
      if (isLocalHost && isTauri && !isMobilePlatform() && isMacPlatform()) {
        const entries = await readClipboardEntries();
        if (entries.length > 0) {
          await attachFinderEntries(from, hId, entries, inlineImages);
          return;
        }
        if (!fs.length) {
          if (fallbackPlain) insertOrAppendComposerText(from, fallbackPlain, { focus: true, padSpace: false });
          return;
        }
      }
      if (!fs.length) return;
      const others = fs.filter((f) => !IMAGE_TYPES.includes(f.type));
      const paths = isLocalHost ? await localPaths(others) : null;
      const local = fs.map((f) => (paths ? paths[others.indexOf(f)] : undefined));
      await attachNow(from, hId, sid, fs, local);
    });
  };

  const restoreMessageToComposer = (rawText: string, recalledImages?: Array<{ mimeType: string; data: string }>) => {
    const parsed = parseContextMessage(rawText);
    if (parsed.refs.length) {
      const fresh = parsed.refs.map((r) => ({ ...r, id: nextContextRefId() }));
      setRefs((cur) => [...cur, ...fresh.filter((r) => !cur.some((x) => sameContextRef(x, r)))]);
    }
    if (recalledImages?.length) {
      const nextImgs: Attached[] = recalledImages.map((im, i) => ({
        mimeType: im.mimeType,
        data: im.data,
        url: `data:${im.mimeType};base64,${im.data}`,
        name: `image-${i + 1}`,
      }));
      setImgs((cur) => [...cur, ...nextImgs]);
    }
    if (parsed.text) setText((cur) => (cur.trim() ? `${cur}\n${parsed.text}` : parsed.text));
    ta.current?.focus();
  };

  const executeSend = async (
    from: string,
    hId: string,
    sid: string,
    fallbackInfo: SessionInfo,
    transform?: (text: string) => string,
    afterSend?: () => void,
    delivery: SendDelivery = 'auto',
  ) => {
    flushPendingImeToStore(from);
    const curSnap = getComposerSnapshot(from);
    const curInfo = sessionInfo(hId, sid) ?? fallbackInfo;
    const curCaps = agentCapsOf(hId, curInfo);
    const canSide = curInfo.mode === 'structured' && isAiSession(curInfo) && !curInfo.sideChat;
    const trimmed = curSnap.text.trim();
    const curImgs = curSnap.imgs;
    let curRefs = curSnap.refs;
    const sentReeditNonce = curSnap.reedit?.nonce ?? 0;
    if ((!trimmed && curImgs.length === 0 && curRefs.length === 0) || curSnap.sending) return;
    // Typing /clear and pressing Enter (without picking from the menu) also uses Yi Console's clear, not sent to the tool
    if (trimmed === '/clear' && curImgs.length === 0 && curRefs.length === 0 && curInfo.mode !== 'terminal') {
      setComposerText(from, '');
      clearSession(hId, curInfo);
      return;
    }
    // /side [question] or /btw [question]: open a hidden read-only side chat in the right panel without interrupting the main turn
    const sideMatch = canSide && curImgs.length === 0 && curRefs.length === 0 ? /^\/(?:side|btw)(?:\s+([\s\S]*))?$/i.exec(trimmed) : null;
    if (sideMatch) {
      if (!beginSend(from)) return;
      let ok = false;
      try {
        await startSideChat({ hostId: hId, parent: curInfo, prompt: sideMatch[1]?.trim() });
        completeSendSuccess(from, { sentText: trimmed, sentImgs: [], sentRefs: [] });
        ok = true;
      } catch (e) {
        errorToast(e);
      } finally {
        if (!ok) endSend(from);
        focusComposer(from);
      }
      return;
    }
    if (!beginSend(from)) return;
    let ok = false;
    try {
      // Session pills picked a moment ago may still be fetching their digest: wait, then use the filled-in refs
      if (curRefs.some((r) => r.kind === 'session')) {
        await settleSessionRefs(curRefs);
        const ids = new Set(curRefs.map((r) => r.id));
        curRefs = getComposerSnapshot(from).refs.filter((r) => ids.has(r.id));
      }
      if (curRefs.some((r) => r.kind === 'note')) {
        await ensureSessionNotesMcp(hId, curInfo, { onCite: true });
      }
      const transformed = transform ? transform(trimmed) : trimmed;
      let payload = transformed;
      if (curRefs.length > 0) {
        if (curInfo.mode === 'terminal') {
          // Terminal PTY has no chat UI to collapse <yi-context>: save snippets as files and pass @path references
          const atRefs: string[] = [];
          for (const r of curRefs) {
            const ext = r.kind === 'diff' || r.kind === 'review' ? 'diff' : 'txt';
            const name = `${baseName(r.path)}.L${formatLineRange(r.fromLine, r.toLine)}.${ext}`;
            const body = r.kind === 'review' && r.comment ? `# Review comment: ${r.comment}\n\n${r.content}` : r.content;
            const up = await rpc<{ path: string }>(hId, 'session.attachFile', { sessionId: sid, name, data: toB64Str(body) });
            atRefs.push(refOf(up.path));
          }
          payload = `${transformed ? transformed + ' ' : ''}${atRefs.join('')}`.trim();
        } else {
          payload = serializeContextMessage(transformed, curRefs);
        }
      }
      const sendArgs = {
        sessionId: sid,
        text: payload,
        images: curImgs.map((i) => ({ mimeType: i.mimeType, data: i.data })),
        // Referenced sessions: the daemon grants yi_session read access when this message is delivered
        readSessions: sessionRefIds(curRefs),
        // Running turns default to safe Queue; explicit Cmd/Ctrl+Enter passes Steer
        queue: true,
        delivery,
      };
      // Direct owner messages in an active Bot chat go through `bots.send` so pending notes/memories/SOP updates
      // ride along; fall back to `session.send` when the Bot engine is offline or runs an older version.
      // Context-resetting commands (`/compact`, `/clear`) still route through `bots.send` so the Bot engine keeps the
      // slash at byte 0 via `bypass_bot_sync` and resets sync baselines (`soul_sha`/`memory_sha`/*_due).
      // Other slash commands skip `bots.send` (for Codex, only built-in control commands skip while `/<skill>` carries
      // sync blocks cleanly; non-Codex tools keep leading `/` at byte 0 by deferring sync blocks to the next message).
      const firstTok = trimmed.split(/\s+/, 1)[0] ?? '';
      const isContextResetSlash = firstTok === '/compact' || firstTok === '/clear';
      const isSlash = !curCaps.slashCommands.skillAtZero
        ? /^\/(?:compact|review|init)$/.test(firstTok)
        : trimmed.startsWith('/');
      const isBotChat =
        curInfo.bot?.role === 'bot' &&
        !!curInfo.bot.botId &&
        curInfo.mode !== 'terminal' &&
        (!isSlash || isContextResetSlash);
      let sentViaBot = false;
      if (isBotChat && curInfo.bot?.botId) {
        try {
          await botCall('bots.send', { id: curInfo.bot.botId, ...sendArgs }, hId);
          sentViaBot = true;
        } catch (e) {
          const fallbackable = isUnknownMethod(e) || isDisconnectedOrTimeout(e);
          if (!fallbackable) {
            throw e;
          }
        }
      }
      if (!sentViaBot) {
        await rpc(hId, 'session.send', sendArgs);
      }
      afterSend?.();
      noteOwnerMessage(hId, curInfo);
      completeSendSuccess(from, { sentText: trimmed, sentImgs: curImgs, sentRefs: curRefs, reeditNonce: sentReeditNonce });
      closeReeditToast(from);
      ok = true;
    } catch (e) {
      errorToast(e);
    } finally {
      if (!ok) endSend(from);
      focusComposer(from);
    }
  };

  const send = (delivery?: SendDelivery) => {
    const from = key;
    const hId = hostId;
    const sid = info.id;
    const fallbackInfo = info;
    const transform = transformSend;
    const afterSend = onAfterSend;
    const resolvedDelivery: SendDelivery = delivery ?? (busy ? 'queue' : 'auto');
    histIdxRef.current = -1;
    histDraftRef.current = '';
    lastPasteUndoRef.current = null;
    flushPendingImeToStore(from);
    const cur = getComposerSnapshot(from);
    if ((cur.reedit?.loadingImages ?? 0) > 0) return;
    // Files still uploading: spin for now; once done (and the references are in the input box) endUploadJob runs executeSend
    if (cur.pendingUploads > 0) {
      armWaitSend(from, () => {
        void executeSend(from, hId, sid, fallbackInfo, transform, afterSend, resolvedDelivery);
      });
      return;
    }
    return executeSend(from, hId, sid, fallbackInfo, transform, afterSend, resolvedDelivery);
  };

  const steerFirstQueued = async () => {
    const first = queued.find((q) => q.origin !== SCHEDULE_ORIGIN);
    if (!first) return;
    try {
      await rpc(hostId, 'session.queue', { sessionId: info.id, id: first.id, action: 'steer' });
    } catch (e) {
      errorToast(e);
    }
  };

  /** Recall a queued message into the input box (↑ in an empty input box) */
  const recallQueued = async (id: string) => {
    try {
      const r = await rpc<{ text: string; images?: Array<{ mimeType: string; data: string }> }>(hostId, 'session.queue', {
        sessionId: info.id,
        id,
        action: 'remove',
      });
      restoreMessageToComposer(r.text, r.images);
    } catch (e) {
      errorToast(e);
    }
  };

  const cyclePerm = () => {
    setPermMode(hostId, info, nextPerm(sessionAgentId(info) ?? info.tool, info.mode, info.permissionMode, agentsList));
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
    // WebKit can end composition before its confirming keydown; keyCode 229 still identifies the IME key.
    if (e.nativeEvent.isComposing || e.nativeEvent.keyCode === 229) return;
    if (popOpen && items.length > 0) {
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        popNavMode.current = 'key';
        setSel((sel + 1) % items.length);
        return;
      }
      if (e.key === 'ArrowUp') {
        e.preventDefault();
        popNavMode.current = 'key';
        setSel((sel - 1 + items.length) % items.length);
        return;
      }
      if (e.key === 'Enter' || e.key === 'Tab') {
        e.preventDefault();
        items[sel]?.apply();
        return;
      }
    }
    if (popOpen && e.key === 'Escape') {
      e.preventDefault();
      setDismissed(trigger);
      return;
    }
    if (e.key === 'Escape' && running) {
      e.preventDefault();
      onInterrupt();
      return;
    }
    if (e.key === 'Tab' && e.shiftKey) {
      e.preventDefault();
      cyclePerm();
      return;
    }
    // Cmd/Ctrl+Z right after a large paste auto-collapsed into a pill: undo collapse back to plain text
    if ((e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === 'z' && lastPasteUndoRef.current) {
      const undo = lastPasteUndoRef.current;
      if (Date.now() - undo.at < 30_000 && refs.some((r) => r.id === undo.refId)) {
        e.preventDefault();
        lastPasteUndoRef.current = null;
        setRefs((l) => l.filter((x) => x.id !== undo.refId));
        insertAtCaret(undo.pasted);
        return;
      }
      lastPasteUndoRef.current = null;
    }
    // ↑ in an empty input box: recall last queued message, else browse prior sent prompts
    if (e.key === 'ArrowUp' && (!text || histIdxRef.current >= 0)) {
      const el = ta.current;
      const atStart = !el || (el.selectionStart === 0 && el.selectionEnd === 0);
      const lastRecallable =
        !text && histIdxRef.current < 0
          ? [...queued].reverse().find((q) => q.origin !== SCHEDULE_ORIGIN)
          : undefined;
      if (lastRecallable) {
        e.preventDefault();
        recallQueued(lastRecallable.id);
        return;
      }
      if (atStart || histIdxRef.current >= 0) {
        const hist = (peekSession(key)?.userMessages ?? [])
          .filter((m) => m.origin !== 'bot-engine' && m.origin !== SCHEDULE_ORIGIN)
          .map((m) => parseContextMessage(m.text).text.trim())
          .filter(Boolean);
        if (hist.length > 0) {
          e.preventDefault();
          if (histIdxRef.current < 0) {
            histDraftRef.current = text;
            histIdxRef.current = hist.length - 1;
          } else if (histIdxRef.current > 0) {
            histIdxRef.current -= 1;
          }
          const next = hist[histIdxRef.current] ?? '';
          setText(next);
          requestAnimationFrame(() => {
            ta.current?.setSelectionRange(next.length, next.length);
            setCaret(next.length);
          });
          return;
        }
      }
    }
    if (e.key === 'ArrowDown' && histIdxRef.current >= 0) {
      const hist = (peekSession(key)?.userMessages ?? [])
        .filter((m) => m.origin !== 'bot-engine' && m.origin !== SCHEDULE_ORIGIN)
        .map((m) => parseContextMessage(m.text).text.trim())
        .filter(Boolean);
      e.preventDefault();
      if (histIdxRef.current < hist.length - 1) {
        histIdxRef.current += 1;
        const next = hist[histIdxRef.current] ?? '';
        setText(next);
        requestAnimationFrame(() => {
          ta.current?.setSelectionRange(next.length, next.length);
          setCaret(next.length);
        });
      } else {
        histIdxRef.current = -1;
        const restore = histDraftRef.current;
        histDraftRef.current = '';
        setText(restore);
      }
      return;
    }
    // Cmd/Ctrl+Enter while running: explicit mid-turn Steer (or steer queue #1 if input is empty)
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey) && !e.shiftKey && !isMobile()) {
      e.preventDefault();
      if (busy && canSteer) {
        if (hasText) {
          void send('steer');
        } else if (queued.some((q) => q.origin !== SCHEDULE_ORIGIN)) {
          void steerFirstQueued();
        }
      } else {
        void send('auto');
      }
      return;
    }
    if (e.key === 'Enter' && !e.shiftKey && !isMobile()) {
      e.preventDefault();
      void send(busy ? 'queue' : 'auto');
    }
  };

  // On mobile, grow with the actual number of laid-out lines (including wrapped long lines), up to 6 lines and at most 35% of the visible height (less when the IME is open); beyond that, scroll inside the box
  const [mobH, setMobH] = useState(0);
  useLayoutEffect(() => {
    const el = ta.current;
    if (!el || !isMobile()) return;
    const prev = el.style.height;
    el.style.height = '0px';
    const need = el.scrollHeight;
    el.style.height = prev;
    const max = Math.max(28, Math.min(6 * 24 + 4, Math.round(window.innerHeight * 0.35)));
    setMobH(Math.min(Math.max(28, need), max));
  }, [text]);
  const blurTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(
    () => () => {
      if (blurTimerRef.current) clearTimeout(blurTimerRef.current);
    },
    [],
  );

  const syncCaret = () => setCaret(ta.current?.selectionStart ?? 0);
  const hasText = !!text.trim() || imgs.length > 0 || refs.length > 0;
  const loadingReeditImages = (reedit?.loadingImages ?? 0) > 0;

  return (
    <>
      <div className="composer-sheets">
        {sheets}
        <QueueList
          hostId={hostId}
          info={info}
          onRecall={restoreMessageToComposer}
        />
      </div>
      <div
        className={`composer ${drag ? 'drag' : ''}`}
        onDragOver={(e) => {
          if (e.dataTransfer.types.includes('Files') || e.dataTransfer.types.includes(DRAG_REF)) {
            e.preventDefault();
            e.dataTransfer.dropEffect = 'copy';
            if (connected) setDrag(true);
          }
        }}
        onDragLeave={(e) => {
          if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDrag(false);
        }}
        onDrop={(e) => {
          const ref = e.dataTransfer.getData(DRAG_REF);
          const hasFiles = e.dataTransfer.types.includes('Files') || e.dataTransfer.files.length > 0;
          if (!ref && !hasFiles) return;
          e.preventDefault();
          setDrag(false);
          if (!connected) return;
          onPrewarm?.();
          // Dragged in from the file panel: insert @relative-path
          if (ref) {
            focusGuard.beginFocusIntent({ activateWindow: false });
            window.dispatchEvent(new CustomEvent(INSERT_COMPOSER, { detail: { sessionId: info.id, text: ref } }));
            return;
          }
          void dropFiles(e.dataTransfer, { x: e.clientX, y: e.clientY });
        }}
      >
        {popOpen && (items.length > 0 || (at && files === null)) && (
          <div className="pop" ref={listRef}>
            {at && files === null && <div className="muted small pad-x">{t('searching')}</div>}
            {items.slice(0, 80).map((it, i) => (
              <div key={it.key}>
                {(i === 0 || items[i - 1].group !== it.group) && <div className="pop-group">{it.group}</div>}
                <button
                  className={`pop-item ${i === sel ? 'active' : ''}`}
                  onMouseMove={() => {
                    if (sel !== i) {
                      popNavMode.current = 'mouse';
                      setSel(i);
                    }
                  }}
                  onMouseDown={(e) => {
                    e.preventDefault();
                    it.apply();
                  }}
                >
                  <Icon name={it.icon} size={14} />
                  <span className={`pop-label ${at ? 'mono' : ''}`}>{at ? it.label : `/${it.label}`}</span>
                  {it.desc && <span className="pop-desc truncate">{it.desc}</span>}
                </button>
              </div>
            ))}
          </div>
        )}
        {popOpen && at && files?.length === 0 && items.length === 0 && <div className="pop muted small pad-x">{t('noMatchingFiles')}</div>}
        {uploads.length > 0 && (
          <div className="upload-row" aria-live="polite">
            {uploads.map((u) => (
              <span key={u.id} className="upload-chip" title={u.name}>
                <span className="spinner mini" />
                <span className="truncate">{t('uploading', { name: u.name })}</span>
                {u.total > CHUNK && <span className="upload-pct">{Math.floor((u.sent / u.total) * 100)}%</span>}
                <button className="upload-x" title={t('cancelUpload')} aria-label={t('cancelUpload')} onClick={() => cancelUpload(u.id)}>
                  <Icon name="x" size={12} />
                </button>
              </span>
            ))}
          </div>
        )}
        {imgs.length > 0 && (
          <div className="attach-row">
            {imgs.map((im, i) => (
              <div key={i} className="attach" title={t('doubleClickToZoom', { name: im.name })}>
                <img
                  src={im.url}
                  alt=""
                  onDoubleClick={() => openImage(im.url, { hostId, sessionId: info.id })}
                  onContextMenu={(e) => imageMenu(e, im.url, { target: { hostId, sessionId: info.id } })}
                />
                <button className="attach-x" title={t('remove')} onClick={() => setImgs((cur) => cur.filter((x) => x !== im))}>
                  <Icon name="x" size={12} />
                </button>
              </div>
            ))}
          </div>
        )}
        <ContextRefBar
          refs={refs}
          hostId={hostId}
          sessionId={info.id}
          cwd={info.cwd}
          sending={sending}
          onRemove={(id) => {
            const removed = refs.find((x) => x.id === id);
            setRefs((l) => l.filter((x) => x.id !== id));
            if (removed?.kind === 'review') unadoptFindingByRef(hostId, removed);
          }}
          onEditReview={async (r) => {
            const next = (
              await askText({
                title: t('editReviewComment'),
                label: `${r.path}:${formatLineRange(r.fromLine, r.toLine)}`,
                value: r.comment ?? '',
                placeholder: t('reviewCommentPlaceholder'),
              })
            )?.trim();
            if (next) setRefs((l) => l.map((x) => (x.id === r.id ? { ...x, comment: next } : x)));
          }}
          onExpandPaste={(r) => {
            setRefs((l) => l.filter((x) => x.id !== r.id));
            insertAtCaret(r.content);
          }}
          onSendReviews={() => void send()}
          onClearReviews={() => {
            for (const r of refs) {
              if (r.kind === 'review') unadoptFindingByRef(hostId, r);
            }
            setRefs((l) => l.filter((x) => x.kind !== 'review'));
          }}
        />
        {topSlot}
        <div className="composer-row">
          <textarea
            ref={ta}
            value={text}
            rows={1}
            placeholder={
              !connected
                ? t('hostNotConnected')
                : busy
                  ? canSteer
                    ? t('runningQueueSteerPh', { mod: /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘' : 'Ctrl' })
                    : t('typeAMessageToQueue')
                  : placeholder
                    ? placeholder
                    : info.status === 'exited' || info.status === 'error'
                      ? t('sessionExitedSendAMessage')
                      : isMobile()
                        ? t('messageCommandsFiles')
                        : t('typeAMessageEnterTo', { key: fmtShortcut('K', { mod: true }) })
            }
            disabled={!connected}
            onChange={(e) => {
              histIdxRef.current = -1;
              setText(e.target.value);
              setCaret(e.target.selectionStart ?? e.target.value.length);
              onPrewarm?.();
            }}
            onSelect={syncCaret}
            onClick={syncCaret}
            onCompositionStart={() => imeQueue.onCompositionStart()}
            onCompositionEnd={() => imeQueue.onCompositionEnd((combined, focus) => applyInsertNow(combined, focus))}
            onBlur={() => {
              imeQueue.onBlur((combined, focus) => applyInsertNow(combined, focus));
              if (blurTimerRef.current) clearTimeout(blurTimerRef.current);
              blurTimerRef.current = setTimeout(() => {
                blurTimerRef.current = null;
                if (document.activeElement !== ta.current) setDismissed(trigger);
              }, 150);
            }}
            onFocus={() => {
              if (blurTimerRef.current) {
                clearTimeout(blurTimerRef.current);
                blurTimerRef.current = null;
              }
              imeQueue.onFocus?.();
              setDismissed('');
            }}
            onPaste={(e) => {
              // Files copied in the system (Ctrl+C in Explorer / Cmd+C in Finder) and screenshots
              const fs = Array.from(e.clipboardData.files);
              const types = Array.from(e.clipboardData.types ?? []);
              const plain = e.clipboardData.getData('text/plain');
              const isMacLocalDesktop = hostKind === 'local' && isTauri && !isMobilePlatform() && isMacPlatform();
              if (fs.length || (isMacLocalDesktop && types.includes('Files'))) {
                e.preventDefault();
                onPrewarm?.();
                void pasteFiles(fs, plain);
                return;
              }
              // Files copied from the file panel: paste as an @reference
              const copied = getCopiedRef();
              if (copied && plain === copied.plain) {
                e.preventDefault();
                onPrewarm?.();
                insertAtCaret(copied.ref);
                return;
              }
              // macOS Finder fallback when WKWebView omits 'Files' from types and exposes only bare filename(s) in text/plain
              if (isMacLocalDesktop && plain && looksLikeFinderFilenamePaste(plain)) {
                e.preventDefault();
                onPrewarm?.();
                const from = key;
                const hId = hostId;
                const inlineImages = info.mode !== 'terminal';
                void runUploadJob(from, async () => {
                  const entries = await readClipboardEntries();
                  const matched = matchClipboardEntriesToPlainNames(plain, entries);
                  if (matched?.length) {
                    await attachFinderEntries(from, hId, matched, inlineImages);
                  } else {
                    insertOrAppendComposerText(from, plain, { focus: true, padSpace: false });
                  }
                });
                return;
              }
              // Auto-collapse large multi-line / long pasted text (>=15 lines or >=1200 chars) into a compact paste pill
              if (plain && info.mode !== 'terminal') {
                const lines = plain.split(/\r?\n/);
                const trimmedPlain = plain.trim();
                const isSingleUrl = lines.length === 1 && /^https?:\/\/\S+$/i.test(trimmedPlain);
                if (!isSingleUrl && (lines.length >= 15 || plain.length >= 1200)) {
                  e.preventDefault();
                  onPrewarm?.();
                  const refId = nextContextRefId();
                  const pasteRef: ContextRef = {
                    id: refId,
                    kind: 'paste',
                    path: 'paste.txt',
                    label: t('pasteRefBadge'),
                    fromLine: 1,
                    toLine: lines.length,
                    content: plain,
                  };
                  setRefs((cur) => [...cur, pasteRef]);
                  lastPasteUndoRef.current = { refId, pasted: plain, at: Date.now() };
                }
              }
            }}
            onKeyDown={onKeyDown}
            style={{ height: isMobile() && mobH ? mobH : Math.min(200, 18 + text.split('\n').length * 22) }}
          />
        </div>
        <div className="composer-tools">
          <button
            className="icon-btn add-btn"
            title={t('attachImagesOrFilesOr')}
            disabled={!connected}
            onClick={(e) => {
              if (!isMobile()) {
                if (shouldUseNativeFilePicker(hostKind === 'local')) {
                  const focusIntent = focusGuard.beginFocusIntent({ activateWindow: true });
                  void pickNativeLocalFiles(false).then((paths) => {
                    if (paths.length) void attachLocalDiskPaths(paths, focusIntent);
                  });
                  return;
                }
                return fileInput.current?.click();
              }
              const r = e.currentTarget.getBoundingClientRect();
              openMenu({ clientX: r.left, clientY: r.top - 96 }, [
                { label: t('photoLibrary'), icon: 'image', run: () => imageInput.current?.click() },
                { label: t('file'), icon: 'file', run: () => fileInput.current?.click() },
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
              if (e.target.files) attach(Array.from(e.target.files));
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
              if (e.target.files) attach(Array.from(e.target.files));
              e.target.value = '';
            }}
          />
          <PermPicker
            tool={sessionAgentId(info) ?? info.tool}
            agents={agentsList}
            mode={info.mode}
            value={info.permissionMode}
            onChange={(m) => setPermMode(hostId, info, m)}
            open={permOpen}
            setOpen={setPermOpen}
          />
          <button
            className="tool-chip"
            title={t('slashCommandsSnippets')}
            onClick={() => {
              setText('/' + text.replace(/^\//, ''));
              setCaret(1);
              setDismissed('');
              requestAnimationFrame(() => {
                ta.current?.focus();
                ta.current?.setSelectionRange(1, 1);
              });
            }}
          >
            /
          </button>
          <button
            className="tool-chip"
            title={t('referenceFile')}
            onClick={() => {
              const pos = ta.current?.selectionStart ?? text.length;
              const pre = text.slice(0, pos);
              const ins = pre && !/\s$/.test(pre) ? ' @' : '@';
              setText(pre + ins + text.slice(pos));
              const np = pos + ins.length;
              setCaret(np);
              setDismissed('');
              requestAnimationFrame(() => {
                ta.current?.focus();
                ta.current?.setSelectionRange(np, np);
              });
            }}
          >
            @
          </button>
          {desktopControls}
          <span className="composer-spacer" />
          <ModelPicker hostId={hostId} info={info} />
          {running && !hasText && !sending && !waitSend ? (
            <button className="send-btn stop" onClick={onInterrupt} title={t('stopEsc')}>
              <Icon name="stop" size={16} />
            </button>
          ) : busy && hasText && !sending && !waitSend && !loadingReeditImages ? (
            <div className="send-split">
              {canSteer && !isMobile() && (
                <button
                  type="button"
                  className="btn small steer-btn"
                  disabled={!connected}
                  onClick={() => void send('steer')}
                  title={t('steerMidTurnHint')}
                >
                  <Icon name="bolt" size={13} />
                  <span>{t('steerAction')}</span>
                  <kbd className="send-kbd">{/Mac|iPhone|iPad/.test(navigator.platform) ? '⌘↵' : 'Ctrl↵'}</kbd>
                </button>
              )}
              <button
                type="button"
                className="btn primary small queue-action-btn"
                disabled={!connected}
                onClick={() => {
                  if (longPressFiredRef.current) {
                    longPressFiredRef.current = false;
                    return;
                  }
                  void send('queue');
                }}
                onTouchStart={(e) => {
                  if (!isMobile() || !canSteer) return;
                  longPressFiredRef.current = false;
                  const touch = e.touches[0];
                  const cx = touch?.clientX ?? 200;
                  const cy = touch?.clientY ?? 300;
                  if (longPressTimerRef.current) clearTimeout(longPressTimerRef.current);
                  longPressTimerRef.current = setTimeout(() => {
                    longPressFiredRef.current = true;
                    openMenu({ clientX: cx, clientY: cy - 88 }, [
                      { label: t('queueAction'), icon: 'history', run: () => void send('queue') },
                      { label: t('steerAction'), icon: 'bolt', run: () => void send('steer') },
                    ]);
                  }, 320);
                }}
                onTouchEnd={() => {
                  if (longPressTimerRef.current) {
                    clearTimeout(longPressTimerRef.current);
                    longPressTimerRef.current = null;
                  }
                }}
                onTouchCancel={() => {
                  if (longPressTimerRef.current) {
                    clearTimeout(longPressTimerRef.current);
                    longPressTimerRef.current = null;
                  }
                }}
                title={t('queueSendAfterCurrentTurn')}
              >
                <span>{t('queueAction')}</span>
                {!isMobile() && <kbd className="send-kbd">↵</kbd>}
              </button>
            </div>
          ) : (
            <button
              className={`send-btn ${busy && !steer ? 'queue-send' : ''} ${sending || waitSend || loadingReeditImages ? 'loading' : ''}`}
              disabled={(!hasText && !uploads.length) || sending || waitSend || loadingReeditImages || !connected}
              onClick={() => void send(busy ? 'queue' : 'auto')}
              title={
                loadingReeditImages
                  ? t('waitingForReeditImages')
                  : waitSend
                    ? t('willSendAfterTheUpload')
                    : sending
                      ? t('sending')
                      : busy
                        ? t('queueSendAfterCurrentTurn')
                        : t('send')
              }
            >
              {sending || waitSend || loadingReeditImages ? <span className="spinner send-spin" /> : <Icon name={busy ? 'history' : 'arrowUp'} size={18} />}
            </button>
          )}
        </div>
      </div>
    </>
  );
}
