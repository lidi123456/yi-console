//! Claude Code adapter: `claude -p --input-format stream-json --output-format stream-json`
//! plus `--permission-prompt-tool stdio`, so permission requests come back over stdin/stdout as control_request(can_use_tool).

use crate::adapters::{summarize_input, AdapterCmd, JsonProc, Prompt, StartSpec};
use crate::agents::common::projects_jsonl::is_blank;
use crate::hub::Emitter;
use crate::util::now_ms;
use yi_proto::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;

pub fn build_args(spec: &StartSpec) -> Vec<String> {
    let mut a: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--permission-prompt-tool",
        "stdio",
        "--include-partial-messages",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(r) = &spec.resume {
        a.push("--resume".into());
        a.push(r.clone());
        if spec.fork_session {
            a.push("--fork-session".into());
        }
    }
    if let Some(m) = spec.model.as_ref().filter(|m| !m.is_empty()) {
        a.push("--model".into());
        a.push(m.clone());
    }
    if let Some(e) = spec.effort.as_ref().filter(|e| !e.is_empty()) {
        a.push("--effort".into());
        a.push(e.clone());
    }
    if let Some(pm) = permission_mode(&spec.permission_mode) {
        a.push("--permission-mode".into());
        a.push(pm.into());
    }
    // Don't add it if the user already set it in extra args, otherwise it's unclear which of two identical flags wins
    if !spec.extra_args.iter().any(|x| x == "--append-system-prompt" || x.starts_with("--append-system-prompt=")) {
        a.push("--append-system-prompt".into());
        a.push(crate::adapters::system_text(spec));
    }
    // Isolated multi-account sessions load user config from `CLAUDE_CONFIG_DIR`. When cwd is `~`,
    // Claude would otherwise treat `~/.claude/settings.json` as project scope and override account env.
    if spec.data_dir.is_some()
        && is_home_dir(&spec.cwd)
        && !spec.extra_args.iter().any(|x| x == "--setting-sources" || x.starts_with("--setting-sources="))
    {
        a.push("--setting-sources".into());
        a.push("user".into());
    }
    a.extend(spec.extra_args.iter().cloned());
    if !crate::computer_use::model_hint(&spec.extra_args).is_empty() {
        allow_tools(&mut a, "mcp__yi_computer_use__*");
    }
    if !crate::browser::model_hint(&spec.extra_args).is_empty() {
        allow_tools(&mut a, "mcp__yi_browser__*");
    }
    if crate::memory::has_in_args(&spec.extra_args) {
        allow_tools(&mut a, "mcp__yi_memory__*");
    }
    if crate::session_mcp::has_in_args(&spec.extra_args) {
        allow_tools(&mut a, "mcp__yi_session__*");
    }
    if crate::review_mcp::has_in_args(&spec.extra_args) {
        allow_tools(&mut a, "mcp__yi_review__*");
    }
    if crate::console_mcp::has_in_args(&spec.extra_args) {
        allow_tools(&mut a, "mcp__yi_console__*");
    }
    // Client MCP tools (a Bot's own tools) are answered by the desktop app, which does its own checks
    for name in &spec.allow_mcp {
        allow_tools(&mut a, &format!("mcp__{name}__*"));
    }
    a
}

fn is_home_dir(cwd: &std::path::Path) -> bool {
    fn norm(p: &std::path::Path) -> String {
        let can = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let s = can.to_string_lossy().trim_end_matches(['/', '\\']).to_string();
        #[cfg(windows)]
        {
            s.to_ascii_lowercase()
        }
        #[cfg(not(windows))]
        s
    }
    let cwd_norm = norm(cwd);
    let mut candidates = Vec::new();
    if let Some(h) = dirs::home_dir() {
        candidates.push(h);
    }
    for key in ["HOME", "USERPROFILE"] {
        if let Some(v) = std::env::var_os(key).filter(|s| !s.is_empty()) {
            candidates.push(std::path::PathBuf::from(v));
        }
    }
    candidates.into_iter().any(|h| norm(&h) == cwd_norm)
}

/// Preauthorize the gateway at the CLI layer too: auto mode can run its classifier before can_use_tool.
/// The gateway continues to enforce the live grant, selected window and plan-mode restrictions.
fn allow_tools(args: &mut Vec<String>, rule: &str) {
    if let Some(index) = args.iter().rposition(|arg| arg == "--allowedTools" || arg == "--allowed-tools" || arg.starts_with("--allowedTools=") || arg.starts_with("--allowed-tools=")) {
        if args[index].contains('=') {
            args[index].push(',');
            args[index].push_str(rule);
        } else {
            args.insert(index + 1, rule.into());
        }
    } else {
        args.extend(["--allowedTools".into(), rule.into()]);
    }
}

/// Our mode names -> Claude's; default passes no argument.
/// Modes Claude switched to itself that we don't know (e.g. dontAsk) are passed back as is, so they survive a resume
fn permission_mode(m: &str) -> Option<&str> {
    match m {
        "" | "default" => None,
        "bypass" => Some("bypassPermissions"),
        other => Some(other),
    }
}

fn from_claude_mode(m: &str) -> &str {
    match m {
        "bypassPermissions" => "bypass",
        "manual" => "default",
        other => other,
    }
}

/// commands returned by initialize: [{name, description, argumentHint}]
pub(crate) fn parse_commands(r: &Value) -> Vec<SlashCommand> {
    r["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c["name"].as_str()?.trim_start_matches('/').to_string();
            Some(SlashCommand {
                description: crate::util::truncate(c["description"].as_str().unwrap_or(""), 200),
                hint: c["argumentHint"].as_str().unwrap_or("").to_string(),
                name,
                kind: None,
                display_name: None,
                scope: None,
            })
        })
        .collect()
}

struct PendingPerm {
    input: Value,
    suggestions: Value,
    /// AskUserQuestion questions; answers are filled in keyed by the question text
    questions: Vec<Question>,
}

#[derive(Default)]
enum ModelUsageTrack {
    #[default]
    Fresh,
    Synced((u64, u64, u64, u64)),
    Gapped,
}

#[derive(Default)]
struct State {
    /// Compacting: Claude resends status=compacting about every 30 s while compacting; only record the first
    compacting: bool,
    ready: bool,
    queue: Vec<Prompt>,
    msg_id: String,
    block_n: HashMap<String, u32>,
    perms: HashMap<String, PendingPerm>,
    last_cost: f64,
    /// Cumulative token totals from `modelUsage` when Claude reports cumulative per-model stats
    model_usage: ModelUsageTrack,
    req_n: u64,
    /// The user clicked interrupt: this turn's error_during_execution isn't shown as an error
    interrupting: bool,
    /// Inside a turn (between sending a message and the result)
    in_turn: bool,
    /// Background tasks, per the list from background_tasks_changed
    tasks: Vec<BackgroundTask>,
    /// Claude's own session id (from system/init), used to locate `subagents/agent-<id>.jsonl`
    session_id: Option<String>,
    /// Parent Agent/Task tool_use_id -> subagent task_id / agentId
    tool_to_task: HashMap<String, String>,
    /// Parent Agent/Task tool calls (id -> (name, input)) so `_yiTaskId` can be attached once learned
    agent_calls: HashMap<String, (String, Value)>,
    /// `(len, mtime)` stamp cache for active Claude subagent JSONL files polled every 2 s
    sub_stamps: HashMap<String, (u64, std::time::SystemTime)>,
    /// Deduplicated streaming `tool_use` ids observed via `parent_tool_use_id` per subagent,
    /// combined via `max` with cumulative counts from `task_progress` and disk polling
    sub_stream_tools: HashMap<String, HashSet<String>>,
    /// Last rate_limit_event said rejected: (resets at ms, limit type). Reported when the turn fails
    rejected: Option<(Option<i64>, Option<String>)>,
    cwd: std::path::PathBuf,
    config_dir: Option<std::path::PathBuf>,
}

struct SubPollResult {
    id: String,
    stamp: (u64, std::time::SystemTime),
    output_file: Option<String>,
    activity: Option<String>,
    activity_detail: Option<String>,
    tool_uses: u64,
    total_tokens: Option<u64>,
    prompt: Option<String>,
    source: Option<String>,
}

