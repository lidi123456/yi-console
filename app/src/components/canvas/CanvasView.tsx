// Interactive JSON Canvas 1.0 (`.canvas`) infinite spatial board component.
// Features: pan & cursor-centered wheel zoom, HiDPI dot grid, viewport-culled 4 card types
// (editable Markdown text, read-only-first live file preview with cycle guard, privacy-safe link,
// child-moving group container), 4-anchor cubic Bezier edges with labels & arrowheads,
// Shift+drag marquee multi-select, Explorer drag-and-drop note-to-card creation,
// hoisted `Canvas | Raw JSON` CodeMirror 6 switcher, and inline AI PendingWrite review.

import { defaultKeymap, history, historyKeymap } from '@codemirror/commands';
import { bracketMatching, indentOnInput, LanguageDescription, syntaxHighlighting } from '@codemirror/language';
import { languages } from '@codemirror/language-data';
import { Compartment, EditorState } from '@codemirror/state';
import { EditorView, highlightActiveLine, keymap, lineNumbers } from '@codemirror/view';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { createNoteReadExtensions } from '../../chatMarkdownHtml';
import { getT, useLang } from '../../i18n';
import {
  loadNoteAssetUrl,
  notesCall,
  useNotesState,
  type EmbedResolveResult,
  type NoteMeta,
  type PendingWrite,
} from '../../notes';
import { toast } from '../../store';
import { renderDiagramMarkdown } from '../../util';
import { highlight } from '../CodeEditor';
import { Icon } from '../Icon';
import { askText, openMenu } from '../Overlay';
import { isDraftNotePath } from '../notes/noteDrafts';
import { NOTE_DRAG_MIME } from '../notes/workspace/workspaceState';
import {
  CANVAS_PRESET_COLORS,
  buildBezierEdgePath,
  chooseBestSides,
  computeFitViewTransform,
  findNodesInsideGroup,
  generateCanvasId,
  getNodeAnchorPoint,
  isCanvasPath,
  isDirectCanvasCycle,
  isNodeVisibleInViewport,
  parseCanvasJson,
  resolveCanvasColor,
  serializeCanvasJson,
  type CanvasFileNode,
  type CanvasNode,
  type CanvasSide,
  type JsonCanvasDoc,
} from './canvasModel';

const t = getT('notes');

export type CanvasViewMode = 'canvas' | 'raw';

export interface CanvasViewProps {
  vaultId: string;
  canvasPath: string;
  raw: string;
  notesSrc?: string;
  readOnly?: boolean;
  mode?: CanvasViewMode;
  onModeChange?: (mode: CanvasViewMode) => void;
  hideModeToggle?: boolean;
  allNotes: NoteMeta[];
  pendingWrite?: PendingWrite | null;
  pendingProposedRaw?: string | null;
  onChangeRaw: (nextRaw: string) => void;
  onOpenNote?: (path: string, opts?: { newTab?: boolean }) => void;
  onOpenWikilink?: (target: string, opts?: { newTab?: boolean }) => void;
  onAcceptAllPending?: () => void;
  onRejectAllPending?: () => void;
}

const IMAGE_EXT_RE = /\.(?:png|jpe?g|gif|webp|svg)$/i;
const PDF_EXT_RE = /\.pdf$/i;
const COLOR_KEYS = ['1', '2', '3', '4', '5', '6'] as const;
const SIDES: readonly CanvasSide[] = ['top', 'right', 'bottom', 'left'];

function isSafeHttpUrl(url: string): boolean {
  return /^https?:\/\//i.test(url.trim());
}

function extractDomain(url: string): string {
  try {
    return new URL(url).hostname;
  } catch {
    return url;
  }
}

/** Lightweight read-only-first preview for a JSON Canvas `file` card.
 *  Never mounts nested Tiptap editors, PDF.js iframes, or recursive Canvas instances. */
function CanvasFileCardBody({
  node,
  vaultId,
  canvasPath,
  notesSrc,
  allNotes,
  onOpenWikilink,
}: {
  node: CanvasFileNode;
  vaultId: string;
  canvasPath: string;
  notesSrc?: string;
  allNotes: NoteMeta[];
  onOpenWikilink?: (target: string, opts?: { newTab?: boolean }) => void;
}) {
  const version = useNotesState((s) => s.version);
  const assetRev = useNotesState((s) => s.assetRev);
  const filePath = node.file;
  const isCanvasTarget = isCanvasPath(filePath);
  const isCycle = isCanvasTarget && isDirectCanvasCycle(canvasPath, filePath);
  const isImage = IMAGE_EXT_RE.test(filePath);
  const isPdf = PDF_EXT_RE.test(filePath);
  const isMd = /\.md$/i.test(filePath);

  const [imgUrl, setImgUrl] = useState<string | null>(null);
  const [embedRes, setEmbedRes] = useState<EmbedResolveResult | null>(null);
  const [loading, setLoading] = useState(isImage || isMd);

  useEffect(() => {
    let alive = true;
    if (isImage) {
      setLoading(true);
      void loadNoteAssetUrl(
        vaultId,
        filePath,
        isDraftNotePath(canvasPath) ? undefined : canvasPath,
        notesSrc,
      )
        .then((u) => {
          if (alive) {
            setImgUrl(u);
            setLoading(false);
          }
        })
        .catch(() => {
          if (alive) {
            setImgUrl(null);
            setLoading(false);
          }
        });
      return () => {
        alive = false;
      };
    }
    if (isMd) {
      setLoading(true);
      const target = node.subpath ? `${filePath}${node.subpath.startsWith('#') ? node.subpath : `#${node.subpath}`}` : filePath;
      void notesCall<EmbedResolveResult>(
        'notes.resolveEmbed',
        {
          vaultId,
          sourcePath: isDraftNotePath(canvasPath) ? undefined : canvasPath,
          target,
          ancestors: isDraftNotePath(canvasPath) ? [] : [canvasPath],
        },
        notesSrc,
      )
        .then((r) => {
          if (alive) {
            setEmbedRes(r);
            setLoading(false);
          }
        })
        .catch(() => {
          if (alive) {
            setEmbedRes(null);
            setLoading(false);
          }
        });
      return () => {
        alive = false;
      };
    }
    setLoading(false);
    return undefined;
  }, [vaultId, canvasPath, notesSrc, filePath, node.subpath, isImage, isMd, version, assetRev]);

  const renderedMd = useMemo(() => {
    if (!embedRes?.markdown) return null;
    return renderDiagramMarkdown(embedRes.markdown.slice(0, 4000), {
      extraExtensions: [createNoteReadExtensions()],
    });
  }, [embedRes?.markdown]);

  if (isCycle) {
    return (
      <div className="ncv-file-notice is-warn">
        <Icon name="alert" size={14} />
        <span>{t('canvasCycleBlocked')}</span>
      </div>
    );
  }
  if (isCanvasTarget) {
    const matched = allNotes.find((n) => n.path.toLowerCase() === filePath.toLowerCase());
    return (
      <div className="ncv-file-notice">
        <Icon name="layers" size={16} />
        <div className="ncv-file-notice-txt">
          <strong>{matched?.title || filePath.split('/').pop()}</strong>
          <span>{matched?.excerpt || t('docKindCanvas')}</span>
        </div>
      </div>
    );
  }
  if (isPdf) {
    return (
      <div className="ncv-file-notice">
        <Icon name="file" size={16} />
        <div className="ncv-file-notice-txt">
          <strong>{filePath.split('/').pop()}</strong>
          <span>{node.subpath ? `${t('docKindPdf')} · ${node.subpath}` : t('docKindPdf')}</span>
        </div>
      </div>
    );
  }
  if (isImage) {
    if (loading) return <div className="ncv-card-muted">{t('embedLoading')}</div>;
    if (!imgUrl) return <div className="ncv-card-muted">{t('embedMissing', { target: filePath })}</div>;
    return <img className="ncv-file-img" src={imgUrl} alt={filePath} draggable={false} />;
  }
  if (isMd) {
    if (loading) return <div className="ncv-card-muted">{t('embedLoading')}</div>;
    if (!embedRes || embedRes.kind === 'missing') {
      return <div className="ncv-card-muted">{t('embedMissing', { target: filePath })}</div>;
    }
    if (embedRes.kind === 'cycle') {
      return <div className="ncv-file-notice is-warn">{t('canvasCycleBlocked')}</div>;
    }
    if (renderedMd) {
      return (
        <div
          className="ncv-file-md md"
          onClick={(e) => {
            const wl = (e.target as HTMLElement).closest<HTMLElement>('[data-wikilink]');
            if (wl?.dataset.wikilink && onOpenWikilink) {
              e.preventDefault();
              e.stopPropagation();
              onOpenWikilink(wl.dataset.wikilink, { newTab: e.metaKey || e.ctrlKey });
            }
          }}
          dangerouslySetInnerHTML={{ __html: renderedMd.html }}
        />
      );
    }
    return <div className="ncv-card-muted">{t('embedEmpty')}</div>;
  }

  const matched = allNotes.find((n) => n.path.toLowerCase() === filePath.toLowerCase());
  return (
    <div className="ncv-file-notice">
      <Icon name={filePath.endsWith('.ipynb') ? 'code' : /\.html?$/i.test(filePath) ? 'globe' : 'note'} size={15} />
      <div className="ncv-file-notice-txt">
        <strong>{matched?.title || filePath.split('/').pop()}</strong>
        {matched?.excerpt && <span className="truncate">{matched.excerpt}</span>}
      </div>
    </div>
  );
}

