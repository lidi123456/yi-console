import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import {
  computeNoteReplacement,
  extractNoteHeadings,
  findMatchesInDoc,
  findMatchesInString,
  pickNearestMatchIndex,
} from '../src/components/notes/noteSearch.ts';

function makeQuery(overrides = {}) {
  return {
    search: '',
    replace: '',
    caseSensitive: false,
    wholeWord: false,
    regexp: false,
    ...overrides,
  };
}

describe('noteSearch string matching & regex replacement', () => {
  it('supports case-insensitive, case-sensitive, whole-word (with CJK neighbors), and regexp matching', () => {
    const sample = 'Test 100842 密码为100842，编号1008420，test和TESTING';

    const ci = findMatchesInString(sample, makeQuery({ search: 'test' }));
    assert.equal(ci.matches.length, 3);

    const cs = findMatchesInString(sample, makeQuery({ search: 'test', caseSensitive: true }));
    assert.equal(cs.matches.length, 1);

    // Whole word rejects 1008420 while still matching 100842 next to CJK characters
    const ww = findMatchesInString(sample, makeQuery({ search: '100842', wholeWord: true }));
    assert.equal(ww.matches.length, 2);

    const re = findMatchesInString(sample, makeQuery({ search: '100\\d+', regexp: true }));
    assert.equal(re.matches.length, 3);

    const bad = findMatchesInString(sample, makeQuery({ search: '[unclosed', regexp: true }));
    assert.equal(bad.invalid, true);
    assert.equal(bad.matches.length, 0);
  });

  it('guards against zero-length regex infinite loops', () => {
    const res = findMatchesInString('abc', makeQuery({ search: 'a*', regexp: true }));
    assert.equal(res.invalid, false);
    assert.equal(res.matches.length, 1);
    assert.equal(res.matches[0].start, 0);
    assert.equal(res.matches[0].end, 1);
  });

  it('keeps literal replacement in plain mode and expands capture groups, lookbehind, and lookahead in regexp mode', () => {
    assert.equal(
      computeNoteReplacement('100842', makeQuery({ search: '100842', replace: '$1-raw', regexp: false })),
      '$1-raw',
    );
    assert.equal(
      computeNoteReplacement('id=100842', makeQuery({ search: 'id=(\\d+)', replace: 'uid:$1', regexp: true })),
      'uid:100842',
    );

    // Lookbehind `(?<=id=)\d+` with replacement applied after typing replace text
    const lbQuery = makeQuery({ search: '(?<=id=)\\d+', replace: 'NUM_$&', regexp: true });
    const lbHits = findMatchesInString('user id=100842 done', lbQuery);
    assert.equal(lbHits.matches.length, 1);
    assert.equal(
      computeNoteReplacement('100842', lbQuery, lbHits.matches[0].matchContext),
      'NUM_100842',
    );

    // Lookahead `foo(?=bar)`
    const laQuery = makeQuery({ search: 'foo(?=bar)', replace: 'BAZ', regexp: true });
    const laHits = findMatchesInString('foobar foo', laQuery);
    assert.equal(laHits.matches.length, 1);
    assert.equal(computeNoteReplacement('foo', laQuery, laHits.matches[0].matchContext), 'BAZ');

    // Named capture groups
    const namedQuery = makeQuery({ search: '(?<k>[a-z]+)=(\\d+)', replace: '$<k>:$2', regexp: true });
    const namedHits = findMatchesInString('port=8080', namedQuery);
    assert.equal(namedHits.matches.length, 1);
    assert.equal(computeNoteReplacement('port=8080', namedQuery, namedHits.matches[0].matchContext), 'port:8080');
  });
});

