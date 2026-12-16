//! IPC bridge between the main UI process and the background `ClientHub` process.
//!
//! Uses newline-delimited JSON over an async stream (Unix domain sockets on Android,
//! in-memory `DuplexStream` in cross-platform tests):
//! - Request:  `{"id":1,"cmd":"hosts.list","args":{}}`
//! - Preview:  `{"id":2,"cmd":"__preview","args":{"path":"<token>/..."}}`
//! - Response: `{"id":1,"result":...}` or `{"id":1,"error":"...","errorCode":-32001}`
//! - Event:    `{"event":{...}}`

use crate::{error_code, error_detail, ClientHub, Sink};
use anyhow::{anyhow, Result};
use base64::Engine;
use yi_proto::AppError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};

const CALL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const RPC_WAIT_TIMEOUT: Duration = Duration::from_secs(130);

#[derive(Serialize, Deserialize)]
struct WireReq {
    id: u64,
    cmd: String,
    #[serde(default)]
    args: Value,
}

#[derive(Serialize, Deserialize)]
struct WireResp {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(rename = "errorCode", skip_serializing_if = "Option::is_none")]
    error_code: Option<i32>,
    #[serde(rename = "errorDetail", skip_serializing_if = "Option::is_none")]
    error_detail: Option<yi_proto::ErrorDetail>,
}

async fn wait_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow_and_update() {
            return;
        }
    }
    std::future::pending::<()>().await
}

struct UiCountGuard {
    count: Arc<AtomicUsize>,
    on_count: Arc<dyn Fn(usize) + Send + Sync>,
}

impl UiCountGuard {
    fn enter(count: Arc<AtomicUsize>, on_count: Arc<dyn Fn(usize) + Send + Sync>) -> Self {
        let next = count.fetch_add(1, Ordering::SeqCst) + 1;
        on_count(next);
        Self { count, on_count }
    }
}

impl Drop for UiCountGuard {
    fn drop(&mut self) {
        let prev = self.count.fetch_sub(1, Ordering::SeqCst);
        (self.on_count)(prev.saturating_sub(1));
    }
}

