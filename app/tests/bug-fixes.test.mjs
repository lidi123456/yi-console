import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { buildChartBuckets, buildHeatmapGrid, isValidDay, mergeHostStats, shiftDay } from '../src/statsCore.ts';
import { markdownToTiptapDoc, tiptapDocToMarkdown } from '../src/components/notes/noteMarkdown.ts';
import { splitFrontmatter } from '../src/components/notes/noteDiff.ts';
import { isUnsafeCssStyle, normalizeCssForFilter } from '../src/cssFilter.ts';
import { diffLines } from '../src/diffLines.ts';
import { decodeRelPath, resolvePath } from '../src/previewPath.ts';

describe('bug-fix regressions', () => {
  test('BUG-04: CSS filter blocks hex escapes, CRLF escapes, bad-string newlines, and comment smuggling inside strings or escapes', () => {
    assert.equal(isUnsafeCssStyle('background-image: \\75rl(https://evil.test/a.png)'), true);
    assert.equal(isUnsafeCssStyle('background-image: \\75\r\nrl(https://evil.test/crlf.png)'), true);
    assert.equal(
      isUnsafeCssStyle("a:'\n;b:'/*';background-image:\\75rl(https://evil.example/p)"),
      true,
      'unescaped newline inside CSS string (<bad-string-token>) must reset quote state',
    );
    assert.equal(
      isUnsafeCssStyle('--x:"\\41\n/*";background-image:\\75rl("https://evil.test/hex-nl")'),
      true,
      'hex escape consuming trailing newline inside CSS string must not desync comment state',
    );
    assert.equal(
      isUnsafeCssStyle("--a: '/*'; background-image: url(https://evil.test/smuggle.png); --b: '*/'"),
      true,
      'quoted /*...*/ must not hide url()',
    );
    assert.equal(
      isUnsafeCssStyle('--a: \\2f\\2a; background-image: url(https://evil.test/esc-comment.png); --b: \\2a\\2f'),
      true,
      'escaped \\2f\\2a must not form a comment that hides url()',
    );
    assert.equal(isUnsafeCssStyle('background: u/*split*/rl(https://evil.test/comment.png)'), true);
    assert.equal(isUnsafeCssStyle('color: red; font-weight: 600;'), false);
    assert.ok(normalizeCssForFilter('\\75\r\nrl(x)').includes('url(x)'));
  });

  test('BUG-12: stats monthly, weekly, and heatmap loops handle year 9999, pure-future ranges, and 2-digit years', () => {
    const merged = mergeHostStats([]);

    // Monthly range spanning 8000+ years finishes fast and keeps the most recent window up to today
    const t0 = Date.now();
    const resMonth = buildChartBuckets(
      merged,
      { preset: 'custom', from: '1900-01-01', to: '9999-12-31' },
      'tokens',
      '2026-12-09',
    );
    const elapsedMonth = Date.now() - t0;
    assert.equal(resMonth.granularity, 'month');
    assert.ok(elapsedMonth < 500, `monthly loop took ${elapsedMonth}ms`);
    assert.ok(resMonth.buckets.length <= 120, `expected <=120 monthly buckets, got ${resMonth.buckets.length}`);
    assert.equal(resMonth.buckets[resMonth.buckets.length - 1]?.key, '2026-12');

    // Pure-future >10y range caps to 120 monthly buckets instead of collapsing to 1
    const resFuture = buildChartBuckets(
      merged,
      { preset: 'custom', from: '2050-01-01', to: '2080-12-31' },
      'tokens',
      '2026-12-09',
    );
    assert.equal(resFuture.granularity, 'month');
    assert.equal(resFuture.buckets.length, 120);

    // Weekly range at the end of year 9999 (string compare would spin ~13.9M times on "10000-01-03" <= "9999-12-31")
    const t1 = Date.now();
    const resWeek = buildChartBuckets(
      merged,
      { preset: 'custom', from: '9999-10-01', to: '9999-12-31' },
      'tokens',
      '2026-12-09',
    );
    const elapsedWeek = Date.now() - t1;
    assert.equal(resWeek.granularity, 'week');
    assert.ok(elapsedWeek < 500, `weekly loop took ${elapsedWeek}ms`);
    assert.ok(resWeek.buckets.length > 0 && resWeek.buckets.length <= 80);

    // 2-digit and 3-digit years preserve exact year (not mapped to 1900-1999)
    assert.equal(isValidDay('0050-06-15'), true);
    assert.equal(shiftDay('0050-01-01', -1), '0049-12-31');
    assert.equal(shiftDay('1000-01-01', -2), '0999-12-30');

    // Heatmap grid handles year 9999 cleanly without string-compare future glitches
    const grid = buildHeatmapGrid(null, 365, '9999-12-31');
    assert.ok(grid.weeks >= 52 && grid.weeks <= 54);
    const y10k = grid.cells.find((c) => c.day === '10000-01-01');
    if (y10k) assert.equal(y10k.future, true);
  });

  test('BUG-20: noteMarkdown preserves <br>, nested ordered bullets, nested task lists, code fence blank lines, leading HR, and noteDiff splitFrontmatter', () => {
    const tableDoc = markdownToTiptapDoc('| A | B |\n| --- | --- |\n| x | FirstLine<br>SecondLine |\n');
    const cellJson = JSON.stringify(tableDoc);
    assert.ok(cellJson.includes('"type":"hardBreak"'), 'expected <br> parsed as hardBreak');
    assert.ok(!cellJson.includes('<br>'), 'expected no literal <br> text');

    const listMd = '1. Parent item\n   - Nested bullet child\n';
    const listOut = tiptapDocToMarkdown(markdownToTiptapDoc(listMd));
    assert.ok(listOut.includes('   - Nested bullet child'), `expected 3-space indent, got:\n${listOut}`);
    const listReload = tiptapDocToMarkdown(markdownToTiptapDoc(listOut));
    assert.ok(listReload.includes('   - Nested bullet child'), `expected nested bullet preserved after reload, got:\n${listReload}`);

    // Nested task list must use 2-space indent (not 6-space code-block indent) and roundtrip cleanly
    const taskMd = '- [ ] Parent task\n  - [x] Nested child task\n';
    const taskOut = tiptapDocToMarkdown(markdownToTiptapDoc(taskMd));
    assert.ok(taskOut.includes('  - [x] Nested child task'), `expected 2-space task indent, got:\n${taskOut}`);
    assert.ok(!taskOut.includes('      - [x]'), `unexpected 6-space code-block indent in:\n${taskOut}`);
    const taskReload = tiptapDocToMarkdown(markdownToTiptapDoc(taskOut));
    assert.ok(taskReload.includes('  - [x] Nested child task'), `nested task broken after reload:\n${taskReload}`);

    const codeMd = '```python\ndef a():\n    return 1\n\n\ndef b():\n    return 2\n```\n';
    const codeOut = tiptapDocToMarkdown(markdownToTiptapDoc(codeMd));
    assert.ok(codeOut.includes('return 1\n\n\ndef b():'), `expected double blank line inside python fence, got:\n${codeOut}`);

    const hrMd = '***\n\n# Section One\n\nBody text.\n\n---\n\nFooter.\n';
    const hrOut = tiptapDocToMarkdown(markdownToTiptapDoc(hrMd));
    assert.ok(hrOut.startsWith('***\n'), `expected leading horizontalRule serialized as ***, got:\n${hrOut}`);

    // Frontend noteDiff splitFrontmatter must not swallow body between two horizontal rules (with or without comments/headings)
    const hrDoc = '---\n\n# Section One\n\nBody text.\n\n---\n\nFooter.\n';
    assert.equal(splitFrontmatter(hrDoc).prefix, '');
    assert.equal(splitFrontmatter(hrDoc).body, hrDoc);
    const hrHeadingOnly = '---\n# Section Title\n---\nBody\n';
    assert.equal(splitFrontmatter(hrHeadingOnly).prefix, '');
    assert.equal(splitFrontmatter(hrHeadingOnly).body, hrHeadingOnly);
    const hrBlankOnly = '---\n\n---\nBody\n';
    assert.equal(splitFrontmatter(hrBlankOnly).prefix, '');
    assert.equal(splitFrontmatter(hrBlankOnly).body, hrBlankOnly);

    // Real YAML frontmatter still splits properly (including UTF-8 BOM and Unicode/CJK keys)
    const realFm = '\uFEFF---\ntitle: Spec\ntags:\n  - a\n---\nBody\n';
    const splitFm = splitFrontmatter(realFm);
    assert.ok(splitFm.prefix.includes('title: Spec'));
    assert.equal(splitFm.body, 'Body\n');
    const cjkFm = '---\n\u6807\u7b7e: \u8bbe\u8ba1\n---\nBody\n';
    const splitCjk = splitFrontmatter(cjkFm);
    assert.ok(splitCjk.prefix.includes('\u6807\u7b7e: \u8bbe\u8ba1'));
    assert.equal(splitCjk.body, 'Body\n');
  });

  test('BUG-27: diffLines parses in-hunk ---/+++ as del/add, skips git extended headers, and handles multi-file and CRLF unified diffs', () => {
    const gitDiff = [
      'diff --git a/doc.md b/doc.md',
      'new file mode 100644',
      'index 0000000..1234567',
      '--- a/doc.md',
      '+++ b/doc.md',
      '@@ -1,3 +1,3 @@',
      ' title',
      '----',
      '++++',
      ' end',
      '',
    ].join('\n');
    const lines = diffLines({ path: 'doc.md', unified: gitDiff });
    assert.equal(lines.some((l) => l.text.startsWith('index ') || l.text.startsWith('new file mode')), false);
    const delHr = lines.find((l) => l.t === 'del');
    const addHr = lines.find((l) => l.t === 'add');
    assert.equal(delHr?.text, '---');
    assert.equal(addHr?.text, '+++');

    // Non-git multi-file unified diff (no `diff --git` between files)
    const multi = [
      '--- a.txt',
      '+++ a.txt',
      '@@ -1,1 +1,1 @@',
      '-old',
      '+new',
      '--- b.txt',
      '+++ b.txt',
      '@@ -1 +1 @@',
      '----',
      '++++',
      '',
    ].join('\n');
    const mlines = diffLines({ path: 'multi', unified: multi });
    assert.equal(mlines.filter((l) => l.t === 'hunk' && l.text === '--- b.txt').length, 1);
    assert.equal(mlines.filter((l) => l.t === 'hunk' && l.text === '+++ b.txt').length, 1);
    assert.equal(mlines.filter((l) => l.t === 'del' && l.text === '---').length, 1);
    assert.equal(mlines.filter((l) => l.t === 'add' && l.text === '+++').length, 1);

    // CRLF unified diff with blank context line must not truncate subsequent del/add lines
    const crlf = [
      'diff --git a/win.txt b/win.txt',
      '--- a/win.txt',
      '+++ b/win.txt',
      '@@ -1,4 +1,4 @@',
      ' first',
      '',
      '-old_after_blank',
      '+new_after_blank',
      ' last',
    ].join('\r\n');
    const clines = diffLines({ path: 'win.txt', unified: crlf });
    assert.equal(clines.find((l) => l.t === 'del')?.text, 'old_after_blank');
    assert.equal(clines.find((l) => l.t === 'add')?.text, 'new_after_blank');
  });

  test('BUG-32: decodeRelPath avoids URIError and resolvePath preserves UNC, Windows drives, and workspace root', () => {
    assert.equal(decodeRelPath('report%20100%.md#sec'), 'report 100%.md');
    assert.equal(decodeRelPath('a%20%FF.md'), 'a %FF.md');
    assert.equal(decodeRelPath('a%20b/100%25.png?raw=1'), 'a b/100%.png');
    assert.equal(resolvePath('C:\\repo\\docs', '/assets/logo.png', 'C:\\repo'), 'C:\\repo\\assets\\logo.png');
    assert.equal(resolvePath('C:\\proj', '../../escape.txt'), 'C:\\escape.txt');
    assert.equal(resolvePath('\\\\server\\share\\docs', '../img/a.png'), '\\\\server\\share\\img\\a.png');
    assert.equal(resolvePath('\\\\server\\share\\docs', '../../../root.txt'), '\\\\server\\share\\root.txt');
    assert.equal(resolvePath('/home/u/repo/docs', '/img/a.png', '/home/u/repo'), '/home/u/repo/img/a.png');
  });
});
