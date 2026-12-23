//! Streaming card (`outbox.stream`), `Typing` reaction (`outbox.react`), and `stream/abort`
//! state machine with strict Owner DM vs External session content isolation.
//!
//! Security & privacy invariants:
//! - Non-owner external sessions (group chats / non-owner DMs) NEVER receive `ThinkingDelta`,
//!   `Thinking`, `AssistantDelta`, `AssistantText`, or internal tool execution steps. They only
//!   receive the `Typing` reaction indicator and the authoritative `yi_bot.reply()` / `ack` card.
//! - Owner DM Auto turns may stream sanitized reasoning (`thinking_delta`) and high-level tool
//!   titles (never raw tool `input`), throttled to >=100ms in Rust to protect `OUT_CHAN_CAP=256`.
//! - Consuming `streamId` in `bot_reply()` / `ack_row()` sets `finalized = true` atomically so
//!   no subsequent deltas or duplicate replies ever overwrite a finalized card.

use super::helpers::{now_ms, short_id, truncate};
use super::Engine;
use crate::config::{BotConfig, PolicyDecision};
use crate::store::BotRow;
use crate::ycp::protocol::{OutboxTarget, StreamAbortParams};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

const RESYNC_IDLE: u8 = 0;
const RESYNC_RUNNING: u8 = 1;
const RESYNC_DIRTY: u8 = 2;

const RUST_STREAM_THROTTLE_MS: i64 = 100;
const MAX_THINKING_BUF_BYTES: usize = 16 * 1024;
const MAX_THINKING_PUSH_BYTES: usize = 8 * 1024;
const MAX_TOOL_STEPS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StreamToolStep {
    pub id: String,
    pub name: String,
    pub title: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    #[serde(skip)]
    pub started_at: i64,
}

#[derive(Debug, Clone)]
pub(super) struct ActiveStream {
    pub stream_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub session_id: String,
    pub event_id: String,
    pub connector_id: String,
    pub target: OutboxTarget,
    pub binding_meta: Value,
    pub is_owner_dm: bool,
    /// True ONLY when streaming card notifications (`notifications/outbox/stream`) are authorized
    /// (Owner DM + Auto policy + !dryRun + !lookAround + connector capability `outbox.stream`).
    pub stream_enabled: bool,
    #[allow(dead_code)]
    pub supports_react: bool,
    pub react_added: bool,
    pub started_at: i64,
    pub last_push_at: i64,
    pub thinking_buf: String,
    pub tool_steps: Vec<StreamToolStep>,
    pub dirty: bool,
    pub finalized: bool,
}

fn append_capped_utf8(buf: &mut String, extra: &str, max_bytes: usize) {
    if extra.is_empty() {
        return;
    }
    buf.push_str(extra);
    if buf.len() <= max_bytes {
        return;
    }
    // Keep the most recent `max_bytes` UTF-8 bytes cleanly aligned on char boundary.
    let mut cut = buf.len() - max_bytes;
    while cut < buf.len() && !buf.is_char_boundary(cut) {
        cut += 1;
    }
    buf.drain(..cut);
}

fn tail_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut cut = s.len() - max_bytes;
    while cut < s.len() && !s.is_char_boundary(cut) {
        cut += 1;
    }
    &s[cut..]
}

/// Produce a high-level, leak-free tool title from `name` / `title` (never exposing raw `input`).
fn sanitize_tool_title(name: &str, raw_title: &str) -> String {
    let clean_name = name.trim();
    if !clean_name.is_empty() {
        if clean_name.starts_with("feishu_") {
            let readable = clean_name.trim_start_matches("feishu_").replace('_', " ");
            return truncate(&format!("Feishu: {readable}"), 80);
        }
        if matches!(clean_name, "mcp_guide" | "mcp_call" | "bot_guide" | "bot_call") {
            return truncate(&format!("Running {clean_name}"), 80);
        }
        return truncate(&format!("Tool: {clean_name}"), 80);
    }
    let fallback = raw_title
        .lines()
        .next()
        .unwrap_or("Working")
        .trim();
    if fallback.is_empty() {
        "Working".into()
    } else {
        truncate(fallback, 60)
    }
}

