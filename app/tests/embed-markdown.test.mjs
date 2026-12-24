import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';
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
import { reconcileMarkdownBlocks, reconcileMarkdownWithPortals } from '../src/embedDomReconcile.ts';
import { activateSandbox, deactivateSandbox, setSandboxVisible } from '../src/embedRuntime.ts';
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

// Minimal DOM implementation that counts every detach from a connected root to prove
// `reconcileMarkdownWithPortals` never disconnects live iframe/video portal hosts during streaming.
function createMockDom() {
  class MockNode {
    constructor(nodeType, ownerDocument) {
      this.nodeType = nodeType;
      this.ownerDocument = ownerDocument;
      this.parentNode = null;
      this.childNodes = [];
      this.detachCount = 0;
    }
    get firstChild() {
      return this.childNodes[0] ?? null;
    }
    get lastChild() {
      return this.childNodes[this.childNodes.length - 1] ?? null;
    }
    get nextSibling() {
      if (!this.parentNode) return null;
      const idx = this.parentNode.childNodes.indexOf(this);
      return idx >= 0 ? (this.parentNode.childNodes[idx + 1] ?? null) : null;
    }
    contains(other) {
      let cur = other;
      while (cur) {
        if (cur === this) return true;
        cur = cur.parentNode;
      }
      return false;
    }
    _isConnected() {
      let cur = this;
      while (cur.parentNode) cur = cur.parentNode;
      return cur === this.ownerDocument._root;
    }
    _detach() {
      if (!this.parentNode) return;
      const wasConnected = this._isConnected();
      const idx = this.parentNode.childNodes.indexOf(this);
      if (idx >= 0) this.parentNode.childNodes.splice(idx, 1);
      this.parentNode = null;
      if (wasConnected) {
        const mark = (n) => {
          n.detachCount++;
          for (const c of n.childNodes) mark(c);
        };
        mark(this);
      }
    }
    remove() {
      this._detach();
    }
    insertBefore(node, refNode) {
      if (node.nodeType === 11) {
        for (const c of [...node.childNodes]) this.insertBefore(c, refNode);
        return node;
      }
      if (node.contains(this)) {
        throw new Error('HierarchyRequestError: The new child element contains the parent.');
      }
      node._detach();
      const idx = refNode ? this.childNodes.indexOf(refNode) : -1;
      if (idx >= 0) this.childNodes.splice(idx, 0, node);
      else this.childNodes.push(node);
      node.parentNode = this;
      return node;
    }
    append(...nodes) {
      for (const n of nodes) this.insertBefore(n, null);
    }
    replaceWith(node) {
      const parent = this.parentNode;
      if (!parent) return;
      parent.insertBefore(node, this);
      this._detach();
    }
    replaceChildren(...nodes) {
      for (const c of [...this.childNodes]) c._detach();
      this.append(...nodes);
    }
  }

  class MockText extends MockNode {
    constructor(text, doc) {
      super(3, doc);
      this.textContent = text;
    }
  }

  class MockElement extends MockNode {
    constructor(tag, doc, attrs = {}) {
      super(1, doc);
      this.tagName = tag.toUpperCase();
      this._attrs = new Map(Object.entries(attrs));
      this.dataset = {};
      this.scrollLeft = 0;
      for (const [k, v] of Object.entries(attrs)) {
        if (k.startsWith('data-')) this.dataset[k.slice(5)] = v;
      }
      this.classList = {
        contains: (name) => (this._attrs.get('class') ?? '').split(/\s+/).includes(name),
      };
    }
    get className() {
      return this._attrs.get('class') ?? '';
    }
    get textContent() {
      return this.childNodes.map((c) => c.textContent ?? '').join('');
    }
    matches(sel) {
      const m = /^\[data-embed="([^"]+)"\]$/.exec(sel);
      return !!(m && this.getAttribute('data-embed') === m[1]);
    }
    querySelector(sel) {
      if (sel === 'code') {
        for (const c of this.childNodes) {
          if (c.nodeType === 1 && c.tagName === 'CODE') return c;
        }
        return null;
      }
      return this.querySelectorAll(sel)[0] ?? null;
    }
    get attributes() {
      return Array.from(this._attrs.entries(), ([name, value]) => ({ name, value }));
    }
    getAttribute(k) {
      return this._attrs.get(k) ?? null;
    }
    setAttribute(k, v) {
      this._attrs.set(k, String(v));
      if (k.startsWith('data-')) this.dataset[k.slice(5)] = String(v);
    }
    removeAttribute(k) {
      this._attrs.delete(k);
      if (k.startsWith('data-')) delete this.dataset[k.slice(5)];
    }
    querySelectorAll(sel) {
      const m = /^\[data-embed="([^"]+)"\]$/.exec(sel);
      const out = [];
      const walk = (n) => {
        for (const c of n.childNodes) {
          if (c.nodeType === 1) {
            if (m && c.getAttribute('data-embed') === m[1]) out.push(c);
            walk(c);
          }
        }
      };
      walk(this);
      return out;
    }
  }

  class MockFragment extends MockNode {
    constructor(doc) {
      super(11, doc);
    }
    querySelectorAll(sel) {
      return MockElement.prototype.querySelectorAll.call(this, sel);
    }
  }

  const doc = {
    _root: null,
    createElement: (tag, attrs) => new MockElement(tag, doc, attrs),
    createTextNode: (text) => new MockText(text, doc),
    createDocumentFragment: () => new MockFragment(doc),
  };
  doc._root = doc.createElement('div', { class: 'md' });
  return { doc, root: doc._root };
}

