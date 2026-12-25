import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  NARROW_SPLIT_OVERLAY_PX,
  filePanelFullKey,
  filePanelOpenKey,
  readFilePanelFull,
  resolveInitialPanelFull,
  resolvePanelFullOnOpen,
  writeFilePanelFull,
} from '../src/filePanelLayout.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcDir = path.resolve(__dirname, '../src');

function createMemoryStorage() {
  const map = new Map();
  return {
    map,
    getItem(k) {
      return map.has(k) ? map.get(k) : null;
    },
    setItem(k, v) {
      map.set(k, String(v));
    },
    removeItem(k) {
      map.delete(k);
    },
  };
}

describe('filePanelLayout per-session fullscreen persistence', () => {
  test('persists explicit maximize state per session and removes key on exit', () => {
    const storage = createMemoryStorage();
    const keyA = 'local::session-a';
    const keyB = 'local::session-b';

    assert.equal(NARROW_SPLIT_OVERLAY_PX, 720);
    assert.equal(filePanelOpenKey(keyA), 'file-panel-local::session-a');
    assert.equal(filePanelFullKey(keyA), 'file-panel-full-local::session-a');
    assert.equal(readFilePanelFull(keyA, storage), false);

    // User maximizes session A
    writeFilePanelFull(keyA, true, storage);
    assert.equal(readFilePanelFull(keyA, storage), true);
    assert.equal(readFilePanelFull(keyB, storage), false);

    // Switching to session B and back to session A keeps A maximized and B untouched
    assert.equal(
      resolveInitialPanelFull({
        open: true,
        savedFull: readFilePanelFull(keyB, storage),
        standalone: false,
        narrowOverlay: false,
      }),
      false,
    );
    assert.equal(
      resolveInitialPanelFull({
        open: true,
        savedFull: readFilePanelFull(keyA, storage),
        standalone: false,
        narrowOverlay: false,
      }),
      true,
    );

    // Exiting fullscreen or closing the panel clears the key cleanly
    writeFilePanelFull(keyA, false, storage);
    assert.equal(readFilePanelFull(keyA, storage), false);
    assert.equal(storage.map.has(filePanelFullKey(keyA)), false);
  });

  test('narrow-split auto overlay applies without persisting an explicit maximize preference', () => {
    const storage = createMemoryStorage();
    const key = 'local::session-narrow';

    // Opening on a narrow desktop split enters overlay mode without writing to storage
    assert.equal(
      resolveInitialPanelFull({
        open: true,
        savedFull: readFilePanelFull(key, storage),
        standalone: false,
        narrowOverlay: true,
      }),
      true,
    );
    assert.equal(readFilePanelFull(key, storage), false);

    // Returning later on a wide desktop split restores side-by-side layout
    assert.equal(
      resolveInitialPanelFull({
        open: true,
        savedFull: readFilePanelFull(key, storage),
        standalone: false,
        narrowOverlay: false,
      }),
      false,
    );
  });

  test('OPEN_FILE / OPEN_CHANGES preserve active or saved maximize state and respect closed/standalone panels', () => {
    // Already maximized panel stays maximized when opening a file/note/side-chat tab
    assert.equal(
      resolvePanelFullOnOpen({ wasFull: true, savedFull: true, standalone: false, narrowOverlay: false }),
      true,
    );
    assert.equal(
      resolvePanelFullOnOpen({ wasFull: true, savedFull: false, standalone: false, narrowOverlay: false }),
      true,
    );
    // Returning to a maximized session via child-session/View Changes notification keeps it maximized
    assert.equal(
      resolvePanelFullOnOpen({ wasFull: false, savedFull: true, standalone: false, narrowOverlay: false }),
      true,
    );
    // Previously closed panel opens side-by-side on wide desktop, overlay on narrow desktop
    assert.equal(
      resolvePanelFullOnOpen({ wasFull: false, savedFull: false, standalone: false, narrowOverlay: false }),
      false,
    );
    assert.equal(
      resolvePanelFullOnOpen({ wasFull: false, savedFull: false, standalone: false, narrowOverlay: true }),
      true,
    );
    // Closed panel does not auto-maximize even if a stale savedFull flag existed
    assert.equal(
      resolveInitialPanelFull({ open: false, savedFull: true, standalone: false, narrowOverlay: true }),
      false,
    );
    // Standalone Files / Browser sessions never enter split overlay full mode
    assert.equal(
      resolveInitialPanelFull({ open: true, savedFull: true, standalone: true, narrowOverlay: true }),
      false,
    );
    assert.equal(
      resolvePanelFullOnOpen({ wasFull: true, savedFull: true, standalone: true, narrowOverlay: true }),
      false,
    );
  });

  test('tolerates malformed JSON and throwing storage implementations', () => {
    const badJson = createMemoryStorage();
    badJson.setItem(filePanelFullKey('local::s1'), '{not-json');
    assert.equal(readFilePanelFull('local::s1', badJson), false);

    badJson.setItem(filePanelFullKey('local::s2'), '"true"');
    assert.equal(readFilePanelFull('local::s2', badJson), false);

    const throwingStorage = {
      getItem() {
        throw new Error('blocked');
      },
      setItem() {
        throw new Error('quota');
      },
      removeItem() {
        throw new Error('blocked');
      },
    };
    assert.equal(readFilePanelFull('local::s3', throwingStorage), false);
    assert.doesNotThrow(() => writeFilePanelFull('local::s3', true, throwingStorage));
    assert.doesNotThrow(() => writeFilePanelFull('local::s3', false, throwingStorage));
  });

  test('SessionView wires per-session fullscreen persistence across mount, toggle, scrim, outline pin, and open events', () => {
    const src = fs.readFileSync(path.join(srcDir, 'components/SessionView.tsx'), 'utf8');
    assert.match(src, /resolveInitialPanelFull/);
    assert.match(src, /resolvePanelFullOnOpen/);
    assert.match(src, /readFilePanelFull/);
    assert.match(src, /writeFilePanelFull/);
    assert.match(src, /panel-scrim[^>]*onClick=\{\(\) => setPanelFull\(false\)\}/);
    assert.match(src, /onFullscreen=\{\(\) => setPanelFull\(!full\)\}/);

    // Every path that closes the file panel (including pinning the prompt outline) clears persisted fullscreen state
    const closeHelper = /const closeFilesPanel = \(\) => \{([\s\S]*?)\n  \};/.exec(src);
    assert.ok(closeHelper, 'closeFilesPanel helper must exist in SessionView.tsx');
    assert.match(closeHelper[1], /lsSet\(filesKey,\s*false\)/);
    assert.match(closeHelper[1], /writeFilePanelFull\(key,\s*false\)/);
    assert.match(closeHelper[1], /setFull\(false\)/);

    const togglePinBody = /const togglePinOutline = \(\) => \{([\s\S]*?)\n  \};/.exec(src);
    assert.ok(togglePinBody, 'togglePinOutline must exist in SessionView.tsx');
    assert.match(togglePinBody[1], /closeFilesPanel\(\)/);
    assert.equal(togglePinBody[1].includes('setFull(false)'), false, 'togglePinOutline must not bypass closeFilesPanel()');

    // Manually opening a closed panel (toggleFiles / Cmd+P) clears stale savedFull instead of inheriting it
    const openClosedHelper = /const openClosedFilesPanel = \(\) => \{([\s\S]*?)\n  \};/.exec(src);
    assert.ok(openClosedHelper, 'openClosedFilesPanel helper must exist in SessionView.tsx');
    assert.match(openClosedHelper[1], /writeFilePanelFull\(key,\s*false\)/);
    assert.match(openClosedHelper[1], /savedFull:\s*false/);

    const toggleFilesBody = /const toggleFiles = \(\) => \{([\s\S]*?)\n  \};/.exec(src);
    assert.ok(toggleFilesBody, 'toggleFiles must exist in SessionView.tsx');
    assert.match(toggleFilesBody[1], /closeFilesPanel\(\)/);
    assert.match(toggleFilesBody[1], /openClosedFilesPanel\(\)/);

    const quickOpenEffect = /Lift Cmd\/Ctrl\+P QuickOpen[\s\S]*?useEffect\(\(\) => \{([\s\S]*?)\n  \},\s*\[/.exec(src);
    assert.ok(quickOpenEffect, 'Cmd/Ctrl+P QuickOpen effect must exist in SessionView.tsx');
    assert.match(quickOpenEffect[1], /openClosedFilesPanel\(\)/);
    assert.equal(quickOpenEffect[1].includes('readFilePanelFull'), false, 'Cmd/Ctrl+P from closed state must not read stale savedFull');

    // overlayInitKey effect reads persisted lsGet(filesKey, false) instead of stale React `files` state
    const overlayInitEffect = /const overlayInitKey = useRef\(''\);\s*useEffect\(\(\) => \{([\s\S]*?)\n  \},\s*\[([^\]]*)\]\);/.exec(src);
    assert.ok(overlayInitEffect, 'overlayInitKey effect must exist in SessionView.tsx');
    assert.match(overlayInitEffect[1], /open:\s*lsGet\(filesKey,\s*false\)/);
    assert.match(overlayInitEffect[1], /resolveInitialPanelFull/);
    assert.equal(/\bfiles\b/.test(overlayInitEffect[2]), false, 'overlayInitKey deps must not rely on stale React files state');
  });
});
