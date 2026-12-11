/**
 * Tracks the most recently interacted DOM element so keyboard shortcuts scoped to split panes
 * (`.compare-pane`, `.wp-side-pane`) still know which pane the user is reading even when
 * `document.activeElement` falls back to `document.body` after clicking non-focusable prose.
 */

const SECONDARY_PANE_SEL = '.compare-pane, .wp-side-pane';

let lastInteractedEl: HTMLElement | null = null;
let installed = false;

function ensureInstalled() {
  if (installed || typeof window === 'undefined') return;
  installed = true;
  const record = (e: Event) => {
    const t = e.target;
    if (t instanceof HTMLElement) {
      lastInteractedEl = t;
    }
  };
  window.addEventListener('pointerdown', record, true);
  window.addEventListener('focusin', record, true);
}

/** Return the element that best represents the user's current pane focus. */
export function getActiveFocusElement(eventTarget?: EventTarget | null): HTMLElement | null {
  ensureInstalled();
  const active = document.activeElement;
  if (active instanceof HTMLElement && active !== document.body && active !== document.documentElement) {
    return active;
  }
  if (
    eventTarget instanceof HTMLElement &&
    eventTarget !== document.body &&
    eventTarget !== document.documentElement
  ) {
    return eventTarget;
  }
  if (lastInteractedEl && lastInteractedEl.isConnected && lastInteractedEl.offsetParent !== null) {
    return lastInteractedEl;
  }
  return null;
}

/** Return the enclosing secondary pane (`.compare-pane` or `.wp-side-pane`), or `null` for the main workspace. */
export function getActivePaneOwner(eventTarget?: EventTarget | null): HTMLElement | null {
  const el = getActiveFocusElement(eventTarget);
  return el ? el.closest<HTMLElement>(SECONDARY_PANE_SEL) : null;
}

export function isSecondaryPaneEl(el: HTMLElement | null): HTMLElement | null {
  return el ? el.closest<HTMLElement>(SECONDARY_PANE_SEL) : null;
}

export function initPaneFocusTracking(): void {
  ensureInstalled();
}
