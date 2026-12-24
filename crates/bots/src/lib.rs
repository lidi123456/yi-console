//! Yi Console Bots: daemon-hosted autonomous AI teammate engine, L1 ingress rules,
//! unified human-in-the-loop interactions, built-in connectors, and YCP v1.0 gateway.

pub mod async_store;
pub mod backend;
pub mod builtin;
pub mod config;
pub mod engine;
pub mod guides;
pub mod mcp_domains;
pub mod memory_files;
pub mod prompt;
pub mod rules;
pub mod store;
pub mod tools;
pub mod ycp;

pub use async_store::{AsyncBotStore, DEFAULT_ASYNC_STORE_CONCURRENCY};
pub use backend::{BoxFuture, DaemonBackend, HostInfo};
pub use engine::Engine;
pub use store::{PruneReport, RetentionPolicy, Store};

use anyhow::Result;
use std::sync::Arc;

/// Open `<data_dir>/bots.db`, construct the Bot engine + YCP v1 gateway, and start background loops.
pub fn start(backend: Arc<dyn DaemonBackend>) -> Result<Arc<Engine>> {
    let db_path = backend.data_dir().join("bots.db");
    let store = Store::open(&db_path)?;
    let engine = Engine::new(backend, store);
    engine.start();
    Ok(engine)
}
