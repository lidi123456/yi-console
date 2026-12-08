import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import {
  closeNoteTab,
  closeOtherNoteTabs,
  closeRightNoteTabs,
  computeNoteStats,
  emptyHistory,
  mapPathOnRename,
  openNoteTab,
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
  BUILTIN_TEMPLATES,
  discoverVaultTemplates,
  expandTemplateVars,
} from '../src/components/notes/noteTemplates.ts';
import {
  markdownToTiptapDoc,
  tiptapDocToMarkdown,
} from '../src/components/notes/noteMarkdown.ts';
import { highlightSearchMatches } from '../src/components/notes/noteSearch.ts';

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

    // Opening D without inNewTab replaces unpinned active tab A, but never replaces pinned C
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
