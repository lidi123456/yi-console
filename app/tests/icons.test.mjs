import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const APP_SRC = path.resolve(__dirname, '../src');
const ICON_TSX = path.join(APP_SRC, 'components/Icon.tsx');

function parseRecordKeys(src, declName) {
  const re = new RegExp(`export const ${declName} = \\{([\\s\\S]*?)\\n\\} as const satisfies Record<`);
  const match = src.match(re);
  assert.ok(match, `expected ${declName} record in Icon.tsx`);
  const entries = new Map();
  for (const line of match[1].split('\n')) {
    const m = line.match(/^\s*(?:'([^']+)'|([a-zA-Z0-9_]+))\s*:\s*'([^']+)'/);
    if (m) entries.set(m[1] ?? m[2], m[3]);
  }
  return entries;
}

function walkTsFiles(dir) {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...walkTsFiles(full));
    else if (/\.tsx?$/.test(entry.name)) out.push(full);
  }
  return out;
}

describe('Icon glyph and semantic alias architecture', () => {
  const iconSrc = fs.readFileSync(ICON_TSX, 'utf8');
  const glyphs = parseRecordKeys(iconSrc, 'GLYPHS');
  const semantic = parseRecordKeys(iconSrc, 'SEMANTIC_ICONS');
  const allIconNames = new Set([...glyphs.keys(), ...semantic.keys()]);

  test('every semantic icon alias maps to a real glyph and keeps distinct product domains decoupled', () => {
    assert.ok(glyphs.size >= 100, `expected >= 100 glyphs, got ${glyphs.size}`);
    for (const [alias, target] of semantic) {
      assert.ok(glyphs.has(target), `SEMANTIC_ICONS.${alias} targets missing glyph "${target}"`);
      assert.equal(glyphs.has(alias), false, `semantic alias "${alias}" must not collide with GLYPHS`);
    }
    assert.equal(semantic.get('aiReview'), 'sparkles');
    assert.equal(semantic.get('noteProposal'), 'fileCheck');
  });

  test('Icon component enforces strict IconName without widening to string or prototype-chain lookups', () => {
    assert.match(iconSrc, /export function Icon\(\{\s*name,\s*size = 18\s*\}: \{\s*name: IconName;\s*size\?: number\s*\}\)/);
    assert.doesNotMatch(iconSrc, /name:\s*keyof typeof [a-zA-Z0-9_]+\s*\|\s*string/);
    assert.match(iconSrc, /Object\.prototype\.hasOwnProperty\.call/);
    assert.doesNotMatch(iconSrc, /\bin\s+(?:SEMANTIC_ICONS|GLYPHS)\b/);
  });

  test('every static <Icon name="..."> across app/src resolves to a defined IconName', () => {
    const bad = [];
    for (const file of walkTsFiles(APP_SRC)) {
      const text = fs.readFileSync(file, 'utf8');
      const lines = text.split('\n');
      for (let i = 0; i < lines.length; i++) {
        for (const m of lines[i].matchAll(/<Icon\s+name=["']([^"']+)["']/g)) {
          if (!allIconNames.has(m[1])) {
            bad.push(`${path.relative(APP_SRC, file)}:${i + 1} -> "${m[1]}"`);
          }
        }
      }
    }
    assert.deepEqual(bad, [], `unknown static <Icon name=...> found:\n${bad.join('\n')}`);
  });

  test('every static UI menu/entry icon literal resolves to a defined IconName', () => {
    const skip = new Set([
      'bots.ts',
      'components/ConnectorIcons.tsx',
      'components/ConnectorsView.tsx',
    ]);
    const bad = [];
    for (const file of walkTsFiles(APP_SRC)) {
      const rel = path.relative(APP_SRC, file).replace(/\\/g, '/');
      if (skip.has(rel)) continue;
      const text = fs.readFileSync(file, 'utf8');
      const lines = text.split('\n');
      for (let i = 0; i < lines.length; i++) {
        for (const m of lines[i].matchAll(/\bicon\s*:\s*['"]([a-zA-Z0-9_-]+)['"]/g)) {
          if (!allIconNames.has(m[1])) {
            bad.push(`${rel}:${i + 1} -> icon: "${m[1]}"`);
          }
        }
      }
    }
    assert.deepEqual(bad, [], `unknown static icon literal found:\n${bad.join('\n')}`);
  });

  test('AI code review call sites use semantic aiReview / helpers instead of hardcoding raw glyphs', () => {
    const reviewFiles = [
      'components/GitHistory.tsx',
      'components/filepanel/GitCommitDock.tsx',
      'components/filepanel/TabBar.tsx',
      'components/filepanel/fileMenus.ts',
      'components/ReviewTab.tsx',
      'components/SideChatTab.tsx',
      'components/SessionActions.ts',
      'components/Home.tsx',
      'components/ContextRefBar.tsx',
      'components/ChatView.tsx',
    ];
    for (const rel of reviewFiles) {
      const content = fs.readFileSync(path.join(APP_SRC, rel), 'utf8');
      assert.doesNotMatch(
        content,
        /['"]sparkles['"]/,
        `${rel} must use semantic "aiReview" / sideSessionIcon / fileTabIcon instead of hardcoding "sparkles"`,
      );
      assert.doesNotMatch(
        content,
        /['"]fileCheck['"]/,
        `${rel} must use semantic "aiReview" instead of raw glyph "fileCheck"`,
      );
    }
    const composerSrc = fs.readFileSync(path.join(APP_SRC, 'components/Composer.tsx'), 'utf8');
    assert.match(
      composerSrc,
      /icon:\s*sideSessionIcon\(!!sc\.review\)/,
      'Composer @ side-chat mention items must distinguish AI review sessions via sideSessionIcon',
    );
  });

  test('Notes and Notebook pending proposal banners use semantic noteProposal instead of sharing aiReview or raw sparkles', () => {
    const noteProposalFiles = [
      'components/notes/HtmlArtifactView.tsx',
      'components/notes/NoteTabPane.tsx',
      'components/notes/NoteDocumentPane.tsx',
      'components/notebook/NotebookView.tsx',
    ];
    for (const rel of noteProposalFiles) {
      const content = fs.readFileSync(path.join(APP_SRC, rel), 'utf8');
      assert.match(content, /<Icon name="noteProposal"/, `${rel} should render semantic noteProposal icon`);
      assert.doesNotMatch(content, /<Icon name="review"/, `${rel} must not reference removed legacy "review" icon`);
      assert.doesNotMatch(content, /<Icon name="sparkles"/, `${rel} must use semantic "noteProposal" instead of hardcoded "sparkles"`);
    }
  });
});
