//! ClientHub: the frontend's single entry point. Tauri commands and the web mode's WebSocket all go to `call`,
//! and events are pushed to the frontend through `Sink`.
//!
//! Events pushed to the frontend:
//! - `{"type":"host.status","hostId","status":"connecting|connected|disconnected|error","error"?,"errorDetail"?,"code"?,"hello"?,"versionMismatch"?}`
//! - `{"type":"deploy","hostId","message","detail"?}` deployment progress
//! - `{"type":"upgrade","hostId","phase","message","detail"?,"progress"?,"seq"}` daemon upgrade progress
//! - `{"type":"notification","hostId","method","params"}` yi-agentd notifications forwarded as is;
//!   the backlog replayed after a reconnect is pushed with method = "session.backlog" (params = the session.subscribe result + sessionId)

mod commands;
mod lifecycle;
mod notify;
mod preview;
mod rpc;
mod transport;
mod upgrade;
#[cfg(test)]
mod tests;

use crate::devtools::DevToolsProxy;
use crate::forward::Forward;
use crate::hosts::{HostConfig, HostKind, HostStore};
use crate::rpc::RpcConn;
use crate::session_cache::SessionCache;
use crate::settings::ClientSettings;
use crate::ssh::{self, KnownHosts, SshSession};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Notify;
use tokio::time::Instant;
use yi_proto::{error_codes, AppError, ErrorDetail};
#[cfg(test)]
use commands::is_safe_open_url;
#[cfg(test)]
use preview::{local_file_identity, open_local_preview_file, read_local_preview, LocalPreviewErr};
#[cfg(test)]
use rpc::{
    build_merged_subscribe_json, split_history_fast, try_extract_subscribe_tail_meta,
    SubscribeRawEnvelope,
};
#[cfg(test)]
use upgrade::should_report_upload_progress;
#[cfg(test)]
use yi_proto::DAEMON_VERSION;

pub type Sink = Arc<dyn Fn(Value) + Send + Sync>;

/// Native notification payload emitted by `ClientHub` on mobile background/away events.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeNotification {
    pub host_id: String,
    pub host_name: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub side_chat: bool,
    /// turn_end | permission | rate_limit | bot
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_detail: Option<ErrorDetail>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_detail: Option<ErrorDetail>,
    pub tag: String,
}

pub type NotifyHook = Arc<dyn Fn(NativeNotification) + Send + Sync>;
pub type CancelNotifyHook = Arc<dyn Fn(&str) + Send + Sync>;
pub type StatusSummaryHook = Arc<dyn Fn(usize, usize) + Send + Sync>;
pub type SettingsHook = Arc<dyn Fn(&ClientSettings) + Send + Sync>;
pub type HeartbeatScheduleHook = Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Debug, Clone)]
struct LifecycleState {
    foreground: bool,
    active_session: Option<(String, String)>,
    #[allow(dead_code)]
    lang: String,
    network_available: bool,
    network_kind: String,
    suspended: bool,
    background_since: Option<Instant>,
    last_resume_at: Option<Instant>,
}

impl Default for LifecycleState {
    fn default() -> Self {
        Self {
            foreground: true,
            active_session: None,
            lang: "en".into(),
            network_available: true,
            network_kind: "wifi".into(),
            suspended: false,
            background_since: None,
            last_resume_at: None,
        }
    }
}

const HB_STEPS: [u64; 5] = [45, 90, 150, 210, 240];
const HB_HOLD_SECS: u64 = 120;

#[derive(Debug, Clone)]
struct NetHbTrack {
    idx: usize,
    ceiling: usize,
    consecutive_ok: u32,
}

impl Default for NetHbTrack {
    fn default() -> Self {
        Self {
            idx: 0,
            ceiling: HB_STEPS.len() - 1,
            consecutive_ok: 0,
        }
    }
}

/// Adaptive background heartbeat scheduler (Mars-style stepped NAT probing per network type).
#[derive(Debug, Default)]
struct AdaptiveHeartbeat {
    tracks: HashMap<String, NetHbTrack>,
}

impl AdaptiveHeartbeat {
    fn on_enter_background(&mut self) {
        for t in self.tracks.values_mut() {
            t.idx = 0;
            t.consecutive_ok = 0;
        }
    }

    fn current_secs(&self, kind: &str, bg_elapsed_secs: u64) -> u64 {
        if bg_elapsed_secs < HB_HOLD_SECS {
            return HB_STEPS[0];
        }
        let idx = self.tracks.get(kind).map_or(0, |t| t.idx.min(t.ceiling));
        HB_STEPS[idx]
    }

