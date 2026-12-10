import QRCode from 'qrcode';
import { useEffect, useMemo, useRef, useState } from 'react';
import { readClipboard, writeClipboard } from '../../clipboard';
import { getT, trErr, useLang } from '../../i18n';
import {
  errorToast,
  getState,
  openSettings,
  refreshHosts,
  replaceView,
  toast,
  triggerHostUpgrade,
  useStore,
  type HostEntry,
} from '../../store';
import { hubCall, rpc } from '../../transport';
import type { ErrorDetail, HostConfig, SshTarget } from '../../types';
import { Icon } from '../Icon';
import { askConfirm, askText } from '../Overlay';
import { canScanQr, QrScanner } from '../QrScanner';
import { DirtySaveBar, Segmented, SettingPageHeader, SettingRow, SettingSection, StatusPill, Switch } from './primitives';

const tx = getT('hostsView');
const ts = getT('settingsSpace');
const tv = getT('settingsView');
const KEY_PLACEHOLDER = '-----BEGIN OPENSSH PRIVATE KEY-----';

const isAndroid = /Android/i.test(navigator.userAgent);

const emptySsh = (): SshTarget => ({
  host: '',
  port: 22,
  user: '',
  auth: 'agent',
  keyPath: '',
  keyText: '',
  passphrase: '',
  password: '',
  jumpHostId: '',
});

function newHost(kind: 'ssh' | 'relay'): HostConfig {
  return {
    id: '',
    name: '',
    kind,
    ssh: kind === 'ssh' ? emptySsh() : null,
    pairing: kind === 'relay' ? '' : null,
    autoConnect: true,
    installService: true,
    relayShare: true,
  };
}

interface RelayInfo {
  configured: boolean;
  enabled?: boolean;
  online?: boolean;
  url?: string;
  fp?: string;
  deviceId?: string;
  name?: string;
  error?: string;
  errorDetail?: ErrorDetail | null;
  clients?: number;
}

interface LinkInfo {
  kind: 'pair' | 'relay';
  name?: string;
  url: string;
  pinned: boolean;
  hasInvite?: boolean;
}

interface PairedClient {
  id: string;
  name: string;
  createdAt: number;
  lastSeen: number;
  online: boolean;
}

