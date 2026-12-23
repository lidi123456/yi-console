//! Native RPC adapter for Pi coding agent (`pi --mode rpc`).
//! Protocol reference: Pi's `docs/rpc.md`, `docs/rpc-commands.md`, `docs/json.md`, and `docs/rpc-extension-ui.md`.
//! Transport: strict LF-delimited JSONL over stdin/stdout.

pub mod bridge;

use crate::adapters::{AdapterCmd, JsonProc, Prompt, StartSpec};
use crate::hub::Emitter;
use crate::util::now_ms;
use bridge::{PiBridgeGuard, PERM_TITLE_PREFIX};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;
use yi_proto::*;

const THINKING_ORDER: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seg {
    Agent,
    Thought,
}

#[derive(Debug, Clone)]
enum PendingCmd {
    InitState,
    InitModels,
    InitLevels,
    InitCommands,
    Prompt,
    Steer,
    ClearQueue,
    SetModel(String),
    SetEffort(String),
    Compact { started: i64 },
    Stats,
    Abort,
}

#[derive(Clone)]
struct PendingSteer {
    rpc_id: String,
    send_seq: u64,
    prompt: Prompt,
    acked: bool,
}

#[derive(Debug, Clone)]
enum PendingUiKind {
    Confirm { is_edit: bool },
    Select,
    Input,
}

#[derive(Default)]
struct State {
    next_id: u64,
    pending: HashMap<String, PendingCmd>,
    init_state_done: bool,
    init_models_done: bool,
    init_commands_done: bool,
    ready: bool,
    running: bool,
    compacting: Option<i64>,
    perm: String,
    current_model: Option<String>,
    want_model: Option<String>,
    switching_model: Option<String>,
    queued_model: Option<String>,
    current_effort: Option<String>,
    models: Vec<ModelOption>,
    /// Skill names discovered from Pi's `get_commands` (stored lowercase without `skill:` prefix)
    /// so user `/<skill>` prompts are rewritten to `/skill:<skill>` before sending to Pi.
    skill_names: HashSet<String>,
    send_seq: u64,
    queue: Vec<(u64, Prompt)>,
    /// Mid-turn `steer` prompts sent to Pi that have not yet been confirmed consumed via `queue_update`.
    pending_steers: Vec<PendingSteer>,
    /// True while a `clear_queue` RPC is in flight so queued prompts wait for Pi's steering queue to empty.
    clearing_queue: bool,
    /// Held `TurnEnd` `(stop_reason, model)` while in-flight `steer` RPCs settle at turn-end boundaries.
    deferred_turn_end: Option<(String, Option<String>)>,
    seg: Option<(Seg, String, String)>,
    seg_n: u64,
    /// Active tool calls tracked by `toolCallId` so `tool_execution_end` can attach diffs to the right call.
    tools: HashMap<String, (String, String, Value)>,
    /// Open `extension_ui_request` dialogs waiting for a user decision.
    pending_ui: HashMap<String, PendingUiKind>,
    /// Last assistant model reported in `message_end` during the current turn.
    last_turn_model: Option<String>,
    /// Whether the current turn emitted a manual/auto compaction via `compaction_start`.
    compaction_event_open: bool,
    /// Last user-visible error message emitted on assistant `stopReason == "error"` to avoid double-reporting.
    turn_aborted: bool,
}

impl State {
    fn req(&mut self, kind: PendingCmd, mut payload: Value) -> Value {
        self.next_id += 1;
        let id = format!("pi-{}", self.next_id);
        payload["id"] = json!(id);
        self.pending.insert(id, kind);
        payload
    }

    fn next_send_seq(&mut self) -> u64 {
        self.send_seq += 1;
        self.send_seq
    }

    fn insert_queued(&mut self, seq: u64, prompt: Prompt) {
        let pos = self.queue.partition_point(|(s, _)| *s <= seq);
        self.queue.insert(pos, (seq, prompt));
    }

    fn ready_to_prompt(&self) -> bool {
        self.ready
            && !self.running
            && self.compacting.is_none()
            && self.switching_model.is_none()
            && !self.clearing_queue
            && self.pending_steers.is_empty()
            && !self.pending.values().any(|p| matches!(p, PendingCmd::Abort))
    }
}

/// Valid Pi `--session-id` values accept ASCII letters, digits, `.`, `_`, and `-`, starting and ending with alnum.
pub(crate) fn is_valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
}

/// Format a Pi `Model` object as `provider/id` (or plain `id` when provider is absent/unknown).
pub(crate) fn format_model_id(provider: Option<&str>, id: Option<&str>) -> Option<String> {
    let id = id?.trim();
    if id.is_empty() || id == "unknown" {
        return None;
    }
    match provider.map(str::trim).filter(|p| !p.is_empty() && *p != "unknown") {
        Some(p) => Some(format!("{p}/{id}")),
        None => Some(id.to_string()),
    }
}

/// Split a `"provider/modelId"` string into `(provider, modelId)`.
pub(crate) fn split_model_id(full: &str) -> Option<(&str, &str)> {
    let (p, m) = full.split_once('/')?;
    if p.is_empty() || m.is_empty() {
        return None;
    }
    Some((p, m))
}

/// Parse Pi's `get_available_models` `data.models` array into unified `ModelOption` entries.
pub fn parse_models(arr: &Value) -> Vec<ModelOption> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for m in arr.as_array().into_iter().flatten() {
        let provider = m["provider"].as_str();
        let raw_id = m["id"].as_str();
        let Some(full_id) = format_model_id(provider, raw_id) else {
            continue;
        };
        if !seen.insert(full_id.clone()) {
            continue;
        }
        let name = m["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_id.unwrap_or(&full_id))
            .to_string();
        let description = provider.unwrap_or("").to_string();
        let efforts = parse_model_efforts(m);
        out.push(ModelOption {
            id: full_id,
            name,
            description,
            resolved: String::new(),
            efforts,
            default_effort: String::new(),
        });
    }
    out
}

fn parse_model_efforts(m: &Value) -> Vec<String> {
    if let Some(map) = m["thinkingLevelMap"].as_object() {
        let mut levels: Vec<String> = THINKING_ORDER
            .iter()
            .filter(|&&lvl| map.get(lvl).is_some_and(|v| !v.is_null()))
            .map(|&lvl| lvl.to_string())
            .collect();
        if !levels.is_empty() {
            return levels;
        }
        // Fallback if a model defines non-standard keys in thinkingLevelMap
        for (k, v) in map {
            if !v.is_null() {
                levels.push(k.clone());
            }
        }
        if !levels.is_empty() {
            return levels;
        }
    }
    if m["reasoning"].as_bool() == Some(true) {
        return vec![
            "off".into(),
            "minimal".into(),
            "low".into(),
            "medium".into(),
            "high".into(),
        ];
    }
    vec![]
}

/// Parse Pi's `get_commands` `data.commands` array into `SlashCommand` items plus the lowercase skill set.
pub(crate) fn parse_commands(arr: &Value) -> (Vec<SlashCommand>, HashSet<String>) {
    let mut cmds = Vec::new();
    let mut skills = HashSet::new();
    for c in arr.as_array().into_iter().flatten() {
        let Some(raw_name) = c["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let source = c["source"].as_str().unwrap_or("");
        let raw_desc = c["description"].as_str().unwrap_or("");
        let scope_raw = c["sourceInfo"]["scope"].as_str().unwrap_or("");
        if source == "skill" || raw_name.starts_with("skill:") {
            let clean = raw_name
                .strip_prefix("skill:")
                .unwrap_or(raw_name)
                .trim_start_matches('/')
                .to_string();
            if clean.is_empty() {
                continue;
            }
            skills.insert(clean.to_ascii_lowercase());
            let scope = match scope_raw {
                "project" => "repo",
                "user" => "user",
                _ => "system",
            };
            cmds.push(SlashCommand {
                name: clean,
                description: crate::util::truncate(raw_desc, 200),
                hint: String::new(),
                kind: Some("skill".into()),
                display_name: None,
                scope: Some(scope.into()),
            });
        } else {
            let clean = raw_name.trim_start_matches('/').to_string();
            // Skip built-in TUI-only commands that are not meaningful in structured chat mode
            if matches!(clean.as_str(), "mcp" | "llama") {
                continue;
            }
            cmds.push(SlashCommand {
                name: clean,
                description: crate::util::truncate(raw_desc, 200),
                hint: String::new(),
                kind: None,
                display_name: None,
                scope: (scope_raw == "project").then(|| "repo".into()),
            });
        }
    }
    (cmds, skills)
}

/// Rewrite a leading `/<skill>` invocation into Pi's `/skill:<skill>` syntax when `<skill>` is a known Pi skill.
pub(crate) fn rewrite_skill_prompt(text: &str, skills: &HashSet<String>) -> String {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix('/') else {
        return text.to_string();
    };
    if rest.starts_with("skill:") {
        return text.to_string();
    }
    let end = rest
        .find(|c: char| c.is_whitespace())
        .unwrap_or(rest.len());
    let token = &rest[..end];
    if token.is_empty() || token.contains('/') {
        return text.to_string();
    }
    if skills.contains(&token.to_ascii_lowercase()) {
        format!("/skill:{rest}")
    } else {
        text.to_string()
    }
}

/// Split `/compact` and optional trailing custom instructions.
pub(crate) fn split_compact(text: &str) -> Option<Option<String>> {
    let t = text.trim();
    if t.eq_ignore_ascii_case("/compact") {
        return Some(None);
    }
    let rest = t
        .strip_prefix("/compact")
        .or_else(|| t.strip_prefix("/COMPACT"))?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let extra = rest.trim();
    Some((!extra.is_empty()).then(|| extra.to_string()))
}

pub fn build_args(spec: &StartSpec, bridge_ext: Option<&std::path::Path>) -> Vec<String> {
    let mut a = vec!["--mode".into(), "rpc".into()];
    // Only auto-approve project-local extensions/MCP in explicit bypass mode so untrusted
    // repositories respect the user's `~/.pi/agent/trust.json` and `defaultProjectTrust`.
    if spec.permission_mode == "bypass" {
        a.push("--approve".into());
    }
    if let Some(r) = &spec.resume {
        let resolved = super::history::find_pi_file(r);
        if spec.fork_session {
            a.push("--fork".into());
            a.push(
                resolved
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| r.clone()),
            );
        } else if let Some(path) = resolved {
            a.extend(["--session".into(), path.to_string_lossy().into_owned()]);
        } else if is_valid_session_id(r) {
            a.extend(["--session-id".into(), r.clone()]);
        }
    } else if let Some(id) = &spec.session_id {
        if is_valid_session_id(id) {
            a.extend(["--session-id".into(), id.clone()]);
        }
    }
    if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
        a.extend(["--model".into(), m.clone()]);
    }
    if let Some(e) = spec.effort.as_ref().filter(|e| !e.is_empty()) {
        a.extend(["--thinking".into(), e.clone()]);
    }
    let sys = crate::adapters::system_text(spec);
    if !sys.is_empty() {
        a.extend(["--append-system-prompt".into(), sys]);
    }
    if let Some(ext) = bridge_ext {
        a.extend(["-e".into(), ext.to_string_lossy().into_owned()]);
    }
    a.extend(spec.extra_args.iter().cloned());
    a
}

