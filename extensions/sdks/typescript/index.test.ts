import assert from 'node:assert/strict';
import { createServer as createNetServer, type Socket } from 'node:net';
import { createInterface } from 'node:readline';
import { PassThrough } from 'node:stream';
import { describe, it } from 'node:test';
import {
  OutboxError,
  YcpConnector,
  jitteredDelay,
  type ConnectorOptions,
} from './index.ts';

interface JsonRpcFrame {
  jsonrpc?: string;
  id?: number | string | null;
  method?: string;
  params?: Record<string, unknown>;
  result?: unknown;
  error?: { code: number; message: string };
}

class MockStdioDaemon {
  readonly daemonToConn = new PassThrough();
  readonly connToDaemon = new PassThrough();
  readonly received: JsonRpcFrame[] = [];

  private waiters: Array<{
    pred: (frame: JsonRpcFrame) => boolean;
    resolve: (frame: JsonRpcFrame) => void;
    reject: (err: Error) => void;
    timer: ReturnType<typeof setTimeout>;
  }> = [];
  private requestHandlers = new Map<string, (params: Record<string, unknown>, id: number | string) => unknown>();
  private rl = createInterface({ input: this.connToDaemon, crlfDelay: Infinity });

  constructor() {
    this.requestHandlers.set('initialize', () => ({
      protocolVersion: '1.0',
      serverInfo: { name: 'yi-agentd', version: 'test' },
      connectorId: 'conn_ts_1',
      sessionId: 'sess_ts_1',
      heartbeatMs: 30_000,
      bindings: [
        {
          bindingId: 'bind_1',
          botId: 'bot_1',
          botName: 'Bot One',
          enabled: true,
          scopes: ['inbox:write', 'outbox:write', 'mcp:expose'],
          meta: {},
        },
      ],
      pendingOutbox: 0,
    }));
    this.requestHandlers.set('ping', () => ({ serverTime: Date.now() }));
    this.requestHandlers.set('status/report', () => ({ ok: true }));
    this.requestHandlers.set('outbox/ack', () => ({ ok: true }));
    this.requestHandlers.set('outbox/nack', () => ({ ok: true }));
    this.requestHandlers.set('outbox/pull', () => ({ items: [] }));
    this.requestHandlers.set('outbox/extend', () => ({ leaseExpiresAt: 1_700_000_090_000 }));
    this.requestHandlers.set('stream/abort', () => ({ status: 'aborted' }));

    this.rl.on('line', (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      const frame = JSON.parse(trimmed) as JsonRpcFrame;
      this.received.push(frame);
      this.notifyWaiters(frame);

      if (typeof frame.method === 'string' && frame.id !== undefined && frame.id !== null) {
        const handler = this.requestHandlers.get(frame.method);
        if (handler) {
          try {
            const result = handler(frame.params ?? {}, frame.id);
            this.send({ jsonrpc: '2.0', id: frame.id, result });
          } catch (err) {
            this.send({
              jsonrpc: '2.0',
              id: frame.id,
              error: { code: -32000, message: err instanceof Error ? err.message : String(err) },
            });
          }
        } else {
          this.send({
            jsonrpc: '2.0',
            id: frame.id,
            error: { code: -32601, message: `Unknown method: ${frame.method}` },
          });
        }
      }
    });
  }

  onRequest(method: string, fn: (params: Record<string, unknown>, id: number | string) => unknown): void {
    this.requestHandlers.set(method, fn);
  }

  send(frame: Record<string, unknown>): void {
    this.daemonToConn.write(`${JSON.stringify(frame)}\n`);
  }