pub async fn run(mut spec: StartSpec, em: Emitter, mut rx: mpsc::UnboundedReceiver<AdapterCmd>) {
    let mut carry_queue: Vec<Prompt> = vec![];
    loop {
        let args = build_args(&spec);
        let mut p = match JsonProc::spawn_with_env(&spec.program, &args, &spec.cwd, &spec.env, &spec.env_unset) {
            Ok(p) => p,
            Err(e) => return em.exited_coded(
                ErrorDetail::new("process.spawnFailed").param("program", "claude").param("cause", e.to_string()),
                format!("Failed to start claude: {e}"),
            ),
        };
        let mut st = State {
            queue: std::mem::take(&mut carry_queue),
            cwd: spec.cwd.clone(),
            config_dir: spec.data_dir.clone(),
            ..Default::default()
        };
        if !st.queue.is_empty() {
            st.in_turn = true;
        }
        let _ = p
            .send(&json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}))
            .await;

        let mut killed = false;
        let mut sub_tick = tokio::time::interval(std::time::Duration::from_secs(2));
        sub_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let (poll_tx, mut poll_rx) = mpsc::unbounded_channel::<Vec<SubPollResult>>();
        let mut poll_in_flight = false;
        loop {
            let has_active_subagent = st.tasks.iter().any(|t| t.kind == "local_agent");
            tokio::select! {
                line = p.stdout.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    for out in handle(&mut st, &v, &em) {
                        let _ = p.send(&out).await;
                    }
                    if st.ready && !st.queue.is_empty() {
                        for prompt in std::mem::take(&mut st.queue) {
                            let _ = p.send(&user_msg(&prompt)).await;
                        }
                    }
                }
                _ = sub_tick.tick(), if has_active_subagent && !poll_in_flight => {
                    let targets: Vec<(String, Option<String>, Option<(u64, std::time::SystemTime)>)> = st
                        .tasks
                        .iter()
                        .filter(|t| t.kind == "local_agent")
                        .map(|t| (t.id.clone(), t.output_file.clone(), st.sub_stamps.get(&t.id).copied()))
                        .collect();
                    if !targets.is_empty() {
                        poll_in_flight = true;
                        let config_dir = st.config_dir.clone();
                        let session_id = st.session_id.clone();
                        let tx = poll_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let mut results = Vec::new();
                            for (id, out_file, prev_stamp) in targets {
                                let Some(path) = super::history::find_claude_subagent_file(
                                    config_dir.as_deref(),
                                    session_id.as_deref(),
                                    &id,
                                    out_file.as_deref(),
                                ) else {
                                    continue;
                                };
                                let Ok(meta) = std::fs::metadata(&path) else {
                                    continue;
                                };
                                let stamp = (
                                    meta.len(),
                                    meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                                );
                                if prev_stamp == Some(stamp) {
                                    continue;
                                }
                                if let Ok(log) = super::history::read_claude_subagent_log(&path, 80) {
                                    results.push(SubPollResult {
                                        id,
                                        stamp,
                                        output_file: Some(path.to_string_lossy().to_string()),
                                        activity: log.activity,
                                        activity_detail: log.activity_detail,
                                        tool_uses: log.tool_uses,
                                        total_tokens: log.total_tokens,
                                        prompt: log.prompt,
                                        source: log.source,
                                    });
                                }
                            }
                            let _ = tx.send(results);
                        });
                    }
                }
                Some(results) = poll_rx.recv() => {
                    poll_in_flight = false;
                    let mut changed = false;
                    for r in results {
                        st.sub_stamps.insert(r.id.clone(), r.stamp);
                        em.subagent_meta(&r.id, |rec| {
                            if rec.output_file.is_none() {
                                rec.output_file = r.output_file.clone();
                            }
                            if rec.prompt.is_none() {
                                rec.prompt = r.prompt.clone();
                            }
                            if rec.source.is_none() {
                                rec.source = r.source.clone();
                            }
                            if r.tool_uses > 0 {
                                rec.tool_uses = Some(rec.tool_uses.unwrap_or(0).max(r.tool_uses));
                            }
                            if let Some(tok) = r.total_tokens {
                                rec.total_tokens = Some(rec.total_tokens.unwrap_or(0).max(tok));
                            }
                        });
                        if let Some(t) = st.tasks.iter_mut().find(|t| t.id == r.id) {
                            if t.output_file.is_none() && r.output_file.is_some() {
                                t.output_file = r.output_file;
                                changed = true;
                            }
                            let act_changed = r.activity.is_some() && t.activity != r.activity;
                            if act_changed {
                                t.activity = r.activity;
                                changed = true;
                            }
                            if r.activity_detail.is_some() {
                                if t.activity_detail != r.activity_detail {
                                    t.activity_detail = r.activity_detail;
                                    changed = true;
                                }
                            } else if act_changed && t.activity_detail.is_some() {
                                t.activity_detail = None;
                                changed = true;
                            }
                            if r.tool_uses > 0 && t.tool_uses.unwrap_or(0) < r.tool_uses {
                                t.tool_uses = Some(r.tool_uses);
                                changed = true;
                            }
                            if let Some(tok) = r.total_tokens {
                                if t.total_tokens.unwrap_or(0) < tok {
                                    t.total_tokens = Some(tok);
                                    changed = true;
                                }
                            }
                        }
                    }
                    if changed {
                        em.background_tasks(st.tasks.clone());
                    }
                }
                cmd = rx.recv() => match cmd {
                    Some(AdapterCmd::Send(prompt)) => {
                        st.in_turn = true;
                        em.status(SessionStatus::Running, None);
                        if st.ready { let _ = p.send(&user_msg(&prompt)).await; } else { st.queue.push(prompt); }
                    }
                    Some(AdapterCmd::SetModel(model)) => {
                        st.req_n += 1;
                        let _ = p.send(&json!({"type":"control_request","request_id":format!("model{}", st.req_n),
                            "request":{"subtype":"set_model","model":model}})).await;
                    }
                    Some(AdapterCmd::SetEffort(effort)) => {
                        // Change settings while running; the next request uses the new level; null means back to default
                        st.req_n += 1;
                        let lvl = if effort.is_empty() { Value::Null } else { json!(effort) };
                        let _ = p.send(&json!({"type":"control_request","request_id":format!("effort{}", st.req_n),
                            "request":{"subtype":"apply_flag_settings","settings":{"effortLevel":lvl}}})).await;
                    }
                    Some(AdapterCmd::SetPermissionMode(mode)) => {
                        st.req_n += 1;
                        let m = permission_mode(&mode).unwrap_or("default");
                        let _ = p.send(&json!({"type":"control_request","request_id":format!("pm{}", st.req_n),
                            "request":{"subtype":"set_permission_mode","mode":m}})).await;
                    }
                    Some(AdapterCmd::StopTask(id)) => {
                        st.req_n += 1;
                        let _ = p.send(&json!({"type":"control_request","request_id":format!("stop{}", st.req_n),
                            "request":{"subtype":"stop_task","task_id":id}})).await;
                    }
                    Some(AdapterCmd::Interrupt) => {
                        for m in handle_interrupt(&mut st, &em) {
                            let _ = p.send(&m).await;
                        }
                    }
                    Some(AdapterCmd::Permission { request_id, option_id, answers }) => {
                        if let Some(resp) = permission_response(&mut st, &request_id, &option_id, &answers) {
                            let _ = p.send(&resp).await;
                            em.event(EventBody::PermissionResolved { request_id, option_id, answers });
                        }
                    }
                    Some(AdapterCmd::Kill) | None => { killed = true; break; }
                    Some(_) => {}
                }
            }
        }
        let msg = p.finish(killed).await;
        // Native side-chat fork failed before init (e.g. CLI without --fork-session or missing parent transcript):
        // transparently restart as a fresh session carrying the full portable digest instead of failing the first turn.
        if !st.ready && spec.fork_session && !killed {
            spec.fork_session = false;
            spec.resume = None;
            let fallback = spec.fork_fallback_handoff.take();
            let deferred = match (fallback, st.queue.first_mut()) {
                (Some(fb), Some(first)) => apply_fork_fallback_prompt(&mut first.text, fb),
                (fb, None) => fb,
                (None, Some(_)) => None,
            };
            em.fork_fallback(deferred);
            carry_queue = st.queue;
            continue;
        }
        if !st.ready
            && spec.resume.is_some()
            && !killed
            && msg.as_deref().is_some_and(|m| {
                let low = m.to_lowercase();
                low.contains("no conversation") || low.contains("not found")
            })
        {
            em.resume_fallback();
        }
        em.exited(msg);
        return;
    }
}

/// Strip only leading `<yi-side-context>` blocks, keeping `<yi-session-naming>` and user text intact.
fn strip_side_context_prefix(text: &str) -> &str {
    const OPEN: &str = "<yi-side-context>";
    const CLOSE: &str = "</yi-side-context>";
    let mut t = text.trim();
    while t.starts_with(OPEN) {
        if let Some(idx) = t.find(CLOSE) {
            t = t[idx + CLOSE.len()..].trim();
        } else {
            break;
        }
    }
    t
}

/// Rewrite the first queued prompt when Claude native `--fork-session` falls back to a fresh session.
/// Preserves `<yi-session-naming>` (prefix or suffix); when the prompt starts with a slash command,
/// keeps `/` at byte 0 and returns `Some(fb)` so the hub defers the portable digest to the next turn.
fn apply_fork_fallback_prompt(first_text: &mut String, fb: String) -> Option<String> {
    let rest = strip_side_context_prefix(first_text).to_string();
    if crate::hub::leading_slash_token(&rest).is_some() {
        *first_text = rest;
        return Some(fb);
    }
    *first_text = if rest.is_empty() {
        fb
    } else {
        format!("{fb}\n\n{rest}")
    };
    None
}

fn user_msg(p: &Prompt) -> Value {
    let content = if p.images.is_empty() {
        json!(p.text)
    } else {
        let mut blocks: Vec<Value> = p
            .images
            .iter()
            .map(|i| json!({"type":"image","source":{"type":"base64","media_type":i.mime_type,"data":i.data}}))
            .collect();
        if !p.text.trim().is_empty() {
            blocks.push(json!({"type":"text","text":p.text}));
        }
        json!(blocks)
    };
    json!({"type":"user","message":{"role":"user","content":content},"parent_tool_use_id":null,"session_id":""})
}

fn handle_interrupt(st: &mut State, em: &Emitter) -> Vec<Value> {
    st.interrupting = true;
    let mut out = Vec::new();
    let mut rids: Vec<String> = st.perms.keys().cloned().collect();
    rids.sort();
    for request_id in rids {
        if let Some(resp) = permission_response(st, &request_id, "deny", &[]) {
            out.push(resp);
            em.event(EventBody::PermissionResolved {
                request_id,
                option_id: "cancelled".into(),
                answers: vec![],
            });
        }
    }
    st.req_n += 1;
    out.push(json!({
        "type": "control_request",
        "request_id": format!("int{}", st.req_n),
        "request": {"subtype": "interrupt"}
    }));
    out
}

fn permission_response(st: &mut State, request_id: &str, option_id: &str, answers: &[QuestionAnswer]) -> Option<Value> {
    let pp = st.perms.remove(request_id)?;
    let response = match option_id {
        // AskUserQuestion: fill answers as "question text -> answer", so the model sees them in the tool result
        QUESTION_ANSWER if !pp.questions.is_empty() => {
            let mut map = serde_json::Map::new();
            for q in &pp.questions {
                let a = crate::adapters::answer_text(q, answers);
                if !a.is_empty() {
                    map.insert(q.question.clone(), json!(a));
                }
            }
            let mut input = pp.input.clone();
            input["answers"] = Value::Object(map);
            json!({"behavior":"allow","updatedInput":input})
        }
        QUESTION_SKIP => json!({"behavior":"deny","message":"The user skipped these questions; proceed using your best judgment or explain in your reply what needs confirmation."}),
        "allow_once" => json!({"behavior":"allow","updatedInput":pp.input}),
        "allow_always" => json!({"behavior":"allow","updatedInput":pp.input,
                                  "updatedPermissions": pp.suggestions}),
        _ => json!({"behavior":"deny","message":"The user denied this action in Yi Console."}),
    };
    Some(json!({"type":"control_response","response":{
        "subtype":"success","request_id":request_id,"response":response}}))
}

