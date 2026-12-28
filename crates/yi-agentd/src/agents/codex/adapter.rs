//! Codex adapter: `codex app-server` (JSON-RPC over stdio).
//! Approvals arrive as server→client requests (item/*/requestApproval), answered with a decision.

use crate::adapters::{AdapterCmd, JsonProc, Prompt, StartSpec};
use crate::hub::Emitter;
use yi_proto::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use tokio::sync::mpsc;

/// Request ids we sent -> purpose
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pending {
    Init,
    ExtraRoots,
    Skills,
    Thread,
    Turn,
    Steer,
    Models,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CodexSkill {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub path: String,
    pub scope: String,
}

struct PendingApproval {
    rpc_id: Value,
    method: String,
    params: Value,
    /// requestUserInput questions
    questions: Vec<Question>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    pending: HashMap<u64, Pending>,
    thread_id: Option<String>,
    turn_id: Option<String>,
    queue: Vec<Prompt>,
    /// Model switched during the session; sent with every turn/start afterwards
    model: Option<String>,
    /// Thinking level, sent with every turn/start
    effort: Option<String>,
    /// Models reported by model/list, used to omit unsupported thinking levels
    models: Vec<ModelOption>,
    /// Enabled skills reported by skills/list (sorted Repo > User > System > Admin)
    skills: Vec<CodexSkill>,
    /// Whether the initial skills/list request has finished (result or error)
    skills_loaded: bool,
    /// skills/changed arrived while a skills/list request was already in flight
    skills_dirty: bool,
    /// Permission mode switched during the session; every turn/start afterwards carries the matching approval policy and sandbox
    perm: Option<String>,
    approvals: HashMap<String, PendingApproval>,
    /// Previous cumulative tokens, used to compute increments
    last_total: Option<Value>,
    /// On thread/resume app-server replays history items; this switch decides whether to record them
    replaying: bool,
    /// This compaction is the thread/compact/start we sent (manual); otherwise Codex triggered it itself
    manual_compact: bool,
    /// Unanswered turn/steer: request id -> message. If it fails because the turn just ended, start a new turn instead
    steers: HashMap<u64, Prompt>,
    /// Failed turn/steer prompts kept in RPC-id order until all in-flight steers settle
    failed_steers: BTreeMap<u64, Prompt>,
    /// Held `TurnEnd` `stop_reason` while in-flight `turn/steer` RPCs settle at turn completion
    deferred_turn_end: Option<Option<String>>,
    /// Interrupt requested while `turn/start` was still pending (`turn_id == Some("")`); fired once real `turn_id` arrives
    pending_interrupt: bool,
    /// This run continues an existing thread (thread/resume was sent) rather than a new one; reset to false when resuming fails and we start a new one
    resumed: bool,
    /// This run attempted a native `thread/fork` from a parent session; on any failure, fall back transparently to `thread/start` with portable context
    forked: bool,
    /// Parameters for starting a new thread, reused when resuming fails and we start a new one
    thread_params: Value,
    /// Latest rateLimits from account/rateLimits/updated (Codex sends one right before a usage limit error)
    rate_limits: Value,
    /// This turn's error was usageLimitExceeded
    usage_limited: bool,
    /// Terminal error message already emitted by an `error` notification (`willRetry: false`)
    /// during the active turn, used to suppress the duplicate message in `turn/completed`.
    turn_error_emitted: Option<String>,
    /// Subagent threads (multi_agent `spawn_agent`), by thread id. app-server streams their notifications on this
    /// connection with their own threadId. Running ones are the session's background tasks
    subs: HashMap<String, SubThread>,
}

/// One subagent thread
#[derive(Default)]
struct SubThread {
    /// Id of the ToolCall that started it; its ToolResult is the subagent's reply
    spawn_call: Option<String>,
    /// Parent subagent thread id when this subagent was spawned inside another subagent
    parent_sub: Option<String>,
    /// Running turn
    turn: Option<String>,
    /// Last message of the running turn
    reply: String,
    /// Previous cumulative tokens of this thread
    last_total: Option<Value>,
    /// Name from the spawn (last segment of its agent path), shown in the background task list
    name: String,
    /// Plaintext prompt when available (omitted for encrypted MultiAgentV2 spawns)
    prompt: Option<String>,
    /// Latest tool name executed by this subagent
    activity: Option<String>,
    /// Short detail for the active tool (command / path / query)
    activity_detail: Option<String>,
    /// Cumulative tool calls executed by this subagent
    tool_uses: u64,
    /// Cumulative tokens reported by this subagent thread
    total_tokens: u64,
    /// When its running turn started (ms)
    started_at: i64,
    /// Stopped from the background task list
    stopped: bool,
}

impl State {
    fn req(&mut self, kind: Pending, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        json!({"id": self.next_id, "method": method, "params": params})
    }
}

fn policy(mode: &str) -> (&'static str, &'static str) {
    match mode {
        "bypass" => ("never", "danger-full-access"),
        // Read-only sandbox blocks writes while on-request avoids prompting on read-only commands inside it
        "plan" => ("on-request", "read-only"),
        "strict" => ("untrusted", "workspace-write"),
        // Approve on request like default, and hand auto mode to Codex's automatic reviewer (see reviewer)
        _ => ("on-request", "workspace-write"),
    }
}

/// Who handles approval requests: Codex's automatic reviewer in auto mode, the user otherwise
fn reviewer(mode: &str) -> &'static str {
    if mode == "auto" {
        "auto_review"
    } else {
        "user"
    }
}

fn effective_perm<'a>(st: &'a State, spec: &'a StartSpec) -> &'a str {
    st.perm.as_deref().unwrap_or(&spec.permission_mode)
}

fn approval_thread_id(params: &Value) -> Option<&str> {
    params["threadId"]
        .as_str()
        .or_else(|| params["conversationId"].as_str())
}

fn approval_matches_thread(a: &PendingApproval, target_sub: Option<&str>, main_thread: Option<&str>) -> bool {
    match (target_sub, main_thread, approval_thread_id(&a.params)) {
        (Some(sub), _, t) => t == Some(sub),
        (None, Some(main), Some(t)) => t == main,
        (None, _, _) => true,
    }
}

fn resolve_stale_approvals(
    st: &mut State,
    target_sub: Option<&str>,
    send_cancel: bool,
    em: &Emitter,
) -> Vec<Value> {
    let main_thread = st.thread_id.as_deref();
    let mut rids: Vec<String> = st
        .approvals
        .iter()
        .filter(|(_, a)| approval_matches_thread(a, target_sub, main_thread))
        .map(|(k, _)| k.clone())
        .collect();
    rids.sort();
    let mut out = vec![];
    for rid in rids {
        let Some(a) = st.approvals.remove(&rid) else { continue };
        if send_cancel {
            let res = if a.method == "item/tool/requestUserInput" {
                user_input_result(&a, "skip", &[])
            } else {
                approval_result(&a, "cancel")
            };
            out.push(json!({"id": a.rpc_id, "result": res}));
        }
        em.event(EventBody::PermissionResolved {
            request_id: rid,
            option_id: "cancelled".into(),
            answers: vec![],
        });
    }
    out
}

fn apply_permission_mode(st: &mut State, mode: String, em: &Emitter) -> Vec<Value> {
    let is_bypass = mode == "bypass";
    let is_accept_edits = mode == "acceptEdits";
    st.perm = Some(mode);
    if !is_bypass && !is_accept_edits {
        return vec![];
    }
    let mut rids: Vec<String> = st
        .approvals
        .iter()
        .filter(|(_, a)| {
            if a.method == "item/tool/requestUserInput" {
                return false;
            }
            if matches!(
                a.method.as_str(),
                "item/fileChange/requestApproval" | "applyPatchApproval"
            ) {
                is_bypass || is_accept_edits
            } else {
                is_bypass
            }
        })
        .map(|(k, _)| k.clone())
        .collect();
    rids.sort();
    let mut out = vec![];
    for rid in rids {
        let Some(a) = st.approvals.remove(&rid) else { continue };
        out.push(json!({"id": a.rpc_id, "result": approval_result(&a, "accept")}));
        em.event(EventBody::PermissionResolved {
            request_id: rid,
            option_id: "accept".into(),
            answers: vec![],
        });
    }
    out
}

fn quick_approval(v: &Value, method: &str, params: &Value, decision: &str) -> Value {
    let a = PendingApproval {
        rpc_id: v["id"].clone(),
        method: method.to_string(),
        params: params.clone(),
        questions: vec![],
    };
    json!({"id": v["id"], "result": approval_result(&a, decision)})
}

/// thread/start sandbox value -> turn/start sandboxPolicy.type
fn sandbox_type(s: &str) -> &'static str {
    match s {
        "danger-full-access" => "dangerFullAccess",
        "read-only" => "readOnly",
        _ => "workspaceWrite",
    }
}

/// clientInfo.name for `codex app-server`. Codex sends it as the `originator` header on every model request, and some
/// API gateways only accept Codex's own clients, so use the Codex CLI's name (403 "restricted to ... codex" otherwise)
pub const CLIENT_NAME: &str = "codex_cli_rs";

pub async fn run(spec: StartSpec, em: Emitter, mut rx: mpsc::UnboundedReceiver<AdapterCmd>) {
    let mut args = vec!["app-server".to_string()];
    args.extend(spec.extra_args.iter().cloned());
    let mut p = match JsonProc::spawn_with_env(&spec.program, &args, &spec.cwd, &spec.env, &spec.env_unset) {
        Ok(p) => p,
        Err(e) => return em.exited_coded(
            ErrorDetail::new("process.spawnFailed").param("program", "codex").param("cause", e.to_string()),
            format!("Failed to start codex: {e}"),
        ),
    };
    let mut st = State {
        effort: spec.effort.clone().filter(|e| !e.is_empty()),
        ..Default::default()
    };
    let init = st.req(
        Pending::Init,
        "initialize",
        json!({"clientInfo":{"name":CLIENT_NAME,"title":"Yi Console","version":DAEMON_VERSION},
               "capabilities":null}),
    );
    let _ = p.send(&init).await;

    let mut killed = false;
    loop {
        tokio::select! {
            line = p.stdout.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                for out in handle(&mut st, &spec, &v, &em) {
                    let _ = p.send(&out).await;
                }
                if ready_for_turn(&st) && !st.queue.is_empty() {
                    let prompt = st.queue.remove(0);
                    let m = start_turn(&mut st, &prompt);
                    let _ = p.send(&m).await;
                }
            }
            cmd = rx.recv() => match cmd {
                Some(AdapterCmd::Send(prompt)) => {
                    for m in handle_send(&mut st, &em, prompt) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::SetModel(model)) => {
                    // app-server sets the model per turn; it takes effect from the next turn/start
                    em.model(&model);
                    st.model = Some(model).filter(|m| !m.is_empty());
                    drop_unsupported_effort(&mut st, None);
                }
                Some(AdapterCmd::SetPermissionMode(mode)) => {
                    for m in apply_permission_mode(&mut st, mode, &em) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::SetEffort(e)) => {
                    st.effort = Some(e).filter(|e| !e.is_empty());
                }
                Some(AdapterCmd::Interrupt) => {
                    for m in handle_interrupt(&mut st, &em) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::StopTask(task)) => {
                    // Background task ids are subagent thread ids
                    if let Some(m) = stop_sub(&mut st, &task) {
                        let _ = p.send(&m).await;
                    }
                    for m in resolve_stale_approvals(&mut st, Some(&task), true, &em) {
                        let _ = p.send(&m).await;
                    }
                }
                Some(AdapterCmd::Permission { request_id, option_id, answers }) => {
                    if let Some(a) = st.approvals.remove(&request_id) {
                        let result = if a.method == "item/tool/requestUserInput" {
                            user_input_result(&a, &option_id, &answers)
                        } else {
                            approval_result(&a, &option_id)
                        };
                        let _ = p.send(&json!({"id": a.rpc_id, "result": result})).await;
                        em.event(EventBody::PermissionResolved { request_id, option_id, answers });
                    }
                }
                Some(AdapterCmd::Kill) | None => { killed = true; break; }
                Some(_) => {}
            }
        }
    }
    let msg = p.finish(killed).await;
    em.exited(msg);
}

fn handle_send(st: &mut State, em: &Emitter, prompt: Prompt) -> Vec<Value> {
    em.status(SessionStatus::Running, None);
    if ready_for_turn(st) {
        return vec![start_turn(st, &prompt)];
    }
    if st.queue.is_empty() && st.failed_steers.is_empty() {
        if let (Some(tid), Some(turn)) = (
            st.thread_id.clone(),
            st.turn_id
                .clone()
                .filter(|t| !t.is_empty() && !is_slash_command(&prompt.text)),
        ) {
            // Turn in progress with no earlier queued or failed prompts waiting: steer mid-turn.
            let input = input_items(st, &prompt);
            let m = st.req(
                Pending::Steer,
                "turn/steer",
                json!({"threadId": tid, "expectedTurnId": turn, "input": input}),
            );
            st.steers.insert(st.next_id, prompt);
            return vec![m];
        }
    }
    let needs_thread = st.thread_id.is_none()
        && !st
            .pending
            .values()
            .any(|k| matches!(k, Pending::Init | Pending::ExtraRoots | Pending::Thread))
        && st.thread_params.is_object();
    st.queue.push(prompt);
    if needs_thread {
        return vec![st.req(Pending::Thread, "thread/start", st.thread_params.clone())];
    }
    vec![]
}

fn flush_pending_interrupt(st: &mut State, out: &mut Vec<Value>) {
    if !st.pending_interrupt {
        return;
    }
    if let (Some(tid), Some(turn)) = (
        st.thread_id.clone(),
        st.turn_id.clone().filter(|t| !t.is_empty()),
    ) {
        st.pending_interrupt = false;
        out.push(st.req(
            Pending::Other,
            "turn/interrupt",
            json!({"threadId": tid, "turnId": turn}),
        ));
    }
}

fn flush_failed_steers_to_queue(st: &mut State) {
    if st.failed_steers.is_empty() {
        return;
    }
    let mut combined: Vec<Prompt> = std::mem::take(&mut st.failed_steers)
        .into_values()
        .collect();
    combined.extend(std::mem::take(&mut st.queue));
    st.queue = combined;
}

/// Settle turn-end state once all in-flight `turn/steer` RPCs have responded.
fn settle_post_turn_steers(st: &mut State, em: &Emitter, out: &mut Vec<Value>) {
    if !st.steers.is_empty() || st.turn_id.is_some() {
        return;
    }
    flush_failed_steers_to_queue(st);
    if ready_for_turn(st) && !st.queue.is_empty() {
        st.deferred_turn_end = None;
        let prompt = st.queue.remove(0);
        out.push(start_turn(st, &prompt));
        return;
    }
    if st.queue.is_empty() {
        if let Some(stop_reason) = st.deferred_turn_end.take() {
            em.event(EventBody::TurnEnd {
                stop_reason,
                model: None,
            });
        }
    }
}

fn handle_interrupt(st: &mut State, em: &Emitter) -> Vec<Value> {
    let mut out = Vec::new();
    st.queue.clear();
    st.steers.clear();
    st.failed_steers.clear();
    let had_deferred_end = st.deferred_turn_end.take().is_some();

    let turn_id = st.turn_id.clone();
    match turn_id.as_deref() {
        Some(turn) if !turn.is_empty() => {
            st.pending_interrupt = false;
            if let Some(tid) = st.thread_id.clone() {
                let m = st.req(
                    Pending::Other,
                    "turn/interrupt",
                    json!({"threadId": tid, "turnId": turn}),
                );
                out.push(m);
            }
        }
        Some("") => {
            // Between turn/start and turn/started: defer turn/interrupt until the real turn id arrives.
            st.pending_interrupt = true;
        }
        _ => {
            st.pending_interrupt = false;
        }
    }

    out.extend(resolve_stale_approvals(st, None, true, em));
    if had_deferred_end && st.turn_id.is_none() {
        em.event(EventBody::TurnEnd {
            stop_reason: Some("interrupted".into()),
            model: None,
        });
    }
    out
}

fn ready_for_turn(st: &State) -> bool {
    st.thread_id.is_some()
        && st.turn_id.is_none()
        && st.steers.is_empty()
        && (st.skills_loaded
            || !st
                .pending
                .values()
                .any(|k| matches!(k, Pending::ExtraRoots | Pending::Skills)))
}

/// Only the three explicit TUI-compatible `/` commands act as slash commands for Codex;
/// `/<skill-name>` prompts run as normal chat turns with `$<skill-name>` + `UserInput::Skill`.
pub fn is_slash_command(text: &str) -> bool {
    matches!(
        text.trim_start().split_whitespace().next(),
        Some("/compact" | "/review" | "/init")
    )
}

fn norm_dir_cmp(p: &Path) -> String {
    let resolved = std::fs::canonicalize(p).unwrap_or_else(|_| {
        p.parent()
            .and_then(|par| {
                std::fs::canonicalize(par)
                    .ok()
                    .map(|c| c.join(p.file_name().unwrap_or_default()))
            })
            .unwrap_or_else(|| p.to_path_buf())
    });
    norm_cwd_cmp(&resolved.to_string_lossy())
}

