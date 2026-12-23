//! ACP (Agent Client Protocol) shared runtime.
//! Protocol: JSON-RPC 2.0 over stdio; `session/update` notifications push content,
//! `session/request_permission` and `elicitation/create` handle approvals and forms.
//! Provider-specific state and extensions live strictly behind `AcpDialect`.

mod antigravity;
mod cursor;
pub(crate) mod dialect;
mod dispatch;
mod elicitation;
pub(crate) mod generic;
mod kiro;
pub(crate) mod opencode;
mod qoder;
#[cfg(test)]
mod tests;

pub use antigravity::{antigravity_models, AntigravityDialect};
pub(crate) use antigravity::extract_created_subagent_ids as extract_agy_subagent_ids;
pub(crate) use antigravity::read_agy_subagent_log;
pub(crate) use cursor::config_params;
pub use cursor::CursorDialect;
pub use dialect::AcpDialect;
pub(crate) use dispatch::parse_available_commands;
pub use generic::GenericAcpDialect;
pub(crate) use generic::{config_effort_option, config_mode_option, config_model_option};
pub(crate) use kiro::parse_kiro_protocol_commands;
pub use kiro::KiroDialect;
pub use opencode::OpencodeDialect;
pub(crate) use opencode::{opencode_config_model_id, opencode_effort_option};
pub use qoder::QoderDialect;

use super::{AdapterCmd, JsonProc, Prompt, StartSpec};
use crate::hub::Emitter;
#[cfg(not(test))]
use dispatch::handle_with_dialect;
#[cfg(test)]
pub(crate) use dispatch::handle_with_dialect;
use elicitation::{elicit_response, PendingElicit};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use yi_proto::*;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Pending {
    Init,
    Auth,
    Session,
    /// `session/resume`: attach to an existing session without replaying history; falls back to `session/load`
    Resume,
    /// `session/load`: switch to `session/new` when the agent cannot find this session
    Load,
    Prompt,
    SetModel,
    SetConfig,
    SetEffort,
    /// Post-watch sync (`session/resume`) issued after a detached background watch completes
    PostWatchSync,
    /// Dedicated mid-turn steer RPC
    Steer,
    /// Clear buffered steers before starting a recovered fallback prompt
    SteerClear,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Seg {
    Agent,
    Thought,
    User,
}

#[derive(Default, Clone)]
pub(crate) struct ToolState {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) title: String,
    pub(crate) input: Value,
    pub(crate) diffs: Vec<FileDiff>,
    pub(crate) done: bool,
    /// Outside an active prompt, a detached background watch publishes this call
    pub(crate) detached_watch: bool,
}

/// Pure generic per-process ACP state. All provider-specific state lives inside each `AcpDialect`.
#[derive(Default)]
pub(crate) struct State {
    /// The computer use notice still has to go out with the next prompt (once per launch)
    pub(crate) desktop_notice: bool,
    /// The same for the AI browser (`yi_browser`)
    pub(crate) browser_notice: bool,
    /// The session's appended system prompt still has to go out with the next prompt (new session or changed)
    pub(crate) system_notice: Option<String>,
    /// Host personal memory L0 snapshot still to go out with the next prompt (new session or after compaction)
    pub(crate) memory_notice: Option<String>,
    /// True when this launch carries `yi_memory` (so compaction / load fallback should re-arm `memory_notice`)
    pub(crate) memory_enabled: bool,
    /// Client MCP capability instructions still to go out with the next prompt (new session or after compaction)
    pub(crate) client_mcp_notice: Option<String>,
    /// Cached Client MCP reminder for re-arming after compaction when `StartSpec` is not passed directly
    pub(crate) client_mcp_reminder: Option<String>,
    /// Compact cross-account / fallback handoff summary injected if `session/load` falls back to a fresh session
    pub(crate) account_handoff: Option<String>,
    pub(crate) next_id: u64,
    pub(crate) pending: HashMap<u64, Pending>,
    pub(crate) session_id: Option<String>,
    pub(crate) prompting: bool,
    pub(crate) queue: Vec<Prompt>,
    /// Monotonic send sequence assigned to each incoming `AdapterCmd::Send` so fallback steers,
    /// `deferred_steers`, and `queue` always preserve strict FIFO delivery order.
    pub(crate) send_seq: u64,
    /// Parallel send sequence numbers for entries in `queue` (same indices as `queue`).
    pub(crate) queue_seqs: Vec<u64>,
    /// In-flight dedicated `session/steer` requests (`rpc_id -> (send_seq, Prompt)`) for turn-end fallback
    pub(crate) steers: HashMap<u64, (u64, Prompt)>,
    /// In-flight mid-turn concurrent `session/prompt` requests for fallback on older CLIs
    pub(crate) concurrent_prompts: HashMap<u64, (u64, Prompt)>,
    /// Mid-turn sends that arrived while an approval/question prompt was open; flushed once interactions settle
    pub(crate) deferred_steers: Vec<(u64, Prompt)>,
    /// Held `TurnEnd` stop_reason while an in-flight `Pending::Steer` RPC settles at turn end
    pub(crate) deferred_turn_end: Option<Option<String>>,
    /// Latched when an older CLI rejects mid-turn steering (`-32601` or concurrent prompt error)
    pub(crate) steer_unsupported: bool,
    /// `initialize` declared support for image input
    pub(crate) image_ok: bool,
    /// `initialize` declared support for `session/resume` (attach without history replay)
    pub(crate) can_resume: bool,
    /// Model switch requested before the session was created
    pub(crate) want_model: Option<String>,
    /// Target of the `session/set_model` in flight. One at a time, so answers cannot arrive out of order
    pub(crate) switching: Option<String>,
    /// The latest pick made while a switch was in flight; sent once that one answers
    pub(crate) queued_model: Option<String>,
    /// The model the agent confirmed it is on (`session/new`, then each successful `session/set_model`)
    pub(crate) model_current: Option<String>,
    pub(crate) seg: Option<(Seg, String, String)>,
    pub(crate) seg_n: u64,
    pub(crate) tools: HashMap<String, ToolState>,
    pub(crate) perms: HashMap<String, Value>,
    /// During `session/load` / `session/resume` replay
    pub(crate) loading: bool,
    pub(crate) record_replay: bool,
    /// During replay, skip this many leading user messages, and how far the replay has got
    pub(crate) replay_skip: usize,
    pub(crate) replay_users: usize,
    pub(crate) plan_mode: Option<String>,
    /// The agent's non-plan mode when the session was created; restored when leaving plan mode
    pub(crate) base_mode: Option<String>,
    /// Current permission mode; can change during the session
    pub(crate) perm: String,
    /// The agent exposes an ACP mode for every permission mode, so each one is set with `session/set_mode`
    pub(crate) native_modes: bool,
    /// Current ACP mode id when `native_modes`
    pub(crate) native_mode: Option<String>,
    /// ACP `elicitation/create` form requests
    pub(super) elicits: HashMap<String, PendingElicit>,
    pub(crate) elicit_seq: u64,
    /// Auth method from `initialize` or `StartSpec.auth_method`
    pub(crate) auth_method: Option<String>,
    pub(crate) auth_tried: bool,
    /// This run continues an existing session (`session/load` / `session/resume`) rather than a new one
    pub(crate) resumed: bool,
    /// Active background/emulated compaction start timestamp; holds queued prompts until compaction finishes
    pub(crate) compacting: Option<i64>,
    /// The last prompt we sent was `/compact`, so the next compaction is manual
    pub(crate) compact_manual: bool,
    /// Tool call ids suppressed during muted `session/load` replay
    pub(crate) muted_tools: HashSet<String>,
    /// Canonical agent identity, working dir, and optional isolated config dir (for command/skill classification)
    #[allow(dead_code)]
    pub(crate) agent: Option<AgentId>,
    #[allow(dead_code)]
    pub(crate) tool: Option<ToolKind>,
    #[allow(dead_code)]
    pub(crate) cwd: PathBuf,
    #[allow(dead_code)]
    pub(crate) config_dir: Option<PathBuf>,
}

