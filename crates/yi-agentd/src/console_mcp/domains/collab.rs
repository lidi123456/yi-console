//! `collab` domain for `yi_console` and standalone external MCP (`yi-agentd mcp`):
//! multi-agent Worker orchestration (`Run -> Task -> Attempt`), event-driven `wait`,
//! Worker signals (`report` / `ask`), isolated worktrees with working-tree snapshots,
//! and explicit lifecycle controls (`stop` / `close` / `archive` / `cleanup`).

use super::{blocking_confirm, blocking_val, CallCtx, ConfirmExecResult};
use crate::capabilities::CallerContext;
use crate::collab::types::{CollabWorkspaceMode, CollabWorkspaceSource};
use crate::collab::{RetryTaskInput, SpawnWorkerInput, WaitInput};
use crate::hub::Hub;
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{
    fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy,
};
use serde_json::{json, Value};
use std::sync::Arc;
use yi_proto::{error_codes, CollabReadScope, ErrorDetail, ExternalMcpTier};

pub const NAME: &str = "collab";
pub const SUMMARY: &str = "Preferred subagent/multi-agent Worker orchestration (`Run -> Task -> Attempt`, up to 6 active Workers): spawn, wait, status, diff, apply, send, reply, retry, stop, close, archive, cleanup, plus Worker report/ask signals.";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    let hub = ctx.hub;
    let caller = ctx.caller;
    match act.name {
        "spawn" => {
            let Some(prompt) = args["prompt"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                return fq_schema_error(NAME, act, "Missing required `prompt`.");
            };
            let read_scope = match args["readScope"].as_str() {
                None => CollabReadScope::None,
                Some(raw) => match CollabReadScope::parse(raw) {
                    Some(s) => s,
                    None => {
                        return fq_schema_error(
                            NAME,
                            act,
                            "Invalid `readScope` (expected: none | parent | siblings | family).",
                        );
                    }
                },
            };
            let workspace_mode = match args["workspaceMode"].as_str() {
                None => CollabWorkspaceMode::Shared,
                Some(raw) => match CollabWorkspaceMode::parse(raw) {
                    Some(m) => m,
                    None => {
                        return fq_schema_error(
                            NAME,
                            act,
                            "Invalid `workspaceMode` (expected: shared | worktree).",
                        );
                    }
                },
            };
            let workspace_source = match args["workspaceSource"].as_str() {
                None => CollabWorkspaceSource::Head,
                Some(raw) => match CollabWorkspaceSource::parse(raw) {
                    Some(s) => s,
                    None => {
                        return fq_schema_error(
                            NAME,
                            act,
                            "Invalid `workspaceSource` (expected: head | working_tree).",
                        );
                    }
                },
            };
            let input = SpawnWorkerInput {
                run_id: opt_str(&args, "runId"),
                run_title: opt_str(&args, "runTitle"),
                title: opt_str(&args, "title"),
                prompt,
                agent: opt_str(&args, "agent"),
                model: opt_str(&args, "model"),
                effort: opt_str(&args, "effort"),
                permission_mode: opt_str(&args, "permissionMode"),
                read_only: args["readOnly"].as_bool().unwrap_or(false),
                read_scope,
                workspace_mode,
                workspace_source,
                base_branch: opt_str(&args, "baseBranch"),
                branch: opt_str(&args, "branch"),
                cwd: opt_str(&args, "cwd"),
                notify_parent: args["notifyParent"].as_bool().unwrap_or(false),
            };
            let notify_parent = input.notify_parent;
            let h = hub.clone();
            let c = caller.clone();
            blocking_val(move || match h.collab.spawn_worker(&h, &c, input) {
                Ok(v) => {
                    let run_id = v["runId"].as_str().unwrap_or("");
                    let cursor = v["cursor"].as_u64().unwrap_or(0);
                    let base = format!(
                        "Spawned Worker task {} (attempt #1, run {}, session {}, agent={}).",
                        v["taskId"].as_str().unwrap_or(""),
                        run_id,
                        v["sessionId"].as_str().unwrap_or(""),
                        v["agent"].as_str().unwrap_or(""),
                    );
                    let msg = if notify_parent {
                        base
                    } else {
                        let wait_tool = if c.external().is_some_and(|e| e.flat_tools) {
                            "collab__wait"
                        } else {
                            "wait_subagent"
                        };
                        format!(
                            "{base} Next: call {wait_tool}({{\"runId\":\"{run_id}\",\"cursor\":{cursor},\"waitFor\":\"all\"}}) to wait in-turn."
                        )
                    };
                    tool_ok(&msg, v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "wait" => {
            let task_ids: Vec<String> = args["taskIds"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let input = WaitInput {
                run_id: opt_str(&args, "runId"),
                task_ids,
                cursor: args["cursor"].as_u64().unwrap_or(0),
                wait_for: opt_str(&args, "waitFor").unwrap_or_else(|| "any".into()),
                timeout_ms: args["timeoutMs"].as_u64().unwrap_or(0),
            };
            match hub.collab.wait_for_events(hub, caller, input, ctx.cancel).await {
                Ok(v) => {
                    let ev_n = v["events"].as_array().map(Vec::len).unwrap_or(0);
                    let next_cur = v["nextCursor"].as_u64().unwrap_or(0);
                    let summary = if v["cancelled"].as_bool().unwrap_or(false) {
                        format!("Wait cancelled (Workers continue running; nextCursor={next_cur}).")
                    } else if v["timedOut"].as_bool().unwrap_or(false) {
                        format!("Wait timed out with {ev_n} event(s) (nextCursor={next_cur}).")
                    } else {
                        format!("Wait returned with {ev_n} event(s) (nextCursor={next_cur}).")
                    };
                    tool_ok(&summary, v)
                }
                Err(e) => tool_error(&e.to_string()),
            }
        }
        "status" => {
            let run_id = opt_str(&args, "runId");
            let include_archived = args["includeArchived"].as_bool().unwrap_or(false);
            let limit = args["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
            match hub.collab.get_status(hub, caller, run_id.as_deref(), include_archived, limit) {
                Ok(v) => {
                    let msg = if let Some(rid) = run_id {
                        let count = v["tasks"].as_array().map(Vec::len).unwrap_or(0);
                        let st = v["run"]["status"].as_str().unwrap_or("active");
                        format!("Run {rid} ({st}) with {count} task(s).")
                    } else {
                        let count = v["runs"].as_array().map(Vec::len).unwrap_or(0);
                        format!("Found {count} collaboration run(s).")
                    };
                    tool_ok(&msg, v)
                }
                Err(e) => tool_error(&e.to_string()),
            }
        }
        "diff" => {
            let Some(task_id) = opt_str(&args, "taskId") else {
                return fq_schema_error(NAME, act, "Missing required `taskId`.");
            };
            let max_chars = args["maxChars"].as_u64().unwrap_or(40_000).clamp(1_000, 200_000) as usize;
            let h = hub.clone();
            let c = caller.clone();
            blocking_val(move || match h.collab.diff_task(&h, &c, &task_id, max_chars) {
                Ok(v) => {
                    let fc = v["filesChanged"].as_u64().unwrap_or(0);
                    let add = v["totalAdded"].as_u64().unwrap_or(0);
                    let del = v["totalDeleted"].as_u64().unwrap_or(0);
                    tool_ok(
                        &format!("Task {task_id} incremental diff: {fc} file(s), +{add} -{del}."),
                        v,
                    )
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "send" => {
            let Some(task_id) = opt_str(&args, "taskId") else {
                return fq_schema_error(NAME, act, "Missing required `taskId`.");
            };
            let Some(message) = opt_str(&args, "message") else {
                return fq_schema_error(NAME, act, "Missing required `message`.");
            };
            let h = hub.clone();
            let c = caller.clone();
            blocking_val(move || match h.collab.send_to_task(&h, &c, &task_id, &message) {
                Ok(v) => tool_ok(&format!("Sent follow-up message to task {task_id}."), v),
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "reply" => {
            let question_id = opt_str(&args, "questionId");
            let task_id = opt_str(&args, "taskId");
            let Some(answer) = opt_str(&args, "answer") else {
                return fq_schema_error(NAME, act, "Missing required `answer`.");
            };
            let h = hub.clone();
            let c = caller.clone();
            blocking_val(move || {
                match h.collab.reply_to_question(
                    &h,
                    &c,
                    question_id.as_deref(),
                    task_id.as_deref(),
                    &answer,
                ) {
                    Ok(v) => tool_ok(
                        &format!(
                            "Delivered reply to question {} (task {} resumed).",
                            v["questionId"].as_str().unwrap_or(""),
                            v["taskId"].as_str().unwrap_or(""),
                        ),
                        v,
                    ),
                    Err(e) => tool_error(&e.to_string()),
                }
            })
            .await
        }
        "retry" => {
            let Some(task_id) = opt_str(&args, "taskId") else {
                return fq_schema_error(NAME, act, "Missing required `taskId`.");
            };
            let input = RetryTaskInput {
                task_id: task_id.clone(),
                prompt: opt_str(&args, "prompt"),
                agent: opt_str(&args, "agent"),
                model: opt_str(&args, "model"),
                effort: opt_str(&args, "effort"),
            };
            let h = hub.clone();
            let c = caller.clone();
            blocking_val(move || match h.collab.retry_task(&h, &c, input) {
                Ok(v) => tool_ok(
                    &format!(
                        "Started retry attempt #{} for task {task_id} (session {}).",
                        v["attemptNo"].as_u64().unwrap_or(0),
                        v["sessionId"].as_str().unwrap_or(""),
                    ),
                    v,
                ),
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "stop" => {
            let run_id = opt_str(&args, "runId");
            let task_id = opt_str(&args, "taskId");
            if run_id.is_none() && task_id.is_none() {
                return fq_schema_error(NAME, act, "Provide `taskId` or `runId`.");
            }
            let h = hub.clone();
            let c = caller.clone();
            blocking_val(move || match h.collab.stop(&h, &c, run_id.as_deref(), task_id.as_deref()) {
                Ok(v) => {
                    let n = v["stoppedTaskIds"].as_array().map(Vec::len).unwrap_or(0);
                    tool_ok(&format!("Stopped {n} collaboration task(s)."), v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "close" => {
            let Some(task_id) = opt_str(&args, "taskId") else {
                return fq_schema_error(NAME, act, "Missing required `taskId`.");
            };
            let cleanup_wt = args["cleanupWorktree"].as_bool().unwrap_or(false);
            let h = hub.clone();
            let c = caller.clone();
            blocking_val(move || match h.collab.close_task(&h, &c, &task_id, cleanup_wt) {
                Ok(v) => tool_ok(&format!("Closed Worker session(s) for task {task_id}."), v),
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "archive" => {
            let Some(run_id) = opt_str(&args, "runId") else {
                return fq_schema_error(NAME, act, "Missing required `runId`.");
            };
            match hub.collab.archive_run(hub, caller, &run_id) {
                Ok(v) => tool_ok(&format!("Archived collaboration run {run_id}."), v),
                Err(e) => tool_error(&e.to_string()),
            }
        }
        "cleanup" => {
            let Some(task_id) = opt_str(&args, "taskId") else {
                return fq_schema_error(NAME, act, "Missing required `taskId`.");
            };
            let delete_branch = args["deleteBranch"].as_bool().unwrap_or(false);
            let h = hub.clone();
            let c = caller.clone();
            blocking_val(move || match h.collab.cleanup_worktree(&h, &c, &task_id, delete_branch) {
                Ok(v) => {
                    let msg = if v["removed"].as_bool().unwrap_or(false) {
                        format!("Removed clean worktree for task {task_id}.")
                    } else {
                        v["reason"].as_str().unwrap_or("Nothing to remove.").to_string()
                    };
                    tool_ok(&msg, v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "report" => {
            let Some(sess) = caller.session() else {
                return tool_error("`collab.report` can only be called by a collaboration Worker session");
            };
            let Some(meta) = sess.collab.as_ref() else {
                return tool_error("Current session is not a collaboration Worker");
            };
            let Some(status) = opt_str(&args, "status") else {
                return fq_schema_error(NAME, act, "Missing required `status` (progress | done | blocked | failed).");
            };
            let Some(summary) = opt_str(&args, "summary") else {
                return fq_schema_error(NAME, act, "Missing required `summary`.");
            };
            let artifacts: Vec<String> = args["artifacts"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            match hub.collab.record_report(hub, sess, meta, &status, &summary, artifacts) {
                Ok(v) => {
                    let msg = if v["superseded"].as_bool().unwrap_or(false) {
                        "Attempt has been superseded by a newer retry; report ignored.".into()
                    } else {
                        format!(
                            "Recorded `{status}` report for task {} (attempt status: {}).",
                            meta.task_id,
                            v["status"].as_str().unwrap_or(""),
                        )
                    };
                    tool_ok(&msg, v)
                }
                Err(e) => tool_error(&e.to_string()),
            }
        }
        "ask" => {
            let Some(sess) = caller.session() else {
                return tool_error("`collab.ask` can only be called by a collaboration Worker session");
            };
            let Some(meta) = sess.collab.as_ref() else {
                return tool_error("Current session is not a collaboration Worker");
            };
            let Some(question) = opt_str(&args, "question") else {
                return fq_schema_error(NAME, act, "Missing required `question`.");
            };
            let options: Vec<String> = args["options"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            match hub.collab.record_question(hub, meta, &question, options) {
                Ok(v) => {
                    let msg = if v["superseded"].as_bool().unwrap_or(false) {
                        "Attempt has been superseded by a newer retry; question ignored.".into()
                    } else {
                        format!(
                            "Submitted question {} to Coordinator. End your current turn to wait for their reply.",
                            v["questionId"].as_str().unwrap_or(""),
                        )
                    };
                    tool_ok(&msg, v)
                }
                Err(e) => tool_error(&e.to_string()),
            }
        }
        _ => tool_error(&format!("Unknown collab action: {}", act.name)),
    }
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn validate_confirm(
    hub: &Hub,
    caller: &CallerContext,
    act: &ActionDef,
    args: &Value,
) -> Result<(), Value> {
    match act.name {
        "apply" => {
            let Some(task_id) = opt_str(args, "taskId") else {
                return Err(fq_schema_error(NAME, act, "Missing required `taskId`."));
            };
            let target_cwd = opt_str(args, "targetCwd");
            let dry_run = args["dryRun"].as_bool().unwrap_or(false);
            // Fast non-blocking validation only (no git subprocesses on the async Tokio worker).
            hub.collab
                .validate_apply_request(hub, caller, &task_id, target_cwd.as_deref(), dry_run)
                .map_err(|e| tool_error(&e.to_string()))?;
            Ok(())
        }
        _ => Err(tool_error(&format!(
            "Unsupported collab confirmation action: {}",
            act.name
        ))),
    }
}

/// Non-blocking `dryRun: true` preview for `collab.apply`: runs once on the blocking pool
/// without queueing a confirmation card or mutating disk.
pub(crate) async fn call_dry_run_apply(
    hub: &Arc<Hub>,
    caller: &CallerContext,
    args: &Value,
) -> Value {
    let task_id = opt_str(args, "taskId").unwrap_or_default();
    let target_cwd = opt_str(args, "targetCwd");
    let h = hub.clone();
    let c = caller.clone();
    blocking_val(move || {
        match h
            .collab
            .apply_task(&h, &c, &task_id, target_cwd.as_deref(), true)
        {
            Ok(v) => {
                let conflicts = v["conflicts"].as_array().map(Vec::len).unwrap_or(0);
                let n_files = v["filesApplied"].as_array().map(Vec::len).unwrap_or(0)
                    + v["filesDeleted"].as_array().map(Vec::len).unwrap_or(0);
                let summary = if conflicts > 0 {
                    format!(
                        "Dry run found {conflicts} conflict(s) for task {task_id} (target workspace untouched)."
                    )
                } else {
                    format!("Dry run clean: would apply {n_files} file(s) from task {task_id}.")
                };
                tool_ok(&summary, v)
            }
            Err(e) => tool_error(&e.to_string()),
        }
    })
    .await
}

pub fn summarize_confirm(action: &str, args: &Value) -> Option<String> {
    match action {
        "apply" => {
            let tid = args["taskId"].as_str().unwrap_or("");
            Some(format!(
                "Apply incremental changes from Worker task {tid} into target workspace"
            ))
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
        "apply" => {
            let task_id = opt_str(args, "taskId").unwrap_or_default();
            let target_cwd = opt_str(args, "targetCwd");
            let dry_run = args["dryRun"].as_bool().unwrap_or(false);
            let h = hub.clone();
            let c = caller.clone();
            blocking_confirm(move || {
                match h.collab.apply_task(&h, &c, &task_id, target_cwd.as_deref(), dry_run) {
                    Ok(v) => {
                        let applied = v["applied"].as_bool().unwrap_or(false);
                        let conflicts = v["conflicts"].as_array().map(Vec::len).unwrap_or(0);
                        let n_files = v["filesApplied"].as_array().map(Vec::len).unwrap_or(0)
                            + v["filesDeleted"].as_array().map(Vec::len).unwrap_or(0);
                        if conflicts > 0 {
                            let summary = format!(
                                "Apply aborted with {conflicts} conflict(s); target workspace untouched."
                            );
                            return ConfirmExecResult::err_structured(
                                &summary,
                                v,
                                error_codes::CONFLICT,
                                ErrorDetail::new("console.actionFailed").param("cause", summary.as_str()),
                            );
                        }
                        let summary = if dry_run {
                            format!("Dry run clean: would apply {n_files} file(s) from task {task_id}.")
                        } else if applied {
                            format!("Applied {n_files} file(s) from task {task_id} into target workspace (staged index preserved).")
                        } else {
                            format!("No incremental changes to apply from task {task_id}.")
                        };
                        ConfirmExecResult::ok(
                            &summary,
                            v,
                            ErrorDetail::new("console.actionExecuted"),
                        )
                    }
                    Err(e) => ConfirmExecResult::from_anyhow(&e),
                }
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

/// Concise top-level schema for the promoted `spawn_subagent` shortcut (`collab.spawn`).
pub fn promoted_spawn_schema() -> Value {
    json!({
        "type": "object",
        "required": ["prompt"],
        "properties": {
            "prompt": {"type": "string", "description": "Task instructions for the Worker"},
            "title": {"type": "string", "description": "Short task title"},
            "agent": {"type": "string", "description": "Target AI agent ID (omit to use current session agent; call host.agents to list available agents)"},
            "model": {"type": "string", "description": "Optional model override"},
            "effort": {"type": "string", "description": "Optional reasoning effort override"},
            "permissionMode": {"type": "string", "enum": ["plan", "default", "acceptEdits", "auto", "bypass"], "description": "Optional permission ceiling (omit to inherit parent)"},
            "workspaceMode": {"type": "string", "enum": ["shared", "worktree"], "description": "shared (default) or isolated Git worktree (required for collab.diff/apply)"},
            "workspaceSource": {"type": "string", "enum": ["head", "working_tree"], "description": "Worktree base: head (default) or working_tree"},
            "branch": {"type": "string", "description": "Optional Git branch name when workspaceMode=worktree"},
            "readScope": {"type": "string", "enum": ["none", "parent", "siblings", "family"], "description": "Context visibility scope (default none)"},
            "runId": {"type": "string", "description": "Existing collaboration Run ID to join (auto-created if omitted)"},
            "notifyParent": {"type": "boolean", "description": "Default false (use wait_subagent in-turn); true only for fire-and-forget"}
        }
    })
}

/// Concise top-level schema for the promoted `wait_subagent` shortcut (`collab.wait`).
pub fn promoted_wait_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "runId": {"type": "string", "description": "Watch all tasks in this Run (provide runId or taskIds)"},
            "taskIds": {"type": "array", "items": {"type": "string"}, "description": "Watch specific Task IDs"},
            "cursor": {"type": "integer", "minimum": 0, "description": "Cursor from previous spawn/wait (advance with nextCursor)"},
            "waitFor": {"type": "string", "enum": ["any", "all"], "description": "any (default) or all"},
            "timeoutMs": {"type": "integer", "minimum": 100, "maximum": 300000, "description": "Max wait duration in ms (default 120000)"}
        }
    })
}

pub static ACTIONS: &[ActionDef] = &[
    ActionDef {
        name: "spawn",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Spawn a delegated collaboration Worker (auto-creates a Run if `runId` is omitted, plus Task and Attempt #1).",
        notes: "Preferred way to spawn delegated/parallel subagent Workers (max 6 active Workers per coordinator). Defaults to isolated context (`readScope: \"none\"`) and `workspaceMode: \"shared\"` (use `workspaceMode: \"worktree\"` when Workers edit files concurrently or when you want `collab.diff` / `collab.apply`; set `workspaceSource: \"working_tree\"` if Workers need uncommitted parent edits). `readOnly: true` overrides `permissionMode` with native `plan` mode (fails if the target agent lacks `plan` support). Supports `idempotencyKey` for zero-duplicate retries. Keep `notifyParent: false` whenever you coordinate Workers in the current turn with `collab.wait` or `collab.status`; only set `notifyParent: true` for fire-and-forget Workers when you will end your turn right after spawning and want an injected follow-up turn to wake your idle session later.",
        input_schema: || json!({
            "type": "object",
            "required": ["prompt"],
            "properties": {
                "runId": {"type": "string", "description": "Existing collaboration Run ID to join (auto-creates a new Run when omitted)"},
                "runTitle": {"type": "string", "description": "Optional title when auto-creating a new Run"},
                "title": {"type": "string", "description": "Short task title"},
                "prompt": {"type": "string", "description": "Task instructions sent to the Worker"},
                "agent": {"type": "string", "description": "Target AI agent ID (e.g. claude, codex, acp:<slug>); defaults to current session agent"},
                "model": {"type": "string", "description": "Optional model override for the Worker"},
                "effort": {"type": "string", "description": "Optional reasoning effort override for the Worker"},
                "permissionMode": {"type": "string", "enum": ["plan", "default", "acceptEdits", "auto", "bypass"], "description": "Optional permission mode (cannot exceed caller ceiling; ignored when `readOnly: true`)"},
                "readOnly": {"type": "boolean", "description": "Run Worker in native read-only (`plan`) mode (overrides `permissionMode`; fails if target agent lacks `plan` support; Worker can still call `collab.report` and `collab.ask`)"},
                "readScope": {"type": "string", "enum": ["none", "parent", "siblings", "family"], "description": "Context visibility scope for the Worker (default: none)"},
                "workspaceMode": {"type": "string", "enum": ["shared", "worktree"], "description": "Run in shared directory (default; avoid overlapping edits across concurrent Workers) or isolated managed Git worktree (required for `collab.diff` and `collab.apply`)"},
                "workspaceSource": {"type": "string", "enum": ["head", "working_tree"], "description": "Base for `worktree` mode: `head` (default, ignores parent uncommitted changes) or `working_tree` (includes uncommitted parent edits via a real parented snapshot commit)"},
                "baseBranch": {"type": "string", "description": "Optional Git base ref when workspaceMode=worktree and workspaceSource=head"},
                "branch": {"type": "string", "description": "Optional Git branch name for the Worker worktree"},
                "cwd": {"type": "string", "description": "Optional project directory (validated against allowedRoots for external callers)"},
                "notifyParent": {"type": "boolean", "description": "Fire-and-forget async wake-up (default false). ONLY set true when you will end your current turn after spawning and want Yi Console to auto-wake your idle parent session later by injecting a `<yi-collab-notify>` follow-up turn on completion, failure, cancellation, blocker, or question. Keep false whenever you use `collab.wait` or `collab.status` in the same turn—otherwise each Worker milestone also enqueues a redundant follow-up turn into the parent session's pending queue."},
                "idempotencyKey": {"type": "string", "description": "Optional client idempotency key (1..=128 chars)"}
            }
        }),
        example: || json!({
            "title": "Refactor auth middleware",
            "prompt": "Refactor auth middleware and run unit tests.",
            "agent": "codex",
            "workspaceMode": "worktree",
            "workspaceSource": "working_tree",
            "readScope": "none",
            "idempotencyKey": "task-auth-001"
        }),
    },
    ActionDef {
        name: "wait",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Event-driven wait for collaboration milestones (completion, failure, reports, Worker questions, approval needed).",
        notes: "Preferred way to coordinate Workers within the current turn (leave `notifyParent: false` on `collab.spawn` so Workers do not also queue redundant `<yi-collab-notify>` follow-up turns). Always pass the `cursor` / `nextCursor` from your previous `spawn`/`wait`/`status` call—passing `cursor: 0` immediately replays the initial `spawned` event on `waitFor: \"any\"`. `waitFor: \"all\"` waits until all watched tasks are terminal, but still wakes early if any task asks a question (`waiting_reply`), blocks (`blocked`), or needs approval (`waiting_approval`). Cancelling a `wait` request only releases the wait and never stops running Workers.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "runId": {"type": "string", "description": "Watch all tasks in this Run (provide `runId` or `taskIds`)"},
                "taskIds": {"type": "array", "items": {"type": "string"}, "description": "Watch specific Task IDs (provide `taskIds` or `runId`)"},
                "cursor": {"type": "integer", "minimum": 0, "description": "Event sequence cursor from the previous spawn/wait/status call (default 0; advance with `nextCursor` on every loop iteration to avoid immediate replay of already-seen `spawned`/earlier events)"},
                "waitFor": {"type": "string", "enum": ["any", "all"], "description": "`any` (default): wake on any new event including `progress` reports; `all`: wait until all watched tasks finish or any requires attention"},
                "timeoutMs": {"type": "integer", "minimum": 100, "maximum": 300000, "description": "Max wait duration in ms (default 120000)"}
            }
        }),
        example: || json!({"runId": "run-abc123", "cursor": 1, "waitFor": "any", "timeoutMs": 60000}),
    },
    ActionDef {
        name: "status",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Inspect a collaboration Run (tasks, latest attempts, outcomes, worktrees, pending questions) or list recent Runs.",
        notes: "Omit `runId` to list recent Runs owned by this caller.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "runId": {"type": "string", "description": "Optional Run ID to inspect in detail (omit to list recent Runs)"},
                "includeArchived": {"type": "boolean", "description": "Include archived Runs when listing (default false)"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Max Runs to return when listing (default 20)"}
            }
        }),
        example: || json!({"runId": "run-abc123"}),
    },
    ActionDef {
        name: "diff",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Inspect a Worker Task's pure incremental Git diff against its baseline (`snapshotCommit` or `baseCommit`), including uncommitted & new files.",
        notes: "Requires a task spawned with `workspaceMode: \"worktree\"`. Excludes parent pre-existing uncommitted files captured in `snapshotCommit`.",
        input_schema: || json!({
            "type": "object",
            "required": ["taskId"],
            "properties": {
                "taskId": {"type": "string", "description": "Target worktree-mode Task ID"},
                "maxChars": {"type": "integer", "minimum": 1000, "maximum": 200000, "description": "Max diff output characters (default 40000)"}
            }
        }),
        example: || json!({"taskId": "task-abc123", "maxChars": 40000}),
    },
    ActionDef {
        name: "apply",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Atomically 3-way apply a Worker Task's pure incremental delta into the target workspace while preserving staged & unstaged user edits (requires confirmation unless autonomous).",
        notes: "Requires a finished `workspaceMode: \"worktree\"` task (refuses actively running Workers). Never modifies `.git/index`, aborts with zero writes on any conflict, and includes Worker uncommitted new files. Pass `dryRun: true` to preview conflicts non-blockingly without queueing a confirmation card. Supports `idempotencyKey`.",
        input_schema: || json!({
            "type": "object",
            "required": ["taskId"],
            "properties": {
                "taskId": {"type": "string", "description": "Target worktree-mode Task ID"},
                "targetCwd": {"type": "string", "description": "Optional target checkout directory (defaults to task baseCwd)"},
                "dryRun": {"type": "boolean", "description": "Preview files and conflicts without writing or requiring confirmation (default false)"},
                "idempotencyKey": {"type": "string", "description": "Optional client idempotency key (1..=128 chars)"}
            }
        }),
        example: || json!({"taskId": "task-abc123", "dryRun": false}),
    },
    ActionDef {
        name: "send",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Send follow-up instructions to a Worker Task (queues on Running or wakes Blocked/Completed Worker).",
        notes: "Re-activates a `Completed` or `Blocked` task back to `Running` and cancels any pending `collab.ask` question on the attempt—use `collab.reply` instead when answering a Worker's pending `collab.ask` question. For `Failed` or `Cancelled` tasks, use `collab.retry` instead.",
        input_schema: || json!({
            "type": "object",
            "required": ["taskId", "message"],
            "properties": {
                "taskId": {"type": "string", "description": "Target Task ID"},
                "message": {"type": "string", "description": "Follow-up instructions to deliver to the Worker"}
            }
        }),
        example: || json!({"taskId": "task-abc123", "message": "Also cover the expired token edge case."}),
    },
    ActionDef {
        name: "reply",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Answer a Worker's pending `collab.ask` question and resume the Worker from `waiting_reply` to `running`.",
        notes: "Provide `questionId` (or `taskId` to answer that task's pending question) and `answer`. Prefer this over `collab.send` when a Worker is in `waiting_reply`.",
        input_schema: || json!({
            "type": "object",
            "required": ["answer"],
            "properties": {
                "questionId": {"type": "string", "description": "Pending question ID (provide `questionId` or `taskId`)"},
                "taskId": {"type": "string", "description": "Task ID whose pending question to answer (alternative to `questionId`)"},
                "answer": {"type": "string", "description": "Coordinator's answer delivered to the Worker"}
            }
        }),
        example: || json!({"questionId": "q-abc123", "answer": "Keep backwards compatibility with v1 clients."}),
    },
    ActionDef {
        name: "retry",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Retry a Failed, Cancelled, Completed, or Blocked Task as a fresh Attempt (`attemptNo + 1`) with generational isolation.",
        notes: "Late messages from previous attempts cannot affect the new attempt. Preserves original `permissionMode`/`readOnly` and reuses the task's existing worktree if present. Omitted `prompt`/`agent`/`model`/`effort` keep the task's previous values. Supports `idempotencyKey`.",
        input_schema: || json!({
            "type": "object",
            "required": ["taskId"],
            "properties": {
                "taskId": {"type": "string", "description": "Target Task ID to retry"},
                "prompt": {"type": "string", "description": "Optional revised prompt for the new attempt"},
                "agent": {"type": "string", "description": "Optional replacement AI agent"},
                "model": {"type": "string", "description": "Optional replacement model"},
                "effort": {"type": "string", "description": "Optional replacement reasoning effort"},
                "idempotencyKey": {"type": "string", "description": "Optional client idempotency key (1..=128 chars)"}
            }
        }),
        example: || json!({"taskId": "task-abc123", "prompt": "Fix the failing import and re-run tests."}),
    },
    ActionDef {
        name: "stop",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Stop a running/waiting Worker Task (or all non-terminal tasks in a Run) without deleting its session or worktree.",
        notes: "Explicit lifecycle step 1 (Stop). Provide `taskId` (stop one task) or `runId` (stop all non-terminal tasks in the Run). Preserves session transcript and worktree files for inspection or retry.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "taskId": {"type": "string", "description": "Stop a single task (provide `taskId` or `runId`)"},
                "runId": {"type": "string", "description": "Stop all non-terminal tasks in a Run (provide `runId` or `taskId`)"}
            }
        }),
        example: || json!({"taskId": "task-abc123"}),
    },
    ActionDef {
        name: "close",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Close a finished or stopped Worker's session while preserving its worktree by default.",
        notes: "Explicit lifecycle step 2 (Close). Pass `cleanupWorktree: true` to also remove the worktree if clean.",
        input_schema: || json!({
            "type": "object",
            "required": ["taskId"],
            "properties": {
                "taskId": {"type": "string"},
                "cleanupWorktree": {"type": "boolean", "description": "Also remove the managed worktree if clean (default false)"}
            }
        }),
        example: || json!({"taskId": "task-abc123", "cleanupWorktree": false}),
    },
    ActionDef {
        name: "archive",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Archive a finished collaboration Run while keeping its historical records and any uncleaned worktrees intact.",
        notes: "Explicit lifecycle step 3 (Archive). Requires all tasks in the Run to be terminal.",
        input_schema: || json!({
            "type": "object",
            "required": ["runId"],
            "properties": {
                "runId": {"type": "string"}
            }
        }),
        example: || json!({"runId": "run-abc123"}),
    },
    ActionDef {
        name: "cleanup",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Collaborator),
        summary: "Safely remove a Task's managed Git worktree once its session is closed and working tree is clean.",
        notes: "Explicit lifecycle step 4 (Cleanup). Always refuses dirty worktrees or worktrees still bound to an open session.",
        input_schema: || json!({
            "type": "object",
            "required": ["taskId"],
            "properties": {
                "taskId": {"type": "string"},
                "deleteBranch": {"type": "boolean", "description": "Delete the worktree's branch if merged (default false)"}
            }
        }),
        example: || json!({"taskId": "task-abc123", "deleteBranch": false}),
    },
    ActionDef {
        name: "report",
        access: ActionAccess::CollabSignal,
        roles: ActionRoles::WORKER,
        external: ExternalPolicy::InternalOnly,
        summary: "Worker-only: report structured progress, completion (`done`), blocker (`blocked`), or failure (`failed`) to the Coordinator.",
        notes: "Always permitted for collaboration Workers including read-only (`plan`) Workers. Reporting `done` enters `finishing` until the turn settles cleanly.",
        input_schema: || json!({
            "type": "object",
            "required": ["status", "summary"],
            "properties": {
                "status": {"type": "string", "enum": ["progress", "done", "blocked", "failed"]},
                "summary": {"type": "string", "description": "Concise summary of findings, work completed, or blocker"},
                "artifacts": {"type": "array", "items": {"type": "string"}, "description": "Optional list of modified files or produced artifact paths"}
            }
        }),
        example: || json!({"status": "done", "summary": "Refactored middleware and all 14 tests pass.", "artifacts": ["src/auth.rs"]}),
    },
    ActionDef {
        name: "ask",
        access: ActionAccess::CollabSignal,
        roles: ActionRoles::WORKER,
        external: ExternalPolicy::InternalOnly,
        summary: "Worker-only: ask the Coordinator a blocking question and transition to `waiting_reply`.",
        notes: "Always permitted for collaboration Workers including read-only (`plan`) Workers. End your turn after calling `collab.ask` to await `collab.reply`.",
        input_schema: || json!({
            "type": "object",
            "required": ["question"],
            "properties": {
                "question": {"type": "string", "description": "Clear question for the Coordinator"},
                "options": {"type": "array", "items": {"type": "string"}, "description": "Optional candidate choices"}
            }
        }),
        example: || json!({"question": "Should v1 wire fields remain supported?", "options": ["Yes, keep compat", "No, v2 only"]}),
    },
];
