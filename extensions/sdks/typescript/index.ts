// Zero-dependency TypeScript / Node.js 22.18+ SDK for the Yi Connector Protocol (YCP v1.0).
// Supports BOTH Managed Stdio (`YCP_TRANSPORT=stdio`) and Standalone Loopback WebSocket (`ws`).

import { randomBytes, timingSafeEqual } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { createServer, type Server } from 'node:http';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { createInterface, type Interface } from 'node:readline';
import type { Readable, Writable } from 'node:stream';

export const PROTOCOL_VERSION = '1.0';
export const MCP_PROTOCOL_VERSION = '2025-06-18';
export const DEFAULT_WS_CONNECT_TIMEOUT_MS = 15_000;

export type McpTransport = 'http' | 'stdio';
export type McpMount = 'bot_and_tasks' | 'bot_only' | 'tasks_only';
export type McpRisk = 'read' | 'write' | 'destructive';
export type McpSource = 'builtin' | 'external' | 'native' | (string & {});
export type OutboxDisposition = 'retryable' | 'permanent' | 'gone';

const CAPABILITY_ALIASES: Record<string, string> = {
  'context.read': 'resources.context',
  'media.fetch': 'resources.media',
};

const TERMINAL_DISCONNECT_KEYWORDS = [
  'revoked',
  'disabled',
  'deleted',
  'rotated',
  'superseded',
  'switched to managed',
];

const MAX_TRACKED_MCP_SESSIONS = 1024;

export interface McpServerRef {
  name: string;
  description?: string;
  transport: McpTransport;
  url?: string;
  headers?: Record<string, string>;
  command?: string;
  args?: string[];
  cwd?: string;
  env?: Record<string, string>;
  mount?: McpMount;
  riskDefault?: McpRisk;
  source?: McpSource;
}

export interface McpToolSpec {
  name: string;
  description: string;
  readOnly?: boolean;
  destructive?: boolean;
  inputSchema?: Record<string, unknown>;
  annotations?: Record<string, unknown>;
  domain?: string;
  handler: (args: Record<string, unknown>) => Promise<unknown> | unknown;
}

export interface OutboxErrorOptions {
  disposition?: OutboxDisposition;
  retryAfterSec?: number;
}

/**
 * Typed outbox delivery error specifying YCP `outbox/nack` disposition
 * (`retryable`, `permanent`, or `gone`) and optional retry backoff seconds.
 */
export class OutboxError extends Error {
  readonly disposition: OutboxDisposition;
  readonly retryAfterSec?: number;

  constructor(
    message: string,
    dispositionOrOpts: OutboxDisposition | OutboxErrorOptions = 'retryable',
    retryAfterSec?: number,
  ) {
    super(message);
    this.name = 'OutboxError';
    let rawDisp: OutboxDisposition | undefined;
    let rawRetry: number | undefined;
    if (typeof dispositionOrOpts === 'string') {
      rawDisp = dispositionOrOpts;
      rawRetry = retryAfterSec;
    } else if (isPlainObject(dispositionOrOpts)) {
      rawDisp = dispositionOrOpts.disposition;
      rawRetry = dispositionOrOpts.retryAfterSec;
    }
    this.disposition =
      rawDisp === 'retryable' || rawDisp === 'permanent' || rawDisp === 'gone'
        ? rawDisp
        : 'retryable';
    if (typeof rawRetry === 'number' && Number.isFinite(rawRetry)) {
      this.retryAfterSec = Math.max(1, Math.trunc(rawRetry));
    }
  }
}

export interface ConnectorOptions {
  name: string;
  version?: string;
  capabilities?: string[];
  promptHint?: string;
  token?: string;
  gatewayUrl?: string;
  transport?: 'ws' | 'stdio';
  wsConnectTimeoutMs?: number;
  initialBackoffMs?: number;
  stdioInput?: Readable;
  stdioOutput?: Writable;
}

function safeEqualString(a: string, b: string): boolean {
  const bufA = Buffer.from(a, 'utf8');
  const bufB = Buffer.from(b, 'utf8');
  if (bufA.length !== bufB.length) return false;
  return timingSafeEqual(bufA, bufB);
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isValidMcpSessionId(raw: string | string[] | undefined): string | null {
  if (typeof raw !== 'string') return null;
  if (raw.length === 0 || raw.length > 512) return null;
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (code < 0x21 || code > 0x7e) return null;
  }
  return raw;
}

function isTerminalDisconnectReason(reason: string): boolean {
  const lower = reason.trim().toLowerCase();
  if (!lower) return false;
  return TERMINAL_DISCONNECT_KEYWORDS.some((kw) => lower.includes(kw));
}

function normalizeCapabilities(rawCaps?: string[]): string[] {
  const source = rawCaps ? [...rawCaps] : ['inbox', 'outbox'];
  const out: string[] = [];
  for (const cap of source) {
    const canon = CAPABILITY_ALIASES[cap] ?? cap;
    if (!out.includes(canon)) out.push(canon);
  }
  return out;
}

