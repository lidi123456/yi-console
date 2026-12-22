//! `worktree` domain for `yi_console` (Yi Console managed Git worktrees & session bindings).

use super::{blocking_confirm, blocking_val, CallCtx, ConfirmExecResult};
use crate::capabilities::CallerContext;
use crate::hub::{EnterWorktreeOutcome, Hub, RenameWorktreeOpts};
use crate::mcp::{tool_error, tool_ok};
use crate::mcp_domain::{fq_schema_error, ActionAccess, ActionDef, ActionRoles, DomainEntry, ExternalPolicy};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use yi_proto::{error_codes, DaemonSettings, ErrorDetail, ExternalMcpTier};

pub const NAME: &str = "worktree";
pub const SUMMARY: &str = "Manage Yi Console Git worktrees and session bindings (enter, rename, list, add, remove, prune).";

pub const ENTRY: DomainEntry = DomainEntry {
    name: NAME,
    summary: SUMMARY,
    actions: ACTIONS,
};

fn path_matches(a: &str, b: &str) -> bool {
    if crate::gitops::norm_path_key(a) == crate::gitops::norm_path_key(b) {
        return true;
    }
    crate::gitops::canonical_path_key(a) == crate::gitops::canonical_path_key(b)
}

fn has_bound_open_session(hub: &Hub, path: &str) -> bool {
    hub.list().iter().any(|s| {
        s.workspace_dir.is_none()
            && (s.parent_id.is_none() || s.collab.is_some())
            && path_matches(&s.cwd, path)
    })
}

fn occupied_worktree_keys(hub: &Hub) -> HashSet<String> {
    let mut keys = HashSet::new();
    for s in hub.list() {
        if s.workspace_dir.is_none() && (s.parent_id.is_none() || s.collab.is_some()) {
            keys.insert(crate::gitops::norm_path_key(&s.cwd));
            keys.insert(crate::gitops::canonical_path_key(&s.cwd));
        }
    }
    keys
}

fn resolve_worktree_cwd(hub: &Hub, caller: &CallerContext, args: &Value) -> Result<String, Value> {
    let norm = caller
        .resolve_and_check_path(hub, args["cwd"].as_str())
        .map_err(|msg| tool_error(&msg))?;
    Ok(norm.to_string_lossy().into_owned())
}

fn path_within_managed_root(wt_root: &Path, candidate: &Path) -> bool {
    let root_c = crate::capabilities::policy::canonicalize_best_effort(wt_root);
    let cand_c = crate::capabilities::policy::canonicalize_best_effort(candidate);
    crate::capabilities::policy::path_within(&cand_c, &root_c)
}

/// Shared repo `cwd` + target worktree `path` authorization for `worktree.remove` (used identically
/// in `validate_confirm` and `execute_confirm_with_detail`). Permits managed worktrees living under
/// Yi Console's `worktree_root` even when external `allowedRoots` only lists project repositories
/// (actual repo ownership is verified by `preflight_worktree_remove` against the authorized `cwd`).
fn resolve_and_check_remove_args(
    hub: &Hub,
    caller: &CallerContext,
    act: &ActionDef,
    args: &Value,
) -> Result<(String, String), Value> {
    let Some(raw_path) = args["path"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(fq_schema_error("worktree", act, "Missing required worktree `path`."));
    };
    let cwd = resolve_worktree_cwd(hub, caller, args)?;
    let candidate = if Path::new(raw_path).is_absolute() || raw_path.starts_with('~') {
        crate::paths::expand(raw_path)
    } else {
        caller.effective_cwd(hub).join(raw_path)
    };
    let wt_root = crate::gitops::worktree_root(&hub.settings.read().unwrap());
    let authorized_path = match caller.check_path(&candidate) {
        Ok(p) => p,
        Err(err) => {
            if path_within_managed_root(&wt_root, &candidate) {
                crate::capabilities::policy::canonicalize_best_effort(&candidate)
            } else {
                return Err(tool_error(&err));
            }
        }
    };
    Ok((cwd, authorized_path.to_string_lossy().into_owned()))
}