impl State {
    pub(crate) fn req(&mut self, kind: Pending, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        json!({"jsonrpc":"2.0","id": self.next_id, "method": method, "params": params})
    }

    pub(crate) fn next_send_seq(&mut self) -> u64 {
        self.send_seq += 1;
        self.send_seq
    }

    /// Insert a prompt into `queue` ordered by its original `send_seq`, preserving FIFO order
    /// across late-failing steers, `deferred_steers`, and newly queued prompts.
    pub(crate) fn insert_queued(&mut self, seq: u64, prompt: Prompt) {
        while self.queue_seqs.len() < self.queue.len() {
            self.queue_seqs.push(u64::MAX);
        }
        self.queue_seqs.truncate(self.queue.len());
        let pos = self
            .queue_seqs
            .iter()
            .position(|&existing| existing > seq)
            .unwrap_or(self.queue.len());
        self.queue.insert(pos, prompt);
        self.queue_seqs.insert(pos, seq);
    }

    pub(crate) fn pop_queued(&mut self) -> Option<Prompt> {
        if self.queue.is_empty() {
            return None;
        }
        if !self.queue_seqs.is_empty() {
            self.queue_seqs.remove(0);
        }
        Some(self.queue.remove(0))
    }

    pub(crate) fn clear_queue(&mut self) {
        self.queue.clear();
        self.queue_seqs.clear();
    }

    /// When replaying history that does not need recording, drop content events.
    pub(crate) fn muted(&self) -> bool {
        self.loading && (!self.record_replay || (self.replay_skip > 0 && self.replay_users <= self.replay_skip))
    }

    pub(crate) fn ready_to_prompt_with(&self, dialect: &dyn AcpDialect) -> bool {
        self.session_id.is_some()
            && !self.prompting
            && !self.loading
            && self.compacting.is_none()
            && self.steers.is_empty()
            && self.queued_model.is_none()
            && !self.pending.values().any(|p| {
                matches!(
                    p,
                    Pending::SetModel
                        | Pending::SetConfig
                        | Pending::SetEffort
                        | Pending::Steer
                        | Pending::SteerClear
                )
            })
            && dialect.can_start_prompt(self)
    }
}

/// `/compact` or `/compact <instructions>` as typed by the user.
pub fn is_compact_command(text: &str) -> bool {
    let t = text.trim();
    t == "/compact"
        || t.strip_prefix("/compact")
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// Compute incremental token/credit deltas between a previously seen per-request usage map
/// and a freshly parsed session log snapshot, updating `seen` in place.
pub(crate) fn diff_session_usage(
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
        let dcost = if u.cost_usd > prev.cost_usd {
            u.cost_usd - prev.cost_usd
        } else {
            0.0
        };
        if di > 0 || do_ > 0 || dcr > 0 || dcw > 0 || dc > 0.0 || dcost > 0.0 {
            delta.input_tokens += di;
            delta.output_tokens += do_;
            delta.cache_read_tokens += dcr;
            delta.cache_write_tokens += dcw;
            delta.credits += dc;
            delta.cost_usd += dcost;
            any = true;
        }
        seen.insert(k, u);
    }
    any.then_some(delta)
}

