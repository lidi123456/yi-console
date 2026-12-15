//! Event-driven cursor-based `collab.wait` with lossless replay, `seq` deduplication,
//! lag catch-up, and single-request `CancelToken` cancellation.

use super::types::*;
use super::CollabManager;
use crate::capabilities::{CallerContext, CancelToken};
use crate::hub::Hub;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use tokio::sync::broadcast;

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 120_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;

pub struct WaitInput {
    pub run_id: Option<String>,
    pub task_ids: Vec<String>,
    pub cursor: u64,
    /// `"any"` | `"all"`
    pub wait_for: String,
    pub timeout_ms: u64,
}

impl CollabManager {
    /// Event-driven async wait for collaboration milestones with cursor replay & single-request cancellation.
    /// Cancelling `wait` NEVER stops any Worker.
    pub async fn wait_for_events(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        input: WaitInput,
        cancel: &CancelToken,
    ) -> Result<Value> {
        let wait_for = match input.wait_for.trim().to_ascii_lowercase().as_str() {
            "" | "any" => "any",
            "all" => "all",
            other => bail!("Invalid `waitFor` `{other}` (expected: any | all)"),
        };
        let timeout_ms = if input.timeout_ms == 0 {
            DEFAULT_WAIT_TIMEOUT_MS
        } else {
            input.timeout_ms.clamp(100, MAX_WAIT_TIMEOUT_MS)
        };

        // Subscribe BEFORE inspecting snapshots or event_log so zero wakeups can be lost in between.
        let mut rx = self.events_tx.subscribe();

        let (run_id_opt, watched_ids) =
            self.resolve_wait_targets(hub, caller, input.run_id.as_deref(), &input.task_ids)?;
        if watched_ids.is_empty() {
            bail!("No collaboration tasks matched the requested `runId` / `taskIds`");
        }

        let mut events: Vec<CollabEvent> = Vec::new();
        let mut last_seen_seq = input.cursor;
        self.catch_up_event_log(&watched_ids, &mut last_seen_seq, &mut events);

        let check_ready = |evs: &[CollabEvent]| -> Result<bool> {
            let tasks = load_tasks_by_ids(hub, &watched_ids)?;
            if wait_for == "any" {
                if !evs.is_empty() {
                    return Ok(true);
                }
                if input.cursor == 0
                    && tasks
                        .iter()
                        .any(|t| t.status.is_terminal() || t.status.needs_attention())
                {
                    return Ok(true);
                }
                Ok(false)
            } else {
                let all_terminal = tasks.iter().all(|t| t.status.is_terminal());
                let any_attention_event = evs
                    .iter()
                    .any(|e| e.kind == "question" || e.status.needs_attention());
                let none_in_progress = tasks
                    .iter()
                    .all(|t| t.status.is_terminal() || t.status.needs_attention());
                // Wake when:
                // 1. All watched tasks are terminal, OR
                // 2. A new attention event arrived, OR
                // 3. No watched task is actively running/finishing AND either this is an initial
                //    call (`cursor == 0`) or a new event arrived (`!evs.is_empty`, e.g. Task B
                //    finished while Task A is still WaitingApproval/WaitingReply).
                Ok(all_terminal
                    || any_attention_event
                    || (none_in_progress && (input.cursor == 0 || !evs.is_empty())))
            }
        };

        if cancel.is_cancelled() {
            return self.build_wait_result(
                hub,
                run_id_opt.as_deref(),
                &watched_ids,
                events,
                last_seen_seq,
                false,
                true,
            );
        }
        if check_ready(&events)? {
            return self.build_wait_result(
                hub,
                run_id_opt.as_deref(),
                &watched_ids,
                events,
                last_seen_seq,
                false,
                false,
            );
        }

        let deadline = tokio::time::sleep(std::time::Duration::from_millis(timeout_ms));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    return self.build_wait_result(hub, run_id_opt.as_deref(), &watched_ids, events, last_seen_seq, false, true);
                }
                _ = &mut deadline => {
                    return self.build_wait_result(hub, run_id_opt.as_deref(), &watched_ids, events, last_seen_seq, true, false);
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(ev) => {
                            if ev.seq > last_seen_seq && watched_ids.contains(&ev.task_id) {
                                last_seen_seq = ev.seq;
                                events.push(ev);
                                if check_ready(&events)? {
                                    return self.build_wait_result(hub, run_id_opt.as_deref(), &watched_ids, events, last_seen_seq, false, false);
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            self.catch_up_event_log(&watched_ids, &mut last_seen_seq, &mut events);
                            if check_ready(&events)? {
                                return self.build_wait_result(hub, run_id_opt.as_deref(), &watched_ids, events, last_seen_seq, false, false);
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return self.build_wait_result(hub, run_id_opt.as_deref(), &watched_ids, events, last_seen_seq, false, true);
                        }
                    }
                }
            }
        }
    }

    fn catch_up_event_log(
        &self,
        watched_ids: &HashSet<String>,
        last_seen_seq: &mut u64,
        events: &mut Vec<CollabEvent>,
    ) {
        let log = self.event_log.lock().unwrap();
        for ev in log.iter() {
            if ev.seq > *last_seen_seq && watched_ids.contains(&ev.task_id) {
                *last_seen_seq = ev.seq;
                events.push(ev.clone());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_wait_result(
        &self,
        hub: &Hub,
        run_id: Option<&str>,
        watched_ids: &HashSet<String>,
        events: Vec<CollabEvent>,
        last_seen_seq: u64,
        timed_out: bool,
        cancelled: bool,
    ) -> Result<Value> {
        let tasks = load_tasks_by_ids(hub, watched_ids)?;
        let next_cursor = events
            .iter()
            .map(|e| e.seq)
            .max()
            .unwrap_or_else(|| self.current_cursor().max(last_seen_seq));
        let mut pending_questions = Vec::new();
        let mut seen_runs = HashSet::new();
        for t in &tasks {
            if seen_runs.insert(t.run_id.clone()) {
                for q in hub.store.list_collab_questions_for_run(&t.run_id, true)? {
                    if watched_ids.contains(&q.task_id) {
                        pending_questions.push(q);
                    }
                }
            }
        }
        let all_terminal = tasks.iter().all(|t| t.status.is_terminal());
        Ok(json!({
            "runId": run_id,
            "timedOut": timed_out,
            "cancelled": cancelled,
            "allTerminal": all_terminal,
            "nextCursor": next_cursor,
            "events": events,
            "tasks": tasks,
            "pendingQuestions": pending_questions,
        }))
    }

    fn resolve_wait_targets(
        &self,
        hub: &Hub,
        caller: &CallerContext,
        run_id: Option<&str>,
        task_ids: &[String],
    ) -> Result<(Option<String>, HashSet<String>)> {
        let mut ids = HashSet::new();
        let mut resolved_run = run_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if !task_ids.is_empty() {
            for raw in task_ids {
                let tid = raw.trim();
                if tid.is_empty() {
                    continue;
                }
                let task = hub
                    .store
                    .get_collab_task(tid)?
                    .ok_or_else(|| anyhow!("Collaboration task not found: {tid}"))?;
                let _ = self.load_authorized_run(hub, caller, &task.run_id)?;
                if resolved_run.is_none() {
                    resolved_run = Some(task.run_id.clone());
                }
                ids.insert(task.id);
            }
            return Ok((resolved_run, ids));
        }

        let Some(rid) = resolved_run.as_deref() else {
            bail!("Provide `runId` or `taskIds` for collab.wait");
        };
        let _ = self.load_authorized_run(hub, caller, rid)?;
        for t in hub.store.list_collab_tasks_for_run(rid)? {
            ids.insert(t.id);
        }
        Ok((resolved_run, ids))
    }
}

fn load_tasks_by_ids(hub: &Hub, ids: &HashSet<String>) -> Result<Vec<CollabTask>> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(t) = hub.store.get_collab_task(id)? {
            out.push(t);
        }
    }
    out.sort_by_key(|t| t.created_at);
    Ok(out)
}
