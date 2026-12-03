import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { hostDisplayName, localizeHostEntries, registerLocalHostLabelResolver } from '../src/types.ts';

describe('hostDisplayName', () => {
  test('uses registered localized label for local hosts regardless of persisted name', () => {
    const legacyLocal = { id: 'local', name: '\u672c\u673a', kind: 'local', autoConnect: true, installService: false };
    const canonicalLocal = { id: 'local', name: 'Local', kind: 'local', autoConnect: true, installService: false };
    const sshHost = { id: 'dev', name: 'dev-server', kind: 'ssh', autoConnect: false, installService: false };

    registerLocalHostLabelResolver(() => 'Local');
    assert.equal(hostDisplayName(legacyLocal), 'Local');
    assert.equal(hostDisplayName({ config: legacyLocal }), 'Local');
    assert.equal(hostDisplayName(canonicalLocal), 'Local');
    assert.equal(hostDisplayName(sshHost), 'dev-server');

    registerLocalHostLabelResolver(() => '\u672c\u673a');
    assert.equal(hostDisplayName(legacyLocal), '\u672c\u673a');
    assert.equal(hostDisplayName(canonicalLocal), '\u672c\u673a');
    assert.equal(hostDisplayName({ config: sshHost }), 'dev-server');
  });

  test('falls back cleanly when resolver returns empty or host is missing', () => {
    registerLocalHostLabelResolver(() => undefined);
    assert.equal(
      hostDisplayName({ id: 'local', name: '\u672c\u673a', kind: 'local', autoConnect: true, installService: false }),
      'Local',
    );
    assert.equal(hostDisplayName(null, 'fallback'), 'fallback');
    assert.equal(
      hostDisplayName({ id: 'ssh-1', name: '', kind: 'ssh', autoConnect: false, installService: false }, 'ssh-1'),
      'ssh-1',
    );
  });

  test('localizeHostEntries updates only local hosts and preserves reference when unchanged', () => {
    const entries = [
      { config: { id: 'local', name: 'Local', kind: 'local', autoConnect: true, installService: false }, status: {} },
      { config: { id: 'dev', name: 'dev-server', kind: 'ssh', autoConnect: false, installService: false }, status: {} },
    ];

    registerLocalHostLabelResolver(() => 'Local');
    assert.equal(localizeHostEntries(entries), entries);

    registerLocalHostLabelResolver(() => '\u672c\u673a');
    const zhEntries = localizeHostEntries(entries);
    assert.notEqual(zhEntries, entries);
    assert.equal(zhEntries[0].config.name, '\u672c\u673a');
    assert.equal(zhEntries[1], entries[1]);
    assert.equal(localizeHostEntries(zhEntries), zhEntries);
  });
});