/// Run the shared ACP JSON-RPC event loop with a provider-specific `AcpDialect`.
pub async fn run_with_dialect(
    spec: StartSpec,
    em: Emitter,
    mut rx: mpsc::UnboundedReceiver<AdapterCmd>,
    mut dialect: Box<dyn AcpDialect>,
) {
    let args = dialect.build_args(&spec);
    let mut env = spec.env.clone();
    dialect.launch_env(&spec, &mut env);
    let display_name = dialect.display_name(&spec).to_string();
    let mut p = match JsonProc::spawn_with_env(&spec.program, &args, &spec.cwd, &env, &spec.env_unset) {
        Ok(p) => p,
        Err(e) => {
            return em.exited_coded(
                ErrorDetail::new("process.spawnFailed")
                    .param("program", display_name.as_str())
                    .param("cause", e.to_string()),
                format!("Failed to start {display_name}: {e}"),
            )
        }
    };
    let mut st = State {
        perm: spec.permission_mode.clone(),
        desktop_notice: spec
            .mcp_servers
            .iter()
            .any(|server| server["name"] == crate::mcp::DESKTOP_SERVER),
        browser_notice: spec
            .mcp_servers
            .iter()
            .any(|server| server["name"] == crate::mcp::BROWSER_SERVER),
        system_notice: super::acp_system_notice(&spec),
        memory_notice: super::acp_memory_notice(&spec),
        memory_enabled: spec.memory_prompt.is_some()
            || spec.mcp_servers.iter().any(|server| {
                server["name"] == crate::mcp::MEMORY_SERVER
                    || server["name"] == crate::mcp::CONSOLE_SERVER
            }),
        client_mcp_notice: super::acp_client_mcp_notice(&spec),
        client_mcp_reminder: super::acp_client_mcp_reminder(&spec),
        agent: spec
            .agent
            .clone()
            .or_else(|| AgentId::from_tool_kind(spec.tool, spec.acp_agent_id.as_deref())),
        tool: Some(spec.tool),
        cwd: spec.cwd.clone(),
        config_dir: spec.data_dir.clone(),
        ..Default::default()
    };
    dialect.init_state(&mut st, &spec);
    let init = st.req(
        Pending::Init,
        "initialize",
        json!({"protocolVersion":1,
               "clientCapabilities":dialect.client_capabilities(),
               "clientInfo":{"name":"yi-console","version":DAEMON_VERSION}}),
    );
    let _ = p.send(&init).await;

    let mut killed = false;
    let mut fatal: Option<(String, Option<ErrorDetail>)> = None;
    let startup_timeout_dur = dialect.startup_timeout();
    let startup_timeout = tokio::time::sleep(
        startup_timeout_dur.unwrap_or_else(|| std::time::Duration::from_secs(60)),
    );
    tokio::pin!(startup_timeout);
    loop {
        let wait_startup = startup_timeout_dur.is_some() && st.session_id.is_none();
        tokio::select! {
            _ = &mut startup_timeout, if wait_startup => {
                // Snapshot stderr before `JsonProc::finish(true)` discards it.
                let stderr = p.stderr_tail_snapshot();
                fatal = Some(dialect.on_startup_timeout(&st, &spec, &stderr, &env, &display_name));
                killed = true;
                break;
            }
            line = p.stdout.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    dialect.on_non_json_stdout(&mut st, &line);
                    continue;
                };
                match handle_with_dialect(&mut st, &spec, &v, &em, dialect.as_mut()) {
                    Ok(outs) => for out in outs { let _ = p.send(&out).await; },
                    Err(msg) => { fatal = Some((msg, None)); killed = true; break; }
                }
                if let Some(m) = next_model_with_dialect(&mut st, dialect.as_mut()) { let _ = p.send(&m).await; }
                for m in dialect.drain_outbound(&mut st) { let _ = p.send(&m).await; }
                if let Some(m) = take_queued_prompt(&mut st, &em, dialect.as_mut()) {
                    let _ = p.send(&m).await;
                }
            }
            bg = std::future::poll_fn(|cx| dialect.poll_background(cx, &mut st, &spec, &em)) => {
                for m in bg.outbound {
                    let _ = p.send(&m).await;
                }
                if bg.drain_prompt {
                    if let Some(m) = take_queued_prompt(&mut st, &em, dialect.as_mut()) {
                        let _ = p.send(&m).await;
                    }
                }
            }
            cmd = rx.recv() => match cmd {
                Some(AdapterCmd::Send(next)) => {
                    for m in handle_send_cmd_with_dialect(&mut st, &spec, &em, next, dialect.as_mut()) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::SetModel(model)) => {
                    if let Some(m) = dialect.handle_set_model(&mut st, model) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::SetModelConfig { id, value }) => {
                    if let Some(m) = dialect.on_set_model_config(&mut st, id, value) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::SetEffort(effort)) => {
                    if let Some(m) = dialect.on_set_effort(&mut st, effort) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::SetPermissionMode(mode)) => {
                    let was_plan = st.perm == "plan";
                    st.perm = mode;
                    if let Some(m) = apply_mode_with_dialect(&mut st, dialect.as_ref(), was_plan) {
                        let _ = p.send(&m).await;
                    }
                    for m in dialect.drain_outbound(&mut st) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::Interrupt) => {
                    st.deferred_steers.clear();
                    st.steers.clear();
                    st.concurrent_prompts.clear();
                    let had_deferred_end = st.deferred_turn_end.take().is_some();
                    let had_queued = !st.queue.is_empty();
                    let effect = dialect.on_interrupt_prepare(&mut st, &em);
                    for m in effect.outbound {
                        let _ = p.send(&m).await;
                    }
                    if st.prompting
                        || st.compacting.is_some()
                        || effect.had_active_state
                        || had_deferred_end
                    {
                        st.clear_queue();
                    }
                    // Close any turn that was only held open for an in-flight steer/recovery or compaction wait
                    if !effect.emitted_turn_end
                        && !st.prompting
                        && (had_deferred_end
                            || (effect.had_clearing_steer && had_queued)
                            || (st.compacting.is_some() && had_queued))
                    {
                        em.event(EventBody::TurnEnd { stop_reason: Some("cancelled".into()), model: None });
                    }
                    dialect.on_interrupt_finish(&mut st, &em);
                    if let Some(sid) = st.session_id.clone() {
                        let custom_interactions = dialect.drain_custom_interactions();
                        for (rid, rpc_id) in st.perms.drain().chain(custom_interactions.into_iter()) {
                            let _ = p.send(&json!({"jsonrpc":"2.0","id":rpc_id,
                                "result":{"outcome":{"outcome":"cancelled"}}})).await;
                            em.event(EventBody::PermissionResolved { request_id: rid, option_id: "cancelled".into(), answers: vec![] });
                        }
                        for (rid, el) in st.elicits.drain() {
                            let _ = p.send(&elicit_response(&el, "cancelled", &[])).await;
                            em.event(EventBody::PermissionResolved { request_id: rid, option_id: "cancelled".into(), answers: vec![] });
                        }
                        let _ = p.send(&json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}})).await;
                    }
                }
                Some(AdapterCmd::Permission { request_id, option_id, answers }) => {
                    let resolved = st.elicits.contains_key(&request_id)
                        || dialect.has_custom_interaction(&request_id)
                        || st.perms.contains_key(&request_id);
                    if let Some(el) = st.elicits.remove(&request_id) {
                        let _ = p.send(&elicit_response(&el, &option_id, &answers)).await;
                        let resolved_answers = if option_id == "cancelled" { vec![] } else { answers };
                        em.event(EventBody::PermissionResolved { request_id, option_id, answers: resolved_answers });
                    } else if let Some(resp) = dialect.resolve_custom_interaction(&request_id, &option_id, &answers, &em) {
                        let _ = p.send(&resp).await;
                    } else if let Some(rpc_id) = st.perms.remove(&request_id) {
                        let outcome = if option_id == "cancelled" {
                            json!({"outcome":"cancelled"})
                        } else {
                            json!({"outcome":"selected","optionId":option_id})
                        };
                        let _ = p.send(&json!({"jsonrpc":"2.0","id":rpc_id,"result":{"outcome":outcome}})).await;
                        em.event(EventBody::PermissionResolved { request_id, option_id, answers: vec![] });
                    }
                    if resolved {
                        dialect.on_approval_answered();
                        for m in drain_deferred_steers_with_dialect(&mut st, &spec, &em, dialect.as_mut()) {
                            let _ = p.send(&m).await;
                        }
                        if let Some(m) = take_queued_prompt(&mut st, &em, dialect.as_mut()) {
                            let _ = p.send(&m).await;
                        }
                    }
                }
                Some(AdapterCmd::StopTask(task)) => {
                    if let Some(m) = dialect.on_stop_task(&mut st, &em, &task) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::Kill) | None => { killed = true; break; }
                Some(_) => {}
            }
        }
    }
    dialect.on_exit_cleanup(&mut st, &em);
    flush_with_dialect(&mut st, &em, dialect.as_mut());
    let pre_exit_stderr = if dialect.capture_pre_exit_stderr(&st, killed, fatal.is_some()) {
        p.stderr_tail_snapshot()
    } else {
        vec![]
    };
    let msg = p.finish(killed).await;
    let msg = dialect.format_exit_message(
        &st,
        killed,
        fatal.is_some(),
        &pre_exit_stderr,
        &env,
        &display_name,
        msg,
    );
    match fatal {
        Some((m, Some(d))) => em.exited_coded(d, m),
        Some((m, None)) => em.exited(Some(m)),
        None => em.exited(msg),
    }
}

