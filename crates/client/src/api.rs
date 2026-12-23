//! ClientHub: the frontend's single entry point. Tauri commands and the web mode's WebSocket all go to `call`,
//! and events are pushed to the frontend through `Sink`.
//!
//! Events pushed to the frontend:
//! - `{"type":"host.status","hostId","status":"connecting|connected|disconnected|error","error"?,"errorDetail"?,"code"?,"hello"?,"versionMismatch"?}`
//! - `{"type":"deploy","hostId","message","detail"?}` deployment progress
//! - `{"type":"upgrade","hostId","phase","message","detail"?,"progress"?,"seq"}` daemon upgrade progress
//! - `{"type":"notification","hostId","method","params"}` yi-agentd notifications forwarded as is;
//!   the backlog replayed after a reconnect is pushed with method = "session.backlog" (params = the session.subscribe result + sessionId)

use crate::deploy;
use crate::devtools::DevToolsProxy;
use crate::forward::{self, Forward};
use crate::hosts::{HostConfig, HostKind, HostStore};
use crate::rpc::RpcConn;
use crate::session_cache::{CachedSessionSnapshot, SessionCache};
use crate::settings::ClientSettings;
use crate::ssh::{self, KnownHosts, SshSession};
use anyhow::{bail, Result};
use yi_proto::{error_codes, AppError, ErrorDetail, Notification, DAEMON_VERSION};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{oneshot, Notify, Semaphore};
use tokio::time::Instant;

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

/// Session-history read methods routed to the prewarmed `Session` bulk lane.
const SESSION_BULK_METHODS: &[&str] = &[
    "session.history",
    "session.userMessages",
    "session.taskEvents",
    "search.sessions",
    "search.messages",
];

/// File/git/CLI-history bulk methods routed to the lazy `Io` bulk lane.
const IO_BULK_METHODS: &[&str] = &[
    "history.read",
    "history.list",
    "fs.read",
    "fs.readNotebook",
    "fs.readNotebookOutput",
    "fs.grep",
    "nav.references",
    "git.changes",
    "git.show",
    "git.blob",
    "git.branchDiff",
    "git.refDiff",
    "git.reviewScope",
];

fn bulk_lane_for(method: &str) -> Option<BulkLane> {
    if SESSION_BULK_METHODS.contains(&method) {
        Some(BulkLane::Session)
    } else if IO_BULK_METHODS.contains(&method) {
        Some(BulkLane::Io)
    } else {
        None
    }
}

/// Pure read-only methods on v2 daemons whose replies can pass through `ClientHub` as a
/// pre-serialized `Box<RawValue>` without building an intermediate `serde_json::Value` tree.
fn is_v2_raw_passthrough_method(method: &str) -> bool {
    matches!(
        method,
        "session.history"
            | "session.userMessages"
            | "session.taskEvents"
            | "search.sessions"
            | "search.messages"
            | "history.list"
            | "history.read"
            | "fs.read"
            | "fs.readNotebook"
            | "fs.readNotebookOutput"
            | "fs.list"
            | "fs.grep"
            | "fs.search"
            | "git.changes"
            | "git.show"
            | "git.blob"
            | "git.branchDiff"
            | "git.refDiff"
            | "git.reviewScope"
            | "nav.references"
    )
}

#[derive(serde::Deserialize, serde::Serialize)]
struct SubscribeRawEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    info: Option<Box<RawValue>>,
    #[serde(default)]
    events: Vec<Box<RawValue>>,
    #[serde(rename = "hasMore", default, skip_serializing_if = "Option::is_none")]
    has_more: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset: Option<bool>,
    #[serde(rename = "serverNow", default, skip_serializing_if = "Option::is_none")]
    server_now: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal: Option<Box<RawValue>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryRawEnvelope {
    #[serde(default)]
    events: Vec<Box<RawValue>>,
    #[serde(default)]
    has_more: bool,
}

#[derive(serde::Deserialize)]
struct InfoLastSeqOnly {
    #[serde(rename = "lastSeq", default)]
    last_seq: Option<i64>,
}

#[derive(serde::Deserialize)]
struct EventSeqOnly {
    #[serde(default)]
    seq: i64,
}

#[derive(serde::Deserialize)]
struct EventSeqKindOnly {
    #[serde(default)]
    seq: i64,
    #[serde(default)]
    kind: String,
}

fn raw_event_seq(ev: &RawValue) -> i64 {
    serde_json::from_str::<EventSeqOnly>(ev.get()).map(|e| e.seq).unwrap_or(0)
}

/// Extract maximum `seq` from a `RawValue` event list without constructing `serde_json::Value`.
/// Events returned by `yi-agentd` are strictly ascending by `seq`, so checking ends is O(1);
/// falls back to a full scan only if ends are out of order (e.g. synthetic test input).
#[derive(serde::Deserialize)]
struct SubscribeMetaOnly {
    #[serde(default)]
    events: Vec<EventSeqOnly>,
    #[serde(default)]
    reset: Option<bool>,
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// O(1) fast extraction of `(max_seq, reset)` from canonical `yi-agentd` `session.subscribe`
/// responses ending with optional `,"reset":<bool>` immediately before `,"maxSeq":<i64>}`
/// without scanning `events`, `live`, or `terminal` payloads.
fn try_extract_subscribe_tail_meta(raw: &str) -> Option<(i64, bool)> {
    let body = raw.strip_suffix('}')?;
    let max_start = floor_char_boundary(body, body.len().saturating_sub(48));
    let max_tail = &body[max_start..];
    let rel = max_tail.rfind(",\"maxSeq\":")?;
    let max_seq: i64 = max_tail[rel + ",\"maxSeq\":".len()..].parse().ok()?;
    let before_max = &body[..max_start + rel];
    let reset = before_max.ends_with(",\"reset\":true");
    Some((max_seq, reset))
}

const SUBSCRIBE_OFFLOAD_BYTES: usize = 64 * 1024;

async fn extract_subscribe_meta_async(raw: String) -> Result<(String, i64, bool)> {
    if let Some((max_seq, reset)) = try_extract_subscribe_tail_meta(&raw) {
        return Ok((raw, max_seq, reset));
    }
    if raw.len() > SUBSCRIBE_OFFLOAD_BYTES {
        let res = tokio::task::spawn_blocking(move || {
            let meta = serde_json::from_str::<SubscribeMetaOnly>(&raw)
                .map(|m| {
                    let max_seq = m.events.iter().map(|e| e.seq).max().unwrap_or(0);
                    (max_seq, m.reset == Some(true))
                })
                .unwrap_or((0, false));
            (raw, meta.0, meta.1)
        })
        .await?;
        return Ok(res);
    }
    let meta = serde_json::from_str::<SubscribeMetaOnly>(&raw)
        .map(|m| {
            let max_seq = m.events.iter().map(|e| e.seq).max().unwrap_or(0);
            (max_seq, m.reset == Some(true))
        })
        .unwrap_or((0, false));
    Ok((raw, meta.0, meta.1))
}

async fn parse_json_offload<T: serde::de::DeserializeOwned + Send + 'static>(raw: String) -> Result<T> {
    if raw.len() > SUBSCRIBE_OFFLOAD_BYTES {
        Ok(tokio::task::spawn_blocking(move || serde_json::from_str::<T>(&raw)).await??)
    } else {
        Ok(serde_json::from_str::<T>(&raw)?)
    }
}

async fn serialize_subscribe_offload(sub: SubscribeRawEnvelope) -> Result<String> {
    let approx_bytes: usize = sub.events.iter().map(|e| e.get().len()).sum();
    if approx_bytes > SUBSCRIBE_OFFLOAD_BYTES {
        Ok(tokio::task::spawn_blocking(move || serde_json::to_string(&sub)).await??)
    } else {
        Ok(serde_json::to_string(&sub)?)
    }
}

/// O(1) zero-parse splitter for canonical `yi-agentd` `session.history` replies of the shape
/// `{"events":[...],"hasMore":<bool>,"maxSeq":<i64>}`. Returns `(events_array_slice, has_more, max_seq)`.
fn split_history_fast(raw: &str) -> Option<(&str, bool, i64)> {
    if !raw.starts_with("{\"events\":[") {
        return None;
    }
    let body = raw.strip_suffix('}')?;
    let search_from = floor_char_boundary(body, body.len().saturating_sub(64));
    let rel = body[search_from..].rfind("],\"hasMore\":")?;
    let arr_end = search_from + rel + 1;
    let tail = &body[arr_end + ",\"hasMore\":".len()..];
    let (has_more, rest) = if let Some(r) = tail.strip_prefix("true") {
        (true, r)
    } else if let Some(r) = tail.strip_prefix("false") {
        (false, r)
    } else {
        return None;
    };
    let max_seq: i64 = rest.strip_prefix(",\"maxSeq\":")?.parse().ok()?;
    let events_slice = &raw["{\"events\":".len()..arr_end];
    Some((events_slice, has_more, max_seq))
}

/// Splice a borrowed `[...]` events JSON array into a small `SubscribeRawEnvelope` into a single
/// contiguous `String` without parsing or re-validating `events_array_json`.
fn build_merged_subscribe_json(
    sub: &SubscribeRawEnvelope,
    events_array_json: &str,
    has_more: bool,
    max_seq: i64,
) -> String {
    use std::fmt::Write as _;
    let extra = sub.info.as_deref().map_or(0, |v| v.get().len())
        + sub.live.as_deref().map_or(0, |v| v.get().len())
        + sub.terminal.as_deref().map_or(0, |v| v.get().len());
    let mut out = String::with_capacity(events_array_json.len() + extra + 128);
    out.push('{');
    let mut need_comma = false;
    if let Some(info) = sub.info.as_deref() {
        out.push_str("\"info\":");
        out.push_str(info.get());
        need_comma = true;
    }
    if need_comma {
        out.push(',');
    }
    out.push_str("\"events\":");
    out.push_str(events_array_json);
    let _ = write!(&mut out, ",\"hasMore\":{has_more}");
    if let Some(now) = sub.server_now {
        let _ = write!(&mut out, ",\"serverNow\":{now}");
    }
    if let Some(live) = sub.live.as_deref() {
        out.push_str(",\"live\":");
        out.push_str(live.get());
    }
    if let Some(term) = sub.terminal.as_deref() {
        out.push_str(",\"terminal\":");
        out.push_str(term.get());
    }
    // Emit `reset` immediately before trailing `maxSeq` so `try_extract_subscribe_tail_meta`
    // can check an exact anchored suffix regardless of `live`/`terminal` size.
    if let Some(reset) = sub.reset {
        let _ = write!(&mut out, ",\"reset\":{reset}");
    }
    let _ = write!(&mut out, ",\"maxSeq\":{max_seq}}}");
    out
}

