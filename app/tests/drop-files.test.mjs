import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  _deliverDropPathsForTest,
  _setDropListenerReadyForTest,
  DRAG_REF,
  hasExternalFiles,
  isOtherSessionUpload,
  matchDroppedEntriesByName,
  planChatDrop,
  planComposerDrop,
  resolveDroppedLocalPaths,
  supportsLocalDropPaths,
} from '../src/dropFiles.ts';

const IMAGE_TYPES = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];

describe('dropFiles helpers', () => {
  test('hasExternalFiles accepts Files and ignores internal DRAG_REF or plain text', () => {
    assert.equal(hasExternalFiles({ types: ['Files'] }), true);
    assert.equal(hasExternalFiles({ types: ['Files', 'text/plain'] }), true);
    assert.equal(hasExternalFiles({ types: [DRAG_REF, 'text/plain'] }), false);
    assert.equal(hasExternalFiles({ types: ['Files', DRAG_REF] }), false);
    assert.equal(hasExternalFiles({ types: ['text/plain'] }), false);
    assert.equal(hasExternalFiles(null), false);
  });

  test('isOtherSessionUpload filters only other sessions temporary upload paths', () => {
    assert.equal(
      isOtherSessionUpload('C:\\Users\\a\\.yi-console\\uploads\\s2\\files\\note.md', 's1'),
      true,
    );
    assert.equal(
      isOtherSessionUpload('/home/u/.yi-console/uploads/s2/files/note.md', 's1'),
      true,
    );
    assert.equal(
      isOtherSessionUpload('/home/u/.yi-console/uploads/s1/files/note.md', 's1'),
      false,
    );
    assert.equal(isOtherSessionUpload('D:\\Downloads\\spec.md', 's1'), false);
  });

  test('matchDroppedEntriesByName requires exact 1-to-1 count and basename matches (including Unicode NFC/NFD and spaces)', () => {
    const entries = [
      { path: '/Users/me/b/report.pdf', isDir: false },
      { path: '/Users/me/a/docs', isDir: true },
      { path: '/Users/me/a/report.pdf', isDir: false },
    ];
    const matched = matchDroppedEntriesByName(
      [{ name: 'docs' }, { name: 'report.pdf' }, { name: 'report.pdf' }],
      entries,
    );
    assert.deepEqual(matched, [
      { path: '/Users/me/a/docs', isDir: true },
      { path: '/Users/me/b/report.pdf', isDir: false },
      { path: '/Users/me/a/report.pdf', isDir: false },
    ]);

    // macOS APFS/HFS+ returns NFD decomposed paths while WebKit File.name is NFC, and spaces are preserved
    const unicodeEntries = [
      { path: '/Users/me/cafe\u0301.txt', isDir: false },
      { path: '/Users/me/か\u3099.md', isDir: false },
      { path: '/Users/me/ leading space .txt', isDir: false },
    ];
    assert.deepEqual(
      matchDroppedEntriesByName(
        [{ name: 'caf\u00e9.txt' }, { name: 'が.md' }, { name: ' leading space .txt' }],
        unicodeEntries,
      ),
      unicodeEntries,
    );

    // Count mismatch or stale entry from earlier drag must return null
    assert.equal(matchDroppedEntriesByName([{ name: 'docs' }], entries), null);
    assert.equal(
      matchDroppedEntriesByName([{ name: 'other.txt' }], [{ path: '/Users/me/a.txt', isDir: false }]),
      null,
    );
    assert.equal(matchDroppedEntriesByName([], []), null);
  });

  test('planComposerDrop keeps chat images inline-only, uses local paths for non-image files and local dirs, and uses paths for terminal images', () => {
    const files = [
      { name: 'shot.png', type: 'image/png' },
      { name: 'readme.md', type: 'text/markdown' },
      { name: 'empty.txt', type: '' },
      { name: 'docs', type: '' },
    ];
    const resolved = [
      { path: 'D:\\tmp\\shot.png', isDir: false },
      { path: 'D:\\tmp\\readme.md', isDir: false },
      { path: 'D:\\tmp\\empty.txt', isDir: false },
      { path: 'D:\\tmp\\docs', isDir: true },
    ];
    const localChatPlan = planComposerDrop(files, {
      isLocalHost: true,
      resolved,
      dirHints: [false, false, false, true],
      imageTypes: IMAGE_TYPES,
      openInPanel: true,
    });
    assert.deepEqual(localChatPlan.localPaths, [
      undefined, // chat image stays inline multimodal attachment
      'D:\\tmp\\readme.md',
      'D:\\tmp\\empty.txt',
      'D:\\tmp\\docs', // local folder inserts @path directly without failing or copying
    ]);
    assert.deepEqual(localChatPlan.dirHints, [false, false, false, true]);
    assert.equal(localChatPlan.shouldOpenInPanel, true);

    const localTermPlan = planComposerDrop(files, {
      isLocalHost: true,
      resolved,
      dirHints: [false, false, false, true],
      imageTypes: IMAGE_TYPES,
      openInPanel: false,
      inlineImages: false,
    });
    assert.deepEqual(localTermPlan.localPaths, [
      'D:\\tmp\\shot.png', // terminal mode has no multimodal images, so use local path instead of copying
      'D:\\tmp\\readme.md',
      'D:\\tmp\\empty.txt',
      'D:\\tmp\\docs',
    ]);

    const remotePlan = planComposerDrop(files, {
      isLocalHost: false,
      resolved,
      dirHints: [false, false, false, true],
      imageTypes: IMAGE_TYPES,
      openInPanel: false,
    });
    assert.deepEqual(remotePlan.localPaths, [undefined, undefined, undefined, undefined]);
    assert.deepEqual(remotePlan.dirHints, [false, false, false, true]);
    assert.equal(remotePlan.shouldOpenInPanel, false);
  });

  test('planChatDrop opens all local files including images and directories directly, and uploads on remote/fallback', () => {
    const files = [
      { name: 'shot.png', type: 'image/png' },
      { name: 'main.rs', type: '' },
      { name: 'src', type: '' },
    ];
    const localResult = planChatDrop(files, {
      isLocalHost: true,
      resolved: [
        { path: 'D:\\tmp\\shot.png', isDir: false },
        { path: 'D:\\tmp\\main.rs', isDir: false },
        { path: 'D:\\tmp\\src', isDir: true },
      ],
      dirHints: [false, false, true],
    });
    assert.deepEqual(localResult, [
      { kind: 'open-local', path: 'D:\\tmp\\shot.png' },
      { kind: 'open-local', path: 'D:\\tmp\\main.rs' },
      { kind: 'open-local', path: 'D:\\tmp\\src' },
    ]);

    const remoteResult = planChatDrop(files, {
      isLocalHost: false,
      resolved: null,
      dirHints: [false, false, true],
    });
    assert.equal(remoteResult[0].kind, 'upload-and-open');
    assert.equal(remoteResult[0].file, files[0]);
    assert.equal(remoteResult[1].kind, 'upload-and-open');
    assert.equal(remoteResult[1].file, files[1]);
    assert.deepEqual(remoteResult[2], { kind: 'error-dir', name: 'src' });

    const browserLocalFallback = planChatDrop(files, {
      isLocalHost: true,
      resolved: null,
      dirHints: [false, false, true],
    });
    assert.equal(browserLocalFallback[0].kind, 'upload-and-open');
    assert.equal(browserLocalFallback[1].kind, 'upload-and-open');
    assert.deepEqual(browserLocalFallback[2], { kind: 'error-dir', name: 'src' });
  });

  test('resolveDroppedLocalPaths sends JSON string to WebView2, works in narrow desktop windows, and handles mixed virtual batches', async () => {
    const prevWindow = globalThis.window;
    const prevNav = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
    const posted = [];
    const realFile = { name: 'a.txt' };
    const virtualFile = { name: 'virtual.txt' };

    try {
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36' },
      });
      globalThis.window = {
        __TAURI_INTERNALS__: {},
        // Simulate narrow desktop window (<= 760px): must NOT disable local path resolution
        matchMedia: () => ({ matches: true }),
        chrome: {
          webview: {
            postMessageWithAdditionalObjects(msg, objs) {
              posted.push({ msg, objs });
              assert.equal(typeof msg, 'string', 'WebView2 drop request must be a JSON string so wry returns S_OK');
              const parsed = JSON.parse(msg);
              if (objs.includes(virtualFile)) {
                throw new TypeError('additional File object is not a file on the disk');
              }
              queueMicrotask(() => {
                _deliverDropPathsForTest({
                  id: parsed.__yiDropPaths,
                  entries: objs.map((f) => ({ path: `D:\\work\\${f.name}`, isDir: false })),
                });
              });
            },
          },
        },
      };
      _setDropListenerReadyForTest(true);

      // Single real disk file resolves synchronously through JSON string bridge
      const single = await resolveDroppedLocalPaths([realFile], { timeoutMs: 200 });
      assert.deepEqual(single, [{ path: 'D:\\work\\a.txt', isDir: false }]);
      assert.equal(posted.length, 1);

      // Mixed batch (real + virtual): batch throws, per-file fallback still resolves real disk file
      const mixed = await resolveDroppedLocalPaths([realFile, virtualFile], { timeoutMs: 200 });
      assert.deepEqual(mixed, [{ path: 'D:\\work\\a.txt', isDir: false }, null]);

      // Mobile OS userAgent must skip local path resolution
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (Linux; Android 14; Pixel 8)' },
      });
      assert.equal(await resolveDroppedLocalPaths([realFile], { timeoutMs: 200 }), null);
    } finally {
      _setDropListenerReadyForTest(false);
      globalThis.window = prevWindow;
      if (prevNav) Object.defineProperty(globalThis, 'navigator', prevNav);
      else delete globalThis.navigator;
    }
  });

  test('supportsLocalDropPaths and resolveDroppedLocalPaths gate properly by desktop platform', async () => {
    const prevWindow = globalThis.window;
    const prevNav = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
    try {
      // Browser (no __TAURI_INTERNALS__): unsupported
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)' },
      });
      globalThis.window = {};
      assert.equal(supportsLocalDropPaths(), false);

      // macOS Tauri desktop: supported
      globalThis.window = { __TAURI_INTERNALS__: {} };
      assert.equal(supportsLocalDropPaths(), true);

      const f1 = { name: 'notes.md' };
      const f2 = { name: 'folder' };
      const resolved = await resolveDroppedLocalPaths([f1, f2], {
        invokeDroppedFiles: async () => [
          { path: '/Users/me/Desktop/folder', isDir: true },
          { path: '/Users/me/Desktop/notes.md', isDir: false },
        ],
      });
      assert.deepEqual(resolved, [
        { path: '/Users/me/Desktop/notes.md', isDir: false },
        { path: '/Users/me/Desktop/folder', isDir: true },
      ]);

      // File picker must not read OS drag pasteboard
      let called = false;
      const picked = await resolveDroppedLocalPaths([f1], {
        fromPicker: true,
        invokeDroppedFiles: async () => {
          called = true;
          return [{ path: '/Users/me/Desktop/notes.md', isDir: false }];
        },
      });
      assert.equal(picked, null);
      assert.equal(called, false);

      // Linux Tauri desktop (no WebView2): unsupported and must not invoke dropped_files
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15' },
      });
      assert.equal(supportsLocalDropPaths(), false);
      const linuxRes = await resolveDroppedLocalPaths([f1], {
        invokeDroppedFiles: async () => {
          called = true;
          return [{ path: '/home/u/notes.md', isDir: false }];
        },
      });
      assert.equal(linuxRes, null);
      assert.equal(called, false);

      // Windows Tauri WebView2: supported
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36' },
      });
      globalThis.window = {
        __TAURI_INTERNALS__: {},
        chrome: { webview: { postMessageWithAdditionalObjects() {} } },
      };
      assert.equal(supportsLocalDropPaths(), true);

      // Mobile OS: unsupported even if __TAURI_INTERNALS__ exists
      Object.defineProperty(globalThis, 'navigator', {
        configurable: true,
        value: { userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)' },
      });
      assert.equal(supportsLocalDropPaths(), false);
    } finally {
      globalThis.window = prevWindow;
      if (prevNav) Object.defineProperty(globalThis, 'navigator', prevNav);
      else delete globalThis.navigator;
    }
  });
});
