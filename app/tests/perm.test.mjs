import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_DIR = path.resolve(__dirname, '..');

describe('permModes unknown-mode preservation contract', () => {
  test('perm.ts maps allowed modes in order and preserves unknown modes by raw name', () => {
    const src = fs.readFileSync(path.join(APP_DIR, 'src/perm.ts'), 'utf8');
    assert.ok(
      !src.includes('getPermModesList().filter('),
      'permModes must not filter getPermModesList(), which drops unknown agent modes',
    );
    assert.ok(
      src.includes('allowed.map((m) => known.get(m) ?? [m, m, \'\'])'),
      'permModes must map over allowed and fall back to raw mode name for unknown modes',
    );
  });
});
