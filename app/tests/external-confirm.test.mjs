import assert from 'node:assert/strict';
import { describe, test } from 'node:test';
import { mergeExternalConfirms, resolveExternalConfirmFlow } from '../src/components/extConfirmState.ts';

function sampleItem(hostId, confirmId, createdAt = 1000) {
  return {
    hostId,
    hostName: hostId,
    c: {
      confirmId,
      sessionId: '',
      domain: 'session',
      action: 'create',
      summary: 'Create session',
      createdAt,
      principalId: 'ext:cursor',
      clientName: 'Cursor',
    },
  };
}

describe('external confirmation error recovery', () => {
  test('keeps card visible and reloads authoritative confirms after transient RPC error', async () => {
    let items = [sampleItem('h1', 'cfm-1')];
    const errors = [];
    let resolvedCalled = false;

    const ok = await resolveExternalConfirmFlow({
      hostId: 'h1',
      confirmId: 'cfm-1',
      approve: true,
      sendResolve: async () => {
        throw new Error('network timeout');
      },
      onResolved: () => {
        resolvedCalled = true;
      },
      onError: (err) => errors.push(err),
      onReload: async () => {
        // Server still reports cfm-1 as pending
        items = mergeExternalConfirms(
          items,
          new Set(['h1']),
          new Map([['h1', [sampleItem('h1', 'cfm-1')]]]),
        );
      },
    });

    assert.equal(ok, false);
    assert.equal(resolvedCalled, false);
    assert.equal(errors.length, 1);
    assert.equal(items.length, 1);
    assert.equal(items[0].c.confirmId, 'cfm-1');
  });

  test('preserves prior cards when both resolve and subsequent reload fail transiently', async () => {
    let items = [sampleItem('h1', 'cfm-1'), sampleItem('h2', 'cfm-2', 2000)];

    await resolveExternalConfirmFlow({
      hostId: 'h1',
      confirmId: 'cfm-1',
      approve: true,
      sendResolve: async () => {
        throw new Error('socket disconnected');
      },
      onResolved: () => {
        throw new Error('must not remove optimistically on RPC failure');
      },
      onError: () => {},
      onReload: async () => {
        // h1 pendingConfirms also failed transiently (omitted from fetchedByHost), h2 succeeded
        items = mergeExternalConfirms(
          items,
          new Set(['h1', 'h2']),
          new Map([['h2', [sampleItem('h2', 'cfm-2', 2000)]]]),
        );
      },
    });

    assert.deepEqual(
      items.map((x) => `${x.hostId}:${x.c.confirmId}`),
      ['h1:cfm-1', 'h2:cfm-2'],
    );
  });

  test('removes expired or revoked card once authoritative pendingConfirms returns empty', async () => {
    let items = [sampleItem('h1', 'cfm-revoked')];

    await resolveExternalConfirmFlow({
      hostId: 'h1',
      confirmId: 'cfm-revoked',
      approve: true,
      sendResolve: async () => {
        throw new Error('principal revoked');
      },
      onResolved: () => {},
      onError: () => {},
      onReload: async () => {
        items = mergeExternalConfirms(items, new Set(['h1']), new Map([['h1', []]]));
      },
    });

    assert.equal(items.length, 0);
  });

  test('removes card immediately on successful resolution', async () => {
    let items = [sampleItem('h1', 'cfm-ok')];
    let reloaded = false;

    const ok = await resolveExternalConfirmFlow({
      hostId: 'h1',
      confirmId: 'cfm-ok',
      approve: true,
      sendResolve: async () => ({ ok: true }),
      onResolved: (hostId, confirmId) => {
        items = items.filter((x) => !(x.hostId === hostId && x.c.confirmId === confirmId));
      },
      onError: () => {
        throw new Error('unexpected error');
      },
      onReload: async () => {
        reloaded = true;
      },
    });

    assert.equal(ok, true);
    assert.equal(reloaded, false);
    assert.equal(items.length, 0);
  });
});
