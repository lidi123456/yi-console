import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { hydrateImages, type ImgCtx } from '../chatImages';
import { hydrateFileLinks, hydratePaths, openFileLink } from '../chatFiles';
import { hydrateNoteLinks, openNoteLink, openNoteLinkMenu } from '../chatNotes';
import type { EmbedSpec } from '../embedMarkdown';
import { reconcileMarkdownBlocks, type PortalReconcileOpts } from '../embedDomReconcile';
import { getT, useLang } from '../i18n';
import { getKatexSync, hydrateMath, loadKatex } from '../math';
import {
  cancelFitTables,
  enhanceTables,
  handleBlockActionClick,
  makeCopyBtn,
  observeTableResize,
  preserveTableScrollLeft,
  scheduleFitTables,
  scheduleResizeFitTables,
  setCopyBtnState,
} from '../tableEnhance';
import { createStreamingMarkdownRenderer, type StreamingMarkdownSession } from '../streamingMarkdown';
import { renderDiagramMarkdown, type DiagramMarkdownResult } from '../util';
import { ChatMediaCard } from './ChatMediaCard';
import { ChatHtmlFileCard, ChatSandboxCodeCard } from './ChatSandboxCard';
import { MermaidBlock } from './MermaidBlock';
import { TableViewer } from './TableViewer';

const tChat = getT('chatView');

/** Extract fence language label from `<pre><code class="language-xxx">` */
function codeBlockLang(pre: HTMLPreElement): string {
  const cls = pre.querySelector('code')?.className ?? '';
  const m = /\blanguage-([a-z0-9_+#.-]+)\b/i.exec(cls);
  return m ? m[1].toLowerCase() : '';
}

function imgCtxEqual(a: ImgCtx | null, b: ImgCtx | null): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    a.hostId === b.hostId &&
    a.hostName === b.hostName &&
    a.local === b.local &&
    a.cwd === b.cwd &&
    a.sessionId === b.sessionId
  );
}

/** Build a marker-normalized structural fingerprint for one top-level child of `frag` so unchanged streaming blocks stay untouched */
function blockFingerprint(node: ChildNode, model: DiagramMarkdownResult, embedsEnabled: boolean): string {
  if (node.nodeType === 3) return `T:${node.nodeValue ?? ''}`;
  if (node.nodeType !== 1) return `N:${node.nodeType}`;
  const el = node as HTMLElement;
  const marker = model.marker;
  let html = el.outerHTML;
  if (marker && html.includes(marker)) {
    html = html.split(marker).join('__M__');
  }
  let extra = '';
  if (marker) {
    const mathNodes = el.matches(`[data-math="${marker}"]`)
      ? [el]
      : Array.from(el.querySelectorAll<HTMLElement>(`[data-math="${marker}"]`));
    for (const m of mathNodes) {
      const item = model.maths[Number(m.dataset.index)];
      if (item) extra += `|M:${item.display ? 1 : 0}:${item.tex}:${item.raw}`;
    }
    if (embedsEnabled) {
      const embedNodes = el.matches(`[data-embed="${marker}"]`)
        ? [el]
        : Array.from(el.querySelectorAll<HTMLElement>(`[data-embed="${marker}"]`));
      for (const em of embedNodes) {
        extra += `|E:${em.dataset.slot ?? ''}`;
      }
    } else {
      const diagNodes = el.matches(`[data-diagram="${marker}"]`)
        ? [el]
        : Array.from(el.querySelectorAll<HTMLElement>(`[data-diagram="${marker}"]`));
      for (const dg of diagNodes) {
        const idx = Number(dg.dataset.index);
        const item = model.diagrams[idx];
        extra += `|D:${idx}:${item ? (item.closed ? '1' : '0') : ''}`;
      }
    }
  }
  return `E:${html}${extra}`;
}

