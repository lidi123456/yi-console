//! Multi-agent collaboration orchestration service (`Run -> Task -> Attempt`).
//!
//! Protocol-agnostic service shared by in-session `yi_console` and standalone external MCP.
//! Maintains the authoritative daemon-side state machine, generational Attempt isolation,
//! cursor-based event notifications for `collab.wait`, and safe worktree lifecycle controls.

mod apply;
mod lifecycle;
mod spawn;
mod state;
pub mod types;
mod wait;

#[cfg(test)]
mod tests;

pub use spawn::{RetryTaskInput, SpawnWorkerInput};
pub use wait::WaitInput;

use crate::capabilities::CallerContext;
use crate::hub::Hub;
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock, Weak};
use tokio::sync::broadcast;
use types::*;

/// Maximum concurrent active Workers per coordinator principal.
pub const MAX_ACTIVE_WORKERS_PER_COORDINATOR: usize = 6;

const EVENT_LOG_CAPACITY: usize = 512;

#[derive(Debug, Clone)]
pub(super) struct ActiveAttemptRef {
    pub run_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub principal_id: String,
}

pub struct CollabManager {
    pub(super) events_tx: broadcast::Sender<CollabEvent>,
    pub(super) event_log: Mutex<VecDeque<CollabEvent>>,
    pub(super) next_seq: AtomicU64,
    pub(super) active_by_session: RwLock<HashMap<String, ActiveAttemptRef>>,
    /// Serializes state-machine mutations across hooks and MCP calls.
    pub(super) state_lock: Mutex<()>,
    /// Weak handle to owning `Hub` for non-blocking `notifyParent` auto-wakeups.
    pub(super) hub_ref: OnceLock<Weak<Hub>>,
}

impl Default for CollabManager {
    fn default() -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            events_tx,
            event_log: Mutex::new(VecDeque::with_capacity(EVENT_LOG_CAPACITY)),
            next_seq: AtomicU64::new(1),
            active_by_session: RwLock::new(HashMap::new()),
            state_lock: Mutex::new(()),
            hub_ref: OnceLock::new(),
        }
    }
}

impl CollabManager {
    pub fn attach_hub(&self, weak: Weak<Hub>) {
        let _ = self.hub_ref.set(weak);
    }

    /// Fast O(1) check used by `hub/emit.rs` and `hub/deliver.rs` so non-collab sessions pay zero DB overhead.
    pub fn tracks_session(&self, sid: &str) -> bool {
        self.active_by_session.read().unwrap().contains_key(sid)
    }

    pub fn current_cursor(&self) -> u64 {
        let _log = self.event_log.lock().unwrap();
        self.next_seq.load(Ordering::Acquire).saturating_sub(1)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_event(
        &self,
        run_id: &str,
        task_id: &str,
        attempt_id: &str,
        kind: &str,
        status: CollabTaskStatus,
        outcome: CollabOutcome,
        message: Option<String>,
        payload: Option<Value>,
    ) -> CollabEvent {
        // Allocate `seq`, append to `event_log`, and broadcast on `events_tx` atomically under
        // `event_log` lock so broadcast order strictly matches monotonic `seq` order.
        let mut log = self.event_log.lock().unwrap();
        let seq = self.next_seq.fetch_add(1, Ordering::AcqRel);
        let ev = CollabEvent {
            seq,
            ts: crate::util::now_ms(),
            run_id: run_id.to_string(),
            task_id: task_id.to_string(),
            attempt_id: attempt_id.to_string(),
            kind: kind.to_string(),
            status,
            outcome,
            message,
            payload,
        };
        if log.len() >= EVENT_LOG_CAPACITY {
            log.pop_front();
        }
        log.push_back(ev.clone());
        let _ = self.events_tx.send(ev.clone());
        ev
    }

    pub(super) fn load_authorized_run(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        run_id: &str,
    ) -> Result<CollabRun> {
        let run = hub
            .store
            .get_collab_run(run_id)?
            .ok_or_else(|| anyhow!("Collaboration run not found: {run_id}"))?;
        let is_operator = caller
            .external()
            .is_some_and(|e| e.tier == yi_proto::ExternalMcpTier::Operator);
        if !is_operator && run.principal_id != caller.principal_id() {
            bail!(
                "Access denied: collaboration run `{run_id}` belongs to `{}`",
                run.principal_id
            );
        }
        if caller.is_external() {
            caller
                .check_path(std::path::Path::new(&run.base_cwd))
                .map_err(|msg| anyhow!(msg))?;
        }
        Ok(run)
    }

    pub(super) fn count_active_for_principal(&self, principal_id: &str) -> usize {
        self.active_by_session
            .read()
            .unwrap()
            .values()
            .filter(|r| r.principal_id == principal_id)
            .count()
    }
}

pub(super) fn recompute_run_status_locked(hub: &Hub, run_id: &str, now: i64) {
    let Ok(Some(mut run)) = hub.store.get_collab_run(run_id) else {
        return;
    };
    if run.status == CollabRunStatus::Archived {
        return;
    }
    let Ok(tasks) = hub.store.list_collab_tasks_for_run(run_id) else {
        return;
    };
    let next = if tasks.is_empty() || tasks.iter().any(|t| !t.status.is_terminal()) {
        CollabRunStatus::Active
    } else if tasks.iter().all(|t| t.status == CollabTaskStatus::Cancelled) {
        CollabRunStatus::Cancelled
    } else if tasks.iter().any(|t| t.status == CollabTaskStatus::Failed) {
        CollabRunStatus::Failed
    } else {
        CollabRunStatus::Completed
    };
    if run.status != next {
        run.status = next;
        run.updated_at = now;
        let _ = hub.store.save_collab_run(&run);
    }
}

pub(super) fn short_uuid() -> String {
    let full = uuid::Uuid::new_v4().simple().to_string();
    full[..12].to_string()
}

pub(super) fn first_line_snippet(s: &str, max_chars: usize) -> String {
    let first = s.lines().find(|l| !l.trim().is_empty()).unwrap_or(s).trim();
    let mut out = String::new();
    for (idx, ch) in first.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
