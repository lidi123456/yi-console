//! Worker spawning, retry generational handoff, external Coordinator Hub grouping,
//! and capability-driven agent/permission resolution.

use super::types::*;
use super::{
    first_line_snippet, recompute_run_status_locked, short_uuid, ActiveAttemptRef, CollabManager,
    MAX_ACTIVE_WORKERS_PER_COORDINATOR,
};
use crate::capabilities::policy::perm_rank;
use crate::capabilities::CallerContext;
use crate::hub::{CreateParams, Hub};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use yi_proto::{AgentId, CollabReadScope, CollabWorkerMeta, SessionInfo, SessionMode, ToolKind};

pub struct SpawnWorkerInput {
    pub run_id: Option<String>,
    pub run_title: Option<String>,
    pub title: Option<String>,
    pub prompt: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub read_only: bool,
    pub read_scope: CollabReadScope,
    pub workspace_mode: CollabWorkspaceMode,
    pub workspace_source: CollabWorkspaceSource,
    pub base_branch: Option<String>,
    pub branch: Option<String>,
    pub cwd: Option<String>,
    pub notify_parent: bool,
}

pub struct RetryTaskInput {
    pub task_id: String,
    pub prompt: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl CollabManager {
    /// Spawn a new collaboration Worker Task + Attempt #1 (auto-creating a Run when `run_id` is omitted).
    pub fn spawn_worker(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        input: SpawnWorkerInput,
    ) -> Result<Value> {
        let prompt = input.prompt.trim();
        if prompt.is_empty() {
            bail!("Missing required `prompt` for collab.spawn");
        }
        let principal_id = caller.principal_id().to_string();
        let _quota = hub
            .console_mcp
            .spawn_quotas
            .try_acquire(
                format!("collab:{principal_id}"),
                MAX_ACTIVE_WORKERS_PER_COORDINATOR,
                || self.count_active_for_principal(&principal_id),
            )
            .map_err(|active| {
                anyhow!(
                    "Coordinator `{principal_id}` already has {active} active collaboration Workers (limit {MAX_ACTIVE_WORKERS_PER_COORDINATOR}); wait for or stop one first"
                )
            })?;

        let checked_cwd = caller
            .resolve_and_check_path(hub, input.cwd.as_deref())
            .map_err(|msg| anyhow!(msg))?;
        let base_cwd = checked_cwd.to_string_lossy().into_owned();

        let (agent_id, tool_kind, acp_agent_id, perm_mode) = resolve_worker_agent_and_perm(
            hub,
            caller,
            input.agent.as_deref(),
            input.permission_mode.as_deref(),
            input.read_only,
        )?;

        let task_id = format!("task-{}", short_uuid());
        let attempt_id = format!("att-{}", short_uuid());

        // Capture real parented working-tree snapshot BEFORE creating any Run or Hub session so a
        // snapshot failure (unborn HEAD, oversized untracked files) never leaves an empty Run behind.
        let mut snapshot_commit: Option<String> = None;
        let effective_base = match input.workspace_mode {
            CollabWorkspaceMode::Shared => None,
            CollabWorkspaceMode::Worktree => match input.workspace_source {
                CollabWorkspaceSource::Head => input.base_branch.clone(),
                CollabWorkspaceSource::WorkingTree => {
                    let msg = format!("yi-collab-snapshot: {task_id}");
                    snapshot_commit = crate::gitops::capture_parented_snapshot_commit(&base_cwd, &msg)?;
                    snapshot_commit.clone().or_else(|| input.base_branch.clone())
                }
            },
        };

        let now = crate::util::now_ms();
        let run = self.resolve_or_create_run(
            hub,
            caller,
            input.run_id.as_deref(),
            input.run_title.as_deref(),
            &base_cwd,
            now,
        )?;

        let title = input
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| first_line_snippet(prompt, 64));

        let mut task = CollabTask {
            id: task_id.clone(),
            run_id: run.id.clone(),
            title: title.clone(),
            prompt: prompt.to_string(),
            agent: agent_id.as_str().to_string(),
            model: input.model.clone(),
            effort: input.effort.clone(),
            permission_mode: perm_mode.clone(),
            read_only: input.read_only,
            read_scope: input.read_scope,
            workspace_mode: input.workspace_mode,
            workspace_source: input.workspace_source,
            base_cwd: base_cwd.clone(),
            worktree_path: None,
            worktree_branch: None,
            base_commit: None,
            snapshot_commit: snapshot_commit.clone(),
            notify_parent: input.notify_parent,
            status: CollabTaskStatus::Pending,
            outcome: CollabOutcome::Pending,
            latest_attempt_id: Some(attempt_id.clone()),
            summary: None,
            artifacts: vec![],
            last_error: None,
            created_at: now,
            updated_at: now,
        };
        hub.store.save_collab_task(&task)?;

        let parent_for_worker = run
            .parent_session_id
            .clone()
            .or_else(|| run.hub_session_id.clone());

        let worker_meta = CollabWorkerMeta {
            run_id: run.id.clone(),
            task_id: task_id.clone(),
            attempt_id: attempt_id.clone(),
            attempt_no: 1,
            coordinator_principal_id: principal_id.clone(),
            read_only: input.read_only,
            read_scope: input.read_scope,
            snapshot_commit: snapshot_commit.clone(),
        };

        // 1. Create the Worker session WITHOUT sending the initial prompt yet so attempt tracking
        //    is registered BEFORE the first turn can emit any fast exit/report/TurnEnd event.
        let info = match self.create_worker_session(
            hub,
            caller,
            &task,
            &worker_meta,
            parent_for_worker,
            tool_kind,
            acp_agent_id,
            perm_mode,
            input.workspace_mode == CollabWorkspaceMode::Worktree,
            effective_base,
            input.branch,
        ) {
            Ok(info) => info,
            Err(e) => {
                self.record_spawn_failure(hub, &mut task, &run.id, &e.to_string());
                return Err(anyhow!("Failed to spawn collaboration Worker: {e}"));
            }
        };

        // 2. Persist Attempt + Task and register `active_by_session` BEFORE delivering the first prompt.
        let attempt = CollabAttempt {
            id: attempt_id.clone(),
            task_id: task_id.clone(),
            run_id: run.id.clone(),
            attempt_no: 1,
            session_id: info.id.clone(),
            status: CollabTaskStatus::Running,
            outcome: CollabOutcome::Pending,
            report_done: false,
            report_summary: None,
            last_error: None,
            created_at: now,
            updated_at: now,
            ended_at: None,
        };
        task.status = CollabTaskStatus::Running;
        if let Some(ref wt) = info.worktree {
            task.worktree_path = Some(info.cwd.clone());
            task.worktree_branch = Some(wt.branch.clone());
            task.base_commit = wt.base_commit.clone();
        }
        task.updated_at = crate::util::now_ms();

        let ev = {
            let _guard = self.state_lock.lock().unwrap();
            hub.store.save_collab_attempt(&attempt)?;
            hub.store.save_collab_task(&task)?;
            if caller.is_external() {
                let _ = hub
                    .store
                    .record_principal_resource(&principal_id, "session", &info.id, now);
            }
            self.active_by_session.write().unwrap().insert(
                info.id.clone(),
                ActiveAttemptRef {
                    run_id: run.id.clone(),
                    task_id: task_id.clone(),
                    attempt_id: attempt_id.clone(),
                    principal_id: principal_id.clone(),
                },
            );
            recompute_run_status_locked(hub, &run.id, task.updated_at);
            // Emit `spawned` BEFORE delivering the initial prompt so any fast terminal event
            // is strictly ordered with `seq > cursor`.
            self.emit_event(
                &run.id,
                &task_id,
                &attempt_id,
                "spawned",
                CollabTaskStatus::Running,
                CollabOutcome::Pending,
                Some(title.clone()),
                Some(json!({ "sessionId": info.id })),
            )
        };

        // 3. Deliver the initial prompt now that hooks & `collab.report` can resolve this Attempt.
        if let Err(e) = hub.send(&info.id, &task.prompt, vec![], false, None) {
            self.compensate_failed_initial_send(hub, &run.id, &task_id, &attempt_id, &info.id, &e.to_string());
            return Err(anyhow!("Failed to deliver initial prompt to collaboration Worker: {e}"));
        }

        Ok(json!({
            "runId": run.id,
            "taskId": task_id,
            "attemptId": attempt_id,
            "attemptNo": 1,
            "sessionId": info.id,
            "hubSessionId": run.hub_session_id,
            "title": title,
            "agent": task.agent,
            "permissionMode": task.permission_mode,
            "readOnly": task.read_only,
            "readScope": task.read_scope.as_str(),
            "workspaceMode": task.workspace_mode.as_str(),
            "workspaceSource": task.workspace_source.as_str(),
            "cwd": info.cwd,
            "worktreePath": task.worktree_path,
            "worktreeBranch": task.worktree_branch,
            "baseCommit": task.base_commit,
            "snapshotCommit": task.snapshot_commit,
            "notifyParent": task.notify_parent,
            "status": task.status.as_str(),
            "cursor": ev.seq,
        }))
    }

