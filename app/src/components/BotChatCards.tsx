// Inline Bot chat cards that stay visible outside BotProcessFold:
// 1) ConnectorOfferCard (P0): one-click inline app connection card emitted by `yi_bot.offer_connector`.
// 2) BotMemoryReceiptRow (P1): compact receipt for Bot memory updates & overnight Tidy-Up with 1-click Undo.

import { useEffect, useState } from 'react';
import { getT, useLang } from '../i18n';
import { errorToast, navigate, toast } from '../store';
import type { BotMemoryReceiptEvent, ConnectorOfferEvent } from '../types';
import {
  CONNECTORS_CHANGED_EVENT,
  botCall,
  normSrc,
  requestBotMemoryDrawer,
  requestConnectApp,
  type ConnectorsOverview,
} from '../bots';
import { ConnectorAppIcon } from './ConnectorIcons';
import { Icon } from './Icon';

const t = getT('bots');

function matchConnected(overview: ConnectorsOverview | null, botId: string, app: string, manifestId?: string | null) {
  if (!overview) return null;
  const appLc = app.trim().toLowerCase();
  const manLc = (manifestId ?? '').trim().toLowerCase();
  const manifests = overview.manifests ?? [];
  for (const item of overview.external) {
    if (!item.connector.enabled) continue;
    if (!item.bindings.some((b) => b.botId === botId && b.enabled)) continue;
    const dir = (item.connector.manifestDir ?? '').toLowerCase();
    const cid = item.connector.id.toLowerCase();
    const manifest = manifests.find(
      (m) => (dir && m.dir.toLowerCase() === dir) || m.id.toLowerCase() === cid,
    );
    const hits =
      cid === appLc ||
      (manLc && cid === manLc) ||
      item.connector.name.toLowerCase().includes(appLc) ||
      (manifest &&
        (manifest.id.toLowerCase() === appLc ||
          (manLc && manifest.id.toLowerCase() === manLc) ||
          (manifest.group ?? '').toLowerCase() === appLc ||
          manifest.name.toLowerCase().includes(appLc)));
    if (hits) return item;
  }
  return null;
}

export function ConnectorOfferCard({ ev, hostId }: { ev: ConnectorOfferEvent; hostId?: string }) {
  useLang();
  const src = normSrc(hostId);
  const [overview, setOverview] = useState<ConnectorsOverview | null>(null);
  const [dismissed, setDismissed] = useState(false);

  useEffect(() => {
    let alive = true;
    const load = () => {
      botCall<ConnectorsOverview>('connectors.list', {}, src)
        .then((res) => {
          if (alive) setOverview(res);
        })
        .catch(() => {});
    };
    load();
    const onChanged = (e: Event) => {
      const detail = (e as CustomEvent<{ hostId?: string }>).detail;
      if (!detail?.hostId || normSrc(detail.hostId) === src) load();
    };
    window.addEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    return () => {
      alive = false;
      window.removeEventListener(CONNECTORS_CHANGED_EVENT, onChanged);
    };
  }, [src]);

  if (dismissed) return null;

  const connected = matchConnected(overview, ev.botId, ev.app, ev.manifestId);
  const manifests = overview?.manifests ?? [];
  const needle = (ev.manifestId || ev.app).toLowerCase();
  const matchedManifest = manifests.find(
    (m) =>
      m.id.toLowerCase() === needle ||
      (m.group ?? '').toLowerCase() === ev.app.toLowerCase() ||
      m.id.toLowerCase() === ev.app.toLowerCase(),
  );
  const displayName =
    ev.title?.trim() ||
    (ev.app.toLowerCase().includes('feishu')
      ? t('appGroupFeishuName')
      : matchedManifest?.groupName || matchedManifest?.name || ev.app);
  const targetGroup = matchedManifest?.group || ev.manifestId || ev.app;

  return (
    <div className={`bot-offer-card${connected ? ' is-connected' : ''}`}>
      <div className="bot-offer-icon">
        <ConnectorAppIcon
          iconKey={matchedManifest?.group || matchedManifest?.id || ev.app}
          iconData={matchedManifest?.iconData}
          size="md"
        />
      </div>
      <div className="bot-offer-body">
        <div className="bot-offer-head">
          <strong className="bot-offer-title">{displayName}</strong>
          {connected ? (
            <span className="pill bot-offer-badge-ok">
              <Icon name="check" size={11} />
              <span>{t('offerConnectedBadge')}</span>
            </span>
          ) : (
            <span className="pill bot-offer-badge-ai">{t('offerRecommendedBadge')}</span>
          )}
        </div>
        <div className="bot-offer-desc">
          {connected
            ? t('offerConnectedDesc', { name: connected.connector.name })
            : ev.reason?.trim() || t('offerDefaultReason', { app: displayName })}
        </div>
      </div>
      <div className="bot-offer-acts">
        {connected ? (
          <button
            type="button"
            className="btn small ghost"
            onClick={() => navigate({ kind: 'connectors', src })}
          >
            {t('manage')}
          </button>
        ) : (
          <>
            <button
              type="button"
              className="btn small ghost"
              onClick={() => setDismissed(true)}
            >
              {t('offerDismiss')}
            </button>
            <button
              type="button"
              className="btn small primary"
              onClick={() => requestConnectApp(src, ev.botId, targetGroup)}
            >
              {t('offerConnectBtn', { app: displayName })}
            </button>
          </>
        )}
      </div>
    </div>
  );
}

export function BotMemoryReceiptRow({ ev, hostId }: { ev: BotMemoryReceiptEvent; hostId?: string }) {
  useLang();
  const src = normSrc(hostId);
  const [undone, setUndone] = useState(false);
  const [busy, setBusy] = useState(false);

  const onUndo = async () => {
    if (!ev.undoId || busy || undone) return;
    setBusy(true);
    try {
      await botCall('bots.memoryUndo', { id: ev.botId, undoId: ev.undoId }, src);
      setUndone(true);
      toast(t('botMemUndone'), 'info');
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const isTidy = ev.action === 'tidy_up';
  return (
    <div className={`bot-mem-receipt${isTidy ? ' is-tidy' : ''}`}>
      <Icon name={isTidy ? 'history' : 'book'} size={13} />
      <span className="bot-mem-receipt-text">
        {ev.summary}
        {undone && <span className="muted"> · {t('botMemUndoneTag')}</span>}
      </span>
      <span className="bot-mem-receipt-acts">
        <button
          type="button"
          className="link-btn small"
          onClick={() => requestBotMemoryDrawer(src, ev.botId, isTidy ? 'history' : 'memory')}
        >
          {t('botMemView')}
        </button>
        {ev.undoId && !undone && (
          <button
            type="button"
            className="link-btn small"
            disabled={busy}
            onClick={() => void onUndo()}
          >
            {t('botMemUndo')}
          </button>
        )}
      </span>
    </div>
  );
}