fn is_owner_dm_event(c: &BotConfig, ev: &crate::store::EventRow) -> bool {
    ev.channel_type.eq_ignore_ascii_case("dm")
        && (ev.sender_role.eq_ignore_ascii_case("owner") || c.is_owner_sender(&ev.connector_id, &ev.sender))
}

impl Engine {
    fn send_react_notification(
        &self,
        connector_id: &str,
        bot_id: &str,
        bot_name: &str,
        channel_id: Option<&str>,
        external_message_id: &str,
        op: &str,
    ) {
        if external_message_id.trim().is_empty() {
            return;
        }
        if let Some(live) = self.ycp.live_of(connector_id) {
            if live.has_capability("outbox.react") {
                let _ = live.notify(
                    "notifications/outbox/react",
                    json!({
                        "bot": { "id": bot_id, "name": bot_name },
                        "target": {
                            "channelId": channel_id,
                            "externalMessageId": external_message_id,
                        },
                        "emoji": "Typing",
                        "op": op,
                    }),
                );
            }
        }
    }

    fn send_stream_notification(
        &self,
        connector_id: &str,
        stream: &ActiveStream,
        phase: &str,
        thinking: Option<&str>,
        tool_step: Option<&StreamToolStep>,
        reason: Option<&str>,
    ) {
        if !stream.stream_enabled {
            return;
        }
        if let Some(live) = self.ycp.live_of(connector_id) {
            if !live.has_capability("outbox.stream") {
                return;
            }
            let mut params = json!({
                "streamId": stream.stream_id,
                "bot": { "id": stream.bot_id, "name": stream.bot_name },
                "bindingMeta": stream.binding_meta,
                "target": stream.target,
                "phase": phase,
                "metrics": { "elapsedMs": (now_ms() - stream.started_at).max(0) },
            });
            if let Some(th) = thinking {
                params["thinking"] = json!(th);
            }
            if let Some(step) = tool_step {
                params["toolStep"] = serde_json::to_value(step).unwrap_or(Value::Null);
            }
            if let Some(r) = reason {
                params["reason"] = json!(r);
            }
            // Non-blocking try_send: drops transient frame under backpressure to protect OUT_CHAN_CAP=256.
            let _ = live.notify("notifications/outbox/stream", params);
        }
    }