fn raw_events_max_seq(events: &[Box<RawValue>]) -> i64 {
    match events {
        [] => 0,
        [only] => raw_event_seq(only),
        [first, .., last] => {
            let f = raw_event_seq(first);
            let l = raw_event_seq(last);
            if l >= f {
                l
            } else {
                events.iter().map(|e| raw_event_seq(e)).max().unwrap_or(0)
            }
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

    /// Like [`Self::call`], but returns a pre-serialized JSON `String` so large read-only
    /// v2 RPC responses (`session.subscribe`, `session.history`, `session.userMessages`, `history.*`,
    /// `fs.*`, `git.*`, etc.) flow straight from `yi-agentd` to Tauri / `yi-web` without intermediate
    /// `serde_json::Value` DOM parsing or re-serialization.
    pub async fn call_raw(self: &Arc<Self>, cmd: &str, args: Value) -> Result<String> {
        if cmd == "rpc" {
            let id = args["id"]
                .as_str()
                .or(args["hostId"].as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: hostId",
                    )
                    .param("param", "hostId")
                })?;
            let method = args["method"].as_str().ok_or_else(|| {
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "common.missingParam",
                    "Missing parameter: method",
                )
                .param("param", "method")
            })?;
            let params = args["params"].clone();
            return self.rpc_raw(&id, method, params).await;
        }
        let v = self.call(cmd, args).await?;
        Ok(serde_json::to_string(&v)?)
    }

    pub async fn call(self: &Arc<Self>, cmd: &str, args: Value) -> Result<Value> {
        let id = || -> Result<String> {
            args["id"]
                .as_str()
                .or(args["hostId"].as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: hostId",
                    )
                    .param("param", "hostId")
                    .into()
                })
        };
        Ok(match cmd {
            "hosts.list" => {
                let hosts = self.store.lock().unwrap().hosts.clone();
                let list: Vec<Value> = hosts
                    .into_iter()
                    .map(|h| {
                        let mut status = self.conn(&h.id).status.lock().unwrap().clone();
                        if status.is_null() {
                            status = json!({ "status": "disconnected" });
                        }
                        json!({ "config": redact(&h), "status": status })
                    })
                    .collect();
                let (upgrades, upgrade_seq) = self.active_upgrades_snapshot();
                json!({
                    "hosts": list,
                    "localSupported": self.local_supported,
                    "upgrades": upgrades,
                    "upgradeSeq": upgrade_seq,
                })
            }
            "hosts.save" => {
                let mut h: HostConfig = serde_json::from_value(args["host"].clone())?;
                if h.kind == HostKind::Local {
                    h.name = "Local".into();
                }
                // The frontend gets a redacted config; restore masked SSH secrets only when `(kind, host, port, user, jump_host_id)`
                // are unchanged so a modified endpoint or jump path cannot transplant stored credentials.
                if let Ok(old) = self.host(&h.id) {
                    if let (Some(new), Some(old_ssh)) = (h.ssh.as_mut(), old.ssh.as_ref()) {
                        let same_endpoint = h.kind == old.kind
                            && new.host == old_ssh.host
                            && new.port == old_ssh.port
                            && new.user == old_ssh.user
                            && new.jump_host_id == old_ssh.jump_host_id;
                        for (field, n, o) in [
                            ("password", &mut new.password, &old_ssh.password),
                            ("passphrase", &mut new.passphrase, &old_ssh.passphrase),
                            ("keyText", &mut new.key_text, &old_ssh.key_text),
                        ] {
                            if n == REDACTED {
                                if !same_endpoint {
                                    return Err(AppError::coded(
                                        error_codes::INVALID_PARAMS,
                                        "common.invalidParam",
                                        format!(
                                            "SSH target changed; please re-enter {field} instead of submitting a masked value"
                                        ),
                                    )
                                    .param("param", field)
                                    .into());
                                }
                                *n = o.clone();
                            }
                        }
                    }
                    if h.kind == old.kind && h.pairing.as_deref() == Some(REDACTED) {
                        h.pairing = old.pairing.clone();
                    }
                }
                if h.kind == HostKind::Relay {
                    let uri = h.pairing.clone().unwrap_or_default();
                    // A freshly pasted / scanned pairing link: complete pairing first; what's saved is the pairing credential (including this device's own private key)
                    let cred = if uri.trim().starts_with("yiconsole://pair?") {
                        let offer = yi_link::PairOffer::parse(&uri)?;
                        let me = args["clientName"].as_str().map(str::to_string).filter(|s| !s.trim().is_empty()).unwrap_or_else(device_name);
                        // Already paired with this computer: keep the existing identity and host entry; re-pairing is an update, so neither side gets a duplicate
                        let prev = self.paired_with(&offer.device, &h.id);
                        let cred = yi_link::client_pair(&offer, &me, prev.as_ref().map(|(_, c)| c.me.clone())).await?;
                        if let Some((old, _)) = prev {
                            h.id = old.id;
                            if h.name.trim().is_empty() {
                                h.name = old.name;
                            }
                            h.remote_os = h.remote_os.or(old.remote_os);
                            h.remote_arch = h.remote_arch.or(old.remote_arch);
                        }
                        cred
                    } else {
                        yi_link::Credential::parse(&uri)?
                    };
                    if h.name.trim().is_empty() {
                        h.name = cred.name.clone();
                    }
                    h.pairing = Some(cred.to_uri());
                }
                let (h, affected) = {
                    let mut st = self.store.lock().unwrap();
                    let old = if h.id.is_empty() { None } else { st.get(&h.id) };
                    let h = st.upsert(h);
                    st.save()?;
                    let conn_changed = old
                        .as_ref()
                        .is_some_and(|o| o.kind != h.kind || o.ssh != h.ssh || o.pairing != h.pairing);
                    let mut affected = Vec::new();
                    if conn_changed {
                        affected.push(h.id.clone());
                        for other in &st.hosts {
                            if other.id != h.id && other.ssh.as_ref().is_some_and(|t| t.jump_host_id == h.id) {
                                affected.push(other.id.clone());
                            }
                        }
                    }
                    (h, affected)
                };
                for aid in affected {
                    let conn = self.conn(&aid);
                    conn.config_ver.fetch_add(1, Ordering::SeqCst);
                    self.auto_tried.lock().unwrap().remove(&aid);
                    self.cancel_upgrade(&aid);
                    if conn.running.load(Ordering::SeqCst) {
                        conn.kick.notify_waiters();
                    }
                }
                tokio::spawn(self.clone().sync_proxy_hosts());
                json!(redact(&h))
            }
            "hosts.delete" => {
                let id = id()?;
                let via: Vec<String> = self
                    .store
                    .lock()
                    .unwrap()
                    .hosts
                    .iter()
                    .filter(|h| h.via_host_id.as_deref() == Some(id.as_str()))
                    .map(|h| h.id.clone())
                    .collect();
                for x in via.iter().chain(std::iter::once(&id)) {
                    self.disconnect(x).await;
                    self.conns.lock().unwrap().remove(x);
                    self.auto_tried.lock().unwrap().remove(x);
                }
                {
                    let mut st = self.store.lock().unwrap();
                    for x in via.iter().chain(std::iter::once(&id)) {
                        st.remove(x);
                    }
                    st.save()?;
                }
                self.forwards
                    .lock()
                    .unwrap()
                    .retain(|_, f| !via.iter().chain(std::iter::once(&id)).any(|x| *x == f.info.lock().unwrap().host_id));
                let removed_ids: Vec<String> = via.into_iter().chain(std::iter::once(id)).collect();
                let sc = self.session_cache.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for x in &removed_ids {
                        let _ = sc.delete_host(x);
                    }
                })
                .await;
                tokio::spawn(self.clone().sync_proxy_hosts());
                Value::Null
            }
            // Recognize a link pasted by the user and preview it in the UI; keys and tokens are never returned
            "relay.parseLink" => {
                let uri = args["uri"].as_str().unwrap_or("").trim();
                if uri.starts_with("yiconsole://pair?") {
                    let p = yi_link::PairOffer::parse(uri)?;
                    json!({ "kind": "pair", "name": p.name, "device": p.device, "url": p.relay, "pinned": !p.fp.is_empty() })
                } else {
                    let a = yi_link::RelayAccess::parse(uri)?;
                    json!({ "kind": "relay", "url": a.url, "pinned": !a.fp.is_empty(), "hasInvite": !a.invite.is_empty() })
                }
            }
            // Relay servers used by saved relay devices (deduplicated), for one-click reuse in "enable relay on this machine"
            "relay.known" => {
                let hosts = self.store.lock().unwrap().hosts.clone();
                let mut seen = std::collections::HashSet::new();
                let list: Vec<Value> = hosts
                    .iter()
                    .filter(|h| h.kind == HostKind::Relay)
                    .filter_map(|h| Some((h, yi_link::Credential::parse(h.pairing.as_deref()?).ok()?)))
                    .filter(|(_, p)| seen.insert((p.relay.clone(), p.fp.clone())))
                    .map(|(h, p)| json!({ "hostId": h.id, "name": h.name, "url": p.relay }))
                    .collect();
                json!(list)
            }
            // Enable the same relay on the target host as a saved relay device: ask that computer to get a one-time invite from the relay
            // (the relay must have --device-invites); the invite link only passes through here and never reaches the UI
            "relay.reuse" => {
                let target = id()?;
                let from = args["fromHostId"].as_str().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: fromHostId",
                    )
                    .param("param", "fromHostId")
                })?;
                let src = self.host(from)?;
                let src_rpc = self.conn(from).rpc();
                let src_rpc = src_rpc.ok_or_else(|| {
                    AppError::disconnected(
                        "host.namedNotConnectedConnectFirst",
                        format!("{} is not connected; connect to it first and try again", src.name),
                    )
                    .param("name", src.name.clone())
                })?;
                let inv = src_rpc.call("relay.invite", json!({})).await?;
                let link = inv["link"]
                    .as_str()
                    .ok_or_else(|| {
                        AppError::unsupported(
                            "host.daemonTooOld",
                            format!("yi-agentd on {} is too old", src.name),
                        )
                        .param("name", src.name.clone())
                    })?
                    .to_string();
                let rpc = self.conn(&target).rpc();
                let rpc = rpc.ok_or_else(|| {
                    AppError::disconnected("host.notConnected", "Host is not connected")
                })?;
                rpc.call("relay.configure", json!({ "link": link, "enabled": true })).await?
            }
            // ---------- Port forwarding ----------
            // {id, port, localPort?, label?} -> ForwardInfo; returned directly if already forwarding
            "ports.forward" => {
                let id = id()?;
                let port = args["port"]
                    .as_u64()
                    .filter(|p| (1..=65535).contains(p))
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "forward.invalidPort",
                            "Invalid port",
                        )
                    })? as u16;
                let key = format!("{id}/{port}");
                if let Some(f) = self.forwards.lock().unwrap().get(&key) {
                    return Ok(json!(f.snapshot()));
                }
                let h = self.host(&id)?;
                let label = args["label"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                let f = if h.kind == HostKind::Local {
                    Arc::new(forward::direct(&id, port, label))
                } else {
                    let me = Arc::downgrade(self);
                    let hid = id.clone();
                    let open: forward::Opener = Arc::new(move || {
                        let me = me.clone();
                        let hid = hid.clone();
                        Box::pin(async move {
                            let me = me.upgrade().ok_or_else(|| {
                                AppError::disconnected("client.closed", "Client is closed")
                            })?;
                            me.open_port(&hid, port).await
                        })
                    });
                    let local = args["localPort"].as_u64().map(|p| p as u16);
                    forward::start(&id, port, local, label, open).await?
                };
                let snap = f.snapshot();
                self.forwards.lock().unwrap().insert(key, f);
                self.emit(json!({"type": "ports.changed"}));
                json!(snap)
            }
            "ports.unforward" => {
                let id = id()?;
                let port = args["port"].as_u64().unwrap_or(0);
                self.forwards.lock().unwrap().remove(&format!("{id}/{port}"));
                self.emit(json!({"type": "ports.changed"}));
                Value::Null
            }
            // {id?} -> [ForwardInfo]: lists all without id
            "ports.forwards" => {
                let only = args["id"].as_str().or(args["hostId"].as_str()).map(str::to_string);
                let mut v: Vec<_> = self
                    .forwards
                    .lock()
                    .unwrap()
                    .values()
                    .map(|f| f.snapshot())
                    .filter(|f| only.as_deref().is_none_or(|h| h == f.host_id))
                    .collect();
                v.sort_by(|a, b| (&a.host_id, a.port).cmp(&(&b.host_id, b.port)));
                json!(v)
            }
            // {id, sessionId} -> {url}: opens a short-lived authenticated local proxy for CDP DevTools
            "browser.devtools.open" => {
                let id = id()?;
                let sid = args["sessionId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing parameter: sessionId",
                        )
                        .param("param", "sessionId")
                    })?
                    .to_string();
                let info = self.rpc(&id, yi_proto::methods::BROWSER_SESSION_DEVTOOLS, json!({ "sessionId": sid })).await?;
                let port = info["port"]
                    .as_u64()
                    .filter(|p| (1..=65535).contains(p))
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "devtools.invalidPort",
                            "Invalid DevTools port",
                        )
                    })? as u16;
                let target_id = info["targetId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "devtools.missingTargetId",
                            "Missing DevTools target ID",
                        )
                    })?
                    .to_string();
                let me = Arc::downgrade(self);
                let hid = id.clone();
                let open: forward::Opener = Arc::new(move || {
                    let me = me.clone();
                    let hid = hid.clone();
                    Box::pin(async move {
                        let me = me.upgrade().ok_or_else(|| {
                            AppError::disconnected("client.closed", "Client is closed")
                        })?;
                        me.open_port(&hid, port).await
                    })
                });
                let proxy = DevToolsProxy::start(port, target_id, open).await?;
                let url = proxy.url.clone();
                let mut m = self.devtools.lock().unwrap();
                m.retain(|_, p| !p.is_closed());
                m.insert(format!("{id}/{sid}"), proxy);
                json!({ "url": url })
            }
            // {id, sessionId} -> null: revokes any ephemeral DevTools proxy for this browser session
            "browser.devtools.close" => {
                let id = id()?;
                let sid = args["sessionId"].as_str().map(str::trim).unwrap_or("");
                let mut m = self.devtools.lock().unwrap();
                if sid.is_empty() {
                    let prefix = format!("{id}/");
                    m.retain(|k, _| !k.starts_with(&prefix));
                } else {
                    m.remove(&format!("{id}/{sid}"));
                }
                Value::Null
            }
            // {id, root, mode?} -> {token}: lets browser tabs or offline chat embeds preview HTML in this directory
            "preview.root" => {
                let id = id()?;
                let root = args["root"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing parameter: root",
                        )
                        .param("param", "root")
                    })?;
                let chat_embed = args["mode"].as_str() == Some("chat");
                let token = if chat_embed {
                    self.previews.chat_root_token(&id, root)
                } else {
                    self.previews.token(&id, root)
                };
                json!({ "token": token })
            }
            // {html, kind?, allowExternal?} -> {token}: issues a sandboxed in-memory token for inline HTML / scripted SVG
            "preview.inline" => {
                let html = args["html"].as_str().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: html",
                    )
                    .param("param", "html")
                })?;
                let is_svg = args["kind"].as_str() == Some("svg");
                let allow_external = args["allowExternal"].as_bool() == Some(true);
                let token = self.previews.inline_token(html, is_svg, allow_external)?;
                json!({ "token": token })
            }
            // {id, path, kind?, allowExternal?} -> {token, path, size?, modified?, mimeType?, rangeSupported?}:
            // issues a streaming preview token for a file
            "preview.file" => {
                let id = id()?;
                let raw_path = args["path"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "common.missingParam",
                            "Missing parameter: path",
                        )
                        .param("param", "path")
                    })?;
                let kind_str = args["kind"].as_str().unwrap_or("");
                let file_kind = crate::preview::PreviewFileKind::from_str_opt(kind_str);
                let want_http_stream =
                    args["httpStream"].as_bool() == Some(true) && file_kind.is_stream_media();
                let allow_external =
                    matches!(file_kind, crate::preview::PreviewFileKind::Html) && args["allowExternal"].as_bool() == Some(true);
                let h = self.host(&id)?;
                let max_bytes: u64 = match file_kind {
                    crate::preview::PreviewFileKind::Image => 10 * 1024 * 1024,
                    crate::preview::PreviewFileKind::Video | crate::preview::PreviewFileKind::Audio => {
                        4 * 1024 * 1024 * 1024
                    }
                    _ => 50 * 1024 * 1024,
                };
                if h.kind == HostKind::Local {
                    let p = crate::localipc::expand_path(raw_path);
                    let (resolved, size, modified, identity, mime_opt) = tokio::task::spawn_blocking(
                        move || -> Result<(String, u64, i64, crate::preview::FileIdentity, Option<&'static str>)> {
                            use std::io::Read;
                            let mut file = open_local_preview_file(&p)?;
                            let meta = file.metadata()?;
                            if !meta.is_file() {
                                return Err(AppError::coded(
                                    error_codes::INVALID_PARAMS,
                                    "preview.notAFile",
                                    "Not a valid file",
                                )
                                .into());
                            }
                            let size = meta.len();
                            if size > max_bytes {
                                return Err(match file_kind {
                                    crate::preview::PreviewFileKind::Image => AppError::coded(
                                        error_codes::INVALID_PARAMS,
                                        "preview.imageTooLarge",
                                        "Image exceeds 10 MB and cannot be previewed",
                                    ),
                                    crate::preview::PreviewFileKind::Video | crate::preview::PreviewFileKind::Audio => {
                                        AppError::coded(
                                            error_codes::INVALID_PARAMS,
                                            "preview.fileTooLarge",
                                            "File is too large and exceeds the limit",
                                        )
                                    }
                                    _ => AppError::coded(
                                        error_codes::INVALID_PARAMS,
                                        "preview.fileTooLarge50Mb",
                                        "File exceeds 50 MB and is too large",
                                    ),
                                }
                                .into());
                            }
                            let sniffed_mime = match file_kind {
                                crate::preview::PreviewFileKind::Video
                                | crate::preview::PreviewFileKind::Audio
                                | crate::preview::PreviewFileKind::Html => {
                                    let mut head = Vec::new();
                                    (&mut file)
                                        .take(yi_proto::media::SNIFF_PREFIX_BYTES as u64)
                                        .read_to_end(&mut head)?;
                                    match file_kind {
                                        crate::preview::PreviewFileKind::Video => {
                                            let m = yi_proto::media::sniff_video(&head).ok_or_else(|| {
                                                AppError::coded(
                                                    error_codes::INVALID_PARAMS,
                                                    "fs.notVideo",
                                                    "File is not a supported video",
                                                )
                                            })?;
                                            Some(m)
                                        }
                                        crate::preview::PreviewFileKind::Audio => {
                                            let m = yi_proto::media::sniff_audio(&head).ok_or_else(|| {
                                                AppError::coded(
                                                    error_codes::INVALID_PARAMS,
                                                    "fs.notAudio",
                                                    "File is not a supported audio file",
                                                )
                                            })?;
                                            Some(m)
                                        }
                                        crate::preview::PreviewFileKind::Html => {
                                            if !yi_proto::media::sniff_html(&head) {
                                                return Err(AppError::coded(
                                                    error_codes::INVALID_PARAMS,
                                                    "fs.notHtml",
                                                    "File is not an HTML file",
                                                )
                                                .into());
                                            }
                                            Some("text/html; charset=utf-8")
                                        }
                                        _ => None,
                                    }
                                }
                                _ => None,
                            };
                            let identity = local_file_identity(&file, &meta)?;
                            let modified = meta
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            Ok((p.display().to_string(), size, modified, identity, sniffed_mime))
                        },
                    )
                    .await??;
                    let token = self.previews.file_token_ext(
                        &id,
                        &resolved,
                        Some(identity),
                        max_bytes,
                        file_kind,
                        allow_external,
                        true,
                    );
                    let mut out = json!({ "token": token, "path": resolved, "size": size, "modified": modified, "rangeSupported": true });
                    if let Some(m) = mime_opt {
                        out["mimeType"] = json!(m);
                    }
                    if want_http_stream {
                        if let Ok(base) = self.ensure_media_http_base().await {
                            out["httpBase"] = json!(base);
                        }
                    }
                    out
                } else if matches!(
                    file_kind,
                    crate::preview::PreviewFileKind::Video
                        | crate::preview::PreviewFileKind::Audio
                        | crate::preview::PreviewFileKind::Html
                ) {
                    let r = self
                        .rpc(
                            &id,
                            "fs.read",
                            json!({ "path": raw_path, "media": kind_str, "strict": true, "probe": true }),
                        )
                        .await?;
                    let range_supported = r["rangeSupported"].as_bool() == Some(true);
                    let size = r["size"].as_u64();
                    let modified = r["modified"].as_i64();
                    let resolved = r["path"].as_str().unwrap_or(raw_path);
                    let eff_max = if range_supported { max_bytes } else { 50 * 1024 * 1024 };
                    if r["tooBig"].as_bool() == Some(true) || size.is_some_and(|sz| sz > eff_max) {
                        return Err(if !range_supported {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "preview.fileTooLarge50Mb",
                                "File exceeds 50 MB and is too large",
                            )
                        } else {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "preview.fileTooLarge",
                                "File is too large and exceeds the limit",
                            )
                        }
                        .into());
                    }
                    let token = self.previews.file_token_ext(
                        &id,
                        resolved,
                        None,
                        eff_max,
                        file_kind,
                        allow_external,
                        range_supported,
                    );
                    let mut out = json!({
                        "token": token,
                        "path": resolved,
                        "size": size,
                        "modified": modified,
                        "mimeType": r["mimeType"],
                        "rangeSupported": range_supported,
                    });
                    if want_http_stream {
                        if let Ok(base) = self.ensure_media_http_base().await {
                            out["httpBase"] = json!(base);
                        }
                    }
                    out
                } else if matches!(file_kind, crate::preview::PreviewFileKind::Image) {
                    let r = self
                        .rpc(&id, "fs.read", json!({ "path": raw_path, "image": true, "probe": true }))
                        .await?;
                    if r["tooBig"].as_bool() == Some(true) {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "preview.imageTooLarge",
                            "Image exceeds 10 MB and cannot be previewed",
                        )
                        .into());
                    }
                    let resolved = r["path"].as_str().unwrap_or(raw_path);
                    let token = self.previews.file_token_ext(
                        &id,
                        resolved,
                        None,
                        max_bytes,
                        file_kind,
                        false,
                        false,
                    );
                    json!({ "token": token, "path": resolved, "size": r["size"], "mimeType": r["mimeType"] })
                } else {
                    let token = self.previews.file_token_ext(
                        &id,
                        raw_path,
                        None,
                        max_bytes,
                        file_kind,
                        false,
                        false,
                    );
                    json!({ "token": token, "path": raw_path })
                }
            }
            // Open a URL in the system default program (http / https / safe mailto only)
            "url.open" => {
                let url = args["url"].as_str().unwrap_or("").to_string();
                if !is_safe_open_url(&url) {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "url.httpOnly",
                        "Only http://, https://, and safe mailto: URLs can be opened",
                    )
                    .into());
                }
                tokio::task::spawn_blocking(move || open_url(&url)).await??;
                Value::Null
            }
            "hosts.importSshConfig" => json!(tokio::task::spawn_blocking(crate::sshconfig::load_default).await?),
            "hosts.connect" => {
                let id = id()?;
                let (tx, rx) = oneshot::channel();
                let c = self.conn(&id);
                c.stop.store(false, Ordering::SeqCst);
                if c.running.load(Ordering::SeqCst) {
                    c.kick.notify_waiters();
                    return Ok(c.status.lock().unwrap().clone());
                }
                self.clone().ensure_loop(&id, Some(tx));
                match rx.await {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => return Err(e),
                    Err(_) => {
                        return Err(AppError::disconnected(
                            "host.connectCancelled",
                            "Connection cancelled",
                        )
                        .into())
                    }
                }
            }
            "hosts.disconnect" => {
                self.disconnect(&id()?).await;
                Value::Null
            }
            "hosts.trustKey" => {
                let id = id()?;
                let h = self.host(&id)?;
                let fp = args["fingerprint"].as_str().unwrap_or("").to_string();
                let t = match (h.ssh.as_ref(), args["jump"].as_bool().unwrap_or(false)) {
                    (Some(s), true) => self
                        .host(&s.jump_host_id)?
                        .ssh
                        .ok_or_else(|| {
                            AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "ssh.invalidJumpHost",
                                "Invalid jump host configuration",
                            )
                        })?,
                    (Some(s), false) => s.clone(),
                    _ => {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "ssh.notSshHost",
                            "Not an SSH host",
                        )
                        .into())
                    }
                };
                self.known
                    .approved
                    .lock()
                    .unwrap()
                    .insert(format!("{}:{}", t.host, t.port), fp);
                Value::Null
            }
            "hosts.installService" => {
                let id = id()?;
                let h = self.host(&id)?;
                match h.kind {
                    HostKind::Ssh => {
                        let s = self.ssh_session(&h).await?;
                        let p = deploy::detect_with_hint(&s, h.remote_os.as_deref()).await?;
                        json!(deploy::install_service(&s, &p).await?)
                    }
                    HostKind::Local => {
                        let exe = self.local_yi_agentd_async().await?;
                        let mut cmd = tokio::process::Command::new(exe);
                        cmd.arg("install");
                        #[cfg(windows)]
                        cmd.creation_flags(0x0800_0000);
                        let out = cmd.output().await?;
                        json!(format!(
                            "{}{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        ))
                    }
                    HostKind::Relay | HostKind::Proxy => {
                        return Err(AppError::unsupported(
                            "deploy.installServiceOnHostDirectly",
                            "Run `yi-agentd install` directly on that computer",
                        )
                        .into())
                    }
                }
            }
            "hosts.upgrade" => {
                self.upgrade(&id()?).await?;
                Value::Null
            }
            "hosts.cancelUpgrade" => {
                let hid = id()?;
                self.auto_tried.lock().unwrap().insert(hid.clone());
                self.cancel_upgrade(&hid);
                Value::Null
            }
            "client.getSettings" => {
                let s = self.settings.lock().unwrap().clone();
                json!({
                    "settings": s,
                    "detectedProxy": yi_link::proxy::describe(),
                    "detectedProxyDetail": detected_proxy_detail(),
                })
            }
            "client.setSettings" => {
                // Only change the parts passed in (e.g. just proxy); keep the rest of the current settings
                let mut cur = serde_json::to_value(self.settings.lock().unwrap().clone())?;
                if let (Some(cur), Some(new)) = (cur.as_object_mut(), args["settings"].as_object()) {
                    for (k, v) in new {
                        cur.insert(k.clone(), v.clone());
                    }
                }
                let s: ClientSettings = serde_json::from_value(cur)?;
                s.apply()?;
                s.save(&self.data_dir)?;
                let max_bytes = s.session_cache.max_bytes();
                *self.settings.lock().unwrap() = s.clone();
                let sc = self.session_cache.clone();
                let _ = tokio::task::spawn_blocking(move || sc.set_max_bytes(max_bytes)).await;
                if let Some(hook) = self.settings_hook.lock().unwrap().clone() {
                    hook(&s);
                }
                // Only affects connections made later; existing ones aren't interrupted
                json!({
                    "settings": s,
                    "detectedProxy": yi_link::proxy::describe(),
                    "detectedProxyDetail": detected_proxy_detail(),
                })
            }
            "client.setUiState" => {
                let fg = args.get("foreground").and_then(|v| v.as_bool());
                let active = if args.get("activeHostId").is_some() || args.get("activeSessionId").is_some() {
                    Some(
                        args["activeHostId"]
                            .as_str()
                            .zip(args["activeSessionId"].as_str())
                            .filter(|(h, s)| !h.is_empty() && !s.is_empty())
                            .map(|(h, s)| (h.to_string(), s.to_string())),
                    )
                } else {
                    None
                };
                let lang = args["lang"].as_str().map(str::to_string);
                self.set_ui_state(fg, active, lang);
                Value::Null
            }
            "client.foregroundResume" => {
                let secs = args["suspendedSecs"].as_u64().unwrap_or(0);
                self.on_foreground_resume(secs);
                Value::Null
            }
            "client.networkChanged" => {
                let available = args["available"].as_bool().unwrap_or(true);
                let kind = args["kind"].as_str().unwrap_or("other").to_string();
                self.on_network_changed(available, kind);
                Value::Null
            }
            "client.statusSummary" => {
                let (connected, total) = self.status_summary();
                json!({ "connected": connected, "total": total })
            }
            "sessionCache.get" => {
                let host_id = args["hostId"].as_str().unwrap_or("").to_string();
                let session_id = args["sessionId"].as_str().unwrap_or("").to_string();
                if host_id.is_empty() || session_id.is_empty() || self.is_local_host(&host_id) {
                    json!({ "hit": false })
                } else {
                    let sc = self.session_cache.clone();
                    let snap = tokio::task::spawn_blocking(move || sc.get(&host_id, &session_id)).await?;
                    match snap {
                        Some(snapshot) => json!({ "hit": true, "snapshot": snapshot }),
                        None => json!({ "hit": false }),
                    }
                }
            }
            "sessionCache.put" => {
                let snap: CachedSessionSnapshot = serde_json::from_value(args)?;
                if snap.host_id.is_empty() || snap.session_id.is_empty() || self.is_local_host(&snap.host_id) {
                    let sc = self.session_cache.clone();
                    let st = tokio::task::spawn_blocking(move || sc.stats()).await?;
                    json!(st)
                } else {
                    let sc = self.session_cache.clone();
                    let st = tokio::task::spawn_blocking(move || sc.put(snap)).await??;
                    json!(st)
                }
            }
            "sessionCache.delete" => {
                let host_id = args["hostId"].as_str().unwrap_or("").to_string();
                let session_id = args["sessionId"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                let sc = self.session_cache.clone();
                let st = tokio::task::spawn_blocking(move || {
                    if host_id.is_empty() {
                        Ok(sc.stats())
                    } else if let Some(sid) = session_id {
                        sc.delete_session(&host_id, &sid)
                    } else {
                        sc.delete_host(&host_id)
                    }
                })
                .await??;
                json!(st)
            }
            "sessionCache.stats" => {
                let sc = self.session_cache.clone();
                let st = tokio::task::spawn_blocking(move || sc.stats()).await?;
                json!(st)
            }
            "sessionCache.clear" => {
                let sc = self.session_cache.clone();
                let st = tokio::task::spawn_blocking(move || sc.clear()).await??;
                json!(st)
            }
            "pairing.parse" => {
                let p = yi_link::PairOffer::parse(args["uri"].as_str().unwrap_or(""))?;
                json!({ "relay": p.relay, "device": p.device, "name": p.name, "pinned": !p.fp.is_empty() })
            }
            "rpc" => {
                let id = id()?;
                let method = args["method"].as_str().ok_or_else(|| {
                    AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "common.missingParam",
                        "Missing parameter: method",
                    )
                    .param("param", "method")
                })?;
                let params = args["params"].clone();
                self.rpc(&id, method, params).await?
            }
            _ => {
                #[cfg(test)]
                {
                    let hook = self.test_cmd_hook.lock().unwrap().clone();
                    if let Some(hook) = hook {
                        return hook(cmd, args).await;
                    }
                }
                let target = self
                    .exts
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|e| e.handles(cmd))
                    .cloned();
                match target {
                    Some(ext) => ext.call(cmd, args).await?,
                    None => return Err(AppError::method_not_found(cmd).into()),
                }
            }
        })
    }

    fn is_local_host(&self, host_id: &str) -> bool {
        host_id == "local"
            || self
                .store
                .lock()
                .unwrap()
                .hosts
                .iter()
                .any(|h| h.id == host_id && h.kind == HostKind::Local)
    }

    fn peer_proto(c: &HostConn) -> u32 {
        let v = c.protocol_version.load(Ordering::SeqCst);
        if v > 0 {
            v
        } else {
            c.status
                .lock()
                .unwrap()
                .get("hello")
                .and_then(|h| h.get("protocol"))
                .and_then(Value::as_u64)
                .unwrap_or(yi_proto::PROTOCOL_VERSION as u64) as u32
        }
    }

    async fn rpc_raw(&self, id: &str, method: &str, params: Value) -> Result<String> {
        let c = self.conn(id);
        let peer_proto = Self::peer_proto(&c);
        if peer_proto >= 2 && method == "session.subscribe" {
            let sid = params["sessionId"].as_str().map(str::to_string);
            let since_seq = params["sinceSeq"].as_i64().unwrap_or(0);
            let _sub_guard = match sid.as_deref() {
                Some(s) => Some(c.sub_lock(s).lock_owned().await),
                None => None,
            };
            let rpc = c
                .rpc()
                .filter(|r| !r.is_closed())
                .ok_or_else(|| AppError::disconnected("host.notConnected", "Host is not connected"))?;
            let (raw, mut cur, reset) = self.subscribe_raw(&c, &rpc, params, peer_proto).await?;
            if let Some(sid) = sid {
                let mut subs = c.subs.lock().unwrap();
                let e = subs.entry(sid).or_insert(0);
                if reset && cur > 0 {
                    *e = cur;
                } else {
                    cur = cur.max(since_seq).max(*e);
                    *e = cur;
                }
            }
            return Ok(raw);
        }
        if peer_proto >= 2 && is_v2_raw_passthrough_method(method) {
            let rpc = c
                .rpc()
                .filter(|r| !r.is_closed())
                .ok_or_else(|| AppError::disconnected("host.notConnected", "Host is not connected"))?;
            return match bulk_lane_for(method) {
                Some(lane) => match self.bulk_rpc(&c, lane).await {
                    Some(b) => match b.call_raw(method, params.clone()).await {
                        Err(_) if b.is_closed() => rpc.call_raw(method, params).await,
                        r => r,
                    },
                    None => rpc.call_raw(method, params).await,
                },
                None => rpc.call_raw(method, params).await,
            };
        }
        let v = self.rpc(id, method, params).await?;
        Ok(serde_json::to_string(&v)?)
    }

    async fn rpc(&self, id: &str, method: &str, params: Value) -> Result<Value> {
        let c = self.conn(id);
        let sid = params["sessionId"].as_str().map(str::to_string);
        let since_seq = params["sinceSeq"].as_i64().unwrap_or(0);
        let _sub_guard = if matches!(method, "session.subscribe" | "session.unsubscribe") {
            match sid.as_deref() {
                Some(s) => Some(c.sub_lock(s).lock_owned().await),
                None => None,
            }
        } else {
            None
        };
        let rpc = c
            .rpc()
            .filter(|r| !r.is_closed())
            .ok_or_else(|| AppError::disconnected("host.notConnected", "Host is not connected"))?;
        let peer_proto = Self::peer_proto(&c);
        // Compound v1 downgrade for `agents.detect`: query legacy `tools.detect` + `acp.agents`
        // and synthesize the unified v2 `Vec<AgentInfo>` array.
        if method == yi_proto::methods::AGENTS_DETECT && peer_proto < 2 {
            let tools = rpc.call(yi_proto::methods::TOOLS_DETECT, params).await?;
            let acp_agents = rpc.call(yi_proto::methods::ACP_AGENTS, json!({})).await.ok();
            let agents = crate::compat::synthesize_agents(Some(&tools), acp_agents.as_ref());
            let mut st = c.status.lock().unwrap();
            if st["hello"].is_object() {
                st["hello"]["tools"] = tools;
                if let Some(acp) = acp_agents {
                    st["hello"]["acpAgents"] = acp;
                }
                st["hello"]["agents"] = agents.clone();
                c.bump_agents_ver();
            }
            return Ok(agents);
        }
        let agents_ver_before = c.agents_ver.load(Ordering::SeqCst);
        let (wire_method, wire_params) = if peer_proto < 2 {
            crate::compat::validate_v1_downgrade(method, &params)?;
            (
                crate::compat::downgrade_method(method),
                crate::compat::downgrade_params(method, params),
            )
        } else {
            (method, params)
        };
        let raw = match wire_method {
            "session.subscribe" => self.subscribe(&c, &rpc, wire_params, peer_proto).await?,
            m if bulk_lane_for(m).is_some() => {
                let lane = bulk_lane_for(m).unwrap();
                match self.bulk_rpc(&c, lane).await {
                    Some(b) => match b.call(wire_method, wire_params.clone()).await {
                        // The bulk channel dropped on its own: the main channel still works
                        Err(_) if b.is_closed() => rpc.call(wire_method, wire_params).await?,
                        r => r?,
                    },
                    None => rpc.call(wire_method, wire_params).await?,
                }
            }
            _ => rpc.call(wire_method, wire_params).await?,
        };
        let cached_acp = if matches!(
            method,
            yi_proto::methods::AGENTS_LATEST | yi_proto::methods::TOOLS_LATEST
        ) {
            c.status.lock().unwrap()["hello"].get("acpAgents").cloned()
        } else {
            None
        };
        let mut r =
            crate::compat::normalize_response_for_proto(method, raw, peer_proto, cached_acp.as_ref());
        match (method, sid) {
            ("session.subscribe", Some(sid)) => {
                let mut cur = r["events"]
                    .as_array()
                    .and_then(|a| a.iter().filter_map(|e| e["seq"].as_i64()).max())
                    .unwrap_or(0);
                let mut subs = c.subs.lock().unwrap();
                let e = subs.entry(sid).or_insert(0);
                if r["reset"].as_bool() == Some(true) && cur > 0 {
                    *e = cur;
                } else {
                    cur = cur.max(since_seq).max(*e);
                    *e = cur;
                }
            }
            ("session.unsubscribe", Some(sid)) => {
                c.subs.lock().unwrap().remove(&sid);
            }
            // Keep the cached host status in step, so a later host.status replay doesn't bring back the old agent list.
            // No event here: a connected host.status makes the frontend refetch sessions; the caller updates its own state
            ("agents.detect", _) => {
                let mut st = c.status.lock().unwrap();
                if st["hello"].is_object() {
                    st["hello"]["agents"] = r.clone();
                    crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
                    c.bump_agents_ver();
                }
            }
            ("agents.latest" | "tools.latest", _) => {
                c.apply_latest_agents_snapshot(agents_ver_before, &mut r);
            }
            ("tools.detect", _) => {
                let mut st = c.status.lock().unwrap();
                if st["hello"].is_object() {
                    st["hello"]["tools"] = r.clone();
                    if peer_proto < 2 {
                        let acp = st["hello"].get("acpAgents").cloned();
                        st["hello"]["agents"] =
                            crate::compat::synthesize_agents(Some(&r), acp.as_ref());
                    }
                    c.bump_agents_ver();
                }
            }
            ("acp.agents" | "agents.custom.list", _) => {
                let mut st = c.status.lock().unwrap();
                if st["hello"].is_object() {
                    st["hello"]["acpAgents"] = r.clone();
                    if peer_proto < 2 {
                        let tools = st["hello"].get("tools").cloned();
                        st["hello"]["agents"] =
                            crate::compat::synthesize_agents(tools.as_ref(), Some(&r));
                    }
                    c.bump_agents_ver();
                }
            }
            _ => {}
        }
        Ok(r)
    }

    /// Obtain or lazily open the requested bulk RPC lane (direct local IPC on Local hosts,
    /// dedicated SSH exec stream on SSH hosts). Concurrent callers on the same lane coalesce via the
    /// per-lane open lock without holding `c.bulk` across network I/O; SSH channel-open failures are
    /// negatively cached for `conn_id` so constrained `MaxSessions` servers fall back immediately.
    async fn bulk_rpc(&self, c: &HostConn, lane: BulkLane) -> Option<Arc<RpcConn>> {
        {
            let b = c.bulk.lock().await;
            if let Some(r) = b.slot(lane).as_ref().filter(|r| !r.is_closed()) {
                return Some(r.clone());
            }
            if b.is_disabled(lane) || (!b.local && b.cmd.is_none()) {
                return None;
            }
        }
        let _open_guard = match lane {
            BulkLane::Session => c.bulk_session_open.lock().await,
            BulkLane::Io => c.bulk_io_open.lock().await,
        };
        let (conn_id, is_local, cmd) = {
            let mut b = c.bulk.lock().await;
            if let Some(r) = b.slot(lane).as_ref().filter(|r| !r.is_closed()) {
                return Some(r.clone());
            }
            if let Some(stale) = b.slot_mut(lane).take() {
                stale.close();
            }
            if b.is_disabled(lane) {
                return None;
            }
            if !b.local && b.cmd.is_none() {
                return None;
            }
            (b.conn_id, b.local, b.cmd.clone())
        };

        if is_local {
            let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_secs(5), crate::localipc::connect()).await
            else {
                return None;
            };
            let (r, w) = tokio::io::split(stream);
            let rpc = RpcConn::start(r, w, Arc::new(|_| {}));
            let mut b = c.bulk.lock().await;
            if b.conn_id != conn_id || !b.local {
                rpc.close();
                return None;
            }
            *b.slot_mut(lane) = Some(rpc.clone());
            return Some(rpc);
        }

        let cmd = cmd?;
        let s = c.ssh_session().filter(|s| !s.is_closed())?;
        let opened = s.exec_stream_timeout(&cmd, Duration::from_secs(15)).await;
        match opened {
            Ok(stream) => {
                let (r, w) = tokio::io::split(stream);
                // Notifications are already delivered on the main channel, and nothing subscribes here
                let rpc = RpcConn::start(r, w, Arc::new(|_| {}));
                let mut b = c.bulk.lock().await;
                if b.conn_id != conn_id {
                    rpc.close();
                    return None;
                }
                *b.slot_mut(lane) = Some(rpc.clone());
                Some(rpc)
            }
            Err(_) => {
                // If the underlying SSH session is still open, opening an extra channel failed
                // (commonly sshd `MaxSessions`); cache the failure for this `conn_id` to avoid
                // repeating 15s timeouts on every subsequent read.
                if !s.is_closed() {
                    let mut b = c.bulk.lock().await;
                    if b.conn_id == conn_id {
                        b.set_disabled(lane, true);
                    }
                }
                None
            }
        }
    }

    /// `session.subscribe` returning `(raw_json, max_seq, reset)`.
    /// - Incremental catch-up (`sinceSeq > 0`) or Local hosts: single RPC on the main channel with O(1)
    ///   watermark extraction (zero parsing of `events`).
    /// - Remote v2 hosts with `session_bulk`: concurrent `session.subscribe(tail: 0)` on main +
    ///   `session.history(limit: tail)` on `session_bulk` (1 RTT), splicing the borrowed `[...]` events
    ///   slice in one allocation when `hist_max == anchor`, and reconciling forward deltas / `/clear` /
    ///   `rewind` skew cleanly.
    /// - Legacy v1 hosts: serial `session.subscribe(tail: 1)` then `session.history`.
    async fn subscribe_raw(
        &self,
        c: &HostConn,
        rpc: &RpcConn,
        mut params: Value,
        peer_proto: u32,
    ) -> Result<(String, i64, bool)> {
        let since = params["sinceSeq"].as_i64().unwrap_or(0);
        if since > 0 {
            let raw = rpc.call_raw("session.subscribe", params).await?;
            return extract_subscribe_meta_async(raw).await;
        }
        // Local IPC has sub-millisecond latency and no SSH flow-control window contention.
        if c.bulk.lock().await.local {
            let raw = rpc.call_raw("session.subscribe", params).await?;
            return extract_subscribe_meta_async(raw).await;
        }
        let Some(bulk) = self.bulk_rpc(c, BulkLane::Session).await else {
            let raw = rpc.call_raw("session.subscribe", params).await?;
            return extract_subscribe_meta_async(raw).await;
        };
        let tail = params["tail"].as_u64().unwrap_or(200);
        if tail == 0 {
            let raw = rpc.call_raw("session.subscribe", params).await?;
            return extract_subscribe_meta_async(raw).await;
        }
        if peer_proto < 2 {
            params["tail"] = json!(1);
            let mut r = rpc.call("session.subscribe", params.clone()).await?;
            // A window (rather than the events after sinceSeq) comes back for sinceSeq 0, or when the daemon reports a reset; older daemons have no `reset`
            let window = since == 0 || r["reset"].as_bool() == Some(true);
            let last = r["events"].as_array().and_then(|a| a.last()).and_then(|e| e["seq"].as_i64());
            if let (true, true, Some(last)) = (window, r["hasMore"].as_bool() == Some(true), last) {
                let hp = json!({"sessionId": params["sessionId"], "beforeSeq": last + 1, "limit": tail});
                let mut h = match bulk.call("session.history", hp.clone()).await {
                    Err(_) if bulk.is_closed() => rpc.call("session.history", hp).await?,
                    h => h?,
                };
                r["events"] = h["events"].take();
                r["hasMore"] = h["hasMore"].take();
            }
            let max_seq = r["events"]
                .as_array()
                .and_then(|a| a.iter().filter_map(|e| e["seq"].as_i64()).max())
                .unwrap_or(0);
            let reset = r["reset"].as_bool() == Some(true);
            return Ok((serde_json::to_string(&r)?, max_seq, reset));
        }

        let sid_val = params["sessionId"].clone();
        let mut sub_params = params;
        sub_params["tail"] = json!(0);
        let hist_params = json!({ "sessionId": sid_val, "limit": tail });
        let (sub_res, hist_res) = tokio::join!(
            rpc.call_raw("session.subscribe", sub_params),
            bulk.call_raw("session.history", hist_params),
        );
        let sub_raw = sub_res?;
        let mut sub: SubscribeRawEnvelope = serde_json::from_str(&sub_raw)?;
        let sub_ev_max = raw_events_max_seq(&sub.events);
        let info_last_seq = sub
            .info
            .as_deref()
            .and_then(|raw| serde_json::from_str::<InfoLastSeqOnly>(raw.get()).ok())
            .and_then(|i| i.last_seq);
        let anchor_opt = match info_last_seq {
            Some(ls) => Some(ls.max(sub_ev_max)),
            None if sub_ev_max > 0 => Some(sub_ev_max),
            None => None,
        };
        let mut sub_reset = sub.reset == Some(true);

        // Session genuinely has no persisted events at all.
        if sub.has_more == Some(false) && sub.events.is_empty() {
            return Ok((sub_raw, 0, sub_reset));
        }

        // Fast zero-parse 1-RTT splice when concurrent `session.history` matches `anchor_opt`.
        if let Ok(ref hist_raw) = hist_res {
            if let Some((events_slice, has_more, hist_max)) = split_history_fast(hist_raw) {
                if anchor_opt.is_none_or(|anchor| hist_max == anchor) {
                    let merged = build_merged_subscribe_json(&sub, events_slice, has_more, hist_max);
                    return Ok((merged, hist_max, sub_reset));
                }
            }
        }

        let mut refetch_anchor = anchor_opt.unwrap_or(0);
        let mut merged = false;
        let mut final_max = sub_ev_max;
        if let Ok(hist_raw) = hist_res {
            if let Ok(mut hist) = parse_json_offload::<HistoryRawEnvelope>(hist_raw).await {
                let hist_max = raw_events_max_seq(&hist.events);
                match anchor_opt {
                    None => {
                        sub.events = hist.events;
                        sub.has_more = Some(hist.has_more);
                        final_max = hist_max;
                        merged = true;
                    }
                    Some(anchor) if hist_max == anchor => {
                        sub.events = hist.events;
                        sub.has_more = Some(hist.has_more);
                        final_max = hist_max;
                        merged = true;
                    }
                    Some(anchor)
                        if hist_max > 0
                            && hist_max < anchor
                            && (anchor - hist_max) <= (tail as i64).min(64) =>
                    {
                        let delta_params = json!({ "sessionId": sid_val, "sinceSeq": hist_max });
                        if let Ok(delta_raw) = rpc.call_raw("session.subscribe", delta_params).await {
                            if let Ok(delta_env) = parse_json_offload::<SubscribeRawEnvelope>(delta_raw).await {
                                let delta_max = raw_events_max_seq(&delta_env.events);
                                let delta_info_last = delta_env
                                    .info
                                    .as_deref()
                                    .and_then(|raw| serde_json::from_str::<InfoLastSeqOnly>(raw.get()).ok())
                                    .and_then(|i| i.last_seq)
                                    .unwrap_or(0);
                                refetch_anchor = refetch_anchor.max(delta_max).max(delta_info_last);
                                // Always synchronize session metadata from the newer `delta_env` (even when
                                // `invalidated == true` and we refetch `events`), overwriting both `live` and
                                // `terminal` whenever `info` is present so Structured<->Terminal switches never
                                // leave stale mode-specific fields behind.
                                if delta_env.info.is_some() {
                                    sub.info = delta_env.info;
                                    sub.live = delta_env.live;
                                    sub.terminal = delta_env.terminal;
                                } else {
                                    if delta_env.live.is_some() {
                                        sub.live = delta_env.live;
                                    }
                                    if delta_env.terminal.is_some() {
                                        sub.terminal = delta_env.terminal;
                                    }
                                }
                                if delta_env.server_now.is_some() {
                                    sub.server_now = delta_env.server_now;
                                }
                                if delta_env.reset.is_some() {
                                    sub.reset = delta_env.reset;
                                    sub_reset = delta_env.reset == Some(true);
                                }
                                let mut invalidated = delta_env.reset == Some(true);
                                let mut append = Vec::new();
                                for ev in delta_env.events {
                                    if let Ok(meta) = serde_json::from_str::<EventSeqKindOnly>(ev.get()) {
                                        if matches!(meta.kind.as_str(), "cleared" | "rewound") {
                                            invalidated = true;
                                            break;
                                        }
                                        if meta.seq > hist_max {
                                            append.push(ev);
                                        }
                                    }
                                }
                                if !invalidated {
                                    hist.events.extend(append);
                                    let tail_usize = tail as usize;
                                    if hist.events.len() > tail_usize {
                                        let drop_n = hist.events.len() - tail_usize;
                                        hist.events.drain(..drop_n);
                                        hist.has_more = true;
                                    }
                                    final_max = raw_events_max_seq(&hist.events);
                                    sub.events = hist.events;
                                    sub.has_more = Some(hist.has_more);
                                    merged = true;
                                }
                            }
                        }
                    }
                    // `hist_max > anchor` (concurrent /clear, rewind, or history raced ahead of subscribe),
                    // or gap exceeded delta threshold: discard concurrent history and refetch anchored at `anchor + 1`.
                    _ => {}
                }
            }
        }

        if !merged && (refetch_anchor > 0 || sub.has_more == Some(true)) {
            let hp = if refetch_anchor > 0 {
                json!({ "sessionId": sid_val, "beforeSeq": refetch_anchor + 1, "limit": tail })
            } else {
                json!({ "sessionId": sid_val, "limit": tail })
            };
            let h_raw = if bulk.is_closed() {
                rpc.call_raw("session.history", hp).await?
            } else {
                match bulk.call_raw("session.history", hp.clone()).await {
                    Err(_) if bulk.is_closed() => rpc.call_raw("session.history", hp).await?,
                    r => r?,
                }
            };
            if let Some((events_slice, has_more, hist_max)) = split_history_fast(&h_raw) {
                let out = build_merged_subscribe_json(&sub, events_slice, has_more, hist_max);
                return Ok((out, hist_max, sub_reset));
            }
            let h: HistoryRawEnvelope = parse_json_offload(h_raw).await?;
            final_max = raw_events_max_seq(&h.events);
            sub.events = h.events;
            sub.has_more = Some(h.has_more);
        }

        let reset = sub.reset == Some(true);
        Ok((serialize_subscribe_offload(sub).await?, final_max, reset))
    }

    async fn subscribe(&self, c: &HostConn, rpc: &RpcConn, params: Value, peer_proto: u32) -> Result<Value> {
        let (raw, _, _) = self.subscribe_raw(c, rpc, params, peer_proto).await?;
        Ok(serde_json::from_str(&raw)?)
    }

    async fn clear_bulk_if_unowned(c: &HostConn, target_conn_id: Option<u64>) {
        let mut b = c.bulk.lock().await;
        let matches_conn = target_conn_id.is_none_or(|cid| b.conn_id == 0 || b.conn_id == cid);
        if c.rpc.lock().unwrap().is_none() && matches_conn {
            b.close_all();
            *b = Bulk::default();
        }
    }

    async fn teardown_conn(c: &Arc<HostConn>) {
        let Some((bound, ssh, ctrl)) = c.take_transport_handles_matching(None) else {
            return;
        };
        drop(ctrl);
        drop(ssh);
        {
            let mut b = c.bulk.lock().await;
            b.close_all();
            *b = Bulk::default();
        }
        if let Some(bound) = bound {
            bound.rpc.close();
        }
    }

    async fn teardown_if_same(c: &Arc<HostConn>, expected: &Arc<RpcConn>) -> bool {
        let Some((bound, ssh, ctrl)) = c.take_transport_handles_matching(Some(expected)) else {
            return false;
        };
        let target_conn_id = bound.as_ref().map(|b| b.conn_id);
        drop(ctrl);
        drop(ssh);
        // Wait for bulk cleanup while the caller still holds reconnect closed; close rpc last so
        // ensure_loop cannot start a replacement connection while old bulk/ssh handles are tearing down.
        Self::clear_bulk_if_unowned(c, target_conn_id).await;
        if let Some(bound) = bound {
            bound.rpc.close();
        }
        true
    }

    fn restore_paused_subs(c: &HostConn) {
        let paused: Vec<(String, i64)> = {
            let mut g = c.paused_subs.lock().unwrap();
            std::mem::take(&mut *g)
        };
        if !paused.is_empty() {
            let mut subs = c.subs.lock().unwrap();
            for (sid, seq) in paused {
                let e = subs.entry(sid).or_insert(0);
                *e = (*e).max(seq);
            }
        }
    }

    async fn probe_rpc(rpc: &RpcConn, timeout: Duration) -> bool {
        match tokio::time::timeout(
            timeout,
            rpc.call_timeout(yi_proto::methods::PING, json!({}), timeout),
        )
        .await
        {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => error_code(&e) == Some(yi_proto::error_codes::METHOD_NOT_FOUND),
            Err(_) => false,
        }
    }

    async fn apply_client_state_rpc(c: &HostConn, rpc: &RpcConn, background: bool) {
        if !background {
            Self::restore_paused_subs(c);
        }
        if c.legacy_no_client_state.load(Ordering::Acquire) {
            if background {
                let list: Vec<(String, i64)> = c.subs.lock().unwrap().drain().collect();
                if !list.is_empty() {
                    c.paused_subs.lock().unwrap().extend(list.iter().cloned());
                    for (sid, _) in list {
                        let _ = rpc
                            .call_timeout(
                                yi_proto::methods::SESSION_UNSUBSCRIBE,
                                json!({ "sessionId": sid }),
                                Duration::from_secs(5),
                            )
                            .await;
                    }
                }
            }
            return;
        }
        match tokio::time::timeout(
            Duration::from_secs(5),
            rpc.call_timeout(
                yi_proto::methods::CLIENT_STATE,
                json!({ "background": background }),
                Duration::from_secs(5),
            ),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) if error_code(&e) == Some(yi_proto::error_codes::METHOD_NOT_FOUND) => {
                c.legacy_no_client_state.store(true, Ordering::SeqCst);
                if background {
                    let list: Vec<(String, i64)> = c.subs.lock().unwrap().drain().collect();
                    if !list.is_empty() {
                        c.paused_subs.lock().unwrap().extend(list.iter().cloned());
                        for (sid, _) in list {
                            let _ = rpc
                                .call_timeout(
                                    yi_proto::methods::SESSION_UNSUBSCRIBE,
                                    json!({ "sessionId": sid }),
                                    Duration::from_secs(5),
                                )
                                .await;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn set_lifecycle_state(&self, foreground: bool, active_session: Option<(String, String)>) -> bool {
        let (changed, schedule_secs) = {
            let mut lc = self.lifecycle.lock().unwrap();
            let prev = lc.foreground;
            lc.foreground = foreground;
            if foreground {
                lc.background_since = None;
                if active_session.is_some() {
                    lc.active_session = active_session;
                }
            } else {
                lc.active_session = None;
                if prev {
                    lc.background_since = Some(Instant::now());
                    self.adaptive_hb.lock().unwrap().on_enter_background();
                }
            }
            let secs = if foreground || lc.suspended || !lc.network_available {
                0
            } else {
                let elapsed = lc.background_since.map_or(0, |t| t.elapsed().as_secs());
                self.adaptive_hb.lock().unwrap().current_secs(&lc.network_kind, elapsed)
            };
            (prev != foreground, secs)
        };
        if changed {
            if foreground {
                let conns: Vec<Arc<HostConn>> = self.conns.lock().unwrap().values().cloned().collect();
                for c in conns {
                    Self::restore_paused_subs(&c);
                }
            }
            self.apply_stream_policy_all();
            self.schedule_heartbeat_hook(schedule_secs);
        }
        changed
    }

    fn is_attempt_aborted(&self, c: &HostConn) -> bool {
        c.stop.load(Ordering::SeqCst) || self.lifecycle.lock().unwrap().suspended
    }

    async fn wait_aborted(&self, c: &HostConn) {
        loop {
            let kick = c.kick.notified();
            tokio::pin!(kick);
            kick.as_mut().enable();
            if self.is_attempt_aborted(c) {
                return;
            }
            kick.await;
        }
    }

    async fn sync_rpc_lifecycle(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        rpc: &Arc<RpcConn>,
        resubscribe_on_fg: bool,
    ) {
        let should_resub = {
            let _guard = c.client_state_lock.lock().await;
            loop {
                if rpc.is_closed() || !c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, rpc)) {
                    return;
                }
                let (fg, suspended) = {
                    let lc = self.lifecycle.lock().unwrap();
                    (lc.foreground, lc.suspended)
                };
                if suspended || c.stop.load(Ordering::SeqCst) {
                    let _ = Self::teardown_if_same(c, rpc).await;
                    return;
                }
                if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                    ctrl.set_policy(self.stream_policy());
                }
                Self::apply_client_state_rpc(c, rpc, !fg).await;
                let (fg_after, susp_after) = {
                    let lc = self.lifecycle.lock().unwrap();
                    (lc.foreground, lc.suspended)
                };
                if susp_after || c.stop.load(Ordering::SeqCst) {
                    let _ = Self::teardown_if_same(c, rpc).await;
                    return;
                }
                if fg_after != fg {
                    continue;
                }
                break fg && resubscribe_on_fg;
            }
        };
        if should_resub
            && c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, rpc))
            && !self.is_attempt_aborted(c)
        {
            self.resubscribe(id, c, rpc).await;
        }
    }

    pub fn set_lifecycle(self: &Arc<Self>, foreground: bool, active_session: Option<(String, String)>) {
        if !self.mobile_mode.load(Ordering::Acquire) {
            return;
        }
        if !self.set_lifecycle_state(foreground, active_session) {
            return;
        }
        let hosts: Vec<(String, Arc<HostConn>, Arc<RpcConn>)> = self
            .conns
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, c)| c.rpc().filter(|r| !r.is_closed()).map(|r| (id.clone(), c.clone(), r)))
            .collect();
        for (id, c, rpc) in hosts {
            let me = self.clone();
            tokio::spawn(async move {
                me.sync_rpc_lifecycle(&id, &c, &rpc, true).await;
            });
        }
    }

    pub fn set_ui_state(
        self: &Arc<Self>,
        foreground: Option<bool>,
        active_session: Option<Option<(String, String)>>,
        lang: Option<String>,
    ) {
        let mut cancel_tag: Option<String> = None;
        {
            let mut lc = self.lifecycle.lock().unwrap();
            if let Some(l) = lang {
                if !l.trim().is_empty() {
                    lc.lang = l;
                }
            }
            if let Some(next) = active_session.clone() {
                lc.active_session = next;
            }
            let fg_effective = foreground.unwrap_or(lc.foreground);
            if fg_effective {
                if let Some((ref hid, ref sid)) = lc.active_session {
                    cancel_tag = Some(format!("{hid}::{sid}"));
                }
            }
        }
        if let Some(fg) = foreground {
            self.set_lifecycle(fg, active_session.flatten());
        }
        if let Some(tag) = cancel_tag {
            if let Some(hook) = self.cancel_notify_hook.lock().unwrap().clone() {
                hook(&tag);
            }
        }
    }

    pub fn on_foreground_resume(self: &Arc<Self>, suspended_secs: u64) {
        let was_suspended = {
            let mut lc = self.lifecycle.lock().unwrap();
            let was = lc.suspended;
            if lc.foreground && !was && lc.last_resume_at.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                return;
            }
            lc.last_resume_at = Some(Instant::now());
            lc.suspended = false;
            was
        };
        let force_teardown = was_suspended || (!self.has_bg_service.load(Ordering::Acquire) && suspended_secs >= 20);
        self.set_lifecycle_state(true, None);
        self.emit(json!({ "type": "lifecycle.resumed", "suspendedSecs": suspended_secs }));

        if !self.lifecycle.lock().unwrap().network_available {
            return;
        }

        let hosts = self.store.lock().unwrap().hosts.clone();
        for h in hosts {
            if !self.local_supported && h.kind == HostKind::Local {
                continue;
            }
            let c = self.conn(&h.id);
            c.reset_backoff.store(true, Ordering::SeqCst);
            if let Some(rpc) = c.rpc().filter(|r| !r.is_closed()) {
                let me = self.clone();
                let hid = h.id.clone();
                tokio::spawn(async move {
                    if force_teardown {
                        if Self::teardown_if_same(&c, &rpc).await {
                            c.reset_backoff.store(true, Ordering::SeqCst);
                            c.kick.notify_waiters();
                        }
                        return;
                    }
                    if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                        ctrl.ping_now();
                    }
                    if Self::probe_rpc(&rpc, Duration::from_millis(1500)).await {
                        me.sync_rpc_lifecycle(&hid, &c, &rpc, true).await;
                    } else if Self::teardown_if_same(&c, &rpc).await {
                        c.reset_backoff.store(true, Ordering::SeqCst);
                        c.kick.notify_waiters();
                    }
                });
            } else if h.auto_connect && !c.stop.load(Ordering::SeqCst) {
                if c.running.load(Ordering::SeqCst) {
                    c.kick.notify_waiters();
                } else if c.status.lock().unwrap()["code"].is_null() {
                    self.clone().ensure_loop(&h.id, None);
                }
            }
        }
    }

    pub fn on_background_suspend(&self) {
        {
            let mut lc = self.lifecycle.lock().unwrap();
            lc.suspended = true;
            lc.foreground = false;
            lc.active_session = None;
            lc.background_since.get_or_insert_with(Instant::now);
        }
        self.apply_stream_policy_all();
        self.schedule_heartbeat_hook(0);
    }

    pub fn suspend_and_disconnect(&self) {
        self.on_background_suspend();
        let list: Vec<(String, Arc<HostConn>)> = self
            .conns
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (id, c) in list {
            let (bound, ssh, ctrl) = c
                .take_transport_handles_matching(None)
                .unwrap_or((None, None, None));
            let target_conn_id = bound.as_ref().map(|b| b.conn_id);
            drop(ctrl);
            drop(ssh);
            if let Some(bound) = bound {
                bound.rpc.close();
            }
            if let Some(cid) = target_conn_id {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    let c_bulk = c.clone();
                    rt.spawn(async move {
                        Self::clear_bulk_if_unowned(&c_bulk, Some(cid)).await;
                    });
                }
            }
            c.kick.notify_waiters();
            let active_st = matches!(
                c.status.lock().unwrap()["status"].as_str(),
                Some("connected" | "connecting")
            );
            if active_st {
                self.set_status(&id, json!({"status":"disconnected"}));
            }
        }
    }

    pub fn on_network_changed(self: &Arc<Self>, available: bool, kind: String) {
        let (suspended, hb_secs) = {
            let mut lc = self.lifecycle.lock().unwrap();
            lc.network_available = available;
            lc.network_kind = if kind.is_empty() { "other".into() } else { kind };
            let secs = if lc.suspended || !available || lc.foreground {
                0
            } else {
                let elapsed = lc.background_since.map_or(0, |t| t.elapsed().as_secs());
                self.adaptive_hb.lock().unwrap().current_secs(&lc.network_kind, elapsed)
            };
            (lc.suspended, secs)
        };
        self.schedule_heartbeat_hook(hb_secs);
        if !available || suspended {
            return;
        }
        let hosts = self.store.lock().unwrap().hosts.clone();
        for h in hosts {
            if !self.local_supported && h.kind == HostKind::Local {
                continue;
            }
            let c = self.conn(&h.id);
            c.reset_backoff.store(true, Ordering::SeqCst);
            if let Some(rpc) = c.rpc().filter(|r| !r.is_closed()) {
                let me = self.clone();
                let hid = h.id.clone();
                tokio::spawn(async move {
                    if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                        ctrl.ping_now();
                    }
                    if Self::probe_rpc(&rpc, Duration::from_secs(2)).await {
                        me.sync_rpc_lifecycle(&hid, &c, &rpc, true).await;
                    } else if Self::teardown_if_same(&c, &rpc).await {
                        c.reset_backoff.store(true, Ordering::SeqCst);
                        c.kick.notify_waiters();
                    }
                });
            } else if h.auto_connect && !c.stop.load(Ordering::SeqCst) {
                if c.running.load(Ordering::SeqCst) {
                    c.kick.notify_waiters();
                } else if c.status.lock().unwrap()["code"].is_null() {
                    self.clone().ensure_loop(&h.id, None);
                }
            }
        }
    }

    pub async fn on_heartbeat_tick(self: &Arc<Self>) -> u64 {
        let (fg, suspended, net_ok, kind, bg_elapsed) = {
            let lc = self.lifecycle.lock().unwrap();
            (
                lc.foreground,
                lc.suspended,
                lc.network_available,
                lc.network_kind.clone(),
                lc.background_since.map_or(0, |t| t.elapsed().as_secs()),
            )
        };
        if fg || suspended || !net_ok {
            return 0;
        }
        let (hosts, has_auto) = {
            let st = self.store.lock().unwrap();
            let mut connected = Vec::new();
            let mut has_auto = false;
            for h in &st.hosts {
                if !self.local_supported && h.kind == HostKind::Local {
                    continue;
                }
                if h.auto_connect {
                    has_auto = true;
                }
                let c = self.conn(&h.id);
                if let Some(rpc) = c.rpc().filter(|r| !r.is_closed()) {
                    connected.push((c, rpc));
                }
            }
            (connected, has_auto)
        };
        if hosts.is_empty() {
            return if has_auto {
                self.adaptive_hb.lock().unwrap().current_secs(&kind, bg_elapsed)
            } else {
                0
            };
        }
        let mut handles = Vec::with_capacity(hosts.len());
        for (c, rpc) in hosts {
            if let Some(ctrl) = c.stream_ctrl.lock().unwrap().as_ref() {
                ctrl.ping_now();
            }
            handles.push(tokio::spawn(async move {
                let alive = Self::probe_rpc(&rpc, Duration::from_secs(10)).await;
                if !alive && Self::teardown_if_same(&c, &rpc).await {
                    c.reset_backoff.store(true, Ordering::SeqCst);
                    c.kick.notify_waiters();
                }
                alive
            }));
        }
        let mut any_ok = false;
        let mut any_fail = false;
        for h in handles {
            match h.await {
                Ok(true) => any_ok = true,
                _ => any_fail = true,
            }
        }
        let (fg_now, susp_now, net_now, kind_now, elapsed_now) = {
            let lc = self.lifecycle.lock().unwrap();
            (
                lc.foreground,
                lc.suspended,
                lc.network_available,
                lc.network_kind.clone(),
                lc.background_since.map_or(0, |t| t.elapsed().as_secs()),
            )
        };
        if fg_now || susp_now || !net_now {
            return 0;
        }
        let mut hb = self.adaptive_hb.lock().unwrap();
        if any_fail && !any_ok {
            hb.record_fail(&kind_now)
        } else if any_fail {
            hb.current_secs(&kind_now, elapsed_now)
        } else {
            hb.record_ok(&kind_now, elapsed_now)
        }
    }

    pub fn stop_all(&self) {
        let list: Vec<Arc<HostConn>> = self.conns.lock().unwrap().values().cloned().collect();
        for c in list {
            c.stop.store(true, Ordering::SeqCst);
            c.kick.notify_waiters();
            c.stream_ctrl.lock().unwrap().take();
            if let Some(bound) = c.rpc.lock().unwrap().take() {
                bound.rpc.close();
            }
            if let Some(mut ch) = c.child.lock().unwrap().take() {
                let _ = ch.start_kill();
            }
        }
        self.forwards.lock().unwrap().clear();
        self.devtools.lock().unwrap().clear();
    }

    async fn disconnect(&self, id: &str) {
        self.cancel_upgrade(id);
        let c = self.conn(id);
        c.stop.store(true, Ordering::SeqCst);
        c.kick.notify_waiters();
        Self::teardown_conn(&c).await;
        let prefix = format!("{id}/");
        self.devtools.lock().unwrap().retain(|k, _| !k.starts_with(&prefix));
        let child = c.child.lock().unwrap().take();
        if let Some(mut ch) = child {
            let _ = ch.start_kill();
        }
    }

    async fn wait_if_paused(&self, c: &HostConn) -> bool {
        let mut waited = false;
        loop {
            if c.stop.load(Ordering::SeqCst) {
                return waited;
            }
            let kick = c.kick.notified();
            tokio::pin!(kick);
            kick.as_mut().enable();
            if !self.is_reconnect_paused() || c.stop.load(Ordering::SeqCst) {
                return waited;
            }
            kick.await;
            waited = true;
        }
    }

    async fn finish_aborted_step(
        &self,
        id: &str,
        c: &Arc<HostConn>,
        first: &mut Option<oneshot::Sender<Result<Value>>>,
    ) -> bool {
        Self::teardown_conn(c).await;
        if let Some(tx) = first.take() {
            let _ = tx.send(Ok(json!({"status":"disconnected"})));
        }
        if c.stop.load(Ordering::SeqCst) {
            return true;
        }
        self.set_status(id, json!({"status":"disconnected"}));
        false
    }

    fn ensure_loop(self: Arc<Self>, id: &str, first: Option<oneshot::Sender<Result<Value>>>) {
        let c = self.conn(id);
        if c.running.swap(true, Ordering::SeqCst) {
            if let Some(tx) = first {
                let _ = tx.send(Ok(c.status.lock().unwrap().clone()));
            }
            return;
        }
        let id = id.to_string();
        tokio::spawn(async move {
            let mut first = first;
            let mut backoff = 1u64;
            loop {
                if self.wait_if_paused(&c).await {
                    backoff = 1;
                }
                if c.stop.load(Ordering::SeqCst) {
                    break;
                }
                self.set_status(&id, json!({"status":"connecting"}));
                let conn_id = self.conn_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let config_ver = c.config_ver.load(Ordering::SeqCst);
                match self.attempt(&id, &c, conn_id, config_ver).await {
                    Ok(AttemptOutcome::Connected(rpc, status)) => {
                        backoff = 1;
                        let kick = c.kick.notified();
                        tokio::pin!(kick);
                        kick.as_mut().enable();
                        if self.is_attempt_aborted(&c) {
                            rpc.close();
                            if self.finish_aborted_step(&id, &c, &mut first).await {
                                break;
                            }
                        } else {
                            if let Some(tx) = first.take() {
                                let _ = tx.send(Ok(status));
                            }
                            if !rpc.is_closed() {
                                tokio::select! {
                                    _ = rpc.wait_closed() => {}
                                    _ = kick => {}
                                }
                            }
                            rpc.close();
                            Self::teardown_conn(&c).await;
                            if c.stop.load(Ordering::SeqCst) {
                                break;
                            }
                            if self.is_reconnect_paused() {
                                self.set_status(&id, json!({"status":"disconnected"}));
                            } else {
                                self.set_status(
                                    &id,
                                    json!({
                                        "status": "disconnected",
                                        "error": "Connection lost, reconnecting...",
                                        "errorDetail": ErrorDetail::new("host.connectionLostReconnecting"),
                                    }),
                                );
                            }
                        }
                    }
                    Ok(AttemptOutcome::Aborted) => {
                        backoff = 1;
                        if self.finish_aborted_step(&id, &c, &mut first).await {
                            break;
                        }
                    }
                    Err(e) => {
                        let ssh_was_opened = c.ssh.lock().unwrap().take().is_some();
                        Self::teardown_conn(&c).await;
                        if self.is_attempt_aborted(&c) {
                            if self.finish_aborted_step(&id, &c, &mut first).await {
                                break;
                            }
                        } else {
                            let msg = format!("{e:#}");
                            let detail = error_detail(&e);
                            let code = fatal_code(&e, &msg);
                            let is_ssh = self.host(&id).is_ok_and(|h| h.kind == HostKind::Ssh);
                            self.handle_reconnect_failure_during_upgrade(
                                &id,
                                conn_id,
                                config_ver,
                                &msg,
                                detail.clone(),
                                code,
                                is_ssh,
                                ssh_was_opened,
                            );
                            let mut st = json!({"status":"error","error":msg,"code":code});
                            if let Some(ref d) = detail {
                                st["errorDetail"] = json!(d);
                            }
                            self.set_status(&id, st);
                            if let Some(tx) = first.take() {
                                let _ = tx.send(Err(e));
                            }
                            if code.is_some() {
                                break;
                            }
                        }
                    }
                }
                if self.wait_if_paused(&c).await {
                    backoff = 1;
                    continue;
                }
                if c.stop.load(Ordering::SeqCst) {
                    break;
                }
                if c.reset_backoff.swap(false, Ordering::SeqCst) {
                    backoff = 1;
                    continue;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                    _ = c.kick.notified() => {
                        if c.reset_backoff.swap(false, Ordering::SeqCst) {
                            backoff = 1;
                            continue;
                        }
                    }
                }
                backoff = if c.reset_backoff.swap(false, Ordering::SeqCst) {
                    1
                } else {
                    (backoff * 2).min(30)
                };
            }
            c.running.store(false, Ordering::SeqCst);
            if c.stop.load(Ordering::SeqCst) {
                self.set_status(&id, json!({"status":"disconnected"}));
            }
        });
    }

    async fn attempt(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        conn_id: u64,
        config_ver: u64,
    ) -> Result<AttemptOutcome> {
        c.stream_ctrl.lock().unwrap().take();
        c.legacy_no_client_state.store(false, Ordering::SeqCst);
        let h = self.host(id)?;
        let (r, w) = self.open_transport(&h, c, conn_id, config_ver).await?;
        self.finish_attempt(id, &h, c, conn_id, config_ver, r, w).await
    }

    async fn finish_attempt(
        self: &Arc<Self>,
        id: &str,
        h: &HostConfig,
        c: &Arc<HostConn>,
        conn_id: u64,
        config_ver: u64,
        r: BoxR,
        w: BoxW,
    ) -> Result<AttemptOutcome> {
        if self.is_attempt_aborted(c) {
            drop((r, w));
            Self::teardown_conn(c).await;
            return Ok(AttemptOutcome::Aborted);
        }
        let me = self.clone();
        let hid = id.to_string();
        let conn = c.clone();
        let rpc = RpcConn::start(
            r,
            w,
            Arc::new(move |n: Notification| me.on_notify(&hid, &conn, n)),
        );
        let hello = {
            let hello_fut = rpc.call(
                "hello",
                json!({"client": "yi-console", "clientProtocol": yi_proto::PROTOCOL_VERSION}),
            );
            tokio::select! {
                res = hello_fut => match res {
                    Ok(v) => v,
                    Err(e) => {
                        rpc.close();
                        if self.is_attempt_aborted(c) {
                            Self::teardown_conn(c).await;
                            return Ok(AttemptOutcome::Aborted);
                        }
                        return Err(e);
                    }
                },
                _ = self.wait_aborted(c) => {
                    rpc.close();
                    Self::teardown_conn(c).await;
                    return Ok(AttemptOutcome::Aborted);
                }
            }
        };
        let peer_proto = hello["protocol"].as_u64().unwrap_or(1) as u32;
        c.protocol_version.store(peer_proto, Ordering::SeqCst);
        let hello = crate::compat::normalize_hello(hello);
        if self.is_attempt_aborted(c) {
            rpc.close();
            Self::teardown_conn(c).await;
            return Ok(AttemptOutcome::Aborted);
        }
        if config_ver != c.config_ver.load(Ordering::SeqCst) {
            rpc.close();
            c.ssh.lock().unwrap().take();
            return Err(AppError::coded(
                error_codes::CONFLICT,
                "host.configUpdatedReconnecting",
                "Host configuration updated, reconnecting...",
            )
            .into());
        }
        if let Some(old) = c.rpc.lock().unwrap().replace(BoundRpc {
            conn_id,
            config_ver,
            rpc: rpc.clone(),
        }) {
            old.rpc.close();
        }
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        self.client_hello(&rpc).await;
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        let fg = self.lifecycle.lock().unwrap().foreground;
        if !fg {
            self.sync_rpc_lifecycle(id, c, &rpc, false).await;
            if self.is_attempt_aborted(c) {
                let _ = Self::teardown_if_same(c, &rpc).await;
                rpc.close();
                if !self.has_newer_live_conn(c, conn_id, config_ver) {
                    self.clear_stale_waiting_upgrade(id);
                }
                return Ok(AttemptOutcome::Aborted);
            }
        }
        // The same version string can still be two different builds (builds from copied sources are all +dev, and uncommitted changes keep the commit hash), so compare the build time too
        let mismatch = hello["daemonVersion"].as_str() != Some(DAEMON_VERSION)
            || hello["buildTime"].as_u64().unwrap_or(0) != yi_proto::build_time();
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        let status = json!({
            "status": "connected",
            "hello": hello,
            "versionMismatch": mismatch,
            "clientVersion": DAEMON_VERSION,
        });
        // Publish connected status before evaluating/spawning auto_upgrade so auto_upgrade's
        // still_valid check never races against the prior "connecting" status.
        self.set_status(id, status.clone());
        match h.kind {
            HostKind::Local => {
                tokio::spawn(self.clone().sync_proxy_hosts());
            }
            HostKind::Relay => {
                tokio::spawn(self.clone().discover_proxies(id.to_string()));
            }
            HostKind::Ssh => {
                // Prewarm only the single session-history bulk channel in the background so the
                // first session click doesn't pay SSH channel-open + `yi-agentd bridge` startup.
                // `io_bulk` stays lazy to respect constrained sshd `MaxSessions`.
                let me = self.clone();
                let conn = c.clone();
                let expected_rpc = rpc.clone();
                tokio::spawn(async move {
                    if !expected_rpc.is_closed()
                        && conn.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, &expected_rpc))
                    {
                        let _ = me.bulk_rpc(&conn, BulkLane::Session).await;
                    }
                });
            }
            _ => {}
        }
        match self.evaluate_reconnect_upgrade(id, conn_id, config_ver, mismatch) {
            ReconnectOutcome::Done(seq) => {
                self.auto_tried.lock().unwrap().remove(id);
                self.upgrade_event(
                    id,
                    "done",
                    "Upgrade complete",
                    Some(&ErrorDetail::new("upgrade.done")),
                    None,
                    seq,
                );
            }
            ReconnectOutcome::Error(m, key, seq) => {
                self.upgrade_event(id, "error", m, Some(&ErrorDetail::new(key)), None, seq)
            }
            ReconnectOutcome::ClearWaiting(Some(seq)) => {
                self.upgrade_event(id, "cancelled", "", None, None, seq)
            }
            ReconnectOutcome::ClearWaiting(None) | ReconnectOutcome::KeepInProgress => {}
            ReconnectOutcome::KeepAndShutdownOld => {
                let old_rpc = rpc.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(3), old_rpc.call("daemon.shutdown", json!({}))).await;
                });
            }
            ReconnectOutcome::None => {
                let can_auto = mismatch
                    && config_ver == c.config_ver.load(Ordering::SeqCst)
                    && self.should_auto_upgrade(h, &hello);
                if can_auto {
                    if let Some((wait_gen, cancel_rx)) = self.arm_waiting_upgrade(id, c, conn_id, config_ver) {
                        tokio::spawn(self.clone().auto_upgrade(
                            id.to_string(),
                            conn_id,
                            config_ver,
                            wait_gen,
                            cancel_rx,
                        ));
                    } else if !self.has_newer_live_conn(c, conn_id, config_ver) {
                        self.clear_stale_waiting_upgrade(id);
                    }
                } else if !self.has_newer_live_conn(c, conn_id, config_ver) {
                    self.clear_stale_waiting_upgrade(id);
                }
            }
        }
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        let fg_now = self.lifecycle.lock().unwrap().foreground;
        if fg_now != fg {
            self.sync_rpc_lifecycle(id, c, &rpc, true).await;
        } else if fg_now {
            self.resubscribe(id, c, &rpc).await;
        }
        if self.is_attempt_aborted(c) {
            let _ = Self::teardown_if_same(c, &rpc).await;
            rpc.close();
            if !self.has_newer_live_conn(c, conn_id, config_ver) {
                self.clear_stale_waiting_upgrade(id);
            }
            return Ok(AttemptOutcome::Aborted);
        }
        Ok(AttemptOutcome::Connected(rpc, status))
    }

    /// Sync shareable hosts (and their jump hosts) and trusted host fingerprints to the local yi-agentd, so paired devices can be forwarded through this machine
    async fn sync_proxy_hosts(self: Arc<Self>) {
        let Some(local) = self.store.lock().unwrap().hosts.iter().find(|h| h.kind == HostKind::Local).map(|h| h.id.clone()) else {
            return;
        };
        if self.conn(&local).rpc().is_none() {
            return;
        }
        let hosts = self.store.lock().unwrap().hosts.clone();
        let shared: Vec<&HostConfig> = hosts
            .iter()
            .filter(|h| h.relay_share && matches!(h.kind, HostKind::Ssh | HostKind::Relay))
            .collect();
        let jumps: HashSet<&str> = shared
            .iter()
            .filter_map(|h| h.ssh.as_ref().map(|t| t.jump_host_id.as_str()))
            .filter(|j| !j.is_empty())
            .collect();
        let send: Vec<HostConfig> = hosts
            .iter()
            .filter(|h| shared.iter().any(|s| s.id == h.id) || jumps.contains(h.id.as_str()))
            .cloned()
            .collect();
        let known = tokio::fs::read_to_string(&self.known.app_file).await.unwrap_or_default();
        let _ = self
            .rpc(&local, yi_proto::methods::PROXY_SET_HOSTS, json!({"hosts": send, "knownHosts": known}))
            .await;
    }

    /// Which hosts a relay host (computer) shares: synced as local forwarded hosts with id `<relay host id>~<host id over there>`
    async fn discover_proxies(self: Arc<Self>, via: String) {
        // Older yi-agentd has no proxy.list and doesn't support forwarding
        let Ok(list) = self.rpc(&via, yi_proto::methods::PROXY_LIST, json!({})).await else {
            return;
        };
        let via_name = self.host(&via).map(|h| h.name).unwrap_or_default();
        let items: Vec<(String, String)> = list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| Some((x["id"].as_str()?.to_string(), x["name"].as_str().unwrap_or("").to_string())))
            .collect();
        let (added, stale, changed) = {
            let mut st = self.store.lock().unwrap();
            let wanted: HashSet<String> = items.iter().map(|(t, _)| format!("{via}~{t}")).collect();
            let stale: Vec<String> = st
                .hosts
                .iter()
                .filter(|h| h.kind == HostKind::Proxy && h.via_host_id.as_deref() == Some(&via) && !wanted.contains(&h.id))
                .map(|h| h.id.clone())
                .collect();
            let mut added = vec![];
            let mut changed = !stale.is_empty();
            for id in &stale {
                st.remove(id);
            }
            for (tid, name) in &items {
                let id = format!("{via}~{tid}");
                let name = format!("{name} (via {via_name})");
                match st.get(&id) {
                    Some(old) if old.name == name => {}
                    Some(mut old) => {
                        old.name = name;
                        st.upsert(old);
                        changed = true;
                    }
                    None => {
                        st.upsert(HostConfig {
                            id: id.clone(),
                            name,
                            kind: HostKind::Proxy,
                            ssh: None,
                            pairing: None,
                            auto_connect: true,
                            install_service: false,
                            remote_os: None,
                            remote_arch: None,
                            relay_share: false,
                            via_host_id: Some(via.clone()),
                            target_id: Some(tid.clone()),
                        });
                        added.push(id);
                        changed = true;
                    }
                }
            }
            if changed {
                let _ = st.save();
            }
            (added, stale, changed)
        };
        for id in &stale {
            self.disconnect(id).await;
            self.conns.lock().unwrap().remove(id);
        }
        for id in &added {
            self.clone().ensure_loop(id, None);
        }
        if changed {
            self.emit(json!({"type": "hosts.changed"}));
        }
    }

    /// Upgrade progress: phase is waiting (for turns to end) / uploading / restarting / done / error / cancelled
    fn upgrade_event(
        &self,
        id: &str,
        phase: &str,
        message: &str,
        detail: Option<&ErrorDetail>,
        progress: Option<f64>,
        seq: u64,
    ) {
        let mut ev = json!({
            "type": "upgrade",
            "hostId": id,
            "phase": phase,
            "message": message,
            "progress": progress,
            "seq": seq,
        });
        if let Some(d) = detail {
            ev["detail"] = json!(d);
        }
        self.emit(ev);
    }

    fn format_upgrade_error(raw: &str, detail: Option<ErrorDetail>) -> (String, Option<ErrorDetail>) {
        if raw.starts_with(ssh::ERR_HOSTKEY_UNKNOWN) {
            return (
                "Remote host fingerprint is not trusted yet; confirm it on the Hosts page and retry".into(),
                Some(ErrorDetail::new("upgrade.hostKeyUnknown")),
            );
        }
        if raw.starts_with(ssh::ERR_HOSTKEY_CHANGED) {
            return (
                "Remote host fingerprint has changed; confirm it on the Hosts page and retry".into(),
                Some(ErrorDetail::new("upgrade.hostKeyChanged")),
            );
        }
        for prefix in [ssh::ERR_AUTH, ssh::ERR_KEY, "NO_YI_AGENTD_BINARY"] {
            if let Some(rest) = raw.strip_prefix(prefix).and_then(|s| s.strip_prefix(':')) {
                return (rest.trim().to_string(), detail);
            }
        }
        (raw.to_string(), detail)
    }

    fn set_upgrade_progress(
        &self,
        id: &str,
        gen: u64,
        phase: &str,
        message: &str,
        detail: Option<ErrorDetail>,
        progress: Option<f64>,
    ) -> bool {
        let seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            if !tracker.active.get(id).is_some_and(|u| u.gen == gen) {
                return false;
            }
            let seq = tracker.next_seq();
            if let Some(u) = tracker.active.get_mut(id) {
                u.seq = seq;
                u.phase = phase.to_string();
                u.message = message.to_string();
                u.detail = detail.clone();
                u.progress = progress;
            }
            seq
        };
        self.upgrade_event(id, phase, message, detail.as_ref(), progress, seq);
        true
    }

    fn finish_upgrade_gen(
        &self,
        id: &str,
        gen: u64,
        phase: &str,
        message: &str,
        detail: Option<ErrorDetail>,
    ) -> bool {
        let ev_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            if tracker.active.get(id).is_some_and(|u| u.gen == gen) {
                tracker.active.remove(id);
                Some(tracker.next_seq())
            } else {
                None
            }
        };
        if let Some(seq) = ev_seq {
            self.upgrade_event(id, phase, message, detail.as_ref(), None, seq);
            true
        } else {
            false
        }
    }

    fn cancel_upgrade(&self, id: &str) {
        let ev_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            let Some(u) = tracker.active.remove(id) else {
                return;
            };
            if let Some(tx) = u.cancel {
                let _ = tx.send(true);
            }
            (u.seq > 0).then(|| tracker.next_seq())
        };
        if let Some(seq) = ev_seq {
            self.upgrade_event(id, "cancelled", "", None, None, seq);
        }
    }

    fn clear_waiting_upgrade_gen(&self, id: &str, wait_gen: u64) {
        let ev_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            let Some(u) = tracker.active.get(id) else {
                return;
            };
            if u.gen != wait_gen || u.in_progress {
                return;
            }
            let had_seq = u.seq > 0;
            if let Some(u) = tracker.active.remove(id) {
                if let Some(tx) = u.cancel {
                    let _ = tx.send(true);
                }
            }
            had_seq.then(|| tracker.next_seq())
        };
        if let Some(seq) = ev_seq {
            self.upgrade_event(id, "cancelled", "", None, None, seq);
        }
    }

    fn active_upgrades_snapshot(&self) -> (serde_json::Map<String, Value>, u64) {
        let tracker = self.upgrading.lock().unwrap();
        let mut out = serde_json::Map::new();
        for (id, u) in &tracker.active {
            if u.seq == 0 || (u.message.is_empty() && u.phase == "uploading" && u.progress.is_none()) {
                continue;
            }
            let mut item = json!({
                "phase": u.phase,
                "message": u.message,
                "progress": u.progress,
                "seq": u.seq,
            });
            if let Some(ref d) = u.detail {
                item["detail"] = json!(d);
            }
            out.insert(id.clone(), item);
        }
        (out, tracker.next_seq)
    }

    fn evaluate_reconnect_upgrade(&self, id: &str, conn_id: u64, config_ver: u64, mismatch: bool) -> ReconnectOutcome {
        let mut tracker = self.upgrading.lock().unwrap();
        match tracker.active.get(id) {
            Some(u) if u.restarting && conn_id > u.restart_after_conn_id && config_ver == u.target_config_ver => {
                tracker.active.remove(id);
                let seq = tracker.next_seq();
                if mismatch {
                    ReconnectOutcome::Error(
                        "Version still does not match after upgrade; retry manually on the Hosts page",
                        "upgrade.versionStillMismatch",
                        seq,
                    )
                } else {
                    ReconnectOutcome::Done(seq)
                }
            }
            Some(u) if u.restarting && conn_id <= u.restart_after_conn_id && config_ver == u.target_config_ver => {
                if !mismatch {
                    tracker.active.remove(id);
                    ReconnectOutcome::Done(tracker.next_seq())
                } else {
                    ReconnectOutcome::KeepAndShutdownOld
                }
            }
            Some(u) if u.in_progress && !mismatch && config_ver == u.target_config_ver => {
                // Another client already upgraded the daemon while we were still preparing
                tracker.active.remove(id);
                ReconnectOutcome::Done(tracker.next_seq())
            }
            Some(u) if u.in_progress => ReconnectOutcome::KeepInProgress,
            Some(u) if !u.in_progress && !mismatch => {
                let had_seq = u.seq > 0;
                if let Some(old) = tracker.active.remove(id) {
                    if let Some(tx) = old.cancel {
                        let _ = tx.send(true);
                    }
                }
                let seq = had_seq.then(|| tracker.next_seq());
                ReconnectOutcome::ClearWaiting(seq)
            }
            _ => ReconnectOutcome::None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_reconnect_failure_during_upgrade(
        &self,
        id: &str,
        conn_id: u64,
        config_ver: u64,
        msg: &str,
        detail: Option<ErrorDetail>,
        code: Option<&str>,
        is_ssh: bool,
        ssh_was_opened: bool,
    ) {
        let ev = {
            let mut tracker = self.upgrading.lock().unwrap();
            let Some(u) = tracker
                .active
                .get_mut(id)
                .filter(|u| u.restarting && conn_id > u.restart_after_conn_id && config_ver == u.target_config_ver)
            else {
                return;
            };
            // On SSH hosts, fail immediately on any SSH connect/auth/hostkey/channel failure;
            // only tolerate brief `hello` EOF races right after SSH opened while the old daemon exits.
            let immediate = code.is_some() || (is_ssh && !ssh_was_opened);
            if !immediate {
                u.restart_fails += 1;
                if u.restart_fails < 3 {
                    return;
                }
            }
            tracker.active.remove(id);
            let seq = tracker.next_seq();
            let (clean, clean_detail) = Self::format_upgrade_error(msg, detail);
            let full_detail = ErrorDetail::new("upgrade.reconnectFailed")
                .param_cause("cause", clean_detail, clean.clone());
            (format!("Reconnect failed after upgrade: {clean}"), full_detail, seq)
        };
        self.upgrade_event(id, "error", &ev.0, Some(&ev.1), None, ev.2);
    }

    /// Local: the binary is the one shipped in the installer, so a version mismatch means restart.
    /// SSH: only upgrade when the client is newer than the daemon, so two computers on different versions don't keep overwriting each other. Relays can't transfer files, so just notify
    fn should_auto_upgrade(&self, h: &HostConfig, hello: &Value) -> bool {
        match h.kind {
            HostKind::Local => true,
            HostKind::Ssh => hello["buildTime"].as_u64().unwrap_or(0) < yi_proto::build_time(),
            HostKind::Relay | HostKind::Proxy => false,
        }
    }

    fn arm_waiting_upgrade(
        &self,
        id: &str,
        c: &HostConn,
        conn_id: u64,
        config_ver: u64,
    ) -> Option<(u64, tokio::sync::watch::Receiver<bool>)> {
        let mut tracker = self.upgrading.lock().unwrap();
        if self.auto_tried.lock().unwrap().contains(id) {
            return None;
        }
        if c.stop.load(Ordering::SeqCst)
            || c.config_ver.load(Ordering::SeqCst) != config_ver
            || !c.bound_rpc().is_some_and(|b| b.conn_id == conn_id && !b.rpc.is_closed())
        {
            return None;
        }
        // Never overwrite an active upload/restart (`in_progress`).
        // If a stale `waiting` entry remains from a prior connection (e.g. fast SSH reconnect
        // before the previous watcher exited), supersede it seamlessly without emitting a
        // spurious `cancelled` flash, preserving its visible state until the new poll updates it.
        let prev = match tracker.active.get(id) {
            Some(u) if u.in_progress => return None,
            Some(_) => tracker.active.remove(id),
            None => None,
        };
        let (carry_seq, carry_msg, carry_detail) = if let Some(old) = prev {
            if let Some(tx) = old.cancel {
                let _ = tx.send(true);
            }
            (old.seq, old.message, old.detail)
        } else {
            (0, String::new(), None)
        };
        let wait_gen = tracker.next_gen();
        let (tx, rx) = tokio::sync::watch::channel(false);
        tracker.active.insert(
            id.to_string(),
            ActiveUpgrade {
                gen: wait_gen,
                seq: carry_seq,
                phase: "waiting".into(),
                message: carry_msg,
                detail: carry_detail,
                progress: None,
                in_progress: false,
                restarting: false,
                restart_fails: 0,
                target_config_ver: config_ver,
                restart_after_conn_id: 0,
                cancel: Some(tx),
            },
        );
        Some((wait_gen, rx))
    }

    fn has_newer_live_conn(&self, c: &HostConn, conn_id: u64, config_ver: u64) -> bool {
        !c.stop.load(Ordering::SeqCst)
            && c.config_ver.load(Ordering::SeqCst) == config_ver
            && c.bound_rpc()
                .is_some_and(|b| b.conn_id > conn_id && b.config_ver == config_ver && !b.rpc.is_closed())
    }

    fn clear_stale_waiting_upgrade(&self, id: &str) {
        let ev_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            let Some(u) = tracker.active.get(id) else {
                return;
            };
            if u.in_progress {
                return;
            }
            let had_seq = u.seq > 0;
            if let Some(old) = tracker.active.remove(id) {
                if let Some(tx) = old.cancel {
                    let _ = tx.send(true);
                }
            }
            had_seq.then(|| tracker.next_seq())
        };
        if let Some(seq) = ev_seq {
            self.upgrade_event(id, "cancelled", "", None, None, seq);
        }
    }

    /// Auto-upgrade: if turns are running, wait for them to finish (usable as normal meanwhile), then upgrade
    async fn auto_upgrade(
        self: Arc<Self>,
        id: String,
        conn_id: u64,
        config_ver: u64,
        wait_gen: u64,
        mut cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) {
        let c = self.conn(&id);
        let still_valid = |cancelled: bool| -> Option<Arc<RpcConn>> {
            if cancelled || c.stop.load(Ordering::SeqCst) || c.config_ver.load(Ordering::SeqCst) != config_ver {
                return None;
            }
            let bound = c.bound_rpc()?;
            if bound.conn_id != conn_id || bound.rpc.is_closed() {
                return None;
            }
            let st = c.status.lock().unwrap().clone();
            if st["status"] != "connected" || st["versionMismatch"] != json!(true) {
                return None;
            }
            if !self
                .upgrading
                .lock()
                .unwrap()
                .active
                .get(&id)
                .is_some_and(|u| u.gen == wait_gen)
            {
                return None;
            }
            Some(bound.rpc)
        };

        // Copy the bool inside a tiny scope so the `watch::Ref` read-lock guard is always
        // dropped before any subsequent `clear_waiting_upgrade_gen` -> `tx.send(true)` write lock.
        let is_cancelled = |rx: &tokio::sync::watch::Receiver<bool>| -> bool { *rx.borrow() };

        let exit_waiting = |cancelled: bool| {
            // If a newer live connection has already replaced `c.rpc` (e.g. fast reconnect
            // inside `finish_attempt` between `c.rpc.replace(...)` and `arm_waiting_upgrade`),
            // let that connection's `finish_attempt` supersede or clear the waiting state
            // rather than racing ahead and emitting a spurious `cancelled` flash.
            if cancelled || !self.has_newer_live_conn(&c, conn_id, config_ver) {
                self.clear_waiting_upgrade_gen(&id, wait_gen);
            }
        };

        loop {
            let Some(rpc) = still_valid(is_cancelled(&cancel_rx)) else {
                exit_waiting(is_cancelled(&cancel_rx));
                return;
            };
            let busy_res = tokio::select! {
                _ = wait_cancelled(&mut cancel_rx) => {
                    exit_waiting(true);
                    return;
                }
                r = rpc.call("session.list", json!({})) => r,
            };
            let busy = match busy_res {
                Ok(v) => v
                    .as_array()
                    .map(|a| a.iter().filter(|s| matches!(s["status"].as_str(), Some("running" | "waiting-permission"))).count())
                    .unwrap_or(0),
                Err(_) => {
                    if still_valid(is_cancelled(&cancel_rx)).is_none() {
                        exit_waiting(is_cancelled(&cancel_rx));
                        return;
                    }
                    tokio::select! {
                        _ = wait_cancelled(&mut cancel_rx) => {
                            exit_waiting(true);
                            return;
                        }
                        _ = rpc.wait_closed() => {
                            exit_waiting(is_cancelled(&cancel_rx));
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(5)) => continue,
                    }
                }
            };
            if still_valid(is_cancelled(&cancel_rx)).is_none() {
                exit_waiting(is_cancelled(&cancel_rx));
                return;
            }
            if busy == 0 {
                break;
            }
            let msg = format!("{busy} active session(s) running; will upgrade yi-agentd automatically once finished");
            let detail = ErrorDetail::new("upgrade.waitingBusy").param("count", busy);
            if !self.set_upgrade_progress(&id, wait_gen, "waiting", &msg, Some(detail), None) {
                return;
            }
            tokio::select! {
                _ = wait_cancelled(&mut cancel_rx) => {
                    exit_waiting(true);
                    return;
                }
                _ = rpc.wait_closed() => {
                    exit_waiting(is_cancelled(&cancel_rx));
                    return;
                }
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
        }
        let _ = self.upgrade_inner(&id, Some(wait_gen), Some(config_ver)).await;
        exit_waiting(is_cancelled(&cancel_rx));
    }

    /// Swap in the new yi-agentd and make the old process exit; bridge / the system service restart it with the new binary, and attempt confirms the version after reconnecting
    async fn upgrade(self: &Arc<Self>, id: &str) -> Result<()> {
        self.upgrade_inner(id, None, None).await
    }

    async fn upgrade_inner(
        self: &Arc<Self>,
        id: &str,
        expected_wait_gen: Option<u64>,
        expected_config_ver: Option<u64>,
    ) -> Result<()> {
        let c = self.conn(id);
        let cur_ver = c.config_ver.load(Ordering::SeqCst);
        if expected_config_ver.is_some_and(|v| v != cur_ver) {
            return Ok(());
        }
        if expected_wait_gen.is_some() && c.stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let h = self.host(id)?;
        if matches!(h.kind, HostKind::Relay | HostKind::Proxy) {
            return Err(AppError::unsupported(
                "upgrade.relayUnsupported",
                "Relay-connected hosts cannot be upgraded remotely; update Yi Console on that machine",
            )
            .into());
        }
        if let Some(bound) = c.bound_rpc().filter(|b| b.config_ver != cur_ver) {
            bound.rpc.close();
            c.stop.store(false, Ordering::SeqCst);
            if c.running.load(Ordering::SeqCst) {
                c.kick.notify_waiters();
            } else {
                self.clone().ensure_loop(id, None);
            }
            return Err(AppError::busy(
                "upgrade.configChangedWaitReconnect",
                "Host configuration changed and is reconnecting; wait until connected before upgrading",
            )
            .into());
        }
        let (gen, mut cancel_rx) = {
            let mut tracker = self.upgrading.lock().unwrap();
            if let Some(wg) = expected_wait_gen {
                if !tracker.active.get(id).is_some_and(|u| u.gen == wg && !u.in_progress) {
                    return Ok(());
                }
                if let Some(old) = tracker.active.remove(id) {
                    if let Some(tx) = old.cancel {
                        let _ = tx.send(true);
                    }
                }
            } else if let Some(prev) = tracker.active.get(id) {
                if prev.in_progress {
                    return Ok(());
                }
                if let Some(old) = tracker.active.remove(id) {
                    if let Some(tx) = old.cancel {
                        let _ = tx.send(true);
                    }
                }
            }
            let gen = tracker.next_gen();
            let (tx, rx) = tokio::sync::watch::channel(false);
            tracker.active.insert(
                id.to_string(),
                ActiveUpgrade {
                    gen,
                    seq: 0,
                    phase: "uploading".into(),
                    message: String::new(),
                    detail: None,
                    progress: None,
                    in_progress: true,
                    restarting: false,
                    restart_fails: 0,
                    target_config_ver: cur_ver,
                    restart_after_conn_id: 0,
                    cancel: Some(tx),
                },
            );
            // Record the host as tried only once an actual upgrade starts (not while merely waiting
            // for busy sessions), so transient disconnects during `waiting` can re-arm cleanly while
            // failed upload/restart attempts never retry in an infinite loop.
            self.auto_tried.lock().unwrap().insert(id.to_string());
            (gen, rx)
        };

        enum UpgradeStep {
            Ok(Option<(Arc<SshSession>, deploy::Platform, deploy::StagedUpload)>),
            Cancelled,
            Err(anyhow::Error),
        }

        let (upgrade_ssh_guard, upgrade_ssh_slot) = CloseSshOnDrop::new();

        let stage_work = async {
            if h.kind == HostKind::Local {
                // Already synced on connect; confirm once more here
                self.set_upgrade_progress(
                    id,
                    gen,
                    "uploading",
                    "Preparing new yi-agentd...",
                    Some(ErrorDetail::new("upgrade.preparing")),
                    Some(1.0),
                );
                self.local_yi_agentd_async().await?;
                return anyhow::Ok(None);
            }
            if h.kind == HostKind::Ssh {
                self.set_upgrade_progress(
                    id,
                    gen,
                    "uploading",
                    "Detecting remote platform...",
                    Some(ErrorDetail::new("upgrade.detectingPlatform")),
                    Some(0.0),
                );
                // Always open a dedicated SSH session for upgrades so SFTP traffic never contends with live RPC/bulk channels or hangs on a wedged main connection.
                let s = self.ssh_session(&h).await?;
                *upgrade_ssh_slot.lock().unwrap() = Some(s.clone());
                let p = deploy::detect_with_hint(&s, h.remote_os.as_deref()).await?;
                let bin = deploy::local_binary(self.yi_agentd_dir.as_deref(), &p.os, &p.arch).ok_or_else(|| {
                    AppError::unsupported(
                        "upgrade.missingBundledBinary",
                        format!("Client does not bundle yi-agentd-{}-{}", p.os, p.arch),
                    )
                    .param("os", p.os.clone())
                    .param("arch", p.arch.clone())
                })?;
                let me = self.clone();
                let hid = id.to_string();
                let last = std::sync::atomic::AtomicU64::new(0);
                let last_total = std::sync::atomic::AtomicU64::new(0);
                let staged = deploy::stage_upload(&s, &p, &bin, move |sent: u64, total: u64| {
                    // Report every 5% to avoid flooding, and immediately reset when a fallback upload starts.
                    if should_report_upload_progress(&last, &last_total, sent, total) {
                        let sent_mb = format!("{:.1}", sent as f64 / 1048576.0);
                        let total_mb = format!("{:.1}", total as f64 / 1048576.0);
                        me.set_upgrade_progress(
                            &hid,
                            gen,
                            "uploading",
                            &format!("Uploading new yi-agentd ({sent_mb} / {total_mb} MB)"),
                            Some(
                                ErrorDetail::new("upgrade.uploading")
                                    .param("sentMb", sent_mb)
                                    .param("totalMb", total_mb),
                            ),
                            Some(sent as f64 / total.max(1) as f64),
                        );
                    }
                })
                .await?;
                return anyhow::Ok(Some((s, p, staged)));
            }
            anyhow::Ok(None)
        };

        let step = tokio::select! {
            _ = wait_cancelled(&mut cancel_rx) => UpgradeStep::Cancelled,
            res = stage_work => match res {
                Ok(v) => UpgradeStep::Ok(v),
                Err(e) => UpgradeStep::Err(e),
            },
        };

        let staged = match step {
            UpgradeStep::Cancelled => return Ok(()),
            UpgradeStep::Err(e) => {
                let (clean, clean_detail) = Self::format_upgrade_error(&format!("{e:#}"), error_detail(&e));
                let full_detail = ErrorDetail::new("upgrade.failed")
                    .param_cause("cause", clean_detail, clean.clone());
                self.finish_upgrade_gen(id, gen, "error", &format!("Upgrade failed: {clean}"), Some(full_detail));
                return Err(e);
            }
            UpgradeStep::Ok(v) => v,
        };

        let can_commit = !*cancel_rx.borrow_and_update()
            && c.config_ver.load(Ordering::SeqCst) == cur_ver
            && self
                .upgrading
                .lock()
                .unwrap()
                .active
                .get(id)
                .is_some_and(|u| u.gen == gen);
        if !can_commit {
            return Ok(());
        }

        // Non-cancellable commit phase: swap `.new` into target cleanly before triggering restart.
        // Keep the dedicated SSH session and Platform alive until after restart so we can fall back to `yi-agentd stop` if the main RPC is missing or stalled.
        let ssh_restart = if let Some((commit_sess, platform, staged)) = staged {
            if let Err(e) = deploy::commit_upload(&commit_sess, staged).await {
                let (clean, clean_detail) = Self::format_upgrade_error(&format!("{e:#}"), error_detail(&e));
                let full_detail = ErrorDetail::new("upgrade.failed")
                    .param_cause("cause", clean_detail, clean.clone());
                self.finish_upgrade_gen(id, gen, "error", &format!("Upgrade failed: {clean}"), Some(full_detail));
                return Err(e);
            }
            Some((commit_sess, platform))
        } else {
            None
        };

        let restart_detail = ErrorDetail::new("upgrade.restarting");
        let restart_seq = {
            let mut tracker = self.upgrading.lock().unwrap();
            if *cancel_rx.borrow_and_update() || c.config_ver.load(Ordering::SeqCst) != cur_ver {
                return Ok(());
            }
            if !tracker.active.get(id).is_some_and(|u| u.gen == gen) {
                return Ok(());
            }
            let seq = tracker.next_seq();
            let after_conn_id = self.conn_seq.load(Ordering::SeqCst);
            if let Some(u) = tracker.active.get_mut(id) {
                u.seq = seq;
                u.phase = "restarting".into();
                u.message = "Restarting daemon...".into();
                u.detail = Some(restart_detail.clone());
                u.progress = None;
                u.restarting = true;
                u.restart_fails = 0;
                u.restart_after_conn_id = after_conn_id;
            }
            seq
        };
        self.upgrade_event(id, "restarting", "Restarting daemon...", Some(&restart_detail), None, restart_seq);

        self.request_daemon_restart(id, &c, cur_ver, ssh_restart.as_ref())
            .await;
        drop(ssh_restart);
        drop(upgrade_ssh_guard);

        // Reconnect timeout fallback: report an error if not reconnected within a minute, so the UI isn't blocked forever
        let me = self.clone();
        let hid = id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            me.finish_upgrade_gen(
                &hid,
                gen,
                "error",
                "Daemon did not reconnect within 1 minute; check the host status",
                Some(ErrorDetail::new("upgrade.reconnectTimeout")),
            );
        });
        Ok(())
    }

    async fn request_daemon_restart(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        cur_ver: u64,
        ssh_restart: Option<&(Arc<SshSession>, deploy::Platform)>,
    ) {
        let mut stopped_via_rpc = false;
        let stale_or_failed_bound = match c.bound_rpc() {
            Some(bound) if bound.config_ver == cur_ver => {
                let shutdown_res = tokio::time::timeout(
                    Duration::from_secs(3),
                    bound.rpc.call("daemon.shutdown", json!({})),
                )
                .await;
                if matches!(shutdown_res, Ok(Ok(_))) {
                    stopped_via_rpc = true;
                    None
                } else {
                    Some(bound)
                }
            }
            other => other,
        };
        if !stopped_via_rpc {
            if let Some((sess, platform)) = ssh_restart {
                let _ = sess
                    .exec_timeout(&platform.command("stop"), Duration::from_secs(10))
                    .await;
            }
            if let Some(bound) = stale_or_failed_bound {
                bound.rpc.close();
            }
            c.stop.store(false, Ordering::SeqCst);
            if c.running.load(Ordering::SeqCst) {
                c.kick.notify_waiters();
            } else {
                self.clone().ensure_loop(id, None);
            }
        }
        if !c.running.load(Ordering::SeqCst) {
            c.stop.store(false, Ordering::SeqCst);
            self.clone().ensure_loop(id, None);
        }
    }

    /// After reconnecting, catch up events from the largest contiguous seq received for each session
    async fn resubscribe(self: &Arc<Self>, id: &str, c: &Arc<HostConn>, rpc: &Arc<RpcConn>) {
        if !self.lifecycle.lock().unwrap().foreground {
            return;
        }
        Self::restore_paused_subs(c);
        let active_sid = self
            .lifecycle
            .lock()
            .unwrap()
            .active_session
            .as_ref()
            .filter(|(h, _)| h == id)
            .map(|(_, s)| s.clone());
        let mut subs: Vec<(String, i64)> = c
            .subs
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        if let Some(ref active) = active_sid {
            subs.sort_by_key(|(sid, _)| sid != active);
        }
        self.resubscribe_list(id, c, rpc, subs).await;
    }

    async fn resubscribe_list(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        rpc: &Arc<RpcConn>,
        subs: Vec<(String, i64)>,
    ) {
        let retry = self.resubscribe_once(id, c, rpc, subs).await;
        if !retry.is_empty() && !rpc.is_closed() {
            let me = self.clone();
            let c = c.clone();
            let rpc = rpc.clone();
            let id = id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                if rpc.is_closed()
                    || !c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, &rpc))
                    || !me.lifecycle.lock().unwrap().foreground
                    || me.is_attempt_aborted(&c)
                {
                    return;
                }
                let _ = me.resubscribe_once(&id, &c, &rpc, retry).await;
            });
        }
    }

    async fn resubscribe_one(
        &self,
        id: &str,
        c: &HostConn,
        rpc: &Arc<RpcConn>,
        sid: String,
    ) -> Result<Option<(String, i64)>, ()> {
        let _sub_guard = c.sub_lock(&sid).lock_owned().await;
        if rpc.is_closed()
            || !c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, rpc))
            || !self.lifecycle.lock().unwrap().foreground
            || self.is_attempt_aborted(c)
        {
            return Err(());
        }
        let Some(since) = c.subs.lock().unwrap().get(&sid).copied() else {
            // Unsubscribed or removed while waiting: do not resurrect the subscription on the daemon.
            return Ok(None);
        };
        let peer_proto = Self::peer_proto(c);
        match self
            .subscribe(c, rpc, json!({"sessionId": sid, "sinceSeq": since}), peer_proto)
            .await
        {
            Ok(raw) => {
                let mut r = crate::compat::normalize_response_for_proto(
                    yi_proto::methods::SESSION_SUBSCRIBE,
                    raw,
                    peer_proto,
                    None,
                );
                if let Some(max) = r["events"]
                    .as_array()
                    .and_then(|a| a.iter().filter_map(|e| e["seq"].as_i64()).max())
                {
                    if let Some(v) = c.subs.lock().unwrap().get_mut(&sid) {
                        if r["reset"].as_bool() == Some(true) {
                            *v = max;
                        } else {
                            *v = (*v).max(max).max(since);
                        }
                    }
                }
                r["sessionId"] = json!(sid);
                r["sinceSeq"] = json!(since);
                self.emit(json!({"type":"notification","hostId":id,
                    "method":"session.backlog","params":r}));
                Ok(None)
            }
            Err(e) => {
                if error_code(&e) == Some(error_codes::NOT_FOUND)
                    || error_detail(&e).is_some_and(|d| d.key == "session.notFound")
                    || e.to_string().contains("Session not found")
                {
                    c.subs.lock().unwrap().remove(&sid);
                    Ok(None)
                } else if !rpc.is_closed() && error_code(&e) != Some(error_codes::DISCONNECTED) {
                    Ok(Some((sid, since)))
                } else {
                    Ok(None)
                }
            }
        }
    }

    async fn resubscribe_once(
        self: &Arc<Self>,
        id: &str,
        c: &Arc<HostConn>,
        rpc: &Arc<RpcConn>,
        subs: Vec<(String, i64)>,
    ) -> Vec<(String, i64)> {
        if subs.is_empty() {
            return Vec::new();
        }
        let mut iter = subs.into_iter();
        let mut retry: Vec<(String, i64)> = Vec::new();
        // Recover the first session (sorted to the active session by `resubscribe`) first with full bandwidth.
        if let Some((first_sid, _)) = iter.next() {
            match self.resubscribe_one(id, c, rpc, first_sid).await {
                Ok(Some(item)) => retry.push(item),
                Ok(None) => {}
                Err(()) => return Vec::new(),
            }
        }
        let rest: Vec<(String, i64)> = iter.collect();
        if rest.is_empty() {
            return retry;
        }
        // Recover remaining background sessions with bounded concurrency (4) to cut multi-session reconnect RTTs.
        let sem = Arc::new(Semaphore::new(4));
        let mut set = tokio::task::JoinSet::new();
        for (sid, _) in rest {
            let permit = match sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            if rpc.is_closed()
                || !c.rpc().is_some_and(|cur| Arc::ptr_eq(&cur, rpc))
                || !self.lifecycle.lock().unwrap().foreground
                || self.is_attempt_aborted(c)
            {
                return Vec::new();
            }
            let me = self.clone();
            let hid = id.to_string();
            let conn = c.clone();
            let r = rpc.clone();
            set.spawn(async move {
                let _permit = permit;
                me.resubscribe_one(&hid, &conn, &r, sid).await
            });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(Some(item))) => retry.push(item),
                Ok(Ok(None)) => {}
                Ok(Err(())) => {
                    set.abort_all();
                    return Vec::new();
                }
                Err(_) => {}
            }
        }
        retry
    }

    fn on_notify(self: &Arc<Self>, id: &str, c: &Arc<HostConn>, mut n: Notification) {
        let (cached_tools, cached_acp) = {
            let st = c.status.lock().unwrap();
            let tools = if n.method == yi_proto::methods::EV_ACP_AGENTS_UPDATED {
                st["hello"].get("tools").cloned()
            } else {
                None
            };
            let acp = if matches!(
                n.method.as_str(),
                yi_proto::methods::EV_TOOLS_UPDATING | yi_proto::methods::EV_AGENTS_UPDATING
            ) {
                st["hello"].get("acpAgents").cloned()
            } else {
                None
            };
            (tools, acp)
        };
        let (norm_method, norm_params) = crate::compat::normalize_notification(
            &n.method,
            n.params,
            cached_tools.as_ref(),
            cached_acp.as_ref(),
        );
        n.method = norm_method;
        n.params = norm_params;
        if n.method == "session.event" {
            if let (Some(sid), Some(seq)) = (
                n.params["sessionId"].as_str(),
                n.params["event"]["seq"].as_i64(),
            ) {
                let kind = n.params["event"]["kind"].as_str();
                let to_seq = n.params["event"]["toSeq"].as_i64();
                if let Some(v) = c.subs.lock().unwrap().get_mut(sid) {
                    *v = advance_sub_seq(*v, seq, kind, to_seq);
                }
            }
        } else if n.method == "session.removed" {
            if let Some(sid) = n.params["sessionId"].as_str() {
                c.subs.lock().unwrap().remove(sid);
            }
        } else if n.method == yi_proto::methods::EV_AGENTS_UPDATED {
            let mut st = c.status.lock().unwrap();
            if st["hello"].is_object() {
                if let Some(agents) = n.params.get("agents") {
                    st["hello"]["agents"] = agents.clone();
                    crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
                    c.bump_agents_ver();
                } else if let Some(acp) = n.params.get("acpAgents") {
                    st["hello"]["acpAgents"] = acp.clone();
                    c.bump_agents_ver();
                }
            }
        } else if n.method == yi_proto::methods::EV_AGENTS_UPDATING {
            if let Some(agents) = n.params.get("agents").filter(|v| v.is_array()) {
                let mut st = c.status.lock().unwrap();
                if st["hello"].is_object() {
                    st["hello"]["agents"] = agents.clone();
                    crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
                    c.bump_agents_ver();
                }
            }
        }
        if n.method == "client.call" {
            // Remote control from a phone or yi-web, relayed by the local daemon only
            let me = self.clone();
            let c = c.clone();
            let local = id == LOCAL_ID;
            tokio::spawn(async move {
                let call_id = n.params["callId"].clone();
                let cmd = n.params["cmd"].as_str().unwrap_or("").to_string();
                let target = if local {
                    me.exts.lock().unwrap().iter().find(|e| e.handles(&cmd)).cloned()
                } else {
                    None
                };
                let r = match target {
                    Some(ext) => ext.call(&cmd, n.params["args"].clone()).await,
                    None => Err(AppError::unsupported(
                        "client.commandUnsupported",
                        format!("Desktop client cannot execute this command: {cmd}"),
                    )
                    .param("cmd", cmd.clone())
                    .into()),
                };
                let reply = match r {
                    Ok(v) => json!({"callId": call_id, "result": v}),
                    Err(e) => {
                        let mut o = json!({"callId": call_id, "error": format!("{e:#}")});
                        if let Some(code) = error_code(&e) {
                            o["errorCode"] = json!(code);
                        }
                        if let Some(d) = error_detail(&e) {
                            o["errorDetail"] = json!(d);
                        }
                        o
                    }
                };
                let rpc = c.rpc();
                if let Some(rpc) = rpc {
                    let _ = rpc.call("client.result", reply).await;
                }
            });
            return;
        }
        if n.method == "clientMcp.call" {
            // A tool call for this client's own MCP servers (e.g. Notes tools): answered here, never shown to the frontend
            let me = self.clone();
            let c = c.clone();
            let id = id.to_string();
            tokio::spawn(async move {
                let call_id = n.params["callId"].clone();
                let server = n.params["server"].as_str().unwrap_or("");
                let target = me
                    .exts
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|e| e.handles_mcp(server))
                    .cloned();
                let r = match target {
                    Some(ext) => ext.client_mcp(&id, n.params).await,
                    None => Err(AppError::unsupported(
                        "clientMcp.unavailable",
                        "This client does not provide MCP tools",
                    )
                    .into()),
                };
                let reply = match r {
                    Ok(v) => json!({"callId": call_id, "result": v}),
                    Err(e) => {
                        let mut o = json!({"callId": call_id, "error": format!("{e:#}")});
                        if let Some(code) = error_code(&e) {
                            o["errorCode"] = json!(code);
                        }
                        if let Some(d) = error_detail(&e) {
                            o["errorDetail"] = json!(d);
                        }
                        o
                    }
                };
                let rpc = c.rpc();
                if let Some(rpc) = rpc {
                    let _ = rpc.call("clientMcp.result", reply).await;
                }
            });
            return;
        }
        let exts: Vec<Arc<dyn crate::ext::Extension>> = self.exts.lock().unwrap().clone();
        for ext in exts {
            ext.observe(id, &n.method, &n.params);
        }
        if n.method == "resync" {
            let subs: Vec<(String, i64)> = c
                .subs
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            let me = self.clone();
            let c = c.clone();
            let id = id.to_string();
            tokio::spawn(async move {
                let rpc = c.rpc();
                if let Some(rpc) = rpc {
                    me.resubscribe_list(&id, &c, &rpc, subs).await;
                }
            });
            return;
        }
        if self.mobile_mode.load(Ordering::Acquire) {
            self.maybe_emit_native_notify(id, &n.method, &n.params);
        }
        self.emit(json!({"type":"notification","hostId":id,"method":n.method,"params":n.params}));
    }

    fn maybe_emit_native_notify(&self, host_id: &str, method: &str, p: &Value) {
        let Some(hook) = self.notify_hook.lock().unwrap().clone() else {
            return;
        };
        let prefs = self.settings.lock().unwrap().notify.clone();
        if !prefs.enabled {
            return;
        }
        let lc = self.lifecycle.lock().unwrap().clone();
        let host_name = self
            .host(host_id)
            .map(|h| h.name)
            .unwrap_or_else(|_| host_id.to_string());

        match method {
            "notify" => {
                let kind = p["kind"].as_str().unwrap_or("turn_end");
                let want = if kind == "permission" {
                    prefs.on_permission
                } else {
                    prefs.on_turn_end
                };
                if !want {
                    return;
                }
                let sid = p["sessionId"].as_str().unwrap_or("").to_string();
                let viewing = lc.foreground
                    && lc
                        .active_session
                        .as_ref()
                        .is_some_and(|(h, s)| h == host_id && s == &sid);
                if prefs.when != "always" && viewing {
                    return;
                }
                let (title, title_detail, body, body_detail) = if prefs.show_preview {
                    if kind == "rate_limit" && p["limit"].is_object() {
                        let name = p["limit"]["name"].as_str().unwrap_or("");
                        let at = p["limit"]["resumeAt"].as_i64();
                        let probing = p["limit"]["probing"].as_bool().unwrap_or(false);
                        let t = format!("{name} usage limit reached");
                        let td = Some(ErrorDetail::new("notify.usageLimitReached").param("name", name));
                        let (b, b_key) = if at.is_some() || probing {
                            ("Will continue automatically once the limit resets", "notify.usageLimitAutoContinue")
                        } else {
                            ("Will not continue automatically", "notify.usageLimitNoAutoContinue")
                        };
                        (t, td, b.to_string(), Some(ErrorDetail::new(b_key)))
                    } else {
                        (
                            p["title"].as_str().unwrap_or("Yi Console").to_string(),
                            p.get("titleDetail").and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok()),
                            p["body"].as_str().unwrap_or("").to_string(),
                            p.get("bodyDetail").and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok()),
                        )
                    }
                } else {
                    let t = if host_name.trim().is_empty() {
                        "Yi Console".to_string()
                    } else {
                        host_name.clone()
                    };
                    let (b, b_key) = match kind {
                        "permission" => ("A session is waiting for your approval", "notify.hiddenPermission"),
                        "rate_limit" => ("A session reached its usage limit", "notify.hiddenRateLimit"),
                        _ => ("New reply received", "notify.hiddenReply"),
                    };
                    (t, None, b.to_string(), Some(ErrorDetail::new(b_key)))
                };
                let parent_id = p["parentId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let side_chat = p["sideChat"].as_bool().unwrap_or(false) || p["review"].as_bool().unwrap_or(false);
                hook(NativeNotification {
                    host_id: host_id.to_string(),
                    host_name,
                    session_id: sid.clone(),
                    parent_id,
                    side_chat,
                    kind: kind.to_string(),
                    title,
                    title_detail,
                    body,
                    body_detail,
                    tag: format!("{host_id}::{sid}"),
                });
            }
            "bots.event" => {
                let ev = p;
                let Some(ev_type) = ev["type"].as_str() else { return };
                if ev_type != "bots.notify" && ev_type != "bots.attention" && ev_type != "bots.interaction" {
                    return;
                }
                if prefs.when != "always" && lc.foreground {
                    return;
                }
                let (title, title_detail, body, body_detail) = if prefs.show_preview {
                    if ev_type == "bots.notify" {
                        (
                            ev["title"].as_str().unwrap_or("Bot").to_string(),
                            ev.get("titleDetail").and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok()),
                            ev["body"].as_str().unwrap_or("").to_string(),
                            ev.get("bodyDetail").and_then(|v| serde_json::from_value::<ErrorDetail>(v.clone()).ok()),
                        )
                    } else if ev_type == "bots.interaction" {
                        let title = ev["title"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| ev["botName"].as_str().filter(|s| !s.trim().is_empty()))
                            .unwrap_or("Bot")
                            .to_string();
                        let summary = ev["summary"].as_str().unwrap_or("").to_string();
                        (title, None, summary, None)
                    } else {
                        (
                            "Bot needs your attention".to_string(),
                            Some(ErrorDetail::new("notify.botAttention")),
                            ev["text"].as_str().unwrap_or("").to_string(),
                            None,
                        )
                    }
                } else {
                    let t = if host_name.trim().is_empty() {
                        "Yi Console".to_string()
                    } else {
                        host_name.clone()
                    };
                    (
                        t,
                        None,
                        "New Bot notification".to_string(),
                        Some(ErrorDetail::new("notify.hiddenBot")),
                    )
                };
                let sid = ev["sessionId"].as_str().unwrap_or("").to_string();
                let bot_id = ev["botId"].as_str().unwrap_or("");
                let tag = if !sid.is_empty() {
                    format!("{host_id}::{sid}")
                } else {
                    format!("{host_id}::bot::{bot_id}")
                };
                hook(NativeNotification {
                    host_id: host_id.to_string(),
                    host_name,
                    session_id: sid,
                    parent_id: None,
                    side_chat: false,
                    kind: "bot".into(),
                    title,
                    title_detail,
                    body,
                    body_detail,
                    tag,
                });
            }
            _ => {}
        }
    }

    /// The yi-agentd used by the local daemon: first sync the one bundled in the installer to `~/.yi-console/bin`, then use that copy
    async fn local_yi_agentd_async(&self) -> Result<PathBuf> {
        let dir = self.yi_agentd_dir.clone();
        tokio::task::spawn_blocking(move || local_yi_agentd_sync(dir.as_deref())).await?
    }

    async fn ssh_session(&self, h: &HostConfig) -> Result<Arc<SshSession>> {
        let t = h.ssh.clone().ok_or_else(|| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "ssh.missingConfig",
                "Missing SSH configuration",
            )
        })?;
        let jump = if t.jump_host_id.is_empty() {
            None
        } else {
            Some(
                self.host(&t.jump_host_id)?
                    .ssh
                    .ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "ssh.jumpHostNotSsh",
                            "Jump host is not an SSH host",
                        )
                    })?,
            )
        };
        Ok(Arc::new(ssh::connect(&t, jump.as_ref(), self.known.clone()).await?))
    }

    fn media_semaphore(&self, host: &str) -> Arc<tokio::sync::Semaphore> {
        let mut map = self.media_sems.lock().unwrap();
        map.entry(host.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(2)))
            .clone()
    }

    /// Legacy non-range wrapper over `serve_preview_range` (used by tests / simple callers).
    pub async fn serve_preview(&self, url_path: &str) -> Result<(Vec<u8>, &'static str)> {
        let resp = self.serve_preview_range(url_path, None, false).await?;
        let mime: &'static str = match resp.content_type.as_str() {
            "text/html; charset=utf-8" => "text/html; charset=utf-8",
            "text/css; charset=utf-8" => "text/css; charset=utf-8",
            "text/javascript; charset=utf-8" => "text/javascript; charset=utf-8",
            "application/json" => "application/json",
            "image/svg+xml" => "image/svg+xml",
            "image/png" => "image/png",
            "image/jpeg" => "image/jpeg",
            "image/gif" => "image/gif",
            "image/webp" => "image/webp",
            "image/x-icon" => "image/x-icon",
            "image/bmp" => "image/bmp",
            "image/avif" => "image/avif",
            "video/mp4" => "video/mp4",
            "video/webm" => "video/webm",
            "video/quicktime" => "video/quicktime",
            "video/ogg" => "video/ogg",
            "video/x-matroska" => "video/x-matroska",
            "video/x-msvideo" => "video/x-msvideo",
            "audio/mpeg" => "audio/mpeg",
            "audio/wav" => "audio/wav",
            "audio/ogg" => "audio/ogg",
            "audio/mp4" => "audio/mp4",
            "audio/flac" => "audio/flac",
            "audio/aac" => "audio/aac",
            "audio/webm" => "audio/webm",
            "application/pdf" => "application/pdf",
            "text/plain; charset=utf-8" => "text/plain; charset=utf-8",
            "application/xml" => "application/xml",
            _ => "application/octet-stream",
        };
        Ok((resp.body, mime))
    }

    /// Resolve a preview token path without reading file bytes (used by `preview_http`).
    pub(crate) fn resolve_preview_target(&self, url_path: &str) -> Result<crate::preview::ResolvedTarget> {
        self.previews.resolve(url_path)
    }

    /// Lazily start the loopback HTTP/1.1 Range server for streaming audio/video on custom-scheme platforms.
    async fn ensure_media_http_base(self: &Arc<Self>) -> Result<String> {
        let srv = self
            .media_http
            .get_or_try_init(|| crate::preview_http::MediaHttpServer::start(Arc::downgrade(self)))
            .await?;
        Ok(srv.base_url.clone())
    }

    /// Preview files and sandboxed inline artifacts with full HTTP `HEAD` / `Range` (`206` / `416`)
    /// and unified CSP headers. Both Tauri `ahfs`, Android `ipc_bridge`, and `yi-web` `/fsv/` go through here.
    pub async fn serve_preview_range(
        &self,
        url_path: &str,
        range_header: Option<&str>,
        head_only: bool,
    ) -> Result<crate::preview::PreviewResponse> {
        use base64::Engine;
        use crate::preview::{
            browser_root_header_csp, inject_meta_csp, media_header_csp, parse_range_header, pdf_header_csp,
            resolve_byte_range, sandbox_header_csp, sandbox_meta_csp, PreviewFileKind, PreviewResponse,
            ResolvedTarget,
        };

        const LOCAL_RANGE_CHUNK: u64 = 4 * 1024 * 1024;
        const REMOTE_RANGE_CHUNK: u64 = 1024 * 1024;
        const MAX_FULL_SERVE: u64 = 50 * 1024 * 1024;

        let parsed_range = range_header.and_then(parse_range_header);
        let resolved = self.previews.resolve(url_path)?;

        match resolved {
            ResolvedTarget::NotebookShell {
                kind,
                allow_external,
            } => {
                let html = crate::preview::render_notebook_shell(kind, allow_external);
                let total = html.len() as u64;
                let csp = Some(sandbox_header_csp(allow_external, false).to_string());
                Ok(PreviewResponse {
                    status: 200,
                    content_type: "text/html; charset=utf-8".into(),
                    content_length: total,
                    body: if head_only { Vec::new() } else { html },
                    accept_ranges: false,
                    content_range: None,
                    csp,
                })
            }

            ResolvedTarget::Inline {
                html,
                content_type,
                allow_external,
                ..
            } => {
                let total = html.len() as u64;
                let csp = Some(sandbox_header_csp(allow_external, false).to_string());
                if let Some(r) = parsed_range {
                    let Ok((start, end)) = resolve_byte_range(r, total, LOCAL_RANGE_CHUNK) else {
                        return Ok(PreviewResponse {
                            status: 416,
                            content_type: content_type.into(),
                            body: Vec::new(),
                            content_length: 0,
                            accept_ranges: true,
                            content_range: Some(format!("bytes */{total}")),
                            csp,
                        });
                    };
                    let slice = if head_only {
                        Vec::new()
                    } else {
                        html[start as usize..=end as usize].to_vec()
                    };
                    return Ok(PreviewResponse {
                        status: 206,
                        content_type: content_type.into(),
                        content_length: end - start + 1,
                        body: slice,
                        accept_ranges: true,
                        content_range: Some(format!("bytes {start}-{end}/{total}")),
                        csp,
                    });
                }
                Ok(PreviewResponse {
                    status: 200,
                    content_type: content_type.into(),
                    content_length: total,
                    body: if head_only { Vec::new() } else { html },
                    accept_ranges: true,
                    content_range: None,
                    csp,
                })
            }

            ResolvedTarget::RootFile {
                host,
                root,
                path,
                chat_embed,
                ..
            } => {
                let ctype = crate::preview::mime(&path);
                let is_html = ctype.starts_with("text/html");
                let is_pdf = ctype.starts_with("application/pdf");
                let csp = Some(if chat_embed {
                    sandbox_header_csp(false, true).to_string()
                } else if is_pdf {
                    pdf_header_csp().to_string()
                } else {
                    browser_root_header_csp().to_string()
                });

                if self.host(&host).is_ok_and(|h| h.kind == HostKind::Local) {
                    // For chat-embedded HTML documents, inject `<meta>` CSP on full non-range responses.
                    let want_meta = chat_embed && is_html && parsed_range.is_none();
                    let path_c = path.clone();
                    let root_c = root.clone();
                    let slice = tokio::task::spawn_blocking(move || {
                        read_local_preview_slice(
                            &path_c,
                            Some(&root_c),
                            None,
                            if parsed_range.is_some() || head_only {
                                4 * 1024 * 1024 * 1024
                            } else {
                                MAX_FULL_SERVE
                            },
                            if want_meta { None } else { parsed_range },
                            head_only,
                            LOCAL_RANGE_CHUNK,
                        )
                    })
                    .await?
                    .map_err(|e| match e {
                        LocalPreviewErr::IdentityChanged => AppError::coded(
                            error_codes::NOT_FOUND,
                            "preview.expired",
                            "Preview URL has expired",
                        )
                        .into(),
                        LocalPreviewErr::Other(err) => err,
                    })?;
                    return Ok(build_local_slice_response(
                        slice,
                        ctype,
                        csp,
                        if want_meta { Some(sandbox_meta_csp(false, true)) } else { None },
                        head_only,
                    ));
                }

                // Remote RootFile
                if let Some(r) = parsed_range {
                    let _permit = self.media_semaphore(&host).acquire_owned().await?;
                    if let Ok(resp) = self
                        .serve_remote_raw_range(&host, &path, Some(&root), r, head_only, ctype, csp.clone())
                        .await
                    {
                        return Ok(resp);
                    }
                }
                let r = self
                    .rpc(&host, "fs.read", json!({ "path": path, "raw": true, "root": root }))
                    .await?;
                let b64 = r["base64"]
                    .as_str()
                    .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                let mut data = base64::engine::general_purpose::STANDARD.decode(b64)?;
                if chat_embed && is_html && parsed_range.is_none() {
                    if let Ok(s) = std::str::from_utf8(&data) {
                        data = inject_meta_csp(s, sandbox_meta_csp(false, true)).into_bytes();
                    }
                }
                let full_chunk = (data.len() as u64).max(1);
                Ok(slice_in_memory_response(&data, ctype, csp, parsed_range, head_only, full_chunk))
            }

            ResolvedTarget::SingleFile {
                host,
                path,
                token,
                identity,
                max_bytes,
                kind,
                allow_external,
                range_supported,
            } => {
                let ctype = match kind {
                    PreviewFileKind::Html => "text/html; charset=utf-8",
                    _ => crate::preview::mime(&path),
                };
                let csp = match kind {
                    PreviewFileKind::Html => Some(sandbox_header_csp(allow_external, false).to_string()),
                    PreviewFileKind::Pdf => Some(pdf_header_csp().to_string()),
                    PreviewFileKind::Video | PreviewFileKind::Audio => Some(media_header_csp().to_string()),
                    PreviewFileKind::Image => Some(
                        "sandbox; default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'"
                            .to_string(),
                    ),
                    PreviewFileKind::Generic => Some("sandbox; default-src 'none'".to_string()),
                };

                if self.host(&host).is_ok_and(|h| h.kind == HostKind::Local) {
                    if identity.is_none() {
                        self.previews.invalidate_file_token(&token);
                        return Err(AppError::coded(
                            error_codes::NOT_FOUND,
                            "preview.expired",
                            "Preview URL has expired",
                        )
                        .into());
                    }
                    let want_meta = matches!(kind, PreviewFileKind::Html);
                    let path_c = path.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        read_local_preview_slice(
                            &path_c,
                            None,
                            identity,
                            max_bytes,
                            if want_meta { None } else { parsed_range },
                            head_only,
                            LOCAL_RANGE_CHUNK,
                        )
                    })
                    .await?;
                    let slice = match res {
                        Ok(s) => s,
                        Err(LocalPreviewErr::IdentityChanged) => {
                            self.previews.invalidate_file_token(&token);
                            return Err(AppError::coded(
                                error_codes::NOT_FOUND,
                                "preview.expired",
                                "Preview URL has expired",
                            )
                            .into());
                        }
                        Err(LocalPreviewErr::Other(e)) => return Err(e),
                    };
                    if want_meta && !head_only && !yi_proto::media::sniff_html(&slice.data) {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "fs.notHtml",
                            "File is not an HTML file",
                        )
                        .into());
                    }
                    return Ok(build_local_slice_response(
                        slice,
                        ctype,
                        csp,
                        if want_meta {
                            Some(sandbox_meta_csp(allow_external, false))
                        } else {
                            None
                        },
                        head_only,
                    ));
                }

                // Remote SingleFile
                if matches!(kind, PreviewFileKind::Html) {
                    let data = if range_supported {
                        let r = self
                            .rpc(&host, "fs.read", json!({ "path": path, "media": "html", "strict": true }))
                            .await?;
                        let b64 = r["base64"]
                            .as_str()
                            .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                        base64::engine::general_purpose::STANDARD.decode(b64)?
                    } else {
                        let r = self.rpc(&host, "fs.read", json!({ "path": path, "raw": true })).await?;
                        let b64 = r["base64"]
                            .as_str()
                            .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                        let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
                        if !yi_proto::media::sniff_html(&bytes) {
                            return Err(AppError::coded(
                                error_codes::INVALID_PARAMS,
                                "fs.notHtml",
                                "File is not an HTML file",
                            )
                            .into());
                        }
                        bytes
                    };
                    let injected = match std::str::from_utf8(&data) {
                        Ok(s) => inject_meta_csp(s, sandbox_meta_csp(allow_external, false)).into_bytes(),
                        Err(_) => data,
                    };
                    let total = injected.len() as u64;
                    return Ok(PreviewResponse {
                        status: 200,
                        content_type: ctype.into(),
                        content_length: total,
                        body: if head_only { Vec::new() } else { injected },
                        accept_ranges: false,
                        content_range: None,
                        csp,
                    });
                }

                if kind.is_stream_media() {
                    if !range_supported {
                        if let Some((cached, eff_ctype)) = self.legacy_media_cache.lock().unwrap().get(&token) {
                            return Ok(slice_in_memory_response(
                                &cached,
                                &eff_ctype,
                                csp,
                                parsed_range,
                                head_only,
                                LOCAL_RANGE_CHUNK,
                            ));
                        }
                    }
                    let _permit = self.media_semaphore(&host).acquire_owned().await?;
                    let media_name = if matches!(kind, PreviewFileKind::Video) {
                        "video"
                    } else {
                        "audio"
                    };
                    if range_supported {
                        return self
                            .serve_remote_media_range(
                                &host,
                                &path,
                                media_name,
                                parsed_range,
                                head_only,
                                ctype,
                                csp,
                                REMOTE_RANGE_CHUNK,
                            )
                            .await;
                    }
                    // Re-check cache after acquiring semaphore in case a concurrent request just populated it
                    if let Some((cached, eff_ctype)) = self.legacy_media_cache.lock().unwrap().get(&token) {
                        return Ok(slice_in_memory_response(
                            &cached,
                            &eff_ctype,
                            csp,
                            parsed_range,
                            head_only,
                            LOCAL_RANGE_CHUNK,
                        ));
                    }
                    // Legacy remote daemon fallback: fetch raw once (<= 50 MiB), ALWAYS validate magic bytes locally,
                    // and buffer in `legacy_media_cache` so subsequent Range probes/seeks never re-download the file.
                    let r = self.rpc(&host, "fs.read", json!({ "path": path, "raw": true })).await?;
                    let b64 = r["base64"]
                        .as_str()
                        .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                    let data = base64::engine::general_purpose::STANDARD.decode(b64)?;
                    let sniff_kind = if matches!(kind, PreviewFileKind::Video) {
                        yi_proto::media::MediaKind::Video
                    } else {
                        yi_proto::media::MediaKind::Audio
                    };
                    let sniffed = yi_proto::media::sniff_media(sniff_kind, &data).ok_or_else(|| {
                        AppError::coded(
                            error_codes::INVALID_PARAMS,
                            if matches!(kind, PreviewFileKind::Video) {
                                "fs.notVideo"
                            } else {
                                "fs.notAudio"
                            },
                            "File is not a supported media file",
                        )
                    })?;
                    let eff_ctype = if ctype == "application/octet-stream" { sniffed } else { ctype };
                    let data_arc = Arc::new(data);
                    let cached = data_arc.len() <= LEGACY_MEDIA_CACHE_MAX_BYTES;
                    if cached {
                        self.legacy_media_cache.lock().unwrap().insert(
                            token.clone(),
                            eff_ctype.to_string(),
                            data_arc.clone(),
                        );
                    }
                    let max_chunk = if cached {
                        LOCAL_RANGE_CHUNK
                    } else {
                        (data_arc.len() as u64).max(1)
                    };
                    return Ok(slice_in_memory_response(
                        &data_arc,
                        eff_ctype,
                        csp,
                        parsed_range,
                        head_only,
                        max_chunk,
                    ));
                }

                // Remote Image / Pdf / Generic
                let r = self.rpc(&host, "fs.read", json!({ "path": path, "raw": true })).await?;
                let b64 = r["base64"]
                    .as_str()
                    .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                let data = base64::engine::general_purpose::STANDARD.decode(b64)?;
                let full_chunk = (data.len() as u64).max(1);
                Ok(slice_in_memory_response(&data, ctype, csp, parsed_range, head_only, full_chunk))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_remote_media_range(
        &self,
        host: &str,
        path: &str,
        media_name: &str,
        parsed_range: Option<crate::preview::ByteRange>,
        head_only: bool,
        fallback_ctype: &'static str,
        csp: Option<String>,
        max_chunk: u64,
    ) -> Result<crate::preview::PreviewResponse> {
        use base64::Engine;
        use crate::preview::{resolve_byte_range, ByteRange, PreviewResponse};

        if head_only || matches!(parsed_range, Some(ByteRange::Suffix(_))) {
            let probe = self
                .rpc(
                    host,
                    "fs.read",
                    json!({ "path": path, "media": media_name, "strict": true, "probe": true }),
                )
                .await?;
            let total = probe["size"].as_u64().unwrap_or(0);
            let ctype = probe["mimeType"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_ctype)
                .to_string();
            if let Some(r) = parsed_range {
                let Ok((start, end)) = resolve_byte_range(r, total, max_chunk) else {
                    return Ok(PreviewResponse {
                        status: 416,
                        content_type: ctype,
                        body: Vec::new(),
                        content_length: 0,
                        accept_ranges: true,
                        content_range: Some(format!("bytes */{total}")),
                        csp,
                    });
                };
                if head_only {
                    return Ok(PreviewResponse {
                        status: 206,
                        content_type: ctype,
                        body: Vec::new(),
                        content_length: end - start + 1,
                        accept_ranges: true,
                        content_range: Some(format!("bytes {start}-{end}/{total}")),
                        csp,
                    });
                }
                let want = end - start + 1;
                let chunk_r = self
                    .rpc(
                        host,
                        "fs.read",
                        json!({ "path": path, "media": media_name, "strict": true, "offset": start, "length": want }),
                    )
                    .await?;
                let b64 = chunk_r["base64"]
                    .as_str()
                    .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
                let got_end = start + (body.len() as u64).saturating_sub(1);
                return Ok(PreviewResponse {
                    status: 206,
                    content_type: ctype,
                    content_length: body.len() as u64,
                    body,
                    accept_ranges: true,
                    content_range: Some(format!("bytes {start}-{got_end}/{total}")),
                    csp,
                });
            }
            return Ok(PreviewResponse {
                status: 200,
                content_type: ctype,
                body: Vec::new(),
                content_length: total,
                accept_ranges: true,
                content_range: None,
                csp,
            });
        }

        // Single-RTT path for Bounded / FromStart Range requests
        if let Some(r) = parsed_range {
            let (start, want) = match r {
                ByteRange::Bounded { start, end } => {
                    if start > end {
                        return Ok(PreviewResponse {
                            status: 416,
                            content_type: fallback_ctype.into(),
                            body: Vec::new(),
                            content_length: 0,
                            accept_ranges: true,
                            content_range: Some("bytes */*".into()),
                            csp,
                        });
                    }
                    (start, (end - start + 1).min(max_chunk))
                }
                ByteRange::FromStart(start) => (start, max_chunk),
                ByteRange::Suffix(_) => unreachable!(),
            };
            let res = self
                .rpc(
                    host,
                    "fs.read",
                    json!({ "path": path, "media": media_name, "strict": true, "offset": start, "length": want }),
                )
                .await;
            match res {
                Ok(chunk_r) => {
                    let total = chunk_r["size"].as_u64().unwrap_or(0);
                    let ctype = chunk_r["mimeType"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(fallback_ctype)
                        .to_string();
                    if total == 0 || start >= total {
                        return Ok(PreviewResponse {
                            status: 416,
                            content_type: ctype,
                            body: Vec::new(),
                            content_length: 0,
                            accept_ranges: true,
                            content_range: Some(format!("bytes */{total}")),
                            csp,
                        });
                    }
                    let b64 = chunk_r["base64"]
                        .as_str()
                        .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
                    let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
                    if body.is_empty() {
                        return Ok(PreviewResponse {
                            status: 416,
                            content_type: ctype,
                            body: Vec::new(),
                            content_length: 0,
                            accept_ranges: true,
                            content_range: Some(format!("bytes */{total}")),
                            csp,
                        });
                    }
                    let end = start + body.len() as u64 - 1;
                    return Ok(PreviewResponse {
                        status: 206,
                        content_type: ctype,
                        content_length: body.len() as u64,
                        body,
                        accept_ranges: true,
                        content_range: Some(format!("bytes {start}-{end}/{total}")),
                        csp,
                    });
                }
                Err(e) if error_detail(&e).is_some_and(|d| d.key == "fs.invalidRange") => {
                    let total = self
                        .rpc(
                            host,
                            "fs.read",
                            json!({ "path": path, "media": media_name, "strict": true, "probe": true }),
                        )
                        .await
                        .ok()
                        .and_then(|p| p["size"].as_u64())
                        .unwrap_or(0);
                    return Ok(PreviewResponse {
                        status: 416,
                        content_type: fallback_ctype.into(),
                        body: Vec::new(),
                        content_length: 0,
                        accept_ranges: true,
                        content_range: Some(format!("bytes */{total}")),
                        csp,
                    });
                }
                Err(e) => return Err(e),
            }
        }

        // Non-range full GET (<= 50 MiB, e.g. Blob fallback)
        let r = self
            .rpc(host, "fs.read", json!({ "path": path, "media": media_name, "strict": true }))
            .await?;
        let ctype = r["mimeType"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_ctype)
            .to_string();
        let b64 = r["base64"]
            .as_str()
            .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
        let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
        Ok(PreviewResponse {
            status: 200,
            content_type: ctype,
            content_length: body.len() as u64,
            body,
            accept_ranges: true,
            content_range: None,
            csp,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_remote_raw_range(
        &self,
        host: &str,
        path: &str,
        root: Option<&str>,
        range: crate::preview::ByteRange,
        head_only: bool,
        ctype: &'static str,
        csp: Option<String>,
    ) -> Result<crate::preview::PreviewResponse> {
        use base64::Engine;
        use crate::preview::{ByteRange, PreviewResponse};

        let max_chunk: u64 = 1024 * 1024;
        let (start, want) = match range {
            ByteRange::Bounded { start, end } if start <= end => (start, (end - start + 1).min(max_chunk)),
            ByteRange::FromStart(start) => (start, max_chunk),
            _ => return Err(anyhow::anyhow!("unsupported suffix on remote raw range")),
        };
        let r = self
            .rpc(
                host,
                "fs.read",
                json!({ "path": path, "raw": true, "root": root, "offset": start, "length": want }),
            )
            .await?;
        if r["rangeSupported"].as_bool() != Some(true) {
            return Err(anyhow::anyhow!("legacy daemon without range support"));
        }
        let total = r["size"].as_u64().unwrap_or(0);
        if total == 0 || start >= total {
            return Ok(PreviewResponse {
                status: 416,
                content_type: ctype.into(),
                body: Vec::new(),
                content_length: 0,
                accept_ranges: true,
                content_range: Some(format!("bytes */{total}")),
                csp,
            });
        }
        let b64 = r["base64"]
            .as_str()
            .ok_or_else(|| AppError::i18n("preview.readFailed", "Failed to read preview file"))?;
        let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
        let len = body.len() as u64;
        if len == 0 {
            return Ok(PreviewResponse {
                status: 416,
                content_type: ctype.into(),
                body: Vec::new(),
                content_length: 0,
                accept_ranges: true,
                content_range: Some(format!("bytes */{total}")),
                csp,
            });
        }
        let end = start + len - 1;
        Ok(PreviewResponse {
            status: 206,
            content_type: ctype.into(),
            content_length: len,
            body: if head_only { Vec::new() } else { body },
            accept_ranges: true,
            content_range: Some(format!("bytes {start}-{end}/{total}")),
            csp,
        })
    }

    /// One port-forward connection: connects to 127.0.0.1:port on the host
    async fn open_port(&self, id: &str, port: u16) -> Result<(BoxR, BoxW)> {
        let h = self.host(id)?;
        let req = json!({"id": 0, "method": yi_proto::methods::PORT_CONNECT, "params": {"port": port}});
        match h.kind {
            HostKind::Local => {
                let s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
                let (r, w) = s.into_split();
                Ok((Box::new(r), Box::new(w)))
            }
            HostKind::Ssh => {
                // Reuse the session's SSH connection; connect to the host first if not connected
                let s = self.conn(id).ssh_session().filter(|s| !s.is_closed());
                let s = match s {
                    Some(s) => s,
                    None => {
                        return Err(AppError::disconnected(
                            "host.namedNotConnected",
                            format!("{} is not connected", h.name),
                        )
                        .param("name", h.name.clone())
                        .into());
                    }
                };
                match s.direct_tcpip(port).await {
                    Ok(st) => {
                        let (r, w) = tokio::io::split(st);
                        Ok((Box::new(r), Box::new(w)))
                    }
                    // When sshd doesn't allow TCP forwarding, go through yi-agentd bridge
                    Err(_) => {
                        let p = deploy::detect_with_hint(&s, h.remote_os.as_deref()).await?;
                        let st = s.exec_stream(&p.command("bridge")).await?;
                        let (r, w) = tokio::io::split(st);
                        handshake(Box::new(r), Box::new(w), &req, &h.name).await
                    }
                }
            }
            HostKind::Relay | HostKind::Proxy => {
                // Open a new connection to yi-agentd (hosts forwarded through a computer go through proxy.connect first); the first message says which port to connect to
                let c = HostConn::default();
                let (r, w) = self.open_transport(&h, &c, 0, 0).await?;
                handshake(r, w, &req, &h.name).await
            }
        }
    }

    async fn open_transport(&self, h: &HostConfig, c: &HostConn, conn_id: u64, config_ver: u64) -> Result<(BoxR, BoxW)> {
        {
            let mut b = c.bulk.lock().await;
            b.close_all();
            *b = Bulk {
                conn_id,
                ..Bulk::default()
            };
        }
        match h.kind {
            HostKind::Local => {
                if !self.local_supported {
                    return Err(AppError::unsupported(
                        "host.localUnsupported",
                        "Local sessions are not supported on this device",
                    )
                    .into());
                }
                let exe = self.local_yi_agentd_async().await?;
                match crate::localipc::connect().await {
                    Ok(stream) => {
                        c.bulk.lock().await.local = true;
                        let (r, w) = tokio::io::split(stream);
                        Ok((Box::new(r), Box::new(w)))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                        Err(AppError::forbidden("host.daemonPrivilegeMismatch", e.to_string()).into())
                    }
                    Err(_) => {
                        let mut cmd = tokio::process::Command::new(exe);
                        // --local: tells the daemon this is a local client (bridges started remotely over SSH don't pass it, so local-only methods are refused)
                        cmd.args(["bridge", "--local"])
                            .stdin(std::process::Stdio::piped())
                            .stdout(std::process::Stdio::piped())
                            .stderr(std::process::Stdio::null())
                            .kill_on_drop(true);
                        #[cfg(windows)]
                        cmd.creation_flags(0x0800_0000);
                        let mut child = cmd.spawn()?;
                        let r = child.stdout.take().unwrap();
                        let w = child.stdin.take().unwrap();
                        *c.child.lock().unwrap() = Some(child);
                        c.bulk.lock().await.local = true;
                        Ok((Box::new(r), Box::new(w)))
                    }
                }
            }
            HostKind::Proxy => {
                // Forwarded through that computer's yi-agentd: open a new relay connection whose first message says which host to reach; after that it's the target yi-agentd itself
                let via = self.host(h.via_host_id.as_deref().unwrap_or(""))?;
                let cred = yi_link::Credential::parse(via.pairing.as_deref().unwrap_or(""))?;
                let (d, ctrl) = yi_link::client_connect_with_ctrl(&cred, self.stream_policy()).await?;
                *c.stream_ctrl.lock().unwrap() = Some(ctrl);
                let (r, mut w) = tokio::io::split(d);
                let req = json!({"id": 0, "method": yi_proto::methods::PROXY_CONNECT,
                    "params": {"hostId": h.target_id}});
                w.write_all(format!("{req}\n").as_bytes()).await?;
                w.flush().await?;
                let mut br = tokio::io::BufReader::new(r);
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(60), br.read_line(&mut line))
                    .await
                    .map_err(|_| {
                        AppError::timeout(
                            "proxy.connectTargetTimeout",
                            format!("{} timed out connecting to target host", via.name),
                        )
                        .param("name", via.name.clone())
                    })??;
                let v: Value = serde_json::from_str(line.trim()).map_err(|_| {
                    AppError::unsupported(
                        "proxy.daemonTooOld",
                        format!("yi-agentd on {} is too old to support forwarding", via.name),
                    )
                    .param("name", via.name.clone())
                })?;
                if let Some(err_val) = v.get("error").filter(|x| !x.is_null()) {
                    if let Ok(rpc_err) = serde_json::from_value::<yi_proto::RpcError>(err_val.clone()) {
                        return Err(AppError::from_rpc(rpc_err).into());
                    }
                    if let Some(m) = err_val["message"].as_str() {
                        bail!("{m}");
                    }
                }
                Ok((Box::new(br), Box::new(w)))
            }
            HostKind::Relay => {
                let cred = yi_link::Credential::parse(h.pairing.as_deref().unwrap_or(""))?;
                let (d, ctrl) = yi_link::client_connect_with_ctrl(&cred, self.stream_policy()).await?;
                *c.stream_ctrl.lock().unwrap() = Some(ctrl);
                let (r, w) = tokio::io::split(d);
                Ok((Box::new(r), Box::new(w)))
            }
            HostKind::Ssh => {
                *c.ssh.lock().unwrap() = None;
                let s = self.ssh_session(h).await?;
                let p = deploy::detect_with_hint(&s, h.remote_os.as_deref()).await?;
                if !p.yi_agentd_present {
                    let bin = deploy::local_binary(self.yi_agentd_dir.as_deref(), &p.os, &p.arch)
                        .ok_or_else(|| {
                            AppError::unsupported(
                                "deploy.missingBinary",
                                format!(
                                    "NO_YI_AGENTD_BINARY:Remote is {}-{}, but the client does not bundle a matching yi-agentd; install it manually to ~/.yi-console/bin/",
                                    p.os, p.arch
                                ),
                            )
                            .param("os", p.os.clone())
                            .param("arch", p.arch.clone())
                        })?;
                    self.emit(json!({
                        "type": "deploy",
                        "hostId": h.id,
                        "message": format!("First connection, uploading yi-agentd ({}-{})...", p.os, p.arch),
                        "detail": ErrorDetail::new("deploy.uploadingFirstConnect")
                            .param("os", p.os.clone())
                            .param("arch", p.arch.clone()),
                    }));
                    deploy::upload(&s, &p, &bin, |_, _| {}).await?;
                    if h.install_service {
                        self.emit(json!({
                            "type": "deploy",
                            "hostId": h.id,
                            "message": "Registering startup service...",
                            "detail": ErrorDetail::new("deploy.registeringService"),
                        }));
                        match deploy::install_service(&s, &p).await {
                            Ok(m) => self.emit(json!({"type":"deploy","hostId":h.id,"message":m})),
                            Err(e) => {
                                let e_detail = error_detail(&e);
                                let e_msg = format!("{e:#}");
                                self.emit(json!({
                                    "type": "deploy",
                                    "hostId": h.id,
                                    "message": format!("Failed to register startup service (the daemon will still start on demand): {e_msg}"),
                                    "detail": ErrorDetail::new("deploy.registerServiceWarn")
                                        .param_cause("cause", e_detail, e_msg),
                                }));
                            }
                        }
                    }
                }
                {
                    let mut st = self.store.lock().unwrap();
                    if let Some(x) = st.hosts.iter_mut().find(|x| x.id == h.id) {
                        if x.remote_os.as_deref() != Some(&p.os) {
                            x.remote_os = Some(p.os.clone());
                            x.remote_arch = Some(p.arch.clone());
                            let _ = st.save();
                        }
                    }
                }
                let stream = s.exec_stream(&p.command("bridge")).await?;
                *c.ssh.lock().unwrap() = Some(BoundSsh {
                    config_ver,
                    session: s,
                });
                c.bulk.lock().await.cmd = Some(p.command("bridge"));
                let (r, w) = tokio::io::split(stream);
                Ok((Box::new(r), Box::new(w)))
            }
        }
    }
}

/// Closes a dedicated SSH session when dropped (even if the owning future is cancelled externally).
struct CloseSshOnDrop {
    slot: Arc<Mutex<Option<Arc<SshSession>>>>,
}

impl CloseSshOnDrop {
    fn new() -> (Self, Arc<Mutex<Option<Arc<SshSession>>>>) {
        let slot = Arc::new(Mutex::new(None));
        (Self { slot: slot.clone() }, slot)
    }
}

impl Drop for CloseSshOnDrop {
    fn drop(&mut self) {
        if let Some(s) = self.slot.lock().unwrap().take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    s.close().await;
                });
            }
        }
    }
}