struct ServeCleanup {
    dead_tx: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for ServeCleanup {
    fn drop(&mut self) {
        let _ = self.dead_tx.send(true);
        for h in &self.tasks {
            h.abort();
        }
    }
}

/// Serve one UI client connection over an arbitrary async byte stream.
pub async fn serve_stream<R, W>(
    r: R,
    mut w: W,
    hub: Arc<ClientHub>,
    mut events: broadcast::Receiver<Value>,
    ui_count: Arc<AtomicUsize>,
    on_ui_count: Arc<dyn Fn(usize) + Send + Sync>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let _guard = UiCountGuard::enter(ui_count, on_ui_count);
    let (resp_tx, mut resp_rx) = mpsc::channel::<String>(256);
    let (ev_tx, mut ev_rx) = mpsc::channel::<String>(512);
    let (dead_tx, mut dead_rx) = watch::channel(false);
    let resync_needed = Arc::new(AtomicBool::new(false));
    let resync_notify = Arc::new(Notify::new());

    let dead_tx_w = dead_tx.clone();
    let mut dead_rx_w = dead_rx.clone();
    let resync_needed_w = resync_needed.clone();
    let resync_notify_w = resync_notify.clone();
    let writer = tokio::spawn(async move {
        let mut resp_open = true;
        let mut ev_open = true;
        loop {
            if *dead_rx_w.borrow() {
                break;
            }
            if ev_open && resync_needed_w.swap(false, Ordering::AcqRel) {
                while ev_rx.try_recv().is_ok() {}
                let mut line = json!({ "event": { "type": "transport", "status": "open" } }).to_string();
                line.push('\n');
                if w.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if resp_rx.is_empty() && ev_rx.is_empty() && w.flush().await.is_err() {
                    break;
                }
                continue;
            }
            if !resp_open && !ev_open {
                break;
            }
            let mut line = tokio::select! {
                biased;
                _ = wait_true(&mut dead_rx_w) => break,
                _ = resync_notify_w.notified(), if ev_open => continue,
                r = resp_rx.recv(), if resp_open => match r {
                    Some(l) => l,
                    None => {
                        resp_open = false;
                        continue;
                    }
                },
                e = ev_rx.recv(), if ev_open => match e {
                    Some(l) => l,
                    None => {
                        ev_open = false;
                        continue;
                    }
                },
            };
            line.push('\n');
            if w.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if resp_rx.is_empty() && ev_rx.is_empty() && w.flush().await.is_err() {
                break;
            }
        }
        let _ = dead_tx_w.send(true);
    });

    let mut dead_rx_f = dead_rx.clone();
    let ev_tx_f = ev_tx.clone();
    let resync_needed_f = resync_needed;
    let resync_notify_f = resync_notify;
    let fwd = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = wait_true(&mut dead_rx_f) => break,
                res = events.recv() => match res {
                    Ok(ev) => {
                        let line = json!({ "event": ev }).to_string();
                        if ev_tx_f.try_send(line).is_err() {
                            // Slow UI client: wake writer to send a synthetic transport:open once caught up.
                            resync_needed_f.store(true, Ordering::Release);
                            resync_notify_f.notify_one();
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        resync_needed_f.store(true, Ordering::Release);
                        resync_notify_f.notify_one();
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });

    let mut cleanup = ServeCleanup {
        dead_tx: dead_tx.clone(),
        tasks: vec![fwd, writer],
    };

    let mut lines = BufReader::new(r).lines();
    loop {
        let line = tokio::select! {
            biased;
            _ = wait_true(&mut dead_rx) => break,
            res = lines.next_line() => match res {
                Ok(Some(l)) => l,
                _ => break,
            },
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: WireReq = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let hub = hub.clone();
        let tx = resp_tx.clone();
        tokio::spawn(async move {
            let resp = if req.cmd == "__preview" {
                let path = req.args["path"].as_str().unwrap_or("");
                let range = req.args["range"].as_str();
                let head = req.args["head"].as_bool() == Some(true);
                match hub.serve_preview_range(path, range, head).await {
                    Ok(pr) => WireResp {
                        id: req.id,
                        result: Some(json!({
                            "status": pr.status,
                            "data": base64::engine::general_purpose::STANDARD.encode(&pr.body),
                            "mime": pr.content_type,
                            "contentLength": pr.content_length,
                            "acceptRanges": pr.accept_ranges,
                            "contentRange": pr.content_range,
                            "csp": pr.csp,
                        })),
                        error: None,
                        error_code: None,
                        error_detail: None,
                    },
                    Err(e) => WireResp {
                        id: req.id,
                        result: None,
                        error: Some(format!("{e:#}")),
                        error_code: error_code(&e),
                        error_detail: error_detail(&e),
                    },
                }
            } else {
                match hub.call(&req.cmd, req.args).await {
                    Ok(v) => WireResp {
                        id: req.id,
                        result: Some(v),
                        error: None,
                        error_code: None,
                        error_detail: None,
                    },
                    Err(e) => WireResp {
                        id: req.id,
                        result: None,
                        error: Some(format!("{e:#}")),
                        error_code: error_code(&e),
                        error_detail: error_detail(&e),
                    },
                }
            };
            if let Ok(raw) = serde_json::to_string(&resp) {
                let _ = tx.send(raw).await;
            }
        });
    }

    drop(_guard);
    let _ = dead_tx.send(true);
    let writer = cleanup.tasks.pop();
    if let Some(fwd) = cleanup.tasks.pop() {
        fwd.abort();
    }
    drop(resp_tx);
    drop(ev_tx);
    if let Some(writer) = writer {
        let _ = writer.await;
    }
}

type BoxStream = Pin<Box<dyn AsyncReadWrite + Send>>;

pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> AsyncReadWrite for T {}

pub type StreamConnector =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<BoxStream>> + Send>> + Send + Sync>;

#[derive(Default)]
struct PendingState {
    closed: bool,
    map: HashMap<u64, oneshot::Sender<Result<Value>>>,
}

type PendingMap = Arc<Mutex<PendingState>>;

fn ipc_disconnected_err() -> anyhow::Error {
    AppError::disconnected("ipc.disconnected", "Background connection closed").into()
}

fn ipc_proxy_stopped_err() -> anyhow::Error {
    AppError::disconnected("ipc.proxyStopped", "Background proxy stopped").into()
}

fn fail_all_pending(pending: &PendingMap, make_err: impl Fn() -> anyhow::Error) {
    let drained: Vec<oneshot::Sender<Result<Value>>> = {
        let mut g = pending.lock().unwrap();
        g.closed = true;
        g.map.drain().map(|(_, tx)| tx).collect()
    };
    for tx in drained {
        let _ = tx.send(Err(make_err()));
    }
}

struct ActiveConn {
    tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
}

impl ActiveConn {
    fn send_request(&self, id: u64, raw: String) -> Result<oneshot::Receiver<Result<Value>>> {
        let (tx, rx) = oneshot::channel();
        {
            let mut g = self.pending.lock().unwrap();
            if g.closed {
                return Err(ipc_disconnected_err());
            }
            g.map.insert(id, tx);
        }
        if self.tx.send(raw).is_err() {
            self.pending.lock().unwrap().map.remove(&id);
            return Err(ipc_disconnected_err());
        }
        Ok(rx)
    }
}

/// Client-side proxy used by the UI process to forward `ClientHub` calls and previews to `:background`.
pub struct HubProxy {
    conn: Mutex<Option<Arc<ActiveConn>>>,
    ready: Notify,
    next_id: AtomicU64,
    stop: watch::Sender<bool>,
}

impl HubProxy {
    /// Start a reconnecting proxy over a custom stream connector (Unix socket in production, duplex in tests).
    pub fn new_with_connector(connect: StreamConnector, sink: Sink) -> Arc<Self> {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let proxy = Arc::new(Self {
            conn: Mutex::new(None),
            ready: Notify::new(),
            next_id: AtomicU64::new(1),
            stop: stop_tx,
        });
        let me = proxy.clone();
        tokio::spawn(async move {
            let mut backoff_ms = 50u64;
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                match connect().await {
                    Ok(stream) => {
                        backoff_ms = 50;
                        let (r, mut w) = tokio::io::split(stream);
                        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                        let pending: PendingMap = Arc::new(Mutex::new(PendingState::default()));
                        let (dead_tx, mut dead_rx) = watch::channel(false);
                        let active = Arc::new(ActiveConn {
                            tx,
                            pending: pending.clone(),
                        });
                        *me.conn.lock().unwrap() = Some(active.clone());
                        me.ready.notify_waiters();
                        sink(json!({ "type": "transport", "status": "open" }));

                        let p_w = pending.clone();
                        let dead_tx_w = dead_tx.clone();
                        let mut stop_w = stop_rx.clone();
                        let writer = tokio::spawn(async move {
                            loop {
                                let mut line = tokio::select! {
                                    biased;
                                    _ = wait_true(&mut stop_w) => break,
                                    m = rx.recv() => match m {
                                        Some(l) => l,
                                        None => break,
                                    },
                                };
                                line.push('\n');
                                if w.write_all(line.as_bytes()).await.is_err() {
                                    break;
                                }
                                if rx.is_empty() && w.flush().await.is_err() {
                                    break;
                                }
                            }
                            let _ = dead_tx_w.send(true);
                            fail_all_pending(&p_w, ipc_disconnected_err);
                        });

                        let mut lines = BufReader::new(r).lines();
                        loop {
                            let line = tokio::select! {
                                biased;
                                _ = wait_true(&mut stop_rx) => break,
                                _ = wait_true(&mut dead_rx) => break,
                                res = lines.next_line() => match res {
                                    Ok(Some(l)) => l,
                                    _ => break,
                                },
                            };
                            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            if let Some(ev) = v.get("event") {
                                sink(ev.clone());
                                continue;
                            }
                            if let Ok(resp) = serde_json::from_value::<WireResp>(v) {
                                if let Some(tx) = pending.lock().unwrap().map.remove(&resp.id) {
                                    let res = match resp.error {
                                        Some(msg) => {
                                            if resp.error_code.is_some() || resp.error_detail.is_some() {
                                                let mut app = yi_proto::AppError::new(
                                                    resp.error_code.unwrap_or(yi_proto::error_codes::INTERNAL),
                                                    msg,
                                                );
                                                if let Some(d) = resp.error_detail {
                                                    app = app.with_detail(d);
                                                }
                                                Err(app.into())
                                            } else {
                                                Err(anyhow!(msg))
                                            }
                                        }
                                        None => Ok(resp.result.unwrap_or(Value::Null)),
                                    };
                                    let _ = tx.send(res);
                                }
                            }
                        }

                        {
                            let mut cur = me.conn.lock().unwrap();
                            if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &active)) {
                                *cur = None;
                            }
                        }
                        let _ = dead_tx.send(true);
                        writer.abort();
                        fail_all_pending(&pending, ipc_disconnected_err);
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    Err(_) => {
                        if *stop_rx.borrow() {
                            break;
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                            _ = wait_true(&mut stop_rx) => break,
                        }
                        backoff_ms = match backoff_ms {
                            50 => 100,
                            100 => 200,
                            200 => 500,
                            _ => 1000,
                        };
                    }
                }
            }
        });
        proxy
    }

    async fn wait_conn(&self) -> Result<Arc<ActiveConn>> {
        let deadline = tokio::time::Instant::now() + CALL_WAIT_TIMEOUT;
        loop {
            let notified = self.ready.notified();
            if let Some(c) = self.conn.lock().unwrap().clone() {
                return Ok(c);
            }
            if *self.stop.borrow() {
                return Err(ipc_proxy_stopped_err());
            }
            tokio::select! {
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(AppError::timeout(
                        "ipc.connectTimeout",
                        "Timed out connecting to background service",
                    )
                    .into());
                }
            }
        }
    }

