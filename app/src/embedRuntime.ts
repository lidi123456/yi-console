// Shared runtime coordination for chat embeds:
// - Global audio/video playback mutual exclusion (playing a new media pauses all others)
// - Public web media & remote host media session-scoped consent caches
// - Bounded active HTML iframe sandbox pool (max 16 concurrent resident iframes; only off-screen
//   sandboxes beyond the cap are evicted and auto-resume when scrolled back into view)
// - DOMPurify v3 declarative SVG sanitizer preserving CSS/SMIL animations while blocking scripts & external refs
import DOMPurify from 'dompurify';
import { isUnsafeCssStyle, normalizeCssForFilter, SVG_URL_ATTRS } from './cssFilter.ts';

// ---------- Global Media Playback Mutual Exclusion ----------

const activeMediaEls = new Set<HTMLMediaElement>();

export function registerActiveMedia(el: HTMLMediaElement): () => void {
  activeMediaEls.add(el);
  const onPlay = () => {
    for (const other of activeMediaEls) {
      if (other !== el && !other.paused) {
        try {
          other.pause();
        } catch {
          /* ignore */
        }
      }
    }
  };
  el.addEventListener('play', onPlay);
  return () => {
    el.removeEventListener('play', onPlay);
    activeMediaEls.delete(el);
  };
}

// ---------- Click-to-load Consent Caches (aligned with chatImages.ts) ----------

const webMediaAllowed = new Set<string>();
const remoteMediaAllowed = new Set<string>();

export function isWebMediaAllowed(url: string): boolean {
  return webMediaAllowed.has(url);
}

export function allowWebMedia(url: string): void {
  webMediaAllowed.add(url);
}

export function isRemoteMediaAllowed(hostId: string, path: string): boolean {
  return remoteMediaAllowed.has(`${hostId}\n${path}`);
}

export function allowRemoteMedia(hostId: string, path: string): void {
  remoteMediaAllowed.add(`${hostId}\n${path}`);
}

// ---------- Bounded Active Sandbox Pool ----------

const MAX_ACTIVE_SANDBOXES = 16;
const activeSandboxes = new Map<string, { onSuspend: () => void; pinned: boolean; visible: boolean }>();
let sandboxSeq = 0;

export function nextSandboxId(): string {
  return `sb-${++sandboxSeq}`;
}

export function activateSandbox(
  id: string,
  onSuspend: () => void,
  pinned = false,
  initialVisible?: boolean,
): void {
  const prev = activeSandboxes.get(id);
  const visible = initialVisible ?? (prev ? prev.visible : false);
  if (prev) {
    activeSandboxes.delete(id);
    activeSandboxes.set(id, { onSuspend, pinned, visible });
    return;
  }
  activeSandboxes.set(id, { onSuspend, pinned, visible });
  while (activeSandboxes.size > MAX_ACTIVE_SANDBOXES) {
    let victim: string | undefined;
    // Prefer evicting the oldest off-screen non-pinned sandbox first
    for (const [k, v] of activeSandboxes) {
      if (k !== id && !v.pinned && !v.visible) {
        victim = k;
        break;
      }
    }
    if (victim === undefined) {
      for (const [k, v] of activeSandboxes) {
        if (k !== id && !v.pinned) {
          victim = k;
          break;
        }
      }
    }
    if (victim === undefined) break;
    const entry = activeSandboxes.get(victim);
    activeSandboxes.delete(victim);
    entry?.onSuspend();
  }
}

export function setSandboxVisible(id: string, visible: boolean): void {
  const entry = activeSandboxes.get(id);
  if (!entry) return;
  entry.visible = visible;
  if (visible) {
    // Refresh LRU order when scrolled back into view
    activeSandboxes.delete(id);
    activeSandboxes.set(id, entry);
  }
}

export function deactivateSandbox(id: string): void {
  activeSandboxes.delete(id);
}

// ---------- Declarative SVG Sanitizer (DOMPurify v3 + SMIL allowlist) ----------

const SMIL_TAGS = ['animate', 'animateTransform', 'animateMotion', 'set', 'mpath'];
const SMIL_ATTRS = [
  'attributeName',
  'attributeType',
  'begin',
  'dur',
  'end',
  'min',
  'max',
  'restart',
  'repeatCount',
  'repeatDur',
  'fill',
  'calcMode',
  'values',
  'keyTimes',
  'keySplines',
  'from',
  'to',
  'by',
  'additive',
  'accumulate',
  'type',
  'path',
  'keyPoints',
  'rotate',
];

const BLOCKED_ANIMATE_ATTRS = new Set(['href', 'xlink:href', 'src', 'action', 'formaction', 'data']);

