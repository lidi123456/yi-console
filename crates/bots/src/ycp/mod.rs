//! YCP v1.0 Gateway: hosts the local loopback WebSocket server (`ws://127.0.0.1:<port>/ycp/v1`),
//! supervises managed Stdio connector subprocesses, discovers local extension manifests,
//! and tracks live authenticated connector sessions.

pub mod bundled;
pub mod connection;
pub mod mcp_client;
pub mod protocol;

pub use bundled::ensure_bundled_extensions;

use crate::engine::Engine;
use crate::store::ExternalConnectorRow;
use connection::LiveConnector;
use futures_util::{SinkExt, StreamExt};
use protocol::{ConnectorManifest, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Semaphore};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request as WsRequest, Response as WsResponse};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

pub const DEFAULT_PORT: u16 = 19800;
pub const GATEWAY_PATH: &str = "/ycp/v1";
/// Internal KV namespace tracking timestamps bumped strictly on explicit connector
/// creation/config saves (`connectors.create` / `connectors.update`), never on
/// enable/disable toggles or token rotations.
pub(crate) const CONFIG_UPDATED_AT_KV_NS: &str = "_connector_config_updated_at";
const MAX_WS_CONNECTIONS: usize = 64;
pub(crate) const MAX_STDIO_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_ICON_BYTES: u64 = 64 * 1024;

/// Spawn a `tokio::process::Command` from a dedicated immortal OS thread on Linux so children
/// that arm `PR_SET_PDEATHSIG` are never signaled when a Tokio worker or blocking thread exits
/// (e.g. after `tokio::task::block_in_place` + `thread_keep_alive`). Pass-through on non-Linux.
pub(crate) fn spawn_tokio(mut cmd: tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    #[cfg(target_os = "linux")]
    {
        use std::sync::{mpsc as std_mpsc, OnceLock};
        type Job = Box<dyn FnOnce() + Send + 'static>;
        static TX: OnceLock<Mutex<std_mpsc::Sender<Job>>> = OnceLock::new();
        let tx = TX.get_or_init(|| {
            let (tx, rx) = std_mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("yi-ycp-spawner".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                })
                .expect("failed to start Linux YCP process spawner thread");
            Mutex::new(tx)
        });
        let handle = tokio::runtime::Handle::try_current().ok();
        let (done_tx, done_rx) =
            std_mpsc::sync_channel::<std::thread::Result<std::io::Result<tokio::process::Child>>>(1);
        let job: Job = Box::new(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _guard = handle.as_ref().map(tokio::runtime::Handle::enter);
                cmd.spawn()
            }));
            let _ = done_tx.send(res);
        });
        {
            let guard = tx.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .send(job)
                .expect("Linux YCP process spawner thread unexpectedly exited");
        }
        match done_rx
            .recv()
            .expect("Linux YCP process spawner thread dropped reply channel")
        {
            Ok(res) => res,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        cmd.spawn()
    }
}

/// Configure piped stdout/stderr, spawn via [`spawn_tokio`], and collect output.
pub(crate) async fn output_tokio(
    mut cmd: tokio::process::Command,
) -> std::io::Result<std::process::Output> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = spawn_tokio(cmd)?;
    child.wait_with_output().await
}

/// Read a single `\n`-terminated UTF-8 line up to `max_bytes` bytes (excluding trailing `\r\n`).
/// Returns `Ok(None)` at EOF and `Err(InvalidData)` without unbounded buffering if a line exceeds `max_bytes`.
pub(crate) async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > max_bytes {
                reader.consume(pos + 1);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Stdio line exceeded {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let n = available.len();
        if buf.len() + n > max_bytes {
            reader.consume(n);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Stdio line exceeded {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(n);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf).map(Some).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid UTF-8 on stdio: {e}"),
        )
    })
}