/// Handle one line of output; returns messages to write back to stdin
fn handle(st: &mut State, v: &Value, em: &Emitter) -> Vec<Value> {
    let mut out = vec![];
    match v["type"].as_str().unwrap_or("") {
        "system" => {
            if v["subtype"] == "init" {
                // After a background task ends, Claude starts a turn on its own to handle the result, with no user message
                if !st.in_turn {
                    st.in_turn = true;
                    em.status(SessionStatus::Running, None);
                }
                if let Some(id) = v["session_id"].as_str() {
                    st.session_id = Some(id.to_string());
                    em.external_id(id);
                }
                if let Some(m) = v["model"].as_str() {
                    em.model(m);
                }
            }
            if let Some(ev) = system_notice(v) {
                em.event(ev);
            }
            match v["subtype"].as_str().unwrap_or("") {
                "background_tasks_changed" => {
                    st.tasks = merge_tasks(&st.tasks, &v["tasks"], now_ms());
                    for t in &st.tasks {
                        if t.kind == "local_agent" {
                            em.subagent_meta(&t.id, |rec| {
                                rec.status = "running".into();
                                if rec.description.is_empty() && !t.description.is_empty() {
                                    rec.description = t.description.clone();
                                }
                                if rec.started_at.is_none() {
                                    rec.started_at = Some(t.started_at);
                                }
                                if rec.output_file.is_none() && t.output_file.is_some() {
                                    rec.output_file = t.output_file.clone();
                                }
                            });
                        }
                    }
                    em.background_tasks(st.tasks.clone());
                }
                "task_started" => {
                    if let Some(tid) = v["task_id"].as_str().filter(|s| !s.is_empty()) {
                        let tuid = v["tool_use_id"].as_str().filter(|s| !s.is_empty());
                        let kind = v["task_type"].as_str().filter(|s| !s.is_empty()).unwrap_or("local_agent").to_string();
                        let is_sub = kind == "local_agent";
                        let desc = v["description"].as_str().unwrap_or("").to_string();
                        let prompt = v["prompt"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string);
                        let out_file = v["output_file"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                        let now = now_ms();
                        if let Some(tu) = tuid {
                            bind_claude_tool_to_task(st, tu, tid, em);
                        }
                        if is_sub {
                            em.subagent_meta(tid, |rec| {
                                rec.status = "running".into();
                                if !desc.is_empty() {
                                    rec.description = desc.clone();
                                }
                                if rec.prompt.is_none() && prompt.is_some() {
                                    rec.prompt = prompt.clone();
                                }
                                if rec.started_at.is_none() {
                                    rec.started_at = Some(now);
                                }
                                if rec.output_file.is_none() && out_file.is_some() {
                                    rec.output_file = out_file.clone();
                                }
                            });
                        }
                        if let Some(t) = st.tasks.iter_mut().find(|t| t.id == tid) {
                            let mut changed = false;
                            if t.tool_use_id.is_none() && tuid.is_some() {
                                t.tool_use_id = tuid.map(str::to_string);
                                changed = true;
                            }
                            if t.output_file.is_none() && out_file.is_some() {
                                t.output_file = out_file;
                                changed = true;
                            }
                            if is_sub && !t.inspectable {
                                t.inspectable = true;
                                changed = true;
                            }
                            if changed {
                                em.background_tasks(st.tasks.clone());
                            }
                        } else {
                            st.tasks.push(BackgroundTask {
                                id: tid.to_string(),
                                kind,
                                description: desc,
                                started_at: now,
                                output_file: out_file,
                                unstoppable: false,
                                tool_use_id: tuid.map(str::to_string),
                                inspectable: is_sub,
                                ..Default::default()
                            });
                            em.background_tasks(st.tasks.clone());
                        }
                    }
                }
                "task_progress" => {
                    if let Some(tid) = v["task_id"].as_str().filter(|s| !s.is_empty()) {
                        if let Some(tu) = v["tool_use_id"].as_str().filter(|s| !s.is_empty()) {
                            bind_claude_tool_to_task(st, tu, tid, em);
                        }
                        let last_tool = v["last_tool_name"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                        let summary = v["summary"].as_str().filter(|s| !s.trim().is_empty()).map(|s| crate::util::truncate(s.trim(), 120));
                        let desc = v["description"].as_str().filter(|s| !s.trim().is_empty()).map(|s| crate::util::truncate(s.trim(), 120));
                        let tool_uses = v["usage"]["tool_uses"].as_u64();
                        let total_tokens = v["usage"]["total_tokens"].as_u64();
                        em.subagent_meta(tid, |rec| {
                            if let Some(n) = tool_uses {
                                rec.tool_uses = Some(rec.tool_uses.unwrap_or(0).max(n));
                            }
                            if let Some(tok) = total_tokens {
                                rec.total_tokens = Some(rec.total_tokens.unwrap_or(0).max(tok));
                            }
                        });
                        if let Some(t) = st.tasks.iter_mut().find(|t| t.id == tid) {
                            let mut changed = false;
                            let act_changed = last_tool
                                .as_ref()
                                .is_some_and(|act| t.activity.as_deref() != Some(act.as_str()));
                            if let Some(act) = last_tool {
                                if act_changed {
                                    t.activity = Some(act);
                                    changed = true;
                                }
                            }
                            let detail = summary.or_else(|| desc.filter(|d| d != &t.description));
                            if let Some(d) = detail {
                                if t.activity_detail.as_deref() != Some(d.as_str()) {
                                    t.activity_detail = Some(d);
                                    changed = true;
                                }
                            } else if act_changed && t.activity_detail.is_some() {
                                t.activity_detail = None;
                                changed = true;
                            }
                            if let Some(n) = tool_uses {
                                if t.tool_uses.unwrap_or(0) < n {
                                    t.tool_uses = Some(n);
                                    changed = true;
                                }
                            }
                            if let Some(tok) = total_tokens {
                                if t.total_tokens.unwrap_or(0) < tok {
                                    t.total_tokens = Some(tok);
                                    changed = true;
                                }
                            }
                            if changed {
                                em.background_tasks(st.tasks.clone());
                            }
                        }
                    }
                }
                "task_notification" => {
                    if let Some(tid) = v["task_id"].as_str().filter(|s| !s.is_empty()) {
                        if let Some(tu) = v["tool_use_id"].as_str().filter(|s| !s.is_empty()) {
                            bind_claude_tool_to_task(st, tu, tid, em);
                        }
                        let out_file = v["output_file"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                        let is_subagent = is_claude_subagent_task(st, tid, v);
                        if is_subagent {
                            let status = match v["status"].as_str().unwrap_or("") {
                                "completed" => "completed",
                                "failed" => "failed",
                                "stopped" | "killed" => "stopped",
                                other if !other.is_empty() => other,
                                _ => "completed",
                            };
                            let tool_uses = v["usage"]["tool_uses"].as_u64();
                            let total_tokens = v["usage"]["total_tokens"].as_u64();
                            let now = now_ms();
                            em.subagent_meta(tid, |rec| {
                                rec.status = status.into();
                                rec.ended_at = Some(now);
                                if rec.output_file.is_none() && out_file.is_some() {
                                    rec.output_file = out_file.clone();
                                }
                                if let Some(n) = tool_uses {
                                    rec.tool_uses = Some(rec.tool_uses.unwrap_or(0).max(n));
                                }
                                if let Some(tok) = total_tokens {
                                    rec.total_tokens = Some(rec.total_tokens.unwrap_or(0).max(tok));
                                }
                            });
                        }
                    }
                    if let Some(ev) = task_notice(st, v) {
                        em.event(ev);
                    }
                    // Normally a background_tasks_changed follows, but don't count on it: an ended task leaves the list now
                    if matches!(v["status"].as_str(), Some("completed" | "failed" | "stopped" | "killed")) {
                        if let Some(tid) = v["task_id"].as_str() {
                            st.sub_stamps.remove(tid);
                            st.sub_stream_tools.remove(tid);
                        }
                        let n = st.tasks.len();
                        st.tasks.retain(|t| Some(t.id.as_str()) != v["task_id"].as_str());
                        if st.tasks.len() != n {
                            em.background_tasks(st.tasks.clone());
                        }
                    }
                }
                "compact_boundary" => {
                    st.compacting = false;
                    em.event(compact_done(&v["compact_metadata"]))
                }
                // Compaction start and failure are only reported in status (compacting / compact_result)
                "status" if v["status"] == "compacting" => {
                    if !std::mem::replace(&mut st.compacting, true) {
                        em.event(compact_event("start"))
                    }
                }
                "status" if v["compact_result"].as_str().is_some_and(|r| r != "success") => {
                    st.compacting = false;
                    em.event(compact_event("failed"))
                }
                "status" if v.get("status").is_some_and(Value::is_null) => {
                    st.compacting = false;
                }
                _ => {}
            }
            // Permission mode changed (switched by us, or Claude leaving plan after planning)
            if let Some(m) = v["permissionMode"].as_str() {
                em.permission_mode(from_claude_mode(m));
            }
        }
        "control_response" => {
            let rid = v["response"]["request_id"].as_str().unwrap_or("");
            let r = &v["response"]["response"];
            if rid == "init" && !st.ready {
                st.ready = true;
                em.models(parse_models(r));
                let mut cmds = parse_commands(r);
                crate::skills::classify_commands(
                    &AgentId::builtin(crate::agents::claude::ID),
                    &mut cmds,
                    &st.cwd,
                    st.config_dir.as_deref(),
                );
                em.commands(cmds);
                st.req_n += 1;
                out.push(json!({"type":"control_request","request_id":format!("ctx{}", st.req_n),
                    "request":{"subtype":"get_context_usage"}}));
                if st.queue.is_empty() {
                    em.status(SessionStatus::Idle, None);
                }
            } else if rid.starts_with("model") {
                if v["response"]["subtype"] == "error" {
                    let msg = v["response"]["error"].as_str().unwrap_or("Failed to switch model");
                    em.event(EventBody::error_coded(
                        ErrorDetail::new("model.switchFailed").param("cause", msg),
                        format!("Failed to switch model: {msg}"),
                    ));
                } else if let Some(m) = r["model"].as_str() {
                    em.model(m);
                }
            } else if rid.starts_with("effort") && v["response"]["subtype"] == "error" {
                let msg = v["response"]["error"].as_str().unwrap_or("");
                em.event(EventBody::error_coded(
                    ErrorDetail::new("model.effortFailed").param("cause", msg),
                    format!("Failed to change thinking level: {msg}"),
                ));
            } else if rid.starts_with("pm") && v["response"]["subtype"] == "error" {
                let msg = v["response"]["error"].as_str().unwrap_or("");
                em.event(EventBody::error_coded(
                    ErrorDetail::new("perm.modeSwitchFailed").param("cause", msg),
                    format!("Failed to change approval mode: {msg}"),
                ));
            } else if rid.starts_with("stop") && v["response"]["subtype"] == "error" {
                let msg = v["response"]["error"].as_str().unwrap_or("");
                em.event(EventBody::error_coded(
                    ErrorDetail::new("bgTask.stopFailed").param("cause", msg),
                    format!("Failed to stop background task: {msg}"),
                ));
            } else if rid.starts_with("ctx") {
                if let Some(p) = r["percentage"].as_f64() {
                    em.context(p);
                }
            }
        }
        "stream_event" => {
            if !v["parent_tool_use_id"].is_null() {
                return out;
            }
            let e = &v["event"];
            match e["type"].as_str().unwrap_or("") {
                "message_start" => {
                    st.msg_id = e["message"]["id"].as_str().unwrap_or("").to_string();
                }
                "content_block_delta" if e["delta"]["type"] == "text_delta" => {
                    if let Some(t) = e["delta"]["text"].as_str() {
                        em.event(EventBody::assistant_delta(st.msg_id.clone(), t));
                    }
                }
                "content_block_delta" if e["delta"]["type"] == "thinking_delta" => {
                    if let Some(t) = e["delta"]["thinking"].as_str() {
                        em.event(EventBody::thinking_delta(st.msg_id.clone(), t));
                    }
                }
                _ => {}
            }
        }
        "assistant" => {
            let msg = &v["message"];
            let mid = msg["id"].as_str().unwrap_or("").to_string();
            // Messages inside a subagent (Agent / Task) carry parent_tool_use_id: keep out of the main timeline,
            // but buffer them in the subagent's read-only inspector and update live background task activity.
            if let Some(puid) = v["parent_tool_use_id"].as_str().filter(|s| !s.is_empty()) {
                let sub_id = st.tool_to_task.get(puid).cloned().unwrap_or_else(|| puid.to_string());
                let mut task_changed = false;
                for block in msg["content"].as_array().into_iter().flatten() {
                    let n = st.block_n.entry(mid.clone()).or_insert(0);
                    *n += 1;
                    let bid = format!("{mid}:{n}");
                    for ev in blocks_to_events(block, &bid) {
                        if let EventBody::ToolCall { id, name, title, .. } = &ev {
                            let stream_count = {
                                let seen = st.sub_stream_tools.entry(sub_id.clone()).or_default();
                                seen.insert(id.clone());
                                seen.len() as u64
                            };
                            let next_detail = (!title.is_empty()).then(|| crate::util::truncate(title, 120));
                            if let Some(t) = st.tasks.iter_mut().find(|t| t.id == sub_id) {
                                t.activity = Some(name.clone());
                                t.activity_detail = next_detail;
                                t.tool_uses = Some(t.tool_uses.unwrap_or(0).max(stream_count));
                                task_changed = true;
                            }
                            em.subagent_meta(&sub_id, |rec| {
                                rec.tool_uses = Some(rec.tool_uses.unwrap_or(0).max(stream_count));
                            });
                        }
                        em.subagent_event(&sub_id, ev);
                    }
                }
                if task_changed {
                    em.background_tasks(st.tasks.clone());
                }
                return out;
            }
            for block in msg["content"].as_array().into_iter().flatten() {
                let n = st.block_n.entry(mid.clone()).or_insert(0);
                *n += 1;
                let bid = format!("{mid}:{n}");
                for ev in blocks_to_events(block, &bid) {
                    if let EventBody::ToolCall { id, name, input, .. } = &ev {
                        if matches!(name.as_str(), "Agent" | "Task") {
                            st.agent_calls.insert(id.clone(), (name.clone(), input.clone()));
                        }
                    }
                    em.event(ev);
                }
            }
        }
        "user" => {
            // Inspect tool_result blocks even for subagent-owned user frames so background Bash commands
            // spawned inside a subagent still discover their `.output` file, and Agent launches bind `agentId`.
            if set_output_files(st, &v["message"]["content"], em) {
                em.background_tasks(st.tasks.clone());
            }
            if let Some(puid) = v["parent_tool_use_id"].as_str().filter(|s| !s.is_empty()) {
                let sub_id = st.tool_to_task.get(puid).cloned().unwrap_or_else(|| puid.to_string());
                for ev in user_content_events(&v["message"]["content"]) {
                    if matches!(ev, EventBody::ToolResult { .. }) {
                        em.subagent_event(&sub_id, ev);
                    }
                }
                return out;
            }
            for ev in user_content_events(&v["message"]["content"]) {
                if !matches!(ev, EventBody::UserMessage { .. }) {
                    em.event(ev);
                }
            }
        }
        "control_request" => {
            let rid = v["request_id"].as_str().unwrap_or("").to_string();
            let req = &v["request"];
            match req["subtype"].as_str().unwrap_or("") {
                "can_use_tool" if em.desktop_tool_allowed(req["tool_name"].as_str().unwrap_or("")) => {
                    // The gateway still validates the selected window, live grant and read-only policy.
                    out.push(json!({"type":"control_response","response":{
                        "subtype":"success","request_id":rid,"response":{"behavior":"allow","updatedInput":req["input"]}}}));
                }
                "can_use_tool" if req["tool_name"] == "AskUserQuestion" => {
                    let input = req["input"].clone();
                    let questions = ask_questions(&input);
                    st.perms.insert(
                        rid.clone(),
                        PendingPerm {
                            input: input.clone(),
                            suggestions: Value::Null,
                            questions: questions.clone(),
                        },
                    );
                    em.event(EventBody::PermissionRequest {
                        request_id: rid,
                        tool_name: "AskUserQuestion".into(),
                        title: "Claude has a question for you".into(),
                        title_detail: Some(ErrorDetail::new("question.promptTitle").param("name", "Claude")),
                        input,
                        options: crate::adapters::question_options(),
                        questions,
                    });
                }
                "can_use_tool" => {
                    let name = req["tool_name"].as_str().unwrap_or("tool").to_string();
                    let input = req["input"].clone();
                    let suggestions = req["permission_suggestions"].clone();
                    let mut options = vec![PermissionOption {
                        id: "allow_once".into(),
                        label: "Allow".into(),
                        kind: "allow_once".into(),
                        label_key: Some("perm.allow".into()),
                    }];
                    if suggestions.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                        options.push(PermissionOption {
                            id: "allow_always".into(),
                            label: "Always allow".into(),
                            kind: "allow_always".into(),
                            label_key: Some("perm.allowAlways".into()),
                        });
                    }
                    options.push(PermissionOption {
                        id: "reject_once".into(),
                        label: "Deny".into(),
                        kind: "reject_once".into(),
                        label_key: Some("perm.deny".into()),
                    });
                    let title = req["description"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(|d| format!("{name}: {d}"))
                        .unwrap_or_else(|| format!("{name}: {}", summarize_input(&name, &input)));
                    st.perms.insert(
                        rid.clone(),
                        PendingPerm {
                            input: input.clone(),
                            suggestions,
                            questions: vec![],
                        },
                    );
                    em.event(EventBody::PermissionRequest {
                        request_id: rid,
                        tool_name: name,
                        title,
                        title_detail: None,
                        input,
                        options,
                        questions: vec![],
                    });
                }
                _ => {
                    // Capabilities we didn't register (hook_callback / mcp_message, etc.): reply with an empty success
                    out.push(json!({"type":"control_response","response":{
                        "subtype":"success","request_id":rid,"response":{}}}));
                }
            }
        }
        "rate_limit_event" => st.rejected = rejected_limit(&v["rate_limit_info"]),
        "result" => {
            st.in_turn = false;
            st.compacting = false;
            let u = &v["usage"];
            let total = v["total_cost_usd"].as_f64().unwrap_or(0.0);
            // total_cost_usd is cumulative within the process; convert to this turn's increment
            let cost = if total >= st.last_cost {
                total - st.last_cost
            } else {
                total
            };
            st.last_cost = total;
            let u_in = u["input_tokens"].as_u64().unwrap_or(0);
            let u_out = u["output_tokens"].as_u64().unwrap_or(0);
            let u_cr = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
            let u_cw = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
            let prev_track = std::mem::replace(&mut st.model_usage, ModelUsageTrack::Gapped);
            let (input_tokens, output_tokens, cache_read_tokens, cache_write_tokens) =
                match sum_model_usage(&v["modelUsage"]) {
                    Some((mi, mo, mcr, mcw, _mcost)) if matches!(prev_track, ModelUsageTrack::Fresh) => {
                        st.model_usage = ModelUsageTrack::Synced((mi, mo, mcr, mcw));
                        (mi, mo, mcr, mcw)
                    }
                    Some((mi, mo, mcr, mcw, mcost))
                        if cost > 0.0 && mcost > 0.0 && (total - cost).abs() > 1e-9 =>
                    {
                        let is_cumulative = (mcost - total).abs() < (mcost - cost).abs();
                        if is_cumulative {
                            st.model_usage = ModelUsageTrack::Synced((mi, mo, mcr, mcw));
                            match prev_track {
                                ModelUsageTrack::Synced(p)
                                    if mi >= p.0 && mo >= p.1 && mcr >= p.2 && mcw >= p.3 =>
                                {
                                    (mi - p.0, mo - p.1, mcr - p.2, mcw - p.3)
                                }
                                _ => (u_in, u_out, u_cr, u_cw),
                            }
                        } else {
                            st.model_usage = ModelUsageTrack::Synced((mi, mo, mcr, mcw));
                            (mi, mo, mcr, mcw)
                        }
                    }
                    _ => (u_in, u_out, u_cr, u_cw),
                };
            if input_tokens + output_tokens + cache_read_tokens + cache_write_tokens > 0 || cost > 0.0 {
                em.event(EventBody::Usage {
                    usage: Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                        cost_usd: cost,
                        credits: 0.0,
                    },
                });
            }
            let interrupted = std::mem::take(&mut st.interrupting) && v["subtype"] == "error_during_execution";
            if v["is_error"].as_bool().unwrap_or(false) && !interrupted {
                let msg = v["result"]
                    .as_str()
                    .or(v["subtype"].as_str())
                    .unwrap_or("Execution error")
                    .to_string();
                let rejected = st.rejected.take();
                if rejected.is_some() || crate::adapters::is_usage_limit_text(&msg) {
                    let (resets_at, limit) = rejected.unwrap_or_default();
                    em.event(EventBody::error(msg));
                    em.event(crate::adapters::limit_hit(resets_at, limit));
                } else {
                    em.event(EventBody::error(msg));
                }
            }
            em.event(EventBody::TurnEnd {
                stop_reason: if interrupted {
                    Some("interrupted".into())
                } else {
                    v["stop_reason"].as_str().map(str::to_string)
                },
                model: None,
            });
            // Ask for context usage after the turn ends
            st.req_n += 1;
            out.push(json!({"type":"control_request","request_id":format!("ctx{}", st.req_n),
                "request":{"subtype":"get_context_usage"}}));
        }
        _ => {}
    }
    out
}

fn sum_model_usage(mu: &Value) -> Option<(u64, u64, u64, u64, f64)> {
    let obj = mu.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let mut input = 0u64;
    let mut output = 0u64;
    let mut cache_read = 0u64;
    let mut cache_write = 0u64;
    let mut cost = 0.0f64;
    for v in obj.values() {
        input += v["inputTokens"].as_u64().unwrap_or(0);
        output += v["outputTokens"].as_u64().unwrap_or(0);
        cache_read += v["cacheReadInputTokens"].as_u64().unwrap_or(0);
        cache_write += v["cacheCreationInputTokens"].as_u64().unwrap_or(0);
        cost += v["costUSD"].as_f64().unwrap_or(0.0);
    }
    (input + output + cache_read + cache_write > 0).then_some((input, output, cache_read, cache_write, cost))
}

/// models in the initialize response
pub fn parse_models(r: &Value) -> Vec<ModelOption> {
    r["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            Some(ModelOption {
                id: m["value"].as_str()?.to_string(),
                name: m["displayName"].as_str().unwrap_or("").to_string(),
                description: m["description"].as_str().unwrap_or("").to_string(),
                resolved: m["resolvedModel"].as_str().unwrap_or("").to_string(),
                efforts: if m["supportsEffort"].as_bool().unwrap_or(false) {
                    strings(&m["supportedEffortLevels"])
                } else {
                    vec![]
                },
                default_effort: String::new(),
            })
        })
        .collect()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(String::from))
        .collect()
}

