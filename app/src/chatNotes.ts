// Note links (`yi-note://...`) in chat replies: util.ts renders Markdown links, backtick spans, and bare URLs
// as href-less `<a class="md-note">` chips; this hydrates inline SVG icons and handles click/keyboard navigation
// (right-pane-first inside a session, full Notes workspace on Ctrl/Cmd+click or outside a session) and context menus.
import type { ImgCtx } from './chatImages';
import {
  buildNoteUrl,
  isHtmlNotePath,
  isNotebookNotePath,
  parseNoteHref,
  type ParsedNoteHref,
} from './chatNoteParse';
import { writeClipboard } from './clipboard';
import { isTouchContextMenu, openMenu, type MenuItem } from './components/Overlay';
import { getT } from './i18n';
import { effectiveNotesSrc } from './notes';
import { noteTabPath } from './noteTabPath';
import { navigate, openFileInPanel, toast } from './store';

const t = getT('notes');
const tx = getT('main');

const SVG_NS = 'http://www.w3.org/2000/svg';

// Crisp 16x16 stroke glyphs matching `chatFiles.ts` sizing (14x14 rendered)
const NOTE_GLYPH: readonly [string, string] = [
  'M4 1.5h5.5L13 5v9.5H4zM9.5 1.5V5H13M6 8.5h5M6 11.2h3.5',
  '#519aba',
];
const NOTEBOOK_GLYPH: readonly [string, string] = [
  'M3.5 2h9a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1V3a1 1 0 0 1 1-1zM5.5 2v12M7.5 5.5h4M7.5 8.5h4M7.5 11.5h2.5',
  '#d97706',
];
const HTML_GLYPH: readonly [string, string] = [
  'M8 14a6 6 0 1 0 0-12 6 6 0 0 0 0 12zM2 8h12M8 2c1.7 1.7 2.5 3.7 2.5 6S9.7 12.3 8 14M8 2C6.3 3.7 5.5 5.7 5.5 8s.8 4.3 2.5 6',
  '#0ea5e9',
];

function createNoteIconSvg(kind: 'markdown' | 'notebook' | 'html'): SVGSVGElement {
  const [d, color] = kind === 'notebook' ? NOTEBOOK_GLYPH : kind === 'html' ? HTML_GLYPH : NOTE_GLYPH;
  const svg = document.createElementNS(SVG_NS, 'svg');
  for (const [k, v] of Object.entries({
    width: '14',
    height: '14',
    viewBox: '0 0 16 16',
    fill: 'none',
    stroke: color,
    'stroke-width': '1.4',
    'stroke-linecap': 'round',
    'stroke-linejoin': 'round',
    'aria-hidden': 'true',
  })) {
    svg.setAttribute(k, v);
  }
  const path = document.createElementNS(SVG_NS, 'path');
  path.setAttribute('d', d);
  svg.append(path);
  return svg;
}

/** Hydrate unprocessed `a.md-note` chips inside `root` with inline SVG icons (notebook for `.ipynb`, html for `.html`, note for `.md`). */
export function hydrateNoteLinks(root: HTMLElement): void {
  for (const el of root.querySelectorAll<HTMLElement>('a.md-note:not([data-done])')) {
    el.dataset.done = '1';
    const rawPath = el.dataset.notePath ?? '';
    const kind: 'markdown' | 'notebook' | 'html' = isNotebookNotePath(rawPath)
      ? 'notebook'
      : isHtmlNotePath(rawPath)
        ? 'html'
        : 'markdown';
    el.dataset.noteKind = kind;
    el.querySelector('.md-note-icon')?.replaceChildren(createNoteIconSvg(kind));
  }
}

function readNoteLinkTarget(el: HTMLElement): ParsedNoteHref | null {
  const vaultId = (el.dataset.noteVault ?? '').trim();
  const path = (el.dataset.notePath ?? '').trim();
  const anchor = (el.dataset.noteAnchor ?? '').trim() || undefined;
  if (!vaultId || !path) return null;
  return parseNoteHref(buildNoteUrl(vaultId, path, anchor));
}

