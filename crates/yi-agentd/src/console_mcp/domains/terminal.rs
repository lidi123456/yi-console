//! `terminal` domain for `yi_console` and standalone external MCP (`yi-agentd mcp`):
//! inspect terminal sessions and buffered output (`list`, `read`), and L2-confirmed shell
//! creation & command input (`create`, `send`).

use super::{blocking_confirm, blocking_val, CallCtx, ConfirmExecResult};
use crate::adapters::AdapterCmd;
use crate::capabilities::CallerContext;
use crate::hub::{CreateParams, Hub};
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{
    fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy,
};
use serde_json::{json, Value};
use std::sync::Arc;
use yi_proto::{error_codes, ErrorDetail, ExternalMcpTier, SessionInfo, SessionMode, ToolKind};

pub const NAME: &str = "terminal";
pub const SUMMARY: &str = "Inspect and asynchronously control persistent Yi Console PTY terminal/shell sessions (list, read, create, send).";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

fn is_terminal_session(s: &SessionInfo) -> bool {
    s.bot.is_none() && (s.tool == ToolKind::Shell || s.mode == SessionMode::Terminal)
}

fn check_terminal_access(
    hub: &Hub,
    caller: &CallerContext,
    target: &SessionInfo,
    write: bool,
) -> Result<(), String> {
    if target.bot.is_some() {
        return Err("Cannot access a Bot session via terminal domain".into());
    }
    if !is_terminal_session(target) {
        return Err(format!(
            "Session `{}` is not a shell/terminal session (tool={}, mode={:?})",
            target.id,
            target.tool.as_str(),
            target.mode
        ));
    }
    // Non-Shell AI sessions running in Terminal mode must obey strict session-family isolation
    // rather than cwd-based shell sharing, so peer sessions in the same repo cannot snoop or inject input.
    if target.tool != ToolKind::Shell {
        if caller.is_external() {
            return caller.check_session_access(hub, target, write);
        }
        if let Some(sess) = caller.session() {
            let same_family = target.id == sess.id
                || target.parent_id.as_deref() == Some(sess.id.as_str())
                || sess.parent_id.as_deref() == Some(target.id.as_str());
            if write {
                return if same_family {
                    Ok(())
                } else {
                    Err(format!(
                        "Access denied: terminal-mode AI session `{}` is outside your session family",
                        target.id
                    ))
                };
            }
            return if crate::session_mcp::can_read(hub, sess, target) {
                Ok(())
            } else {
                Err(format!(
                    "Access denied: terminal-mode AI session `{}` is not readable from your session",
                    target.id
                ))
            };
        }
        return Ok(());
    }
    if caller.is_external() {
        caller.check_session_access(hub, target, write)
    } else if let Some(sess) = caller.session() {
        // In-session callers may inspect or send input ONLY to shells attached to their own session,
        // shared workspace, or same working directory (both read and write strictly enforce this boundary).
        let same_parent = target.parent_id.as_deref() == Some(sess.id.as_str());
        let same_ws = target
            .workspace_dir
            .as_deref()
            .is_some_and(|w| crate::gitops::canonical_path_key(w) == crate::gitops::canonical_path_key(&sess.cwd));
        let same_cwd =
            crate::gitops::canonical_path_key(&target.cwd) == crate::gitops::canonical_path_key(&sess.cwd);
        if same_parent || same_ws || same_cwd {
            Ok(())
        } else {
            Err(format!(
                "Terminal `{}` is outside current session's workspace",
                target.id
            ))
        }
    } else {
        Ok(())
    }
}

