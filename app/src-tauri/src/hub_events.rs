//! Coalescing event emitter from `ClientHub` to the main Tauri webview.
//!
//! On Windows, Tauri `emit()` invokes WebView2 `ExecuteScript` on every registered webview (including parked
//! `webtab-*` child webviews). High-frequency unbatched streaming deltas and PTY chunks trigger WebView2
//! `ExecuteScript` memory growth over long runs. This batcher:
//! 1. Targets only the `"main"` webview (`emit_to("main", ...)`).
//! 2. Uses a leading+trailing coalescing window (32 ms) for high-frequency streaming events (`assistant_delta`,
//!    `thinking_delta`, `pty.output`), merging consecutive deltas per `(hostId, sessionId, kind, id)` and
//!    concatenating consecutive `pty.output` chunks per `(hostId, sessionId)`.
//! 3. Flushes immediately in FIFO order whenever a non-streaming event arrives (zero extra latency for turn end,
//!    status updates, notifications, or RPC side effects, and strict ordering across barriers).

use base64::Engine;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FLUSH_WINDOW: Duration = Duration::from_millis(32);
const MAX_BATCH_ITEMS: usize = 64;
const MAX_MERGED_PTY_BYTES: usize = 256 * 1024;
const MAX_MERGED_DELTA_BYTES: usize = 256 * 1024;

#[derive(Debug)]
enum PendingItem {
    Delta {
        host_id: String,
        session_id: String,
        kind: &'static str,
        id: String,
        delta: String,
        ts: i64,
        after_seq: Option<i64>,
        delta_seq_start: Option<u64>,
        delta_seq: Option<u64>,
    },
    Pty {
        host_id: String,
        session_id: String,
        raw: Vec<u8>,
    },
    Raw(Value),
}

impl PendingItem {
    fn same_session(&self, host_id: &str, session_id: &str) -> bool {
        match self {
            Self::Delta { host_id: h, session_id: s, .. } | Self::Pty { host_id: h, session_id: s, .. } => {
                h == host_id && s == session_id
            }
            Self::Raw(v) => {
                v["hostId"].as_str() == Some(host_id)
                    && (v["params"]["sessionId"].as_str() == Some(session_id)
                        || v["params"]["id"].as_str() == Some(session_id))
            }
        }
    }

    fn into_value(self) -> Value {
        match self {
            Self::Delta {
                host_id,
                session_id,
                kind,
                id,
                delta,
                ts,
                after_seq,
                delta_seq_start,
                delta_seq,
            } => {
                let mut ev = serde_json::json!({
                    "seq": 0,
                    "ts": ts,
                    "kind": kind,
                    "id": id,
                    "delta": delta,
                });
                if let Some(a) = after_seq {
                    ev["afterSeq"] = serde_json::json!(a);
                }
                if let Some(end) = delta_seq {
                    ev["deltaSeq"] = serde_json::json!(end);
                    if let Some(start) = delta_seq_start.filter(|&s| s != end) {
                        ev["deltaSeqStart"] = serde_json::json!(start);
                    }
                }
                serde_json::json!({
                    "type": "notification",
                    "hostId": host_id,
                    "method": "session.event",
                    "params": {
                        "sessionId": session_id,
                        "event": ev,
                    }
                })
            }
            Self::Pty {
                host_id,
                session_id,
                raw,
            } => serde_json::json!({
                "type": "notification",
                "hostId": host_id,
                "method": "pty.output",
                "params": {
                    "sessionId": session_id,
                    "data": base64::engine::general_purpose::STANDARD.encode(raw),
                }
            }),
            Self::Raw(v) => v,
        }
    }
}

enum Classified {
    Delta {
        host_id: String,
        session_id: String,
        kind: &'static str,
        id: String,
        delta: String,
        ts: i64,
        after_seq: Option<i64>,
        delta_seq: Option<u64>,
    },
    Pty {
        host_id: String,
        session_id: String,
        raw: Vec<u8>,
    },
    Raw(Value),
}