    pub async fn call(&self, cmd: &str, args: Value) -> Result<Value> {
        let conn = self.wait_conn().await?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = WireReq {
            id,
            cmd: cmd.to_string(),
            args,
        };
        let raw = serde_json::to_string(&req)?;
        let rx = conn.send_request(id, raw)?;
        match tokio::time::timeout(RPC_WAIT_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(ipc_disconnected_err()),
            Err(_) => {
                conn.pending.lock().unwrap().map.remove(&id);
                Err(AppError::timeout(
                    "ipc.requestTimeout",
                    format!("Background request timed out: {cmd}"),
                )
                .param("cmd", cmd)
                .into())
            }
        }
    }

    pub async fn serve_preview(&self, url_path: &str) -> Result<(Vec<u8>, String)> {
        let r = self.serve_preview_range(url_path, None, false).await?;
        Ok((r.body, r.content_type))
    }

    pub async fn serve_preview_range(
        &self,
        url_path: &str,
        range: Option<&str>,
        head_only: bool,
    ) -> Result<crate::preview::PreviewResponse> {
        let r = self
            .call(
                "__preview",
                json!({ "path": url_path, "range": range, "head": head_only }),
            )
            .await?;
        let b64 = r["data"].as_str().ok_or_else(|| {
            AppError::i18n("ipc.previewReadFailed", "Failed to read preview data")
        })?;
        let mime = r["mime"].as_str().unwrap_or("application/octet-stream").to_string();
        let body = base64::engine::general_purpose::STANDARD.decode(b64)?;
        let status = r["status"].as_u64().unwrap_or(200) as u16;
        let content_length = r["contentLength"].as_u64().unwrap_or(body.len() as u64);
        let accept_ranges = r["acceptRanges"].as_bool().unwrap_or(false);
        let content_range = r["contentRange"].as_str().map(str::to_string);
        let csp = r["csp"].as_str().map(str::to_string);
        Ok(crate::preview::PreviewResponse {
            status,
            content_type: mime,
            body,
            content_length,
            accept_ranges,
            content_range,
            csp,
        })
    }