const SAFE_SVG_FRAGMENT_URL =
  /url\(\s*(?:#[A-Za-z0-9_.:-]+|'#[A-Za-z0-9_.:-]+'|"#[A-Za-z0-9_.:-]+")\s*\)/gi;

/**
 * Sanitize CSS text inside an SVG `<style>` element using CSS Syntax Level 3 normalization
 * (`cssFilter.ts`) so hex escapes (`\75rl(...)`, `@\69mport`), comment-split loaders,
 * and legacy CSS loaders cannot bypass filtering. Fails closed to an empty string if any
 * unsafe CSS loader remains after stripping `@import` and non-fragment `url(...)` calls.
 */
export function sanitizeSvgStyleCss(css: string): string {
  if (!css || !isUnsafeCssStyle(css)) return css;
  let safe = normalizeCssForFilter(css);
  safe = safe.replace(/@import\b[^;{}]*(?:;|$)/gi, '');
  safe = safe.replace(/url\(\s*([^)]*)\)/gi, (match, inner: string) => {
    const trimmed = inner.trim();
    if (/^(?:#[A-Za-z0-9_.:-]+|'#[A-Za-z0-9_.:-]+'|"#[A-Za-z0-9_.:-]+")$/.test(trimmed)) {
      return match;
    }
    return 'none';
  });
  const residual = safe.replace(SAFE_SVG_FRAGMENT_URL, 'none');
  if (isUnsafeCssStyle(residual)) return '';
  return safe;
}

export function sanitizeSvgElement(el: Element): void {
  if (!el.getAttribute) return;
  const tag = el.tagName.toLowerCase();
  if (tag === 'style') {
    const safeCss = sanitizeSvgStyleCss(el.textContent ?? '');
    if (!safeCss.trim()) {
      el.remove();
      return;
    }
    el.textContent = safeCss;
  }
  if (tag === 'animate' || tag === 'set') {
    const targetAttr = (el.getAttribute('attributeName') ?? '').trim().toLowerCase();
    if (BLOCKED_ANIMATE_ATTRS.has(targetAttr) || targetAttr.startsWith('on')) {
      el.remove();
      return;
    }
  }
  const style = el.getAttribute('style') ?? '';
  if (style && isUnsafeCssStyle(style)) el.removeAttribute('style');
  for (const attr of SVG_URL_ATTRS) {
    const val = el.getAttribute(attr);
    if (val && isUnsafeCssStyle(val)) el.removeAttribute(attr);
  }
  // Allow internal fragment references (`#grad1`) on SVG `<use>`/`<mpath>`? Drop all external `href` / `xlink:href`
  for (const attr of ['href', 'xlink:href']) {
    const val = el.getAttribute(attr);
    if (val != null && !val.trim().startsWith('#')) {
      el.removeAttribute(attr);
    }
  }
}

const svgPurify = typeof window !== 'undefined' ? DOMPurify(window) : null;
svgPurify?.addHook('afterSanitizeAttributes', (node) => {
  sanitizeSvgElement(node as Element);
});

export interface SanitizedSvg {
  svg: string;
  width: number;
  height: number;
}

/** Sanitize a declarative (script-free) SVG while preserving CSS `@keyframes` and SMIL `<animate>` tags. */
export function sanitizeDeclarativeSvg(raw: string): SanitizedSvg | null {
  if (!svgPurify || typeof DOMParser === 'undefined') return null;
  // Strip any external `@import`, remote `url(...)`, or escaped/comment-split CSS loaders inside `<style>` tags
  const preClean = raw.replace(/<style\b([^>]*)>([\s\S]*?)<\/style>/gi, (_whole, attrs: string, css: string) => {
    const safeCss = sanitizeSvgStyleCss(css);
    return safeCss.trim() ? `<style${attrs}>${safeCss}</style>` : '';
  });
  const clean = svgPurify.sanitize(preClean, {
    USE_PROFILES: { svg: true, svgFilters: true },
    ADD_TAGS: [...SMIL_TAGS, 'style'],
    ADD_ATTR: [...SMIL_ATTRS, 'href', 'xlink:href'],
    FORBID_TAGS: ['script', 'foreignObject', 'iframe', 'object', 'embed', 'a', 'audio', 'video'],
  });
  const doc = new DOMParser().parseFromString(clean, 'image/svg+xml');
  const root = doc.documentElement;
  if (!root || root.localName !== 'svg' || doc.querySelector('parsererror')) return null;

  // Re-verify `<style>` textContent after XML/HTML entity and CDATA decoding
  for (const el of Array.from(doc.getElementsByTagName('*'))) {
    if (el.localName.toLowerCase() === 'style') {
      const safeCss = sanitizeSvgStyleCss(el.textContent ?? '');
      if (!safeCss.trim()) {
        el.remove();
      } else if (safeCss !== el.textContent) {
        el.textContent = safeCss;
      }
    }
  }

  root.setAttribute('xmlns', 'http://www.w3.org/2000/svg');
  let width = 0;
  let height = 0;
  const vb = root
    .getAttribute('viewBox')
    ?.trim()
    .split(/[\s,]+/)
    .map(Number);
  if (vb && vb.length === 4 && vb.every(Number.isFinite) && vb[2] > 0 && vb[3] > 0) {
    width = Math.ceil(vb[2]);
    height = Math.ceil(vb[3]);
  } else {
    const wAttr = parseFloat(root.getAttribute('width') ?? '');
    const hAttr = parseFloat(root.getAttribute('height') ?? '');
    if (Number.isFinite(wAttr) && wAttr > 0 && Number.isFinite(hAttr) && hAttr > 0) {
      width = Math.ceil(wAttr);
      height = Math.ceil(hAttr);
    } else {
      width = 480;
      height = 300;
      root.setAttribute('viewBox', `0 0 ${width} ${height}`);
    }
  }
  return {
    svg: new XMLSerializer().serializeToString(root),
    width,
    height,
  };
}
