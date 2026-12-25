//! RPC dispatch for Git operations, worktrees, forge/PRs, and Code Review.

use super::s;
use crate::hub::Hub;
use anyhow::Result;
use yi_proto::*;
use serde_json::{json, Value};
use std::sync::Arc;

fn parse_review_target(p: &Value) -> Result<Option<crate::review_service::ReviewTarget>> {
    use crate::review_service::ReviewTarget;
    let raw_agent = p["agent"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let raw_tool = p["tool"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let raw_acp = p["acpAgentId"].as_str().map(str::trim).filter(|s| !s.is_empty());

    let parse_one = |raw: &str| -> Result<ReviewTarget> {
        if raw == "acp" {
            return Ok(ReviewTarget::AnyCustomAcp);
        }
        if matches!(raw, "shell" | "files" | "browser") {
            return Ok(ReviewTarget::Unsupported(raw.to_string()));
        }
        if let Ok(aid) = AgentId::try_new(raw) {
            return Ok(ReviewTarget::Agent(aid));
        }
        Err(AppError::coded(
            error_codes::INVALID_PARAMS,
            "session.unknownTool",
            format!("Unknown tool: {raw}"),
        )
        .param("tool", raw)
        .param("agent", raw)
        .into())
    };

    let combined = match (raw_agent, raw_tool) {
        (Some(a), Some(t)) => {
            let ta = parse_one(a)?;
            let tt = parse_one(t)?;
            if ta == tt {
                Some(ta)
            } else {
                match (ta, tt) {
                    (ReviewTarget::Agent(id), ReviewTarget::AnyCustomAcp)
                    | (ReviewTarget::AnyCustomAcp, ReviewTarget::Agent(id))
                        if id.is_custom_acp() =>
                    {
                        Some(ReviewTarget::Agent(id))
                    }
                    _ => {
                        return Err(AppError::coded(
                            error_codes::INVALID_PARAMS,
                            "session.conflictingAgent",
                            format!("Conflicting target fields: agent `{a}` does not match tool `{t}`"),
                        )
                        .into());
                    }
                }
            }
        }
        (Some(a), None) => Some(parse_one(a)?),
        (None, Some(t)) => Some(parse_one(t)?),
        (None, None) => None,
    };

    if let Some(acp) = raw_acp {
        let custom_id = AgentId::custom_acp(acp).map_err(|_| {
            AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.unknownTool",
                format!("Unknown tool: {acp}"),
            )
            .param("tool", acp)
            .param("agent", acp)
        })?;
        return match combined {
            None | Some(ReviewTarget::AnyCustomAcp) => Ok(Some(ReviewTarget::Agent(custom_id))),
            Some(ReviewTarget::Agent(id)) if id == custom_id => Ok(Some(ReviewTarget::Agent(id))),
            Some(ReviewTarget::Agent(id)) => {
                let msg = if let Some(s) = id.custom_acp_slug() {
                    format!("Conflicting custom ACP agent IDs: `{s}` vs `{acp}`")
                } else {
                    format!("acpAgentId `{acp}` cannot be combined with `{}`", id.as_str())
                };
                Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "session.conflictingAgent",
                    msg,
                )
                .into())
            }
            Some(ReviewTarget::Unsupported(name)) => Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "session.conflictingAgent",
                format!("acpAgentId `{acp}` cannot be combined with `{name}`"),
            )
            .into()),
        };
    }

    Ok(combined)
}

