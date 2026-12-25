import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { Marked } from 'marked';
import {
  CHAT_ALLOWED_ATTR,
  CHAT_ALLOWED_TAGS,
  CHAT_URI_SAFE_DATA_ATTR,
  createNoRawHtmlExtension,
  createNoteBareLinkExtension,
  extractCodespanRawText,
  noteDefaultLabel,
  renderNoteLinkHtml,
} from '../src/chatMarkdownHtml.ts';
import {
  buildNoteUrl,
  extractNoteArtifactMeta,
  filterSessionComposerNoteActivities,
  matchLocalVaultPath,
  parseNoteHref,
  reconcilePendingNoteActivities,
  trimNoteUrlCandidate,
  upsertNoteActivity,
} from '../src/chatNoteParse.ts';
import { noteTabPath, parseNoteTab } from '../src/noteTabPath.ts';

const escAttr = (s) =>
  s.replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;').replace(/>/g, '&gt;');

function createChatNoteTestParser() {
  return new Marked(
    {
      gfm: true,
      breaks: true,
      renderer: {
        link({ href, title, tokens }) {
          const rawHref = (href ?? '').trim();
          if (/^yi-note:/i.test(rawHref)) {
            const note = parseNoteHref(rawHref);
            if (!note) return this.parser.parseInline(tokens) || escAttr(rawHref);
            const label = this.parser.parseInline(tokens) || escAttr(noteDefaultLabel(note));
            return renderNoteLinkHtml(note, label, title);
          }
          return false;
        },
        codespan(token) {
          if (!token.inLink) {
            const note = parseNoteHref(extractCodespanRawText(token));
            if (note) return renderNoteLinkHtml(note, escAttr(noteDefaultLabel(note)));
          }
          return false;
        },
      },
    },
    createNoRawHtmlExtension(),
    createNoteBareLinkExtension(),
  );
}

describe('parseNoteHref & buildNoteUrl', () => {
  test('parses valid yi-note:// URLs with Unicode, spaces, case-insensitive schemes, and anchors', () => {
    assert.deepEqual(parseNoteHref('yi-note://default/AI%20Artifacts/yi-console/Plan.md'), {
      vaultId: 'default',
      path: 'AI Artifacts/yi-console/Plan.md',
    });

    assert.deepEqual(
      parseNoteHref('YI-NOTE://work-1/AI%20Artifacts/%E8%B0%83%E7%A0%94%20%E6%8A%A5%E5%91%8A.ipynb#cell-2'),
      {
        vaultId: 'work-1',
        path: 'AI Artifacts/调研 报告.ipynb',
        anchor: 'cell-2',
      },
    );

    assert.deepEqual(parseNoteHref('Yi-Note://default/Design/Arch.md#API%20%26%20Data%20Model'), {
      vaultId: 'default',
      path: 'Design/Arch.md',
      anchor: 'API & Data Model',
    });

    assert.deepEqual(parseNoteHref('yi-note://default/docs/中文笔记.md#架构设计'), {
      vaultId: 'default',
      path: 'docs/中文笔记.md',
      anchor: '架构设计',
    });

    // Empty trailing fragment omits anchor
    assert.deepEqual(parseNoteHref('yi-note://default/Plan.md#'), {
      vaultId: 'default',
      path: 'Plan.md',
    });

    // Round-trip through buildNoteUrl and noteTabPath
    const url = buildNoteUrl('default', 'AI Artifacts/yi-console/调研 (v2).ipynb', 'cell-3');
    assert.equal(
      url,
      'yi-note://default/AI%20Artifacts/yi-console/%E8%B0%83%E7%A0%94%20%28v2%29.ipynb#cell-3',
    );
    const parsed = parseNoteHref(url);
    assert.deepEqual(parsed, {
      vaultId: 'default',
      path: 'AI Artifacts/yi-console/调研 (v2).ipynb',
      anchor: 'cell-3',
    });
    const tabKey = noteTabPath(parsed.vaultId, parsed.path);
    assert.deepEqual(parseNoteTab(tabKey), {
      vaultId: 'default',
      path: 'AI Artifacts/yi-console/调研 (v2).ipynb',
    });

    // Round-trip anchors containing `#` and query-like `?a=1&b=2`
    const complexAnchorUrl = buildNoteUrl('default', 'Specs/API.md', 'Section #2?a=1&b=2');
    assert.deepEqual(parseNoteHref(complexAnchorUrl), {
      vaultId: 'default',
      path: 'Specs/API.md',
      anchor: 'Section #2?a=1&b=2',
    });
    assert.deepEqual(parseNoteHref('yi-note://default/Specs/API.md#Section #2?a=1&b=2'), {
      vaultId: 'default',
      path: 'Specs/API.md',
      anchor: 'Section #2?a=1&b=2',
    });

    // Shared candidate trimmer preserves balanced parens while removing trailing punctuation & unbalanced `)`
    assert.equal(trimNoteUrlCandidate('(yi-note://default/Plan(v2).md).'.slice(1)), 'yi-note://default/Plan(v2).md');
    assert.equal(trimNoteUrlCandidate('yi-note://default/Eval.ipynb!'), 'yi-note://default/Eval.ipynb');
    assert.equal(trimNoteUrlCandidate('yi-note://default/Spec.md,;'), 'yi-note://default/Spec.md');
  });

  test('rejects invalid schemes, unsafe vaultIds, traversal, trailing dots/spaces, colons/drives, empty segments, and null bytes', () => {
    const invalid = [
      '',
      'https://example.com/a.md',
      'file:///tmp/a.md',
      'javascript:alert(1)',
      'yi-note://',
      'yi-note:///a.md',
      'yi-note://%20/a.md',
      'yi-note://onlyvault',
      'yi-note://onlyvault/',
      'yi-note://./a.md',
      'yi-note://../a.md',
      'yi-note://%2e%2e/a.md',
      'yi-note://..%20/a.md',
      'yi-note://vault./a.md',
      'yi-note://vault%20/a.md',
      'yi-note://a%2Fb/c.md',
      'yi-note://a%5Cb/c.md',
      'yi-note://a:b/c.md',
      'yi-note://a%00b/c.md',
      'yi-note://default/../secret.md',
      'yi-note://default/./secret.md',
      'yi-note://default/%2e%2e/secret.md',
      'yi-note://default/..%20/secret.md',
      'yi-note://default/.../secret.md',
      'yi-note://default/dir./secret.md',
      'yi-note://default/dir%20/secret.md',
      'yi-note://default/note.md.',
      'yi-note://default/note.md%20',
      'yi-note://default//a.md',
      'yi-note://default/dir//a.md',
      'yi-note://default/a.md/',
      'yi-note://default/C:/Windows/win.ini',
      'yi-note://default/C%3A/secret.md',
      'yi-note://default/c:foo.md',
      'yi-note://default/file.md:stream',
      'yi-note://default/a\\b.md',
      'yi-note://default/a%5Cb.md',
      'yi-note://default/a%2Fb.md',
      'yi-note://default/a%00b.md',
      'yi-note://default/a.md#bad%00anchor',
      'yi-note://default/%ZZ/a.md',
      'yi-note://%E0%A4%A/a.md',
    ];
    for (const href of invalid) {
      assert.equal(parseNoteHref(href), null, `expected parseNoteHref(${JSON.stringify(href)}) to return null`);
    }
  });
});

