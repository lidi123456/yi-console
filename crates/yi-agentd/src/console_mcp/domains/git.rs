//! `git` domain for `yi_console` and standalone external MCP (`yi-agentd mcp`):
//! read-only repository inspection (`status`, `diff`, `log`, `show`, `branches`) and
//! L2-confirmed mutations (`commit`, `checkout`), backed directly by `crate::gitops`.

use super::{blocking_confirm, blocking_val, CallCtx, ConfirmExecResult};
use crate::capabilities::CallerContext;
use crate::hub::Hub;
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{
    fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy,
};
use serde_json::{json, Value};
use std::sync::Arc;
use yi_proto::{error_codes, ErrorDetail, ExternalMcpTier};

pub const NAME: &str = "git";
pub const SUMMARY: &str = "Inspect and operate on Git repositories (status, diff, log, show, branches, commit, checkout).";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

fn resolve_git_cwd(hub: &Hub, caller: &CallerContext, args: &Value) -> Result<String, Value> {
    let norm = caller
        .resolve_and_check_path(hub, args["cwd"].as_str())
        .map_err(|msg| tool_error(&msg))?;
    Ok(norm.to_string_lossy().into_owned())
}

fn opt_paths(args: &Value) -> Option<Vec<String>> {
    args["paths"].as_array().map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    })
}

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    let hub = ctx.hub;
    let caller = ctx.caller;
    let cwd = match resolve_git_cwd(hub, caller, &args) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match act.name {
        "status" => {
            blocking_val(move || match crate::gitops::changes_with(&cwd, false, None) {
                Ok(v) => {
                    let count = v["files"].as_array().map(Vec::len).unwrap_or(0);
                    let branch = v["branch"].as_str().unwrap_or("");
                    tool_ok(&format!("Git status on `{branch}`: {count} changed file(s)."), v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "diff" => {
            let only = opt_paths(&args);
            blocking_val(move || match crate::gitops::changes_with(&cwd, true, only.as_deref()) {
                Ok(v) => {
                    let count = v["files"].as_array().map(Vec::len).unwrap_or(0);
                    tool_ok(&format!("Git diff returned {count} file(s)."), v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "log" => {
            let skip = args["skip"].as_u64().unwrap_or(0).min(10_000) as usize;
            let limit = args["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
            let query = args["query"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            blocking_val(move || match crate::gitops::log_with(&cwd, skip, limit, query.as_deref()) {
                Ok(v) => {
                    let count = v["commits"].as_array().map(Vec::len).unwrap_or(0);
                    tool_ok(&format!("Git log returned {count} commit(s)."), v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "show" => {
            let Some(hash) = args["hash"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            else {
                return fq_schema_error(NAME, act, "Missing required `hash`.");
            };
            let only = opt_paths(&args);
            blocking_val(move || match crate::gitops::show(&cwd, &hash, only.as_deref()) {
                Ok(v) => tool_ok(&format!("Commit {hash} details."), v),
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        "branches" => {
            let include_remote = args["includeRemote"].as_bool().unwrap_or(false);
            blocking_val(move || match crate::gitops::branches_with(&cwd, include_remote) {
                Ok(v) => {
                    let count = v["branches"].as_array().map(Vec::len).unwrap_or(0);
                    tool_ok(&format!("Found {count} branch(es)."), v)
                }
                Err(e) => tool_error(&e.to_string()),
            })
            .await
        }
        _ => tool_error(&format!("Unknown immediate git action: {}", act.name)),
    }
}

pub fn validate_confirm(
    hub: &Hub,
    caller: &CallerContext,
    act: &ActionDef,
    args: &Value,
) -> Result<(), Value> {
    let _cwd = resolve_git_cwd(hub, caller, args)?;
    match act.name {
        "commit" => {
            if args["message"].as_str().map(str::trim).filter(|s| !s.is_empty()).is_none() {
                return Err(fq_schema_error(NAME, act, "Missing required `message`."));
            }
            if opt_paths(args).filter(|p| !p.is_empty()).is_none() {
                return Err(fq_schema_error(
                    NAME,
                    act,
                    "Missing required non-empty `paths` array (call `git.status` first to select files).",
                ));
            }
            Ok(())
        }
        "checkout" => {
            if args["branch"].as_str().map(str::trim).filter(|s| !s.is_empty()).is_none() {
                return Err(fq_schema_error(NAME, act, "Missing required `branch`."));
            }
            Ok(())
        }
        _ => Err(tool_error(&format!(
            "Unsupported git confirmation action: {}",
            act.name
        ))),
    }
}

pub fn summarize_confirm(action: &str, args: &Value) -> Option<String> {
    match action {
        "commit" => {
            let msg = args["message"]
                .as_str()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .trim();
            Some(format!("Git commit: \"{msg}\""))
        }
        "checkout" => {
            let br = args["branch"].as_str().unwrap_or("");
            let create = args["create"].as_bool().unwrap_or(false);
            if create {
                Some(format!("Create and checkout Git branch `{br}`"))
            } else {
                Some(format!("Checkout Git branch `{br}`"))
            }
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
    let cwd = match resolve_git_cwd(hub, caller, args) {
        Ok(c) => c,
        Err(v) => {
            return ConfirmExecResult {
                value: v,
                detail: None,
                error_code: Some(error_codes::FORBIDDEN),
            };
        }
    };
    match act.name {
        "commit" => {
            let message = args["message"].as_str().unwrap_or("").trim().to_string();
            let paths = opt_paths(args).unwrap_or_default();
            blocking_confirm(move || match crate::gitops::commit(&cwd, &paths, &message) {
                Ok(v) => {
                    let sha = v["commit"].as_str().unwrap_or("").to_string();
                    ConfirmExecResult::ok(
                        &format!("Created commit {sha}."),
                        v,
                        ErrorDetail::new("console.actionExecuted"),
                    )
                }
                Err(e) => ConfirmExecResult::from_anyhow(&e),
            })
            .await
        }
        "checkout" => {
            let branch = args["branch"].as_str().unwrap_or("").trim().to_string();
            let create = args["create"].as_bool().unwrap_or(false);
            let base = args["base"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            blocking_confirm(move || {
                match crate::gitops::checkout(&cwd, &branch, create, base.as_deref()) {
                    Ok(v) => ConfirmExecResult::ok(
                        &format!("Checked out branch `{branch}`."),
                        v,
                        ErrorDetail::new("console.actionExecuted"),
                    ),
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

pub static ACTIONS: &[ActionDef] = &[
    ActionDef {
        name: "status",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Show current Git branch, HEAD commit, and changed files without full patch bodies.",
        notes: "Strictly read-only; path checked against allowedRoots for external callers.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path"}
            }
        }),
        example: || json!({}),
    },
    ActionDef {
        name: "diff",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Inspect uncommitted working-tree and staged Git diffs vs HEAD (including untracked files; optionally filtered to specific repo-relative `paths`).",
        notes: "Inspects uncommitted changes only (for a past commit, use `git.show`). Paths must be repo-relative without `..`; omit `paths` to return all changed files (passing an empty array `[]` returns zero files).",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path"},
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Optional repo-relative file paths to include (omit for all changed files)"}
            }
        }),
        example: || json!({"paths": ["src/main.rs"]}),
    },
    ActionDef {
        name: "log",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List recent Git commits with optional pagination (`skip`, `limit`) and search `query`.",
        notes: "Strictly read-only.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path"},
                "skip": {"type": "integer", "minimum": 0, "description": "Number of commits to skip for pagination (default 0)"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Max commits to return (default 20)"},
                "query": {"type": "string", "description": "Optional filter matching commit subject/author/hash"}
            }
        }),
        example: || json!({"limit": 15}),
    },
    ActionDef {
        name: "show",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "Show commit metadata, changed file stats, and (when `paths` is provided) unified diffs for a single commit `hash`.",
        notes: "Requires a hex commit hash (e.g. from `git.log`). Omitting `paths` returns commit metadata and changed file statuses/line counts with empty `diff` strings; pass a non-empty repo-relative `paths` array to fetch actual unified diff bodies (passing `[]` returns an empty file list).",
        input_schema: || json!({
            "type": "object",
            "required": ["hash"],
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path"},
                "hash": {"type": "string", "description": "Hex commit hash (e.g. from `git.log`)"},
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Optional repo-relative file paths to fetch unified diff bodies for (omit for metadata and file stats with empty diffs; passing `[]` returns zero files)"}
            }
        }),
        example: || json!({"hash": "a1b2c3d"}),
    },
    ActionDef {
        name: "branches",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List local (and optionally remote) Git branches.",
        notes: "Strictly read-only.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path"},
                "includeRemote": {"type": "boolean", "description": "Also include remote-tracking branches (default false)"}
            }
        }),
        example: || json!({"includeRemote": false}),
    },
    ActionDef {
        name: "commit",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Stage specified repo-relative `paths` and create a Git commit (requires confirmation unless autonomous).",
        notes: "L2 confirm-gated; requires `Developer` tier externally. Uses an isolated temporary Git index so ONLY the listed repo-relative `paths` are staged and committed (other pre-staged files remain untouched). Always pass explicit repo-relative `paths` without `..`.",
        input_schema: || json!({
            "type": "object",
            "required": ["message", "paths"],
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path"},
                "message": {"type": "string", "description": "Commit message"},
                "paths": {"type": "array", "minItems": 1, "items": {"type": "string"}, "description": "Non-empty list of repo-relative file paths to commit"}
            }
        }),
        example: || json!({"message": "feat: add collab apply", "paths": ["src/collab.rs"]}),
    },
    ActionDef {
        name: "checkout",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Switch to an existing branch or create and checkout a new branch (requires confirmation unless autonomous).",
        notes: "L2 confirm-gated; requires `Developer` tier externally. Set `create: true` to create a new branch (optionally from `base`); when `create` is false (default), switches to an existing local or remote-tracking branch and ignores `base`.",
        input_schema: || json!({
            "type": "object",
            "required": ["branch"],
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path"},
                "branch": {"type": "string", "description": "Target branch name"},
                "create": {"type": "boolean", "description": "Create a new branch (`git checkout -b`) instead of switching to an existing branch (default false)"},
                "base": {"type": "string", "description": "Optional start-point branch/ref; only used when `create: true`"}
            }
        }),
        example: || json!({"branch": "feat/new-branch", "create": true}),
    },
];
