// Isolated offline PDF.js viewer & embed component backed by `_pdf-shell/viewer.html`.
// Runs PDF.js strictly inside an opaque `null`-origin sandbox (`sandbox allow-scripts`, zero `'self'`,
// zero external CDN calls) fed via zero-Base64 HTTP 206 / remote-chunk `PDFDataRangeTransport` over
// verified `postMessage` (`ev.source === iframe.contentWindow`, `channelId`, and monotonic `docSeq`).
// Supports TextLayer selection, `#page=N&selection=...` highlighting, `#page=N&rect=x1,y1,x2,y2`
// region cropping, Outline/TOC, debounced in-PDF Find, and automatic per-page full-text indexing.

import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useBack } from '../../../back';
import { writeClipboard } from '../../../clipboard';
import { getT, useLang } from '../../../i18n';
import { onPreviewTransportOpen, previewBaseUrl } from '../../../previewUrls';
import { errorToast, toast } from '../../../store';
import { useTheme } from '../../../theme';
import { Icon } from '../../Icon';
import {
  formatPdfQuoteCallout,
  formatPdfWikiRef,
  parsePdfFragment,
  type PdfRectTuple,
  type PdfSelectionTuple,
} from './pdfFragment';
import {
  createPdfRangeSource,
  fetchPdfCMapBuffer,
  fetchPdfStandardFontBuffer,
  isPdfEtagLocallyIndexed,
  loadPdfRuntimeAssets,
  submitPdfExtractedPages,
  type PdfRangeSource,
  type PdfRuntimeAssets,
} from './pdfTransport';

const t = getT('notes');

export interface PdfOutlineItem {
  title: string;
  page: number;
  items?: PdfOutlineItem[];
}

export interface PdfNavSignal {
  page?: number;
  selection?: PdfSelectionTuple;
  rect?: PdfRectTuple;
  search?: string;
  seq: number;
}

export interface PdfSandboxViewProps {
  vaultId: string;
  relPath: string;
  notePath?: string;
  notesSrc?: string;
  /** Raw Obsidian fragment without `#` (e.g. `page=2&rect=72,540,520,710` or `page=3&selection=1,0,4,12`). */
  fragment?: string;
  /** Display title override (defaults to file basename). */
  label?: string;
  variant: 'full' | 'embed';
  /** Optional incremental navigation signal (e.g. jumping to another page on an already-open PDF tab). */
  navSignal?: PdfNavSignal | null;
  /** Optional mobile back action when shown as a full pane on narrow viewports. */
  onMobileBack?: () => void;
  /** Open the PDF as a full workspace tab (used from `variant="embed"` header button). */
  onOpenFullTab?: (canonicalRelPath: string, nav?: { page?: number; selection?: PdfSelectionTuple; rect?: PdfRectTuple }) => void;
  /** Optional extra header actions in embed mode (e.g. delete block button). */
  embedHeaderActions?: ReactNode;
  /** Optional asset revision trigger to reload when vault files change. */
  assetRev?: number;
}

function PdfOutlineList({
  items,
  depth = 0,
  onSelectPage,
}: {
  items: PdfOutlineItem[];
  depth?: number;
  onSelectPage: (page: number) => void;
}) {
  return (
    <ul className="npdf-outline-list" style={depth > 0 ? { paddingLeft: 12 } : undefined}>
      {items.map((item, idx) => (
        <li key={`${depth}-${idx}-${item.page}-${item.title}`} className="npdf-outline-li">
          <button
            type="button"
            className="npdf-outline-btn"
            onClick={() => onSelectPage(item.page)}
            title={`${item.title} (p.${item.page})`}
          >
            <span className="truncate">{item.title}</span>
            <span className="npdf-outline-pg mono">{item.page}</span>
          </button>
          {item.items && item.items.length > 0 && (
            <PdfOutlineList items={item.items} depth={depth + 1} onSelectPage={onSelectPage} />
          )}
        </li>
      ))}
    </ul>
  );
}

