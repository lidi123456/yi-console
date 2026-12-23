// Channel between the frontend and ClientHub: invoke/events in Tauri, yi-web's WebSocket in the browser.
import { getT } from './i18n';
import { makeRpcError } from './rpcError';

const t = getT('transport');

type Listener = (ev: any) => void;

const listeners = new Set<Listener>();

export const isTauri = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

export function onHubEvent(fn: Listener): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

function dispatch(ev: any) {
  for (const l of listeners) {
    try {
      l(ev);
    } catch (e) {
      console.error(e);
    }
  }
}

// ---------- Tauri ----------

let tauriReady: Promise<void> | null = null;

async function initTauri() {
  const { listen } = await import('@tauri-apps/api/event');
  await Promise.all([
    listen('hub-event', (e) => dispatch(e.payload)),
    listen<unknown[]>('hub-events', (e) => {
      if (!Array.isArray(e.payload)) return;
      for (const ev of e.payload) dispatch(ev);
    }),
  ]);
}

// ---------- Web ----------

let ws: WebSocket | null = null;
let wsReady: Promise<void> | null = null;
let nextId = 1;
const pending = new Map<number, { res: (v: any) => void; rej: (e: Error) => void; sock: WebSocket }>();
let webStatus: 'connecting' | 'open' | 'closed' = 'connecting';

function webToken(): string {
  const params = new URLSearchParams(location.search);
  const q = params.get('token');
  try {
    if (q) {
      sessionStorage.setItem('yi-console-token', q);
      // Strip `?token=` from the address bar so history and Referer headers never leak the secret
      params.delete('token');
      const nextSearch = params.toString();
      const cleanUrl = `${location.pathname}${nextSearch ? `?${nextSearch}` : ''}${location.hash}`;
      history.replaceState(history.state, '', cleanUrl);
    }
    return q || sessionStorage.getItem('yi-console-token') || '';
  } catch {
    return q || '';
  }
}

function connectWeb(): Promise<void> {
  if (wsReady && ws && ws.readyState <= WebSocket.OPEN) return wsReady;
  wsReady = new Promise((resolve, reject) => {
    const proto = location.protocol === 'https:' ? 'wss' : 'ws';
    const sock = new WebSocket(`${proto}://${location.host}/ws?token=${encodeURIComponent(webToken())}`);
    ws = sock;
    webStatus = 'connecting';
    sock.onopen = () => {
      if (ws !== sock) {
        reject(new Error(t('connectionClosed')));
        try {
          sock.close();
        } catch {
          // ignore close errors on superseded socket
        }
        return;
      }
      webStatus = 'open';
      dispatch({ type: 'transport', status: 'open' });
      resolve();
    };
    sock.onerror = () => {
      if (ws !== sock) return;
      reject(new Error(t('cannotConnectToYiConsole')));
    };
    sock.onclose = () => {
      const err = new Error(t('connectionClosed'));
      const dropped: { res: (v: any) => void; rej: (e: Error) => void; sock: WebSocket }[] = [];
      for (const [id, p] of pending) {
        if (p.sock === sock) {
          pending.delete(id);
          dropped.push(p);
        }
      }
      for (const p of dropped) p.rej(err);
      reject(err);
      if (ws !== sock) return;
      webStatus = 'closed';
      wsReady = null;
      dispatch({ type: 'transport', status: 'closed' });
      // Reconnect automatically when the page server restarts
      setTimeout(() => connectWeb().catch(() => {}), 2000);
    };
    sock.onmessage = (m) => {
      if (ws !== sock) return;
      const d = JSON.parse(m.data);
      if (d.event) return dispatch(d.event);
      const p = pending.get(d.id);
      if (!p || p.sock !== sock) return;
      pending.delete(d.id);
      if (d.error)
        p.rej(
          makeRpcError(
            d.error,
            typeof d.errorCode === 'number' ? d.errorCode : undefined,
            d.errorDetail && typeof d.errorDetail === 'object' ? d.errorDetail : undefined,
          ),
        );
      else p.res(d.result);
    };
  });
  return wsReady;
}

export function transportStatus() {
  return isTauri ? 'open' : webStatus;
}

export async function hubCall<T = any>(cmd: string, args: Record<string, unknown> = {}): Promise<T> {
  if (isTauri) {
    if (!tauriReady) tauriReady = initTauri();
    await tauriReady;
    const { invoke } = await import('@tauri-apps/api/core');
    try {
      return await invoke<T>('hub_call', { cmd, args });
    } catch (e) {
      throw makeRpcError(e);
    }
  }
  await connectWeb();
  return new Promise<T>((res, rej) => {
    const sock = ws;
    if (!sock || sock.readyState !== WebSocket.OPEN) {
      rej(new Error(t('connectionClosed')));
      return;
    }
    const id = nextId++;
    pending.set(id, { res, rej, sock });
    try {
      sock.send(JSON.stringify({ id, cmd, args }));
    } catch (e) {
      pending.delete(id);
      rej(e instanceof Error ? e : new Error(String(e)));
    }
  });
}

/** Call a method on a remote yi-agentd */
export function rpc<T = any>(hostId: string, method: string, params: Record<string, unknown> = {}): Promise<T> {
  return hubCall<T>('rpc', { hostId, method, params });
}

export async function initTransport() {
  if (isTauri) {
    if (!tauriReady) tauriReady = initTauri();
    await tauriReady;
  } else {
    await connectWeb();
  }
}
