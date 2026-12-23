use super::helpers::{
    attr, clip, event_card, final_text, fmt_tokens, follow_up, in_active_hours, is_session_not_found, local_day,
    local_midnight, now_ms, session_tokens, short_id, truncate,
};
use super::{Engine, Inbox, SendPhase, TurnTrust, ENGINE_ORIGIN};
use crate::builtin;
use crate::config::BotConfig;
use crate::prompt;
use crate::rules::{evaluate_rules, RuleAction, RuleInput};
use crate::store::{Attention, EventDisposition, EventRow, OutboxRow, TaskState};
use crate::ycp::protocol::{InboxEvent, InboxPushResult, OutboxPayload, OutboxTarget};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use yi_proto::{error_codes, AppError};

struct BotSyncPrefix {
    text: String,
    prev_soul_sha: Option<String>,
    applied_soul_sha: Option<String>,
    prev_mem_sha: Option<String>,
    applied_mem_sha: Option<String>,
    prev_conn_sha: Option<String>,
    applied_conn_sha: Option<String>,
    conn_changed: bool,
    conn_count: usize,
}

impl Engine {
    pub(super) fn push(&self, bot_id: &str, text: String, wake: bool) {
        self.push_item(bot_id, Inbox::note(text, wake, TurnTrust::External));
    }

    pub(super) fn push_trusted(&self, bot_id: &str, text: String, wake: bool, trust: TurnTrust) {
        self.push_item(bot_id, Inbox::note(text, wake, trust));
    }

    pub(super) fn push_with_events(
        &self,
        bot_id: &str,
        text: String,
        wake: bool,
        trust: TurnTrust,
        events: Vec<String>,
    ) {
        let mut item = Inbox::note(text, wake, trust);
        item.events = events;
        self.push_item(bot_id, item);
    }

    /// Return the sole unique event id when the Bot's active turn is handling exactly one external event.
    pub(super) fn single_turn_event_id(&self, bot_id: &str) -> Option<String> {
        let bots = self.bots.lock().unwrap();
        let rt = bots.get(bot_id)?;
        let mut sole: Option<&str> = None;
        for eid in &rt.turn_events {
            match sole {
                None => sole = Some(eid.as_str()),
                Some(prev) if prev == eid.as_str() => {}
                Some(_) => return None,
            }
        }
        sole.map(str::to_string)
    }

    /// Transition any still-`Queued` events referenced by `inter` to `to` when neither another
    /// `Pending` interaction nor a queued/starting wake turn in `rt.inbox` still references them.
    pub(super) fn close_interaction_events_if_unblocked(
        &self,
        inter: &crate::store::InteractionRow,
        to: EventDisposition,
        note: Option<&str>,
    ) -> bool {
        let eids = inter.referenced_event_ids();
        if eids.is_empty() {
            return false;
        }
        let Ok(still_pending) = self.store.pending_interaction_event_ids(Some(&inter.bot_id)) else {
            return false;
        };
        let queued_or_starting: HashSet<String> = {
            let bots = self.bots.lock().unwrap();
            let mut set = HashSet::new();
            if let Some(rt) = bots.get(&inter.bot_id) {
                for item in &rt.inbox {
                    set.extend(item.events.iter().cloned());
                }
                if rt.sending {
                    set.extend(rt.turn_events.iter().cloned());
                }
            }
            set
        };
        let mut any = false;
        for eid in eids {
            if still_pending.contains(&eid) || queued_or_starting.contains(&eid) {
                continue;
            }
            if self
                .store
                .transition_event_disposition(&inter.bot_id, &eid, EventDisposition::Queued, to, note)
                .unwrap_or(false)
            {
                any = true;
            }
        }
        any
    }