/** CodeMirror 6 Raw JSON editor used when switching Canvas into `Raw JSON` mode. */
function CanvasRawJsonEditor({
  value,
  readOnly,
  onChange,
}: {
  value: string;
  readOnly: boolean;
  onChange: (next: string) => void;
}) {
  const hostRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;
  const roCompRef = useRef(new Compartment());
  const langCompRef = useRef(new Compartment());

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    const view = new EditorView({
      parent: host,
      state: EditorState.create({
        doc: value,
        extensions: [
          lineNumbers(),
          highlightActiveLine(),
          bracketMatching(),
          indentOnInput(),
          history(),
          syntaxHighlighting(highlight),
          keymap.of([...defaultKeymap, ...historyKeymap]),
          roCompRef.current.of(EditorState.readOnly.of(readOnly)),
          langCompRef.current.of([]),
          EditorView.lineWrapping,
          EditorView.updateListener.of((u) => {
            if (u.docChanged) {
              onChangeRef.current(u.state.doc.toString());
            }
          }),
        ],
      }),
    });
    viewRef.current = view;

    const desc = LanguageDescription.matchLanguageName(languages, 'json', true);
    if (desc) {
      void desc.load().then((support) => {
        if (viewRef.current === view) {
          view.dispatch({ effects: langCompRef.current.reconfigure(support) });
        }
      });
    }
    return () => {
      view.destroy();
      if (viewRef.current === view) viewRef.current = null;
    };
  }, []);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    view.dispatch({ effects: roCompRef.current.reconfigure(EditorState.readOnly.of(readOnly)) });
  }, [readOnly]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    const cur = view.state.doc.toString();
    if (cur !== value) {
      view.dispatch({ changes: { from: 0, to: cur.length, insert: value } });
    }
  }, [value]);

  return <div ref={hostRef} className="ncv-raw-editor" />;
}

