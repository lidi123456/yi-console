//! ACP (Agent Client Protocol) adapter, for `cursor-agent acp`, `kiro-cli acp`, `qodercli --acp`, `codebuddy --acp`.
//! Protocol: JSON-RPC 2.0 over stdio; session/update notifications push content, session/request_permission asks for approval.

mod antigravity;
mod cursor;
mod dispatch;
mod elicitation;
pub(crate) mod generic;
mod kiro;
pub(crate) mod opencode;
mod qoder;
#[cfg(test)]
mod tests;

pub use antigravity::antigravity_models;
pub(crate) use antigravity::extract_created_subagent_ids as extract_agy_subagent_ids;
pub(crate) use antigravity::read_agy_subagent_log;
pub(crate) use cursor::config_params;
pub use cursor::is_compact_command;
pub(crate) use generic::{config_effort_option, config_mode_option, config_model_option};
pub(crate) use opencode::{opencode_config_model_id, opencode_effort_option};

use super::{qoder_tasks, AdapterCmd, JsonProc, Prompt, StartSpec};
use crate::hub::Emitter;
use crate::util::now_ms;
use antigravity::{
    agy_brain_dir, agy_last_step_tokens, antigravity_mode, apply_agy_idle_batch,
    apply_agy_prompt_bg_batch, apply_agy_watch_batch, carry_agy_watch, count_agy_transcript_steps,
    drop_agy_watch, extract_agy_history, flush_agy_pending_usage, next_effort, poll_agy_watch,
    reset_effort_to_default, run_agy_refresh, snapshot_agy_refresh, stop_agy_subagent, AgyCompact,
    AgyRefreshBatch, AgyRefreshKind, AgyReplayAction, AgyReplayGuard, AgyState, AgyWatch,
};
use cursor::{base_model, config_pending, next_config, retry_failed_model, split_compact, cursor_compact_start, CursorState};
use dispatch::handle;
use elicitation::{elicit_response, PendingElicit};
use generic::{
    filter_mcp_servers, format_auth_error, format_startup_diagnostics, next_generic_effort,
    GenericState,
};
use kiro::{kiro_discard_steers, KiroState, KiroSteer};
use opencode::{next_opencode_effort, OpencodeState};
use qoder::{qoder_interrupt_orphan_grace, qoder_orphan_settle, qoder_wake_settle, QoderState};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use tokio::sync::mpsc;
use yi_proto::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Pending {
    Init,
    Auth,
    Session,
    /// session/resume: attach to an existing Antigravity session without replaying history; falls back to session/load
    Resume,
    /// session/load: switch to session/new when the tool can't find this session
    Load,
    Prompt,
    SetModel,
    SetConfig,
    /// Antigravity's `thought_level` / OpenCode's `effort` option
    SetEffort,
    AgyResume,
    /// Dedicated mid-turn steer RPC (`session/steer` for CodeBuddy, `_session/steer` for Kiro)
    Steer,
    /// Kiro's `_session/steer/clear` before starting a recovered fallback prompt
    SteerClear,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Seg {
    Agent,
    Thought,
    User,
}

#[derive(Default, Clone)]
struct ToolState {
    name: String,
    kind: String,
    title: String,
    input: Value,
    diffs: Vec<FileDiff>,
    done: bool,
    /// Outside an Antigravity prompt, the transcript watch publishes this call
    agy_detached: bool,
}


#[derive(Default)]
pub(super) struct CodebuddyState {
    pub(super) projects_dir: Option<PathBuf>,
    pub(super) seen_usage: HashMap<String, Usage>,
    pub(super) usage_seeded: bool,
    pub(super) turn_credits: f64,
    /// ACP credits emitted early while waiting for CodeBuddy's JSONL log to flush matching records
    pub(super) acp_credited_advance: f64,
}

/// Per-process ACP adapter state, with tool-specific fields isolated into per-tool sub-structs.
#[derive(Default)]
struct State {
    qoder: QoderState,
    agy: AgyState,
    cursor: CursorState,
    kiro: KiroState,
    codebuddy: CodebuddyState,
    opencode: OpencodeState,
    generic: GenericState,
    /// The computer use notice still has to go out with the next prompt (once per launch)
    desktop_notice: bool,
    /// The same for the AI browser (yi_browser)
    browser_notice: bool,
    /// The session's appended system prompt still has to go out with the next prompt (new tool session or changed)
    system_notice: Option<String>,
    /// Host personal memory L0 snapshot still to go out with the next prompt (new tool session or after compaction)
    memory_notice: Option<String>,
    /// True when this launch carries `yi_memory` (so compaction / load fallback should re-arm `memory_notice`)
    memory_enabled: bool,
    /// Compact cross-account handoff summary injected if `session/load` fell back to a fresh ACP session
    account_handoff: Option<String>,
    next_id: u64,
    pending: HashMap<u64, Pending>,
    session_id: Option<String>,
    prompting: bool,
    queue: Vec<Prompt>,
    /// Monotonic send sequence assigned to each incoming `AdapterCmd::Send` so fallback steers,
    /// `deferred_steers`, and `queue` always preserve strict FIFO delivery order.
    send_seq: u64,
    /// Parallel send sequence numbers for entries in `queue` (same indices as `queue`).
    queue_seqs: Vec<u64>,
    /// In-flight CodeBuddy `session/steer` requests (`rpc_id -> (send_seq, Prompt)`) for fallback if the turn ended
    steers: HashMap<u64, (u64, Prompt)>,
    /// In-flight mid-turn concurrent `session/prompt` requests (Antigravity / Qoder) for fallback on older CLIs
    concurrent_prompts: HashMap<u64, (u64, Prompt)>,
    /// Mid-turn sends that arrived while an approval/question prompt was open; flushed once interactions settle
    deferred_steers: Vec<(u64, Prompt)>,
    /// Held `TurnEnd` stop_reason while an in-flight `Pending::Steer` RPC settles at turn end
    deferred_turn_end: Option<Option<String>>,
    /// Latched when an older CLI rejects mid-turn steering (`-32601` or concurrent prompt error)
    steer_unsupported: bool,
    /// initialize declared support for image input
    image_ok: bool,
    /// initialize declared support for session/resume (attach without history replay)
    can_resume: bool,
    /// Model switch requested before the session was created
    want_model: Option<String>,
    /// Target of the `session/set_model` in flight. One at a time, so answers can't arrive out of order
    switching: Option<String>,
    /// The latest pick made while a switch was in flight; sent once that one answers (earlier picks are skipped)
    queued_model: Option<String>,
    /// The model the tool confirmed it is on (`session/new`, then each successful `session/set_model`); a failed
    /// switch puts the session back on it. Cursor's parameterized sessions use `cursor.config_model` instead
    model_current: Option<String>,
    seg: Option<(Seg, String, String)>,
    seg_n: u64,
    tools: HashMap<String, ToolState>,
    perms: HashMap<String, Value>,
    /// During session/load replay
    loading: bool,
    record_replay: bool,
    /// During replay, skip this many leading user messages, and how far the replay has got
    replay_skip: usize,
    replay_users: usize,
    plan_mode: Option<String>,
    /// The tool's mode when the session was created (not the plan one); switched back to when leaving read-only planning
    base_mode: Option<String>,
    /// Current permission mode; can change during the session
    perm: String,
    /// The tool has an ACP mode for every permission mode (Antigravity), so each one is set with session/set_mode
    native_modes: bool,
    /// The tool's current ACP mode id, when `native_modes`
    native_mode: Option<String>,
    /// ACP `elicitation/create` form requests (Antigravity's `ask_question` and MCP form elicitations)
    elicits: HashMap<String, PendingElicit>,
    elicit_seq: u64,
    /// Auth methods returned by initialize. We don't call authenticate up front (cursor_login opens a browser,
    /// and with CURSOR_API_KEY set it isn't needed at all). Cursor authentication failures must be
    /// surfaced instead of starting a browser login on a headless host; other tools retry once.
    auth_method: Option<String>,
    auth_tried: bool,
    /// This run continues an existing session (session/load was sent) rather than a new one; reset to false when load fails and we fall back to a new session
    resumed: bool,
    /// Kiro compacts in the background after its /compact turn has ended, and a prompt sent meanwhile never gets
    /// an answer. Between `_kiro.dev/compaction/status` started and completed, messages wait in `queue`
    compacting: Option<i64>,
    /// The last prompt we sent was /compact, so the next compaction is manual
    compact_manual: bool,
    /// Tool call ids suppressed during muted `session/load` replay (never re-emit if flushed afterwards)
    muted_tools: HashSet<String>,
    /// Tool identity, working dir, and optional isolated config dir (for command/skill classification)
    #[allow(dead_code)]
    tool: Option<ToolKind>,
    #[allow(dead_code)]
    cwd: PathBuf,
    #[allow(dead_code)]
    config_dir: Option<PathBuf>,
}

impl State {
    fn req(&mut self, kind: Pending, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        json!({"jsonrpc":"2.0","id": self.next_id, "method": method, "params": params})
    }

    fn next_send_seq(&mut self) -> u64 {
        self.send_seq += 1;
        self.send_seq
    }

    /// Insert a prompt into `queue` ordered by its original `send_seq`, preserving FIFO order
    /// across late-failing steers, `deferred_steers`, and newly queued prompts.
    fn insert_queued(&mut self, seq: u64, prompt: Prompt) {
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

    fn pop_queued(&mut self) -> Option<Prompt> {
        if self.queue.is_empty() {
            return None;
        }
        if !self.queue_seqs.is_empty() {
            self.queue_seqs.remove(0);
        }
        Some(self.queue.remove(0))
    }

    fn clear_queue(&mut self) {
        self.queue.clear();
        self.queue_seqs.clear();
    }

    /// A turn ended: a subagent call the tool never reported as finished mustn't swallow the next turn
    fn end_subagents(&mut self) {
        self.qoder.subagents.clear();
        self.qoder.hidden.clear();
    }

    /// Answering a wakeup's approval/question means work is about to resume: reset the quiet window so a long
    /// wait for the user doesn't let the next settle tick close the turn before the tool starts output again
    fn resume_wake_after_approval(&mut self) {
        if let Some(w) = self.qoder.wake.as_mut() {
            w.last = now_ms();
            w.trailing_text = false;
        }
    }

    /// When replaying history that doesn't need recording, drop content events
    fn muted(&self) -> bool {
        self.loading && (!self.record_replay || (self.replay_skip > 0 && self.replay_users <= self.replay_skip))
    }

    fn ready_to_prompt(&self) -> bool {
        self.session_id.is_some()
            && !config_pending(self)
            && !self.prompting
            && !self.loading
            && self.compacting.is_none()
            && !self.kiro.clearing_steer
            && self.steers.is_empty()
            && self.kiro.steers.is_empty()
            && !self
                .pending
                .values()
                .any(|p| matches!(p, Pending::AgyResume | Pending::Steer | Pending::SteerClear))
            && self.agy.watch.as_ref().is_none_or(|watch| !watch.reopened)
    }
}

/// Arguments for entering ACP mode: a subcommand for Cursor and Kiro, a flag for Qoder and CodeBuddy
pub fn acp_arg(tool: ToolKind) -> &'static str {
    match tool {
        ToolKind::Qoder | ToolKind::Codebuddy => "--acp",
        _ => "acp",
    }
}

pub fn build_args(spec: &StartSpec) -> Vec<String> {
    if spec.tool == ToolKind::Acp {
        let mut a = spec.extra_args.clone();
        if spec.permission_mode == "bypass" {
            a.extend(spec.acp_bypass_args.iter().cloned());
        }
        return a;
    }
    let mut a = vec![acp_arg(spec.tool).to_string()];
    if spec.tool == ToolKind::Kiro {
        if spec.permission_mode == "bypass" {
            a.push("--trust-all-tools".into());
        }
        if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
            a.push("--model".into());
            a.push(m.clone());
        }
    }
    // Allow-all: agy never sends its subagents' approval requests over ACP, so only this flag lets them run commands
    if spec.tool == ToolKind::Antigravity && spec.permission_mode == "bypass" {
        a.push("--dangerously-skip-permissions".into());
    }
    a.extend(spec.extra_args.iter().cloned());
    if spec.tool == ToolKind::Kiro && spec.permission_mode != "bypass" {
        // Trust only the gateway servers the user turned on; their live grants still gate every call
        let has = |name: &str| spec.mcp_servers.iter().any(|server| server["name"] == name);
        let mut rules = vec![];
        if has(crate::mcp::DESKTOP_SERVER) {
            rules.extend(crate::computer_use::tool_names().map(|name| format!("@{}/{name}", crate::mcp::DESKTOP_SERVER)));
        }
        if has(crate::mcp::BROWSER_SERVER) {
            rules.extend(crate::browser::tool_names().map(|name| format!("@{}/{name}", crate::mcp::BROWSER_SERVER)));
        }
        if has(crate::mcp::MEMORY_SERVER) {
            rules.extend(crate::memory::tool_names().map(|name| format!("@{}/{name}", crate::mcp::MEMORY_SERVER)));
        }
        if has(crate::mcp::SESSION_SERVER) {
            rules.extend(crate::session_mcp::tool_names().map(|name| format!("@{}/{name}", crate::mcp::SESSION_SERVER)));
        }
        if has(crate::mcp::REVIEW_SERVER) {
            rules.extend(crate::review_mcp::tool_names().map(|name| format!("@{}/{name}", crate::mcp::REVIEW_SERVER)));
        }
        if has(crate::mcp::CONSOLE_SERVER) {
            rules.extend(crate::console_mcp::tool_names().map(|name| format!("@{}/{name}", crate::mcp::CONSOLE_SERVER)));
        }
        if spec.allow_mcp.iter().any(|m| m == "yi_notes") {
            rules.push("@yi_notes/notes_guide".into());
            rules.push("@yi_notes/notes_call".into());
        }
        if has(crate::mcp::BOT_SERVER) {
            rules.extend(crate::bot_mcp::BOT_TOOLS.iter().map(|name| format!("@{}/{name}", crate::mcp::BOT_SERVER)));
        }
        if has(crate::mcp::TASK_SERVER) {
            rules.extend(crate::bot_mcp::TASK_TOOLS.iter().map(|name| format!("@{}/{name}", crate::mcp::TASK_SERVER)));
        }
        if has(crate::mcp::EXT_MCP_SERVER) {
            rules.extend(crate::bot_mcp::EXT_MCP_TOOLS.iter().map(|name| format!("@{}/{name}", crate::mcp::EXT_MCP_SERVER)));
        }
        if !rules.is_empty() {
            let rules = rules.join(",");
            if let Some(index) = a.iter().rposition(|arg| arg == "--trust-tools" || arg.starts_with("--trust-tools=")) {
                if a[index].contains('=') { a[index].push(','); a[index].push_str(&rules); }
                else if let Some(value) = a.get_mut(index + 1) { value.push(','); value.push_str(&rules); }
            } else { a.extend(["--trust-tools".into(), rules]); }
        }
    }
    a
}

