import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  GRAPH_TAB_PATH,
  PDF_TAB_PREFIX,
  closeNoteTab,
  closeOtherNoteTabs,
  closeRightNoteTabs,
  computeActiveTabScrollLeft,
  computeNoteStats,
  emptyHistory,
  isPdfVirtualTab,
  isTrashNotePath,
  isVirtualNoteTab,
  makePdfTabPath,
  mapPathOnRename,
  measureTabStripOverflow,
  openNoteTab,
  parsePdfTabPath,
  planInlineNoteRename,
  pruneClosedTabsOnDelete,
  pruneHistoryOnDelete,
  prunePersistedVaultTrash,
  pruneTabsOnDelete,
  pushHistory,
  replacePlainMentionInLine,
  rewriteHistoryOnRename,
  rewriteTabsOnRename,
  stepHistoryBack,
  stepHistoryForward,
  togglePinNoteTab,
} from '../src/components/notes/noteWorkspace.ts';
import {
  buildPdfFragment,
  formatPdfQuoteCallout,
  formatPdfWikiRef,
  parsePdfFragment,
  parsePdfTarget,
} from '../src/components/notes/pdf/pdfFragment.ts';
import {
  buildBezierEdgePath,
  chooseBestSides,
  computeFitViewTransform,
  createDefaultCanvasRaw,
  findNodesInsideGroup,
  getNodeAnchorPoint,
  isDirectCanvasCycle,
  isNodeVisibleInViewport,
  parseCanvasJson,
  resolveCanvasColor,
  serializeCanvasJson,
} from '../src/components/canvas/canvasModel.ts';
import {
  BUILTIN_TEMPLATES,
  discoverVaultTemplates,
  expandTemplateVars,
} from '../src/components/notes/noteTemplates.ts';
import {
  markdownToTiptapDoc,
  tiptapDocToMarkdown,
} from '../src/components/notes/noteMarkdown.ts';
import { highlightSearchMatches } from '../src/components/notes/noteSearch.ts';
import {
  buildDefaultCanvasDraftRaw,
  buildDefaultHtmlDraftRaw,
  buildDefaultNotebookDraftRaw,
  buildVirtualDraftDetail,
  createDraft,
  deriveDraftDefaultSaveTitle,
  deriveDraftTabTitle,
  draftToRawMarkdown,
  draftUntitledLabel,
  extractHtmlDraftHeadings,
  getDraft,
  getRememberedDraftPath,
  isDraftNotePath,
  listDraftsForVault,
  parseDraftFrontmatter,
  patchDraftFromRaw,
  patchDraftProperties,
  removeDraft,
  resetDraftStoreForTests,
  serializeDraftFrontmatter,
  setRememberedDraftPath,
  stripDraftSaveExtension,
  stripFrontmatterKeys,
  toggleDraftCheckboxLine,
  updateDraft,
} from '../src/components/notes/noteDrafts.ts';

describe('noteWorkspace tabs, history, rename propagation & stats', () => {
  it('opens, pins, closes, and reorders tabs while keeping pinned tabs left', () => {
    let tabs = openNoteTab([], 'A.md');
    tabs = openNoteTab(tabs, 'B.md', { currentPath: 'A.md', inNewTab: true });
    tabs = openNoteTab(tabs, 'C.md', { currentPath: 'B.md', inNewTab: true });
    assert.deepEqual(
      tabs.map((t) => t.path),
      ['A.md', 'B.md', 'C.md'],
    );

    // Pinning C moves it before unpinned tabs
    tabs = togglePinNoteTab(tabs, 'C.md');
    assert.deepEqual(
      tabs.map((t) => `${t.path}:${Boolean(t.pinned)}`),
      ['C.md:true', 'A.md:false', 'B.md:false'],
    );

    // Default openNoteTab opens a new tab (or focuses existing) without overwriting active tab
    const openedNew = openNoteTab(tabs, 'D.md', { currentPath: 'A.md' });
    assert.deepEqual(
      openedNew.map((t) => t.path),
      ['C.md', 'A.md', 'B.md', 'D.md'],
    );
    // Explicit inNewTab: false replaces unpinned active tab A, but never replaces pinned C
    const replaced = openNoteTab(tabs, 'D.md', { currentPath: 'A.md', inNewTab: false });
    assert.deepEqual(
      replaced.map((t) => t.path),
      ['C.md', 'D.md', 'B.md'],
    );
    const fromPinned = openNoteTab(tabs, 'D.md', { currentPath: 'C.md', inNewTab: false });
    assert.deepEqual(
      fromPinned.map((t) => t.path),
      ['C.md', 'A.md', 'B.md', 'D.md'],
    );

    // Closing active tab selects neighbor and records closed stack
    const closed = closeNoteTab(fromPinned, 'B.md', 'B.md', []);
    assert.deepEqual(
      closed.tabs.map((t) => t.path),
      ['C.md', 'A.md', 'D.md'],
    );
    assert.equal(closed.activePath, 'D.md');
    assert.deepEqual(closed.closedStack, ['B.md']);

    // Close right preserves pinned tabs and tabs up to anchor
    const rightClosed = closeRightNoteTabs(fromPinned, 'A.md', 'D.md');
    assert.deepEqual(
      rightClosed.tabs.map((t) => t.path),
      ['C.md', 'A.md'],
    );
    assert.equal(rightClosed.activePath, 'A.md');

    // Close others preserves pinned tabs and the target tab
    const othersClosed = closeOtherNoteTabs(fromPinned, 'B.md');
    assert.deepEqual(
      othersClosed.tabs.map((t) => t.path),
      ['C.md', 'B.md'],
    );
    assert.equal(othersClosed.activePath, 'B.md');
  });

  it('tracks per-pane back/forward history and propagates note & folder renames/deletes', () => {
    let hist = emptyHistory();
    hist = pushHistory(hist, 'A.md', 'B.md');
    hist = pushHistory(hist, 'B.md', 'Projects/Spec.md');
    assert.deepEqual(hist, { back: ['A.md', 'B.md'], forward: [] });

    const back1 = stepHistoryBack(hist, 'Projects/Spec.md');
    assert.equal(back1.target, 'B.md');
    assert.deepEqual(back1.stack, { back: ['A.md'], forward: ['Projects/Spec.md'] });

    const fwd1 = stepHistoryForward(back1.stack, 'B.md');
    assert.equal(fwd1.target, 'Projects/Spec.md');
    assert.deepEqual(fwd1.stack, { back: ['A.md', 'B.md'], forward: [] });

    // Folder rename propagates across tabs and history
    assert.equal(mapPathOnRename('Projects/Spec.md', 'Projects', 'Work/Specs', true), 'Work/Specs/Spec.md');
    assert.equal(mapPathOnRename('Projects2/Other.md', 'Projects', 'Work/Specs', true), 'Projects2/Other.md');

    const tabs = [{ path: 'Projects/Spec.md', pinned: true }, { path: 'A.md' }];
    const renamedTabs = rewriteTabsOnRename(tabs, 'Projects', 'Work', true);
    assert.deepEqual(renamedTabs, [{ path: 'Work/Spec.md', pinned: true }, { path: 'A.md' }]);

    const renamedHist = rewriteHistoryOnRename(back1.stack, 'Projects', 'Work', true);
    assert.deepEqual(renamedHist, { back: ['A.md'], forward: ['Work/Spec.md'] });

    const pruned = pruneTabsOnDelete(renamedTabs, 'Work/Spec.md', 'Work', true);
    assert.deepEqual(pruned.tabs, [{ path: 'A.md' }]);
    assert.equal(pruned.activePath, 'A.md');
  });

  it('computes CJK-aware word count and reading time', () => {
    assert.deepEqual(computeNoteStats(''), { words: 0, chars: 0, readMins: 0 });
    // 4 CJK chars + 2 English words + wikilink alias
    const stats = computeNoteStats('\u4f60\u597d\u4e16\u754c hello world [[Target|Alias]]');
    assert.equal(stats.words, 7);
    assert.equal(stats.readMins, 1);
  });

  it('replaces only safe plain-text mentions while skipping code, wikilinks, markdown links, and word substrings', () => {
    // Skips inline code, existing wikilink, markdown link, and AlphaSpec substring; links only the final standalone Alpha
    const tricky = 'Check `Alpha`, [[Specs/Alpha|Alpha]], [Alpha](https://x.io), AlphaSpec, and real Alpha here.';
    assert.equal(
      replacePlainMentionInLine(tricky, 'Alpha'),
      'Check `Alpha`, [[Specs/Alpha|Alpha]], [Alpha](https://x.io), AlphaSpec, and real [[Alpha]] here.',
    );

    // Returns null when every occurrence is masked or a substring
    assert.equal(replacePlainMentionInLine('Only `Alpha` and [[Alpha]] and AlphaSpec', 'Alpha'), null);

    // Supports CJK titles inside continuous CJK prose
    assert.equal(
      replacePlainMentionInLine('\u8bf7\u53c2\u8003\u7b14\u8bb0\u67b6\u6784\u6587\u6863', '\u7b14\u8bb0\u67b6\u6784'),
      '\u8bf7\u53c2\u8003[[\u7b14\u8bb0\u67b6\u6784]]\u6587\u6863',
    );
  });
});