function formatToolAnnotations(spec: McpToolSpec): Record<string, unknown> {
  const merged: Record<string, unknown> = isPlainObject(spec.annotations)
    ? { ...spec.annotations }
    : {};
  const trimmedDomain = typeof spec.domain === 'string' ? spec.domain.trim() : '';
  if (trimmedDomain) {
    const existing = merged.yiDomain;
    if (typeof existing !== 'string' || !existing.trim()) {
      merged.yiDomain = trimmedDomain;
    }
  }
  if (!('readOnlyHint' in merged)) merged.readOnlyHint = spec.readOnly ?? true;
  if (!('destructiveHint' in merged)) merged.destructiveHint = spec.destructive ?? false;
  return merged;
}

function sanitizeMcpServerName(raw: string): string {
  const cleaned = String(raw ?? '')
    .trim()
    .replace(/[^A-Za-z0-9_-]+/g, '_')
    .replace(/^_+|_+$/g, '')
    .slice(0, 64);
  return cleaned && /[A-Za-z0-9]/.test(cleaned) ? cleaned : 'connector';
}

/** Apply +/-25% random jitter to a reconnect backoff delay in milliseconds. */
export function jitteredDelay(baseMs: number, random: () => number = Math.random): number {
  const r = Math.min(1, Math.max(0, random()));
  const factor = 0.75 + r * 0.5;
  return Math.max(1, Math.round(baseMs * factor));
}

export function discoverGatewayUrl(): string {
  const envUrl = process.env.YCP_GATEWAY_URL?.trim();
  if (envUrl) return envUrl;
  const base = process.env.YI_CONSOLE_HOME?.trim() || join(homedir(), '.yi-console');
  try {
    const raw = readFileSync(join(base, 'connector-gateway.json'), 'utf8');
    const parsed = JSON.parse(raw);
    if (typeof parsed?.url === 'string' && parsed.url) return parsed.url;
  } catch {
    // fall through
  }
  return 'ws://127.0.0.1:19800/ycp/v1';
}

export function loadInjectedConfig(): Record<string, unknown> {
  const raw = process.env.YCP_CONFIG_JSON?.trim();
  if (!raw) return {};
  try {
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : {};
  } catch {
    return {};
  }
}

export class YcpConnector {
  readonly name: string;
  readonly version: string;
  readonly capabilities: string[];
  readonly promptHint?: string;
  readonly token: string;
  readonly gatewayUrl: string;
  readonly transport: 'ws' | 'stdio';
  readonly config: Record<string, unknown>;
  readonly wsConnectTimeoutMs: number;
  readonly initialBackoffMs: number;

  connectorId = process.env.YCP_CONNECTOR_ID ?? '';
  sessionId = '';
  bindings: Record<string, unknown>[] = [];
  heartbeatMs = 30_000;

  private readonly stdioInput?: Readable;
  private readonly stdioOutput?: Writable;
  private mcpServers: McpServerRef[] = [];
  private localMcpTools = new Map<string, McpToolSpec>();
  private localMcpHttp?: { server: Server; ref: McpServerRef };
  private localMcpHttpPromise?: Promise<McpServerRef | null>;
  private outboxHandler?: (env: Record<string, unknown>) => Promise<string | void> | string | void;
  private streamHandler?: (params: Record<string, unknown>) => Promise<void> | void;
  private reactHandler?: (params: Record<string, unknown>) => Promise<void> | void;
  private authUpdatedHandler?: (params: Record<string, unknown>) => Promise<void> | void;
  private contextHandler?: (params: Record<string, unknown>) => Promise<Record<string, unknown>>;
  private mediaHandler?: (params: Record<string, unknown>) => Promise<Record<string, unknown>>;
  private bindingsHandler?: (bindings: Record<string, unknown>[]) => Promise<void> | void;
  private readyHandler?: () => Promise<void> | void;
  private shutdownHandlers: Array<() => Promise<void> | void> = [];

  private nextId = 1;
  private pending = new Map<number, { resolve: (v: any) => void; reject: (e: Error) => void }>();
  private sendFn?: (frame: string) => void;
  private stopped = false;
  private activeRl?: Interface;
  private activeWs?: WebSocket;
  private activeWsAbort?: () => void;
  private activeHb?: ReturnType<typeof setInterval>;
  private reconnectTimer?: ReturnType<typeof setTimeout>;
  private reconnectWake?: () => void;

  constructor(opts: ConnectorOptions) {
    this.name = opts.name;
    this.version = opts.version ?? '1.0.0';
    this.capabilities = normalizeCapabilities(opts.capabilities);
    this.promptHint = opts.promptHint;
    this.token = opts.token ?? process.env.YCP_TOKEN?.trim() ?? '';
    this.gatewayUrl = opts.gatewayUrl ?? discoverGatewayUrl();
    const envTransport = (process.env.YCP_TRANSPORT ?? '').trim().toLowerCase();
    const rawTransport = opts.transport ?? (envTransport === 'stdio' ? 'stdio' : 'ws');
    this.transport = rawTransport.trim().toLowerCase() === 'stdio' ? 'stdio' : 'ws';
    this.config = loadInjectedConfig();
    this.wsConnectTimeoutMs =
      typeof opts.wsConnectTimeoutMs === 'number' && Number.isFinite(opts.wsConnectTimeoutMs) && opts.wsConnectTimeoutMs > 0
        ? opts.wsConnectTimeoutMs
        : DEFAULT_WS_CONNECT_TIMEOUT_MS;
    this.initialBackoffMs =
      typeof opts.initialBackoffMs === 'number' && Number.isFinite(opts.initialBackoffMs) && opts.initialBackoffMs > 0
        ? opts.initialBackoffMs
        : 1000;
    this.stdioInput = opts.stdioInput;
    this.stdioOutput = opts.stdioOutput;
  }

