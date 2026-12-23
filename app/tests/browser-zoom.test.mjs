import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  CHROME_ZOOM_LEVELS,
  clampZoom,
  formatZoomPct,
  isDefaultZoom,
  MAX_ZOOM,
  MIN_ZOOM,
  stepZoom,
} from '../src/browserZoom.ts';
import { findNativeDownloadIndex, isExecutableFileName } from '../src/browserDownloadUtils.ts';
import { computeAnchoredPopoverPos } from '../src/browserPopoverPos.ts';

describe('browserZoom helpers', () => {
  test('clampZoom bounds values cleanly and handles non-finite input', () => {
    assert.equal(clampZoom(1), 1);
    assert.equal(clampZoom(1.25), 1.25);
    assert.equal(clampZoom(0.1), MIN_ZOOM);
    assert.equal(clampZoom(5), MAX_ZOOM);
    assert.equal(clampZoom(Number.NaN), 1);
    assert.equal(clampZoom(Number.POSITIVE_INFINITY), 1);
  });

  test('stepZoom follows Chrome discrete zoom presets and respects effective viewport bounds', () => {
    assert.equal(stepZoom(1, 1), 1.1);
    assert.equal(stepZoom(1.1, 1), 1.25);
    assert.equal(stepZoom(1, -1), 0.9);
    assert.equal(stepZoom(0.9, -1), 0.8);
    assert.equal(stepZoom(MAX_ZOOM, 1), MAX_ZOOM);
    assert.equal(stepZoom(MIN_ZOOM, -1), MIN_ZOOM);

    let z = MIN_ZOOM;
    for (let i = 1; i < CHROME_ZOOM_LEVELS.length; i++) {
      z = stepZoom(z, 1);
      assert.equal(z, CHROME_ZOOM_LEVELS[i]);
    }

    assert.equal(clampZoom(0.33, 0.47, 3.0), 0.47);
    assert.equal(stepZoom(0.5, -1, 0.47, 3.0), 0.47);
    assert.equal(stepZoom(0.47, -1, 0.47, 3.0), 0.47);
    assert.equal(stepZoom(0.47, 1, 0.47, 3.0), 0.5);
    assert.equal(stepZoom(2.5, 1, 0.25, 2.75), 2.75);
    assert.equal(stepZoom(2.75, 1, 0.25, 2.75), 2.75);
  });

  test('isDefaultZoom and formatZoomPct report exact states', () => {
    assert.equal(isDefaultZoom(1), true);
    assert.equal(isDefaultZoom(1.001), true);
    assert.equal(isDefaultZoom(1.1), false);
    assert.equal(formatZoomPct(1), '100%');
    assert.equal(formatZoomPct(1.25), '125%');
    assert.equal(formatZoomPct(0.67), '67%');
  });

  test('isExecutableFileName detects dangerous executables and scripts', () => {
    for (const name of ['setup.exe', 'patch.MSI', 'C:\\temp\\run.bat', '/tmp/a.cmd', 'install.ps1', 'shortcut.lnk', 'drop.vbs']) {
      assert.equal(isExecutableFileName(name), true, `expected executable: ${name}`);
    }
    for (const safe of ['video.mp4', 'report.pdf', 'notes.txt', 'photo.PNG', 'archive.zip', 'noext']) {
      assert.equal(isExecutableFileName(safe), false, `expected safe: ${safe}`);
    }
  });

  test('findNativeDownloadIndex isolates concurrent downloads of the same URL by downloadId', () => {
    const list = [
      {
        id: 'ndl-2',
        name: 'report.pdf',
        url: 'https://example.com/report.pdf',
        state: 'inProgress',
        path: 'C:\\Downloads\\report (1).pdf',
        receivedBytes: 100,
        totalBytes: 1000,
        updatedAt: 20,
      },
      {
        id: 'ndl-1',
        name: 'report.pdf',
        url: 'https://example.com/report.pdf',
        state: 'inProgress',
        path: 'C:\\Downloads\\report.pdf',
        receivedBytes: 200,
        totalBytes: 1000,
        updatedAt: 10,
      },
    ];
    assert.equal(
      findNativeDownloadIndex(list, {
        downloadId: 'ndl-1',
        url: 'https://example.com/report.pdf',
        name: 'report.pdf',
        inProgressOnly: false,
      }),
      1,
    );
    assert.equal(
      findNativeDownloadIndex(list, {
        downloadId: 'ndl-missing',
        url: 'https://example.com/report.pdf',
        name: 'report.pdf',
        inProgressOnly: false,
      }),
      -1,
    );
    assert.equal(
      findNativeDownloadIndex(list, {
        path: 'C:\\Downloads\\report (1).pdf',
        inProgressOnly: true,
      }),
      0,
    );
  });

  test('computeAnchoredPopoverPos right-aligns, left-aligns, and clamps to viewport edges', () => {
    // Right-aligned below a top-right download button
    assert.deepEqual(
      computeAnchoredPopoverPos({
        anchor: { left: 1230, right: 1258, top: 84, bottom: 112 },
        pop: { width: 300, height: 220 },
        viewport: { width: 1280, height: 800 },
        align: 'right',
        gap: 6,
        margin: 8,
      }),
      { left: 958, top: 118 },
    );

    // Narrow viewport clamps right-aligned popover against left margin
    assert.deepEqual(
      computeAnchoredPopoverPos({
        anchor: { left: 100, right: 128, top: 84, bottom: 112 },
        pop: { width: 300, height: 220 },
        viewport: { width: 360, height: 800 },
        align: 'right',
        gap: 6,
        margin: 8,
      }),
      { left: 8, top: 118 },
    );

    // Left-aligned bookmark folder clamps against right edge when near viewport right
    assert.deepEqual(
      computeAnchoredPopoverPos({
        anchor: { left: 1120, right: 1220, top: 120, bottom: 144 },
        pop: { width: 244, height: 200 },
        viewport: { width: 1280, height: 800 },
        align: 'left',
        gap: 4,
        margin: 8,
      }),
      { left: 1028, top: 148 },
    );

    // Short viewport clamps vertical top so bottom stays in view
    assert.deepEqual(
      computeAnchoredPopoverPos({
        anchor: { left: 900, right: 928, top: 100, bottom: 128 },
        pop: { width: 300, height: 320 },
        viewport: { width: 1280, height: 400 },
        align: 'right',
        gap: 6,
        margin: 8,
      }),
      { left: 628, top: 72 },
    );
  });

  test('BrowserDownloadsControl stays rendered when downloads list is empty', () => {
    const here = path.dirname(fileURLToPath(import.meta.url));
    const src = fs.readFileSync(path.join(here, '../src/components/BrowserChrome.tsx'), 'utf8');
    const start = src.indexOf('export function BrowserDownloadsControl');
    assert.notEqual(start, -1, 'BrowserDownloadsControl should exist in BrowserChrome.tsx');
    const body = src.slice(start);
    assert.doesNotMatch(
      body,
      /if\s*\(\s*downloads\.length\s*===\s*0[^)]*\)\s*return\s+null/,
      'BrowserDownloadsControl must remain mounted even before any download is triggered',
    );
  });
});
