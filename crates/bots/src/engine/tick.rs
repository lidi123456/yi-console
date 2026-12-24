use super::helpers::{attr, event_card, in_active_hours, now_ms, truncate};
use super::{Engine, Inbox, TurnTrust, OUTBOX_ATTEMPTS, RUN_HOURS};
use crate::config::BotConfig;
use crate::rules::{evaluate_rules, RuleAction, RuleInput};
use crate::store::{EventDisposition, RetentionPolicy, TaskState};
use serde_json::json;
use std::sync::atomic::Ordering;

const TELEMETRY_PRUNE_INTERVAL_MS: i64 = 3_600_000;

impl Engine {
    pub(super) async fn tick(&self) {
        let now = now_ms();

        // 1. Task timeouts (respect manual takeover: never time out a task the owner took over)
        for t in self.store.active_tasks().unwrap_or_default() {
            let Ok(b) = self.store.bot(&t.bot_id) else { continue };
            let limit = b.config.task.timeout_minutes as i64 * 60_000;
            if t.state == TaskState::Working && !t.manual && limit > 0 && t.started_at.is_some_and(|s| now - s > limit) {
                if let Some(sid) = &t.session_id {
                    let _ = self.rpc("session.interrupt", json!({ "sessionId": sid })).await;
                }
                let Ok(Some(fresh)) = self.store.update_task(&t.id, |fresh| {
                    if fresh.state != TaskState::Working
                        || fresh.manual
                        || !fresh.started_at.is_some_and(|s| now - s > limit)
                    {
                        return Ok(None);
                    }
                    fresh.state = TaskState::Failed;
                    fresh.ended_at = Some(now);
                    fresh.last_report = Some(json!({"state": "failed", "summary": "Timed out", "at": now}));
                    Ok(Some(fresh.clone()))
                }) else {
                    continue;
                };
                self.release_task_desktop(&fresh).await;
                self.settle_task_interactions(
                    &fresh.id,
                    super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                    "superseded",
                    "system",
                    "Task timed out",
                    Some("Task timed out"),
                )
                .await;
                self.attention(&fresh.bot_id, Some(&fresh.id), &format!("{}: timed out", fresh.title), "normal");
                self.push(
                    &fresh.bot_id,
                    format!(
                        "<report task=\"{}\" title=\"{}\" state=\"failed\">Timed out after {} minutes.</report>",
                        fresh.id,
                        attr(&fresh.title),
                        b.config.task.timeout_minutes
                    ),
                    true,
                );
            }
        }

        // 2. Expire ALL overdue pending interactions via indexed query and sync external cards
        for inter in self.store.expired_pending_interactions(now).unwrap_or_default() {
            if let Ok(Some(expired)) = self.store.expire_interaction(&inter.id, now) {
                self.close_interaction_events_if_unblocked(
                    &expired,
                    EventDisposition::Ignored,
                    Some("confirmation expired"),
                );
                self.sync_interaction_cards(&expired, "Expired (no response in time)").await;
                self.emit_interaction_card(&expired);
                self.push(
                    &expired.bot_id,
                    format!(
                        "<interaction id=\"{}\" kind=\"{}\" state=\"expired\" title=\"{}\">Pending confirmation expired without owner response: {}</interaction>",
                        expired.id,
                        expired.kind,
                        attr(&truncate(&expired.title, 120)),
                        truncate(&expired.summary, 200),
                    ),
                    false,
                );
                self.changed();
            }
        }

        // 3. Stale routine runs
        for mut r in self.store.open_runs().unwrap_or_default() {
            if now - r.started_at > RUN_HOURS * 3_600_000 {
                r.state = "failed".into();
                r.summary = "No result".into();
                r.ended_at = Some(now);
                let _ = self.store.save_run(&r);
                self.changed();
            }
        }

        // 4. Routines, active hours release, queued tasks, inbox delivery, overnight Memory Tidy-Up, Look Around
        let _ = self.async_store.prune_expired_suggestions(now).await;
        for b in self.store.bots().unwrap_or_default() {
            if b.config.enabled {
                self.schedule_routines(&b.config);
                self.release_held(&b.config);
                self.start_queued(&b.config.id).await;
                self.deliver(&b.config.id).await;
                self.maybe_run_overnight_tidy_up(&b.config);
                self.spawn_scheduled_look_around(b.config.clone());
            }
        }

        // 5. Reclaim expired outbox leases and push due items to online external connectors
        let _ = self.store.outbox_reclaim_expired(OUTBOX_ATTEMPTS, now);
        for cid in self.store.outbox_due_connectors(now).unwrap_or_default() {
            self.flush_connector_outbox(&cid).await;
        }

        // 6. Prune expired interactive auth sessions, tidy ended tasks, and sweep expired telemetry off-thread
        self.auth_sessions.prune_expired();
        self.tidy_tasks().await;
        let last_prune = self.last_telemetry_prune_ms.load(Ordering::Relaxed);
        if last_prune == 0
            || now < last_prune
            || now.saturating_sub(last_prune) >= TELEMETRY_PRUNE_INTERVAL_MS
        {
            match self
                .async_store
                .prune_telemetry(now, &RetentionPolicy::default())
                .await
            {
                Ok(_) => {
                    self.last_telemetry_prune_ms.store(now, Ordering::Relaxed);
                }
                Err(e) => {
                    eprintln!("[bots tick] telemetry retention prune failed: {e}");
                }
            }
        }
    }