/// Read a single `\n`-terminated line up to `max_bytes` raw bytes (excluding trailing `\r\n`),
/// discarding excess bytes until `\n` (or EOF) and decoding lossily as UTF-8.
/// Never returns `InvalidData` on oversized lines or non-UTF-8 bytes so draining subprocess stderr
/// never breaks and closes the pipe.
pub(crate) async fn read_lossy_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut truncated = false;
    loop {
        let (to_consume, found_nl) = match reader.fill_buf().await {
            Ok(available) if available.is_empty() => {
                if buf.is_empty() && !truncated {
                    return Ok(None);
                }
                break;
            }
            Ok(available) => {
                if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                    if !truncated {
                        let remaining = max_bytes.saturating_sub(buf.len());
                        if pos > remaining {
                            buf.extend_from_slice(&available[..remaining]);
                            truncated = true;
                        } else {
                            buf.extend_from_slice(&available[..pos]);
                        }
                    }
                    (pos + 1, true)
                } else {
                    let n = available.len();
                    if !truncated {
                        let remaining = max_bytes.saturating_sub(buf.len());
                        if n > remaining {
                            buf.extend_from_slice(&available[..remaining]);
                            truncated = true;
                        } else {
                            buf.extend_from_slice(available);
                        }
                    }
                    (n, false)
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        reader.consume(to_consume);
        if found_nl {
            break;
        }
    }
    if !truncated && buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let mut line = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        line.push_str(" ...[truncated]");
    }
    Ok(Some(line))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayStatus {
    pub running: bool,
    pub port: u16,
    pub preferred_port: u16,
    pub url: String,
    pub protocol_version: String,
    pub discovery_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

async fn wait_stop(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

struct AbortOnDrop(Vec<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for h in &self.0 {
            h.abort();
        }
    }
}

struct ManagedProc {
    run_id: u64,
    stop_tx: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct ManagedState {
    active: HashMap<String, ManagedProc>,
    exiting: HashMap<String, Vec<(u64, tokio::task::JoinHandle<()>)>>,
}

impl ManagedState {
    fn prune_and_has_exiting(&mut self, connector_id: &str) -> bool {
        match self.exiting.get_mut(connector_id) {
            Some(list) => {
                list.retain(|(_, h)| !h.is_finished());
                if list.is_empty() {
                    self.exiting.remove(connector_id);
                    false
                } else {
                    true
                }
            }
            None => false,
        }
    }
}

pub struct YcpGateway {
    live: Mutex<HashMap<String, Arc<LiveConnector>>>,
    managed: Mutex<ManagedState>,
    next_managed_run_id: AtomicU64,
    status: Mutex<GatewayStatus>,
    ws_stop: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    ws_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    ws_sem: Arc<Semaphore>,
    shutting_down: AtomicBool,
    ws_lock: tokio::sync::Mutex<()>,
    data_dir: PathBuf,
}

impl YcpGateway {
    pub fn new(data_dir: PathBuf, preferred_port: u16) -> Self {
        let discovery = data_dir.join("connector-gateway.json");
        Self {
            live: Mutex::new(HashMap::new()),
            managed: Mutex::new(ManagedState::default()),
            next_managed_run_id: AtomicU64::new(1),
            status: Mutex::new(GatewayStatus {
                running: false,
                port: 0,
                preferred_port,
                url: String::new(),
                protocol_version: PROTOCOL_VERSION.into(),
                discovery_path: discovery.display().to_string(),
                error: None,
            }),
            ws_stop: Mutex::new(None),
            ws_task: Mutex::new(None),
            ws_sem: Arc::new(Semaphore::new(MAX_WS_CONNECTIONS)),
            shutting_down: AtomicBool::new(false),
            ws_lock: tokio::sync::Mutex::new(()),
            data_dir,
        }
    }

    pub fn status(&self) -> GatewayStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn live_of(&self, connector_id: &str) -> Option<Arc<LiveConnector>> {
        self.live.lock().unwrap().get(connector_id).cloned()
    }

    pub fn live_snapshot(&self) -> HashMap<String, Value> {
        self.live
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.status_json()))
            .collect()
    }

    pub fn register_live(&self, conn: Arc<LiveConnector>) {
        let prev = self.live.lock().unwrap().insert(conn.connector_id.clone(), conn);
        if let Some(old) = prev {
            old.disconnect("Superseded by a newer connection");
        }
    }

    pub fn unregister_live(&self, connector_id: &str, session_id: &str) {
        let mut map = self.live.lock().unwrap();
        if map.get(connector_id).is_some_and(|c| c.session_id == session_id) {
            map.remove(connector_id);
        }
    }

    pub fn kick(&self, connector_id: &str, reason: &str) -> bool {
        if let Some(conn) = self.live.lock().unwrap().remove(connector_id) {
            conn.disconnect(reason);
            true
        } else {
            false
        }
    }

    /// Atomically remove and disconnect a live connector ONLY if its transport is `"stdio"`.
    /// Prevents an exiting managed supervisor from kicking a newly registered standalone WebSocket connector.
    pub fn kick_if_stdio(&self, connector_id: &str, reason: &str) -> bool {
        let removed = {
            let mut map = self.live.lock().unwrap();
            if map.get(connector_id).is_some_and(|c| c.transport == "stdio") {
                map.remove(connector_id)
            } else {
                None
            }
        };
        if let Some(conn) = removed {
            conn.disconnect(reason);
            true
        } else {
            false
        }
    }

    fn stop_ws_inner(&self) -> Option<tokio::task::JoinHandle<()>> {
        if let Some(tx) = self.ws_stop.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        let handle = self.ws_task.lock().unwrap().take();
        let mut st = self.status.lock().unwrap();
        st.running = false;
        handle
    }

    /// Start (or restart) the local loopback WebSocket gateway on `127.0.0.1:<preferred_port>`
    /// (falling back across up to 20 consecutive ports if occupied).
    pub async fn start_ws(&self, engine: Arc<Engine>, preferred_port: u16) -> GatewayStatus {
        let _ws_guard = self.ws_lock.lock().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return self.status();
        }
        if let Some(mut old_task) = self.stop_ws_inner() {
            if tokio::time::timeout(Duration::from_secs(2), &mut old_task)
                .await
                .is_err()
            {
                old_task.abort();
                let _ = old_task.await;
            }
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return self.status();
        }
        let base_port = if preferred_port == 0 { DEFAULT_PORT } else { preferred_port };
        let mut bound: Option<(TcpListener, u16)> = None;
        let mut last_err = String::new();
        for offset in 0..20u16 {
            let p = base_port.saturating_add(offset);
            match TcpListener::bind(("127.0.0.1", p)).await {
                Ok(l) => {
                    let actual = l.local_addr().map(|a| a.port()).unwrap_or(p);
                    bound = Some((l, actual));
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
        }
        let Some((listener, port)) = bound else {
            let mut st = self.status.lock().unwrap();
            st.running = false;
            st.port = 0;
            st.preferred_port = base_port;
            st.url.clear();
            st.error = Some(format!("Failed to bind local YCP gateway near 127.0.0.1:{base_port}: {last_err}"));
            return st.clone();
        };
        if self.shutting_down.load(Ordering::Acquire) {
            drop(listener);
            return self.status();
        }

        let url = format!("ws://127.0.0.1:{port}{GATEWAY_PATH}");
        let discovery_path = self.data_dir.join("connector-gateway.json");
        let _ = std::fs::create_dir_all(&self.data_dir);
        let _ = std::fs::write(
            &discovery_path,
            serde_json::to_string_pretty(&json!({
                "protocolVersion": PROTOCOL_VERSION,
                "url": url,
                "port": port,
                "pid": std::process::id(),
            }))
            .unwrap_or_default(),
        );

        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let conn_sem = self.ws_sem.clone();
        let handle = tokio::spawn(async move {
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let (stream, _peer) = match accepted {
                            Ok(pair) => pair,
                            Err(e) => {
                                eprintln!("[ycp ws] accept error: {e}");
                                tokio::select! {
                                    _ = wait_stop(&mut stop_rx) => break,
                                    _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                                }
                            }
                        };
                        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let eng = engine.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_ws_client(eng, stream).await;
                        });
                    }
                }
            }
        });
        *self.ws_stop.lock().unwrap() = Some(stop_tx);
        *self.ws_task.lock().unwrap() = Some(handle);
        {
            let mut st = self.status.lock().unwrap();
            st.running = true;
            st.port = port;
            st.preferred_port = base_port;
            st.url = url;
            st.discovery_path = discovery_path.display().to_string();
            st.error = None;
        }
        if self.shutting_down.load(Ordering::Acquire) {
            self.stop_ws();
        }
        self.status()
    }

    pub fn stop_ws(&self) {
        let _ = self.stop_ws_inner();
    }

    pub fn is_managed_running(&self, connector_id: &str) -> bool {
        self.managed.lock().unwrap().active.contains_key(connector_id)
    }

    /// Spawn and supervise a managed Stdio connector subprocess (`mode == "managed"`).
    pub fn start_managed(&self, engine: Arc<Engine>, row: ExternalConnectorRow, raw_token: Option<String>) {
        let cid = row.id.clone();
        // Hold `self.managed` across stop-old, eligibility check, spawn, and insert so concurrent
        // restarts/stops cannot clobber handles or drop exiting supervisor tasks.
        let mut st = self.managed.lock().unwrap();
        let prev_active = st.active.remove(&cid).map(|p| {
            let _ = p.stop_tx.send(true);
            (p.run_id, p.task)
        });
        let had_exiting = st.prune_and_has_exiting(&cid);
        if prev_active.is_some()
            || had_exiting
            || self.live_of(&cid).is_some_and(|l| l.transport == "stdio")
        {
            self.kick(&cid, "Managed connector stopped");
        }

        if self.shutting_down.load(Ordering::Acquire) || !row.enabled || row.mode != "managed" || row.command.is_empty() {
            if let Some(old) = prev_active {
                st.exiting.entry(cid).or_default().push(old);
            }
            return;
        }

        let mut prev_tasks = AbortOnDrop(
            st.exiting
                .remove(&cid)
                .unwrap_or_default()
                .into_iter()
                .map(|(_, h)| h)
                .collect(),
        );
        if let Some((_, h)) = prev_active {
            prev_tasks.0.push(h);
        }

        let run_id = self.next_managed_run_id.fetch_add(1, Ordering::Relaxed);
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let cid_task = cid.clone();
        let task = tokio::spawn(async move {
            // Wait for any previous supervisor tasks for this connector to finish cleaning up
            // their child process and live session before spawning a replacement on hot-reload.
            while !prev_tasks.0.is_empty() {
                {
                    let prev = &mut prev_tasks.0[0];
                    if tokio::time::timeout(Duration::from_secs(5), &mut *prev)
                        .await
                        .is_err()
                    {
                        prev.abort();
                        let _ = (&mut *prev).await;
                    }
                }
                prev_tasks.0.remove(0);
            }
            drop(prev_tasks);

            let mut current_token = raw_token;
            let mut backoff_secs = 2u64;

            loop {
                if *stop_rx.borrow() || engine.ycp.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                // Reload connector config, raw token, and gateway URL from SQLite / live gateway
                // on every iteration (including the first after awaiting previous task exit) so
                // deleted, disabled, or mutated connectors are never spawned from stale rows.
                let current_row = match engine.store.external_connector(&cid_task) {
                    Ok(fresh) if fresh.enabled && fresh.mode == "managed" && !fresh.command.is_empty() => fresh,
                    _ => break,
                };
                current_token = engine
                    .store
                    .kv_get("_managed_tokens", &cid_task)
                    .ok()
                    .flatten()
                    .or(current_token);
                let gateway_url = engine.ycp.status().url;
                let config_updated_at = engine
                    .store
                    .kv_get(CONFIG_UPDATED_AT_KV_NS, &cid_task)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| current_row.created_at.to_string());

                let (prog, extra_prefix) = resolve_managed_program(&current_row.command[0]);
                let args = &current_row.command[1..];
                let mut cmd = tokio::process::Command::new(&prog);
                if let Some(p) = extra_prefix {
                    cmd.arg(p);
                }
                cmd.args(args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true)
                    .env("PYTHONUTF8", "1")
                    .env("PYTHONUNBUFFERED", "1")
                    .env("YCP_TRANSPORT", "stdio")
                    .env("YCP_CONNECTOR_ID", &current_row.id)
                    .env("YCP_DATA_DIR", engine.backend.data_dir())
                    .env("YCP_GATEWAY_URL", &gateway_url)
                    .env("YCP_CONFIG_JSON", current_row.config.to_string())
                    .env("YCP_CONFIG_UPDATED_AT", &config_updated_at);
                if let Some(ref tok) = current_token {
                    cmd.env("YCP_TOKEN", tok);
                }
                if !current_row.cwd.trim().is_empty() {
                    cmd.current_dir(&current_row.cwd);
                }
                #[cfg(windows)]
                {
                    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
                }
                let mut child = match spawn_tokio(cmd) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("[ycp managed {}] spawn failed: {e}", current_row.id);
                        tokio::select! {
                            res = stop_rx.changed() => {
                                if res.is_err() || *stop_rx.borrow() {
                                    break;
                                }
                            }
                            _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                        }
                        backoff_secs = (backoff_secs * 2).min(30);
                        continue;
                    }
                };
                let started_at = tokio::time::Instant::now();
                let Some(mut stdin) = child.stdin.take() else {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    break;
                };
                let Some(stdout) = child.stdout.take() else {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    break;
                };
                let stderr_task = child.stderr.take().map(|stderr| {
                    let log_id = current_row.id.clone();
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(stderr);
                        loop {
                            match read_lossy_bounded_line(&mut reader, MAX_STDERR_LINE_BYTES).await {
                                Ok(Some(line)) => eprintln!("[ycp managed {log_id}] {line}"),
                                Ok(None) => break,
                                Err(e) => {
                                    eprintln!("[ycp managed {log_id}] stderr read error: {e}");
                                    break;
                                }
                            }
                        }
                    })
                });

                let (in_tx, in_rx) = mpsc::channel::<String>(256);
                let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
                let stdout_log_id = current_row.id.clone();
                let reader_task = tokio::spawn(async move {
                    let mut reader = BufReader::new(stdout);
                    loop {
                        match read_bounded_line(&mut reader, MAX_STDIO_LINE_BYTES).await {
                            Ok(Some(line)) => {
                                if in_tx.send(line).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                eprintln!("[ycp managed {stdout_log_id}] stdout frame rejected: {e}");
                                break;
                            }
                        }
                    }
                });
                let mut writer_task = tokio::spawn(async move {
                    while let Some(mut line) = out_rx.recv().await {
                        line.push('\n');
                        if stdin.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = stdin.flush().await;
                    }
                });
                let mut sess_task = tokio::spawn(connection::run_session(
                    engine.clone(),
                    "stdio",
                    Some(current_row.id.clone()),
                    in_rx,
                    out_tx,
                ));

                let mut stopped = false;
                tokio::select! {
                    _ = wait_stop(&mut stop_rx) => {
                        stopped = true;
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        reader_task.abort();
                        if let Some(st) = stderr_task {
                            st.abort();
                        }
                        // Signal only a live stdio session to shut down cleanly (never kick a newly connected standalone WS).
                        engine.ycp.kick_if_stdio(&cid_task, "Managed connector stopped");
                        if tokio::time::timeout(Duration::from_secs(2), &mut sess_task)
                            .await
                            .is_err()
                        {
                            sess_task.abort();
                            let _ = sess_task.await;
                            // Ensure no zombie stdio handle remains if sess_task was aborted mid-initialize.
                            if engine.ycp.kick_if_stdio(&cid_task, "Managed connector stopped") {
                                engine.changed();
                            }
                        }
                        if tokio::time::timeout(Duration::from_millis(300), &mut writer_task)
                            .await
                            .is_err()
                        {
                            writer_task.abort();
                        }
                    }
                    _ = child.wait() => {
                        reader_task.abort();
                        if let Some(st) = stderr_task {
                            st.abort();
                        }
                        if tokio::time::timeout(Duration::from_secs(2), &mut sess_task)
                            .await
                            .is_err()
                        {
                            sess_task.abort();
                            let _ = sess_task.await;
                            if engine.ycp.kick_if_stdio(&cid_task, "Managed connector exited") {
                                engine.changed();
                            }
                        }
                        if tokio::time::timeout(Duration::from_millis(300), &mut writer_task)
                            .await
                            .is_err()
                        {
                            writer_task.abort();
                        }
                    }
                    _ = &mut sess_task => {
                        // Session terminated (e.g. heartbeat timeout, auth failure, oversized stdout line)
                        // while child may still be hung: kill child and restart with backoff.
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        reader_task.abort();
                        if let Some(st) = stderr_task {
                            st.abort();
                        }
                        if tokio::time::timeout(Duration::from_millis(300), &mut writer_task)
                            .await
                            .is_err()
                        {
                            writer_task.abort();
                        }
                    }
                }
                if stopped {
                    break;
                }
                if started_at.elapsed() >= Duration::from_secs(30) {
                    backoff_secs = 2;
                }
                // Respect enable flag before restarting
                let still_enabled = engine
                    .store
                    .external_connector(&cid_task)
                    .map(|r| r.enabled && r.mode == "managed" && !r.command.is_empty())
                    .unwrap_or(false);
                if !still_enabled {
                    break;
                }
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
            {
                let mut st = engine.ycp.managed.lock().unwrap();
                if st.active.get(&cid_task).is_some_and(|p| p.run_id == run_id) {
                    st.active.remove(&cid_task);
                }
                if let Some(list) = st.exiting.get_mut(&cid_task) {
                    list.retain(|(id, _)| *id != run_id);
                    if list.is_empty() {
                        st.exiting.remove(&cid_task);
                    }
                }
            }
        });
        st.active.insert(cid, ManagedProc { run_id, stop_tx, task });
    }

    pub fn stop_managed(&self, connector_id: &str) {
        let mut st = self.managed.lock().unwrap();
        let prev_active = st.active.remove(connector_id).map(|proc| {
            let _ = proc.stop_tx.send(true);
            (proc.run_id, proc.task)
        });
        let had_exiting = st.prune_and_has_exiting(connector_id);
        let had_active = prev_active.is_some();
        if let Some(old) = prev_active {
            st.exiting.entry(connector_id.to_string()).or_default().push(old);
        }
        if had_active
            || had_exiting
            || self
                .live_of(connector_id)
                .is_some_and(|l| l.transport == "stdio")
        {
            self.kick(connector_id, "Managed connector stopped");
        }
    }

    pub fn stop_all(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.stop_ws();
        {
            let mut st = self.managed.lock().unwrap();
            let active: Vec<(String, ManagedProc)> = st.active.drain().collect();
            for (id, proc) in active {
                let _ = proc.stop_tx.send(true);
                let list = st.exiting.entry(id.clone()).or_default();
                list.retain(|(_, h)| !h.is_finished());
                list.push((proc.run_id, proc.task));
                self.kick(&id, "Daemon shutting down");
            }
        }
        let live_ids: Vec<String> = self.live.lock().unwrap().keys().cloned().collect();
        for id in live_ids {
            self.kick(&id, "Daemon shutting down");
        }
    }
}