    /// Pre-register an `ActiveStream` / `Typing` reaction before `session.send` in `deliver()`.
    /// Enforces strict Owner DM vs External session content isolation.
    pub(super) fn begin_turn_stream(
        &self,
        row: &BotRow,
        session_id: &str,
        turn_events: &[String],
        turn_look_around: bool,
        turn_rule_policy: Option<PolicyDecision>,
    ) {
        // Clear any leftover stream for this Bot first so old threads never receive new turn frames.
        self.finalize_bot_stream(&row.config.id, "abort", Some("Superseded by new turn"));

        if turn_look_around || turn_events.len() != 1 {
            return;
        }
        let Ok(ev) = self.store.event(&turn_events[0]) else {
            return;
        };
        if ev.event_type != "im.message.created" || ev.event_key.trim().is_empty() {
            return;
        }
        let Ok(Some(binding)) = self.store.binding(&ev.connector_id, &row.config.id) else {
            return;
        };
        if !binding.enabled || !binding.scopes.iter().any(|s| s == "outbox:write") {
            return;
        }
        let Some(live) = self.ycp.live_of(&ev.connector_id) else {
            return;
        };

        let supports_react = live.has_capability("outbox.react");
        let supports_stream = live.has_capability("outbox.stream");
        if !supports_react && !supports_stream {
            return;
        }

        let is_owner_dm = is_owner_dm_event(&row.config, &ev);
        let base_policy = if is_owner_dm {
            row.config.policy.reply_owner
        } else {
            row.config.policy.reply_external
        };
        let eff_policy = if base_policy == PolicyDecision::Deny {
            PolicyDecision::Deny
        } else {
            turn_rule_policy.unwrap_or(base_policy)
        };

        // Strict content isolation (v2 §3.2):
        // - Scenario B (Owner DM + Auto + !dryRun + supports_stream): Typing + CardKit streaming.
        // - Scenario A (External Auto) & Scenario C (Confirm/Deny): Typing ONLY, NEVER stream thinking/delta!
        // - dryRun mode: zero external side effects (neither streaming card nor Typing reaction).
        let stream_enabled =
            is_owner_dm && !row.config.dry_run && eff_policy == PolicyDecision::Auto && supports_stream;
        let react_added = supports_react && !row.config.dry_run;

        if !react_added && !stream_enabled {
            return;
        }

        let now = now_ms();
        let target = OutboxTarget {
            thread_id: Some(ev.thread.clone()),
            channel_id: (!ev.channel_id.is_empty()).then(|| ev.channel_id.clone()),
            reply_to_id: Some(ev.event_key.clone()),
            external_message_id: None,
        };
        let stream = ActiveStream {
            stream_id: short_id("str"),
            bot_id: row.config.id.clone(),
            bot_name: row.config.name.clone(),
            session_id: session_id.to_string(),
            event_id: ev.id.clone(),
            connector_id: ev.connector_id.clone(),
            target,
            binding_meta: binding.meta,
            is_owner_dm,
            stream_enabled,
            supports_react,
            react_added,
            started_at: now,
            last_push_at: 0,
            thinking_buf: String::new(),
            tool_steps: Vec::new(),
            dirty: false,
            finalized: false,
        };

        {
            let mut streams = self.active_streams.lock().unwrap();
            streams.insert(row.config.id.clone(), stream.clone());
        }
        {
            let mut s2b = self.session_to_bot.lock().unwrap();
            s2b.insert(session_id.to_string(), row.config.id.clone());
        }

        if stream.react_added {
            self.send_react_notification(
                &stream.connector_id,
                &stream.bot_id,
                &stream.bot_name,
                stream.target.channel_id.as_deref(),
                stream.target.reply_to_id.as_deref().unwrap_or(""),
                "add",
            );
        }
        if stream.stream_enabled {
            self.send_stream_notification(&stream.connector_id, &stream, "start", None, None, None);
        }
    }

    /// Roll back pre-registered stream if `session.send` fails in `deliver()`.
    pub(super) fn rollback_turn_stream(&self, bot_id: &str) {
        self.finalize_bot_stream(bot_id, "abort", Some("Failed to dispatch turn"));
    }

