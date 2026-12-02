import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  isAlreadyExists,
  isBranchNotMerged,
  isConflict,
  isDisconnectedOrTimeout,
  isUnknownMethod,
  makeRpcError,
  RPC_ERR,
  RpcCallError,
  rpcErrorCode,
  rpcErrorDetail,
  rpcErrorKey,
  rpcErrorMessage,
} from '../src/rpcError.ts';

describe('rpcError', () => {
  test('prefers structured error codes regardless of localized message wording', () => {
    const unknown = new RpcCallError('completely custom wording', RPC_ERR.METHOD_NOT_FOUND);
    assert.equal(isUnknownMethod(unknown), true);
    assert.equal(isConflict(unknown), false);
    assert.equal(isAlreadyExists(unknown), false);

    const conflict = makeRpcError({ message: 'conflict in English', code: RPC_ERR.CONFLICT });
    assert.equal(isConflict(conflict), true);
    assert.equal(isUnknownMethod(conflict), false);

    const exists = makeRpcError('file collision', RPC_ERR.ALREADY_EXISTS);
    assert.equal(isAlreadyExists(exists), true);
    assert.equal(isConflict(exists), false);

    const unmerged = makeRpcError({ message: 'localized warning', code: RPC_ERR.BRANCH_NOT_MERGED });
    assert.equal(isBranchNotMerged(unmerged), true);
    assert.equal(rpcErrorCode(unmerged), RPC_ERR.BRANCH_NOT_MERGED);
    assert.equal(rpcErrorMessage(unmerged), 'localized warning');

    const timedOut = makeRpcError({ message: 'custom', code: RPC_ERR.TIMEOUT });
    assert.equal(isDisconnectedOrTimeout(timedOut), true);
    const closed = makeRpcError({ message: 'custom', code: RPC_ERR.DISCONNECTED });
    assert.equal(isDisconnectedOrTimeout(closed), true);
  });

  test('extracts structured ErrorDetail payloads from RPC and Hub errors', () => {
    const err = makeRpcError({
      message: 'Session not found: s1',
      code: RPC_ERR.NOT_FOUND,
      data: { key: 'session.notFound', params: { id: 's1' } },
    });
    assert.deepEqual(rpcErrorDetail(err), { key: 'session.notFound', params: { id: 's1' } });
    assert.equal(rpcErrorKey(err), 'session.notFound');

    const fromDetail = makeRpcError({
      error: 'Host disconnected',
      errorDetail: { key: 'host.notConnected' },
    });
    assert.deepEqual(rpcErrorDetail(fromDetail), { key: 'host.notConnected' });
    assert.equal(isDisconnectedOrTimeout(fromDetail), true);
  });

  test('does not misclassify specific unrelated error codes based on accidental text', () => {
    const notFound = new RpcCallError('path contains unknown method, already exists, and conflict', RPC_ERR.NOT_FOUND);
    assert.equal(isUnknownMethod(notFound), false);
    assert.equal(isConflict(notFound), false);
    assert.equal(isAlreadyExists(notFound), false);
    assert.equal(isBranchNotMerged(notFound), false);
  });

  test('falls back to English message patterns only for -32000 or uncoded errors', () => {
    const unknown = new RpcCallError('Unknown method: review.scope', RPC_ERR.INTERNAL);
    assert.equal(isUnknownMethod(unknown), true);

    const conflict = new Error('File was modified on disk after it was opened; reload before saving');
    assert.equal(isConflict(conflict), true);

    const exists = new RpcCallError('File already exists', RPC_ERR.INTERNAL);
    assert.equal(isAlreadyExists(exists), true);

    const unmerged = new Error("error: the branch 'feat' is not fully merged.");
    assert.equal(isBranchNotMerged(unmerged), true);

    const disconnected = new Error('Connection closed');
    assert.equal(isDisconnectedOrTimeout(disconnected), true);
  });
});
