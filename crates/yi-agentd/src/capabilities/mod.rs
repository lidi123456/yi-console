//! Shared capability primitives used by both in-session `yi_console` (`yi-agentd console-mcp`)
//! and standalone local external MCP (`yi-agentd mcp`).

pub mod caller;
pub mod cancel;
pub mod idempotency;
pub mod policy;

pub use caller::{CallerContext, ExternalConnectHint};
pub use cancel::{CancelToken, InFlightCancelRegistry};
#[cfg(test)]
pub use idempotency::canonical_args_hash;
pub use idempotency::{extract_idempotency_key, IdempotencyCoordinator, IdempotencyDecision};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Atomic per-parent concurrency quota reservation preventing parallel MCP calls (`spawn_side_chat`,
/// `review.start`) from racing past per-parent active session caps.
#[derive(Default)]
pub struct SpawnQuotaTracker {
    reserved: Arc<Mutex<HashMap<String, usize>>>,
}

pub struct SpawnSlotGuard {
    reserved: Arc<Mutex<HashMap<String, usize>>>,
    key: String,
}

impl Drop for SpawnSlotGuard {
    fn drop(&mut self) {
        let mut map = self.reserved.lock().unwrap();
        if let Some(cnt) = map.get_mut(&self.key) {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                map.remove(&self.key);
            }
        }
    }
}

impl SpawnQuotaTracker {
    /// Atomically evaluate `count_active() + in_flight_reserved < limit` and claim one slot until drop.
    pub fn try_acquire<F>(
        &self,
        scope_key: impl Into<String>,
        limit: usize,
        count_active: F,
    ) -> Result<SpawnSlotGuard, usize>
    where
        F: FnOnce() -> usize,
    {
        let key = scope_key.into();
        let mut map = self.reserved.lock().unwrap();
        let active = count_active();
        let in_flight = map.get(&key).copied().unwrap_or(0);
        let total = active + in_flight;
        if total >= limit {
            return Err(total);
        }
        *map.entry(key.clone()).or_insert(0) += 1;
        Ok(SpawnSlotGuard {
            reserved: self.reserved.clone(),
            key,
        })
    }
}
