import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';
import {
  extractCheckboxes,
  partitionSessionNotes,
  sessionNoteKind,
  stripDuplicateLeadingHeading,
} from '../src/components/notes/sessionNotesModel.ts';

function makeMeta(overrides = {}) {
  return {
    vaultId: 'v1',
    path: 'Notes/Spec.md',
    folder: 'Notes',
    title: 'Spec',
    excerpt: '',
    pinned: false,
    tags: [],
    checksDone: 0,
    checksTotal: 0,
    createdAt: 1000,
    updatedAt: 2000,
    sizeBytes: 512,
    etag: 'e1',
    sessions: [],
    inTrash: false,
    ...overrides,
  };
}

function makeLink(overrides = {}) {
  return {
    id: 'l-1',
    vaultId: 'v1',
    relPath: 'Notes/Spec.md',
    hostId: 'local',
    sessionId: 's-1',
    role: 'artifact',
    titleSnapshot: 'Spec',
    toolSnapshot: 'claude',
    createdAt: 1000,
    ...overrides,
  };
}

describe('sessionNotesModel', () => {
  test('stripDuplicateLeadingHeading removes exact duplicate H1 and extracts parenthetical or separated suffix as subtitle', () => {
    const exact = stripDuplicateLeadingHeading('# Slash Plan\n\n## 1. Context\nHello', 'Slash Plan');
    assert.equal(exact.subtitle, null);
    assert.equal(exact.displayBody, '## 1. Context\nHello');

    const paren = stripDuplicateLeadingHeading(
      '# Slash Plan (v4 - Approved after 4 reviews)\n\n## 1. Background\nBody',
      'Slash Plan',
    );
    assert.equal(paren.subtitle, 'v4 - Approved after 4 reviews');
    assert.equal(paren.displayBody, '## 1. Background\nBody');

    const sep = stripDuplicateLeadingHeading('# Slash Plan — Draft v2\nBody line', 'Slash Plan');
    assert.equal(sep.subtitle, 'Draft v2');
    assert.equal(sep.displayBody, 'Body line');

    const distinct = stripDuplicateLeadingHeading('# Different Heading\nBody', 'Slash Plan');
    assert.equal(distinct.subtitle, null);
    assert.equal(distinct.displayBody, '# Different Heading\nBody');
  });

  test('extractCheckboxes matches nested fence char/length rules and blockquote prefixes like backend count_checks', () => {
    const body = [
      '## Checklist',
      '- [x] Verified desktop layout',
      '> - [ ] Quoted acceptance task',
      '````md',
      '```',
      '- [ ] Ignored inside 4-backtick fence even after 3-backtick line',
      '~~~',
      '- [ ] Still inside 4-backtick fence after tilde line',
      '```` info-not-closing',
      '- [ ] Still inside because closing fence had trailing text',
      '````',
      '1. [X] Cleaned temp dir',
    ].join('\n');
    const items = extractCheckboxes(body, 4);
    assert.deepEqual(items, [
      { line: 6, checked: true, text: 'Verified desktop layout' },
      { line: 7, checked: false, text: 'Quoted acceptance task' },
      { line: 16, checked: true, text: 'Cleaned temp dir' },
    ]);
  });

  test('partitionSessionNotes ignores hidden kindFilter during search and never searches missing note by session titleSnapshot', () => {
    const linked = [
      { link: makeLink({ id: 'l1', relPath: 'AI Artifacts/Plan.md', role: 'artifact' }), note: makeMeta({ path: 'AI Artifacts/Plan.md', title: 'Plan' }) },
      { link: makeLink({ id: 'l2', relPath: 'AI Artifacts/Proto.html', role: 'artifact' }), note: makeMeta({ path: 'AI Artifacts/Proto.html', title: 'Proto', docKind: 'html' }) },
      { link: makeLink({ id: 'l3', relPath: 'Bench/Perf.ipynb', role: 'artifact' }), note: makeMeta({ path: 'Bench/Perf.ipynb', title: 'Perf', docKind: 'notebook' }) },
      { link: makeLink({ id: 'l4', relPath: 'Arch/Flow.canvas', role: 'ref' }), note: makeMeta({ path: 'Arch/Flow.canvas', title: 'Flow', docKind: 'canvas' }) },
      { link: makeLink({ id: 'l5', relPath: 'Deleted/Gone.md', role: 'ref', titleSnapshot: 'Current Session Title' }), note: null },
    ];
    const vault = [
      ...linked.filter((x) => x.note).map((x) => x.note),
      makeMeta({ path: 'Design/Shell.md', title: 'Shell Guide', project: 'yi-console', updatedAt: 5000 }),
      makeMeta({ path: '.trash/Old.md', title: 'Old Deleted', inTrash: true, updatedAt: 9000 }),
    ];

    const all = partitionSessionNotes(linked, vault, '', 'all', 'yi-console');
    assert.equal(all.showGroups, true);
    assert.equal(all.artifacts.length, 3);
    assert.equal(all.references.length, 2);
    assert.deepEqual(all.availableKinds, ['markdown', 'html', 'notebook', 'canvas']);
    assert.equal(all.recentSuggestions.length, 0);

    const htmlOnly = partitionSessionNotes(linked, vault, '', 'html', 'yi-console');
    assert.equal(htmlOnly.filteredLinked.length, 1);
    assert.equal(htmlOnly.filteredLinked[0].note?.title, 'Proto');

    // Non-empty search bypasses kindFilter so linked Markdown notes remain findable while kindFilter='html'
    const searchCrossKind = partitionSessionNotes(linked, vault, 'plan', 'html', 'yi-console');
    assert.equal(searchCrossKind.filteredLinked.length, 1);
    assert.equal(searchCrossKind.filteredLinked[0].note?.title, 'Plan');

    // Missing note must match its relPath ('Gone.md'), NOT its session titleSnapshot ('Current Session Title')
    const searchBySessionTitle = partitionSessionNotes(linked, vault, 'Current Session Title', 'all', 'yi-console');
    assert.equal(searchBySessionTitle.filteredLinked.length, 0);
    const searchByRelPath = partitionSessionNotes(linked, vault, 'Gone.md', 'all', 'yi-console');
    assert.equal(searchByRelPath.filteredLinked.length, 1);

    const search = partitionSessionNotes(linked, vault, 'shell', 'all', 'yi-console');
    assert.equal(search.filteredLinked.length, 0);
    assert.equal(search.vaultMatches.length, 1);
    assert.equal(search.vaultMatches[0].title, 'Shell Guide');

    // Single-note fallback surfaces up to 3 unlinked recent suggestions (excluding trashed notes)
    const single = partitionSessionNotes([linked[0]], vault, '', 'all', 'yi-console');
    assert.equal(single.showGroups, false);
    assert.equal(single.recentSuggestions.length, 3);
    assert.equal(single.recentSuggestions[0].title, 'Shell Guide');
    assert.ok(single.recentSuggestions.every((n) => !n.inTrash));
  });

  test('sessionNoteKind classifies markdown, html, notebook, and canvas consistently', () => {
    assert.equal(sessionNoteKind(null, 'a.md'), 'markdown');
    assert.equal(sessionNoteKind(null, 'a.html'), 'html');
    assert.equal(sessionNoteKind(null, 'a.ipynb'), 'notebook');
    assert.equal(sessionNoteKind(null, 'a.canvas'), 'canvas');
  });

  test('SessionNotesTab enforces Escape overlay guards, non-focusing citations, etag cache checks, keyboard row safety, and archived status', () => {
    const src = fs.readFileSync(
      path.resolve(import.meta.dirname, '../src/components/notes/SessionNotesTab.tsx'),
      'utf8',
    );
    assert.ok(src.includes('sn-workbench'), 'SessionNotesTab must render .sn-workbench master-detail shell');
    assert.ok(src.includes('notes.links.remove'), 'SessionNotesTab must support unlinking notes');
    assert.ok(src.includes('handleBatchCite'), 'SessionNotesTab must support batch citation');
    assert.ok(src.includes('HIGHER_OVERLAY_SELECTOR') && src.includes('e.defaultPrevented'), 'Escape handler must yield to higher overlays and defaultPrevented');
    assert.ok(src.includes('{ focus: false }'), 'Citations inside open modal must pass { focus: false }');
    assert.ok(src.includes('cached.meta.etag !== expectedEtag'), 'Detail cache must validate etag before reuse');
    assert.ok(!src.includes('link.titleSnapshot'), 'Session titleSnapshot must never be rendered as a note title');
    assert.ok(src.includes('if (e.target !== e.currentTarget) return;'), 'Row onKeyDown must not hijack child checkbox/button events');
    assert.ok(src.includes("status === 'archived'") && src.includes("t('statusArchived')"), 'Archived status must be handled');
    assert.ok(
      src.includes('forceReloadActive: true') && src.includes('detailCacheRef.current.delete(activeKeyRef.current)'),
      'Conflict reload must bypass cached etag and re-fetch live file from disk',
    );
  });
});