pub(super) fn take_queued_prompt(
    st: &mut State,
    em: &Emitter,
    dialect: &mut dyn AcpDialect,
) -> Option<Value> {
    if st.ready_to_prompt_with(dialect) {
        if let Some(next) = st.pop_queued() {
            em.status(SessionStatus::Running, None);
            return Some(prompt_with_dialect(st, em, dialect, &next));
        }
    }
    None
}

pub(super) fn has_open_interactions(st: &State, dialect: &dyn AcpDialect) -> bool {
    !st.perms.is_empty() || !st.elicits.is_empty() || dialect.has_open_interactions()
}

pub(super) fn handle_send_cmd_with_dialect(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    next: Prompt,
    dialect: &mut dyn AcpDialect,
) -> Vec<Value> {
    if !st.loading && !dialect.is_holding_replay() {
        flush_with_dialect(st, em, dialect);
    }
    if !has_open_interactions(st, dialect) {
        em.status(SessionStatus::Running, None);
    }
    let mut out = dialect.on_before_send(st);
    if let Some(m) = enqueue_or_steer_with_dialect(st, spec, em, next, dialect) {
        out.push(m);
    }
    if let Some(m) = take_queued_prompt(st, em, dialect) {
        out.push(m);
    }
    out
}

pub(super) fn enqueue_or_steer_with_dialect(
    st: &mut State,
    _spec: &StartSpec,
    em: &Emitter,
    next: Prompt,
    dialect: &mut dyn AcpDialect,
) -> Option<Value> {
    let seq = st.next_send_seq();
    enqueue_or_steer_with_seq(st, em, seq, next, dialect)
}

