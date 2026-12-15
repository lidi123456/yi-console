//! Per-request cancellation primitives keyed by `(connection_id, request_id)`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Lightweight async cancellation token backed by `tokio::sync::watch`.
#[derive(Clone, Debug)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut rx = self.rx.clone();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

type InFlightKey = (String, String);

/// Tracks in-flight capability requests so `notifications/cancelled` cancels only the targeted
/// request, and a client disconnect cancels all waits on that connection without stopping sessions.
#[derive(Default)]
pub struct InFlightCancelRegistry {
    entries: Arc<Mutex<HashMap<InFlightKey, CancelToken>>>,
}

pub struct InFlightCancelGuard {
    entries: Arc<Mutex<HashMap<InFlightKey, CancelToken>>>,
    key: InFlightKey,
    pub token: CancelToken,
}

impl Drop for InFlightCancelGuard {
    fn drop(&mut self) {
        self.entries.lock().unwrap().remove(&self.key);
    }
}

impl InFlightCancelRegistry {
    pub fn register(&self, connection_id: &str, request_id: &str) -> InFlightCancelGuard {
        let key = (connection_id.to_string(), request_id.to_string());
        let token = CancelToken::new();
        self.entries.lock().unwrap().insert(key.clone(), token.clone());
        InFlightCancelGuard {
            entries: self.entries.clone(),
            key,
            token,
        }
    }

    pub fn cancel_one(&self, connection_id: &str, request_id: &str) -> bool {
        let key = (connection_id.to_string(), request_id.to_string());
        if let Some(tok) = self.entries.lock().unwrap().remove(&key) {
            tok.cancel();
            true
        } else {
            false
        }
    }

    pub fn cancel_connection(&self, connection_id: &str) -> usize {
        let mut map = self.entries.lock().unwrap();
        let keys: Vec<InFlightKey> = map
            .keys()
            .filter(|(cid, _)| cid == connection_id)
            .cloned()
            .collect();
        let count = keys.len();
        for k in keys {
            if let Some(tok) = map.remove(&k) {
                tok.cancel();
            }
        }
        count
    }
}