pub async fn run(spec: StartSpec, em: Emitter, mut rx: mpsc::UnboundedReceiver<AdapterCmd>) {
    let bridge = match PiBridgeGuard::prepare(
        &spec.mcp_servers,
        &spec.allow_mcp,
        &spec.permission_mode,
    ) {
        Ok(b) => Some(b),
        Err(e) => {
            crate::warn!("failed to prepare Pi bridge extension: {e:#}");
            None
        }
    };
    let args = build_args(&spec, bridge.as_ref().map(|b| b.extension_path.as_path()));
    let mut env = spec.env.clone();
    if let Some(b) = &bridge {
        env.insert(
            "YI_PI_CONFIG_FILE".into(),
            b.config_path.to_string_lossy().into_owned(),
        );
        env.insert(
            "YI_PI_PERM_FILE".into(),
            b.perm_path.to_string_lossy().into_owned(),
        );
    }
    let mut p = match JsonProc::spawn_with_env(&spec.program, &args, &spec.cwd, &env, &spec.env_unset) {
        Ok(p) => p,
        Err(e) => {
            return em.exited_coded(
                ErrorDetail::new("process.spawnFailed")
                    .param("program", spec.tool.as_str())
                    .param("cause", e.to_string()),
                format!("Failed to start {}: {e}", spec.tool.as_str()),
            );
        }
    };

    let local_skills: HashSet<String> = crate::skills::scan_tool_skills_with_home(
        &AgentId::builtin(crate::agents::pi::ID),
        &spec.cwd,
        spec.data_dir.as_deref(),
        &crate::paths::home(),
    )
    .into_iter()
    .map(|s| s.name.to_ascii_lowercase())
    .collect();
    let mut st = State {
        perm: spec.permission_mode.clone(),
        want_model: spec.model.clone().filter(|m| !m.is_empty()),
        current_effort: spec.effort.clone().filter(|e| !e.is_empty()),
        skill_names: local_skills,
        ..Default::default()
    };

    for (kind, payload) in [
        (PendingCmd::InitState, json!({"type": "get_state"})),
        (PendingCmd::InitModels, json!({"type": "get_available_models"})),
        (PendingCmd::InitLevels, json!({"type": "get_available_thinking_levels"})),
        (PendingCmd::InitCommands, json!({"type": "get_commands"})),
    ] {
        let req = st.req(kind, payload);
        let _ = p.send(&req).await;
    }

    let mut killed = false;
    loop {
        tokio::select! {
            line = p.stdout.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                let outs = handle_line(&mut st, &spec, &v, &em);
                for out in outs {
                    let _ = p.send(&out).await;
                }
                if let Some(m) = next_model(&mut st) {
                    let _ = p.send(&m).await;
                }
                drain_queue(&mut st, &em, &mut p).await;
            }
            cmd = rx.recv() => match cmd {
                Some(AdapterCmd::Send(next)) => {
                    if st.pending_ui.is_empty() {
                        em.status(SessionStatus::Running, None);
                    }
                    let outs = handle_send(&mut st, &em, next);
                    for out in outs {
                        let _ = p.send(&out).await;
                    }
                    drain_queue(&mut st, &em, &mut p).await;
                }
                Some(AdapterCmd::SetModel(model)) => {
                    if st.ready {
                        if let Some(req) = request_model(&mut st, model) {
                            let _ = p.send(&req).await;
                        }
                    } else {
                        st.want_model = Some(model);
                    }
                }
                Some(AdapterCmd::SetEffort(effort)) => {
                    let level = if effort.is_empty() { "medium".to_string() } else { effort };
                    let req = st.req(
                        PendingCmd::SetEffort(level.clone()),
                        json!({"type": "set_thinking_level", "level": level}),
                    );
                    let _ = p.send(&req).await;
                }
                Some(AdapterCmd::SetPermissionMode(mode)) => {
                    st.perm = mode.clone();
                    if let Some(b) = &bridge {
                        b.set_perm_mode(&mode);
                    }
                    // Immediately auto-approve matching pending confirm dialogs when relaxing mode
                    let auto_ids: Vec<String> = st
                        .pending_ui
                        .iter()
                        .filter_map(|(rid, kind)| match kind {
                            PendingUiKind::Confirm { is_edit }
                                if mode == "bypass" || (mode == "acceptEdits" && *is_edit) =>
                            {
                                Some(rid.clone())
                            }
                            _ => None,
                        })
                        .collect();
                    for rid in auto_ids {
                        st.pending_ui.remove(&rid);
                        let _ = p.send(&json!({"type": "extension_ui_response", "id": rid, "confirmed": true})).await;
                        em.event(EventBody::PermissionResolved {
                            request_id: rid,
                            option_id: "allow_once".into(),
                            answers: vec![],
                        });
                    }
                }
                Some(AdapterCmd::Permission { request_id, option_id, answers }) => {
                    if let Some(kind) = st.pending_ui.remove(&request_id) {
                        let resp = build_ui_response(&request_id, &kind, &option_id, &answers);
                        let _ = p.send(&resp).await;
                        em.event(EventBody::PermissionResolved {
                            request_id,
                            option_id,
                            answers,
                        });
                    }
                }
                Some(AdapterCmd::Interrupt) => {
                    for out in handle_interrupt(&mut st, &em) {
                        let _ = p.send(&out).await;
                    }
                }
                Some(AdapterCmd::Kill) | None => {
                    killed = true;
                    break;
                }
                Some(_) => {}
            }
        }
    }

    flush(&mut st, &em);
    drop(bridge);
    let msg = p.finish(killed).await;
    em.exited(msg);
}

fn handle_interrupt(st: &mut State, em: &Emitter) -> Vec<Value> {
    let mut out = Vec::new();
    st.queue.clear();
    st.pending_steers.clear();
    let deferred = st.deferred_turn_end.take();
    st.turn_aborted = st.running;
    cancel_pending_ui(st, em, &mut out);
    st.clearing_queue = true;
    out.push(st.req(PendingCmd::ClearQueue, json!({"type": "clear_queue"})));
    out.push(st.req(PendingCmd::Abort, json!({"type": "abort"})));
    if !st.running {
        if let Some((_, model)) = deferred {
            em.event(EventBody::TurnEnd {
                stop_reason: Some("cancelled".into()),
                model,
            });
        }
    }
    out
}

fn handle_send(st: &mut State, em: &Emitter, next: Prompt) -> Vec<Value> {
    let seq = st.next_send_seq();
    if st.running
        && !st.clearing_queue
        && st.pending_ui.is_empty()
        && st.queue.is_empty()
        && !next.text.trim_start().starts_with('/')
    {
        let msg = rewrite_skill_prompt(&next.text, &st.skill_names);
        let mut payload = json!({"type": "steer", "message": msg});
        if !next.images.is_empty() {
            payload["images"] = json!(prompt_images(&next));
        }
        let req = st.req(PendingCmd::Steer, payload);
        let rpc_id = req["id"].as_str().unwrap_or("").to_string();
        st.pending_steers.push(PendingSteer {
            rpc_id,
            send_seq: seq,
            prompt: next,
            acked: false,
        });
        return vec![req];
    }
    if !st.ready_to_prompt() {
        st.insert_queued(seq, next);
        return vec![];
    }
    start_prompt(st, em, next)
}

async fn drain_queue(st: &mut State, em: &Emitter, p: &mut JsonProc) {
    if st.ready_to_prompt() && !st.queue.is_empty() {
        let (_, next) = st.queue.remove(0);
        em.status(SessionStatus::Running, None);
        for req in start_prompt(st, em, next) {
            let _ = p.send(&req).await;
        }
    }
}

fn drain_pending_ui(st: &mut State, em: &Emitter) {
    for (rid, _) in st.pending_ui.drain() {
        em.event(EventBody::PermissionResolved {
            request_id: rid,
            option_id: "cancelled".into(),
            answers: vec![],
        });
    }
}

fn cancel_pending_ui(st: &mut State, em: &Emitter, out: &mut Vec<Value>) {
    let mut rids: Vec<String> = st.pending_ui.keys().cloned().collect();
    rids.sort();
    for rid in rids {
        st.pending_ui.remove(&rid);
        out.push(json!({"type": "extension_ui_response", "id": rid, "cancelled": true}));
        em.event(EventBody::PermissionResolved {
            request_id: rid,
            option_id: "cancelled".into(),
            answers: vec![],
        });
    }
}

/// Move unconsumed mid-turn steers back into `st.queue` in original send order and ask Pi to clear its queue
/// so recovered messages run as normal `prompt` turns rather than staying stranded after `agent_settled`.
fn recover_uninjected_steers(st: &mut State) -> Option<Value> {
    if st.pending_steers.is_empty() {
        return None;
    }
    for entry in std::mem::take(&mut st.pending_steers) {
        st.insert_queued(entry.send_seq, entry.prompt);
    }
    st.clearing_queue = true;
    Some(st.req(PendingCmd::ClearQueue, json!({"type": "clear_queue"})))
}

/// Settle turn-end state once all in-flight `PendingCmd::Steer` RPCs have responded.
fn settle_post_turn_steers(st: &mut State, em: &Emitter, out: &mut Vec<Value>) {
    if st.running {
        return;
    }
    if st.pending.values().any(|p| matches!(p, PendingCmd::Steer)) {
        return;
    }
    if !st.pending_steers.is_empty() {
        if let Some(clear) = recover_uninjected_steers(st) {
            out.push(clear);
        }
        return;
    }
    if !st.queue.is_empty() || st.clearing_queue {
        return;
    }
    if let Some((stop_reason, model)) = st.deferred_turn_end.take() {
        em.event(EventBody::TurnEnd {
            stop_reason: Some(stop_reason),
            model,
        });
    }
}

fn start_prompt(st: &mut State, em: &Emitter, p: Prompt) -> Vec<Value> {
    st.deferred_turn_end = None;
    if let Some(custom) = split_compact(&p.text) {
        let started = now_ms();
        st.compacting = Some(started);
        st.compaction_event_open = false;
        let mut payload = json!({"type": "compact"});
        if let Some(inst) = custom {
            payload["customInstructions"] = json!(inst);
        }
        em.event(EventBody::Compact {
            phase: "start".into(),
            trigger: Some("manual".into()),
            pre_tokens: None,
            post_tokens: None,
            duration_ms: None,
        });
        st.compaction_event_open = true;
        return vec![st.req(PendingCmd::Compact { started }, payload)];
    }

    st.running = true;
    st.turn_aborted = false;
    st.last_turn_model = None;
    let msg = rewrite_skill_prompt(&p.text, &st.skill_names);
    let mut payload = json!({"type": "prompt", "message": msg});
    if !p.images.is_empty() {
        payload["images"] = json!(prompt_images(&p));
    }
    vec![st.req(PendingCmd::Prompt, payload)]
}

fn prompt_images(p: &Prompt) -> Vec<Value> {
    p.images
        .iter()
        .map(|i| {
            json!({
                "type": "image",
                "data": i.data,
                "mimeType": i.mime_type,
            })
        })
        .collect()
}

fn request_model(st: &mut State, model: String) -> Option<Value> {
    if st.switching_model.is_some() {
        st.queued_model = Some(model);
        return None;
    }
    st.queued_model = None;
    build_set_model(st, &model)
}

fn next_model(st: &mut State) -> Option<Value> {
    if st.switching_model.is_some() || !st.ready {
        return None;
    }
    let m = st.queued_model.take()?;
    build_set_model(st, &m)
}

fn build_set_model(st: &mut State, model: &str) -> Option<Value> {
    let (provider, model_id) = split_model_id(model)?;
    st.switching_model = Some(model.to_string());
    Some(st.req(
        PendingCmd::SetModel(model.to_string()),
        json!({
            "type": "set_model",
            "provider": provider,
            "modelId": model_id,
        }),
    ))
}

