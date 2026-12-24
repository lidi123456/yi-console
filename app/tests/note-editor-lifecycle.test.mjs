import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const srcDir = path.resolve(__dirname, '../src');
const richEditorSrc = fs.readFileSync(path.join(srcDir, 'components/notes/RichNoteEditor.tsx'), 'utf8');
const appSrc = fs.readFileSync(path.join(srcDir, 'App.tsx'), 'utf8');
const boundarySrc = fs.readFileSync(path.join(srcDir, 'components/ViewErrorBoundary.tsx'), 'utf8');

describe('RichNoteEditor Tiptap v3 + React 19 Suspense lifecycle guards', () => {
  test('useEditor sets immediatelyRender: false to avoid 1ms constructor scheduleDestroy() race', () => {
    const useEditorCall = richEditorSrc.match(/useEditor\(\{[\s\S]*?extensions:\s*\[/);
    assert.ok(useEditorCall, 'expected useEditor({ ... extensions: [...] }) call in RichNoteEditor.tsx');
    assert.match(
      useEditorCall[0],
      /immediatelyRender:\s*false\b/,
      'RichNoteEditor must pass `immediatelyRender: false` to useEditor() so React.lazy/Suspense mounts cannot hit Tiptap 1ms auto-destroy',
    );
  });

  test('external sync and mount effects guard against destroyed Tiptap editor instances', () => {
    assert.match(
      richEditorSrc,
      /const isLiveEditor = \(ed: TiptapEditor \| null\): ed is TiptapEditor => Boolean\(ed && !ed\.isDestroyed\);/,
      'RichNoteEditor should define isLiveEditor() checking !ed.isDestroyed',
    );
    const setContentBlock = richEditorSrc.match(
      /\/\/ Sync external updates[\s\S]*?editor\.commands\.setContent\(/,
    );
    assert.ok(setContentBlock, 'expected external sync useEffect block');
    assert.match(
      setContentBlock[0],
      /if\s*\(!isLiveEditor\(editor\)\)\s*return;/,
      'external sync useEffect must check isLiveEditor(editor) before reading editor.commands',
    );
    // Ensure no unguarded `if (!editor)` or `if (!editor || ...)` remains without checking `editor.isDestroyed`
    const unguarded = richEditorSrc.match(/if\s*\(!editor(?:\s*\)|\s*\|\|\s*(?!editor\.isDestroyed))/g) ?? [];
    assert.equal(
      unguarded.length,
      0,
      `found ${unguarded.length} unguarded \`if (!editor...)\` checks in RichNoteEditor.tsx; use isLiveEditor(editor)`,
    );
  });

  test('setFindQuery queues queries in a dedicated pendingFindRef and replays them on editor mount', () => {
    assert.match(richEditorSrc, /const pendingFindRef = useRef<\{\s*query: NoteFindQuery \| null;/);
    const setFindMethod = richEditorSrc.match(/setFindQuery\([\s\S]*?\n\s{8}\},/);
    assert.ok(setFindMethod, 'expected setFindQuery imperative handle method');
    assert.match(setFindMethod[0], /pendingFindRef\.current = \{ query, opts \};/);
    assert.match(setFindMethod[0], /pendingFindRef\.current = null;/);
    assert.match(setFindMethod[0], /return applyFindQuery\(editor, query, opts\);/);
    const mountEffect = richEditorSrc.match(/if\s*\(pendingFindRef\.current\)\s*\{[\s\S]*?applyFindQuery\(editor, pending\.query, pending\.opts\);/);
    assert.ok(mountEffect, 'expected mount useEffect to replay pendingFindRef via applyFindQuery');
  });

  test('App passes view reference directly to ViewErrorBoundary and boundary normalizes unknown thrown values', () => {
    assert.match(appSrc, /import\s*\{\s*ViewErrorBoundary\s*\}\s*from\s*'\.\/components\/ViewErrorBoundary'/);
    assert.match(
      appSrc,
      /<ViewErrorBoundary\s+resetKey=\{view\}>[\s\S]*?<Suspense\b[\s\S]*?<Main\s*\/>[\s\S]*?<\/Suspense>[\s\S]*?<\/ViewErrorBoundary>/,
    );
    assert.doesNotMatch(appSrc, /resetKey=\{JSON\.stringify\(view\)\}/);
    assert.match(boundarySrc, /resetKey:\s*unknown;/);
    assert.match(boundarySrc, /getDerivedStateFromError\(error:\s*unknown\)/);
    assert.match(boundarySrc, /normalizeBoundaryError\(error\)/);
    assert.match(boundarySrc, /!Object\.is\(prevProps\.resetKey,\s*this\.props\.resetKey\)/);
  });
});