pub async fn run(spec: StartSpec, em: Emitter, mut rx: mpsc::UnboundedReceiver<AdapterCmd>) {
    let args = build_args(&spec);
    let mut env = spec.env.clone();
    if spec.tool == ToolKind::Opencode && spec.permission_mode == "bypass" {
        env.entry("OPENCODE_PERMISSION".into())
            .or_insert_with(|| r#"{"*":"allow"}"#.into());
    }
    if spec.tool == ToolKind::Acp && spec.permission_mode == "bypass" {
        for (k, v) in &spec.acp_bypass_env {
            env.insert(k.clone(), v.clone());
        }
    }
    let display_name = if spec.tool == ToolKind::Acp {
        spec.acp_agent_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| spec.acp_agent_id.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or("ACP")
    } else {
        spec.tool.as_str()
    };
    let mut p = match JsonProc::spawn_with_env(&spec.program, &args, &spec.cwd, &env, &spec.env_unset) {
        Ok(p) => p,
        Err(e) => return em.exited_coded(
            ErrorDetail::new("process.spawnFailed").param("program", display_name).param("cause", e.to_string()),
            format!("Failed to start {display_name}: {e}"),
        ),
    };
    let mut st = State {
            perm: spec.permission_mode.clone(),
            native_modes: spec.tool == ToolKind::Antigravity,
            desktop_notice: spec.mcp_servers.iter().any(|server| server["name"] == crate::mcp::DESKTOP_SERVER),
            browser_notice: spec.mcp_servers.iter().any(|server| server["name"] == crate::mcp::BROWSER_SERVER),
            system_notice: super::acp_system_notice(&spec),
            memory_notice: super::acp_memory_notice(&spec),
            memory_enabled: spec.memory_prompt.is_some()
            || spec.mcp_servers.iter().any(|server| {
                server["name"] == crate::mcp::MEMORY_SERVER
                    || server["name"] == crate::mcp::CONSOLE_SERVER
            }),
            tool: Some(spec.tool),
            cwd: spec.cwd.clone(),
            config_dir: spec.data_dir.clone(),
            agy: AgyState { enabled: spec.tool == ToolKind::Antigravity, effort: spec.effort.clone().filter(|e| !e.is_empty() && spec.tool == ToolKind::Antigravity), ..Default::default() },
            cursor: CursorState { enabled: spec.tool == ToolKind::Cursor, ..Default::default() },
            qoder: QoderState { config_dir: (spec.tool == ToolKind::Qoder).then(|| qoder_tasks::config_dir(&spec.cwd, &spec.env, &spec.env_unset)), ..Default::default() },
            opencode: OpencodeState {
                enabled: spec.tool == ToolKind::Opencode,
                effort: spec.effort.clone().filter(|e| !e.is_empty() && spec.tool == ToolKind::Opencode),
                reset_effort: spec.tool == ToolKind::Opencode
                    && spec.resume.is_some()
                    && spec.effort.as_deref().map_or(true, str::is_empty),
                ..Default::default()
            },
            generic: GenericState {
                enabled: spec.tool == ToolKind::Acp,
                effort: spec.effort.clone().filter(|e| !e.is_empty() && spec.tool == ToolKind::Acp),
                reset_effort: spec.tool == ToolKind::Acp
                    && spec.resume.is_some()
                    && spec.effort.as_deref().map_or(true, str::is_empty),
                ..Default::default()
            },
            ..Default::default()
        };
    let init = st.req(
        Pending::Init,
        "initialize",
        json!({"protocolVersion":1,
               "clientCapabilities":client_capabilities(spec.tool),
               "clientInfo":{"name":"yi-console","version":DAEMON_VERSION}}),
    );
    let _ = p.send(&init).await;

    let mut killed = false;
    let mut fatal: Option<(String, Option<ErrorDetail>)> = None;
    let mut agy_tick = tokio::time::interval(std::time::Duration::from_millis(250));
    agy_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut agy_idle_tick = tokio::time::interval(std::time::Duration::from_millis(500));
    agy_idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut agy_refresh: Option<tokio::task::JoinHandle<AgyRefreshBatch>> = None;
    let mut qoder_tick = tokio::time::interval(std::time::Duration::from_secs(1));
    qoder_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let startup_timeout = tokio::time::sleep(std::time::Duration::from_secs(60));
    tokio::pin!(startup_timeout);
    loop {
        tokio::select! {
            _ = &mut startup_timeout, if matches!(spec.tool, ToolKind::Cursor | ToolKind::Acp) && st.session_id.is_none() => {
                if spec.tool == ToolKind::Cursor {
                    fatal = Some((
                        "Cursor did not create a session within 60 seconds. Check your account sign-in and network, then try again.".into(),
                        Some(ErrorDetail::new("account.cursorStartupTimeout")),
                    ));
                } else {
                    // Snapshot stderr + non-JSON stdout before `JsonProc::finish(true)` discards stderr.
                    let stderr = p.stderr_tail_snapshot();
                    let diag = format_startup_diagnostics(&stderr, &st.generic.startup_stdout_tail, &env);
                    let (msg, detail) = match diag {
                        Some(d) => (
                            format!("{display_name} did not complete ACP handshake within 60 seconds.\n{d}"),
                            ErrorDetail::new("acp.startupTimeoutDiag")
                                .param("name", display_name)
                                .param("diagnostics", d),
                        ),
                        None => (
                            format!("{display_name} did not complete ACP handshake within 60 seconds. Check command, arguments, sign-in, and network."),
                            ErrorDetail::new("acp.startupTimeout").param("name", display_name),
                        ),
                    };
                    fatal = Some((msg, Some(detail)));
                }
                killed = true;
                break;
            }
            line = p.stdout.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    if st.generic.enabled && st.session_id.is_none() {
                        st.generic.push_startup_stdout(&line);
                    }
                    continue;
                };
                match handle(&mut st, &spec, &v, &em) {
                    Ok(outs) => for out in outs { let _ = p.send(&out).await; },
                    Err(msg) => { fatal = Some((msg, None)); killed = true; break; }
                }
                if let Some(m) = next_model(&mut st) { let _ = p.send(&m).await; }
                if let Some(m) = next_config(&mut st) { let _ = p.send(&m).await; }
                if let Some(m) = next_effort(&mut st) { let _ = p.send(&m).await; }
                if let Some(m) = next_opencode_effort(&mut st) { let _ = p.send(&m).await; }
                if let Some(m) = next_generic_effort(&mut st) { let _ = p.send(&m).await; }
                drain_queued_prompt(&mut st, &em, &mut p).await;
            }
            _ = agy_tick.tick(), if agy_refresh.is_none() && (st.agy.watch.is_some() || (st.agy.enabled && st.prompting && (!st.agy.open_bg_calls.is_empty() || !st.agy.bg_tasks.is_empty() || !st.agy.carry.bg_tasks.is_empty() || !st.agy.pending_calls.is_empty() || !st.agy.prompt_subs.is_empty() || !st.agy.carry.subs.is_empty()))) => {
                if let Some(req) = snapshot_agy_refresh(&st, false) {
                    agy_refresh = Some(tokio::task::spawn_blocking(move || run_agy_refresh(req)));
                } else if st.agy.watch.is_some() {
                    if let Some(m) = poll_agy_watch(&mut st, &spec, &em) {
                        let _ = p.send(&m).await;
                    }
                    drain_queued_prompt(&mut st, &em, &mut p).await;
                }
            }
            _ = agy_idle_tick.tick(), if agy_refresh.is_none() && st.agy.enabled && st.session_id.is_some() && !st.loading && !st.prompting && st.agy.watch.is_none() && st.queue.is_empty() => {
                if let Some(req) = snapshot_agy_refresh(&st, true) {
                    agy_refresh = Some(tokio::task::spawn_blocking(move || run_agy_refresh(req)));
                }
            }
            res = async { agy_refresh.as_mut().unwrap().await }, if agy_refresh.is_some() => {
                agy_refresh = None;
                if let Ok(batch) = res {
                    if st.session_id.as_deref() == Some(batch.parent_sid.as_str()) {
                        match batch.kind {
                            AgyRefreshKind::Watch => {
                                let (applied, req) = apply_agy_watch_batch(&mut st, &spec, &em, batch);
                                if applied {
                                    if let Some(m) = req {
                                        let _ = p.send(&m).await;
                                    }
                                    drain_queued_prompt(&mut st, &em, &mut p).await;
                                }
                            }
                            AgyRefreshKind::PromptBg => {
                                if apply_agy_prompt_bg_batch(&mut st, &em, batch) {
                                    drain_queued_prompt(&mut st, &em, &mut p).await;
                                }
                            }
                            AgyRefreshKind::Idle => {
                                if let Some(m) = apply_agy_idle_batch(&mut st, &spec, &em, batch) {
                                    let _ = p.send(&m).await;
                                }
                            }
                        }
                    }
                }
            }
            // Task notifications can wake Qoder after the ACP prompt has returned. Its task files still change.
            // Also settle Qoder <= 1.1.80 absorbed concurrent prompts whose JSON-RPC id never resolves on its own.
            _ = qoder_tick.tick(), if (st.qoder.config_dir.is_some() || st.qoder.orphan_grace.is_some()) && st.session_id.is_some() && !st.loading => {
                if let Some(dir) = &st.qoder.config_dir {
                    em.sync_qoder_plan(dir);
                }
                if qoder_orphan_settle(&mut st, &em) {
                    drain_queued_prompt(&mut st, &em, &mut p).await;
                }
                qoder_wake_settle(&mut st, &em);
            }
            cmd = rx.recv() => match cmd {
                Some(AdapterCmd::Send(next)) => {
                    if !has_open_interactions(&st) {
                        em.status(SessionStatus::Running, None);
                    }
                    if retry_failed_model(&mut st) {
                        if let Some(m) = next_config(&mut st) { let _ = p.send(&m).await; }
                    }
                    if let Some(m) = enqueue_or_steer(&mut st, &spec, &em, next) {
                        let _ = p.send(&m).await;
                    }
                    drain_queued_prompt(&mut st, &em, &mut p).await;
                }
                Some(AdapterCmd::SetModel(model)) => {
                    // Parameters chosen for the previous model don't carry over
                    st.cursor.wanted.clear();
                    st.cursor.config_queue.clear();
                    st.cursor.model_failed = None;
                    st.cursor.model_retried = false;
                    if st.agy.enabled {
                        if let Some(opt) = st.agy.models.iter().find(|m| m.id == model) {
                            if st.agy.effort.as_deref().is_some_and(|e| !opt.efforts.iter().any(|l| l == e)) {
                                st.agy.effort = None;
                            }
                        }
                    }
                    if st.session_id.is_some() {
                        if st.cursor.parameterized {
                            st.cursor.config_queue.push(("model".into(), base_model(&model).into()));
                            if let Some(m) = next_config(&mut st) { let _ = p.send(&m).await; }
                        } else if let Some(m) = request_model(&mut st, model) {
                            let _ = p.send(&m).await;
                        }
                    } else {
                        st.want_model = Some(model);
                        st.cursor.spec_params_stale = true;
                    }
                }
                Some(AdapterCmd::SetModelConfig { id, value }) => {
                    st.cursor.wanted.retain(|(k, _)| *k != id);
                    st.cursor.wanted.push((id.clone(), value.clone()));
                    st.cursor.config_queue.push((id, value));
                    if let Some(m) = next_config(&mut st) { let _ = p.send(&m).await; }
                }
                Some(AdapterCmd::SetEffort(effort)) if spec.tool == ToolKind::Antigravity => {
                    if effort.is_empty() {
                        // Back to "default": clear the override and reset the current model once if it offers a default level
                        st.agy.effort = None;
                        if let Some(m) = reset_effort_to_default(&mut st) { let _ = p.send(&m).await; }
                    } else {
                        st.agy.effort = Some(effort);
                        if let Some(m) = next_effort(&mut st) { let _ = p.send(&m).await; }
                    }
                }
                Some(AdapterCmd::SetEffort(effort)) if spec.tool == ToolKind::Opencode => {
                    if effort.is_empty() {
                        st.opencode.effort = None;
                        st.opencode.reset_effort = true;
                    } else {
                        st.opencode.effort = Some(effort);
                        st.opencode.reset_effort = false;
                    }
                    if let Some(m) = next_opencode_effort(&mut st) { let _ = p.send(&m).await; }
                }
                Some(AdapterCmd::SetEffort(effort)) if spec.tool == ToolKind::Acp => {
                    if effort.is_empty() {
                        st.generic.effort = None;
                        st.generic.reset_effort = true;
                    } else {
                        st.generic.effort = Some(effort);
                        st.generic.reset_effort = false;
                    }
                    if let Some(m) = next_generic_effort(&mut st) { let _ = p.send(&m).await; }
                }
                Some(AdapterCmd::SetPermissionMode(mode)) => {
                    let was_plan = st.perm == "plan";
                    st.perm = mode;
                    if let Some(m) = apply_mode(&mut st, was_plan) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::Interrupt) => {
                    st.deferred_steers.clear();
                    st.steers.clear();
                    st.concurrent_prompts.clear();
                    let had_deferred_end = st.deferred_turn_end.take().is_some();
                    let had_clearing_steer = std::mem::replace(&mut st.kiro.clearing_steer, false);
                    let had_queued = !st.queue.is_empty();
                    let watch_reopened = st.agy.watch.as_ref().is_some_and(|w| w.reopened);
                    let qoder_wake = st.qoder.wake.is_some();
                    let interrupted_qoder_orphan = qoder_interrupt_orphan_grace(&mut st, &em);
                    if spec.tool == ToolKind::Kiro {
                        if let Some(m) = kiro_discard_steers(&mut st) {
                            let _ = p.send(&m).await;
                        }
                    }
                    if st.prompting
                        || st.compacting.is_some()
                        || had_clearing_steer
                        || had_deferred_end
                        || watch_reopened
                        || qoder_wake
                    {
                        st.clear_queue();
                    }
                    // Close any turn that was only held open for an in-flight steer/recovery or compaction wait
                    if !interrupted_qoder_orphan
                        && !st.prompting
                        && (had_deferred_end
                            || (had_clearing_steer && had_queued)
                            || (st.compacting.is_some() && had_queued))
                    {
                        em.event(EventBody::TurnEnd { stop_reason: Some("cancelled".into()), model: None });
                    }
                    // The watch's turn is only open while the parent's wakeup runs. Interrupting that stops the parent;
                    // subagents still running stay background tasks (stopped one by one from the list)
                    if st.agy.watch.as_ref().is_some_and(|w| w.reopened) {
                        carry_agy_watch(&mut st, &em);
                        if let Some(sid) = st.session_id.as_deref() {
                            let dir = agy_brain_dir();
                            st.agy.parent_transcript.seed_stamp(&dir, sid);
                            st.agy.wake_from = st.agy.wake_from.max(count_agy_transcript_steps(&dir, sid));
                        }
                        st.agy.pending_flush = None;
                        st.prompting = false;
                        st.end_subagents();
                        let keep_watch = !st.agy.carry.is_empty() && st.session_id.is_some();
                        if keep_watch {
                            if let Some(sid) = st.session_id.clone() {
                                let steps = st.agy.wake_from;
                                let mut w = AgyWatch::new(sid, agy_brain_dir(), steps, steps, None, HashMap::new(), HashMap::new(), st.perm != "bypass");
                                w.adopt(std::mem::take(&mut st.agy.carry));
                                w.detached = true;
                                st.agy.install_watch(w);
                            }
                        }
                        em.watch_active(keep_watch);
                        em.event(EventBody::TurnEnd { stop_reason: Some("cancelled".into()), model: None });
                    }
                    // A Qoder wakeup has no prompt in flight to cancel: close the reopened turn here
                    if st.qoder.wake.take().is_some() {
                        st.end_subagents();
                        flush(&mut st, &em);
                        em.watch_active(false);
                        em.event(EventBody::TurnEnd { stop_reason: Some("cancelled".into()), model: None });
                    }
                    if let Some(sid) = st.session_id.clone() {
                        for (rid, rpc_id) in st.perms.drain().chain(st.cursor.asks.drain()) {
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
                        || st.cursor.asks.contains_key(&request_id)
                        || st.perms.contains_key(&request_id);
                    if let Some(el) = st.elicits.remove(&request_id) {
                        let _ = p.send(&elicit_response(&el, &option_id, &answers)).await;
                        let resolved_answers = if option_id == "cancelled" { vec![] } else { answers };
                        em.event(EventBody::PermissionResolved { request_id, option_id, answers: resolved_answers });
                    } else if let Some(rpc_id) = st.cursor.asks.remove(&request_id) {
                        let outcome = match option_id.as_str() {
                            QUESTION_ANSWER => json!({"outcome":"answered","answers":answers.iter()
                                .filter(|a| !a.selected.is_empty())
                                .map(|a| json!({"questionId":a.question_id,"selectedOptionIds":a.selected}))
                                .collect::<Vec<_>>()}),
                            "cancelled" => json!({"outcome":"cancelled"}),
                            _ => json!({"outcome":"skipped","reason":"User skipped questions"}),
                        };
                        let _ = p.send(&json!({"jsonrpc":"2.0","id":rpc_id,"result":{"outcome":outcome}})).await;
                        em.event(EventBody::PermissionResolved { request_id, option_id, answers });
                    } else if let Some(rpc_id) = st.perms.remove(&request_id) {
                        let outcome = if option_id == "cancelled" {
                            json!({"outcome":"cancelled"})
                        } else {
                            json!({"outcome":"selected","optionId":option_id})
                        };
                        let _ = p.send(&json!({"jsonrpc":"2.0","id":rpc_id,"result":{"outcome":outcome}})).await;
                        em.event(EventBody::PermissionResolved { request_id, option_id, answers: vec![] });
                    }
                    // Answering a wakeup's approval means work is about to resume: reset the quiet window so a long
                    // wait for the user doesn't let the next tick settle before the tool starts output again
                    if resolved {
                        st.resume_wake_after_approval();
                        for m in drain_deferred_steers(&mut st, &spec, &em) {
                            let _ = p.send(&m).await;
                        }
                        drain_queued_prompt(&mut st, &em, &mut p).await;
                    }
                }
                Some(AdapterCmd::StopTask(task)) if st.agy.enabled => {
                    // Background task ids are subagent conversation ids
                    if let Some(m) = stop_agy_subagent(&mut st, &em, &task) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::Kill) | None => { killed = true; break; }
                Some(_) => {}
            }
        }
    }
    drop_agy_watch(&mut st, &em);
    flush(&mut st, &em);
    let pre_exit_stderr = if st.generic.enabled && !killed && fatal.is_none() && st.session_id.is_none() {
        p.stderr_tail_snapshot()
    } else {
        vec![]
    };
    let mut msg = p.finish(killed).await;
    if st.generic.enabled {
        if let Some(m) = msg.as_mut() {
            *m = crate::acp_agents::scrub_secrets(m, &env);
        }
        if !killed && fatal.is_none() && st.session_id.is_none() {
            let stdout_diag = format_startup_diagnostics(
                if msg.is_some() { &[] } else { &pre_exit_stderr },
                &st.generic.startup_stdout_tail,
                &env,
            );
            if let Some(diag) = stdout_diag {
                msg = Some(match msg {
                    Some(m) => format!("{m}\n{diag}"),
                    None => format!("{display_name} exited before completing ACP handshake.\n{diag}"),
                });
            }
        }
    }
    match fatal {
        Some((m, Some(d))) => em.exited_coded(d, m),
        Some((m, None)) => em.exited(Some(m)),
        None => em.exited(msg),
    }
}

async fn drain_queued_prompt(st: &mut State, em: &Emitter, p: &mut JsonProc) -> bool {
    if st.ready_to_prompt() {
        if let Some(next) = st.pop_queued() {
            em.status(SessionStatus::Running, None);
            let m = prompt(st, em, &next);
            let _ = p.send(&m).await;
            return true;
        }
    }
    false
}

fn has_open_interactions(st: &State) -> bool {
    !st.perms.is_empty() || !st.elicits.is_empty() || !st.cursor.asks.is_empty()
}

fn tool_supports_mid_turn_steer(st: &State, spec: &StartSpec, p: &Prompt) -> bool {
    if p.text.trim_start().starts_with('/') {
        return false;
    }
    match spec.tool {
        ToolKind::Antigravity => true,
        ToolKind::Qoder => st.qoder.prompt_queueing,
        ToolKind::Codebuddy => true,
        ToolKind::Kiro => p.images.is_empty() && !p.text.trim().is_empty(),
        _ => false,
    }
}

/// Dispatch an incoming user prompt: steer mid-turn when the tool supports it and a prompt is actively
/// running with no open approval/question, hold in `deferred_steers` if a permission raced with send,
/// or push onto `st.queue` for normal turn-end delivery.
fn enqueue_or_steer(st: &mut State, spec: &StartSpec, em: &Emitter, next: Prompt) -> Option<Value> {
    let seq = st.next_send_seq();
    enqueue_or_steer_with_seq(st, spec, em, seq, next)
}

fn enqueue_or_steer_with_seq(
    st: &mut State,
    spec: &StartSpec,
    em: &Emitter,
    seq: u64,
    next: Prompt,
) -> Option<Value> {
    let earlier_queued = !st.queue.is_empty()
        && st.queue_seqs.first().copied().unwrap_or(0) < seq;
    let eligible = st.prompting
        && !st.loading
        && st.session_id.is_some()
        && !st.steer_unsupported
        && st.compacting.is_none()
        && !config_pending(st)
        && st.agy.compact.is_none()
        && st.qoder.orphan_grace.is_none()
        && !earlier_queued
        && tool_supports_mid_turn_steer(st, spec, &next);
    if !eligible {
        st.insert_queued(seq, next);
        return None;
    }
    if has_open_interactions(st) {
        // Race: an approval or question arrived on stdout right before this Send.
        // Hold until the user answers so we never supersede or dismiss an open prompt.
        st.deferred_steers.push((seq, next));
        return None;
    }
    let sid = st.session_id.clone().unwrap_or_default();
    match spec.tool {
        ToolKind::Antigravity | ToolKind::Qoder => {
            // Concurrent `session/prompt`: Antigravity yields the earlier prompt and transfers live
            // turn ownership without cancelling running tools; Qoder drains into its `inter_turn`
            // `queued_command` attachment. Do NOT reset active turn / AgyWatch / background tracking.
            st.qoder.orphan_grace = None;
            let blocks = build_prompt_blocks(st, em, &next, false);
            let req = st.req(
                Pending::Prompt,
                "session/prompt",
                json!({"sessionId": sid, "prompt": blocks}),
            );
            st.concurrent_prompts.insert(st.next_id, (seq, next));
            Some(req)
        }
        ToolKind::Codebuddy => {
            let blocks = build_prompt_blocks(st, em, &next, false);
            let req = st.req(
                Pending::Steer,
                "session/steer",
                json!({"sessionId": sid, "contentBlocks": blocks}),
            );
            st.steers.insert(st.next_id, (seq, next));
            Some(req)
        }
        ToolKind::Kiro => {
            let req = st.req(
                Pending::Steer,
                "_session/steer",
                json!({"sessionId": sid, "message": next.text}),
            );
            st.kiro.steers.push(KiroSteer {
                rpc_id: st.next_id,
                send_seq: seq,
                message_id: None,
                prompt: next,
                acked: false,
            });
            Some(req)
        }
        _ => {
            st.insert_queued(seq, next);
            None
        }
    }
}

/// Flush any mid-turn sends that raced with an approval/question prompt once all interactions settle.
fn drain_deferred_steers(st: &mut State, spec: &StartSpec, em: &Emitter) -> Vec<Value> {
    if has_open_interactions(st) || st.deferred_steers.is_empty() {
        return vec![];
    }
    let mut out = vec![];
    for (seq, next) in std::mem::take(&mut st.deferred_steers) {
        if let Some(m) = enqueue_or_steer_with_seq(st, spec, em, seq, next) {
            out.push(m);
        }
    }
    out
}

fn build_prompt_blocks(st: &mut State, em: &Emitter, p: &Prompt, include_notices: bool) -> Vec<Value> {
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
    // Slash commands must stay the first block for the tool to recognize them; the notice waits for a real prompt
    if include_notices && !p.text.trim_start().starts_with('/') {
        if let Some(mem) = st.memory_notice.take() {
            blocks.push(json!({"type":"text","text":mem}));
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

/// Cursor only exposes individual model parameters when `parameterizedModelPicker` is declared;
/// Antigravity only sends `elicitation/create` for `ask_question` when `elicitation.form` is declared.
pub fn client_capabilities(tool: ToolKind) -> Value {
    let mut caps = json!({"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false});
    if tool == ToolKind::Cursor { caps["_meta"] = json!({"parameterizedModelPicker":true}); }
    if matches!(tool, ToolKind::Antigravity | ToolKind::Acp) { caps["elicitation"] = json!({"form":{}}); }
    caps
}


fn prompt(st: &mut State, em: &Emitter, p: &Prompt) -> Value {
    let brain_dir = st.agy.enabled.then(agy_brain_dir);
    prompt_with_brain_dir(st, em, p, brain_dir.as_deref())
}

fn prompt_with_brain_dir(st: &mut State, em: &Emitter, p: &Prompt, brain_dir: Option<&std::path::Path>) -> Value {
    st.prompting = true;
    st.deferred_turn_end = None;
    st.qoder.orphan_grace = None;
    st.agy.prompt_gen = st.agy.prompt_gen.wrapping_add(1);
    // A real prompt now owns the turn: drop any reopened wakeup so it doesn't add a stray TurnEnd later
    if st.qoder.wake.take().is_some() {
        flush(st, em);
        em.watch_active(false);
        // The wake's foreground Agent / Task calls never reported a terminal status; left in `subagents` they
        // would swallow this prompt's reply and hide its tool calls. Keep `hidden` so their late updates stay filtered.
        st.qoder.subagents.clear();
    }
    st.agy.last_reply.clear();
    st.compact_manual = is_compact_command(&p.text);
    st.agy.compact = None;
    st.kiro.turn_credits = 0.0;
    st.agy.pending_calls.clear();
    st.agy.send_baselines.clear();
    st.agy.prompt_subs.clear();
    st.agy.prompt_sub_order.clear();
    st.agy.prompt_discover_open.clear();
    st.agy.open_bg_calls.clear();
    st.agy.bg_tasks.clear();
    st.agy.seen_system_steps.clear();
    // The watch can't run during a prompt (the parent's own steps would look like a wakeup): its running subagents
    // wait in agy_carry for this prompt's watch. A report arriving meanwhile is handed to this turn by agy itself
    carry_agy_watch(st, em);
    if st.agy.enabled {
        st.tools.retain(|_, tool| !tool.agy_detached);
    }
    st.agy.replay_hidden.clear();
    let unresumed = std::mem::take(&mut st.agy.carry.unresumed_items);
    let pre_steps = match (st.session_id.as_deref(), brain_dir) {
        (Some(sid), Some(dir)) if st.agy.enabled => st.agy.parent_transcript.refresh(dir, sid),
        _ => std::sync::Arc::new(vec![]),
    };
    let pre_turn_steps = if st.agy.enabled
        && (st.agy.parent_transcript.seeded
            || (st.agy.parent_transcript.stamp.is_none() && pre_steps.is_empty()))
    {
        // Transient read error on a baseline-seeded or unloaded transcript: keep known watermark instead of rewinding to 0.
        st.agy.wake_from.max(pre_steps.len())
    } else {
        pre_steps.len()
    };
    st.agy.pre_turn_steps = pre_turn_steps;
    st.agy.prompt_discover_step = pre_turn_steps;
    st.agy.wake_from = pre_turn_steps;
    if let Some(mut pf) = st.agy.pending_flush.take() {
        if let Some(usage) = flush_agy_pending_usage(&mut pf, &pre_steps, pre_steps.len()) {
            em.event(EventBody::Usage { usage });
        }
    }
    st.agy.replay = if st.agy.enabled {
        let history = if st.agy.last_streamed_steps < pre_steps.len() {
            extract_agy_history(&pre_steps[st.agy.last_streamed_steps..])
        } else {
            vec![]
        };
        AgyReplayGuard::new(&p.text, unresumed, history)
    } else {
        None
    };
    let sid = st.session_id.clone().unwrap_or_default();
    if st.cursor.enabled {
        if let Some((prior, extra)) = split_compact(&p.text) {
            return cursor_compact_start(st, em, &prior, extra);
        }
    }
    if st.agy.enabled && st.compact_manual && !pre_steps.is_empty() {
        let pre_tokens = agy_last_step_tokens(&pre_steps).or(st.agy.context_tokens);
        st.agy.compact = Some(AgyCompact { started: now_ms(), pre_tokens });
        em.event(EventBody::Compact {
            phase: "start".into(),
            trigger: Some("manual".into()),
            pre_tokens: None,
            post_tokens: None,
            duration_ms: None,
        });
    }
    let blocks = build_prompt_blocks(st, em, p, true);
    st.req(
        Pending::Prompt,
        "session/prompt",
        json!({"sessionId":sid,"prompt":blocks}),
    )
}

/// Of the permission modes, only read-only planning needs the tool's cooperation (ACP session mode); the rest we handle at approval time
fn apply_mode(st: &mut State, was_plan: bool) -> Option<Value> {
    let sid = st.session_id.clone()?;
    if st.native_modes {
        let target = antigravity_mode(&st.perm);
        if st.native_mode.as_deref() == Some(target) {
            return None;
        }
        st.native_mode = Some(target.to_string());
        return Some(st.req(Pending::Other, "session/set_mode", json!({"sessionId":sid,"modeId":target})));
    }
    let target = if st.perm == "plan" {
        st.plan_mode.clone()?
    } else if was_plan {
        st.base_mode.clone()?
    } else {
        return None;
    };
    if st.generic.enabled {
        if let Some(cid) = st.generic.mode_config_id.clone() {
            return Some(st.req(
                Pending::Other,
                "session/set_config_option",
                json!({"sessionId":sid,"configId":cid,"value":target}),
            ));
        }
    }
    Some(st.req(Pending::Other, "session/set_mode", json!({"sessionId":sid,"modeId":target})))
}


fn set_model(st: &mut State, model: &str) -> Value {
    let sid = st.session_id.clone().unwrap_or_default();
    st.switching = Some(model.to_string());
    // Clear the previous model's thinking levels so next_effort waits for the new model's configOptions
    st.agy.thought_levels.clear();
    st.agy.thought_current = None;
    if st.opencode.config_model {
        return st.req(
            Pending::SetModel,
            "session/set_config_option",
            json!({"sessionId":sid,"configId":"model","value":model}),
        );
    }
    if st.generic.enabled && st.generic.config_model {
        let cid = if st.generic.model_config_id.is_empty() {
            "model"
        } else {
            st.generic.model_config_id.as_str()
        };
        return st.req(
            Pending::SetModel,
            "session/set_config_option",
            json!({"sessionId":sid,"configId":cid,"value":model}),
        );
    }
    st.req(
        Pending::SetModel,
        "session/set_model",
        json!({"sessionId":sid,"modelId":model}),
    )
}

/// A model picked by the user: sent now, or after the switch in flight answers (only the latest pick is kept)
fn request_model(st: &mut State, model: String) -> Option<Value> {
    if st.switching.is_some() {
        st.queued_model = Some(model);
        return None;
    }
    st.queued_model = None;
    Some(set_model(st, &model))
}

/// The pick that waited for the previous switch to answer
fn next_model(st: &mut State) -> Option<Value> {
    if st.switching.is_some() || st.session_id.is_none() {
        return None;
    }
    let model = st.queued_model.take()?;
    Some(set_model(st, &model))
}


fn flush(st: &mut State, em: &Emitter) {
    let Some((seg, id, mut text)) = st.seg.take() else {
        return;
    };
    if st.loading && seg == Seg::User && !text.trim().is_empty() {
        st.replay_users += 1;
    }
    if text.trim().is_empty() || st.muted() {
        return;
    }
    if st.agy.enabled && !st.loading && seg != Seg::User {
        if let Some(guard) = st.agy.replay.as_mut() {
            match guard.consume_text(seg, &text) {
                AgyReplayAction::Drop => return,
                AgyReplayAction::StripPrefix(rest) => {
                    st.agy.replay = None;
                    text = rest;
                }
                AgyReplayAction::Pass => {
                    st.agy.replay = None;
                }
            }
        }
    }
    if seg == Seg::Agent && !st.loading {
        st.agy.last_reply = text.clone();
    }
    em.event(match seg {
        Seg::Agent => EventBody::AssistantText { id, text },
        Seg::Thought => EventBody::Thinking { id, text },
        Seg::User => EventBody::UserMessage { text, images: vec![], origin: None },
    });
}

fn chunk(st: &mut State, em: &Emitter, seg: Seg, text: &str) {
    // Antigravity echoes the prompt as user_message_chunk in a live turn too; the hub already recorded it.
    // Flush any preceding segment first so a replayed reply before the prompt echo can't concatenate with the new turn.
    if seg == Seg::User && !st.loading {
        flush(st, em);
        if st.agy.enabled {
            if let Some(guard) = st.agy.replay.as_mut() {
                if guard.on_user_chunk(text) {
                    st.agy.replay = None;
                }
            }
        }
        return;
    }
    if seg != Seg::User && !st.loading && !st.qoder.subagents.is_empty() {
        return;
    }
    // The emulated /compact's summary is handed to the next session, not shown as a reply
    if !st.loading {
        if let Some(c) = st.cursor.compact.as_mut().filter(|c| !c.replacing) {
            if seg == Seg::Agent {
                c.summary.push_str(text);
            }
            return;
        }
    }
    let same = matches!(&st.seg, Some((s, _, _)) if *s == seg);
    if !same {
        flush(st, em);
        st.seg_n += 1;
        st.seg = Some((seg, format!("{}-{}", em.session_id(), st.seg_n), String::new()));
    }
    if let Some((_, id, buf)) = st.seg.as_mut() {
        buf.push_str(text);
        if !st.loading {
            if st.agy.enabled {
                if let Some(guard) = st.agy.replay.as_mut() {
                    guard.clear_user_buf();
                    if guard.might_match_prefix(seg, buf) {
                        return;
                    }
                    // Diverged from pre-turn history: disarm guard and emit the buffered text as the first delta.
                    st.agy.replay = None;
                    match seg {
                        Seg::Agent => em.event(EventBody::assistant_delta(id.clone(), buf.clone())),
                        Seg::Thought => em.event(EventBody::thinking_delta(id.clone(), buf.clone())),
                        Seg::User => {}
                    }
                    return;
                }
            }
            match seg {
                Seg::Agent => em.event(EventBody::assistant_delta(id.clone(), text)),
                Seg::Thought => em.event(EventBody::thinking_delta(id.clone(), text)),
                Seg::User => {}
            }
        }
    }
}

fn content_text(c: &Value) -> String {
    if let Some(t) = c["text"].as_str() {
        return t.to_string();
    }
    String::new()
}

/// When cursor-agent creates a file it stuffs the diff header into the body: oldText is "-- /dev/null",
/// and the first line of newText is "++ b/<path>". Strip these and treat it as a new file.
fn clean_diff_texts(old: Option<&str>, new: Option<&str>) -> (Option<String>, Option<String>) {
    let is_header = |l: &str| l.starts_with("++ b/") || l.starts_with("+++ b/") || l.starts_with("+++ /");
    let old = old.filter(|o| !matches!(o.trim(), "-- /dev/null" | "--- /dev/null"));
    let new = new.map(|n| match n.split_once('\n') {
        Some((first, rest)) if old.is_none() && is_header(first) => rest,
        None if old.is_none() && is_header(n) => "",
        _ => n,
    });
    (old.map(str::to_string), new.map(str::to_string))
}


/// The `mcp__<server>__<tool>` name of a permission request for a built-in gateway tool (`yi_browser`, `yi_memory`,
/// `yi_session`, `yi_review`). Exact forms only, never a substring of free input or a display title on a non-MCP tool:
/// Claude/Qoder/CodeBuddy use `mcp__<server>__<tool>`, Antigravity uses `mcp_<server>_<tool>`, Qoder titles
/// `<tool> (<server>)`, and CodeBuddy wraps calls in `DeferExecuteTool` with `toolName` in the input.
fn gateway_tool(name: &str, kind: Option<&str>, title: &str, input: &Value) -> Option<String> {
    let kind_low = kind.unwrap_or("").trim().to_ascii_lowercase();
    if matches!(kind_low.as_str(), "execute" | "edit" | "delete" | "move") {
        return None;
    }
    let trimmed_name = name.trim();
    let generic_name = trimmed_name.is_empty()
        || trimmed_name.eq_ignore_ascii_case("tool")
        || trimmed_name.eq_ignore_ascii_case("other");
    let allow_title_fallback = generic_name && (kind_low.is_empty() || kind_low == "other");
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
        title.strip_suffix(&suffix).filter(|t| is_known(t)).map(|t| format!("{double_prefix}{t}"))
    };
    crate::mcp::BUILTIN_SERVERS
        .iter()
        .find_map(|s| check_server(s.name, &s.is_known_tool))
        .or_else(|| check_server("yi_notes", &|t| matches!(t, "notes_guide" | "notes_call")))
}

fn mcp_servers_for(st: &mut State, spec: &StartSpec, em: &Emitter) -> Vec<Value> {
    if st.generic.enabled {
        filter_mcp_servers(st, spec, em)
    } else {
        spec.mcp_servers.clone()
    }
}

fn fallback_to_new_session(st: &mut State, spec: &StartSpec, em: &Emitter, reason_unsupported: bool) -> Value {
    st.loading = false;
    st.resumed = false;
    // Re-arm system prompt, personal memory L0 snapshot, and conversation digest for the fresh ACP session
    st.system_notice = crate::adapters::acp_system_reminder(spec);
    if st.memory_enabled || spec.memory_prompt.is_some() {
        st.memory_notice = em
            .memory_prompt_snapshot()
            .map(|p| format!("<system-reminder>\n{p}\n</system-reminder>"))
            .or_else(|| crate::adapters::acp_memory_reminder(spec));
    }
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
                format!("{agent} does not support native session resume; started a fresh session with a summary of earlier messages."),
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
    new_session(st, spec, em)
}

fn new_or_load(st: &mut State, spec: &StartSpec, em: &Emitter) -> Value {
    match &spec.resume {
        Some(sid) if st.generic.enabled => {
            if !spec.replay && st.can_resume {
                resume_session(st, spec, em, sid)
            } else if st.generic.can_load {
                load_session(st, spec, em, sid)
            } else {
                fallback_to_new_session(st, spec, em, true)
            }
        }
        Some(sid) if (st.agy.enabled || st.opencode.enabled) && !spec.replay && st.can_resume => {
            resume_session(st, spec, em, sid)
        }
        Some(sid) => load_session(st, spec, em, sid),
        None => new_session(st, spec, em),
    }
}

fn resume_session(st: &mut State, spec: &StartSpec, em: &Emitter, sid: &str) -> Value {
    let cwd = spec.cwd.display().to_string();
    let mcp_servers = mcp_servers_for(st, spec, em);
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

fn load_session(st: &mut State, spec: &StartSpec, em: &Emitter, sid: &str) -> Value {
    let cwd = spec.cwd.display().to_string();
    let mcp_servers = mcp_servers_for(st, spec, em);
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

fn new_session(st: &mut State, spec: &StartSpec, em: &Emitter) -> Value {
    let cwd = spec.cwd.display().to_string();
    let mcp_servers = mcp_servers_for(st, spec, em);
    st.req(Pending::Session, "session/new", json!({"cwd":cwd,"mcpServers":mcp_servers}))
}


/// session/load reports the session doesn't exist (Cursor: `Session "<id>" not found`)
fn is_missing_session(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("no such session") || (m.contains("session") && (m.contains("not found") || m.contains("does not exist")))
}

/// models in the session/new and session/load results
/// Cursor fills `availableModels` from a server request of its own, and when that fails lists none or only the
/// current model; the values of its `model` option are complete, so the longer of the two is used
pub fn parse_models(r: &Value) -> Vec<ModelOption> {
    let listed = listed_models(r);
    let options: Vec<ModelOption> = r["configOptions"].as_array().into_iter().flatten()
        .filter(|o| o["category"] == "model" || o["id"] == "model")
        .flat_map(|o| o["options"].as_array().into_iter().flatten())
        // Grouped options hold their values one level down
        .flat_map(|v| if v["options"].is_array() { v["options"].as_array().unwrap().clone() } else { vec![v.clone()] })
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
    if options.len() > listed.len() { options } else { listed }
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

/// CodeBuddy turn failures don't use JSON-RPC errors: stopReason is refusal and the error goes in `_meta["codebuddy.ai/errorMessage"]` (a JSON string)
fn meta_error(r: &Value) -> Option<String> {
    let raw = r["_meta"].as_object()?.iter().find(|(k, _)| k.ends_with("errorMessage"))?.1.as_str()?;
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return Some(raw.to_string());
    };
    let msg = v["data"]["details"].as_str().or(v["message"].as_str()).unwrap_or(raw);
    Some(msg.to_string())
}

/// The tool's original tool name (Bash, Write…): Kiro and Qoder put it in `_meta.<tool>.toolName`
fn meta_tool_name(u: &Value) -> Option<&str> {
    let m = u["_meta"].as_object()?;
    m.values().find_map(|v| v["toolName"].as_str()).or_else(|| {
        m.iter().find(|(k, _)| k.ends_with("toolName")).and_then(|(_, v)| v.as_str())
    })
}

fn is_auth_error(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("auth") || lower.contains("login") || msg.contains("401") || msg.contains("403")
}

fn login_hint_with(spec: &StartSpec, auth_methods: &[String], msg: &str) -> String {
    if spec.tool == ToolKind::Acp {
        return format_auth_error(spec, auth_methods, msg);
    }
    login_hint(spec, msg)
}

fn login_hint(spec: &StartSpec, msg: &str) -> String {
    if is_auth_error(msg) {
        let cmd = match spec.tool {
            ToolKind::Cursor => "cursor-agent login",
            ToolKind::Kiro => "kiro-cli login",
            ToolKind::Qoder => "qodercli login",
            ToolKind::Codebuddy => "codebuddy (then run /login)",
            ToolKind::Antigravity => "agy acp --login",
            ToolKind::Opencode => "opencode auth login",
            _ => "the CLI login command",
        };
        format!("{msg}\nRun `{cmd}` on this machine to sign in first")
    } else {
        msg.to_string()
    }
}

/// Kiro's rawOutput looks like {"items":[{"Json":{"stdout":..,"stderr":..}}]}; extract readable text where possible
fn raw_output_text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    // CodeBuddy: {"type":"text","text":"Command: dir\nStdout: …\nStderr: …\nExit Code: 0\nSignal: (none)"}
    if let Some(t) = v["text"].as_str() {
        return codebuddy_bash_text(t).unwrap_or_else(|| t.to_string());
    }
    let mut parts = vec![];
    for item in v["items"].as_array().into_iter().flatten() {
        let j = if item["Json"].is_null() { item } else { &item["Json"] };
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
        v.to_string()
    } else {
        parts.join("\n")
    }
}

/// ACP `usage` in a session/prompt result. Antigravity's totalTokens is inputTokens + cachedReadTokens + outputTokens
/// (inputTokens excludes cache hits; outputTokens includes thinking)
fn prompt_usage(u: &Value) -> Option<Usage> {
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

/// CodeBuddy command results are a "Command / Stdout / Stderr / Exit Code / Signal" text block; keep only the output,
/// and add an "exit code: N" line when the exit code isn't 0 (the frontend marks it failed based on that)
fn codebuddy_bash_text(t: &str) -> Option<String> {
    if !t.starts_with("Command:") {
        return None;
    }
    let field = |name: &str, next: &[&str]| -> Option<String> {
        let i = t.find(&format!("\n{name}:"))? + name.len() + 2;
        let rest = &t[i..];
        let end = next.iter().filter_map(|n| rest.find(&format!("\n{n}:"))).min().unwrap_or(rest.len());
        let v = rest[..end].trim();
        (!v.is_empty() && v != "(empty)" && v != "(none)").then(|| v.to_string())
    };
    let tail = ["Stderr", "Exit Code", "Signal", "Error", "Background PIDs", "Process Group PGID"];
    let mut parts: Vec<String> = [field("Stdout", &tail), field("Stderr", &tail[1..])].into_iter().flatten().collect();
    if let Some(c) = field("Exit Code", &tail[2..]).filter(|c| c != "0") {
        parts.push(format!("exit code: {c}"));
    }
    Some(parts.join("\n"))
}

