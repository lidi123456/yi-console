// Master-Detail Session Notes Workbench Modal:
// Left rail manages multi-note navigation (live search across linked & vault notes,
// format filter chips, artifact vs reference grouping, multi-select batch citation,
// hover quick-cite & unlink, and single-note quick-link suggestions).
// Right pane renders a calm paper reading view (deduplicated heading, dot status picker,
// interactive checklist with live progress bar, Markdown / Notebook / HTML / Canvas previews,
// and single primary cite-in-chat CTA).

import { Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { ImgCtx } from '../../chatImages';
import { addContextRefToChat } from '../../contextRefs';
import { getT, useLang } from '../../i18n';
import {
  effectiveNotesSrc,
  ensureSessionNotesMcp,
  loadNoteAssetUrl,
  notesCall,
  openQuickCapture,
  unmapHost,
  useNotesState,
  type NoteDetail,
  type NoteMeta,
  type NoteStatus,
  type NotesListResult,
} from '../../notes';
import { noteTabPath } from '../../noteTabPath';
import { errorToast, getState, navigate, openFileInPanel, toast, useStore } from '../../store';
import { fmtSize, timeAgo } from '../../util';
import { ChatMarkdown } from '../ChatMarkdown';
import { Icon, type IconName } from '../Icon';
import { parseCanvasJson } from '../canvas/canvasModel';
import { notebookToMarkdown, parseNotebook, type NotebookOutputRef } from '../notebook/nbModel';
import { capHtmlContextText } from './noteCopilotContext';
import {
  extractCheckboxes,
  isArtifactRole,
  partitionSessionNotes,
  sessionNoteKind,
  sessionNoteLinkKey,
  stripDuplicateLeadingHeading,
  type LinkedSessionNoteEntry,
  type SessionNoteFilterKind,
  type SessionNoteKind,
} from './sessionNotesModel';

const NotebookView = lazy(() => import('../notebook/NotebookView').then((m) => ({ default: m.NotebookView })));
const HtmlArtifactView = lazy(() => import('./HtmlArtifactView').then((m) => ({ default: m.HtmlArtifactView })));

const t = getT('notes');

export interface SessionNotesTabProps {
  hostId: string;
  sessionId: string;
  projectName?: string;
  onClose?: () => void;
}

type StatusKey = '' | 'todo' | 'in_progress' | 'in_review' | 'done' | 'archived';

const STATUS_OPTIONS: StatusKey[] = ['', 'todo', 'in_progress', 'in_review', 'done', 'archived'];

const HIGHER_OVERLAY_SELECTOR =
  '.notes-qc-modal, .notes-qs-modal, .html-art-root.is-fullscreen, .lightbox, .palette-scrim, .dlg-bg, .ctx-menu, .ctx-scrim, .upgrade-bg, [data-agent-picker], .excalidraw-modal-bg, .pdf-fs-scrim';

function kindIconName(kind: SessionNoteKind): IconName {
  if (kind === 'notebook') return 'book';
  if (kind === 'html') return 'globe';
  if (kind === 'canvas') return 'layers';
  return 'note';
}

function statusDotClass(status: NoteStatus | null | undefined): string {
  if (status === 'todo') return 'dot-todo';
  if (status === 'in_progress') return 'dot-progress';
  if (status === 'in_review') return 'dot-review';
  if (status === 'done') return 'dot-done';
  if (status === 'archived') return 'dot-archived';
  return 'dot-none';
}

function statusShortLabel(status: NoteStatus | null | undefined): string {
  if (status === 'todo') return t('statusTodo');
  if (status === 'in_progress') return t('statusInProgress');
  if (status === 'in_review') return t('statusInReview');
  if (status === 'done') return t('statusDone');
  if (status === 'archived') return t('statusArchived');
  return t('pureNote');
}

function entryNoteTitle(entry: LinkedSessionNoteEntry): string {
  return entry.note?.title || entry.link.relPath;
}

function kindShortLabel(kind: SessionNoteKind): string {
  if (kind === 'notebook') return t('sessionNotesDocNotebook');
  if (kind === 'html') return t('sessionNotesDocHtml');
  if (kind === 'canvas') return t('sessionNotesDocCanvas');
  return t('pureNote');
}

function renderChecklistInline(text: string) {
  const parts = text.split(/(`[^`]+`)/g);
  if (parts.length === 1) return text;
  return parts.map((seg, i) =>
    seg.length >= 2 && seg.startsWith('`') && seg.endsWith('`') ? (
      <code key={i} className="sn-chk-code">
        {seg.slice(1, -1)}
      </code>
    ) : (
      seg
    ),
  );
}

function buildNoteCitationPayload(detail: NoteDetail) {
  const docKind = sessionNoteKind(detail.meta, detail.meta.path);
  let content = detail.body || detail.raw;
  if (docKind === 'notebook') {
    const parsedNb = parseNotebook(detail.raw);
    if (parsedNb.doc) {
      content = notebookToMarkdown(parsedNb.doc, detail.meta.title);
    }
  } else if (docKind === 'html') {
    content = capHtmlContextText(detail.raw || '');
  } else if (docKind === 'canvas') {
    content = (detail.raw || '').slice(0, 24_000);
  }
  return {
    kind: 'note' as const,
    path: detail.meta.path,
    label: detail.meta.title,
    fromLine: 1,
    toLine: Math.max(1, content.split('\n').length),
    content,
    vaultId: detail.meta.vaultId,
  };
}

export function SessionNotesTab({ hostId, sessionId, projectName, onClose }: SessionNotesTabProps) {
  const lang = useLang();
  const ns = useNotesState((s) => s);
  const hostEntry = useStore((st) => st.hosts.find((h) => h.config.id === hostId));
  const effSrc = effectiveNotesSrc();
  const desktopHost = effSrc ? unmapHost(effSrc, hostId) ?? hostId : hostId;

  const [items, setItems] = useState<LinkedSessionNoteEntry[]>([]);
  const [vaultNotes, setVaultNotes] = useState<NoteMeta[]>([]);
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const [activeDetail, setActiveDetail] = useState<NoteDetail | null>(null);
  const [loading, setLoading] = useState(false);
  const [detailLoading, setDetailLoading] = useState(false);

  const [query, setQuery] = useState('');
  const [kindFilter, setKindFilter] = useState<SessionNoteFilterKind>('all');
  const [batchKeys, setBatchKeys] = useState<string[]>([]);
  const [batchBusy, setBatchBusy] = useState(false);
  const [statusMenuOpen, setStatusMenuOpen] = useState(false);
  const [mobileView, setMobileView] = useState<'list' | 'detail'>('list');

  const activeKeyRef = useRef<string | null>(null);
  activeKeyRef.current = activeKey;
  const activeDetailRef = useRef<NoteDetail | null>(null);
  activeDetailRef.current = activeDetail;
  const detailCacheRef = useRef<Map<string, NoteDetail>>(new Map());
  const reqSeqRef = useRef(0);
  const detailSeqRef = useRef(0);
  const aliveRef = useRef(true);
  const searchInputRef = useRef<HTMLInputElement>(null);
  const statusWrapRef = useRef<HTMLDivElement>(null);
  const mobileInitRef = useRef(false);

  useEffect(() => {
    aliveRef.current = true;
    return () => {
      aliveRef.current = false;
    };
  }, []);

  // Close status menu on outside click and handle Escape cleanly without hijacking higher overlays or fullscreen views.
  useEffect(() => {
    const onDown = (e: MouseEvent) => {
      if (statusMenuOpen && statusWrapRef.current && !statusWrapRef.current.contains(e.target as Node)) {
        setStatusMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.isComposing || e.keyCode === 229) return;
      if (e.key !== 'Escape') return;
      if (document.querySelector(HIGHER_OVERLAY_SELECTOR)) return;
      if (statusMenuOpen) {
        e.preventDefault();
        e.stopPropagation();
        setStatusMenuOpen(false);
      } else if (onClose) {
        e.preventDefault();
        e.stopPropagation();
        onClose();
      }
    };
    document.addEventListener('mousedown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [statusMenuOpen, onClose]);

  const mdCtx = useMemo<ImgCtx>(
    () => ({
      hostId,
      hostName: hostEntry?.config.name || hostId,
      local: hostEntry ? hostEntry.config.kind === 'local' : hostId === 'local',
      cwd: '',
      sessionId,
    }),
    [hostId, hostEntry, sessionId],
  );

  const clearActiveDetail = useCallback(() => {
    detailSeqRef.current++;
    setDetailLoading(false);
    activeDetailRef.current = null;
    setActiveDetail(null);
  }, []);

  const getFreshCachedDetail = useCallback((key: string, expectedEtag?: string): NoteDetail | null => {
    const cached = detailCacheRef.current.get(key) ?? null;
    if (!cached) return null;
    if (expectedEtag && cached.meta.etag !== expectedEtag) {
      detailCacheRef.current.delete(key);
      return null;
    }
    return cached;
  }, []);

  const loadDetailByKey = useCallback(
    async (vaultId: string, relPath: string, expectedEtag?: string, opts?: { force?: boolean }) => {
      const k = sessionNoteLinkKey(vaultId, relPath);
      const seq = ++detailSeqRef.current;
      setActiveKey(k);
      activeKeyRef.current = k;
      const force = Boolean(opts?.force);
      if (force) {
        detailCacheRef.current.delete(k);
      }
      const cached = force ? null : getFreshCachedDetail(k, expectedEtag);
      if (cached) {
        setDetailLoading(false);
        activeDetailRef.current = cached;
        setActiveDetail(cached);
        if (expectedEtag && cached.meta.etag === expectedEtag) return;
      } else {
        activeDetailRef.current = null;
        setActiveDetail(null);
        setDetailLoading(true);
      }
      const d = await notesCall<NoteDetail>('notes.get', { vaultId, path: relPath }).catch(() => null);
      if (!aliveRef.current || seq !== detailSeqRef.current) return;
      setDetailLoading(false);
      if (d) {
        detailCacheRef.current.set(k, d);
        activeDetailRef.current = d;
        setActiveDetail(d);
        setItems((prev) => {
          const idx = prev.findIndex(
            (it) => it.link.vaultId === d.meta.vaultId && it.link.relPath === d.meta.path && it.note?.etag !== d.meta.etag,
          );
          if (idx < 0) return prev;
          const next = [...prev];
          next[idx] = { ...next[idx], note: d.meta };
          return next;
        });
      } else if (!cached) {
        activeDetailRef.current = null;
        setActiveDetail(null);
      }
    },
    [getFreshCachedDetail],
  );

  const loadLinks = useCallback(async (opts?: { forceReloadActive?: boolean }) => {
    if (!ns.bootstrap) return;
    const seq = ++reqSeqRef.current;
    setLoading(true);
    try {
      const [linksRes, vaultRes] = await Promise.all([
        notesCall<{ items: LinkedSessionNoteEntry[] }>('notes.links.list', {
          hostId: desktopHost,
          sessionId,
        }),
        notesCall<NotesListResult>('notes.list', {
          vaultId: ns.bootstrap.activeVaultId,
          sort: 'updated',
        }).catch(() => ({ notes: [] as NoteMeta[] })),
      ]);
      if (!aliveRef.current || seq !== reqSeqRef.current) return;
      const list = linksRes.items ?? [];
      setItems(list);
      setVaultNotes(vaultRes.notes ?? []);

      // Prune stale, missing, or unlinked cache entries and batch selection keys.
      const etagByKey = new Map<string, string>();
      const validKeys = new Set<string>();
      for (const x of list) {
        const k = sessionNoteLinkKey(x.link.vaultId, x.link.relPath);
        validKeys.add(k);
        if (x.note?.etag) etagByKey.set(k, x.note.etag);
      }
      for (const [k, cached] of detailCacheRef.current.entries()) {
        const latestEtag = etagByKey.get(k);
        if (!latestEtag || cached.meta.etag !== latestEtag) {
          detailCacheRef.current.delete(k);
        }
      }
      setBatchKeys((prev) => prev.filter((k) => validKeys.has(k)));

      if (!mobileInitRef.current) {
        mobileInitRef.current = true;
        setMobileView(list.length === 1 ? 'detail' : 'list');
      }

      const curKey = activeKeyRef.current;
      const curMatch = curKey ? list.find((x) => sessionNoteLinkKey(x.link.vaultId, x.link.relPath) === curKey) : null;
      const target = curMatch ?? list.find((x) => Boolean(x.note)) ?? list[0] ?? null;

      if (target && target.note) {
        const forceReload = Boolean(opts?.forceReloadActive);
        await loadDetailByKey(
          target.link.vaultId,
          target.link.relPath,
          forceReload ? undefined : target.note.etag,
          { force: forceReload },
        );
      } else if (target) {
        const k = sessionNoteLinkKey(target.link.vaultId, target.link.relPath);
        setActiveKey(k);
        activeKeyRef.current = k;
        clearActiveDetail();
      } else {
        setActiveKey(null);
        activeKeyRef.current = null;
        clearActiveDetail();
      }
    } catch {
      if (!aliveRef.current || seq !== reqSeqRef.current) return;
      setItems([]);
    } finally {
      if (aliveRef.current && seq === reqSeqRef.current) {
        setLoading(false);
      }
    }
  }, [ns.bootstrap, desktopHost, sessionId, ns.version, loadDetailByKey, clearActiveDetail]);

  useEffect(() => {
    void loadLinks();
  }, [loadLinks]);

  const partition = useMemo(
    () => partitionSessionNotes(items, vaultNotes, query, kindFilter, projectName),
    [items, vaultNotes, query, kindFilter, projectName],
  );

  // Reset format filter automatically if that format disappears after unlinking.
  useEffect(() => {
    if (kindFilter !== 'all' && !partition.availableKinds.includes(kindFilter)) {
      setKindFilter('all');
    }
  }, [kindFilter, partition.availableKinds]);

  const activeEntry = useMemo(
    () =>
      activeKey
        ? items.find((it) => sessionNoteLinkKey(it.link.vaultId, it.link.relPath) === activeKey) ?? null
        : null,
    [items, activeKey],
  );

  const handleSelectLinkedNote = useCallback(
    async (it: LinkedSessionNoteEntry) => {
      setStatusMenuOpen(false);
      setMobileView('detail');
      if (!it.note) {
        const k = sessionNoteLinkKey(it.link.vaultId, it.link.relPath);
        setActiveKey(k);
        activeKeyRef.current = k;
        clearActiveDetail();
        return;
      }
      await loadDetailByKey(it.link.vaultId, it.link.relPath, it.note.etag);
    },
    [loadDetailByKey, clearActiveDetail],
  );

  const handleLinkVaultNote = useCallback(
    async (note: NoteMeta) => {
      try {
        await notesCall('notes.links.add', {
          vaultId: note.vaultId,
          path: note.path,
          hostId: desktopHost,
          sessionId,
          role: 'ref',
        });
        const nextKey = sessionNoteLinkKey(note.vaultId, note.path);
        setActiveKey(nextKey);
        activeKeyRef.current = nextKey;
        setQuery('');
        setMobileView('detail');
        toast(t('sessionNotesLinkedToast', { title: note.title }));
        await loadLinks();
      } catch (err) {
        errorToast(err);
      }
    },
    [desktopHost, sessionId, loadLinks],
  );

  const handleUnlinkEntry = useCallback(
    async (entry: LinkedSessionNoteEntry) => {
      try {
        const title = entryNoteTitle(entry);
        await notesCall('notes.links.remove', {
          id: entry.link.id,
          vaultId: entry.link.vaultId,
          path: entry.link.relPath,
          hostId: entry.link.hostId,
          sessionId: entry.link.sessionId,
        });
        const k = sessionNoteLinkKey(entry.link.vaultId, entry.link.relPath);
        detailCacheRef.current.delete(k);
        setBatchKeys((prev) => prev.filter((x) => x !== k));
        if (activeKeyRef.current === k) {
          setActiveKey(null);
          activeKeyRef.current = null;
          clearActiveDetail();
          setMobileView('list');
        }
        toast(t('sessionNotesUnlinkedToast', { title }));
        await loadLinks();
      } catch (err) {
        errorToast(err);
      }
    },
    [loadLinks, clearActiveDetail],
  );

  const citeDetails = useCallback(
    (details: NoteDetail[]) => {
      if (details.length === 0) return;
      for (const d of details) {
        addContextRefToChat(sessionId, buildNoteCitationPayload(d), { focus: false });
      }
      const sess = getState().sessions[hostId]?.find((s) => s.id === sessionId);
      if (sess) void ensureSessionNotesMcp(hostId, sess, { onCite: true });
      if (details.length > 1) {
        toast(t('sessionNotesCitedBatch', { count: details.length }));
      } else {
        toast(t('insertIntoChat'));
      }
    },
    [hostId, sessionId],
  );

  const handleQuickCiteEntry = useCallback(
    async (entry: LinkedSessionNoteEntry) => {
      if (!entry.note) return;
      const k = sessionNoteLinkKey(entry.link.vaultId, entry.link.relPath);
      let d = getFreshCachedDetail(k, entry.note.etag);
      if (!d) {
        d = await notesCall<NoteDetail>('notes.get', {
          vaultId: entry.link.vaultId,
          path: entry.link.relPath,
        }).catch((err) => {
          errorToast(err);
          return null;
        });
        if (d) detailCacheRef.current.set(k, d);
      }
      if (d) citeDetails([d]);
    },
    [citeDetails, getFreshCachedDetail],
  );

  const handleBatchCite = useCallback(async () => {
    if (batchKeys.length === 0 || batchBusy) return;
    setBatchBusy(true);
    try {
      const selectedEntries = items.filter(
        (it) => Boolean(it.note) && batchKeys.includes(sessionNoteLinkKey(it.link.vaultId, it.link.relPath)),
      );
      const details = await Promise.all(
        selectedEntries.map(async (it) => {
          const k = sessionNoteLinkKey(it.link.vaultId, it.link.relPath);
          const cached = getFreshCachedDetail(k, it.note?.etag);
          if (cached) return cached;
          const fetched = await notesCall<NoteDetail>('notes.get', {
            vaultId: it.link.vaultId,
            path: it.link.relPath,
          }).catch(() => null);
          if (fetched) detailCacheRef.current.set(k, fetched);
          return fetched;
        }),
      );
      const ready = details.filter((d): d is NoteDetail => Boolean(d));
      if (ready.length > 0) {
        citeDetails(ready);
        setBatchKeys([]);
      }
    } finally {
      if (aliveRef.current) setBatchBusy(false);
    }
  }, [batchKeys, batchBusy, items, citeDetails, getFreshCachedDetail]);

  const toggleBatchKey = useCallback((k: string) => {
    setBatchKeys((prev) => (prev.includes(k) ? prev.filter((x) => x !== k) : [...prev, k]));
  }, []);

  const syncUpdatedDetail = useCallback((updated: NoteDetail) => {
    const k = sessionNoteLinkKey(updated.meta.vaultId, updated.meta.path);
    detailCacheRef.current.set(k, updated);
    if (activeKeyRef.current === k) {
      activeDetailRef.current = updated;
      setActiveDetail(updated);
    }
    setItems((prev) =>
      prev.map((it) =>
        it.link.vaultId === updated.meta.vaultId && it.link.relPath === updated.meta.path
          ? { ...it, note: updated.meta }
          : it,
      ),
    );
  }, []);

  const visibleDetail =
    activeDetail && activeKey === sessionNoteLinkKey(activeDetail.meta.vaultId, activeDetail.meta.path)
      ? activeDetail
      : null;

  const handleStatusChange = useCallback(
    async (val: StatusKey) => {
      if (!visibleDetail) return;
      setStatusMenuOpen(false);
      const targetVault = visibleDetail.meta.vaultId;
      const targetPath = visibleDetail.meta.path;
      const nextStatus = (val || null) as NoteStatus | null;
      const res = await notesCall<{ note: NoteDetail }>('notes.save', {
        vaultId: targetVault,
        path: targetPath,
        properties: { status: nextStatus },
      }).catch((err) => {
        errorToast(err);
        return null;
      });
      if (res && aliveRef.current) {
        syncUpdatedDetail(res.note);
      }
    },
    [visibleDetail, syncUpdatedDetail],
  );

  const handleOpenQuickCapture = useCallback(() => {
    openQuickCapture({
      project: projectName,
      asTodo: true,
      linkHostId: desktopHost,
      linkSessionId: sessionId,
    });
  }, [projectName, desktopHost, sessionId]);

  const activeVaultId = visibleDetail?.meta.vaultId ?? '';
  const activePath = visibleDetail?.meta.path ?? '';
  const activeEtag = visibleDetail?.meta.etag ?? '';

  const handleLoadNotebookOutput = useCallback(
    async (ref: NotebookOutputRef): Promise<{ value: unknown; mime: string } | null> => {
      if (!activeVaultId || !activePath) return null;
      const res = await notesCall<{ value: unknown; mime: string }>('notes.notebookOutput', {
        vaultId: activeVaultId,
        path: activePath,
        refId: ref.id,
        expectedEtag: activeEtag,
        sha256: ref.sha256,
      });
      return res ? { value: res.value, mime: res.mime } : null;
    },
    [activeVaultId, activePath, activeEtag],
  );

  const handleResolveNotebookImage = useCallback(
    (relPath: string) => {
      if (!activeVaultId || !activePath) return Promise.resolve(null);
      return loadNoteAssetUrl(activeVaultId, relPath, activePath, effSrc ?? undefined);
    },
    [activeVaultId, activePath, effSrc],
  );

  const handleConflictReload = useCallback(() => {
    if (activeKeyRef.current) {
      detailCacheRef.current.delete(activeKeyRef.current);
    }
    void loadLinks({ forceReloadActive: true });
  }, [loadLinks]);

  const filterChips = useMemo(() => {
    const labelMap: Record<SessionNoteKind, string> = {
      markdown: t('sessionNotesFilterDoc'),
      html: t('sessionNotesFilterHtml'),
      notebook: t('sessionNotesFilterNotebook'),
      canvas: t('sessionNotesFilterCanvas'),
    };
    return [
      { id: 'all' as const, label: `${t('sessionNotesFilterAll')} ${items.length}` },
      ...partition.availableKinds.map((k) => ({ id: k, label: labelMap[k] })),
    ];
  }, [items.length, partition.availableKinds, lang]);

  const activeKind: SessionNoteKind = visibleDetail
    ? sessionNoteKind(visibleDetail.meta, visibleDetail.meta.path)
    : 'markdown';
  const activeIsNotebook = Boolean(visibleDetail && activeKind === 'notebook');
  const activeIsHtml = Boolean(visibleDetail && activeKind === 'html');
  const activeIsCanvas = Boolean(visibleDetail && activeKind === 'canvas');

  const checkboxes = useMemo(() => {
    if (!visibleDetail || activeIsNotebook || activeIsHtml || activeIsCanvas) return [];
    return extractCheckboxes(visibleDetail.body, visibleDetail.frontmatterLines);
  }, [visibleDetail, activeIsNotebook, activeIsHtml, activeIsCanvas]);

  const { displayBody, subtitle } = useMemo(() => {
    if (!visibleDetail || activeIsNotebook || activeIsHtml || activeIsCanvas) {
      return { displayBody: '', subtitle: null as string | null };
    }
    return stripDuplicateLeadingHeading(visibleDetail.body, visibleDetail.meta.title);
  }, [visibleDetail, activeIsNotebook, activeIsHtml, activeIsCanvas]);

  if (!ns.bootstrap) {
    return (
      <div className="sn-offline">
        {onClose && (
          <div className="sn-offline-hd">
            <span className="sn-rail-title">
              <Icon name="note" size={14} />
              <span>{t('sessionNotesTitle')}</span>
            </span>
            <button type="button" className="icon-btn" onClick={onClose} aria-label={t('close')}>
              <Icon name="x" size={15} />
            </button>
          </div>
        )}
        <div className="sn-empty">
          <div className="sn-empty-ic">
            <Icon name="note" size={20} />
          </div>
          <p className="sn-empty-title">{t('offlineTitle')}</p>
        </div>
      </div>
    );
  }

  const checksDoneCount = checkboxes.filter((c) => c.checked).length;
  const checksPct = checkboxes.length > 0 ? Math.round((checksDoneCount / checkboxes.length) * 100) : 0;

  const renderLinkedRow = (entry: LinkedSessionNoteEntry) => {
    const k = sessionNoteLinkKey(entry.link.vaultId, entry.link.relPath);
    const kind = sessionNoteKind(entry.note, entry.link.relPath);
    const isAct = activeKey === k;
    const isBatched = batchKeys.includes(k);
    const title = entryNoteTitle(entry);
    const hasChecks = (entry.note?.checksTotal ?? 0) > 0;
    return (
      <div
        key={entry.link.id}
        className={`sn-row ${isAct ? 'active' : ''} ${isBatched ? 'is-batched' : ''}`}
        role="button"
        tabIndex={0}
        aria-current={isAct ? 'true' : undefined}
        onClick={() => void handleSelectLinkedNote(entry)}
        onKeyDown={(e) => {
          if (e.target !== e.currentTarget) return;
          if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            void handleSelectLinkedNote(entry);
          }
        }}
      >
        <span
          className="sn-row-lead"
          onClick={(e) => e.stopPropagation()}
        >
          <span className="sn-row-ic">
            <Icon name={kindIconName(kind)} size={14} />
          </span>
          {entry.note && (
            <input
              type="checkbox"
              className="sn-row-cb"
              checked={isBatched}
              aria-label={t('sessionNotesSelectForBatch')}
              title={t('sessionNotesSelectForBatch')}
              onChange={() => toggleBatchKey(k)}
            />
          )}
        </span>
        <div className="sn-row-main">
          <span className="sn-row-title truncate">{title}</span>
          <span className="sn-row-sub">
            <span className={`note-dot ${statusDotClass(entry.note?.status)}`} />
            <span className="truncate">
              {kind === 'markdown' ? statusShortLabel(entry.note?.status) : kindShortLabel(kind)}
            </span>
            {hasChecks && entry.note && (
              <span className="sn-row-checks">
                · {t('checksProgress', { done: entry.note.checksDone, total: entry.note.checksTotal })}
              </span>
            )}
          </span>
        </div>
        <span className="sn-row-acts" onClick={(e) => e.stopPropagation()}>
          {entry.note && (
            <button
              type="button"
              className="sn-row-act"
              title={t('sessionNotesQuickCite')}
              aria-label={t('sessionNotesQuickCite')}
              onClick={() => void handleQuickCiteEntry(entry)}
            >
              <Icon name="send" size={12} />
            </button>
          )}
          <button
            type="button"
            className="sn-row-act danger"
            title={t('unlinkSession')}
            aria-label={t('unlinkSession')}
            onClick={() => void handleUnlinkEntry(entry)}
          >
            <Icon name="x" size={12} />
          </button>
        </span>
      </div>
    );
  };

  const hasQuery = query.trim().length > 0;
  const showFormatFilters = !hasQuery && items.length > 2 && partition.availableKinds.length > 1;

  return (
    <div className={`sn-workbench ${mobileView === 'detail' ? 'is-mobile-detail' : ''}`}>
      {/* Left Rail: Multi-note index, search-to-link, format filters, grouping & batch cite */}
      <aside className={`sn-rail ${batchKeys.length > 0 ? 'has-batch' : ''}`}>
        <div className="sn-rail-hd">
          <div className="sn-rail-title">
            <span className="sn-rail-title-ic">
              <Icon name="note" size={14} />
            </span>
            <span>{t('sessionNotesTitle')}</span>
            <span className="sn-rail-cnt">{items.length}</span>
          </div>
          <div className="sn-rail-hd-acts">
            <button type="button" className="btn xs sn-new-btn" onClick={handleOpenQuickCapture}>
              <Icon name="plus" size={12} /> {t('sessionNotesNewShort')}
            </button>
            {onClose && (
              <button
                type="button"
                className="icon-btn sn-mobile-only"
                onClick={onClose}
                aria-label={t('close')}
              >
                <Icon name="x" size={15} />
              </button>
            )}
          </div>
        </div>

        <div className="sn-search-wrap">
          <div className="sn-search">
            <Icon name="search" size={13} />
            <input
              ref={searchInputRef}
              type="text"
              className="sn-search-input"
              value={query}
              placeholder={t('sessionNotesSearchPh')}
              onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => {
                if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                if (e.key === 'Enter' && hasQuery && partition.vaultMatches.length > 0) {
                  e.preventDefault();
                  void handleLinkVaultNote(partition.vaultMatches[0]);
                }
              }}
            />
            {hasQuery && (
              <button
                type="button"
                className="sn-search-clear"
                aria-label={t('close')}
                onClick={() => setQuery('')}
              >
                <Icon name="x" size={12} />
              </button>
            )}
          </div>
        </div>

        {showFormatFilters && (
          <div className="sn-filters">
            {filterChips.map((chip) => (
              <button
                key={chip.id}
                type="button"
                className={`sn-filter-chip ${kindFilter === chip.id ? 'active' : ''}`}
                onClick={() => setKindFilter(chip.id)}
              >
                {chip.label}
              </button>
            ))}
          </div>
        )}

        <div className="sn-list">
          {hasQuery && (
            <>
              <div className="sn-sec-lbl">
                <span>{t('sessionNotesGroupVault')}</span>
                <span className="sn-sec-cnt">{partition.vaultMatches.length}</span>
              </div>
              {partition.vaultMatches.length > 0 ? (
                partition.vaultMatches.map((note) => {
                  const kind = sessionNoteKind(note, note.path);
                  return (
                    <button
                      key={`v:${note.vaultId}:${note.path}`}
                      type="button"
                      className="sn-row sn-row-vault"
                      onClick={() => void handleLinkVaultNote(note)}
                    >
                      <span className="sn-row-add-ic">
                        <Icon name="plus" size={13} />
                      </span>
                      <div className="sn-row-main">
                        <span className="sn-row-title truncate">{note.title}</span>
                        <span className="sn-row-sub">
                          <Icon name={kindIconName(kind)} size={11} />
                          <span className="truncate">{note.path}</span>
                        </span>
                      </div>
                    </button>
                  );
                })
              ) : (
                <div className="sn-list-muted">{t('sessionNotesNoVaultMatches')}</div>
              )}
            </>
          )}

          {partition.filteredLinked.length > 0 ? (
            partition.showGroups ? (
              <>
                <div className="sn-sec-lbl">
                  <span>{t('sessionNotesGroupArtifacts')}</span>
                  <span className="sn-sec-cnt">{partition.artifacts.length}</span>
                </div>
                {partition.artifacts.map(renderLinkedRow)}
                <div className="sn-sec-lbl">
                  <span>{t('sessionNotesGroupRefs')}</span>
                  <span className="sn-sec-cnt">{partition.references.length}</span>
                </div>
                {partition.references.map(renderLinkedRow)}
              </>
            ) : (
              <>
                <div className="sn-sec-lbl">
                  <span>{t('sessionNotesGroupLinked')}</span>
                  <span className="sn-sec-cnt">{partition.filteredLinked.length}</span>
                </div>
                {partition.filteredLinked.map(renderLinkedRow)}
              </>
            )
          ) : (
            !loading && (
              <div className="sn-list-muted">
                {items.length > 0 ? t('sessionNotesNoMatches') : t('sessionNotesEmpty')}
              </div>
            )
          )}

          {!hasQuery && partition.recentSuggestions.length > 0 && (
            <div className="sn-suggest">
              <div className="sn-suggest-hd">{t('sessionNotesSuggestTitle')}</div>
              {partition.recentSuggestions.map((note) => (
                <button
                  key={`s:${note.vaultId}:${note.path}`}
                  type="button"
                  className="sn-suggest-row"
                  onClick={() => void handleLinkVaultNote(note)}
                >
                  <span className="sn-row-add-ic">
                    <Icon name="plus" size={12} />
                  </span>
                  <span className="truncate">{note.title}</span>
                </button>
              ))}
            </div>
          )}
        </div>

        {batchKeys.length > 0 && (
          <div className="sn-batch-bar">
            <span className="sn-batch-cnt">{t('sessionNotesBatchSelected', { n: batchKeys.length })}</span>
            <div className="sn-batch-acts">
              <button type="button" className="btn subtle xs" onClick={() => setBatchKeys([])}>
                {t('cancel')}
              </button>
              <button
                type="button"
                className="btn xs sn-primary-btn"
                disabled={batchBusy}
                onClick={() => void handleBatchCite()}
              >
                <Icon name="send" size={11} /> {t('sessionNotesBatchCite')}
              </button>
            </div>
          </div>
        )}
      </aside>

      {/* Right Reading Pane: Calm paper canvas, deduplicated title, checklist, rich previews */}
      <section className="sn-main">
        <div className="sn-main-hd">
          <div className="sn-main-hd-left">
            <button
              type="button"
              className="btn subtle xs sn-mobile-only sn-mobile-back"
              onClick={() => setMobileView('list')}
            >
              <Icon name="back" size={13} /> {t('sessionNotesListBack', { n: items.length })}
            </button>
            {visibleDetail ? (
              <div className="sn-crumb" title={visibleDetail.meta.path}>
                <Icon name={kindIconName(activeKind)} size={13} />
                <span className="truncate">{visibleDetail.meta.path}</span>
              </div>
            ) : (
              <span className="sn-crumb-empty truncate">{t('sessionNotesSelectPrompt')}</span>
            )}
          </div>

          <div className="sn-main-acts">
            {visibleDetail && !activeIsCanvas && !activeIsHtml && !activeIsNotebook && (
              <div className="sn-status-wrap" ref={statusWrapRef}>
                <button
                  type="button"
                  className="sn-status-btn"
                  aria-haspopup="menu"
                  aria-expanded={statusMenuOpen}
                  onClick={() => setStatusMenuOpen((v) => !v)}
                >
                  <span className={`note-dot ${statusDotClass(visibleDetail.meta.status)}`} />
                  <span>{statusShortLabel(visibleDetail.meta.status)}</span>
                  <Icon name="down" size={11} />
                </button>
                {statusMenuOpen && (
                  <div className="sn-status-menu" role="menu">
                    {STATUS_OPTIONS.map((opt) => {
                      const cur = (visibleDetail.meta.status ?? '') as StatusKey;
                      const isSel = cur === opt;
                      return (
                        <button
                          key={opt || 'none'}
                          type="button"
                          role="menuitemradio"
                          aria-checked={isSel}
                          className={`sn-status-opt ${isSel ? 'active' : ''}`}
                          onClick={() => void handleStatusChange(opt)}
                        >
                          <span className={`note-dot ${statusDotClass((opt || null) as NoteStatus | null)}`} />
                          <span>{statusShortLabel((opt || null) as NoteStatus | null)}</span>
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>
            )}
            {visibleDetail && (activeIsCanvas || activeIsHtml || activeIsNotebook) && (
              <span className="sn-kind-pill">
                <Icon name={kindIconName(activeKind)} size={12} />
                <span>{kindShortLabel(activeKind)}</span>
              </span>
            )}
            {visibleDetail && (
              <>
                <button
                  type="button"
                  className="icon-btn sn-hd-ic"
                  title={t('openInSplit')}
                  aria-label={t('openInSplit')}
                  onClick={() => {
                    openFileInPanel(
                      hostId,
                      sessionId,
                      noteTabPath(visibleDetail.meta.vaultId, visibleDetail.meta.path),
                    );
                    onClose?.();
                  }}
                >
                  <Icon name="panelRight" size={14} />
                </button>
                <button
                  type="button"
                  className="icon-btn sn-hd-ic"
                  title={t('openFullNote')}
                  aria-label={t('openFullNote')}
                  onClick={() => {
                    navigate({
                      kind: 'notes',
                      vaultId: visibleDetail.meta.vaultId,
                      path: visibleDetail.meta.path,
                      src: effectiveNotesSrc() || undefined,
                    });
                    onClose?.();
                  }}
                >
                  <Icon name="external" size={14} />
                </button>
              </>
            )}
            {onClose && (
              <button type="button" className="icon-btn sn-hd-ic" onClick={onClose} aria-label={t('close')}>
                <Icon name="x" size={15} />
              </button>
            )}
          </div>
        </div>

        {items.length === 0 && !loading ? (
          <div className="sn-empty">
            <div className="sn-empty-ic">
              <Icon name="note" size={20} />
            </div>
            <p className="sn-empty-title">{t('sessionNotesEmpty')}</p>
            <p className="sn-empty-sub">{t('sessionNotesEmptyHint')}</p>
            <div className="sn-empty-acts">
              <button
                type="button"
                className="btn small"
                onClick={() => {
                  setMobileView('list');
                  searchInputRef.current?.focus();
                }}
              >
                <Icon name="link" size={12} /> {t('sessionNotesLink')}
              </button>
              <button type="button" className="btn small sn-primary-btn" onClick={handleOpenQuickCapture}>
                <Icon name="plus" size={12} /> {t('sessionNotesNew')}
              </button>
            </div>
          </div>
        ) : activeEntry && !activeEntry.note ? (
          <div className="sn-empty">
            <div className="sn-empty-ic">
              <Icon name="alert" size={20} />
            </div>
            <p className="sn-empty-title">{activeEntry.link.relPath}</p>
            <p className="sn-empty-sub">{t('sessionNotesMissingNote')}</p>
            <div className="sn-empty-acts">
              <button
                type="button"
                className="btn danger-soft small"
                onClick={() => void handleUnlinkEntry(activeEntry)}
              >
                {t('unlinkSession')}
              </button>
            </div>
          </div>
        ) : visibleDetail ? (
          <>
            <div className={`sn-paper ${activeIsNotebook || activeIsHtml ? 'is-embed' : ''}`}>
              <div className="sn-doc-head">
                <h2 className="sn-doc-title">{visibleDetail.meta.title}</h2>
                {subtitle && <p className="sn-doc-sub">{subtitle}</p>}
              </div>

              {checkboxes.length > 0 && (
                <div className="sn-checks-card">
                  <div className="sn-checks-hd">
                    <span>{t('sessionNotesChecklist')}</span>
                    <span className="sn-checks-stat">
                      {t('sessionNotesChecklistStat', {
                        done: checksDoneCount,
                        total: checkboxes.length,
                        pct: checksPct,
                      })}
                    </span>
                  </div>
                  <div className="sn-checks-track">
                    <div className="sn-checks-fill" style={{ width: `${checksPct}%` }} />
                  </div>
                  <div className="sn-checks-list">
                    {checkboxes.map((cb) => (
                      <label key={cb.line} className={`sn-chk-row ${cb.checked ? 'done' : ''}`}>
                        <input
                          type="checkbox"
                          checked={cb.checked}
                          onChange={async (e) => {
                            const targetVault = visibleDetail.meta.vaultId;
                            const targetPath = visibleDetail.meta.path;
                            const res = await notesCall<{ note: NoteDetail }>('notes.toggleCheck', {
                              vaultId: targetVault,
                              path: targetPath,
                              line: cb.line,
                              checked: e.target.checked,
                            }).catch((err) => {
                              errorToast(err);
                              return null;
                            });
                            if (res && aliveRef.current) {
                              syncUpdatedDetail(res.note);
                            }
                          }}
                        />
                        <span>{renderChecklistInline(cb.text)}</span>
                      </label>
                    ))}
                  </div>
                </div>
              )}

              {activeIsNotebook ? (
                <div className="sn-embed-frame">
                  <Suspense fallback={null}>
                    <NotebookView
                      raw={visibleDetail.raw}
                      path={visibleDetail.meta.path}
                      readOnly
                      compact
                      onLoadOutput={handleLoadNotebookOutput}
                      onConflictReload={handleConflictReload}
                      onResolveImage={handleResolveNotebookImage}
                    />
                  </Suspense>
                </div>
              ) : activeIsHtml ? (
                <div className="sn-embed-frame">
                  <Suspense fallback={null}>
                    <HtmlArtifactView
                      raw={visibleDetail.raw}
                      path={visibleDetail.meta.path}
                      readOnly
                      compact
                      hideStatusBar
                    />
                  </Suspense>
                </div>
              ) : activeIsCanvas ? (
                (() => {
                  const parsedCanvas = parseCanvasJson(visibleDetail.raw || '');
                  const cNodes = parsedCanvas.doc.nodes;
                  const cEdges = parsedCanvas.doc.edges;
                  return (
                    <div className="sn-canvas-card">
                      <div className="sn-canvas-summary">
                        <Icon name="layers" size={14} />
                        <span>{t('canvasStats', { nodes: cNodes.length, edges: cEdges.length })}</span>
                      </div>
                      {cNodes.length > 0 ? (
                        <div className="sn-canvas-grid">
                          {cNodes.slice(0, 12).map((cn) => {
                            const label =
                              cn.type === 'group'
                                ? cn.label || t('canvasDefaultGroupLabel')
                                : cn.type === 'file'
                                  ? cn.file
                                  : cn.type === 'link'
                                    ? cn.url
                                    : cn.text
                                        .split(/\r?\n/)
                                        .find((l) => l.trim())
                                        ?.replace(/^#+\s*/, '')
                                        .trim() || t('canvasAddText');
                            const ic: IconName =
                              cn.type === 'group'
                                ? 'layers'
                                : cn.type === 'file'
                                  ? 'note'
                                  : cn.type === 'link'
                                    ? 'link'
                                    : 'text';
                            return (
                              <div key={cn.id} className="sn-canvas-item">
                                <Icon name={ic} size={12} />
                                <span className="truncate">{label}</span>
                              </div>
                            );
                          })}
                        </div>
                      ) : (
                        <div className="ncv-card-muted">{t('embedEmpty')}</div>
                      )}
                    </div>
                  );
                })()
              ) : (
                <div className="sn-prose">
                  <ChatMarkdown text={displayBody} ctx={mdCtx} embedMode="off" disableFullscreen />
                </div>
              )}
            </div>

            <div className="sn-foot">
              <div className="sn-foot-meta">
                {activeEntry && (
                  <span>
                    {isArtifactRole(activeEntry.link.role)
                      ? t('sessionNotesRoleArtifact')
                      : t('sessionNotesRoleRef')}
                  </span>
                )}
                {visibleDetail.meta.sizeBytes > 0 && (
                  <>
                    <span className="sn-meta-dot">·</span>
                    <span>{fmtSize(visibleDetail.meta.sizeBytes)}</span>
                  </>
                )}
                {visibleDetail.meta.updatedAt > 0 && (
                  <>
                    <span className="sn-meta-dot">·</span>
                    <span>{timeAgo(visibleDetail.meta.updatedAt)}</span>
                  </>
                )}
                {activeEntry && (
                  <button
                    type="button"
                    className="sn-foot-unlink"
                    onClick={() => void handleUnlinkEntry(activeEntry)}
                  >
                    {t('unlinkSession')}
                  </button>
                )}
              </div>
              <div className="sn-foot-acts">
                <button
                  type="button"
                  className="btn small"
                  onClick={() => {
                    openFileInPanel(
                      hostId,
                      sessionId,
                      noteTabPath(visibleDetail.meta.vaultId, visibleDetail.meta.path),
                    );
                    onClose?.();
                  }}
                >
                  <Icon name="panelRight" size={12} /> {t('openInSplit')}
                </button>
                <button
                  type="button"
                  className="btn small sn-primary-btn"
                  onClick={() => citeDetails([visibleDetail])}
                >
                  <Icon name="send" size={12} /> {t('insertIntoChat')}
                </button>
              </div>
            </div>
          </>
        ) : (
          <div className="sn-empty">
            {detailLoading || loading ? <span className="spinner" /> : <p className="sn-empty-sub">{t('sessionNotesSelectPrompt')}</p>}
          </div>
        )}
      </section>
    </div>
  );
}