    /// Retry a task as a new Attempt (`attempt_no + 1`) with fresh generational isolation.
    pub fn retry_task(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        input: RetryTaskInput,
    ) -> Result<Value> {
        let initial_task = hub
            .store
            .get_collab_task(&input.task_id)?
            .ok_or_else(|| anyhow!("Collaboration task not found: {}", input.task_id))?;
        let run = self.load_authorized_run(hub, caller, &initial_task.run_id)?;

        // Resolve target agent & preserved permission mode before mutating task state.
        let requested_agent = input.agent.as_deref().unwrap_or(initial_task.agent.as_str());
        // Preserve the task's original `permission_mode` across retries so down-scoped tasks
        // never silently elevate to the caller's maximum ceiling on retry.
        let (agent_id, tool_kind, acp_agent_id, perm_mode) = resolve_worker_agent_and_perm(
            hub,
            caller,
            Some(requested_agent),
            initial_task.permission_mode.as_deref(),
            initial_task.read_only,
        )?;

        let principal_id = caller.principal_id().to_string();
        // When retrying a `Blocked` task that still occupies a concurrency slot, deduct the slot
        // being replaced so coordinators at the 6-Worker limit can still self-replace their own task.
        let task_id_for_quota = input.task_id.clone();
        let _quota = hub
            .console_mcp
            .spawn_quotas
            .try_acquire(
                format!("collab:{principal_id}"),
                MAX_ACTIVE_WORKERS_PER_COORDINATOR,
                || {
                    let map = self.active_by_session.read().unwrap();
                    let total = map.values().filter(|r| r.principal_id == principal_id).count();
                    let replacing_this = map
                        .values()
                        .any(|r| r.principal_id == principal_id && r.task_id == task_id_for_quota);
                    total.saturating_sub(usize::from(replacing_this))
                },
            )
            .map_err(|active| {
                anyhow!(
                    "Coordinator `{principal_id}` already has {active} active collaboration Workers (limit {MAX_ACTIVE_WORKERS_PER_COORDINATOR})"
                )
            })?;

        let new_attempt_id = format!("att-{}", short_uuid());
        let now = crate::util::now_ms();

        // Atomically re-validate retryable status, reserve `Pending` state, compute `next_no`,
        // and retire any previous non-terminal attempts under `state_lock` so concurrent retries
        // cannot race to produce duplicate `attempt_no` or dual Workers on the same worktree.
        let (mut task, next_no, old_sessions_to_interrupt) = {
            let _guard = self.state_lock.lock().unwrap();
            let mut task = hub
                .store
                .get_collab_task(&input.task_id)?
                .ok_or_else(|| anyhow!("Collaboration task not found: {}", input.task_id))?;
            if !task.status.is_terminal() && task.status != CollabTaskStatus::Blocked {
                bail!(
                    "Task `{}` is currently `{}`; stop it before retrying",
                    task.id,
                    task.status.as_str()
                );
            }
            let prev_attempts = hub.store.list_collab_attempts_for_task(&task.id)?;
            let next_no = prev_attempts
                .iter()
                .map(|a| a.attempt_no)
                .max()
                .unwrap_or(0)
                + 1;
            let mut to_interrupt = Vec::new();
            for mut old in prev_attempts {
                if !old.status.is_terminal() {
                    to_interrupt.push(old.session_id.clone());
                    old.status = CollabTaskStatus::Cancelled;
                    old.outcome = CollabOutcome::Cancelled;
                    old.updated_at = now;
                    old.ended_at = Some(now);
                    let _ = hub.store.save_collab_attempt(&old);
                    let _ = hub.store.cancel_pending_collab_questions_for_attempt(&old.id, now);
                }
                self.active_by_session.write().unwrap().remove(&old.session_id);
            }
            if let Some(p) = input.prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                task.prompt = p.to_string();
            }
            task.agent = agent_id.as_str().to_string();
            task.permission_mode = perm_mode.clone();
            if input.model.is_some() {
                task.model = input.model;
            }
            if input.effort.is_some() {
                task.effort = input.effort;
            }
            task.latest_attempt_id = Some(new_attempt_id.clone());
            task.status = CollabTaskStatus::Pending;
            task.outcome = CollabOutcome::Pending;
            task.last_error = None;
            task.updated_at = now;
            hub.store.save_collab_task(&task)?;
            (task, next_no, to_interrupt)
        };

