import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  NARROW_SPLIT_OVERLAY_PX,
  clearFilePanelHostStorage,
  clearFilePanelSessionStorage,
  filePanelCwdKey,
  filePanelExpandedKey,
  filePanelFullKey,
  filePanelOpenKey,
  filePanelTabsKey,
  filePanelTreeOpenKey,
  filePanelViewKey,
  filePanelViewedKey,
  legacyStandaloneFilePanelTabsKey,
  normFilePanelDir,
  pruneFilePanelHostStorage,
  readFilePanelExpanded,
  readFilePanelFull,
  readFilePanelTabs,
  readFilePanelViewed,
  resolveInitialPanelFull,
  resolvePanelFullOnOpen,
  writeFilePanelExpanded,
  writeFilePanelFull,
  writeFilePanelTabs,
  writeFilePanelViewed,
} from '../src/filePanelLayout.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcDir = path.resolve(__dirname, '../src');

function createMemoryStorage() {
  const map = new Map();
  return {
    map,
    get length() {
      return map.size;
    },
    key(index) {
      return [...map.keys()][index] ?? null;
    },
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

describe('filePanelLayout per-session tabs, expanded tree, viewed diff, and cleanup isolation', () => {
  test('isolates open tabs, expanded folders, and viewed diffs across sessions sharing the same cwd', () => {
    const storage = createMemoryStorage();
    const keyA = 'local::session-a';
    const keyB = 'local::session-b';
    const winCwd = 'D:\\AIWorkspace';
    const winCwdAlt = 'd:/aiworkspace/';

    assert.equal(normFilePanelDir(winCwd), 'd:/aiworkspace');
    assert.equal(filePanelTabsKey(keyA, winCwd), 'wp-open-local::session-a::d:/aiworkspace');
    assert.equal(filePanelTabsKey(keyA, winCwdAlt), filePanelTabsKey(keyA, winCwd));
    assert.notEqual(filePanelTabsKey(keyA, winCwd), filePanelTabsKey(keyB, winCwd));
    assert.notEqual(filePanelExpandedKey(keyA, winCwd), filePanelExpandedKey(keyB, winCwd));
    assert.notEqual(
      filePanelViewedKey(keyA, winCwd, 'uncommitted'),
      filePanelViewedKey(keyB, winCwd, 'uncommitted'),
    );

    // Legacy polluted shared-by-cwd buckets must NEVER leak into regular sessions
    storage.setItem(
      'wp-open-local/D:\\AIWorkspace',
      JSON.stringify({ tabs: ['D:\\AIWorkspace\\mbc85\\part.prt.1'], current: 'D:\\AIWorkspace\\mbc85\\part.prt.1' }),
    );
    storage.setItem('wp-exp-local/D:\\AIWorkspace', JSON.stringify(['D:\\AIWorkspace\\mbc85']));
    assert.equal(readFilePanelTabs(keyA, winCwd, undefined, storage), null);
    assert.equal(readFilePanelTabs(keyB, winCwd, undefined, storage), null);
    assert.deepEqual(readFilePanelExpanded(keyA, winCwd, storage), []);
    assert.deepEqual(readFilePanelExpanded(keyB, winCwd, storage), []);

    // Session A opens its own files, expands its own folders, and marks Combined Diff viewed
    writeFilePanelTabs(
      keyA,
      winCwd,
      ['D:\\AIWorkspace\\mbc85\\index.html', 'D:\\AIWorkspace\\mbc85\\mbc85_std.prt.1'],
      'D:\\AIWorkspace\\mbc85\\mbc85_std.prt.1',
      undefined,
      storage,
    );
    writeFilePanelExpanded(keyA, winCwd, ['D:\\AIWorkspace\\mbc85'], storage);
    writeFilePanelViewed(keyA, winCwd, 'uncommitted', { 'mbc85/a.txt': 'M:1:0:' }, storage);

    // Session B in the exact same directory remains completely clean and independent
    assert.equal(readFilePanelTabs(keyB, winCwd, undefined, storage), null);
    assert.deepEqual(readFilePanelExpanded(keyB, winCwd, storage), []);
    assert.deepEqual(readFilePanelViewed(keyB, winCwd, 'uncommitted', storage), {});

    // Session B writes its own tabs/folders without disturbing Session A
    writeFilePanelTabs(keyB, winCwdAlt, ['D:\\AIWorkspace\\kC1225\\mesh.py'], 'D:\\AIWorkspace\\kC1225\\mesh.py', undefined, storage);
    writeFilePanelExpanded(keyB, winCwdAlt, ['D:\\AIWorkspace\\kC1225'], storage);
    assert.deepEqual(readFilePanelTabs(keyA, winCwd, undefined, storage), {
      tabs: ['D:\\AIWorkspace\\mbc85\\index.html', 'D:\\AIWorkspace\\mbc85\\mbc85_std.prt.1'],
      current: 'D:\\AIWorkspace\\mbc85\\mbc85_std.prt.1',
    });
    assert.deepEqual(readFilePanelTabs(keyB, winCwd, undefined, storage), {
      tabs: ['D:\\AIWorkspace\\kC1225\\mesh.py'],
      current: 'D:\\AIWorkspace\\kC1225\\mesh.py',
    });
    assert.deepEqual(readFilePanelExpanded(keyA, winCwd, storage), ['D:\\AIWorkspace\\mbc85']);
    assert.deepEqual(readFilePanelExpanded(keyB, winCwd, storage), ['D:\\AIWorkspace\\kC1225']);

    // Clearing tabs / expanded / viewed removes storage keys cleanly instead of leaving empty JSON
    writeFilePanelTabs(keyB, winCwd, [], null, undefined, storage);
    writeFilePanelExpanded(keyB, winCwd, [], storage);
    writeFilePanelViewed(keyA, winCwd, 'uncommitted', {}, storage);
    assert.equal(storage.map.has(filePanelTabsKey(keyB, winCwd)), false);
    assert.equal(storage.map.has(filePanelExpandedKey(keyB, winCwd)), false);
    assert.equal(storage.map.has(filePanelViewedKey(keyA, winCwd, 'uncommitted')), false);
  });

  test('keeps independent state across worktree switches within the same session and migrates standalone Files tabs', () => {
    const storage = createMemoryStorage();
    const key = 'local::files-1';
    const baseCwd = '/repo/main';
    const wtCwd = '/repo/wt-feature';

    // Standalone Files session reads legacy per-session wp-open-s-<host>/<session> ONLY on baseCwd
    const legacyKey = legacyStandaloneFilePanelTabsKey('local', 'files-1');
    storage.setItem(legacyKey, JSON.stringify({ tabs: ['/repo/main/README.md'], current: '/repo/main/README.md' }));
    assert.deepEqual(
      readFilePanelTabs(key, baseCwd, { standalone: true, baseCwd, hostId: 'local', sessionId: 'files-1' }, storage),
      { tabs: ['/repo/main/README.md'], current: '/repo/main/README.md' },
    );
    // Switched worktree does not inherit baseCwd's legacy standalone tabs
    assert.equal(
      readFilePanelTabs(key, wtCwd, { standalone: true, baseCwd, hostId: 'local', sessionId: 'files-1' }, storage),
      null,
    );

    // Writing on baseCwd migrates to new key and removes legacy key; closing all tabs does not resurrect legacy tabs
    writeFilePanelTabs(
      key,
      baseCwd,
      ['/repo/main/README.md', '/repo/main/a.ts'],
      '/repo/main/a.ts',
      { standalone: true, baseCwd, hostId: 'local', sessionId: 'files-1' },
      storage,
    );
    assert.equal(storage.map.has(legacyKey), false);
    writeFilePanelTabs(
      key,
      wtCwd,
      ['/repo/wt-feature/b.ts'],
      '/repo/wt-feature/b.ts',
      { standalone: true, baseCwd, hostId: 'local', sessionId: 'files-1' },
      storage,
    );
    assert.deepEqual(readFilePanelTabs(key, baseCwd, { standalone: true, baseCwd, hostId: 'local', sessionId: 'files-1' }, storage), {
      tabs: ['/repo/main/README.md', '/repo/main/a.ts'],
      current: '/repo/main/a.ts',
    });
    assert.deepEqual(readFilePanelTabs(key, wtCwd, { standalone: true, baseCwd, hostId: 'local', sessionId: 'files-1' }, storage), {
      tabs: ['/repo/wt-feature/b.ts'],
      current: '/repo/wt-feature/b.ts',
    });

    writeFilePanelTabs(key, baseCwd, [], null, { standalone: true, baseCwd, hostId: 'local', sessionId: 'files-1' }, storage);
    assert.equal(
      readFilePanelTabs(key, baseCwd, { standalone: true, baseCwd, hostId: 'local', sessionId: 'files-1' }, storage),
      null,
    );
  });

  test('clearFilePanelSessionStorage and clearFilePanelHostStorage prune only target keys', () => {
    const storage = createMemoryStorage();
    const s1 = 'local::sess';
    const s2 = 'local::sess-2';
    const otherHost = 'remote-1::sess';

    for (const [hostId, sid, sk] of [
      ['local', 'sess', s1],
      ['local', 'sess-2', s2],
      ['remote-1', 'sess', otherHost],
    ]) {
      storage.setItem(filePanelOpenKey(sk), 'true');
      storage.setItem(filePanelFullKey(sk), 'true');
      storage.setItem(filePanelCwdKey(sk), '"/repo/wt"');
      storage.setItem(filePanelTreeOpenKey(sk), 'true');
      storage.setItem(filePanelViewKey(sk), '"changes"');
      storage.setItem(`wp-web-prof-${sk}`, '{"profileId":"p1"}');
      storage.setItem(legacyStandaloneFilePanelTabsKey(hostId, sid), '{"tabs":["/a"],"current":"/a"}');
      writeFilePanelTabs(sk, '/repo/main', ['/repo/main/a.ts'], '/repo/main/a.ts', undefined, storage);
      writeFilePanelTabs(sk, '/repo/wt', ['/repo/wt/b.ts'], '/repo/wt/b.ts', undefined, storage);
      writeFilePanelExpanded(sk, '/repo/main', ['/repo/main/src'], storage);
      writeFilePanelViewed(sk, '/repo/main', 'uncommitted', { 'a.ts': 'M:1:0:' }, storage);
    }

    // Deleting `local::sess` must not touch prefix-similar `local::sess-2` or `remote-1::sess`
    clearFilePanelSessionStorage('local', 'sess', storage);
    assert.equal(storage.map.has(filePanelOpenKey(s1)), false);
    assert.equal(storage.map.has(filePanelFullKey(s1)), false);
    assert.equal(storage.map.has(filePanelCwdKey(s1)), false);
    assert.equal(storage.map.has(filePanelTreeOpenKey(s1)), false);
    assert.equal(storage.map.has(filePanelViewKey(s1)), false);
    assert.equal(storage.map.has(`wp-web-prof-${s1}`), false);
    assert.equal(storage.map.has(legacyStandaloneFilePanelTabsKey('local', 'sess')), false);
    assert.equal(storage.map.has(filePanelTabsKey(s1, '/repo/main')), false);
    assert.equal(storage.map.has(filePanelTabsKey(s1, '/repo/wt')), false);
    assert.equal(storage.map.has(filePanelExpandedKey(s1, '/repo/main')), false);
    assert.equal(storage.map.has(filePanelViewedKey(s1, '/repo/main', 'uncommitted')), false);

    assert.equal(storage.map.has(filePanelTabsKey(s2, '/repo/main')), true);
    assert.equal(storage.map.has(filePanelExpandedKey(s2, '/repo/main')), true);
    assert.equal(storage.map.has(filePanelViewedKey(s2, '/repo/main', 'uncommitted')), true);
    assert.equal(storage.map.has(filePanelTabsKey(otherHost, '/repo/main')), true);

    // Deleting host `local` cleans `local::sess-2` and legacy shared `local/<cwd>` keys while preserving `remote-1::sess`
    storage.setItem('wp-open-local/D:\\AIWorkspace', '{"tabs":["D:\\\\AIWorkspace\\\\a.txt"],"current":"D:\\\\AIWorkspace\\\\a.txt"}');
    storage.setItem('wp-exp-local/D:\\AIWorkspace', '["D:\\\\AIWorkspace\\\\dir"]');
    storage.setItem('wp-open-local-2/D:\\AIWorkspace', '{"tabs":["D:\\\\AIWorkspace\\\\b.txt"],"current":"D:\\\\AIWorkspace\\\\b.txt"}');
    clearFilePanelHostStorage('local', storage);
    assert.equal(storage.map.has(filePanelTabsKey(s2, '/repo/main')), false);
    assert.equal(storage.map.has(filePanelExpandedKey(s2, '/repo/main')), false);
    assert.equal(storage.map.has(filePanelViewedKey(s2, '/repo/main', 'uncommitted')), false);
    assert.equal(storage.map.has(filePanelOpenKey(s2)), false);
    assert.equal(storage.map.has('wp-open-local/D:\\AIWorkspace'), false);
    assert.equal(storage.map.has('wp-exp-local/D:\\AIWorkspace'), false);
    assert.equal(storage.map.has('wp-open-local-2/D:\\AIWorkspace'), true);
    assert.equal(storage.map.has(filePanelTabsKey(otherHost, '/repo/main')), true);
    assert.equal(storage.map.has(filePanelExpandedKey(otherHost, '/repo/main')), true);
    assert.equal(storage.map.has(filePanelViewedKey(otherHost, '/repo/main', 'uncommitted')), true);
  });

  test('pruneFilePanelHostStorage reconciles against live session.list without touching live sessions, global prefs, or other hosts', () => {
    const storage = createMemoryStorage();
    const liveSk = 'local::live-1';
    const deadSk = 'local::dead-1';
    const otherHostSk = 'local-2::dead-1';

    storage.setItem('file-panel-w', '640');
    for (const [hostId, sid, sk] of [
      ['local', 'live-1', liveSk],
      ['local', 'dead-1', deadSk],
      ['local-2', 'dead-1', otherHostSk],
    ]) {
      storage.setItem(filePanelOpenKey(sk), 'true');
      storage.setItem(filePanelFullKey(sk), 'true');
      storage.setItem(filePanelCwdKey(sk), '"/repo/wt"');
      storage.setItem(filePanelTreeOpenKey(sk), 'true');
      storage.setItem(filePanelViewKey(sk), '"changes"');
      storage.setItem(`wp-web-prof-${sk}`, '{"profileId":"p1"}');
      storage.setItem(legacyStandaloneFilePanelTabsKey(hostId, sid), '{"tabs":["/a"],"current":"/a"}');
      writeFilePanelTabs(sk, '/repo/main', ['/repo/main/a.ts'], '/repo/main/a.ts', undefined, storage);
      writeFilePanelExpanded(sk, '/repo/main', ['/repo/main/src'], storage);
      writeFilePanelViewed(sk, '/repo/main', 'uncommitted', { 'a.ts': 'M:1:0:' }, storage);
    }

    pruneFilePanelHostStorage('local', ['live-1'], storage);

    // Dead session keys on `local` are pruned
    assert.equal(storage.map.has(filePanelOpenKey(deadSk)), false);
    assert.equal(storage.map.has(filePanelFullKey(deadSk)), false);
    assert.equal(storage.map.has(filePanelCwdKey(deadSk)), false);
    assert.equal(storage.map.has(filePanelTreeOpenKey(deadSk)), false);
    assert.equal(storage.map.has(filePanelViewKey(deadSk)), false);
    assert.equal(storage.map.has(`wp-web-prof-${deadSk}`), false);
    assert.equal(storage.map.has(legacyStandaloneFilePanelTabsKey('local', 'dead-1')), false);
    assert.equal(storage.map.has(filePanelTabsKey(deadSk, '/repo/main')), false);
    assert.equal(storage.map.has(filePanelExpandedKey(deadSk, '/repo/main')), false);
    assert.equal(storage.map.has(filePanelViewedKey(deadSk, '/repo/main', 'uncommitted')), false);

    // Live session keys, global width pref, and prefix-similar host `local-2` stay intact
    assert.equal(storage.map.get('file-panel-w'), '640');
    assert.equal(storage.map.has(filePanelOpenKey(liveSk)), true);
    assert.equal(storage.map.has(filePanelTabsKey(liveSk, '/repo/main')), true);
    assert.equal(storage.map.has(filePanelExpandedKey(liveSk, '/repo/main')), true);
    assert.equal(storage.map.has(filePanelViewedKey(liveSk, '/repo/main', 'uncommitted')), true);
    assert.equal(storage.map.has(legacyStandaloneFilePanelTabsKey('local', 'live-1')), true);
    assert.equal(storage.map.has(filePanelTabsKey(otherHostSk, '/repo/main')), true);
    assert.equal(storage.map.has(filePanelExpandedKey(otherHostSk, '/repo/main')), true);
    assert.equal(storage.map.has(legacyStandaloneFilePanelTabsKey('local-2', 'dead-1')), true);
  });

  test('FilePanel, useFileTree, CombinedDiffView, Palette, and store cleanup use per-session keys with zero cwd-only leaks', () => {
    const fpSrc = fs.readFileSync(path.join(srcDir, 'components/FilePanel.tsx'), 'utf8');
    const treeSrc = fs.readFileSync(path.join(srcDir, 'components/filepanel/useFileTree.ts'), 'utf8');
    const diffSrc = fs.readFileSync(path.join(srcDir, 'components/filepanel/CombinedDiffView.tsx'), 'utf8');
    const palSrc = fs.readFileSync(path.join(srcDir, 'components/Palette.tsx'), 'utf8');
    const navSrc = fs.readFileSync(path.join(srcDir, 'store/navigation.ts'), 'utf8');
    const hostsSrc = fs.readFileSync(path.join(srcDir, 'store/hosts.ts'), 'utf8');

    assert.match(fpSrc, /filePanelTabsKey\(sessionKey,\s*cwd\)/);
    assert.match(fpSrc, /readFilePanelTabs\(sessionKey,\s*cwd/);
    assert.match(fpSrc, /writeFilePanelTabs\(sessionKey,\s*cwd/);
    assert.match(fpSrc, /storageSessionKey=\{sessionKey\}/);
    assert.match(fpSrc, /clearUntitledForSession/);
    assert.match(fpSrc, /clearUntitledForHost/);
    assert.match(fpSrc, /onHostSessionsSynced\([\s\S]*?pruneUntitledForHost/);
    assert.match(fpSrc, /!hostConnectedRef\.current \|\| \(readErr !== undefined && isDisconnectedOrTimeout\(readErr\)\)/);
    assert.match(fpSrc, /\}, \[root, hostConnected\]\);/);
    assert.equal(fpSrc.includes('wp-open-${hostId}/${cwd}'), false, 'FilePanel must never key tabs by hostId/cwd');

    assert.match(treeSrc, /filePanelExpandedKey\(sessionKey,\s*cwd\)/);
    assert.match(treeSrc, /readFilePanelExpanded\(sessionKey,\s*cwd\)/);
    assert.match(treeSrc, /writeFilePanelExpanded\(sessionKey,\s*cwd/);
    assert.match(treeSrc, /expandedState\.key === expKey && expandedState\.dirty/);
    assert.equal(treeSrc.includes('wp-exp-${hostId}/${cwd}'), false, 'useFileTree must never key expanded dirs by hostId/cwd');

    assert.match(diffSrc, /filePanelViewedKey\(viewedSessionKey,\s*cwd,\s*scopeTag\)/);
    assert.match(diffSrc, /readFilePanelViewed\(viewedSessionKey,\s*cwd,\s*scopeTag\)/);
    assert.match(diffSrc, /writeFilePanelViewed\(viewedSessionKey,\s*cwd,\s*scopeTag/);
    assert.equal(diffSrc.includes('wt-viewed-${hostId}::${cwd}'), false, 'CombinedDiffView must not share Viewed state across sessions');

    assert.match(palSrc, /filePanelCwdKey\(sessionKey\)/);
    assert.match(palSrc, /readFilePanelTabs\(sessionKey,\s*activeCwd/);
    assert.equal(palSrc.includes('wp-open-${view.hostId}/${curSess.cwd}'), false, 'Palette must read per-session FilePanel tabs');

    assert.match(navSrc, /clearFilePanelSessionStorage\(hostId,\s*sid\)/);
    assert.match(hostsSrc, /clearFilePanelHostStorage\(hostId\)/);
    assert.match(hostsSrc, /pruneFilePanelHostStorage\(/);
  });
});
