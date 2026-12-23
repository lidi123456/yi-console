import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { buildBreadcrumbItems } from '../src/breadcrumbPaths.ts';

const srcDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../src');

describe('Breadcrumbs path resolution', () => {
  test('resolves workspace-relative paths on Windows and POSIX', () => {
    assert.deepEqual(buildBreadcrumbItems('D:\\repo\\sites', 'D:\\repo\\sites\\src\\app.ts'), [
      { label: 'sites', dir: 'D:\\repo\\sites', isCurrent: false },
      { label: 'src', dir: 'D:\\repo\\sites\\src', isCurrent: false },
      { label: 'app.ts', dir: null, isCurrent: true },
    ]);

    assert.deepEqual(buildBreadcrumbItems('/work/proj', '/work/proj/a/b/c.md'), [
      { label: 'proj', dir: '/work/proj', isCurrent: false },
      { label: 'a', dir: '/work/proj/a', isCurrent: false },
      { label: 'b', dir: '/work/proj/a/b', isCurrent: false },
      { label: 'c.md', dir: null, isCurrent: true },
    ]);
  });

  test('resolves external Windows drive paths with clickable parent dirs and trailing slash on drive root', () => {
    assert.deepEqual(
      buildBreadcrumbItems(
        'D:\\work\\sites-standalone',
        'C:\\Users\\windows\\Downloads\\翻译文件\\百度OCR接入评估-压缩实施.zip',
      ),
      [
        { label: 'C:', dir: 'C:\\', isCurrent: false },
        { label: 'Users', dir: 'C:\\Users', isCurrent: false },
        { label: 'windows', dir: 'C:\\Users\\windows', isCurrent: false },
        { label: 'Downloads', dir: 'C:\\Users\\windows\\Downloads', isCurrent: false },
        { label: '翻译文件', dir: 'C:\\Users\\windows\\Downloads\\翻译文件', isCurrent: false },
        { label: '百度OCR接入评估-压缩实施.zip', dir: null, isCurrent: true },
      ],
    );

    assert.deepEqual(buildBreadcrumbItems('D:\\work', 'C:/Temp/archive.zip'), [
      { label: 'C:', dir: 'C:/', isCurrent: false },
      { label: 'Temp', dir: 'C:/Temp', isCurrent: false },
      { label: 'archive.zip', dir: null, isCurrent: true },
    ]);
  });

  test('resolves external Windows UNC and POSIX absolute paths', () => {
    assert.deepEqual(buildBreadcrumbItems('D:\\work', '\\\\filesrv\\shared\\drop\\pkg.zip'), [
      { label: '\\\\filesrv\\shared', dir: '\\\\filesrv\\shared\\', isCurrent: false },
      { label: 'drop', dir: '\\\\filesrv\\shared\\drop', isCurrent: false },
      { label: 'pkg.zip', dir: null, isCurrent: true },
    ]);

    assert.deepEqual(buildBreadcrumbItems('/work/proj', '/Users/alice/Downloads/pkg.zip'), [
      { label: '/', dir: '/', isCurrent: false },
      { label: 'Users', dir: '/Users', isCurrent: false },
      { label: 'alice', dir: '/Users/alice', isCurrent: false },
      { label: 'Downloads', dir: '/Users/alice/Downloads', isCurrent: false },
      { label: 'pkg.zip', dir: null, isCurrent: true },
    ]);

    // External POSIX root-level file keeps clickable `/` parent directory
    assert.deepEqual(buildBreadcrumbItems('/work/proj', '/archive.zip'), [
      { label: '/', dir: '/', isCurrent: false },
      { label: 'archive.zip', dir: null, isCurrent: true },
    ]);
  });

  test('preserves POSIX root `/` workspace and keeps current item dir null', () => {
    assert.deepEqual(buildBreadcrumbItems('/', '/etc/hosts'), [
      { label: '/', dir: '/', isCurrent: false },
      { label: 'etc', dir: '/etc', isCurrent: false },
      { label: 'hosts', dir: null, isCurrent: true },
    ]);
    assert.deepEqual(buildBreadcrumbItems('/', '/archive.zip'), [
      { label: '/', dir: '/', isCurrent: false },
      { label: 'archive.zip', dir: null, isCurrent: true },
    ]);
    assert.deepEqual(buildBreadcrumbItems('/', '/'), [{ label: '/', dir: null, isCurrent: true }]);
    assert.deepEqual(buildBreadcrumbItems('D:\\repo', 'D:\\repo'), [{ label: 'repo', dir: null, isCurrent: true }]);
    assert.deepEqual(buildBreadcrumbItems('D:\\work', 'C:\\'), [{ label: 'C:', dir: null, isCurrent: true }]);
    assert.deepEqual(buildBreadcrumbItems('D:\\work', '\\\\filesrv\\shared'), [
      { label: '\\\\filesrv\\shared', dir: null, isCurrent: true },
    ]);
  });

  test('marks unanchored relative paths outside root as non-clickable', () => {
    assert.deepEqual(buildBreadcrumbItems('/work/proj', 'relative/dir/file.zip'), [
      { label: 'relative', dir: null, isCurrent: false },
      { label: 'dir', dir: null, isCurrent: false },
      { label: 'file.zip', dir: null, isCurrent: true },
    ]);
  });
});

describe('FilePanel binary preview and TabBar reveal entries', () => {
  test('binary preview empty view exposes both openWithSystemApp and showInFileManager on local hosts', () => {
    const fpSrc = fs.readFileSync(path.join(srcDir, 'components/FilePanel.tsx'), 'utf8');
    assert.match(
      fpSrc,
      /file\.kind === 'binary'[\s\S]*?openNative\(stripDiffTabPrefix\(file\.path\), false\)[\s\S]*?tx\('openWithSystemApp'\)[\s\S]*?openNative\(stripDiffTabPrefix\(file\.path\), true\)[\s\S]*?tx\('showInFileManager'\)/,
    );
    assert.match(fpSrc, /nativeItems=\{nativeItems\}/);
  });

  test('TabBar passes nativeItems for non-deleted diff tabs (using diskPath) and normal file tabs', () => {
    const tbSrc = fs.readFileSync(path.join(srcDir, 'components/filepanel/TabBar.tsx'), 'utf8');
    assert.match(tbSrc, /\.\.\.\(!isDel \? \[\{ label: tx\('download'\), icon: 'download', run: \(\) => download\(diskPath\) \}, \.\.\.nativeItems\(diskPath\)\] : \[\]\)/);
    assert.match(tbSrc, /\{ label: tx\('download'\), icon: 'download', run: \(\) => download\(t\) \},\s*\.\.\.nativeItems\(t\),/);
  });

  test('Breadcrumbs renders clickable buttons only when item.dir is non-null', () => {
    const bcSrc = fs.readFileSync(path.join(srcDir, 'components/filepanel/Breadcrumbs.tsx'), 'utf8');
    assert.match(bcSrc, /buildBreadcrumbItems\(root, path\)/);
    assert.match(bcSrc, /item\.dir \? \(\s*<button className="wp-crumb" onClick=\{\(e\) => openPop\(e, item\.dir!\)\}>/);
    assert.equal(bcSrc.includes('(?<='), false, 'Breadcrumbs must not use regex lookbehind (macOS WebKit compat)');
    const bpSrc = fs.readFileSync(path.join(srcDir, 'breadcrumbPaths.ts'), 'utf8');
    assert.equal(bpSrc.includes('(?<='), false, 'breadcrumbPaths.ts must not use regex lookbehind (macOS WebKit compat)');
  });
});