        // Interrupt any retired non-terminal (e.g. Blocked) old Worker outside `state_lock`.
        for old_sid in old_sessions_to_interrupt {
            let _ = hub.interrupt(&old_sid);
        }

        let reuse_existing_wt = task
            .worktree_path
            .as_deref()
            .is_some_and(|p| Path::new(p).is_dir());
        let need_new_worktree =
            task.workspace_mode == CollabWorkspaceMode::Worktree && !reuse_existing_wt;
        let effective_base = if need_new_worktree {
            match task.workspace_source {
                CollabWorkspaceSource::Head => None,
                CollabWorkspaceSource::WorkingTree => {
                    let msg = format!("yi-collab-snapshot: {}-a{next_no}", task.id);
                    match crate::gitops::capture_parented_snapshot_commit(&task.base_cwd, &msg) {
                        Ok(snap) => {
                            task.snapshot_commit = snap.clone();
                            snap
                        }
                        Err(e) => {
                            self.record_spawn_failure(hub, &mut task, &run.id, &e.to_string());
                            return Err(e);
                        }
                    }
                }
            }
        } else {
            None
        };

        let worker_meta = CollabWorkerMeta {
            run_id: run.id.clone(),
            task_id: task.id.clone(),
            attempt_id: new_attempt_id.clone(),
            attempt_no: next_no,
            coordinator_principal_id: principal_id.clone(),
            read_only: task.read_only,
            read_scope: task.read_scope,
            snapshot_commit: task.snapshot_commit.clone(),
        };
        let parent_for_worker = run
            .parent_session_id
            .clone()
            .or_else(|| run.hub_session_id.clone());