    /// Observe `EV_SESSION_EVENT` (`{"sessionId": sid, "event": ev}`) with O(1) fast-path skip
    /// for non-Bot or non-streaming sessions. Reads flattened `event["kind"]` per `Event`.
    pub(super) fn on_session_event(&self, params: &Value) {
        let Some(sid) = params["sessionId"].as_str() else {
            return;
        };
        let bot_id = {
            let s2b = self.session_to_bot.lock().unwrap();
            match s2b.get(sid) {
                Some(bid) => bid.clone(),
                None => return,
            }
        };

        let ev = &params["event"];
        let Some(kind) = ev["kind"].as_str() else {
            return;
        };

        // Never forward AssistantDelta / AssistantText to avoid conflicting with authoritative `yi_bot.reply()`.
        if !matches!(kind, "thinking_delta" | "thinking" | "tool_call" | "tool_result") {
            return;
        }

        let now = now_ms();
        let to_push: Option<(String, ActiveStream, &'static str, Option<String>, Option<StreamToolStep>)> = {
            let mut streams = self.active_streams.lock().unwrap();
            let Some(active) = streams.get_mut(&bot_id) else {
                return;
            };
            if active.finalized || !active.stream_enabled || !active.is_owner_dm || active.session_id != sid {
                return;
            }

            match kind {
                "thinking_delta" => {
                    let delta = ev["delta"].as_str().unwrap_or("");
                    if delta.is_empty() {
                        return;
                    }
                    append_capped_utf8(&mut active.thinking_buf, delta, MAX_THINKING_BUF_BYTES);
                    active.dirty = true;
                    if now - active.last_push_at >= RUST_STREAM_THROTTLE_MS {
                        active.last_push_at = now;
                        active.dirty = false;
                        let snippet = tail_utf8(&active.thinking_buf, MAX_THINKING_PUSH_BYTES).to_string();
                        Some((
                            active.connector_id.clone(),
                            active.clone(),
                            "thinking",
                            Some(snippet),
                            None,
                        ))
                    } else {
                        None
                    }
                }
                "thinking" => {
                    let text = ev["text"].as_str().unwrap_or("");
                    if !text.is_empty() {
                        active.thinking_buf.clear();
                        append_capped_utf8(&mut active.thinking_buf, text, MAX_THINKING_BUF_BYTES);
                        active.dirty = true;
                    }
                    if active.dirty && (now - active.last_push_at >= RUST_STREAM_THROTTLE_MS || active.last_push_at == 0) {
                        active.last_push_at = now;
                        active.dirty = false;
                        let snippet = tail_utf8(&active.thinking_buf, MAX_THINKING_PUSH_BYTES).to_string();
                        Some((
                            active.connector_id.clone(),
                            active.clone(),
                            "thinking",
                            Some(snippet),
                            None,
                        ))
                    } else {
                        None
                    }
                }
                "tool_call" => {
                    let tc_id = ev["id"].as_str().unwrap_or("").to_string();
                    let name = ev["name"].as_str().unwrap_or("").to_string();
                    let raw_title = ev["title"].as_str().unwrap_or("");
                    let title = sanitize_tool_title(&name, raw_title);
                    let step = StreamToolStep {
                        id: if tc_id.is_empty() { short_id("ts") } else { tc_id },
                        name,
                        title,
                        status: "running".into(),
                        elapsed_ms: None,
                        started_at: now,
                    };
                    if active.tool_steps.len() >= MAX_TOOL_STEPS {
                        active.tool_steps.remove(0);
                    }
                    active.tool_steps.push(step.clone());
                    active.last_push_at = now;
                    Some((
                        active.connector_id.clone(),
                        active.clone(),
                        "tool",
                        None,
                        Some(step),
                    ))
                }
                "tool_result" => {
                    let tc_id = ev["id"].as_str().unwrap_or("");
                    let is_err = ev["isError"].as_bool().unwrap_or(false);
                    let step_idx = if !tc_id.is_empty() {
                        active
                            .tool_steps
                            .iter()
                            .rposition(|s| s.id == tc_id)
                            .or_else(|| active.tool_steps.iter().rposition(|s| s.status == "running"))
                    } else {
                        active.tool_steps.iter().rposition(|s| s.status == "running")
                    };
                    let Some(idx) = step_idx else {
                        return;
                    };
                    let step = &mut active.tool_steps[idx];
                    step.status = if is_err { "error".into() } else { "done".into() };
                    step.elapsed_ms = Some((now - step.started_at).max(0));
                    let cloned_step = step.clone();
                    active.last_push_at = now;
                    Some((
                        active.connector_id.clone(),
                        active.clone(),
                        "tool",
                        None,
                        Some(cloned_step),
                    ))
                }
                _ => None,
            }
        };

        if let Some((cid, stream, phase, thinking, tool_step)) = to_push {
            self.send_stream_notification(&cid, &stream, phase, thinking.as_deref(), tool_step.as_ref(), None);
        }
    }

    /// Atomically consume `streamId` on the first `yi_bot.reply()` or `ack_row()` for `event_id`.
    /// Also removes the `Typing` reaction immediately and prevents any subsequent deltas or second
    /// replies from overwriting the finalized card.
    pub(super) fn consume_stream_for_reply(&self, bot_id: &str, event_id: &str) -> Option<Value> {
        let mut react_to_remove: Option<(String, String, String, Option<String>, String)> = None;
        let meta = {
            let mut streams = self.active_streams.lock().unwrap();
            let Some(active) = streams.get_mut(bot_id) else {
                return None;
            };
            if active.event_id != event_id || active.finalized {
                return None;
            }
            active.finalized = true;
            if active.react_added {
                active.react_added = false;
                if let Some(ref mid) = active.target.reply_to_id {
                    react_to_remove = Some((
                        active.connector_id.clone(),
                        active.bot_id.clone(),
                        active.bot_name.clone(),
                        active.target.channel_id.clone(),
                        mid.clone(),
                    ));
                }
            }
            if active.stream_enabled {
                Some(json!({
                    "streamId": active.stream_id,
                    "streamThinking": active.thinking_buf,
                    "streamToolSteps": active.tool_steps,
                    "elapsedMs": (now_ms() - active.started_at).max(0),
                }))
            } else {
                None
            }
        };

        if let Some((cid, bid, bname, ch_id, mid)) = react_to_remove {
            self.send_react_notification(&cid, &bid, &bname, ch_id.as_deref(), &mid, "remove");
        }
        meta
    }

