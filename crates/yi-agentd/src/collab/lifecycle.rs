//! Coordinator interaction & lifecycle controls: `reply`, `send`, `stop`, `close`, `archive`, `cleanup`, `status`.

use super::types::*;
use super::{first_line_snippet, recompute_run_status_locked, ActiveAttemptRef, CollabManager};
use crate::capabilities::CallerContext;
use crate::hub::Hub;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

impl CollabManager {
    /// Coordinator answers a Worker's pending `collab.ask` question and resumes the Worker.
    pub fn reply_to_question(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        question_id: Option<&str>,
        task_id: Option<&str>,
        answer: &str,
    ) -> Result<Value> {
        let answer_trimmed = answer.trim();
        if answer_trimmed.is_empty() {
            bail!("Missing required `answer` for collab.reply");
        }

        let q = if let Some(qid) = question_id.map(str::trim).filter(|s| !s.is_empty()) {
            hub.store
                .get_collab_question(qid)?
                .ok_or_else(|| anyhow!("Collaboration question not found: {qid}"))?
        } else if let Some(tid) = task_id.map(str::trim).filter(|s| !s.is_empty()) {
            let task = hub
                .store
                .get_collab_task(tid)?
                .ok_or_else(|| anyhow!("Collaboration task not found: {tid}"))?;
            hub.store
                .list_collab_questions_for_run(&task.run_id, true)?
                .into_iter()
                .find(|q| q.task_id == tid)
                .ok_or_else(|| anyhow!("No pending question for task `{tid}`"))?
        } else {
            bail!("Provide `questionId` or `taskId` for collab.reply");
        };

        let run = self.load_authorized_run(hub, caller, &q.run_id)?;
        let prompt = format!(
            "<yi-collab-reply questionId=\"{}\">\nQuestion: {}\nCoordinator reply: {}\n</yi-collab-reply>",
            q.id, q.question, answer_trimmed
        );

        // Transition state + register `active_by_session` + emit `replied` BEFORE `hub.send` so fast
        // replies/exits cannot be overwritten back to `Running` or precede the returned cursor.
        let (prev_q, prev_att, prev_task, session_id, ev) = {
            let _guard = self.state_lock.lock().unwrap();
            let cur_q = hub
                .store
                .get_collab_question(&q.id)?
                .ok_or_else(|| anyhow!("Collaboration question not found: {}", q.id))?;
            if cur_q.status != "pending" {
                bail!("Question `{}` is already `{}`", cur_q.id, cur_q.status);
            }
            let mut task = hub
                .store
                .get_collab_task(&cur_q.task_id)?
                .ok_or_else(|| anyhow!("Collaboration task not found: {}", cur_q.task_id))?;
            let mut att = hub
                .store
                .get_collab_attempt(&cur_q.attempt_id)?
                .ok_or_else(|| anyhow!("Collaboration attempt not found: {}", cur_q.attempt_id))?;
            if task.latest_attempt_id.as_deref() != Some(att.id.as_str()) {
                bail!(
                    "Question `{}` belongs to a superseded attempt; reply to the latest attempt instead",
                    cur_q.id
                );
            }
            if att.status.is_terminal() {
                bail!("Attempt `{}` is already `{}`", att.id, att.status.as_str());
            }

            let prev_q = cur_q.clone();
            let prev_att = att.clone();
            let prev_task = task.clone();
            let now = crate::util::now_ms();

            let mut answered = cur_q;
            answered.answer = Some(answer_trimmed.to_string());
            answered.status = "answered".into();
            answered.answered_at = Some(now);
            att.status = CollabTaskStatus::Running;
            att.updated_at = now;
            task.status = CollabTaskStatus::Running;
            task.updated_at = now;

            hub.store.save_collab_question(&answered)?;
            hub.store.save_collab_attempt(&att)?;
            hub.store.save_collab_task(&task)?;
            self.active_by_session.write().unwrap().insert(
                att.session_id.clone(),
                ActiveAttemptRef {
                    run_id: run.id.clone(),
                    task_id: task.id.clone(),
                    attempt_id: att.id.clone(),
                    principal_id: run.principal_id.clone(),
                },
            );
            recompute_run_status_locked(hub, &run.id, now);
            let ev = self.emit_event(
                &q.run_id,
                &prev_task.id,
                &prev_att.id,
                "replied",
                CollabTaskStatus::Running,
                CollabOutcome::Pending,
                Some(first_line_snippet(answer_trimmed, 120)),
                Some(json!({ "questionId": q.id })),
            );
            (prev_q, prev_att, prev_task, att.session_id, ev)
        };

        // Queue cleanly if the Worker is still finishing its `collab.ask` turn so we never collide
        // with an active turn on non-steer adapters.
        if let Err(e) = hub.send_with_delivery(
            &session_id,
            &prompt,
            vec![],
            true,
            yi_proto::SendDelivery::Queue,
            None,
            vec![],
            false,
        ) {
            let _guard = self.state_lock.lock().unwrap();
            if hub
                .store
                .get_collab_attempt(&prev_att.id)
                .ok()
                .flatten()
                .is_some_and(|a| !a.status.is_terminal())
            {
                let _ = hub.store.save_collab_question(&prev_q);
                let _ = hub.store.save_collab_attempt(&prev_att);
                let _ = hub.store.save_collab_task(&prev_task);
            }
            return Err(e);
        }

        Ok(json!({
            "ok": true,
            "questionId": q.id,
            "taskId": prev_task.id,
            "attemptId": prev_att.id,
            "sessionId": session_id,
            "status": "running",
            "cursor": ev.seq,
        }))
    }