fn enqueue_or_steer_with_seq(
    st: &mut State,
    em: &Emitter,
    seq: u64,
    next: Prompt,
    dialect: &mut dyn AcpDialect,
) -> Option<Value> {
    let earlier_queued = !st.queue.is_empty() && st.queue_seqs.first().copied().unwrap_or(0) < seq;
    let pending_config = st.queued_model.is_some()
        || st
            .pending
            .values()
            .any(|p| matches!(p, Pending::SetModel | Pending::SetConfig | Pending::SetEffort));
    let eligible = st.prompting
        && !st.loading
        && st.session_id.is_some()
        && !st.steer_unsupported
        && st.compacting.is_none()
        && !pending_config
        && dialect.can_enqueue_steer(st)
        && !earlier_queued
        && !next.text.trim_start().starts_with('/')
        && dialect.supports_mid_turn_steer(st, &next);
    if !eligible {
        st.insert_queued(seq, next);
        return None;
    }
    if has_open_interactions(st, dialect) {
        // Race: an approval or question arrived on stdout right before this Send.
        // Hold until the user answers so we never supersede or dismiss an open prompt.
        st.deferred_steers.push((seq, next));
        return None;
    }
    let sid = st.session_id.clone().unwrap_or_default();
    dialect.send_mid_turn_steer(st, em, sid, seq, next)
}

/// Flush any mid-turn sends that raced with an approval/question prompt once all interactions settle.
pub(super) fn drain_deferred_steers_with_dialect(
    st: &mut State,
    _spec: &StartSpec,
    em: &Emitter,
    dialect: &mut dyn AcpDialect,
) -> Vec<Value> {
    if has_open_interactions(st, dialect) || st.deferred_steers.is_empty() {
        return vec![];
    }
    let mut out = vec![];
    for (seq, next) in std::mem::take(&mut st.deferred_steers) {
        if let Some(m) = enqueue_or_steer_with_seq(st, em, seq, next, dialect) {
            out.push(m);
        }
    }
    out
}

pub(crate) fn build_prompt_blocks(
    st: &mut State,
    em: &Emitter,
    p: &Prompt,
    include_notices: bool,
) -> Vec<Value> {
    let mut blocks = vec![];
    if !p.images.is_empty() {
        if st.image_ok {
            for i in &p.images {
                blocks.push(json!({"type":"image","mimeType":i.mime_type,"data":i.data}));
            }
        } else {
            em.event(EventBody::error_coded(
                ErrorDetail::new("session.imageUnsupported"),
                "This tool does not support image input; the image was not sent",
            ));
        }
    }
    // Slash commands must stay the first block for the agent to recognize them; notices wait for a real prompt
    if include_notices && !p.text.trim_start().starts_with('/') {
        if let Some(mem) = st.memory_notice.take() {
            blocks.push(json!({"type":"text","text":mem}));
        }
        if let Some(mcp_inst) = st.client_mcp_notice.take() {
            blocks.push(json!({"type":"text","text":mcp_inst}));
        }
        if let Some(notice) = st.system_notice.take() {
            blocks.push(json!({"type":"text","text":notice}));
        }
        if let Some(handoff) = st.account_handoff.take() {
            blocks.push(json!({"type":"text","text":handoff}));
        }
        if st.desktop_notice {
            st.desktop_notice = false;
            blocks.push(json!({"type":"text","text":crate::computer_use::acp_notice()}));
        }
        if st.browser_notice {
            st.browser_notice = false;
            blocks.push(json!({"type":"text","text":crate::browser::acp_notice()}));
        }
    }
    if !p.text.trim().is_empty() || blocks.is_empty() {
        blocks.push(json!({"type":"text","text":p.text}));
    }
    blocks
}

pub(super) fn prompt_with_dialect(
    st: &mut State,
    em: &Emitter,
    dialect: &mut dyn AcpDialect,
    p: &Prompt,
) -> Value {
    prompt_with_dialect_and_dir(st, em, dialect, p, None)
}

pub(super) fn prompt_with_dialect_and_dir(
    st: &mut State,
    em: &Emitter,
    dialect: &mut dyn AcpDialect,
    p: &Prompt,
    brain_dir_override: Option<&Path>,
) -> Value {
    st.prompting = true;
    st.deferred_turn_end = None;
    st.compact_manual = is_compact_command(&p.text);
    if let Some(intercepted) = dialect.on_prepare_prompt(st, em, p, brain_dir_override) {
        return intercepted;
    }
    let sid = st.session_id.clone().unwrap_or_default();
    let blocks = build_prompt_blocks(st, em, p, true);
    st.req(
        Pending::Prompt,
        "session/prompt",
        json!({"sessionId":sid,"prompt":blocks}),
    )
}

/// Of the permission modes, only read-only planning (or `native_modes`) needs the agent's cooperation via ACP mode.
pub(crate) fn apply_mode_with_dialect(
    st: &mut State,
    dialect: &dyn AcpDialect,
    was_plan: bool,
) -> Option<Value> {
    let sid = st.session_id.clone()?;
    if st.native_modes {
        let target = dialect.map_native_mode(&st.perm);
        if st.native_mode.as_deref() == Some(target) {
            return None;
        }
        let target = target.to_string();
        st.native_mode = Some(target.clone());
        return Some(st.req(
            Pending::Other,
            "session/set_mode",
            json!({"sessionId":sid,"modeId":target}),
        ));
    }
    let target = if st.perm == "plan" {
        st.plan_mode.clone()?
    } else if was_plan {
        st.base_mode.clone()?
    } else {
        return None;
    };
    Some(dialect.build_mode_set(st, &sid, &target))
}

