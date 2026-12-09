// Browser E2E fixture mounting real TitleBar, TitleBarStatus, AppUpdatePill, DaemonUpgradePill,
// StatusPopover, UpgradeOverlay and mobile bar with mocked Tauri IPC.
import '@fontsource-variable/inter';

const callbacks = new Map<number, (payload: unknown) => void>();
let cbSeq = 1;
const eventHandlers = new Map<string, Set<number>>();
const hubCalls: Array<{ method: string; params: unknown }> = [];
const updateCalls: string[] = [];

let nextCheckResponse: {
  current: string;
  installable?: boolean;
  downloaded?: boolean;
  update: { version: string; notes?: string | null } | null;
} = {
  current: '1.4.1',
  installable: true,
  downloaded: false,
  update: {
    version: '1.4.2',
    notes: '- 优化升级提示胶囊到顶部标题栏\n- 支持多主机守护进程升级状态聚合\n- 修复若干界面细节问题',
  },
};

let holdCheck = false;
let resolveCheck: ((v: typeof nextCheckResponse) => void) | null = null;
let rejectCheck: ((err: unknown) => void) | null = null;
let pendingAndroidCheck = false;
let downloadBehavior: 'hold' | 'fail' = 'hold';
let resolveDownload: (() => void) | null = null;
let rejectDownload: ((err: unknown) => void) | null = null;
let installBehavior: 'hold' | 'fail' = 'hold';
let resolveInstall: (() => void) | null = null;
let rejectInstall: ((err: unknown) => void) | null = null;
let hubUpgradeBehavior: 'ok' | 'fail-with-event' | 'fail-without-event' | 'hold' = 'ok';
let resolveHubUpgrade: (() => void) | null = null;
let rejectHubUpgrade: ((err: Error) => void) | null = null;
let mockHostsListResponse: {
  upgrades?: Record<string, { phase: string; message: string; progress?: number | null; seq?: number }>;
  upgradeSeq?: number;
} = {};

function emitTauriEvent(name: string, payload: unknown) {
  const set = eventHandlers.get(name);
  if (!set) return;
  for (const id of set) {
    callbacks.get(id)?.({ event: name, id, payload });
  }
}

(window as unknown as Record<string, unknown>).__TAURI_EVENT_PLUGIN_INTERNALS__ = {
  unregisterListener(ev: string, id: number) {
    eventHandlers.get(ev)?.delete(id);
  },
};

if (/Android/i.test(navigator.userAgent)) {
  (window as unknown as Record<string, unknown>).YiConsoleAndroid = {
    appVersion: () => nextCheckResponse.current,
    updateCheck() {
      updateCalls.push('android:check');
      if (holdCheck) {
        holdCheck = false;
        pendingAndroidCheck = true;
        return;
      }
      const fn = (window as unknown as { __yiUpdate?: (e: unknown) => void }).__yiUpdate;
      queueMicrotask(() =>
        fn?.({
          type: 'check',
          ok: true,
          current: nextCheckResponse.current,
          available: Boolean(nextCheckResponse.update),
          downloaded: Boolean(nextCheckResponse.downloaded),
          version: nextCheckResponse.update?.version,
          notes: nextCheckResponse.update?.notes ?? undefined,
        }),
      );
    },
    updateDownload() {
      updateCalls.push('android:download');
      const fn = (window as unknown as { __yiUpdate?: (e: unknown) => void }).__yiUpdate;
      queueMicrotask(() => fn?.({ type: 'progress', got: 18_400_000, total: 38_200_000 }));
    },
    updateInstall() {
      updateCalls.push('android:install');
    },
  };
}

