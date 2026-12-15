//! Per-agent ACP protocol dialect abstraction (`AcpDialect`).
//!
//! Isolates all vendor-specific ACP state and protocol extensions (CLI flags, startup
//! diagnostics, model/effort/config negotiation, mid-turn steering, background polling,
//! streaming filters, tool-call hooks, and usage/context accounting) so
//! `adapters/acp/mod.rs` and `adapters/acp/dispatch.rs` stay 100% free of concrete
//! agent branches and concrete agent state structs.

use super::antigravity::AntigravityDialect;
use super::cursor::CursorDialect;
use super::generic::GenericAcpDialect;
use super::kiro::KiroDialect;
use super::opencode::OpencodeDialect;
use super::qoder::{diff_session_usage, QoderDialect};
use super::{
    build_prompt_blocks, is_auth_error, load_session, new_session, parse_models,
    request_model_with_dialect, set_model_with_dialect, Pending, Seg, State, ToolState,
};
use crate::adapters::{Prompt, StartSpec};
use crate::hub::Emitter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::task::{Context, Poll};
use std::time::Duration;
use yi_proto::{ErrorDetail, EventBody, QuestionAnswer, ToolKind, Usage};

/// Output produced when a dialect's non-blocking background driver completes a step.
#[derive(Default)]
pub struct DialectBackgroundResult {
    /// Outbound JSON-RPC messages to write to the child's stdin.
    pub outbound: Vec<Value>,
    /// Whether the main loop should try draining queued prompts afterwards.
    pub drain_prompt: bool,
}

/// Dialect-specific state changes observed during `AdapterCmd::Interrupt` before shared queue clearing.
#[derive(Default)]
pub struct DialectInterruptEffect {
    /// Outbound JSON-RPC messages to send immediately (e.g. Kiro `_session/steer` clear).
    pub outbound: Vec<Value>,
    /// True when the dialect had active turn/wake/steer state requiring `st.clear_queue()`.
    pub had_active_state: bool,
    /// True when an in-flight steer clear held the turn open.
    pub had_clearing_steer: bool,
    /// True when the dialect already emitted `TurnEnd` itself.
    pub emitted_turn_end: bool,
}

/// Provider-specific ACP dialect plugged into `adapters::acp::run_with_dialect`.
///
/// Each concrete dialect owns its private per-process state struct directly (`&mut self`),
/// keeping `adapters::acp::State` strictly generic to standard ACP protocol state.
pub trait AcpDialect: Send {
    #[cfg(test)]
    #[allow(dead_code)]
    fn as_any(&self) -> &dyn std::any::Any;

    #[cfg(test)]
    #[allow(dead_code)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;