        let mut launch_task = task.clone();
        if reuse_existing_wt {
            if let Some(wt_path) = task.worktree_path.clone() {
                launch_task.base_cwd = wt_path;
            }
        }

        let info = match self.create_worker_session(
            hub,
            caller,
            &launch_task,
            &worker_meta,
            parent_for_worker,
            tool_kind,
            acp_agent_id,
            perm_mode,
            need_new_worktree,
            effective_base,
            None,
        ) {
            Ok(info) => info,
            Err(e) => {
                self.record_spawn_failure(hub, &mut task, &run.id, &e.to_string());
                return Err(anyhow!("Failed to retry collaboration task: {e}"));
            }
        };

        let attempt = CollabAttempt {
            id: new_attempt_id.clone(),
            task_id: task.id.clone(),
            run_id: run.id.clone(),
            attempt_no: next_no,
            session_id: info.id.clone(),
            status: CollabTaskStatus::Running,
            outcome: CollabOutcome::Pending,
            report_done: false,
            report_summary: None,
            last_error: None,
            created_at: now,
            updated_at: now,
            ended_at: None,
        };
        task.status = CollabTaskStatus::Running;
        if let Some(ref wt) = info.worktree {
            task.worktree_path = Some(info.cwd.clone());
            task.worktree_branch = Some(wt.branch.clone());
            if need_new_worktree || task.base_commit.is_none() {
                task.base_commit = wt.base_commit.clone();
            }
        }
        task.updated_at = crate::util::now_ms();

