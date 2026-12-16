import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { hydrateImages, type ImgCtx } from '../chatImages';
import { hydrateFileLinks, hydratePaths, openFileLink } from '../chatFiles';
import type { EmbedSpec } from '../embedMarkdown';
import { useLang } from '../i18n';
import { getKatexSync, hydrateMath, loadKatex } from '../math';
import { enhanceTables, fitTables, handleBlockActionClick, makeCopyBtn } from '../tableEnhance';
import { renderDiagramMarkdown } from '../util';
import { ChatMediaCard } from './ChatMediaCard';
import { ChatHtmlFileCard, ChatSandboxCodeCard } from './ChatSandboxCard';
import { MermaidBlock } from './MermaidBlock';
import { TableViewer } from './TableViewer';

/** Extract fence language label from `<pre><code class="language-xxx">` */
function codeBlockLang(pre: HTMLPreElement): string {
  const cls = pre.querySelector('code')?.className ?? '';
  const m = /\blanguage-([a-z0-9_+#.-]+)\b/i.exec(cls);
  return m ? m[1].toLowerCase() : '';
}

/** Wrap chat code blocks and Markdown tables with floating top-right actions outside `<pre>` / `<table>` so manual selection stays clean */
function hydrateCopyBlocks(root: HTMLElement, copiedUntil: Map<string, number>) {
  const now = Date.now();
  let codeIdx = 0;
  for (const pre of Array.from(root.querySelectorAll<HTMLPreElement>('pre'))) {
    if (pre.closest('.mermaid-block, .embed-slot-box, .md-embed-slot, table') || pre.parentElement?.classList.contains('md-code-wrap')) continue;
    const key = `code:${codeIdx++}`;
    const lang = codeBlockLang(pre);
    const wrap = document.createElement('div');
    wrap.className = lang ? 'md-code-wrap has-lang' : 'md-code-wrap';
    const anchor = document.createElement('div');
    anchor.className = 'copy-float-anchor';
    anchor.append(makeCopyBtn('code', key, (copiedUntil.get(key) ?? 0) > now));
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
  const model = useMemo(
    () => renderDiagramMarkdown(text, { cache: !streaming, embeds: embedsEnabled, streaming }),
    [text, streaming, embedsEnabled],
  );
  const ref = useRef<HTMLDivElement>(null);
  // Stable portal mount targets keyed by `${kind}:${slotIndex}` so mixed embeds & code-preview toggles never shift state
  const targetMapRef = useRef<Map<string, HTMLElement>>(new Map());
  const copiedUntil = useRef<Map<string, number>>(new Map());
  const timers = useRef<Map<string, ReturnType<typeof setTimeout>>>(new Map());
  const [expandedTable, setExpandedTable] = useState<HTMLTableElement | null>(null);
  const [openPreviews, setOpenPreviews] = useState<Set<string>>(() => new Set());
  const [katexTick, setKatexTick] = useState(0);
  const needsKatexRef = useRef(false);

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
    return () => {
      for (const timer of timers.current.values()) clearTimeout(timer);
      timers.current.clear();
    };
  }, []);

  useEffect(() => {
    const root = ref.current;
    if (!root) return;
    let prevW = root.clientWidth;
    let timer = 0;
    const ro = new ResizeObserver(() => {
      const nextW = root.clientWidth;
      if (!nextW || nextW === prevW) return;
      if (!root.querySelector('.md-table-wrap')) {
        prevW = nextW;
        return;
      }
      prevW = nextW;
      clearTimeout(timer);
      // Coalesce panel drag frames so table colgroup widths only recompute once resizing settles
      timer = window.setTimeout(() => fitTables(root), document.body.classList.contains('resizing') ? 90 : 32);
    });
    ro.observe(root);
    return () => {
      clearTimeout(timer);
      ro.disconnect();
    };
  }, []);

  useLayoutEffect(() => {
    const root = ref.current;
    if (!root) return;
    const frag = model.cloneContent();
    if (embedsEnabled && model.embeds.length > 0) {
      for (const placeholder of frag.querySelectorAll<HTMLElement>(`[data-embed="${model.marker}"]`)) {
        const slot = placeholder.dataset.slot;
        const target = slot ? embedTargets.get(slot) : undefined;
        if (target) placeholder.replaceWith(target);
      }
    } else if (!embedsEnabled && model.diagrams.length > 0) {
      for (const placeholder of frag.querySelectorAll<HTMLElement>(`[data-diagram="${model.marker}"]`)) {
        const target = embedTargets.get(`mermaid:${placeholder.dataset.index}`);
        if (target) placeholder.replaceWith(target);
      }
    }
    // Move existing portal targets into the new tree: completed diagrams, playing videos, and running sandboxes keep state across redraws.
    root.replaceChildren(frag);
    // Prune stale portal nodes no longer present in the document
    for (const key of Array.from(targetMapRef.current.keys())) {
      if (!embedTargets.has(key)) targetMapRef.current.delete(key);
    }
    hydrateImages(root, ctx);
    hydrateFileLinks(root, ctx);
    hydratePaths(root, ctx);
    needsKatexRef.current = !hydrateMath(root, model.marker, model.maths, {
      streaming,
      copiedUntil: copiedUntil.current,
      withCopy: true,
    });
    hydrateCopyBlocks(root, copiedUntil.current);
  }, [model, embedTargets, embedsEnabled, ctx, lang, streaming, katexTick]);

  // Defer synchronous table width measurements (`getComputedStyle` / `clientWidth`) out of `useLayoutEffect`
  // so mounting many Markdown bubbles in one frame doesn't cause repeated forced layout reflows.
  useEffect(() => {
    const root = ref.current;
    if (!root || !root.querySelector('.md-table-wrap')) return;
    fitTables(root);
  }, [model, embedTargets, ctx, lang, streaming, katexTick]);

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
            openFileLink(e, ctx);
          }
        }}
        onKeyDown={(e) => {
          if (e.key !== 'Enter' && e.key !== ' ') return;
          if ((e.target as Element | null)?.closest?.('.table-actions button, button.copy-float-btn, .embed-slot-box')) return;
          openFileLink(e, ctx);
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
      {expandedTable && <TableViewer table={expandedTable} ctx={ctx} onClose={() => setExpandedTable(null)} />}
    </>
  );
});
