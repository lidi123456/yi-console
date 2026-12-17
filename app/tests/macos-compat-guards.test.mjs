import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  altModPrefix,
  fmtShortcut,
  hasNoPrimaryOrCtrlMod,
  isImeComposing,
  isMacPlatform,
  isPrimaryMod,
  primaryModPrefix,
} from '../src/keyboard.ts';
import {
  imageMimeForPath,
  looksLikeFinderFilenamePaste,
  matchClipboardEntriesToPlainNames,
} from '../src/dropFiles.ts';
import { createSteppedWheelAccumulator, wheelDeltaPx, wheelZoomMultiplier } from '../src/wheelZoom.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_ROOT = path.resolve(__dirname, '..');
const SRC_ROOT = path.join(APP_ROOT, 'src');

function walkFiles(dir, exts, out = []) {
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, ent.name);
    if (ent.isDirectory()) walkFiles(full, exts, out);
    else if (exts.some((ext) => ent.name.endsWith(ext))) out.push(full);
  }
  return out;
}

describe('macOS compatibility static guards', () => {
  test('tauri.macos.conf.json preserves dragDropEnabled: false and center: true', () => {
    const raw = fs.readFileSync(path.join(APP_ROOT, 'src-tauri', 'tauri.macos.conf.json'), 'utf8');
    const cfg = JSON.parse(raw);
    const win = cfg?.app?.windows?.[0];
    assert.ok(win, 'tauri.macos.conf.json must define app.windows[0]');
    assert.equal(win.dragDropEnabled, false, 'dragDropEnabled must be false so HTML5 drag-drop and dropfiles.rs work on macOS');
    assert.equal(win.center, true, 'center must be true on macOS');
  });

  test('app/src contains zero regex lookbehinds (macOS 13.0-13.3 WKWebView compat)', () => {
    const files = walkFiles(SRC_ROOT, ['.ts', '.tsx']);
    const hits = [];
    for (const f of files) {
      const text = fs.readFileSync(f, 'utf8');
      const lines = text.split(/\r?\n/);
      lines.forEach((line, idx) => {
        // Ignore single-line comments describing the restriction
        const trimmed = line.trim();
        if (trimmed.startsWith('//') || trimmed.startsWith('*')) return;
        if (/\(\?<[=!]/.test(line)) {
          hits.push(`${path.relative(APP_ROOT, f)}:${idx + 1}: ${trimmed}`);
        }
      });
    }
    assert.deepEqual(hits, [], `Regex lookbehind breaks macOS 13.0-13.3 WKWebView:\n${hits.join('\n')}`);
  });

  test('direct navigator.clipboard usage is centralized in clipboard.ts and ImageMenu.ts browser fallback', () => {
    const files = walkFiles(SRC_ROOT, ['.ts', '.tsx']);
    const allowed = new Set([
      path.join('src', 'clipboard.ts'),
      path.join('src', 'components', 'ImageMenu.ts'),
    ]);
    const hits = [];
    for (const f of files) {
      const rel = path.relative(APP_ROOT, f);
      if (allowed.has(rel)) continue;
      const text = fs.readFileSync(f, 'utf8');
      if (text.includes('navigator.clipboard')) {
        hits.push(rel);
      }
    }
    assert.deepEqual(hits, [], `Use clipboard.ts helpers instead of direct navigator.clipboard:\n${hits.join('\n')}`);
  });

  test('components do not check bare isComposing without keyCode === 229 or isImeComposing()', () => {
    const files = walkFiles(path.join(SRC_ROOT, 'components'), ['.ts', '.tsx']);
    const hits = [];
    for (const f of files) {
      const lines = fs.readFileSync(f, 'utf8').split(/\r?\n/);
      lines.forEach((line, idx) => {
        if (!line.includes('isComposing')) return;
        if (line.includes('229') || line.includes('isImeComposing')) return;
        const trimmed = line.trim();
        if (trimmed.startsWith('//') || trimmed.startsWith('*')) return;
        hits.push(`${path.relative(APP_ROOT, f)}:${idx + 1}: ${trimmed}`);
      });
    }
    assert.deepEqual(hits, [], `Use isImeComposing(e) so macOS WKWebView keyCode === 229 is covered:\n${hits.join('\n')}`);
  });

  test('main.tsx guards stray file drops from navigating the WebView to file://', () => {
    const src = fs.readFileSync(path.join(SRC_ROOT, 'main.tsx'), 'utf8');
    assert.match(src, /addEventListener\(['"]dragover['"],\s*guardFileDrop\)/);
    assert.match(src, /addEventListener\(['"]drop['"],\s*guardFileDrop\)/);
  });

  test('components do not check bare isMac ? e.metaKey : e.ctrlKey (breaks Ctrl+Cmd+* like macOS fullscreen)', () => {
    const files = walkFiles(path.join(SRC_ROOT, 'components'), ['.ts', '.tsx']);
    const hits = [];
    for (const f of files) {
      const lines = fs.readFileSync(f, 'utf8').split(/\r?\n/);
      lines.forEach((line, idx) => {
        if (!/e\.metaKey\s*:\s*e\.ctrlKey|e\.ctrlKey\s*:\s*e\.metaKey/.test(line)) return;
        hits.push(`${path.relative(APP_ROOT, f)}:${idx + 1}: ${line.trim()}`);
      });
    }
    assert.deepEqual(hits, [], `Use isPrimaryMod(e) so macOS Ctrl+Cmd+* shortcuts (e.g. Ctrl+Cmd+F fullscreen) are not hijacked:\n${hits.join('\n')}`);
  });

  test('Safari WebKit flex-column button cards explicitly stretch children instead of shrinking to min-content', () => {
    const ss = fs.readFileSync(path.join(SRC_ROOT, 'styles', 'settings-space.css'), 'utf8');
    assert.match(ss, /\.ss-theme-opt\s*\{[^}]*align-items:\s*stretch;/s);
    assert.match(ss, /\.ss-theme-pv\s*\{[^}]*width:\s*100%;/s);
    assert.match(ss, /\.ss-search-hit\s*\{[^}]*align-items:\s*stretch;/s);
    const base = fs.readFileSync(path.join(SRC_ROOT, 'styles', 'base.css'), 'utf8');
    assert.match(base, /select\s*\{[^}]*-webkit-appearance:\s*none;/s);
    assert.match(base, /button:focus:not\(:focus-visible\)\s*\{[^}]*outline:\s*none;/s);
  });
});

describe('keyboard & Finder paste helpers', () => {
  test('isMacPlatform detects macOS platform and userAgent', () => {
    assert.equal(isMacPlatform({ platform: 'MacIntel', userAgent: '' }), true);
    assert.equal(isMacPlatform({ platform: '', userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)' }), true);
    assert.equal(isMacPlatform({ platform: 'Win32', userAgent: 'Windows NT 10.0' }), false);
    assert.equal(isMacPlatform({ platform: 'Linux x86_64', userAgent: 'X11; Linux x86_64' }), false);
  });

  test('isImeComposing catches both isComposing and macOS WKWebView keyCode 229', () => {
    assert.equal(isImeComposing({ isComposing: true, keyCode: 13 }), true);
    assert.equal(isImeComposing({ isComposing: false, keyCode: 229 }), true);
    assert.equal(isImeComposing({ nativeEvent: { isComposing: true, keyCode: 13 } }), true);
    assert.equal(isImeComposing({ nativeEvent: { isComposing: false, keyCode: 229 } }), true);
    assert.equal(isImeComposing({ isComposing: false, keyCode: 13 }), false);
    assert.equal(isImeComposing(null), false);
  });

  test('isPrimaryMod separates Cmd on macOS from Ctrl on Windows', () => {
    assert.equal(isPrimaryMod({ metaKey: true, ctrlKey: false }, true), true);
    assert.equal(isPrimaryMod({ metaKey: false, ctrlKey: true }, true), false);
    assert.equal(isPrimaryMod({ metaKey: true, ctrlKey: true }, true), false);

    assert.equal(isPrimaryMod({ metaKey: false, ctrlKey: true }, false), true);
    assert.equal(isPrimaryMod({ metaKey: true, ctrlKey: false }, false), false);
    assert.equal(isPrimaryMod({ metaKey: true, ctrlKey: true }, false), false);

    assert.equal(hasNoPrimaryOrCtrlMod({ ctrlKey: false, metaKey: false }), true);
    assert.equal(hasNoPrimaryOrCtrlMod({ ctrlKey: true, metaKey: false }), false);
    assert.equal(primaryModPrefix(true), '⌘');
    assert.equal(primaryModPrefix(false), 'Ctrl+');
    assert.equal(altModPrefix(true), '⌥');
    assert.equal(altModPrefix(false), 'Alt+');
    assert.equal(fmtShortcut('K', { mod: true, mac: true }), '⌘K');
    assert.equal(fmtShortcut('K', { mod: true, mac: false }), 'Ctrl+K');
    assert.equal(fmtShortcut('Enter', { mod: true, alt: true, mac: true }), '⌥⌘Enter');
    assert.equal(fmtShortcut('Enter', { mod: true, alt: true, mac: false }), 'Alt+Ctrl+Enter');
  });

  test('imageMimeForPath classifies supported inline image extensions', () => {
    assert.equal(imageMimeForPath('/Users/me/shot.PNG'), 'image/png');
    assert.equal(imageMimeForPath('/Users/me/photo.jpeg'), 'image/jpeg');
    assert.equal(imageMimeForPath('/Users/me/anim.webp'), 'image/webp');
    assert.equal(imageMimeForPath('/Users/me/spec.pdf'), null);
    assert.equal(imageMimeForPath('/Users/me/.png'), null);
  });

  test('Finder filename paste heuristic and NFC matching', () => {
    assert.equal(looksLikeFinderFilenamePaste('report.pdf'), true);
    assert.equal(looksLikeFinderFilenamePaste('a.pdf\nb.docx'), true);
    assert.equal(looksLikeFinderFilenamePaste('hello world'), false);
    assert.equal(looksLikeFinderFilenamePaste('https://example.com/a.pdf'), false);
    assert.equal(looksLikeFinderFilenamePaste('/Users/me/a.pdf'), false);

    const matched = matchClipboardEntriesToPlainNames('caf\u00e9.pdf\nnotes.md', [
      { path: '/Users/me/notes.md', isDir: false },
      { path: '/Users/me/cafe\u0301.pdf', isDir: false },
    ]);
    assert.deepEqual(matched, [
      { path: '/Users/me/cafe\u0301.pdf', isDir: false },
      { path: '/Users/me/notes.md', isDir: false },
    ]);
    assert.equal(matchClipboardEntriesToPlainNames('other.pdf', [{ path: '/Users/me/notes.md', isDir: false }]), null);
  });

  test('wheelZoomMultiplier damps macOS trackpad inertia and pinch while matching mouse wheel feel', () => {
    assert.equal(wheelDeltaPx({ deltaY: 3, deltaMode: 1 }), 120);
    assert.equal(wheelZoomMultiplier({ deltaY: 0 }), 1);

    // Classic mouse wheel notch (-100px) zooms in ~1.15x
    const mouseIn = wheelZoomMultiplier({ deltaY: -100, deltaMode: 0, ctrlKey: false });
    assert.ok(mouseIn > 1.1 && mouseIn < 1.2, `expected ~1.15, got ${mouseIn}`);

    // Small macOS trackpad inertia tick (-3px) barely nudges scale instead of jumping 1.15x
    const trackpadTick = wheelZoomMultiplier({ deltaY: -3, deltaMode: 0, ctrlKey: false });
    assert.ok(trackpadTick > 1.0 && trackpadTick < 1.02, `expected gentle nudge, got ${trackpadTick}`);

    // Trackpad pinch (ctrlKey: true, deltaY: -4) zooms smoothly
    const pinchTick = wheelZoomMultiplier({ deltaY: -4, deltaMode: 0, ctrlKey: true });
    assert.ok(pinchTick > 1.02 && pinchTick < 1.08, `expected smooth pinch, got ${pinchTick}`);
  });

  test('createSteppedWheelAccumulator prevents single macOS trackpad pinch from jumping multiple levels', () => {
    const acc = createSteppedWheelAccumulator(55, 260);
    // Tiny pinch ticks accumulate before emitting 1 step
    assert.equal(acc.push({ deltaY: -4, ctrlKey: true }, 100), 0);
    assert.equal(acc.push({ deltaY: -4, ctrlKey: true }, 116), 0);
    assert.equal(acc.push({ deltaY: -4, ctrlKey: true }, 132), 0);
    assert.equal(acc.push({ deltaY: -4, ctrlKey: true }, 148), 0);
    assert.equal(acc.push({ deltaY: -4, ctrlKey: true }, 164), 0);
    assert.equal(acc.push({ deltaY: -4, ctrlKey: true }, 180), 1);
    // Next tick starts fresh from 0
    assert.equal(acc.push({ deltaY: -4, ctrlKey: true }, 196), 0);
    // Discrete mouse wheel notch (-100) steps immediately
    assert.equal(acc.push({ deltaY: -100, ctrlKey: true }, 500), 1);
    // Reversing direction clears prior momentum
    assert.equal(acc.push({ deltaY: -15, ctrlKey: true }, 600), 0);
    assert.equal(acc.push({ deltaY: 15, ctrlKey: true }, 616), 0);
  });
});