        let ev = {
            let _guard = self.state_lock.lock().unwrap();
            hub.store.save_collab_attempt(&attempt)?;
            hub.store.save_collab_task(&task)?;
            if caller.is_external() {
                let _ = hub
                    .store
                    .record_principal_resource(&principal_id, "session", &info.id, now);
            }
            self.active_by_session.write().unwrap().insert(
                info.id.clone(),
                ActiveAttemptRef {
                    run_id: run.id.clone(),
                    task_id: task.id.clone(),
                    attempt_id: new_attempt_id.clone(),
                    principal_id: principal_id.clone(),
                },
            );
            recompute_run_status_locked(hub, &run.id, task.updated_at);
            // Emit `retried` BEFORE delivering the prompt so fast completion always gets `seq > cursor`.
            self.emit_event(
                &run.id,
                &task.id,
                &new_attempt_id,
                "retried",
                CollabTaskStatus::Running,
                CollabOutcome::Pending,
                Some(format!("Started attempt #{next_no}")),
                Some(json!({ "sessionId": info.id, "attemptNo": next_no })),
            )
        };

        if let Err(e) = hub.send(&info.id, &task.prompt, vec![], false, None) {
            self.compensate_failed_initial_send(
                hub,
                &run.id,
                &task.id,
                &new_attempt_id,
                &info.id,
                &e.to_string(),
            );
            return Err(anyhow!("Failed to deliver retry prompt to collaboration Worker: {e}"));
        }

