//! JSON-RPC connection to yi-agentd (line-delimited JSON), independent of the transport (stdio / SSH channel / relay).

use anyhow::Result;
use yi_proto::{AppError, Notification, Request, RpcError};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<String, RpcError>>>>>;

const RPC_READ_BUF_CAP: usize = 128 * 1024;
const OFFLOAD_PARSE_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
struct RawEnvelope {
    id: Option<u64>,
    method: Option<String>,
    #[serde(default)]
    params: Option<Box<RawValue>>,
    #[serde(default)]
    result: Option<Box<RawValue>>,
    #[serde(default)]
    error: Option<RpcError>,
}

fn tail_utf8(s: &str, max_bytes: usize) -> &str {
    let mut start = s.len().saturating_sub(max_bytes);
    while start > 0 && !s.is_char_boundary(start) {
        start -= 1;
    }
    &s[start..]
}

/// Fast zero-parse extraction for canonical `yi-agentd` success lines (`{"id":<u64>,"result":<JSON>}`).
/// Avoids re-lexing multi-MB JSON payloads on the client wire reader; non-canonical lines, errors,
/// and notifications fall back to `serde_json::from_str::<RawEnvelope>`.
fn try_extract_ok_result_fast(line: &str) -> Option<(u64, String)> {
    let rest = line.strip_prefix("{\"id\":")?;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let id: u64 = rest[..i].parse().ok()?;
    let after_id = rest[i..].strip_prefix(",\"result\":")?;
    let result_slice = after_id.strip_suffix('}')?;
    if result_slice.is_empty() || result_slice.starts_with("null,") {
        return None;
    }
    if tail_utf8(result_slice, 128).contains(",\"error\":") {
        return None;
    }
    match result_slice.as_bytes()[0] {
        b'{' | b'[' | b'"' | b't' | b'f' | b'n' | b'-' | b'0'..=b'9' => {}
        _ => return None,
    }
    Some((id, result_slice.to_string()))
}

fn deliver_response(pending: &Pending, id: u64, result: Option<String>, error: Option<RpcError>) {
    if let Some(tx) = pending.lock().unwrap().remove(&id) {
        let _ = tx.send(match error {
            Some(e) => Err(e),
            None => Ok(result.unwrap_or_else(|| "null".to_string())),
        });
    }
}

fn disconnected_rpc_err() -> RpcError {
    RpcError {
        code: yi_proto::error_codes::DISCONNECTED,
        message: "Connection closed".into(),
        data: Some(yi_proto::ErrorDetail::new("common.connectionClosed")),
    }
}

fn disconnected_app_err() -> anyhow::Error {
    AppError::disconnected("common.connectionClosed", "Connection closed").into()
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow_and_update() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow_and_update() {
            return;
        }
    }
}

pub struct RpcConn {
    tx: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    closed: watch::Receiver<bool>,
    cancel_tx: watch::Sender<bool>,
}

/// Per-method RPC timeout budget in seconds (model probing and history pages allow 120s;
/// sequential batch deletions that may trigger worktree archive hooks allow 300s).
pub(crate) fn rpc_timeout_secs(method: &str) -> u64 {
    match method {
        // Sequential batch delete may run per-worktree archive hooks (up to 120s each) and `git worktree remove`
        "session.batchDelete" => 300,
        // Model lists and quota probes may start the tool to ask it (`probe::MODELS_BUDGET`, 100 s)
        "history.list"
        | "history.read"
        | "history.import"
        | "session.history"
        | "session.create"
        | "hello"
        | "agents.detect"
        | "agents.custom.list"
        | "agents.custom.test"
        | "agents.models"
        | "agents.modelConfig"
        | "agents.quota"
        | "agents.quotas"
        | "agents.latest"
        | "tools.detect"
        | "acp.agents"
        | "acp.test"
        | "tools.models"
        | "tools.modelConfig"
        | "tools.quota"
        | "tools.quotas"
        | "tools.latest"
        | "session.models" => 120,
        _ => 60,
    }
}

impl RpcConn {
    pub fn start<R, W>(r: R, mut w: W, on_notify: Arc<dyn Fn(Notification) + Send + Sync>) -> Arc<RpcConn>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (closed_tx, closed_rx) = watch::channel(false);
        let closed_tx = Arc::new(closed_tx);
        let (cancel_tx, mut cancel_r) = watch::channel(false);
        let remaining = Arc::new(AtomicU8::new(2));