describe('noteSearch ProseMirror document matching', () => {
  it('matches text spanning inline marks and locates Mermaid/Math cards in reading order', () => {
    // Minimal ProseMirror-like doc tree: paragraph ("id " + bold "100" + "842"), mermaid card, math card
    const pChildren = [
      { type: { name: 'text' }, isText: true, text: 'id ', nodeSize: 3, descendants() {} },
      { type: { name: 'text' }, isText: true, text: '100', nodeSize: 3, descendants() {} },
      { type: { name: 'text' }, isText: true, text: '842', nodeSize: 3, descendants() {} },
    ];
    const nodes = [
      {
        pos: 0,
        node: {
          type: { name: 'paragraph' },
          isTextblock: true,
          nodeSize: 11,
          descendants(fn) {
            let rel = 0;
            for (const c of pChildren) {
              fn(c, rel);
              rel += c.nodeSize;
            }
          },
        },
      },
      {
        pos: 11,
        node: {
          type: { name: 'noteMermaid' },
          nodeSize: 1,
          attrs: { code: 'sequenceDiagram\n  User->>SSO: login 100842' },
          descendants() {},
        },
      },
      {
        pos: 12,
        node: {
          type: { name: 'noteMath' },
          nodeSize: 1,
          attrs: { tex: 'x = 100842' },
          descendants() {},
        },
      },
    ];
    const fakeDoc = {
      type: { name: 'doc' },
      nodeSize: 15,
      descendants(fn) {
        for (const item of nodes) fn(item.node, item.pos);
      },
    };

    const res = findMatchesInDoc(fakeDoc, makeQuery({ search: '100842' }));
    assert.equal(res.invalid, false);
    assert.equal(res.matches.length, 3);
    assert.deepEqual(res.matches[0], { from: 4, to: 10, kind: 'text' });
    assert.deepEqual(res.matches[1], { from: 11, to: 12, kind: 'card', cardKind: 'mermaid' });
    assert.deepEqual(res.matches[2], { from: 12, to: 13, kind: 'card', cardKind: 'math' });

    assert.equal(pickNearestMatchIndex(res.matches, 0), 0);
    assert.equal(pickNearestMatchIndex(res.matches, 11), 1);
    assert.equal(pickNearestMatchIndex(res.matches, 99), 0);
  });

  it('splits segments across noteWikilink so regex `.+` never spans or deletes inline wikilinks', () => {
    // Paragraph: "see " (rel 0..4) + noteWikilink (rel 4..5, nodeSize 1) + " now" (rel 5..9)
    const pChildren = [
      { type: { name: 'text' }, isText: true, text: 'see ', nodeSize: 4, descendants() {} },
      { type: { name: 'noteWikilink' }, isText: false, nodeSize: 1, attrs: { target: 'Spec' }, descendants() {} },
      { type: { name: 'text' }, isText: true, text: ' now', nodeSize: 4, descendants() {} },
    ];
    const fakeDoc = {
      type: { name: 'doc' },
      nodeSize: 12,
      descendants(fn) {
        fn(
          {
            type: { name: 'paragraph' },
            isTextblock: true,
            nodeSize: 11,
            descendants(cfn) {
              let rel = 0;
              for (const c of pChildren) {
                cfn(c, rel);
                rel += c.nodeSize;
              }
            },
          },
          0,
        );
      },
    };
    const res = findMatchesInDoc(fakeDoc, makeQuery({ search: '.+', regexp: true }));
    assert.equal(res.matches.length, 2);
    // Block content starts at pos 1: "see " is 1..5, wikilink is 5..6 (untouched!), " now" is 6..10
    assert.equal(res.matches[0].from, 1);
    assert.equal(res.matches[0].to, 5);
    assert.equal(res.matches[1].from, 6);
    assert.equal(res.matches[1].to, 10);
  });
});

describe('NoteFloatingToc extractNoteHeadings', () => {
  it('extracts ATX headings in order, strips inline markdown, and skips fenced code blocks', () => {
    const md = [
      '# **Title** with `code`',
      '```bash',
      '# not a heading inside code fence',
      '## also ignored',
      '```',
      '## Section [Link](https://example.com) and [[Target|Alias]]',
      '### Sub heading ###',
    ].join('\n');
    const headings = extractNoteHeadings(md);
    assert.deepEqual(headings, [
      { index: 0, level: 1, text: 'Title with code', line: 1 },
      { index: 1, level: 2, text: 'Section Link and Alias', line: 6 },
      { index: 2, level: 3, text: 'Sub heading', line: 7 },
    ]);
  });
});