    /// Close any active stream for `bot_id` (on turn idle/error/exit, App steer, session removal, or ignore).
    pub(super) fn finalize_bot_stream(&self, bot_id: &str, phase: &str, reason: Option<&str>) {
        let removed = {
            let mut streams = self.active_streams.lock().unwrap();
            streams.remove(bot_id)
        };
        let Some(stream) = removed else {
            return;
        };
        {
            let mut s2b = self.session_to_bot.lock().unwrap();
            if s2b.get(&stream.session_id).is_some_and(|b| b == bot_id) {
                s2b.remove(&stream.session_id);
            }
        }
        if stream.react_added {
            if let Some(ref mid) = stream.target.reply_to_id {
                self.send_react_notification(
                    &stream.connector_id,
                    &stream.bot_id,
                    &stream.bot_name,
                    stream.target.channel_id.as_deref(),
                    mid,
                    "remove",
                );
            }
        }
        if !stream.finalized && stream.stream_enabled {
            self.send_stream_notification(&stream.connector_id, &stream, phase, None, None, reason);
        }
    }

    /// Finalize if the ignored event list covers the currently active stream's event.
    pub(super) fn finalize_stream_if_event_matches(&self, bot_id: &str, event_ids: &[&str], reason: &str) {
        let matches = {
            let streams = self.active_streams.lock().unwrap();
            streams
                .get(bot_id)
                .is_some_and(|s| event_ids.iter().any(|eid| *eid == s.event_id))
        };
        if matches {
            self.finalize_bot_stream(bot_id, "abort", Some(reason));
        }
    }

    /// Synchronously abort all active streaming cards and remove `Typing` reactions without
    /// spawning any background reconciliation tasks (used by `Engine::shutdown` and `on_bus_lagged`).
    pub(super) fn abort_all_active_streams(&self, reason: &str) {
        let bot_ids: Vec<String> = self.active_streams.lock().unwrap().keys().cloned().collect();
        for bid in bot_ids {
            self.finalize_bot_stream(&bid, "abort", Some(reason));
        }
    }

