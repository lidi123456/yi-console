/**
 * In-memory reading position & UI state cache for ChatView and ReviewSidePane across unmount/remount.
 * Pure leaf module with zero React, store, or FilePanel dependencies.
 */

export interface ChatScrollSnapshot {
  stick: boolean;
  scrollTop: number;
  limit: number;
  anchorKey?: string;
  anchorOffset?: number;
}

export interface ReviewPaneUiState {
  viewMode: 'issues' | 'process';
  sevFilter: 'all' | 'high' | 'medium' | 'low';
  showDismissed: boolean;
  issuesScrollTop: number;
}

export interface ScrollRectLike {
  top: number;
  bottom: number;
}

export interface ScrollNodeLike {
  dataset?: { key?: string };
  getAttribute?: (name: string) => string | null;
  getBoundingClientRect(): ScrollRectLike;
}

export interface ScrollContainerLike {
  scrollTop: number;
  scrollHeight: number;
  clientHeight: number;
  getBoundingClientRect(): ScrollRectLike;
  querySelectorAll(selector: string): Iterable<ScrollNodeLike>;
  querySelector?(selector: string): ScrollNodeLike | null;
}

const MAX_CACHE_ENTRIES = 100;
export const MAX_SAVED_CHAT_LIMIT = 600;
export const MAX_STICK_CHAT_LIMIT = 240;

/** Clamp a persisted render limit so `Infinity` or huge jumps never lock full-history DOM mounts across remounts. */
export function sanitizeSavedChatLimit(limit: number, stick: boolean): number {
  const cap = stick ? MAX_STICK_CHAT_LIMIT : MAX_SAVED_CHAT_LIMIT;
  if (!Number.isFinite(limit) || limit <= 0) return cap;
  return Math.min(Math.floor(limit), cap);
}

const chatScrollCache = new Map<string, ChatScrollSnapshot>();
const reviewPaneCache = new Map<string, ReviewPaneUiState>();
const scrollToBottomListeners = new Map<string, Set<() => void>>();

function lruGet<T>(map: Map<string, T>, key: string): T | null {
  const val = map.get(key);
  if (val === undefined) return null;
  map.delete(key);
  map.set(key, val);
  return val;
}

function lruSet<T>(map: Map<string, T>, key: string, value: T): void {
  if (map.has(key)) map.delete(key);
  else if (map.size >= MAX_CACHE_ENTRIES) {
    const oldest = map.keys().next().value;
    if (oldest !== undefined) map.delete(oldest);
  }
  map.set(key, value);
}

function clearByHost<T>(map: Map<string, T>, hostId: string): void {
  const prefix = `${hostId}::`;
  for (const key of [...map.keys()]) {
    if (key.startsWith(prefix)) map.delete(key);
  }
}

export function getChatScrollState(key: string): ChatScrollSnapshot | null {
  return lruGet(chatScrollCache, key);
}

export function setChatScrollState(key: string, state: ChatScrollSnapshot): void {
  lruSet(chatScrollCache, key, {
    ...state,
    limit: sanitizeSavedChatLimit(state.limit, state.stick),
  });
}

export function deleteChatScrollState(key: string): void {
  chatScrollCache.delete(key);
}

/**
 * Subscribe a mounted ChatView to explicit scroll-to-bottom requests (e.g. opening a session from a notification).
 */
export function onChatScrollToBottom(key: string, cb: () => void): () => void {
  let set = scrollToBottomListeners.get(key);
  if (!set) scrollToBottomListeners.set(key, (set = new Set()));
  set.add(cb);
  return () => {
    set!.delete(cb);
    if (set!.size === 0) scrollToBottomListeners.delete(key);
  };
}

/**
 * Clear any saved mid-conversation scroll position for a session and immediately scroll any mounted ChatView to the bottom.
 */
export function requestChatScrollToBottom(key: string): void {
  chatScrollCache.delete(key);
  const set = scrollToBottomListeners.get(key);
  if (set) {
    for (const cb of [...set]) cb();
  }
}

export function clearChatScrollStateForHost(hostId: string): void {
  clearByHost(chatScrollCache, hostId);
}

export function clearAllChatScrollState(): void {
  chatScrollCache.clear();
}

export function getReviewPaneState(key: string): ReviewPaneUiState | null {
  return lruGet(reviewPaneCache, key);
}

export function setReviewPaneState(key: string, patch: Partial<ReviewPaneUiState>): void {
  const prev = lruGet(reviewPaneCache, key) ?? {
    viewMode: 'issues',
    sevFilter: 'all',
    showDismissed: false,
    issuesScrollTop: 0,
  };
  lruSet(reviewPaneCache, key, { ...prev, ...patch });
}

export function deleteReviewPaneState(key: string): void {
  reviewPaneCache.delete(key);
}

export function clearReviewPaneStateForHost(hostId: string): void {
  clearByHost(reviewPaneCache, hostId);
}

export function clearAllReviewPaneState(): void {
  reviewPaneCache.clear();
}

function nodeKey(node: ScrollNodeLike): string | undefined {
  return node.dataset?.key ?? node.getAttribute?.('data-key') ?? undefined;
}

function findAnchorNode(box: ScrollContainerLike, key: string): ScrollNodeLike | null {
  if (typeof box.querySelector === 'function') {
    const esc = typeof CSS !== 'undefined' && typeof CSS.escape === 'function' ? CSS.escape(key) : key.replace(/["\\]/g, '\\$&');
    const hit = box.querySelector(`[data-key="${esc}"]`);
    if (hit) return hit;
  }
  for (const node of box.querySelectorAll('[data-key]')) {
    if (nodeKey(node) === key) return node;
  }
  return null;
}

/** Capture the active reading position and first visible `[data-key]` message anchor. */
export function captureChatScrollSnapshot(
  box: ScrollContainerLike,
  limit: number,
  stick: boolean,
): ChatScrollSnapshot {
  const scrollTop = Math.max(0, box.scrollTop);
  const safeLimit = sanitizeSavedChatLimit(limit, stick);
  if (stick) {
    return { stick: true, scrollTop, limit: safeLimit };
  }
  const boxRect = box.getBoundingClientRect();
  let anchorKey: string | undefined;
  let anchorOffset: number | undefined;
  for (const node of box.querySelectorAll('[data-key]')) {
    const key = nodeKey(node);
    if (!key) continue;
    const nodeRect = node.getBoundingClientRect();
    if (nodeRect.bottom > boxRect.top + 1 && nodeRect.top < boxRect.bottom) {
      anchorKey = key;
      anchorOffset = nodeRect.top - boxRect.top;
      break;
    }
  }
  return {
    stick: false,
    scrollTop,
    limit: safeLimit,
    ...(anchorKey !== undefined ? { anchorKey, anchorOffset } : {}),
  };
}

/** Resolve the target `scrollTop` from a saved snapshot, preferring the visible message anchor if present. */
export function resolveRestoredScrollTop(
  box: ScrollContainerLike,
  saved: ChatScrollSnapshot,
): number {
  const maxScroll = Math.max(0, box.scrollHeight - box.clientHeight);
  if (saved.anchorKey) {
    const target = findAnchorNode(box, saved.anchorKey);
    if (target) {
      const boxRect = box.getBoundingClientRect();
      const nodeRect = target.getBoundingClientRect();
      const raw = box.scrollTop + (nodeRect.top - boxRect.top) - (saved.anchorOffset ?? 0);
      return Math.max(0, Math.min(maxScroll, raw));
    }
  }
  return Math.max(0, Math.min(maxScroll, saved.scrollTop));
}