/// Claude Code's own notices: retrying after a reply was interrupted by safety mechanisms, retrying failed requests, etc.
/// Without showing them, the UI just spins forever
fn system_notice(v: &Value) -> Option<EventBody> {
    match v["subtype"].as_str()? {
        "informational" => {
            let c = v["content"].as_str()?.trim();
            if c.is_empty() {
                None
            } else if c.contains("safeguards stopped") {
                Some(EventBody::system_coded(
                    ErrorDetail::new("claude.safeguardRetry"),
                    "The previous reply was interrupted by model safeguards; Claude is retrying automatically",
                ))
            } else {
                Some(EventBody::system(c))
            }
        }
        "api_retry" => {
            let attempt = v["attempt"].as_u64().unwrap_or(0);
            let status_code = v["error_status"].as_u64();
            let wait_secs = v["retry_delay_ms"].as_u64().map(|ms| (ms + 999) / 1000);
            let status_en = status_code.map(|s| format!(" (HTTP {s})")).unwrap_or_default();
            let wait_en = wait_secs.map(|s| format!(", retrying in {s}s")).unwrap_or_default();
            let text = format!("Model request failed{status_en}{wait_en} (attempt {attempt})");
            let detail = match (status_code, wait_secs) {
                (Some(s), Some(w)) => ErrorDetail::new("claude.apiRetryStatusWait")
                    .param("status", s)
                    .param("secs", w)
                    .param("attempt", attempt),
                (Some(s), None) => ErrorDetail::new("claude.apiRetryStatus")
                    .param("status", s)
                    .param("attempt", attempt),
                (None, Some(w)) => ErrorDetail::new("claude.apiRetryWait")
                    .param("secs", w)
                    .param("attempt", attempt),
                (None, None) => ErrorDetail::new("claude.apiRetry").param("attempt", attempt),
            };
            Some(EventBody::system_coded(detail, text))
        }
        _ => None,
    }
}

