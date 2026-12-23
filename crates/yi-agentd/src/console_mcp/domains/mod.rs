//! Modular domain registry for `yi_console` and standalone external MCP (`yi-agentd mcp`).
//!
//! Adding a new domain requires:
//! 1. Creating `domains/<name>.rs` with `ENTRY`, `ACTIONS`, `call`, and optional confirm hooks.
//! 2. Registering it in `CONSOLE_DOMAINS` and the dispatch matches below.

pub mod collab;
pub mod fs;
pub mod git;
pub mod host;
pub mod memory;
pub mod review;
pub mod schedule;
pub mod session;
pub mod terminal;
pub mod worktree;

use crate::capabilities::{CallerContext, CancelToken};
use crate::hub::Hub;
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{ActionDef, DomainEntry};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use yi_proto::{error_codes, AppError, DaemonSettings, ErrorDetail};

pub(crate) struct ConfirmExecResult {
    pub value: Value,
    pub detail: Option<ErrorDetail>,
    pub error_code: Option<i32>,
}

impl ConfirmExecResult {
    pub fn ok(msg: &str, structured: Value, detail: ErrorDetail) -> Self {
        Self {
            value: tool_ok(msg, structured),
            detail: Some(detail),
            error_code: None,
        }
    }

    pub fn err(msg: &str, code: i32, detail: ErrorDetail) -> Self {
        Self {
            value: tool_error(msg),
            detail: Some(detail),
            error_code: Some(code),
        }
    }

    pub fn err_structured(msg: &str, structured: Value, code: i32, detail: ErrorDetail) -> Self {
        Self {
            value: serde_json::json!({
                "content": [{ "type": "text", "text": msg }],
                "structuredContent": structured,
                "isError": true,
            }),
            detail: Some(detail),
            error_code: Some(code),
        }
    }

    pub fn from_anyhow(e: &anyhow::Error) -> Self {
        let msg = e.to_string();
        let app = e.chain().find_map(|c| c.downcast_ref::<AppError>());
        let error_code = app.map(|a| a.code);
        let detail = app
            .and_then(|a| a.detail.clone())
            .unwrap_or_else(|| ErrorDetail::new("console.actionFailed").param("cause", msg.as_str()));
        Self {
            value: tool_error(&msg),
            detail: Some(detail),
            error_code,
        }
    }
}

pub(crate) const MAX_ACTIVE_SIDE_CHATS_PER_PARENT: usize = 3;

pub static CONSOLE_DOMAINS: &[DomainEntry] = &[
    host::ENTRY,
    memory::ENTRY,
    session::ENTRY,
    review::ENTRY,
    worktree::ENTRY,
    collab::ENTRY,
    schedule::ENTRY,
    git::ENTRY,
    fs::ENTRY,
    terminal::ENTRY,
];

/// Shared execution context passed to domain handlers.
pub struct CallCtx<'a> {
    pub hub: &'a Arc<Hub>,
    pub caller: &'a CallerContext,
    pub cwd: &'a Path,
    pub readonly_memory: bool,
    pub settings: &'a DaemonSettings,
    pub cancel: &'a CancelToken,
}

pub async fn call_immediate(ctx: &CallCtx<'_>, domain: &str, act: &'static ActionDef, args: Value) -> Value {
    match domain {
        host::NAME => host::call(ctx, act, args).await,
        memory::NAME => memory::call(ctx, act, args).await,
        session::NAME => session::call(ctx, act, args).await,
        review::NAME => review::call(ctx, act, args).await,
        worktree::NAME => worktree::call(ctx, act, args).await,
        collab::NAME => collab::call(ctx, act, args).await,
        schedule::NAME => schedule::call(ctx, act, args).await,
        git::NAME => git::call(ctx, act, args).await,
        fs::NAME => fs::call(ctx, act, args).await,
        terminal::NAME => terminal::call(ctx, act, args).await,
        _ => tool_error(&format!("Unknown action: {domain}.{}", act.name)),
    }
}

pub fn validate_confirm(
    hub: &Hub,
    caller: &CallerContext,
    domain: &str,
    act: &ActionDef,
    args: &Value,
) -> Result<(), Value> {
    match domain {
        session::NAME => session::validate_confirm(hub, caller, act, args),
        worktree::NAME => worktree::validate_confirm(hub, caller, act, args),
        collab::NAME => collab::validate_confirm(hub, caller, act, args),
        git::NAME => git::validate_confirm(hub, caller, act, args),
        terminal::NAME => terminal::validate_confirm(hub, caller, act, args),
        _ => Err(tool_error(&format!(
            "Unsupported confirmation action: {domain}.{}",
            act.name
        ))),
    }
}

pub fn summarize_confirm(domain: &str, action: &str, args: &Value) -> Option<String> {
    match domain {
        session::NAME => session::summarize_confirm(action, args),
        worktree::NAME => worktree::summarize_confirm(action, args),
        collab::NAME => collab::summarize_confirm(action, args),
        git::NAME => git::summarize_confirm(action, args),
        terminal::NAME => terminal::summarize_confirm(action, args),
        _ => None,
    }
}

pub(crate) async fn execute_confirm_with_detail(
    hub: &Arc<Hub>,
    caller: &CallerContext,
    settings: &DaemonSettings,
    domain: &str,
    act: &ActionDef,
    args: &Value,
) -> ConfirmExecResult {
    match domain {
        session::NAME => {
            session::execute_confirm_with_detail(hub, caller, act, args).await
        }
        worktree::NAME => {
            worktree::execute_confirm_with_detail(hub, caller, settings, act, args).await
        }
        collab::NAME => collab::execute_confirm_with_detail(hub, caller, act, args).await,
        git::NAME => git::execute_confirm_with_detail(hub, caller, act, args).await,
        terminal::NAME => terminal::execute_confirm_with_detail(hub, caller, act, args).await,
        _ => {
            let fq = format!("{domain}.{}", act.name);
            ConfirmExecResult::err(
                &format!("Unsupported confirmation action: {fq}"),
                error_codes::INVALID_PARAMS,
                ErrorDetail::new("console.unsupportedConfirmAction").param("action", fq),
            )
        }
    }
}

pub(crate) async fn blocking_val<F>(f: F) -> Value
where
    F: FnOnce() -> Value + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(v) => v,
        Err(e) => tool_error(&format!("Execution failed: {e}")),
    }
}

pub(crate) async fn blocking_confirm<F>(f: F) -> ConfirmExecResult
where
    F: FnOnce() -> ConfirmExecResult + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => {
            let cause = e.to_string();
            ConfirmExecResult::err(
                &format!("Execution failed: {cause}"),
                error_codes::INTERNAL,
                ErrorDetail::new("console.actionFailed").param("cause", cause),
            )
        }
    }
}

pub(crate) fn latest_assistant_reply(hub: &Hub, sid: &str) -> Option<String> {
    latest_assistant_reply_after(hub, sid, 0)
}

pub(crate) fn latest_assistant_reply_after(hub: &Hub, sid: &str, after_seq: i64) -> Option<String> {
    let text = hub.store.latest_assistant_text_after(sid, after_seq).ok()??;
    Some(crate::util::truncate(&text, 12_000))
}