/// Wait until the cancellation watch becomes `true` (ignoring sender drops when `false`).
async fn wait_cancelled(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            if *rx.borrow_and_update() {
                return;
            }
            std::future::pending::<()>().await;
        }
    }
}

/// Send the first message and read one line of reply; on success the connection becomes a passthrough
async fn handshake(r: BoxR, mut w: BoxW, req: &Value, name: &str) -> Result<(BoxR, BoxW)> {
    w.write_all(format!("{req}\n").as_bytes()).await?;
    w.flush().await?;
    let mut br = tokio::io::BufReader::new(r);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), br.read_line(&mut line))
        .await
        .map_err(|_| {
            AppError::timeout(
                "forward.timeout",
                format!("Port forwarding timed out on {name}"),
            )
            .param("name", name)
        })??;
    let v: Value = serde_json::from_str(line.trim()).map_err(|_| {
        AppError::unsupported(
            "forward.daemonTooOld",
            format!("yi-agentd on {name} is too old to support port forwarding; please upgrade first"),
        )
        .param("name", name)
    })?;
    if let Some(err_val) = v.get("error").filter(|x| !x.is_null()) {
        if let Ok(rpc_err) = serde_json::from_value::<yi_proto::RpcError>(err_val.clone()) {
            return Err(AppError::from_rpc(rpc_err).into());
        }
        if let Some(m) = err_val["message"].as_str() {
            bail!("{m}");
        }
    }
    if v["result"].is_null() {
        return Err(AppError::unsupported(
            "forward.daemonTooOld",
            format!("yi-agentd on {name} is too old to support port forwarding; please upgrade first"),
        )
        .param("name", name)
        .into());
    }
    Ok((Box::new(br), w))
}

