import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import { ENGINE_ORIGIN, OWNER_SYNC_ORIGIN, parseEngine, splitLeadingEngineBlocks } from '../src/engineNote.ts';

describe('engineNote helpers', () => {
  it('splits leading sync blocks from an owner direct message while preserving body text', () => {
    const raw =
      '<notes>\nOwner note\n</notes>\n\n<sops>\n- [s1] Fix Bug [v2]\n</sops>\n\nPlease investigate the crash in <yi-context kind="file" path="a.ts" /> and <div>tag</div>.';
    const split = splitLeadingEngineBlocks(raw);
    assert.ok(split);
    assert.equal(split.prefix, '<notes>\nOwner note\n</notes>\n\n<sops>\n- [s1] Fix Bug [v2]\n</sops>');
    assert.equal(split.body, 'Please investigate the crash in <yi-context kind="file" path="a.ts" /> and <div>tag</div>.');
  });

  it('keeps arbitrary leading XML typed by the user when no sync block precedes it', () => {
    assert.equal(splitLeadingEngineBlocks('<yi-context kind="file" path="a.ts">x</yi-context>\nHello'), null);
    assert.equal(splitLeadingEngineBlocks('Just a normal message'), null);
  });

  it('splits trailing <sops-updated> and preserves user XML after it', () => {
    const raw =
      '<sops-updated summary="cleared">\nAll previously configured SOPs have been removed.\n</sops-updated>\n\n<div>user html</div>';
    const split = splitLeadingEngineBlocks(raw);
    assert.ok(split);
    assert.equal(split.prefix, '<sops-updated summary="cleared">\nAll previously configured SOPs have been removed.\n</sops-updated>');
    assert.equal(split.body, '<div>user html</div>');
    const blocks = parseEngine(split.prefix);
    assert.equal(blocks.length, 1);
    assert.equal(blocks[0].tag, 'sops-updated');
    assert.equal(blocks[0].attrs.summary, 'cleared');
    assert.equal(ENGINE_ORIGIN, 'bot-engine');
    assert.equal(OWNER_SYNC_ORIGIN, 'bot-owner');
  });
});