describe('noteTemplates variable expansion and vault template discovery', () => {
  it('expands {{date}}, {{time}}, and {{title}} and discovers _templates/ notes', () => {
    assert.ok(BUILTIN_TEMPLATES.length >= 5);
    const fixed = new Date(2026, 4, 9, 8, 5, 0);
    assert.equal(
      expandTemplateVars('# {{title}}\nDate: {{date}} {{time}}', 'Release Plan', fixed),
      '# Release Plan\nDate: 2026-05-09 08:05',
    );

    const discovered = discoverVaultTemplates([
      {
        vaultId: 'default',
        path: '_templates/RFC.md',
        folder: '_templates',
        title: 'RFC',
        excerpt: '',
        pinned: false,
        tags: [],
        checksDone: 0,
        checksTotal: 0,
        createdAt: 0,
        updatedAt: 0,
        sizeBytes: 10,
        etag: '1',
        sessions: [],
        inTrash: false,
      },
      {
        vaultId: 'default',
        path: 'Templates/Bug.md',
        folder: 'Templates',
        title: 'Bug Report',
        excerpt: '',
        pinned: false,
        tags: [],
        checksDone: 0,
        checksTotal: 0,
        createdAt: 0,
        updatedAt: 0,
        sizeBytes: 10,
        etag: '2',
        sessions: [],
        inTrash: false,
      },
      {
        vaultId: 'default',
        path: '_templates/Deleted.md',
        folder: '_templates',
        title: 'Deleted',
        excerpt: '',
        pinned: false,
        tags: [],
        checksDone: 0,
        checksTotal: 0,
        createdAt: 0,
        updatedAt: 0,
        sizeBytes: 10,
        etag: '3',
        sessions: [],
        inTrash: true,
      },
      {
        vaultId: 'default',
        path: 'Notes/Normal.md',
        folder: 'Notes',
        title: 'Normal',
        excerpt: '',
        pinned: false,
        tags: [],
        checksDone: 0,
        checksTotal: 0,
        createdAt: 0,
        updatedAt: 0,
        sizeBytes: 10,
        etag: '4',
        sessions: [],
        inTrash: false,
      },
    ]);
    assert.deepEqual(
      discovered.map((t) => `${t.customLabel}@${t.vaultPath}`),
      ['Bug Report@Templates/Bug.md', 'RFC@_templates/RFC.md'],
    );
  });
});

describe('noteMarkdown highlight & callout roundtrip and search match highlighting', () => {
  it('roundtrips ==highlight== and Obsidian > [!KIND] callout blocks cleanly', () => {
    const src = [
      'Remember ==key insight== in the **==bold mark==** paragraph.',
      '',
      '> [!TIP] Architecture Note',
      '> Keep storage Markdown-native and fast.',
      '',
      '> [!WARNING]',
      '> Avoid breaking existing vaults.',
    ].join('\n');

    const doc = markdownToTiptapDoc(src);
    const callouts = (doc.content ?? []).filter((n) => n.type === 'noteCallout');
    assert.equal(callouts.length, 2);
    assert.equal(callouts[0].attrs?.kind, 'tip');
    assert.equal(callouts[0].attrs?.title, 'Architecture Note');
    assert.equal(callouts[1].attrs?.kind, 'warning');

    const out = tiptapDocToMarkdown(doc);
    assert.ok(out.includes('==key insight=='), `missing highlight in:\n${out}`);
    assert.ok(out.includes('> [!TIP] Architecture Note'), `missing TIP callout in:\n${out}`);
    assert.ok(out.includes('> [!WARNING]'), `missing WARNING callout in:\n${out}`);
    assert.ok(out.includes('Keep storage Markdown-native and fast.'), `missing callout body in:\n${out}`);
  });

  it('highlights search matches case-insensitively with multi-token support', () => {
    const parts = highlightSearchMatches('Obsidian Graph and Backlinks', 'graph backlinks');
    const hits = parts.filter((p) => p.hit).map((p) => p.text.toLowerCase());
    assert.deepEqual(hits, ['graph', 'backlinks']);
  });
});