    fn record_ok(&mut self, kind: &str, bg_elapsed_secs: u64) -> u64 {
        let t = self.tracks.entry(kind.to_string()).or_default();
        if bg_elapsed_secs < HB_HOLD_SECS {
            t.idx = 0;
            t.consecutive_ok = 0;
            return HB_STEPS[0];
        }
        t.consecutive_ok += 1;
        if t.consecutive_ok >= 2 && t.idx < t.ceiling {
            t.idx += 1;
            t.consecutive_ok = 0;
        }
        HB_STEPS[t.idx]
    }

    fn record_fail(&mut self, kind: &str) -> u64 {
        let t = self.tracks.entry(kind.to_string()).or_default();
        t.consecutive_ok = 0;
        if t.idx > 0 {
            t.idx -= 1;
            t.ceiling = t.ceiling.min(t.idx);
        } else {
            t.ceiling = 0;
        }
        HB_STEPS[t.idx]
    }
}

type BoxR = Box<dyn AsyncRead + Unpin + Send>;
type BoxW = Box<dyn AsyncWrite + Unpin + Send>;

#[derive(Clone)]
struct BoundRpc {
    conn_id: u64,
    config_ver: u64,
    rpc: Arc<RpcConn>,
}

#[derive(Clone)]
struct BoundSsh {
    config_ver: u64,
    session: Arc<SshSession>,
}

#[derive(Default)]
struct HostConn {
    rpc: Mutex<Option<BoundRpc>>,
    status: Mutex<Value>,
    subs: Mutex<HashMap<String, i64>>,
    /// Per-session locks serializing `session.subscribe` and `session.unsubscribe` so wire order
    /// and `subs` mutations for the same session cannot overtake each other.
    sub_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    stop: AtomicBool,
    running: AtomicBool,
    kick: Notify,
    ssh: Mutex<Option<BoundSsh>>,
    child: Mutex<Option<tokio::process::Child>>,
    bulk: tokio::sync::Mutex<Bulk>,
    /// Per-lane open locks so opening `io_bulk` never stalls `session_bulk` (and vice versa),
    /// while concurrent callers on the same lane coalesce into a single channel open.
    bulk_session_open: tokio::sync::Mutex<()>,
    bulk_io_open: tokio::sync::Mutex<()>,
    client_state_lock: tokio::sync::Mutex<()>,
    config_ver: AtomicU64,
    stream_ctrl: Mutex<Option<yi_link::StreamCtrl>>,
    reset_backoff: AtomicBool,
    legacy_no_client_state: AtomicBool,
    /// Protocol version advertised by the connected daemon (`0` until `hello` completes).
    protocol_version: AtomicU32,
    /// Monotonic version bumped on every authoritative update to `status["hello"]["agents"]`
    /// so slow `agents.latest` responses cannot overwrite newer `agents.updated` snapshots.
    agents_ver: AtomicU64,
    paused_subs: Mutex<Vec<(String, i64)>>,
}