describe('extractNoteArtifactMeta', () => {
  test('returns null for read/non-artifact actions, error envelopes, and escaping paths', () => {
    for (const action of [
      'get',
      'list',
      'search',
      'vaults',
      'delete',
      'undo',
      'toggle_check',
      'link_session',
      'get_asset',
      'get_board',
      '',
    ]) {
      assert.equal(
        extractNoteArtifactMeta(
          { action, args: { vaultId: 'default', path: 'AI Artifacts/Plan.md' } },
          JSON.stringify({
            artifact: {
              vaultId: 'default',
              path: 'AI Artifacts/Plan.md',
              title: 'Plan',
              docKind: 'markdown',
              noteUrl: 'yi-note://default/AI%20Artifacts/Plan.md',
            },
          }),
        ),
        null,
        `action ${JSON.stringify(action)} must not produce an artifact card`,
      );
    }

    assert.equal(
      extractNoteArtifactMeta(
        { action: 'patch_text', args: { path: 'AI Artifacts/Plan.md' } },
        { isError: true, content: [{ type: 'text', text: 'Refused to write note' }] },
      ),
      null,
    );

    assert.equal(
      extractNoteArtifactMeta(
        { action: 'patch_text', args: { path: 'AI Artifacts/Plan.md' } },
        JSON.stringify({ isError: true, content: [{ type: 'text', text: 'Write actions disabled' }] }),
      ),
      null,
    );

    // Snake_case `is_error: true` error envelopes (object and serialized JSON)
    assert.equal(
      extractNoteArtifactMeta(
        { action: 'patch_text', args: { path: 'AI Artifacts/Plan.md' } },
        { is_error: true, content: [{ type: 'text', text: 'Failed to write note' }] },
      ),
      null,
    );
    assert.equal(
      extractNoteArtifactMeta(
        { action: 'patch_text', args: { path: 'AI Artifacts/Plan.md' } },
        JSON.stringify({ is_error: true, items: [{ Text: 'Failed to write note' }] }),
      ),
      null,
    );

    assert.equal(
      extractNoteArtifactMeta(
        { action: 'patch_text', args: { path: '../../etc/passwd' } },
        JSON.stringify({ path: '../escape.md' }),
      ),
      null,
    );
  });

  test('Tier 1 parses raw JSON, double-encoded JSON, items[{Text/Json}], MCP content[], note.meta, and confirm pending responses', () => {
    // Raw JSON string (Claude / Codex style) with top-level artifact header + undoId
    const rawJsonOut = JSON.stringify({
      artifact: {
        vaultId: 'default',
        path: 'AI Artifacts/yi-console/Architecture Plan.md',
        title: 'Architecture Plan',
        docKind: 'markdown',
        artifactType: 'plan',
        noteUrl: 'yi-note://default/AI%20Artifacts/yi-console/Architecture%20Plan.md',
        markdownLink: '[Architecture Plan](yi-note://default/AI%20Artifacts/yi-console/Architecture%20Plan.md)',
      },
      undoId: 'undo-01',
    });
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'create_artifact', args: { title: 'Architecture Plan', artifactType: 'plan' } },
        rawJsonOut,
      ),
      {
        vaultId: 'default',
        path: 'AI Artifacts/yi-console/Architecture Plan.md',
        title: 'Architecture Plan',
        docKind: 'markdown',
        artifactType: 'plan',
        noteUrl: 'yi-note://default/AI%20Artifacts/yi-console/Architecture%20Plan.md',
        action: 'create_artifact',
        undoId: 'undo-01',
      },
    );

    // Double-encoded JSON string (Cursor style) for notebook creation
    const doubleEncodedOut = JSON.stringify(
      JSON.stringify({
        artifact: {
          vaultId: 'research',
          path: 'AI Artifacts/ml/Benchmark.ipynb',
          title: 'Benchmark',
          docKind: 'notebook',
          artifactType: 'analysis',
          noteUrl: 'yi-note://research/AI%20Artifacts/ml/Benchmark.ipynb',
        },
        undoId: 'undo-02',
      }),
    );
    assert.deepEqual(
      extractNoteArtifactMeta({ action: 'create_notebook', args: { vaultId: 'research' } }, doubleEncodedOut),
      {
        vaultId: 'research',
        path: 'AI Artifacts/ml/Benchmark.ipynb',
        title: 'Benchmark',
        docKind: 'notebook',
        artifactType: 'analysis',
        noteUrl: 'yi-note://research/AI%20Artifacts/ml/Benchmark.ipynb',
        action: 'create_notebook',
        undoId: 'undo-02',
      },
    );

    // Kiro-style `{ items: [{ Text }] }` (as JSON string) and `{ items: [{ Json }] }` (as object)
    const kiroTextOut = JSON.stringify({
      items: [
        {
          Text: JSON.stringify({
            artifact: {
              vaultId: 'default',
              path: 'AI Artifacts/ml/Benchmark.ipynb',
              title: 'Benchmark',
              docKind: 'notebook',
              noteUrl: 'yi-note://default/AI%20Artifacts/ml/Benchmark.ipynb',
            },
            undoId: 'undo-03',
          }),
        },
      ],
    });
    assert.deepEqual(
      extractNoteArtifactMeta(
        { params: { action: 'update_notebook', args: { path: 'AI Artifacts/ml/Benchmark.ipynb' } } },
        kiroTextOut,
      ),
      {
        vaultId: 'default',
        path: 'AI Artifacts/ml/Benchmark.ipynb',
        title: 'Benchmark',
        docKind: 'notebook',
        noteUrl: 'yi-note://default/AI%20Artifacts/ml/Benchmark.ipynb',
        action: 'update_notebook',
        undoId: 'undo-03',
      },
    );

    const kiroJsonOut = {
      items: [
        {
          Json: {
            artifact: {
              vaultId: 'default',
              path: 'Notes/Design.md',
              title: 'Design',
              docKind: 'markdown',
              noteUrl: 'yi-note://default/Notes/Design.md',
            },
            undoId: 'undo-04',
          },
        },
      ],
    };
    assert.deepEqual(
      extractNoteArtifactMeta(
        JSON.stringify({ action: 'patch_text', args: { path: 'Notes/Design.md' } }),
        kiroJsonOut,
      ),
      {
        vaultId: 'default',
        path: 'Notes/Design.md',
        title: 'Design',
        docKind: 'markdown',
        noteUrl: 'yi-note://default/Notes/Design.md',
        action: 'patch_text',
        undoId: 'undo-04',
      },
    );

    // MCP `{ content: [{ type: 'text', text }] }` envelope
    const mcpOut = {
      content: [
        {
          type: 'text',
          text: JSON.stringify({
            note: {
              meta: {
                vaultId: 'default',
                path: 'Specs/API.md',
                title: 'API Spec',
              },
            },
            undoId: 'undo-05',
          }),
        },
      ],
      isError: false,
    };
    assert.deepEqual(
      extractNoteArtifactMeta({ action: 'create', args: { title: 'API Spec' } }, mcpOut),
      {
        vaultId: 'default',
        path: 'Specs/API.md',
        title: 'API Spec',
        docKind: 'markdown',
        noteUrl: 'yi-note://default/Specs/API.md',
        action: 'create',
        undoId: 'undo-05',
      },
    );

    // Daily note top-level `meta` response
    const dailyOut = JSON.stringify({
      meta: {
        vaultId: 'default',
        path: 'Daily/2026-12-23.md',
        title: '2026-12-23',
      },
      body: '# 2026-12-23',
    });
    assert.deepEqual(extractNoteArtifactMeta({ action: 'daily', args: {} }, dailyOut), {
      vaultId: 'default',
      path: 'Daily/2026-12-23.md',
      title: '2026-12-23',
      docKind: 'markdown',
      noteUrl: 'yi-note://default/Daily/2026-12-23.md',
      action: 'daily',
    });

    // Confirm-mode pending response (without artifact header)
    const pendingOut = JSON.stringify({
      pendingId: 'pw-9a8b7c6d5e',
      status: 'pending_confirmation',
      path: 'AI Artifacts/Plan.md',
    });
    assert.deepEqual(
      extractNoteArtifactMeta({ action: 'append', args: { vaultId: 'work', title: 'Plan' } }, pendingOut),
      {
        vaultId: 'work',
        path: 'AI Artifacts/Plan.md',
        title: 'Plan',
        docKind: 'markdown',
        noteUrl: 'yi-note://work/AI%20Artifacts/Plan.md',
        action: 'append',
        pendingId: 'pw-9a8b7c6d5e',
      },
    );

    // Empty `params: {}` wrapper must not short-circuit before `arguments` / `input`
    assert.deepEqual(
      extractNoteArtifactMeta(
        { params: {}, arguments: { action: 'create_artifact', args: { title: 'Architecture Plan' } } },
        rawJsonOut,
      ),
      {
        vaultId: 'default',
        path: 'AI Artifacts/yi-console/Architecture Plan.md',
        title: 'Architecture Plan',
        docKind: 'markdown',
        artifactType: 'plan',
        noteUrl: 'yi-note://default/AI%20Artifacts/yi-console/Architecture%20Plan.md',
        action: 'create_artifact',
        undoId: 'undo-01',
      },
    );
    assert.deepEqual(
      extractNoteArtifactMeta(
        { params: {}, arguments: {}, input: { action: 'patch_text', args: { path: 'Specs/API.md' } } },
        'Applied edits.',
      ),
      {
        vaultId: 'default',
        path: 'Specs/API.md',
        title: 'API',
        docKind: 'markdown',
        noteUrl: 'yi-note://default/Specs/API.md',
        action: 'patch_text',
      },
    );
  });

  test('Tier 2 regex-scans truncated JSON and prose output for yi-note:// URLs', () => {
    const truncatedJson =
      '{"artifact":{"vaultId":"default","path":"AI Artifacts/yi-console/Long Report.md","noteUrl":"yi-note://default/AI%20Artifacts/yi-console/Long%20Report.md"},"body":"very long truncated...';
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'create_artifact', args: { title: 'Long Report', artifactType: 'report' } },
        truncatedJson,
      ),
      {
        vaultId: 'default',
        path: 'AI Artifacts/yi-console/Long Report.md',
        title: 'Long Report',
        docKind: 'markdown',
        artifactType: 'report',
        noteUrl: 'yi-note://default/AI%20Artifacts/yi-console/Long%20Report.md',
        action: 'create_artifact',
      },
    );

    // Truncated double-encoded JSON stops cleanly before escaped `\"`
    const truncatedDoubleEncoded =
      '"{\\"artifact\\":{\\"noteUrl\\":\\"yi-note://default/AI%20Artifacts/Eval.ipynb\\",\\"body\\":\\"cut off';
    assert.deepEqual(
      extractNoteArtifactMeta({ action: 'update', args: {} }, truncatedDoubleEncoded),
      {
        vaultId: 'default',
        path: 'AI Artifacts/Eval.ipynb',
        title: 'Eval',
        docKind: 'notebook',
        noteUrl: 'yi-note://default/AI%20Artifacts/Eval.ipynb',
        action: 'update',
      },
    );

    // Prose output with trailing ASCII punctuation (`.`, `,`, `;`, `!`, `?`) trimmed BEFORE parsing
    for (const sample of [
      'Updated note at yi-note://work/Design/Spec.md.',
      'Updated note at yi-note://work/Design/Spec.md, ready for review',
      'Updated note at yi-note://work/Design/Spec.md; next step',
      'Updated note at yi-note://work/Design/Spec.md?',
    ]) {
      assert.deepEqual(
        extractNoteArtifactMeta({ action: 'patch_text', args: {} }, sample),
        {
          vaultId: 'work',
          path: 'Design/Spec.md',
          title: 'Spec',
          docKind: 'markdown',
          noteUrl: 'yi-note://work/Design/Spec.md',
          action: 'patch_text',
        },
        `failed Tier 2 trailing punctuation cleanup for: ${sample}`,
      );
    }

    // Trailing `!` on `.ipynb` must be trimmed before `.ipynb` docKind detection
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'update', args: {} },
        'Created notebook yi-note://default/AI%20Artifacts/Eval.ipynb!',
      ),
      {
        vaultId: 'default',
        path: 'AI Artifacts/Eval.ipynb',
        title: 'Eval',
        docKind: 'notebook',
        noteUrl: 'yi-note://default/AI%20Artifacts/Eval.ipynb',
        action: 'update',
      },
    );

    // CJK punctuation (`，`, `。`, `）`, `…`) terminates the URL cleanly
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'create', args: {} },
        '已保存（yi-note://default/AI%20Artifacts/%E8%B0%83%E7%A0%94.md），完成。',
      ),
      {
        vaultId: 'default',
        path: 'AI Artifacts/调研.md',
        title: '调研',
        docKind: 'markdown',
        noteUrl: 'yi-note://default/AI%20Artifacts/%E8%B0%83%E7%A0%94.md',
        action: 'create',
      },
    );
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'create', args: {} },
        '查看 yi-note://default/Plan.md…',
      ),
      {
        vaultId: 'default',
        path: 'Plan.md',
        title: 'Plan',
        docKind: 'markdown',
        noteUrl: 'yi-note://default/Plan.md',
        action: 'create',
      },
    );

    // Balanced parentheses preserved while outer wrapping `)` is trimmed
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'create_artifact', args: {} },
        'Saved (yi-note://default/Plan(v2).md).',
      ),
      {
        vaultId: 'default',
        path: 'Plan(v2).md',
        title: 'Plan(v2)',
        docKind: 'markdown',
        noteUrl: 'yi-note://default/Plan%28v2%29.md',
        action: 'create_artifact',
      },
    );
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'create_artifact', args: {} },
        'See [Plan](yi-note://default/Plan(v2).md) and details',
      ),
      {
        vaultId: 'default',
        path: 'Plan(v2).md',
        title: 'Plan(v2)',
        docKind: 'markdown',
        noteUrl: 'yi-note://default/Plan%28v2%29.md',
        action: 'create_artifact',
      },
    );

    // Word-boundary check ignores prefixed tokens like `foo-yi-note://...`
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'patch_text', args: {} },
        'Ignored foo-yi-note://default/Bad.md, real link: yi-note://default/Good.md',
      ),
      {
        vaultId: 'default',
        path: 'Good.md',
        title: 'Good',
        docKind: 'markdown',
        noteUrl: 'yi-note://default/Good.md',
        action: 'patch_text',
      },
    );
  });

  test('Tier 3 falls back to toolInput.args when output has no JSON or yi-note URL', () => {
    assert.deepEqual(
      extractNoteArtifactMeta(
        {
          action: 'patch_text',
          args: { vaultId: 'work', path: 'Specs/API.md', title: 'API Specification' },
        },
        'Applied 2 edits successfully.',
      ),
      {
        vaultId: 'work',
        path: 'Specs/API.md',
        title: 'API Specification',
        docKind: 'markdown',
        noteUrl: 'yi-note://work/Specs/API.md',
        action: 'patch_text',
      },
    );

    // Defaults vaultId to 'default', infers notebook docKind from .ipynb, and derives title from filename
    assert.deepEqual(
      extractNoteArtifactMeta(
        { action: 'update_notebook', args: { path: 'AI Artifacts/demo/Metrics.ipynb' } },
        undefined,
      ),
      {
        vaultId: 'default',
        path: 'AI Artifacts/demo/Metrics.ipynb',
        title: 'Metrics',
        docKind: 'notebook',
        noteUrl: 'yi-note://default/AI%20Artifacts/demo/Metrics.ipynb',
        action: 'update_notebook',
      },
    );

    // Without path in args or extractable output, returns null
    assert.equal(
      extractNoteArtifactMeta({ action: 'create_artifact', args: { title: 'Only Title' } }, 'ok'),
      null,
    );
  });
});

