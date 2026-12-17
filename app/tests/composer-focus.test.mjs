import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  computeCaretInsertion,
  createComposerFocusGuard,
  createImeInsertQueue,
  focusDesktopWindow,
} from '../src/composerFocus.ts';

function createMockEnv() {
  let currentTime = 1000;
  const listeners = new Map();
  const timers = new Map();
  let nextTimerId = 1;
  let nextRafId = 1;
  const rafs = new Map();
  let winFocusCount = 0;
  let docHasFocus = true;
  let activeElement = null;

  const win = {
    addEventListener(type, fn, capture = false) {
      const key = `${type}:${Boolean(capture)}`;
      if (!listeners.has(key)) listeners.set(key, new Set());
      listeners.get(key).add(fn);
    },
    removeEventListener(type, fn, capture = false) {
      const key = `${type}:${Boolean(capture)}`;
      listeners.get(key)?.delete(fn);
      if (listeners.get(key)?.size === 0) listeners.delete(key);
    },
    focus() {
      winFocusCount += 1;
    },
    setTimeout(fn, ms) {
      const id = nextTimerId++;
      timers.set(id, { fn, at: currentTime + Math.max(0, ms) });
      return id;
    },
    clearTimeout(id) {
      timers.delete(id);
    },
    requestAnimationFrame(cb) {
      const id = nextRafId++;
      rafs.set(id, cb);
      return id;
    },
    cancelAnimationFrame(id) {
      rafs.delete(id);
    },
  };

  const doc = {
    get activeElement() {
      return activeElement;
    },
    hasFocus() {
      return docHasFocus;
    },
  };

  const dispatch = (type, event = {}, capture = false) => {
    const key = `${type}:${Boolean(capture)}`;
    for (const fn of [...(listeners.get(key) ?? [])]) {
      fn(event);
    }
  };

  const flushRaf = () => {
    const batch = [...rafs.entries()];
    rafs.clear();
    for (const [, cb] of batch) cb(currentTime);
  };

  const advance = (ms) => {
    currentTime += ms;
    while (true) {
      let due = null;
      for (const [id, t] of timers.entries()) {
        if (t.at <= currentTime && (!due || t.at < due.at)) {
          due = { id, ...t };
        }
      }
      if (!due) break;
      timers.delete(due.id);
      due.fn();
    }
  };

  const makeInput = (initial = '') => {
    const el = {
      tagName: 'TEXTAREA',
      value: initial,
      disabled: false,
      isConnected: true,
      selectionStart: initial.length,
      selectionEnd: initial.length,
      focusCalls: 0,
      focus() {
        el.focusCalls += 1;
        activeElement = el;
      },
      setSelectionRange(a, b) {
        el.selectionStart = a;
        el.selectionEnd = b;
      },
      closest() {
        return null;
      },
    };
    return el;
  };

  const makeEl = (tagName, selectors = []) => ({
    tagName,
    closest(sel) {
      return selectors.some((s) => sel.split(',').map((x) => x.trim()).includes(s)) ? this : null;
    },
  });

  return {
    win,
    doc,
    now: () => currentTime,
    setActive(el) {
      activeElement = el;
    },
    getActive: () => activeElement,
    setHasFocus(v) {
      docHasFocus = v;
    },
    getWinFocusCount: () => winFocusCount,
    listenerCount: () => [...listeners.values()].reduce((acc, s) => acc + s.size, 0),
    timerCount: () => timers.size,
    dispatch,
    flushRaf,
    advance,
    makeInput,
    makeEl,
  };
}

describe('computeCaretInsertion', () => {
  test('pads spaces cleanly and computes next caret for empty, end, middle, and selection ranges', () => {
    assert.deepEqual(computeCaretInsertion('', '@a.txt ', 0, 0), {
      nextText: '@a.txt ',
      caret: 7,
    });
    assert.deepEqual(computeCaretInsertion('hello', '@a.txt ', 5, 5), {
      nextText: 'hello @a.txt ',
      caret: 13,
    });
    assert.deepEqual(computeCaretInsertion('hello ', '@a.txt ', 6, 6), {
      nextText: 'hello @a.txt ',
      caret: 13,
    });
    assert.deepEqual(computeCaretInsertion('hello world', '@a.txt ', 5, 5), {
      nextText: 'hello @a.txt  world',
      caret: 13,
    });
    assert.deepEqual(computeCaretInsertion('hello world', '@a.txt ', 6, 11), {
      nextText: 'hello @a.txt ',
      caret: 13,
    });
    assert.deepEqual(computeCaretInsertion('hello', '@a.txt ', null, null), {
      nextText: 'hello @a.txt ',
      caret: 13,
    });
  });

  test('supports padSpace: false for verbatim plain-text fallback pastes', () => {
    assert.deepEqual(computeCaretInsertion('src/', 'index.ts', 4, 4, { padSpace: false }), {
      nextText: 'src/index.ts',
      caret: 12,
    });
    assert.deepEqual(computeCaretInsertion('""', 'package.json', 1, 1, { padSpace: false }), {
      nextText: '"package.json"',
      caret: 13,
    });
    assert.deepEqual(computeCaretInsertion('src/old.ts', 'new.ts', 4, 10, { padSpace: false }), {
      nextText: 'src/new.ts',
      caret: 10,
    });
  });
});