fn validate_parent_session(
    hub: &Hub,
    caller: &CallerContext,
    args: &Value,
) -> Result<Option<String>, String> {
    let Some(pid) = args["parentSessionId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let parent = hub
        .info(pid)
        .map_err(|_| format!("Parent session not found: {pid}"))?;
    if parent.bot.is_some() {
        return Err("Cannot attach a terminal to a Bot session".into());
    }
    caller.check_session_access(hub, &parent, true)?;
    Ok(Some(pid.to_string()))
}

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    let hub = ctx.hub;
    let caller = ctx.caller;
    match act.name {
        "list" => {
            let cwd_filter = match args["cwd"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => match caller.resolve_and_check_path(hub, Some(raw)) {
                    Ok(p) => Some(crate::gitops::canonical_path_key(&p.to_string_lossy())),
                    Err(msg) => return tool_error(&msg),
                },
                None => None,
            };
            let rows: Vec<Value> = hub
                .list()
                .into_iter()
                .filter(is_terminal_session)
                .filter(|s| check_terminal_access(hub, caller, s, false).is_ok())
                .filter(|s| {
                    cwd_filter.as_deref().is_none_or(|want| {
                        crate::gitops::canonical_path_key(&s.cwd) == want
                            || s.workspace_dir
                                .as_deref()
                                .is_some_and(|w| crate::gitops::canonical_path_key(w) == want)
                    })
                })
                .map(|s| {
                    json!({
                        "sessionId": s.id,
                        "title": s.title,
                        "tool": s.tool.as_str(),
                        "mode": s.mode,
                        "status": s.status,
                        "cwd": s.cwd,
                        "parentId": s.parent_id,
                        "workspaceDir": s.workspace_dir,
                        "updatedAt": s.updated_at,
                    })
                })
                .collect();
            tool_ok(
                &format!("Found {} terminal session(s).", rows.len()),
                json!({ "terminals": rows }),
            )
        }
        "read" => {
            let Some(sid) = args["sessionId"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                return fq_schema_error(NAME, act, "Missing required `sessionId`.");
            };
            let target = match hub.info(&sid) {
                Ok(t) => t,
                Err(_) => return tool_error(&format!("Terminal session not found: {sid}")),
            };
            if let Err(msg) = check_terminal_access(hub, caller, &target, false) {
                return tool_error(&msg);
            }
            let raw = args["raw"].as_bool().unwrap_or(false);
            let max_chars = args["maxChars"].as_u64().unwrap_or(12_000).clamp(256, 64_000) as usize;
            let h = hub.clone();
            blocking_val(move || match h.term_snapshot(&sid) {
                Ok(bytes) => {
                    let full = String::from_utf8_lossy(&bytes);
                    let text = if raw {
                        full.into_owned()
                    } else {
                        crate::provider_auth::strip_ansi_simple(&full)
                    };
                    let total_chars = text.chars().count();
                    let (output, truncated) = if total_chars > max_chars {
                        let skip = total_chars - max_chars;
                        (text.chars().skip(skip).collect::<String>(), true)
                    } else {
                        (text, false)
                    };
                    tool_ok(
                        &format!(
                            "Terminal {sid} output ({} chars{}).",
                            output.chars().count(),
                            if truncated { ", tail truncated" } else { "" }
                        ),
                        json!({
                            "sessionId": sid,
                            "status": target.status,
                            "cwd": target.cwd,
                            "output": output,
                            "truncated": truncated,
                        }),
                    )
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        _ => tool_error(&format!("Unknown immediate terminal action: {}", act.name)),
    }
}

pub fn validate_confirm(
    hub: &Hub,
    caller: &CallerContext,
    act: &ActionDef,
    args: &Value,
) -> Result<(), Value> {
    match act.name {
        "create" => {
            caller
                .resolve_and_check_path(hub, args["cwd"].as_str())
                .map_err(|msg| tool_error(&msg))?;
            validate_parent_session(hub, caller, args).map_err(|msg| tool_error(&msg))?;
            Ok(())
        }
        "send" => {
            let Some(sid) = args["sessionId"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(fq_schema_error(NAME, act, "Missing required `sessionId`."));
            };
            if args["input"].as_str().is_none() {
                return Err(fq_schema_error(NAME, act, "Missing required `input`."));
            }
            let target = hub
                .info(sid)
                .map_err(|_| tool_error(&format!("Terminal session not found: {sid}")))?;
            check_terminal_access(hub, caller, &target, true).map_err(|msg| tool_error(&msg))?;
            Ok(())
        }
        _ => Err(tool_error(&format!(
            "Unsupported terminal confirmation action: {}",
            act.name
        ))),
    }
}

pub fn summarize_confirm(action: &str, args: &Value) -> Option<String> {
    match action {
        "create" => {
            let cmd = args["command"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let cwd = args["cwd"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            Some(match (cmd, cwd) {
                (Some(c), Some(dir)) => format!("Create shell terminal (`{c}`) in {dir}"),
                (Some(c), None) => format!("Create shell terminal (`{c}`)"),
                (None, Some(dir)) => format!("Create shell terminal in {dir}"),
                (None, None) => "Create shell terminal".to_string(),
            })
        }
        "send" => {
            let sid = args["sessionId"].as_str().unwrap_or("");
            let preview = args["input"]
                .as_str()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .trim();
            Some(format!("Send terminal input to {sid}: `{preview}`"))
        }
        _ => None,
    }
}

pub(crate) async fn execute_confirm_with_detail(
    hub: &Arc<Hub>,
    caller: &CallerContext,
    act: &ActionDef,
    args: &Value,
) -> ConfirmExecResult {
    match act.name {
        "create" => {
            let checked = match caller.resolve_and_check_path(hub, args["cwd"].as_str()) {
                Ok(p) => p.to_string_lossy().into_owned(),
                Err(msg) => {
                    return ConfirmExecResult::err(
                        &msg,
                        error_codes::FORBIDDEN,
                        ErrorDetail::new("console.actionFailed").param("cause", msg.as_str()),
                    );
                }
            };
            let parent_id = match validate_parent_session(hub, caller, args) {
                Ok(pid) => pid,
                Err(msg) => {
                    return ConfirmExecResult::err(
                        &msg,
                        error_codes::FORBIDDEN,
                        ErrorDetail::new("console.actionFailed").param("cause", msg.as_str()),
                    );
                }
            };
            let title = args["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let command = args["command"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let is_ext = caller.is_external();
            let principal_id = caller.principal_id().to_string();
            let h = hub.clone();
            blocking_confirm(move || {
                match h.create(CreateParams {
                    agent: Some("shell".into()),
                    tool: "shell".into(),
                    mode: Some(SessionMode::Terminal),
                    cwd: checked.clone(),
                    title,
                    command,
                    parent_id,
                    cols: Some(120),
                    rows: Some(32),
                    ..Default::default()
                }) {
                    Ok(info) => {
                        if is_ext {
                            let _ = h.store.record_principal_resource(
                                &principal_id,
                                "session",
                                &info.id,
                                crate::util::now_ms(),
                            );
                        }
                        ConfirmExecResult::ok(
                            &format!("Created terminal session {} in {}.", info.id, info.cwd),
                            json!({
                                "sessionId": info.id,
                                "cwd": info.cwd,
                                "status": info.status,
                            }),
                            ErrorDetail::new("console.actionExecuted"),
                        )
                    }
                    Err(e) => ConfirmExecResult::from_anyhow(&e),
                }
            })
            .await
        }
        "send" => {
            let sid = args["sessionId"].as_str().unwrap_or("").trim().to_string();
            let input = args["input"].as_str().unwrap_or("").to_string();
            let newline = args["newline"].as_bool().unwrap_or(true);
            let target = match hub.info(&sid) {
                Ok(t) => t,
                Err(_) => {
                    return ConfirmExecResult::err(
                        &format!("Terminal session not found: {sid}"),
                        error_codes::NOT_FOUND,
                        ErrorDetail::new("console.actionFailed").param("cause", "Terminal not found"),
                    );
                }
            };
            if let Err(msg) = check_terminal_access(hub, caller, &target, true) {
                return ConfirmExecResult::err(
                    &msg,
                    error_codes::FORBIDDEN,
                    ErrorDetail::new("console.actionFailed").param("cause", msg.as_str()),
                );
            }
            let mut bytes = input.into_bytes();
            if newline && !bytes.ends_with(b"\n") && !bytes.ends_with(b"\r") {
                bytes.push(b'\r');
            }
            let h = hub.clone();
            blocking_confirm(move || match h.command(&sid, AdapterCmd::PtyInput(bytes)) {
                Ok(()) => ConfirmExecResult::ok(
                    &format!("Sent input to terminal {sid}."),
                    json!({ "ok": true, "sessionId": sid }),
                    ErrorDetail::new("console.actionExecuted"),
                ),
                Err(e) => ConfirmExecResult::from_anyhow(&e),
            })
            .await
        }
        _ => {
            let fq = format!("{NAME}.{}", act.name);
            ConfirmExecResult::err(
                &format!("Unsupported confirmation action: {fq}"),
                error_codes::INVALID_PARAMS,
                ErrorDetail::new("console.unsupportedConfirmAction").param("action", fq),
            )
        }
    }
}

pub static ACTIONS: &[ActionDef] = &[
    ActionDef {
        name: "list",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List accessible Yi Console shell/terminal sessions (optionally filtered by `cwd`).",
        notes: "Excludes Bot sessions and enforces workspace/ownership boundaries.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional workspace directory filter"}
            }
        }),
        example: || json!({}),
    },
    ActionDef {
        name: "read",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Read buffered tail output from a terminal session (ANSI-cleaned by default).",
        notes: "Returns up to the trailing `maxChars` characters of buffered terminal output (default 12000). Pass `raw: true` to keep ANSI escape sequences.",
        input_schema: || json!({
            "type": "object",
            "required": ["sessionId"],
            "properties": {
                "sessionId": {"type": "string", "description": "Target terminal session ID from `terminal.list` or `terminal.create`"},
                "maxChars": {"type": "integer", "minimum": 256, "maximum": 64000, "description": "Max trailing characters to return (default 12000)"},
                "raw": {"type": "boolean", "description": "Keep raw ANSI escape sequences instead of stripping them (default false)"}
            }
        }),
        example: || json!({"sessionId": "term-123", "maxChars": 8000}),
    },
    ActionDef {
        name: "create",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Create a new shell terminal session in an authorized directory (requires confirmation unless autonomous).",
        notes: "Asynchronous PTY launch: returns `sessionId` immediately without waiting for `command` to finish or returning stdout—call `terminal.read` later to inspect output. For ordinary one-shot commands, prefer your own synchronous shell tool when available. L2 confirm-gated; requires `Developer` tier externally. Supports `idempotencyKey`.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional working directory (defaults to caller cwd)"},
                "title": {"type": "string", "description": "Optional terminal title"},
                "command": {"type": "string", "description": "Optional initial command started asynchronously in the PTY"},
                "parentSessionId": {"type": "string", "description": "Optional parent chat session for bottom-panel attachment"},
                "idempotencyKey": {"type": "string", "description": "Optional client idempotency key (1..=128 chars)"}
            }
        }),
        example: || json!({"title": "Test runner", "command": "cargo test"}),
    },
    ActionDef {
        name: "send",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Send command input to a running terminal session (requires confirmation unless autonomous).",
        notes: "Asynchronous PTY write: returns immediately without waiting for command completion or returning stdout—call `terminal.read` afterward to inspect output. Appends carriage return by default (`newline: true`); pass `newline: false` when sending raw control keys (e.g. `\\u0003` for Ctrl+C). L2 confirm-gated; requires `Developer` tier externally.",
        input_schema: || json!({
            "type": "object",
            "required": ["sessionId", "input"],
            "properties": {
                "sessionId": {"type": "string", "description": "Target terminal session ID"},
                "input": {"type": "string", "description": "Text or control sequence to write into the PTY"},
                "newline": {"type": "boolean", "description": "Append `\\r` if `input` does not end with a newline (default true; set false for raw keys like Ctrl+C)"}
            }
        }),
        example: || json!({"sessionId": "term-123", "input": "git status"}),
    },
];
