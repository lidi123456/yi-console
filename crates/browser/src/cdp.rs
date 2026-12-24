//! A minimal CDP client over either a browser-level WebSocket or Chrome's NUL-delimited
//! `--remote-debugging-pipe`, using flattened target sessions (`sessionId` on every message).

use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

/// How long one CDP command may take. Navigation waits are done by the caller on events, not here
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum size of a single inbound CDP frame (full-page screenshots can be large).
pub const MAX_FRAME_BYTES: usize = 256 << 20;

const PIPE_READ_BUF_CAPACITY: usize = 64 * 1024;
const PIPE_SCRATCH_SHRINK_THRESHOLD: usize = 1 << 20;

#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session: Option<String>,
}

/// Waiting commands: id -> (session it went to, reply)
type Pending = Arc<Mutex<HashMap<u64, (Option<String>, oneshot::Sender<Result<Value, String>>)>>>;
/// Sessions that went away recently (bounded), so commands to them fail at once instead of timing out
const DETACHED_MEMORY: usize = 256;

#[derive(Clone)]
pub struct Cdp {
    tx: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    detached: Arc<Mutex<std::collections::VecDeque<String>>>,
    nul_framed: bool,
}

/// JSON text with unpaired UTF-16 surrogate escapes (`\ud800` without its pair) replaced by U+FFFD. Pages can put
/// such strings in the DOM, titles or console messages; serde_json rejects them, which would drop the whole message
/// (and leave its command waiting until the timeout)
pub fn sanitize_surrogates(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains("\\u") && !text.contains("\\U") {
        return std::borrow::Cow::Borrowed(text);
    }
    let b = text.as_bytes();
    let hex = |i: usize| -> Option<u16> {
        let s = text.get(i..i + 4)?;
        u16::from_str_radix(s, 16).ok()
    };
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut last = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            // An escaped backslash: skip both
            if b.get(i + 1) == Some(&b'\\') {
                i += 2;
                continue;
            }
            if matches!(b.get(i + 1), Some(b'u' | b'U')) {
                if let Some(u) = hex(i + 2) {
                    let lone = match u {
                        0xD800..=0xDBFF => !(b.get(i + 6) == Some(&b'\\') && matches!(b.get(i + 7), Some(b'u' | b'U')) && hex(i + 8).is_some_and(|l| (0xDC00..=0xDFFF).contains(&l))),
                        0xDC00..=0xDFFF => true,
                        _ => false,
                    };
                    if lone {
                        out.push_str(&text[last..i]);
                        out.push_str("\\ufffd");
                        i += 6;
                        last = i;
                        continue;
                    }
                    // A valid pair: keep both escapes
                    i += if (0xD800..=0xDBFF).contains(&u) { 12 } else { 6 };
                    continue;
                }
            }
        }
        i += 1;
    }
    if last == 0 {
        return std::borrow::Cow::Borrowed(text);
    }
    out.push_str(&text[last..]);
    std::borrow::Cow::Owned(out)
}