    /// Default ACP entry argument (e.g. `"acp"` or `"--acp"`).
    fn acp_arg(&self) -> &'static str {
        "acp"
    }

    /// Build CLI arguments for spawning the ACP child process.
    fn build_args(&self, spec: &StartSpec) -> Vec<String> {
        let mut a = vec![self.acp_arg().to_string()];
        a.extend(spec.extra_args.iter().cloned());
        a
    }

    /// Mutate environment variables before spawning the child process.
    fn launch_env(&self, _spec: &StartSpec, _env: &mut BTreeMap<String, String>) {}

    /// Display name used in spawn failure / startup diagnostic messages.
    fn display_name<'a>(&self, spec: &'a StartSpec) -> &'a str {
        spec.tool.as_str()
    }

    /// Initialize dialect-specific state and generic `State` flags before sending `initialize`.
    fn init_state(&mut self, _st: &mut State, _spec: &StartSpec) {}

    /// `clientCapabilities` object sent inside ACP `initialize`.
    fn client_capabilities(&self) -> Value {
        json!({"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false})
    }

    /// Optional handshake timeout before `session_id` is established.
    fn startup_timeout(&self) -> Option<Duration> {
        None
    }

    /// Format the fatal error when `startup_timeout()` expires.
    fn on_startup_timeout(
        &self,
        _st: &State,
        _spec: &StartSpec,
        _stderr: &[String],
        _env: &BTreeMap<String, String>,
        display_name: &str,
    ) -> (String, Option<ErrorDetail>) {
        (
            format!("{display_name} did not complete ACP handshake in time."),
            None,
        )
    }

    /// Observe a non-JSON line printed to stdout (e.g. startup diagnostics before handshake).
    fn on_non_json_stdout(&mut self, _st: &mut State, _line: &str) {}

    /// Whether the dialect's internal state allows starting the next queued prompt.
    fn can_start_prompt(&self, _st: &State) -> bool {
        true
    }

    /// Whether the dialect's internal state allows mid-turn steer eligibility checks.
    fn can_enqueue_steer(&self, _st: &State) -> bool {
        true
    }

    /// Drain pending dialect-specific outbound JSON-RPC messages (e.g. queued config or effort updates).
    fn drain_outbound(&mut self, _st: &mut State) -> Vec<Value> {
        vec![]
    }

    /// Poll non-blocking background timers or `spawn_blocking` handles owned by this dialect.
    ///
    /// Polled inside `tokio::select!` alongside stdout reading and `AdapterCmd` reception;
    /// implementations must NEVER block synchronously.
    fn poll_background(
        &mut self,
        _cx: &mut Context<'_>,
        _st: &mut State,
        _spec: &StartSpec,
        _em: &Emitter,
    ) -> Poll<DialectBackgroundResult> {
        Poll::Pending
    }

    /// Hook invoked right before handling `AdapterCmd::Send`.
    fn on_before_send(&mut self, _st: &mut State) -> Vec<Value> {
        vec![]
    }

    /// Whether a prompt arriving during an active turn can be steered mid-turn.
    fn supports_mid_turn_steer(&self, _st: &State, _prompt: &Prompt) -> bool {
        false
    }

    /// Build the outbound JSON-RPC request for a mid-turn steer (or re-queue when unsupported).
    fn send_mid_turn_steer(
        &mut self,
        st: &mut State,
        _em: &Emitter,
        _sid: String,
        seq: u64,
        next: Prompt,
    ) -> Option<Value> {
        st.insert_queued(seq, next);
        None
    }

    /// Dialect hook right before a normal `session/prompt` is sent.
    /// Returning `Some(req)` intercepts and replaces the outgoing request (e.g. Cursor emulated `/compact`).
    fn on_prepare_prompt(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
        _p: &Prompt,
        _brain_dir_override: Option<&Path>,
    ) -> Option<Value> {
        None
    }

    /// Object-safe entry for `AdapterCmd::SetModel` (defaults to standard `request_model_with_dialect`).
    fn handle_set_model(&mut self, st: &mut State, model: String) -> Option<Value> {
        if st.session_id.is_some() {
            request_model_with_dialect(st, self, model)
        } else {
            st.want_model = Some(model);
            None
        }
    }

    /// Clear dialect-local model-dependent state before sending a model switch RPC.
    fn on_before_set_model(&mut self) {}

    /// Build the JSON-RPC request for switching the active model.
    fn build_model_set(&self, st: &mut State, sid: &str, model: &str) -> Value {
        st.req(
            Pending::SetModel,
            "session/set_model",
            json!({"sessionId": sid, "modelId": model}),
        )
    }

    /// Handle `AdapterCmd::SetModelConfig`.
    fn on_set_model_config(&mut self, _st: &mut State, _id: String, _value: String) -> Option<Value> {
        None
    }

    /// Handle `AdapterCmd::SetEffort`.
    fn on_set_effort(&mut self, _st: &mut State, _effort: String) -> Option<Value> {
        None
    }

    /// Map unified Yi Console permission mode into native ACP mode id when `st.native_modes == true`.
    fn map_native_mode(&self, perm: &str) -> &'static str {
        match perm {
            "acceptEdits" => "accept-edits",
            "auto" => "auto",
            "plan" => "plan",
            _ => "default",
        }
    }

    /// Build the JSON-RPC request for switching the ACP session mode.
    fn build_mode_set(&self, st: &mut State, sid: &str, target: &str) -> Value {
        st.req(
            Pending::Other,
            "session/set_mode",
            json!({"sessionId": sid, "modeId": target}),
        )
    }

    /// Filter or adjust `spec.mcp_servers` before `session/new`, `session/load`, or `session/resume`.
    fn filter_mcp_servers(&mut self, _st: &mut State, spec: &StartSpec, _em: &Emitter) -> Vec<Value> {
        spec.mcp_servers.clone()
    }

    /// Build the initial session open request (`session/new`, `session/load`, or `session/resume`).
    fn open_session_request(&mut self, st: &mut State, spec: &StartSpec, em: &Emitter) -> Value {
        let mcp = self.filter_mcp_servers(st, spec, em);
        match &spec.resume {
            Some(sid) => load_session(st, spec, mcp, sid),
            None => new_session(st, spec, mcp),
        }
    }

    /// First phase of `AdapterCmd::Interrupt` (before shared queue clear and shared TurnEnd).
    fn on_interrupt_prepare(&mut self, _st: &mut State, _em: &Emitter) -> DialectInterruptEffect {
        DialectInterruptEffect::default()
    }

    /// Second phase of `AdapterCmd::Interrupt` (after shared queue clear and shared TurnEnd).
    fn on_interrupt_finish(&mut self, _st: &mut State, _em: &Emitter) {}

    /// Whether the dialect holds any open custom interaction requests (e.g. Cursor `cursor/ask_question`).
    fn has_open_interactions(&self) -> bool {
        false
    }

    /// Drain pending custom interaction `(request_id, rpc_id)` entries on Interrupt.
    fn drain_custom_interactions(&mut self) -> Vec<(String, Value)> {
        vec![]
    }

    /// Whether `request_id` belongs to a dialect-owned custom interaction.
    fn has_custom_interaction(&self, _request_id: &str) -> bool {
        false
    }

    /// Resolve a dialect-owned custom interaction, returning the JSON-RPC response to send if matched.
    fn resolve_custom_interaction(
        &mut self,
        _request_id: &str,
        _option_id: &str,
        _answers: &[QuestionAnswer],
        _em: &Emitter,
    ) -> Option<Value> {
        None
    }

    /// Hook invoked after any approval/question interaction is resolved by the user.
    fn on_approval_answered(&mut self) {}

    /// Clear dialect-tracked foreground subagent filters at turn end.
    fn on_end_subagents(&mut self) {}

    /// Handle `AdapterCmd::StopTask`.
    fn on_stop_task(&mut self, _st: &mut State, _em: &Emitter, _task: &str) -> Option<Value> {
        None
    }

    /// Cleanup invoked right after the main event loop exits.
    fn on_exit_cleanup(&mut self, _st: &mut State, _em: &Emitter) {}

    /// Whether to snapshot stderr prior to `JsonProc::finish` on premature exit.
    fn capture_pre_exit_stderr(&self, _st: &State, _killed: bool, _fatal_present: bool) -> bool {
        false
    }

    /// Optionally rewrite or enrich the child process exit message.
    fn format_exit_message(
        &self,
        _st: &State,
        _killed: bool,
        _fatal_present: bool,
        _pre_exit_stderr: &[String],
        _env: &BTreeMap<String, String>,
        _display_name: &str,
        msg: Option<String>,
    ) -> Option<String> {
        msg
    }

    /// CLI login command shown when an auth error is detected (default for built-ins).
    fn login_command(&self) -> &'static str {
        "the CLI login command"
    }

    /// Format an authentication error message with agent-specific login guidance.
    fn format_auth_error(&self, _st: &State, _spec: &StartSpec, msg: &str) -> String {
        if is_auth_error(msg) {
            format!(
                "{msg}\nRun `{}` on this machine to sign in first",
                self.login_command()
            )
        } else {
            msg.to_string()
        }
    }

    // ---- Streaming & segment flush hooks ----

    /// Filter or transform a flushed non-user segment; return `false` to drop the segment.
    fn on_flush_segment(&mut self, _st: &mut State, _seg: Seg, _text: &mut String) -> bool {
        true
    }

    /// Observe a flushed live assistant reply text (e.g. for rate-limit detection).
    fn on_agent_reply_flushed(&mut self, _text: &str) {}

    /// Observe a live echoed `user_message_chunk`.
    fn on_user_chunk(&mut self, _text: &str) {}

    /// Pre-buffer hook on live non-user chunks; return `false` to swallow/capture the chunk.
    fn on_chunk_pre(&mut self, _st: &State, _seg: Seg, _text: &str) -> bool {
        true
    }

    /// Live delta emission hook; return `false` when the dialect held or emitted the delta itself.
    fn on_chunk_delta(&mut self, _seg: Seg, _id: &str, _buf: &str, _em: &Emitter) -> bool {
        true
    }

    // ---- JSON-RPC dispatch hooks (`adapters/acp/dispatch.rs`) ----

    /// Handle dialect-specific post-turn steer settlement; return `true` when fully handled.
    fn settle_post_turn_steers(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
        _out: &mut Vec<Value>,
    ) -> bool {
        false
    }

    /// Optional custom error explanation when `session/load` fails (e.g. Kiro lock file).
    fn format_load_error(&self, _spec: &StartSpec, _msg: &str) -> Option<String> {
        None
    }

    /// Intercept JSON-RPC errors for dialect-owned workflows (e.g. Cursor emulated `/compact`).
    /// Return `true` when fully handled.
    fn on_error_intercept(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
        _kind: Pending,
        _msg: &str,
    ) -> bool {
        false
    }

    /// Handle a non-auth failure on `Pending::Resume`.
    fn on_resume_error(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        msg: &str,
    ) -> Result<Vec<Value>, String> {
        if let Some(sid) = spec.resume.as_deref() {
            let mcp = self.filter_mcp_servers(st, spec, em);
            Ok(vec![load_session(st, spec, mcp, sid)])
        } else {
            Err(self.format_auth_error(st, spec, msg))
        }
    }

    /// Handle a `-32601` fallback when `Pending::SetModel` fails (e.g. Generic ACP `set_config_option`).
    fn on_set_model_error_fallback(
        &mut self,
        _st: &mut State,
        _code: Option<i64>,
        _target: &str,
    ) -> Option<Value> {
        None
    }

    /// Handle `Pending::Steer` JSON-RPC error for dialect-tracked steers.
    fn on_steer_error(&mut self, _st: &mut State, _id: u64) {}

    /// Handle `Pending::SteerClear` settling (both success and error).
    fn on_steer_clear_settled(&mut self) {}

    /// Handle `Pending::SetEffort` JSON-RPC error.
    fn on_set_effort_error(&mut self, _st: &mut State, em: &Emitter, msg: String) {
        em.event(EventBody::error_coded(
            ErrorDetail::new("model.effortFailed").param("cause", msg.clone()),
            format!("Failed to set thinking level: {msg}"),
        ));
    }

    /// Handle `Pending::SetConfig` JSON-RPC error.
    fn on_set_config_error(&mut self, _st: &mut State, _em: &Emitter, _msg: &str) {}

    /// Handle a settled `Pending::Other` response/error (returns `true` if claimed by dialect).
    fn on_other_rpc_settled(&mut self, _st: &mut State, _em: &Emitter, _id: u64) -> bool {
        false
    }

    /// Whether a `session/new` / `load` / `resume` error may automatically retry via `authenticate`.
    fn allow_auto_authenticate_on_error(&self, _spec: &StartSpec) -> bool {
        true
    }

    /// Whether missing HTTP MCP support in `initialize` is a fatal error (vs filtering servers).
    fn strict_http_mcp(&self) -> bool {
        true
    }

    /// Whether `authMethods[0]` from `initialize` may be saved for implicit authentication.
    fn allow_implicit_auth_method(&self) -> bool {
        true
    }

    /// Process dialect-specific fields from the `initialize` response.
    fn on_init_result(&mut self, _st: &mut State, _r: &Value, _http_mcp_ok: bool) {}

    /// Beginning of `Pending::Session | Load | Resume` result handling (before session_id & flush).
    fn on_session_result_begin(&mut self, _st: &mut State, _kind: Pending) {}

    /// Middle of `Pending::Session | Load | Resume` result handling (right after flush & `loading = false`).
    fn on_session_result_ready(&mut self, _st: &mut State, _kind: Pending) {}

    /// Reset dialect-local mode config tracking when standard `modes.availableModes` is used.
    fn on_session_modes_reset(&mut self) {}

    /// End of `Pending::Session | Load | Resume` result handling; return `true` to suppress `Idle`.
    fn on_session_result_finish(
        &mut self,
        _st: &mut State,
        _spec: &StartSpec,
        _em: &Emitter,
    ) -> bool {
        false
    }

    /// Read external context usage percentage (0-100) from local agent state if available.
    fn read_context_usage(&self, _st: &State) -> Option<f64> {
        None
    }

    /// Initialize or seed local usage tracking when a session becomes ready.
    fn on_session_ready_usage(&mut self, _st: &mut State, _em: &Emitter, _is_new: bool) {}

    /// Parse models, active model, config options, and schedule initial model switch on session ready.
    fn on_session_models(
        &mut self,
        st: &mut State,
        spec: &StartSpec,
        em: &Emitter,
        r: &Value,
        _is_new: bool,
        out: &mut Vec<Value>,
    ) {
        let models = parse_models(r);
        let current = r["models"]["currentModelId"].as_str().map(str::to_string);
        let want = st
            .want_model
            .take()
            .or_else(|| spec.model.clone())
            .filter(|m| !m.is_empty());
        let listed = |m: &str| models.len() <= 1 || models.iter().any(|o| o.id == m);
        let wanted = want.filter(|w| listed(w));
        em.models(models);
        st.model_current = current.clone();
        match (wanted, &current) {
            (Some(w), c) if c.as_deref() != Some(w.as_str()) => {
                out.push(set_model_with_dialect(st, self, &w))
            }
            (_, Some(c)) => em.model(c),
            _ => {}
        }
    }

    /// Fallback mode extraction when `r["modes"]["availableModes"]` is empty.
    fn on_session_modes_fallback(&mut self, _st: &mut State, _r: &Value) -> bool {
        false
    }

    /// Intercept `Pending::Prompt` result for dialect-owned workflows (e.g. Cursor emulated `/compact`).
    fn on_prompt_result_intercept(
        &mut self,
        _st: &mut State,
        _spec: &StartSpec,
        _em: &Emitter,
        _r: &Value,
    ) -> Option<Vec<Value>> {
        None
    }

    /// Hook called when an earlier concurrent prompt errors while a newer prompt is still in flight.
    fn on_concurrent_prompt_error(&mut self, _st: &mut State) {}

    /// Cleanup hook called at the start of a final prompt error (before `flush`).
    fn on_prompt_final_error_cleanup(&mut self) {}

    /// Hook called when the final in-flight prompt finishes with a JSON-RPC error (after `flush`).
    fn on_prompt_error(&mut self, _st: &mut State, _em: &Emitter, _out: &mut Vec<Value>) {}

    /// Hook called when an earlier concurrent prompt resolves while a newer prompt is still in flight.
    fn on_concurrent_prompt_done(&mut self, _st: &mut State, _em: &Emitter, _r: &Value) {}

    /// Hook called at the start of a final prompt resolution, right before `flush`.
    fn on_prompt_before_flush(&mut self, _st: &mut State, _em: &Emitter) {}

    /// Check whether the completed reply indicates a provider usage limit hit (milliseconds remaining).
    fn check_turn_limit_ms(&self, _st: &State) -> Option<i64> {
        None
    }

    /// Emit usage / settle dialect prompt completion state after `flush`.
    fn on_prompt_done_usage(&mut self, _st: &mut State, _spec: &StartSpec, _em: &Emitter, _r: &Value) {}

    /// Post-prompt dialect handoff (e.g. Antigravity detached background watch).
    /// Returns `true` when the dialect took ownership of closing/keeping the turn open.
    #[allow(clippy::too_many_arguments)]
    fn on_prompt_done_post(
        &mut self,
        _st: &mut State,
        _spec: &StartSpec,
        _em: &Emitter,
        _stop_reason: &Option<String>,
        _meta_err: bool,
        _limit_hit: bool,
        _aborted: bool,
        _out: &mut Vec<Value>,
    ) -> bool {
        false
    }

    /// Cleanup invoked when a prompt ended aborted (cancelled / error / rate limit).
    fn on_prompt_aborted(&mut self, _st: &mut State, _out: &mut Vec<Value>) {}

    /// Recover any buffered mid-turn steers after a non-aborted prompt ended; return `true` when handled.
    fn on_prompt_post_turn_steers(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
        _stop_reason: Option<String>,
        _out: &mut Vec<Value>,
    ) -> bool {
        false
    }

    /// Handle `Pending::Steer` result for dialect-tracked steers.
    fn on_steer_result(&mut self, _st: &mut State, _id: u64, _r: &Value) {}

    /// Hook invoked when `Pending::SetModel` fails (after checking `queued_model`).
    fn on_model_switch_error(&mut self, _st: &mut State, _em: &Emitter) {}

    /// Hook invoked when `Pending::SetModel` succeeds, BEFORE `em.model_replaced`.
    fn on_model_switch_pre_replace(&mut self, _st: &mut State, _em: &Emitter, _model: &str, _r: &Value) {}

    /// Hook invoked when `Pending::SetModel` succeeds, AFTER `em.model_replaced`.
    fn on_model_switch_done(&mut self, _st: &mut State, _em: &Emitter, _model: &str, _r: &Value) {}

    /// Handle `Pending::SetConfig` result.
    fn on_set_config_result(&mut self, _st: &mut State, _em: &Emitter, _r: &Value) {}

    /// Handle `Pending::SetEffort` result.
    fn on_set_effort_result(&mut self, _st: &mut State, _r: &Value) {}

    /// Handle `Pending::PostWatchSync` result.
    fn on_post_watch_sync_result(&mut self) {}

    // ---- Incoming request & notification hooks ----

    /// Hook invoked at the start of `session/request_permission` and `elicitation/create`.
    fn on_permission_pre(&mut self) {}

    /// Optional dialect-specific MCP tool identity extractor for `session/request_permission`.
    fn resolve_permission_mcp_name(&self, _params: &Value) -> Option<String> {
        None
    }

    /// Hook invoked once a permission/elicitation request is queued for the user.
    fn on_permission_queued(&mut self, _st: &mut State, _em: &Emitter, _params: &Value) {}

    /// Handle vendor-specific JSON-RPC requests outside `session/request_permission` and `elicitation/create`.
    fn on_custom_request(
        &mut self,
        _st: &mut State,
        _spec: &StartSpec,
        _em: &Emitter,
        _id: &Value,
        _method: &str,
        _params: &Value,
    ) -> Option<Vec<Value>> {
        None
    }

    /// Intercept a `session/update` notification before standard handling.
    /// Return `true` when fully consumed by the dialect (suppressing standard update dispatch).
    fn on_session_update_pre(&mut self, _st: &mut State, _em: &Emitter, _params: &Value) -> bool {
        false
    }

    /// Handle vendor-specific JSON-RPC notifications outside `session/update`.
    fn on_custom_notification(
        &mut self,
        _st: &mut State,
        _spec: &StartSpec,
        _em: &Emitter,
        _method: &str,
        _params: &Value,
    ) {
    }

    /// Handle `config_option_update` inside `session/update`.
    fn on_config_option_update(&mut self, _st: &mut State, _em: &Emitter, _u: &Value) {}

    /// Handle `usage_update` inside `session/update`.
    fn on_usage_update(&mut self, _st: &State, _u: &Value, _used: Option<f64>) {}

    /// Handle dialect metadata inside `session_info_update`.
    fn on_session_info_update(&mut self, _st: &mut State, _em: &Emitter, _u: &Value) {}

    /// Optionally classify an `available_commands_update` entry as a skill from its raw description.
    fn classify_skill_command(&self, _raw_desc: &str) -> Option<&'static str> {
        None
    }

    /// Whether updates for `tool_call_id` are currently hidden by dialect filtering.
    fn is_tool_call_hidden(&self, _id: &str) -> bool {
        false
    }

    /// Filter a `tool_call` / `tool_call_update` before emitting `ToolCall`; return `false` to suppress.
    fn on_tool_call_filter(
        &mut self,
        _st: &State,
        _known: bool,
        _id: &str,
        _u: &Value,
        _t: &ToolState,
    ) -> bool {
        true
    }

    /// Optionally unwrap provider-specific command result formatting in tool content blocks.
    fn format_command_text(&self, _raw: &str) -> Option<String> {
        None
    }

    /// Optionally unwrap provider-specific raw output text (`rawOutput.text`).
    fn format_raw_output_text(&self, raw: &str) -> String {
        raw.to_string()
    }

    /// Hook invoked right after a `ToolCall` event is emitted (or updated).
    fn on_tool_call_emitted(&mut self, _st: &State, _id: &str, _t: &ToolState) {}

    /// Hook invoked when a tool call reaches terminal `completed` / `failed` status.
    /// Return `true` to defer emitting `EventBody::ToolResult` (dialect takes ownership).
    #[allow(clippy::too_many_arguments)]
    fn on_tool_call_done(
        &mut self,
        _st: &mut State,
        _em: &Emitter,
        _id: &str,
        _status: &str,
        _command_text: bool,
        _u: &Value,
        _t: &ToolState,
        _output: &mut String,
        _is_error: &mut bool,
    ) -> bool {
        false
    }

    /// Hook invoked on `plan` update; return `true` when the dialect synced a native plan instead.
    fn on_plan_update(&mut self, _em: &Emitter) -> bool {
        false
    }
}

