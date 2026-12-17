//! Amp usage statistics source.
//!
//! Amp stores threads remotely in the cloud rather than local token log files.
//! Live per-turn token counts and USD costs emitted by `agents/amp/adapter.rs` are persisted
//! directly in Yi Console's daemon `usage_log` table, so local log scanning returns `None`
//! to avoid double-counting.

use crate::stats::{LocalUsageBatch, LocalUsageContext};

pub(crate) fn collect_usage(_ctx: &LocalUsageContext<'_>) -> Option<LocalUsageBatch> {
    None
}
