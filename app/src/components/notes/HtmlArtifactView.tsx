// Reusable interactive HTML Artifact (`.html`) Pro IDE Studio viewer & editor shared across
// Notes (`NoteDocumentPane`) and Session Right Panel (`NoteTabPane`).
// Layout (Option C — Pro Studio / IDE-Grade):
// - High-contrast dark CodeMirror 6 source pane (`#161b26`) with live Ln/Col cursor tracking
// - Full-bleed edge-to-edge sandboxed live preview (`sandbox="allow-scripts"`) via `preview.inline`
// - Interactive viewport breakpoint presets (`Auto` / `768` / `375`) + live ResizeObserver pixel ruler
// - Dark IDE bottom status bar (`HTML · UTF-8 · Ln/Col · lines · size | Sandbox OK`)
// - Supports controlled mode hoisting (into NotesView TabBar / NoteTabPane header) so zero extra toolbar rows stack.

import { defaultKeymap, history, historyKeymap, indentWithTab } from '@codemirror/commands';
import { bracketMatching, HighlightStyle, indentOnInput, LanguageDescription, syntaxHighlighting } from '@codemirror/language';
import { languages } from '@codemirror/language-data';
import { Compartment, EditorState, Transaction } from '@codemirror/state';
import { EditorView, highlightActiveLine, highlightActiveLineGutter, keymap, lineNumbers } from '@codemirror/view';
import { tags as lezerTags } from '@lezer/highlight';
import { diffLines } from 'diff';
import { useEffect, useMemo, useRef, useState } from 'react';
import { useBack } from '../../back';
import { writeClipboard } from '../../clipboard';
import { detectExternalHosts } from '../../embedMarkdown';
import { getT, trErr, useLang } from '../../i18n';
import {
  getCachedPreviewInlineUrl,
  getPreviewTransportGen,
  onPreviewTransportOpen,
  previewInlineUrl,
} from '../../previewUrls';
import { toast } from '../../store';
import { basename, downloadText, fmtSize } from '../../util';
import { Icon } from '../Icon';

const t = getT('notes');
const tEmb = getT('embeds');

export type HtmlArtifactMode = 'preview' | 'split' | 'source';
export type HtmlViewportPreset = 'auto' | '768' | '375';

export interface HtmlArtifactViewProps {
  raw: string;
  path: string;
  /** Optional human-readable path used for header display and download filenames when `path` is a virtual draft ID */
  displayPath?: string;
  readOnly?: boolean;
  compact?: boolean;
  mode?: HtmlArtifactMode;
  onModeChange?: (next: HtmlArtifactMode) => void;
  hideModeBar?: boolean;
  hideStatusBar?: boolean;
  backlinkCount?: number;
  onClickBacklinks?: () => void;
  pendingRaw?: string | null;
  pendingSummary?: string;
  onAcceptPending?: () => void;
  onRejectPending?: () => void;
  onChange?: (nextRaw: string) => void;
  onSave?: () => void;
  onQuoteHtml?: (snippet: string, range?: { fromLine: number; toLine: number }) => void;
}

// Dedicated Cursor / One Dark Pro palette for high-contrast code editing beside bright live previews
const htmlDarkHighlight = HighlightStyle.define([
  { tag: [lezerTags.tagName, lezerTags.standard(lezerTags.tagName), lezerTags.angleBracket], color: '#7dd3fc' },
  { tag: [lezerTags.attributeName, lezerTags.labelName], color: '#c4b5fd' },
  { tag: [lezerTags.string, lezerTags.special(lezerTags.string), lezerTags.attributeValue], color: '#86efac' },
  { tag: [lezerTags.keyword, lezerTags.controlKeyword, lezerTags.definitionKeyword, lezerTags.moduleKeyword], color: '#c084fc' },
  { tag: [lezerTags.propertyName, lezerTags.className, lezerTags.typeName], color: '#93c5fd' },
  { tag: [lezerTags.number, lezerTags.bool, lezerTags.atom, lezerTags.unit, lezerTags.color], color: '#fcd34d' },
  { tag: [lezerTags.function(lezerTags.variableName), lezerTags.function(lezerTags.propertyName)], color: '#60a5fa' },
  { tag: [lezerTags.comment, lezerTags.lineComment, lezerTags.blockComment, lezerTags.meta], color: '#64748b', fontStyle: 'italic' },
  { tag: [lezerTags.variableName, lezerTags.definition(lezerTags.variableName)], color: '#e2e8f0' },
  { tag: [lezerTags.operator, lezerTags.punctuation], color: '#94a3b8' },
  { tag: [lezerTags.invalid], color: '#f87171' },
]);

