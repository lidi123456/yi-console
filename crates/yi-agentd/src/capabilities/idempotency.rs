//! Lean single-flight idempotency for local capability invocations:
//! - In-memory per-key mutex (`Notify`) coalesces concurrent identical requests so only one executes.
//! - SQLite caches completed results (`capability_idempotency`) with canonical argument hash validation.

use super::cancel::CancelToken;
use crate::hub::Hub;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

type IdemKey = (String, String, String);

/// Deterministic canonical JSON SHA-256 digest (recursively sorted object keys).
pub fn canonical_args_hash(val: &Value) -> String {
    let mut hasher = Sha256::new();
    hash_canonical_value(&mut hasher, val);
    format!("{:x}", hasher.finalize())
}

fn hash_canonical_value(hasher: &mut Sha256, val: &Value) {
    match val {
        Value::Null => hasher.update(b"null"),
        Value::Bool(true) => hasher.update(b"true"),
        Value::Bool(false) => hasher.update(b"false"),
        Value::Number(n) => {
            hasher.update(b"num:");
            hasher.update(n.to_string().as_bytes());
        }
        Value::String(s) => {
            hasher.update(b"str:");
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
        Value::Array(arr) => {
            hasher.update(b"arr:[");
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    hasher.update(b",");
                }
                hash_canonical_value(hasher, item);
            }
            hasher.update(b"]");
        }
        Value::Object(map) => {
            hasher.update(b"obj:{");
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    hasher.update(b",");
                }
                hasher.update((k.len() as u64).to_le_bytes());
                hasher.update(k.as_bytes());
                hasher.update(b":");
                hash_canonical_value(hasher, &map[*k]);
            }
            hasher.update(b"}");
        }
    }
}

/// Extract and validate an optional `idempotencyKey` from arguments, returning the stripped args.
pub fn extract_idempotency_key(args: &Value) -> Result<(Option<String>, Value), String> {
    let mut cleaned = args.clone();
    let Some(obj) = cleaned.as_object_mut() else {
        return Ok((None, cleaned));
    };
    let Some(raw) = obj.remove("idempotencyKey") else {
        return Ok((None, cleaned));
    };
    if raw.is_null() {
        return Ok((None, cleaned));
    }
    let Some(s) = raw.as_str().map(str::trim) else {
        return Err("`idempotencyKey` must be a non-empty string (<= 128 chars)".into());
    };
    if s.is_empty() || s.len() > 128 || s.bytes().any(|b| b.is_ascii_control()) {
        return Err("`idempotencyKey` must be 1..=128 printable characters".into());
    }
    Ok((Some(s.to_string()), cleaned))
}

#[derive(Default)]
pub struct IdempotencyCoordinator {
    live: Arc<Mutex<HashMap<IdemKey, Arc<Notify>>>>,
}

pub enum IdempotencyDecision {
    /// Caller holds exclusive in-memory execution ownership for this key.
    Execute(IdempotencyLease),
    /// Identical request already succeeded; replay the cached response.
    Replay(Value),
    /// Same key was previously used with different canonical arguments.
    Conflict(String),
    /// Caller was cancelled while awaiting an in-flight sibling.
    Cancelled,
}

pub struct ExecutionGuard {
    live: Arc<Mutex<HashMap<IdemKey, Arc<Notify>>>>,
    key: IdemKey,
}

impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        if let Some(n) = self.live.lock().unwrap().remove(&self.key) {
            n.notify_waiters();
        }
    }
}

pub struct IdempotencyLease {
    hub: Arc<Hub>,
    req_hash: String,
    guard: ExecutionGuard,
}

impl IdempotencyLease {
    pub fn request_hash(&self) -> &str {
        &self.req_hash
    }

    /// Cache the completed response in SQLite and release the single-flight lock to wake waiters.
    pub fn complete(self, response: &Value) {
        let json = serde_json::to_string(response).unwrap_or_default();
        if let Err(e) = self.hub.store.put_idempotency(
            &self.guard.key.0,
            &self.guard.key.1,
            &self.guard.key.2,
            &self.req_hash,
            &json,
            crate::util::now_ms(),
        ) {
            crate::warn!(
                "failed to cache idempotency result {}/{}/{}: {e}",
                self.guard.key.0,
                self.guard.key.1,
                self.guard.key.2
            );
        }
        drop(self.guard);
    }
}

impl IdempotencyCoordinator {
    async fn acquire_slot(
        &self,
        key: IdemKey,
        cancel: Option<&CancelToken>,
    ) -> Option<ExecutionGuard> {
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return None;
            }
            let candidate = Arc::new(Notify::new());
            let existing = {
                let mut map = self.live.lock().unwrap();
                if let Some(n) = map.get(&key) {
                    Some(n.clone())
                } else {
                    map.insert(key.clone(), candidate);
                    None
                }
            };
            if let Some(wait) = existing {
                let notified = wait.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let still_live = self
                    .live
                    .lock()
                    .unwrap()
                    .get(&key)
                    .is_some_and(|n| Arc::ptr_eq(n, &wait));
                if !still_live {
                    continue;
                }
                match cancel {
                    Some(tok) => tokio::select! {
                        _ = &mut notified => continue,
                        _ = tok.cancelled() => return None,
                    },
                    None => {
                        notified.await;
                        continue;
                    }
                }
            }
            return Some(ExecutionGuard {
                live: self.live.clone(),
                key,
            });
        }
    }

    /// Acquire exclusive in-memory single-flight ownership for `(principal_id, action, key)`.
    /// Used while executing an approved confirmation so concurrent retries wait and replay its result.
    pub async fn acquire_execution(
        &self,
        principal_id: &str,
        action: &str,
        idempotency_key: &str,
    ) -> ExecutionGuard {
        let key = (
            principal_id.to_string(),
            action.to_string(),
            idempotency_key.to_string(),
        );
        self.acquire_slot(key, None)
            .await
            .expect("uncancellable acquire_slot always returns a guard")
    }

    pub async fn begin(
        &self,
        hub: &Arc<Hub>,
        principal_id: &str,
        action: &str,
        idempotency_key: &str,
        canonical_args: &Value,
        cancel: &CancelToken,
    ) -> anyhow::Result<IdempotencyDecision> {
        let req_hash = canonical_args_hash(canonical_args);
        let key = (
            principal_id.to_string(),
            action.to_string(),
            idempotency_key.to_string(),
        );
        let Some(guard) = self.acquire_slot(key, Some(cancel)).await else {
            return Ok(IdempotencyDecision::Cancelled);
        };

        if let Some(rec) = hub.store.get_idempotency(principal_id, action, idempotency_key)? {
            if rec.request_hash != req_hash {
                return Ok(IdempotencyDecision::Conflict(format!(
                    "Idempotency key `{idempotency_key}` was already used for `{action}` with different arguments"
                )));
            }
            if let Ok(val) = serde_json::from_str::<Value>(&rec.response_json) {
                return Ok(IdempotencyDecision::Replay(val));
            }
        }

        Ok(IdempotencyDecision::Execute(IdempotencyLease {
            hub: hub.clone(),
            req_hash,
            guard,
        }))
    }
}