fn pct_decode_fully(input: &str) -> String {
    let mut cur = input.to_string();
    for _ in 0..8 {
        let next = crate::preview::pct_decode(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

fn has_encoded_control_char(s: &str, allow_crlf: bool) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                let b = ((hi << 4) | lo) as u8;
                let is_crlf = b == b'\r' || b == b'\n';
                if (b < 0x20 && !(allow_crlf && is_crlf)) || b == 0x7f {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Validate a URL for `url.open`: allow `http://`, `https://`, and safe RFC 6068 `mailto:` URLs
/// without control/shell chars, percent-encoded control bytes, or non-allowlisted query headers.
fn is_safe_open_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '\\')) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return true;
    }
    if lower.starts_with("mailto:") {
        let rest = &url["mailto:".len()..];
        let (addr, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        if has_encoded_control_char(addr, false)
            || pct_decode_fully(addr).chars().any(|c| c.is_control())
        {
            return false;
        }
        if let Some(q) = query {
            // Reject any percent-encoded control byte (except %0A/%0D newlines inside message body)
            if has_encoded_control_char(q, true) {
                return false;
            }
            // Split on all common query separators (`&`, `;`, `?`) and require strict RFC 6068 header allowlist
            for kv in q.split(['&', ';', '?']) {
                if kv.is_empty() {
                    continue;
                }
                let Some((raw_k, raw_v)) = kv.split_once('=') else {
                    return false;
                };
                // Standard mailto header keys are plain ASCII letters/hyphen and never require percent-encoding
                if raw_k.contains('%') {
                    return false;
                }
                let kl = raw_k.to_ascii_lowercase();
                if !matches!(kl.as_str(), "to" | "cc" | "bcc" | "subject" | "body" | "in-reply-to") {
                    return false;
                }
                // Also inspect fully decoded values to block nested `%00` or `%26attach%3d` smuggling
                let decoded_v = pct_decode_fully(raw_v);
                if decoded_v
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\r' | '\n'))
                {
                    return false;
                }
                for sub in decoded_v.split(['&', ';', '?']).skip(1) {
                    if let Some((sk, _)) = sub.split_once('=') {
                        let skl = sk.trim().to_ascii_lowercase();
                        if skl == "attach" || skl == "attachment" {
                            return false;
                        }
                    }
                }
            }
        }
        return true;
    }
    false
}

/// Open a URL with the system default program
fn open_url(url: &str) -> Result<()> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "ole32")]
        extern "system" {
            fn CoInitializeEx(pv_reserved: *mut std::ffi::c_void, dw_co_init: u32) -> i32;
            fn CoUninitialize();
        }
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut std::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }

        const COINIT_APARTMENTTHREADED: u32 = 0x2;
        const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
        let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
        // Initialize STA COM per Microsoft docs for ShellExecuteW (balanced with CoUninitialize on S_OK/S_FALSE)
        let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1, // SW_SHOWNORMAL
            )
        };
        if hr == 0 || hr == 1 {
            unsafe { CoUninitialize() };
        }
        if rc <= 32 {
            anyhow::bail!("ShellExecuteW failed with code {rc}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/open")
            .arg("--")
            .arg(url)
            .output()?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("open failed ({}): {}", out.status, err.trim());
        }
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    std::process::Command::new("xdg-open").arg(url).spawn()?;
    #[cfg(target_os = "android")]
    return Err(AppError::unsupported(
        "url.openInFrontendOnMobile",
        format!("Open links via the frontend on mobile: {url}"),
    )
    .param("url", url)
    .into());
    #[allow(unreachable_code)]
    Ok(())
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