describe('noteDrafts in-memory unsaved draft model & tab protection', () => {
  it('never overwrites an active draft tab or pushes discarded drafts to closedStack', () => {
    const tabs = [{ path: 'A.md' }, { path: '__draft__:1' }];
    const opened = openNoteTab(tabs, 'B.md', { currentPath: '__draft__:1', inNewTab: false });
    assert.deepEqual(
      opened.map((t) => t.path),
      ['A.md', '__draft__:1', 'B.md'],
    );

    const closed = closeNoteTab(opened, '__draft__:1', '__draft__:1', ['Old.md']);
    assert.deepEqual(
      closed.tabs.map((t) => t.path),
      ['A.md', 'B.md'],
    );
    assert.equal(closed.activePath, 'B.md');
    assert.deepEqual(closed.closedStack, ['Old.md']);
  });

  it('tracks untouched vs dirty drafts, roundtrips properties/raw/checkboxes, and derives smart save titles', () => {
    resetDraftStoreForTests();
    const d1 = createDraft({
      src: '',
      vaultId: 'default',
      folder: 'Specs',
      title: '',
      body: '## Kickoff Notes\n\n- [ ] Review architecture\n- [x] Sync team\n',
      properties: { status: 'todo', tags: ['prd', 'q4'] },
    });

    assert.equal(isDraftNotePath(d1.id), true);
    assert.equal(isDraftNotePath('Specs/Note.md'), false);
    assert.equal(d1.dirty, false);
    assert.equal(deriveDraftTabTitle(d1, 'Untitled'), 'Untitled 1');
    assert.equal(deriveDraftDefaultSaveTitle(d1, 'Untitled'), 'Kickoff Notes');

    // Properties & body are serialized cleanly into raw markdown
    assert.equal(
      d1.raw,
      draftToRawMarkdown({ status: 'todo', tags: ['prd', 'q4'] }, '## Kickoff Notes\n\n- [ ] Review architecture\n- [x] Sync team\n'),
    );

    // Virtual NoteDetail reflects outline, tags, status, and checkbox counts
    const detail = buildVirtualDraftDetail(d1);
    assert.equal(detail.meta.path, d1.id);
    assert.equal(detail.meta.folder, 'Specs');
    assert.equal(detail.meta.status, 'todo');
    assert.deepEqual(detail.meta.tags, ['prd', 'q4']);
    assert.equal(detail.meta.checksDone, 1);
    assert.equal(detail.meta.checksTotal, 2);
    assert.equal(detail.outline.length, 1);
    assert.equal(detail.outline[0].text, 'Kickoff Notes');

    // Patching properties marks draft dirty and updates YAML in raw
    const updated = updateDraft(d1.id, (cur) => patchDraftProperties(cur, { priority: 'high', status: null }));
    assert.ok(updated);
    assert.equal(updated.dirty, true);
    assert.equal(updated.properties.priority, 'high');
    assert.equal(updated.properties.status, undefined);
    assert.ok(updated.raw.includes('priority: high'));
    assert.ok(!updated.raw.includes('status: todo'));

    // Source-mode raw edit re-parses modified frontmatter cleanly
    const rawEdited = patchDraftFromRaw(
      updated,
      '---\npriority: low\ntags:\n  - draft\n---\n## Kickoff Notes\n\n- [ ] Review architecture\n- [x] Sync team\n',
    );
    assert.equal(rawEdited.properties.priority, 'low');
    assert.deepEqual(rawEdited.properties.tags, ['draft']);

    // Read-mode checkbox toggle updates draft raw in-memory
    const checkLine = rawEdited.raw.split('\n').findIndex((l) => l.includes('- [ ] Review architecture')) + 1;
    const toggled = toggleDraftCheckboxLine(rawEdited, checkLine, true);
    assert.ok(toggled.raw.includes('- [x] Review architecture'));

    // Module-level vault list and remembered active draft survive Notes <-> Chat switches
    setRememberedDraftPath('', 'default', d1.id);
    assert.equal(getRememberedDraftPath('', 'default'), d1.id);
    assert.equal(listDraftsForVault('', 'default').length, 1);
    assert.equal(listDraftsForVault('', 'other').length, 0);

    removeDraft(d1.id);
    assert.equal(getDraft(d1.id), null);
    assert.equal(getRememberedDraftPath('', 'default'), null);
  });

  it('keeps template previews untouched (dirty=false) until edited and falls back cleanly on blank body', () => {
    resetDraftStoreForTests();
    const blank = createDraft({ src: '', vaultId: 'default' });
    assert.equal(blank.dirty, false);
    assert.equal(deriveDraftDefaultSaveTitle(blank, 'Untitled'), 'Untitled 1');

    const tpl = createDraft({
      src: '',
      vaultId: 'default',
      title: 'PRD - 2026-12-08',
      body: '## Background & Goal\n',
      properties: { status: 'todo', tags: ['prd'] },
    });
    assert.equal(tpl.dirty, false);
    assert.equal(deriveDraftTabTitle(tpl, 'Untitled'), 'PRD - 2026-12-08');
    assert.equal(deriveDraftDefaultSaveTitle(tpl, 'Untitled'), 'PRD - 2026-12-08');
    resetDraftStoreForTests();
  });

  it('preserves body --- dividers in Live mode and preserves YAML comments/nesting/escapes cleanly', () => {
    resetDraftStoreForTests();

    // 1. Body-only horizontal rules `---` must never be misclassified as YAML frontmatter in Live mode
    const blank = createDraft({ src: '', vaultId: 'default' });
    const withRules = patchDraftFromRaw(
      blank,
      '---\nKeep this paragraph intact\n---\n\nTail text\n',
      { preserveFrontmatterBoundary: true },
    );
    assert.equal(withRules.frontmatterPrefix, '');
    assert.equal(withRules.body, '---\nKeep this paragraph intact\n---\n\nTail text\n');
    const detailWithRules = buildVirtualDraftDetail(withRules);
    assert.equal(detailWithRules.frontmatterLines, 0);
    assert.equal(detailWithRules.raw, detailWithRules.body);

    // Patching properties afterwards keeps the entire horizontal-rule body untouched
    const withProps = patchDraftProperties(withRules, { status: 'todo' });
    assert.ok(withProps.body.includes('Keep this paragraph intact'));
    assert.ok(withProps.raw.startsWith('---\nstatus: todo\n---\n---\nKeep this paragraph intact'));

    // 2. Single-pass YAML unescaping (`C:\\new` stays `C:\new`, not newline), `-` prefix quoting, \r escaping, nested objects
    const serialized = serializeDraftFrontmatter({
      path: 'C:\\new\\file',
      dash: '- item',
      cr: 'line1\r\nline2',
      meta: { owner: 'alice', flags: ['fast', 'safe'] },
    });
    assert.ok(serialized.includes('path: "C:\\\\new\\\\file"'), `unexpected path serialization:\n${serialized}`);
    assert.ok(serialized.includes('dash: "- item"'), `missing dash quotes:\n${serialized}`);
    assert.ok(serialized.includes('cr: "line1\\r\\nline2"'), `missing CR escape:\n${serialized}`);
    assert.ok(!serialized.includes('[object Object]'), `nested object leaked [object Object]:\n${serialized}`);
    assert.ok(serialized.includes('meta:\n  owner: alice\n  flags:\n    - fast\n    - safe'));

    const parsed = parseDraftFrontmatter(serialized);
    assert.equal(parsed.path, 'C:\\new\\file');
    assert.equal(parsed.dash, '- item');
    assert.equal(parsed.cr, 'line1\r\nline2');

    // 3. Vault template raw frontmatter stripping preserves comments & nested YAML while dropping title/created/updated
    const rawTplFm = [
      '---',
      '# Template comment',
      'title: Old Template Title',
      'created: 2026-01-01',
      'meta:',
      '  team: core',
      '  tier: 1',
      'updated: 2026-01-02',
      'tags:',
      '  - rfc',
      '---',
      '',
    ].join('\n');
    const stripped = stripFrontmatterKeys(rawTplFm, ['title', 'created', 'updated']);
    assert.ok(stripped.includes('# Template comment'));
    assert.ok(stripped.includes('meta:\n  team: core\n  tier: 1'));
    assert.ok(stripped.includes('tags:\n  - rfc'));
    assert.ok(!stripped.includes('title:'));
    assert.ok(!stripped.includes('created:'));
    assert.ok(!stripped.includes('updated:'));

    // Empty stripped prefix must never desync inherited scope properties from raw
    const strippedOnlyMeta = stripFrontmatterKeys('---\ntitle: OnlyMeta\ncreated: 2026-01-01\n---\n', [
      'title',
      'created',
      'updated',
    ]);
    assert.equal(strippedOnlyMeta, '');
    const inheritedDraft = createDraft({
      src: '',
      vaultId: 'default',
      properties: { status: 'todo' },
      frontmatterPrefix: strippedOnlyMeta,
      body: 'Body\n',
    });
    assert.ok(inheritedDraft.raw.startsWith('---\nstatus: todo\n---\nBody\n'));

    resetDraftStoreForTests();
  });

  it('prunes trashed tabs, closed tabs, and pane history cleanly when emptying trash', () => {
    assert.equal(isTrashNotePath('.trash'), true);
    assert.equal(isTrashNotePath('.trash/Old.md'), true);
    assert.equal(isTrashNotePath('.trash/Sub/Nested.md'), true);
    assert.equal(isTrashNotePath('Old.md'), false);
    assert.equal(isTrashNotePath('Folder/.trash/Old.md'), false);
    assert.equal(isTrashNotePath('.trashcan/Old.md'), false);
    assert.equal(isTrashNotePath(null), false);
    assert.equal(isTrashNotePath(undefined), false);

    const tabs = [
      { path: 'Keep.md', pinned: true },
      { path: '.trash/One.md', pinned: false },
      { path: '__draft__:1', pinned: false },
      { path: '.trash/Folder/Two.md', pinned: false },
    ];
    const pruned = pruneTabsOnDelete(tabs, '.trash/One.md', '.trash', true);
    assert.deepEqual(
      pruned.tabs.map((t) => t.path),
      ['Keep.md', '__draft__:1'],
    );
    assert.equal(pruned.activePath, 'Keep.md');

    const allTrashed = pruneTabsOnDelete(
      [{ path: '.trash/Only.md', pinned: false }],
      '.trash/Only.md',
      '.trash',
      true,
    );
    assert.deepEqual(allTrashed.tabs, []);
    assert.equal(allTrashed.activePath, null);

    const hist = pruneHistoryOnDelete(
      {
        back: ['A.md', '.trash/Old.md', 'A.md', 'B.md'],
        forward: ['.trash/Dir/X.md', 'C.md', '.trash/Y.md'],
      },
      '.trash',
      true,
    );
    assert.deepEqual(hist.back, ['A.md', 'B.md']);
    assert.deepEqual(hist.forward, ['C.md']);

    const closed = pruneClosedTabsOnDelete(
      ['.trash/One.md', 'Active.md', '.trash/Sub/Two.md'],
      '.trash',
      true,
    );
    assert.deepEqual(closed, ['Active.md']);

    // Persisted workspace cleanup when emptying trash finishes after switching to another vault
    const persisted = {
      vaultId: 'vB',
      tabsByVault: {
        '::vA': [
          { path: '.trash/Gone.md', pinned: false },
          { path: 'Keep.md', pinned: true },
        ],
        '::vB': [{ path: '.trash/OtherTrash.md', pinned: false }],
        '::vC': [{ path: '.trash/OnlyTrash.md', pinned: false }],
      },
      lastPathByVault: {
        '::vA': '.trash/Gone.md',
        '::vB': '.trash/OtherTrash.md',
        '::vC': '.trash/OnlyTrash.md',
      },
      secondaryPathByVault: {
        '::vA': '.trash/Split.md',
        '::vB': '.trash/OtherSplit.md',
      },
    };
    const afterA = prunePersistedVaultTrash(persisted, '::vA');
    assert.deepEqual(afterA.tabsByVault['::vA'], [{ path: 'Keep.md', pinned: true }]);
    assert.equal(afterA.lastPathByVault['::vA'], 'Keep.md');
    assert.equal(afterA.secondaryPathByVault['::vA'], undefined);
    // Other vaults must remain untouched
    assert.deepEqual(afterA.tabsByVault['::vB'], [{ path: '.trash/OtherTrash.md', pinned: false }]);
    assert.equal(afterA.lastPathByVault['::vB'], '.trash/OtherTrash.md');
    assert.equal(afterA.secondaryPathByVault['::vB'], '.trash/OtherSplit.md');

    const afterC = prunePersistedVaultTrash(afterA, '::vC');
    assert.deepEqual(afterC.tabsByVault['::vC'], []);
    assert.equal(afterC.lastPathByVault['::vC'], undefined);
  });

  it('measures tab strip overflow edges and reveals clipped active tabs without oscillation', () => {
    assert.deepEqual(measureTabStripOverflow(0, 0, 0), {
      overflow: false,
      moreLeft: false,
      moreRight: false,
    });
    assert.deepEqual(measureTabStripOverflow(0, 600, 601), {
      overflow: false,
      moreLeft: false,
      moreRight: false,
    });
    assert.deepEqual(measureTabStripOverflow(0, 600, 900), {
      overflow: true,
      moreLeft: false,
      moreRight: true,
    });
    assert.deepEqual(measureTabStripOverflow(120, 600, 900), {
      overflow: true,
      moreLeft: true,
      moreRight: true,
    });
    assert.deepEqual(measureTabStripOverflow(300, 600, 900), {
      overflow: true,
      moreLeft: true,
      moreRight: false,
    });

    // Non-overflow returns 0
    assert.equal(
      computeActiveTabScrollLeft({ scrollLeft: 0, clientWidth: 600, scrollWidth: 540, tabLeft: 400, tabWidth: 120 }),
      0,
    );

    // Rightmost active tab clipped on the right scrolls flush to maxScroll (no right fade needed)
    assert.equal(
      computeActiveTabScrollLeft({ scrollLeft: 0, clientWidth: 600, scrollWidth: 820, tabLeft: 640, tabWidth: 180 }),
      220,
    );

    // Middle tab clipped on the right leaves 16px clearance before the right fade
    assert.equal(
      computeActiveTabScrollLeft({ scrollLeft: 0, clientWidth: 500, scrollWidth: 1000, tabLeft: 500, tabWidth: 140 }),
      156,
    );

    // Calling again once positioned must be a stable no-op
    assert.equal(
      computeActiveTabScrollLeft({ scrollLeft: 156, clientWidth: 500, scrollWidth: 1000, tabLeft: 500, tabWidth: 140 }),
      156,
    );

    // Leftmost tab resets flush to 0
    assert.equal(
      computeActiveTabScrollLeft({ scrollLeft: 260, clientWidth: 500, scrollWidth: 1000, tabLeft: 0, tabWidth: 90 }),
      0,
    );

    // Tab partially covered by the left fade scrolls out with 16px clearance
    assert.equal(
      computeActiveTabScrollLeft({ scrollLeft: 96, clientWidth: 500, scrollWidth: 1000, tabLeft: 100, tabWidth: 120 }),
      84,
    );

    // Ultra-narrow strip (tabWidth + 2*fadePad > clientWidth) drops fade padding and stays stable across calls
    const narrowFirst = computeActiveTabScrollLeft({
      scrollLeft: 0,
      clientWidth: 190,
      scrollWidth: 600,
      tabLeft: 220,
      tabWidth: 180,
    });
    assert.equal(narrowFirst, 210);
    assert.equal(
      computeActiveTabScrollLeft({
        scrollLeft: narrowFirst,
        clientWidth: 190,
        scrollWidth: 600,
        tabLeft: 220,
        tabWidth: 180,
      }),
      narrowFirst,
    );

    // Tab wider than visible strip (tabWidth >= clientWidth) pins leading edge idempotently without oscillating
    const oversizeFirst = computeActiveTabScrollLeft({
      scrollLeft: 0,
      clientWidth: 120,
      scrollWidth: 600,
      tabLeft: 200,
      tabWidth: 180,
    });
    assert.equal(oversizeFirst, 200);
    assert.equal(
      computeActiveTabScrollLeft({
        scrollLeft: oversizeFirst,
        clientWidth: 120,
        scrollWidth: 600,
        tabLeft: 200,
        tabWidth: 180,
      }),
      oversizeFirst,
    );
  });

  it('splits mixed bullet and task lists without promoting plain items to checkboxes', () => {
    const md = ['- Plain item 1', '- [ ] Task item 1', '- Plain item 2', '- [x] Task item 2'].join('\n');
    const doc = markdownToTiptapDoc(md);
    assert.deepEqual(
      (doc.content ?? []).map((n) => n.type),
      ['bulletList', 'taskList', 'bulletList', 'taskList'],
    );
    const taskItems = (doc.content ?? [])
      .filter((n) => n.type === 'taskList')
      .flatMap((n) => n.content ?? []);
    assert.equal(taskItems.length, 2);
    assert.equal(taskItems[0].attrs?.checked, false);
    assert.equal(taskItems[1].attrs?.checked, true);

    const out = tiptapDocToMarkdown(doc);
    assert.match(out, /- Plain item 1/);
    assert.match(out, /- \[ \] Task item 1/);
    assert.match(out, /- Plain item 2/);
    assert.match(out, /- \[x\] Task item 2/);
    assert.equal(out.match(/- \[[ x]\]/g)?.length, 2);
  });

  it('supports unsaved in-memory drafts for Notebook (.ipynb) and HTML (.html) with outlines and smart titles', () => {
    resetDraftStoreForTests();

    const labels = { markdown: 'Untitled', notebook: 'Untitled Notebook', html: 'Untitled HTML' };
    assert.equal(draftUntitledLabel('markdown', labels), 'Untitled');
    assert.equal(draftUntitledLabel('notebook', labels), 'Untitled Notebook');
    assert.equal(draftUntitledLabel('html', labels), 'Untitled HTML');

    assert.equal(stripDraftSaveExtension('Benchmark.ipynb', 'notebook'), 'Benchmark');
    assert.equal(stripDraftSaveExtension('Dashboard.HTML', 'html'), 'Dashboard');
    assert.equal(stripDraftSaveExtension('Notes.md', 'markdown'), 'Notes');

    // 1. Blank Notebook draft starts clean with valid nbformat 4.5 JSON and zero frontmatter pollution
    const nbDraft = createDraft({ src: '', vaultId: 'default', docKind: 'notebook', folder: 'Benchmarks' });
    assert.equal(nbDraft.docKind, 'notebook');
    assert.equal(nbDraft.dirty, false);
    assert.equal(nbDraft.frontmatterPrefix, '');
    assert.equal(nbDraft.body, '');
    assert.equal(nbDraft.raw, buildDefaultNotebookDraftRaw('python'));
    assert.equal(deriveDraftTabTitle(nbDraft, labels.notebook), 'Untitled Notebook 1');
    assert.equal(deriveDraftDefaultSaveTitle(nbDraft, labels.notebook), 'Untitled Notebook 1');

    const nbInitialDetail = buildVirtualDraftDetail(nbDraft);
    assert.equal(nbInitialDetail.meta.docKind, 'notebook');
    assert.equal(nbInitialDetail.meta.cellCount, 0);
    assert.equal(nbInitialDetail.meta.kernelLang, 'python');
    assert.deepEqual(nbInitialDetail.outline, []);

    // Editing Notebook draft raw updates cells & outline without touching YAML frontmatter
    const editedNbJson = JSON.stringify(
      {
        nbformat: 4,
        nbformat_minor: 5,
        metadata: { kernelspec: { display_name: 'Python 3', language: 'python', name: 'python3' } },
        cells: [
          { id: 'c0', cell_type: 'markdown', metadata: {}, source: ['# Latency Analysis\n', 'P99 breakdown'] },
          { id: 'c1', cell_type: 'code', metadata: {}, source: ['print(1 + 1)'], outputs: [] },
        ],
      },
      null,
      2,
    );
    const nbEdited = patchDraftFromRaw(nbDraft, editedNbJson);
    assert.equal(nbEdited.dirty, true);
    assert.equal(nbEdited.frontmatterPrefix, '');
    assert.equal(nbEdited.body, '');
    assert.equal(deriveDraftDefaultSaveTitle(nbEdited, labels.notebook), 'Latency Analysis');

    const nbDetail = buildVirtualDraftDetail(nbEdited);
    assert.equal(nbDetail.meta.cellCount, 2);
    assert.equal(nbDetail.outline.length, 1);
    assert.equal(nbDetail.outline[0].text, 'Latency Analysis');
    assert.equal(nbDetail.outline[0].line, 1);

    // 2. Blank HTML draft starts with clean HTML5 starter template and falls back to localized untitled label
    const htmlDraft = createDraft({ src: '', vaultId: 'default', docKind: 'html', folder: 'Demos' });
    assert.equal(htmlDraft.docKind, 'html');
    assert.equal(htmlDraft.dirty, false);
    assert.equal(htmlDraft.raw, buildDefaultHtmlDraftRaw());
    assert.equal(deriveDraftTabTitle(htmlDraft, labels.html), 'Untitled HTML 2');
    assert.equal(deriveDraftDefaultSaveTitle(htmlDraft, labels.html), 'Untitled HTML 2');

    // Editing HTML draft extracts headings (skipping <script>/<style>/<svg>) and derives smart save title from <title>/<h1>
    const customHtml = [
      '<!doctype html>',
      '<html>',
      '<head>',
      '  <title>Q4 Capacity Dashboard</title>',
      '  <style>/* <h1>Not a heading</h1> */</style>',
      '</head>',
      '<body>',
      '  <h1>Q4 Capacity Dashboard</h1>',
      '  <script>const s = "<h2>Ignored</h2>";</script>',
      '  <h2>Cluster Breakdown</h2>',
      '</body>',
      '</html>',
    ].join('\n');
    const htmlEdited = patchDraftFromRaw(htmlDraft, customHtml);
    assert.equal(htmlEdited.dirty, true);
    assert.equal(deriveDraftDefaultSaveTitle(htmlEdited, labels.html), 'Q4 Capacity Dashboard');

    const htmlHeadings = extractHtmlDraftHeadings(customHtml);
    assert.deepEqual(
      htmlHeadings.map((h) => ({ level: h.level, text: h.text })),
      [
        { level: 1, text: 'Q4 Capacity Dashboard' },
        { level: 2, text: 'Cluster Breakdown' },
      ],
    );
    const htmlDetail = buildVirtualDraftDetail(htmlEdited);
    assert.equal(htmlDetail.meta.docKind, 'html');
    assert.equal(htmlDetail.outline.length, 2);

    // Editing only <h1> while keeping the starter <title>Untitled HTML</title> must still derive title from <h1>
    const h1OnlyHtml = buildDefaultHtmlDraftRaw().replace(
      '<h1>Untitled HTML</h1>',
      '<h1>Latency Heatmap</h1>',
    );
    const htmlH1Only = patchDraftFromRaw(htmlDraft, h1OnlyHtml);
    assert.equal(deriveDraftDefaultSaveTitle(htmlH1Only, labels.html), 'Latency Heatmap');

    // Non-markdown drafts ignore property patching cleanly
    assert.equal(patchDraftProperties(htmlEdited, { status: 'todo' }), htmlEdited);
    assert.equal(patchDraftProperties(nbEdited, { status: 'todo' }), nbEdited);

    resetDraftStoreForTests();
  });
});