  onReady(fn: () => Promise<void> | void): this {
    this.readyHandler = fn;
    return this;
  }

  onOutbox(fn: (env: Record<string, unknown>) => Promise<string | void> | string | void): this {
    this.outboxHandler = fn;
    return this;
  }

  onStream(fn: (params: Record<string, unknown>) => Promise<void> | void): this {
    this.streamHandler = fn;
    if (!this.capabilities.includes('outbox.stream')) this.capabilities.push('outbox.stream');
    return this;
  }

  onReact(fn: (params: Record<string, unknown>) => Promise<void> | void): this {
    this.reactHandler = fn;
    if (!this.capabilities.includes('outbox.react')) this.capabilities.push('outbox.react');
    return this;
  }

  onAuthUpdated(fn: (params: Record<string, unknown>) => Promise<void> | void): this {
    this.authUpdatedHandler = fn;
    return this;
  }

  onContext(fn: (params: Record<string, unknown>) => Promise<Record<string, unknown>>): this {
    this.contextHandler = fn;
    if (!this.capabilities.includes('resources.context')) this.capabilities.push('resources.context');
    return this;
  }

  onMedia(fn: (params: Record<string, unknown>) => Promise<Record<string, unknown>>): this {
    this.mediaHandler = fn;
    if (!this.capabilities.includes('resources.media')) this.capabilities.push('resources.media');
    return this;
  }

  onBindingsUpdated(fn: (bindings: Record<string, unknown>[]) => Promise<void> | void): this {
    this.bindingsHandler = fn;
    return this;
  }

  onShutdown(fn: () => Promise<void> | void): this {
    this.shutdownHandlers.push(fn);
    return this;
  }

  /** Declare an external standard MCP server (http / stdio) to expose via YCP. */
  exposeMcpServer(spec: McpServerRef): this {
    const normalizedSource = typeof spec.source === 'string' ? spec.source.trim() : '';
    this.mcpServers.push({ ...spec, source: normalizedSource || 'external' });
    if (!this.capabilities.includes('mcp')) this.capabilities.push('mcp');
    return this;
  }

  /** Register a tool hosted by this SDK's embedded loopback standard MCP Streamable HTTP server. */
  registerMcpTool(spec: McpToolSpec): this {
    this.localMcpTools.set(spec.name, spec);
    if (!this.capabilities.includes('mcp')) this.capabilities.push('mcp');
    return this;
  }

  private ensureLocalMcpServer(): Promise<McpServerRef | null> {
    if (this.localMcpTools.size === 0) return Promise.resolve(null);
    if (this.localMcpHttp) return Promise.resolve(this.localMcpHttp.ref);
    if (this.localMcpHttpPromise) return this.localMcpHttpPromise;
    const startPromise = this.startLocalMcpServer().finally(() => {
      if (this.localMcpHttpPromise === startPromise) {
        this.localMcpHttpPromise = undefined;
      }
    });
    this.localMcpHttpPromise = startPromise;
    return startPromise;
  }

