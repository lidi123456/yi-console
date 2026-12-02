//! Modular domain registry for `yi_console`.
//!
//! Adding a new domain requires:
//! 1. Creating `domains/<name>.rs` with `ENTRY`, `ACTIONS`, `call`, and optional confirm hooks.
//! 2. Registering it in `CONSOLE_DOMAINS` and the dispatch matches below.

pub mod memory;
pub mod review;
pub mod session;
pub mod worktree;

use crate::hub::Hub;
use crate::mcp::tool_error;
use crate::mcp_domain::{ActionDef, DomainEntry};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use yi_proto::{DaemonSettings, SessionInfo};

pub(crate) const MAX_ACTIVE_SIDE_CHATS_PER_PARENT: usize = 3;

pub static CONSOLE_DOMAINS: &[DomainEntry] = &[
    memory::ENTRY,
    session::ENTRY,
    review::ENTRY,
    worktree::ENTRY,
];

/// Shared execution context passed to domain handlers.
pub struct CallCtx<'a> {
    pub hub: &'a Arc<Hub>,
    pub caller: &'a SessionInfo,
    pub cwd: &'a Path,
    pub readonly_memory: bool,
    pub settings: &'a DaemonSettings,
}

pub async fn call_immediate(ctx: &CallCtx<'_>, domain: &str, act: &'static ActionDef, args: Value) -> Value {
    match domain {
        memory::NAME => memory::call(ctx, act, args).await,
        session::NAME => session::call(ctx, act, args).await,
        review::NAME => review::call(ctx, act, args).await,
        worktree::NAME => worktree::call(ctx, act, args).await,
        _ => tool_error(&format!("未知操作：{domain}.{}", act.name)),
    }
}

pub fn validate_confirm(
    hub: &Hub,
    caller: &SessionInfo,
    domain: &str,
    act: &ActionDef,
    args: &Value,
) -> Result<(), Value> {
    match domain {
        session::NAME => session::validate_confirm(hub, caller, act, args),
        worktree::NAME => worktree::validate_confirm(hub, caller, act, args),
        _ => Err(tool_error(&format!("不支持的确认操作：{domain}.{}", act.name))),
    }
}

pub fn summarize_confirm(domain: &str, action: &str, args: &Value) -> Option<String> {
    match domain {
        session::NAME => session::summarize_confirm(action, args),
        worktree::NAME => worktree::summarize_confirm(action, args),
        _ => None,
    }
}

pub async fn execute_confirm(
    hub: &Arc<Hub>,
    caller: &SessionInfo,
    domain: &str,
    act: &ActionDef,
    args: &Value,
) -> Value {
    match domain {
        session::NAME => session::execute_confirm(hub, caller, act, args).await,
        worktree::NAME => worktree::execute_confirm(hub, caller, act, args).await,
        _ => tool_error(&format!("不支持的确认操作：{domain}.{}", act.name)),
    }
}

pub(crate) async fn blocking_val<F>(f: F) -> Value
where
    F: FnOnce() -> Value + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(v) => v,
        Err(e) => tool_error(&format!("执行失败：{e}")),
    }
}

pub(crate) fn latest_assistant_reply(hub: &Hub, sid: &str) -> Option<String> {
    latest_assistant_reply_after(hub, sid, 0)
}

pub(crate) fn latest_assistant_reply_after(hub: &Hub, sid: &str, after_seq: i64) -> Option<String> {
    let text = hub.store.latest_assistant_text_after(sid, after_seq).ok()??;
    Some(crate::util::truncate(&text, 12_000))
}
