import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const APP_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SRC_ROOT = path.join(APP_ROOT, 'src');

const readApp = (rel) => fs.readFileSync(path.join(APP_ROOT, rel), 'utf8');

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
    if (fs.existsSync(c) && fs.statSync(c).isFile()) {
      return path.relative(SRC_ROOT, c).replace(/\\/g, '/');
    }
  }
  return null;
}

function stripComments(text) {
  return text.replace(/\/\*[\s\S]*?\*\//g, '').replace(/\/\/[^\n]*/g, '');
}

/** Parse static value imports, dynamic imports, and static bare package specifiers from a TS/TSX file. */
function parseModuleDeps(filePath) {
  const clean = stripComments(fs.readFileSync(filePath, 'utf8'));
  const staticRel = new Set();
  const dynamicRel = new Set();
  const staticPkgs = new Set();

  const stmtRe = /^\s*(?:import|export)\s+([\s\S]*?);/gm;
  let m;
  while ((m = stmtRe.exec(clean)) !== null) {
    const body = m[1].trim();
    if (/^type(?:\s|\{)/.test(body)) continue;
    const fromMatch = /from\s+['"]([^'"]+)['"]$/.exec(body);
    let spec = null;
    if (fromMatch) {
      spec = fromMatch[1];
      const beforeFrom = body.slice(0, fromMatch.index).trim();
      if (beforeFrom.startsWith('{') && beforeFrom.endsWith('}')) {
        const items = beforeFrom
          .slice(1, -1)
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean);
        if (items.length > 0 && items.every((item) => /^type\s+/.test(item))) {
          continue;
        }
      }
    } else {
      const sideEffectMatch = /^['"]([^'"]+)['"]$/.exec(body);
      if (sideEffectMatch) spec = sideEffectMatch[1];
    }
    if (!spec) continue;
    if (spec.startsWith('.')) {
      const target = resolveRelImport(filePath, spec);
      if (target) staticRel.add(target);
    } else {
      staticPkgs.add(spec);
    }
  }

  const dynRe = /import\s*\(\s*['"]([^'"]+)['"]\s*\)/g;
  while ((m = dynRe.exec(clean)) !== null) {
    const spec = m[1];
    if (spec.startsWith('.')) {
      const target = resolveRelImport(filePath, spec);
      if (target) dynamicRel.add(target);
    }
  }

  return {
    staticRel: [...staticRel],
    dynamicRel: [...dynamicRel],
    staticPkgs: [...staticPkgs],
  };
}

function buildStaticGraph() {
  const staticGraph = new Map();
  const dynamicGraph = new Map();
  const pkgMap = new Map();
  for (const file of collectTsFiles(SRC_ROOT)) {
    const rel = path.relative(SRC_ROOT, file).replace(/\\/g, '/');
    const deps = parseModuleDeps(file);
    staticGraph.set(rel, deps.staticRel);
    dynamicGraph.set(rel, deps.dynamicRel);
    pkgMap.set(rel, deps.staticPkgs);
  }
  return { staticGraph, dynamicGraph, pkgMap };
}

function collectReachable(graph, start) {
  const seen = new Set([start]);
  const stack = [start];
  while (stack.length > 0) {
    const cur = stack.pop();
    for (const next of graph.get(cur) ?? []) {
      if (!seen.has(next)) {
        seen.add(next);
        stack.push(next);
      }
    }
  }
  return seen;
}

function assertLazyNamedImport(src, name, specifier) {
  const escapedSpec = specifier.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const lazyRe = new RegExp(
    `const\\s+${name}\\s*=\\s*lazy\\(\\s*\\(\\)\\s*=>\\s*import\\(['"]${escapedSpec}['"]\\)\\.then\\(\\([a-zA-Z_$][\\w$]*\\)\\s*=>\\s*\\(\\{\\s*default:\\s*[a-zA-Z_$][\\w$]*\\.${name}\\s*\\}\\)\\)`,
  );
  assert.match(src, lazyRe, `expected ${name} to be lazy-loaded from ${specifier}`);

  // Ensure no eager value import of the same specifier remains (type-only imports are allowed)
  const clean = stripComments(src);
  const staticRe = new RegExp(`^\\s*import\\s+([^;]+?)\\s+from\\s+['"]${escapedSpec}['"]`, 'gm');
  let m;
  while ((m = staticRe.exec(clean)) !== null) {
    const clause = m[1].trim();
    if (/^type\s+/.test(clause)) continue;
    if (clause.startsWith('{') && clause.endsWith('}')) {
      const items = clause
        .slice(1, -1)
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean);
      const hasEagerComponent = items.some((item) => !/^type\s+/.test(item) && new RegExp(`\\b${name}\\b`).test(item));
      assert.equal(hasEagerComponent, false, `${name} must not have an eager value import from ${specifier}`);
    } else {
      assert.fail(`unexpected eager import "${clause}" from ${specifier}`);
    }
  }
}