describe('matchLocalVaultPath', () => {
  const vaults = [
    { id: 'default', rootPath: '/home/alice/.yi-console/notes' },
    { id: 'nested', rootPath: '/home/alice/.yi-console/notes/Work' },
    { id: 'win', rootPath: '\\\\?\\D:\\Users\\Alice\\Obsidian Vault\\' },
  ];

  test('matches Unix and Windows paths strictly inside mounted vaults for .md and .ipynb', () => {
    assert.deepEqual(
      matchLocalVaultPath('/home/alice/.yi-console/notes/AI Artifacts/Plan.md', vaults),
      { vaultId: 'default', path: 'AI Artifacts/Plan.md' },
    );

    assert.deepEqual(
      matchLocalVaultPath('/home/alice/.yi-console/notes/Notebooks/Analysis.ipynb', vaults),
      { vaultId: 'default', path: 'Notebooks/Analysis.ipynb' },
    );

    // Prefers most specific nested vault
    assert.deepEqual(
      matchLocalVaultPath('/home/alice/.yi-console/notes/Work/Q4/Plan.md', vaults),
      { vaultId: 'nested', path: 'Q4/Plan.md' },
    );

    // Safe lexical normalization inside vault
    assert.deepEqual(
      matchLocalVaultPath('/home/alice/.yi-console/notes/sub/../Plan.md', vaults),
      { vaultId: 'default', path: 'Plan.md' },
    );

    // Windows backslashes, case-insensitive drive/root, verbatim prefix, preserves relative casing
    assert.deepEqual(
      matchLocalVaultPath('d:\\users\\alice\\obsidian vault\\Projects\\Spec.md', vaults),
      { vaultId: 'win', path: 'Projects/Spec.md' },
    );
    assert.deepEqual(
      matchLocalVaultPath('\\\\?\\D:\\Users\\Alice\\Obsidian Vault\\Data\\Eval.IPYNB', vaults),
      { vaultId: 'win', path: 'Data/Eval.IPYNB' },
    );
    assert.deepEqual(
      matchLocalVaultPath('/d:/Users/Alice/Obsidian Vault/Daily/2026-12-23.md', vaults),
      { vaultId: 'win', path: 'Daily/2026-12-23.md' },
    );
  });

  test('rejects sibling prefixes, escapes, reserved dirs, non-note files, and relative paths', () => {
    const rejected = [
      '/home/alice/.yi-console/notes',
      '/home/alice/.yi-console/notes/',
      '/home/alice/.yi-console/notes-backup/Plan.md',
      '/home/alice/.yi-console/notes/sub/../../outside.md',
      '/home/alice/.yi-console/notes/.obsidian/plugins/readme.md',
      '/home/alice/.yi-console/notes/.trash/Deleted.md',
      '/home/alice/.yi-console/notes/.git/COMMIT.md',
      '/home/alice/.yi-console/notes/.yi-notes/meta.md',
      '/home/alice/.yi-console/notes/sub/.trash/old.md',
      '/home/alice/.yi-console/notes/readme.txt',
      '/home/alice/.yi-console/notes/data.json',
      '/home/alice/.yi-console/notes/diagram.excalidraw.png',
      '/home/alice/.yi-console/notes/Plan.md.bak',
      '/home/alice/.yi-console/notes/folder.md/',
      '/home/alice/.yi-console/notes/folder.ipynb/',
      'D:\\Users\\Alice\\Obsidian Vault',
      'D:\\Users\\Alice\\Obsidian Vault2\\Plan.md',
      'D:\\Users\\Alice\\Obsidian Vault\\..\\secret.md',
      'D:\\Users\\Alice\\Obsidian Vault\\.OBSIDIAN\\app.md',
      'D:\\Users\\Alice\\Obsidian Vault\\.obsidian.\\app.md',
      'D:\\Users\\Alice\\Obsidian Vault\\OBSIDI~1\\app.md',
      'D:\\Users\\Alice\\Obsidian Vault\\TRASH~1\\old.md',
      'D:\\Users\\Alice\\Obsidian Vault\\script.py',
      'D:\\Users\\Alice\\Obsidian Vault\\folder.md\\',
      'D:\\Users\\Alice\\Obsidian Vault\\folder.ipynb\\',
      'AI Artifacts/Plan.md',
    ];
    for (const p of rejected) {
      assert.equal(matchLocalVaultPath(p, vaults), null, `expected matchLocalVaultPath(${JSON.stringify(p)}) to return null`);
    }
  });
});

