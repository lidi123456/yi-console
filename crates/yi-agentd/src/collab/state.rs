//! Authoritative daemon-side state machine hooks (`hub/emit.rs`, `hub/deliver.rs`,
//! `hub/mod.rs`), startup reconciliation, and Worker-side `report` / `ask` signal handlers.

use super::types::*;
use super::{first_line_snippet, recompute_run_status_locked, ActiveAttemptRef, CollabManager};
use crate::hub::Hub;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use yi_proto::{CollabWorkerMeta, EventBody, SessionInfo, SessionMode, SessionStatus, ToolKind};

impl CollabManager {
    /// Rehydrate active collab attempt index on daemon startup and reconcile any interrupted
    /// attempts whose worker process did not survive restart.
    pub fn hydrate_from_store(&self, hub: &Hub) {
        let _guard = self.state_lock.lock().unwrap();
        let Ok(attempts) = hub.store.list_non_terminal_collab_attempts() else {
            return;
        };
        let now = crate::util::now_ms();
        let mut touched_runs = HashSet::new();
        let mut active = self.active_by_session.write().unwrap();

        for mut att in attempts {
            let Ok(Some(mut task)) = hub.store.get_collab_task(&att.task_id) else {
                continue;
            };
            let is_latest = task.latest_attempt_id.as_deref() == Some(att.id.as_str());
            if !is_latest {
                att.status = CollabTaskStatus::Cancelled;
                att.outcome = CollabOutcome::Cancelled;
                att.updated_at = now;
                att.ended_at = Some(now);
                let _ = hub.store.save_collab_attempt(&att);
                let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
                continue;
            }
            let principal_id = hub
                .store
                .get_collab_run(&att.run_id)
                .ok()
                .flatten()
                .map(|r| r.principal_id)
                .unwrap_or_default();

            match hub.info(&att.session_id) {
                Ok(sess) => match sess.status {
                    SessionStatus::Idle if att.report_done || att.status == CollabTaskStatus::Finishing => {
                        att.status = CollabTaskStatus::Completed;
                        att.outcome = CollabOutcome::Success;
                        att.updated_at = now;
                        att.ended_at = Some(now);
                        task.status = CollabTaskStatus::Completed;
                        task.outcome = CollabOutcome::Success;
                        task.updated_at = now;
                        let _ = hub.store.save_collab_attempt(&att);
                        let _ = hub.store.save_collab_task(&task);
                        touched_runs.insert(att.run_id.clone());
                    }
                    SessionStatus::Idle
                        if matches!(att.status, CollabTaskStatus::WaitingReply | CollabTaskStatus::Blocked) =>
                    {
                        active.insert(
                            att.session_id.clone(),
                            ActiveAttemptRef {
                                run_id: att.run_id.clone(),
                                task_id: att.task_id.clone(),
                                attempt_id: att.id.clone(),
                                principal_id,
                            },
                        );
                    }
                    SessionStatus::Idle => {
                        att.status = CollabTaskStatus::Completed;
                        att.outcome = CollabOutcome::Unknown;
                        att.updated_at = now;
                        att.ended_at = Some(now);
                        task.status = CollabTaskStatus::Completed;
                        task.outcome = CollabOutcome::Unknown;
                        task.updated_at = now;
                        let _ = hub.store.save_collab_attempt(&att);
                        let _ = hub.store.save_collab_task(&task);
                        touched_runs.insert(att.run_id.clone());
                    }
                    SessionStatus::Exited | SessionStatus::Error => {
                        let reason = "Worker process did not survive daemon restart".to_string();
                        att.status = CollabTaskStatus::Failed;
                        att.outcome = CollabOutcome::Failed;
                        att.last_error = Some(reason.clone());
                        att.updated_at = now;
                        att.ended_at = Some(now);
                        task.status = CollabTaskStatus::Failed;
                        task.outcome = CollabOutcome::Failed;
                        task.last_error = Some(reason);
                        task.updated_at = now;
                        let _ = hub.store.save_collab_attempt(&att);
                        let _ = hub.store.save_collab_task(&task);
                        let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
                        touched_runs.insert(att.run_id.clone());
                    }
                    SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingPermission => {
                        active.insert(
                            att.session_id.clone(),
                            ActiveAttemptRef {
                                run_id: att.run_id.clone(),
                                task_id: att.task_id.clone(),
                                attempt_id: att.id.clone(),
                                principal_id,
                            },
                        );
                    }
                },
                Err(_) => {
                    let reason = "Worker session no longer exists after daemon restart".to_string();
                    att.status = CollabTaskStatus::Cancelled;
                    att.outcome = CollabOutcome::Cancelled;
                    att.last_error = Some(reason.clone());
                    att.updated_at = now;
                    att.ended_at = Some(now);
                    task.status = CollabTaskStatus::Cancelled;
                    task.outcome = CollabOutcome::Cancelled;
                    task.last_error = Some(reason);
                    task.updated_at = now;
                    let _ = hub.store.save_collab_attempt(&att);
                    let _ = hub.store.save_collab_task(&task);
                    let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
                    touched_runs.insert(att.run_id.clone());
                }
            }
        }
        drop(active);
        for run_id in touched_runs {
            recompute_run_status_locked(hub, &run_id, now);
        }
    }

