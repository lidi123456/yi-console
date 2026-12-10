import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  isSubagentTab,
  parseSubagentTab,
  subagentTabOwnerSession,
  subagentTabPath,
  subagentTabTaskId,
} from '../src/subagentTabPath.ts';
import { isDiskBackedTabKey } from '../src/fileTabPredicates.ts';

describe('subagentTabPath', () => {
  test('keeps main-session subagent tabs unqualified and parses them cleanly', () => {
    const p1 = subagentTabPath('a90b1234');
    const p2 = subagentTabPath('a90b1234', 'main-1', 'main-1');
    assert.equal(p1, 'subagent:a90b1234');
    assert.equal(p2, 'subagent:a90b1234');
    assert.equal(isSubagentTab(p1), true);
    assert.deepEqual(parseSubagentTab(p1), { ownerSessionId: null, taskId: 'a90b1234' });
    assert.equal(subagentTabTaskId(p1), 'a90b1234');
    assert.equal(subagentTabOwnerSession(p1, 'main-1'), 'main-1');
    assert.equal(isDiskBackedTabKey(p1), false);
  });

  test('encodes owning side-chat session when hosted in a parent FilePanel', () => {
    const p = subagentTabPath('sub-1', 'side-42', 'main-1');
    assert.equal(p, 'subagent:side-42/sub-1');
    assert.equal(isSubagentTab(p), true);
    assert.deepEqual(parseSubagentTab(p), { ownerSessionId: 'side-42', taskId: 'sub-1' });
    assert.equal(subagentTabTaskId(p), 'sub-1');
    assert.equal(subagentTabOwnerSession(p, 'main-1'), 'side-42');
    assert.equal(isDiskBackedTabKey(p), false);
  });

  test('rejects malformed or non-subagent tab paths', () => {
    for (const bad of ['', null, undefined, 'subagent:', 'subagent:/t1', 'subagent:side/', 'subagent:a/b/c', 'side:s1', '/repo/a.ts']) {
      assert.equal(isSubagentTab(bad), false, `expected invalid: ${String(bad)}`);
      assert.equal(parseSubagentTab(bad), null, `expected null parse: ${String(bad)}`);
    }
  });
});
