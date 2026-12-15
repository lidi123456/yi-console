import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { Marked } from 'marked';
import { createMathMarkdownExtensions } from '../src/mathMarkdown.ts';
import { countDiffLines, diffLines } from '../src/diffLines.ts';
import { isToolFailed, parseOutput } from '../src/toolOutput.ts';

describe('singleton Marked with dynamic math render context', () => {
  test('isolates marker and maths across consecutive parses without closure leakage', () => {
    let active = null;
    const singleton = new Marked(
      { gfm: true, breaks: true },
      createMathMarkdownExtensions(() => {
        if (!active) throw new Error('missing active ctx');
        return active;
      }),
    );

    const run = (src, marker) => {
      const maths = [];
      const prev = active;
      active = { marker, maths };
      try {
        const html = singleton.parse(src, { async: false });
        return { html, maths };
      } finally {
        active = prev;
      }
    };

    const r1 = run('Inline $a + b$ and block:\n\n$$\nx^2 + y^2 = z^2\n$$\n', 'marker-1');
    const r2 = run('Second $E = mc^2$ only.', 'marker-2');
    const r3 = run('Plain prose without math.', 'marker-3');

    assert.equal(r1.maths.length, 2);
    assert.equal(r1.maths[0].tex, 'a + b');
    assert.equal(r1.maths[1].tex, 'x^2 + y^2 = z^2');
    assert.match(r1.html, /data-math="marker-1" data-index="0"/);
    assert.match(r1.html, /data-math="marker-1" data-index="1"/);
    assert.doesNotMatch(r1.html, /marker-2/);

    assert.equal(r2.maths.length, 1);
    assert.equal(r2.maths[0].tex, 'E = mc^2');
    assert.match(r2.html, /data-math="marker-2" data-index="0"/);
    assert.doesNotMatch(r2.html, /marker-1/);

    assert.equal(r3.maths.length, 0);
    assert.doesNotMatch(r3.html, /data-math=/);
  });
});

describe('countDiffLines matches diffLines add/del counts', () => {
  const cases = [
    {
      name: 'unified diff with multiple hunks and no-newline marker',
      diff: {
        path: 'src/a.ts',
        unified: [
          'diff --git a/src/a.ts b/src/a.ts',
          'index 1111111..2222222 100644',
          '--- a/src/a.ts',
          '+++ b/src/a.ts',
          '@@ -1,3 +1,4 @@',
          ' const a = 1;',
          '-const b = 2;',
          '+const b = 20;',
          '+const c = 30;',
          ' export { a, b };',
          '\\ No newline at end of file',
        ].join('\n') + '\n',
      },
    },
    {
      name: 'headerless synthetic unified diff',
      diff: {
        path: 'src/b.ts',
        unified: '-old1\n-old2\n+new1\n context',
      },
    },
    {
      name: 'pure new file (no oldText, with trailing newline)',
      diff: {
        path: 'src/new.ts',
        newText: 'line1\nline2\nline3\n',
      },
    },
    {
      name: 'pure new file (no oldText, without trailing newline)',
      diff: {
        path: 'src/new2.ts',
        newText: 'line1\nline2',
      },
    },
    {
      name: 'pure deleted file (no newText)',
      diff: {
        path: 'src/del.ts',
        oldText: 'gone1\ngone2\ngone3',
      },
    },
    {
      name: 'identical oldText and newText',
      diff: {
        path: 'src/same.ts',
        oldText: 'same\nlines\n',
        newText: 'same\nlines\n',
      },
    },
    {
      name: 'modified oldText and newText',
      diff: {
        path: 'src/edit.ts',
        oldText: 'alpha\nbeta\ngamma\ndelta\n',
        newText: 'alpha\nBETA\ngamma\ndelta\nepsilon\n',
      },
    },
  ];

  for (const tc of cases) {
    test(tc.name, () => {
      const full = diffLines(tc.diff);
      const expected = {
        add: full.filter((l) => l.t === 'add').length,
        del: full.filter((l) => l.t === 'del').length,
      };
      assert.deepEqual(countDiffLines(tc.diff), expected);
    });
  }
});

describe('isToolFailed matches parseOutput across boundary cases', () => {
  const outputs = [
    { name: 'empty output', raw: '' },
    { name: 'plain success output', raw: 'all tests passed\n' },
    { name: 'mid-line exit code aligned to -48 slice boundary (must NOT false-positive)', raw: `${'x'.repeat(20)}exit code: 1${' '.repeat(36)}` },
    { name: 'mid-line exit code without newline at end (must NOT false-positive)', raw: `${'a'.repeat(80)}exit code: 1` },
    { name: 'trailing exit code followed by >48 chars of whitespace (must NOT miss)', raw: `stderr output\nexit code: 2${' \t\n'.repeat(30)}` },
    { name: 'JSON wrapped exitCode with >16 leading spaces (must NOT miss)', raw: `${' '.repeat(32)}{"stdout":"fail","exitCode":1}` },
    { name: 'JSON wrapped exitCode 0 with >16 leading spaces', raw: `${' '.repeat(32)}{"stdout":"ok","exitCode":0}` },
    { name: 'JSON string wrapped trailing exit code with >16 leading spaces', raw: `${' '.repeat(24)}"boom\\nexit code: 127\\n"` },
    { name: 'Kiro items Text wrapper with exit code', raw: `${' '.repeat(20)}{"items":[{"Text":"exit code: 1\\nfailed"}]}` },
    { name: 'head exit code 0 followed by trailing exit code 1 (head wins)', raw: 'exit code: 0\nsome text\nexit code: 1' },
    { name: 'head negative exit code', raw: 'exit code: -1\nsignal killed' },
    { name: 'single-line exit code 1', raw: 'exit code: 1' },
    { name: 'large 64 KiB JSON without exitCode', raw: `{"content":"${'y'.repeat(65536)}"}` },
  ];

  for (const tc of outputs) {
    test(tc.name, () => {
      const expected = (parseOutput(tc.raw).exitCode ?? 0) !== 0;
      const actual = isToolFailed({ result: { output: tc.raw } });
      assert.equal(actual, expected);
    });
  }

  test('explicit result.isError and desktop failed status short-circuit to true', () => {
    assert.equal(isToolFailed({ result: { isError: true, output: 'ok' } }), true);
    assert.equal(isToolFailed({ desktop: { status: 'failed' } }), true);
  });
});