    /// Called by `yi-agentd` when `hub.bus` reports `RecvError::Lagged`: safely closes all active
    /// streams, clears `Typing` reactions, and coalesces a single-flight background reconciliation
    /// against `session.list` so missed `session.updated` / `session.removed` events never wedge
    /// Bots or Tasks.
    pub fn on_bus_lagged(&self) {
        self.abort_all_active_streams("Event stream lagged");
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(me) = self.me.upgrade() else {
            return;
        };
        // Single-flight coalescing: IDLE(0) -> RUNNING(1) spawns one worker; RUNNING(1) -> DIRTY(2)
        // schedules at most one trailing pass; DIRTY(2) stays coalesced.
        let mut cur = self.resync_state.load(Ordering::Acquire);
        loop {
            match cur {
                RESYNC_IDLE => {
                    match self.resync_state.compare_exchange_weak(
                        RESYNC_IDLE,
                        RESYNC_RUNNING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => cur = actual,
                    }
                }
                RESYNC_RUNNING => {
                    match self.resync_state.compare_exchange_weak(
                        RESYNC_RUNNING,
                        RESYNC_DIRTY,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(actual) => cur = actual,
                    }
                }
                _ => return,
            }
        }
        handle.spawn(async move {
            struct ResyncResetGuard {
                engine: Arc<Engine>,
                active: bool,
            }
            impl Drop for ResyncResetGuard {
                fn drop(&mut self) {
                    if self.active {
                        self.engine.resync_state.store(RESYNC_IDLE, Ordering::Release);
                    }
                }
            }
            let mut guard = ResyncResetGuard {
                engine: me.clone(),
                active: true,
            };
            loop {
                if me.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                me.resync_session_states().await;
                if me.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                match me.resync_state.compare_exchange(
                    RESYNC_RUNNING,
                    RESYNC_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        guard.active = false;
                        break;
                    }
                    Err(RESYNC_DIRTY) => {
                        me.resync_state.store(RESYNC_RUNNING, Ordering::Release);
                    }
                    Err(_) => {
                        break;
                    }
                }
            }
        });
    }

    /// Reconcile in-memory Bot runtime state (`status`, `compacting`, active turn context) and
    /// `task_busy` flags against live daemon `session.list`, triggering turn-end cleanup and
    /// inbox delivery for any Bot/Task whose session is no longer running or was removed.
    pub async fn resync_session_states(&self) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let Ok(list) = self.rpc("session.list", json!({})).await else {
            return;
        };
        let Some(sessions) = list.as_array() else {
            return;
        };
        let mut by_id: HashMap<&str, &Value> = HashMap::with_capacity(sessions.len());
        for s in sessions {
            if let Some(sid) = s["id"].as_str().filter(|id| !id.is_empty()) {
                by_id.insert(sid, s);
            }
        }

        // 1. Reconcile tracked Bots against live session snapshots.
        let mut bots_to_deliver: Vec<String> = Vec::new();
        for b in self.store.bots().unwrap_or_default() {
            let Some(ref sess) = b.session else {
                continue;
            };
            if let Some(info) = by_id.get(sess.session_id.as_str()) {
                let is_sending = self
                    .bots
                    .lock()
                    .unwrap()
                    .get(&b.config.id)
                    .is_some_and(|rt| rt.sending);
                if is_sending {
                    continue;
                }
                self.bot_updated(&b.config.id, info);
                let status = info["status"].as_str().unwrap_or("");
                if matches!(status, "idle" | "exited" | "error") {
                    bots_to_deliver.push(b.config.id);
                }
            } else {
                // Session missing from live daemon list (e.g. `session.removed` dropped during lag).
                let (should_deliver, ended_runs, ended_reviewing, ended_trust) = {
                    let mut bots = self.bots.lock().unwrap();
                    let Some(rt) = bots.get_mut(&b.config.id) else {
                        continue;
                    };
                    if rt.sending || rt.starting {
                        continue;
                    }
                    let was_running = matches!(
                        rt.status.as_deref(),
                        Some("running" | "waiting-permission" | "starting")
                    );
                    let had_stuck_state = was_running || rt.compacting || rt.status.is_some();
                    rt.status = None;
                    rt.compacting = false;
                    let mut ended_runs = vec![];
                    let mut ended_reviewing = vec![];
                    let mut ended_trust = None;
                    if was_running {
                        ended_trust = Some(rt.turn_trust);
                        rt.turn_events.clear();
                        rt.turn_trust = super::TurnTrust::Owner;
                        rt.turn_workspaces.clear();
                        rt.turn_rule_policy = None;
                        rt.turn_allowed_task_modes.clear();
                        rt.turn_connector_offers = 0;
                        rt.turn_look_around = false;
                        ended_runs = std::mem::take(&mut rt.turn_runs);
                        ended_reviewing = std::mem::take(&mut rt.turn_reviewing);
                    }
                    let has_wake = rt.inbox.iter().any(|i| i.wake);
                    (had_stuck_state || has_wake, ended_runs, ended_reviewing, ended_trust)
                };
                if let Some(trust) = ended_trust {
                    self.reconcile_bot_memory_after_turn(&b.config.id, trust);
                }
                for rid in ended_runs {
                    if let Ok(mut r) = self.store.run(&rid) {
                        if r.state == "running" {
                            r.state = "done".into();
                            r.ended_at = Some(now_ms());
                            let _ = self.store.save_run(&r);
                        }
                    }
                }
                if !ended_reviewing.is_empty() {
                    let me = self.arc();
                    tokio::spawn(async move {
                        for tid in ended_reviewing {
                            let _ = me.promote_reviewing_to_ready(&tid, false, None).await;
                        }
                    });
                }
                if should_deliver {
                    bots_to_deliver.push(b.config.id);
                }
            }
        }

        // 2. Reconcile active tasks and clear any stale `task_busy` entries.
        let mut seen_tasks: HashSet<String> = HashSet::new();
        for t in self.store.active_tasks().unwrap_or_default() {
            seen_tasks.insert(t.id.clone());
            match t.session_id.as_deref().and_then(|sid| by_id.get(sid)) {
                Some(info) => self.task_updated(&t.id, info),
                None => {
                    let is_starting = self.starting_tasks.lock().unwrap().contains_key(&t.id);
                    if !is_starting {
                        self.task_busy.lock().unwrap().remove(&t.id);
                    }
                }
            }
        }
        let tracked_busy: Vec<String> = self
            .task_busy
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(tid, &busy)| busy.then_some(tid.clone()))
            .collect();
        for tid in tracked_busy {
            if seen_tasks.contains(&tid) {
                continue;
            }
            match self.store.task(&tid) {
                Ok(t) if t.state.is_active() => {
                    match t.session_id.as_deref().and_then(|sid| by_id.get(sid)) {
                        Some(info) => self.task_updated(&t.id, info),
                        None => {
                            let is_starting = self.starting_tasks.lock().unwrap().contains_key(&t.id);
                            if !is_starting {
                                self.task_busy.lock().unwrap().remove(&t.id);
                            }
                        }
                    }
                }
                _ => {
                    self.task_busy.lock().unwrap().remove(&tid);
                }
            }
        }

        // 3. Deterministically trigger inbox delivery for Bots reconciled to a non-running state.
        for bid in bots_to_deliver {
            if self.shutting_down.load(Ordering::Acquire) {
                break;
            }
            self.deliver(&bid).await;
        }
    }

    /// Connector-initiated `stream/abort`: verifies connector binding scope, Owner identity,
    /// and strict connector ownership (`active.connector_id == connector_id`), then interrupts session.
    pub async fn ycp_stream_abort(&self, connector_id: &str, p: StreamAbortParams) -> Result<Value> {
        let Ok(Some(binding)) = self.store.binding(connector_id, &p.bot_id) else {
            return Ok(json!({ "status": "forbidden" }));
        };
        let has_scope = binding.enabled
            && binding
                .scopes
                .iter()
                .any(|s| s == "outbox:write" || s == "interactions:resolve");
        if !has_scope {
            return Ok(json!({ "status": "forbidden" }));
        }
        let Ok(bot_row) = self.store.bot(&p.bot_id) else {
            return Ok(json!({ "status": "not_found" }));
        };
        if !bot_row.config.is_owner_sender(connector_id, &p.actor.id) {
            return Ok(json!({ "status": "forbidden" }));
        }

        let aborted: Option<ActiveStream> = {
            let mut streams = self.active_streams.lock().unwrap();
            let matched = streams.get(&p.bot_id).is_some_and(|active| {
                active.stream_id == p.stream_id
                    && active.connector_id == connector_id
                    && !active.finalized
            });
            if !matched {
                None
            } else {
                let mut st = streams.remove(&p.bot_id).unwrap();
                st.finalized = true;
                Some(st)
            }
        };

        let Some(stream) = aborted else {
            return Ok(json!({ "status": "not_found" }));
        };

        {
            let mut s2b = self.session_to_bot.lock().unwrap();
            if s2b.get(&stream.session_id).is_some_and(|b| b == &p.bot_id) {
                s2b.remove(&stream.session_id);
            }
        }

        if stream.react_added {
            if let Some(ref mid) = stream.target.reply_to_id {
                self.send_react_notification(
                    &stream.connector_id,
                    &stream.bot_id,
                    &stream.bot_name,
                    stream.target.channel_id.as_deref(),
                    mid,
                    "remove",
                );
            }
        }
        let reason = p.reason.as_deref().unwrap_or("Stopped by owner");
        if stream.stream_enabled {
            self.send_stream_notification(&stream.connector_id, &stream, "abort", None, None, Some(reason));
        }

        let _ = self
            .rpc("session.interrupt", json!({ "sessionId": stream.session_id }))
            .await;

        Ok(json!({ "status": "aborted" }))
    }
}