export function PdfSandboxView({
  vaultId,
  relPath,
  notePath,
  notesSrc,
  fragment,
  label,
  variant,
  navSignal,
  onMobileBack,
  onOpenFullTab,
  embedHeaderActions,
  assetRev = 0,
}: PdfSandboxViewProps) {
  useLang();
  const [, appDark] = useTheme();
  const parsedFrag = useMemo(() => parsePdfFragment(fragment), [fragment]);
  const channelId = useMemo(
    () => `pdf-${Math.random().toString(36).slice(2, 10)}-${Date.now().toString(36)}`,
    [],
  );

  const iframeRef = useRef<HTMLIFrameElement>(null);
  const findInputRef = useRef<HTMLInputElement>(null);
  const findDebounceRef = useRef<number | null>(null);
  const darkRef = useRef(appDark);
  darkRef.current = appDark;

  const [tGen, setTGen] = useState(0);
  const [shellUrl, setShellUrl] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [canonicalPath, setCanonicalPath] = useState(relPath);
  const [numPages, setNumPages] = useState(0);
  const [currentPage, setCurrentPage] = useState(parsedFrag.page);
  const [pageInput, setPageInput] = useState(String(parsedFrag.page));
  const [scaleMode, setScaleMode] = useState<'fit' | number>('fit');
  const [tool, setTool] = useState<'select' | 'rect'>('select');
  const [outlineOpen, setOutlineOpen] = useState(false);
  const [outline, setOutline] = useState<PdfOutlineItem[]>([]);
  const [findOpen, setFindOpen] = useState(false);
  const [findQuery, setFindQuery] = useState(parsedFrag.search ?? '');
  const [findState, setFindState] = useState({ total: 0, current: 0 });
  const [fullscreen, setFullscreen] = useState(false);
  const [embedHeight, setEmbedHeight] = useState<number>(parsedFrag.height ?? (parsedFrag.rect ? 240 : 440));
  const [activeSelection, setActiveSelection] = useState<{
    page: number;
    selection: PdfSelectionTuple;
    text: string;
  } | null>(null);
  const [activeRect, setActiveRect] = useState<{
    page: number;
    rect: PdfRectTuple;
  } | null>(null);
  const [indexedCount, setIndexedCount] = useState<number | null>(null);

  const shellReadyRef = useRef(false);
  const sourceRef = useRef<PdfRangeSource | null>(null);
  const runtimeRef = useRef<PdfRuntimeAssets | null>(null);
  const loadSeqRef = useRef(0);
  const initializedKeyRef = useRef('');
  const loadKeyRef = useRef('');
  const lastNavSeqRef = useRef(0);
  const initialOptsRef = useRef({
    page: parsedFrag.page,
    selection: parsedFrag.selection,
    rect: parsedFrag.rect,
    search: parsedFrag.search,
  });
  initialOptsRef.current = {
    page: navSignal?.page ?? parsedFrag.page,
    selection: navSignal?.selection ?? parsedFrag.selection,
    rect: navSignal?.rect ?? parsedFrag.rect,
    search: navSignal?.search ?? parsedFrag.search,
  };

  useBack(fullscreen, () => setFullscreen(false));

  useEffect(() => onPreviewTransportOpen(() => setTGen((n) => n + 1)), []);

  useEffect(
    () => () => {
      if (findDebounceRef.current !== null) {
        window.clearTimeout(findDebounceRef.current);
        findDebounceRef.current = null;
      }
    },
    [],
  );

  // Resolve persistent `_pdf-shell/viewer.html` URL
  useEffect(() => {
    let alive = true;
    shellReadyRef.current = false;
    initializedKeyRef.current = '';
    previewBaseUrl()
      .then((base) => {
        if (!alive) return;
        const r = tGen > 0 ? `&r=${tGen}` : '';
        setShellUrl(`${base}_pdf-shell/viewer.html?ch=${encodeURIComponent(channelId)}${r}`);
      })
      .catch((e: unknown) => {
        if (!alive) return;
        setError(e instanceof Error ? e.message : t('pdfLoadFailed'));
        setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [channelId, tGen]);

  const sendToSandbox = useCallback(
    (msg: Record<string, unknown>, transfer?: Transferable[]) => {
      const win = iframeRef.current?.contentWindow;
      if (!win) return;
      if (transfer && transfer.length > 0) {
        win.postMessage({ ...msg, channelId }, '*', transfer);
      } else {
        win.postMessage({ ...msg, channelId }, '*');
      }
    },
    [channelId],
  );

  const trySendInit = useCallback(() => {
    const src = sourceRef.current;
    const rt = runtimeRef.current;
    const curKey = loadKeyRef.current;
    if (!shellReadyRef.current || !src || !rt || !curKey) return;
    if (initializedKeyRef.current === curKey) return;
    initializedKeyRef.current = curKey;

    const initOpts = initialOptsRef.current;
    const wantExtract = !isPdfEtagLocallyIndexed(vaultId, src.info.relPath, src.info.etag, notesSrc);
    sendToSandbox({
      type: 'yi-pdf-init',
      docSeq: loadSeqRef.current,
      pdfJsCode: rt.pdfJsCode,
      workerCode: rt.workerCode,
      theme: darkRef.current ? 'dark' : 'light',
      totalLength: src.info.sizeBytes,
      mode: variant,
      initialPage: initOpts.page,
      selection: initOpts.selection ?? null,
      rect: initOpts.rect ?? null,
      searchQuery: variant === 'full' ? initOpts.search ?? '' : '',
      scale: 'fit',
      chunkSize: 262144,
      extractText: wantExtract,
    });
  }, [vaultId, notesSrc, variant, sendToSandbox]);

  // In `variant="full"`, in-tab page/anchor jumps are driven live via `navSignal` without reloading the PDF.
  // In `variant="embed"`, fragment edits (`#page=`, `&rect=`, `&selection=`) reload the embedded slice cleanly.
  const embedReloadFragKey =
    variant === 'embed'
      ? `${parsedFrag.page}|${parsedFrag.selection?.join(',') ?? ''}|${parsedFrag.rect?.join(',') ?? ''}`
      : '';

  useEffect(() => {
    let alive = true;
    const seq = ++loadSeqRef.current;
    const nextKey = `${seq}:${vaultId}:${relPath}:${notePath ?? ''}:${notesSrc ?? ''}:${variant}:${embedReloadFragKey}:${assetRev}:${tGen}`;
    loadKeyRef.current = nextKey;
    initializedKeyRef.current = '';
    sourceRef.current = null;
    lastNavSeqRef.current = 0;

    setLoading(true);
    setError(null);
    setCanonicalPath(relPath);
    setNumPages(0);
    setOutline([]);
    setScaleMode('fit');
    setTool('select');
    setFindState({ total: 0, current: 0 });
    setCurrentPage(initialOptsRef.current.page);
    setPageInput(String(initialOptsRef.current.page));
    setActiveSelection(null);
    setActiveRect(null);
    setIndexedCount(null);
    if (parsedFrag.height !== undefined) {
      setEmbedHeight(parsedFrag.height);
    }

    Promise.all([
      loadPdfRuntimeAssets(),
      createPdfRangeSource(vaultId, relPath, notePath, notesSrc),
    ])
      .then(([rt, src]) => {
        if (!alive || loadSeqRef.current !== seq) return;
        runtimeRef.current = rt;
        sourceRef.current = src;
        setCanonicalPath(src.info.relPath || relPath);
        trySendInit();
      })
      .catch((e: unknown) => {
        if (!alive || loadSeqRef.current !== seq) return;
        setError(e instanceof Error ? e.message : t('pdfLoadFailed'));
        setLoading(false);
      });

    return () => {
      alive = false;
    };
  }, [vaultId, relPath, notePath, notesSrc, variant, embedReloadFragKey, parsedFrag.height, assetRev, tGen, trySendInit]);

  const dispatchFindNow = useCallback(
    (q: string, step: -1 | 0 | 1 = 0) => {
      if (findDebounceRef.current !== null) {
        window.clearTimeout(findDebounceRef.current);
        findDebounceRef.current = null;
      }
      setFindQuery(q);
      sendToSandbox({ type: 'yi-pdf-find', query: q, step });
    },
    [sendToSandbox],
  );

  const scheduleFindInput = useCallback(
    (q: string) => {
      setFindQuery(q);
      if (findDebounceRef.current !== null) {
        window.clearTimeout(findDebounceRef.current);
        findDebounceRef.current = null;
      }
      if (!q.trim()) {
        sendToSandbox({ type: 'yi-pdf-find', query: '', step: 0 });
        return;
      }
      findDebounceRef.current = window.setTimeout(() => {
        findDebounceRef.current = null;
        sendToSandbox({ type: 'yi-pdf-find', query: q, step: 0 });
      }, 120);
    },
    [sendToSandbox],
  );

  // Verified postMessage bridge with `_pdf-shell/viewer.html`
  useEffect(() => {
    const onMessage = (ev: MessageEvent) => {
      const win = iframeRef.current?.contentWindow;
      if (!win || ev.source !== win) return;
      const d = ev.data as Record<string, unknown> | null;
      if (!d || typeof d !== 'object' || d.channelId !== channelId) return;

      const type = String(d.type ?? '');
      if (type === 'yi-pdf-ready') {
        shellReadyRef.current = true;
        // A fresh ready signal proves the iframe rebooted with no loaded document
        initializedKeyRef.current = '';
        trySendInit();
        return;
      }

      // Drop stale document messages from superseded loads so cross-document metadata/index text never mixes
      if (typeof d.docSeq === 'number' && d.docSeq !== loadSeqRef.current) {
        return;
      }

      if (type === 'yi-pdf-range-req') {
        const reqId = d.reqId;
        const begin = Number(d.begin ?? 0);
        const end = Number(d.end ?? 0);
        const seq = loadSeqRef.current;
        const src = sourceRef.current;
        if (!src) {
          sendToSandbox({ type: 'yi-pdf-range-res', reqId, error: 'PDF source unavailable' });
          return;
        }
        void src
          .readRange(begin, end)
          .then((bytes) => {
            if (loadSeqRef.current !== seq) return;
            const buf =
              bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength
                ? bytes.buffer
                : bytes.slice().buffer;
            sendToSandbox({ type: 'yi-pdf-range-res', reqId, data: buf }, [buf]);
          })
          .catch((err: unknown) => {
            if (loadSeqRef.current !== seq) return;
            sendToSandbox({
              type: 'yi-pdf-range-res',
              reqId,
              error: err instanceof Error ? err.message : 'Range read failed',
            });
          });
        return;
      }

      if (type === 'yi-pdf-cmap-req') {
        const reqId = d.reqId;
        const name = String(d.name ?? '');
        const seq = loadSeqRef.current;
        void fetchPdfCMapBuffer(name)
          .then((buf) => {
            if (loadSeqRef.current !== seq) return;
            if (buf) sendToSandbox({ type: 'yi-pdf-cmap-res', reqId, data: buf }, [buf]);
            else sendToSandbox({ type: 'yi-pdf-cmap-res', reqId, error: `CMap not found: ${name}` });
          })
          .catch((err: unknown) => {
            if (loadSeqRef.current !== seq) return;
            sendToSandbox({
              type: 'yi-pdf-cmap-res',
              reqId,
              error: err instanceof Error ? err.message : 'CMap fetch failed',
            });
          });
        return;
      }

      if (type === 'yi-pdf-font-req') {
        const reqId = d.reqId;
        const filename = String(d.filename ?? '');
        const seq = loadSeqRef.current;
        void fetchPdfStandardFontBuffer(filename)
          .then((buf) => {
            if (loadSeqRef.current !== seq) return;
            if (buf) sendToSandbox({ type: 'yi-pdf-font-res', reqId, data: buf }, [buf]);
            else sendToSandbox({ type: 'yi-pdf-font-res', reqId, error: `Font not found: ${filename}` });
          })
          .catch((err: unknown) => {
            if (loadSeqRef.current !== seq) return;
            sendToSandbox({
              type: 'yi-pdf-font-res',
              reqId,
              error: err instanceof Error ? err.message : 'Font fetch failed',
            });
          });
        return;
      }

      if (type === 'yi-pdf-meta') {
        const total = Number(d.numPages ?? 0);
        setNumPages(total);
        if (Array.isArray(d.outline)) {
          setOutline(d.outline as PdfOutlineItem[]);
        }
        setLoading(false);
        setError(null);
        return;
      }

      if (type === 'yi-pdf-page-change') {
        const pg = Math.max(1, Number(d.page ?? 1));
        setCurrentPage(pg);
        setPageInput(String(pg));
        return;
      }

      if (type === 'yi-pdf-height') {
        if (parsedFrag.height === undefined) {
          const h = Number(d.height ?? 0);
          if (Number.isFinite(h) && h >= 80) {
            setEmbedHeight(parsedFrag.rect ? Math.min(900, h) : Math.min(540, Math.max(220, h)));
          }
        }
        return;
      }

      if (type === 'yi-pdf-selection') {
        const sel = Array.isArray(d.selection) && d.selection.length === 4 ? (d.selection as PdfSelectionTuple) : null;
        const text = typeof d.text === 'string' ? d.text.trim() : '';
        const pg = Math.max(1, Number(d.page ?? 1));
        if (sel && text) {
          setActiveSelection({ page: pg, selection: sel, text });
          setActiveRect(null);
        } else {
          setActiveSelection(null);
        }
        return;
      }

      if (type === 'yi-pdf-rect') {
        const rect = Array.isArray(d.rect) && d.rect.length === 4 ? (d.rect as PdfRectTuple) : null;
        const pg = Math.max(1, Number(d.page ?? 1));
        if (rect) {
          setActiveRect({ page: pg, rect });
          setActiveSelection(null);
        }
        return;
      }

      if (type === 'yi-pdf-find-state') {
        setFindState({
          total: Math.max(0, Number(d.total ?? 0)),
          current: Math.max(0, Number(d.current ?? 0)),
        });
        return;
      }

      if (type === 'yi-pdf-extracted') {
        const src = sourceRef.current;
        const pages = Array.isArray(d.pages) ? (d.pages as Array<{ page: number; text: string }>) : [];
        if (src && pages.length > 0) {
          void submitPdfExtractedPages(vaultId, src.info.relPath, src.info.etag, pages, notesSrc).then((didIndex) => {
            if (didIndex) setIndexedCount(pages.length);
          });
        }
        return;
      }

      if (type === 'yi-pdf-open-find' && variant === 'full') {
        setFindOpen(true);
        setTimeout(() => findInputRef.current?.focus(), 20);
        return;
      }

      if (type === 'yi-pdf-escape') {
        setActiveSelection(null);
        setActiveRect(null);
        setTool('select');
        sendToSandbox({ type: 'yi-pdf-tool', tool: 'select' });
        if (findOpen) {
          setFindOpen(false);
          dispatchFindNow('', 0);
        } else if (fullscreen) {
          setFullscreen(false);
        }
        return;
      }

      if (type === 'yi-pdf-error') {
        setError(typeof d.message === 'string' && d.message ? d.message : t('pdfLoadFailed'));
        setLoading(false);
      }
    };

    window.addEventListener('message', onMessage);
    return () => window.removeEventListener('message', onMessage);
  }, [channelId, vaultId, notesSrc, variant, parsedFrag.height, parsedFrag.rect, findOpen, fullscreen, sendToSandbox, trySendInit, dispatchFindNow]);

  // Sync theme changes live into sandbox
  useEffect(() => {
    if (shellReadyRef.current) {
      sendToSandbox({ type: 'yi-pdf-theme', theme: appDark ? 'dark' : 'light' });
    }
  }, [appDark, sendToSandbox]);

  // Sync external navigation signals (e.g. clicking another search hit for the same open PDF tab).
  // Only mark `lastNavSeqRef` consumed AFTER the document is loaded (`numPages > 0`) so early signals are never dropped.
  useEffect(() => {
    if (!navSignal || navSignal.seq === lastNavSeqRef.current) return;
    if (!shellReadyRef.current || numPages <= 0) return;
    lastNavSeqRef.current = navSignal.seq;
    const pg = Math.max(1, Math.min(numPages, navSignal.page ?? 1));
    setCurrentPage(pg);
    setPageInput(String(pg));
    sendToSandbox({
      type: 'yi-pdf-nav',
      page: pg,
      selection: navSignal.selection ?? null,
      clearSelection: !navSignal.selection,
      rect: navSignal.rect ?? null,
      clearRect: !navSignal.rect,
    });
    if (navSignal.search) {
      setFindOpen(true);
      dispatchFindNow(navSignal.search, 0);
    }
  }, [navSignal, numPages, sendToSandbox, dispatchFindNow]);

  const goToPage = useCallback(
    (next: number) => {
      const clamped = numPages > 0 ? Math.max(1, Math.min(numPages, Math.floor(next))) : Math.max(1, Math.floor(next));
      setCurrentPage(clamped);
      setPageInput(String(clamped));
      sendToSandbox({ type: 'yi-pdf-nav', page: clamped });
    },
    [numPages, sendToSandbox],
  );

  const applyScale = useCallback(
    (next: 'fit' | number) => {
      const val = next === 'fit' ? 'fit' : Math.max(0.5, Math.min(2.5, Math.round(next * 100) / 100));
      setScaleMode(val);
      sendToSandbox({ type: 'yi-pdf-scale', scale: val });
    },
    [sendToSandbox],
  );

  const toggleTool = useCallback(
    (next: 'select' | 'rect') => {
      setTool(next);
      sendToSandbox({ type: 'yi-pdf-tool', tool: next });
      if (next === 'rect') setActiveSelection(null);
      else setActiveRect(null);
    },
    [sendToSandbox],
  );

  const copyTextWithToast = async (text: string, msg: string) => {
    try {
      await writeClipboard(text);
      toast(msg);
    } catch (e) {
      errorToast(e);
    }
  };

  const displayName = label || canonicalPath.split('/').pop() || relPath;
  const scaleLabel = scaleMode === 'fit' ? t('pdfFitWidth') : `${Math.round(scaleMode * 100)}%`;

  if (variant === 'embed') {
    const fragBadge = parsedFrag.rect
      ? t('pdfRectBadge')
      : parsedFrag.selection
        ? t('pdfSelectionBadge')
        : null;
    return (
      <div className={`nw-embed-card nw-media-embed kind-pdf npdf-embed${parsedFrag.rect ? ' is-cropped' : ''}`}>
        <div className="nw-media-hd">
          <Icon name="file" size={13} />
          <span className="nw-media-title truncate">{displayName}</span>
          <span className="nw-media-frag mono">{`p.${currentPage}${numPages > 0 ? `/${numPages}` : ''}`}</span>
          {fragBadge && <span className="npdf-badge">{fragBadge}</span>}
          {!parsedFrag.rect && numPages > 1 && (
            <div className="npdf-embed-nav">
              <button
                type="button"
                className="nw-embed-act-btn"
                title={t('pdfPrevPage')}
                aria-label={t('pdfPrevPage')}
                disabled={currentPage <= 1}
                onClick={(e) => {
                  e.stopPropagation();
                  goToPage(currentPage - 1);
                }}
              >
                <Icon name="back" size={11} />
              </button>
              <button
                type="button"
                className="nw-embed-act-btn"
                title={t('pdfNextPage')}
                aria-label={t('pdfNextPage')}
                disabled={currentPage >= numPages}
                onClick={(e) => {
                  e.stopPropagation();
                  goToPage(currentPage + 1);
                }}
              >
                <Icon name="forward" size={11} />
              </button>
            </div>
          )}
          {onOpenFullTab && (
            <button
              type="button"
              className="nw-embed-act-btn"
              title={t('pdfOpenFullTab')}
              aria-label={t('pdfOpenFullTab')}
              onClick={(e) => {
                e.stopPropagation();
                onOpenFullTab(canonicalPath, {
                  page: currentPage,
                  selection: parsedFrag.selection,
                  rect: parsedFrag.rect,
                });
              }}
            >
              <Icon name="external" size={11} />
            </button>
          )}
          {embedHeaderActions}
        </div>
        <div className="npdf-embed-stage" style={{ height: error ? 88 : embedHeight }}>
          {shellUrl && (
            <iframe
              ref={iframeRef}
              className="npdf-iframe"
              src={shellUrl}
              sandbox="allow-scripts"
              title={displayName}
            />
          )}
          {error ? (
            <div className="npdf-error-mask">{error}</div>
          ) : (
            loading && <div className="npdf-loading-mask">{t('pdfLoading')}</div>
          )}
          {!error && activeSelection && (
            <div className="npdf-float-bar is-embed">
              <button
                type="button"
                className="npdf-float-btn"
                onClick={() =>
                  void copyTextWithToast(
                    formatPdfWikiRef(canonicalPath, {
                      page: activeSelection.page,
                      selection: activeSelection.selection,
                      embed: true,
                    }),
                    t('pdfCopiedEmbed'),
                  )
                }
              >
                <Icon name="copy" size={11} />
                <span>{t('pdfCopySelectionEmbed')}</span>
              </button>
              <button
                type="button"
                className="npdf-float-btn"
                onClick={() =>
                  void copyTextWithToast(
                    formatPdfQuoteCallout(
                      canonicalPath,
                      activeSelection.page,
                      activeSelection.text,
                      activeSelection.selection,
                    ),
                    t('pdfCopiedQuote'),
                  )
                }
              >
                <Icon name="comment" size={11} />
                <span>{t('pdfCopySelectionQuote')}</span>
              </button>
            </div>
          )}
        </div>
      </div>
    );
  }

  return (
    <div
      className={`npdf-full${fullscreen ? ' is-fullscreen' : ''}`}
      onKeyDown={(e) => {
        if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'f') {
          e.preventDefault();
          setFindOpen(true);
          setTimeout(() => findInputRef.current?.focus(), 20);
        } else if (e.key === 'Escape') {
          if (findOpen) {
            setFindOpen(false);
            dispatchFindNow('', 0);
          } else if (tool === 'rect') {
            toggleTool('select');
          } else if (fullscreen) {
            setFullscreen(false);
          }
        }
      }}
    >
      <div className="npdf-toolbar">
        <div className="npdf-tb-group">
          {onMobileBack && (
            <button type="button" className="icon-btn" title={t('back')} aria-label={t('back')} onClick={onMobileBack}>
              <Icon name="back" size={15} />
            </button>
          )}
          <button
            type="button"
            className={`icon-btn${outlineOpen ? ' active' : ''}`}
            title={t('pdfOutline')}
            aria-label={t('pdfOutline')}
            onClick={() => setOutlineOpen((v) => !v)}
          >
            <Icon name="outline" size={14} />
          </button>
          <span className="npdf-title truncate" title={canonicalPath}>
            {displayName}
          </span>
          {indexedCount !== null && indexedCount > 0 && (
            <span className="npdf-idx-badge">{t('pdfIndexedPages', { count: indexedCount })}</span>
          )}
        </div>

        <div className="npdf-tb-group npdf-tb-nav">
          <button
            type="button"
            className="icon-btn"
            title={t('pdfPrevPage')}
            aria-label={t('pdfPrevPage')}
            disabled={currentPage <= 1}
            onClick={() => goToPage(currentPage - 1)}
          >
            <Icon name="back" size={13} />
          </button>
          <form
            className="npdf-page-form"
            onSubmit={(e) => {
              e.preventDefault();
              const n = Number(pageInput);
              if (Number.isFinite(n) && n >= 1) goToPage(n);
            }}
          >
            <input
              className="npdf-page-input mono"
              value={pageInput}
              aria-label={t('pdfPageStatus', { page: currentPage, total: numPages || 1 })}
              onChange={(e) => setPageInput(e.target.value)}
              onBlur={() => {
                const n = Number(pageInput);
                if (Number.isFinite(n) && n >= 1) goToPage(n);
                else setPageInput(String(currentPage));
              }}
            />
            <span className="npdf-page-total mono">{`/ ${numPages || '—'}`}</span>
          </form>
          <button
            type="button"
            className="icon-btn"
            title={t('pdfNextPage')}
            aria-label={t('pdfNextPage')}
            disabled={numPages > 0 && currentPage >= numPages}
            onClick={() => goToPage(currentPage + 1)}
          >
            <Icon name="forward" size={13} />
          </button>
        </div>

        <div className="npdf-tb-group">
          <button
            type="button"
            className="icon-btn"
            title={t('pdfZoomOut')}
            aria-label={t('pdfZoomOut')}
            onClick={() => applyScale((scaleMode === 'fit' ? 1.0 : scaleMode) - 0.15)}
          >
            <Icon name="zoom-out" size={13} />
          </button>
          <button
            type="button"
            className="npdf-scale-btn mono"
            title={t('pdfFitWidth')}
            onClick={() => applyScale('fit')}
          >
            {scaleLabel}
          </button>
          <button
            type="button"
            className="icon-btn"
            title={t('pdfZoomIn')}
            aria-label={t('pdfZoomIn')}
            onClick={() => applyScale((scaleMode === 'fit' ? 1.0 : scaleMode) + 0.15)}
          >
            <Icon name="zoom" size={13} />
          </button>

          <span className="npdf-sep" aria-hidden="true" />

          <button
            type="button"
            className={`npdf-tool-btn${tool === 'select' ? ' active' : ''}`}
            title={t('pdfToolSelect')}
            onClick={() => toggleTool('select')}
          >
            <Icon name="text" size={13} />
          </button>
          <button
            type="button"
            className={`npdf-tool-btn${tool === 'rect' ? ' active' : ''}`}
            title={t('pdfToolCrop')}
            onClick={() => toggleTool(tool === 'rect' ? 'select' : 'rect')}
          >
            <Icon name="cut" size={13} />
          </button>
          <button
            type="button"
            className="icon-btn"
            title={t('pdfCopyPageEmbed')}
            aria-label={t('pdfCopyPageEmbed')}
            onClick={() =>
              void copyTextWithToast(
                formatPdfWikiRef(canonicalPath, { page: currentPage, embed: true }),
                t('pdfCopiedEmbed'),
              )
            }
          >
            <Icon name="copy" size={13} />
          </button>
          <button
            type="button"
            className={`icon-btn${findOpen ? ' active' : ''}`}
            title={t('pdfSearchPlaceholder')}
            aria-label={t('pdfSearchPlaceholder')}
            onClick={() => {
              setFindOpen((v) => {
                const next = !v;
                if (next) setTimeout(() => findInputRef.current?.focus(), 20);
                else dispatchFindNow('', 0);
                return next;
              });
            }}
          >
            <Icon name="search" size={13} />
          </button>
          <button
            type="button"
            className={`icon-btn${fullscreen ? ' active' : ''}`}
            title={fullscreen ? t('pdfExitFullscreen') : t('pdfFullscreen')}
            aria-label={fullscreen ? t('pdfExitFullscreen') : t('pdfFullscreen')}
            onClick={() => setFullscreen((v) => !v)}
          >
            <Icon name={fullscreen ? 'minimize' : 'maximize'} size={13} />
          </button>
        </div>
      </div>

      {tool === 'rect' && (
        <div className="npdf-tool-banner">
          <Icon name="cut" size={12} />
          <span>{t('pdfToolCropHint')}</span>
        </div>
      )}

      {findOpen && (
        <div className="npdf-find-bar">
          <Icon name="search" size={13} />
          <input
            ref={findInputRef}
            className="npdf-find-input"
            placeholder={t('pdfSearchPlaceholder')}
            value={findQuery}
            onChange={(e) => scheduleFindInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                dispatchFindNow(findQuery, e.shiftKey ? -1 : 1);
              } else if (e.key === 'Escape') {
                e.preventDefault();
                setFindOpen(false);
                dispatchFindNow('', 0);
              }
            }}
          />
          <span className="npdf-find-cnt mono">
            {findQuery.trim()
              ? findState.total > 0
                ? t('pdfSearchCount', { current: findState.current, total: findState.total })
                : t('pdfSearchNoMatch')
              : ''}
          </span>
          <button
            type="button"
            className="icon-btn"
            disabled={findState.total === 0}
            aria-label={t('pdfPrevPage')}
            onClick={() => dispatchFindNow(findQuery, -1)}
          >
            <Icon name="up" size={12} />
          </button>
          <button
            type="button"
            className="icon-btn"
            disabled={findState.total === 0}
            aria-label={t('pdfNextPage')}
            onClick={() => dispatchFindNow(findQuery, 1)}
          >
            <Icon name="down" size={12} />
          </button>
          <button
            type="button"
            className="icon-btn"
            aria-label={t('close')}
            onClick={() => {
              setFindOpen(false);
              dispatchFindNow('', 0);
            }}
          >
            <Icon name="x" size={12} />
          </button>
        </div>
      )}

      <div className="npdf-body">
        {outlineOpen && (
          <aside className="npdf-outline-drawer">
            <div className="npdf-outline-hd">{t('pdfOutline')}</div>
            {outline.length === 0 ? (
              <div className="npdf-outline-empty">{t('pdfOutlineEmpty')}</div>
            ) : (
              <PdfOutlineList items={outline} onSelectPage={(p) => goToPage(p)} />
            )}
          </aside>
        )}

        <div className="npdf-stage">
          {shellUrl && (
            <iframe
              ref={iframeRef}
              className="npdf-iframe"
              src={shellUrl}
              sandbox="allow-scripts"
              title={displayName}
            />
          )}
          {error ? (
            <div className="npdf-error-mask">{error}</div>
          ) : (
            loading && <div className="npdf-loading-mask">{t('pdfLoading')}</div>
          )}

          {!error && activeSelection && (
            <div className="npdf-float-bar">
              <span className="npdf-float-snip truncate">{activeSelection.text}</span>
              <button
                type="button"
                className="npdf-float-btn primary"
                onClick={() =>
                  void copyTextWithToast(
                    formatPdfWikiRef(canonicalPath, {
                      page: activeSelection.page,
                      selection: activeSelection.selection,
                      embed: true,
                    }),
                    t('pdfCopiedEmbed'),
                  )
                }
              >
                <Icon name="copy" size={12} />
                <span>{t('pdfCopySelectionEmbed')}</span>
              </button>
              <button
                type="button"
                className="npdf-float-btn"
                onClick={() =>
                  void copyTextWithToast(
                    formatPdfQuoteCallout(
                      canonicalPath,
                      activeSelection.page,
                      activeSelection.text,
                      activeSelection.selection,
                    ),
                    t('pdfCopiedQuote'),
                  )
                }
              >
                <Icon name="comment" size={12} />
                <span>{t('pdfCopySelectionQuote')}</span>
              </button>
              <button
                type="button"
                className="icon-btn"
                aria-label={t('close')}
                onClick={() => setActiveSelection(null)}
              >
                <Icon name="x" size={12} />
              </button>
            </div>
          )}

          {!error && activeRect && (
            <div className="npdf-float-bar">
              <span className="npdf-float-snip mono">{`p.${activeRect.page} · rect=${activeRect.rect.join(',')}`}</span>
              <button
                type="button"
                className="npdf-float-btn primary"
                onClick={() =>
                  void copyTextWithToast(
                    formatPdfWikiRef(canonicalPath, {
                      page: activeRect.page,
                      rect: activeRect.rect,
                      embed: true,
                    }),
                    t('pdfCopiedEmbed'),
                  )
                }
              >
                <Icon name="copy" size={12} />
                <span>{t('pdfCopyRectEmbed')}</span>
              </button>
              <button
                type="button"
                className="icon-btn"
                aria-label={t('close')}
                onClick={() => setActiveRect(null)}
              >
                <Icon name="x" size={12} />
              </button>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