async fn handle_ws_client(engine: Arc<Engine>, stream: tokio::net::TcpStream) {
    let callback = |req: &WsRequest, resp: WsResponse| -> std::result::Result<WsResponse, ErrorResponse> {
        let path = req.uri().path();
        if path != GATEWAY_PATH && path != "/" {
            let mut err = ErrorResponse::new(Some("Not found".into()));
            *err.status_mut() = StatusCode::NOT_FOUND;
            return Err(err);
        }
        // Block cross-site WebSocket hijacking from local web browsers
        if req.headers().contains_key("origin") {
            let mut err = ErrorResponse::new(Some("Browser Origin header is forbidden on local YCP gateway".into()));
            *err.status_mut() = StatusCode::FORBIDDEN;
            return Err(err);
        }
        Ok(resp)
    };

    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(8 * 1024 * 1024))
        .max_frame_size(Some(4 * 1024 * 1024));
    let Ok(Ok(ws)) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::accept_hdr_async_with_config(stream, callback, Some(ws_cfg)),
    )
    .await
    else {
        return;
    };
    let (mut ws_sink, mut ws_stream) = ws.split();
    let (in_tx, in_rx) = mpsc::channel::<String>(256);
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let (pong_tx, mut pong_rx) = mpsc::channel::<Message>(32);

    let mut write_task = tokio::spawn(async move {
        let mut pong_closed = false;
        loop {
            tokio::select! {
                biased;
                pong = pong_rx.recv(), if !pong_closed => match pong {
                    Some(frame) => {
                        if ws_sink.send(frame).await.is_err() {
                            return;
                        }
                    }
                    None => pong_closed = true,
                },
                msg = out_rx.recv() => match msg {
                    Some(txt) => {
                        if ws_sink.send(Message::Text(txt.into())).await.is_err() {
                            return;
                        }
                    }
                    None => break,
                },
            }
        }
        let _ = ws_sink.close().await;
    });

    let read_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_stream.next().await {
            match msg {
                Message::Text(t) => {
                    if in_tx.send(t.to_string()).await.is_err() {
                        break;
                    }
                }
                Message::Ping(p) => {
                    let _ = pong_tx.try_send(Message::Pong(p));
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    connection::run_session(engine, "ws", None, in_rx, out_tx).await;
    read_task.abort();
    // Wait briefly so write_task can flush final disconnect/error frame and WebSocket Close frame.
    if tokio::time::timeout(Duration::from_millis(500), &mut write_task).await.is_err() {
        write_task.abort();
    }
}

/// Read a regular (non-symlink) file up to `max_bytes` bytes using bounded `Read::take`.
fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    if let Ok(fmeta) = file.metadata() {
        if !fmeta.is_file() || fmeta.len() > max_bytes {
            return None;
        }
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes as usize));
    file.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    if (buf.len() as u64) > max_bytes {
        return None;
    }
    Some(buf)
}