fn handle_line(st: &mut State, spec: &StartSpec, v: &Value, em: &Emitter) -> Vec<Value> {
    let mut out = Vec::new();
    match v["type"].as_str().unwrap_or("") {
        "response" => handle_response(st, spec, v, em, &mut out),
        "extension_ui_request" => handle_ui_request(st, v, em),
        "agent_start" => {
            st.running = true;
            if st.pending_ui.is_empty() {
                em.status(SessionStatus::Running, None);
            }
        }
        "message_update" => {
            let ev = &v["assistantMessageEvent"];
            match ev["type"].as_str().unwrap_or("") {
                "text_delta" => {
                    if let Some(delta) = ev["delta"].as_str() {
                        chunk(st, em, Seg::Agent, delta);
                    }
                }
                "thinking_delta" => {
                    if let Some(delta) = ev["delta"].as_str() {
                        chunk(st, em, Seg::Thought, delta);
                    }
                }
                "text_end" => {
                    if let Some(content) = ev["content"].as_str() {
                        commit_seg(st, em, Seg::Agent, content);
                    } else {
                        flush(st, em);
                    }
                }
                "thinking_end" => {
                    if let Some(content) = ev["content"].as_str() {
                        commit_seg(st, em, Seg::Thought, content);
                    } else {
                        flush(st, em);
                    }
                }
                _ => {}
            }
        }
        "message_end" => {
            let msg = &v["message"];
            if msg["role"].as_str() == Some("assistant") {
                flush(st, em);
                if let Some(m) = format_model_id(msg["provider"].as_str(), msg["model"].as_str()) {
                    st.last_turn_model = Some(m);
                }
                if let Some(usage) = parse_usage(&msg["usage"]) {
                    em.event(EventBody::Usage { usage });
                }
                if msg["stopReason"].as_str() == Some("error") {
                    if let Some(err) = msg["errorMessage"].as_str().filter(|s| !s.is_empty()) {
                        if crate::adapters::is_usage_limit_text(err) {
                            em.event(crate::adapters::limit_hit(None, None));
                        }
                        em.event(EventBody::error(err.to_string()));
                    }
                } else if msg["stopReason"].as_str() == Some("aborted") {
                    st.turn_aborted = true;
                }
            }
        }
        "tool_execution_start" => {
            flush(st, em);
            let id = v["toolCallId"].as_str().unwrap_or("").to_string();
            let name = v["toolName"].as_str().unwrap_or("tool").to_string();
            let input = v["args"].clone();
            let title = tool_title(&name, &input);
            st.tools.insert(id.clone(), (name.clone(), title.clone(), input.clone()));
            em.event(EventBody::ToolCall {
                id,
                name,
                title,
                input,
                diffs: vec![],
            });
        }
        "tool_execution_end" => {
            let id = v["toolCallId"].as_str().unwrap_or("").to_string();
            let name = v["toolName"].as_str().unwrap_or("tool").to_string();
            let is_error = v["isError"].as_bool().unwrap_or(false);
            let result = &v["result"];
            let output = extract_content_text(&result["content"]);
            if let Some(diff) = result["details"]["diff"].as_str().filter(|d| !d.is_empty()) {
                if let Some((orig_name, title, input)) = st.tools.get(&id).cloned() {
                    let path = input["path"]
                        .as_str()
                        .or_else(|| input["file_path"].as_str())
                        .unwrap_or("")
                        .to_string();
                    em.event(EventBody::ToolCall {
                        id: id.clone(),
                        name: orig_name,
                        title,
                        input,
                        diffs: vec![FileDiff {
                            path,
                            old_text: None,
                            new_text: None,
                            unified: Some(diff.to_string()),
                        }],
                    });
                }
            }
            if let Some(u) = parse_usage(&result["usage"]) {
                em.event(EventBody::Usage { usage: u });
            }
            st.tools.remove(&id);
            let _ = name;
            em.event(EventBody::ToolResult {
                id,
                output: crate::util::truncate(&output, 64 * 1024),
                is_error,
            });
        }
        "compaction_start" => {
            let trigger = compaction_trigger(v["reason"].as_str());
            if !st.compaction_event_open {
                st.compacting = Some(now_ms());
                st.compaction_event_open = true;
                em.event(EventBody::Compact {
                    phase: "start".into(),
                    trigger: Some(trigger),
                    pre_tokens: None,
                    post_tokens: None,
                    duration_ms: None,
                });
            }
        }
        "compaction_end" => {
            let trigger = compaction_trigger(v["reason"].as_str());
            let started = st.compacting.take();
            st.compaction_event_open = false;
            let duration_ms = started.and_then(|s| u64::try_from((now_ms() - s).max(0)).ok());
            let aborted = v["aborted"].as_bool().unwrap_or(false);
            let res = &v["result"];
            if !res.is_null() {
                if let Some(u) = parse_usage(&res["usage"]) {
                    em.event(EventBody::Usage { usage: u });
                }
                em.event(EventBody::Compact {
                    phase: "done".into(),
                    trigger: Some(trigger),
                    pre_tokens: res["tokensBefore"].as_u64(),
                    post_tokens: res["estimatedTokensAfter"].as_u64(),
                    duration_ms,
                });
            } else {
                let phase = if aborted { "cancelled" } else { "failed" };
                em.event(EventBody::Compact {
                    phase: phase.into(),
                    trigger: Some(trigger),
                    pre_tokens: None,
                    post_tokens: None,
                    duration_ms,
                });
                if let Some(err) = v["errorMessage"].as_str().filter(|s| !s.is_empty()) {
                    em.event(EventBody::error(err.to_string()));
                }
            }
            out.push(st.req(PendingCmd::Stats, json!({"type": "get_session_stats"})));
        }
        "session_info_changed" => {
            if let Some(name) = v["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                em.title_if_empty(name);
            }
        }
        "thinking_level_changed" => {
            if let Some(lvl) = v["level"].as_str() {
                st.current_effort = Some(lvl.to_string());
            }
        }
        "extension_error" => {
            if let Some(err) = v["error"].as_str().filter(|s| !s.is_empty()) {
                em.event(EventBody::error_coded(
                    ErrorDetail::new("agent.piExtensionError").param("cause", err),
                    format!("Pi extension error: {err}"),
                ));
            }
        }
        "queue_update" => {
            if let Some(steering) = v["steering"].as_array() {
                let acked = st.pending_steers.iter().filter(|s| s.acked).count();
                if steering.len() < acked {
                    let mut to_drop = acked - steering.len();
                    st.pending_steers.retain(|s| {
                        if s.acked && to_drop > 0 {
                            to_drop -= 1;
                            false
                        } else {
                            true
                        }
                    });
                }
            }
        }
        "agent_settled" => {
            drain_pending_ui(st, em);
            flush(st, em);
            let aborted = v["aborted"].as_bool().unwrap_or(false) || st.turn_aborted;
            st.turn_aborted = false;
            if st.running {
                st.running = false;
                let model = st.last_turn_model.take();
                let stop_reason = if aborted { "cancelled" } else { "end_turn" }.to_string();
                out.push(st.req(PendingCmd::Stats, json!({"type": "get_session_stats"})));
                let steer_in_flight = st.pending.values().any(|p| matches!(p, PendingCmd::Steer));
                if aborted {
                    let had_steers = !st.pending_steers.is_empty() || steer_in_flight;
                    st.pending_steers.clear();
                    st.deferred_turn_end = None;
                    if had_steers && !st.clearing_queue {
                        st.clearing_queue = true;
                        out.push(st.req(PendingCmd::ClearQueue, json!({"type": "clear_queue"})));
                    }
                    em.event(EventBody::TurnEnd {
                        stop_reason: Some(stop_reason),
                        model,
                    });
                } else if steer_in_flight {
                    st.deferred_turn_end = Some((stop_reason, model));
                } else if !st.pending_steers.is_empty() {
                    st.deferred_turn_end = Some((stop_reason, model));
                    if let Some(clear) = recover_uninjected_steers(st) {
                        out.push(clear);
                    }
                } else if !st.queue.is_empty() {
                    // Fallback steer prompts wait in `st.queue`: hold TurnEnd until `drain_queue`
                    // launches the next turn (or an Interrupt cancels the held turn cleanly).
                    st.deferred_turn_end = Some((stop_reason, model));
                } else {
                    st.deferred_turn_end = None;
                    em.event(EventBody::TurnEnd {
                        stop_reason: Some(stop_reason),
                        model,
                    });
                }
            }
        }
        _ => {}
    }
    out
}

fn handle_response(
    st: &mut State,
    spec: &StartSpec,
    v: &Value,
    em: &Emitter,
    out: &mut Vec<Value>,
) {
    let id = v["id"].as_str().unwrap_or("");
    let Some(cmd) = st.pending.remove(id) else {
        return;
    };
    let ok = v["success"].as_bool().unwrap_or(false);
    let data = &v["data"];
    let err_msg = v["error"].as_str().unwrap_or("Pi RPC command failed");

    match cmd {
        PendingCmd::InitState => {
            st.init_state_done = true;
            if ok {
                if let Some(sid) = data["sessionId"].as_str().filter(|s| !s.is_empty()) {
                    em.external_id(sid);
                }
                if let Some(name) = data["sessionName"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    em.title_if_empty(name);
                }
                if let Some(m) = format_model_id(
                    data["model"]["provider"].as_str(),
                    data["model"]["id"].as_str(),
                ) {
                    st.current_model = Some(m.clone());
                    em.model(&m);
                }
                if let Some(lvl) = data["thinkingLevel"].as_str() {
                    st.current_effort = Some(lvl.to_string());
                }
                out.push(st.req(PendingCmd::Stats, json!({"type": "get_session_stats"})));
            }
            maybe_mark_ready(st, em, out);
        }
        PendingCmd::InitModels => {
            st.init_models_done = true;
            if ok {
                let models = parse_models(&data["models"]);
                st.models = models.clone();
                em.models(models);
            }
            maybe_mark_ready(st, em, out);
        }
        PendingCmd::InitLevels => {
            if ok {
                if let Some(levels) = data["levels"].as_array() {
                    let parsed: Vec<String> = levels
                        .iter()
                        .filter_map(|l| l.as_str().map(str::to_string))
                        .collect();
                    if let Some(cur) = st.current_model.as_deref() {
                        if let Some(opt) = st.models.iter_mut().find(|m| m.id == cur) {
                            if parsed.len() > 1 || opt.efforts.is_empty() {
                                opt.efforts = if parsed == ["off"] { vec![] } else { parsed };
                                em.models(st.models.clone());
                            }
                        }
                    }
                }
            }
        }
        PendingCmd::InitCommands => {
            st.init_commands_done = true;
            if ok {
                let (mut cmds, skills) = parse_commands(&data["commands"]);
                st.skill_names = skills;
                crate::skills::classify_commands(
                    &AgentId::builtin(crate::agents::pi::ID),
                    &mut cmds,
                    &spec.cwd,
                    spec.data_dir.as_deref(),
                );
                for c in &cmds {
                    if c.kind.as_deref() == Some("skill") {
                        st.skill_names.insert(c.name.to_ascii_lowercase());
                    }
                }
                em.commands(cmds);
            }
            maybe_mark_ready(st, em, out);
        }
        PendingCmd::Prompt => {
            if !ok {
                st.running = false;
                st.turn_aborted = false;
                st.last_turn_model = None;
                flush(st, em);
                cancel_pending_ui(st, em, out);
                let steer_in_flight = st.pending.values().any(|p| matches!(p, PendingCmd::Steer));
                let had_steers = !st.pending_steers.is_empty() || steer_in_flight;
                st.pending_steers.clear();
                st.deferred_turn_end = None;
                if had_steers && !st.clearing_queue {
                    st.clearing_queue = true;
                    out.push(st.req(PendingCmd::ClearQueue, json!({"type": "clear_queue"})));
                }
                let msg = format_pi_error(err_msg);
                em.event(EventBody::error(msg));
                em.event(EventBody::TurnEnd {
                    stop_reason: Some("error".into()),
                    model: None,
                });
            } else if data["disposition"].as_str() == Some("handled") {
                st.running = false;
                em.event(EventBody::TurnEnd {
                    stop_reason: Some("end_turn".into()),
                    model: None,
                });
            }
        }
        PendingCmd::Steer => {
            let pos = st.pending_steers.iter().position(|s| s.rpc_id == id);
            if !ok {
                if let Some(idx) = pos {
                    let entry = st.pending_steers.remove(idx);
                    if !st.turn_aborted {
                        if st.running {
                            crate::warn!(
                                "pi session {} steer rejected while running ({err_msg}); re-queuing prompt for next turn",
                                em.session_id()
                            );
                        }
                        st.insert_queued(entry.send_seq, entry.prompt);
                    }
                } else if st.running && !st.turn_aborted {
                    em.event(EventBody::error(err_msg.to_string()));
                }
            } else if data["disposition"].as_str() == Some("handled") {
                if let Some(idx) = pos {
                    st.pending_steers.remove(idx);
                }
            } else if let Some(idx) = pos {
                st.pending_steers[idx].acked = true;
            }
            settle_post_turn_steers(st, em, out);
        }
        PendingCmd::ClearQueue => {
            st.clearing_queue = st
                .pending
                .values()
                .any(|p| matches!(p, PendingCmd::ClearQueue));
            if !st.clearing_queue
                && !st.running
                && st.queue.is_empty()
                && st.pending_steers.is_empty()
                && !st.pending.values().any(|p| matches!(p, PendingCmd::Steer))
            {
                if let Some((stop_reason, model)) = st.deferred_turn_end.take() {
                    em.event(EventBody::TurnEnd {
                        stop_reason: Some(stop_reason),
                        model,
                    });
                }
            }
        }
        PendingCmd::SetModel(target) => {
            let _ = st.switching_model.take();
            if ok {
                let actual = format_model_id(data["provider"].as_str(), data["id"].as_str())
                    .unwrap_or_else(|| target.clone());
                st.current_model = Some(actual.clone());
                if st.queued_model.is_none() {
                    em.model_replaced(&target, &actual);
                }
                out.push(st.req(
                    PendingCmd::InitLevels,
                    json!({"type": "get_available_thinking_levels"}),
                ));
            } else if st.queued_model.is_none() {
                let (message, detail) = match st.current_model.clone().filter(|c| *c != target) {
                    Some(current) if em.model_replaced(&target, &current) => (
                        format!("Could not switch models, still on {current}: {err_msg}"),
                        ErrorDetail::new("model.switchFailedStillOn")
                            .param("current", current)
                            .param("cause", err_msg),
                    ),
                    _ => (
                        format!("Failed to switch model: {err_msg}"),
                        ErrorDetail::new("model.switchFailed").param("cause", err_msg),
                    ),
                };
                em.event(EventBody::error_coded(detail, message));
            }
        }
        PendingCmd::SetEffort(lvl) => {
            if ok {
                st.current_effort = Some(lvl);
            } else {
                em.event(EventBody::error_coded(
                    ErrorDetail::new("model.effortFailed").param("cause", err_msg),
                    format!("Failed to set thinking level: {err_msg}"),
                ));
            }
        }
        PendingCmd::Compact { started } => {
            if !ok {
                st.compacting = None;
                st.compaction_event_open = false;
                let duration_ms = u64::try_from((now_ms() - started).max(0)).ok();
                em.event(EventBody::Compact {
                    phase: "failed".into(),
                    trigger: Some("manual".into()),
                    pre_tokens: None,
                    post_tokens: None,
                    duration_ms,
                });
                em.event(EventBody::error(err_msg.to_string()));
                em.event(EventBody::TurnEnd {
                    stop_reason: Some("error".into()),
                    model: None,
                });
            } else {
                // If Pi didn't emit a separate compaction_end event, close it from the response payload.
                if st.compaction_event_open {
                    st.compacting = None;
                    st.compaction_event_open = false;
                    let duration_ms = u64::try_from((now_ms() - started).max(0)).ok();
                    if let Some(u) = parse_usage(&data["usage"]) {
                        em.event(EventBody::Usage { usage: u });
                    }
                    em.event(EventBody::Compact {
                        phase: "done".into(),
                        trigger: Some("manual".into()),
                        pre_tokens: data["tokensBefore"].as_u64(),
                        post_tokens: data["estimatedTokensAfter"].as_u64(),
                        duration_ms,
                    });
                }
                out.push(st.req(PendingCmd::Stats, json!({"type": "get_session_stats"})));
                em.event(EventBody::TurnEnd {
                    stop_reason: Some("end_turn".into()),
                    model: None,
                });
            }
        }
        PendingCmd::Stats => {
            if ok {
                if let Some(pct) = data["contextUsage"]["percent"].as_f64() {
                    em.context(pct);
                }
            }
        }
        PendingCmd::Abort => {
            drain_pending_ui(st, em);
            st.pending_steers.clear();
            st.deferred_turn_end = None;
            if st.running {
                flush(st, em);
                st.running = false;
                st.turn_aborted = false;
                em.event(EventBody::TurnEnd {
                    stop_reason: Some("cancelled".into()),
                    model: st.last_turn_model.take(),
                });
            }
        }
    }
}

