//! Local services plugged into `ClientHub` by the desktop app (e.g. `crates/bots` and `crates/notes`).
//!
//! Multiple extensions may be registered on one `ClientHub` and share the same desktop client identity (`client.hello`).
//! Each extension answers its own frontend commands (`handles`), optionally handles its own client MCP servers
//! (`handles_mcp`), and observes every host notification and connection status change.

use anyhow::Result;
use serde_json::Value;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Stable per-installation client id kept in the app data directory so hosts recognize this desktop across restarts.
pub fn ensure_client_id(data_dir: &Path) -> String {
    let path = data_dir.join("client-id");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    let _ = std::fs::create_dir_all(data_dir);
    let id = uuid::Uuid::new_v4().to_string();
    let _ = std::fs::write(&path, &id);
    id
}

/// Who this client is, sent to every host with `client.hello`
#[derive(Debug, Clone)]
pub struct Identity {
    pub client_id: String,
    /// desktop / mobile / web
    pub kind: String,
    pub name: String,
}

pub trait Extension: Send + Sync + 'static {
    fn identity(&self) -> Identity;
    /// Whether `cmd` (a frontend command) is answered by this extension
    fn handles(&self, cmd: &str) -> bool;
    /// Whether `clientMcp.call` for MCP server `server` is answered by this extension
    fn handles_mcp(&self, _server: &str) -> bool {
        true
    }
    fn call<'a>(&'a self, cmd: &'a str, args: Value) -> BoxFut<'a, Result<Value>>;
    /// A tool call relayed by host `host` (`clientMcp.call` params: sessionId, server, tool, arguments). The result
    /// is an MCP CallToolResult or any value, which reaches the model as text
    fn client_mcp<'a>(&'a self, host: &'a str, params: Value) -> BoxFut<'a, Result<Value>>;
    /// A notification from host `host`, before it is forwarded to the frontend
    fn observe(&self, host: &str, method: &str, params: &Value);
    /// A host's connection status changed (the same value the frontend gets as `host.status`)
    fn host_status(&self, host: &str, status: &Value);
}