describe('bundle route and heavy feature code splitting', () => {
  test('App.tsx lazy-loads independent heavy routes and on-demand modal hosts inside Suspense', () => {
    const appSrc = readApp('src/App.tsx');
    assert.match(appSrc, /import\s*\{[^}]*\bSuspense\b[^}]*\blazy\b[^}]*\}\s*from\s*['"]react['"]/);
    assert.match(appSrc, /<Suspense\b/);

    const lazyTargets = [
      ['SessionView', './components/SessionView'],
      ['SettingsSpace', './components/settings/SettingsSpace'],
      ['HistoryView', './components/HistoryView'],
      ['NotesView', './components/notes/NotesView'],
      ['BotView', './components/BotView'],
      ['ConnectorsView', './components/ConnectorsView'],
      ['SearchView', './components/SearchView'],
      ['ContinueCliModalHost', './components/ContinueCliModal'],
      ['QuickCaptureHost', './components/notes/QuickCaptureModal'],
      ['NoteQuickSwitcherHost', './components/notes/NoteQuickSwitcher'],
    ];
    for (const [name, spec] of lazyTargets) {
      assertLazyNamedImport(appSrc, name, spec);
    }

    // NoteQuickSwitcherHost must stay mounted after first open so its `useEffect([open])`
    // sessionGenRef guard cancels in-flight search/create requests on Escape.
    assert.match(appSrc, /const\s+\[quickSwitcherLoaded,\s*setQuickSwitcherLoaded\]\s*=\s*useState\(false\);/);
    assert.match(appSrc, /if\s*\(quickSwitcherOpen\)\s*setQuickSwitcherLoaded\(true\);/);
    assert.match(
      appSrc,
      /\{\(quickSwitcherOpen\s*\|\|\s*quickSwitcherLoaded\)\s*&&\s*\(\s*<Suspense\s+fallback=\{null\}>\s*<NoteQuickSwitcherHost\s*\/>\s*<\/Suspense>\s*\)\}/,
    );
  });

  test('FilePanel, NoteDocumentPane, NoteTabPane, and SessionNotesTab lazy-load heavy editors and artifacts', () => {
    const filePanel = readApp('src/components/FilePanel.tsx');
    assert.match(filePanel, /<Suspense\b/);
    assertLazyNamedImport(filePanel, 'NoteTabPane', './notes/NoteTabPane');
    assertLazyNamedImport(filePanel, 'NotebookView', './notebook/NotebookView');

    const noteDocPane = readApp('src/components/notes/NoteDocumentPane.tsx');
    assert.match(noteDocPane, /<Suspense\b/);
    assertLazyNamedImport(noteDocPane, 'NoteEditor', './NoteEditor');
    assertLazyNamedImport(noteDocPane, 'NotebookView', '../notebook/NotebookView');
    assertLazyNamedImport(noteDocPane, 'HtmlArtifactView', './HtmlArtifactView');

    const noteTabPane = readApp('src/components/notes/NoteTabPane.tsx');
    assert.match(noteTabPane, /<Suspense\b/);
    assertLazyNamedImport(noteTabPane, 'NoteEditor', './NoteEditor');
    assertLazyNamedImport(noteTabPane, 'NotebookView', '../notebook/NotebookView');
    assertLazyNamedImport(noteTabPane, 'HtmlArtifactView', './HtmlArtifactView');

    const sessionNotesTab = readApp('src/components/notes/SessionNotesTab.tsx');
    assert.match(sessionNotesTab, /<Suspense\b/);
    assertLazyNamedImport(sessionNotesTab, 'NotebookView', '../notebook/NotebookView');
    assertLazyNamedImport(sessionNotesTab, 'HtmlArtifactView', './HtmlArtifactView');
  });

  test('entry static graph excludes heavy deferred views, RichNoteEditor/Tiptap, xterm, and jsqr with zero mixed-import conflicts on split targets', () => {
    const { staticGraph, dynamicGraph, pkgMap } = buildStaticGraph();
    const entryReachable = collectReachable(staticGraph, 'main.tsx');

    const deferredModules = [
      'components/SessionView.tsx',
      'components/FilePanel.tsx',
      'components/TerminalView.tsx',
      'components/settings/SettingsSpace.tsx',
      'components/QrScanner.tsx',
      'components/notes/NotesView.tsx',
      'components/notes/NoteDocumentPane.tsx',
      'components/notes/NoteTabPane.tsx',
      'components/notes/NoteEditor.tsx',
      'components/notes/RichNoteEditor.tsx',
      'components/notes/HtmlArtifactView.tsx',
      'components/notebook/NotebookView.tsx',
      'components/BotView.tsx',
      'components/ConnectorsView.tsx',
      'components/HistoryView.tsx',
      'components/SearchView.tsx',
    ];
    for (const mod of deferredModules) {
      assert.equal(entryReachable.has(mod), false, `${mod} should not be statically reachable from main.tsx`);
    }

    const entryPkgs = new Set();
    for (const mod of entryReachable) {
      for (const pkg of pkgMap.get(mod) ?? []) entryPkgs.add(pkg);
    }
    for (const pkg of [...entryPkgs]) {
      assert.equal(pkg.startsWith('@tiptap/'), false, `entry chunk must not statically import ${pkg}`);
      assert.equal(pkg.startsWith('@xterm/'), false, `entry chunk must not statically import ${pkg}`);
      assert.notEqual(pkg, 'jsqr', 'entry chunk must not statically import jsqr');
    }

    // Verify none of our newly split lazy modules has a remaining static importer anywhere in app/src
    const reverseStatic = new Map();
    for (const [from, edges] of staticGraph.entries()) {
      for (const to of edges) {
        if (!reverseStatic.has(to)) reverseStatic.set(to, []);
        reverseStatic.get(to).push(from);
      }
    }
    const splitTargets = [
      'components/SessionView.tsx',
      'components/settings/SettingsSpace.tsx',
      'components/HistoryView.tsx',
      'components/notes/NotesView.tsx',
      'components/BotView.tsx',
      'components/ConnectorsView.tsx',
      'components/SearchView.tsx',
      'components/ContinueCliModal.tsx',
      'components/notes/QuickCaptureModal.tsx',
      'components/notes/NoteQuickSwitcher.tsx',
      'components/notes/NoteTabPane.tsx',
      'components/notes/NoteEditor.tsx',
      'components/notes/HtmlArtifactView.tsx',
      'components/notebook/NotebookView.tsx',
    ];
    for (const target of splitTargets) {
      assert.deepEqual(
        reverseStatic.get(target) ?? [],
        [],
        `${target} has both dynamic and static importers (causes Vite mixed-import warning)`,
      );
    }

    // Confirm PortsView.tsx static-vs-dynamic warning from update.ts is resolved cleanly with no cycle
    const updateSrc = readApp('src/update.ts');
    assert.doesNotMatch(updateSrc, /import\(\s*['"]\.\/components\/PortsView['"]\s*\)/);
    assert.match(updateSrc, /import\s*\{[^}]*\bopenUrl\b[^}]*\}\s*from\s*['"]\.\/components\/PortsView['"]/);
    assert.equal(
      (dynamicGraph.get('update.ts') ?? []).includes('components/PortsView.tsx'),
      false,
      'update.ts must not dynamically import PortsView.tsx',
    );
    const portsReachable = collectReachable(staticGraph, 'components/PortsView.tsx');
    assert.equal(portsReachable.has('update.ts'), false, 'PortsView.tsx must not transitively import update.ts');
  });

  test('vite.config.ts defines acyclic pure node_modules manualChunks verified against package-lock.json', () => {
    const viteCfg = readApp('vite.config.ts');
    assert.match(viteCfg, /rollupOptions\s*:\s*\{[\s\S]*?output\s*:\s*\{[\s\S]*?manualChunks\b/);
    assert.match(viteCfg, /function\s+vendorManualChunks\b/);
    assert.match(viteCfg, /\/node_modules\//);
    assert.match(viteCfg, /replace\(\/\\\\\/g,\s*'\/'\)/);
    assert.match(viteCfg, /CODEMIRROR_CORE_RE\.test\(norm\)/);
    assert.match(viteCfg, /TIPTAP_VENDOR_RE\.test\(norm\)/);
    assert.match(viteCfg, /vendor-codemirror/);
    assert.match(viteCfg, /vendor-tiptap/);
    assert.match(viteCfg, /vendor-xterm/);
    // Keep CodeMirror language grammars lazily loaded via @codemirror/language-data
    assert.equal(
      viteCfg.includes("norm.includes('/node_modules/@codemirror/')"),
      false,
      'manualChunks must not force all @codemirror/lang-* grammars into the eager vendor-codemirror chunk',
    );

    const extractRegexConst = (name) => {
      const m = new RegExp(`const\\s+${name}\\s*=\\s*\\/(.+)\\/;`).exec(viteCfg);
      assert.ok(m, `expected regex constant ${name} in vite.config.ts`);
      return new RegExp(m[1]);
    };
    const codemirrorRe = extractRegexConst('CODEMIRROR_CORE_RE');
    const tiptapRe = extractRegexConst('TIPTAP_VENDOR_RE');
    const classifyChunk = (id) => {
      const norm = id.replace(/\\/g, '/');
      if (!norm.includes('/node_modules/')) return undefined;
      if (codemirrorRe.test(norm)) return 'vendor-codemirror';
      if (tiptapRe.test(norm)) return 'vendor-tiptap';
      if (norm.includes('/node_modules/@xterm/')) return 'vendor-xterm';
      return undefined;
    };

    // Windows backslash & POSIX paths, dynamic grammars, React, and app source files
    assert.equal(
      classifyChunk('D:\\agent-build\\app\\node_modules\\@codemirror\\view\\dist\\index.js'),
      'vendor-codemirror',
    );
    assert.equal(
      classifyChunk('D:\\agent-build\\app\\node_modules\\style-mod\\src\\style-mod.js'),
      'vendor-codemirror',
    );
    assert.equal(
      classifyChunk('D:\\agent-build\\app\\node_modules\\@codemirror\\streamparser\\dist\\index.js'),
      'vendor-codemirror',
    );
    assert.equal(
      classifyChunk('/workspace/app/node_modules/@lezer/lr/dist/index.js'),
      'vendor-codemirror',
    );
    assert.equal(
      classifyChunk('D:\\agent-build\\app\\node_modules\\@tiptap\\core\\dist\\index.js'),
      'vendor-tiptap',
    );
    assert.equal(
      classifyChunk('D:\\agent-build\\app\\node_modules\\prosemirror-model\\dist\\index.js'),
      'vendor-tiptap',
    );
    assert.equal(
      classifyChunk('/workspace/app/node_modules/orderedmap/dist/index.js'),
      'vendor-tiptap',
    );
    assert.equal(
      classifyChunk('/workspace/app/node_modules/use-sync-external-store/shim/index.js'),
      'vendor-tiptap',
    );
    assert.equal(
      classifyChunk('D:\\agent-build\\app\\node_modules\\@xterm\\xterm\\lib\\xterm.js'),
      'vendor-xterm',
    );
    assert.equal(
      classifyChunk('/workspace/app/node_modules/@xterm/addon-webgl/lib/addon-webgl.js'),
      'vendor-xterm',
    );
    assert.equal(
      classifyChunk('/workspace/app/node_modules/@codemirror/lang-python/dist/index.js'),
      undefined,
      '@codemirror/lang-* grammars must stay lazily split',
    );
    assert.equal(
      classifyChunk('D:\\agent-build\\app\\node_modules\\@codemirror\\legacy-modes\\mode\\python.js'),
      undefined,
      '@codemirror/legacy-modes/* must stay lazily split',
    );
    assert.equal(
      classifyChunk('/workspace/app/node_modules/@lezer/python/dist/index.js'),
      undefined,
      'per-language @lezer/* parsers must stay lazily split',
    );
    assert.equal(classifyChunk('/workspace/app/node_modules/react/index.js'), undefined);
    assert.equal(classifyChunk('/workspace/app/node_modules/react-dom/client.js'), undefined);
    assert.equal(classifyChunk('D:\\agent-build\\app\\src\\components\\CodeEditor.tsx'), undefined);
    assert.equal(classifyChunk('/workspace/app/src/components/notes/RichNoteEditor.tsx'), undefined);

    // Closure & acyclicity audit against app/package-lock.json so no leaf runtime dep leaks back to index/NoteEditor
    const lock = JSON.parse(readApp('package-lock.json'));
    const pkgJson = JSON.parse(readApp('package.json'));
    const lockPkgs = lock.packages ?? {};
    const resolveLockKey = (parentKey, depName) => {
      const parts = parentKey ? parentKey.split('/') : [];
      while (true) {
        const cand = `${parts.length ? `${parts.join('/')}/` : ''}node_modules/${depName}`;
        if (cand in lockPkgs) return cand;
        if (parts.length === 0) break;
        parts.pop();
      }
      return `node_modules/${depName}`;
    };
    const collectLockClosure = (roots, skipDep = () => false) => {
      const seen = new Set();
      const stack = [...roots];
      while (stack.length > 0) {
        const k = stack.pop();
        if (seen.has(k) || !(k in lockPkgs)) continue;
        seen.add(k);
        for (const dep of Object.keys(lockPkgs[k].dependencies ?? {})) {
          if (dep.startsWith('@types/') || skipDep(dep)) continue;
          const dk = resolveLockKey(k, dep);
          if (!seen.has(dk)) stack.push(dk);
        }
      }
      return seen;
    };

    const cmClosure = collectLockClosure(
      [
        'node_modules/@codemirror/autocomplete',
        'node_modules/@codemirror/commands',
        'node_modules/@codemirror/language',
        'node_modules/@codemirror/language-data',
        'node_modules/@codemirror/merge',
        'node_modules/@codemirror/search',
        'node_modules/@codemirror/state',
        'node_modules/@codemirror/view',
        'node_modules/@lezer/common',
        'node_modules/@lezer/highlight',
        'node_modules/@lezer/lr',
      ],
      (dep) => dep.startsWith('@codemirror/lang-') || dep === '@codemirror/legacy-modes',
    );
    assert.ok(cmClosure.size >= 15, `expected full CodeMirror core closure, got ${cmClosure.size}`);
    for (const key of cmClosure) {
      assert.equal(
        classifyChunk(`/${key}/index.js`),
        'vendor-codemirror',
        `CodeMirror leaf dep ${key} must stay in vendor-codemirror to prevent index <-> vendor-codemirror cycles`,
      );
    }

    const tiptapClosure = collectLockClosure([
      'node_modules/@tiptap/core',
      'node_modules/@tiptap/extension-list',
      'node_modules/@tiptap/extension-table',
      'node_modules/@tiptap/extensions',
      'node_modules/@tiptap/pm',
      'node_modules/@tiptap/react',
      'node_modules/@tiptap/starter-kit',
    ]);
    assert.ok(tiptapClosure.size >= 40, `expected full Tiptap/ProseMirror closure, got ${tiptapClosure.size}`);
    for (const key of tiptapClosure) {
      const chunk = classifyChunk(`/${key}/index.js`);
      assert.ok(
        chunk === 'vendor-tiptap' || (key === 'node_modules/w3c-keyname' && chunk === 'vendor-codemirror'),
        `Tiptap leaf dep ${key} fell into ${String(chunk)} (causes NoteEditor <-> vendor-tiptap cycle)`,
      );
    }

    const xtermClosure = collectLockClosure([
      'node_modules/@xterm/addon-fit',
      'node_modules/@xterm/addon-unicode11',
      'node_modules/@xterm/addon-webgl',
      'node_modules/@xterm/xterm',
    ]);
    assert.equal(xtermClosure.size, 4);
    for (const key of xtermClosure) {
      assert.equal(
        classifyChunk(`/${key}/index.js`),
        'vendor-xterm',
        `xterm dep ${key} must stay in vendor-xterm`,
      );
    }

    // Confirm non-vendor entry dependencies do not pull vendor-tiptap or vendor-xterm into index
    const otherRoots = Object.keys(pkgJson.dependencies ?? {})
      .filter(
        (d) =>
          !d.startsWith('@codemirror/') &&
          !d.startsWith('@lezer/') &&
          !d.startsWith('@tiptap/') &&
          !d.startsWith('@xterm/') &&
          !d.startsWith('@excalidraw/') &&
          !d.startsWith('@tauri-apps/') &&
          !d.startsWith('@fontsource-variable/'),
      )
      .map((d) => `node_modules/${d}`);
    for (const key of collectLockClosure(otherRoots)) {
      const chunk = classifyChunk(`/${key}/index.js`);
      assert.equal(
        chunk,
        undefined,
        `entry dependency ${key} must not match vendor chunk ${String(chunk)}`,
      );
    }
  });
});
