import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';

const appDir = path.resolve(import.meta.dirname, '..');
const notesCss = fs.readFileSync(path.join(appDir, 'src', 'styles', 'notes.css'), 'utf8');
const notesDir = path.join(appDir, 'src', 'components', 'notes');
const richDir = path.join(notesDir, 'rich');
const richEditor = [
  fs.readFileSync(path.join(notesDir, 'RichNoteEditor.tsx'), 'utf8'),
  ...fs
    .readdirSync(richDir)
    .filter((f) => /\.(ts|tsx)$/.test(f))
    .sort()
    .map((f) => fs.readFileSync(path.join(richDir, f), 'utf8')),
].join('\n');
const noteEditor = fs.readFileSync(path.join(notesDir, 'NoteEditor.tsx'), 'utf8');

describe('Notes code block no-wrap and horizontal scroll guardrails', () => {
  test('RichNoteEditor CodeBlockNodeView overrides NodeViewContent default pre-wrap inline style', () => {
    assert.match(
      richEditor,
      /<NodeViewContent[^>]*className="nw-code-content"[^>]*style=\{\{\s*whiteSpace:\s*'pre'\s*\}\}/,
      'CodeBlockNodeView must pass style={{ whiteSpace: "pre" }} to override @tiptap/react default pre-wrap',
    );
  });

  test('notes.css disables wrapping and enables horizontal scrolling for Live and Read code blocks', () => {
    const codePreBlock = notesCss.match(/\.ProseMirror\.nw-prosemirror \.nw-code-pre[\s\S]*?\n\}/);
    assert.ok(codePreBlock, 'missing .ProseMirror.nw-prosemirror .nw-code-pre rule');
    assert.match(codePreBlock[0], /white-space:\s*pre;/);
    assert.match(codePreBlock[0], /overflow-x:\s*auto;/);
    assert.match(codePreBlock[0], /word-break:\s*normal;/);
    assert.match(codePreBlock[0], /overflow-wrap:\s*normal;/);

    const contentBlock = notesCss.match(/\.ProseMirror\.nw-prosemirror \.nw-code-pre \.nw-code-content[\s\S]*?\n\}/);
    assert.ok(contentBlock, 'missing .nw-code-content width/padding preservation rule');
    assert.match(contentBlock[0], /min-width:\s*100%;/);
    assert.match(contentBlock[0], /width:\s*max-content;/);
    assert.match(contentBlock[0], /white-space:\s*pre;/);

    const readPreBlock = notesCss.match(/\.note-read-view pre\s*\{[\s\S]*?\n\}/);
    assert.ok(readPreBlock, 'missing .note-read-view pre rule');
    assert.match(readPreBlock[0], /white-space:\s*pre;/);
    assert.match(readPreBlock[0], /overflow-x:\s*auto;/);
    assert.match(readPreBlock[0], /word-break:\s*normal;/);

    const readCodeBlock = notesCss.match(/\.note-read-view pre > code\s*\{[\s\S]*?\n\}/);
    assert.ok(readCodeBlock, 'missing .note-read-view pre > code rule');
    assert.match(readCodeBlock[0], /min-width:\s*100%;/);
    assert.match(readCodeBlock[0], /width:\s*max-content;/);
    assert.match(readCodeBlock[0], /white-space:\s*pre;/);

    assert.match(
      notesCss,
      /@media\s*\(hover:\s*hover\)\s*and\s*\(pointer:\s*fine\)\s*\{[\s\S]*?\.nw-prosemirror \.nw-code-pre::-webkit-scrollbar-thumb[\s\S]*?background:\s*var\(--sb-thumb\);/,
      'desktop code block horizontal scrollbar thumb must stay subtly visible when overflowing',
    );
  });

  test('in-note find scrolling reveals horizontally off-screen code block matches in Live and Read modes', () => {
    assert.match(richEditor, /const codePre = el\.closest<HTMLElement>\('pre'\);/);
    assert.match(noteEditor, /const codePre = el\.closest<HTMLElement>\('pre'\);/);
  });
});
