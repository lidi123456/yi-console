//! Transport-independent bidirectional JSON-RPC 2.0 session handler for YCP v1.0.
//! Shared identically by Loopback WebSocket connections and Managed Stdio subprocesses.

use crate::engine::Engine;
use crate::ycp::mcp_client::validate_mcp_server;
use crate::ycp::protocol::{
    ClientInfo, InboxEvent, InitializeParams, InitializeResult, InteractionResolveParams, McpServerRef, ServerInfo,
    StreamAbortParams, PROTOCOL_VERSION,
};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Semaphore};

const AUTH_DEADLINE: Duration = Duration::from_secs(10);
pub const HEARTBEAT_MS: u64 = 30_000;
const IDLE_HEARTBEAT_TIMEOUT: Duration = Duration::from_millis(HEARTBEAT_MS * 3 + 10_000);
const OUT_CHAN_CAP: usize = 256;
const MAX_INBOUND_REQUESTS: usize = 64;

/// Handle to a live authenticated YCP connector session (WS or Stdio).
pub struct LiveConnector {
    pub connector_id: String,
    pub session_id: String,
    pub transport: String,
    pub client_info: ClientInfo,
    pub capabilities: Vec<String>,
    pub prompt_hint: Option<String>,
    pub mcp_servers: Mutex<Vec<McpServerRef>>,
    pub health_state: Mutex<String>,
    pub health_detail: Mutex<String>,
    pub metrics: Mutex<Value>,
    pub connected_at: i64,
    pub last_heartbeat_at: AtomicI64,
    tx: mpsc::Sender<String>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    shutdown: tokio::sync::watch::Sender<bool>,
}

impl LiveConnector {
    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }

    pub fn mcp_servers_snapshot(&self) -> Vec<McpServerRef> {
        self.mcp_servers.lock().unwrap().clone()
    }

    pub fn status_json(&self) -> Value {
        let mcp_redacted: Vec<McpServerRef> = self
            .mcp_servers
            .lock()
            .unwrap()
            .iter()
            .map(McpServerRef::redacted)
            .collect();
        json!({
            "online": true,
            "sessionId": self.session_id,
            "transport": self.transport,
            "clientInfo": self.client_info,
            "capabilities": self.capabilities,
            "mcpServers": mcp_redacted,
            "promptHint": self.prompt_hint,
            "health": {
                "state": self.health_state.lock().unwrap().clone(),
                "detail": self.health_detail.lock().unwrap().clone(),
            },
            "metrics": self.metrics.lock().unwrap().clone(),
            "connectedAt": self.connected_at,
            "lastHeartbeatAt": self.last_heartbeat_at.load(Ordering::Relaxed),
        })
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        let frame = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))?;
        self.tx
            .try_send(frame)
            .map_err(|_| anyhow!("Connector outbound queue closed or full"))
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        struct PendingGuard<'a> {
            pending: &'a Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
            id: u64,
        }
        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&self.id);
                }
            }
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let _guard = PendingGuard {
            pending: &self.pending,
            id,
        };

        let send_and_wait = async {
            if self.tx.send(frame).await.is_err() {
                bail!("Connector disconnected");
            }
            match rx.await {
                Ok(res) => res,
                Err(_) => bail!("Connector disconnected while awaiting response to {method}"),
            }
        };

        match tokio::time::timeout(timeout, send_and_wait).await {
            Ok(res) => res,
            Err(_) => bail!("Connector timed out answering {method}"),
        }
    }

    pub fn disconnect(&self, reason: &str) {
        let _ = self.notify("notifications/disconnect", json!({ "reason": reason }));
        self.fail_all_pending("Connector disconnected");
        let _ = self.shutdown.send(true);
    }

    pub fn subscribe_shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn is_shutdown(&self) -> bool {
        *self.shutdown.borrow()
    }

    fn complete_response(&self, id: u64, res: Result<Value>) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let _ = tx.send(res);
        }
    }

    fn fail_all_pending(&self, reason: &str) {
        let map = std::mem::take(&mut *self.pending.lock().unwrap());
        for (_, tx) in map {
            let _ = tx.send(Err(anyhow!("{reason}")));
        }
    }
}

fn rpc_ok(id: Value, result: Value) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
    .unwrap_or_default()
}

fn rpc_err(id: Value, code: i32, message: impl Into<String>) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    }))
    .unwrap_or_default()
}