  private async startLocalMcpServer(): Promise<McpServerRef | null> {
    const secret = randomBytes(24).toString('hex');
    const serverName = sanitizeMcpServerName(this.name);
    const activeSessions = new Set<string>();
    const server = createServer((req, res) => {
      if (req.headers.origin !== undefined) {
        req.resume();
        res.writeHead(403, { 'Content-Type': 'application/json' }).end('{"error":"Forbidden: Origin header not allowed"}');
        return;
      }
      const reqPath = (req.url ?? '').split('?')[0];
      if (reqPath !== '/mcp') {
        req.resume();
        res.writeHead(404, { 'Content-Type': 'application/json' }).end('{"error":"Not found"}');
        return;
      }
      const authHeader = typeof req.headers.authorization === 'string' ? req.headers.authorization : '';
      if (!safeEqualString(authHeader, `Bearer ${secret}`)) {
        req.resume();
        res.writeHead(401, { 'Content-Type': 'application/json' }).end('{"error":"Unauthorized"}');
        return;
      }
      if (req.method === 'DELETE') {
        req.resume();
        const sessionId = isValidMcpSessionId(req.headers['mcp-session-id']);
        if (!sessionId) {
          res.writeHead(400, { 'Content-Type': 'application/json' }).end('{"error":"Missing or invalid Mcp-Session-Id header"}');
          return;
        }
        activeSessions.delete(sessionId);
        res.writeHead(204).end();
        return;
      }
      if (req.method !== 'POST') {
        req.resume();
        res.writeHead(405, { 'Content-Type': 'application/json', Allow: 'POST, DELETE' }).end('{"error":"Method not allowed"}');
        return;
      }
      const chunks: Buffer[] = [];
      let totalBytes = 0;
      let aborted = false;
      const maxBytes = 4 * 1024 * 1024;
      req.on('data', (c: Buffer) => {
        if (aborted) return;
        totalBytes += c.length;
        if (totalBytes > maxBytes) {
          aborted = true;
          res.writeHead(413, { 'Content-Type': 'application/json' }).end('{"error":"Payload too large"}');
          req.destroy();
          return;
        }
        chunks.push(c);
      });
      req.on('end', () => {
        if (aborted) return;
        void (async () => {
          let rpc: unknown;
          try {
            rpc = JSON.parse(Buffer.concat(chunks).toString('utf8'));
          } catch {
            res.writeHead(400, { 'Content-Type': 'application/json' }).end('{"error":"Parse error"}');
            return;
          }
          if (!isPlainObject(rpc)) {
            res.writeHead(400, { 'Content-Type': 'application/json' }).end('{"error":"Invalid JSON-RPC request object"}');
            return;
          }
          if (rpc.id === undefined || rpc.id === null) {
            res.writeHead(202).end();
            return;
          }
          const reply = (payload: Record<string, unknown>, headers: Record<string, string> = {}) => {
            try {
              res.writeHead(200, { 'Content-Type': 'application/json', ...headers }).end(JSON.stringify(payload));
            } catch {
              // Ignore write errors when client disconnects early.
            }
          };
          const rpcMethod = rpc.method;
          if (typeof rpcMethod !== 'string' || !rpcMethod) {
            reply({ jsonrpc: '2.0', id: rpc.id, error: { code: -32600, message: 'Invalid Request: missing method' } });
            return;
          }
          const rawParams = rpc.params;
          let rpcParams: Record<string, unknown>;
          if (rawParams === undefined || rawParams === null) {
            rpcParams = {};
          } else if (isPlainObject(rawParams)) {
            rpcParams = rawParams;
          } else {
            reply({ jsonrpc: '2.0', id: rpc.id, error: { code: -32602, message: 'Invalid params: expected JSON object' } });
            return;
          }
          if (rpcMethod === 'initialize') {
            const protoVer =
              typeof rpcParams.protocolVersion === 'string' && rpcParams.protocolVersion
                ? rpcParams.protocolVersion
                : MCP_PROTOCOL_VERSION;
            const sessionId = randomBytes(8).toString('hex');
            if (activeSessions.size >= MAX_TRACKED_MCP_SESSIONS) {
              const oldest = activeSessions.values().next().value;
              if (oldest !== undefined) activeSessions.delete(oldest);
            }
            activeSessions.add(sessionId);
            reply(
              {
                jsonrpc: '2.0',
                id: rpc.id,
                result: {
                  protocolVersion: protoVer,
                  capabilities: { tools: {} },
                  serverInfo: { name: serverName, version: this.version },
                },
              },
              { 'Mcp-Session-Id': sessionId },
            );
            return;
          }
          if (rpcMethod === 'ping') {
            reply({ jsonrpc: '2.0', id: rpc.id, result: {} });
            return;
          }
          if (rpcMethod === 'tools/list') {
            reply({
              jsonrpc: '2.0',
              id: rpc.id,
              result: {
                tools: [...this.localMcpTools.values()].map((t) => ({
                  name: t.name,
                  description: t.description,
                  inputSchema: t.inputSchema ?? { type: 'object', properties: {} },
                  annotations: formatToolAnnotations(t),
                })),
              },
            });
            return;
          }
          if (rpcMethod === 'tools/call') {
            const rawName = rpcParams.name;
            if (typeof rawName !== 'string' || !rawName) {
              reply({ jsonrpc: '2.0', id: rpc.id, error: { code: -32602, message: "Invalid params: 'name' must be a non-empty string" } });
              return;
            }
            const rawArgs = rpcParams.arguments;
            let toolArgs: Record<string, unknown>;
            if (rawArgs === undefined || rawArgs === null) {
              toolArgs = {};
            } else if (isPlainObject(rawArgs)) {
              toolArgs = rawArgs;
            } else {
              reply({ jsonrpc: '2.0', id: rpc.id, error: { code: -32602, message: "Invalid params: 'arguments' must be a JSON object" } });
              return;
            }
            const spec = this.localMcpTools.get(rawName);
            if (!spec) {
              reply({ jsonrpc: '2.0', id: rpc.id, error: { code: -32601, message: `Unknown tool: ${rawName}` } });
              return;
            }
            try {
              const out = await spec.handler(toolArgs);
              const text = typeof out === 'string' ? out : (JSON.stringify(out) ?? 'null');
              reply({ jsonrpc: '2.0', id: rpc.id, result: { content: [{ type: 'text', text }], isError: false } });
            } catch (e: any) {
              reply({ jsonrpc: '2.0', id: rpc.id, result: { content: [{ type: 'text', text: String(e?.message ?? e) }], isError: true } });
            }
            return;
          }
          reply({ jsonrpc: '2.0', id: rpc.id, error: { code: -32601, message: `Method not found: ${rpcMethod}` } });
        })().catch((err) => {
          process.stderr.write(`[${this.name}] local MCP handler error: ${err}\n`);
          if (!res.headersSent) {
            try {
              res.writeHead(500, { 'Content-Type': 'application/json' }).end('{"error":"Internal error"}');
            } catch {
              // Ignore write errors on error fallback.
            }
          }
        });
      });
    });

    let port: number;
    try {
      port = await new Promise<number>((resolve, reject) => {
        server.once('error', reject);
        server.listen(0, '127.0.0.1', () => {
          server.removeListener('error', reject);
          const addr = server.address();
          resolve(typeof addr === 'object' && addr ? addr.port : 0);
        });
      });
    } catch (err) {
      try {
        server.closeAllConnections?.();
        server.close();
      } catch {
        // ignore
      }
      throw err;
    }

    if (this.stopped) {
      try {
        server.closeAllConnections?.();
        server.close();
      } catch {
        // ignore
      }
      return null;
    }

    const ref: McpServerRef = {
      name: serverName,
      description: `MCP server exposed by ${this.name}`,
      transport: 'http',
      url: `http://127.0.0.1:${port}/mcp`,
      headers: { Authorization: `Bearer ${secret}` },
      mount: 'bot_and_tasks',
      riskDefault: 'write',
      source: 'builtin',
    };
    this.localMcpHttp = { server, ref };
    return ref;
  }