fn classify(v: Value) -> Classified {
    if v["type"].as_str() == Some("notification") {
        if let (Some(host_id), Some(method)) = (v["hostId"].as_str(), v["method"].as_str()) {
            if method == "session.event" {
                let ev = &v["params"]["event"];
                let kind = match ev["kind"].as_str() {
                    Some("assistant_delta") => Some("assistant_delta"),
                    Some("thinking_delta") => Some("thinking_delta"),
                    _ => None,
                };
                if let (Some(kind), Some(session_id), Some(id), Some(delta)) = (
                    kind,
                    v["params"]["sessionId"].as_str(),
                    ev["id"].as_str(),
                    ev["delta"].as_str(),
                ) {
                    if ev["seq"].as_i64().unwrap_or(0) == 0 {
                        return Classified::Delta {
                            host_id: host_id.to_string(),
                            session_id: session_id.to_string(),
                            kind,
                            id: id.to_string(),
                            delta: delta.to_string(),
                            ts: ev["ts"].as_i64().unwrap_or(0),
                            after_seq: ev["afterSeq"].as_i64(),
                            delta_seq: ev["deltaSeq"].as_u64(),
                        };
                    }
                }
            } else if method == "pty.output" {
                if let (Some(session_id), Some(data)) = (
                    v["params"]["sessionId"].as_str(),
                    v["params"]["data"].as_str(),
                ) {
                    if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(data.as_bytes()) {
                        return Classified::Pty {
                            host_id: host_id.to_string(),
                            session_id: session_id.to_string(),
                            raw,
                        };
                    }
                }
            }
        }
    }
    Classified::Raw(v)
}

#[derive(Default)]
struct QueueState {
    items: Vec<PendingItem>,
    last_flush: Option<Instant>,
    timer_armed: bool,
}

impl QueueState {
    /// Push an event into the queue, coalescing with matching trailing streaming entries.
    /// Returns `true` if the queue should be flushed immediately.
    fn push(&mut self, v: Value, now: Instant) -> bool {
        let was_empty = self.items.is_empty();
        let idle_enough = self
            .last_flush
            .is_none_or(|t| now.saturating_duration_since(t) >= FLUSH_WINDOW);

        match classify(v) {
            Classified::Delta {
                host_id,
                session_id,
                kind,
                id,
                delta,
                ts,
                after_seq,
                delta_seq,
            } => {
                // Scan backwards for the same (host, session, kind). Another kind (e.g. thinking_delta vs
                // assistant_delta) may be crossed, while any same-kind delta with a different id, after_seq,
                // or non-contiguous delta_seq acts as a strict FIFO ordering barrier.
                let mut merged = false;
                let mut hit_cap = false;
                for item in self.items.iter_mut().rev() {
                    match item {
                        PendingItem::Delta {
                            host_id: h,
                            session_id: s,
                            kind: k,
                            id: eid,
                            delta: buf,
                            ts: prev_ts,
                            after_seq: prev_after_seq,
                            delta_seq: prev_delta_seq,
                            ..
                        } if *h == host_id && *s == session_id => {
                            if *k == kind {
                                let seq_contiguous = match (*prev_delta_seq, delta_seq) {
                                    (None, None) => true,
                                    (Some(prev_end), Some(next)) => next == prev_end.saturating_add(1),
                                    _ => false,
                                };
                                if *eid == id && *prev_after_seq == after_seq && seq_contiguous {
                                    if buf.len() + delta.len() <= MAX_MERGED_DELTA_BYTES {
                                        buf.push_str(&delta);
                                        if *prev_ts == 0 || (ts > 0 && ts < *prev_ts) {
                                            *prev_ts = ts;
                                        }
                                        *prev_delta_seq = delta_seq;
                                        merged = true;
                                    } else {
                                        hit_cap = true;
                                    }
                                }
                                break;
                            }
                        }
                        other if other.same_session(&host_id, &session_id) => break,
                        _ => {}
                    }
                }
                if !merged {
                    self.items.push(PendingItem::Delta {
                        host_id,
                        session_id,
                        kind,
                        id,
                        delta,
                        ts,
                        after_seq,
                        delta_seq_start: delta_seq,
                        delta_seq,
                    });
                }
                hit_cap || self.items.len() >= MAX_BATCH_ITEMS || (was_empty && idle_enough)
            }
            Classified::Pty {
                host_id,
                session_id,
                raw,
            } => {
                let mut merged = false;
                let mut hit_cap = false;
                for item in self.items.iter_mut().rev() {
                    match item {
                        PendingItem::Pty {
                            host_id: h,
                            session_id: s,
                            raw: buf,
                        } if *h == host_id && *s == session_id => {
                            if buf.len() + raw.len() <= MAX_MERGED_PTY_BYTES {
                                buf.extend_from_slice(&raw);
                                merged = true;
                            } else {
                                hit_cap = true;
                            }
                            break;
                        }
                        other if other.same_session(&host_id, &session_id) => break,
                        _ => {}
                    }
                }
                if !merged {
                    self.items.push(PendingItem::Pty {
                        host_id,
                        session_id,
                        raw,
                    });
                }
                hit_cap || self.items.len() >= MAX_BATCH_ITEMS || (was_empty && idle_enough)
            }
            Classified::Raw(raw_val) => {
                self.items.push(PendingItem::Raw(raw_val));
                true
            }
        }
    }

