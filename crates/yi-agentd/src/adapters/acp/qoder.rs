use super::{flush_plain, Pending, Seg, State, ToolState};
use crate::hub::Emitter;
use crate::util::now_ms;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use yi_proto::*;

/// Per-process Qoder state owned exclusively by `QoderDialect`.
#[derive(Default)]
pub(super) struct QoderState {
    pub(super) config_dir: Option<PathBuf>,
    /// Advertised by `initialize` (`agentCapabilities._meta.qoder.promptQueueing == true`).
    pub(super) prompt_queueing: bool,
    /// Qoder <= 1.1.80 absorbs a concurrent mid-turn `session/prompt` without resolving its RPC id.
    pub(super) orphan_grace: Option<QoderOrphanGrace>,
    /// Concurrent Qoder prompt ids retired by `qoder_orphan_settle`.
    pub(super) orphaned_prompts: HashSet<u64>,
    /// Qoder: a background-task wakeup still streaming after the prompt returned.
    pub(super) wake: Option<QoderWake>,
    /// Subagent (`Agent` / `Task`) tool calls still running in the foreground.
    pub(super) subagents: HashSet<String>,
    /// Tool calls started by subagents, hidden along with their updates.
    pub(super) hidden: HashSet<String>,
    pub(super) seen_usage: HashMap<String, Usage>,
    pub(super) usage_seeded: bool,
}

impl QoderState {
    pub(super) fn end_subagents(&mut self) {
        self.subagents.clear();
        self.hidden.clear();
    }

    pub(super) fn resume_wake_after_approval(&mut self) {
        if let Some(w) = self.wake.as_mut() {
            w.last = now_ms();
            w.trailing_text = false;
        }
    }
}

/// A Qoder wakeup that ends on a reply with nothing left open settles after this much silence.
pub(super) const QODER_WAKE_REPLY_QUIET_MS: i64 = 5_000;
/// Fallback silence before closing a Qoder wakeup that stopped mid-work.
pub(super) const QODER_WAKE_QUIET_MS: i64 = 45_000;
/// Grace window after an earlier Qoder prompt returns `end_turn` while a concurrent mid-turn prompt id is pending.
pub(super) const QODER_ORPHAN_PROMPT_GRACE_MS: i64 = 2_000;
/// A wakeup tool call that never reports a terminal status blocks settling only this long.
pub(super) const QODER_WAKE_OPEN_TOOL_CAP_MS: i64 = 120_000;

pub(super) struct QoderOrphanGrace {
    pub(super) since: i64,
    pub(super) stop_reason: Option<String>,
}

/// Cancel `orphan_grace` if Qoder streams new activity after the first prompt returned.
pub(super) fn qoder_orphan_touch(qs: &mut QoderState, st: &State, u: &Value) {
    if qs.orphan_grace.is_none() || st.loading {
        return;
    }
    let kind = u["sessionUpdate"].as_str().unwrap_or("");
    let active = match kind {
        "agent_message_chunk" | "agent_thought_chunk" | "tool_call" => true,
        "tool_call_update" => {
            let terminal = matches!(u["status"].as_str(), Some("completed" | "failed"));
            let known = st.tools.contains_key(u["toolCallId"].as_str().unwrap_or(""));
            !(terminal && known)
        }
        _ => false,
    };
    if active {
        qs.orphan_grace = None;
    }
}

fn retire_orphan_prompts(qs: &mut QoderState, st: &mut State) {
    let orphan_ids: Vec<u64> = st
        .pending
        .iter()
        .filter_map(|(&id, k)| matches!(k, Pending::Prompt).then_some(id))
        .collect();
    for id in orphan_ids {
        st.pending.remove(&id);
        st.concurrent_prompts.remove(&id);
        qs.orphaned_prompts.insert(id);
    }
}