    /// Hook called from `hub/emit.rs` after persisting a non-ephemeral session event.
    pub fn on_session_event(&self, hub: &Hub, sid: &str, body: &EventBody, info: &SessionInfo) {
        if !self.tracks_session(sid) {
            return;
        }
        let relevant = matches!(
            body,
            EventBody::PermissionRequest { .. }
                | EventBody::PermissionResolved { .. }
                | EventBody::UserMessage { .. }
                | EventBody::Interrupted { .. }
                | EventBody::Status {
                    status: SessionStatus::Exited | SessionStatus::Error,
                    ..
                }
        );
        if !relevant {
            return;
        }

        let guard = self.state_lock.lock().unwrap();
        let Some(aref) = self.active_by_session.read().unwrap().get(sid).cloned() else {
            return;
        };
        let Ok(Some(mut task)) = hub.store.get_collab_task(&aref.task_id) else {
            return;
        };
        if task.latest_attempt_id.as_deref() != Some(aref.attempt_id.as_str()) {
            self.active_by_session.write().unwrap().remove(sid);
            return;
        }
        let Ok(Some(mut att)) = hub.store.get_collab_attempt(&aref.attempt_id) else {
            return;
        };
        if att.status.is_terminal() {
            self.active_by_session.write().unwrap().remove(sid);
            return;
        }

        let now = crate::util::now_ms();
        let mut msg: Option<String> = None;
        let next = match body {
            EventBody::PermissionRequest { title, .. } => {
                msg = Some(title.clone());
                Some((CollabTaskStatus::WaitingApproval, CollabOutcome::Pending))
            }
            EventBody::PermissionResolved { .. } if info.pending_permissions == 0 => {
                if att.status == CollabTaskStatus::WaitingApproval {
                    let resumed = if att.report_done {
                        CollabTaskStatus::Finishing
                    } else {
                        CollabTaskStatus::Running
                    };
                    Some((resumed, CollabOutcome::Pending))
                } else {
                    None
                }
            }
            EventBody::UserMessage { .. } => {
                if matches!(
                    att.status,
                    CollabTaskStatus::Pending | CollabTaskStatus::Blocked | CollabTaskStatus::WaitingReply
                ) {
                    Some((CollabTaskStatus::Running, CollabOutcome::Pending))
                } else {
                    None
                }
            }
            EventBody::Interrupted { .. } => {
                msg = Some("Worker turn was interrupted".into());
                Some((CollabTaskStatus::Cancelled, CollabOutcome::Cancelled))
            }
            EventBody::Status {
                status: SessionStatus::Exited,
                message,
                ..
            } => {
                if att.report_done || att.status == CollabTaskStatus::Finishing {
                    Some((CollabTaskStatus::Completed, CollabOutcome::Success))
                } else {
                    msg = Some(
                        message
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "Worker process exited before completing".into()),
                    );
                    Some((CollabTaskStatus::Failed, CollabOutcome::Failed))
                }
            }
            EventBody::Status {
                status: SessionStatus::Error,
                message,
                ..
            } => {
                msg = Some(
                    message
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "Worker process terminated with error".into()),
                );
                Some((CollabTaskStatus::Failed, CollabOutcome::Failed))
            }
            _ => None,
        };

        let Some((new_status, new_outcome)) = next else {
            return;
        };
        if att.status == new_status && att.outcome == new_outcome {
            return;
        }
        att.status = new_status;
        att.outcome = new_outcome;
        att.updated_at = now;
        if new_status.is_terminal() {
            att.ended_at = Some(now);
        }
        if new_status == CollabTaskStatus::Failed {
            att.last_error = msg.clone();
            task.last_error = msg.clone();
        }
        task.status = new_status;
        task.outcome = new_outcome;
        task.updated_at = now;

        let _ = hub.store.save_collab_attempt(&att);
        let _ = hub.store.save_collab_task(&task);
        if new_status.is_terminal() {
            self.active_by_session.write().unwrap().remove(sid);
            let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
            recompute_run_status_locked(hub, &aref.run_id, now);
        }
        self.emit_event(
            &aref.run_id,
            &aref.task_id,
            &aref.attempt_id,
            "status",
            new_status,
            new_outcome,
            msg.clone(),
            None,
        );
        drop(guard);
        if new_status.is_terminal() {
            self.maybe_notify_parent(hub, &task, "status", msg.as_deref());
        }
    }

    /// Authoritative settle hook called from `hub/deliver.rs::after_turn` and `hub/mod.rs::restart_when_settled`
    /// once a turn completes and background tasks/queued messages are inspected.
    pub fn on_turn_settled(
        &self,
        hub: &Hub,
        sid: &str,
        stop_reason: Option<&str>,
        has_queued: bool,
        has_bg_tasks: bool,
    ) {
        if !self.tracks_session(sid) || has_queued || has_bg_tasks {
            return;
        }
        let guard = self.state_lock.lock().unwrap();
        let Some(aref) = self.active_by_session.read().unwrap().get(sid).cloned() else {
            return;
        };
        let Ok(Some(mut task)) = hub.store.get_collab_task(&aref.task_id) else {
            return;
        };
        if task.latest_attempt_id.as_deref() != Some(aref.attempt_id.as_str()) {
            self.active_by_session.write().unwrap().remove(sid);
            return;
        }
        let Ok(Some(mut att)) = hub.store.get_collab_attempt(&aref.attempt_id) else {
            return;
        };
        if att.status.is_terminal() {
            self.active_by_session.write().unwrap().remove(sid);
            return;
        }

        let now = crate::util::now_ms();
        let (new_status, new_outcome, err_msg) = match stop_reason {
            Some("error" | "failed") => (
                CollabTaskStatus::Failed,
                CollabOutcome::Failed,
                Some(format!(
                    "Worker turn ended with {}",
                    stop_reason.unwrap_or("error")
                )),
            ),
            Some("interrupted" | "cancelled") => (
                CollabTaskStatus::Cancelled,
                CollabOutcome::Cancelled,
                Some("Worker turn was interrupted".into()),
            ),
            _ => {
                // Worker yielded its turn while awaiting Coordinator reply or host approval: keep waiting!
                if matches!(
                    att.status,
                    CollabTaskStatus::WaitingReply
                        | CollabTaskStatus::Blocked
                        | CollabTaskStatus::WaitingApproval
                ) {
                    return;
                }
                if att.report_done || att.status == CollabTaskStatus::Finishing {
                    (CollabTaskStatus::Completed, CollabOutcome::Success, None)
                } else {
                    if task.summary.is_none() {
                        if let Some(fallback) = last_assistant_snippet(hub, sid) {
                            task.summary = Some(fallback.clone());
                            att.report_summary = Some(fallback);
                        }
                    }
                    (CollabTaskStatus::Completed, CollabOutcome::Unknown, None)
                }
            }
        };

        att.status = new_status;
        att.outcome = new_outcome;
        att.updated_at = now;
        att.ended_at = Some(now);
        if new_status == CollabTaskStatus::Failed {
            att.last_error = err_msg.clone();
            task.last_error = err_msg.clone();
        }
        task.status = new_status;
        task.outcome = new_outcome;
        task.updated_at = now;

        let _ = hub.store.save_collab_attempt(&att);
        let _ = hub.store.save_collab_task(&task);
        self.active_by_session.write().unwrap().remove(sid);
        let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
        recompute_run_status_locked(hub, &aref.run_id, now);
        let notify_detail = err_msg.or_else(|| task.summary.clone());
        self.emit_event(
            &aref.run_id,
            &aref.task_id,
            &aref.attempt_id,
            "status",
            new_status,
            new_outcome,
            notify_detail.clone(),
            None,
        );
        drop(guard);
        self.maybe_notify_parent(hub, &task, "status", notify_detail.as_deref());
    }

    /// Called from `hub/mod.rs::delete_with_opts` when a Worker session is deleted.
    pub fn on_session_deleted(&self, hub: &Hub, sid: &str) {
        if !self.tracks_session(sid) {
            return;
        }
        let guard = self.state_lock.lock().unwrap();
        let Some(aref) = self.active_by_session.write().unwrap().remove(sid) else {
            return;
        };
        let Ok(Some(mut task)) = hub.store.get_collab_task(&aref.task_id) else {
            return;
        };
        if task.latest_attempt_id.as_deref() != Some(aref.attempt_id.as_str()) {
            return;
        }
        let Ok(Some(mut att)) = hub.store.get_collab_attempt(&aref.attempt_id) else {
            return;
        };
        if att.status.is_terminal() {
            return;
        }
        let now = crate::util::now_ms();
        att.status = CollabTaskStatus::Cancelled;
        att.outcome = CollabOutcome::Cancelled;
        att.updated_at = now;
        att.ended_at = Some(now);
        task.status = CollabTaskStatus::Cancelled;
        task.outcome = CollabOutcome::Cancelled;
        task.updated_at = now;
        let _ = hub.store.save_collab_attempt(&att);
        let _ = hub.store.save_collab_task(&task);
        let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
        recompute_run_status_locked(hub, &aref.run_id, now);
        self.emit_event(
            &aref.run_id,
            &aref.task_id,
            &aref.attempt_id,
            "status",
            CollabTaskStatus::Cancelled,
            CollabOutcome::Cancelled,
            Some("Worker session was closed".into()),
            None,
        );
        drop(guard);
        self.maybe_notify_parent(hub, &task, "status", Some("Worker session was closed"));
    }

    /// Worker signal: `collab.report` (allowed even in `readOnly` / `plan` mode via `CollabSignal`).
    pub fn record_report(
        &self,
        hub: &Hub,
        worker_session: &SessionInfo,
        meta: &CollabWorkerMeta,
        status_str: &str,
        summary: &str,
        artifacts: Vec<String>,
    ) -> Result<Value> {
        let report_kind = status_str.trim().to_ascii_lowercase();
        if !matches!(report_kind.as_str(), "progress" | "done" | "blocked" | "failed") {
            bail!("Invalid report `status` `{status_str}` (expected: progress | done | blocked | failed)");
        }
        let summary_trimmed = summary.trim();
        if summary_trimmed.is_empty() {
            bail!("Missing required `summary` in collab.report");
        }

        let guard = self.state_lock.lock().unwrap();
        let mut task = hub
            .store
            .get_collab_task(&meta.task_id)?
            .ok_or_else(|| anyhow!("Collaboration task not found: {}", meta.task_id))?;

        // Generational isolation: late reports from superseded attempts MUST NOT mutate newer attempts or task state.
        if task.latest_attempt_id.as_deref() != Some(meta.attempt_id.as_str()) {
            return Ok(json!({
                "accepted": false,
                "superseded": true,
                "taskId": meta.task_id,
                "attemptId": meta.attempt_id,
                "latestAttemptId": task.latest_attempt_id,
            }));
        }

        let mut att = hub
            .store
            .get_collab_attempt(&meta.attempt_id)?
            .ok_or_else(|| anyhow!("Collaboration attempt not found: {}", meta.attempt_id))?;

        if att.status.is_terminal() {
            return Ok(json!({
                "accepted": false,
                "alreadyTerminal": true,
                "taskId": task.id,
                "attemptId": att.id,
                "status": att.status.as_str(),
                "outcome": att.outcome.as_str(),
            }));
        }

        let now = crate::util::now_ms();
        task.summary = Some(summary_trimmed.to_string());
        if !artifacts.is_empty() {
            task.artifacts = artifacts.clone();
        }
        att.report_summary = Some(summary_trimmed.to_string());

        match report_kind.as_str() {
            "progress" => {
                if att.status == CollabTaskStatus::Pending {
                    att.status = CollabTaskStatus::Running;
                }
            }
            "done" => {
                att.report_done = true;
                let already_settled = worker_session.status == SessionStatus::Idle
                    && worker_session.queued.is_empty()
                    && worker_session.background_tasks.is_empty();
                if already_settled {
                    att.status = CollabTaskStatus::Completed;
                    att.outcome = CollabOutcome::Success;
                    att.ended_at = Some(now);
                    self.active_by_session.write().unwrap().remove(&att.session_id);
                } else {
                    att.status = CollabTaskStatus::Finishing;
                    att.outcome = CollabOutcome::Pending;
                }
            }
            "blocked" => {
                att.status = CollabTaskStatus::Blocked;
                att.outcome = CollabOutcome::Pending;
            }
            "failed" => {
                att.status = CollabTaskStatus::Failed;
                att.outcome = CollabOutcome::Failed;
                att.last_error = Some(summary_trimmed.to_string());
                att.ended_at = Some(now);
                task.last_error = Some(summary_trimmed.to_string());
                self.active_by_session.write().unwrap().remove(&att.session_id);
                let _ = hub.store.cancel_pending_collab_questions_for_attempt(&att.id, now);
            }
            _ => unreachable!(),
        }

        att.updated_at = now;
        task.status = att.status;
        task.outcome = att.outcome;
        task.updated_at = now;
        hub.store.save_collab_attempt(&att)?;
        hub.store.save_collab_task(&task)?;
        if att.status.is_terminal() {
            recompute_run_status_locked(hub, &meta.run_id, now);
        }

        let ev = self.emit_event(
            &meta.run_id,
            &meta.task_id,
            &meta.attempt_id,
            "report",
            att.status,
            att.outcome,
            Some(summary_trimmed.to_string()),
            Some(json!({
                "reportStatus": report_kind,
                "artifacts": artifacts,
            })),
        );
        drop(guard);
        if att.status.is_terminal() || att.status == CollabTaskStatus::Blocked {
            self.maybe_notify_parent(hub, &task, "report", Some(summary_trimmed));
        }

        Ok(json!({
            "accepted": true,
            "taskId": task.id,
            "attemptId": att.id,
            "status": att.status.as_str(),
            "outcome": att.outcome.as_str(),
            "cursor": ev.seq,
        }))
    }

    /// Worker signal: `collab.ask` (transitions Attempt to `WaitingReply` and immediately wakes `collab.wait`).
    pub fn record_question(
        &self,
        hub: &Hub,
        meta: &CollabWorkerMeta,
        question: &str,
        options: Vec<String>,
    ) -> Result<Value> {
        let q_text = question.trim();
        if q_text.is_empty() {
            bail!("Missing required `question` in collab.ask");
        }

        let guard = self.state_lock.lock().unwrap();
        let mut task = hub
            .store
            .get_collab_task(&meta.task_id)?
            .ok_or_else(|| anyhow!("Collaboration task not found: {}", meta.task_id))?;

        if task.latest_attempt_id.as_deref() != Some(meta.attempt_id.as_str()) {
            return Ok(json!({
                "accepted": false,
                "superseded": true,
                "taskId": meta.task_id,
                "attemptId": meta.attempt_id,
            }));
        }

        let mut att = hub
            .store
            .get_collab_attempt(&meta.attempt_id)?
            .ok_or_else(|| anyhow!("Collaboration attempt not found: {}", meta.attempt_id))?;
        if att.status.is_terminal() {
            return Ok(json!({
                "accepted": false,
                "alreadyTerminal": true,
                "status": att.status.as_str(),
            }));
        }

        let now = crate::util::now_ms();
        let qid = format!("q-{}", super::short_uuid());
        let q = CollabQuestion {
            id: qid.clone(),
            run_id: meta.run_id.clone(),
            task_id: meta.task_id.clone(),
            attempt_id: meta.attempt_id.clone(),
            question: q_text.to_string(),
            options: options.clone(),
            answer: None,
            status: "pending".into(),
            created_at: now,
            answered_at: None,
        };
        att.status = CollabTaskStatus::WaitingReply;
        att.updated_at = now;
        task.status = CollabTaskStatus::WaitingReply;
        task.updated_at = now;
        hub.store.save_collab_question(&q)?;
        hub.store.save_collab_attempt(&att)?;
        hub.store.save_collab_task(&task)?;

        let ev = self.emit_event(
            &meta.run_id,
            &meta.task_id,
            &meta.attempt_id,
            "question",
            CollabTaskStatus::WaitingReply,
            CollabOutcome::Pending,
            Some(q_text.to_string()),
            Some(json!({
                "questionId": qid,
                "options": options,
            })),
        );
        drop(guard);
        self.maybe_notify_parent(
            hub,
            &task,
            "question",
            Some(&format!("questionId={qid}: {q_text}")),
        );

        Ok(json!({
            "accepted": true,
            "questionId": qid,
            "taskId": task.id,
            "attemptId": att.id,
            "status": att.status.as_str(),
            "cursor": ev.seq,
            "note": "Your question has been delivered to the Coordinator. End your current turn cleanly and wait for their reply.",
        }))
    }

    /// Optional non-blocking auto-wake for in-session Coordinators when `task.notify_parent` is true.
    /// Delivers a concise `<yi-collab-notify>` message on a blocking thread (queues if parent is busy,
    /// wakes parent if idle) without holding `state_lock`.
    pub(super) fn maybe_notify_parent(
        &self,
        hub: &Hub,
        task: &CollabTask,
        event_kind: &str,
        detail: Option<&str>,
    ) {
        if !task.notify_parent {
            return;
        }
        let Ok(Some(run)) = hub.store.get_collab_run(&task.run_id) else {
            return;
        };
        let Some(parent_sid) = run.parent_session_id else {
            return;
        };
        let Some(hub_arc) = self.hub_ref.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let Ok(parent_info) = hub_arc.info(&parent_sid) else {
            return;
        };
        if !parent_info.tool.has_process()
            || parent_info.tool == ToolKind::Shell
            || parent_info.mode != SessionMode::Structured
            || parent_info.bot.is_some()
        {
            return;
        }
        let mut msg = format!(
            "<yi-collab-notify runId=\"{}\" taskId=\"{}\" event=\"{}\" status=\"{}\" outcome=\"{}\">\nWorker task \"{}\" transitioned to `{}` (outcome: `{}`).",
            task.run_id,
            task.id,
            event_kind,
            task.status.as_str(),
            task.outcome.as_str(),
            task.title,
            task.status.as_str(),
            task.outcome.as_str(),
        );
        if let Some(d) = detail.map(str::trim).filter(|s| !s.is_empty()) {
            msg.push_str(&format!("\nDetail: {}", first_line_snippet(d, 300)));
        }
        if task.status == CollabTaskStatus::WaitingReply {
            msg.push_str("\nReply with `collab.reply` to unblock the Worker.");
        } else if task.worktree_path.is_some() && task.status == CollabTaskStatus::Completed {
            msg.push_str("\nInspect changes with `collab.diff` and merge with `collab.apply`.");
        }
        msg.push_str("\n</yi-collab-notify>");

        let work = move || {
            let _ = hub_arc.send_with_delivery(
                &parent_sid,
                &msg,
                vec![],
                true,
                yi_proto::SendDelivery::Queue,
                Some("collab".into()),
                vec![],
                false,
            );
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(work);
        } else {
            let _ = std::thread::Builder::new()
                .name("collab-notify-parent".into())
                .spawn(work);
        }
    }
}

fn last_assistant_snippet(hub: &Hub, sid: &str) -> Option<String> {
    let (evs, _) = hub.store.events_tail(sid, None, 40).ok()?;
    for ev in evs.into_iter().rev() {
        if let EventBody::AssistantText { text, .. } = ev.body {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(first_line_snippet(trimmed, 240));
            }
        }
    }
    None
}