describe('embedDomReconcile: zero-detach streaming portal preservation', () => {
  test('never detaches live top-level iframe portal hosts across 20 streaming updates', () => {
    const { doc, root } = createMockDom();
    const target0 = doc.createElement('div', { class: 'md-embed-portal' });
    const iframe0 = doc.createElement('iframe', { src: 'http://127.0.0.1/fsv/tok0/index.html' });
    target0.append(iframe0);
    const target1 = doc.createElement('div', { class: 'md-embed-portal' });
    const iframe1 = doc.createElement('iframe', { src: 'http://127.0.0.1/fsv/tok1/index.html' });
    target1.append(iframe1);

    const targets = new Map([['html-code:0', target0]]);

    const buildFrag = (marker, trailingText, includeSecond) => {
      const f = doc.createDocumentFragment();
      const p1 = doc.createElement('p');
      p1.append(doc.createTextNode('Plan 1 intro'));
      const ph0 = doc.createElement('div', { 'data-embed': marker, 'data-slot': 'html-code:0' });
      const p2 = doc.createElement('p');
      p2.append(doc.createTextNode(trailingText));
      f.append(p1, ph0, p2);
      if (includeSecond) {
        const ph1 = doc.createElement('div', { 'data-embed': marker, 'data-slot': 'html-code:1' });
        const p3 = doc.createElement('p');
        p3.append(doc.createTextNode('Plan 3 streaming...'));
        f.append(ph1, p3);
      }
      return f;
    };

    // Initial mount
    reconcileMarkdownWithPortals(root, buildFrag('m0', 'Plan 2...', false), '[data-embed="m0"]', (p) => p.dataset.slot, targets);
    assert.equal(root.contains(iframe0), true);
    assert.equal(iframe0.detachCount, 0);

    // 20 consecutive streaming deltas appending text after target0
    for (let i = 1; i <= 20; i++) {
      const m = `m${i}`;
      reconcileMarkdownWithPortals(root, buildFrag(m, `Plan 2 streaming chunk ${i}`, false), `[data-embed="${m}"]`, (p) => p.dataset.slot, targets);
    }
    assert.equal(target0.detachCount, 0, 'target0 must never be detached during streaming');
    assert.equal(iframe0.detachCount, 0, 'iframe0 must never be detached/reloaded during streaming');
    assert.equal(root.childNodes[1], target0);
    assert.equal(root.childNodes[2].firstChild.textContent, 'Plan 2 streaming chunk 20');

    // A second HTML preview appears below target0 while streaming continues
    targets.set('html-code:1', target1);
    for (let i = 21; i <= 30; i++) {
      const m = `m${i}`;
      reconcileMarkdownWithPortals(root, buildFrag(m, `Plan 2 done ${i}`, true), `[data-embed="${m}"]`, (p) => p.dataset.slot, targets);
    }
    assert.equal(iframe0.detachCount, 0, 'iframe0 must stay attached when iframe1 mounts below it');
    assert.equal(iframe1.detachCount, 0, 'iframe1 must stay attached across subsequent streaming chunks');
    assert.equal(root.childNodes[1], target0);
    assert.equal(root.childNodes[3], target1);
  });

  test('preserves live portal targets nested inside lists/paragraphs without detaching', () => {
    const { doc, root } = createMockDom();
    const target0 = doc.createElement('div', { class: 'md-embed-portal' });
    const iframe0 = doc.createElement('iframe');
    target0.append(iframe0);
    const targets = new Map([['html-code:0', target0]]);

    const makeNested = (marker, afterText) => {
      const f = doc.createDocumentFragment();
      const ul = doc.createElement('ul');
      const li = doc.createElement('li');
      const ph0 = doc.createElement('div', { 'data-embed': marker, 'data-slot': 'html-code:0' });
      const tail = doc.createElement('p');
      tail.append(doc.createTextNode(afterText));
      li.append(doc.createTextNode('Item 1'), ph0, tail);
      ul.append(li);
      f.append(ul);
      return f;
    };

    reconcileMarkdownWithPortals(root, makeNested('n0', 'chunk 0'), '[data-embed="n0"]', (p) => p.dataset.slot, targets);
    for (let i = 1; i <= 5; i++) {
      reconcileMarkdownWithPortals(root, makeNested(`n${i}`, `chunk ${i}`), `[data-embed="n${i}"]`, (p) => p.dataset.slot, targets);
    }
    assert.equal(iframe0.detachCount, 0, 'nested iframe must never detach during streaming');
    assert.equal(root.firstChild.firstChild.childNodes[1], target0);
    assert.equal(root.firstChild.firstChild.childNodes[2].firstChild.textContent, 'chunk 5');
  });

  test('falls back cleanly when a live target changes nesting depth', () => {
    const { doc, root } = createMockDom();
    const target0 = doc.createElement('div', { class: 'md-embed-portal' });
    const targets = new Map([['html-code:0', target0]]);

    const f1 = doc.createDocumentFragment();
    f1.append(doc.createElement('div', { 'data-embed': 's1', 'data-slot': 'html-code:0' }));
    reconcileMarkdownWithPortals(root, f1, '[data-embed="s1"]', (p) => p.dataset.slot, targets);
    assert.equal(root.firstChild, target0);

    // Move into a blockquote in the next render
    const f2 = doc.createDocumentFragment();
    const bq = doc.createElement('blockquote');
    bq.append(doc.createElement('div', { 'data-embed': 's2', 'data-slot': 'html-code:0' }));
    f2.append(bq);
    reconcileMarkdownWithPortals(root, f2, '[data-embed="s2"]', (p) => p.dataset.slot, targets);
    assert.equal(root.firstChild.tagName, 'BLOCKQUOTE');
    assert.equal(root.firstChild.firstChild, target0);
  });

  test('does not mistake a direct-child div.md-embed-portal for a mutable wrapper when wrapped in another div', () => {
    const { doc, root } = createMockDom();
    const target0 = doc.createElement('div', { class: 'md-embed-portal' });
    const iframe0 = doc.createElement('iframe', { src: 'http://127.0.0.1/fsv/tok0/index.html' });
    target0.append(iframe0);
    const targets = new Map([['html-code:0', target0]]);

    // Mount directly under root
    const f1 = doc.createDocumentFragment();
    f1.append(doc.createElement('div', { 'data-embed': 'd1', 'data-slot': 'html-code:0' }));
    reconcileMarkdownWithPortals(root, f1, '[data-embed="d1"]', (p) => p.dataset.slot, targets);
    assert.equal(root.firstChild, target0);

    // Next render wraps the placeholder in a same-tag <div class="wrapper">
    const f2 = doc.createDocumentFragment();
    const wrapper = doc.createElement('div', { class: 'wrapper' });
    wrapper.append(doc.createElement('div', { 'data-embed': 'd2', 'data-slot': 'html-code:0' }));
    f2.append(wrapper);
    reconcileMarkdownWithPortals(root, f2, '[data-embed="d2"]', (p) => p.dataset.slot, targets);

    assert.equal(root.firstChild.tagName, 'DIV');
    assert.equal(root.firstChild.getAttribute('class'), 'wrapper');
    assert.equal(root.firstChild.firstChild, target0);
    assert.equal(target0.getAttribute('class'), 'md-embed-portal', 'portal host class must not be clobbered');
    assert.equal(target0.contains(iframe0), true, 'portal children must remain intact');
  });

  test('reconcileMarkdownBlocks preserves unchanged prefix blocks and active table/code wrappers with scrollLeft', () => {
    const { doc, root } = createMockDom();
    const p0 = doc.createElement('p');
    p0.append(doc.createTextNode('Intro'));
    const wrap = doc.createElement('div', { class: 'md-table-wrap' });
    const scroll = doc.createElement('div', { class: 'md-table-scroll' });
    scroll.scrollLeft = 145;
    const t0 = doc.createElement('table');
    scroll.append(t0);
    wrap.append(scroll);
    root.append(p0, wrap);

    // 1. Streaming new rows into the active table keeps p0, wrap, and scroll attached and reports scrollLeft
    const savedScrolls = [];
    const f1 = doc.createDocumentFragment();
    const nextP0 = doc.createElement('p');
    nextP0.append(doc.createTextNode('Intro'));
    const t1 = doc.createElement('table');
    t1.append(doc.createElement('tbody'));
    f1.append(nextP0, t1);
    const r1 = reconcileMarkdownBlocks(
      root,
      f1,
      ['E:<p>Intro</p>', 'E:<table>row1</table>'],
      ['E:<p>Intro</p>', 'E:<table>row1+row2</table>'],
      true,
      null,
      (el, left) => savedScrolls.push({ el, left }),
    );
    assert.equal(r1.mutated, true);
    assert.equal(r1.preservedPrefix, 1);
    assert.equal(p0.detachCount, 0);
    assert.equal(wrap.detachCount, 0);
    assert.equal(scroll.detachCount, 0);
    assert.equal(scroll.firstChild, t1);
    assert.deepEqual(savedScrolls, [{ el: scroll, left: 145 }]);

    // 2. Streaming prose AFTER the table keeps both p0 and wrap completely untouched
    const f2 = doc.createDocumentFragment();
    f2.append(doc.createElement('p'), doc.createElement('table'), doc.createElement('p'));
    const r2 = reconcileMarkdownBlocks(
      root,
      f2,
      ['E:<p>Intro</p>', 'E:<table>row1+row2</table>'],
      ['E:<p>Intro</p>', 'E:<table>row1+row2</table>', 'E:<p>Summary</p>'],
      true,
      null,
    );
    assert.equal(r2.mutated, true);
    assert.equal(r2.preservedPrefix, 2);
    assert.equal(p0.detachCount, 0);
    assert.equal(wrap.detachCount, 0);
    assert.equal(root.childNodes.length, 3);

    // 3. Streaming lines into an active .md-code-wrap preserves wrapper and restores pre.scrollLeft
    const codeWrap = doc.createElement('div', { class: 'md-code-wrap has-lang' });
    const head = doc.createElement('div', { class: 'md-code-head' });
    head.append(doc.createTextNode('ts'));
    const pre0 = doc.createElement('pre');
    pre0.scrollLeft = 88;
    const code0 = doc.createElement('code', { class: 'language-ts' });
    pre0.append(code0);
    codeWrap.append(head, pre0);
    root.childNodes[2].replaceWith(codeWrap);

    const f3 = doc.createDocumentFragment();
    const pre1 = doc.createElement('pre');
    pre1.append(doc.createElement('code', { class: 'language-ts' }));
    f3.append(doc.createElement('p'), doc.createElement('table'), pre1);
    const r3 = reconcileMarkdownBlocks(
      root,
      f3,
      ['E:<p>Intro</p>', 'E:<table>row1+row2</table>', 'E:<pre>a</pre>'],
      ['E:<p>Intro</p>', 'E:<table>row1+row2</table>', 'E:<pre>a+b</pre>'],
      true,
      null,
    );
    assert.equal(r3.mutated, true);
    assert.equal(r3.preservedPrefix, 2);
    assert.equal(codeWrap.detachCount, 0);
    assert.equal(pre1.scrollLeft, 88);
    assert.equal(codeWrap.lastChild, pre1);

    // 4. Identical fingerprints short-circuit with zero DOM mutations
    const f4 = doc.createDocumentFragment();
    f4.append(doc.createElement('p'), doc.createElement('table'), doc.createElement('pre'));
    const r4 = reconcileMarkdownBlocks(
      root,
      f4,
      ['E:<p>Intro</p>', 'E:<table>row1+row2</table>', 'E:<pre>a+b</pre>'],
      ['E:<p>Intro</p>', 'E:<table>row1+row2</table>', 'E:<pre>a+b</pre>'],
      true,
      null,
    );
    assert.equal(r4.mutated, false);
    assert.equal(r4.preservedPrefix, 3);
  });

  test('reconcileMarkdownBlocks delegates to portal reconciliation when a live portal sits in the changing tail', () => {
    const { doc, root } = createMockDom();
    const target0 = doc.createElement('div', { class: 'md-embed-portal' });
    const iframe0 = doc.createElement('iframe');
    target0.append(iframe0);
    const targets = new Map([['html-code:0', target0]]);

    const li = doc.createElement('li');
    li.append(doc.createTextNode('Before'), target0);
    const ul = doc.createElement('ul');
    ul.append(li);
    root.append(ul);

    const fNext = doc.createDocumentFragment();
    const ulNext = doc.createElement('ul');
    const liNext = doc.createElement('li');
    liNext.append(
      doc.createTextNode('Before'),
      doc.createElement('div', { 'data-embed': 'm1', 'data-slot': 'html-code:0' }),
      doc.createTextNode('After'),
    );
    ulNext.append(liNext);
    fNext.append(ulNext);

    reconcileMarkdownBlocks(
      root,
      fNext,
      ['E:<ul>old</ul>'],
      ['E:<ul>new</ul>'],
      true,
      { placeholderSelector: '[data-embed="m1"]', getSlotKey: (p) => p.dataset.slot, targetsBySlot: targets },
    );
    assert.equal(iframe0.detachCount, 0, 'connected portal inside changing tail block must never detach');
    assert.equal(root.contains(iframe0), true);
  });
});

