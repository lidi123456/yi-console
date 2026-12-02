/** Structured i18n error/notice payload carried on RPC errors (`RpcError.data`) and structured events. */
export interface ErrorDetail {
  key: string;
  params?: Record<string, unknown>;
}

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
  BUSY: -32006,
  UNSUPPORTED: -32007,
  UNAUTHORIZED: -32008,
  FORBIDDEN: -32009,
  TIMEOUT: -32010,
  DISCONNECTED: -32011,
} as const;

export function isErrorDetail(v: unknown): v is ErrorDetail {
  return (
    !!v &&
    typeof v === 'object' &&
    typeof (v as { key?: unknown }).key === 'string' &&
    (v as { key: string }).key.length > 0
  );
}

export class RpcCallError extends Error {
  code?: number;
  detail?: ErrorDetail;

  constructor(message: string, code?: number, detail?: ErrorDetail) {
    super(message);
    this.name = 'RpcCallError';
    if (typeof code === 'number') this.code = code;
    if (detail && isErrorDetail(detail)) this.detail = detail;
  }
}

function extractDetail(obj: Record<string, unknown>): ErrorDetail | undefined {
  if (isErrorDetail(obj.detail)) return obj.detail;
  if (isErrorDetail(obj.errorDetail)) return obj.errorDetail;
  if (isErrorDetail(obj.data)) return obj.data;
  if (typeof obj.key === 'string' && obj.key.length > 0) {
    const params = obj.params && typeof obj.params === 'object' ? (obj.params as Record<string, unknown>) : undefined;
    return { key: obj.key, params };
  }
  return undefined;
}

export function makeRpcError(raw: unknown, explicitCode?: number, explicitDetail?: ErrorDetail): RpcCallError {
  if (raw instanceof RpcCallError) {
    const code = raw.code ?? explicitCode;
    const detail = raw.detail ?? (isErrorDetail(explicitDetail) ? explicitDetail : undefined);
    if (code !== raw.code || detail !== raw.detail) {
      return new RpcCallError(raw.message, code, detail);
    }
    return raw;
  }
  if (raw && typeof raw === 'object') {
    const obj = raw as Record<string, unknown>;
    if ('message' in obj || 'error' in obj) {
      const m = 'message' in obj ? obj.message : obj.error;
      const message = typeof m === 'string' ? m : String(m ?? raw);
      const code =
        typeof explicitCode === 'number'
          ? explicitCode
          : typeof obj.code === 'number'
            ? obj.code
            : typeof obj.errorCode === 'number'
              ? obj.errorCode
              : undefined;
      const detail = isErrorDetail(explicitDetail) ? explicitDetail : extractDetail(obj);
      return new RpcCallError(message, code, detail);
    }
  }
  const message = raw instanceof Error ? raw.message : String(raw ?? '');
  return new RpcCallError(
    message,
    typeof explicitCode === 'number' ? explicitCode : undefined,
    isErrorDetail(explicitDetail) ? explicitDetail : undefined,
  );
}

export function rpcErrorCode(e: unknown): number | undefined {
  if (e && typeof e === 'object' && 'code' in e && typeof (e as { code?: unknown }).code === 'number') {
    return (e as { code: number }).code;
  }
  return undefined;
}

export function rpcErrorDetail(e: unknown): ErrorDetail | undefined {
  if (!e || typeof e !== 'object') return undefined;
  return extractDetail(e as Record<string, unknown>);
}

export function rpcErrorKey(e: unknown): string | undefined {
  return rpcErrorDetail(e)?.key;
}

export function rpcErrorMessage(e: unknown): string {
  if (e instanceof Error) return e.message;
  if (typeof e === 'string') return e;
  if (e && typeof e === 'object') {
    const o = e as { message?: unknown; error?: unknown };
    if (typeof o.message === 'string') return o.message;
    if (typeof o.error === 'string') return o.error;
  }
  return String(e ?? '');
}

/**
 * Prefer structured JSON-RPC error codes, falling back to English message patterns only when
 * `code` is absent or generic `-32000`.
 */
function matchRpcError(e: unknown, expectedCode: number, fallbackPattern: RegExp): boolean {
  const code = rpcErrorCode(e);
  if (code === expectedCode) return true;
  if (code !== undefined && code !== RPC_ERR.INTERNAL) return false;
  return fallbackPattern.test(rpcErrorMessage(e));
}

export const isUnknownMethod = (e: unknown): boolean =>
  matchRpcError(e, RPC_ERR.METHOD_NOT_FOUND, /unknown method|method not found|unknown command|-32601/i);

export const isConflict = (e: unknown): boolean =>
  matchRpcError(e, RPC_ERR.CONFLICT, /modified on disk|conflict/i);

export const isAlreadyExists = (e: unknown): boolean =>
  matchRpcError(e, RPC_ERR.ALREADY_EXISTS, /already exists/i);

export const isBranchNotMerged = (e: unknown): boolean =>
  matchRpcError(e, RPC_ERR.BRANCH_NOT_MERGED, /not fully merged|git branch -D/i);

export const isDisconnectedOrTimeout = (e: unknown): boolean => {
  const code = rpcErrorCode(e);
  if (code === RPC_ERR.DISCONNECTED || code === RPC_ERR.TIMEOUT) return true;
  const key = rpcErrorKey(e);
  if (key && (key.includes('timeout') || key.includes('Timeout') || key.includes('disconnected') || key.includes('connectionClosed') || key.includes('notConnected'))) {
    return true;
  }
  return /timed out|timeout|disconnect|connection closed|not connected/i.test(rpcErrorMessage(e));
};