  waitFor(pred: (frame: JsonRpcFrame) => boolean, timeoutMs = 3000): Promise<JsonRpcFrame> {
    const existing = this.received.find(pred);
    if (existing) return Promise.resolve(existing);
    return new Promise<JsonRpcFrame>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.waiters = this.waiters.filter((w) => w.timer !== timer);
        reject(new Error(`Timed out waiting for matching YCP frame after ${timeoutMs}ms`));
      }, timeoutMs);
      this.waiters.push({ pred, resolve, reject, timer });
    });
  }

  waitForCount(pred: (frame: JsonRpcFrame) => boolean, count: number, timeoutMs = 3000): Promise<JsonRpcFrame[]> {
    const check = () => this.received.filter(pred);
    if (check().length >= count) return Promise.resolve(check());
    return new Promise<JsonRpcFrame[]>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.waiters = this.waiters.filter((w) => w.timer !== timer);
        reject(new Error(`Timed out waiting for ${count} frames (got ${check().length})`));
      }, timeoutMs);
      const waiter = {
        pred: () => check().length >= count,
        resolve: () => resolve(check()),
        reject,
        timer,
      };
      this.waiters.push(waiter);
    });
  }

  private notifyWaiters(frame: JsonRpcFrame): void {
    const remaining: typeof this.waiters = [];
    for (const w of this.waiters) {
      if (w.pred(frame)) {
        clearTimeout(w.timer);
        w.resolve(frame);
      } else {
        remaining.push(w);
      }
    }
    this.waiters = remaining;
  }

  close(): void {
    for (const w of this.waiters) {
      clearTimeout(w.timer);
      w.reject(new Error('Mock daemon closed'));
    }
    this.waiters = [];
    this.rl.close();
    this.daemonToConn.end();
    this.connToDaemon.end();
  }
}

function createStdioConnector(
  daemon: MockStdioDaemon,
  overrides: Partial<ConnectorOptions> = {},
): YcpConnector {
  return new YcpConnector({
    name: 'ts-test-connector',
    version: '1.2.3',
    token: 'ycp_v1_test.secret_token',
    transport: 'stdio',
    stdioInput: daemon.daemonToConn,
    stdioOutput: daemon.connToDaemon,
    ...overrides,
  });
}