  async notifyMcpChanged(): Promise<void> {
    const list = [...this.mcpServers];
    const localRef = await this.ensureLocalMcpServer();
    if (localRef) list.unshift(localRef);
    this.sendFn?.(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/mcp/list_changed', params: { mcpServers: list } }));
  }

  call<T = any>(method: string, params: Record<string, unknown> = {}, timeoutMs = 30_000): Promise<T> {
    if (!this.sendFn) return Promise.reject(new Error('Connector is not connected'));
    const id = this.nextId++;
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`YCP call ${method} timed out`));
      }, timeoutMs);
      this.pending.set(id, {
        resolve: (v) => {
          clearTimeout(timer);
          resolve(v);
        },
        reject: (e) => {
          clearTimeout(timer);
          reject(e);
        },
      });
      try {
        this.sendFn!(JSON.stringify({ jsonrpc: '2.0', id, method, params }));
      } catch (err) {
        clearTimeout(timer);
        this.pending.delete(id);
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    });
  }

  pushEvents(events: Record<string, unknown>[]) {
    return this.call('inbox/push', { events });
  }

  resolveInteraction(params: {
    interactionId: string;
    botId: string;
    decision: string;
    actor: { id: string; name?: string; role?: string };
    optionId?: string;
    editedText?: string;
    comment?: string;
  }) {
    return this.call('interactions/resolve', params);
  }

  abortStream(params: {
    streamId: string;
    botId: string;
    actor: { id: string; name?: string; role?: string };
    reason?: string;
  }) {
    const actor: Record<string, unknown> = {
      id: params.actor.id,
      role: params.actor.role ?? 'owner',
    };
    if (params.actor.name) actor.name = params.actor.name;
    const payload: Record<string, unknown> = {
      streamId: params.streamId,
      botId: params.botId,
      actor,
    };
    if (params.reason) payload.reason = params.reason;
    return this.call<{ status: string }>('stream/abort', payload);
  }

  outboxPull(opts: { botId?: string; limit?: number; leaseSec?: number } = {}) {
    const params: Record<string, unknown> = {};
    if (opts.botId) params.botId = opts.botId;
    if (opts.limit !== undefined) params.limit = opts.limit;
    if (opts.leaseSec !== undefined) params.leaseSec = opts.leaseSec;
    return this.call<{ items: Record<string, unknown>[] }>('outbox/pull', params);
  }

  outboxAck(outboxId: string, leaseToken: string, externalMessageId?: string) {
    const params: Record<string, unknown> = { outboxId, leaseToken };
    if (externalMessageId) params.externalMessageId = externalMessageId;
    return this.call<{ ok: boolean }>('outbox/ack', params);
  }

  outboxNack(
    outboxId: string,
    leaseToken: string,
    error: string,
    disposition: OutboxDisposition = 'retryable',
    retryAfterSec?: number,
  ) {
    const params: Record<string, unknown> = {
      outboxId,
      leaseToken,
      disposition,
      error: error.trim() || 'Delivery failed',
    };
    if (typeof retryAfterSec === 'number' && Number.isFinite(retryAfterSec)) {
      params.retryAfterSec = Math.max(1, Math.trunc(retryAfterSec));
    }
    return this.call<{ ok: boolean }>('outbox/nack', params);
  }

  outboxExtend(outboxId: string, leaseToken: string, leaseSec = 60) {
    return this.call<{ leaseExpiresAt: number }>('outbox/extend', {
      outboxId,
      leaseToken,
      leaseSec,
    });
  }

  kvGet(key: string): Promise<string | null> {
    return this.call<{ value: string | null }>('kv/get', { key }).then((r) => r?.value ?? null);
  }

  kvSet(key: string, value: string | null): Promise<void> {
    if (value === null) return this.call('kv/delete', { key }).then(() => undefined);
    return this.call('kv/set', { key, value }).then(() => undefined);
  }

  reportStatus(state: 'ok' | 'degraded' | 'error', detail = '', metrics?: Record<string, unknown>) {
    const params: Record<string, unknown> = { state, detail };
    if (metrics !== undefined) {
      params.metrics = metrics;
    }
    return this.call('status/report', params);
  }

  private invokeReady(): void {
    if (!this.readyHandler) return;
    try {
      void Promise.resolve(this.readyHandler()).catch((err) => {
        process.stderr.write(`[${this.name}] ready handler error: ${err}\n`);
      });
    } catch (err) {
      process.stderr.write(`[${this.name}] ready handler error: ${err}\n`);
    }
  }

  private invokeBindingsUpdated(bindings: Record<string, unknown>[]): void {
    if (!this.bindingsHandler) return;
    try {
      void Promise.resolve(this.bindingsHandler(bindings)).catch((err) => {
        process.stderr.write(`[${this.name}] bindings handler error: ${err}\n`);
      });
    } catch (err) {
      process.stderr.write(`[${this.name}] bindings handler error: ${err}\n`);
    }
  }

  private invokeNotificationHandler(
    label: string,
    handler: ((params: Record<string, unknown>) => Promise<void> | void) | undefined,
    params: Record<string, unknown>,
  ): void {
    if (!handler) return;
    try {
      void Promise.resolve(handler(params)).catch((err) => {
        process.stderr.write(`[${this.name}] ${label} handler error: ${err}\n`);
      });
    } catch (err) {
      process.stderr.write(`[${this.name}] ${label} handler error: ${err}\n`);
    }
  }

  private failAllPending(reason: string): void {
    const err = new Error(reason);
    for (const p of this.pending.values()) p.reject(err);
    this.pending.clear();
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = undefined;
    }
    if (this.reconnectWake) {
      const wake = this.reconnectWake;
      this.reconnectWake = undefined;
      wake();
    }
  }

  private closeLocalMcpServer(): void {
    this.localMcpHttpPromise = undefined;
    if (this.localMcpHttp) {
      const { server } = this.localMcpHttp;
      this.localMcpHttp = undefined;
      try {
        server.closeAllConnections?.();
      } catch {
        // ignore closeAllConnections errors
      }
      try {
        server.close();
      } catch {
        // ignore close errors
      }
    }
  }

  private cleanupResources(): void {
    this.clearReconnectTimer();
    if (this.activeHb) {
      clearInterval(this.activeHb);
      this.activeHb = undefined;
    }
    if (this.activeRl) {
      try {
        this.activeRl.close();
      } catch {
        // ignore
      }
      this.activeRl = undefined;
    }
    if (this.activeWsAbort) {
      const abort = this.activeWsAbort;
      this.activeWsAbort = undefined;
      abort();
    } else if (this.activeWs) {
      try {
        this.activeWs.close();
      } catch {
        // ignore
      }
      this.activeWs = undefined;
    }
    this.sendFn = undefined;
    this.failAllPending('Connector stopped');
    this.closeLocalMcpServer();
  }

  private async safeSend(payload: Record<string, unknown>): Promise<void> {
    const send = this.sendFn;
    if (!send) return;
    try {
      await Promise.resolve(send(JSON.stringify(payload)));
    } catch {
      // Ignore transport write errors on async replies.
    }
  }

  private async handleFrame(raw: string) {
    let msg: unknown;
    try {
      msg = JSON.parse(raw);
    } catch {
      return;
    }
    if (!isPlainObject(msg)) return;

    if ('id' in msg && !('method' in msg)) {
      const p = this.pending.get(msg.id as number);
      if (p) {
        this.pending.delete(msg.id as number);
        if (msg.error) {
          const errObj = isPlainObject(msg.error) ? msg.error : null;
          p.reject(
            new Error(
              errObj ? `YCP error ${errObj.code}: ${errObj.message}` : `YCP error: ${String(msg.error)}`,
            ),
          );
        } else {
          p.resolve(msg.result);
        }
      }
      return;
    }

    const reqId = msg.id;
    const isNotification = reqId === undefined || reqId === null;
    const rawMethod = msg.method;
    if (typeof rawMethod !== 'string' || !rawMethod) {
      if (!isNotification) {
        await this.safeSend({
          jsonrpc: '2.0',
          id: reqId,
          error: { code: -32600, message: 'Invalid Request: missing method' },
        });
      }
      return;
    }
    const method = rawMethod;

    const rawParams = msg.params;
    let params: Record<string, unknown>;
    if (rawParams === undefined || rawParams === null) {
      params = {};
    } else if (isPlainObject(rawParams)) {
      params = rawParams;
    } else {
      if (!isNotification) {
        await this.safeSend({
          jsonrpc: '2.0',
          id: reqId,
          error: { code: -32602, message: 'Invalid params: expected JSON object' },
        });
      }
      return;
    }

    if (isNotification) {
      if (method === 'notifications/outbox/deliver') {
        void this.handleOutbox(params).catch((err) => {
          process.stderr.write(`[${this.name}] outbox handler error: ${err}\n`);
        });
      } else if (method === 'notifications/outbox/stream') {
        this.invokeNotificationHandler('stream', this.streamHandler, params);
      } else if (method === 'notifications/outbox/react') {
        this.invokeNotificationHandler('react', this.reactHandler, params);
      } else if (method === 'notifications/auth/updated') {
        this.invokeNotificationHandler('auth updated', this.authUpdatedHandler, params);
      } else if (method === 'notifications/bindings/updated') {
        this.bindings = Array.isArray(params.bindings) ? (params.bindings as Record<string, unknown>[]) : [];
        this.invokeBindingsUpdated(this.bindings);
      } else if (method === 'notifications/disconnect') {
        const reason = typeof params.reason === 'string' ? params.reason : '';
        process.stderr.write(`[${this.name}] disconnected by daemon: ${reason}\n`);
        if (isTerminalDisconnectReason(reason)) {
          this.stop();
        }
      }
      return;
    }

    try {
      if (method === 'context/read') {
        if (!this.contextHandler) {
          await this.safeSend({
            jsonrpc: '2.0',
            id: reqId,
            error: { code: -32601, message: 'Method not found: context/read is not implemented' },
          });
          return;
        }
        const result = await this.contextHandler(params);
        await this.safeSend({ jsonrpc: '2.0', id: reqId, result });
      } else if (method === 'media/fetch') {
        if (!this.mediaHandler) {
          await this.safeSend({
            jsonrpc: '2.0',
            id: reqId,
            error: { code: -32601, message: 'Method not found: media/fetch is not implemented' },
          });
          return;
        }
        const result = await this.mediaHandler(params);
        await this.safeSend({ jsonrpc: '2.0', id: reqId, result });
      } else {
        await this.safeSend({
          jsonrpc: '2.0',
          id: reqId,
          error: { code: -32601, message: `Method not found: ${method}` },
        });
      }
    } catch (e: any) {
      await this.safeSend({
        jsonrpc: '2.0',
        id: reqId,
        error: { code: -32000, message: String(e?.message ?? e) },
      });
    }
  }

  private async handleOutbox(env: Record<string, unknown>) {
    const outboxId = String(env.outboxId ?? '');
    const leaseToken = String(env.leaseToken ?? '');
    if (!this.outboxHandler) {
      await this.outboxNack(outboxId, leaseToken, 'No outbox handler', 'permanent').catch(() => {});
      return;
    }
    let extId: string | void;
    try {
      extId = await this.outboxHandler(env);
    } catch (e: unknown) {
      const errMsg = e instanceof Error ? e.message : String(e);
      if (e instanceof OutboxError) {
        await this.outboxNack(
          outboxId,
          leaseToken,
          errMsg || 'Delivery failed',
          e.disposition,
          e.retryAfterSec,
        ).catch(() => {});
      } else {
        await this.outboxNack(outboxId, leaseToken, errMsg || 'Delivery failed', 'retryable').catch(() => {});
      }
      return;
    }
    // Delivery already succeeded; never call outbox/nack if outbox/ack fails.
    try {
      await this.outboxAck(outboxId, leaseToken, typeof extId === 'string' && extId ? extId : undefined);
    } catch (e: any) {
      process.stderr.write(`[${this.name}] warning: outbox/ack failed after delivery for ${outboxId}: ${String(e?.message ?? e)}\n`);
    }
  }

  private async handshake() {
    const mcpList = [...this.mcpServers];
    const localRef = await this.ensureLocalMcpServer();
    if (localRef) mcpList.unshift(localRef);
    const init: Record<string, unknown> = {
      protocolVersion: PROTOCOL_VERSION,
      token: this.token,
      clientInfo: {
        name: this.name,
        version: this.version,
        language: 'typescript',
        pid: process.pid,
      },
      capabilities: this.capabilities,
      mcpServers: mcpList,
    };
    if (this.promptHint) init.promptHint = this.promptHint;
    const res = await this.call<any>('initialize', init, this.wsConnectTimeoutMs);
    this.connectorId = res.connectorId ?? this.connectorId;
    this.sessionId = res.sessionId ?? '';
    this.bindings = res.bindings ?? [];
    this.heartbeatMs = Math.max(10_000, Number(res.heartbeatMs ?? 30_000));
    this.sendFn?.(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized', params: {} }));
  }

  async run(): Promise<void> {
    if (this.stopped) return;
    try {
      if (this.transport === 'stdio') {
        const input = this.stdioInput ?? process.stdin;
        const output = this.stdioOutput ?? process.stdout;
        this.sendFn = (frame) => {
          output.write(`${frame}\n`);
        };
        const rl = createInterface({ input, crlfDelay: Infinity });
        this.activeRl = rl;
        let closed = false;
        const closedPromise = new Promise<void>((resolve) => {
          rl.once('close', () => {
            closed = true;
            this.sendFn = undefined;
            this.failAllPending('Stdio closed');
            resolve();
          });
        });
        rl.on('line', (line) => {
          const trimmed = line.trim();
          if (trimmed) {
            void this.handleFrame(trimmed).catch((err) => {
              process.stderr.write(`[${this.name}] frame handler error: ${err}\n`);
            });
          }
        });
        if (!closed && !this.stopped) {
          await this.handshake();
        }
        if (!closed && !this.stopped) {
          this.activeHb = setInterval(() => {
            void this.call('ping', {}, 10_000).catch((err) => {
              if (closed || this.stopped) return;
              closed = true;
              process.stderr.write(`[${this.name}] stdio heartbeat failed: ${err}\n`);
              if (this.activeHb) {
                clearInterval(this.activeHb);
                this.activeHb = undefined;
              }
              this.sendFn = undefined;
              this.failAllPending(`Heartbeat failed: ${err}`);
              rl.close();
            });
          }, this.heartbeatMs);
          this.invokeReady();
          await closedPromise;
        }
        return;
      }

      let backoff = this.initialBackoffMs;
      while (!this.stopped) {
        try {
          await new Promise<void>((resolve, reject) => {
            const ws = new WebSocket(this.gatewayUrl);
            this.activeWs = ws;
            let hb: ReturnType<typeof setInterval> | null = null;
            let settled = false;
            let connectTimer: ReturnType<typeof setTimeout> | undefined;

            const cleanupAttempt = (reason: string) => {
              if (connectTimer !== undefined) {
                clearTimeout(connectTimer);
                connectTimer = undefined;
              }
              if (hb) {
                clearInterval(hb);
                if (this.activeHb === hb) this.activeHb = undefined;
                hb = null;
              }
              if (this.activeWsAbort === abortAttempt) {
                this.activeWsAbort = undefined;
              }
              if (this.activeWs === ws) {
                this.activeWs = undefined;
                this.sendFn = undefined;
                this.failAllPending(reason);
              }
            };

            const finishResolve = (reason = 'Disconnected') => {
              if (settled) return;
              settled = true;
              cleanupAttempt(reason);
              resolve();
            };

            const finishReject = (err: Error, reason = err.message) => {
              if (settled) return;
              settled = true;
              cleanupAttempt(reason);
              reject(err);
            };

            const abortAttempt = () => {
              try {
                ws.close();
              } catch {
                // ignore
              }
              finishResolve('Connector stopped');
            };
            this.activeWsAbort = abortAttempt;

            connectTimer = setTimeout(() => {
              connectTimer = undefined;
              try {
                ws.close();
              } catch {
                // ignore
              }
              finishReject(
                new Error(`WebSocket connect timed out after ${this.wsConnectTimeoutMs}ms`),
                'Connect timed out',
              );
            }, this.wsConnectTimeoutMs);

            ws.addEventListener('open', () => {
              if (settled || this.stopped || this.activeWs !== ws) {
                try {
                  ws.close();
                } catch {
                  // ignore
                }
                finishResolve('Connector stopped');
                return;
              }
              if (connectTimer !== undefined) {
                clearTimeout(connectTimer);
                connectTimer = undefined;
              }
              this.sendFn = (frame) => ws.send(frame);
              void (async () => {
                try {
                  await this.handshake();
                  if (settled || this.stopped || this.activeWs !== ws) {
                    try {
                      ws.close();
                    } catch {
                      // ignore
                    }
                    finishResolve('Connector stopped');
                    return;
                  }
                  backoff = this.initialBackoffMs;
                  hb = setInterval(() => {
                    void this.call('ping', {}, 10_000).catch((err) => {
                      process.stderr.write(`[${this.name}] WS heartbeat failed: ${err}\n`);
                      try {
                        ws.close();
                      } catch {
                        // ignore
                      }
                    });
                  }, this.heartbeatMs);
                  this.activeHb = hb;
                  this.invokeReady();
                } catch (err) {
                  try {
                    ws.close();
                  } catch {
                    // ignore
                  }
                  finishReject(err instanceof Error ? err : new Error(String(err)), 'Handshake failed');
                }
              })();
            });

            ws.addEventListener('message', (ev) => {
              if (!settled && this.activeWs === ws && typeof ev.data === 'string') {
                void this.handleFrame(ev.data).catch((err) => {
                  process.stderr.write(`[${this.name}] frame handler error: ${err}\n`);
                });
              }
            });

            ws.addEventListener('close', () => {
              finishResolve('Disconnected');
            });

            ws.addEventListener('error', () => {
              // close event follows (or timeout/abort already settled)
            });
          });
        } catch (err) {
          process.stderr.write(`[${this.name}] WS error: ${err}\n`);
        }
        if (this.stopped) break;
        const sleepMs = jitteredDelay(backoff);
        await new Promise<void>((resolve) => {
          this.reconnectWake = resolve;
          this.reconnectTimer = setTimeout(() => {
            this.reconnectTimer = undefined;
            this.reconnectWake = undefined;
            resolve();
          }, sleepMs);
        });
        backoff = Math.min(backoff * 2, 30_000);
      }
    } finally {
      this.stopped = true;
      for (const fn of [...this.shutdownHandlers]) {
        try {
          await fn();
        } catch (err) {
          process.stderr.write(`[${this.name}] shutdown handler error: ${err}\n`);
        }
      }
      this.cleanupResources();
    }
  }

  stop() {
    this.stopped = true;
    this.cleanupResources();
  }
}
