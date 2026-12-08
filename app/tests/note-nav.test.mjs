import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  ancestorFolders,
  buildNoteTree,
  collectTreeFolderPaths,
  computeMovedNotePath,
  groupNotesByTime,
} from '../src/components/notes/noteNav.ts';

function makeNote(overrides) {
  return {
    vaultId: 'default',
    path: 'Root.md',
    folder: '',
    title: 'Root',
    excerpt: '',
    pinned: false,
    tags: [],
    checksDone: 0,
    checksTotal: 0,
    createdAt: 1_700_000_000_000,
    updatedAt: 1_700_000_000_000,
    sizeBytes: 120,
    etag: '1:abc',
    sessions: [],
    inTrash: false,
    ...overrides,
  };
}

test('buildNoteTree nests folders and notes, keeps empty folders when unfiltered, and prunes when filtered', () => {
  const folders = [
    {
      path: 'Projects',
      name: 'Projects',
      noteCount: 1,
      children: [
        { path: 'Projects/Alpha', name: 'Alpha', noteCount: 1, children: [] },
        { path: 'Projects/EmptySub', name: 'EmptySub', noteCount: 0, children: [] },
      ],
    },
    { path: 'Archive', name: 'Archive', noteCount: 0, children: [] },
  ];
  const notes = [
    makeNote({ path: 'Welcome.md', folder: '', title: 'Welcome', pinned: true, updatedAt: 200 }),
    makeNote({ path: 'Scratch.md', folder: '', title: 'Scratch', updatedAt: 300 }),
    makeNote({ path: 'Projects/Alpha/Spec.md', folder: 'Projects/Alpha', title: 'Spec', updatedAt: 500 }),
  ];

  const full = buildNoteTree(folders, notes, 'updated', true);
  assert.deepEqual(
    full.pinned.map((n) => n.path),
    ['Welcome.md'],
  );
  assert.deepEqual(
    full.rootNotes.map((n) => n.path),
    ['Scratch.md', 'Welcome.md'],
  );
  assert.deepEqual(
    full.folders.map((f) => f.path),
    ['Archive', 'Projects'],
  );
  assert.equal(full.folders[0].totalCount, 0);
  assert.equal(full.folders[1].totalCount, 1);
  assert.deepEqual(
    full.folders[1].subfolders.map((s) => `${s.path}:${s.totalCount}`),
    ['Projects/Alpha:1', 'Projects/EmptySub:0'],
  );
  assert.deepEqual(collectTreeFolderPaths(full.folders), [
    'Archive',
    'Projects',
    'Projects/Alpha',
    'Projects/EmptySub',
  ]);

  // Filtered view hides empty folders cleanly
  const pruned = buildNoteTree(folders, [notes[2]], 'updated', false);
  assert.deepEqual(collectTreeFolderPaths(pruned.folders), ['Projects', 'Projects/Alpha']);
});

test('ancestorFolders and computeMovedNotePath handle root, nested paths, and no-op moves', () => {
  assert.deepEqual(ancestorFolders('Welcome.md'), []);
  assert.deepEqual(ancestorFolders('Projects/Alpha/Spec.md'), ['Projects', 'Projects/Alpha']);

  assert.equal(computeMovedNotePath('Root.md', 'Projects/Alpha'), 'Projects/Alpha/Root.md');
  assert.equal(computeMovedNotePath('Projects/Alpha/Spec.md', ''), 'Spec.md');
  assert.equal(computeMovedNotePath('Projects/Alpha/Spec.md', 'Work'), 'Work/Spec.md');
  assert.equal(computeMovedNotePath('Projects/Alpha/Spec.md', 'Projects/Alpha'), null);
  assert.equal(computeMovedNotePath('Root.md', ''), null);
});

test('groupNotesByTime buckets chronologically and collapses non-pinned notes for title sort', () => {
  const now = new Date(2026, 11, 7, 15, 30, 0).getTime(); // Dec 7, 2026 15:30 local
  const day = 86_400_000;
  const notes = [
    makeNote({ path: 'Pin.md', title: 'Pin', pinned: true, updatedAt: now - 40 * day }),
    makeNote({ path: 'Today.md', title: 'Today', updatedAt: now - 1000 }),
    makeNote({ path: 'Week.md', title: 'Week', updatedAt: now - 3 * day }),
    makeNote({ path: 'Month.md', title: 'Month', updatedAt: now - 15 * day }),
    makeNote({ path: 'Old.md', title: 'Old', updatedAt: now - 60 * day }),
  ];

  const grouped = groupNotesByTime(notes, 'updated', now);
  assert.deepEqual(
    grouped.map((g) => [g.key, g.notes.map((n) => n.path)]),
    [
      ['pinned', ['Pin.md']],
      ['today', ['Today.md']],
      ['last7d', ['Week.md']],
      ['last30d', ['Month.md']],
      ['older', ['Old.md']],
    ],
  );

  const byTitle = groupNotesByTime(notes, 'title', now);
  assert.deepEqual(
    byTitle.map((g) => g.key),
    ['pinned', 'all'],
  );
  assert.equal(byTitle[1].notes.length, 4);
});