/** Wrap chat code blocks and Markdown tables with floating top-right actions outside `<pre>` / `<table>` so manual selection stays clean */
function hydrateCopyBlocks(root: HTMLElement, copiedUntil: Map<string, number>) {
  const now = Date.now();
  let codeIdx = 0;
  for (const pre of Array.from(root.querySelectorAll<HTMLPreElement>('pre'))) {
    if (pre.closest('.mermaid-block, .embed-slot-box, .md-embed-slot, .md-embed-portal, table')) continue;
    const key = `code:${codeIdx++}`;
    const copied = (copiedUntil.get(key) ?? 0) > now;
    if (pre.parentElement?.classList.contains('md-code-wrap')) {
      const btn = pre.parentElement.querySelector<HTMLButtonElement>(':scope > .copy-float-anchor > button.copy-float-btn');
      if (btn) {
        const expectedTitle = copied ? tChat('copied') : tChat('copyCode');
        if (btn.dataset.copyKey !== key || btn.classList.contains('copied') !== copied || btn.title !== expectedTitle) {
          btn.dataset.copyKey = key;
          setCopyBtnState(btn, copied);
        }
      }
      continue;
    }
    const lang = codeBlockLang(pre);
    const wrap = document.createElement('div');
    wrap.className = lang ? 'md-code-wrap has-lang' : 'md-code-wrap';
    const anchor = document.createElement('div');
    anchor.className = 'copy-float-anchor';
    anchor.append(makeCopyBtn('code', key, copied));
    pre.replaceWith(wrap);
    if (lang) {
      const head = document.createElement('div');
      head.className = 'md-code-head';
      head.setAttribute('aria-hidden', 'true');
      const tag = document.createElement('span');
      tag.className = 'md-code-lang mono';
      tag.textContent = lang;
      head.append(tag);
      wrap.append(anchor, head, pre);
    } else {
      wrap.append(anchor, pre);
    }
  }
  enhanceTables(root, copiedUntil, true, false);
}