describe('chat Markdown yi-note:// rendering and DOMPurify allowlist', () => {
  test('renders Markdown links, backtick codespans, and bare URLs cleanly without nested anchors or href', () => {
    const parser = createChatNoteTestParser();

    // 1. Markdown link
    const mdLink = parser.parse(
      'Review [Architecture Plan](yi-note://default/AI%20Artifacts/Plan.md#Overview).',
      { async: false },
    );
    assert.match(
      mdLink,
      /<a class="md-note" role="link" tabindex="0" data-note-vault="default" data-note-path="AI Artifacts\/Plan\.md" data-note-anchor="Overview" title="AI Artifacts\/Plan\.md#Overview"><span class="md-note-icon"><\/span><span class="md-note-label">Architecture Plan<\/span><\/a>\./,
    );
    assert.doesNotMatch(mdLink, /\bhref=/);

    // 2. Backtick codespan (including literal `&` without double-escaping)
    const mdCode = parser.parse(
      'Notebook: `yi-note://default/AI%20Artifacts/Analysis.ipynb#cell-2` and `yi-note://default/R&D.md#A&B`',
      { async: false },
    );
    assert.match(
      mdCode,
      /<a class="md-note" role="link" tabindex="0" data-note-vault="default" data-note-path="AI Artifacts\/Analysis\.ipynb" data-note-anchor="cell-2" title="AI Artifacts\/Analysis\.ipynb#cell-2"><span class="md-note-icon"><\/span><span class="md-note-label">Analysis #cell-2<\/span><\/a>/,
    );
    assert.match(
      mdCode,
      /data-note-path="R&amp;D\.md" data-note-anchor="A&amp;B" title="R&amp;D\.md#A&amp;B"><span class="md-note-icon"><\/span><span class="md-note-label">R&amp;D #A&amp;B<\/span><\/a>/,
    );
    assert.doesNotMatch(mdCode, /&amp;amp;/);

    // 3. Bare URLs in English prose, CJK punctuation, and balanced parentheses
    const mdBare = parser.parse(
      [
        'See yi-note://default/AI%20Artifacts/Plan.md.',
        '详见（yi-note://default/AI%20Artifacts/%E8%B0%83%E7%A0%94.md），继续。',
        'Parenthesized: (yi-note://default/Plan(v2).md).',
      ].join('\n\n'),
      { async: false },
    );
    assert.match(
      mdBare,
      /<p>See <a class="md-note"[^>]+data-note-path="AI Artifacts\/Plan\.md"[^>]*><span class="md-note-icon"><\/span><span class="md-note-label">Plan<\/span><\/a>\.<\/p>/,
    );
    assert.match(
      mdBare,
      /<p>详见（<a class="md-note"[^>]+data-note-path="AI Artifacts\/调研\.md"[^>]*><span class="md-note-icon"><\/span><span class="md-note-label">调研<\/span><\/a>），继续。<\/p>/,
    );
    assert.match(
      mdBare,
      /<p>Parenthesized: \(<a class="md-note"[^>]+data-note-path="Plan\(v2\)\.md"[^>]*><span class="md-note-icon"><\/span><span class="md-note-label">Plan\(v2\)<\/span><\/a>\)\.<\/p>/,
    );

    // 4. Guards: invalid paths, mid-word prefixes, fenced code blocks, and links containing codespans/bare URLs
    const mdGuarded = parser.parse(
      [
        'Invalid: yi-note://default/../secret.md and `yi-note://default/C:/win.ini`.',
        'Prefixed: foo-yi-note://default/Plan.md',
        'No nested anchor (codespan): [`yi-note://default/Plan.md`](yi-note://default/Plan.md)',
        'No nested anchor (external): [see yi-note://default/Plan.md and `yi-note://default/Plan.md`](https://example.com)',
        '```text\nyi-note://default/InFence.md\n```',
        'XSS label: [<script>alert(1)</script>](yi-note://default/Plan.md#%22%3E%3Cimg%20src=x%3E)',
      ].join('\n\n'),
      { async: false },
    );
    assert.doesNotMatch(mdGuarded, /secret\.md"[^>]*>/);
    assert.doesNotMatch(mdGuarded, /win\.ini"[^>]*>/);
    assert.match(mdGuarded, /<code>yi-note:\/\/default\/C:\/win\.ini<\/code>/);
    assert.match(mdGuarded, /<p>Prefixed: foo-yi-note:\/\/default\/Plan\.md<\/p>/);
    assert.match(
      mdGuarded,
      /<a class="md-note"[^>]+data-note-path="Plan\.md"[^>]*><span class="md-note-icon"><\/span><span class="md-note-label"><code>yi-note:\/\/default\/Plan\.md<\/code><\/span><\/a>/,
    );
    assert.match(
      mdGuarded,
      /<a href="https:\/\/example\.com">see yi-note:\/\/default\/Plan\.md and <code>yi-note:\/\/default\/Plan\.md<\/code><\/a>/,
    );
    assert.match(mdGuarded, /<pre><code class="language-text">yi-note:\/\/default\/InFence\.md\n<\/code><\/pre>/);
    assert.match(mdGuarded, /data-note-anchor="&quot;&gt;&lt;img src=x&gt;"/);
    assert.match(mdGuarded, /&lt;script&gt;alert\(1\)&lt;\/script&gt;/);
    assert.doesNotMatch(mdGuarded, /<(?:script|img)\b/i);

    // 5. Invalid `yi-note:` Markdown links & `<yi-note://...>` autolinks must never emit `<a>` or `href=`
    const mdInvalidLinks = parser.parse(
      [
        'Traversal link: [Secret](yi-note://default/../secret.md)',
        'Empty label link: [](yi-note://default/../secret.md)',
        'Malformed scheme: [Bad](YI-NOTE:malformed)',
        'Invalid autolink: <yi-note://default/../secret.md>',
        'Drive autolink: <yi-note://default/C:/win.ini>',
      ].join('\n\n'),
      { async: false },
    );
    assert.doesNotMatch(mdInvalidLinks, /<a\b/i);
    assert.doesNotMatch(mdInvalidLinks, /\bhref=/i);
    assert.match(mdInvalidLinks, /<p>Traversal link: Secret<\/p>/);
    assert.match(mdInvalidLinks, /<p>Empty label link: yi-note:\/\/default\/\.\.\/secret\.md<\/p>/);
    assert.match(mdInvalidLinks, /<p>Malformed scheme: Bad<\/p>/);
    assert.match(mdInvalidLinks, /<p>Invalid autolink: yi-note:\/\/default\/\.\.\/secret\.md<\/p>/);
    assert.match(mdInvalidLinks, /<p>Drive autolink: yi-note:\/\/default\/C:\/win\.ini<\/p>/);

    // Valid `<yi-note://...>` autolink still becomes an href-less `a.md-note` chip
    const mdValidAutolink = parser.parse('See <yi-note://default/Plan.md>.', { async: false });
    assert.match(
      mdValidAutolink,
      /<a class="md-note"[^>]+data-note-vault="default" data-note-path="Plan\.md"[^>]*>/,
    );
    assert.doesNotMatch(mdValidAutolink, /\bhref=/i);

    // 6. Title-attribute XSS must remain safely escaped inside `title="..."` with no injected attributes
    const mdTitleXss = parser.parse(
      'Link: [Plan](yi-note://default/Plan.md "x\\" onmouseover=\\"alert(1)\\"><script>alert(1)</script>")',
      { async: false },
    );
    assert.match(
      mdTitleXss,
      /title="x&quot; onmouseover=&quot;alert\(1\)&quot;&gt;&lt;script&gt;alert\(1\)&lt;\/script&gt;"/,
    );
    const openAnchor = /<a\b[^>]*>/.exec(mdTitleXss)?.[0] ?? '';
    const anchorAttrs = [...openAnchor.matchAll(/\s([a-z0-9-]+)="[^"]*"/gi)].map((m) => m[1].toLowerCase());
    assert.equal(anchorAttrs.includes('onmouseover'), false, 'title XSS must not inject onmouseover attribute');
    assert.equal(anchorAttrs.includes('href'), false, 'md-note chip must stay href-less');
    assert.doesNotMatch(mdTitleXss, /<script\b/i);
  });

  test('DOMPurify allowlists permit all a.md-note attributes and util.ts/ChatMarkdown.tsx wire links & TableViewer', () => {
    const uriSafe = new Set(CHAT_URI_SAFE_DATA_ATTR);
    const allowedAttr = new Set(CHAT_ALLOWED_ATTR);
    const allowedTags = new Set(CHAT_ALLOWED_TAGS);

    for (const attr of ['data-note-vault', 'data-note-path', 'data-note-anchor']) {
      assert.equal(uriSafe.has(attr), true, `${attr} must be in CHAT_URI_SAFE_DATA_ATTR`);
      assert.equal(allowedAttr.has(attr), true, `${attr} must be in CHAT_ALLOWED_ATTR`);
    }

    // Verify every tag and attribute emitted by renderNoteLinkHtml is strictly inside DOMPurify allowlists
    const sampleHtml = renderNoteLinkHtml(
      { vaultId: 'default', path: 'AI Artifacts/Plan.md', anchor: 'Overview' },
      'Plan',
      'AI Artifacts/Plan.md#Overview',
    );
    const tagMatches = [...sampleHtml.matchAll(/<([a-z0-9-]+)([^>]*)>/gi)];
    assert.ok(tagMatches.length >= 3);
    for (const [, tag, attrStr] of tagMatches) {
      assert.equal(allowedTags.has(tag.toLowerCase()), true, `emitted tag <${tag}> must be in CHAT_ALLOWED_TAGS`);
      for (const [, attrName] of attrStr.matchAll(/\s([a-z0-9-]+)=/gi)) {
        const lower = attrName.toLowerCase();
        assert.notEqual(lower, 'href', 'md-note chip must stay href-less');
        assert.equal(lower.startsWith('on'), false, `event handler ${lower} must never be emitted`);
        assert.equal(allowedAttr.has(lower), true, `emitted attr ${lower} must be in CHAT_ALLOWED_ATTR`);
      }
    }

    // Verify util.ts intercepts yi-note: links before parseFileHref, checks parseNoteHref before pathCandidate,
    // and registers createNoteBareLinkExtension everywhere
    const srcDir = path.join(path.dirname(fileURLToPath(import.meta.url)), '../src');
    const utilSrc = fs.readFileSync(path.join(srcDir, 'util.ts'), 'utf8');
    assert.match(utilSrc, /from '\.\/chatNoteParse'/);
    const chatOptsIdx = utilSrc.indexOf('const chatOptions');
    assert.ok(chatOptsIdx > 0, 'expected chatOptions in util.ts');
    const chatOptsSrc = utilSrc.slice(chatOptsIdx);
    assert.match(chatOptsSrc, /if\s*\(\/\^yi-note:\/i\.test\(rawHref\)\)/);
    assert.ok(
      chatOptsSrc.indexOf('parseNoteHref(rawHref)') > 0 &&
        chatOptsSrc.indexOf('parseNoteHref(rawHref)') < chatOptsSrc.indexOf('parseFileHref(rawHref)'),
      'chatOptions.renderer.link must check parseNoteHref before parseFileHref',
    );
    assert.ok(
      chatOptsSrc.indexOf('parseNoteHref(extractCodespanRawText') > 0 &&
        chatOptsSrc.indexOf('parseNoteHref(extractCodespanRawText') < chatOptsSrc.indexOf('pathCandidate(text)'),
      'chatOptions.renderer.codespan must check parseNoteHref before pathCandidate',
    );
    const bareExtCount = (utilSrc.match(/createNoteBareLinkExtension\(\)/g) ?? []).length;
    assert.ok(
      bareExtCount >= 3,
      `expected createNoteBareLinkExtension() on chatMarked, diagramMarked, and extraExtensions parser (found ${bareExtCount})`,
    );

    // Verify ChatMarkdown wires TableViewer onLinkClick to openNoteLink
    const chatMdSrc = fs.readFileSync(path.join(srcDir, 'components/ChatMarkdown.tsx'), 'utf8');
    assert.match(chatMdSrc, /<TableViewer[\s\S]*?onLinkClick=\{[\s\S]*?openNoteLink\(e,\s*ctx\)/);
  });

  test('filterSessionComposerNoteActivities hides creates/updates, keeps deletes and deduplicated pending writes', () => {
    const items = [
      { id: '1', sessionId: 's1', src: '', action: 'created', undoId: 'u1' },
      { id: '2', sessionId: 's1', src: '', action: 'updated', undoId: 'u2' },
      { id: '3', sessionId: 's1', src: '', action: 'deleted', undoId: 'u3' },
      { id: '3b', sessionId: 's1', src: '', action: 'deleted', undoId: 'u3b', dismissed: true },
      { id: '4-new', sessionId: 's1', src: '', action: 'pending_write', pendingId: 'pw-1' },
      { id: '4-old', sessionId: 's1', src: '', action: 'pending_write', pendingId: 'pw-1' },
      { id: '5-new', sessionId: 's1', src: '', action: 'pending_write', pendingId: 'pw-2', dismissed: true },
      { id: '5-old', sessionId: 's1', src: '', action: 'pending_write', pendingId: 'pw-2' },
      { id: '6', sessionId: 's1', src: '', action: 'pending_write' },
      { id: '7', sessionId: 's2', src: '', action: 'pending_write', pendingId: 'pw-3' },
      { id: '8', sessionId: 's1', src: 'h1|c1', action: 'pending_write', pendingId: 'pw-1' },
    ];

    const filtered = filterSessionComposerNoteActivities(items, 's1');
    assert.deepEqual(
      filtered.map((x) => x.id),
      ['3', '4-new', '8'],
    );

    const srcDir = path.join(path.dirname(fileURLToPath(import.meta.url)), '../src');
    const sessionViewSrc = fs.readFileSync(path.join(srcDir, 'components/SessionView.tsx'), 'utf8');
    assert.match(sessionViewSrc, /filterSessionComposerNoteActivities\(noteActivities,\s*sessionId\)/);
    assert.match(sessionViewSrc, /tn\('aiActivityDeleted'/);
    assert.match(sessionViewSrc, /notesCall\('notes\.undo'/);
    assert.match(sessionViewSrc, /dismissNoteActivityByPendingId\(act\.pendingId,\s*act\.src\)/);
    assert.doesNotMatch(sessionViewSrc, /aiActivityUpdated|aiActivityCreated/);

    const notesSrc = fs.readFileSync(path.join(srcDir, 'notes.ts'), 'utf8');
    assert.match(notesSrc, /upsertNoteActivity\(state\.activities,\s*item,\s*60\)/);
    assert.match(notesSrc, /reconcilePendingNoteActivities\(/);
    assert.match(notesSrc, /rpcErrorDetail\(err\)\?\.key\s*===\s*'notes\.pendingNotFound'/);
  });

  test('upsertNoteActivity replaces stacked pending_write per (src, pendingId) and reconcilePendingNoteActivities avoids in-flight races', () => {
    const initial = [
      { id: 'a1', seq: 1, src: '', sessionId: 's1', action: 'pending_write', pendingId: 'pw-1', dismissed: true },
      { id: 'a2', seq: 2, src: 'h1|c1', sessionId: 's1', action: 'pending_write', pendingId: 'pw-1' },
      { id: 'a3', seq: 3, src: '', sessionId: 's1', action: 'deleted', undoId: 'u1' },
    ];

    // Stacking a newer update for ('', 'pw-1') replaces the older dismissed entry without touching ('h1|c1', 'pw-1') or deleted items
    const afterStack = upsertNoteActivity(initial, {
      id: 'a4',
      seq: 4,
      src: '',
      sessionId: 's1',
      action: 'pending_write',
      pendingId: 'pw-1',
    });
    assert.deepEqual(
      afterStack.map((x) => x.id),
      ['a4', 'a2', 'a3'],
    );

    // Add a newer pending_write (seq 5) and an older resolved one (seq 2) for src=''
    const withMore = upsertNoteActivity(
      upsertNoteActivity(afterStack, {
        id: 'a5',
        seq: 5,
        src: '',
        sessionId: 's1',
        action: 'pending_write',
        pendingId: 'pw-inflight',
      }),
      {
        id: 'a0',
        seq: 2,
        src: '',
        sessionId: 's1',
        action: 'pending_write',
        pendingId: 'pw-stale',
      },
    );

    // Reconcile bootstrap captured at reqSeq=4 where only 'pw-1' is still pending on src=''
    const reconciled = reconcilePendingNoteActivities(withMore, '', new Set(['pw-1']), 4);
    const byId = Object.fromEntries(reconciled.map((x) => [x.id, x]));
    assert.equal(byId.a0.dismissed, true, 'stale pending_write (seq <= reqSeq) absent from bootstrap must be dismissed');
    assert.equal(byId.a4.dismissed, undefined, 'still-live pending_write must remain active');
    assert.equal(byId.a5.dismissed, undefined, 'newer in-flight pending_write (seq > reqSeq) must not be pruned');
    assert.equal(byId.a2.dismissed, undefined, 'pending_write on another src must remain untouched');
    assert.equal(byId.a3.dismissed, undefined, 'non-pending deleted activity must remain untouched');

    // Re-running reconciliation when nothing changes preserves the array reference
    const same = reconcilePendingNoteActivities(reconciled, '', new Set(['pw-1']), 4);
    assert.equal(same, reconciled);
  });
});
