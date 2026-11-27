/** Mirror of `crates/proto/src/lib.rs::error_codes`. */
export const RPC_ERR = {
  METHOD_NOT_FOUND: -32601,
  INVALID_PARAMS: -32602,
  INTERNAL: -32000,
  CONFLICT: -32001,
  ALREADY_EXISTS: -32002,
  NOT_FOUND: -32003,
  PAIRING_INVALID: -32004,
  BRANCH_NOT_MERGED: -32005,
} as const;

export class RpcCallError extends Error {
  code?: number;

  constructor(message: string, code?: number) {
    super(message);
    this.name = 'RpcCallError';
    if (typeof code === 'number') this.code = code;
  }
}

export function makeRpcError(raw: unknown, explicitCode?: number): RpcCallError {
  if (raw instanceof RpcCallError) {
    if (typeof explicitCode === 'number' && raw.code === undefined) {
      return new RpcCallError(raw.message, explicitCode);
    }
    return raw;
  }
  if (raw && typeof raw === 'object' && 'message' in raw) {
    const obj = raw as { message?: unknown; code?: unknown };
    const message = typeof obj.message === 'string' ? obj.message : String(obj.message ?? raw);
    const code = typeof explicitCode === 'number' ? explicitCode : typeof obj.code === 'number' ? obj.code : undefined;
    return new RpcCallError(message, code);
  }
  const message = raw instanceof Error ? raw.message : String(raw ?? '');
  return new RpcCallError(message, typeof explicitCode === 'number' ? explicitCode : undefined);
}

export function rpcErrorCode(e: unknown): number | undefined {
  if (e && typeof e === 'object' && 'code' in e && typeof (e as { code?: unknown }).code === 'number') {
    return (e as { code: number }).code;
  }
  return undefined;
}

export function rpcErrorMessage(e: unknown): string {
  if (e instanceof Error) return e.message;
  if (e && typeof e === 'object' && 'message' in e && typeof (e as { message?: unknown }).message === 'string') {
    return (e as { message: string }).message;
  }
  return String(e ?? '');
}

/**
 * Prefer structured JSON-RPC error codes, falling back to legacy message patterns only when
 * `code` is absent or generic `-32000` (older un-upgraded remote daemons).
 */
function matchRpcError(e: unknown, expectedCode: number, legacyPattern: RegExp): boolean {
  const code = rpcErrorCode(e);
  if (code === expectedCode) return true;
  if (code !== undefined && code !== RPC_ERR.INTERNAL) return false;
  return legacyPattern.test(rpcErrorMessage(e));
}

export const isUnknownMethod = (e: unknown): boolean =>
  matchRpcError(e, RPC_ERR.METHOD_NOT_FOUND, /未知方法|unknown method|method not found|不支持的方法|-32601/i);

export const isConflict = (e: unknown): boolean =>
  matchRpcError(e, RPC_ERR.CONFLICT, /被修改过/);

export const isAlreadyExists = (e: unknown): boolean =>
  matchRpcError(e, RPC_ERR.ALREADY_EXISTS, /已经存在/);

export const isBranchNotMerged = (e: unknown): boolean =>
  matchRpcError(e, RPC_ERR.BRANCH_NOT_MERGED, /not fully merged|git branch -D|未完全合并/i);