pub async fn call(ctx: &CallCtx<'_>, act: &'static ActionDef, args: Value) -> Value {
    let hub = ctx.hub;
    let caller = ctx.caller;
    match act.name {
        "list" => {
            let cwd = match resolve_worktree_cwd(hub, caller, &args) {
                Ok(c) => c,
                Err(e) => return e,
            };
            let (h, a) = (hub.clone(), args);
            blocking_val(move || call_worktree_list(&h, &cwd, &a)).await
        }
        "enter" => {
            let Some(sess) = caller.bound_session(hub) else {
                return tool_error("worktree.enter requires a bound session");
            };
            if let Err(msg) = caller.check_session_access(hub, &sess, true) {
                return tool_error(&msg);
            }
            let (h, sid, a) = (hub.clone(), sess.id, args);
            blocking_val(move || call_worktree_enter(&h, &sid, act, &a)).await
        }
        "rename" => {
            let Some(sess) = caller.bound_session(hub) else {
                return tool_error("worktree.rename requires a bound session");
            };
            if let Err(msg) = caller.check_session_access(hub, &sess, true) {
                return tool_error(&msg);
            }
            let (h, sid, a) = (hub.clone(), sess.id, args);
            blocking_val(move || call_worktree_rename(&h, &sid, act, &a)).await
        }
        _ => tool_error(&format!("Unknown action: {NAME}.{}", act.name)),
    }
}

pub fn validate_confirm(
    hub: &Hub,
    caller: &CallerContext,
    act: &ActionDef,
    args: &Value,
) -> Result<(), Value> {
    match act.name {
        "add" => {
            resolve_worktree_cwd(hub, caller, args)?;
            Ok(())
        }
        "remove" => {
            let (_cwd, path) = resolve_and_check_remove_args(hub, caller, act, args)?;
            // Guard: never remove a worktree that still has an open session attached (canonicalized match)
            if has_bound_open_session(hub, &path) {
                return Err(tool_error("Cannot remove worktree while an open session is still bound to it"));
            }
            Ok(())
        }
        "prune" => {
            resolve_worktree_cwd(hub, caller, args)?;
            Ok(())
        }
        _ => Err(tool_error(&format!(
            "Unsupported confirmation action: {NAME}.{}",
            act.name
        ))),
    }
}

pub fn summarize_confirm(action: &str, args: &Value) -> Option<String> {
    Some(match action {
        "add" => format!(
            "Create managed worktree (branch={})",
            args["branch"]
                .as_str()
                .or_else(|| args["branchSlug"].as_str())
                .unwrap_or("auto")
        ),
        "remove" => format!(
            "Remove worktree {}",
            args["path"].as_str().unwrap_or("")
        ),
        "prune" => "Prune clean merged worktrees".into(),
        _ => return None,
    })
}

