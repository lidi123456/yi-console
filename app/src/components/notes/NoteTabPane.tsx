// Right-side Note / Notebook Tab Pane rendered inside SessionView's unified FilePanel for `note:` virtual tabs.
// Supports live sync on vault updates, full Markdown editing (Live / Read / Source) via NoteEditor,
// full Jupyter Notebook (.ipynb) viewing & editing via NotebookView, staged PendingWrite & confirm-mode
// approval/diff flows (including conflict resolution), anchor scrolling (Markdown headings & notebook
// `cell-N` / cell IDs / headings), trash / rename / offline recovery, Quote to Chat, and 1-click "Open in Notes".

import { Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { addContextRefToChat, extractNoteImageRefs } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import {
  effectiveNotesSrc,
  ensureSessionNotesMcp,
  invalidateNoteAsset,
  loadNoteAssetUrl,
  notesCall,
  refreshNotesBootstrap,
  unmapHost,
  useNotesState,
  type AssetStreamInfo,
  type NoteDetail,
  type NoteMeta,
  type NoteSessionLink,
  type NotesListResult,
  type OutlineHeading,
  type PendingWrite,
} from '../../notes';
import { noteTabLabel, noteTabPath, parseNoteTab } from '../../noteTabPath';
import { isConflict, RPC_ERR, rpcErrorCode, rpcErrorDetail, rpcErrorMessage } from '../../rpcError';
import { errorToast, getState, navigate, openFileInPanel, toast } from '../../store';
import { Icon } from '../Icon';
import { openImage } from '../Lightbox';
import { askChoice } from '../Overlay';
import type { NotebookViewHandle, NotebookViewMode } from '../notebook/NotebookView';
import type { CanvasViewMode } from '../canvas/CanvasView';
import type { HtmlArtifactMode } from './HtmlArtifactView';
import {
  extractNotebookOutline,
  notebookToMarkdown,
  parseNotebook,
  type NotebookDocument,
  type NotebookOutputRef,
} from '../notebook/nbModel';
import type { NoteEditorMode, NoteSelectionContext } from './NoteEditor';
import {
  applySingleDiffHunk,
  computeNoteDiff,
  rejectSingleDiffHunk,
  splitFrontmatter,
} from './noteDiff';
import { isPdfVirtualTab, isTrashNotePath, makePdfTabPath } from './noteWorkspace';
import {
  parseWikilinkTarget,
  resolveNoteAnchorLine,
  resolveNoteMetaByTarget,
  type NoteJumpRequest,
} from './noteLinks';
import { capHtmlContextText } from './noteCopilotContext';

const NotebookView = lazy(() => import('../notebook/NotebookView').then((m) => ({ default: m.NotebookView })));
const HtmlArtifactView = lazy(() => import('./HtmlArtifactView').then((m) => ({ default: m.HtmlArtifactView })));
const CanvasView = lazy(() => import('../canvas/CanvasView').then((m) => ({ default: m.CanvasView })));
const NoteEditor = lazy(() => import('./NoteEditor').then((m) => ({ default: m.NoteEditor })));

const t = getT('notes');
const tNb = getT('notebook');
const tFp = getT('filePanel');
const tErr = getT('errors');

export interface NoteTabPaneProps {
  hostId: string;
  sessionId: string;
  tabPath: string;
  anchor?: string | null;
  anchorSeq?: number;
  fullscreen?: boolean;
  hidePanelActions?: boolean;
  onFullscreen?: () => void;
  onClose?: () => void;
  onRenamed?: (oldTabPath: string, nextTabPath: string) => void;
  onTitleChange?: (title: string) => void;
}

type NoteDetailResponse = NoteDetail & { pendingCreate?: PendingWrite };

type NotFoundState =
  | { kind: 'trashed'; meta: NoteMeta }
  | { kind: 'missing' };

interface LinkedNoteItem {
  link: NoteSessionLink;
  note: NoteMeta | null;
}

function isNotebookPath(path: string): boolean {
  return /\.ipynb$/i.test(path.trim());
}

function isHtmlPath(path: string): boolean {
  return /\.html?$/i.test(path.trim());
}

function isCanvasPath(path: string): boolean {
  return /\.canvas$/i.test(path.trim());
}

function isNotFoundError(e: unknown): boolean {
  const key = rpcErrorDetail(e)?.key;
  if (key) return key === 'notes.notFound';
  const code = rpcErrorCode(e);
  if (code !== undefined) return code === RPC_ERR.NOT_FOUND;
  return /not found|does not exist/i.test(rpcErrorMessage(e));
}

function isNotesConflictError(e: unknown): boolean {
  return isConflict(e) || rpcErrorDetail(e)?.key === 'notes.conflict';
}

function pendingOverrideKey(pw: PendingWrite): string {
  return `${pw.pendingId}:${pw.createdAt}`;
}

function stripLeadingHash(anchor: string | null | undefined): string {
  return anchor?.trim().replace(/^#/, '').trim() ?? '';
}

function normalizeHeadingAnchor(raw: string): string {
  return raw
    .replace(/^#+\s*/, '')
    .trim()
    .toLowerCase()
    .replace(/[\s_-]+/g, ' ');
}

function resolveMarkdownAnchorLine(
  anchor: string | null | undefined,
  outline: readonly OutlineHeading[],
): number | null {
  const raw = stripLeadingHash(anchor);
  if (!raw) return null;
  const lineMatch = /^(?:L|line-)(\d+)$/i.exec(raw);
  if (lineMatch) {
    const ln = Number(lineMatch[1]);
    return Number.isInteger(ln) && ln > 0 ? ln : null;
  }
  const norm = normalizeHeadingAnchor(raw);
  if (!norm) return null;
  const exact = outline.find((h) => normalizeHeadingAnchor(h.text) === norm);
  if (exact) return exact.line;
  const partial = outline.find((h) => normalizeHeadingAnchor(h.text).includes(norm));
  if (partial) return partial.line;
  return null;
}

function resolveNotebookAnchorCellIndex(
  anchor: string | null | undefined,
  doc: NotebookDocument | null,
): number | null {
  const raw = stripLeadingHash(anchor);
  if (!raw || !doc || doc.cells.length === 0) return null;
  const byId = doc.cells.findIndex((c) => c.id === raw);
  if (byId >= 0) return byId;
  const cellMatch = /^cell-(\d+)$/i.exec(raw);
  if (cellMatch) {
    const n = Number(cellMatch[1]);
    if (Number.isInteger(n) && n >= 0 && n < doc.cells.length) return n;
    if (Number.isInteger(n) && n === doc.cells.length) return doc.cells.length - 1;
    return null;
  }
  const outline = extractNotebookOutline(doc);
  const norm = normalizeHeadingAnchor(raw);
  if (!norm) return null;
  const exact = outline.find((h) => normalizeHeadingAnchor(h.text) === norm);
  if (exact) return exact.cellIndex;
  const partial = outline.find((h) => normalizeHeadingAnchor(h.text).includes(norm));
  if (partial) return partial.cellIndex;
  return null;
}

function formatArtifactBadge(raw: string | undefined): string | null {
  const clean = raw?.trim();
  if (!clean) return null;
  return clean
    .split(/[_-\s]+/)
    .filter(Boolean)
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1).toLowerCase())
    .join(' ');
}

function pickMostRecent(list: readonly NoteMeta[]): NoteMeta | undefined {
  if (list.length === 0) return undefined;
  return [...list].sort((a, b) => b.updatedAt - a.updatedAt)[0];
}

function findTrashedNoteMatch(
  trashNotes: readonly NoteMeta[],
  notePath: string,
  trashedLinkPaths: ReadonlySet<string>,
): NoteMeta | undefined {
  if (trashNotes.length === 0) return undefined;

  // 1. Exact path from a session link that was renamed into `.trash/...` on delete
  if (trashedLinkPaths.size > 0) {
    const byLink = trashNotes.find((n) => trashedLinkPaths.has(n.path.replace(/\\/g, '/').toLowerCase()));
    if (byLink) return byLink;
  }

  const normTarget = notePath.replace(/\\/g, '/').toLowerCase();
  const strippedTarget = normTarget.startsWith('.trash/')
    ? normTarget.slice('.trash/'.length)
    : normTarget;
  const ext = isNotebookPath(strippedTarget)
    ? '.ipynb'
    : /\.htm$/i.test(strippedTarget)
      ? '.htm'
      : /\.html$/i.test(strippedTarget)
        ? '.html'
        : '.md';
  const stemRel = strippedTarget.replace(/\.(md|ipynb|html|htm)$/i, '');
  const targetBase = strippedTarget.split('/').pop() ?? strippedTarget;
  const targetBaseStem = targetBase.replace(/\.(md|ipynb|html|htm)$/i, '');

  // 2. Exact `.trash/<relPath>` match
  const exact = trashNotes.find((n) => {
    const np = n.path.replace(/\\/g, '/').toLowerCase();
    return np === normTarget || np === `.trash/${strippedTarget}`;
  });
  if (exact) return exact;

  // 3. Duplicate-trashed timestamped path: `.trash/<stemRel>-<YYYYMMDDHHMMSS>-<uuid4>.<ext>`
  const timestampedPrefix = `.trash/${stemRel}-`;
  const byStemPrefix = pickMostRecent(
    trashNotes.filter((n) => {
      const np = n.path.replace(/\\/g, '/').toLowerCase();
      return np.startsWith(timestampedPrefix) && np.endsWith(ext);
    }),
  );
  if (byStemPrefix) return byStemPrefix;

  // 4. Basename or timestamped basename match anywhere in `.trash/`
  return pickMostRecent(
    trashNotes.filter((n) => {
      const np = n.path.replace(/\\/g, '/').toLowerCase();
      const stripped = np.startsWith('.trash/') ? np.slice('.trash/'.length) : np;
      const base = stripped.split('/').pop() ?? stripped;
      return (
        stripped === strippedTarget ||
        base === targetBase ||
        (base.startsWith(`${targetBaseStem}-`) && base.endsWith(ext))
      );
    }),
  );
}

export function NoteTabPane({
  hostId,
  sessionId,
  tabPath,
  anchor = null,
  anchorSeq = 0,
  fullscreen = false,
  hidePanelActions = false,
  onFullscreen,
  onClose,
  onRenamed,
  onTitleChange,
}: NoteTabPaneProps) {
  useLang();
  const version = useNotesState((s) => s.version);
  const bootstrap = useNotesState((s) => s.bootstrap);
  const assetRev = useNotesState((s) => s.assetRev);

  const parsed = useMemo(() => parseNoteTab(tabPath), [tabPath]);
  const vaultId = parsed?.vaultId ?? '';
  const notePath = parsed?.path ?? '';

  const src = effectiveNotesSrc();
  const srcStr = src ?? '';
  const desktopHost = srcStr ? unmapHost(srcStr, hostId) ?? hostId : hostId;
  const isOffline = !bootstrap || src === null;

  const [detail, setDetail] = useState<NoteDetail | null>(null);
  const [pendingCreate, setPendingCreate] = useState<PendingWrite | null>(null);
  const [pendingWrite, setPendingWrite] = useState<PendingWrite | null>(null);
  const [pendingOverrides, setPendingOverrides] = useState<Record<string, string>>({});
  const [resolvingPending, setResolvingPending] = useState(false);

  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [notFoundState, setNotFoundState] = useState<NotFoundState | null>(null);
  const [restoringTrash, setRestoringTrash] = useState(false);
  const [retryingOffline, setRetryingOffline] = useState(false);

  const [saveState, setSaveState] = useState<'idle' | 'saving' | 'saved' | 'conflict'>('idle');
  const [editorMode, setEditorMode] = useState<NoteEditorMode>('live');
  const [htmlMode, setHtmlMode] = useState<HtmlArtifactMode>('preview');
  const [notebookMode, setNotebookMode] = useState<NotebookViewMode>('notebook');
  const [canvasMode, setCanvasMode] = useState<CanvasViewMode>('canvas');
  const [allNotes, setAllNotes] = useState<NoteMeta[]>([]);
  const [allTags, setAllTags] = useState<string[]>([]);
  const [jumpLine, setJumpLine] = useState<NoteJumpRequest | null>(null);
  const [nbJump, setNbJump] = useState<{ cellIndex: number; seq: number } | null>(null);
  const [pendingBeforeBoardUrl, setPendingBeforeBoardUrl] = useState<string | null>(null);

  const onRenamedRef = useRef(onRenamed);
  onRenamedRef.current = onRenamed;
  const onTitleChangeRef = useRef(onTitleChange);
  onTitleChangeRef.current = onTitleChange;

  const detailRef = useRef<NoteDetail | null>(null);
  detailRef.current = detail;
  const pendingCreateRef = useRef<PendingWrite | null>(null);
  pendingCreateRef.current = pendingCreate;
  const resolvingPendingRef = useRef(false);
  const lastLoadedRef = useRef<NoteDetail | null>(null);
  const renamedFromRef = useRef<string | null>(null);
  const lastReportedTitleRef = useRef<string>('');
  const allNotesRef = useRef<NoteMeta[]>(allNotes);
  allNotesRef.current = allNotes;
  const bootstrapPendingRef = useRef<PendingWrite[]>(bootstrap?.pending ?? []);
  bootstrapPendingRef.current = bootstrap?.pending ?? [];

  const loadSeqRef = useRef(0);
  const jumpSeqRef = useRef(0);
  const lastAppliedAnchorKeyRef = useRef<string>('');
  const saveTimerRef = useRef<number | null>(null);
  const draftRawRef = useRef<{ src: string; vaultId: string; path: string; raw: string; etag: string } | null>(null);
  const inFlightSaveRef = useRef<{ key: string; raw: string; promise: Promise<NoteDetail | null> } | null>(null);
  const partialPendingEtagsRef = useRef<Record<string, string>>({});
  const activeKeyRef = useRef<string>(`${srcStr}::${vaultId}::${notePath}`);
  activeKeyRef.current = `${srcStr}::${vaultId}::${notePath}`;
  const notebookRef = useRef<NotebookViewHandle>(null);

  const isNotebook = Boolean(
    detail?.meta.docKind === 'notebook' ||
      pendingCreate?.docKind === 'notebook' ||
      isNotebookPath(notePath),
  );
  const isHtml = Boolean(
    !isNotebook &&
      (detail?.meta.docKind === 'html' ||
        pendingCreate?.docKind === 'html' ||
        isHtmlPath(notePath)),
  );
  const isCanvas = Boolean(
    !isNotebook &&
      !isHtml &&
      (detail?.meta.docKind === 'canvas' ||
        pendingCreate?.docKind === 'canvas' ||
        isCanvasPath(notePath)),
  );

  // Report resolved note title to parent FilePanel tab bar (gated on matching note and keyed by tabPath)
  useEffect(() => {
    const matchesTarget = Boolean(
      detail && detail.meta.vaultId === vaultId && detail.meta.path === notePath,
    );
    const nextTitle = matchesTarget ? detail!.meta.title : noteTabLabel(tabPath);
    const reportKey = `${tabPath}::${nextTitle}`;
    if (nextTitle && reportKey !== lastReportedTitleRef.current) {
      lastReportedTitleRef.current = reportKey;
      onTitleChangeRef.current?.(nextTitle);
    }
  }, [detail, vaultId, notePath, tabPath]);

  const cancelPendingSave = useCallback((targetPath?: string) => {
    const d = draftRawRef.current;
    if (targetPath && d && d.path !== targetPath) return;
    if (saveTimerRef.current !== null) {
      window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = null;
    }
    draftRawRef.current = null;
  }, []);

  const loadNoteRef = useRef<(force?: boolean) => Promise<void>>(async () => {});

  const commitSave = useCallback(
    (
      path: string,
      raw: string,
      expectedEtag?: string,
      targetVaultId = vaultId,
      targetSrc = srcStr,
    ): Promise<NoteDetail | null> => {
      const reqKey = `${targetSrc}::${targetVaultId}::${path}`;
      if (activeKeyRef.current === reqKey) setSaveState('saving');

      const promise = (async (): Promise<NoteDetail | null> => {
        try {
          const res = await notesCall<{ note: NoteDetail; undoId: string }>(
            'notes.save',
            { vaultId: targetVaultId, path, raw, expectedEtag },
            targetSrc,
          );
          const curDraft = draftRawRef.current;
          const sameDraft =
            curDraft && curDraft.src === targetSrc && curDraft.vaultId === targetVaultId && curDraft.path === path;
          if (sameDraft && curDraft.raw !== raw) {
            draftRawRef.current = { ...curDraft, etag: res.note.meta.etag };
            if (activeKeyRef.current === reqKey) {
              setDetail((prev) =>
                prev && prev.meta.path === path
                  ? {
                      ...res.note,
                      raw: curDraft.raw,
                      body: isNotebookPath(path) ? res.note.body : splitFrontmatter(curDraft.raw).body,
                    }
                  : prev,
              );
            }
            if (saveTimerRef.current === null) {
              saveTimerRef.current = window.setTimeout(() => {
                saveTimerRef.current = null;
                const next = draftRawRef.current;
                if (next) void commitSave(next.path, next.raw, next.etag, next.vaultId, next.src);
              }, 300);
            }
            return res.note;
          }
          if (sameDraft) draftRawRef.current = null;
          if (activeKeyRef.current === reqKey) {
            detailRef.current = res.note;
            lastLoadedRef.current = res.note;
            setDetail(res.note);
            setSaveState('saved');
          }
          return res.note;
        } catch (e: unknown) {
          if (isNotesConflictError(e)) {
            if (activeKeyRef.current === reqKey) {
              setSaveState('conflict');
            } else {
              // Drop stale background draft to avoid retrying a conflicted save on unmount, and surface the error
              const curDraft = draftRawRef.current;
              if (curDraft && `${curDraft.src}::${curDraft.vaultId}::${curDraft.path}` === reqKey) {
                draftRawRef.current = null;
              }
              errorToast(e);
            }
          } else {
            if (activeKeyRef.current === reqKey) setSaveState('idle');
            errorToast(e);
          }
          return null;
        }
      })();

      inFlightSaveRef.current = { key: reqKey, raw, promise };
      void promise.finally(() => {
        if (inFlightSaveRef.current?.promise === promise) {
          inFlightSaveRef.current = null;
        }
      });
      return promise;
    },
    [vaultId, srcStr, cancelPendingSave],
  );

  const flushPendingSaveAsync = useCallback(async (): Promise<NoteDetail | null> => {
    notebookRef.current?.flush();
    if (saveTimerRef.current !== null) {
      window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = null;
    }
    const d = draftRawRef.current;
    if (!d) {
      return inFlightSaveRef.current ? inFlightSaveRef.current.promise : null;
    }
    const dKey = `${d.src}::${d.vaultId}::${d.path}`;
    while (inFlightSaveRef.current && inFlightSaveRef.current.key === dKey) {
      const curInFlight = inFlightSaveRef.current;
      const curDraft = draftRawRef.current;
      if (!curDraft || `${curDraft.src}::${curDraft.vaultId}::${curDraft.path}` !== dKey) {
        return curInFlight.promise;
      }
      if (curInFlight.raw === curDraft.raw) {
        return curInFlight.promise;
      }
      await curInFlight.promise;
      if (saveTimerRef.current !== null) {
        window.clearTimeout(saveTimerRef.current);
        saveTimerRef.current = null;
      }
    }
    const latest = draftRawRef.current;
    if (!latest || `${latest.src}::${latest.vaultId}::${latest.path}` !== dKey) {
      return null;
    }
    return commitSave(latest.path, latest.raw, latest.etag, latest.vaultId, latest.src);
  }, [commitSave]);

  const flushPendingSaveRef = useRef(flushPendingSaveAsync);
  flushPendingSaveRef.current = flushPendingSaveAsync;
  useEffect(() => () => void flushPendingSaveRef.current(), []);

  const fetchMatchingPending = useCallback(
    async (det: NoteDetail, targetSrc: string): Promise<PendingWrite | null> => {
      const pendRes = await notesCall<{ pending: PendingWrite[] }>(
        'notes.pending.list',
        { vaultId: det.meta.vaultId, path: det.meta.path },
        targetSrc,
      ).catch(() => ({ pending: [] as PendingWrite[] }));
      const direct =
        (pendRes.pending ?? []).find((pw) => pw.op !== 'create') ?? pendRes.pending?.[0] ?? null;
      if (direct) return direct;
      if (
        det.meta.docKind === 'notebook' ||
        isNotebookPath(det.meta.path) ||
        det.meta.docKind === 'canvas' ||
        isCanvasPath(det.meta.path)
      ) {
        return null;
      }
      const imgRefs = extractNoteImageRefs(det.body).map((r) => r.replace(/\\/g, '/').trim().toLowerCase());
      if (imgRefs.length === 0) return null;
      return (
        bootstrapPendingRef.current.find((pw) => {
          if (pw.vaultId !== det.meta.vaultId) return false;
          if (pw.op !== 'patch_board' && pw.op !== 'create_board') return false;
          const asset = pw.assetRelPath?.replace(/\\/g, '/').trim().toLowerCase();
          if (!asset) return false;
          const base = asset.split('/').pop() ?? asset;
          return imgRefs.some((r) => r === asset || r === base || r.endsWith(`/${base}`));
        }) ?? null
      );
    },
    [],
  );

  const loadNote = useCallback(
    async (force = false) => {
      if (!parsed) {
        detailRef.current = null;
        pendingCreateRef.current = null;
        setDetail(null);
        setPendingCreate(null);
        setPendingWrite(null);
        setNotFoundState({ kind: 'missing' });
        setLoading(false);
        return;
      }
      if (isOffline) {
        setLoading(false);
        return;
      }
      const seq = ++loadSeqRef.current;
      const reqKey = `${srcStr}::${vaultId}::${notePath}`;
      const sameLoadedNote = Boolean(
        detailRef.current &&
          detailRef.current.meta.vaultId === vaultId &&
          detailRef.current.meta.path === notePath,
      );
      if (!sameLoadedNote) {
        setLoading(true);
      }

      try {
        const res = await notesCall<NoteDetailResponse>(
          'notes.get',
          { vaultId, path: notePath, includePendingCreate: true, includeUnlinkedMentions: false },
          srcStr,
        );
        if (seq !== loadSeqRef.current || activeKeyRef.current !== reqKey) return;

        const { pendingCreate: stagedCreate, ...cleanDetail } = res;

        // Never clobber unsaved local edits while saving/dirty during background live sync
        if (!force && !stagedCreate) {
          if (sameLoadedNote && notebookRef.current?.isDirty()) {
            notebookRef.current.flush();
          }
          const curDraft = draftRawRef.current;
          if (
            curDraft &&
            curDraft.src === srcStr &&
            curDraft.vaultId === vaultId &&
            curDraft.path === notePath
          ) {
            if (cleanDetail.meta.etag !== curDraft.etag) {
              setSaveState('conflict');
            }
            const matched = await fetchMatchingPending(cleanDetail, srcStr);
            if (seq === loadSeqRef.current && activeKeyRef.current === reqKey) {
              setPendingWrite(matched);
              setLoading(false);
            }
            return;
          }
        }

        const unchanged =
          !force &&
          !stagedCreate &&
          !pendingCreateRef.current &&
          sameLoadedNote &&
          detailRef.current!.meta.etag === cleanDetail.meta.etag &&
          detailRef.current!.raw === cleanDetail.raw;

        if (!unchanged) {
          detailRef.current = cleanDetail;
          if (!stagedCreate) lastLoadedRef.current = cleanDetail;
          setDetail(cleanDetail);
        }
        pendingCreateRef.current = stagedCreate ?? null;
        setPendingCreate(stagedCreate ?? null);
        setNotFoundState(null);
        setLoadError(null);
        if (stagedCreate) {
          setPendingWrite(null);
          setSaveState('idle');
        } else {
          if (!unchanged) setSaveState('saved');
          const matched = await fetchMatchingPending(cleanDetail, srcStr);
          if (seq !== loadSeqRef.current || activeKeyRef.current !== reqKey) return;
          setPendingWrite(matched);
        }
        setLoading(false);
      } catch (err) {
        if (seq !== loadSeqRef.current || activeKeyRef.current !== reqKey) return;

        if (isNotFoundError(err)) {
          detailRef.current = null;
          pendingCreateRef.current = null;
          setDetail(null);
          setPendingCreate(null);
          setPendingWrite(null);
          setLoadError(null);

          const prev = lastLoadedRef.current;
          const prevLinkIds = new Set(
            (prev?.meta.sessions ?? [])
              .filter((s) => s.hostId === desktopHost && s.sessionId === sessionId)
              .map((s) => s.id),
          );

          let sessionLinks: LinkedNoteItem[] = [];
          try {
            const linksRes = await notesCall<{ items: LinkedNoteItem[] }>(
              'notes.links.list',
              { hostId: desktopHost, sessionId },
              srcStr,
            );
            if (seq !== loadSeqRef.current || activeKeyRef.current !== reqKey) return;
            sessionLinks = linksRes.items ?? [];
          } catch {
            sessionLinks = [];
          }

          const liveCandidates = sessionLinks.filter(
            (it) =>
              it.link.vaultId === vaultId &&
              it.link.relPath !== notePath &&
              !isTrashNotePath(it.link.relPath) &&
              it.note &&
              !it.note.inTrash,
          );

          // 1. Exact `link.id` rename match (cmd_rename preserves link.id in place)
          const exactRenameMatch = liveCandidates.find((it) => prevLinkIds.has(it.link.id));
          if (exactRenameMatch && onRenamedRef.current && renamedFromRef.current !== tabPath) {
            renamedFromRef.current = tabPath;
            onRenamedRef.current(tabPath, noteTabPath(vaultId, exactRenameMatch.link.relPath));
            setLoading(false);
            return;
          }

          // 2. Trash detection BEFORE loose basename/createdAt rename heuristics
          const trashedLinkPaths = new Set(
            sessionLinks
              .filter(
                (it) =>
                  it.link.vaultId === vaultId &&
                  prevLinkIds.has(it.link.id) &&
                  isTrashNotePath(it.link.relPath),
              )
              .map((it) => it.link.relPath.replace(/\\/g, '/').toLowerCase()),
          );

          try {
            const trashRes = await notesCall<NotesListResult>('notes.list', { vaultId, trash: true }, srcStr);
            if (seq !== loadSeqRef.current || activeKeyRef.current !== reqKey) return;
            const trashed = findTrashedNoteMatch(trashRes.notes ?? [], notePath, trashedLinkPaths);
            if (trashed) {
              setNotFoundState({ kind: 'trashed', meta: trashed });
              setLoading(false);
              return;
            }
          } catch {
            // Fall through to loose rename / missing state
          }

          // 3. Loose basename / createdAt rename heuristics only when parent supplies onRenamed
          if (onRenamedRef.current && renamedFromRef.current !== tabPath) {
            const targetBase = (notePath.split('/').pop() ?? notePath).toLowerCase();
            const targetIsNb = isNotebookPath(notePath);
            let looseMatch = liveCandidates.find(
              (it) => (it.link.relPath.split('/').pop() ?? '').toLowerCase() === targetBase,
            );
            if (!looseMatch && prev?.meta.createdAt) {
              const byCreated = liveCandidates.filter(
                (it) =>
                  it.note!.createdAt === prev.meta.createdAt &&
                  isNotebookPath(it.link.relPath) === targetIsNb,
              );
              if (byCreated.length === 1) looseMatch = byCreated[0];
            }
            if (looseMatch) {
              renamedFromRef.current = tabPath;
              onRenamedRef.current(tabPath, noteTabPath(vaultId, looseMatch.link.relPath));
              setLoading(false);
              return;
            }
          }

          setNotFoundState({ kind: 'missing' });
          setLoading(false);
          return;
        }

        setLoadError(rpcErrorMessage(err) || t('offlineTitle'));
        setLoading(false);
      }
    },
    [
      parsed,
      isOffline,
      srcStr,
      vaultId,
      notePath,
      desktopHost,
      sessionId,
      tabPath,
      fetchMatchingPending,
    ],
  );
  loadNoteRef.current = loadNote;

  // Flush previous note's pending save and reset all per-tab state immediately when target key changes
  const prevTargetKeyRef = useRef<string>(`${srcStr}::${vaultId}::${notePath}`);
  useEffect(() => {
    const nextKey = `${srcStr}::${vaultId}::${notePath}`;
    if (prevTargetKeyRef.current !== nextKey) {
      prevTargetKeyRef.current = nextKey;
      void flushPendingSaveAsync();
      detailRef.current = null;
      pendingCreateRef.current = null;
      lastLoadedRef.current = null;
      renamedFromRef.current = null;
      lastAppliedAnchorKeyRef.current = '';
      partialPendingEtagsRef.current = {};
      setDetail(null);
      setPendingCreate(null);
      setPendingWrite(null);
      setPendingOverrides({});
      setSaveState('idle');
      setLoading(!isOffline && Boolean(parsed));
      setNotFoundState(null);
      setLoadError(null);
      setJumpLine(null);
      setNbJump(null);
      setHtmlMode('preview');
      setNotebookMode('notebook');
    }
    void loadNote(false);
  }, [srcStr, vaultId, notePath, isOffline, parsed, loadNote, flushPendingSaveAsync]);

  // Live reload when vault version bumps (e.g., AI iterates on artifact via patch_text/update/update_notebook)
  const prevVersionRef = useRef(version);
  useEffect(() => {
    if (version === prevVersionRef.current) return;
    prevVersionRef.current = version;
    if (!isOffline && parsed) {
      void loadNote(false);
    }
  }, [version, isOffline, parsed, loadNote]);

  // Hydrate vault note list lazily for Markdown wikilinks / tag autocomplete
  useEffect(() => {
    if (isOffline || !vaultId || isNotebook) return;
    let alive = true;
    void notesCall<NotesListResult>('notes.list', { vaultId, sort: 'updated' }, srcStr)
      .then((res) => {
        if (!alive) return;
        setAllNotes(res.notes ?? []);
        setAllTags((res.tags ?? []).map((x) => x.tag));
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [isOffline, vaultId, srcStr, isNotebook, version]);

  const effectiveNotebookRaw = useMemo(() => {
    if (!isNotebook || !detail) return '';
    return pendingCreate ? pendingCreate.proposedRaw ?? detail.raw : detail.raw;
  }, [isNotebook, detail, pendingCreate]);

  // Parse notebook document once for anchor resolution and quoting
  const parsedNotebook = useMemo(() => {
    if (!isNotebook || !effectiveNotebookRaw) return null;
    return parseNotebook(effectiveNotebookRaw).doc;
  }, [isNotebook, effectiveNotebookRaw]);

  // Trigger anchor scrolling when note finishes loading or anchor / anchorSeq changes
  useEffect(() => {
    if (!detail || !stripLeadingHash(anchor)) return;
    if (detail.meta.vaultId !== vaultId || detail.meta.path !== notePath) return;
    const key = `${detail.meta.vaultId}::${detail.meta.path}::${stripLeadingHash(anchor)}::${anchorSeq}`;
    if (lastAppliedAnchorKeyRef.current === key) return;

    if (isNotebook) {
      const idx = resolveNotebookAnchorCellIndex(anchor, parsedNotebook);
      lastAppliedAnchorKeyRef.current = key;
      if (idx !== null) {
        setNbJump({ cellIndex: idx, seq: ++jumpSeqRef.current });
      }
      return;
    }

    const cleanAnchor = stripLeadingHash(anchor);
    if (cleanAnchor.startsWith('^')) {
      const bid = cleanAnchor.slice(1).trim();
      const line = bid ? resolveNoteAnchorLine({ blockId: bid }, detail.outline, detail.blocks) : null;
      const raf = window.requestAnimationFrame(() => {
        lastAppliedAnchorKeyRef.current = key;
        if (bid) setJumpLine({ blockId: bid, line: line ?? undefined, seq: ++jumpSeqRef.current });
      });
      return () => window.cancelAnimationFrame(raf);
    }

    const lineMatch = /^(?:L|line-)(\d+)$/i.exec(cleanAnchor);
    if (lineMatch) {
      const targetLine = Math.max(1, Number(lineMatch[1]));
      const raf = window.requestAnimationFrame(() => {
        lastAppliedAnchorKeyRef.current = key;
        setJumpLine({ line: targetLine, seq: ++jumpSeqRef.current });
      });
      return () => window.cancelAnimationFrame(raf);
    }

    const line =
      resolveNoteAnchorLine({ heading: cleanAnchor }, detail.outline, detail.blocks) ??
      resolveMarkdownAnchorLine(anchor, detail.outline);
    if (line === null) {
      lastAppliedAnchorKeyRef.current = key;
      return;
    }
    const raf = window.requestAnimationFrame(() => {
      lastAppliedAnchorKeyRef.current = key;
      setJumpLine({ heading: cleanAnchor, line, seq: ++jumpSeqRef.current });
    });
    return () => window.cancelAnimationFrame(raf);
  }, [detail, vaultId, notePath, anchor, anchorSeq, isNotebook, parsedNotebook]);

  // Load "before" image for pending whiteboard patch proposals
  const isBoardPending = Boolean(
    !pendingCreate &&
      pendingWrite &&
      (pendingWrite.op === 'patch_board' || pendingWrite.op === 'create_board') &&
      pendingWrite.proposedAssetBase64,
  );
  useEffect(() => {
    if (!isBoardPending || pendingWrite?.op !== 'patch_board' || !pendingWrite.assetRelPath) {
      setPendingBeforeBoardUrl(null);
      return;
    }
    let alive = true;
    void loadNoteAssetUrl(
      pendingWrite.vaultId,
      pendingWrite.assetRelPath,
      detail?.meta.path,
      srcStr,
    ).then((url) => {
      if (alive) setPendingBeforeBoardUrl(url);
    });
    return () => {
      alive = false;
    };
  }, [
    isBoardPending,
    pendingWrite?.pendingId,
    pendingWrite?.op,
    pendingWrite?.vaultId,
    pendingWrite?.assetRelPath,
    detail?.meta.path,
    srcStr,
    assetRev,
  ]);

  const handleChangeRaw = useCallback(
    (nextRaw: string) => {
      if (pendingCreateRef.current) return;
      const curDetail = detailRef.current;
      if (!curDetail) return;
      const path = curDetail.meta.path;
      const vid = curDetail.meta.vaultId;
      const curDraft = draftRawRef.current;
      const etag =
        curDraft && curDraft.src === srcStr && curDraft.vaultId === vid && curDraft.path === path
          ? curDraft.etag
          : curDetail.meta.etag;
      draftRawRef.current = { src: srcStr, vaultId: vid, path, raw: nextRaw, etag };
      setDetail((prev) =>
        prev && prev.meta.path === path
          ? {
              ...prev,
              raw: nextRaw,
              body: isNotebookPath(path) ? prev.body : splitFrontmatter(nextRaw).body,
            }
          : prev,
      );
      setSaveState('saving');
      if (saveTimerRef.current !== null) window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = window.setTimeout(() => {
        saveTimerRef.current = null;
        const cur = draftRawRef.current;
        if (cur) void commitSave(cur.path, cur.raw, cur.etag, cur.vaultId, cur.src);
      }, 480);
    },
    [srcStr, commitSave],
  );

  // Target-bound save router for debounced `NotebookView` flushes so switching tabs or unmounting
  // always writes to the original `(srcStr, vaultId, path)` and never overwrites a different note.
  const handleChangeRawForTarget = useCallback(
    (target: { src: string; vaultId: string; path: string; etag: string }, nextRaw: string) => {
      const targetKey = `${target.src}::${target.vaultId}::${target.path}`;
      const curDetail = detailRef.current;
      const matchesCurrent =
        !pendingCreateRef.current &&
        Boolean(curDetail) &&
        activeKeyRef.current === targetKey &&
        curDetail!.meta.vaultId === target.vaultId &&
        curDetail!.meta.path === target.path;
      if (!matchesCurrent) {
        const prevDraft = draftRawRef.current;
        const matchesPrevDraft = Boolean(
          prevDraft &&
            prevDraft.src === target.src &&
            prevDraft.vaultId === target.vaultId &&
            prevDraft.path === target.path,
        );
        const etag = matchesPrevDraft ? prevDraft!.etag : target.etag;
        if (matchesPrevDraft) {
          if (saveTimerRef.current !== null) {
            window.clearTimeout(saveTimerRef.current);
            saveTimerRef.current = null;
          }
          draftRawRef.current = null;
        }
        const inFlight = inFlightSaveRef.current;
        if (inFlight && inFlight.key === targetKey) {
          if (inFlight.raw !== nextRaw) {
            void inFlight.promise.then((saved) => {
              const nextEtag = saved?.meta.etag ?? etag;
              void commitSave(target.path, nextRaw, nextEtag, target.vaultId, target.src);
            });
          }
        } else {
          void commitSave(target.path, nextRaw, etag, target.vaultId, target.src);
        }
        return;
      }
      handleChangeRaw(nextRaw);
    },
    [commitSave, handleChangeRaw],
  );

  const nbTargetVaultId = detail?.meta.vaultId ?? '';
  const nbTargetPath = detail?.meta.path ?? '';
  const nbTargetEtag = detail?.meta.etag ?? '';
  const handleNotebookChange = useCallback(
    (nextRaw: string) => {
      if (!nbTargetVaultId || !nbTargetPath) return;
      handleChangeRawForTarget(
        {
          src: srcStr,
          vaultId: nbTargetVaultId,
          path: nbTargetPath,
          etag: nbTargetEtag,
        },
        nextRaw,
      );
    },
    [handleChangeRawForTarget, srcStr, nbTargetVaultId, nbTargetPath, nbTargetEtag],
  );

  const openInNotes = useCallback(() => {
    const cur = detailRef.current;
    const targetVault = cur?.meta.vaultId || vaultId || undefined;
    const targetPath = cur?.meta.path || notePath || undefined;
    navigate({
      kind: 'notes',
      vaultId: targetVault,
      path: targetPath,
      src: effectiveNotesSrc() || undefined,
      ...(anchor ? { anchor } : {}),
    } as Parameters<typeof navigate>[0]);
  }, [vaultId, notePath, anchor]);

  const citeInChat = useCallback(
    (payload: { label: string; fromLine: number; toLine: number; content: string }) => {
      const cur = detailRef.current;
      if (!cur || !payload.content.trim()) return;
      addContextRefToChat(sessionId, {
        kind: 'note',
        path: cur.meta.path,
        label: payload.label,
        fromLine: payload.fromLine,
        toLine: payload.toLine,
        content: payload.content,
        vaultId: cur.meta.vaultId,
      });
      const sess = getState().sessions[hostId]?.find((s) => s.id === sessionId);
      if (sess) void ensureSessionNotesMcp(hostId, sess, { onCite: true });
      toast(t('insertIntoChat'));
    },
    [hostId, sessionId],
  );

  const handleQuoteWholeNote = useCallback(() => {
    const cur = detailRef.current;
    if (!cur) return;
    let content = cur.body || cur.raw;
    if (isNotebookPath(cur.meta.path) || cur.meta.docKind === 'notebook') {
      const rawNb = pendingCreateRef.current ? pendingCreateRef.current.proposedRaw ?? cur.raw : cur.raw;
      const parsedNb = parseNotebook(rawNb);
      if (parsedNb.doc) {
        content = notebookToMarkdown(parsedNb.doc, cur.meta.title);
      }
    } else if (isHtmlPath(cur.meta.path) || cur.meta.docKind === 'html') {
      const rawHtml = pendingCreateRef.current ? pendingCreateRef.current.proposedRaw ?? cur.raw : cur.raw;
      content = capHtmlContextText(rawHtml || '');
    } else if (isCanvasPath(cur.meta.path) || cur.meta.docKind === 'canvas') {
      const rawCanvas = pendingCreateRef.current ? pendingCreateRef.current.proposedRaw ?? cur.raw : cur.raw;
      content = (rawCanvas || '').slice(0, 24_000);
    }
    citeInChat({
      label: cur.meta.title,
      fromLine: 1,
      toLine: Math.max(1, content.split('\n').length),
      content,
    });
  }, [citeInChat]);

  const handleQuoteCell = useCallback(
    (cellIndex: number, text: string, cellType: string) => {
      const cur = detailRef.current;
      if (!cur || !text.trim()) return;
      citeInChat({
        label: `${cur.meta.title} · #${cellIndex + 1} (${cellType})`,
        fromLine: 1,
        toLine: Math.max(1, text.split('\n').length),
        content: text,
      });
    },
    [citeInChat],
  );

  const handleQuoteSelection = useCallback(
    (sel: NoteSelectionContext) => {
      const cur = detailRef.current;
      if (!cur || !sel.text.trim()) return;
      citeInChat({
        label: cur.meta.title,
        fromLine: sel.fromLine,
        toLine: sel.toLine,
        content: sel.text,
      });
    },
    [citeInChat],
  );

  const handleLoadNotebookOutput = useCallback(
    async (ref: NotebookOutputRef): Promise<{ value: unknown; mime: string } | null> => {
      const cur = detailRef.current;
      if (!cur || pendingCreateRef.current) return null;
      const res = await notesCall<{ value: unknown; mime: string }>(
        'notes.notebookOutput',
        {
          vaultId: cur.meta.vaultId,
          path: cur.meta.path,
          refId: ref.id,
          expectedEtag: cur.meta.etag,
          sha256: ref.sha256,
        },
        srcStr,
      );
      return res ? { value: res.value, mime: res.mime } : null;
    },
    [srcStr],
  );

  const handleLoadFullRaw = useCallback(async (): Promise<string | null> => {
    const cur = detailRef.current;
    if (!cur) return null;
    if (pendingCreateRef.current) return pendingCreateRef.current.proposedRaw ?? cur.raw;
    notebookRef.current?.flush();
    const curDraft = draftRawRef.current;
    if (
      curDraft &&
      curDraft.src === srcStr &&
      curDraft.vaultId === cur.meta.vaultId &&
      curDraft.path === cur.meta.path
    ) {
      const flushed = await flushPendingSaveAsync();
      const stillDirty = draftRawRef.current;
      if (
        !flushed &&
        stillDirty &&
        stillDirty.src === srcStr &&
        stillDirty.vaultId === cur.meta.vaultId &&
        stillDirty.path === cur.meta.path
      ) {
        return null;
      }
    }
    const res = await notesCall<NoteDetail>(
      'notes.get',
      { vaultId: cur.meta.vaultId, path: cur.meta.path, includeFullRaw: true },
      srcStr,
    );
    return res?.raw ?? null;
  }, [flushPendingSaveAsync, srcStr]);

  const handleConflictReload = useCallback(() => {
    const hasPendingNb = Boolean(notebookRef.current?.isDirty());
    notebookRef.current?.flush();
    const cur = detailRef.current;
    const curDraft = draftRawRef.current;
    if (
      hasPendingNb ||
      (cur &&
        curDraft &&
        curDraft.src === srcStr &&
        curDraft.vaultId === cur.meta.vaultId &&
        curDraft.path === cur.meta.path)
    ) {
      setSaveState('conflict');
      return;
    }
    cancelPendingSave();
    void loadNote(true);
  }, [cancelPendingSave, loadNote, srcStr]);

  const handleResolveNotebookImage = useCallback(
    (relPath: string) => {
      const cur = detailRef.current;
      if (!cur) return Promise.resolve(null);
      return loadNoteAssetUrl(cur.meta.vaultId, relPath, cur.meta.path, srcStr);
    },
    [srcStr],
  );

  const handleExportMarkdown = useCallback(async () => {
    const cur = detailRef.current;
    if (!cur || pendingCreateRef.current) return;
    try {
      await flushPendingSaveAsync();
      const res = await notesCall<{ note?: NoteDetail; assets?: string[] }>(
        'notes.notebook.exportMarkdown',
        { vaultId: cur.meta.vaultId, path: cur.meta.path },
        srcStr,
      );
      const exported = res?.note;
      if (exported?.meta?.path) {
        toast(t('savedAsNote', { title: exported.meta.title }));
        openFileInPanel(hostId, sessionId, noteTabPath(exported.meta.vaultId, exported.meta.path));
      }
    } catch (e) {
      errorToast(e);
    }
  }, [flushPendingSaveAsync, hostId, sessionId, srcStr]);

  const handleNotebookOpenNoteLink = useCallback(
    (targetVaultId: string, targetPath: string, targetAnchor?: string, opts?: { newView?: boolean }) => {
      if (opts?.newView) {
        navigate({
          kind: 'notes',
          vaultId: targetVaultId,
          path: targetPath,
          anchor: targetAnchor,
          src: srcStr || undefined,
        });
        return;
      }
      openFileInPanel(
        hostId,
        sessionId,
        noteTabPath(targetVaultId, targetPath),
        targetAnchor ? { noteAnchor: targetAnchor } : undefined,
      );
    },
    [hostId, sessionId, srcStr],
  );

  const handleNotebookSave = useCallback(() => {
    void flushPendingSaveAsync();
  }, [flushPendingSaveAsync]);

  const handleOpenWikilink = useCallback(
    async (target: string, opts?: { newTab?: boolean }) => {
      const cur = detailRef.current;
      if (!vaultId) return;
      const parsedLink = parseWikilinkTarget(target);
      const targetAnchor = parsedLink.blockId ? `^${parsedLink.blockId}` : parsedLink.heading ?? '';

      if (!parsedLink.pageTarget) {
        if (cur && (parsedLink.blockId || parsedLink.heading)) {
          const resolvedLine = resolveNoteAnchorLine(
            { blockId: parsedLink.blockId, heading: parsedLink.heading },
            cur.outline,
            cur.blocks,
          );
          setJumpLine({
            blockId: parsedLink.blockId,
            heading: parsedLink.heading,
            line: resolvedLine ?? undefined,
            seq: ++jumpSeqRef.current,
          });
        }
        return;
      }

      if (/\.pdf$/i.test(parsedLink.pageTarget)) {
        const hashIdx = target.indexOf('#');
        const rawFrag = hashIdx >= 0 ? target.slice(hashIdx + 1).trim() : '';
        let canonicalRel = parsedLink.pageTarget.replace(/\\/g, '/').replace(/^\/+/, '');
        try {
          const info = await notesCall<AssetStreamInfo>(
            'notes.assetStream',
            { vaultId, relPath: parsedLink.pageTarget, notePath: cur?.meta.path, httpStream: false },
            srcStr,
          );
          if (info?.relPath) canonicalRel = info.relPath;
        } catch {
          // Fall back to normalized target path
        }
        navigate({
          kind: 'notes',
          vaultId,
          path: makePdfTabPath(canonicalRel),
          anchor: rawFrag || undefined,
          src: srcStr || undefined,
        });
        return;
      }

      let hit = resolveNoteMetaByTarget(parsedLink.pageTarget, allNotesRef.current, cur?.outlinks);
      if (!hit) {
        try {
          const fresh = await notesCall<NotesListResult>('notes.list', { vaultId, sort: 'updated' }, srcStr);
          setAllNotes(fresh.notes ?? []);
          setAllTags((fresh.tags ?? []).map((x) => x.tag));
          hit = resolveNoteMetaByTarget(parsedLink.pageTarget, fresh.notes ?? [], cur?.outlinks);
        } catch {
          // Proceed to fallback resolution
        }
      }
      let resolvedPath: string | null = hit?.path ?? null;

      if (!resolvedPath && cur?.outlinks?.length) {
        const pt = parsedLink.pageTarget.toLowerCase();
        const ptNoExt = pt.replace(/\.(md|ipynb)$/i, '');
        resolvedPath =
          cur.outlinks.find((o) => {
            if (!o.resolvedPath) return false;
            const ot = parseWikilinkTarget(o.target).pageTarget.toLowerCase();
            return ot === pt || ot.replace(/\.(md|ipynb)$/i, '') === ptNoExt;
          })?.resolvedPath ?? null;
      }

      if (!resolvedPath) {
        const normRel = parsedLink.pageTarget.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
        if (/\.(md|ipynb)$/i.test(normRel)) {
          resolvedPath = normRel;
        } else {
          try {
            const normalized = normRel.replace(/\.md$/i, '');
            const slashIdx = normalized.lastIndexOf('/');
            const folder = slashIdx > 0 ? normalized.slice(0, slashIdx) : undefined;
            const title = slashIdx >= 0 ? normalized.slice(slashIdx + 1).trim() : normalized;
            if (!title) return;
            const res = await notesCall<{ note: NoteDetail }>(
              'notes.create',
              { vaultId, ...(folder ? { folder } : {}), title, openIfExists: true },
              srcStr,
            );
            resolvedPath = res.note.meta.path;
          } catch (e) {
            errorToast(e);
            return;
          }
        }
      }

      if (!resolvedPath) return;
      if (opts?.newTab) {
        navigate({
          kind: 'notes',
          vaultId,
          path: resolvedPath,
          src: effectiveNotesSrc() || undefined,
          ...(targetAnchor ? { anchor: targetAnchor } : {}),
        } as Parameters<typeof navigate>[0]);
        return;
      }
      const tabOpts = targetAnchor
        ? ({ noteAnchor: targetAnchor } as unknown as Parameters<typeof openFileInPanel>[3])
        : undefined;
      openFileInPanel(hostId, sessionId, noteTabPath(vaultId, resolvedPath), tabOpts);
    },
    [vaultId, hostId, sessionId, srcStr],
  );

  // ---------- PendingWrite Resolution (Staged Create + Existing Update / Hunks + Conflict Choices) ----------

  const clearPendingOverride = useCallback((overrideKey: string) => {
    delete partialPendingEtagsRef.current[overrideKey];
    setPendingOverrides((cur) => {
      if (!(overrideKey in cur)) return cur;
      const next = { ...cur };
      delete next[overrideKey];
      return next;
    });
  }, []);

  /**
   * Resolve a `notes.conflict` error thrown during `notes.resolvePending({ approve: true })`:
   * - For `op === 'create'`: let the user Save Copy (`notes.create` + dismiss conflicted pending + backfill link)
   *   or Overwrite (`force: true`).
   * - For updates/patches/deletes: let the user Reload disk version or Force-apply (`force: true`).
   */
  const resolvePendingConflict = useCallback(
    async (pw: PendingWrite, editedRaw: string | undefined, reqKey: string): Promise<boolean> => {
      const ovKey = pendingOverrideKey(pw);
      if (pw.op === 'create') {
        const choice = await askChoice({
          title: t('conflictBanner'),
          message: pw.relPath,
          primaryText: t('conflictCopy'),
          secondaryText: t('conflictKeepMine'),
          secondaryDanger: true,
        });
        if (choice === 'cancel') return false;

        if (choice === 'secondary') {
          await notesCall(
            'notes.resolvePending',
            { pendingId: pw.pendingId, approve: true, force: true, editedRaw },
            srcStr,
          );
          clearPendingOverride(ovKey);
          if (pw.assetRelPath) {
            invalidateNoteAsset(pw.vaultId, pw.assetRelPath, srcStr);
          }
          await refreshNotesBootstrap(srcStr || undefined);
          toast(t('saved'));
          if (activeKeyRef.current === reqKey) {
            await loadNote(true);
          }
          return true;
        }

        // Save copy via `notes.create`, dismiss conflicted pending write, backfill session link, and open new copy
        const normRel = pw.relPath.replace(/\\/g, '/').replace(/^\/+|\/+$/g, '');
        const slashIdx = normRel.lastIndexOf('/');
        const folder = slashIdx > 0 ? normRel.slice(0, slashIdx) : '';
        const fileName = slashIdx >= 0 ? normRel.slice(slashIdx + 1) : normRel;
        const isNb = pw.docKind === 'notebook' || isNotebookPath(normRel);
        const isHtmlDoc = !isNb && (pw.docKind === 'html' || isHtmlPath(normRel));
        const isCanvasDoc = !isNb && !isHtmlDoc && (pw.docKind === 'canvas' || isCanvasPath(normRel));
        const stem = fileName.replace(/\.(md|ipynb|html|htm|canvas)$/i, '') || 'Untitled';
        const created = await notesCall<{ note: NoteDetail }>(
          'notes.create',
          {
            vaultId: pw.vaultId,
            folder,
            title: stem,
            raw: editedRaw ?? pw.proposedRaw ?? '',
            docKind: isNb ? 'notebook' : isHtmlDoc ? 'html' : isCanvasDoc ? 'canvas' : 'markdown',
          },
          srcStr,
        );
        await notesCall('notes.resolvePending', { pendingId: pw.pendingId, approve: false }, srcStr);
        if (pw.linkRole?.trim()) {
          await notesCall(
            'notes.links.add',
            {
              vaultId: created.note.meta.vaultId,
              path: created.note.meta.path,
              hostId: pw.hostId || desktopHost,
              sessionId: pw.sessionId || sessionId,
              role: pw.linkRole.trim(),
            },
            srcStr,
          ).catch(() => {});
        }
        clearPendingOverride(ovKey);
        await refreshNotesBootstrap(srcStr || undefined);
        toast(t('saved'));
        const nextTab = noteTabPath(created.note.meta.vaultId, created.note.meta.path);
        if (activeKeyRef.current === reqKey && onRenamedRef.current) {
          onRenamedRef.current(tabPath, nextTab);
        } else {
          if (activeKeyRef.current === reqKey) {
            pendingCreateRef.current = null;
            setPendingCreate(null);
            await loadNote(true);
          }
          openFileInPanel(hostId, sessionId, nextTab);
        }
        return true;
      }

      const choice = await askChoice({
        title: t('conflictBanner'),
        message: pw.relPath,
        primaryText: t('conflictReload'),
        secondaryText: t('conflictKeepMine'),
        secondaryDanger: true,
      });
      if (choice === 'cancel') return false;

      if (choice === 'secondary') {
        await notesCall(
          'notes.resolvePending',
          { pendingId: pw.pendingId, approve: true, force: true, editedRaw },
          srcStr,
        );
        clearPendingOverride(ovKey);
        if (pw.assetRelPath) {
          invalidateNoteAsset(pw.vaultId, pw.assetRelPath, srcStr);
        }
        await refreshNotesBootstrap(srcStr || undefined);
        toast(t('saved'));
        if (activeKeyRef.current === reqKey) {
          await loadNote(true);
        }
        return true;
      }

      if (activeKeyRef.current === reqKey) {
        cancelPendingSave(pw.relPath);
        setSaveState('idle');
        await loadNote(true);
      }
      return false;
    },
    [srcStr, clearPendingOverride, loadNote, desktopHost, sessionId, tabPath, hostId, cancelPendingSave],
  );

  const handleResolvePendingCreate = useCallback(
    async (approve: boolean) => {
      const pw = pendingCreateRef.current;
      if (!pw || resolvingPendingRef.current) return;
      const reqKey = activeKeyRef.current;
      resolvingPendingRef.current = true;
      setResolvingPending(true);
      try {
        try {
          await notesCall(
            'notes.resolvePending',
            { pendingId: pw.pendingId, approve },
            srcStr,
          );
        } catch (e) {
          if (approve && isNotesConflictError(e)) {
            await resolvePendingConflict(pw, pw.proposedRaw, reqKey);
            return;
          }
          throw e;
        }
        await refreshNotesBootstrap(srcStr || undefined);
        if (activeKeyRef.current !== reqKey) return;
        if (approve) {
          toast(t('saved'));
          await loadNote(true);
        } else {
          pendingCreateRef.current = null;
          detailRef.current = null;
          setPendingCreate(null);
          setDetail(null);
          setNotFoundState({ kind: 'missing' });
        }
      } catch (e) {
        errorToast(e);
      } finally {
        resolvingPendingRef.current = false;
        setResolvingPending(false);
      }
    },
    [srcStr, loadNote, resolvePendingConflict],
  );

  const activePendingProposed = useMemo(() => {
    if (!pendingWrite) return null;
    return pendingOverrides[pendingOverrideKey(pendingWrite)] ?? pendingWrite.proposedRaw ?? null;
  }, [pendingWrite, pendingOverrides]);

  const activeDiffSummary = useMemo(() => {
    if (!detail || !pendingWrite || !activePendingProposed || isNotebook || pendingCreate) return null;
    return computeNoteDiff(detail.raw, activePendingProposed);
  }, [detail, pendingWrite, activePendingProposed, isNotebook, pendingCreate]);

  const handleAcceptAllPending = useCallback(async () => {
    const pw = pendingWrite;
    if (!pw || resolvingPendingRef.current) return;
    const reqKey = activeKeyRef.current;
    const ovKey = pendingOverrideKey(pw);
    resolvingPendingRef.current = true;
    setResolvingPending(true);
    cancelPendingSave(pw.relPath);
    const proposed = pendingOverrides[ovKey] ?? pw.proposedRaw ?? undefined;
    const expectedEtag = partialPendingEtagsRef.current[ovKey] ?? pw.baseEtag ?? undefined;
    try {
      try {
        await notesCall(
          'notes.resolvePending',
          { pendingId: pw.pendingId, approve: true, editedRaw: proposed, expectedEtag },
          srcStr,
        );
      } catch (e) {
        if (isNotesConflictError(e)) {
          await resolvePendingConflict(pw, proposed, reqKey);
          return;
        }
        throw e;
      }
      clearPendingOverride(ovKey);
      if (pw.assetRelPath) {
        invalidateNoteAsset(pw.vaultId, pw.assetRelPath, srcStr);
      }
      await refreshNotesBootstrap(srcStr || undefined);
      toast(t('saved'));
      if (activeKeyRef.current === reqKey) {
        await loadNote(true);
      }
    } catch (e) {
      errorToast(e);
    } finally {
      resolvingPendingRef.current = false;
      setResolvingPending(false);
    }
  }, [pendingWrite, pendingOverrides, srcStr, cancelPendingSave, clearPendingOverride, loadNote, resolvePendingConflict]);

  const handleRejectAllPending = useCallback(async () => {
    const pw = pendingWrite;
    if (!pw || resolvingPendingRef.current) return;
    const reqKey = activeKeyRef.current;
    const ovKey = pendingOverrideKey(pw);
    resolvingPendingRef.current = true;
    setResolvingPending(true);
    try {
      await notesCall('notes.resolvePending', { pendingId: pw.pendingId, approve: false }, srcStr);
      clearPendingOverride(ovKey);
      if (activeKeyRef.current === reqKey) {
        setPendingWrite(null);
      }
      await refreshNotesBootstrap(srcStr || undefined);
    } catch (e) {
      errorToast(e);
    } finally {
      resolvingPendingRef.current = false;
      setResolvingPending(false);
    }
  }, [pendingWrite, srcStr, clearPendingOverride]);

  const handleAcceptHunk = useCallback(
    async (hunkId: string) => {
      const det = detailRef.current;
      const pw = pendingWrite;
      if (!det || !pw || resolvingPendingRef.current) return;
      const ovKey = pendingOverrideKey(pw);
      const proposed = pendingOverrides[ovKey] ?? pw.proposedRaw ?? null;
      if (!proposed) return;
      const reqKey = activeKeyRef.current;
      resolvingPendingRef.current = true;
      setResolvingPending(true);
      cancelPendingSave(det.meta.path);

      const nextRaw = applySingleDiffHunk(det.raw, proposed, hunkId);
      const remaining = computeNoteDiff(nextRaw, proposed);
      const expectedEtag = partialPendingEtagsRef.current[ovKey] ?? pw.baseEtag ?? det.meta.etag;

      try {
        if (remaining.hunks.length === 0) {
          try {
            await notesCall(
              'notes.resolvePending',
              { pendingId: pw.pendingId, approve: true, editedRaw: nextRaw, expectedEtag },
              srcStr,
            );
          } catch (e) {
            if (isNotesConflictError(e)) {
              await resolvePendingConflict(pw, nextRaw, reqKey);
              return;
            }
            throw e;
          }
          clearPendingOverride(ovKey);
          if (pw.assetRelPath) {
            invalidateNoteAsset(pw.vaultId, pw.assetRelPath, srcStr);
          }
          await refreshNotesBootstrap(srcStr || undefined);
          toast(t('saved'));
          if (activeKeyRef.current === reqKey) {
            await loadNote(true);
          }
        } else {
          try {
            const res = await notesCall<{ note: NoteDetail }>(
              'notes.save',
              { vaultId: det.meta.vaultId, path: det.meta.path, raw: nextRaw, expectedEtag },
              srcStr,
            );
            partialPendingEtagsRef.current[ovKey] = res.note.meta.etag;
            if (activeKeyRef.current === reqKey) {
              detailRef.current = res.note;
              lastLoadedRef.current = res.note;
              setDetail(res.note);
              setSaveState('saved');
            }
          } catch (e) {
            if (isNotesConflictError(e)) {
              toast(t('conflictBanner'), 'error');
              if (activeKeyRef.current === reqKey) {
                await loadNote(true);
              }
            } else {
              errorToast(e);
            }
          }
        }
      } catch (e) {
        errorToast(e);
      } finally {
        resolvingPendingRef.current = false;
        setResolvingPending(false);
      }
    },
    [pendingWrite, pendingOverrides, srcStr, cancelPendingSave, clearPendingOverride, loadNote, resolvePendingConflict],
  );

  const handleRejectHunk = useCallback(
    async (hunkId: string) => {
      const det = detailRef.current;
      const pw = pendingWrite;
      if (!det || !pw || resolvingPendingRef.current) return;
      const ovKey = pendingOverrideKey(pw);
      const proposed = pendingOverrides[ovKey] ?? pw.proposedRaw ?? null;
      if (!proposed) return;
      const reqKey = activeKeyRef.current;
      const nextProposed = rejectSingleDiffHunk(det.raw, proposed, hunkId);
      const remaining = computeNoteDiff(det.raw, nextProposed);

      if (remaining.hunks.length === 0) {
        const assetBase = pw.assetRelPath?.split('/').pop() ?? '';
        const boardAlreadyInserted = Boolean(
          pw.op === 'create_board' && pw.assetRelPath && assetBase && det.raw.includes(assetBase),
        );
        if (boardAlreadyInserted) {
          resolvingPendingRef.current = true;
          setResolvingPending(true);
          const expectedEtag = partialPendingEtagsRef.current[ovKey] ?? pw.baseEtag ?? det.meta.etag;
          try {
            try {
              await notesCall(
                'notes.resolvePending',
                { pendingId: pw.pendingId, approve: true, editedRaw: det.raw, expectedEtag },
                srcStr,
              );
            } catch (e) {
              if (isNotesConflictError(e)) {
                await resolvePendingConflict(pw, det.raw, reqKey);
                return;
              }
              throw e;
            }
            clearPendingOverride(ovKey);
            invalidateNoteAsset(pw.vaultId, pw.assetRelPath!, srcStr);
            await refreshNotesBootstrap(srcStr || undefined);
            toast(t('saved'));
            if (activeKeyRef.current === reqKey) {
              await loadNote(true);
            }
          } catch (e) {
            errorToast(e);
          } finally {
            resolvingPendingRef.current = false;
            setResolvingPending(false);
          }
        } else {
          await handleRejectAllPending();
        }
      } else {
        setPendingOverrides((cur) => ({ ...cur, [ovKey]: nextProposed }));
      }
    },
    [pendingWrite, pendingOverrides, srcStr, clearPendingOverride, loadNote, handleRejectAllPending, resolvePendingConflict],
  );

  const handleRestoreTrash = useCallback(async () => {
    if (notFoundState?.kind !== 'trashed' || restoringTrash) return;
    const reqKey = activeKeyRef.current;
    setRestoringTrash(true);
    try {
      const res = await notesCall<{ note: NoteDetail }>(
        'notes.restore',
        { vaultId, path: notFoundState.meta.path },
        srcStr,
      );
      toast(t('restoredNote', { title: res.note.meta.title }));
      if (activeKeyRef.current !== reqKey) return;
      if (res.note.meta.path !== notePath) {
        if (onRenamedRef.current) {
          onRenamedRef.current(tabPath, noteTabPath(vaultId, res.note.meta.path));
        } else {
          openFileInPanel(hostId, sessionId, noteTabPath(vaultId, res.note.meta.path));
        }
      } else {
        await loadNote(true);
      }
    } catch (e) {
      errorToast(e);
    } finally {
      setRestoringTrash(false);
    }
  }, [notFoundState, restoringTrash, vaultId, srcStr, notePath, tabPath, hostId, sessionId, loadNote]);

  const handleRetryOffline = useCallback(async () => {
    if (retryingOffline) return;
    setRetryingOffline(true);
    try {
      await refreshNotesBootstrap();
    } finally {
      setRetryingOffline(false);
    }
  }, [retryingOffline]);

  const displayTitle = detail?.meta.title || noteTabLabel(tabPath);
  const artifactBadge = formatArtifactBadge(detail?.meta.artifactType);

  const headerControls = (
    <div className="ne-subbar ntp-bar">
      <div className="ntp-bar-left">
        <Icon name={isNotebook ? 'code' : isHtml ? 'globe' : isCanvas ? 'layers' : 'note'} size={13} />
        <span className="truncate ntp-title" title={notePath || tabPath}>
          {displayTitle}
        </span>
        {artifactBadge && <span className="ntp-badge">{artifactBadge}</span>}
        {!isOffline && detail && !pendingCreate && (
          <span className={`ne-save-dot hide-mobile ${saveState}`}>
            {saveState === 'saving' ? t('saving') : saveState === 'saved' ? t('saved') : ''}
          </span>
        )}
      </div>

      <div className="ntp-bar-right">
        {!isOffline && detail && !pendingCreate && (
          isHtml ? (
            <div className="nv-seg ntp-seg" role="group" aria-label={t('htmlViewMode')}>
              <button
                type="button"
                className={`nv-seg-btn${htmlMode === 'preview' ? ' active' : ''}`}
                aria-pressed={htmlMode === 'preview'}
                onClick={() => setHtmlMode('preview')}
              >
                {t('htmlModePreview')}
              </button>
              {fullscreen && (
                <button
                  type="button"
                  className={`nv-seg-btn${htmlMode === 'split' ? ' active' : ''}`}
                  aria-pressed={htmlMode === 'split'}
                  onClick={() => setHtmlMode('split')}
                >
                  {t('htmlModeSplit')}
                </button>
              )}
              <button
                type="button"
                className={`nv-seg-btn${htmlMode === 'source' ? ' active' : ''}`}
                aria-pressed={htmlMode === 'source'}
                onClick={() => setHtmlMode('source')}
              >
                {t('htmlModeSource')}
              </button>
            </div>
          ) : isCanvas ? (
            <div className="nv-seg ntp-seg" role="group" aria-label={t('canvasViewMode')}>
              <button
                type="button"
                className={`nv-seg-btn${canvasMode === 'canvas' ? ' active' : ''}`}
                aria-pressed={canvasMode === 'canvas'}
                onClick={() => setCanvasMode('canvas')}
              >
                {t('canvasModeBoard')}
              </button>
              <button
                type="button"
                className={`nv-seg-btn${canvasMode === 'raw' ? ' active' : ''}`}
                aria-pressed={canvasMode === 'raw'}
                onClick={() => setCanvasMode('raw')}
              >
                {t('canvasModeRaw')}
              </button>
            </div>
          ) : isNotebook ? (
            <div className="nv-seg ntp-seg" role="group" aria-label={tNb('viewModeToggle')}>
              <button
                type="button"
                className={`nv-seg-btn${notebookMode === 'notebook' ? ' active' : ''}`}
                aria-pressed={notebookMode === 'notebook'}
                onClick={() => setNotebookMode('notebook')}
              >
                {tNb('previewMode')}
              </button>
              <button
                type="button"
                className={`nv-seg-btn${notebookMode === 'raw' ? ' active' : ''}`}
                aria-pressed={notebookMode === 'raw'}
                onClick={() => setNotebookMode('raw')}
              >
                {tNb('rawJsonMode')}
              </button>
            </div>
          ) : (
            <div className="nv-seg ntp-seg" role="group" aria-label={t('notes')}>
              {(['live', 'read', 'source'] as const).map((m) => (
                <button
                  key={m}
                  type="button"
                  className={`nv-seg-btn${editorMode === m ? ' active' : ''}`}
                  aria-pressed={editorMode === m}
                  onClick={() => setEditorMode(m)}
                >
                  {m === 'live' ? t('modeLive') : m === 'read' ? t('modeRead') : t('modeSource')}
                </button>
              ))}
            </div>
          )
        )}

        {!isOffline && detail && (
          <button
            type="button"
            className="icon-btn ntp-ic-btn"
            title={t('insertIntoChat')}
            aria-label={t('insertIntoChat')}
            onClick={handleQuoteWholeNote}
          >
            <Icon name="quote" size={13} />
          </button>
        )}

        <button
          type="button"
          className="btn soft xs ntp-open-btn"
          title={t('openFullNote')}
          onClick={openInNotes}
        >
          <Icon name="external" size={12} />
          <span className="hide-mobile">{t('openFullNote')}</span>
        </button>

        {!hidePanelActions && onFullscreen && (
          <button
            type="button"
            className="icon-btn ntp-ic-btn hide-mobile"
            title={fullscreen ? tFp('exitFullScreen') : tFp('fullScreen')}
            aria-label={fullscreen ? tFp('exitFullScreen') : tFp('fullScreen')}
            onClick={onFullscreen}
          >
            <Icon name={fullscreen ? 'minimize' : 'maximize'} size={13} />
          </button>
        )}

        {!hidePanelActions && onClose && (
          <button
            type="button"
            className="icon-btn ntp-ic-btn"
            title={t('close')}
            aria-label={t('close')}
            onClick={onClose}
          >
            <Icon name="x" size={13} />
          </button>
        )}
      </div>
    </div>
  );

  // Offline state
  if (isOffline) {
    return (
      <div className="note-doc-pane note-tab-pane">
        {headerControls}
        <div className="ne-empty" style={{ padding: '32px 24px', textAlign: 'center' }}>
          <Icon name="note" size={28} />
          <div style={{ fontWeight: 600, color: 'var(--text)' }}>{t('offlineTitle')}</div>
          <p style={{ margin: 0, maxWidth: 340, lineHeight: 1.55 }}>{t('offlineBody')}</p>
          <button
            type="button"
            className="btn primary small"
            disabled={retryingOffline}
            onClick={() => void handleRetryOffline()}
          >
            <Icon name="refresh" size={13} />
            <span>{t('refresh')}</span>
          </button>
        </div>
      </div>
    );
  }

  // Initial loading state
  if (loading && !detail) {
    return (
      <div className="note-doc-pane note-tab-pane">
        {headerControls}
        <div className="ne-empty">
          <span className="spinner mini" />
          <span>{tFp('loading')}</span>
        </div>
      </div>
    );
  }

  // Trashed note recovery state
  if (notFoundState?.kind === 'trashed') {
    return (
      <div className="note-doc-pane note-tab-pane">
        {headerControls}
        <div className="ne-empty" style={{ padding: '32px 24px', textAlign: 'center' }}>
          <Icon name="trash" size={28} />
          <div style={{ fontWeight: 600, color: 'var(--text)' }}>
            {t('movedToTrash', { title: notFoundState.meta.title })}
          </div>
          <div className="mono muted small">{notFoundState.meta.path}</div>
          <div className="row" style={{ marginTop: 6 }}>
            <button
              type="button"
              className="btn primary small"
              disabled={restoringTrash}
              onClick={() => void handleRestoreTrash()}
            >
              <Icon name="undo" size={13} />
              <span>{t('restoreNote')}</span>
            </button>
            <button type="button" className="btn soft small" onClick={openInNotes}>
              <Icon name="external" size={13} />
              <span>{t('notes')}</span>
            </button>
          </div>
        </div>
      </div>
    );
  }

  // Missing note or load error state
  if (notFoundState?.kind === 'missing' || (!detail && loadError)) {
    return (
      <div className="note-doc-pane note-tab-pane">
        {headerControls}
        <div className="ne-empty" style={{ padding: '32px 24px', textAlign: 'center' }}>
          <Icon name="note" size={28} />
          <div style={{ fontWeight: 600, color: 'var(--text)' }}>
            {loadError || tErr('notes.notFound')}
          </div>
          {notePath && <div className="mono muted small">{notePath}</div>}
          <div className="row" style={{ marginTop: 6 }}>
            <button
              type="button"
              className="btn soft small"
              onClick={() => void loadNote(true)}
            >
              <Icon name="refresh" size={13} />
              <span>{t('refresh')}</span>
            </button>
            <button type="button" className="btn primary small" onClick={openInNotes}>
              <Icon name="external" size={13} />
              <span>{t('notes')}</span>
            </button>
          </div>
        </div>
      </div>
    );
  }

  if (!detail) {
    return (
      <div className="note-doc-pane note-tab-pane">
        {headerControls}
        <div className="ne-empty">
          <Icon name="note" size={28} />
        </div>
      </div>
    );
  }

  return (
    <div className="note-doc-pane note-tab-pane">
      {headerControls}

      {/* External Disk Conflict Banner (Markdown, HTML, and Notebook) */}
      {!pendingCreate && saveState === 'conflict' && (
        <div className="ne-conflict-bar">
          <span>{t('conflictBanner')}</span>
          <div className="ne-conflict-acts">
            <button
              type="button"
              className="btn soft xs"
              onClick={() => {
                cancelPendingSave(detail.meta.path);
                setSaveState('idle');
                void loadNote(true);
              }}
            >
              {t('conflictReload')}
            </button>
            <button
              type="button"
              className="btn primary xs"
              onClick={() => {
                const d = draftRawRef.current;
                if (d) void commitSave(d.path, d.raw, undefined, d.vaultId, d.src);
              }}
            >
              {t('conflictKeepMine')}
            </button>
          </div>
        </div>
      )}

      {/* Staged Create Pending Banner (Confirm Mode, not yet on disk) */}
      {pendingCreate && (
        <div className="ne-diff-bar">
          <span className="ne-diff-bar-title truncate">
            <Icon name="noteProposal" size={13} />
            <span className="truncate">
              {pendingCreate.summary || t('aiActivityPending', { title: detail.meta.title })}
            </span>
          </span>
          <div className="ne-diff-bar-acts">
            <button
              type="button"
              className="btn xs"
              disabled={resolvingPending}
              onClick={() => void handleResolvePendingCreate(false)}
            >
              {t('reject')}
            </button>
            <button
              type="button"
              className="btn xs note-btn-accept"
              disabled={resolvingPending}
              onClick={() => void handleResolvePendingCreate(true)}
            >
              <Icon name="check" size={11} />
              <span>{t('approve')}</span>
            </button>
          </div>
        </div>
      )}

      {/* Existing Note Pending Whiteboard Diff Card */}
      {isBoardPending && pendingWrite && pendingWrite.proposedAssetBase64 && (
        <div className="ne-board-diff-bar">
          <div className="ne-board-diff-head">
            <span className="ne-diff-bar-title">
              <Icon name="noteProposal" size={13} />
              <span>{pendingWrite.summary || t('aiBoardProposalTitle')}</span>
            </span>
            {activeDiffSummary && (
              <>
                <span className="diff-add">{`+${activeDiffSummary.totalAdded}`}</span>
                <span className="diff-del">{`-${activeDiffSummary.totalRemoved}`}</span>
              </>
            )}
            <div className="ne-diff-bar-acts">
              <button
                type="button"
                className="btn xs"
                disabled={resolvingPending}
                onClick={() => void handleRejectAllPending()}
              >
                {t('aiDiffRejectAll')}
              </button>
              <button
                type="button"
                className="btn xs note-btn-accept"
                disabled={resolvingPending}
                onClick={() => void handleAcceptAllPending()}
              >
                <Icon name="check" size={11} /> {t('aiDiffAcceptAll')}
              </button>
            </div>
          </div>
          <div className={`ne-board-diff-grid${pendingWrite.op === 'create_board' ? ' is-single' : ''}`}>
            {pendingWrite.op === 'patch_board' && (
              <div className="ne-board-diff-card">
                <div className="ne-board-diff-label">{t('aiBoardBefore')}</div>
                {pendingBeforeBoardUrl ? (
                  <img
                    className="ne-board-diff-img"
                    src={pendingBeforeBoardUrl}
                    alt={t('aiBoardBefore')}
                    onClick={() => openImage(pendingBeforeBoardUrl)}
                  />
                ) : (
                  <div className="ne-board-diff-empty">…</div>
                )}
              </div>
            )}
            <div className="ne-board-diff-card is-after">
              <div className="ne-board-diff-label">
                {pendingWrite.op === 'create_board' ? t('aiBoardNewPreview') : t('aiBoardAfter')}
              </div>
              <img
                className="ne-board-diff-img"
                src={`data:image/png;base64,${pendingWrite.proposedAssetBase64}`}
                alt={pendingWrite.op === 'create_board' ? t('aiBoardNewPreview') : t('aiBoardAfter')}
                onClick={() => openImage(`data:image/png;base64,${pendingWrite.proposedAssetBase64}`)}
              />
            </div>
          </div>
        </div>
      )}

      {/* Existing Markdown Pending Text Diff Bar */}
      {!pendingCreate && !isBoardPending && !isNotebook && !isHtml && !isCanvas && pendingWrite && activeDiffSummary && (
        <div className="ne-diff-bar">
          <span className="ne-diff-bar-title">
            <Icon name="noteProposal" size={13} />
            <span>{t('aiDiffProposalCount', { count: Math.max(1, activeDiffSummary.hunks.length) })}</span>
          </span>
          <span className="diff-add">{`+${activeDiffSummary.totalAdded}`}</span>
          <span className="diff-del">{`-${activeDiffSummary.totalRemoved}`}</span>
          <div className="ne-diff-bar-acts">
            <button
              type="button"
              className="btn xs"
              disabled={resolvingPending}
              onClick={() => void handleRejectAllPending()}
            >
              {t('aiDiffRejectAll')}
            </button>
            <button
              type="button"
              className="btn xs note-btn-accept"
              disabled={resolvingPending}
              onClick={() => void handleAcceptAllPending()}
            >
              <Icon name="check" size={11} /> {t('aiDiffAcceptAll')}
            </button>
          </div>
        </div>
      )}

      {/* Pending Delete Banner (when op === 'delete' has no proposedRaw) */}
      {!pendingCreate && !isBoardPending && pendingWrite && !activePendingProposed && (
        <div className="ne-diff-bar">
          <span className="ne-diff-bar-title truncate">
            <Icon name="trash" size={13} />
            <span className="truncate">
              {pendingWrite.summary || t('aiActivityDeleted', { title: detail.meta.title })}
            </span>
          </span>
          <div className="ne-diff-bar-acts">
            <button
              type="button"
              className="btn xs"
              disabled={resolvingPending}
              onClick={() => void handleRejectAllPending()}
            >
              {t('reject')}
            </button>
            <button
              type="button"
              className="btn xs note-btn-accept"
              disabled={resolvingPending}
              onClick={() => void handleAcceptAllPending()}
            >
              <Icon name="check" size={11} /> {t('approve')}
            </button>
          </div>
        </div>
      )}

      {/* Document Body: Jupyter Notebook (.ipynb), HTML Artifact (.html), or Markdown (.md) */}
      {isNotebook ? (
        <div className="ne-body-wrap">
          <Suspense fallback={null}>
          <NotebookView
            ref={notebookRef}
            raw={effectiveNotebookRaw}
            path={detail.meta.path}
            readOnly={Boolean(pendingCreate)}
            dirty={saveState === 'conflict'}
            compact={!fullscreen}
            viewMode={notebookMode}
            onViewModeChange={setNotebookMode}
            hideModeToggle
            hideStatusBar={!fullscreen}
            jumpCellIndex={nbJump?.cellIndex ?? null}
            jumpSeq={nbJump?.seq ?? 0}
            pendingRaw={pendingCreate ? null : pendingWrite?.proposedRaw ?? null}
            pendingSummary={pendingCreate ? undefined : pendingWrite?.summary}
            onAcceptPending={
              !pendingCreate && pendingWrite?.proposedRaw
                ? () => void handleAcceptAllPending()
                : undefined
            }
            onRejectPending={
              !pendingCreate && pendingWrite?.proposedRaw
                ? () => void handleRejectAllPending()
                : undefined
            }
            onChange={pendingCreate ? undefined : handleNotebookChange}
            onSave={pendingCreate ? undefined : handleNotebookSave}
            onLoadOutput={pendingCreate ? undefined : handleLoadNotebookOutput}
            onLoadFullRaw={handleLoadFullRaw}
            onConflictReload={handleConflictReload}
            onResolveImage={handleResolveNotebookImage}
            onOpenWikilink={(target) => void handleOpenWikilink(target)}
            onOpenNoteLink={handleNotebookOpenNoteLink}
            onExportMarkdown={pendingCreate ? undefined : () => void handleExportMarkdown()}
            onQuoteCell={handleQuoteCell}
          />
          </Suspense>
        </div>
      ) : isCanvas ? (
        <div className="ne-body-wrap">
          <Suspense fallback={null}>
            <CanvasView
              key={`${detail.meta.vaultId}::${detail.meta.path}`}
              vaultId={detail.meta.vaultId}
              canvasPath={detail.meta.path}
              raw={detail.raw}
              notesSrc={srcStr}
              readOnly={Boolean(pendingCreate)}
              mode={canvasMode}
              onModeChange={setCanvasMode}
              hideModeToggle
              allNotes={allNotes}
              pendingWrite={pendingCreate ? null : pendingWrite}
              pendingProposedRaw={pendingCreate ? null : pendingWrite?.proposedRaw ?? null}
              onChangeRaw={pendingCreate ? () => {} : handleChangeRaw}
              onOpenWikilink={(target, opts) => void handleOpenWikilink(target, opts)}
              onAcceptAllPending={
                !pendingCreate && pendingWrite?.proposedRaw
                  ? () => void handleAcceptAllPending()
                  : undefined
              }
              onRejectAllPending={
                !pendingCreate && pendingWrite?.proposedRaw
                  ? () => void handleRejectAllPending()
                  : undefined
              }
            />
          </Suspense>
        </div>
      ) : isHtml ? (
        <div className="ne-body-wrap">
          <Suspense fallback={null}>
          <HtmlArtifactView
            raw={detail.raw}
            path={detail.meta.path}
            readOnly={Boolean(pendingCreate)}
            compact={!fullscreen}
            mode={htmlMode}
            onModeChange={setHtmlMode}
            hideModeBar
            hideStatusBar={!fullscreen}
            pendingRaw={pendingCreate ? null : pendingWrite?.proposedRaw ?? null}
            pendingSummary={pendingCreate ? undefined : pendingWrite?.summary}
            onAcceptPending={
              !pendingCreate && pendingWrite?.proposedRaw
                ? () => void handleAcceptAllPending()
                : undefined
            }
            onRejectPending={
              !pendingCreate && pendingWrite?.proposedRaw
                ? () => void handleRejectAllPending()
                : undefined
            }
            onChange={pendingCreate ? undefined : handleChangeRaw}
            onSave={pendingCreate ? undefined : handleNotebookSave}
          />
          </Suspense>
        </div>
      ) : (
        <div className="ne-body-wrap">
          <div className="ne-doc-scroll" style={{ padding: '18px 22px 48px' }}>
            <div className="ne-doc-canvas" style={{ maxWidth: 760 }}>
              <Suspense fallback={null}>
              <NoteEditor
                src={srcStr}
                detail={detail}
                mode={pendingCreate ? 'read' : editorMode}
                allNotes={allNotes}
                allTags={allTags}
                jumpLine={jumpLine}
                pendingWrite={!pendingCreate && activePendingProposed ? pendingWrite : null}
                pendingProposedRaw={!pendingCreate ? activePendingProposed : null}
                onChangeRaw={handleChangeRaw}
                onOpenWikilink={(target, opts) => void handleOpenWikilink(target, opts)}
                onOpenNoteAtLine={(targetPath, opts) => {
                  if (isPdfVirtualTab(targetPath)) {
                    navigate({
                      kind: 'notes',
                      vaultId: vaultId || 'default',
                      path: targetPath,
                      anchor: opts?.jumpLine ? `page=${opts.jumpLine}` : undefined,
                      src: srcStr || undefined,
                    });
                    return;
                  }
                  const cur = detailRef.current;
                  if (cur && targetPath === cur.meta.path && opts?.jumpLine) {
                    setJumpLine({ line: opts.jumpLine, seq: ++jumpSeqRef.current });
                    return;
                  }
                  if (opts?.newTab) {
                    navigate({
                      kind: 'notes',
                      vaultId: vaultId || 'default',
                      path: targetPath,
                      src: srcStr || undefined,
                    });
                    return;
                  }
                  openFileInPanel(
                    hostId,
                    sessionId,
                    noteTabPath(vaultId || 'default', targetPath),
                    opts?.jumpLine ? { line: opts.jumpLine } : undefined,
                  );
                }}
                onToggleReadCheck={(line, checked) => {
                  if (pendingCreate) return false;
                  const reqKey = activeKeyRef.current;
                  void flushPendingSaveAsync()
                    .then(() =>
                      notesCall<{ note: NoteDetail }>(
                        'notes.toggleCheck',
                        { vaultId: detail.meta.vaultId, path: detail.meta.path, line, checked },
                        srcStr,
                      ),
                    )
                    .then((res) => {
                      if (res?.note && activeKeyRef.current === reqKey) {
                        detailRef.current = res.note;
                        lastLoadedRef.current = res.note;
                        setDetail(res.note);
                      }
                    })
                    .catch(errorToast);
                  return true;
                }}
                onAskAiSelection={handleQuoteSelection}
                onAcceptHunk={pendingCreate ? undefined : (hunkId) => void handleAcceptHunk(hunkId)}
                onRejectHunk={pendingCreate ? undefined : (hunkId) => void handleRejectHunk(hunkId)}
              />
              </Suspense>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
