import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  isHttpPreviewBase,
  isStreamingImageSrc,
  parseSvgDataUrlDimensions,
  resolveImageDimensions,
  supportsDirectProtocolPreview,
} from '../src/previewSupport.ts';

function toSvgBase64Url(svg) {
  return `data:image/svg+xml;base64,${Buffer.from(svg, 'utf8').toString('base64')}`;
}

describe('previewSupport helpers', () => {
  test('isHttpPreviewBase enables streaming only for HTTP(S) preview bases', () => {
    assert.equal(isHttpPreviewBase('http://ahfs.localhost/'), true);
    assert.equal(isHttpPreviewBase('https://example.com/fsv/'), true);
    assert.equal(isHttpPreviewBase('http://127.0.0.1:3001/fsv/'), true);
    assert.equal(isHttpPreviewBase('ahfs://localhost/'), false);
    assert.equal(isHttpPreviewBase('ahfs://tok/a.png'), false);
    assert.equal(isHttpPreviewBase(''), false);
  });

  test('supportsDirectProtocolPreview allows HTTP(S) and Tauri ahfs:// bases for images and PDFs', () => {
    assert.equal(supportsDirectProtocolPreview('http://ahfs.localhost/'), true);
    assert.equal(supportsDirectProtocolPreview('https://example.com/fsv/'), true);
    assert.equal(supportsDirectProtocolPreview('ahfs://localhost/'), true);
    assert.equal(supportsDirectProtocolPreview('AHFS://localhost/'), true);
    assert.equal(supportsDirectProtocolPreview('data:image/png;base64,AA=='), false);
    assert.equal(supportsDirectProtocolPreview(''), false);
  });

  test('isStreamingImageSrc distinguishes URLs from inline data/blob URLs', () => {
    assert.equal(isStreamingImageSrc('http://ahfs.localhost/tok/a.png'), true);
    assert.equal(isStreamingImageSrc('ahfs://localhost/tok/a.png'), true);
    assert.equal(isStreamingImageSrc('/fsv/tok/a.png'), true);
    assert.equal(isStreamingImageSrc('data:image/png;base64,AA=='), false);
    assert.equal(isStreamingImageSrc('blob:http://localhost/123'), false);
    assert.equal(isStreamingImageSrc(''), false);
  });

  test('parseSvgDataUrlDimensions and resolveImageDimensions handle WebKit SVG edge cases', () => {
    // Positive natural dimensions pass through unchanged.
    assert.deepEqual(resolveImageDimensions(800, 600, 'http://ahfs.localhost/tok/a.png'), { w: 800, h: 600 });

    // Base64 SVG with viewBox and no width/height.
    const viewBoxOnly = toSvgBase64Url('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 640 360"><rect width="640" height="360"/></svg>');
    assert.deepEqual(parseSvgDataUrlDimensions(viewBoxOnly), { w: 640, h: 360 });
    assert.deepEqual(resolveImageDimensions(0, 0, viewBoxOnly), { w: 640, h: 360 });

    // URI-encoded SVG with comma-separated viewBox.
    const uriSvg = `data:image/svg+xml;charset=utf-8,${encodeURIComponent('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0, 0, 120, 80"></svg>')}`;
    assert.deepEqual(parseSvgDataUrlDimensions(uriSvg), { w: 120, h: 80 });
    assert.deepEqual(resolveImageDimensions(0, 0, uriSvg), { w: 120, h: 80 });

    // Explicit width/height in px takes precedence.
    const explicitPx = toSvgBase64Url('<svg xmlns="http://www.w3.org/2000/svg" width="200px" height="100px" viewBox="0 0 24 24"></svg>');
    assert.deepEqual(parseSvgDataUrlDimensions(explicitPx), { w: 200, h: 100 });

    // Percentage width/height (and hyphenated attributes like stroke-width) fall back to viewBox.
    const pctSvg = toSvgBase64Url('<svg xmlns="http://www.w3.org/2000/svg" stroke-width="2" width="100%" height="100%" viewBox="0 0 24 24"></svg>');
    assert.deepEqual(parseSvgDataUrlDimensions(pctSvg), { w: 24, h: 24 });

    // Sub-1 viewBox scales cleanly while preserving aspect ratio.
    const tinySvg = toSvgBase64Url('<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 0.5 0.25"></svg>');
    assert.deepEqual(parseSvgDataUrlDimensions(tinySvg), { w: 2, h: 1 });

    // SVG with neither numeric width/height nor viewBox falls back to 300x300.
    const bareSvg = toSvgBase64Url('<svg xmlns="http://www.w3.org/2000/svg"><circle cx="10" cy="10" r="5"/></svg>');
    assert.equal(parseSvgDataUrlDimensions(bareSvg), null);
    assert.deepEqual(resolveImageDimensions(0, 0, bareSvg), { w: 300, h: 300 });

    // Corrupt / non-SVG data URLs with 0x0 never throw and fall back to 300x300.
    assert.equal(parseSvgDataUrlDimensions('data:image/svg+xml;base64,%%%not-base64%%%'), null);
    assert.deepEqual(resolveImageDimensions(0, 0, 'data:image/svg+xml;base64,%%%not-base64%%%'), { w: 300, h: 300 });
    assert.equal(parseSvgDataUrlDimensions('data:image/png;base64,AA=='), null);
    assert.deepEqual(resolveImageDimensions(0, 0, 'data:image/png;base64,AA=='), { w: 300, h: 300 });

    // Semicolon parameters with spaces and leading XML comments containing decoy <svg> tags.
    const spacedHeader = `data:image/svg+xml; charset=utf-8; base64,${Buffer.from(
      '<!-- <svg width="10" height="10"> decoy --><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 640 360"></svg>',
      'utf8',
    ).toString('base64')}`;
    assert.deepEqual(parseSvgDataUrlDimensions(spacedHeader), { w: 640, h: 360 });

    // Large (>64 KB) Base64 SVG with <svg> at the start parses via prefix decode cleanly.
    const largeFastSvg = toSvgBase64Url(
      `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 500 250"><path d="${'M0 0 '.repeat(14000)}"/></svg>`,
    );
    assert.ok(largeFastSvg.length > 65536);
    assert.deepEqual(parseSvgDataUrlDimensions(largeFastSvg), { w: 500, h: 250 });

    // Large (>40 KB) leading XML comment containing a decoy <svg> falls back to full decode cleanly.
    const hugeCommentSvg = toSvgBase64Url(
      `<!-- <svg width="9" height="9"> ${'x'.repeat(42000)} --><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 200"></svg>`,
    );
    assert.deepEqual(parseSvgDataUrlDimensions(hugeCommentSvg), { w: 400, h: 200 });
  });
});