        Ok(json!({
            "runId": run.id,
            "taskId": task.id,
            "attemptId": new_attempt_id,
            "attemptNo": next_no,
            "sessionId": info.id,
            "permissionMode": task.permission_mode,
            "cwd": info.cwd,
            "worktreePath": task.worktree_path,
            "worktreeBranch": task.worktree_branch,
            "status": task.status.as_str(),
            "cursor": ev.seq,
        }))
    }

    fn record_spawn_failure(&self, hub: &Hub, task: &mut CollabTask, run_id: &str, err: &str) {
        let fail_now = crate::util::now_ms();
        let _guard = self.state_lock.lock().unwrap();
        task.status = CollabTaskStatus::Failed;
        task.outcome = CollabOutcome::Failed;
        task.last_error = Some(err.to_string());
        task.updated_at = fail_now;
        let _ = hub.store.save_collab_task(task);
        recompute_run_status_locked(hub, run_id, fail_now);
    }

    fn compensate_failed_initial_send(
        &self,
        hub: &Hub,
        run_id: &str,
        task_id: &str,
        attempt_id: &str,
        session_id: &str,
        err: &str,
    ) {
        let fail_now = crate::util::now_ms();
        let _guard = self.state_lock.lock().unwrap();
        self.active_by_session.write().unwrap().remove(session_id);
        if let Ok(Some(mut att)) = hub.store.get_collab_attempt(attempt_id) {
            if !att.status.is_terminal() {
                att.status = CollabTaskStatus::Failed;
                att.outcome = CollabOutcome::Failed;
                att.last_error = Some(err.to_string());
                att.updated_at = fail_now;
                att.ended_at = Some(fail_now);
                let _ = hub.store.save_collab_attempt(&att);
            }
        }
        if let Ok(Some(mut task)) = hub.store.get_collab_task(task_id) {
            if task.latest_attempt_id.as_deref() == Some(attempt_id) && !task.status.is_terminal() {
                task.status = CollabTaskStatus::Failed;
                task.outcome = CollabOutcome::Failed;
                task.last_error = Some(err.to_string());
                task.updated_at = fail_now;
                let _ = hub.store.save_collab_task(&task);
            }
        }
        recompute_run_status_locked(hub, run_id, fail_now);
        self.emit_event(
            run_id,
            task_id,
            attempt_id,
            "status",
            CollabTaskStatus::Failed,
            CollabOutcome::Failed,
            Some(err.to_string()),
            None,
        );
    }

    fn resolve_or_create_run(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        explicit_run_id: Option<&str>,
        run_title: Option<&str>,
        base_cwd: &str,
        now: i64,
    ) -> Result<CollabRun> {
        if let Some(rid) = explicit_run_id.map(str::trim).filter(|s| !s.is_empty()) {
            let run = self.load_authorized_run(hub, caller, rid)?;
            if run.status == CollabRunStatus::Archived {
                bail!("Collaboration run `{rid}` is archived; start a new run instead");
            }
            return Ok(run);
        }

        let principal_id = caller.principal_id().to_string();
        let parent_session_id = match caller {
            CallerContext::Session { session, .. } => Some(session.id.clone()),
            CallerContext::External(ext) => ext.anchor_session_id.clone(),
        };
        let hub_session_id = if parent_session_id.is_none() {
            if let Some(ext) = caller.external() {
                Some(self.find_or_create_coordinator_hub(hub, ext, base_cwd, now)?)
            } else {
                None
            }
        } else {
            None
        };

        let run = CollabRun {
            id: format!("run-{}", short_uuid()),
            principal_id,
            parent_session_id,
            hub_session_id,
            title: run_title
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Collaboration Run")
                .to_string(),
            base_cwd: base_cwd.to_string(),
            status: CollabRunStatus::Active,
            created_at: now,
            updated_at: now,
            archived_at: None,
        };
        hub.store.save_collab_run(&run)?;
        Ok(run)
    }

    /// Find or create a lightweight no-process `Files` Coordinator Hub session for an external MCP
    /// principal so external Workers appear neatly grouped under one sidebar container per repo.
    fn find_or_create_coordinator_hub(
        &self,
        hub: &Arc<Hub>,
        ext: &crate::capabilities::caller::ExternalCaller,
        base_cwd: &str,
        now: i64,
    ) -> Result<String> {
        let target_key = crate::gitops::canonical_path_key(base_cwd);
        for s in hub.list() {
            if s.tool == ToolKind::Files
                && s.parent_id.is_none()
                && !s.side_chat
                && crate::gitops::canonical_path_key(&s.cwd) == target_key
                && hub
                    .store
                    .resource_owner("session", &s.id)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some(ext.identity.principal_id.as_str())
            {
                return Ok(s.id);
            }
        }
        let label = ext
            .identity
            .client_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(ext.identity.principal_id.as_str());
        let info = hub.create(CreateParams {
            agent: Some("files".into()),
            tool: "files".into(),
            cwd: base_cwd.to_string(),
            title: Some(format!("MCP · {label}")),
            ..Default::default()
        })?;
        let _ = hub.store.record_principal_resource(
            &ext.identity.principal_id,
            "session",
            &info.id,
            now,
        );
        Ok(info.id)
    }

    /// Creates the Worker session with `prompt: None` so the caller can persist Attempt state and
    /// register `active_by_session` BEFORE sending the first turn (preventing fast-exit races).
    #[allow(clippy::too_many_arguments)]
    fn create_worker_session(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        task: &CollabTask,
        worker_meta: &CollabWorkerMeta,
        parent_id: Option<String>,
        tool_kind: ToolKind,
        acp_agent_id: Option<String>,
        permission_mode: Option<String>,
        create_worktree: bool,
        worktree_base: Option<String>,
        worktree_branch: Option<String>,
    ) -> Result<SessionInfo> {
        let system_prompt = build_worker_system_prompt(task, worker_meta);
        let account_id = caller
            .bound_session(hub)
            .filter(|anchor| {
                anchor.tool == tool_kind
                    && (tool_kind != ToolKind::Acp || anchor.acp_agent_id == acp_agent_id)
            })
            .and_then(|anchor| anchor.account_id);

        hub.create(CreateParams {
            agent: Some(task.agent.clone()),
            tool: tool_kind.as_str().to_string(),
            acp_agent_id,
            mode: Some(SessionMode::Structured),
            cwd: task.base_cwd.clone(),
            title: Some(task.title.clone()),
            model: task.model.clone(),
            effort: task.effort.clone(),
            permission_mode,
            prompt: None,
            parent_id,
            side_chat: true,
            append_system_prompt: Some(system_prompt),
            account_id,
            worktree: create_worktree,
            worktree_branch,
            worktree_base,
            collab: Some(worker_meta.clone()),
            ..Default::default()
        })
    }
}