/// rate_limit_event's rate_limit_info: Some((reset time ms, limit type)) when requests are rejected, None once allowed again.
/// `{"status":"rejected","resetsAt":1793118000,"rateLimitType":"five_hour",…}`; allowed_warning is only a warning
fn rejected_limit(info: &Value) -> Option<(Option<i64>, Option<String>)> {
    if info["status"] != "rejected" {
        return None;
    }
    let resets = info["resetsAt"].as_i64().map(|s| s * 1000);
    let kind = info["rateLimitType"].as_str().map(str::to_string);
    Some((resets, kind))
}

fn compact_event(phase: &str) -> EventBody {
    EventBody::Compact { phase: phase.into(), trigger: None, pre_tokens: None, post_tokens: None, duration_ms: None }
}

/// compact_metadata of compact_boundary: trigger, tokens before/after, duration
fn compact_done(m: &Value) -> EventBody {
    EventBody::Compact {
        phase: "done".into(),
        trigger: m["trigger"].as_str().map(String::from),
        pre_tokens: m["pre_tokens"].as_u64(),
        post_tokens: m["post_tokens"].as_u64(),
        duration_ms: m["duration_ms"].as_u64(),
    }
}

/// tasks in background_tasks_changed are all current background tasks; existing ones keep their discovery time,
/// output file, and live subagent activity metadata.
fn merge_tasks(old: &[BackgroundTask], tasks: &Value, now: i64) -> Vec<BackgroundTask> {
    tasks
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let id = t["task_id"].as_str()?;
            let prev = old.iter().find(|o| o.id == id);
            let kind = t["task_type"].as_str().unwrap_or("").to_string();
            let output_file = t["output_file"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| prev.and_then(|p| p.output_file.clone()));
            let inspectable = kind == "local_agent";
            Some(BackgroundTask {
                id: id.to_string(),
                kind,
                description: t["description"].as_str().unwrap_or("").to_string(),
                started_at: prev.map(|p| p.started_at).unwrap_or(now),
                output_file,
                unstoppable: false,
                tool_use_id: t["tool_use_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| prev.and_then(|p| p.tool_use_id.clone())),
                activity: prev.and_then(|p| p.activity.clone()),
                activity_detail: prev.and_then(|p| p.activity_detail.clone()),
                tool_uses: prev.and_then(|p| p.tool_uses),
                total_tokens: prev.and_then(|p| p.total_tokens),
                inspectable,
            })
        })
        .collect()
}

fn bind_claude_tool_to_task(st: &mut State, tool_use_id: &str, task_id: &str, em: &Emitter) {
    if tool_use_id.is_empty() || task_id.is_empty() {
        return;
    }
    let is_new = st.tool_to_task.get(tool_use_id).map(String::as_str) != Some(task_id);
    st.tool_to_task.insert(tool_use_id.to_string(), task_id.to_string());
    if let Some(prev_tools) = st.sub_stream_tools.remove(tool_use_id) {
        st.sub_stream_tools
            .entry(task_id.to_string())
            .or_default()
            .extend(prev_tools);
    }
    em.subagent_alias(tool_use_id, task_id);
    if is_new {
        if let Some((name, input)) = st.agent_calls.get_mut(tool_use_id) {
            if let Some(obj) = input.as_object_mut() {
                obj.insert("_yiTaskId".into(), json!(task_id));
            }
            let title = summarize_input(name, input);
            let prompt = input["prompt"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string);
            let desc = input["description"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_string);
            em.subagent_meta(task_id, |rec| {
                if rec.prompt.is_none() && prompt.is_some() {
                    rec.prompt = prompt;
                }
                if rec.description.is_empty() {
                    if let Some(d) = desc {
                        rec.description = d;
                    }
                }
            });
            em.event(EventBody::ToolCall {
                id: tool_use_id.to_string(),
                name: name.clone(),
                title,
                input: input.clone(),
                diffs: vec![],
            });
        }
    }
}

fn extract_field_token<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = text.split(key).nth(1)?;
    let tok = rest
        .trim_start()
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '"' | '\''))
        .next()?
        .trim_end_matches('.');
    (!tok.is_empty()).then_some(tok)
}

fn extract_output_path(text: &str) -> Option<String> {
    if let Some(rest) = text.split("Output is being written to: ").nth(1) {
        if let Some(end) = rest.find(".output") {
            return Some(rest[..end + ".output".len()].to_string());
        }
        let line = rest.lines().next().unwrap_or("").trim().trim_end_matches('.');
        if !line.is_empty() {
            return Some(line.to_string());
        }
    }
    for prefix in ["output_file:", "outputFile:"] {
        if let Some(rest) = text.split(prefix).nth(1) {
            let path = rest.lines().next().unwrap_or("").trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
            if !path.is_empty() {
                return Some(path.to_string());
            }
        }
    }
    None
}

/// Inspect tool_result blocks for background command `.output` paths and async Agent `agentId` / `output_file`.
fn set_output_files(st: &mut State, content: &Value, em: &Emitter) -> bool {
    let mut changed = false;
    for item in content.as_array().into_iter().flatten() {
        let text = match &item["content"] {
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
            _ => continue,
        };
        let tuid = item["tool_use_id"].as_str().unwrap_or("");
        let out_path = extract_output_path(&text);

        // Background or foreground Agent/Task tool_result carries `agentId: <id>` and optionally `output_file: <path>`.
        // Gate strictly to known Agent/Task tool_use_ids or known local_agent tasks so Read/Grep/Bash outputs
        // containing `agentId:` / `output_file:` text cannot pollute subagent metadata or inject arbitrary paths.
        let is_agent_call = !tuid.is_empty()
            && (st.agent_calls.contains_key(tuid) || st.tool_to_task.contains_key(tuid));
        let agent_id = extract_field_token(&text, "agentId:")
            .or_else(|| extract_field_token(&text, "agent_id:"))
            .filter(|id| crate::adapters::is_valid_task_id(id));
        if let Some(aid) = agent_id {
            let matches_known_agent = st.tasks.iter().any(|t| {
                t.id == aid
                    && t.kind == "local_agent"
                    && (t.tool_use_id.is_none() || t.tool_use_id.as_deref() == Some(tuid))
            });
            if is_agent_call || matches_known_agent {
                if !tuid.is_empty() {
                    bind_claude_tool_to_task(st, tuid, aid, em);
                }
                if let Some(path) = out_path.as_ref() {
                    em.subagent_meta(aid, |rec| {
                        if rec.output_file.is_none() {
                            rec.output_file = Some(path.clone());
                        }
                    });
                }
                if let Some(t) = st.tasks.iter_mut().find(|t| t.id == aid && t.kind == "local_agent") {
                    if t.tool_use_id.is_none() && !tuid.is_empty() {
                        t.tool_use_id = Some(tuid.to_string());
                        changed = true;
                    }
                    if t.output_file.is_none() && out_path.is_some() {
                        t.output_file = out_path.clone();
                        changed = true;
                    }
                }
            }
        }

        // Background Bash command output file: match by `ID: <task_id>` or filename `<task_id>.output`
        if let Some(path) = out_path {
            for t in st.tasks.iter_mut() {
                if t.kind != "local_agent"
                    && t.output_file.is_none()
                    && (text.contains(&format!("ID: {}", t.id))
                        || path.ends_with(&format!("{}.output", t.id)))
                {
                    t.output_file = Some(path.clone());
                    changed = true;
                }
            }
        }
    }
    changed
}