impl HostConn {
    fn bump_agents_ver(&self) -> u64 {
        self.agents_ver.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Apply an `agents.latest` / `tools.latest` snapshot only if no newer agent-list update
    /// arrived while the request was in flight. When stale, strips `agentsInfo` / `info` from
    /// `resp` so neither `ClientHub` nor the frontend overwrites a newer `agents.updated` list.
    fn apply_latest_agents_snapshot(&self, ver_before: u64, resp: &mut Value) -> bool {
        let mut st = self.status.lock().unwrap();
        if self.agents_ver.load(Ordering::SeqCst) != ver_before {
            if let Some(obj) = resp.as_object_mut() {
                obj.remove("agentsInfo");
                obj.remove("info");
            }
            return false;
        }
        if let Some(agents_info) = resp.get("agentsInfo").filter(|v| v.is_array()) {
            if st["hello"].is_object() {
                st["hello"]["agents"] = agents_info.clone();
                crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
                self.bump_agents_ver();
            }
        }
        true
    }
    fn rpc(&self) -> Option<Arc<RpcConn>> {
        self.rpc.lock().unwrap().as_ref().map(|b| b.rpc.clone())
    }

    fn bound_rpc(&self) -> Option<BoundRpc> {
        self.rpc.lock().unwrap().clone()
    }

    fn take_transport_handles_matching(
        &self,
        expected: Option<&Arc<RpcConn>>,
    ) -> Option<(Option<BoundRpc>, Option<BoundSsh>, Option<yi_link::StreamCtrl>)> {
        let mut g = self.rpc.lock().unwrap();
        if let Some(exp) = expected {
            if !g.as_ref().is_some_and(|b| Arc::ptr_eq(&b.rpc, exp)) {
                return None;
            }
        }
        let bound = g.take();
        let ssh = self.ssh.lock().unwrap().take();
        let ctrl = self.stream_ctrl.lock().unwrap().take();
        Some((bound, ssh, ctrl))
    }

    fn sub_lock(&self, sid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut g = self.sub_locks.lock().unwrap();
        if g.len() > 256 {
            g.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        g.entry(sid.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn ssh_session(&self) -> Option<Arc<SshSession>> {
        let ver = self.config_ver.load(Ordering::SeqCst);
        self.ssh
            .lock()
            .unwrap()
            .as_ref()
            .filter(|b| b.config_ver == ver)
            .map(|b| b.session.clone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BulkLane {
    /// Latency-sensitive session history/message reads (`session.history`, `session.userMessages`, `session.taskEvents`).
    Session,
    /// Large file/git/CLI-history reads (`history.*`, `fs.*`, `git.*`, `nav.*`).
    Io,
}

/// SSH hosts: dedicated `yi-agentd bridge` channels on the same SSH connection for large responses.
/// Each SSH channel has its own flow-control window, so multi-MB payloads don't stall live events on
/// the main channel, and file/git reads (`io_rpc`) don't head-of-line block session history (`rpc`).
/// `rpc` (Session lane) is prewarmed in the background after SSH `hello`; `io_rpc` is opened lazily.
/// If opening an extra channel fails (e.g. sshd `MaxSessions` limit), that lane is negatively cached
/// for the lifetime of `conn_id` so subsequent calls fall back to the main channel immediately.
#[derive(Default)]
struct Bulk {
    /// Host attempt generation that owns this bulk config (`0` for unassociated / legacy defaults)
    conn_id: u64,
    /// Command that starts the bridge on the host; only set for SSH transports
    cmd: Option<String>,
    /// Local host uses direct local IPC sockets/pipes for bulk requests once connected
    local: bool,
    /// Session-history bulk lane (kept as `rpc` for clarity & test compatibility)
    rpc: Option<Arc<RpcConn>>,
    /// Dedicated file/git/CLI-history bulk lane (opened lazily)
    io_rpc: Option<Arc<RpcConn>>,
    /// Negative cache flags per lane for the current `conn_id`
    session_disabled: bool,
    io_disabled: bool,
}

impl Bulk {
    fn close_all(&mut self) {
        if let Some(r) = self.rpc.take() {
            r.close();
        }
        if let Some(r) = self.io_rpc.take() {
            r.close();
        }
    }

    fn slot(&self, lane: BulkLane) -> &Option<Arc<RpcConn>> {
        match lane {
            BulkLane::Session => &self.rpc,
            BulkLane::Io => &self.io_rpc,
        }
    }

    fn slot_mut(&mut self, lane: BulkLane) -> &mut Option<Arc<RpcConn>> {
        match lane {
            BulkLane::Session => &mut self.rpc,
            BulkLane::Io => &mut self.io_rpc,
        }
    }

    fn is_disabled(&self, lane: BulkLane) -> bool {
        match lane {
            BulkLane::Session => self.session_disabled,
            BulkLane::Io => self.io_disabled,
        }
    }

    fn set_disabled(&mut self, lane: BulkLane, v: bool) {
        match lane {
            BulkLane::Session => self.session_disabled = v,
            BulkLane::Io => self.io_disabled = v,
        }
    }
}

/// The local host's id (the daemon on this machine)
const LOCAL_ID: &str = "local";

#[derive(Clone, Debug)]
struct ActiveUpgrade {
    gen: u64,
    seq: u64,
    phase: String,
    message: String,
    detail: Option<ErrorDetail>,
    progress: Option<f64>,
    /// Active upload/restart (false for `waiting`)
    in_progress: bool,
    /// True once `daemon.shutdown` has been initiated and we are awaiting reconnect
    restarting: bool,
    /// Consecutive non-SSH reconnect errors while restarting (e.g. brief `hello` EOF while old daemon exits)
    restart_fails: u32,
    /// Host `config_ver` bound to this upgrade
    target_config_ver: u64,
    /// Only connections allocated after `daemon.shutdown` (`conn_id > restart_after_conn_id`) count as post-restart results
    restart_after_conn_id: u64,
    /// Cancel channel for aborting an in-flight waiting/upload/restart
    cancel: Option<tokio::sync::watch::Sender<bool>>,
}

#[derive(Default)]
struct UpgradeTracker {
    next_gen: u64,
    next_seq: u64,
    active: HashMap<String, ActiveUpgrade>,
}

impl UpgradeTracker {
    fn next_gen(&mut self) -> u64 {
        self.next_gen += 1;
        self.next_gen
    }

    fn next_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconnectOutcome {
    Done(u64),
    Error(&'static str, &'static str, u64),
    ClearWaiting(Option<u64>),
    KeepInProgress,
    KeepAndShutdownOld,
    None,
}

enum AttemptOutcome {
    Connected(Arc<RpcConn>, Value),
    Aborted,
}

const LEGACY_MEDIA_CACHE_MAX_ENTRIES: usize = 2;
const LEGACY_MEDIA_CACHE_MAX_BYTES: usize = 52 * 1024 * 1024;
const LEGACY_MEDIA_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

struct LegacyMediaEntry {
    token: String,
    content_type: String,
    data: Arc<Vec<u8>>,
    stored_at: Instant,
}

/// Bounded 2-entry LRU buffer for legacy remote daemons that lack byte-range `fs.read`, so
/// repeated browser `Range` probes (`bytes=0-1`, `bytes=0-`, moov tail seek) slice from memory
/// instead of re-downloading the whole file over SSH/Relay on every request.
#[derive(Default)]
struct LegacyMediaCache {
    entries: std::collections::VecDeque<LegacyMediaEntry>,
    total_bytes: usize,
}

impl LegacyMediaCache {
    fn purge_expired(&mut self) {
        let now = Instant::now();
        while let Some(front) = self.entries.front() {
            if now.duration_since(front.stored_at) > LEGACY_MEDIA_CACHE_TTL {
                if let Some(old) = self.entries.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(old.data.len());
                }
            } else {
                break;
            }
        }
    }

    fn get(&mut self, token: &str) -> Option<(Arc<Vec<u8>>, String)> {
        self.purge_expired();
        let idx = self.entries.iter().position(|e| e.token == token)?;
        let mut entry = self.entries.remove(idx)?;
        entry.stored_at = Instant::now();
        let res = (entry.data.clone(), entry.content_type.clone());
        self.entries.push_back(entry);
        Some(res)
    }

    fn insert(&mut self, token: String, content_type: String, data: Arc<Vec<u8>>) {
        self.purge_expired();
        if data.len() > LEGACY_MEDIA_CACHE_MAX_BYTES {
            return;
        }
        if let Some(idx) = self.entries.iter().position(|e| e.token == token) {
            if let Some(old) = self.entries.remove(idx) {
                self.total_bytes = self.total_bytes.saturating_sub(old.data.len());
            }
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= LEGACY_MEDIA_CACHE_MAX_ENTRIES
                || self.total_bytes + data.len() > LEGACY_MEDIA_CACHE_MAX_BYTES)
        {
            if let Some(old) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.data.len());
            }
        }
        self.total_bytes += data.len();
        self.entries.push_back(LegacyMediaEntry {
            token,
            content_type,
            data,
            stored_at: Instant::now(),
        });
    }
}

pub struct ClientHub {
    yi_agentd_dir: Option<PathBuf>,
    data_dir: PathBuf,
    settings: Mutex<ClientSettings>,
    session_cache: Arc<SessionCache>,
    sink: Sink,
    store: Mutex<HostStore>,
    conns: Mutex<HashMap<String, Arc<HostConn>>>,
    known: Arc<KnownHosts>,
    /// Platforms without a local yi-agentd, such as phones
    local_supported: bool,
    /// Monotonic connection id generator so post-restart reconnects are distinguishable from pre-restart handshakes
    conn_seq: AtomicU64,
    /// Hosts being upgraded (or waiting to upgrade): tracked by generation & monotonic seq
    upgrading: Mutex<UpgradeTracker>,
    /// Hosts already auto-upgraded during this run; if they still mismatch afterwards, don't retry, to avoid restart loops
    auto_tried: Mutex<HashSet<String>>,
    /// Port forwards, keyed by `<host id>/<port on the host>`
    forwards: Mutex<HashMap<String, Arc<Forward>>>,
    /// Ephemeral authenticated Chrome DevTools proxies, keyed by `<host id>/<session id>`
    devtools: Mutex<HashMap<String, Arc<DevToolsProxy>>>,
    /// File server for previewing HTML, media, and inline artifacts (see preview.rs)
    previews: crate::preview::Previews,
    /// Lazy loopback HTTP/1.1 Range server for streaming audio/video on custom-scheme (`ahfs://`) platforms
    media_http: tokio::sync::OnceCell<Arc<crate::preview_http::MediaHttpServer>>,
    /// Per-host concurrency cap (`Semaphore(2)`) for remote media Range fetches so scrubbing never starves `BulkLane::Io`
    media_sems: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
    /// Bounded 2-entry in-memory buffer for legacy remote daemons that lack byte-range `fs.read`
    legacy_media_cache: Mutex<LegacyMediaCache>,
    #[cfg(test)]
    test_cmd_hook: Mutex<Option<Arc<dyn Fn(&str, Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send>> + Send + Sync>>>,
    /// Local services of the desktop app (Notes, ...), see ext.rs
    exts: Mutex<Vec<Arc<dyn crate::ext::Extension>>>,
    /// Mobile power-saving & native notification behavior enabled
    mobile_mode: AtomicBool,
    /// Platform keeps a persistent background service alive when UI leaves foreground (Android)
    has_bg_service: AtomicBool,
    lifecycle: Mutex<LifecycleState>,
    adaptive_hb: Mutex<AdaptiveHeartbeat>,
    notify_hook: Mutex<Option<NotifyHook>>,
    cancel_notify_hook: Mutex<Option<CancelNotifyHook>>,
    status_summary_hook: Mutex<Option<StatusSummaryHook>>,
    settings_hook: Mutex<Option<SettingsHook>>,
    heartbeat_schedule_hook: Mutex<Option<HeartbeatScheduleHook>>,
}

/// Extract a structured JSON-RPC / application error code attached to an anyhow error chain, if any.
pub fn error_code(e: &anyhow::Error) -> Option<i32> {
    e.chain()
        .find_map(|cause| cause.downcast_ref::<yi_proto::AppError>())
        .map(|app| app.code)
}

/// Extract structured i18n error detail attached to an anyhow error chain, if any.
pub fn error_detail(e: &anyhow::Error) -> Option<yi_proto::ErrorDetail> {
    e.chain()
        .find_map(|cause| cause.downcast_ref::<yi_proto::AppError>())
        .and_then(|app| app.detail.clone())
}

/// Errors not worth retrying (they need the user to act)
fn fatal_code(err: &anyhow::Error, msg: &str) -> Option<&'static str> {
    // The relay or the computer explicitly rejected this device (removed, pairings reset, identity mismatch): reconnecting won't help, so don't keep retrying
    if error_code(err) == Some(error_codes::PAIRING_INVALID) {
        return Some("PAIRING_INVALID");
    }
    let lower = msg.to_ascii_lowercase();
    if [
        "(4403)",
        "(4410)",
        "re-pair",
        "pair again",
        "device identity verification failed",
        "not completed pairing",
        "pairing has not been completed",
        "outdated pairing",
        "outdated relay",
        "older version",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        return Some("PAIRING_INVALID");
    }
    [ssh::ERR_HOSTKEY_UNKNOWN, ssh::ERR_HOSTKEY_CHANGED, ssh::ERR_AUTH, ssh::ERR_KEY, "NO_YI_AGENTD_BINARY"]
        .into_iter()
        .find(|c| msg.starts_with(c))
}

fn proxy_source_detail(addr: String, src: yi_link::proxy::ProxySource) -> ErrorDetail {
    match src {
        yi_link::proxy::ProxySource::Manual => {
            ErrorDetail::new("proxy.detectedManual").param("addr", addr)
        }
        yi_link::proxy::ProxySource::Env(name) => ErrorDetail::new("proxy.detectedEnv")
            .param("addr", addr)
            .param("name", name),
        yi_link::proxy::ProxySource::System => {
            ErrorDetail::new("proxy.detectedSystem").param("addr", addr)
        }
    }
}

fn detected_proxy_detail() -> Option<ErrorDetail> {
    yi_link::proxy::describe_structured().map(|(addr, src)| proxy_source_detail(addr, src))
}

impl ClientHub {
    pub fn new(
        data_dir: PathBuf,
        yi_agentd_dir: Option<PathBuf>,
        local_supported: bool,
        sink: Sink,
    ) -> Arc<ClientHub> {
        Self::new_inner(data_dir, yi_agentd_dir, local_supported, sink, false, false, true, false)
    }

    pub fn new_mobile(
        data_dir: PathBuf,
        yi_agentd_dir: Option<PathBuf>,
        local_supported: bool,
        sink: Sink,
        has_bg_service: bool,
        initial_foreground: bool,
        initial_suspended: bool,
    ) -> Arc<ClientHub> {
        Self::new_inner(
            data_dir,
            yi_agentd_dir,
            local_supported,
            sink,
            true,
            has_bg_service,
            initial_foreground,
            initial_suspended,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_inner(
        data_dir: PathBuf,
        yi_agentd_dir: Option<PathBuf>,
        local_supported: bool,
        sink: Sink,
        mobile_mode: bool,
        has_bg_service: bool,
        initial_foreground: bool,
        initial_suspended: bool,
    ) -> Arc<ClientHub> {
        let _ = std::fs::create_dir_all(&data_dir);
        let settings = ClientSettings::load(&data_dir);
        if let Err(e) = settings.apply() {
            eprintln!("invalid client settings, ignored: {e:#}");
        }
        let mut store = HostStore::load(&data_dir);
        let mut store_dirty = false;
        // Local hosts are built-in and non-editable; normalize any legacy localized name persisted in hosts.json.
        for h in &mut store.hosts {
            if h.kind == HostKind::Local && h.name != "Local" {
                h.name = "Local".into();
                store_dirty = true;
            }
        }
        if local_supported && !store.hosts.iter().any(|h| h.kind == HostKind::Local) {
            store.upsert(HostConfig {
                id: "local".into(),
                name: "Local".into(),
                kind: HostKind::Local,
                ssh: None,
                pairing: None,
                auto_connect: true,
                install_service: false,
                remote_os: None,
                remote_arch: None,
                relay_share: false,
                via_host_id: None,
                target_id: None,
            });
            store_dirty = true;
        }
        if store_dirty {
            let _ = store.save();
        }
        let lc = LifecycleState {
            foreground: initial_foreground,
            suspended: initial_suspended,
            background_since: (!initial_foreground).then(Instant::now),
            ..LifecycleState::default()
        };
        let session_cache = Arc::new(SessionCache::open(&data_dir, settings.session_cache.max_bytes()));
        let hub = Arc::new(ClientHub {
            yi_agentd_dir,
            data_dir: data_dir.clone(),
            settings: Mutex::new(settings),
            session_cache,
            sink,
            store: Mutex::new(store),
            conns: Mutex::new(HashMap::new()),
            known: Arc::new(KnownHosts {
                app_file: data_dir.join("known_hosts"),
                approved: Mutex::new(HashMap::new()),
            }),
            local_supported,
            conn_seq: AtomicU64::new(0),
            upgrading: Mutex::new(UpgradeTracker::default()),
            auto_tried: Mutex::new(HashSet::new()),
            forwards: Mutex::new(HashMap::new()),
            devtools: Mutex::new(HashMap::new()),
            previews: Default::default(),
            media_http: tokio::sync::OnceCell::new(),
            media_sems: Mutex::new(HashMap::new()),
            legacy_media_cache: Mutex::new(LegacyMediaCache::default()),
            #[cfg(test)]
            test_cmd_hook: Mutex::new(None),
            exts: Mutex::new(Vec::new()),
            mobile_mode: AtomicBool::new(mobile_mode),
            has_bg_service: AtomicBool::new(has_bg_service),
            lifecycle: Mutex::new(lc),
            adaptive_hb: Mutex::new(AdaptiveHeartbeat::default()),
            notify_hook: Mutex::new(None),
            cancel_notify_hook: Mutex::new(None),
            status_summary_hook: Mutex::new(None),
            settings_hook: Mutex::new(None),
            heartbeat_schedule_hook: Mutex::new(None),
        });
        let auto: Vec<String> = hub
            .store
            .lock()
            .unwrap()
            .hosts
            .iter()
            .filter(|h| h.auto_connect)
            .map(|h| h.id.clone())
            .collect();
        for id in auto {
            hub.clone().ensure_loop(&id, None);
        }
        hub
    }

    fn emit(&self, v: Value) {
        (self.sink)(v);
    }

    #[cfg(test)]
    pub(crate) fn add_test_local_host(&self) {
        let mut store = self.store.lock().unwrap();
        store.upsert(HostConfig {
            id: "local".into(),
            name: "Local".into(),
            kind: HostKind::Local,
            ssh: None,
            pairing: None,
            auto_connect: false,
            install_service: false,
            remote_os: None,
            remote_arch: None,
            relay_share: false,
            via_host_id: None,
            target_id: None,
        });
    }

    #[cfg(test)]
    pub(crate) fn set_test_cmd_hook(
        &self,
        f: Arc<dyn Fn(&str, Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send>> + Send + Sync>,
    ) {
        *self.test_cmd_hook.lock().unwrap() = Some(f);
    }

    /// Push an event to the frontend (extensions use it for `notes.changed` and the like).
    /// The local daemon passes it on to phones and yi-web controlling this app (`client.event`)
    pub fn emit_event(&self, v: Value) {
        let rpc = self.conns.lock().unwrap().get(LOCAL_ID).and_then(|c| c.rpc());
        let has_ext = !self.exts.lock().unwrap().is_empty();
        if let (Some(rpc), true, Ok(rt)) = (rpc, has_ext, tokio::runtime::Handle::try_current()) {
            let ev = v.clone();
            rt.spawn(async move {
                let _ = rpc.call("client.event", json!({"event": ev})).await;
            });
        }
        self.emit(v);
    }

    /// Plug in a local service of the desktop app. Multiple extensions share one desktop identity; hosts already
    /// connected learn this client's identity as soon as the first extension registers.
    pub fn add_extension(self: &Arc<Self>, ext: Arc<dyn crate::ext::Extension>) {
        let first = {
            let mut g = self.exts.lock().unwrap();
            let was_empty = g.is_empty();
            g.push(ext);
            was_empty
        };
        if !first {
            return;
        }
        let rpcs: Vec<(String, Arc<RpcConn>)> = self
            .conns
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, c)| c.rpc().map(|r| (id.clone(), r)))
            .collect();
        for (_, rpc) in rpcs {
            let me = self.clone();
            tokio::spawn(async move { me.client_hello(&rpc).await });
        }
    }

    /// Backwards-compatible alias for [`Self::add_extension`].
    pub fn set_extension(self: &Arc<Self>, ext: Arc<dyn crate::ext::Extension>) {
        self.add_extension(ext);
    }

    pub fn extension(&self) -> Option<Arc<dyn crate::ext::Extension>> {
        self.exts.lock().unwrap().first().cloned()
    }

    pub fn client_identity(&self) -> Option<crate::ext::Identity> {
        self.exts.lock().unwrap().first().map(|e| e.identity())
    }

    /// Tell a host who we are, so it can relay client MCP calls here. Older daemons don't know the method
    async fn client_hello(&self, rpc: &RpcConn) {
        if let Some(me) = self.client_identity() {
            let _ = rpc
                .call("client.hello", json!({"clientId": me.client_id, "kind": me.kind, "name": me.name}))
                .await;
        }
    }

    /// Whether a host is connected right now
    pub fn connected(&self, id: &str) -> bool {
        self.conns
            .lock()
            .unwrap()
            .get(id)
            .and_then(|c| c.rpc())
            .is_some_and(|r| !r.is_closed())
    }

    /// Host id -> display name
    pub fn host_names(&self) -> HashMap<String, String> {
        self.store.lock().unwrap().hosts.iter().map(|h| (h.id.clone(), h.name.clone())).collect()
    }

    /// Call a method on a host (same as the frontend's `rpc` command)
    pub async fn host_rpc(&self, id: &str, method: &str, params: Value) -> Result<Value> {
        self.rpc(id, method, params).await
    }

    fn conn(&self, id: &str) -> Arc<HostConn> {
        self.conns
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    pub fn set_notify_hook(&self, hook: NotifyHook) {
        *self.notify_hook.lock().unwrap() = Some(hook);
    }

    pub fn set_cancel_notify_hook(&self, hook: CancelNotifyHook) {
        *self.cancel_notify_hook.lock().unwrap() = Some(hook);
    }

    pub fn set_status_summary_hook(&self, hook: StatusSummaryHook) {
        *self.status_summary_hook.lock().unwrap() = Some(hook);
    }

    pub fn set_settings_hook(&self, hook: SettingsHook) {
        *self.settings_hook.lock().unwrap() = Some(hook);
    }

    pub fn set_heartbeat_schedule_hook(&self, hook: HeartbeatScheduleHook) {
        *self.heartbeat_schedule_hook.lock().unwrap() = Some(hook);
    }

    pub fn enable_mobile_mode(&self) {
        self.mobile_mode.store(true, Ordering::Release);
    }

    pub fn status_summary(&self) -> (usize, usize) {
        let hosts = self.store.lock().unwrap().hosts.clone();
        let mut connected = 0usize;
        let mut auto_total = 0usize;
        for h in &hosts {
            if !self.local_supported && h.kind == HostKind::Local {
                continue;
            }
            if h.auto_connect {
                auto_total += 1;
            }
            if self.connected(&h.id) {
                connected += 1;
            }
        }
        (connected, auto_total.max(connected))
    }

    fn stream_policy(&self) -> yi_link::HeartbeatPolicy {
        if !self.mobile_mode.load(Ordering::Acquire) {
            return yi_link::HeartbeatPolicy::default();
        }
        let fg = self.lifecycle.lock().unwrap().foreground;
        if fg {
            yi_link::HeartbeatPolicy {
                interval: Some(Duration::from_secs(25)),
                pong_timeout: Duration::from_secs(15),
            }
        } else {
            // In mobile background, AlarmManager drives low-frequency probes so Tokio timers never wake the radio.
            yi_link::HeartbeatPolicy {
                interval: None,
                pong_timeout: Duration::from_secs(15),
            }
        }
    }

    fn apply_stream_policy_all(&self) {
        let policy = self.stream_policy();
        let list: Vec<Arc<HostConn>> = self.conns.lock().unwrap().values().cloned().collect();
        for c in list {
            if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                ctrl.set_policy(policy);
            }
        }
    }

    fn is_reconnect_paused(&self) -> bool {
        let lc = self.lifecycle.lock().unwrap();
        lc.suspended || !lc.network_available
    }

    pub fn sync_heartbeat_schedule(&self) {
        if !self.mobile_mode.load(Ordering::Acquire) {
            return;
        }
        let secs = {
            let lc = self.lifecycle.lock().unwrap();
            if lc.foreground || lc.suspended || !lc.network_available {
                0
            } else {
                let elapsed = lc.background_since.map_or(0, |t| t.elapsed().as_secs());
                self.adaptive_hb.lock().unwrap().current_secs(&lc.network_kind, elapsed)
            }
        };
        self.schedule_heartbeat_hook(secs);
    }

    fn schedule_heartbeat_hook(&self, secs: u64) {
        if let Some(hook) = self.heartbeat_schedule_hook.lock().unwrap().clone() {
            hook(secs);
        }
    }

    fn set_status(&self, id: &str, v: Value) {
        let mut v = v;
        v["type"] = json!("host.status");
        v["hostId"] = json!(id);
        let conn = self.conn(id);
        let has_hello = v.get("hello").is_some_and(Value::is_object);
        *conn.status.lock().unwrap() = v.clone();
        if has_hello {
            conn.bump_agents_ver();
        }
        let exts: Vec<Arc<dyn crate::ext::Extension>> = self.exts.lock().unwrap().clone();
        for ext in exts {
            ext.host_status(id, &v);
        }
        self.emit(v);
        if let Some(hook) = self.status_summary_hook.lock().unwrap().clone() {
            let (connected, total) = self.status_summary();
            hook(connected, total);
        }
    }

    fn host(&self, id: &str) -> Result<HostConfig> {
        self.store
            .lock()
            .unwrap()
            .get(id)
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "host.notFound",
                    format!("Host not found: {id}"),
                )
                .param("id", id)
                .into()
            })
    }

    /// Relay hosts already paired with device `device`, together with their pairing credentials; if there are several, prefer `prefer`, the one being edited
    fn paired_with(&self, device: &str, prefer: &str) -> Option<(HostConfig, yi_link::Credential)> {
        let st = self.store.lock().unwrap();
        let mut found: Vec<(HostConfig, yi_link::Credential)> = st
            .hosts
            .iter()
            .filter(|h| h.kind == HostKind::Relay)
            .filter_map(|h| {
                let c = yi_link::Credential::parse(h.pairing.as_deref()?).ok()?;
                (c.device == device).then(|| (h.clone(), c))
            })
            .collect();
        found.sort_by_key(|(h, _)| h.id != prefer);
        found.into_iter().next()
    }
}

const REDACTED: &str = "********";

/// Config sent to the frontend carries no plaintext passwords / private keys / pairing keys
fn redact(h: &HostConfig) -> HostConfig {
    let mut h = h.clone();
    if let Some(s) = h.ssh.as_mut() {
        for f in [&mut s.password, &mut s.passphrase, &mut s.key_text] {
            if !f.is_empty() {
                *f = REDACTED.into();
            }
        }
    }
    if h.pairing.is_some() {
        h.pairing = Some(REDACTED.into());
    }
    h
}

/// This machine's name reported to the computer when pairing, shown in its "Paired devices"
pub fn device_name() -> String {
    if cfg!(target_os = "android") {
        return "Android Phone".into();
    }
    let h = gethostname::gethostname().to_string_lossy().to_string();
    if h.is_empty() || h == "localhost" { "Unnamed Device".into() } else { h }
}

/// Advance a cached subscription watermark only across contiguous sequences, explicit clear resets,
/// or rewind events whose truncated range begins at or before `cur + 1`.
pub(crate) fn advance_sub_seq(cur: i64, seq: i64, kind: Option<&str>, to_seq: Option<i64>) -> i64 {
    if kind == Some("cleared") {
        cur.max(seq)
    } else if kind == Some("rewound") && to_seq.is_some_and(|t| t > 0 && cur >= t - 1) {
        cur.max(seq)
    } else if seq == cur + 1 {
        seq
    } else {
        cur
    }
}