const htmlDarkCmTheme = EditorView.theme(
  {
    '&': {
      height: '100%',
      fontSize: 'var(--fs-editor, 12.5px)',
      backgroundColor: '#161b26',
      color: '#e2e8f0',
    },
    '&.cm-focused': { outline: 'none' },
    '.cm-scroller': {
      fontFamily: 'var(--font-editor, var(--mono))',
      lineHeight: 'var(--lh-editor, 21px)',
    },
    '.cm-content': { padding: '8px 12px', caretColor: '#60a5fa' },
    '.cm-cursor, .cm-dropCursor': { borderLeftColor: '#60a5fa' },
    '.cm-gutters': {
      backgroundColor: '#161b26',
      color: '#526077',
      borderRight: '1px solid rgba(148, 163, 184, 0.12)',
      userSelect: 'none',
    },
    '.cm-lineNumbers .cm-gutterElement': { padding: '0 10px 0 8px', minWidth: '38px' },
    '.cm-activeLine': { backgroundColor: 'rgba(59, 130, 246, 0.14)' },
    '.cm-activeLineGutter': { backgroundColor: 'rgba(59, 130, 246, 0.12)', color: '#93c5fd' },
    '&.cm-focused .cm-selectionBackground, .cm-selectionBackground, ::selection': {
      backgroundColor: 'rgba(59, 130, 246, 0.30) !important',
    },
    '.cm-matchingBracket': {
      backgroundColor: 'rgba(125, 211, 252, 0.18)',
      outline: '1px solid rgba(125, 211, 252, 0.45)',
    },
  },
  { dark: true },
);

