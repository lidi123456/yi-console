import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import {
  applySingleDiffHunk,
  computeNoteDiff,
  mergeFrontmatterWithBody,
  rejectSingleDiffHunk,
  splitFrontmatter,
  splitLiveDoc,
} from '../src/components/notes/noteDiff.ts';
import { markdownToTiptapDoc, tiptapDocToMarkdown } from '../src/components/notes/noteMarkdown.ts';

describe('notes noteDiff and splitLiveDoc', () => {
  it('promotes existing leading H1 when enabled and preserves newly typed H1 when promoteLeadingH1 is false', () => {
    const withH1 = '---\nstatus: todo\n---\n# Title\n\nBody paragraph\n';
    const promoted = splitLiveDoc(withH1, true);
    assert.equal(promoted.hasLeadingH1, true);
    assert.equal(promoted.body, 'Body paragraph\n');
    assert.equal(promoted.prefix + promoted.body, withH1);

    // When a note loaded without a leading H1, typing `# New Heading` on line 1 must stay in body
    const newlyTypedH1 = '---\nstatus: todo\n---\n# New Heading\n';
    const keptInBody = splitLiveDoc(newlyTypedH1, false);
    assert.equal(keptInBody.hasLeadingH1, false);
    assert.equal(keptInBody.prefix, '---\nstatus: todo\n---\n');
    assert.equal(keptInBody.body, '# New Heading\n');
    assert.equal(keptInBody.prefix + keptInBody.body, newlyTypedH1);
  });

  it('keeps leading horizontal rule intact when no YAML frontmatter exists', () => {
    const hrDoc = '---\n\nParagraph after divider\n';
    const fm = splitFrontmatter(hrDoc);
    assert.equal(fm.prefix, '');
    assert.equal(fm.body, hrDoc);
  });

  it('selectively accepts and rejects individual diff hunks without losing remaining edits', () => {
    const current = '---\nstatus: todo\n---\nline 1\nline 2\nline 3\nline 4\n';
    const proposed = '---\nstatus: todo\n---\nline 1 edited\nline 2\nline 3\nline 4 edited\n';

    const summary = computeNoteDiff(current, proposed);
    assert.equal(summary.hunks.length, 2);

    // Reject hunk 1 -> only hunk 2 remains in proposed
    const afterReject = rejectSingleDiffHunk(current, proposed, summary.hunks[0].id);
    assert.equal(afterReject, '---\nstatus: todo\n---\nline 1\nline 2\nline 3\nline 4 edited\n');

    const remaining = computeNoteDiff(current, afterReject);
    assert.equal(remaining.hunks.length, 1);

    // Accept the remaining hunk
    const finalRaw = applySingleDiffHunk(current, afterReject, remaining.hunks[0].id);
    assert.equal(finalRaw, afterReject);
    assert.equal(computeNoteDiff(finalRaw, afterReject).hunks.length, 0);
  });

  it('merges newly persisted frontmatter with in-flight body typing without losing edits or misparsing dividers', () => {
    const oldRaw = '---\nstatus: todo\n---\n# Title\nBody before';
    const patchedRaw = '---\nstatus: in_progress\n---\n# Title\nBody before';
    const latestDraft = '---\nstatus: todo\n---\n# Title\nBody before + typed while saving';
    const oldFm = splitFrontmatter(oldRaw).prefix;

    assert.equal(
      mergeFrontmatterWithBody(patchedRaw, latestDraft, oldFm),
      '---\nstatus: in_progress\n---\n# Title\nBody before + typed while saving',
    );

    // Note started with no frontmatter (oldFm = '') and user typed two `---` dividers while property save ran
    const noFmPatched = '---\nstatus: todo\n---\nPlain start';
    const dividerDraft = '---\nSection A\n---\nPlain start';
    assert.equal(
      mergeFrontmatterWithBody(noFmPatched, dividerDraft, ''),
      '---\nstatus: todo\n---\n---\nSection A\n---\nPlain start',
    );
  });
});

describe('notes rich WYSIWYG Markdown <-> Tiptap codec', () => {
  it('roundtrips headings, inline marks, wikilinks, task lists, tables, whiteboards, mermaid, and math', () => {
    const md = [
      '## Architecture Overview',
      '',
      'Supports **bold with `inlineCode` inside**, *italic*, ~~strike~~, [[Roadmap]], and [[Spec|Full Spec]].',
      '',
      '- [x] Completed task',
      '- [ ] Pending task',
      '',
      '![Whiteboard](attachments/board-1.excalidraw.png)',
      '',
      '![[../assets/board-2.excalidraw.png]]',
      '',
      '```mermaid',
      'flowchart LR',
      '  A --> B',
      '```',
      '',
      '$$',
      'E = mc^2',
      '$$',
      '',
      '```ts',
      'const ignored = "$$not_math$$ [[NotALink]]";',
      '```',
      '',
      '| Name | Value |',
      '| --- | --- |',
      '| alpha | 1 |',
      '',
      '---',
      '',
    ].join('\n');

    const doc = markdownToTiptapDoc(md);
    const types = (doc.content ?? []).map((n) => n.type);
    assert.deepEqual(types, [
      'heading',
      'paragraph',
      'taskList',
      'noteWhiteboard',
      'noteWhiteboard',
      'noteMermaid',
      'noteMath',
      'codeBlock',
      'table',
      'horizontalRule',
    ]);

    const out = tiptapDocToMarkdown(doc);
    assert.ok(out.includes('## Architecture Overview'), out);
    assert.ok(out.includes('**bold with **') || out.includes('**`inlineCode`**') || out.includes('`inlineCode`'), out);
    assert.ok(out.includes('[[Roadmap]]') && out.includes('[[Spec|Full Spec]]'), out);
    assert.ok(out.includes('- [x] Completed task') && out.includes('- [ ] Pending task'), out);
    assert.ok(out.includes('![Whiteboard](attachments/board-1.excalidraw.png)'), out);
    assert.ok(out.includes('![[../assets/board-2.excalidraw.png]]'), out);
    assert.ok(out.includes('```mermaid\nflowchart LR\n  A --> B\n```'), out);
    assert.ok(out.includes('$$\nE = mc^2\n$$'), out);
    assert.ok(out.includes('const ignored = "$$not_math$$ [[NotALink]]";'), out);
    assert.ok(out.includes('| Name | Value |\n| --- | --- |\n| alpha | 1 |'), out);
    assert.ok(out.includes('---'), out);
  });
});