export const ChatMarkdown = memo(function ChatMarkdown({
  text,
  streaming = false,
  ctx = null,
  embedMode,
  disableFullscreen = false,
}: {
  text: string;
  streaming?: boolean;
  ctx?: ImgCtx | null;
  /** `full`: auto-render video/audio & `html preview` / `svg preview`; `manual`: click-to-preview only (Review); `off`: legacy Mermaid-only */
  embedMode?: 'full' | 'manual' | 'off';
  /** Disable CSS-fixed fullscreen when hosted inside an isolated stacking context such as `.wp-code` in `ReviewInlineWidget` */
  disableFullscreen?: boolean;
}) {
  const [, lang] = useLang();
  const resolvedEmbedMode = embedMode ?? (ctx ? 'full' : 'manual');
  const embedsEnabled = resolvedEmbedMode !== 'off';
  const streamSessionRef = useRef<StreamingMarkdownSession | null>(null);
  const model = useMemo(() => {
    if (!streaming) {
      streamSessionRef.current?.reset();
      streamSessionRef.current = null;
      return renderDiagramMarkdown(text, { cache: true, embeds: embedsEnabled, streaming: false });
    }
    if (!streamSessionRef.current) {
      streamSessionRef.current = createStreamingMarkdownRenderer(renderDiagramMarkdown);
    }
    return streamSessionRef.current.render(text, { embeds: embedsEnabled });
  }, [text, streaming, embedsEnabled]);
  const ref = useRef<HTMLDivElement>(null);
  // Stable portal mount targets keyed by `${kind}:${slotIndex}` so mixed embeds & code-preview toggles never shift state
  const targetMapRef = useRef<Map<string, HTMLElement>>(new Map());
  const copiedUntil = useRef<Map<string, number>>(new Map());
  const timers = useRef<Map<string, ReturnType<typeof setTimeout>>>(new Map());
  const [expandedTable, setExpandedTable] = useState<HTMLTableElement | null>(null);
  const [openPreviews, setOpenPreviews] = useState<Set<string>>(() => new Set());
  const [katexTick, setKatexTick] = useState(0);
  const needsKatexRef = useRef(false);
  const prevRenderRef = useRef<{
    model: DiagramMarkdownResult;
    fingerprints: string[] | null;
    ctx: ImgCtx | null;
    lang: string;
    streaming: boolean;
    katexTick: number;
    embedsEnabled: boolean;
  } | null>(null);

  const togglePreview = useCallback((slotKey: string, open: boolean) => {
    setOpenPreviews((prev) => {
      if (prev.has(slotKey) === open) return prev;
      const next = new Set(prev);
      if (open) next.add(slotKey);
      else next.delete(slotKey);
      return next;
    });
  }, []);

  const embedTargets = useMemo(() => {
    const map = targetMapRef.current;
    const out = new Map<string, HTMLElement>();
    if (embedsEnabled) {
      for (const embed of model.embeds) {
        let host = map.get(embed.slotKey);
        if (!host) {
          host = document.createElement('div');
          host.className = 'md-embed-portal';
          map.set(embed.slotKey, host);
        }
        out.set(embed.slotKey, host);
      }
    } else {
      model.diagrams.forEach((_, idx) => {
        const key = `mermaid:${idx}`;
        let host = map.get(key);
        if (!host) {
          host = document.createElement('div');
          map.set(key, host);
        }
        out.set(key, host);
      });
    }
    return out;
  }, [model, embedsEnabled]);

  useEffect(() => {
    if (!needsKatexRef.current) return;
    if (getKatexSync()) {
      setKatexTick((n) => n + 1);
      return;
    }
    let active = true;
    void loadKatex().then(
      () => active && setKatexTick((n) => n + 1),
      () => {},
    );
    return () => {
      active = false;
    };
  }, [model, embedTargets, ctx, lang, streaming, katexTick]);

  useLayoutEffect(() => {
    const root = ref.current;
    return () => {
      streamSessionRef.current?.reset();
      streamSessionRef.current = null;
      if (root) cancelFitTables(root);
      for (const timer of timers.current.values()) clearTimeout(timer);
      timers.current.clear();
    };
  }, []);

  useEffect(() => {
    const root = ref.current;
    if (!root) return;
    let prevW = root.clientWidth;
    const unobserve = observeTableResize(root, () => {
      const nextW = root.clientWidth;
      if (!nextW || nextW === prevW) return;
      if (!root.querySelector('.md-table-wrap')) {
        prevW = nextW;
        return;
      }
      prevW = nextW;
      // Coalesce panel drag frames across all resized bubbles into a single batched table layout pass
      scheduleResizeFitTables(root);
    });
    return () => {
      unobserve();
      cancelFitTables(root);
    };
  }, []);

  useLayoutEffect(() => {
    const root = ref.current;
    if (!root) return;
    const prev = prevRenderRef.current;
    // Skip DOM rebuild and hydration completely when all render inputs are equivalent
    // (e.g. upstream re-renders passing a fresh `ctx` object with identical fields on static messages).
    if (
      prev !== null &&
      prev.model === model &&
      prev.embedsEnabled === embedsEnabled &&
      prev.lang === lang &&
      prev.streaming === streaming &&
      prev.katexTick === katexTick &&
      imgCtxEqual(prev.ctx, ctx)
    ) {
      return;
    }
    const frag = model.cloneContent();
    const canReusePrefix =
      prev !== null &&
      prev.fingerprints !== null &&
      prev.embedsEnabled === embedsEnabled &&
      prev.lang === lang &&
      prev.streaming === streaming &&
      prev.katexTick === katexTick &&
      imgCtxEqual(prev.ctx, ctx);
    // Avoid serializing every top-level node via `el.outerHTML` on static historical mounts;
    // block fingerprints are only needed while streaming or incrementally updating an existing stream.
    const nextFingerprints =
      streaming || canReusePrefix
        ? Array.from(frag.childNodes, (n) => blockFingerprint(n, model, embedsEnabled))
        : null;

    const portalOpts: PortalReconcileOpts | null =
      embedsEnabled && model.embeds.length > 0
        ? {
            placeholderSelector: `[data-embed="${model.marker}"]`,
            getSlotKey: (ph) => ph.dataset.slot,
            targetsBySlot: embedTargets,
          }
        : !embedsEnabled && model.diagrams.length > 0
          ? {
              placeholderSelector: `[data-diagram="${model.marker}"]`,
              getSlotKey: (ph) => `mermaid:${ph.dataset.index}`,
              targetsBySlot: embedTargets,
            }
          : null;

    const rec = reconcileMarkdownBlocks(
      root,
      frag,
      prev?.fingerprints ?? [],
      nextFingerprints ?? [],
      canReusePrefix,
      portalOpts,
      preserveTableScrollLeft,
    );

    // Prune stale portal nodes no longer present in the document
    for (const key of Array.from(targetMapRef.current.keys())) {
      if (!embedTargets.has(key)) targetMapRef.current.delete(key);
    }

    if (rec.mutated) {
      hydrateImages(root, ctx);
      hydrateNoteLinks(root);
      hydrateFileLinks(root, ctx);
      hydratePaths(root, ctx);
      const existingMathBlocks = root.querySelectorAll('.md-math-wrap').length;
      const mathHydrated = hydrateMath(root, model.marker, model.maths, {
        streaming,
        copiedUntil: copiedUntil.current,
        withCopy: true,
        startBlockIdx: existingMathBlocks,
      });
      if (mathHydrated && model.marker) {
        // Mark hydrated math nodes so a stable streaming session marker never re-hydrates preserved prefix blocks
        for (const el of Array.from(root.querySelectorAll<HTMLElement>(`[data-math="${model.marker}"]`))) {
          el.setAttribute('data-math', 'done');
        }
      }
      needsKatexRef.current = !mathHydrated || (model.maths.length > 0 && !getKatexSync());
      hydrateCopyBlocks(root, copiedUntil.current);
    }

    const katexJustLoaded = prev !== null && prev.katexTick !== katexTick;

    prevRenderRef.current = {
      model,
      fingerprints: nextFingerprints,
      ctx,
      lang,
      streaming,
      katexTick,
      embedsEnabled,
    };

    // Batch pre-paint table fitting across all mounted/updated bubbles (drained before paint by ChatView or microtask)
    if (root.querySelector('.md-table-wrap > .md-table-scroll > table:not([data-yi-widths])')) {
      scheduleFitTables(root, { onlyUnfitted: true });
    }
    if (katexJustLoaded && rec.mutated) {
      root.dispatchEvent(new Event('yi-content-resize', { bubbles: true }));
    }
  }, [model, embedTargets, embedsEnabled, ctx, lang, streaming, katexTick]);

  const renderEmbed = (embed: EmbedSpec) => {
    switch (embed.kind) {
      case 'mermaid':
        return <MermaidBlock source={embed.source} closed={embed.closed} streaming={streaming} />;
      case 'video':
      case 'audio':
        return (
          <ChatMediaCard
            kind={embed.kind}
            sourceKind={embed.sourceKind}
            src={embed.src}
            title={embed.title}
            ctx={ctx}
            disableFullscreen={disableFullscreen}
          />
        );
      case 'html-code':
      case 'svg-code':
        return (
          <ChatSandboxCodeCard
            kind={embed.kind}
            source={embed.source}
            closed={embed.closed}
            streaming={streaming}
            autoPreview={embed.autoPreview}
            embedMode={resolvedEmbedMode}
            previewOpen={openPreviews.has(embed.slotKey)}
            onTogglePreview={(open) => togglePreview(embed.slotKey, open)}
            disableFullscreen={disableFullscreen}
          />
        );
      case 'html-file':
        return (
          <ChatHtmlFileCard
            path={embed.path}
            title={embed.title}
            ctx={ctx}
            disableFullscreen={disableFullscreen}
          />
        );
    }
  };

  return (
    <>
      <div
        ref={ref}
        className="md"
        onClick={(e) => {
          if (!handleBlockActionClick(e, ref.current, copiedUntil.current, timers.current, setExpandedTable)) {
            if (!openNoteLink(e, ctx)) openFileLink(e, ctx);
          }
        }}
        onKeyDown={(e) => {
          if (e.key !== 'Enter' && e.key !== ' ') return;
          if ((e.target as Element | null)?.closest?.('.table-actions button, button.copy-float-btn, .embed-slot-box')) return;
          if (!openNoteLink(e, ctx)) openFileLink(e, ctx);
        }}
        onContextMenu={(e) => {
          openNoteLinkMenu(e, ctx);
        }}
      />
      {embedsEnabled
        ? model.embeds.map((embed) => {
            const target = embedTargets.get(embed.slotKey);
            return target ? createPortal(renderEmbed(embed), target, embed.slotKey) : null;
          })
        : model.diagrams.map((diagram, index) => {
            const key = `mermaid:${index}`;
            const target = embedTargets.get(key);
            return target ? createPortal(<MermaidBlock {...diagram} streaming={streaming} />, target, key) : null;
          })}
      {expandedTable && (
        <TableViewer
          table={expandedTable}
          ctx={ctx}
          onLinkClick={(e) => {
            openNoteLink(e, ctx);
          }}
          onClose={() => setExpandedTable(null)}
        />
      )}
    </>
  );
});
