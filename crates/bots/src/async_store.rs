//! Bounded-concurrency async boundary over [`Store`] using [`tokio::task::spawn_blocking`]
//! and a [`tokio::sync::Semaphore`].
//!
//! Offloading blocking SQLite queries and retention sweeps onto Tokio's blocking pool keeps
//! async worker threads responsive for YCP v1.0 WebSocket heartbeats, JSON-RPC framing,
//! and streaming session updates.

use crate::store::{
    BotRow, EventDisposition, EventRow, ExternalConnectorRow, InteractionRow, InteractionState,
    OutboxRow, PruneReport, RetentionPolicy, RoutineRun, Store, TaskRow,
};
use anyhow::{anyhow, Result};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// Default maximum number of concurrent blocking SQLite operations allowed in flight.
pub const DEFAULT_ASYNC_STORE_CONCURRENCY: usize = 4;

/// Async facade around [`Store`] that executes SQLite operations on Tokio's blocking thread pool
/// with semaphore-bounded concurrency.
#[derive(Clone)]
pub struct AsyncBotStore {
    store: Store,
    permits: Arc<Semaphore>,
    max_concurrency: usize,
}

impl AsyncBotStore {
    /// Wrap `store` using [`DEFAULT_ASYNC_STORE_CONCURRENCY`] permits.
    pub fn new(store: Store) -> Self {
        Self::with_concurrency(store, DEFAULT_ASYNC_STORE_CONCURRENCY)
    }

    /// Wrap `store` with an explicit concurrency bound (clamped to at least 1 permit).
    pub fn with_concurrency(store: Store, max_concurrency: usize) -> Self {
        let cap = max_concurrency.max(1);
        Self {
            store,
            permits: Arc::new(Semaphore::new(cap)),
            max_concurrency: cap,
        }
    }

    /// Borrow the underlying synchronous [`Store`].
    pub fn inner(&self) -> &Store {
        &self.store
    }

    /// Configured maximum number of concurrent blocking operations.
    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    /// Current number of immediately available semaphore permits.
    pub fn available_permits(&self) -> usize {
        self.permits.available_permits()
    }

