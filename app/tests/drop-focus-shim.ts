// Must load before ../src/transport so `isTauri` and WebView2 drop-path resolution are active.
export interface DropFocusTelemetry {
  focusMainWindowCalls: number;
  dropPathRequests: Array<{ id: string; names: string[] }>;
  rpcCalls: Array<{ hostId: string; method: string; params: Record<string, unknown> }>;
  iframeFocusAttempts: number;
  uploadDelayMs: number;
  dropResolveDelayMs: number;
}

const telemetry: DropFocusTelemetry = {
  focusMainWindowCalls: 0,
  dropPathRequests: [],
  rpcCalls: [],
  iframeFocusAttempts: 0,
  uploadDelayMs: 260,
  dropResolveDelayMs: 25,
};

let nextCbId = 1;
const callbacks = new Map<number, (payload: unknown) => void>();
const eventListeners = new Map<string, Set<number>>();

function emitTauriEvent(event: string, payload: unknown) {
  const ids = eventListeners.get(event);
  if (!ids) return;
  for (const id of [...ids]) {
    callbacks.get(id)?.({ event, id, payload });
  }
}

const tauriInternals = {
  transformCallback(cb: (payload: unknown) => void, once = false): number {
    const id = nextCbId++;
    callbacks.set(id, (arg: unknown) => {
      if (once) callbacks.delete(id);
      cb(arg);
    });
    return id;
  },
  unregisterCallback(id: number) {
    callbacks.delete(id);
  },
  async invoke(cmd: string, args: Record<string, any> = {}): Promise<unknown> {
    if (cmd === 'focus_main_window') {
      telemetry.focusMainWindowCalls += 1;
      await new Promise((r) => setTimeout(r, 10));
      window.focus();
      return null;
    }
    if (cmd === 'plugin:event|listen') {
      const ev = String(args.event ?? '');
      const handler = Number(args.handler);
      if (!eventListeners.has(ev)) eventListeners.set(ev, new Set());
      eventListeners.get(ev)!.add(handler);
      return handler;
    }
    if (cmd === 'plugin:event|unlisten') {
      const ev = String(args.event ?? '');
      eventListeners.get(ev)?.delete(Number(args.eventId));
      return null;
    }
    if (cmd === 'hub_call') {
      const hubCmd = String(args.cmd ?? '');
      const hubArgs = (args.args ?? {}) as Record<string, any>;
      if (hubCmd === 'rpc') {
        const hostId = String(hubArgs.id ?? '');
        const method = String(hubArgs.method ?? '');
        const params = (hubArgs.params ?? {}) as Record<string, unknown>;
        telemetry.rpcCalls.push({ hostId, method, params });
        if (method === 'session.attachFile') {
          await new Promise((r) => setTimeout(r, telemetry.uploadDelayMs));
          const name = String(params.name ?? 'file.bin');
          const sid = String(params.sessionId ?? 's1');
          return { path: `/remote/uploads/${sid}/files/${name}` };
        }
        if (method === 'session.attachAppend') {
          return { ok: true };
        }
        if (method === 'tools.models' || method === 'agents.models') {
          return [
            { id: 'claude-sonnet-4-6', name: 'Claude Sonnet 4.6', efforts: ['low', 'medium', 'high'], defaultEffort: 'medium' },
          ];
        }
        if (method === 'tools.accounts.list' || method === 'agents.accounts.list') {
          return { agents: [], tools: [] };
        }
        if (method === 'session.commands') {
          return [];
        }
        if (method === 'session.subscribe' || method === 'session.events') {
          return { events: [], hasMore: false, oldestSeq: 0, latestSeq: 0, maxSeq: 0 };
        }
        if (method === 'settings.get') {
          return { statusLine: { items: ['model', 'context', 'tokens'], template: '', command: '', useClaude: false } };
        }
        if (method === 'session.send') {
          return { ok: true };
        }
        if (method === 'git.worktrees') {
          return { isRepo: false, worktrees: [] };
        }
        if (method === 'stats.usage') {
          return {
            range: { from: '2026-12-01', to: '2026-12-09' },
            daily: [],
            totals: {},
            byModel: [],
            byProject: [],
            projects: [],
          };
        }
        if (method === 'fs.drives') {
          return ['C:\\', 'D:\\'];
        }
        return {};
      }
      if (hubCmd === 'hosts.list') {
        return { hosts: [] };
      }
      if (hubCmd === 'snippets.list') {
        return [];
      }
      return {};
    }
    return null;
  },
};

const winAny = window as unknown as Record<string, any>;
winAny.__TAURI_INTERNALS__ = tauriInternals;
winAny.__dropFocusTelemetry = telemetry;
winAny.chrome = {
  ...(winAny.chrome ?? {}),
  webview: {
    postMessageWithAdditionalObjects(msg: string, objs: File[]) {
      const parsed = JSON.parse(msg) as { __yiDropPaths?: string };
      const id = parsed.__yiDropPaths ?? '';
      const names = Array.from(objs).map((f) => f.name);
      telemetry.dropPathRequests.push({ id, names });
      setTimeout(() => {
        emitTauriEvent('drop-paths', {
          id,
          entries: names.map((name) => ({ path: `D:\\workspace\\${name}`, isDir: false })),
        });
      }, telemetry.dropResolveDelayMs);
    },
  },
};

window.addEventListener('message', (ev) => {
  if (ev.data && typeof ev.data === 'object' && ev.data.__yiIframeStoleFocus) {
    telemetry.iframeFocusAttempts += 1;
  }
});

export { telemetry };