// ---------- CodeBuddy ACP dialect ----------

#[derive(Default)]
pub(super) struct CodebuddyState {
    pub(super) projects_dir: Option<PathBuf>,
    pub(super) seen_usage: HashMap<String, Usage>,
    pub(super) usage_seeded: bool,
    pub(super) turn_credits: f64,
    /// ACP credits emitted early while waiting for CodeBuddy's JSONL log to flush matching records.
    pub(super) acp_credited_advance: f64,
}

fn find_codebuddy_session_file(projects_dir: Option<&Path>, sid: &str) -> Option<PathBuf> {
    if let Some(dir) = projects_dir {
        if let Some(p) = crate::history::find_jsonl_by_stem(dir, sid) {
            return Some(p);
        }
    }
    crate::history::find_codebuddy_file(sid)
}

pub(super) fn seed_codebuddy_usage(cb: &mut CodebuddyState, st: &State) {
    cb.usage_seeded = true;
    cb.turn_credits = 0.0;
    cb.acp_credited_advance = 0.0;
    let Some(sid) = st.session_id.as_deref() else {
        return;
    };
    let Some(path) = find_codebuddy_session_file(cb.projects_dir.as_deref(), sid) else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    cb.seen_usage = crate::agents::codebuddy::stats::session_usage(&text);
}

