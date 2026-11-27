import { describe, test } from 'node:test';
import assert from 'node:assert/strict';
import {
  isAlreadyExists,
  isBranchNotMerged,
  isConflict,
  isUnknownMethod,
  makeRpcError,
  RPC_ERR,
  RpcCallError,
  rpcErrorCode,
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
  });

  test('does not misclassify specific unrelated error codes based on accidental text', () => {
    const notFound = new RpcCallError('路径中包含 未知方法 和 已经存在 和 被修改过', RPC_ERR.NOT_FOUND);
    assert.equal(isUnknownMethod(notFound), false);
    assert.equal(isConflict(notFound), false);
    assert.equal(isAlreadyExists(notFound), false);
    assert.equal(isBranchNotMerged(notFound), false);
  });

  test('falls back to legacy message patterns only for -32000 or uncoded errors', () => {
    const legacyUnknown = new RpcCallError('未知方法: review.scope', RPC_ERR.INTERNAL);
    assert.equal(isUnknownMethod(legacyUnknown), true);

    const legacyConflict = new Error('文件在打开后被修改过，请重新加载再改');
    assert.equal(isConflict(legacyConflict), true);

    const legacyExists = new RpcCallError('已经存在同名文件', RPC_ERR.INTERNAL);
    assert.equal(isAlreadyExists(legacyExists), true);

    const legacyUnmerged = new Error("error: the branch 'feat' is not fully merged.");
    assert.equal(isBranchNotMerged(legacyUnmerged), true);
  });
});