/// The `"id":N` of a message that didn't parse, so its command can fail at once
fn leading_id(text: &str) -> Option<u64> {
    let at = text.find("\"id\":")? + 5;
    let digits: String = text[at..].trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Shared CDP frame dispatcher for both WebSocket and `--remote-debugging-pipe` transports.
fn dispatch_frame(text: &str, pending: &Pending, on_event: &(impl Fn(Event) + Send + 'static)) {
    let v = match serde_json::from_str::<Value>(&sanitize_surrogates(text)) {
        Ok(v) => v,
        Err(e) => {
            if let Some((_, reply)) = leading_id(text).and_then(|id| pending.lock().unwrap().remove(&id)) {
                let _ = reply.send(Err(format!("Failed to parse browser response: {e}")));
            }
            return;
        }
    };
    if let Some(id) = v["id"].as_u64() {
        if let Some((_, reply)) = pending.lock().unwrap().remove(&id) {
            let r = match v.get("error") {
                Some(e) => Err(e["message"].as_str().unwrap_or("CDP error").to_string()),
                None => Ok(v["result"].clone()),
            };
            let _ = reply.send(r);
        }
    } else if let Some(method) = v["method"].as_str() {
        on_event(Event {
            method: method.to_string(),
            params: v["params"].clone(),
            session: v["sessionId"].as_str().map(String::from),
        });
    }
}

/// Transition the transport to closed once, failing all waiting commands and synthesizing `Yi.disconnected`.
fn mark_disconnected(
    pending: &Pending,
    closed: &AtomicBool,
    on_event: &(impl Fn(Event) + Send + 'static),
) {
    // Hold `pending` while flipping `closed` and clearing the map so a concurrent `send_id`
    // (which re-checks `is_closed()` under the same lock) can never leave an orphaned entry.
    let emit = {
        let mut p = pending.lock().unwrap();
        let first = !closed.swap(true, Ordering::SeqCst);
        p.clear();
        first
    };
    if emit {
        on_event(Event {
            method: "Yi.disconnected".into(),
            params: Value::Null,
            session: None,
        });
    }
}

/// Reject outbound pipe frames containing raw NUL bytes so wire frame boundaries are never corrupted.
fn validate_pipe_payload(payload: &str) -> Result<()> {
    if payload.as_bytes().contains(&0) {
        bail!("CDP pipe payload contains interior NUL byte");
    }
    Ok(())
}

/// Write a single UTF-8 JSON command terminated by `0x00` and flush.
async fn write_pipe_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &str) -> Result<()> {
    validate_pipe_payload(payload)?;
    writer.write_all(payload.as_bytes()).await?;
    writer.write_all(&[0u8]).await?;
    writer.flush().await?;
    Ok(())
}

enum PipeRead {
    Frame,
    Eof,
    TooLarge,
}

/// Read one NUL-delimited (`0x00`) frame into `buf` without exceeding `max_frame_bytes`.
/// Empty frames (`len == 0`) are ignored gracefully.
async fn read_pipe_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    max_frame_bytes: usize,
) -> std::io::Result<PipeRead> {
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            buf.clear();
            return Ok(PipeRead::Eof);
        }
        if let Some(nul_pos) = available.iter().position(|&b| b == 0) {
            if buf.len().saturating_add(nul_pos) > max_frame_bytes {
                reader.consume(nul_pos + 1);
                buf.clear();
                return Ok(PipeRead::TooLarge);
            }
            buf.extend_from_slice(&available[..nul_pos]);
            reader.consume(nul_pos + 1);
            if buf.is_empty() {
                continue;
            }
            return Ok(PipeRead::Frame);
        }
        let chunk_len = available.len();
        if buf.len().saturating_add(chunk_len) > max_frame_bytes {
            reader.consume(chunk_len);
            buf.clear();
            return Ok(PipeRead::TooLarge);
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }
}

