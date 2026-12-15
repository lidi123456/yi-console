//! Incremental result diff (`collab.diff`) and staged-preserving atomic 3-way apply (`collab.apply`).

use super::types::*;
use super::CollabManager;
use crate::capabilities::CallerContext;
use crate::hub::Hub;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::Path;

impl CollabManager {
    fn resolve_task_worktree_and_base(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        task_id: &str,
    ) -> Result<(CollabTask, String, String)> {
        let task = hub
            .store
            .get_collab_task(task_id)?
            .ok_or_else(|| anyhow!("Collaboration task not found: {task_id}"))?;
        let _run = self.load_authorized_run(hub, caller, &task.run_id)?;
        let Some(wt_path) = task.worktree_path.clone() else {
            bail!(
                "Task `{task_id}` ran in shared workspace mode (no isolated worktree to diff or apply)"
            );
        };
        if !Path::new(&wt_path).is_dir() {
            bail!("Worktree directory `{wt_path}` no longer exists on disk");
        }
        let base_ref = task
            .snapshot_commit
            .clone()
            .or_else(|| task.base_commit.clone())
            .ok_or_else(|| {
                anyhow!("Task `{task_id}` is missing its baseline commit for incremental diff")
            })?;
        Ok((task, wt_path, base_ref))
    }

    /// Fast, non-blocking validation for `collab.apply` (zero git subprocesses): verifies task
    /// ownership, worktree existence, baseline commit, authorized target path, and that a real
    /// apply does not race against an actively running Worker.
    pub fn validate_apply_request(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        task_id: &str,
        target_cwd: Option<&str>,
        dry_run: bool,
    ) -> Result<(CollabTask, String, String, String)> {
        let (task, wt_path, base_ref) = self.resolve_task_worktree_and_base(hub, caller, task_id)?;
        if !dry_run
            && matches!(
                task.status,
                CollabTaskStatus::Running | CollabTaskStatus::Finishing
            )
        {
            bail!(
                "Cannot apply changes while Worker task `{}` is still `{}`; wait for completion or stop it first",
                task.id,
                task.status.as_str()
            );
        }
        let checked_target = match target_cwd.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => caller
                .resolve_and_check_path(hub, Some(raw))
                .map_err(|msg| anyhow!(msg))?,
            None => caller
                .check_path(Path::new(&task.base_cwd))
                .map_err(|msg| anyhow!(msg))?,
        };
        let target_str = checked_target.to_string_lossy().into_owned();
        Ok((task, wt_path, base_ref, target_str))
    }

    /// Compute the Worker's pure incremental diff against its starting baseline (`snapshotCommit` for
    /// `working_tree` mode or `baseCommit` for `head` mode), including uncommitted & new untracked files.
    pub fn diff_task(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        task_id: &str,
        max_chars: usize,
    ) -> Result<Value> {
        let (task, wt_path, base_ref) = self.resolve_task_worktree_and_base(hub, caller, task_id)?;
        let diff = crate::gitops::collab_worker_diff(&wt_path, &base_ref, max_chars)?;
        Ok(json!({
            "taskId": task.id,
            "runId": task.run_id,
            "taskStatus": task.status.as_str(),
            "inProgress": !task.status.is_terminal(),
            "worktreePath": wt_path,
            "worktreeBranch": task.worktree_branch,
            "workspaceSource": task.workspace_source.as_str(),
            "baseRef": diff.base_ref,
            "filesChanged": diff.files_changed,
            "totalAdded": diff.total_added,
            "totalDeleted": diff.total_deleted,
            "files": diff.files,
            "patch": diff.patch,
            "truncated": diff.truncated,
        }))
    }

    /// Safely 3-way apply a Worker worktree's pure incremental delta into `target_cwd` (defaults to
    /// `task.base_cwd`), preserving all staged and unstaged changes in the target workspace and
    /// aborting atomically with zero writes on any conflict.
    pub fn apply_task(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        task_id: &str,
        target_cwd: Option<&str>,
        dry_run: bool,
    ) -> Result<Value> {
        let (task, wt_path, base_ref, target_str) =
            self.validate_apply_request(hub, caller, task_id, target_cwd, dry_run)?;

        let res = crate::gitops::collab_apply_three_way(&target_str, &wt_path, &base_ref, dry_run)?;
        Ok(json!({
            "taskId": task.id,
            "runId": task.run_id,
            "taskStatus": task.status.as_str(),
            "targetCwd": target_str,
            "worktreePath": wt_path,
            "baseRef": res.base_ref,
            "applied": res.applied,
            "dryRun": res.dry_run,
            "filesApplied": res.files_applied,
            "filesDeleted": res.files_deleted,
            "conflicts": res.conflicts,
        }))
    }
}
