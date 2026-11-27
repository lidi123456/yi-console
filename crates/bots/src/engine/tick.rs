use super::helpers::{attr, card, in_active_hours, now_ms, truncate};
use super::{Engine, Inbox, TurnTrust, APPROVAL_HOURS, RUN_HOURS};
use crate::config::BotConfig;
use crate::store::{ApprovalState, EventDisposition, TaskState};
use serde_json::json;

impl Engine {
    pub(super) async fn tick(&self) {
        let now = now_ms();
        for t in self.store.active_tasks().unwrap_or_default() {
            let Ok(b) = self.store.bot(&t.bot_id) else { continue };
            let limit = b.config.task.timeout_minutes as i64 * 60_000;
            if t.state == TaskState::Working && limit > 0 && t.started_at.is_some_and(|s| now - s > limit) {
                if let Some(sid) = &t.session_id {
                    let _ = self.rpc(&t.host, "session.interrupt", json!({"sessionId": sid})).await;
                }
                let Ok(Some(fresh)) = self.store.update_task(&t.id, |fresh| {
                    if fresh.state != TaskState::Working || !fresh.started_at.is_some_and(|s| now - s > limit) {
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
                self.attention(&fresh.bot_id, Some(&fresh.id), &format!("{}: timed out", fresh.title), "normal");
                self.push(&fresh.bot_id, format!("<report task=\"{}\" title=\"{}\" state=\"failed\">Timed out after {} minutes.</report>", fresh.id, attr(&fresh.title), b.config.task.timeout_minutes), true);
            }
        }
        for ap in self.store.approvals(None, Some(ApprovalState::Pending), 500).unwrap_or_default() {
            if now - ap.created_at > APPROVAL_HOURS * 3_600_000 {
                let Ok(Some(ap)) = self.store.expire_approval(&ap.id, now) else { continue };
                let what = if ap.kind == "reply" { "reply" } else { "action" };
                self.push(
                    &ap.bot_id,
                    format!(
                        "<approval id=\"{}\" state=\"expired\" kind=\"{}\" text=\"{}\">Your drafted {what} ({}) was not approved within {APPROVAL_HOURS} hours and was dropped.</approval>",
                        ap.id,
                        ap.kind,
                        attr(&truncate(&ap.text, 120)),
                        truncate(&ap.text, 200)
                    ),
                    false,
                );
                self.changed();
            }
        }
        for mut r in self.store.open_runs().unwrap_or_default() {
            if now - r.started_at > RUN_HOURS * 3_600_000 {
                r.state = "failed".into();
                r.summary = "No result".into();
                r.ended_at = Some(now);
                let _ = self.store.save_run(&r);
                self.changed();
            }
        }
        for b in self.store.bots().unwrap_or_default() {
            if b.config.enabled {
                self.schedule_routines(&b.config);
                self.release_held(&b.config);
                self.start_queued(&b.config.id).await;
                self.deliver(&b.config.id).await;
            }
        }
        for o in self.store.outbox_due(now).unwrap_or_default() {
            self.attempt(o).await;
        }
        self.tidy_tasks().await;
    }

    /// Ended tasks: the worktree goes as soon as the task ends, unless something in it is uncommitted (its branch
    /// stays either way); after `keepDays` the session goes too, and a worktree that is clean by then.
    async fn tidy_tasks(&self) {
        let now = now_ms();
        let mut changed = false;
        for mut t in self.store.untidy_tasks().unwrap_or_default() {
            let Ok(b) = self.store.bot(&t.bot_id) else { continue };
            if self.task_busy.lock().unwrap().get(&t.id).copied().unwrap_or(false) {
                continue;
            }
            let keep = b.config.task.keep_days as i64 * 86_400_000;
            let due = keep > 0 && t.ended_at.is_some_and(|e| now - e > keep);
            let fresh = t.worktree.as_ref().is_some_and(|w| w["dirty"] != true && w["error"].is_null());
            if fresh || (due && t.worktree.is_some()) {
                self.drop_worktree(&mut t).await;
                changed = true;
            }
            if due {
                self.clean_task(&mut t).await;
                changed = true;
            }
        }
        if changed {
            self.changed();
        }
    }

    /// Events held outside active hours, delivered once they start (or the hours are removed)
    fn release_held(&self, c: &BotConfig) {
        if !in_active_hours(c) {
            return;
        }
        let mut held = self.store.events(&c.id, None, 200, Some(EventDisposition::Held)).unwrap_or_default();
        if held.is_empty() {
            return;
        }
        held.sort_by_key(|e| e.at);
        let mut any = false;
        for mut e in held {
            e.disposition = EventDisposition::Queued;
            e.note.clear();
            let text = card(&e, self.explicit(c, &e), &self.instance_label(&e.instance_id));
            let mut item = Inbox {
                text,
                events: vec![e.id.clone()],
                wake: true,
                owner: false,
                trust: TurnTrust::External,
                workspaces: vec![],
                reviewing: vec![],
                run: None,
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
