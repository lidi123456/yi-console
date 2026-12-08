import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  hasTextBuffer,
  isCacheableDiskFile,
  isDirtyOpenFile,
  isDiskBackedTabKey,
  isDiskFileTab,
  isDraftRestorableFile,
  isEditableTextContent,
  isNavigableFileTab,
  isPanelNavTab,
  isReloadableTextDiskTab,
  isWorkspaceFileTab,
  openFileFromFsRead,
} from '../src/fileTabPredicates.ts';
import { getCopiedRef, INSERT_COMPOSER, setCopiedRef, toB64 } from '../src/composerBridge.ts';

const srcRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../src');

function collectTsFiles(dir) {
  const out = [];
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, ent.name);
    if (ent.isDirectory()) out.push(...collectTsFiles(full));
    else if (/\.(ts|tsx)$/.test(ent.name) && !ent.name.endsWith('.d.ts')) out.push(full);
  }
  return out;
}

function resolveRelImport(fromFile, spec) {
  if (!spec.startsWith('.')) return null;
  const base = path.resolve(path.dirname(fromFile), spec);
  const candidates = [
    base,
    `${base}.ts`,
    `${base}.tsx`,
    path.join(base, 'index.ts'),
    path.join(base, 'index.tsx'),
  ];
  for (const c of candidates) {
    if (fs.existsSync(c) && fs.statSync(c).isFile()) return path.relative(srcRoot, c).replace(/\\/g, '/');
  }
  return null;
}