pub(crate) fn set_model_with_dialect<D: AcpDialect + ?Sized>(
    st: &mut State,
    dialect: &mut D,
    model: &str,
) -> Value {
    let sid = st.session_id.clone().unwrap_or_default();
    st.switching = Some(model.to_string());
    dialect.on_before_set_model();
    dialect.build_model_set(st, &sid, model)
}

/// A model picked by the user: sent now, or after the switch in flight answers (only the latest pick is kept).
pub(crate) fn request_model_with_dialect<D: AcpDialect + ?Sized>(
    st: &mut State,
    dialect: &mut D,
    model: String,
) -> Option<Value> {
    if st.switching.is_some() {
        st.queued_model = Some(model);
        return None;
    }
    st.queued_model = None;
    Some(set_model_with_dialect(st, dialect, &model))
}

/// The pick that waited for the previous switch to answer.
pub(crate) fn next_model_with_dialect<D: AcpDialect + ?Sized>(
    st: &mut State,
    dialect: &mut D,
) -> Option<Value> {
    if st.switching.is_some() || st.session_id.is_none() {
        return None;
    }
    let model = st.queued_model.take()?;
    Some(set_model_with_dialect(st, dialect, &model))
}

/// Flush any buffered streaming segment without dialect filtering (used by dialects with no flush filter).
pub(crate) fn flush_plain(st: &mut State, em: &Emitter) {
    let Some((seg, id, text)) = st.seg.take() else {
        return;
    };
    if st.loading && seg == Seg::User && !text.trim().is_empty() {
        st.replay_users += 1;
    }
    if text.trim().is_empty() || st.muted() {
        return;
    }
    em.event(match seg {
        Seg::Agent => EventBody::AssistantText { id, text },
        Seg::Thought => EventBody::Thinking { id, text },
        Seg::User => EventBody::UserMessage { text, images: vec![], origin: None },
    });
}

pub(crate) fn flush_with_dialect(st: &mut State, em: &Emitter, dialect: &mut dyn AcpDialect) {
    let Some((seg, id, mut text)) = st.seg.take() else {
        return;
    };
    if st.loading && seg == Seg::User && !text.trim().is_empty() {
        st.replay_users += 1;
    }
    if text.trim().is_empty() || st.muted() {
        return;
    }
    if !st.loading && seg != Seg::User && !dialect.on_flush_segment(st, seg, &mut text) {
        return;
    }
    if seg == Seg::Agent && !st.loading {
        dialect.on_agent_reply_flushed(&text);
    }
    em.event(match seg {
        Seg::Agent => EventBody::AssistantText { id, text },
        Seg::Thought => EventBody::Thinking { id, text },
        Seg::User => EventBody::UserMessage { text, images: vec![], origin: None },
    });
}

pub(super) fn chunk_with_dialect(
    st: &mut State,
    em: &Emitter,
    dialect: &mut dyn AcpDialect,
    seg: Seg,
    text: &str,
) {
    // Live echoed `user_message_chunk` is already recorded by the hub; flush any preceding segment first.
    if seg == Seg::User && !st.loading {
        flush_with_dialect(st, em, dialect);
        dialect.on_user_chunk(text);
        return;
    }
    if !st.loading && !dialect.on_chunk_pre(st, seg, text) {
        return;
    }
    let same = matches!(&st.seg, Some((s, _, _)) if *s == seg);
    if !same {
        flush_with_dialect(st, em, dialect);
        st.seg_n += 1;
        st.seg = Some((seg, format!("{}-{}", em.session_id(), st.seg_n), String::new()));
    }
    if let Some((_, id, buf)) = st.seg.as_mut() {
        buf.push_str(text);
        if !st.loading {
            if !dialect.on_chunk_delta(seg, id, buf, em) {
                return;
            }
            match seg {
                Seg::Agent => em.event(EventBody::assistant_delta(id.clone(), text)),
                Seg::Thought => em.event(EventBody::thinking_delta(id.clone(), text)),
                Seg::User => {}
            }
        }
    }
}

pub(super) fn content_text(c: &Value) -> String {
    if let Some(t) = c["text"].as_str() {
        return t.to_string();
    }
    String::new()
}

/// Strip synthetic unified diff headers (`-- /dev/null`, `++ b/<path>`) stuffed into diff content bodies.
pub(super) fn clean_diff_texts(old: Option<&str>, new: Option<&str>) -> (Option<String>, Option<String>) {
    let is_header = |l: &str| l.starts_with("++ b/") || l.starts_with("+++ b/") || l.starts_with("+++ /");
    let old = old.filter(|o| !matches!(o.trim(), "-- /dev/null" | "--- /dev/null"));
    let new = new.map(|n| match n.split_once('\n') {
        Some((first, rest)) if old.is_none() && is_header(first) => rest,
        None if old.is_none() && is_header(n) => "",
        _ => n,
    });
    (old.map(str::to_string), new.map(str::to_string))
}