function HtmlSourceEditor({
  value,
  readOnly,
  onChange,
  onSave,
  onCursorChange,
  onSelectionChange,
}: {
  value: string;
  readOnly: boolean;
  onChange?: (next: string) => void;
  onSave?: () => void;
  onCursorChange?: (line: number, col: number) => void;
  onSelectionChange?: (sel: { text: string; fromLine: number; toLine: number } | null) => void;
}) {
  const hostRef = useRef<HTMLDivElement>(null);
  const viewRef = useRef<EditorView | null>(null);
  const roCompRef = useRef(new Compartment());
  const langCompRef = useRef(new Compartment());
  const externalSyncRef = useRef(false);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;
  const onSaveRef = useRef(onSave);
  onSaveRef.current = onSave;
  const onCursorRef = useRef(onCursorChange);
  onCursorRef.current = onCursorChange;
  const onSelectionRef = useRef(onSelectionChange);
  onSelectionRef.current = onSelectionChange;

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    const roComp = roCompRef.current;
    const langComp = langCompRef.current;

    const state = EditorState.create({
      doc: value,
      extensions: [
        lineNumbers(),
        highlightActiveLine(),
        highlightActiveLineGutter(),
        history(),
        bracketMatching(),
        indentOnInput(),
        EditorView.lineWrapping,
        syntaxHighlighting(htmlDarkHighlight),
        htmlDarkCmTheme,
        roComp.of([EditorState.readOnly.of(readOnly), EditorView.editable.of(!readOnly)]),
        langComp.of([]),
        keymap.of([
          {
            key: 'Mod-s',
            run: () => {
              if (!onSaveRef.current) return false;
              onSaveRef.current();
              return true;
            },
          },
          indentWithTab,
          ...defaultKeymap,
          ...historyKeymap,
        ]),
        EditorView.updateListener.of((update) => {
          if (update.docChanged && !externalSyncRef.current) {
            onChangeRef.current?.(update.state.doc.toString());
          }
          if (update.selectionSet || update.docChanged) {
            const main = update.state.selection.main;
            const ln = update.state.doc.lineAt(main.head);
            onCursorRef.current?.(ln.number, main.head - ln.from + 1);
            if (!main.empty) {
              const fromLine = update.state.doc.lineAt(main.from).number;
              const toLine = update.state.doc.lineAt(main.to).number;
              const text = update.state.sliceDoc(main.from, main.to);
              onSelectionRef.current?.(text.trim() ? { text, fromLine, toLine } : null);
            } else {
              onSelectionRef.current?.(null);
            }
          }
        }),
      ],
    });
    const view = new EditorView({ state, parent: host });
    viewRef.current = view;

    let alive = true;
    const desc = LanguageDescription.matchLanguageName(languages, 'html', true);
    if (desc) {
      void desc
        .load()
        .then((support) => {
          if (!alive || !viewRef.current) return;
          viewRef.current.dispatch({ effects: langComp.reconfigure(support) });
        })
        .catch(() => {});
    }

    return () => {
      alive = false;
      view.destroy();
      viewRef.current = null;
    };
  }, []);

  useEffect(() => {
    viewRef.current?.dispatch({
      effects: roCompRef.current.reconfigure([
        EditorState.readOnly.of(readOnly),
        EditorView.editable.of(!readOnly),
      ]),
    });
  }, [readOnly]);

  useEffect(() => {
    const view = viewRef.current;
    if (!view) return;
    const cur = view.state.doc.toString();
    if (cur !== value) {
      externalSyncRef.current = true;
      try {
        view.dispatch({
          changes: { from: 0, to: cur.length, insert: value },
          annotations: Transaction.addToHistory.of(false),
        });
      } finally {
        externalSyncRef.current = false;
      }
    }
  }, [value]);

  return <div ref={hostRef} className="html-art-cm" />;
}