impl Cdp {
    /// Connect to `ws://127.0.0.1:<port><path>`. Every event goes to `on_event`, called on the reader task in
    /// arrival order; it must not block.
    pub async fn connect(url: &str, on_event: impl Fn(Event) + Send + 'static) -> Result<Cdp> {
        // Full-page screenshots can be large; Chrome may send them in one frame
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME_BYTES))
            .max_frame_size(Some(MAX_FRAME_BYTES));
        let (ws, _) = tokio_tungstenite::connect_async_with_config(url, Some(config), true).await?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let (p, c) = (pending.clone(), closed.clone());
        tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Binary(b)) => String::from_utf8_lossy(&b).into_owned(),
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                };
                dispatch_frame(&text, &p, &on_event);
            }
            mark_disconnected(&p, &c, &on_event);
        });
        Ok(Cdp {
            tx,
            pending,
            next: Arc::new(AtomicU64::new(1)),
            closed,
            detached: Arc::default(),
            nul_framed: false,
        })
    }

    /// Connect over Chrome's NUL-delimited (`\0`) `--remote-debugging-pipe` streams (`reader` receives
    /// responses/events from Chrome FD 4; `writer` sends commands to Chrome FD 3). Every event goes to
    /// `on_event`, called on the reader task in arrival order; it must not block.
    pub async fn connect_pipe<R, W>(
        reader: R,
        writer: W,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> Result<Cdp>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_pipe_with_limit(reader, writer, MAX_FRAME_BYTES, on_event)
    }

    fn connect_pipe_with_limit<R, W>(
        reader: R,
        mut writer: W,
        max_frame_bytes: usize,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> Result<Cdp>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let (close_tx, mut close_rx) = oneshot::channel::<()>();
        let writer_failed = Arc::new(Notify::new());

        let p_writer = pending.clone();
        let writer_failed_w = writer_failed.clone();
        tokio::spawn(async move {
            loop {
                let text = tokio::select! {
                    biased;
                    _ = &mut close_rx => break,
                    msg = rx.recv() => match msg {
                        Some(text) => text,
                        None => break,
                    },
                };
                if let Err(err) = validate_pipe_payload(&text) {
                    // Defense-in-depth: fail any matching command without writing corrupt bytes.
                    if let Some((_, reply)) = leading_id(&text).and_then(|id| p_writer.lock().unwrap().remove(&id)) {
                        let _ = reply.send(Err(err.to_string()));
                    }
                    continue;
                }
                let write_ok = tokio::select! {
                    biased;
                    _ = &mut close_rx => break,
                    res = write_pipe_frame(&mut writer, &text) => res.is_ok(),
                };
                if !write_ok {
                    // Signal the reader task so pending calls fail immediately even if
                    // the peer dropped FD 3 while leaving FD 4 open.
                    writer_failed_w.notify_one();
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });

        let (p_reader, c_reader) = (pending.clone(), closed.clone());
        let writer_failed_r = writer_failed;
        tokio::spawn(async move {
            let mut reader = BufReader::with_capacity(PIPE_READ_BUF_CAPACITY, reader);
            let mut buf = Vec::new();
            let notified = writer_failed_r.notified();
            tokio::pin!(notified);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut notified => break,
                    res = read_pipe_frame(&mut reader, &mut buf, max_frame_bytes) => match res {
                        Ok(PipeRead::Frame) => {
                            let text = String::from_utf8_lossy(&buf);
                            dispatch_frame(&text, &p_reader, &on_event);
                            if buf.capacity() > PIPE_SCRATCH_SHRINK_THRESHOLD {
                                buf = Vec::new();
                            }
                        }
                        Ok(PipeRead::Eof) | Ok(PipeRead::TooLarge) | Err(_) => break,
                    }
                }
            }
            let _ = close_tx.send(());
            mark_disconnected(&p_reader, &c_reader, &on_event);
        });

        Ok(Cdp {
            tx,
            pending,
            next: Arc::new(AtomicU64::new(1)),
            closed,
            detached: Arc::default(),
            nul_framed: true,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Send a command without waiting longer than `COMMAND_TIMEOUT`
    pub async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        self.call_within(session, method, params, COMMAND_TIMEOUT).await
    }

    pub async fn call_within(&self, session: Option<&str>, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let (id, rx) = self.send_id(session, method, params)?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => bail!("{method}: {e}"),
            Ok(Err(_)) => bail!("Browser connection closed"),
            Err(_) => {
                // Nobody waits for it any more
                self.pending.lock().unwrap().remove(&id);
                bail!("Browser response timed out ({method})")
            }
        }
    }

    /// A session went away: its waiting commands fail now, and later ones fail when sent
    pub fn session_detached(&self, session: &str) {
        {
            let mut d = self.detached.lock().unwrap();
            d.push_back(session.to_string());
            while d.len() > DETACHED_MEMORY {
                d.pop_front();
            }
        }
        let mut p = self.pending.lock().unwrap();
        let ids: Vec<u64> = p.iter().filter(|(_, (s, _))| s.as_deref() == Some(session)).map(|(id, _)| *id).collect();
        for id in ids {
            if let Some((_, reply)) = p.remove(&id) {
                let _ = reply.send(Err("Page or frame closed".into()));
            }
        }
    }

    /// Commands still waiting for an answer (tests)
    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// Send a command and return the receiver for its answer, for callers that race it against events (a dialog
    /// opened by a click blocks `Input.dispatchMouseEvent` until the dialog is handled)
    pub fn send(&self, session: Option<&str>, method: &str, params: Value) -> Result<oneshot::Receiver<Result<Value, String>>> {
        self.send_id(session, method, params).map(|(_, rx)| rx)
    }

    fn send_id(&self, session: Option<&str>, method: &str, params: Value) -> Result<(u64, oneshot::Receiver<Result<Value, String>>)> {
        if self.is_closed() {
            bail!("Browser connection closed");
        }
        if let Some(s) = session {
            if self.detached.lock().unwrap().iter().any(|d| d == s) {
                bail!("{method}: page or frame closed");
            }
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let payload = msg.to_string();
        if self.nul_framed {
            validate_pipe_payload(&payload)?;
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut p = self.pending.lock().unwrap();
            if self.is_closed() {
                bail!("Browser connection closed");
            }
            p.insert(id, (session.map(String::from), tx));
        }
        if self.tx.send(payload).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(anyhow!("Browser connection closed"));
        }
        Ok((id, rx))
    }

    /// Fire and forget (dialog auto-accept from the event handler)
    pub fn notify(&self, session: Option<&str>, method: &str, params: Value) {
        if let Ok(rx) = self.send(session, method, params) {
            drop(rx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_surrogates_are_replaced() {
        let ok = r#"{"a":"\ud83d\ude00 x"}"#;
        assert_eq!(sanitize_surrogates(ok), ok);
        let lone = r#"{"id":7,"result":{"t":"a\ud800b","u":"\udc00","v":"\\ud800"}}"#;
        let fixed = sanitize_surrogates(lone);
        let v: Value = serde_json::from_str(&fixed).unwrap();
        assert_eq!(v["result"]["t"], "a\u{FFFD}b");
        assert_eq!(v["result"]["u"], "\u{FFFD}");
        // An escaped backslash before "ud800" is plain text
        assert_eq!(v["result"]["v"], "\\ud800");
        assert!(serde_json::from_str::<Value>(lone).is_err());
        assert_eq!(leading_id(lone), Some(7));
        assert_eq!(leading_id(r#"{"method":"x"}"#), None);
    }
}

#[cfg(test)]
mod pipe_tests {
    use super::*;
    use std::io::Cursor;
    use tokio::io::DuplexStream;

    fn duplex_pipe_pair() -> (DuplexStream, DuplexStream, DuplexStream, DuplexStream) {
        let (client_to_peer, peer_from_client) = tokio::io::duplex(64 * 1024);
        let (peer_to_client, client_from_peer) = tokio::io::duplex(64 * 1024);
        (client_from_peer, client_to_peer, peer_from_client, peer_to_client)
    }

    async fn read_peer_json(reader: &mut BufReader<DuplexStream>) -> Value {
        let mut buf = Vec::new();
        let res = read_pipe_frame(reader, &mut buf, MAX_FRAME_BYTES).await.unwrap();
        assert!(matches!(res, PipeRead::Frame), "expected peer frame");
        serde_json::from_slice(&buf).unwrap()
    }

    async fn write_peer_frame(writer: &mut DuplexStream, payload: &[u8]) {
        writer.write_all(payload).await.unwrap();
        writer.write_all(&[0u8]).await.unwrap();
        writer.flush().await.unwrap();
    }

    #[tokio::test]
    async fn multiplexes_out_of_order_responses_and_session_events() {
        let (client_r, client_w, peer_r, mut peer_w) = duplex_pipe_pair();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let cdp = Cdp::connect_pipe(client_r, client_w, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .await
        .unwrap();

        let c1 = cdp.clone();
        let c2 = cdp.clone();
        let c3 = cdp.clone();
        let f1 = tokio::spawn(async move { c1.call(None, "Browser.getVersion", json!({})).await });
        let f2 = tokio::spawn(async move {
            c2.call(Some("sess-1"), "Page.navigate", json!({"url": "https://example.test"}))
                .await
        });
        let f3 = tokio::spawn(async move {
            c3.call(Some("sess-2"), "Runtime.evaluate", json!({"expression": "1+1"}))
                .await
        });

        let mut peer_reader = BufReader::new(peer_r);
        let mut by_method: HashMap<String, Value> = HashMap::new();
        for _ in 0..3 {
            let cmd = read_peer_json(&mut peer_reader).await;
            by_method.insert(cmd["method"].as_str().unwrap().to_string(), cmd);
        }

        let cmd1 = &by_method["Browser.getVersion"];
        let cmd2 = &by_method["Page.navigate"];
        let cmd3 = &by_method["Runtime.evaluate"];
        assert!(cmd1.get("sessionId").is_none());
        assert_eq!(cmd2["sessionId"], "sess-1");
        assert_eq!(cmd3["sessionId"], "sess-2");

        let id1 = cmd1["id"].as_u64().unwrap();
        let id2 = cmd2["id"].as_u64().unwrap();
        let id3 = cmd3["id"].as_u64().unwrap();

        // Interleave target-scoped event, out-of-order success, browser event, error, and final success.
        write_peer_frame(
            &mut peer_w,
            br#"{"method":"Page.frameNavigated","sessionId":"sess-1","params":{"frame":{"id":"F1"}}}"#,
        )
        .await;
        write_peer_frame(
            &mut peer_w,
            format!(r#"{{"id":{id3},"result":{{"result":{{"value":2}}}}}}"#).as_bytes(),
        )
        .await;
        write_peer_frame(
            &mut peer_w,
            br#"{"method":"Target.targetCreated","params":{"targetInfo":{"targetId":"T1"}}}"#,
        )
        .await;
        write_peer_frame(
            &mut peer_w,
            format!(r#"{{"id":{id2},"error":{{"code":-32000,"message":"Cannot navigate"}}}}"#).as_bytes(),
        )
        .await;
        write_peer_frame(
            &mut peer_w,
            format!(r#"{{"id":{id1},"result":{{"product":"Chrome/134.0.0.0"}}}}"#).as_bytes(),
        )
        .await;

        let r1 = f1.await.unwrap().unwrap();
        let r2 = f2.await.unwrap().unwrap_err();
        let r3 = f3.await.unwrap().unwrap();
        assert_eq!(r1["product"], "Chrome/134.0.0.0");
        assert!(r2.to_string().contains("Page.navigate: Cannot navigate"), "{r2}");
        assert_eq!(r3["result"]["value"], 2);
        assert_eq!(cdp.pending_count(), 0);

        let ev1 = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev1.method, "Page.frameNavigated");
        assert_eq!(ev1.session.as_deref(), Some("sess-1"));
        assert_eq!(ev1.params["frame"]["id"], "F1");
        assert_eq!(ev2.method, "Target.targetCreated");
        assert_eq!(ev2.session, None);
        assert_eq!(ev2.params["targetInfo"]["targetId"], "T1");
    }

    #[tokio::test]
    async fn handles_fragmented_coalesced_and_empty_frames() {
        let (client_r, client_w, peer_r, mut peer_w) = duplex_pipe_pair();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let cdp = Cdp::connect_pipe(client_r, client_w, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .await
        .unwrap();

        let rx1 = cdp.send(None, "Test.fragmented", json!({})).unwrap();
        let rx2 = cdp.send(None, "Test.coalescedA", json!({})).unwrap();
        let rx3 = cdp.send(None, "Test.coalescedB", json!({})).unwrap();

        let mut peer_reader = BufReader::new(peer_r);
        let id1 = read_peer_json(&mut peer_reader).await["id"].as_u64().unwrap();
        let id2 = read_peer_json(&mut peer_reader).await["id"].as_u64().unwrap();
        let id3 = read_peer_json(&mut peer_reader).await["id"].as_u64().unwrap();

        // Fragmented frame split across 3-byte chunks (splitting the 4-byte UTF-8 emoji across chunks).
        let fragmented = format!("{{\"id\":{id1},\"result\":{{\"emoji\":\"\u{1F600}\"}}}}\0");
        for chunk in fragmented.as_bytes().chunks(3) {
            peer_w.write_all(chunk).await.unwrap();
            peer_w.flush().await.unwrap();
            tokio::task::yield_now().await;
        }
        let res1 = tokio::time::timeout(Duration::from_secs(2), rx1)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(res1["emoji"], "\u{1F600}");

        // Coalesced frames mixed with leading, interior, and trailing empty NUL frames in one write.
        let mut coalesced = Vec::new();
        coalesced.extend_from_slice(b"\0\0");
        coalesced.extend_from_slice(br#"{"method":"Test.ev1","params":{"n":1}}"#);
        coalesced.push(0);
        coalesced.extend_from_slice(format!(r#"{{"id":{id2},"result":{{"v":"a"}}}}"#).as_bytes());
        coalesced.extend_from_slice(b"\0\0");
        coalesced.extend_from_slice(format!(r#"{{"id":{id3},"result":{{"v":"b"}}}}"#).as_bytes());
        coalesced.push(0);
        coalesced.extend_from_slice(br#"{"method":"Test.ev2","sessionId":"s9","params":{"n":2}}"#);
        coalesced.extend_from_slice(b"\0\0");
        peer_w.write_all(&coalesced).await.unwrap();
        peer_w.flush().await.unwrap();

        let res2 = tokio::time::timeout(Duration::from_secs(2), rx2)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let res3 = tokio::time::timeout(Duration::from_secs(2), rx3)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(res2["v"], "a");
        assert_eq!(res3["v"], "b");

        let ev1 = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev1.method, "Test.ev1");
        assert_eq!(ev2.method, "Test.ev2");
        assert_eq!(ev2.session.as_deref(), Some("s9"));
        assert!(!cdp.is_closed());
    }

    #[tokio::test]
    async fn sanitizes_lone_surrogates_and_recovers_malformed_json_by_leading_id() {
        let (client_r, client_w, peer_r, mut peer_w) = duplex_pipe_pair();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let cdp = Cdp::connect_pipe(client_r, client_w, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .await
        .unwrap();

        let mut peer_reader = BufReader::new(peer_r);

        // 1. Unpaired UTF-16 surrogates in both response and event are sanitized to U+FFFD.
        let c_surr = cdp.clone();
        let call_surr = tokio::spawn(async move { c_surr.call(None, "Page.getTitle", json!({})).await });
        let id1 = read_peer_json(&mut peer_reader).await["id"].as_u64().unwrap();
        write_peer_frame(
            &mut peer_w,
            format!(r#"{{"id":{id1},"result":{{"title":"a\ud800b\udc00c"}}}}"#).as_bytes(),
        )
        .await;
        write_peer_frame(
            &mut peer_w,
            br#"{"method":"Runtime.consoleAPICalled","sessionId":"s1","params":{"text":"x\ud800y"}}"#,
        )
        .await;

        let res1 = call_surr.await.unwrap().unwrap();
        assert_eq!(res1["title"], "a\u{FFFD}b\u{FFFD}c");
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.method, "Runtime.consoleAPICalled");
        assert_eq!(ev.params["text"], "x\u{FFFD}y");

        // 2. Malformed JSON with `"id": N` fails immediately via `leading_id` without waiting 30s.
        let c_bad = cdp.clone();
        let call_bad = tokio::spawn(async move {
            c_bad
                .call_within(None, "Runtime.evaluate", json!({}), Duration::from_secs(2))
                .await
        });
        let id2 = read_peer_json(&mut peer_reader).await["id"].as_u64().unwrap();
        write_peer_frame(&mut peer_w, format!(r#"{{"id":{id2},"result":{{broken"#).as_bytes()).await;

        let err = call_bad.await.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("Failed to parse browser response"),
            "unexpected error: {err}"
        );
        assert!(!cdp.is_closed());

        // 3. Subsequent valid commands continue to work on the same pipe.
        let c_ok = cdp.clone();
        let call_ok = tokio::spawn(async move { c_ok.call(None, "Browser.getVersion", json!({})).await });
        let id3 = read_peer_json(&mut peer_reader).await["id"].as_u64().unwrap();
        write_peer_frame(&mut peer_w, format!(r#"{{"id":{id3},"result":{{"ok":true}}}}"#).as_bytes()).await;
        assert_eq!(call_ok.await.unwrap().unwrap()["ok"], true);
    }

    #[tokio::test]
    async fn rejects_interior_nul_and_enforces_max_frame_size() {
        // 1. Direct frame writer rejects interior NUL without writing any bytes.
        let mut sink = Cursor::new(Vec::<u8>::new());
        let err = write_pipe_frame(&mut sink, "{\"a\":\"bad\0frame\"}")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("NUL"), "{err}");
        assert!(sink.into_inner().is_empty());

        // 2. Writer task defense-in-depth rejects raw interior NUL without corrupting the pipe,
        //    while JSON-escaped `\0` (`\u0000`) through `Cdp::call` succeeds cleanly.
        let (client_r, client_w, peer_r, mut peer_w) = duplex_pipe_pair();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let cdp = Cdp::connect_pipe_with_limit(client_r, client_w, 64, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .unwrap();

        let (bad_tx, bad_rx) = oneshot::channel();
        cdp.pending.lock().unwrap().insert(999, (None, bad_tx));
        cdp.tx
            .send("{\"id\":999,\"method\":\"Bad\0Method\"}".to_string())
            .unwrap();
        let bad_res = tokio::time::timeout(Duration::from_secs(2), bad_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(bad_res.unwrap_err().contains("NUL"));

        let c_good = cdp.clone();
        let good_task = tokio::spawn(async move {
            c_good
                .call(None, "Test.nulInJsonString", json!({"s": "a\0b"}))
                .await
        });
        let mut peer_reader = BufReader::new(peer_r);
        let received = read_peer_json(&mut peer_reader).await;
        assert_eq!(received["method"], "Test.nulInJsonString");
        assert_eq!(received["params"]["s"], "a\0b");
        let good_id = received["id"].as_u64().unwrap();

        // Exact 64-byte frame (at the inclusive limit) must succeed.
        let prefix = format!(r#"{{"id":{good_id},"result":{{"pad":""#);
        let suffix = r#""}}"#;
        let pad_len = 64 - prefix.len() - suffix.len();
        let exact_64 = format!("{prefix}{}{suffix}", "x".repeat(pad_len));
        assert_eq!(exact_64.len(), 64);
        write_peer_frame(&mut peer_w, exact_64.as_bytes()).await;
        let good_res = good_task.await.unwrap().unwrap();
        assert_eq!(good_res["pad"].as_str().unwrap().len(), pad_len);

        // 3. Oversized frame (> 64 bytes, even before any NUL terminator) closes transport cleanly.
        let pending_rx = cdp.send(None, "Test.afterOverflow", json!({})).unwrap();
        peer_w.write_all(&vec![b'a'; 65]).await.unwrap();
        peer_w.flush().await.unwrap();

        assert!(
            tokio::time::timeout(Duration::from_secs(2), pending_rx)
                .await
                .unwrap()
                .is_err(),
            "pending request must fail when oversized frame closes transport"
        );
        let disconnected = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(disconnected.method, "Yi.disconnected");
        assert!(cdp.is_closed());
        assert_eq!(cdp.pending_count(), 0);
    }

    #[tokio::test]
    async fn eof_marks_closed_clears_pending_and_emits_disconnected() {
        let (client_r, client_w, peer_r, mut peer_w) = duplex_pipe_pair();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let cdp = Cdp::connect_pipe(client_r, client_w, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .await
        .unwrap();

        // First verify session_detached works over pipe without closing the connection.
        let det_rx = cdp.send(Some("gone-sess"), "Page.reload", json!({})).unwrap();
        cdp.session_detached("gone-sess");
        assert_eq!(det_rx.await.unwrap().unwrap_err(), "Page or frame closed");
        let after_det = cdp.call(Some("gone-sess"), "Page.reload", json!({})).await;
        assert!(after_det.unwrap_err().to_string().contains("page or frame closed"));

        // Queue two pending commands, then drop the peer writer to trigger EOF.
        let rx_a = cdp.send(None, "Test.pendingA", json!({})).unwrap();
        let rx_b = cdp.send(Some("alive-sess"), "Test.pendingB", json!({})).unwrap();
        assert_eq!(cdp.pending_count(), 2);
        assert!(!cdp.is_closed());

        let mut peer_reader = BufReader::new(peer_r);
        for _ in 0..3 {
            let _ = read_peer_json(&mut peer_reader).await;
        }

        peer_w.shutdown().await.unwrap();
        drop(peer_w);

        assert!(tokio::time::timeout(Duration::from_secs(2), rx_a).await.unwrap().is_err());
        assert!(tokio::time::timeout(Duration::from_secs(2), rx_b).await.unwrap().is_err());

        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.method, "Yi.disconnected");
        assert_eq!(ev.params, Value::Null);
        assert_eq!(ev.session, None);
        assert!(cdp.is_closed());
        assert_eq!(cdp.pending_count(), 0);

        let err = cdp.call(None, "Test.afterClose", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("Browser connection closed"), "{err}");
    }

    #[tokio::test]
    async fn writer_broken_pipe_closes_transport_fails_pending_and_emits_disconnected_once() {
        let (client_r, client_w, peer_r, _peer_w) = duplex_pipe_pair();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let cdp = Cdp::connect_pipe(client_r, client_w, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .await
        .unwrap();

        // Send one in-flight command that reaches the peer and sits waiting in `pending`.
        let rx_in_flight = cdp.send(None, "Test.inFlight", json!({})).unwrap();
        let mut peer_reader = BufReader::new(peer_r);
        let cmd = read_peer_json(&mut peer_reader).await;
        assert_eq!(cmd["method"], "Test.inFlight");

        // Drop ONLY the peer read end (simulating FD 3 BrokenPipe while FD 4 `_peer_w` stays open).
        drop(peer_reader);

        let c_trigger = cdp.clone();
        let call_trigger = tokio::spawn(async move {
            c_trigger
                .call_within(None, "Test.triggersBrokenPipe", json!({}), Duration::from_secs(2))
                .await
        });

        // Both the already in-flight command and the triggering command must fail promptly.
        assert!(
            tokio::time::timeout(Duration::from_secs(2), rx_in_flight)
                .await
                .unwrap()
                .is_err(),
            "in-flight pending command must fail immediately on writer BrokenPipe"
        );
        let err = call_trigger.await.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("Browser connection closed"),
            "unexpected error: {err}"
        );

        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.method, "Yi.disconnected");
        assert!(cdp.is_closed());
        assert_eq!(cdp.pending_count(), 0);

        // Drop `_peer_w` as well; reader already exited so channel closes with no second event.
        drop(_peer_w);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
                .await
                .unwrap()
                .is_none(),
            "Yi.disconnected must be emitted at most once"
        );
    }

    #[tokio::test]
    async fn reader_eof_unblocks_full_pipe_writer_and_keeps_pending_empty() {
        use tokio::io::AsyncReadExt;

        // Tiny client->peer buffer so a large outbound command blocks inside `write_pipe_frame`.
        let (client_w, mut peer_r) = tokio::io::duplex(32);
        let (mut peer_w, client_r) = tokio::io::duplex(64 * 1024);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let cdp = Cdp::connect_pipe(client_r, client_w, move |ev| {
            let _ = ev_tx.send(ev);
        })
        .await
        .unwrap();

        let rx = cdp
            .send(None, "Test.blockedWrite", json!({"pad": "x".repeat(512)}))
            .unwrap();
        // Give the writer task a turn to fill the 32-byte duplex buffer and park inside `write_all`.
        tokio::task::yield_now().await;

        // Close peer->client (EOF on reader) while `cdp` is still alive and `peer_r` is unread.
        peer_w.shutdown().await.unwrap();
        drop(peer_w);

        assert!(tokio::time::timeout(Duration::from_secs(2), rx).await.unwrap().is_err());
        let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.method, "Yi.disconnected");
        assert!(cdp.is_closed());
        assert_eq!(cdp.pending_count(), 0);

        // Writer must unblock via `close_rx` and shut down `client_w`, so draining `peer_r` reaches EOF
        // even while `cdp` is still held alive.
        let mut drained = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), peer_r.read_to_end(&mut drained))
            .await
            .expect("writer task must unblock and close pipe on reader EOF")
            .unwrap();
        assert!(cdp.is_closed());
    }
}
