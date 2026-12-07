//! Trait boundary between `yi-bots` and its host daemon (`yi-agentd`).
//!
//! Keeping this boundary trait-based lets `yi-bots` run directly in-process inside
//! `yi-agentd` without circular crate dependencies, while making the entire Bot engine
//! and YCP connector gateway unit-testable with an in-memory mock backend.

use anyhow::Result;
use serde_json::Value;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Summary of the local host environment where this daemon runs.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInfo {
    pub id: String,
    pub name: String,
    pub home: String,
    pub os: String,
    pub arch: String,
    pub computer_use: bool,
    pub browser_use: bool,
    pub tools: Vec<Value>,
}

/// Direct in-process operations `yi-bots` invokes on `yi-agentd`.
pub trait DaemonBackend: Send + Sync + 'static {
    /// Local host metadata (os, arch, home, installed tools, computerUse/browserUse support).
    fn host_info(&self) -> HostInfo;

    /// Base data directory (e.g. `~/.yi-console`) for `bots.db` and `connector-gateway.json`.
    fn data_dir(&self) -> PathBuf;

    /// Execute a local daemon RPC method directly (e.g. `session.create`, `session.send`,
    /// `session.history`, `session.interrupt`, `session.kill`, `session.delete`,
    /// `session.compact`, `session.setSystemPrompt`, `session.setBot`, `session.computerUse`,
    /// `session.browserUse`, `computerUse.status`, `git.worktreeAdd`, `git.worktreeRemove`,
    /// `git.changes`, `fs.mkdir`, `tools.models`).
    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value>>;

    /// Broadcast a `bots.event` notification to all connected clients (desktop, mobile, web).
    fn emit_bot_event(&self, event: Value);

    /// Emit a numbered, persisted, broadcast session event onto `session_id` through `Hub::emit`.
    fn emit_session_event(&self, _session_id: &str, _body: yi_proto::EventBody) -> Result<()> {
        Ok(())
    }
}