describe('embedRuntime: bounded sandbox pool eviction priority', () => {
  test('evicts off-screen sandboxes before visible or pinned ones when exceeding 16', () => {
    const suspended = [];
    const ids = [];
    try {
      // Mount 16 sandboxes: #0 visible, #1 pinned off-screen, #2..#15 off-screen
      for (let i = 0; i < 16; i++) {
        const id = `test-pool-${i}`;
        ids.push(id);
        activateSandbox(id, () => suspended.push(id), i === 1, i === 0);
      }
      assert.deepEqual(suspended, []);

      // Adding #16 (visible) must evict #2 (oldest non-pinned off-screen), NOT #0 (visible) or #1 (pinned)
      const extra = 'test-pool-16';
      ids.push(extra);
      activateSandbox(extra, () => suspended.push(extra), false, true);
      assert.deepEqual(suspended, ['test-pool-2']);

      // Marking #3 visible and adding #17 must skip #3 and evict #4
      setSandboxVisible('test-pool-3', true);
      const extra2 = 'test-pool-17';
      ids.push(extra2);
      activateSandbox(extra2, () => suspended.push(extra2), false, true);
      assert.deepEqual(suspended, ['test-pool-2', 'test-pool-4']);
    } finally {
      for (const id of ids) deactivateSandbox(id);
    }
  });
});