pub(super) fn qoder_orphan_settle(qs: &mut QoderState, st: &mut State, em: &Emitter) -> bool {
    let Some(g) = qs.orphan_grace.as_ref() else {
        return false;
    };
    if !st.prompting {
        qs.orphan_grace = None;
        return false;
    }
    if !st.perms.is_empty() || !st.elicits.is_empty() {
        return false;
    }
    if now_ms() - g.since < QODER_ORPHAN_PROMPT_GRACE_MS {
        return false;
    }
    let g = qs.orphan_grace.take().unwrap();
    retire_orphan_prompts(qs, st);
    st.prompting = false;
    qs.end_subagents();
    flush_plain(st, em);
    sync_qoder_usage(qs, st, em);
    if let Some(p) = st.session_id.as_deref().and_then(qoder_context) {
        em.context(p);
    }
    if !st.deferred_steers.is_empty() {
        for (seq, p) in std::mem::take(&mut st.deferred_steers) {
            st.insert_queued(seq, p);
        }
    }
    if st.queue.is_empty() {
        em.event(EventBody::TurnEnd {
            stop_reason: g.stop_reason,
            model: None,
        });
    }
    true
}

pub(super) fn qoder_interrupt_orphan_grace(qs: &mut QoderState, st: &mut State, em: &Emitter) -> bool {
    if qs.orphan_grace.take().is_none() {
        return false;
    }
    retire_orphan_prompts(qs, st);
    st.prompting = false;
    qs.end_subagents();
    flush_plain(st, em);
    st.clear_queue();
    em.event(EventBody::TurnEnd {
        stop_reason: Some("cancelled".into()),
        model: None,
    });
    true
}

pub(super) fn qoder_orphaned_prompt_settled(
    qs: &mut QoderState,
    st: &mut State,
    em: &Emitter,
    id: u64,
) -> bool {
    if !qs.orphaned_prompts.remove(&id) {
        return false;
    }
    if qs.wake.is_some() {
        flush_plain(st, em);
        sync_qoder_usage(qs, st, em);
        if let Some(p) = st.session_id.as_deref().and_then(qoder_context) {
            em.context(p);
        }
        if em.end_wake_turn() {
            qs.wake = None;
            qs.end_subagents();
            em.watch_active(false);
        }
    }
    true
}

pub(super) struct QoderWake {
    pub(super) last: i64,
    pub(super) trailing_text: bool,
    pub(super) pre_open: HashSet<String>,
}

pub(super) fn qoder_wake_touch(qs: &mut QoderState, st: &State, em: &Emitter, u: &Value) {
    if qs.config_dir.is_none() || st.prompting || st.loading || st.session_id.is_none() {
        return;
    }
    let kind = u["sessionUpdate"].as_str().unwrap_or("");
    let trailing_text = match kind {
        "agent_message_chunk" => true,
        "agent_thought_chunk" | "tool_call" => false,
        "tool_call_update" => {
            let terminal = matches!(u["status"].as_str(), Some("completed" | "failed"));
            let known = st.tools.contains_key(u["toolCallId"].as_str().unwrap_or(""));
            if terminal && known && qs.wake.is_none() {
                return;
            }
            false
        }
        _ => return,
    };
    if qs.wake.is_none() {
        em.status(SessionStatus::Running, None);
        em.watch_active(true);
        let pre_open = st
            .tools
            .iter()
            .filter(|(_, t)| !t.done)
            .map(|(id, _)| id.clone())
            .collect();
        qs.wake = Some(QoderWake {
            last: now_ms(),
            trailing_text,
            pre_open,
        });
    } else if let Some(w) = qs.wake.as_mut() {
        w.last = now_ms();
        w.trailing_text = trailing_text;
    }
}