fn build_worker_system_prompt(task: &CollabTask, meta: &CollabWorkerMeta) -> String {
    let ro_note = if meta.read_only {
        "\nMode: READ-ONLY (`plan`). Do NOT modify files, run mutating commands, or commit changes."
    } else {
        ""
    };
    let ws_note = match task.workspace_mode {
        CollabWorkspaceMode::Worktree => "\nWorkspace: You are running inside an isolated Git worktree dedicated to this task.",
        CollabWorkspaceMode::Shared => "\nWorkspace: Shared project directory.",
    };
    format!(
        "<yi-collab-worker runId=\"{}\" taskId=\"{}\" attemptId=\"{}\" attemptNo=\"{}\">\n\
         You are a delegated collaboration Worker executing a focused sub-task for your Coordinator.{ro_note}{ws_note}\n\
         Communication rules via `yi_console` MCP:\n\
         - Report progress or final completion with `yi_call({{\"action\":\"collab.report\",\"args\":{{\"status\":\"progress|done|blocked|failed\",\"summary\":\"...\"}}}})`.\n\
         - When you finish your task, ALWAYS call `collab.report` with `status: \"done\"` and a concise summary (and optional `artifacts` paths) before ending your turn.\n\
         - If you need a decision from the Coordinator before proceeding, call `yi_call({{\"action\":\"collab.ask\",\"args\":{{\"question\":\"...\"}}}})` and end your turn to wait for their reply.\n\
         - Do not spawn nested sub-workers.\n\
         </yi-collab-worker>",
        meta.run_id, meta.task_id, meta.attempt_id, meta.attempt_no
    )
}

fn resolve_worker_agent_and_perm(
    hub: &Hub,
    caller: &CallerContext,
    requested_agent: Option<&str>,
    requested_perm: Option<&str>,
    read_only: bool,
) -> Result<(AgentId, ToolKind, Option<String>, Option<String>)> {
    let settings = hub.settings.read().unwrap().clone();
    let anchor = caller.bound_session(hub);
    let agent_id = if let Some(raw) = requested_agent.map(str::trim).filter(|s| !s.is_empty()) {
        AgentId::try_new(raw).map_err(|e| anyhow!("Invalid agent `{raw}`: {e}"))?
    } else if let Some(ref anchor) = anchor {
        anchor
            .agent_id()
            .ok_or_else(|| anyhow!("Specify `agent` (e.g. \"claude\", \"codex\", \"acp:<slug>\") for collab.spawn"))?
    } else {
        bail!("Missing required `agent` for collab.spawn (e.g. \"claude\", \"codex\", \"acp:<slug>\")");
    };

    let agent = hub
        .agents
        .resolve(&agent_id, &settings)
        .ok_or_else(|| anyhow!("Unknown or unconfigured AI agent: `{agent_id}`"))?;
    let (tool_kind, acp_agent_id) = agent_id
        .to_tool_pair()
        .ok_or_else(|| anyhow!("Agent `{agent_id}` is not runnable on this host"))?;
    let supported_modes = agent.permission_modes(SessionMode::Structured);

    // Clamp delegation ceiling against both caller policy AND bound anchor session (when present).
    let caller_cap = caller.max_delegated_permission_mode();
    let effective_ceiling = match anchor.as_ref().and_then(|a| a.permission_mode.as_deref()) {
        Some(anchor_mode)
            if perm_rank(anchor_mode).unwrap_or(1) < perm_rank(caller_cap).unwrap_or(1) =>
        {
            anchor_mode
        }
        _ => caller_cap,
    };

    let perm_mode = if read_only {
        if !supported_modes.contains(&"plan") {
            bail!(
                "Agent `{agent_id}` does not support native read-only (`plan`) mode (supported: {}); choose an agent with `plan` support or spawn with `readOnly: false` inside an isolated worktree",
                supported_modes.join(" / ")
            );
        }
        Some("plan".to_string())
    } else if let Some(raw_mode) = requested_perm.map(str::trim).filter(|s| !s.is_empty()) {
        let Some(req_rank) = perm_rank(raw_mode) else {
            bail!("Unsupported permissionMode `{raw_mode}` (expected: plan / default / acceptEdits / auto / bypass)");
        };
        if !supported_modes.contains(&raw_mode) {
            bail!(
                "Agent `{agent_id}` does not support permissionMode `{raw_mode}` (supported: {})",
                supported_modes.join(" / ")
            );
        }
        let ceil_rank = perm_rank(effective_ceiling).unwrap_or(1);
        if req_rank > ceil_rank {
            bail!(
                "Cannot delegate permissionMode `{raw_mode}` above caller ceiling `{effective_ceiling}`"
            );
        }
        Some(raw_mode.to_string())
    } else {
        Some(crate::hub::inherit_permission_mode(
            tool_kind,
            SessionMode::Structured,
            Some(effective_ceiling),
        ))
    };

    Ok((agent_id, tool_kind, acp_agent_id, perm_mode))
}