fn should_report_upload_progress(
    last_pct: &std::sync::atomic::AtomicU64,
    last_total: &std::sync::atomic::AtomicU64,
    sent: u64,
    total: u64,
) -> bool {
    let pct = sent * 100 / total.max(1);
    let prev_pct = last_pct.load(Ordering::Relaxed);
    let prev_total = last_total.load(Ordering::Relaxed);
    if prev_total != total || pct < prev_pct || pct >= prev_pct + 5 || sent == total {
        last_total.store(total, Ordering::Relaxed);
        last_pct.store(pct, Ordering::Relaxed);
        true
    } else {
        false
    }
}

fn local_yi_agentd_sync(yi_agentd_dir: Option<&std::path::Path>) -> Result<PathBuf> {
    let bundled = bundled_yi_agentd_from(yi_agentd_dir)?;
    if let Some(dir) = yi_agentd_dir {
        crate::localbin::sync_extras(dir);
    }
    crate::localbin::sync(&bundled).or_else(|e| {
        if crate::localbin::is_gzip_path(&bundled) {
            let installed = crate::localbin::installed_path();
            if installed.is_file() {
                eprintln!(
                    "failed to sync local yi-agentd from gzip archive, using existing installed binary: {e:#}"
                );
                return Ok(installed);
            }
            return Err(e);
        }
        eprintln!("failed to sync local yi-agentd, falling back to bundled binary: {e:#}");
        Ok(bundled)
    })
}

fn bundled_yi_agentd_from(yi_agentd_dir: Option<&std::path::Path>) -> Result<PathBuf> {
    let exe = if cfg!(windows) { "yi-agentd.exe" } else { "yi-agentd" };
    let os = match std::env::consts::OS {
        "macos" => "macos",
        o => o,
    };
    if let Ok(p) = std::env::var("YI_CONSOLE_AGENTD") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Some(d) = yi_agentd_dir {
        if let Some(p) = deploy::pick_newest_in_dir(d, exe) {
            return Ok(p);
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(d) = me.parent() {
            let p = d.join(exe);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    if let Some(p) = deploy::local_binary(yi_agentd_dir, os, std::env::consts::ARCH) {
        return Ok(p);
    }
    Err(AppError::coded(
        error_codes::NOT_FOUND,
        "deploy.localBinaryNotFound",
        "Local yi-agentd binary not found (you can set the YI_CONSOLE_AGENTD environment variable)",
    )
    .into())
}

#[derive(Debug)]
enum LocalPreviewErr {
    IdentityChanged,
    Other(anyhow::Error),
}

fn open_local_preview_file(p: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(p)
    }
    #[cfg(not(unix))]
    {
        std::fs::File::open(p)
    }
}

fn local_file_identity(file: &std::fs::File, meta: &std::fs::Metadata) -> Result<crate::preview::FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = file;
        Ok(crate::preview::FileIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION};
        let _ = meta;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(AppError::i18n(
                "preview.fileIdentityFailed",
                format!("Failed to read local file identity: {err}"),
            )
            .param("cause", err.to_string())
            .into());
        }
        Ok(crate::preview::FileIdentity {
            dev: info.dwVolumeSerialNumber as u64,
            ino: ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        Err(AppError::unsupported(
            "preview.fileIdentityUnsupported",
            "Local preview file identity verification is not supported on this platform",
        )
        .into())
    }
}

struct LocalPreviewSlice {
    total: u64,
    range: Option<(u64, u64)>,
    unsatisfiable: bool,
    data: Vec<u8>,
}

fn build_local_slice_response(
    slice: LocalPreviewSlice,
    ctype: &'static str,
    csp: Option<String>,
    inject_meta: Option<&'static str>,
    head_only: bool,
) -> crate::preview::PreviewResponse {
    if slice.unsatisfiable {
        return crate::preview::PreviewResponse {
            status: 416,
            content_type: ctype.into(),
            body: Vec::new(),
            content_length: 0,
            accept_ranges: true,
            content_range: Some(format!("bytes */{}", slice.total)),
            csp,
        };
    }
    if let Some((start, end)) = slice.range {
        let len = end - start + 1;
        return crate::preview::PreviewResponse {
            status: 206,
            content_type: ctype.into(),
            content_length: len,
            body: if head_only { Vec::new() } else { slice.data },
            accept_ranges: true,
            content_range: Some(format!("bytes {start}-{end}/{}", slice.total)),
            csp,
        };
    }
    let mut data = slice.data;
    if let Some(meta_csp) = inject_meta {
        if !head_only {
            if let Ok(s) = std::str::from_utf8(&data) {
                data = crate::preview::inject_meta_csp(s, meta_csp).into_bytes();
            }
        }
    }
    let content_length = if head_only { slice.total } else { data.len() as u64 };
    crate::preview::PreviewResponse {
        status: 200,
        content_type: ctype.into(),
        content_length,
        body: if head_only { Vec::new() } else { data },
        accept_ranges: inject_meta.is_none(),
        content_range: None,
        csp,
    }
}

fn slice_in_memory_response(
    data: &[u8],
    ctype: &str,
    csp: Option<String>,
    parsed_range: Option<crate::preview::ByteRange>,
    head_only: bool,
    max_chunk: u64,
) -> crate::preview::PreviewResponse {
    let total = data.len() as u64;
    if let Some(r) = parsed_range {
        let Ok((start, end)) = crate::preview::resolve_byte_range(r, total, max_chunk) else {
            return crate::preview::PreviewResponse {
                status: 416,
                content_type: ctype.into(),
                body: Vec::new(),
                content_length: 0,
                accept_ranges: true,
                content_range: Some(format!("bytes */{total}")),
                csp,
            };
        };
        let len = end - start + 1;
        let body = if head_only {
            Vec::new()
        } else {
            data[start as usize..=end as usize].to_vec()
        };
        return crate::preview::PreviewResponse {
            status: 206,
            content_type: ctype.into(),
            content_length: len,
            body,
            accept_ranges: true,
            content_range: Some(format!("bytes {start}-{end}/{total}")),
            csp,
        };
    }
    crate::preview::PreviewResponse {
        status: 200,
        content_type: ctype.into(),
        content_length: total,
        body: if head_only { Vec::new() } else { data.to_vec() },
        accept_ranges: true,
        content_range: None,
        csp,
    }
}

fn read_local_preview_slice(
    path: &str,
    root: Option<&str>,
    expected_id: Option<crate::preview::FileIdentity>,
    max_bytes: u64,
    range: Option<crate::preview::ByteRange>,
    head_only: bool,
    max_chunk: u64,
) -> std::result::Result<LocalPreviewSlice, LocalPreviewErr> {
    use std::io::{Read, Seek, SeekFrom};
    let mut p = crate::localipc::expand_path(path);
    if let Some(root) = root {
        let root = std::fs::canonicalize(crate::localipc::expand_path(root)).map_err(|e| LocalPreviewErr::Other(e.into()))?;
        let real = std::fs::canonicalize(&p).map_err(|e| LocalPreviewErr::Other(e.into()))?;
        if !real.starts_with(&root) {
            return Err(LocalPreviewErr::Other(
                AppError::forbidden(
                    "preview.outsideRoot",
                    "Cannot read files outside the preview directory",
                )
                .into(),
            ));
        }
        p = real;
    }
    let mut file = open_local_preview_file(&p).map_err(|e| {
        if expected_id.is_some() && e.kind() == std::io::ErrorKind::NotFound {
            LocalPreviewErr::IdentityChanged
        } else {
            LocalPreviewErr::Other(e.into())
        }
    })?;
    let meta = file.metadata().map_err(|e| LocalPreviewErr::Other(e.into()))?;
    if !meta.is_file() {
        return Err(if expected_id.is_some() {
            LocalPreviewErr::IdentityChanged
        } else {
            LocalPreviewErr::Other(
                AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "preview.notAFile",
                    "Not a valid file",
                )
                .into(),
            )
        });
    }
    if let Some(expected) = expected_id {
        let actual = local_file_identity(&file, &meta).map_err(LocalPreviewErr::Other)?;
        if actual != expected {
            return Err(LocalPreviewErr::IdentityChanged);
        }
    }
    let total = meta.len();
    if total > max_bytes {
        return Err(LocalPreviewErr::Other(
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "preview.fileTooLarge",
                "File is too large and exceeds the limit",
            )
            .into(),
        ));
    }
    if let Some(r) = range {
        let Ok((start, end)) = crate::preview::resolve_byte_range(r, total, max_chunk) else {
            return Ok(LocalPreviewSlice {
                total,
                range: None,
                unsatisfiable: true,
                data: Vec::new(),
            });
        };
        if head_only {
            return Ok(LocalPreviewSlice {
                total,
                range: Some((start, end)),
                unsatisfiable: false,
                data: Vec::new(),
            });
        }
        let want = end - start + 1;
        file.seek(SeekFrom::Start(start))
            .map_err(|e| LocalPreviewErr::Other(e.into()))?;
        let mut buf = Vec::with_capacity(want as usize);
        file.take(want)
            .read_to_end(&mut buf)
            .map_err(|e| LocalPreviewErr::Other(e.into()))?;
        let actual_end = if buf.is_empty() {
            return Ok(LocalPreviewSlice {
                total,
                range: None,
                unsatisfiable: true,
                data: Vec::new(),
            });
        } else {
            start + buf.len() as u64 - 1
        };
        return Ok(LocalPreviewSlice {
            total,
            range: Some((start, actual_end)),
            unsatisfiable: false,
            data: buf,
        });
    }
    if head_only {
        return Ok(LocalPreviewSlice {
            total,
            range: None,
            unsatisfiable: false,
            data: Vec::new(),
        });
    }
    let full_cap = max_bytes.min(50 * 1024 * 1024);
    if total > full_cap {
        return Err(LocalPreviewErr::Other(
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "preview.fileTooLarge",
                "File is too large and exceeds the limit",
            )
            .into(),
        ));
    }
    let mut buf = Vec::with_capacity(total as usize);
    file.take(full_cap.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| LocalPreviewErr::Other(e.into()))?;
    if buf.len() as u64 > full_cap {
        return Err(LocalPreviewErr::Other(
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "preview.fileTooLarge",
                "File is too large and exceeds the limit",
            )
            .into(),
        ));
    }
    Ok(LocalPreviewSlice {
        total,
        range: None,
        unsatisfiable: false,
        data: buf,
    })
}