describe('Notes layout resizers stay draggable across sandboxed HTML iframes', () => {
  const appSrc = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../src');

  it('disables iframe pointer-events during horizontal and vertical layout resizes', () => {
    const filePanelCss = fs.readFileSync(path.join(appSrc, 'styles/file-panel.css'), 'utf8');
    const terminalCss = fs.readFileSync(path.join(appSrc, 'styles/terminal.css'), 'utf8');
    const notesCss = fs.readFileSync(path.join(appSrc, 'styles/notes.css'), 'utf8');

    assert.match(filePanelCss, /body\.resizing\s+iframe\s*\{\s*pointer-events:\s*none;\s*\}/);
    assert.match(terminalCss, /body\.resizing-y\s+iframe\s*\{\s*pointer-events:\s*none;\s*\}/);
    assert.match(notesCss, /\.note-col-resizer\s*\{[^}]*touch-action:\s*none;/s);
  });

  it('uses PointerEvent + setPointerCapture for all Notes pane and split resizers', () => {
    const wsSrc = fs.readFileSync(path.join(appSrc, 'components/notes/workspace/workspaceState.ts'), 'utf8');
    const viewSrc = fs.readFileSync(path.join(appSrc, 'components/notes/NotesView.tsx'), 'utf8');

    assert.match(wsSrc, /setPointerCapture/);
    assert.match(wsSrc, /releasePointerCapture/);
    assert.match(wsSrc, /handle\.addEventListener\('lostpointercapture',\s*onEnd\)/);
    assert.match(wsSrc, /window\.addEventListener\('lostpointercapture',\s*onEnd\)/);
    assert.match(wsSrc, /window\.addEventListener\('pointerup',\s*onEnd\)/);
    assert.match(wsSrc, /window\.addEventListener\('pointercancel',\s*onEnd\)/);
    assert.doesNotMatch(wsSrc, /addEventListener\('lostpointercapture',\s*cleanup\)/);
    assert.doesNotMatch(wsSrc, /addEventListener\(['"](mousemove|mouseup)['"]/);

    assert.match(viewSrc, /onPointerDown=\{\(e\)\s*=>\s*startPaneResize\(e,\s*'list'/);
    assert.match(viewSrc, /onPointerDown=\{startSplitRatioResize\}/);
    assert.match(viewSrc, /onPointerDown=\{\(e\)\s*=>\s*startPaneResize\(e,\s*'dock'/);
    assert.doesNotMatch(viewSrc, /onMouseDown=.*start(Pane|SplitRatio)Resize/);
  });
});

describe('Inline breadcrumb / title rename planning & UI wiring', () => {
  const appSrc = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../src');

  it('renames HTML artifacts and syncs title even when target filename already matches curPath', () => {
    const oldTitle = '\u672a\u547d\u540d HTML \u00b7 \u4ea4\u4e92\u5f0f\u5e7b\u706f\u7247';
    const nextTitle = '\u672a\u547d\u540d HTML \u00b7 \u4ea4\u4e92\u5f0f\u5e7b\u706f';

    // Exact regression: disk path already renamed while HTML <title> stayed stale
    assert.deepEqual(
      planInlineNoteRename({
        rawInput: nextTitle,
        curPath: `${nextTitle}.html`,
        curFolder: '',
        curTitle: oldTitle,
        docKind: 'html',
        hasMarkdownFrontmatterTitle: false,
      }),
      {
        kind: 'rename',
        toPath: `${nextTitle}.html`,
        syncTitle: nextTitle,
      },
    );

    // Normal HTML rename strips redundant .html extension and preserves folder
    assert.deepEqual(
      planInlineNoteRename({
        rawInput: 'Latency Deck.html',
        curPath: 'Demos/Old.html',
        curFolder: 'Demos',
        curTitle: 'Old Deck',
        docKind: 'html',
        hasMarkdownFrontmatterTitle: false,
      }),
      {
        kind: 'rename',
        toPath: 'Demos/Latency Deck.html',
        syncTitle: 'Latency Deck',
      },
    );

    // Preserves .htm extension and keeps unsanitized display title in syncTitle while sanitizing path
    assert.deepEqual(
      planInlineNoteRename({
        rawInput: 'Q4: Perf / UI',
        curPath: 'legacy.htm',
        curFolder: '',
        curTitle: 'Legacy',
        docKind: 'html',
        hasMarkdownFrontmatterTitle: false,
      }),
      {
        kind: 'rename',
        toPath: 'Q4- Perf - UI.htm',
        syncTitle: 'Q4: Perf / UI',
      },
    );

    // Bare extension or unchanged title returns noop
    assert.deepEqual(
      planInlineNoteRename({
        rawInput: '.html',
        curPath: 'Deck.html',
        curFolder: '',
        curTitle: 'Deck',
        docKind: 'html',
        hasMarkdownFrontmatterTitle: false,
      }),
      { kind: 'noop' },
    );
  });

  it('renames Notebooks via notes.rename with syncTitle instead of skipping file rename', () => {
    assert.deepEqual(
      planInlineNoteRename({
        rawInput: 'Q4 Analysis.ipynb',
        curPath: 'Reports/Scratch.ipynb',
        curFolder: 'Reports',
        curTitle: 'Original Heading',
        docKind: 'notebook',
        hasMarkdownFrontmatterTitle: false,
      }),
      {
        kind: 'rename',
        toPath: 'Reports/Q4 Analysis.ipynb',
        syncTitle: 'Q4 Analysis',
      },
    );
  });

  it('keeps Markdown frontmatter title patching and plain Markdown file renaming intact', () => {
    assert.deepEqual(
      planInlineNoteRename({
        rawInput: 'Updated Spec Title',
        curPath: 'Specs/spec.md',
        curFolder: 'Specs',
        curTitle: 'Old Spec Title',
        docKind: 'markdown',
        hasMarkdownFrontmatterTitle: true,
      }),
      { kind: 'patchPropertyTitle', title: 'Updated Spec Title' },
    );

    assert.deepEqual(
      planInlineNoteRename({
        rawInput: 'Renamed Note.md',
        curPath: 'Notes/Old.md',
        curFolder: 'Notes',
        curTitle: 'Old',
        docKind: 'markdown',
        hasMarkdownFrontmatterTitle: false,
      }),
      { kind: 'rename', toPath: 'Notes/Renamed Note.md' },
    );
  });

  it('wires syncTitle, Escape/blur guard, and immediate nextMeta propagation in Notes UI', () => {
    const docPaneSrc = fs.readFileSync(path.join(appSrc, 'components/notes/NoteDocumentPane.tsx'), 'utf8');
    const viewSrc = fs.readFileSync(path.join(appSrc, 'components/notes/NotesView.tsx'), 'utf8');

    assert.match(docPaneSrc, /planInlineNoteRename\(/);
    assert.match(docPaneSrc, /plan\.syncTitle\s*\?\s*\{\s*title:\s*plan\.syncTitle\s*\}\s*:\s*\{\}/);
    assert.match(docPaneSrc, /crumbClosingRef\.current\s*=\s*'cancel'/);
    assert.match(docPaneSrc, /if\s*\(crumbClosingRef\.current\)/);
    assert.match(docPaneSrc, /titleCancellingRef\.current\s*=\s*true/);
    assert.match(docPaneSrc, /if\s*\(titleCancellingRef\.current\)/);
    assert.match(viewSrc, /nextMeta\?:\s*NoteMeta/);
    assert.match(viewSrc, /if\s*\(!isFolder\s*&&\s*nextMeta\s*&&\s*n\.path\s*===\s*fromPath\)/);
  });

  it('protects virtual __graph__ tab from overwrite, eviction, and closedStack pollution', () => {
    assert.equal(isVirtualNoteTab(GRAPH_TAB_PATH), true);
    assert.equal(isVirtualNoteTab('Notes/A.md'), false);

    // Opening a note with inNewTab=false while on __graph__ appends instead of overwriting __graph__
    let tabs = openNoteTab([], GRAPH_TAB_PATH, { inNewTab: true });
    tabs = openNoteTab(tabs, 'Notes/A.md', { currentPath: GRAPH_TAB_PATH, inNewTab: false });
    assert.deepEqual(
      tabs.map((tb) => tb.path),
      [GRAPH_TAB_PATH, 'Notes/A.md'],
    );

    // Filling beyond MAX_TABS (24) never evicts __graph__
    for (let i = 0; i < 30; i++) {
      tabs = openNoteTab(tabs, `Notes/N${i}.md`, { inNewTab: true });
    }
    assert.ok(tabs.some((tb) => tb.path === GRAPH_TAB_PATH));

    // Closing __graph__ does not push it onto closedStack
    const closed = closeNoteTab(tabs, GRAPH_TAB_PATH, GRAPH_TAB_PATH, ['Notes/Old.md']);
    assert.ok(!closed.tabs.some((tb) => tb.path === GRAPH_TAB_PATH));
    assert.deepEqual(closed.closedStack, ['Notes/Old.md']);
  });

  it('parses Obsidian PDF fragments, formats embed/quote anchors, and protects __pdf__: virtual tabs', () => {
    const pdfTab = makePdfTabPath('papers/arch.pdf');
    assert.equal(pdfTab, `${PDF_TAB_PREFIX}papers/arch.pdf`);
    assert.equal(isPdfVirtualTab(pdfTab), true);
    assert.equal(isVirtualNoteTab(pdfTab), true);
    assert.equal(parsePdfTabPath(pdfTab), 'papers/arch.pdf');
    assert.equal(parsePdfTabPath('Notes/A.md'), null);

    // Virtual PDF tab is protected from closedStack pollution and follows folder rename/delete
    const tabs = openNoteTab([], pdfTab, { inNewTab: true });
    const closed = closeNoteTab(tabs, pdfTab, pdfTab, ['Notes/A.md']);
    assert.deepEqual(closed.closedStack, ['Notes/A.md']);
    assert.equal(mapPathOnRename(pdfTab, 'papers', 'docs/papers', true), makePdfTabPath('docs/papers/arch.pdf'));
    const prunedPdf = pruneTabsOnDelete(tabs, pdfTab, 'papers', true);
    assert.equal(prunedPdf.tabs.length, 0);
    assert.equal(prunedPdf.activePath, null);

    // Fragment parsing (page, selection ordering normalization, inverted rect normalization, height clamping, search)
    assert.deepEqual(parsePdfFragment('page=3&selection=18,14,12,0&height=420'), {
      page: 3,
      hasExplicitPage: true,
      selection: [12, 0, 18, 14],
      height: 420,
    });
    assert.deepEqual(parsePdfFragment('#page=2&rect=520,710,72,540&search=kv%20cache'), {
      page: 2,
      hasExplicitPage: true,
      rect: [72, 540, 520, 710],
      search: 'kv cache',
    });
    assert.deepEqual(parsePdfFragment('5'), { page: 5, hasExplicitPage: true });
    assert.deepEqual(parsePdfFragment(''), { page: 1, hasExplicitPage: false });

    const target = parsePdfTarget('papers/arch.pdf#page=4&rect=10,20,300,200');
    assert.equal(target.relPath, 'papers/arch.pdf');
    assert.equal(target.parsed.page, 4);
    assert.deepEqual(target.parsed.rect, [10, 20, 300, 200]);

    assert.equal(
      buildPdfFragment({ page: 2, rect: [72.4, 540.2, 520.8, 710.1] }),
      'page=2&rect=72,540,521,710',
    );
    assert.equal(
      formatPdfWikiRef('papers/arch.pdf', { page: 3, selection: [4, 0, 6, 9], embed: true }),
      '![[papers/arch.pdf#page=3&selection=4,0,6,9]]',
    );
    assert.equal(
      formatPdfQuoteCallout('papers/arch.pdf', 3, 'Line one\nLine two', [4, 0, 6, 9]),
      '> [!quote] [[papers/arch.pdf#page=3&selection=4,0,6,9|arch.pdf, p.3]]\n> Line one\n> Line two',
    );
  });

  it('parses and serializes JSON Canvas 1.0 losslessly, computes Bezier geometry, culling, groups, fit, cycles, and canvas drafts/renames', () => {
    const raw = JSON.stringify({
      customTop: { keep: 42 },
      nodes: [
        { id: 'g1', type: 'group', x: 0, y: 0, width: 600, height: 400, label: 'Core', extraGroup: true },
        { id: 't1', type: 'text', x: 40, y: 60, width: 220, height: 120, text: '# Idea', color: '4', customNode: 'ok' },
        { id: 'f1', type: 'file', x: 340, y: 80, width: 220, height: 140, file: 'Notes/Spec.md', subpath: '#API' },
        { id: 'far', type: 'link', x: 5000, y: 5000, width: 240, height: 100, url: 'https://jsoncanvas.org' },
      ],
      edges: [
        { id: 'e1', fromNode: 't1', toNode: 'f1', label: 'references', color: '5', customEdge: 7 },
      ],
    });
    const parsed = parseCanvasJson(raw);
    assert.equal(parsed.error, null);
    assert.equal(parsed.doc.nodes.length, 4);
    assert.equal(parsed.doc.edges.length, 1);

    // Roundtrip preserves unknown top-level, node, and edge fields
    const reserialized = serializeCanvasJson(parsed.doc);
    const reparsed = JSON.parse(reserialized);
    assert.equal(reparsed.customTop.keep, 42);
    assert.equal(reparsed.nodes[0].extraGroup, true);
    assert.equal(reparsed.nodes[1].customNode, 'ok');
    assert.equal(reparsed.edges[0].customEdge, 7);

    // Preset color mapping & custom hex passthrough
    assert.ok(resolveCanvasColor('4')?.startsWith('#'));
    assert.equal(resolveCanvasColor('#123456'), '#123456');

    // Anchor & Bezier geometry
    const [n1, n2] = [parsed.doc.nodes[1], parsed.doc.nodes[2]];
    const sides = chooseBestSides(n1, n2);
    assert.deepEqual(sides, { fromSide: 'right', toSide: 'left' });
    const p1 = getNodeAnchorPoint(n1, 'right');
    const p2 = getNodeAnchorPoint(n2, 'left');
    assert.deepEqual(p1, { x: 260, y: 120 });
    assert.deepEqual(p2, { x: 340, y: 150 });
    const bez = buildBezierEdgePath(p1, 'right', p2, 'left');
    assert.ok(bez.path.startsWith('M 260.0 120.0 C '));
    assert.ok(bez.midX > 260 && bez.midX < 340);

    // Viewport culling keeps visible nodes and skips far nodes
    const vp = { minX: -100, minY: -100, maxX: 800, maxY: 600 };
    assert.equal(isNodeVisibleInViewport(n1, vp, 100), true);
    assert.equal(isNodeVisibleInViewport(parsed.doc.nodes[3], vp, 100), false);

    // Group containment identifies child cards whose centers lie inside the group
    const groupNode = parsed.doc.nodes[0];
    assert.equal(groupNode.type, 'group');
    const inside = findNodesInsideGroup(groupNode, parsed.doc.nodes);
    assert.deepEqual(inside.sort(), ['f1', 't1']);

    // Fit view computes centered finite transform
    const fit = computeFitViewTransform([n1, n2], 1200, 800);
    assert.ok(fit.zoom > 0 && fit.zoom <= 1.25);
    assert.ok(Number.isFinite(fit.panX) && Number.isFinite(fit.panY));

    // Self-cycle check
    assert.equal(isDirectCanvasCycle('Boards/Arch.canvas', 'Boards/Arch.canvas'), true);
    assert.equal(isDirectCanvasCycle('Boards/Arch.canvas', 'Notes/Spec.md'), false);

    // Empty canvas doc & draft creation + inline rename plan
    assert.deepEqual(parseCanvasJson(createDefaultCanvasRaw()).doc, { nodes: [], edges: [] });

    // Schema errors (non-array nodes, duplicate IDs, missing file/fromNode) return non-null error
    assert.ok(parseCanvasJson('{"nodes":"bad"}').error);
    assert.ok(
      parseCanvasJson(
        JSON.stringify({
          nodes: [
            { id: 'dup', type: 'text', x: 0, y: 0, width: 100, height: 100, text: 'a' },
            { id: 'dup', type: 'text', x: 10, y: 10, width: 100, height: 100, text: 'b' },
          ],
          edges: [],
        }),
      ).error,
    );
    assert.ok(
      parseCanvasJson(
        JSON.stringify({
          nodes: [{ id: 'f', type: 'file', x: 0, y: 0, width: 100, height: 100, file: '' }],
          edges: [],
        }),
      ).error,
    );
    assert.ok(
      parseCanvasJson(
        JSON.stringify({
          nodes: [],
          edges: [{ id: 'e', fromNode: 'a', toNode: '' }],
        }),
      ).error,
    );

    resetDraftStoreForTests();
    const draft = createDraft({
      src: 'local',
      vaultId: 'default',
      folder: 'Boards',
      docKind: 'canvas',
      raw: JSON.stringify({
        nodes: [{ id: 'g1', type: 'group', x: 0, y: 0, width: 400, height: 300, label: 'Payment Topology' }],
        edges: [],
      }),
    });
    assert.equal(draft.docKind, 'canvas');
    assert.equal(deriveDraftDefaultSaveTitle(draft, 'Untitled Canvas'), 'Payment Topology');
    assert.equal(stripDraftSaveExtension('Architecture.canvas', 'canvas'), 'Architecture');
    const virtualDet = buildVirtualDraftDetail(draft, 'Untitled Canvas');
    assert.equal(virtualDet.meta.docKind, 'canvas');
    assert.deepEqual(
      planInlineNoteRename({
        rawInput: 'System Map.canvas',
        curPath: 'Boards/Old.canvas',
        curFolder: 'Boards',
        curTitle: 'Old',
        docKind: 'canvas',
        hasMarkdownFrontmatterTitle: false,
      }),
      { kind: 'rename', toPath: 'Boards/System Map.canvas' },
    );
  });
});