function buildImportGraph() {
  const graph = new Map();
  const importRe = /(?:from\s+|import\s*\(\s*|^\s*import\s+)['"]([^'"]+)['"]/gm;
  for (const file of collectTsFiles(srcRoot)) {
    const rel = path.relative(srcRoot, file).replace(/\\/g, '/');
    const text = fs.readFileSync(file, 'utf8');
    const edges = new Set();
    let m;
    importRe.lastIndex = 0;
    while ((m = importRe.exec(text)) !== null) {
      const target = resolveRelImport(file, m[1]);
      if (target) edges.add(target);
    }
    graph.set(rel, [...edges]);
  }
  return graph;
}

function findPath(graph, start, target, forbidStartSelf = true) {
  const seen = new Set(forbidStartSelf ? [] : [start]);
  const q = [[start]];
  while (q.length) {
    const curPath = q.shift();
    const node = curPath[curPath.length - 1];
    for (const next of graph.get(node) ?? []) {
      if (next === target && !(forbidStartSelf && curPath.length === 1 && start === target)) {
        return [...curPath, next];
      }
      if (!seen.has(next)) {
        seen.add(next);
        q.push([...curPath, next]);
      }
    }
  }
  return null;
}

describe('FilePanel dependency decoupling (#38)', () => {
  test('FilePanel.tsx and filepanel/* have zero circular dependencies and chatFiles / filepanel/* stay decoupled', () => {
    const graph = buildImportGraph();
    assert.ok(graph.has('components/FilePanel.tsx'));
    assert.ok(graph.has('chatFiles.ts'));

    const cycle = findPath(graph, 'components/FilePanel.tsx', 'components/FilePanel.tsx', true);
    assert.equal(cycle, null, `unexpected FilePanel import cycle: ${cycle?.join(' -> ')}`);

    const chatToPanel = findPath(graph, 'chatFiles.ts', 'components/FilePanel.tsx', false);
    assert.equal(chatToPanel, null, `chatFiles.ts must not depend on FilePanel.tsx: ${chatToPanel?.join(' -> ')}`);

    const fpDir = path.join(srcRoot, 'components/filepanel');
    const fpModules = collectTsFiles(fpDir).map((f) => path.relative(srcRoot, f).replace(/\\/g, '/'));
    assert.ok(fpModules.length >= 6, `expected filepanel submodules, got ${fpModules.length}`);
    for (const mod of fpModules) {
      assert.ok(graph.has(mod), `missing module in graph: ${mod}`);
      const modCycle = findPath(graph, mod, mod, true);
      assert.equal(modCycle, null, `unexpected import cycle for ${mod}: ${modCycle?.join(' -> ')}`);
      const backToPanel = findPath(graph, mod, 'components/FilePanel.tsx', false);
      assert.equal(backToPanel, null, `${mod} must not depend on FilePanel.tsx: ${backToPanel?.join(' -> ')}`);
    }
  });

  test('composerBridge exposes explicit copiedRef accessors and base64 conversion', () => {
    assert.equal(typeof INSERT_COMPOSER, 'string');
    setCopiedRef({ plain: 'src/a.ts', ref: '@src/a.ts ' });
    assert.deepEqual(getCopiedRef(), { plain: 'src/a.ts', ref: '@src/a.ts ' });
    setCopiedRef(null);
    assert.equal(getCopiedRef(), null);
    assert.equal(toB64(new TextEncoder().encode('hi').buffer), 'aGk=');
  });
});

describe('fileTabPredicates (#37)', () => {
  test('discriminated OpenFile union variants and helpers classify every tab kind accurately', () => {
    const textClean = openFileFromFsRead(
      { path: '/repo/a.ts', content: 'hi', binary: false, truncated: false, size: 2, modified: 10 },
      1,
    );
    assert.equal(textClean.kind, 'text');
    assert.equal(textClean.draft, 'hi');

    const binaryFile = openFileFromFsRead(
      { path: '/repo/b.bin', content: '', binary: true, truncated: false, size: 8, modified: 11 },
      2,
    );
    assert.equal(binaryFile.kind, 'binary');

    const textDirty = { ...textClean, draft: 'edited', rev: 3 };
    const textTruncated = { ...textClean, truncated: true, rev: 4 };
    const textNotUtf8 = { ...textClean, notUtf8: true, rev: 5 };
    const imageFile = { kind: 'image', path: '/repo/c.png', image: 'data:image/png;base64,AA==', size: 1, modified: 12, rev: 6 };
    const pdfB64 = { kind: 'pdf', path: '/repo/d.pdf', pdf: 'JVBERi0=', size: 5, modified: 13, rev: 7 };
    const pdfUrl = { kind: 'pdf', path: '/repo/e.pdf', pdfSrc: 'ahfs://tok/e.pdf', size: 5, modified: 14, rev: 8 };
    const deletedFile = { kind: 'deleted', path: '/repo/del.ts', rev: 9 };
    const untitledClean = { kind: 'untitled', path: 'untitled:Untitled-1', content: '', draft: '', rev: 10 };
    const untitledDirty = { kind: 'untitled', path: 'untitled:Untitled-1', content: '', draft: 'unsaved', rev: 11 };
    const commitFile = {
      kind: 'commit',
      path: 'git:abc:a.ts',
      commit: { hash: 'abc', rel: 'a.ts', subject: 's', message: 'm', author: 'a', time: 1, status: 'M', diff: '' },
      rev: 12,
    };
    const webTab = { kind: 'web', path: 'web:http://localhost:3000', rev: 13 };
    const reviewTab = { kind: 'review', path: 'review:s1', rev: 14 };
    const sideTab = { kind: 'side', path: 'side:s2', rev: 15 };
    const subagentTab = { kind: 'subagent', path: 'subagent:a90b123', rev: 16 };

    const all = [
      textClean,
      textDirty,
      textTruncated,
      textNotUtf8,
      binaryFile,
      imageFile,
      pdfB64,
      pdfUrl,
      deletedFile,
      untitledClean,
      untitledDirty,
      commitFile,
      webTab,
      reviewTab,
      sideTab,
      subagentTab,
    ];

    assert.deepEqual(
      all.filter(hasTextBuffer).map((f) => f.kind),
      ['text', 'text', 'text', 'text', 'untitled', 'untitled'],
    );
    assert.deepEqual(
      all.filter(isDirtyOpenFile),
      [textDirty, untitledDirty],
    );
    assert.deepEqual(
      all.filter(isCacheableDiskFile).map((f) => f.path),
      ['/repo/a.ts', '/repo/a.ts', '/repo/a.ts', '/repo/b.bin', '/repo/c.png', '/repo/d.pdf', '/repo/e.pdf'],
    );
    assert.deepEqual(
      all.filter(isDraftRestorableFile).map((f) => f.rev),
      [1, 3],
    );
    assert.deepEqual(
      all.filter(isWorkspaceFileTab).map((f) => f.rev),
      [1, 3, 4, 5, 2, 6, 7, 8, 9, 10, 11],
    );
    assert.deepEqual(
      all.filter(isDiskFileTab).map((f) => f.rev),
      [1, 3, 4, 5, 2, 6, 7, 8],
    );
    assert.deepEqual(
      all.filter(isReloadableTextDiskTab).map((f) => f.rev),
      [1, 3, 4, 5, 2],
    );
    assert.deepEqual(
      all.filter(isNavigableFileTab).map((f) => f.rev),
      [1, 3, 4, 5, 2, 6, 7, 8, 9, 10, 11, 12],
    );
    assert.deepEqual(
      all.filter(isPanelNavTab).map((f) => f.rev),
      [1, 3, 4, 5, 2, 6, 7, 8, 9, 10, 11, 12, 14, 15, 16],
    );
    assert.equal(isDiskBackedTabKey('subagent:a90b123'), false);
    assert.equal(isPanelNavTab(null), false);
    assert.equal(isPanelNavTab(undefined), false);
    assert.deepEqual(
      all.filter(isEditableTextContent).map((f) => f.rev),
      [1, 3, 10, 11],
    );
    assert.equal(isDirtyOpenFile(null), false);
    assert.equal(hasTextBuffer(undefined), false);
  });

  test('legacy OpenFileFlags predicates remain compatible', () => {
    assert.equal(isReloadableTextDiskTab({}), true);
    assert.equal(isReloadableTextDiskTab({ side: true }), false);
    assert.equal(isReloadableTextDiskTab({ review: true }), false);
    assert.equal(isReloadableTextDiskTab({ deleted: true }), false);
    assert.equal(isReloadableTextDiskTab({ web: true }), false);
    assert.equal(isReloadableTextDiskTab({ commit: { hash: 'abc' } }), false);
    assert.equal(isReloadableTextDiskTab({ untitled: true }), false);
    assert.equal(isReloadableTextDiskTab({ image: 'data:image/png;base64,' }), false);
    assert.equal(isReloadableTextDiskTab({ pdf: 'JVBERi0=' }), false);
    assert.equal(isReloadableTextDiskTab({ pdfSrc: 'ahfs://tok/doc.pdf' }), false);

    assert.equal(isWorkspaceFileTab({ deleted: true }), true);
    assert.equal(isDiskFileTab({ deleted: true }), false);
    assert.equal(isNavigableFileTab({ commit: { hash: 'abc' } }), true);
    assert.equal(isNavigableFileTab({ side: true }), false);
    assert.equal(isPanelNavTab({ side: true }), true);
    assert.equal(isPanelNavTab({ review: true }), true);
    assert.equal(isPanelNavTab({ web: true }), false);
    assert.equal(isEditableTextContent({}), true);
    assert.equal(isEditableTextContent({ notUtf8: true }), false);
    assert.equal(isEditableTextContent({ truncated: true }), false);
    assert.equal(isEditableTextContent({ binary: true }), false);
    assert.equal(isEditableTextContent({ deleted: true }), false);
  });
});