    pub fn close(&self) {
        let _ = self.stop.send(true);
        self.ready.notify_waiters();
        if let Some(c) = self.conn.lock().unwrap().take() {
            fail_all_pending(&c.pending, ipc_proxy_stopped_err);
        }
    }
}

impl Drop for HubProxy {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(unix)]
pub struct UnixServerHandle {
    stop: watch::Sender<bool>,
    socket_path: std::path::PathBuf,
}

#[cfg(unix)]
impl UnixServerHandle {
    pub fn stop(&self) {
        let _ = self.stop.send(true);
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(unix)]
impl Drop for UnixServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start a UID-restricted Unix domain socket server exposing `hub` to the UI process.
#[cfg(unix)]
pub fn start_unix_server(
    socket_path: std::path::PathBuf,
    hub: Arc<ClientHub>,
    events: broadcast::Sender<Value>,
    on_ui_count: Arc<dyn Fn(usize) + Send + Sync>,
) -> Result<UnixServerHandle> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(&socket_path)?;
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let ui_count = Arc::new(AtomicUsize::new(0));
    let my_uid = unsafe { libc::geteuid() } as u32;
    let path_c = socket_path.clone();

    tokio::spawn(async move {
        loop {
            let stream = tokio::select! {
                biased;
                _ = wait_true(&mut stop_rx) => break,
                res = listener.accept() => match res {
                    Ok((s, _)) => s,
                    Err(_) => break,
                },
            };
            let Ok(cred) = stream.peer_cred() else {
                continue;
            };
            if cred.uid() != my_uid {
                continue;
            }
            let (r, w) = tokio::io::split(stream);
            let h = hub.clone();
            let ev = events.subscribe();
            let uc = ui_count.clone();
            let on_uc = on_ui_count.clone();
            tokio::spawn(serve_stream(r, w, h, ev, uc, on_uc));
        }
        let _ = std::fs::remove_file(&path_c);
    });