    /// Coordinator sends a follow-up instruction to a Worker Task (waking `Blocked`/`WaitingReply`/`Completed`
    /// or queueing on `Running`). Cancels any pending `collab.ask` question on the same attempt.
    pub fn send_to_task(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        task_id: &str,
        message: &str,
    ) -> Result<Value> {
        let text = message.trim();
        if text.is_empty() {
            bail!("Missing required `message` for collab.send");
        }
        let task_check = hub
            .store
            .get_collab_task(task_id)?
            .ok_or_else(|| anyhow!("Collaboration task not found: {task_id}"))?;
        let run = self.load_authorized_run(hub, caller, &task_check.run_id)?;
        let framed = format!("<yi-collab-message taskId=\"{task_id}\">\n{text}\n</yi-collab-message>");

        let (prev_att, prev_task, prev_pending_qs, session_id, ev) = {
            let _guard = self.state_lock.lock().unwrap();
            let mut task = hub
                .store
                .get_collab_task(task_id)?
                .ok_or_else(|| anyhow!("Collaboration task not found: {task_id}"))?;
            let att_id = task
                .latest_attempt_id
                .clone()
                .ok_or_else(|| anyhow!("Task `{task_id}` has no active attempt"))?;
            let mut att = hub
                .store
                .get_collab_attempt(&att_id)?
                .ok_or_else(|| anyhow!("Collaboration attempt not found: {att_id}"))?;
            if matches!(att.status, CollabTaskStatus::Failed | CollabTaskStatus::Cancelled) {
                bail!(
                    "Task `{task_id}` is `{}`; use `collab.retry` to start a new attempt",
                    att.status.as_str()
                );
            }

            let prev_att = att.clone();
            let prev_task = task.clone();
            let prev_pending_qs: Vec<CollabQuestion> = hub
                .store
                .list_collab_questions_for_run(&task.run_id, true)?
                .into_iter()
                .filter(|q| q.attempt_id == att.id)
                .collect();

            let now = crate::util::now_ms();
            let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
            att.report_done = false;
            att.status = CollabTaskStatus::Running;
            att.outcome = CollabOutcome::Pending;
            att.ended_at = None;
            att.updated_at = now;
            task.status = CollabTaskStatus::Running;
            task.outcome = CollabOutcome::Pending;
            task.updated_at = now;
            hub.store.save_collab_attempt(&att)?;
            hub.store.save_collab_task(&task)?;
            self.active_by_session.write().unwrap().insert(
                att.session_id.clone(),
                ActiveAttemptRef {
                    run_id: run.id.clone(),
                    task_id: task.id.clone(),
                    attempt_id: att.id.clone(),
                    principal_id: run.principal_id.clone(),
                },
            );
            recompute_run_status_locked(hub, &run.id, now);
            let ev = self.emit_event(
                &run.id,
                &prev_task.id,
                &prev_att.id,
                "status",
                CollabTaskStatus::Running,
                CollabOutcome::Pending,
                Some("Coordinator sent follow-up message".into()),
                None,
            );
            (prev_att, prev_task, prev_pending_qs, att.session_id, ev)
        };

        // Pass `queue: true` so a running Worker safely enqueues the follow-up message.
        if let Err(e) = hub.send(&session_id, &framed, vec![], true, None) {
            let _guard = self.state_lock.lock().unwrap();
            if hub
                .store
                .get_collab_attempt(&prev_att.id)
                .ok()
                .flatten()
                .is_some_and(|a| !a.status.is_terminal())
            {
                let _ = hub.store.save_collab_attempt(&prev_att);
                let _ = hub.store.save_collab_task(&prev_task);
                for q in prev_pending_qs {
                    let _ = hub.store.save_collab_question(&q);
                }
                if prev_att.status.is_terminal() {
                    self.active_by_session.write().unwrap().remove(&session_id);
                }
                recompute_run_status_locked(hub, &run.id, crate::util::now_ms());
            }
            return Err(e);
        }

        Ok(json!({
            "ok": true,
            "taskId": prev_task.id,
            "attemptId": prev_att.id,
            "sessionId": session_id,
            "status": "running",
            "cursor": ev.seq,
        }))
    }