(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {
  metadata: {
    currentWindow: { label: 'main' },
    currentWebview: { label: 'main' },
  },
  transformCallback(cb: (payload: unknown) => void) {
    const id = cbSeq++;
    callbacks.set(id, cb);
    return id;
  },
  unregisterCallback(id: number) {
    callbacks.delete(id);
  },
  async invoke(cmd: string, args: Record<string, unknown> = {}) {
    if (cmd === 'plugin:event|listen') {
      const ev = String(args.event ?? '');
      const handler = Number(args.handler);
      if (!eventHandlers.has(ev)) eventHandlers.set(ev, new Set());
      eventHandlers.get(ev)!.add(handler);
      return handler;
    }
    if (cmd === 'plugin:event|unlisten') {
      const ev = String(args.event ?? '');
      eventHandlers.get(ev)?.delete(Number(args.eventId));
      return null;
    }
    if (cmd === 'plugin:window|is_maximized') return false;
    if (cmd.startsWith('plugin:window|') || cmd.startsWith('plugin:app|')) return '1.4.1';
    if (cmd === 'update_check') {
      updateCalls.push('update_check');
      if (holdCheck) {
        holdCheck = false;
        return await new Promise<typeof nextCheckResponse>((resolve, reject) => {
          resolveCheck = resolve;
          rejectCheck = reject;
        });
      }
      return nextCheckResponse;
    }
    if (cmd === 'update_download') {
      updateCalls.push('update_download');
      if (downloadBehavior === 'fail') throw new Error('网络超时，下载更新包失败');
      return await new Promise<void>((resolve, reject) => {
        resolveDownload = resolve;
        rejectDownload = reject;
      });
    }
    if (cmd === 'update_install') {
      updateCalls.push('update_install');
      if (installBehavior === 'fail') throw new Error('安装更新失败');
      return await new Promise<void>((resolve, reject) => {
        resolveInstall = resolve;
        rejectInstall = reject;
      });
    }
    if (cmd === 'hub_call') {
      const method = String(args.cmd ?? '');
      const params = (args.args ?? {}) as Record<string, unknown>;
      const isBgSync =
        method === 'bots.list' ||
        (method === 'rpc' &&
          (params.method === 'settings.uiLang' || params.method === 'session.list' || params.method === 'clients.list'));
      if (!isBgSync) {
        hubCalls.push({ method, params });
      }
      if (method === 'bots.list') {
        return { bots: [], clientId: 'test-client' };
      }
      if (method === 'rpc' && (params.method === 'session.list' || params.method === 'clients.list')) {
        return [];
      }
      if (method === 'hosts.upgrade') {
        const hostId = String(params.id ?? '');
        if (hubUpgradeBehavior === 'fail-with-event') {
          emitTauriEvent('hub-event', {
            type: 'upgrade',
            hostId,
            phase: 'uploading',
            message: '正在检测远程平台…',
            progress: 0,
          });
          emitTauriEvent('hub-event', {
            type: 'upgrade',
            hostId,
            phase: 'error',
            message: '升级失败：SSH 连接失败: Connection refused',
            progress: null,
          });
          throw new Error('SSH 连接失败: Connection refused');
        }
        if (hubUpgradeBehavior === 'fail-without-event') {
          throw { message: 'Connection closed', detail: { key: 'common.connectionClosed' } };
        }
        if (hubUpgradeBehavior === 'hold') {
          emitTauriEvent('hub-event', {
            type: 'upgrade',
            hostId,
            phase: 'uploading',
            message: '正在检测远程平台…',
            progress: 0,
          });
          return await new Promise<Record<string, never>>((resolve, reject) => {
            resolveHubUpgrade = () => resolve({});
            rejectHubUpgrade = reject;
          });
        }
      }
      if (method === 'hosts.cancelUpgrade') {
        resolveHubUpgrade?.();
        rejectHubUpgrade = null;
        resolveHubUpgrade = null;
      }
      if (method === 'hosts.list') {
        return {
          hosts: [
            { config: { id: 'local', name: '本地主机', kind: 'local' }, status: { status: 'connected' } },
            { config: { id: 'gpu-01', name: 'gpu-dev-01', kind: 'ssh' }, status: { status: 'connected' } },
            { config: { id: 'gpu-02', name: 'gpu-dev-02', kind: 'ssh' }, status: { status: 'connected' } },
          ],
          localSupported: true,
          ...mockHostsListResponse,
        };
      }
      return {};
    }
    return null;
  },
};

(async () => {
  const [{ createRoot }, { default: React }, backMod, i18nMod, storeMod, transportMod, themeMod, updateMod, titleMod, statusMod, upgMod, iconMod] =
    await Promise.all([
      import('react-dom/client'),
      import('react'),
      import('../src/back'),
      import('../src/i18n'),
      import('../src/store'),
      import('../src/transport'),
      import('../src/theme'),
      import('../src/update'),
      import('../src/components/TitleBar'),
      import('../src/components/TitleBarStatus'),
      import('../src/components/Upgrade'),
      import('../src/components/Icon'),
      import('../src/styles.css'),
    ]);

  const { setLangPref, useLang } = i18nMod;
  const { setState, startEventLoop, triggerHostUpgrade, refreshHosts, getState } = storeMod;
  const { initTransport } = transportMod;
  const { setTheme } = themeMod;
  const { checkUpdate } = updateMod;
  const { TitleBar } = titleMod;
  const { TitleBarStatus } = statusMod;
  const { UpgradeOverlay } = upgMod;
  const { Icon } = iconMod;

  startEventLoop();
  await initTransport();

  const isMobileViewport = new URLSearchParams(location.search).get('mobile') === '1';
  const { customFrame } = titleMod;

  setState({
    hosts: [
      { config: { id: 'local', name: '本地主机', kind: 'local' }, status: { status: 'connected' } },
      { config: { id: 'gpu-01', name: 'gpu-dev-01', kind: 'ssh' }, status: { status: 'connected' } },
      { config: { id: 'gpu-02', name: 'gpu-dev-02', kind: 'ssh' }, status: { status: 'connected' } },
    ],
    upgrades: {},
  });

  function FixtureApp() {
    useLang();
    return (
      <div className={`app ${customFrame && !isMobileViewport ? 'framed' : ''}`}>
        <TitleBar />
        <div className="app-body">
          <aside className="sidebar">
            <div className="side-top">
              <div className="nav-item">
                <Icon name="edit" size={15} /> 新会话
              </div>
              <div className="nav-item">
                <Icon name="home" size={15} /> 概览
              </div>
            </div>
            <div className="hosts-scroll" />
            <div className="sidebar-foot">
              <div className="brand">
                <span className="truncate">Yi Console</span>
              </div>
            </div>
          </aside>
          <main className="main">
            <div className="mobile-bar">
              <button type="button" className="icon-btn" aria-label="Menu">
                <Icon name="menu" />
              </button>
              <span className="mobile-title">Yi Console</span>
              <TitleBarStatus mobile />
            </div>
            <div className="main-body view-session">
              <div className="session">
                <header className="session-head">
                  <div className="grow min0">
                    <div className="session-title">优化升级提示位置</div>
                    <div className="muted small">Claude Code · yi-console · yi/main</div>
                  </div>
                </header>
                <div className="chat" style={{ padding: '20px 28px', flex: 1 }}>
                  <div className="msg msg-user">右下角的自升级进度条和守护进程升级提醒会挡住发送按钮，帮我优化一下。</div>
                  <div className="msg msg-assistant" style={{ marginTop: 14 }}>
                    <p>现在两个升级状态都放在顶部标题栏右侧（移动端在顶栏右侧），右下角发送区完全不被遮挡。</p>
                  </div>
                </div>
                <div className="composer-wrap">
                  <div className="composer">
                    <textarea rows={2} placeholder="输入消息…" readOnly />
                    <div className="composer-bar" style={{ display: 'flex', alignItems: 'center', gap: 8, paddingTop: 6 }}>
                      <span className="muted small">Claude Opus</span>
                      <button type="button" className="btn primary small" style={{ marginLeft: 'auto' }} data-testid="send-btn">
                        发送
                      </button>
                    </div>
                  </div>
                </div>
              </div>
            </div>
          </main>
        </div>
        <UpgradeOverlay />
      </div>
    );
  }

  (window as unknown as Record<string, unknown>).__UPGRADE_TEST__ = {
    hubCalls,
    updateCalls,
    clearUpdateCalls() {
      updateCalls.length = 0;
    },
    back: backMod.handleBack,
    setTheme,
    setLang: setLangPref,
    setUpgrades(upgrades: Record<string, { phase: string; message: string; progress?: number; background?: boolean }>) {
      setState({ upgrades: upgrades as never });
    },
    async triggerUpdateAvailable(version = '1.4.2', opts?: { downloaded?: boolean }) {
      localStorage.removeItem('update-dismissed');
      holdCheck = false;
      resolveCheck = null;
      rejectCheck = null;
      pendingAndroidCheck = false;
      downloadBehavior = 'hold';
      installBehavior = 'hold';
      nextCheckResponse = {
        current: '1.4.1',
        installable: true,
        downloaded: Boolean(opts?.downloaded),
        update: {
          version,
          notes: '- 升级状态胶囊移至顶部标题栏，释放右下角操作区\n- 支持多主机守护进程待升级自动聚合\n- 发现新版本支持手动下载与手动确认安装',
        },
      };
      await checkUpdate(false);
    },
    startHeldSilentCheck() {
      holdCheck = true;
      void checkUpdate(true);
    },
    resolveHeldCheck() {
      if (pendingAndroidCheck) {
        pendingAndroidCheck = false;
        const fn = (window as unknown as { __yiUpdate?: (e: unknown) => void }).__yiUpdate;
        fn?.({
          type: 'check',
          ok: true,
          current: nextCheckResponse.current,
          available: Boolean(nextCheckResponse.update),
          downloaded: Boolean(nextCheckResponse.downloaded),
          version: nextCheckResponse.update?.version,
          notes: nextCheckResponse.update?.notes ?? undefined,
        });
        return;
      }
      resolveCheck?.(nextCheckResponse);
      resolveCheck = null;
      rejectCheck = null;
    },
    rejectHeldCheck(msg = 'An update is already in progress') {
      if (pendingAndroidCheck) {
        pendingAndroidCheck = false;
        const fn = (window as unknown as { __yiUpdate?: (e: unknown) => void }).__yiUpdate;
        fn?.({ type: 'check', ok: false, current: nextCheckResponse.current, message: msg });
        return;
      }
      rejectCheck?.(new Error(msg));
      resolveCheck = null;
      rejectCheck = null;
    },
    emitProgress(got: number, total: number | null) {
      emitTauriEvent('update-progress', { got, total });
    },
    emitAndroidUpdate(ev: unknown) {
      const fn = (window as unknown as { __yiUpdate?: (e: unknown) => void }).__yiUpdate;
      fn?.(ev);
    },
    hasProgressListener() {
      return (eventHandlers.get('update-progress')?.size ?? 0) > 0;
    },
    finishDownload() {
      resolveDownload?.();
      resolveDownload = null;
      rejectDownload = null;
    },
    failDownload(err: unknown = new Error('网络超时，下载更新包失败')) {
      downloadBehavior = 'fail';
      rejectDownload?.(typeof err === 'string' ? new Error(err) : err);
      rejectDownload = null;
      resolveDownload = null;
    },
    setDownloadBehavior(mode: 'hold' | 'fail') {
      downloadBehavior = mode;
    },
    failInstall(err: unknown = new Error('安装更新失败')) {
      installBehavior = 'fail';
      rejectInstall?.(typeof err === 'string' ? new Error(err) : err);
      rejectInstall = null;
      resolveInstall = null;
    },
    finishInstall() {
      resolveInstall?.();
      resolveInstall = null;
      rejectInstall = null;
    },
    setInstallBehavior(mode: 'hold' | 'fail') {
      installBehavior = mode;
    },
    setHubUpgradeBehavior(mode: 'ok' | 'fail-with-event' | 'fail-without-event' | 'hold') {
      hubUpgradeBehavior = mode;
    },
    emitHubEvent(ev: unknown) {
      emitTauriEvent('hub-event', ev);
    },
    triggerHostUpgrade(id: string) {
      return triggerHostUpgrade(id);
    },
    resolveHeldUpgrade() {
      resolveHubUpgrade?.();
      resolveHubUpgrade = null;
      rejectHubUpgrade = null;
    },
    rejectHeldUpgrade(msg = 'SSH 连接失败') {
      rejectHubUpgrade?.(new Error(msg));
      resolveHubUpgrade = null;
      rejectHubUpgrade = null;
    },
    clearHubCalls() {
      hubCalls.length = 0;
    },
    setMockHostsListResponse(resp: {
      upgrades?: Record<string, { phase: string; message: string; progress?: number | null; seq?: number }>;
      upgradeSeq?: number;
    }) {
      mockHostsListResponse = resp;
    },
    refreshHosts() {
      return refreshHosts();
    },
    getUpgrades() {
      return getState().upgrades;
    },
  };

  createRoot(document.getElementById('root')!).render(React.createElement(FixtureApp));
})();