const hostOf = (url = '') => url.replace(/^wss?:\/\//, '');

async function copy(text: string, what: string) {
  if (await writeClipboard(text)) toast(tx('copied', { what }));
  else errorToast(tx('copyFailedSelectTheText'));
}

function ago(t: number) {
  if (!t) return tx('never');
  const s = Math.max(0, Date.now() / 1000 - t);
  if (s < 60) return tx('justNow');
  if (s < 3600) return tx('minAgo', { v: Math.floor(s / 60) });
  if (s < 86400) return tx('hAgo', { v: Math.floor(s / 3600) });
  return tx('dAgo', { v: Math.floor(s / 86400) });
}

function statusMeta(h: HostEntry): { tone: 'ok' | 'warn' | 'err' | 'muted'; text: string } {
  const s = h.status.status;
  if (s === 'connected') return { tone: 'ok', text: tx('connected') };
  if (s === 'connecting') return { tone: 'warn', text: tx('connecting') };
  if (s === 'error') return { tone: 'err', text: tx('connectionFailed') };
  return { tone: 'muted', text: tx('notConnected') };
}

function HostKeyBanner({ h, onDone }: { h: HostEntry; onDone: () => void }) {
  const code = h.status.code;
  const fp = (h.status.error ?? '').replace(/^HOSTKEY_[A-Z]+:/, '');
  const changed = code === 'HOSTKEY_CHANGED';
  const jump = Boolean(h.status.errorDetail?.params?.jump);
  const trust = async () => {
    try {
      await hubCall('hosts.trustKey', { id: h.config.id, fingerprint: fp, ...(jump ? { jump: true } : {}) });
      await hubCall('hosts.connect', { id: h.config.id });
      onDone();
    } catch (e) {
      errorToast(e);
      refreshHosts();
    }
  };
  const title = changed
    ? jump
      ? tx('jumpHostKeyChanged')
      : tx('hostKeyChanged')
    : jump
      ? tx('firstConnectionConfirmJumpHost')
      : tx('firstConnectionConfirmTheHost');
  return (
    <div className={`ss-banner ${changed ? 'err' : 'warn'}`}>
      <Icon name="key" size={15} />
      <div className="grow min0">
        <div style={{ fontWeight: 600 }}>{title}</div>
        <div className="mono small" style={{ wordBreak: 'break-all' }}>
          {fp}
        </div>
        <div className="small" style={{ opacity: 0.9 }}>
          {changed ? tx('theServerMayHaveBeen') : tx('compareWithTheOutputOf')}
        </div>
      </div>
      {!changed && (
        <button type="button" className="btn primary small" onClick={trust}>
          {tx('trustAndConnect')}
        </button>
      )}
    </div>
  );
}

/** Local host inbound remote access: connect relay -> QR code pairing -> paired devices */
function LocalRelaySection({ hostId }: { hostId: string }) {
  const [info, setInfo] = useState<RelayInfo | null>(null);
  const [known, setKnown] = useState<{ hostId: string; name: string; url: string }[]>([]);
  const [link, setLink] = useState('');
  const [linkInfo, setLinkInfo] = useState<LinkInfo | string | null>(null);
  const [manual, setManual] = useState(false);
  const [changing, setChanging] = useState(false);
  const [url, setUrl] = useState('');
  const [invite, setInvite] = useState('');
  const [fp, setFp] = useState('');
  const [busy, setBusy] = useState(false);
  const [offer, setOffer] = useState<{ uri: string; qr: string; expiresAt: number } | null>(null);
  const [now, setNow] = useState(Date.now() / 1000);
  const [clients, setClients] = useState<PairedClient[]>([]);

  const load = () =>
    rpc<RelayInfo>(hostId, 'relay.pairing', {})
      .then((r) => {
        setInfo(r);
        if (r.url) setUrl(r.url);
        setFp(r.fp ?? '');
        return r;
      })
      .catch(() => setInfo(null));

  const loadClients = () =>
    rpc<PairedClient[]>(hostId, 'relay.clients', {})
      .then((list) => {
        setClients((old) => {
          const added = list.find((c) => !old.some((o) => o.id === c.id && o.createdAt === c.createdAt));
          if (offer && added) {
            toast(tx('paired', { v: added?.name ?? '' }));
            setOffer(null);
          }
          return list;
        });
      })
      .catch(() => {});

  useEffect(() => {
    load();
    loadClients();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId]);

  const relayHosts = useStore((s) => s.hosts.filter((h) => h.config.kind === 'relay').map((h) => h.config.id).join(','));
  useEffect(() => {
    hubCall<{ hostId: string; name: string; url: string }[]>('relay.known').then(setKnown).catch(() => {});
  }, [relayHosts]);

  const active = !!(info?.configured && info.enabled);

  useEffect(() => {
    if (!active || info?.online || info?.error) return;
    const id = setTimeout(load, 2000);
    return () => clearTimeout(id);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [active, info]);

  useEffect(() => {
    if (!offer) return;
    const t1 = setInterval(() => setNow(Date.now() / 1000), 1000);
    const t2 = setInterval(loadClients, 3000);
    return () => {
      clearInterval(t1);
      clearInterval(t2);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [offer]);

  useEffect(() => {
    const l = link.trim();
    if (!l) return setLinkInfo(null);
    hubCall<LinkInfo>('relay.parseLink', { uri: l })
      .then(setLinkInfo)
      .catch((e) => setLinkInfo(String(e?.message ?? e)));
  }, [link]);

  const run = async (p: Promise<unknown>, ok: string) => {
    setBusy(true);
    try {
      await p;
      toast(ok);
      setLink('');
      setInvite('');
      setChanging(false);
      setManual(false);
      setTimeout(load, 800);
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const configure = (params: object, ok = tx('relayIsOnConnecting')) =>
    run(rpc(hostId, 'relay.configure', { url, fp, enabled: true, ...params }), ok);

  const startPair = async () => {
    setBusy(true);
    try {
      const r = await rpc<{ uri: string; expiresAt: number }>(hostId, 'relay.pairStart', {});
      const qr = await QRCode.toDataURL(r.uri, { margin: 1, width: 240 });
      setNow(Date.now() / 1000);
      setOffer({ uri: r.uri, qr, expiresAt: r.expiresAt });
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  const revoke = async (c: PairedClient) => {
    if (
      !(await askConfirm({
        title: tx('remove', { name: c.name }),
        message: tx('itIsDisconnectedRightAway'),
        okText: tx('remove2'),
        danger: true,
      }))
    )
      return;
    try {
      setClients(await rpc<PairedClient[]>(hostId, 'relay.revoke', { id: c.id }));
      toast(tx('removed', { name: c.name }));
    } catch (e) {
      errorToast(e);
    }
  };

  const rename = async (c: PairedClient) => {
    const name = await askText({ title: tx('renameDevice'), value: c.name, okText: tx('save') });
    if (!name || name === c.name) return;
    try {
      setClients(await rpc<PairedClient[]>(hostId, 'relay.renameClient', { id: c.id, name }));
    } catch (e) {
      errorToast(e);
    }
  };

  const shareRelay = async () => {
    setBusy(true);
    try {
      const r = await rpc<{ link: string }>(hostId, 'relay.invite', {});
      await copy(r.link, tx('relayAccessLinkValidFor'));
    } catch (e) {
      errorToast(e);
    } finally {
      setBusy(false);
    }
  };

  if (!info) return null;
  const setupMode = !active || changing;
  const left = offer ? Math.max(0, Math.floor(offer.expiresAt - now)) : 0;
  const expired = !!offer && left <= 0;

  return (
    <SettingSection title={ts('sectionRemoteAccess')} icon="cloud" first>
      <SettingRow
        title={tx('letOtherDevicesConnectTo')}
        desc={
          active && !changing
            ? `${hostOf(info.url)}${info.online ? tx('connected2') : !info.error ? tx('connecting2') : ''}`
            : tx('whenAPhoneOrAnother')
        }
      >
        {active && (
          <StatusPill tone={info.online ? 'ok' : info.error ? 'err' : 'muted'} dot>
            {info.online ? tx('reachable') : info.error ? tx('relayConnectionFailed') : tx('connectingToRelay')}
          </StatusPill>
        )}
        {active && !changing ? (
          <>
            <button type="button" className="btn small" onClick={() => setChanging(true)}>
              {info.error ? tx('useAnotherAccessLink') : tx('changeRelay')}
            </button>
            <Switch
              checked={active}
              disabled={busy}
              onChange={(on) => {
                if (!on)
                  void run(
                    rpc(hostId, 'relay.configure', { url: info.url, enabled: false }),
                    tx('turnedOffOtherDevicesCannot'),
                  );
              }}
            />
          </>
        ) : null}
      </SettingRow>

      {(info.error || info.errorDetail) && !changing && (
        <div style={{ padding: '0 16px 10px' }}>
          <div className="error-text small">{trErr(info.error ?? '', info.errorDetail)}</div>
        </div>
      )}

      {setupMode && (
        <div className="ss-row stack">
          {known.length > 0 && (
            <>
              <div className="muted small">{tx('thisAppAlreadyUsesA')}</div>
              <div className="row wrap">
                {known.map((k) => (
                  <button
                    key={k.hostId}
                    type="button"
                    className="btn primary small"
                    disabled={busy}
                    onClick={() => void run(hubCall('relay.reuse', { hostId, fromHostId: k.hostId }), tx('relayIsOnConnecting'))}
                  >
                    {tx('use')} {hostOf(k.url)}{' '}
                    <span className="small" style={{ opacity: 0.7 }}>
                      {tx('via', { name: k.name })}
                    </span>
                  </button>
                ))}
              </div>
            </>
          )}
          <div className="muted small">
            {known.length > 0 ? tx('orPasteA') : tx('pasteA')}
            <b>{tx('relayAccessLink')}</b>
            {tx('theRelayOperatorGeneratesIt')}
          </div>
          <div className="row">
            <input
              className="ss-inp grow"
              value={link}
              onChange={(e) => setLink(e.target.value)}
              placeholder="yiconsole://relay?…"
            />
            <button type="button" className="btn small" onClick={async () => setLink(await readClipboard())}>
              <Icon name="copy" size={14} /> {tx('paste')}
            </button>
          </div>
          {typeof linkInfo === 'string' && <div className="error-text small">{linkInfo}</div>}
          {linkInfo && typeof linkInfo === 'object' && (
            <>
              <div className="row">
                <span className="small grow">
                  {tx('relay')} <b>{hostOf(linkInfo.url)}</b>
                  {linkInfo.kind === 'pair' && <span className="muted">{tx('fromSPairingLink', { name: linkInfo.name ?? '' })}</span>}
                </span>
                <button type="button" className="btn primary small" disabled={busy} onClick={() => void configure({ link: link.trim() })}>
                  {tx('turnOn')}
                </button>
              </div>
              {!linkInfo.hasInvite && <div className="attn-text small">{tx('thisLinkHasNoInvite')}</div>}
            </>
          )}
          <div className="row">
            <button type="button" className="link-btn small" onClick={() => setManual(!manual)}>
              {manual ? tx('hideManualEntry') : tx('noLinkEnterTheRelay')}
            </button>
            <span className="grow" />
            {changing && (
              <button type="button" className="btn small" onClick={() => setChanging(false)}>
                {tx('cancel')}
              </button>
            )}
          </div>
          {manual && (
            <div className="form">
              <input className="ss-inp" value={url} onChange={(e) => setUrl(e.target.value)} placeholder={tx('relayAddressEGWss')} />
              <input className="ss-inp" value={invite} onChange={(e) => setInvite(e.target.value)} placeholder={tx('inviteCodeFromYiRelay')} />
              <input className="ss-inp" value={fp} onChange={(e) => setFp(e.target.value)} placeholder={tx('certificateFingerprintForASelf')} />
              <div className="row">
                <button type="button" className="btn primary small" disabled={!url || busy} onClick={() => void configure({ invite })}>
                  {tx('turnOn')}
                </button>
              </div>
            </div>
          )}
        </div>
      )}

      {active && !changing && (
        <>
          {!offer ? (
            <SettingRow title={tx('addThisComputerOnAnother')} desc={tx('generateAOneTimePairing')}>
              <button type="button" className="btn primary small" disabled={busy} onClick={() => void startPair()}>
                <Icon name="qr" size={14} /> {tx('generatePairingQrCode')}
              </button>
            </SettingRow>
          ) : (
            <div className="ss-qr-wrap">
              {!expired && <img className="ss-qr-img" src={offer.qr} alt={tx('pairingQrCode')} width={144} height={144} />}
              <div className="grow min0 small" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                {expired ? (
                  <div className="attn-text">{tx('theQrCodeHasExpired')}</div>
                ) : (
                  <>
                    <div>
                      <b>{tx('phone')}</b>
                      {tx('openYiConsoleHostsPair')}
                    </div>
                    <div>
                      <b>{tx('anotherComputer')}</b>
                      {tx('copyThePairingLinkSend')}
                    </div>
                    <div className="muted">
                      {tx('expiresInSingleUse', { v: Math.floor(left / 60), v2: String(left % 60).padStart(2, '0') })}
                    </div>
                  </>
                )}
                <div className="row wrap">
                  {!expired && (
                    <button type="button" className="btn primary small" onClick={() => void copy(offer.uri, tx('pairingLink'))}>
                      <Icon name="copy" size={14} /> {tx('copyPairingLink')}
                    </button>
                  )}
                  <button type="button" className="btn small" disabled={busy} onClick={() => void startPair()}>
                    <Icon name="refresh" size={14} /> {tx('regenerate')}
                  </button>
                  <button type="button" className="btn small" onClick={() => setOffer(null)}>
                    {tx('done')}
                  </button>
                </div>
                {!info.online && <div className="attn-text">{tx('theRelayIsNotConnected')}</div>}
              </div>
            </div>
          )}

          {clients.length === 0 ? (
            <SettingRow title={tx('pairedDevices')} desc={tx('noneYet')} />
          ) : (
            clients.map((c) => (
              <SettingRow
                key={c.id}
                title={
                  <>
                    <span className={`ss-dot ${c.online ? 'ss-dot-ok' : ''}`} />
                    <span>{c.name}</span>
                  </>
                }
                desc={c.online ? tx('online') : tx('last', { v: ago(c.lastSeen) })}
              >
                <button type="button" className="link-btn small" onClick={() => void rename(c)}>
                  {tx('rename')}
                </button>
                <button type="button" className="link-btn small error-text" onClick={() => void revoke(c)}>
                  {tx('remove2')}
                </button>
              </SettingRow>
            ))
          )}

          <div className="ss-card-foot">
            <span className="grow mono">{tx('deviceId', { deviceId: info.deviceId ?? '' })}</span>
            <button type="button" className="btn small" disabled={busy || !info.online} onClick={() => void shareRelay()}>
              {tx('createARelayAccessLink')}
            </button>
            <button
              type="button"
              className="btn small danger-ghost"
              disabled={busy}
              onClick={async () =>
                (await askConfirm({
                  title: tx('resetAllPairings'),
                  message: tx('allPairedPhonesAndComputers'),
                  okText: tx('reset'),
                  danger: true,
                })) && void run(rpc(hostId, 'relay.reset', {}).then(loadClients), tx('resetAllPreviousPairingsNo'))
              }
            >
              {tx('resetAllPairings2')}
            </button>
          </div>
        </>
      )}
    </SettingSection>
  );
}

/** In-place editable form for both adding a new SSH/Relay host and editing an existing SSH/Relay host */
function HostConfigEditor({
  initial,
  hosts,
  isNew,
  connected,
  onSaved,
  onCancel,
  onInstallService,
}: {
  initial: HostConfig;
  hosts: HostEntry[];
  isNew: boolean;
  connected: boolean;
  onSaved: (h: HostConfig) => void;
  onCancel?: () => void;
  onInstallService?: () => void;
}) {
  const [, lang] = useLang();
  const [h, setH] = useState<HostConfig>(initial);
  const [scanning, setScanning] = useState(false);
  const [imports, setImports] = useState<
    { alias: string; host: string; port: number; user: string; identityFile: string; proxyJump: string }[] | null
  >(null);
  const [pairInfo, setPairInfo] = useState<LinkInfo | string | null>(null);
  const [saving, setSaving] = useState(false);

  const initialSig = useMemo(() => JSON.stringify(initial), [initial]);
  const lastInitialSig = useRef(initialSig);
  useEffect(() => {
    if (isNew || initialSig === lastInitialSig.current) return;
    lastInitialSig.current = initialSig;
    setH(initial);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [initialSig, isNew]);

  const ssh = h.ssh ?? emptySsh();
  const setSsh = (p: Partial<SshTarget>) => setH((cur) => ({ ...cur, ssh: { ...(cur.ssh ?? emptySsh()), ...p } }));
  const isNewRelay = h.kind === 'relay' && !h.id;

  useEffect(() => {
    if (!isNewRelay) return;
    readClipboard().then((c) => {
      if (c.startsWith('yiconsole://pair?')) {
        setH((x) => (x.pairing ? x : { ...x, pairing: c }));
        toast(tx('pairingLinkReadFromThe'));
      }
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isNewRelay]);

  const pairing = h.kind === 'relay' ? (h.pairing ?? '') : '';
  useEffect(() => {
    const l = pairing.trim();
    if (!l || l === '********') return setPairInfo(null);
    hubCall<LinkInfo>('relay.parseLink', { uri: l })
      .then((r) => setPairInfo(r.kind === 'pair' ? r : tx('thisIsARelayAccess')))
      .catch((e) => setPairInfo(String(e?.message ?? e)));
  }, [pairing, lang]);

  const dirty = useMemo(() => isNew || JSON.stringify(h) !== initialSig, [h, initialSig, isNew]);

  const save = async () => {
    setSaving(true);
    try {
      const saved = await hubCall<HostConfig>('hosts.save', { host: h });
      if (!isNew) {
        lastInitialSig.current = JSON.stringify(saved);
        setH(saved);
      }
      await refreshHosts();
      onSaved(saved);
    } catch (e) {
      errorToast(e);
    } finally {
      setSaving(false);
    }
  };

  const importCfg = async () => {
    try {
      setImports(await hubCall('hosts.importSshConfig'));
    } catch (e) {
      errorToast(e);
    }
  };

  return (
    <>
      {scanning && (
        <QrScanner
          onClose={() => setScanning(false)}
          onResult={(c) => {
            setScanning(false);
            setH((x) => ({ ...x, pairing: c.trim() }));
          }}
        />
      )}

      <SettingSection
        title={isNew ? (h.kind === 'ssh' ? tx('addSshHost') : tx('pairADeviceConnectTo')) : h.kind === 'ssh' ? ts('sectionSshConn') : ts('sectionRelayConn')}
        first={isNew}
        right={
          h.kind === 'ssh' && isNew ? (
            <button type="button" className="btn small" onClick={() => void importCfg()}>
              {tx('importFromSshConfig')}
            </button>
          ) : undefined
        }
      >
        {isNewRelay && (
          <div className="ss-row stack">
            <ol className="muted small how-to" style={{ margin: 0, paddingLeft: 18 }}>
              <li>{ts('pairStep1')}</li>
              <li>{tx('inStep2ClickGenerate')}</li>
              <li>{tx('pasteItBelowItConnects')}</li>
            </ol>
          </div>
        )}

        {imports && (
          <div className="ss-row stack">
            <div className="import-list">
              {imports.length === 0 && <span className="muted small">{tx('noHostsToImport')}</span>}
              {imports.map((c) => (
                <button
                  key={c.alias}
                  type="button"
                  onClick={() => {
                    const jump = hosts.find((x) => x.config.name === c.proxyJump);
                    setH((cur) => ({
                      ...cur,
                      name: c.alias,
                      ssh: {
                        ...(cur.ssh ?? emptySsh()),
                        host: c.host,
                        port: c.port,
                        user: c.user || (cur.ssh?.user ?? ''),
                        auth: c.identityFile ? 'key' : 'agent',
                        keyPath: c.identityFile,
                        jumpHostId: jump?.config.id ?? '',
                      },
                    }));
                    setImports(null);
                  }}
                >
                  <b>{c.alias}</b>{' '}
                  <span className="muted">
                    {c.user ? `${c.user}@` : ''}
                    {c.host}:{c.port}
                  </span>
                  {c.proxyJump && <span className="muted"> {tx('via2', { proxyJump: c.proxyJump })}</span>}
                </button>
              ))}
            </div>
          </div>
        )}

        <SettingRow title={tx('name')}>
          <input
            className="ss-inp ss-inp-md"
            value={h.name}
            placeholder={h.kind === 'relay' ? tx('leaveEmptyToUseThe') : tx('eGDevMachine')}
            onChange={(e) => setH({ ...h, name: e.target.value })}
          />
        </SettingRow>

        {h.kind === 'relay' && (
          <SettingRow
            title={tx('pairingLink2')}
            desc={
              typeof pairInfo === 'string' ? (
                <span className="error-text">{pairInfo}</span>
              ) : pairInfo && typeof pairInfo === 'object' ? (
                <span className="ok-text">
                  {ts('pairWillAdd', { name: pairInfo.name || tx('device'), relay: hostOf(pairInfo.url) })}
                </span>
              ) : (
                tx('onAComputerWithoutA')
              )
            }
            stack
          >
            <div className="row" style={{ width: '100%' }}>
              <input
                className="ss-inp grow mono"
                value={h.pairing ?? ''}
                placeholder="yiconsole://pair?..."
                onChange={(e) => setH({ ...h, pairing: e.target.value })}
              />
              {!isAndroid && (
                <button
                  type="button"
                  className="btn small"
                  onClick={async () => {
                    const c = await readClipboard();
                    if (c) setH({ ...h, pairing: c });
                    else toast(tx('clipboardIsEmpty'));
                  }}
                >
                  <Icon name="copy" size={14} /> {tx('paste')}
                </button>
              )}
              {isAndroid && canScanQr() && (
                <button type="button" className="btn small" onClick={() => setScanning(true)}>
                  <Icon name="qr" size={14} /> {tx('scan')}
                </button>
              )}
            </div>
          </SettingRow>
        )}

        {h.kind === 'ssh' && (
          <>
            <SettingRow title={tx('address')}>
              <input
                className="ss-inp ss-inp-md mono"
                value={ssh.host}
                placeholder="192.168.1.10"
                onChange={(e) => setSsh({ host: e.target.value })}
              />
              <input
                className="ss-inp ss-inp-xs mono"
                type="number"
                aria-label={tx('port')}
                value={ssh.port}
                onChange={(e) => setSsh({ port: Number(e.target.value) || 22 })}
              />
            </SettingRow>
            <SettingRow title={tx('username')}>
              <input
                className="ss-inp ss-inp-md mono"
                value={ssh.user}
                placeholder="root"
                onChange={(e) => setSsh({ user: e.target.value })}
              />
            </SettingRow>
            <SettingRow title={tx('authentication')}>
              <Segmented<'agent' | 'key' | 'password'>
                value={ssh.auth}
                options={[
                  ['agent', tx('sshAgentDefaultKey')],
                  ['key', tx('privateKey')],
                  ['password', tx('password')],
                ]}
                onChange={(auth) => setSsh({ auth })}
              />
            </SettingRow>
            {ssh.auth === 'key' && (
              <>
                <SettingRow title={tx('privateKeyPath')} sub>
                  <input
                    className="ss-inp ss-inp-md mono"
                    value={ssh.keyPath}
                    placeholder="~/.ssh/id_ed25519"
                    onChange={(e) => setSsh({ keyPath: e.target.value })}
                  />
                </SettingRow>
                <SettingRow title={tx('orPasteThePrivateKey')} sub stack>
                  <textarea
                    className="ss-ta mono"
                    rows={3}
                    value={ssh.keyText}
                    placeholder={KEY_PLACEHOLDER}
                    onChange={(e) => setSsh({ keyText: e.target.value })}
                  />
                </SettingRow>
                <SettingRow title={tx('keyPassphraseLeaveEmptyIf')} sub>
                  <input
                    className="ss-inp ss-inp-md"
                    type="password"
                    value={ssh.passphrase}
                    onChange={(e) => setSsh({ passphrase: e.target.value })}
                  />
                </SettingRow>
              </>
            )}
            {ssh.auth === 'password' && (
              <SettingRow title={tx('password')} sub>
                <input
                  className="ss-inp ss-inp-md"
                  type="password"
                  value={ssh.password}
                  onChange={(e) => setSsh({ password: e.target.value })}
                />
              </SettingRow>
            )}
            <SettingRow title={tx('jumpHost')}>
              <select value={ssh.jumpHostId} onChange={(e) => setSsh({ jumpHostId: e.target.value })}>
                <option value="">{tx('none')}</option>
                {hosts
                  .filter((x) => x.config.kind === 'ssh' && x.config.id !== h.id)
                  .map((x) => (
                    <option key={x.config.id} value={x.config.id}>
                      {x.config.name}
                    </option>
                  ))}
              </select>
            </SettingRow>
          </>
        )}
      </SettingSection>

      <SettingSection title={ts('sectionHostBehavior')}>
        <SettingRow title={tx('connectAutomaticallyOnStartup')}>
          <Switch checked={h.autoConnect} onChange={(autoConnect) => setH({ ...h, autoConnect })} />
        </SettingRow>
        {!isAndroid && (
          <SettingRow title={tx('letPairedPhonesReachThis')}>
            <Switch checked={h.relayShare !== false} onChange={(relayShare) => setH({ ...h, relayShare })} />
          </SettingRow>
        )}
        {h.kind === 'ssh' && (
          <SettingRow title={tx('onFirstDeployRegisterYi')}>
            {connected && !isNew && onInstallService && (
              <button type="button" className="btn small" onClick={onInstallService}>
                {tx('registerStartupService')}
              </button>
            )}
            <Switch checked={h.installService} onChange={(installService) => setH({ ...h, installService })} />
          </SettingRow>
        )}
      </SettingSection>

      {isNew ? (
        <div className="row end" style={{ marginTop: 14 }}>
          {onCancel && (
            <button type="button" className="btn" onClick={onCancel}>
              {tx('cancel')}
            </button>
          )}
          <button
            type="button"
            className="btn primary"
            disabled={saving || (h.kind === 'relay' && typeof pairInfo === 'string')}
            onClick={() => void save()}
          >
            {saving && pairInfo && typeof pairInfo === 'object' ? tx('pairing') : isNewRelay ? tx('addAndConnect') : tx('save')}
          </button>
        </div>
      ) : (
        dirty && (
          <DirtySaveBar
            label={ts('unsavedHostChanges', { host: h.name || initial.name })}
            busy={saving}
            saveLabel={connected ? tx('save') : ts('saveAndConnect')}
            onDiscard={() => setH(initial)}
            onSave={() => void save()}
          />
        )
      )}
    </>
  );
}

export function HostConnectSection({
  host,
  addKind,
  onClearAdd,
}: {
  host?: HostEntry;
  addKind?: 'ssh' | 'relay';
  onClearAdd: () => void;
}) {
  useLang();
  const hosts = useStore((s) => s.hosts);
  const deploy = useStore((s) => (host ? s.deploy[host.config.id] : undefined));
  const creating = addKind ?? null;
  const [busy, setBusy] = useState('');

  useEffect(() => {
    refreshHosts().catch(errorToast);
  }, []);

  const runAction = async (label: string, fn: () => Promise<unknown>): Promise<boolean> => {
    setBusy(label);
    let ok = false;
    try {
      await fn();
      ok = true;
    } catch (e) {
      errorToast(e);
    } finally {
      try {
        await refreshHosts();
      } catch {
        /* ignore refresh error after action */
      }
      setBusy('');
    }
    return ok;
  };

  const onlineCount = hosts.filter((h) => h.status.status === 'connected').length;

  const startAdd = (kind: 'ssh' | 'relay') => {
    replaceView({ kind: 'settings', section: 'connect', hostId: host?.config.id, addKind: kind });
  };

  const cancelAdd = () => {
    onClearAdd();
  };

  const handleSaved = async (saved: HostConfig, wasNew: boolean) => {
    openSettings({ section: 'connect', hostId: saved.id });
    if (wasNew || host?.status.status !== 'connected') {
      try {
        await hubCall('hosts.connect', { id: saved.id });
      } catch {
        /* error shown on host banner */
      }
      await refreshHosts().catch(() => {});
    } else {
      toast(tv('saved'));
    }
  };

  const id = host?.config.id ?? '';
  const connected = host?.status.status === 'connected';
  const hello = host?.status.hello;
  const st = host ? statusMeta(host) : null;

  return (
    <div className="ss-page">
      <SettingPageHeader
        title={ts('navConnect')}
        subtitle={ts('hostsSummary', { total: hosts.length, online: onlineCount })}
        right={
          <>
            <button type="button" className="btn small" onClick={() => startAdd('relay')} title={tx('addWithAPairingLink')}>
              <Icon name="cloud" size={14} /> {tx('pairDevice')}
            </button>
            <button type="button" className="btn primary small" onClick={() => startAdd('ssh')}>
              <Icon name="plus" size={14} /> {tx('sshHost')}
            </button>
          </>
        }
      />

      {hosts.length > 1 && (
        <div className="ss-host-pills">
          {hosts.map((h) => {
            const active = !creating && h.config.id === host?.config.id;
            const s = h.status.status;
            const dotTone = s === 'connected' ? 'ok' : s === 'error' ? 'err' : s === 'connecting' ? 'warn' : '';
            return (
              <button
                key={h.config.id}
                type="button"
                className={`ss-host-pill ${active ? 'active' : ''}`}
                onClick={() => openSettings({ section: 'connect', hostId: h.config.id })}
              >
                <span className={`ss-dot ${dotTone ? `ss-dot-${dotTone}` : ''}`} />
                <span>{h.config.name}</span>
                {h.status.versionMismatch && <span className="ss-dot ss-dot-warn" />}
              </button>
            );
          })}
        </div>
      )}

      {creating ? (
        <HostConfigEditor
          key={`new-${creating}`}
          initial={newHost(creating)}
          hosts={hosts}
          isNew
          connected={false}
          onCancel={cancelAdd}
          onSaved={(saved) => void handleSaved(saved, true)}
        />
      ) : !host ? (
        <div className="ss-offline">
          <Icon name="server" size={28} />
          <h2>{ts('noHosts')}</h2>
          <div className="row">
            <button type="button" className="btn primary small" onClick={() => startAdd('ssh')}>
              <Icon name="plus" size={14} /> {tx('sshHost')}
            </button>
            <button type="button" className="btn small" onClick={() => startAdd('relay')}>
              <Icon name="cloud" size={14} /> {tx('pairDevice')}
            </button>
          </div>
        </div>
      ) : (
        <>
          <div className="ss-tool-hero">
            <div className="ss-tool-item active" style={{ width: 'auto', padding: 10, pointerEvents: 'none' }}>
              <Icon name={host.config.kind === 'local' ? 'laptop' : host.config.kind === 'relay' ? 'cloud' : 'server'} size={20} />
            </div>
            <div className="grow min0">
              <div className="row" style={{ gap: 8, flexWrap: 'wrap' }}>
                <h2 style={{ margin: 0, fontSize: 18 }}>{host.config.name}</h2>
                {st && (
                  <StatusPill tone={st.tone} dot>
                    {st.text}
                  </StatusPill>
                )}
              </div>
              <div className="muted small" style={{ marginTop: 2 }}>
                {host.config.kind === 'ssh' && `${host.config.ssh?.user}@${host.config.ssh?.host}:${host.config.ssh?.port}`}
                {host.config.kind === 'relay' && tx('viaRelay2')}
                {host.config.kind === 'proxy' &&
                  tx('forwardedVia', {
                    name: hosts.find((x) => x.config.id === host.config.viaHostId)?.config.name ?? tx('aPairedComputer'),
                  })}
                {host.config.kind === 'local' && tx('thisComputer')}
                {hello && ` · ${hello.os}/${hello.arch} · yi-agentd ${hello.daemonVersion}`}
              </div>
            </div>
            <div className="row wrap">
              {connected ? (
                host.config.kind !== 'local' && (
                  <button
                    type="button"
                    className="btn small"
                    disabled={!!busy}
                    onClick={() => void runAction('dis', () => hubCall('hosts.disconnect', { id }))}
                  >
                    <Icon name="power" size={13} /> {tx('disconnect')}
                  </button>
                )
              ) : (
                <button
                  type="button"
                  className="btn primary small"
                  disabled={!!busy}
                  onClick={() => void runAction('con', () => hubCall('hosts.connect', { id }))}
                >
                  {busy === 'con' ? tx('connecting') : tx('connect')}
                </button>
              )}
              {host.config.kind !== 'local' && (
                <button
                  type="button"
                  className="btn small danger-ghost"
                  onClick={async () => {
                    if (await askConfirm({ title: tx('deleteHost', { name: host.config.name }), okText: tx('delete'), danger: true })) {
                      if (await runAction('del', () => hubCall('hosts.delete', { id }))) {
                        const remaining = getState().hosts;
                        openSettings({ section: 'connect', hostId: remaining[0]?.config.id });
                      }
                    }
                  }}
                >
                  <Icon name="trash" size={13} /> {tx('delete')}
                </button>
              )}
            </div>
          </div>

          {host.status.status === 'error' && host.status.code?.startsWith('HOSTKEY') ? (
            <HostKeyBanner h={host} onDone={() => refreshHosts()} />
          ) : (
            host.status.status === 'error' && (
              <div className="ss-banner err">
                <Icon name="alert" size={14} />
                <span className="grow">
                  {trErr(host.status.error?.replace(/^[A-Z_]+:/, '') ?? '', host.status.errorDetail)}
                </span>
              </div>
            )
          )}

          {host.status.versionMismatch && (
            <div className="ss-banner warn">
              <Icon name="alert" size={14} />
              <span className="grow">
                {host.config.kind === 'local'
                  ? tx('theLocalDaemonIsStill', { v: hello?.daemonVersion ?? '', clientVersion: host.status.clientVersion ?? '' })
                  : tx('remoteYiAgentdDoesNot', { v: hello?.daemonVersion ?? '', clientVersion: host.status.clientVersion ?? '' })}{' '}
                {tx('theTurnInProgressWill')}
              </span>
              {host.config.kind === 'relay' || host.config.kind === 'proxy' ? (
                <span className="muted small">{tx('updateYiConsoleOnThe')}</span>
              ) : (
                <button
                  type="button"
                  className="btn small"
                  disabled={!!busy}
                  onClick={() => void runAction('upgrade', () => triggerHostUpgrade(id))}
                >
                  {host.config.kind === 'local' ? tx('restartDaemon') : tx('upgradeYiAgentd')}
                </button>
              )}
            </div>
          )}

          {deploy && deploy.length > 0 && (
            <div style={{ marginBottom: 14 }}>
              <pre className="ss-tool-log">{deploy.slice(-6).join('\n')}</pre>
            </div>
          )}

          {host.config.kind === 'local' && connected && (
            <>
              <LocalRelaySection hostId={id} />
              <SettingSection title={ts('sectionLocalDaemon')}>
                <SettingRow
                  title={tx('registerStartupService')}
                  desc={ts('localDaemonDesc')}
                >
                  <button
                    type="button"
                    className="btn small"
                    disabled={!!busy}
                    onClick={() => void runAction('svc', async () => toast(String(await hubCall('hosts.installService', { id }))))}
                  >
                    {tx('registerStartupService')}
                  </button>
                  <button
                    type="button"
                    className="btn small"
                    disabled={!!busy}
                    onClick={() => void runAction('upgrade', () => triggerHostUpgrade(id))}
                  >
                    <Icon name="refresh" size={13} /> {tx('restartDaemon')}
                  </button>
                </SettingRow>
              </SettingSection>
            </>
          )}

          {(host.config.kind === 'ssh' || host.config.kind === 'relay') && (
            <HostConfigEditor
              key={host.config.id}
              initial={host.config}
              hosts={hosts}
              isNew={false}
              connected={connected}
              onSaved={(saved) => void handleSaved(saved, false)}
              onInstallService={() =>
                void runAction('svc', async () => toast(String(await hubCall('hosts.installService', { id }))))
              }
            />
          )}
        </>
      )}
    </div>
  );
}