    /// Lifecycle step 1 — Stop: atomically mark non-terminal Attempts `Cancelled` and unregister
    /// `active_by_session` BEFORE calling `hub.interrupt` (preventing duplicate `Cancelled` events).
    pub fn stop(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        run_id: Option<&str>,
        task_id: Option<&str>,
    ) -> Result<Value> {
        let initial_tasks = self.resolve_target_tasks(hub, caller, run_id, task_id)?;
        let target_ids: Vec<String> = initial_tasks.into_iter().map(|t| t.id).collect();
        let now = crate::util::now_ms();
        let mut to_interrupt: Vec<(String, String)> = Vec::new();
        let mut touched_runs = HashSet::new();

        {
            let _guard = self.state_lock.lock().unwrap();
            for tid in &target_ids {
                let Ok(Some(mut task)) = hub.store.get_collab_task(tid) else {
                    continue;
                };
                if task.status.is_terminal() {
                    continue;
                }
                let Some(att_id) = task.latest_attempt_id.clone() else {
                    continue;
                };
                let Ok(Some(mut att)) = hub.store.get_collab_attempt(&att_id) else {
                    continue;
                };
                if att.status.is_terminal() {
                    continue;
                }
                // Remove from active tracking FIRST so `hub.interrupt` -> `on_session_event(Interrupted)`
                // does not race and emit a duplicate Cancelled event.
                self.active_by_session.write().unwrap().remove(&att.session_id);
                att.status = CollabTaskStatus::Cancelled;
                att.outcome = CollabOutcome::Cancelled;
                att.updated_at = now;
                att.ended_at = Some(now);
                task.status = CollabTaskStatus::Cancelled;
                task.outcome = CollabOutcome::Cancelled;
                task.updated_at = now;
                hub.store.save_collab_attempt(&att)?;
                hub.store.save_collab_task(&task)?;
                let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
                touched_runs.insert(task.run_id.clone());
                self.emit_event(
                    &task.run_id,
                    &task.id,
                    &att.id,
                    "status",
                    CollabTaskStatus::Cancelled,
                    CollabOutcome::Cancelled,
                    Some("Stopped by Coordinator".into()),
                    None,
                );
                to_interrupt.push((task.id, att.session_id));
            }
            for rid in &touched_runs {
                recompute_run_status_locked(hub, rid, now);
            }
        }

        let mut stopped = Vec::with_capacity(to_interrupt.len());
        for (tid, sid) in to_interrupt {
            let _ = hub.interrupt(&sid);
            stopped.push(tid);
        }

        Ok(json!({
            "ok": true,
            "stoppedTaskIds": stopped,
            "cursor": self.current_cursor(),
        }))
    }

