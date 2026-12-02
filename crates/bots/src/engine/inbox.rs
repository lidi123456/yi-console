use super::helpers::{
    attr, batch_trust_of, card, clip, final_text, fmt_tokens, follow_up, in_active_hours, is_session_not_found, local_day, local_midnight,
    now_ms, session_tokens, short_id, truncate,
};
use super::{Engine, Inbox, TurnTrust, ENGINE_ORIGIN};
use crate::config::{Accept, Ambient, BotConfig};
use crate::connectors::builtin;
use crate::connectors::TriggerEvent;
use crate::prompt;
use crate::store::{Attention, EventDisposition, EventRow, OutboxRow, TaskState};
use crate::tools::{self, OFFLINE_MARK, TASK_SERVER};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use yi_proto::{error_codes, AppError};

impl Engine {
    pub(super) fn push(&self, bot_id: &str, text: String, wake: bool) {
        self.push_item(bot_id, Inbox::note(text, wake, TurnTrust::External));
    }

    pub(super) fn push_trusted(&self, bot_id: &str, text: String, wake: bool, trust: TurnTrust) {
        self.push_item(bot_id, Inbox::note(text, wake, trust));
    }

    /// Restore undelivered Bot inbox items persisted in SQLite `bot_inbox`.
    /// Historical `trigger_events` with `disposition='queued'` are never replayed on restart.
    pub fn load_persisted_inbox(&self) {
        let valid_bots: HashSet<String> = self
            .store
            .bots()
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.config.id)
            .collect();
        let mut stale_ids = vec![];
        for (id, bot_id, data) in self.store.load_inbox().unwrap_or_default() {
            if !valid_bots.contains(&bot_id) {
                stale_ids.push(id);
                continue;
            }
            let Ok(mut item) = serde_json::from_str::<Inbox>(&data) else {
                stale_ids.push(id);
                continue;
            };
            if let Some(ref rid) = item.run {
                if self.store.run(rid).map(|r| r.state != "queued").unwrap_or(true) {
                    stale_ids.push(id);
                    continue;
                }
            }
            item.db_id = Some(id);
            self.bots.lock().unwrap().entry(bot_id).or_default().inbox.push(item);
        }
        if !stale_ids.is_empty() {
            let _ = self.store.delete_inbox(&stale_ids);
        }
    }

    pub(super) fn push_item(&self, bot_id: &str, mut item: Inbox) {
        if item.db_id.is_none() {
            if let Ok(raw) = serde_json::to_string(&item) {
                if let Ok(id) = self.store.add_inbox(bot_id, now_ms(), &raw) {
                    item.db_id = Some(id);
                }
            }
        }
        self.bots.lock().unwrap().entry(bot_id.into()).or_default().inbox.push(item);
        let me = self.arc();
        let id = bot_id.to_string();
        self.rt.spawn(async move { me.deliver(&id).await });
    }

    fn build_bot_sync_prefix(
        &self,
        row: &crate::store::BotRow,
        notes_due: bool,
        memories_due: bool,
        sops_due: bool,
        sops_updates: &[String],
    ) -> String {
        let mut out = String::new();
        if notes_due && !row.notes.trim().is_empty() {
            out.push_str(&format!("<notes>\nYour notes from before:\n{}\n</notes>\n\n", row.notes.trim()));
        }
        if memories_due {
            let mems = self.store.memories(&row.config.id, None).unwrap_or_default();
            let body = prompt::format_memories_for_bot(&row.config, &mems);
            if !body.is_empty() {
                out.push_str(&format!("<memories>\n{body}\n</memories>\n\n"));
            }
        }
        if sops_due {
            let body = prompt::format_sops_for_bot(&row.config.sops);
            if !body.is_empty() {
                out.push_str(&format!("<sops>\n{body}\n</sops>\n\n"));
            }
        } else {
            for u in sops_updates {
                out.push_str(u);
                out.push_str("\n\n");
            }
        }
        out.trim_end().to_string()
    }

    fn bypass_bot_sync(tool: &str, text: &str) -> bool {
        let trimmed = text.trim_start();
        if tool.eq_ignore_ascii_case("codex") {
            matches!(
                trimmed.split_whitespace().next(),
                Some("/compact" | "/review" | "/init")
            )
        } else {
            trimmed.starts_with('/')
        }
    }

    /// Direct owner message typed in a Bot session: attach any pending `<notes>` / `<memories>` / `<sops>` /
    /// `<sops-updated>` sync blocks (without draining waking external events) so direct chat stays in sync too.
    pub(super) async fn send_owner_message(
        &self,
        bot_id: &str,
        sid: &str,
        text: String,
        images: Value,
        read_sessions: Value,
        queue: bool,
    ) -> Result<()> {
        let row = self.store.bot(bot_id)?;
        let s = row
            .session
            .as_ref()
            .filter(|sr| sr.session_id == sid)
            .cloned()
            .ok_or_else(|| {
                AppError::coded(
                    error_codes::NOT_FOUND,
                    "bots.sessionNotFound",
                    "Bot session not found or does not match",
                )
            })?;
        let slash = Self::bypass_bot_sync(&row.config.bot.tool, &text);
        if slash || !row.config.enabled {
            let mut msg = json!({"sessionId": sid, "text": text, "queue": queue});
            if !images.is_null() {
                msg["images"] = images;
            }
            if !read_sessions.is_null() {
                msg["readSessions"] = read_sessions;
            }
            return self.rpc(&s.host, "session.send", msg).await.map(|_| ());
        }
        let (need_sops, cleared_sops) = self.sops_sync_needed(bot_id, sid, &row.config.sops);
        let (notes_due, memories_due, rt_sops_due, sops_due, sops_updates) = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            let notes_due = std::mem::take(&mut rt.notes_due);
            let memories_due = std::mem::take(&mut rt.memories_due);
            let rt_sops_due = std::mem::take(&mut rt.sops_due);
            let mut extracted = Vec::new();
            let mut kept = Vec::new();
            for item in std::mem::take(&mut rt.inbox) {
                if !item.wake && item.text.starts_with("<sops-updated") {
                    extracted.push(item);
                } else {
                    kept.push(item);
                }
            }
            rt.inbox = kept;
            let sops_due = rt_sops_due || (need_sops && extracted.is_empty());
            if cleared_sops && !sops_due && extracted.is_empty() {
                extracted.push(Inbox::note(
                    "<sops-updated summary=\"cleared\">\nAll previously configured SOPs have been removed. No SOPs remain configured.\n</sops-updated>".into(),
                    false,
                    TurnTrust::Owner,
                ));
            }
            (notes_due, memories_due, rt_sops_due, sops_due, extracted)
        };
        let update_texts: Vec<String> = sops_updates.iter().map(|i| i.text.clone()).collect();
        let prefix = self.build_bot_sync_prefix(&row, notes_due, memories_due, sops_due, &update_texts);
        let synced_sops = sops_due || !sops_updates.is_empty();
        let mut msg = if prefix.is_empty() {
            json!({"sessionId": sid, "text": text, "queue": queue})
        } else {
            json!({
                "sessionId": sid,
                "text": format!("{prefix}\n\n{text}"),
                "queue": queue,
                "origin": "bot-owner",
            })
        };
        if !images.is_null() {
            msg["images"] = images;
        }
        if !read_sessions.is_null() {
            msg["readSessions"] = read_sessions;
        }
        match self.rpc(&s.host, "session.send", msg).await {
            Ok(_) => {
                let ids: Vec<i64> = sops_updates.iter().filter_map(|i| i.db_id).collect();
                if !ids.is_empty() {
                    let _ = self.store.delete_inbox(&ids);
                }
                if synced_sops {
                    self.mark_sops_synced(bot_id, sid, &row.config.sops);
                }
                Ok(())
            }
            Err(e) => {
                let mut bots = self.bots.lock().unwrap();
                let rt = bots.entry(bot_id.into()).or_default();
                rt.notes_due |= notes_due;
                rt.memories_due |= memories_due;
                rt.sops_due |= rt_sops_due;
                let mut back = sops_updates;
                back.append(&mut rt.inbox);
                rt.inbox = back;
                Err(e)
            }
        }
    }

    /// Send what is waiting to an idle Bot session, merged into one message. Items of a higher `TurnTrust` are sent
    /// ahead of lower-trust external events so an owner review or task report isn't downgraded by coinciding chatter.
    pub(super) async fn deliver(&self, bot_id: &str) {
        let Ok(row) = self.store.bot(bot_id) else { return };
        if !row.config.enabled {
            return;
        }
        let Some(s) = row.session.clone() else {
            if self.bots.lock().unwrap().get(bot_id).is_some_and(|r| r.inbox.iter().any(|i| i.wake) && !r.starting) {
                self.spawn_ensure(bot_id);
            }
            return;
        };
        let (need_sops, cleared_sops) = self.sops_sync_needed(bot_id, &s.session_id, &row.config.sops);
        let (items, notes_due, memories_due, rt_sops_due, sops_due, had_sops_update, extra_updates, batch_trust) = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            let idle = matches!(rt.status.as_deref(), Some("idle" | "exited") | None);
            let Some(best_trust) = rt.inbox.iter().filter(|i| i.wake).map(|i| i.trust).max() else {
                return;
            };
            if !idle || rt.starting || rt.sending || rt.compacting {
                return;
            }
            rt.sending = true;
            // Deliver items at or above the highest waking trust level first; lower-trust items wait for the next idle turn
            let mut send_now = Vec::new();
            let mut keep = Vec::new();
            for item in std::mem::take(&mut rt.inbox) {
                if item.trust >= best_trust {
                    send_now.push(item);
                } else {
                    keep.push(item);
                }
            }
            rt.inbox = keep;
            let trust = batch_trust_of(&send_now);
            rt.turn_trust = trust;
            let notes_due = std::mem::take(&mut rt.notes_due);
            let memories_due = std::mem::take(&mut rt.memories_due);
            let rt_sops_due = std::mem::take(&mut rt.sops_due);
            let has_sops_update = send_now.iter().any(|i| i.text.starts_with("<sops-updated"));
            let sops_due = rt_sops_due || (need_sops && !has_sops_update);
            let mut extra_updates = Vec::new();
            if cleared_sops && !sops_due && !has_sops_update {
                extra_updates.push(
                    "<sops-updated summary=\"cleared\">\nAll previously configured SOPs have been removed. No SOPs remain configured.\n</sops-updated>".to_string(),
                );
            }
            (send_now, notes_due, memories_due, rt_sops_due, sops_due, has_sops_update, extra_updates, trust)
        };
        let mut text = self.build_bot_sync_prefix(&row, notes_due, memories_due, sops_due, &extra_updates);
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        let mut body_items = Vec::new();
        for i in &items {
            if sops_due && !i.wake && i.text.starts_with("<sops-updated") {
                continue;
            }
            body_items.push(i);
            text.push_str(&i.text);
            text.push_str("\n\n");
        }
        // Only the owner's own words (a new Bot's role) show as theirs; anything the engine adds is a system note
        let theirs = text.is_empty() || body_items.iter().all(|i| i.owner && !i.text.starts_with('<'));
        let theirs = theirs
            && !text.starts_with("<notes>")
            && !text.starts_with("<memories>")
            && !text.starts_with("<sops>")
            && !text.starts_with("<sops-updated");
        let mut msg = json!({"sessionId": s.session_id, "text": text.trim_end()});
        if !theirs {
            msg["origin"] = json!(ENGINE_ORIGIN);
        }
        let r = self.rpc(&s.host, "session.send", msg).await;
        let (delivered_ids, run_ids, drop_session, send_ok) = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            rt.sending = false;
            match r {
                Ok(_) => {
                    rt.status = Some("running".into());
                    rt.error = None;
                    rt.turn_trust = batch_trust;
                    rt.turn_events = items.iter().flat_map(|i| i.events.iter().cloned()).collect();
                    rt.turn_runs = items.iter().filter_map(|i| i.run.clone()).collect();
                    rt.turn_workspaces = items.iter().flat_map(|i| i.workspaces.iter().cloned()).collect();
                    rt.turn_reviewing = items.iter().flat_map(|i| i.reviewing.iter().cloned()).collect();
                    let ids: Vec<i64> = items.iter().filter_map(|i| i.db_id).collect();
                    let runs = rt.turn_runs.clone();
                    (ids, runs, false, true)
                }
                Err(e) => {
                    // Put it back in front with db_id intact; the tick or next status change retries
                    let mut back = items;
                    back.append(&mut rt.inbox);
                    rt.inbox = back;
                    rt.notes_due |= notes_due;
                    rt.memories_due |= memories_due;
                    rt.sops_due |= rt_sops_due;
                    rt.turn_trust = TurnTrust::Owner;
                    if is_session_not_found(&e) {
                        (vec![], vec![], true, false)
                    } else {
                        rt.error = Some(format!("{e:#}"));
                        (vec![], vec![], false, false)
                    }
                }
            }
        };
        if !delivered_ids.is_empty() {
            let _ = self.store.delete_inbox(&delivered_ids);
        }
        if send_ok && (sops_due || had_sops_update || !extra_updates.is_empty()) {
            self.mark_sops_synced(bot_id, &s.session_id, &row.config.sops);
        }
        for id in &run_ids {
            if let Ok(mut r) = self.store.run(id) {
                r.state = "running".into();
                let _ = self.store.save_run(&r);
            }
        }
        if drop_session {
            let _ = self.store.set_bot_session(bot_id, None);
        }
    }

    // ---------- host notifications ----------

    pub fn observe(&self, host: &str, method: &str, params: &Value) {
        let instances: Vec<_> = self.instances.lock().unwrap().values().cloned().collect();
        for inst in instances {
            inst.on_host_event(host, method, params);
        }
        match method {
            "session.updated" => {
                let link = &params["bot"];
                if link["clientId"].as_str() != Some(self.client_id()) {
                    return;
                }
                let bot_id = link["botId"].as_str().unwrap_or("").to_string();
                match link["role"].as_str() {
                    Some("bot") => self.bot_updated(&bot_id, params),
                    Some("task") => {
                        if let Some(t) = link["taskId"].as_str() {
                            self.task_updated(t, params);
                        }
                    }
                    _ => {}
                }
            }
            "session.removed" => {
                let sid = params["sessionId"].as_str().unwrap_or("");
                for b in self.store.bots().unwrap_or_default() {
                    if b.session.as_ref().is_some_and(|s| s.host == host && s.session_id == sid) {
                        let _ = self.store.set_bot_session(&b.config.id, None);
                        self.bots.lock().unwrap().entry(b.config.id.clone()).or_default().status = None;
                        self.changed();
                    }
                }
                for t in self.store.active_tasks().unwrap_or_default() {
                    if t.host == host && t.session_id.as_deref() == Some(sid) {
                        let updated = self.store.update_task(&t.id, |fresh| {
                            if fresh.session_id.as_deref() != Some(sid) || !fresh.state.is_active() {
                                return Ok(None);
                            }
                            fresh.state = TaskState::Stopped;
                            fresh.hold = true;
                            fresh.ended_at = Some(now_ms());
                            Ok(Some(()))
                        });
                        if matches!(updated, Ok(Some(()))) {
                            self.changed();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn bot_updated(&self, bot_id: &str, info: &Value) {
        let status = info["status"].as_str().unwrap_or("").to_string();
        let compact_at = self.store.bot(bot_id).map(|b| b.config.compact_at).unwrap_or(70) as f64;
        let mut ended_runs = vec![];
        let mut ended_reviewing = vec![];
        let mut compacted_to_idle = false;
        let compact = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            let was_compacting = rt.compacting;
            rt.status = Some(status.clone());
            rt.context = info["contextPercent"].as_f64();
            let idle = status == "idle";
            if idle && !rt.sending {
                rt.turn_events.clear();
                rt.turn_trust = TurnTrust::Owner;
                rt.turn_workspaces.clear();
                ended_runs = std::mem::take(&mut rt.turn_runs);
                ended_reviewing = std::mem::take(&mut rt.turn_reviewing);
            }
            if was_compacting && idle {
                // The compaction turn ended: notes, memories and L0 SOPs go with the next message
                rt.compacting = false;
                rt.notes_due = true;
                rt.memories_due = true;
                rt.sops_due = true;
                compacted_to_idle = true;
            }
            let over = rt.context.is_some_and(|c| c >= compact_at);
            if idle && over && !rt.compacting {
                rt.compacting = true;
                true
            } else {
                false
            }
        };
        if compacted_to_idle {
            self.clear_sops_synced(bot_id);
        }
        // The turn ended without routine_done: the run counts as done
        for id in ended_runs {
            if let Ok(mut r) = self.store.run(&id) {
                if r.state == "running" {
                    r.state = "done".into();
                    r.ended_at = Some(now_ms());
                    let _ = self.store.save_run(&r);
                }
            }
        }
        self.count_tokens(bot_id, info);
        self.changed();
        let me = self.arc();
        let id = bot_id.to_string();
        let session = self.store.bot(bot_id).ok().and_then(|b| b.session);
        tokio::spawn(async move {
            // Fallback: if the Bot finished its turn without rejecting, closing or calling accept_ready on a
            // reviewing task, promote it to ready automatically so it can never get stuck
            for tid in ended_reviewing {
                let _ = me.promote_reviewing_to_ready(&tid, true, None).await;
            }
            if compact {
                if let Some(s) = session {
                    if me.rpc(&s.host, "session.compact", json!({"sessionId": s.session_id})).await.is_err() {
                        me.bots.lock().unwrap().entry(id.clone()).or_default().compacting = false;
                    }
                }
                return;
            }
            me.deliver(&id).await;
        });
    }

    fn task_updated(&self, task_id: &str, info: &Value) {
        let Ok(t) = self.store.task(task_id) else { return };
        self.count_tokens(&t.bot_id, info);
        // Ignore updates from superseded prior-phase sessions after an in-place upgrade
        let sid = info["id"].as_str().unwrap_or("");
        if !sid.is_empty() && t.session_id.as_deref() != Some(sid) {
            return;
        }
        let pending = &info["pending"];
        let pending_is_null = pending.is_null();
        let updated = self
            .store
            .update_task(task_id, |fresh| {
                if !sid.is_empty() && fresh.session_id.as_deref() != Some(sid) {
                    return Ok(None);
                }
                if fresh.state == TaskState::Working && !pending_is_null {
                    fresh.state = TaskState::NeedsYou;
                    Ok(Some((true, fresh.clone())))
                } else if fresh.state == TaskState::NeedsYou
                    && pending_is_null
                    && fresh.last_report.as_ref().map_or(true, |r| r["state"] != "blocked")
                {
                    fresh.state = TaskState::Working;
                    Ok(Some((false, fresh.clone())))
                } else {
                    Ok(None)
                }
            })
            .ok()
            .flatten();
        let t = if let Some((became_needs_you, fresh)) = updated {
            if became_needs_you {
                let title = pending["title"].as_str().unwrap_or("").to_string();
                let text = if pending["question"] == true {
                    format!("Task \"{}\" has a question: {title}", fresh.title)
                } else {
                    format!("Task \"{}\" is waiting for approval: {title}", fresh.title)
                };
                self.attention(&fresh.bot_id, Some(&fresh.id), &text, "normal");
            } else {
                let _ = self.store.resolve_attention(None, Some(&fresh.id), now_ms());
            }
            self.changed();
            fresh
        } else {
            t
        };
        // A turn ends once nothing runs for the session any more: Claude's background shells and subagents wake it
        // again when they finish, and queued messages start the next turn
        let status = info["status"].as_str().unwrap_or("");
        let has = |k: &str| info[k].as_array().is_some_and(|a| !a.is_empty());
        let busy = !matches!(status, "idle" | "exited" | "error") || has("backgroundTasks") || has("queued");
        let was = self.task_busy.lock().unwrap().insert(t.id.clone(), busy);
        if was == Some(true) && !busy && t.state == TaskState::Working && !t.manual && !t.hold {
            let me = self.arc();
            let (id, error) = (t.id.clone(), status == "error");
            tokio::spawn(async move {
                if let Err(e) = me.turn_ended(&id, error).await {
                    eprintln!("turn end of {id}: {e:#}");
                }
            });
        }
    }

    /// A task's turn ended while it was still working, so without a ready / blocked / failed / dropped report: the
    /// Bot gets its last words as a `waiting` report instead of finding out at the timeout
    async fn turn_ended(&self, task_id: &str, error: bool) -> Result<()> {
        let t = self.store.task(task_id)?;
        let sid = t.session_id.clone().unwrap_or_default();
        let r = self.rpc(&t.host, "session.history", json!({"sessionId": sid, "limit": 200})).await?;
        let text = final_text(r["events"].as_array().map(Vec::as_slice).unwrap_or_default());
        // A report may have come in meanwhile
        let Some(t) = self.store.update_task(task_id, |fresh| {
            if fresh.session_id.as_deref() != Some(sid.as_str())
                || fresh.state != TaskState::Working
                || fresh.manual
                || fresh.hold
            {
                return Ok(None);
            }
            fresh.last_report = Some(json!({"state": "waiting", "summary": text, "auto": true, "at": now_ms()}));
            Ok(Some(fresh.clone()))
        })? else {
            return Ok(());
        };
        let ended = if error { "ended with an error" } else { "ended" };
        let body = if text.is_empty() {
            format!("The task's turn {ended} without a report and without a final message. Ask it for a status report with send_task, or stop it.")
        } else {
            format!("The task's turn {ended} without a report. Its last message:\n{}", clip(&text))
        };
        self.push(&t.bot_id, format!("<report task=\"{}\" title=\"{}\" state=\"waiting\" auto=\"true\">\n{body}\n</report>", t.id, attr(&t.title)), true);
        self.changed();
        Ok(())
    }

    pub fn host_status(&self, host: &str, status: &Value) {
        if status["status"] != "connected" {
            return;
        }
        let me = self.arc();
        let host = host.to_string();
        tokio::spawn(async move {
            me.prune_deleted_bot_sessions(&host).await;
            for b in me.store.bots().unwrap_or_default() {
                if b.config.enabled && b.config.bot.host == host {
                    let needs = b.session.is_none() || me.bots.lock().unwrap().get(&b.config.id).map_or(true, |r| r.status.is_none());
                    if needs {
                        let _ = me.ensure_session(&b.config.id).await;
                    } else {
                        me.deliver(&b.config.id).await;
                    }
                }
            }
            for t in me.store.active_tasks().unwrap_or_default() {
                if t.host == host && t.session_id.is_some() {
                    let _ = me.ensure_task_client_mcp(&t).await;
                    me.catch_up(&t.id).await;
                }
            }
            me.start_queued_for_host("", &host).await;
        });
    }

    /// Replay `yi_task` calls a task made while this app was offline: their results carry `OFFLINE_MARK`
    async fn catch_up(&self, task_id: &str) {
        if !self.catching_up.lock().unwrap().insert(task_id.into()) {
            return;
        }
        let r = self.catch_up_inner(task_id).await;
        self.catching_up.lock().unwrap().remove(task_id);
        if let Err(e) = r {
            eprintln!("catch up {task_id}: {e:#}");
        }
    }

    pub(super) async fn catch_up_inner(&self, task_id: &str) -> Result<()> {
        const PAGE_SIZE: usize = 500;
        const MAX_PAGES: usize = 20;
        const BOUNDARY_PAGES: usize = 2;

        let t = self.store.task(task_id)?;
        let Some(sid) = t.session_id.clone() else { return Ok(()) };
        let seen_seq = t.seen_seq;
        let mut pages: Vec<Vec<Value>> = vec![];
        let mut before_seq: Option<i64> = None;
        let mut need_call_ids: HashSet<String> = HashSet::new();
        let mut resolved_call_ids: HashSet<String> = HashSet::new();
        let mut past_seen = false;
        let mut boundary_used = 0usize;

        for _ in 0..(MAX_PAGES + BOUNDARY_PAGES) {
            let mut req = json!({"sessionId": sid, "limit": PAGE_SIZE});
            if let Some(b) = before_seq {
                req["beforeSeq"] = json!(b);
            }
            let r = self.rpc(&t.host, "session.history", req).await?;
            let batch = r["events"].as_array().cloned().unwrap_or_default();
            let has_more = r["hasMore"].as_bool().unwrap_or(false);
            if batch.is_empty() {
                break;
            }
            let oldest = batch
                .iter()
                .filter_map(|e| e["seq"].as_i64())
                .filter(|&s| s > 0)
                .min()
                .unwrap_or(0);
            for e in &batch {
                let seq = e["seq"].as_i64().unwrap_or(0);
                match e["kind"].as_str() {
                    Some("tool_call") => {
                        if let Some(cid) = e["id"].as_str().filter(|s| !s.is_empty()) {
                            resolved_call_ids.insert(cid.to_string());
                        }
                    }
                    Some("tool_result") if seq > seen_seq && e["output"].as_str().unwrap_or("").contains(OFFLINE_MARK) => {
                        if let Some(cid) = e["id"].as_str().filter(|s| !s.is_empty()) {
                            need_call_ids.insert(cid.to_string());
                        }
                    }
                    _ => {}
                }
            }
            pages.push(batch);
            let unresolved = need_call_ids.difference(&resolved_call_ids).next().is_some();
            if oldest <= seen_seq {
                past_seen = true;
            }
            if !has_more || oldest <= 1 {
                break;
            }
            if past_seen || pages.len() >= MAX_PAGES {
                if !unresolved || boundary_used >= BOUNDARY_PAGES {
                    break;
                }
                boundary_used += 1;
            }
            before_seq = Some(oldest);
        }

        let mut merged: Vec<Value> = vec![];
        let mut seen_seqs: HashSet<i64> = HashSet::new();
        for page in pages.into_iter().rev() {
            for e in page {
                let seq = e["seq"].as_i64().unwrap_or(0);
                if seq > 0 && !seen_seqs.insert(seq) {
                    continue;
                }
                merged.push(e);
            }
        }
        merged.sort_by_key(|e| e["seq"].as_i64().unwrap_or(0));

        let save_cursor = |cursor: i64| -> Result<()> {
            if cursor <= seen_seq {
                return Ok(());
            }
            self.store.update_task(task_id, |cur| {
                if cur.session_id.as_deref() == Some(sid.as_str()) && cur.seen_seq < cursor {
                    cur.seen_seq = cursor;
                    return Ok(Some(()));
                }
                Ok(None)
            })?;
            Ok(())
        };

        let mut calls: HashMap<String, (String, Value)> = HashMap::new();
        let mut cursor = seen_seq;
        for e in &merged {
            let seq = e["seq"].as_i64().unwrap_or(0);
            match e["kind"].as_str() {
                Some("tool_call") => {
                    calls.insert(e["id"].as_str().unwrap_or("").into(), (e["name"].as_str().unwrap_or("").into(), e["input"].clone()));
                    cursor = cursor.max(seq);
                }
                Some("tool_result") if seq > seen_seq => {
                    if !e["output"].as_str().unwrap_or("").contains(OFFLINE_MARK) {
                        cursor = cursor.max(seq);
                        continue;
                    }
                    let Some((name, input)) = calls.get(e["id"].as_str().unwrap_or("")).cloned() else {
                        cursor = cursor.max(seq);
                        continue;
                    };
                    if let Some((TASK_SERVER, tool)) = tools::parse_call_name(&name) {
                        let cur = self.store.task(task_id)?;
                        if cur.session_id.as_deref() != Some(sid.as_str()) {
                            return Ok(());
                        }
                        if let Err(err) = self.task_tool(task_id, tool, input).await {
                            let _ = save_cursor(cursor);
                            return Err(err);
                        }
                        cursor = cursor.max(seq);
                        save_cursor(cursor)?;
                    } else {
                        cursor = cursor.max(seq);
                    }
                }
                _ => cursor = cursor.max(seq),
            }
        }
        save_cursor(cursor)?;
        Ok(())
    }

    // ---------- events ----------

    pub(super) fn ingest_sync(&self, instance_id: &str, ev: TriggerEvent) -> (Vec<(String, String, String)>, Vec<String>, bool) {
        let connector = self.store.instances().unwrap_or_default().into_iter().find(|i| i.id == instance_id).map(|i| i.connector_id);
        let system_source = matches!(connector.as_deref(), Some(builtin::CRON | builtin::SESSION_EVENTS));
        let mut follow_ups = vec![];
        let mut to_deliver = vec![];
        let mut any_changed = false;
        for b in self.store.bots().unwrap_or_default() {
            let c = &b.config;
            if !c.enabled || !c.triggers.iter().any(|t| t == instance_id) {
                continue;
            }
            let mut row = EventRow {
                id: short_id("ev"),
                instance_id: instance_id.into(),
                bot_id: c.id.clone(),
                key: ev.key.clone(),
                thread: ev.thread.clone(),
                sender: ev.sender.id.clone(),
                sender_name: ev.sender.name.clone().unwrap_or_default(),
                sender_bot: ev.sender.bot,
                addressed: ev.addressed,
                text: ev.text.clone(),
                url: ev.url.clone(),
                meta: ev.meta.clone(),
                at: if ev.at > 0 { ev.at } else { now_ms() },
                disposition: EventDisposition::Queued,
                task_id: None,
                note: String::new(),
            };
            // A follow-up in a conversation a task is working on goes to that task
            let owner = self
                .store
                .active_tasks()
                .unwrap_or_default()
                .into_iter()
                .find(|t| t.bot_id == c.id && t.threads.contains(&ev.thread));
            let explicit = ev.addressed && !ev.sender.bot && (system_source || c.allowed(instance_id, &ev.sender.id)); // same rule as Engine::explicit
            if let Some(t) = owner {
                row.disposition = EventDisposition::Attached;
                row.task_id = Some(t.id.clone());
                let mut item = Inbox::note(
                    format!("<follow-up event=\"{}\" task=\"{}\">went to the task working on this conversation</follow-up>", row.id, t.id),
                    false,
                    TurnTrust::External,
                );
                let raw = serde_json::to_string(&item).ok();
                let Ok((true, db_id)) = self.store.add_event_with_inbox(&row, raw.as_deref(), now_ms()) else {
                    continue;
                };
                item.db_id = db_id;
                self.bots.lock().unwrap().entry(c.id.clone()).or_default().inbox.push(item);
                any_changed = true;
                if !t.manual {
                    if let Some(sid) = t.session_id.filter(|s| !s.is_empty()) {
                        follow_ups.push((t.host, sid, follow_up(&row)));
                    }
                }
                continue;
            }
            // Bot accounts never start work by themselves
            let filtered = if c.accept == Accept::Off {
                Some("accept off")
            } else if ev.sender.bot {
                Some("bot sender")
            } else if c.ambient == Ambient::Record && !system_source && !ev.addressed && !c.allowed(instance_id, &ev.sender.id) {
                // Chatter nobody addressed to the Bot doesn't wake it; it stays readable through read_thread
                Some("ambient: not addressed, sender not allowed")
            } else {
                None
            };
            if let Some(why) = filtered {
                row.disposition = EventDisposition::Filtered;
                row.note = why.into();
            } else if !system_source && !in_active_hours(c) {
                // Waits for the hours to start (tick releases it); the owner's own sources never wait
                row.disposition = EventDisposition::Held;
                row.note = "outside active hours".into();
            }
            if row.disposition != EventDisposition::Queued {
                if self.store.add_event(&row).unwrap_or(false) {
                    any_changed = true;
                }
                continue;
            }
            let mut item = Inbox {
                text: card(&row, explicit, &self.instance_label(instance_id)),
                events: vec![row.id.clone()],
                wake: true,
                owner: false,
                trust: TurnTrust::External,
                workspaces: vec![],
                reviewing: vec![],
                run: None,
                db_id: None,
            };
            let raw = serde_json::to_string(&item).ok();
            let Ok((inserted, db_id)) = self.store.add_event_with_inbox(&row, raw.as_deref(), now_ms()) else {
                continue;
            };
            if !inserted {
                continue;
            }
            item.db_id = db_id;
            self.bots.lock().unwrap().entry(c.id.clone()).or_default().inbox.push(item);
            to_deliver.push(c.id.clone());
            any_changed = true;
        }
        (follow_ups, to_deliver, any_changed)
    }

    pub(super) async fn finish_ingest(&self, follow_ups: Vec<(String, String, String)>, to_deliver: Vec<String>, any_changed: bool) {
        for (host, sid, text) in follow_ups {
            let _ = self
                .rpc(&host, "session.send", json!({"sessionId": sid, "text": text, "queue": true, "origin": ENGINE_ORIGIN}))
                .await;
        }
        for bot_id in to_deliver {
            self.deliver(&bot_id).await;
        }
        if any_changed {
            self.changed();
        }
    }

    pub async fn ingest(&self, instance_id: &str, ev: TriggerEvent) {
        let (follow_ups, to_deliver, any_changed) = self.ingest_sync(instance_id, ev);
        self.finish_ingest(follow_ups, to_deliver, any_changed).await;
    }

    /// Whether an event is an explicit request: addressed to the Bot by a person who is on the allow list, or from a
    /// built-in source (the owner's own schedule, the owner's sessions)
    pub(super) fn explicit(&self, c: &BotConfig, e: &EventRow) -> bool {
        let connector = self.store.instances().unwrap_or_default().into_iter().find(|i| i.id == e.instance_id).map(|i| i.connector_id);
        let system_source = matches!(connector.as_deref(), Some(builtin::CRON | builtin::SESSION_EVENTS));
        e.addressed && !e.sender_bot && (system_source || c.allowed(&e.instance_id, &e.sender))
    }

    pub(super) fn instance_label(&self, id: &str) -> String {
        self.store
            .instances()
            .unwrap_or_default()
            .into_iter()
            .find(|i| i.id == id)
            .map(|i| format!("{} ({})", i.id, i.connector_id))
            .unwrap_or_else(|| id.to_string())
    }

    // ---------- attention ----------

    pub(super) fn attention(&self, bot_id: &str, task_id: Option<&str>, text: &str, urgency: &str) {
        let a = Attention {
            id: short_id("at"),
            bot_id: bot_id.into(),
            task_id: task_id.map(str::to_string),
            text: truncate(text, 500),
            urgency: urgency.into(),
            at: now_ms(),
        };
        let _ = self.store.add_attention(&a);
        self.notify_owner(bot_id, &a.id, &a.text);
        if let Ok(h) = self.hub() {
            h.emit_event(json!({"type": "bots.attention", "botId": bot_id, "taskId": task_id, "text": a.text}));
        }
        self.changed();
    }

    /// Send a line to the Bot's notify channels; `key` makes retries idempotent
    pub(super) fn notify_owner(&self, bot_id: &str, key: &str, text: &str) {
        let Ok(b) = self.store.bot(bot_id) else { return };
        for target in &b.config.notify {
            let o = OutboxRow {
                key: format!("notify:{key}:{target}"),
                instance_id: target.clone(),
                kind: "notify".into(),
                bot_id: Some(bot_id.into()),
                text: format!("{}\n{text}", b.config.name),
                ..Default::default()
            };
            let me = self.arc();
            tokio::spawn(async move {
                me.send_out(o).await;
            });
        }
    }

    // ---------- cost ----------

    /// Count what a Bot or task session used since it was last seen toward the Bot's day, and remind the owner once
    /// a day when it passes `budget.tokensPerDay`. Kept in plugin_kv under `bot:<id>`
    fn count_tokens(&self, bot_id: &str, info: &Value) {
        let sid = info["id"].as_str().unwrap_or("");
        if sid.is_empty() || info["usage"].is_null() {
            return;
        }
        let total = session_tokens(&info["usage"]);
        let ns = format!("bot:{bot_id}");
        let key = format!("seen:{sid}");
        let seen = self.store.kv_get(&ns, &key).ok().flatten().and_then(|v| v.parse::<u64>().ok());
        if seen == Some(total) {
            return;
        }
        let delta = match seen {
            Some(s) if total >= s => total - s,
            // Usage was reset (/clear)
            Some(_) => total,
            None if info["createdAt"].as_i64().unwrap_or(0) >= local_midnight(0) => total,
            // An older session seen for the first time: count from here
            None => 0,
        };
        let _ = self.store.kv_set(&ns, &key, Some(&total.to_string()));
        if delta == 0 {
            return;
        }
        let day = local_day(now_ms());
        let sum = self.tokens_on(bot_id, &day) + delta;
        let _ = self.store.kv_set(&ns, &format!("tokens:{day}"), Some(&sum.to_string()));
        let Ok(b) = self.store.bot(bot_id) else { return };
        let limit = b.config.budget.tokens_per_day;
        if limit > 0 && sum >= limit && self.store.kv_get(&ns, "reminded").ok().flatten().as_deref() != Some(day.as_str()) {
            let _ = self.store.kv_set(&ns, "reminded", Some(&day));
            self.attention(
                bot_id,
                None,
                &format!("Used {} tokens today, past the daily reminder of {}. Nothing was paused.", fmt_tokens(sum), fmt_tokens(limit)),
                "low",
            );
        }
    }

    pub(super) fn tokens_on(&self, bot_id: &str, day: &str) -> u64 {
        self.store.kv_get(&format!("bot:{bot_id}"), &format!("tokens:{day}")).ok().flatten().and_then(|v| v.parse().ok()).unwrap_or(0)
    }
}
