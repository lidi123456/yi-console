import { memo, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { hydrateImages, type ImgCtx } from '../chatImages';
import { hydrateFileLinks, hydratePaths, openFileLink } from '../chatFiles';
import { useLang } from '../i18n';
import { getKatexSync, hydrateMath, loadKatex } from '../math';
import { enhanceTables, fitTables, handleBlockActionClick, makeCopyBtn } from '../tableEnhance';
import { renderDiagramMarkdown } from '../util';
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
    if (pre.closest('.mermaid-block, table') || pre.parentElement?.classList.contains('md-code-wrap')) continue;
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
}: {
  text: string;
  streaming?: boolean;
  ctx?: ImgCtx | null;
}) {
  const [, lang] = useLang();
  const model = useMemo(() => renderDiagramMarkdown(text, { cache: !streaming }), [text, streaming]);
  const ref = useRef<HTMLDivElement>(null);
  const previous = useRef<HTMLElement[]>([]);
  const copiedUntil = useRef<Map<string, number>>(new Map());
  const timers = useRef<Map<string, ReturnType<typeof setTimeout>>>(new Map());
  const [expandedTable, setExpandedTable] = useState<HTMLTableElement | null>(null);
  const [katexTick, setKatexTick] = useState(0);
  const needsKatexRef = useRef(false);
  const targets = useMemo(() => model.diagrams.map((_, index) => previous.current[index] ?? document.createElement('div')), [model]);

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
  }, [model, targets, ctx, lang, streaming, katexTick]);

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
    if (model.diagrams.length > 0) {
      for (const placeholder of frag.querySelectorAll<HTMLElement>(`[data-diagram="${model.marker}"]`)) {
        const target = targets[Number(placeholder.dataset.index)];
        if (target) placeholder.replaceWith(target);
      }
    }
    // Move existing portal targets into the new tree: completed diagrams keep their React state while text streams.
    root.replaceChildren(frag);
    previous.current = targets;
    hydrateImages(root, ctx);
    hydrateFileLinks(root, ctx);
    hydratePaths(root, ctx);
    needsKatexRef.current = !hydrateMath(root, model.marker, model.maths, {
      streaming,
      copiedUntil: copiedUntil.current,
      withCopy: true,
    });
    hydrateCopyBlocks(root, copiedUntil.current);
  }, [model, targets, ctx, lang, streaming, katexTick]);

  // Defer synchronous table width measurements (`getComputedStyle` / `clientWidth`) out of `useLayoutEffect`
  // so mounting many Markdown bubbles in one frame doesn't cause repeated forced layout reflows.
  useEffect(() => {
    const root = ref.current;
    if (!root || !root.querySelector('.md-table-wrap')) return;
    fitTables(root);
  }, [model, targets, ctx, lang, streaming, katexTick]);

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
          if ((e.target as Element | null)?.closest?.('.table-actions button, button.copy-float-btn')) return;
          openFileLink(e, ctx);
        }}
      />
      {model.diagrams.map((diagram, index) =>
        createPortal(<MermaidBlock {...diagram} streaming={streaming} />, targets[index], String(index)),
      )}
      {expandedTable && <TableViewer table={expandedTable} ctx={ctx} onClose={() => setExpandedTable(null)} />}
    </>
  );
});