/// Drive a single bidirectional YCP v1.0 connection over arbitrary line/frame channels.
/// `in_rx` delivers inbound JSON-RPC text frames; `out_tx` sends outbound JSON-RPC text frames.
pub async fn run_session(
    engine: Arc<Engine>,
    transport: &str,
    expected_connector_id: Option<String>,
    in_rx: mpsc::Receiver<String>,
    out_tx: mpsc::Sender<String>,
) {
    run_session_with_limit(engine, transport, expected_connector_id, in_rx, out_tx, MAX_INBOUND_REQUESTS).await;
}

async fn run_session_with_limit(
    engine: Arc<Engine>,
    transport: &str,
    expected_connector_id: Option<String>,
    mut in_rx: mpsc::Receiver<String>,
    out_tx: mpsc::Sender<String>,
    max_inbound_requests: usize,
) {
    let (live_tx, mut live_rx) = mpsc::channel::<String>(OUT_CHAN_CAP);
    let req_sem = Arc::new(Semaphore::new(max_inbound_requests));
    let out_tx_fwd = out_tx.clone();
    let mut fwd_task = tokio::spawn(async move {
        while let Some(msg) = live_rx.recv().await {
            if out_tx_fwd.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut live: Option<Arc<LiveConnector>> = None;
    let mut shutdown_rx: Option<tokio::sync::watch::Receiver<bool>> = None;
    let mut initialized_flushed = false;
    let mut last_activity = tokio::time::Instant::now();
    let auth_deadline = tokio::time::sleep(AUTH_DEADLINE);
    tokio::pin!(auth_deadline);

    loop {
        if let Some(ref rx) = shutdown_rx {
            if *rx.borrow() {
                break;
            }
        }
        let raw = if let Some(ref conn) = live {
            let rx = shutdown_rx.as_mut().unwrap();
            let idle_deadline = last_activity + IDLE_HEARTBEAT_TIMEOUT;
            tokio::select! {
                biased;
                res = rx.changed() => {
                    if res.is_err() || *rx.borrow() {
                        break;
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(idle_deadline) => {
                    conn.disconnect("Heartbeat timeout");
                    break;
                }
                msg = in_rx.recv() => match msg {
                    Some(m) => m,
                    None => break,
                },
            }
        } else {
            tokio::select! {
                _ = &mut auth_deadline => {
                    let _ = out_tx.try_send(rpc_err(Value::Null, -32008, "Authentication timed out; send initialize within 10s"));
                    break;
                }
                msg = in_rx.recv() => match msg {
                    Some(m) => m,
                    None => break,
                },
            }
        };
        last_activity = tokio::time::Instant::now();

        if raw.trim().is_empty() {
            continue;
        }
        let v: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                let err_frame = rpc_err(Value::Null, -32700, format!("Parse error: {e}"));
                match out_tx.try_send(err_frame) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                    Err(mpsc::error::TrySendError::Full(_)) if live.is_none() => break,
                    Err(mpsc::error::TrySendError::Full(_)) => {}
                }
                continue;
            }
        };

        // Outgoing request response from connector -> daemon
        if v.get("method").is_none() && v.get("id").is_some() {
            if let (Some(conn), Some(id)) = (live.as_ref(), v["id"].as_u64()) {
                if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                    let msg = err["message"].as_str().unwrap_or("Connector tool/RPC error");
                    conn.complete_response(id, Err(anyhow!("{msg}")));
                } else {
                    conn.complete_response(id, Ok(v["result"].clone()));
                }
            }
            continue;
        }

        let Some(method) = v["method"].as_str() else {
            continue;
        };
        let id = v.get("id").cloned();
        let params = v.get("params").cloned().unwrap_or_else(|| json!({}));

        // Unauthenticated gate (use non-blocking try_send so stalled peers cannot bypass auth timeout)
        if live.is_none() {
            if method != "initialize" {
                if let Some(req_id) = id {
                    if out_tx
                        .try_send(rpc_err(req_id, -32008, "Unauthorized: call initialize first"))
                        .is_err()
                    {
                        break;
                    }
                }
                continue;
            }
            let req_id = id.unwrap_or(Value::Null);
            let parsed: InitializeParams = match serde_json::from_value(params) {
                Ok(p) => p,
                Err(e) => {
                    if out_tx
                        .try_send(rpc_err(req_id, -32602, format!("Invalid initialize params: {e}")))
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            if parsed.protocol_version != PROTOCOL_VERSION {
                if out_tx
                    .try_send(rpc_err(
                        req_id,
                        -32602,
                        format!("Unsupported protocolVersion {}; expected {PROTOCOL_VERSION}", parsed.protocol_version),
                    ))
                    .is_err()
                {
                    break;
                }
                continue;
            }
            let conn_row = match engine.store.find_connector_by_token(&parsed.token) {
                Ok(Some(row)) => row,
                _ => {
                    let _ = out_tx.try_send(rpc_err(req_id, -32008, "Invalid connector token"));
                    break;
                }
            };
            if let Some(ref exp) = expected_connector_id {
                if &conn_row.id != exp {
                    let _ = out_tx.try_send(rpc_err(req_id, -32009, "Token does not match managed connector"));
                    break;
                }
            }
            if !conn_row.enabled {
                let _ = out_tx.try_send(rpc_err(req_id, -32009, "Connector is disabled"));
                break;
            }

            let now = crate::engine::now_ms();
            let session_id = format!("ycp_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
            let bindings = engine.ycp_bindings_view(&conn_row.id);
            let pending_outbox = engine.store.outbox_pending_count(&conn_row.id).unwrap_or(0);
            let allow_stdio = conn_row.mode == "managed"
                || conn_row.config.get("allowStdioMcp").and_then(Value::as_bool) == Some(true);
            let mut valid_mcp = Vec::new();
            for srv in parsed.mcp_servers {
                match validate_mcp_server(&srv, allow_stdio) {
                    Ok(()) => valid_mcp.push(srv),
                    Err(e) => {
                        eprintln!("[ycp {}] rejected declared MCP server `{}`: {e}", conn_row.id, srv.name);
                    }
                }
            }
            let (shutdown_tx, rx) = tokio::sync::watch::channel(false);
            let handle = Arc::new(LiveConnector {
                connector_id: conn_row.id.clone(),
                session_id: session_id.clone(),
                transport: transport.to_string(),
                client_info: parsed.client_info,
                capabilities: parsed.capabilities,
                prompt_hint: parsed.prompt_hint.filter(|s| !s.trim().is_empty()),
                mcp_servers: Mutex::new(valid_mcp),
                health_state: Mutex::new("ok".into()),
                health_detail: Mutex::new(String::new()),
                metrics: Mutex::new(json!({})),
                connected_at: now,
                last_heartbeat_at: AtomicI64::new(now),
                tx: live_tx.clone(),
                next_id: AtomicU64::new(1),
                pending: Mutex::new(HashMap::new()),
                shutdown: shutdown_tx,
            });
            // Verify connector is still enabled and token unchanged before queuing initialize response.
            let still_valid_before = engine
                .store
                .external_connector(&conn_row.id)
                .map(|fresh| fresh.enabled && fresh.token_hash == conn_row.token_hash)
                .unwrap_or(false);
            if !still_valid_before {
                let _ = out_tx.try_send(rpc_err(
                    req_id,
                    -32009,
                    "Connector was disabled, deleted, or rotated during initialization",
                ));
                break;
            }

            let res = InitializeResult {
                protocol_version: PROTOCOL_VERSION.into(),
                server_info: ServerInfo {
                    name: "yi-agentd".into(),
                    version: yi_proto::DAEMON_VERSION.into(),
                },
                connector_id: conn_row.id.clone(),
                session_id: session_id.clone(),
                heartbeat_ms: HEARTBEAT_MS,
                bindings,
                pending_outbox,
            };
            // Queue the initialize response onto out_tx BEFORE register_live exposes live_tx to
            // backend outbox pushes so notifications can never overtake the initialize response.
            if out_tx
                .try_send(rpc_ok(req_id, serde_json::to_value(res).unwrap_or(Value::Null)))
                .is_err()
            {
                break;
            }

            engine.invalidate_mcp_tools_cache(&conn_row.id);
            engine.ycp.register_live(handle.clone());
            // Re-verify against SQLite after registration to close the TOCTOU window where the
            // connector was deleted, disabled, or had its token rotated concurrently with initialize.
            let still_valid = engine
                .store
                .external_connector(&conn_row.id)
                .map(|fresh| fresh.enabled && fresh.token_hash == conn_row.token_hash)
                .unwrap_or(false);
            if !still_valid || handle.is_shutdown() {
                engine.ycp.unregister_live(&conn_row.id, &session_id);
                engine.invalidate_mcp_tools_cache(&conn_row.id);
                handle.disconnect("Connector state changed during initialization");
                break;
            }
            engine.changed();
            engine.flush_connector_connected_notifies(&conn_row.id);
            shutdown_rx = Some(rx);
            live = Some(handle);
            continue;
        }

        let conn = live.as_ref().unwrap().clone();
        conn.last_heartbeat_at.store(crate::engine::now_ms(), Ordering::Relaxed);

        // Notifications from connector
        if id.is_none() {
            match method {
                "notifications/initialized" => {
                    if !initialized_flushed {
                        initialized_flushed = true;
                        let eng = engine.clone();
                        let cid = conn.connector_id.clone();
                        tokio::spawn(async move {
                            eng.flush_connector_outbox(&cid).await;
                        });
                    }
                }
                "notifications/mcp/list_changed" => {
                    if let Ok(servers) = serde_json::from_value::<Vec<McpServerRef>>(params["mcpServers"].clone()) {
                        let allow_stdio = engine
                            .store
                            .external_connector(&conn.connector_id)
                            .map(|r| {
                                r.mode == "managed"
                                    || r.config.get("allowStdioMcp").and_then(Value::as_bool) == Some(true)
                            })
                            .unwrap_or(false);
                        let valid: Vec<McpServerRef> = servers
                            .into_iter()
                            .filter(|s| validate_mcp_server(s, allow_stdio).is_ok())
                            .collect();
                        *conn.mcp_servers.lock().unwrap() = valid;
                        engine.invalidate_mcp_tools_cache(&conn.connector_id);
                        engine.changed();
                    }
                }
                _ => {}
            }
            continue;
        }

        // Requests from connector (spawn with bounded concurrency so slow operations never block
        // incoming responses and floods cannot spawn unbounded tasks)
        let req_id = id.unwrap();
        let Ok(permit) = req_sem.clone().try_acquire_owned() else {
            let _ = live_tx.try_send(rpc_err(req_id, -32006, "Too many concurrent requests"));
            continue;
        };
        let eng = engine.clone();
        let method_owned = method.to_string();
        let reply_tx = live_tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let reply = match dispatch_connector_request(&eng, &conn, &method_owned, params).await {
                Ok(val) => rpc_ok(req_id, val),
                Err((code, msg)) => rpc_err(req_id, code, msg),
            };
            let _ = reply_tx.send(reply).await;
        });
    }

    if let Some(conn) = live.take() {
        conn.fail_all_pending("Connection closed");
        engine.ycp.unregister_live(&conn.connector_id, &conn.session_id);
        engine.invalidate_mcp_tools_cache(&conn.connector_id);
        engine.changed();
    }
    drop(live_tx);
    // Allow queued final frames (e.g. notifications/disconnect) to flush into out_tx before closing.
    if tokio::time::timeout(Duration::from_millis(250), &mut fwd_task).await.is_err() {
        fwd_task.abort();
    }
    drop(out_tx);
}

async fn dispatch_connector_request(
    engine: &Arc<Engine>,
    conn: &Arc<LiveConnector>,
    method: &str,
    params: Value,
) -> std::result::Result<Value, (i32, String)> {
    let now = crate::engine::now_ms();
    match method {
        "ping" => Ok(json!({ "serverTime": now })),
        "status/report" => {
            let state = params["state"].as_str().unwrap_or("ok");
            if !matches!(state, "ok" | "degraded" | "error") {
                return Err((-32602, "state must be ok, degraded, or error".into()));
            }
            let detail = params["detail"].as_str().unwrap_or("").chars().take(500).collect::<String>();
            let prev_state = conn.health_state.lock().unwrap().clone();
            let prev_detail = conn.health_detail.lock().unwrap().clone();
            let prev_metrics = conn.metrics.lock().unwrap().clone();
            *conn.health_state.lock().unwrap() = state.into();
            *conn.health_detail.lock().unwrap() = detail.clone();
            let next_metrics = if !params["metrics"].is_null() {
                let m = params["metrics"].clone();
                *conn.metrics.lock().unwrap() = m.clone();
                m
            } else {
                prev_metrics.clone()
            };
            if prev_state != state || prev_detail != detail || prev_metrics != next_metrics {
                engine.changed();
            }
            Ok(json!({ "ok": true }))
        }
        "inbox/push" => {
            let events: Vec<InboxEvent> = serde_json::from_value(params["events"].clone())
                .map_err(|e| (-32602, format!("Invalid events array: {e}")))?;
            if events.is_empty() || events.len() > 50 {
                return Err((-32602, "events must contain 1..=50 items".into()));
            }
            let results = engine.ycp_inbox_push(&conn.connector_id, events).await;
            Ok(json!({ "results": results }))
        }
        "outbox/pull" => {
            let bot_id = params["botId"].as_str().map(str::trim).filter(|s| !s.is_empty());
            let limit = params["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
            let lease_sec = params["leaseSec"].as_u64().unwrap_or(60).clamp(5, 600);
            let items = engine
                .ycp_outbox_pull(&conn.connector_id, bot_id, limit, lease_sec)
                .map_err(|e| (-32000, format!("{e:#}")))?;
            Ok(json!({ "items": items }))
        }
        "outbox/ack" => {
            let outbox_id = params["outboxId"].as_str().ok_or((-32602, "Missing outboxId".into()))?;
            let lease_token = params["leaseToken"].as_str().ok_or((-32602, "Missing leaseToken".into()))?;
            let ext_msg_id = params["externalMessageId"].as_str().filter(|s| !s.is_empty());
            let ok = engine
                .ycp_outbox_ack(&conn.connector_id, outbox_id, lease_token, ext_msg_id)
                .await
                .map_err(|e| (-32000, format!("{e:#}")))?;
            if !ok {
                return Err((-32001, "Outbox item not found or lease expired/mismatched".into()));
            }
            Ok(json!({ "ok": true }))
        }
        "outbox/nack" => {
            let outbox_id = params["outboxId"].as_str().ok_or((-32602, "Missing outboxId".into()))?;
            let lease_token = params["leaseToken"].as_str().ok_or((-32602, "Missing leaseToken".into()))?;
            let disposition = params["disposition"].as_str().unwrap_or("retryable");
            let retry_after = params["retryAfterSec"].as_u64();
            let error = params["error"].as_str().unwrap_or("Delivery failed");
            let ok = engine
                .ycp_outbox_nack(&conn.connector_id, outbox_id, lease_token, disposition, retry_after, error)
                .map_err(|e| (-32000, format!("{e:#}")))?;
            if !ok {
                return Err((-32001, "Outbox item not found or lease expired/mismatched".into()));
            }
            Ok(json!({ "ok": true }))
        }
        "outbox/extend" => {
            let outbox_id = params["outboxId"].as_str().ok_or((-32602, "Missing outboxId".into()))?;
            let lease_token = params["leaseToken"].as_str().ok_or((-32602, "Missing leaseToken".into()))?;
            let lease_sec = params["leaseSec"].as_u64().unwrap_or(60).clamp(5, 600);
            let expires = engine
                .store
                .outbox_extend(&conn.connector_id, outbox_id, lease_token, (lease_sec as i64) * 1000, now)
                .map_err(|e| (-32000, format!("{e:#}")))?
                .ok_or((-32001, "Outbox lease not found or mismatched".into()))?;
            Ok(json!({ "leaseExpiresAt": expires }))
        }
        "interactions/resolve" => {
            let p: InteractionResolveParams =
                serde_json::from_value(params).map_err(|e| (-32602, format!("Invalid resolve params: {e}")))?;
            engine
                .ycp_resolve_interaction(&conn.connector_id, p)
                .await
                .map_err(|e| (-32000, format!("{e:#}")))
        }
        "stream/abort" => {
            let p: StreamAbortParams =
                serde_json::from_value(params).map_err(|e| (-32602, format!("Invalid stream/abort params: {e}")))?;
            engine
                .ycp_stream_abort(&conn.connector_id, p)
                .await
                .map_err(|e| (-32000, format!("{e:#}")))
        }
        "kv/get" => {
            let key = params["key"].as_str().ok_or((-32602, "Missing key".into()))?;
            let ns = format!("conn:{}", conn.connector_id);
            let val = engine
                .store
                .kv_get(&ns, key)
                .map_err(|e| (-32000, format!("{e:#}")))?;
            Ok(json!({ "value": val }))
        }
        "kv/set" => {
            let key = params["key"].as_str().ok_or((-32602, "Missing key".into()))?;
            let val = params["value"].as_str().ok_or((-32602, "Missing value".into()))?;
            if key.len() > 256 || val.len() > 65_536 {
                return Err((-32602, "KV key/value exceeds size limit".into()));
            }
            let ns = format!("conn:{}", conn.connector_id);
            engine
                .store
                .kv_set(&ns, key, Some(val))
                .map_err(|e| (-32000, format!("{e:#}")))?;
            Ok(json!({ "ok": true }))
        }
        "kv/delete" => {
            let key = params["key"].as_str().ok_or((-32602, "Missing key".into()))?;
            let ns = format!("conn:{}", conn.connector_id);
            engine
                .store
                .kv_set(&ns, key, None)
                .map_err(|e| (-32000, format!("{e:#}")))?;
            Ok(json!({ "ok": true }))
        }
        other => Err((-32601, format!("Unknown YCP method: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{BoxFuture, DaemonBackend, HostInfo};
    use crate::store::{ExternalConnectorRow, OutboxRow, Store};
    use std::path::PathBuf;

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
        fn call<'a>(&'a self, _method: &'a str, _params: Value) -> BoxFuture<'a, Result<Value>> {
            Box::pin(async { Ok(json!({})) })
        }
        fn emit_bot_event(&self, _event: Value) {}
    }

    fn make_live(tx: mpsc::Sender<String>) -> LiveConnector {
        let (shutdown, _rx) = tokio::sync::watch::channel(false);
        LiveConnector {
            connector_id: "c1".into(),
            session_id: "s1".into(),
            transport: "ws".into(),
            client_info: ClientInfo::default(),
            capabilities: vec!["outbox".into()],
            prompt_hint: None,
            mcp_servers: Mutex::new(vec![]),
            health_state: Mutex::new("ok".into()),
            health_detail: Mutex::new(String::new()),
            metrics: Mutex::new(json!({})),
            connected_at: 0,
            last_heartbeat_at: AtomicI64::new(0),
            tx,
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            shutdown,
        }
    }

    #[tokio::test]
    async fn live_connector_request_timeout_on_full_channel_and_cancel_cleanup_pending() {
        let (tx, mut rx) = mpsc::channel::<String>(1);
        let conn = make_live(tx.clone());

        // Fill outbound channel so `self.tx.send(frame)` blocks until timeout fires.
        tx.try_send("occupied".into()).unwrap();
        let err = conn
            .request("ping", json!({}), Duration::from_millis(30))
            .await
            .expect_err("request must time out when outbound channel is full");
        assert!(err.to_string().contains("timed out"));
        assert!(
            conn.pending.lock().unwrap().is_empty(),
            "pending map must not leak after send timeout"
        );

        // Drain channel, then cancel an in-flight request future mid-await: Drop guard must clean up `pending`.
        let _ = rx.recv().await;
        {
            let fut = conn.request("slow/op", json!({}), Duration::from_secs(10));
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("should not resolve before cancellation"),
                _ = async {
                    let frame = rx.recv().await.expect("request frame should be sent");
                    assert!(frame.contains("\"slow/op\""));
                    assert_eq!(conn.pending.lock().unwrap().len(), 1);
                } => {}
            }
        }
        assert!(
            conn.pending.lock().unwrap().is_empty(),
            "pending map must be cleaned up when request future is cancelled"
        );
    }

    #[tokio::test]
    async fn run_session_orders_init_before_notifications_handles_full_outbox_and_caps_concurrency() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = Arc::new(DummyBackend {
            dir: tmp.path().to_path_buf(),
        });
        let store = Store::open_memory().unwrap();
        let (raw_token, token_hash, token_prefix) = crate::ycp::generate_token("ext_conn_test");
        store
            .save_external_connector(&ExternalConnectorRow {
                id: "ext_conn_test".into(),
                name: "Test".into(),
                mode: "standalone".into(),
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
        let engine = Engine::new(backend, store);

        // 1. Initialize response must always precede backend notifications and semaphore rejects when capped at 0.
        let (in_tx, in_rx) = mpsc::channel::<String>(16);
        let (out_tx, mut out_rx) = mpsc::channel::<String>(2);
        let sess = tokio::spawn(run_session_with_limit(
            engine.clone(),
            "ws",
            None,
            in_rx,
            out_tx,
            0,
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

        let live = loop {
            if let Some(c) = engine.ycp.live_of("ext_conn_test") {
                break c;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        };
        live.notify("notifications/outbox/deliver", json!({ "seq": 1 })).unwrap();

        let first: Value = serde_json::from_str(&out_rx.recv().await.unwrap()).unwrap();
        assert_eq!(first["id"], 1, "initialize response must arrive before any backend notification");
        assert_eq!(first["result"]["connectorId"], "ext_conn_test");

        let second: Value = serde_json::from_str(&out_rx.recv().await.unwrap()).unwrap();
        assert_eq!(second["method"], "notifications/outbox/deliver");

        // Inbound request when semaphore has 0 permits must return -32006 BUSY error.
        in_tx
            .send(json!({ "jsonrpc": "2.0", "id": 99, "method": "ping", "params": {} }).to_string())
            .await
            .unwrap();
        let busy: Value = serde_json::from_str(&out_rx.recv().await.unwrap()).unwrap();
        assert_eq!(busy["id"], 99);
        assert_eq!(busy["error"]["code"], -32006);

        // 2. Fill out_tx (capacity 2) without draining out_rx, then send malformed JSON:
        //    authenticated parse errors use try_send and must never deadlock run_session's read loop.
        live.notify("notifications/test", json!({ "n": 1 })).unwrap();
        live.notify("notifications/test", json!({ "n": 2 })).unwrap();
        live.notify("notifications/test", json!({ "n": 3 })).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        for _ in 0..5 {
            in_tx.send("{malformed json".into()).await.unwrap();
        }
        drop(in_tx);

        tokio::time::timeout(Duration::from_secs(2), sess)
            .await
            .expect("run_session must not deadlock on parse errors with full outbound channel")
            .unwrap();
    }

    #[tokio::test]
    async fn repeated_initialized_notifications_flush_outbox_at_most_once() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = Arc::new(DummyBackend {
            dir: tmp.path().to_path_buf(),
        });
        let store = Store::open_memory().unwrap();
        let (raw_token, token_hash, token_prefix) = crate::ycp::generate_token("ext_init_once");
        store
            .save_external_connector(&ExternalConnectorRow {
                id: "ext_init_once".into(),
                name: "InitOnce".into(),
                mode: "standalone".into(),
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
        let engine = Engine::new(backend, store);

        // Pre-seed one pending outbox item before the connector connects.
        engine
            .store
            .outbox_add(&OutboxRow {
                id: "ob_init_1".into(),
                idempotency_key: "idem_init_1".into(),
                connector_id: "ext_init_once".into(),
                action: "notify".into(),
                state: "pending".into(),
                next_at: 0,
                created_at: 1,
                updated_at: 1,
                ..Default::default()
            })
            .unwrap();

        let (in_tx, in_rx) = mpsc::channel::<String>(16);
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        let sess = tokio::spawn(run_session(engine.clone(), "ws", None, in_rx, out_tx));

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

        // First notifications/initialized triggers flush_connector_outbox and delivers ob_init_1.
        let init_notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        })
        .to_string();
        in_tx.send(init_notif.clone()).await.unwrap();

        let delivered: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(delivered["method"], "notifications/outbox/deliver");
        assert_eq!(delivered["params"]["outboxId"], "ob_init_1");
        assert_eq!(engine.store.outbox_get("ob_init_1").unwrap().state, "leased");

        // Insert a second pending item directly into SQLite, then send repeated notifications/initialized frames.
        engine
            .store
            .outbox_add(&OutboxRow {
                id: "ob_init_2".into(),
                idempotency_key: "idem_init_2".into(),
                connector_id: "ext_init_once".into(),
                action: "notify".into(),
                state: "pending".into(),
                next_at: 0,
                created_at: 2,
                updated_at: 2,
                ..Default::default()
            })
            .unwrap();

        for _ in 0..5 {
            in_tx.send(init_notif.clone()).await.unwrap();
        }
        in_tx
            .send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping", "params": {} }).to_string())
            .await
            .unwrap();

        let ping_resp: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ping_resp["id"], 2);

        // Allow any erroneously spawned flush task to execute, then verify ob_init_2 stays pending.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            out_rx.try_recv().is_err(),
            "repeated notifications/initialized must not trigger additional outbox flushes"
        );
        assert_eq!(engine.store.outbox_get("ob_init_2").unwrap().state, "pending");

        drop(in_tx);
        tokio::time::timeout(Duration::from_secs(2), sess)
            .await
            .unwrap()
            .unwrap();
    }
}