#[cfg_attr(not(test), allow(dead_code))]
fn read_local_preview(
    path: &str,
    root: Option<&str>,
    expected_id: Option<crate::preview::FileIdentity>,
    max_bytes: u64,
) -> std::result::Result<Vec<u8>, LocalPreviewErr> {
    read_local_preview_slice(path, root, expected_id, max_bytes, None, false, 4 * 1024 * 1024).map(|s| s.data)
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

#[cfg(test)]
mod tests {
    use super::{advance_sub_seq, local_file_identity, open_local_preview_file, read_local_preview, LocalPreviewErr};

    #[test]
    fn local_preview_enforces_root_and_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        let outside = dir.path().join("secret.txt");
        std::fs::create_dir_all(&site).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        std::fs::write(site.join("ok.txt"), "hello").unwrap();

        assert_eq!(
            read_local_preview(&site.join("ok.txt").display().to_string(), Some(&site.display().to_string()), None, 50 * 1024 * 1024).unwrap(),
            b"hello"
        );
        assert!(read_local_preview(&outside.display().to_string(), Some(&site.display().to_string()), None, 50 * 1024 * 1024).is_err());
        assert!(read_local_preview(&site.display().to_string(), None, None, 50 * 1024 * 1024).is_err());
    }

    #[test]
    fn local_preview_rejects_replaced_file_and_enforces_limit() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.txt");
        let secret = dir.path().join("secret.txt");
        std::fs::write(&target, "original").unwrap();
        std::fs::write(&secret, "secret-data").unwrap();

        let f = open_local_preview_file(&target).unwrap();
        let meta = f.metadata().unwrap();
        let id_a = local_file_identity(&f, &meta).unwrap();
        drop(f);

        assert_eq!(
            read_local_preview(&target.display().to_string(), None, Some(id_a), 1024).unwrap(),
            b"original"
        );
        assert!(matches!(
            read_local_preview(&target.display().to_string(), None, Some(id_a), 4),
            Err(LocalPreviewErr::Other(_))
        ));

        std::fs::remove_file(&target).unwrap();
        std::fs::rename(&secret, &target).unwrap();

        assert!(matches!(
            read_local_preview(&target.display().to_string(), None, Some(id_a), 1024),
            Err(LocalPreviewErr::IdentityChanged)
        ));
    }

    #[test]
    fn sub_seq_advances_only_contiguously_or_on_clear() {
        assert_eq!(advance_sub_seq(5, 6, Some("assistant_text"), None), 6);
        assert_eq!(advance_sub_seq(5, 8, Some("assistant_text"), None), 5);
        assert_eq!(advance_sub_seq(5, 0, Some("assistant_delta"), None), 5);
        assert_eq!(advance_sub_seq(5, 12, Some("cleared"), None), 12);
        assert_eq!(advance_sub_seq(12, 10, Some("cleared"), None), 12);
        // Rewind bridges truncated gaps when cur >= toSeq - 1, but never masks an earlier genuine gap
        assert_eq!(advance_sub_seq(5, 11, Some("rewound"), Some(6)), 11);
        assert_eq!(advance_sub_seq(4, 11, Some("rewound"), Some(6)), 4);
        assert_eq!(advance_sub_seq(12, 11, Some("rewound"), Some(6)), 12);
        assert_eq!(advance_sub_seq(0, 5, Some("rewound"), Some(1)), 5);
        assert_eq!(advance_sub_seq(5, 11, Some("rewound"), None), 5);
        assert_eq!(advance_sub_seq(5, 6, Some("rewound"), None), 6);
    }

    fn test_hub() -> (tempfile::TempDir, std::sync::Arc<super::ClientHub>, std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        let dir = tempfile::tempdir().unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let ev_sink = events.clone();
        let hub = super::ClientHub::new(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(move |v| ev_sink.lock().unwrap().push(v)),
        );
        (dir, hub, events)
    }

    async fn add_ssh_host(hub: &std::sync::Arc<super::ClientHub>, id: &str, port: u16) {
        hub.call(
            "hosts.save",
            serde_json::json!({
                "host": {
                    "id": id,
                    "name": "Test SSH",
                    "kind": "ssh",
                    "autoConnect": false,
                    "ssh": {
                        "host": "127.0.0.1",
                        "port": port,
                        "user": "u",
                        "auth": "password",
                        "password": "p"
                    }
                }
            }),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn hosts_upgrade_ssh_failure_emits_error_and_clears_state() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", port).await;

        let err = hub
            .call("hosts.upgrade", serde_json::json!({ "id": "ssh-1" }))
            .await
            .unwrap_err();
        assert!(!err.to_string().is_empty());

        let up_evs: Vec<serde_json::Value> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
            .cloned()
            .collect();
        assert!(up_evs.iter().any(|e| e["phase"] == "uploading"), "{up_evs:?}");
        let last = up_evs.last().unwrap();
        assert_eq!(last["phase"], "error", "{up_evs:?}");
        assert!(last["message"].as_str().unwrap_or("").starts_with("Upgrade failed: "), "{last:?}");
        assert_eq!(last["detail"]["key"], "upgrade.failed", "{last:?}");

        let list = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
        assert!(list["upgrades"].as_object().unwrap().is_empty(), "{list:?}");
    }

    #[tokio::test]
    async fn hosts_cancel_upgrade_clears_state_and_emits_cancelled() {
        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", 22).await;

        let (tx, rx) = tokio::sync::watch::channel(false);
        {
            let mut tracker = hub.upgrading.lock().unwrap();
            let seq = tracker.next_seq();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 1,
                    seq,
                    phase: "uploading".into(),
                    message: "Detecting remote platform...".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.detectingPlatform")),
                    progress: Some(0.0),
                    in_progress: true,
                    restarting: false,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 0,
                    cancel: Some(tx),
                },
            );
        }

        let list_before = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
        assert_eq!(list_before["upgrades"]["ssh-1"]["phase"], "uploading");
        assert_eq!(list_before["upgrades"]["ssh-1"]["detail"]["key"], "upgrade.detectingPlatform");
        assert_eq!(list_before["upgrades"]["ssh-1"]["seq"], 1);
        assert_eq!(list_before["upgradeSeq"], 1);

        hub.call("hosts.cancelUpgrade", serde_json::json!({ "id": "ssh-1" }))
            .await
            .unwrap();
        assert!(*rx.borrow());

        let list_after = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
        assert!(list_after["upgrades"].as_object().unwrap().is_empty());
        assert_eq!(list_after["upgradeSeq"], 2);

        let evs = events.lock().unwrap();
        let cancel_ev = evs
            .iter()
            .find(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "cancelled")
            .unwrap();
        assert_eq!(cancel_ev["seq"], 2);
    }

    #[tokio::test]
    async fn restarting_ssh_connect_failure_immediately_emits_error() {
        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", 22).await;

        {
            let mut tracker = hub.upgrading.lock().unwrap();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 1,
                    seq: 1,
                    phase: "restarting".into(),
                    message: "Restarting daemon...".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                    progress: None,
                    in_progress: true,
                    restarting: true,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 5,
                    cancel: None,
                },
            );
        }

        hub.handle_reconnect_failure_during_upgrade("ssh-1", 6, 0, "SSH connection failed: connection refused", None, None, true, false);
        assert!(hub.upgrading.lock().unwrap().active.is_empty());
        {
            let evs = events.lock().unwrap();
            let last = evs.last().unwrap();
            assert_eq!(last["type"], "upgrade");
            assert_eq!(last["phase"], "error");
            assert!(last["message"].as_str().unwrap_or("").starts_with("Reconnect failed after upgrade: "), "{last:?}");
            assert_eq!(last["detail"]["key"], "upgrade.reconnectFailed", "{last:?}");
        }

        // Transient post-SSH hello failure tolerates two retries before failing on the third
        events.lock().unwrap().clear();
        {
            let mut tracker = hub.upgrading.lock().unwrap();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 2,
                    seq: 2,
                    phase: "restarting".into(),
                    message: "Restarting daemon...".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                    progress: None,
                    in_progress: true,
                    restarting: true,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 6,
                    cancel: None,
                },
            );
        }
        hub.handle_reconnect_failure_during_upgrade("ssh-1", 7, 0, "Connection closed", None, None, true, true);
        hub.handle_reconnect_failure_during_upgrade("ssh-1", 7, 0, "Connection closed", None, None, true, true);
        assert_eq!(hub.upgrading.lock().unwrap().active.get("ssh-1").unwrap().restart_fails, 2);
        assert!(events.lock().unwrap().is_empty());

        hub.handle_reconnect_failure_during_upgrade("ssh-1", 7, 0, "Connection closed", None, None, true, true);
        assert!(hub.upgrading.lock().unwrap().active.is_empty());
        assert_eq!(events.lock().unwrap().last().unwrap()["phase"], "error");

        // Fatal code fails immediately even when ssh_was_opened is true
        events.lock().unwrap().clear();
        {
            let mut tracker = hub.upgrading.lock().unwrap();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 3,
                    seq: 3,
                    phase: "restarting".into(),
                    message: "Restarting daemon...".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                    progress: None,
                    in_progress: true,
                    restarting: true,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 7,
                    cancel: None,
                },
            );
        }
        hub.handle_reconnect_failure_during_upgrade(
            "ssh-1",
            8,
            0,
            "AUTH_FAILED:Authentication failed (user u, method key)",
            None,
            Some("AUTH_FAILED"),
            true,
            true,
        );
        assert!(hub.upgrading.lock().unwrap().active.is_empty());
        assert_eq!(events.lock().unwrap().last().unwrap()["phase"], "error");
    }

    #[tokio::test]
    async fn stale_upgrade_generation_cannot_cancel_newer_upgrade() {
        let (_dir, hub, events) = test_hub();
        {
            let mut tracker = hub.upgrading.lock().unwrap();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 2,
                    seq: 1,
                    phase: "restarting".into(),
                    message: "Restarting daemon...".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                    progress: None,
                    in_progress: true,
                    restarting: true,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 0,
                    cancel: None,
                },
            );
        }

        assert!(!hub.finish_upgrade_gen("ssh-1", 1, "error", "stale", None));
        assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));
        assert!(events.lock().unwrap().is_empty());

        assert!(hub.finish_upgrade_gen(
            "ssh-1",
            2,
            "done",
            "Upgrade complete",
            Some(yi_proto::ErrorDetail::new("upgrade.done")),
        ));
        assert!(hub.upgrading.lock().unwrap().active.is_empty());
        assert_eq!(events.lock().unwrap().last().unwrap()["phase"], "done");
    }

    #[tokio::test]
    async fn disconnect_cancels_active_upgrade() {
        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", 22).await;

        let (tx, rx) = tokio::sync::watch::channel(false);
        {
            let mut tracker = hub.upgrading.lock().unwrap();
            let seq = tracker.next_seq();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 1,
                    seq,
                    phase: "uploading".into(),
                    message: "Detecting remote platform...".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.detectingPlatform")),
                    progress: Some(0.0),
                    in_progress: true,
                    restarting: false,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 0,
                    cancel: Some(tx),
                },
            );
        }

        hub.call("hosts.disconnect", serde_json::json!({ "id": "ssh-1" }))
            .await
            .unwrap();
        assert!(*rx.borrow());
        assert!(hub.upgrading.lock().unwrap().active.is_empty());
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "cancelled"));
    }

    #[tokio::test]
    async fn upgrade_events_and_snapshot_have_monotonic_seq() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", port).await;

        let _ = hub.call("hosts.upgrade", serde_json::json!({ "id": "ssh-1" })).await;
        let seqs: Vec<u64> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
            .map(|e| e["seq"].as_u64().expect("upgrade event must carry seq"))
            .collect();
        assert!(seqs.len() >= 2, "{seqs:?}");
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seqs not strictly increasing: {seqs:?}");

        let list = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
        assert_eq!(list["upgradeSeq"].as_u64(), seqs.last().copied());
    }

    #[tokio::test]
    async fn hosts_save_config_change_bumps_ver_and_cancels_upgrade_and_blocks_stale_config() {
        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", 22).await;
        hub.auto_tried.lock().unwrap().insert("ssh-1".into());

        let (tx, rx) = tokio::sync::watch::channel(false);
        {
            let mut tracker = hub.upgrading.lock().unwrap();
            let seq = tracker.next_seq();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 1,
                    seq,
                    phase: "uploading".into(),
                    message: "Uploading...".into(),
                    detail: None,
                    progress: Some(0.5),
                    in_progress: true,
                    restarting: false,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 0,
                    cancel: Some(tx),
                },
            );
        }

        // Save with a changed port -> bumps config_ver, clears auto_tried, cancels upgrade
        add_ssh_host(&hub, "ssh-1", 2222).await;
        assert_eq!(hub.conn("ssh-1").config_ver.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!hub.auto_tried.lock().unwrap().contains("ssh-1"));
        assert!(*rx.borrow());
        assert!(hub.upgrading.lock().unwrap().active.is_empty());
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "cancelled"));

        // Mismatched config_ver blocks stale reconnect failure / completion
        {
            let mut tracker = hub.upgrading.lock().unwrap();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 2,
                    seq: 2,
                    phase: "restarting".into(),
                    message: "Restarting daemon...".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                    progress: None,
                    in_progress: true,
                    restarting: true,
                    restart_fails: 0,
                    target_config_ver: 1,
                    restart_after_conn_id: 0,
                    cancel: None,
                },
            );
        }
        assert_eq!(
            hub.evaluate_reconnect_upgrade("ssh-1", 5, 0, true),
            super::ReconnectOutcome::KeepInProgress
        );
        hub.handle_reconnect_failure_during_upgrade("ssh-1", 5, 0, "SSH connection failed: old", None, None, true, false);
        assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));
    }

    #[tokio::test]
    async fn pre_restart_conn_does_not_fail_or_consume_restarting_upgrade() {
        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", 22).await;

        {
            let mut tracker = hub.upgrading.lock().unwrap();
            let seq = tracker.next_seq();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 1,
                    seq,
                    phase: "restarting".into(),
                    message: "Restarting daemon...".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.restarting")),
                    progress: None,
                    in_progress: true,
                    restarting: true,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 5,
                    cancel: None,
                },
            );
        }

        // Pre-restart connection (conn_id <= 5) returning old version keeps restarting & requests shutdown
        assert_eq!(
            hub.evaluate_reconnect_upgrade("ssh-1", 5, 0, true),
            super::ReconnectOutcome::KeepAndShutdownOld
        );
        assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));

        // Pre-restart connection failure (conn_id <= 5) does not abort restarting
        hub.handle_reconnect_failure_during_upgrade("ssh-1", 5, 0, "SSH connection failed: old", None, None, true, false);
        assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));
        assert!(events.lock().unwrap().is_empty());

        // Post-restart connection (conn_id > 5) with mismatch fails immediately
        assert!(matches!(
            hub.evaluate_reconnect_upgrade("ssh-1", 6, 0, true),
            super::ReconnectOutcome::Error(_, _, 2)
        ));
        assert!(hub.upgrading.lock().unwrap().active.is_empty());
    }

    #[tokio::test]
    async fn cancelled_waiting_upgrade_cannot_promote_to_uploading() {
        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", 22).await;

        let (tx, rx) = tokio::sync::watch::channel(false);
        {
            let mut tracker = hub.upgrading.lock().unwrap();
            let seq = tracker.next_seq();
            tracker.active.insert(
                "ssh-1".into(),
                super::ActiveUpgrade {
                    gen: 1,
                    seq,
                    phase: "waiting".into(),
                    message: "1 active session(s) running; will upgrade yi-agentd automatically once finished".into(),
                    detail: Some(yi_proto::ErrorDetail::new("upgrade.waitingBusy").param("count", 1usize)),
                    progress: None,
                    in_progress: false,
                    restarting: false,
                    restart_fails: 0,
                    target_config_ver: 0,
                    restart_after_conn_id: 0,
                    cancel: Some(tx),
                },
            );
        }

        hub.call("hosts.cancelUpgrade", serde_json::json!({ "id": "ssh-1" }))
            .await
            .unwrap();
        assert!(*rx.borrow());

        // Auto-upgrade attempt after cancel must return Ok(()) without promoting to uploading
        hub.upgrade_inner("ssh-1", Some(1), Some(0)).await.unwrap();
        assert!(hub.upgrading.lock().unwrap().active.is_empty());
        assert!(!events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "uploading"));
    }

    #[test]
    fn adaptive_heartbeat_ramps_up_and_backs_off_per_network() {
        let mut hb = super::AdaptiveHeartbeat::default();
        // Holds at 45s during first 2 minutes in background
        assert_eq!(hb.current_secs("cellular", 30), 45);
        assert_eq!(hb.record_ok("cellular", 60), 45);
        // After 2 minutes, 2 consecutive oks step through 45 -> 90 -> 150 -> 210 -> 240
        assert_eq!(hb.record_ok("cellular", 130), 45);
        assert_eq!(hb.record_ok("cellular", 180), 90);
        assert_eq!(hb.record_ok("cellular", 270), 90);
        assert_eq!(hb.record_ok("cellular", 360), 150);
        // Failure steps back and clamps ceiling for cellular without affecting wifi
        assert_eq!(hb.record_fail("cellular"), 90);
        assert_eq!(hb.record_ok("cellular", 450), 90);
        assert_eq!(hb.record_ok("cellular", 540), 90);
        assert_eq!(hb.record_ok("wifi", 130), 45);
        assert_eq!(hb.record_ok("wifi", 180), 90);
    }

    #[tokio::test]
    async fn mobile_notify_hook_filters_active_session_and_respects_show_preview() {
        let (_dir, hub, _events) = test_hub();
        add_ssh_host(&hub, "h1", 22).await;
        hub.enable_mobile_mode();

        let notes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<super::NativeNotification>::new()));
        let notes_c = notes.clone();
        hub.set_notify_hook(std::sync::Arc::new(move |n| notes_c.lock().unwrap().push(n)));

        let cancelled = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let cancelled_c = cancelled.clone();
        hub.set_cancel_notify_hook(std::sync::Arc::new(move |tag| cancelled_c.lock().unwrap().push(tag.to_string())));

        let conn = hub.conn("h1");
        let n_turn = yi_proto::Notification {
            method: "notify".into(),
            params: serde_json::json!({
                "sessionId": "s1",
                "title": "Claude reply finished",
                "body": "Secret code diff",
                "kind": "turn_end"
            }),
        };

        // Foreground + viewing h1::s1 + when=away -> suppressed
        hub.set_ui_state(Some(true), Some(Some(("h1".into(), "s1".into()))), Some("en".into()));
        assert_eq!(cancelled.lock().unwrap().as_slice(), &["h1::s1"]);
        hub.on_notify("h1", &conn, n_turn.clone());
        assert!(notes.lock().unwrap().is_empty());

        // Background + show_preview=true -> emits full title & body
        hub.set_ui_state(Some(false), Some(None), None);
        hub.on_notify("h1", &conn, n_turn.clone());
        {
            let g = notes.lock().unwrap();
            assert_eq!(g.len(), 1);
            assert_eq!(g[0].title, "Claude reply finished");
            assert_eq!(g[0].body, "Secret code diff");
            assert_eq!(g[0].tag, "h1::s1");
        }

        // Disable showPreview -> hides sensitive details
        notes.lock().unwrap().clear();
        hub.call("client.setSettings", serde_json::json!({ "settings": { "notify": { "showPreview": false } } }))
            .await
            .unwrap();
        let n_perm = yi_proto::Notification {
            method: "notify".into(),
            params: serde_json::json!({
                "sessionId": "s2",
                "title": "Bash awaiting approval",
                "body": "rm -rf secret",
                "kind": "permission"
            }),
        };
        hub.on_notify("h1", &conn, n_perm);
        {
            let g = notes.lock().unwrap();
            assert_eq!(g.len(), 1);
            assert_eq!(g[0].title, "Test SSH");
            assert_eq!(g[0].body, "A session is waiting for your approval");
            assert_eq!(g[0].body_detail.as_ref().map(|d| d.key.as_str()), Some("notify.hiddenPermission"));
            assert!(!g[0].body.contains("rm -rf"));
        }
    }

    #[test]
    fn fatal_code_recognizes_structured_and_english_pairing_errors() {
        let coded: anyhow::Error = yi_proto::AppError::coded(
            yi_proto::error_codes::PAIRING_INVALID,
            "relay.deviceRevoked",
            "revoked",
        )
        .into();
        assert_eq!(super::fatal_code(&coded, &format!("{coded:#}")), Some("PAIRING_INVALID"));

        for msg in [
            "relay rejected: forbidden (4403)",
            "relay rejected: revoked (4410)",
            "this computer has removed your device; pair again",
            "please re-pair this device",
            "device identity verification failed: peer is not the computer originally paired",
            "this device has not completed pairing yet",
            "pairing has not been completed",
            "outdated relay version?",
            "outdated pairing link version",
            "incompatible older version",
        ] {
            let e = anyhow::anyhow!("{msg}");
            assert_eq!(super::fatal_code(&e, msg), Some("PAIRING_INVALID"), "msg={msg}");
        }

        let hk = anyhow::anyhow!("HOSTKEY_UNKNOWN:SHA256:abc");
        assert_eq!(super::fatal_code(&hk, &hk.to_string()), Some(crate::ssh::ERR_HOSTKEY_UNKNOWN));

        let transient = anyhow::anyhow!("connection timed out");
        assert_eq!(super::fatal_code(&transient, &transient.to_string()), None);
    }

    #[tokio::test]
    async fn client_settings_returns_structured_detected_proxy_detail() {
        let manual = super::proxy_source_detail("127.0.0.1:7897".into(), yi_link::proxy::ProxySource::Manual);
        assert_eq!(manual.key, "proxy.detectedManual");
        assert_eq!(manual.params["addr"], "127.0.0.1:7897");

        let env = super::proxy_source_detail(
            "10.0.0.1:3128".into(),
            yi_link::proxy::ProxySource::Env("HTTPS_PROXY".into()),
        );
        assert_eq!(env.key, "proxy.detectedEnv");
        assert_eq!(env.params["addr"], "10.0.0.1:3128");
        assert_eq!(env.params["name"], "HTTPS_PROXY");

        let sys = super::proxy_source_detail("127.0.0.1:10809".into(), yi_link::proxy::ProxySource::System);
        assert_eq!(sys.key, "proxy.detectedSystem");
        assert_eq!(sys.params["addr"], "127.0.0.1:10809");

        let (_dir, hub, _events) = test_hub();
        let g = hub.call("client.getSettings", serde_json::json!({})).await.unwrap();
        assert!(g.as_object().unwrap().contains_key("detectedProxyDetail"));
    }

    fn attach_fake_rpc(
        hub: &std::sync::Arc<super::ClientHub>,
        id: &str,
        respond_to_ping: bool,
    ) -> (tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (client_s, server_s) = tokio::io::duplex(8192);
        let (cr, cw) = tokio::io::split(client_s);
        let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
        let conn = hub.conn(id);
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
            conn_id: 1,
            config_ver: 0,
            rpc,
        });
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_c = seen.clone();
        let handle = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(server_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let method = v["method"].as_str().unwrap_or("").to_string();
                seen_c.lock().unwrap().push(method.clone());
                if method == "ping" && !respond_to_ping {
                    // Simulate blackholed half-open TCP socket
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    break;
                }
                let result = match method.as_str() {
                    "ping" => serde_json::json!({ "ok": true }),
                    "client.state" => serde_json::json!({ "background": v["params"]["background"] }),
                    _ => serde_json::json!({}),
                };
                let resp = serde_json::json!({ "id": v["id"], "result": result });
                if sw.write_all(format!("{resp}\n").as_bytes()).await.is_err() {
                    break;
                }
                let _ = sw.flush().await;
            }
        });
        (handle, seen)
    }

    #[tokio::test]
    async fn foreground_resume_and_heartbeat_tick_probe_and_teardown_dead_connections() {
        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "h-ok", 22).await;
        add_ssh_host(&hub, "h-dead", 22).await;
        hub.enable_mobile_mode();

        let (t1, seen1) = attach_fake_rpc(&hub, "h-ok", true);
        let (t2, _seen2) = attach_fake_rpc(&hub, "h-dead", false);

        // Background + heartbeat tick: h-ok survives, h-dead is torn down
        hub.set_lifecycle_state(false, None);
        let next_secs = hub.on_heartbeat_tick().await;
        assert_eq!(next_secs, 45);
        assert!(hub.connected("h-ok"));
        assert!(!hub.connected("h-dead"));
        assert!(seen1.lock().unwrap().iter().any(|m| m == "ping"));

        // Re-attach healthy h-ok and test short vs long foreground resume
        hub.on_foreground_resume(5);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(hub.connected("h-ok"));
        assert!(seen1.lock().unwrap().iter().any(|m| m == "client.state"));
        assert!(events.lock().unwrap().iter().any(|e| e["type"] == "lifecycle.resumed" && e["suspendedSecs"] == 5));

        // Long suspend (>= 20s) forces immediate teardown without waiting for ping timeout
        hub.set_lifecycle_state(false, None);
        hub.on_foreground_resume(25);
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(!hub.connected("h-ok"));

        // Network offline pauses reconnect & schedules 0s heartbeat; online unpauses
        hub.on_network_changed(false, "cellular".into());
        assert!(hub.is_reconnect_paused());
        assert_eq!(hub.on_heartbeat_tick().await, 0);
        hub.on_network_changed(true, "wifi".into());
        assert!(!hub.is_reconnect_paused());

        t1.abort();
        t2.abort();
    }

    fn attach_delayed_methods_rpc(
        hub: &std::sync::Arc<super::ClientHub>,
        id: &str,
        conn_id: u64,
        ping_delay: std::time::Duration,
        client_state_delay: std::time::Duration,
        legacy_no_client_state: bool,
    ) -> (tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>, std::sync::Arc<crate::rpc::RpcConn>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (client_s, server_s) = tokio::io::duplex(8192);
        let (cr, cw) = tokio::io::split(client_s);
        let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
        let conn = hub.conn(id);
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
            conn_id,
            config_ver: 0,
            rpc: rpc.clone(),
        });
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_c = seen.clone();
        let handle = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(server_s);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let writer = tokio::spawn(async move {
                while let Some(msg) = rx.recv().await {
                    if sw.write_all(msg.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = sw.flush().await;
                }
            });
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let method = v["method"].as_str().unwrap_or("").to_string();
                seen_c.lock().unwrap().push((method.clone(), v["params"].clone()));
                let delay = if method == "ping" {
                    ping_delay
                } else if method == "client.state" {
                    client_state_delay
                } else {
                    std::time::Duration::ZERO
                };
                let tx_c = tx.clone();
                tokio::spawn(async move {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let resp = if legacy_no_client_state && method == "client.state" {
                        serde_json::json!({
                            "id": v["id"],
                            "error": { "code": yi_proto::error_codes::METHOD_NOT_FOUND, "message": "not found" }
                        })
                    } else {
                        let result = match method.as_str() {
                            "ping" => serde_json::json!({ "ok": true }),
                            "session.subscribe" => serde_json::json!({ "events": [], "hasMore": false }),
                            _ => serde_json::json!({}),
                        };
                        serde_json::json!({ "id": v["id"], "result": result })
                    };
                    let _ = tx_c.send(format!("{resp}\n"));
                });
            }
            writer.abort();
        });
        (handle, seen, rpc)
    }

    fn attach_delayed_ping_rpc(
        hub: &std::sync::Arc<super::ClientHub>,
        id: &str,
        ping_delay: std::time::Duration,
        legacy_no_client_state: bool,
    ) -> (tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>, std::sync::Arc<crate::rpc::RpcConn>) {
        attach_delayed_methods_rpc(hub, id, 1, ping_delay, std::time::Duration::ZERO, legacy_no_client_state)
    }

    #[tokio::test]
    async fn mobile_headless_start_and_suspend_disconnect_respects_network_changes() {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new_mobile(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
            true,
            false,
            false,
        );
        assert!(hub.stream_policy().interval.is_none());

        let scheduled = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let sched_c = scheduled.clone();
        hub.set_heartbeat_schedule_hook(std::sync::Arc::new(move |s| sched_c.lock().unwrap().push(s)));
        hub.sync_heartbeat_schedule();
        assert_eq!(scheduled.lock().unwrap().as_slice(), &[45]);

        let notes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<super::NativeNotification>::new()));
        let notes_c = notes.clone();
        hub.set_notify_hook(std::sync::Arc::new(move |n| notes_c.lock().unwrap().push(n)));
        add_ssh_host(&hub, "h1", 22).await;
        let conn = hub.conn("h1");
        hub.on_notify(
            "h1",
            &conn,
            yi_proto::Notification {
                method: "bots.event".into(),
                params: serde_json::json!({
                    "type": "bots.notify", "title": "Bot", "body": "Ready", "botId": "b1"
                }),
            },
        );
        assert_eq!(notes.lock().unwrap().len(), 1);

        let (t, _seen, _rpc) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::ZERO, false);
        assert!(hub.connected("h1"));
        hub.suspend_and_disconnect();
        assert!(!hub.connected("h1"));
        assert!(hub.is_reconnect_paused());
        assert_eq!(scheduled.lock().unwrap().last().copied(), Some(0));

        // Network changes while explicitly suspended must NOT resume reconnect or reschedule alarms
        hub.on_network_changed(false, "wifi".into());
        hub.on_network_changed(true, "wifi".into());
        assert!(hub.is_reconnect_paused());
        assert_eq!(scheduled.lock().unwrap().last().copied(), Some(0));

        hub.on_foreground_resume(0);
        assert!(!hub.is_reconnect_paused());
        t.abort();
    }

    #[tokio::test]
    async fn foreground_resume_with_bg_service_keeps_conn_and_restores_legacy_paused_subs() {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new_mobile(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
            true,
            false,
            false,
        );
        add_ssh_host(&hub, "h1", 22).await;
        let (t1, seen1, rpc1) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::ZERO, true);

        // Simulate legacy daemon entering background -> moves subs to paused_subs
        let conn = hub.conn("h1");
        conn.subs.lock().unwrap().insert("s-legacy".into(), 12);
        super::ClientHub::apply_client_state_rpc(&conn, &rpc1, true).await;
        assert!(conn.subs.lock().unwrap().is_empty());
        assert_eq!(conn.paused_subs.lock().unwrap().len(), 1);

        // Even after >= 20s in background, Android bg_service probes instead of blind teardown
        hub.on_foreground_resume(120);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(hub.connected("h1"));
        assert!(seen1.lock().unwrap().iter().any(|(m, p)| m == "session.subscribe" && p["sessionId"] == "s-legacy"));

        // And if legacy sub was paused and connection later dropped before resume, resubscribe still restores it
        super::ClientHub::apply_client_state_rpc(&conn, &rpc1, true).await;
        assert_eq!(conn.paused_subs.lock().unwrap().len(), 1);
        assert!(super::ClientHub::teardown_if_same(&conn, &rpc1).await);
        t1.abort();

        let (t2, seen2, rpc2) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::ZERO, true);
        hub.set_lifecycle(false, None);
        hub.on_foreground_resume(5);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(!rpc2.is_closed());
        assert!(seen2.lock().unwrap().iter().any(|(m, p)| m == "session.subscribe" && p["sessionId"] == "s-legacy"));
        t2.abort();
    }

    #[tokio::test]
    async fn teardown_if_same_spares_replaced_conn_and_heartbeat_rechecks_foreground() {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new_mobile(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
            true,
            false,
            false,
        );
        add_ssh_host(&hub, "h1", 22).await;

        let (t_old, _s_old, rpc_old) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::ZERO, false);
        let (t_new, _s_new, rpc_new) = attach_delayed_ping_rpc(&hub, "h1", std::time::Duration::from_millis(120), false);
        let conn = hub.conn("h1");
        assert!(!super::ClientHub::teardown_if_same(&conn, &rpc_old).await);
        assert!(hub.connected("h1"));
        assert!(!rpc_new.is_closed());

        // Move to foreground while heartbeat tick is mid-probe -> tick must return 0
        let hub_c = hub.clone();
        let tick = tokio::spawn(async move { hub_c.on_heartbeat_tick().await });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        hub.set_lifecycle(true, None);
        assert_eq!(tick.await.unwrap(), 0);

        t_old.abort();
        t_new.abort();
    }

    #[tokio::test]
    async fn attempt_aborts_cleanly_when_suspended_during_hello() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new_mobile(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
            true,
            false,
            false,
        );
        add_ssh_host(&hub, "h1", 22).await;
        let h = hub.host("h1").unwrap();
        let conn = hub.conn("h1");

        // Case A: suspend_and_disconnect fires while `hello` handshake is still in flight
        let (client_s, server_s) = tokio::io::duplex(8192);
        let peer = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(server_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                let resp = serde_json::json!({
                    "id": v["id"],
                    "result": { "daemonVersion": super::DAEMON_VERSION, "buildTime": yi_proto::build_time() }
                });
                let _ = sw.write_all(format!("{resp}\n").as_bytes()).await;
                let _ = sw.flush().await;
            }
        });

        let (cr, cw) = tokio::io::split(client_s);
        let attempt_task = tokio::spawn({
            let hub = hub.clone();
            let h = h.clone();
            let conn = conn.clone();
            async move {
                hub.finish_attempt("h1", &h, &conn, 1, 0, Box::new(cr), Box::new(cw))
                    .await
            }
        });

        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        hub.suspend_and_disconnect();
        let res = attempt_task.await.unwrap();
        assert!(matches!(res, Ok(super::AttemptOutcome::Aborted)));
        assert!(!hub.connected("h1"));
        assert!(conn.rpc().is_none());
        let st = conn.status.lock().unwrap()["status"].as_str().map(str::to_string);
        assert!(!matches!(st.as_deref(), Some("connected" | "error")));
        peer.abort();

        // Case B: already suspended right before finish_attempt installs c.rpc
        let (client_s2, _server_s2) = tokio::io::duplex(8192);
        let (cr2, cw2) = tokio::io::split(client_s2);
        let res2 = hub
            .finish_attempt("h1", &h, &conn, 2, 0, Box::new(cr2), Box::new(cw2))
            .await;
        assert!(matches!(res2, Ok(super::AttemptOutcome::Aborted)));
        assert!(!hub.connected("h1"));
        assert!(conn.rpc().is_none());
    }

    #[tokio::test]
    async fn network_probe_and_concurrent_lifecycle_use_latest_state() {
        async fn wait_until(mut pred: impl FnMut() -> bool) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while !pred() {
                assert!(tokio::time::Instant::now() < deadline, "timed out waiting for test condition");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new_mobile(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
            true,
            false,
            false,
        );
        add_ssh_host(&hub, "h1", 22).await;

        // Part A: move to foreground during in-flight network ping probe -> must sync background=false + resubscribe
        let (t1, seen1, rpc1) = attach_delayed_methods_rpc(
            &hub,
            "h1",
            1,
            std::time::Duration::from_millis(120),
            std::time::Duration::ZERO,
            false,
        );
        let conn = hub.conn("h1");
        conn.subs.lock().unwrap().insert("s1".into(), 5);
        hub.on_network_changed(true, "wifi".into());
        wait_until(|| seen1.lock().unwrap().iter().any(|(m, _)| m == "ping")).await;
        hub.on_foreground_resume(0);
        wait_until(|| {
            let log = seen1.lock().unwrap();
            log.iter().any(|(m, p)| m == "client.state" && p["background"] == false)
                && log.iter().any(|(m, p)| m == "session.subscribe" && p["sessionId"] == "s1")
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        {
            let log = seen1.lock().unwrap();
            let last_bg = log
                .iter()
                .rev()
                .find(|(m, _)| m == "client.state")
                .and_then(|(_, p)| p["background"].as_bool());
            assert_eq!(last_bg, Some(false));
            assert!(log.iter().any(|(m, p)| m == "session.subscribe" && p["sessionId"] == "s1"));
        }

        // Part B: suspend_and_disconnect during in-flight network ping probe -> tears down rather than re-applying state
        hub.set_lifecycle(false, None);
        wait_until(|| {
            seen1
                .lock()
                .unwrap()
                .last()
                .is_some_and(|(m, p)| m == "client.state" && p["background"] == true)
        })
        .await;
        let ping_before = seen1.lock().unwrap().iter().filter(|(m, _)| m == "ping").count();
        hub.on_network_changed(true, "wifi".into());
        wait_until(|| seen1.lock().unwrap().iter().filter(|(m, _)| m == "ping").count() > ping_before).await;
        hub.suspend_and_disconnect();
        wait_until(|| rpc1.is_closed()).await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(!hub.connected("h1"));
        assert!(conn.rpc().is_none());
        assert!(rpc1.is_closed());
        t1.abort();

        // Part C: concurrent set_lifecycle(false) -> set_lifecycle(true) while client.state is slow -> ends in foreground
        hub.on_foreground_resume(0);
        let (t2, seen2, _rpc2) = attach_delayed_methods_rpc(
            &hub,
            "h1",
            2,
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(60),
            false,
        );
        hub.set_lifecycle(false, None);
        wait_until(|| {
            seen2
                .lock()
                .unwrap()
                .iter()
                .any(|(m, p)| m == "client.state" && p["background"] == true)
        })
        .await;
        hub.set_lifecycle(true, None);
        wait_until(|| {
            seen2
                .lock()
                .unwrap()
                .iter()
                .any(|(m, p)| m == "client.state" && p["background"] == false)
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let last_bg2 = seen2
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(m, _)| m == "client.state")
            .and_then(|(_, p)| p["background"].as_bool());
        assert_eq!(last_bg2, Some(false));
        t2.abort();
    }

    #[tokio::test]
    async fn teardown_if_same_waits_for_bulk_before_closing_rpc_and_spares_new_bulk() {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new_mobile(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
            true,
            false,
            false,
        );
        add_ssh_host(&hub, "h1", 22).await;
        let conn = hub.conn("h1");

        let make_bulk_rpc = || {
            let (c_s, s_s) = tokio::io::duplex(4096);
            let (cr, cw) = tokio::io::split(c_s);
            let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
            (rpc, s_s)
        };

        // Part A: rpc.close() must wait for bulk cleanup instead of waking ensure_loop early
        let (t1, _seen1, rpc1) = attach_delayed_methods_rpc(
            &hub,
            "h1",
            1,
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            false,
        );
        let (bulk1, _bulk1_peer) = make_bulk_rpc();
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: None,
            local: true,
            rpc: Some(bulk1.clone()),
            ..super::Bulk::default()
        };
        let bulk_guard = conn.bulk.lock().await;
        let td1 = tokio::spawn({
            let conn = conn.clone();
            let rpc1 = rpc1.clone();
            async move { super::ClientHub::teardown_if_same(&conn, &rpc1).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(conn.rpc().is_none());
        assert!(!rpc1.is_closed());
        drop(bulk_guard);
        assert!(td1.await.unwrap());
        assert!(rpc1.is_closed());
        assert!(bulk1.is_closed());
        t1.abort();

        // Part B: replacement rpc/bulk installed while waiting on bulk lock must NOT be clobbered
        let (t2, _seen2, rpc2) = attach_delayed_methods_rpc(
            &hub,
            "h1",
            2,
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            false,
        );
        let (bulk2, _bulk2_peer) = make_bulk_rpc();
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 2,
            cmd: None,
            local: true,
            rpc: Some(bulk2.clone()),
            ..super::Bulk::default()
        };
        let mut bulk_guard2 = conn.bulk.lock().await;
        let td2 = tokio::spawn({
            let conn = conn.clone();
            let rpc2 = rpc2.clone();
            async move { super::ClientHub::teardown_if_same(&conn, &rpc2).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(conn.rpc().is_none());

        let (t3, _seen3, rpc3) = attach_delayed_methods_rpc(
            &hub,
            "h1",
            3,
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            false,
        );
        let (bulk3, _bulk3_peer) = make_bulk_rpc();
        *bulk_guard2 = super::Bulk {
            conn_id: 3,
            cmd: None,
            local: true,
            rpc: Some(bulk3.clone()),
            ..super::Bulk::default()
        };
        drop(bulk_guard2);

        assert!(td2.await.unwrap());
        assert!(rpc2.is_closed());
        assert!(!rpc3.is_closed());
        assert!(!bulk3.is_closed());
        assert_eq!(conn.bulk.lock().await.conn_id, 3);
        t2.abort();
        t3.abort();
    }

    #[tokio::test]
    async fn hosts_upgrade_uses_dedicated_ssh_session_instead_of_reusing_stalled_main_conn() {
        const TEST_SERVER_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
QyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCwAAAJCq6uhQquro\n\
UAAAAAtzc2gtZWQyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCw\n\
AAAEBFtlVUVD14fFm+2t0rko+Q3HN0Ew6aLuXwKoIyg0ACcJ0QD4TjXCCIS0ky6h74sFJs\n\
PZJFJNZSyPwAeBgCJlULAAAACbLiytRAtefE1AECAwQ=\n\
-----END OPENSSH PRIVATE KEY-----\n";

        struct UpgradeMockHandler {
            conn_idx: usize,
        }

        impl russh::server::Handler for UpgradeMockHandler {
            type Error = russh::Error;

            async fn auth_password(
                &mut self,
                _user: &str,
                _password: &str,
            ) -> Result<russh::server::Auth, Self::Error> {
                Ok(russh::server::Auth::Accept)
            }

            async fn channel_open_session(
                &mut self,
                _channel: russh::Channel<russh::server::Msg>,
                reply: russh::server::ChannelOpenHandle,
                _session: &mut russh::server::Session,
            ) -> Result<(), Self::Error> {
                reply.accept().await;
                Ok(())
            }

            async fn exec_request(
                &mut self,
                channel: russh::ChannelId,
                _data: &[u8],
                session: &mut russh::server::Session,
            ) -> Result<(), Self::Error> {
                if self.conn_idx == 1 {
                    // Simulate a stalled main SSH session: accept exec and never send data/EOF/close.
                    session.channel_success(channel)?;
                } else {
                    session.channel_success(channel)?;
                    session.data(channel, b"Linux testarch\nYI_AGENTD_OK\n".as_slice())?;
                    session.exit_status_request(channel, 0)?;
                    session.eof(channel)?;
                    session.close(channel)?;
                }
                Ok(())
            }
        }

        let host_key = russh::keys::decode_secret_key(TEST_SERVER_KEY, None).unwrap();
        let fp = host_key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        let mut cfg = russh::server::Config::default();
        cfg.keys.push(host_key);
        cfg.auth_rejection_time = std::time::Duration::ZERO;
        cfg.auth_rejection_time_initial = Some(std::time::Duration::ZERO);
        let cfg = std::sync::Arc::new(cfg);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_srv = accepted.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let conn_idx = accepted_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let cfg = cfg.clone();
                tokio::spawn(async move {
                    if let Ok(running) =
                        russh::server::run_stream(cfg, stream, UpgradeMockHandler { conn_idx }).await
                    {
                        let _ = running.await;
                    }
                });
            }
        });

        let (_dir, hub, _events) = test_hub();
        add_ssh_host(&hub, "ssh-1", port).await;
        hub.known
            .approved
            .lock()
            .unwrap()
            .insert(format!("127.0.0.1:{port}"), fp);

        let target = crate::hosts::SshTarget {
            host: "127.0.0.1".into(),
            port,
            user: "u".into(),
            auth: "password".into(),
            key_path: String::new(),
            key_text: String::new(),
            passphrase: String::new(),
            password: "p".into(),
            jump_host_id: String::new(),
        };
        let conn1 = std::sync::Arc::new(
            crate::ssh::connect(&target, None, hub.known.clone())
                .await
                .unwrap(),
        );
        let host_conn = hub.conn("ssh-1");
        let ver = host_conn
            .config_ver
            .load(std::sync::atomic::Ordering::SeqCst);
        *host_conn.ssh.lock().unwrap() = Some(super::BoundSsh {
            config_ver: ver,
            session: conn1.clone(),
        });

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            hub.call("hosts.upgrade", serde_json::json!({ "id": "ssh-1" })),
        )
        .await
        .expect("hosts.upgrade hung on stalled main SSH connection")
        .unwrap_err();

        assert!(err.to_string().contains("yi-agentd-linux-testarch"), "{err:#}");
        assert!(accepted.load(std::sync::atomic::Ordering::SeqCst) >= 2);
        assert!(!conn1.is_closed());

        conn1.close().await;
        server_task.abort();
    }

    #[tokio::test]
    async fn request_daemon_restart_falls_back_to_ssh_stop_when_main_rpc_is_missing_or_stalled() {
        const TEST_SERVER_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----\n\
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW\n\
QyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCwAAAJCq6uhQquro\n\
UAAAAAtzc2gtZWQyNTUxOQAAACCdEA+E41wgiEtJMuoe+LBSbD2SRSTWUsj8AHgYAiZVCw\n\
AAAEBFtlVUVD14fFm+2t0rko+Q3HN0Ew6aLuXwKoIyg0ACcJ0QD4TjXCCIS0ky6h74sFJs\n\
PZJFJNZSyPwAeBgCJlULAAAACbLiytRAtefE1AECAwQ=\n\
-----END OPENSSH PRIVATE KEY-----\n";

        struct CmdRecordHandler {
            cmds: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        }

        impl russh::server::Handler for CmdRecordHandler {
            type Error = russh::Error;

            async fn auth_password(
                &mut self,
                _user: &str,
                _password: &str,
            ) -> Result<russh::server::Auth, Self::Error> {
                Ok(russh::server::Auth::Accept)
            }

            async fn channel_open_session(
                &mut self,
                _channel: russh::Channel<russh::server::Msg>,
                reply: russh::server::ChannelOpenHandle,
                _session: &mut russh::server::Session,
            ) -> Result<(), Self::Error> {
                reply.accept().await;
                Ok(())
            }

            async fn exec_request(
                &mut self,
                channel: russh::ChannelId,
                data: &[u8],
                session: &mut russh::server::Session,
            ) -> Result<(), Self::Error> {
                self.cmds
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(data).to_string());
                session.channel_success(channel)?;
                session.exit_status_request(channel, 0)?;
                session.eof(channel)?;
                session.close(channel)?;
                Ok(())
            }
        }

        let host_key = russh::keys::decode_secret_key(TEST_SERVER_KEY, None).unwrap();
        let fp = host_key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        let mut cfg = russh::server::Config::default();
        cfg.keys.push(host_key);
        cfg.auth_rejection_time = std::time::Duration::ZERO;
        cfg.auth_rejection_time_initial = Some(std::time::Duration::ZERO);
        let cfg = std::sync::Arc::new(cfg);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cmds = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let cmds_srv = cmds.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cmds = cmds_srv.clone();
                let cfg = cfg.clone();
                tokio::spawn(async move {
                    if let Ok(running) =
                        russh::server::run_stream(cfg, stream, CmdRecordHandler { cmds }).await
                    {
                        let _ = running.await;
                    }
                });
            }
        });

        let (_dir, hub, _events) = test_hub();
        add_ssh_host(&hub, "ssh-1", port).await;
        hub.known
            .approved
            .lock()
            .unwrap()
            .insert(format!("127.0.0.1:{port}"), fp);

        let target = crate::hosts::SshTarget {
            host: "127.0.0.1".into(),
            port,
            user: "u".into(),
            auth: "password".into(),
            key_path: String::new(),
            key_text: String::new(),
            passphrase: String::new(),
            password: "p".into(),
            jump_host_id: String::new(),
        };
        let ssh_sess = std::sync::Arc::new(
            crate::ssh::connect(&target, None, hub.known.clone())
                .await
                .unwrap(),
        );
        let platform = crate::deploy::Platform {
            os: "linux".into(),
            arch: "x86_64".into(),
            yi_agentd_present: true,
            remote_gzip: true,
        };
        let ssh_restart = (ssh_sess.clone(), platform.clone());

        let conn = hub.conn("ssh-1");
        conn.running
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // Case A: bound_rpc is None -> falls back to `yi-agentd stop` over dedicated SSH
        hub.request_daemon_restart("ssh-1", &conn, 0, Some(&ssh_restart))
            .await;
        assert_eq!(cmds.lock().unwrap().as_slice(), &[platform.command("stop")]);
        cmds.lock().unwrap().clear();

        // Case B: bound_rpc stalls on daemon.shutdown -> 3s timeout, closes stalled rpc, falls back to SSH `stop`
        let (client_s, _stalled_server_s) = tokio::io::duplex(8192);
        let (cr, cw) = tokio::io::split(client_s);
        let stalled_rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
            conn_id: 1,
            config_ver: 0,
            rpc: stalled_rpc.clone(),
        });
        hub.request_daemon_restart("ssh-1", &conn, 0, Some(&ssh_restart))
            .await;
        assert!(stalled_rpc.is_closed());
        assert_eq!(cmds.lock().unwrap().as_slice(), &[platform.command("stop")]);
        cmds.lock().unwrap().clear();
        *conn.rpc.lock().unwrap() = None;

        // Case C: bound_rpc responds to daemon.shutdown -> no SSH `stop` fallback needed
        let (t_ok, seen_ok, ok_rpc) = attach_delayed_methods_rpc(
            &hub,
            "ssh-1",
            2,
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            false,
        );
        hub.request_daemon_restart("ssh-1", &conn, 0, Some(&ssh_restart))
            .await;
        assert!(seen_ok
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| m == "daemon.shutdown"));
        assert!(cmds.lock().unwrap().is_empty());

        ok_rpc.close();
        t_ok.abort();
        ssh_sess.close().await;
        server_task.abort();
    }

    fn spawn_mock_daemon_rpc(
        daemon_version: &'static str,
        build_time: u64,
        busy_sessions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> (
        tokio::task::JoinHandle<()>,
        super::BoxR,
        super::BoxW,
    ) {
        spawn_mock_daemon_rpc_with_delay(
            daemon_version,
            build_time,
            busy_sessions,
            std::time::Duration::ZERO,
            None,
        )
    }

    fn spawn_mock_daemon_rpc_with_delay(
        daemon_version: &'static str,
        build_time: u64,
        busy_sessions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        client_state_delay: std::time::Duration,
        on_client_state: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> (
        tokio::task::JoinHandle<()>,
        super::BoxR,
        super::BoxW,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (client_s, server_s) = tokio::io::duplex(16384);
        let peer = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(server_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let method = v["method"].as_str().unwrap_or("");
                if method == yi_proto::methods::CLIENT_STATE {
                    if let Some(ref flag) = on_client_state {
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    if !client_state_delay.is_zero() {
                        tokio::time::sleep(client_state_delay).await;
                    }
                }
                let result = match method {
                    "hello" => serde_json::json!({
                        "daemonVersion": daemon_version,
                        "buildTime": build_time,
                    }),
                    "session.list" => {
                        let n = busy_sessions.load(std::sync::atomic::Ordering::SeqCst);
                        let list: Vec<serde_json::Value> = (0..n)
                            .map(|i| {
                                serde_json::json!({
                                    "id": format!("s-{i}"),
                                    "status": if i % 2 == 0 { "running" } else { "waiting-permission" },
                                })
                            })
                            .collect();
                        serde_json::Value::Array(list)
                    }
                    _ => serde_json::json!({}),
                };
                let resp = serde_json::json!({
                    "id": v["id"],
                    "result": result,
                });
                if sw.write_all(format!("{resp}\n").as_bytes()).await.is_err() {
                    break;
                }
                if sw.flush().await.is_err() {
                    break;
                }
            }
        });
        let (cr, cw) = tokio::io::split(client_s);
        (peer, Box::new(cr), Box::new(cw))
    }

    async fn wait_for_condition(mut pred: impl FnMut() -> bool, desc: &str) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !pred() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for condition: {desc}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn auto_upgrade_arms_waiting_reliably_on_initial_connect_without_status_race() {
        for iter in 0..10 {
            let (_dir, hub, _events) = test_hub();
            let id = format!("ssh-race-{iter}");
            add_ssh_host(&hub, &id, 22).await;
            let h = hub.host(&id).unwrap();
            let conn = hub.conn(&id);
            // Match ensure_loop's pre-attempt state where status is still "connecting"
            hub.set_status(&id, serde_json::json!({"status": "connecting"}));

            let busy = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
            let (peer, cr, cw) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy);
            let outcome = hub
                .finish_attempt(&id, &h, &conn, 1, 0, cr, cw)
                .await
                .unwrap();
            let rpc = match outcome {
                super::AttemptOutcome::Connected(rpc, _) => rpc,
                super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
            };

            wait_for_condition(
                || {
                    hub.upgrading
                        .lock()
                        .unwrap()
                        .active
                        .get(&id)
                        .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
                },
                "waiting upgrade visible after initial connect",
            )
            .await;

            let list = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
            assert_eq!(list["upgrades"][&id]["phase"], "waiting", "{list:?}");
            assert_eq!(list["upgrades"][&id]["detail"]["key"], "upgrade.waitingBusy");
            assert_eq!(list["upgrades"][&id]["detail"]["params"]["count"], 2);
            // Waiting alone must not permanently mark auto_tried
            assert!(!hub.auto_tried.lock().unwrap().contains(&id));

            rpc.close();
            peer.abort();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_upgrade_rearms_after_transient_disconnect_and_fast_reconnect() {
        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", 22).await;
        let h = hub.host("ssh-1").unwrap();
        let conn = hub.conn("ssh-1");

        // 1) Initial connect with 1 busy session -> enters waiting
        hub.set_status("ssh-1", serde_json::json!({"status": "connecting"}));
        let busy1 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let (peer1, cr1, cw1) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy1);
        let rpc1 = match hub
            .finish_attempt("ssh-1", &h, &conn, 1, 0, cr1, cw1)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        wait_for_condition(
            || {
                hub.upgrading
                    .lock()
                    .unwrap()
                    .active
                    .get("ssh-1")
                    .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
            },
            "initial waiting state",
        )
        .await;

        // 2) Transient disconnect: old watcher wakes on rpc.wait_closed(), clears waiting, does NOT burn auto_tried
        rpc1.close();
        super::ClientHub::teardown_conn(&conn).await;
        hub.set_status("ssh-1", serde_json::json!({"status": "disconnected"}));
        peer1.abort();
        wait_for_condition(
            || !hub.upgrading.lock().unwrap().active.contains_key("ssh-1"),
            "waiting cleared after disconnect",
        )
        .await;
        assert!(!hub.auto_tried.lock().unwrap().contains("ssh-1"));

        // 3) Reconnect with conn_id = 2 and 2 busy sessions -> re-arms waiting cleanly!
        hub.set_status("ssh-1", serde_json::json!({"status": "connecting"}));
        let busy2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let (peer2, cr2, cw2) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy2);
        let rpc2 = match hub
            .finish_attempt("ssh-1", &h, &conn, 2, 0, cr2, cw2)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        wait_for_condition(
            || {
                hub.upgrading
                    .lock()
                    .unwrap()
                    .active
                    .get("ssh-1")
                    .is_some_and(|u| {
                        u.phase == "waiting"
                            && u.detail
                                .as_ref()
                                .and_then(|d| d.params.get("count"))
                                .and_then(|v| v.as_u64())
                                == Some(2)
                    })
            },
            "re-armed waiting after disconnect",
        )
        .await;

        // 4) Fast reconnect (conn_id = 3) BEFORE conn_id = 2's watcher exits:
        //    must supersede waiting seamlessly with no spurious `cancelled` event
        let ev_idx_before_fast = events.lock().unwrap().len();
        let busy3 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(3));
        let (peer3, cr3, cw3) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy3);
        let rpc3 = match hub
            .finish_attempt("ssh-1", &h, &conn, 3, 0, cr3, cw3)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        wait_for_condition(
            || {
                hub.upgrading
                    .lock()
                    .unwrap()
                    .active
                    .get("ssh-1")
                    .is_some_and(|u| {
                        u.phase == "waiting"
                            && u.detail
                                .as_ref()
                                .and_then(|d| d.params.get("count"))
                                .and_then(|v| v.as_u64())
                                == Some(3)
                    })
            },
            "fast reconnect superseded waiting with count=3",
        )
        .await;

        // Give the old conn_id=2 task time to unwind and verify it did not emit cancelled or clear active waiting
        rpc2.close();
        peer2.abort();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let list = hub.call("hosts.list", serde_json::json!({})).await.unwrap();
        assert_eq!(list["upgrades"]["ssh-1"]["phase"], "waiting", "{list:?}");
        assert_eq!(list["upgrades"]["ssh-1"]["detail"]["params"]["count"], 3);

        let fast_evs: Vec<serde_json::Value> = events
            .lock()
            .unwrap()
            .iter()
            .skip(ev_idx_before_fast)
            .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
            .cloned()
            .collect();
        assert!(
            !fast_evs.iter().any(|e| e["phase"] == "cancelled"),
            "fast reconnect must not emit spurious cancelled: {fast_evs:?}"
        );

        rpc3.close();
        peer3.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_upgrade_respects_explicit_cancel_across_reconnect_and_resets_on_config_save() {
        let (_dir, hub, _events) = test_hub();
        add_ssh_host(&hub, "ssh-1", 22).await;
        let h = hub.host("ssh-1").unwrap();
        let conn = hub.conn("ssh-1");

        // 1) Initial connect -> enters waiting
        let busy1 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let (peer1, cr1, cw1) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy1);
        let rpc1 = match hub
            .finish_attempt("ssh-1", &h, &conn, 1, 0, cr1, cw1)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        wait_for_condition(
            || {
                hub.upgrading
                    .lock()
                    .unwrap()
                    .active
                    .get("ssh-1")
                    .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
            },
            "initial waiting before explicit cancel",
        )
        .await;

        // 2) User explicitly cancels -> marks auto_tried and clears waiting
        hub.call("hosts.cancelUpgrade", serde_json::json!({ "id": "ssh-1" }))
            .await
            .unwrap();
        assert!(hub.auto_tried.lock().unwrap().contains("ssh-1"));
        assert!(!hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));

        rpc1.close();
        super::ClientHub::teardown_conn(&conn).await;
        peer1.abort();

        // 3) Subsequent reconnect must respect explicit cancel and NOT re-arm
        let busy2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let (peer2, cr2, cw2) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy2);
        let rpc2 = match hub
            .finish_attempt("ssh-1", &h, &conn, 2, 0, cr2, cw2)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(!hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));

        rpc2.close();
        super::ClientHub::teardown_conn(&conn).await;
        peer2.abort();

        // 4) Updating host config via hosts.save clears auto_tried -> reconnect arms waiting again
        add_ssh_host(&hub, "ssh-1", 2222).await;
        assert!(!hub.auto_tried.lock().unwrap().contains("ssh-1"));
        let h2 = hub.host("ssh-1").unwrap();
        let ver = conn.config_ver.load(std::sync::atomic::Ordering::SeqCst);
        let busy3 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let (peer3, cr3, cw3) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy3);
        let rpc3 = match hub
            .finish_attempt("ssh-1", &h2, &conn, 3, ver, cr3, cw3)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        wait_for_condition(
            || {
                hub.upgrading
                    .lock()
                    .unwrap()
                    .active
                    .get("ssh-1")
                    .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
            },
            "waiting armed again after hosts.save config change",
        )
        .await;

        rpc3.close();
        peer3.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_upgrade_promotes_when_idle_and_does_not_loop_after_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "ssh-1", closed_port).await;
        let h = hub.host("ssh-1").unwrap();
        let conn = hub.conn("ssh-1");

        // 1) Connect with 0 busy sessions -> auto_upgrade promotes to upgrade_inner, burns auto_tried, and fails cleanly
        let busy0 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (peer1, cr1, cw1) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy0.clone());
        let rpc1 = match hub
            .finish_attempt("ssh-1", &h, &conn, 1, 0, cr1, cw1)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        wait_for_condition(
            || {
                events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1" && e["phase"] == "error")
            },
            "upgrade_inner emitted error on unreachable SSH port",
        )
        .await;
        assert!(hub.auto_tried.lock().unwrap().contains("ssh-1"));

        rpc1.close();
        super::ClientHub::teardown_conn(&conn).await;
        peer1.abort();

        // 2) Reconnect with 0 busy sessions -> must NOT retry automatically
        let ev_count = events.lock().unwrap().len();
        let (peer2, cr2, cw2) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy0);
        let rpc2 = match hub
            .finish_attempt("ssh-1", &h, &conn, 2, 0, cr2, cw2)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let new_up_evs: Vec<serde_json::Value> = events
            .lock()
            .unwrap()
            .iter()
            .skip(ev_count)
            .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
            .cloned()
            .collect();
        assert!(
            new_up_evs.is_empty(),
            "failed auto-upgrade must not retry on reconnect: {new_up_evs:?}"
        );

        rpc2.close();
        peer2.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn auto_upgrade_fast_reconnect_handoff_avoids_cancelled_flash_and_clears_on_abort() {
        let (_dir, hub, events) = test_hub();
        hub.enable_mobile_mode();
        add_ssh_host(&hub, "ssh-1", 22).await;
        let h = hub.host("ssh-1").unwrap();
        let conn = hub.conn("ssh-1");

        // 1) Initial connect in foreground -> enters waiting with count = 1
        let busy1 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
        let (peer1, cr1, cw1) = spawn_mock_daemon_rpc("0.0.1+old", 1, busy1);
        let rpc1 = match hub
            .finish_attempt("ssh-1", &h, &conn, 1, 0, cr1, cw1)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        wait_for_condition(
            || {
                hub.upgrading
                    .lock()
                    .unwrap()
                    .active
                    .get("ssh-1")
                    .is_some_and(|u| u.phase == "waiting" && u.seq > 0)
            },
            "initial waiting state before delayed handoff",
        )
        .await;

        // 2) Case A: Move to background so conn_id = 2 pauses for 80ms inside sync_rpc_lifecycle
        //    AFTER replacing c.rpc and closing rpc1, BEFORE reaching arm_waiting_upgrade.
        //    Old watcher wakes immediately on rpc1.wait_closed() and must hand off without emitting cancelled.
        hub.set_lifecycle(false, None);
        let ev_idx_before_handoff = events.lock().unwrap().len();
        let busy2 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(3));
        let (peer2, cr2, cw2) = spawn_mock_daemon_rpc_with_delay(
            "0.0.1+old",
            1,
            busy2,
            std::time::Duration::from_millis(80),
            None,
        );
        let rpc2 = match hub
            .finish_attempt("ssh-1", &h, &conn, 2, 0, cr2, cw2)
            .await
            .unwrap()
        {
            super::AttemptOutcome::Connected(rpc, _) => rpc,
            super::AttemptOutcome::Aborted => panic!("expected Connected, got Aborted"),
        };
        assert!(rpc1.is_closed());
        wait_for_condition(
            || {
                hub.upgrading
                    .lock()
                    .unwrap()
                    .active
                    .get("ssh-1")
                    .is_some_and(|u| {
                        u.phase == "waiting"
                            && u.detail
                                .as_ref()
                                .and_then(|d| d.params.get("count"))
                                .and_then(|v| v.as_u64())
                                == Some(3)
                    })
            },
            "delayed fast reconnect updated waiting to count=3",
        )
        .await;
        let handoff_evs: Vec<serde_json::Value> = events
            .lock()
            .unwrap()
            .iter()
            .skip(ev_idx_before_handoff)
            .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
            .cloned()
            .collect();
        assert!(
            !handoff_evs.iter().any(|e| e["phase"] == "cancelled"),
            "delayed fast reconnect must not emit spurious cancelled: {handoff_evs:?}"
        );
        peer1.abort();

        // 3) Case B: Start conn_id = 3 holding CLIENT_STATE for 5s inside sync_rpc_lifecycle (closing rpc2
        //    so old watcher exits via handoff), wait until peer3 actually receives CLIENT_STATE, then suspend
        //    mid-handshake -> suspend_and_disconnect closes rpc3 immediately and abort fallback clears waiting!
        let ev_idx_before_abort = events.lock().unwrap().len();
        let busy3 = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let state_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (peer3, cr3, cw3) = spawn_mock_daemon_rpc_with_delay(
            "0.0.1+old",
            1,
            busy3,
            std::time::Duration::from_secs(5),
            Some(state_seen.clone()),
        );
        let attempt_task = tokio::spawn({
            let hub = hub.clone();
            let h = h.clone();
            let conn = conn.clone();
            async move { hub.finish_attempt("ssh-1", &h, &conn, 3, 0, cr3, cw3).await }
        });
        // Wait until conn_id = 3 has installed c.rpc, closed rpc2, and entered CLIENT_STATE
        wait_for_condition(
            || rpc2.is_closed() && state_seen.load(std::sync::atomic::Ordering::SeqCst),
            "conn_id=3 replaced c.rpc, closed rpc2, and entered CLIENT_STATE",
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        // Waiting must still be present during handoff before abort
        assert!(hub.upgrading.lock().unwrap().active.contains_key("ssh-1"));

        // Abort mid-handshake before conn_id = 3 reaches arm_waiting_upgrade
        hub.suspend_and_disconnect();
        let res = attempt_task.await.unwrap();
        assert!(matches!(res, Ok(super::AttemptOutcome::Aborted)));
        assert!(
            !hub.upgrading.lock().unwrap().active.contains_key("ssh-1"),
            "abort after handoff must not leave stale waiting entry"
        );
        let abort_evs: Vec<serde_json::Value> = events
            .lock()
            .unwrap()
            .iter()
            .skip(ev_idx_before_abort)
            .filter(|e| e["type"] == "upgrade" && e["hostId"] == "ssh-1")
            .cloned()
            .collect();
        assert!(
            abort_evs.iter().any(|e| e["phase"] == "cancelled"),
            "abort after handoff must emit cancelled: {abort_evs:?}"
        );

        peer2.abort();
        peer3.abort();
    }

    #[tokio::test]
    async fn local_host_name_is_normalized_on_load_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_hosts = serde_json::json!([
            {
                "id": "local",
                "name": "\u{672c}\u{673a}",
                "kind": "local",
                "autoConnect": false,
                "installService": false
            },
            {
                "id": "ssh-1",
                "name": "Dev Box",
                "kind": "ssh",
                "autoConnect": false,
                "installService": false
            }
        ]);
        std::fs::write(
            dir.path().join("hosts.json"),
            serde_json::to_string_pretty(&legacy_hosts).unwrap(),
        )
        .unwrap();

        let hub = super::ClientHub::new(
            dir.path().to_path_buf(),
            None,
            true,
            std::sync::Arc::new(|_| {}),
        );

        let names = hub.host_names();
        assert_eq!(names.get("local").map(String::as_str), Some("Local"));
        assert_eq!(names.get("ssh-1").map(String::as_str), Some("Dev Box"));

        let saved_store = super::HostStore::load(dir.path());
        assert_eq!(saved_store.get("local").unwrap().name, "Local");
        assert_eq!(saved_store.get("ssh-1").unwrap().name, "Dev Box");

        let saved = hub
            .call(
                "hosts.save",
                serde_json::json!({
                    "host": {
                        "id": "local",
                        "name": "\u{672c}\u{673a}",
                        "kind": "local",
                        "autoConnect": false,
                        "installService": false
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(saved["name"].as_str(), Some("Local"));
        assert_eq!(hub.host_names().get("local").map(String::as_str), Some("Local"));
    }

    #[tokio::test]
    async fn per_session_sub_lock_serializes_unsubscribe_and_subscribe_without_blocking_other_sessions() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let (_dir, hub, _events) = test_hub();
        add_ssh_host(&hub, "h1", 22).await;

        let (client_s, server_s) = tokio::io::duplex(16384);
        let (cr, cw) = tokio::io::split(client_s);
        let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
        let conn = hub.conn("h1");
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
            conn_id: 1,
            config_ver: 0,
            rpc: rpc.clone(),
        });
        conn.subs.lock().unwrap().insert("s1".into(), 10);

        let wire_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let wire_log2 = wire_log.clone();
        let unsub_entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let unsub_entered2 = unsub_entered.clone();
        let release_unsub = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_unsub2 = release_unsub.clone();

        let peer = tokio::spawn(async move {
            let (sr, sw) = tokio::io::split(server_s);
            let sw = std::sync::Arc::new(tokio::sync::Mutex::new(sw));
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let id = v["id"].clone();
                let method = v["method"].as_str().unwrap_or("").to_string();
                let sid = v["params"]["sessionId"].as_str().unwrap_or("").to_string();
                wire_log2.lock().unwrap().push((method.clone(), sid.clone()));
                let sw = sw.clone();
                let ue = unsub_entered2.clone();
                let ru = release_unsub2.clone();
                tokio::spawn(async move {
                    if method == "session.unsubscribe" && sid == "s1" {
                        ue.notify_one();
                        ru.notified().await;
                    }
                    let result = if method == "session.subscribe" {
                        serde_json::json!({ "events": [], "hasMore": false })
                    } else {
                        serde_json::Value::Null
                    };
                    let resp = serde_json::json!({ "id": id, "result": result });
                    let mut w = sw.lock().await;
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let hub_u = hub.clone();
        let t_unsub = tokio::spawn(async move {
            hub_u
                .rpc("h1", "session.unsubscribe", serde_json::json!({ "sessionId": "s1" }))
                .await
        });
        // Wait until `session.unsubscribe(s1)` is actually in flight on the wire.
        tokio::time::timeout(std::time::Duration::from_secs(2), unsub_entered.notified())
            .await
            .unwrap();

        // Start `session.subscribe(s1, sinceSeq=10)` concurrently — it must wait behind s1's unsubscribe.
        let hub_s1 = hub.clone();
        let t_sub1 = tokio::spawn(async move {
            hub_s1
                .rpc("h1", "session.subscribe", serde_json::json!({ "sessionId": "s1", "sinceSeq": 10 }))
                .await
        });

        // Meanwhile `session.subscribe(s2)` on a DIFFERENT session must complete immediately without being blocked by s1.
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            hub.rpc("h1", "session.subscribe", serde_json::json!({ "sessionId": "s2", "sinceSeq": 5 })),
        )
        .await
        .unwrap()
        .unwrap();

        // While s1's unsubscribe is still held, s1's subscribe must NOT have been sent on the wire yet.
        assert!(
            !wire_log.lock().unwrap().iter().any(|(m, s)| m == "session.subscribe" && s == "s1"),
            "s1 subscribe overtook in-flight s1 unsubscribe: {:?}",
            *wire_log.lock().unwrap()
        );

        // Release s1's unsubscribe -> s1's subscribe then executes and preserves `sinceSeq = 10` even on empty events.
        release_unsub.notify_one();
        t_unsub.await.unwrap().unwrap();
        t_sub1.await.unwrap().unwrap();

        let s1_ops: Vec<String> = wire_log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| s == "s1")
            .map(|(m, _)| m.clone())
            .collect();
        assert_eq!(s1_ops, vec!["session.unsubscribe", "session.subscribe"]);
        assert_eq!(conn.subs.lock().unwrap().get("s1").copied(), Some(10));
        assert_eq!(conn.subs.lock().unwrap().get("s2").copied(), Some(5));

        peer.abort();
    }

    #[tokio::test]
    async fn resubscribe_list_retries_transient_error_once_and_emits_backlog() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let (_dir, hub, events) = test_hub();
        add_ssh_host(&hub, "h1", 22).await;

        let (client_s, server_s) = tokio::io::duplex(16384);
        let (cr, cw) = tokio::io::split(client_s);
        let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
        let conn = hub.conn("h1");
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
            conn_id: 1,
            config_ver: 0,
            rpc: rpc.clone(),
        });
        conn.subs.lock().unwrap().insert("s1".into(), 10);

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts2 = attempts.clone();
        let peer = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(server_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let id = v["id"].clone();
                let n = attempts2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let resp = if n == 1 {
                    serde_json::json!({
                        "id": id,
                        "error": { "code": yi_proto::error_codes::INTERNAL, "message": "temporary failure" }
                    })
                } else {
                    serde_json::json!({
                        "id": id,
                        "result": {
                            "events": [{ "seq": 11, "ts": 100, "kind": "turn_end" }],
                            "hasMore": false
                        }
                    })
                };
                let _ = sw.write_all(format!("{resp}\n").as_bytes()).await;
                let _ = sw.flush().await;
            }
        });

        hub.resubscribe_list("h1", &conn, &rpc, vec![("s1".into(), 10)]).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let got = events.lock().unwrap().iter().any(|e| {
                e["method"] == "session.backlog"
                    && e["params"]["sessionId"] == "s1"
                    && e["params"]["events"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|ev| ev["seq"] == 11))
            });
            if got {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for retried session.backlog: {:?}",
                *events.lock().unwrap()
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(conn.subs.lock().unwrap().get("s1").copied(), Some(11));

        peer.abort();
    }

    #[tokio::test]
    async fn resubscribe_list_delayed_retry_skips_when_backgrounded() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let (_dir, hub, _events) = test_hub();
        add_ssh_host(&hub, "h1", 22).await;

        let (client_s, server_s) = tokio::io::duplex(16384);
        let (cr, cw) = tokio::io::split(client_s);
        let rpc = crate::rpc::RpcConn::start(cr, cw, std::sync::Arc::new(|_| {}));
        let conn = hub.conn("h1");
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
            conn_id: 1,
            config_ver: 0,
            rpc: rpc.clone(),
        });
        conn.subs.lock().unwrap().insert("s1".into(), 10);

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts2 = attempts.clone();
        let peer = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(server_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let id = v["id"].clone();
                attempts2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let resp = serde_json::json!({
                    "id": id,
                    "error": { "code": yi_proto::error_codes::INTERNAL, "message": "temporary failure" }
                });
                let _ = sw.write_all(format!("{resp}\n").as_bytes()).await;
                let _ = sw.flush().await;
            }
        });

        hub.resubscribe_list("h1", &conn, &rpc, vec![("s1".into(), 10)]).await;
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Move app into background while the 1.5s retry timer is sleeping; retry must be skipped.
        hub.set_lifecycle_state(false, None);
        tokio::time::sleep(std::time::Duration::from_millis(1800)).await;
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        peer.abort();
    }

    #[tokio::test]
    async fn session_cache_commands_skip_local_enforce_settings_and_clean_on_host_delete() {
        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
        );

        // Add a remote SSH host (autoConnect=false so it doesn't try to dial)
        add_ssh_host(&hub, "ssh-cache-1", 22).await;

        // Default limit is 100 MiB
        let st = hub.call("sessionCache.stats", serde_json::json!({})).await.unwrap();
        assert_eq!(st["maxMb"], 100);
        assert_eq!(st["sessionCount"], 0);

        // Local host puts are silently ignored
        let local_st = hub
            .call(
                "sessionCache.put",
                serde_json::json!({
                    "hostId": "local",
                    "sessionId": "s-local",
                    "events": [{ "kind": "user_message", "seq": 1, "ts": 1000, "text": "hi" }],
                    "contiguousSeq": 1
                }),
            )
            .await
            .unwrap();
        assert_eq!(local_st["sessionCount"], 0);
        let local_get = hub
            .call("sessionCache.get", serde_json::json!({ "hostId": "local", "sessionId": "s-local" }))
            .await
            .unwrap();
        assert_eq!(local_get["hit"], false);

        // Remote host put/get succeeds
        let put_st = hub
            .call(
                "sessionCache.put",
                serde_json::json!({
                    "hostId": "ssh-cache-1",
                    "sessionId": "s-1",
                    "events": [{ "kind": "user_message", "seq": 1, "ts": 1000, "text": "hello remote" }],
                    "userMessages": [{ "seq": 1, "ts": 1000, "text": "hello remote", "images": 0 }],
                    "userMessagesLoaded": true,
                    "contiguousSeq": 1,
                    "clearSeq": 0,
                    "hasMore": false
                }),
            )
            .await
            .unwrap();
        assert_eq!(put_st["sessionCount"], 1);
        assert!(put_st["totalBytes"].as_u64().unwrap() > 0);

        let hit = hub
            .call("sessionCache.get", serde_json::json!({ "hostId": "ssh-cache-1", "sessionId": "s-1" }))
            .await
            .unwrap();
        assert_eq!(hit["hit"], true);
        assert_eq!(hit["snapshot"]["contiguousSeq"], 1);
        assert_eq!(hit["snapshot"]["events"][0]["text"], "hello remote");

        // Deleting the host clears its cached sessions
        hub.call("hosts.delete", serde_json::json!({ "id": "ssh-cache-1" }))
            .await
            .unwrap();
        let after_del = hub.call("sessionCache.stats", serde_json::json!({})).await.unwrap();
        assert_eq!(after_del["sessionCount"], 0);

        // Put another entry and then disable cache via client.setSettings -> immediately wipes
        hub.call(
            "sessionCache.put",
            serde_json::json!({
                "hostId": "ssh-other",
                "sessionId": "s-2",
                "events": [{ "kind": "user_message", "seq": 1, "ts": 1000, "text": "bye" }],
                "contiguousSeq": 1
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            hub.call("sessionCache.stats", serde_json::json!({})).await.unwrap()["sessionCount"],
            1
        );
        hub.call(
            "client.setSettings",
            serde_json::json!({ "settings": { "sessionCache": { "maxMb": 0 } } }),
        )
        .await
        .unwrap();
        let after_off = hub.call("sessionCache.stats", serde_json::json!({})).await.unwrap();
        assert_eq!(after_off["maxMb"], 0);
        assert_eq!(after_off["sessionCount"], 0);
        assert_eq!(after_off["totalBytes"], 0);
    }

    #[test]
    fn open_url_blocks_encoded_mailto_attach_and_shell_metachars() {
        use super::is_safe_open_url;
        assert!(is_safe_open_url("https://example.com/docs?q=a+b#top"));
        assert!(is_safe_open_url("http://127.0.0.1:3001/path"));
        assert!(is_safe_open_url("mailto:user@example.com"));
        assert!(is_safe_open_url(
            "mailto:user@example.com?subject=Hello%20World&body=Line1%0ALine2%20https%3A%2F%2Fexample.com%3Fid%3D1%26x%3D2"
        ));
        assert!(!is_safe_open_url("mailto:user@example.com?attach=C:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?%61ttach=C:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?%2561ttach=C:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?%25252561ttach=C:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?%41TTACHMENT=/etc/passwd"));
        assert!(!is_safe_open_url("mailto:user@example.com?subject=hi;attach=C:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?subject=hi?attach=C:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?%61ttach%3dC:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?subject=hi%26attach=C:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?subject=hi%26%61ttach%3dC:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?attach%00=C:/Windows/win.ini"));
        assert!(!is_safe_open_url("mailto:user@example.com?subject=hi%00"));
        assert!(!is_safe_open_url("mailto:user@example.com?x-custom=evil"));
        assert!(!is_safe_open_url("https://example.com \"calc\""));
        assert!(!is_safe_open_url("https://example.com\\evil"));
        assert!(!is_safe_open_url("file:///etc/passwd"));
    }

    #[tokio::test]
    async fn v2_client_compat_with_v1_daemon_covers_downgrade_bulk_backlog_notifications_and_cache() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let emitted_sink = emitted.clone();
        let hub = super::ClientHub::new(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(move |ev| emitted_sink.lock().unwrap().push(ev)),
        );
        add_ssh_host(&hub, "v1", 22).await;
        let conn = hub.conn("v1");

        // 1. Seed a legacy v1 hello snapshot on HostConn (protocol: 1) and verify normalization.
        let v1_hello = crate::compat::normalize_hello(serde_json::json!({
            "protocol": 1,
            "daemonVersion": "0.9.0",
            "tools": [
                {
                    "kind": "claude",
                    "available": true,
                    "path": "/bin/claude",
                    "version": "1.0.0",
                    "oauthIsolation": "isolated",
                    "accountCount": 2,
                    "activeAccountId": "acc-1",
                    "activeAccountLabel": "Work"
                }
            ],
            "acpAgents": [
                {"id": "copilot", "name": "Copilot", "enabled": true, "available": true, "path": "/bin/copilot"}
            ]
        }));
        assert_eq!(v1_hello["agents"].as_array().unwrap().len(), 2);
        assert_eq!(v1_hello["agents"][0]["accountCount"], 2);
        assert_eq!(v1_hello["agents"][0]["activeAccountId"], "acc-1");
        assert_eq!(v1_hello["agents"][0]["activeAccountLabel"], "Work");
        assert_eq!(v1_hello["agents"][0]["oauthIsolation"], "isolated");
        assert_eq!(v1_hello["agents"][1]["id"], "acp:copilot");
        conn.protocol_version.store(1, std::sync::atomic::Ordering::SeqCst);
        *conn.status.lock().unwrap() = serde_json::json!({
            "status": "connected",
            "hello": v1_hello,
        });

        // 2. Attach mock v1 main RPC + bulk RPC channels.
        let (main_c, main_s) = tokio::io::duplex(16384);
        let (mr, mw) = tokio::io::split(main_c);
        let hub_notify = hub.clone();
        let conn_notify = conn.clone();
        let main_rpc = crate::rpc::RpcConn::start(
            mr,
            mw,
            std::sync::Arc::new(move |n| hub_notify.on_notify("v1", &conn_notify, n)),
        );
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
            conn_id: 1,
            config_ver: 0,
            rpc: main_rpc.clone(),
        });

        let (bulk_c, bulk_s) = tokio::io::duplex(16384);
        let (br, bw) = tokio::io::split(bulk_c);
        let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: None,
            local: false,
            rpc: Some(bulk_rpc),
            ..super::Bulk::default()
        };

        let seen_main = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let seen_main_srv = seen_main.clone();
        let main_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                seen_main_srv.lock().unwrap().push((req.method.clone(), req.params.clone()));
                let result = match req.method.as_str() {
                    "tools.detect" => serde_json::json!([
                        {"kind": "claude", "available": true, "path": "/bin/claude", "version": "2.0.0"}
                    ]),
                    "acp.agents" => serde_json::json!([
                        {"id": "copilot", "name": "Copilot", "enabled": true, "available": true}
                    ]),
                    "session.create" => serde_json::json!({
                        "id": "s1",
                        "tool": req.params["tool"],
                        "acpAgentId": req.params["acpAgentId"]
                    }),
                    "tools.accounts.list" => serde_json::json!({
                        "tools": [{"tool": "codex", "accounts": [{"id": "a1", "tool": "codex"}]}]
                    }),
                    "session.subscribe" => serde_json::json!({
                        "info": {"id": "s1", "tool": "acp", "acpAgentId": "copilot"},
                        "events": [{"seq": 2, "kind": "handoff", "tool": "acp", "acpAgentId": "gemini"}]
                    }),
                    _ => serde_json::json!({}),
                };
                let resp = serde_json::json!({"id": req.id, "result": result});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
                // After session.subscribe, push a legacy `acp.agentsUpdated` and `session.event` handoff
                if req.method == "session.subscribe" {
                    let n1 = serde_json::json!({
                        "method": "acp.agentsUpdated",
                        "params": {"agents": [{"id": "gemini", "name": "Gemini", "enabled": true, "available": true}]}
                    });
                    let n2 = serde_json::json!({
                        "method": "session.event",
                        "params": {"sessionId": "s1", "event": {"seq": 3, "kind": "handoff", "tool": "acp", "acpAgentId": "gemini"}}
                    });
                    sw.write_all(format!("{n1}\n{n2}\n").as_bytes()).await.unwrap();
                    sw.flush().await.unwrap();
                }
            }
        });

        let bulk_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(bulk_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                let result = match req.method.as_str() {
                    "session.history" => serde_json::json!({
                        "events": [{"seq": 1, "kind": "handoff", "tool": "acp", "acpAgentId": "copilot"}],
                        "hasMore": false
                    }),
                    "session.taskEvents" => serde_json::json!({
                        "taskId": "t1",
                        "tool": "claude",
                        "events": [{"seq": 1, "kind": "handoff", "tool": "codex"}]
                    }),
                    _ => serde_json::json!({}),
                };
                let resp = serde_json::json!({"id": req.id, "result": result});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        // 3. Compound `agents.detect` -> calls v1 `tools.detect` + `acp.agents` and updates hello.agents.
        let detected = hub.rpc("v1", "agents.detect", serde_json::json!({})).await.unwrap();
        assert_eq!(detected.as_array().unwrap().len(), 2);
        assert_eq!(detected[0]["version"], "2.0.0");
        assert_eq!(detected[1]["id"], "acp:copilot");
        assert_eq!(conn.status.lock().unwrap()["hello"]["agents"][0]["version"], "2.0.0");

        // 4. `session.create` with v2 `agent: "acp:copilot"` -> downgrades to `tool: "acp", acpAgentId: "copilot"` & normalizes response.
        let created = hub
            .rpc("v1", "session.create", serde_json::json!({"agent": "acp:copilot", "cwd": "/tmp"}))
            .await
            .unwrap();
        assert_eq!(created["agent"], "acp:copilot");
        let create_call = seen_main
            .lock()
            .unwrap()
            .iter()
            .find(|(m, _)| m == "session.create")
            .unwrap()
            .1
            .clone();
        assert_eq!(create_call["tool"], "acp");
        assert_eq!(create_call["acpAgentId"], "copilot");

        // 5. `agents.accounts.list` -> downgrades to `tools.accounts.list` & injects `authSchema`.
        let accounts = hub.rpc("v1", "agents.accounts.list", serde_json::json!({})).await.unwrap();
        assert_eq!(accounts["agents"][0]["agent"], "codex");
        assert_eq!(accounts["agents"][0]["authSchema"]["supportsConvert"], true);

        // 6. Bulk RPC channels (`session.history`, `session.taskEvents`) normalize v1 payloads too!
        let hist = hub
            .rpc("v1", "session.history", serde_json::json!({"sessionId": "s1", "beforeSeq": 10, "limit": 20}))
            .await
            .unwrap();
        assert_eq!(hist["events"][0]["agent"], "acp:copilot");
        let task_ev = hub
            .rpc("v1", "session.taskEvents", serde_json::json!({"sessionId": "s1", "taskId": "t1"}))
            .await
            .unwrap();
        assert_eq!(task_ev["agent"], "claude");
        assert_eq!(task_ev["events"][0]["agent"], "codex");

        // 7. `session.subscribe` + live notifications (`acp.agentsUpdated` -> `agents.updated`, `session.event` handoff) + `session.backlog`.
        let sub = hub
            .rpc("v1", "session.subscribe", serde_json::json!({"sessionId": "s1", "sinceSeq": 0}))
            .await
            .unwrap();
        assert_eq!(sub["info"]["agent"], "acp:copilot");
        assert_eq!(sub["events"][0]["agent"], "acp:gemini");

        // Wait briefly for the 2 pushed notifications to be processed by `on_notify`.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        {
            let evs = emitted.lock().unwrap();
            let updated = evs.iter().find(|e| e["method"] == "agents.updated").expect("agents.updated emitted");
            assert_eq!(updated["params"]["agents"][1]["id"], "acp:gemini");
            let handoff_ev = evs
                .iter()
                .find(|e| e["method"] == "session.event" && e["params"]["event"]["seq"] == 3)
                .expect("session.event handoff emitted");
            assert_eq!(handoff_ev["params"]["event"]["agent"], "acp:gemini");
        }
        assert_eq!(conn.status.lock().unwrap()["hello"]["agents"][1]["id"], "acp:gemini");

        // Verify reconnect `session.backlog` normalization too.
        let retry = hub.resubscribe_once("v1", &conn, &main_rpc, vec![("s1".into(), 0)]).await;
        assert!(retry.is_empty());
        {
            let evs = emitted.lock().unwrap();
            let backlog = evs.iter().find(|e| e["method"] == "session.backlog").expect("session.backlog emitted");
            assert_eq!(backlog["params"]["info"]["agent"], "acp:copilot");
            assert_eq!(backlog["params"]["events"][0]["agent"], "acp:gemini");
        }

        // 8. Offline `SessionCache` v1 snapshot read upgrade.
        hub.call(
            "sessionCache.put",
            serde_json::json!({
                "hostId": "v1",
                "sessionId": "s1",
                "events": [{"seq": 1, "ts": 1000, "kind": "handoff", "tool": "acp", "acpAgentId": "copilot"}],
                "userMessages": [],
                "userMessagesLoaded": true,
                "contiguousSeq": 1,
                "clearSeq": 0,
                "hasMore": false,
                "cachedAt": 1000
            }),
        )
        .await
        .unwrap();
        let cached = hub
            .call("sessionCache.get", serde_json::json!({"hostId": "v1", "sessionId": "s1"}))
            .await
            .unwrap();
        assert_eq!(cached["hit"], true);
        assert_eq!(cached["snapshot"]["events"][0]["agent"], "acp:copilot");

        main_rpc.close();
        let _ = main_srv.await;
        bulk_srv.abort();
    }

    #[tokio::test]
    async fn v2_client_detects_protocol_2_without_downgrading_or_stripping_agent_fields() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(
            dir.path().to_path_buf(),
            None,
            false,
            std::sync::Arc::new(|_| {}),
        );
        add_ssh_host(&hub, "v2", 22).await;
        let conn = hub.conn("v2");

        // Seed a real v2 hello snapshot using the actual wire field `"protocol": 2` (NOT `"protocolVersion"`).
        // Leave `conn.protocol_version` at 0 to exercise the status["hello"]["protocol"] fallback path too.
        let v2_hello = crate::compat::normalize_hello(serde_json::json!({
            "protocol": 2,
            "daemonVersion": "0.10.0",
            "agents": [
                {
                    "id": "claude",
                    "displayName": "Claude Code",
                    "custom": false,
                    "enabled": true,
                    "available": true,
                    "accountCount": 3,
                    "activeAccountId": "acc-work",
                    "activeAccountLabel": "Work",
                    "capabilities": {"bypassRestart": "onEnter"}
                },
                {
                    "id": "acp:copilot",
                    "displayName": "Copilot",
                    "custom": true,
                    "enabled": true,
                    "available": true,
                    "capabilities": {"bypassRestart": "onToggle"}
                }
            ],
            "tools": []
        }));
        *conn.status.lock().unwrap() = serde_json::json!({
            "status": "connected",
            "hello": v2_hello,
        });

        let (main_c, main_s) = tokio::io::duplex(16384);
        let (mr, mw) = tokio::io::split(main_c);
        let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc {
            conn_id: 1,
            config_ver: 0,
            rpc: main_rpc.clone(),
        });

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = seen.clone();
        let srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                seen_srv.lock().unwrap().push(req.method.clone());
                let result = match req.method.as_str() {
                    "agents.detect" => serde_json::json!([
                        {
                            "id": "claude",
                            "displayName": "Claude Code",
                            "custom": false,
                            "enabled": true,
                            "available": true,
                            "accountCount": 3,
                            "activeAccountId": "acc-work",
                            "activeAccountLabel": "Work",
                            "capabilities": {"bypassRestart": "onEnter"}
                        },
                        {
                            "id": "acp:copilot",
                            "displayName": "Copilot",
                            "custom": true,
                            "enabled": true,
                            "available": true,
                            "capabilities": {"bypassRestart": "onToggle"}
                        }
                    ]),
                    _ => serde_json::json!({}),
                };
                let resp = serde_json::json!({"id": req.id, "result": result});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        // Must send v2 `agents.detect` directly (never downgrade to `tools.detect` / `acp.agents`)
        // and preserve full v2 metadata verbatim.
        let detected = hub.rpc("v2", "agents.detect", serde_json::json!({})).await.unwrap();
        assert_eq!(seen.lock().unwrap().as_slice(), &["agents.detect"]);
        assert_eq!(detected[0]["accountCount"], 3);
        assert_eq!(detected[0]["activeAccountId"], "acc-work");
        assert_eq!(detected[0]["activeAccountLabel"], "Work");
        assert_eq!(detected[1]["capabilities"]["bypassRestart"], "onToggle");
        // Cached `hello.tools` and `hello.acpAgents` must stay synced with `hello.agents`
        // so `hosts.list` never rolls back newly detected built-ins or custom ACP agents.
        {
            let st = conn.status.lock().unwrap();
            let tools = st["hello"]["tools"].as_array().unwrap();
            assert!(tools.iter().any(|t| t["kind"] == "claude" && t["available"] == true && t["accountCount"] == 3));
            let acps = st["hello"]["acpAgents"].as_array().unwrap();
            assert_eq!(acps.len(), 1);
            assert_eq!(acps[0]["id"], "copilot");
        }

        main_rpc.close();
        let _ = srv.await;
    }

    #[test]
    fn late_agents_latest_snapshot_does_not_overwrite_newer_agents_updated() {
        let conn = super::HostConn::default();
        *conn.status.lock().unwrap() = serde_json::json!({
            "status": "connected",
            "hello": {
                "protocol": 2,
                "tools": [{"kind": "claude", "available": true}],
                "acpAgents": [],
                "agents": [{"id": "claude", "displayName": "Claude", "custom": false, "enabled": true, "available": true}]
            }
        });
        let ver_before = conn.bump_agents_ver();

        // While `agents.latest` is in flight, `agents.updated` arrives with a newly added custom ACP agent.
        {
            let mut st = conn.status.lock().unwrap();
            st["hello"]["agents"] = serde_json::json!([
                {"id": "claude", "displayName": "Claude", "custom": false, "enabled": true, "available": true},
                {"id": "acp:newone", "displayName": "New One", "custom": true, "enabled": true, "available": true}
            ]);
            crate::compat::sync_legacy_hello_fields_from_agents(&mut st["hello"]);
            conn.bump_agents_ver();
        }

        // Now the stale `agents.latest` response arrives carrying only `claude`.
        let mut stale_resp = serde_json::json!({
            "agents": {"claude": {"latest": "2.4.0"}},
            "tools": {"claude": {"latest": "2.4.0"}},
            "jobs": {},
            "agentsInfo": [{"id": "claude", "displayName": "Claude", "custom": false, "enabled": true, "available": true}],
            "info": [{"kind": "claude", "available": true}]
        });
        assert!(!conn.apply_latest_agents_snapshot(ver_before, &mut stale_resp));
        // Version metadata stays intact, but stale `agentsInfo`/`info` are stripped.
        assert_eq!(stale_resp["agents"]["claude"]["latest"], "2.4.0");
        assert!(stale_resp.get("agentsInfo").is_none());
        assert!(stale_resp.get("info").is_none());
        // Cached `hello.agents` & `hello.acpAgents` still have `acp:newone`.
        let st = conn.status.lock().unwrap();
        assert_eq!(st["hello"]["agents"].as_array().unwrap().len(), 2);
        assert_eq!(st["hello"]["acpAgents"][0]["id"], "newone");
        drop(st);

        // When no concurrent update occurred, `agents.latest` DOES apply its fresh snapshot.
        let ver_fresh = conn.agents_ver.load(std::sync::atomic::Ordering::SeqCst);
        let mut fresh_resp = serde_json::json!({
            "agents": {"claude": {"latest": "2.4.0"}},
            "agentsInfo": [
                {"id": "claude", "displayName": "Claude", "custom": false, "enabled": true, "available": true, "version": "2.4.0"},
                {"id": "acp:newone", "displayName": "New One", "custom": true, "enabled": true, "available": true}
            ]
        });
        assert!(conn.apply_latest_agents_snapshot(ver_fresh, &mut fresh_resp));
        assert!(fresh_resp.get("agentsInfo").is_some());
        assert_eq!(conn.status.lock().unwrap()["hello"]["agents"][0]["version"], "2.4.0");
    }

    #[test]
    fn upload_progress_resets_on_fallback_upload() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let last_pct = AtomicU64::new(0);
        let last_total = AtomicU64::new(0);

        // First (.gz) upload: 8 MiB total
        assert!(super::should_report_upload_progress(&last_pct, &last_total, 100_000, 8_000_000));
        assert!(!super::should_report_upload_progress(&last_pct, &last_total, 200_000, 8_000_000));
        assert!(super::should_report_upload_progress(&last_pct, &last_total, 8_000_000, 8_000_000));
        assert_eq!(last_pct.load(Ordering::Relaxed), 100);

        // Fallback raw upload (20 MiB total) starts from 0% and must immediately reset progress.
        assert!(super::should_report_upload_progress(&last_pct, &last_total, 128_000, 20_000_000));
        assert_eq!(last_pct.load(Ordering::Relaxed), 0);
        assert!(!super::should_report_upload_progress(&last_pct, &last_total, 400_000, 20_000_000));
        assert!(super::should_report_upload_progress(&last_pct, &last_total, 1_000_000, 20_000_000));
        assert_eq!(last_pct.load(Ordering::Relaxed), 5);
        assert!(super::should_report_upload_progress(&last_pct, &last_total, 20_000_000, 20_000_000));

        // Even with an identical total size, a lower percentage triggers reset.
        assert!(super::should_report_upload_progress(&last_pct, &last_total, 200_000, 20_000_000));
        assert_eq!(last_pct.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn local_subscribe_uses_single_main_rpc_without_bulk_split() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
        let conn = hub.conn("local");
        conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

        let (main_c, main_s) = tokio::io::duplex(16384);
        let (mr, mw) = tokio::io::split(main_c);
        let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

        let (bulk_c, _bulk_s) = tokio::io::duplex(16384);
        let (br, bw) = tokio::io::split(bulk_c);
        let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: None,
            local: true,
            rpc: Some(bulk_rpc),
            ..super::Bulk::default()
        };

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let seen_srv = seen.clone();
        let main_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                seen_srv.lock().unwrap().push((req.method.clone(), req.params.clone()));
                let resp = serde_json::json!({
                    "id": req.id,
                    "result": {
                        "info": {"id": "s1", "lastSeq": 3, "agent": "claude", "tool": "claude"},
                        "events": [
                            {"seq": 1, "ts": 10, "kind": "user_message", "text": "a"},
                            {"seq": 2, "ts": 20, "kind": "assistant_text", "id": "m1", "text": "b"},
                            {"seq": 3, "ts": 30, "kind": "turn_end"}
                        ],
                        "hasMore": false
                    }
                });
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        let raw = hub
            .call_raw("rpc", serde_json::json!({"id": "local", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["events"].as_array().unwrap().len(), 3);
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "session.subscribe");
        assert_eq!(calls[0].1["tail"], 200);
        assert_eq!(conn.subs.lock().unwrap().get("s1").copied(), Some(3));
        main_srv.await.unwrap();
    }

    #[tokio::test]
    async fn ssh_v2_concurrent_subscribe_fast_path_delta_and_rewind_skew() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        async fn run_case(
            sub_last_seq: i64,
            concurrent_hist_seqs: Vec<i64>,
            delta_events: Vec<serde_json::Value>,
            refetch_seqs: Vec<i64>,
        ) -> (serde_json::Value, Vec<(String, serde_json::Value)>, Vec<(String, serde_json::Value)>) {
            let dir = tempfile::tempdir().unwrap();
            let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
            add_ssh_host(&hub, "ssh1", 22).await;
            let conn = hub.conn("ssh1");
            conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

            let (main_c, main_s) = tokio::io::duplex(32768);
            let (mr, mw) = tokio::io::split(main_c);
            let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
            *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

            let (bulk_c, bulk_s) = tokio::io::duplex(32768);
            let (br, bw) = tokio::io::split(bulk_c);
            let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
            *conn.bulk.lock().await = super::Bulk {
                conn_id: 1,
                cmd: None,
                local: false,
                rpc: Some(bulk_rpc),
                ..super::Bulk::default()
            };

            let main_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let bulk_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mc = main_calls.clone();
            let bc = bulk_calls.clone();

            let main_srv = tokio::spawn(async move {
                let (sr, mut sw) = tokio::io::split(main_s);
                let mut lines = tokio::io::BufReader::new(sr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                    mc.lock().unwrap().push((req.method.clone(), req.params.clone()));
                    let result = if req.params["sinceSeq"].as_i64().unwrap_or(0) > 0 {
                        serde_json::json!({
                            "info": {"id": "s1", "lastSeq": sub_last_seq},
                            "events": delta_events,
                            "serverNow": 2000
                        })
                    } else {
                        serde_json::json!({
                            "info": {"id": "s1", "lastSeq": sub_last_seq},
                            "events": [],
                            "hasMore": sub_last_seq > 0,
                            "serverNow": 1000
                        })
                    };
                    let resp = serde_json::json!({"id": req.id, "result": result});
                    sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                    sw.flush().await.unwrap();
                }
            });

            let bulk_srv = tokio::spawn(async move {
                let (sr, mut sw) = tokio::io::split(bulk_s);
                let mut lines = tokio::io::BufReader::new(sr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                    bc.lock().unwrap().push((req.method.clone(), req.params.clone()));
                    let seqs = if req.params.get("beforeSeq").is_some() {
                        &refetch_seqs
                    } else {
                        &concurrent_hist_seqs
                    };
                    let events: Vec<serde_json::Value> = seqs
                        .iter()
                        .map(|&s| serde_json::json!({"seq": s, "ts": s * 10, "kind": "user_message", "text": format!("m{s}")}))
                        .collect();
                    let resp = serde_json::json!({"id": req.id, "result": {"events": events, "hasMore": false}});
                    sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                    sw.flush().await.unwrap();
                }
            });

            let raw = hub
                .call_raw("rpc", serde_json::json!({"id": "ssh1", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}))
                .await
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            main_rpc.close();
            main_srv.abort();
            bulk_srv.abort();
            let m = main_calls.lock().unwrap().clone();
            let b = bulk_calls.lock().unwrap().clone();
            (parsed, m, b)
        }

        // Case A: exact match -> 1 RTT (1 subscribe(tail: 0) + 1 history(limit: 200), zero extra calls).
        let (res_a, main_a, bulk_a) = run_case(5, vec![3, 4, 5], vec![], vec![]).await;
        assert_eq!(main_a.len(), 1);
        assert_eq!(main_a[0].1["tail"], 0);
        assert_eq!(bulk_a.len(), 1);
        assert!(bulk_a[0].1.get("beforeSeq").is_none());
        let seqs_a: Vec<i64> = res_a["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
        assert_eq!(seqs_a, vec![3, 4, 5]);

        // Case B: forward delta (new event seq 6 arrived between concurrent history & subscribe).
        let (res_b, main_b, bulk_b) = run_case(
            6,
            vec![3, 4, 5],
            vec![serde_json::json!({"seq": 6, "ts": 60, "kind": "assistant_text", "id": "a6", "text": "hi"})],
            vec![],
        )
        .await;
        assert_eq!(main_b.len(), 2);
        assert_eq!(main_b[1].1["sinceSeq"], 5);
        assert_eq!(bulk_b.len(), 1);
        let seqs_b: Vec<i64> = res_b["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
        assert_eq!(seqs_b, vec![3, 4, 5, 6]);

        // Case C: reverse skew (`hist_max 6 > anchor 4` from /clear or rewind) -> discards & refetches anchored at `beforeSeq: 5`.
        let (res_c, _main_c, bulk_c) = run_case(4, vec![3, 4, 5, 6], vec![], vec![3, 4]).await;
        assert_eq!(bulk_c.len(), 2);
        assert_eq!(bulk_c[1].1["beforeSeq"], 5);
        let seqs_c: Vec<i64> = res_c["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
        assert_eq!(seqs_c, vec![3, 4]);

        // Case D: forward delta contains `rewound` marker -> discards concurrent history, still refreshes
        // metadata (`serverNow`) from the delta response, and refetches cleanly.
        let (res_d, _main_d, bulk_d) = run_case(
            7,
            vec![1, 2, 3, 4, 5, 6],
            vec![serde_json::json!({"seq": 7, "ts": 70, "kind": "rewound", "toSeq": 3, "turn": 1})],
            vec![1, 2, 7],
        )
        .await;
        assert_eq!(bulk_d.len(), 2);
        assert_eq!(bulk_d[1].1["beforeSeq"], 8);
        assert_eq!(res_d["serverNow"], 2000);
        let seqs_d: Vec<i64> = res_d["events"].as_array().unwrap().iter().map(|e| e["seq"].as_i64().unwrap()).collect();
        assert_eq!(seqs_d, vec![1, 2, 7]);
    }

    #[tokio::test]
    async fn ssh_v2_subscribe_syncs_mode_switch_on_delta_and_recovers_when_anchor_zero_bulk_fails() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        // 1. Mode switch (Structured -> Terminal) + delta invalidation updates `info`, clears `live`, sets `terminal`,
        //    and includes `delta_env.info.lastSeq` in `refetch_anchor`.
        {
            let dir = tempfile::tempdir().unwrap();
            let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
            add_ssh_host(&hub, "ssh-mode", 22).await;
            let conn = hub.conn("ssh-mode");
            conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

            let (main_c, main_s) = tokio::io::duplex(32768);
            let (mr, mw) = tokio::io::split(main_c);
            let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
            *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

            let (bulk_c, bulk_s) = tokio::io::duplex(32768);
            let (br, bw) = tokio::io::split(bulk_c);
            let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
            *conn.bulk.lock().await = super::Bulk {
                conn_id: 1,
                cmd: None,
                local: false,
                rpc: Some(bulk_rpc),
                ..super::Bulk::default()
            };

            let bulk_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let bc = bulk_calls.clone();

            let main_srv = tokio::spawn(async move {
                let (sr, mut sw) = tokio::io::split(main_s);
                let mut lines = tokio::io::BufReader::new(sr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                    let result = if req.params["sinceSeq"].as_i64().unwrap_or(0) > 0 {
                        serde_json::json!({
                            "info": {"id": "s1", "mode": "terminal", "lastSeq": 9},
                            "events": [{"seq": 7, "ts": 70, "kind": "cleared"}],
                            "serverNow": 2222,
                            "terminal": "dGVybQ=="
                        })
                    } else {
                        serde_json::json!({
                            "info": {"id": "s1", "mode": "structured", "lastSeq": 7},
                            "events": [],
                            "hasMore": true,
                            "serverNow": 1111,
                            "live": {"text": "stale"}
                        })
                    };
                    let resp = serde_json::json!({"id": req.id, "result": result});
                    sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                    sw.flush().await.unwrap();
                }
            });

            let bulk_srv = tokio::spawn(async move {
                let (sr, mut sw) = tokio::io::split(bulk_s);
                let mut lines = tokio::io::BufReader::new(sr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                    bc.lock().unwrap().push(req.params.clone());
                    let resp = if req.params.get("beforeSeq").is_some() {
                        serde_json::json!({"id": req.id, "result": {"events": [{"seq": 9, "ts": 90, "kind": "user_message", "text": "after"}], "hasMore": false, "maxSeq": 9}})
                    } else {
                        serde_json::json!({"id": req.id, "result": {"events": [{"seq": 5, "ts": 50, "kind": "user_message", "text": "old"}], "hasMore": false, "maxSeq": 5}})
                    };
                    sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                    sw.flush().await.unwrap();
                }
            });

            let raw = hub
                .call_raw("rpc", serde_json::json!({"id": "ssh-mode", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}))
                .await
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            main_rpc.close();
            main_srv.abort();
            bulk_srv.abort();

            let b = bulk_calls.lock().unwrap().clone();
            assert_eq!(b.len(), 2);
            // `delta_env.info.lastSeq` (9) must advance `refetch_anchor` so `beforeSeq` is 10.
            assert_eq!(b[1]["beforeSeq"], 10);
            assert_eq!(parsed["info"]["mode"], "terminal");
            assert_eq!(parsed["serverNow"], 2222);
            assert_eq!(parsed["terminal"], "dGVybQ==");
            assert!(parsed.get("live").is_none());
            assert_eq!(parsed["events"][0]["seq"], 9);
        }

        // 2. When `info.lastSeq` is missing (anchor == 0), `hasMore == true`, and concurrent bulk history
        //    drops, `subscribe_raw` must fall back to refetching `session.history` without `beforeSeq` on main.
        {
            let dir = tempfile::tempdir().unwrap();
            let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
            add_ssh_host(&hub, "ssh-zero", 22).await;
            let conn = hub.conn("ssh-zero");
            conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

            let (main_c, main_s) = tokio::io::duplex(32768);
            let (mr, mw) = tokio::io::split(main_c);
            let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
            *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });

            let (bulk_c, bulk_s) = tokio::io::duplex(4096);
            let (br, bw) = tokio::io::split(bulk_c);
            let bulk_rpc = crate::rpc::RpcConn::start(br, bw, std::sync::Arc::new(|_| {}));
            *conn.bulk.lock().await = super::Bulk {
                conn_id: 1,
                cmd: None,
                local: false,
                rpc: Some(bulk_rpc),
                ..super::Bulk::default()
            };

            let main_srv = tokio::spawn(async move {
                let (sr, mut sw) = tokio::io::split(main_s);
                let mut lines = tokio::io::BufReader::new(sr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                    let result = if req.method == "session.subscribe" {
                        serde_json::json!({
                            "info": {"id": "s1"},
                            "events": [],
                            "hasMore": true,
                            "serverNow": 3000
                        })
                    } else {
                        assert_eq!(req.method, "session.history");
                        assert!(req.params.get("beforeSeq").is_none());
                        serde_json::json!({
                            "events": [{"seq": 12, "ts": 120, "kind": "user_message", "text": "recovered"}],
                            "hasMore": false,
                            "maxSeq": 12
                        })
                    };
                    let resp = serde_json::json!({"id": req.id, "result": result});
                    sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                    sw.flush().await.unwrap();
                }
            });

            // Drop bulk server immediately so the concurrent `session.history` call fails with disconnect.
            drop(bulk_s);

            let raw = hub
                .call_raw("rpc", serde_json::json!({"id": "ssh-zero", "method": "session.subscribe", "params": {"sessionId": "s1", "sinceSeq": 0, "tail": 200}}))
                .await
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
            main_rpc.close();
            main_srv.abort();

            assert_eq!(parsed["events"][0]["seq"], 12);
            assert_eq!(parsed["events"][0]["text"], "recovered");
            assert_eq!(parsed["hasMore"], false);
        }
    }

    #[tokio::test]
    async fn bulk_lane_negative_cache_falls_back_to_main_immediately() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
        add_ssh_host(&hub, "ssh-max", 22).await;
        let conn = hub.conn("ssh-max");
        conn.protocol_version.store(2, std::sync::atomic::Ordering::SeqCst);

        let (main_c, main_s) = tokio::io::duplex(16384);
        let (mr, mw) = tokio::io::split(main_c);
        let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: Some("exec yi-agentd bridge".into()),
            local: false,
            rpc: None,
            io_rpc: None,
            session_disabled: true,
            io_disabled: true,
        };

        let main_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            if let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                let resp = serde_json::json!({"id": req.id, "result": {"events": [], "hasMore": false}});
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        assert!(hub.bulk_rpc(&conn, super::BulkLane::Session).await.is_none());
        assert!(hub.bulk_rpc(&conn, super::BulkLane::Io).await.is_none());
        let raw = hub
            .call_raw("rpc", serde_json::json!({"id": "ssh-max", "method": "session.history", "params": {"sessionId": "s1"}}))
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["hasMore"], false);
        main_srv.await.unwrap();
    }

    #[test]
    fn fast_subscribe_and_history_helpers_handle_utf8_boundaries() {
        let utf8 = "\u{4e2d}\u{6587}\u{6d4b}\u{8bd5}\u{1f680}".repeat(30);
        // History payload with multi-byte UTF-8 right across the 64-byte tail window.
        let hist = format!(
            "{{\"events\":[{{\"seq\":41,\"ts\":1,\"kind\":\"assistant_text\",\"text\":\"{utf8}\"}}],\"hasMore\":true,\"maxSeq\":41}}"
        );
        let (events_slice, has_more, max_seq) =
            super::split_history_fast(&hist).expect("split_history_fast should match");
        assert!(has_more);
        assert_eq!(max_seq, 41);
        let parsed_events: serde_json::Value = serde_json::from_str(events_slice).unwrap();
        assert_eq!(parsed_events[0]["text"].as_str(), Some(utf8.as_str()));

        // Subscribe payload with multi-byte UTF-8 right across the 48/128-byte tail windows.
        let sub_raw = format!(
            "{{\"info\":{{\"id\":\"s1\",\"lastSeq\":41}},\"events\":[],\"hasMore\":true,\"serverNow\":123,\"live\":{{\"text\":\"{utf8}\"}},\"maxSeq\":41}}"
        );
        assert_eq!(super::try_extract_subscribe_tail_meta(&sub_raw), Some((41, false)));

        let sub_env: super::SubscribeRawEnvelope = serde_json::from_str(&sub_raw).unwrap();
        let merged = super::build_merged_subscribe_json(&sub_env, events_slice, has_more, max_seq);
        let merged_val: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(merged_val["events"][0]["seq"], 41);
        assert_eq!(merged_val["hasMore"], true);
        assert_eq!(merged_val["maxSeq"], 41);
        assert_eq!(merged_val["live"]["text"].as_str(), Some(utf8.as_str()));

        // Nested `"reset":true` inside an event body near the tail must NOT false-positive top-level `reset`.
        let nested_reset = r#"{"info":{"id":"s1"},"events":[{"seq":9,"ts":1,"kind":"tool_call","input":{"reset":true}}],"serverNow":1,"live":{},"maxSeq":9}"#;
        assert_eq!(super::try_extract_subscribe_tail_meta(nested_reset), Some((9, false)));

        // Top-level `reset: true` emitted by `build_merged_subscribe_json` must be detected even when `live` > 256 bytes.
        let reset_sub_raw = format!(
            "{{\"info\":{{\"id\":\"s1\"}},\"events\":[],\"reset\":true,\"serverNow\":123,\"live\":{{\"text\":\"{}\"}},\"maxSeq\":41}}",
            "a".repeat(512)
        );
        let reset_sub_env: super::SubscribeRawEnvelope = serde_json::from_str(&reset_sub_raw).unwrap();
        let merged_reset = super::build_merged_subscribe_json(&reset_sub_env, events_slice, false, 41);
        assert_eq!(super::try_extract_subscribe_tail_meta(&merged_reset), Some((41, true)));
    }

    #[tokio::test]
    async fn legacy_remote_media_range_caches_full_file_and_fetches_once() {
        use base64::Engine;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let hub = super::ClientHub::new(dir.path().to_path_buf(), None, false, std::sync::Arc::new(|_| {}));
        add_ssh_host(&hub, "ssh-legacy", 22).await;
        let conn = hub.conn("ssh-legacy");
        conn.protocol_version.store(2, Ordering::SeqCst);

        let (main_c, main_s) = tokio::io::duplex(65536);
        let (mr, mw) = tokio::io::split(main_c);
        let main_rpc = crate::rpc::RpcConn::start(mr, mw, std::sync::Arc::new(|_| {}));
        *conn.rpc.lock().unwrap() = Some(super::BoundRpc { conn_id: 1, config_ver: 0, rpc: main_rpc.clone() });
        *conn.bulk.lock().await = super::Bulk {
            conn_id: 1,
            cmd: None,
            local: false,
            rpc: None,
            io_rpc: None,
            session_disabled: true,
            io_disabled: true,
        };

        // Construct a valid MP4 payload (128 KiB) with `ftypisom` magic bytes
        let mut mp4 = vec![0u8; 128 * 1024];
        mp4[..12].copy_from_slice(&[0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm']);
        for (i, b) in mp4[12..].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&mp4);
        let rpc_calls = std::sync::Arc::new(AtomicUsize::new(0));
        let rpc_calls_srv = rpc_calls.clone();
        let b64_srv = b64.clone();

        let main_srv = tokio::spawn(async move {
            let (sr, mut sw) = tokio::io::split(main_s);
            let mut lines = tokio::io::BufReader::new(sr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: yi_proto::Request = serde_json::from_str(&line).unwrap();
                rpc_calls_srv.fetch_add(1, Ordering::SeqCst);
                assert_eq!(req.method, "fs.read");
                let resp = serde_json::json!({
                    "id": req.id,
                    "result": { "base64": b64_srv, "size": 128 * 1024 }
                });
                sw.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
                sw.flush().await.unwrap();
            }
        });

        let tok = hub.previews.file_token_ext(
            "ssh-legacy",
            "/remote/demo.mp4",
            None,
            50 * 1024 * 1024,
            crate::preview::PreviewFileKind::Video,
            false,
            false, // legacy daemon without range support
        );
        let path = format!("{tok}/demo.mp4");

        // 1. HEAD populates cache with 1 remote RPC
        let r_head = hub.serve_preview_range(&path, None, true).await.unwrap();
        assert_eq!(r_head.status, 200);
        assert_eq!(r_head.content_length, 128 * 1024);
        assert!(r_head.body.is_empty());
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 1);

        // 2. Safari probe bytes=0-1 hits cache (0 extra RPCs) and returns exact 2 bytes
        let r_probe = hub.serve_preview_range(&path, Some("bytes=0-1"), false).await.unwrap();
        assert_eq!(r_probe.status, 206);
        assert_eq!(r_probe.content_range.as_deref(), Some("bytes 0-1/131072"));
        assert_eq!(r_probe.body, mp4[0..2]);

        // 3. Open-ended bytes=0- hits cache (0 extra RPCs)
        let r_open = hub.serve_preview_range(&path, Some("bytes=0-"), false).await.unwrap();
        assert_eq!(r_open.status, 206);
        assert_eq!(r_open.body.len(), 128 * 1024);

        // 4. Mid-file bounded seek & suffix tail probe hit cache (0 extra RPCs)
        let r_mid = hub.serve_preview_range(&path, Some("bytes=4096-4195"), false).await.unwrap();
        assert_eq!(r_mid.status, 206);
        assert_eq!(r_mid.body, mp4[4096..=4195]);

        let r_tail = hub.serve_preview_range(&path, Some("bytes=-64"), false).await.unwrap();
        assert_eq!(r_tail.status, 206);
        assert_eq!(r_tail.body, mp4[128 * 1024 - 64..]);

        assert_eq!(rpc_calls.load(Ordering::SeqCst), 1, "legacy remote media must only be fetched once across Range probes");
        main_rpc.close();
        main_srv.abort();
    }

    #[tokio::test]
    async fn serve_preview_range_enforces_sandbox_csp_for_image_and_generic() {
        let (dir, hub, _events) = test_hub();
        hub.add_test_local_host();

        let svg_path = dir.path().join("diagram.svg");
        let html_path = dir.path().join("page.html");
        std::fs::write(
            &svg_path,
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
        )
        .unwrap();
        std::fs::write(&html_path, b"<!doctype html><script>alert(1)</script>").unwrap();

        let svg_tok = hub
            .call(
                "preview.file",
                serde_json::json!({
                    "id": "local",
                    "path": svg_path.display().to_string(),
                    "kind": "image"
                }),
            )
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        let svg_resp = hub
            .serve_preview_range(&format!("{svg_tok}/diagram.svg"), None, false)
            .await
            .unwrap();
        let svg_csp = svg_resp.csp.as_deref().expect("Image preview must carry CSP");
        assert!(svg_csp.contains("sandbox"), "svg_csp={svg_csp}");
        assert!(!svg_csp.contains("allow-scripts"), "svg_csp={svg_csp}");
        assert!(!svg_csp.contains("allow-same-origin"), "svg_csp={svg_csp}");
        assert!(svg_csp.contains("default-src 'none'"), "svg_csp={svg_csp}");

        let gen_tok = hub
            .call(
                "preview.file",
                serde_json::json!({
                    "id": "local",
                    "path": html_path.display().to_string(),
                    "kind": ""
                }),
            )
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        let gen_resp = hub
            .serve_preview_range(&format!("{gen_tok}/page.html"), None, false)
            .await
            .unwrap();
        let gen_csp = gen_resp.csp.as_deref().expect("Generic preview must carry CSP");
        assert!(gen_csp.contains("sandbox"), "gen_csp={gen_csp}");
        assert!(!gen_csp.contains("allow-scripts"), "gen_csp={gen_csp}");
        assert!(!gen_csp.contains("allow-same-origin"), "gen_csp={gen_csp}");
        assert!(gen_csp.contains("default-src 'none'"), "gen_csp={gen_csp}");
    }

    #[tokio::test]
    async fn hosts_save_blocks_secret_transplantation_on_endpoint_change() {
        let (_dir, hub, _events) = test_hub();
        hub.call(
            "hosts.save",
            serde_json::json!({
                "host": {
                    "id": "ssh-sec",
                    "name": "Prod",
                    "kind": "ssh",
                    "autoConnect": false,
                    "ssh": {
                        "host": "prod.example",
                        "port": 22,
                        "user": "alice",
                        "jumpHostId": "bastion-1",
                        "auth": "password",
                        "password": "s3cr3t-password",
                        "passphrase": "s3cr3t-passphrase",
                        "keyText": "-----BEGIN KEY-----"
                    }
                }
            }),
        )
        .await
        .unwrap();

        // Renaming while keeping (kind, host, port, user, jumpHostId) unchanged preserves redacted secrets
        hub.call(
            "hosts.save",
            serde_json::json!({
                "host": {
                    "id": "ssh-sec",
                    "name": "Prod Renamed",
                    "kind": "ssh",
                    "autoConnect": false,
                    "ssh": {
                        "host": "prod.example",
                        "port": 22,
                        "user": "alice",
                        "jumpHostId": "bastion-1",
                        "auth": "password",
                        "password": "********",
                        "passphrase": "********",
                        "keyText": "********"
                    }
                }
            }),
        )
        .await
        .unwrap();
        let saved = hub.host("ssh-sec").unwrap();
        let ssh = saved.ssh.as_ref().unwrap();
        assert_eq!(ssh.password, "s3cr3t-password");
        assert_eq!(ssh.passphrase, "s3cr3t-passphrase");
        assert_eq!(ssh.key_text, "-----BEGIN KEY-----");

        // Mutating host, port, user, or jumpHostId while keeping any masked secret must fail with INVALID_PARAMS
        for (mut_host, mut_port, mut_user, mut_jump, pwd, pass, key) in [
            ("evil.example", 22u16, "alice", "bastion-1", "********", "", ""),
            ("prod.example", 2222u16, "alice", "bastion-1", "", "********", ""),
            ("prod.example", 22u16, "mallory", "bastion-1", "", "", "********"),
            ("prod.example", 22u16, "alice", "bastion-evil", "********", "", ""),
        ] {
            let err = hub
                .call(
                    "hosts.save",
                    serde_json::json!({
                        "host": {
                            "id": "ssh-sec",
                            "name": "Prod Renamed",
                            "kind": "ssh",
                            "autoConnect": false,
                            "ssh": {
                                "host": mut_host,
                                "port": mut_port,
                                "user": mut_user,
                                "jumpHostId": mut_jump,
                                "auth": "password",
                                "password": pwd,
                                "passphrase": pass,
                                "keyText": key
                            }
                        }
                    }),
                )
                .await
                .unwrap_err();
            assert_eq!(super::error_code(&err), Some(yi_proto::error_codes::INVALID_PARAMS));
        }

        // Stored secrets and endpoint must remain intact after rejected attempts
        let after = hub.host("ssh-sec").unwrap();
        let ssh_after = after.ssh.as_ref().unwrap();
        assert_eq!(ssh_after.host, "prod.example");
        assert_eq!(ssh_after.port, 22);
        assert_eq!(ssh_after.user, "alice");
        assert_eq!(ssh_after.jump_host_id, "bastion-1");
        assert_eq!(ssh_after.password, "s3cr3t-password");
        assert_eq!(ssh_after.passphrase, "s3cr3t-passphrase");
        assert_eq!(ssh_after.key_text, "-----BEGIN KEY-----");

        // Providing a new explicit password when changing endpoint succeeds cleanly
        hub.call(
            "hosts.save",
            serde_json::json!({
                "host": {
                    "id": "ssh-sec",
                    "name": "Staging",
                    "kind": "ssh",
                    "autoConnect": false,
                    "ssh": {
                        "host": "staging.example",
                        "port": 2222,
                        "user": "bob",
                        "auth": "password",
                        "password": "new-password",
                        "passphrase": "",
                        "keyText": ""
                    }
                }
            }),
        )
        .await
        .unwrap();
        let updated = hub.host("ssh-sec").unwrap();
        assert_eq!(updated.ssh.as_ref().unwrap().password, "new-password");
    }
}