export function CanvasView({
  vaultId,
  canvasPath,
  raw,
  notesSrc,
  readOnly = false,
  mode: controlledMode,
  onModeChange,
  hideModeToggle = false,
  allNotes,
  pendingWrite,
  pendingProposedRaw,
  onChangeRaw,
  onOpenNote,
  onOpenWikilink,
  onAcceptAllPending,
  onRejectAllPending,
}: CanvasViewProps) {
  useLang();
  const [innerMode, setInnerMode] = useState<CanvasViewMode>('canvas');
  const mode = controlledMode ?? innerMode;
  const setMode = useCallback(
    (next: CanvasViewMode) => {
      if (onModeChange) onModeChange(next);
      else setInnerMode(next);
    },
    [onModeChange],
  );

  const [pendingPreview, setPendingPreview] = useState(false);
  const canPreviewPending = Boolean(pendingWrite && pendingProposedRaw);
  useEffect(() => {
    setPendingPreview(false);
  }, [pendingWrite?.pendingId, pendingProposedRaw]);
  const effectiveRaw = canPreviewPending && pendingPreview ? pendingProposedRaw! : raw;
  const effectiveReadOnly = readOnly || (canPreviewPending && pendingPreview);

  const parsed = useMemo(() => parseCanvasJson(effectiveRaw), [effectiveRaw]);
  const [doc, setDoc] = useState<JsonCanvasDoc>(parsed.doc);
  const [rawDraft, setRawDraft] = useState<string>(effectiveRaw);
  const [rawParseError, setRawParseError] = useState<string | null>(parsed.error);
  const lastEmittedRef = useRef<string>(effectiveRaw);

  useEffect(() => {
    if (effectiveRaw === lastEmittedRef.current) return;
    lastEmittedRef.current = effectiveRaw;
    setRawDraft(effectiveRaw);
    setDoc(parsed.doc);
    setRawParseError(parsed.error);
  }, [effectiveRaw, parsed]);

  const docRef = useRef<JsonCanvasDoc>(doc);
  docRef.current = doc;
  const rawParseErrorRef = useRef<string | null>(rawParseError);
  rawParseErrorRef.current = rawParseError;

  const commitDoc = useCallback(
    (updater: (cur: JsonCanvasDoc) => JsonCanvasDoc) => {
      if (effectiveReadOnly || rawParseErrorRef.current) return;
      const next = updater(docRef.current);
      docRef.current = next;
      setDoc(next);
      const serialized = serializeCanvasJson(next);
      lastEmittedRef.current = serialized;
      setRawDraft(serialized);
      setRawParseError(null);
      onChangeRaw(serialized);
    },
    [effectiveReadOnly, onChangeRaw],
  );

  const stageRef = useRef<HTMLDivElement>(null);
  const [stageSize, setStageSize] = useState({ width: 0, height: 0 });
  const [pan, setPan] = useState({ x: 180, y: 120 });
  const [zoom, setZoom] = useState(1);
  const [isPanning, setIsPanning] = useState(false);
  const panRef = useRef(pan);
  panRef.current = pan;
  const zoomRef = useRef(zoom);
  zoomRef.current = zoom;

  const [selectedNodeIds, setSelectedNodeIds] = useState<Set<string>>(new Set());
  const [selectedEdgeId, setSelectedEdgeId] = useState<string | null>(null);
  const [editingNodeId, setEditingNodeId] = useState<string | null>(null);
  const [dragDropOver, setDragDropOver] = useState(false);

  // Interactive gesture state
  const [marquee, setMarquee] = useState<{ x1: number; y1: number; x2: number; y2: number } | null>(null);
  const [draftEdge, setDraftEdge] = useState<{
    fromNodeId: string;
    fromSide: CanvasSide;
    toWorldX: number;
    toWorldY: number;
    hoverNodeId: string | null;
    hoverSide: CanvasSide | null;
  } | null>(null);

  const didAutoFitRef = useRef<string>('');
  const dragCleanupRef = useRef<(() => void) | null>(null);

  useEffect(
    () => () => {
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
    },
    [],
  );

  // Observe stage dimensions for accurate viewport culling & fit-to-view
  useEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const updateSize = () => {
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) {
        setStageSize((cur) =>
          Math.abs(cur.width - r.width) < 1 && Math.abs(cur.height - r.height) < 1
            ? cur
            : { width: r.width, height: r.height },
        );
      }
    };
    updateSize();
    if (typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(updateSize);
    ro.observe(el);
    return () => ro.disconnect();
  }, [mode]);

  const fitView = useCallback(() => {
    const el = stageRef.current;
    const w = el?.clientWidth || stageSize.width || 900;
    const h = el?.clientHeight || stageSize.height || 600;
    const next = computeFitViewTransform(docRef.current.nodes, w, h, 72);
    setPan({ x: next.panX, y: next.panY });
    setZoom(next.zoom);
  }, [stageSize.width, stageSize.height]);

  // Auto-fit once per opened canvas file when stage measures
  useEffect(() => {
    if (mode !== 'canvas') return;
    const key = `${vaultId}:${canvasPath}`;
    if (didAutoFitRef.current === key) return;
    if (stageSize.width <= 0 || stageSize.height <= 0) return;
    didAutoFitRef.current = key;
    const next = computeFitViewTransform(docRef.current.nodes, stageSize.width, stageSize.height, 72);
    setPan({ x: next.panX, y: next.panY });
    setZoom(next.zoom);
  }, [mode, vaultId, canvasPath, stageSize.width, stageSize.height]);

  const screenToWorld = useCallback((clientX: number, clientY: number): { x: number; y: number } => {
    const r = stageRef.current?.getBoundingClientRect();
    const sx = clientX - (r?.left ?? 0);
    const sy = clientY - (r?.top ?? 0);
    return {
      x: (sx - panRef.current.x) / zoomRef.current,
      y: (sy - panRef.current.y) / zoomRef.current,
    };
  }, []);

  const viewportCenterWorld = useCallback((): { x: number; y: number } => {
    const w = stageRef.current?.clientWidth || stageSize.width;
    const h = stageRef.current?.clientHeight || stageSize.height;
    return {
      x: (w / 2 - panRef.current.x) / zoomRef.current,
      y: (h / 2 - panRef.current.y) / zoomRef.current,
    };
  }, [stageSize.width, stageSize.height]);

  // Cursor-centered zoom (native non-passive wheel listener so preventDefault works cleanly in Chromium/WebKit)
  useEffect(() => {
    if (mode !== 'canvas') return;
    const stage = stageRef.current;
    if (!stage) return;
    const onWheel = (e: WheelEvent) => {
      // Allow natural scrolling inside long text/file card bodies unless Ctrl/Cmd-zooming
      const targetEl = e.target as HTMLElement | null;
      if (!e.ctrlKey && !e.metaKey && targetEl?.closest('.ncv-card-body-scroll')) {
        const box = targetEl.closest<HTMLElement>('.ncv-card-body-scroll')!;
        if (box.scrollHeight > box.clientHeight + 2) {
          return;
        }
      }
      e.preventDefault();
      const r = stage.getBoundingClientRect();
      const mx = e.clientX - r.left;
      const my = e.clientY - r.top;
      const curZ = zoomRef.current;
      const factor = e.deltaY < 0 ? 1.1 : 1 / 1.1;
      const nextZ = Math.max(0.15, Math.min(2.5, curZ * factor));
      const wx = (mx - panRef.current.x) / curZ;
      const wy = (my - panRef.current.y) / curZ;
      setZoom(nextZ);
      setPan({ x: mx - wx * nextZ, y: my - wy * nextZ });
    };
    stage.addEventListener('wheel', onWheel, { passive: false });
    return () => stage.removeEventListener('wheel', onWheel);
  }, [mode]);

  const zoomBy = useCallback(
    (factor: number) => {
      const w = stageRef.current?.clientWidth || stageSize.width;
      const h = stageRef.current?.clientHeight || stageSize.height;
      const curZ = zoomRef.current;
      const nextZ = Math.max(0.15, Math.min(2.5, curZ * factor));
      const wx = (w / 2 - panRef.current.x) / curZ;
      const wy = (h / 2 - panRef.current.y) / curZ;
      setZoom(nextZ);
      setPan({ x: w / 2 - wx * nextZ, y: h / 2 - wy * nextZ });
    },
    [stageSize.width, stageSize.height],
  );

  // Add card helpers
  const addTextCard = useCallback(() => {
    const c = viewportCenterWorld();
    const existing = new Set(docRef.current.nodes.map((n) => n.id));
    const id = generateCanvasId(existing);
    commitDoc((cur) => ({
      ...cur,
      nodes: [
        ...cur.nodes,
        {
          id,
          type: 'text',
          x: Math.round(c.x - 140),
          y: Math.round(c.y - 80),
          width: 280,
          height: 160,
          text: '',
        },
      ],
    }));
    setSelectedNodeIds(new Set([id]));
    setSelectedEdgeId(null);
    setEditingNodeId(id);
  }, [viewportCenterWorld, commitDoc]);

  const addFileCardAt = useCallback(
    (filePath: string, worldX: number, worldY: number) => {
      if (isCanvasPath(filePath) && isDirectCanvasCycle(canvasPath, filePath)) {
        toast(t('canvasCycleBlocked'), 'error');
        return;
      }
      const existing = new Set(docRef.current.nodes.map((n) => n.id));
      const id = generateCanvasId(existing);
      commitDoc((cur) => ({
        ...cur,
        nodes: [
          ...cur.nodes,
          {
            id,
            type: 'file',
            x: Math.round(worldX - 160),
            y: Math.round(worldY - 110),
            width: 320,
            height: 220,
            file: filePath,
          },
        ],
      }));
      setSelectedNodeIds(new Set([id]));
      setSelectedEdgeId(null);
    },
    [canvasPath, commitDoc],
  );

  const openAddFileCardMenu = useCallback(
    (e: React.MouseEvent<HTMLElement>) => {
      const r = e.currentTarget.getBoundingClientRect();
      const candidates = allNotes
        .filter((n) => !n.inTrash && !isDirectCanvasCycle(canvasPath, n.path))
        .slice(0, 40);
      if (candidates.length === 0) {
        toast(t('emptyList'));
        return;
      }
      const c = viewportCenterWorld();
      openMenu(
        { clientX: r.left, clientY: r.bottom + 4 },
        candidates.map((n) => ({
          label: n.title || n.path,
          hint: n.folder || undefined,
          icon: n.docKind === 'canvas' ? 'layers' : n.docKind === 'notebook' ? 'code' : n.docKind === 'html' ? 'globe' : 'note',
          run: () => addFileCardAt(n.path, c.x, c.y),
        })),
      );
    },
    [allNotes, canvasPath, viewportCenterWorld, addFileCardAt],
  );

  const addLinkCard = useCallback(async () => {
    const url = (await askText({ title: t('canvasAddLink'), placeholder: 'https://example.com' }))?.trim();
    if (!url) return;
    if (/^[a-z][a-z0-9+.-]*:/i.test(url) && !/^https?:\/\//i.test(url)) {
      toast(t('invalidLinkUrl'), 'error');
      return;
    }
    const cleanUrl = /^https?:\/\//i.test(url) ? url : `https://${url}`;
    if (!isSafeHttpUrl(cleanUrl)) {
      toast(t('invalidLinkUrl'), 'error');
      return;
    }
    const c = viewportCenterWorld();
    const existing = new Set(docRef.current.nodes.map((n) => n.id));
    const id = generateCanvasId(existing);
    commitDoc((cur) => ({
      ...cur,
      nodes: [
        ...cur.nodes,
        {
          id,
          type: 'link',
          x: Math.round(c.x - 150),
          y: Math.round(c.y - 56),
          width: 300,
          height: 112,
          url: cleanUrl,
        },
      ],
    }));
    setSelectedNodeIds(new Set([id]));
    setSelectedEdgeId(null);
  }, [viewportCenterWorld, commitDoc]);

  const addGroupCard = useCallback(async () => {
    const label = (await askText({ title: t('canvasAddGroup'), placeholder: t('canvasGroupLabelPlaceholder') }))?.trim();
    if (label === undefined) return;
    const c = viewportCenterWorld();
    const existing = new Set(docRef.current.nodes.map((n) => n.id));
    const id = generateCanvasId(existing);
    commitDoc((cur) => ({
      ...cur,
      nodes: [
        {
          id,
          type: 'group',
          x: Math.round(c.x - 260),
          y: Math.round(c.y - 170),
          width: 520,
          height: 340,
          label: label || t('canvasDefaultGroupLabel'),
          color: '5',
        },
        ...cur.nodes,
      ],
    }));
    setSelectedNodeIds(new Set([id]));
    setSelectedEdgeId(null);
  }, [viewportCenterWorld, commitDoc]);

  const deleteSelection = useCallback(() => {
    if (effectiveReadOnly) return;
    if (selectedEdgeId) {
      const targetEdge = selectedEdgeId;
      setSelectedEdgeId(null);
      commitDoc((cur) => ({
        ...cur,
        edges: cur.edges.filter((e) => e.id !== targetEdge),
      }));
      return;
    }
    if (selectedNodeIds.size > 0) {
      const rm = new Set(selectedNodeIds);
      setSelectedNodeIds(new Set());
      setEditingNodeId(null);
      commitDoc((cur) => ({
        ...cur,
        nodes: cur.nodes.filter((n) => !rm.has(n.id)),
        edges: cur.edges.filter((e) => !rm.has(e.fromNode) && !rm.has(e.toNode)),
      }));
    }
  }, [effectiveReadOnly, selectedEdgeId, selectedNodeIds, commitDoc]);

  // Background pan or Shift+drag marquee multi-select
  const handleStagePointerDown = useCallback(
    (e: React.PointerEvent<HTMLDivElement>) => {
      if (e.target !== e.currentTarget && !(e.target as HTMLElement).classList.contains('ncv-edge-svg')) {
        return;
      }
      if (e.button !== 0 && e.button !== 1) return;
      setEditingNodeId(null);
      setSelectedEdgeId(null);

      if (e.shiftKey && e.button === 0) {
        e.preventDefault();
        const startW = screenToWorld(e.clientX, e.clientY);
        let curW = startW;
        setMarquee({ x1: startW.x, y1: startW.y, x2: startW.x, y2: startW.y });
        const onMove = (ev: PointerEvent) => {
          curW = screenToWorld(ev.clientX, ev.clientY);
          setMarquee({ x1: startW.x, y1: startW.y, x2: curW.x, y2: curW.y });
        };
        const onUp = () => {
          window.removeEventListener('pointermove', onMove);
          window.removeEventListener('pointerup', onUp);
          window.removeEventListener('pointercancel', onUp);
          dragCleanupRef.current = null;
          const minX = Math.min(startW.x, curW.x);
          const maxX = Math.max(startW.x, curW.x);
          const minY = Math.min(startW.y, curW.y);
          const maxY = Math.max(startW.y, curW.y);
          const picked = new Set<string>();
          for (const n of docRef.current.nodes) {
            if (n.x + n.width >= minX && n.x <= maxX && n.y + n.height >= minY && n.y <= maxY) {
              picked.add(n.id);
            }
          }
          setSelectedNodeIds(picked);
          setMarquee(null);
        };
        dragCleanupRef.current?.();
        dragCleanupRef.current = () => {
          window.removeEventListener('pointermove', onMove);
          window.removeEventListener('pointerup', onUp);
          window.removeEventListener('pointercancel', onUp);
        };
        window.addEventListener('pointermove', onMove);
        window.addEventListener('pointerup', onUp);
        window.addEventListener('pointercancel', onUp);
        return;
      }

      setSelectedNodeIds(new Set());
      setIsPanning(true);
      const startX = e.clientX;
      const startY = e.clientY;
      const basePan = { ...panRef.current };
      const onMove = (ev: PointerEvent) => {
        setPan({
          x: basePan.x + (ev.clientX - startX),
          y: basePan.y + (ev.clientY - startY),
        });
      };
      const onUp = () => {
        setIsPanning(false);
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onUp);
        dragCleanupRef.current = null;
      };
      dragCleanupRef.current?.();
      dragCleanupRef.current = onUp;
      window.addEventListener('pointermove', onMove);
      window.addEventListener('pointerup', onUp);
      window.addEventListener('pointercancel', onUp);
    },
    [screenToWorld],
  );

  // Drag node(s) — dragging a group automatically moves enclosed child cards!
  const startNodeDrag = useCallback(
    (e: React.PointerEvent, node: CanvasNode) => {
      if (e.button !== 0 || effectiveReadOnly) return;
      if ((e.target as HTMLElement).closest('button, input, textarea, a, .ncv-anchor, .ncv-resize-handle')) {
        return;
      }
      e.stopPropagation();
      setSelectedEdgeId(null);

      let activeSel = new Set(selectedNodeIds);
      if (e.shiftKey) {
        if (activeSel.has(node.id)) activeSel.delete(node.id);
        else activeSel.add(node.id);
        setSelectedNodeIds(activeSel);
      } else if (!activeSel.has(node.id)) {
        activeSel = new Set([node.id]);
        setSelectedNodeIds(activeSel);
      }

      const movingIds = new Set(activeSel);
      for (const n of docRef.current.nodes) {
        if (movingIds.has(n.id) && n.type === 'group') {
          for (const childId of findNodesInsideGroup(n, docRef.current.nodes)) {
            movingIds.add(childId);
          }
        }
      }

      const startPositions = new Map<string, { x: number; y: number }>();
      for (const n of docRef.current.nodes) {
        if (movingIds.has(n.id)) startPositions.set(n.id, { x: n.x, y: n.y });
      }
      const startClientX = e.clientX;
      const startClientY = e.clientY;
      let moved = false;

      const onMove = (ev: PointerEvent) => {
        const dx = (ev.clientX - startClientX) / zoomRef.current;
        const dy = (ev.clientY - startClientY) / zoomRef.current;
        if (!moved && Math.hypot(ev.clientX - startClientX, ev.clientY - startClientY) < 3) return;
        moved = true;
        const nextNodes = docRef.current.nodes.map((n) => {
          const base = startPositions.get(n.id);
          return base ? { ...n, x: Math.round(base.x + dx), y: Math.round(base.y + dy) } : n;
        });
        const nextDoc = { ...docRef.current, nodes: nextNodes };
        docRef.current = nextDoc;
        setDoc(nextDoc);
      };

      const onUp = () => {
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onUp);
        dragCleanupRef.current = null;
        if (moved) {
          commitDoc((cur) => cur);
        }
      };
      dragCleanupRef.current?.();
      dragCleanupRef.current = () => {
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onUp);
      };
      window.addEventListener('pointermove', onMove);
      window.addEventListener('pointerup', onUp);
      window.addEventListener('pointercancel', onUp);
    },
    [effectiveReadOnly, selectedNodeIds, commitDoc],
  );

  // Resize handle drag
  const startNodeResize = useCallback(
    (e: React.PointerEvent, node: CanvasNode) => {
      if (e.button !== 0 || effectiveReadOnly) return;
      e.preventDefault();
      e.stopPropagation();
      const startX = e.clientX;
      const startY = e.clientY;
      const baseW = node.width;
      const baseH = node.height;
      const minW = node.type === 'group' ? 220 : 160;
      const minH = node.type === 'group' ? 140 : 84;
      let resized = false;

      const onMove = (ev: PointerEvent) => {
        const dw = (ev.clientX - startX) / zoomRef.current;
        const dh = (ev.clientY - startY) / zoomRef.current;
        resized = true;
        const nextW = Math.max(minW, Math.round(baseW + dw));
        const nextH = Math.max(minH, Math.round(baseH + dh));
        const nextDoc = {
          ...docRef.current,
          nodes: docRef.current.nodes.map((n) => (n.id === node.id ? { ...n, width: nextW, height: nextH } : n)),
        };
        docRef.current = nextDoc;
        setDoc(nextDoc);
      };

      const onUp = () => {
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onUp);
        dragCleanupRef.current = null;
        if (resized) commitDoc((cur) => cur);
      };
      dragCleanupRef.current?.();
      dragCleanupRef.current = () => {
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onUp);
      };
      window.addEventListener('pointermove', onMove);
      window.addEventListener('pointerup', onUp);
      window.addEventListener('pointercancel', onUp);
    },
    [effectiveReadOnly, commitDoc],
  );

  // 4-anchor edge creation drag
  const startAnchorDrag = useCallback(
    (e: React.PointerEvent, fromNode: CanvasNode, fromSide: CanvasSide) => {
      if (e.button !== 0 || effectiveReadOnly) return;
      e.preventDefault();
      e.stopPropagation();
      const startPt = getNodeAnchorPoint(fromNode, fromSide);
      let curHoverNode: string | null = null;
      let curHoverSide: CanvasSide | null = null;
      setDraftEdge({
        fromNodeId: fromNode.id,
        fromSide,
        toWorldX: startPt.x,
        toWorldY: startPt.y,
        hoverNodeId: null,
        hoverSide: null,
      });

      const onMove = (ev: PointerEvent) => {
        const w = screenToWorld(ev.clientX, ev.clientY);
        const el = document.elementFromPoint(ev.clientX, ev.clientY) as HTMLElement | null;
        const anchorEl = el?.closest<HTMLElement>('[data-anchor-node]');
        const cardEl = el?.closest<HTMLElement>('[data-canvas-node]');
        curHoverNode = anchorEl?.dataset.anchorNode ?? cardEl?.dataset.canvasNode ?? null;
        curHoverSide = (anchorEl?.dataset.anchorSide as CanvasSide | undefined) ?? null;
        if (curHoverNode === fromNode.id) {
          curHoverNode = null;
          curHoverSide = null;
        }
        setDraftEdge({
          fromNodeId: fromNode.id,
          fromSide,
          toWorldX: w.x,
          toWorldY: w.y,
          hoverNodeId: curHoverNode,
          hoverSide: curHoverSide,
        });
      };

      const finish = (commit: boolean) => {
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onCancel);
        dragCleanupRef.current = null;
        setDraftEdge(null);
        if (!commit || !curHoverNode || curHoverNode === fromNode.id) return;
        const targetNode = docRef.current.nodes.find((n) => n.id === curHoverNode);
        if (!targetNode) return;
        const toSide = curHoverSide ?? chooseBestSides(fromNode, targetNode).toSide;
        const existingEdgeIds = new Set(docRef.current.edges.map((ed) => ed.id));
        const eid = generateCanvasId(existingEdgeIds);
        commitDoc((cur) => ({
          ...cur,
          edges: [
            ...cur.edges,
            {
              id: eid,
              fromNode: fromNode.id,
              fromSide,
              toNode: targetNode.id,
              toSide,
              toEnd: 'arrow',
            },
          ],
        }));
        setSelectedEdgeId(eid);
        setSelectedNodeIds(new Set());
      };
      const onUp = () => finish(true);
      const onCancel = () => finish(false);
      dragCleanupRef.current?.();
      dragCleanupRef.current = () => {
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onCancel);
      };
      window.addEventListener('pointermove', onMove);
      window.addEventListener('pointerup', onUp);
      window.addEventListener('pointercancel', onCancel);
    },
    [effectiveReadOnly, screenToWorld, commitDoc],
  );

  // Explorer drag-and-drop onto Canvas to create `file` cards
  const handleDragOver = useCallback(
    (e: React.DragEvent<HTMLDivElement>) => {
      if (effectiveReadOnly) return;
      if (e.dataTransfer.types.includes(NOTE_DRAG_MIME)) {
        e.preventDefault();
        e.dataTransfer.dropEffect = 'copy';
        setDragDropOver(true);
      }
    },
    [effectiveReadOnly],
  );

  const handleDrop = useCallback(
    (e: React.DragEvent<HTMLDivElement>) => {
      setDragDropOver(false);
      if (effectiveReadOnly) return;
      const noteRel = e.dataTransfer.getData(NOTE_DRAG_MIME)?.trim();
      if (!noteRel) return;
      e.preventDefault();
      const pt = screenToWorld(e.clientX, e.clientY);
      addFileCardAt(noteRel, pt.x, pt.y);
    },
    [effectiveReadOnly, screenToWorld, addFileCardAt],
  );

  // Compute visible viewport in world coordinates for AABB card culling
  const viewportWorld = useMemo(
    () => ({
      minX: -pan.x / zoom,
      minY: -pan.y / zoom,
      maxX: (stageSize.width - pan.x) / zoom,
      maxY: (stageSize.height - pan.y) / zoom,
    }),
    [pan.x, pan.y, zoom, stageSize.width, stageSize.height],
  );

  const nodeById = useMemo(() => new Map(doc.nodes.map((n) => [n.id, n])), [doc.nodes]);
  const visibleNodes = useMemo(() => {
    const groups: CanvasNode[] = [];
    const cards: CanvasNode[] = [];
    for (const n of doc.nodes) {
      if (!isNodeVisibleInViewport(n, viewportWorld, 260) && !selectedNodeIds.has(n.id)) continue;
      if (n.type === 'group') groups.push(n);
      else cards.push(n);
    }
    return [...groups, ...cards];
  }, [doc.nodes, viewportWorld, selectedNodeIds]);

  const selectedEdge = useMemo(
    () => (selectedEdgeId ? doc.edges.find((e) => e.id === selectedEdgeId) ?? null : null),
    [doc.edges, selectedEdgeId],
  );

  const singleSelectedNode = useMemo(() => {
    if (selectedNodeIds.size !== 1) return null;
    const onlyId = Array.from(selectedNodeIds)[0];
    return nodeById.get(onlyId) ?? null;
  }, [selectedNodeIds, nodeById]);

  const dotStep = Math.max(12, Math.round(24 * zoom));
  const dotBgStyle = {
    backgroundSize: `${dotStep}px ${dotStep}px`,
    backgroundPosition: `${pan.x % dotStep}px ${pan.y % dotStep}px`,
  };

  return (
    <div
      className="ncv-root"
      tabIndex={0}
      onKeyDown={(e) => {
        if (mode !== 'canvas') return;
        const tag = (e.target as HTMLElement)?.tagName;
        if (tag === 'INPUT' || tag === 'TEXTAREA') {
          if (e.key === 'Escape') {
            setEditingNodeId(null);
          }
          return;
        }
        if ((e.key === 'Delete' || e.key === 'Backspace') && !effectiveReadOnly) {
          if (selectedNodeIds.size > 0 || selectedEdgeId) {
            e.preventDefault();
            deleteSelection();
          }
        } else if (e.key === 'Escape') {
          setSelectedNodeIds(new Set());
          setSelectedEdgeId(null);
          setEditingNodeId(null);
        } else if ((e.ctrlKey || e.metaKey) && e.key === '0') {
          e.preventDefault();
          fitView();
        }
      }}
    >
      {/* Pending AI Write Review Banner */}
      {pendingWrite && (
        <div className="ncv-pending-bar">
          <Icon name="noteProposal" size={13} />
          <span className="truncate">{pendingWrite.summary || t('canvasPendingProposal')}</span>
          <div className="ncv-pending-acts">
            {canPreviewPending && (
              <button
                type="button"
                className={`ncv-tb-btn${pendingPreview ? ' active' : ''}`}
                onClick={() => setPendingPreview((v) => !v)}
              >
                {pendingPreview ? t('htmlPendingCurrent') : t('htmlPendingPreview')}
              </button>
            )}
            {onAcceptAllPending && (
              <button type="button" className="ncv-tb-btn primary" onClick={onAcceptAllPending}>
                {t('approve')}
              </button>
            )}
            {onRejectAllPending && (
              <button type="button" className="ncv-tb-btn danger" onClick={onRejectAllPending}>
                {t('reject')}
              </button>
            )}
          </div>
        </div>
      )}

      {/* Compact Canvas Toolbar */}
      <div className="ncv-toolbar">
        <div className="ncv-tb-group">
          {!hideModeToggle && (
            <div className="ncv-mode-seg" role="tablist" aria-label={t('canvasViewMode')}>
              <button
                type="button"
                className={`ncv-mode-btn${mode === 'canvas' ? ' active' : ''}`}
                onClick={() => setMode('canvas')}
              >
                {t('canvasModeBoard')}
              </button>
              <button
                type="button"
                className={`ncv-mode-btn${mode === 'raw' ? ' active' : ''}`}
                onClick={() => setMode('raw')}
              >
                {t('canvasModeRaw')}
              </button>
            </div>
          )}
          {mode === 'canvas' && !effectiveReadOnly && (
            <>
              <button type="button" className="ncv-tb-btn" onClick={addTextCard}>
                <Icon name="text" size={12} />
                <span>{t('canvasAddText')}</span>
              </button>
              <button type="button" className="ncv-tb-btn" onClick={openAddFileCardMenu}>
                <Icon name="note" size={12} />
                <span>{t('canvasAddFile')}</span>
              </button>
              <button type="button" className="ncv-tb-btn" onClick={() => void addLinkCard()}>
                <Icon name="link" size={12} />
                <span>{t('canvasAddLink')}</span>
              </button>
              <button type="button" className="ncv-tb-btn" onClick={() => void addGroupCard()}>
                <Icon name="layers" size={12} />
                <span>{t('canvasAddGroup')}</span>
              </button>
            </>
          )}
        </div>

        <div className="ncv-tb-group">
          <span className="ncv-stats mono">
            {t('canvasStats', { nodes: doc.nodes.length, edges: doc.edges.length })}
          </span>
          {mode === 'canvas' && (
            <>
              <button
                type="button"
                className="icon-btn"
                title={t('pdfZoomOut')}
                aria-label={t('pdfZoomOut')}
                onClick={() => zoomBy(1 / 1.15)}
              >
                <Icon name="zoom-out" size={13} />
              </button>
              <span className="ncv-zoom-lbl mono">{`${Math.round(zoom * 100)}%`}</span>
              <button
                type="button"
                className="icon-btn"
                title={t('pdfZoomIn')}
                aria-label={t('pdfZoomIn')}
                onClick={() => zoomBy(1.15)}
              >
                <Icon name="zoom" size={13} />
              </button>
              <button
                type="button"
                className="icon-btn"
                title={t('canvasFitView')}
                aria-label={t('canvasFitView')}
                onClick={fitView}
              >
                <Icon name="fit" size={13} />
              </button>
            </>
          )}
        </div>
      </div>

      {mode === 'raw' ? (
        <div className="ncv-raw-wrap">
          {rawParseError && <div className="ncv-raw-err">{rawParseError}</div>}
          <CanvasRawJsonEditor
            value={rawDraft}
            readOnly={effectiveReadOnly}
            onChange={(nextRaw) => {
              setRawDraft(nextRaw);
              const res = parseCanvasJson(nextRaw);
              setRawParseError(res.error);
              if (!res.error) {
                setDoc(res.doc);
                lastEmittedRef.current = nextRaw;
                onChangeRaw(nextRaw);
              }
            }}
          />
        </div>
      ) : (
        <div
          ref={stageRef}
          className={`ncv-stage${dragDropOver ? ' is-drop-over' : ''}${isPanning ? ' is-panning' : ''}${draftEdge ? ' is-connecting' : ''}`}
          style={dotBgStyle}
          onPointerDown={handleStagePointerDown}
          onDragOver={handleDragOver}
          onDragLeave={() => setDragDropOver(false)}
          onDrop={handleDrop}
        >
          {rawParseError && <div className="ncv-raw-err">{rawParseError}</div>}

          {doc.nodes.length === 0 && !rawParseError && (
            <div className="ncv-empty-hint">{t('canvasEmptyHint')}</div>
          )}

          {/* World-space CSS-transformed canvas layer */}
          <div
            className="ncv-world"
            style={{ transform: `translate(${pan.x}px, ${pan.y}px) scale(${zoom})` }}
          >
            {/* SVG Edges Layer */}
            <svg className="ncv-edge-svg" width="1" height="1" overflow="visible">
              {doc.edges.map((edge) => {
                const from = nodeById.get(edge.fromNode);
                const to = nodeById.get(edge.toNode);
                if (!from || !to) return null;
                const autoSides = chooseBestSides(from, to);
                const fSide = edge.fromSide ?? autoSides.fromSide;
                const tSide = edge.toSide ?? autoSides.toSide;
                const fPt = getNodeAnchorPoint(from, fSide);
                const tPt = getNodeAnchorPoint(to, tSide);
                const geom = buildBezierEdgePath(fPt, fSide, tPt, tSide);
                const isSel = selectedEdgeId === edge.id;
                const stroke = resolveCanvasColor(edge.color) ?? (isSel ? 'var(--note-link)' : 'var(--text-3)');
                const showToArrow = (edge.toEnd ?? 'arrow') === 'arrow';
                const showFromArrow = edge.fromEnd === 'arrow';
                return (
                  <g
                    key={edge.id}
                    className={`ncv-edge-g${isSel ? ' is-selected' : ''}`}
                    onClick={(ev) => {
                      ev.stopPropagation();
                      setSelectedEdgeId(edge.id);
                      setSelectedNodeIds(new Set());
                      setEditingNodeId(null);
                    }}
                  >
                    <path d={geom.path} className="ncv-edge-hit" />
                    <path
                      d={geom.path}
                      className="ncv-edge-path"
                      stroke={stroke}
                      strokeWidth={isSel ? 2.6 : 1.8}
                    />
                    {showToArrow && (
                      <polygon
                        points="-9,-4.5 0,0 -9,4.5"
                        fill={stroke}
                        transform={`translate(${tPt.x.toFixed(1)}, ${tPt.y.toFixed(1)}) rotate(${geom.toAngleDeg.toFixed(1)})`}
                      />
                    )}
                    {showFromArrow && (
                      <polygon
                        points="-9,-4.5 0,0 -9,4.5"
                        fill={stroke}
                        transform={`translate(${fPt.x.toFixed(1)}, ${fPt.y.toFixed(1)}) rotate(${geom.fromAngleDeg.toFixed(1)})`}
                      />
                    )}
                    {edge.label && (
                      <g transform={`translate(${geom.midX.toFixed(1)}, ${geom.midY.toFixed(1)})`}>
                        <rect
                          x={-Math.max(24, edge.label.length * 4.4 + 10)}
                          y={-11}
                          width={Math.max(48, edge.label.length * 8.8 + 20)}
                          height={22}
                          rx={6}
                          className="ncv-edge-lbl-bg"
                        />
                        <text className="ncv-edge-lbl-txt" textAnchor="middle" dominantBaseline="central">
                          {edge.label}
                        </text>
                      </g>
                    )}
                  </g>
                );
              })}

              {/* Live temporary edge wire during anchor drag */}
              {draftEdge &&
                (() => {
                  const from = nodeById.get(draftEdge.fromNodeId);
                  if (!from) return null;
                  const fPt = getNodeAnchorPoint(from, draftEdge.fromSide);
                  const targetNode = draftEdge.hoverNodeId ? nodeById.get(draftEdge.hoverNodeId) : null;
                  const tSide =
                    draftEdge.hoverSide ??
                    (targetNode ? chooseBestSides(from, targetNode).toSide : 'left');
                  const tPt =
                    targetNode && draftEdge.hoverSide
                      ? getNodeAnchorPoint(targetNode, draftEdge.hoverSide)
                      : { x: draftEdge.toWorldX, y: draftEdge.toWorldY };
                  const geom = buildBezierEdgePath(fPt, draftEdge.fromSide, tPt, tSide);
                  return (
                    <path
                      d={geom.path}
                      className="ncv-edge-draft"
                      stroke="var(--note-link)"
                      strokeWidth={2}
                      strokeDasharray="6 4"
                    />
                  );
                })()}
            </svg>

            {/* Viewport-culled Cards & Groups */}
            {visibleNodes.map((node) => {
              const isSel = selectedNodeIds.has(node.id);
              const isEditing = editingNodeId === node.id && !effectiveReadOnly;
              const accent = resolveCanvasColor(node.color);
              const isDropTarget = draftEdge?.hoverNodeId === node.id;

              const style: React.CSSProperties = {
                left: node.x,
                top: node.y,
                width: node.width,
                height: node.height,
                ...(accent ? ({ '--ncv-card-accent': accent } as React.CSSProperties) : {}),
              };

              if (node.type === 'group') {
                return (
                  <div
                    key={node.id}
                    data-canvas-node={node.id}
                    className={`ncv-node ncv-group${isSel ? ' is-selected' : ''}${accent ? ' has-color' : ''}${isDropTarget ? ' is-wire-target' : ''}`}
                    style={style}
                    onPointerDown={(e) => startNodeDrag(e, node)}
                  >
                    <div
                      className="ncv-group-label"
                      onDoubleClick={(e) => {
                        if (effectiveReadOnly) return;
                        e.stopPropagation();
                        setEditingNodeId(node.id);
                      }}
                    >
                      {isEditing ? (
                        <input
                          autoFocus
                          className="ncv-group-input"
                          value={node.label ?? ''}
                          onChange={(e) => {
                            const val = e.target.value;
                            commitDoc((cur) => ({
                              ...cur,
                              nodes: cur.nodes.map((n) =>
                                n.id === node.id && n.type === 'group' ? { ...n, label: val } : n,
                              ),
                            }));
                          }}
                          onBlur={() => setEditingNodeId(null)}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter' || e.key === 'Escape') setEditingNodeId(null);
                          }}
                        />
                      ) : (
                        <span>{node.label || t('canvasDefaultGroupLabel')}</span>
                      )}
                    </div>
                    {!effectiveReadOnly && (
                      <div
                        className="ncv-resize-handle"
                        onPointerDown={(e) => startNodeResize(e, node)}
                      />
                    )}
                    {!effectiveReadOnly &&
                      SIDES.map((s) => (
                        <div
                          key={s}
                          data-anchor-node={node.id}
                          data-anchor-side={s}
                          className={`ncv-anchor side-${s}`}
                          onPointerDown={(e) => startAnchorDrag(e, node, s)}
                        />
                      ))}
                  </div>
                );
              }

              return (
                <div
                  key={node.id}
                  data-canvas-node={node.id}
                  className={`ncv-node ncv-card type-${node.type}${isSel ? ' is-selected' : ''}${accent ? ' has-color' : ''}${isDropTarget ? ' is-wire-target' : ''}`}
                  style={style}
                  onPointerDown={(e) => startNodeDrag(e, node)}
                  onDoubleClick={(e) => {
                    if (effectiveReadOnly) return;
                    if (node.type === 'text') {
                      e.stopPropagation();
                      setEditingNodeId(node.id);
                    }
                  }}
                >
                  {node.type === 'text' ? (
                    isEditing ? (
                      <textarea
                        autoFocus
                        className="ncv-text-area"
                        value={node.text}
                        placeholder={t('canvasTextPlaceholder')}
                        onChange={(e) => {
                          const val = e.target.value;
                          commitDoc((cur) => ({
                            ...cur,
                            nodes: cur.nodes.map((n) =>
                              n.id === node.id && n.type === 'text' ? { ...n, text: val } : n,
                            ),
                          }));
                        }}
                        onBlur={() => setEditingNodeId(null)}
                      />
                    ) : node.text.trim() ? (
                      <div
                        className="ncv-card-body-scroll ncv-text-md md"
                        onClick={(e) => {
                          const wl = (e.target as HTMLElement).closest<HTMLElement>('[data-wikilink]');
                          if (wl?.dataset.wikilink && onOpenWikilink) {
                            e.preventDefault();
                            e.stopPropagation();
                            onOpenWikilink(wl.dataset.wikilink, { newTab: e.metaKey || e.ctrlKey });
                          }
                        }}
                        dangerouslySetInnerHTML={{
                          __html: renderDiagramMarkdown(node.text, {
                            extraExtensions: [createNoteReadExtensions()],
                          }).html,
                        }}
                      />
                    ) : (
                      <div className="ncv-card-body-scroll ncv-text-md">
                        <span className="ncv-placeholder">{t('canvasDoubleClickEdit')}</span>
                      </div>
                    )
                  ) : node.type === 'file' ? (
                    <>
                      <div className="ncv-file-hd">
                        <Icon
                          name={
                            isCanvasPath(node.file)
                              ? 'layers'
                              : PDF_EXT_RE.test(node.file)
                                ? 'file'
                                : IMAGE_EXT_RE.test(node.file)
                                  ? 'image'
                                  : 'note'
                          }
                          size={12}
                        />
                        <span className="truncate">{node.file.split('/').pop()}</span>
                        {node.subpath && <span className="ncv-file-sub mono">{node.subpath}</span>}
                        <button
                          type="button"
                          className="ncv-file-open"
                          title={t('embedOpenSource')}
                          aria-label={t('embedOpenSource')}
                          onClick={(e) => {
                            e.stopPropagation();
                            const target = node.subpath
                              ? `${node.file}${node.subpath.startsWith('#') ? node.subpath : `#${node.subpath}`}`
                              : node.file;
                            if (onOpenWikilink) onOpenWikilink(target, { newTab: true });
                            else onOpenNote?.(node.file, { newTab: true });
                          }}
                        >
                          <Icon name="external" size={11} />
                        </button>
                      </div>
                      <div className="ncv-card-body-scroll ncv-file-body">
                        <CanvasFileCardBody
                          node={node}
                          vaultId={vaultId}
                          canvasPath={canvasPath}
                          notesSrc={notesSrc}
                          allNotes={allNotes}
                          onOpenWikilink={onOpenWikilink}
                        />
                      </div>
                    </>
                  ) : (
                    <div className="ncv-link-card">
                      <div className="ncv-link-top">
                        <Icon name="globe" size={14} />
                        <span className="ncv-link-domain truncate">{extractDomain(node.url)}</span>
                      </div>
                      {isSafeHttpUrl(node.url) ? (
                        <a
                          className="ncv-link-url truncate"
                          href={node.url}
                          target="_blank"
                          rel="noopener noreferrer"
                        >
                          {node.url}
                        </a>
                      ) : (
                        <span className="ncv-link-url truncate">{node.url}</span>
                      )}
                    </div>
                  )}

                  {!effectiveReadOnly && (
                    <div
                      className="ncv-resize-handle"
                      onPointerDown={(e) => startNodeResize(e, node)}
                    />
                  )}
                  {!effectiveReadOnly &&
                    SIDES.map((s) => (
                      <div
                        key={s}
                        data-anchor-node={node.id}
                        data-anchor-side={s}
                        className={`ncv-anchor side-${s}`}
                        onPointerDown={(e) => startAnchorDrag(e, node, s)}
                      />
                    ))}
                </div>
              );
            })}

            {/* Marquee selection overlay in world space */}
            {marquee && (
              <div
                className="ncv-marquee"
                style={{
                  left: Math.min(marquee.x1, marquee.x2),
                  top: Math.min(marquee.y1, marquee.y2),
                  width: Math.abs(marquee.x2 - marquee.x1),
                  height: Math.abs(marquee.y2 - marquee.y1),
                }}
              />
            )}
          </div>

          {/* Floating Selection Action Bar (Card or Edge) */}
          {!effectiveReadOnly && singleSelectedNode && (
            <div className="ncv-sel-bar">
              {singleSelectedNode.type === 'text' && (
                <button
                  type="button"
                  className="ncv-tb-btn"
                  onClick={() => setEditingNodeId(singleSelectedNode.id)}
                >
                  <Icon name="edit" size={12} />
                  <span>{t('editSource')}</span>
                </button>
              )}
              <div className="ncv-color-row">
                {COLOR_KEYS.map((ck) => (
                  <button
                    key={ck}
                    type="button"
                    className={`ncv-color-dot${singleSelectedNode.color === ck ? ' active' : ''}`}
                    style={{ background: CANVAS_PRESET_COLORS[ck] }}
                    aria-label={`Color ${ck}`}
                    onClick={() =>
                      commitDoc((cur) => ({
                        ...cur,
                        nodes: cur.nodes.map((n) =>
                          n.id === singleSelectedNode.id
                            ? { ...n, color: n.color === ck ? undefined : ck }
                            : n,
                        ),
                      }))
                    }
                  />
                ))}
              </div>
              <button
                type="button"
                className="ncv-tb-btn danger"
                title={t('deleteBlock')}
                onClick={deleteSelection}
              >
                <Icon name="trash" size={12} />
              </button>
            </div>
          )}

          {!effectiveReadOnly && selectedEdge && (
            <div className="ncv-sel-bar">
              <button
                type="button"
                className="ncv-tb-btn"
                onClick={async () => {
                  const nextLbl = await askText({
                    title: t('canvasEdgeLabel'),
                    value: selectedEdge.label ?? '',
                    placeholder: t('canvasEdgeLabelPlaceholder'),
                  });
                  if (nextLbl === null || nextLbl === undefined) return;
                  commitDoc((cur) => ({
                    ...cur,
                    edges: cur.edges.map((e) =>
                      e.id === selectedEdge.id ? { ...e, label: nextLbl.trim() || undefined } : e,
                    ),
                  }));
                }}
              >
                <Icon name="edit" size={12} />
                <span>{t('canvasEdgeLabel')}</span>
              </button>
              <button
                type="button"
                className="ncv-tb-btn"
                onClick={() =>
                  commitDoc((cur) => ({
                    ...cur,
                    edges: cur.edges.map((e) =>
                      e.id === selectedEdge.id
                        ? { ...e, toEnd: (e.toEnd ?? 'arrow') === 'arrow' ? 'none' : 'arrow' }
                        : e,
                    ),
                  }))
                }
              >
                <Icon name="forward" size={12} />
              </button>
              <div className="ncv-color-row">
                {COLOR_KEYS.map((ck) => (
                  <button
                    key={ck}
                    type="button"
                    className={`ncv-color-dot${selectedEdge.color === ck ? ' active' : ''}`}
                    style={{ background: CANVAS_PRESET_COLORS[ck] }}
                    aria-label={`Color ${ck}`}
                    onClick={() =>
                      commitDoc((cur) => ({
                        ...cur,
                        edges: cur.edges.map((e) =>
                          e.id === selectedEdge.id ? { ...e, color: e.color === ck ? undefined : ck } : e,
                        ),
                      }))
                    }
                  />
                ))}
              </div>
              <button
                type="button"
                className="ncv-tb-btn danger"
                title={t('deleteBlock')}
                onClick={deleteSelection}
              >
                <Icon name="trash" size={12} />
              </button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