describe('focusDesktopWindow', () => {
  test('invokes focus_main_window on Tauri desktop, falls back on error, uses window.focus on web, and skips mobile', async () => {
    const prevWindow = globalThis.window;
    const prevNav = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
    try {
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36' },
      });

      // Tauri desktop primary path
      let invokedCmd = null;
      let winFocusCalls = 0;
      globalThis.window = {
        __TAURI_INTERNALS__: {},
        focus() {
          winFocusCalls += 1;
        },
      };
      await focusDesktopWindow({
        invoke: async (cmd) => {
          invokedCmd = cmd;
        },
      });
      assert.equal(invokedCmd, 'focus_main_window');
      assert.equal(winFocusCalls, 0);

      // Tauri desktop fallback path when command rejects
      let fallbackCalls = 0;
      await focusDesktopWindow({
        invoke: async () => {
          throw new Error('command not found');
        },
        fallbackFocus: async () => {
          fallbackCalls += 1;
        },
      });
      assert.equal(fallbackCalls, 1);

      // Browser (yi-web) path
      globalThis.window = {
        focus() {
          winFocusCalls += 1;
        },
      };
      await focusDesktopWindow();
      assert.equal(winFocusCalls, 1);

      // Mobile OS skips desktop focus command
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (Linux; Android 14; Pixel 8)' },
      });
      invokedCmd = null;
      globalThis.window = {
        __TAURI_INTERNALS__: {},
        focus() {
          winFocusCalls += 1;
        },
      };
      await focusDesktopWindow({
        invoke: async (cmd) => {
          invokedCmd = cmd;
        },
      });
      assert.equal(invokedCmd, null);
      assert.equal(winFocusCalls, 1);
    } finally {
      globalThis.window = prevWindow;
      if (prevNav) Object.defineProperty(globalThis, 'navigator', prevNav);
      else delete globalThis.navigator;
    }
  });
});