fn norm_cwd_cmp(p: &str) -> String {
    let stripped = p
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| p.strip_prefix(r"\\?\").unwrap_or(p).to_string());
    let mut norm = stripped.replace('\\', "/");
    while norm.len() > 1 && norm.ends_with('/') {
        norm.pop();
    }
    if cfg!(windows) || (norm.len() >= 2 && norm.as_bytes()[0].is_ascii_alphabetic() && norm.as_bytes()[1] == b':') {
        norm.to_ascii_lowercase()
    } else {
        norm
    }
}

pub(crate) fn extra_skill_roots_for_env(env: &BTreeMap<String, String>) -> Vec<String> {
    extra_skill_roots_with_home(env, &crate::paths::home())
}

fn extra_skill_roots_with_home(env: &BTreeMap<String, String>, host_home: &Path) -> Vec<String> {
    let Some(codex_home) = env.get("CODEX_HOME").filter(|s| !s.trim().is_empty()) else {
        return vec![];
    };
    let host_skills = host_home.join(".codex").join("skills");
    if !host_skills.is_dir() {
        return vec![];
    }
    if norm_dir_cmp(&Path::new(codex_home).join("skills")) == norm_dir_cmp(&host_skills) {
        return vec![];
    }
    vec![host_skills.display().to_string()]
}

fn skill_scope_rank(scope: &str) -> u8 {
    match scope {
        "repo" => 0,
        "user" => 1,
        "system" => 2,
        "admin" => 3,
        _ => 4,
    }
}

pub(crate) fn parse_skills(r: &Value, cwd: &str) -> Vec<CodexSkill> {
    let Some(entries) = r["data"].as_array() else {
        return vec![];
    };
    let target = norm_cwd_cmp(cwd);
    let entry = entries
        .iter()
        .find(|e| e["cwd"].as_str().is_some_and(|c| norm_cwd_cmp(c) == target))
        .or_else(|| entries.first());
    let Some(entry) = entry else {
        return vec![];
    };
    let mut skills: Vec<CodexSkill> = entry["skills"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["enabled"].as_bool().unwrap_or(true))
        .filter_map(|s| {
            let name = s["name"].as_str()?.trim();
            if name.is_empty() {
                return None;
            }
            let raw_desc = s["interface"]["shortDescription"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .or_else(|| {
                    s["shortDescription"]
                        .as_str()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                })
                .or_else(|| {
                    s["description"]
                        .as_str()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                })
                .unwrap_or("");
            Some(CodexSkill {
                name: name.to_string(),
                display_name: s["interface"]["displayName"]
                    .as_str()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string(),
                description: crate::util::truncate(raw_desc, 200),
                path: s["path"].as_str().unwrap_or("").trim().to_string(),
                scope: s["scope"].as_str().unwrap_or("").trim().to_string(),
            })
        })
        .collect();
    skills.sort_by(|a, b| {
        (
            skill_scope_rank(&a.scope),
            a.name.to_ascii_lowercase(),
            &a.path,
        )
            .cmp(&(
                skill_scope_rank(&b.scope),
                b.name.to_ascii_lowercase(),
                &b.path,
            ))
    });
    let mut seen = HashSet::new();
    skills.retain(|s| seen.insert(s.name.clone()));
    skills
}

pub(crate) fn merge_commands(skills: &[CodexSkill]) -> Vec<SlashCommand> {
    let mut list = slash_commands();
    let mut seen: HashSet<String> = list.iter().map(|c| c.name.clone()).collect();
    for s in skills {
        if !seen.insert(s.name.clone()) {
            continue;
        }
        list.push(SlashCommand {
            name: s.name.clone(),
            description: s.description.clone(),
            hint: String::new(),
            kind: Some("skill".into()),
            display_name: (!s.display_name.is_empty()).then(|| s.display_name.clone()),
            scope: (!s.scope.is_empty()).then(|| s.scope.clone()),
        });
    }
    list
}

fn emit_commands(st: &State, em: &Emitter) {
    em.commands(merge_commands(&st.skills));
}

fn match_prefix_block_end(trimmed: &str) -> Option<usize> {
    crate::util::match_leading_tagged_block_end(trimmed, crate::util::SYSTEM_WRAPPER_TAGS)
        .or_else(|| crate::util::match_leading_tagged_block_end(trimmed, crate::util::OWNER_SYNC_TAGS))
}

fn handoff_body_start(text: &str) -> usize {
    let mut pos = 0;
    loop {
        let rest = &text[pos..];
        let ws = rest.len() - rest.trim_start().len();
        let trimmed = &rest[ws..];
        let Some(end) = match_prefix_block_end(trimmed) else {
            break;
        };
        pos += ws + end;
    }
    let rest = &text[pos..];
    pos + (rest.len() - rest.trim_start().len())
}

fn is_skill_mention_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')
}

fn prepare_skill_inputs(text: &str, skills: &[CodexSkill]) -> (String, Vec<Value>) {
    let mut rewritten = text.to_string();
    let mut selected = Vec::new();
    let mut seen_paths = HashSet::new();
    let body_start = handoff_body_start(&rewritten);
    if body_start >= rewritten.len() || skills.is_empty() {
        return (rewritten, selected);
    }

    let body = &rewritten[body_start..];
    if body.starts_with('/') {
        let first_tok = body.split_whitespace().next().unwrap_or("");
        let cmd = &first_tok[1..];
        if !matches!(cmd, "compact" | "review" | "init") {
            if let Some(skill) = skills.iter().find(|s| s.name == cmd) {
                rewritten.replace_range(body_start..body_start + 1, "$");
                if !skill.path.is_empty() && seen_paths.insert(skill.path.clone()) {
                    selected.push(json!({"type":"skill","name":skill.name,"path":skill.path}));
                }
            }
        }
    }

    let scan = &rewritten[body_start..];
    let mut idx = 0;
    while idx < scan.len() {
        let Some(rel) = scan[idx..].find('$') else {
            break;
        };
        let dollar_idx = idx + rel;
        let preceded_by_ident = scan[..dollar_idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after = &scan[dollar_idx + 1..];
        let token_len = after
            .char_indices()
            .take_while(|(_, c)| is_skill_mention_char(*c))
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        if !preceded_by_ident && token_len > 0 {
            let token = &after[..token_len];
            let matched = skills.iter().find(|s| s.name == token).or_else(|| {
                let trimmed = token.trim_end_matches(['.', ':']);
                (!trimmed.is_empty() && trimmed != token)
                    .then(|| skills.iter().find(|s| s.name == trimmed))
                    .flatten()
            });
            if let Some(skill) = matched {
                if !skill.path.is_empty() && seen_paths.insert(skill.path.clone()) {
                    selected.push(json!({"type":"skill","name":skill.name,"path":skill.path}));
                }
            }
            idx = dollar_idx + 1 + token_len;
        } else {
            idx = dollar_idx + 1;
        }
    }

    (rewritten, selected)
}

fn input_items(st: &State, p: &Prompt) -> Vec<Value> {
    let mut items = vec![];
    let (rewritten, skill_items) = prepare_skill_inputs(&p.text, &st.skills);
    if !rewritten.trim().is_empty() {
        items.push(json!({"type":"text","text":rewritten,"text_elements":[]}));
    }
    for i in &p.images {
        items.push(json!({"type":"localImage","path":i.path.display().to_string()}));
    }
    items.extend(skill_items);
    items
}

/// The / commands in the Codex terminal are implemented by the TUI and app-server doesn't recognize them; the common ones are wired up here
pub fn slash_commands() -> Vec<SlashCommand> {
    let c = |name: &str, description: &str, hint: &str| SlashCommand {
        name: name.into(),
        description: description.into(),
        hint: hint.into(),
        kind: None,
        display_name: None,
        scope: None,
    };
    vec![
        c("review", "Code review: uncommitted changes by default", "[branch <name> | commit <sha> | instructions]"),
        c("init", "Generate AGENTS.md for this repository", ""),
        c("compact", "Compact conversation context", ""),
    ]
}

const INIT_PROMPT: &str = "Generate an AGENTS.md file for this repository as a project guide for AI coding assistants and new contributors. \
Inspect the directory layout, build scripts, and existing docs first, then document: project structure and module map, build/test/run commands, \
code style and naming conventions, testing conventions, commit/PR conventions, and important gotchas. Keep it concise and concrete (around 200-400 words); \
if AGENTS.md already exists, extend it in place rather than rewriting from scratch.";

/// /review argument -> review/start target
fn review_target(arg: &str) -> Value {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return json!({"type":"uncommittedChanges"});
    }
    let (head, rest) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed, ""));
    let rest = rest.trim();
    match head.to_ascii_lowercase().as_str() {
        "branch" | "--branch" | "-b" | "base" if !rest.is_empty() => {
            json!({"type":"baseBranch","branch":rest})
        }
        "commit" | "--commit" | "-c" if !rest.is_empty() => {
            json!({"type":"commit","sha":rest})
        }
        _ if rest.is_empty()
            && (7..=40).contains(&trimmed.len())
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            json!({"type":"commit","sha":trimmed})
        }
        _ => json!({"type":"custom","instructions":trimmed}),
    }
}

fn start_turn(st: &mut State, prompt: &Prompt) -> Value {
    let tid = st.thread_id.clone().unwrap_or_default();
    // Reserve the slot first, so another message arriving before turn/started doesn't start a second turn
    st.turn_id = Some(String::new());
    st.turn_error_emitted = None;
    st.pending_interrupt = false;
    let text = prompt.text.trim();
    let (cmd, arg) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    match cmd {
        "/compact" => {
            st.manual_compact = true;
            return st.req(Pending::Turn, "thread/compact/start", json!({"threadId":tid}));
        }
        "/review" => {
            return st.req(Pending::Turn, "review/start",
                json!({"threadId":tid,"target":review_target(arg.trim()),"delivery":"inline"}))
        }
        "/init" => {
            let p = Prompt { text: format!("{INIT_PROMPT}\n{}", arg.trim()).trim().to_string(), images: vec![] };
            return start_turn_with(st, tid, &p);
        }
        _ => {}
    }
    start_turn_with(st, tid, prompt)
}

fn drop_unsupported_effort(st: &mut State, fallback_model: Option<&str>) {
    let Some(effort) = st.effort.as_deref() else { return };
    let Some(model) = st.model.as_deref().or(fallback_model).filter(|m| !m.is_empty()) else { return };
    if let Some(opt) = st.models.iter().find(|m| m.id == model) {
        if !opt.efforts.iter().any(|e| e == effort) {
            st.effort = None;
        }
    }
}

fn start_turn_with(st: &mut State, tid: String, prompt: &Prompt) -> Value {
    let mut params = json!({"threadId":tid,"input":input_items(st, prompt)});
    if let Some(m) = &st.model {
        params["model"] = json!(m);
    }
    if let Some(e) = &st.effort {
        params["effort"] = json!(e);
    }
    if let Some(mode) = &st.perm {
        let (approval, sandbox) = policy(mode);
        params["approvalPolicy"] = json!(approval);
        params["sandboxPolicy"] = json!({ "type": sandbox_type(sandbox) });
        params["approvalsReviewer"] = json!(reviewer(mode));
    }
    st.req(Pending::Turn, "turn/start", params)
}