    pub(super) async fn tidy_tasks(&self) {
        let now = now_ms();
        let mut changed = false;
        let mut branch_cache = super::tasks::RepoBranchCache::default();
        for mut t in self.store.untidy_tasks().unwrap_or_default() {
            if self.cleaning_bots.lock().unwrap().contains(&t.bot_id) {
                continue;
            }
            if self.is_task_in_flight(&t.id) {
                continue;
            }
            let Ok(b) = self.store.bot(&t.bot_id) else { continue };
            // Never auto-delete the user's own session/worktree adopted via Hand-to-Bot,
            // while still cleaning up any Bot-created upgraded worktree or Bot-created session.
            let is_adopted = t.spec["adopted"].as_bool() == Some(true);
            let bot_wt = super::helpers::has_bot_created_worktree(&t);
            let bot_sess = super::helpers::has_bot_created_session(&t);
            if is_adopted && !bot_wt && !bot_sess {
                continue;
            }
            let keep = b.config.task.keep_days as i64 * 86_400_000;
            let due = keep > 0 && t.ended_at.is_some_and(|e| now - e > keep);
            let fresh = bot_wt
                && t.worktree.as_ref().is_some_and(|w| {
                    w["dirty"] != true && w["unmerged"] != true && w["error"].is_null()
                });
            if fresh || (due && bot_wt) {
                let wt_res = self
                    .drop_worktree_safe(&mut t, true, true, false, Some(&mut branch_cache))
                    .await;
                if wt_res.metadata_updated
                    || matches!(
                        wt_res.status,
                        super::tasks::WorktreeCleanupStatus::Removed
                            | super::tasks::WorktreeCleanupStatus::AlreadyGone
                    )
                {
                    changed = true;
                }
            }
            if due {
                if let Ok(sess_res) = self.clean_task_sessions_cas(&mut t, false).await {
                    if sess_res.mutated {
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.changed();
        }
    }

    fn release_held(&self, c: &BotConfig) {
        if !in_active_hours(c) {
            return;
        }
        let mut held = self
            .store
            .events(&c.id, None, 200, Some(EventDisposition::Held))
            .unwrap_or_default();
        if held.is_empty() {
            return;
        }
        held.sort_by_key(|e| e.at);
        let mut any = false;
        for mut e in held {
            // Re-evaluate current L1 rules so rule_policy, allowed_task_modes, hint_sop, and Drop/Record
            // updates are faithfully preserved when releasing held events.
            let rule_input = RuleInput {
                connector_id: &e.connector_id,
                event_type: &e.event_type,
                thread_id: &e.thread,
                channel_id: &e.channel_id,
                channel_type: &e.channel_type,
                channel_name: &e.channel_name,
                sender_id: &e.sender,
                sender_name: &e.sender_name,
                sender_role: &e.sender_role,
                addressed: e.addressed,
                text: &e.text,
                meta: &e.meta,
            };
            let eval = evaluate_rules(&c.rules, &rule_input, false);
            match eval.action {
                RuleAction::Drop => {
                    e.disposition = EventDisposition::Filtered;
                    e.note = eval.reason;
                    if self.store.update_event(&e).is_ok() {
                        any = true;
                    }
                    continue;
                }
                RuleAction::Record => {
                    e.disposition = EventDisposition::Recorded;
                    e.note = eval.reason;
                    if self.store.update_event(&e).is_ok() {
                        any = true;
                    }
                    continue;
                }
                RuleAction::Route => {}
            }
            e.disposition = EventDisposition::Queued;
            e.note.clear();
            let text = event_card(
                &e,
                &self.connector_label(&e.connector_id),
                (!eval.route.note.is_empty()).then_some(eval.route.note.as_str()),
                eval.route.hint_sop.as_deref(),
            );
            let mut item = Inbox {
                text,
                events: vec![e.id.clone()],
                wake: true,
                owner: false,
                trust: TurnTrust::External,
                workspaces: vec![],
                reviewing: vec![],
                run: None,
                rule_policy: eval.route.policy,
                allowed_task_modes: eval.route.allowed_task_modes,
                look_around: false,
                db_id: None,
            };
            let Ok(raw) = serde_json::to_string(&item) else { continue };
            let Ok(db_id) = self.store.update_event_with_inbox(&e, &raw, now_ms()) else { continue };
            item.db_id = Some(db_id);
            self.push_item(&c.id, item);
            any = true;
        }
        if any {
            self.changed();
        }
    }
}
