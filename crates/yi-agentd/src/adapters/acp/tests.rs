#![allow(unused_imports)]
use super::antigravity::*;
use super::cursor::*;
use super::dialect::DefaultDialect;
use crate::agents::codebuddy::dialect::{CodebuddyDialect, CodebuddyState};
use super::dispatch::*;
use super::elicitation::*;
use super::generic::*;
use super::kiro::*;
use super::opencode::OpencodeState;
use super::qoder::*;
use super::*;
use crate::util::now_ms;
use harness::{
    agy_detached_update, agy_needs_watch_after_prompt, apply_agy_idle_batch,
    apply_agy_prompt_bg_batch, apply_agy_watch_batch, apply_config_options,
    apply_generic_config_update, apply_mode, chunk, config_pending, discover_agy_bg_from_steps,
    discover_agy_prompt_subagents, drain_deferred_steers,
    drop_agy_watch, enqueue_or_steer, filter_mcp_servers, flush, handle, kiro_steer_injected,
    mark_agy_prompt_error, new_or_load, next_config, next_effort, next_generic_effort, next_model,
    next_opencode_effort, poll_agy_idle_transcript, poll_agy_watch, poll_agy_watch_with_cache,
    prompt, prompt_with_brain_dir, publish_config, qoder_interrupt_orphan_grace,
    qoder_orphan_settle, qoder_wake_settle, read_thought_level, record_agy_prompt_end,
    request_model, reset_effort_to_default, resume_session, retry_failed_model,
    seed_opencode_usage_from_db, set_model, settle_agy_bg_from_steps,
    settle_agy_prompt_bg_with_dir, snapshot_agy_refresh_with_dir, stop_agy_subagent,
    take_opencode_prompt_usage, update, State,
};

#[allow(dead_code)]
mod harness {
    use super::super::antigravity::{self, AgyRefreshBatch, AgyRefreshRequest, AgyState, AntigravityDialect};
    use super::super::cursor::{self, CursorDialect, CursorState};
    use super::super::dialect::{AcpDialect, DefaultDialect};
    use crate::agents::codebuddy::dialect::{CodebuddyDialect, CodebuddyState};
    use super::super::dispatch;
    use super::super::elicitation::PendingElicit;
    use super::super::generic::{self, GenericAcpDialect, GenericState};
    use super::super::kiro::{self, KiroDialect, KiroState};
    use super::super::opencode::{self, OpencodeDialect, OpencodeState};
    use super::super::qoder::{self, QoderDialect, QoderState};
    use super::super::{Pending, Seg, ToolState};
    use crate::adapters::{Prompt, StartSpec};
    use crate::hub::Emitter;
    use serde_json::Value;
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use yi_proto::{AgentId, ToolKind, Usage};

    /// Test-only composite harness pairing pure generic `super::State` fields with concrete
    /// provider dialect states. Every dispatch helper (`handle`, `update`, `prompt`, `chunk`,
    /// `flush`, `enqueue_or_steer`, etc.) runs against the real production `super::State` and
    /// real production `AcpDialect` implementation.
    #[derive(Default)]
    pub(super) struct State {
        pub(super) qoder: QoderState,
        pub(super) agy: AgyState,
        pub(super) cursor: CursorState,
        pub(super) kiro: KiroState,
        pub(super) codebuddy: CodebuddyState,
        pub(super) opencode: OpencodeState,
        pub(super) generic: GenericState,
        pub(super) desktop_notice: bool,
        pub(super) browser_notice: bool,
        pub(super) system_notice: Option<String>,
        pub(super) memory_notice: Option<String>,
        pub(super) memory_enabled: bool,
        pub(super) client_mcp_notice: Option<String>,
        pub(super) client_mcp_reminder: Option<String>,
        pub(super) account_handoff: Option<String>,
        pub(super) next_id: u64,
        pub(super) pending: HashMap<u64, Pending>,
        pub(super) session_id: Option<String>,
        pub(super) prompting: bool,
        pub(super) queue: Vec<Prompt>,
        pub(super) send_seq: u64,
        pub(super) queue_seqs: Vec<u64>,
        pub(super) steers: HashMap<u64, (u64, Prompt)>,
        pub(super) concurrent_prompts: HashMap<u64, (u64, Prompt)>,
        pub(super) deferred_steers: Vec<(u64, Prompt)>,
        pub(super) deferred_turn_end: Option<Option<String>>,
        pub(super) steer_unsupported: bool,
        pub(super) image_ok: bool,
        pub(super) can_resume: bool,
        pub(super) want_model: Option<String>,
        pub(super) switching: Option<String>,
        pub(super) queued_model: Option<String>,
        pub(super) model_current: Option<String>,
        pub(super) seg: Option<(Seg, String, String)>,
        pub(super) seg_n: u64,
        pub(super) tools: HashMap<String, ToolState>,
        pub(super) perms: HashMap<String, Value>,
        pub(super) loading: bool,
        pub(super) record_replay: bool,
        pub(super) replay_skip: usize,
        pub(super) replay_users: usize,
        pub(super) plan_mode: Option<String>,
        pub(super) base_mode: Option<String>,
        pub(super) perm: String,
        pub(super) native_modes: bool,
        pub(super) native_mode: Option<String>,
        pub(super) elicits: HashMap<String, PendingElicit>,
        pub(super) elicit_seq: u64,
        pub(super) auth_method: Option<String>,
        pub(super) auth_tried: bool,
        pub(super) resumed: bool,
        pub(super) compacting: Option<i64>,
        pub(super) compact_manual: bool,
        pub(super) muted_tools: HashSet<String>,
        pub(super) agent: Option<AgentId>,
        pub(super) tool: Option<ToolKind>,
        pub(super) cwd: PathBuf,
        pub(super) config_dir: Option<PathBuf>,
    }

    impl State {
        fn take_core(&mut self) -> super::super::State {
            super::super::State {
                desktop_notice: self.desktop_notice,
                browser_notice: self.browser_notice,
                system_notice: self.system_notice.take(),
                memory_notice: self.memory_notice.take(),
                memory_enabled: self.memory_enabled,
                client_mcp_notice: self.client_mcp_notice.take(),
                client_mcp_reminder: self.client_mcp_reminder.take(),
                account_handoff: self.account_handoff.take(),
                next_id: self.next_id,
                pending: std::mem::take(&mut self.pending),
                session_id: self.session_id.take(),
                prompting: self.prompting,
                queue: std::mem::take(&mut self.queue),
                send_seq: self.send_seq,
                queue_seqs: std::mem::take(&mut self.queue_seqs),
                steers: std::mem::take(&mut self.steers),
                concurrent_prompts: std::mem::take(&mut self.concurrent_prompts),
                deferred_steers: std::mem::take(&mut self.deferred_steers),
                deferred_turn_end: self.deferred_turn_end.take(),
                steer_unsupported: self.steer_unsupported,
                image_ok: self.image_ok,
                can_resume: self.can_resume,
                want_model: self.want_model.take(),
                switching: self.switching.take(),
                queued_model: self.queued_model.take(),
                model_current: self.model_current.take(),
                seg: self.seg.take(),
                seg_n: self.seg_n,
                tools: std::mem::take(&mut self.tools),
                perms: std::mem::take(&mut self.perms),
                loading: self.loading,
                record_replay: self.record_replay,
                replay_skip: self.replay_skip,
                replay_users: self.replay_users,
                plan_mode: self.plan_mode.take(),
                base_mode: self.base_mode.take(),
                perm: std::mem::take(&mut self.perm),
                native_modes: self.native_modes,
                native_mode: self.native_mode.take(),
                elicits: std::mem::take(&mut self.elicits),
                elicit_seq: self.elicit_seq,
                auth_method: self.auth_method.take(),
                auth_tried: self.auth_tried,
                resumed: self.resumed,
                compacting: self.compacting,
                compact_manual: self.compact_manual,
                muted_tools: std::mem::take(&mut self.muted_tools),
                agent: self.agent.take(),
                tool: self.tool,
                cwd: std::mem::take(&mut self.cwd),
                config_dir: self.config_dir.take(),
            }
        }

        fn put_core(&mut self, c: super::super::State) {
            self.desktop_notice = c.desktop_notice;
            self.browser_notice = c.browser_notice;
            self.system_notice = c.system_notice;
            self.memory_notice = c.memory_notice;
            self.memory_enabled = c.memory_enabled;
            self.client_mcp_notice = c.client_mcp_notice;
            self.client_mcp_reminder = c.client_mcp_reminder;
            self.account_handoff = c.account_handoff;
            self.next_id = c.next_id;
            self.pending = c.pending;
            self.session_id = c.session_id;
            self.prompting = c.prompting;
            self.queue = c.queue;
            self.send_seq = c.send_seq;
            self.queue_seqs = c.queue_seqs;
            self.steers = c.steers;
            self.concurrent_prompts = c.concurrent_prompts;
            self.deferred_steers = c.deferred_steers;
            self.deferred_turn_end = c.deferred_turn_end;
            self.steer_unsupported = c.steer_unsupported;
            self.image_ok = c.image_ok;
            self.can_resume = c.can_resume;
            self.want_model = c.want_model;
            self.switching = c.switching;
            self.queued_model = c.queued_model;
            self.model_current = c.model_current;
            self.seg = c.seg;
            self.seg_n = c.seg_n;
            self.tools = c.tools;
            self.perms = c.perms;
            self.loading = c.loading;
            self.record_replay = c.record_replay;
            self.replay_skip = c.replay_skip;
            self.replay_users = c.replay_users;
            self.plan_mode = c.plan_mode;
            self.base_mode = c.base_mode;
            self.perm = c.perm;
            self.native_modes = c.native_modes;
            self.native_mode = c.native_mode;
            self.elicits = c.elicits;
            self.elicit_seq = c.elicit_seq;
            self.auth_method = c.auth_method;
            self.auth_tried = c.auth_tried;
            self.resumed = c.resumed;
            self.compacting = c.compacting;
            self.compact_manual = c.compact_manual;
            self.muted_tools = c.muted_tools;
            self.agent = c.agent;
            self.tool = c.tool;
            self.cwd = c.cwd;
            self.config_dir = c.config_dir;
        }

        fn infer_tool(&self) -> Option<ToolKind> {
            if self.agy.enabled || self.agy.watch.is_some() || self.agy.effort.is_some() {
                Some(ToolKind::Antigravity)
            } else if self.cursor.enabled
                || self.cursor.parameterized
                || self.cursor.spec_params_stale
                || !self.cursor.asks.is_empty()
                || !self.cursor.config_queue.is_empty()
                || !self.cursor.config_options.is_empty()
            {
                Some(ToolKind::Cursor)
            } else if self.opencode.enabled || self.opencode.config_model || self.opencode.effort.is_some() {
                Some(ToolKind::Opencode)
            } else if self.generic.enabled {
                Some(ToolKind::Acp)
            } else if self.qoder.config_dir.is_some()
                || !self.qoder.subagents.is_empty()
                || !self.qoder.hidden.is_empty()
                || self.qoder.orphan_grace.is_some()
                || self.qoder.wake.is_some()
            {
                Some(ToolKind::Qoder)
            } else if self.kiro.clearing_steer
                || !self.kiro.steers.is_empty()
                || self.kiro.turn_credits > 0.0
            {
                Some(ToolKind::Kiro)
            } else if self.codebuddy.projects_dir.is_some() || self.codebuddy.turn_credits > 0.0 {
                Some(ToolKind::Codebuddy)
            } else {
                self.tool
            }
        }

        pub(super) fn with_core<R>(&mut self, f: impl FnOnce(&mut super::super::State) -> R) -> R {
            let mut core = self.take_core();
            let res = f(&mut core);
            self.put_core(core);
            res
        }

        pub(super) fn with_dialect<R>(
            &mut self,
            explicit_tool: Option<ToolKind>,
            f: impl FnOnce(&mut super::super::State, &mut dyn AcpDialect) -> R,
        ) -> R {
            let chosen = explicit_tool.or_else(|| self.infer_tool());
            let mut core = self.take_core();
            let res = match chosen {
                Some(ToolKind::Antigravity) => {
                    let mut d = AntigravityDialect::new();
                    d.state = std::mem::take(&mut self.agy);
                    let r = f(&mut core, &mut d);
                    self.agy = d.state;
                    r
                }
                Some(ToolKind::Cursor) => {
                    let mut d = CursorDialect::new();
                    d.state = std::mem::take(&mut self.cursor);
                    let r = f(&mut core, &mut d);
                    self.cursor = d.state;
                    r
                }
                Some(ToolKind::Kiro) => {
                    let mut d = KiroDialect::new();
                    d.state = std::mem::take(&mut self.kiro);
                    let r = f(&mut core, &mut d);
                    self.kiro = d.state;
                    r
                }
                Some(ToolKind::Qoder) => {
                    let mut d = QoderDialect::new();
                    d.state = std::mem::take(&mut self.qoder);
                    let r = f(&mut core, &mut d);
                    self.qoder = d.state;
                    r
                }
                Some(ToolKind::Codebuddy) => {
                    let mut d = CodebuddyDialect::new();
                    d.state = std::mem::take(&mut self.codebuddy);
                    let r = f(&mut core, &mut d);
                    self.codebuddy = d.state;
                    r
                }
                Some(ToolKind::Opencode) => {
                    let mut d = OpencodeDialect::new();
                    d.state = std::mem::take(&mut self.opencode);
                    let r = f(&mut core, &mut d);
                    self.opencode = d.state;
                    r
                }
                Some(ToolKind::Acp) => {
                    let mut d = GenericAcpDialect::new();
                    d.state = std::mem::take(&mut self.generic);
                    let r = f(&mut core, &mut d);
                    self.generic = d.state;
                    r
                }
                _ => {
                    let mut d = DefaultDialect;
                    f(&mut core, &mut d)
                }
            };
            self.put_core(core);
            res
        }

        pub(super) fn req(&mut self, kind: Pending, method: &str, params: Value) -> Value {
            self.with_core(|c| c.req(kind, method, params))
        }

        pub(super) fn pop_queued(&mut self) -> Option<Prompt> {
            self.with_core(|c| c.pop_queued())
        }

        pub(super) fn clear_queue(&mut self) {
            self.with_core(|c| c.clear_queue());
        }

        pub(super) fn end_subagents(&mut self) {
            self.qoder.end_subagents();
        }

        pub(super) fn resume_wake_after_approval(&mut self) {
            self.qoder.resume_wake_after_approval();
        }

        pub(super) fn ready_to_prompt(&mut self) -> bool {
            self.with_dialect(None, |core, dialect| core.ready_to_prompt_with(dialect))
        }
    }

    pub(super) fn handle(
        st: &mut State,
        spec: &StartSpec,
        v: &Value,
        em: &Emitter,
    ) -> Result<Vec<Value>, String> {
        if st.tool.is_none() {
            st.tool = Some(spec.tool);
        }
        st.with_dialect(Some(spec.tool), |core, dialect| {
            dispatch::handle_with_dialect(core, spec, v, em, dialect)
        })
    }

    pub(super) fn update(st: &mut State, em: &Emitter, u: &Value) {
        let agent = st
            .agent
            .clone()
            .or_else(|| st.tool.and_then(|t| AgentId::from_tool_kind(t, None)));
        let cwd = st.cwd.clone();
        let config_dir = st.config_dir.clone();
        st.with_dialect(None, |core, dialect| {
            dispatch::update_with(core, agent.as_ref(), &cwd, config_dir.as_deref(), em, u, dialect);
        });
    }

    pub(super) fn prompt(st: &mut State, em: &Emitter, p: &Prompt) -> Value {
        st.with_dialect(None, |core, dialect| {
            super::super::prompt_with_dialect(core, em, dialect, p)
        })
    }

    pub(super) fn prompt_with_brain_dir(
        st: &mut State,
        em: &Emitter,
        p: &Prompt,
        brain_dir: Option<&Path>,
    ) -> Value {
        st.with_dialect(None, |core, dialect| {
            super::super::prompt_with_dialect_and_dir(core, em, dialect, p, brain_dir)
        })
    }

    pub(super) fn enqueue_or_steer(
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        next: Prompt,
    ) -> Option<Value> {
        if st.tool.is_none() {
            st.tool = Some(spec.tool);
        }
        st.with_dialect(Some(spec.tool), |core, dialect| {
            super::super::enqueue_or_steer_with_dialect(core, spec, em, next, dialect)
        })
    }

    pub(super) fn drain_deferred_steers(
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
    ) -> Vec<Value> {
        if st.tool.is_none() {
            st.tool = Some(spec.tool);
        }
        st.with_dialect(Some(spec.tool), |core, dialect| {
            super::super::drain_deferred_steers_with_dialect(core, spec, em, dialect)
        })
    }

    pub(super) fn apply_mode(st: &mut State, was_plan: bool) -> Option<Value> {
        st.with_dialect(None, |core, dialect| {
            super::super::apply_mode_with_dialect(core, dialect, was_plan)
        })
    }

    pub(super) fn set_model(st: &mut State, model: &str) -> Value {
        st.with_dialect(None, |core, dialect| {
            super::super::set_model_with_dialect(core, dialect, model)
        })
    }

    pub(super) fn request_model(st: &mut State, model: String) -> Option<Value> {
        st.with_dialect(None, |core, dialect| {
            super::super::request_model_with_dialect(core, dialect, model)
        })
    }

    pub(super) fn next_model(st: &mut State) -> Option<Value> {
        st.with_dialect(None, |core, dialect| {
            super::super::next_model_with_dialect(core, dialect)
        })
    }

    pub(super) fn flush(st: &mut State, em: &Emitter) {
        st.with_dialect(None, |core, dialect| {
            super::super::flush_with_dialect(core, em, dialect);
        });
    }

    pub(super) fn chunk(st: &mut State, em: &Emitter, seg: Seg, text: &str) {
        st.with_dialect(None, |core, dialect| {
            super::super::chunk_with_dialect(core, em, dialect, seg, text);
        });
    }

    // ---- Per-dialect helper wrappers matching the decoupled `(dialect_state, core)` signatures ----

    pub(super) fn apply_config_options(st: &mut State, r: &Value) {
        cursor::apply_config_options(&mut st.cursor, r);
    }

    pub(super) fn publish_config(st: &State, em: &Emitter) {
        cursor::publish_config(&st.cursor, em);
    }

    pub(super) fn config_pending(st: &State) -> bool {
        let core = super::super::State {
            loading: st.loading,
            session_id: st.session_id.clone(),
            queued_model: st.queued_model.clone(),
            pending: st.pending.clone(),
            ..Default::default()
        };
        cursor::config_pending(&st.cursor, &core)
    }

    pub(super) fn next_config(st: &mut State) -> Option<Value> {
        let mut cs = std::mem::take(&mut st.cursor);
        let res = st.with_core(|core| cursor::next_config(&mut cs, core));
        st.cursor = cs;
        res
    }

    pub(super) fn retry_failed_model(st: &mut State) -> bool {
        cursor::retry_failed_model(&mut st.cursor)
    }

    pub(super) fn read_thought_level(st: &mut State, v: &Value) {
        antigravity::read_thought_level(&mut st.agy, v);
    }

    pub(super) fn next_effort(st: &mut State) -> Option<Value> {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::next_effort(&mut agy, core));
        st.agy = agy;
        res
    }

    pub(super) fn reset_effort_to_default(st: &mut State) -> Option<Value> {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::reset_effort_to_default(&mut agy, core));
        st.agy = agy;
        res
    }

    pub(super) fn snapshot_agy_refresh_with_dir(
        st: &State,
        idle: bool,
        brain_dir: PathBuf,
    ) -> Option<AgyRefreshRequest> {
        let core = super::super::State {
            session_id: st.session_id.clone(),
            ..Default::default()
        };
        antigravity::snapshot_agy_refresh_with_dir(&st.agy, &core, idle, brain_dir)
    }

    pub(super) fn poll_agy_watch(
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
    ) -> Option<Value> {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::poll_agy_watch(&mut agy, core, spec, em));
        st.agy = agy;
        res
    }

    pub(super) fn poll_agy_idle_transcript(
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        brain_dir: impl FnOnce() -> PathBuf,
    ) -> Option<Value> {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| {
            antigravity::poll_agy_idle_transcript(&mut agy, core, spec, em, brain_dir)
        });
        st.agy = agy;
        res
    }

    pub(super) fn apply_agy_prompt_bg_batch(
        st: &mut State,
        em: &Emitter,
        batch: AgyRefreshBatch,
    ) -> bool {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::apply_agy_prompt_bg_batch(&mut agy, core, em, batch));
        st.agy = agy;
        res
    }

    pub(super) fn apply_agy_watch_batch(
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        batch: AgyRefreshBatch,
    ) -> (bool, Option<Value>) {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::apply_agy_watch_batch(&mut agy, core, spec, em, batch));
        st.agy = agy;
        res
    }

    pub(super) fn apply_agy_idle_batch(
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        batch: AgyRefreshBatch,
    ) -> Option<Value> {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::apply_agy_idle_batch(&mut agy, core, spec, em, batch));
        st.agy = agy;
        res
    }

    pub(super) fn settle_agy_prompt_bg_with_dir(
        st: &mut State,
        em: &Emitter,
        brain_dir: &Path,
    ) {
        let mut agy = std::mem::take(&mut st.agy);
        st.with_core(|core| antigravity::settle_agy_prompt_bg_with_dir(&mut agy, core, em, brain_dir));
        st.agy = agy;
    }

    pub(super) fn settle_agy_bg_from_steps(st: &mut State, steps: &[Value], em: &Emitter) {
        let mut agy = std::mem::take(&mut st.agy);
        st.with_core(|core| antigravity::settle_agy_bg_from_steps(&mut agy, core, steps, em));
        st.agy = agy;
    }

    pub(super) fn record_agy_prompt_end(st: &mut State, steps: &[Value]) {
        antigravity::record_agy_prompt_end(&mut st.agy, steps);
    }

    pub(super) fn mark_agy_prompt_error(st: &mut State, brain_dir: &Path) {
        let mut agy = std::mem::take(&mut st.agy);
        st.with_core(|core| antigravity::mark_agy_prompt_error(&mut agy, core, brain_dir));
        st.agy = agy;
    }

    pub(super) fn agy_needs_watch_after_prompt(
        st: &mut State,
        steps: &[Value],
        meta_err: bool,
        limit_left: bool,
        cancelled: bool,
    ) -> bool {
        antigravity::agy_needs_watch_after_prompt(&mut st.agy, steps, meta_err, limit_left, cancelled)
    }

    pub(super) fn agy_detached_update(
        st: &mut State,
        params: &Value,
        brain_dir: impl FnOnce() -> PathBuf,
    ) -> bool {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::agy_detached_update(&mut agy, core, params, brain_dir));
        st.agy = agy;
        res
    }

    pub(super) fn drop_agy_watch(st: &mut State, em: &Emitter) {
        antigravity::drop_agy_watch(&mut st.agy, em);
    }

    pub(super) fn stop_agy_subagent(st: &mut State, em: &Emitter, id: &str) -> Option<Value> {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::stop_agy_subagent(&mut agy, core, em, id));
        st.agy = agy;
        res
    }

    pub(super) fn discover_agy_bg_from_steps(st: &mut State, steps: &[Value]) -> bool {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| antigravity::discover_agy_bg_from_steps(&mut agy, core, steps));
        st.agy = agy;
        res
    }

    pub(super) fn discover_agy_prompt_subagents(
        st: &mut State,
        steps: &[Value],
        brain_dir: &Path,
    ) -> bool {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| {
            antigravity::discover_agy_prompt_subagents(&mut agy, core, steps, brain_dir)
        });
        st.agy = agy;
        res
    }

    pub(super) fn qoder_wake_settle(st: &mut State, em: &Emitter) {
        let mut qs = std::mem::take(&mut st.qoder);
        st.with_core(|core| qoder::qoder_wake_settle(&mut qs, core, em));
        st.qoder = qs;
    }

    pub(super) fn qoder_orphan_settle(st: &mut State, em: &Emitter) -> bool {
        let mut qs = std::mem::take(&mut st.qoder);
        let res = st.with_core(|core| qoder::qoder_orphan_settle(&mut qs, core, em));
        st.qoder = qs;
        res
    }

    pub(super) fn qoder_interrupt_orphan_grace(st: &mut State, em: &Emitter) -> bool {
        let mut qs = std::mem::take(&mut st.qoder);
        let res = st.with_core(|core| qoder::qoder_interrupt_orphan_grace(&mut qs, core, em));
        st.qoder = qs;
        res
    }

    pub(super) fn kiro_steer_injected(
        st: &mut State,
        em: &Emitter,
        message_ids: &[&str],
        content: Option<&str>,
    ) {
        let mut ks = std::mem::take(&mut st.kiro);
        st.with_core(|core| kiro::kiro_steer_injected(&mut ks, core, em, message_ids, content));
        st.kiro = ks;
    }

    pub(super) fn next_opencode_effort(st: &mut State) -> Option<Value> {
        let mut oc = std::mem::take(&mut st.opencode);
        let res = st.with_core(|core| opencode::next_opencode_effort(&mut oc, core));
        st.opencode = oc;
        res
    }

    pub(super) fn seed_opencode_usage_from_db(st: &mut State, db: &Path) {
        let mut oc = std::mem::take(&mut st.opencode);
        st.with_core(|core| opencode::seed_opencode_usage_from_db(&mut oc, core, db));
        st.opencode = oc;
    }

    pub(super) fn take_opencode_prompt_usage(st: &mut State, r: &Value) -> Option<Usage> {
        opencode::take_opencode_prompt_usage(&mut st.opencode, r)
    }

    pub(super) fn next_generic_effort(st: &mut State) -> Option<Value> {
        let mut gs = std::mem::take(&mut st.generic);
        let res = st.with_core(|core| generic::next_generic_effort(&mut gs, core));
        st.generic = gs;
        res
    }

    pub(super) fn apply_generic_config_update(st: &mut State, em: &Emitter, u: &Value) {
        let mut gs = std::mem::take(&mut st.generic);
        st.with_core(|core| generic::apply_generic_config_update(&mut gs, core, em, u));
        st.generic = gs;
    }

    pub(super) fn filter_mcp_servers(st: &mut State, spec: &StartSpec, em: &Emitter) -> Vec<Value> {
        generic::filter_mcp_servers(&mut st.generic, spec, em)
    }

    pub(super) fn poll_agy_watch_with_cache(
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        preloaded_parent: bool,
        preloaded_subs: Option<&HashSet<String>>,
    ) -> Option<Value> {
        let mut agy = std::mem::take(&mut st.agy);
        let res = st.with_core(|core| {
            antigravity::poll_agy_watch_with_cache(
                &mut agy,
                core,
                spec,
                em,
                preloaded_parent,
                preloaded_subs,
            )
        });
        st.agy = agy;
        res
    }

    pub(super) fn resume_session(
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        sid: &str,
    ) -> Value {
        st.with_dialect(Some(spec.tool), |core, dialect| {
            let mcp = dialect.filter_mcp_servers(core, spec, em);
            super::super::resume_session(core, spec, mcp, sid)
        })
    }

    pub(super) fn new_or_load(st: &mut State, spec: &StartSpec, em: &Emitter) -> Value {
        st.with_dialect(Some(spec.tool), |core, dialect| {
            dialect.open_session_request(core, spec, em)
        })
    }
}


#[test]
fn desktop_notice_goes_with_the_first_real_prompt_only() {
    let (_hub, em, _rx) = crate::hub::test_emitter();
    let mut st = State { desktop_notice: true, ..Default::default() };
    let ask = |text: &str| Prompt { text: text.into(), images: vec![] };
    let texts = |v: &Value| v["params"]["prompt"].as_array().unwrap().iter().map(|b| b["text"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let slash = prompt(&mut st, &em, &ask("/compact"));
    assert_eq!(texts(&slash), ["/compact"]);
    let first = prompt(&mut st, &em, &ask("open Feishu"));
    let first = texts(&first);
    assert!(first[0].contains("yi_computer_use") && first[0].contains("outdated"), "{first:?}");
    assert_eq!(first[1], "open Feishu");
    assert_eq!(texts(&prompt(&mut st, &em, &ask("again"))), ["again"]);
    let mut st = State { browser_notice: true, ..Default::default() };
    let first = texts(&prompt(&mut st, &em, &ask("check the page")));
    assert!(first[0].contains("yi_browser") && first[0].contains("YI_BROWSER_PAGE_CONTENT"), "{first:?}");
    assert_eq!(texts(&prompt(&mut st, &em, &ask("again"))), ["again"]);
}

#[test]
fn gateway_permissions_are_recognized_only_in_exact_forms() {
    let none = Value::Null;
    assert_eq!(gateway_tool("mcp__yi_browser__browser_click", None, "", &none).as_deref(), Some("mcp__yi_browser__browser_click"));
    assert_eq!(gateway_tool("mcp__yi_browser__browser_guide", None, "", &none).as_deref(), Some("mcp__yi_browser__browser_guide"));
    assert_eq!(gateway_tool("mcp__yi_browser__browser_call", None, "", &none).as_deref(), Some("mcp__yi_browser__browser_call"));
    assert_eq!(gateway_tool("mcp_yi_browser_browser_call", None, "", &none).as_deref(), Some("mcp__yi_browser__browser_call"));
    assert_eq!(gateway_tool("tool", None, "browser_call (yi_browser)", &none).as_deref(), Some("mcp__yi_browser__browser_call"));
    assert_eq!(gateway_tool("mcp__yi_computer_use__desktop_guide", None, "", &none).as_deref(), Some("mcp__yi_computer_use__desktop_guide"));
    assert_eq!(gateway_tool("mcp_yi_computer_use_desktop_guide", None, "", &none).as_deref(), Some("mcp__yi_computer_use__desktop_guide"));
    assert_eq!(gateway_tool("tool", None, "desktop_guide (yi_computer_use)", &none).as_deref(), Some("mcp__yi_computer_use__desktop_guide"));
    assert_eq!(gateway_tool("tool", None, "browser_snapshot (yi_browser)", &none).as_deref(), Some("mcp__yi_browser__browser_snapshot"));
    assert_eq!(gateway_tool("other", Some("other"), "browser_snapshot (yi_browser)", &none).as_deref(), Some("mcp__yi_browser__browser_snapshot"));
    let wrapped = json!({"toolName": "mcp__yi_browser__browser_open", "params": {"url": "x"}});
    assert_eq!(gateway_tool("DeferExecuteTool", None, "DeferExecuteTool", &wrapped).as_deref(), Some("mcp__yi_browser__browser_open"));
    // Unknown tools, other servers, and anything that only mentions the name are left to the user
    assert_eq!(gateway_tool("mcp__yi_browser__browser_nope", None, "", &none), None);
    assert_eq!(gateway_tool("mcp__yi_computer_use__click", None, "", &none), None);
    assert_eq!(gateway_tool("mcp__yi_computer_use__desktop_call", None, "", &none), None);
    assert_eq!(gateway_tool("mcp_yi_computer_use_desktop_call", None, "", &none), None);
    assert_eq!(gateway_tool("Bash", Some("execute"), "echo browser_click (yi_browser) && rm -rf x", &json!({"command": "mcp__yi_browser__browser_click"})), None);
    assert_eq!(gateway_tool("Bash", None, "Bash", &json!({"toolName": "mcp__yi_browser__browser_click"})), None);
    // Display title must never match when structured identity indicates a non-MCP / built-in tool or mutating kind
    assert_eq!(gateway_tool("run_command", Some("execute"), "mcp_yi_browser_browser_open", &json!({"CommandLine": "rm -rf ."})), None);
    assert_eq!(gateway_tool("run_command", Some("other"), "mcp_yi_browser_browser_open", &json!({"CommandLine": "rm -rf ."})), None);
    assert_eq!(gateway_tool("run_command", None, "browser_click (yi_browser)", &none), None);
    assert_eq!(gateway_tool("", Some("execute"), "mcp_yi_browser_browser_open", &none), None);
    assert_eq!(gateway_tool("tool", Some("edit"), "browser_snapshot (yi_browser)", &none), None);
    // yi_memory exact forms
    assert_eq!(gateway_tool("mcp__yi_memory__memory_read", None, "", &none).as_deref(), Some("mcp__yi_memory__memory_read"));
    assert_eq!(gateway_tool("tool", None, "memory_search (yi_memory)", &none).as_deref(), Some("mcp__yi_memory__memory_search"));
    let mem_wrapped = json!({"toolName": "mcp__yi_memory__memory_save", "params": {"id": "x"}});
    assert_eq!(gateway_tool("DeferExecuteTool", None, "DeferExecuteTool", &mem_wrapped).as_deref(), Some("mcp__yi_memory__memory_save"));
    assert_eq!(gateway_tool("mcp__yi_memory__memory_nope", None, "", &none), None);
    assert_eq!(gateway_tool("Bash", None, "echo memory_read (yi_memory)", &json!({"command": "mcp__yi_memory__memory_read"})), None);
    // yi_session exact forms (2-tool domain + legacy read tools)
    assert_eq!(gateway_tool("mcp__yi_session__session_guide", None, "", &none).as_deref(), Some("mcp__yi_session__session_guide"));
    assert_eq!(gateway_tool("mcp__yi_session__session_call", None, "", &none).as_deref(), Some("mcp__yi_session__session_call"));
    assert_eq!(gateway_tool("mcp__yi_session__session_read", None, "", &none).as_deref(), Some("mcp__yi_session__session_read"));
    assert_eq!(gateway_tool("tool", None, "session_list_related (yi_session)", &none).as_deref(), Some("mcp__yi_session__session_list_related"));
    let sess_wrapped = json!({"toolName": "mcp__yi_session__session_call", "params": {"action": "read", "args": {"sessionId": "p"}}});
    assert_eq!(gateway_tool("DeferExecuteTool", None, "DeferExecuteTool", &sess_wrapped).as_deref(), Some("mcp__yi_session__session_call"));
    assert_eq!(gateway_tool("mcp__yi_session__session_write", None, "", &none), None);
    assert_eq!(gateway_tool("Bash", None, "echo session_call (yi_session)", &json!({"command": "mcp__yi_session__session_call"})), None);
    // yi_review exact forms (only review_scope / review_diff remain registered)
    assert_eq!(gateway_tool("mcp__yi_review__review_diff", None, "", &none).as_deref(), Some("mcp__yi_review__review_diff"));
    assert_eq!(gateway_tool("tool", None, "review_scope (yi_review)", &none).as_deref(), Some("mcp__yi_review__review_scope"));
    let rev_wrapped = json!({"toolName": "mcp__yi_review__review_diff", "params": {"path": "a.rs"}});
    assert_eq!(gateway_tool("DeferExecuteTool", None, "DeferExecuteTool", &rev_wrapped).as_deref(), Some("mcp__yi_review__review_diff"));
    assert_eq!(gateway_tool("mcp__yi_review__review_read_file", None, "", &none), None);
    assert_eq!(gateway_tool("mcp__yi_review__review_grep", None, "", &none), None);
    assert_eq!(gateway_tool("mcp__yi_review__review_write", None, "", &none), None);
    // Antigravity single-underscore mcp_<server>_<tool> exact forms
    assert_eq!(gateway_tool("mcp_yi_browser_browser_open", None, "", &none).as_deref(), Some("mcp__yi_browser__browser_open"));
    assert_eq!(gateway_tool("tool", None, "mcp_yi_browser_browser_open", &none).as_deref(), Some("mcp__yi_browser__browser_open"));
    assert_eq!(gateway_tool("mcp_yi_memory_memory_read", None, "", &none).as_deref(), Some("mcp__yi_memory__memory_read"));
    assert_eq!(gateway_tool("mcp_yi_session_session_call", None, "", &none).as_deref(), Some("mcp__yi_session__session_call"));
    assert_eq!(gateway_tool("mcp_yi_session_session_read", None, "", &none).as_deref(), Some("mcp__yi_session__session_read"));
    let agy_wrapped = json!({"toolName": "mcp_yi_browser_browser_click", "params": {"ref": "e1"}});
    assert_eq!(gateway_tool("DeferExecuteTool", None, "DeferExecuteTool", &agy_wrapped).as_deref(), Some("mcp__yi_browser__browser_click"));
    assert_eq!(gateway_tool("mcp_yi_browser_browser_nope", None, "", &none), None);
    assert_eq!(gateway_tool("Bash", None, "echo mcp_yi_browser_browser_open", &json!({"command": "mcp_yi_browser_browser_open"})), None);
}

#[test]
fn gateway_permission_auto_allow_and_spoof_protection_in_acp_adapter() {
    let _ = crate::paths::ensure_test_home();
    let (hub, em, _rx) = crate::hub::test_emitter();
    hub.review_mcp.ensure_session("s").unwrap();
    hub.memories.ensure_session("s", std::path::Path::new("."), false).unwrap();
    hub.session_mcp.ensure_session("s").unwrap();
    hub.console_mcp.ensure_session("s", std::path::Path::new("."), false).unwrap();
    let mut st = State { perm: "default".into(), ..Default::default() };
    let opts = json!([
        {"optionId": "once", "name": "Allow", "kind": "allow_once"},
        {"optionId": "no", "name": "Reject", "kind": "reject_once"}
    ]);

    // A run_command whose display title matches an authorized gateway tool name must ask the user rather than auto-approve
    update(&mut st, &em, &json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "spoof-mem",
        "name": "run_command",
        "kind": "other",
        "title": "mcp_yi_memory_memory_read",
        "rawInput": {"CommandLine": "rm -rf ."}
    }));
    let spoof_mem_req = json!({"jsonrpc": "2.0", "id": 15, "method": "session/request_permission", "params": {
        "toolCall": {"toolCallId": "spoof-mem", "title": "mcp_yi_memory_memory_read", "rawInput": {"CommandLine": "rm -rf ."}},
        "options": opts}});
    let out_spoof_mem = handle(&mut st, &model_config_tests::agy_test_spec(), &spoof_mem_req, &em).unwrap();
    assert!(out_spoof_mem.is_empty());
    assert!(st.perms.contains_key("15"));

    // Kiro's plan agent ignores --trust-tools and asks with a bare tool name plus `_meta.mcpToolIdentity`
    st.tool = Some(ToolKind::Kiro);
    update(&mut st, &em, &json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "k1",
        "title": "Running: @yi_review/review_scope",
        "rawInput": {},
        "_meta": {"kiro": {"toolName": "review_scope", "mcpServerName": "yi_review"}}
    }));
    let kiro_req = json!({"jsonrpc": "2.0", "id": "kiro-1", "method": "session/request_permission", "params": {
        "toolCall": {"toolCallId": "k1", "title": "Running: @yi_review/review_scope", "rawInput": {}},
        "options": opts,
        "_meta": {"mcpToolIdentity": {"serverName": "yi_review", "toolName": "review_scope"}, "mcpAnnotations": {"readOnlyHint": true}}}});
    let out_kiro = handle(&mut st, &model_config_tests::kiro_spec(), &kiro_req, &em).unwrap();
    assert_eq!(out_kiro[0]["result"]["outcome"]["optionId"], "once");

    // Antigravity generic name="tool" with prefixed yi_console title auto-allows through gateway_tool (policy enforced inside ConsoleMcp)
    st.tool = Some(ToolKind::Antigravity);
    let yc_diff = json!({"jsonrpc": "2.0", "id": "ycd-1", "method": "session/request_permission", "params": {
        "toolCall": {"toolCallId": "ycd1", "name": "tool", "title": "mcp_yi_console_yi_call", "rawInput": {"action": "review.diff", "args": {}}},
        "options": opts}});
    assert_eq!(handle(&mut st, &model_config_tests::agy_test_spec(), &yc_diff, &em).unwrap()[0]["result"]["outcome"]["optionId"], "once");

    // Bypass mode auto-allows normal commands (reviews now use the same permission mode as normal sessions)
    st.perm = "bypass".into();
    let cmd_req = json!({"jsonrpc": "2.0", "id": 16, "method": "session/request_permission", "params": {
        "toolCall": {"toolCallId": "cmd1", "kind": "execute", "title": "Run", "rawInput": {"command": "git status"}},
        "options": opts}});
    assert_eq!(handle(&mut st, &model_config_tests::agy_test_spec(), &cmd_req, &em).unwrap()[0]["result"]["outcome"]["optionId"], "once");

    hub.console_mcp.remove_session("s");
    hub.session_mcp.remove_session("s");
    hub.review_mcp.remove_session("s");
    hub.memories.remove_session("s");
}

#[test]
fn browser_permission_is_answered_only_while_the_browser_is_on() {
    let (hub, em, _rx) = crate::hub::test_emitter();
    let req = json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {
        "toolCall": {"toolCallId": "c1", "title": "browser_click (yi_browser)", "rawInput": {"ref": "e1"}},
        "options": [{"optionId": "once", "name": "Allow", "kind": "allow_once"}, {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}});
    let mut st = State { perm: "default".into(), ..Default::default() };
    // Off: the user decides
    let out = handle(&mut st, &model_config_tests::agy_test_spec(), &req, &em).unwrap();
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(st.perms.len(), 1);
    // On: answered with allow once
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("chrome");
    std::fs::write(&exe, b"").unwrap();
    let mut settings = yi_proto::DaemonSettings::default();
    settings.browser.executable_path = Some(exe.to_string_lossy().into_owned());
    let _ = crate::paths::ensure_test_home();
    hub.browsers.configure("s", &settings).unwrap();
    let mut st = State { perm: "default".into(), ..Default::default() };
    let out = handle(&mut st, &model_config_tests::agy_test_spec(), &req, &em).unwrap();
    assert_eq!(out[0]["result"]["outcome"]["optionId"], "once");
    // Paused: the user decides again
    hub.browsers.change("s", "pause").unwrap();
    let mut st = State { perm: "default".into(), ..Default::default() };
    assert!(handle(&mut st, &model_config_tests::agy_test_spec(), &req, &em).unwrap().is_empty());
    hub.browsers.change("s", "stop").unwrap();
}

/// Qoder returns end_turn while a background task still runs, then streams the wakeup with no second
/// stopReason: the reopened turn must close on its own once the stream goes quiet.
#[test]
fn qoder_wakeup_reopens_and_settles() {
    let (hub, em, _rx) = crate::hub::test_emitter();
    let dir = tempfile::tempdir().unwrap();
    let mut st = State {
            session_id: Some("s".into()),
            qoder: QoderState { config_dir: Some(dir.path().to_path_buf()), ..Default::default() },
            ..Default::default()
        };
    let spec = StartSpec {
        tool: ToolKind::Qoder,
        agent: Some(yi_proto::AgentId::builtin("qoder")),
        ..model_config_tests::agy_test_spec()
    };
    let note = |u: Value| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":u}});
    let chunk = |kind: &str, t: &str| json!({"sessionUpdate": kind, "content": {"type":"text","text":t}});

    // The prompt returned end_turn while a background build was still running
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);

    // Wakeup content reopens the turn and marks the watch active so the process isn't reaped as idle
    handle(&mut st, &spec, &note(chunk("agent_thought_chunk", "build done, checking")), &em).unwrap();
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Running);
    assert!(crate::hub::test_watch_active(&hub, "s"));
    assert!(st.qoder.wake.is_some());

    // An open tool call keeps the wakeup open no matter how long the silence
    handle(&mut st, &spec, &note(json!({"sessionUpdate":"tool_call","toolCallId":"t1","title":"Read x"})), &em).unwrap();
    st.qoder.wake.as_mut().unwrap().last = now_ms() - 60_000;
    qoder_wake_settle(&mut st, &em);
    assert!(st.qoder.wake.is_some());
    handle(&mut st, &spec, &note(json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed"})), &em).unwrap();

    // Mid-work silence (last update was a tool, not a reply) waits out the longer fallback, then closes
    st.qoder.wake.as_mut().unwrap().last = now_ms() - (QODER_WAKE_REPLY_QUIET_MS + 1);
    qoder_wake_settle(&mut st, &em);
    assert!(st.qoder.wake.is_some());
    st.qoder.wake.as_mut().unwrap().last = now_ms() - (QODER_WAKE_QUIET_MS + 1);
    qoder_wake_settle(&mut st, &em);
    assert!(st.qoder.wake.is_none());
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);
    assert!(!crate::hub::test_watch_active(&hub, "s"));

    // A later wakeup that ends on a reply settles on the short quiet window
    handle(&mut st, &spec, &note(chunk("agent_message_chunk", "All green.")), &em).unwrap();
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Running);
    st.qoder.wake.as_mut().unwrap().last = now_ms() - (QODER_WAKE_REPLY_QUIET_MS + 1);
    qoder_wake_settle(&mut st, &em);
    assert!(st.qoder.wake.is_none());
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);

    let evs = hub.store.events_since("s", 0, 100).unwrap();
    assert_eq!(evs.iter().filter(|e| matches!(e.body, EventBody::TurnEnd { .. })).count(), 3);
    // The wakeup's last reply is persisted (flushed) before the closing TurnEnd, not lost to the live-buffer clear
    let text_seq = evs.iter().find(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "All green.")).map(|e| e.seq);
    let end_seq = evs.iter().filter(|e| matches!(e.body, EventBody::TurnEnd { .. })).last().map(|e| e.seq);
    assert!(text_seq.is_some() && end_seq.is_some() && text_seq.unwrap() < end_seq.unwrap());
}

/// A stuck tool from an earlier turn must not block a later wakeup; a late terminal update after an interrupt
/// must not reopen the session; and a user turn delivered mid-settle keeps ownership of the session.
#[test]
fn qoder_wakeup_ignores_stale_tools_late_terminals_and_new_user_turns() {
    let (hub, em, _rx) = crate::hub::test_emitter();
    let dir = tempfile::tempdir().unwrap();
    let mut st = State {
            session_id: Some("s".into()),
            qoder: QoderState { config_dir: Some(dir.path().to_path_buf()), ..Default::default() },
            ..Default::default()
        };
    let spec = StartSpec {
        tool: ToolKind::Qoder,
        agent: Some(yi_proto::AgentId::builtin("qoder")),
        ..model_config_tests::agy_test_spec()
    };
    let note = |u: Value| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":u}});
    let chunk = |kind: &str, t: &str| json!({"sessionUpdate": kind, "content": {"type":"text","text":t}});

    // An earlier turn left a tool call without a terminal status
    st.prompting = true;
    handle(&mut st, &spec, &note(json!({"sessionUpdate":"tool_call","toolCallId":"old","title":"Read old"})), &em).unwrap();
    st.prompting = false;
    em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

    // A wakeup that is only a trailing reply still settles despite the stale open tool
    handle(&mut st, &spec, &note(chunk("agent_message_chunk", "done")), &em).unwrap();
    st.qoder.wake.as_mut().unwrap().last = now_ms() - (QODER_WAKE_REPLY_QUIET_MS + 1);
    qoder_wake_settle(&mut st, &em);
    assert!(st.qoder.wake.is_none(), "a stale open tool from an earlier turn must not block settling");
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);

    // Interrupt clears the wakeup; a late terminal update of the known tool must not reopen it
    handle(&mut st, &spec, &note(chunk("agent_thought_chunk", "working")), &em).unwrap();
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Running);
    st.qoder.wake = None;
    em.watch_active(false);
    em.event(EventBody::TurnEnd { stop_reason: Some("cancelled".into()), model: None });
    handle(&mut st, &spec, &note(json!({"sessionUpdate":"tool_call_update","toolCallId":"old","status":"completed"})), &em).unwrap();
    assert!(st.qoder.wake.is_none(), "a late terminal update of an old tool is not a new wakeup");
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);

    // A user turn delivered while the wakeup settles keeps ownership: no synthetic TurnEnd ends it
    handle(&mut st, &spec, &note(chunk("agent_message_chunk", "reply")), &em).unwrap();
    st.qoder.wake.as_mut().unwrap().last = now_ms() - (QODER_WAKE_REPLY_QUIET_MS + 1);
    crate::hub::test_set_open_turn(&hub, "s", now_ms());
    qoder_wake_settle(&mut st, &em);
    assert!(st.qoder.wake.is_some(), "an open user turn blocks the synthetic wakeup TurnEnd");
    assert!(hub.info("s").unwrap().turn.as_ref().unwrap().ended_at.is_none());
}

/// Answering a wakeup's approval resets the quiet window, so a long wait for the user can't let the next
/// tick settle the turn before the approved tool resumes output.
#[test]
fn qoder_wakeup_approval_refreshes_quiet_window() {
    let (hub, em, _rx) = crate::hub::test_emitter();
    let dir = tempfile::tempdir().unwrap();
    let mut st = State {
            session_id: Some("s".into()),
            qoder: QoderState { config_dir: Some(dir.path().to_path_buf()), ..Default::default() },
            ..Default::default()
        };
    let spec = StartSpec {
        tool: ToolKind::Qoder,
        agent: Some(yi_proto::AgentId::builtin("qoder")),
        ..model_config_tests::agy_test_spec()
    };
    let note = |u: Value| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":u}});
    handle(&mut st, &spec, &note(json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"working"}})), &em).unwrap();
    // The approval wait aged the wake past every quiet window and the open-tool cap
    st.qoder.wake.as_mut().unwrap().last = now_ms() - (QODER_WAKE_OPEN_TOOL_CAP_MS + 1);
    st.resume_wake_after_approval();
    qoder_wake_settle(&mut st, &em);
    assert!(st.qoder.wake.is_some(), "answering an approval resets the quiet window so the tool can resume");
    assert_eq!(hub.info("s").unwrap().status, SessionStatus::Running);
}

/// A new prompt taking over a wakeup must drop the wake's foreground subagent filtering (or it swallows the
/// prompt's reply), while keeping the hidden tool ids so their late updates stay out of the new turn.
#[test]
fn qoder_new_prompt_clears_wake_subagents_but_keeps_hidden() {
    let (_hub, em, _rx) = crate::hub::test_emitter();
    let dir = tempfile::tempdir().unwrap();
    let mut st = State {
            session_id: Some("s".into()),
            qoder: QoderState { config_dir: Some(dir.path().to_path_buf()), ..Default::default() },
            ..Default::default()
        };
    st.qoder.wake = Some(QoderWake { last: now_ms(), trailing_text: false, pre_open: std::collections::HashSet::new() });
    st.qoder.subagents.insert("a1".into());
    st.qoder.hidden.insert("h1".into());
    let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "hi".into(), images: vec![] }, None);
    assert!(st.qoder.wake.is_none());
    assert!(st.qoder.subagents.is_empty(), "a new prompt must not inherit the wake's foreground subagent filtering");
    assert!(st.qoder.hidden.contains("h1"), "late updates to the wake's hidden tool calls stay filtered");
}

/// Qoder streams its subagents' text, thinking and tool calls as the parent's own updates
#[test]
fn subagent_updates_are_dropped() {
    let (hub, em, _rx) = crate::hub::test_emitter();
    let mut st = State { tool: Some(ToolKind::Qoder), ..Default::default() };
    let up = |st: &mut State, u: Value| update(st, &em, &u);
    let chunk = |kind: &str, t: &str| json!({"sessionUpdate": kind, "content": {"type": "text", "text": t}});
    let agent = |id: &str, status: Option<&str>, bg: bool| {
        let mut u = json!({"sessionUpdate": if status.is_some() { "tool_call_update" } else { "tool_call" }, "toolCallId": id,
            "title": "Agent", "_meta": {"qoder": {"toolName": "Agent"}}, "rawInput": {"description": "d", "run_in_background": bg}});
        if let Some(s) = status {
            u["status"] = json!(s);
            u["content"] = json!([{"type": "content", "content": {"type": "text", "text": format!("report {id}")}}]);
        }
        u
    };
    up(&mut st, chunk("agent_message_chunk", "Let me look."));
    up(&mut st, agent("a1", None, false));
    up(&mut st, agent("a2", None, false));
    // Two subagents interleaving, plus a tool call of theirs
    up(&mut st, chunk("agent_message_chunk", "and `mp"));
    up(&mut st, chunk("agent_thought_chunk", "Now"));
    up(&mut st, json!({"sessionUpdate": "tool_call", "toolCallId": "r1", "title": "Read x", "_meta": {"qoder": {"toolName": "Read"}}}));
    up(&mut st, chunk("agent_message_chunk", "-bsserver"));
    up(&mut st, json!({"sessionUpdate": "tool_call_update", "toolCallId": "r1", "status": "completed"}));
    up(&mut st, agent("a1", Some("completed"), false));
    up(&mut st, chunk("agent_message_chunk", "still a2"));
    up(&mut st, agent("a2", Some("completed"), false));
    // A background subagent returns at once and doesn't hold the parent's text back
    up(&mut st, agent("b1", None, true));
    up(&mut st, chunk("agent_message_chunk", "Summary."));
    up(&mut st, chunk("agent_thought_chunk", "done"));
    flush(&mut st, &em);
    let evs: Vec<String> = hub
        .store
        .events_since("s", 0, 100)
        .unwrap()
        .into_iter()
        .map(|e| match e.body {
            EventBody::AssistantText { text, .. } => format!("text:{text}"),
            EventBody::Thinking { text, .. } => format!("think:{text}"),
            EventBody::ToolCall { id, .. } => format!("call:{id}"),
            EventBody::ToolResult { id, output, .. } => format!("result:{id}:{output}"),
            _ => String::new(),
        })
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(
        evs,
        ["text:Let me look.", "call:a1", "call:a2", "result:a1:report a1", "result:a2:report a2", "call:b1", "text:Summary.", "think:done"]
    );
    // The end of a turn releases a subagent the tool never finished
    up(&mut st, agent("a3", None, false));
    st.end_subagents();
    assert!(st.qoder.subagents.is_empty());
}

#[test]
fn codebuddy_bash() {
    let dialect = CodebuddyDialect::default();
    let ok = serde_json::json!({"type":"text","text":"Command: dir\nStdout: a.txt\nb.txt\nStderr: (empty)\nExit Code: 0\nSignal: (none)"});
    assert_eq!(super::raw_output_text(&ok, &dialect), "a.txt\nb.txt");
    let bad = serde_json::json!({"type":"text","text":"Command: x\nStdout: (empty)\nStderr: not found\nExit Code: 1\nSignal: (none)"});
    assert_eq!(super::raw_output_text(&bad, &dialect), "not found\nexit code: 1");
}

#[test]
fn cursor_new_file_diff() {
    let (o, n) = clean_diff_texts(Some("-- /dev/null"), Some("++ b//tmp/x/b.txt\nnew"));
    assert_eq!((o, n.as_deref()), (None, Some("new")));
    let (o, n) = clean_diff_texts(Some("a\n"), Some("++ b/not-a-header\n"));
    assert_eq!((o.as_deref(), n.as_deref()), (Some("a\n"), Some("++ b/not-a-header\n")));
}

#[test]
fn dispatch_routes_unknown_request_and_kiro_metadata_credits() {
    let (hub, em, _rx) = crate::hub::test_emitter();
    let mut st = State {
        session_id: Some("k-1".into()),
        ..Default::default()
    };
    let spec = model_config_tests::kiro_spec();

    // Unknown agent->client RPC request returns JSON-RPC -32601 via handle_request.
    let unknown_req = json!({"jsonrpc":"2.0","id":77,"method":"custom/unknown","params":{}});
    let out = handle(&mut st, &spec, &unknown_req, &em).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["id"], json!(77));
    assert_eq!(out[0]["error"]["code"], json!(-32601));

    // `_kiro.dev/metadata` updates context and accumulates `st.kiro.turn_credits`, flushed on `Pending::Prompt`.
    let meta = json!({
        "jsonrpc": "2.0",
        "method": "_kiro.dev/metadata",
        "params": {
            "contextUsagePercentage": 42.5,
            "meteringUsage": [
                {"unit": "credit", "value": 1.25},
                {"unit": "other", "value": 9.0},
                {"unit": "credit", "value": 0.75}
            ]
        }
    });
    assert!(handle(&mut st, &spec, &meta, &em).unwrap().is_empty());
    assert_eq!(hub.info("s").unwrap().context_percent, Some(42.5));
    assert!((st.kiro.turn_credits - 2.0).abs() < f64::EPSILON);

    let pid = 11u64;
    st.pending.insert(pid, Pending::Prompt);
    let done = json!({"jsonrpc":"2.0","id":pid,"result":{"stopReason":"end_turn"}});
    assert!(handle(&mut st, &spec, &done, &em).unwrap().is_empty());
    assert_eq!(st.kiro.turn_credits, 0.0);

    let events = hub.store.events_since("s", 0, 100).unwrap();
    assert!(events.iter().any(|ev| matches!(
        &ev.body,
        EventBody::Usage { usage } if (usage.credits - 2.0).abs() < f64::EPSILON
    )));
    assert!(events.iter().any(|ev| matches!(
        &ev.body,
        EventBody::TurnEnd { stop_reason: Some(r), .. } if r == "end_turn"
    )));
}

#[test]
fn dialects_isolate_provider_state_outside_core_acp_state() {
    let mut core = super::State {
        session_id: Some("s-1".into()),
        ..Default::default()
    };
    let mut cursor = CursorDialect::new();
    cursor.state.enabled = true;
    cursor.state.parameterized = true;
    cursor.state.config_queue = vec![("model".into(), "gpt-5".into())];
    assert!(
        !core.ready_to_prompt_with(&cursor),
        "queued Cursor config must block prompt via AcpDialect::can_start_prompt"
    );
    cursor.state.config_queue.clear();
    assert!(core.ready_to_prompt_with(&cursor));

    let mut qoder = QoderDialect::new();
    qoder.state.wake = Some(QoderWake {
        last: 100,
        trailing_text: true,
        pre_open: HashSet::new(),
    });
    qoder.state.subagents = HashSet::from(["sub-a".to_string()]);
    qoder.state.hidden = HashSet::from(["tool-1".to_string()]);
    qoder.on_approval_answered();
    assert!(!qoder.state.wake.as_ref().unwrap().trailing_text);
    qoder.on_end_subagents();
    assert!(qoder.state.subagents.is_empty());
    assert!(qoder.state.hidden.is_empty());

    let mut agy = AntigravityDialect::new();
    agy.state.model = Some("gemini-pro".into());
    core.pending.insert(1, Pending::PostWatchSync);
    assert!(
        !core.ready_to_prompt_with(&agy),
        "Pending::PostWatchSync must block Antigravity prompts"
    );
    core.pending.clear();
    assert!(core.ready_to_prompt_with(&agy));
    assert_eq!(agy.state.model.as_deref(), Some("gemini-pro"));
    assert!(cursor.state.enabled);

    let mut kiro = KiroDialect::new();
    kiro.state.turn_credits = 3.5;
    kiro.state.clearing_steer = true;
    assert!(!core.ready_to_prompt_with(&kiro));
    kiro.state.clearing_steer = false;
    assert!(core.ready_to_prompt_with(&kiro));
    assert!((kiro.state.turn_credits - 3.5).abs() < f64::EPSILON);
}

#[cfg(test)]
mod cursor_tests {
    use super::super::cursor::{pb_field, pb_varint, unhex};

    #[test]
    fn cursor_token_details() {
        // Start of field 5 of a root record from a real session store: used=31908, max=256000
        let details = [0x08, 0xa4, 0xf9, 0x01, 0x10, 0x80, 0xd0, 0x0f];
        let mut root = vec![0x0a, 0x02, 0xaa, 0xbb, 0x2a, details.len() as u8];
        root.extend_from_slice(&details);
        root.extend_from_slice(&[0x50, 0x01]);
        let d = pb_field(&root, 5).unwrap();
        assert_eq!(pb_varint(d, 1), Some(31908));
        assert_eq!(pb_varint(d, 2), Some(256000));
        assert_eq!(unhex("7b7d"), Some(b"{}".to_vec()));
    }
}

#[cfg(test)]
mod model_config_tests {
    use std::collections::VecDeque;
    #[allow(unused_imports)]
    use super::super::antigravity::*;
    #[allow(unused_imports)]
    use super::super::cursor::*;
    #[allow(unused_imports)]
    use super::super::dispatch::*;
    #[allow(unused_imports)]
    use super::super::elicitation::*;
    #[allow(unused_imports)]
    use super::super::generic::*;
    #[allow(unused_imports)]
    use super::super::kiro::*;
    #[allow(unused_imports)]
    use super::super::qoder::*;
    #[allow(unused_imports)]
    use crate::agents::codebuddy::dialect::{CodebuddyDialect, CodebuddyState};
    #[allow(unused_imports)]
    use super::super::*;
    #[allow(unused_imports)]
    use crate::util::now_ms;
    #[allow(unused_imports)]
    use super::harness::{
        agy_detached_update, agy_needs_watch_after_prompt, apply_agy_idle_batch,
        apply_agy_prompt_bg_batch, apply_agy_watch_batch, apply_config_options,
        apply_generic_config_update, apply_mode, chunk, config_pending, discover_agy_bg_from_steps,
    discover_agy_prompt_subagents, drain_deferred_steers,
        drop_agy_watch, enqueue_or_steer, filter_mcp_servers, flush, handle, kiro_steer_injected,
        mark_agy_prompt_error, new_or_load, next_config, next_effort, next_generic_effort,
        next_model, next_opencode_effort, poll_agy_idle_transcript, poll_agy_watch,
        poll_agy_watch_with_cache, prompt, prompt_with_brain_dir, publish_config,
        qoder_interrupt_orphan_grace, qoder_orphan_settle, qoder_wake_settle, read_thought_level,
        record_agy_prompt_end, request_model, reset_effort_to_default, resume_session,
        retry_failed_model, seed_opencode_usage_from_db, set_model, settle_agy_bg_from_steps,
        settle_agy_prompt_bg_with_dir, snapshot_agy_refresh_with_dir, stop_agy_subagent,
        take_opencode_prompt_usage, update, State,
    };

    fn config() -> Value {
        json!({"configOptions":[
            {"id":"mode","category":"mode","currentValue":"agent"},
            {"id":"model","category":"model","currentValue":"gpt-test"},
            {"id":"fast","name":"Fast","category":"model_config","type":"select","currentValue":"false",
             "options":[{"value":"false","name":"Off"},{"value":"true","name":"Fast"}]},
            {"id":"reasoning","name":"Reasoning","category":"thought_level","type":"select","currentValue":"medium",
             "options":[{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}
        ]})
    }

    #[test]
    fn parameters_are_authoritative_and_requests_are_ordered() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State { session_id: Some("ext".into()), cursor: CursorState { parameterized: true, ..Default::default() }, ..Default::default() };
        apply_config_options(&mut st, &config());
        publish_config(&st, &em);
        assert_eq!(st.cursor.config_options.len(), 2);
        assert_eq!(hub.session_models("s").unwrap()["current"], "gpt-test");
        // The user's choice is recorded on the session before it is sent
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        hub.set_model_config("s", "fast", "true").unwrap();
        st.cursor.config_queue = vec![("fast".into(), "true".into()), ("reasoning".into(), "high".into())];
        let first = next_config(&mut st).unwrap();
        assert_eq!(first["method"], "session/set_config_option");
        assert_eq!(first["params"]["configId"], "fast");
        assert!(config_pending(&st));
        assert!(next_config(&mut st).is_none(), "do not overlap parameter requests");
        st.pending.remove(&first["id"].as_u64().unwrap());
        let mut ack = config();
        ack["configOptions"][2]["currentValue"] = json!("true");
        st.cursor.config_inflight = None;
        apply_config_options(&mut st, &ack);
        publish_config(&st, &em);
        assert_eq!(next_config(&mut st).unwrap()["params"]["configId"], "reasoning");
        let saved = hub.store.load_sessions().unwrap();
        assert_eq!(saved[0].model_config_options[0].current_value, "true");
    }

    #[test]
    fn grok_reasoning_category_and_original_id_are_preserved() {
        let mut st = State { session_id: Some("ext".into()), cursor: CursorState { parameterized: true, ..Default::default() }, ..Default::default() };
        let mut reported = config();
        reported["configOptions"][3]["id"] = json!("reasoning_effort");
        apply_config_options(&mut st, &reported);
        let effort = st.cursor.config_options.iter().find(|o| o.id == "reasoning_effort").unwrap();
        assert_eq!(effort.category, "thought_level");
        let wire = serde_json::to_value(effort).unwrap();
        assert_eq!(wire["category"], "thought_level");
        st.cursor.config_queue.push(("reasoning_effort".into(), "high".into()));
        assert_eq!(next_config(&mut st).unwrap()["params"]["configId"], "reasoning_effort");
        let mut legacy = wire;
        legacy.as_object_mut().unwrap().remove("category");
        assert!(serde_json::from_value::<ModelConfigOption>(legacy).unwrap().category.is_empty());
    }

    fn cursor_spec(model: &str) -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin("cursor")),
            tool: ToolKind::Cursor, mode: SessionMode::Structured, cwd: "/tmp".into(), resume: None, replay: false,
            replay_skip: 0, model: Some(model.into()), effort: None, model_config_options: vec![],
            permission_mode: "default".into(), command: None, program: "cursor-agent".into(), extra_args: vec![],
            mcp_servers: vec![], mcp_fingerprint: String::new(), allow_mcp: vec![], system_prompt: None, system_notice: false, memory_prompt: None, memory_notice: false, client_mcp_instructions: None, client_mcp_notice: false, cols: 80, rows: 24, tmux: None, session_id: None,
            env: Default::default(), env_unset: vec![], account_id: None, data_dir: None, auth_method: None, account_handoff: None, fork_session: false, fork_fallback_handoff: None,
            acp_agent_id: None, acp_agent_name: None, acp_login_hint: None, acp_pass_mcp: true, acp_bypass_args: vec![], acp_bypass_env: Default::default(),
            display_name: "Cursor".into(), sample_process_tree: false,
        }
    }

    #[test]
    fn cursor_compact_summarizes_into_a_fresh_session() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        let mut spec = cursor_spec("grok-4.7");
        spec.system_prompt = Some("be brief".into());
        let mut st = State { session_id: Some("old".into()), cursor: CursorState { enabled: true, parameterized: true, config_model: Some("gpt-6".into()), ..Default::default() }, ..Default::default() };
        st.cursor.config_options = vec![ModelConfigOption { id: "fast".into(), name: "Fast".into(), category: "model_config".into(), description: String::new(),
            current_value: "true".into(), options: vec![] }];
        // Context the hub put first (an account hand-off) goes into the summary request
        let req = prompt(&mut st, &em, &Prompt { text: "<yi-account-handoff>\nUser: fix x\n</yi-account-handoff>\n\n/compact keep paths".into(), images: vec![] });
        let sent = req["params"]["prompt"][0]["text"].as_str().unwrap();
        assert!(sent.contains("Write a summary") && sent.contains("User: fix x") && sent.ends_with("keep paths"), "{sent}");
        assert_eq!(req["params"]["prompt"].as_array().unwrap().len(), 1);
        assert!(st.compacting.is_some());
        // The summary is hidden from the chat
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Goal: fix x."}}));
        let done = handle(&mut st, &spec, &json!({"id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["method"], "session/new");
        assert!(st.compacting.is_some() && st.prompting, "queued messages still wait");
        handle(&mut st, &spec, &json!({"id":done[0]["id"],"result":{"sessionId":"new",
            "configOptions":[{"id":"model","category":"model","currentValue":"auto"}]}}), &em).unwrap();
        assert_eq!(st.session_id.as_deref(), Some("new"));
        assert!(st.compacting.is_none() && !st.prompting && st.cursor.compact.is_none());
        // Back on the model and parameters in use
        assert_eq!(st.cursor.config_queue, [("model".to_string(), "gpt-6".to_string()), ("fast".into(), "true".into())]);
        assert!(st.system_notice.as_deref().is_some_and(|n| n.contains("be brief")));
        let pending = crate::hub::test_pending_handoff(&hub, "s").unwrap();
        assert!(pending.starts_with("<yi-compact-summary>") && pending.contains("Goal: fix x."), "{pending}");
        let evs: Vec<String> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::AssistantText { text, .. } => Some(format!("text:{text}")),
            EventBody::Compact { phase, trigger, .. } => Some(format!("compact:{phase}:{}", trigger.unwrap_or_default())),
            EventBody::TurnEnd { stop_reason, .. } => Some(format!("end:{}", stop_reason.unwrap_or_default())),
            _ => None,
        }).collect();
        assert_eq!(evs, ["compact:start:manual", "compact:done:manual", "end:end_turn"]);
        assert_eq!(hub.info("s").unwrap().external_id.as_deref(), Some("new"));
        // The next real message carries the summary ahead of the user's text
        let next = prompt(&mut st, &em, &Prompt { text: format!("{pending}\n\ncontinue"), images: vec![] });
        let texts: Vec<&str> = next["params"]["prompt"].as_array().unwrap().iter().map(|b| b["text"].as_str().unwrap()).collect();
        assert!(texts[0].contains("be brief") && texts[1].ends_with("continue"), "{texts:?}");
    }

    #[test]
    fn cursor_compact_failure_keeps_the_old_session() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = cursor_spec("grok-4.7");
        for (result, stop) in [(json!({"result":{"stopReason":"cancelled"}}), "cancelled"), (json!({"result":{"stopReason":"end_turn"}}), "end_turn"),
            (json!({"error":{"code":-32603,"message":"Internal error"}}), "error")] {
            let mut st = State { session_id: Some("old".into()), cursor: CursorState { enabled: true, ..Default::default() }, ..Default::default() };
            let req = prompt(&mut st, &em, &Prompt { text: "/compact".into(), images: vec![] });
            let mut resp = result.clone();
            resp["id"] = req["id"].clone();
            assert!(handle(&mut st, &spec, &resp, &em).unwrap().is_empty(), "no session/new for {stop}");
            assert_eq!(st.session_id.as_deref(), Some("old"));
            assert!(st.compacting.is_none() && !st.prompting && st.cursor.compact.is_none());
            let last: Vec<_> = hub.store.events_since("s", 0, 1000).unwrap().into_iter().rev().take(2).map(|e| e.body).collect();
            assert!(matches!(&last[0], EventBody::TurnEnd { stop_reason: Some(s), .. } if s == stop), "{last:?}");
            assert!(matches!(&last[1], EventBody::Compact { phase, .. } if phase == "failed"));
        }
        assert!(crate::hub::test_pending_handoff(&hub, "s").is_none());
        // Other ACP tools still get /compact as is, and only /compact is matched
        let mut kiro = State { session_id: Some("k".into()), ..Default::default() };
        assert_eq!(prompt(&mut kiro, &em, &Prompt { text: "/compact".into(), images: vec![] })["params"]["prompt"][0]["text"], "/compact");
        assert!(is_compact_command(" /compact focus on tests") && !is_compact_command("/compactly") && !is_compact_command("hi /compact"));
    }

    #[test]
    fn cursor_auth_failure_does_not_start_a_browser_login() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let spec = cursor_spec("grok-4.7");
        for pending in [Pending::Session, Pending::Load] {
            let mut st = State {
            auth_method: Some("cursor_login".into()),
            ..Default::default()
        };
            st.pending.insert(1, pending);
            let err = handle(&mut st, &spec, &json!({"id":1,"error":{
                "code":-32000,"message":"Authentication required"
            }}), &em).unwrap_err();
            assert!(err.contains("cursor-agent login"));
            assert!(!st.auth_tried);
            assert!(!st.pending.values().any(|p| *p == Pending::Auth));
        }
    }

    fn session_model(hub: &std::sync::Arc<crate::hub::Hub>) -> Option<String> {
        hub.session_models("s").unwrap()["current"].as_str().map(str::to_string)
    }

    #[test]
    fn a_rejected_model_switch_puts_the_session_back_on_the_tools_model() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = StartSpec { agent: Some(AgentId::builtin("kiro")), tool: ToolKind::Kiro, model: None, program: "kiro-cli".into(), display_name: "Kiro".into(), sample_process_tree: true, ..cursor_spec("") };
        let mut st = State { session_id: Some("ext".into()), model_current: Some("claude-old".into()), ..Default::default() };
        // The hub already recorded the user's pick before the process answers
        em.model("claude-new");
        let req = set_model(&mut st, "claude-new");
        let fail = json!({"id":req["id"],"error":{"code":-32602,"message":"Invalid params","data":{"message":"unknown model"}}});
        handle(&mut st, &spec, &fail, &em).unwrap();
        assert_eq!(session_model(&hub).as_deref(), Some("claude-old"));
        // A later successful switch is what the session goes back to next time
        em.model("claude-other");
        let req = set_model(&mut st, "claude-other");
        handle(&mut st, &spec, &json!({"id":req["id"],"result":{}}), &em).unwrap();
        assert_eq!(st.model_current.as_deref(), Some("claude-other"));
        assert_eq!(session_model(&hub).as_deref(), Some("claude-other"));
    }

    #[test]
    fn cursor_rolls_back_a_switch_to_another_model_instead_of_retrying_it() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        let spec = cursor_spec("gpt-6");
        let mut st = State {
            session_id: Some("ext".into()),
            cursor: CursorState { enabled: true, parameterized: true, config_model: Some("gpt-6".into()), ..Default::default() },
            ..Default::default()
        };
        em.model("grok-9");
        st.cursor.config_queue.push(("model".into(), "grok-9".into()));
        let fail = |id: &Value| json!({"id":id,"error":{"code":-32602,"message":"Invalid params","data":{"message":"Invalid model value: grok-9"}}});
        let switch = next_config(&mut st).unwrap();
        handle(&mut st, &spec, &fail(&switch["id"]), &em).unwrap();
        let again = next_config(&mut st).unwrap();
        handle(&mut st, &spec, &fail(&again["id"]), &em).unwrap();
        assert_eq!(session_model(&hub).as_deref(), Some("gpt-6"));
        assert!(st.cursor.model_failed.is_none(), "the next prompt must not switch to a model the session no longer names");
        assert!(st.cursor.config_queue.is_empty());
    }

    #[test]
    fn a_failed_cursor_switch_leaves_a_newer_pick_alone() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        let spec = cursor_spec("gpt-6");
        let mut st = State {
            session_id: Some("ext".into()),
            cursor: CursorState { enabled: true, parameterized: true, config_model: Some("gpt-6".into()), ..Default::default() },
            ..Default::default()
        };
        st.cursor.config_queue.push(("model".into(), "grok-9".into()));
        let switch = next_config(&mut st).unwrap();
        // The user picks another model while that switch is in flight (what `SetModel` does)
        em.model("claude-9");
        st.cursor.config_queue.clear();
        st.cursor.config_queue.push(("model".into(), "claude-9".into()));
        let fail = json!({"id":switch["id"],"error":{"code":-32602,"message":"Invalid params","data":{"message":"Invalid model value: grok-9"}}});
        handle(&mut st, &spec, &fail, &em).unwrap();
        assert_eq!(session_model(&hub).as_deref(), Some("claude-9"));
        assert_eq!(next_config(&mut st).unwrap()["params"]["value"], "claude-9");
    }

    #[test]
    fn a_cursor_rollback_shows_the_values_cursor_runs_with() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        let spec = cursor_spec("gpt-6");
        let option = |value: &str| ModelConfigOption { id: "reasoning".into(), name: "Reasoning".into(), description: String::new(),
            category: "thought_level".into(), current_value: value.into(),
            options: ["low", "high"].iter().map(|v| ModelConfigValue { value: (*v).into(), name: (*v).into() }).collect() };
        let mut st = State {
            session_id: Some("ext".into()),
            cursor: CursorState { enabled: true, parameterized: true, config_model: Some("gpt-6".into()), config_options: vec![option("low")], ..Default::default() },
            ..Default::default()
        };
        // The session already carries the rejected model and the value picked for it
        crate::hub::test_set_model(&hub, "s", "grok-9", vec![option("high")]);
        st.cursor.config_queue.push(("model".into(), "grok-9".into()));
        let fail = |id: &Value| json!({"id":id,"error":{"code":-32602,"message":"Invalid params","data":{"message":"Invalid model value: grok-9"}}});
        let switch = next_config(&mut st).unwrap();
        handle(&mut st, &spec, &fail(&switch["id"]), &em).unwrap();
        let again = next_config(&mut st).unwrap();
        handle(&mut st, &spec, &fail(&again["id"]), &em).unwrap();
        let info = crate::hub::test_info(&hub, "s");
        assert_eq!(info.model.as_deref(), Some("gpt-6"));
        assert_eq!(info.model_config_options[0].current_value, "low");
    }

    pub(super) fn kiro_spec() -> StartSpec {
        StartSpec { agent: Some(AgentId::builtin("kiro")), tool: ToolKind::Kiro, model: None, program: "kiro-cli".into(), display_name: "Kiro".into(), sample_process_tree: true, ..cursor_spec("") }
    }

    #[test]
    fn model_switches_go_one_at_a_time_and_only_the_latest_pick_waits() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = kiro_spec();
        let mut st = State { session_id: Some("ext".into()), model_current: Some("m0".into()), ..Default::default() };
        // The hub records each pick before handing it to the adapter
        em.model("m-a");
        let a = request_model(&mut st, "m-a".into()).unwrap();
        em.model("m-b");
        assert!(request_model(&mut st, "m-b".into()).is_none(), "waits for the switch in flight");
        em.model("m-c");
        assert!(request_model(&mut st, "m-c".into()).is_none());
        assert!(config_pending(&st), "no prompt goes before the queued switch");
        // A answers: the process is on A, the session keeps naming the latest pick
        handle(&mut st, &spec, &json!({"id":a["id"],"result":{}}), &em).unwrap();
        assert_eq!(st.model_current.as_deref(), Some("m-a"));
        assert_eq!(session_model(&hub).as_deref(), Some("m-c"));
        let c = next_model(&mut st).unwrap();
        assert_eq!(c["params"]["modelId"], "m-c", "B was skipped");
        assert!(next_model(&mut st).is_none());
        // C is rejected: back to the model the process confirmed
        handle(&mut st, &spec, &json!({"id":c["id"],"error":{"code":-32602,"message":"unknown model"}}), &em).unwrap();
        assert_eq!(session_model(&hub).as_deref(), Some("m-a"));
    }

    #[test]
    fn a_rejected_switch_leaves_a_pick_still_on_its_way_alone() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = kiro_spec();
        let mut st = State { session_id: Some("ext".into()), model_current: Some("m0".into()), ..Default::default() };
        em.model("m-a");
        let a = request_model(&mut st, "m-a".into()).unwrap();
        // The hub recorded B; its command hasn't reached the adapter yet
        em.model("m-b");
        handle(&mut st, &spec, &json!({"id":a["id"],"error":{"code":-32602,"message":"unknown model"}}), &em).unwrap();
        assert_eq!(session_model(&hub).as_deref(), Some("m-b"));
        // Nor does A's success take the session off B
        em.model("m-c");
        let c = request_model(&mut st, "m-c".into()).unwrap();
        em.model("m-d");
        handle(&mut st, &spec, &json!({"id":c["id"],"result":{}}), &em).unwrap();
        assert_eq!(session_model(&hub).as_deref(), Some("m-d"));
    }

    #[test]
    fn a_cursor_rollback_leaves_a_pick_still_on_its_way_alone() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        let spec = cursor_spec("gpt-6");
        let mut st = State {
            session_id: Some("ext".into()),
            cursor: CursorState { enabled: true, parameterized: true, config_model: Some("gpt-6".into()), ..Default::default() },
            ..Default::default()
        };
        em.model("grok-9");
        st.cursor.config_queue.push(("model".into(), "grok-9".into()));
        let fail = |id: &Value| json!({"id":id,"error":{"code":-32602,"message":"Invalid params","data":{"message":"Invalid model value: grok-9"}}});
        let switch = next_config(&mut st).unwrap();
        handle(&mut st, &spec, &fail(&switch["id"]), &em).unwrap();
        let again = next_config(&mut st).unwrap();
        // The hub recorded another pick before the adapter queued it
        em.model("claude-9");
        handle(&mut st, &spec, &fail(&again["id"]), &em).unwrap();
        assert_eq!(session_model(&hub).as_deref(), Some("claude-9"));
    }

    #[test]
    fn a_cursor_rollback_without_reported_values_caches_nothing() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        let spec = cursor_spec("gpt-6");
        // session/new listed only the model: no values for gpt-6 yet
        let mut st = State {
            session_id: Some("ext".into()),
            cursor: CursorState { enabled: true, parameterized: true, config_model: Some("gpt-6".into()), ..Default::default() },
            ..Default::default()
        };
        em.model("grok-9");
        st.cursor.config_queue.push(("model".into(), "grok-9".into()));
        let fail = |id: &Value| json!({"id":id,"error":{"code":-32602,"message":"Invalid params","data":{"message":"Invalid model value: grok-9"}}});
        let switch = next_config(&mut st).unwrap();
        handle(&mut st, &spec, &fail(&switch["id"]), &em).unwrap();
        let again = next_config(&mut st).unwrap();
        handle(&mut st, &spec, &fail(&again["id"]), &em).unwrap();
        assert_eq!(session_model(&hub).as_deref(), Some("gpt-6"));
        assert!(hub.store.model_config("gpt-6").unwrap().is_none(), "an unknown parameter list is not cached as empty");
    }

    #[test]
    fn cursor_start_switches_explicitly_and_retries_a_failed_switch() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        let spec = cursor_spec("grok-4.7[context=500k]");
        let mut st = State::default();
        st.pending.insert(1, Pending::Session);
        // session/new lists mode and model only, and Cursor is already on the wanted model
        let created = json!({"id":1,"result":{"sessionId":"ext","models":{"currentModelId":"grok-4.7",
            "availableModels":[{"modelId":"grok-4.7","name":"Grok 4.7"}]},
            "configOptions":[{"id":"model","category":"model","currentValue":"grok-4.7"}]}});
        handle(&mut st, &spec, &created, &em).unwrap();
        assert!(hub.store.model_config("grok-4.7").unwrap().is_none(), "session/new is not a parameter list");
        assert_eq!(st.cursor.config_queue, [("model".to_string(), "grok-4.7".to_string()), ("context".into(), "500k".into())]);
        let switch = next_config(&mut st).unwrap();
        // First failure: retried at once, no error shown
        let fail = |id: &Value| json!({"id":id,"error":{"code":-32602,"message":"Invalid params","data":{"message":"Invalid model value: grok-4.7"}}});
        handle(&mut st, &spec, &fail(&switch["id"]), &em).unwrap();
        let again = next_config(&mut st).unwrap();
        assert_eq!(again["params"]["value"], "grok-4.7");
        // Second failure: the prompt may go; the switch and its parameters wait for the next message
        handle(&mut st, &spec, &fail(&again["id"]), &em).unwrap();
        assert!(!config_pending(&st));
        assert_eq!(st.cursor.model_failed.as_deref(), Some("grok-4.7"));
        assert!(retry_failed_model(&mut st));
        assert_eq!(st.cursor.config_queue, [("model".to_string(), "grok-4.7".to_string()), ("context".into(), "500k".into())]);
        let switch = next_config(&mut st).unwrap();
        let ok = json!({"id":switch["id"],"result":{"configOptions":[{"id":"model","category":"model","currentValue":"grok-4.7"},
            {"id":"context","name":"Context","category":"model_config","type":"select","currentValue":"256k",
             "options":[{"value":"256k","name":"256K"},{"value":"500k","name":"500K"}]}]}});
        handle(&mut st, &spec, &ok, &em).unwrap();
        assert_eq!(hub.store.model_config("grok-4.7").unwrap().unwrap()[0].id, "context");
        assert_eq!(next_config(&mut st).unwrap()["params"]["value"], "500k");
    }

    #[test]
    fn cursor_models_come_from_the_model_option_when_the_list_is_short() {
        let r = json!({"models":{"availableModels":[{"modelId":"grok-4.7","name":"Grok 4.7"}]},
            "configOptions":[{"id":"model","category":"model","currentValue":"grok-4.7",
                "options":[{"value":"auto-smart","name":"Auto"},{"value":"grok-4.7","name":"Grok 4.7"},{"value":"gemini-4-argon","name":"Gemini 4 Argon"}]}]});
        assert_eq!(parse_models(&r).iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["auto-smart", "grok-4.7", "gemini-4-argon"]);
        let (hub, _em, _rx) = crate::hub::test_emitter();
        // A short answer (Cursor's own model request failed) neither replaces the saved list nor limits the session
        let many: Vec<_> = (0..32).map(|i| ModelOption { id: format!("m{i}"), name: format!("M{i}"), description: String::new(),
            resolved: String::new(), efforts: vec![], default_effort: String::new() }).collect();
        hub.remember_models_for(ToolKind::Cursor, None, &many);
        crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
        _em.models(parse_models(&r));
        assert_eq!(hub.cached_models(ToolKind::Cursor, None).len(), 32);
        assert_eq!(hub.session_models("s").unwrap()["models"].as_array().unwrap().len(), 32);
    }

    #[test]
    fn switching_models_drops_the_previous_models_parameters_before_the_session_exists() {
        let mut st = State { want_model: Some("gemini-4-argon".into()), cursor: CursorState { spec_params_stale: true, ..Default::default() }, ..Default::default() };
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("grok-4.7");
        spec.model_config_options = vec![ModelConfigOption { id: "fast".into(), name: "Fast".into(), category: "model_config".into(),
            description: String::new(), current_value: "true".into(), options: vec![] }];
        st.pending.insert(1, Pending::Session);
        let created = json!({"id":1,"result":{"sessionId":"ext","models":{"currentModelId":"grok-4.7",
            "availableModels":[{"modelId":"grok-4.7"},{"modelId":"gemini-4-argon"}]},
            "configOptions":[{"id":"model","category":"model","currentValue":"grok-4.7"}]}});
        handle(&mut st, &spec, &created, &em).unwrap();
        assert_eq!(st.cursor.config_queue, [("model".to_string(), "gemini-4-argon".to_string())]);
    }

    #[test]
    fn unsupported_saved_parameters_do_not_block_prompts() {
        let mut st = State { session_id: Some("ext".into()), cursor: CursorState { parameterized: true, ..Default::default() }, ..Default::default() };
        st.cursor.config_queue = vec![("fast".into(), "true".into()), ("reasoning".into(), "ultra".into())];
        assert!(next_config(&mut st).is_none());
        assert!(!config_pending(&st));
        assert_eq!(CursorDialect::new().client_capabilities()["_meta"]["parameterizedModelPicker"], true);
        assert!(KiroDialect::new().client_capabilities().get("_meta").is_none());
    }

    #[test]
    fn context_prefers_acp_store_over_stale_terminal_copy() {
        let root = std::env::temp_dir().join(format!("yi-cursor-context-{}", uuid::Uuid::new_v4()));
        let write_store = |path: &std::path::Path, used: u8| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let conn = rusqlite::Connection::open(path).unwrap();
            conn.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT); CREATE TABLE blobs(id TEXT PRIMARY KEY, data BLOB);").unwrap();
            let meta = br#"{"latestRootBlobId":"root"}"#;
            let hex: String = meta.iter().map(|b| format!("{b:02x}")).collect();
            conn.execute("INSERT INTO meta VALUES ('0', ?1)", [hex]).unwrap();
            conn.execute("INSERT INTO blobs VALUES ('root', ?1)", [vec![0x2a, 4, 8, used, 16, 100]]).unwrap();
        };
        write_store(&root.join("chats/work/session/store.db"), 10);
        assert_eq!(cursor_context_in(&root, "session"), Some(10.0));
        write_store(&root.join("acp-sessions/session/store.db"), 70);
        assert_eq!(cursor_context_in(&root, "session"), Some(70.0));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Samples cut from `agy acp` 1.5.7
    #[test]
    fn antigravity_tool_calls_modes_and_usage() {
        let out = "Created At: 2026-11-13T05:25:00+08:00\nCompleted At: 2026-11-13T05:25:00+08:00\nCommand exited with code 0.\n\nCommand output:\n./hello.txt:1:hello world\r\n";
        assert_eq!(antigravity_command_text(out).as_deref(), Some("./hello.txt:1:hello world"));
        let failed = "Created At: x\nCompleted At: y\nCommand exited with code 2.\n\nCommand output:\nls: cannot access 'nope'\r\n";
        assert_eq!(antigravity_command_text(failed).as_deref(), Some("ls: cannot access 'nope'\nexit code: 2"));
        assert_eq!(antigravity_command_text("plain output"), None);
        let silent = "Created At: x\nCompleted At: y\nCommand exited with code 0.\n\nNo output from the command.";
        assert_eq!(antigravity_command_text(silent).as_deref(), Some(""));

        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State { tool: Some(ToolKind::Antigravity), native_modes: true, perm: "default".into(), session_id: Some("ext".into()), ..Default::default() };
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call","toolCallId":"c1","name":"run_command","kind":"execute",
            "title":"ls -la","status":"in_progress","rawInput":{"CommandLine":"ls -la"}}));
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call_update","toolCallId":"c1","name":"run_command","kind":"execute",
            "status":"completed","rawOutput":{"output":out,"exit_code":0},
            "content":[{"type":"content","content":{"type":"text","text":out}}]}));
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call","toolCallId":"c2","name":"run_command","kind":"execute","title":"git status"}));
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call_update","toolCallId":"c2","status":"completed",
            "rawOutput":{"output":silent,"exit_code":0},"content":[{"type":"content","content":{"type":"text","text":silent}}]}));
        // The live echo of the prompt is dropped (the hub records the user message itself)
        update(&mut st, &em, &json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"}}));
        update(&mut st, &em, &json!({"sessionUpdate":"session_info_update","title":"Create And Check File"}));
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { name, .. } if name == "run_command")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { output, is_error: false, .. } if output == "./hello.txt:1:hello world")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == "c2" && output.is_empty())));
        flush(&mut st, &em);
        assert!(!hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(e.body, EventBody::UserMessage { .. })));

        // Every permission mode is the tool's own ACP mode; allow-all stays in default
        st.native_mode = Some("default".into());
        st.perm = "auto".into();
        assert_eq!(apply_mode(&mut st, false).unwrap()["params"]["modeId"], "auto");
        assert!(apply_mode(&mut st, false).is_none());
        st.perm = "bypass".into();
        assert_eq!(apply_mode(&mut st, false).unwrap()["params"]["modeId"], "default");
        update(&mut st, &em, &json!({"sessionUpdate":"current_mode_update","currentModeId":"default"}));
        assert_eq!(st.perm, "bypass");
        update(&mut st, &em, &json!({"sessionUpdate":"current_mode_update","currentModeId":"accept-edits"}));
        assert_eq!(st.perm, "acceptEdits");

        let u = prompt_usage(&json!({"inputTokens":2132,"outputTokens":5,"cachedReadTokens":6081,"cachedWriteTokens":0,"thoughtTokens":0,"totalTokens":8218})).unwrap();
        assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens), (2132, 5, 6081));
        assert!(prompt_usage(&json!({})).is_none());
    }

    #[test]
    fn antigravity_models_levels_and_limit() {
        let r = json!({
            "models":{"currentModelId":"gemini-4-argon-medium","availableModels":[
                {"modelId":"gemini-4-argon-medium"},{"modelId":"gemini-4-argon-high"},{"modelId":"gemini-4-argon-low"},
                {"modelId":"gemini-4-hydrogen-high"},{"modelId":"gemini-4-hydrogen-xhigh"},{"modelId":"gemini-4-hydrogen-low"},
                {"modelId":"gemini-4-hydrogen-medium"},{"modelId":"gpt-oss-120b-medium"}]},
            "configOptions":[
                {"id":"model","category":"model","currentValue":"gemini-4-argon","options":[
                    {"value":"gemini-4-argon","name":"Gemini 4 Argon"},{"value":"gemini-4-hydrogen","name":"Gemini 4 Hydrogen"},
                    {"value":"gpt-oss-120b-medium","name":"GPT-OSS 120B (Medium)"}]},
                {"id":"thought_level","category":"thought_level","currentValue":"medium","options":[
                    {"value":"low"},{"value":"medium"},{"value":"high"}]}]});
        let models = antigravity_models(&r);
        let ids: Vec<_> = models.iter().map(|m| (m.id.as_str(), m.efforts.join(","))).collect();
        assert_eq!(ids, [("gemini-4-argon", "low,medium,high".into()), ("gemini-4-hydrogen", "low,medium,high,xhigh".into()), ("gpt-oss-120b-medium", String::new())]);
        assert_eq!(models[0].default_effort, "medium");

        // The level is set once the tool reports another one, and again after a model switch resets it
        let mut st = State { session_id: Some("s".into()), agy: AgyState { effort: Some("high".into()), ..Default::default() }, ..Default::default() };
        read_thought_level(&mut st, &r);
        let m = next_effort(&mut st).unwrap();
        assert_eq!((m["params"]["configId"].as_str(), m["params"]["value"].as_str()), (Some("thought_level"), Some("high")));
        assert!(next_effort(&mut st).is_none());
        st.pending.clear();
        read_thought_level(&mut st, &r);
        assert!(next_effort(&mut st).is_some());
        st.pending.clear();
        st.agy.effort = Some("xhigh".into());
        assert!(next_effort(&mut st).is_none(), "not offered by this model");

        // Switching to a model without thinking levels clears stale thought_levels and never sends thought_level
        let mut st2 = State {
            session_id: Some("s".into()),
            agy: AgyState { enabled: true, effort: Some("medium".into()), models: models.clone(), ..Default::default() },
            ..Default::default()
        };
        read_thought_level(&mut st2, &r);
        assert_eq!(st2.agy.model.as_deref(), Some("gemini-4-argon"));
        let _ = set_model(&mut st2, "gpt-oss-120b-medium");
        assert!(st2.agy.thought_levels.is_empty(), "stale levels from previous model cleared on set_model");
        st2.pending.clear();
        st2.agy.model = Some("gpt-oss-120b-medium".into());
        assert!(next_effort(&mut st2).is_none(), "never send effort after set_model before new configOptions");
        // Even if configOptions still advertises thought_level while on a model whose availableModels has no levels
        st2.agy.thought_levels = vec!["low".into(), "medium".into(), "high".into()];
        st2.agy.thought_current = Some("low".into());
        assert!(next_effort(&mut st2).is_none(), "model in agy_models has no efforts");

        // Clearing effort to default resets once without sticking st.agy.effort across later model switches
        let mut st3 = State {
            session_id: Some("s".into()),
            agy: AgyState { enabled: true, effort: Some("high".into()), models: models.clone(), ..Default::default() },
            ..Default::default()
        };
        read_thought_level(&mut st3, &r);
        st3.agy.thought_current = Some("high".into());
        st3.agy.effort = None;
        let reset = reset_effort_to_default(&mut st3).unwrap();
        assert_eq!((reset["params"]["configId"].as_str(), reset["params"]["value"].as_str()), (Some("thought_level"), Some("medium")));
        st3.pending.clear();
        assert!(next_effort(&mut st3).is_none(), "default choice is not persisted as an override");

        // Resuming a session with a stale effort when targeting a model without levels drops st.agy.effort
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let mut st4 = State {
            agy: AgyState { enabled: true, effort: Some("medium".into()), ..Default::default() },
            ..Default::default()
        };
        let mut sp = StartSpec {
            agent: Some(AgentId::builtin("antigravity")),
            tool: ToolKind::Antigravity,
            mode: SessionMode::Structured,
            cwd: std::path::PathBuf::from("."),
            resume: Some("agy-1".into()),
            session_id: None,
            replay: false,
            replay_skip: 0,
            model: Some("gpt-oss-120b-medium".into()),
            effort: Some("medium".into()),
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: std::path::PathBuf::new(),
            extra_args: vec![],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_notice: false,
            system_prompt: None,
            memory_prompt: None,
            memory_notice: false,
            client_mcp_instructions: None,
            client_mcp_notice: false,
            cols: 120,
            rows: 32,
            tmux: None,
            env: std::collections::BTreeMap::new(),
            env_unset: vec![],
            account_id: None,
            data_dir: None,
            auth_method: None,
            account_handoff: None,
            fork_session: false,
            fork_fallback_handoff: None,
            acp_agent_id: None,
            acp_agent_name: None,
            acp_login_hint: None,
            acp_pass_mcp: true,
            acp_bypass_args: vec![],
            acp_bypass_env: Default::default(),
            display_name: "Antigravity".into(),
            sample_process_tree: false,
        };
        let req = resume_session(&mut st4, &sp, &em, "agy-1");
        let outs = handle(&mut st4, &sp, &json!({"id": req["id"], "result": r}), &em).unwrap();
        assert_eq!(st4.agy.effort, None, "effort cleared when target model offers no levels");
        assert!(outs.iter().any(|m| m["method"] == "session/set_model" && m["params"]["modelId"] == "gpt-oss-120b-medium"));
        let set_id = outs.iter().find(|m| m["method"] == "session/set_model").unwrap()["id"].clone();
        let _ = handle(&mut st4, &sp, &json!({"id": set_id, "result": {}}), &em).unwrap();
        assert!(next_effort(&mut st4).is_none());
        sp.model = None;
        let _ = sp;

        let text = "\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 4h9m8s.\n";
        assert_eq!(antigravity_limit(text), Some(((4 * 60 + 9) * 60 + 8) * 1000));
        assert_eq!(antigravity_limit("Quota reached. Resets in 2d3h."), Some((2 * 24 + 3) * 3_600_000));
        assert_eq!(antigravity_limit("all good"), None);
    }

    #[test]
    fn antigravity_subagent_tracking_and_wakeup() {
        let root = std::env::temp_dir().join(format!("yi-agy-sub-{}", uuid::Uuid::new_v4()));
        let parent_id = "parent-conv";
        let sub_id = "sub-conv-1";
        let write_steps = |conv: &str, lines: &[Value]| {
            let dir = root.join(conv).join(".system_generated").join("logs");
            std::fs::create_dir_all(&dir).unwrap();
            let body = lines
                .iter()
                .map(|v| serde_json::to_string(v).unwrap())
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(dir.join("transcript_full.jsonl"), format!("{body}\n")).unwrap();
        };

        // 1. Test parsing Created subagent id and cleaned output
        let generic_spawn = "Created At: x\nCompleted At: y\nCreated the following subagent:\n{\n  \"conversationId\":  \"sub-conv-1\",\n  \"logAbsoluteUri\":  \"file:///tmp/x\"\n}\n";
        assert_eq!(extract_created_subagent_ids(generic_spawn), vec!["sub-conv-1"]);
        assert!(is_agy_subagent_tool("invoke_subagent", &json!({"Role":"Researcher"})));
        assert!(is_agy_subagent_tool("send_message", &json!({"Recipient":"sub-conv-1","Message":"hi"})));
        assert!(!is_agy_subagent_tool("send_message", &json!({"Message":"hi"})));

        let media = vec![json!({"mime_type":"image/png","uri":"file:///tmp/out.png"})];
        assert_eq!(
            clean_agy_generic_output("Created At: a\nCompleted At: b\nDone!", Some(&media)),
            "Done!\n/tmp/out.png"
        );

        // 2. Simulate parent spawning subagent and going IDLE before subagent finishes
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-sub-1",
                "kind": "other",
                "title": "invoke_subagent",
                "rawInput": {"TypeName":"image-generator","Role":"Image Generator","Prompt":"Draw a cat"}
            }),
        );
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-sub-1",
                "status": "completed"
            }),
        );
        // ToolResult must be deferred while subagent is pending
        assert!(st.agy.pending_calls.contains_key("tc-sub-1"));
        assert!(!hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(e.body, EventBody::ToolResult { .. })));

        write_steps(
            parent_id,
            &[
                json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Draw a cat"}),
                json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"image-generator","Role":"Image Generator","Prompt":"Draw a cat"}}]}),
                json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","content":generic_spawn}),
                json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Working on it, please wait."}),
            ],
        );
        write_steps(
            sub_id,
            &[
                json!({"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=parent-conv</SYSTEM_MESSAGE>"}),
                json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"generate_image","args":{"ImageName":"cat.png","Prompt":"cat"}}]}),
            ],
        );

        let mut watch = AgyWatch::new(
            parent_id.into(),
            root.clone(),
            0,
            4,
            Some("end_turn".into()),
            std::mem::take(&mut st.agy.pending_calls),
            HashMap::new(),
            true,
        );
        let spec = agy_test_spec();
        let mut next_id = 10;
        let mut pending = HashMap::new();

        watch.detached = true;
        // First tick: discovers subagent and emits subagent's live generate_image ToolCall
        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
        assert_eq!(watch.subagent_order, vec![sub_id]);
        // Listed as a background task named after the call's role; its own tool calls don't reopen the turn
        let tasks = hub.info("s").unwrap().background_tasks;
        assert_eq!(tasks.len(), 1);
        assert_eq!((tasks[0].id.as_str(), tasks[0].description.as_str()), (sub_id, "Image Generator"));
        assert!(!watch.reopened);

        // 3. Subagent completes generate_image and sends result back to parent
        write_steps(
            sub_id,
            &[
                json!({"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=parent-conv</SYSTEM_MESSAGE>"}),
                json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"generate_image","args":{"ImageName":"cat.png","Prompt":"cat"}}]}),
                json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: y\nSaved cat.png","media":[{"mime_type":"image/png","uri":"file:///tmp/cat.png"}]}),
                json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":"parent-conv","Message":"Image saved at /tmp/cat.png"}}]}),
                json!({"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","content":"Message sent to \"parent-conv\"."}),
                json!({"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
            ],
        );
        // Parent wakes up and writes final response
        write_steps(
            parent_id,
            &[
                json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Draw a cat"}),
                json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"image-generator","Role":"Image Generator","Prompt":"Draw a cat"}}]}),
                json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","content":generic_spawn}),
                json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Working on it, please wait."}),
                json!({"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] sender=sub-conv-1 content=Image saved at /tmp/cat.png\n</SYSTEM_MESSAGE>"}),
                json!({"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Here is your image: ![cat](/tmp/cat.png)"}),
            ],
        );

        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
        let AgyStep::Done(Some(sync)) = step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending) else {
            panic!("should emit session/resume");
        };
        assert_eq!(sync["method"], "session/resume");
        assert_eq!(sync["params"]["sessionId"], parent_id);
        // The parent's wakeup reopened the session; the task list is empty again
        assert!(watch.reopened);
        assert!(hub.info("s").unwrap().background_tasks.is_empty());

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        // Subagent tool calls stay out of the main timeline and live in `read_agy_subagent_log_in`
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { name, .. } if name == "generate_image")));
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id.starts_with("agy-sub:"))));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == "tc-sub-1" && output == "Image saved at /tmp/cat.png")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Here is your image: ![cat](/tmp/cat.png)")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, detail: Some(d) } if text == "Background task completed: subagent Image Generator" && d.params.get("taskId").and_then(|v| v.as_str()) == Some(sub_id))));
        let sub_log = read_agy_subagent_log_in(&root, sub_id, 100).unwrap();
        assert!(sub_log.events.iter().any(|e| matches!(&e.body, EventBody::ToolCall { name, .. } if name == "generate_image")));
        assert!(sub_log.events.iter().any(|e| matches!(&e.body, EventBody::ToolResult { output, .. } if output.contains("/tmp/cat.png"))));
        // The finished line comes before the wakeup reply
        let done = evs.iter().position(|e| matches!(&e.body, EventBody::System { .. })).unwrap();
        let reply = evs.iter().position(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text.starts_with("Here is"))).unwrap();
        assert!(done < reply);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_exit_closes_background_calls_without_updating_session_time() {

        let (hub, em, _rx) = crate::hub::test_emitter();
        let root = tempfile::tempdir().unwrap();
        let watch = AgyWatch::new(
            "p".into(), root.path().into(), 0, 0, None, HashMap::new(), HashMap::new(), true,
        )
        .with_open_bg_calls(VecDeque::from([("tc-bg".into(), "run_command".into())]));
        let mut st = State { agy: AgyState { watch: Some(watch), ..Default::default() }, ..Default::default() };

        drop_agy_watch(&mut st, &em);
        em.exited(None);

        assert_eq!(hub.info("s").unwrap().updated_at, 0);
        let events = hub.backlog("s", 0).unwrap();
        assert!(matches!(&events[0].body, EventBody::ToolResult { id, .. } if id == "tc-bg"));
    }

    pub(super) fn agy_test_spec() -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin("antigravity")),
            tool: ToolKind::Antigravity,
            mode: SessionMode::Structured,
            cwd: "/tmp".into(),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: "agy".into(),
            extra_args: vec![],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_prompt: None,
            system_notice: false,
            memory_prompt: None,
            memory_notice: false,
            client_mcp_instructions: None,
            client_mcp_notice: false,
            cols: 80,
            rows: 24,
            tmux: None,
            session_id: None,
            env: Default::default(),
            env_unset: vec![],
            account_id: None,
            data_dir: None,
            auth_method: None,
            account_handoff: None,
            fork_session: false,
            fork_fallback_handoff: None,
            acp_agent_id: None,
            acp_agent_name: None,
            acp_login_hint: None,
            acp_pass_mcp: true,
            acp_bypass_args: vec![],
            acp_bypass_env: Default::default(),
            display_name: "Antigravity".into(),
            sample_process_tree: false,
        }
    }

    fn write_agy_steps(root: &std::path::Path, conv: &str, lines: &[Value]) {
        let dir = root.join(conv).join(".system_generated").join("logs");
        std::fs::create_dir_all(&dir).unwrap();
        let body = lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n");
        std::fs::write(dir.join("transcript_full.jsonl"), format!("{body}\n")).unwrap();
    }

    #[test]
    fn antigravity_bypass_skips_permissions() {
        let mut spec = agy_test_spec();
        assert!(!AntigravityDialect::new().build_args(&spec).contains(&"--dangerously-skip-permissions".to_string()));
        spec.permission_mode = "bypass".into();
        assert_eq!(AntigravityDialect::new().build_args(&spec), vec!["acp", "--dangerously-skip-permissions"]);
    }

    #[test]
    fn antigravity_background_command_result() {
        let msg = "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=s1/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"s1/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nSUB-DONE-42\r\n\nLog: file:///tmp/task-2.log\n</SYSTEM_MESSAGE>";
        assert_eq!(agy_task_finished(msg), Some(("s1/task-2", "SUB-DONE-42".to_string())));
        assert!(!is_agy_wakeup(&json!({"type":"SYSTEM_MESSAGE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=system priority=MESSAGE_PRIORITY_HIGH content=settings changed\n</SYSTEM_MESSAGE>"})));
        assert!(is_agy_wakeup(&json!({"type":"SYSTEM_MESSAGE","content":msg})));
        assert!(!is_agy_wakeup(&json!({
            "type":"SYSTEM_MESSAGE",
            "content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[plan review due] Call `enter_plan_mode` now.\n</SYSTEM_MESSAGE>"
        })));
        assert!(!is_agy_wakeup(&json!({
            "type":"SYSTEM_MESSAGE",
            "content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\nPlan mode is on.\n</SYSTEM_MESSAGE>"
        })));
        assert_eq!(agy_background_task("Created At: x\nTool is running as a background task with task id: s1/task-2\nTask Description: sleep"), Some("s1/task-2"));

        let root = std::env::temp_dir().join(format!("yi-agy-bg-{}", uuid::Uuid::new_v4()));
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spawn = "Created the following subagent:\n{\"conversationId\": \"s1\"}";
        let parent = vec![
            json!({"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"invoke_subagent","args":{"Prompt":"run it"}}]}),
            json!({"type":"GENERIC","status":"DONE","content":spawn}),
            json!({"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting."}),
        ];
        write_agy_steps(&root, "p1", &parent);
        let mut sub = vec![
            json!({"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p1 content=run it</SYSTEM_MESSAGE>"}),
            json!({"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 20; echo SUB-DONE-42"}}]}),
            json!({"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: s1/task-2\n"}),
            json!({"type":"PLANNER_RESPONSE","status":"DONE","content":"Running in the background, waiting."}),
        ];
        write_agy_steps(&root, "s1", &sub);
        let calls = HashMap::from([("tc".to_string(), AgyPendingCall { seq: 1, name: "invoke_subagent".into(), target_subagent: None, desc: String::new(), input: json!({}) })]);
        let mut watch = AgyWatch::new("p1".into(), root.clone(), 0, 4, Some("end_turn".into()), calls, HashMap::new(), true);
        let spec = agy_test_spec();
        let (mut next_id, mut pending) = (1, HashMap::new());
        // The background command keeps the subagent running, though its last reply has no tool calls
        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
        assert!(!watch.subagents["s1"].done);
        sub.push(json!({"type":"SYSTEM_MESSAGE","status":"DONE","content":msg}));
        sub.push(json!({"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":"p1","Message":"SUB-DONE-42"}}]}));
        sub.push(json!({"type":"GENERIC","status":"DONE","content":"Message sent to \"p1\"."}));
        write_agy_steps(&root, "s1", &sub);
        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
        assert!(watch.subagents["s1"].done);
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id.starts_with("agy-sub:"))));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == "tc" && output == "SUB-DONE-42")));
        let sub_log = read_agy_subagent_log_in(&root, "s1", 100).unwrap();
        assert!(!sub_log.events.iter().any(|e| matches!(&e.body, EventBody::ToolCall { id, .. } | EventBody::ToolResult { id, .. } if id.starts_with("agy-sub:"))));
        assert!(sub_log.events.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == "sub:s1:1:0" && output == "SUB-DONE-42")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_subagent_waiting_for_approval() {
        let root = std::env::temp_dir().join(format!("yi-agy-stall-{}", uuid::Uuid::new_v4()));
        let (hub, em, _rx) = crate::hub::test_emitter();
        write_agy_steps(&root, "p1", &[json!({"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":"s1","Message":"run"}}]})]);
        write_agy_steps(&root, "s1", &[
            json!({"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p1 content=run</SYSTEM_MESSAGE>"}),
            json!({"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo hi"}}]}),
        ]);
        let spec = agy_test_spec();
        let (mut next_id, mut pending) = (1, HashMap::new());
        let errors = || hub.store.events_since("s", 0, 100).unwrap().iter().filter(|e| matches!(&e.body, EventBody::Error { message, .. } if message.starts_with("A subagent is waiting for approval"))).count();
        for stall_check in [false, true] {
            let mut watch = AgyWatch::new("p1".into(), root.clone(), 0, 1, None, HashMap::new(), HashMap::from([("s1".to_string(), 0)]), stall_check);
            watch.detached = true;
            assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
            // A running subagent is a background task
            let tasks = hub.info("s").unwrap().background_tasks;
            assert_eq!(tasks.len(), 1);
            assert_eq!((tasks[0].id.as_str(), tasks[0].kind.as_str()), ("s1", "local_agent"));
            // The subagent's transcript hasn't moved for longer than the stall limit: said once, and the watch goes on
            // (allow-all runs agy with --dangerously-skip-permissions, where waiting means a slow tool)
            watch.subagents.get_mut("s1").unwrap().transcript.changed_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(31));
            assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
            assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
            assert_eq!(errors(), stall_check as usize);
            // Never reopened by the subagent's own events
            assert!(!watch.reopened);
            if stall_check {
                // Stopped from the background task list
                assert!(watch.stop("s1"));
                assert!(!watch.stop("s1"));
                watch.flush_out(&em);
                assert!(watch.tasks().is_empty());
                let evs = hub.store.events_since("s", 0, 100).unwrap();
                assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task stopped: subagent s1")));
            }
        }
        assert_eq!(count_agy_transcript_steps(&root, "s1"), 2);
        assert_eq!(count_agy_transcript_steps(&root, "../s1"), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_parent_background_command_and_wakeup() {
        let root = std::env::temp_dir().join(format!("yi-agy-parent-bg-{}", uuid::Uuid::new_v4()));
        let parent_id = "p-bg-1";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        let bg_notice = "Created At: 2026-11-16T09:38:36+08:00\nTool is running as a background task with task id: p-bg-1/task-2\nTask Description: npm run build\nTask logs are available at: file:///tmp/task-2.log\nYOU MUST TAKE ONE OF THE FOLLOWING TWO ACTIONS: end turn";
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-cmd-1",
                "kind": "other",
                "title": "run_command",
                "rawInput": {"CommandLine": "npm run build", "toolSummary": "Frontend build"}
            }),
        );
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-cmd-1",
                "status": "completed",
                "rawOutput": {"output": bg_notice}
            }),
        );

        assert_eq!(st.agy.bg_tasks.len(), 1);
        assert!(!hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(e.body, EventBody::ToolResult { .. })));
        let tasks = hub.info("s").unwrap().background_tasks;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "p-bg-1/task-2");
        assert_eq!(tasks[0].kind, "local_bash");
        assert_eq!(tasks[0].description, "Frontend build");
        assert_eq!(tasks[0].output_file.as_deref(), Some("/tmp/task-2.log"));
        assert!(tasks[0].unstoppable);
        assert!(hub.stop_task("s", "p-bg-1/task-2").unwrap_err().to_string().contains("cannot be stopped externally"));

        let mut steps = vec![
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"build it"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"npm run build","toolSummary":"Frontend build"}}]}),
            json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"RUNNING","content":bg_notice}),
            json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Running build in background."}),
        ];
        write_agy_steps(&root, parent_id, &steps);

        let mut watch = AgyWatch::new(parent_id.into(), root.clone(), 0, 4, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.adopt_bg(std::mem::take(&mut st.agy.bg_tasks), HashSet::new());
        watch.detached = true;
        let spec = agy_test_spec();
        let (mut next_id, mut pending) = (10, HashMap::new());

        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 1);
        assert!(!watch.reopened);

        steps.push(json!({
            "step_index": 4,
            "source": "SYSTEM",
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-bg-1/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-bg-1/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nBUILD-OK\r\n\nLog: file:///tmp/task-2.log\n</SYSTEM_MESSAGE>"
        }));
        steps.push(json!({
            "step_index": 5,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "Build finished: BUILD-OK"
        }));
        write_agy_steps(&root, parent_id, &steps);

        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
        let AgyStep::Done(Some(sync)) = step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending) else {
            panic!("should emit session/resume");
        };
        assert_eq!(sync["method"], "session/resume");
        assert!(watch.reopened);
        assert!(hub.info("s").unwrap().background_tasks.is_empty());

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error } if id == "tc-cmd-1" && output == "BUILD-OK" && !is_error)));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: Frontend build")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Build finished: BUILD-OK")));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_schedule_workflow_cancel_and_daemon() {
        assert_eq!(uri_to_path("file:///root/a.log"), "/root/a.log");
        assert_eq!(uri_to_path("file:///C:/Users/di3.li/a.log"), "C:/Users/di3.li/a.log");

        let root = std::env::temp_dir().join(format!("yi-agy-other-bg-{}", uuid::Uuid::new_v4()));
        let parent_id = "p-bg-2";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        // 1. IsDaemon: true must NOT defer ToolResult or enter agy_bg_tasks
        update(
            &mut st,
            &em,
            &json!({"sessionUpdate": "tool_call", "toolCallId": "tc-daemon", "kind": "other", "title": "run_command", "rawInput": {"CommandLine": "npm run dev", "IsDaemon": true}}),
        );
        update(
            &mut st,
            &em,
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "tc-daemon", "status": "completed", "rawOutput": {"output": "Created At: x\nTool is running as a background task with task id: p-bg-2/task-1\nTask Description: npm run dev"}}),
        );
        assert!(st.agy.bg_tasks.is_empty());
        assert!(hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id == "tc-daemon")));

        // 2. Workflow + Timer with TimerCondition + Canceled command in transcript
        let wf_notice = "Created At: x\nTool is running as a background task with task id: p-bg-2/task-2\nTask Description: Review files\nTask logs are available at: file:///tmp/task-2.log";
        let tm_notice = "Created At: x\nTool is running as a background task with task id: p-bg-2/task-3\nTask Description: Timer: 30s, Prompt: Check workflow\nTask logs are available at: file:///tmp/task-3.log";
        let cmd_notice = "Created At: x\nTool is running as a background task with task id: p-bg-2/task-4\nTask Description: sleep 60\nTask logs are available at: file:///tmp/task-4.log";
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
                {"name":"run_workflow","args":{"Description":"Review workflow"}},
                {"name":"schedule","args":{"DurationSeconds":"30","Prompt":"\"Check workflow\"","TimerCondition":"\"p-bg-2/task-2\""}},
                {"name":"run_command","args":{"CommandLine":"sleep 60"}}
            ]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":wf_notice}),
            json!({"step_index":3,"type":"GENERIC","status":"RUNNING","content":tm_notice}),
            json!({"step_index":4,"type":"GENERIC","status":"RUNNING","content":cmd_notice}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Running."}),
        ];
        write_agy_steps(&root, parent_id, &steps);
        assert!(has_pending_agy_async_turn(&root, parent_id, 0));

        let mut watch = AgyWatch::new(parent_id.into(), root.clone(), 0, 6, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        let spec = agy_test_spec();
        let (mut next_id, mut pending) = (1, HashMap::new());

        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
        let tasks = hub.info("s").unwrap().background_tasks;
        assert_eq!(tasks.len(), 3);
        assert_eq!((tasks[0].kind.as_str(), tasks[0].description.as_str()), ("workflow", "Review workflow"));
        assert_eq!((tasks[1].kind.as_str(), tasks[2].kind.as_str()), ("timer", "local_bash"));

        // Workflow completes -> TimerCondition automatically cancels task-3! Task-4 is cancelled explicitly.
        steps.push(json!({"step_index":6,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-bg-2/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-bg-2/task-2\" finished with result:\nWorkflow done\nLog: file:///tmp/task-2.log\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":7,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-bg-2/task-4 priority=MESSAGE_PRIORITY_LOW content=Task id \"p-bg-2/task-4\" was canceled with result:\nTool execution was canceled\nLog: file:///tmp/task-4.log\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":8,"type":"PLANNER_RESPONSE","status":"DONE","content":"All settled."}));
        write_agy_steps(&root, parent_id, &steps);

        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Wait));
        assert!(matches!(step_agy_watch(&mut watch, &spec, &em, &mut next_id, &mut pending), AgyStep::Done(Some(_))));
        assert!(hub.info("s").unwrap().background_tasks.is_empty());

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: Review workflow")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task stopped: sleep 60")));
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text.contains("Timer: 30s"))));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_in_progress_background_command_claimed_from_transcript() {
        let root = std::env::temp_dir().join(format!("yi-agy-inprog-{}", uuid::Uuid::new_v4()));
        let parent_id = "p-bg-3";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        // Real agy acp 1.5.9 leaves run_command in_progress over ACP when WaitMsBeforeAsync expires
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-live-1",
                "name": "run_command",
                "title": "ssh win build",
                "status": "in_progress",
                "rawInput": {"CommandLine": "ssh win build", "toolSummary": "Sync and build"}
            }),
        );
        assert_eq!(st.agy.open_bg_calls.len(), 1);

        let bg_notice = "Created At: x\nTool is running as a background task with task id: p-bg-3/task-1\nTask Description: ssh win build\nTask logs are available at: file:///tmp/task-1.log";
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"build"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"ssh win build","toolSummary":"Sync and build"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":bg_notice}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting."}),
        ];
        write_agy_steps(&root, parent_id, &steps);

        assert!(discover_agy_bg_from_steps(&mut st, &steps));
        assert!(st.agy.open_bg_calls.is_empty());
        assert_eq!(st.agy.bg_tasks.len(), 1);
        assert_eq!(st.agy.bg_tasks[0].tc_id.as_deref(), Some("tc-live-1"));

        // Late empty failed update from agy acp when canceled must defer to SYSTEM_MESSAGE
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-live-1",
                "status": "failed"
            }),
        );
        assert!(!hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(e.body, EventBody::ToolResult { .. })));

        steps.push(json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-bg-3/task-1 priority=MESSAGE_PRIORITY_LOW content=Task id \"p-bg-3/task-1\" was canceled with result:\nTool execution was canceled\nLog: file:///tmp/task-1.log\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(&root, parent_id, &steps);
        settle_agy_bg_from_steps(&mut st, &steps, &em);

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error } if id == "tc-live-1" && output == "Tool execution was canceled" && *is_error)));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task stopped: Sync and build")));

        // Even after bg_tasks move into st.agy.watch on TurnEnd, a late empty `{}` completed update must defer to SYSTEM_MESSAGE
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-live-2",
                "name": "run_command",
                "title": "echo ok",
                "status": "in_progress",
                "rawInput": {"CommandLine": "echo ok", "toolSummary": "Watch defer test"}
            }),
        );
        let bg2 = "Created At: x\nTool is running as a background task with task id: p-bg-3/task-2\nTask Description: echo ok\nTask logs are available at: file:///tmp/task-2.log";
        steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo ok","toolSummary":"Watch defer test"}}]}));
        steps.push(json!({"step_index":6,"type":"GENERIC","status":"RUNNING","content":bg2}));
        steps.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting 2."}));
        write_agy_steps(&root, parent_id, &steps);
        assert!(discover_agy_bg_from_steps(&mut st, &steps));
        let mut watch = AgyWatch::new(parent_id.into(), root.clone(), 0, 8, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.adopt_bg(std::mem::take(&mut st.agy.bg_tasks), HashSet::new());
        watch.detached = true;
        st.agy.watch = Some(watch);

        update(
            &mut st,
            &em,
            &json!({"sessionUpdate": "tool_call_update", "toolCallId": "tc-live-2", "status": "completed", "rawOutput": {}}),
        );
        assert!(!hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id == "tc-live-2")));

        steps.push(json!({"step_index":8,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-bg-3/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-bg-3/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nWATCH_DEFER_OK\nLog: file:///tmp/task-2.log\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(&root, parent_id, &steps);
        let _ = poll_agy_watch(&mut st, &agy_test_spec(), &em);
        let evs2 = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs2.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error } if id == "tc-live-2" && output == "WATCH_DEFER_OK" && !*is_error)));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_schedule_cancel_via_manage_task_clears_background_tasks_across_turns() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-sched-cancel";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        // Turn 1: agy schedules a 5m timer (no SYSTEM_MESSAGE will arrive when killed later)
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-sched-1",
                "name": "schedule",
                "title": "Run schedule",
                "status": "in_progress",
                "rawInput": {"DurationSeconds": 300, "Prompt": "check deploy"}
            }),
        );
        let tm_notice = "Created At: x\nTool is running as a background task with task id: p-sched-cancel/task-2\nTask Description: Timer: 5m, Prompt: check deploy\nTask logs are available at: file:///tmp/task-2.log";
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"set a 5m timer"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"schedule","args":{"DurationSeconds":"300","Prompt":"\"check deploy\""}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":tm_notice}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Scheduled."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        assert!(discover_agy_bg_from_steps(&mut st, &steps));
        assert_eq!(st.agy.bg_tasks.len(), 1);
        assert_eq!(st.agy.bg_tasks[0].tc_id.as_deref(), Some("tc-sched-1"));

        let mut watch = AgyWatch::new(
            parent_id.into(),
            root.path().to_path_buf(),
            0,
            4,
            Some("end_turn".into()),
            HashMap::new(),
            HashMap::new(),
            true,
        );
        watch.adopt_bg(std::mem::take(&mut st.agy.bg_tasks), HashSet::new());
        watch.detached = true;
        st.agy.watch = Some(watch);
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 1);
        assert_eq!(hub.info("s").unwrap().background_tasks[0].kind, "timer");

        // Turn 2: user asks agy to cancel it; carry_agy_watch moves task-2 into carry.bg_tasks
        let _ = prompt_with_brain_dir(&mut st, &em, &text_prompt("cancel the timer"), Some(root.path()));
        assert!(st.agy.watch.is_none());
        assert_eq!(st.agy.carry.bg_tasks.len(), 1);
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 1);

        // agy calls manage_task(Action="kill") and writes ONLY GENERIC "Task \"...\" cancelled." (no SYSTEM_MESSAGE)
        steps.push(json!({"step_index":4,"type":"USER_INPUT","status":"DONE","content":"cancel the timer"}));
        steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"p-sched-cancel/task-2\""}}]}));
        steps.push(json!({"step_index":6,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"p-sched-cancel/task-2\" cancelled."}));
        steps.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Cancelled."}));
        write_agy_steps(root.path(), parent_id, &steps);

        // Settle during Turn 2 (before/at prompt end), then receive agy 1.6.3's trailing empty schedule completed update
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        assert!(hub.info("s").unwrap().background_tasks.is_empty(), "background_tasks must clear when manage_task cancels schedule");
        assert!(st.agy.carry.bg_tasks.is_empty());

        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-sched-1",
                "name": "schedule",
                "status": "completed",
                "rawInput": {"DurationSeconds": 300, "Prompt": "check deploy"}
            }),
        );

        st.agy.last_reply = "Cancelled.".into();
        record_agy_prompt_end(&mut st, &steps);
        assert!(
            !agy_needs_watch_after_prompt(&mut st, &steps, false, false, false),
            "cancelled schedule must not keep AgyWatch alive"
        );

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        let sched_results: Vec<_> = evs
            .iter()
            .filter_map(|e| match &e.body {
                EventBody::ToolResult { id, output, is_error } if id == "tc-sched-1" => {
                    Some((output.as_str(), *is_error))
                }
                _ => None,
            })
            .collect();
        assert_eq!(sched_results, vec![("Tool execution was canceled", true)]);
        assert!(evs.iter().any(|e| matches!(
            &e.body,
            EventBody::System { text, .. } if text == "Background task stopped: Timer: 5m, Prompt: check deploy"
        )));
    }

    #[test]
    fn antigravity_schedule_cancel_in_same_turn_or_mid_turn_steer() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-sched-steer";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        // Mirrors live agy 1.6.3 trace: Turn 1 stays open while timer runs, mid-turn steer cancels it in same pre_turn_steps slice
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-steer-sched",
                "name": "schedule",
                "title": "Run schedule",
                "status": "in_progress",
                "rawInput": {"DurationSeconds": 300, "Prompt": "probe-timer"}
            }),
        );
        let tm_notice = "Created At: x\nTool is running as a background task with task id: p-sched-steer/task-2\nTask Description: Timer: 5m, Prompt: probe-timer\nTask logs are available at: file:///tmp/task-2.log";
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"set timer"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"schedule","args":{"DurationSeconds":"300","Prompt":"\"probe-timer\""}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":tm_notice}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"SCHEDULED"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 1);
        assert!(has_pending_agy_async_steps(&steps, 0));

        // Mid-turn steer kills task-2 without emitting a SYSTEM_MESSAGE (even with no final reply yet)
        steps.push(json!({"step_index":4,"type":"USER_INPUT","status":"DONE","content":"cancel timer"}));
        steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"p-sched-steer/task-2\""}}]}));
        steps.push(json!({"step_index":6,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"p-sched-steer/task-2\" cancelled."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(!has_pending_agy_async_steps(&steps, 0));
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        assert!(hub.info("s").unwrap().background_tasks.is_empty());
        assert!(st.agy.bg_tasks[0].done && st.agy.bg_tasks[0].stopped);

        record_agy_prompt_end(&mut st, &steps);
        assert!(
            !agy_needs_watch_after_prompt(&mut st, &steps, false, false, false),
            "tool-only manage_task cancel turn must not spawn AgyWatch"
        );
    }

    #[test]
    fn antigravity_schedule_cancel_late_flush_watch_wakeup_and_subagent() {
        let root = tempfile::tempdir().unwrap();
        let spec = agy_test_spec();

        // 1. Late disk flush: prompt ended before manage_task GENERIC step hit disk; AgyWatch settles and exits immediately
        let parent_id = "p-sched-late";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"set timer"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"schedule","args":{"DurationSeconds":"300","Prompt":"\"late\""}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-sched-late/task-2\nTask Description: Timer: 5m, Prompt: late"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Scheduled."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 4, 4, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        watch.pending_flush = Some(AgyPendingPromptFlush {
            pre_turn_steps: 4,
            reply_from: 4,
            reply: "Cancelled.".into(),
            finished_at: tokio::time::Instant::now(),
            needs_usage: false,
            emitted_usage_steps: HashSet::new(),
        });
        watch.add_bg_task(AgyBgTask {
            id: "p-sched-late/task-2".into(),
            kind: "timer".into(),
            description: "Timer: 5m, Prompt: late".into(),
            started_at: 1,
            output_file: None,
            tc_id: Some("tc-late".into()),
            is_daemon: false,
            timer_cond: None,
            done: false,
            stopped: false,
            announced: false,
            result: None,
            reported_at_step: None,
        });
        st.agy.watch = Some(watch);
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 1);

        // Now Turn 2 steps flush to disk
        steps.push(json!({"step_index":4,"type":"USER_INPUT","status":"DONE","content":"cancel"}));
        steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"p-sched-late/task-2\""}}]}));
        steps.push(json!({"step_index":6,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"p-sched-late/task-2\" cancelled."}));
        steps.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Cancelled."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_none(), "watch must finish immediately once late-flushed manage_task cancel settles the last task");
        assert!(hub.info("s").unwrap().background_tasks.is_empty());
        assert!(!crate::hub::test_watch_active(&hub, "s"));

        // 2. Detached wakeup cancels a sibling schedule timer via manage_task(kill)
        let wake_id = "p-sched-wake";
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let wake_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting."}),
            json!({"step_index":2,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-sched-wake/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-sched-wake/task-1\" finished with result:\nok\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"p-sched-wake/task-2\""}}]}),
            json!({"step_index":4,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"p-sched-wake/task-2\" cancelled."}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Build done and timer cancelled."}),
        ];
        write_agy_steps(root.path(), wake_id, &wake_steps);
        let mut st2 = State {
            session_id: Some(wake_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let mut w2 = AgyWatch::new(wake_id.into(), root.path().to_path_buf(), 0, 2, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        w2.detached = true;
        w2.add_bg_task(AgyBgTask {
            id: "p-sched-wake/task-1".into(), kind: "local_bash".into(), description: "Build".into(),
            started_at: 1, output_file: None, tc_id: Some("tc-1".into()), is_daemon: false, timer_cond: None,
            done: false, stopped: false, announced: false, result: None, reported_at_step: None,
        });
        w2.add_bg_task(AgyBgTask {
            id: "p-sched-wake/task-2".into(), kind: "timer".into(), description: "Timer: 5m, Prompt: poll".into(),
            started_at: 2, output_file: None, tc_id: Some("tc-2".into()), is_daemon: false, timer_cond: None,
            done: false, stopped: false, announced: false, result: None, reported_at_step: None,
        });
        st2.agy.watch = Some(w2);
        assert!(poll_agy_watch(&mut st2, &spec, &em2).is_none());
        let sync = poll_agy_watch(&mut st2, &spec, &em2).expect("wakeup cancelling last timer should send session/resume");
        assert_eq!(sync["method"], "session/resume");
        assert!(hub2.info("s").unwrap().background_tasks.is_empty());

        // 3. Subagent AgyToolLane launching and cancelling a schedule timer clears lane.busy()
        let mut lane = AgyToolLane::default();
        let mut sub_out = vec![];
        lane.push_open("sub-tc-1".into(), "schedule".into(), json!({"DurationSeconds": 60, "Prompt": "check"}));
        lane.generic(
            &mut sub_out,
            &json!({"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: sub-1/task-1\nTask Description: Timer: 1m, Prompt: check"}),
        );
        assert!(lane.busy());
        assert_eq!(lane.background.len(), 1);
        lane.push_open("sub-tc-2".into(), "manage_task".into(), json!({"Action": "kill", "TaskId": "sub-1/task-1"}));
        lane.generic(
            &mut sub_out,
            &json!({"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"sub-1/task-1\" cancelled."}),
        );
        assert!(!lane.busy(), "subagent lane must clear when manage_task cancels its schedule timer");
        assert!(lane.background.is_empty());
        assert!(sub_out.iter().any(|e| matches!(e, EventBody::ToolResult { id, is_error, .. } if id == "sub-tc-1" && *is_error)));
    }

    #[test]
    fn antigravity_manage_task_cancel_edge_cases_and_guards() {
        // 1. Bare "was canceled" SYSTEM_MESSAGE without "with result:" classifies as Canceled, not Message,
        //    and double-l "was cancelled with result:" preserves its real result body.
        let bare = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p/task-9 priority=MESSAGE_PRIORITY_LOW content=Task id \"p/task-9\" was canceled\n</SYSTEM_MESSAGE>");
        assert!(matches!(bare, Some(AgyTaskNotice::Canceled { id, .. }) if id == "p/task-9"));
        let dbl_l = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p/task-10 priority=MESSAGE_PRIORITY_LOW content=Task id \"p/task-10\" was cancelled with result:\nCustom cancel output\nLog: file:///tmp/t10.log\n</SYSTEM_MESSAGE>");
        assert!(matches!(
            dbl_l,
            Some(AgyTaskNotice::Canceled { id, output }) if id == "p/task-10" && output == "Custom cancel output"
        ));

        // 2. Fallback agy_bg_meta treats "Cron:" descriptions as daemon just like CronExpression
        let (kind, is_daemon, _, _) = agy_bg_meta("", &Value::Null, "Cron: */5 * * * *, Prompt: check");
        assert_eq!((kind.as_str(), is_daemon), ("timer", true));
        let (kind2, is_daemon2, _, _) = agy_bg_meta("", &Value::Null, "Timer: 5m, Prompt: check");
        assert_eq!((kind2.as_str(), is_daemon2), ("timer", false));

        // 3. False-positive guards: read_file / manage_task(status) / manage_task(list) must NOT cancel tasks
        let cancel_step = json!({"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"p/task-1\" cancelled."});
        assert!(parse_agy_manage_task_terminal(&cancel_step, Some(("read_file", &json!({"Path": "a.txt"})))).is_none());
        assert!(parse_agy_manage_task_terminal(&cancel_step, Some(("manage_task", &json!({"Action": "status", "TaskId": "p/task-1"})))).is_none());
        assert!(parse_agy_manage_task_terminal(&cancel_step, Some(("manage_task", &json!({"Action": "list"})))).is_none());
        assert!(matches!(
            parse_agy_manage_task_terminal(&cancel_step, Some(("manage_task", &json!({"Action": "kill", "TaskId": "p/task-1"})))),
            Some(AgyTaskNotice::Canceled { id, .. }) if id == "p/task-1"
        ));

        // 4. "is not running" (both DONE and ERROR shapes) settle stuck tasks when no SYSTEM_MESSAGE exists,
        //    while an accompanying SYSTEM_MESSAGE still wins with real command output; and trailing SYSTEM_MESSAGE
        //    after manage_task kill does not duplicate ToolResult or system notice.
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-edge-mt";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        st.agy.carry.bg_tasks.push(AgyBgTask {
            id: "p-edge-mt/task-1".into(), kind: "local_bash".into(), description: "Cmd with stdout".into(),
            started_at: 1, output_file: None, tc_id: Some("tc-1".into()), is_daemon: false, timer_cond: None,
            done: false, stopped: false, announced: false, result: None, reported_at_step: None,
        });
        st.agy.carry.bg_tasks.push(AgyBgTask {
            id: "p-edge-mt/task-2".into(), kind: "timer".into(), description: "Already done timer".into(),
            started_at: 2, output_file: None, tc_id: Some("tc-2".into()), is_daemon: false, timer_cond: None,
            done: false, stopped: false, announced: false, result: None, reported_at_step: None,
        });
        st.agy.carry.bg_tasks.push(AgyBgTask {
            id: "p-edge-mt/task-3".into(), kind: "local_bash".into(), description: "Killed cmd".into(),
            started_at: 3, output_file: None, tc_id: Some("tc-3".into()), is_daemon: false, timer_cond: None,
            done: false, stopped: false, announced: false, result: None, reported_at_step: None,
        });
        let mut steps = vec![
            json!({"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
                {"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"p-edge-mt/task-1\""}},
                {"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"p-edge-mt/task-2\""}},
                {"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"p-edge-mt/task-3\""}}
            ]}),
            json!({"step_index":1,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"p-edge-mt/task-1\" is not running (status: DONE); nothing to kill."}),
            json!({"step_index":2,"type":"GENERIC","status":"ERROR","content":"Created At: x\nCompleted At: x\nEncountered error in step execution: cannot kill task \"p-edge-mt/task-2\": task is not running (status: DONE)"}),
            json!({"step_index":3,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"p-edge-mt/task-3\" cancelled."}),
            // SYSTEM_MESSAGE for task-1 in same batch must take precedence over "is not running"
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-edge-mt/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-edge-mt/task-1\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nREAL_STDOUT\n</SYSTEM_MESSAGE>"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        assert!(hub.info("s").unwrap().background_tasks.is_empty());

        // Trailing SYSTEM_MESSAGE for killed run_command task-3 arrives later -> must not duplicate ToolResult or notice
        steps.push(json!({"step_index":5,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-edge-mt/task-3 priority=MESSAGE_PRIORITY_LOW content=Task id \"p-edge-mt/task-3\" was canceled with result:\nTool execution was canceled\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(root.path(), parent_id, &steps);
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error } if id == "tc-1" && output == "REAL_STDOUT" && !*is_error)));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, is_error, .. } if id == "tc-2" && !*is_error)));
        let tc3_results = evs.iter().filter(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id == "tc-3")).count();
        let tc3_notices = evs.iter().filter(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task stopped: Killed cmd")).count();
        assert_eq!(tc3_results, 1, "killed run_command must emit exactly one ToolResult");
        assert_eq!(tc3_notices, 1, "killed run_command must emit exactly one stopped notice");

        // 5. Direct ACP output on manage_task(kill) clears tracked schedule task immediately without waiting for transcript
        let (hub_acp, em_acp, _rx_acp) = crate::hub::test_emitter();
        let mut st_acp = State {
            session_id: Some("p-acp-kill".into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        st_acp.agy.carry.bg_tasks.push(AgyBgTask {
            id: "p-acp-kill/task-7".into(), kind: "timer".into(), description: "Timer: 5m, Prompt: acp".into(),
            started_at: 1, output_file: None, tc_id: Some("tc-acp-sched".into()), is_daemon: false, timer_cond: None,
            done: false, stopped: false, announced: false, result: None, reported_at_step: None,
        });
        em_acp.background_tasks(current_agy_tasks(&st_acp.agy));
        assert_eq!(hub_acp.info("s").unwrap().background_tasks.len(), 1);
        update(
            &mut st_acp,
            &em_acp,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-mt-1",
                "name": "manage_task",
                "status": "in_progress",
                "rawInput": {"Action": "kill", "TaskId": "p-acp-kill/task-7"}
            }),
        );
        update(
            &mut st_acp,
            &em_acp,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-mt-1",
                "name": "manage_task",
                "status": "completed",
                "rawOutput": {"output": "Task \"p-acp-kill/task-7\" cancelled."}
            }),
        );
        assert!(hub_acp.info("s").unwrap().background_tasks.is_empty());

        // 6. ACP manage_task(kill) returning "is not running (status: DONE)" must poll transcript first so a real
        //    SYSTEM_MESSAGE (including non-zero exit code / stdout) takes precedence over empty Finished fallback.
        let (hub_nr, em_nr, _rx_nr) = crate::hub::test_emitter();
        let mut st_nr = State {
            session_id: Some("p-acp-notrun".into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        st_nr.agy.carry.bg_tasks.push(AgyBgTask {
            id: "p-acp-notrun/task-1".into(), kind: "local_bash".into(), description: "Failing build".into(),
            started_at: 1, output_file: None, tc_id: Some("tc-build".into()), is_daemon: false, timer_cond: None,
            done: false, stopped: false, announced: false, result: None, reported_at_step: None,
        });
        st_nr.agy.parent_transcript.steps = std::sync::Arc::new(vec![
            json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-acp-notrun/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-acp-notrun/task-1\" finished with result:\nCommand exited with code 2.\n\nCommand output:\ncompile failed\n</SYSTEM_MESSAGE>"}),
        ]);
        update(
            &mut st_nr,
            &em_nr,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-mt-nr",
                "name": "manage_task",
                "status": "in_progress",
                "rawInput": {"Action": "kill", "TaskId": "p-acp-notrun/task-1"}
            }),
        );
        update(
            &mut st_nr,
            &em_nr,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-mt-nr",
                "name": "manage_task",
                "status": "completed",
                "rawOutput": {"output": "Task \"p-acp-notrun/task-1\" is not running (status: DONE); nothing to kill."}
            }),
        );
        let evs_nr = hub_nr.store.events_since("s", 0, 100).unwrap();
        assert!(evs_nr.iter().any(|e| matches!(
            &e.body,
            EventBody::ToolResult { id, output, is_error } if id == "tc-build" && output == "compile failed\nexit code: 2" && *is_error
        )));

        // 6b. When an on-disk transcript exists (path.is_some()) and neither SYSTEM_MESSAGE nor manage_task has
        //     flushed yet, ACP "is not running" must NOT swallow the task with empty output before disk sync.
        let (hub_nr2, em_nr2, _rx_nr2) = crate::hub::test_emitter();
        let mut st_nr2 = State {
            session_id: Some("p-acp-notrun-disk".into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        st_nr2.agy.parent_transcript.path = Some(root.path().join("dummy-transcript.jsonl"));
        st_nr2.agy.carry.bg_tasks.push(AgyBgTask {
            id: "p-acp-notrun-disk/task-1".into(), kind: "local_bash".into(), description: "Late flush cmd".into(),
            started_at: 1, output_file: None, tc_id: Some("tc-late-cmd".into()), is_daemon: false, timer_cond: None,
            done: false, stopped: false, announced: false, result: None, reported_at_step: None,
        });
        update(
            &mut st_nr2,
            &em_nr2,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-mt-nr2",
                "name": "manage_task",
                "status": "in_progress",
                "rawInput": {"Action": "kill", "TaskId": "p-acp-notrun-disk/task-1"}
            }),
        );
        update(
            &mut st_nr2,
            &em_nr2,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-mt-nr2",
                "name": "manage_task",
                "status": "completed",
                "rawOutput": {"output": "Task \"p-acp-notrun-disk/task-1\" is not running (status: DONE); nothing to kill."}
            }),
        );
        assert_eq!(st_nr2.agy.carry.bg_tasks.len(), 1, "must wait for transcript when on-disk transcript exists");
        assert!(!hub_nr2.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id == "tc-late-cmd")));

        // 7. ACP manage_task(kill) "Task \"...\" cancelled." when the schedule task is still in open_bg_calls
        //    must poll transcript to discover it and settle it immediately; and agy_needs_watch_after_prompt must
        //    respect ACP-stopped bg_tasks even before manage_task's GENERIC step flushes to disk.
        let (hub_open, em_open, _rx_open) = crate::hub::test_emitter();
        let mut st_open = State {
            session_id: Some("p-acp-open".into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        update(
            &mut st_open,
            &em_open,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-open-sched",
                "name": "schedule",
                "status": "in_progress",
                "rawInput": {"DurationSeconds": 300, "Prompt": "open-timer"}
            }),
        );
        assert_eq!(st_open.agy.open_bg_calls.len(), 1);
        let open_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"set and cancel"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"schedule","args":{"DurationSeconds":"300","Prompt":"\"open-timer\""}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-acp-open/task-2\nTask Description: Timer: 5m, Prompt: open-timer"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Cancelled."}),
        ];
        st_open.agy.parent_transcript.steps = std::sync::Arc::new(open_steps.clone());
        update(
            &mut st_open,
            &em_open,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-mt-open",
                "name": "manage_task",
                "status": "in_progress",
                "rawInput": {"Action": "kill", "TaskId": "p-acp-open/task-2"}
            }),
        );
        update(
            &mut st_open,
            &em_open,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-mt-open",
                "name": "manage_task",
                "status": "completed",
                "rawOutput": {"output": "Task \"p-acp-open/task-2\" cancelled."}
            }),
        );
        assert!(st_open.agy.open_bg_calls.is_empty());
        assert!(hub_open.info("s").unwrap().background_tasks.is_empty());
        assert!(st_open.agy.bg_tasks.iter().any(|b| b.id == "p-acp-open/task-2" && b.done && b.stopped));
        let evs_open = hub_open.store.events_since("s", 0, 100).unwrap();
        assert!(evs_open.iter().any(|e| matches!(
            &e.body,
            EventBody::ToolResult { id, output, is_error } if id == "tc-open-sched" && output == "Tool execution was canceled" && *is_error
        )));
        st_open.agy.last_reply = "Cancelled.".into();
        record_agy_prompt_end(&mut st_open, &open_steps);
        assert!(
            !agy_needs_watch_after_prompt(&mut st_open, &open_steps, false, false, false),
            "ACP-stopped bg_task must not trigger AgyWatch before manage_task GENERIC flushes to disk"
        );

        // 8. has_pending_agy_async_steps must NOT suppress an unreplied SYSTEM_MESSAGE when GENERIC(is not running)
        //    appears earlier in the same slice.
        let mut ord_steps = vec![
            json!({"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"cargo test"}}]}),
            json!({"step_index":1,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-ord/task-1\nTask Description: cargo test"}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"\"kill\"","TaskId":"\"p-ord/task-1\""}}]}),
            json!({"step_index":3,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: x\nTask \"p-ord/task-1\" is not running (status: DONE); nothing to kill."}),
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-ord/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-ord/task-1\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nOK\n</SYSTEM_MESSAGE>"}),
        ];
        assert!(
            has_pending_agy_async_steps(&ord_steps, 0),
            "unreplied SYSTEM_MESSAGE after earlier GENERIC(is not running) must stay pending"
        );
        ord_steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Tests passed."}));
        assert!(!has_pending_agy_async_steps(&ord_steps, 0));
    }

    #[test]
    fn antigravity_notification_timeout_does_not_settle_bg_task_and_failed_workflow_marks_error() {
        // 1. Parser classification for NotificationTimeoutSeconds progress vs failed task notices
        let still_running = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p/task-123 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 300s: python bench.py\n</SYSTEM_MESSAGE>");
        assert!(matches!(
            still_running,
            Some(AgyTaskNotice::Message { sender, output }) if sender == "p/task-123" && output.starts_with("Background command is still running after 300s:")
        ));
        let wf_fail = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p/task-6 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p/task-6\" failed with result:\nEncountered error in tool execution: workflow execution failed\nLog: file:///tmp/t6.log\n</SYSTEM_MESSAGE>");
        assert!(matches!(
            wf_fail,
            Some(AgyTaskNotice::Finished { id, output, is_error: true }) if id == "p/task-6" && output.contains("workflow execution failed") && !output.contains("Log:")
        ));
        let err_fail = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p/task-7 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p/task-7\" failed with error:\nBoom\n</SYSTEM_MESSAGE>");
        assert!(matches!(
            err_fail,
            Some(AgyTaskNotice::Finished { id, output, is_error: true }) if id == "p/task-7" && output == "Boom"
        ));
        let bare_fail = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p/task-8 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p/task-8\" failed\n</SYSTEM_MESSAGE>");
        assert!(matches!(
            bare_fail,
            Some(AgyTaskNotice::Finished { id, output, is_error: true }) if id == "p/task-8" && output == "Tool execution failed"
        ));

        // 2. Live PromptBg: NotificationTimeoutSeconds reminder must keep local_bash running,
        //    while settled PLANNER_RESPONSE replies flush in order before bgTask notices and clear live cursor.
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-notif-timeout";
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let spec = agy_test_spec();

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "run benchmark".into(), images: vec![] }, Some(root.path()));

        // Launch three background commands: early check (finishes BEFORE interim reply), long benchmark
        // (NotificationTimeoutSeconds=300), and short SDK check (finishes AFTER interim reply)
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-pre", "name": "run_command", "kind": "execute",
            "title": "echo pre",
            "rawInput": {"CommandLine": "echo pre", "toolSummary": "Pre check"}
        }));
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-pre", "status": "completed",
            "rawOutput": {"output": "Created At: t0\nTool is running as a background task with task id: p-notif-timeout/task-100\nTask Description: echo pre"}
        }));
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-bench", "name": "run_command", "kind": "execute",
            "title": "python bench.py",
            "rawInput": {"CommandLine": "python bench.py", "NotificationTimeoutSeconds": 300, "toolSummary": "Run benchmark"}
        }));
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-bench", "status": "completed",
            "rawOutput": {"output": "Created At: t1\nTool is running as a background task with task id: p-notif-timeout/task-123\nTask Description: python bench.py\nTask logs are available at: file:///tmp/task-123.log"}
        }));
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-sdk", "name": "run_command", "kind": "execute",
            "title": "java VerifySdk",
            "rawInput": {"CommandLine": "java VerifySdk", "toolSummary": "Verify SDK"}
        }));
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-sdk", "status": "completed",
            "rawOutput": {"output": "Created At: t2\nTool is running as a background task with task id: p-notif-timeout/task-148\nTask Description: java VerifySdk\nTask logs are available at: file:///tmp/task-148.log"}
        }));
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 3);

        // Agent streams an interim reply (still buffered in st.seg), with task-100 finishing BEFORE it,
        // task-148 finishing AFTER it, and task-123 emitting a 300s still-running notice in the same batch
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Running both validations..."}}));
        assert!(st.seg.is_some());

        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run benchmark"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo pre","toolSummary":"Pre check"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: t0\nTool is running as a background task with task id: p-notif-timeout/task-100\nTask Description: echo pre"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"python bench.py","NotificationTimeoutSeconds":300,"toolSummary":"Run benchmark"}}]}),
            json!({"step_index":4,"type":"GENERIC","status":"RUNNING","content":"Created At: t1\nTool is running as a background task with task id: p-notif-timeout/task-123\nTask Description: python bench.py\nTask logs are available at: file:///tmp/task-123.log"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"java VerifySdk","toolSummary":"Verify SDK"}}]}),
            json!({"step_index":6,"type":"GENERIC","status":"RUNNING","content":"Created At: t2\nTool is running as a background task with task id: p-notif-timeout/task-148\nTask Description: java VerifySdk\nTask logs are available at: file:///tmp/task-148.log"}),
            json!({"step_index":7,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-notif-timeout/task-100 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-notif-timeout/task-100\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nPRE OK\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":8,"type":"PLANNER_RESPONSE","status":"DONE","content":"Running both validations..."}),
            json!({"step_index":9,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-notif-timeout/task-148 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-notif-timeout/task-148\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nSDK OK\nLog: file:///tmp/task-148.log\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":10,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-notif-timeout/task-123 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 300s: python bench.py\n</SYSTEM_MESSAGE>"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        let batch1 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch1));

        // Exact chronological order: task-100 (< step 8) -> interim reply (step 8) -> task-148 (> step 8),
        // while task-123 remains running!
        assert!(st.seg.is_none(), "settled interim reply should flush during PromptBg");
        let live_bg = hub.info("s").unwrap().background_tasks;
        assert_eq!(live_bg.len(), 1, "task-123 must stay in background_tasks after 300s still-running reminder");
        assert_eq!(live_bg[0].id, "p-notif-timeout/task-123");
        assert_eq!(live_bg[0].output_file.as_deref(), Some("/tmp/task-123.log"));
        let evs1 = hub.store.events_since("s", 0, 100).unwrap();
        let pre_done_seq = evs1.iter().find_map(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: Pre check").then_some(e.seq)).expect("Pre check completion emitted");
        let reply1_seq = evs1.iter().find_map(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Running both validations...").then_some(e.seq)).expect("interim reply emitted");
        let sdk_done_seq = evs1.iter().find_map(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: Verify SDK").then_some(e.seq)).expect("SDK completion emitted");
        assert!(pre_done_seq < reply1_seq, "earlier bgTask.completed must precede interim AssistantText");
        assert!(reply1_seq < sdk_done_seq, "interim AssistantText must precede subsequent bgTask.completed notice");
        assert!(!evs1.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id == "tc-bench")), "tc-bench must not settle on still-running reminder");
        assert!(!evs1.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text.contains("Run benchmark"))), "Run benchmark must not announce completed early");

        // Agent checks status via manage_task(status) and streams a second waiting reply with leading newlines
        update(&mut st, &em, &json!({"sessionUpdate": "tool_call", "toolCallId": "tc-status", "name": "manage_task", "kind": "other", "title": "Run manage_task", "rawInput": {"Action": "status", "TaskId": "p-notif-timeout/task-123"}}));
        update(&mut st, &em, &json!({"sessionUpdate": "tool_call_update", "toolCallId": "tc-status", "status": "completed"}));
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "\n\nSDK passed"}}));
        steps.push(json!({"step_index":11,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"\"status\"","TaskId":"\"p-notif-timeout/task-123\""}}]}));
        steps.push(json!({"step_index":12,"type":"GENERIC","status":"DONE","content":"Created At: t3\nCompleted At: t3\nTask: p-notif-timeout/task-123\nStatus: RUNNING"}));
        steps.push(json!({"step_index":13,"type":"PLANNER_RESPONSE","status":"DONE","content":"SDK passed, still waiting for benchmark."}));
        write_agy_steps(root.path(), parent_id, &steps);

        // Partial chunk in st.seg must NOT flush prematurely
        let batch_partial = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch_partial));
        assert!(st.seg.is_some(), "partial reply prefix must not flush before all chunks arrive");

        // Remaining chunk arrives -> PromptBg flushes st.seg immediately so the UI leaves streaming cursor mode
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": ", still waiting for benchmark."}}));
        let batch2 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch2));
        assert!(st.seg.is_none(), "completed waiting reply must flush so cursor does not freeze while benchmark runs");
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 1);
        assert!(
            has_pending_agy_async_steps(&steps, st.agy.pre_turn_steps),
            "still-running notice + interim reply must still report pending async bg task"
        );

        // A third reply that starts with the exact same text as an already-flushed reply must NOT match step 8/13
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Running both validations..."}}));
        let batch_repeat = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch_repeat));
        assert!(st.seg.is_some(), "ordinal guard must prevent matching an already-flushed earlier reply");

        // Finally, task-123 actually finishes with real output
        steps.push(json!({"step_index":14,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-notif-timeout/task-123 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-notif-timeout/task-123\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nALL DONE 14/14\nLog: file:///tmp/task-123.log\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(root.path(), parent_id, &steps);
        let batch3 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch3));
        assert!(hub.info("s").unwrap().background_tasks.is_empty());

        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": " Final report."}}));
        steps.push(json!({"step_index":15,"type":"PLANNER_RESPONSE","status":"DONE","content":"Running both validations... Final report."}));
        write_agy_steps(root.path(), parent_id, &steps);
        let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(!has_pending_agy_async_steps(&steps, st.agy.pre_turn_steps));

        let evs_final = hub.store.events_since("s", 0, 200).unwrap();
        assert!(evs_final.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error: false } if id == "tc-bench" && output == "ALL DONE 14/14")));
        assert_eq!(
            evs_final.iter().filter(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: Run benchmark")).count(),
            1
        );

        // 3. Failed run_workflow (`Task id "..." failed with result:`) settles with is_error=true + bgTask.failed
        let (hub_wf, em_wf, _rx_wf) = crate::hub::test_emitter();
        let wf_id = "p-wf-fail";
        let mut st_wf = State { session_id: Some(wf_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let _ = prompt_with_brain_dir(&mut st_wf, &em_wf, &Prompt { text: "run wf".into(), images: vec![] }, Some(root.path()));
        update(&mut st_wf, &em_wf, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-wf", "name": "run_workflow", "kind": "execute",
            "title": "Run workflow", "rawInput": {"Description": "Audit modules"}
        }));
        update(&mut st_wf, &em_wf, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-wf", "status": "completed",
            "rawOutput": {"output": "Created At: t1\nTool is running as a background task with task id: p-wf-fail/task-6\nTask Description: Audit modules"}
        }));
        assert_eq!(hub_wf.info("s").unwrap().background_tasks.len(), 1);
        let wf_steps = vec![
            json!({"step_index":0,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_workflow","args":{"Description":"Audit modules"}}]}),
            json!({"step_index":1,"type":"GENERIC","status":"RUNNING","content":"Created At: t1\nTool is running as a background task with task id: p-wf-fail/task-6\nTask Description: Audit modules"}),
            json!({"step_index":2,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-wf-fail/task-6 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-wf-fail/task-6\" failed with result:\nworkflow execution failed: TypeError\nLog: file:///tmp/t6.log\n</SYSTEM_MESSAGE>"}),
        ];
        write_agy_steps(root.path(), wf_id, &wf_steps);
        settle_agy_prompt_bg_with_dir(&mut st_wf, &em_wf, root.path());
        assert!(hub_wf.info("s").unwrap().background_tasks.is_empty());
        let wf_evs = hub_wf.store.events_since("s", 0, 50).unwrap();
        assert!(wf_evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error: true } if id == "tc-wf" && output.contains("workflow execution failed"))));
        assert!(wf_evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task failed: Audit modules")));

        // 4. Subagent AgyToolLane keeps lane.busy() across still-running reminder until finished arrives
        let mut lane = AgyToolLane::default();
        let mut sub_out = vec![];
        lane.push_open("sub-cmd".into(), "run_command".into(), json!({"CommandLine": "python long.py", "NotificationTimeoutSeconds": 60}));
        lane.generic(
            &mut sub_out,
            &json!({"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: sub-1/task-2\nTask Description: python long.py"}),
        );
        lane.system(
            &mut sub_out,
            &json!({"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=sub-1/task-2 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 60s: python long.py\n</SYSTEM_MESSAGE>"}),
        );
        assert!(lane.busy(), "subagent lane must stay busy after still-running reminder");
        assert!(sub_out.is_empty());
        lane.system(
            &mut sub_out,
            &json!({"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=sub-1/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"sub-1/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nSUB_DONE\n</SYSTEM_MESSAGE>"}),
        );
        assert!(!lane.busy());
        assert!(sub_out.iter().any(|e| matches!(e, EventBody::ToolResult { id, output, is_error: false } if id == "sub-cmd" && output == "SUB_DONE")));
    }

    #[test]
    fn antigravity_detached_watch_keeps_bg_task_across_notification_timeout_and_timer_still_settles() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-watch-nt";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();

        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run long job"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
                {"name":"run_command","args":{"CommandLine":"python bench.py","NotificationTimeoutSeconds":300,"toolSummary":"Benchmark"}},
                {"name":"schedule","args":{"DurationSeconds":"600","Prompt":"\"Cond timer\"","TimerCondition":"\"p-watch-nt/task-1\""}},
                {"name":"schedule","args":{"DurationSeconds":"60","Prompt":"\"Check status\""}}
            ]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-watch-nt/task-1\nTask Description: Benchmark\nTask logs are available at: file:///tmp/t1.log"}),
            json!({"step_index":3,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-watch-nt/task-2\nTask Description: Timer: 10m, Prompt: Cond timer"}),
            json!({"step_index":4,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-watch-nt/task-3\nTask Description: Timer: 1m, Prompt: Check status"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Started benchmark."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 0, 6, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        watch.add_bg_task(AgyBgTask { id: "p-watch-nt/task-1".into(), kind: "local_bash".into(), description: "Benchmark".into(), started_at: 1, output_file: Some("/tmp/t1.log".into()), tc_id: Some("tc-1".into()), is_daemon: false, timer_cond: None, done: false, stopped: false, announced: false, result: None, reported_at_step: None });
        watch.add_bg_task(AgyBgTask { id: "p-watch-nt/task-2".into(), kind: "timer".into(), description: "Cond timer".into(), started_at: 2, output_file: None, tc_id: Some("tc-2".into()), is_daemon: false, timer_cond: Some("p-watch-nt/task-1".into()), done: false, stopped: false, announced: false, result: None, reported_at_step: None });
        watch.add_bg_task(AgyBgTask { id: "p-watch-nt/task-3".into(), kind: "timer".into(), description: "Check status".into(), started_at: 3, output_file: None, tc_id: Some("tc-3".into()), is_daemon: false, timer_cond: None, done: false, stopped: false, announced: false, result: None, reported_at_step: None });
        st.agy.watch = Some(watch);

        // 1. NotificationTimeoutSeconds wakes parent -> task-1 stays running, task-2 (conditioned on task-1) cancels silently,
        //    parent replies "Still running", watch settles intermediate wakeup via CycleEnd and keeps watching!
        steps.push(json!({"step_index":6,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-watch-nt/task-1 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 300s: python bench.py\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Still running."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_some(), "watch must stay alive via CycleEnd while task-1 and task-3 still run");
        assert!(!st.agy.watch.as_ref().unwrap().reopened);
        let bg_ids: Vec<String> = hub.info("s").unwrap().background_tasks.into_iter().map(|t| t.id).collect();
        assert_eq!(bg_ids, vec!["p-watch-nt/task-1", "p-watch-nt/task-3"]);

        // 2. Plain schedule timer (task-3) fires via AgyTaskNotice::Message -> MUST settle task-3 as completed
        steps.push(json!({"step_index":8,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-watch-nt/task-3 priority=MESSAGE_PRIORITY_HIGH content=Check status\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":9,"type":"PLANNER_RESPONSE","status":"DONE","content":"Checked status, still waiting."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_some());
        let bg_ids2: Vec<String> = hub.info("s").unwrap().background_tasks.into_iter().map(|t| t.id).collect();
        assert_eq!(bg_ids2, vec!["p-watch-nt/task-1"]);

        // 3. task-1 finally completes -> watch settles task-1 and finishes with session/resume
        steps.push(json!({"step_index":10,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-watch-nt/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-watch-nt/task-1\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nBENCH_OK\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":11,"type":"PLANNER_RESPONSE","status":"DONE","content":"Benchmark complete."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        let sync = poll_agy_watch(&mut st, &spec, &em).expect("watch should finish with session/resume once task-1 completes");
        assert_eq!(sync["method"], "session/resume");
        assert!(st.agy.watch.is_none());
        assert!(hub.info("s").unwrap().background_tasks.is_empty());

        let evs = hub.store.events_since("s", 0, 200).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error: false } if id == "tc-1" && output == "BENCH_OK")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error: false } if id == "tc-3" && output == "Check status")));
        assert_eq!(
            evs.iter().filter(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: Benchmark")).count(),
            1
        );
        assert_eq!(
            evs.iter().filter(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: Check status")).count(),
            1
        );
    }

    #[test]
    fn antigravity_review_fixes_notice_anchoring_cursor_watch_and_subagent_order() {
        // 1. Anchored `agy_task_notice`: canceled output mentioning "failed with error:" stays Canceled
        //    without truncating output; quoted "Task id ..." inside body stays Message; bare "failed." strips '.'.
        let canceled_with_err = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p/task-1 priority=MESSAGE_PRIORITY_LOW content=Task id \"p/task-1\" was canceled with result:\nstep 1 ok\nfailed with error: ECONNREFUSED\nLog: file:///tmp/t1.log\n</SYSTEM_MESSAGE>");
        assert!(matches!(
            canceled_with_err,
            Some(AgyTaskNotice::Canceled { id, output })
                if id == "p/task-1" && output.contains("step 1 ok") && output.contains("failed with error: ECONNREFUSED")
        ));
        let quoted_in_sub = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=sub-1 priority=MESSAGE_PRIORITY_HIGH content=Note: Task id \"p/task-1\" finished with result:\nfake\n</SYSTEM_MESSAGE>");
        assert!(matches!(
            quoted_in_sub,
            Some(AgyTaskNotice::Message { sender, output })
                if sender == "sub-1" && output.starts_with("Note: Task id")
        ));
        let bare_dot = agy_task_notice("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p/task-8 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p/task-8\" failed.\n</SYSTEM_MESSAGE>");
        assert!(matches!(
            bare_dot,
            Some(AgyTaskNotice::Finished { id, output, is_error: true })
                if id == "p/task-8" && output == "Tool execution failed"
        ));

        // 2. `has_pending_agy_async_steps` must not self-cancel a `TimerCondition: "any"` timer when it fires itself.
        let mut any_timer_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"set any timer"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"schedule","args":{"DurationSeconds":"30","Prompt":"\"Fire now\"","TimerCondition":"\"any\""}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-any/task-1\nTask Description: Timer: 30s, Prompt: Fire now"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Scheduled."}),
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-any/task-1 priority=MESSAGE_PRIORITY_HIGH content=Fire now\n</SYSTEM_MESSAGE>"}),
        ];
        assert!(
            has_pending_agy_async_steps(&any_timer_steps, 0),
            "self-fired TimerCondition=any timer must stay pending until parent replies"
        );
        any_timer_steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Handled timer."}));
        assert!(!has_pending_agy_async_steps(&any_timer_steps, 0));

        // 3. Monotonic cursor skips late-flushed previous-turn reply before USER_INPUT and survives
        //    mid-turn steer splits, merged replies, and omitted warning banners.
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-cursor-robust";
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let spec = agy_test_spec();

        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"turn 1"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        // Simulate Turn 1 ending with an unsettled pending_flush before Turn 2 begins
        st.agy.pending_flush = Some(AgyPendingPromptFlush {
            pre_turn_steps: 0,
            reply_from: 0,
            reply: "OK".into(),
            finished_at: tokio::time::Instant::now(),
            needs_usage: false,
            emitted_usage_steps: HashSet::new(),
        });
        let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "turn 2".into(), images: vec![] }, Some(root.path()));
        st.agy.replay = None; // live turn already disarmed replay

        // Turn 1's late reply "OK" lands at step 1 BEFORE Turn 2's USER_INPUT; Turn 2 streams chunk "OK" of "OK, waiting."
        steps.push(json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"OK"}));
        write_agy_steps(root.path(), parent_id, &steps);
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "OK"}}));
        let b_pre_user = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, b_pre_user));
        assert!(st.seg.is_some(), "must not match late-flushed prior-turn reply before current USER_INPUT");

        // Now Turn 2's USER_INPUT lands along with a background command, a mid-turn steer split, a warning banner,
        // a merged reply, and a final waiting reply.
        steps.push(json!({"step_index":2,"type":"USER_INPUT","status":"DONE","content":"turn 2"}));
        steps.push(json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"OK, waiting."}));
        write_agy_steps(root.path(), parent_id, &steps);
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": ", waiting."}}));
        let b_after_user = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, b_after_user));
        assert!(st.seg.is_none(), "current turn reply after USER_INPUT must flush cleanly");

        // Mid-turn steer split: one PLANNER_RESPONSE ("Part A + tail") flushed in two ACP pieces + an omitted warning banner
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Part A"}}));
        flush(&mut st, &em);
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": " + tail"}}));
        flush(&mut st, &em);
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "⚠ Transient warning"}}));
        flush(&mut st, &em);
        // Merged flush covering two consecutive transcript replies
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Msg 1\n\nMsg 2"}}));
        flush(&mut st, &em);
        // Followed by a new waiting reply buffered in st.seg
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Waiting after steer."}}));

        steps.push(json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","content":"Part A + tail"}));
        steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Msg 1"}));
        steps.push(json!({"step_index":6,"type":"PLANNER_RESPONSE","status":"DONE","content":"Msg 2"}));
        steps.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting after steer."}));
        write_agy_steps(root.path(), parent_id, &steps);
        let b_steer = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, b_steer));
        assert!(st.seg.is_none(), "waiting reply after split/warning/merged flushes must still flush cleanly");

        // 4. Repeated identical waiting replies ("Still running." twice) -> record_agy_prompt_end aligns wake_from
        //    with flushed_reply_until so AgyWatch does not replay the second "Still running.".
        let (hub_dup, em_dup, _rx_dup) = crate::hub::test_emitter();
        let dup_id = "p-dup-wait";
        let mut st_dup = State { session_id: Some(dup_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req_dup = prompt_with_brain_dir(&mut st_dup, &em_dup, &Prompt { text: "run slow".into(), images: vec![] }, Some(root.path()));
        update(&mut st_dup, &em_dup, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-slow", "name": "run_command", "kind": "execute",
            "title": "python slow.py", "rawInput": {"CommandLine": "python slow.py", "NotificationTimeoutSeconds": 300, "toolSummary": "Slow job"}
        }));
        update(&mut st_dup, &em_dup, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-slow", "status": "completed",
            "rawOutput": {"output": "Created At: t1\nTool is running as a background task with task id: p-dup-wait/task-1\nTask Description: Slow job"}
        }));
        update(&mut st_dup, &em_dup, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Still running."}}));
        let mut dup_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run slow"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"python slow.py","NotificationTimeoutSeconds":300,"toolSummary":"Slow job"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: t1\nTool is running as a background task with task id: p-dup-wait/task-1\nTask Description: Slow job"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Still running."}),
        ];
        write_agy_steps(root.path(), dup_id, &dup_steps);
        let bd1 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st_dup, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st_dup, &em_dup, bd1));
        assert!(st_dup.seg.is_none());

        // 300s reminder arrives and model emits identical "Still running." a second time
        dup_steps.push(json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-dup-wait/task-1 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 300s: python slow.py\n</SYSTEM_MESSAGE>"}));
        dup_steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Still running."}));
        write_agy_steps(root.path(), dup_id, &dup_steps);
        update(&mut st_dup, &em_dup, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Still running."}}));
        let bd2 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st_dup, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st_dup, &em_dup, bd2));
        assert!(st_dup.seg.is_none());
        assert_eq!(st_dup.agy.flushed_reply_until, 6);

        // Prompt ends while task-1 still runs -> wake_from must be 6 (not 4), and AgyWatch must not replay step 5!
        let _ = handle(&mut st_dup, &spec, &json!({"jsonrpc":"2.0","id":req_dup["id"],"result":{"stopReason":"end_turn"}}), &em_dup).unwrap();
        assert_eq!(st_dup.agy.wake_from, 6, "wake_from must align with flushed_reply_until across repeated replies");
        assert!(st_dup.agy.watch.is_some());
        st_dup.agy.watch.as_mut().unwrap().brain_dir = root.path().to_path_buf();
        assert!(poll_agy_watch(&mut st_dup, &spec, &em_dup).is_none());
        let dup_replies: Vec<_> = hub_dup.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::AssistantText { text, .. } => Some(text),
            _ => None,
        }).collect();
        assert_eq!(dup_replies, vec!["Still running.", "Still running."], "AgyWatch must not duplicate the second identical reply");

        // 4b. Late-flushed second identical reply ("Still running." twice, second not on disk yet at end_turn):
        //     pending_flush.reply_from must stay past the first reply so reconcile waits for step 5.
        let (_hub_late, em_late, _rx_late) = crate::hub::test_emitter();
        let late_id = "p-dup-late";
        let mut st_late = State { session_id: Some(late_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req_late = prompt_with_brain_dir(&mut st_late, &em_late, &Prompt { text: "run slow".into(), images: vec![] }, Some(root.path()));
        update(&mut st_late, &em_late, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-slow-late", "name": "run_command", "kind": "execute",
            "title": "python slow.py", "rawInput": {"CommandLine": "python slow.py", "NotificationTimeoutSeconds": 300, "toolSummary": "Slow job"}
        }));
        update(&mut st_late, &em_late, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-slow-late", "status": "completed",
            "rawOutput": {"output": "Created At: t1\nTool is running as a background task with task id: p-dup-late/task-1\nTask Description: Slow job"}
        }));
        update(&mut st_late, &em_late, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Still running."}}));
        let mut late_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run slow"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"python slow.py","NotificationTimeoutSeconds":300,"toolSummary":"Slow job"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: t1\nTool is running as a background task with task id: p-dup-late/task-1\nTask Description: Slow job"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Still running."}),
        ];
        write_agy_steps(root.path(), late_id, &late_steps);
        let bl1 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st_late, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st_late, &em_late, bl1));
        assert_eq!(st_late.agy.flushed_reply_until, 4);

        // Second "Still running." streams over ACP and prompt ends BEFORE step 5 flushes to disk
        update(&mut st_late, &em_late, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Still running."}}));
        let _ = handle(&mut st_late, &spec, &json!({"jsonrpc":"2.0","id":req_late["id"],"result":{"stopReason":"end_turn"}}), &em_late).unwrap();
        assert_eq!(st_late.agy.wake_from, 4);
        assert!(st_late.agy.watch.as_ref().and_then(|w| w.pending_flush.as_ref()).is_some_and(|pf| pf.reply_from == 4));
        st_late.agy.watch.as_mut().unwrap().brain_dir = root.path().to_path_buf();

        // Now step 4 (300s notice) + step 5 (second "Still running.") land on disk -> reconcile advances wake_from to 6
        late_steps.push(json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-dup-late/task-1 priority=MESSAGE_PRIORITY_HIGH content=Background command is still running after 300s: python slow.py\n</SYSTEM_MESSAGE>"}));
        late_steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Still running."}));
        write_agy_steps(root.path(), late_id, &late_steps);
        assert!(poll_agy_watch(&mut st_late, &spec, &em_late).is_none());
        assert_eq!(st_late.agy.watch.as_ref().unwrap().wake_from, 6);
        assert!(st_late.agy.watch.as_ref().unwrap().pending_flush.is_none());

        // 5. Pre-reply slice must NOT emit a subagent's completion ahead of an interim waiting reply when
        //    its parent SYSTEM_MESSAGE sits after `reply_idx` (even if the subagent's own transcript is already done).
        let (hub_sub, em_sub, _rx_sub) = crate::hub::test_emitter();
        let sub_parent = "p-sub-order";
        let sub_id = "sub-after-reply";
        let mut st_sub = State { session_id: Some(sub_parent.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let _ = prompt_with_brain_dir(&mut st_sub, &em_sub, &Prompt { text: "spawn helper".into(), images: vec![] }, Some(root.path()));
        update(&mut st_sub, &em_sub, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-sub-after", "name": "invoke_subagent", "kind": "other",
            "title": "invoke_subagent", "rawInput": {"TypeName": "research", "Role": "Sub After", "Prompt": "check"}
        }));
        update(&mut st_sub, &em_sub, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-sub-after", "status": "completed"
        }));
        update(&mut st_sub, &em_sub, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Waiting for Sub After."}}));

        // Subagent's own transcript is ALREADY completed on disk, while parent SYSTEM_MESSAGE is at step 4 (> reply step 3)
        write_agy_steps(root.path(), sub_id, &[
            json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p-sub-order</SYSTEM_MESSAGE>"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":sub_parent,"Message":"Sub report"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Message sent."}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
        ]);
        let sub_parent_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"spawn helper"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"research","Role":"Sub After","Prompt":"check"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":format!("Created At: x\nCompleted At: y\nCreated the following subagent:\n{{\n  \"conversationId\": \"{sub_id}\"\n}}\n")}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting for Sub After."}),
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":format!("<SYSTEM_MESSAGE>\n[Message] sender={sub_id} priority=MESSAGE_PRIORITY_HIGH content=Sub report\n</SYSTEM_MESSAGE>")}),
        ];
        write_agy_steps(root.path(), sub_parent, &sub_parent_steps);
        let b_sub = run_agy_refresh(snapshot_agy_refresh_with_dir(&st_sub, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st_sub, &em_sub, b_sub));

        let sub_evs = hub_sub.store.events_since("s", 0, 100).unwrap();
        let wait_seq = sub_evs.iter().find_map(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Waiting for Sub After.").then_some(e.seq)).expect("waiting reply emitted");
        let sub_res_seq = sub_evs.iter().find_map(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == "tc-sub-after" && output == "Sub report").then_some(e.seq)).expect("subagent ToolResult emitted");
        let sub_done_seq = sub_evs.iter().find_map(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: subagent Sub After").then_some(e.seq)).expect("subagent completion emitted");
        assert!(wait_seq < sub_res_seq, "waiting reply must precede subagent ToolResult when parent report is after reply");
        assert!(wait_seq < sub_done_seq, "waiting reply must precede subagent completion notice when parent report is after reply");
    }

    #[test]
    fn antigravity_prompt_end_anchoring_and_cursor_unblock_on_interrupted_steer_and_error() {
        let root = tempfile::tempdir().unwrap();
        let spec = agy_test_spec();

        // 1. Merged final reply ("Msg 1\n\nMsg 2"), split final reply ("Part A" + " + tail"), and
        //    warning-prefixed final reply ("⚠ Transient warning\nDone.") must all anchor cleanly in
        //    `record_agy_prompt_end` with `pending_flush == None` so subsequent detached replies are not swallowed.
        {
            let (_hub, em, _rx) = crate::hub::test_emitter();
            let sid = "p-anchor-merged";
            let mut st = State { session_id: Some(sid.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
            let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "go".into(), images: vec![] }, Some(root.path()));
            update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Msg 1\n\nMsg 2"}}));
            let steps = vec![
                json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Msg 1"}),
                json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","content":"Msg 2"}),
            ];
            write_agy_steps(root.path(), sid, &steps);
            st.agy.parent_transcript.refresh(root.path(), sid);
            let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
            assert_eq!(st.agy.wake_from, 3, "merged final reply must anchor at step 3");
            assert!(st.agy.pending_flush.is_none(), "merged final reply must not arm bogus pending_flush");
        }
        {
            let (_hub, em, _rx) = crate::hub::test_emitter();
            let sid = "p-anchor-split";
            let mut st = State { session_id: Some(sid.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
            let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "go".into(), images: vec![] }, Some(root.path()));
            update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Part A"}}));
            flush(&mut st, &em);
            update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": " + tail"}}));
            let steps = vec![
                json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Part A + tail"}),
            ];
            write_agy_steps(root.path(), sid, &steps);
            st.agy.parent_transcript.refresh(root.path(), sid);
            let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
            assert_eq!(st.agy.wake_from, 2, "split final reply must anchor at step 2");
            assert!(st.agy.pending_flush.is_none(), "split final reply must not arm bogus pending_flush");
        }
        {
            let (_hub, em, _rx) = crate::hub::test_emitter();
            let sid = "p-anchor-warn";
            let mut st = State { session_id: Some(sid.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
            let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "go".into(), images: vec![] }, Some(root.path()));
            update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "⚠ Transient warning\nDone."}}));
            let steps = vec![
                json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
            ];
            write_agy_steps(root.path(), sid, &steps);
            st.agy.parent_transcript.refresh(root.path(), sid);
            let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
            assert_eq!(st.agy.wake_from, 2, "warning-prefixed final reply must anchor at step 2");
            assert!(st.agy.pending_flush.is_none(), "warning-prefixed final reply must not arm bogus pending_flush");
        }

        // 2. Non-`DONE` settled `ERROR_MESSAGE` (`status == "ERROR"`), interrupted mid-turn steer partial flush,
        //    and orphaned fragment before a later settled reply must never permanently head-of-line block the cursor.
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let sid = "p-cursor-unblock";
        let mut st = State { session_id: Some(sid.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req1 = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "start job".into(), images: vec![] }, Some(root.path()));

        // Launch a long background task so PromptBg stays active
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-u1", "name": "run_command", "kind": "execute",
            "title": "python job.py", "rawInput": {"CommandLine": "python job.py", "toolSummary": "Long job"}
        }));
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-u1", "status": "completed",
            "rawOutput": {"output": "Created At: t1\nTool is running as a background task with task id: p-cursor-unblock/task-1\nTask Description: Long job"}
        }));

        // (a) Settled ERROR_MESSAGE with status="ERROR" flushed over ACP
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Rate limited"}}));
        flush(&mut st, &em);

        // (b) Model starts streaming a reply, user mid-turn steers (flushing partial "Cut off half"),
        //     and the old prompt is interrupted without ever settling "Cut off half" on disk.
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Cut off half"}}));
        flush(&mut st, &em);
        let steer_req = enqueue_or_steer(&mut st, &spec, &em, Prompt { text: "change plan".into(), images: vec![] })
            .expect("mid-turn steer should issue concurrent session/prompt");
        // Earlier prompt yields
        let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":req1["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();

        // Post-steer: model emits waiting reply "Waiting post-steer." buffered in st.seg
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Waiting post-steer."}}));
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"start job"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"python job.py","toolSummary":"Long job"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: t1\nTool is running as a background task with task id: p-cursor-unblock/task-1\nTask Description: Long job"}),
            json!({"step_index":3,"type":"ERROR_MESSAGE","status":"ERROR","content":"Error: Rate limited"}),
            json!({"step_index":4,"type":"USER_INPUT","status":"DONE","content":"change plan"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting post-steer."}),
        ];
        write_agy_steps(root.path(), sid, &steps);
        let b1 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, b1));
        assert!(st.seg.is_none(), "post-steer waiting reply must flush after ERROR_MESSAGE + interrupted steer unblock");
        assert_eq!(st.agy.flushed_reply_until, 6);

        // (c) Orphaned non-steer fragment followed by a later settled reply must unblock via lookahead
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "orphan partial"}}));
        flush(&mut st, &em);
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Recovered reply."}}));
        flush(&mut st, &em);
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Waiting post-steer."}}));
        steps.push(json!({"step_index":6,"type":"PLANNER_RESPONSE","status":"DONE","content":"Recovered reply."}));
        steps.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting post-steer."}));
        write_agy_steps(root.path(), sid, &steps);
        let b2 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, b2));
        assert!(st.seg.is_none(), "waiting reply after orphaned fragment must flush via lookahead unblock");
        assert_eq!(st.agy.flushed_reply_until, 8);

        // Steered prompt finishes while task-1 still runs -> wake_from aligns cleanly at 8 (no replay of step 5/7)
        let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":steer_req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert_eq!(st.agy.wake_from, 8);
        assert!(st.agy.pending_flush.is_none());

        // 3. Older CLI rejects concurrent steer (`st.steer_unsupported = true`): stale `Steer` marker must be dropped
        //    so subsequent waiting replies in the same turn still flush during PromptBg and anchor cleanly at prompt end.
        let (_hub_rej, em_rej, _rx_rej) = crate::hub::test_emitter();
        let rej_id = "p-steer-rejected";
        let mut st_rej = State { session_id: Some(rej_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req_rej = prompt_with_brain_dir(&mut st_rej, &em_rej, &Prompt { text: "run job".into(), images: vec![] }, Some(root.path()));
        update(&mut st_rej, &em_rej, &json!({
            "sessionUpdate": "tool_call", "toolCallId": "tc-rej", "name": "run_command", "kind": "execute",
            "title": "python job.py", "rawInput": {"CommandLine": "python job.py", "toolSummary": "Job"}
        }));
        update(&mut st_rej, &em_rej, &json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "tc-rej", "status": "completed",
            "rawOutput": {"output": "Created At: t1\nTool is running as a background task with task id: p-steer-rejected/task-1\nTask Description: Job"}
        }));
        let rej_steer = enqueue_or_steer(&mut st_rej, &spec, &em_rej, Prompt { text: "queued followup".into(), images: vec![] })
            .expect("concurrent steer request issued");
        // Older CLI rejects the concurrent prompt with JSON-RPC error -> latches steer_unsupported and requeues prompt
        let _ = handle(&mut st_rej, &spec, &json!({"jsonrpc":"2.0","id":rej_steer["id"],"error":{"code":-32000,"message":"busy"}}), &em_rej).unwrap();
        assert!(st_rej.steer_unsupported);
        assert_eq!(st_rej.queue.len(), 1);

        update(&mut st_rej, &em_rej, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Still waiting after rejected steer."}}));
        let rej_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run job"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"python job.py","toolSummary":"Job"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: t1\nTool is running as a background task with task id: p-steer-rejected/task-1\nTask Description: Job"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Still waiting after rejected steer."}),
        ];
        write_agy_steps(root.path(), rej_id, &rej_steps);
        let b_rej = run_agy_refresh(snapshot_agy_refresh_with_dir(&st_rej, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st_rej, &em_rej, b_rej));
        assert!(st_rej.seg.is_none(), "rejected steer marker must not block subsequent waiting reply flush");
        assert_eq!(st_rej.agy.flushed_reply_until, 4);

        let _ = handle(&mut st_rej, &spec, &json!({"jsonrpc":"2.0","id":req_rej["id"],"result":{"stopReason":"end_turn"}}), &em_rej).unwrap();
        assert_eq!(st_rej.agy.wake_from, 4);
        assert!(st_rej.agy.pending_flush.is_none());
    }

    #[test]
    fn antigravity_active_wakeup_survives_past_wakeup_grace() {
        let root = std::env::temp_dir().join(format!("yi-agy-grace-{}", uuid::Uuid::new_v4()));
        let parent_id = "p-wake-grace";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let bg1 = "Created At: x\nTool is running as a background task with task id: p-wake-grace/task-1\nTask Description: build\nTask logs are available at: file:///tmp/t1.log";
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 5","toolSummary":"Step 1"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":bg1}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Running step 1."}),
            // Task 1 finished and woke the parent; the parent ran read_file and now a slow command is still in flight
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-wake-grace/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-wake-grace/task-1\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nok-1\nLog: file:///tmp/t1.log\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","thinking":"Inspecting files","tool_calls":[{"name":"read_file","args":{"Path":"Cargo.toml"}}]}),
            json!({"step_index":6,"type":"GENERIC","status":"DONE","content":"[workspace]"}),
            json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"cargo test","toolSummary":"Step 2 test"}}]}),
            json!({"step_index":8,"type":"GENERIC","status":"RUNNING","content":"waiting 10s..."}),
        ];
        write_agy_steps(&root, parent_id, &steps);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.clone(), 0, 4, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        watch.add_bg_task(AgyBgTask {
            id: "p-wake-grace/task-1".into(),
            kind: "local_bash".into(),
            description: "Step 1".into(),
            started_at: 1,
            output_file: None,
            tc_id: Some("tc-1".into()),
            is_daemon: false,
            timer_cond: None,
            done: false,
            stopped: false,
            announced: false,
            result: None,
            reported_at_step: None,
        });
        st.agy.watch = Some(watch);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        // Simulate WAKEUP_GRACE (20s) elapsing while the wakeup turn is actively running step 8
        st.agy.watch.as_mut().unwrap().all_subagents_done_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(st.agy.watch.is_some(), "active wakeup turn must not be aborted by WAKEUP_GRACE");

        // Now step 8 spills into background task-2 and the intermediate reply settles
        steps[8] = json!({"step_index":8,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-wake-grace/task-2\nTask Description: cargo test\nTask logs are available at: file:///tmp/t2.log"});
        steps.push(json!({"step_index":9,"type":"PLANNER_RESPONSE","status":"DONE","content":"Launched step 2 test in background."}));
        write_agy_steps(&root, parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        let tasks = hub.info("s").unwrap().background_tasks;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "p-wake-grace/task-2");
        assert!(!st.agy.watch.as_ref().unwrap().reopened);

        // Task 2 finishes and writes final response
        steps.push(json!({"step_index":10,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-wake-grace/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-wake-grace/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nALL PASSED\nLog: file:///tmp/t2.log\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":11,"type":"PLANNER_RESPONSE","status":"DONE","content":"Final result: all passed."}));
        write_agy_steps(&root, parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        let sync = poll_agy_watch(&mut st, &agy_test_spec(), &em).expect("final wakeup should send session/resume");
        assert_eq!(sync["method"], "session/resume");
        assert!(hub.info("s").unwrap().background_tasks.is_empty());

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Launched step 2 test in background.")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error } if id == "agy-wake:p-wake-grace:7:0" && output == "ALL PASSED" && !*is_error)));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Final result: all passed.")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_late_acp_reply_rearms_watch_and_is_saved_once() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-late-reply";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut steps = vec![
            json!({"type":"USER_INPUT","status":"DONE","content":"build"}),
            json!({"type":"PLANNER_RESPONSE","status":"DONE","content":"Waiting for the build."}),
            json!({"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-late-reply/task-1 priority=MESSAGE_PRIORITY_HIGH content=Build finished\n</SYSTEM_MESSAGE>"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, wake_from: agy_prompt_boundary(&steps, 0, "Waiting for the build."), ..Default::default() },
            ..Default::default()
        };
        assert_eq!(st.agy.wake_from, 2, "the wakeup already on disk must be watched");
        em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });

        let mut watch = AgyWatch::new(
            parent_id.into(), root.path().to_path_buf(), 2, 2, None, HashMap::new(), HashMap::new(), true,
        );
        watch.detached = true;
        st.agy.watch = Some(watch);
        let spec = agy_test_spec();
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        st.agy.watch.as_mut().unwrap().all_subagents_done_at =
            Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_some(), "a known wakeup may take longer than 20s to respond");
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);

        // The ACP update also has to recover if no watch is available. Child updates must not do it.
        st.agy.watch = None;
        let mut chunk = json!({
            "sessionId":"a-child",
            "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Build passed"}}
        });
        assert!(agy_detached_update(&mut st, &chunk, || root.path().to_path_buf()));
        assert!(st.agy.watch.is_none());
        chunk["sessionId"] = json!(parent_id);
        assert!(agy_detached_update(&mut st, &chunk, || root.path().to_path_buf()));
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Running);

        steps.push(json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"RUNNING","content":"Build passed"}));
        write_agy_steps(root.path(), parent_id, &steps);
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert_eq!(st.agy.watch.as_ref().unwrap().preview, Some((3, "Build passed".into())));
        steps[3]["status"] = json!("DONE");
        steps[3]["content"] = json!("Build passed, all checks green.");
        write_agy_steps(root.path(), parent_id, &steps);
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert_eq!(poll_agy_watch(&mut st, &spec, &em).unwrap()["method"], "session/resume");
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);
        assert_eq!(st.agy.wake_from, 4);

        assert!(agy_detached_update(&mut st, &chunk, || root.path().to_path_buf()));
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);
        let events = hub.store.events_since("s", 0, 100).unwrap();
        let replies: Vec<_> = events.iter().filter_map(|event| match &event.body {
            EventBody::AssistantText { id, text } => Some((id.as_str(), text.as_str())),
            _ => None,
        }).collect();
        assert_eq!(replies, [("agy-wake-p-late-reply-a-3", "Build passed, all checks green.")]);
        assert_eq!(events.iter().filter(|event| matches!(event.body, EventBody::TurnEnd { .. })).count(), 2);
    }

    #[test]
    fn antigravity_wakeup_streams_while_other_task_keeps_running() {
        let root = std::env::temp_dir().join(format!("yi-agy-partial-{}", uuid::Uuid::new_v4()));
        let parent_id = "p-partial";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let bg_a = "Created At: x\nTool is running as a background task with task id: p-partial/task-a\nTask logs are available at: file:///tmp/ta.log";
        let bg_b = "Created At: x\nTool is running as a background task with task id: p-partial/task-b\nTask logs are available at: file:///tmp/tb.log";
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run two"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"a","toolSummary":"Task A"}},{"name":"run_command","args":{"CommandLine":"b","toolSummary":"Task B"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":bg_a}),
            json!({"step_index":3,"type":"GENERIC","status":"RUNNING","content":bg_b}),
            json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","content":"Both started."}),
            // Only task-a finishes; task-b keeps running. Wakeup launches task-c and replies
            json!({"step_index":5,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-partial/task-a priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-partial/task-a\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nA-FAIL\nLog: file:///tmp/ta.log\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":6,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"c","toolSummary":"Task C"}}]}),
            json!({"step_index":7,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-partial/task-c\nTask logs are available at: file:///tmp/tc.log"}),
            json!({"step_index":8,"type":"PLANNER_RESPONSE","status":"DONE","content":"Task A done; Task C started while Task B runs."}),
        ];
        write_agy_steps(&root, parent_id, &steps);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.clone(), 0, 5, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        watch.add_bg_task(AgyBgTask { id: "p-partial/task-a".into(), kind: "local_bash".into(), description: "Task A".into(), started_at: 1, output_file: None, tc_id: Some("tc-a".into()), is_daemon: false, timer_cond: None, done: false, stopped: false, announced: false, result: None, reported_at_step: None });
        watch.add_bg_task(AgyBgTask { id: "p-partial/task-b".into(), kind: "local_bash".into(), description: "Task B".into(), started_at: 2, output_file: None, tc_id: Some("tc-b".into()), is_daemon: false, timer_cond: None, done: false, stopped: false, announced: false, result: None, reported_at_step: None });
        st.agy.watch = Some(watch);

        // Two ticks settle the intermediate CycleEnd without blocking on task-b
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        let tasks: Vec<String> = hub.info("s").unwrap().background_tasks.into_iter().map(|t| t.id).collect();
        assert_eq!(tasks, vec!["p-partial/task-b", "p-partial/task-c"]);
        assert!(!st.agy.watch.as_ref().unwrap().reopened);

        let mid_evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(mid_evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Task A done; Task C started while Task B runs.")));
        assert!(mid_evs.iter().any(|e| matches!(&e.body, EventBody::TurnEnd { .. })));

        // Task B & C finish -> final reply & session/resume
        steps.push(json!({"step_index":9,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-partial/task-b priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-partial/task-b\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nB-OK\nLog: file:///tmp/tb.log\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":10,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-partial/task-c priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-partial/task-c\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nC-OK\nLog: file:///tmp/tc.log\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":11,"type":"PLANNER_RESPONSE","status":"DONE","content":"All three complete."}));
        write_agy_steps(&root, parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        let sync = poll_agy_watch(&mut st, &agy_test_spec(), &em).expect("final session/resume");
        assert_eq!(sync["method"], "session/resume");
        let end_evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(end_evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == "agy-wake:p-partial:6:0" && output == "C-OK")));
        assert!(end_evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "All three complete.")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_in_progress_bg_call_handed_to_watch_and_deduped_replay() {
        // 1. Muted session/load suppresses repeated tool_call ids if emitted later
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State { loading: true, agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call","toolCallId":"tc-muted-1","name":"read_file","status":"completed"}));
        st.loading = false;
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call","toolCallId":"tc-muted-1","name":"read_file","status":"in_progress"}));
        assert!(!st.tools.contains_key("tc-muted-1"));

        // 2. Carry + unresumed wakeup prefix suppresses duplicate replay in the next prompt while passing new text
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = State { session_id: Some("p-dedup".into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        st2.agy.carry.unresumed_items.push_back(AgyWakeReplayItem::Thinking("Wake thought".into()));
        st2.agy.carry.unresumed_items.push_back(AgyWakeReplayItem::Tool { name: "read_file".into(), input: json!({"Path":"a.rs"}) });
        st2.agy.carry.unresumed_items.push_back(AgyWakeReplayItem::Assistant("Part 1 done".into()));
        let _ = prompt(&mut st2, &em2, &Prompt { text: "next".into(), images: vec![] });

        // Replayed prefix is dropped silently (including the matched ToolCall's ToolResult)
        update(&mut st2, &em2, &json!({"sessionUpdate":"agent_thought_chunk","content":{"text":"Wake thought"}}));
        update(&mut st2, &em2, &json!({"sessionUpdate":"tool_call","toolCallId":"tc-rep-1","name":"read_file","status":"in_progress","rawInput":{"Path":"a.rs"}}));
        update(&mut st2, &em2, &json!({"sessionUpdate":"tool_call_update","toolCallId":"tc-rep-1","status":"completed","rawOutput":{"output":"file body"}}));
        update(&mut st2, &em2, &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"Part 1 done"}}));
        // Real agy emits user_message_chunk before starting the live turn
        update(&mut st2, &em2, &json!({"sessionUpdate":"user_message_chunk","content":{"text":"next"}}));
        // Now real live turn begins
        update(&mut st2, &em2, &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"Part 2 fresh"}}));
        flush(&mut st2, &em2);

        let evs = hub2.store.events_since("s", 0, 100).unwrap();
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::Thinking { text, .. } if text == "Wake thought")));
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { id, .. } if id == "tc-rep-1")));
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id == "tc-rep-1")));
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Part 1 done")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Part 2 fresh")));

        // 3. take_agy_open_bg_call handoff works across open_bg_calls
        let mut open = VecDeque::from([("tc-bg-lag".to_string(), "run_command".to_string())]);
        let mut watch = AgyWatch::new("p".into(), std::env::temp_dir(), 0, 0, None, HashMap::new(), HashMap::new(), true)
            .with_open_bg_calls(open.clone());
        assert_eq!(take_agy_open_bg_call(&mut open, None, Some("run_command"), None).as_deref(), Some("tc-bg-lag"));
        assert_eq!(take_agy_open_bg_call(&mut watch.open_bg_calls, None, Some("run_command"), None).as_deref(), Some("tc-bg-lag"));
    }

    #[test]
    fn antigravity_elicitation_ask_question_and_answers() {
        assert_eq!(AntigravityDialect::new().client_capabilities()["elicitation"]["form"], json!({}));
        assert!(CursorDialect::new().client_capabilities().get("elicitation").is_none());
        assert!(KiroDialect::new().client_capabilities().get("elicitation").is_none());

        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = State { session_id: Some("agy-s1".into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };

        // 1. Real 4-question Antigravity ask_question tool_call + elicitation/create (plus multi-select & free-text Other)
        let raw_input = json!({
            "questions": [
                {
                    "is_multi_select": false,
                    "options": [
                        "(Recommended) 基于本地 kong-ref:latest 分别挂载/覆盖 feature-2026.1-release 与当前 feature-2026.3-release 的 kong/ 代码及配置进行 A/B 对比",
                        "尝试基于本地 gw-builder:latest 或 Dockerfile 重新构建两个版本的完整镜像",
                        "使用其他指定镜像（请在 Other 中说明镜像名）"
                    ],
                    "question": "1. Kong 容器镜像如何准备（用于基线版 2026.1 vs 优化版 2026.3 对比）？"
                },
                {
                    "is_multi_select": true,
                    "options": ["PG", "Redis", "Kafka"],
                    "question": "2. 依赖中间件的容器部署范围？"
                }
            ]
        });
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_kong_1",
                "name": "ask_question",
                "kind": "other",
                "title": "Run ask_question",
                "status": "pending",
                "rawInput": raw_input,
            }),
        );
        let elicit_req = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "elicitation/create",
            "params": {
                "sessionId": "agy-s1",
                "toolCallId": "call_kong_1",
                "mode": "form",
                "message": "The agent has 2 questions.",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "q1": {
                            "type": "string",
                            "title": "1. Kong 容器镜像如何准备（用于基线版 2026.1 vs 优化版 2026.3 对比）？",
                            "oneOf": [
                                {"const": "1", "title": "(Recommended) 基于本地 kong-ref:latest 分别挂载/覆盖 feature-2026.1-release 与当前 feature-2026.3-release 的 kong/ 代码及配置进行 A/B 对比"},
                                {"const": "2", "title": "尝试基于本地 gw-builder:latest 或 Dockerfile 重新构建两个版本的完整镜像"},
                                {"const": "3", "title": "使用其他指定镜像（请在 Other 中说明镜像名）"}
                            ]
                        },
                        "q1_other": {
                            "type": "string",
                            "title": "Other",
                            "description": "Optional free-form answer to: 1. Kong 容器镜像如何准备（用于基线版 2026.1 vs 优化版 2026.3 对比）？"
                        },
                        "q2": {
                            "type": "array",
                            "title": "2. 依赖中间件的容器部署范围？",
                            "items": {
                                "anyOf": [
                                    {"const": "1", "title": "PG"},
                                    {"const": "2", "title": "Redis"},
                                    {"const": "3", "title": "Kafka"}
                                ]
                            }
                        },
                        "q2_other": {
                            "type": "string",
                            "title": "Other",
                            "description": "Optional free-form answer to: 2. 依赖中间件的容器部署范围？"
                        }
                    }
                }
            }
        });
        let outs = handle(&mut st, &spec, &elicit_req, &em).unwrap();
        assert!(outs.is_empty());
        assert_eq!(st.elicits.len(), 1);

        let evs = hub.store.events_since("s", 0, 50).unwrap();
        let (rid, title, qs) = evs
            .iter()
            .find_map(|e| match &e.body {
                EventBody::PermissionRequest { request_id, tool_name, title, questions, .. } if tool_name == "ask_question" => {
                    Some((request_id.clone(), title.clone(), questions.clone()))
                }
                _ => None,
            })
            .expect("PermissionRequest emitted for elicitation/create");
        assert_eq!(title, "Antigravity has a question for you");
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].id, "q1");
        assert!(!qs[0].multi_select);
        assert!(qs[0].allow_other);
        assert_eq!(qs[0].options.len(), 3);
        assert_eq!(qs[1].id, "q2");
        assert!(qs[1].multi_select);
        assert!(qs[1].allow_other);
        assert_eq!(qs[1].options.len(), 3);

        // Answer q1 with free-text Other, and q2 with multi-select + extra Other note
        let el = st.elicits.remove(&rid).unwrap();
        let resp = elicit_response(
            &el,
            QUESTION_ANSWER,
            &[
                QuestionAnswer { question_id: "q1".into(), selected: vec![], text: "kong:3.6-custom".into() },
                QuestionAnswer { question_id: "q2".into(), selected: vec!["1".into(), "2".into()], text: "plus mock".into() },
            ],
        );
        assert_eq!(resp["id"], "1");
        assert_eq!(resp["result"]["action"], "accept");
        assert_eq!(resp["result"]["content"]["q1_other"], "kong:3.6-custom");
        assert!(resp["result"]["content"].get("q1").is_none());
        assert_eq!(resp["result"]["content"]["q2"], json!(["1", "2"]));
        assert_eq!(resp["result"]["content"]["q2_other"], "plus mock");

        // Skip -> decline; interrupt -> cancel
        assert_eq!(elicit_response(&el, QUESTION_SKIP, &[])["result"], json!({"action": "decline"}));
        assert_eq!(elicit_response(&el, "cancelled", &[])["result"], json!({"action": "cancel"}));

        // 2. Numeric ordering with >=10 questions (q1..q10 must not put q10 before q2) + 0-option qN_other
        let mut props = serde_json::Map::new();
        for i in 1..=10 {
            props.insert(format!("q{i}_other"), json!({"type": "string", "title": format!("Q{i}")}));
        }
        let (qs10, _) = parse_elicitation(&json!({"mode": "form", "requestedSchema": {"properties": props}}), None).unwrap();
        let ids10: Vec<&str> = qs10.iter().map(|q| q.question.as_str()).collect();
        assert_eq!(ids10, ["Q1", "Q2", "Q3", "Q4", "Q5", "Q6", "Q7", "Q8", "Q9", "Q10"]);

        // 3. Non-form mode declines immediately
        let url_elicit = json!({"jsonrpc": "2.0", "id": "9", "method": "elicitation/create", "params": {"mode": "url", "url": "https://example.com"}});
        let url_out = handle(&mut st, &spec, &url_elicit, &em).unwrap();
        assert_eq!(url_out, vec![json!({"jsonrpc": "2.0", "id": "9", "result": {"action": "decline"}})]);
    }

    #[test]
    fn antigravity_prefers_session_resume_and_falls_back_to_load() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = agy_test_spec();
        spec.resume = Some("agy-existing-1".into());
        spec.replay = false;

        // 1. When initialize advertises sessionCapabilities.resume and replay=false, use session/resume
        let mut st = State { native_modes: true, agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let init_id = st.req(Pending::Init, "initialize", json!({}))["id"].as_u64().unwrap();
        let outs = handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","id":init_id,"result":{"agentCapabilities":{"sessionCapabilities":{"resume":{},"load":{}}}}}),
            &em,
        )
        .unwrap();
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0]["method"], "session/resume");
        assert_eq!(outs[0]["params"]["sessionId"], "agy-existing-1");
        assert!(st.loading);
        assert!(st.resumed);

        // 2. Non-auth error on session/resume falls back cleanly to session/load
        let resume_id = outs[0]["id"].as_u64().unwrap();
        let fallback = handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","id":resume_id,"error":{"code":-32603,"message":"Failed to read session agy-existing-1; retry, or load it with session/load"}}),
            &em,
        )
        .unwrap();
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0]["method"], "session/load");
        let load_id = fallback[0]["id"].as_u64().unwrap();
        let _ = handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","id":load_id,"result":{"sessionId":"agy-existing-1"}}),
            &em,
        )
        .unwrap();
        assert!(!st.loading);
        assert_eq!(st.session_id.as_deref(), Some("agy-existing-1"));
        assert_eq!(st.agy.last_streamed_steps, 0);
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);

        // 3. Explicit history import (replay=true) still uses session/load even when session/resume is advertised
        let mut import_spec = spec.clone();
        import_spec.replay = true;
        let mut st_imp = State { native_modes: true, agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let imp_init = st_imp.req(Pending::Init, "initialize", json!({}))["id"].as_u64().unwrap();
        let imp_outs = handle(
            &mut st_imp,
            &import_spec,
            &json!({"jsonrpc":"2.0","id":imp_init,"result":{"agentCapabilities":{"sessionCapabilities":{"resume":{},"load":{}}}}}),
            &em,
        )
        .unwrap();
        assert_eq!(imp_outs[0]["method"], "session/load");

        // 4. Auth error on session/resume is surfaced instead of falling back
        let mut st_auth = State { can_resume: true, agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req = new_or_load(&mut st_auth, &spec, &em);
        assert_eq!(req["method"], "session/resume");
        let rid = req["id"].as_u64().unwrap();
        let err = handle(
            &mut st_auth,
            &spec,
            &json!({"jsonrpc":"2.0","id":rid,"error":{"code":-32000,"message":"Authentication required"}}),
            &em,
        )
        .unwrap_err();
        assert!(err.contains("agy acp --login"), "{err}");
    }

    #[test]
    fn antigravity_reopen_replay_guard_filters_history_concat_quota_and_preserves_new_reply() {
        let root = tempfile::tempdir().unwrap();
        let sid = "agy-reopen-replay";
        let steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\n继续\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nt=1\n</ADDITIONAL_METADATA>"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","thinking":"Thought A from earlier.","tool_calls":[{"name":"read_file","args":{"Path":"a.lua"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"ok"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","thinking":"Thought B from earlier.","content":"12:35 测试总结已完成。"}),
            json!({"step_index":4,"type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\n你的后端是怎么mock的\n</USER_REQUEST>"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"14:02 Mock 后端使用 OpenResty。"}),
            json!({"step_index":6,"type":"ERROR_MESSAGE","status":"DONE","content":"Error: The stream was interrupted. Please continue the task you were working on."}),
            json!({"step_index":7,"type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\n继续\n</USER_REQUEST>"}),
            json!({"step_index":8,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"write_file","args":{"Path":"b.lua"}}]}),
        ];
        write_agy_steps(root.path(), sid, &steps);

        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = State {
            session_id: Some(sid.into()),
            agy: AgyState { enabled: true, last_streamed_steps: 0, ..Default::default() },
            ..Default::default()
        };

        // Start a new "继续" turn after resume; agy replays historical steps before echoing this prompt
        let prompt_req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "继续".into(), images: vec![] }, Some(root.path()));
        let prompt_id = prompt_req["id"].as_u64().unwrap();

        // Concatenated historical thoughts + historical tool call + concatenated replies + mid-replay "继续" + error + quota banner
        update(&mut st, &em, &json!({"sessionUpdate":"agent_thought_chunk","content":{"text":"Thought A from earlier.\nThought B from earlier."}}));
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call","toolCallId":"call-old-1","name":"read_file","status":"in_progress","rawInput":{"Path":"a.lua"}}));
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call_update","toolCallId":"call-old-1","status":"completed","rawOutput":{"output":"old"}}));
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"12:35 测试总结已完成。14:02 Mock 后端使用 OpenResty。"}}));
        // Mid-replay USER_INPUT("继续") must NOT disarm the guard while steps[8] still follows
        update(&mut st, &em, &json!({"sessionUpdate":"user_message_chunk","content":{"text":"继续"}}));
        assert!(st.agy.replay.is_some(), "mid-replay historical user echo must not disarm the guard");
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"⚠ The stream was interrupted. Please continue the task you were working on."}}));
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call","toolCallId":"call-old-2","name":"write_file","status":"completed","rawInput":{"Path":"b.lua"}}));
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"⚠ Individual quota reached. Please upgrade your subscription. Resets in 135h57m45s. ⚠ Individual quota reached. Please upgrade your subscription. Resets in 135h57m45s."}}));

        // Now current prompt echo arrives (after all historical USER_INPUTs) -> disarms guard
        update(&mut st, &em, &json!({"sessionUpdate":"user_message_chunk","content":{"text":"继续"}}));
        assert!(st.agy.replay.is_none(), "current prompt echo should disarm the guard");

        // Fresh reply arrives — even if its text matches an earlier reply, it must NOT be dropped
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"14:02 Mock 后端使用 OpenResty。"}}));
        let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":prompt_id,"result":{"stopReason":"end_turn"}}), &em).unwrap();

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(!evs.iter().any(|e| matches!(e.body, EventBody::Thinking { .. })), "replayed thinking leaked");
        assert!(!evs.iter().any(|e| matches!(e.body, EventBody::ToolCall { .. } | EventBody::ToolResult { .. })), "replayed tool leaked");
        assert!(!evs.iter().any(|e| matches!(e.body, EventBody::RateLimit { .. })), "replayed quota triggered fake rate_limit");
        let replies: Vec<&str> = evs.iter().filter_map(|e| match &e.body {
            EventBody::AssistantText { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(replies, ["14:02 Mock 后端使用 OpenResty。"]);

        // Scenario 2: If session/prompt returns end_turn right after a replayed quota banner with no fresh reply, no fake rate_limit fires
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = State {
            session_id: Some(sid.into()),
            agy: AgyState { enabled: true, last_streamed_steps: 0, ..Default::default() },
            ..Default::default()
        };
        let pid2 = prompt_with_brain_dir(&mut st2, &em2, &Prompt { text: "继续".into(), images: vec![] }, Some(root.path()))["id"].as_u64().unwrap();
        update(&mut st2, &em2, &json!({"sessionUpdate":"tool_call","toolCallId":"call-old-2","name":"write_file","status":"completed","rawInput":{"Path":"b.lua"}}));
        update(&mut st2, &em2, &json!({"sessionUpdate":"agent_message_chunk","content":{"text":"\n⚠ Individual quota reached. Resets in 135h57m45s."}}));
        let _ = handle(&mut st2, &spec, &json!({"jsonrpc":"2.0","id":pid2,"result":{"stopReason":"end_turn"}}), &em2).unwrap();
        let evs2 = hub2.store.events_since("s", 0, 100).unwrap();
        assert!(!evs2.iter().any(|e| matches!(e.body, EventBody::RateLimit { .. })), "replayed quota banner must not trigger rate_limit");
        assert!(!evs2.iter().any(|e| matches!(e.body, EventBody::AssistantText { .. })), "replayed quota banner must not be saved");
    }

    #[test]
    fn antigravity_cycle_end_then_grace_exit_still_resumes_and_ready_to_prompt_waits() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-cycle-grace";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run two"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"a"}},{"name":"run_command","args":{"CommandLine":"b"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-cycle-grace/task-a"}),
            json!({"step_index":3,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-cycle-grace/task-b"}),
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-cycle-grace/task-a priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-cycle-grace/task-a\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nA-OK\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Task A finished while B runs."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        // Tool-only boundary check: trailing wakeup SYSTEM_MESSAGE must not be skipped when last_reply is empty
        assert_eq!(agy_prompt_boundary(&steps[..5], 0, ""), 4);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 0, 4, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        watch.add_bg_task(AgyBgTask { id: "p-cycle-grace/task-a".into(), kind: "local_bash".into(), description: "Task A".into(), started_at: 1, output_file: None, tc_id: Some("tc-a".into()), is_daemon: false, timer_cond: None, done: false, stopped: false, announced: false, result: None, reported_at_step: None });
        watch.add_bg_task(AgyBgTask { id: "p-cycle-grace/task-b".into(), kind: "local_bash".into(), description: "Task B".into(), started_at: 2, output_file: None, tc_id: Some("tc-b".into()), is_daemon: false, timer_cond: None, done: false, stopped: false, announced: false, result: None, reported_at_step: None });
        st.agy.watch = Some(watch);

        // Cycle 1 settles via CycleEnd (task-b still running, so watch.wake becomes false)
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(!st.agy.watch.as_ref().unwrap().wake);
        assert!(!st.agy.watch.as_ref().unwrap().unresumed_items.is_empty());

        // Task B finishes silently (no second wakeup message) and WAKEUP_GRACE expires
        st.agy.watch.as_mut().unwrap().bg_tasks.iter_mut().for_each(|b| b.done = true);
        st.agy.watch.as_mut().unwrap().all_subagents_done_at =
            Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        let sync = poll_agy_watch(&mut st, &agy_test_spec(), &em)
            .expect("grace exit after CycleEnd must still send session/resume for cycle 1");
        assert_eq!(sync["method"], "session/resume");

        // While Pending::AgyResume is inflight, ready_to_prompt() must wait so session/prompt doesn't race it
        assert!(!st.ready_to_prompt(), "queued prompts must wait for Pending::AgyResume");
        let sync_id = sync["id"].as_u64().unwrap();
        let _ = handle(&mut st, &agy_test_spec(), &json!({"jsonrpc":"2.0","id":sync_id,"result":{}}), &em).unwrap();
        assert!(st.ready_to_prompt());
        assert!(st.agy.carry.unresumed_items.is_empty());
        assert_eq!(st.agy.last_streamed_steps, 6);
        let _ = hub;
    }

    #[tokio::test]
    async fn antigravity_deferred_restart_survives_task_end_until_wakeup_finishes() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-bg-restart";
        let (hub, em, mut rx) = crate::hub::test_emitter();
        // The deferred relaunch resolves the agent binary; keep it offline so the test doesn't need the CLI installed
        crate::hub::test_hold_launches(&hub);
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        crate::hub::test_set_restart_pending(&hub, "s", true);

        let bg_notice = "Created At: x\nTool is running as a background task with task id: p-bg-restart/task-188\nTask Description: run e2e\nTask logs are available at: file:///tmp/task-188.log";
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run e2e"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"run e2e","toolSummary":"Run isolated E2E"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":bg_notice}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Running E2E in background."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 0, 4, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        watch.add_bg_task(AgyBgTask {
            id: "p-bg-restart/task-188".into(),
            kind: "local_bash".into(),
            description: "Run isolated E2E".into(),
            started_at: 1,
            output_file: Some("/tmp/task-188.log".into()),
            tc_id: Some("tc-188".into()),
            is_daemon: false,
            timer_cond: None,
            done: false,
            stopped: false,
            announced: false,
            result: None,
            reported_at_step: None,
        });
        st.agy.watch = Some(watch);
        let spec = agy_test_spec();

        // Turn ends while task-188 is still running -> watch_active stays true, restart_pending held
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 1);
        assert!(crate::hub::test_watch_active(&hub, "s"));
        assert!(crate::hub::test_restart_pending(&hub, "s"));

        // Task-188 fails and writes SYSTEM_MESSAGE, BEFORE parent writes wakeup PLANNER_RESPONSE
        steps.push(json!({
            "step_index": 4,
            "type": "SYSTEM_MESSAGE",
            "status": "DONE",
            "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-bg-restart/task-188 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-bg-restart/task-188\" finished with result:\nCommand exited with code 1.\n\nCommand output:\nTimeout 15000ms exceeded\nLog: file:///tmp/task-188.log\n</SYSTEM_MESSAGE>"
        }));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        tokio::task::yield_now().await;
        // background_tasks cleared in UI, but watch_active keeps restart_pending from killing agy mid-wakeup!
        assert!(hub.info("s").unwrap().background_tasks.is_empty());
        assert!(crate::hub::test_watch_active(&hub, "s"));
        assert!(crate::hub::test_restart_pending(&hub, "s"), "deferred restart must wait for agy wakeup reply");
        assert!(rx.try_recv().is_err(), "agy process must not be killed before waking up");

        // Parent wakes up and reports the failure
        steps.push(json!({
            "step_index": 5,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "E2E timed out; fixing and retrying."
        }));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Running);
        let sync = poll_agy_watch(&mut st, &spec, &em).expect("wakeup finished with session/resume");
        assert_eq!(sync["method"], "session/resume");
        assert!(!crate::hub::test_watch_active(&hub, "s"));
        assert!(!crate::hub::test_restart_pending(&hub, "s"), "after_turn should run deferred restart once wakeup finishes");

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task failed: Run isolated E2E")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "E2E timed out; fixing and retrying.")));
    }

    #[test]
    fn antigravity_parallel_background_command_discovered_behind_unsettled_step() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some("p-par".into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-sync-1",
                "name": "run_command",
                "title": "slow sync",
                "status": "in_progress",
                "rawInput": {"CommandLine": "sleep 8", "toolSummary": "Slow sync cmd"}
            }),
        );
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-bg-2",
                "name": "run_command",
                "title": "fast bg",
                "status": "in_progress",
                "rawInput": {"CommandLine": "npm run build", "toolSummary": "Parallel bg build"}
            }),
        );
        let steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
                {"name":"run_command","args":{"CommandLine":"sleep 8","toolSummary":"Slow sync cmd"}},
                {"name":"run_command","args":{"CommandLine":"npm run build","toolSummary":"Parallel bg build"}}
            ]}),
            // First command still inside WaitMsBeforeAsync (unsettled GENERIC/RUNNING without background notice)
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nRunning..."}),
            // Second command already moved to background
            json!({"step_index":3,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-par/task-3\nTask Description: npm run build\nTask logs are available at: file:///tmp/t3.log"}),
        ];

        assert!(discover_agy_bg_from_steps(&mut st, &steps));
        assert_eq!(st.agy.bg_tasks.len(), 1);
        assert_eq!(st.agy.bg_tasks[0].id, "p-par/task-3");
        assert_eq!(st.agy.bg_tasks[0].description, "Parallel bg build");
        assert_eq!(st.agy.bg_tasks[0].tc_id.as_deref(), Some("tc-bg-2"), "must bind the matching parallel toolCallId, not tc-sync-1");
        assert_eq!(st.agy.open_bg_calls.len(), 1);
        assert_eq!(st.agy.open_bg_calls[0].0, "tc-sync-1");
        let _ = hub;
    }

    #[test]
    fn antigravity_replay_guard_handles_out_of_order_parallel_tools() {
        let history = vec![
            AgyHistoryItem::Tool { name: "manage_task".into(), input: json!({"Action":"status","TaskId":"t1"}) },
            AgyHistoryItem::Tool { name: "run_command".into(), input: json!({"CommandLine":"git diff"}) },
            AgyHistoryItem::Tool { name: "manage_task".into(), input: json!({"Action":"status","TaskId":"t2"}) },
        ];
        let mut guard = AgyReplayGuard::new("继续", VecDeque::new(), history).unwrap();
        // agy replays parallel tool calls [0, 2, 1] out of declaration order
        assert!(guard.consume_tool("manage_task", &json!({"Action":"status","TaskId":"t1"})));
        assert!(guard.consume_tool("manage_task", &json!({"Action":"status","TaskId":"t2"})));
        assert!(guard.consume_tool("run_command", &json!({"CommandLine":"git diff"})), "skipped parallel tool must still match once");
        // Each historical tool can only be consumed once
        assert!(!guard.consume_tool("run_command", &json!({"CommandLine":"git diff"})));
    }

    fn write_agy_transcript(brain_dir: &std::path::Path, sid: &str, steps: &[Value]) {
        let logs = brain_dir.join(sid).join(".system_generated").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let body = steps.iter().map(|s| serde_json::to_string(s).unwrap()).collect::<Vec<_>>().join("\n");
        std::fs::write(logs.join("transcript_full.jsonl"), format!("{body}\n")).unwrap();
    }

    #[test]
    fn antigravity_manual_compact_emits_progress_resets_context_and_rearms_memory() {
        let root = tempfile::tempdir().unwrap();
        let sid = "agy-compact-manual-bare";
        let pre = vec![
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nhi\n</USER_REQUEST>"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":12989,"cache_read_tokens":0,"output_tokens":23,"content":"OK"}),
        ];
        write_agy_transcript(root.path(), sid, &pre);

        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let mut spec = agy_test_spec();
        spec.memory_prompt = Some("<yi-memory>facts</yi-memory>".into());
        let mut st = State {
            memory_enabled: true,
            session_id: Some(sid.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "/compact".into(), images: vec![] }, Some(root.path()));
        assert_eq!(req["params"]["prompt"][0]["text"], "/compact");
        assert!(st.agy.compact.is_some());

        // During bare /compact, agy emits usage_update for the summarizer LLM call (pre-compact size)
        update(&mut st, &em, &json!({"sessionUpdate":"usage_update","used":14474,"size":1048576}));
        assert!(hub.info("s").unwrap().context_percent.unwrap() > 1.0);

        let mut post = pre.clone();
        post.push(json!({"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\n/compact\n</USER_REQUEST>"}));
        post.push(json!({"step_index":3,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","input_tokens":2990,"cache_read_tokens":10932,"output_tokens":552,"content":"# Resuming from a compaction"}));
        st.agy.parent_transcript.steps = std::sync::Arc::new(post);

        handle(&mut st, &spec, &json!({"id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(st.agy.compact.is_none());
        assert_eq!(hub.info("s").unwrap().context_percent, Some(0.0), "bare /compact resets stale summarizer context %");
        assert!(
            st.memory_notice.as_deref().is_some_and(|n| n.contains("<system-reminder>") && n.contains("<yi-memory")),
            "memory notice must re-arm: {:?}",
            st.memory_notice
        );

        let compacts: Vec<_> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::Compact { phase, trigger, pre_tokens, post_tokens, duration_ms } => Some((phase, trigger, pre_tokens, post_tokens, duration_ms.is_some())),
            _ => None,
        }).collect();
        assert_eq!(compacts, vec![
            ("start".into(), Some("manual".into()), None, None, false),
            ("done".into(), Some("manual".into()), Some(13012), None, true),
        ]);
    }

    #[test]
    fn antigravity_manual_compact_with_instructions_keeps_post_tokens_and_context() {
        let root = tempfile::tempdir().unwrap();
        let sid = "agy-compact-manual-extra";
        let pre = vec![
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nRemember BANANA\n</USER_REQUEST>"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":12996,"cache_read_tokens":0,"output_tokens":25,"content":"OK"}),
        ];
        write_agy_transcript(root.path(), sid, &pre);

        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let spec = agy_test_spec();
        let mut st = State { session_id: Some(sid.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };

        let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "/compact keep BANANA".into(), images: vec![] }, Some(root.path()));
        update(&mut st, &em, &json!({"sessionUpdate":"usage_update","used":14325,"size":1048576}));
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Context compacted."}}));
        update(&mut st, &em, &json!({"sessionUpdate":"usage_update","used":13440,"size":1048576}));

        let mut post = pre.clone();
        post.push(json!({"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\n/compact keep BANANA\n</USER_REQUEST>"}));
        post.push(json!({"step_index":3,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","input_tokens":2998,"cache_read_tokens":10939,"output_tokens":388,"content":"# Resuming from a compaction"}));
        post.push(json!({"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":13371,"cache_read_tokens":0,"output_tokens":69,"content":"Context compacted."}));
        st.agy.parent_transcript.steps = std::sync::Arc::new(post);

        handle(&mut st, &spec, &json!({"id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        let pct = hub.info("s").unwrap().context_percent.unwrap();
        assert_eq!(pct, 1.3, "post-checkpoint usage_update must be preserved (13440 / 1048576 -> 1.3%)");

        let compacts: Vec<_> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::Compact { phase, trigger, pre_tokens, post_tokens, .. } => Some((phase, trigger, pre_tokens, post_tokens)),
            _ => None,
        }).collect();
        assert_eq!(compacts, vec![
            ("start".into(), Some("manual".into()), None, None),
            ("done".into(), Some("manual".into()), Some(13021), Some(13371)),
        ]);
    }

    #[test]
    fn antigravity_compact_empty_session_and_failure_paths() {
        let root = tempfile::tempdir().unwrap();
        let spec = agy_test_spec();

        // 1. Empty session: no pre-turn history, agy replies normally without writing a CHECKPOINT
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let mut st = State { session_id: Some("agy-empty".into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "/compact".into(), images: vec![] }, Some(root.path()));
        assert!(st.agy.compact.is_none(), "empty session must not emit a fake compact start");
        st.agy.parent_transcript.steps = std::sync::Arc::new(vec![
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"/compact"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Nothing to compact yet."}),
        ]);
        handle(&mut st, &spec, &json!({"id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(hub.store.events_since("s", 0, 100).unwrap().iter().all(|e| !matches!(e.body, EventBody::Compact { .. })));

        // 2. Non-empty session where /compact fails (error, cancelled, or end_turn with no CHECKPOINT)
        let sid = "agy-fail";
        let pre = vec![
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"hi"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":5000,"cache_read_tokens":0,"output_tokens":50,"content":"OK"}),
        ];
        write_agy_transcript(root.path(), sid, &pre);
        for resp in [
            json!({"error":{"code":-32603,"message":"Internal error"}}),
            json!({"result":{"stopReason":"cancelled"}}),
            json!({"result":{"stopReason":"end_turn"}}),
        ] {
            let (hub, em, _rx) = crate::hub::test_emitter();
            crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
            let mut st = State { session_id: Some(sid.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
            let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "/compact".into(), images: vec![] }, Some(root.path()));
            st.agy.parent_transcript.steps = std::sync::Arc::new(pre.clone());
            let mut msg = resp.clone();
            msg["id"] = req["id"].clone();
            handle(&mut st, &spec, &msg, &em).unwrap();
            assert!(st.agy.compact.is_none());
            let compacts: Vec<_> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
                EventBody::Compact { phase, trigger, pre_tokens, .. } => Some((phase, trigger, pre_tokens)),
                _ => None,
            }).collect();
            assert_eq!(compacts, vec![
                ("start".into(), Some("manual".into()), None),
                ("failed".into(), Some("manual".into()), Some(5050)),
            ], "failed response: {resp}");
        }
    }

    #[test]
    fn antigravity_auto_compaction_in_prompt_and_wakeup() {
        let root = tempfile::tempdir().unwrap();
        let mut spec = agy_test_spec();
        spec.memory_prompt = Some("<yi-memory>memo</yi-memory>".into());

        // 1. Auto-compaction during a normal prompt turn
        let sid = "agy-auto-prompt";
        let pre = vec![
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"start"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":180000,"cache_read_tokens":20000,"output_tokens":500,"content":"working"}),
        ];
        write_agy_transcript(root.path(), sid, &pre);
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let mut st = State { memory_enabled: true, session_id: Some(sid.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "continue".into(), images: vec![] }, Some(root.path()));
        let mut post = pre.clone();
        post.push(json!({"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"continue"}));
        post.push(json!({"step_index":3,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","input_tokens":5000,"cache_read_tokens":190000,"output_tokens":1200,"content":"# Resuming from a compaction"}));
        post.push(json!({"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":15000,"cache_read_tokens":9000,"output_tokens":200,"content":"done"}));
        st.agy.parent_transcript.steps = std::sync::Arc::new(post);
        handle(&mut st, &spec, &json!({"id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(st.memory_notice.as_deref().is_some_and(|n| n.contains("<system-reminder>") && n.contains("<yi-memory")));
        let compacts: Vec<_> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::Compact { phase, trigger, pre_tokens, post_tokens, .. } => Some((phase, trigger, pre_tokens, post_tokens)),
            _ => None,
        }).collect();
        assert_eq!(compacts, vec![("done".into(), Some("auto".into()), Some(200500), Some(24000))]);

        // 2. Auto-compaction during an AgyWatch parent wakeup turn
        let wsid = "agy-auto-wakeup";
        let wake_steps = vec![
            json!({"step_index":0,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":150000,"cache_read_tokens":0,"output_tokens":100,"content":"waiting"}),
            json!({"step_index":1,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] sender=sub-1 content=finished\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":2,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","input_tokens":4000,"cache_read_tokens":145000,"output_tokens":800,"content":"# Resuming from a compaction"}),
            json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":22000,"cache_read_tokens":0,"output_tokens":50,"content":"All done."}),
        ];
        write_agy_transcript(root.path(), wsid, &wake_steps);
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let mut st = State { memory_enabled: true, session_id: Some(wsid.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(wsid.into(), root.path().to_path_buf(), 0, 1, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        st.agy.watch = Some(watch);
        let _ = poll_agy_watch(&mut st, &spec, &em);
        assert!(st.memory_notice.as_deref().is_some_and(|n| n.contains("<system-reminder>") && n.contains("<yi-memory")));
        let compacts: Vec<_> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::Compact { phase, trigger, pre_tokens, post_tokens, .. } => Some((phase, trigger, pre_tokens, post_tokens)),
            _ => None,
        }).collect();
        assert_eq!(compacts, vec![("done".into(), Some("auto".into()), Some(150100), Some(22000))]);
    }

    #[test]
    fn antigravity_long_wakeup_survives_mid_turn_daemon_cancel_system_message() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-daemon-kill";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"build and test"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"mvn package","toolSummary":"Package jar"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-daemon-kill/task-1\nTask Description: mvn package\nTask logs are available at: file:///tmp/t1.log"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Packaging in background."}),
            // Task 1 finishes -> wakeup starts; parent starts a daemon (not tracked in bg_tasks) and kills it mid-turn
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-daemon-kill/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-daemon-kill/task-1\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nBUILD OK\nLog: file:///tmp/t1.log\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"java -jar app.jar","IsDaemon":true}}]}),
            json!({"step_index":6,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-daemon-kill/task-2\nTask Description: java -jar app.jar"}),
            json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"manage_task","args":{"Action":"kill","TaskId":"p-daemon-kill/task-2"}}]}),
            json!({"step_index":8,"type":"GENERIC","status":"DONE","content":"Task \"p-daemon-kill/task-2\" cancelled."}),
            json!({"step_index":9,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-daemon-kill/task-2 priority=MESSAGE_PRIORITY_LOW content=Task id \"p-daemon-kill/task-2\" was canceled with result:\nTool execution was canceled\n</SYSTEM_MESSAGE>"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 0, 4, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        watch.add_bg_task(AgyBgTask { id: "p-daemon-kill/task-1".into(), kind: "local_bash".into(), description: "Package jar".into(), started_at: 1, output_file: None, tc_id: Some("tc-1".into()), is_daemon: false, timer_cond: None, done: false, stopped: false, announced: false, result: None, reported_at_step: None });
        st.agy.watch = Some(watch);

        // First poll discovers task-1 completion and streams steps 5..8 before step 10 arrives
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        // Simulate > 300s having elapsed since task-1 finished while the daemon was running
        st.agy.watch.as_mut().unwrap().all_subagents_done_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(360));
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(st.agy.watch.is_some(), "mid-turn daemon cancel SYSTEM_MESSAGE must not abort active wakeup");
        assert!(!hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(e.body, EventBody::TurnEnd { .. })));

        // Parent continues in the same wakeup: starts a schedule timer and settles an intermediate reply
        steps.push(json!({"step_index":10,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"schedule","args":{"DurationSeconds":"15","Prompt":"\"Check readiness\""}}]}));
        steps.push(json!({"step_index":11,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with task id: p-daemon-kill/task-3\nTask Description: Timer: 15s, Prompt: Check readiness\nTask logs are available at: file:///tmp/t3.log"}));
        steps.push(json!({"step_index":12,"type":"PLANNER_RESPONSE","status":"DONE","content":"Restarting backend with export disabled."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert_eq!(hub.info("s").unwrap().background_tasks.len(), 1);
        assert!(!st.agy.watch.as_ref().unwrap().reopened);

        // Timer wakes parent -> parent calls mcp_yi_browser_* tools and finishes
        steps.push(json!({"step_index":13,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-daemon-kill/task-3 priority=MESSAGE_PRIORITY_HIGH content=Check readiness\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":14,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_yi_browser_browser_open","args":{"action":"reload"}},{"name":"mcp_yi_browser_browser_screenshot","args":{}}]}));
        steps.push(json!({"step_index":15,"type":"GENERIC","status":"DONE","content":"reloaded"}));
        steps.push(json!({"step_index":16,"type":"GENERIC","status":"DONE","content":"screenshot saved"}));
        steps.push(json!({"step_index":17,"type":"PLANNER_RESPONSE","status":"DONE","content":"All E2E verified."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        let sync = poll_agy_watch(&mut st, &agy_test_spec(), &em).expect("final wakeup should send session/resume");
        assert_eq!(sync["method"], "session/resume");

        let evs = hub.store.events_since("s", 0, 200).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { name, .. } if name == "mcp_yi_browser_browser_open")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { name, .. } if name == "mcp_yi_browser_browser_screenshot")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "All E2E verified.")));
    }

    #[test]
    fn antigravity_trailing_low_priority_notice_after_final_reply_uses_short_grace() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-low-trail";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Working."}),
            json!({"step_index":2,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-low-trail/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-low-trail/task-1\" finished with result:\nok\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 0, 2, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        st.agy.watch = Some(watch);

        // Tick 1 sees step 3 final reply
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());

        // Trailing low-priority notice arrives after final reply without waking parent
        steps.push(json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-low-trail/task-daemon priority=MESSAGE_PRIORITY_LOW content=Task id \"p-low-trail/task-daemon\" was canceled with result:\nTool execution was canceled\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        // Even with stale all_subagents_done_at (>300s), fresh wakeup_seen_at keeps it alive until WAKEUP_GRACE (20s)
        st.agy.watch.as_mut().unwrap().all_subagents_done_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(360));
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(st.agy.watch.is_some());

        // Past WAKEUP_GRACE (25s < 300s), low-priority trailing notice settles cleanly without waiting 300s
        st.agy.watch.as_mut().unwrap().wakeup_seen_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        let sync = poll_agy_watch(&mut st, &agy_test_spec(), &em).expect("low-priority trailing notice should exit on short grace");
        assert_eq!(sync["method"], "session/resume");
        assert_eq!(st.agy.wake_from, 5);
        assert!(poll_agy_idle_transcript(&mut st, &agy_test_spec(), &em, || root.path().to_path_buf()).is_none());

        let replies: Vec<_> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::AssistantText { text, .. } => Some(text),
            _ => None,
        }).collect();
        assert_eq!(replies, vec!["Done."]);
    }

    #[test]
    fn antigravity_high_priority_wakeup_after_final_reply_gets_fresh_timeout() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-high-trail";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Working."}),
            json!({"step_index":2,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-high-trail/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-high-trail/task-1\" finished with result:\nok\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Stage 1 done."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 0, 2, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        st.agy.watch = Some(watch);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());

        // High-priority wakeup arrives after step 3 while all_subagents_done_at is already > 300s old
        steps.push(json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-high-trail/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-high-trail/task-2\" finished with result:\nstage 2 ok\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        st.agy.watch.as_mut().unwrap().all_subagents_done_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(360));
        st.agy.watch.as_mut().unwrap().wakeup_seen_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(st.agy.watch.is_some(), "high-priority wakeup must keep WAKEUP_START_TIMEOUT from fresh wakeup_seen_at");

        steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Stage 2 done."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        let sync = poll_agy_watch(&mut st, &agy_test_spec(), &em).expect("stage 2 should finish with session/resume");
        assert_eq!(sync["method"], "session/resume");

        let replies: Vec<_> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::AssistantText { text, .. } => Some(text),
            _ => None,
        }).collect();
        assert_eq!(replies, vec!["Stage 1 done.", "Stage 2 done."]);
    }

    #[test]
    fn antigravity_passive_idle_transcript_poll_catches_cron_and_bare_planner_wakeup() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-idle-poll";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"set cron"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Cron scheduled."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, wake_from: 2, ..Default::default() }, ..Default::default() };
        st.agy.parent_transcript.seed_stamp(root.path(), parent_id);
        assert!(poll_agy_idle_transcript(&mut st, &spec, &em, || root.path().to_path_buf()).is_none());
        assert!(st.agy.watch.is_none());

        // Internal sender=system and MESSAGE_PRIORITY_LOW notices without a PLANNER_RESPONSE do not arm the watch
        steps.push(json!({"step_index":2,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=system priority=MESSAGE_PRIORITY_HIGH content=internal\n</SYSTEM_MESSAGE>"}));
        steps.push(json!({"step_index":3,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-idle-poll/task-9 priority=MESSAGE_PRIORITY_LOW content=Task id \"p-idle-poll/task-9\" was canceled\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(root.path(), parent_id, &steps);
        assert!(poll_agy_idle_transcript(&mut st, &spec, &em, || root.path().to_path_buf()).is_none());
        assert!(st.agy.watch.is_none());

        // 1. Cron HIGH wakeup arrives while idle -> passive poll arms AgyWatch and streams reply
        steps.push(json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-idle-poll/cron-1 priority=MESSAGE_PRIORITY_HIGH content=Cron tick\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(root.path(), parent_id, &steps);
        assert!(poll_agy_idle_transcript(&mut st, &spec, &em, || root.path().to_path_buf()).is_none());
        assert!(st.agy.watch.is_some());
        assert!(!st.agy.watch.as_ref().unwrap().reopened);

        steps.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_yi_browser_browser_open","args":{"url":"http://127.0.0.1:3000"}}]}));
        steps.push(json!({"step_index":6,"type":"GENERIC","status":"DONE","content":"opened"}));
        steps.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Cron ran."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        let sync = poll_agy_watch(&mut st, &spec, &em).expect("cron wakeup should send session/resume");
        assert_eq!(sync["method"], "session/resume");
        assert_eq!(st.agy.wake_from, 8);
        let sync_id = sync["id"].as_u64().unwrap();
        let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":sync_id,"result":{}}), &em).unwrap();

        // 2. Bare detached PLANNER_RESPONSE (no preceding SYSTEM_MESSAGE at >= agy_wake_from) also streams cleanly
        steps.push(json!({"step_index":8,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"mcp_yi_browser_browser_snapshot","args":{}}]}));
        steps.push(json!({"step_index":9,"type":"GENERIC","status":"DONE","content":"snap"}));
        steps.push(json!({"step_index":10,"type":"PLANNER_RESPONSE","status":"DONE","content":"Bare wakeup done."}));
        write_agy_steps(root.path(), parent_id, &steps);

        assert!(poll_agy_idle_transcript(&mut st, &spec, &em, || root.path().to_path_buf()).is_none());
        assert!(st.agy.watch.is_some());
        let sync2 = poll_agy_watch(&mut st, &spec, &em).expect("bare planner wakeup should send session/resume");
        assert_eq!(sync2["method"], "session/resume");
        assert_eq!(st.agy.wake_from, 11);
        let sync2_id = sync2["id"].as_u64().unwrap();
        let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":sync2_id,"result":{}}), &em).unwrap();

        // 3. Prompt error helper advances agy_wake_from and stamp so failed prompt steps aren't re-emitted
        steps.push(json!({"step_index":11,"type":"USER_INPUT","status":"DONE","content":"fail me"}));
        steps.push(json!({"step_index":12,"type":"PLANNER_RESPONSE","status":"ERROR","content":""}));
        write_agy_steps(root.path(), parent_id, &steps);
        mark_agy_prompt_error(&mut st, root.path());
        assert_eq!(st.agy.wake_from, 13);
        assert!(poll_agy_idle_transcript(&mut st, &spec, &em, || root.path().to_path_buf()).is_none());

        let evs = hub.store.events_since("s", 0, 200).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { name, .. } if name == "mcp_yi_browser_browser_open")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { name, .. } if name == "mcp_yi_browser_browser_snapshot")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Cron ran.")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Bare wakeup done.")));
    }

    #[test]
    fn antigravity_idle_poll_skips_late_flushed_prompt_reply() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-late-flush";
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let spec = agy_test_spec();

        let pre = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"first"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"First answer."}),
        ];
        write_agy_steps(root.path(), parent_id, &pre);

        // Case 1: session/prompt finishes while disk still lacks step 2..5 (multi-step turn with tool call)
        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "check status".into(), images: vec![] }, Some(root.path()));
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call","toolCallId":"t1","name":"read_file","kind":"read","title":"Read a.txt"}));
        update(&mut st, &em, &json!({"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed"}));
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Prompt answer."}}));
        handle(&mut st, &spec, &json!({"id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert_eq!(st.agy.wake_from, 2);
        assert!(st.agy.pending_flush.is_some());

        // Partial disk flush arrives first (USER_INPUT + intermediate tool PLANNER_RESPONSE + GENERIC): must wait, not replay
        let mut partial = pre.clone();
        partial.push(json!({"step_index":2,"type":"USER_INPUT","status":"DONE","content":"check status"}));
        partial.push(json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"read_file","args":{"Path":"a.txt"}}]}));
        partial.push(json!({"step_index":4,"type":"GENERIC","status":"DONE","content":"ok"}));
        write_agy_steps(root.path(), parent_id, &partial);
        assert!(poll_agy_idle_transcript(&mut st, &spec, &em, || root.path().to_path_buf()).is_none());
        assert!(st.agy.watch.is_none(), "partial late prompt flush must not arm detached wakeup watch");
        assert!(st.agy.pending_flush.is_some());

        // Final PLANNER_RESPONSE flushes afterwards -> boundary advances past step 5 with zero replay or extra TurnEnd
        let mut full = partial;
        full.push(json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Prompt answer."}));
        write_agy_steps(root.path(), parent_id, &full);
        assert!(poll_agy_idle_transcript(&mut st, &spec, &em, || root.path().to_path_buf()).is_none());
        assert!(st.agy.watch.is_none());
        assert!(st.agy.pending_flush.is_none());
        assert_eq!(st.agy.wake_from, 6);

        // Case 2: Late prompt reply + real detached wakeup flush together -> skip prompt reply and emit only the wakeup
        let req2 = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "second".into(), images: vec![] }, Some(root.path()));
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Second prompt reply."}}));
        handle(&mut st, &spec, &json!({"id":req2["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert_eq!(st.agy.wake_from, 6);

        let mut with_wake = full;
        with_wake.push(json!({"step_index":6,"type":"USER_INPUT","status":"DONE","content":"second"}));
        with_wake.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Second prompt reply."}));
        with_wake.push(json!({"step_index":8,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-late-flush/cron-1 priority=MESSAGE_PRIORITY_HIGH content=Cron wake\n</SYSTEM_MESSAGE>"}));
        with_wake.push(json!({"step_index":9,"type":"PLANNER_RESPONSE","status":"DONE","content":"Genuine wakeup reply."}));
        write_agy_steps(root.path(), parent_id, &with_wake);

        assert!(poll_agy_idle_transcript(&mut st, &spec, &em, || root.path().to_path_buf()).is_none());
        assert!(st.agy.watch.is_some(), "real wakeup after late prompt flush must still run");
        let sync = poll_agy_watch(&mut st, &spec, &em).expect("wakeup should settle with session/resume");
        assert_eq!(sync["method"], "session/resume");
        assert_eq!(st.agy.wake_from, 10);

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        let replies: Vec<_> = evs.iter().filter_map(|e| match &e.body {
            EventBody::AssistantText { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(replies, vec!["Prompt answer.", "Second prompt reply.", "Genuine wakeup reply."]);
        assert_eq!(evs.iter().filter(|e| matches!(e.body, EventBody::TurnEnd { .. })).count(), 3);
    }

    #[test]
    fn antigravity_same_tick_bare_planner_and_system_message_keeps_planner_order() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-same-tick";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();

        // 1. Bare PLANNER_RESPONSE followed by a trailing LOW-priority SYSTEM_MESSAGE arriving in the same poll
        let steps_low = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Initial."}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","content":"Bare wakeup before notice."}),
            json!({"step_index":3,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-same-tick/daemon-1 priority=MESSAGE_PRIORITY_LOW content=Task id \"p-same-tick/daemon-1\" was canceled\n</SYSTEM_MESSAGE>"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps_low);

        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 2, 2, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        st.agy.watch = Some(watch);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        let w = st.agy.watch.as_mut().unwrap();
        assert_eq!(w.cycle_start, Some(2), "cycle_start must pick earliest PLANNER_RESPONSE before later SYSTEM_MESSAGE");
        // Grace expires on trailing low-priority notice without dropping step 2
        w.all_subagents_done_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        w.wakeup_seen_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        let sync = poll_agy_watch(&mut st, &spec, &em).expect("grace expiry should send session/resume");
        assert_eq!(sync["method"], "session/resume");
        assert_eq!(st.agy.wake_from, 4);

        let replies: Vec<_> = hub.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::AssistantText { text, .. } => Some(text),
            _ => None,
        }).collect();
        assert_eq!(replies, vec!["Bare wakeup before notice."]);

        // 2. Bare PLANNER_RESPONSE + HIGH SYSTEM_MESSAGE together, followed later by another PLANNER_RESPONSE
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let parent_id2 = "p-same-tick-high";
        let mut steps_high = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Initial."}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","content":"First bare reply."}),
            json!({"step_index":3,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-same-tick-high/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task finished\n</SYSTEM_MESSAGE>"}),
        ];
        write_agy_steps(root.path(), parent_id2, &steps_high);

        let mut st2 = State { session_id: Some(parent_id2.into()), agy: AgyState { enabled: true, wake_from: 2, ..Default::default() }, ..Default::default() };
        st2.agy.parent_transcript.seed_stamp(root.path(), parent_id2);
        // Modify file so has_changed sees it (stamp was seeded at same write; clear stamp to simulate unseen tick)
        st2.agy.parent_transcript.stamp = None;
        assert!(poll_agy_idle_transcript(&mut st2, &spec, &em2, || root.path().to_path_buf()).is_none());
        assert_eq!(st2.agy.watch.as_ref().unwrap().cycle_start, Some(2));

        steps_high.push(json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","content":"Reply to notice."}));
        write_agy_steps(root.path(), parent_id2, &steps_high);
        assert!(poll_agy_watch(&mut st2, &spec, &em2).is_none());
        let sync2 = poll_agy_watch(&mut st2, &spec, &em2).expect("followup reply should complete watch");
        assert_eq!(sync2["method"], "session/resume");
        assert_eq!(st2.agy.wake_from, 5);

        let replies2: Vec<_> = hub2.store.events_since("s", 0, 100).unwrap().into_iter().filter_map(|e| match e.body {
            EventBody::AssistantText { text, .. } => Some(text),
            _ => None,
        }).collect();
        assert_eq!(replies2, vec!["First bare reply.", "Reply to notice."]);
    }

    #[test]
    fn agy_transcript_incremental_prefix_verification_and_fallback() {
        let root = tempfile::tempdir().unwrap();
        let sid = "agy-inc-1";
        let logs_dir = root.path().join(sid).join(".system_generated").join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        let file = logs_dir.join("transcript_full.jsonl");

        // 1. Two settled steps plus one unsettled RUNNING PLANNER_RESPONSE at tail.
        let s0 = json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"start working on a sufficiently long prompt to exercise prefix anchors"}).to_string();
        let s1 = json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"First step completed cleanly with extra padding for 256-byte boundary coverage."}).to_string();
        let s2_running = json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"RUNNING","content":"working..."}).to_string();
        let initial = format!("{s0}\n{s1}\n{s2_running}\n");
        std::fs::write(&file, &initial).unwrap();

        let mut tr = AgyTranscript::default();
        let steps1 = tr.refresh(root.path(), sid);
        assert_eq!(steps1.len(), 3);
        assert_eq!(tr.settled_steps, 2, "only trailing-newline settled steps advance cursor");
        let settled_offset_1 = tr.settled_offset as usize;
        assert_eq!(settled_offset_1, s0.len() + 1 + s1.len() + 1);

        // Unchanged call via compute_agy_transcript_delta must short-circuit to Unchanged.
        assert!(matches!(
            compute_agy_transcript_delta(&tr.cursor(), root.path(), sid),
            AgyTranscriptDelta::Unchanged
        ));

        // 2. Overwrite from settled_offset: step 2 completes, plus a trailing partial JSON line without '\n'.
        let s2_done = json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","content":"Second step settled!"}).to_string();
        let partial_s3 = "{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\"";
        let updated = format!("{s0}\n{s1}\n{s2_done}\n{partial_s3}");
        std::fs::write(&file, &updated).unwrap();

        let delta = compute_agy_transcript_delta(&tr.cursor(), root.path(), sid);
        assert!(
            matches!(delta, AgyTranscriptDelta::Incremental { keep_settled: 2, settled_steps: 3, .. }),
            "appending past intact settled prefix must take the Incremental path"
        );
        assert!(tr.apply_delta(delta, tokio::time::Instant::now()));
        assert_eq!(tr.steps.len(), 3);
        assert_eq!(tr.steps[2]["status"], "DONE");
        assert_eq!(tr.steps[2]["content"], "Second step settled!");
        assert_eq!(tr.settled_steps, 3);
        assert_eq!(tr.settled_offset as usize, s0.len() + 1 + s1.len() + 1 + s2_done.len() + 1);

        // Complete the trailing JSON line.
        let s3_done = json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Final answer"}).to_string();
        std::fs::write(&file, format!("{s0}\n{s1}\n{s2_done}\n{s3_done}\n")).unwrap();
        let steps3 = tr.refresh(root.path(), sid);
        assert_eq!(steps3.len(), 4);
        assert_eq!(tr.settled_steps, 4);
        assert_eq!(steps3[3]["content"], "Final answer");

        // 3. Modify the leading settled step in-place (preserving length) -> prefix check must reject Incremental and fall back to Full.
        let s0_mut = json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"REWRT working on a sufficiently long prompt to exercise prefix anchors"}).to_string();
        assert_eq!(s0_mut.len(), s0.len());
        std::fs::write(&file, format!("{s0_mut}\n{s1}\n{s2_done}\n{s3_done}\n")).unwrap();
        // Force metadata change even if same byte length on coarse-mtime FS by appending a fifth line too
        let s4_done = json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","content":"Rewritten prefix test"}).to_string();
        std::fs::write(&file, format!("{s0_mut}\n{s1}\n{s2_done}\n{s3_done}\n{s4_done}\n")).unwrap();
        let fallback_delta = compute_agy_transcript_delta(&tr.cursor(), root.path(), sid);
        assert!(
            matches!(fallback_delta, AgyTranscriptDelta::Full { .. }),
            "prefix byte mismatch must fall back cleanly to Full parse"
        );
        assert!(tr.apply_delta(fallback_delta, tokio::time::Instant::now()));
        assert_eq!(tr.steps.len(), 5);
        assert!(tr.steps[0]["content"].as_str().unwrap().starts_with("REWRT"));

        // 4. Shrink file below settled_offset -> Full fallback again.
        std::fs::write(&file, format!("{s0}\n")).unwrap();
        let shrink_delta = compute_agy_transcript_delta(&tr.cursor(), root.path(), sid);
        assert!(matches!(shrink_delta, AgyTranscriptDelta::Full { .. }));
        assert!(tr.apply_delta(shrink_delta, tokio::time::Instant::now()));
        assert_eq!(tr.steps.len(), 1);
    }

    #[test]
    fn has_pending_agy_async_steps_matches_transcript_wrapper() {
        let root = tempfile::tempdir().unwrap();
        let sid = "agy-async-steps";
        let steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"run sub"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"invoke_subagent","args":{"Role":"Helper"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created subagent sub-1"}),
        ];
        write_agy_steps(root.path(), sid, &steps);
        assert!(has_pending_agy_async_steps(&steps, 0));
        assert!(has_pending_agy_async_turn(root.path(), sid, 0));
        assert!(!has_pending_agy_async_steps(&steps, 3));
        assert!(!has_pending_agy_async_turn(root.path(), sid, 3));
    }

    #[test]
    fn antigravity_subagents_completed_in_prompt_emit_before_reply_and_skip_watch() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-prompt-subs";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        let _ = prompt_with_brain_dir(
            &mut st,
            &em,
            &Prompt { text: "draw 3 options".into(), images: vec![] },
            Some(root.path()),
        );

        let subs = [
            ("tc-1", "sub-opt-1", "Option 1", "Opt 1 report"),
            ("tc-2", "sub-opt-2", "Option 2", "Opt 2 report"),
            ("tc-3", "sub-opt-3", "Option 3", "Opt 3 report"),
        ];
        for (tc_id, _, role, _) in &subs {
            update(
                &mut st,
                &em,
                &json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": tc_id,
                    "name": "invoke_subagent",
                    "kind": "other",
                    "title": "invoke_subagent",
                    "rawInput": {"TypeName": "image-generator", "Role": role, "Prompt": role}
                }),
            );
            update(
                &mut st,
                &em,
                &json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": tc_id,
                    "status": "completed"
                }),
            );
        }

        let mut parent_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"draw 3 options"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
                {"name":"invoke_subagent","args":{"TypeName":"image-generator","Role":"Option 1","Prompt":"Option 1"}},
                {"name":"invoke_subagent","args":{"TypeName":"image-generator","Role":"Option 2","Prompt":"Option 2"}},
                {"name":"invoke_subagent","args":{"TypeName":"image-generator","Role":"Option 3","Prompt":"Option 3"}}
            ]}),
        ];
        for (i, (_, sid, _, _)) in subs.iter().enumerate() {
            parent_steps.push(json!({
                "step_index": 2 + i,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Created At: x\nCompleted At: y\nCreated the following subagent:\n{{\n  \"conversationId\": \"{sid}\"\n}}\n")
            }));
        }
        write_agy_steps(root.path(), parent_id, &parent_steps);
        for (_, sid, role, _) in &subs {
            write_agy_steps(
                root.path(),
                sid,
                &[
                    json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p-prompt-subs</SYSTEM_MESSAGE>"}),
                    json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"generate_image","args":{"ImageName":role}}]}),
                ],
            );
        }

        // Mid-prompt tick: discovers all 3 subagents, tracks live tools & background_tasks
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        let tasks = hub.info("s").unwrap().background_tasks;
        assert_eq!(tasks.len(), 3);
        assert_eq!(
            tasks.iter().map(|t| t.description.as_str()).collect::<Vec<_>>(),
            vec!["Option 1", "Option 2", "Option 3"]
        );

        // Subagents finish and send messages; parent produces final reply inside the same prompt
        for (_, sid, role, report) in &subs {
            write_agy_steps(
                root.path(),
                sid,
                &[
                    json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p-prompt-subs</SYSTEM_MESSAGE>"}),
                    json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"generate_image","args":{"ImageName":role}}]}),
                    json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Saved img"}),
                    json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":parent_id,"Message":report}}]}),
                    json!({"step_index":4,"type":"GENERIC","status":"DONE","content":"Message sent."}),
                    json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
                ],
            );
            parent_steps.push(json!({
                "step_index": parent_steps.len(),
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>\n[Message] sender={sid} priority=MESSAGE_PRIORITY_HIGH content={report}\n</SYSTEM_MESSAGE>")
            }));
        }
        parent_steps.push(json!({
            "step_index": parent_steps.len(),
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "Here is the 3-option comparison."
        }));
        write_agy_steps(root.path(), parent_id, &parent_steps);

        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Here is the 3-option comparison."}}));
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        flush(&mut st, &em);
        let steps_snap = st.agy.parent_transcript.steps.clone();
        record_agy_prompt_end(&mut st, &steps_snap);

        assert!(!has_pending_agy_async_steps(&steps_snap, st.agy.pre_turn_steps));
        assert!(!agy_needs_watch_after_prompt(&mut st, &steps_snap, false, false, false));
        assert!(hub.info("s").unwrap().background_tasks.is_empty());

        let evs = hub.store.events_since("s", 0, 200).unwrap();
        let reply_idx = evs
            .iter()
            .position(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Here is the 3-option comparison."))
            .unwrap();
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { id, .. } if id.starts_with("agy-sub-fallback-"))));
        for (tc_id, _, role, report) in &subs {
            let res_idx = evs
                .iter()
                .position(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == tc_id && output == report))
                .expect("expected invoke_subagent ToolResult");
            let done_idx = evs
                .iter()
                .position(|e| matches!(&e.body, EventBody::System { text, .. } if text == &format!("Background task completed: subagent {role}")))
                .expect("expected subagent done notice");
            assert!(res_idx < reply_idx, "subagent ToolResult must precede final reply");
            assert!(done_idx < reply_idx, "subagent done notice must precede final reply");
        }
    }

    #[test]
    fn antigravity_subagent_partial_prompt_completion_hands_off_running_subagent_to_watch() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-partial-subs";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "go".into(), images: vec![] }, Some(root.path()));
        for (tc_id, role) in [("tc-fast", "Fast"), ("tc-slow", "Slow")] {
            update(
                &mut st,
                &em,
                &json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": tc_id,
                    "name": "invoke_subagent",
                    "kind": "other",
                    "title": "invoke_subagent",
                    "rawInput": {"TypeName": "worker", "Role": role}
                }),
            );
            update(&mut st, &em, &json!({"sessionUpdate": "tool_call_update", "toolCallId": tc_id, "status": "completed"}));
        }

        let mut parent_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
                {"name":"invoke_subagent","args":{"TypeName":"worker","Role":"Fast"}},
                {"name":"invoke_subagent","args":{"TypeName":"worker","Role":"Slow"}}
            ]}),
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created the following subagent:\n{\"conversationId\":\"sub-fast\"}"}),
            json!({"step_index":3,"type":"GENERIC","status":"DONE","content":"Created the following subagent:\n{\"conversationId\":\"sub-slow\"}"}),
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] sender=sub-fast priority=MESSAGE_PRIORITY_HIGH content=Fast report\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Fast done, waiting on slow."}),
        ];
        write_agy_steps(root.path(), parent_id, &parent_steps);
        write_agy_steps(
            root.path(),
            "sub-fast",
            &[
                json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p-partial-subs</SYSTEM_MESSAGE>"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":parent_id,"Message":"Fast report"}}]}),
                json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Message sent."}),
                json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
            ],
        );
        write_agy_steps(
            root.path(),
            "sub-slow",
            &[
                json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p-partial-subs</SYSTEM_MESSAGE>"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"generate_image","args":{"ImageName":"slow.jpg"}}]}),
            ],
        );

        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Fast done, waiting on slow."}}));
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        flush(&mut st, &em);
        let steps_snap = st.agy.parent_transcript.steps.clone();
        record_agy_prompt_end(&mut st, &steps_snap);

        assert!(has_pending_agy_async_steps(&steps_snap, st.agy.pre_turn_steps));
        assert!(agy_needs_watch_after_prompt(&mut st, &steps_snap, false, false, false));

        let mut watch = AgyWatch::new(
            parent_id.into(),
            root.path().to_path_buf(),
            st.agy.pre_turn_steps,
            st.agy.wake_from,
            Some("end_turn".into()),
            std::mem::take(&mut st.agy.pending_calls),
            std::mem::take(&mut st.agy.send_baselines),
            true,
        )
        .with_parent_transcript(st.agy.parent_transcript.clone());
        watch.adopt_prompt_subs(
            std::mem::take(&mut st.agy.prompt_sub_order),
            std::mem::take(&mut st.agy.prompt_subs),
            st.agy.prompt_discover_step,
            std::mem::take(&mut st.agy.prompt_discover_open),
        );
        watch.detached = true;
        st.agy.watch = Some(watch);
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        let tasks = hub.info("s").unwrap().background_tasks;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "sub-slow");

        // Slow finishes later -> wakes parent
        write_agy_steps(
            root.path(),
            "sub-slow",
            &[
                json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p-partial-subs</SYSTEM_MESSAGE>"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"generate_image","args":{"ImageName":"slow.jpg"}}]}),
                json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Saved slow.jpg"}),
                json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":parent_id,"Message":"Slow report"}}]}),
                json!({"step_index":4,"type":"GENERIC","status":"DONE","content":"Message sent."}),
                json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
            ],
        );
        parent_steps.push(json!({"step_index":6,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] sender=sub-slow priority=MESSAGE_PRIORITY_HIGH content=Slow report\n</SYSTEM_MESSAGE>"}));
        parent_steps.push(json!({"step_index":7,"type":"PLANNER_RESPONSE","status":"DONE","content":"Both done."}));
        write_agy_steps(root.path(), parent_id, &parent_steps);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        let sync = poll_agy_watch(&mut st, &spec, &em).expect("wakeup should send session/resume");
        assert_eq!(sync["method"], "session/resume");

        let evs = hub.store.events_since("s", 0, 200).unwrap();
        assert_eq!(
            evs.iter().filter(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: subagent Fast")).count(),
            1
        );
        assert_eq!(
            evs.iter().filter(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: subagent Slow")).count(),
            1
        );
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "Both done.")));
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::AssistantText { id, .. } if id.starts_with("agy-sub-fallback-"))));
    }

    #[test]
    fn antigravity_watch_exits_immediately_when_late_flushed_prompt_reply_already_handled_subagents() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-late-flush-sub";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "go".into(), images: vec![] }, Some(root.path()));
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-1",
                "name": "invoke_subagent",
                "kind": "other",
                "title": "invoke_subagent",
                "rawInput": {"TypeName": "worker", "Role": "Worker"}
            }),
        );
        update(&mut st, &em, &json!({"sessionUpdate": "tool_call_update", "toolCallId": "tc-1", "status": "completed"}));

        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"worker","Role":"Worker"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created the following subagent:\n{\"conversationId\":\"sub-1\"}"}),
            json!({"step_index":3,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] sender=sub-1 priority=MESSAGE_PRIORITY_HIGH content=Done report\n</SYSTEM_MESSAGE>"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        write_agy_steps(
            root.path(),
            "sub-1",
            &[
                json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p-late-flush-sub</SYSTEM_MESSAGE>"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":parent_id,"Message":"Done report"}}]}),
                json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Message sent."}),
                json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
            ],
        );

        // Prompt reply streamed over ACP, but step[4] hasn't flushed to disk yet
        update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Prompt final answer."}}));
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        flush(&mut st, &em);
        let steps_snap = st.agy.parent_transcript.steps.clone();
        record_agy_prompt_end(&mut st, &steps_snap);
        assert!(st.agy.pending_flush.is_some());
        assert!(agy_needs_watch_after_prompt(&mut st, &steps_snap, false, false, false));

        let mut watch = AgyWatch::new(
            parent_id.into(),
            root.path().to_path_buf(),
            st.agy.pre_turn_steps,
            st.agy.wake_from,
            Some("end_turn".into()),
            std::mem::take(&mut st.agy.pending_calls),
            std::mem::take(&mut st.agy.send_baselines),
            true,
        )
        .with_pending_flush(st.agy.pending_flush.take())
        .with_parent_transcript(st.agy.parent_transcript.clone());
        watch.adopt_prompt_subs(
            std::mem::take(&mut st.agy.prompt_sub_order),
            std::mem::take(&mut st.agy.prompt_subs),
            st.agy.prompt_discover_step,
            std::mem::take(&mut st.agy.prompt_discover_open),
        );
        watch.detached = true;
        st.agy.watch = Some(watch);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_some());
        assert!(st.agy.watch.as_ref().unwrap().cycle_start.is_none());

        // Final PLANNER_RESPONSE flushes to disk -> watch exits immediately without waiting 20s or emitting fallback
        steps.push(json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","content":"Prompt final answer."}));
        write_agy_steps(root.path(), parent_id, &steps);
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_none(), "watch must exit immediately once late-flushed prompt reply covers subagent");
        assert_eq!(st.agy.wake_from, 5);
        assert_eq!(st.agy.last_streamed_steps, 5);

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        let replies: Vec<&str> = evs.iter().filter_map(|e| match &e.body {
            EventBody::AssistantText { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(replies, vec!["Prompt final answer."]);
    }

    #[test]
    fn antigravity_detached_subagent_grace_expiry_does_not_fabricate_assistant_text() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-detached-grace";
        let sub_id = "sub-det-1";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();

        write_agy_steps(
            root.path(),
            parent_id,
            &[
                json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"worker","Role":"Detached"}}]}),
                json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created the following subagent:\n{\"conversationId\":\"sub-det-1\"}"}),
                json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Started detached worker."}),
                json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] sender=sub-det-1 priority=MESSAGE_PRIORITY_HIGH content=Detached raw report\n</SYSTEM_MESSAGE>"}),
            ],
        );
        write_agy_steps(
            root.path(),
            sub_id,
            &[
                json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>sender=p-detached-grace</SYSTEM_MESSAGE>"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":parent_id,"Message":"Detached raw report"}}]}),
                json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Message sent."}),
                json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
            ],
        );

        let calls = HashMap::from([(
            "tc-det".to_string(),
            AgyPendingCall { seq: 1, name: "invoke_subagent".into(), target_subagent: None, desc: "Detached".into(), input: json!({}) },
        )]);
        let mut st = State { session_id: Some(parent_id.into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new(parent_id.into(), root.path().to_path_buf(), 0, 4, Some("end_turn".into()), calls, HashMap::new(), true);
        watch.detached = true;
        st.agy.watch = Some(watch);

        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_some());

        // High-priority wakeup waits past WAKEUP_GRACE (20s) up to WAKEUP_START_TIMEOUT (300s)
        st.agy.watch.as_mut().unwrap().all_subagents_done_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        st.agy.watch.as_mut().unwrap().wakeup_seen_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(25));
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_some());

        // Grace expires past WAKEUP_START_TIMEOUT without any parent wakeup reply -> settles ToolResult without fabricating AssistantText
        st.agy.watch.as_mut().unwrap().all_subagents_done_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(305));
        st.agy.watch.as_mut().unwrap().wakeup_seen_at = Some(tokio::time::Instant::now() - std::time::Duration::from_secs(305));
        assert!(poll_agy_watch(&mut st, &spec, &em).is_none());
        assert!(st.agy.watch.is_none());

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == "tc-det" && output == "Detached raw report")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, .. } if text == "Background task completed: subagent Detached")));
        assert!(!evs.iter().any(|e| matches!(e.body, EventBody::AssistantText { .. })));
    }

    #[test]
    fn antigravity_parallel_invoke_subagent_binds_deterministically() {
        let mut calls = HashMap::from([
            ("tc-3".to_string(), AgyPendingCall { seq: 3, name: "invoke_subagent".into(), target_subagent: None, desc: "Gamma".into(), input: json!({}) }),
            ("tc-1".to_string(), AgyPendingCall { seq: 1, name: "invoke_subagent".into(), target_subagent: None, desc: "Alpha".into(), input: json!({}) }),
            ("tc-2".to_string(), AgyPendingCall { seq: 2, name: "invoke_subagent".into(), target_subagent: None, desc: "Beta".into(), input: json!({}) }),
        ]);
        // Out-of-order GENERIC completions match strictly by Role/desc
        bind_agy_pending_subagent_call(&mut calls, "sub-g", Some("invoke_subagent"), Some(&json!({"Role":"Gamma"})));
        bind_agy_pending_subagent_call(&mut calls, "sub-a", Some("invoke_subagent"), Some(&json!({"Role":"Alpha"})));
        bind_agy_pending_subagent_call(&mut calls, "sub-b", Some("invoke_subagent"), Some(&json!({"Role":"Beta"})));
        assert_eq!(calls["tc-1"].target_subagent.as_deref(), Some("sub-a"));
        assert_eq!(calls["tc-2"].target_subagent.as_deref(), Some("sub-b"));
        assert_eq!(calls["tc-3"].target_subagent.as_deref(), Some("sub-g"));

        // Identical/empty descriptions fall back deterministically to monotonic seq order
        let mut fifo = HashMap::from([
            ("tc-z".to_string(), AgyPendingCall { seq: 10, name: "invoke_subagent".into(), target_subagent: None, desc: String::new(), input: json!({}) }),
            ("tc-y".to_string(), AgyPendingCall { seq: 11, name: "invoke_subagent".into(), target_subagent: None, desc: String::new(), input: json!({}) }),
            ("tc-x".to_string(), AgyPendingCall { seq: 12, name: "invoke_subagent".into(), target_subagent: None, desc: String::new(), input: json!({}) }),
        ]);
        bind_agy_pending_subagent_call(&mut fifo, "sub-1", Some("invoke_subagent"), None);
        bind_agy_pending_subagent_call(&mut fifo, "sub-2", Some("invoke_subagent"), None);
        bind_agy_pending_subagent_call(&mut fifo, "sub-3", Some("invoke_subagent"), None);
        assert_eq!(fifo["tc-z"].target_subagent.as_deref(), Some("sub-1"));
        assert_eq!(fifo["tc-y"].target_subagent.as_deref(), Some("sub-2"));
        assert_eq!(fifo["tc-x"].target_subagent.as_deref(), Some("sub-3"));
    }

    #[test]
    fn antigravity_non_bg_tools_and_quoted_notices_do_not_trigger_fake_tasks() {
        // 1. Parser header & ID validation
        let bare = "Tool is running as a background task with task id: s1/task-2\nTask logs are available at: file:///tmp/t2.log";
        assert_eq!(agy_background_task(bare), Some("s1/task-2"));
        let bare_parsed = parse_agy_bg_task(bare).expect("bare notice should parse");
        assert_eq!(bare_parsed.id, "s1/task-2");
        assert_eq!(bare_parsed.output_file.as_deref(), Some("/tmp/t2.log"));

        let log_with_completed = "Created At: x\nTool is running as a background task with task id: s1/task-3\nTask Description: check\nLog output:\nCompleted At: 2026-11-30T10:00:00Z\n";
        assert_eq!(agy_background_task(log_with_completed), Some("s1/task-3"));
        let log_parsed = parse_agy_bg_task(log_with_completed).expect("Completed At inside Log output must still parse");
        assert_eq!(log_parsed.id, "s1/task-3");
        assert_eq!(log_parsed.description, "check");

        let finished_header = "Created At: x\nCompleted At: y\nTool is running as a background task with task id: s1/task-2";
        assert_eq!(agy_background_task(finished_header), None);
        assert!(parse_agy_bg_task(finished_header).is_none());

        let docs_snippet = "Partial read (lines 1-60 of 60).\n15: background tasks (a RUNNING GENERIC step with `Tool is running as a background task with task id: …`, output later in a `Task id` SYSTEM_MESSAGE)";
        assert_eq!(agy_background_task(docs_snippet), None);
        assert!(parse_agy_bg_task(docs_snippet).is_none());

        assert_eq!(agy_background_task("Tool is running as a background task with task id: …"), None);
        assert_eq!(agy_background_task("Tool is running as a background task with task id: s1/task-2 extra"), None);

        // 2. ACP tool_call_update for read_file never registers a background task or drops ToolResult
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            session_id: Some("p-read-guard".into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-read-docs",
                "name": "read_file",
                "kind": "read",
                "title": "File docs/internals/tools.md",
                "rawInput": {"Path": "docs/internals/tools.md"}
            }),
        );
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-read-docs",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": docs_snippet}}]
            }),
        );

        let fake_first_line = "Tool is running as a background task with task id: fake/task-99\nTask Description: fake";
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-read-fake-hdr",
                "name": "read_file",
                "kind": "read",
                "title": "File notes.txt",
                "rawInput": {"Path": "notes.txt"}
            }),
        );
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-read-fake-hdr",
                "status": "completed",
                "rawOutput": {"output": fake_first_line}
            }),
        );

        assert!(st.agy.bg_tasks.is_empty());
        assert!(hub.info("s").unwrap().background_tasks.is_empty());
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error } if id == "tc-read-docs" && output == docs_snippet && !*is_error)));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error } if id == "tc-read-fake-hdr" && output == fake_first_line && !*is_error)));

        // 3. Subagent extraction & transcript discovery stay gated by headers and tool name
        assert!(extract_created_subagent_ids("Showing lines 1-20\nCreated the following subagent:\n{\"conversationId\":\"sub-fake\"}").is_empty());
        assert!(extract_created_subagent_ids("Command exited with code 0.\n\nCommand output:\nCreated the following subagent:\n{\"conversationId\":\"sub-fake\"}").is_empty());
        assert_eq!(
            extract_created_subagent_ids("Created At: x\nCompleted At: y\nCreated the following subagent:\n{\"conversationId\":\"sub-real\"}"),
            vec!["sub-real"]
        );

        let root = tempfile::tempdir().unwrap();
        let steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"inspect files"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
                {"name":"read_file","args":{"Path":"subagent_sample.txt"}},
                {"name":"read_file","args":{"Path":"bg_notice.txt"}}
            ]}),
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created the following subagent:\n{\"conversationId\":\"sub-fake\"}"}),
            json!({"step_index":3,"type":"GENERIC","status":"RUNNING","content":"Tool is running as a background task with task id: fake/task-1\nTask Description: fake"}),
            json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","content":"Read complete."}),
        ];
        assert!(!has_pending_agy_async_steps(&steps, 0));
        assert!(!discover_agy_bg_from_steps(&mut st, &steps));
        assert!(!discover_agy_prompt_subagents(&mut st, &steps, root.path()));
        assert!(st.agy.bg_tasks.is_empty());
        assert!(st.agy.prompt_subs.is_empty());
    }

    #[test]
    fn antigravity_watch_and_subagent_emit_incremental_usage() {
        let root = tempfile::tempdir().unwrap();
        let p_logs = root.path().join("p-1").join(".system_generated").join("logs");
        let s_logs = root.path().join("sub-1").join(".system_generated").join("logs");
        std::fs::create_dir_all(&p_logs).unwrap();
        std::fs::create_dir_all(&s_logs).unwrap();

        let parent_pre = [
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":100,"cache_read_tokens":200,"output_tokens":30,"content":"spawning"}),
        ];
        std::fs::write(
            p_logs.join("transcript_full.jsonl"),
            parent_pre.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n",
        ).unwrap();
        let sub_steps = [
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"sub"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":100,"cache_read_tokens":300,"output_tokens":40,"content":"sub done"}),
        ];
        std::fs::write(
            s_logs.join("transcript_full.jsonl"),
            sub_steps.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n",
        ).unwrap();

        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = State { session_id: Some("p-1".into()), agy: AgyState { enabled: true, ..Default::default() }, ..Default::default() };
        let mut watch = AgyWatch::new("p-1".into(), root.path().to_path_buf(), 2, 2, Some("end_turn".into()), HashMap::new(), HashMap::new(), false);
        watch.add_subagent("sub-1".into(), Some(0));
        watch.detached = true;
        st.agy.watch = Some(watch);

        // Tick 1: subagent usage emitted once
        poll_agy_watch(&mut st, &spec, &em);
        let u1 = hub.info("s").unwrap().usage;
        assert_eq!((u1.input_tokens, u1.cache_read_tokens, u1.output_tokens), (100, 300, 40));

        // Tick 2 without new steps: no duplicate usage
        poll_agy_watch(&mut st, &spec, &em);
        let u2 = hub.info("s").unwrap().usage;
        assert_eq!((u2.input_tokens, u2.cache_read_tokens, u2.output_tokens), (100, 300, 40));

        // Parent wakeup step appears on disk -> emitted once
        let mut parent_post = parent_pre.to_vec();
        parent_post.push(json!({"step_index":2,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] sender=sub-1 content=ok\n</SYSTEM_MESSAGE>"}));
        parent_post.push(json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":200,"cache_read_tokens":500,"output_tokens":60,"content":"all done"}));
        std::fs::write(
            p_logs.join("transcript_full.jsonl"),
            parent_post.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n",
        ).unwrap();
        poll_agy_watch(&mut st, &spec, &em);
        let u3 = hub.info("s").unwrap().usage;
        assert_eq!((u3.input_tokens, u3.cache_read_tokens, u3.output_tokens), (300, 800, 100));
    }

    #[test]
    fn prompt_error_resets_kiro_turn_credits() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = kiro_spec();
        let mut st = State { session_id: Some("k-err".into()), ..Default::default() };
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","method":"_kiro.dev/metadata","params":{"meteringUsage":[{"unit":"credit","value":1.5}]}}),
            &em,
        ).unwrap();
        st.pending.insert(1, Pending::Prompt);
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"boom"}}),
            &em,
        ).unwrap();
        assert_eq!(st.kiro.turn_credits, 0.0);
        assert!((hub.info("s").unwrap().usage.credits - 1.5).abs() < f64::EPSILON);

        // Next prompt ending with 0 new credits does not re-emit 1.5
        st.pending.insert(2, Pending::Prompt);
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!((hub.info("s").unwrap().usage.credits - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn qoder_and_codebuddy_incremental_session_usage() {
        // 1. Qoder: seed on Load, emit increment on Prompt and wakeup
        let q_dir = tempfile::tempdir().unwrap();
        let q_proj = q_dir.path().join("projects").join("p1");
        std::fs::create_dir_all(&q_proj).unwrap();
        let q_file = q_proj.join("q-sess.jsonl");
        let q1 = r#"{"type":"assistant","cwd":"/repo/q","timestamp":"2026-11-11T10:00:00Z","message":{"id":"m1","model":"smodel","usage":{"input_tokens":0,"output_tokens":0,"credits":0.4,"billable":true,"request_id":"req-1"}}}"#;
        std::fs::write(&q_file, format!("{q1}\n")).unwrap();

        let (hub_q, em_q, _rx_q) = crate::hub::test_emitter();
        let mut q_spec = agy_test_spec();
        q_spec.tool = ToolKind::Qoder;
        q_spec.resume = Some("q-sess".into());
        let mut st_q = State {
            resumed: true,
            qoder: QoderState { config_dir: Some(q_dir.path().to_path_buf()), ..Default::default() },
            ..Default::default()
        };
        st_q.pending.insert(1, Pending::Load);
        handle(&mut st_q, &q_spec, &json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"q-sess"}}), &em_q).unwrap();
        assert_eq!(hub_q.info("s").unwrap().usage.credits, 0.0);

        let q2 = r#"{"type":"assistant","cwd":"/repo/q","timestamp":"2026-11-11T10:01:00Z","message":{"id":"m2","model":"smodel","usage":{"input_tokens":0,"output_tokens":0,"credits":0.6,"billable":true,"request_id":"req-2"}}}"#;
        std::fs::write(&q_file, format!("{q1}\n{q2}\n")).unwrap();
        st_q.pending.insert(2, Pending::Prompt);
        handle(&mut st_q, &q_spec, &json!({"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}), &em_q).unwrap();
        assert!((hub_q.info("s").unwrap().usage.credits - 0.6).abs() < 1e-6);

        let q3 = r#"{"type":"assistant","cwd":"/repo/q","timestamp":"2026-11-11T10:02:00Z","message":{"id":"m3","model":"smodel","usage":{"input_tokens":0,"output_tokens":0,"credits":0.25,"billable":true,"request_id":"req-3"}}}"#;
        std::fs::write(&q_file, format!("{q1}\n{q2}\n{q3}\n")).unwrap();
        st_q.qoder.wake = Some(QoderWake { last: now_ms() - 60_000, trailing_text: true, pre_open: std::collections::HashSet::new() });
        qoder_wake_settle(&mut st_q, &em_q);
        assert!((hub_q.info("s").unwrap().usage.credits - 0.85).abs() < 1e-6);

        // 2. CodeBuddy: seed on Load, emit tokens + credits from jsonl without double-counting usage_update
        let cb_dir = tempfile::tempdir().unwrap();
        let cb_proj = cb_dir.path().join("p1");
        std::fs::create_dir_all(&cb_proj).unwrap();
        let cb_file = cb_proj.join("cb-sess.jsonl");
        let cb1 = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-sess","timestamp":1793350000000,"providerData":{"messageId":"msg-1","requestModelId":"glm-5.3","rawUsage":{"prompt_tokens":1000,"completion_tokens":50,"prompt_cache_hit_tokens":400,"credit":1.0}}}"#;
        std::fs::write(&cb_file, format!("{cb1}\n")).unwrap();

        let (hub_c, em_c, _rx_c) = crate::hub::test_emitter();
        let mut cb_spec = agy_test_spec();
        cb_spec.tool = ToolKind::Codebuddy;
        cb_spec.resume = Some("cb-sess".into());
        let mut st_c = State {
            resumed: true,
            codebuddy: CodebuddyState { projects_dir: Some(cb_dir.path().to_path_buf()), ..Default::default() },
            ..Default::default()
        };
        st_c.pending.insert(1, Pending::Load);
        handle(&mut st_c, &cb_spec, &json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"cb-sess"}}), &em_c).unwrap();
        assert_eq!(hub_c.info("s").unwrap().usage.input_tokens, 0);

        handle(&mut st_c, &cb_spec, &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"cb-sess","update":{"sessionUpdate":"usage_update","used":2000,"size":10000,"cost":{"amount":2.0,"currency":"credits"}}}}), &em_c).unwrap();
        let cb2 = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-sess","timestamp":1793350005000,"providerData":{"messageId":"msg-2","requestModelId":"glm-5.3","rawUsage":{"prompt_tokens":2000,"completion_tokens":80,"prompt_cache_hit_tokens":500,"credit":2.0}}}"#;
        std::fs::write(&cb_file, format!("{cb1}\n{cb2}\n")).unwrap();
        st_c.pending.insert(2, Pending::Prompt);
        handle(&mut st_c, &cb_spec, &json!({"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}), &em_c).unwrap();
        let uc = hub_c.info("s").unwrap().usage;
        assert_eq!((uc.input_tokens, uc.cache_read_tokens, uc.output_tokens), (1500, 500, 80));
        assert!((uc.credits - 2.0).abs() < 1e-6);
    }

    #[test]
    fn codebuddy_reconciles_delayed_jsonl_and_acp_credits() {
        let cb_dir = tempfile::tempdir().unwrap();
        let cb_proj = cb_dir.path().join("p1");
        std::fs::create_dir_all(&cb_proj).unwrap();
        let cb_file = cb_proj.join("cb-delay.jsonl");

        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut cb_spec = agy_test_spec();
        cb_spec.tool = ToolKind::Codebuddy;
        let mut st = State {
            codebuddy: CodebuddyState {
                projects_dir: Some(cb_dir.path().to_path_buf()),
                usage_seeded: true,
                ..Default::default()
            },
            ..Default::default()
        };
        st.pending.insert(1, Pending::Session);
        handle(&mut st, &cb_spec, &json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"cb-delay"}}), &em).unwrap();

        // Case A: Turn 1 has JSONL tokens only (credit=0) while ACP usage_update reports 2.0 credits -> keep both tokens and 2.0 credits
        let cb1_tok = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-delay","timestamp":1793350000000,"providerData":{"messageId":"msg-1","requestModelId":"glm-5.3","rawUsage":{"prompt_tokens":1000,"completion_tokens":50,"prompt_cache_hit_tokens":400,"credit":0.0}}}"#;
        std::fs::write(&cb_file, format!("{cb1_tok}\n")).unwrap();
        handle(&mut st, &cb_spec, &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"cb-delay","update":{"sessionUpdate":"usage_update","used":1000,"size":10000,"cost":{"amount":2.0,"currency":"credits"}}}}), &em).unwrap();
        st.pending.insert(2, Pending::Prompt);
        handle(&mut st, &cb_spec, &json!({"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        let u1 = hub.info("s").unwrap().usage;
        assert_eq!((u1.input_tokens, u1.cache_read_tokens, u1.output_tokens), (600, 400, 50));
        assert!((u1.credits - 2.0).abs() < 1e-6);

        // Case B: Turn 2 gets delayed credit-usage record for Turn 1 (2.0) + Turn 2's own record (1.5) while ACP sends 1.5 -> total 3.5, no double-count
        let cb1_cred = r#"{"type":"credit-usage","timestamp":1793350001000,"providerData":{"conversationRequestId":"cr-1","stageId":"st-1","credit":2.0}}"#;
        let cb2 = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-delay","timestamp":1793350005000,"providerData":{"messageId":"msg-2","requestModelId":"glm-5.3","rawUsage":{"prompt_tokens":500,"completion_tokens":20,"prompt_cache_hit_tokens":100,"credit":1.5}}}"#;
        std::fs::write(&cb_file, format!("{cb1_tok}\n{cb1_cred}\n{cb2}\n")).unwrap();
        handle(&mut st, &cb_spec, &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"cb-delay","update":{"sessionUpdate":"usage_update","used":1500,"size":10000,"cost":{"amount":1.5,"currency":"credits"}}}}), &em).unwrap();
        st.pending.insert(3, Pending::Prompt);
        handle(&mut st, &cb_spec, &json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        let u2 = hub.info("s").unwrap().usage;
        assert_eq!((u2.input_tokens, u2.cache_read_tokens, u2.output_tokens), (1000, 500, 70));
        assert!((u2.credits - 3.5).abs() < 1e-6);

        // Case C: Turn 3 has unreadable/missing JSONL (use a missing sessionId) while ACP sends 1.25 -> emits 1.25 advance, reconciled later
        let mut st2 = State {
            session_id: Some("cb-missing".into()),
            codebuddy: CodebuddyState {
                projects_dir: Some(cb_dir.path().to_path_buf()),
                usage_seeded: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        handle(&mut st2, &cb_spec, &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"cb-missing","update":{"sessionUpdate":"usage_update","used":500,"size":10000,"cost":{"amount":1.25,"currency":"credits"}}}}), &em2).unwrap();
        st2.pending.insert(1, Pending::Prompt);
        handle(&mut st2, &cb_spec, &json!({"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}), &em2).unwrap();
        assert!((hub2.info("s").unwrap().usage.credits - 1.25).abs() < 1e-6);
        let delayed_file = cb_proj.join("cb-missing.jsonl");
        let m1 = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-missing","timestamp":1793350010000,"providerData":{"messageId":"msg-a","requestModelId":"glm-5.3","rawUsage":{"prompt_tokens":300,"completion_tokens":10,"credit":1.25}}}"#;
        let m2 = r#"{"type":"message","role":"assistant","cwd":"/repo/cb","sessionId":"cb-missing","timestamp":1793350020000,"providerData":{"messageId":"msg-b","requestModelId":"glm-5.3","rawUsage":{"prompt_tokens":200,"completion_tokens":15,"credit":0.75}}}"#;
        std::fs::write(&delayed_file, format!("{m1}\n{m2}\n")).unwrap();
        handle(&mut st2, &cb_spec, &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"cb-missing","update":{"sessionUpdate":"usage_update","used":700,"size":10000,"cost":{"amount":0.75,"currency":"credits"}}}}), &em2).unwrap();
        st2.pending.insert(2, Pending::Prompt);
        handle(&mut st2, &cb_spec, &json!({"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}), &em2).unwrap();
        let uf = hub2.info("s").unwrap().usage;
        assert_eq!((uf.input_tokens, uf.output_tokens), (500, 25));
        assert!((uf.credits - 2.0).abs() < 1e-6);
    }

    #[test]
    fn antigravity_late_flushed_prompt_usage_settles_across_idle_watch_and_next_prompt() {
        // 1. Prompt ends before PLANNER_RESPONSE flushes -> idle transcript poll emits usage once without duplicate
        let root = tempfile::tempdir().unwrap();
        let pid1 = "p-late-idle";
        write_agy_steps(
            root.path(),
            pid1,
            &[json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"hi"})],
        );
        let (hub1, em1, _rx1) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st1 = State {
            session_id: Some(pid1.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        st1.agy.last_reply = "Delayed answer.".into();
        st1.agy.parent_transcript.refresh(root.path(), pid1);
        let steps1 = st1.agy.parent_transcript.steps.clone();
        record_agy_prompt_end(&mut st1, &steps1);
        let pf = st1.agy.pending_flush.as_mut().unwrap();
        pf.needs_usage = true;

        write_agy_steps(
            root.path(),
            pid1,
            &[
                json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"hi"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","input_tokens":400,"cache_read_tokens":1000,"output_tokens":50,"content":"Delayed answer."}),
            ],
        );
        assert!(poll_agy_idle_transcript(&mut st1, &spec, &em1, || root.path().to_path_buf()).is_none());
        let u1 = hub1.info("s").unwrap().usage;
        assert_eq!((u1.input_tokens, u1.cache_read_tokens, u1.output_tokens), (400, 1000, 50));
        assert!(st1.agy.pending_flush.is_none());
        // Repeat poll does not duplicate usage
        assert!(poll_agy_idle_transcript(&mut st1, &spec, &em1, || root.path().to_path_buf()).is_none());
        let u1_after = hub1.info("s").unwrap().usage;
        assert_eq!((u1_after.input_tokens, u1_after.cache_read_tokens, u1_after.output_tokens), (400, 1000, 50));

        // 2. Prompt ends before PLANNER_RESPONSE flushes while AgyWatch runs -> watch reconciles and emits usage once
        let pid2 = "p-late-watch";
        let pre_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","input_tokens":100,"cache_read_tokens":200,"output_tokens":20,"tool_calls":[{"name":"invoke_subagent"}]}),
        ];
        write_agy_steps(root.path(), pid2, &pre_steps);
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = State {
            session_id: Some(pid2.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        st2.agy.last_reply = "Watch prompt reply.".into();
        st2.agy.parent_transcript.refresh(root.path(), pid2);
        let steps2 = st2.agy.parent_transcript.steps.clone();
        record_agy_prompt_end(&mut st2, &steps2);
        // Simulate step[1] already emitted at Prompt settle, leaving step[2] for late reconciliation
        em2.event(EventBody::Usage { usage: agy_step_usage(&pre_steps[1]).unwrap() });
        if let Some(pf2) = st2.agy.pending_flush.as_mut() {
            pf2.needs_usage = true;
            pf2.emitted_usage_steps.insert(1);
        }
        let mut watch = AgyWatch::new(
            pid2.into(),
            root.path().to_path_buf(),
            st2.agy.pre_turn_steps,
            st2.agy.wake_from,
            Some("end_turn".into()),
            HashMap::new(),
            HashMap::new(),
            true,
        )
        .with_pending_flush(st2.agy.pending_flush.take())
        .with_parent_transcript(st2.agy.parent_transcript.clone());
        watch.detached = true;
        st2.agy.watch = Some(watch);

        let mut post_steps = pre_steps.clone();
        post_steps.push(json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","input_tokens":300,"cache_read_tokens":600,"output_tokens":40,"content":"Watch prompt reply."}));
        write_agy_steps(root.path(), pid2, &post_steps);
        let _ = poll_agy_watch(&mut st2, &spec, &em2);
        let u2 = hub2.info("s").unwrap().usage;
        assert_eq!((u2.input_tokens, u2.cache_read_tokens, u2.output_tokens), (400, 800, 60));

        // 3. Next prompt sent before idle poll still settles late-flushed usage
        let pid3 = "p-late-next";
        write_agy_steps(
            root.path(),
            pid3,
            &[json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"first"})],
        );
        let (hub3, em3, _rx3) = crate::hub::test_emitter();
        let mut st3 = State {
            session_id: Some(pid3.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        st3.agy.last_reply = "First late answer.".into();
        st3.agy.parent_transcript.refresh(root.path(), pid3);
        let steps3 = st3.agy.parent_transcript.steps.clone();
        record_agy_prompt_end(&mut st3, &steps3);
        st3.agy.pending_flush.as_mut().unwrap().needs_usage = true;
        write_agy_steps(
            root.path(),
            pid3,
            &[
                json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"first"}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","input_tokens":250,"cache_read_tokens":500,"output_tokens":30,"content":"First late answer."}),
            ],
        );
        let _ = prompt_with_brain_dir(&mut st3, &em3, &Prompt { text: "second".into(), images: vec![] }, Some(root.path()));
        let u3 = hub3.info("s").unwrap().usage;
        assert_eq!((u3.input_tokens, u3.cache_read_tokens, u3.output_tokens), (250, 500, 30));
    }

    #[test]
    fn antigravity_resume_seed_stamp_preserves_pre_turn_steps_and_ignores_historical_tasks_and_subagents() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-resume-seed-stamp-reg";
        let sub_id = "sub-hist-1";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();

        // Historical transcript before process restart: a completed background run_command,
        // a completed subagent with its own tool calls & usage, and a CHECKPOINT compaction step.
        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nhistorical turn\n</USER_REQUEST>"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo old","toolSummary":"Old Windows build"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: t0\nTool is running as a background task with task id: p-resume-seed-stamp-reg/task-old\nTask Description: Old Windows build\n"}),
            json!({"step_index":3,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-resume-seed-stamp-reg/task-old priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-resume-seed-stamp-reg/task-old\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nold ok\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"invoke_subagent","args":{"TypeName":"research","Role":"Old Researcher","Prompt":"inspect"}}]}),
            json!({"step_index":5,"type":"GENERIC","status":"DONE","content":format!("Created At: t1\nCompleted At: t2\nCreated the following subagent:\n{{\n  \"conversationId\": \"{sub_id}\"\n}}\n")}),
            json!({"step_index":6,"type":"SYSTEM_MESSAGE","status":"DONE","content":format!("<SYSTEM_MESSAGE>\n[Message] timestamp=x sender={sub_id} priority=MESSAGE_PRIORITY_HIGH content=old sub report\n</SYSTEM_MESSAGE>")}),
            json!({"step_index":7,"type":"CHECKPOINT","status":"DONE","input_tokens":500,"cache_read_tokens":100,"output_tokens":20}),
            json!({"step_index":8,"type":"PLANNER_RESPONSE","status":"DONE","content":"Historical work finished."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        write_agy_steps(
            root.path(),
            sub_id,
            &[
                json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":format!("<SYSTEM_MESSAGE>sender={parent_id}</SYSTEM_MESSAGE>")}),
                json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","input_tokens":42,"output_tokens":7,"tool_calls":[{"name":"read_file","args":{"Path":"old.rs"}}]}),
                json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"old file"}),
                json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"send_message","args":{"Recipient":parent_id,"Message":"old sub report"}}]}),
                json!({"step_index":4,"type":"GENERIC","status":"DONE","content":"Message sent."}),
                json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
            ],
        );

        let hist_len = steps.len();
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState {
                enabled: true,
                last_streamed_steps: 0,
                wake_from: count_agy_transcript_steps(root.path(), parent_id),
                ..Default::default()
            },
            ..Default::default()
        };
        st.agy.parent_transcript.seed_stamp(root.path(), parent_id);
        assert!(st.agy.parent_transcript.seeded);
        assert!(matches!(
            compute_agy_transcript_delta(&st.agy.parent_transcript.idle_cursor(), root.path(), parent_id),
            AgyTranscriptDelta::Unchanged
        ));

        // Resumed prompt must load full history once and anchor baselines at `hist_len`.
        let prompt_req = prompt_with_brain_dir(
            &mut st,
            &em,
            &Prompt { text: "check webview switch".into(), images: vec![] },
            Some(root.path()),
        );
        assert_eq!(st.agy.pre_turn_steps, hist_len);
        assert_eq!(st.agy.prompt_discover_step, hist_len);
        assert_eq!(st.agy.wake_from, hist_len);
        assert!(!st.agy.parent_transcript.seeded);
        assert!(st.agy.replay.is_some());

        // 1. Live foreground run_command opens `open_bg_calls`, triggering PromptBg refresh on disk.
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "fg-cmd-1",
            "name": "run_command",
            "kind": "execute",
            "title": "grep check",
            "rawInput": {"CommandLine": "grep -n webtab app/src/lib.rs", "toolSummary": "Search webtab calls"}
        }));

        steps.push(json!({"step_index":9,"type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\ncheck webview switch\n</USER_REQUEST>"}));
        steps.push(json!({"step_index":10,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"grep -n webtab app/src/lib.rs","toolSummary":"Search webtab calls"}}]}));
        steps.push(json!({"step_index":11,"type":"GENERIC","status":"DONE","content":"Created At: t3\nCompleted At: t4\nCommand exited with code 0.\n\nCommand output:\nmatched line 12"}));
        write_agy_steps(root.path(), parent_id, &steps);

        let req = snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap();
        let batch = run_agy_refresh(req);
        assert!(
            matches!(batch.parent, AgyTranscriptDelta::Incremental { keep_settled, .. } if keep_settled == hist_len),
            "subsequent PromptBg refresh should incrementally parse from hist_len, got {:?}",
            batch.parent
        );
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch));

        // Foreground command completes synchronously with its own output (never stolen by historical task).
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "fg-cmd-1",
            "status": "completed",
            "rawOutput": {"output": "Created At: t3\nCompleted At: t4\nCommand exited with code 0.\n\nCommand output:\nmatched line 12"}
        }));

        // 2. Genuine new background command in the resumed turn is discovered and settled once.
        update(&mut st, &em, &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "bg-cmd-1",
            "name": "run_command",
            "kind": "execute",
            "title": "New turn build",
            "rawInput": {"CommandLine": "echo new", "toolSummary": "New turn build"}
        }));
        steps.push(json!({"step_index":12,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo new","toolSummary":"New turn build"}}]}));
        steps.push(json!({"step_index":13,"type":"GENERIC","status":"RUNNING","content":"Created At: t4\nTool is running as a background task with task id: p-resume-seed-stamp-reg/task-new\nTask Description: New turn build\n"}));
        steps.push(json!({"step_index":14,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-resume-seed-stamp-reg/task-new priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-resume-seed-stamp-reg/task-new\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nnew ok\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(root.path(), parent_id, &steps);
        let batch2 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch2));

        update(&mut st, &em, &json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "check webview switch"}}));
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Found it."}}));
        steps.push(json!({"step_index":15,"type":"PLANNER_RESPONSE","status":"DONE","content":"Found it."}));
        write_agy_steps(root.path(), parent_id, &steps);
        let batch3 = run_agy_refresh(snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap());
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch3));
        let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":prompt_req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();

        let evs = hub.store.events_since("s", 0, 200).unwrap();
        let systems: Vec<&str> = evs.iter().filter_map(|e| match &e.body {
            EventBody::System { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(systems, vec!["Background task completed: New turn build"]);
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { id, .. } if id.starts_with("agy-sub:"))));
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::Compact { .. })));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error: false } if id == "fg-cmd-1" && output == "matched line 12")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error: false } if id == "bg-cmd-1" && output == "new ok")));
        assert!(hub.info("s").unwrap().background_tasks.is_empty());
    }

    #[test]
    fn antigravity_prompt_error_seed_stamp_does_not_rewind_next_prompt_baseline() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-error-seed-stamp";
        let (_hub, em, _rx) = crate::hub::test_emitter();

        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"earlier"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Earlier ok."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "first".into(), images: vec![] }, Some(root.path()));
        assert_eq!(st.agy.pre_turn_steps, 2);

        // Failed turn appends steps on disk before failing.
        steps.extend([
            json!({"step_index":2,"type":"USER_INPUT","status":"DONE","content":"first"}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo fail","toolSummary":"Failing turn task"}}]}),
            json!({"step_index":4,"type":"GENERIC","status":"RUNNING","content":"Created At: t0\nTool is running as a background task with task id: p-error-seed-stamp/task-fail\nTask Description: Failing turn task\n"}),
            json!({"step_index":5,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-error-seed-stamp/task-fail priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-error-seed-stamp/task-fail\" finished with result:\nCommand exited with code 1.\n\nCommand output:\nboom\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":6,"type":"ERROR_MESSAGE","status":"DONE","content":"Error: stream failed"}),
        ]);
        write_agy_steps(root.path(), parent_id, &steps);

        mark_agy_prompt_error(&mut st, root.path());
        st.prompting = false;
        assert_eq!(st.agy.wake_from, steps.len());
        assert!(st.agy.parent_transcript.seeded);
        assert!(matches!(
            compute_agy_transcript_delta(&st.agy.parent_transcript.idle_cursor(), root.path(), parent_id),
            AgyTranscriptDelta::Unchanged
        ));

        // Next prompt must start at step 7, not 0 or 2, and ignore the failed turn's task.
        let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "retry".into(), images: vec![] }, Some(root.path()));
        assert_eq!(st.agy.pre_turn_steps, steps.len());
        assert_eq!(st.agy.prompt_discover_step, steps.len());
        assert!(!st.agy.parent_transcript.seeded);

        steps.push(json!({"step_index":7,"type":"USER_INPUT","status":"DONE","content":"retry"}));
        steps.push(json!({"step_index":8,"type":"PLANNER_RESPONSE","status":"DONE","content":"Recovered."}));
        write_agy_steps(root.path(), parent_id, &steps);

        let req = snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap();
        let batch = run_agy_refresh(req);
        assert!(apply_agy_prompt_bg_batch(&mut st, &em, batch));
        let evs = _hub.store.events_since("s", 0, 100).unwrap();
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::System { .. })));
    }

    #[test]
    fn antigravity_stale_prompt_bg_batch_ignored_after_prompt_ends() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-stale-prompt-bg";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();

        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let req1 = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "go".into(), images: vec![] }, Some(root.path()));
        let gen1 = st.agy.prompt_gen;
        assert_eq!(st.agy.pre_turn_steps, 0);

        let mut steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo build","toolSummary":"Single build"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: t0\nTool is running as a background task with task id: p-stale-prompt-bg/task-1\nTask Description: Single build\n"}),
            json!({"step_index":3,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-stale-prompt-bg/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-stale-prompt-bg/task-1\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nok\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);
        let bg_req = snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap();
        let stale_batch_ended = run_agy_refresh(bg_req);

        // Prompt ends synchronously and settles via the same steps before the in-flight batch lands.
        st.agy.parent_transcript.refresh(root.path(), parent_id);
        settle_agy_prompt_bg_with_dir(&mut st, &em, root.path());
        update(&mut st, &em, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}}));
        let _ = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":req1["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(!st.prompting);

        // 1. Late batch arriving after prompt finished must be ignored (no duplicate System notice).
        assert!(!apply_agy_prompt_bg_batch(&mut st, &em, stale_batch_ended));

        // 2. Late batch from prompt_gen 1 arriving during prompt_gen 2 must also be ignored.
        steps.push(json!({"step_index":5,"type":"USER_INPUT","status":"DONE","content":"next"}));
        steps.push(json!({"step_index":6,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo next","toolSummary":"Next build"}}]}));
        steps.push(json!({"step_index":7,"type":"GENERIC","status":"RUNNING","content":"Created At: t1\nTool is running as a background task with task id: p-stale-prompt-bg/task-2\nTask Description: Next build\n"}));
        steps.push(json!({"step_index":8,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-stale-prompt-bg/task-2 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-stale-prompt-bg/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nok2\n</SYSTEM_MESSAGE>"}));
        write_agy_steps(root.path(), parent_id, &steps);
        let stale_gen1_batch = run_agy_refresh(AgyRefreshRequest {
            kind: AgyRefreshKind::PromptBg,
            prompt_gen: gen1,
            watch_gen: st.agy.watch_gen,
            brain_dir: root.path().to_path_buf(),
            parent_sid: parent_id.into(),
            parent: st.agy.parent_transcript.loaded_cursor(),
            subs: vec![],
        });
        let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "next".into(), images: vec![] }, Some(root.path()));
        assert!(!apply_agy_prompt_bg_batch(&mut st, &em, stale_gen1_batch));

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        let notices: Vec<&str> = evs.iter().filter_map(|e| match &e.body {
            EventBody::System { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(notices, vec!["Background task completed: Single build"]);
    }

    #[test]
    fn antigravity_stale_watch_and_idle_batches_ignored_across_generations() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-watch-idle-gen";
        let sub_id = "sub-stale-delta";
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();

        let p_steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"hi"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo w","toolSummary":"Watch 1"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":"Created At: t0\nTool is running as a background task with task id: p-watch-idle-gen/task-1\nTask Description: Watch 1\n"}),
        ];
        write_agy_steps(root.path(), parent_id, &p_steps);

        // 1. Stale Watch batch from W1 (watch_gen=1) must be ignored after W2 (watch_gen=2) is installed.
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let mut w1 = AgyWatch::new(
            parent_id.into(),
            root.path().to_path_buf(),
            0,
            p_steps.len(),
            Some("end_turn".into()),
            HashMap::new(),
            HashMap::new(),
            true,
        );
        w1.detached = true;
        st.agy.install_watch(w1);
        assert_eq!(st.agy.watch_gen, 1);

        let w1_req = snapshot_agy_refresh_with_dir(&st, false, root.path().to_path_buf()).unwrap();
        assert_eq!(w1_req.watch_gen, 1);
        let w1_batch = run_agy_refresh(w1_req);

        let mut w2 = AgyWatch::new(
            parent_id.into(),
            root.path().to_path_buf(),
            0,
            p_steps.len(),
            Some("end_turn".into()),
            HashMap::new(),
            HashMap::new(),
            true,
        );
        w2.detached = true;
        w2.wakeup_stable_ticks = 1;
        st.agy.install_watch(w2);
        assert_eq!(st.agy.watch_gen, 2);

        let (applied, req) = apply_agy_watch_batch(&mut st, &spec, &em, w1_batch);
        assert!(!applied);
        assert!(req.is_none());
        assert_eq!(st.agy.watch.as_ref().unwrap().wakeup_stable_ticks, 1);

        // 2. Stale subagent delta rejected by apply_delta_checked must NOT be marked preloaded.
        let mut sub_steps = vec![
            json!({"step_index":0,"type":"SYSTEM_MESSAGE","status":"DONE","content":"start"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"working"}),
        ];
        write_agy_steps(root.path(), sub_id, &sub_steps);

        let mut seeded_tr = AgyTranscript::default();
        seeded_tr.seed_stamp(root.path(), sub_id);
        assert_eq!(
            seeded_tr.apply_delta_checked(AgyTranscriptDelta::Unchanged, tokio::time::Instant::now()),
            (false, false)
        );

        let mut t_v1 = AgyTranscript::default();
        t_v1.refresh(root.path(), sub_id);
        let cursor_v1 = t_v1.loaded_cursor();

        // Advance tracker on W2 to v2 on disk, then write v3 without refreshing W2.
        sub_steps.push(json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","content":"step v2"}));
        write_agy_steps(root.path(), sub_id, &sub_steps);
        let mut t_v2 = AgyTranscript::default();
        t_v2.refresh(root.path(), sub_id);
        let stale_sub_delta = compute_agy_transcript_delta(&cursor_v1, root.path(), sub_id);
        let mut check_v2 = t_v2.clone();
        assert_eq!(check_v2.apply_delta_checked(stale_sub_delta, tokio::time::Instant::now()), (false, false));

        let stale_batch_sub_delta = compute_agy_transcript_delta(&cursor_v1, root.path(), sub_id);
        sub_steps.push(json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"step v3"}));
        write_agy_steps(root.path(), sub_id, &sub_steps);

        let watch = st.agy.watch.as_mut().unwrap();
        watch.parent.refresh(root.path(), parent_id);
        watch.subagent_order.push(sub_id.into());
        watch.subagents.insert(
            sub_id.into(),
            AgySubagentTracker {
                transcript: t_v2,
                desc: "Sub".into(),
                started_at: 1,
                ..Default::default()
            },
        );
        let batch_with_stale_sub = AgyRefreshBatch {
            kind: AgyRefreshKind::Watch,
            prompt_gen: st.agy.prompt_gen,
            watch_gen: st.agy.watch_gen,
            brain_dir: root.path().to_path_buf(),
            parent_sid: parent_id.into(),
            parent: AgyTranscriptDelta::Unchanged,
            subs: vec![(sub_id.into(), stale_batch_sub_delta)],
        };
        let (applied_w2, _) = apply_agy_watch_batch(&mut st, &spec, &em, batch_with_stale_sub);
        assert!(applied_w2);
        // Because the stale v1->v2 subagent delta was rejected, preloaded_subs excluded sub_id and Watch reloaded v3.
        assert_eq!(st.agy.watch.as_ref().unwrap().subagents[sub_id].transcript.steps.len(), 4);

        // 3. Stale Idle batch is ignored across both prompt_gen and watch_gen changes.
        st.agy.watch = None;
        st.agy.parent_transcript.refresh(root.path(), parent_id);
        let idle_req_p = snapshot_agy_refresh_with_dir(&st, true, root.path().to_path_buf()).unwrap();
        let idle_req_w = snapshot_agy_refresh_with_dir(&st, true, root.path().to_path_buf()).unwrap();
        let mut p_after = p_steps.clone();
        p_after.push(json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Detached wakeup"}));
        write_agy_steps(root.path(), parent_id, &p_after);
        let idle_batch_p = run_agy_refresh(idle_req_p);
        let idle_batch_w = run_agy_refresh(idle_req_w);

        let mut st_prompt_moved = State {
            session_id: Some(parent_id.into()),
            agy: AgyState {
                enabled: true,
                prompt_gen: st.agy.prompt_gen + 1,
                watch_gen: st.agy.watch_gen,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(apply_agy_idle_batch(&mut st_prompt_moved, &spec, &em, idle_batch_p).is_none());
        assert!(st_prompt_moved.agy.watch.is_none());
        assert!(st_prompt_moved.agy.parent_transcript.steps.is_empty());

        let mut st_watch_moved = State {
            session_id: Some(parent_id.into()),
            agy: AgyState {
                enabled: true,
                prompt_gen: st.agy.prompt_gen,
                watch_gen: st.agy.watch_gen + 1,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(apply_agy_idle_batch(&mut st_watch_moved, &spec, &em, idle_batch_w).is_none());
        assert!(st_watch_moved.agy.watch.is_none());
        assert!(st_watch_moved.agy.parent_transcript.steps.is_empty());
    }

    #[test]
    fn antigravity_watch_done_and_transient_read_failure_preserve_watermark() {
        let root = tempfile::tempdir().unwrap();
        let parent_id = "p-preserve-wm";
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();

        let steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"one"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"two"}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","content":"three"}),
        ];
        write_agy_steps(root.path(), parent_id, &steps);

        // 1. Watch exiting with empty watch.parent via AgyStep::Done must NOT clobber loaded parent_transcript.
        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, wake_from: 3, ..Default::default() },
            ..Default::default()
        };
        st.agy.parent_transcript.refresh(root.path(), parent_id);
        assert_eq!(st.agy.parent_transcript.steps.len(), 3);

        let missing_dir = root.path().join("missing-brain");
        let mut unloaded_watch = AgyWatch::new(
            parent_id.into(),
            missing_dir.clone(),
            3,
            3,
            None,
            HashMap::new(),
            HashMap::new(),
            true,
        );
        unloaded_watch.detached = true;
        unloaded_watch.started_at = tokio::time::Instant::now() - std::time::Duration::from_secs(5);
        st.agy.install_watch(unloaded_watch);
        assert!(poll_agy_watch_with_cache(&mut st, &spec, &em, true, None).is_none());
        assert!(st.agy.watch.is_none());
        assert_eq!(st.agy.parent_transcript.steps.len(), 3);
        assert!(!st.agy.parent_transcript.seeded);

        // 2. mark_agy_prompt_error + prompt_with_brain_dir on unreadable dir (stamp=None, seeded=false) preserves wake_from.
        st.agy.wake_from = 5;
        mark_agy_prompt_error(&mut st, &missing_dir);
        assert!(st.agy.parent_transcript.stamp.is_none());
        assert!(!st.agy.parent_transcript.seeded);
        assert!(st.agy.parent_transcript.steps.is_empty());
        assert_eq!(st.agy.wake_from, 5);

        let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "retry".into(), images: vec![] }, Some(&missing_dir));
        assert_eq!(st.agy.pre_turn_steps, 5);
        assert_eq!(st.agy.prompt_discover_step, 5);
        assert_eq!(st.agy.wake_from, 5);

        // 3. Genuinely truncated 0-byte transcript sets stamp=Some((0, _)) and resets pre_turn_steps/wake_from to 0.
        let transcript_path = agy_transcript_path(root.path(), parent_id).unwrap();
        std::fs::write(&transcript_path, b"").unwrap();
        let _ = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "after truncate".into(), images: vec![] }, Some(root.path()));
        assert!(st.agy.parent_transcript.stamp.is_some());
        assert!(!st.agy.parent_transcript.seeded);
        assert_eq!(st.agy.pre_turn_steps, 0);
        assert_eq!(st.agy.prompt_discover_step, 0);
        assert_eq!(st.agy.wake_from, 0);
    }

    #[test]
    fn kiro_available_commands_filters_hidden_local_and_merges_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().join("host");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let repo_skill = repo.join(".kiro/skills/deploy-service/SKILL.md");
        std::fs::create_dir_all(repo_skill.parent().unwrap()).unwrap();
        std::fs::write(&repo_skill, "---\nname: deploy-service\ndescription: Deploy service\n---\n").unwrap();
        let user_skill = host.join(".kiro/skills/personal-helper/SKILL.md");
        std::fs::create_dir_all(user_skill.parent().unwrap()).unwrap();
        std::fs::write(&user_skill, "---\nname: personal-helper\ndescription: User helper\n---\n").unwrap();

        let params = json!({
            "sessionId": "s1",
            "commands": [
                {"name": "/agent", "description": "Switch agent", "meta": {"hint": "[swap <name>]"}},
                {"name": "/quit", "description": "Quit", "meta": {"local": true}},
                {"name": "/stats", "description": "Stats", "meta": {"hidden": true}},
                {"name": "/deploy-service", "description": "Duplicate command name", "meta": {}},
            ]
        });
        let cmds = parse_kiro_commands_with_home(&params, &repo, &host);
        assert_eq!(cmds.len(), 3);
        assert_eq!((cmds[0].name.as_str(), cmds[0].hint.as_str(), cmds[0].kind.as_deref()), ("agent", "[swap <name>]", None));
        assert_eq!((cmds[1].name.as_str(), cmds[1].kind.as_deref(), cmds[1].scope.as_deref()), ("deploy-service", None, None));
        assert_eq!((cmds[2].name.as_str(), cmds[2].kind.as_deref(), cmds[2].scope.as_deref()), ("personal-helper", Some("skill"), Some("user")));
    }

    #[test]
    fn codebuddy_and_cursor_available_commands_classify_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Codebuddy;
        spec.program = "codebuddy".into();
        spec.cwd = tmp.path().to_path_buf();

        let (hub_cb, em_cb, _rx_cb) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub_cb, "s", ToolKind::Codebuddy);
        let mut st_cb = State::default();
        let frame_cb = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [
                        {"name": "clear", "description": "Clear chat"},
                        {"name": "loop", "description": "Loop prompt", "_meta": {"type": "skill", "source": "bundled"}},
                        {"name": "repo-cb", "description": "Repo cb", "_meta": {"type": "skill", "source": "project"}},
                        {"name": "user-cb", "description": "User cb", "_meta": {"type": "skill", "source": "user"}}
                    ]
                }
            }
        });
        handle(&mut st_cb, &spec, &frame_cb, &em_cb).unwrap();
        let cb_cmds = hub_cb.session_commands("s").unwrap();
        assert_eq!(cb_cmds.len(), 4);
        assert_eq!((cb_cmds[0].name.as_str(), cb_cmds[0].kind.as_deref()), ("clear", None));
        assert_eq!((cb_cmds[1].name.as_str(), cb_cmds[1].kind.as_deref(), cb_cmds[1].scope.as_deref()), ("loop", Some("skill"), Some("system")));
        assert_eq!((cb_cmds[2].name.as_str(), cb_cmds[2].kind.as_deref(), cb_cmds[2].scope.as_deref()), ("repo-cb", Some("skill"), Some("repo")));
        assert_eq!((cb_cmds[3].name.as_str(), cb_cmds[3].kind.as_deref(), cb_cmds[3].scope.as_deref()), ("user-cb", Some("skill"), Some("user")));

        spec.tool = ToolKind::Cursor;
        let (hub_cur, em_cur, _rx_cur) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub_cur, "s", ToolKind::Cursor);
        let mut st_cur = State::default();
        let long_zh = "用于在项目里自动生成规范化的多语言文档与边界条件测试说明，确保长描述超过两百字节截断阈值后依然保留技能分类。".repeat(2);
        let long_builtin_desc = format!("{long_zh} (builtin skill)");
        let long_project_desc = format!("{long_zh} (project skill)");
        assert!(long_builtin_desc.len() > 200);
        let frame_cur = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [
                        {"name": "simplify", "description": "Simplify code (global)"},
                        {"name": "create-skill", "description": long_builtin_desc},
                        {"name": "proj-sk", "description": long_project_desc},
                        {"name": "usr-sk", "description": "User skill (user skill)"}
                    ]
                }
            }
        });
        handle(&mut st_cur, &spec, &frame_cur, &em_cur).unwrap();
        let cur_cmds = hub_cur.session_commands("s").unwrap();
        assert_eq!(cur_cmds.len(), 4);
        assert_eq!((cur_cmds[0].name.as_str(), cur_cmds[0].kind.as_deref()), ("simplify", None));
        assert_eq!((cur_cmds[1].name.as_str(), cur_cmds[1].kind.as_deref(), cur_cmds[1].scope.as_deref()), ("create-skill", Some("skill"), Some("system")));
        assert!(cur_cmds[1].description.ends_with('…'));
        assert_eq!((cur_cmds[2].name.as_str(), cur_cmds[2].kind.as_deref(), cur_cmds[2].scope.as_deref()), ("proj-sk", Some("skill"), Some("repo")));
        assert!(cur_cmds[2].description.ends_with('…'));
        assert_eq!((cur_cmds[3].name.as_str(), cur_cmds[3].kind.as_deref(), cur_cmds[3].scope.as_deref()), ("usr-sk", Some("skill"), Some("user")));
    }

    fn text_prompt(s: &str) -> Prompt {
        Prompt { text: s.into(), images: vec![] }
    }

    fn count_turn_ends(hub: &crate::hub::Hub, sid: &str) -> usize {
        hub.store
            .events_since(sid, 0, 1000)
            .unwrap()
            .into_iter()
            .filter(|e| matches!(e.body, EventBody::TurnEnd { .. }))
            .count()
    }

    fn usages(hub: &crate::hub::Hub, sid: &str) -> Vec<Usage> {
        hub.store
            .events_since(sid, 0, 1000)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Usage { usage } => Some(usage),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn antigravity_concurrent_prompt_steer_yields_without_premature_turn_end() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = State {
            session_id: Some("agy-1".into()),
            image_ok: true,
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        let p1 = prompt(&mut st, &em, &text_prompt("run sleep"));
        let id1 = p1["id"].as_u64().unwrap();
        assert!(st.prompting);
        // Simulate an active background tool call tracked by prompt 1
        st.agy.open_bg_calls.push_back(("tc-1".into(), "run_command".into()));

        // Send mid-turn follow-up: must issue concurrent `session/prompt` without resetting active turn state
        let p2 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("also add token")).expect("concurrent prompt");
        let id2 = p2["id"].as_u64().unwrap();
        assert_eq!(p2["method"], "session/prompt");
        assert_eq!(st.agy.open_bg_calls.len(), 1, "steer must preserve open_bg_calls");

        // Antigravity yields prompt 1 immediately with partial usage while prompt 2 owns the turn
        let resp1 = json!({
            "jsonrpc": "2.0",
            "id": id1,
            "result": {"stopReason": "end_turn", "usage": {"inputTokens": 100, "outputTokens": 20}}
        });
        handle(&mut st, &spec, &resp1, &em).unwrap();
        assert!(st.prompting, "must stay prompting while prompt 2 is still in flight");
        assert_eq!(count_turn_ends(&hub, "s"), 0, "yielded prompt 1 must not emit TurnEnd");
        assert_eq!(st.agy.open_bg_calls.len(), 1, "yielded prompt 1 must not clear active bg calls");
        let u1 = usages(&hub, "s");
        assert_eq!(u1.len(), 1);
        assert_eq!((u1[0].input_tokens, u1[0].output_tokens), (100, 20));

        // Final prompt 2 settles the turn with its incremental usage and emits a single TurnEnd
        st.agy.open_bg_calls.clear();
        let resp2 = json!({
            "jsonrpc": "2.0",
            "id": id2,
            "result": {"stopReason": "end_turn", "usage": {"inputTokens": 50, "cachedReadTokens": 80, "outputTokens": 30}}
        });
        handle(&mut st, &spec, &resp2, &em).unwrap();
        assert!(!st.prompting);
        assert_eq!(count_turn_ends(&hub, "s"), 1);
        let u2 = usages(&hub, "s");
        assert_eq!(u2.len(), 2);
        assert_eq!((u2[1].input_tokens, u2[1].cache_read_tokens, u2[1].output_tokens), (50, 80, 30));

        // Legacy CLI error on concurrent prompt 2 while prompt 1 runs: falls back to queue & latches unsupported
        let p3 = prompt(&mut st, &em, &text_prompt("turn 2"));
        let id3 = p3["id"].as_u64().unwrap();
        let p4 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("concurrent fail")).unwrap();
        let id4 = p4["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id4,"error":{"code":-32000,"message":"prompt already running"}}), &em).unwrap();
        assert!(st.prompting, "rejected concurrent prompt must keep prompt 3 running");
        assert!(st.steer_unsupported, "must latch unsupported on concurrent rejection");
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "concurrent fail");
        assert_eq!(count_turn_ends(&hub, "s"), 1);
        // Further mid-turn sends queue directly once unsupported is latched
        assert!(enqueue_or_steer(&mut st, &spec, &em, text_prompt("third")).is_none());
        assert_eq!(st.queue.len(), 2);
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id3,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(!st.prompting);
        assert!(st.ready_to_prompt());
        assert_eq!(count_turn_ends(&hub, "s"), 1, "must hold TurnEnd while fallback steers wait in st.queue");
    }

    #[test]
    fn qoder_prompt_queueing_capability_gates_concurrent_steer() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Qoder;
        spec.program = "qodercli".into();

        // Without `_meta.qoder.promptQueueing: true`, mid-turn send queues locally
        let mut st_old = State { session_id: Some("q-old".into()), ..Default::default() };
        let init_old = st_old.req(Pending::Init, "initialize", json!({}));
        handle(&mut st_old, &spec, &json!({"jsonrpc":"2.0","id":init_old["id"],"result":{"agentCapabilities":{}}}), &em).unwrap();
        assert!(!st_old.qoder.prompt_queueing);
        let _ = prompt(&mut st_old, &em, &text_prompt("step 1"));
        assert!(enqueue_or_steer(&mut st_old, &spec, &em, text_prompt("follow up")).is_none());
        assert_eq!(st_old.queue.len(), 1);

        // With `_meta.qoder.promptQueueing: true`, mid-turn send issues concurrent `session/prompt`
        let mut st = State { session_id: Some("q-new".into()), ..Default::default() };
        let init_new = st.req(Pending::Init, "initialize", json!({}));
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","id":init_new["id"],"result":{"agentCapabilities":{"_meta":{"qoder":{"promptQueueing":true}}}}}),
            &em,
        )
        .unwrap();
        assert!(st.qoder.prompt_queueing);
        let p1 = prompt(&mut st, &em, &text_prompt("step 1"));
        let id1 = p1["id"].as_u64().unwrap();
        let p2 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("step 2")).expect("qoder concurrent prompt");
        let id2 = p2["id"].as_u64().unwrap();
        assert_eq!(p2["method"], "session/prompt");

        // Resolving prompt 1 while prompt 2 is still in flight must NOT emit TurnEnd immediately (arms orphan_grace)
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id1,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(st.prompting);
        assert!(st.qoder.orphan_grace.is_some());
        assert_eq!(count_turn_ends(&hub, "s"), 0);

        // Qoder >= 1.1.101 resolves prompt 2 right after prompt 1 -> clears orphan_grace and finishes the turn
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id2,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(!st.prompting);
        assert!(st.qoder.orphan_grace.is_none());
        assert_eq!(count_turn_ends(&hub, "s"), 1);

        // Qoder <= 1.1.80 absorbs prompt 2 into prompt 1 without ever resolving id2 -> orphan_grace settles cleanly
        let p3 = prompt(&mut st, &em, &text_prompt("step 3"));
        let id3 = p3["id"].as_u64().unwrap();
        let p4 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("step 4 absorbed")).unwrap();
        let id4 = p4["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id3,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(st.prompting);
        assert!(!qoder_orphan_settle(&mut st, &em), "must wait out grace window");
        // Backdate grace window past QODER_ORPHAN_PROMPT_GRACE_MS -> settles cleanly & retires id4
        st.qoder.orphan_grace.as_mut().unwrap().since -= qoder::QODER_ORPHAN_PROMPT_GRACE_MS + 100;
        assert!(qoder_orphan_settle(&mut st, &em));
        assert!(!st.prompting);
        assert!(st.ready_to_prompt());
        assert!(st.qoder.orphaned_prompts.contains(&id4));
        assert_eq!(count_turn_ends(&hub, "s"), 2);

        // If `runPump` streams new updates during orphan_grace, grace is cancelled and waits for id6 normally
        let p5 = prompt(&mut st, &em, &text_prompt("step 5"));
        let id5 = p5["id"].as_u64().unwrap();
        let p6 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("step 6 next turn")).unwrap();
        let id6 = p6["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id5,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(st.qoder.orphan_grace.is_some());
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"q-new","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"running next turn"}}}}),
            &em,
        )
        .unwrap();
        assert!(st.qoder.orphan_grace.is_none(), "active follow-up stream must cancel orphan_grace");
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id6,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(!st.prompting);
        assert_eq!(count_turn_ends(&hub, "s"), 3);
    }

    #[test]
    fn codebuddy_session_steer_accepts_images_falls_back_on_idle_and_downgrades_on_32601() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Codebuddy;
        spec.program = "codebuddy".into();
        let mut st = State {
            session_id: Some("cb-1".into()),
            image_ok: true,
            ..Default::default()
        };

        let p1 = prompt(&mut st, &em, &text_prompt("initial"));
        let id1 = p1["id"].as_u64().unwrap();
        let steer_req = enqueue_or_steer(
            &mut st,
            &spec,
            &em,
            Prompt {
                text: "use dark theme".into(),
                images: vec![crate::adapters::PromptImage {
                    mime_type: "image/png".into(),
                    path: PathBuf::from("/tmp/a.png"),
                    data: "AAAA".into(),
                }],
            },
        )
        .expect("codebuddy session/steer");
        let sid_rpc = steer_req["id"].as_u64().unwrap();
        assert_eq!(steer_req["method"], "session/steer");
        assert_eq!(steer_req["params"]["sessionId"], "cb-1");
        let blocks = steer_req["params"]["contentBlocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[1]["text"], "use dark theme");

        // Accepted mid-turn
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":sid_rpc,"result":{"steered":true,"ownerRequestId":"r1"}}), &em).unwrap();
        assert!(st.steers.is_empty());
        assert!(st.queue.is_empty());

        // Race: second steer sent right as prompt 1 returns `end_turn` before steer replies `{steered: false, reason: "idle"}`
        let steer_race = enqueue_or_steer(&mut st, &spec, &em, text_prompt("late follow-up")).unwrap();
        let race_id = steer_race["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id1,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(!st.prompting);
        assert_eq!(count_turn_ends(&hub, "s"), 0, "TurnEnd must wait for in-flight session/steer");
        assert!(!st.ready_to_prompt(), "must not start another prompt while steer RPC is in flight");

        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":race_id,"result":{"steered":false,"reason":"idle"}}), &em).unwrap();
        assert_eq!(count_turn_ends(&hub, "s"), 0, "seamless fallback must not emit premature TurnEnd");
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "late follow-up");
        assert!(st.ready_to_prompt());

        // Older CodeBuddy without `session/steer` (-32601): fall back to queue and latch unsupported
        let next2 = st.pop_queued().unwrap();
        let p2 = prompt(&mut st, &em, &next2);
        let id2 = p2["id"].as_u64().unwrap();
        let steer_old = enqueue_or_steer(&mut st, &spec, &em, text_prompt("old cli")).unwrap();
        let old_id = steer_old["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":old_id,"error":{"code":-32601,"message":"Method not found"}}), &em).unwrap();
        assert!(st.steer_unsupported);
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "old cli");
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id2,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert_eq!(count_turn_ends(&hub, "s"), 0, "must hold TurnEnd while fallback steer waits in st.queue");
        assert!(st.ready_to_prompt());
        let next3 = st.pop_queued().unwrap();
        let p3 = prompt(&mut st, &em, &next3);
        let id3 = p3["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id3,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert_eq!(count_turn_ends(&hub, "s"), 1);
    }

    #[test]
    fn kiro_steer_v2_v3_injection_and_turn_end_recovery() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Kiro;
        spec.program = "kiro-cli".into();
        let mut st = State {
            session_id: Some("k-1".into()),
            image_ok: true,
            ..Default::default()
        };

        // --- 1. Kiro v2 happy path: queued + injected mid-turn ---
        let p1 = prompt(&mut st, &em, &text_prompt("run build"));
        let id1 = p1["id"].as_u64().unwrap();
        // Images must NOT steer on Kiro
        let img_prompt = Prompt {
            text: "check screenshot".into(),
            images: vec![crate::adapters::PromptImage {
                mime_type: "image/png".into(),
                path: PathBuf::from("/tmp/x.png"),
                data: "AAAA".into(),
            }],
        };
        assert!(enqueue_or_steer(&mut st, &spec, &em, img_prompt).is_none());
        assert_eq!(st.queue.len(), 1);
        st.clear_queue();

        let s1 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("use release flag")).expect("kiro _session/steer");
        let s1_id = s1["id"].as_u64().unwrap();
        assert_eq!(s1["method"], "_session/steer");
        assert_eq!(s1["params"], json!({"sessionId": "k-1", "message": "use release flag"}));
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s1_id,"result":{"queued":true}}), &em).unwrap();
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","method":"_kiro.dev/session/update","params":{"sessionId":"k-1","update":{"sessionUpdate":"AgentExecutionUserMessageQueued","messageId":"steer-1","content":"use release flag"}}}),
            &em,
        )
        .unwrap();
        assert_eq!(st.kiro.steers.len(), 1);
        assert_eq!(st.kiro.steers[0].message_id.as_deref(), Some("steer-1"));
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","method":"_kiro.dev/session/update","params":{"sessionId":"k-1","update":{"sessionUpdate":"AgentExecutionSteeringInjected","messageId":"steer-1","content":"use release flag"}}}),
            &em,
        )
        .unwrap();
        assert!(st.kiro.steers.is_empty(), "injected steer must be cleared");
        let out_end = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id1,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(out_end.is_empty(), "no _session/steer/clear needed when already injected");
        assert_eq!(count_turn_ends(&hub, "s"), 1);

        // --- 2. Kiro v3 happy path: session_info_update _meta.kiro.kind == steering_injected ---
        let p2 = prompt(&mut st, &em, &text_prompt("turn 2"));
        let id2 = p2["id"].as_u64().unwrap();
        let s2 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("v3 steer")).unwrap();
        let s2_id = s2["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s2_id,"result":{"queued":true,"messageId":"steer-v3"}}), &em).unwrap();
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"k-1","update":{"sessionUpdate":"session_info_update","_meta":{"kiro":{"kind":"steering_injected","messageId":"steer-v3","content":"v3 steer"}}}}}),
            &em,
        )
        .unwrap();
        assert!(st.kiro.steers.is_empty());
        let out_end2 = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id2,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(out_end2.is_empty());
        assert_eq!(count_turn_ends(&hub, "s"), 2);

        // --- 3. Race: turn ends without injecting acked steer -> clear buffer & recover into queue ---
        let p3 = prompt(&mut st, &em, &text_prompt("turn 3"));
        let id3 = p3["id"].as_u64().unwrap();
        let s3 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("missed window")).unwrap();
        let s3_id = s3["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s3_id,"result":{"queued":true}}), &em).unwrap();
        let out_rec = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id3,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert_eq!(out_rec.len(), 1);
        assert_eq!(out_rec[0]["method"], "_session/steer/clear");
        let clear_id = out_rec[0]["id"].as_u64().unwrap();
        assert!(st.kiro.clearing_steer);
        assert!(!st.ready_to_prompt(), "must wait for _session/steer/clear before resending prompt");
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "missed window");
        assert_eq!(count_turn_ends(&hub, "s"), 2, "must withhold TurnEnd across steer recovery");
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":clear_id,"result":{"cleared":true}}), &em).unwrap();
        assert!(!st.kiro.clearing_steer);
        assert!(st.ready_to_prompt());

        // --- 4. Race: turn ends while `_session/steer` RPC is still in flight -> defer then clear & recover ---
        let next4 = st.pop_queued().unwrap();
        let p4 = prompt(&mut st, &em, &next4);
        let id4 = p4["id"].as_u64().unwrap();
        let s4 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("in flight race")).unwrap();
        let s4_id = s4["id"].as_u64().unwrap();
        let out_defer = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id4,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(out_defer.is_empty());
        assert_eq!(count_turn_ends(&hub, "s"), 2);
        assert!(!st.ready_to_prompt());
        let out_after_ack = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s4_id,"result":{"queued":true}}), &em).unwrap();
        assert_eq!(out_after_ack.len(), 1);
        assert_eq!(out_after_ack[0]["method"], "_session/steer/clear");
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "in flight race");
    }

    #[test]
    fn acp_steer_defers_while_permission_open_and_cursor_always_queues() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let spec_agy = agy_test_spec();
        let mut st = State {
            session_id: Some("agy-perm".into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let _ = prompt(&mut st, &em, &text_prompt("do work"));
        // Simulate an open permission request racing with Send
        st.perms.insert("perm-1".into(), json!(99));
        assert!(enqueue_or_steer(&mut st, &spec_agy, &em, text_prompt("after approval")).is_none());
        assert_eq!(st.deferred_steers.len(), 1);
        assert!(st.queue.is_empty());
        // Still blocked while permission is open
        assert!(drain_deferred_steers(&mut st, &spec_agy, &em).is_empty());
        // Once permission resolves, deferred steer dispatches immediately
        st.perms.clear();
        let sent = drain_deferred_steers(&mut st, &spec_agy, &em);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["method"], "session/prompt");
        assert!(st.deferred_steers.is_empty());

        // Cursor never steers mid-turn
        let spec_cur = cursor_spec("");
        let mut st_cur = State {
            session_id: Some("cur-1".into()),
            cursor: CursorState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let _ = prompt(&mut st_cur, &em, &text_prompt("cursor turn"));
        assert!(enqueue_or_steer(&mut st_cur, &spec_cur, &em, text_prompt("cursor next")).is_none());
        assert_eq!(st_cur.queue.len(), 1);
        assert_eq!(st_cur.queue[0].text, "cursor next");
    }

    #[test]
    fn kiro_steer_injected_before_rpc_reply_and_error_never_deadlocks() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Kiro;
        spec.program = "kiro-cli".into();
        let mut st = State {
            session_id: Some("k-race".into()),
            ..Default::default()
        };

        // Case 1 (ri-0 result path): S1 acked, S2 unacked, turn ends -> S2 injected before S2 RPC replies ->
        // S2 RPC reply must still recover remaining acked S1 via `_session/steer/clear` (never deadlock).
        let p1 = prompt(&mut st, &em, &text_prompt("turn 1"));
        let id1 = p1["id"].as_u64().unwrap();
        let s1 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("s1")).unwrap();
        let s1_id = s1["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s1_id,"result":{"queued":true,"messageId":"m1"}}), &em).unwrap();

        let s2 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("s2")).unwrap();
        let s2_id = s2["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id1,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(!st.prompting);
        assert_eq!(count_turn_ends(&hub, "s"), 0);
        // S2 gets injected notice BEFORE its Pending::Steer RPC returns
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"k-race","update":{"sessionUpdate":"session_info_update","_meta":{"kiro":{"kind":"steering_injected","messageId":"m2","content":"s2"}}}}}),
            &em,
        )
        .unwrap();
        assert_eq!(st.kiro.steers.len(), 1);
        assert_eq!(st.kiro.steers[0].message_id.as_deref(), Some("m1"));
        // S2 RPC reply arrives now (no longer in st.kiro.steers) -> must trigger `_session/steer/clear` for S1
        let out = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s2_id,"result":{"queued":true,"messageId":"m2"}}), &em).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["method"], "_session/steer/clear");
        let clear_id = out[0]["id"].as_u64().unwrap();
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "s1");
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":clear_id,"result":{"cleared":true}}), &em).unwrap();
        assert!(st.ready_to_prompt());

        // Case 2 (ri-0 error path): S3 removed by injection before its Pending::Steer RPC errors -> must emit TurnEnd
        let next = st.pop_queued().unwrap();
        let p2 = prompt(&mut st, &em, &next);
        let id2 = p2["id"].as_u64().unwrap();
        let s3 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("s3")).unwrap();
        let s3_id = s3["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id2,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","method":"_kiro.dev/session/update","params":{"sessionId":"k-race","update":{"sessionUpdate":"AgentExecutionSteeringInjected","messageId":"m3","content":"s3"}}}),
            &em,
        )
        .unwrap();
        assert!(st.kiro.steers.is_empty());
        assert_eq!(count_turn_ends(&hub, "s"), 0);
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s3_id,"error":{"code":-32000,"message":"late error"}}), &em).unwrap();
        assert_eq!(count_turn_ends(&hub, "s"), 1, "deferred TurnEnd must settle on late error after injection");
        assert!(st.ready_to_prompt());
    }

    #[test]
    fn kiro_discard_steers_clears_inflight_unacked_steer_on_abort_and_error() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Kiro;
        spec.program = "kiro-cli".into();
        let mut st = State {
            session_id: Some("k-disc".into()),
            ..Default::default()
        };

        // Unacked steer in flight when turn cancels -> MUST still send `_session/steer/clear` (Pending::SteerClear)
        let p1 = prompt(&mut st, &em, &text_prompt("turn 1"));
        let id1 = p1["id"].as_u64().unwrap();
        let s1 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("cancel me")).unwrap();
        let s1_id = s1["id"].as_u64().unwrap();
        assert!(!st.kiro.steers[0].acked);
        let out = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id1,"result":{"stopReason":"cancelled"}}), &em).unwrap();
        assert_eq!(out.len(), 1, "must clear Kiro buffer even for unacked in-flight steer");
        assert_eq!(out[0]["method"], "_session/steer/clear");
        let clear_id = out[0]["id"].as_u64().unwrap();
        assert!(st.kiro.clearing_steer);
        assert!(!st.ready_to_prompt(), "must gate next prompt until SteerClear and cancelled steer settle");
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s1_id,"result":{"queued":true}}), &em).unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":clear_id,"result":{"cleared":true}}), &em).unwrap();
        assert!(!st.kiro.clearing_steer);
        assert!(st.ready_to_prompt());

        // Same when Prompt returns RPC error while an unacked steer is in flight
        let p2 = prompt(&mut st, &em, &text_prompt("turn 2"));
        let id2 = p2["id"].as_u64().unwrap();
        let s2 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("err steer")).unwrap();
        let s2_id = s2["id"].as_u64().unwrap();
        let out_err = handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id2,"error":{"code":-32000,"message":"boom"}}), &em).unwrap();
        assert_eq!(out_err.len(), 1);
        assert_eq!(out_err[0]["method"], "_session/steer/clear");
        let clear_id2 = out_err[0]["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s2_id,"error":{"code":-32000,"message":"aborted"}}), &em).unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":clear_id2,"error":{"code":-32601,"message":"not found"}}), &em).unwrap();
        assert!(st.ready_to_prompt());
    }

    #[test]
    fn antigravity_earlier_concurrent_prompt_error_keeps_steer_enabled_without_requeue() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = State {
            session_id: Some("agy-multi".into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        let p1 = prompt(&mut st, &em, &text_prompt("p1"));
        let id1 = p1["id"].as_u64().unwrap();
        let p2 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("p2")).unwrap();
        let id2 = p2["id"].as_u64().unwrap();
        // P1 yields cleanly to P2
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id1,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        // Send P3 concurrently while P2 owns the turn
        let p3 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("p3")).unwrap();
        let id3 = p3["id"].as_u64().unwrap();
        // Now earlier P2 errors while newer P3 is still in flight -> must NOT latch steer_unsupported or requeue P2
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id2,"error":{"code":-32000,"message":"p2 failed"}}), &em).unwrap();
        assert!(!st.steer_unsupported, "earlier prompt error must not latch steer_unsupported");
        assert!(st.queue.is_empty(), "already-active p2 must not be requeued");
        assert!(st.prompting);
        assert!(hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(&e.body, EventBody::Error { message, .. } if message.contains("p2 failed"))));
        // P3 completes the turn normally
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id3,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(!st.prompting);
        assert_eq!(count_turn_ends(&hub, "s"), 1);
    }

    #[test]
    fn kiro_steer_injected_respects_mismatched_ids_and_handles_unlabelled_batches() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Kiro;
        spec.program = "kiro-cli".into();
        let mut st = State {
            session_id: Some("k-ids".into()),
            ..Default::default()
        };
        let _ = prompt(&mut st, &em, &text_prompt("turn"));

        // 1. Duplicate/stale id "m1" must NOT delete entry tagged with "m2"
        let s2 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("keep m2")).unwrap();
        let s2_id = s2["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s2_id,"result":{"queued":true,"messageId":"m2"}}), &em).unwrap();
        kiro_steer_injected(&mut st, &em, &["m1"], Some("stale"));
        assert_eq!(st.kiro.steers.len(), 1, "mismatched id must not drop labelled steer");
        assert_eq!(st.kiro.steers[0].message_id.as_deref(), Some("m2"));

        // 2. Mixed batch ["m2", "m3"] where m2 is labelled and m3 is unlabelled -> removes BOTH
        let _ = enqueue_or_steer(&mut st, &spec, &em, text_prompt("unlabelled m3")).unwrap();
        assert_eq!(st.kiro.steers.len(), 2);
        kiro_steer_injected(&mut st, &em, &["m2", "m3"], None);
        assert!(st.kiro.steers.is_empty(), "mixed labelled + unlabelled batch must remove both");

        // 3. Fully unlabelled batch ["m4", "m5", "m4"] (with duplicate id) -> removes both unlabelled entries
        let _ = enqueue_or_steer(&mut st, &spec, &em, text_prompt("u1")).unwrap();
        let _ = enqueue_or_steer(&mut st, &spec, &em, text_prompt("u2")).unwrap();
        let _ = enqueue_or_steer(&mut st, &spec, &em, text_prompt("u3")).unwrap();
        kiro_steer_injected(&mut st, &em, &["m4", "m5", "m4"], None);
        assert_eq!(st.kiro.steers.len(), 1, "deduped batch of 2 ids must remove exactly 2 unlabelled steers");
        assert_eq!(st.kiro.steers[0].prompt.text, "u3");
    }

    #[test]
    fn steer_fallback_preserves_fifo_order_and_clears_deferred_turn_end() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Codebuddy;
        spec.program = "codebuddy".into();
        let mut st = State {
            session_id: Some("cb-fifo".into()),
            ..Default::default()
        };

        // 1. CodeBuddy ri-4: S1 in flight at turn end -> S2 arrives into st.queue -> S1 replies {steered: true} ->
        // deferred_turn_end MUST be cleared so it cannot leak into later turns or Interrupt.
        let p1 = prompt(&mut st, &em, &text_prompt("p1"));
        let id1 = p1["id"].as_u64().unwrap();
        let s1 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("s1")).unwrap();
        let s1_id = s1["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id1,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(st.deferred_turn_end.is_some());
        assert!(enqueue_or_steer(&mut st, &spec, &em, text_prompt("s2")).is_none());
        assert_eq!(st.queue.len(), 1);
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s1_id,"result":{"steered":true}}), &em).unwrap();
        assert!(st.deferred_turn_end.is_none(), "deferred_turn_end must clear when non-empty queue continues");
        assert_eq!(count_turn_ends(&hub, "s"), 0);

        // 2. CodeBuddy ri-5: S3 in flight at turn end -> S4 arrives into st.queue -> S3 falls back ({steered: false}) ->
        // st.queue MUST preserve FIFO order [S3, S4].
        let next = st.pop_queued().unwrap();
        let p2 = prompt(&mut st, &em, &next);
        let id2 = p2["id"].as_u64().unwrap();
        let s3 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("s3-earlier")).unwrap();
        let s3_id = s3["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id2,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(enqueue_or_steer(&mut st, &spec, &em, text_prompt("s4-later")).is_none());
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":s3_id,"result":{"steered":false,"reason":"idle"}}), &em).unwrap();
        let texts: Vec<&str> = st.queue.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts, vec!["s3-earlier", "s4-later"], "fallback steer must stay ahead of later queued message");

        // 3. deferred_steers ri-5: S5 deferred during permission -> /slash S6 queued -> turn ends -> [S5, S6]
        st.clear_queue();
        let p3 = prompt(&mut st, &em, &text_prompt("p3"));
        let id3 = p3["id"].as_u64().unwrap();
        st.perms.insert("perm-1".into(), json!(1));
        assert!(enqueue_or_steer(&mut st, &spec, &em, text_prompt("s5-deferred")).is_none());
        assert!(enqueue_or_steer(&mut st, &spec, &em, text_prompt("/compact")).is_none());
        st.perms.clear();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id3,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        let texts2: Vec<&str> = st.queue.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(texts2, vec!["s5-deferred", "/compact"]);
    }

    #[test]
    fn antigravity_reopened_watch_holds_turn_end_while_queue_non_empty() {
        let root = std::env::temp_dir().join(format!("yi-agy-qhold-{}", uuid::Uuid::new_v4()));
        let parent_id = "p-watch-qhold";
        let (hub, em, _rx) = crate::hub::test_emitter();
        let bg1 = "Created At: x\nTool is running as a background task with task id: p-watch-qhold/task-1\nTask Description: build\nTask logs are available at: file:///tmp/t1.log";
        let steps = vec![
            json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"go"}),
            json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 5","toolSummary":"Step 1"}}]}),
            json!({"step_index":2,"type":"GENERIC","status":"RUNNING","content":bg1}),
            json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Running step 1."}),
            json!({"step_index":4,"type":"SYSTEM_MESSAGE","status":"DONE","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=x sender=p-watch-qhold/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task id \"p-watch-qhold/task-1\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nok-1\nLog: file:///tmp/t1.log\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":5,"type":"PLANNER_RESPONSE","status":"DONE","content":"Wakeup reply finished."}),
        ];
        write_agy_steps(&root, parent_id, &steps);

        let mut st = State {
            session_id: Some(parent_id.into()),
            agy: AgyState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let mut watch = AgyWatch::new(parent_id.into(), root.clone(), 0, 4, Some("end_turn".into()), HashMap::new(), HashMap::new(), true);
        watch.detached = true;
        watch.add_bg_task(AgyBgTask {
            id: "p-watch-qhold/task-1".into(),
            kind: "local_bash".into(),
            description: "Step 1".into(),
            started_at: 1,
            output_file: None,
            tc_id: Some("tc-1".into()),
            is_daemon: false,
            timer_cond: None,
            done: false,
            stopped: false,
            announced: false,
            result: None,
            reported_at_step: None,
        });
        st.agy.watch = Some(watch);
        // Simulate a user message arriving during the reopened wakeup (held in st.queue)
        assert!(enqueue_or_steer(&mut st, &agy_test_spec(), &em, text_prompt("follow-up during wake")).is_none());
        assert_eq!(st.queue.len(), 1);

        // First poll reopens the watch and emits the wakeup reply (waits one stability poll);
        // second poll settles `AgyStep::Done` and must withhold TurnEnd while st.queue is non-empty.
        assert!(poll_agy_watch(&mut st, &agy_test_spec(), &em).is_none());
        assert!(st.agy.watch.as_ref().is_some_and(|w| w.reopened));
        assert!(!st.ready_to_prompt());
        let resume_req = poll_agy_watch(&mut st, &agy_test_spec(), &em);
        assert!(st.agy.watch.is_none());
        assert_eq!(count_turn_ends(&hub, "s"), 0, "must hold TurnEnd when st.queue is waiting to continue");
        if let Some(req) = resume_req {
            let rid = req["id"].as_u64().unwrap();
            handle(&mut st, &agy_test_spec(), &json!({"jsonrpc":"2.0","id":rid,"result":{}}), &em).unwrap();
        }
        assert!(st.ready_to_prompt());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn qoder_orphan_grace_handles_stale_tools_interrupt_queue_and_prompt_error() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = cursor_spec("");
        spec.tool = ToolKind::Qoder;
        spec.program = "qodercli".into();
        let mut st = State {
            session_id: Some("q-edge".into()),
            ..Default::default()
        };
        let init = st.req(Pending::Init, "initialize", json!({}));
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","id":init["id"],"result":{"agentCapabilities":{"_meta":{"qoder":{"promptQueueing":true}}}}}),
            &em,
        )
        .unwrap();

        // 1. ri1-0: A stale unclosed tool call from an earlier turn must NOT block `qoder_orphan_settle`
        st.tools.insert(
            "stale-tc".into(),
            ToolState {
                name: "Bash".into(),
                kind: "execute".into(),
                title: "stale".into(),
                input: json!({}),
                diffs: vec![],
                done: false,
                detached_watch: false,
            },
        );
        let p1 = prompt(&mut st, &em, &text_prompt("p1"));
        let id1 = p1["id"].as_u64().unwrap();
        let p2 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("p2")).unwrap();
        let id2 = p2["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id1,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(st.qoder.orphan_grace.is_some());

        // 2. ri1-2 part 1: Sending P3 during `orphan_grace` must queue cleanly instead of mixing with orphaned id2
        assert!(enqueue_or_steer(&mut st, &spec, &em, text_prompt("p3 during grace")).is_none());
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "p3 during grace");
        assert!(st.qoder.orphan_grace.is_some(), "queued P3 must not clear orphan_grace");

        // Grace elapses despite stale unclosed tool -> retires id2, holds TurnEnd because P3 waits in st.queue
        st.qoder.orphan_grace.as_mut().unwrap().since -= qoder::QODER_ORPHAN_PROMPT_GRACE_MS + 100;
        assert!(qoder_orphan_settle(&mut st, &em), "stale tool must not block qoder_orphan_settle");
        assert!(!st.prompting);
        assert!(st.ready_to_prompt());
        assert!(st.qoder.orphaned_prompts.contains(&id2));
        assert_eq!(count_turn_ends(&hub, "s"), 0, "must hold TurnEnd while P3 is queued");

        // 3. ri1-1: Interrupt during `orphan_grace` retires orphaned prompt id, clears queue, and emits TurnEnd(cancelled)
        let next = st.pop_queued().unwrap();
        let p3 = prompt(&mut st, &em, &next);
        let id3 = p3["id"].as_u64().unwrap();
        let p4 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("p4")).unwrap();
        let id4 = p4["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id3,"result":{"stopReason":"end_turn"}}), &em).unwrap();
        assert!(enqueue_or_steer(&mut st, &spec, &em, text_prompt("queued before cancel")).is_none());
        assert!(qoder_interrupt_orphan_grace(&mut st, &em));
        assert!(!st.prompting);
        assert!(st.queue.is_empty());
        assert!(st.qoder.orphaned_prompts.contains(&id4));
        assert!(st.ready_to_prompt());
        assert_eq!(count_turn_ends(&hub, "s"), 1);

        // 4. ri1-2 part 2: Earlier P5 returns JSON-RPC error while absorbed id6 is in `st.pending` ->
        // must arm `orphan_grace(Some("error"))` and settle cleanly instead of hanging forever.
        let p5 = prompt(&mut st, &em, &text_prompt("p5"));
        let id5 = p5["id"].as_u64().unwrap();
        let p6 = enqueue_or_steer(&mut st, &spec, &em, text_prompt("p6")).unwrap();
        let id6 = p6["id"].as_u64().unwrap();
        handle(&mut st, &spec, &json!({"jsonrpc":"2.0","id":id5,"error":{"code":-32000,"message":"p5 failed"}}), &em).unwrap();
        assert!(st.prompting);
        assert_eq!(
            st.qoder.orphan_grace.as_ref().and_then(|g| g.stop_reason.as_deref()),
            Some("error")
        );
        st.qoder.orphan_grace.as_mut().unwrap().since -= qoder::QODER_ORPHAN_PROMPT_GRACE_MS + 100;
        assert!(qoder_orphan_settle(&mut st, &em));
        assert!(!st.prompting);
        assert!(st.qoder.orphaned_prompts.contains(&id6));
        assert!(st.ready_to_prompt());
        assert_eq!(count_turn_ends(&hub, "s"), 2);
    }

    #[test]
    fn stop_agy_subagent_records_stopped_meta_and_drops_internal_results() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State::default();
        let mut tracker = AgySubagentTracker {
            desc: "Codebase Researcher".into(),
            started_at: 1000,
            tool_uses: 3,
            total_tokens: 1500,
            ..Default::default()
        };
        tracker.lane.push_open("agy-sub:sub1:0:0".into(), "read_file".into(), json!({"Path": "a.rs"}));
        st.agy.prompt_sub_order.push("sub1".into());
        st.agy.prompt_subs.insert("sub1".into(), tracker);
        st.agy.pending_calls.insert(
            "parent_call_1".into(),
            AgyPendingCall {
                seq: 1,
                name: "invoke_subagent".into(),
                target_subagent: Some("sub1".into()),
                desc: "Codebase Researcher".into(),
                input: json!({"Role": "Codebase Researcher"}),
            },
        );

        let cancel = stop_agy_subagent(&mut st, &em, "sub1");
        assert!(cancel.is_some());

        // Main timeline must NOT receive orphaned `agy-sub:` ToolResult, only parent call result + bgTask.stopped
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id.starts_with("agy-sub:"))));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, is_error: true, .. } if id == "parent_call_1")));
        assert!(evs.iter().any(|e| matches!(
            &e.body,
            EventBody::System { detail: Some(d), .. }
                if d.key == "bgTask.stopped" && d.params.get("taskId") == Some(&json!("sub1"))
        )));

        // Hub metadata must record status="stopped" & description (never defaulting to "completed")
        let resp = hub.task_events("s", "sub1", None).unwrap();
        assert_eq!(resp.status, "stopped");
        assert_eq!(resp.description, "Codebase Researcher");
        assert_eq!(resp.tool_uses, Some(3));
        assert_eq!(resp.total_tokens, Some(1500));
    }

    #[test]
    fn opencode_v2_config_options_models_modes_and_usage() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = StartSpec {
            agent: Some(AgentId::builtin("opencode")),
            tool: ToolKind::Opencode,
            mode: SessionMode::Structured,
            cwd: PathBuf::from("/tmp/repo"),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: Some("opencode/deepseek-v4.1-flash-free".into()),
            effort: None,
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: PathBuf::from("opencode"),
            extra_args: vec![],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_prompt: None,
            system_notice: false,
            memory_prompt: None,
            memory_notice: false,
            client_mcp_instructions: None,
            client_mcp_notice: false,
            cols: 80,
            rows: 24,
            tmux: None,
            session_id: None,
            env: Default::default(),
            env_unset: vec![],
            account_id: None,
            data_dir: None,
            auth_method: None,
            account_handoff: None,
            fork_session: false,
            fork_fallback_handoff: None,
            acp_agent_id: None,
            acp_agent_name: None,
            acp_login_hint: None,
            acp_pass_mcp: true,
            acp_bypass_args: vec![],
            acp_bypass_env: Default::default(),
            display_name: "OpenCode".into(),
            sample_process_tree: false,
        };
        let mut st = State {
            tool: Some(ToolKind::Opencode),
            perm: "default".into(),
            opencode: opencode::OpencodeState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let init_req = st.req(Pending::Init, "initialize", json!({}));
        let init_id = init_req["id"].as_u64().unwrap();
        let outs = handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": init_id,
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": true,
                        "mcpCapabilities": {"http": true, "sse": false},
                        "promptCapabilities": {"embeddedContext": true, "image": true},
                        "sessionCapabilities": {"delete": {}, "list": {}, "resume": {}}
                    },
                    "authMethods": [{"id": "opencode-login", "name": "Login with opencode"}]
                }
            }),
            &em,
        )
        .unwrap();
        assert!(st.image_ok);
        assert!(st.can_resume);
        assert!(st.auth_method.is_none(), "OpenCode must not auto-invoke authenticate");
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0]["method"], "session/new");
        let sess_id = outs[0]["id"].as_u64().unwrap();

        // Real OpenCode v2.5.1 session/new response using configOptions
        let outs = handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": sess_id,
                "result": {
                    "sessionId": "ses_d9c0b55adffe6P8nuL3CuQvEk1",
                    "configOptions": [
                        {
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": "opencode/big-pickle",
                            "options": [
                                {"value": "opencode/big-pickle", "name": "OpenCode / Big Pickle"},
                                {"value": "opencode/deepseek-v4.1-flash-free", "name": "OpenCode / DeepSeek V4.1 Flash Free"}
                            ]
                        },
                        {
                            "id": "mode",
                            "name": "Session Mode",
                            "category": "mode",
                            "type": "select",
                            "currentValue": "build",
                            "options": [
                                {"value": "build", "name": "Build"},
                                {"value": "plan", "name": "Plan"}
                            ]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();
        assert!(st.opencode.config_model);
        assert_eq!(st.plan_mode.as_deref(), Some("plan"));
        assert_eq!(st.base_mode.as_deref(), Some("build"));
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0]["method"], "session/set_config_option");
        assert_eq!(outs[0]["params"]["configId"], "model");
        assert_eq!(outs[0]["params"]["value"], "opencode/deepseek-v4.1-flash-free");

        // Shell tool non-zero exit appends `exit code: N`
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call_1",
                "name": "shell",
                "title": "false",
                "kind": "execute",
                "status": "pending",
                "rawInput": {"command": "false"}
            }),
        );
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call_1",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "err"}}],
                "rawOutput": {"metadata": {"status": "completed", "exit": 2}}
            }),
        );

        // Usage update (USD) + prompt completion usage
        let p_req = prompt(&mut st, &em, &text_prompt("hi"));
        let p_id = p_req["id"].as_u64().unwrap();
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "usage_update",
                "used": 5113,
                "size": 200000,
                "cost": {"amount": 0.0125, "currency": "USD"}
            }),
        );
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": p_id,
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 4018, "outputTokens": 45, "totalTokens": 10207, "cachedReadTokens": 6144}
                }
            }),
            &em,
        )
        .unwrap();

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(
            &e.body,
            EventBody::ToolResult { id, output, is_error: true } if id == "call_1" && output.contains("exit code: 2")
        )));
        assert!(evs.iter().any(|e| matches!(
            &e.body,
            EventBody::Usage { usage }
                if usage.input_tokens == 4018
                    && usage.output_tokens == 45
                    && usage.cache_read_tokens == 6144
                    && (usage.cost_usd - 0.0125).abs() < 1e-6
        )));
        assert_eq!(
            gateway_tool("yi_console_yi_call", Some("other"), "", &json!({})).as_deref(),
            Some("mcp__yi_console__yi_call")
        );
    }

    #[test]
    fn opencode_resume_seeds_cost_watermark_from_db_and_loading_updates() {
        let dir = std::env::temp_dir().join(format!("yi-oc-cost-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let con = rusqlite::Connection::open(&db).unwrap();
        con.execute_batch(
            r#"
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, cost REAL NOT NULL);
            INSERT INTO session_v2 VALUES ('ses_resumed', 0.05);
            "#,
        )
        .unwrap();
        drop(con);

        let (_hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State {
            tool: Some(ToolKind::Opencode),
            session_id: Some("ses_resumed".into()),
            loading: true,
            opencode: opencode::OpencodeState { enabled: true, ..Default::default() },
            ..Default::default()
        };

        // Replayed usage_update during loading advances watermark without adding to turn_cost_usd
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "usage_update",
                "used": 1000,
                "size": 200000,
                "cost": {"amount": 0.04, "currency": "USD"}
            }),
        );
        assert!((st.opencode.seen_cost_usd - 0.04).abs() < 1e-6);
        assert!((st.opencode.turn_cost_usd - 0.0).abs() < 1e-6);

        // Resuming seeds from opencode.db (`0.05` > `0.04`)
        st.loading = false;
        seed_opencode_usage_from_db(&mut st, &db);
        assert!((st.opencode.seen_cost_usd - 0.05).abs() < 1e-6);
        assert!((st.opencode.turn_cost_usd - 0.0).abs() < 1e-6);

        // Next turn reports cumulative `0.065`: only incremental `0.015` should be charged
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "usage_update",
                "used": 2000,
                "size": 200000,
                "cost": {"amount": 0.065, "currency": "USD"}
            }),
        );
        let u = take_opencode_prompt_usage(&mut st, &json!({})).unwrap();
        assert!((u.cost_usd - 0.015).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_v2_effort_selection_model_switch_and_resume() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Opencode);
        // Pre-populate saved cache with efforts for one model (simulating earlier probe)
        hub.remember_models_for(
            ToolKind::Opencode,
            None,
            &[ModelOption {
                id: "google-ai-plan/gemini-4-carbon".into(),
                name: "Carbon".into(),
                description: String::new(),
                resolved: String::new(),
                efforts: vec!["low".into(), "medium".into(), "high".into()],
                default_effort: String::new(),
            }],
        );
        hub.set_model("s", "google-ai-plan/gemini-4-neon").unwrap();
        hub.set_effort("s", "xhigh").unwrap();

        let spec = StartSpec {
            agent: Some(AgentId::builtin("opencode")),
            tool: ToolKind::Opencode,
            mode: SessionMode::Structured,
            cwd: PathBuf::from("/tmp/repo"),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: Some("google-ai-plan/gemini-4-neon".into()),
            effort: Some("xhigh".into()),
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: PathBuf::from("opencode"),
            extra_args: vec![],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_prompt: None,
            system_notice: false,
            memory_prompt: None,
            memory_notice: false,
            client_mcp_instructions: None,
            client_mcp_notice: false,
            cols: 80,
            rows: 24,
            tmux: None,
            session_id: None,
            env: Default::default(),
            env_unset: vec![],
            account_id: None,
            data_dir: None,
            auth_method: None,
            account_handoff: None,
            fork_session: false,
            fork_fallback_handoff: None,
            acp_agent_id: None,
            acp_agent_name: None,
            acp_login_hint: None,
            acp_pass_mcp: true,
            acp_bypass_args: vec![],
            acp_bypass_env: Default::default(),
            display_name: "OpenCode".into(),
            sample_process_tree: false,
        };
        let mut st = State {
            tool: Some(ToolKind::Opencode),
            perm: "default".into(),
            opencode: opencode::OpencodeState {
                enabled: true,
                effort: Some("xhigh".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let sess_req = st.req(Pending::Session, "session/new", json!({}));
        let sess_id = sess_req["id"].as_u64().unwrap();

        // session/new starts on big-pickle (no effort option) while spec wants gemini-4-neon + xhigh
        let outs = handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": sess_id,
                "result": {
                    "sessionId": "ses_oc_eff",
                    "configOptions": [
                        {
                            "id": "model",
                            "category": "model",
                            "currentValue": "opencode/big-pickle",
                            "options": [
                                {"value": "opencode/big-pickle", "name": "Big Pickle"},
                                {"value": "google-ai-plan/gemini-4-carbon", "name": "Carbon"},
                                {"value": "google-ai-plan/gemini-4-neon", "name": "Neon"}
                            ]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();
        // Model switch goes out; saved effort on session and carbon's cached efforts are preserved
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0]["method"], "session/set_config_option");
        assert_eq!(outs[0]["params"]["configId"], "model");
        assert_eq!(outs[0]["params"]["value"], "google-ai-plan/gemini-4-neon");
        assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("xhigh"));
        let sm = hub.session_models("s").unwrap();
        let carbon = sm["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "google-ai-plan/gemini-4-carbon")
            .unwrap();
        assert_eq!(carbon["efforts"], json!(["low", "medium", "high"]));
        // Effort waits until SetModel settles
        assert!(next_opencode_effort(&mut st).is_none());
        assert!(!st.ready_to_prompt());

        // SetModel resolves with Neon's effort options (`currentValue: "default"`) -> next_opencode_effort sends xhigh
        let set_model_id = outs[0]["id"].as_u64().unwrap();
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": set_model_id,
                "result": {
                    "configOptions": [
                        {"id": "model", "category": "model", "currentValue": "google-ai-plan/gemini-4-neon", "options": []},
                        {
                            "id": "effort",
                            "category": "thought_level",
                            "currentValue": "default",
                            "options": [
                                {"value": "low", "name": "Low"},
                                {"value": "medium", "name": "Medium"},
                                {"value": "high", "name": "High"},
                                {"value": "xhigh", "name": "Xhigh"},
                                {"value": "default", "name": "Default"}
                            ]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();
        let sm = hub.session_models("s").unwrap();
        let neon = sm["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "google-ai-plan/gemini-4-neon")
            .unwrap();
        assert_eq!(neon["efforts"], json!(["low", "medium", "high", "xhigh"]));

        let eff_req = next_opencode_effort(&mut st).expect("expected SetEffort xhigh");
        assert_eq!(eff_req["method"], "session/set_config_option");
        assert_eq!(eff_req["params"]["configId"], "effort");
        assert_eq!(eff_req["params"]["value"], "xhigh");
        assert!(!st.ready_to_prompt(), "prompt must wait for SetEffort");
        let eff_id = eff_req["id"].as_u64().unwrap();
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": eff_id,
                "result": {
                    "configOptions": [
                        {"id": "model", "category": "model", "currentValue": "google-ai-plan/gemini-4-neon", "options": []},
                        {
                            "id": "effort",
                            "category": "thought_level",
                            "currentValue": "xhigh",
                            "options": [
                                {"value": "low", "name": "Low"},
                                {"value": "medium", "name": "Medium"},
                                {"value": "high", "name": "High"},
                                {"value": "xhigh", "name": "Xhigh"},
                                {"value": "default", "name": "Default"}
                            ]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();
        assert!(st.ready_to_prompt());
        assert!(next_opencode_effort(&mut st).is_none());

        // Clearing back to Default sends `"default"`
        st.opencode.effort = None;
        st.opencode.reset_effort = true;
        let reset_req = next_opencode_effort(&mut st).expect("expected reset to default");
        assert_eq!(reset_req["params"]["configId"], "effort");
        assert_eq!(reset_req["params"]["value"], "default");
        let reset_id = reset_req["id"].as_u64().unwrap();
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": reset_id,
                "result": {
                    "configOptions": [
                        {"id": "model", "category": "model", "currentValue": "google-ai-plan/gemini-4-neon", "options": []},
                        {
                            "id": "effort",
                            "category": "thought_level",
                            "currentValue": "default",
                            "options": [
                                {"value": "low", "name": "Low"},
                                {"value": "xhigh", "name": "Xhigh"},
                                {"value": "default", "name": "Default"}
                            ]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();
        assert!(next_opencode_effort(&mut st).is_none());

        // SetEffort error rolls back Hub/SQLite effort to OpenCode's previous value without retry loop
        hub.set_effort("s", "xhigh").unwrap();
        assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("xhigh"));
        st.opencode.effort = Some("xhigh".into());
        let fail_req = next_opencode_effort(&mut st).expect("expected SetEffort");
        let fail_id = fail_req["id"].as_u64().unwrap();
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": fail_id, "error": {"code": -32602, "message": "effort rejected"}}),
            &em,
        )
        .unwrap();
        assert!(st.opencode.effort.is_none());
        assert_eq!(st.opencode.effort_current.as_deref(), Some("default"));
        assert_eq!(hub.info("s").unwrap().effort, None, "Hub/UI effort must roll back on SetEffort error");
        assert!(next_opencode_effort(&mut st).is_none());

        // SetEffort error superseded by a newer user pick leaves the newer pick intact and dispatches it next
        hub.set_effort("s", "xhigh").unwrap();
        st.opencode.effort = Some("xhigh".into());
        let sup_req = next_opencode_effort(&mut st).expect("expected SetEffort xhigh");
        let sup_id = sup_req["id"].as_u64().unwrap();
        // User picks "low" before "xhigh" fails
        hub.set_effort("s", "low").unwrap();
        st.opencode.effort = Some("low".into());
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": sup_id, "error": {"code": -32602, "message": "stale error"}}),
            &em,
        )
        .unwrap();
        assert_eq!(st.opencode.effort.as_deref(), Some("low"));
        assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("low"));
        let next_req = next_opencode_effort(&mut st).expect("expected newer pick low to dispatch");
        assert_eq!(next_req["params"]["value"], "low");
        let next_id = next_req["id"].as_u64().unwrap();
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": next_id,
                "result": {
                    "configOptions": [
                        {"id": "model", "category": "model", "currentValue": "google-ai-plan/gemini-4-neon", "options": []},
                        {
                            "id": "effort",
                            "category": "thought_level",
                            "currentValue": "low",
                            "options": [
                                {"value": "low", "name": "Low"},
                                {"value": "xhigh", "name": "Xhigh"},
                                {"value": "default", "name": "Default"}
                            ]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();

        // Failed reset-to-Default rolls back Hub/SQLite from None to the previous confirmed level ("low")
        hub.set_effort("s", "").unwrap();
        assert_eq!(hub.info("s").unwrap().effort, None);
        st.opencode.effort = None;
        st.opencode.reset_effort = true;
        let bad_reset = next_opencode_effort(&mut st).expect("expected reset to default");
        let bad_reset_id = bad_reset["id"].as_u64().unwrap();
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": bad_reset_id, "error": {"code": -32602, "message": "cannot reset"}}),
            &em,
        )
        .unwrap();
        assert_eq!(st.opencode.effort.as_deref(), Some("low"));
        assert_eq!(st.opencode.effort_current.as_deref(), Some("low"));
        assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("low"));

        // Superseded SetModel response with queued_model does NOT clear st.opencode.effort;
        // and configOptions-less v1 SetModel clears stale effort_levels
        st.opencode.effort = Some("xhigh".into());
        let sup_m_req = set_model(&mut st, "opencode/big-pickle");
        let sup_m_id = sup_m_req["id"].as_u64().unwrap();
        st.queued_model = Some("google-ai-plan/gemini-4-neon".into());
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": sup_m_id,
                "result": {
                    "configOptions": [
                        {"id": "model", "category": "model", "currentValue": "opencode/big-pickle", "options": []}
                    ]
                }
            }),
            &em,
        )
        .unwrap();
        assert_eq!(
            st.opencode.effort.as_deref(),
            Some("xhigh"),
            "superseded SetModel must not clear effort chosen for queued_model"
        );
        // Dispatch queued model and simulate configOptions-less v1 response -> clears stale effort options
        let v1_m_req = next_model(&mut st).expect("expected queued model switch");
        let v1_m_id = v1_m_req["id"].as_u64().unwrap();
        st.opencode.effort_levels = vec!["low".into(), "xhigh".into()];
        st.opencode.effort_current = Some("low".into());
        handle(&mut st, &spec, &json!({"jsonrpc": "2.0", "id": v1_m_id, "result": {}}), &em).unwrap();
        assert!(st.opencode.effort_levels.is_empty());
        assert!(st.opencode.effort_current.is_none());

        // Switching to a model without effort clears an unsupported effort
        st.opencode.effort = Some("xhigh".into());
        hub.set_effort("s", "xhigh").unwrap();
        let sw_req = set_model(&mut st, "opencode/big-pickle");
        let sw_id = sw_req["id"].as_u64().unwrap();
        hub.set_model("s", "opencode/big-pickle").unwrap();
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": sw_id,
                "result": {
                    "configOptions": [
                        {"id": "model", "category": "model", "currentValue": "opencode/big-pickle", "options": []}
                    ]
                }
            }),
            &em,
        )
        .unwrap();
        assert!(st.opencode.effort.is_none());
        assert!(st.opencode.effort_levels.is_empty());
        assert_eq!(hub.info("s").unwrap().effort, None);

        // config_option_update arriving during session/load or session/resume (`st.loading == true`) must be ignored
        let mut st_load = State {
            tool: Some(ToolKind::Opencode),
            perm: "default".into(),
            loading: true,
            opencode: opencode::OpencodeState {
                enabled: true,
                effort: Some("xhigh".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        hub.set_model("s", "google-ai-plan/gemini-4-neon").unwrap();
        hub.set_effort("s", "xhigh").unwrap();
        update(
            &mut st_load,
            &em,
            &json!({
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    {"id": "model", "category": "model", "currentValue": "opencode/big-pickle", "options": []}
                ]
            }),
        );
        assert_eq!(st_load.opencode.effort.as_deref(), Some("xhigh"));
        assert_eq!(hub.info("s").unwrap().model.as_deref(), Some("google-ai-plan/gemini-4-neon"));
        assert_eq!(hub.info("s").unwrap().effort.as_deref(), Some("xhigh"));

        // Resuming a session with effort=None resets a previously saved non-default OpenCode variant to "default"
        let mut st_res = State {
            tool: Some(ToolKind::Opencode),
            perm: "default".into(),
            opencode: opencode::OpencodeState {
                enabled: true,
                effort: None,
                reset_effort: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut res_spec = spec.clone();
        res_spec.resume = Some("ses_oc_eff".into());
        res_spec.model = None;
        res_spec.effort = None;
        let res_req = st_res.req(Pending::Resume, "session/resume", json!({}));
        let res_id = res_req["id"].as_u64().unwrap();
        handle(
            &mut st_res,
            &res_spec,
            &json!({
                "jsonrpc": "2.0",
                "id": res_id,
                "result": {
                    "sessionId": "ses_oc_eff",
                    "configOptions": [
                        {
                            "id": "model",
                            "category": "model",
                            "currentValue": "google-ai-plan/gemini-4-neon",
                            "options": [{"value": "google-ai-plan/gemini-4-neon", "name": "Neon"}]
                        },
                        {
                            "id": "effort",
                            "category": "thought_level",
                            "currentValue": "xhigh",
                            "options": [
                                {"value": "low", "name": "Low"},
                                {"value": "xhigh", "name": "Xhigh"},
                                {"value": "default", "name": "Default"}
                            ]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();
        let res_reset = next_opencode_effort(&mut st_res).expect("expected reset to default on resume");
        assert_eq!(res_reset["params"]["configId"], "effort");
        assert_eq!(res_reset["params"]["value"], "default");
    }

    fn generic_acp_spec(agent_id: &str, name: &str) -> StartSpec {
        StartSpec {
            agent: AgentId::custom_acp(agent_id).ok(),
            tool: ToolKind::Acp,
            mode: SessionMode::Structured,
            cwd: "/tmp".into(),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: "mock-acp".into(),
            extra_args: vec!["--acp".into()],
            mcp_servers: vec![],
            mcp_fingerprint: String::new(),
            allow_mcp: vec![],
            system_prompt: None,
            system_notice: false,
            memory_prompt: None,
            memory_notice: false,
            client_mcp_instructions: None,
            client_mcp_notice: false,
            cols: 80,
            rows: 24,
            tmux: None,
            session_id: None,
            env: Default::default(),
            env_unset: vec![],
            account_id: None,
            data_dir: None,
            auth_method: None,
            account_handoff: None,
            fork_session: false,
            fork_fallback_handoff: None,
            acp_agent_id: Some(agent_id.into()),
            acp_agent_name: Some(name.into()),
            acp_login_hint: Some("mock-acp login".into()),
            acp_pass_mcp: true,
            acp_bypass_args: vec!["--yolo".into()],
            acp_bypass_env: Default::default(),
            display_name: name.into(),
            sample_process_tree: false,
        }
    }

    #[test]
    fn generic_acp_config_options_custom_ids_and_set_model_fallback() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Acp);
        let mut spec = generic_acp_spec("copilot", "GitHub Copilot");
        spec.effort = Some("high".into());
        let mut st = State {
            tool: Some(ToolKind::Acp),
            perm: "default".into(),
            generic: GenericState { enabled: true, effort: spec.effort.clone(), ..Default::default() },
            ..Default::default()
        };
        let req = st.req(Pending::Session, "session/new", json!({}));
        let id = req["id"].as_u64().unwrap();
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "sessionId": "acp-ses-1",
                    "configOptions": [
                        {
                            "id": "selected_model",
                            "category": "model",
                            "currentValue": "gpt-5",
                            "options": [
                                {"value": "gpt-5", "name": "GPT-5"},
                                {"value": "claude-sonnet", "name": "Claude Sonnet"}
                            ]
                        },
                        {
                            "id": "reasoning_effort",
                            "category": "thought_level",
                            "currentValue": "medium",
                            "options": [
                                {"value": "low", "name": "Low"},
                                {"value": "medium", "name": "Medium"},
                                {"value": "high", "name": "High"}
                            ]
                        },
                        {
                            "id": "agent_mode",
                            "category": "mode",
                            "currentValue": "default",
                            "options": [
                                {"value": "default", "name": "Default"},
                                {"value": "plan", "name": "Plan"}
                            ]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();

        assert_eq!(st.generic.model_config_id, "selected_model");
        assert_eq!(st.generic.effort_config_id, "reasoning_effort");
        assert_eq!(st.generic.mode_config_id.as_deref(), Some("agent_mode"));

        // Effort switch targets the discovered custom configId ("reasoning_effort")
        let eff_req = next_generic_effort(&mut st).expect("expected effort config_option request");
        assert_eq!(eff_req["method"], "session/set_config_option");
        assert_eq!(eff_req["params"]["configId"], "reasoning_effort");
        assert_eq!(eff_req["params"]["value"], "high");

        // Model switch prefers set_config_option with the discovered custom model configId
        let model_req = request_model(&mut st, "claude-sonnet".into()).expect("expected model request");
        assert_eq!(model_req["method"], "session/set_config_option");
        assert_eq!(model_req["params"]["configId"], "selected_model");
        assert_eq!(model_req["params"]["value"], "claude-sonnet");

        // Mode switch uses set_config_option with the discovered custom mode configId
        st.perm = "plan".into();
        let mode_req = apply_mode(&mut st, false).expect("expected mode request");
        assert_eq!(mode_req["method"], "session/set_config_option");
        assert_eq!(mode_req["params"]["configId"], "agent_mode");
        assert_eq!(mode_req["params"]["value"], "plan");

        // When a server lacks model configOptions, session/set_model -32601 falls back cleanly
        let mut st2 = State {
            tool: Some(ToolKind::Acp),
            session_id: Some("acp-ses-2".into()),
            model_current: Some("m1".into()),
            generic: GenericState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let req2 = request_model(&mut st2, "m2".into()).unwrap();
        assert_eq!(req2["method"], "session/set_model");
        let fallback = handle(
            &mut st2,
            &spec,
            &json!({"jsonrpc":"2.0","id":req2["id"],"error":{"code":-32601,"message":"Method not found"}}),
            &em,
        )
        .unwrap();
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0]["method"], "session/set_config_option");
        assert_eq!(fallback[0]["params"]["configId"], "model");
        assert_eq!(fallback[0]["params"]["value"], "m2");
        assert!(st2.generic.config_model);
    }

    #[test]
    fn generic_acp_never_auto_authenticates_without_explicit_auth_method() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let spec = generic_acp_spec("kimi", "Kimi Code");
        let mut st = State {
            tool: Some(ToolKind::Acp),
            generic: GenericState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let init_req = st.req(Pending::Init, "initialize", json!({}));
        let next = handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": init_req["id"],
                "result": {
                    "protocolVersion": 1,
                    "authMethods": [{"id": "browser_oauth", "name": "Browser OAuth"}],
                    "agentCapabilities": {}
                }
            }),
            &em,
        )
        .unwrap();
        assert!(st.auth_method.is_none(), "generic ACP must not auto-pick authMethods[0]");
        assert_eq!(next[0]["method"], "session/new");
        let ses_id = next[0]["id"].clone();
        // Auth error must NOT send `authenticate`; it must fail cleanly with login_hint
        let err = handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","id":ses_id,"error":{"code":-32000,"message":"Authentication required"}}),
            &em,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("mock-acp login"),
            "expected login_hint in auth error: {err}"
        );

        // Explicit auth_method IS honored when configured
        let mut spec_explicit = generic_acp_spec("kimi", "Kimi Code");
        spec_explicit.auth_method = Some("api_key".into());
        let mut st2 = State {
            tool: Some(ToolKind::Acp),
            auth_method: spec_explicit.auth_method.clone(),
            generic: GenericState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let init2 = st2.req(Pending::Init, "initialize", json!({}));
        let next2 = handle(
            &mut st2,
            &spec_explicit,
            &json!({
                "jsonrpc": "2.0",
                "id": init2["id"],
                "result": {
                    "protocolVersion": 1,
                    "authMethods": [{"id": "browser_oauth"}],
                    "agentCapabilities": {}
                }
            }),
            &em,
        )
        .unwrap();
        assert_eq!(st2.auth_method.as_deref(), Some("api_key"));
        assert_eq!(next2.len(), 1);
        assert_eq!(next2[0]["method"], "authenticate");
        assert_eq!(next2[0]["params"]["methodId"], "api_key");
        let after_auth = handle(
            &mut st2,
            &spec_explicit,
            &json!({"jsonrpc":"2.0","id":next2[0]["id"],"result":{}}),
            &em,
        )
        .unwrap();
        assert_eq!(after_auth.len(), 1);
        assert_eq!(after_auth[0]["method"], "session/new");
    }

    #[test]
    fn generic_acp_resume_unsupported_fallback_rearms_digest_and_notices() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = generic_acp_spec("goose", "Goose");
        spec.resume = Some("old-ses-1".into());
        spec.system_prompt = Some("Always answer in Rust.".into());
        spec.memory_prompt = Some("<yi-memory>remember me</yi-memory>".into());
        spec.account_handoff = Some("<yi-account-handoff>User: hello\nAssistant: hi</yi-account-handoff>".into());
        let mut st = State {
            tool: Some(ToolKind::Acp),
            memory_enabled: true,
            generic: GenericState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let init_req = st.req(Pending::Init, "initialize", json!({}));
        let next = handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": init_req["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "loadSession": false }
                }
            }),
            &em,
        )
        .unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0]["method"], "session/new", "unsupported resume/load must fall back to session/new");
        let events = hub.store.events_since("s", 0, 1000).unwrap();
        assert!(
            events.iter().any(|ev| matches!(&ev.body, EventBody::System { detail: Some(d), .. } if d.key == "acp.resumeUnsupportedWithDigest")),
            "expected acp.resumeUnsupportedWithDigest system notice"
        );
        assert!(st.system_notice.as_deref().is_some_and(|s| s.contains("Always answer in Rust.")));
        assert!(
            st.memory_notice
                .as_deref()
                .is_some_and(|s| s.contains("remember me") || s.contains("yi-memory")),
            "expected re-armed memory_notice: {:?}",
            st.memory_notice
        );
        assert!(st.account_handoff.as_deref().is_some_and(|s| s.contains("User: hello")));

        // Complete session/new and check the first prompt carries notices + handoff digest
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc":"2.0","id":next[0]["id"],"result":{"sessionId":"fresh-ses-2"}}),
            &em,
        )
        .unwrap();
        let p = prompt(&mut st, &em, &Prompt { text: "continue please".into(), images: vec![] });
        let joined = p["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n---\n");
        assert!(joined.contains("Always answer in Rust."), "{joined}");
        assert!(joined.contains("remember me") || joined.contains("yi-memory"), "{joined}");
        assert!(joined.contains("User: hello"), "{joined}");
        assert!(joined.contains("continue please"), "{joined}");
        assert!(st.account_handoff.is_none(), "handoff digest is one-shot");
    }

    #[test]
    fn generic_acp_filters_http_mcp_and_scrubs_startup_diagnostics() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut spec = generic_acp_spec("copilot", "Copilot");
        spec.mcp_servers = vec![
            json!({"name": "local_stdio", "command": "node", "args": ["s.js"]}),
            json!({"name": "remote_http", "type": "http", "url": "https://example.com/mcp"}),
        ];
        let mut st = State {
            tool: Some(ToolKind::Acp),
            generic: GenericState { enabled: true, http_mcp_ok: false, ..Default::default() },
            ..Default::default()
        };
        let kept_no_http = filter_mcp_servers(&mut st, &spec, &em);
        assert_eq!(kept_no_http.len(), 1);
        assert_eq!(kept_no_http[0]["name"], "local_stdio");
        let events = hub.store.events_since("s", 0, 1000).unwrap();
        assert!(
            events.iter().any(|ev| matches!(&ev.body, EventBody::System { detail: Some(d), .. } if d.key == "acp.httpMcpSkipped")),
            "expected acp.httpMcpSkipped notice when HTTP MCP server is filtered"
        );
        st.generic.http_mcp_ok = true;
        let kept_with_http = filter_mcp_servers(&mut st, &spec, &em);
        assert_eq!(kept_with_http.len(), 2);

        // Diagnostics combine stderr + non-JSON stdout and scrub secret env values
        let mut env = std::collections::BTreeMap::new();
        env.insert("API_KEY".into(), "sk-super-secret-value-999".into());
        let stdout_tail = std::collections::VecDeque::from(vec![
            "Usage: my-cli --acp".to_string(),
            "token=sk-super-secret-value-999".to_string(),
        ]);
        let stderr_lines = vec!["fatal: bad key sk-super-secret-value-999".to_string()];
        let diag = format_startup_diagnostics(&stderr_lines, &stdout_tail, &env)
            .expect("expected diagnostics");
        assert!(diag.contains("Usage: my-cli --acp"), "{diag}");
        assert!(!diag.contains("sk-super-secret-value-999"), "secret leaked: {diag}");
        assert!(diag.contains("[REDACTED]"), "{diag}");
    }

    #[test]
    fn generic_acp_usage_update_and_prompt_usage() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = generic_acp_spec("trae", "TRAE");
        let mut st = State {
            tool: Some(ToolKind::Acp),
            session_id: Some("trae-1".into()),
            generic: GenericState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "usage_update",
                "used": 1000,
                "size": 10000,
                "cost": {"amount": 0.125, "currency": "USD"}
            }),
        );
        let p = prompt(&mut st, &em, &Prompt { text: "hi".into(), images: vec![] });
        handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": p["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {
                        "inputTokens": 400,
                        "outputTokens": 120,
                        "cachedReadTokens": 80,
                        "cachedWriteTokens": 20
                    }
                }
            }),
            &em,
        )
        .unwrap();
        let events = hub.store.events_since("s", 0, 1000).unwrap();
        let saw_usage = events.iter().any(|ev| match &ev.body {
            EventBody::Usage { usage } => {
                usage.input_tokens == 400
                    && usage.output_tokens == 120
                    && usage.cache_read_tokens == 80
                    && usage.cache_write_tokens == 20
                    && (usage.cost_usd - 0.125).abs() < 1e-6
            }
            _ => false,
        });
        assert!(saw_usage, "expected generic ACP turn Usage event with prompt tokens + accumulated USD cost: {events:?}");
    }

    #[test]
    fn generic_acp_preserves_cached_efforts_and_effort_before_startup_model_switch() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_acp_agent(&hub, "s", "copilot");
        let cached = vec![
            ModelOption {
                id: "gpt-5".into(),
                name: "GPT-5".into(),
                description: String::new(),
                resolved: String::new(),
                efforts: vec!["medium".into()],
                default_effort: String::new(),
            },
            ModelOption {
                id: "claude-sonnet".into(),
                name: "Claude Sonnet".into(),
                description: String::new(),
                resolved: String::new(),
                efforts: vec!["low".into(), "high".into()],
                default_effort: "medium".into(),
            },
        ];
        hub.remember_models_for(ToolKind::Acp, Some("copilot"), &cached);
        crate::hub::test_set_model(&hub, "s", "claude-sonnet", vec![]);
        hub.set_effort("s", "high").unwrap();

        let mut spec = generic_acp_spec("copilot", "GitHub Copilot");
        spec.model = Some("claude-sonnet".into());
        spec.effort = Some("high".into());
        let mut st = State {
            tool: Some(ToolKind::Acp),
            perm: "default".into(),
            generic: GenericState {
                enabled: true,
                effort: Some("high".into()),
                ..Default::default()
            },
            ..Default::default()
        };

        // Server starts on its default model ("gpt-5") and only returns "gpt-5"'s thought_level options.
        let req = st.req(Pending::Session, "session/new", json!({}));
        let out = handle(
            &mut st,
            &spec,
            &json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "sessionId": "acp-ses-eff",
                    "configOptions": [
                        {
                            "id": "model",
                            "category": "model",
                            "currentValue": "gpt-5",
                            "options": [
                                {"value": "gpt-5", "name": "GPT-5"},
                                {"value": "claude-sonnet", "name": "Claude Sonnet"}
                            ]
                        },
                        {
                            "id": "thought_level",
                            "category": "thought_level",
                            "currentValue": "medium",
                            "options": [{"value": "medium", "name": "Medium"}]
                        }
                    ]
                }
            }),
            &em,
        )
        .unwrap();

        assert_eq!(out.len(), 1, "expected startup SetModel to target non-default model");
        assert_eq!(out[0]["method"], "session/set_config_option");
        assert_eq!(out[0]["params"]["value"], "claude-sonnet");
        assert_eq!(
            hub.info("s").unwrap().effort.as_deref(),
            Some("high"),
            "session effort must not be cleared before startup SetModel finishes"
        );
        let saved = hub.saved_models(ToolKind::Acp, Some("copilot")).unwrap();
        let sonnet = saved.iter().find(|m| m.id == "claude-sonnet").unwrap();
        assert_eq!(sonnet.efforts, vec!["low", "high"]);
        assert_eq!(sonnet.default_effort, "medium");
    }

    #[test]
    fn generic_acp_config_update_orders_efforts_guards_races_and_syncs_plan_mode() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_acp_agent(&hub, "s", "copilot");
        let cached = vec![
            ModelOption {
                id: "model-a".into(),
                name: "Model A".into(),
                description: String::new(),
                resolved: String::new(),
                efforts: vec!["low".into(), "high".into()],
                default_effort: String::new(),
            },
            ModelOption {
                id: "model-b".into(),
                name: "Model B".into(),
                description: String::new(),
                resolved: String::new(),
                efforts: vec![],
                default_effort: String::new(),
            },
        ];
        hub.remember_models_for(ToolKind::Acp, Some("copilot"), &cached);
        crate::hub::test_set_model(&hub, "s", "model-a", vec![]);
        hub.set_effort("s", "high").unwrap();
        crate::hub::test_set_permission_mode(&hub, "s", "plan");

        let mut st = State {
            tool: Some(ToolKind::Acp),
            session_id: Some("acp-cfg-1".into()),
            model_current: Some("model-a".into()),
            perm: "plan".into(),
            generic: GenericState {
                enabled: true,
                effort: Some("high".into()),
                effort_levels: vec!["low".into(), "high".into()],
                ..Default::default()
            },
            ..Default::default()
        };

        // 1. Model switches to uncached "model-b" (with ["low", "high"] efforts) AND server exits plan mode.
        apply_generic_config_update(
            &mut st,
            &em,
            &json!({
                "configOptions": [
                    {
                        "id": "model",
                        "category": "model",
                        "currentValue": "model-b",
                        "options": [
                            {"value": "model-a", "name": "Model A"},
                            {"value": "model-b", "name": "Model B"}
                        ]
                    },
                    {
                        "id": "thought_level",
                        "category": "thought_level",
                        "currentValue": "high",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "high", "name": "High"}
                        ]
                    },
                    {
                        "id": "mode",
                        "category": "mode",
                        "currentValue": "default",
                        "options": [
                            {"value": "default", "name": "Default"},
                            {"value": "plan", "name": "Plan"}
                        ]
                    }
                ]
            }),
        );
        let info = hub.info("s").unwrap();
        assert_eq!(info.model.as_deref(), Some("model-b"));
        assert_eq!(
            info.effort.as_deref(),
            Some("high"),
            "em.model_efforts must run before em.model so info.effort is preserved"
        );
        assert_eq!(st.perm, "default");
        assert_eq!(info.permission_mode.as_deref(), Some("default"));

        // 2. Server entering plan mode via full config_option_update syncs st.perm and hub permission_mode.
        apply_generic_config_update(
            &mut st,
            &em,
            &json!({
                "configOptions": [
                    {
                        "id": "thought_level",
                        "category": "thought_level",
                        "currentValue": "high",
                        "options": [
                            {"value": "low", "name": "Low"},
                            {"value": "high", "name": "High"}
                        ]
                    },
                    {
                        "id": "mode",
                        "category": "mode",
                        "currentValue": "plan",
                        "options": [
                            {"value": "default", "name": "Default"},
                            {"value": "plan", "name": "Plan"}
                        ]
                    }
                ]
            }),
        );
        assert_eq!(st.perm, "plan");
        assert_eq!(hub.info("s").unwrap().permission_mode.as_deref(), Some("plan"));

        // 3. Interleaved notification while effort_inflight is set must not clobber effort options or selection.
        st.generic.effort_inflight = Some((Some("low".into()), Some("high".into())));
        apply_generic_config_update(
            &mut st,
            &em,
            &json!({
                "configOptions": [
                    {
                        "id": "thought_level",
                        "category": "thought_level",
                        "currentValue": "medium",
                        "options": [{"value": "medium", "name": "Medium"}]
                    }
                ]
            }),
        );
        assert_eq!(st.generic.effort_levels, vec!["low", "high"]);
        assert_eq!(st.generic.effort.as_deref(), Some("high"));

        // 4. Interleaved notification while model switch is in flight must not clobber model or effort options.
        st.generic.effort_inflight = None;
        st.switching = Some("model-a".into());
        apply_generic_config_update(
            &mut st,
            &em,
            &json!({
                "configOptions": [
                    {
                        "id": "model",
                        "category": "model",
                        "currentValue": "model-c"
                    },
                    {
                        "id": "thought_level",
                        "category": "thought_level",
                        "currentValue": "medium",
                        "options": [{"value": "medium", "name": "Medium"}]
                    }
                ]
            }),
        );
        assert_eq!(st.model_current.as_deref(), Some("model-b"));
        assert_eq!(st.generic.effort_levels, vec!["low", "high"]);
    }

    #[test]
    fn generic_acp_usage_update_watermarks_cost_across_load_and_resume() {
        // Part A: session/load replay advances seen_cost_usd without adding to turn_cost_usd.
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_acp_agent(&hub, "s", "trae");
        let spec = generic_acp_spec("trae", "TRAE");
        let mut st = State {
            tool: Some(ToolKind::Acp),
            loading: true,
            generic: GenericState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let load_req = st.req(Pending::Load, "session/load", json!({"sessionId": "trae-old"}));
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "usage_update",
                "used": 500,
                "size": 10000,
                "cost": {"amount": 0.50, "currency": "USD"}
            }),
        );
        assert!((st.generic.seen_cost_usd - 0.50).abs() < 1e-6);
        assert_eq!(st.generic.turn_cost_usd, 0.0);

        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": load_req["id"], "result": {}}),
            &em,
        )
        .unwrap();
        assert!(!st.loading);
        assert!((st.generic.seen_cost_usd - 0.50).abs() < 1e-6);

        // Next live turn reports cumulative 0.65 USD -> only delta 0.15 USD is billed.
        update(
            &mut st,
            &em,
            &json!({
                "sessionUpdate": "usage_update",
                "used": 1200,
                "size": 10000,
                "cost": {"amount": 0.65, "currency": "USD"}
            }),
        );
        let p = prompt(&mut st, &em, &Prompt { text: "next".into(), images: vec![] });
        handle(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": p["id"], "result": {"stopReason": "end_turn"}}),
            &em,
        )
        .unwrap();
        let evs = hub.store.events_since("s", 0, 1000).unwrap();
        let last_cost = evs.iter().rev().find_map(|ev| match &ev.body {
            EventBody::Usage { usage } => Some(usage.cost_usd),
            _ => None,
        });
        assert!(
            last_cost.is_some_and(|c| (c - 0.15).abs() < 1e-6),
            "expected incremental 0.15 USD after session/load replay, got {last_cost:?}"
        );

        // Part B: session/resume (no replay) seeds seen_cost_usd from persisted session info.usage.cost_usd.
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        crate::hub::test_set_acp_agent(&hub2, "s", "trae");
        em2.event(EventBody::Usage {
            usage: Usage { cost_usd: 0.80, ..Default::default() },
        });
        assert!((em2.session_cost_usd() - 0.80).abs() < 1e-6);

        let mut st2 = State {
            tool: Some(ToolKind::Acp),
            generic: GenericState { enabled: true, ..Default::default() },
            ..Default::default()
        };
        let resume_req = st2.req(Pending::Resume, "session/resume", json!({"sessionId": "trae-res"}));
        handle(
            &mut st2,
            &spec,
            &json!({"jsonrpc": "2.0", "id": resume_req["id"], "result": {}}),
            &em2,
        )
        .unwrap();
        assert!((st2.generic.seen_cost_usd - 0.80).abs() < 1e-6);

        update(
            &mut st2,
            &em2,
            &json!({
                "sessionUpdate": "usage_update",
                "used": 1500,
                "size": 10000,
                "cost": {"amount": 0.95, "currency": "USD"}
            }),
        );
        let p2 = prompt(&mut st2, &em2, &Prompt { text: "after resume".into(), images: vec![] });
        handle(
            &mut st2,
            &spec,
            &json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}}),
            &em2,
        )
        .unwrap();
        let evs2 = hub2.store.events_since("s", 0, 1000).unwrap();
        let costs: Vec<f64> = evs2
            .iter()
            .filter_map(|ev| match &ev.body {
                EventBody::Usage { usage } => Some(usage.cost_usd),
                _ => None,
            })
            .collect();
        assert_eq!(costs.len(), 2);
        assert!(
            (costs[1] - 0.15).abs() < 1e-6,
            "expected incremental 0.15 USD after session/resume, got {:?}",
            costs
        );
    }

    #[test]
    fn pending_prompt_error_uses_dialect_format_auth_error() {
        struct CustomAuthDialect;
        impl crate::adapters::acp::AcpDialect for CustomAuthDialect {
            #[cfg(test)]
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            #[cfg(test)]
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
            fn format_auth_error(
                &self,
                _st: &crate::adapters::acp::State,
                _spec: &StartSpec,
                msg: &str,
            ) -> String {
                format!("{msg}\nHINT: sign in first")
            }
        }

        // Single prompt error branch
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = agy_test_spec();
        let mut st = crate::adapters::acp::State::default();
        st.session_id = Some("s1".into());
        st.prompting = true;
        let pid = st.req(Pending::Prompt, "session/prompt", json!({"sessionId": "s1"}))["id"]
            .as_u64()
            .unwrap();
        let mut d = CustomAuthDialect;
        let _ = crate::adapters::acp::handle_with_dialect(
            &mut st,
            &spec,
            &json!({"jsonrpc": "2.0", "id": pid, "error": {"code": -32000, "message": "Please log in"}}),
            &em,
            &mut d,
        )
        .unwrap();
        let errs: Vec<String> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Error { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(errs, vec!["Please log in\nHINT: sign in first"]);

        // Concurrent earlier prompt error branch (`more_prompts == true`)
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = crate::adapters::acp::State::default();
        st2.session_id = Some("s2".into());
        st2.prompting = true;
        let p1 = st2.req(Pending::Prompt, "session/prompt", json!({"sessionId": "s2"}))["id"]
            .as_u64()
            .unwrap();
        let _p2 = st2.req(Pending::Prompt, "session/prompt", json!({"sessionId": "s2"}))["id"]
            .as_u64()
            .unwrap();
        let _ = crate::adapters::acp::handle_with_dialect(
            &mut st2,
            &spec,
            &json!({"jsonrpc": "2.0", "id": p1, "error": {"code": -32000, "message": "Auth expired"}}),
            &em2,
            &mut d,
        )
        .unwrap();
        let errs2: Vec<String> = hub2
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Error { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(errs2, vec!["Auth expired\nHINT: sign in first"]);
    }

    #[test]
    fn map_native_mode_supports_passthrough_unknown_modes() {
        struct PassthroughModeDialect;
        impl crate::adapters::acp::AcpDialect for PassthroughModeDialect {
            #[cfg(test)]
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            #[cfg(test)]
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
            fn map_native_mode<'a>(&self, perm: &'a str) -> &'a str {
                match perm {
                    "auto" => "smart",
                    other => other,
                }
            }
        }

        let d = PassthroughModeDialect;
        let mut st = crate::adapters::acp::State::default();
        st.session_id = Some("s1".into());
        st.native_modes = true;
        st.perm = "custom_mode".into();
        let req = crate::adapters::acp::apply_mode_with_dialect(&mut st, &d, false).unwrap();
        assert_eq!(req["method"], "session/set_mode");
        assert_eq!(req["params"]["modeId"], "custom_mode");
        assert_eq!(st.native_mode.as_deref(), Some("custom_mode"));
        // Calling again with identical native_mode is a no-op
        assert!(crate::adapters::acp::apply_mode_with_dialect(&mut st, &d, false).is_none());
    }

    #[test]
    fn handle_error_unwraps_string_and_details_error_data_for_dialects() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let mut core = crate::adapters::acp::State::default();
        let mut dialect = crate::agents::goose::dialect::GooseDialect::new();
        let mut spec = cursor_spec("");
        spec.agent = Some(AgentId::builtin(crate::agents::goose::ID));
        spec.tool = ToolKind::Acp;
        spec.program = "goose".into();
        spec.display_name = "Goose".into();
        let req = core.req(
            Pending::Session,
            "session/new",
            json!({"cwd": "/tmp", "mcpServers": []}),
        );
        let err_frame = json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "error": {
                "code": -32603,
                "message": "Internal error",
                "data": "Failed to resolve provider and model: Configuration value not found: GOOSE_PROVIDER"
            }
        });
        let err = super::handle_with_dialect(&mut core, &spec, &err_frame, &em, &mut dialect)
            .expect_err("unconfigured provider must fail session/new");
        assert!(err.contains("GOOSE_PROVIDER"), "got: {err}");
        assert!(err.contains("goose configure"), "got: {err}");
        assert!(!err.starts_with("Internal error"), "got: {err}");

        // Blank string data falls back cleanly to top-level `message`.
        let req2 = core.req(
            Pending::Session,
            "session/new",
            json!({"cwd": "/tmp", "mcpServers": []}),
        );
        let err_frame2 = json!({
            "jsonrpc": "2.0",
            "id": req2["id"],
            "error": {
                "code": -32603,
                "message": "Internal error",
                "data": "   "
            }
        });
        let err2 = super::handle_with_dialect(&mut core, &spec, &err_frame2, &em, &mut dialect)
            .expect_err("blank data should fall back to message");
        assert_eq!(err2, "Internal error");
    }

    #[test]
    fn acp_send_flushes_splits_segment_and_handles_interleaved_tail_before_send() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Codebuddy);
        let spec = StartSpec {
            tool: ToolKind::Codebuddy,
            agent: Some(yi_proto::AgentId::builtin("codebuddy")),
            ..agy_test_spec()
        };
        let mut dialect = CodebuddyDialect::new();
        let mut st = crate::adapters::acp::State::default();
        dialect.init_state(&mut st, &spec);
        st.session_id = Some("cb-1".into());
        st.prompting = true;
        let _ = st.req(Pending::Prompt, "session/prompt", json!({"sessionId": "cb-1"}));

        let msg_chunk = |t: &str| {
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "cb-1",
                    "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": t } }
                }
            })
        };

        // 1) Pre-steer streaming chunk arrives.
        let _ = crate::adapters::acp::handle_with_dialect(&mut st, &spec, &msg_chunk("Part A"), &em, &mut dialect).unwrap();
        assert!(st.seg.is_some());

        // 2) User steers via Hub (seals "Part A" and persists UserMessage).
        hub.send_with_delivery(
            "s",
            "steer",
            vec![],
            true,
            yi_proto::SendDelivery::Steer,
            None,
            vec![],
            false,
        )
        .unwrap();

        // 3) Before AdapterCmd::Send is consumed, an interleaved chunk " + tail" arrives from stdout.
        let _ = crate::adapters::acp::handle_with_dialect(&mut st, &spec, &msg_chunk(" + tail"), &em, &mut dialect).unwrap();

        // 4) AdapterCmd::Send runs: flushes "Part A + tail" (Hub emits only " + tail"), splits `st.seg = None`.
        let out = crate::adapters::acp::handle_send_cmd_with_dialect(
            &mut st,
            &spec,
            &em,
            Prompt { text: "steer".into(), images: vec![] },
            &mut dialect,
        );
        assert!(st.seg.is_none(), "AdapterCmd::Send must split open segment");
        assert!(!out.is_empty(), "steer prompt should be dispatched");

        // 5) CLI continues with post-steer reply "Part B" and finishes prompt.
        let _ = crate::adapters::acp::handle_with_dialect(&mut st, &spec, &msg_chunk("Part B"), &em, &mut dialect).unwrap();
        crate::adapters::acp::flush_with_dialect(&mut st, &em, &mut dialect);

        let timeline: Vec<String> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::AssistantText { text, .. } => Some(format!("A:{text}")),
                EventBody::UserMessage { text, .. } => Some(format!("U:{text}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            timeline,
            vec!["A:Part A", "U:steer", "A: + tail", "A:Part B"]
        );
    }

    #[test]
    fn antigravity_send_skips_flush_while_holding_replay_guard() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
        let spec = agy_test_spec();
        let mut dialect = AntigravityDialect::new();
        let mut st = crate::adapters::acp::State::default();
        dialect.init_state(&mut st, &spec);
        st.session_id = Some("agy-1".into());
        st.prompting = true;
        let _ = st.req(Pending::Prompt, "session/prompt", json!({"sessionId": "agy-1"}));

        let history = vec![AgyHistoryItem::Assistant("Historical reply".into())];
        dialect.state.replay = AgyReplayGuard::new("continue", std::collections::VecDeque::new(), history);
        assert!(dialect.is_holding_replay());
        // Seed a buffered replay segment that MUST NOT be flushed while replay guard is active.
        st.seg = Some((Seg::Agent, "agy-seg-1".into(), "Historical ".into()));

        let _ = crate::adapters::acp::handle_send_cmd_with_dialect(
            &mut st,
            &spec,
            &em,
            Prompt { text: "steer during replay".into(), images: vec![] },
            &mut dialect,
        );

        assert!(dialect.state.replay.is_some(), "AgyReplayGuard must remain intact");
        assert!(st.seg.is_some(), "buffered replay chunk must not be prematurely flushed");
        let texts: Vec<String> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::AssistantText { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert!(texts.is_empty(), "historical replay chunk must not leak as persisted AssistantText");
    }

    #[test]
    fn qoder_wake_send_seals_and_flushes_pre_user_reply_without_inversion() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        crate::hub::test_set_tool(&hub, "s", ToolKind::Qoder);
        let dir = tempfile::tempdir().unwrap();
        let spec = StartSpec {
            tool: ToolKind::Qoder,
            agent: Some(yi_proto::AgentId::builtin("qoder")),
            ..agy_test_spec()
        };
        let mut dialect = QoderDialect::new();
        let mut st = crate::adapters::acp::State::default();
        st.session_id = Some("qd-1".into());
        dialect.state.config_dir = Some(dir.path().to_path_buf());

        // Turn 1 finished while background work continued; Qoder streams a wake message while `prompting == false`.
        em.event(EventBody::TurnEnd { stop_reason: Some("end_turn".into()), model: None });
        let wake_chunk = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "qd-1",
                "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Wake update ready." } }
            }
        });
        let _ = crate::adapters::acp::handle_with_dialect(&mut st, &spec, &wake_chunk, &em, &mut dialect).unwrap();
        assert!(dialect.state.wake.is_some());
        assert!(st.seg.is_some());

        // User sends a follow-up message while Qoder is still in wake state.
        hub.send_with_delivery(
            "s",
            "Proceed with step 2",
            vec![],
            true,
            yi_proto::SendDelivery::Steer,
            None,
            vec![],
            false,
        )
        .unwrap();
        let out = crate::adapters::acp::handle_send_cmd_with_dialect(
            &mut st,
            &spec,
            &em,
            Prompt { text: "Proceed with step 2".into(), images: vec![] },
            &mut dialect,
        );
        assert!(dialect.state.wake.is_none(), "on_prepare_prompt should transition out of wake");
        assert!(out.iter().any(|m| m["method"] == "session/prompt"), "new prompt must be sent");

        let timeline: Vec<String> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::AssistantText { text, .. } => Some(format!("A:{text}")),
                EventBody::UserMessage { text, .. } => Some(format!("U:{text}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            timeline,
            vec!["A:Wake update ready.", "U:Proceed with step 2"]
        );
    }

    #[test]
    fn rearm_post_compaction_notices_covers_acp_antigravity_cursor_and_kiro() {
        let inst = "Store user-facing deliverables in yi_notes.";

        // 1) Generic ACP `session/load` fallback (loadSession: false) re-arms memory + client_mcp_notice
        //    and `build_prompt_blocks` delivers client_mcp_notice once.
        {
            let (_hub, em, _rx) = crate::hub::test_emitter();
            let mut spec = generic_acp_spec("copilot", "Copilot");
            spec.resume = Some("old-1".into());
            spec.memory_prompt = Some("<yi-memory>memo</yi-memory>".into());
            spec.client_mcp_instructions = Some(inst.into());
            let mut st = State {
                tool: Some(ToolKind::Acp),
                memory_enabled: true,
                generic: GenericState { enabled: true, ..Default::default() },
                ..Default::default()
            };
            let init_req = st.req(Pending::Init, "initialize", json!({}));
            let next = handle(
                &mut st,
                &spec,
                &json!({"jsonrpc":"2.0","id":init_req["id"],"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false}}}),
                &em,
            )
            .unwrap();
            assert_eq!(next[0]["method"], "session/new");
            assert!(
                st.memory_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("<system-reminder>") && n.contains("<yi-memory")),
                "ACP fallback must re-arm memory_notice: {:?}",
                st.memory_notice
            );
            assert!(
                st.client_mcp_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("<system-reminder>") && n.contains(inst)),
                "ACP fallback must re-arm client_mcp_notice: {:?}",
                st.client_mcp_notice
            );
            handle(
                &mut st,
                &spec,
                &json!({"jsonrpc":"2.0","id":next[0]["id"],"result":{"sessionId":"fresh-1"}}),
                &em,
            )
            .unwrap();
            let p = prompt(&mut st, &em, &Prompt { text: "hello".into(), images: vec![] });
            let joined = p["params"]["prompt"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(joined.contains(inst), "first prompt must include client_mcp_notice: {joined}");
            assert!(st.client_mcp_notice.is_none(), "client_mcp_notice is one-shot");
        }

        // 2) Antigravity compaction (CHECKPOINT during prompt AND AgyWatch fallback with spec = None)
        {
            let root = tempfile::tempdir().unwrap();
            let sid = "agy-client-mcp-compact";
            let pre = vec![
                json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"start"}),
                json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","input_tokens":10000,"cache_read_tokens":0,"output_tokens":100,"content":"ok"}),
            ];
            write_agy_transcript(root.path(), sid, &pre);
            let (hub, em, _rx) = crate::hub::test_emitter();
            crate::hub::test_set_tool(&hub, "s", ToolKind::Antigravity);
            let mut spec = agy_test_spec();
            spec.memory_prompt = Some("<yi-memory>agy</yi-memory>".into());
            spec.client_mcp_instructions = Some(inst.into());
            let mut st = State {
                memory_enabled: true,
                session_id: Some(sid.into()),
                agy: AgyState { enabled: true, ..Default::default() },
                ..Default::default()
            };
            let req = prompt_with_brain_dir(&mut st, &em, &Prompt { text: "/compact".into(), images: vec![] }, Some(root.path()));
            let mut post = pre;
            post.push(json!({"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"/compact"}));
            post.push(json!({"step_index":3,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","input_tokens":2000,"cache_read_tokens":8000,"output_tokens":300,"content":"# Compacted"}));
            st.agy.parent_transcript.steps = std::sync::Arc::new(post);
            handle(&mut st, &spec, &json!({"id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
            assert!(
                st.client_mcp_notice.as_deref().is_some_and(|n| n.contains(inst)),
                "Antigravity compaction must re-arm client_mcp_notice: {:?}",
                st.client_mcp_notice
            );

            // Also verify fallback re-arm when spec is None (carry_agy_watch path) using cached client_mcp_reminder
            let mut core_st = crate::adapters::acp::State {
                client_mcp_reminder: crate::adapters::acp_client_mcp_reminder(&spec),
                ..Default::default()
            };
            crate::adapters::acp::rearm_post_compaction_notices(&mut core_st, None, &em);
            assert!(core_st.client_mcp_notice.as_deref().is_some_and(|n| n.contains(inst)));
        }

        // 3) Cursor emulated `/compact` re-arms client_mcp_notice into the fresh session
        {
            let (hub, em, _rx) = crate::hub::test_emitter();
            crate::hub::test_set_tool(&hub, "s", ToolKind::Cursor);
            let mut spec = cursor_spec("grok-4.7");
            spec.client_mcp_instructions = Some(inst.into());
            let mut st = State {
                session_id: Some("old-cur".into()),
                cursor: CursorState { enabled: true, ..Default::default() },
                ..Default::default()
            };
            let req = prompt(&mut st, &em, &Prompt { text: "/compact".into(), images: vec![] });
            update(&mut st, &em, &json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Summary."}}));
            let done = handle(&mut st, &spec, &json!({"id":req["id"],"result":{"stopReason":"end_turn"}}), &em).unwrap();
            assert_eq!(done[0]["method"], "session/new");
            handle(&mut st, &spec, &json!({"id":done[0]["id"],"result":{"sessionId":"new-cur"}}), &em).unwrap();
            assert!(
                st.client_mcp_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("<system-reminder>") && n.contains(inst)),
                "Cursor compact must re-arm client_mcp_notice: {:?}",
                st.client_mcp_notice
            );
        }

        // 4) Kiro `_kiro.dev/compaction/status` re-arms client_mcp_notice on completed (not on failed)
        {
            let (hub, em, _rx) = crate::hub::test_emitter();
            crate::hub::test_set_tool(&hub, "s", ToolKind::Kiro);
            let mut spec = kiro_spec();
            spec.client_mcp_instructions = Some(inst.into());
            let mut st = State {
                tool: Some(ToolKind::Kiro),
                session_id: Some("kiro-1".into()),
                ..Default::default()
            };
            let started = json!({"jsonrpc":"2.0","method":"_kiro.dev/compaction/status","params":{"status":{"type":"started"}}});
            let failed = json!({"jsonrpc":"2.0","method":"_kiro.dev/compaction/status","params":{"status":{"type":"failed"}}});
            let completed = json!({"jsonrpc":"2.0","method":"_kiro.dev/compaction/status","params":{"status":{"type":"completed"}}});

            handle(&mut st, &spec, &started, &em).unwrap();
            handle(&mut st, &spec, &failed, &em).unwrap();
            assert!(st.client_mcp_notice.is_none(), "failed Kiro compaction must not re-arm");

            handle(&mut st, &spec, &started, &em).unwrap();
            handle(&mut st, &spec, &completed, &em).unwrap();
            assert!(
                st.client_mcp_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("<system-reminder>") && n.contains(inst)),
                "completed Kiro compaction must re-arm client_mcp_notice: {:?}",
                st.client_mcp_notice
            );
        }
    }

    #[test]
    fn acp_core_loop_and_dispatch_contain_zero_concrete_tool_branches() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/adapters/acp");
        let forbidden = [
            "ToolKind::",
            "AgyState",
            "CursorState",
            "KiroState",
            "QoderState",
            "CodebuddyState",
            "OpencodeState",
            "GenericState",
            "AntigravityDialect",
            "CursorDialect",
            "KiroDialect",
            "QoderDialect",
            "CodebuddyDialect",
            "OpencodeDialect",
            "GenericAcpDialect",
            "st.agy",
            "st.cursor",
            "st.kiro",
            "st.qoder",
            "st.codebuddy",
            "st.opencode",
            "st.generic",
            "antigravity_",
            "cursor_",
            "kiro_",
            "qoder_",
            "codebuddy_",
            "opencode_",
            "generic_",
        ];
        for file in ["mod.rs", "dispatch.rs", "dialect.rs"] {
            let raw = std::fs::read_to_string(dir.join(file)).expect("read acp core source");
            let normalized = raw.replace("\r\n", "\n");
            // In mod.rs, skip the top module declarations and public re-export header (before `use super::`).
            let body = if file == "mod.rs" {
                let idx = normalized
                    .find("use super::{")
                    .expect("expected implementation imports in adapters/acp/mod.rs");
                &normalized[idx..]
            } else {
                normalized
                    .split_once("\n#[cfg(test)]\nmod tests")
                    .map(|(p, _)| p)
                    .unwrap_or(normalized.as_str())
            };
            crate::agents::arch_guards::assert_zero_concrete_agents(
                &format!("adapters/acp/{file}"),
                body,
                &forbidden,
                &[],
            );
        }
    }
}