function openNoteOnRight(hostId: string, sessionId: string, target: ParsedNoteHref): void {
  const tabPath = noteTabPath(target.vaultId, target.path);
  const opts = target.anchor ? { noteAnchor: target.anchor } : undefined;
  openFileInPanel(hostId, sessionId, tabPath, opts);
}

function openNoteInWorkspace(target: ParsedNoteHref): void {
  const src = effectiveNotesSrc() || undefined;
  navigate({
    kind: 'notes',
    vaultId: target.vaultId,
    path: target.path,
    src,
    ...(target.anchor ? { anchor: target.anchor } : {}),
  });
}

export interface NoteLinkEventLike {
  target: EventTarget | null;
  metaKey?: boolean;
  ctrlKey?: boolean;
  preventDefault(): void;
  stopPropagation(): void;
}

/**
 * Click / keyboard handler for `a.md-note` chips inside rendered Markdown.
 * Default click inside a session opens a `note:` virtual tab on the right panel;
 * Ctrl/Cmd + click or non-session contexts navigate directly to the Notes workspace.
 * Returns `true` when the event targeted a note link.
 */
export function openNoteLink(e: NoteLinkEventLike, ctx: ImgCtx | null): boolean {
  const node = e.target as Node | null;
  const targetEl = node instanceof Element ? node : node?.parentElement ?? null;
  const el = targetEl?.closest?.<HTMLElement>('a.md-note') ?? null;
  if (!el) return false;
  e.preventDefault();
  e.stopPropagation();
  const target = readNoteLinkTarget(el);
  if (!target) return true;
  if (e.metaKey || e.ctrlKey || !(ctx?.sessionId && ctx?.hostId)) {
    openNoteInWorkspace(target);
  } else {
    openNoteOnRight(ctx.hostId, ctx.sessionId, target);
  }
  return true;
}

export interface NoteContextMenuEventLike {
  target: EventTarget | null;
  clientX: number;
  clientY: number;
  defaultPrevented?: boolean;
  nativeEvent?: MouseEvent;
  preventDefault(): void;
  stopPropagation(): void;
}

/** Right-click context menu for `a.md-note` chips: open on right (in session), open in Notes, or copy `yi-note://` link. */
export function openNoteLinkMenu(e: NoteContextMenuEventLike, ctx: ImgCtx | null): boolean {
  if (e.defaultPrevented) return false;
  const node = e.target as Node | null;
  const targetEl = node instanceof Element ? node : node?.parentElement ?? null;
  const el = targetEl?.closest?.<HTMLElement>('a.md-note') ?? null;
  if (!el) return false;

  const sel = typeof window !== 'undefined' ? (window.getSelection()?.toString() ?? '') : '';
  const native = e.nativeEvent ?? (typeof MouseEvent !== 'undefined' && e instanceof MouseEvent ? e : undefined);
  if (native && isTouchContextMenu(native) && sel.trim() && sel.trim() !== (el.textContent ?? '').trim()) {
    return false;
  }

  const target = readNoteLinkTarget(el);
  if (!target) return false;

  e.preventDefault();
  e.stopPropagation();
  const noteUrl = buildNoteUrl(target.vaultId, target.path, target.anchor);
  const items: (MenuItem | '-')[] = [
    ...(ctx?.sessionId && ctx?.hostId
      ? [
          {
            label: t('openInSplit'),
            icon: 'panelRight',
            run: () => openNoteOnRight(ctx.hostId, ctx.sessionId!, target),
          },
        ]
      : []),
    {
      label: t('openFullNote'),
      icon: 'note',
      run: () => openNoteInWorkspace(target),
    },
    {
      label: tx('copyLink'),
      icon: 'copy',
      run: () => {
        void writeClipboard(noteUrl).then((ok) => {
          if (ok) toast(t('copiedText'));
        });
      },
    },
    ...(sel.trim()
      ? ['-' as const, { label: tx('copy'), icon: 'copy', run: () => void writeClipboard(sel) }]
      : []),
  ];
  openMenu(e, items);
  return true;
}

export const noteLinkMenu = openNoteLinkMenu;