pub(super) fn sync_codebuddy_usage(cb: &mut CodebuddyState, st: &State, em: &Emitter) {
    let acp_credits = std::mem::take(&mut cb.turn_credits);
    let path = st
        .session_id
        .as_deref()
        .and_then(|sid| find_codebuddy_session_file(cb.projects_dir.as_deref(), sid));
    let mut jsonl_delta = None;
    if let Some(text) = path.and_then(|p| std::fs::read_to_string(p).ok()) {
        let latest = crate::agents::codebuddy::stats::session_usage(&text);
        if !cb.usage_seeded {
            cb.usage_seeded = true;
            if st.resumed {
                cb.seen_usage = latest;
            } else {
                jsonl_delta = diff_session_usage(&mut cb.seen_usage, latest);
            }
        } else {
            jsonl_delta = diff_session_usage(&mut cb.seen_usage, latest);
        }
    } else {
        cb.usage_seeded = true;
    }

    let mut out = jsonl_delta.unwrap_or_default();
    let jsonl_credits = out.credits;
    let offset = jsonl_credits.min(cb.acp_credited_advance);
    cb.acp_credited_advance -= offset;
    let net_jsonl = jsonl_credits - offset;
    if net_jsonl >= acp_credits {
        out.credits = net_jsonl;
    } else {
        out.credits = acp_credits;
        cb.acp_credited_advance += acp_credits - net_jsonl;
    }
    if out.input_tokens + out.output_tokens + out.cache_read_tokens + out.cache_write_tokens > 0
        || out.credits > 1e-9
    {
        em.event(EventBody::Usage { usage: out });
    }
}