pub(super) async fn dispatch(
    hub: &Arc<Hub>,
    method: &str,
    p: Value,
) -> Result<Value> {
    use methods::*;
    Ok(match method {
        REVIEW_FINDINGS_GET => {
            let h = hub.clone();
            let sid = s(&p, "sessionId")?.trim().to_string();
            tokio::task::spawn_blocking(move || {
                crate::review_service::get_review_snapshot(&h, &sid)
                    .map(|snap| crate::review_service::snapshot_to_json(&snap))
            })
            .await??
        }
        REVIEW_FINDING_RESOLVE => {
            let h = hub.clone();
            let sid = s(&p, "sessionId")?.trim().to_string();
            let finding_id = s(&p, "findingId")?.trim().to_string();
            let status = s(&p, "status")?.trim().to_string();
            let note = p["note"].as_str().unwrap_or("").to_string();
            let ref_id = p["refId"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::review_service::resolve_finding(
                    &h,
                    &sid,
                    &finding_id,
                    &status,
                    &note,
                    ref_id.as_deref(),
                    "user",
                )
            })
            .await??
        }
        REVIEW_START => {
            let h = hub.clone();
            let parent_session_id = s(&p, "parentSessionId")?.trim().to_string();
            let agent = parse_review_target(&p)?;
            let str_vec = |k: &str| -> Vec<String> {
                p[k].as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default()
            };
            let input = crate::review_service::StartReviewInput {
                parent_session_id,
                scope: p["scope"].as_str().map(str::to_string),
                uncommitted_filter: p["uncommittedFilter"].as_str().map(str::to_string),
                base: p["base"].as_str().map(str::to_string),
                target: p["target"].as_str().map(str::to_string),
                include_uncommitted: p["includeUncommitted"].as_bool(),
                commits: str_vec("commits"),
                range: p["range"].as_str().map(str::to_string),
                excluded_files: str_vec("excludedFiles"),
                agent,
                model: p["model"].as_str().map(str::to_string),
                effort: p["effort"].as_str().map(str::to_string),
                account_id: p["accountId"].as_str().map(str::to_string),
                permission_mode: p["permissionMode"].as_str().map(str::to_string),
                focus: p["focus"].as_str().map(str::to_string),
                ai_dispatched: false,
                inherit_parent_client_mcp: p["inheritParentClientMcp"].as_bool(),
            };
            let (session, meta) = tokio::task::spawn_blocking(move || {
                crate::review_service::start_review(&h, input)
            })
            .await??;
            json!({ "session": session, "reviewMeta": meta })
        }
        GIT_CHANGES => {
            let cwd = s(&p, "cwd")?.to_string();
            let with_diff = p["diff"].as_bool().unwrap_or(true);
            let only: Option<Vec<String>> = p["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::changes_with(&cwd, with_diff, only.as_deref())).await??
        }
        GIT_STATUS => {
            let cwd = s(&p, "cwd")?;
            let start_gen = hub.worktree_sync_gen();
            let val = crate::statusline::git_info(cwd).await.unwrap_or(Value::Null);
            if let Some(branch) = val["branch"].as_str() {
                hub.sync_worktree_branch_for_cwd_if_fresh(cwd, branch, start_gen);
            }
            val
        }
        GIT_WORKTREE_ADD => {
            let cwd = s(&p, "cwd")?.to_string();
            let auto_name = p["autoName"].as_bool().unwrap_or(false);
            let name = p["name"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            if !auto_name && name.is_none() {
                s(&p, "name")?;
            }
            let branch = p["branch"].as_str().map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
            let branch_slug = p["branchSlug"]
                .as_str()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string);
            let base = p["base"].as_str().map(str::to_string);
            let existing_branch = p["existingBranch"].as_bool().unwrap_or(false);
            let prepare_env = p["prepareEnv"].as_bool().unwrap_or(false);
            let settings = hub.settings.read().unwrap().clone();
            tokio::task::spawn_blocking(move || {
                let root = crate::gitops::worktree_root(&settings);
                if auto_name {
                    let style = crate::gitops::effective_worktree_codename_style(&settings);
                    let folder = crate::gitops::pick_worktree_codename(
                        &root,
                        &cwd,
                        &uuid::Uuid::new_v4().to_string(),
                        style,
                    );
                    let effective_branch = if let Some(explicit) = branch {
                        Some(explicit)
                    } else if existing_branch {
                        None
                    } else {
                        let desired = branch_slug
                            .as_deref()
                            .and_then(crate::gitops::parse_generated_branch_name)
                            .unwrap_or_else(|| crate::gitops::format_temporary_worktree_branch(&folder));
                        let dir_input = crate::paths::expand(&cwd);
                        let resolved = crate::gitops::main_repo_root(&dir_input)
                            .or_else(|| crate::gitops::repo_root(&dir_input))
                            .and_then(|r| crate::gitops::resolve_available_branch_name(&r, &desired).ok())
                            .unwrap_or(desired);
                        Some(resolved)
                    };
                    crate::gitops::worktree_add_with(
                        &root,
                        &cwd,
                        &folder,
                        effective_branch.as_deref(),
                        base.as_deref(),
                        existing_branch,
                        prepare_env,
                    )
                } else {
                    crate::gitops::worktree_add_with(
                        &root,
                        &cwd,
                        name.as_deref().unwrap_or(""),
                        branch.as_deref(),
                        base.as_deref(),
                        existing_branch,
                        prepare_env,
                    )
                }
            })
            .await??
        }
        GIT_WORKTREE_REMOVE => {
            let path = s(&p, "path")?.to_string();
            let cwd = p["cwd"].as_str().map(str::to_string);
            let force = p["force"].as_bool().unwrap_or(false);
            let delete_branch = p["deleteBranch"].as_bool().unwrap_or(false);
            let approve_archive = p["approveArchiveSha256"].as_str().map(str::to_string);
            let root = crate::gitops::worktree_root(&hub.settings.read().unwrap());
            let hub2 = hub.clone();
            tokio::task::spawn_blocking(move || {
                // Validate eligibility and cleanliness BEFORE running archive hooks or tearing down
                // shared workspace terminals so a rejected removal never kills live user processes.
                let resolved = crate::gitops::preflight_worktree_remove(
                    &root,
                    cwd.as_deref(),
                    &path,
                    force,
                )?;
                let archive_repo = cwd
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&resolved);
                crate::worktree_config::run_trusted_archive_hook_if_any(
                    archive_repo,
                    &resolved,
                    approve_archive.as_deref(),
                );
                hub2.delete_workspace_terminals(&resolved);
                if let Some(repo_cwd) = cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    crate::gitops::worktree_remove_in_repo(repo_cwd, &resolved, force, delete_branch)
                } else {
                    crate::gitops::worktree_remove(&root, &resolved, force, delete_branch)
                }
            })
            .await??;
            crate::statusline::invalidate_all();
            Value::Null
        }
        GIT_DISCARD => {
            let cwd = s(&p, "cwd")?.to_string();
            let paths: Vec<String> = serde_json::from_value(p["paths"].clone())?;
            tokio::task::spawn_blocking(move || crate::gitops::discard(&cwd, &paths)).await??;
            Value::Null
        }
        GIT_COMMIT => {
            let cwd = s(&p, "cwd")?.to_string();
            let paths: Vec<String> = serde_json::from_value(p["paths"].clone())?;
            let msg = s(&p, "message")?.to_string();
            tokio::task::spawn_blocking(move || crate::gitops::commit(&cwd, &paths, &msg)).await??
        }
        GIT_LOG => {
            let cwd = s(&p, "cwd")?.to_string();
            let skip = p["skip"].as_u64().unwrap_or(0) as usize;
            let limit = p["limit"].as_u64().unwrap_or(50).clamp(1, 500) as usize;
            let query = p["query"].as_str().map(str::to_string);
            tokio::task::spawn_blocking(move || crate::gitops::log_with(&cwd, skip, limit, query.as_deref())).await??
        }
        GIT_SHOW => {
            let cwd = s(&p, "cwd")?.to_string();
            let hash = s(&p, "hash")?.to_string();
            let only: Option<Vec<String>> = p["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::show(&cwd, &hash, only.as_deref())).await??
        }
        GIT_BLOB => {
            let cwd = s(&p, "cwd")?.to_string();
            let path = s(&p, "path")?.to_string();
            let rev = s(&p, "rev")?.to_string();
            tokio::task::spawn_blocking(move || crate::gitops::blob(&cwd, &path, &rev)).await??
        }
        GIT_WORKTREES => {
            let cwd = s(&p, "cwd")?.to_string();
            let details = p["details"].as_bool().unwrap_or(false);
            let start_gen = hub.worktree_sync_gen();
            let val = tokio::task::spawn_blocking(move || crate::gitops::worktrees_with(&cwd, details)).await??;
            let pairs = collect_worktree_branch_pairs(&val);
            hub.sync_worktree_branches_async(pairs, start_gen);
            val
        }
        GIT_BRANCHES => {
            let cwd = s(&p, "cwd")?.to_string();
            let include_remote = p["includeRemote"].as_bool().unwrap_or(true);
            tokio::task::spawn_blocking(move || crate::gitops::branches_with(&cwd, include_remote)).await??
        }
        GIT_CHECKOUT => {
            let cwd = s(&p, "cwd")?.to_string();
            let cwd_sync = cwd.clone();
            let branch = s(&p, "branch")?.to_string();
            let create = p["create"].as_bool().unwrap_or(false);
            let base = p["base"].as_str().map(str::to_string);
            hub.bump_worktree_sync_gen();
            let val = tokio::task::spawn_blocking(move || crate::gitops::checkout(&cwd, &branch, create, base.as_deref())).await??;
            hub.bump_worktree_sync_gen();
            crate::statusline::invalidate_all();
            if let Some(live) = val["branch"].as_str() {
                hub.sync_worktree_branch_for_cwd(&cwd_sync, live);
            }
            val
        }
        GIT_RENAME_BRANCH => {
            let cwd = s(&p, "cwd")?.to_string();
            let cwd_sync = cwd.clone();
            let old_branch = p["oldBranch"].as_str().map(str::to_string);
            let old_given = old_branch.as_deref().map(str::trim).is_some_and(|s| !s.is_empty());
            let new_branch = s(&p, "newBranch")?.to_string();
            hub.bump_worktree_sync_gen();
            let (val, worktrees_opt) = tokio::task::spawn_blocking(move || {
                let val = crate::gitops::rename_branch(&cwd, old_branch.as_deref(), &new_branch, false)?;
                let wts = if old_given {
                    crate::gitops::worktrees_with(&cwd, false).ok()
                } else {
                    None
                };
                Ok::<_, anyhow::Error>((val, wts))
            })
            .await??;
            hub.bump_worktree_sync_gen();
            crate::statusline::invalidate_all();
            if let Some(wts) = worktrees_opt {
                let pairs = collect_worktree_branch_pairs(&wts);
                hub.sync_worktree_branches_batch(&pairs);
            } else if let Some(live) = val["branch"].as_str() {
                hub.sync_worktree_branch_for_cwd(&cwd_sync, live);
            }
            val
        }
        GIT_PUSH => {
            let cwd = s(&p, "cwd")?.to_string();
            let remote = p["remote"].as_str().map(str::to_string);
            let branch = p["branch"].as_str().map(str::to_string);
            let set_upstream = p["setUpstream"].as_bool().unwrap_or(true);
            let force_with_lease = p["forceWithLease"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                crate::gitops::push_with(&cwd, remote.as_deref(), branch.as_deref(), set_upstream, force_with_lease)
            })
            .await??
        }
        GIT_FETCH => {
            let cwd = s(&p, "cwd")?.to_string();
            let remote = p["remote"].as_str().map(str::to_string);
            let prune = p["prune"].as_bool().unwrap_or(true);
            tokio::task::spawn_blocking(move || crate::gitops::fetch(&cwd, remote.as_deref(), prune)).await??
        }
        GIT_PULL => {
            let cwd = s(&p, "cwd")?.to_string();
            let rebase = p["rebase"].as_bool().unwrap_or(false);
            let val = tokio::task::spawn_blocking(move || crate::gitops::pull(&cwd, rebase)).await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_MERGE_PREVIEW => {
            let cwd = s(&p, "cwd")?.to_string();
            let source = s(&p, "source")?.to_string();
            let target = p["target"].as_str().map(str::to_string);
            let mode = p["mode"].as_str().unwrap_or("merge").to_string();
            tokio::task::spawn_blocking(move || {
                crate::gitops::merge_preview(&cwd, &source, target.as_deref(), &mode)
            })
            .await??
        }
        GIT_MERGE => {
            let cwd = s(&p, "cwd")?.to_string();
            let source = s(&p, "source")?.to_string();
            let target = p["target"].as_str().map(str::to_string);
            let squash = p["squash"].as_bool().unwrap_or(false);
            let message = p["message"].as_str().map(str::to_string);
            let keep_conflicts = p["keepConflicts"].as_bool().unwrap_or(false);
            let val = tokio::task::spawn_blocking(move || {
                crate::gitops::merge_with(&cwd, &source, target.as_deref(), squash, message.as_deref(), keep_conflicts)
            })
            .await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_REBASE => {
            let cwd = s(&p, "cwd")?.to_string();
            let onto = s(&p, "onto")?.to_string();
            let keep_conflicts = p["keepConflicts"].as_bool().unwrap_or(false);
            let val = tokio::task::spawn_blocking(move || {
                crate::gitops::rebase_with(&cwd, &onto, keep_conflicts)
            })
            .await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_CONFLICT_STATUS => {
            let cwd = s(&p, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || crate::gitops::conflict_status(&cwd)).await??
        }
        GIT_CONFLICT_ABORT => {
            let cwd = s(&p, "cwd")?.to_string();
            let val = tokio::task::spawn_blocking(move || crate::gitops::conflict_abort(&cwd)).await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_GENERATE_COMMIT_MSG => {
            let cwd = s(&p, "cwd")?.to_string();
            let paths: Option<Vec<String>> = p["paths"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::generate_commit_msg(&cwd, paths.as_deref())).await??
        }
        GIT_WORKTREE_CONFIG => {
            let cwd = s(&p, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || crate::worktree_config::inspect_worktree_config(&cwd)).await??
        }
        GIT_WORKTREE_RUN_HOOK => {
            let cwd = s(&p, "cwd")?.to_string();
            let wt_path = p["worktreePath"].as_str().map(str::to_string).unwrap_or_else(|| cwd.clone());
            let hook = s(&p, "hook")?.to_string();
            let approve_sha256 = p["approveSha256"].as_str().map(str::to_string);
            let trust_only = p["trustOnly"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                crate::worktree_config::run_worktree_hook_with(
                    &cwd,
                    &wt_path,
                    &hook,
                    approve_sha256.as_deref(),
                    trust_only,
                )
            })
            .await??
        }
        GIT_WORKTREE_DISK_USAGE => {
            let root = crate::gitops::worktree_root(&hub.settings.read().unwrap());
            let sessions = hub.list();
            tokio::task::spawn_blocking(move || {
                crate::worktree_config::worktree_disk_usage(&root, &sessions)
            })
            .await??
        }
        GIT_FORGE_STATUS => {
            let cwd = s(&p, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || crate::forge::forge_status(&cwd)).await??
        }
        GIT_PR_TEMPLATE => {
            let cwd = s(&p, "cwd")?.to_string();
            tokio::task::spawn_blocking(move || crate::forge::pr_template(&cwd)).await??
        }
        GIT_PR_CREATE => {
            let cwd = s(&p, "cwd")?.to_string();
            let title = s(&p, "title")?.to_string();
            let body = p["body"].as_str().unwrap_or("").to_string();
            let base = p["base"].as_str().map(str::to_string);
            let draft = p["draft"].as_bool().unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                crate::forge::pr_create(&cwd, &title, &body, base.as_deref(), draft)
            })
            .await??
        }
        GIT_PR_CHECKS => {
            let cwd = s(&p, "cwd")?.to_string();
            let number = p["number"].as_u64();
            tokio::task::spawn_blocking(move || crate::forge::pr_checks(&cwd, number)).await??
        }
        GIT_PR_CHECK_LOG => {
            let cwd = s(&p, "cwd")?.to_string();
            let run_id = p["runId"].as_str().map(str::to_string);
            let job_id = p["jobId"].as_str().map(str::to_string);
            tokio::task::spawn_blocking(move || {
                crate::forge::pr_check_log(&cwd, run_id.as_deref(), job_id.as_deref())
            })
            .await??
        }
        GIT_PR_COMMENTS => {
            let cwd = s(&p, "cwd")?.to_string();
            let number = p["number"].as_u64();
            tokio::task::spawn_blocking(move || crate::forge::pr_comments(&cwd, number)).await??
        }
        GIT_BRANCH_DELETE => {
            let cwd = s(&p, "cwd")?.to_string();
            let branch = s(&p, "branch")?.to_string();
            let force = p["force"].as_bool().unwrap_or(false);
            let val = tokio::task::spawn_blocking(move || crate::gitops::branch_delete(&cwd, &branch, force)).await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_WORKTREE_PRUNE => {
            let cwd = s(&p, "cwd")?.to_string();
            let paths: Option<Vec<String>> = p["paths"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            let delete_branches = p["deleteBranches"].as_bool().unwrap_or(false);
            let hub2 = hub.clone();
            let val = tokio::task::spawn_blocking(move || {
                let cwd_cb = cwd.clone();
                crate::gitops::worktree_prune_excluding_with_hook(
                    &cwd,
                    paths.as_deref(),
                    delete_branches,
                    &std::collections::HashSet::new(),
                    |wt_path| {
                        crate::worktree_config::run_trusted_archive_hook_if_any(&cwd_cb, wt_path, None);
                        hub2.delete_workspace_terminals(wt_path);
                    },
                )
            })
            .await??;
            crate::statusline::invalidate_all();
            val
        }
        GIT_BRANCH_DIFF => {
            let cwd = s(&p, "cwd")?.to_string();
            let base = p["base"].as_str().map(str::to_string);
            let with_diff = p["diff"].as_bool().unwrap_or(true);
            let only: Option<Vec<String>> = p["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::branch_diff(&cwd, base.as_deref(), with_diff, only.as_deref())).await??
        }
        GIT_REF_DIFF => {
            let cwd = s(&p, "cwd")?.to_string();
            let base_ref = s(&p, "baseRef")?.to_string();
            let end_ref = s(&p, "endRef")?.to_string();
            let with_diff = p["diff"].as_bool().unwrap_or(true);
            let only: Option<Vec<String>> = p["paths"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            tokio::task::spawn_blocking(move || crate::gitops::ref_diff(&cwd, &base_ref, &end_ref, with_diff, only.as_deref())).await??
        }
        GIT_REVIEW_SCOPE => {
            let cwd = s(&p, "cwd")?.to_string();
            let params = p.clone();
            tokio::task::spawn_blocking(move || crate::gitops::review_scope(&cwd, &params)).await??
        }
        _ => return Err(AppError::method_not_found(method).into()),
    })
}

fn collect_worktree_branch_pairs(val: &Value) -> Vec<(String, String)> {
    val["worktrees"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item["detached"].as_bool() != Some(true))
                .filter_map(|item| {
                    let wt_path = item["path"].as_str()?;
                    let wt_branch = item["branch"].as_str()?;
                    Some((wt_path.to_string(), wt_branch.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}