pub(super) fn qoder_wake_settle(qs: &mut QoderState, st: &mut State, em: &Emitter) {
    let Some(w) = qs.wake.as_ref() else { return };
    let (last, trailing_text) = (w.last, w.trailing_text);
    let pre_open = &w.pre_open;
    if st.prompting || !st.queue.is_empty() {
        return;
    }
    if !st.perms.is_empty() || !st.elicits.is_empty() {
        return;
    }
    let open = st.tools.iter().any(|(id, t)| !t.done && !pre_open.contains(id));
    let elapsed = now_ms() - last;
    if open && elapsed < QODER_WAKE_OPEN_TOOL_CAP_MS {
        return;
    }
    let quiet = if trailing_text {
        QODER_WAKE_REPLY_QUIET_MS
    } else {
        QODER_WAKE_QUIET_MS
    };
    if elapsed < quiet {
        return;
    }
    flush_plain(st, em);
    sync_qoder_usage(qs, st, em);
    if !em.end_wake_turn() {
        return;
    }
    qs.wake = None;
    qs.end_subagents();
    em.watch_active(false);
}

pub(super) fn qoder_context(sid: &str) -> Option<f64> {
    let path = crate::history::find_qoder_file(sid)?;
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines().rev() {
        if !line.contains("\"context_usage_ratio\"") {
            continue;
        }
        let v: Value = serde_json::from_str(line).ok()?;
        if let Some(r) = v["message"]["usage"]["context_usage_ratio"]
            .as_f64()
            .filter(|r| *r > 0.0)
        {
            return Some(r * 100.0);
        }
    }
    None
}

pub(super) fn diff_session_usage(
    seen: &mut HashMap<String, Usage>,
    latest: HashMap<String, Usage>,
) -> Option<Usage> {
    let mut delta = Usage::default();
    let mut any = false;
    for (k, u) in latest {
        let prev = seen.get(&k).cloned().unwrap_or_default();
        let di = u.input_tokens.saturating_sub(prev.input_tokens);
        let do_ = u.output_tokens.saturating_sub(prev.output_tokens);
        let dcr = u.cache_read_tokens.saturating_sub(prev.cache_read_tokens);
        let dcw = u.cache_write_tokens.saturating_sub(prev.cache_write_tokens);
        let dc = if u.credits > prev.credits {
            u.credits - prev.credits
        } else {
            0.0
        };
        if di > 0 || do_ > 0 || dcr > 0 || dcw > 0 || dc > 0.0 {
            delta.input_tokens += di;
            delta.output_tokens += do_;
            delta.cache_read_tokens += dcr;
            delta.cache_write_tokens += dcw;
            delta.credits += dc;
            any = true;
        }
        seen.insert(k, u);
    }
    any.then_some(delta)
}

fn find_qoder_session_file(config_dir: Option<&Path>, sid: &str) -> Option<PathBuf> {
    if let Some(dir) = config_dir {
        if let Some(p) = crate::history::find_jsonl_by_stem(&dir.join("projects"), sid) {
            return Some(p);
        }
    }
    crate::history::find_qoder_file(sid)
}

pub(super) fn seed_qoder_usage(qs: &mut QoderState, st: &State) {
    qs.usage_seeded = true;
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let Some(path) = find_qoder_session_file(qs.config_dir.as_deref(), sid) else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    qs.seen_usage = crate::agents::qoder::stats::session_usage(&text);
}