/// CodeBuddy command results are a "Command / Stdout / Stderr / Exit Code / Signal" text block; keep only the output,
/// and add an "exit code: N" line when the exit code isn't 0 (the frontend marks it failed based on that).
pub(super) fn codebuddy_bash_text(t: &str) -> Option<String> {
    if !t.starts_with("Command:") {
        return None;
    }
    let field = |name: &str, next: &[&str]| -> Option<String> {
        let i = t.find(&format!("\n{name}:"))? + name.len() + 2;
        let rest = &t[i..];
        let end = next
            .iter()
            .filter_map(|n| rest.find(&format!("\n{n}:")))
            .min()
            .unwrap_or(rest.len());
        let v = rest[..end].trim();
        (!v.is_empty() && v != "(empty)" && v != "(none)").then(|| v.to_string())
    };
    let tail = [
        "Stderr",
        "Exit Code",
        "Signal",
        "Error",
        "Background PIDs",
        "Process Group PGID",
    ];
    let mut parts: Vec<String> = [field("Stdout", &tail), field("Stderr", &tail[1..])]
        .into_iter()
        .flatten()
        .collect();
    if let Some(c) = field("Exit Code", &tail[2..]).filter(|c| c != "0") {
        parts.push(format!("exit code: {c}"));
    }
    Some(parts.join("\n"))
}