/// Discover `manifest.json` connectors under known local extension directories
/// (`<data_dir>/extensions/connectors`, `<cwd>/extensions/connectors`, `<exe_dir>/extensions/connectors`,
/// optional extra path, and daemon-bundled `<data_dir>/bundled-extensions/connectors`).
pub fn discover_local_manifests(data_dir: &Path, extra_dir: Option<&Path>) -> Vec<ConnectorManifest> {
    let mut roots: Vec<PathBuf> = vec![data_dir.join("extensions").join("connectors")];
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.join("extensions").join("connectors"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.join("extensions").join("connectors"));
        }
    }
    if let Some(ed) = extra_dir {
        roots.push(ed.to_path_buf());
    }
    if let Some(bundled_dir) = ensure_bundled_extensions(data_dir) {
        roots.push(bundled_dir);
    }
    discover_manifests_in_roots(roots)
}

pub(crate) fn discover_manifests_in_roots(roots: Vec<PathBuf>) -> Vec<ConnectorManifest> {
    let mut seen = std::collections::HashSet::new();
    let mut out = vec![];
    for root in roots {
        let Ok(rd) = std::fs::read_dir(&root) else { continue };
        for entry in rd.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let dir = entry.path();
            let Ok(dir_meta) = std::fs::symlink_metadata(&dir) else { continue };
            if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                continue;
            }
            let mf = dir.join("manifest.json");
            let Some(raw_bytes) = read_bounded_regular_file(&mf, MAX_MANIFEST_BYTES) else {
                continue;
            };
            let Ok(raw) = String::from_utf8(raw_bytes) else { continue };
            let Ok(mut m) = serde_json::from_str::<ConnectorManifest>(&raw) else { continue };
            if !seen.insert(m.id.clone()) {
                continue;
            }
            m.dir = dir.display().to_string();
            m.icon_data = load_manifest_icon(&dir, &m.icon);
            out.push(m);
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Load a relative `.svg` or `.png` icon bundled inside a connector's extension directory.
/// Rejects absolute paths, parent traversal (`..`), symlinks, and files larger than 64 KiB.
fn load_manifest_icon(dir: &Path, icon_ref: &str) -> Option<String> {
    let trimmed = icon_ref.trim();
    if trimmed.is_empty() || (!trimmed.ends_with(".svg") && !trimmed.ends_with(".png")) {
        return None;
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_)))
    {
        return None;
    }
    let full = dir.join(rel);
    let meta = std::fs::symlink_metadata(&full).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ICON_BYTES {
        return None;
    }
    let canon_dir = std::fs::canonicalize(dir).ok()?;
    let canon_full = std::fs::canonicalize(&full).ok()?;
    if !canon_full.starts_with(&canon_dir) {
        return None;
    }
    let bytes = read_bounded_regular_file(&canon_full, MAX_ICON_BYTES)?;
    if bytes.is_empty() {
        return None;
    }
    let mime = if trimmed.ends_with(".svg") { "image/svg+xml" } else { "image/png" };
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
    Some(format!("data:{mime};base64,{b64}"))
}