describe('createComposerFocusGuard', () => {
  test('activates window, focuses textarea immediately and after activation, and retries once if document still unfocused', async () => {
    const env = createMockEnv();
    const ta = env.makeInput('draft');
    env.setHasFocus(false);
    let activateCalls = 0;
    let resolveFirst;
    const guard = createComposerFocusGuard(() => ta, {
      win: env.win,
      doc: env.doc,
      now: env.now,
      activateWindow: () => {
        activateCalls += 1;
        if (activateCalls === 1) {
          return new Promise((r) => {
            resolveFirst = r;
          });
        }
        env.setHasFocus(true);
        return Promise.resolve();
      },
    });

    const intent = guard.beginFocusIntent({ activateWindow: true, windowRetryMs: 80 });
    assert.equal(ta.focusCalls, 1);
    assert.equal(activateCalls, 1);
    assert.equal(intent.isActive(), true);

    // Resolve first activation while OS window still reports unfocused (e.g. OLE DoDragDrop unwinding)
    resolveFirst();
    await Promise.resolve();
    assert.equal(ta.focusCalls, 2);

    // After 80ms retry fires because doc.hasFocus() is still false
    env.advance(80);
    assert.equal(activateCalls, 2);
    await Promise.resolve();
    assert.equal(ta.focusCalls, 3);

    // Window focus arrives with activeElement temporarily cleared to body: guard reclaims focus
    env.setActive(env.makeEl('BODY'));
    env.dispatch('focus', {}, false);
    env.flushRaf();
    assert.equal(env.getActive(), ta);

    guard.dispose();
    assert.equal(env.listenerCount(), 0);
    assert.equal(env.timerCount(), 0);
  });

  test('does not retry window activation when document already has focus', async () => {
    const env = createMockEnv();
    const ta = env.makeInput('');
    env.setHasFocus(true);
    let activateCalls = 0;
    const guard = createComposerFocusGuard(() => ta, {
      win: env.win,
      doc: env.doc,
      now: env.now,
      activateWindow: async () => {
        activateCalls += 1;
      },
    });

    guard.beginFocusIntent({ activateWindow: true, windowRetryMs: 80 });
    await Promise.resolve();
    env.advance(100);
    assert.equal(activateCalls, 1);
    guard.dispose();
  });

  test('reclaims focus stolen by FilePanel PDF/HTML iframe load, but yields when user moves pointer into FilePanel', () => {
    const env = createMockEnv();
    const ta = env.makeInput('');
    const pdfIframe = env.makeEl('IFRAME', ['.file-panel']);
    const guard = createComposerFocusGuard(() => ta, {
      win: env.win,
      doc: env.doc,
      now: env.now,
      activateWindow: async () => {},
    });

    const intent = guard.beginFocusIntent({
      activateWindow: false,
      expectPanelOpen: true,
      dropPoint: { x: 200, y: 600 },
    });
    intent.armPanelGuard(2500);
    assert.equal(env.getActive(), ta);

    // Unsolicited PDF iframe focus theft while pointer is still at composer (reclaimed async after blur stack)
    env.setActive(pdfIframe);
    env.dispatch('blur', {}, false);
    env.advance(0);
    assert.equal(env.getWinFocusCount(), 1);
    assert.equal(env.getActive(), ta);

    // Simulate Chromium PDF plugin re-stealing focus right before the 80ms followup check
    env.setActive(pdfIframe);
    env.advance(80);
    assert.equal(env.getWinFocusCount(), 2);
    assert.equal(env.getActive(), ta);

    // User intentionally moves pointer straight onto the PDF iframe (parent window receives pointerover, not pointermove)
    env.dispatch('pointerover', { clientX: 850, clientY: 300, target: pdfIframe }, true);
    env.setActive(pdfIframe);
    env.dispatch('blur', {}, false);
    env.advance(0);
    assert.equal(env.getActive(), pdfIframe, 'must not yank focus back after user moved pointer onto FilePanel iframe');
    assert.equal(intent.isActive(), false);

    guard.dispose();
  });

  test('yields immediately on explicit pointerdown outside textarea, Tab/Escape/shortcuts, modals, or OS app switch', () => {
    const env = createMockEnv();
    const ta = env.makeInput('');
    const otherBtn = env.makeEl('BUTTON');
    const modalInput = env.makeEl('INPUT', ['.modal']);
    const paletteInput = env.makeEl('INPUT', ['.palette']);
    const ctxMenuItem = env.makeEl('BUTTON', ['.ctx-menu']);
    const guard = createComposerFocusGuard(() => ta, {
      win: env.win,
      doc: env.doc,
      now: env.now,
      activateWindow: async () => {},
    });

    // Clicking inside textarea itself does NOT disarm
    let intent = guard.beginFocusIntent({ activateWindow: false, expectPanelOpen: true });
    env.dispatch('pointerdown', { target: ta }, true);
    assert.equal(intent.isActive(), true);

    // Clicking another element disarms immediately before focusin
    env.dispatch('pointerdown', { target: otherBtn }, true);
    assert.equal(intent.isActive(), false);
    env.setActive(otherBtn);
    env.dispatch('focusin', { target: otherBtn }, true);
    env.flushRaf();
    assert.equal(env.getActive(), otherBtn);

    // Unsolicited focusin (e.g. + button regaining focus right after file picker closes) IS reclaimed
    intent = guard.beginFocusIntent({ activateWindow: false });
    env.setActive(otherBtn);
    env.dispatch('focusin', { target: otherBtn }, true);
    env.flushRaf();
    assert.equal(env.getActive(), ta);

    // Modal / command palette / context menu opening programmatically disarms and keeps overlay focus
    env.setActive(modalInput);
    env.dispatch('focusin', { target: modalInput }, true);
    env.flushRaf();
    assert.equal(env.getActive(), modalInput);
    assert.equal(intent.isActive(), false);

    intent = guard.beginFocusIntent({ activateWindow: false });
    env.setActive(paletteInput);
    env.dispatch('focusin', { target: paletteInput }, true);
    env.flushRaf();
    assert.equal(env.getActive(), paletteInput);
    assert.equal(intent.isActive(), false);

    intent = guard.beginFocusIntent({ activateWindow: false });
    env.setActive(ctxMenuItem);
    env.dispatch('focusin', { target: ctxMenuItem }, true);
    env.flushRaf();
    assert.equal(env.getActive(), ctxMenuItem);
    assert.equal(intent.isActive(), false);

    // Typing / Ctrl+V / Shift+Tab / IME / AltGraph / handled popup Tab in textarea do NOT disarm;
    // unhandled plain Tab / Escape / Ctrl+K / non-Mac Alt+ArrowLeft DO disarm
    intent = guard.beginFocusIntent({ activateWindow: false });
    env.dispatch('keydown', { key: 'a', target: ta, ctrlKey: false, metaKey: false, altKey: false }, false);
    env.dispatch('keydown', { key: 'v', target: ta, ctrlKey: true, metaKey: false, altKey: false }, false);
    env.dispatch('keydown', { key: 'Tab', target: ta, shiftKey: true, ctrlKey: false, metaKey: false, altKey: false }, false);
    env.dispatch('keydown', { key: 'Tab', target: ta, defaultPrevented: true, shiftKey: false, ctrlKey: false, metaKey: false, altKey: false }, false);
    env.dispatch('keydown', { key: 'Escape', target: ta, isComposing: true, keyCode: 229 }, false);
    env.dispatch('keydown', { key: '@', target: ta, ctrlKey: true, altKey: true, metaKey: false }, false);
    env.dispatch('keydown', { key: '€', target: ta, getModifierState: (m) => m === 'AltGraph' }, false);
    assert.equal(intent.isActive(), true);

    // macOS Option word-editing keys in textarea do NOT disarm
    const prevNav = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
    try {
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)' },
      });
      env.dispatch('keydown', { key: 'Backspace', target: ta, altKey: true, ctrlKey: false, metaKey: false }, false);
      env.dispatch('keydown', { key: 'ArrowLeft', target: ta, altKey: true, ctrlKey: false, metaKey: false }, false);
      env.dispatch('keydown', { key: 'é', target: ta, altKey: true, ctrlKey: false, metaKey: false }, false);
      assert.equal(intent.isActive(), true);

      // Non-Mac Alt+ArrowLeft (browser/app back) DOES disarm
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)' },
      });
      env.dispatch('keydown', { key: 'ArrowLeft', target: ta, altKey: true, ctrlKey: false, metaKey: false }, false);
      assert.equal(intent.isActive(), false);
    } finally {
      if (prevNav) Object.defineProperty(globalThis, 'navigator', prevNav);
      else delete globalThis.navigator;
    }

    intent = guard.beginFocusIntent({ activateWindow: false });
    env.dispatch('keydown', { key: 'Tab', target: ta, shiftKey: false, defaultPrevented: false, ctrlKey: false, metaKey: false, altKey: false }, false);
    assert.equal(intent.isActive(), false);

    // Global shortcuts (Ctrl+K / Alt+ArrowLeft) MUST disarm even when an earlier window handler called preventDefault()
    intent = guard.beginFocusIntent({ activateWindow: false });
    env.dispatch('keydown', { key: 'k', target: ta, ctrlKey: true, defaultPrevented: true, metaKey: false, altKey: false }, false);
    assert.equal(intent.isActive(), false);

    // Switching to another OS window (blur while activeElement is textarea, not panel iframe) disarms
    intent = guard.beginFocusIntent({ activateWindow: false, expectPanelOpen: true });
    env.dispatch('blur', {}, false);
    assert.equal(intent.isActive(), false);

    guard.dispose();
  });

  test('supports slow remote uploads finishing after initial guard TTL while respecting later focus moves', () => {
    const env = createMockEnv();
    const ta = env.makeInput('');
    const otherBtn = env.makeEl('BUTTON');
    const pdfIframe = env.makeEl('IFRAME', ['.file-panel']);
    const guard = createComposerFocusGuard(() => ta, {
      win: env.win,
      doc: env.doc,
      now: env.now,
      activateWindow: async () => {},
    });

    const intent = guard.beginFocusIntent({ activateWindow: false, guardMs: 500 });
    // Guard TTL expires while user is still sitting in textarea waiting for a 3s remote upload
    env.advance(600);
    assert.equal(env.listenerCount(), 0, 'listeners must detach once TTL expires');
    assert.equal(intent.isActive(), true, 'intent remains active while textarea still owns focus');

    // Upload finishes at 3s and opens a PDF in FilePanel: armPanelGuard re-attaches protection
    intent.armPanelGuard(2500);
    assert.ok(env.listenerCount() > 0);
    env.setActive(pdfIframe);
    env.dispatch('blur', {}, false);
    env.advance(0);
    assert.equal(env.getActive(), ta);

    // Expire again, then user switches to another OS app (doc.hasFocus() === false even though activeElement === ta)
    env.advance(2600);
    env.setHasFocus(false);
    assert.equal(intent.isActive(), false, 'must treat expired intent as inactive once OS window loses focus');
    assert.equal(guard.armPanelGuardIfFocused(), false);

    // Back in focused OS window: concurrent newer drop supersedes intent1 gen, yet armPanelGuardIfFocused protects PDF open
    env.setHasFocus(true);
    const intent1 = guard.beginFocusIntent({ activateWindow: false, guardMs: 500 });
    const intent2 = guard.beginFocusIntent({ activateWindow: false, guardMs: 500 });
    assert.equal(intent1.isActive(), false);
    assert.equal(intent2.isActive(), true);
    env.advance(600);
    assert.equal(guard.armPanelGuardIfFocused(2500), true);
    env.setActive(pdfIframe);
    env.dispatch('blur', {}, false);
    env.advance(0);
    assert.equal(env.getActive(), ta);

    // Expire again, then user clicks elsewhere while no listeners are attached
    env.advance(2600);
    env.setActive(otherBtn);
    assert.equal(intent2.isActive(), false);
    assert.equal(intent2.restoreFocus(), false);
    assert.equal(guard.armPanelGuardIfFocused(), false);
    assert.equal(env.getActive(), otherBtn);

    guard.dispose();
  });
});

