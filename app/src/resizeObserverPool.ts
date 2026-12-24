// Module-level singleton ResizeObserver pool backed by WeakMap<Element, () => void>
// so timelines with 100+ Markdown bubbles/tables share a single observer instance and
// cleanly unobserve/disconnect on detach.
// Kept dependency-free so Node unit tests can execute it directly against mocked globals.

const resizeCallbacks = new WeakMap<Element, () => void>();
let sharedResizeObserver: ResizeObserver | null = null;
let sharedResizeCount = 0;

function getSharedResizeObserver(): ResizeObserver | null {
  if (sharedResizeObserver) return sharedResizeObserver;
  if (typeof ResizeObserver === 'undefined') return null;
  sharedResizeObserver = new ResizeObserver((entries) => {
    for (const entry of entries) {
      const cb = resizeCallbacks.get(entry.target);
      if (cb) cb();
    }
  });
  return sharedResizeObserver;
}

/**
 * Subscribe `el` to the shared singleton `ResizeObserver` pool backed by
 * `WeakMap<Element, () => void>` and return an idempotent cleanup function that
 * calls `unobserve(el)` and disconnects the observer once no targets remain.
 */
export function observeTableResize(el: Element, onResize: () => void): () => void {
  const ro = getSharedResizeObserver();
  if (!ro) return () => {};
  const hadExisting = resizeCallbacks.has(el);
  resizeCallbacks.set(el, onResize);
  if (!hadExisting) {
    ro.observe(el);
    sharedResizeCount++;
  }
  let active = true;
  return () => {
    if (!active) return;
    active = false;
    if (resizeCallbacks.get(el) === onResize) {
      resizeCallbacks.delete(el);
      sharedResizeObserver?.unobserve(el);
      sharedResizeCount = Math.max(0, sharedResizeCount - 1);
      if (sharedResizeCount === 0 && sharedResizeObserver) {
        sharedResizeObserver.disconnect();
        sharedResizeObserver = null;
      }
    }
  };
}