    /// Execute a blocking SQLite operation on Tokio's blocking pool while holding
    /// a permit from the bounded concurrency semaphore.
    pub async fn run<F, T>(&self, op: F) -> Result<T>
    where
        F: FnOnce(&Store) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("AsyncBotStore concurrency semaphore closed"))?;
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            op(&store)
        })
        .await
        .map_err(|e| anyhow!("AsyncBotStore blocking task failed: {e}"))?
    }

    /// Run a bounded telemetry retention sweep off the Tokio async worker threads.
    pub async fn prune_telemetry(
        &self,
        now_ms: i64,
        policy: &RetentionPolicy,
    ) -> Result<PruneReport> {
        let policy = policy.clone();
        self.run(move |s| s.prune_telemetry(now_ms, &policy)).await
    }

    pub async fn find_connector_by_token(
        &self,
        token: String,
    ) -> Result<Option<ExternalConnectorRow>> {
        self.run(move |s| s.find_connector_by_token(&token)).await
    }

    pub async fn external_connector(&self, id: String) -> Result<ExternalConnectorRow> {
        self.run(move |s| s.external_connector(&id)).await
    }

    pub async fn outbox_pending_count(&self, connector_id: String) -> Result<usize> {
        self.run(move |s| s.outbox_pending_count(&connector_id)).await
    }

    pub async fn outbox_lease(
        &self,
        connector_id: String,
        bot_id: Option<String>,
        limit: usize,
        lease_ms: i64,
        max_attempts: u32,
        now: i64,
    ) -> Result<Vec<OutboxRow>> {
        self.run(move |s| {
            s.outbox_lease(
                &connector_id,
                bot_id.as_deref(),
                limit,
                lease_ms,
                max_attempts,
                now,
            )
        })
        .await
    }

    pub async fn outbox_ack(
        &self,
        connector_id: String,
        outbox_id: String,
        lease_token: String,
        external_message_id: Option<String>,
        now: i64,
    ) -> Result<bool> {
        self.run(move |s| {
            s.outbox_ack(
                &connector_id,
                &outbox_id,
                &lease_token,
                external_message_id.as_deref(),
                now,
            )
        })
        .await
    }

    pub async fn outbox_reclaim_expired(&self, max_attempts: u32, now: i64) -> Result<usize> {
        self.run(move |s| s.outbox_reclaim_expired(max_attempts, now))
            .await
    }

    pub async fn outbox_due_connectors(&self, now: i64) -> Result<Vec<String>> {
        self.run(move |s| s.outbox_due_connectors(now)).await
    }

    pub async fn events(
        &self,
        bot_id: String,
        before: Option<i64>,
        limit: usize,
        disp: Option<EventDisposition>,
    ) -> Result<Vec<EventRow>> {
        self.run(move |s| s.events(&bot_id, before, limit, disp))
            .await
    }

    pub async fn interactions(
        &self,
        bot_id: Option<String>,
        state: Option<InteractionState>,
        limit: usize,
    ) -> Result<Vec<InteractionRow>> {
        self.run(move |s| s.interactions(bot_id.as_deref(), state, limit))
            .await
    }

    pub async fn expired_pending_interactions(&self, now: i64) -> Result<Vec<InteractionRow>> {
        self.run(move |s| s.expired_pending_interactions(now)).await
    }

    pub async fn runs(
        &self,
        bot_id: String,
        routine_id: Option<String>,
        limit: usize,
    ) -> Result<Vec<RoutineRun>> {
        self.run(move |s| s.runs(&bot_id, routine_id.as_deref(), limit))
            .await
    }

    pub async fn prune_expired_suggestions(&self, now: i64) -> Result<usize> {
        self.run(move |s| s.prune_expired_suggestions(now)).await
    }

    pub async fn bots(&self) -> Result<Vec<BotRow>> {
        self.run(|s| s.bots()).await
    }

    pub async fn bot(&self, id: String) -> Result<BotRow> {
        self.run(move |s| s.bot(&id)).await
    }

    pub async fn active_tasks(&self) -> Result<Vec<TaskRow>> {
        self.run(|s| s.active_tasks()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MS_PER_DAY;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn mk_event(id: &str, bot_id: &str, at: i64, disposition: EventDisposition) -> EventRow {
        EventRow {
            id: id.into(),
            connector_id: "ext_test".into(),
            bot_id: bot_id.into(),
            event_key: format!("key_{id}"),
            event_type: "im.message.created".into(),
            thread: "th_1".into(),
            sender: "u_1".into(),
            text: format!("msg {id}"),
            at,
            disposition,
            ..Default::default()
        }
    }

    fn mk_run(
        id: &str,
        bot_id: &str,
        routine_id: &str,
        state: &str,
        started_at: i64,
        ended_at: Option<i64>,
    ) -> RoutineRun {
        RoutineRun {
            id: id.into(),
            bot_id: bot_id.into(),
            routine_id: routine_id.into(),
            name: format!("Routine {routine_id}"),
            state: state.into(),
            started_at,
            ended_at,
            ..Default::default()
        }
    }

    fn mk_interaction(
        id: &str,
        bot_id: &str,
        event_id: Option<&str>,
        state: InteractionState,
        created_at: i64,
        resolved_at: Option<i64>,
    ) -> InteractionRow {
        InteractionRow {
            id: id.into(),
            bot_id: bot_id.into(),
            event_id: event_id.map(str::to_string),
            kind: "confirm".into(),
            state,
            title: format!("Interaction {id}"),
            summary: "Confirm action".into(),
            created_at,
            resolved_at,
            ..Default::default()
        }
    }

    #[test]
    fn prune_telemetry_enforces_retention_batch_limit_and_preserves_non_terminal_records() {
        let store = Store::open_memory().unwrap();
        let now = 1_800_000_000_000i64;
        let days_ago = |d: i64| now - d * MS_PER_DAY;
        let bot_id = "bot_ret";

        // 1. Seed old (>30d) terminal events covering every terminal EventDisposition (7 rows)
        let old_terminal_events = [
            ("ev_old_filtered", days_ago(45), EventDisposition::Filtered),
            ("ev_old_recorded", days_ago(44), EventDisposition::Recorded),
            ("ev_old_observed", days_ago(43), EventDisposition::Observed),
            ("ev_old_delivered", days_ago(42), EventDisposition::Delivered),
            ("ev_old_attached", days_ago(41), EventDisposition::Attached),
            ("ev_old_ignored", days_ago(40), EventDisposition::Ignored),
            ("ev_old_spawned", days_ago(39), EventDisposition::Spawned),
        ];
        for (id, at, disp) in old_terminal_events {
            let ev = mk_event(id, bot_id, at, disp);
            assert!(store.add_event_with_inbox(&ev, None, at).unwrap().0);
        }

        // Seed an old terminal event referenced by a pending interaction (must be preserved)
        let linked_ev = mk_event(
            "ev_old_linked_pending",
            bot_id,
            days_ago(60),
            EventDisposition::Delivered,
        );
        assert!(store
            .add_event_with_inbox(&linked_ev, None, linked_ev.at)
            .unwrap()
            .0);

        // Seed old (>30d) NON-TERMINAL events (must ALWAYS be preserved)
        for (id, disp) in [
            ("ev_old_queued", EventDisposition::Queued),
            ("ev_old_held", EventDisposition::Held),
        ] {
            let ev = mk_event(id, bot_id, days_ago(120), disp);
            assert!(store.add_event_with_inbox(&ev, None, ev.at).unwrap().0);
        }

        // Seed recent (<30d) terminal events (must be preserved)
        for (id, disp) in [
            ("ev_recent_filtered", EventDisposition::Filtered),
            ("ev_recent_delivered", EventDisposition::Delivered),
        ] {
            let ev = mk_event(id, bot_id, days_ago(10), disp);
            assert!(store.add_event_with_inbox(&ev, None, ev.at).unwrap().0);
        }

        // 2. Seed old (>90d) terminal routine_runs (3 rows)
        for (id, rid, state, started, ended) in [
            ("run_old_done", "r1", "done", days_ago(120), Some(days_ago(119))),
            ("run_old_failed", "r2", "failed", days_ago(110), Some(days_ago(109))),
            ("run_old_skipped", "r3", "skipped", days_ago(100), None),
        ] {
            store
                .save_run(&mk_run(id, bot_id, rid, state, started, ended))
                .unwrap();
        }
        // Old started_at but recent ended_at must be preserved
        store
            .save_run(&mk_run(
                "run_long_recent_end",
                bot_id,
                "r4",
                "done",
                days_ago(120),
                Some(days_ago(5)),
            ))
            .unwrap();
        // Recent terminal run must be preserved
        store
            .save_run(&mk_run(
                "run_recent_done",
                bot_id,
                "r5",
                "done",
                days_ago(20),
                Some(days_ago(20)),
            ))
            .unwrap();
        // Old NON-TERMINAL runs (`queued` / `running`) must ALWAYS be preserved
        store
            .save_run(&mk_run(
                "run_old_queued",
                bot_id,
                "r6",
                "queued",
                days_ago(180),
                None,
            ))
            .unwrap();
        store
            .save_run(&mk_run(
                "run_old_running",
                bot_id,
                "r7",
                "running",
                days_ago(180),
                None,
            ))
            .unwrap();

        // 3. Seed old (>90d) terminal interactions (3 rows: Resolved, Rejected, Expired)
        for (id, state, created, resolved) in [
            ("int_old_resolved", InteractionState::Resolved, days_ago(120), Some(days_ago(119))),
            ("int_old_rejected", InteractionState::Rejected, days_ago(110), Some(days_ago(108))),
            ("int_old_expired", InteractionState::Expired, days_ago(100), None),
        ] {
            store
                .save_interaction(&mk_interaction(id, bot_id, None, state, created, resolved))
                .unwrap();
        }
        // Old created_at but recently resolved must be preserved
        store
            .save_interaction(&mk_interaction(
                "int_recent_resolved",
                bot_id,
                None,
                InteractionState::Resolved,
                days_ago(120),
                Some(days_ago(3)),
            ))
            .unwrap();
        // Recent expired interaction must be preserved
        store
            .save_interaction(&mk_interaction(
                "int_recent_expired",
                bot_id,
                None,
                InteractionState::Expired,
                days_ago(15),
                Some(days_ago(14)),
            ))
            .unwrap();
        // Old NON-TERMINAL Pending interaction (also referencing `ev_old_linked_pending`) must ALWAYS be preserved
        store
            .save_interaction(&mk_interaction(
                "int_old_pending",
                bot_id,
                Some("ev_old_linked_pending"),
                InteractionState::Pending,
                days_ago(200),
                None,
            ))
            .unwrap();

        // Zero batch limit is a clean no-op
        let zero_report = store
            .prune_telemetry(
                now,
                &RetentionPolicy {
                    batch_limit: 0,
                    ..RetentionPolicy::default()
                },
            )
            .unwrap();
        assert_eq!(zero_report, PruneReport::default());

        // First bounded sweep: batch_limit = 2 deletes strictly the 2 oldest expired terminal rows per table
        let batch_policy = RetentionPolicy {
            batch_limit: 2,
            ..RetentionPolicy::default()
        };
        let first = store.prune_telemetry(now, &batch_policy).unwrap();
        assert_eq!(
            first,
            PruneReport {
                events_deleted: 2,
                runs_deleted: 2,
                interactions_deleted: 2,
            }
        );
        assert_eq!(first.total_deleted(), 6);
        // Oldest two were removed; third oldest still present
        assert!(store.event("ev_old_filtered").is_err());
        assert!(store.event("ev_old_recorded").is_err());
        assert!(store.event("ev_old_observed").is_ok());
        assert!(store.run("run_old_done").is_err());
        assert!(store.run("run_old_failed").is_err());
        assert!(store.run("run_old_skipped").is_ok());
        assert!(store.interaction("int_old_resolved").is_err());
        assert!(store.interaction("int_old_rejected").is_err());
        assert!(store.interaction("int_old_expired").is_ok());

        // Second sweep with default batch_limit removes the remaining expired terminal records
        let second = store
            .prune_telemetry(now, &RetentionPolicy::default())
            .unwrap();
        assert_eq!(
            second,
            PruneReport {
                events_deleted: 5,
                runs_deleted: 1,
                interactions_deleted: 1,
            }
        );

        // Third sweep is completely idempotent (nothing left to prune)
        let third = store
            .prune_telemetry(now, &RetentionPolicy::default())
            .unwrap();
        assert_eq!(third, PruneReport::default());

        // Verify ALL non-terminal and recent records remain 100% intact
        for keep_ev in [
            "ev_old_queued",
            "ev_old_held",
            "ev_old_linked_pending",
            "ev_recent_filtered",
            "ev_recent_delivered",
        ] {
            assert!(
                store.event(keep_ev).is_ok(),
                "expected event `{keep_ev}` to be preserved"
            );
        }
        for keep_run in [
            "run_old_queued",
            "run_old_running",
            "run_long_recent_end",
            "run_recent_done",
        ] {
            assert!(
                store.run(keep_run).is_ok(),
                "expected routine run `{keep_run}` to be preserved"
            );
        }
        for keep_int in [
            "int_old_pending",
            "int_recent_resolved",
            "int_recent_expired",
        ] {
            assert!(
                store.interaction(keep_int).is_ok(),
                "expected interaction `{keep_int}` to be preserved"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn async_bot_store_bounds_concurrency_and_prunes_safely_under_parallel_load() {
        let store = Store::open_memory().unwrap();
        let async_store = AsyncBotStore::with_concurrency(store.clone(), 2);
        assert_eq!(async_store.max_concurrency(), 2);
        assert_eq!(async_store.available_permits(), 2);

        // 1. Verify semaphore strictly bounds concurrent blocking tasks to 2
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut gate_handles = Vec::new();
        for _ in 0..8 {
            let a = async_store.clone();
            let cur = in_flight.clone();
            let peak = max_seen.clone();
            gate_handles.push(tokio::spawn(async move {
                a.run(move |_| {
                    let now_in = cur.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now_in, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    cur.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
            }));
        }
        for h in gate_handles {
            h.await.unwrap().unwrap();
        }
        assert!(
            max_seen.load(Ordering::SeqCst) <= 2,
            "semaphore must cap concurrent spawn_blocking calls at 2"
        );
        assert_eq!(async_store.available_permits(), 2);

        // 2. Seed old terminal + non-terminal + recent records and run concurrent prune + queries
        let now = 1_800_000_000_000i64;
        let days_ago = |d: i64| now - d * MS_PER_DAY;
        let bot_id = "bot_async";

        for i in 0..12 {
            let disp = match i % 3 {
                0 => EventDisposition::Filtered,
                1 => EventDisposition::Delivered,
                _ => EventDisposition::Observed,
            };
            let ev = mk_event(&format!("ev_exp_{i}"), bot_id, days_ago(40 + i), disp);
            store.add_event_with_inbox(&ev, None, ev.at).unwrap();
        }
        store
            .add_event_with_inbox(
                &mk_event("ev_keep_queued", bot_id, days_ago(150), EventDisposition::Queued),
                None,
                days_ago(150),
            )
            .unwrap();
        store
            .add_event_with_inbox(
                &mk_event("ev_keep_held", bot_id, days_ago(150), EventDisposition::Held),
                None,
                days_ago(150),
            )
            .unwrap();
        store
            .add_event_with_inbox(
                &mk_event("ev_keep_recent", bot_id, days_ago(2), EventDisposition::Recorded),
                None,
                days_ago(2),
            )
            .unwrap();

        for i in 0..6 {
            let rid = format!("r_{i}");
            let st = if i % 2 == 0 { "done" } else { "failed" };
            store
                .save_run(&mk_run(
                    &format!("run_exp_{i}"),
                    bot_id,
                    &rid,
                    st,
                    days_ago(100 + i),
                    Some(days_ago(99 + i)),
                ))
                .unwrap();
        }
        store
            .save_run(&mk_run(
                "run_keep_running",
                bot_id,
                "r_live",
                "running",
                days_ago(200),
                None,
            ))
            .unwrap();

        for i in 0..6 {
            let st = match i % 3 {
                0 => InteractionState::Resolved,
                1 => InteractionState::Rejected,
                _ => InteractionState::Expired,
            };
            store
                .save_interaction(&mk_interaction(
                    &format!("int_exp_{i}"),
                    bot_id,
                    None,
                    st,
                    days_ago(100 + i),
                    Some(days_ago(95 + i)),
                ))
                .unwrap();
        }
        store
            .save_interaction(&mk_interaction(
                "int_keep_pending",
                bot_id,
                None,
                InteractionState::Pending,
                days_ago(200),
                None,
            ))
            .unwrap();

        let policy = RetentionPolicy {
            batch_limit: 3,
            ..RetentionPolicy::default()
        };

        let mut prune_tasks = Vec::new();
        let mut query_tasks = Vec::new();
        for _ in 0..6 {
            let a = async_store.clone();
            let p = policy.clone();
            prune_tasks.push(tokio::spawn(async move { a.prune_telemetry(now, &p).await }));
        }
        for _ in 0..6 {
            let a = async_store.clone();
            let b = bot_id.to_string();
            query_tasks.push(tokio::spawn(async move {
                let _ = a.events(b.clone(), None, 50, None).await?;
                let _ = a.runs(b.clone(), None, 50).await?;
                let _ = a.interactions(Some(b), None, 50).await?;
                Ok::<(), anyhow::Error>(())
            }));
        }

        let mut total_ev = 0usize;
        let mut total_runs = 0usize;
        let mut total_ints = 0usize;
        for h in prune_tasks {
            let rep = h.await.unwrap().unwrap();
            total_ev += rep.events_deleted;
            total_runs += rep.runs_deleted;
            total_ints += rep.interactions_deleted;
        }
        for h in query_tasks {
            h.await.unwrap().unwrap();
        }

        assert_eq!(total_ev, 12);
        assert_eq!(total_runs, 6);
        assert_eq!(total_ints, 6);

        // Verify all non-terminal and recent rows survived concurrent async pruning
        let rem_events = async_store
            .events(bot_id.into(), None, 50, None)
            .await
            .unwrap();
        let rem_event_ids: Vec<&str> = rem_events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(rem_event_ids.len(), 3);
        assert!(rem_event_ids.contains(&"ev_keep_queued"));
        assert!(rem_event_ids.contains(&"ev_keep_held"));
        assert!(rem_event_ids.contains(&"ev_keep_recent"));

        let rem_runs = async_store
            .runs(bot_id.into(), None, 50)
            .await
            .unwrap();
        assert_eq!(rem_runs.len(), 1);
        assert_eq!(rem_runs[0].id, "run_keep_running");

        let rem_ints = async_store
            .interactions(Some(bot_id.into()), None, 50)
            .await
            .unwrap();
        assert_eq!(rem_ints.len(), 1);
        assert_eq!(rem_ints[0].id, "int_keep_pending");
        assert_eq!(async_store.available_permits(), 2);
    }

    #[test]
    fn prune_telemetry_protects_multi_event_pending_interactions_and_active_tasks() {
        use crate::store::{TaskRow, TaskState};
        use serde_json::json;

        let store = Store::open_memory().unwrap();
        let now = 1_800_000_000_000i64;
        let days_ago = |d: i64| now - d * MS_PER_DAY;
        let bot_id = "bot_prot";

        // Seed 5 OLD protected terminal events (100..96 days ago) ahead of 2 deletable ones (95..94 days ago)
        let mut ev_multi_0 = mk_event("ev_multi_0", bot_id, days_ago(100), EventDisposition::Delivered);
        let ev_multi_1 = mk_event("ev_multi_1", bot_id, days_ago(99), EventDisposition::Delivered);
        let mut ev_task_col = mk_event("ev_task_col", bot_id, days_ago(98), EventDisposition::Delivered);
        ev_task_col.task_id = Some("tsk_active".into());
        let ev_task_json_0 = mk_event("ev_task_json_0", bot_id, days_ago(97), EventDisposition::Delivered);
        let ev_task_json_1 = mk_event("ev_task_json_1", bot_id, days_ago(96), EventDisposition::Spawned);
        let mut ev_done_task = mk_event("ev_done_task", bot_id, days_ago(95), EventDisposition::Spawned);
        ev_done_task.task_id = Some("tsk_done".into());
        let ev_unprotected = mk_event("ev_unprotected", bot_id, days_ago(94), EventDisposition::Filtered);
        ev_multi_0.note = "pending multi-event spawn".into();

        for ev in [
            &ev_multi_0,
            &ev_multi_1,
            &ev_task_col,
            &ev_task_json_0,
            &ev_task_json_1,
            &ev_done_task,
            &ev_unprotected,
        ] {
            assert!(store.add_event_with_inbox(ev, None, ev.at).unwrap().0);
        }

        // Pending multi-event `spawn_task` interaction referencing ev_multi_0 in `event_id` and both in `/args/event_ids`
        let mut multi_inter = mk_interaction(
            "int_multi_pending",
            bot_id,
            Some("ev_multi_0"),
            InteractionState::Pending,
            days_ago(100),
            None,
        );
        multi_inter.kind = "spawn_task".into();
        multi_inter.payload = json!({
            "action": "spawn_task",
            "args": { "event_ids": ["ev_multi_0", "ev_multi_1"] }
        });
        store.save_interaction(&multi_inter).unwrap();

        // Active (non-terminal) task referencing ev_task_json_0 and ev_task_json_1 via JSON `event_ids`
        // (and referenced by ev_task_col via `ycp_events.task_id`)
        store
            .spawn(
                &TaskRow {
                    id: "tsk_active".into(),
                    bot_id: bot_id.into(),
                    host: "local".into(),
                    state: TaskState::Working,
                    title: "Active Task".into(),
                    event_ids: vec!["ev_task_json_0".into(), "ev_task_json_1".into()],
                    created_at: days_ago(98),
                    ..Default::default()
                },
                &[],
                None,
            )
            .unwrap();

        // Terminal task whose linked event is eligible for retention pruning
        store
            .spawn(
                &TaskRow {
                    id: "tsk_done".into(),
                    bot_id: bot_id.into(),
                    host: "local".into(),
                    state: TaskState::Done,
                    title: "Finished Task".into(),
                    event_ids: vec!["ev_done_task".into()],
                    created_at: days_ago(95),
                    ended_at: Some(days_ago(95)),
                    ..Default::default()
                },
                &[],
                None,
            )
            .unwrap();

        // First sweep with batch_limit=1 must stream past the 5 older protected rows and prune `ev_done_task`
        let r1 = store
            .prune_telemetry(
                now,
                &RetentionPolicy {
                    batch_limit: 1,
                    ..RetentionPolicy::default()
                },
            )
            .unwrap();
        assert_eq!(r1.events_deleted, 1);
        assert!(store.event("ev_done_task").is_err());
        assert!(store.event("ev_unprotected").is_ok());

        // Second sweep prunes `ev_unprotected` and leaves all 5 protected events intact
        let r2 = store
            .prune_telemetry(now, &RetentionPolicy::default())
            .unwrap();
        assert_eq!(r2.events_deleted, 1);
        assert!(store.event("ev_unprotected").is_err());

        // Third sweep is a no-op
        let r3 = store
            .prune_telemetry(now, &RetentionPolicy::default())
            .unwrap();
        assert_eq!(r3, PruneReport::default());

        for keep in [
            "ev_multi_0",
            "ev_multi_1",
            "ev_task_col",
            "ev_task_json_0",
            "ev_task_json_1",
        ] {
            assert!(
                store.event(keep).is_ok(),
                "expected protected event `{keep}` to survive retention pruning"
            );
        }
    }

    #[tokio::test]
    async fn prune_telemetry_edge_policies_and_async_store_panic_releases_permit() {
        let store = Store::open_memory().unwrap();
        let now = 1_800_000_000_000i64;
        let old = now - 200 * MS_PER_DAY;
        let bot_id = "bot_edge";

        store
            .add_event_with_inbox(
                &mk_event("ev_edge", bot_id, old, EventDisposition::Filtered),
                None,
                old,
            )
            .unwrap();
        store
            .save_run(&mk_run("run_edge", bot_id, "r1", "done", old, Some(old)))
            .unwrap();
        store
            .save_interaction(&mk_interaction(
                "int_edge",
                bot_id,
                None,
                InteractionState::Resolved,
                old,
                Some(old),
            ))
            .unwrap();

        // 1. All retention windows set to 0 disables pruning cleanly
        let disabled = RetentionPolicy {
            event_retention_days: 0,
            run_retention_days: 0,
            interaction_retention_days: 0,
            batch_limit: 500,
        };
        assert_eq!(
            store.prune_telemetry(now, &disabled).unwrap(),
            PruneReport::default()
        );
        assert!(store.event("ev_edge").is_ok());
        assert!(store.run("run_edge").is_ok());
        assert!(store.interaction("int_edge").is_ok());

        // 2. Overflow-prone u32::MAX days and negative timestamps saturate safely without panic
        let max_policy = RetentionPolicy {
            event_retention_days: u32::MAX,
            run_retention_days: u32::MAX,
            interaction_retention_days: u32::MAX,
            batch_limit: 500,
        };
        for ts in [now, -1_000, i64::MIN / 2] {
            assert_eq!(
                store.prune_telemetry(ts, &max_policy).unwrap(),
                PruneReport::default()
            );
        }

        // 3. Blocking task panic (`JoinError`) must still release the OwnedSemaphorePermit
        let async_store = AsyncBotStore::with_concurrency(store.clone(), 1);
        assert_eq!(async_store.available_permits(), 1);
        let panic_res: Result<()> = async_store
            .run(|_| -> Result<()> {
                panic!("simulated blocking panic");
            })
            .await;
        assert!(panic_res.is_err());
        assert_eq!(
            async_store.available_permits(),
            1,
            "semaphore permit must be released when spawn_blocking task panics"
        );
        // Subsequent async query succeeds immediately without deadlock
        assert!(async_store.bots().await.is_ok());
    }
}
