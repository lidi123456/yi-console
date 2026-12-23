import { requestChatScrollToBottom } from '../chatScrollState';
import { focusDesktopWindow } from '../composerFocus';
import { isTauri } from '../transport';
import { getAndroidBridge } from '../androidBridge';
import { skey } from './state';
import { resolveChildSession, type NotifyTarget } from './panelBridge';
import { navigate } from './navigation';

let notifyAllowed: boolean | null = null;

/** Query (and request if needed) the system notification permission; returns granted / denied / unsupported */
export async function notifyPermission(ask: boolean): Promise<'granted' | 'denied' | 'default' | 'unsupported'> {
  try {
    if (isTauri) {
      const n = await import('@tauri-apps/plugin-notification');
      let ok = await n.isPermissionGranted();
      if (!ok && ask) ok = (await n.requestPermission()) === 'granted';
      notifyAllowed = ok;
      return ok ? 'granted' : ask ? 'denied' : 'default';
    }
    if (!('Notification' in window)) return 'unsupported';
    if (Notification.permission === 'default' && ask) await Notification.requestPermission();
    return Notification.permission;
  } catch {
    return 'unsupported';
  }
}

async function focusWindow() {
  if (isTauri) {
    await focusDesktopWindow();
  } else window.focus();
}

export function openSessionTarget(t: NotifyTarget) {
  requestChatScrollToBottom(skey(t.hostId, t.sessionId));
  const resolved = resolveChildSession(t.hostId, t.sessionId, { parentId: t.parentId, sideChat: t.sideChat });
  resolved.openPanel?.();
  navigate(resolved.view);
}

function openTarget(t: NotifyTarget) {
  focusWindow().catch(() => {});
  openSessionTarget(t);
}

if (typeof window !== 'undefined') {
  (window as unknown as { __yiOpenTarget?: (target: NotifyTarget) => void }).__yiOpenTarget = (target) => {
    if (target?.hostId && target?.sessionId) openSessionTarget(target);
  };
}

export function consumePendingAndroidNav() {
  const raw = getAndroidBridge()?.takePendingNav?.();
  if (!raw) return;
  try {
    const target = JSON.parse(raw) as Partial<NotifyTarget>;
    if (target?.hostId && target?.sessionId) {
      openSessionTarget({
        hostId: target.hostId,
        sessionId: target.sessionId,
        ...(typeof target.parentId === 'string' && target.parentId ? { parentId: target.parentId } : {}),
        ...(typeof target.sideChat === 'boolean' ? { sideChat: target.sideChat } : {}),
      });
    }
  } catch {
    /* ignore malformed nav payload */
  }
}

/** On desktop, clicks are only reported if an onAction listener exists when the notification is sent, so register before the first one */
let actionListener: Promise<unknown> | null = null;
function listenNotifyClick(n: typeof import('@tauri-apps/plugin-notification')) {
  actionListener ??= n
    .onAction((e) => {
      const x = e.notification?.extra as Partial<NotifyTarget> | undefined;
      if (x?.hostId && x.sessionId) {
        openTarget({
          hostId: x.hostId,
          sessionId: x.sessionId,
          ...(typeof x.parentId === 'string' && x.parentId ? { parentId: x.parentId } : {}),
          ...(typeof x.sideChat === 'boolean' ? { sideChat: x.sideChat } : {}),
        });
      }
    })
    .catch(() => null);
  return actionListener;
}

export async function systemNotify(title: string, body: string, target?: NotifyTarget, tag?: string) {
  try {
    if (isTauri) {
      const n = await import('@tauri-apps/plugin-notification');
      if (notifyAllowed === null) {
        notifyAllowed = await n.isPermissionGranted();
        if (!notifyAllowed) notifyAllowed = (await n.requestPermission()) === 'granted';
      }
      if (!notifyAllowed) return;
      await listenNotifyClick(n);
      // Never pass `tag` to `@tauri-apps/plugin-notification`: its Options schema rejects string `tag`.
      n.sendNotification({ title, body, extra: target });
    } else if ('Notification' in window) {
      if (Notification.permission === 'default') await Notification.requestPermission();
      if (Notification.permission !== 'granted') return;
      const note = new Notification(title, tag ? { body, tag } : { body });
      if (target)
        note.onclick = () => {
          note.close();
          openTarget(target);
        };
    }
  } catch {
    /* ignore when notifications are unavailable */
  }
}