    /// Lifecycle step 2 — Close: delete finished/stopped Worker session(s) while preserving worktrees
    /// unless `cleanup_worktree` is explicitly requested (and only when clean).
    pub fn close_task(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        task_id: &str,
        cleanup_worktree: bool,
    ) -> Result<Value> {
        let task = hub
            .store
            .get_collab_task(task_id)?
            .ok_or_else(|| anyhow!("Collaboration task not found: {task_id}"))?;
        let _run = self.load_authorized_run(hub, caller, &task.run_id)?;
        if !task.status.is_terminal() {
            bail!(
                "Task `{task_id}` is `{}`; call `collab.stop` before closing its session",
                task.status.as_str()
            );
        }
        let attempts = hub.store.list_collab_attempts_for_task(task_id)?;
        let mut closed_sessions = Vec::new();
        for att in attempts {
            if hub.info(&att.session_id).is_ok() {
                hub.delete(&att.session_id)?;
                closed_sessions.push(att.session_id);
            }
        }

        let worktree_cleaned = if cleanup_worktree && task.worktree_path.is_some() {
            Some(self.cleanup_worktree(hub, caller, task_id, false)?)
        } else {
            None
        };

        Ok(json!({
            "ok": true,
            "taskId": task_id,
            "closedSessions": closed_sessions,
            "worktreePreserved": task.worktree_path.is_some() && worktree_cleaned.is_none(),
            "worktreeCleanup": worktree_cleaned,
        }))
    }

    /// Lifecycle step 3 — Archive: mark a finished Run archived while keeping records & worktrees intact.
    pub fn archive_run(&self, hub: &Hub, caller: &CallerContext, run_id: &str) -> Result<Value> {
        let mut run = self.load_authorized_run(hub, caller, run_id)?;
        let tasks = hub.store.list_collab_tasks_for_run(run_id)?;
        if tasks.iter().any(|t| !t.status.is_terminal()) {
            bail!("Run `{run_id}` still has non-terminal tasks; stop or wait for them before archiving");
        }
        let now = crate::util::now_ms();
        run.status = CollabRunStatus::Archived;
        run.archived_at = Some(now);
        run.updated_at = now;
        hub.store.save_collab_run(&run)?;
        Ok(json!({
            "ok": true,
            "runId": run.id,
            "status": run.status.as_str(),
            "archivedAt": now,
        }))
    }

    /// Lifecycle step 4 — Cleanup: safely remove a Task's managed worktree (refuses dirty worktrees
    /// and worktrees still occupied by an open session).
    pub fn cleanup_worktree(
        &self,
        hub: &Arc<Hub>,
        caller: &CallerContext,
        task_id: &str,
        delete_branch: bool,
    ) -> Result<Value> {
        let mut task = hub
            .store
            .get_collab_task(task_id)?
            .ok_or_else(|| anyhow!("Collaboration task not found: {task_id}"))?;
        let _run = self.load_authorized_run(hub, caller, &task.run_id)?;
        let Some(wt_path) = task.worktree_path.clone() else {
            return Ok(json!({
                "ok": true,
                "taskId": task_id,
                "removed": false,
                "reason": "Task has no managed worktree",
            }));
        };
        if !Path::new(&wt_path).exists() {
            task.worktree_path = None;
            task.updated_at = crate::util::now_ms();
            hub.store.save_collab_task(&task)?;
            return Ok(json!({
                "ok": true,
                "taskId": task_id,
                "removed": false,
                "reason": "Worktree directory already removed",
            }));
        }

        let wt_norm = crate::gitops::canonical_path_key(&wt_path);
        let occupied = hub.list().into_iter().any(|s| {
            s.workspace_dir.is_none()
                && (s.parent_id.is_none() || s.collab.is_some())
                && crate::gitops::canonical_path_key(&s.cwd) == wt_norm
        });
        if occupied {
            bail!(
                "Worktree `{wt_path}` is still bound to an open session; call `collab.close` first"
            );
        }

        let wt_root = crate::gitops::worktree_root(&hub.settings.read().unwrap());
        let resolved =
            crate::gitops::preflight_worktree_remove(&wt_root, Some(&task.base_cwd), &wt_path, false)?;
        crate::worktree_config::run_trusted_archive_hook_if_any(&task.base_cwd, &resolved, None);
        hub.delete_workspace_terminals(&resolved);
        crate::gitops::worktree_remove_in_repo(&task.base_cwd, &resolved, false, delete_branch)?;

        task.worktree_path = None;
        task.updated_at = crate::util::now_ms();
        hub.store.save_collab_task(&task)?;

        Ok(json!({
            "ok": true,
            "taskId": task_id,
            "removed": true,
            "path": wt_path,
            "deleteBranch": delete_branch,
        }))
    }