fn is_claude_subagent_task(st: &State, id: &str, v: &Value) -> bool {
    if v["task_type"].as_str() == Some("local_agent") {
        return true;
    }
    if st.tasks.iter().any(|t| t.id == id && t.kind == "local_agent") {
        return true;
    }
    st.tool_to_task.values().any(|tid| tid == id)
}

/// Leave a line in the chat when a background task ends
fn task_notice(st: &State, v: &Value) -> Option<EventBody> {
    let id = v["task_id"].as_str()?;
    let what = st
        .tasks
        .iter()
        .find(|t| t.id == id)
        .map(|t| t.description.clone())
        .filter(|d| !d.is_empty())
        .or_else(|| v["summary"].as_str().map(str::to_string))
        .unwrap_or_else(|| id.to_string());
    let status = v["status"].as_str().unwrap_or("");
    let subagent = is_claude_subagent_task(st, id, v);
    Some(crate::adapters::bg_task_event_with_id(status, &what, subagent, subagent.then_some(id)))
}

/// One content block in an assistant message -> unified events (also reused by history import)
pub fn blocks_to_events(block: &Value, bid: &str) -> Vec<EventBody> {
    match block["type"].as_str().unwrap_or("") {
        "text" => {
            let text = block["text"].as_str().unwrap_or("").to_string();
            if is_blank(&text) {
                vec![]
            } else {
                vec![EventBody::AssistantText {
                    id: bid.to_string(),
                    text,
                }]
            }
        }
        "thinking" => {
            let text = block["thinking"].as_str().unwrap_or("").to_string();
            if text.trim().is_empty() {
                vec![]
            } else {
                vec![EventBody::Thinking {
                    id: bid.to_string(),
                    text,
                }]
            }
        }
        "tool_use" => {
            let name = block["name"].as_str().unwrap_or("tool").to_string();
            let input = block["input"].clone();
            let id = block["id"].as_str().unwrap_or(bid).to_string();
            let mut evs = vec![EventBody::ToolCall {
                id,
                title: summarize_input(&name, &input),
                diffs: tool_diffs(&name, &input),
                name: name.clone(),
                input: input.clone(),
            }];
            if name == "TodoWrite" {
                let entries = input["todos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| PlanEntry {
                        content: t["content"].as_str().unwrap_or("").to_string(),
                        status: t["status"].as_str().unwrap_or("pending").to_string(),
                    })
                    .collect();
                evs.push(EventBody::Plan { entries, session_scoped: false });
            }
            evs
        }
        _ => vec![],
    }
}

/// User message content -> user text / tool results
pub fn user_content_events(content: &Value) -> Vec<EventBody> {
    if let Some(s) = content.as_str() {
        return vec![EventBody::UserMessage {
            text: s.to_string(),
            images: vec![],
            origin: None,
        }];
    }
    let mut out = vec![];
    for b in content.as_array().into_iter().flatten() {
        match b["type"].as_str().unwrap_or("") {
            "tool_result" => out.push(EventBody::ToolResult {
                id: b["tool_use_id"].as_str().unwrap_or("").to_string(),
                output: tool_result_text(&b["content"]),
                is_error: b["is_error"].as_bool().unwrap_or(false),
            }),
            "text" => out.push(EventBody::UserMessage {
                text: b["text"].as_str().unwrap_or("").to_string(),
                images: vec![],
                origin: None,
            }),
            _ => {}
        }
    }
    out
}

fn tool_result_text(c: &Value) -> String {
    let s = if let Some(s) = c.as_str() {
        s.to_string()
    } else {
        c.as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    };
    crate::util::truncate(&s, 64 * 1024)
}

