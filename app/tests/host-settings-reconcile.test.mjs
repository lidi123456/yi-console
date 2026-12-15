import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import { reconcileDraft } from '../src/components/settings/reconcileDraft.ts';

function baseSettings(overrides = {}) {
  return {
    tools: {},
    snippets: [],
    statusLine: { items: ['model', 'context'], template: '', command: '', useClaude: true },
    ...overrides,
  };
}

describe('reconcileDraft', () => {
  test('rolls back a failed nested section write when prev section was undefined', () => {
    const prev = baseSettings();
    const expected = baseSettings({ browser: { persistentProfile: true } });
    const cur = baseSettings({ browser: { persistentProfile: true } });

    const rolledBack = reconcileDraft(cur, prev, expected, prev);
    assert.equal(rolledBack.browser, undefined);
    assert.equal('browser' in rolledBack, false);
    assert.equal(JSON.stringify(rolledBack), JSON.stringify(prev));
  });

  test('rolls back a failed nested switch while preserving concurrent unsaved text in the same section', () => {
    const prev = baseSettings();
    const expected = baseSettings({ browser: { persistentProfile: true } });
    const cur = baseSettings({ browser: { persistentProfile: true, allowedDomains: ['example.com'] } });

    const rolledBack = reconcileDraft(cur, prev, expected, prev);
    assert.deepEqual(rolledBack.browser, { allowedDomains: ['example.com'] });
  });

  test('preserves a second optimistic toggle and unsaved text when the first auto-save commits', () => {
    const prev = baseSettings({ browser: { deniedActions: ['eval'] } });
    const expected = baseSettings({ browser: { deniedActions: undefined } });
    const actual = baseSettings({ browser: {} });
    const cur = baseSettings({ browser: { deniedActions: ['upload'], allowedDomains: ['foo.dev'] } });

    const merged = reconcileDraft(cur, prev, expected, actual);
    assert.deepEqual(merged.browser, { deniedActions: ['upload'], allowedDomains: ['foo.dev'] });
  });

  test('adopts server-normalized manual commit while keeping mid-flight edits', () => {
    const prev = baseSettings({ worktreeNamingPrompt: 'old rule' });
    const expected = baseSettings({ worktreeNamingPrompt: 'feat/<slug>', snippets: [{ name: '  a  ', text: 'hi' }] });
    const actual = baseSettings({ worktreeNamingPrompt: 'feat/<slug>', snippets: [{ name: 'a', text: 'hi' }] });
    const cur = baseSettings({ worktreeNamingPrompt: 'feat/v2/<slug>', snippets: [{ name: '  a  ', text: 'hi' }] });

    const merged = reconcileDraft(cur, prev, expected, actual);
    assert.equal(merged.worktreeNamingPrompt, 'feat/v2/<slug>');
    assert.deepEqual(merged.snippets, [{ name: 'a', text: 'hi' }]);
  });

  test('reconciles nested consoleMcp.external auto-saves while keeping unsaved sibling allowedRoots and top-level edits', () => {
    const prev = baseSettings({
      worktreeNamingPrompt: 'old rule',
      consoleMcp: {
        external: {
          enabled: false,
          allowedRoots: ['/repo/a'],
          principals: [{ id: 'cursor', name: 'Cursor', enabled: true, maxTier: 'collaborator' }],
        },
      },
    });
    const expected = baseSettings({
      ...prev,
      consoleMcp: {
        external: {
          ...prev.consoleMcp.external,
          enabled: true,
        },
      },
    });
    const cur = baseSettings({
      worktreeNamingPrompt: 'unsaved prompt',
      consoleMcp: {
        external: {
          enabled: true,
          allowedRoots: ['/repo/a', '/repo/b'],
          principals: [{ id: 'cursor', name: 'Cursor', enabled: true, maxTier: 'collaborator' }],
        },
      },
    });

    const merged = reconcileDraft(cur, prev, expected, expected);
    assert.equal(merged.consoleMcp.external.enabled, true);
    assert.deepEqual(merged.consoleMcp.external.allowedRoots, ['/repo/a', '/repo/b']);
    assert.equal(merged.worktreeNamingPrompt, 'unsaved prompt');
  });
});