pub(super) fn sync_qoder_usage(qs: &mut QoderState, st: &State, em: &Emitter) {
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let Some(path) = find_qoder_session_file(qs.config_dir.as_deref(), sid) else {
        qs.usage_seeded = true;
        return;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let latest = crate::agents::qoder::stats::session_usage(&text);
    if !qs.usage_seeded {
        qs.usage_seeded = true;
        if st.resumed {
            qs.seen_usage = latest;
            return;
        }
    }
    if let Some(usage) = diff_session_usage(&mut qs.seen_usage, latest) {
        em.event(EventBody::Usage { usage });
    }
}

/// Qoder (`qodercli --acp`) ACP dialect owning all Qoder-specific state and its 1s settlement timer.
#[derive(Default)]
pub struct QoderDialect {
    pub(super) state: QoderState,
    tick: Option<tokio::time::Interval>,
}

impl QoderDialect {
    pub fn new() -> Self {
        Self::default()
    }
}

impl super::dialect::AcpDialect for QoderDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn acp_arg(&self) -> &'static str {
        "--acp"
    }

    fn display_name<'a>(&self, _spec: &'a crate::adapters::StartSpec) -> &'a str {
        "qoder"
    }

    fn init_state(&mut self, _st: &mut State, spec: &crate::adapters::StartSpec) {
        self.state.config_dir = Some(crate::adapters::qoder_tasks::config_dir(
            &spec.cwd,
            &spec.env,
            &spec.env_unset,
        ));
    }

    fn can_enqueue_steer(&self, _st: &State) -> bool {
        self.state.orphan_grace.is_none()
    }

    fn poll_background(
        &mut self,
        cx: &mut std::task::Context<'_>,
        st: &mut State,
        _spec: &crate::adapters::StartSpec,
        em: &Emitter,
    ) -> std::task::Poll<super::dialect::DialectBackgroundResult> {
        let active = (self.state.config_dir.is_some() || self.state.orphan_grace.is_some())
            && st.session_id.is_some()
            && !st.loading;
        if !active {
            return std::task::Poll::Pending;
        }
        let tick = self.tick.get_or_insert_with(|| {
            let mut iv = tokio::time::interval(std::time::Duration::from_secs(1));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            iv
        });
        while tick.poll_tick(cx).is_ready() {
            if let Some(dir) = &self.state.config_dir {
                em.sync_native_plan_dir(dir);
            }
            let drain = qoder_orphan_settle(&mut self.state, st, em);
            qoder_wake_settle(&mut self.state, st, em);
            if drain {
                return std::task::Poll::Ready(super::dialect::DialectBackgroundResult {
                    outbound: vec![],
                    drain_prompt: true,
                });
            }
        }
        std::task::Poll::Pending
    }

    fn on_prepare_prompt(
        &mut self,
        st: &mut State,
        em: &Emitter,
        _p: &crate::adapters::Prompt,
        _brain_dir_override: Option<&Path>,
    ) -> Option<Value> {
        self.state.orphan_grace = None;
        if self.state.wake.take().is_some() {
            flush_plain(st, em);
            em.watch_active(false);
            self.state.subagents.clear();
        }
        None
    }

    fn supports_mid_turn_steer(&self, _st: &State, _prompt: &crate::adapters::Prompt) -> bool {
        self.state.prompt_queueing
    }

    fn send_mid_turn_steer(
        &mut self,
        st: &mut State,
        em: &Emitter,
        sid: String,
        seq: u64,
        next: crate::adapters::Prompt,
    ) -> Option<Value> {
        self.state.orphan_grace = None;
        let blocks = super::build_prompt_blocks(st, em, &next, false);
        let req = st.req(
            Pending::Prompt,
            "session/prompt",
            json!({"sessionId": sid, "prompt": blocks}),
        );
        st.concurrent_prompts.insert(st.next_id, (seq, next));
        Some(req)
    }

    fn on_interrupt_prepare(
        &mut self,
        st: &mut State,
        em: &Emitter,
    ) -> super::dialect::DialectInterruptEffect {
        let qoder_wake = self.state.wake.is_some();
        let emitted = qoder_interrupt_orphan_grace(&mut self.state, st, em);
        super::dialect::DialectInterruptEffect {
            outbound: vec![],
            had_active_state: qoder_wake,
            had_clearing_steer: false,
            emitted_turn_end: emitted,
        }
    }

    fn on_interrupt_finish(&mut self, st: &mut State, em: &Emitter) {
        if self.state.wake.take().is_some() {
            self.state.end_subagents();
            flush_plain(st, em);
            em.watch_active(false);
            em.event(EventBody::TurnEnd {
                stop_reason: Some("cancelled".into()),
                model: None,
            });
        }
    }

    fn on_approval_answered(&mut self) {
        self.state.resume_wake_after_approval();
    }

    fn on_end_subagents(&mut self) {
        self.state.end_subagents();
    }

    fn login_command(&self) -> &'static str {
        "qodercli login"
    }

    fn on_init_result(&mut self, _st: &mut State, r: &Value, _http_mcp_ok: bool) {
        self.state.prompt_queueing =
            r["agentCapabilities"]["_meta"]["qoder"]["promptQueueing"].as_bool() == Some(true);
    }

    fn read_context_usage(&self, st: &State) -> Option<f64> {
        st.session_id.as_deref().and_then(qoder_context)
    }

    fn on_session_ready_usage(&mut self, st: &mut State, _em: &Emitter, is_new: bool) {
        if is_new {
            self.state.usage_seeded = true;
        } else {
            seed_qoder_usage(&mut self.state, st);
        }
    }

    fn on_concurrent_prompt_error(&mut self, _st: &mut State) {
        self.state.orphan_grace = Some(QoderOrphanGrace {
            since: now_ms(),
            stop_reason: Some("error".into()),
        });
    }

    fn on_prompt_final_error_cleanup(&mut self) {
        self.state.orphan_grace = None;
    }

    fn on_prompt_error(&mut self, st: &mut State, em: &Emitter, _out: &mut Vec<Value>) {
        sync_qoder_usage(&mut self.state, st, em);
    }

    fn on_concurrent_prompt_done(&mut self, st: &mut State, em: &Emitter, r: &Value) {
        sync_qoder_usage(&mut self.state, st, em);
        if let Some(p) = st.session_id.as_deref().and_then(qoder_context) {
            em.context(p);
        }
        self.state.orphan_grace = Some(QoderOrphanGrace {
            since: now_ms(),
            stop_reason: r["stopReason"].as_str().map(str::to_string),
        });
    }

    fn on_prompt_before_flush(&mut self, _st: &mut State, _em: &Emitter) {
        self.state.orphan_grace = None;
    }

    fn on_prompt_done_usage(
        &mut self,
        st: &mut State,
        _spec: &crate::adapters::StartSpec,
        em: &Emitter,
        _r: &Value,
    ) {
        sync_qoder_usage(&mut self.state, st, em);
    }

    fn on_other_rpc_settled(&mut self, st: &mut State, em: &Emitter, id: u64) -> bool {
        qoder_orphaned_prompt_settled(&mut self.state, st, em, id)
    }

    fn on_permission_pre(&mut self) {
        self.state.orphan_grace = None;
    }

    fn on_session_update_pre(&mut self, st: &mut State, em: &Emitter, params: &Value) -> bool {
        qoder_orphan_touch(&mut self.state, st, &params["update"]);
        qoder_wake_touch(&mut self.state, st, em, &params["update"]);
        false
    }

    fn on_chunk_pre(&mut self, _st: &State, seg: Seg, _text: &str) -> bool {
        !(seg != Seg::User && !self.state.subagents.is_empty())
    }

    fn is_tool_call_hidden(&self, id: &str) -> bool {
        self.state.hidden.contains(id)
    }

    fn on_tool_call_filter(
        &mut self,
        st: &State,
        known: bool,
        id: &str,
        _u: &Value,
        t: &ToolState,
    ) -> bool {
        let is_agent = matches!(t.name.as_str(), "Agent" | "Task");
        if !known && !st.loading && !is_agent && !self.state.subagents.is_empty() {
            self.state.hidden.insert(id.to_string());
            return false;
        }
        if is_agent && !t.done && !st.loading && t.input["run_in_background"] != json!(true) {
            self.state.subagents.insert(id.to_string());
        }
        true
    }

    fn on_tool_call_done(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
        id: &str,
        _status: &str,
        _command_text: bool,
        _u: &Value,
        _t: &ToolState,
        _output: &mut String,
        _is_error: &mut bool,
    ) -> bool {
        self.state.subagents.remove(id);
        false
    }

    fn on_plan_update(&mut self, em: &Emitter) -> bool {
        self.state
            .config_dir
            .as_ref()
            .is_some_and(|dir| em.sync_native_plan_dir(dir))
    }
}