describe('ChatView & tableEnhance: scoped pre-paint fitting and fold-safe scroll pinning', () => {
  const __dirname = path.dirname(fileURLToPath(import.meta.url));
  const srcDir = path.resolve(__dirname, '../src');

  test('ChatView scopes flushPendingTableFits calls and avoids blanket .chat-inner ResizeObserver', () => {
    const chatSrc = fs.readFileSync(path.join(srcDir, 'components/ChatView.tsx'), 'utf8');
    // Every call site in ChatView must pass a container scope so sibling ChatView instances keep yi-tables-fitted
    assert.doesNotMatch(chatSrc, /\bflushPendingTableFits\(\s*\)/);
    const scopedCalls = chatSrc.match(/\bflushPendingTableFits\([^)]+\)/g) ?? [];
    assert.ok(scopedCalls.length >= 2, 'ChatView and LiveMarkdown should both pass an explicit scope to flushPendingTableFits');
    // Must not observe .chat-inner broadly (which yanks scroll to bottom when expanding folds/previews)
    assert.doesNotMatch(chatSrc, /\bcontentRo\.observe\(/);
    assert.match(chatSrc, /\.ag-body,\s*\.bot-proc-body,\s*\.mt-detail/);
    assert.match(chatSrc, /addEventListener\('yi-tables-fitted'/);
    assert.match(chatSrc, /addEventListener\('yi-content-resize'/);
  });

  test('tableEnhance drains only roots inside optional scope so sibling containers still emit yi-tables-fitted', () => {
    const tblSrc = fs.readFileSync(path.join(srcDir, 'tableEnhance.ts'), 'utf8');
    assert.match(tblSrc, /export function flushPendingTableFits\(scope\?: HTMLElement\)/);
    assert.match(tblSrc, /if \(!scope \|\| scope\.contains\(root\)\)/);
    assert.match(tblSrc, /queueMicrotask\(\(\) => \{\s*fitMicrotaskScheduled = false;/);
  });

  test('ChatMarkdown short-circuits equivalent static re-renders and streams.ts marks large catch-ups as isBulk', () => {
    const mdSrc = fs.readFileSync(path.join(srcDir, 'components/ChatMarkdown.tsx'), 'utf8');
    assert.match(mdSrc, /prev !== null &&\s*prev\.model === model &&\s*prev\.embedsEnabled === embedsEnabled/);
    assert.match(mdSrc, /imgCtxEqual\(prev\.ctx, ctx\)\s*\)\s*\{\s*return;\s*\}/);
    const streamsSrc = fs.readFileSync(path.join(srcDir, 'store/streams.ts'), 'utf8');
    assert.match(streamsSrc, /const isBulkCatchUp = since === 0 \|\| \(hintLastSeq > since && hintLastSeq - since > 8\);/);
    assert.match(streamsSrc, /recordHostServerNow\(hostId, r\.serverNow, \{ t0: subT0, t1: Date\.now\(\), isBulk: isBulkCatchUp \}\)/);
  });
});