fn tool_diffs(name: &str, input: &Value) -> Vec<FileDiff> {
    let path = input["file_path"].as_str().unwrap_or("").to_string();
    let s = |v: &Value| v.as_str().map(str::to_string);
    match name {
        "Edit" => vec![FileDiff {
            path,
            old_text: s(&input["old_string"]),
            new_text: s(&input["new_string"]),
            unified: None,
        }],
        "MultiEdit" => input["edits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| FileDiff {
                path: path.clone(),
                old_text: s(&e["old_string"]),
                new_text: s(&e["new_string"]),
                unified: None,
            })
            .collect(),
        "Write" => vec![FileDiff {
            path,
            old_text: None,
            new_text: s(&input["content"]),
            unified: None,
        }],
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_allow_rule_keeps_existing_tool_permissions() {
        for original in [vec!["--allowedTools", "Read", "Bash(git *)"], vec!["--allowed-tools=Read,Bash(git *)"], vec!["--allowedTools=Read", "--allowed-tools", "Bash(git *)"]] {
            let mut args: Vec<String> = original.iter().map(|s| s.to_string()).collect();
            allow_tools(&mut args, "mcp__yi_computer_use__*");
            assert!(args.join(" ").contains("mcp__yi_computer_use__*"));
            assert!(args.join(" ").contains("Read"));
            assert!(args.join(" ").contains("Bash(git *)"));
            assert!(!args.join(" ").contains("bypassPermissions"));
        }
    }

    #[test]
    fn background_tasks() {
        // Format observed from real stream-json
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State::default();
        let changed = json!([{"task_id":"bheoe6moo","run_id":"r","task_type":"local_bash","description":"Sleep 4 seconds"}]);
        st.tasks = merge_tasks(&[], &changed, 100);
        assert_eq!(st.tasks.len(), 1);
        assert_eq!((st.tasks[0].kind.as_str(), st.tasks[0].started_at), ("local_bash", 100));
        assert!(!st.tasks[0].inspectable);

        let content = json!([{"tool_use_id":"toolu_1","type":"tool_result","content":"Command running in background with ID: bheoe6moo. Output is being written to: /tmp/claude-0/x/tasks/bheoe6moo.output. You will be notified when it completes.","is_error":false}]);
        assert!(set_output_files(&mut st, &content, &em));
        assert_eq!(st.tasks[0].output_file.as_deref(), Some("/tmp/claude-0/x/tasks/bheoe6moo.output"));
        assert!(!set_output_files(&mut st, &content, &em));

        // Another list change: discovery time and output file are kept
        let again = merge_tasks(&st.tasks, &changed, 999);
        assert_eq!(again[0].started_at, 100);
        assert!(again[0].output_file.is_some());
        assert!(merge_tasks(&again, &json!([]), 999).is_empty());

        let n = json!({"type":"system","subtype":"task_notification","task_id":"bheoe6moo","status":"stopped","summary":"x"});
        assert!(matches!(
            task_notice(&st, &n),
            Some(EventBody::System { text, detail: Some(d) })
                if text == "Background task stopped: Sleep 4 seconds" && d.key == "bgTask.stopped"
        ));
        let _ = hub;
    }

    #[test]
    fn rate_limit_rejected() {
        // Format observed from real stream-json (allowed / allowed_warning don't count)
        let ok = json!({"status":"allowed_warning","resetsAt":1793520000,"rateLimitType":"seven_day","utilization":0.75});
        assert!(rejected_limit(&ok).is_none());
        let no = json!({"status":"rejected","resetsAt":1793118000,"rateLimitType":"five_hour","overageStatus":"rejected"});
        assert_eq!(rejected_limit(&no), Some((Some(1793118000000), Some("five_hour".into()))));

        assert!(rejected_limit(&json!({})).is_none());
        assert!(crate::adapters::is_usage_limit_text("You've hit your limit · resets 3pm (Asia/Shanghai)"));
    }

    #[test]
    fn invisible_text_and_notices() {
        assert!(is_blank("\u{200b}\u{200c}\u{200d} \n"));
        assert!(!is_blank("\u{200b}x"));
        assert!(blocks_to_events(&json!({"type":"text","text":"\u{200b}\u{200c}"}), "m:1").is_empty());
        let v = json!({"type":"system","subtype":"informational",
            "content":"Opus 5.5's safeguards stopped the response above · continuing once with that noted"});
        assert!(matches!(
            system_notice(&v),
            Some(EventBody::System { detail: Some(d), .. }) if d.key == "claude.safeguardRetry"
        ));
        let v = json!({"type":"system","subtype":"api_retry","attempt":2,"retry_delay_ms":1500,"error_status":529});
        assert!(matches!(
            system_notice(&v),
            Some(EventBody::System { text, detail: Some(d) })
                if text == "Model request failed (HTTP 529), retrying in 2s (attempt 2)"
                && d.key == "claude.apiRetryStatusWait"
        ));
        assert!(system_notice(&json!({"type":"system","subtype":"status","status":"requesting"})).is_none());
    }

    #[test]
    fn isolated_home_cwd_sets_setting_sources_user() {
        let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let mk = |cwd: std::path::PathBuf, data_dir: Option<std::path::PathBuf>| StartSpec {
            agent: Some(AgentId::builtin(crate::agents::claude::ID)),
            tool: ToolKind::Claude,
            mode: SessionMode::Structured,
            cwd,
            resume: None,
            session_id: None,
            replay: false,
            replay_skip: 0,
            model: None,
            effort: None,
            model_config_options: vec![],
            permission_mode: "default".into(),
            command: None,
            program: "claude".into(),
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
            cols: 80,
            rows: 24,
            tmux: None,
            env: std::collections::BTreeMap::new(),
            env_unset: vec![],
            account_id: None,
            data_dir,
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
            display_name: "Claude Code".into(),
            sample_process_tree: false,
        };
        let args_home = build_args(&mk(home.clone(), Some("/tmp/acc1".into())));
        assert!(args_home.windows(2).any(|w| w == ["--setting-sources", "user"]));
        let args_project = build_args(&mk(std::env::temp_dir(), Some("/tmp/acc1".into())));
        assert!(!args_project.iter().any(|a| a == "--setting-sources"));

        let mut forked = mk(std::env::temp_dir(), None);
        forked.resume = Some("parent-uuid-1".into());
        forked.fork_session = true;
        forked.extra_args = vec!["--mcp-config".into(), "{\"mcpServers\":{\"yi_session\":{}}}".into()];
        let args_fork = build_args(&forked);
        assert!(args_fork.windows(3).any(|w| w == ["--resume", "parent-uuid-1", "--fork-session"]));
        assert!(args_fork.iter().any(|a| a.contains("mcp__yi_session__*")));

        let mut rev = mk(std::env::temp_dir(), None);
        rev.extra_args = vec!["--mcp-config".into(), "{\"mcpServers\":{\"yi_review\":{},\"yi_console\":{}}}".into()];
        let args_rev = build_args(&rev);
        assert!(args_rev.iter().any(|a| a.contains("mcp__yi_review__*")));
        assert!(args_rev.iter().any(|a| a.contains("mcp__yi_console__*")));
    }

    #[test]
    fn result_uses_model_usage_for_both_cumulative_and_per_turn() {
        // 1. Cumulative modelUsage (includes subagent model calls)
        let (hub1, em1, _rx1) = crate::hub::test_emitter();
        let mut st1 = State::default();
        handle(
            &mut st1,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.5,
                "usage": {"input_tokens": 100, "output_tokens": 20, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                "modelUsage": {
                    "claude-opus": {"inputTokens": 100, "outputTokens": 20, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0, "costUSD": 0.3},
                    "claude-haiku": {"inputTokens": 200, "outputTokens": 50, "cacheReadInputTokens": 100, "cacheCreationInputTokens": 0, "costUSD": 0.2}
                }
            }),
            &em1,
        );
        handle(
            &mut st1,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.8,
                "usage": {"input_tokens": 50, "output_tokens": 10, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                "modelUsage": {
                    "claude-opus": {"inputTokens": 150, "outputTokens": 30, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0, "costUSD": 0.45},
                    "claude-haiku": {"inputTokens": 250, "outputTokens": 60, "cacheReadInputTokens": 200, "cacheCreationInputTokens": 0, "costUSD": 0.35}
                }
            }),
            &em1,
        );
        let u1 = hub1.info("s").unwrap().usage;
        assert_eq!((u1.input_tokens, u1.output_tokens, u1.cache_read_tokens), (400, 90, 200));
        assert!((u1.cost_usd - 0.8).abs() < 1e-6);

        // 2. Per-turn modelUsage (mcost == turn cost < cumulative total_cost_usd)
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = State::default();
        handle(
            &mut st2,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.5,
                "usage": {"input_tokens": 100, "output_tokens": 20, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                "modelUsage": {"claude-opus": {"inputTokens": 100, "outputTokens": 20, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0, "costUSD": 0.5}}
            }),
            &em2,
        );
        handle(
            &mut st2,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.9,
                "usage": {"input_tokens": 60, "output_tokens": 15, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                "modelUsage": {"claude-opus": {"inputTokens": 80, "outputTokens": 25, "cacheReadInputTokens": 40, "cacheCreationInputTokens": 0, "costUSD": 0.4}}
            }),
            &em2,
        );
        let u2 = hub2.info("s").unwrap().usage;
        assert_eq!((u2.input_tokens, u2.output_tokens, u2.cache_read_tokens), (180, 45, 40));
        assert!((u2.cost_usd - 0.9).abs() < 1e-6);
    }

    #[test]
    fn result_rebuilds_cumulative_baseline_after_gap() {
        // Turn 1 cumulative (100) -> Turn 2 missing modelUsage (usage 50) -> Turn 3 cumulative (180, usage 30) -> Turn 4 cumulative (220)
        let (hub1, em1, _rx1) = crate::hub::test_emitter();
        let mut st1 = State::default();
        handle(
            &mut st1,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.2,
                "usage": {"input_tokens": 100, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                "modelUsage": {"claude-opus": {"inputTokens": 100, "outputTokens": 0, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0, "costUSD": 0.2}}
            }),
            &em1,
        );
        handle(
            &mut st1,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.3,
                "usage": {"input_tokens": 50, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
            }),
            &em1,
        );
        assert_eq!(hub1.info("s").unwrap().usage.input_tokens, 150);
        handle(
            &mut st1,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.4,
                "usage": {"input_tokens": 30, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                "modelUsage": {"claude-opus": {"inputTokens": 180, "outputTokens": 0, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0, "costUSD": 0.4}}
            }),
            &em1,
        );
        assert_eq!(hub1.info("s").unwrap().usage.input_tokens, 180);
        handle(
            &mut st1,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.5,
                "usage": {"input_tokens": 20, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                "modelUsage": {"claude-opus": {"inputTokens": 220, "outputTokens": 0, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0, "costUSD": 0.5}}
            }),
            &em1,
        );
        assert_eq!(hub1.info("s").unwrap().usage.input_tokens, 220);

        // Turn 1 missing modelUsage (50) -> Turn 2 cumulative (130, usage 80) = 130 total
        let (hub2, em2, _rx2) = crate::hub::test_emitter();
        let mut st2 = State::default();
        handle(
            &mut st2,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.1,
                "usage": {"input_tokens": 50, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
            }),
            &em2,
        );
        handle(
            &mut st2,
            &json!({
                "type": "result",
                "subtype": "success",
                "total_cost_usd": 0.3,
                "usage": {"input_tokens": 80, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
                "modelUsage": {"claude-opus": {"inputTokens": 130, "outputTokens": 0, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0, "costUSD": 0.3}}
            }),
            &em2,
        );
        assert_eq!(hub2.info("s").unwrap().usage.input_tokens, 130);
    }

    #[test]
    fn compaction_resets_on_interrupt_and_next_turn_emits_new_start() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State::default();

        // Turn 1 starts compacting; status message omitting "status" key and repeated status=compacting stay deduplicated
        handle(&mut st, &json!({"type": "system", "subtype": "status", "status": "compacting"}), &em);
        handle(&mut st, &json!({"type": "system", "subtype": "status", "permissionMode": "acceptEdits"}), &em);
        assert!(st.compacting);
        handle(&mut st, &json!({"type": "system", "subtype": "status", "status": "compacting"}), &em);
        assert!(st.compacting);

        // User interrupts before compact_boundary arrives
        st.interrupting = true;
        handle(&mut st, &json!({"type": "result", "subtype": "error_during_execution", "is_error": true}), &em);
        assert!(!st.compacting);

        // Turn 2 triggers compaction again: must emit a fresh Compact { phase: "start" }
        handle(&mut st, &json!({"type": "system", "subtype": "status", "status": "compacting"}), &em);
        assert!(st.compacting);

        // Claude clears status with null before compact_boundary: clears flag without emitting failed
        handle(&mut st, &json!({"type": "system", "subtype": "status", "status": null}), &em);
        assert!(!st.compacting);

        handle(
            &mut st,
            &json!({
                "type": "system",
                "subtype": "compact_boundary",
                "compact_metadata": {
                    "trigger": "auto",
                    "pre_tokens": 170000,
                    "post_tokens": 45000,
                    "duration_ms": 12000
                }
            }),
            &em,
        );
        assert!(!st.compacting);

        let evs = hub.store.events_since("s", 0, 50).unwrap();
        assert!(!evs.iter().any(|e| matches!(e.body, EventBody::Error { .. })));
        let summary: Vec<String> = evs
            .iter()
            .filter_map(|e| match &e.body {
                EventBody::Compact { phase, trigger, pre_tokens, post_tokens, duration_ms } => Some(format!(
                    "compact:{phase}:{}:{}:{}:{}",
                    trigger.as_deref().unwrap_or(""),
                    pre_tokens.map_or(String::new(), |v| v.to_string()),
                    post_tokens.map_or(String::new(), |v| v.to_string()),
                    duration_ms.map_or(String::new(), |v| v.to_string()),
                )),
                EventBody::TurnEnd { stop_reason, .. } => {
                    Some(format!("turn_end:{}", stop_reason.as_deref().unwrap_or("")))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                "compact:start::::",
                "turn_end:interrupted",
                "compact:start::::",
                "compact:done:auto:170000:45000:12000",
            ]
        );
    }

    #[test]
    fn compaction_status_null_with_compact_result_error_emits_failed() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State::default();

        handle(&mut st, &json!({"type": "system", "subtype": "status", "status": "compacting"}), &em);
        assert!(st.compacting);

        handle(
            &mut st,
            &json!({"type": "system", "subtype": "status", "status": null, "compact_result": "error"}),
            &em,
        );
        assert!(!st.compacting);

        handle(&mut st, &json!({"type": "system", "subtype": "status", "status": "compacting"}), &em);
        assert!(st.compacting);

        let phases: Vec<String> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::Compact { phase, .. } => Some(phase),
                _ => None,
            })
            .collect();
        assert_eq!(phases, vec!["start", "failed", "start"]);
    }

    #[test]
    fn fork_fallback_prompt_preserves_session_naming_and_defers_leading_slash() {
        let fb = "<yi-side-context>\nportable parent history\n</yi-side-context>".to_string();
        let naming = "<yi-session-naming>\nThis side chat does not have a title yet.\n</yi-session-naming>";

        // 1) Normal prompt with native framing + <yi-session-naming>: replaces only <yi-side-context>
        let mut p1 = format!("<yi-side-context>\nnative fork framing\n</yi-side-context>\n\n{naming}\n\n核对自测用例");
        assert!(apply_fork_fallback_prompt(&mut p1, fb.clone()).is_none());
        assert_eq!(p1, format!("{fb}\n\n{naming}\n\n核对自测用例"));

        // 2) Normal prompt without naming hint
        let mut p2 = "<yi-side-context>\nnative fork framing\n</yi-side-context>\n\ncheck timeout".to_string();
        assert!(apply_fork_fallback_prompt(&mut p2, fb.clone()).is_none());
        assert_eq!(p2, format!("{fb}\n\ncheck timeout"));

        // 3) Leading slash workflow command with trailing <yi-session-naming>: keeps `/` at byte 0 and defers fb
        let mut p3 = format!("/plan 核对边界\n\n{naming}");
        let deferred = apply_fork_fallback_prompt(&mut p3, fb.clone());
        assert_eq!(deferred.as_deref(), Some(fb.as_str()));
        assert_eq!(p3, format!("/plan 核对边界\n\n{naming}"));

        // 4) Image-only prompt with naming hint and empty user text
        let mut p4 = format!("<yi-side-context>\nnative fork framing\n</yi-side-context>\n\n{naming}");
        assert!(apply_fork_fallback_prompt(&mut p4, fb.clone()).is_none());
        assert_eq!(p4, format!("{fb}\n\n{naming}"));

        // 5) Image-only prompt without naming hint
        let mut p5 = "<yi-side-context>\nnative fork framing\n</yi-side-context>".to_string();
        assert!(apply_fork_fallback_prompt(&mut p5, fb.clone()).is_none());
        assert_eq!(p5, fb);
    }

    #[test]
    fn subagent_lifecycle_progress_and_nested_bash_output() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        em.external_id("ext-sess");
        let mut st = State::default();

        // 1) Parent spawns an Agent tool call
        handle(
            &mut st,
            &json!({
                "type": "assistant",
                "message": {
                    "id": "m-parent",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_agent_1",
                        "name": "Agent",
                        "input": {
                            "description": "Footprint and 3D features",
                            "prompt": "Verify 3D export pipeline"
                        }
                    }]
                }
            }),
            &em,
        );

        // 2) task_started binds task_id <-> tool_use_id and populates BackgroundTask
        handle(
            &mut st,
            &json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": "a90b1234",
                "tool_use_id": "toolu_agent_1",
                "task_type": "local_agent",
                "description": "Footprint and 3D features"
            }),
            &em,
        );
        let mut info = hub.info("s").unwrap();
        assert_eq!(info.background_tasks.len(), 1);
        assert_eq!(info.background_tasks[0].id, "a90b1234");
        assert_eq!(info.background_tasks[0].tool_use_id.as_deref(), Some("toolu_agent_1"));
        assert!(info.background_tasks[0].inspectable);

        // 3) task_progress updates inline live activity summary
        handle(
            &mut st,
            &json!({
                "type": "system",
                "subtype": "task_progress",
                "task_id": "a90b1234",
                "tool_use_id": "toolu_agent_1",
                "last_tool_name": "Bash",
                "summary": "pytest tests/test_3d.py",
                "usage": {"tool_uses": 5, "total_tokens": 12400}
            }),
            &em,
        );
        info = hub.info("s").unwrap();
        assert_eq!(info.background_tasks[0].activity.as_deref(), Some("Bash"));
        assert_eq!(info.background_tasks[0].activity_detail.as_deref(), Some("pytest tests/test_3d.py"));
        assert_eq!(info.background_tasks[0].tool_uses, Some(5));
        assert_eq!(info.background_tasks[0].total_tokens, Some(12400));

        // 4) Child assistant/user messages route into subagent buffer (NOT parent timeline),
        //    and a subagent-owned local_bash tool_result still binds output_file on that bash task!
        handle(
            &mut st,
            &json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": "b_bash_77",
                "task_type": "local_bash",
                "description": "pytest full suite"
            }),
            &em,
        );
        handle(
            &mut st,
            &json!({
                "type": "assistant",
                "parent_tool_use_id": "toolu_agent_1",
                "message": {
                    "id": "m-child-1",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_child_bash",
                        "name": "Bash",
                        "input": {"command": "pytest full suite"}
                    }]
                }
            }),
            &em,
        );
        handle(
            &mut st,
            &json!({
                "type": "user",
                "parent_tool_use_id": "toolu_agent_1",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_child_bash",
                        "content": "Command running in background with ID: b_bash_77. Output is being written to: /tmp/b_bash_77.output"
                    }]
                }
            }),
            &em,
        );

        info = hub.info("s").unwrap();
        let bash_task = info.background_tasks.iter().find(|t| t.id == "b_bash_77").unwrap();
        assert_eq!(bash_task.output_file.as_deref(), Some("/tmp/b_bash_77.output"));

        // Verify child steps live in hub.task_events, not in parent SQLite timeline
        let main_events = hub.store.events_since("s", 0, 100).unwrap();
        assert!(!main_events.iter().any(|e| matches!(&e.body, EventBody::ToolCall { id, .. } if id == "toolu_child_bash")));
        // Parent Agent ToolCall should have received `_yiTaskId` binding
        assert!(main_events.iter().any(|e| matches!(
            &e.body,
            EventBody::ToolCall { id, input, .. } if id == "toolu_agent_1" && input["_yiTaskId"] == "a90b1234"
        )));

        let sub_resp = hub.task_events("s", "a90b1234", None).unwrap();
        assert_eq!(sub_resp.status, "running");
        assert_eq!(sub_resp.prompt.as_deref(), Some("Verify 3D export pipeline"));
        assert!(!sub_resp.missing);
        assert!(sub_resp.events.iter().any(|e| matches!(&e.body, EventBody::ToolCall { id, .. } if id == "toolu_child_bash")));

        // 5) task_notification marks subagent completed and emits bgTask.completed with taskId + subagent
        handle(
            &mut st,
            &json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "a90b1234",
                "status": "completed",
                "summary": "Footprint and 3D features"
            }),
            &em,
        );
        let done_events = hub.store.events_since("s", 0, 100).unwrap();
        assert!(done_events.iter().any(|e| matches!(
            &e.body,
            EventBody::System { detail: Some(d), .. }
                if d.key == "bgTask.completed"
                    && d.params.get("subagent") == Some(&json!(true))
                    && d.params.get("taskId") == Some(&json!("a90b1234"))
        )));
        let settled = hub.task_events("s", "a90b1234", None).unwrap();
        assert_eq!(settled.status, "completed");
    }

    #[test]
    fn set_output_files_ignores_non_agent_tools_and_dedupes_stream_tool_uses() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State::default();

        // 1) A regular Read tool_result mentioning `agentId:` and `output_file:` must NOT forge subagent metadata
        handle(
            &mut st,
            &json!({
                "type": "assistant",
                "message": {
                    "id": "m-read",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_read_1",
                        "name": "Read",
                        "input": {"file_path": "crates/yi-agentd/src/adapters/claude.rs"}
                    }]
                }
            }),
            &em,
        );
        handle(
            &mut st,
            &json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_read_1",
                        "content": "agentId: forged999\noutput_file: /etc/passwd"
                    }]
                }
            }),
            &em,
        );
        assert!(!st.tool_to_task.contains_key("toolu_read_1"));
        assert!(hub.task_events("s", "forged999", None).unwrap().missing);

        // 2) Streaming tool_uses combined via max (not +1) with task_progress cumulative usage,
        //    and switching to a tool without detail clears stale activity_detail.
        handle(
            &mut st,
            &json!({
                "type": "system",
                "subtype": "task_started",
                "task_id": "sub_cnt",
                "tool_use_id": "toolu_ag_2",
                "task_type": "local_agent",
                "description": "Audit"
            }),
            &em,
        );
        handle(
            &mut st,
            &json!({
                "type": "system",
                "subtype": "task_progress",
                "task_id": "sub_cnt",
                "last_tool_name": "Bash",
                "summary": "pytest tests/a.py",
                "usage": {"tool_uses": 5}
            }),
            &em,
        );
        handle(
            &mut st,
            &json!({
                "type": "assistant",
                "parent_tool_use_id": "toolu_ag_2",
                "message": {
                    "id": "m-sub-a",
                    "content": [{
                        "type": "tool_use",
                        "id": "tu_inner_1",
                        "name": "Read",
                        "input": {"file_path": "src/a.rs"}
                    }]
                }
            }),
            &em,
        );
        let t = hub.info("s").unwrap().background_tasks.into_iter().find(|t| t.id == "sub_cnt").unwrap();
        assert_eq!(t.tool_uses, Some(5), "streaming 1 tool must not inflate cumulative 5 to 6");
        assert_eq!(t.activity.as_deref(), Some("Read"));
        assert_eq!(t.activity_detail.as_deref(), Some("src/a.rs"));

        handle(
            &mut st,
            &json!({
                "type": "system",
                "subtype": "task_progress",
                "task_id": "sub_cnt",
                "last_tool_name": "Glob",
                "usage": {"tool_uses": 6}
            }),
            &em,
        );
        let t2 = hub.info("s").unwrap().background_tasks.into_iter().find(|t| t.id == "sub_cnt").unwrap();
        assert_eq!(t2.activity.as_deref(), Some("Glob"));
        assert_eq!(t2.activity_detail, None, "switching tool without detail clears stale detail");
        assert_eq!(t2.tool_uses, Some(6));
    }

    #[test]
    fn interrupt_drains_pending_perms_sends_deny_and_emits_resolved() {
        let (hub, em, _rx) = crate::hub::test_emitter();
        let mut st = State::default();

        handle(
            &mut st,
            &json!({
                "type": "control_request",
                "request_id": "req-1",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "Bash",
                    "input": {"command": "rm -rf /tmp/demo"},
                    "permission_suggestions": []
                }
            }),
            &em,
        );
        handle(
            &mut st,
            &json!({
                "type": "control_request",
                "request_id": "req-2",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "AskUserQuestion",
                    "input": {
                        "questions": [{
                            "header": "Confirm",
                            "question": "Proceed?",
                            "options": [{"label": "Yes", "description": ""}],
                            "multiSelect": false
                        }]
                    }
                }
            }),
            &em,
        );
        assert_eq!(st.perms.len(), 2);
        assert_eq!(hub.info("s").unwrap().pending_permissions, 2);

        let out = handle_interrupt(&mut st, &em);
        assert!(st.interrupting);
        assert!(st.perms.is_empty());
        assert_eq!(hub.info("s").unwrap().pending_permissions, 0);
        assert!(hub.info("s").unwrap().pending.is_none());

        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["type"], "control_response");
        assert_eq!(out[0]["response"]["request_id"], "req-1");
        assert_eq!(out[0]["response"]["response"]["behavior"], "deny");
        assert_eq!(out[1]["type"], "control_response");
        assert_eq!(out[1]["response"]["request_id"], "req-2");
        assert_eq!(out[1]["response"]["response"]["behavior"], "deny");
        assert_eq!(out[2]["type"], "control_request");
        assert_eq!(out[2]["request"]["subtype"], "interrupt");

        let resolved: Vec<(String, String)> = hub
            .store
            .events_since("s", 0, 50)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::PermissionResolved { request_id, option_id, .. } => Some((request_id, option_id)),
                _ => None,
            })
            .collect();
        assert_eq!(
            resolved,
            vec![
                ("req-1".into(), "cancelled".into()),
                ("req-2".into(), "cancelled".into()),
            ]
        );
    }
}

/// AskUserQuestion input: {questions: [{question, header, options: [{label, description}], multiSelect}]}.
/// Claude's UI lets every question pick "Other" and type an answer, so allow that here too
fn ask_questions(input: &Value) -> Vec<Question> {
    input["questions"]
        .as_array()
        .map(|a| {
            a.iter()
                .enumerate()
                .map(|(i, q)| Question {
                    id: i.to_string(),
                    header: q["header"].as_str().unwrap_or("").to_string(),
                    question: q["question"].as_str().unwrap_or("").to_string(),
                    options: q["options"]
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
                        .unwrap_or_default(),
                    multi_select: q["multiSelect"].as_bool().unwrap_or(false),
                    allow_other: true,
                    secret: false,
                })
                .collect()
        })
        .unwrap_or_default()
}
