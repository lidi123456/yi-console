import { test } from 'node:test';
import assert from 'node:assert/strict';
import { extractNoteImageRefs, parseContextMessage, sameContextRef, serializeContextMessage } from '../src/contextRefs.ts';

test('serializes and parses diff and code context refs cleanly without leaking raw code into user text', () => {
  const refs = [
    {
      kind: 'diff',
      path: 'src/api/handler.ts',
      fromLine: 42,
      toLine: 55,
      added: 6,
      deleted: 3,
      content: '@@ -39,3 +42,6 @@\n-oldCheck(req);\n+await verifySessionToken(req, { strict: true });',
    },
    {
      kind: 'code',
      path: 'docs/guide.md',
      commit: 'a1b2c3d4e5',
      fromLine: 10,
      toLine: 14,
      content: '```ts\nconst nested = "</yi-context>";\n```',
    },
  ];
  const msg = serializeContextMessage('帮我看下这段逻辑有没有边界问题？', refs);
  // First line stays the user's question so daemon auto-title uses it
  assert.equal(msg.split('\n')[0], '帮我看下这段逻辑有没有边界问题？');

  const parsed = parseContextMessage(msg);
  assert.equal(parsed.text, '帮我看下这段逻辑有没有边界问题？');
  assert.equal(parsed.refs.length, 2);

  assert.equal(parsed.refs[0].kind, 'diff');
  assert.equal(parsed.refs[0].path, 'src/api/handler.ts');
  assert.equal(parsed.refs[0].fromLine, 42);
  assert.equal(parsed.refs[0].toLine, 55);
  assert.equal(parsed.refs[0].added, 6);
  assert.equal(parsed.refs[0].deleted, 3);
  assert.equal(parsed.refs[0].content, refs[0].content);

  // Preserves nested triple backticks and literal </yi-context> inside code
  assert.equal(parsed.refs[1].kind, 'code');
  assert.equal(parsed.refs[1].commit, 'a1b2c3d4e5');
  assert.equal(parsed.refs[1].content, refs[1].content);
  assert.equal(sameContextRef(parsed.refs[0], refs[0]), true);
});

test('handles messages with only context refs and plain messages untouched', () => {
  const onlyRef = serializeContextMessage('', [
    { kind: 'code', path: 'Untitled-1', untitled: true, fromLine: 5, toLine: 5, content: 'const x = 1;' },
  ]);
  const parsed = parseContextMessage(onlyRef);
  assert.equal(parsed.text, '');
  assert.equal(parsed.refs.length, 1);
  assert.equal(parsed.refs[0].untitled, true);
  assert.equal(parsed.refs[0].fromLine, 5);
  assert.equal(parsed.refs[0].toLine, 5);

  const plain = parseContextMessage('普通消息没有上下文块');
  assert.equal(plain.text, '普通消息没有上下文块');
  assert.deepEqual(plain.refs, []);
});

test('serializes and parses note context refs with vault, label, and optional excerpt range', () => {
  const wholeNote = {
    kind: 'note',
    path: 'account.md',
    vaultId: 'default',
    label: 'Account',
    fromLine: 1,
    toLine: 12,
    content: '## Credentials\n\n- [ ] Check SSO',
  };
  const excerptNote = {
    kind: 'note',
    path: 'account.md',
    vaultId: 'default',
    label: 'Account',
    fromLine: 3,
    toLine: 5,
    comment: 'L3-5',
    content: '- [ ] Check SSO',
  };

  const msg1 = serializeContextMessage('Please polish this document', [wholeNote]);
  assert.equal(msg1.split('\n')[0], 'Please polish this document');
  const p1 = parseContextMessage(msg1);
  assert.equal(p1.text, 'Please polish this document');
  assert.equal(p1.refs.length, 1);
  assert.equal(p1.refs[0].kind, 'note');
  assert.equal(p1.refs[0].vaultId, 'default');
  assert.equal(p1.refs[0].label, 'Account');
  assert.equal(p1.refs[0].comment, undefined);
  assert.equal(p1.refs[0].content, wholeNote.content);

  const msg2 = serializeContextMessage('Rewrite this excerpt', [excerptNote]);
  const p2 = parseContextMessage(msg2);
  assert.equal(p2.text, 'Rewrite this excerpt');
  assert.equal(p2.refs.length, 1);
  assert.equal(p2.refs[0].kind, 'note');
  assert.equal(p2.refs[0].fromLine, 3);
  assert.equal(p2.refs[0].toLine, 5);
  assert.equal(p2.refs[0].comment, 'L3-5');
  assert.equal(p2.refs[0].content, excerptNote.content);
});