    Ok(UnixServerHandle {
        stop: stop_tx,
        socket_path,
    })
}

/// Connect to the background `ClientHub` Unix domain socket with fast reconnect.
#[cfg(unix)]
pub fn connect_unix_proxy(socket_path: std::path::PathBuf, sink: Sink) -> Arc<HubProxy> {
    let connector: StreamConnector = Arc::new(move || {
        let path = socket_path.clone();
        Box::pin(async move {
            let stream = tokio::net::UnixStream::connect(&path).await?;
            Ok(Box::pin(stream) as BoxStream)
        })
    });
    HubProxy::new_with_connector(connector, sink)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_hub_with_bus() -> (tempfile::TempDir, Arc<ClientHub>, broadcast::Sender<Value>) {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _) = broadcast::channel::<Value>(256);
        let tx2 = tx.clone();
        let hub = ClientHub::new(
            dir.path().to_path_buf(),
            None,
            false,
            Arc::new(move |v| {
                let _ = tx2.send(v);
            }),
        );
        (dir, hub, tx)
    }

    #[tokio::test]
    async fn proxy_handles_concurrent_calls_errors_events_preview_and_ui_disconnect() {
        let (_dir, hub, bus) = test_hub_with_bus();
        let hub_srv = hub.clone();
        let ui_count = Arc::new(AtomicUsize::new(0));
        let zero_hit = Arc::new(AtomicBool::new(false));
        let seen_counts = Arc::new(Mutex::new(Vec::<usize>::new()));

        let server_slot: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(None));
        let (drop_srv_tx, drop_srv_rx) = watch::channel(false);

        let connector: StreamConnector = {
            let hub_srv = hub_srv.clone();
            let bus = bus.clone();
            let ui_count = ui_count.clone();
            let zero_hit = zero_hit.clone();
            let seen_counts = seen_counts.clone();
            let server_slot = server_slot.clone();
            let drop_srv_rx = drop_srv_rx.clone();
            Arc::new(move || {
                let hub_srv = hub_srv.clone();
                let bus = bus.clone();
                let ui_count = ui_count.clone();
                let zero_hit = zero_hit.clone();
                let seen_counts = seen_counts.clone();
                let server_slot = server_slot.clone();
                let mut drop_rx = drop_srv_rx.clone();
                Box::pin(async move {
                    if *drop_rx.borrow_and_update() {
                        return Err(anyhow!("server down"));
                    }
                    let (client, server) = tokio::io::duplex(64 * 1024);
                    let (r, w) = tokio::io::split(server);
                    let ev = bus.subscribe();
                    let h = hub_srv.clone();
                    let uc = ui_count.clone();
                    let on_uc = Arc::new(move |n: usize| {
                        seen_counts.lock().unwrap().push(n);
                        if n == 0 {
                            zero_hit.store(true, Ordering::SeqCst);
                            h.set_lifecycle(false, None);
                        }
                    });
                    let handle = tokio::spawn(async move {
                        let srv = serve_stream(r, w, hub_srv, ev, uc, on_uc);
                        tokio::select! {
                            _ = srv => {}
                            _ = wait_true(&mut drop_rx) => {}
                        }
                    });
                    *server_slot.lock().unwrap() = Some(handle);
                    Ok(Box::pin(client) as BoxStream)
                })
            })
        };

        let sink_events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink_c = sink_events.clone();
        let proxy = HubProxy::new_with_connector(
            connector,
            Arc::new(move |v| sink_c.lock().unwrap().push(v)),
        );

        // Concurrent calls + structured error preservation
        let (r1, r2, r_err) = tokio::join!(
            proxy.call("hosts.list", json!({})),
            proxy.call("client.getSettings", json!({})),
            proxy.call("no.such.cmd", json!({}))
        );
        assert!(r1.unwrap()["hosts"].is_array());
        assert!(r2.unwrap()["settings"].is_object());
        let err = r_err.unwrap_err();
        assert_eq!(error_code(&err), Some(yi_proto::error_codes::METHOD_NOT_FOUND));

        // Preview bridge error & roundtrip
        let prev_err = proxy.serve_preview("bad/token").await.unwrap_err();
        assert!(!prev_err.to_string().is_empty());

        // Event forwarding from ClientHub sink
        let _ = bus.send(json!({ "type": "custom.test", "ok": 42 }));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(sink_events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "custom.test" && e["ok"] == 42));

        // Dropping proxy drops UI client count to 0 -> invokes on_ui_count(0) -> background lifecycle
        proxy.close();
        drop(proxy);
        let _ = drop_srv_tx.send(true);
        if let Some(h) = server_slot.lock().unwrap().take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
        assert!(zero_hit.load(Ordering::SeqCst), "counts={:?}", *seen_counts.lock().unwrap());
    }

    #[tokio::test]
    async fn proxy_reconnects_automatically_when_server_restarts() {
        let (_dir, hub, bus) = test_hub_with_bus();
        let ui_count = Arc::new(AtomicUsize::new(0));
        let (kill_tx, kill_rx) = watch::channel(false);
        let attempts = Arc::new(AtomicUsize::new(0));

        let connector: StreamConnector = {
            let hub = hub.clone();
            let bus = bus.clone();
            let ui_count = ui_count.clone();
            let attempts = attempts.clone();
            let kill_rx = kill_rx.clone();
            Arc::new(move || {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                let hub = hub.clone();
                let bus = bus.clone();
                let ui_count = ui_count.clone();
                let mut krx = kill_rx.clone();
                Box::pin(async move {
                    if n == 1 {
                        return Err(anyhow!("restarting"));
                    }
                    let (client, server) = tokio::io::duplex(32 * 1024);
                    let (r, w) = tokio::io::split(server);
                    let ev = bus.subscribe();
                    tokio::spawn(async move {
                        if n == 0 {
                            tokio::select! {
                                _ = serve_stream(r, w, hub, ev, ui_count, Arc::new(|_| {})) => {}
                                _ = wait_true(&mut krx) => {}
                            }
                        } else {
                            serve_stream(r, w, hub, ev, ui_count, Arc::new(|_| {})).await;
                        }
                    });
                    Ok(Box::pin(client) as BoxStream)
                })
            })
        };

        let sink_events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink_c = sink_events.clone();
        let proxy = HubProxy::new_with_connector(
            connector,
            Arc::new(move |v| sink_c.lock().unwrap().push(v)),
        );

        assert!(proxy.call("hosts.list", json!({})).await.is_ok());

        // Kill first connection; second attempt transiently fails, third succeeds
        let _ = kill_tx.send(true);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(proxy.call("hosts.list", json!({})).await.is_ok());
        assert!(attempts.load(Ordering::SeqCst) >= 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_bridge_roundtrip() {
        let (dir, hub, bus) = test_hub_with_bus();
        let sock = dir.path().join("bg-hub.sock");
        let zero_hit = Arc::new(AtomicBool::new(false));
        let zh = zero_hit.clone();
        let handle = start_unix_server(
            sock.clone(),
            hub.clone(),
            bus.clone(),
            Arc::new(move |n| {
                if n == 0 {
                    zh.store(true, Ordering::SeqCst);
                }
            }),
        )
        .unwrap();

        let sink_events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink_c = sink_events.clone();
        let proxy = connect_unix_proxy(sock.clone(), Arc::new(move |v| sink_c.lock().unwrap().push(v)));
        let res = proxy.call("hosts.list", json!({})).await.unwrap();
        assert!(res["hosts"].is_array());
        proxy.close();
        drop(proxy);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(zero_hit.load(Ordering::SeqCst));
        handle.stop();
        assert!(!sock.exists());
    }

    #[tokio::test]
    async fn serve_stream_releases_ui_count_immediately_on_disconnect_despite_inflight_call() {
        let (_dir, hub, bus) = test_hub_with_bus();
        let entered = Arc::new(Notify::new());
        let entered_c = entered.clone();
        hub.set_test_cmd_hook(Arc::new(move |cmd, _args| {
            let entered = entered_c.clone();
            let is_slow = cmd == "slow.op";
            Box::pin(async move {
                if is_slow {
                    entered.notify_one();
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok(Value::Null)
                } else {
                    Err(yi_proto::AppError::method_not_found("unknown").into())
                }
            })
        }));

        let (mut client, server) = tokio::io::duplex(8192);
        let (sr, sw) = tokio::io::split(server);
        let ui_count = Arc::new(AtomicUsize::new(0));
        let (zero_tx, zero_rx) = oneshot::channel::<()>();
        let zero_slot = Mutex::new(Some(zero_tx));
        let srv = tokio::spawn(serve_stream(
            sr,
            sw,
            hub,
            bus.subscribe(),
            ui_count,
            Arc::new(move |n| {
                if n == 0 {
                    if let Some(tx) = zero_slot.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }
            }),
        ));

        client
            .write_all(b"{\"id\":1,\"cmd\":\"slow.op\",\"args\":{}}\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .unwrap();

        // Drop UI socket while slow.op still holds resp_tx: _guard must release immediately (not wait 5s)
        drop(client);
        tokio::time::timeout(Duration::from_millis(300), zero_rx)
            .await
            .expect("ui_count must hit 0 immediately on disconnect")
            .unwrap();
        tokio::time::timeout(Duration::from_millis(300), srv)
            .await
            .expect("serve_stream should exit immediately on disconnect")
            .unwrap();
    }

    #[tokio::test]
    async fn serve_stream_emits_transport_open_when_event_queue_overflows() {
        let (_dir, hub, bus) = test_hub_with_bus();
        let (client, server) = tokio::io::duplex(8192);
        let (sr, sw) = tokio::io::split(server);
        let ui_count = Arc::new(AtomicUsize::new(0));
        let srv = tokio::spawn(serve_stream(
            sr,
            sw,
            hub,
            bus.subscribe(),
            ui_count,
            Arc::new(|_| {}),
        ));

        // Let fwd subscribe before bursting > 512 events without reading from client
        tokio::time::sleep(Duration::from_millis(20)).await;
        for i in 0..700u32 {
            let _ = bus.send(json!({ "type": "burst", "i": i }));
        }
        tokio::time::sleep(Duration::from_millis(40)).await;

        let (cr, _cw) = tokio::io::split(client);
        let mut lines = BufReader::new(cr).lines();
        let got = tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(Some(l)) = lines.next_line().await {
                if let Ok(v) = serde_json::from_str::<Value>(&l) {
                    if v["event"]["type"] == "transport" && v["event"]["status"] == "open" {
                        return true;
                    }
                }
            }
            false
        })
        .await
        .expect("must emit synthetic transport:open recovery event");
        assert!(got);
        srv.abort();
    }

    #[test]
    fn active_conn_rejects_call_immediately_after_fail_all_pending() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let active = ActiveConn {
            tx,
            pending: Arc::new(Mutex::new(PendingState::default())),
        };
        fail_all_pending(&active.pending, ipc_disconnected_err);
        assert!(active.send_request(1, "{}".into()).is_err());
    }
}
