import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import {
  classifyMediaExt,
  detectExternalHosts,
  extractUserMediaPaths,
  isClosedCodeFence,
  isUnfinishedStreamingLine,
  normalizeLexicalPath,
  parseFenceMeta,
  resolveRelativeInsideRoot,
  svgHasScripts,
} from '../src/embedMarkdown.ts';
import {
  isCacheableDiskFile,
  isDiskFileTab,
  isReloadableTextDiskTab,
  isWorkspaceFileTab,
} from '../src/fileTabPredicates.ts';

describe('embedMarkdown pure helpers', () => {
  test('classifies video, audio, and html extensions across paths and URLs', () => {
    assert.equal(classifyMediaExt('/tmp/demo.mp4'), 'video');
    assert.equal(classifyMediaExt('D:\\clips\\screen.WEBM'), 'video');
    assert.equal(classifyMediaExt('https://cdn.example.com/a/b.mov?token=123#t=5'), 'video');
    assert.equal(classifyMediaExt('/tmp/voice.mp3'), 'audio');
    assert.equal(classifyMediaExt('recording.m4a'), 'audio');
    assert.equal(classifyMediaExt('/repo/demo.html'), 'html');
    assert.equal(classifyMediaExt('https://youtube.com/watch?v=123'), null);
    assert.equal(classifyMediaExt('/repo/photo.png'), null);
  });

  test('parses fenced code metadata for html/svg preview vs plain code', () => {
    assert.deepEqual(parseFenceMeta('html'), { lang: 'html', preview: false });
    assert.deepEqual(parseFenceMeta('html preview'), { lang: 'html', preview: true });
    assert.deepEqual(parseFenceMeta('HTML live'), { lang: 'html', preview: true });
    assert.deepEqual(parseFenceMeta('html-preview'), { lang: 'html', preview: true });
    assert.deepEqual(parseFenceMeta('svg'), { lang: 'svg', preview: false });
    assert.deepEqual(parseFenceMeta('svg preview'), { lang: 'svg', preview: true });
    assert.deepEqual(parseFenceMeta('svg-preview'), { lang: 'svg', preview: true });
    assert.deepEqual(parseFenceMeta('mermaid preview'), { lang: 'mermaid', preview: false });
  });

  test('detects closed code fences accurately', () => {
    assert.equal(isClosedCodeFence('```html preview\n<div>ok</div>\n```'), true);
    assert.equal(isClosedCodeFence('```html preview\n<div>streaming...'), false);
    assert.equal(isClosedCodeFence('~~~svg\n<svg></svg>\n~~~'), true);
  });

  test('detectExternalHosts ignores W3C XML namespaces and HTML comments', () => {
    const cleanSvg =
      '<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"><!-- https://ignored.example.com/a.js --><circle r="10"/></svg>';
    assert.deepEqual(detectExternalHosts(cleanSvg), []);

    const cdnHtml =
      '<script src="https://cdn.jsdelivr.net/npm/three@0.160.0/build/three.min.js"></script><link href="https://unpkg.com/a.css">';
    assert.deepEqual(detectExternalHosts(cdnHtml), ['cdn.jsdelivr.net', 'unpkg.com']);
  });

  test('svgHasScripts separates declarative SMIL/CSS SVGs from scripted SVGs', () => {
    const declarative =
      '<svg viewBox="0 0 100 100"><style>@keyframes spin{to{transform:rotate(360deg)}}</style><circle r="20"><animate attributeName="r" from="10" to="30" dur="1s" repeatCount="indefinite"/></circle></svg>';
    assert.equal(svgHasScripts(declarative), false);
    assert.equal(svgHasScripts('<svg><script>draw()</script></svg>'), true);
    assert.equal(svgHasScripts('<svg><rect onclick="boom()"/></svg>'), true);
    assert.equal(svgHasScripts('<svg><foreignObject><div>hi</div></foreignObject></svg>'), true);
  });

  test('extractUserMediaPaths parses @path and quoted paths while ignoring emails', () => {
    const text =
      'Please inspect @/tmp/demo.mp4 and @"C:\\My Videos\\clip 1.webm" plus @audio/note.mp3, not user@foo.mp4 or @https://cdn.example.com/x.mp4';
    assert.deepEqual(extractUserMediaPaths(text), [
      { path: '/tmp/demo.mp4', kind: 'video' },
      { path: 'C:\\My Videos\\clip 1.webm', kind: 'video' },
      { path: 'audio/note.mp3', kind: 'audio' },
    ]);
  });

  test('normalizeLexicalPath and resolveRelativeInsideRoot handle dot segments and prevent escapes', () => {
    assert.equal(normalizeLexicalPath('/repo/sub/../demo.html'), '/repo/demo.html');
    assert.equal(normalizeLexicalPath('/repo/../outside.html'), '/outside.html');
    assert.equal(normalizeLexicalPath('D:\\work\\proj\\a\\.\\b\\..\\c.html'), 'D:/work/proj/a/c.html');
    assert.equal(resolveRelativeInsideRoot('/repo', '/repo/sub/../demo.html'), 'demo.html');
    assert.equal(resolveRelativeInsideRoot('/repo', '/repo/../outside.html'), null);
    assert.equal(resolveRelativeInsideRoot('/repo', '/repo-other/demo.html'), null);
    assert.equal(resolveRelativeInsideRoot('D:\\work\\proj\\', 'D:/work/proj/a/./b/../c.html'), 'a/c.html');
    assert.equal(resolveRelativeInsideRoot('D:\\work\\proj', 'D:\\work\\proj\\..\\secret.html'), null);
  });

  test('isUnfinishedStreamingLine prevents flashing mid-sentence streaming links', () => {
    // Still streaming on the trailing line without a newline -> unfinished
    const mid = 'Generated:\n\n[demo.mp4](/tmp/demo.mp4)';
    assert.equal(isUnfinishedStreamingLine(mid, '[demo.mp4](/tmp/demo.mp4)', 0).unfinished, true);

    // Trailing spaces before the rest of the sentence -> still unfinished
    assert.equal(isUnfinishedStreamingLine(`${mid}   `, '[demo.mp4](/tmp/demo.mp4)', 0).unfinished, true);

    // Once a newline arrives, the standalone link line is finalized
    assert.equal(isUnfinishedStreamingLine(`${mid}\n`, '[demo.mp4](/tmp/demo.mp4)', 0).unfinished, false);
    assert.equal(isUnfinishedStreamingLine(`${mid}\n\nNext paragraph`, '[demo.mp4](/tmp/demo.mp4)', 0).unfinished, false);

    // Earlier heading or inline mention with the same link text must not fool the trailing line check
    const withEarlier = '# [demo.mp4](/tmp/demo.mp4)\n\nSee [demo.mp4](/tmp/demo.mp4) now.\n\n[demo.mp4](/tmp/demo.mp4)';
    assert.equal(isUnfinishedStreamingLine(withEarlier, '[demo.mp4](/tmp/demo.mp4)', 0).unfinished, true);

    // Duplicate standalone links: first is finalized, second trailing one is unfinished
    const dup = '[demo.mp4](/tmp/demo.mp4)\n\n[demo.mp4](/tmp/demo.mp4)';
    const first = isUnfinishedStreamingLine(dup, '[demo.mp4](/tmp/demo.mp4)', 0);
    assert.equal(first.unfinished, false);
    const second = isUnfinishedStreamingLine(dup, '[demo.mp4](/tmp/demo.mp4)', first.nextPos);
    assert.equal(second.unfinished, true);
  });
});

describe('fileTabPredicates: OpenMediaFile invariants', () => {
  test('video and audio disk tabs are cacheable/disk/workspace tabs but excluded from text auto-reload', () => {
    const vid = { kind: 'video', path: '/repo/demo.mp4', mediaSrc: 'http://ahfs.localhost/tok/demo.mp4', size: 1024, modified: 1, rev: 1 };
    const aud = { kind: 'audio', path: '/repo/clip.mp3', mediaSrc: 'http://ahfs.localhost/tok/clip.mp3', size: 512, modified: 1, rev: 1 };

    for (const f of [vid, aud]) {
      assert.equal(isCacheableDiskFile(f), true);
      assert.equal(isWorkspaceFileTab(f), true);
      assert.equal(isDiskFileTab(f), true);
      assert.equal(isReloadableTextDiskTab(f), false);
    }
  });
});