test('extracts local note image refs and emits lazy yi_notes get_asset hint with lossless roundtrip', () => {
  const md = [
    '# Feature Spec',
    '',
    '1. Drag divider:',
    '![shot](attachments/image-20261207-200618.png)',
    '![whiteboard](attachments/arch.excalidraw.png "Architecture")',
    '![[attachments/spaced shot.webp|400]]',
    '![remote](https://example.com/skip.png)',
    '![data](data:image/png;base64,AAA)',
    '`![inline](attachments/ignore-code.png)`',
    '```md',
    '![fenced](attachments/ignore-fence.png)',
    '```',
  ].join('\n');

  assert.deepEqual(extractNoteImageRefs(md), [
    'attachments/image-20261207-200618.png',
    'attachments/arch.excalidraw.png',
    'attachments/spaced shot.webp',
  ]);

  const ref = {
    kind: 'note',
    path: 'Specs/Feature.md',
    vaultId: 'v-main',
    label: 'Feature',
    fromLine: 1,
    toLine: 12,
    content: md,
  };
  const msg = serializeContextMessage('Review these mockups', [ref]);
  assert.ok(msg.includes('embedded images: attachments/image-20261207-200618.png, attachments/arch.excalidraw.png, attachments/spaced shot.webp'));
  assert.ok(msg.includes('"action":"get_asset"'));
  assert.ok(msg.includes('"vaultId":"v-main"'));
  assert.ok(msg.includes('"notePath":"Specs/Feature.md"'));
  assert.ok(msg.includes('editable Excalidraw whiteboards (attachments/arch.excalidraw.png) also support get_board and patch_board'));

  const parsed = parseContextMessage(msg);
  assert.equal(parsed.text, 'Review these mockups');
  assert.equal(parsed.refs.length, 1);
  assert.equal(parsed.refs[0].content, md);
});

test('round-trips quote, paste, and dom context refs cleanly', () => {
  const refs = [
    {
      kind: 'quote',
      path: '#12',
      label: 'Quote #12',
      quoteSeq: 12,
      quoteSource: 'chat',
      fromLine: 1,
      toLine: 2,
      content: 'Upstream gateway returned 504\nRetry with backoff',
    },
    {
      kind: 'paste',
      path: 'paste.txt',
      label: 'Pasted text',
      fromLine: 1,
      toLine: 20,
      content: 'Error: ECONNREFUSED\n    at TCPConnectWrap',
    },
    {
      kind: 'dom',
      path: 'app/src/PayButton.tsx',
      label: '<PayButton>',
      selector: 'button.pay-cta',
      component: 'PayButton',
      sourceFile: 'app/src/PayButton.tsx',
      sourceLine: 42,
      comment: 'Remove extra top margin',
      fromLine: 42,
      toLine: 42,
      content: 'Selector: button.pay-cta\nmargin-top: 14px;',
    },
  ];
  const msg = serializeContextMessage('Please fix all three', refs);
  const parsed = parseContextMessage(msg);
  assert.equal(parsed.text, 'Please fix all three');
  assert.equal(parsed.refs.length, 3);
  assert.equal(parsed.refs[0].kind, 'quote');
  assert.equal(parsed.refs[0].quoteSeq, 12);
  assert.equal(parsed.refs[0].quoteSource, 'chat');
  assert.equal(parsed.refs[1].kind, 'paste');
  assert.equal(parsed.refs[1].toLine, 20);
  assert.equal(parsed.refs[2].kind, 'dom');
  assert.equal(parsed.refs[2].component, 'PayButton');
  assert.equal(parsed.refs[2].sourceFile, 'app/src/PayButton.tsx');
  assert.equal(parsed.refs[2].sourceLine, 42);
  assert.equal(parsed.refs[2].comment, 'Remove extra top margin');
});