    pub(super) fn load_persisted_inbox(&self) {
        let Ok(bots) = self.store.bots() else { return };
        let valid_bots: HashSet<String> = bots.iter().map(|b| b.config.id.clone()).collect();
        let mut stale_ids = vec![];
        let mut inbox_events_by_bot: HashMap<String, HashSet<String>> = HashMap::new();
        // Fail closed if `load_inbox()` fails so queued undelivered events are never reconciled away.
        let Ok(inbox_rows) = self.store.load_inbox() else {
            return;
        };
        for (id, bot_id, data) in inbox_rows {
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
            inbox_events_by_bot
                .entry(bot_id.clone())
                .or_default()
                .extend(item.events.iter().cloned());
            item.db_id = Some(id);
            self.bots.lock().unwrap().entry(bot_id).or_default().inbox.push(item);
        }
        if !stale_ids.is_empty() {
            let _ = self.store.delete_inbox(&stale_ids);
        }
        // Heal orphan `queued` events per Bot that are neither waiting in `bot_inbox` nor gated by any
        // `pending` interaction (covers historical pre-fix rows and mid-turn daemon restarts).
        // Fail closed per Bot if pending interaction lookup fails so pending events are never clobbered.
        for b in &bots {
            let Ok(mut keep_ids) = self.store.pending_interaction_event_ids(Some(&b.config.id)) else {
                continue;
            };
            if let Some(in_inbox) = inbox_events_by_bot.get(&b.config.id) {
                keep_ids.extend(in_inbox.iter().cloned());
            }
            let target = if b.config.dry_run {
                EventDisposition::Observed
            } else {
                EventDisposition::Delivered
            };
            let _ = self
                .store
                .reconcile_orphan_queued_events(&b.config.id, &keep_ids, target);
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
        tokio::spawn(async move { me.deliver(&id).await });
    }

    fn build_bot_sync_prefix(
        &self,
        row: &crate::store::BotRow,
        sid: &str,
        notes_due: bool,
        memories_due: bool,
        sops_due: bool,
        sops_updates: &[String],
        update_baselines: bool,
    ) -> BotSyncPrefix {
        let mut out = String::new();
        let mut prev_soul_sha: Option<String> = None;
        let mut applied_soul_sha: Option<String> = None;
        let mut prev_mem_sha: Option<String> = None;
        let mut applied_mem_sha: Option<String> = None;
        if notes_due && !row.notes.trim().is_empty() {
            out.push_str(&format!("<notes>\nYour notes from before:\n{}\n</notes>\n\n", row.notes.trim()));
        }

        // Transparent Markdown SOUL.md + MEMORY.md live hot-reload via SHA-256 fingerprint (zero CLI restart).
        let legacy = self.store.memories(&row.config.id, None).unwrap_or_default();
        let loaded: Option<(String, String, bool, bool)> = if update_baselines {
            // Bot is idle: read disk and update baselines/SHAs atomically under `bot_memory_lock -> self.bots`.
            let lock = crate::memory_files::bot_memory_lock(&row.config.id);
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok((soul, mem_md)) =
                crate::memory_files::ensure_bot_files_unlocked(&self.backend.data_dir(), &row.config, &legacy)
            {
                let soul_sha = crate::memory_files::sha256_hex(&soul);
                let mem_sha = crate::memory_files::sha256_hex(&mem_md);
                let (sc, mc) = {
                    let mut bots = self.bots.lock().unwrap();
                    let rt = bots.entry(row.config.id.clone()).or_default();
                    prev_soul_sha = rt.soul_sha.clone();
                    prev_mem_sha = rt.memory_sha.clone();
                    let sc = rt.soul_sha.as_deref() != Some(soul_sha.as_str());
                    let mc = memories_due || rt.memory_sha.as_deref() != Some(mem_sha.as_str());
                    rt.soul_sha = Some(soul_sha.clone());
                    rt.memory_sha = Some(mem_sha.clone());
                    rt.soul_baseline = Some(soul.clone());
                    rt.memory_baseline = Some(mem_md.clone());
                    (sc, mc)
                };
                applied_soul_sha = Some(soul_sha);
                applied_mem_sha = Some(mem_sha);
                Some((soul, mem_md, sc, mc))
            } else {
                None
            }
        } else {
            // Active Bot turn in progress: NEVER read un-reconciled disk files (could inject tampered SOUL.md).
            // Sync only from already-trusted in-memory baselines (e.g. after owner UI edits).
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(row.config.id.clone()).or_default();
            if let (Some(soul), Some(mem_md)) = (rt.soul_baseline.clone(), rt.memory_baseline.clone()) {
                let soul_sha = crate::memory_files::sha256_hex(&soul);
                let mem_sha = crate::memory_files::sha256_hex(&mem_md);
                prev_soul_sha = rt.soul_sha.clone();
                prev_mem_sha = rt.memory_sha.clone();
                let sc = rt.soul_sha.as_deref() != Some(soul_sha.as_str());
                let mc = memories_due || rt.memory_sha.as_deref() != Some(mem_sha.as_str());
                rt.soul_sha = Some(soul_sha.clone());
                rt.memory_sha = Some(mem_sha.clone());
                applied_soul_sha = Some(soul_sha);
                applied_mem_sha = Some(mem_sha);
                Some((soul, mem_md, sc, mc))
            } else {
                None
            }
        };

        if let Some((soul, mem_md, soul_changed, mem_changed)) = loaded {
            if soul_changed && !soul.trim().is_empty() {
                out.push_str(&format!(
                    "<soul-updated>\n[YiConsole: your current SOUL.md (owner-owned identity & standing instructions; ranks below the owner's current request).]\n{}\n</soul-updated>\n\n",
                    soul.trim()
                ));
            }
            if mem_changed {
                let md_block = crate::memory_files::format_memory_file_for_prompt(&mem_md);
                let ws_only: Vec<_> = legacy.iter().filter(|m| !m.scope.is_empty()).cloned().collect();
                let ws_block = prompt::format_memories_for_bot(&row.config, &ws_only);
                if !md_block.is_empty() || !ws_block.is_empty() {
                    out.push_str("<memories>\n");
                    if !md_block.is_empty() {
                        out.push_str(&md_block);
                        out.push('\n');
                    }
                    if !ws_block.is_empty() {
                        out.push_str(&ws_block);
                        out.push('\n');
                    }
                    out.push_str("</memories>\n\n");
                }
            }
        } else if memories_due {
            let body = prompt::format_memories_for_bot(&row.config, &legacy);
            if !body.is_empty() {
                out.push_str(&format!("<memories>\n{body}\n</memories>\n\n"));
            }
        }

        // Live bound connectors & exposed `yi_mcp` servers hot-sync via SHA-256 fingerprint (zero CLI restart).
        // Uses persisted `bot_connectors_synced` across daemon restarts so unbinding the last connector
        // before the next turn still notifies the resumed session.
        let conn_summaries = self.connector_summaries(&row.config);
        let conn_count = conn_summaries.len();
        let conn_body = prompt::format_connectors_for_bot(&conn_summaries);
        let conn_sha = crate::memory_files::sha256_hex(&prompt::connectors_fingerprint_input(&conn_summaries));
        let persisted_conn_sha = self.connectors_prev_synced_digest(&row.config.id, sid);
        let (prev_conn_sha, effective_prev_conn_sha, conn_changed) = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(row.config.id.clone()).or_default();
            let in_mem = rt.connectors_sha.clone();
            let effective = in_mem.clone().or(persisted_conn_sha);
            let changed = effective.as_deref() != Some(conn_sha.as_str());
            rt.connectors_sha = Some(conn_sha.clone());
            (in_mem, effective, changed)
        };
        let applied_conn_sha = Some(conn_sha);
        if conn_changed {
            if effective_prev_conn_sha.is_none() {
                if !conn_body.is_empty() {
                    out.push_str(&format!("<connectors>\n{conn_body}\n</connectors>\n\n"));
                }
            } else if conn_body.is_empty() {
                out.push_str(
                    "<connectors-updated>\n[YiConsole: live bound connectors updated — no external or built-in connectors are currently bound to this Bot.]\n</connectors-updated>\n\n",
                );
            } else {
                out.push_str(&format!(
                    "<connectors-updated>\n{conn_body}\n</connectors-updated>\n\n"
                ));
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
        BotSyncPrefix {
            text: out.trim_end().to_string(),
            prev_soul_sha,
            applied_soul_sha,
            prev_mem_sha,
            applied_mem_sha,
            prev_conn_sha,
            applied_conn_sha,
            conn_changed,
            conn_count,
        }
    }

    pub(super) async fn send_owner_message(
        &self,
        bot_id: &str,
        sid: &str,
        text: String,
        images: Value,
        read_sessions: Value,
        queue: bool,
        delivery: Option<String>,
    ) -> Result<()> {
        let row = self.store.bot(bot_id)?;
        let Some(s) = row.session.as_ref().filter(|sr| sr.session_id == sid).cloned() else {
            return Err(AppError::coded(
                error_codes::NOT_FOUND,
                "bots.sessionNotFound",
                "Bot session not found or does not match",
            )
            .into());
        };
        // Detach any active external streaming card whenever the owner steers directly in the App.
        self.finalize_bot_stream(bot_id, "abort", Some("Owner replied in Yi Console"));
        let slash = self.backend.is_bot_slash_bypass(row.config.bot.tool.trim(), &text);
        if slash || !row.config.enabled {
            let resets_context = slash
                && matches!(
                    text.trim_start().split_whitespace().next(),
                    Some("/compact" | "/clear")
                );
            let mut msg = json!({"sessionId": s.session_id, "text": text, "queue": queue});
            if let Some(ref d) = delivery {
                msg["delivery"] = json!(d);
            }
            if !images.is_null() {
                msg["images"] = images;
            }
            if !read_sessions.is_null() {
                msg["readSessions"] = read_sessions;
            }
            let r = self.rpc("session.send", msg).await.map(|_| ());
            if r.is_ok() && resets_context {
                {
                    let mut bots = self.bots.lock().unwrap();
                    let rt = bots.entry(bot_id.into()).or_default();
                    rt.notes_due = true;
                    rt.memories_due = true;
                    rt.sops_due = true;
                    rt.soul_sha = None;
                    rt.memory_sha = None;
                    rt.connectors_sha = None;
                }
                self.clear_sops_synced(bot_id);
                self.clear_connectors_synced(bot_id);
            }
            return r;
        }
        let (need_sops, cleared_sops) = self.sops_sync_needed(bot_id, sid, &row.config.sops);
        let (notes_due, memories_due, rt_sops_due, sops_due, sops_updates, update_baselines) = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            // UI Composer sends `queue: true` on every submit, so judge idle strictly from live session state.
            let update_baselines =
                !rt.sending && matches!(rt.status.as_deref(), Some("idle" | "exited" | "error") | None);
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
                    "<sops-updated summary=\"cleared\">\nAll previously configured SOPs have been removed.\n</sops-updated>".into(),
                    false,
                    TurnTrust::Owner,
                ));
            }
            (notes_due, memories_due, rt_sops_due, sops_due, extracted, update_baselines)
        };
        let update_texts: Vec<String> = sops_updates.iter().map(|i| i.text.clone()).collect();
        let sync =
            self.build_bot_sync_prefix(&row, sid, notes_due, memories_due, sops_due, &update_texts, update_baselines);
        let synced_sops = sops_due || !sops_updates.is_empty();
        let mut msg = if sync.text.is_empty() {
            json!({"sessionId": sid, "text": text, "queue": queue})
        } else {
            json!({
                "sessionId": sid,
                "text": format!("{}\n\n{text}", sync.text),
                "queue": queue,
                "origin": "bot-owner",
            })
        };
        if let Some(ref d) = delivery {
            msg["delivery"] = json!(d);
        }
        if !images.is_null() {
            msg["images"] = images;
        }
        if !read_sessions.is_null() {
            msg["readSessions"] = read_sessions;
        }
        match self.rpc("session.send", msg).await {
            Ok(_) => {
                let ids: Vec<i64> = sops_updates.iter().filter_map(|i| i.db_id).collect();
                if !ids.is_empty() {
                    let _ = self.store.delete_inbox(&ids);
                }
                if synced_sops {
                    self.mark_sops_synced(bot_id, sid, &row.config.sops);
                }
                if sync.conn_changed {
                    if let Some(ref sha) = sync.applied_conn_sha {
                        self.mark_connectors_synced(bot_id, sid, sha, sync.conn_count);
                    }
                }
                Ok(())
            }
            Err(e) => {
                let mut bots = self.bots.lock().unwrap();
                let rt = bots.entry(bot_id.into()).or_default();
                rt.notes_due |= notes_due;
                rt.memories_due |= memories_due;
                rt.sops_due |= rt_sops_due;
                // Only roll back SHAs if no concurrent edit/reset invalidated them while awaiting RPC.
                if sync.applied_soul_sha.is_some() && rt.soul_sha == sync.applied_soul_sha {
                    rt.soul_sha = sync.prev_soul_sha;
                }
                if sync.applied_mem_sha.is_some() && rt.memory_sha == sync.applied_mem_sha {
                    rt.memory_sha = sync.prev_mem_sha;
                }
                if sync.applied_conn_sha.is_some() && rt.connectors_sha == sync.applied_conn_sha {
                    rt.connectors_sha = sync.prev_conn_sha;
                }
                let mut back = sops_updates;
                back.append(&mut rt.inbox);
                rt.inbox = back;
                Err(e)
            }
        }
    }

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
        let (
            items,
            notes_due,
            memories_due,
            rt_sops_due,
            sops_due,
            had_sops_update,
            extra_updates,
            batch_trust,
            turn_events_snapshot,
            turn_look_around,
            batch_rule_policy,
        ) = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            let idle = matches!(rt.status.as_deref(), Some("idle" | "exited" | "error") | None);
            let Some(best_trust) = rt.inbox.iter().filter(|i| i.wake).map(|i| i.trust).max() else {
                return;
            };
            if !idle || rt.starting || rt.sending || rt.compacting {
                return;
            }
            rt.sending = true;
            rt.send_phase = SendPhase::WaitingStart;
            let norm_modes = |modes: &[String]| -> Vec<String> {
                let mut m = modes.to_vec();
                m.sort();
                m.dedup();
                m
            };
            let first_waker = rt.inbox.iter().find(|i| i.wake && i.trust == best_trust);
            let target_policy = first_waker.and_then(|i| i.rule_policy);
            let target_modes = first_waker
                .map(|i| norm_modes(&i.allowed_task_modes))
                .unwrap_or_default();
            let target_look_around = first_waker.is_some_and(|i| i.look_around);

            let mut send_now = Vec::new();
            let mut keep = Vec::new();
            for item in std::mem::take(&mut rt.inbox) {
                // Strictly isolate hard read-only Look Around items so non-Look-Around notes
                // can never batch with them and silently disable the read-only sandbox.
                let compatible = if item.look_around != target_look_around {
                    false
                } else if item.trust > best_trust {
                    true
                } else if item.trust == best_trust {
                    item.rule_policy == target_policy && norm_modes(&item.allowed_task_modes) == target_modes
                } else {
                    false
                };
                if compatible {
                    send_now.push(item);
                } else {
                    keep.push(item);
                }
            }
            rt.inbox = keep;
            let trust = send_now.iter().map(|i| i.trust).min().unwrap_or(TurnTrust::Owner);
            // Compute strictest policy across items at `trust` (never let an Auto item elevate a non-Auto item)
            let same_trust: Vec<&Inbox> = send_now.iter().filter(|i| i.trust == trust).collect();
            let batch_rule_policy = if same_trust
                .iter()
                .any(|i| i.rule_policy == Some(crate::config::PolicyDecision::Deny))
            {
                Some(crate::config::PolicyDecision::Deny)
            } else if !same_trust.is_empty()
                && same_trust
                    .iter()
                    .all(|i| i.rule_policy == Some(crate::config::PolicyDecision::Auto))
            {
                Some(crate::config::PolicyDecision::Auto)
            } else if same_trust
                .iter()
                .any(|i| i.rule_policy == Some(crate::config::PolicyDecision::Confirm))
            {
                Some(crate::config::PolicyDecision::Confirm)
            } else {
                None
            };
            let mut batch_allowed_modes: Vec<String> = Vec::new();
            for i in &same_trust {
                if !i.allowed_task_modes.is_empty() {
                    if batch_allowed_modes.is_empty() {
                        batch_allowed_modes = i.allowed_task_modes.clone();
                    } else {
                        batch_allowed_modes.retain(|m| i.allowed_task_modes.iter().any(|x| x == m));
                    }
                }
            }
            // Populate turn security context BEFORE calling `session.send` so concurrent tool calls cannot race.
            rt.turn_trust = trust;
            rt.turn_events = {
                let mut seen = HashSet::new();
                send_now
                    .iter()
                    .flat_map(|i| i.events.iter().cloned())
                    .filter(|eid| seen.insert(eid.clone()))
                    .collect()
            };
            rt.turn_runs = send_now.iter().filter_map(|i| i.run.clone()).collect();
            rt.turn_workspaces = send_now.iter().flat_map(|i| i.workspaces.iter().cloned()).collect();
            rt.turn_reviewing = send_now.iter().flat_map(|i| i.reviewing.iter().cloned()).collect();
            rt.turn_rule_policy = batch_rule_policy;
            rt.turn_allowed_task_modes = batch_allowed_modes;
            rt.turn_look_around = send_now.iter().any(|i| i.look_around);

            let notes_due = std::mem::take(&mut rt.notes_due);
            let memories_due = std::mem::take(&mut rt.memories_due);
            let rt_sops_due = std::mem::take(&mut rt.sops_due);
            let has_sops_update = send_now.iter().any(|i| i.text.starts_with("<sops-updated"));
            let sops_due = rt_sops_due || (need_sops && !has_sops_update);
            let mut extra_updates = Vec::new();
            if cleared_sops && !sops_due && !has_sops_update {
                extra_updates.push(
                    "<sops-updated summary=\"cleared\">\nAll previously configured SOPs have been removed.\n</sops-updated>".to_string(),
                );
            }
            let turn_events_snapshot = rt.turn_events.clone();
            let turn_look_around = rt.turn_look_around;
            (
                send_now,
                notes_due,
                memories_due,
                rt_sops_due,
                sops_due,
                has_sops_update,
                extra_updates,
                trust,
                turn_events_snapshot,
                turn_look_around,
                batch_rule_policy,
            )
        };

        let sync =
            self.build_bot_sync_prefix(&row, &s.session_id, notes_due, memories_due, sops_due, &extra_updates, true);
        let mut text = sync.text;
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
        let theirs = text.is_empty() || body_items.iter().all(|i| i.owner && !i.text.starts_with('<'));
        let theirs = theirs
            && !text.starts_with("<notes>")
            && !text.starts_with("<soul-updated>")
            && !text.starts_with("<memories>")
            && !text.starts_with("<connectors>")
            && !text.starts_with("<connectors-updated>")
            && !text.starts_with("<sops>")
            && !text.starts_with("<sops-updated");
        let mut msg = json!({"sessionId": s.session_id, "text": text.trim_end()});
        if !theirs {
            msg["origin"] = json!(ENGINE_ORIGIN);
        }
        // Pre-register streaming / Typing state before `session.send` so fast early events never race;
        // rolled back immediately below if `session.send` returns `Err`.
        self.begin_turn_stream(
            &row,
            &s.session_id,
            &turn_events_snapshot,
            turn_look_around,
            batch_rule_policy,
        );
        let r = self.rpc("session.send", msg).await;
        if r.is_err() {
            self.rollback_turn_stream(bot_id);
        }
        struct FastTurnEnd {
            end_status: String,
            compact: bool,
            finished_events: Vec<String>,
            queued_inbox_events: HashSet<String>,
            ended_runs: Vec<String>,
            ended_reviewing: Vec<String>,
        }
        let mut memory_reconciled = false;
        let (delivered_ids, run_ids, drop_session, send_ok, fast_end) = loop {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            if r.is_ok()
                && !memory_reconciled
                && matches!(rt.send_phase, SendPhase::Ended { .. })
            {
                // Keep `rt.sending == true`, release `self.bots`, and run synchronous memory
                // anti-tamper reconciliation before ending the send phase.
                drop(bots);
                self.reconcile_bot_memory_after_turn(bot_id, batch_trust);
                memory_reconciled = true;
                continue;
            }
            let phase = std::mem::replace(&mut rt.send_phase, SendPhase::Idle);
            rt.sending = false;
            break match r {
                Ok(_) => {
                    rt.error = None;
                    let ids: Vec<i64> = items.iter().filter_map(|i| i.db_id).collect();
                    match phase {
                        SendPhase::Ended { status, restarted } => {
                            let idle = status == "idle";
                            if rt.status.is_none() {
                                rt.status = Some(status.clone());
                            }
                            let turn_events = std::mem::take(&mut rt.turn_events);
                            let mut finished_events = Vec::new();
                            let mut queued_inbox_events = HashSet::new();
                            if idle {
                                finished_events = turn_events;
                                for item in &rt.inbox {
                                    queued_inbox_events.extend(item.events.iter().cloned());
                                }
                            }
                            rt.turn_trust = TurnTrust::Owner;
                            rt.turn_workspaces.clear();
                            rt.turn_rule_policy = None;
                            rt.turn_allowed_task_modes.clear();
                            rt.turn_connector_offers = 0;
                            rt.turn_look_around = false;
                            let ended_runs = std::mem::take(&mut rt.turn_runs);
                            let ended_reviewing = std::mem::take(&mut rt.turn_reviewing);
                            let compact_at = row.config.compact_at as f64;
                            let over = rt.context.is_some_and(|c| c >= compact_at);
                            let compact = if rt.status.as_deref() == Some("idle")
                                && !restarted
                                && !rt.compacting
                                && over
                            {
                                rt.compacting = true;
                                true
                            } else {
                                false
                            };
                            (
                                ids,
                                vec![],
                                false,
                                true,
                                Some(FastTurnEnd {
                                    end_status: status,
                                    compact,
                                    finished_events,
                                    queued_inbox_events,
                                    ended_runs,
                                    ended_reviewing,
                                }),
                            )
                        }
                        SendPhase::Idle => {
                            // Session was removed or restarted concurrently during send/reconciliation.
                            (ids, vec![], false, true, None)
                        }
                        _ => {
                            rt.status = Some("running".into());
                            rt.turn_trust = batch_trust;
                            let runs = rt.turn_runs.clone();
                            (ids, runs, false, true, None)
                        }
                    }
                }
                Err(e) => {
                    let mut back = items;
                    back.append(&mut rt.inbox);
                    rt.inbox = back;
                    rt.notes_due |= notes_due;
                    rt.memories_due |= memories_due;
                    rt.sops_due |= rt_sops_due;
                    if sync.applied_soul_sha.is_some() && rt.soul_sha == sync.applied_soul_sha {
                        rt.soul_sha = sync.prev_soul_sha;
                    }
                    if sync.applied_mem_sha.is_some() && rt.memory_sha == sync.applied_mem_sha {
                        rt.memory_sha = sync.prev_mem_sha;
                    }
                    if sync.applied_conn_sha.is_some() && rt.connectors_sha == sync.applied_conn_sha {
                        rt.connectors_sha = sync.prev_conn_sha;
                    }
                    rt.turn_trust = TurnTrust::Owner;
                    rt.turn_events.clear();
                    rt.turn_runs.clear();
                    rt.turn_workspaces.clear();
                    rt.turn_reviewing.clear();
                    rt.turn_rule_policy = None;
                    rt.turn_allowed_task_modes.clear();
                    rt.turn_connector_offers = 0;
                    rt.turn_look_around = false;
                    if is_session_not_found(&e) {
                        (vec![], vec![], true, false, None)
                    } else {
                        rt.error = Some(format!("{e:#}"));
                        (vec![], vec![], false, false, None)
                    }
                }
            };
        };
        if !delivered_ids.is_empty() {
            let _ = self.store.delete_inbox(&delivered_ids);
        }
        if send_ok && (sops_due || had_sops_update || !extra_updates.is_empty()) {
            self.mark_sops_synced(bot_id, &s.session_id, &row.config.sops);
        }
        if send_ok && sync.conn_changed {
            if let Some(ref sha) = sync.applied_conn_sha {
                self.mark_connectors_synced(bot_id, &s.session_id, sha, sync.conn_count);
            }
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
        if let Some(fast) = fast_end {
            if !fast.finished_events.is_empty() {
                if let Ok(pending_ev_ids) = self.store.pending_interaction_event_ids(Some(bot_id)) {
                    let target = if row.config.dry_run {
                        EventDisposition::Observed
                    } else {
                        EventDisposition::Delivered
                    };
                    for eid in fast.finished_events {
                        if pending_ev_ids.contains(&eid) || fast.queued_inbox_events.contains(&eid) {
                            continue;
                        }
                        let _ = self.store.transition_event_disposition(
                            bot_id,
                            &eid,
                            EventDisposition::Queued,
                            target,
                            None,
                        );
                    }
                }
            }
            let phase = if fast.end_status == "error" { "error" } else { "abort" };
            let reason = if fast.end_status == "error" {
                Some("Bot turn ended with an error")
            } else {
                None
            };
            self.finalize_bot_stream(bot_id, phase, reason);
            for id in fast.ended_runs {
                if let Ok(mut r) = self.store.run(&id) {
                    if matches!(r.state.as_str(), "queued" | "running") {
                        r.state = "done".into();
                        r.ended_at = Some(now_ms());
                        let _ = self.store.save_run(&r);
                    }
                }
            }
            self.changed();
            self.spawn_post_turn_followup(bot_id, fast.ended_reviewing, fast.compact);
        }
    }

    /// Spawn post-turn follow-up work (reviewing promotion, optional compaction, and inbox delivery).
    /// Extracted as a non-async helper so calling it from `async fn deliver` never creates a recursive
    /// `async fn` future cycle (keeping `deliver`'s future `Send`).
    fn spawn_post_turn_followup(&self, bot_id: &str, ended_reviewing: Vec<String>, compact: bool) {
        let me = self.arc();
        let id = bot_id.to_string();
        let session = if compact {
            self.store.bot(bot_id).ok().and_then(|b| b.session)
        } else {
            None
        };
        tokio::spawn(async move {
            for tid in ended_reviewing {
                let _ = me.promote_reviewing_to_ready(&tid, false, None).await;
            }
            if compact {
                let failed = match session {
                    Some(s) => me.rpc("session.compact", json!({ "sessionId": s.session_id })).await.is_err(),
                    None => true,
                };
                if failed {
                    me.bots.lock().unwrap().entry(id.clone()).or_default().compacting = false;
                    Box::pin(me.deliver(&id)).await;
                }
                return;
            }
            Box::pin(me.deliver(&id)).await;
        });
    }

    // ---------- Daemon session event observation ----------

    pub fn observe(&self, method: &str, params: &Value) {
        if method == "session.event" {
            self.on_session_event(params);
            return;
        }
        if method == "session.updated" {
            let handles: Vec<(String, std::sync::Arc<builtin::BuiltinHandle>)> = self
                .builtins
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let me = self.arc();
            let emit: builtin::EmitFn = std::sync::Arc::new(move |iid, ev| {
                let e = me.clone();
                tokio::spawn(async move {
                    e.ingest_builtin(&iid, ev).await;
                });
            });
            for (iid, h) in handles {
                h.on_session_updated(&iid, params, &emit);
            }
            let link = &params["bot"];
            if link.is_null() {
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
        } else if method == "session.removed" {
            let sid = params["sessionId"].as_str().unwrap_or("");
            if !sid.is_empty() {
                let handles: Vec<std::sync::Arc<builtin::BuiltinHandle>> = self
                    .builtins
                    .lock()
                    .unwrap()
                    .values()
                    .cloned()
                    .collect();
                for h in handles {
                    h.on_session_removed(sid);
                }
            }
            for b in self.store.bots().unwrap_or_default() {
                if b.session.as_ref().is_some_and(|s| s.session_id == sid) {
                    self.finalize_bot_stream(&b.config.id, "abort", Some("Session removed"));
                    let _ = self.store.set_bot_session(&b.config.id, None);
                    let mut bots = self.bots.lock().unwrap();
                    let rt = bots.entry(b.config.id.clone()).or_default();
                    rt.status = None;
                    rt.compacting = false;
                    rt.sending = false;
                    rt.send_phase = SendPhase::Idle;
                    rt.soul_sha = None;
                    rt.memory_sha = None;
                    rt.connectors_sha = None;
                    rt.turn_trust = TurnTrust::Owner;
                    rt.turn_events.clear();
                    rt.turn_runs.clear();
                    rt.turn_workspaces.clear();
                    rt.turn_reviewing.clear();
                    rt.turn_rule_policy = None;
                    rt.turn_allowed_task_modes.clear();
                    rt.turn_connector_offers = 0;
                    rt.turn_look_around = false;
                    drop(bots);
                    self.clear_connectors_synced(&b.config.id);
                    self.changed();
                }
            }
            for t in self.store.active_tasks().unwrap_or_default() {
                if t.session_id.as_deref() == Some(sid) {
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
                        let _ = self.store.resolve_attention(None, Some(&t.id), now_ms());
                        self.changed();
                        let me = self.arc();
                        let tid = t.id.clone();
                        tokio::spawn(async move {
                            me.settle_task_interactions(
                                &tid,
                                super::interactions::TASK_LIFECYCLE_INTERACTION_KINDS,
                                "superseded",
                                "system",
                                "Task session removed",
                                Some("Task session removed"),
                            )
                            .await;
                            me.changed();
                        });
                    }
                }
            }
        }
    }

    pub(super) fn bot_updated(&self, bot_id: &str, info: &Value) {
        let Ok(bot_row) = self.store.bot(bot_id) else {
            return;
        };
        let expected_sid = bot_row.session.as_ref().map(|s| s.session_id.as_str());
        let event_sid = info["id"].as_str();
        // Guard against forged or stale sessions resetting an active Bot turn's trust / Look Around flags.
        if expected_sid.is_none() || event_sid != expected_sid {
            return;
        }
        let status = info["status"].as_str().unwrap_or("").to_string();
        let compact_at = bot_row.config.compact_at as f64;
        let mut ended_runs = vec![];
        let mut ended_reviewing = vec![];
        let mut ended_trust: Option<TurnTrust> = None;
        let mut finished_events: Vec<String> = vec![];
        let mut queued_inbox_events: HashSet<String> = HashSet::new();
        let mut compacted_to_idle = false;
        let mut was_sending = false;
        let compact = {
            let mut bots = self.bots.lock().unwrap();
            let rt = bots.entry(bot_id.into()).or_default();
            let was_running = matches!(
                rt.status.as_deref(),
                Some("running" | "waiting-permission" | "starting")
            );
            let was_compacting = rt.compacting;
            rt.status = Some(status.clone());
            rt.context = info["contextPercent"].as_f64();
            let ended = matches!(status.as_str(), "idle" | "exited" | "error");
            let idle = status == "idle";
            if rt.sending {
                was_sending = true;
                match &mut rt.send_phase {
                    SendPhase::Idle | SendPhase::WaitingStart => {
                        if !ended {
                            rt.send_phase = SendPhase::Running;
                        }
                    }
                    SendPhase::Running => {
                        if ended {
                            rt.send_phase = SendPhase::Ended {
                                status: status.clone(),
                                restarted: false,
                            };
                        }
                    }
                    SendPhase::Ended { restarted, .. } => {
                        *restarted = !ended;
                    }
                }
                false
            } else {
                if ended {
                    if was_running {
                        ended_trust = Some(rt.turn_trust);
                    }
                    let turn_events = std::mem::take(&mut rt.turn_events);
                    // Only advance still-queued turn events on normal `idle` completion (never on `error`/`exited`),
                    // skipping any event already queued for a follow-up wake turn in `rt.inbox`.
                    if idle && was_running {
                        finished_events = turn_events;
                        for item in &rt.inbox {
                            queued_inbox_events.extend(item.events.iter().cloned());
                        }
                    }
                    rt.turn_trust = TurnTrust::Owner;
                    rt.turn_workspaces.clear();
                    rt.turn_rule_policy = None;
                    rt.turn_allowed_task_modes.clear();
                    rt.turn_connector_offers = 0;
                    rt.turn_look_around = false;
                    ended_runs = std::mem::take(&mut rt.turn_runs);
                    ended_reviewing = std::mem::take(&mut rt.turn_reviewing);
                }
                if was_compacting && ended {
                    rt.compacting = false;
                    if idle {
                        rt.notes_due = true;
                        rt.memories_due = true;
                        rt.sops_due = true;
                        rt.soul_sha = None;
                        rt.memory_sha = None;
                        rt.connectors_sha = None;
                        compacted_to_idle = true;
                    }
                }
                let over = rt.context.is_some_and(|c| c >= compact_at);
                // Skip re-triggering compaction on the very event that just completed compaction to avoid loops.
                if idle && over && !rt.compacting && !was_compacting {
                    rt.compacting = true;
                    true
                } else {
                    false
                }
            }
        };
        if was_sending {
            self.count_tokens(bot_id, info);
            self.changed();
            return;
        }
        if !finished_events.is_empty() {
            if let Ok(pending_ev_ids) = self.store.pending_interaction_event_ids(Some(bot_id)) {
                let target = if bot_row.config.dry_run {
                    EventDisposition::Observed
                } else {
                    EventDisposition::Delivered
                };
                for eid in finished_events {
                    if pending_ev_ids.contains(&eid) || queued_inbox_events.contains(&eid) {
                        continue;
                    }
                    let _ = self.store.transition_event_disposition(
                        bot_id,
                        &eid,
                        EventDisposition::Queued,
                        target,
                        None,
                    );
                }
            }
        }
        if matches!(status.as_str(), "idle" | "exited" | "error") {
            let phase = if status == "error" { "error" } else { "abort" };
            let reason = if status == "error" {
                Some("Bot turn ended with an error")
            } else {
                None
            };
            self.finalize_bot_stream(bot_id, phase, reason);
        }
        if compacted_to_idle {
            self.clear_sops_synced(bot_id);
            self.clear_connectors_synced(bot_id);
        }
        if let Some(trust) = ended_trust {
            self.reconcile_bot_memory_after_turn(bot_id, trust);
        }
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
        self.spawn_post_turn_followup(bot_id, ended_reviewing, compact);
    }

    pub(super) fn task_updated(&self, task_id: &str, info: &Value) {
        let Ok(t) = self.store.task(task_id) else { return };
        self.count_tokens(&t.bot_id, info);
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
                    format!("Task \"{}\" is waiting for permission: {title}", fresh.title)
                };
                self.task_attention_external_only(&fresh.bot_id, &fresh.id, &text, "normal");
            } else {
                let _ = self.store.resolve_attention(None, Some(&fresh.id), now_ms());
            }
            self.changed();
            fresh
        } else {
            t
        };
        let status = info["status"].as_str().unwrap_or("");
        let has = |k: &str| info[k].as_array().is_some_and(|a| !a.is_empty());
        let busy = !matches!(status, "idle" | "exited" | "error") || has("backgroundTasks") || has("queued");
        let was = if busy {
            self.task_busy.lock().unwrap().insert(t.id.clone(), true)
        } else {
            self.task_busy.lock().unwrap().remove(&t.id)
        };
        if was == Some(true) && !busy && t.state == TaskState::Working && !t.manual && !t.hold {
            let me = self.arc();
            let (id, error) = (t.id.clone(), status == "error");
            tokio::spawn(async move {
                let _ = me.turn_ended(&id, error).await;
            });
        }
    }

    async fn turn_ended(&self, task_id: &str, error: bool) -> Result<()> {
        let t = self.store.task(task_id)?;
        let sid = t.session_id.clone().unwrap_or_default();
        let r = self.rpc("session.history", json!({"sessionId": sid, "limit": 200})).await?;
        let text = final_text(r["events"].as_array().map(Vec::as_slice).unwrap_or_default());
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
            format!("The task's turn {ended} without a report. Ask for status via send_task or close it.")
        } else {
            format!("The task's turn {ended} without a report. Last message:\n{}", clip(&text))
        };
        self.push(
            &t.bot_id,
            format!("<report task=\"{}\" title=\"{}\" state=\"waiting\" auto=\"true\">\n{body}\n</report>", t.id, attr(&t.title)),
            true,
        );
        self.changed();
        Ok(())
    }

    // ---------- Unified Event Ingestion (YCP External + Built-in) ----------

    pub async fn ycp_inbox_push(&self, connector_id: &str, events: Vec<InboxEvent>) -> Vec<InboxPushResult> {
        let bindings = self.store.bindings_for_connector(connector_id).unwrap_or_default();
        let mut results = vec![];
        let mut follow_ups = vec![];
        let mut to_deliver = vec![];
        let mut claim_candidates: Vec<(BotConfig, InboxEvent)> = vec![];
        let mut any_changed = false;

        for ev in events {
            let target_bots: Vec<String> = if let Some(ref bid) = ev.bot_id {
                let authorized = bindings
                    .iter()
                    .any(|b| &b.bot_id == bid && b.enabled && b.scopes.iter().any(|s| s == "inbox:write"));
                if !authorized {
                    results.push(InboxPushResult {
                        event_id: ev.event_id.clone(),
                        bot_id: Some(bid.clone()),
                        status: "rejected".into(),
                        yi_event_id: None,
                        matched_rule_id: None,
                        reason: Some("Connector is not bound to this Bot with inbox:write scope".into()),
                    });
                    continue;
                }
                vec![bid.clone()]
            } else {
                let list: Vec<String> = bindings
                    .iter()
                    .filter(|b| b.enabled && b.scopes.iter().any(|s| s == "inbox:write"))
                    .map(|b| b.bot_id.clone())
                    .collect();
                if list.is_empty() {
                    results.push(InboxPushResult {
                        event_id: ev.event_id.clone(),
                        bot_id: None,
                        status: "rejected".into(),
                        yi_event_id: None,
                        matched_rule_id: None,
                        reason: Some("Connector has no enabled Bot bindings with inbox:write scope".into()),
                    });
                    continue;
                }
                list
            };

            for bid in target_bots {
                let Ok(bot_row) = self.store.bot(&bid) else {
                    results.push(InboxPushResult {
                        event_id: ev.event_id.clone(),
                        bot_id: Some(bid),
                        status: "rejected".into(),
                        yi_event_id: None,
                        matched_rule_id: None,
                        reason: Some("Bot not found".into()),
                    });
                    continue;
                };
                if !bot_row.config.enabled {
                    results.push(InboxPushResult {
                        event_id: ev.event_id.clone(),
                        bot_id: Some(bid),
                        status: "filtered".into(),
                        yi_event_id: None,
                        matched_rule_id: None,
                        reason: Some("Bot is disabled".into()),
                    });
                    continue;
                }
                let has_owner_for_conn = bot_row
                    .config
                    .owners
                    .iter()
                    .any(|o| o.connector_id == connector_id && !o.ids.is_empty());
                let res = self.ingest_for_bot(
                    connector_id,
                    &bot_row.config,
                    &ev,
                    false,
                    &mut follow_ups,
                    &mut to_deliver,
                    &mut any_changed,
                );
                // Only propose owner claim AFTER deduplication, non-bot check, and non-Drop L1 filtering.
                if !has_owner_for_conn
                    && ev.thread.channel_type.eq_ignore_ascii_case("dm")
                    && !ev.sender.id.trim().is_empty()
                    && !ev.sender.role.eq_ignore_ascii_case("bot")
                    && res.status != "duplicate"
                    && res.status != "rejected"
                {
                    let not_dropped = res
                        .yi_event_id
                        .as_deref()
                        .and_then(|eid| self.store.event(eid).ok())
                        .is_some_and(|row| row.disposition != EventDisposition::Filtered);
                    if not_dropped {
                        claim_candidates.push((bot_row.config.clone(), ev.clone()));
                    }
                }
                results.push(res);
            }
        }

        for (cfg, ev) in claim_candidates {
            let _ = self.maybe_create_owner_claim(&cfg, connector_id, &ev).await;
        }

        for (sid, text) in follow_ups {
            let _ = self
                .rpc("session.send", json!({"sessionId": sid, "text": text, "queue": true, "origin": ENGINE_ORIGIN}))
                .await;
        }
        to_deliver.sort();
        to_deliver.dedup();
        for bid in to_deliver {
            self.deliver(&bid).await;
        }
        if any_changed {
            self.changed();
        }
        results
    }

    pub async fn ingest_builtin(&self, instance_id: &str, ev: InboxEvent) {
        let mut follow_ups = vec![];
        let mut to_deliver = vec![];
        let mut any_changed = false;
        for b in self.store.bots().unwrap_or_default() {
            if !b.config.enabled || !b.config.triggers.iter().any(|t| t == instance_id) {
                continue;
            }
            let _ = self.ingest_for_bot(
                instance_id,
                &b.config,
                &ev,
                true,
                &mut follow_ups,
                &mut to_deliver,
                &mut any_changed,
            );
        }
        for (sid, text) in follow_ups {
            let _ = self
                .rpc("session.send", json!({"sessionId": sid, "text": text, "queue": true, "origin": ENGINE_ORIGIN}))
                .await;
        }
        for bid in to_deliver {
            self.deliver(&bid).await;
        }
        if any_changed {
            self.changed();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_for_bot(
        &self,
        connector_id: &str,
        c: &BotConfig,
        ev: &InboxEvent,
        system_source: bool,
        follow_ups: &mut Vec<(String, String)>,
        to_deliver: &mut Vec<String>,
        any_changed: &mut bool,
    ) -> InboxPushResult {
        // Elevate sender_role to "owner" only when verified in BotConfig.owners; downgrade any
        // unverified external "owner" claim to "user" so external connectors cannot spoof owner role.
        let effective_role = if c.is_owner_sender(connector_id, &ev.sender.id) {
            "owner".to_string()
        } else if !system_source && ev.sender.role.eq_ignore_ascii_case("owner") {
            "user".to_string()
        } else if ev.sender.role.trim().is_empty() {
            "user".to_string()
        } else {
            ev.sender.role.clone()
        };

        let mut row = EventRow {
            id: short_id("ev"),
            connector_id: connector_id.to_string(),
            bot_id: c.id.clone(),
            event_key: ev.event_id.clone(),
            event_type: ev.event_type.clone(),
            thread: ev.thread.id.clone(),
            channel_id: ev.thread.channel_id.clone().unwrap_or_default(),
            channel_type: ev.thread.channel_type.clone(),
            channel_name: ev.thread.channel_name.clone().unwrap_or_default(),
            reply_to_id: ev.thread.reply_to_id.clone(),
            is_thread_scoped: ev.thread.is_thread_scoped,
            sender: ev.sender.id.clone(),
            sender_name: ev.sender.name.clone().unwrap_or_default(),
            sender_role: effective_role.clone(),
            addressed: ev.routing.addressed,
            text: ev.content.text.clone(),
            url: ev.url.clone(),
            attachments: ev.content.attachments.clone(),
            meta: ev.meta.clone(),
            at: if ev.occurred_at > 0 { ev.occurred_at } else { now_ms() },
            disposition: EventDisposition::Queued,
            matched_rule_id: None,
            task_id: None,
            note: String::new(),
        };

        // Evaluate L1 deterministic ingress rules FIRST (zero tokens!) so Drop rules and bot-loop
        // protection are enforced before any thread auto-attach can occur.
        let rule_input = RuleInput {
            connector_id,
            event_type: &row.event_type,
            thread_id: &row.thread,
            channel_id: &row.channel_id,
            channel_type: &row.channel_type,
            channel_name: &row.channel_name,
            sender_id: &row.sender,
            sender_name: &row.sender_name,
            sender_role: &row.sender_role,
            addressed: row.addressed,
            text: &row.text,
            meta: &row.meta,
        };
        let eval = evaluate_rules(&c.rules, &rule_input, system_source);
        row.matched_rule_id = eval.matched_rule_id.clone();

        match eval.action {
            RuleAction::Drop => {
                row.disposition = EventDisposition::Filtered;
                row.note = eval.reason.clone();
                let Ok((inserted, _)) = self.store.add_event_with_inbox(&row, None, now_ms()) else {
                    return InboxPushResult {
                        event_id: ev.event_id.clone(),
                        bot_id: Some(c.id.clone()),
                        status: "rejected".into(),
                        yi_event_id: None,
                        matched_rule_id: eval.matched_rule_id,
                        reason: Some("DB error".into()),
                    };
                };
                if inserted {
                    *any_changed = true;
                }
                return InboxPushResult {
                    event_id: ev.event_id.clone(),
                    bot_id: Some(c.id.clone()),
                    status: if inserted { "filtered".into() } else { "duplicate".into() },
                    yi_event_id: inserted.then_some(row.id),
                    matched_rule_id: eval.matched_rule_id,
                    reason: Some(eval.reason),
                };
            }
            RuleAction::Record => {
                row.disposition = EventDisposition::Recorded;
                row.note = eval.reason.clone();
                let Ok((inserted, _)) = self.store.add_event_with_inbox(&row, None, now_ms()) else {
                    return InboxPushResult {
                        event_id: ev.event_id.clone(),
                        bot_id: Some(c.id.clone()),
                        status: "rejected".into(),
                        yi_event_id: None,
                        matched_rule_id: eval.matched_rule_id,
                        reason: Some("DB error".into()),
                    };
                };
                if inserted {
                    *any_changed = true;
                }
                return InboxPushResult {
                    event_id: ev.event_id.clone(),
                    bot_id: Some(c.id.clone()),
                    status: if inserted { "filtered".into() } else { "duplicate".into() },
                    yi_event_id: inserted.then_some(row.id),
                    matched_rule_id: eval.matched_rule_id,
                    reason: Some(eval.reason),
                };
            }
            RuleAction::Route => {}
        }

        // Smart thread routing: ONLY auto-attach after L1 Route passes, and for non-thread-scoped chats
        // require `reply_to_id` to explicitly match one of the task's own source events.
        if row.is_thread_scoped || row.reply_to_id.is_some() {
            let reply_to = row.reply_to_id.as_deref();
            let owner_task = self
                .store
                .active_tasks()
                .unwrap_or_default()
                .into_iter()
                .find(|t| {
                    if t.bot_id != c.id || !t.threads.contains(&row.thread) {
                        return false;
                    }
                    if row.is_thread_scoped {
                        return true;
                    }
                    reply_to.is_some_and(|rt_id| {
                        t.event_ids.iter().any(|eid| {
                            self.store
                                .event(eid)
                                .ok()
                                .is_some_and(|e| e.event_key == rt_id)
                        })
                    })
                });
            if let Some(t) = owner_task {
                row.disposition = EventDisposition::Attached;
                row.task_id = Some(t.id.clone());
                let can_direct_send = !t.manual
                    && matches!(t.state, TaskState::Working | TaskState::Reviewing)
                    && t.session_id.as_deref().is_some_and(|s| !s.is_empty());
                let wake_bot = t.state == TaskState::NeedsYou && !can_direct_send;
                let mut item = Inbox::note(
                    format!(
                        "<follow-up event=\"{}\" task=\"{}\" state=\"{}\">Follow-up on thread {} attached to active task \"{}\": {}</follow-up>",
                        row.id,
                        t.id,
                        t.state.as_str(),
                        attr(&row.thread),
                        attr(&t.title),
                        truncate(&row.text, 400),
                    ),
                    wake_bot,
                    TurnTrust::External,
                );
                if wake_bot {
                    item.events.push(row.id.clone());
                }
                item.rule_policy = eval.route.policy;
                item.allowed_task_modes = eval.route.allowed_task_modes.clone();
                let raw = serde_json::to_string(&item).ok();
                match self.store.add_event_with_inbox(&row, raw.as_deref(), now_ms()) {
                    Ok((false, _)) => {
                        return InboxPushResult {
                            event_id: ev.event_id.clone(),
                            bot_id: Some(c.id.clone()),
                            status: "duplicate".into(),
                            yi_event_id: None,
                            matched_rule_id: eval.matched_rule_id,
                            reason: None,
                        };
                    }
                    Ok((true, db_id)) => {
                        // Also record the event on task.event_ids so Queued tasks include it in their
                        // initial brief and future reply_to_id chains resolve cleanly.
                        let _ = self.store.attach_event_to_task(&row, &t.id);
                        item.db_id = db_id;
                        self.bots.lock().unwrap().entry(c.id.clone()).or_default().inbox.push(item);
                        if wake_bot {
                            to_deliver.push(c.id.clone());
                        }
                        *any_changed = true;
                        if can_direct_send {
                            if let Some(sid) = t.session_id.filter(|s| !s.is_empty()) {
                                follow_ups.push((sid, follow_up(&row, &self.connector_label(connector_id))));
                            }
                        }
                        return InboxPushResult {
                            event_id: ev.event_id.clone(),
                            bot_id: Some(c.id.clone()),
                            status: "accepted".into(),
                            yi_event_id: Some(row.id),
                            matched_rule_id: eval.matched_rule_id,
                            reason: Some(format!("attached to task {}", t.id)),
                        };
                    }
                    Err(e) => {
                        return InboxPushResult {
                            event_id: ev.event_id.clone(),
                            bot_id: Some(c.id.clone()),
                            status: "rejected".into(),
                            yi_event_id: None,
                            matched_rule_id: eval.matched_rule_id,
                            reason: Some(format!("{e:#}")),
                        };
                    }
                }
            }
        }

        if !system_source && !in_active_hours(c) {
            row.disposition = EventDisposition::Held;
            row.note = "outside active hours".into();
            let Ok((inserted, _)) = self.store.add_event_with_inbox(&row, None, now_ms()) else {
                return InboxPushResult {
                    event_id: ev.event_id.clone(),
                    bot_id: Some(c.id.clone()),
                    status: "rejected".into(),
                    yi_event_id: None,
                    matched_rule_id: eval.matched_rule_id,
                    reason: Some("DB error".into()),
                };
            };
            if inserted {
                *any_changed = true;
            }
            return InboxPushResult {
                event_id: ev.event_id.clone(),
                bot_id: Some(c.id.clone()),
                status: if inserted { "held".into() } else { "duplicate".into() },
                yi_event_id: inserted.then_some(row.id),
                matched_rule_id: eval.matched_rule_id,
                reason: Some("held outside active hours".into()),
            };
        }

        let card_text = event_card(
            &row,
            &self.connector_label(connector_id),
            (!eval.route.note.is_empty()).then_some(eval.route.note.as_str()),
            eval.route.hint_sop.as_deref(),
        );
        let mut item = Inbox {
            text: card_text,
            events: vec![row.id.clone()],
            wake: true,
            owner: false,
            trust: TurnTrust::External,
            workspaces: vec![],
            reviewing: vec![],
            run: None,
            rule_policy: eval.route.policy,
            allowed_task_modes: eval.route.allowed_task_modes.clone(),
            look_around: false,
            db_id: None,
        };
        let raw = serde_json::to_string(&item).ok();
        match self.store.add_event_with_inbox(&row, raw.as_deref(), now_ms()) {
            Ok((false, _)) => InboxPushResult {
                event_id: ev.event_id.clone(),
                bot_id: Some(c.id.clone()),
                status: "duplicate".into(),
                yi_event_id: None,
                matched_rule_id: eval.matched_rule_id,
                reason: None,
            },
            Ok((true, db_id)) => {
                item.db_id = db_id;
                self.bots.lock().unwrap().entry(c.id.clone()).or_default().inbox.push(item);
                to_deliver.push(c.id.clone());
                *any_changed = true;
                InboxPushResult {
                    event_id: ev.event_id.clone(),
                    bot_id: Some(c.id.clone()),
                    status: "accepted".into(),
                    yi_event_id: Some(row.id),
                    matched_rule_id: eval.matched_rule_id,
                    reason: None,
                }
            }
            Err(e) => InboxPushResult {
                event_id: ev.event_id.clone(),
                bot_id: Some(c.id.clone()),
                status: "rejected".into(),
                yi_event_id: None,
                matched_rule_id: eval.matched_rule_id,
                reason: Some(format!("{e:#}")),
            },
        }
    }

    // ---------- Attention & notifications ----------

    pub(super) fn attention(&self, bot_id: &str, task_id: Option<&str>, text: &str, urgency: &str) {
        let source = if task_id.is_some() { "task" } else { "notify" };
        self.attention_with_options(bot_id, task_id, source, text, urgency, true);
    }

    /// Record a task-bound attention row for Bot badges and external notify connectors without
    /// emitting an in-App toast when `hub/emit.rs` already sent `EV_NOTIFY(kind="permission")`.
    pub(super) fn task_attention_external_only(
        &self,
        bot_id: &str,
        task_id: &str,
        text: &str,
        urgency: &str,
    ) {
        self.attention_with_options(bot_id, Some(task_id), "task", text, urgency, false);
    }

    /// Record a background engine system alert that does not appear in the Bot's chat stream
    /// (so viewing Bot chat will not silently dismiss it before the user sees it in BotView/BotBoard).
    pub(super) fn system_attention(&self, bot_id: &str, text: &str, urgency: &str) {
        self.attention_with_options(bot_id, None, "system", text, urgency, true);
    }

    fn attention_with_options(
        &self,
        bot_id: &str,
        task_id: Option<&str>,
        source: &str,
        text: &str,
        urgency: &str,
        notify_app: bool,
    ) {
        let a = Attention {
            id: short_id("at"),
            bot_id: bot_id.into(),
            task_id: task_id.map(str::to_string),
            source: source.into(),
            text: truncate(text, 500),
            urgency: urgency.into(),
            at: now_ms(),
        };
        let _ = self.store.add_attention(&a);

        let bot = self.store.bot(bot_id).ok();
        // Resolve `sessionId` strictly by alert source with Bot ownership verification:
        // - `notify` (chat-backed): Bot's own session ID.
        // - `task`: task's session ID ONLY when `t.bot_id == bot_id` (prevents cross-Bot leakage).
        // - `system`: always `None` so viewing chat never suppresses or misroutes system alerts.
        let session_id = match source {
            "notify" if task_id.is_none() => bot
                .as_ref()
                .and_then(|b| b.session.as_ref().map(|s| s.session_id.clone())),
            "task" => task_id
                .and_then(|tid| self.store.task(tid).ok())
                .filter(|t| t.bot_id == bot_id)
                .and_then(|t| t.session_id),
            _ => None,
        };

        let app_meta = json!({
            "attentionId": a.id,
            "taskId": task_id,
            "source": a.source,
            "sessionId": session_id,
        });
        let notified_app = self.notify_owner_with_meta(
            bot.as_ref(),
            bot_id,
            &a.id,
            &a.text,
            notify_app,
            app_meta,
        );

        // Emit exactly ONE in-App alert per attention:
        // - When `c.notify` includes `"app"`, `notify_owner_with_meta` already emitted `bots.notify`
        //   synchronously via `enqueue_app_outbox` (`notified_app == true`).
        // - When `c.notify` omits `"app"` (e.g., `["ext_feishu"]` or `[]`), fall back to a single
        //   `bots.attention` event carrying full metadata (`attentionId`, `source`, `taskId`,
        //   `sessionId`) so App/Desktop/Android alerts never silently drop.
        if notify_app && !notified_app {
            let bot_name = bot.as_ref().map(|b| b.config.name.clone());
            self.backend.emit_bot_event(json!({
                "type": "bots.attention",
                "attentionId": a.id,
                "botId": bot_id,
                "botName": bot_name,
                "taskId": task_id,
                "source": a.source,
                "sessionId": session_id,
                "text": a.text,
            }));
        }
        self.changed();
    }

    /// Dispatch an owner alert to configured notify channels:
    /// - Built-in `"app"` channel runs synchronously via `enqueue_app_outbox` (body without duplicate
    ///   bot name prefix, carrying structured `app_meta`) when `notify_app == true`.
    /// - External YCP connectors run asynchronously via `enqueue_outbox` keeping the original
    ///   `"{bot_name}\n{text}"` body format and empty `meta: {}` (never leaking internal `sessionId`).
    /// Returns `true` if the built-in `"app"` channel emitted a `bots.notify` event.
    fn notify_owner_with_meta(
        &self,
        bot: Option<&crate::store::BotRow>,
        bot_id: &str,
        key: &str,
        text: &str,
        notify_app: bool,
        app_meta: Value,
    ) -> bool {
        let Some(b) = bot else {
            return false;
        };
        let mut notified_app = false;
        for target in &b.config.notify {
            if target == crate::builtin::APP_INSTANCE {
                if !notify_app || notified_app {
                    continue;
                }
                let o = OutboxRow {
                    id: short_id("ob"),
                    idempotency_key: format!("notify:{key}:{target}"),
                    connector_id: target.clone(),
                    bot_id: Some(bot_id.into()),
                    binding_id: None,
                    action: "notify".into(),
                    target: OutboxTarget::default(),
                    payload: OutboxPayload {
                        text: text.to_string(),
                        format: "plain".into(),
                        interaction: None,
                        attachments: vec![],
                        meta: app_meta.clone(),
                    },
                    ..Default::default()
                };
                self.enqueue_app_outbox(o);
                notified_app = true;
                continue;
            }

            let binding_id = self
                .store
                .binding(target, bot_id)
                .ok()
                .flatten()
                .map(|x| x.id);
            let o = OutboxRow {
                id: short_id("ob"),
                idempotency_key: format!("notify:{key}:{target}"),
                connector_id: target.clone(),
                bot_id: Some(bot_id.into()),
                binding_id,
                action: "notify".into(),
                target: OutboxTarget::default(),
                payload: OutboxPayload {
                    text: format!("{}\n{text}", b.config.name),
                    format: "plain".into(),
                    interaction: None,
                    attachments: vec![],
                    meta: json!({}),
                },
                ..Default::default()
            };
            let me = self.arc();
            tokio::spawn(async move {
                me.enqueue_outbox(o).await;
            });
        }
        notified_app
    }

    // ---------- Token accounting ----------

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
            Some(_) => total,
            None if info["createdAt"].as_i64().unwrap_or(0) >= local_midnight(0) => total,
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
            self.system_attention(
                bot_id,
                &format!(
                    "Used {} tokens today, past the daily reminder of {}. Nothing was paused.",
                    fmt_tokens(sum),
                    fmt_tokens(limit)
                ),
                "low",
            );
        }
    }

    pub(super) fn tokens_on(&self, bot_id: &str, day: &str) -> u64 {
        self.store
            .kv_get(&format!("bot:{bot_id}"), &format!("tokens:{day}"))
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }
}