/// Recognize exact built-in gateway MCP tool names (`mcp__<server>__<tool>`, `mcp_<server>_<tool>`,
/// `<server>_<tool>`, `DeferExecuteTool`, or `<tool> (<server>)` fallback when generic).
pub(super) fn gateway_tool(name: &str, kind: Option<&str>, title: &str, input: &Value) -> Option<String> {
    let kind_low = kind.unwrap_or("").trim().to_ascii_lowercase();
    if matches!(kind_low.as_str(), "execute" | "edit" | "delete" | "move") {
        return None;
    }
    let trimmed_name = name.trim();
    let placeholder_name = trimmed_name.is_empty()
        || trimmed_name.eq_ignore_ascii_case("tool")
        || trimmed_name.eq_ignore_ascii_case("other");
    let allow_title_fallback = placeholder_name && (kind_low.is_empty() || kind_low == "other");
    let check_server = |server: &str, is_known: &dyn Fn(&str) -> bool| -> Option<String> {
        let double_prefix = format!("mcp__{server}__");
        let single_prefix = format!("mcp_{server}_");
        let bare_prefix = format!("{server}_");
        let known = |n: &str| {
            n.strip_prefix(&double_prefix)
                .or_else(|| n.strip_prefix(&single_prefix))
                .or_else(|| n.strip_prefix(&bare_prefix))
                .filter(|t| is_known(t))
                .map(|t| format!("{double_prefix}{t}"))
        };
        if let Some(n) = known(trimmed_name) {
            return Some(n);
        }
        if trimmed_name == "DeferExecuteTool" {
            if let Some(n) = input["toolName"].as_str().and_then(known) {
                return Some(n);
            }
        }
        if !allow_title_fallback {
            return None;
        }
        if let Some(n) = known(title) {
            return Some(n);
        }
        let suffix = format!(" ({server})");
        title
            .strip_suffix(&suffix)
            .filter(|t| is_known(t))
            .map(|t| format!("{double_prefix}{t}"))
    };
    crate::mcp::BUILTIN_SERVERS
        .iter()
        .find_map(|s| check_server(s.name, &s.is_known_tool))
        .or_else(|| check_server("yi_notes", &|t| matches!(t, "notes_guide" | "notes_call")))
}

/// Re-arm post-compaction / fallback notices (`memory_notice` and `client_mcp_notice`) so the next
/// ACP prompt restores host memory and Client MCP instructions after context compaction or fallback.
pub(crate) fn rearm_post_compaction_notices(
    st: &mut State,
    spec: Option<&StartSpec>,
    em: &Emitter,
) {
    if st.memory_enabled || spec.is_some_and(|s| s.memory_prompt.is_some()) {
        st.memory_notice = em
            .memory_prompt_snapshot()
            .map(|p| format!("<system-reminder>\n{p}\n</system-reminder>"))
            .or_else(|| spec.and_then(crate::adapters::acp_memory_reminder));
    }
    if let Some(notice) = spec
        .and_then(crate::adapters::acp_client_mcp_reminder)
        .or_else(|| st.client_mcp_reminder.clone())
    {
        st.client_mcp_notice = Some(notice);
    }
}

fn prepare_fallback_new_session(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    reason_unsupported: bool,
) {
    st.loading = false;
    st.record_replay = false;
    st.resumed = false;
    // Re-arm system prompt, personal memory L0 snapshot, Client MCP instructions, and conversation digest for the fresh ACP session
    st.system_notice = crate::adapters::acp_system_reminder(spec);
    rearm_post_compaction_notices(st, Some(spec), em);
    if spec.account_handoff.is_some() {
        st.account_handoff = spec.account_handoff.clone();
        em.resume_fallback();
    } else if reason_unsupported && spec.resume.is_some() {
        em.resume_fallback();
    }
    if reason_unsupported && spec.resume.is_some() {
        let agent = spec
            .acp_agent_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("ACP agent");
        let (key, msg) = if spec.account_handoff.is_some() {
            (
                "acp.resumeUnsupportedWithDigest",
                format!(
                    "{agent} does not support native session resume; started a fresh session with a summary of earlier messages."
                ),
            )
        } else {
            (
                "acp.resumeUnsupportedFresh",
                format!("{agent} does not support native session resume; started a fresh session."),
            )
        };
        em.event(EventBody::system_coded(
            ErrorDetail::new(key).param("name", agent),
            msg,
        ));
    }
}

pub(super) fn fallback_to_new_session(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    mcp_servers: Vec<Value>,
    reason_unsupported: bool,
) -> Value {
    prepare_fallback_new_session(st, spec, em, reason_unsupported);
    new_session(st, spec, mcp_servers)
}

pub(crate) fn fallback_to_new_session_with_dialect<D: AcpDialect + ?Sized>(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    mcp_servers: Vec<Value>,
    reason_unsupported: bool,
    dialect: &mut D,
) -> Value {
    prepare_fallback_new_session(st, spec, em, reason_unsupported);
    dialect.build_new_session_request(st, spec, mcp_servers)
}

pub(crate) fn resume_session(st: &mut State, spec: &StartSpec, mcp_servers: Vec<Value>, sid: &str) -> Value {
    let cwd = spec.cwd.display().to_string();
    st.loading = true;
    st.record_replay = false;
    st.replay_skip = 0;
    st.replay_users = 0;
    st.resumed = true;
    st.req(
        Pending::Resume,
        "session/resume",
        json!({"sessionId":sid,"cwd":cwd,"mcpServers":mcp_servers}),
    )
}