pub(crate) async fn execute_confirm_with_detail(
    hub: &Arc<Hub>,
    caller: &CallerContext,
    settings: &DaemonSettings,
    act: &ActionDef,
    args: &Value,
) -> ConfirmExecResult {
    let cwd = match resolve_worktree_cwd(hub, caller, args) {
        Ok(c) => c,
        Err(v) => {
            let msg = v["content"][0]["text"].as_str().unwrap_or("Invalid workspace path").to_string();
            return ConfirmExecResult::err(
                &msg,
                error_codes::FORBIDDEN,
                ErrorDetail::new("console.actionFailed").param("cause", msg.as_str()),
            );
        }
    };
    let principal_id = caller.is_external().then(|| caller.principal_id().to_string());
    match act.name {
        "add" => {
            let h = hub.clone();
            let settings = settings.clone();
            let name = args["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let branch = args["branch"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let branch_slug = args["branchSlug"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let base = args["base"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            blocking_confirm(move || {
                let root = crate::gitops::worktree_root(&settings);
                let res = if let Some(n) = name.as_deref() {
                    let effective_branch = branch.clone().or_else(|| {
                        branch_slug
                            .as_deref()
                            .and_then(crate::gitops::parse_generated_branch_name)
                    });
                    crate::gitops::worktree_add_with(
                        &root,
                        &cwd,
                        n,
                        effective_branch.as_deref(),
                        base.as_deref(),
                        false,
                        true,
                    )
                } else {
                    let style = crate::gitops::effective_worktree_codename_style(&settings);
                    let folder = crate::gitops::pick_worktree_codename(
                        &root,
                        &cwd,
                        &uuid::Uuid::new_v4().to_string(),
                        style,
                    );
                    let parsed = branch_slug
                        .as_deref()
                        .and_then(crate::gitops::parse_generated_branch_name);
                    crate::gitops::worktree_add_session(
                        &root,
                        &cwd,
                        &folder,
                        branch.as_deref(),
                        parsed.as_deref(),
                        base.as_deref(),
                        false,
                    )
                    .map(|(wt_path, wt)| json!({"path": wt_path, "branch": wt.branch, "repo": wt.repo_root}))
                };
                match res {
                    Ok(v) => {
                        let path = v["path"].as_str().unwrap_or("").to_string();
                        let br = v["branch"].as_str().unwrap_or("").to_string();
                        if let Some(ref pid) = principal_id {
                            if !path.is_empty() {
                                let _ = h.store.record_principal_resource(
                                    pid,
                                    "worktree",
                                    &path,
                                    crate::util::now_ms(),
                                );
                            }
                        }
                        ConfirmExecResult::ok(
                            &format!("Created managed worktree at {path} (branch `{br}`)."),
                            v,
                            ErrorDetail::new("console.resultWorktreeAdded")
                                .param("path", path)
                                .param("branch", br),
                        )
                    }
                    Err(e) => ConfirmExecResult::from_anyhow(&e),
                }
            })
            .await
        }
        "remove" => {
            let (cwd, path) = match resolve_and_check_remove_args(hub, caller, act, args) {
                Ok(pair) => pair,
                Err(v) => {
                    let msg = v["content"][0]["text"]
                        .as_str()
                        .unwrap_or("Invalid worktree removal path")
                        .to_string();
                    return ConfirmExecResult::err(
                        &msg,
                        error_codes::FORBIDDEN,
                        ErrorDetail::new("console.actionFailed").param("cause", msg.as_str()),
                    );
                }
            };
            let h = hub.clone();
            let delete_branch = args["deleteBranch"].as_bool().unwrap_or(false);
            blocking_confirm(move || {
                // Re-validate active session bindings right before removal to eliminate TOCTOU after user approval
                if has_bound_open_session(&h, &path) {
                    return ConfirmExecResult::err(
                        "Cannot remove worktree while an open session is still bound to it",
                        error_codes::CONFLICT,
                        ErrorDetail::new("console.worktreeBoundToSession"),
                    );
                }
                let root = crate::gitops::worktree_root(&h.settings.read().unwrap());
                let resolved = match crate::gitops::preflight_worktree_remove(&root, Some(&cwd), &path, false) {
                    Ok(r) => r,
                    Err(e) => return ConfirmExecResult::from_anyhow(&e),
                };
                crate::worktree_config::run_trusted_archive_hook_if_any(&cwd, &resolved, None);
                h.delete_workspace_terminals(&resolved);
                match crate::gitops::worktree_remove_in_repo(&cwd, &resolved, false, delete_branch) {
                    Ok(()) => ConfirmExecResult::ok(
                        &format!("Removed clean worktree {path}."),
                        json!({"ok": true, "path": path, "deleteBranch": delete_branch}),
                        ErrorDetail::new("console.resultWorktreeRemoved").param("path", path.as_str()),
                    ),
                    Err(e) => ConfirmExecResult::from_anyhow(&e),
                }
            })
            .await
        }
        "prune" => {
            let h = hub.clone();
            let delete_branches = args["deleteBranches"].as_bool().unwrap_or(false);
            let paths: Option<Vec<String>> = args["paths"].as_array().map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            });
            blocking_confirm(move || {
                let occupied = occupied_worktree_keys(&h);
                let cwd_cb = cwd.clone();
                match crate::gitops::worktree_prune_excluding_with_hook(
                    &cwd,
                    paths.as_deref(),
                    delete_branches,
                    &occupied,
                    |wt_path| {
                        crate::worktree_config::run_trusted_archive_hook_if_any(&cwd_cb, wt_path, None);
                        h.delete_workspace_terminals(wt_path);
                    },
                ) {
                    Ok(v) => {
                        let removed = v["removed"].as_array().map(Vec::len).unwrap_or(0);
                        let skipped = v["skipped"].as_array().map(Vec::len).unwrap_or(0);
                        ConfirmExecResult::ok(
                            &format!("Pruned {removed} clean merged worktree(s) ({skipped} skipped)."),
                            v,
                            ErrorDetail::new("console.resultWorktreePruned")
                                .param("removed", removed as u64)
                                .param("skipped", skipped as u64),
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

fn call_worktree_list(hub: &Hub, cwd: &str, args: &Value) -> Value {
    let details = args["details"].as_bool().unwrap_or(true);
    let mut res = match crate::gitops::worktrees_with(cwd, details) {
        Ok(v) => v,
        Err(e) => return tool_error(&format!("Failed to list worktrees: {e}")),
    };
    let sessions = hub.list();
    if let Some(arr) = res["worktrees"].as_array_mut() {
        for wt in arr.iter_mut() {
            let wt_path = wt["path"].as_str().unwrap_or("");
            let bound: Vec<Value> = sessions
                .iter()
                .filter(|s| {
                    s.workspace_dir.is_none()
                        && (s.parent_id.is_none() || s.collab.is_some())
                        && path_matches(&s.cwd, wt_path)
                })
                .map(|s| {
                    json!({
                        "sessionId": s.id,
                        "title": s.title,
                        "tool": s.tool.as_str(),
                        "status": s.status,
                        "managed": s.worktree.as_ref().is_some_and(|w| !w.attached),
                    })
                })
                .collect();
            wt["sessions"] = json!(bound);
        }
    }
    let mut text = format!(
        "Worktrees for repo {} (defaultBranch={}):\n",
        res["repo"].as_str().unwrap_or(cwd),
        res["defaultBranch"].as_str().unwrap_or("")
    );
    for wt in res["worktrees"].as_array().into_iter().flatten() {
        let br = wt["branch"].as_str().unwrap_or("(detached)");
        let cur = if wt["isCurrent"].as_bool().unwrap_or(false) { " [current]" } else { "" };
        let main = if wt["isMain"].as_bool().unwrap_or(false) { " [main]" } else { "" };
        let sess_cnt = wt["sessions"].as_array().map(Vec::len).unwrap_or(0);
        text.push_str(&format!(
            "- {br}{cur}{main} path={} sessions={sess_cnt} dirty={} merged={}\n",
            wt["path"].as_str().unwrap_or(""),
            wt["dirtyCount"].as_u64().unwrap_or(0),
            wt["merged"].as_bool().unwrap_or(false),
        ));
    }
    tool_ok(&text, res)
}

fn call_worktree_enter(hub: &Arc<Hub>, caller_sid: &str, act: &ActionDef, args: &Value) -> Value {
    let name = args["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let explicit_branch = args["branch"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let raw_slug = args["branchSlug"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let resolved_branch: Option<String> = if let Some(b) = explicit_branch {
        Some(b.to_string())
    } else if let Some(raw) = raw_slug {
        let Some(parsed) = crate::gitops::parse_generated_branch_name(raw) else {
            return fq_schema_error(
                "worktree",
                act,
                "Invalid `branchSlug`: expected a concise Git branch name (e.g. `refactor/isolate-module`).",
            );
        };
        Some(parsed)
    } else {
        None
    };
    let base = args["base"].as_str().map(str::trim).filter(|s| !s.is_empty());
    match hub.schedule_or_enter_worktree(caller_sid, name, resolved_branch.as_deref(), base) {
        Ok(EnterWorktreeOutcome::Immediate(info)) => {
            let br = info
                .worktree
                .as_ref()
                .map(|w| w.branch.as_str())
                .unwrap_or("");
            tool_ok(
                &format!(
                    "Migrated session {} into managed Git worktree at {} (branch `{br}`). Future turns will run in the isolated worktree.",
                    info.id, info.cwd
                ),
                json!({
                    "sessionId": info.id,
                    "cwd": info.cwd,
                    "worktree": info.worktree,
                    "scheduled": false,
                }),
            )
        }
        Ok(EnterWorktreeOutcome::Scheduled) => {
            let branch_label = resolved_branch.as_deref().unwrap_or("auto");
            tool_ok(
                &format!(
                    "Scheduled in-place migration of session {caller_sid} into a managed Git worktree (branch `{branch_label}`). Migration will execute automatically as soon as this turn finishes; wrap up the current turn without making further edits in the main directory."
                ),
                json!({
                    "sessionId": caller_sid,
                    "scheduled": true,
                    "deferredUntilTurnEnd": true,
                    "branch": resolved_branch,
                    "base": base,
                    "name": name,
                }),
            )
        }
        Err(e) => tool_error(&e.to_string()),
    }
}

fn call_worktree_rename(hub: &Arc<Hub>, caller_sid: &str, act: &ActionDef, args: &Value) -> Value {
    let raw_branch = args["branch"]
        .as_str()
        .or_else(|| args["branchSlug"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(branch) = raw_branch else {
        return fq_schema_error("worktree", act, "Missing required `branch` (e.g. `feat/add-oauth` or `fix/login-timeout`).");
    };
    let expected_branch = args["expectedBranch"].as_str();
    let only_if_temporary = args["onlyIfTemporary"].as_bool().unwrap_or(false);
    match hub.rename_session_worktree(
        caller_sid,
        RenameWorktreeOpts {
            branch,
            expected_branch,
            only_if_temporary,
            resolve_collision: only_if_temporary,
            from_ai: true,
        },
    ) {
        Ok(res) => {
            let mut parts = Vec::new();
            if res["branchChanged"].as_bool().unwrap_or(false) {
                parts.push(format!(
                    "branch={} -> {}",
                    res["oldBranch"].as_str().unwrap_or(""),
                    res["branch"].as_str().unwrap_or("")
                ));
            } else if let Some(br) = res["branch"].as_str().filter(|s| !s.is_empty()) {
                parts.push(format!("branch={br}"));
            }
            if let Some(skip) = res["branchSkippedReason"].as_str().filter(|s| !s.is_empty()) {
                parts.push(format!("branchSkipped: {skip}"));
            }
            let summary = if parts.is_empty() {
                "Worktree branch unchanged.".to_string()
            } else {
                format!("Updated worktree branch: {}", parts.join(", "))
            };
            tool_ok(&summary, res)
        }
        Err(e) => fq_schema_error("worktree", act, &e.to_string()),
    }
}

pub static ACTIONS: &[ActionDef] = &[
    ActionDef {
        name: "list",
        access: ActionAccess::ReadOnly,
        roles: ActionRoles::MAIN_AND_SIDE,
        external: ExternalPolicy::Allow(ExternalMcpTier::Readonly),
        summary: "List all Git worktrees of the current repository enriched with Yi Console session bindings.",
        notes: "Shows which sessions own each worktree, dirty counts, and merge status.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path (for external MCP callers)"},
                "details": {"type": "boolean", "description": "Include dirty/ahead/merged details (default true)"}
            }
        }),
        example: || json!({"details": true}),
    },
    ActionDef {
        name: "enter",
        access: ActionAccess::ScopedWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::RequireAnchor(ExternalMcpTier::Developer),
        summary: "Migrate the current main-directory session in-place into a new Yi Console managed worktree.",
        notes: "Migrates THIS session in-place (unlike `worktree.add`, which creates a standalone unbound worktree). When called during an active turn, migration is deferred until TurnEnd—stop making further edits in the main directory and wrap up the turn so migration executes cleanly. Automatically copies gitignored `.env*`, symlinks `node_modules`/`.venv`, updates sidebar binding, and preserves conversation context.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "branch": {"type": "string", "description": "Optional branch name (e.g. feat/add-oauth, refactor/isolate-module; defaults to a temporary placeholder tmp/<codename>)"},
                "branchSlug": {"type": "string", "description": "Optional legacy alias for `branch`"},
                "base": {"type": "string", "description": "Optional base branch/ref (defaults to HEAD)"},
                "name": {"type": "string", "description": "Optional worktree folder name"}
            }
        }),
        example: || json!({"branch": "refactor/isolate-module"}),
    },
    ActionDef {
        name: "rename",
        access: ActionAccess::SelfMetaWrite,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::RequireAnchor(ExternalMcpTier::Collaborator),
        summary: "Rename the current session's managed Git worktree branch.",
        notes: "Only renames the Git branch of the current session's managed, unpushed worktree (e.g. `feat/custom-naming`, `fix/login-timeout`). Optional guards `expectedBranch` and `onlyIfTemporary` skip renaming if the branch was already changed. Never alters main-directory branches, attached worktrees, switched-out/detached HEAD branches, pushed branches (with upstream), side-chat branches, or review side chats.",
        input_schema: || json!({
            "type": "object",
            "required": ["branch"],
            "properties": {
                "branch": {"type": "string", "description": "Target Git branch name (e.g. feat/custom-naming, fix/login-timeout)"},
                "expectedBranch": {"type": "string", "description": "Optional guard: only rename if the managed worktree is still on this exact branch name"},
                "onlyIfTemporary": {"type": "boolean", "description": "Optional guard: only rename if the worktree branch is still a temporary placeholder branch"}
            }
        }),
        example: || json!({"branch": "fix/login-timeout"}),
    },
    ActionDef {
        name: "add",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Developer),
        summary: "Create a new standalone Yi Console managed Git worktree under worktree_root (not bound to the current session; requires confirmation unless autonomous).",
        notes: "Creates an unbound worktree (use `worktree.enter` to migrate the current session in-place, or `collab.spawn` with `workspaceMode: \"worktree\"` for an isolated subagent Worker). Prepares `.env*` copies and dependency symlinks automatically.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path (for external MCP callers)"},
                "name": {"type": "string", "description": "Optional worktree folder name (auto-generated codename when omitted)"},
                "branch": {"type": "string", "description": "Optional branch name (e.g. feat/parallel-experiment; defaults to tmp/<codename>)"},
                "branchSlug": {"type": "string", "description": "Optional legacy alias for `branch`"},
                "base": {"type": "string", "description": "Optional base branch/ref (defaults to HEAD)"},
                "idempotencyKey": {"type": "string", "description": "Optional client idempotency key (1..=128 chars)"}
            }
        }),
        example: || json!({"branch": "feat/parallel-experiment"}),
    },
    ActionDef {
        name: "remove",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Operator),
        summary: "Safely remove a clean Git worktree that has no bound open sessions (requires confirmation unless autonomous).",
        notes: "Refuses dirty worktrees or worktrees still bound to an open session.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path (for external MCP callers)"},
                "path": {"type": "string", "description": "Absolute worktree directory path from `worktree.list`"},
                "deleteBranch": {"type": "boolean", "description": "Also delete the worktree's local branch if merged (default false)"}
            },
            "required": ["path"]
        }),
        example: || json!({"path": "/home/user/.yi-console/worktrees/repo/amber-fox", "deleteBranch": false}),
    },
    ActionDef {
        name: "prune",
        access: ActionAccess::Confirm,
        roles: ActionRoles::MAIN,
        external: ExternalPolicy::Allow(ExternalMcpTier::Operator),
        summary: "Safely batch-prune clean, merged Git worktrees (requires confirmation unless autonomous).",
        notes: "When `paths` is omitted, scans and removes ALL clean, merged, session-free worktrees for the repo. Always skips dirty, unmerged, or open-session-bound worktrees.",
        input_schema: || json!({
            "type": "object",
            "properties": {
                "cwd": {"type": "string", "description": "Optional repository directory path (for external MCP callers)"},
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Optional subset of worktree paths to prune (omit to scan all eligible worktrees)"},
                "deleteBranches": {"type": "boolean", "description": "Also delete local branches of pruned merged worktrees (default false)"}
            }
        }),
        example: || json!({"deleteBranches": false}),
    },
];