/// Generate a fresh YCP v1 connector token (`ycp_v1_<id>.<32hex>`), returning `(raw_token, token_hash, token_prefix)`.
pub fn generate_token(connector_id: &str) -> (String, String, String) {
    let secret = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let raw = format!("ycp_v1_{connector_id}.{secret}");
    let hash = crate::store::hash_token(&raw);
    let prefix = format!("ycp_v1_{connector_id}.{}…", &secret[..6]);
    (raw, hash, prefix)
}

/// Parse a Windows `%LOCALAPPDATA%\Programs\Python\Python<major><minor>` directory name
/// (e.g. `Python39` -> `(3, 9)`, `Python312` -> `(3, 12)`, `Python313-32` -> `(3, 13)`,
/// `Python3.12` -> `(3, 12)`) into `(major, minor)` for numeric descending ordering.
#[cfg(any(windows, test))]
fn parse_windows_python_dir_version(name: &str) -> Option<(u32, u32)> {
    let lower = name.to_ascii_lowercase();
    let rest = lower.strip_prefix("python")?;
    let ver_part = rest.split('-').next().unwrap_or(rest).trim_end_matches('t');
    if let Some((maj, min)) = ver_part.split_once('.') {
        let major = maj.parse::<u32>().ok()?;
        let minor = min.parse::<u32>().ok()?;
        return Some((major, minor));
    }
    if ver_part.len() < 2 || !ver_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let major = ver_part[..1].parse::<u32>().ok()?;
    let minor = ver_part[1..].parse::<u32>().ok()?;
    Some((major, minor))
}

#[cfg(any(windows, test))]
fn sort_windows_python_dirs(dirs: &mut [PathBuf]) {
    dirs.sort_by(|a, b| {
        let name_a = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let name_b = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let ver_a = parse_windows_python_dir_version(name_a);
        let ver_b = parse_windows_python_dir_version(name_b);
        let key_a = (ver_a, !name_a.to_ascii_lowercase().ends_with("-32"), name_a);
        let key_b = (ver_b, !name_b.to_ascii_lowercase().ends_with("-32"), name_b);
        key_b.cmp(&key_a)
    });
}

/// Choose the best macOS Python interpreter from candidate paths, skipping Apple's `/usr/bin/python3`
/// xcrun stub / frozen 3.9 and preferring Python 3.10+ (needed by bundled connectors such as feishu-bot).
#[cfg(any(target_os = "macos", test))]
fn pick_macos_python(
    candidates: &[PathBuf],
    mut probe_version: impl FnMut(&std::path::Path) -> Option<(u32, u32)>,
) -> Option<PathBuf> {
    let mut fallback: Option<PathBuf> = None;
    for cand in candidates {
        if cand == std::path::Path::new("/usr/bin/python3") || cand == std::path::Path::new("/usr/bin/python") {
            continue;
        }
        if let Some((maj, min)) = probe_version(cand) {
            if maj > 3 || (maj == 3 && min >= 10) {
                return Some(cand.clone());
            }
            if fallback.is_none() && maj >= 3 {
                fallback = Some(cand.clone());
            }
        }
    }
    fallback
}