describe('createImeInsertQueue', () => {
  test('defers async insertions during IME composition, handles compositionend-before-blur, and supports synchronous pre-send flush', () => {
    const scheduled = [];
    const queue = createImeInsertQueue((fn) => scheduled.push(fn));
    const applied = [];
    const apply = (text, focus) => applied.push({ text, focus });

    // Not composing: inserts immediately
    queue.enqueueOrRun('@a.txt ', true, apply);
    assert.deepEqual(applied, [{ text: '@a.txt ', focus: true }]);

    // During IME composition: deferred and combined in order
    queue.onCompositionStart();
    assert.equal(queue.isComposing(), true);
    queue.enqueueOrRun('@b.txt ', true, apply);
    queue.enqueueOrRun('@c.txt ', false, apply);
    assert.equal(applied.length, 1);

    // compositionend schedules flush preserving focus=true
    queue.onCompositionEnd(apply);
    assert.equal(queue.isComposing(), false);
    assert.equal(scheduled.length, 1);
    scheduled.shift()();
    assert.deepEqual(applied[1], { text: '@b.txt @c.txt ', focus: true });

    // Browser order when clicking outside while composing: compositionend fires BEFORE blur!
    // The already-scheduled rAF flush MUST NOT steal focus back (focus must be forced false).
    queue.onCompositionStart();
    queue.enqueueOrRun('@outside.txt ', true, apply);
    queue.onCompositionEnd(apply);
    queue.onBlur(apply);
    assert.equal(scheduled.length, 1);
    scheduled.shift()();
    assert.deepEqual(applied[2], { text: '@outside.txt ', focus: false });

    // Synchronous pre-send flush right after compositionend drains once and makes the pending rAF a no-op
    queue.onFocus?.();
    queue.onCompositionStart();
    queue.enqueueOrRun('@fast-send.txt ', true, apply);
    queue.onCompositionEnd(apply);
    const preSend = queue.takePending();
    assert.deepEqual(preSend, { text: '@fast-send.txt ', focus: true });
    scheduled.shift()();
    assert.equal(applied.length, 3, 'scheduled rAF after synchronous pre-send flush must be a no-op');

    // blur mid-composition flushes with focus=false so it never yanks focus back
    queue.onCompositionStart();
    queue.enqueueOrRun('@d.txt ', true, apply);
    queue.onBlur(apply);
    assert.equal(queue.isComposing(), false);
    scheduled.shift()();
    assert.deepEqual(applied[3], { text: '@d.txt ', focus: false });

    // reset clears composing flag and returns pending fragments for session switch persistence
    queue.onCompositionStart();
    queue.enqueueOrRun('@e.txt ', true, apply);
    const leftover = queue.reset();
    assert.equal(queue.isComposing(), false);
    assert.deepEqual(leftover, { text: '@e.txt ', focus: true });
    assert.equal(queue.takePending(), null);
  });
});
