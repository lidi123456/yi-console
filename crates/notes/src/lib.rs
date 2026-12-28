//! Yi Console Notes engine (`yi-notes`), run by the desktop app (and `yi-web` for development/E2E).
//!
//! Manages Obsidian-compatible local Markdown vaults, lossless YAML frontmatter, `[[wikilink]]`/backlink
//! indexing, CJK full-text search, sidecar SQLite session links (`<app data>/notes.db`), and the `yi_notes`
//! Client MCP server accessible by AI sessions on any connected host.

pub mod board;
pub mod canvas;
pub mod embed;
pub mod engine;
pub mod html;
pub mod markdown;
pub mod mcp;
pub mod notebook;
pub mod query;
pub mod search_db;
pub mod store;
pub mod types;
pub mod vault;

pub use vault::{
    probe_dir_mtimes, CoalescedVaultChange, DirMtimeFingerprint, DirMtimeStamp,
    VaultChangeNotification, VaultPollOutcome, VaultWatchCoordinator, VaultWatchDecision,
    VaultWatchStats, DEFAULT_WATCH_DEBOUNCE_MS, DEFAULT_WATCH_FALLBACK_INTERVAL_MS,
    DEFAULT_WATCH_PROBE_INTERVAL_MS,
};

#[cfg(test)]
mod tests;

use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use yi_client::ext::{ensure_client_id, BoxFut, Extension, Identity};
use yi_client::ClientHub;

pub struct Notes {
    pub engine: Arc<engine::Engine>,
}

/// Open the sidecar Notes database, initialize the default vault under `<data_dir>/notes`,
/// register the extension with `ClientHub`, and start the external-change watcher.
pub fn start(hub: &Arc<ClientHub>, data_dir: &Path, device_name: &str) -> Result<Arc<Notes>> {
    let store = store::Store::open(&data_dir.join("notes.db"))?;
    let identity = Identity {
        client_id: ensure_client_id(data_dir),
        kind: "desktop".into(),
        name: device_name.into(),
    };
    let engine = engine::Engine::new(hub, store, identity, &data_dir.join("notes"))?;
    let notes = Arc::new(Notes { engine: engine.clone() });
    hub.add_extension(notes.clone());
    engine.start_watcher();
    Ok(notes)
}

impl Extension for Notes {
    fn identity(&self) -> Identity {
        self.engine.identity()
    }

    fn handles(&self, cmd: &str) -> bool {
        cmd.starts_with("notes.")
    }

    fn handles_mcp(&self, server: &str) -> bool {
        server == mcp::NOTES_SERVER
    }

    fn call<'a>(&'a self, cmd: &'a str, args: Value) -> BoxFut<'a, Result<Value>> {
        Box::pin(async move { self.engine.command(cmd, args).await })
    }

    fn client_mcp<'a>(&'a self, host: &'a str, params: Value) -> BoxFut<'a, Result<Value>> {
        Box::pin(async move { mcp::handle_client_mcp(&self.engine, host, params).await })
    }

    fn observe(&self, host: &str, method: &str, params: &Value) {
        self.engine.observe(host, method, params);
    }

    fn host_status(&self, host: &str, status: &Value) {
        self.engine.host_status(host, status);
    }
}