pub(crate) fn load_session(st: &mut State, spec: &StartSpec, mcp_servers: Vec<Value>, sid: &str) -> Value {
    let cwd = spec.cwd.display().to_string();
    st.loading = true;
    st.record_replay = spec.replay;
    st.replay_skip = spec.replay_skip;
    st.replay_users = 0;
    st.resumed = true;
    st.req(
        Pending::Load,
        "session/load",
        json!({"sessionId":sid,"cwd":cwd,"mcpServers":mcp_servers}),
    )
}

pub(crate) fn new_session(st: &mut State, spec: &StartSpec, mcp_servers: Vec<Value>) -> Value {
    let cwd = spec.cwd.display().to_string();
    st.req(
        Pending::Session,
        "session/new",
        json!({"cwd":cwd,"mcpServers":mcp_servers}),
    )
}

/// `session/load` reports the session does not exist.
pub(super) fn is_missing_session(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("no such session")
        || m.contains("unknown session")
        || (m.contains("session") && (m.contains("not found") || m.contains("does not exist")))
}

/// Models in `session/new` and `session/load` results (taking whichever of `configOptions[model]` or
/// `models.availableModels` is more complete).
pub fn parse_models(r: &Value) -> Vec<ModelOption> {
    let listed = listed_models(r);
    let options: Vec<ModelOption> = r["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o["category"] == "model" || o["id"] == "model")
        .flat_map(|o| o["options"].as_array().into_iter().flatten())
        // Grouped options hold their values one level down
        .flat_map(|v| {
            if v["options"].is_array() {
                v["options"].as_array().unwrap().clone()
            } else {
                vec![v.clone()]
            }
        })
        .filter_map(|v| {
            let id = v["value"].as_str()?.to_string();
            Some(ModelOption {
                name: v["name"].as_str().unwrap_or(&id).to_string(),
                description: v["description"].as_str().unwrap_or("").to_string(),
                resolved: String::new(),
                efforts: vec![],
                default_effort: String::new(),
                id,
            })
        })
        .collect();
    if options.len() > listed.len() {
        options
    } else {
        listed
    }
}

fn listed_models(r: &Value) -> Vec<ModelOption> {
    r["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["modelId"].as_str()?.to_string();
            Some(ModelOption {
                name: m["name"].as_str().unwrap_or(&id).to_string(),
                description: m["description"].as_str().unwrap_or("").to_string(),
                resolved: String::new(),
                efforts: vec![],
                default_effort: String::new(),
                id,
            })
        })
        .collect()
}

/// Extract non-JSON-RPC turn failure messages carried in `_meta[".../errorMessage"]`.
pub(crate) fn meta_error(r: &Value) -> Option<String> {
    let raw = r["_meta"]
        .as_object()?
        .iter()
        .find(|(k, _)| k.ends_with("errorMessage"))?
        .1
        .as_str()?;
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return Some(raw.to_string());
    };
    fn non_empty(val: &Value) -> Option<&str> {
        val.as_str().map(str::trim).filter(|s| !s.is_empty())
    }
    let msg = non_empty(&v["data"]["details"])
        .or_else(|| non_empty(&v["data"]["message"]))
        .or_else(|| non_empty(&v["data"]))
        .or_else(|| non_empty(&v["message"]))
        .unwrap_or(raw);
    Some(msg.to_string())
}

/// Extract original tool name from `_meta.<vendor>.toolName` or `_meta.*toolName`.
pub(super) fn meta_tool_name(u: &Value) -> Option<&str> {
    let m = u["_meta"].as_object()?;
    m.values().find_map(|v| v["toolName"].as_str()).or_else(|| {
        m.iter()
            .find(|(k, _)| k.ends_with("toolName"))
            .and_then(|(_, v)| v.as_str())
    })
}

pub(crate) fn is_auth_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("auth") || lower.contains("login") || msg.contains("401") || msg.contains("403")
}

/// Extract readable text from structured ACP `rawOutput` payloads, letting the active dialect
/// unwrap provider-specific text formatting.
pub(super) fn raw_output_text(v: &Value, dialect: &dyn AcpDialect) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(t) = v["text"].as_str() {
        return dialect.format_raw_output_text(t);
    }
    let mut parts = vec![];
    for k in ["stdout", "stderr"] {
        if let Some(s) = v[k].as_str().filter(|s| !s.is_empty()) {
            parts.push(s.to_string());
        }
    }
    for item in v["items"].as_array().into_iter().flatten() {
        let j = if item["Json"].is_null() {
            item
        } else {
            &item["Json"]
        };
        for k in ["stdout", "stderr"] {
            if let Some(s) = j[k].as_str().filter(|s| !s.is_empty()) {
                parts.push(s.to_string());
            }
        }
        if let Some(s) = item["Text"].as_str() {
            parts.push(s.to_string());
        }
        if parts.is_empty() {
            if let Some(s) = j["exit_status"].as_str() {
                parts.push(s.to_string());
            }
        }
    }
    if parts.is_empty() {
        if let Some(s) = v["exit_status"].as_str().filter(|s| !s.is_empty()) {
            parts.push(s.to_string());
        }
    }
    if parts.is_empty() {
        v.to_string()
    } else {
        parts.join("\n")
    }
}

/// Standard ACP `usage` in a `session/prompt` result.
pub(crate) fn prompt_usage(u: &Value) -> Option<Usage> {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    let usage = Usage {
        input_tokens: n("inputTokens"),
        output_tokens: n("outputTokens"),
        cache_read_tokens: n("cachedReadTokens"),
        cache_write_tokens: n("cachedWriteTokens"),
        ..Default::default()
    };
    (usage.input_tokens + usage.output_tokens + usage.cache_read_tokens + usage.cache_write_tokens > 0)
        .then_some(usage)
}