export function HtmlArtifactView({
  raw,
  path,
  displayPath,
  readOnly = false,
  compact = false,
  mode: controlledMode,
  onModeChange,
  hideModeBar = false,
  hideStatusBar = false,
  backlinkCount,
  onClickBacklinks,
  pendingRaw = null,
  pendingSummary,
  onAcceptPending,
  onRejectPending,
  onChange,
  onSave,
  onQuoteHtml,
}: HtmlArtifactViewProps) {
  useLang();
  const [internalMode, setInternalMode] = useState<HtmlArtifactMode>('preview');
  const [viewportPreset, setViewportPreset] = useState<HtmlViewportPreset>('auto');
  const [viewportDims, setViewportDims] = useState<{ w: number; h: number }>({ w: 0, h: 0 });
  const [cursorPos, setCursorPos] = useState<{ line: number; col: number }>({ line: 1, col: 1 });
  const [pendingTab, setPendingTab] = useState<'preview' | 'diff' | 'current'>('preview');
  const [allowExternal, setAllowExternal] = useState(false);
  const [reloadTick, setReloadTick] = useState(0);
  const [fullscreen, setFullscreen] = useState(false);
  const [copied, setCopied] = useState(false);
  const [iframeUrl, setIframeUrl] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [tGen, setTGen] = useState(() => getPreviewTransportGen());
  const viewportFrameRef = useRef<HTMLDivElement>(null);
  const sourceSelectionRef = useRef<{ text: string; fromLine: number; toLine: number } | null>(null);

  const handleQuote = () => {
    if (!onQuoteHtml) return;
    const sel = sourceSelectionRef.current;
    if (sel && sel.text.trim()) {
      onQuoteHtml(sel.text, { fromLine: sel.fromLine, toLine: sel.toLine });
      return;
    }
    const totalLines = Math.max(1, previewSourceNow.split('\n').length);
    onQuoteHtml(previewSourceNow, { fromLine: 1, toLine: totalLines });
  };

  const mode = controlledMode ?? internalMode;
  const setMode = (next: HtmlArtifactMode) => {
    if (controlledMode === undefined) setInternalMode(next);
    onModeChange?.(next);
  };

  useBack(fullscreen, () => setFullscreen(false));

  // Reset per-artifact transient states when switching to a different `.html` file
  useEffect(() => {
    setAllowExternal(false);
    setReloadTick(0);
    setLoadError(null);
    setFullscreen(false);
    setViewportPreset('auto');
    setCursorPos({ line: 1, col: 1 });
    sourceSelectionRef.current = null;
  }, [path]);

  // Default to AI Proposal Preview in offline sandbox whenever a new pending write arrives
  useEffect(() => {
    if (pendingRaw !== null) {
      setPendingTab('preview');
      setAllowExternal(false);
    }
  }, [pendingRaw]);

  // Refresh inline preview token when yi-web reconnects
  useEffect(() => onPreviewTransportOpen(() => setTGen(getPreviewTransportGen())), []);

  // Close fullscreen on Escape
  useEffect(() => {
    if (!fullscreen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        setFullscreen(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [fullscreen]);

  const effectiveMode: HtmlArtifactMode = compact && !fullscreen && mode === 'split' ? 'preview' : mode;
  const effectiveReadOnly = readOnly || !onChange;
  const hasPending = pendingRaw !== null;
  const previewSourceNow = hasPending && pendingTab === 'preview' ? pendingRaw : raw;

  // Debounce live preview updates while editing HTML source so typing stays smooth
  const [debouncedPreviewSource, setDebouncedPreviewSource] = useState(previewSourceNow);
  const prevPathForDebounceRef = useRef(path);
  useEffect(() => {
    if (prevPathForDebounceRef.current !== path) {
      prevPathForDebounceRef.current = path;
      setDebouncedPreviewSource(previewSourceNow);
      return;
    }
    if (effectiveMode === 'preview' || hasPending) {
      setDebouncedPreviewSource(previewSourceNow);
      return;
    }
    const timer = window.setTimeout(() => setDebouncedPreviewSource(previewSourceNow), 350);
    return () => window.clearTimeout(timer);
  }, [previewSourceNow, path, effectiveMode, hasPending]);

  const wantsPreview = hasPending ? pendingTab !== 'diff' : effectiveMode !== 'source';
  const showsSource = !hasPending && (effectiveMode === 'source' || effectiveMode === 'split');
  const externalHosts = useMemo(() => detectExternalHosts(debouncedPreviewSource), [debouncedPreviewSource]);

  // Clear stale editor selection whenever the source pane is hidden (e.g. Preview or Pending Diff)
  useEffect(() => {
    if (!showsSource) sourceSelectionRef.current = null;
  }, [showsSource]);

  // Live ResizeObserver measuring the rendered preview frame for IDE pixel readout
  useEffect(() => {
    const el = viewportFrameRef.current;
    if (!el || !wantsPreview || typeof ResizeObserver === 'undefined') return;
    const update = () => {
      const r = el.getBoundingClientRect();
      const w = Math.round(r.width);
      const h = Math.round(r.height);
      setViewportDims((prev) => (prev.w === w && prev.h === h ? prev : { w, h }));
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(el);
    return () => ro.disconnect();
  }, [wantsPreview, effectiveMode, viewportPreset, fullscreen]);

  useEffect(() => {
    if (!wantsPreview) {
      setIframeUrl(null);
      return;
    }
    let alive = true;
    setLoadError(null);
    const forceRefresh = reloadTick > 0;
    if (!forceRefresh) {
      const cached = getCachedPreviewInlineUrl(debouncedPreviewSource, 'html', allowExternal);
      if (cached) {
        setIframeUrl(cached);
        return;
      }
    }
    previewInlineUrl(debouncedPreviewSource, 'html', allowExternal, forceRefresh)
      .then((u) => {
        if (!alive) return;
        setIframeUrl(`${u}${reloadTick ? `?r=${reloadTick}` : ''}`);
      })
      .catch((e) => {
        if (!alive) return;
        setLoadError(trErr(e).replace(/^Error:\s*/, ''));
      });
    return () => {
      alive = false;
    };
  }, [wantsPreview, debouncedPreviewSource, allowExternal, reloadTick, tGen]);

  const diffParts = useMemo(() => {
    if (!hasPending || pendingTab !== 'diff') return null;
    return diffLines(raw, pendingRaw ?? '');
  }, [hasPending, pendingTab, raw, pendingRaw]);

  const lineCount = useMemo(() => (raw ? raw.split('\n').length : 0), [raw]);
  const byteSize = useMemo(() => new TextEncoder().encode(raw).length, [raw]);

  const pathParts = useMemo(() => {
    const norm = (displayPath || path).replace(/\\/g, '/');
    const idx = norm.lastIndexOf('/');
    return {
      dir: idx >= 0 ? norm.slice(0, idx) : '',
      file: idx >= 0 ? norm.slice(idx + 1) : norm || 'artifact.html',
    };
  }, [displayPath, path]);

  const handleCopy = async () => {
    const ok = await writeClipboard(previewSourceNow);
    if (ok) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } else {
      toast(tEmb('copyFailed'), 'error');
    }
  };

  const handleDownload = () => {
    const fname = basename(displayPath || path) || 'artifact.html';
    const safeName = /\.html?$/i.test(fname) ? fname : `${fname}.html`;
    void downloadText(safeName, previewSourceNow, 'text/html').catch((e) => {
      toast(e instanceof Error ? e.message : String(e), 'error');
    });
  };

  const onRootKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (e.defaultPrevented) return;
    if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === 's') {
      if (onSave) {
        e.preventDefault();
        e.stopPropagation();
        onSave();
      }
    }
  };

  const showCdnBanner = wantsPreview && externalHosts.length > 0 && !allowExternal;
  const effectivePreset: HtmlViewportPreset = compact && !fullscreen ? 'auto' : viewportPreset;

  const modeSwitcher = !hasPending && (!hideModeBar || fullscreen) && (
    <div className="html-art-mode-seg" role="group" aria-label={t('htmlViewMode')}>
      <button
        type="button"
        className={`html-art-mode-btn${effectiveMode === 'preview' ? ' active' : ''}`}
        aria-pressed={effectiveMode === 'preview'}
        onClick={() => setMode('preview')}
      >
        {t('htmlModePreview')}
      </button>
      {(!compact || fullscreen) && (
        <button
          type="button"
          className={`html-art-mode-btn${effectiveMode === 'split' ? ' active' : ''}`}
          aria-pressed={effectiveMode === 'split'}
          onClick={() => setMode('split')}
        >
          {t('htmlModeSplit')}
        </button>
      )}
      <button
        type="button"
        className={`html-art-mode-btn${effectiveMode === 'source' ? ' active' : ''}`}
        aria-pressed={effectiveMode === 'source'}
        onClick={() => setMode('source')}
      >
        {t('htmlModeSource')}
      </button>
    </div>
  );

  const previewNode = (
    <div className={`html-art-preview-stage${effectivePreset !== 'auto' ? ' is-framed' : ''}`}>
      <div
        ref={viewportFrameRef}
        className={`html-art-viewport-frame is-preset-${effectivePreset}`}
      >
        {loadError ? (
          <div className="html-art-status">
            <Icon name="alert" size={16} />
            <span>{loadError}</span>
          </div>
        ) : iframeUrl ? (
          <iframe
            key={`${iframeUrl}:${reloadTick}`}
            className="html-art-iframe"
            src={iframeUrl}
            sandbox="allow-scripts"
            title={basename(displayPath || path) || t('docKindHtml')}
          />
        ) : (
          <div className="html-art-status" role="status">
            <span className="spinner mini" />
            <span>{tEmb('loadingPreview')}</span>
          </div>
        )}
      </div>
    </div>
  );

  const previewPaneHeader = (
    <div className="html-art-preview-hd">
      <div className="html-art-hd-left">
        <span
          className={`html-art-live-dot${showCdnBanner ? ' is-warn' : ''}`}
          aria-hidden="true"
        />
        <span className="html-art-hd-title truncate">
          {allowExternal ? t('htmlLivePreviewCdn') : t('htmlLivePreview')}
        </span>
      </div>

      <div className="html-art-hd-right">
        {modeSwitcher}
        {(!compact || fullscreen) && !hasPending && (
          <div className="html-art-bp-group mono" role="group" aria-label={t('htmlBreakpointAuto')}>
            <button
              type="button"
              className={`html-art-bp-btn${effectivePreset === 'auto' ? ' active' : ''}`}
              aria-pressed={effectivePreset === 'auto'}
              title={t('htmlBreakpointAuto')}
              onClick={() => setViewportPreset('auto')}
            >
              {t('htmlBreakpointAuto')}
            </button>
            <button
              type="button"
              className={`html-art-bp-btn${effectivePreset === '768' ? ' active' : ''}`}
              aria-pressed={effectivePreset === '768'}
              title={t('htmlBreakpointTablet')}
              onClick={() => setViewportPreset('768')}
            >
              768
            </button>
            <button
              type="button"
              className={`html-art-bp-btn${effectivePreset === '375' ? ' active' : ''}`}
              aria-pressed={effectivePreset === '375'}
              title={t('htmlBreakpointMobile')}
              onClick={() => setViewportPreset('375')}
            >
              375
            </button>
          </div>
        )}
        {viewportDims.w > 0 && viewportDims.h > 0 && (
          <span className="html-art-dims mono hide-mobile">
            {`${viewportDims.w} × ${viewportDims.h}`}
          </span>
        )}
        <div className="html-art-hd-acts">
          <button
            type="button"
            className="html-art-ic-btn"
            title={tEmb('reloadPreview')}
            aria-label={tEmb('reloadPreview')}
            onClick={() => setReloadTick((n) => n + 1)}
          >
            <Icon name="refresh" size={13} />
          </button>
          <button
            type="button"
            className="html-art-ic-btn"
            title={copied ? tEmb('copied') : tEmb('copySource')}
            aria-label={copied ? tEmb('copied') : tEmb('copySource')}
            onClick={() => void handleCopy()}
          >
            <Icon name={copied ? 'check' : 'copy'} size={13} />
          </button>
          <button
            type="button"
            className="html-art-ic-btn"
            title={tEmb('download')}
            aria-label={tEmb('download')}
            onClick={handleDownload}
          >
            <Icon name="download" size={13} />
          </button>
          {onQuoteHtml && (
            <button
              type="button"
              className="html-art-ic-btn"
              title={t('insertIntoChat')}
              aria-label={t('insertIntoChat')}
              onClick={handleQuote}
            >
              <Icon name="quote" size={13} />
            </button>
          )}
          <button
            type="button"
            className="html-art-ic-btn"
            title={fullscreen ? t('htmlExitFullscreen') : t('htmlFullscreen')}
            aria-label={fullscreen ? t('htmlExitFullscreen') : t('htmlFullscreen')}
            onClick={() => setFullscreen((v) => !v)}
          >
            <Icon name={fullscreen ? 'minimize' : 'maximize'} size={13} />
          </button>
        </div>
      </div>
    </div>
  );

  const sourcePaneHeader = (standaloneActions: boolean) => (
    <div className="html-art-source-hd">
      <div className="html-art-hd-left mono">
        <span className="html-art-source-prefix">{t('htmlSourceHeader')}</span>
        <span className="html-art-source-path truncate" title={displayPath || path}>
          {pathParts.dir ? (
            <>
              <span className="html-art-source-dir">{`${pathParts.dir} / `}</span>
              <span className="html-art-source-file">{pathParts.file}</span>
            </>
          ) : (
            <span className="html-art-source-file">{pathParts.file}</span>
          )}
        </span>
      </div>
      <div className="html-art-hd-right">
        {standaloneActions && modeSwitcher}
        <span className="html-art-source-meta mono hide-mobile">
          {`${t('docKindHtml')} · ${t('htmlMetaLines', { count: lineCount })}`}
        </span>
        {standaloneActions && (
          <div className="html-art-hd-acts">
            <button
              type="button"
              className="html-art-ic-btn is-dark"
              title={copied ? tEmb('copied') : tEmb('copySource')}
              aria-label={copied ? tEmb('copied') : tEmb('copySource')}
              onClick={() => void handleCopy()}
            >
              <Icon name={copied ? 'check' : 'copy'} size={13} />
            </button>
            <button
              type="button"
              className="html-art-ic-btn is-dark"
              title={tEmb('download')}
              aria-label={tEmb('download')}
              onClick={handleDownload}
            >
              <Icon name="download" size={13} />
            </button>
            {onQuoteHtml && (
              <button
                type="button"
                className="html-art-ic-btn is-dark"
                title={t('insertIntoChat')}
                aria-label={t('insertIntoChat')}
                onClick={handleQuote}
              >
                <Icon name="quote" size={13} />
              </button>
            )}
            <button
              type="button"
              className="html-art-ic-btn is-dark"
              title={fullscreen ? t('htmlExitFullscreen') : t('htmlFullscreen')}
              aria-label={fullscreen ? t('htmlExitFullscreen') : t('htmlFullscreen')}
              onClick={() => setFullscreen((v) => !v)}
            >
              <Icon name={fullscreen ? 'minimize' : 'maximize'} size={13} />
            </button>
          </div>
        )}
      </div>
    </div>
  );

  return (
    <div
      className={`html-art-root${compact ? ' is-compact' : ''}${fullscreen ? ' is-fullscreen' : ''}`}
      onKeyDown={onRootKeyDown}
    >
      {/* Pending AI Write Review Banner (Confirm mode) */}
      {hasPending && (
        <div className="html-art-pending-bar">
          <div className="html-art-pending-left">
            <Icon name="noteProposal" size={13} />
            <span className="truncate">{pendingSummary || t('htmlPendingProposal')}</span>
          </div>
          <div className="html-art-pending-right">
            <div className="nv-seg" role="group" aria-label={t('htmlPendingProposal')}>
              <button
                type="button"
                className={`nv-seg-btn${pendingTab === 'preview' ? ' active' : ''}`}
                onClick={() => setPendingTab('preview')}
              >
                {t('htmlPendingPreview')}
              </button>
              <button
                type="button"
                className={`nv-seg-btn${pendingTab === 'diff' ? ' active' : ''}`}
                onClick={() => setPendingTab('diff')}
              >
                {t('htmlPendingDiff')}
              </button>
              <button
                type="button"
                className={`nv-seg-btn${pendingTab === 'current' ? ' active' : ''}`}
                onClick={() => setPendingTab('current')}
              >
                {t('htmlPendingCurrent')}
              </button>
            </div>
            {onRejectPending && (
              <button type="button" className="btn xs" onClick={onRejectPending}>
                {t('aiDiffRejectAll')}
              </button>
            )}
            {onAcceptPending && (
              <button type="button" className="btn xs note-btn-accept" onClick={onAcceptPending}>
                <Icon name="check" size={11} />
                <span>{t('aiDiffAcceptAll')}</span>
              </button>
            )}
          </div>
        </div>
      )}

      {/* External CDN Shield Banner (offline sandbox by default; opt-in per artifact) */}
      {showCdnBanner && (
        <div className="embed-cdn-banner html-art-cdn-banner">
          <span className="embed-cdn-text">
            <Icon name="shield" size={13} />
            <span>{tEmb('externalResourcesBlocked', { hosts: externalHosts.slice(0, 3).join(', ') })}</span>
          </span>
          <button
            type="button"
            className="btn xs"
            onClick={() => setAllowExternal(true)}
          >
            {tEmb('allowExternal')}
          </button>
        </div>
      )}

      {/* Main Pro IDE Stage */}
      <div className="html-art-body">
        {hasPending && pendingTab === 'diff' && diffParts ? (
          <div className="html-art-diff-stage mono">
            {diffParts.map((part, idx) => {
              const cls = part.added ? 'is-add' : part.removed ? 'is-del' : 'is-ctx';
              const prefix = part.added ? '+' : part.removed ? '-' : ' ';
              const lines = part.value.replace(/\n$/, '').split('\n');
              return (
                <div key={idx} className={`html-art-diff-chunk ${cls}`}>
                  {lines.map((ln, li) => (
                    <div key={li} className="html-art-diff-line">
                      <span className="html-art-diff-sig">{prefix}</span>
                      <span>{ln}</span>
                    </div>
                  ))}
                </div>
              );
            })}
          </div>
        ) : !hasPending && effectiveMode === 'source' ? (
          <div className="html-art-editor-pane is-dark">
            {sourcePaneHeader(true)}
            <div className="html-art-cm-wrap">
              <HtmlSourceEditor
                value={raw}
                readOnly={effectiveReadOnly}
                onChange={onChange}
                onSave={onSave}
                onCursorChange={(line, col) => setCursorPos({ line, col })}
                onSelectionChange={(sel) => {
                  sourceSelectionRef.current = sel;
                }}
              />
            </div>
          </div>
        ) : !hasPending && effectiveMode === 'split' ? (
          <div className="html-art-split">
            <div className="html-art-split-editor is-dark">
              {sourcePaneHeader(false)}
              <div className="html-art-cm-wrap">
                <HtmlSourceEditor
                  value={raw}
                  readOnly={effectiveReadOnly}
                  onChange={onChange}
                  onSave={onSave}
                  onCursorChange={(line, col) => setCursorPos({ line, col })}
                  onSelectionChange={(sel) => {
                    sourceSelectionRef.current = sel;
                  }}
                />
              </div>
            </div>
            <div className="html-art-split-preview">
              {previewPaneHeader}
              {previewNode}
            </div>
          </div>
        ) : (
          <div className="html-art-preview-pane">
            {previewPaneHeader}
            {previewNode}
          </div>
        )}
      </div>

      {/* Pro IDE Bottom Status Bar */}
      {!hideStatusBar && (
        <footer className="html-art-ide-status mono hide-mobile">
          <div className="html-art-ide-status-l">
            <span className="html-art-ide-lang">{t('docKindHtml')}</span>
            <span>{t('encodingUtf8')}</span>
            {showsSource && (
              <span>{t('htmlStatusCursor', { line: cursorPos.line, col: cursorPos.col })}</span>
            )}
            <span>{`${t('htmlMetaLines', { count: lineCount })} · ${fmtSize(byteSize)}`}</span>
          </div>
          <div className="html-art-ide-status-r">
            {allowExternal ? (
              <span className="html-art-sb-ok">{`● ${t('htmlStatusSandboxCdn')}`}</span>
            ) : externalHosts.length > 0 ? (
              <button
                type="button"
                className="html-art-sb-warn"
                onClick={() => setAllowExternal(true)}
              >
                {`● ${t('htmlStatusSandboxBlocked', { count: externalHosts.length })}`}
              </button>
            ) : (
              <span className="html-art-sb-ok">{`● ${t('htmlStatusSandboxOk')}`}</span>
            )}
            {wantsPreview && (
              <span>{effectivePreset === 'auto' ? '100%' : `${effectivePreset}px`}</span>
            )}
            {backlinkCount !== undefined && onClickBacklinks && (
              <button
                type="button"
                className="html-art-sb-btn"
                onClick={onClickBacklinks}
              >
                {t('statusBacklinks', { count: backlinkCount })}
              </button>
            )}
          </div>
        </footer>
      )}
    </div>
  );
}