fn maybe_mark_ready(st: &mut State, em: &Emitter, out: &mut Vec<Value>) {
    if st.ready || !st.init_state_done || !st.init_models_done || !st.init_commands_done {
        return;
    }
    st.ready = true;
    if let Some(want) = st.want_model.take() {
        if st.current_model.as_deref() != Some(want.as_str()) {
            if let Some(req) = build_set_model(st, &want) {
                out.push(req);
            }
        }
    }
    if !st.running && st.queue.is_empty() {
        em.status(SessionStatus::Idle, None);
    }
}

fn handle_ui_request(st: &mut State, v: &Value, em: &Emitter) {
    let id = v["id"].as_str().unwrap_or("").to_string();
    let method = v["method"].as_str().unwrap_or("");
    match method {
        "confirm" => {
            flush(st, em);
            let raw_title = v["title"].as_str().unwrap_or("Confirmation");
            let message = v["message"].as_str().unwrap_or("");
            let (tool_name, title, input, is_edit) = if let Some(json_str) =
                raw_title.strip_prefix(PERM_TITLE_PREFIX)
            {
                if let Ok(meta) = serde_json::from_str::<Value>(json_str) {
                    let tn = meta["toolName"].as_str().unwrap_or("tool").to_string();
                    let edit = matches!(tn.to_ascii_lowercase().as_str(), "edit" | "write");
                    let t = if message.is_empty() {
                        tool_title(&tn, &meta["input"])
                    } else {
                        message.to_string()
                    };
                    (tn, t, meta["input"].clone(), edit)
                } else {
                    ("tool".into(), message.to_string(), json!({}), false)
                }
            } else {
                let t = if message.is_empty() {
                    raw_title.to_string()
                } else {
                    format!("{raw_title}: {message}")
                };
                ("extension".into(), t, json!({}), false)
            };
            st.pending_ui.insert(id.clone(), PendingUiKind::Confirm { is_edit });
            em.event(EventBody::PermissionRequest {
                request_id: id,
                tool_name,
                title,
                title_detail: None,
                input,
                options: vec![
                    PermissionOption {
                        id: "allow_once".into(),
                        label: "Allow".into(),
                        kind: "allow_once".into(),
                        label_key: Some("perm.allow".into()),
                    },
                    PermissionOption {
                        id: "reject_once".into(),
                        label: "Deny".into(),
                        kind: "reject_once".into(),
                        label_key: Some("perm.deny".into()),
                    },
                ],
                questions: vec![],
            });
        }
        "select" => {
            flush(st, em);
            let title = v["title"].as_str().unwrap_or("Select an option").to_string();
            let options: Vec<QuestionOption> = v["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o.as_str())
                .map(|s| QuestionOption {
                    id: s.to_string(),
                    label: s.to_string(),
                    description: String::new(),
                    label_key: None,
                })
                .collect();
            st.pending_ui.insert(id.clone(), PendingUiKind::Select);
            em.event(EventBody::PermissionRequest {
                request_id: id,
                tool_name: "ask_question".into(),
                title: title.clone(),
                title_detail: None,
                input: v.clone(),
                options: crate::adapters::question_options(),
                questions: vec![Question {
                    id: "select".into(),
                    header: String::new(),
                    question: title,
                    options,
                    multi_select: false,
                    allow_other: false,
                    secret: false,
                }],
            });
        }
        "input" | "editor" => {
            flush(st, em);
            let title = v["title"].as_str().unwrap_or("Input required").to_string();
            let prompt = v["placeholder"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(&title)
                .to_string();
            st.pending_ui.insert(id.clone(), PendingUiKind::Input);
            em.event(EventBody::PermissionRequest {
                request_id: id,
                tool_name: "ask_question".into(),
                title: title.clone(),
                title_detail: None,
                input: v.clone(),
                options: crate::adapters::question_options(),
                questions: vec![Question {
                    id: "input".into(),
                    header: title,
                    question: prompt,
                    options: vec![],
                    multi_select: false,
                    allow_other: true,
                    secret: false,
                }],
            });
        }
        "notify" => {
            if let Some(msg) = v["message"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if v["notifyType"].as_str() == Some("error") {
                    em.event(EventBody::error(msg.to_string()));
                } else {
                    em.event(EventBody::system(msg.to_string()));
                }
            }
        }
        "setTitle" => {
            if let Some(t) = v["title"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                em.title_if_empty(t);
            }
        }
        _ => {}
    }
}

fn build_ui_response(
    request_id: &str,
    kind: &PendingUiKind,
    option_id: &str,
    answers: &[QuestionAnswer],
) -> Value {
    match kind {
        PendingUiKind::Confirm { .. } => {
            if option_id == "cancelled" {
                json!({"type": "extension_ui_response", "id": request_id, "cancelled": true})
            } else {
                json!({
                    "type": "extension_ui_response",
                    "id": request_id,
                    "confirmed": option_id == "allow_once",
                })
            }
        }
        PendingUiKind::Select | PendingUiKind::Input => {
            if option_id == "answer" {
                let val = answers
                    .first()
                    .and_then(|a| {
                        (!a.text.is_empty())
                            .then_some(a.text.as_str())
                            .or_else(|| a.selected.first().map(String::as_str))
                    })
                    .unwrap_or("");
                json!({"type": "extension_ui_response", "id": request_id, "value": val})
            } else {
                json!({"type": "extension_ui_response", "id": request_id, "cancelled": true})
            }
        }
    }
}

fn chunk(st: &mut State, em: &Emitter, seg: Seg, delta: &str) {
    if delta.is_empty() {
        return;
    }
    let same = matches!(&st.seg, Some((s, _, _)) if *s == seg);
    if !same {
        flush(st, em);
        st.seg_n += 1;
        st.seg = Some((seg, format!("{}-{}", em.session_id(), st.seg_n), String::new()));
    }
    if let Some((_, id, buf)) = st.seg.as_mut() {
        buf.push_str(delta);
        match seg {
            Seg::Agent => em.event(EventBody::assistant_delta(id.clone(), delta)),
            Seg::Thought => em.event(EventBody::thinking_delta(id.clone(), delta)),
        }
    }
}

fn commit_seg(st: &mut State, em: &Emitter, seg: Seg, content: &str) {
    let id = match st.seg.take() {
        Some((s, id, _)) if s == seg => id,
        Some(other) => {
            st.seg = Some(other);
            flush(st, em);
            st.seg_n += 1;
            format!("{}-{}", em.session_id(), st.seg_n)
        }
        None => {
            st.seg_n += 1;
            format!("{}-{}", em.session_id(), st.seg_n)
        }
    };
    if content.trim().is_empty() {
        return;
    }
    em.event(match seg {
        Seg::Agent => EventBody::AssistantText {
            id,
            text: content.to_string(),
        },
        Seg::Thought => EventBody::Thinking {
            id,
            text: content.to_string(),
        },
    });
}

fn flush(st: &mut State, em: &Emitter) {
    let Some((seg, id, text)) = st.seg.take() else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    em.event(match seg {
        Seg::Agent => EventBody::AssistantText { id, text },
        Seg::Thought => EventBody::Thinking { id, text },
    });
}

fn tool_title(name: &str, input: &Value) -> String {
    if let Some(cmd) = input["command"].as_str().filter(|s| !s.is_empty()) {
        return crate::util::truncate(cmd.trim(), 120);
    }
    if let Some(p) = input["path"]
        .as_str()
        .or_else(|| input["file_path"].as_str())
        .filter(|s| !s.is_empty())
    {
        return p.to_string();
    }
    name.to_string()
}

pub(crate) fn extract_content_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let mut parts = Vec::new();
    for block in content.as_array().into_iter().flatten() {
        if let Some(t) = block["text"].as_str().filter(|s| !s.is_empty()) {
            parts.push(t.to_string());
        }
    }
    parts.join("\n")
}

pub(crate) fn parse_usage(u: &Value) -> Option<Usage> {
    if !u.is_object() {
        return None;
    }
    let usage = Usage {
        input_tokens: u["input"].as_u64().unwrap_or(0),
        output_tokens: u["output"].as_u64().unwrap_or(0),
        cache_read_tokens: u["cacheRead"].as_u64().unwrap_or(0),
        cache_write_tokens: u["cacheWrite"].as_u64().unwrap_or(0),
        cost_usd: u["cost"]["total"].as_f64().unwrap_or(0.0),
        credits: 0.0,
    };
    (usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_tokens
        + usage.cache_write_tokens
        > 0
        || usage.cost_usd > 0.0)
        .then_some(usage)
}

fn compaction_trigger(reason: Option<&str>) -> String {
    match reason.unwrap_or("") {
        "manual" => "manual".into(),
        _ => "auto".into(),
    }
}

fn format_pi_error(msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("no model") || lower.contains("api key") || lower.contains("not authenticated") {
        format!("{msg}\nRun `pi auth login <provider>` (or configure a provider API key) on this machine first")
    } else {
        msg.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_spec() -> StartSpec {
        StartSpec {
            agent: Some(AgentId::builtin(crate::agents::pi::ID)),
            tool: ToolKind::Pi,
            mode: SessionMode::Structured,
            cwd: std::path::PathBuf::from("/tmp/repo"),
            resume: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: std::path::PathBuf::from("pi"),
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
            display_name: "Pi".into(),
            sample_process_tree: false,
        }
    }

    #[test]
    fn parse_models_extracts_provider_id_and_thinking_levels() {
        let raw = json!([
            {
                "id": "gpt-6.2-sol",
                "name": "GPT-6.2 Sol",
                "provider": "openai",
                "reasoning": true,
                "thinkingLevelMap": {"off": null, "minimal": null, "low": "low", "medium": "medium", "high": "high", "xhigh": "xhigh", "max": "max"}
            },
            {
                "id": "gpt-4.1",
                "name": "GPT-4.1",
                "provider": "openai",
                "reasoning": false
            }
        ]);
        let ms = parse_models(&raw);
        assert_eq!(ms.len(), 2);
        assert_eq!(ms[0].id, "openai/gpt-6.2-sol");
        assert_eq!(ms[0].name, "GPT-6.2 Sol");
        assert_eq!(ms[0].description, "openai");
        assert_eq!(ms[0].efforts, vec!["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(ms[1].id, "openai/gpt-4.1");
        assert!(ms[1].efforts.is_empty());
    }

    #[test]
    fn parse_commands_and_skill_rewrite() {
        let raw = json!([
            {"name": "mcp", "description": "Manage MCP", "source": "extension", "sourceInfo": {"scope": "temporary"}},
            {"name": "review-pr", "description": "Review PR", "source": "prompt", "sourceInfo": {"scope": "project"}},
            {"name": "skill:windows-remote", "description": "Windows helper", "source": "skill", "sourceInfo": {"scope": "user"}}
        ]);
        let (cmds, skills) = parse_commands(&raw);
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].name, "review-pr");
        assert_eq!(cmds[0].kind, None);
        assert_eq!(cmds[1].name, "windows-remote");
        assert_eq!(cmds[1].kind.as_deref(), Some("skill"));
        assert_eq!(cmds[1].scope.as_deref(), Some("user"));
        assert_eq!(
            rewrite_skill_prompt("/windows-remote check D:\\build", &skills),
            "/skill:windows-remote check D:\\build"
        );
        assert_eq!(rewrite_skill_prompt("/review-pr", &skills), "/review-pr");
        assert_eq!(
            rewrite_skill_prompt("/skill:windows-remote hi", &skills),
            "/skill:windows-remote hi"
        );
    }

    #[test]
    fn rpc_stream_handles_text_tools_diffs_usage_and_confirm() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = test_spec();
        let mut st = State {
            perm: "default".into(),
            ready: true,
            ..Default::default()
        };

        // Start a prompt
        let reqs = handle_send(
            &mut st,
            &em,
            Prompt {
                text: "Edit a.txt".into(),
                images: vec![],
            },
        );
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["type"], "prompt");
        let pid = reqs[0]["id"].as_str().unwrap().to_string();

        handle_line(
            &mut st,
            &spec,
            &json!({"id": pid, "type": "response", "command": "prompt", "success": true, "data": {"disposition": "started"}}),
            &em,
        );
        handle_line(
            &mut st,
            &spec,
            &json!({"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "contentIndex": 0, "delta": "plan..."}}),
            &em,
        );
        handle_line(
            &mut st,
            &spec,
            &json!({"type": "message_update", "assistantMessageEvent": {"type": "thinking_end", "contentIndex": 0, "content": "plan..."}}),
            &em,
        );

        // Bridge tool_call confirm request
        let perm_title = format!(
            "{PERM_TITLE_PREFIX}{}",
            json!({"toolCallId": "tc1", "toolName": "edit", "input": {"path": "a.txt"}})
        );
        handle_line(
            &mut st,
            &spec,
            &json!({"type": "extension_ui_request", "id": "ui-1", "method": "confirm", "title": perm_title, "message": "edit: a.txt"}),
            &em,
        );
        assert!(st.pending_ui.contains_key("ui-1"));

        // Tool start + end with unified diff
        handle_line(
            &mut st,
            &spec,
            &json!({"type": "tool_execution_start", "toolCallId": "tc1", "toolName": "edit", "args": {"path": "a.txt"}}),
            &em,
        );
        handle_line(
            &mut st,
            &spec,
            &json!({
                "type": "tool_execution_end",
                "toolCallId": "tc1",
                "toolName": "edit",
                "isError": false,
                "result": {
                    "content": [{"type": "text", "text": "Successfully replaced text in a.txt"}],
                    "details": {"diff": "--- a.txt\n+++ a.txt\n@@ -1 +1 @@\n-old\n+new\n"}
                }
            }),
            &em,
        );

        // Text + assistant message_end usage + agent_settled
        handle_line(
            &mut st,
            &spec,
            &json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": "Done."}}),
            &em,
        );
        handle_line(
            &mut st,
            &spec,
            &json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "provider": "openai",
                    "model": "gpt-6.2-sol",
                    "stopReason": "stop",
                    "usage": {"input": 1000, "output": 50, "cacheRead": 200, "cacheWrite": 0, "cost": {"total": 0.005}}
                }
            }),
            &em,
        );
        let outs = handle_line(&mut st, &spec, &json!({"type": "agent_settled", "aborted": false}), &em);
        assert!(outs.iter().any(|o| o["type"] == "get_session_stats"));
        assert!(!st.running);
        assert!(st.pending_ui.is_empty(), "timed-out pending UI must be drained on agent_settled");

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::Thinking { text, .. } if text == "plan...")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::PermissionRequest { tool_name, .. } if tool_name == "edit")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::PermissionResolved { request_id, option_id, .. } if request_id == "ui-1" && option_id == "cancelled")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolCall { id, diffs, .. } if id == "tc1" && !diffs.is_empty())));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::ToolResult { id, is_error: false, .. } if id == "tc1")));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::Usage { usage } if usage.input_tokens == 1000 && usage.cache_read_tokens == 200)));
        assert!(evs.iter().any(|e| matches!(&e.body, EventBody::TurnEnd { stop_reason: Some(r), model: Some(m) } if r == "end_turn" && m == "openai/gpt-6.2-sol")));
    }

    #[test]
    fn build_args_only_approves_project_trust_in_bypass_mode() {
        for mode in ["default", "acceptEdits", "plan"] {
            let mut spec = test_spec();
            spec.permission_mode = mode.into();
            let args = build_args(&spec, None);
            assert!(
                !args.iter().any(|a| a == "--approve" || a == "-a"),
                "mode {mode} must not pass --approve: {args:?}"
            );
        }
        let mut bypass = test_spec();
        bypass.permission_mode = "bypass".into();
        let args = build_args(&bypass, None);
        assert!(args.iter().any(|a| a == "--approve"), "bypass mode should pass --approve: {args:?}");
    }

    #[test]
    fn cold_start_waits_for_commands_before_rewriting_queued_skill() {
        let (_hub, em, _rx) = crate::hub::test_emitter();
        let spec = test_spec();
        let mut st = State {
            perm: "default".into(),
            ..Default::default()
        };
        let req_state = st.req(PendingCmd::InitState, json!({"type": "get_state"}));
        let req_models = st.req(PendingCmd::InitModels, json!({"type": "get_available_models"}));
        let req_cmds = st.req(PendingCmd::InitCommands, json!({"type": "get_commands"}));

        // User sends a skill prompt before startup finishes
        let sent = handle_send(
            &mut st,
            &em,
            Prompt {
                text: "/my-skill run".into(),
                images: vec![],
            },
        );
        assert!(sent.is_empty());
        assert_eq!(st.queue.len(), 1);

        handle_line(
            &mut st,
            &spec,
            &json!({"id": req_state["id"], "type": "response", "command": "get_state", "success": true, "data": {"sessionId": "pi-1"}}),
            &em,
        );
        handle_line(
            &mut st,
            &spec,
            &json!({"id": req_models["id"], "type": "response", "command": "get_available_models", "success": true, "data": {"models": []}}),
            &em,
        );
        assert!(!st.ready, "must wait for InitCommands before marking ready");

        handle_line(
            &mut st,
            &spec,
            &json!({
                "id": req_cmds["id"],
                "type": "response",
                "command": "get_commands",
                "success": true,
                "data": {
                    "commands": [
                        {"name": "skill:my-skill", "description": "My skill", "source": "skill", "sourceInfo": {"scope": "project"}}
                    ]
                }
            }),
            &em,
        );
        assert!(st.ready);
        assert!(st.ready_to_prompt());
        let (_, queued) = st.queue.remove(0);
        let reqs = start_prompt(&mut st, &em, queued);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["type"], "prompt");
        assert_eq!(reqs[0]["message"], "/skill:my-skill run");
    }

    #[test]
    fn steer_at_turn_end_boundary_recovers_via_clear_queue_and_prompt() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = test_spec();
        let mut st = State {
            perm: "default".into(),
            ready: true,
            ..Default::default()
        };

        // Start turn 1
        let reqs = handle_send(&mut st, &em, Prompt { text: "turn 1".into(), images: vec![] });
        let pid = reqs[0]["id"].as_str().unwrap().to_string();
        handle_line(
            &mut st,
            &spec,
            &json!({"id": pid, "type": "response", "command": "prompt", "success": true, "data": {"disposition": "started"}}),
            &em,
        );

        // Race 1: steer sent just as agent_settled arrives before steer response
        let steer_reqs = handle_send(&mut st, &em, Prompt { text: "follow-up steer".into(), images: vec![] });
        assert_eq!(steer_reqs.len(), 1);
        assert_eq!(steer_reqs[0]["type"], "steer");
        let steer_id = steer_reqs[0]["id"].as_str().unwrap().to_string();

        let outs = handle_line(&mut st, &spec, &json!({"type": "agent_settled", "aborted": false}), &em);
        assert!(!st.running);
        assert!(outs.iter().any(|o| o["type"] == "get_session_stats"));
        let evs_mid = hub.store.events_since("s", 0, 100).unwrap();
        assert!(
            !evs_mid.iter().any(|e| matches!(e.body, EventBody::TurnEnd { .. })),
            "TurnEnd must be held while in-flight steer settles"
        );

        // Pi responded queued while already idle -> must clear_queue and move prompt to st.queue
        let outs = handle_line(
            &mut st,
            &spec,
            &json!({"id": steer_id, "type": "response", "command": "steer", "success": true, "data": {"disposition": "queued"}}),
            &em,
        );
        let clear = outs.iter().find(|o| o["type"] == "clear_queue").expect("expected clear_queue");
        let clear_id = clear["id"].as_str().unwrap().to_string();
        assert!(st.clearing_queue);
        assert!(!st.ready_to_prompt(), "must wait for clear_queue before launching recovered prompt");
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].1.text, "follow-up steer");

        // ClearQueue returns -> adapter is now ready to drain recovered prompt via normal `prompt`
        handle_line(
            &mut st,
            &spec,
            &json!({"id": clear_id, "type": "response", "command": "clear_queue", "success": true, "data": {"steering": ["follow-up steer"], "followUp": []}}),
            &em,
        );
        assert!(!st.clearing_queue);
        assert!(st.ready_to_prompt());
        let (_, recovered) = st.queue.remove(0);
        let p2 = start_prompt(&mut st, &em, recovered);
        assert_eq!(p2[0]["type"], "prompt");
        assert_eq!(p2[0]["message"], "follow-up steer");

        // Race 2: mid-turn steer consumed via queue_update must NOT trigger recovery on agent_settled
        let s2 = handle_send(&mut st, &em, Prompt { text: "consumed steer".into(), images: vec![] });
        let s2_id = s2[0]["id"].as_str().unwrap().to_string();
        handle_line(
            &mut st,
            &spec,
            &json!({"type": "queue_update", "steering": ["consumed steer"], "followUp": []}),
            &em,
        );
        handle_line(
            &mut st,
            &spec,
            &json!({"id": s2_id, "type": "response", "command": "steer", "success": true, "data": {"disposition": "queued"}}),
            &em,
        );
        handle_line(
            &mut st,
            &spec,
            &json!({"type": "queue_update", "steering": [], "followUp": []}),
            &em,
        );
        assert!(st.pending_steers.is_empty(), "queue_update shrink should mark steer consumed");

        let outs = handle_line(&mut st, &spec, &json!({"type": "agent_settled", "aborted": false}), &em);
        assert!(!outs.iter().any(|o| o["type"] == "clear_queue"));
        assert!(st.queue.is_empty());
        let evs_final = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs_final.iter().any(|e| matches!(e.body, EventBody::TurnEnd { .. })));
    }

    #[test]
    fn bridge_guard_writes_config_updates_perm_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let servers = vec![
            json!({"name": "yi_console", "command": "/bin/yi", "args": ["console-mcp"], "env": [{"name": "K", "value": "V"}]}),
            json!({"name": "docs", "type": "http", "url": "https://example.com/mcp", "headers": [{"name": "Auth", "value": "Bearer x"}]}),
        ];
        let (cfg_path, perm_path) = {
            let guard = PiBridgeGuard::prepare_in(dir.path(), &servers, &["yi_notes".into()], "default").unwrap();
            assert!(guard.extension_path.is_file());
            let cfg: Value = serde_json::from_slice(&std::fs::read(&guard.config_path).unwrap()).unwrap();
            assert_eq!(cfg["permMode"], "default");
            assert_eq!(cfg["mcpServers"]["yi_console"]["command"], "/bin/yi");
            assert_eq!(cfg["mcpServers"]["yi_console"]["env"]["K"], "V");
            assert_eq!(cfg["mcpServers"]["yi_console"]["exposure"], "direct");
            assert_eq!(cfg["mcpServers"]["docs"]["url"], "https://example.com/mcp");
            assert_eq!(cfg["mcpServers"]["docs"]["headers"]["Auth"], "Bearer x");
            guard.set_perm_mode("plan");
            assert_eq!(std::fs::read_to_string(&guard.perm_path).unwrap(), "plan");
            (guard.config_path.clone(), guard.perm_path.clone())
        };
        assert!(!cfg_path.exists());
        assert!(!perm_path.exists());
    }

    #[test]
    fn steer_failure_while_running_requeues_prompt_for_follow_up_turn() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = test_spec();
        let mut st = State {
            perm: "default".into(),
            ready: true,
            ..Default::default()
        };

        // Start turn 1
        let reqs = handle_send(&mut st, &em, Prompt { text: "turn 1".into(), images: vec![] });
        let pid = reqs[0]["id"].as_str().unwrap().to_string();
        handle_line(
            &mut st,
            &spec,
            &json!({"id": pid, "type": "response", "command": "prompt", "success": true, "data": {"disposition": "started"}}),
            &em,
        );
        assert!(st.running);

        // User steers while st.running is still true, and Pi rejects steer right before agent_settled
        let steer_reqs = handle_send(
            &mut st,
            &em,
            Prompt { text: "recover me".into(), images: vec![] },
        );
        let steer_id = steer_reqs[0]["id"].as_str().unwrap().to_string();
        assert_eq!(st.pending_steers.len(), 1);

        handle_line(
            &mut st,
            &spec,
            &json!({"id": steer_id, "type": "response", "command": "steer", "success": false, "error": "not streaming"}),
            &em,
        );
        assert!(st.running);
        assert!(st.pending_steers.is_empty());
        assert_eq!(st.queue.len(), 1);
        assert_eq!(st.queue[0].1.text, "recover me");

        // agent_settled arrives -> TurnEnd stays held so queued prompt runs as follow-up turn
        handle_line(&mut st, &spec, &json!({"type": "agent_settled", "aborted": false}), &em);
        assert!(!st.running);
        assert!(st.ready_to_prompt());
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(
            !evs.iter().any(|e| matches!(e.body, EventBody::TurnEnd { .. })),
            "must not emit premature TurnEnd while recovered steer waits in st.queue"
        );
        let (_, recovered) = st.queue.remove(0);
        let next_reqs = start_prompt(&mut st, &em, recovered);
        assert_eq!(next_reqs.len(), 1);
        assert_eq!(next_reqs[0]["type"], "prompt");
        assert_eq!(next_reqs[0]["message"], "recover me");
    }

    #[test]
    fn prompt_failure_cancels_pending_ui_and_clears_steers_and_deferred_turn_end() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = test_spec();
        let mut st = State {
            perm: "default".into(),
            ready: true,
            ..Default::default()
        };

        // Start a prompt, add a mid-turn steer, a pending UI request, and a stale deferred_turn_end
        let reqs = handle_send(&mut st, &em, Prompt { text: "turn 1".into(), images: vec![] });
        let pid = reqs[0]["id"].as_str().unwrap().to_string();
        let steer_reqs = handle_send(
            &mut st,
            &em,
            Prompt { text: "in-flight steer".into(), images: vec![] },
        );
        let steer_id = steer_reqs[0]["id"].as_str().unwrap().to_string();

        let perm_title = format!(
            "{PERM_TITLE_PREFIX}{}",
            json!({"toolCallId": "tc-err", "toolName": "bash", "input": {"command": "ls"}})
        );
        handle_line(
            &mut st,
            &spec,
            &json!({"type": "extension_ui_request", "id": "ui-err", "method": "confirm", "title": perm_title, "message": "bash: ls"}),
            &em,
        );
        st.deferred_turn_end = Some(("end_turn".into(), None));
        assert_eq!(hub.info("s").unwrap().pending_permissions, 1);

        // Prompt RPC fails -> must cancel UI, clear steers/deferred_turn_end, send clear_queue, and emit TurnEnd(error)
        let outs = handle_line(
            &mut st,
            &spec,
            &json!({"id": pid, "type": "response", "command": "prompt", "success": false, "error": "provider rejected request"}),
            &em,
        );
        assert!(!st.running);
        assert!(st.pending_ui.is_empty());
        assert!(st.pending_steers.is_empty());
        assert!(st.deferred_turn_end.is_none());
        assert!(st.clearing_queue);
        assert_eq!(hub.info("s").unwrap().pending_permissions, 0);
        assert!(outs.iter().any(|o| o["type"] == "extension_ui_response" && o["id"] == "ui-err" && o["cancelled"] == true));
        assert!(outs.iter().any(|o| o["type"] == "clear_queue"));

        // Late error response for the cleared steer must not re-queue or emit an extra error
        handle_line(
            &mut st,
            &spec,
            &json!({"id": steer_id, "type": "response", "command": "steer", "success": false, "error": "not streaming"}),
            &em,
        );
        assert!(st.queue.is_empty());

        let evs = hub.store.events_since("s", 0, 100).unwrap();
        let resolved_idx = evs
            .iter()
            .position(|e| matches!(&e.body, EventBody::PermissionResolved { request_id, option_id, .. } if request_id == "ui-err" && option_id == "cancelled"))
            .expect("expected PermissionResolved for pending UI");
        let turn_end_idx = evs
            .iter()
            .position(|e| matches!(&e.body, EventBody::TurnEnd { stop_reason: Some(r), .. } if r == "error"))
            .expect("expected TurnEnd(error)");
        assert!(resolved_idx < turn_end_idx);
    }

    #[test]
    fn steer_failure_after_aborted_message_end_is_not_requeued() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let spec = test_spec();
        let mut st = State {
            perm: "default".into(),
            ready: true,
            ..Default::default()
        };

        // Start turn 1 and send an in-flight steer
        let reqs = handle_send(&mut st, &em, Prompt { text: "turn 1".into(), images: vec![] });
        let pid = reqs[0]["id"].as_str().unwrap().to_string();
        handle_line(
            &mut st,
            &spec,
            &json!({"id": pid, "type": "response", "command": "prompt", "success": true, "data": {"disposition": "started"}}),
            &em,
        );
        let steer_reqs = handle_send(
            &mut st,
            &em,
            Prompt { text: "aborted steer".into(), images: vec![] },
        );
        let steer_id = steer_reqs[0]["id"].as_str().unwrap().to_string();

        // Assistant message_end reports stopReason == "aborted" before agent_settled arrives
        handle_line(
            &mut st,
            &spec,
            &json!({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "provider": "openai",
                    "model": "gpt-6.2-sol",
                    "stopReason": "aborted"
                }
            }),
            &em,
        );
        assert!(st.turn_aborted);
        assert!(st.running);

        // Steer RPC rejects between message_end(aborted) and agent_settled(aborted: true) -> must NOT re-queue
        handle_line(
            &mut st,
            &spec,
            &json!({"id": steer_id, "type": "response", "command": "steer", "success": false, "error": "aborted"}),
            &em,
        );
        assert!(st.pending_steers.is_empty());
        assert!(st.queue.is_empty(), "steer rejected on an aborted turn must not be re-queued");

        handle_line(&mut st, &spec, &json!({"type": "agent_settled", "aborted": true}), &em);
        assert!(!st.running);
        assert!(st.queue.is_empty());
        let evs = hub.store.events_since("s", 0, 100).unwrap();
        assert!(evs.iter().any(|e| matches!(
            &e.body,
            EventBody::TurnEnd { stop_reason: Some(r), .. } if r == "cancelled"
        )));
    }

    struct PiChaosRng(u64);

    impl PiChaosRng {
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

    struct PiChaosSim {
        seed: u64,
        hub: std::sync::Arc<crate::hub::Hub>,
        em: Emitter,
        _rx: mpsc::UnboundedReceiver<crate::adapters::AdapterCmd>,
        spec: StartSpec,
        st: State,
        msg_seq: u64,
        ui_seq: u64,
        turn_started: bool,
        turn_rejecting_steers: bool,
        in_flight_prompts: std::collections::VecDeque<(String, String)>,
        in_flight_steers: std::collections::VecDeque<(String, String)>,
        in_flight_clears: std::collections::VecDeque<String>,
        in_flight_aborts: std::collections::VecDeque<String>,
        server_steering_queue: std::collections::VecDeque<String>,
        open_ui_ids: Vec<String>,
        committed: Vec<String>,
        executed: Vec<String>,
        settling_interrupt: bool,
        // Coverage counters
        prompts_ok: usize,
        prompts_err: usize,
        prompts_err_with_ui: usize,
        steers_ok_running: usize,
        steers_err_running: usize,
        steers_err_idle: usize,
        steers_consumed_queue_update: usize,
        steers_recovered_clear_queue: usize,
        interrupts_run: usize,
        interrupts_with_ui: usize,
        interrupts_during_deferred: usize,
        interrupts_during_clear_queue: usize,
        interrupts_during_prompt_rpc: usize,
    }

    impl PiChaosSim {
        fn new(seed: u64) -> Self {
            let (hub, em, _rx) = crate::hub::test_emitter();
            let spec = test_spec();
            let st = State {
                perm: "default".into(),
                ready: true,
                ..Default::default()
            };
            Self {
                seed,
                hub,
                em,
                _rx,
                spec,
                st,
                msg_seq: 0,
                ui_seq: 0,
                turn_started: false,
                turn_rejecting_steers: false,
                in_flight_prompts: std::collections::VecDeque::new(),
                in_flight_steers: std::collections::VecDeque::new(),
                in_flight_clears: std::collections::VecDeque::new(),
                in_flight_aborts: std::collections::VecDeque::new(),
                server_steering_queue: std::collections::VecDeque::new(),
                open_ui_ids: Vec::new(),
                committed: Vec::new(),
                executed: Vec::new(),
                settling_interrupt: false,
                prompts_ok: 0,
                prompts_err: 0,
                prompts_err_with_ui: 0,
                steers_ok_running: 0,
                steers_err_running: 0,
                steers_err_idle: 0,
                steers_consumed_queue_update: 0,
                steers_recovered_clear_queue: 0,
                interrupts_run: 0,
                interrupts_with_ui: 0,
                interrupts_during_deferred: 0,
                interrupts_during_clear_queue: 0,
                interrupts_during_prompt_rpc: 0,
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

        fn record_outgoing(&mut self, outs: &[Value]) {
            for msg in outs {
                match msg["type"].as_str() {
                    Some("prompt") => {
                        let id = msg["id"].as_str().expect("prompt id").to_string();
                        let text = msg["message"].as_str().expect("prompt message").to_string();
                        assert!(
                            !self.settling_interrupt,
                            "seed={}: ghost prompt {text:?} emitted while settling interrupt",
                            self.seed
                        );
                        assert!(
                            self.in_flight_prompts.is_empty() && !self.turn_started,
                            "seed={}: overlapping prompt {text:?}",
                            self.seed
                        );
                        self.turn_rejecting_steers = false;
                        self.in_flight_prompts.push_back((id, text.clone()));
                        self.executed.push(text);
                    }
                    Some("steer") => {
                        let id = msg["id"].as_str().expect("steer id").to_string();
                        let text = msg["message"].as_str().expect("steer message").to_string();
                        self.in_flight_steers.push_back((id, text));
                    }
                    Some("clear_queue") => {
                        let id = msg["id"].as_str().expect("clear_queue id").to_string();
                        self.in_flight_clears.push_back(id);
                    }
                    Some("abort") => {
                        let id = msg["id"].as_str().expect("abort id").to_string();
                        self.in_flight_aborts.push_back(id);
                    }
                    Some("extension_ui_response") => {
                        if let Some(uid) = msg["id"].as_str() {
                            self.open_ui_ids.retain(|x| x != uid);
                        }
                    }
                    _ => {}
                }
            }
        }

        fn try_drain_queue(&mut self) {
            if self.st.ready_to_prompt() && !self.st.queue.is_empty() {
                let (_, next) = self.st.queue.remove(0);
                self.em.status(SessionStatus::Running, None);
                let outs = start_prompt(&mut self.st, &self.em, next);
                self.record_outgoing(&outs);
            }
        }

        fn check_invariants(&self) {
            assert_eq!(
                self.hub.info("s").unwrap().pending_permissions,
                self.st.pending_ui.len() as u32,
                "seed={}: hub pending_permissions out of sync with st.pending_ui",
                self.seed
            );
            if !self.settling_interrupt {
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
            let outs = handle_line(&mut self.st, &self.spec, &v, &self.em);
            let new_ends = self.turn_end_count();
            assert!(
                new_ends <= prev_ends + 1,
                "seed={}: duplicate TurnEnd in single step ({prev_ends} -> {new_ends})",
                self.seed
            );
            if new_ends > prev_ends && !allow_aborted_turn_end {
                assert!(
                    !self.st.running,
                    "seed={}: TurnEnd emitted while st.running is true",
                    self.seed
                );
                assert!(
                    self.st.pending_steers.is_empty(),
                    "seed={}: TurnEnd emitted with unresolved pending_steers",
                    self.seed
                );
                assert!(
                    !self.st.pending.values().any(|p| matches!(p, PendingCmd::Steer)),
                    "seed={}: TurnEnd emitted while PendingCmd::Steer is still in flight",
                    self.seed
                );
                assert!(
                    self.st.deferred_turn_end.is_none(),
                    "seed={}: deferred_turn_end leaked after TurnEnd",
                    self.seed
                );
                assert!(
                    self.st.pending_ui.is_empty(),
                    "seed={}: pending_ui leaked after TurnEnd",
                    self.seed
                );
                assert_eq!(self.hub.info("s").unwrap().pending_permissions, 0);
            }
            self.record_outgoing(&outs);
            self.try_drain_queue();
            self.check_invariants();
        }

        fn send_prompt(&mut self) {
            self.msg_seq += 1;
            let text = format!("pi-msg-{}", self.msg_seq);
            self.committed.push(text.clone());
            if self.st.pending_ui.is_empty() {
                self.em.status(SessionStatus::Running, None);
            }
            let outs = handle_send(
                &mut self.st,
                &self.em,
                Prompt {
                    text,
                    images: vec![],
                },
            );
            self.record_outgoing(&outs);
            self.try_drain_queue();
            self.check_invariants();
        }

        fn open_ui(&mut self, rng: &mut PiChaosRng) {
            if !self.st.running {
                return;
            }
            self.ui_seq += 1;
            let uid = format!("ui-{}", self.ui_seq);
            let req = match rng.gen_range(3) {
                0 => {
                    let title = format!(
                        "{PERM_TITLE_PREFIX}{}",
                        json!({"toolCallId": format!("tc-{}", self.ui_seq), "toolName": "bash", "input": {"command": "echo hi"}})
                    );
                    json!({
                        "type": "extension_ui_request",
                        "id": &uid,
                        "method": "confirm",
                        "title": title,
                        "message": "bash: echo hi"
                    })
                }
                1 => json!({
                    "type": "extension_ui_request",
                    "id": &uid,
                    "method": "select",
                    "title": "Pick option",
                    "options": ["A", "B"]
                }),
                _ => json!({
                    "type": "extension_ui_request",
                    "id": &uid,
                    "method": "input",
                    "title": "Enter value",
                    "placeholder": "value"
                }),
            };
            self.open_ui_ids.push(uid);
            self.deliver(req, false);
        }

        fn resolve_one_ui(&mut self, rng: &mut PiChaosRng) {
            if self.open_ui_ids.is_empty() {
                return;
            }
            let idx = rng.gen_range(self.open_ui_ids.len());
            let uid = self.open_ui_ids.remove(idx);
            if let Some(kind) = self.st.pending_ui.remove(&uid) {
                let option_id = match kind {
                    PendingUiKind::Confirm { .. } => "allow_once".to_string(),
                    PendingUiKind::Select | PendingUiKind::Input => "answer".to_string(),
                };
                let _resp = build_ui_response(&uid, &kind, &option_id, &[]);
                self.em.event(EventBody::PermissionResolved {
                    request_id: uid,
                    option_id,
                    answers: vec![],
                });
            }
            self.check_invariants();
        }

        fn deliver_prompt_response(&mut self, rng: &mut PiChaosRng, allow_fail: bool) {
            let Some((pid, _msg)) = self.in_flight_prompts.pop_front() else {
                return;
            };
            let fail = allow_fail && rng.gen_bool(1, 3);
            if !fail {
                self.prompts_ok += 1;
                self.turn_started = true;
                self.deliver(
                    json!({
                        "id": pid,
                        "type": "response",
                        "command": "prompt",
                        "success": true,
                        "data": {"disposition": "started"}
                    }),
                    false,
                );
                return;
            }

            // Prompt !ok: verify all pending_ui are cancelled with PermissionResolved before TurnEnd(error),
            // deferred_turn_end is cleared, and no stale turn state remains.
            self.prompts_err += 1;
            let mut ui_before: Vec<String> = self.st.pending_ui.keys().cloned().collect();
            ui_before.sort();
            if !ui_before.is_empty() {
                self.prompts_err_with_ui += 1;
            }
            let cleared_steers: Vec<String> = self
                .st
                .pending_steers
                .iter()
                .map(|s| s.prompt.text.clone())
                .collect();
            for s in &cleared_steers {
                if let Some(pos) = self.committed.iter().rposition(|c| c == s) {
                    self.committed.remove(pos);
                }
            }
            self.server_steering_queue.clear();
            let prev_ev_len = self.hub.store.events_since("s", 0, 10_000).unwrap().len();

            // Deliver Prompt !ok directly so we can assert pre-drain_queue state accurately.
            let outs = handle_line(
                &mut self.st,
                &self.spec,
                &json!({
                    "id": pid,
                    "type": "response",
                    "command": "prompt",
                    "success": false,
                    "error": "provider rejected prompt"
                }),
                &self.em,
            );

            assert!(!self.st.running, "seed={}: st.running must be false after Prompt !ok", self.seed);
            assert!(self.st.pending_ui.is_empty(), "seed={}: pending_ui must be empty after Prompt !ok", self.seed);
            assert!(
                self.st.pending_steers.is_empty(),
                "seed={}: pending_steers must be empty after Prompt !ok",
                self.seed
            );
            assert!(
                self.st.deferred_turn_end.is_none(),
                "seed={}: deferred_turn_end must be cleared after Prompt !ok",
                self.seed
            );
            assert!(!self.st.turn_aborted, "seed={}: turn_aborted leaked after Prompt !ok", self.seed);
            assert!(
                self.st.last_turn_model.is_none(),
                "seed={}: last_turn_model leaked after Prompt !ok",
                self.seed
            );
            assert_eq!(
                self.hub.info("s").unwrap().pending_permissions,
                0,
                "seed={}: pending_permissions must be 0 after Prompt !ok",
                self.seed
            );

            let all_evs = self.hub.store.events_since("s", 0, 10_000).unwrap();
            let new_evs = &all_evs[prev_ev_len..];
            let turn_end_pos = new_evs
                .iter()
                .position(|e| matches!(&e.body, EventBody::TurnEnd { stop_reason: Some(r), .. } if r == "error"))
                .unwrap_or_else(|| panic!("seed={}: expected TurnEnd(error) on Prompt !ok", self.seed));
            for uid in &ui_before {
                assert!(
                    outs.iter().any(|o| o["type"] == "extension_ui_response" && o["id"] == uid.as_str() && o["cancelled"] == true),
                    "seed={}: missing cancelled extension_ui_response for {uid}",
                    self.seed
                );
                let resolved_pos = new_evs
                    .iter()
                    .position(|e| matches!(&e.body, EventBody::PermissionResolved { request_id, option_id, .. } if request_id == uid && option_id == "cancelled"))
                    .unwrap_or_else(|| panic!("seed={}: missing PermissionResolved for {uid}", self.seed));
                assert!(
                    resolved_pos < turn_end_pos,
                    "seed={}: PermissionResolved for {uid} must precede TurnEnd(error)",
                    self.seed
                );
            }

            self.turn_started = false;
            self.open_ui_ids.clear();
            self.record_outgoing(&outs);
            self.try_drain_queue();
            self.check_invariants();
        }

        fn deliver_next_steer(&mut self, rng: &mut PiChaosRng) {
            let Some((sid, msg)) = self.in_flight_steers.pop_front() else {
                return;
            };
            let tracked = self.st.pending_steers.iter().any(|s| s.rpc_id == sid);
            let running_now = self.st.running;
            let force_reject = self.turn_rejecting_steers;

            let mode = if force_reject {
                0
            } else if !running_now {
                if rng.gen_bool(1, 2) { 0 } else { 1 }
            } else {
                match rng.gen_range(5) {
                    0..=1 => 0, // transient !ok while running == true
                    2..=3 => 1, // ok + disposition: queued
                    _ if self.server_steering_queue.is_empty() && self.st.queue.is_empty() => 2, // ok + handled
                    _ => 1,
                }
            };

            match mode {
                0 => {
                    // Reject steer (!ok)
                    self.turn_rejecting_steers = true;
                    if tracked && !self.settling_interrupt && !self.st.turn_aborted {
                        if running_now {
                            self.steers_err_running += 1;
                        } else {
                            self.steers_err_idle += 1;
                        }
                    }
                    let was_aborted = self.st.turn_aborted;
                    let outs = handle_line(
                        &mut self.st,
                        &self.spec,
                        &json!({
                            "id": sid,
                            "type": "response",
                            "command": "steer",
                            "success": false,
                            "error": "not streaming"
                        }),
                        &self.em,
                    );
                    if tracked && !self.settling_interrupt && !was_aborted {
                        assert!(
                            self.st.queue.iter().any(|(_, p)| p.text == msg),
                            "seed={}: rejected steer {msg:?} (running={running_now}) must be re-queued, never dropped",
                            self.seed
                        );
                    }
                    self.record_outgoing(&outs);
                    self.try_drain_queue();
                    self.check_invariants();
                }
                1 => {
                    // Accepted into Pi steering queue (disposition: queued)
                    if tracked && !self.settling_interrupt {
                        if running_now {
                            self.steers_ok_running += 1;
                            self.server_steering_queue.push_back(msg);
                        } else {
                            self.steers_recovered_clear_queue += 1;
                        }
                    }
                    self.deliver(
                        json!({
                            "id": sid,
                            "type": "response",
                            "command": "steer",
                            "success": true,
                            "data": {"disposition": "queued"}
                        }),
                        false,
                    );
                }
                _ => {
                    // Handled synchronously (disposition: handled)
                    if tracked && !self.settling_interrupt {
                        self.steers_ok_running += 1;
                        self.executed.push(msg);
                    }
                    self.deliver(
                        json!({
                            "id": sid,
                            "type": "response",
                            "command": "steer",
                            "success": true,
                            "data": {"disposition": "handled"}
                        }),
                        false,
                    );
                }
            }
        }

        fn deliver_queue_update_consume(&mut self) {
            if !self.turn_started || !self.st.running || self.server_steering_queue.is_empty() {
                return;
            }
            let acked = self.st.pending_steers.iter().filter(|s| s.acked).count();
            if acked == 0 {
                return;
            }
            let consumed = self.server_steering_queue.pop_front().unwrap();
            self.steers_consumed_queue_update += 1;
            self.executed.push(consumed);
            let remaining: Vec<String> = self.server_steering_queue.iter().cloned().collect();
            self.deliver(
                json!({
                    "type": "queue_update",
                    "steering": remaining,
                    "followUp": []
                }),
                false,
            );
        }

        fn deliver_agent_settled(&mut self, aborted: bool) {
            if !self.turn_started || !self.in_flight_prompts.is_empty() {
                return;
            }
            let uninjected_acked = !aborted
                && !self.st.pending_steers.is_empty()
                && !self.st.pending.values().any(|p| matches!(p, PendingCmd::Steer));
            if uninjected_acked {
                self.steers_recovered_clear_queue += self.st.pending_steers.len();
            }
            self.turn_started = false;
            self.open_ui_ids.clear();
            self.deliver(
                json!({"type": "agent_settled", "aborted": aborted}),
                aborted,
            );
        }

        fn deliver_clear_queue(&mut self) {
            let Some(cid) = self.in_flight_clears.pop_front() else {
                return;
            };
            self.server_steering_queue.clear();
            self.deliver(
                json!({
                    "id": cid,
                    "type": "response",
                    "command": "clear_queue",
                    "success": true,
                    "data": {"steering": [], "followUp": []}
                }),
                false,
            );
        }

        fn deliver_abort(&mut self) {
            let Some(aid) = self.in_flight_aborts.pop_front() else {
                return;
            };
            self.open_ui_ids.clear();
            self.deliver(
                json!({
                    "id": aid,
                    "type": "response",
                    "command": "abort",
                    "success": true,
                    "data": {}
                }),
                true,
            );
        }

        fn trigger_interrupt_and_settle(&mut self, rng: &mut PiChaosRng) {
            self.interrupts_run += 1;
            if !self.st.pending_ui.is_empty() {
                self.interrupts_with_ui += 1;
            }
            if self.st.deferred_turn_end.is_some() {
                self.interrupts_during_deferred += 1;
            }
            if self.st.clearing_queue {
                self.interrupts_during_clear_queue += 1;
            }
            if !self.in_flight_prompts.is_empty() {
                self.interrupts_during_prompt_rpc += 1;
            }

            let mut ui_before: Vec<String> = self.st.pending_ui.keys().cloned().collect();
            ui_before.sort();
            let expect_turn_end = self.st.running || self.st.deferred_turn_end.is_some();
            let prev_ends = self.turn_end_count();
            let prev_ev_len = self.hub.store.events_since("s", 0, 10_000).unwrap().len();
            self.settling_interrupt = true;

            let outs = handle_interrupt(&mut self.st, &self.em);
            let all_evs = self.hub.store.events_since("s", 0, 10_000).unwrap();
            let new_evs = &all_evs[prev_ev_len..];
            for uid in &ui_before {
                assert!(
                    outs.iter().any(|o| o["type"] == "extension_ui_response" && o["id"] == uid.as_str() && o["cancelled"] == true),
                    "seed={}: Interrupt must send cancelled extension_ui_response for {uid}",
                    self.seed
                );
                assert!(
                    new_evs.iter().any(|e| matches!(&e.body, EventBody::PermissionResolved { request_id, option_id, .. } if request_id == uid && option_id == "cancelled")),
                    "seed={}: Interrupt must emit PermissionResolved(cancelled) for {uid}",
                    self.seed
                );
            }
            self.record_outgoing(&outs);
            self.open_ui_ids.clear();
            self.server_steering_queue.clear();

            assert!(self.st.queue.is_empty(), "seed={}: queue must clear on interrupt", self.seed);
            assert!(
                self.st.pending_steers.is_empty(),
                "seed={}: pending_steers must clear on interrupt",
                self.seed
            );
            assert!(
                self.st.pending_ui.is_empty(),
                "seed={}: pending_ui must clear on interrupt",
                self.seed
            );
            assert!(
                self.st.deferred_turn_end.is_none(),
                "seed={}: deferred_turn_end must clear on interrupt",
                self.seed
            );
            assert_eq!(self.hub.info("s").unwrap().pending_permissions, 0);

            // Settle any in-flight Prompt RPC first (FIFO stdin command order in Pi).
            while !self.in_flight_prompts.is_empty() {
                let (pid, _) = self.in_flight_prompts.pop_front().unwrap();
                if rng.gen_bool(1, 3) {
                    self.deliver(
                        json!({
                            "id": pid,
                            "type": "response",
                            "command": "prompt",
                            "success": false,
                            "error": "aborted"
                        }),
                        true,
                    );
                    self.turn_started = false;
                } else {
                    self.turn_started = true;
                    self.deliver(
                        json!({
                            "id": pid,
                            "type": "response",
                            "command": "prompt",
                            "success": true,
                            "data": {"disposition": "started"}
                        }),
                        true,
                    );
                }
            }

            // Interleave late steers, clear_queue, abort, and agent_settled(aborted: true) randomly.
            for _ in 0..128 {
                let has_steer = !self.in_flight_steers.is_empty();
                let has_clear = !self.in_flight_clears.is_empty();
                let has_abort = !self.in_flight_aborts.is_empty();
                let need_settled = self.turn_started;
                if !has_steer && !has_clear && !has_abort && !need_settled {
                    break;
                }
                match rng.gen_range(4) {
                    0 if has_steer => self.deliver_next_steer(rng),
                    1 if has_clear => self.deliver_clear_queue(),
                    2 if has_abort => self.deliver_abort(),
                    _ if need_settled => self.deliver_agent_settled(true),
                    _ => {
                        if has_steer {
                            self.deliver_next_steer(rng);
                        } else if has_clear {
                            self.deliver_clear_queue();
                        } else if has_abort {
                            self.deliver_abort();
                        } else if need_settled {
                            self.deliver_agent_settled(true);
                        }
                    }
                }
            }

            assert!(!self.st.running, "seed={}: st.running leaked after interrupt settle", self.seed);
            assert!(self.st.queue.is_empty(), "seed={}: queue leaked after interrupt settle", self.seed);
            assert!(
                self.st.pending_steers.is_empty(),
                "seed={}: pending_steers leaked after interrupt settle",
                self.seed
            );
            assert!(
                self.st.pending_ui.is_empty(),
                "seed={}: pending_ui leaked after interrupt settle",
                self.seed
            );
            assert!(
                !self.st.clearing_queue,
                "seed={}: clearing_queue stuck true after interrupt settle",
                self.seed
            );
            assert!(
                self.st.deferred_turn_end.is_none(),
                "seed={}: deferred_turn_end leaked after interrupt settle",
                self.seed
            );
            assert!(
                !self.st.turn_aborted,
                "seed={}: turn_aborted leaked after interrupt settle",
                self.seed
            );
            assert_eq!(self.hub.info("s").unwrap().pending_permissions, 0);
            assert_eq!(
                self.turn_end_count(),
                prev_ends + usize::from(expect_turn_end),
                "seed={}: unexpected TurnEnd count after interrupt settle (expect_turn_end={expect_turn_end})",
                self.seed
            );

            self.settling_interrupt = false;
            self.turn_rejecting_steers = false;
            self.committed.clear();
            self.executed.clear();
        }

        fn drain_to_quiescence(&mut self, rng: &mut PiChaosRng) {
            for _ in 0..256 {
                if !self.st.running
                    && !self.turn_started
                    && self.in_flight_prompts.is_empty()
                    && self.in_flight_steers.is_empty()
                    && self.in_flight_clears.is_empty()
                    && self.in_flight_aborts.is_empty()
                    && self.st.queue.is_empty()
                    && self.st.pending_steers.is_empty()
                    && self.st.pending_ui.is_empty()
                {
                    break;
                }
                if !self.open_ui_ids.is_empty() && rng.gen_bool(1, 2) {
                    self.resolve_one_ui(rng);
                    continue;
                }
                if !self.in_flight_prompts.is_empty() {
                    self.deliver_prompt_response(rng, false);
                    continue;
                }
                if !self.in_flight_clears.is_empty() {
                    self.deliver_clear_queue();
                    continue;
                }
                if !self.in_flight_aborts.is_empty() {
                    self.deliver_abort();
                    continue;
                }
                if !self.in_flight_steers.is_empty() && (!self.turn_started || rng.gen_bool(1, 2)) {
                    self.deliver_next_steer(rng);
                    continue;
                }
                if self.turn_started {
                    if !self.server_steering_queue.is_empty() && rng.gen_bool(1, 2) {
                        self.deliver_queue_update_consume();
                    } else {
                        self.deliver_agent_settled(false);
                    }
                    continue;
                }
                panic!(
                    "seed={}: Pi quiescence stall! running={} queue={} pending_steers={} clearing={} ui={}",
                    self.seed,
                    self.st.running,
                    self.st.queue.len(),
                    self.st.pending_steers.len(),
                    self.st.clearing_queue,
                    self.st.pending_ui.len()
                );
            }

            assert!(!self.st.running, "seed={}: running still true at quiescence", self.seed);
            assert!(self.st.queue.is_empty(), "seed={}: queue non-empty at quiescence", self.seed);
            assert!(
                self.st.pending_steers.is_empty(),
                "seed={}: pending_steers non-empty at quiescence",
                self.seed
            );
            assert!(
                self.st.pending_ui.is_empty(),
                "seed={}: pending_ui non-empty at quiescence",
                self.seed
            );
            assert!(!self.st.clearing_queue, "seed={}: clearing_queue stuck", self.seed);
            assert!(
                self.st.deferred_turn_end.is_none(),
                "seed={}: deferred_turn_end stuck",
                self.seed
            );
            assert_eq!(self.hub.info("s").unwrap().pending_permissions, 0);
            assert_eq!(
                self.executed, self.committed,
                "seed={}: committed prompts did not execute in strict FIFO order without drops",
                self.seed
            );
        }
    }

    #[tokio::test]
    async fn chaos_pi_steer_prompt_error_fifo_64_seeds() {
        let mut total_prompts_ok = 0usize;
        let mut total_prompts_err = 0usize;
        let mut total_prompts_err_with_ui = 0usize;
        let mut total_steers_ok_running = 0usize;
        let mut total_steers_err_running = 0usize;
        let mut total_steers_err_idle = 0usize;
        let mut total_consumed = 0usize;
        let mut total_recovered = 0usize;

        for seed in 0..64u64 {
            let mut rng = PiChaosRng::new(seed ^ 0x5110_0001_5EED_F1F0);
            let mut sim = PiChaosSim::new(seed);

            for _ in 0..40 {
                if sim.turn_started
                    && !sim.server_steering_queue.is_empty()
                    && rng.gen_bool(2, 3)
                {
                    sim.deliver_queue_update_consume();
                    continue;
                }
                match rng.gen_range(12) {
                    0..=3 => sim.send_prompt(),
                    4..=5 => sim.deliver_prompt_response(&mut rng, true),
                    6..=7 => sim.deliver_next_steer(&mut rng),
                    8 => sim.deliver_queue_update_consume(),
                    9 => sim.open_ui(&mut rng),
                    10 => {
                        if !sim.open_ui_ids.is_empty() && rng.gen_bool(1, 2) {
                            sim.resolve_one_ui(&mut rng);
                        } else {
                            sim.deliver_agent_settled(false);
                        }
                    }
                    _ => {
                        if !sim.in_flight_clears.is_empty() {
                            sim.deliver_clear_queue();
                        } else {
                            sim.deliver_agent_settled(false);
                        }
                    }
                }
            }
            sim.drain_to_quiescence(&mut rng);

            total_prompts_ok += sim.prompts_ok;
            total_prompts_err += sim.prompts_err;
            total_prompts_err_with_ui += sim.prompts_err_with_ui;
            total_steers_ok_running += sim.steers_ok_running;
            total_steers_err_running += sim.steers_err_running;
            total_steers_err_idle += sim.steers_err_idle;
            total_consumed += sim.steers_consumed_queue_update;
            total_recovered += sim.steers_recovered_clear_queue;
        }

        assert!(total_prompts_ok > 0, "expected Prompt ok responses");
        assert!(total_prompts_err > 0, "expected Prompt !ok responses");
        assert!(
            total_prompts_err_with_ui > 0,
            "expected Prompt !ok while pending_ui was non-empty"
        );
        assert!(total_steers_ok_running > 0, "expected Steer ok while running");
        assert!(
            total_steers_err_running > 0,
            "expected transient Steer !ok while running == true"
        );
        assert!(
            total_steers_err_idle > 0,
            "expected post-agent_settled Steer !ok while running == false"
        );
        assert!(
            total_consumed >= 10,
            "expected robust queue_update steer consumption coverage, got {total_consumed}"
        );
        assert!(
            total_recovered > 0,
            "expected uninjected steer recovery via clear_queue"
        );
    }

    #[tokio::test]
    async fn chaos_pi_interrupt_commutativity_64_seeds() {
        let mut total_interrupts = 0usize;
        let mut total_with_ui = 0usize;
        let mut total_during_deferred = 0usize;
        let mut total_during_clear_queue = 0usize;
        let mut total_during_prompt_rpc = 0usize;

        for seed in 0..64u64 {
            let mut rng = PiChaosRng::new(seed ^ 0x5110_0002_147E_A807);
            let mut sim = PiChaosSim::new(seed);

            for _ in 0..38 {
                if (sim.st.deferred_turn_end.is_some() || sim.st.clearing_queue)
                    && rng.gen_bool(1, 2)
                {
                    sim.trigger_interrupt_and_settle(&mut rng);
                    continue;
                }
                match rng.gen_range(12) {
                    0..=2 => sim.send_prompt(),
                    3 => sim.deliver_prompt_response(&mut rng, true),
                    4..=5 => sim.deliver_next_steer(&mut rng),
                    6 => sim.deliver_queue_update_consume(),
                    7 => sim.open_ui(&mut rng),
                    8 => sim.resolve_one_ui(&mut rng),
                    9 => sim.deliver_agent_settled(false),
                    10 => sim.deliver_clear_queue(),
                    _ => sim.trigger_interrupt_and_settle(&mut rng),
                }
            }
            sim.drain_to_quiescence(&mut rng);

            total_interrupts += sim.interrupts_run;
            total_with_ui += sim.interrupts_with_ui;
            total_during_deferred += sim.interrupts_during_deferred;
            total_during_clear_queue += sim.interrupts_during_clear_queue;
            total_during_prompt_rpc += sim.interrupts_during_prompt_rpc;
        }

        assert!(total_interrupts >= 60, "expected interrupts to be exercised, got {total_interrupts}");
        assert!(total_with_ui > 0, "expected interrupts with active pending_ui");
        assert!(
            total_during_deferred > 0,
            "expected interrupts while deferred_turn_end was held"
        );
        assert!(
            total_during_clear_queue > 0,
            "expected interrupts while clear_queue steer recovery was in flight"
        );
        assert!(
            total_during_prompt_rpc > 0,
            "expected interrupts while PendingCmd::Prompt was still in flight"
        );
    }
}