describe('YcpConnector TypeScript SDK', () => {
  it('SDK-01: reportStatus omits metrics when undefined and includes it when provided', async () => {
    const daemon = new MockStdioDaemon();
    const seenParams: Record<string, unknown>[] = [];
    daemon.onRequest('status/report', (params) => {
      seenParams.push(params);
      return { ok: true };
    });

    const conn = createStdioConnector(daemon);
    const readyPromise = new Promise<void>((resolve) => {
      conn.onReady(() => resolve());
    });
    const runPromise = conn.run();

    try {
      await readyPromise;

      await conn.reportStatus('ok', 'healthy');
      await conn.reportStatus('degraded', 'slow', { uatAuthorized: true, queueDepth: 4 });
      await conn.reportStatus('error', 'reset', {});

      assert.equal(seenParams.length, 3);
      assert.deepEqual(seenParams[0], { state: 'ok', detail: 'healthy' });
      assert.equal(Object.hasOwn(seenParams[0], 'metrics'), false);

      assert.deepEqual(seenParams[1], {
        state: 'degraded',
        detail: 'slow',
        metrics: { uatAuthorized: true, queueDepth: 4 },
      });

      assert.deepEqual(seenParams[2], { state: 'error', detail: 'reset', metrics: {} });
      assert.equal(Object.hasOwn(seenParams[2], 'metrics'), true);
    } finally {
      conn.stop();
      await runPromise;
      daemon.close();
    }
  });

  it('SDK-04 & SDK-08: local MCP HTTP server handles POST/DELETE, annotations.yiDomain, and concurrent startup deduplication', async () => {
    const daemon = new MockStdioDaemon();
    const conn = createStdioConnector(daemon);
    const readyPromise = new Promise<void>((resolve) => {
      conn.onReady(() => resolve());
    });
    const runPromise = conn.run();

    let mcpUrl = '';
    try {
      await readyPromise;

      conn.registerMcpTool({
        name: 'list_tickets',
        description: 'List open tickets',
        readOnly: true,
        domain: 'tickets',
        annotations: { idempotentHint: true },
        inputSchema: { type: 'object', properties: { status: { type: 'string' } } },
        handler: async (args) => ({ status: args.status ?? 'open', count: 2 }),
      });
      conn.registerMcpTool({
        name: 'purge_ticket',
        description: 'Delete a ticket',
        readOnly: false,
        destructive: true,
        domain: 'tickets',
        handler: async () => {
          throw new Error('permission denied');
        },
      });
      conn.registerMcpTool({
        name: 'custom_domain_tool',
        description: 'Preserve explicit yiDomain',
        domain: 'fallback_domain',
        annotations: { yiDomain: 'explicit_domain' },
        handler: () => 'ok',
      });

      // Concurrent cold startup must deduplicate onto a single HTTP listener and secret.
      await Promise.all([
        conn.notifyMcpChanged(),
        conn.notifyMcpChanged(),
        conn.notifyMcpChanged(),
      ]);

      const updates = await daemon.waitForCount((f) => f.method === 'notifications/mcp/list_changed', 3);
      assert.equal(updates.length, 3);
      const refs = updates.map((u) => {
        const list = u.params?.mcpServers as Array<Record<string, unknown>>;
        assert.equal(Array.isArray(list), true);
        assert.equal(list.length, 1);
        return list[0];
      });
      const firstUrl = String(refs[0].url ?? '');
      const firstAuth = String((refs[0].headers as Record<string, string>)?.Authorization ?? '');
      assert.match(firstUrl, /^http:\/\/127\.0\.0\.1:\d+\/mcp$/);
      assert.match(firstAuth, /^Bearer [0-9a-f]{48}$/);
      for (const ref of refs) {
        assert.equal(ref.url, firstUrl);
        assert.equal((ref.headers as Record<string, string>).Authorization, firstAuth);
      }
      mcpUrl = firstUrl;

      // 1. POST /mcp initialize
      const initRes = await fetch(mcpUrl, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          Authorization: firstAuth,
        },
        body: JSON.stringify({
          jsonrpc: '2.0',
          id: 1,
          method: 'initialize',
          params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'test', version: '1' } },
        }),
      });
      assert.equal(initRes.status, 200);
      const sessionId = initRes.headers.get('mcp-session-id');
      assert.ok(sessionId && sessionId.length >= 8);
      const initBody = (await initRes.json()) as Record<string, any>;
      assert.equal(initBody.result.protocolVersion, '2025-06-18');
      assert.equal(initBody.result.serverInfo.name, 'ts-test-connector');

      // 2. POST /mcp tools/list (verify annotations.yiDomain and hints)
      const listRes = await fetch(mcpUrl, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          Authorization: firstAuth,
          'Mcp-Session-Id': sessionId,
        },
        body: JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'tools/list', params: {} }),
      });
      assert.equal(listRes.status, 200);
      const listBody = (await listRes.json()) as Record<string, any>;
      const tools = listBody.result.tools as Array<Record<string, any>>;
      const listTickets = tools.find((t) => t.name === 'list_tickets');
      const purgeTicket = tools.find((t) => t.name === 'purge_ticket');
      const customDom = tools.find((t) => t.name === 'custom_domain_tool');
      assert.deepEqual(listTickets?.annotations, {
        idempotentHint: true,
        yiDomain: 'tickets',
        readOnlyHint: true,
        destructiveHint: false,
      });
      assert.deepEqual(purgeTicket?.annotations, {
        yiDomain: 'tickets',
        readOnlyHint: false,
        destructiveHint: true,
      });
      assert.equal(customDom?.annotations.yiDomain, 'explicit_domain');

      // 3. POST /mcp tools/call (success and error)
      const callOkRes = await fetch(mcpUrl, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: firstAuth, 'Mcp-Session-Id': sessionId },
        body: JSON.stringify({
          jsonrpc: '2.0',
          id: 3,
          method: 'tools/call',
          params: { name: 'list_tickets', arguments: { status: 'closed' } },
        }),
      });
      assert.equal(callOkRes.status, 200);
      const callOkBody = (await callOkRes.json()) as Record<string, any>;
      assert.equal(callOkBody.result.isError, false);
      assert.deepEqual(JSON.parse(callOkBody.result.content[0].text), { status: 'closed', count: 2 });

      const callErrRes = await fetch(mcpUrl, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: firstAuth, 'Mcp-Session-Id': sessionId },
        body: JSON.stringify({
          jsonrpc: '2.0',
          id: 4,
          method: 'tools/call',
          params: { name: 'purge_ticket', arguments: {} },
        }),
      });
      assert.equal(callErrRes.status, 200);
      const callErrBody = (await callErrRes.json()) as Record<string, any>;
      assert.equal(callErrBody.result.isError, true);
      assert.match(callErrBody.result.content[0].text, /permission denied/);

      // 4. DELETE /mcp security and session cleanup checks
      const delBadToken = await fetch(mcpUrl, {
        method: 'DELETE',
        headers: { Authorization: 'Bearer wrong-token', 'Mcp-Session-Id': sessionId },
      });
      assert.equal(delBadToken.status, 401);

      const delOrigin = await fetch(mcpUrl, {
        method: 'DELETE',
        headers: { Authorization: firstAuth, 'Mcp-Session-Id': sessionId, Origin: 'http://evil.example' },
      });
      assert.equal(delOrigin.status, 403);

      const delMissingSid = await fetch(mcpUrl, {
        method: 'DELETE',
        headers: { Authorization: firstAuth },
      });
      assert.equal(delMissingSid.status, 400);

      const delOk = await fetch(mcpUrl, {
        method: 'DELETE',
        headers: { Authorization: firstAuth, 'Mcp-Session-Id': sessionId },
      });
      assert.equal(delOk.status, 204);
    } finally {
      conn.stop();
      await runPromise;
      daemon.close();
    }

    // Verify local HTTP server closed cleanly (even with fetch keep-alive connections).
    await assert.rejects(() => fetch(mcpUrl, { method: 'POST', body: '{}' }));
  });

  it('SDK-08: OutboxError dispositions (gone, permanent, retryAfterSec) and ack flow into outbox RPCs', async () => {
    const daemon = new MockStdioDaemon();
    const conn = createStdioConnector(daemon);
    const readyPromise = new Promise<void>((resolve) => {
      conn.onReady(() => resolve());
    });

    conn.onOutbox(async (env) => {
      switch (env.outboxId) {
        case 'ob_gone':
          throw new OutboxError('message recalled', { disposition: 'gone' });
        case 'ob_perm':
          throw new OutboxError('invalid target chat', 'permanent');
        case 'ob_rate':
          throw new OutboxError('rate limited', { disposition: 'retryable', retryAfterSec: 15 });
        case 'ob_plain':
          throw new Error('temporary network blip');
        case 'ob_ok':
          return 'ext_msg_77';
        default:
          return undefined;
      }
    });

    const runPromise = conn.run();
    try {
      await readyPromise;

      const deliveries = [
        { outboxId: 'ob_gone', leaseToken: 'lt_1' },
        { outboxId: 'ob_perm', leaseToken: 'lt_2' },
        { outboxId: 'ob_rate', leaseToken: 'lt_3' },
        { outboxId: 'ob_plain', leaseToken: 'lt_4' },
        { outboxId: 'ob_ok', leaseToken: 'lt_5' },
      ];
      for (const params of deliveries) {
        daemon.send({ jsonrpc: '2.0', method: 'notifications/outbox/deliver', params });
      }

      const nacks = await daemon.waitForCount((f) => f.method === 'outbox/nack', 4);
      const ackFrame = await daemon.waitFor((f) => f.method === 'outbox/ack');

      const byId = new Map(nacks.map((f) => [String(f.params?.outboxId), f.params]));
      assert.deepEqual(byId.get('ob_gone'), {
        outboxId: 'ob_gone',
        leaseToken: 'lt_1',
        disposition: 'gone',
        error: 'message recalled',
      });
      assert.deepEqual(byId.get('ob_perm'), {
        outboxId: 'ob_perm',
        leaseToken: 'lt_2',
        disposition: 'permanent',
        error: 'invalid target chat',
      });
      assert.deepEqual(byId.get('ob_rate'), {
        outboxId: 'ob_rate',
        leaseToken: 'lt_3',
        disposition: 'retryable',
        retryAfterSec: 15,
        error: 'rate limited',
      });
      assert.deepEqual(byId.get('ob_plain'), {
        outboxId: 'ob_plain',
        leaseToken: 'lt_4',
        disposition: 'retryable',
        error: 'temporary network blip',
      });
      assert.deepEqual(ackFrame.params, {
        outboxId: 'ob_ok',
        leaseToken: 'lt_5',
        externalMessageId: 'ext_msg_77',
      });
    } finally {
      conn.stop();
      await runPromise;
      daemon.close();
    }
  });

  it('SDK-08 & SDK-14: handles stream/react/authUpdated/context/media, abortStream/outboxPull/outboxExtend, YCP_TRANSPORT=STDIO, and terminal disconnect', async () => {
    const prevTransport = process.env.YCP_TRANSPORT;
    process.env.YCP_TRANSPORT = '  STDIO ';
    const daemon = new MockStdioDaemon();
    daemon.onRequest('outbox/pull', (params) => ({
      items: [{ outboxId: 'pulled_1', botId: params.botId }],
    }));

    let conn: YcpConnector | undefined;
    let runPromise: Promise<void> | undefined;

    try {
      conn = new YcpConnector({
        name: 'ts-parity-connector',
        version: '2.0.0',
        token: 'ycp_v1_parity.secret',
        capabilities: ['inbox', 'outbox', 'context.read', 'media.fetch'],
        stdioInput: daemon.daemonToConn,
        stdioOutput: daemon.connToDaemon,
      });
      assert.equal(conn.transport, 'stdio');

      const streamEvents: Record<string, unknown>[] = [];
      const reactEvents: Record<string, unknown>[] = [];
      const authEvents: Record<string, unknown>[] = [];
      let shutdownCount = 0;

      let resolveStream: () => void = () => {};
      let resolveReact: () => void = () => {};
      let resolveAuth: () => void = () => {};
      const streamDone = new Promise<void>((r) => {
        resolveStream = r;
      });
      const reactDone = new Promise<void>((r) => {
        resolveReact = r;
      });
      const authDone = new Promise<void>((r) => {
        resolveAuth = r;
      });

      conn
        .onStream((p) => {
          streamEvents.push(p);
          resolveStream();
        })
        .onReact((p) => {
          reactEvents.push(p);
          resolveReact();
        })
        .onAuthUpdated((p) => {
          authEvents.push(p);
          resolveAuth();
        })
        .onContext(async (p) => ({ messages: [{ id: 'm1', thread: p.threadId ?? 'none' }] }))
        .onMedia(async (p) => ({ mimeType: 'image/png', dataBase64: 'AAAA', fetchRef: p.fetchRef }))
        .onShutdown(async () => {
          shutdownCount += 1;
        });

      const activeConn = conn;
      const readyPromise = new Promise<void>((resolve) => {
        activeConn.onReady(() => resolve());
      });
      runPromise = conn.run();
      await readyPromise;

      // Verify initialize handshake metadata & capability normalization
      const initFrame = await daemon.waitFor((f) => f.method === 'initialize');
      const clientInfo = initFrame.params?.clientInfo as Record<string, unknown>;
      assert.equal(clientInfo.pid, process.pid);
      assert.equal(clientInfo.language, 'typescript');
      const caps = initFrame.params?.capabilities as string[];
      assert.equal(caps.includes('resources.context'), true);
      assert.equal(caps.includes('resources.media'), true);
      assert.equal(caps.includes('outbox.stream'), true);
      assert.equal(caps.includes('outbox.react'), true);
      assert.equal(caps.includes('context.read'), false);
      assert.equal(caps.includes('media.fetch'), false);

      // Push daemon notifications
      daemon.send({ jsonrpc: '2.0', method: 'notifications/outbox/stream', params: { streamId: 'st_1', phase: 'start' } });
      daemon.send({ jsonrpc: '2.0', method: 'notifications/outbox/react', params: { emoji: 'Typing', op: 'add' } });
      daemon.send({ jsonrpc: '2.0', method: 'notifications/auth/updated', params: { event: 'authorized', userOpenId: 'ou_1' } });
      await Promise.all([streamDone, reactDone, authDone]);

      assert.deepEqual(streamEvents, [{ streamId: 'st_1', phase: 'start' }]);
      assert.deepEqual(reactEvents, [{ emoji: 'Typing', op: 'add' }]);
      assert.deepEqual(authEvents, [{ event: 'authorized', userOpenId: 'ou_1' }]);

      // Daemon -> Connector RPC requests (including params: null tolerance)
      daemon.send({ jsonrpc: '2.0', id: 101, method: 'context/read', params: { botId: 'bot_1', threadId: 'th_9' } });
      daemon.send({ jsonrpc: '2.0', id: 102, method: 'context/read', params: null });
      daemon.send({ jsonrpc: '2.0', id: 103, method: 'media/fetch', params: { botId: 'bot_1', fetchRef: 'file_7' } });

      const ctxResp = await daemon.waitFor((f) => f.id === 101);
      const ctxNullResp = await daemon.waitFor((f) => f.id === 102);
      const mediaResp = await daemon.waitFor((f) => f.id === 103);
      assert.deepEqual(ctxResp.result, { messages: [{ id: 'm1', thread: 'th_9' }] });
      assert.deepEqual(ctxNullResp.result, { messages: [{ id: 'm1', thread: 'none' }] });
      assert.deepEqual(mediaResp.result, { mimeType: 'image/png', dataBase64: 'AAAA', fetchRef: 'file_7' });

      // Connector -> Daemon helpers
      const abortRes = await conn.abortStream({
        streamId: 'st_1',
        botId: 'bot_1',
        actor: { id: 'u_owner', name: 'Alice' },
        reason: 'user clicked stop',
      });
      assert.deepEqual(abortRes, { status: 'aborted' });
      const abortFrame = await daemon.waitFor((f) => f.method === 'stream/abort');
      assert.deepEqual(abortFrame.params, {
        streamId: 'st_1',
        botId: 'bot_1',
        actor: { id: 'u_owner', name: 'Alice', role: 'owner' },
        reason: 'user clicked stop',
      });

      const pulled = await conn.outboxPull({ botId: 'bot_1', limit: 10, leaseSec: 45 });
      assert.deepEqual(pulled, { items: [{ outboxId: 'pulled_1', botId: 'bot_1' }] });
      const pullFrame = await daemon.waitFor((f) => f.method === 'outbox/pull');
      assert.deepEqual(pullFrame.params, { botId: 'bot_1', limit: 10, leaseSec: 45 });

      const ext = await conn.outboxExtend('ob_1', 'lt_1', 120);
      assert.deepEqual(ext, { leaseExpiresAt: 1_700_000_090_000 });
      const extFrame = await daemon.waitFor((f) => f.method === 'outbox/extend');
      assert.deepEqual(extFrame.params, { outboxId: 'ob_1', leaseToken: 'lt_1', leaseSec: 120 });

      // Terminal disconnect stops the connector and runs onShutdown hooks.
      daemon.send({ jsonrpc: '2.0', method: 'notifications/disconnect', params: { reason: 'Connector disabled' } });
      await runPromise;
      runPromise = undefined;
      assert.equal(shutdownCount, 1);
    } finally {
      if (prevTransport === undefined) {
        delete process.env.YCP_TRANSPORT;
      } else {
        process.env.YCP_TRANSPORT = prevTransport;
      }
      conn?.stop();
      if (runPromise) await runPromise;
      daemon.close();
    }
  });

  it('SDK-05: WS connect timeout, immediate stop() abort during CONNECTING, and +/-25% jitter', async () => {
    // 1. Deterministic and statistical +/-25% jitter bounds
    assert.equal(jitteredDelay(1000, () => 0), 750);
    assert.equal(jitteredDelay(1000, () => 0.5), 1000);
    assert.equal(jitteredDelay(1000, () => 1), 1250);
    const samples = new Set<number>();
    for (let i = 0; i < 100; i++) {
      const val = jitteredDelay(1000);
      assert.ok(val >= 750 && val <= 1250, `jittered delay ${val} out of [750, 1250]`);
      samples.add(val);
    }
    assert.ok(samples.size > 1, 'jitteredDelay should vary randomly');

    // 2. Connect timeout triggers reconnect against a blackhole TCP server
    const sockets = new Set<Socket>();
    let accepted = 0;
    let resolveSecondAccept: () => void = () => {};
    const secondAccept = new Promise<void>((resolve) => {
      resolveSecondAccept = resolve;
    });
    const blackhole = createNetServer((sock) => {
      sockets.add(sock);
      sock.on('error', () => {});
      sock.on('close', () => sockets.delete(sock));
      accepted += 1;
      if (accepted >= 2) resolveSecondAccept();
    });

    await new Promise<void>((resolve) => blackhole.listen(0, '127.0.0.1', () => resolve()));
    const addr = blackhole.address();
    assert.ok(addr && typeof addr === 'object');
    const wsUrl = `ws://127.0.0.1:${addr.port}/ycp/v1`;

    try {
      const connTimeout = new YcpConnector({
        name: 'ts-ws-timeout-test',
        token: 'ycp_v1_ws.secret',
        transport: 'ws',
        gatewayUrl: wsUrl,
        wsConnectTimeoutMs: 120,
        initialBackoffMs: 40,
      });
      const runTimeoutPromise = connTimeout.run();
      try {
        let raceTimer: ReturnType<typeof setTimeout> | undefined;
        try {
          await Promise.race([
            secondAccept,
            new Promise<never>((_, reject) => {
              raceTimer = setTimeout(
                () => reject(new Error('Expected WS connect timeout to trigger retry')),
                3000,
              );
            }),
          ]);
        } finally {
          if (raceTimer !== undefined) clearTimeout(raceTimer);
        }
        assert.ok(accepted >= 2);
      } finally {
        connTimeout.stop();
        await runTimeoutPromise;
      }
    } finally {
      for (const s of sockets) s.destroy();
      await new Promise<void>((resolve) => blackhole.close(() => resolve()));
    }

    // 3. Immediate stop() during CONNECTING aborts without waiting for 15s connect timeout
    const abortSockets = new Set<Socket>();
    let resolveConnect: () => void = () => {};
    const connectedOnce = new Promise<void>((resolve) => {
      resolveConnect = resolve;
    });
    const blackholeAbort = createNetServer((sock) => {
      abortSockets.add(sock);
      sock.on('error', () => {});
      sock.on('close', () => abortSockets.delete(sock));
      resolveConnect();
    });
    await new Promise<void>((resolve) => blackholeAbort.listen(0, '127.0.0.1', () => resolve()));
    const abortAddr = blackholeAbort.address();
    assert.ok(abortAddr && typeof abortAddr === 'object');
    const abortWsUrl = `ws://127.0.0.1:${abortAddr.port}/ycp/v1`;

    try {
      let shutdownCalled = false;
      const connAbort = new YcpConnector({
        name: 'ts-ws-abort-test',
        token: 'ycp_v1_ws.secret',
        transport: 'ws',
        gatewayUrl: abortWsUrl,
        wsConnectTimeoutMs: 15_000,
      });
      connAbort.onShutdown(() => {
        shutdownCalled = true;
      });

      const runAbortPromise = connAbort.run();
      try {
        let connectTimer: ReturnType<typeof setTimeout> | undefined;
        try {
          await Promise.race([
            connectedOnce,
            new Promise<never>((_, reject) => {
              connectTimer = setTimeout(
                () => reject(new Error('Timed out waiting for WS client TCP connect')),
                3000,
              );
            }),
          ]);
        } finally {
          if (connectTimer !== undefined) clearTimeout(connectTimer);
        }
        const t0 = Date.now();
        connAbort.stop();
        await runAbortPromise;
        const elapsedMs = Date.now() - t0;
        assert.ok(elapsedMs < 1000, `stop() during CONNECTING took ${elapsedMs}ms (expected < 1000ms)`);
        assert.equal(shutdownCalled, true);
      } finally {
        connAbort.stop();
        await runAbortPromise;
      }
    } finally {
      for (const s of abortSockets) s.destroy();
      await new Promise<void>((resolve) => blackholeAbort.close(() => resolve()));
    }
  });

  it('SDK-06: terminal disconnect on switched-to-managed and rotated reasons stops connector', async () => {
    for (const reason of ['Connector switched to managed mode', 'Secret rotated by owner']) {
      const daemon = new MockStdioDaemon();
      let conn: YcpConnector | undefined;
      let runPromise: Promise<void> | undefined;
      let shutdownCount = 0;
      const prevTransport = process.env.YCP_TRANSPORT;
      try {
        process.env.YCP_TRANSPORT = 'stdio';
        let resolveReady: () => void = () => {};
        const ready = new Promise<void>((resolve) => {
          resolveReady = resolve;
        });

        conn = new YcpConnector({
          name: 'ts-terminal-disconnect-test',
          transport: 'stdio',
          stdioInput: daemon.daemonToConn,
          stdioOutput: daemon.connToDaemon,
        });
        conn.onReady(() => resolveReady());
        conn.onShutdown(() => {
          shutdownCount += 1;
        });

        runPromise = conn.run();
        await ready;

        daemon.send({ jsonrpc: '2.0', method: 'notifications/disconnect', params: { reason } });
        await runPromise;
        runPromise = undefined;
        assert.equal(shutdownCount, 1, `Expected terminal disconnect for reason "${reason}"`);
      } finally {
        if (prevTransport === undefined) {
          delete process.env.YCP_TRANSPORT;
        } else {
          process.env.YCP_TRANSPORT = prevTransport;
        }
        conn?.stop();
        if (runPromise) await runPromise;
        daemon.close();
      }
    }
  });
});