        let p1 = pending.clone();
        let c1 = closed_tx.clone();
        let rem1 = remaining.clone();
        let cancel_tx_w = cancel_tx.clone();
        let mut cancel_w = cancel_r.clone();
        tokio::spawn(async move {
            loop {
                let mut line = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_w) => break,
                    msg = rx.recv() => match msg {
                        Some(m) => m,
                        None => break,
                    },
                };
                line.push('\n');
                let write_res = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_w) => break,
                    res = w.write_all(line.as_bytes()) => res,
                };
                if write_res.is_err() {
                    break;
                }
                if rx.is_empty() {
                    let flush_res = tokio::select! {
                        biased;
                        _ = wait_cancelled(&mut cancel_w) => break,
                        res = w.flush() => res,
                    };
                    if flush_res.is_err() {
                        break;
                    }
                }
            }
            drop(w);
            let _ = cancel_tx_w.send(true);
            for (_, tx) in p1.lock().unwrap().drain() {
                let _ = tx.send(Err(disconnected_rpc_err()));
            }
            if rem1.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _ = c1.send(true);
            }
        });

        let p2 = pending.clone();
        let rem2 = remaining;
        let cancel_tx_r = cancel_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::with_capacity(RPC_READ_BUF_CAP, r).lines();
            let mut in_flight = tokio::task::JoinSet::new();
            let mut cancelled = false;
            loop {
                while in_flight.try_join_next().is_some() {}
                let line = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_r) => {
                        cancelled = true;
                        break;
                    }
                    res = lines.next_line() => match res {
                        Ok(Some(l)) => l,
                        _ => break,
                    },
                };
                // Fast zero-parse path for canonical `{"id":N,"result":...}` replies: avoids
                // re-lexing multi-MB JSON payloads and avoids spawn_blocking thread-hop overhead.
                if let Some((id, result_json)) = try_extract_ok_result_fast(&line) {
                    deliver_response(&p2, id, Some(result_json), None);
                    continue;
                }
                // Offload large non-canonical response lines to the blocking pool so they
                // never stall subsequent streaming notifications on the reader task.
                // Notifications stay inline to preserve strict FIFO delivery order.
                if line.len() > OFFLOAD_PARSE_BYTES && line.starts_with("{\"id\":") {
                    let p_bg = p2.clone();
                    in_flight.spawn_blocking(move || {
                        if let Ok(env) = serde_json::from_str::<RawEnvelope>(&line) {
                            if let (Some(id), None) = (env.id, env.method) {
                                deliver_response(
                                    &p_bg,
                                    id,
                                    env.result.map(|r| r.get().to_string()),
                                    env.error,
                                );
                            }
                        }
                    });
                    continue;
                }
                match serde_json::from_str::<RawEnvelope>(&line) {
                    Ok(env) if env.id.is_some() && env.method.is_none() => {
                        deliver_response(
                            &p2,
                            env.id.unwrap(),
                            env.result.map(|r| r.get().to_string()),
                            env.error,
                        );
                    }
                    Ok(env) if env.id.is_none() && env.method.is_some() => {
                        let method = env.method.unwrap();
                        let params = env
                            .params
                            .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                            .unwrap_or(Value::Null);
                        on_notify(Notification { method, params });
                    }
                    _ => {}
                }
            }
            drop(lines);
            if cancelled {
                in_flight.abort_all();
            } else {
                // Let any already-received offloaded responses finish delivering before failing remaining pending calls.
                while in_flight.join_next().await.is_some() {}
            }
            let _ = cancel_tx_r.send(true);
            // Connection lost: fail every pending request
            for (_, tx) in p2.lock().unwrap().drain() {
                let _ = tx.send(Err(disconnected_rpc_err()));
            }
            if rem2.fetch_sub(1, Ordering::AcqRel) == 1 {
                let _ = closed_tx.send(true);
            }
        });

        Arc::new(RpcConn {
            tx,
            pending,
            next: AtomicU64::new(1),
            closed: closed_rx,
            cancel_tx,
        })
    }

    /// Explicitly tear down both reader and writer tasks and drop the underlying IO halves.
    pub fn close(&self) {
        let _ = self.cancel_tx.send(true);
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(disconnected_rpc_err()));
        }
    }

    pub async fn call_raw(&self, method: &str, params: Value) -> Result<String> {
        let timeout = rpc_timeout_secs(method);
        self.call_raw_timeout(method, params, Duration::from_secs(timeout)).await
    }

    pub async fn call_raw_timeout(
        &self,
        method: &str,
        params: Value,
        t: Duration,
    ) -> Result<String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let req = Request {
            id,
            method: method.to_string(),
            params,
        };
        let payload = serde_json::to_string(&req)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap();
            if self.is_closed() {
                return Err(disconnected_app_err());
            }
            guard.insert(id, tx);
        }
        if self.tx.send(payload).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(disconnected_app_err());
        }
        match tokio::time::timeout(t, rx).await {
            Ok(Ok(Ok(raw))) => Ok(raw),
            Ok(Ok(Err(e))) => Err(AppError::from_rpc(e).into()),
            Ok(Err(_)) => Err(disconnected_app_err()),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(AppError::timeout("common.requestTimeout", format!("Request timed out: {method}"))
                    .param("method", method)
                    .into())
            }
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let timeout = rpc_timeout_secs(method);
        self.call_timeout(method, params, Duration::from_secs(timeout)).await
    }

    pub async fn call_timeout(&self, method: &str, params: Value, t: Duration) -> Result<Value> {
        let raw = self.call_raw_timeout(method, params, t).await?;
        if raw.len() > OFFLOAD_PARSE_BYTES {
            tokio::task::spawn_blocking(move || Ok(serde_json::from_str::<Value>(&raw)?)).await?
        } else {
            Ok(serde_json::from_str::<Value>(&raw)?)
        }
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow() || *self.cancel_tx.borrow()
    }

    pub async fn wait_closed(&self) {
        let mut c = self.closed.clone();
        while !*c.borrow() {
            if c.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Drop for RpcConn {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn close_stops_both_halves_and_fails_pending() {
        let (client_stream, mut peer_stream) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(client_stream);
        let rpc = RpcConn::start(r, w, Arc::new(|_| {}));

        let rpc_call = rpc.clone();
        let pending = tokio::spawn(async move { rpc_call.call("ping", serde_json::json!({})).await });

        // Drain the written request frame so the peer writer isn't backpressured
        let mut buf = [0u8; 128];
        let n = tokio::time::timeout(Duration::from_secs(2), peer_stream.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);

        rpc.close();

        let err = tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("Connection closed"));

        tokio::time::timeout(Duration::from_secs(2), rpc.wait_closed())
            .await
            .unwrap();

        // Both ReadHalf and WriteHalf must be dropped by RpcConn tasks so peer sees EOF.
        let mut eof_buf = [0u8; 16];
        let eof = tokio::time::timeout(Duration::from_secs(2), peer_stream.read(&mut eof_buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eof, 0);
    }

    #[tokio::test]
    async fn close_releases_stream_when_writer_is_blocked() {
        let (client_stream, mut peer_stream) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(client_stream);
        let rpc = RpcConn::start(r, w, Arc::new(|_| {}));

        // Fill the 64-byte duplex buffer without reading from peer_stream so write_all blocks.
        let rpc_call = rpc.clone();
        let pending = tokio::spawn(async move {
            rpc_call
                .call("big", serde_json::json!({ "pad": "x".repeat(4096) }))
                .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        rpc.close();
        assert!(rpc.is_closed());

        let err = tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(err.to_string().contains("Connection closed"));

        tokio::time::timeout(Duration::from_secs(2), rpc.wait_closed())
            .await
            .unwrap();

        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), peer_stream.read_to_end(&mut buf))
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn rpc_timeout_includes_model_config_and_quotas() {
        assert_eq!(rpc_timeout_secs("agents.detect"), 120);
        assert_eq!(rpc_timeout_secs("agents.custom.test"), 120);
        assert_eq!(rpc_timeout_secs("agents.models"), 120);
        assert_eq!(rpc_timeout_secs("agents.modelConfig"), 120);
        assert_eq!(rpc_timeout_secs("agents.quotas"), 120);
        assert_eq!(rpc_timeout_secs("tools.modelConfig"), 120);
        assert_eq!(rpc_timeout_secs("tools.quotas"), 120);
        assert_eq!(rpc_timeout_secs("tools.models"), 120);
        assert_eq!(rpc_timeout_secs("session.batchDelete"), 300);
        assert_eq!(rpc_timeout_secs("fs.read"), 60);
    }

    #[tokio::test]
    async fn preserves_structured_rpc_error_code_across_wire() {
        use tokio::io::AsyncBufReadExt;

        let (client_stream, server_stream) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(client_stream);
        let rpc = RpcConn::start(r, w, Arc::new(|_| {}));

        let (sr, mut sw) = tokio::io::split(server_stream);
        let srv = tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            let resp = yi_proto::Response {
                id: req.id,
                result: None,
                error: Some(RpcError {
                    code: yi_proto::error_codes::CONFLICT,
                    message: "conflict from peer".into(),
                    data: Some(yi_proto::ErrorDetail::new("fs.fileModified")),
                }),
            };
            let mut out = serde_json::to_string(&resp).unwrap();
            out.push('\n');
            sw.write_all(out.as_bytes()).await.unwrap();
            sw.flush().await.unwrap();
        });

        let err = rpc.call("fs.write", serde_json::json!({})).await.unwrap_err();
        assert_eq!(crate::error_code(&err), Some(yi_proto::error_codes::CONFLICT));
        assert_eq!(crate::error_detail(&err).map(|d| d.key), Some("fs.fileModified".into()));
        assert!(err.to_string().contains("conflict from peer"));
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn call_raw_passes_through_large_responses_and_preserves_notification_order() {
        use tokio::io::AsyncBufReadExt;

        let (client_stream, server_stream) = tokio::io::duplex(256 * 1024);
        let (r, w) = tokio::io::split(client_stream);
        let notes = Arc::new(Mutex::new(Vec::<String>::new()));
        let notes_cb = notes.clone();
        let rpc = RpcConn::start(
            r,
            w,
            Arc::new(move |n| {
                notes_cb.lock().unwrap().push(n.method);
            }),
        );

        let big_text = "x".repeat(96 * 1024);
        let big_expected = big_text.clone();
        let (sr, mut sw) = tokio::io::split(server_stream);
        let srv = tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            // Send a >64 KiB response (triggers spawn_blocking offload) followed immediately by two notifications.
            let resp_line = format!(
                "{{\"id\":{},\"result\":{{\"payload\":\"{}\",\"n\":42}}}}\n",
                req.id, big_text
            );
            sw.write_all(resp_line.as_bytes()).await.unwrap();
            sw.write_all(b"{\"method\":\"ev.first\",\"params\":{}}\n").await.unwrap();
            sw.write_all(b"{\"method\":\"ev.second\",\"params\":{}}\n").await.unwrap();
            sw.flush().await.unwrap();
        });

        let raw = rpc.call_raw("session.history", serde_json::json!({})).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["n"], 42);
        assert_eq!(parsed["payload"].as_str(), Some(big_expected.as_str()));
        srv.await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*notes.lock().unwrap(), vec!["ev.first".to_string(), "ev.second".to_string()]);
    }

    #[test]
    fn fast_ok_result_extractor_handles_utf8_boundaries_and_fallbacks() {
        // Multi-byte 3-byte/4-byte UTF-8 text placed right across the 128-byte tail check boundary.
        let utf8 = "\u{4e2d}\u{6587}\u{6d4b}\u{8bd5}\u{1f680}".repeat(40);
        let line = format!("{{\"id\":77,\"result\":{{\"text\":\"{utf8}\"}}}}");
        let (id, raw) = try_extract_ok_result_fast(&line).expect("fast path should match");
        assert_eq!(id, 77);
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["text"].as_str(), Some(utf8.as_str()));

        // Error lines, null+error lines, and notifications must fall back to serde.
        assert!(try_extract_ok_result_fast(r#"{"id":1,"error":{"code":-1,"message":"fail"}}"#).is_none());
        assert!(try_extract_ok_result_fast(r#"{"id":1,"result":null,"error":{"code":-1,"message":"fail"}}"#).is_none());
        assert!(try_extract_ok_result_fast(r#"{"method":"event","params":{}}"#).is_none());
    }
}