#[cfg(target_os = "macos")]
fn probe_python_version(bin: &std::path::Path) -> Option<(u32, u32)> {
    let out = std::process::Command::new(bin)
        .args(["-c", "import sys; print(f'{sys.version_info[0]}.{sys.version_info[1]}')"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let (a, b) = s.trim().split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Resolve cross-platform runtime aliases for Managed Stdio connectors (notably `python3` on Windows and macOS).
pub(crate) fn resolve_managed_program(prog: &str) -> (String, Option<&'static str>) {
    #[cfg(windows)]
    if prog.eq_ignore_ascii_case("python3") || prog.eq_ignore_ascii_case("python") {
        let is_store_stub = |p: &std::path::Path| {
            p.to_string_lossy().to_ascii_lowercase().contains("\\windowsapps\\")
        };
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                for bin in ["python3.exe", "python.exe"] {
                    let cand = dir.join(bin);
                    if cand.is_file() && !is_store_stub(&cand) {
                        return (cand.display().to_string(), None);
                    }
                }
            }
        }
        if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
            let py_root = PathBuf::from(local_app).join("Programs").join("Python");
            if let Ok(rd) = std::fs::read_dir(py_root) {
                let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                sort_windows_python_dirs(&mut dirs);
                for d in dirs {
                    let cand = d.join("python.exe");
                    if cand.is_file() {
                        return (cand.display().to_string(), None);
                    }
                }
            }
        }
        return ("py".into(), Some("-3"));
    }
    #[cfg(target_os = "macos")]
    if prog.eq_ignore_ascii_case("python3") || prog.eq_ignore_ascii_case("python") {
        let mut cands: Vec<PathBuf> = Vec::new();
        let mut push = |p: PathBuf| {
            if p.is_file() && !cands.contains(&p) {
                cands.push(p);
            }
        };
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                for bin in ["python3", "python3.13", "python3.12", "python3.11", "python3.10"] {
                    push(dir.join(bin));
                }
            }
        }
        for fixed in [
            "/opt/homebrew/bin/python3",
            "/usr/local/bin/python3",
            "/Library/Frameworks/Python.framework/Versions/Current/bin/python3",
        ] {
            push(PathBuf::from(fixed));
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            push(home.join(".pyenv/shims/python3"));
            push(home.join(".local/bin/python3"));
        }
        if let Some(best) = pick_macos_python(&cands, probe_python_version) {
            return (best.display().to_string(), None);
        }
    }
    (prog.to_string(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_macos_python_skips_usr_bin_stub_and_prefers_3_10_plus() {
        let cands = vec![
            PathBuf::from("/usr/bin/python3"),
            PathBuf::from("/usr/local/bin/python3"),
            PathBuf::from("/opt/homebrew/bin/python3"),
        ];
        let picked = pick_macos_python(&cands, |p| match p.to_str()? {
            "/usr/bin/python3" => Some((3, 9)),
            "/usr/local/bin/python3" => Some((3, 9)),
            "/opt/homebrew/bin/python3" => Some((3, 12)),
            _ => None,
        });
        assert_eq!(picked, Some(PathBuf::from("/opt/homebrew/bin/python3")));

        // Falls back to non-/usr/bin 3.9 if no 3.10+ exists, never returning /usr/bin/python3
        let picked_fb = pick_macos_python(&cands, |p| match p.to_str()? {
            "/usr/bin/python3" => Some((3, 12)),
            "/usr/local/bin/python3" => Some((3, 9)),
            _ => None,
        });
        assert_eq!(picked_fb, Some(PathBuf::from("/usr/local/bin/python3")));
    }
    use crate::backend::{BoxFuture, DaemonBackend, HostInfo};
    use crate::store::Store;

    struct DummyBackend {
        dir: PathBuf,
    }

    impl DaemonBackend for DummyBackend {
        fn host_info(&self) -> HostInfo {
            HostInfo::default()
        }
        fn data_dir(&self) -> PathBuf {
            self.dir.clone()
        }
        fn call<'a>(&'a self, _method: &'a str, _params: Value) -> BoxFuture<'a, anyhow::Result<Value>> {
            Box::pin(async { Ok(json!({})) })
        }
        fn emit_bot_event(&self, _event: Value) {}
    }

    #[tokio::test]
    async fn read_lossy_bounded_line_handles_non_utf8_and_oversized_lines() {
        let mut raw = Vec::new();
        // Non-UTF-8 bytes (e.g. GBK/CP936 on Windows) followed by CRLF
        raw.extend_from_slice(b"err: \xc4\xe3\xba\xc3\r\n");
        // Oversized line exceeding 16 bytes
        raw.extend_from_slice(&vec![b'x'; 80]);
        raw.push(b'\n');
        // Subsequent valid line to prove stream remains usable and aligned
        raw.extend_from_slice(b"next-ok\n");

        let mut reader = BufReader::with_capacity(8, &raw[..]);

        let first = read_lossy_bounded_line(&mut reader, 16)
            .await
            .expect("non-UTF-8 must not fail")
            .expect("expected first line");
        assert!(first.starts_with("err: "));
        assert!(first.contains('\u{FFFD}'));
        assert!(!first.contains("[truncated]"));

        let second = read_lossy_bounded_line(&mut reader, 16)
            .await
            .expect("oversized line must not fail")
            .expect("expected second line");
        assert_eq!(second, format!("{} ...[truncated]", "x".repeat(16)));

        let third = read_lossy_bounded_line(&mut reader, 16)
            .await
            .expect("subsequent line must succeed")
            .expect("expected third line");
        assert_eq!(third, "next-ok");

        assert_eq!(read_lossy_bounded_line(&mut reader, 16).await.unwrap(), None);
    }

    #[tokio::test]
    async fn start_managed_skips_deleted_connector_and_preserves_exiting_on_early_return() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = Arc::new(DummyBackend {
            dir: tmp.path().to_path_buf(),
        });
        let store = Store::open_memory().unwrap();
        let engine = Engine::new(backend, store);

        // Connector row is NOT present in SQLite (simulating deletion before spawn):
        // supervisor must break instead of spawning from stale `row`.
        let deleted_row = ExternalConnectorRow {
            id: "ext_deleted".into(),
            name: "Deleted".into(),
            mode: "managed".into(),
            enabled: true,
            token_hash: "h".into(),
            token_prefix: "p".into(),
            command: vec!["nonexistent_binary_should_not_run".into()],
            cwd: String::new(),
            config: json!({}),
            manifest_dir: String::new(),
            created_at: 0,
            updated_at: 0,
        };
        engine.ycp.start_managed(engine.clone(), deleted_row, None);
        for _ in 0..50 {
            if !engine.ycp.is_managed_running("ext_deleted") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !engine.ycp.is_managed_running("ext_deleted"),
            "deleted connector task should exit cleanly without retrying"
        );

        // Early-return path must stop prev_active and preserve pre-existing exiting handles.
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let active_task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let old_exiting_task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        {
            let mut st = engine.ycp.managed.lock().unwrap();
            st.active.insert(
                "ext_swap".into(),
                ManagedProc {
                    run_id: 10,
                    stop_tx,
                    task: active_task,
                },
            );
            st.exiting.insert("ext_swap".into(), vec![(9, old_exiting_task)]);
        }

        let disabled_row = ExternalConnectorRow {
            id: "ext_swap".into(),
            name: "Swap".into(),
            mode: "standalone".into(),
            enabled: true,
            token_hash: "h".into(),
            token_prefix: "p".into(),
            command: vec![],
            cwd: String::new(),
            config: json!({}),
            manifest_dir: String::new(),
            created_at: 0,
            updated_at: 0,
        };
        engine.ycp.start_managed(engine.clone(), disabled_row, None);

        assert!(!engine.ycp.is_managed_running("ext_swap"));
        assert!(*stop_rx.borrow(), "previous active handle must be signaled to stop");
        {
            let mut st = engine.ycp.managed.lock().unwrap();
            let exiting = st.exiting.remove("ext_swap").expect("exiting handles must be preserved");
            let ids: Vec<u64> = exiting.iter().map(|(id, _)| *id).collect();
            assert_eq!(ids, vec![9, 10]);
            for (_, handle) in exiting {
                handle.abort();
            }
        }
    }

    #[test]
    fn discover_manifests_and_icons_enforce_bounds_and_reject_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let ext_root = tmp.path().join("custom_ext");
        std::fs::create_dir_all(&ext_root).unwrap();

        // 1. Valid connector with small SVG icon
        let good_dir = ext_root.join("good-conn");
        std::fs::create_dir_all(&good_dir).unwrap();
        std::fs::write(
            good_dir.join("manifest.json"),
            json!({
                "id": "good-test-conn",
                "name": "Good",
                "icon": "icon.svg",
                "command": ["python3", "main.py"]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(good_dir.join("icon.svg"), "<svg></svg>").unwrap();

        // 2. Oversized manifest (> 256 KiB) must be skipped
        let huge_dir = ext_root.join("huge-conn");
        std::fs::create_dir_all(&huge_dir).unwrap();
        let big_desc = "a".repeat((MAX_MANIFEST_BYTES as usize) + 1024);
        std::fs::write(
            huge_dir.join("manifest.json"),
            json!({
                "id": "huge-test-conn",
                "name": "Huge",
                "description": big_desc,
                "command": ["python3", "main.py"]
            })
            .to_string(),
        )
        .unwrap();

        // 3. Oversized icon (> 64 KiB) must be rejected while manifest still loads
        let big_icon_dir = ext_root.join("big-icon-conn");
        std::fs::create_dir_all(&big_icon_dir).unwrap();
        std::fs::write(
            big_icon_dir.join("manifest.json"),
            json!({
                "id": "big-icon-test-conn",
                "name": "BigIcon",
                "icon": "big.svg",
                "command": ["python3", "main.py"]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(big_icon_dir.join("big.svg"), vec![b'a'; (MAX_ICON_BYTES as usize) + 1]).unwrap();

        // 4. Symlink manifest, symlink extension dir, and symlink icon must all be rejected
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let outside_mf = tmp.path().join("outside_manifest.json");
            std::fs::write(
                &outside_mf,
                json!({
                    "id": "sym-mf-test-conn",
                    "name": "SymMf",
                    "command": ["python3", "main.py"]
                })
                .to_string(),
            )
            .unwrap();
            let sym_mf_dir = ext_root.join("sym-mf");
            std::fs::create_dir_all(&sym_mf_dir).unwrap();
            symlink(&outside_mf, sym_mf_dir.join("manifest.json")).unwrap();

            let outside_dir = tmp.path().join("outside_ext_dir");
            std::fs::create_dir_all(&outside_dir).unwrap();
            std::fs::write(
                outside_dir.join("manifest.json"),
                json!({
                    "id": "sym-dir-test-conn",
                    "name": "SymDir",
                    "command": ["python3", "main.py"]
                })
                .to_string(),
            )
            .unwrap();
            symlink(&outside_dir, ext_root.join("sym-dir")).unwrap();

            let sym_icon_dir = ext_root.join("sym-icon-conn");
            std::fs::create_dir_all(&sym_icon_dir).unwrap();
            std::fs::write(
                sym_icon_dir.join("manifest.json"),
                json!({
                    "id": "sym-icon-test-conn",
                    "name": "SymIcon",
                    "icon": "icon.svg",
                    "command": ["python3", "main.py"]
                })
                .to_string(),
            )
            .unwrap();
            symlink(good_dir.join("icon.svg"), sym_icon_dir.join("icon.svg")).unwrap();
        }

        let found = discover_local_manifests(tmp.path(), Some(&ext_root));
        let good = found
            .iter()
            .find(|m| m.id == "good-test-conn")
            .expect("valid manifest should be discovered");
        assert!(
            good.icon_data
                .as_deref()
                .is_some_and(|s| s.starts_with("data:image/svg+xml;base64,"))
        );

        assert!(
            !found.iter().any(|m| m.id == "huge-test-conn"),
            "oversized manifest must be skipped"
        );

        let big_icon = found
            .iter()
            .find(|m| m.id == "big-icon-test-conn")
            .expect("manifest with oversized icon should still be discovered");
        assert!(big_icon.icon_data.is_none(), "icon larger than 64 KiB must be rejected");

        #[cfg(unix)]
        {
            assert!(!found.iter().any(|m| m.id == "sym-mf-test-conn"));
            assert!(!found.iter().any(|m| m.id == "sym-dir-test-conn"));
            let sym_icon = found
                .iter()
                .find(|m| m.id == "sym-icon-test-conn")
                .expect("manifest with symlink icon should load without icon data");
            assert!(sym_icon.icon_data.is_none(), "symlink icon must be rejected");
        }
    }

    #[test]
    fn windows_python_dir_sorting_orders_numerically_descending() {
        assert_eq!(parse_windows_python_dir_version("Python39"), Some((3, 9)));
        assert_eq!(parse_windows_python_dir_version("Python310"), Some((3, 10)));
        assert_eq!(parse_windows_python_dir_version("Python312"), Some((3, 12)));
        assert_eq!(parse_windows_python_dir_version("Python313-32"), Some((3, 13)));
        assert_eq!(parse_windows_python_dir_version("Python313t"), Some((3, 13)));
        assert_eq!(parse_windows_python_dir_version("Python3.12"), Some((3, 12)));
        assert_eq!(parse_windows_python_dir_version("Launcher"), None);

        let mut dirs: Vec<PathBuf> = [
            "Python39",
            "Python312",
            "Python310",
            "Launcher",
            "Python313-32",
            "Python313",
            "Python38",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        sort_windows_python_dirs(&mut dirs);

        let names: Vec<&str> = dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "Python313",
                "Python313-32",
                "Python312",
                "Python310",
                "Python39",
                "Python38",
                "Launcher",
            ]
        );
    }

    async fn connect_test_session(
        engine: &Arc<Engine>,
        connector_id: &str,
        transport: &'static str,
    ) -> (
        mpsc::Sender<String>,
        mpsc::Receiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        let (raw_token, token_hash, token_prefix) = generate_token(connector_id);
        engine
            .store
            .save_external_connector(&ExternalConnectorRow {
                id: connector_id.into(),
                name: connector_id.into(),
                mode: if transport == "stdio" {
                    "managed".into()
                } else {
                    "standalone".into()
                },
                enabled: true,
                token_hash,
                token_prefix,
                command: vec![],
                cwd: String::new(),
                config: json!({}),
                manifest_dir: String::new(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();
        let (in_tx, in_rx) = mpsc::channel::<String>(16);
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        let sess = tokio::spawn(connection::run_session(
            engine.clone(),
            transport,
            None,
            in_rx,
            out_tx,
        ));
        in_tx
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": PROTOCOL_VERSION,
                        "token": raw_token,
                        "clientInfo": { "name": "test", "version": "1.0.0" },
                        "capabilities": ["outbox"]
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        let init_resp: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(init_resp["id"], 1);
        for _ in 0..50 {
            if engine.ycp.live_of(connector_id).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(engine.ycp.live_of(connector_id).is_some());
        (in_tx, out_rx, sess)
    }

    fn standalone_row(connector_id: &str) -> ExternalConnectorRow {
        ExternalConnectorRow {
            id: connector_id.into(),
            name: connector_id.into(),
            mode: "standalone".into(),
            enabled: true,
            token_hash: "h".into(),
            token_prefix: "p".into(),
            command: vec![],
            cwd: String::new(),
            config: json!({}),
            manifest_dir: String::new(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn discover_local_manifests_skips_hidden_staging_and_backup_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let ext_root = tmp.path().join("ext_hidden_test");
        std::fs::create_dir_all(&ext_root).unwrap();

        let staging_dir = ext_root.join(".dup-conn.install-tmp1");
        std::fs::create_dir_all(&staging_dir).unwrap();
        std::fs::write(
            staging_dir.join("manifest.json"),
            json!({
                "id": "dup-hidden-test-conn",
                "name": "Staging",
                "command": ["python3", "main.py"]
            })
            .to_string(),
        )
        .unwrap();

        let backup_dir = ext_root.join(".dup-conn.bak-tmp2");
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(
            backup_dir.join("manifest.json"),
            json!({
                "id": "dup-hidden-test-conn",
                "name": "Backup",
                "command": ["python3", "main.py"]
            })
            .to_string(),
        )
        .unwrap();

        let hidden_only_dir = ext_root.join(".hidden-only-conn");
        std::fs::create_dir_all(&hidden_only_dir).unwrap();
        std::fs::write(
            hidden_only_dir.join("manifest.json"),
            json!({
                "id": "hidden-only-test-conn",
                "name": "HiddenOnly",
                "command": ["python3", "main.py"]
            })
            .to_string(),
        )
        .unwrap();

        let real_dir = ext_root.join("dup-conn");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::write(
            real_dir.join("manifest.json"),
            json!({
                "id": "dup-hidden-test-conn",
                "name": "Real",
                "command": ["python3", "main.py"]
            })
            .to_string(),
        )
        .unwrap();

        let found = discover_local_manifests(tmp.path(), Some(&ext_root));
        assert!(
            !found.iter().any(|m| m.id == "hidden-only-test-conn"),
            "hidden directories must be ignored during manifest discovery"
        );
        let real = found
            .iter()
            .find(|m| m.id == "dup-hidden-test-conn")
            .expect("real connector manifest should be discovered");
        assert_eq!(real.name, "Real");
        assert_eq!(real.dir, real_dir.display().to_string());
    }

    #[tokio::test]
    async fn stop_managed_and_start_managed_do_not_kick_standalone_ws_connectors() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = Arc::new(DummyBackend {
            dir: tmp.path().to_path_buf(),
        });
        let store = Store::open_memory().unwrap();
        let engine = Engine::new(backend, store);

        // 1. Standalone WS connector stays online across stop_managed and non-managed start_managed,
        //    and preserves the real disconnect reason when explicitly kicked afterward.
        {
            let (_in_tx, mut out_rx, sess) = connect_test_session(&engine, "ws_keep", "ws").await;
            engine.ycp.stop_managed("ws_keep");
            assert!(
                engine.ycp.live_of("ws_keep").is_some(),
                "stop_managed must not disconnect a standalone ws connector"
            );
            engine
                .ycp
                .start_managed(engine.clone(), standalone_row("ws_keep"), None);
            assert!(
                engine.ycp.live_of("ws_keep").is_some(),
                "non-managed start_managed must not disconnect a standalone ws connector"
            );
            assert!(out_rx.try_recv().is_err());

            assert!(engine.ycp.kick("ws_keep", "Connector disabled"));
            let frame: Value = serde_json::from_str(
                &tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(frame["method"], "notifications/disconnect");
            assert_eq!(frame["params"]["reason"], "Connector disabled");
            tokio::time::timeout(Duration::from_secs(2), sess)
                .await
                .unwrap()
                .unwrap();
        }

        // 2. Live stdio connector is kicked by stop_managed even without an active/exiting task entry.
        {
            let (_in_tx, mut out_rx, sess) = connect_test_session(&engine, "stdio_stop", "stdio").await;
            engine.ycp.stop_managed("stdio_stop");
            assert!(engine.ycp.live_of("stdio_stop").is_none());
            let frame: Value = serde_json::from_str(
                &tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(frame["method"], "notifications/disconnect");
            assert_eq!(frame["params"]["reason"], "Managed connector stopped");
            tokio::time::timeout(Duration::from_secs(2), sess)
                .await
                .unwrap()
                .unwrap();
        }

        // 3. Live stdio connector is kicked on the non-managed early-return path of start_managed.
        {
            let (_in_tx, mut out_rx, sess) = connect_test_session(&engine, "stdio_early", "stdio").await;
            engine
                .ycp
                .start_managed(engine.clone(), standalone_row("stdio_early"), None);
            assert!(engine.ycp.live_of("stdio_early").is_none());
            let frame: Value = serde_json::from_str(
                &tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(frame["method"], "notifications/disconnect");
            assert_eq!(frame["params"]["reason"], "Managed connector stopped");
            tokio::time::timeout(Duration::from_secs(2), sess)
                .await
                .unwrap()
                .unwrap();
        }

        // 4. Stopping an active managed task kicks the connector.
        {
            let (_in_tx, mut out_rx, sess) = connect_test_session(&engine, "ws_active", "ws").await;
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
            let active_task = tokio::spawn(async {
                std::future::pending::<()>().await;
            });
            engine.ycp.managed.lock().unwrap().active.insert(
                "ws_active".into(),
                ManagedProc {
                    run_id: 101,
                    stop_tx,
                    task: active_task,
                },
            );
            engine.ycp.stop_managed("ws_active");
            assert!(*stop_rx.borrow());
            assert!(engine.ycp.live_of("ws_active").is_none());
            let frame: Value = serde_json::from_str(
                &tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(frame["method"], "notifications/disconnect");
            assert_eq!(frame["params"]["reason"], "Managed connector stopped");
            tokio::time::timeout(Duration::from_secs(2), sess)
                .await
                .unwrap()
                .unwrap();
            if let Some(exiting) = engine.ycp.managed.lock().unwrap().exiting.remove("ws_active") {
                for (_, h) in exiting {
                    h.abort();
                }
            }
        }

        // 5. Presence of an unfinished exiting managed task also causes stop_managed to kick.
        {
            let (_in_tx, mut out_rx, sess) = connect_test_session(&engine, "ws_exiting", "ws").await;
            let exiting_task = tokio::spawn(async {
                std::future::pending::<()>().await;
            });
            engine
                .ycp
                .managed
                .lock()
                .unwrap()
                .exiting
                .insert("ws_exiting".into(), vec![(102, exiting_task)]);
            engine.ycp.stop_managed("ws_exiting");
            assert!(engine.ycp.live_of("ws_exiting").is_none());
            let frame: Value = serde_json::from_str(
                &tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(frame["method"], "notifications/disconnect");
            assert_eq!(frame["params"]["reason"], "Managed connector stopped");
            tokio::time::timeout(Duration::from_secs(2), sess)
                .await
                .unwrap()
                .unwrap();
            let exiting = engine.ycp.managed.lock().unwrap().exiting.remove("ws_exiting");
            if let Some(exiting) = exiting {
                for (_, h) in exiting {
                    h.abort();
                }
            }
        }
    }

    #[tokio::test]
    async fn start_managed_abort_cascades_to_previous_supervisor_handles() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = Arc::new(DummyBackend {
            dir: tmp.path().to_path_buf(),
        });
        let store = Store::open_memory().unwrap();
        let engine = Engine::new(backend, store);

        let (tx1, mut rx1) = tokio::sync::oneshot::channel::<()>();
        let h1 = tokio::spawn(async move {
            let _guard = tx1;
            std::future::pending::<()>().await;
        });
        let (tx2, mut rx2) = tokio::sync::oneshot::channel::<()>();
        let h2 = tokio::spawn(async move {
            let _guard = tx2;
            std::future::pending::<()>().await;
        });
        let (stop_tx, _stop_rx) = tokio::sync::watch::channel(false);
        {
            let mut st = engine.ycp.managed.lock().unwrap();
            st.exiting.insert("ext_cascade".into(), vec![(1, h1)]);
            st.active.insert(
                "ext_cascade".into(),
                ManagedProc {
                    run_id: 2,
                    stop_tx,
                    task: h2,
                },
            );
        }

        let managed_row = ExternalConnectorRow {
            id: "ext_cascade".into(),
            name: "Cascade".into(),
            mode: "managed".into(),
            enabled: true,
            token_hash: "h".into(),
            token_prefix: "p".into(),
            command: vec!["nonexistent_binary_should_not_run".into()],
            cwd: String::new(),
            config: json!({}),
            manifest_dir: String::new(),
            created_at: 0,
            updated_at: 0,
        };
        engine.ycp.start_managed(engine.clone(), managed_row, None);

        // Give the replacement supervisor task time to park awaiting h1 inside prev_tasks.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(matches!(
            rx1.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            rx2.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        // Aborting the intermediate supervisor must cascade-abort both h1 (in-flight) and h2 (queued).
        let replacement = engine
            .ycp
            .managed
            .lock()
            .unwrap()
            .active
            .remove("ext_cascade")
            .expect("replacement supervisor task should be registered");
        replacement.task.abort();
        let _ = replacement.task.await;

        assert!(
            tokio::time::timeout(Duration::from_secs(1), rx1)
                .await
                .expect("in-flight prior task must be cascade-aborted")
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), rx2)
                .await
                .expect("queued prior task must be cascade-aborted")
                .is_err()
        );
    }

    #[tokio::test]
    async fn kick_if_stdio_only_disconnects_stdio_and_spares_ws() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = Arc::new(DummyBackend { dir: tmp.path().to_path_buf() });
        let store = crate::store::Store::open_memory().unwrap();
        let engine = Engine::new(backend, store);

        let (_in_ws, mut out_ws, sess_ws) = connect_test_session(&engine, "conn_ws", "ws").await;
        assert!(!engine.ycp.kick_if_stdio("conn_ws", "Managed connector stopped"));
        assert!(engine.ycp.live_of("conn_ws").is_some());
        assert!(out_ws.try_recv().is_err());
        engine.ycp.kick("conn_ws", "test done");
        let _ = tokio::time::timeout(Duration::from_secs(2), sess_ws).await;

        let (_in_io, mut out_io, sess_io) = connect_test_session(&engine, "conn_io", "stdio").await;
        assert!(engine.ycp.kick_if_stdio("conn_io", "Managed connector stopped"));
        assert!(engine.ycp.live_of("conn_io").is_none());
        let frame: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), out_io.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(frame["method"], "notifications/disconnect");
        let _ = tokio::time::timeout(Duration::from_secs(2), sess_io).await;
    }
}