    /// Inspect a single Run (tasks, latest attempts, pending questions) or list recent Runs for this caller.
    pub fn get_status(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        run_id: Option<&str>,
        include_archived: bool,
        limit: usize,
    ) -> Result<Value> {
        if let Some(rid) = run_id.map(str::trim).filter(|s| !s.is_empty()) {
            let run = self.load_authorized_run(hub, caller, rid)?;
            return self.render_run_snapshot(hub, &run);
        }
        let pid_filter =
            if caller.external().is_some_and(|e| e.tier == yi_proto::ExternalMcpTier::Operator) {
                None
            } else {
                Some(caller.principal_id())
            };
        let runs = hub.store.list_collab_runs(pid_filter, include_archived, limit)?;
        let mut rows = Vec::with_capacity(runs.len());
        for r in runs {
            if caller.is_external() && caller.check_path(Path::new(&r.base_cwd)).is_err() {
                continue;
            }
            let tasks = hub.store.list_collab_tasks_for_run(&r.id)?;
            let pending_q = hub.store.list_collab_questions_for_run(&r.id, true)?.len();
            rows.push(json!({
                "runId": r.id,
                "title": r.title,
                "principalId": r.principal_id,
                "baseCwd": r.base_cwd,
                "status": r.status.as_str(),
                "taskCount": tasks.len(),
                "activeTasks": tasks.iter().filter(|t| !t.status.is_terminal()).count(),
                "completedTasks": tasks.iter().filter(|t| t.status == CollabTaskStatus::Completed).count(),
                "failedTasks": tasks.iter().filter(|t| t.status == CollabTaskStatus::Failed).count(),
                "pendingQuestions": pending_q,
                "updatedAt": r.updated_at,
            }));
        }
        Ok(json!({
            "runs": rows,
            "cursor": self.current_cursor(),
        }))
    }

    fn render_run_snapshot(&self, hub: &Hub, run: &CollabRun) -> Result<Value> {
        let tasks = hub.store.list_collab_tasks_for_run(&run.id)?;
        let questions = hub.store.list_collab_questions_for_run(&run.id, false)?;
        let mut task_rows = Vec::with_capacity(tasks.len());
        for t in tasks {
            let attempts = hub.store.list_collab_attempts_for_task(&t.id)?;
            let latest_attempt = attempts.last().cloned();
            let mut val = serde_json::to_value(&t)?;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("attemptCount".into(), json!(attempts.len()));
                if let Some(la) = latest_attempt {
                    obj.insert("sessionId".into(), json!(la.session_id));
                    obj.insert("attemptNo".into(), json!(la.attempt_no));
                    obj.insert("latestAttempt".into(), serde_json::to_value(&la)?);
                }
            }
            task_rows.push(val);
        }
        Ok(json!({
            "run": run,
            "tasks": task_rows,
            "questions": questions,
            "cursor": self.current_cursor(),
        }))
    }

    fn resolve_target_tasks(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        run_id: Option<&str>,
        task_id: Option<&str>,
    ) -> Result<Vec<CollabTask>> {
        if let Some(tid) = task_id.map(str::trim).filter(|s| !s.is_empty()) {
            let task = hub
                .store
                .get_collab_task(tid)?
                .ok_or_else(|| anyhow!("Collaboration task not found: {tid}"))?;
            let _ = self.load_authorized_run(hub, caller, &task.run_id)?;
            return Ok(vec![task]);
        }
        if let Some(rid) = run_id.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = self.load_authorized_run(hub, caller, rid)?;
            return hub.store.list_collab_tasks_for_run(rid);
        }
        bail!("Provide `taskId` or `runId`");
    }
}