/// CodeBuddy ACP dialect (`codebuddy --acp`).
#[derive(Default)]
pub struct CodebuddyDialect {
    pub(super) state: CodebuddyState,
}

impl CodebuddyDialect {
    pub fn new() -> Self {
        Self::default()
    }
}

impl AcpDialect for CodebuddyDialect {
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

    fn display_name<'a>(&self, _spec: &'a StartSpec) -> &'a str {
        "codebuddy"
    }

    fn login_command(&self) -> &'static str {
        "codebuddy (then run /login)"
    }

    fn supports_mid_turn_steer(&self, _st: &State, _prompt: &Prompt) -> bool {
        true
    }

    fn send_mid_turn_steer(
        &mut self,
        st: &mut State,
        em: &Emitter,
        sid: String,
        seq: u64,
        next: Prompt,
    ) -> Option<Value> {
        let blocks = build_prompt_blocks(st, em, &next, false);
        let req = st.req(
            Pending::Steer,
            "session/steer",
            json!({"sessionId": sid, "contentBlocks": blocks}),
        );
        st.steers.insert(st.next_id, (seq, next));
        Some(req)
    }

    fn on_session_ready_usage(&mut self, st: &mut State, _em: &Emitter, is_new: bool) {
        if is_new {
            self.state.usage_seeded = true;
            self.state.turn_credits = 0.0;
            self.state.acp_credited_advance = 0.0;
        } else {
            seed_codebuddy_usage(&mut self.state, st);
        }
    }

    fn on_prompt_error(&mut self, st: &mut State, em: &Emitter, _out: &mut Vec<Value>) {
        sync_codebuddy_usage(&mut self.state, st, em);
    }

    fn on_prompt_done_usage(
        &mut self,
        st: &mut State,
        _spec: &StartSpec,
        em: &Emitter,
        _r: &Value,
    ) {
        sync_codebuddy_usage(&mut self.state, st, em);
    }

    fn on_usage_update(&mut self, st: &State, u: &Value, _used: Option<f64>) {
        if st.loading {
            return;
        }
        let currency = u["cost"]["currency"].as_str().unwrap_or("").trim();
        let is_credits = currency.is_empty()
            || currency.eq_ignore_ascii_case("credit")
            || currency.eq_ignore_ascii_case("credits");
        if is_credits {
            if let Some(c) = u["cost"]["amount"].as_f64().filter(|c| *c > 0.0) {
                self.state.turn_credits += c;
            }
        }
    }

    fn format_raw_output_text(&self, raw: &str) -> String {
        codebuddy_bash_text(raw).unwrap_or_else(|| raw.to_string())
    }
}

/// Generic fallback dialect used only when a non-ACP `ToolKind` is passed to compatibility helpers.
#[derive(Default)]
pub(super) struct DefaultDialect;

impl AcpDialect for DefaultDialect {
    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Resolve an `AcpDialect` from a legacy `ToolKind` (used by probes and unit tests).
pub fn for_tool(tool: ToolKind) -> Box<dyn AcpDialect> {
    match tool {
        ToolKind::Cursor => Box::new(CursorDialect::new()),
        ToolKind::Kiro => Box::new(KiroDialect::new()),
        ToolKind::Qoder => Box::new(QoderDialect::new()),
        ToolKind::Codebuddy => Box::new(CodebuddyDialect::new()),
        ToolKind::Antigravity => Box::new(AntigravityDialect::new()),
        ToolKind::Opencode => Box::new(OpencodeDialect::new()),
        ToolKind::Acp => Box::new(GenericAcpDialect::new()),
        _ => Box::new(DefaultDialect),
    }
}