/// model/list result
pub fn parse_models(r: &Value) -> Vec<ModelOption> {
    r["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| !m["hidden"].as_bool().unwrap_or(false))
        .filter_map(|m| {
            let id = m["model"].as_str().or(m["id"].as_str())?.to_string();
            Some(ModelOption {
                name: m["displayName"].as_str().unwrap_or(&id).to_string(),
                description: m["description"].as_str().unwrap_or("").to_string(),
                resolved: String::new(),
                efforts: m["supportedReasoningEfforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e["reasoningEffort"].as_str().map(String::from))
                    .collect(),
                default_effort: m["defaultReasoningEffort"].as_str().unwrap_or("").to_string(),
                id,
            })
        })
        .collect()
}

/// requestUserInput answer: {answers: {question id: {answers: [option labels or free text]}}}; empty when skipped
fn user_input_result(a: &PendingApproval, option_id: &str, answers: &[QuestionAnswer]) -> Value {
    let mut map = serde_json::Map::new();
    if option_id == QUESTION_ANSWER {
        for q in &a.questions {
            let Some(ans) = answers.iter().find(|x| x.question_id == q.id) else { continue };
            let mut list: Vec<String> = ans
                .selected
                .iter()
                .map(|id| q.options.iter().find(|o| &o.id == id).map(|o| o.label.clone()).unwrap_or_else(|| id.clone()))
                .collect();
            if !ans.text.trim().is_empty() {
                list.push(ans.text.trim().to_string());
            }
            if !list.is_empty() {
                map.insert(q.id.clone(), json!({ "answers": list }));
            }
        }
    }
    json!({ "answers": map })
}

fn user_input_questions(params: &Value) -> Vec<Question> {
    params["questions"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|q| {
                    let options: Vec<QuestionOption> = q["options"]
                        .as_array()
                        .map(|o| {
                            o.iter()
                                .filter_map(|o| {
                                    let label = o["label"].as_str()?.to_string();
                                    Some(QuestionOption {
                                        id: label.clone(),
                                        label,
                                        description: o["description"].as_str().unwrap_or("").to_string(),
                                        label_key: None,
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Question {
                        id: q["id"].as_str().unwrap_or("").to_string(),
                        header: q["header"].as_str().unwrap_or("").to_string(),
                        question: q["question"].as_str().unwrap_or("").to_string(),
                        // Questions without options can only be answered with free text
                        allow_other: q["isOther"].as_bool().unwrap_or(false) || options.is_empty(),
                        options,
                        multi_select: false,
                        secret: q["isSecret"].as_bool().unwrap_or(false),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn approval_result(a: &PendingApproval, option_id: &str) -> Value {
    if a.method == "item/permissions/requestApproval" {
        return match option_id {
            "accept" | "acceptForSession" => json!({
                "permissions": a.params["permissions"],
                "scope": if option_id == "accept" { "turn" } else { "session" }
            }),
            _ => json!({"permissions": {}, "scope": "turn"}),
        };
    }
    if a.method == "execCommandApproval" || a.method == "applyPatchApproval" {
        // Values from the older protocol
        let d = match option_id {
            "accept" => "approved",
            "acceptForSession" => "approved_for_session",
            "cancel" => "abort",
            _ => "denied",
        };
        return json!({ "decision": d });
    }
    json!({ "decision": option_id })
}

/// thread/resume can't find the thread record (rollout)
fn is_missing_thread(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("no rollout found") || (m.contains("thread") && m.contains("not found"))
}

/// thread/resume rejected because the rollout uses another model_provider (e.g. `openai` vs custom API Key provider)
fn is_provider_mismatch(err: &Value, msg: &str) -> bool {
    err["data"]["type"].as_str() == Some("modelProviderMismatch")
        || (msg.contains("This chat uses ") && msg.contains("current provider is"))
}

fn build_thread_request(st: &mut State, spec: &StartSpec) -> Value {
    let mut params = st.thread_params.clone();
    if let Some(tid) = &spec.resume {
        params["threadId"] = json!(tid);
        if spec.fork_session {
            st.forked = true;
            st.replaying = false;
            st.req(Pending::Thread, "thread/fork", params)
        } else {
            st.resumed = true;
            st.replaying = spec.replay;
            st.req(Pending::Thread, "thread/resume", params)
        }
    } else {
        st.req(Pending::Thread, "thread/start", params)
    }
}

fn finish_extra_roots(st: &mut State, spec: &StartSpec) -> Vec<Value> {
    vec![
        st.req(
            Pending::Skills,
            "skills/list",
            json!({"cwds":[spec.cwd.display().to_string()],"forceReload":true}),
        ),
        build_thread_request(st, spec),
    ]
}

fn handle(st: &mut State, spec: &StartSpec, v: &Value, em: &Emitter) -> Vec<Value> {
    let mut out = vec![];
    // 1) Responses to our requests
    if let (Some(id), None) = (v["id"].as_u64(), v.get("method")) {
        let kind = st.pending.remove(&id).unwrap_or(Pending::Other);
        let steer = st.steers.remove(&id);
        if kind == Pending::Steer || steer.is_some() {
            if let (Some(prompt), Some(_)) = (steer, v.get("error")) {
                // The turn ended just as we tried to steer: preserve order and run it as the next turn.
                st.failed_steers.insert(id, prompt);
            }
            settle_post_turn_steers(st, em, &mut out);
            return out;
        }
        if let Some(err) = v.get("error") {
            // Older versions lack model/list; don't show that as an error
            if kind == Pending::Models {
                return out;
            }
            if kind == Pending::ExtraRoots {
                out.extend(finish_extra_roots(st, spec));
                return out;
            }
            if kind == Pending::Skills {
                let first_load = !std::mem::replace(&mut st.skills_loaded, true);
                st.skills_dirty = false;
                emit_commands(st, em);
                if first_load && st.thread_id.is_some() && st.turn_id.is_none() && st.queue.is_empty() {
                    em.status(SessionStatus::Idle, None);
                }
                return out;
            }
            let msg = err["message"].as_str().unwrap_or("Codex returned an error").to_string();
            // Native side-chat fork failed (e.g. older Codex without thread/fork, archived/missing rollout, or provider mismatch):
            // fall back transparently to a fresh thread carrying the full portable side-chat digest.
            if kind == Pending::Thread && st.forked {
                st.forked = false;
                st.resumed = false;
                st.replaying = false;
                em.fork_fallback(None);
                let mut params = st.thread_params.clone();
                if let Some(handoff) = spec.fork_fallback_handoff.as_deref().filter(|s| !s.is_empty()) {
                    let existing = params["developerInstructions"].as_str().unwrap_or("");
                    let combined = if existing.is_empty() {
                        handoff.to_string()
                    } else {
                        format!("{existing}\n\n{handoff}")
                    };
                    params["developerInstructions"] = json!(combined);
                }
                out.push(st.req(Pending::Thread, "thread/start", params));
                return out;
            }
            // If a thread was opened but no message was ever sent, Codex doesn't write a rollout file, so it can't be resumed once the process is gone (just created or just /clear-ed).
            // The old thread had no content anyway, so just start a new one; same if provider mismatch prevented native resume.
            if kind == Pending::Thread && st.resumed && (is_missing_thread(&msg) || is_provider_mismatch(err, &msg)) {
                st.resumed = false;
                st.replaying = false;
                em.resume_fallback();
                let mut params = st.thread_params.clone();
                if let Some(handoff) = spec.account_handoff.as_deref().filter(|s| !s.is_empty()) {
                    let existing = params["developerInstructions"].as_str().unwrap_or("");
                    let combined = if existing.is_empty() {
                        handoff.to_string()
                    } else {
                        format!("{existing}\n\n{handoff}")
                    };
                    params["developerInstructions"] = json!(combined);
                }
                out.push(st.req(Pending::Thread, "thread/start", params));
                return out;
            }
            em.event(EventBody::error(msg.clone()));
            if kind == Pending::Thread {
                let had_turn = !st.queue.is_empty() || st.turn_id.take().is_some();
                st.queue.clear();
                st.steers.clear();
                st.failed_steers.clear();
                st.deferred_turn_end = None;
                st.pending_interrupt = false;
                st.turn_error_emitted = None;
                if had_turn {
                    em.event(EventBody::TurnEnd {
                        stop_reason: Some("error".into()),
                        model: None,
                    });
                } else {
                    em.status(SessionStatus::Idle, None);
                }
                return out;
            }
            if kind == Pending::Turn {
                if is_usage_limit(&err["data"]) || crate::adapters::is_usage_limit_text(&msg) {
                    em.event(crate::adapters::limit_hit(limit_reset(&st.rate_limits), None));
                    st.queue.clear();
                }
                st.turn_id = None;
                st.manual_compact = false;
                st.pending_interrupt = false;
                st.steers.clear();
                st.failed_steers.clear();
                st.deferred_turn_end = None;
                st.turn_error_emitted = None;
                em.event(EventBody::TurnEnd {
                    stop_reason: Some("error".into()),
                    model: None,
                });
            }
            return out;
        }
        match kind {
            Pending::Init => {
                out.push(json!({"method":"initialized"}));
                out.push(st.req(Pending::Models, "model/list", json!({})));
                let mode = effective_perm(st, spec);
                let (approval, sandbox) = policy(mode);
                let mut params = json!({
                    "cwd": spec.cwd.display().to_string(),
                    "approvalPolicy": approval,
                    "sandbox": sandbox,
                });
                if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
                    params["model"] = json!(m);
                }
                // Overrides developer_instructions in config.toml
                params["developerInstructions"] = json!(crate::adapters::system_text(spec));
                // Only sent for auto; older Codex versions don't have this field
                if mode == "auto" {
                    params["approvalsReviewer"] = json!("auto_review");
                }
                st.thread_params = params;
                let extra_roots = extra_skill_roots_for_env(&spec.env);
                if extra_roots.is_empty() {
                    out.push(st.req(
                        Pending::Skills,
                        "skills/list",
                        json!({"cwds":[spec.cwd.display().to_string()]}),
                    ));
                    out.push(build_thread_request(st, spec));
                } else {
                    // Register host ~/.codex/skills before thread/start and skills/list so isolated CODEX_HOME sees them
                    out.push(st.req(
                        Pending::ExtraRoots,
                        "skills/extraRoots/set",
                        json!({"extraRoots": extra_roots}),
                    ));
                }
            }
            Pending::ExtraRoots => {
                out.extend(finish_extra_roots(st, spec));
            }
            Pending::Skills => {
                st.skills = parse_skills(&v["result"], &spec.cwd.display().to_string());
                let first_load = !std::mem::replace(&mut st.skills_loaded, true);
                emit_commands(st, em);
                if std::mem::take(&mut st.skills_dirty) {
                    out.push(st.req(
                        Pending::Skills,
                        "skills/list",
                        json!({"cwds":[spec.cwd.display().to_string()],"forceReload":true}),
                    ));
                }
                if first_load && st.thread_id.is_some() && st.turn_id.is_none() && st.queue.is_empty() {
                    em.status(SessionStatus::Idle, None);
                }
            }
            Pending::Thread => {
                let th = &v["result"]["thread"];
                if let Some(tid) = th["id"].as_str() {
                    st.thread_id = Some(tid.to_string());
                    em.external_id(tid);
                }
                if let Some(m) = v["result"]["model"].as_str() {
                    em.model(m);
                }
                if st.replaying {
                    // Subagent thread -> spawn call, to close the call when the history says the subagent finished
                    let mut spawned: HashMap<String, String> = HashMap::new();
                    for turn in th["turns"].as_array().into_iter().flatten() {
                        for item in turn["items"].as_array().into_iter().flatten() {
                            for (child, call) in spawned_threads(item) {
                                spawned.insert(child, call);
                            }
                            if item["type"] == "subAgentActivity" && item["kind"] != "started" {
                                if let Some(call) = item["agentThreadId"].as_str().and_then(|t| spawned.remove(t)) {
                                    em.event(EventBody::ToolResult {
                                        id: call,
                                        output: String::new(),
                                        is_error: item["kind"] == "interrupted",
                                    });
                                }
                            }
                            for ev in item_events(item, true) {
                                em.event(ev);
                            }
                        }
                    }
                }
                st.replaying = false;
                let skills_ready = st.skills_loaded
                    || !st
                        .pending
                        .values()
                        .any(|k| matches!(k, Pending::ExtraRoots | Pending::Skills));
                if skills_ready {
                    emit_commands(st, em);
                    if st.queue.is_empty() {
                        em.status(SessionStatus::Idle, None);
                    }
                }
            }
            Pending::Turn => {
                if let Some(t) = v["result"]["turn"]["id"]
                    .as_str()
                    .or_else(|| v["result"]["turnId"].as_str())
                    .filter(|t| !t.is_empty())
                {
                    st.turn_id = Some(t.to_string());
                    flush_pending_interrupt(st, &mut out);
                }
            }
            Pending::Steer => {}
            Pending::Models => {
                let models = parse_models(&v["result"]);
                st.models = models.clone();
                drop_unsupported_effort(st, spec.model.as_deref());
                em.models(models);
            }
            Pending::Other => {}
        }
        return out;
    }

    let method = v["method"].as_str().unwrap_or("");
    let params = &v["params"];

    // 2) Requests from the server (with an id)
    if !v["id"].is_null() {
        let rid = v["id"].to_string();
        let perm = effective_perm(st, spec);
        let auto_accept_all = perm == "bypass";
        match method {
            "item/commandExecution/requestApproval" | "execCommandApproval" => {
                let cmd = params["command"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| {
                        params["command"].as_array().map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                    })
                    .unwrap_or_default();
                if auto_accept_all {
                    out.push(quick_approval(v, method, params, "accept"));
                    return out;
                }
                let reason = params["reason"].as_str().unwrap_or("");
                let (title, title_detail) = if reason.is_empty() {
                    (
                        format!("Run command: {cmd}"),
                        Some(ErrorDetail::new("perm.runCommand").param("cmd", cmd.clone())),
                    )
                } else {
                    (
                        format!("Run command: {cmd} ({reason})"),
                        Some(ErrorDetail::new("perm.runCommandReason").param("cmd", cmd.clone()).param("reason", reason)),
                    )
                };
                ask(st, em, v, method, rid, "shell", title, title_detail, codex_options(true));
            }
            "item/fileChange/requestApproval" | "applyPatchApproval"
                if auto_accept_all || perm == "acceptEdits" =>
            {
                // Bypass or accept-edits mode: file edits are allowed right away
                out.push(quick_approval(v, method, params, "accept"));
            }
            "item/fileChange/requestApproval" | "applyPatchApproval" => {
                let reason = params["reason"].as_str().unwrap_or("");
                let (title, title_detail) = if reason.is_empty() {
                    ("Modify files".to_string(), Some(ErrorDetail::new("perm.modifyFiles")))
                } else {
                    (
                        format!("Modify files ({reason})"),
                        Some(ErrorDetail::new("perm.modifyFilesReason").param("reason", reason)),
                    )
                };
                ask(
                    st,
                    em,
                    v,
                    method,
                    rid,
                    "apply_patch",
                    title,
                    title_detail,
                    codex_options(true),
                );
            }
            "item/permissions/requestApproval" if auto_accept_all => {
                out.push(quick_approval(v, method, params, "accept"));
            }
            "item/permissions/requestApproval" => {
                let (title, title_detail) = match params["reason"].as_str().filter(|r| !r.is_empty()) {
                    Some(reason) => (reason.to_string(), None),
                    None => (
                        "Request additional permissions".to_string(),
                        Some(ErrorDetail::new("perm.additionalPermissions")),
                    ),
                };
                ask(
                    st,
                    em,
                    v,
                    method,
                    rid,
                    "permissions",
                    title,
                    title_detail,
                    codex_options(true),
                );
            }
            "mcpServer/elicitation/request" => {
                out.push(json!({"id": v["id"], "result": {"action":"decline","content":null,"_meta":null}}));
            }
            "item/tool/requestUserInput" => {
                let questions = user_input_questions(params);
                st.approvals.insert(
                    rid.clone(),
                    PendingApproval {
                        rpc_id: v["id"].clone(),
                        method: method.to_string(),
                        params: params.clone(),
                        questions: questions.clone(),
                    },
                );
                em.event(EventBody::PermissionRequest {
                    request_id: rid,
                    tool_name: "request_user_input".into(),
                    title: "Codex has a question for you".into(),
                    title_detail: Some(ErrorDetail::new("question.promptTitle").param("name", "Codex")),
                    input: params.clone(),
                    options: crate::adapters::question_options(),
                    questions,
                });
            }
            _ => {
                out.push(json!({"id": v["id"], "error": {"code": -32601, "message": "not supported by yi-console"}}));
            }
        }
        return out;
    }

    // 3) Notifications
    if method == "serverRequest/resolved" {
        let rid = params["requestId"].to_string();
        if st.approvals.remove(&rid).is_some() {
            em.event(EventBody::PermissionResolved {
                request_id: rid,
                option_id: "cancelled".into(),
                answers: vec![],
            });
        }
        return out;
    }
    if let Some(sub) = sub_thread(st, params) {
        sub_notification(st, &sub, method, params, em);
        return out;
    }
    match method {
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if let (Some(id), Some(d)) = (params["itemId"].as_str(), params["delta"].as_str()) {
                em.event(EventBody::thinking_delta(id, d));
            }
        }
        "item/agentMessage/delta" => {
            if let (Some(id), Some(d)) = (params["itemId"].as_str(), params["delta"].as_str()) {
                em.event(EventBody::assistant_delta(id, d));
            }
        }
        "item/started" => {
            if params["item"]["type"] == "contextCompaction" {
                em.event(EventBody::Compact {
                    phase: "start".into(),
                    trigger: None,
                    pre_tokens: None,
                    post_tokens: None,
                    duration_ms: None,
                });
            }
            register_spawns(st, &params["item"], None, em);
            for ev in item_events(&params["item"], false) {
                if matches!(ev, EventBody::ToolCall { .. }) {
                    em.event(ev);
                }
            }
        }
        "item/completed" => {
            let item = &params["item"];
            register_spawns(st, item, None, em);
            // Commands/patches already emitted a ToolCall at item/started; only the result is needed here, and a patch's diff is taken from completion
            let started_already = matches!(
                item["type"].as_str(),
                Some("commandExecution") | Some("mcpToolCall") | Some("collabAgentToolCall") | Some("subAgentActivity")
            );
            let manual = item["type"] == "contextCompaction" && std::mem::take(&mut st.manual_compact);
            for mut ev in item_events(item, false) {
                if started_already && matches!(ev, EventBody::ToolCall { .. }) {
                    continue;
                }
                if let EventBody::Compact { trigger, .. } = &mut ev {
                    *trigger = Some(if manual { "manual" } else { "auto" }.into());
                }
                em.event(ev);
            }
        }
        "turn/started" => {
            st.usage_limited = false;
            st.turn_error_emitted = None;
            if let Some(t) = params["turn"]["id"]
                .as_str()
                .or_else(|| params["turnId"].as_str())
                .filter(|t| !t.is_empty())
            {
                st.turn_id = Some(t.to_string());
                flush_pending_interrupt(st, &mut out);
            }
            em.status(SessionStatus::Running, None);
        }
        "turn/completed" => {
            st.turn_id = None;
            st.manual_compact = false;
            st.pending_interrupt = false;
            let emitted_err = st.turn_error_emitted.take();
            let turn = &params["turn"];
            let mut hit_limit = false;
            if turn["status"] == "failed" {
                let msg = turn["error"]["message"].as_str().unwrap_or("");
                if !msg.is_empty() && emitted_err.as_deref() != Some(msg) {
                    em.event(EventBody::error(msg));
                }
                if std::mem::take(&mut st.usage_limited) || is_usage_limit(&turn["error"]) || crate::adapters::is_usage_limit_text(msg) {
                    hit_limit = true;
                    em.event(crate::adapters::limit_hit(limit_reset(&st.rate_limits), None));
                }
            }
            resolve_stale_approvals(st, None, false, em);
            let stop_reason = turn["status"].as_str().map(str::to_string);
            let aborted = stop_reason.as_deref() == Some("interrupted") || hit_limit;
            if aborted {
                st.queue.clear();
                st.steers.clear();
                st.failed_steers.clear();
                st.deferred_turn_end = None;
                // Subagents still running carry on as background tasks
                em.event(EventBody::TurnEnd {
                    stop_reason,
                    model: None,
                });
            } else if !st.steers.is_empty() {
                st.deferred_turn_end = Some(stop_reason);
            } else {
                flush_failed_steers_to_queue(st);
                if ready_for_turn(st) && !st.queue.is_empty() {
                    st.deferred_turn_end = None;
                    let prompt = st.queue.remove(0);
                    out.push(start_turn(st, &prompt));
                } else {
                    // Subagents still running carry on as background tasks
                    em.event(EventBody::TurnEnd {
                        stop_reason,
                        model: None,
                    });
                }
            }
        }
        "turn/plan/updated" => {
            let entries = params["plan"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| PlanEntry {
                    content: s["step"].as_str().unwrap_or("").to_string(),
                    status: match s["status"].as_str().unwrap_or("") {
                        "inProgress" => "in_progress",
                        "completed" => "completed",
                        _ => "pending",
                    }
                    .to_string(),
                })
                .collect();
            em.event(EventBody::Plan { entries, session_scoped: false });
        }
        "thread/tokenUsage/updated" => {
            let tu = &params["tokenUsage"];
            if let Some(win) = tu["modelContextWindow"].as_f64().filter(|w| *w > 0.0) {
                let last = &tu["last"];
                let used = last["totalTokens"].as_f64().unwrap_or_else(|| {
                    last["inputTokens"].as_f64().unwrap_or(0.0) + last["outputTokens"].as_f64().unwrap_or(0.0)
                });
                em.context(used / win * 100.0);
            }
            let total = params["tokenUsage"]["total"].clone();
            let prev = st.last_total.replace(total.clone());
            // Before any new turn on resume/fork, the first update is the historical total; once a turn is active, use `last`.
            if prev.is_none() && (st.resumed || st.forked) {
                if st.turn_id.is_none() {
                    return out;
                }
                if let Some(usage) = usage_from_snapshot(&tu["last"]).or_else(|| {
                    usage_delta_with_last(&total, None, &tu["last"]).and_then(|e| match e {
                        EventBody::Usage { usage } => Some(usage),
                        _ => None,
                    })
                }) {
                    em.event(EventBody::Usage { usage });
                }
                return out;
            }
            if let Some(ev) = usage_delta_with_last(&total, prev.as_ref(), &tu["last"]) {
                em.event(ev);
            }
        }
        "account/rateLimits/updated" => st.rate_limits = params["rateLimits"].clone(),
        "error" => {
            let will_retry = params["willRetry"].as_bool().unwrap_or(false);
            if is_usage_limit(&params["error"]) && !will_retry {
                st.usage_limited = true;
            }
            if will_retry {
                let (log_detail, ui_cause) = codex_retry_error_text(&params["error"]);
                crate::warn!(
                    "codex session {} transient error (retrying): {log_detail}",
                    em.session_id()
                );
                if let Some(cause) = ui_cause {
                    em.event(EventBody::system_coded(
                        ErrorDetail::new("session.retrying").param("cause", cause.clone()),
                        format!("Temporary error, retrying: {cause}"),
                    ));
                } else {
                    em.event(EventBody::system_coded(
                        ErrorDetail::new("session.retryingGeneric"),
                        "Temporary error occurred, retrying…",
                    ));
                }
            } else if let Some(m) = params["error"]["message"].as_str().filter(|m| !m.is_empty()) {
                if st.turn_id.is_some() {
                    st.turn_error_emitted = Some(m.to_string());
                }
                em.event(EventBody::error(m));
            }
        }
        "thread/name/updated" => {
            if let Some(n) = params["name"].as_str().or(params["threadName"].as_str()) {
                em.title_if_empty(n);
            }
        }
        "skills/changed" => {
            if st.pending.values().any(|k| matches!(k, Pending::ExtraRoots)) {
                // Pending::ExtraRoots already follows up with skills/list forceReload: true
            } else if st.pending.values().any(|k| matches!(k, Pending::Skills)) {
                st.skills_dirty = true;
            } else {
                out.push(st.req(
                    Pending::Skills,
                    "skills/list",
                    json!({"cwds":[spec.cwd.display().to_string()],"forceReload":true}),
                ));
            }
        }
        _ => {}
    }
    out
}

fn usage_from_snapshot(v: &Value) -> Option<Usage> {
    if !v.is_object() {
        return None;
    }
    let g = |k: &str| v[k].as_u64().unwrap_or(0);
    let raw_in = g("inputTokens");
    let cached = g("cachedInputTokens").min(raw_in);
    let usage = Usage {
        input_tokens: raw_in.saturating_sub(cached),
        output_tokens: g("outputTokens"),
        cache_read_tokens: cached,
        cache_write_tokens: g("cacheWriteInputTokens"),
        cost_usd: 0.0,
        credits: 0.0,
    };
    (usage.input_tokens + usage.output_tokens + usage.cache_read_tokens + usage.cache_write_tokens > 0)
        .then_some(usage)
}

/// Usage event for the increase from `prev` to `total` (cumulative thread totals), falling back to `last` on reset
fn usage_delta_with_last(total: &Value, prev: Option<&Value>, last: &Value) -> Option<EventBody> {
    let g = |v: &Value, k: &str| v[k].as_u64().unwrap_or(0);
    if let Some(p) = prev {
        let reset = g(total, "inputTokens") < g(p, "inputTokens")
            || g(total, "outputTokens") < g(p, "outputTokens");
        if reset {
            return usage_from_snapshot(last)
                .or_else(|| usage_from_snapshot(total))
                .map(|usage| EventBody::Usage { usage });
        }
    }
    let d = |k: &str| g(total, k).saturating_sub(prev.map(|p| g(p, k)).unwrap_or(0));
    let d_in = d("inputTokens");
    let cached = d("cachedInputTokens").min(d_in);
    let usage = Usage {
        input_tokens: d_in.saturating_sub(cached),
        output_tokens: d("outputTokens"),
        cache_read_tokens: cached,
        cache_write_tokens: d("cacheWriteInputTokens"),
        cost_usd: 0.0,
        credits: 0.0,
    };
    (usage.input_tokens + usage.output_tokens + usage.cache_read_tokens + usage.cache_write_tokens > 0)
        .then_some(EventBody::Usage { usage })
}

/// The notification's thread when it is a subagent's rather than the main thread's
fn sub_thread(st: &State, params: &Value) -> Option<String> {
    let t = params["threadId"].as_str()?;
    let main = st.thread_id.as_deref()?;
    (t != main).then(|| t.to_string())
}

/// Subagent threads an item starts, with the id of the ToolCall that stands for each.
/// multi_agent reports a spawn as `subAgentActivity` (kind started, call id as item id);
/// a `collabAgentToolCall` spawnAgent names them in receiverThreadIds
fn spawned_threads(item: &Value) -> Vec<(String, String)> {
    let id = item["id"].as_str().unwrap_or("").to_string();
    match item["type"].as_str() {
        Some("subAgentActivity") if item["kind"] == "started" => {
            item["agentThreadId"].as_str().map(|t| vec![(t.to_string(), id)]).unwrap_or_default()
        }
        Some("collabAgentToolCall") if item["tool"] == "spawnAgent" => item["receiverThreadIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(|t| (t.to_string(), id.clone())))
            .collect(),
        _ => vec![],
    }
}

fn register_spawns(st: &mut State, item: &Value, parent_sub: Option<&str>, em: &Emitter) {
    let prompt = item["prompt"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let mut running_renamed = false;
    for (child, call) in spawned_threads(item) {
        let mut meta_name: Option<String> = None;
        let mut meta_prompt: Option<String> = None;
        {
            let s = st.subs.entry(child.clone()).or_default();
            s.spawn_call.get_or_insert(call);
            if s.parent_sub.is_none() {
                s.parent_sub = parent_sub.map(str::to_string);
            }
            if s.name.is_empty() {
                let parsed = item["agentPath"].as_str().and_then(|p| p.rsplit('/').next()).unwrap_or("").to_string();
                if !parsed.is_empty() {
                    s.name = parsed.clone();
                    meta_name = Some(parsed);
                    if s.turn.is_some() {
                        running_renamed = true;
                    }
                }
            }
            if s.prompt.is_none() && prompt.is_some() {
                s.prompt = prompt.clone();
                meta_prompt = prompt.clone();
            }
        }
        if meta_name.is_some() || meta_prompt.is_some() {
            em.subagent_meta(&child, |rec| {
                if let Some(ref name) = meta_name {
                    if rec.description.is_empty() || rec.description == child {
                        rec.description = name.clone();
                    }
                }
                if rec.prompt.is_none() && meta_prompt.is_some() {
                    rec.prompt = meta_prompt.clone();
                }
            });
        }
    }
    if running_renamed {
        publish_tasks(st, em);
    }
}

/// A subagent thread's notification. Its activity (tools, thinking, intermediate text, plans) is buffered in the
/// session's read-only subagent inspector rather than flooding the main timeline; its last message answers the
/// parent's spawn call and its tokens count toward session usage.
fn sub_notification(st: &mut State, sub: &str, method: &str, params: &Value, em: &Emitter) {
    match method {
        "turn/started" => {
            let now = crate::util::now_ms();
            let (name, prompt) = {
                let s = st.subs.entry(sub.to_string()).or_default();
                s.turn = params["turn"]["id"].as_str().map(str::to_string).or(Some(String::new()));
                s.reply.clear();
                s.stopped = false;
                if s.started_at == 0 {
                    s.started_at = now;
                }
                (
                    if s.name.is_empty() { sub.to_string() } else { s.name.clone() },
                    s.prompt.clone(),
                )
            };
            em.subagent_meta(sub, |rec| {
                rec.status = "running".into();
                if rec.description.is_empty() {
                    rec.description = name;
                }
                if rec.prompt.is_none() {
                    rec.prompt = prompt;
                }
                if rec.started_at.is_none() {
                    rec.started_at = Some(now);
                }
                rec.ended_at = None;
                if rec.source.is_none() {
                    rec.source = Some(format!("thread:{sub}"));
                }
            });
            publish_tasks(st, em);
        }
        "turn/completed" => {
            resolve_stale_approvals(st, Some(sub), false, em);
            let now = crate::util::now_ms();
            let (turn_status, st_code, reply, name, spawn_call, parent_sub, tool_uses, total_tokens) = {
                let s = st.subs.entry(sub.to_string()).or_default();
                s.turn = None;
                let turn = &params["turn"];
                let status = turn["status"].as_str().unwrap_or("completed").to_string();
                let reply = std::mem::take(&mut s.reply);
                let stopped = std::mem::take(&mut s.stopped);
                let name = if s.name.is_empty() { sub.to_string() } else { s.name.clone() };
                let st_code = match status.as_str() {
                    _ if stopped || status == "interrupted" => "stopped",
                    "completed" => "completed",
                    _ => "failed",
                };
                (
                    status,
                    st_code,
                    reply,
                    name,
                    s.spawn_call.take(),
                    s.parent_sub.clone(),
                    s.tool_uses,
                    s.total_tokens,
                )
            };
            em.subagent_meta(sub, |rec| {
                rec.status = st_code.into();
                rec.ended_at = Some(now);
                if tool_uses > 0 {
                    rec.tool_uses = Some(rec.tool_uses.unwrap_or(0).max(tool_uses));
                }
                if total_tokens > 0 {
                    rec.total_tokens = Some(rec.total_tokens.unwrap_or(0).max(total_tokens));
                }
            });
            // Only the first turn answers the spawn call; later turns (follow-up input) update the subagent inspector only.
            // Nested subagents route their ToolResult into the parent subagent's inspector rather than leaking onto main chat.
            if let Some(call) = spawn_call {
                let err = params["turn"]["error"]["message"].as_str().unwrap_or("");
                let res = EventBody::ToolResult {
                    id: call,
                    output: if reply.is_empty() { err.to_string() } else { reply },
                    is_error: turn_status != "completed",
                };
                if let Some(parent) = parent_sub.as_deref() {
                    em.subagent_event(parent, res);
                } else {
                    em.event(res);
                }
            }
            // While the main turn waits for it, its result above says enough; otherwise leave a line, as for
            // Claude's background tasks (format parsed by ChatView, carrying taskId for historical replay)
            if st.turn_id.is_none() && parent_sub.is_none() {
                em.event(crate::adapters::bg_task_event_with_id(st_code, &name, true, Some(sub)));
            }
            publish_tasks(st, em);
        }
        "item/started" | "item/completed" => {
            let item = &params["item"];
            register_spawns(st, item, Some(sub), em);
            if item["type"] == "agentMessage" {
                let text = item["text"].as_str().unwrap_or("").trim();
                if method == "item/completed" && !text.is_empty() {
                    st.subs.entry(sub.to_string()).or_default().reply = text.to_string();
                    let mid = item["id"].as_str().unwrap_or("msg").to_string();
                    em.subagent_event(
                        sub,
                        EventBody::AssistantText {
                            id: mid,
                            text: text.to_string(),
                        },
                    );
                }
                return;
            }
            let started = method == "item/started";
            let started_already = matches!(
                item["type"].as_str(),
                Some("commandExecution") | Some("mcpToolCall") | Some("collabAgentToolCall") | Some("subAgentActivity")
            );
            let mut task_changed = false;
            for ev in item_events(item, false) {
                match ev {
                    EventBody::ToolCall { id, name, title, input, diffs } if started || !started_already => {
                        let detail = (!title.is_empty()).then(|| crate::util::truncate(&title, 120));
                        let tool_uses = {
                            let s = st.subs.entry(sub.to_string()).or_default();
                            s.tool_uses += 1;
                            s.activity = Some(name.clone());
                            s.activity_detail = detail;
                            s.tool_uses
                        };
                        task_changed = true;
                        em.subagent_meta(sub, |rec| {
                            rec.tool_uses = Some(rec.tool_uses.unwrap_or(0).max(tool_uses));
                        });
                        em.subagent_event(sub, EventBody::ToolCall { id, name, title, input, diffs });
                    }
                    EventBody::ToolResult { id, output, is_error } if !started => {
                        em.subagent_event(sub, EventBody::ToolResult { id, output, is_error });
                    }
                    EventBody::Thinking { id, text } if !started => {
                        em.subagent_event(sub, EventBody::Thinking { id, text });
                    }
                    EventBody::Plan { entries, session_scoped } if !started => {
                        em.subagent_event(sub, EventBody::Plan { entries, session_scoped });
                    }
                    _ => {}
                }
            }
            if task_changed {
                publish_tasks(st, em);
            }
        }
        "turn/plan/updated" => {
            if let Some(entries) = params["plan"].as_array() {
                let entries: Vec<PlanEntry> = entries
                    .iter()
                    .filter_map(|p| {
                        Some(PlanEntry {
                            content: p["step"].as_str()?.to_string(),
                            status: match p["status"].as_str().unwrap_or("") {
                                "completed" => "completed",
                                "inProgress" | "in_progress" => "in_progress",
                                _ => "pending",
                            }
                            .into(),
                        })
                    })
                    .collect();
                if !entries.is_empty() {
                    em.subagent_event(sub, EventBody::Plan { entries, session_scoped: false });
                }
            }
        }
        "thread/tokenUsage/updated" => {
            let tu = &params["tokenUsage"];
            let total = tu["total"].clone();
            let tot = total["totalTokens"].as_u64().unwrap_or_else(|| {
                total["inputTokens"].as_u64().unwrap_or(0)
                    + total["outputTokens"].as_u64().unwrap_or(0)
            });
            let (prev, changed) = {
                let s = st.subs.entry(sub.to_string()).or_default();
                let prev = s.last_total.replace(total.clone());
                let changed = tot > s.total_tokens;
                if changed {
                    s.total_tokens = tot;
                }
                (prev, changed)
            };
            if let Some(ev) = usage_delta_with_last(&total, prev.as_ref(), &tu["last"]) {
                em.event(ev);
            }
            if changed {
                em.subagent_meta(sub, |rec| {
                    rec.total_tokens = Some(rec.total_tokens.unwrap_or(0).max(tot));
                });
                publish_tasks(st, em);
            }
        }
        "error" => {
            if params["willRetry"].as_bool().unwrap_or(false) {
                let (log_detail, _) = codex_retry_error_text(&params["error"]);
                crate::warn!(
                    "codex subagent {} (session {}) transient error (retrying): {log_detail}",
                    sub,
                    em.session_id()
                );
            }
        }
        _ => {}
    }
}

/// Running subagents as the session's background tasks
fn publish_tasks(st: &State, em: &Emitter) {
    let mut tasks: Vec<BackgroundTask> = st
        .subs
        .iter()
        .filter(|(_, s)| s.turn.is_some())
        .map(|(id, s)| BackgroundTask {
            id: id.clone(),
            kind: "local_agent".into(),
            description: if s.name.is_empty() { id.clone() } else { s.name.clone() },
            started_at: s.started_at,
            output_file: None,
            unstoppable: false,
            tool_use_id: s.spawn_call.clone(),
            activity: s.activity.clone(),
            activity_detail: s.activity_detail.clone(),
            tool_uses: (s.tool_uses > 0).then_some(s.tool_uses),
            total_tokens: (s.total_tokens > 0).then_some(s.total_tokens),
            inspectable: true,
        })
        .collect();
    tasks.sort_by(|a, b| a.started_at.cmp(&b.started_at).then_with(|| a.id.cmp(&b.id)));
    em.background_tasks(tasks);
}

/// turn/interrupt for a subagent's running turn (stopped from the background task list)
fn stop_sub(st: &mut State, thread: &str) -> Option<Value> {
    let s = st.subs.get_mut(thread)?;
    let turn = s.turn.clone().filter(|t| !t.is_empty())?;
    s.stopped = true;
    Some(st.req(Pending::Other, "turn/interrupt", json!({"threadId":thread,"turnId":turn})))
}

#[allow(clippy::too_many_arguments)]
fn ask(
    st: &mut State,
    em: &Emitter,
    v: &Value,
    method: &str,
    rid: String,
    tool: &str,
    title: String,
    title_detail: Option<ErrorDetail>,
    options: Vec<PermissionOption>,
) {
    st.approvals.insert(
        rid.clone(),
        PendingApproval {
            rpc_id: v["id"].clone(),
            method: method.to_string(),
            params: v["params"].clone(),
            questions: vec![],
        },
    );
    em.event(EventBody::PermissionRequest {
        request_id: rid,
        tool_name: tool.to_string(),
        title,
        title_detail,
        input: v["params"].clone(),
        options,
        questions: vec![],
    });
}

fn codex_options(session: bool) -> Vec<PermissionOption> {
    let mut v = vec![PermissionOption {
        id: "accept".into(),
        label: "Allow".into(),
        kind: "allow_once".into(),
        label_key: Some("perm.allow".into()),
    }];
    if session {
        v.push(PermissionOption {
            id: "acceptForSession".into(),
            label: "Allow for session".into(),
            kind: "allow_always".into(),
            label_key: Some("perm.allowForSession".into()),
        });
    }
    v.push(PermissionOption {
        id: "decline".into(),
        label: "Deny".into(),
        kind: "reject_once".into(),
        label_key: Some("perm.deny".into()),
    });
    v.push(PermissionOption {
        id: "cancel".into(),
        label: "Deny and stop".into(),
        kind: "reject_always".into(),
        label_key: Some("perm.denyAndStop".into()),
    });
    v
}

/// `AsyncUserInputQuestion[]` ({title, options?: string[]}) -> questions. They have no ids, so they are numbered;
/// option ids are the labels, and free text is always allowed (Codex's tool description promises that)
fn async_questions(v: &Value) -> Vec<Question> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| Some((q["title"].as_str().map(str::trim).filter(|t| !t.is_empty())?, q)))
        .enumerate()
        .map(|(i, (title, q))| Question {
            id: (i + 1).to_string(),
            question: title.to_string(),
            options: q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o.as_str().map(str::trim).filter(|o| !o.is_empty()))
                .map(|o| QuestionOption { id: o.to_string(), label: o.to_string(), description: String::new(), label_key: None })
                .collect(),
            allow_other: true,
            ..Default::default()
        })
        .collect()
}

/// app-server ThreadItem -> unified events. With `with_user` true, user messages are emitted too (for replaying history)
pub fn item_events(item: &Value, with_user: bool) -> Vec<EventBody> {
    let id = item["id"].as_str().unwrap_or("").to_string();
    let s = |k: &str| item[k].as_str().unwrap_or("").to_string();
    match item["type"].as_str().unwrap_or("") {
        "userMessage" if with_user => {
            let text = item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            vec![EventBody::UserMessage { text, images: vec![], origin: None }]
        }
        "agentMessage" => {
            let text = s("text");
            let mut out = vec![];
            if !text.trim().is_empty() {
                out.push(EventBody::AssistantText { id: id.clone(), text });
            }
            // request_user_input_async: the tool returns at once and the turn goes on; the questions ride on this message
            let questions = if item["delivery"] == "async" { async_questions(&item["questions"]) } else { vec![] };
            if !questions.is_empty() {
                out.push(EventBody::AsyncQuestion { id, questions });
            }
            out
        }
        "reasoning" => {
            let mut parts: Vec<String> = item["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect();
            if parts.is_empty() {
                parts = item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect();
            }
            let text = parts.join("\n\n");
            if text.trim().is_empty() {
                vec![]
            } else {
                vec![EventBody::Thinking { id, text }]
            }
        }
        "commandExecution" => {
            let mut v = vec![EventBody::ToolCall {
                id: id.clone(),
                name: "shell".into(),
                title: crate::util::truncate(&strip_shell_wrapper(&s("command")), 200),
                input: json!({"command": s("command"), "cwd": s("cwd")}),
                diffs: vec![],
            }];
            let status = s("status");
            if status == "completed" || status == "failed" || status == "declined" {
                let exit = item["exitCode"].as_i64();
                v.push(EventBody::ToolResult {
                    id,
                    output: crate::util::truncate(
                        item["aggregatedOutput"].as_str().unwrap_or(""),
                        64 * 1024,
                    ),
                    is_error: status != "completed" || exit.map(|c| c != 0).unwrap_or(false),
                });
            }
            v
        }
        "fileChange" => {
            let diffs: Vec<FileDiff> = item["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| FileDiff {
                    path: c["path"].as_str().unwrap_or("").to_string(),
                    old_text: None,
                    new_text: None,
                    unified: c["diff"].as_str().map(str::to_string),
                })
                .collect();
            let title = diffs
                .iter()
                .map(|d| d.path.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let status = s("status");
            let mut v = vec![EventBody::ToolCall {
                id: id.clone(),
                name: "apply_patch".into(),
                title,
                input: Value::Null,
                diffs,
            }];
            if !status.is_empty() && status != "inProgress" {
                v.push(EventBody::ToolResult {
                    id,
                    output: status.clone(),
                    is_error: status != "completed",
                });
            }
            v
        }
        "mcpToolCall" => {
            let name = format!("{}.{}", s("server"), s("tool"));
            let mut v = vec![EventBody::ToolCall {
                id: id.clone(),
                title: crate::util::truncate(&item["arguments"].to_string(), 200),
                name,
                input: item["arguments"].clone(),
                diffs: vec![],
            }];
            let status = s("status");
            if status == "completed" || status == "failed" {
                v.push(EventBody::ToolResult {
                    id,
                    output: if matches!(s("server").as_str(), "yi_computer_use" | "yi_browser") { crate::computer_use::display_result(&item["result"]) } else { crate::util::truncate(&item["result"].to_string(), 64 * 1024) },
                    is_error: status == "failed",
                });
            }
            v
        }
        "subAgentActivity" if item["kind"] == "started" => {
            let path = s("agentPath");
            let name = path.rsplit('/').next().unwrap_or("").to_string();
            vec![EventBody::ToolCall {
                id,
                name: "spawn_agent".into(),
                title: name.clone(),
                input: json!({"description": name, "agentPath": path, "agentThreadId": s("agentThreadId"),
                    "model": item["model"], "reasoningEffort": item["reasoningEffort"]}),
                diffs: vec![],
            }]
        }
        "collabAgentToolCall" => {
            let tool = s("tool");
            let name = match tool.as_str() {
                "spawnAgent" => "spawn_agent".to_string(),
                "wait" => "wait_agent".to_string(),
                t => {
                    // camelCase -> snake_case
                    let mut n = String::new();
                    for c in t.chars() {
                        if c.is_ascii_uppercase() {
                            n.push('_');
                        }
                        n.push(c.to_ascii_lowercase());
                    }
                    n
                }
            };
            let prompt = s("prompt");
            let mut v = vec![EventBody::ToolCall {
                id: id.clone(),
                name,
                title: crate::util::truncate(&prompt, 200),
                // `wait` usually carries nothing: leave the input out instead of showing empty fields
                input: {
                    let mut o = serde_json::Map::new();
                    if !prompt.is_empty() {
                        o.insert("prompt".into(), json!(prompt));
                    }
                    if item["receiverThreadIds"].as_array().is_some_and(|a| !a.is_empty()) {
                        o.insert("receiverThreadIds".into(), item["receiverThreadIds"].clone());
                    }
                    if item["model"].is_string() {
                        o.insert("model".into(), item["model"].clone());
                    }
                    if o.is_empty() { Value::Null } else { Value::Object(o) }
                },
                diffs: vec![],
            }];
            let status = s("status");
            // A spawn is answered by the subagent's reply (sub_notification), unless it failed
            if !status.is_empty() && status != "inProgress" && (tool != "spawnAgent" || status != "completed") {
                let states = item["agentsStates"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(_, a)| a["message"].as_str().filter(|m| !m.is_empty()))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                v.push(EventBody::ToolResult { id, output: states, is_error: status != "completed" });
            }
            v
        }
        "webSearch" => vec![EventBody::ToolCall {
            id,
            name: "web_search".into(),
            title: s("query"),
            input: item.clone(),
            diffs: vec![],
        }],
        "plan" => vec![EventBody::system(s("text"))],
        "contextCompaction" => vec![EventBody::Compact {
            phase: "done".into(),
            trigger: None,
            pre_tokens: None,
            post_tokens: None,
            duration_ms: None,
        }],
        "enteredReviewMode" => {
            let rev = s("review");
            vec![EventBody::system_coded(
                ErrorDetail::new("review.entered").param("review", rev.clone()),
                format!("Started code review: {rev}"),
            )]
        }
        _ => vec![],
    }
}

pub(crate) use crate::util::strip_shell_wrapper;

/// Format a transient Codex `error` payload (`willRetry: true`) for daemon logs and a compact single-line UI cause.
fn codex_retry_error_text(err: &Value) -> (String, Option<String>) {
    let msg = err["message"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let extra = err["additionalDetails"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let code = match &err["codexErrorInfo"] {
        Value::Null => None,
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| crate::util::truncate(trimmed, 240))
        }
        other => {
            let serialized = other.to_string();
            (!serialized.is_empty()).then(|| crate::util::truncate(&serialized, 240))
        }
    };
    let mut parts = Vec::new();
    if let Some(m) = msg {
        parts.push(m.to_string());
    }
    if let Some(e) = extra {
        if msg != Some(e) {
            parts.push(e.to_string());
        }
    }
    if let Some(c) = code {
        parts.push(format!("code={c}"));
    }
    let log_detail = if parts.is_empty() {
        "unknown transient error".to_string()
    } else {
        parts.join(" | ")
    };
    let ui_cause = msg.or(extra).map(|s| {
        let single_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
        crate::util::truncate(&single_line, 240)
    });
    (log_detail, ui_cause)
}

/// TurnError.codexErrorInfo is "usageLimitExceeded" (also covers QuotaExceeded / UsageNotIncluded, which have no reset time)
fn is_usage_limit(err: &Value) -> bool {
    err["codexErrorInfo"] == "usageLimitExceeded"
}

/// When the exhausted window resets (ms): the latest resetsAt among windows at 100%. None if no window is full
/// (credits depleted, plan doesn't include usage), and the hub falls back to the quota probe
fn limit_reset(rl: &Value) -> Option<i64> {
    ["primary", "secondary"]
        .iter()
        .map(|k| &rl[*k])
        .filter(|w| w["usedPercent"].as_f64().is_some_and(|p| p >= 100.0))
        .filter_map(|w| w["resetsAt"].as_i64())
        .max()
        .map(|s| s * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn async_user_input_questions() {
        // Shape from codex-cli 0.166 app-server after the model calls request_user_input_async
        let item = json!({"type":"agentMessage","id":"call_1","text":"合盖 30 秒后告诉我\n- 已合盖\n- 不方便",
            "phase":"final_answer","delivery":"async",
            "questions":[{"title":"合盖 30 秒后告诉我","options":["已合盖","不方便"]},{"title":" "},{"title":"备注？"}]});
        let evs = item_events(&item, false);
        assert!(matches!(&evs[0], EventBody::AssistantText { id, .. } if id == "call_1"));
        let EventBody::AsyncQuestion { id, questions } = &evs[1] else { panic!("{evs:?}") };
        assert_eq!(id, "call_1");
        assert_eq!(questions.len(), 2);
        assert_eq!((questions[0].id.as_str(), questions[0].options.len()), ("1", 2));
        assert_eq!(questions[0].options[1].label, "不方便");
        assert!(questions[1].options.is_empty() && questions[1].allow_other);
        // Without delivery=async the questions are ignored
        let plain = json!({"type":"agentMessage","id":"m","text":"hi","questions":[{"title":"x"}]});
        assert_eq!(item_events(&plain, false).len(), 1);
    }
    #[test]
    fn usage_limit_reset() {
        // Shapes from codex-rs app-server-protocol v2 (RateLimitSnapshot / TurnError)
        let rl = json!({"limitId":"codex","primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":1793177589},
            "secondary":{"usedPercent":63,"windowDurationMins":10080,"resetsAt":1793604850}});
        assert_eq!(limit_reset(&rl), Some(1793177589000));
        let both = json!({"primary":{"usedPercent":100,"resetsAt":10},"secondary":{"usedPercent":100,"resetsAt":20}});
        assert_eq!(limit_reset(&both), Some(20000));
        assert_eq!(limit_reset(&json!({"primary":{"usedPercent":40,"resetsAt":10}})), None);
        assert_eq!(limit_reset(&Value::Null), None);
        assert!(is_usage_limit(&json!({"message":"x","codexErrorInfo":"usageLimitExceeded"})));
        assert!(!is_usage_limit(&json!({"codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":429}}})));
        assert!(crate::adapters::is_usage_limit_text("You’ve hit your usage limit. Try again at 3:05 PM."));
    }

    fn spec() -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin(crate::agents::codex::ID)),
            tool: ToolKind::Codex,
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
            program: "codex".into(),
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
            display_name: "Codex".into(),
            sample_process_tree: false,
        }
    }

    fn note(method: &str, thread: &str, extra: Value) -> Value {
        let mut params = json!({"threadId": thread});
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        json!({"method": method, "params": params})
    }

    /// Shapes from codex-cli 0.166 app-server (multi_agent): the parent starts a subagent and ends its turn without waiting
    #[test]
    fn subagent_after_main_turn() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State { thread_id: Some("main".into()), ..Default::default() };
        let tu = |n: u64| json!({"tokenUsage":{"total":{"inputTokens":n,"cachedInputTokens":0,"outputTokens":10},"last":{},"modelContextWindow":1000}});
        let tasks = || hub.info("s").unwrap().background_tasks;
        let seq = vec![
            note("turn/started", "main", json!({"turn":{"id":"t1"}})),
            note("item/started", "main", json!({"item":{"type":"subAgentActivity","id":"call_1","kind":"started","agentThreadId":"sub","agentPath":"/root/late_ok","model":"m"}})),
            note("item/completed", "main", json!({"item":{"type":"subAgentActivity","id":"call_1","kind":"started","agentThreadId":"sub","agentPath":"/root/late_ok","model":"m"}})),
            note("turn/started", "sub", json!({"turn":{"id":"st1","rootTurnId":"t1"}})),
            note("item/completed", "main", json!({"item":{"type":"agentMessage","id":"m1","text":"已启动"}})),
            note("turn/completed", "main", json!({"turn":{"id":"t1","status":"completed"}})),
        ];
        for v in &seq {
            assert!(handle(&mut st, &sp, v, &em).is_empty());
        }
        // The main turn ends right away; the subagent's turn didn't touch turn_id and is a background task now
        assert!(st.turn_id.is_none());
        let evs = || hub.store.events_since("s", 0, 100).unwrap();
        assert_eq!(evs().iter().filter(|e| matches!(e.body, EventBody::TurnEnd { .. })).count(), 1);
        let t = tasks();
        assert_eq!(t.len(), 1);
        assert_eq!((t[0].id.as_str(), t[0].kind.as_str(), t[0].description.as_str()), ("sub", "local_agent", "late_ok"));
        assert!(t[0].inspectable);
        for v in [
            note("item/started", "sub", json!({"item":{"type":"commandExecution","id":"exec-1","command":"/bin/bash -lc 'sleep 15; echo LATE-OK'","status":"inProgress"}})),
            note("item/agentMessage/delta", "sub", json!({"itemId":"m2","delta":"x"})),
            note("item/completed", "sub", json!({"item":{"type":"commandExecution","id":"exec-1","command":"/bin/bash -lc 'sleep 15; echo LATE-OK'","status":"completed","aggregatedOutput":"LATE-OK\n","exitCode":0}})),
            note("thread/tokenUsage/updated", "sub", tu(100)),
            note("item/completed", "sub", json!({"item":{"type":"agentMessage","id":"m2","text":"LATE-OK","phase":"final_answer"}})),
            note("thread/tokenUsage/updated", "sub", tu(250)),
            note("turn/completed", "sub", json!({"turn":{"id":"st1","status":"completed"}})),
            note("item/completed", "main", json!({"item":{"type":"subAgentActivity","id":"subagent-completed-st1","kind":"completed","agentThreadId":"sub","agentPath":"/root/late_ok"}})),
        ] {
            handle(&mut st, &sp, &v, &em);
        }
        assert!(tasks().is_empty());

        let evs = evs();
        let bodies: Vec<&EventBody> = evs.iter().map(|e| &e.body).collect();
        assert!(bodies.iter().any(|b| matches!(b, EventBody::ToolCall { id, name, title, .. } if id == "call_1" && name == "spawn_agent" && title == "late_ok")));
        // Subagent tool calls stay out of the main timeline and live in `session.taskEvents`
        assert!(!bodies.iter().any(|b| matches!(b, EventBody::ToolCall { id, .. } if id.starts_with("cx-sub:"))));
        assert!(bodies.iter().any(|b| matches!(b, EventBody::ToolResult { id, output, is_error: false } if id == "call_1" && output == "LATE-OK")));
        assert!(bodies.iter().any(|b| matches!(b, EventBody::System { text, detail: Some(d) } if text == "Background task completed: subagent late_ok" && d.key == "bgTask.completed" && d.params.get("taskId").and_then(|v| v.as_str()) == Some("sub"))));
        // The subagent's reply is the spawn result, not a main-thread message
        assert_eq!(bodies.iter().filter(|b| matches!(b, EventBody::AssistantText { .. })).count(), 1);
        let usage: u64 = bodies.iter().filter_map(|b| match b { EventBody::Usage { usage } => Some(usage.input_tokens), _ => None }).sum();
        assert_eq!(usage, 250);
        assert_eq!(bodies.iter().filter(|b| matches!(b, EventBody::TurnEnd { .. })).count(), 1);

        let sub_resp = hub.task_events("s", "sub", None).unwrap();
        assert_eq!(sub_resp.status, "completed");
        assert_eq!(sub_resp.tool_uses, Some(1));
        assert_eq!(sub_resp.total_tokens, Some(260));
        assert!(sub_resp.events.iter().any(|e| matches!(&e.body, EventBody::ToolCall { id, .. } if id == "exec-1")));
        assert!(sub_resp.events.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, .. } if id == "exec-1" && output == "LATE-OK\n")));
        assert!(sub_resp.events.iter().any(|e| matches!(&e.body, EventBody::AssistantText { text, .. } if text == "LATE-OK")));
    }

    #[test]
    fn subagent_stop_task() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State { thread_id: Some("main".into()), ..Default::default() };
        handle(&mut st, &sp, &note("item/started", "main", json!({"item":{"type":"subAgentActivity","id":"call_2","kind":"started","agentThreadId":"sub","agentPath":"/root/sleeper"}})), &em);
        handle(&mut st, &sp, &note("turn/started", "sub", json!({"turn":{"id":"st2"}})), &em);
        assert!(stop_sub(&mut st, "nope").is_none());
        let m = stop_sub(&mut st, "sub").unwrap();
        assert_eq!(m["method"], "turn/interrupt");
        assert_eq!(m["params"], json!({"threadId":"sub","turnId":"st2"}));
        handle(&mut st, &sp, &note("turn/completed", "sub", json!({"turn":{"id":"st2","status":"interrupted"}})), &em);
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::System { text, detail: Some(d) } if text == "Background task stopped: subagent sleeper" && d.key == "bgTask.stopped")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, is_error: true, .. } if id == "call_2")));
        assert!(hub.info("s").unwrap().background_tasks.is_empty());
        // Never a TurnEnd from a subagent
        assert!(!evs.iter().any(|e| matches!(e.body, EventBody::TurnEnd { .. })));
    }

    #[test]
    fn review_targets() {
        assert_eq!(review_target(""), json!({"type":"uncommittedChanges"}));
        assert_eq!(review_target("branch main"), json!({"type":"baseBranch","branch":"main"}));
        assert_eq!(review_target("--branch release"), json!({"type":"baseBranch","branch":"release"}));
        assert_eq!(review_target("-b main"), json!({"type":"baseBranch","branch":"main"}));
        assert_eq!(review_target("commit abc123"), json!({"type":"commit","sha":"abc123"}));
        assert_eq!(review_target("deadbeef"), json!({"type":"commit","sha":"deadbeef"}));
        assert_eq!(review_target("focus on concurrency safety"), json!({"type":"custom","instructions":"focus on concurrency safety"}));
        assert_eq!(review_target("branch"), json!({"type":"custom","instructions":"branch"}));
    }

    #[test]
    fn codex_omits_effort_for_model_without_efforts() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut sp = spec();
        sp.model = Some("plain-model".into());
        sp.effort = Some("high".into());
        let mut st = State { effort: Some("high".into()), ..Default::default() };
        let req = st.req(Pending::Models, "model/list", json!({}));
        let list = json!({
            "id": req["id"],
            "result": {
                "data": [
                    { "id": "reasoning-model", "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "high"}] },
                    { "id": "plain-model", "supportedReasoningEfforts": [] }
                ]
            }
        });
        handle(&mut st, &sp, &list, &em);
        assert_eq!(st.effort, None);
        let turn = start_turn_with(&mut st, "t1".into(), &Prompt { text: "hi".into(), images: vec![] });
        assert!(turn["params"].get("effort").is_none());
        let _ = hub;
    }

    #[test]
    fn provider_mismatch_falls_back_to_fresh_thread_with_handoff() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut sp = spec();
        sp.resume = Some("old-thread-1".into());
        sp.account_handoff = Some("<yi-account-handoff>summary</yi-account-handoff>".into());
        let mut st = State::default();

        let init = st.req(Pending::Init, "initialize", json!({}));
        let init_resp = json!({"id": init["id"], "result": {}});
        let init_out = handle(&mut st, &sp, &init_resp, &em);
        assert_eq!(init_out.len(), 4);
        assert_eq!(init_out[2]["method"], "skills/list");
        let resume_id = init_out[3]["id"].as_u64().unwrap();
        assert_eq!(init_out[3]["method"], "thread/resume");

        let mismatch = json!({
            "id": resume_id,
            "error": {
                "code": -32600,
                "data": {"type": "modelProviderMismatch", "modelProvider": "openai", "currentModelProvider": "turing"},
                "message": "This chat uses openai, but your current provider is turing. Switch to openai to continue."
            }
        });
        let fb_out = handle(&mut st, &sp, &mismatch, &em);
        assert_eq!(fb_out.len(), 1);
        assert_eq!(fb_out[0]["method"], "thread/start");
        let dev = fb_out[0]["params"]["developerInstructions"].as_str().unwrap();
        assert!(dev.contains("<yi-account-handoff>summary</yi-account-handoff>"), "{dev}");
        assert!(!st.resumed);

        // Unrecoverable thread/start failure clears queued turn and resets status to Idle instead of wedging.
        st.queue.push(Prompt { text: "hello".into(), images: vec![] });
        let start_id = fb_out[0]["id"].as_u64().unwrap();
        let fatal = json!({
            "id": start_id,
            "error": {"code": -32600, "message": "bad config"}
        });
        let fatal_out = handle(&mut st, &sp, &fatal, &em);
        assert!(fatal_out.is_empty());
        assert!(st.queue.is_empty());
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::Error { message, .. } if message == "bad config")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::TurnEnd { stop_reason: Some(r), .. } if r == "error")));
    }

    #[test]
    fn thread_fork_sends_fork_and_falls_back_to_start_with_portable_digest() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut sp = spec();
        sp.resume = Some("parent-thread-1".into());
        sp.fork_session = true;
        sp.fork_fallback_handoff = Some("<yi-side-context>\nportable parent history\n</yi-side-context>".into());
        let mut st = State::default();

        let init = st.req(Pending::Init, "initialize", json!({}));
        let init_out = handle(&mut st, &sp, &json!({"id": init["id"], "result": {}}), &em);
        assert_eq!(init_out.len(), 4);
        assert_eq!(init_out[2]["method"], "skills/list");
        let fork_id = init_out[3]["id"].as_u64().unwrap();
        assert_eq!(init_out[3]["method"], "thread/fork");
        assert_eq!(init_out[3]["params"]["threadId"], "parent-thread-1");
        assert!(st.forked);

        let unsupported = json!({
            "id": fork_id,
            "error": {"code": -32601, "message": "Method not found: thread/fork"}
        });
        let fb_out = handle(&mut st, &sp, &unsupported, &em);
        assert_eq!(fb_out.len(), 1);
        assert_eq!(fb_out[0]["method"], "thread/start");
        let dev = fb_out[0]["params"]["developerInstructions"].as_str().unwrap();
        assert!(dev.contains("<yi-side-context>\nportable parent history\n</yi-side-context>"), "{dev}");
        assert!(!st.forked);
        // Fallback must be silent (no Error event emitted to user)
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::Error { .. })));
    }

    #[test]
    fn plan_mode_uses_on_request_and_read_only() {
        assert_eq!(policy("plan"), ("on-request", "read-only"));
        assert_eq!(policy("bypass"), ("never", "danger-full-access"));
        assert_eq!(policy("strict"), ("untrusted", "workspace-write"));

        let (_hub, em, _rx) = crate::hub::test_emitter();
        let mut sp = spec();
        sp.permission_mode = "plan".into();
        let mut st = State {
            perm: Some("bypass".into()),
            ..Default::default()
        };
        let init = st.req(Pending::Init, "initialize", json!({}));
        let out = handle(&mut st, &sp, &json!({"id": init["id"], "result": {}}), &em);
        assert_eq!(out[3]["method"], "thread/start");
        assert_eq!(out[3]["params"]["approvalPolicy"], "never");
        assert_eq!(out[3]["params"]["sandbox"], "danger-full-access");
    }

    #[test]
    fn mid_turn_bypass_approves_pending_and_incoming_but_keeps_questions() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut sp = spec();
        sp.permission_mode = "plan".into();
        let mut st = State {
            thread_id: Some("main".into()),
            turn_id: Some("turn-1".into()),
            ..Default::default()
        };

        let reqs = [
            json!({"id": 1, "method": "item/commandExecution/requestApproval", "params": {"threadId": "main", "command": "ls"}}),
            json!({"id": 2, "method": "item/fileChange/requestApproval", "params": {"threadId": "main", "reason": "edit"}}),
            json!({"id": 3, "method": "item/permissions/requestApproval", "params": {"threadId": "main", "permissions": {"network": true}}}),
            json!({"id": 4, "method": "item/tool/requestUserInput", "params": {"threadId": "main", "questions": [{"id": "q1", "question": "Continue?", "options": [{"label": "Yes"}]}]}}),
        ];
        for r in &reqs {
            assert!(handle(&mut st, &sp, r, &em).is_empty());
        }
        assert_eq!(hub.info("s").unwrap().pending_permissions, 4);

        let switch_out = apply_permission_mode(&mut st, "bypass".into(), &em);
        assert_eq!(switch_out.len(), 3);
        assert_eq!(switch_out[0]["id"], 1);
        assert_eq!(switch_out[0]["result"]["decision"], "accept");
        assert_eq!(switch_out[1]["id"], 2);
        assert_eq!(switch_out[1]["result"]["decision"], "accept");
        assert_eq!(switch_out[2]["id"], 3);
        assert_eq!(switch_out[2]["result"]["scope"], "turn");
        assert_eq!(st.approvals.len(), 1);
        assert!(st.approvals.contains_key("4"));
        assert_eq!(hub.info("s").unwrap().pending_permissions, 1);

        let evs = hub.store.events_since("s", 0, 50).unwrap();
        let resolved: Vec<&EventBody> = evs
            .iter()
            .filter_map(|e| matches!(e.body, EventBody::PermissionResolved { .. }).then_some(&e.body))
            .collect();
        assert_eq!(resolved.len(), 3);
        assert!(resolved.iter().all(|b| matches!(b, EventBody::PermissionResolved { option_id, .. } if option_id == "accept")));

        // Incoming approvals during the rest of the turn are auto-accepted silently
        let cmd_out = handle(
            &mut st,
            &sp,
            &json!({"id": 5, "method": "item/commandExecution/requestApproval", "params": {"threadId": "main", "command": "cat a.txt"}}),
            &em,
        );
        assert_eq!(cmd_out[0]["result"]["decision"], "accept");
        let patch_out = handle(
            &mut st,
            &sp,
            &json!({"id": 6, "method": "item/fileChange/requestApproval", "params": {"threadId": "main", "reason": "write"}}),
            &em,
        );
        assert_eq!(patch_out[0]["result"]["decision"], "accept");
        let perm_out = handle(
            &mut st,
            &sp,
            &json!({"id": 7, "method": "item/permissions/requestApproval", "params": {"threadId": "main", "permissions": {"fs": "write"}}}),
            &em,
        );
        assert_eq!(perm_out[0]["result"]["scope"], "turn");

        // User questions are still surfaced even in bypass
        let ask_out = handle(
            &mut st,
            &sp,
            &json!({"id": 8, "method": "item/tool/requestUserInput", "params": {"threadId": "main", "questions": [{"id": "q2", "question": "Pick one", "options": [{"label": "A"}]}]}}),
            &em,
        );
        assert!(ask_out.is_empty());
        assert_eq!(st.approvals.len(), 2);
    }

    #[test]
    fn stale_approvals_cleared_on_interrupt_turn_end_and_server_resolved() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State {
            thread_id: Some("main".into()),
            turn_id: Some("turn-1".into()),
            ..Default::default()
        };
        st.subs.insert("sub-1".into(), SubThread::default());

        // 1) serverRequest/resolved clears matching approval (both main and subagent) and ignores duplicates
        assert!(handle(
            &mut st,
            &sp,
            &json!({"id": 1, "method": "item/commandExecution/requestApproval", "params": {"threadId": "main", "command": "pwd"}}),
            &em,
        ).is_empty());
        assert!(handle(
            &mut st,
            &sp,
            &json!({"id": "sub-req", "method": "item/commandExecution/requestApproval", "params": {"threadId": "sub-1", "command": "ls"}}),
            &em,
        ).is_empty());
        assert_eq!(hub.info("s").unwrap().pending_permissions, 2);

        assert!(handle(
            &mut st,
            &sp,
            &json!({"method": "serverRequest/resolved", "params": {"threadId": "sub-1", "requestId": "sub-req"}}),
            &em,
        ).is_empty());
        assert!(handle(
            &mut st,
            &sp,
            &json!({"method": "serverRequest/resolved", "params": {"threadId": "main", "requestId": 1}}),
            &em,
        ).is_empty());
        assert!(handle(
            &mut st,
            &sp,
            &json!({"method": "serverRequest/resolved", "params": {"threadId": "main", "requestId": 1}}),
            &em,
        ).is_empty());
        assert!(st.approvals.is_empty());
        assert_eq!(hub.info("s").unwrap().pending_permissions, 0);

        // 2) Interrupt clears main-thread approvals (with RPC cancel/empty-answer responses) while keeping subagent approvals
        assert!(handle(
            &mut st,
            &sp,
            &json!({"id": 2, "method": "item/commandExecution/requestApproval", "params": {"threadId": "main", "command": "sleep 10"}}),
            &em,
        ).is_empty());
        assert!(handle(
            &mut st,
            &sp,
            &json!({"id": 3, "method": "item/tool/requestUserInput", "params": {"threadId": "main", "questions": [{"id": "q1", "question": "Proceed?", "options": [{"label": "Yes"}]}]}}),
            &em,
        ).is_empty());
        assert!(handle(
            &mut st,
            &sp,
            &json!({"id": 4, "method": "item/commandExecution/requestApproval", "params": {"threadId": "sub-1", "command": "rg foo"}}),
            &em,
        ).is_empty());
        let cancel_out = resolve_stale_approvals(&mut st, None, true, &em);
        assert_eq!(cancel_out.len(), 2);
        assert_eq!(cancel_out[0]["id"], 2);
        assert_eq!(cancel_out[0]["result"]["decision"], "cancel");
        assert_eq!(cancel_out[1]["id"], 3);
        assert_eq!(cancel_out[1]["result"]["answers"], json!({}));
        assert_eq!(st.approvals.len(), 1);
        assert!(st.approvals.contains_key("4"));
        assert_eq!(hub.info("s").unwrap().pending_permissions, 1);

        // 3) Main turn/completed clears remaining main approvals before TurnEnd while preserving sub-1,
        // and sub-1 turn/completed clears sub-1's approval
        assert!(handle(
            &mut st,
            &sp,
            &json!({"id": 5, "method": "item/commandExecution/requestApproval", "params": {"threadId": "main", "command": "echo hi"}}),
            &em,
        ).is_empty());
        assert!(handle(&mut st, &sp, &note("turn/completed", "main", json!({"turn": {"id": "turn-1", "status": "interrupted"}})), &em).is_empty());
        assert_eq!(st.approvals.len(), 1);
        assert!(st.approvals.contains_key("4"));
        assert_eq!(hub.info("s").unwrap().pending_permissions, 1);

        assert!(handle(&mut st, &sp, &note("turn/completed", "sub-1", json!({"turn": {"id": "st1", "status": "completed"}})), &em).is_empty());
        assert!(st.approvals.is_empty());
        assert_eq!(hub.info("s").unwrap().pending_permissions, 0);

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        let main_end_idx = evs.iter().position(|e| matches!(e.body, EventBody::TurnEnd { .. })).unwrap();
        let resolved_5_idx = evs
            .iter()
            .position(|e| matches!(&e.body, EventBody::PermissionResolved { request_id, option_id, .. } if request_id == "5" && option_id == "cancelled"))
            .unwrap();
        assert!(resolved_5_idx < main_end_idx);
    }

    #[test]
    fn fork_and_resume_token_usage_baseline_and_reset() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let usage_sum = || hub.info("s").unwrap().usage;

        // 1. Forked thread before any active turn skips historical total baseline
        let mut st = State { thread_id: Some("fork-1".into()), forked: true, ..Default::default() };
        let baseline = json!({"tokenUsage":{"total":{"inputTokens":1000,"cachedInputTokens":400,"outputTokens":200},"last":{"inputTokens":100,"cachedInputTokens":50,"outputTokens":20},"modelContextWindow":10000}});
        handle(&mut st, &sp, &note("thread/tokenUsage/updated", "fork-1", baseline), &em);
        assert_eq!(usage_sum().input_tokens, 0);
        assert_eq!(usage_sum().output_tokens, 0);

        // Next turn adds only the increment above baseline
        let after = json!({"tokenUsage":{"total":{"inputTokens":1120,"cachedInputTokens":480,"outputTokens":230},"last":{"inputTokens":120,"cachedInputTokens":80,"outputTokens":30},"modelContextWindow":10000}});
        handle(&mut st, &sp, &note("thread/tokenUsage/updated", "fork-1", after), &em);
        assert_eq!((usage_sum().input_tokens, usage_sum().cache_read_tokens, usage_sum().output_tokens), (40, 80, 30));

        // Duplicate identical total emits no extra Usage event
        let before_cnt = hub.store.events_since("s", 0, 100).unwrap().len();
        handle(&mut st, &sp, &note("thread/tokenUsage/updated", "fork-1", json!({"tokenUsage":{"total":{"inputTokens":1120,"cachedInputTokens":480,"outputTokens":230},"last":{},"modelContextWindow":10000}})), &em);
        assert_eq!(hub.store.events_since("s", 0, 100).unwrap().len(), before_cnt);

        // Compaction reset (total < prev) uses `last` rather than clamping to 0
        let reset = json!({"tokenUsage":{"total":{"inputTokens":300,"cachedInputTokens":100,"outputTokens":50},"last":{"inputTokens":300,"cachedInputTokens":100,"outputTokens":50},"modelContextWindow":10000}});
        handle(&mut st, &sp, &note("thread/tokenUsage/updated", "fork-1", reset), &em);
        assert_eq!((usage_sum().input_tokens, usage_sum().cache_read_tokens, usage_sum().output_tokens), (240, 180, 80));

        // 2. Resumed thread whose first tokenUsage arrives while turn_id is already active uses `last`
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = State { thread_id: Some("res-1".into()), resumed: true, turn_id: Some("t1".into()), ..Default::default() };
        let resumed_turn = json!({"tokenUsage":{"total":{"inputTokens":5000,"cachedInputTokens":4000,"outputTokens":500},"last":{"inputTokens":150,"cachedInputTokens":50,"outputTokens":25},"modelContextWindow":10000}});
        handle(&mut st2, &sp, &note("thread/tokenUsage/updated", "res-1", resumed_turn), &em2);
        let u2 = hub2.info("s").unwrap().usage;
        assert_eq!((u2.input_tokens, u2.cache_read_tokens, u2.output_tokens), (100, 50, 25));
    }

    #[test]
    fn parse_skills_filters_sorts_dedupes_and_merges_commands() {
        assert_eq!(norm_cwd_cmp(r"D:\Repo\"), "d:/repo");
        assert_eq!(norm_cwd_cmp(r"\\?\D:\Repo\"), "d:/repo");
        assert_eq!(norm_cwd_cmp("/"), "/");
        #[cfg(not(windows))]
        assert_ne!(norm_cwd_cmp("/Tmp/Repo"), norm_cwd_cmp("/tmp/repo"));

        let resp = json!({
            "data": [
                {"cwd": "/other", "skills": [{"name": "wrong-cwd", "description": "no", "path": "/other/SKILL.md", "scope": "repo", "enabled": true}]},
                {
                    "cwd": r"D:\Repo\",
                    "skills": [
                        {"name": "disabled-skill", "description": "skip", "path": "/x/SKILL.md", "scope": "repo", "enabled": false},
                        {"name": "imagegen", "description": "long fallback", "interface": {"displayName": "Image Gen", "shortDescription": "Generate images"}, "path": "/sys/imagegen/SKILL.md", "scope": "system", "enabled": true},
                        {"name": "shared-skill", "description": "user version", "path": "/user/shared/SKILL.md", "scope": "user", "enabled": true},
                        {"name": "shared-skill", "shortDescription": "repo short desc", "description": "repo full", "path": "/repo/shared/SKILL.md", "scope": "repo", "enabled": true},
                        {"name": "admin-tool", "shortDescription": "", "description": "fallback body", "path": "/admin/SKILL.md", "scope": "admin", "enabled": true},
                        {"name": "init", "description": "collides with built-in /init", "path": "/user/init/SKILL.md", "scope": "user", "enabled": true}
                    ]
                }
            ]
        });
        let skills = parse_skills(&resp, "d:/repo");
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["shared-skill", "init", "imagegen", "admin-tool"]);
        assert_eq!(skills[0].scope, "repo");
        assert_eq!(skills[0].description, "repo short desc");
        assert_eq!(skills[0].path, "/repo/shared/SKILL.md");
        assert_eq!(skills[2].display_name, "Image Gen");
        assert_eq!(skills[2].description, "Generate images");
        assert_eq!(skills[3].description, "fallback body");

        let merged = merge_commands(&skills);
        assert_eq!(merged[0].name, "review");
        assert_eq!(merged[0].kind, None);
        assert_eq!(merged[1].name, "init");
        assert_eq!(merged[2].name, "compact");
        // Skill named "init" is deduplicated against built-in /init
        assert_eq!(merged.iter().filter(|c| c.name == "init").count(), 1);
        assert_eq!(merged[3].name, "shared-skill");
        assert_eq!(merged[3].kind.as_deref(), Some("skill"));
        assert_eq!(merged[3].scope.as_deref(), Some("repo"));
        assert_eq!(merged[4].name, "imagegen");
        assert_eq!(merged[4].display_name.as_deref(), Some("Image Gen"));
    }

    #[test]
    fn skills_init_order_and_changed_refresh() {
        // Case A: skills/list finishes before thread/start
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State::default();
        let init = st.req(Pending::Init, "initialize", json!({}));
        let out = handle(&mut st, &sp, &json!({"id": init["id"], "result": {}}), &em);
        let skills_id = out[2]["id"].as_u64().unwrap();
        let thread_id = out[3]["id"].as_u64().unwrap();
        assert!(!ready_for_turn(&st));

        let skill_payload = json!({
            "id": skills_id,
            "result": {"data": [{"cwd": "/tmp", "skills": [{"name": "my-skill", "description": "Mine", "path": "/u/my-skill/SKILL.md", "scope": "user", "enabled": true}]}]}
        });
        assert!(handle(&mut st, &sp, &skill_payload, &em).is_empty());
        assert!(st.skills_loaded);
        assert!(!ready_for_turn(&st)); // thread_id still None

        handle(&mut st, &sp, &json!({"id": thread_id, "result": {"thread": {"id": "thr-a"}}}), &em);
        assert!(ready_for_turn(&st));
        assert_eq!(hub.info("s").unwrap().status, SessionStatus::Idle);
        assert!(hub.session_commands("s").unwrap().iter().any(|c| c.name == "my-skill" && c.kind.as_deref() == Some("skill")));

        // Case B: thread/start finishes before skills/list -> Idle & commands wait for skills/list
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = State::default();
        let init2 = st2.req(Pending::Init, "initialize", json!({}));
        let out2 = handle(&mut st2, &sp, &json!({"id": init2["id"], "result": {}}), &em2);
        let skills2_id = out2[2]["id"].as_u64().unwrap();
        let thread2_id = out2[3]["id"].as_u64().unwrap();

        handle(&mut st2, &sp, &json!({"id": thread2_id, "result": {"thread": {"id": "thr-b"}}}), &em2);
        assert!(!ready_for_turn(&st2));
        assert_eq!(hub2.info("s").unwrap().status, SessionStatus::Running);

        handle(&mut st2, &sp, &json!({
            "id": skills2_id,
            "result": {"data": [{"cwd": "/tmp", "skills": [{"name": "late-skill", "description": "Late", "path": "/u/late/SKILL.md", "scope": "user", "enabled": true}]}]}
        }), &em2);
        assert!(ready_for_turn(&st2));
        assert_eq!(hub2.info("s").unwrap().status, SessionStatus::Idle);
        assert!(hub2.session_commands("s").unwrap().iter().any(|c| c.name == "late-skill"));

        // skills/changed refreshes with forceReload: true and coalesces concurrent changes without emitting extra Status::Idle
        let status_cnt_before = hub2.store.events_since("s", 0, 100).unwrap().iter().filter(|e| matches!(e.body, EventBody::Status { .. })).count();
        let reload = handle(&mut st2, &sp, &json!({"method": "skills/changed", "params": {}}), &em2);
        assert_eq!(reload.len(), 1);
        assert_eq!(reload[0]["method"], "skills/list");
        assert_eq!(reload[0]["params"]["forceReload"], true);
        assert!(ready_for_turn(&st2)); // background refresh does not block turns
        assert!(handle(&mut st2, &sp, &json!({"method": "skills/changed", "params": {}}), &em2).is_empty());
        assert!(st2.skills_dirty);
        let follow = handle(&mut st2, &sp, &json!({
            "id": reload[0]["id"],
            "result": {"data": [{"cwd": "/tmp", "skills": [{"name": "reloaded-skill", "description": "New", "path": "/u/new/SKILL.md", "scope": "user", "enabled": true}]}]}
        }), &em2);
        assert_eq!(follow.len(), 1);
        assert_eq!(follow[0]["method"], "skills/list");
        assert!(hub2.session_commands("s").unwrap().iter().any(|c| c.name == "reloaded-skill"));
        let status_cnt_after = hub2.store.events_since("s", 0, 100).unwrap().iter().filter(|e| matches!(e.body, EventBody::Status { .. })).count();
        assert_eq!(status_cnt_after, status_cnt_before);

        // Older Codex returning an error for skills/list degrades silently to built-in commands
        let (hub3, em3, _rx3) = crate::hub::test_emitter();
        let mut st3 = State::default();
        let init3 = st3.req(Pending::Init, "initialize", json!({}));
        let out3 = handle(&mut st3, &sp, &json!({"id": init3["id"], "result": {}}), &em3);
        handle(&mut st3, &sp, &json!({"id": out3[3]["id"], "result": {"thread": {"id": "thr-c"}}}), &em3);
        handle(&mut st3, &sp, &json!({"id": out3[2]["id"], "error": {"code": -32601, "message": "Method not found"}}), &em3);
        assert!(st3.skills_loaded);
        assert_eq!(hub3.info("s").unwrap().status, SessionStatus::Idle);
        assert!(!hub3.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(e.body, EventBody::Error { .. })));
        assert_eq!(hub3.session_commands("s").unwrap().len(), slash_commands().len());
    }

    #[test]
    fn isolated_codex_home_registers_extra_roots_before_thread_start() {
        let base = std::env::temp_dir().join(format!("yi-codex-extra-roots-{}", std::process::id()));
        let host_home = base.join("host_home");
        let host_skills = host_home.join(".codex").join("skills");
        let iso_home = base.join("isolated");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&host_skills).unwrap();
        std::fs::create_dir_all(&iso_home).unwrap();

        let empty_env = BTreeMap::new();
        assert!(extra_skill_roots_with_home(&empty_env, &host_home).is_empty());

        let same_env = BTreeMap::from([("CODEX_HOME".to_string(), host_home.join(".codex").display().to_string())]);
        assert!(extra_skill_roots_with_home(&same_env, &host_home).is_empty());

        let iso_env = BTreeMap::from([("CODEX_HOME".to_string(), iso_home.display().to_string())]);
        assert_eq!(extra_skill_roots_with_home(&iso_env, &host_home), vec![host_skills.display().to_string()]);
        let _ = std::fs::remove_dir_all(&base);

        // Both success and RPC error on Pending::ExtraRoots proceed to skills/list (forceReload) + thread/start
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        for err_case in [false, true] {
            let mut st = State {
                thread_params: json!({"cwd": "/tmp", "approvalPolicy": "on-request", "sandbox": "workspace-write"}),
                ..Default::default()
            };
            let req = st.req(Pending::ExtraRoots, "skills/extraRoots/set", json!({"extraRoots": ["/host/.codex/skills"]}));
            let resp = if err_case {
                json!({"id": req["id"], "error": {"code": -32601, "message": "Method not found"}})
            } else {
                json!({"id": req["id"], "result": {}})
            };
            let next = handle(&mut st, &sp, &resp, &em);
            assert_eq!(next.len(), 2);
            assert_eq!(next[0]["method"], "skills/list");
            assert_eq!(next[0]["params"]["forceReload"], true);
            assert_eq!(next[1]["method"], "thread/start");
        }
        assert!(!hub.store.events_since("s", 0, 100).unwrap().iter().any(|e| matches!(e.body, EventBody::Error { .. })));
    }

    #[test]
    fn codex_skill_rewriting_steer_and_builtin_slash() {
        let skill_a = CodexSkill {
            name: "my-skill".into(),
            display_name: "My Skill".into(),
            description: "desc".into(),
            path: "/skills/my-skill/SKILL.md".into(),
            scope: "user".into(),
        };
        let skill_b = CodexSkill {
            name: "other-skill".into(),
            display_name: String::new(),
            description: "other".into(),
            path: "/skills/other-skill/SKILL.md".into(),
            scope: "repo".into(),
        };
        let review_agent = CodexSkill {
            name: "review-agent".into(),
            display_name: String::new(),
            description: "review agent".into(),
            path: "/skills/review-agent/SKILL.md".into(),
            scope: "system".into(),
        };
        let skills = vec![skill_a.clone(), skill_b.clone(), review_agent.clone()];

        assert!(is_slash_command("/compact"));
        assert!(is_slash_command("  /review branch main"));
        assert!(is_slash_command("/init"));
        assert!(!is_slash_command("/review-agent check"));
        assert!(!is_slash_command("/my-skill do x"));

        let mut st = State {
            thread_id: Some("thr-1".into()),
            skills: skills.clone(),
            skills_loaded: true,
            ..Default::default()
        };

        // 1) Leading /<skill> rewrites to $<skill> and attaches UserInput::Skill
        let turn1 = start_turn(&mut st, &Prompt { text: "/my-skill do X".into(), images: vec![] });
        assert_eq!(turn1["method"], "turn/start");
        assert_eq!(turn1["params"]["input"], json!([
            {"type": "text", "text": "$my-skill do X", "text_elements": []},
            {"type": "skill", "name": "my-skill", "path": "/skills/my-skill/SKILL.md"}
        ]));

        // 2) Handoff and Bot sync prefixes stay intact and $other-skill inside them is ignored
        let with_handoff = "<yi-account-handoff>\nUser: used $other-skill\n</yi-account-handoff>\n\n<notes>\n$other-skill\n</notes>\n\n<soul-updated>\n$other-skill\n</soul-updated>\n\n<memories>\n$other-skill\n</memories>\n\n<connectors>\n$other-skill\n</connectors>\n\n<connectors-updated>\n$other-skill\n</connectors-updated>\n\n<sops>\n$other-skill\n</sops>\n\n<sops-updated summary=\"cleared\">\nRemoved $other-skill\n</sops-updated>\n\n/my-skill continue";
        let (rewritten, extra) = prepare_skill_inputs(with_handoff, &skills);
        assert_eq!(rewritten, "<yi-account-handoff>\nUser: used $other-skill\n</yi-account-handoff>\n\n<notes>\n$other-skill\n</notes>\n\n<soul-updated>\n$other-skill\n</soul-updated>\n\n<memories>\n$other-skill\n</memories>\n\n<connectors>\n$other-skill\n</connectors>\n\n<connectors-updated>\n$other-skill\n</connectors-updated>\n\n<sops>\n$other-skill\n</sops>\n\n<sops-updated summary=\"cleared\">\nRemoved $other-skill\n</sops-updated>\n\n$my-skill continue");
        assert_eq!(extra, vec![json!({"type": "skill", "name": "my-skill", "path": "/skills/my-skill/SKILL.md"})]);

        // 2b) First-turn <yi-session-naming> prefix is skipped so Codex /<skill> runs cleanly
        // and any $<skill> inside custom naming rules is never mis-triggered.
        let with_naming = "<yi-session-naming>\nThis session does not have a title yet.\nTitle naming rules:\nDo not echo $other-skill in titles.\n</yi-session-naming>\n\n/my-skill continue";
        let (rewritten_naming, extra_naming) = prepare_skill_inputs(with_naming, &skills);
        assert_eq!(
            rewritten_naming,
            "<yi-session-naming>\nThis session does not have a title yet.\nTitle naming rules:\nDo not echo $other-skill in titles.\n</yi-session-naming>\n\n$my-skill continue"
        );
        assert_eq!(
            extra_naming,
            vec![json!({"type": "skill", "name": "my-skill", "path": "/skills/my-skill/SKILL.md"})]
        );

        // 2c) Attributed `<yi-cmd name="subagent">` wrapper is skipped so Codex `/<skill>` inside body still resolves
        let with_cmd = "<yi-cmd name=\"subagent\">\nDelegate via spawn_subagent.\n</yi-cmd>\n\n/my-skill continue";
        let (rewritten_cmd, extra_cmd) = prepare_skill_inputs(with_cmd, &skills);
        assert_eq!(
            rewritten_cmd,
            "<yi-cmd name=\"subagent\">\nDelegate via spawn_subagent.\n</yi-cmd>\n\n$my-skill continue"
        );
        assert_eq!(
            extra_cmd,
            vec![json!({"type": "skill", "name": "my-skill", "path": "/skills/my-skill/SKILL.md"})]
        );

        // Unrecognized wrapper tag is NOT skipped as a prefix block
        let (rewritten_unknown, extra_unknown) = prepare_skill_inputs("<notes-custom>\nhi\n</notes-custom>\n\n/my-skill continue", &skills);
        assert_eq!(rewritten_unknown, "<notes-custom>\nhi\n</notes-custom>\n\n/my-skill continue");
        assert!(extra_unknown.is_empty());

        // 3) Combined /skill-a and $skill-b + duplicate mention deduplicated
        let (rewritten2, extra2) = prepare_skill_inputs("/my-skill with $other-skill and $my-skill", &skills);
        assert_eq!(rewritten2, "$my-skill with $other-skill and $my-skill");
        assert_eq!(extra2, vec![
            json!({"type": "skill", "name": "my-skill", "path": "/skills/my-skill/SKILL.md"}),
            json!({"type": "skill", "name": "other-skill", "path": "/skills/other-skill/SKILL.md"}),
        ]);

        // 4) Built-in slash commands still route to specialized methods, while /review-agent runs as skill
        let t_review = start_turn(&mut st, &Prompt { text: "/review".into(), images: vec![] });
        assert_eq!(t_review["method"], "review/start");
        let t_compact = start_turn(&mut st, &Prompt { text: "/compact".into(), images: vec![] });
        assert_eq!(t_compact["method"], "thread/compact/start");
        let t_init = start_turn(&mut st, &Prompt { text: "/init".into(), images: vec![] });
        assert_eq!(t_init["method"], "turn/start");
        let t_ra = start_turn(&mut st, &Prompt { text: "/review-agent check diff".into(), images: vec![] });
        assert_eq!(t_ra["method"], "turn/start");
        assert_eq!(t_ra["params"]["input"][0]["text"], "$review-agent check diff");
        assert_eq!(t_ra["params"]["input"][1]["name"], "review-agent");
    }

    #[test]
    fn turn_completed_resets_manual_compact_flag() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State { thread_id: Some("main".into()), ..Default::default() };

        let t_compact = start_turn(&mut st, &Prompt { text: "/compact".into(), images: vec![] });
        assert_eq!(t_compact["method"], "thread/compact/start");
        assert!(st.manual_compact);

        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t1"}})), &em);
        // Interrupted before contextCompaction item/completed arrived
        handle(&mut st, &sp, &note("turn/completed", "main", json!({"turn": {"id": "t1", "status": "interrupted"}})), &em);
        assert!(!st.manual_compact);

        // Later turn triggers automatic compaction: must be labeled "auto", not "manual"
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t2"}})), &em);
        handle(&mut st, &sp, &note("item/started", "main", json!({"item": {"type": "contextCompaction", "id": "cc-2"}})), &em);
        handle(&mut st, &sp, &note("item/completed", "main", json!({"item": {"type": "contextCompaction", "id": "cc-2"}})), &em);

        let compacts: Vec<(String, Option<String>)> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Compact { phase, trigger, .. } => Some((phase, trigger)),
                _ => None,
            })
            .collect();
        assert_eq!(compacts, vec![("start".into(), None), ("done".into(), Some("auto".into()))]);
    }

    #[test]
    fn late_register_spawns_updates_meta_and_nested_subagent_stays_off_main_timeline() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State { thread_id: Some("main".into()), ..Default::default() };

        // 1) Subagent turn/started arrives BEFORE parent register_spawns -> placeholder description is thread id
        handle(&mut st, &sp, &note("turn/started", "sub_late", json!({"turn":{"id":"st1"}})), &em);
        assert_eq!(hub.task_events("s", "sub_late", None).unwrap().description, "sub_late");

        // Parent later emits spawn item with agentPath and prompt -> updates description & prompt in subagent_meta
        handle(
            &mut st,
            &sp,
            &note(
                "item/started",
                "main",
                json!({"item":{"type":"subAgentActivity","id":"call_parent","kind":"started","agentThreadId":"sub_late","agentPath":"/root/explorer","prompt":"Audit proto types"}}),
            ),
            &em,
        );
        let updated = hub.task_events("s", "sub_late", None).unwrap();
        assert_eq!(updated.description, "explorer");
        assert_eq!(updated.prompt.as_deref(), Some("Audit proto types"));

        // 2) Nested subagent spawned inside `sub_late`: completion routes ToolResult into `sub_late` inspector, NOT main timeline
        handle(
            &mut st,
            &sp,
            &note(
                "item/started",
                "sub_late",
                json!({"item":{"type":"subAgentActivity","id":"call_nested","kind":"started","agentThreadId":"sub_child","agentPath":"/root/helper"}}),
            ),
            &em,
        );
        handle(&mut st, &sp, &note("turn/started", "sub_child", json!({"turn":{"id":"ct1"}})), &em);
        handle(&mut st, &sp, &note("item/completed", "sub_child", json!({"item":{"type":"agentMessage","id":"cm1","text":"CHILD-DONE"}})), &em);
        handle(&mut st, &sp, &note("turn/completed", "sub_child", json!({"turn":{"id":"ct1","status":"completed"}})), &em);

        let main_evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(!main_evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, .. } if id.contains("call_nested"))));
        let parent_sub = hub.task_events("s", "sub_late", None).unwrap();
        assert!(parent_sub.events.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, output, is_error: false } if id == "call_nested" && output == "CHILD-DONE")));
    }

    #[test]
    fn turn_error_deduplicates_matching_error_and_turn_completed() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State { thread_id: Some("main".into()), ..Default::default() };

        let errors = || -> Vec<String> {
            hub.store
                .events_since("s", 0, 100)
                .unwrap()
                .into_iter()
                .filter_map(|e| match e.body {
                    EventBody::Error { message, .. } => Some(message),
                    _ => None,
                })
                .collect()
        };

        // 1) error(willRetry: false, X) -> turn/completed(failed, X): emits X once
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t1"}})), &em);
        handle(
            &mut st,
            &sp,
            &note("error", "main", json!({"willRetry": false, "error": {"message": "workspace routing discovery timed out"}})),
            &em,
        );
        handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t1", "status": "failed", "error": {"message": "workspace routing discovery timed out"}}})),
            &em,
        );
        assert_eq!(errors(), vec!["workspace routing discovery timed out"]);
        assert_eq!(st.turn_error_emitted, None);

        // 2) error(willRetry: true, X) -> turn/completed(failed, X): retriable error was not emitted, so turn/completed emits X
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t2"}})), &em);
        handle(
            &mut st,
            &sp,
            &note("error", "main", json!({"willRetry": true, "error": {"message": "transient retry error"}})),
            &em,
        );
        handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t2", "status": "failed", "error": {"message": "transient retry error"}}})),
            &em,
        );
        assert_eq!(
            errors(),
            vec!["workspace routing discovery timed out", "transient retry error"]
        );

        // 3a) turn/completed(failed, Y) alone -> emits Y
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t3"}})), &em);
        handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t3", "status": "failed", "error": {"message": "standalone failure"}}})),
            &em,
        );
        // 3b) error(willRetry: false, A) -> turn/completed(failed, B): distinct messages both emitted
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t4"}})), &em);
        handle(
            &mut st,
            &sp,
            &note("error", "main", json!({"willRetry": false, "error": {"message": "error A"}})),
            &em,
        );
        handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t4", "status": "failed", "error": {"message": "error B"}}})),
            &em,
        );
        assert_eq!(
            errors(),
            vec![
                "workspace routing discovery timed out",
                "transient retry error",
                "standalone failure",
                "error A",
                "error B",
            ]
        );
    }

    #[test]
    fn turn_error_dedup_resets_across_turns_out_of_turn_errors_and_rpc_failures() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State { thread_id: Some("main".into()), ..Default::default() };

        let errors = || -> Vec<String> {
            hub.store
                .events_since("s", 0, 100)
                .unwrap()
                .into_iter()
                .filter_map(|e| match e.body {
                    EventBody::Error { message, .. } => Some(message),
                    _ => None,
                })
                .collect()
        };

        // Consecutive turns failing with identical error X emit once per turn (2 total)
        for tid in ["t1", "t2"] {
            handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": tid}})), &em);
            handle(
                &mut st,
                &sp,
                &note("error", "main", json!({"willRetry": false, "error": {"message": "same error"}})),
                &em,
            );
            handle(
                &mut st,
                &sp,
                &note("turn/completed", "main", json!({"turn": {"id": tid, "status": "failed", "error": {"message": "same error"}}})),
                &em,
            );
        }
        assert_eq!(errors(), vec!["same error", "same error"]);

        // Out-of-turn error (turn_id is None) must not suppress the next turn's identical turn/completed failure
        assert!(st.turn_id.is_none());
        handle(
            &mut st,
            &sp,
            &note("error", "main", json!({"willRetry": false, "error": {"message": "out of turn"}})),
            &em,
        );
        assert_eq!(st.turn_error_emitted, None);
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t3"}})), &em);
        handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t3", "status": "failed", "error": {"message": "out of turn"}}})),
            &em,
        );
        assert_eq!(errors(), vec!["same error", "same error", "out of turn", "out of turn"]);

        // Pending::Turn RPC error clears any recorded turn_error_emitted
        let req = start_turn(&mut st, &Prompt { text: "hello".into(), images: vec![] });
        let req_id = req["id"].as_u64().unwrap();
        handle(
            &mut st,
            &sp,
            &note("error", "main", json!({"willRetry": false, "error": {"message": "pre-rpc error"}})),
            &em,
        );
        assert_eq!(st.turn_error_emitted.as_deref(), Some("pre-rpc error"));
        handle(
            &mut st,
            &sp,
            &json!({"id": req_id, "error": {"code": -32603, "message": "rpc failed"}}),
            &em,
        );
        assert_eq!(st.turn_error_emitted, None);
        assert!(st.turn_id.is_none());
    }

    #[test]
    fn transient_retry_error_clears_live_stream_and_emits_coded_system_notice() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State { thread_id: Some("main".into()), ..Default::default() };

        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t-retry"}})), &em);
        handle(
            &mut st,
            &sp,
            &note("item/reasoning/summaryTextDelta", "main", json!({"itemId": "rs_1", "delta": "Checking dims"})),
            &em,
        );
        handle(
            &mut st,
            &sp,
            &note("item/agentMessage/delta", "main", json!({"itemId": "msg_aborted", "delta": "Partial mid-word"})),
            &em,
        );
        let snap = hub.live_snapshot("s").unwrap();
        assert_eq!(snap.text.len(), 1);
        assert_eq!(snap.thinking.len(), 1);

        // Retriable error clears stale live_text/live_thinking and records a structured retrying System event
        handle(
            &mut st,
            &sp,
            &note(
                "error",
                "main",
                json!({"willRetry": true, "error": {"message": "Reconnecting...\n  1/5", "additionalDetails": "HTTP 502"}}),
            ),
            &em,
        );
        assert!(hub.live_snapshot("s").unwrap().is_empty());
        assert_eq!(st.turn_error_emitted, None);

        // Blank retriable error falls back to session.retryingGeneric
        handle(
            &mut st,
            &sp,
            &note("error", "main", json!({"willRetry": true, "error": {"message": "   "}})),
            &em,
        );

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(!evs.iter().any(|e| matches!(&e.body, EventBody::Error { .. })));
        let retry_notices: Vec<(Option<String>, Option<String>)> = evs
            .iter()
            .filter_map(|e| match &e.body {
                EventBody::System { detail, .. } => Some((
                    detail.as_ref().map(|d| d.key.clone()),
                    detail.as_ref().and_then(|d| d.params.get("cause").and_then(Value::as_str).map(str::to_string)),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            retry_notices,
            vec![
                (Some("session.retrying".into()), Some("Reconnecting... 1/5".into())),
                (Some("session.retryingGeneric".into()), None),
            ]
        );

        // After retry recovers with a new itemId, only the new stream is visible and completes cleanly
        handle(
            &mut st,
            &sp,
            &note("item/agentMessage/delta", "main", json!({"itemId": "msg_recovered", "delta": "Complete answer"})),
            &em,
        );
        let snap2 = hub.live_snapshot("s").unwrap();
        assert_eq!(snap2.text.len(), 1);
        assert_eq!(snap2.text[0].id, "msg_recovered");
        assert_eq!(snap2.text[0].text, "Complete answer");
    }

    #[test]
    fn codex_retry_error_text_preserves_object_and_string_codex_error_info() {
        let (log_obj, ui_obj) = codex_retry_error_text(&json!({
            "message": "Reconnecting... 2/5",
            "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 429}}
        }));
        assert!(
            log_obj.contains("Reconnecting... 2/5")
                && log_obj.contains(r#"code={"httpConnectionFailed":{"httpStatusCode":429}}"#),
            "got {log_obj}"
        );
        assert_eq!(ui_obj.as_deref(), Some("Reconnecting... 2/5"));

        // Object-only codexErrorInfo without message/additionalDetails still populates log_detail
        let (log_only_code, ui_none) = codex_retry_error_text(&json!({
            "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": 502}}
        }));
        assert_eq!(
            log_only_code,
            r#"code={"responseStreamDisconnected":{"httpStatusCode":502}}"#
        );
        assert_eq!(ui_none, None);

        // String codexErrorInfo still formats cleanly
        let (log_str, _) = codex_retry_error_text(&json!({
            "message": "Rate limited",
            "codexErrorInfo": "usageLimitExceeded"
        }));
        assert_eq!(log_str, "Rate limited | code=usageLimitExceeded");
    }

    #[test]
    fn turn_completed_defers_turn_end_while_steer_in_flight_and_promotes_failed_steer() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State {
            thread_id: Some("main".into()),
            turn_id: Some("t1".into()),
            skills_loaded: true,
            ..Default::default()
        };

        let turn_end_count = || -> usize {
            hub.store
                .events_since("s", 0, 100)
                .unwrap()
                .iter()
                .filter(|e| matches!(e.body, EventBody::TurnEnd { .. }))
                .count()
        };

        // 1) Failed in-flight steer after turn/completed promotes straight to turn/start with no premature TurnEnd
        let steer_req = st.req(
            Pending::Steer,
            "turn/steer",
            json!({"threadId": "main", "expectedTurnId": "t1", "input": []}),
        );
        let steer_id = steer_req["id"].as_u64().unwrap();
        st.steers.insert(
            steer_id,
            Prompt {
                text: "steer_msg".into(),
                images: vec![],
            },
        );

        let outs = handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t1", "status": "completed"}})),
            &em,
        );
        assert!(outs.is_empty());
        assert_eq!(turn_end_count(), 0, "TurnEnd must be deferred while steer is in flight");
        assert!(st.deferred_turn_end.is_some());

        let outs = handle(
            &mut st,
            &sp,
            &json!({"id": steer_id, "error": {"code": -32000, "message": "turn already completed"}}),
            &em,
        );
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0]["method"], "turn/start");
        assert_eq!(outs[0]["params"]["input"][0]["text"], "steer_msg");
        assert_eq!(turn_end_count(), 0, "no premature TurnEnd between promoted turns");
        assert!(st.deferred_turn_end.is_none());
        assert_eq!(st.turn_id.as_deref(), Some(""));

        // 2) Successful in-flight steer after turn/completed releases the deferred TurnEnd
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t2"}})), &em);
        let steer2 = st.req(
            Pending::Steer,
            "turn/steer",
            json!({"threadId": "main", "expectedTurnId": "t2", "input": []}),
        );
        let steer2_id = steer2["id"].as_u64().unwrap();
        st.steers.insert(
            steer2_id,
            Prompt {
                text: "accepted_steer".into(),
                images: vec![],
            },
        );
        handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t2", "status": "completed"}})),
            &em,
        );
        assert_eq!(turn_end_count(), 0);
        let outs = handle(&mut st, &sp, &json!({"id": steer2_id, "result": {}}), &em);
        assert!(outs.is_empty());
        assert_eq!(turn_end_count(), 1, "deferred TurnEnd must fire once steers drain cleanly");
        assert!(st.deferred_turn_end.is_none());
    }

    #[test]
    fn interrupt_clears_steers_queue_and_deferred_turn_end_without_ghost_turn() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State {
            thread_id: Some("main".into()),
            turn_id: Some("t1".into()),
            skills_loaded: true,
            ..Default::default()
        };

        // 1) Active turn with in-flight steer and queued prompt -> Interrupt clears both
        let steer_req = st.req(
            Pending::Steer,
            "turn/steer",
            json!({"threadId": "main", "expectedTurnId": "t1", "input": []}),
        );
        let steer_id = steer_req["id"].as_u64().unwrap();
        st.steers.insert(
            steer_id,
            Prompt {
                text: "steer_msg".into(),
                images: vec![],
            },
        );
        st.queue.push(Prompt {
            text: "queued_msg".into(),
            images: vec![],
        });

        let int_out = handle_interrupt(&mut st, &em);
        assert_eq!(int_out.len(), 1);
        assert_eq!(int_out[0]["method"], "turn/interrupt");
        assert_eq!(int_out[0]["params"], json!({"threadId": "main", "turnId": "t1"}));
        assert!(st.steers.is_empty());
        assert!(st.queue.is_empty());

        // Late error response for the cleared steer must neither launch a ghost turn nor emit an error
        let late = handle(
            &mut st,
            &sp,
            &json!({"id": steer_id, "error": {"code": -32000, "message": "turn interrupted"}}),
            &em,
        );
        assert!(late.is_empty());
        assert!(st.queue.is_empty());
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(!evs.iter().any(|e| matches!(e.body, EventBody::Error { .. })));

        // 2) Interrupt arriving while TurnEnd was deferred (turn_id == None) closes the turn cleanly
        let steer2 = st.req(
            Pending::Steer,
            "turn/steer",
            json!({"threadId": "main", "expectedTurnId": "t1", "input": []}),
        );
        let steer2_id = steer2["id"].as_u64().unwrap();
        st.steers.insert(
            steer2_id,
            Prompt {
                text: "late_steer".into(),
                images: vec![],
            },
        );
        handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t1", "status": "completed"}})),
            &em,
        );
        assert!(st.turn_id.is_none());
        assert!(st.deferred_turn_end.is_some());

        let int_out2 = handle_interrupt(&mut st, &em);
        assert!(int_out2.is_empty());
        assert!(st.steers.is_empty());
        assert!(st.deferred_turn_end.is_none());
        let evs2 = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs2.iter().any(|e| matches!(
            &e.body,
            EventBody::TurnEnd { stop_reason: Some(r), .. } if r == "interrupted"
        )));
    }

    #[test]
    fn interrupt_during_turn_start_fires_when_turn_id_arrives() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();

        // 1) turn/started delivers real turn_id -> immediately emits turn/interrupt
        let mut st = State {
            thread_id: Some("main".into()),
            skills_loaded: true,
            ..Default::default()
        };
        let _start = start_turn(
            &mut st,
            &Prompt {
                text: "hello".into(),
                images: vec![],
            },
        );
        assert_eq!(st.turn_id.as_deref(), Some(""));

        let int_out = handle_interrupt(&mut st, &em);
        assert!(int_out.is_empty(), "cannot send turn/interrupt before turn_id is known");
        assert!(st.pending_interrupt);

        let started_out = handle(
            &mut st,
            &sp,
            &note("turn/started", "main", json!({"turn": {"id": "t42"}})),
            &em,
        );
        assert_eq!(started_out.len(), 1);
        assert_eq!(started_out[0]["method"], "turn/interrupt");
        assert_eq!(started_out[0]["params"], json!({"threadId": "main", "turnId": "t42"}));
        assert!(!st.pending_interrupt);

        // 2) Pending::Turn response delivers real turn_id first -> fires once; later turn/started does not duplicate
        let start2 = start_turn(
            &mut st,
            &Prompt {
                text: "second".into(),
                images: vec![],
            },
        );
        let start2_id = start2["id"].as_u64().unwrap();
        assert!(handle_interrupt(&mut st, &em).is_empty());
        assert!(st.pending_interrupt);

        let resp_out = handle(
            &mut st,
            &sp,
            &json!({"id": start2_id, "result": {"turn": {"id": "t99"}}}),
            &em,
        );
        assert_eq!(resp_out.len(), 1);
        assert_eq!(resp_out[0]["method"], "turn/interrupt");
        assert_eq!(resp_out[0]["params"], json!({"threadId": "main", "turnId": "t99"}));
        assert!(!st.pending_interrupt);

        let dup_out = handle(
            &mut st,
            &sp,
            &note("turn/started", "main", json!({"turn": {"id": "t99"}})),
            &em,
        );
        assert!(dup_out.is_empty(), "pending interrupt must not fire twice");
    }

    #[test]
    fn failed_steers_preserve_rpc_id_order_across_mid_turn_and_post_turn_failures() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let sp = spec();
        let mut st = State {
            thread_id: Some("main".into()),
            turn_id: Some("t1".into()),
            skills_loaded: true,
            ..Default::default()
        };

        let turn_end_count = || -> usize {
            hub.store
                .events_since("s", 0, 100)
                .unwrap()
                .iter()
                .filter(|e| matches!(e.body, EventBody::TurnEnd { .. }))
                .count()
        };

        // S1 fails mid-turn while st.turn_id is still Some("t1"): must remain in failed_steers, not flushed prematurely
        let s1_req = st.req(
            Pending::Steer,
            "turn/steer",
            json!({"threadId": "main", "expectedTurnId": "t1", "input": []}),
        );
        let s1_id = s1_req["id"].as_u64().unwrap();
        st.steers.insert(s1_id, Prompt { text: "S1".into(), images: vec![] });

        let mid = handle(
            &mut st,
            &sp,
            &json!({"id": s1_id, "error": {"code": -32000, "message": "steer rejected"}}),
            &em,
        );
        assert!(mid.is_empty());
        assert!(st.queue.is_empty(), "failed steer must stay in failed_steers while turn is active");
        assert!(st.failed_steers.contains_key(&s1_id));

        // S2 is sent later, turn/completed arrives while S2 is in flight, then S2 fails
        let s2_req = st.req(
            Pending::Steer,
            "turn/steer",
            json!({"threadId": "main", "expectedTurnId": "t1", "input": []}),
        );
        let s2_id = s2_req["id"].as_u64().unwrap();
        st.steers.insert(s2_id, Prompt { text: "S2".into(), images: vec![] });

        let comp = handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t1", "status": "completed"}})),
            &em,
        );
        assert!(comp.is_empty());
        assert_eq!(turn_end_count(), 0);

        let after_s2 = handle(
            &mut st,
            &sp,
            &json!({"id": s2_id, "error": {"code": -32000, "message": "turn completed"}}),
            &em,
        );
        assert_eq!(after_s2.len(), 1);
        assert_eq!(after_s2[0]["method"], "turn/start");
        assert_eq!(after_s2[0]["params"]["input"][0]["text"], "S1", "S1 must run before S2");
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].text, "S2");
        assert_eq!(turn_end_count(), 0);

        // When S1 finishes, S2 runs next with no premature TurnEnd between them
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t2"}})), &em);
        let after_s1_turn = handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t2", "status": "completed"}})),
            &em,
        );
        assert_eq!(after_s1_turn.len(), 1);
        assert_eq!(after_s1_turn[0]["method"], "turn/start");
        assert_eq!(after_s1_turn[0]["params"]["input"][0]["text"], "S2");
        assert_eq!(turn_end_count(), 0);

        // Once S2 completes, TurnEnd finally fires
        handle(&mut st, &sp, &note("turn/started", "main", json!({"turn": {"id": "t3"}})), &em);
        let done = handle(
            &mut st,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t3", "status": "completed"}})),
            &em,
        );
        assert!(done.is_empty());
        assert_eq!(turn_end_count(), 1);
    }

    #[tokio::test]
    async fn aborted_and_limit_hit_turn_completed_clear_failed_steers_and_queue() {
        let sp = spec();

        // 1) Interrupted turn clears failed steers, in-flight steers, and queued prompts
        let (hub1, em1, _rx1) = crate::hub::test_emitter();
        let mut st1 = State {
            thread_id: Some("main".into()),
            turn_id: Some("t1".into()),
            skills_loaded: true,
            ..Default::default()
        };
        let s1 = st1.req(
            Pending::Steer,
            "turn/steer",
            json!({"threadId": "main", "expectedTurnId": "t1", "input": []}),
        );
        let s1_id = s1["id"].as_u64().unwrap();
        st1.steers.insert(s1_id, Prompt { text: "S1".into(), images: vec![] });
        handle(
            &mut st1,
            &sp,
            &json!({"id": s1_id, "error": {"code": -32000, "message": "turn interrupted"}}),
            &em1,
        );
        st1.queue.push(Prompt { text: "Q1".into(), images: vec![] });

        let out1 = handle(
            &mut st1,
            &sp,
            &note("turn/completed", "main", json!({"turn": {"id": "t1", "status": "interrupted"}})),
            &em1,
        );
        assert!(out1.is_empty(), "interrupted turn must not launch a ghost follow-up turn");
        assert!(st1.queue.is_empty());
        assert!(st1.steers.is_empty());
        assert!(st1.failed_steers.is_empty());
        let evs1 = hub1.store.events_since("s", 0, 100).unwrap();
        assert!(evs1.iter().any(|e| matches!(
            &e.body,
            EventBody::TurnEnd { stop_reason: Some(r), .. } if r == "interrupted"
        )));

        // 2) Usage-limit-hit turn clears failed steers and queued prompts with zero ghost turns
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = State {
            thread_id: Some("main".into()),
            turn_id: Some("t2".into()),
            skills_loaded: true,
            ..Default::default()
        };
        let s2 = st2.req(
            Pending::Steer,
            "turn/steer",
            json!({"threadId": "main", "expectedTurnId": "t2", "input": []}),
        );
        let s2_id = s2["id"].as_u64().unwrap();
        st2.steers.insert(s2_id, Prompt { text: "S2".into(), images: vec![] });
        handle(
            &mut st2,
            &sp,
            &json!({"id": s2_id, "error": {"code": -32000, "message": "rate limited"}}),
            &em2,
        );
        st2.queue.push(Prompt { text: "Q2".into(), images: vec![] });

        let out2 = handle(
            &mut st2,
            &sp,
            &note(
                "turn/completed",
                "main",
                json!({
                    "turn": {
                        "id": "t2",
                        "status": "failed",
                        "error": {"message": "You've hit your usage limit", "codexErrorInfo": "usageLimitExceeded"}
                    }
                }),
            ),
            &em2,
        );
        assert!(out2.is_empty(), "limit-hit turn must not launch a ghost follow-up turn");
        assert!(st2.queue.is_empty());
        assert!(st2.steers.is_empty());
        assert!(st2.failed_steers.is_empty());
        let evs2 = hub2.store.events_since("s", 0, 100).unwrap();
        assert!(evs2.iter().any(|e| matches!(&e.body, EventBody::RateLimit { phase, .. } if phase == "hit")));
        assert!(evs2.iter().any(|e| matches!(
            &e.body,
            EventBody::TurnEnd { stop_reason: Some(r), .. } if r == "failed"
        )));
    }

    struct CodexChaosRng(u64);

    impl CodexChaosRng {
        fn new(seed: u64) -> Self {
            Self(seed)
        }

        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            debug_assert!(upper > 0);
            (self.next_u64() % (upper as u64)) as usize
        }

        fn gen_bool(&mut self, num: u64, den: u64) -> bool {
            (self.next_u64() % den) < num
        }
    }

    struct CodexChaosTurn {
        rpc_id: u64,
        turn_id: String,
        rpc_replied: bool,
        started_sent: bool,
        interrupt_sent: bool,
    }

    struct CodexChaosSteer {
        rpc_id: u64,
        expected_turn_id: String,
        prompt_text: String,
    }

    struct CodexChaosSim {
        seed: u64,
        hub: std::sync::Arc<crate::hub::Hub>,
        em: Emitter,
        _rx: mpsc::UnboundedReceiver<crate::adapters::AdapterCmd>,
        spec: StartSpec,
        st: State,
        turn_seq: u64,
        msg_seq: u64,
        approval_seq: u64,
        active_turn: Option<CodexChaosTurn>,
        in_flight_steers: std::collections::VecDeque<CodexChaosSteer>,
        rejected_turns: HashSet<String>,
        open_approvals: Vec<String>,
        committed: Vec<String>,
        executed: Vec<String>,
        settling_abort: bool,
        // Coverage counters
        steers_sent: usize,
        steers_accepted_pre_end: usize,
        steers_rejected_pre_end: usize,
        steers_accepted_post_end: usize,
        steers_rejected_post_end: usize,
        approvals_opened: usize,
        interrupts_run: usize,
        interrupts_during_turn_start: usize,
        interrupts_during_deferred_end: usize,
        rate_limits_hit: usize,
    }

    impl CodexChaosSim {
        fn new(seed: u64) -> Self {
            let (hub, em, _rx) = crate::hub::test_emitter();
            let spec = spec();
            let st = State {
                thread_id: Some("main".into()),
                skills_loaded: true,
                // Past reset timestamp keeps RateLimit handling deterministic with zero external probes.
                rate_limits: json!({"primary": {"usedPercent": 100, "resetsAt": 1}}),
                ..Default::default()
            };
            Self {
                seed,
                hub,
                em,
                _rx,
                spec,
                st,
                turn_seq: 0,
                msg_seq: 0,
                approval_seq: 0,
                active_turn: None,
                in_flight_steers: std::collections::VecDeque::new(),
                rejected_turns: HashSet::new(),
                open_approvals: Vec::new(),
                committed: Vec::new(),
                executed: Vec::new(),
                settling_abort: false,
                steers_sent: 0,
                steers_accepted_pre_end: 0,
                steers_rejected_pre_end: 0,
                steers_accepted_post_end: 0,
                steers_rejected_post_end: 0,
                approvals_opened: 0,
                interrupts_run: 0,
                interrupts_during_turn_start: 0,
                interrupts_during_deferred_end: 0,
                rate_limits_hit: 0,
            }
        }

        fn turn_end_count(&self) -> usize {
            self.hub
                .store
                .events_since("s", 0, 10_000)
                .unwrap()
                .iter()
                .filter(|e| matches!(e.body, EventBody::TurnEnd { .. }))
                .count()
        }

        fn record_outgoing(&mut self, outs: Vec<Value>) {
            for msg in outs {
                match msg["method"].as_str() {
                    Some("turn/start") => {
                        let rpc_id = msg["id"].as_u64().expect("turn/start id");
                        let text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .expect("turn/start input text")
                            .to_string();
                        assert!(
                            !self.settling_abort,
                            "seed={}: ghost turn/start emitted for {text:?} after abort/interrupt",
                            self.seed
                        );
                        assert!(
                            self.active_turn.is_none(),
                            "seed={}: overlapping turn/start for {text:?}",
                            self.seed
                        );
                        self.turn_seq += 1;
                        self.active_turn = Some(CodexChaosTurn {
                            rpc_id,
                            turn_id: format!("t{}", self.turn_seq),
                            rpc_replied: false,
                            started_sent: false,
                            interrupt_sent: false,
                        });
                        self.executed.push(text);
                    }
                    Some("turn/steer") => {
                        let rpc_id = msg["id"].as_u64().expect("turn/steer id");
                        let expected_turn_id = msg["params"]["expectedTurnId"]
                            .as_str()
                            .expect("expectedTurnId")
                            .to_string();
                        let prompt_text = msg["params"]["input"][0]["text"]
                            .as_str()
                            .expect("steer input text")
                            .to_string();
                        self.steers_sent += 1;
                        self.in_flight_steers.push_back(CodexChaosSteer {
                            rpc_id,
                            expected_turn_id,
                            prompt_text,
                        });
                    }
                    Some("turn/interrupt") => {
                        if let Some(t) = self.active_turn.as_mut() {
                            if msg["params"]["turnId"].as_str() == Some(t.turn_id.as_str()) {
                                assert!(
                                    !t.interrupt_sent,
                                    "seed={}: duplicate turn/interrupt for {}",
                                    self.seed,
                                    t.turn_id
                                );
                                t.interrupt_sent = true;
                            }
                        }
                    }
                    None if !msg["id"].is_null() => {
                        let rid = msg["id"].to_string();
                        self.open_approvals.retain(|x| x != &rid);
                    }
                    _ => {}
                }
            }
        }

        fn check_invariants(&self) {
            assert_eq!(
                self.hub.info("s").unwrap().pending_permissions,
                self.st.approvals.len() as u32,
                "seed={}: hub pending_permissions out of sync with st.approvals",
                self.seed
            );
            if !self.settling_abort {
                assert!(
                    self.executed.len() <= self.committed.len()
                        && self.committed[..self.executed.len()] == self.executed[..],
                    "seed={}: FIFO violation! executed={:?}, committed={:?}",
                    self.seed,
                    self.executed,
                    self.committed
                );
            }
        }

        fn deliver(&mut self, v: Value, allow_aborted_turn_end: bool) {
            let prev_ends = self.turn_end_count();
            let outs = handle(&mut self.st, &self.spec, &v, &self.em);
            self.record_outgoing(outs);
            if ready_for_turn(&self.st) && !self.st.queue.is_empty() {
                let prompt = self.st.queue.remove(0);
                let m = start_turn(&mut self.st, &prompt);
                self.record_outgoing(vec![m]);
            }
            let new_ends = self.turn_end_count();
            assert!(
                new_ends <= prev_ends + 1,
                "seed={}: duplicate TurnEnd emitted in one step ({prev_ends} -> {new_ends})",
                self.seed
            );
            if new_ends > prev_ends && !allow_aborted_turn_end {
                assert!(
                    self.st.steers.is_empty(),
                    "seed={}: TurnEnd emitted while in-flight steers remain: {:?}",
                    self.seed,
                    self.st.steers.keys().collect::<Vec<_>>()
                );
                assert!(
                    self.st.turn_id.is_none(),
                    "seed={}: TurnEnd emitted with active turn_id {:?}",
                    self.seed,
                    self.st.turn_id
                );
                assert!(
                    self.st.deferred_turn_end.is_none(),
                    "seed={}: deferred_turn_end leaked after TurnEnd",
                    self.seed
                );
            }
            self.check_invariants();
        }

        fn send_prompt(&mut self) {
            self.msg_seq += 1;
            let text = format!("msg-{}", self.msg_seq);
            self.committed.push(text.clone());
            let outs = handle_send(
                &mut self.st,
                &self.em,
                Prompt {
                    text,
                    images: vec![],
                },
            );
            self.record_outgoing(outs);
            self.check_invariants();
        }

        fn deliver_turn_rpc_ok(&mut self) {
            let Some((rpc_id, turn_id)) = self
                .active_turn
                .as_mut()
                .filter(|t| !t.rpc_replied)
                .map(|t| {
                    t.rpc_replied = true;
                    (t.rpc_id, t.turn_id.clone())
                })
            else {
                return;
            };
            self.deliver(
                json!({"id": rpc_id, "result": {"turn": {"id": turn_id}}}),
                false,
            );
        }

        fn deliver_turn_started(&mut self) {
            let Some(turn_id) = self
                .active_turn
                .as_mut()
                .filter(|t| !t.started_sent)
                .map(|t| {
                    t.started_sent = true;
                    t.turn_id.clone()
                })
            else {
                return;
            };
            self.deliver(
                note("turn/started", "main", json!({"turn": {"id": turn_id}})),
                false,
            );
        }

        fn deliver_turn_completed_ok(&mut self) {
            let ready = self
                .active_turn
                .as_ref()
                .is_some_and(|t| t.rpc_replied && t.started_sent);
            if !ready {
                return;
            }
            let turn = self.active_turn.take().unwrap();
            self.open_approvals.clear();
            self.deliver(
                note(
                    "turn/completed",
                    "main",
                    json!({"turn": {"id": turn.turn_id, "status": "completed"}}),
                ),
                false,
            );
        }

        fn deliver_next_steer(&mut self, rng: &mut CodexChaosRng) {
            let Some(steer) = self.in_flight_steers.pop_front() else {
                return;
            };
            let tracked = self.st.steers.contains_key(&steer.rpc_id);
            let turn_still_open = self.st.turn_id.is_some();
            let already_rejected_turn = self.rejected_turns.contains(&steer.expected_turn_id);
            let accept = !already_rejected_turn && rng.gen_bool(1, 2);

            if accept {
                if tracked && !self.settling_abort {
                    if turn_still_open {
                        self.steers_accepted_pre_end += 1;
                    } else {
                        self.steers_accepted_post_end += 1;
                    }
                    self.executed.push(steer.prompt_text.clone());
                }
                self.deliver(json!({"id": steer.rpc_id, "result": {}}), false);
            } else {
                self.rejected_turns.insert(steer.expected_turn_id.clone());
                if tracked && !self.settling_abort {
                    if turn_still_open {
                        self.steers_rejected_pre_end += 1;
                    } else {
                        self.steers_rejected_post_end += 1;
                    }
                }
                self.deliver(
                    json!({
                        "id": steer.rpc_id,
                        "error": {"code": -32000, "message": "turn steer rejected"}
                    }),
                    false,
                );
            }
        }

        fn open_approval(&mut self, rng: &mut CodexChaosRng) {
            if matches!(self.st.turn_id.as_deref(), None | Some("")) {
                return;
            }
            self.approval_seq += 1;
            let id_num = 10_000 + self.approval_seq;
            let rid = id_num.to_string();
            let req = match rng.gen_range(3) {
                0 => json!({
                    "id": id_num,
                    "method": "item/commandExecution/requestApproval",
                    "params": {"threadId": "main", "command": format!("echo {id_num}")}
                }),
                1 => json!({
                    "id": id_num,
                    "method": "item/fileChange/requestApproval",
                    "params": {"threadId": "main", "reason": "patch"}
                }),
                _ => json!({
                    "id": id_num,
                    "method": "item/tool/requestUserInput",
                    "params": {
                        "threadId": "main",
                        "questions": [{"id": "q1", "question": "Proceed?", "options": [{"label": "Yes"}]}]
                    }
                }),
            };
            self.approvals_opened += 1;
            self.open_approvals.push(rid);
            self.deliver(req, false);
        }

        fn resolve_one_approval(&mut self, rng: &mut CodexChaosRng) {
            if self.open_approvals.is_empty() {
                return;
            }
            let idx = rng.gen_range(self.open_approvals.len());
            let rid = self.open_approvals.remove(idx);
            if rng.gen_bool(1, 2) {
                // User answers via AdapterCmd::Permission path
                if let Some(a) = self.st.approvals.remove(&rid) {
                    let option_id = if a.method == "item/tool/requestUserInput" {
                        QUESTION_ANSWER.to_string()
                    } else {
                        "accept".to_string()
                    };
                    self.em.event(EventBody::PermissionResolved {
                        request_id: rid,
                        option_id,
                        answers: vec![],
                    });
                }
                self.check_invariants();
            } else {
                // Server resolves via notification
                let rpc_id: Value = rid
                    .parse::<u64>()
                    .map(|n| json!(n))
                    .unwrap_or_else(|_| json!(rid));
                self.deliver(
                    note("serverRequest/resolved", "main", json!({"requestId": rpc_id})),
                    false,
                );
            }
        }

        fn trigger_interrupt_and_settle(&mut self, rng: &mut CodexChaosRng) {
            self.interrupts_run += 1;
            if self.st.turn_id.as_deref() == Some("") {
                self.interrupts_during_turn_start += 1;
            }
            if self.st.deferred_turn_end.is_some() {
                self.interrupts_during_deferred_end += 1;
            }

            let expect_turn_end =
                self.st.turn_id.is_some() || self.st.deferred_turn_end.is_some();
            let prev_ends = self.turn_end_count();
            self.settling_abort = true;

            let outs = handle_interrupt(&mut self.st, &self.em);
            self.record_outgoing(outs);
            assert!(self.st.queue.is_empty(), "seed={}: queue must clear on interrupt", self.seed);
            assert!(self.st.steers.is_empty(), "seed={}: steers must clear on interrupt", self.seed);
            assert!(
                self.st.failed_steers.is_empty(),
                "seed={}: failed_steers must clear on interrupt",
                self.seed
            );
            assert!(
                self.st.approvals.is_empty(),
                "seed={}: approvals must clear on interrupt",
                self.seed
            );
            assert!(
                self.st.deferred_turn_end.is_none(),
                "seed={}: deferred_turn_end must clear on interrupt",
                self.seed
            );
            assert_eq!(
                self.hub.info("s").unwrap().pending_permissions,
                0,
                "seed={}: pending_permissions must be 0 immediately after interrupt",
                self.seed
            );
            self.open_approvals.clear();

            // Settle any in-flight turn/start and turn/steer responses in randomized order.
            if let Some(t) = self.active_turn.as_ref() {
                if !t.rpc_replied && !t.started_sent && rng.gen_bool(1, 3) {
                    // Case A: turn/start itself rejects with RPC error.
                    let rpc_id = t.rpc_id;
                    self.active_turn = None;
                    self.deliver(
                        json!({"id": rpc_id, "error": {"code": -32000, "message": "interrupted"}}),
                        true,
                    );
                } else {
                    // Case B: randomize order of Pending::Turn result vs turn/started.
                    if rng.gen_bool(1, 2) {
                        self.deliver_turn_rpc_ok();
                        self.deliver_turn_started();
                    } else {
                        self.deliver_turn_started();
                        self.deliver_turn_rpc_ok();
                    }
                    assert!(
                        self.active_turn.as_ref().is_some_and(|t| t.interrupt_sent),
                        "seed={}: turn/interrupt must have fired once turn_id was known",
                        self.seed
                    );
                    assert!(
                        !self.st.pending_interrupt,
                        "seed={}: pending_interrupt must clear once turn/interrupt fires",
                        self.seed
                    );

                    // Deliver some late steers before turn/completed and the rest after.
                    let split = if self.in_flight_steers.is_empty() {
                        0
                    } else {
                        rng.gen_range(self.in_flight_steers.len() + 1)
                    };
                    for _ in 0..split {
                        self.deliver_next_steer(rng);
                    }
                    let turn = self.active_turn.take().unwrap();
                    let status = if rng.gen_bool(3, 4) {
                        "interrupted"
                    } else {
                        "completed"
                    };
                    self.deliver(
                        note(
                            "turn/completed",
                            "main",
                            json!({"turn": {"id": turn.turn_id, "status": status}}),
                        ),
                        true,
                    );
                }
            }
            while !self.in_flight_steers.is_empty() {
                self.deliver_next_steer(rng);
            }

            assert!(self.st.turn_id.is_none(), "seed={}: turn_id leaked after interrupt settle", self.seed);
            assert!(self.st.queue.is_empty(), "seed={}: queue leaked after interrupt settle", self.seed);
            assert!(self.st.steers.is_empty(), "seed={}: steers leaked after interrupt settle", self.seed);
            assert!(
                self.st.failed_steers.is_empty(),
                "seed={}: failed_steers leaked after interrupt settle",
                self.seed
            );
            assert!(
                self.st.approvals.is_empty(),
                "seed={}: approvals leaked after interrupt settle",
                self.seed
            );
            assert!(
                self.st.deferred_turn_end.is_none(),
                "seed={}: deferred_turn_end leaked after interrupt settle",
                self.seed
            );
            assert!(
                !self.st.pending_interrupt,
                "seed={}: pending_interrupt leaked after interrupt settle",
                self.seed
            );
            assert_eq!(
                self.hub.info("s").unwrap().pending_permissions,
                0,
                "seed={}: pending_permissions non-zero after interrupt settle",
                self.seed
            );
            assert_eq!(
                self.turn_end_count(),
                prev_ends + usize::from(expect_turn_end),
                "seed={}: unexpected TurnEnd count after interrupt settle (expect_turn_end={expect_turn_end})",
                self.seed
            );

            self.settling_abort = false;
            self.committed.clear();
            self.executed.clear();
            self.rejected_turns.clear();
        }

        fn trigger_rate_limit_and_settle(&mut self, rng: &mut CodexChaosRng) {
            let Some(turn) = self.active_turn.as_ref() else {
                return;
            };
            self.rate_limits_hit += 1;
            self.settling_abort = true;

            if !turn.rpc_replied && !turn.started_sent {
                let rpc_id = turn.rpc_id;
                self.active_turn = None;
                self.open_approvals.clear();
                self.deliver(
                    json!({
                        "id": rpc_id,
                        "error": {
                            "code": -32000,
                            "message": "You've hit your usage limit",
                            "data": {"codexErrorInfo": "usageLimitExceeded"}
                        }
                    }),
                    true,
                );
            } else {
                self.deliver_turn_rpc_ok();
                self.deliver_turn_started();
                let turn = self.active_turn.take().unwrap();
                self.open_approvals.clear();
                self.deliver(
                    note(
                        "turn/completed",
                        "main",
                        json!({
                            "turn": {
                                "id": turn.turn_id,
                                "status": "failed",
                                "error": {
                                    "message": "You've hit your usage limit",
                                    "codexErrorInfo": "usageLimitExceeded"
                                }
                            }
                        }),
                    ),
                    true,
                );
            }
            while !self.in_flight_steers.is_empty() {
                self.deliver_next_steer(rng);
            }

            assert!(self.st.turn_id.is_none(), "seed={}: turn_id leaked after rate limit", self.seed);
            assert!(self.st.queue.is_empty(), "seed={}: queue leaked after rate limit", self.seed);
            assert!(self.st.steers.is_empty(), "seed={}: steers leaked after rate limit", self.seed);
            assert!(
                self.st.failed_steers.is_empty(),
                "seed={}: failed_steers leaked after rate limit",
                self.seed
            );
            assert!(self.st.approvals.is_empty(), "seed={}: approvals leaked after rate limit", self.seed);
            assert_eq!(self.hub.info("s").unwrap().pending_permissions, 0);

            self.settling_abort = false;
            self.committed.clear();
            self.executed.clear();
            self.rejected_turns.clear();
        }

        fn drain_to_quiescence(&mut self, rng: &mut CodexChaosRng) {
            for _ in 0..256 {
                if self.active_turn.is_none()
                    && self.in_flight_steers.is_empty()
                    && self.st.turn_id.is_none()
                    && self.st.queue.is_empty()
                    && self.st.steers.is_empty()
                    && self.st.failed_steers.is_empty()
                    && self.st.approvals.is_empty()
                {
                    break;
                }
                if !self.open_approvals.is_empty() && rng.gen_bool(1, 2) {
                    self.resolve_one_approval(rng);
                    continue;
                }
                if !self.in_flight_steers.is_empty() && (self.active_turn.is_none() || rng.gen_bool(1, 2)) {
                    self.deliver_next_steer(rng);
                    continue;
                }
                if let Some(t) = self.active_turn.as_ref() {
                    if !t.rpc_replied && !t.started_sent {
                        if rng.gen_bool(1, 2) {
                            self.deliver_turn_rpc_ok();
                        } else {
                            self.deliver_turn_started();
                        }
                    } else if !t.rpc_replied {
                        self.deliver_turn_rpc_ok();
                    } else if !t.started_sent {
                        self.deliver_turn_started();
                    } else {
                        self.deliver_turn_completed_ok();
                    }
                    continue;
                }
                panic!(
                    "seed={}: quiescence stall! turn_id={:?} queue={} steers={} failed={} approvals={}",
                    self.seed,
                    self.st.turn_id,
                    self.st.queue.len(),
                    self.st.steers.len(),
                    self.st.failed_steers.len(),
                    self.st.approvals.len()
                );
            }

            assert!(self.st.turn_id.is_none(), "seed={}: turn_id remained active", self.seed);
            assert!(self.st.queue.is_empty(), "seed={}: queue not drained", self.seed);
            assert!(self.st.steers.is_empty(), "seed={}: steers not drained", self.seed);
            assert!(self.st.failed_steers.is_empty(), "seed={}: failed_steers not drained", self.seed);
            assert!(self.st.deferred_turn_end.is_none(), "seed={}: deferred_turn_end stuck", self.seed);
            assert!(self.st.approvals.is_empty(), "seed={}: approvals not drained", self.seed);
            assert_eq!(self.hub.info("s").unwrap().pending_permissions, 0);
            assert_eq!(
                self.executed, self.committed,
                "seed={}: committed prompts did not execute in strict FIFO order without drops",
                self.seed
            );
        }
    }

    #[tokio::test]
    async fn chaos_codex_steer_turn_end_fifo_commutativity_64_seeds() {
        let mut total_steers = 0usize;
        let mut total_accept_pre = 0usize;
        let mut total_reject_pre = 0usize;
        let mut total_accept_post = 0usize;
        let mut total_reject_post = 0usize;
        let mut total_approvals = 0usize;

        for seed in 0..64u64 {
            let mut rng = CodexChaosRng::new(seed ^ 0xC0DE_0001_5EED_F1F0);
            let mut sim = CodexChaosSim::new(seed);

            for _ in 0..35 {
                match rng.gen_range(10) {
                    0..=2 => sim.send_prompt(),
                    3 => sim.deliver_turn_rpc_ok(),
                    4 => sim.deliver_turn_started(),
                    5..=6 => sim.deliver_next_steer(&mut rng),
                    7 => sim.deliver_turn_completed_ok(),
                    8 => sim.open_approval(&mut rng),
                    _ => sim.resolve_one_approval(&mut rng),
                }
            }
            sim.drain_to_quiescence(&mut rng);

            total_steers += sim.steers_sent;
            total_accept_pre += sim.steers_accepted_pre_end;
            total_reject_pre += sim.steers_rejected_pre_end;
            total_accept_post += sim.steers_accepted_post_end;
            total_reject_post += sim.steers_rejected_post_end;
            total_approvals += sim.approvals_opened;
        }

        assert!(total_steers >= 30, "expected steers to be exercised, got {total_steers}");
        assert!(total_accept_pre > 0, "expected pre-turn-end accepted steers");
        assert!(total_reject_pre > 0, "expected pre-turn-end rejected steers");
        assert!(total_accept_post > 0, "expected post-turn-end accepted steers");
        assert!(total_reject_post > 0, "expected post-turn-end rejected steers");
        assert!(total_approvals > 0, "expected approval requests to be exercised");
    }

    #[tokio::test]
    async fn chaos_codex_interrupt_and_rate_limit_commutativity_64_seeds() {
        let mut total_interrupts = 0usize;
        let mut total_during_start = 0usize;
        let mut total_during_deferred = 0usize;
        let mut total_rate_limits = 0usize;

        for seed in 0..64u64 {
            let mut rng = CodexChaosRng::new(seed ^ 0xC0DE_0002_147E_A807);
            let mut sim = CodexChaosSim::new(seed);

            for _ in 0..40 {
                // Bias toward hitting deferred_turn_end and pre-turn/started interrupts as well as mid-turn.
                if sim.st.deferred_turn_end.is_some() && rng.gen_bool(1, 2) {
                    sim.trigger_interrupt_and_settle(&mut rng);
                    continue;
                }
                match rng.gen_range(12) {
                    0..=2 => sim.send_prompt(),
                    3 => sim.deliver_turn_rpc_ok(),
                    4 => sim.deliver_turn_started(),
                    5 => sim.deliver_next_steer(&mut rng),
                    6..=7 => sim.deliver_turn_completed_ok(),
                    8 => sim.open_approval(&mut rng),
                    9 => sim.resolve_one_approval(&mut rng),
                    10 => sim.trigger_interrupt_and_settle(&mut rng),
                    _ => sim.trigger_rate_limit_and_settle(&mut rng),
                }
            }
            sim.drain_to_quiescence(&mut rng);

            total_interrupts += sim.interrupts_run;
            total_during_start += sim.interrupts_during_turn_start;
            total_during_deferred += sim.interrupts_during_deferred_end;
            total_rate_limits += sim.rate_limits_hit;
        }

        assert!(total_interrupts >= 60, "expected interrupts to be exercised, got {total_interrupts}");
        assert!(
            total_during_start > 0,
            "expected interrupts during pending turn/start (turn_id == \"\")"
        );
        assert!(
            total_during_deferred > 0,
            "expected interrupts while TurnEnd was deferred for in-flight steers"
        );
        assert!(total_rate_limits > 0, "expected rate-limit hits to be exercised");
    }
}