    fn drain(&mut self, now: Instant) -> Vec<Value> {
        if self.items.is_empty() {
            return Vec::new();
        }
        self.last_flush = Some(now);
        std::mem::take(&mut self.items)
            .into_iter()
            .map(PendingItem::into_value)
            .collect()
    }
}

fn enqueue_and_flush(
    state: &Arc<Mutex<QueueState>>,
    tx: &tokio::sync::mpsc::UnboundedSender<Vec<Value>>,
    v: Value,
) -> bool {
    let now = Instant::now();
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    let flush_now = g.push(v, now);
    if flush_now {
        let batch = g.drain(now);
        if !batch.is_empty() {
            // Send while holding `g` so immediate flushes and timer flushes enter the single-consumer
            // FIFO channel in the exact order they drained `QueueState`.
            let _ = tx.send(batch);
        }
        false
    } else if !g.timer_armed {
        g.timer_armed = true;
        true
    } else {
        false
    }
}

fn flush_on_timer(
    state: &Arc<Mutex<QueueState>>,
    tx: &tokio::sync::mpsc::UnboundedSender<Vec<Value>>,
) {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.timer_armed = false;
    let batch = g.drain(Instant::now());
    if !batch.is_empty() {
        let _ = tx.send(batch);
    }
}

/// Build a `ClientHub` event sink that batches high-frequency streaming events and emits exclusively to `"main"`.
pub fn make_main_sink(app: tauri::AppHandle) -> yi_client::Sink {
    use tauri::Emitter;
    let state = Arc::new(Mutex::new(QueueState::default()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<Value>>();

    let emit_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(mut batch) = rx.recv().await {
            if batch.is_empty() {
                continue;
            }
            if batch.len() == 1 {
                let _ = emit_handle.emit_to("main", "hub-event", batch.pop().unwrap());
            } else {
                let _ = emit_handle.emit_to("main", "hub-events", batch);
            }
        }
    });

    Arc::new(move |v: Value| {
        if enqueue_and_flush(&state, &tx, v) {
            let st = state.clone();
            let tx2 = tx.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(FLUSH_WINDOW).await;
                flush_on_timer(&st, &tx2);
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delta(host: &str, sid: &str, kind: &str, id: &str, text: &str, ts: i64) -> Value {
        json!({
            "type": "notification",
            "hostId": host,
            "method": "session.event",
            "params": {
                "sessionId": sid,
                "event": { "seq": 0, "ts": ts, "kind": kind, "id": id, "delta": text }
            }
        })
    }

    fn pty(host: &str, sid: &str, bytes: &[u8]) -> Value {
        json!({
            "type": "notification",
            "hostId": host,
            "method": "pty.output",
            "params": {
                "sessionId": sid,
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
            }
        })
    }

    #[test]
    fn coalesces_trailing_deltas_and_flushes_in_order_on_final_event() {
        let mut q = QueueState::default();
        let t0 = Instant::now();

        // Leading edge flushes immediately when idle
        assert!(q.push(delta("h1", "s1", "assistant_delta", "m1", "A", 1), t0));
        let b0 = q.drain(t0);
        assert_eq!(b0.len(), 1);
        assert_eq!(b0[0]["params"]["event"]["delta"], "A");

        // Subsequent tokens within FLUSH_WINDOW coalesce into one entry
        let t1 = t0 + Duration::from_millis(5);
        assert!(!q.push(delta("h1", "s1", "assistant_delta", "m1", "B", 2), t1));
        assert!(!q.push(delta("h1", "s1", "assistant_delta", "m1", "C", 3), t1));
        assert!(!q.push(delta("h1", "s1", "thinking_delta", "t1", "x", 4), t1));
        assert!(!q.push(delta("h1", "s1", "thinking_delta", "t1", "y", 5), t1));

        // Final assistant_text flushes immediately with deltas strictly ahead of it
        let final_ev = json!({
            "type": "notification",
            "hostId": "h1",
            "method": "session.event",
            "params": {
                "sessionId": "s1",
                "event": { "seq": 10, "ts": 6, "kind": "assistant_text", "id": "m1", "text": "ABC" }
            }
        });
        assert!(q.push(final_ev, t1));
        let b1 = q.drain(t1);
        assert_eq!(b1.len(), 3);
        assert_eq!(b1[0]["params"]["event"]["kind"], "assistant_delta");
        assert_eq!(b1[0]["params"]["event"]["delta"], "BC");
        assert_eq!(b1[1]["params"]["event"]["kind"], "thinking_delta");
        assert_eq!(b1[1]["params"]["event"]["delta"], "xy");
        assert_eq!(b1[2]["params"]["event"]["kind"], "assistant_text");
    }

    #[test]
    fn concatenates_consecutive_pty_chunks_and_respects_session_isolation() {
        let mut q = QueueState::default();
        let t0 = Instant::now();
        q.last_flush = Some(t0);

        let t1 = t0 + Duration::from_millis(5);
        assert!(!q.push(pty("h1", "s1", b"hel"), t1));
        assert!(!q.push(pty("h1", "s2", b"foo"), t1));
        assert!(!q.push(pty("h1", "s1", b"lo!"), t1));

        let b = q.drain(t1);
        assert_eq!(b.len(), 2);
        let d1 = base64::engine::general_purpose::STANDARD
            .decode(b[0]["params"]["data"].as_str().unwrap())
            .unwrap();
        let d2 = base64::engine::general_purpose::STANDARD
            .decode(b[1]["params"]["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(d1, b"hello!");
        assert_eq!(d2, b"foo");
    }

    #[test]
    fn timer_and_immediate_flushes_stay_strictly_fifo_on_channel() {
        let state = Arc::new(Mutex::new(QueueState::default()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<Value>>();

        // Leading delta flushes immediately into the FIFO channel
        assert!(!enqueue_and_flush(&state, &tx, delta("h1", "s1", "assistant_delta", "m1", "A", 1)));
        // Trailing delta within FLUSH_WINDOW arms the timer without emitting yet
        assert!(enqueue_and_flush(&state, &tx, delta("h1", "s1", "assistant_delta", "m1", "B", 2)));
        assert!(!enqueue_and_flush(&state, &tx, delta("h1", "s1", "assistant_delta", "m1", "C", 3)));

        // Simulated timer drain sends coalesced delta into the channel while holding the state lock
        flush_on_timer(&state, &tx);

        // Final assistant_text barrier immediately after timer drain must appear strictly after BC
        let final_ev = json!({
            "type": "notification",
            "hostId": "h1",
            "method": "session.event",
            "params": {
                "sessionId": "s1",
                "event": { "seq": 10, "ts": 4, "kind": "assistant_text", "id": "m1", "text": "ABC" }
            }
        });
        assert!(!enqueue_and_flush(&state, &tx, final_ev));

        let b0 = rx.try_recv().unwrap();
        let b1 = rx.try_recv().unwrap();
        let b2 = rx.try_recv().unwrap();
        assert!(rx.try_recv().is_err());

        assert_eq!(b0[0]["params"]["event"]["delta"], "A");
        assert_eq!(b1[0]["params"]["event"]["delta"], "BC");
        assert_eq!(b2[0]["params"]["event"]["kind"], "assistant_text");
    }

    #[test]
    fn preserves_after_seq_and_splits_coalescing_across_after_seq_boundaries() {
        let mut q = QueueState::default();
        let t0 = Instant::now();
        q.last_flush = Some(t0);
        let t1 = t0 + Duration::from_millis(5);

        let d = |text: &str, ts: i64, after_seq: i64| {
            json!({
                "type": "notification",
                "hostId": "h1",
                "method": "session.event",
                "params": {
                    "sessionId": "s1",
                    "event": { "seq": 0, "ts": ts, "kind": "assistant_delta", "id": "m1", "delta": text, "afterSeq": after_seq }
                }
            })
        };

        assert!(!q.push(d("A", 1, 10), t1));
        assert!(!q.push(d("B", 2, 10), t1));
        assert!(!q.push(d("C", 3, 12), t1));

        let b = q.drain(t1);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0]["params"]["event"]["delta"], "AB");
        assert_eq!(b[0]["params"]["event"]["afterSeq"], 10);
        assert_eq!(b[1]["params"]["event"]["delta"], "C");
        assert_eq!(b[1]["params"]["event"]["afterSeq"], 12);
    }

    #[test]
    fn preserves_fifo_across_same_kind_id_and_after_seq_barriers_and_tracks_delta_seq_ranges() {
        let mut q = QueueState::default();
        let t0 = Instant::now();
        q.last_flush = Some(t0);
        let t1 = t0 + Duration::from_millis(5);

        let d = |kind: &str, id: &str, text: &str, ts: i64, after_seq: i64, delta_seq: u64| {
            json!({
                "type": "notification",
                "hostId": "h1",
                "method": "session.event",
                "params": {
                    "sessionId": "s1",
                    "event": {
                        "seq": 0,
                        "ts": ts,
                        "kind": kind,
                        "id": id,
                        "delta": text,
                        "afterSeq": after_seq,
                        "deltaSeq": delta_seq,
                    }
                }
            })
        };

        // Contiguous m1 chunks 1..2 coalesce with deltaSeqStart=1, deltaSeq=2 and earliest ts=100;
        // interleaved thinking_delta does NOT block m1 coalescing across different kinds.
        assert!(!q.push(d("assistant_delta", "m1", "A", 100, 10, 1), t1));
        assert!(!q.push(d("thinking_delta", "t1", "x", 105, 10, 1), t1));
        assert!(!q.push(d("assistant_delta", "m1", "B", 110, 10, 2), t1));
        // Same-kind m2 acts as a strict FIFO barrier so a subsequent m1 is NOT merged before m2.
        assert!(!q.push(d("assistant_delta", "m2", "M", 120, 10, 1), t1));
        assert!(!q.push(d("assistant_delta", "m1", "C", 130, 10, 3), t1));
        // Non-contiguous deltaSeq gap (3 -> 5) is NOT merged; contiguous 5 -> 6 merges into [5..6].
        assert!(!q.push(d("assistant_delta", "m1", "E", 140, 10, 5), t1));
        assert!(!q.push(d("assistant_delta", "m1", "F", 150, 10, 6), t1));

        let b = q.drain(t1);
        assert_eq!(b.len(), 5);
        assert_eq!(b[0]["params"]["event"]["id"], "m1");
        assert_eq!(b[0]["params"]["event"]["delta"], "AB");
        assert_eq!(b[0]["params"]["event"]["ts"], 100);
        assert_eq!(b[0]["params"]["event"]["deltaSeqStart"], 1);
        assert_eq!(b[0]["params"]["event"]["deltaSeq"], 2);

        assert_eq!(b[1]["params"]["event"]["kind"], "thinking_delta");
        assert_eq!(b[1]["params"]["event"]["deltaSeq"], 1);
        assert!(b[1]["params"]["event"].get("deltaSeqStart").is_none());

        assert_eq!(b[2]["params"]["event"]["id"], "m2");
        assert_eq!(b[2]["params"]["event"]["delta"], "M");
        assert_eq!(b[2]["params"]["event"]["deltaSeq"], 1);

        assert_eq!(b[3]["params"]["event"]["id"], "m1");
        assert_eq!(b[3]["params"]["event"]["delta"], "C");
        assert_eq!(b[3]["params"]["event"]["deltaSeq"], 3);
        assert!(b[3]["params"]["event"].get("deltaSeqStart").is_none());

        assert_eq!(b[4]["params"]["event"]["id"], "m1");
        assert_eq!(b[4]["params"]["event"]["delta"], "EF");
        assert_eq!(b[4]["params"]["event"]["deltaSeqStart"], 5);
        assert_eq!(b[4]["params"]["event"]["deltaSeq"], 6);
    }
}
