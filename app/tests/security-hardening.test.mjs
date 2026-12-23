import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { decodeRelPath, resolvePath } from '../src/previewPath.ts';
import { sanitizeSvgElement, sanitizeSvgStyleCss } from '../src/embedRuntime.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_DIR = path.resolve(__dirname, '..');
const mainSrc = fs.readFileSync(path.join(APP_DIR, 'src/main.tsx'), 'utf8');
const filePreviewSrc = fs.readFileSync(path.join(APP_DIR, 'src/components/FilePreview.tsx'), 'utf8');
const chatMediaCardSrc = fs.readFileSync(path.join(APP_DIR, 'src/components/ChatMediaCard.tsx'), 'utf8');
const embedRuntimeSrc = fs.readFileSync(path.join(APP_DIR, 'src/embedRuntime.ts'), 'utf8');
const tauriLibSrc = fs.readFileSync(path.join(APP_DIR, 'src-tauri/src/lib.rs'), 'utf8');

function extractFunctionBody(src, fnSignaturePrefix) {
  const start = src.indexOf(fnSignaturePrefix);
  assert.ok(start >= 0, `expected to find ${fnSignaturePrefix}`);
  const braceStart = src.indexOf('{', start);
  assert.ok(braceStart >= 0, `expected opening brace for ${fnSignaturePrefix}`);
  let depth = 0;
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let escaped = false;
  for (let i = braceStart; i < src.length; i++) {
    const ch = src[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (inSingle) {
      if (ch === '\\') escaped = true;
      else if (ch === "'") inSingle = false;
      continue;
    }
    if (inDouble) {
      if (ch === '\\') escaped = true;
      else if (ch === '"') inDouble = false;
      continue;
    }
    if (inTemplate) {
      if (ch === '\\') escaped = true;
      else if (ch === '`') inTemplate = false;
      continue;
    }
    if (ch === "'") inSingle = true;
    else if (ch === '"') inDouble = true;
    else if (ch === '`') inTemplate = true;
    else if (ch === '/' && src[i + 1] === '/') {
      const nl = src.indexOf('\n', i);
      if (nl < 0) break;
      i = nl;
    } else if (ch === '/' && src[i + 1] === '*') {
      const end = src.indexOf('*/', i + 2);
      if (end < 0) break;
      i = end + 1;
    } else if (ch === '{') {
      depth++;
    } else if (ch === '}') {
      depth--;
      if (depth === 0) return src.slice(braceStart + 1, i);
    }
  }
  throw new Error(`unterminated function body for ${fnSignaturePrefix}`);
}

const isAllowedDownloadHref = new Function(
  'rawHref',
  'resolvedHref',
  extractFunctionBody(mainSrc, 'function isAllowedDownloadHref('),
);

const resolveWorkspaceImagePath = new Function(
  'decodeRelPath',
  'resolvePath',
  'dir',
  'raw',
  'root',
  extractFunctionBody(filePreviewSrc, 'export function resolveWorkspaceImagePath('),
).bind(null, decodeRelPath, resolvePath);

function makeGuardLinkRunner(openUrl) {
  const rawBody = extractFunctionBody(mainSrc, 'function guardLink(');
  const jsBody = rawBody
    .replace(/\(\s*e\.target\s+as\s+Element\s*\|\s*null\s*\)/g, '(e.target)')
    .replace(/\s+as\s+HTMLAnchorElement\s*\|\s*null/g, '');
  return new Function('isAllowedDownloadHref', 'openUrl', 'e', jsBody).bind(
    null,
    isAllowedDownloadHref,
    openUrl,
  );
}

function fakeAnchor({ href, resolvedHref, download = false }) {
  return {
    href: resolvedHref ?? href,
    hasAttribute: (name) => (name === 'download' ? download : name === 'href'),
    getAttribute: (name) => (name === 'href' ? href : null),
    closest: (sel) => (sel === 'a[href]' ? undefined : null),
  };
}

function dispatchFakeClick(guardLink, anchorProps, type = 'click', button = 0) {
  const anchor = fakeAnchor(anchorProps);
  anchor.closest = (sel) => (sel === 'a[href]' ? anchor : null);
  let defaultPrevented = false;
  const ev = {
    type,
    button,
    target: anchor,
    get defaultPrevented() {
      return defaultPrevented;
    },
    preventDefault() {
      defaultPrevented = true;
    },
  };
  guardLink(ev);
  return { defaultPrevented };
}

describe('SEC-09 frontend link guard, FilePreview sanitization, and Tauri nav guard', () => {
  test('isAllowedDownloadHref permits only blob: and data: URLs', () => {
    assert.equal(isAllowedDownloadHref('blob:http://localhost:3001/abc', 'blob:http://localhost:3001/abc'), true);
    assert.equal(isAllowedDownloadHref('BLOB:https://app.local/id', 'blob:https://app.local/id'), true);
    assert.equal(isAllowedDownloadHref('data:image/png;base64,AA==', 'data:image/png;base64,AA=='), true);
    assert.equal(isAllowedDownloadHref('https://evil.example/page', 'https://evil.example/page'), false);
    assert.equal(isAllowedDownloadHref('http://evil.example/file', 'http://evil.example/file'), false);
    assert.equal(isAllowedDownloadHref('/relative/file.txt', 'http://tauri.localhost/relative/file.txt'), false);
    assert.equal(isAllowedDownloadHref('file:///etc/passwd', 'file:///etc/passwd'), false);
    assert.equal(isAllowedDownloadHref('javascript:alert(1)', 'javascript:alert(1)'), false);
  });

  test('guardLink blocks download-attribute navigation bypass for http/https/relative/file links while allowing blob/data downloads', () => {
    const opened = [];
    const guardLink = makeGuardLinkRunner((u) => opened.push(u));

    // Malicious external link with download attribute must still be prevented and routed to openUrl
    const rHttps = dispatchFakeClick(guardLink, {
      href: 'https://evil.example/page',
      resolvedHref: 'https://evil.example/page',
      download: true,
    });
    assert.equal(rHttps.defaultPrevented, true);
    assert.deepEqual(opened, ['https://evil.example/page']);

    // Relative / file: links with download must be prevented and NOT opened
    opened.length = 0;
    const rRel = dispatchFakeClick(guardLink, {
      href: '/etc/passwd',
      resolvedHref: 'http://tauri.localhost/etc/passwd',
      download: true,
    });
    assert.equal(rRel.defaultPrevented, true);
    assert.deepEqual(opened, []);

    const rFile = dispatchFakeClick(guardLink, {
      href: 'file:///etc/passwd',
      resolvedHref: 'file:///etc/passwd',
      download: true,
    });
    assert.equal(rFile.defaultPrevented, true);
    assert.deepEqual(opened, []);

    // App-generated blob: and data: downloads skip preventDefault cleanly
    const rBlob = dispatchFakeClick(guardLink, {
      href: 'blob:http://tauri.localhost/1234',
      resolvedHref: 'blob:http://tauri.localhost/1234',
      download: true,
    });
    assert.equal(rBlob.defaultPrevented, false);
    assert.deepEqual(opened, []);

    const rData = dispatchFakeClick(guardLink, {
      href: 'data:application/octet-stream;base64,AA==',
      resolvedHref: 'data:application/octet-stream;base64,AA==',
      download: true,
    });
    assert.equal(rData.defaultPrevented, false);
    assert.deepEqual(opened, []);

    // Middle-click (auxclick) with download must NOT bypass guardLink even for blob:/data:
    const rAuxBlob = dispatchFakeClick(
      guardLink,
      {
        href: 'blob:http://tauri.localhost/1234',
        resolvedHref: 'blob:http://tauri.localhost/1234',
        download: true,
      },
      'auxclick',
      1,
    );
    assert.equal(rAuxBlob.defaultPrevented, true);
    assert.deepEqual(opened, []);

    const rAuxData = dispatchFakeClick(
      guardLink,
      {
        href: 'data:application/octet-stream;base64,AA==',
        resolvedHref: 'data:application/octet-stream;base64,AA==',
        download: true,
      },
      'auxclick',
      1,
    );
    assert.equal(rAuxData.defaultPrevented, true);
    assert.deepEqual(opened, []);
  });

  test('ChatMediaCard non-desktop download creates blob:/data: links compatible with guardLink', () => {
    assert.equal(chatMediaCardSrc.includes('a.href = targetUrl;'), false);
    assert.match(chatMediaCardSrc, /URL\.createObjectURL\(blob\)/);
    assert.match(chatMediaCardSrc, /URL\.revokeObjectURL\(href\)/);
  });

  test('FilePreview sanitizes download/target/formaction/data-src and hydrates only per-render marker attributes', () => {
    assert.equal(mainSrc.includes("if (!a || a.hasAttribute('download')) return;"), false);
    assert.match(filePreviewSrc, /FORBID_ATTR:\s*\['download',\s*'target',\s*'formaction',\s*'data-src'\]/);
    assert.match(filePreviewSrc, /ADD_ATTR:\s*\[imgSrcAttr\]/);
    assert.match(filePreviewSrc, /ADD_URI_SAFE_ATTR:\s*\[imgSrcAttr\]/);
    assert.equal(filePreviewSrc.includes("querySelectorAll<HTMLImageElement>('img[data-src]')"), false);
    assert.match(filePreviewSrc, /querySelectorAll<HTMLImageElement>\(`img\[\$\{imgSrcAttr\}\]`\)/);
    assert.match(filePreviewSrc, /resolveWorkspaceImagePath\(dir,\s*raw,\s*root\)/);
  });

  test('resolveWorkspaceImagePath confines images inside workspace root and rejects UNC, traversal, and out-of-root paths', () => {
    // Legitimate workspace images (POSIX)
    assert.equal(
      resolveWorkspaceImagePath('/home/u/repo/docs', './arch.png', '/home/u/repo'),
      '/home/u/repo/docs/arch.png',
    );
    assert.equal(
      resolveWorkspaceImagePath('/home/u/repo/docs', '../assets/logo.svg?v=1', '/home/u/repo'),
      '/home/u/repo/assets/logo.svg',
    );
    assert.equal(
      resolveWorkspaceImagePath('/home/u/repo/docs', '/assets/banner.webp', '/home/u/repo'),
      '/home/u/repo/assets/banner.webp',
    );

    // Reject traversal, prefix collisions, absolute escapes, and directory self-references (POSIX)
    assert.equal(resolveWorkspaceImagePath('/home/u/repo/docs', '../../secret.png', '/home/u/repo'), null);
    assert.equal(resolveWorkspaceImagePath('/home/u/repo/docs', '/../secret.png', '/home/u/repo'), null);
    assert.equal(resolveWorkspaceImagePath('/home/u/repo/docs', '../../repo-evil/secret.png', '/home/u/repo'), null);
    assert.equal(resolveWorkspaceImagePath('/home/u/repo/docs', '/etc/secret.png', undefined), null);
    assert.equal(resolveWorkspaceImagePath('/home/u/repo/docs', '..', '/home/u/repo'), null);

    // Reject UNC paths (backslash, forward-slash, mixed-slash, percent-encoded)
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', '\\\\attacker\\share\\a.png', 'D:\\repo'), null);
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', '//attacker/share/a.png', 'D:\\repo'), null);
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', '\\/attacker/share/a.png', 'D:\\repo'), null);
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', '/\\attacker/share/a.png', 'D:\\repo'), null);
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', '%5c%5cattacker%5cshare%5ca.png', 'D:\\repo'), null);
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', '%2f%2fattacker%2fshare%2fa.png', 'D:\\repo'), null);

    // Windows workspace paths: allow inside root (case-insensitive drive), block outside drive/root and drive-relative
    assert.equal(
      resolveWorkspaceImagePath('D:\\repo\\docs', '../assets/pic.png', 'D:\\repo'),
      'D:\\repo\\assets\\pic.png',
    );
    assert.equal(
      resolveWorkspaceImagePath('D:\\repo\\docs', 'd:/repo/assets/pic.png', 'D:\\repo'),
      'd:\\repo\\assets\\pic.png',
    );
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', 'C:\\Users\\victim\\secret.png', 'D:\\repo'), null);
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', 'D:secret.png', 'D:\\repo'), null);
    assert.equal(resolveWorkspaceImagePath('D:\\repo\\docs', '..\\..\\repo2\\secret.png', 'D:\\repo'), null);

    // Reject control characters / NUL bytes
    assert.equal(resolveWorkspaceImagePath('/home/u/repo/docs', './img.png\x00.txt', '/home/u/repo'), null);
    assert.equal(resolveWorkspaceImagePath('/home/u/repo/docs', './img%00.png', '/home/u/repo'), null);
  });

  test('Tauri main-nav-guard gates dev port on debug_assertions, keeps Windows strict, allows non-Windows subframes, and leaves child webviews open', () => {
    assert.match(tauriLibSrc, /fn is_allowed_main_navigation_strict\(url:\s*&tauri::Url,\s*allow_dev:\s*bool\)\s*->\s*bool/);
    assert.match(tauriLibSrc, /fn is_allowed_main_navigation_with_subframes\(url:\s*&tauri::Url,\s*allow_dev:\s*bool\)\s*->\s*bool/);
    assert.match(tauriLibSrc, /fn is_allowed_main_navigation\(url:\s*&tauri::Url\)\s*->\s*bool/);
    assert.match(tauriLibSrc, /cfg!\(debug_assertions\)/);
    assert.match(tauriLibSrc, /#\[cfg\(windows\)\]/);
    assert.match(tauriLibSrc, /#\[cfg\(not\(windows\)\)\]/);
    assert.match(
      tauriLibSrc,
      /\.on_navigation\(\|webview,\s*url\|\s*webview\.label\(\)\s*!=\s*"main"\s*\|\|\s*is_allowed_main_navigation\(url\)\)/,
    );
    assert.equal(
      tauriLibSrc.includes('!(webview.label() == "main" && url.scheme() == "file")'),
      false,
    );
  });
});

describe('SEC-15 declarative SVG <style> CSS escape hardening', () => {
  test('sanitizeSvgStyleCss neutralizes hex-escaped url() and @import payloads inside SVG <style>', () => {
    const hexUrl = sanitizeSvgStyleCss('.box { background-image: \\75rl(https://evil.test/leak.png); fill: #2563eb; }');
    assert.equal(hexUrl.includes('evil.test'), false, hexUrl);
    assert.equal(/url\s*\(/i.test(hexUrl), false, hexUrl);
    assert.equal(hexUrl.includes('fill: #2563eb'), true, hexUrl);

    const crlfHexUrl = sanitizeSvgStyleCss('.box { background: \\75\r\nrl("https://evil.test/crlf.png"); }');
    assert.equal(crlfHexUrl.includes('evil.test'), false, crlfHexUrl);
    assert.equal(/url\s*\(/i.test(crlfHexUrl), false, crlfHexUrl);

    const hexImport = sanitizeSvgStyleCss('@\\69mport "https://evil.test/x.css"; .box { stroke: red; }');
    assert.equal(hexImport.includes('evil.test'), false, hexImport);
    assert.equal(/@import/i.test(hexImport), false, hexImport);
    assert.equal(hexImport.includes('stroke: red'), true, hexImport);

    const hexImportUrl = sanitizeSvgStyleCss('@\\69mport \\75rl(https://evil.test/y.css);');
    assert.equal(hexImportUrl.includes('evil.test'), false, hexImportUrl);
    assert.equal(/@import/i.test(hexImportUrl), false, hexImportUrl);
    assert.equal(/url\s*\(/i.test(hexImportUrl), false, hexImportUrl);
  });

  test('sanitizeSvgStyleCss neutralizes comment-split, string-desync, and non-url CSS loaders fail-closed', () => {
    const commentSplit = sanitizeSvgStyleCss('.a { background: /*comment*/url(https://evil.test/a.png); } .b { fill: u/*x*/rl(https://evil.test/b.png); }');
    assert.equal(commentSplit.includes('evil.test'), false, commentSplit);
    assert.equal(/url\s*\(/i.test(commentSplit), false, commentSplit);

    const commentImport = sanitizeSvgStyleCss('@/*x*/import url(https://evil.test/c.css); .ok { opacity: 0.5; }');
    assert.equal(commentImport.includes('evil.test'), false, commentImport);
    assert.equal(/@import/i.test(commentImport), false, commentImport);

    const quoteSmuggle = sanitizeSvgStyleCss("--a: '/*'; background: \\75rl(https://evil.test/smuggle.png); --b: '*/'");
    assert.equal(quoteSmuggle.includes('evil.test'), false, quoteSmuggle);

    const escComment = sanitizeSvgStyleCss('--a: \\2f\\2a; background: \\75rl(https://evil.test/esc.png); --b: \\2a\\2f');
    assert.equal(escComment.includes('evil.test'), false, escComment);

    // Non-url loaders, unclosed url(, and double-encoded escape triggers fail closed to empty string
    assert.equal(sanitizeSvgStyleCss('.a { background: image-set("https://evil.test/a.png" 1x); }'), '');
    assert.equal(sanitizeSvgStyleCss('.a { background: \\69mage-set("https://evil.test/a.png" 1x); }'), '');
    assert.equal(sanitizeSvgStyleCss('.a { width: expression(alert(1)); }'), '');
    assert.equal(sanitizeSvgStyleCss('.a { behavior: url(https://evil.test/x.htc); }'), '');
    assert.equal(sanitizeSvgStyleCss('.a { -moz-binding: url(https://evil.test/x.xml#b); }'), '');
    assert.equal(sanitizeSvgStyleCss('.a { background: url(https://evil.test/eof'), '');
    assert.equal(
      sanitizeSvgStyleCss('/*t*/ url(https://a.test); .b { background: \\5c 75rl(https://evil.test/dbl.png); }'),
      '',
    );
  });

  test('sanitizeSvgStyleCss preserves benign animations and internal fragment refs while blocking remote URLs', () => {
    const keyframes =
      '@keyframes pulse { 0% { opacity: 0.4; } 100% { opacity: 1; } } .dot { fill: #16a34a; animation: pulse 1s infinite; }';
    assert.equal(sanitizeSvgStyleCss(keyframes), keyframes);

    const mixed = '.bar { fill: url(#grad-1); background: url(https://evil.test/p.png); mask: url(//evil.test/m.svg); }';
    const out = sanitizeSvgStyleCss(mixed);
    assert.equal(out.includes('url(#grad-1)'), true, out);
    assert.equal(out.includes('evil.test'), false, out);
    assert.equal(out.includes('background: none'), true, out);
    assert.equal(out.includes('mask: none'), true, out);
  });

  test('sanitizeSvgElement sanitizes style/url/href attributes on retained <style> elements and removes emptied ones', () => {
    function makeFakeStyleEl(attrs, textContent) {
      const map = new Map(Object.entries(attrs));
      let removed = false;
      return {
        tagName: 'style',
        textContent,
        getAttribute: (k) => (map.has(k) ? map.get(k) : null),
        removeAttribute: (k) => {
          map.delete(k);
        },
        remove: () => {
          removed = true;
        },
        get isRemoved() {
          return removed;
        },
      };
    }

    // Retained <style style="background: url(https://evil.test/leak.png)">.ok{fill:red}</style> must strip unsafe style attribute
    const retained = makeFakeStyleEl(
      { style: 'background: url(https://evil.test/leak.png)', href: 'https://evil.test/x' },
      '.ok{fill:red}',
    );
    sanitizeSvgElement(retained);
    assert.equal(retained.isRemoved, false);
    assert.equal(retained.textContent, '.ok{fill:red}');
    assert.equal(retained.getAttribute('style'), null);
    assert.equal(retained.getAttribute('href'), null);

    // Retained <style> with hex-escaped style attribute must also strip style attribute
    const retainedHex = makeFakeStyleEl(
      { style: 'background-image: \\75rl(https://evil.test/hex.png)' },
      '.ok{stroke:blue}',
    );
    sanitizeSvgElement(retainedHex);
    assert.equal(retainedHex.isRemoved, false);
    assert.equal(retainedHex.getAttribute('style'), null);

    // <style> whose body becomes empty after stripping @\69mport is removed completely
    const emptied = makeFakeStyleEl(
      { style: 'background: url(https://evil.test/leak.png)' },
      '@\\69mport "https://evil.test/x.css";',
    );
    sanitizeSvgElement(emptied);
    assert.equal(emptied.isRemoved, true);
  });

  test('embedRuntime wires sanitizeSvgStyleCss across pre-clean, DOMPurify hook, and post-parse SVG style elements', () => {
    assert.match(embedRuntimeSrc, /import\s*\{\s*isUnsafeCssStyle,\s*normalizeCssForFilter,\s*SVG_URL_ATTRS\s*\}\s*from\s*'\.\/cssFilter\.ts'/);
    assert.match(embedRuntimeSrc, /export function sanitizeSvgStyleCss\(/);
    assert.match(embedRuntimeSrc, /export function sanitizeSvgElement\(/);
    assert.match(embedRuntimeSrc, /if \(tag === 'style'\)/);
    assert.match(embedRuntimeSrc, /el\.localName\.toLowerCase\(\) === 'style'/);
    assert.equal(embedRuntimeSrc.includes('data:(?!image\\/)'), false);
  });
});
